//! Shared OCR types, line diffing, text matching, and Unix socket client (`/run/kvmd/ocr-boxes.sock`).

use crate::imaging::NormRegion;
use crate::unix_http::UnixHttpClient;
use anyhow::{bail, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Single recognized text line/element with normalized `[0.0, 1.0]` coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrBox {
    pub text: String,
    pub confidence: f32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub cx: f32,
    pub cy: f32,
}

/// Request sent to `glkvm-ocr-rknnd` over `/run/kvmd/ocr-boxes.sock` (`POST /ocr`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrBoxesRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<NormRegion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_path: Option<String>,
}

/// Response returned by `glkvm-ocr-rknnd` (`POST /ocr`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrBoxesResponse {
    pub frame_hash: String,
    pub width: u32,
    pub height: u32,
    pub elapsed_ms: u64,
    pub text: String,
    pub lines: Vec<OcrBox>,
}

/// Health response returned by `glkvm-ocr-rknnd` (`GET /health`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrHealthResponse {
    pub ok: bool,
    pub engine: String,
    pub models_loaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk_version: Option<String>,
}

/// Line-level OCR delta between two screen captures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrDiff {
    pub unchanged: bool,
    pub added_lines: Vec<String>,
    pub removed_count: usize,
}

/// Async client for `glkvm-ocr-rknnd` over `/run/kvmd/ocr-boxes.sock`.
#[derive(Debug, Clone)]
pub struct OcrClient {
    http: UnixHttpClient,
}

impl OcrClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            http: UnixHttpClient::new(socket_path),
        }
    }

    pub fn socket_path(&self) -> &Path {
        self.http.socket_path()
    }

    pub async fn health(&self) -> Result<OcrHealthResponse> {
        self.http.get_json("/health").await
    }

    pub async fn recognize(&self, req: &OcrBoxesRequest) -> Result<OcrBoxesResponse> {
        let body = Bytes::from(serde_json::to_vec(req)?);
        let resp = self
            .http
            .post_bytes("/ocr", Some((body, "application/json")))
            .await?;
        if resp.is_empty() {
            bail!("empty response from ocr-boxes.sock");
        }
        if let Ok(parsed) = serde_json::from_slice::<OcrBoxesResponse>(&resp) {
            return Ok(parsed);
        }
        let raw: serde_json::Value = serde_json::from_slice(&resp)?;
        let msg = raw
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("OCR worker error");
        bail!("{msg}");
    }
}

/// Compute newly added lines (`cur \ prev`) and removed line count for token-lean `mode="diff"`.
pub fn diff_ocr_lines(prev: &[String], cur: &[String]) -> OcrDiff {
    let prev_set: HashSet<&str> = prev.iter().map(String::as_str).collect();
    let cur_set: HashSet<&str> = cur.iter().map(String::as_str).collect();

    let added_lines: Vec<String> = cur
        .iter()
        .filter(|line| !prev_set.contains(line.as_str()))
        .cloned()
        .collect();
    let removed_count = prev
        .iter()
        .filter(|line| !cur_set.contains(line.as_str()))
        .count();

    OcrDiff {
        unchanged: added_lines.is_empty() && removed_count == 0,
        added_lines,
        removed_count,
    }
}

/// Find the `index`-th OCR line matching `query` (case-insensitive exact match prioritized over substring).
pub fn find_text_match<'a>(lines: &'a [OcrBox], query: &str, index: usize) -> Option<&'a OcrBox> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }

    let exact: Vec<&OcrBox> = lines
        .iter()
        .filter(|b| b.text.trim().to_lowercase() == needle)
        .collect();
    if !exact.is_empty() {
        return exact.get(index).copied();
    }

    let partial: Vec<&OcrBox> = lines
        .iter()
        .filter(|b| b.text.to_lowercase().contains(&needle))
        .collect();
    partial.get(index).copied()
}

/// Truncate a string cleanly to at most `max_chars` Unicode scalar values.
pub fn truncate_chars(s: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (String::new(), !s.is_empty());
    }
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    let truncated = chars.next().is_some();
    (prefix, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_box(text: &str, cx: f32, cy: f32) -> OcrBox {
        OcrBox {
            text: text.to_string(),
            confidence: 0.95,
            x: cx - 0.05,
            y: cy - 0.02,
            w: 0.1,
            h: 0.04,
            cx,
            cy,
        }
    }

    #[test]
    fn ocr_diff_reports_added_and_removed() {
        let prev = vec!["Header".into(), "Old line".into(), "Keep".into()];
        let cur = vec!["Header".into(), "Keep".into(), "New line".into()];
        let d = diff_ocr_lines(&prev, &cur);
        assert!(!d.unchanged);
        assert_eq!(d.added_lines, vec!["New line"]);
        assert_eq!(d.removed_count, 1);

        let same = diff_ocr_lines(&cur, &cur);
        assert!(same.unchanged);
        assert!(same.added_lines.is_empty());
    }

    #[test]
    fn find_text_match_prefers_exact_then_substring_with_index() {
        let boxes = vec![
            mk_box("Login Settings", 0.2, 0.2),
            mk_box("Login", 0.5, 0.6),
            mk_box("Login Help", 0.8, 0.8),
        ];
        assert_eq!(find_text_match(&boxes, "login", 0).unwrap().cx, 0.5);
        assert_eq!(find_text_match(&boxes, "settings", 0).unwrap().cx, 0.2);
        assert_eq!(find_text_match(&boxes, "help", 0).unwrap().cx, 0.8);
        assert!(find_text_match(&boxes, "missing", 0).is_none());
    }

    #[test]
    fn truncate_chars_respects_utf8_boundaries() {
        let (out, trunc) = truncate_chars("hello你好world", 7);
        assert!(trunc);
        assert_eq!(out, "hello你好");
        let (out2, trunc2) = truncate_chars("abc", 10);
        assert!(!trunc2);
        assert_eq!(out2, "abc");
    }
}
