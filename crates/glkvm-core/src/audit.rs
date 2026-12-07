use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_ACTIVITY_BYTES: u64 = 1_048_576;
const RETAIN_ACTIVITY_LINES: usize = 1_500;

static NEXT_ACTIVITY_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Serialize, Deserialize)]
struct AuditEntry {
    ts: String,
    tool: String,
    action: String,
    reason: String,
    ok: bool,
    detail: String,
}

/// Structured AI MCP interaction record stored in `/userdata/glkvm-mcp/activity.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityEntry {
    pub id: u64,
    pub ts: String,
    pub ts_unix: i64,
    pub session_id: String,
    pub client_name: String,
    pub tool: String,
    pub summary: String,
    pub duration_ms: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub destructive: bool,
}

/// Logical MCP session grouping adjacent tool calls from the same client/session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpSessionGroup {
    pub group_id: String,
    pub session_id: String,
    pub client_name: String,
    pub date: String,
    pub start_ts: i64,
    pub end_ts: i64,
    pub duration_sec: i64,
    pub action_count: usize,
    pub error_count: usize,
    pub destructive_count: usize,
    pub total_duration_ms: u64,
    pub tools: Vec<String>,
    pub entries: Vec<ActivityEntry>,
}

/// Allocate a monotonically increasing activity entry ID seeded by current millisecond timestamp.
pub fn next_activity_id() -> u64 {
    let base = (Utc::now().timestamp_millis().max(0) as u64) << 12;
    let seq = NEXT_ACTIVITY_ID.fetch_add(1, Ordering::Relaxed) & 0x0fff;
    base | seq
}

/// Append a single JSONL audit record for destructive operations.
pub fn append_audit_log(
    path: impl AsRef<Path>,
    tool: &str,
    action: &str,
    reason: &str,
    ok: bool,
    detail: &str,
) -> Result<()> {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create audit log dir {}", parent.display()))?;
    }

    let entry = AuditEntry {
        ts: Utc::now().to_rfc3339(),
        tool: tool.to_string(),
        action: action.to_string(),
        reason: reason.to_string(),
        ok,
        detail: detail.to_string(),
    };
    let mut line = serde_json::to_string(&entry).context("serialize audit entry")?;
    line.push('\n');

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open audit log {}", path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("write audit log {}", path.display()))?;
    Ok(())
}

/// Append one MCP interaction record to the bounded rolling JSONL activity log (`<= 1 MiB`).
pub fn append_activity_log(path: impl AsRef<Path>, entry: &ActivityEntry) -> Result<()> {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create activity log dir {}", parent.display()))?;
    }

    let mut line = serde_json::to_string(entry).context("serialize activity entry")?;
    line.push('\n');

    {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("open activity log {}", path.display()))?;
        file.write_all(line.as_bytes())
            .with_context(|| format!("write activity log {}", path.display()))?;
    }

    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > MAX_ACTIVITY_BYTES {
            let _ = trim_jsonl_tail(path, RETAIN_ACTIVITY_LINES);
        }
    }
    Ok(())
}

