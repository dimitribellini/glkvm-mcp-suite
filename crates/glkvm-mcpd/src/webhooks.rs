//! Background OCR keyword webhook watcher (`memfab.sock` polling), edge-triggered state
//! machine, bounded dispatch queue, and `curl -K` HTTP sender.

use crate::app::LiveConfig;
use chrono::{TimeZone, Utc};
use glkvm_core::memfab::MemfabClient;
use glkvm_core::webhooks::{
    append_alert_log, build_excerpt, evaluate_rule_match, hmac_sha256_hex, next_alert_id,
    prepare_webhook_request, validate_webhook_url, AlertDeliveryEntry, AlertState,
    PreparedWebhookRequest, WebhookBody, WebhookPayloadContext, WebhookRule,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::process::Command;
use tokio::sync::mpsc;

const WATCH_POLL_INTERVAL_SEC: u64 = 5;
const MCP_SUPPRESS_WINDOW_SEC: i64 = 30;
const DISPATCH_QUEUE_CAPACITY: usize = 16;
const RETRY_DELAY_MS: u64 = 1500;

static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
enum RulePhase {
    Idle,
    PendingTrigger {
        streak: u8,
    },
    Active {
        consecutive_misses: u8,
        last_matched_terms: Vec<String>,
    },
}

/// Per-rule edge-trigger, debounce, cooldown, MCP suppression, and recovery tracker.
#[derive(Debug, Clone)]
pub struct RuleTracker {
    phase: RulePhase,
    last_fired_ts: Option<i64>,
}

impl Default for RuleTracker {
    fn default() -> Self {
        Self {
            phase: RulePhase::Idle,
            last_fired_ts: None,
        }
    }
}

impl RuleTracker {
    fn cooldown_elapsed(&self, rule: &WebhookRule, now_ts: i64) -> bool {
        match self.last_fired_ts {
            None => true,
            Some(prev) => now_ts.saturating_sub(prev) >= rule.cooldown_sec as i64,
        }
    }

    /// Advance the rule state machine for one new OCR capture.
    /// Returns `(AlertState, terms_for_payload)` when a notification should be dispatched.
    pub fn step(
        &mut self,
        rule: &WebhookRule,
        now_ts: i64,
        mcp_recent: bool,
        matched_terms: Option<Vec<String>>,
    ) -> Option<(AlertState, Vec<String>)> {
        if mcp_recent && rule.ignore_during_mcp {
            if matches!(self.phase, RulePhase::PendingTrigger { .. }) {
                self.phase = RulePhase::Idle;
            }
            return None;
        }

        let min_consecutive = rule.min_consecutive.clamp(1, 5);
        let cooldown_ok = self.cooldown_elapsed(rule, now_ts);

        match matched_terms {
            Some(terms) => match &mut self.phase {
                RulePhase::Idle => {
                    if min_consecutive <= 1 {
                        if cooldown_ok {
                            self.phase = RulePhase::Active {
                                consecutive_misses: 0,
                                last_matched_terms: terms.clone(),
                            };
                            self.last_fired_ts = Some(now_ts);
                            Some((AlertState::Triggered, terms))
                        } else {
                            None
                        }
                    } else {
                        self.phase = RulePhase::PendingTrigger { streak: 1 };
                        None
                    }
                }
                RulePhase::PendingTrigger { streak } => {
                    let next = streak.saturating_add(1);
                    if next >= min_consecutive {
                        if cooldown_ok {
                            self.phase = RulePhase::Active {
                                consecutive_misses: 0,
                                last_matched_terms: terms.clone(),
                            };
                            self.last_fired_ts = Some(now_ts);
                            Some((AlertState::Triggered, terms))
                        } else {
                            *streak = min_consecutive;
                            None
                        }
                    } else {
                        *streak = next;
                        None
                    }
                }
                RulePhase::Active {
                    consecutive_misses,
                    last_matched_terms,
                } => {
                    *consecutive_misses = 0;
                    *last_matched_terms = terms;
                    None
                }
            },
            None => match &mut self.phase {
                RulePhase::Idle => None,
                RulePhase::PendingTrigger { .. } => {
                    self.phase = RulePhase::Idle;
                    None
                }
                RulePhase::Active {
                    consecutive_misses,
                    last_matched_terms,
                } => {
                    *consecutive_misses = consecutive_misses.saturating_add(1);
                    if *consecutive_misses >= 2 {
                        let resolved_terms = last_matched_terms.clone();
                        self.phase = RulePhase::Idle;
                        if rule.notify_resolved {
                            Some((AlertState::Resolved, resolved_terms))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
            },
        }
    }
}

/// Queued webhook delivery job executed by the bounded sender task.
#[derive(Debug, Clone)]
pub struct WebhookJob {
    pub rule: WebhookRule,
    pub state: AlertState,
    pub matched_terms: Vec<String>,
    pub ocr_text: String,
    pub ts: i64,
    pub frame_id: Option<String>,
    pub capture_id: Option<i64>,
}

#[derive(Debug, Clone)]
struct LatestCapture {
    id: i64,
    ts: i64,
    frame_id: Option<String>,
    text: String,
}

/// Spawn the background OCR capture watcher and bounded `curl` delivery worker.
pub fn spawn_webhook_watcher(
    live_config: Arc<LiveConfig>,
    memfab: Arc<MemfabClient>,
    activity_log_path: PathBuf,
    alerts_log_path: PathBuf,
) {
    let (tx, mut rx) = mpsc::channel::<WebhookJob>(DISPATCH_QUEUE_CAPACITY);

    let worker_memfab = memfab.clone();
    let worker_alerts_path = alerts_log_path.clone();
    tokio::spawn(async move {
        while let Some(job) = rx.recv().await {
            let allow_retry = job.state != AlertState::Test;
            let entry =
                dispatch_webhook_job(&worker_memfab, &job, &worker_alerts_path, allow_retry).await;
            if !entry.ok {
                tracing::warn!(
                    rule_id = %entry.rule_id,
                    state = entry.state.as_str(),
                    status = ?entry.status_code,
                    error = ?entry.error,
                    "webhook delivery failed"
                );
            }
        }
    });

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(WATCH_POLL_INTERVAL_SEC));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_seen_capture_id: Option<i64> = None;
        let mut trackers: HashMap<String, RuleTracker> = HashMap::new();

        loop {
            interval.tick().await;
            let cfg = live_config.current();
            if !cfg.webhooks_enabled
                || !cfg.memfab_enabled
                || !cfg.webhook_rules.iter().any(|r| r.enabled)
            {
                last_seen_capture_id = None;
                trackers.clear();
                continue;
            }

            let active_ids: HashSet<&str> =
                cfg.webhook_rules.iter().map(|r| r.id.as_str()).collect();
            trackers.retain(|id, _| active_ids.contains(id.as_str()));

            let latest = match fetch_latest_capture(&memfab).await {
                Ok(Some(cap)) => cap,
                Ok(None) => continue,
                Err(err) => {
                    tracing::debug!(error = %err, "webhook watcher skipped poll (memfab unavailable)");
                    continue;
                }
            };

            match last_seen_capture_id {
                None => {
                    // Seed baseline on first active tick so restarts do not re-fire on stale history.
                    last_seen_capture_id = Some(latest.id);
                    continue;
                }
                Some(prev) if latest.id <= prev => continue,
                Some(_) => {
                    last_seen_capture_id = Some(latest.id);
                }
            }

            let now_ts = Utc::now().timestamp();
            let mcp_recent = is_mcp_recently_active(&activity_log_path, MCP_SUPPRESS_WINDOW_SEC);

            for rule in &cfg.webhook_rules {
                if !rule.enabled {
                    continue;
                }
                let matched = evaluate_rule_match(rule, &latest.text);
                let tracker = trackers.entry(rule.id.clone()).or_default();
                if let Some((alert_state, terms)) = tracker.step(rule, now_ts, mcp_recent, matched)
                {
                    let job = WebhookJob {
                        rule: rule.clone(),
                        state: alert_state,
                        matched_terms: terms,
                        ocr_text: latest.text.clone(),
                        ts: latest.ts,
                        frame_id: latest.frame_id.clone(),
                        capture_id: Some(latest.id),
                    };
                    if let Err(err) = tx.try_send(job) {
                        tracing::warn!(
                            rule_id = %rule.id,
                            error = %err,
                            "webhook delivery queue full; dropping alert"
                        );
                    }
                }
            }
        }
    });
}

async fn fetch_latest_capture(memfab: &MemfabClient) -> anyhow::Result<Option<LatestCapture>> {
    let val = memfab
        .call_tool("recent", json!({ "limit": 1, "maxChars": 12000 }))
        .await?;
    let Some(arr) = val.get("captures").and_then(|v| v.as_array()) else {
        return Ok(None);
    };
    let Some(first) = arr.first() else {
        return Ok(None);
    };
    let id = first.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    if id <= 0 {
        return Ok(None);
    }
    let ts = first.get("ts").and_then(|v| v.as_i64()).unwrap_or(0);
    let frame_id = first
        .get("framePath")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let text = first
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok(Some(LatestCapture {
        id,
        ts,
        frame_id,
        text,
    }))
}

fn is_mcp_recently_active(activity_log_path: &Path, window_sec: i64) -> bool {
    let Ok(meta) = std::fs::metadata(activity_log_path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(elapsed) = SystemTime::now().duration_since(modified) else {
        return false;
    };
    elapsed.as_secs() as i64 <= window_sec
}

/// Dispatch one webhook notification, optionally including a 640px JPEG thumbnail and retrying once
/// on network/5xx failures, then persist the outcome to `alerts_log_path`.
pub async fn dispatch_webhook_job(
    memfab: &MemfabClient,
    job: &WebhookJob,
    alerts_log_path: &Path,
    allow_retry: bool,
) -> AlertDeliveryEntry {
    let thumb_bytes = if job.rule.include_thumbnail {
        if let Some(frame_id) = job.frame_id.as_deref() {
            match tokio::time::timeout(
                Duration::from_secs(3),
                memfab.timelapse_jpeg(frame_id, Some(640), Some(55)),
            )
            .await
            {
                Ok(Ok(bytes)) if !bytes.is_empty() => Some(bytes.to_vec()),
                _ => None,
            }
        } else {
            None
        }
    } else {
        None
    };

    let entry = dispatch_webhook_with_retry(job, thumb_bytes.as_deref(), allow_retry, true).await;
    if let Err(err) = append_alert_log(alerts_log_path, &entry) {
        tracing::warn!(error = %err, "failed to append alerts.jsonl");
    }
    entry
}

async fn dispatch_webhook_with_retry(
    job: &WebhookJob,
    thumbnail_jpeg: Option<&[u8]>,
    allow_retry: bool,
    validate_ssrf: bool,
) -> AlertDeliveryEntry {
    let excerpt = build_excerpt(&job.ocr_text, &job.matched_terms, job.rule.ignore_case);
    let ts_iso = Utc
        .timestamp_opt(job.ts, 0)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339();
    let device = device_hostname();

    let ctx = WebhookPayloadContext {
        rule_id: &job.rule.id,
        rule_name: &job.rule.name,
        state: job.state,
        matched_terms: &job.matched_terms,
        excerpt: &excerpt,
        ts: job.ts,
        ts_iso: &ts_iso,
        frame_id: job.frame_id.as_deref(),
        capture_id: job.capture_id,
        device: &device,
        thumbnail_base64: None,
    };

    let started = std::time::Instant::now();
    let prepared = match prepare_webhook_request(&job.rule, &ctx, thumbnail_jpeg) {
        Ok(req) => req,
        Err(err) => {
            return AlertDeliveryEntry {
                id: next_alert_id(),
                ts: Utc::now().timestamp(),
                rule_id: job.rule.id.clone(),
                rule_name: job.rule.name.clone(),
                state: job.state,
                matched_terms: job.matched_terms.clone(),
                excerpt,
                frame_id: job.frame_id.clone(),
                capture_id: job.capture_id,
                status_code: None,
                ok: false,
                error: Some(format!("prepare webhook request: {err}")),
                duration_ms: started.elapsed().as_millis() as u64,
                include_thumbnail: thumbnail_jpeg.is_some(),
                attempt: 1,
            };
        }
    };

    if validate_ssrf {
        if let Err(err) = validate_webhook_url(&prepared.url) {
            return AlertDeliveryEntry {
                id: next_alert_id(),
                ts: Utc::now().timestamp(),
                rule_id: job.rule.id.clone(),
                rule_name: job.rule.name.clone(),
                state: job.state,
                matched_terms: job.matched_terms.clone(),
                excerpt,
                frame_id: job.frame_id.clone(),
                capture_id: job.capture_id,
                status_code: None,
                ok: false,
                error: Some(format!("blocked webhook url: {err}")),
                duration_ms: started.elapsed().as_millis() as u64,
                include_thumbnail: thumbnail_jpeg.is_some(),
                attempt: 1,
            };
        }
    }

    let max_attempts = if allow_retry { 2u8 } else { 1u8 };
    let mut last_status = None;
    let mut last_err = None;
    let mut attempts_used = 1u8;

    for attempt in 1..=max_attempts {
        attempts_used = attempt;
        match send_via_curl(&job.rule, &prepared).await {
            Ok(code) if (200..300).contains(&code) => {
                return AlertDeliveryEntry {
                    id: next_alert_id(),
                    ts: Utc::now().timestamp(),
                    rule_id: job.rule.id.clone(),
                    rule_name: job.rule.name.clone(),
                    state: job.state,
                    matched_terms: job.matched_terms.clone(),
                    excerpt,
                    frame_id: job.frame_id.clone(),
                    capture_id: job.capture_id,
                    status_code: Some(code),
                    ok: true,
                    error: None,
                    duration_ms: started.elapsed().as_millis() as u64,
                    include_thumbnail: thumbnail_jpeg.is_some(),
                    attempt,
                };
            }
            Ok(code) => {
                last_status = Some(code);
                last_err = Some(format!("HTTP {code}"));
                let transient = code >= 500 || code == 429;
                if !transient || attempt >= max_attempts {
                    break;
                }
            }
            Err(err) => {
                last_status = None;
                last_err = Some(err.to_string());
                if attempt >= max_attempts {
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(RETRY_DELAY_MS)).await;
    }

    AlertDeliveryEntry {
        id: next_alert_id(),
        ts: Utc::now().timestamp(),
        rule_id: job.rule.id.clone(),
        rule_name: job.rule.name.clone(),
        state: job.state,
        matched_terms: job.matched_terms.clone(),
        excerpt,
        frame_id: job.frame_id.clone(),
        capture_id: job.capture_id,
        status_code: last_status,
        ok: false,
        error: last_err,
        duration_ms: started.elapsed().as_millis() as u64,
        include_thumbnail: thumbnail_jpeg.is_some(),
        attempt: attempts_used,
    }
}

struct TempFilesGuard {
    paths: Vec<PathBuf>,
}

impl Drop for TempFilesGuard {
    fn drop(&mut self) {
        for p in &self.paths {
            let _ = std::fs::remove_file(p);
        }
    }
}

async fn send_via_curl(
    rule: &WebhookRule,
    prepared: &PreparedWebhookRequest,
) -> anyhow::Result<u16> {
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let cfg_path = std::env::temp_dir().join(format!("glkvm-wh-{pid}-{seq}.cfg"));
    let mut guard = TempFilesGuard {
        paths: vec![cfg_path.clone()],
    };

    let mut cfg_lines = Vec::new();
    cfg_lines.push(format!("url = \"{}\"", escape_curl_cfg(&prepared.url)));
    cfg_lines.push(format!(
        "header = \"User-Agent: glkvm-mcpd/{}\"",
        glkvm_core::SUITE_VERSION
    ));
    for (name, val) in &prepared.extra_headers {
        cfg_lines.push(format!(
            "header = \"{}: {}\"",
            escape_curl_cfg(name),
            escape_curl_cfg(val)
        ));
    }

    let mut body_file_arg: Option<PathBuf> = None;
    match &prepared.body {
        WebhookBody::Bytes { data, content_type } => {
            let body_path = std::env::temp_dir().join(format!("glkvm-wh-{pid}-{seq}.body"));
            write_private_file(&body_path, data)?;
            guard.paths.push(body_path.clone());
            cfg_lines.push(format!(
                "header = \"Content-Type: {}\"",
                escape_curl_cfg(content_type)
            ));
            if prepared.sign_hmac {
                if let Some(secret) = rule.hmac_secret.as_deref().filter(|s| !s.is_empty()) {
                    let sig = hmac_sha256_hex(secret.as_bytes(), data);
                    cfg_lines.push(format!("header = \"X-GLKVM-Signature-256: sha256={sig}\""));
                }
            }
            body_file_arg = Some(body_path);
        }
        WebhookBody::Multipart {
            fields,
            file_field,
            filename,
            file_bytes,
            file_content_type,
        } => {
            for (idx, (field_name, field_bytes)) in fields.iter().enumerate() {
                let fp = std::env::temp_dir().join(format!("glkvm-wh-{pid}-{seq}-f{idx}.txt"));
                write_private_file(&fp, field_bytes)?;
                guard.paths.push(fp.clone());
                let form_spec = if field_name == "payload_json" {
                    format!("{field_name}=<{};type=application/json", fp.display())
                } else {
                    format!("{field_name}=<{}", fp.display())
                };
                cfg_lines.push(format!("form = \"{}\"", escape_curl_cfg(&form_spec)));
            }
            let jpg_path = std::env::temp_dir().join(format!("glkvm-wh-{pid}-{seq}-file.bin"));
            write_private_file(&jpg_path, file_bytes)?;
            guard.paths.push(jpg_path.clone());
            let file_spec = format!(
                "{file_field}=@{};filename={filename};type={file_content_type}",
                jpg_path.display()
            );
            cfg_lines.push(format!("form = \"{}\"", escape_curl_cfg(&file_spec)));
        }
    }

    let cfg_bytes = format!("{}\n", cfg_lines.join("\n")).into_bytes();
    write_private_file(&cfg_path, &cfg_bytes)?;

    let mut cmd = Command::new("curl");
    cmd.arg("--silent")
        .arg("--show-error")
        .arg("--connect-timeout")
        .arg("5")
        .arg("--max-time")
        .arg("12")
        .arg("--proto")
        .arg("=http,https")
        .arg("--max-redirs")
        .arg("3")
        .arg("--output")
        .arg("/dev/null")
        .arg("--write-out")
        .arg("%{http_code}")
        .arg("-K")
        .arg(&cfg_path);
    if let Some(body_path) = body_file_arg {
        cmd.arg("--data-binary")
            .arg(format!("@{}", body_path.display()));
    }
    let output = cmd.output().await?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if let Ok(code) = stdout.parse::<u16>() {
        if code > 0 {
            return Ok(code);
        }
    }
    if stderr.is_empty() {
        anyhow::bail!("curl failed with exit code {:?}", output.status.code());
    }
    anyhow::bail!("{stderr}")
}

fn write_private_file(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)?;
        Ok(())
    }
}

fn escape_curl_cfg(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' | '\n' => {}
            c => out.push(c),
        }
    }
    out
}

