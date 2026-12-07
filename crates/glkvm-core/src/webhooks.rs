//! Smart OCR keyword webhook rules, matching, SSRF validation, payload rendering, HMAC-SHA256,
//! and bounded alert delivery history (`alerts.jsonl`).

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::Utc;
use regex_automata::nfa::thompson::{self, pikevm::PikeVM};
use regex_automata::util::syntax;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Default rolling JSONL delivery history log for OCR webhook alerts (`ext4`).
pub const DEFAULT_ALERTS_LOG_PATH: &str = "/userdata/glkvm-mcp/alerts.jsonl";

const MAX_ALERTS_BYTES: u64 = 512 * 1024;
const RETAIN_ALERTS_LINES: usize = 300;
const MAX_WEBHOOK_RULES: usize = 20;
const MAX_KEYWORDS_PER_RULE: usize = 20;
const MAX_EXCERPT_CHARS: usize = 500;

static NEXT_ALERT_ID: AtomicU64 = AtomicU64::new(1);

/// Destination platform preset for alert formatting and transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WebhookIntegration {
    /// Generic JSON or user-defined body template (backwards-compatible default).
    #[default]
    Custom,
    /// Discord webhook embed + optional multipart JPEG attachment.
    Discord,
    /// Telegram Bot API (`sendMessage` / `sendPhoto`).
    Telegram,
    /// Slack incoming webhook attachment.
    Slack,
    /// ntfy push notification + optional raw JPEG image body.
    Ntfy,
    /// Gotify application message (`X-Gotify-Key`).
    Gotify,
}

/// How a rule's configured keywords match OCR text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WebhookMatchMode {
    /// Fires when at least one keyword matches (`OR`).
    #[default]
    AnyOf,
    /// Fires only when every configured keyword matches (`AND`).
    AllOf,
    /// Like `AnyOf`, plus tolerates Levenshtein edit distance `<= 1` on keywords `>= 6` chars.
    Fuzzy,
    /// Matches linear-time regular expression patterns (`OR`, one pattern per line).
    Regex,
}

/// Persisted webhook rule configuration stored inside `/etc/kvmd/user/mcp/config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WebhookRule {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub integration: WebhookIntegration,
    pub enabled: bool,
    pub keywords: Vec<String>,
    pub match_mode: WebhookMatchMode,
    pub ignore_case: bool,
    pub cooldown_sec: u64,
    pub min_consecutive: u8,
    pub notify_resolved: bool,
    pub ignore_during_mcp: bool,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_header: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hmac_secret: Option<String>,
    pub include_thumbnail: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_template: Option<String>,
}

impl Default for WebhookRule {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            integration: WebhookIntegration::Custom,
            enabled: true,
            keywords: Vec::new(),
            match_mode: WebhookMatchMode::AnyOf,
            ignore_case: true,
            cooldown_sec: 300,
            min_consecutive: 1,
            notify_resolved: false,
            ignore_during_mcp: true,
            url: String::new(),
            target: None,
            auth_header: None,
            hmac_secret: None,
            include_thumbnail: false,
            body_template: None,
        }
    }
}

impl WebhookRule {
    /// Normalize fields and enforce safe bounds (`cooldown_sec`, `min_consecutive`, keywords, URL).
    pub fn normalize_and_validate(&mut self) -> Result<()> {
        self.id = self.id.trim().to_string();
        if self.id.is_empty() || self.id.len() > 64 {
            bail!("rule id must be 1..=64 characters");
        }
        if !self
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("rule id may contain only ASCII letters, digits, '-' or '_'");
        }

        self.name = self.name.trim().to_string();
        if self.name.is_empty() || self.name.len() > 80 {
            bail!("rule name must be 1..=80 characters");
        }

        let max_kw_len = if self.match_mode == WebhookMatchMode::Regex {
            256
        } else {
            120
        };
        let mut cleaned_kw = Vec::new();
        for kw in &self.keywords {
            let trimmed = kw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() > max_kw_len {
                bail!("pattern too long (max {max_kw_len} chars)");
            }
            if self.match_mode == WebhookMatchMode::Regex {
                compile_safe_regex(trimmed, self.ignore_case)
                    .with_context(|| format!("invalid regex pattern '{trimmed}'"))?;
            }
            if !cleaned_kw.iter().any(|existing| existing == trimmed) {
                cleaned_kw.push(trimmed.to_string());
            }
        }
        if cleaned_kw.is_empty() {
            bail!("at least one keyword or pattern is required");
        }
        if cleaned_kw.len() > MAX_KEYWORDS_PER_RULE {
            bail!("at most {MAX_KEYWORDS_PER_RULE} entries per rule are allowed");
        }
        self.keywords = cleaned_kw;

        self.cooldown_sec = self.cooldown_sec.clamp(5, 86_400);
        self.min_consecutive = self.min_consecutive.clamp(1, 5);

