use crate::app::AppState;
use crate::webhooks::{dispatch_webhook_job, WebhookJob};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use glkvm_core::audit::{group_activity_sessions, read_activity_entries, McpSessionGroup};
use glkvm_core::auth::generate_api_key;
use glkvm_core::config::save_config_atomic;
use glkvm_core::ocr::OcrBoxesRequest;
use glkvm_core::webhooks::{
    read_alert_entries, validate_rule_count, AlertState, WebhookIntegration, WebhookMatchMode,
    WebhookRule, WebhookRuleView,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_CSS: &str = include_str!("../web/app.css");
const APP_JS: &str = include_str!("../web/app.js");
const DOCK_JS: &str = include_str!("../web/dock.js");
const DOCK_SCRIPT_TAG: &str = r#"<script defer src="/extras/mcp/dock.js"></script>"#;

fn require_csrf(headers: &HeaderMap) -> Result<(), Box<Response>> {
    let ok = headers
        .get("x-glkvm-mcp-ui")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == "1");
    if !ok {
        return Err(Box::new(
            (
                StatusCode::FORBIDDEN,
                axum::Json(json!({ "error": "missing X-GLKVM-MCP-UI header" })),
            )
                .into_response(),
        ));
    }
    Ok(())
}

fn require_webui_enabled(state: &AppState) -> Result<glkvm_core::AppConfig, Box<Response>> {
    let cfg = state.live_config.current();
    if !cfg.web_ui_enabled {
        return Err(Box::new(
            (
                StatusCode::FORBIDDEN,
                axum::Json(json!({ "error": "Web UI is disabled (web_ui_enabled=false)" })),
            )
                .into_response(),
        ));
    }
    Ok(cfg)
}

/// Serve stock GLKVM `index.html` with optional `dock.js` injection; returns `502` if unreadable
/// so Nginx falls back cleanly via `error_page 502 503 504 = @glweb_fallback`.
pub async fn serve_glweb_index(State(state): State<AppState>) -> Response {
    let Ok(raw) = tokio::fs::read_to_string(&state.glweb_index_path).await else {
        return (
            StatusCode::BAD_GATEWAY,
            "stock glweb index unreadable; falling back",
        )
            .into_response();
    };
    let cfg = state.live_config.current();
    let html = inject_dock_script(&raw, cfg.web_ui_enabled && cfg.web_ui_dock_enabled);
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
        ],
        html,
    )
        .into_response()
}

pub fn inject_dock_script(raw_html: &str, enabled: bool) -> String {
    if !enabled || raw_html.contains("/extras/mcp/dock.js") {
        return raw_html.to_string();
    }
    if let Some(pos) = raw_html.rfind("</body>") {
        let mut out = String::with_capacity(raw_html.len() + DOCK_SCRIPT_TAG.len() + 2);
        out.push_str(&raw_html[..pos]);
        out.push_str("  ");
        out.push_str(DOCK_SCRIPT_TAG);
        out.push('\n');
        out.push_str(&raw_html[pos..]);
        out
    } else {
        format!("{raw_html}\n{DOCK_SCRIPT_TAG}\n")
    }
}

pub async fn redirect_extras_mcp() -> Redirect {
    Redirect::temporary("/extras/mcp/")
}

pub async fn serve_webui_index(State(state): State<AppState>) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    (
        StatusCode::OK,
        [
            (header::X_FRAME_OPTIONS, "SAMEORIGIN"),
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
        ],
        Html(INDEX_HTML),
    )
        .into_response()
}

pub async fn serve_app_css(State(state): State<AppState>) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        APP_CSS,
    )
        .into_response()
}

pub async fn serve_app_js(State(state): State<AppState>) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        APP_JS,
    )
        .into_response()
}

pub async fn serve_dock_js(State(state): State<AppState>) -> Response {
    let cfg = state.live_config.current();
    let body = if cfg.web_ui_enabled && cfg.web_ui_dock_enabled {
        DOCK_JS
    } else {
        "/* glkvm-mcp dock disabled */\n"
    };
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
        ],
        body,
    )
        .into_response()
}

