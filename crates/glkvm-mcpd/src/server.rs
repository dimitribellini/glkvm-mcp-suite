use crate::app::LiveConfig;
use crate::hid_guard::{default_verify_mode, BatchReport, HidGuard};
use crate::media::{MediaBackend, MediaSessionManager};
use crate::tools::{
    InputAction, InspectMode, KvmInputArgs, KvmInspectArgs, KvmMediaArgs, KvmMemoryArgs,
    KvmMsdArgs, KvmPowerArgs, MediaOp, MemoryOp, MsdOp, PowerAction, PowerBackend, VerifyMode,
};
use anyhow::Result;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::Utc;
use glkvm_core::audit::{
    append_activity_log, append_audit_log, next_activity_id, summarize_tool_call, ActivityEntry,
};
use glkvm_core::imaging::{dhash_hex, dhash_jpeg, hamming_distance, process_screenshot};
use glkvm_core::kvmd::KvmdClient;
use glkvm_core::memfab::MemfabClient;
use glkvm_core::ocr::{
    diff_ocr_lines, find_text_match, truncate_chars, OcrBoxesRequest, OcrClient,
};
use glkvm_core::ratelimit::RateLimiter;
use glkvm_core::ustreamer::UstreamerClient;
use rmcp::handler::server::common::schema_for_type;
use rmcp::handler::server::tool::parse_json_object;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const MAX_STEPS_PER_BATCH: usize = 16;

pub type SessionOcrCache = Arc<Mutex<HashMap<String, (String, Vec<String>)>>>;

#[derive(Clone)]
pub struct KvmMcpServer {
    pub live_config: Arc<LiveConfig>,
    pub kvmd: Arc<KvmdClient>,
    pub ustreamer: Arc<UstreamerClient>,
    pub ocr: Arc<OcrClient>,
    pub memfab: Arc<MemfabClient>,
    pub media: Arc<MediaSessionManager>,
    pub hid: Arc<HidGuard>,
    pub screenshot_rl: Arc<RateLimiter>,
    pub ocr_rl: Arc<RateLimiter>,
    pub session_ocr: SessionOcrCache,
    pub audit_log_path: PathBuf,
    pub activity_log_path: PathBuf,
}

impl KvmMcpServer {
    fn base_tools(&self, include_memfab: bool) -> Vec<Tool> {
        let cfg = self.live_config.current();
        let mut tools = vec![
            Tool::new(
                "kvm_inspect",
                "Inspect screen/device: OCR text (default), OCR diff, status, wait (text/change/settle), or opt-in screenshot.",
                schema_for_type::<KvmInspectArgs>(),
            ),
            Tool::new(
                "kvm_input",
                "Execute 1..16 HID steps (click_text, click, move, move_relative, scroll, type, keys, wait_ms, reset_hid).",
                schema_for_type::<KvmInputArgs>(),
            ),
        ];

        if include_memfab && cfg.memfab_enabled {
            tools.push(Tool::new(
                "kvm_memory",
                "Query on-device 0-token FTS5 Memory Fabric and MSD-interlocked Screen Timelapse.",
                schema_for_type::<KvmMemoryArgs>(),
            ));
        }

        if cfg.media_sessions_enabled {
            tools.push(Tool::new(
                "kvm_media",
                "Manage 10-min scoped WebRTC signaling tokens (help, create, status, close).",
                schema_for_type::<KvmMediaArgs>(),
            ));
        }

        if cfg.destructive_ops_enabled {
            tools.push(Tool::new(
                "kvm_power",
                "Control target power (ATX/Fingerbot/WoL). Requires confirm=true and reason.",
                schema_for_type::<KvmPowerArgs>(),
            ));
            tools.push(Tool::new(
                "kvm_msd",
                "Inspect or control virtual USB MSD drive. Mutating ops require confirm=true and reason.",
                schema_for_type::<KvmMsdArgs>(),
            ));
        }

        tools
    }