        self.target = self
            .target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.len() > 64 || s.chars().any(|c| c.is_control() || c.is_whitespace()) {
                    bail!("target contains invalid characters or exceeds 64 chars");
                }
                Ok(s.to_string())
            })
            .transpose()?;

        self.auth_header = self
            .auth_header
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.len() > 512 || s.chars().any(|c| c == '\r' || c == '\n' || c.is_control()) {
                    bail!("auth token/header contains invalid characters or exceeds 512 bytes");
                }
                Ok(s.to_string())
            })
            .transpose()?;

        match self.integration {
            WebhookIntegration::Telegram => {
                self.url = "https://api.telegram.org".to_string();
                let chat_id = self
                    .target
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .context("Telegram Chat ID is required")?;
                if !chat_id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '@')
                {
                    bail!("Telegram Chat ID must use digits, letters, '-', '_', or '@'");
                }
                let bot_token = self
                    .auth_header
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .context("Telegram Bot Token is required")?;
                if bot_token.len() > 256
                    || bot_token.chars().any(|c| {
                        c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#' | '@')
                    })
                {
                    bail!("Telegram Bot Token contains invalid URL characters");
                }
            }
            WebhookIntegration::Gotify => {
                self.url = self.url.trim().to_string();
                validate_webhook_url(&self.url)?;
                let app_token = self
                    .auth_header
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .context("Gotify App Token is required")?;
                if app_token.len() > 256 || app_token.chars().any(|c| c.is_whitespace()) {
                    bail!("Gotify App Token must not contain whitespace or exceed 256 chars");
                }
            }
            WebhookIntegration::Custom
            | WebhookIntegration::Discord
            | WebhookIntegration::Slack
            | WebhookIntegration::Ntfy => {
                self.url = self.url.trim().to_string();
                validate_webhook_url(&self.url)?;
            }
        }

        self.hmac_secret = self
            .hmac_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.len() > 512 || s.chars().any(|c| c.is_control()) {
                    bail!("hmacSecret contains invalid characters or exceeds 512 bytes");
                }
                Ok(s.to_string())
            })
            .transpose()?;

        self.body_template = self
            .body_template
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.len() > 4096 {
                    bail!("bodyTemplate exceeds 4096 bytes");
                }
                Ok(s.to_string())
            })
            .transpose()?;

        Ok(())
    }
}

/// Validate maximum number of rules.
pub fn validate_rule_count(count: usize) -> Result<()> {
    if count > MAX_WEBHOOK_RULES {
        bail!("at most {MAX_WEBHOOK_RULES} webhook rules are supported");
    }
    Ok(())
}

/// Sanitized public view of a rule returned to the WebUI (never exposes secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookRuleView {
    pub id: String,
    pub name: String,
    pub integration: WebhookIntegration,
    pub enabled: bool,
    pub keywords: Vec<String>,
    pub match_mode: WebhookMatchMode,
    pub ignore_case: bool,
    pub cooldown_sec: u64,
    pub min_consecutive: u8,
    pub notify_resolved: bool,
    pub ignore_during_mcp: bool,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub has_auth_header: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_header_preview: Option<String>,
    pub has_hmac_secret: bool,
    pub include_thumbnail: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_template: Option<String>,
}

fn mask_secret_tail(val: &str) -> String {
    let chars: Vec<char> = val.chars().collect();
    if chars.len() >= 10 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("••••{tail}")
    } else {
        "••••".to_string()
    }
}

fn mask_scheme_and_secret(val: &str) -> String {
    let trimmed = val.trim();
    for prefix in ["Bearer ", "Basic ", "Token "] {
        if let Some(head) = trimmed.get(..prefix.len()) {
            if head.eq_ignore_ascii_case(prefix) {
                let rest = trimmed[prefix.len()..].trim();
                return format!("{head}{}", mask_secret_tail(rest));
            }
        }
    }
    mask_secret_tail(trimmed)
}

/// Produce a safe display preview of a stored auth header or token without exposing the secret.
pub fn mask_auth_preview(raw: &str, integration: WebhookIntegration) -> String {
    let trimmed = raw.trim();
    match integration {
        WebhookIntegration::Custom => {
            if let Some((name, val)) = trimmed.split_once(':') {
                format!("{}: {}", name.trim(), mask_scheme_and_secret(val))
            } else {
                format!("Authorization: {}", mask_scheme_and_secret(trimmed))
            }
        }
        WebhookIntegration::Ntfy => {
            if let Some((name, val)) = trimmed.split_once(':') {
                format!("{}: {}", name.trim(), mask_scheme_and_secret(val))
            } else {
                mask_scheme_and_secret(trimmed)
            }
        }
        WebhookIntegration::Discord
        | WebhookIntegration::Telegram
        | WebhookIntegration::Slack
        | WebhookIntegration::Gotify => mask_secret_tail(trimmed),
    }
}

impl From<&WebhookRule> for WebhookRuleView {
    fn from(r: &WebhookRule) -> Self {
        let auth_preview = r
            .auth_header
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| mask_auth_preview(s, r.integration));
        Self {
            id: r.id.clone(),
            name: r.name.clone(),
            integration: r.integration,
            enabled: r.enabled,
            keywords: r.keywords.clone(),
            match_mode: r.match_mode,
            ignore_case: r.ignore_case,
            cooldown_sec: r.cooldown_sec,
            min_consecutive: r.min_consecutive,
            notify_resolved: r.notify_resolved,
            ignore_during_mcp: r.ignore_during_mcp,
            url: r.url.clone(),
            target: r.target.clone(),
            has_auth_header: auth_preview.is_some(),
            auth_header_preview: auth_preview,
            has_hmac_secret: r.hmac_secret.as_ref().is_some_and(|s| !s.is_empty()),
            include_thumbnail: r.include_thumbnail,
            body_template: r.body_template.clone(),
        }
    }
}

/// Alert state emitted on edge transitions or tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertState {
    Triggered,
    Resolved,
    Test,
}

impl AlertState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Triggered => "triggered",
            Self::Resolved => "resolved",
            Self::Test => "test",
        }
    }
}

/// One webhook delivery record persisted in `/userdata/glkvm-mcp/alerts.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertDeliveryEntry {
    pub id: u64,
    pub ts: i64,
    pub rule_id: String,
    pub rule_name: String,
    pub state: AlertState,
    #[serde(default)]
    pub matched_terms: Vec<String>,
    #[serde(default)]
    pub excerpt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub duration_ms: u64,
    pub include_thumbnail: bool,
    pub attempt: u8,
}

/// Metadata used to render either the default JSON payload or a user-supplied `body_template`.
#[derive(Debug, Clone)]
pub struct WebhookPayloadContext<'a> {
    pub rule_id: &'a str,
    pub rule_name: &'a str,
    pub state: AlertState,
    pub matched_terms: &'a [String],
    pub excerpt: &'a str,
    pub ts: i64,
    pub ts_iso: &'a str,
    pub frame_id: Option<&'a str>,
    pub capture_id: Option<i64>,
    pub device: &'a str,
    pub thumbnail_base64: Option<&'a str>,
}