pub async fn api_status(State(state): State<AppState>) -> Response {
    let cfg = match require_webui_enabled(&state) {
        Ok(c) => c,
        Err(resp) => return *resp,
    };

    let hid = state.kvmd.get_hid().await.ok();
    let ocr_health = state.ocr.health().await.ok();
    let memfab_health = state.memfab.health().await.ok();
    let rss_kb = total_suite_rss_kb();
    let disk_kb = dir_size_kb(Path::new("/userdata/glkvm-mcp"));

    axum::Json(json!({
        "ok": true,
        "version": glkvm_core::SUITE_VERSION,
        "rssKb": rss_kb,
        "diskKb": disk_kb,
        "config": {
            "mcpEnabled": cfg.mcp_enabled,
            "memfabEnabled": cfg.memfab_enabled,
            "timelapseEnabled": cfg.timelapse_enabled,
            "mediaSessionsEnabled": cfg.media_sessions_enabled,
            "destructiveOpsEnabled": cfg.destructive_ops_enabled,
            "webUiEnabled": cfg.web_ui_enabled,
            "webUiDockEnabled": cfg.web_ui_dock_enabled,
            "auditLogTypedText": cfg.audit_log_typed_text,
            "apiKeyConfigured": !cfg.api_key_sha256.is_empty(),
            "memfabMaxDbMb": cfg.memfab_max_db_mb,
            "timelapseMaxGb": cfg.timelapse_max_gb,
        },
        "hid": hid.map(|h| json!({
            "online": h.online,
            "connected": h.connected,
            "keyboardOnline": h.keyboard.online,
            "mouseOnline": h.mouse.online,
            "mouseAbsolute": h.mouse.absolute,
        })),
        "ocr": ocr_health,
        "memfab": memfab_health,
    }))
    .into_response()
}

