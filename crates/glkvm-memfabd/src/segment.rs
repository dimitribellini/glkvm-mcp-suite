//! Deterministic zero-LLM episode segmentation and safe FTS5 query normalization.

use glkvm_core::ocr::{truncate_chars, OcrBox};
use std::collections::HashSet;

const EPISODE_GAP_SECS: i64 = 300;
const TITLE_JACCARD_THRESHOLD: f64 = 0.50;
const TEXT_JACCARD_THRESHOLD: f64 = 0.35;

/// Extract top-15% header/window title hint from normalized OCR lines (fallback first non-empty line).
pub fn extract_title_hint(lines: &[OcrBox]) -> String {
    let mut header: Vec<&str> = lines
        .iter()
        .filter(|b| b.cy <= 0.15 && !b.text.trim().is_empty())
        .map(|b| b.text.trim())
        .collect();

    if header.is_empty() {
        if let Some(first) = lines.iter().find(|b| !b.text.trim().is_empty()) {
            header.push(first.text.trim());
        }
    }

    let joined = header.join(" | ");
    let (capped, _) = truncate_chars(joined.trim(), 120);
    capped
}

/// Tokenize text into lowercase alphanumeric words of length >= 2.
pub fn tokenize(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
        .map(|w| w.to_lowercase())
        .collect()
}

/// Jaccard similarity in `[0.0, 1.0]`.
pub fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    inter / union.max(1.0)
}

/// Decide deterministically whether the current capture belongs in a new episode.
pub fn should_start_new_episode(
    prev_ts: i64,
    cur_ts: i64,
    prev_title: &str,
    cur_title: &str,
    prev_text: &str,
    cur_text: &str,
) -> bool {
    if cur_ts.saturating_sub(prev_ts) > EPISODE_GAP_SECS {
        return true;
    }

    let pt = tokenize(prev_title);
    let ct = tokenize(cur_title);
    if !pt.is_empty() && !ct.is_empty() && jaccard(&pt, &ct) < TITLE_JACCARD_THRESHOLD {
        return true;
    }

    let px = tokenize(prev_text);
    let cx = tokenize(cur_text);
    if px.len() >= 3 && cx.len() >= 3 && jaccard(&px, &cx) < TEXT_JACCARD_THRESHOLD {
        return true;
    }

    false
}

/// Merge new OCR text into a compact deterministic episode summary without calling an LLM.
pub fn build_summary(existing: &str, new_text: &str, max_chars: usize) -> String {
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for line in existing.lines().chain(new_text.lines()) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_lowercase();
        if seen.insert(key) {
            lines.push(trimmed.to_string());
        }
    }
    let joined = lines.join("\n");
    let (capped, _) = truncate_chars(&joined, max_chars);
    capped
}

/// Sanitize arbitrary user search input into safe quoted FTS5 terms (`"tok1" "tok2"`).
pub fn sanitize_fts_query(raw: &str) -> String {
    let terms: Vec<String> = raw
        .split_whitespace()
        .filter_map(|tok| {
            let cleaned: String = tok.chars().filter(|&c| c != '"' && c != '\0').collect();
            let trimmed = cleaned.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(format!("\"{trimmed}\""))
            }
        })
        .collect();
    terms.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_box(text: &str, cy: f32) -> OcrBox {
        OcrBox {
            text: text.to_string(),
            confidence: 0.95,
            x: 0.1,
            y: cy,
            w: 0.2,
            h: 0.04,
            cx: 0.2,
            cy,
        }
    }

    #[test]
    fn title_hint_prefers_top_15_percent() {
        let boxes = vec![
            mk_box("BIOS Utility", 0.05),
            mk_box("Boot Order", 0.12),
            mk_box("Body content line", 0.50),
        ];
        assert_eq!(extract_title_hint(&boxes), "BIOS Utility | Boot Order");
        let low_only = vec![mk_box("Login Prompt", 0.45)];
        assert_eq!(extract_title_hint(&low_only), "Login Prompt");
    }

    #[test]
    fn episode_splits_on_gap_or_low_jaccard() {
        assert!(!should_start_new_episode(
            1000,
            1020,
            "Terminal bash",
            "Terminal bash",
            "ls -la src target Cargo.toml",
            "ls -la src target Cargo.toml README.md",
        ));
        assert!(should_start_new_episode(
            1000,
            1400,
            "Terminal bash",
            "Terminal bash",
            "same text here now",
            "same text here now",
        ));
        assert!(should_start_new_episode(
            1000,
            1010,
            "BIOS Setup",
            "Proxmox Login",
            "Boot Security Save",
            "Username Password Sign",
        ));
    }

    #[test]
    fn sanitize_fts_query_quotes_punctuation() {
        assert_eq!(
            sanitize_fts_query("https://192.168.8.50:8006 login:"),
            "\"https://192.168.8.50:8006\" \"login:\""
        );
        assert_eq!(sanitize_fts_query("  \"\"   "), "");
    }
}