    async fn visible_tools(&self) -> Vec<Tool> {
        let cfg = self.live_config.current();
        let memfab_ok = if cfg.memfab_enabled {
            self.memfab.health().await.is_ok()
        } else {
            false
        };
        self.base_tools(memfab_ok)
    }

    fn session_key(ctx: &RequestContext<RoleServer>) -> String {
        ctx.extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.headers.get("mcp-session-id"))
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string)
            .unwrap_or_else(|| "default".to_string())
    }

    async fn update_session_ocr(
        &self,
        session_id: &str,
        frame_hash: String,
        lines: Vec<String>,
    ) -> Vec<String> {
        let mut cache = self.session_ocr.lock().await;
        cache
            .insert(session_id.to_string(), (frame_hash, lines))
            .map(|(_, old_lines)| old_lines)
            .unwrap_or_default()
    }

    async fn handle_inspect(
        &self,
        args: KvmInspectArgs,
        session_id: &str,
    ) -> Result<CallToolResult, McpError> {
        let cfg = self.live_config.current();
        let max_chars = args.max_chars.unwrap_or(cfg.default_max_chars).max(64);

        match args.mode {
            InspectMode::Text => {
                if let Err(wait) = self.ocr_rl.try_acquire() {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                        "OCR rate limit (2 req/s) exceeded; retry after {}ms",
                        wait.as_millis().max(1)
                    ))]));
                }
                let resp = match self
                    .ocr
                    .recognize(&OcrBoxesRequest {
                        region: args.region,
                        image_path: None,
                    })
                    .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                            "OCR inspection failed: {e}"
                        ))]))
                    }
                };

                if let Some(prev_hash) = args.if_changed_since.as_deref() {
                    if prev_hash.eq_ignore_ascii_case(&resp.frame_hash) {
                        return Ok(CallToolResult::success(vec![ContentBlock::text(
                            json!({
                                "unchanged": true,
                                "frameHash": resp.frame_hash
                            })
                            .to_string(),
                        )]));
                    }
                }

                let line_texts: Vec<String> = resp.lines.iter().map(|b| b.text.clone()).collect();
                let _ = self
                    .update_session_ocr(session_id, resp.frame_hash.clone(), line_texts)
                    .await;

                let (text, truncated) = truncate_chars(&resp.text, max_chars);
                let mut elem_chars = 0usize;
                let mut elements = Vec::new();
                for b in &resp.lines {
                    elem_chars += b.text.len() + 32;
                    if elem_chars > max_chars {
                        break;
                    }
                    elements.push(json!({
                        "text": b.text,
                        "cx": ((b.cx * 1000.0).round() / 1000.0),
                        "cy": ((b.cy * 1000.0).round() / 1000.0),
                        "confidence": ((b.confidence * 100.0).round() / 100.0),
                    }));
                }

                Ok(CallToolResult::success(vec![ContentBlock::text(
                    json!({
                        "frameHash": resp.frame_hash,
                        "elapsedMs": resp.elapsed_ms,
                        "text": text,
                        "elements": elements,
                        "truncated": truncated,
                    })
                    .to_string(),
                )]))
            }
            InspectMode::Diff => {
                if let Err(wait) = self.ocr_rl.try_acquire() {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                        "OCR rate limit (2 req/s) exceeded; retry after {}ms",
                        wait.as_millis().max(1)
                    ))]));
                }
                let resp = match self
                    .ocr
                    .recognize(&OcrBoxesRequest {
                        region: args.region,
                        image_path: None,
                    })
                    .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                            "OCR diff failed: {e}"
                        ))]))
                    }
                };
                let cur_lines: Vec<String> = resp.lines.iter().map(|b| b.text.clone()).collect();
                let prev_lines = self
                    .update_session_ocr(session_id, resp.frame_hash.clone(), cur_lines.clone())
                    .await;
                let diff = diff_ocr_lines(&prev_lines, &cur_lines);
                let joined_added = diff.added_lines.join("\n");
                let (capped, truncated) = truncate_chars(&joined_added, max_chars);
                let added_out: Vec<&str> = if capped.is_empty() {
                    Vec::new()
                } else {
                    capped.lines().collect()
                };

                Ok(CallToolResult::success(vec![ContentBlock::text(
                    json!({
                        "frameHash": resp.frame_hash,
                        "unchanged": diff.unchanged,
                        "addedLines": added_out,
                        "removedCount": diff.removed_count,
                        "truncated": truncated,
                    })
                    .to_string(),
                )]))
            }
            InspectMode::Status => {
                let info = self.kvmd.get_info().await.ok();
                let hid = self.kvmd.get_hid().await.ok();
                let streamer = self.ustreamer.get_state().await.ok();
                let ocr_health = self.ocr.health().await.ok();
                let payload = json!({
                    "suiteVersion": glkvm_core::SUITE_VERSION,
                    "hid": hid.map(|h| json!({
                        "online": h.online,
                        "connected": h.connected,
                        "keyboardOnline": h.keyboard.online,
                        "mouseOnline": h.mouse.online,
                        "mouseAbsolute": h.mouse.absolute,
                        "mouseOutput": h.mouse.outputs.as_ref().map(|o| &o.active),
                    })),
                    "streamer": streamer,
                    "ocr": ocr_health,
                    "kvmdReachable": info.is_some(),
                });
                Ok(CallToolResult::success(vec![ContentBlock::text(
                    payload.to_string(),
                )]))
            }
            InspectMode::Screenshot => {
                if let Err(wait) = self.screenshot_rl.try_acquire() {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                        "screenshot rate limit (4 req/s) exceeded; retry after {}ms",
                        wait.as_millis().max(1)
                    ))]));
                }
                let raw = match self.ustreamer.get_snapshot().await {
                    Ok(b) => b,
                    Err(e) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                            "snapshot fetch failed: {e}"
                        ))]))
                    }
                };
                let max_w = args.max_width.unwrap_or(1024);
                let quality = args.quality.unwrap_or(65);
                let proc = match process_screenshot(&raw, args.region, max_w, quality) {
                    Ok(p) => p,
                    Err(e) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                            "screenshot processing failed: {e}"
                        ))]))
                    }
                };

                if let Some(prev) = args.if_changed_since.as_deref() {
                    if prev.eq_ignore_ascii_case(&proc.frame_hash) {
                        return Ok(CallToolResult::success(vec![ContentBlock::text(
                            json!({
                                "unchanged": true,
                                "frameHash": proc.frame_hash
                            })
                            .to_string(),
                        )]));
                    }
                }

                let meta = json!({
                    "unchanged": false,
                    "frameHash": proc.frame_hash,
                    "width": proc.width,
                    "height": proc.height,
                });
                Ok(CallToolResult::success(vec![
                    ContentBlock::text(meta.to_string()),
                    ContentBlock::image(B64.encode(&proc.jpeg), "image/jpeg"),
                ]))
            }
            InspectMode::Wait => {
                let timeout = Duration::from_secs(args.timeout_sec.unwrap_or(10).clamp(1, 30));
                let start = Instant::now();

                if let Some(ref query) = args.search_text {
                    let mut last_hash: Option<String> = None;
                    let mut last_err: Option<String> = None;
                    loop {
                        if self.ocr_rl.try_acquire().is_ok() {
                            match self
                                .ocr
                                .recognize(&OcrBoxesRequest {
                                    region: args.region,
                                    image_path: None,
                                })
                                .await
                            {
                                Ok(resp) => {
                                    last_hash = Some(resp.frame_hash.clone());
                                    if let Some(matched) = find_text_match(&resp.lines, query, 0) {
                                        let cur_lines =
                                            resp.lines.iter().map(|b| b.text.clone()).collect();
                                        let _ = self
                                            .update_session_ocr(
                                                session_id,
                                                resp.frame_hash.clone(),
                                                cur_lines,
                                            )
                                            .await;
                                        return Ok(CallToolResult::success(vec![
                                            ContentBlock::text(
                                                json!({
                                                    "found": true,
                                                    "elapsedMs": start.elapsed().as_millis(),
                                                    "frameHash": resp.frame_hash,
                                                    "match": {
                                                        "text": matched.text,
                                                        "cx": ((matched.cx * 1000.0).round() / 1000.0),
                                                        "cy": ((matched.cy * 1000.0).round() / 1000.0),
                                                        "confidence": matched.confidence,
                                                    }
                                                })
                                                .to_string(),
                                            ),
                                        ]));
                                    }
                                }
                                Err(e) => {
                                    last_err = Some(e.to_string());
                                }
                            }
                        }
                        if start.elapsed() >= timeout {
                            return Ok(CallToolResult::success(vec![ContentBlock::text(
                                json!({
                                    "found": false,
                                    "timedOut": true,
                                    "searchText": query,
                                    "elapsedMs": start.elapsed().as_millis(),
                                    "frameHash": last_hash,
                                    "lastError": last_err,
                                })
                                .to_string(),
                            )]));
                        }
                        tokio::time::sleep(Duration::from_millis(550)).await;
                    }
                }

                let stable_dur = args.stable_ms.map(Duration::from_millis);
                let mut baseline: Option<u64> = None;
                let mut last_change = Instant::now();

                loop {
                    if let Ok(snap) = self.ustreamer.get_snapshot().await {
                        if let Ok(h) = dhash_jpeg(&snap) {
                            match baseline {
                                None => baseline = Some(h),
                                Some(b) => {
                                    if hamming_distance(b, h) > 2 {
                                        if stable_dur.is_none() {
                                            return Ok(CallToolResult::success(vec![
                                                ContentBlock::text(
                                                    json!({
                                                        "changed": true,
                                                        "elapsedMs": start.elapsed().as_millis(),
                                                        "frameHash": dhash_hex(h)
                                                    })
                                                    .to_string(),
                                                ),
                                            ]));
                                        }
                                        baseline = Some(h);
                                        last_change = Instant::now();
                                    } else if let Some(sd) = stable_dur {
                                        if last_change.elapsed() >= sd {
                                            return Ok(CallToolResult::success(vec![
                                                ContentBlock::text(
                                                    json!({
                                                        "settled": true,
                                                        "elapsedMs": start.elapsed().as_millis(),
                                                        "frameHash": dhash_hex(h)
                                                    })
                                                    .to_string(),
                                                ),
                                            ]));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if start.elapsed() >= timeout {
                        return Ok(CallToolResult::success(vec![ContentBlock::text(
                            json!({
                                "timedOut": true,
                                "elapsedMs": start.elapsed().as_millis(),
                                "frameHash": baseline.map(dhash_hex)
                            })
                            .to_string(),
                        )]));
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
    }

    async fn handle_input(
        &self,
        args: KvmInputArgs,
        session_id: &str,
    ) -> Result<CallToolResult, McpError> {
        let cfg = self.live_config.current();
        let steps = match (args.steps, args.single) {
            (Some(s), None) => s,
            (None, Some(one)) => vec![one],
            (Some(_), Some(_)) => {
                return Err(McpError::invalid_params(
                    "provide either `steps` or a single flattened `action`, not both",
                    None,
                ))
            }
            (None, None) => {
                return Err(McpError::invalid_params(
                    "missing `steps` or `action` parameter",
                    None,
                ))
            }
        };

        if steps.is_empty() || steps.len() > MAX_STEPS_PER_BATCH {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "steps must contain between 1 and {MAX_STEPS_PER_BATCH} actions"
            ))]));
        }

        let total = steps.len();
        let mut results = Vec::with_capacity(total);
        for (idx, step) in steps.iter().enumerate() {
            let step_res = match step {
                InputAction::ClickText {
                    text,
                    index,
                    button,
                    clicks,
                } => self.exec_click_text(text, *index, *button, *clicks).await,
                other => self.hid.execute_step(other).await,
            };

            match step_res {
                Ok(v) => results.push(v),
                Err(err) => {
                    let report = BatchReport {
                        completed_steps: idx,
                        total_steps: total,
                        failed_step: Some(idx),
                        error: Some(err.to_string()),
                        results,
                    };
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        json!({
                            "completedSteps": report.completed_steps,
                            "totalSteps": report.total_steps,
                            "failedStep": report.failed_step,
                            "error": report.error,
                            "results": report.results,
                        })
                        .to_string(),
                    )]));
                }
            }
        }

        let verify = args.verify.unwrap_or_else(default_verify_mode);
        let mut contents = Vec::new();
        let mut frame_hash: Option<String> = None;
        let mut ocr_payload: Option<Value> = None;

        match verify {
            VerifyMode::None => {}
            VerifyMode::Screenshot => {
                if let Ok(snap) = self.ustreamer.get_snapshot().await {
                    if let Ok(proc) = process_screenshot(&snap, None, 1024, 65) {
                        frame_hash = Some(proc.frame_hash);
                        contents.push(ContentBlock::image(B64.encode(&proc.jpeg), "image/jpeg"));
                    }
                }
            }
            VerifyMode::Diff | VerifyMode::Text => {
                if self.ocr_rl.try_acquire().is_ok() {
                    if let Ok(resp) = self.ocr.recognize(&OcrBoxesRequest::default()).await {
                        frame_hash = Some(resp.frame_hash.clone());
                        let cur_lines: Vec<String> =
                            resp.lines.iter().map(|b| b.text.clone()).collect();
                        let prev = self
                            .update_session_ocr(
                                session_id,
                                resp.frame_hash.clone(),
                                cur_lines.clone(),
                            )
                            .await;
                        if verify == VerifyMode::Diff {
                            let diff = diff_ocr_lines(&prev, &cur_lines);
                            let (capped, truncated) =
                                truncate_chars(&diff.added_lines.join("\n"), cfg.default_max_chars);
                            let added: Vec<&str> = if capped.is_empty() {
                                Vec::new()
                            } else {
                                capped.lines().collect()
                            };
                            ocr_payload = Some(json!({
                                "unchanged": diff.unchanged,
                                "addedLines": added,
                                "removedCount": diff.removed_count,
                                "truncated": truncated,
                            }));
                        } else {
                            let (capped, truncated) =
                                truncate_chars(&resp.text, cfg.default_max_chars);
                            ocr_payload = Some(json!({
                                "text": capped,
                                "truncated": truncated,
                            }));
                        }
                    }
                }
                if frame_hash.is_none() {
                    if let Ok(snap) = self.ustreamer.get_snapshot().await {
                        if let Ok(h) = dhash_jpeg(&snap) {
                            frame_hash = Some(dhash_hex(h));
                        }
                    }
                }
            }
        }

        let summary = json!({
            "completedSteps": total,
            "totalSteps": total,
            "verify": verify,
            "frameHash": frame_hash,
            "ocr": ocr_payload,
            "results": results,
        });
        contents.insert(0, ContentBlock::text(summary.to_string()));
        Ok(CallToolResult::success(contents))
    }

    async fn exec_click_text(
        &self,
        query: &str,
        index: Option<usize>,
        button: Option<glkvm_core::coords::MouseButton>,
        clicks: Option<u8>,
    ) -> Result<Value> {
        if let Err(wait) = self.ocr_rl.try_acquire() {
            anyhow::bail!(
                "OCR rate limit (2 req/s) exceeded; retry after {}ms",
                wait.as_millis().max(1)
            );
        }
        let resp = self.ocr.recognize(&OcrBoxesRequest::default()).await?;
        let idx = index.unwrap_or(0);
        let matched = find_text_match(&resp.lines, query, idx)
            .ok_or_else(|| anyhow::anyhow!("click_text could not find `{query}` (index={idx})"))?;
        let click_step = InputAction::Click {
            x: matched.cx as f64,
            y: matched.cy as f64,
            button,
            clicks,
        };
        let click_res = self.hid.execute_step(&click_step).await?;
        Ok(json!({
            "action": "click_text",
            "query": query,
            "matchedText": matched.text,
            "cx": ((matched.cx * 1000.0).round() / 1000.0),
            "cy": ((matched.cy * 1000.0).round() / 1000.0),
            "confidence": matched.confidence,
            "click": click_res,
        }))
    }

    async fn handle_power(&self, args: KvmPowerArgs) -> Result<CallToolResult, McpError> {
        let cfg = self.live_config.current();
        if !cfg.destructive_ops_enabled {
            return Err(McpError::invalid_params(
                "kvm_power is disabled (destructive_ops_enabled=false)",
                None,
            ));
        }
        if args.confirm != Some(true) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "kvm_power requires confirm=true",
            )]));
        }
        let reason = args
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| McpError::invalid_params("kvm_power requires non-empty reason", None))?;

        let backend = match args.backend {
            PowerBackend::Auto => {
                let atx = self.kvmd.get_atx().await.ok();
                if atx.as_ref().is_some_and(|a| a.enabled) {
                    PowerBackend::Atx
                } else if self.kvmd.fingerbot_exist().await.unwrap_or(false) {
                    PowerBackend::Fingerbot
                } else if args.mac.is_some() {
                    PowerBackend::Wol
                } else {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "no active power backend found (ATX disabled, Fingerbot absent, no WoL MAC provided)",
                    )]));
                }
            }
            other => other,
        };

        let action_label = format!("{backend:?}:{:?}", args.action);
        let res = match backend {
            PowerBackend::Atx => {
                let act = match args.action {
                    PowerAction::On => "on",
                    PowerAction::OffSoft => "off",
                    PowerAction::OffHard => "off_hard",
                    PowerAction::Reset => "reset_hard",
                };
                self.kvmd.atx_power(act).await
            }
            PowerBackend::Fingerbot => self.kvmd.fingerbot_click().await,
            PowerBackend::Wol => {
                let mac = args.mac.as_deref().ok_or_else(|| {
                    McpError::invalid_params("mac is required for wol backend", None)
                })?;
                if args.action != PowerAction::On {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "WoL only supports action=\"on\"",
                    )]));
                }
                self.kvmd.wol_wake(mac).await
            }
            PowerBackend::Auto => unreachable!(),
        };

        match res {
            Ok(v) => {
                let _ = append_audit_log(
                    &self.audit_log_path,
                    "kvm_power",
                    &action_label,
                    reason,
                    true,
                    "ok",
                );
                Ok(CallToolResult::success(vec![ContentBlock::text(
                    json!({ "ok": true, "result": v }).to_string(),
                )]))
            }
            Err(e) => {
                let msg = e.to_string();
                let _ = append_audit_log(
                    &self.audit_log_path,
                    "kvm_power",
                    &action_label,
                    reason,
                    false,
                    &msg,
                );
                Ok(CallToolResult::error(vec![ContentBlock::text(msg)]))
            }
        }
    }

    async fn handle_msd(&self, args: KvmMsdArgs) -> Result<CallToolResult, McpError> {
        let cfg = self.live_config.current();
        if !cfg.destructive_ops_enabled {
            return Err(McpError::invalid_params(
                "kvm_msd is disabled (destructive_ops_enabled=false)",
                None,
            ));
        }

        if args.op == MsdOp::Status {
            return match self.kvmd.get_msd().await {
                Ok(st) => Ok(CallToolResult::success(vec![ContentBlock::text(
                    serde_json::to_string(&st).unwrap_or_default(),
                )])),
                Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(
                    e.to_string(),
                )])),
            };
        }

        if args.confirm != Some(true) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "mutating kvm_msd operations require confirm=true",
            )]));
        }
        let reason = args
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| McpError::invalid_params("mutating kvm_msd requires reason", None))?;

        let op_name = format!("{:?}", args.op);
        let res: Result<Value> = async {
            match args.op {
                MsdOp::Connect => {
                    if let Err(err) = self.memfab.set_msd_interlock(true).await {
                        tracing::debug!(error = %err, "memfab interlock notify before connect skipped");
                    }
                    if let Some(img) = args.image.as_deref() {
                        self.kvmd.msd_set_params(Some(img)).await?;
                    }
                    self.kvmd.msd_set_connected(true).await
                }
                MsdOp::Disconnect => {
                    let out = self.kvmd.msd_set_connected(false).await?;
                    if let Err(err) = self.memfab.set_msd_interlock(false).await {
                        tracing::debug!(error = %err, "memfab interlock release after disconnect skipped");
                    }
                    Ok(out)
                }
                MsdOp::WriteRemote => {
                    if let Err(err) = self.memfab.set_msd_interlock(true).await {
                        tracing::debug!(error = %err, "memfab interlock notify before write_remote skipped");
                    }
                    let url = args
                        .url
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("url is required for write_remote"))?;
                    let events = self
                        .kvmd
                        .msd_write_remote(
                            url,
                            args.image.as_deref(),
                            args.insecure.unwrap_or(false),
                        )
                        .await?;
                    Ok(json!({ "events": events }))
                }
                MsdOp::Status => unreachable!(),
            }
        }
        .await;

        match res {
            Ok(v) => {
                let _ = append_audit_log(
                    &self.audit_log_path,
                    "kvm_msd",
                    &op_name,
                    reason,
                    true,
                    "ok",
                );
                Ok(CallToolResult::success(vec![ContentBlock::text(
                    v.to_string(),
                )]))
            }
            Err(e) => {
                let msg = e.to_string();
                let _ = append_audit_log(
                    &self.audit_log_path,
                    "kvm_msd",
                    &op_name,
                    reason,
                    false,
                    &msg,
                );
                Ok(CallToolResult::error(vec![ContentBlock::text(msg)]))
            }
        }
    }

    async fn handle_memory(&self, args: KvmMemoryArgs) -> Result<CallToolResult, McpError> {
        let cfg = self.live_config.current();
        if !cfg.memfab_enabled {
            return Err(McpError::invalid_params(
                "kvm_memory is disabled (memfab_enabled=false)",
                None,
            ));
        }

        let op_name = match args.op {
            MemoryOp::Current => "current",
            MemoryOp::Recent => "recent",
            MemoryOp::Search => "search",
            MemoryOp::Read => "read",
            MemoryOp::List => "list",
            MemoryOp::TimelapseList => "timelapse_list",
            MemoryOp::TimelapseFrame => "timelapse_frame",
            MemoryOp::Schema => "schema",
        };
        let payload = json!({
            "query": args.query,
            "limit": args.limit,
            "offset": args.offset,
            "episodeId": args.episode_id,
            "captureId": args.capture_id,
            "frameId": args.frame_id,
            "sinceTs": args.since_ts,
            "untilTs": args.until_ts,
            "maxChars": args.max_chars.unwrap_or(3000),
            "maxWidth": args.max_width,
            "quality": args.quality,
        });

        match self.memfab.call_tool(op_name, payload).await {
            Ok(mut val) => {
                if args.op == MemoryOp::TimelapseFrame {
                    if let Some(b64) = val
                        .as_object_mut()
                        .and_then(|obj| obj.remove("imageBase64"))
                        .and_then(|v| v.as_str().map(ToString::to_string))
                    {
                        return Ok(CallToolResult::success(vec![
                            ContentBlock::text(val.to_string()),
                            ContentBlock::image(b64, "image/jpeg"),
                        ]));
                    }
                }
                Ok(CallToolResult::success(vec![ContentBlock::text(
                    val.to_string(),
                )]))
            }
            Err(err) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "memfab `{op_name}` failed: {err}"
            ))])),
        }
    }

    async fn handle_media(&self, args: KvmMediaArgs) -> Result<CallToolResult, McpError> {
        let cfg = self.live_config.current();
        if !cfg.media_sessions_enabled {
            return Err(McpError::invalid_params(
                "kvm_media is disabled (media_sessions_enabled=false)",
                None,
            ));
        }

        match args.op {
            MediaOp::Help => Ok(CallToolResult::success(vec![ContentBlock::text(
                json!({
                    "ops": ["help", "create", "status", "close"],
                    "backends": ["auto", "pion", "janus"],
                    "defaultTtlSec": 600,
                    "maxTtlSec": 600,
                    "wsEndpoint": "/api/mcp/media/ws?token=<token>",
                    "note": "Tokens are stored hashed in RAM and scoped strictly to /api/mcp/media/ws."
                })
                .to_string(),
            )])),
            MediaOp::Create => {
                let backend = args.backend.unwrap_or(MediaBackend::Auto);
                match self.media.create(backend, args.ttl_sec) {
                    Ok(created) => Ok(CallToolResult::success(vec![ContentBlock::text(
                        serde_json::to_string(&created).unwrap_or_default(),
                    )])),
                    Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e.to_string())])),
                }
            }
            MediaOp::Status => Ok(CallToolResult::success(vec![ContentBlock::text(
                serde_json::to_string(&self.media.status()).unwrap_or_default(),
            )])),
            MediaOp::Close => {
                let closed = self.media.close(args.session_id.as_deref());
                Ok(CallToolResult::success(vec![ContentBlock::text(
                    json!({ "closed": closed }).to_string(),
                )]))
            }
        }
    }
}