fn trim_jsonl_tail(path: &Path, keep_lines: usize) -> Result<()> {
    let raw = std::fs::read_to_string(path)?;
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(keep_lines);
    let mut out = lines[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, out.as_bytes())?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Read newest-first activity entries, merging rolling `activity.jsonl` and destructive `audit.log`.
pub fn read_activity_entries(
    activity_path: impl AsRef<Path>,
    destructive_audit_path: impl AsRef<Path>,
    limit: usize,
) -> Vec<ActivityEntry> {
    let mut entries = Vec::new();

    if let Ok(raw) = std::fs::read_to_string(activity_path.as_ref()) {
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<ActivityEntry>(trimmed) {
                entries.push(parsed);
            }
        }
    }

    if let Ok(raw) = std::fs::read_to_string(destructive_audit_path.as_ref()) {
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<AuditEntry>(trimmed) {
                let ts_unix = DateTime::parse_from_rfc3339(&parsed.ts)
                    .map(|dt| dt.timestamp())
                    .unwrap_or(0);
                // Avoid duplicating destructive entries if already logged in activity.jsonl.
                let already_present = entries.iter().any(|e| {
                    e.destructive
                        && e.tool == parsed.tool
                        && (e.ts_unix - ts_unix).abs() <= 2
                        && e.ok == parsed.ok
                });
                if !already_present {
                    entries.push(ActivityEntry {
                        id: (idx as u64).saturating_add(1),
                        ts: parsed.ts,
                        ts_unix,
                        session_id: "destructive-audit".to_string(),
                        client_name: "mcp-client".to_string(),
                        tool: parsed.tool,
                        summary: format!(
                            "{} (reason: {}, {})",
                            parsed.action, parsed.reason, parsed.detail
                        ),
                        duration_ms: 0,
                        ok: parsed.ok,
                        error: (!parsed.ok).then_some(parsed.detail),
                        destructive: true,
                    });
                }
            }
        }
    }

    entries.sort_by(|a, b| b.ts_unix.cmp(&a.ts_unix).then_with(|| b.id.cmp(&a.id)));
    entries.truncate(limit);
    entries
}

fn is_generic_session_id(session_id: &str) -> bool {
    let trimmed = session_id.trim();
    trimmed.is_empty() || trimmed == "default" || trimmed == "destructive-audit"
}

/// Group activity entries into logical MCP sessions (newest-first, entries chronological inside each session).
pub fn group_activity_sessions(entries: &[ActivityEntry]) -> Vec<McpSessionGroup> {
    if entries.is_empty() {
        return Vec::new();
    }

    let mut chronological: Vec<ActivityEntry> = entries.to_vec();
    chronological.sort_by(|a, b| a.ts_unix.cmp(&b.ts_unix).then_with(|| a.id.cmp(&b.id)));

    struct OpenGroup {
        session_id: String,
        client_name: String,
        start_ts: i64,
        end_ts: i64,
        error_count: usize,
        destructive_count: usize,
        total_duration_ms: u64,
        tools: Vec<String>,
        entries: Vec<ActivityEntry>,
    }

    let mut groups: Vec<OpenGroup> = Vec::new();
    for entry in chronological {
        let generic = is_generic_session_id(&entry.session_id);
        let max_gap = if generic { 300 } else { 900 };

        let match_idx = groups.iter().rposition(|g| {
            if g.session_id != entry.session_id {
                return false;
            }
            if generic && g.client_name != entry.client_name {
                return false;
            }
            entry.ts_unix.saturating_sub(g.end_ts) <= max_gap
        });

        match match_idx {
            Some(idx) => {
                let g = &mut groups[idx];
                g.end_ts = g.end_ts.max(entry.ts_unix);
                if !entry.ok {
                    g.error_count += 1;
                }
                if entry.destructive {
                    g.destructive_count += 1;
                }
                g.total_duration_ms = g.total_duration_ms.saturating_add(entry.duration_ms);
                if !g.tools.iter().any(|t| t == &entry.tool) {
                    g.tools.push(entry.tool.clone());
                }
                g.entries.push(entry);
            }
            None => {
                let tools = vec![entry.tool.clone()];
                let error_count = usize::from(!entry.ok);
                let destructive_count = usize::from(entry.destructive);
                let start_ts = entry.ts_unix;
                let total_duration_ms = entry.duration_ms;
                let session_id = entry.session_id.clone();
                let client_name = entry.client_name.clone();
                groups.push(OpenGroup {
                    session_id,
                    client_name,
                    start_ts,
                    end_ts: start_ts,
                    error_count,
                    destructive_count,
                    total_duration_ms,
                    tools,
                    entries: vec![entry],
                });
            }
        }
    }

    let mut out: Vec<McpSessionGroup> = groups
        .into_iter()
        .enumerate()
        .map(|(seq, g)| {
            let short_sid: String = g
                .session_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .take(12)
                .collect();
            let sid_part = if short_sid.is_empty() {
                "sess"
            } else {
                short_sid.as_str()
            };
            let date = DateTime::from_timestamp(g.start_ts, 0)
                .unwrap_or_else(Utc::now)
                .format("%Y-%m-%d")
                .to_string();
            let duration_sec = g.end_ts.saturating_sub(g.start_ts).max(0);
            let action_count = g.entries.len();
            McpSessionGroup {
                group_id: format!("{sid_part}-{}-{seq}", g.start_ts),
                session_id: g.session_id,
                client_name: g.client_name,
                date,
                start_ts: g.start_ts,
                end_ts: g.end_ts,
                duration_sec,
                action_count,
                error_count: g.error_count,
                destructive_count: g.destructive_count,
                total_duration_ms: g.total_duration_ms,
                tools: g.tools,
                entries: g.entries,
            }
        })
        .collect();

    out.sort_by(|a, b| {
        b.end_ts
            .cmp(&a.end_ts)
            .then_with(|| b.start_ts.cmp(&a.start_ts))
            .then_with(|| b.group_id.cmp(&a.group_id))
    });
    out
}