fn device_hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "glkvm".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn rule_tracker_enforces_edge_debounce_cooldown_mcp_and_recovery() {
        let rule = WebhookRule {
            id: "panic".into(),
            name: "Kernel Panic".into(),
            keywords: vec!["panic".into()],
            cooldown_sec: 300,
            min_consecutive: 2,
            notify_resolved: true,
            ignore_during_mcp: true,
            url: "https://example.com/hook".into(),
            ..WebhookRule::default()
        };
        let mut tracker = RuleTracker::default();

        // Single hit does not fire when min_consecutive = 2; a miss resets streak.
        assert_eq!(
            tracker.step(&rule, 100, false, Some(vec!["panic".into()])),
            None
        );
        assert_eq!(tracker.step(&rule, 110, false, None), None);

        // Two consecutive hits fire once, then stay silent while still active.
        assert_eq!(
            tracker.step(&rule, 120, false, Some(vec!["panic".into()])),
            None
        );
        assert_eq!(
            tracker.step(&rule, 130, false, Some(vec!["panic".into()])),
            Some((AlertState::Triggered, vec!["panic".into()]))
        );
        assert_eq!(
            tracker.step(&rule, 140, false, Some(vec!["panic".into()])),
            None
        );

        // One transient miss stays active; second consecutive miss emits Resolved.
        assert_eq!(tracker.step(&rule, 150, false, None), None);
        assert_eq!(
            tracker.step(&rule, 160, false, None),
            Some((AlertState::Resolved, vec!["panic".into()]))
        );

        // During cooldown window (< 300s since t=130), re-matching does not re-fire.
        assert_eq!(
            tracker.step(&rule, 200, false, Some(vec!["panic".into()])),
            None
        );
        assert_eq!(
            tracker.step(&rule, 210, false, Some(vec!["panic".into()])),
            None
        );

        // MCP active suppresses PendingTrigger.
        assert_eq!(
            tracker.step(&rule, 500, true, Some(vec!["panic".into()])),
            None
        );
        // After cooldown elapsed and MCP idle, 2 hits fire again.
        assert_eq!(
            tracker.step(&rule, 510, false, Some(vec!["panic".into()])),
            None
        );
        assert_eq!(
            tracker.step(&rule, 520, false, Some(vec!["panic".into()])),
            Some((AlertState::Triggered, vec!["panic".into()]))
        );
    }

    #[tokio::test]
    async fn curl_dispatcher_sends_hmac_header_and_retries_on_500() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                captured.push(req);
                let resp = if idx == 0 {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                };
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            captured
        });

        let job = WebhookJob {
            rule: WebhookRule {
                id: "test-rule".into(),
                name: "Test Rule".into(),
                keywords: vec!["panic".into()],
                url: format!("http://127.0.0.1:{}/hook", addr.port()),
                auth_header: Some("Bearer super-secret-token".into()),
                hmac_secret: Some("hmac-key".into()),
                ..WebhookRule::default()
            },
            state: AlertState::Triggered,
            matched_terms: vec!["panic".into()],
            ocr_text: "Kernel panic - not syncing".into(),
            ts: 1_795_900_000,
            frame_id: None,
            capture_id: Some(77),
        };

        let entry = dispatch_webhook_with_retry(&job, None, true, false).await;
        let requests = server.await.unwrap();
        assert!(entry.ok, "expected retry to succeed: {entry:?}");
        assert_eq!(entry.status_code, Some(200));
        assert_eq!(entry.attempt, 2);
        assert_eq!(requests.len(), 2);

        let second = &requests[1];
        assert!(second.contains("Authorization: Bearer super-secret-token"));
        assert!(second.contains("X-GLKVM-State: triggered"));
        assert!(second.contains("X-GLKVM-Rule-Id: test-rule"));

        let body_start = second.find("\r\n\r\n").unwrap() + 4;
        let body_bytes = &second.as_bytes()[body_start..];
        let expected_sig = format!("sha256={}", hmac_sha256_hex(b"hmac-key", body_bytes));
        assert!(second.contains(&format!("X-GLKVM-Signature-256: {expected_sig}")));
    }

    #[tokio::test]
    async fn curl_dispatcher_sends_discord_multipart_with_jpeg() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            sock.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            req
        });

        let job = WebhookJob {
            rule: WebhookRule {
                id: "dc-test".into(),
                name: "Discord Test".into(),
                integration: glkvm_core::webhooks::WebhookIntegration::Discord,
                keywords: vec!["panic".into()],
                url: format!("http://127.0.0.1:{}/webhook", addr.port()),
                include_thumbnail: true,
                ..WebhookRule::default()
            },
            state: AlertState::Triggered,
            matched_terms: vec!["panic".into()],
            ocr_text: "Kernel panic on CPU 0".into(),
            ts: 1_795_900_000,
            frame_id: None,
            capture_id: Some(88),
        };

        let jpg = b"\xff\xd8\xff\xe0FAKEJPEG";
        let entry = dispatch_webhook_with_retry(&job, Some(jpg), false, false).await;
        let raw_req = server.await.unwrap();
        assert!(entry.ok, "expected multipart 204 success: {entry:?}");
        assert_eq!(entry.status_code, Some(204));
        assert!(entry.include_thumbnail);
        assert!(raw_req.contains("multipart/form-data"));
        assert!(raw_req.contains("name=\"payload_json\""));
        assert!(raw_req.contains("attachment://capture.jpg"));
        assert!(raw_req.contains("name=\"files[0]\"; filename=\"capture.jpg\""));
    }
}