/// Validate a webhook destination URL against SSRF targets and malformed schemes.
/// Allows public `http`/`https` endpoints and private LAN hosts (e.g. `192.168.x.x`, `10.x.x.x`)
/// for self-hosted automation tools, while blocking loopback, link-local metadata, and bad schemes.
pub fn validate_webhook_url(raw: &str) -> Result<()> {
    let url = raw.trim();
    if url.is_empty() || url.len() > 2048 {
        bail!("webhook URL must be 1..=2048 characters");
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("webhook URL must not contain whitespace or control characters");
    }

    let rest = if let Some(r) = url.strip_prefix("https://") {
        r
    } else if let Some(r) = url.strip_prefix("http://") {
        r
    } else {
        bail!("webhook URL must start with http:// or https://");
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        bail!("webhook URL is missing host");
    }
    if authority.contains('@') {
        bail!("webhook URL must not include embedded credentials");
    }

    let host = extract_host_from_authority(authority)?;
    let lower = host.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "metadata.google.internal"
        || lower == "instance-data"
    {
        bail!("loopback or metadata hostnames are not permitted");
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            bail!("loopback, unspecified, link-local, or multicast IP {ip} is not permitted");
        }
    }

    Ok(())
}

fn extract_host_from_authority(authority: &str) -> Result<&str> {
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(end) = after_bracket.find(']') else {
            bail!("unclosed IPv6 host bracket in webhook URL");
        };
        let host = &after_bracket[..end];
        if host.is_empty() {
            bail!("empty IPv6 host in webhook URL");
        }
        let trailing = &after_bracket[end + 1..];
        if let Some(port_str) = trailing.strip_prefix(':') {
            parse_valid_port(port_str)?;
        } else if !trailing.is_empty() {
            bail!("invalid authority in webhook URL");
        }
        return Ok(host);
    }

    let host = if let Some((h, port_str)) = authority.rsplit_once(':') {
        parse_valid_port(port_str)?;
        h
    } else {
        authority
    };
    if host.is_empty() {
        bail!("webhook URL is missing host");
    }
    Ok(host)
}

fn parse_valid_port(port_str: &str) -> Result<u16> {
    let port: u16 = port_str
        .parse()
        .with_context(|| format!("invalid port '{port_str}' in webhook URL"))?;
    if port == 0 {
        bail!("port 0 is not permitted");
    }
    Ok(port)
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_v4(mapped);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ipv6_unicast_link_local(v6)
        }
    }
}

fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    v4.is_loopback()
        || v4.is_unspecified()
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.is_broadcast()
}

fn is_ipv6_unicast_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

/// Build a bounded linear-time NFA PikeVM regex matcher (no backtracking).
pub fn compile_safe_regex(pattern: &str, ignore_case: bool) -> Result<PikeVM> {
    if pattern.trim().is_empty() {
        bail!("regex pattern must not be empty");
    }
    PikeVM::builder()
        .syntax(
            syntax::Config::new()
                .unicode(false)
                .case_insensitive(ignore_case),
        )
        .thompson(thompson::Config::new().nfa_size_limit(Some(64 * 1024)))
        .build(pattern)
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Evaluate whether `ocr_text` matches `rule`, returning the list of matched terms/captures.
pub fn evaluate_rule_match(rule: &WebhookRule, ocr_text: &str) -> Option<Vec<String>> {
    if !rule.enabled || rule.keywords.is_empty() || ocr_text.trim().is_empty() {
        return None;
    }

    if rule.match_mode == WebhookMatchMode::Regex {
        let mut matched = Vec::new();
        for pattern in &rule.keywords {
            let Ok(re) = compile_safe_regex(pattern, rule.ignore_case) else {
                continue;
            };
            let mut cache = re.create_cache();
            if let Some(m) = re.find(&mut cache, ocr_text) {
                let raw = ocr_text[m.start()..m.end()].trim();
                let label = if raw.is_empty() {
                    pattern.clone()
                } else {
                    raw.chars().take(80).collect()
                };
                if !matched.iter().any(|existing| existing == &label) {
                    matched.push(label);
                }
            }
        }
        return if matched.is_empty() {
            None
        } else {
            Some(matched)
        };
    }

    let haystack = if rule.ignore_case {
        ocr_text.to_lowercase()
    } else {
        ocr_text.to_string()
    };

    let words: Vec<&str> = if rule.match_mode == WebhookMatchMode::Fuzzy {
        haystack
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
            .filter(|w| !w.is_empty())
            .collect()
    } else {
        Vec::new()
    };

    let mut matched = Vec::new();
    for kw in &rule.keywords {
        let needle = if rule.ignore_case {
            kw.to_lowercase()
        } else {
            kw.clone()
        };
        if needle.is_empty() {
            continue;
        }
        let exact_hit = haystack.contains(&needle);
        let fuzzy_hit = if !exact_hit
            && rule.match_mode == WebhookMatchMode::Fuzzy
            && !needle.contains(char::is_whitespace)
            && needle.chars().count() >= 6
        {
            words
                .iter()
                .any(|w| bounded_levenshtein_at_most_one(w, &needle))
        } else {
            false
        };

        if exact_hit || fuzzy_hit {
            matched.push(kw.clone());
        }
    }

    match rule.match_mode {
        WebhookMatchMode::AnyOf | WebhookMatchMode::Fuzzy | WebhookMatchMode::Regex => {
            if matched.is_empty() {
                None
            } else {
                Some(matched)
            }
        }
        WebhookMatchMode::AllOf => {
            if matched.len() == rule.keywords.len() {
                Some(matched)
            } else {
                None
            }
        }
    }
}

/// Fast exact check for Levenshtein edit distance `<= 1` between two short strings.
pub fn bounded_levenshtein_at_most_one(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let (shorter, longer) = if ac.len() <= bc.len() {
        (&ac[..], &bc[..])
    } else {
        (&bc[..], &ac[..])
    };
    let diff = longer.len() - shorter.len();
    if diff > 1 {
        return false;
    }
    if diff == 0 {
        let mismatches = shorter
            .iter()
            .zip(longer.iter())
            .filter(|(x, y)| x != y)
            .count();
        return mismatches <= 1;
    }
    let mut i = 0usize;
    let mut j = 0usize;
    let mut skipped = false;
    while i < shorter.len() && j < longer.len() {
        if shorter[i] == longer[j] {
            i += 1;
            j += 1;
        } else if !skipped {
            skipped = true;
            j += 1;
        } else {
            return false;
        }
    }
    true
}

/// Build a compact single-block excerpt (`<= 500` chars) around the first matched term.
pub fn build_excerpt(ocr_text: &str, matched_terms: &[String], ignore_case: bool) -> String {
    let normalized = ocr_text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return String::new();
    }
    if normalized.chars().count() <= MAX_EXCERPT_CHARS {
        return normalized;
    }

    let haystack = if ignore_case {
        normalized.to_lowercase()
    } else {
        normalized.clone()
    };

    let match_byte = matched_terms
        .iter()
        .filter_map(|kw| {
            let needle = if ignore_case {
                kw.to_lowercase()
            } else {
                kw.clone()
            };
            haystack.find(&needle)
        })
        .min()
        .unwrap_or(0);

    let char_pos = normalized[..match_byte.min(normalized.len())]
        .chars()
        .count();
    let chars: Vec<char> = normalized.chars().collect();
    let start = char_pos.saturating_sub(120);
    let end = (start + MAX_EXCERPT_CHARS).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push_str("...");
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push_str("...");
    }
    out
}