impl ServerHandler for KvmMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "Token-lean GL.iNet Comet Pro (GL-RM10) KVM server. Prefer kvm_inspect(text/diff/wait) and batched kvm_input(steps[] with click_text); use screenshot only when needed.",
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.visible_tools().await))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.base_tools(true).into_iter().find(|t| t.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let started = Instant::now();
        let session_id = Self::session_key(&context);
        let client_name = context
            .peer
            .peer_info()
            .map(|p| p.client_info.name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "mcp-client".to_string());
        let tool_name = request.name.to_string();
        let args = request.arguments.unwrap_or_default();
        let cfg = self.live_config.current();
        let summary = summarize_tool_call(&tool_name, &args, cfg.audit_log_typed_text);
        let destructive = matches!(tool_name.as_str(), "kvm_power" | "kvm_msd");

        let outcome: Result<CallToolResult, McpError> = match tool_name.as_str() {
            "kvm_inspect" => match parse_json_object(args) {
                Ok(parsed) => self.handle_inspect(parsed, &session_id).await,
                Err(e) => Err(e),
            },
            "kvm_input" => match parse_json_object(args) {
                Ok(parsed) => self.handle_input(parsed, &session_id).await,
                Err(e) => Err(e),
            },
            "kvm_memory" => match parse_json_object(args) {
                Ok(parsed) => self.handle_memory(parsed).await,
                Err(e) => Err(e),
            },
            "kvm_media" => match parse_json_object(args) {
                Ok(parsed) => self.handle_media(parsed).await,
                Err(e) => Err(e),
            },
            "kvm_power" => match parse_json_object(args) {
                Ok(parsed) => self.handle_power(parsed).await,
                Err(e) => Err(e),
            },
            "kvm_msd" => match parse_json_object(args) {
                Ok(parsed) => self.handle_msd(parsed).await,
                Err(e) => Err(e),
            },
            other => Err(McpError::invalid_params(
                format!("unknown tool `{other}`"),
                None,
            )),
        };

        let duration_ms = started.elapsed().as_millis() as u64;
        let (ok, err_msg) = match &outcome {
            Ok(res) if res.is_error == Some(true) => (false, extract_error_preview(res)),
            Ok(_) => (true, None),
            Err(e) => (false, Some(e.message.to_string())),
        };
        let now = Utc::now();
        let _ = append_activity_log(
            &self.activity_log_path,
            &ActivityEntry {
                id: next_activity_id(),
                ts: now.to_rfc3339(),
                ts_unix: now.timestamp(),
                session_id,
                client_name,
                tool: tool_name,
                summary,
                duration_ms,
                ok,
                error: err_msg,
                destructive,
            },
        );

        outcome.map(Into::into)
    }
}

fn extract_error_preview(res: &CallToolResult) -> Option<String> {
    res.content.iter().find_map(|block| {
        block
            .as_text()
            .map(|t| t.text.chars().take(120).collect::<String>())
    })
}