pub async fn api_timelapse_days(State(state): State<AppState>) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    match state.memfab.timelapse_days().await {
        Ok(days) => axum::Json(days).into_response(),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct FramesQuery {
    pub date: Option<String>,
    pub limit: Option<u64>,
}

pub async fn api_timelapse_frames(
    State(state): State<AppState>,
    Query(q): Query<FramesQuery>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    let payload = json!({
        "date": q.date,
        "limit": q.limit.unwrap_or(200).clamp(1, 2000),
    });
    match state.memfab.call_tool("timelapse_list", payload).await {
        Ok(val) => axum::Json(val).into_response(),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameImageQuery {
    pub frame_id: String,
    pub max_width: Option<u32>,
    pub quality: Option<u8>,
}

pub async fn api_timelapse_frame(
    State(state): State<AppState>,
    Query(q): Query<FrameImageQuery>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    match state
        .memfab
        .timelapse_jpeg(&q.frame_id, q.max_width, q.quality)
        .await
    {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            bytes,
        )
            .into_response(),
        Err(err) => {
            let msg = err.to_string();
            let code = if msg.contains("503") || msg.contains("MSD") {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::NOT_FOUND
            };
            (code, axum::Json(json!({ "ok": false, "error": msg }))).into_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchQuery {
    pub q: String,
    pub limit: Option<u64>,
    pub since_ts: Option<i64>,
    pub until_ts: Option<i64>,
}

pub async fn api_memory_search(
    State(state): State<AppState>,
    Query(q): Query<SearchQuery>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    let trimmed = q.q.trim();
    if trimmed.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "ok": false, "error": "missing query `q`" })),
        )
            .into_response();
    }
    let payload = json!({
        "query": trimmed,
        "limit": q.limit.unwrap_or(30).clamp(1, 50),
        "maxChars": 12000,
        "sinceTs": q.since_ts,
        "untilTs": q.until_ts,
    });
    match state.memfab.call_tool("search", payload).await {
        Ok(mut val) => {
            let entries =
                read_activity_entries(&state.activity_log_path, &state.audit_log_path, 2000);
            let sessions = group_activity_sessions(&entries);
            if let Some(arr) = val.get_mut("matches").and_then(Value::as_array_mut) {
                annotate_items_with_mcp_sessions(arr, &sessions);
            }
            axum::Json(val).into_response()
        }
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentQuery {
    pub limit: Option<u64>,
    pub since_ts: Option<i64>,
    pub until_ts: Option<i64>,
}

pub async fn api_memory_recent(
    State(state): State<AppState>,
    Query(q): Query<RecentQuery>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    let payload = json!({
        "limit": q.limit.unwrap_or(25).clamp(1, 50),
        "maxChars": 12000,
        "sinceTs": q.since_ts,
        "untilTs": q.until_ts,
    });
    match state.memfab.call_tool("recent", payload).await {
        Ok(mut val) => {
            let entries =
                read_activity_entries(&state.activity_log_path, &state.audit_log_path, 2000);
            let sessions = group_activity_sessions(&entries);
            if let Some(arr) = val.get_mut("captures").and_then(Value::as_array_mut) {
                annotate_items_with_mcp_sessions(arr, &sessions);
            }
            axum::Json(val).into_response()
        }
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

fn annotate_items_with_mcp_sessions(items: &mut [Value], sessions: &[McpSessionGroup]) {
    if items.is_empty() || sessions.is_empty() {
        return;
    }
    let mut ordered: Vec<&McpSessionGroup> = sessions.iter().collect();
    ordered.sort_by(|a, b| {
        a.start_ts
            .cmp(&b.start_ts)
            .then_with(|| a.end_ts.cmp(&b.end_ts))
    });

    let mut windows: Vec<(i64, i64, &McpSessionGroup)> = Vec::with_capacity(ordered.len());
    for (idx, s) in ordered.iter().enumerate() {
        let mut win_start = s.start_ts - 20;
        let mut win_end = s.end_ts + 25;
        if idx > 0 {
            let prev = ordered[idx - 1];
            if prev.end_ts + 25 > win_start {
                let mid = (prev.end_ts + s.start_ts).div_euclid(2);
                win_start = win_start.max(mid + 1);
            }
        }
        if idx + 1 < ordered.len() {
            let next = ordered[idx + 1];
            if win_end >= next.start_ts - 20 {
                let mid = (s.end_ts + next.start_ts).div_euclid(2);
                win_end = win_end.min(mid);
            }
        }
        windows.push((win_start, win_end, *s));
    }

    for item in items {
        let Some(ts) = item.get("ts").and_then(Value::as_i64) else {
            continue;
        };
        let Some((_, _, matched)) = windows.iter().find(|(ws, we, _)| ts >= *ws && ts <= *we)
        else {
            continue;
        };
        if let Some(obj) = item.as_object_mut() {
            obj.insert(
                "mcpSession".to_string(),
                json!({
                    "groupId": matched.group_id,
                    "sessionId": matched.session_id,
                    "clientName": matched.client_name,
                    "date": matched.date,
                    "startTs": matched.start_ts,
                    "endTs": matched.end_ts,
                    "actionCount": matched.action_count,
                    "errorCount": matched.error_count,
                    "destructiveCount": matched.destructive_count,
                }),
            );
        }
    }
}

pub async fn api_ocr_snapshot(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    if let Err(resp) = require_csrf(&headers) {
        return *resp;
    }
    if let Err(wait) = state.ocr_rl.try_acquire() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(json!({
                "ok": false,
                "error": format!("OCR rate limit (2 req/s) exceeded; retry after {}ms", wait.as_millis().max(1))
            })),
        )
            .into_response();
    }

    let snap = match state.ustreamer.get_snapshot().await {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({ "ok": false, "error": format!("snapshot failed: {err}") })),
            )
                .into_response();
        }
    };
    let ocr = match state.ocr.recognize(&OcrBoxesRequest::default()).await {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({ "ok": false, "error": format!("OCR failed: {err}") })),
            )
                .into_response();
        }
    };

    let data_url = format!("data:image/jpeg;base64,{}", B64.encode(&snap));
    axum::Json(json!({
        "ok": true,
        "frameHash": ocr.frame_hash,
        "elapsedMs": ocr.elapsed_ms,
        "width": ocr.width,
        "height": ocr.height,
        "text": ocr.text,
        "lines": ocr.lines,
        "imageDataUrl": data_url,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct AuditQuery {
    pub tool: Option<String>,
    pub q: Option<String>,
    pub date: Option<String>,
    pub limit: Option<usize>,
}

pub async fn api_audit(State(state): State<AppState>, Query(q): Query<AuditQuery>) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    let limit = q.limit.unwrap_or(200).clamp(1, 500);
    let mut entries = read_activity_entries(&state.activity_log_path, &state.audit_log_path, 2000);
    if let Some(ref tool_filter) = q.tool {
        let tf = tool_filter.trim();
        if !tf.is_empty() && tf != "all" {
            entries.retain(|e| e.tool == tf);
        }
    }
    if let Some(ref search) = q.q {
        let needle = search.trim().to_lowercase();
        if !needle.is_empty() {
            entries.retain(|e| {
                e.tool.to_lowercase().contains(&needle)
                    || e.client_name.to_lowercase().contains(&needle)
                    || e.session_id.to_lowercase().contains(&needle)
                    || e.summary.to_lowercase().contains(&needle)
            });
        }
    }

    let date_filter = q.date.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let sessions = if let Some(date_str) = date_filter {
        let Ok(naive) = chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d") else {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "ok": false, "error": "invalid date (expected YYYY-MM-DD)" })),
            )
                .into_response();
        };
        let day_start = naive
            .and_hms_opt(0, 0, 0)
            .expect("valid midnight")
            .and_utc()
            .timestamp();
        let day_end = day_start + 86_399;
        let mut sessions = group_activity_sessions(&entries);
        sessions.retain(|s| s.end_ts >= day_start && s.start_ts <= day_end);
        let kept_ids: std::collections::HashSet<(u64, i64)> = sessions
            .iter()
            .flat_map(|s| s.entries.iter().map(|e| (e.id, e.ts_unix)))
            .collect();
        entries.retain(|e| {
            kept_ids.contains(&(e.id, e.ts_unix))
                || (e.ts_unix >= day_start && e.ts_unix <= day_end)
        });
        sessions
    } else {
        entries.truncate(limit);
        group_activity_sessions(&entries)
    };

    axum::Json(json!({
        "ok": true,
        "count": entries.len(),
        "sessionCount": sessions.len(),
        "entries": entries,
        "sessions": sessions,
    }))
    .into_response()
}