/// Render either a user-supplied `body_template` or the default structured JSON webhook payload.
pub fn render_webhook_payload(
    rule: &WebhookRule,
    ctx: &WebhookPayloadContext<'_>,
) -> Result<(Vec<u8>, &'static str)> {
    if let Some(tpl) = rule.body_template.as_deref().filter(|s| !s.is_empty()) {
        let trimmed = tpl.trim_start();
        let is_json = trimmed.starts_with('{') || trimmed.starts_with('[');
        let matched_csv = ctx.matched_terms.join(", ");
        let matched_json = serde_json::to_string(ctx.matched_terms)?;
        let excerpt_json = serde_json::to_string(ctx.excerpt)?;
        let frame_str = ctx.frame_id.unwrap_or("");
        let capture_str = ctx.capture_id.map(|id| id.to_string()).unwrap_or_default();
        let thumb_b64 = ctx.thumbnail_base64.unwrap_or("");
        let thumb_data_url = ctx
            .thumbnail_base64
            .map(|b64| format!("data:image/jpeg;base64,{b64}"))
            .unwrap_or_default();

        let enc = |val: &str| -> Result<String> {
            if is_json {
                json_escape_inner(val)
            } else {
                Ok(val.to_string())
            }
        };

        let mut rendered = tpl.to_string();
        let replacements = [
            ("{{matchedTermsJson}}", matched_json),
            ("{{excerptJson}}", excerpt_json),
            ("{{rule}}", enc(ctx.rule_name)?),
            ("{{ruleId}}", enc(ctx.rule_id)?),
            ("{{state}}", enc(ctx.state.as_str())?),
            ("{{matchedTerms}}", enc(&matched_csv)?),
            ("{{excerpt}}", enc(ctx.excerpt)?),
            ("{{ts}}", ctx.ts.to_string()),
            ("{{tsIso}}", enc(ctx.ts_iso)?),
            ("{{frameId}}", enc(frame_str)?),
            ("{{captureId}}", capture_str),
            ("{{device}}", enc(ctx.device)?),
            ("{{thumbnailBase64}}", enc(thumb_b64)?),
            ("{{thumbnailDataUrl}}", enc(&thumb_data_url)?),
        ];
        for (token, value) in replacements {
            rendered = rendered.replace(token, &value);
        }
        let content_type = if is_json {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        };
        return Ok((rendered.into_bytes(), content_type));
    }

    let mut payload = json!({
        "event": "ocr_keyword_alert",
        "state": ctx.state.as_str(),
        "ruleId": ctx.rule_id,
        "ruleName": ctx.rule_name,
        "matchedTerms": ctx.matched_terms,
        "excerpt": ctx.excerpt,
        "ts": ctx.ts,
        "tsIso": ctx.ts_iso,
        "frameId": ctx.frame_id,
        "captureId": ctx.capture_id,
        "device": ctx.device,
    });
    if let (Some(b64), Value::Object(map)) = (ctx.thumbnail_base64, &mut payload) {
        map.insert("thumbnailMime".to_string(), json!("image/jpeg"));
        map.insert("thumbnailBase64".to_string(), json!(b64));
    }
    Ok((serde_json::to_vec(&payload)?, "application/json"))
}

fn json_escape_inner(raw: &str) -> Result<String> {
    let quoted = serde_json::to_string(raw)?;
    Ok(quoted[1..quoted.len() - 1].to_string())
}

/// Outbound HTTP request body representation passed to `curl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookBody {
    Bytes {
        data: Vec<u8>,
        content_type: &'static str,
    },
    Multipart {
        fields: Vec<(String, Vec<u8>)>,
        file_field: String,
        filename: String,
        file_bytes: Vec<u8>,
        file_content_type: &'static str,
    },
}

/// Fully prepared provider-specific HTTP request ready to write into a `0o600` `curl -K` config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedWebhookRequest {
    pub url: String,
    pub extra_headers: Vec<(String, String)>,
    pub body: WebhookBody,
    pub sign_hmac: bool,
}