/// Produce a compact, privacy-safe summary of an MCP tool invocation.
pub fn summarize_tool_call(tool: &str, args: &Map<String, Value>, log_typed_text: bool) -> String {
    match tool {
        "kvm_inspect" => {
            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("text");
            let mut parts = vec![format!("mode=\"{mode}\"")];
            if let Some(q) = args.get("searchText").and_then(Value::as_str) {
                parts.push(format!("searchText=\"{}\"", truncate_preview(q, 48)));
            }
            if args.get("ifChangedSince").and_then(Value::as_str).is_some() {
                parts.push("ifChangedSince".to_string());
            }
            parts.join(" ")
        }
        "kvm_input" => {
            let mut parts = Vec::new();
            if let Some(steps) = args.get("steps").and_then(Value::as_array) {
                for step in steps.iter().take(6) {
                    if let Some(obj) = step.as_object() {
                        parts.push(summarize_input_step(obj, log_typed_text));
                    }
                }
                if steps.len() > 6 {
                    parts.push(format!("+{} more", steps.len() - 6));
                }
            } else {
                parts.push(summarize_input_step(args, log_typed_text));
            }
            if let Some(v) = args.get("verify").and_then(Value::as_str) {
                parts.push(format!("verify=\"{v}\""));
            }
            parts.join(" + ")
        }
        "kvm_memory" => {
            let op = args.get("op").and_then(Value::as_str).unwrap_or("unknown");
            if let Some(q) = args.get("query").and_then(Value::as_str) {
                format!("op=\"{op}\" query=\"{}\"", truncate_preview(q, 48))
            } else if let Some(fid) = args.get("frameId").and_then(Value::as_str) {
                format!("op=\"{op}\" frameId=\"{}\"", truncate_preview(fid, 48))
            } else {
                format!("op=\"{op}\"")
            }
        }
        "kvm_power" => {
            let backend = args
                .get("backend")
                .and_then(Value::as_str)
                .unwrap_or("auto");
            let action = args.get("action").and_then(Value::as_str).unwrap_or("?");
            let confirm = args
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            format!("backend=\"{backend}\" action=\"{action}\" confirm={confirm}")
        }
        "kvm_msd" => {
            let op = args.get("op").and_then(Value::as_str).unwrap_or("status");
            let confirm = args
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(img) = args.get("image").and_then(Value::as_str) {
                format!(
                    "op=\"{op}\" image=\"{}\" confirm={confirm}",
                    truncate_preview(img, 40)
                )
            } else {
                format!("op=\"{op}\" confirm={confirm}")
            }
        }
        "kvm_media" => {
            let op = args.get("op").and_then(Value::as_str).unwrap_or("status");
            let backend = args
                .get("backend")
                .and_then(Value::as_str)
                .unwrap_or("auto");
            format!("op=\"{op}\" backend=\"{backend}\"")
        }
        other => format!("tool=\"{other}\""),
    }
}