pub async fn api_audit_export(State(state): State<AppState>) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    let entries = read_activity_entries(&state.activity_log_path, &state.audit_log_path, 2000);
    let mut out = String::new();
    for entry in entries {
        if let Ok(line) = serde_json::to_string(&entry) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"glkvm-mcp-activity.jsonl\"",
            ),
        ],
        out,
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SafeConfigPatch {
    pub mcp_enabled: Option<bool>,
    pub memfab_enabled: Option<bool>,
    pub timelapse_enabled: Option<bool>,
    pub media_sessions_enabled: Option<bool>,
    pub web_ui_dock_enabled: Option<bool>,
    pub audit_log_typed_text: Option<bool>,
    pub destructive_ops_enabled: Option<Value>,
    pub api_key_sha256: Option<Value>,
}

pub async fn api_config_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(patch): axum::Json<SafeConfigPatch>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    if let Err(resp) = require_csrf(&headers) {
        return *resp;
    }
    if patch.destructive_ops_enabled.is_some() || patch.api_key_sha256.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "ok": false,
                "error": "destructiveOpsEnabled and apiKeySha256 can only be changed via SSH CLI (`glkvm-mcpctl`)"
            })),
        )
            .into_response();
    }

    let Some(cfg_path) = state.live_config.path() else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "ok": false, "error": "static config cannot be modified" })),
        )
            .into_response();
    };

    let mut cfg = state.live_config.current();
    if let Some(v) = patch.mcp_enabled {
        cfg.mcp_enabled = v;
    }
    if let Some(v) = patch.memfab_enabled {
        cfg.memfab_enabled = v;
    }
    if let Some(v) = patch.timelapse_enabled {
        cfg.timelapse_enabled = v;
    }
    if let Some(v) = patch.media_sessions_enabled {
        cfg.media_sessions_enabled = v;
    }
    if let Some(v) = patch.web_ui_dock_enabled {
        cfg.web_ui_dock_enabled = v;
    }
    if let Some(v) = patch.audit_log_typed_text {
        cfg.audit_log_typed_text = v;
    }

    if let Err(err) = save_config_atomic(cfg_path, &cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response();
    }
    state.live_config.replace(cfg.clone());
    axum::Json(json!({
        "ok": true,
        "mcpEnabled": cfg.mcp_enabled,
        "memfabEnabled": cfg.memfab_enabled,
        "timelapseEnabled": cfg.timelapse_enabled,
        "mediaSessionsEnabled": cfg.media_sessions_enabled,
        "webUiDockEnabled": cfg.web_ui_dock_enabled,
        "auditLogTypedText": cfg.audit_log_typed_text,
    }))
    .into_response()
}