fn sanitize_header_value(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .map(|c| {
            if c == '\r' || c == '\n' || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

fn state_title_label(state: AlertState) -> &'static str {
    match state {
        AlertState::Triggered => "Alert",
        AlertState::Resolved => "Cleared",
        AlertState::Test => "Test",
    }
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let total = raw.chars().count();
    if total <= max_chars {
        return raw.to_string();
    }
    let mut out: String = raw.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn normalize_gotify_url(raw: &str) -> String {
    let (base, query) = match raw.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (raw, None),
    };
    let trimmed = base.trim_end_matches('/');
    let endpoint = if trimmed.ends_with("/message") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/message")
    };
    match query {
        Some(q) => format!("{endpoint}?{q}"),
        None => endpoint,
    }
}

/// Format an alert payload and transport method for the rule's selected integration.
pub fn prepare_webhook_request(
    rule: &WebhookRule,
    ctx: &WebhookPayloadContext<'_>,
    thumbnail_jpeg: Option<&[u8]>,
) -> Result<PreparedWebhookRequest> {
    let state_label = state_title_label(ctx.state);
    let matched_csv = ctx.matched_terms.join(", ");
    let title = format!("[{state_label}] {}", ctx.rule_name);

    match rule.integration {
        WebhookIntegration::Custom => {
            let thumb_b64 = thumbnail_jpeg.map(|b| B64.encode(b));
            let custom_ctx = WebhookPayloadContext {
                thumbnail_base64: thumb_b64.as_deref().or(ctx.thumbnail_base64),
                ..*ctx
            };
            let (data, content_type) = render_webhook_payload(rule, &custom_ctx)?;
            let mut extra_headers = vec![
                ("X-GLKVM-Event".to_string(), "ocr_keyword_alert".to_string()),
                ("X-GLKVM-State".to_string(), ctx.state.as_str().to_string()),
                ("X-GLKVM-Rule-Id".to_string(), ctx.rule_id.to_string()),
            ];
            if let Some(auth) = rule.auth_header.as_deref().filter(|s| !s.is_empty()) {
                if let Some((name, val)) = auth.split_once(':') {
                    extra_headers.push((name.trim().to_string(), val.trim().to_string()));
                } else {
                    extra_headers.push(("Authorization".to_string(), auth.to_string()));
                }
            }
            Ok(PreparedWebhookRequest {
                url: rule.url.clone(),
                extra_headers,
                body: WebhookBody::Bytes { data, content_type },
                sign_hmac: true,
            })
        }

        WebhookIntegration::Discord => {
            let color: u32 = match ctx.state {
                AlertState::Triggered => 0xdc2626,
                AlertState::Resolved => 0x16a34a,
                AlertState::Test => 0x2563eb,
            };
            let excerpt_safe = truncate_chars(ctx.excerpt, 1200).replace("```", "` ` `");
            let mut embed = json!({
                "title": truncate_chars(&title, 250),
                "color": color,
                "description": format!("**Matched:** `{matched_csv}`\n```\n{excerpt_safe}\n```"),
                "fields": [
                    { "name": "Device", "value": ctx.device, "inline": true },
                    { "name": "State", "value": ctx.state.as_str(), "inline": true }
                ],
                "timestamp": ctx.ts_iso,
            });
            if thumbnail_jpeg.is_some() {
                if let Value::Object(ref mut map) = embed {
                    map.insert(
                        "image".to_string(),
                        json!({ "url": "attachment://capture.jpg" }),
                    );
                }
            }
            let payload_bytes = serde_json::to_vec(&json!({ "embeds": [embed] }))?;
            let body = if let Some(jpg) = thumbnail_jpeg {
                WebhookBody::Multipart {
                    fields: vec![("payload_json".to_string(), payload_bytes)],
                    file_field: "files[0]".to_string(),
                    filename: "capture.jpg".to_string(),
                    file_bytes: jpg.to_vec(),
                    file_content_type: "image/jpeg",
                }
            } else {
                WebhookBody::Bytes {
                    data: payload_bytes,
                    content_type: "application/json",
                }
            };
            Ok(PreparedWebhookRequest {
                url: rule.url.clone(),
                extra_headers: Vec::new(),
                body,
                sign_hmac: false,
            })
        }

        WebhookIntegration::Telegram => {
            let token = rule
                .auth_header
                .as_deref()
                .filter(|s| !s.is_empty())
                .context("Telegram Bot Token is required")?;
            let chat_id = rule
                .target
                .as_deref()
                .filter(|s| !s.is_empty())
                .context("Telegram Chat ID is required")?;
            let plain_text = format!(
                "{title}\nDevice: {}\nMatched: {matched_csv}\nTime: {}\n\n{}",
                ctx.device, ctx.ts_iso, ctx.excerpt
            );
            if let Some(jpg) = thumbnail_jpeg {
                let caption = truncate_chars(&plain_text, 950);
                Ok(PreparedWebhookRequest {
                    url: format!("https://api.telegram.org/bot{token}/sendPhoto"),
                    extra_headers: Vec::new(),
                    body: WebhookBody::Multipart {
                        fields: vec![
                            ("chat_id".to_string(), chat_id.as_bytes().to_vec()),
                            ("caption".to_string(), caption.into_bytes()),
                        ],
                        file_field: "photo".to_string(),
                        filename: "capture.jpg".to_string(),
                        file_bytes: jpg.to_vec(),
                        file_content_type: "image/jpeg",
                    },
                    sign_hmac: false,
                })
            } else {
                let text = truncate_chars(&plain_text, 3800);
                let data = serde_json::to_vec(&json!({
                    "chat_id": chat_id,
                    "text": text,
                }))?;
                Ok(PreparedWebhookRequest {
                    url: format!("https://api.telegram.org/bot{token}/sendMessage"),
                    extra_headers: Vec::new(),
                    body: WebhookBody::Bytes {
                        data,
                        content_type: "application/json",
                    },
                    sign_hmac: false,
                })
            }
        }

        WebhookIntegration::Slack => {
            let color = match ctx.state {
                AlertState::Triggered => "#dc2626",
                AlertState::Resolved => "#16a34a",
                AlertState::Test => "#2563eb",
            };
            let excerpt_safe = truncate_chars(ctx.excerpt, 1500).replace("```", "` ` `");
            let data = serde_json::to_vec(&json!({
                "attachments": [{
                    "color": color,
                    "title": title,
                    "text": format!("*Matched:* `{matched_csv}`\n```\n{excerpt_safe}\n```"),
                    "footer": ctx.device,
                    "ts": ctx.ts,
                }]
            }))?;
            Ok(PreparedWebhookRequest {
                url: rule.url.clone(),
                extra_headers: Vec::new(),
                body: WebhookBody::Bytes {
                    data,
                    content_type: "application/json",
                },
                sign_hmac: false,
            })
        }

        WebhookIntegration::Ntfy => {
            let priority = match ctx.state {
                AlertState::Triggered => "high",
                AlertState::Resolved | AlertState::Test => "default",
            };
            let tags = match ctx.state {
                AlertState::Triggered => "rotating_light",
                AlertState::Resolved => "white_check_mark",
                AlertState::Test => "bell",
            };
            let mut extra_headers = vec![
                ("Title".to_string(), sanitize_header_value(&title, 180)),
                ("Priority".to_string(), priority.to_string()),
                ("Tags".to_string(), tags.to_string()),
            ];
            if let Some(auth) = rule.auth_header.as_deref().filter(|s| !s.is_empty()) {
                if let Some((name, val)) = auth.split_once(':') {
                    extra_headers.push((name.trim().to_string(), val.trim().to_string()));
                } else if auth.to_ascii_lowercase().starts_with("bearer ")
                    || auth.to_ascii_lowercase().starts_with("basic ")
                {
                    extra_headers.push(("Authorization".to_string(), auth.to_string()));
                } else {
                    extra_headers.push(("Authorization".to_string(), format!("Bearer {auth}")));
                }
            }
            let body = if let Some(jpg) = thumbnail_jpeg {
                let msg_header = sanitize_header_value(
                    &format!("Matched: {matched_csv} | {}", ctx.excerpt),
                    240,
                );
                extra_headers.push(("Filename".to_string(), "capture.jpg".to_string()));
                extra_headers.push(("Message".to_string(), msg_header));
                WebhookBody::Bytes {
                    data: jpg.to_vec(),
                    content_type: "image/jpeg",
                }
            } else {
                let msg = format!(
                    "Device: {}\nMatched: {matched_csv}\nTime: {}\n\n{}",
                    ctx.device, ctx.ts_iso, ctx.excerpt
                );
                WebhookBody::Bytes {
                    data: msg.into_bytes(),
                    content_type: "text/plain; charset=utf-8",
                }
            };
            Ok(PreparedWebhookRequest {
                url: rule.url.clone(),
                extra_headers,
                body,
                sign_hmac: false,
            })
        }

        WebhookIntegration::Gotify => {
            let token = rule
                .auth_header
                .as_deref()
                .filter(|s| !s.is_empty())
                .context("Gotify App Token is required")?;
            let priority = match ctx.state {
                AlertState::Triggered => 8,
                AlertState::Resolved => 4,
                AlertState::Test => 3,
            };
            let msg = format!(
                "Device: {}\nMatched: {matched_csv}\nTime: {}\n\n{}",
                ctx.device, ctx.ts_iso, ctx.excerpt
            );
            let data = serde_json::to_vec(&json!({
                "title": title,
                "message": msg,
                "priority": priority,
            }))?;
            Ok(PreparedWebhookRequest {
                url: normalize_gotify_url(&rule.url),
                extra_headers: vec![("X-Gotify-Key".to_string(), token.to_string())],
                body: WebhookBody::Bytes {
                    data,
                    content_type: "application/json",
                },
                sign_hmac: false,
            })
        }
    }
}

/// Compute lowercase hex RFC 2104 HMAC-SHA256 digest of `message` with `secret`.
pub fn hmac_sha256_hex(secret: &[u8], message: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if secret.len() > BLOCK_SIZE {
        let digest = Sha256::digest(secret);
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..secret.len()].copy_from_slice(secret);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    hex::encode(outer.finalize())
}

/// Allocate a monotonically increasing alert delivery record ID.
pub fn next_alert_id() -> u64 {
    let base = (Utc::now().timestamp_millis().max(0) as u64) << 12;
    let seq = NEXT_ALERT_ID.fetch_add(1, Ordering::Relaxed) & 0x0fff;
    base | seq
}

/// Append one webhook delivery entry to the bounded rolling JSONL log (`<= 512 KiB`).
pub fn append_alert_log(path: impl AsRef<Path>, entry: &AlertDeliveryEntry) -> Result<()> {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create alerts log dir {}", parent.display()))?;
    }

    let mut line = serde_json::to_string(entry).context("serialize alert delivery entry")?;
    line.push('\n');

    {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("open alerts log {}", path.display()))?;
        file.write_all(line.as_bytes())
            .with_context(|| format!("write alerts log {}", path.display()))?;
    }

    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > MAX_ALERTS_BYTES {
            let _ = trim_alerts_tail(path, RETAIN_ALERTS_LINES);
        }
    }
    Ok(())
}