fn summarize_input_step(step: &Map<String, Value>, log_typed_text: bool) -> String {
    let action = step.get("action").and_then(Value::as_str).unwrap_or("step");
    match action {
        "type" => {
            let text = step.get("text").and_then(Value::as_str).unwrap_or("");
            if log_typed_text {
                format!("type=\"{}\"", truncate_preview(text, 40))
            } else {
                format!("type=<{} chars masked>", text.chars().count())
            }
        }
        "keys" => {
            let keys: Vec<&str> = step
                .get("keys")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            format!("keys([{}])", keys.join(","))
        }
        "click_text" => {
            let text = step.get("text").and_then(Value::as_str).unwrap_or("");
            format!("click_text(\"{}\")", truncate_preview(text, 32))
        }
        "click" | "move" => {
            let x = step.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let y = step.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            format!("{action}({x:.3},{y:.3})")
        }
        "move_relative" => {
            let dx = step.get("deltaX").and_then(Value::as_i64).unwrap_or(0);
            let dy = step.get("deltaY").and_then(Value::as_i64).unwrap_or(0);
            format!("move_relative({dx},{dy})")
        }
        "scroll" => {
            let dy = step.get("deltaY").and_then(Value::as_i64).unwrap_or(0);
            format!("scroll(dy={dy})")
        }
        "wait_ms" => {
            let ms = step.get("ms").and_then(Value::as_u64).unwrap_or(0);
            format!("wait_ms({ms})")
        }
        other => other.to_string(),
    }
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let escaped = s.replace('\n', "\\n").replace('\r', "\\r");
    if escaped.chars().count() <= max_chars {
        return escaped;
    }
    let prefix: String = escaped.chars().take(max_chars).collect();
    format!("{prefix}...")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn summarizes_and_masks_typed_text_by_default() {
        let single: Map<String, Value> = serde_json::from_value(json!({
            "action": "type",
            "text": "my-secret-password"
        }))
        .unwrap();
        assert_eq!(
            summarize_tool_call("kvm_input", &single, false),
            "type=<18 chars masked>"
        );
        assert_eq!(
            summarize_tool_call("kvm_input", &single, true),
            "type=\"my-secret-password\""
        );

        let batch: Map<String, Value> = serde_json::from_value(json!({
            "steps": [
                { "action": "click_text", "text": "Password" },
                { "action": "type", "text": "hunter2" },
                { "action": "keys", "keys": ["Enter"] }
            ],
            "verify": "diff"
        }))
        .unwrap();
        let summary = summarize_tool_call("kvm_input", &batch, false);
        assert!(summary.contains("click_text(\"Password\")"));
        assert!(summary.contains("type=<7 chars masked>"));
        assert!(!summary.contains("hunter2"));
        assert!(summary.contains("keys([Enter])"));
        assert!(summary.contains("verify=\"diff\""));
    }

    #[test]
    fn activity_log_appends_merges_and_trims() {
        let dir = std::env::temp_dir().join(format!("glkvm-audit-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let activity_path = dir.join("activity.jsonl");
        let audit_path = dir.join("audit.log");

        append_audit_log(&audit_path, "kvm_power", "Atx:Reset", "test", true, "ok").unwrap();
        for i in 0..5 {
            append_activity_log(
                &activity_path,
                &ActivityEntry {
                    id: i + 1,
                    ts: Utc::now().to_rfc3339(),
                    ts_unix: 1_700_000_000 + i as i64,
                    session_id: "sess-1".to_string(),
                    client_name: "antigravity".to_string(),
                    tool: "kvm_inspect".to_string(),
                    summary: "mode=\"text\"".to_string(),
                    duration_ms: 240,
                    ok: true,
                    error: None,
                    destructive: false,
                },
            )
            .unwrap();
        }

        let entries = read_activity_entries(&activity_path, &audit_path, 20);
        assert_eq!(entries.len(), 6);
        assert!(entries
            .iter()
            .any(|e| e.destructive && e.tool == "kvm_power"));
        assert_eq!(entries[0].tool, "kvm_power"); // newest timestamp (Utc::now > 1_700_000_004)

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn mk_entry(
        id: u64,
        ts_unix: i64,
        session_id: &str,
        client_name: &str,
        tool: &str,
        ok: bool,
        destructive: bool,
    ) -> ActivityEntry {
        let ts = DateTime::from_timestamp(ts_unix, 0).unwrap().to_rfc3339();
        ActivityEntry {
            id,
            ts,
            ts_unix,
            session_id: session_id.to_string(),
            client_name: client_name.to_string(),
            tool: tool.to_string(),
            summary: format!("{tool} call"),
            duration_ms: 120,
            ok,
            error: (!ok).then(|| "failed".to_string()),
            destructive,
        }
    }

    #[test]
    fn groups_sessions_by_id_gap_and_client() {
        let entries = vec![
            // Session A (two calls 10s apart)
            mk_entry(
                1,
                1_700_000_000,
                "sess-alpha",
                "argo",
                "kvm_inspect",
                true,
                false,
            ),
            mk_entry(
                2,
                1_700_000_010,
                "sess-alpha",
                "argo",
                "kvm_input",
                false,
                false,
            ),
            // Same session-alpha after > 900s idle gap -> separate group
            mk_entry(
                3,
                1_700_001_000,
                "sess-alpha",
                "argo",
                "kvm_power",
                true,
                true,
            ),
            // Distinct session B interleaved in time
            mk_entry(
                4,
                1_700_000_005,
                "sess-beta",
                "claude",
                "kvm_memory",
                true,
                false,
            ),
            // Generic "default" splits on > 300s gap and on client_name change
            mk_entry(
                5,
                1_700_000_100,
                "default",
                "cli-a",
                "kvm_inspect",
                true,
                false,
            ),
            mk_entry(
                6,
                1_700_000_200,
                "default",
                "cli-b",
                "kvm_inspect",
                true,
                false,
            ),
            mk_entry(
                7,
                1_700_000_600,
                "default",
                "cli-a",
                "kvm_inspect",
                true,
                false,
            ),
        ];

        let groups = group_activity_sessions(&entries);
        // Expected groups:
        // 1. sess-alpha @ 1700001000 (1 entry, destructive=1)
        // 2. default/cli-a @ 1700000600 (1 entry)
        // 3. default/cli-b @ 1700000200 (1 entry)
        // 4. default/cli-a @ 1700000100 (1 entry)
        // 5. sess-alpha @ 1700000000..1700000010 (2 entries, errors=1, tools=[kvm_inspect, kvm_input])
        // 6. sess-beta @ 1700000005 (1 entry)
        assert_eq!(groups.len(), 6);
        assert_eq!(groups[0].session_id, "sess-alpha");
        assert_eq!(groups[0].start_ts, 1_700_001_000);
        assert_eq!(groups[0].destructive_count, 1);
        assert_eq!(groups[0].date, "2023-11-14");

        let alpha_first = groups
            .iter()
            .find(|g| g.session_id == "sess-alpha" && g.start_ts == 1_700_000_000)
            .unwrap();
        assert_eq!(alpha_first.action_count, 2);
        assert_eq!(alpha_first.error_count, 1);
        assert_eq!(alpha_first.duration_sec, 10);
        assert_eq!(alpha_first.total_duration_ms, 240);
        assert_eq!(alpha_first.tools, vec!["kvm_inspect", "kvm_input"]);
        assert_eq!(alpha_first.entries[0].id, 1);
        assert_eq!(alpha_first.entries[1].id, 2);
    }
}