pub async fn api_hid_reset(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    if let Err(resp) = require_csrf(&headers) {
        return *resp;
    }
    match state.hid.reset().await {
        Ok(()) => axum::Json(json!({ "ok": true })).into_response(),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct ConfirmBody {
    pub confirm: Option<bool>,
}

pub async fn api_key_rotate(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<ConfirmBody>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    if let Err(resp) = require_csrf(&headers) {
        return *resp;
    }
    if body.confirm != Some(true) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "ok": false, "error": "key rotation requires confirm=true" })),
        )
            .into_response();
    }
    let Some(cfg_path) = state.live_config.path() else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "ok": false, "error": "static config cannot be modified" })),
        )
            .into_response();
    };
    let (plaintext, digest) = match generate_api_key() {
        Ok(pair) => pair,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };
    let mut cfg = state.live_config.current();
    cfg.api_key_sha256 = digest;
    if let Err(err) = save_config_atomic(cfg_path, &cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response();
    }
    state.live_config.replace(cfg);
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")],
        axum::Json(json!({
            "ok": true,
            "apiKey": plaintext,
        })),
    )
        .into_response()
}

pub async fn api_memory_purge(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<ConfirmBody>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    if let Err(resp) = require_csrf(&headers) {
        return *resp;
    }
    if body.confirm != Some(true) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "ok": false, "error": "purge requires confirm=true" })),
        )
            .into_response();
    }
    match state.memfab.purge().await {
        Ok(v) => axum::Json(v).into_response(),
        Err(err) => (
            StatusCode::CONFLICT,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub async fn api_webhooks_list(State(state): State<AppState>) -> Response {
    let cfg = match require_webui_enabled(&state) {
        Ok(cfg) => cfg,
        Err(resp) => return *resp,
    };
    let rules: Vec<WebhookRuleView> = cfg
        .webhook_rules
        .iter()
        .map(WebhookRuleView::from)
        .collect();
    let history = read_alert_entries(&state.alerts_log_path, 50).unwrap_or_default();
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")],
        axum::Json(json!({
            "ok": true,
            "webhooksEnabled": cfg.webhooks_enabled,
            "rules": rules,
            "history": history,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhooksConfigPatch {
    pub webhooks_enabled: bool,
}

pub async fn api_webhooks_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<WebhooksConfigPatch>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    if let Err(resp) = require_csrf(&headers) {
        return *resp;
    }
    let Some(cfg_path) = state.live_config.path() else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "ok": false, "error": "static config cannot be modified" })),
        )
            .into_response();
    };
    let mut cfg = state.live_config.current();
    cfg.webhooks_enabled = body.webhooks_enabled;
    if let Err(err) = save_config_atomic(cfg_path, &cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response();
    }
    state.live_config.replace(cfg.clone());
    axum::Json(json!({
        "ok": true,
        "webhooksEnabled": cfg.webhooks_enabled,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookRuleUpsertBody {
    pub id: Option<String>,
    pub name: String,
    pub integration: Option<WebhookIntegration>,
    pub enabled: Option<bool>,
    pub keywords: Vec<String>,
    pub match_mode: Option<WebhookMatchMode>,
    pub ignore_case: Option<bool>,
    pub cooldown_sec: Option<u64>,
    pub min_consecutive: Option<u8>,
    pub notify_resolved: Option<bool>,
    pub ignore_during_mcp: Option<bool>,
    pub url: Option<String>,
    pub target: Option<String>,
    pub auth_header: Option<String>,
    pub clear_auth_header: Option<bool>,
    pub hmac_secret: Option<String>,
    pub clear_hmac_secret: Option<bool>,
    pub include_thumbnail: Option<bool>,
    pub body_template: Option<String>,
}

fn generate_rule_id(name: &str, existing: &[WebhookRule]) -> String {
    let mut slug: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-').chars().take(36).collect::<String>();
    let base = if slug.is_empty() {
        "rule".to_string()
    } else {
        slug
    };
    if !existing.iter().any(|r| r.id == base) {
        return base;
    }
    for idx in 2..=999 {
        let candidate = format!("{base}-{idx}");
        if !existing.iter().any(|r| r.id == candidate) {
            return candidate;
        }
    }
    format!("{base}-{}", chrono::Utc::now().timestamp_millis() & 0xffff)
}

pub async fn api_webhooks_rule_upsert(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<WebhookRuleUpsertBody>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    if let Err(resp) = require_csrf(&headers) {
        return *resp;
    }
    let Some(cfg_path) = state.live_config.path() else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "ok": false, "error": "static config cannot be modified" })),
        )
            .into_response();
    };

    let mut cfg = state.live_config.current();
    let explicit_id = body
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let existing_pos = explicit_id
        .as_ref()
        .and_then(|id| cfg.webhook_rules.iter().position(|r| &r.id == id));
    let existing_rule = existing_pos
        .and_then(|idx| cfg.webhook_rules.get(idx))
        .cloned();

    let rule_id = explicit_id.unwrap_or_else(|| generate_rule_id(&body.name, &cfg.webhook_rules));
    let auth_header = if body.clear_auth_header == Some(true) {
        None
    } else if let Some(val) = body.auth_header {
        let trimmed = val.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    } else {
        existing_rule.as_ref().and_then(|r| r.auth_header.clone())
    };

    let hmac_secret = if body.clear_hmac_secret == Some(true) {
        None
    } else if let Some(val) = body.hmac_secret {
        let trimmed = val.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    } else {
        existing_rule.as_ref().and_then(|r| r.hmac_secret.clone())
    };

    let defaults = WebhookRule::default();
    let integration = body.integration.unwrap_or_else(|| {
        existing_rule
            .as_ref()
            .map(|r| r.integration)
            .unwrap_or(defaults.integration)
    });
    let target = body
        .target
        .or_else(|| existing_rule.as_ref().and_then(|r| r.target.clone()));

    let mut rule = WebhookRule {
        id: rule_id,
        name: body.name,
        integration,
        enabled: body.enabled.unwrap_or(true),
        keywords: body.keywords,
        match_mode: body.match_mode.unwrap_or(defaults.match_mode),
        ignore_case: body.ignore_case.unwrap_or(defaults.ignore_case),
        cooldown_sec: body.cooldown_sec.unwrap_or(defaults.cooldown_sec),
        min_consecutive: body.min_consecutive.unwrap_or(defaults.min_consecutive),
        notify_resolved: body.notify_resolved.unwrap_or(defaults.notify_resolved),
        ignore_during_mcp: body.ignore_during_mcp.unwrap_or(defaults.ignore_during_mcp),
        url: body.url.unwrap_or_default(),
        target,
        auth_header,
        hmac_secret,
        include_thumbnail: body.include_thumbnail.unwrap_or(defaults.include_thumbnail),
        body_template: body.body_template,
    };

    if let Err(err) = rule.normalize_and_validate() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response();
    }

    if let Some(pos) = existing_pos {
        cfg.webhook_rules[pos] = rule.clone();
    } else {
        if let Err(err) = validate_rule_count(cfg.webhook_rules.len() + 1) {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
        cfg.webhook_rules.push(rule.clone());
    }

    if let Err(err) = save_config_atomic(cfg_path, &cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response();
    }
    state.live_config.replace(cfg.clone());
    let rules: Vec<WebhookRuleView> = cfg
        .webhook_rules
        .iter()
        .map(WebhookRuleView::from)
        .collect();
    axum::Json(json!({
        "ok": true,
        "rule": WebhookRuleView::from(&rule),
        "rules": rules,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookRuleIdBody {
    pub id: String,
}

pub async fn api_webhooks_rule_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<WebhookRuleIdBody>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    if let Err(resp) = require_csrf(&headers) {
        return *resp;
    }
    let Some(cfg_path) = state.live_config.path() else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "ok": false, "error": "static config cannot be modified" })),
        )
            .into_response();
    };
    let id = body.id.trim();
    let mut cfg = state.live_config.current();
    let before = cfg.webhook_rules.len();
    cfg.webhook_rules.retain(|r| r.id != id);
    if cfg.webhook_rules.len() == before {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({ "ok": false, "error": "webhook rule not found" })),
        )
            .into_response();
    }
    if let Err(err) = save_config_atomic(cfg_path, &cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response();
    }
    state.live_config.replace(cfg.clone());
    let rules: Vec<WebhookRuleView> = cfg
        .webhook_rules
        .iter()
        .map(WebhookRuleView::from)
        .collect();
    axum::Json(json!({
        "ok": true,
        "rules": rules,
    }))
    .into_response()
}