fn trim_alerts_tail(path: &Path, keep_lines: usize) -> Result<()> {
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

/// Read up to `limit` most recent alert delivery entries (newest first).
pub fn read_alert_entries(path: impl AsRef<Path>, limit: usize) -> Result<Vec<AlertDeliveryEntry>> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read alerts log {}", path.display()))?;
    let mut entries = Vec::new();
    for line in raw.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<AlertDeliveryEntry>(trimmed) {
            entries.push(entry);
            if entries.len() >= limit {
                break;
            }
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_webhook_url_allows_public_and_lan_and_blocks_ssrf() {
        assert!(validate_webhook_url("https://hooks.slack.com/services/T000/B000/XXX").is_ok());
        assert!(validate_webhook_url("http://192.168.8.50:8123/api/webhook/ocr").is_ok());
        assert!(validate_webhook_url("http://10.0.0.12:3000/hook").is_ok());

        for bad in [
            "",
            "ftp://example.com/hook",
            "file:///etc/passwd",
            "http://127.0.0.1:8080/hook",
            "http://localhost:9000/hook",
            "http://sub.localhost/hook",
            "http://[::1]:8080/hook",
            "http://169.254.169.254/latest/meta-data",
            "http://[fe80::1]/hook",
            "https://user:pass@example.com/hook",
            "http://0.0.0.0:8080/hook",
            "https://metadata.google.internal/computeMetadata/v1/",
            "https://example.com/hook with space",
        ] {
            assert!(
                validate_webhook_url(bad).is_err(),
                "expected SSRF rejection for {bad}"
            );
        }
    }

    #[test]
    fn match_modes_cover_any_all_and_fuzzy() {
        let base = WebhookRule {
            id: "r1".into(),
            name: "Errors".into(),
            keywords: vec!["Kernel".into(), "Panic".into()],
            ..WebhookRule::default()
        };
        assert_eq!(
            evaluate_rule_match(&base, "linux kernel oops"),
            Some(vec!["Kernel".to_string()])
        );

        let all_of = WebhookRule {
            match_mode: WebhookMatchMode::AllOf,
            ..base.clone()
        };
        assert_eq!(evaluate_rule_match(&all_of, "linux kernel oops"), None);
        assert_eq!(
            evaluate_rule_match(&all_of, "Kernel PANIC - not syncing"),
            Some(vec!["Kernel".to_string(), "Panic".to_string()])
        );

        let fuzzy = WebhookRule {
            match_mode: WebhookMatchMode::Fuzzy,
            keywords: vec!["Stopped".into(), "Panic".into()],
            ..base
        };
        // 'Stoped' has edit distance 1 from 'Stopped' (len >= 6), whereas 'Pamic' (len 5) requires exact match.
        assert_eq!(
            evaluate_rule_match(&fuzzy, "VM 106 is Stoped now"),
            Some(vec!["Stopped".to_string()])
        );
        assert_eq!(evaluate_rule_match(&fuzzy, "Kernl Pamic"), None);
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_case1() {
        let key = [0x0bu8; 20];
        let msg = b"Hi There";
        assert_eq!(
            hmac_sha256_hex(&key, msg),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn render_payload_supports_default_and_escaped_custom_template() {
        let rule = WebhookRule {
            id: "disk".into(),
            name: "Disk Full".into(),
            keywords: vec!["No space left".into()],
            body_template: Some(
                r#"{"text":"[{{state}}] {{rule}}: {{excerpt}}","terms":{{matchedTermsJson}}}"#
                    .into(),
            ),
            ..WebhookRule::default()
        };
        let terms = vec!["No space left".to_string()];
        let ctx = WebhookPayloadContext {
            rule_id: "disk",
            rule_name: "Disk Full",
            state: AlertState::Triggered,
            matched_terms: &terms,
            excerpt: "write failed: \"No space left\"\non /dev/sda1",
            ts: 1_795_900_000,
            ts_iso: "2026-11-29T06:00:00Z",
            frame_id: Some("2026-11-29/1795900000000.jpg"),
            capture_id: Some(42),
            device: "glkvm",
            thumbnail_base64: Some("QUJD"),
        };
        let (bytes, ctype) = render_webhook_payload(&rule, &ctx).unwrap();
        assert_eq!(ctype, "application/json");
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            parsed["text"],
            "[triggered] Disk Full: write failed: \"No space left\"\non /dev/sda1"
        );
        assert_eq!(parsed["terms"], json!(["No space left"]));

        let default_rule = WebhookRule {
            body_template: None,
            ..rule
        };
        let (def_bytes, _) = render_webhook_payload(&default_rule, &ctx).unwrap();
        let def_parsed: Value = serde_json::from_slice(&def_bytes).unwrap();
        assert_eq!(def_parsed["event"], "ocr_keyword_alert");
        assert_eq!(def_parsed["thumbnailMime"], "image/jpeg");
        assert_eq!(def_parsed["thumbnailBase64"], "QUJD");
    }

    #[test]
    fn alert_log_roundtrips_newest_first() {
        let dir = std::env::temp_dir().join(format!("glkvm-alert-log-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("alerts.jsonl");
        let _ = std::fs::remove_file(&path);

        for i in 1..=3 {
            append_alert_log(
                &path,
                &AlertDeliveryEntry {
                    id: i,
                    ts: 1000 + i as i64,
                    rule_id: "r1".into(),
                    rule_name: "Rule".into(),
                    state: AlertState::Triggered,
                    matched_terms: vec!["panic".into()],
                    excerpt: format!("err {i}"),
                    frame_id: None,
                    capture_id: Some(i as i64),
                    status_code: Some(200),
                    ok: true,
                    error: None,
                    duration_ms: 15,
                    include_thumbnail: false,
                    attempt: 1,
                },
            )
            .unwrap();
        }
        let entries = read_alert_entries(&path, 10).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].id, 3);
        assert_eq!(entries[2].id, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn regex_mode_matches_safely_and_validates_syntax() {
        let mut valid_rule = WebhookRule {
            id: "disk-full".into(),
            name: "Disk Nearly Full".into(),
            keywords: vec![
                r"disk\s+(9\d|100)%".into(),
                r"vm\s+\d{2,4}\s+stopped".into(),
            ],
            match_mode: WebhookMatchMode::Regex,
            url: "https://discord.com/api/webhooks/1/abc".into(),
            ..WebhookRule::default()
        };
        valid_rule.normalize_and_validate().unwrap();
        assert_eq!(
            evaluate_rule_match(&valid_rule, "ALERT: DISK 97% used on /dev/sda1"),
            Some(vec!["DISK 97%".to_string()])
        );

        let mut bad_syntax = WebhookRule {
            keywords: vec!["[unclosed".into()],
            ..valid_rule.clone()
        };
        assert!(bad_syntax.normalize_and_validate().is_err());

        let mut huge_regex = WebhookRule {
            keywords: vec!["a{1000}{1000}".into()],
            ..valid_rule
        };
        assert!(huge_regex.normalize_and_validate().is_err());
    }

    #[test]
    fn backwards_compatible_deserialization_and_integration_payloads() {
        // Old config JSON without integration/target defaults cleanly to Custom.
        let legacy: WebhookRule = serde_json::from_str(
            r#"{"id":"old","name":"Old Rule","keywords":["panic"],"url":"http://192.168.8.50/hook"}"#,
        )
        .unwrap();
        assert_eq!(legacy.integration, WebhookIntegration::Custom);
        assert_eq!(legacy.target, None);

        let terms = vec!["panic".to_string()];
        let ctx = WebhookPayloadContext {
            rule_id: "r1",
            rule_name: "Kernel Alert",
            state: AlertState::Triggered,
            matched_terms: &terms,
            excerpt: "Kernel panic - not syncing",
            ts: 1_795_900_000,
            ts_iso: "2026-11-29T06:00:00Z",
            frame_id: Some("2026-11-29/1_ab.jpg"),
            capture_id: Some(9),
            device: "glkvm",
            thumbnail_base64: None,
        };
        let jpg = b"\xff\xd8\xff\xe0TEST";

        // Discord with JPEG -> multipart payload_json + files[0]
        let discord = WebhookRule {
            id: "dc".into(),
            name: "Discord Alert".into(),
            integration: WebhookIntegration::Discord,
            keywords: vec!["panic".into()],
            url: "https://discord.com/api/webhooks/123/xyz".into(),
            include_thumbnail: true,
            ..WebhookRule::default()
        };
        let prep_dc = prepare_webhook_request(&discord, &ctx, Some(jpg)).unwrap();
        match prep_dc.body {
            WebhookBody::Multipart {
                fields,
                file_field,
                file_bytes,
                ..
            } => {
                assert_eq!(file_field, "files[0]");
                assert_eq!(file_bytes, jpg);
                let pj: Value = serde_json::from_slice(&fields[0].1).unwrap();
                assert_eq!(pj["embeds"][0]["image"]["url"], "attachment://capture.jpg");
            }
            other => panic!("expected discord multipart, got {other:?}"),
        }

        // Telegram requires Chat ID + Bot Token, ignores manual url, uses sendPhoto when image provided
        let mut tg = WebhookRule {
            id: "tg".into(),
            name: "Telegram Alert".into(),
            integration: WebhookIntegration::Telegram,
            keywords: vec!["panic".into()],
            target: Some("-100123456".into()),
            auth_header: Some("123456:ABC_DEF".into()),
            include_thumbnail: true,
            ..WebhookRule::default()
        };
        tg.normalize_and_validate().unwrap();
        assert_eq!(tg.url, "https://api.telegram.org");
        let prep_tg = prepare_webhook_request(&tg, &ctx, Some(jpg)).unwrap();
        assert_eq!(
            prep_tg.url,
            "https://api.telegram.org/bot123456:ABC_DEF/sendPhoto"
        );

        // Slack attachment JSON
        let slack = WebhookRule {
            integration: WebhookIntegration::Slack,
            url: "https://hooks.slack.com/services/T/B/X".into(),
            ..discord.clone()
        };
        let prep_sl = prepare_webhook_request(&slack, &ctx, None).unwrap();
        if let WebhookBody::Bytes { data, .. } = prep_sl.body {
            let v: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(v["attachments"][0]["color"], "#dc2626");
        } else {
            panic!("expected slack bytes");
        }

        // ntfy with JPEG -> Title/Filename headers + raw JPEG body
        let ntfy = WebhookRule {
            integration: WebhookIntegration::Ntfy,
            url: "https://ntfy.sh/my-kvm-topic".into(),
            auth_header: Some("tk_secret".into()),
            ..discord.clone()
        };
        let prep_ntfy = prepare_webhook_request(&ntfy, &ctx, Some(jpg)).unwrap();
        assert!(prep_ntfy
            .extra_headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "Bearer tk_secret"));
        assert!(prep_ntfy
            .extra_headers
            .iter()
            .any(|(k, v)| k == "Filename" && v == "capture.jpg"));

        // Gotify normalizes /message and sets X-Gotify-Key
        let mut gotify = WebhookRule {
            integration: WebhookIntegration::Gotify,
            url: "http://192.168.8.50:8080/".into(),
            auth_header: Some("AppToken123".into()),
            ..discord
        };
        gotify.normalize_and_validate().unwrap();
        let prep_got = prepare_webhook_request(&gotify, &ctx, None).unwrap();
        assert_eq!(prep_got.url, "http://192.168.8.50:8080/message");
        assert!(prep_got
            .extra_headers
            .iter()
            .any(|(k, v)| k == "X-Gotify-Key" && v == "AppToken123"));
    }

    #[test]
    fn mask_auth_preview_preserves_header_and_hides_secret() {
        assert_eq!(
            mask_auth_preview("Bearer super-secret-9a4f", WebhookIntegration::Custom),
            "Authorization: Bearer ••••9a4f"
        );
        assert_eq!(
            mask_auth_preview(
                "Authorization: Bearer super-secret-9a4f",
                WebhookIntegration::Custom
            ),
            "Authorization: Bearer ••••9a4f"
        );
        assert_eq!(
            mask_auth_preview("X-API-Key: mylongsecret1234", WebhookIntegration::Custom),
            "X-API-Key: ••••1234"
        );
        assert_eq!(
            mask_auth_preview("short", WebhookIntegration::Custom),
            "Authorization: ••••"
        );
        assert_eq!(
            mask_auth_preview("123456:ABC_DEF_9999", WebhookIntegration::Telegram),
            "••••9999"
        );
    }
}