pub async fn api_webhooks_test(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<WebhookRuleIdBody>,
) -> Response {
    if let Err(resp) = require_webui_enabled(&state) {
        return *resp;
    }
    if let Err(resp) = require_csrf(&headers) {
        return *resp;
    }
    let cfg = state.live_config.current();
    let id = body.id.trim();
    let Some(rule) = cfg.webhook_rules.iter().find(|r| r.id == id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({ "ok": false, "error": "webhook rule not found" })),
        )
            .into_response();
    };

    let mut frame_id = None;
    let mut capture_id = None;
    let mut ts = chrono::Utc::now().timestamp();
    let mut ocr_text = format!(
        "Test OCR alert for rule '{}': matched keywords [{}]",
        rule.name,
        rule.keywords.join(", ")
    );

    if let Ok(recent) = state
        .memfab
        .call_tool("recent", json!({ "limit": 1, "maxChars": 1200 }))
        .await
    {
        if let Some(first) = recent
            .get("captures")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
        {
            frame_id = first
                .get("framePath")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            capture_id = first.get("id").and_then(|v| v.as_i64());
            if let Some(cap_ts) = first.get("ts").and_then(|v| v.as_i64()) {
                ts = cap_ts;
            }
            if let Some(txt) = first
                .get("text")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                ocr_text = txt.to_string();
            }
        }
    }

    let job = WebhookJob {
        matched_terms: rule.keywords.clone(),
        rule,
        state: AlertState::Test,
        ocr_text,
        ts,
        frame_id,
        capture_id,
    };
    let entry = dispatch_webhook_job(&state.memfab, &job, &state.alerts_log_path, false).await;
    axum::Json(json!({
        "ok": entry.ok,
        "entry": entry,
    }))
    .into_response()
}

fn total_suite_rss_kb() -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        if !matches!(
            comm.trim(),
            "glkvm-mcpd" | "glkvm-ocr-rknnd" | "glkvm-memfabd"
        ) {
            continue;
        }
        if let Ok(status) = std::fs::read_to_string(entry.path().join("status")) {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    if let Some(kb) = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        total += kb;
                    }
                }
            }
        }
    }
    total
}

fn dir_size_kb(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                bytes += meta.len();
            } else if meta.is_dir() {
                bytes += dir_size_kb(&entry.path()) * 1024;
            }
        }
    }
    bytes / 1024
}
