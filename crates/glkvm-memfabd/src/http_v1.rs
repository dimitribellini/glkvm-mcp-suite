//! Axum `v1` Unix HTTP server on `/run/kvmd/memfab.sock`.

use crate::db::MemfabDb;
use crate::msd_guard::MsdInterlock;
use crate::timelapse::TimelapseStore;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use glkvm_core::memfab::{
    MemfabCallRequest, MemfabCallResponse, MemfabHealthResponse, MemfabInterlockRequest,
    MemfabToolsResponse, TimelapseDaysResponse, MEMFAB_PROTOCOL_VERSION,
};
use glkvm_core::ocr::truncate_chars;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Clone)]
pub struct MemfabHttpState {
    pub db: Arc<MemfabDb>,
    pub timelapse: Arc<TimelapseStore>,
    pub interlock: Arc<MsdInterlock>,
    pub memfab_enabled: Arc<AtomicBool>,
    pub timelapse_enabled: Arc<AtomicBool>,
}

pub fn build_v1_router(state: MemfabHttpState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/v1/tools", get(tools_handler))
        .route("/v1/tools/call", post(call_tool_handler))
        .route("/v1/interlock", post(interlock_handler))
        .route("/v1/timelapse/days", get(timelapse_days_handler))
        .route("/v1/timelapse/jpeg", get(timelapse_jpeg_handler))
        .route("/v1/purge", post(purge_handler))
        .with_state(state)
}

async fn health_handler(State(state): State<MemfabHttpState>) -> Json<MemfabHealthResponse> {
    let stats = state.db.stats().unwrap_or_default();
    let tl_stats = state.timelapse.stats_cached_safe(&state.interlock);
    Json(MemfabHealthResponse {
        ok: true,
        version: MEMFAB_PROTOCOL_VERSION,
        memfab_enabled: state.memfab_enabled.load(Ordering::Acquire),
        timelapse_enabled: state.timelapse_enabled.load(Ordering::Acquire),
        msd_paused: state.interlock.is_paused(),
        db_bytes: stats.db_bytes,
        episodes: stats.episodes,
        captures: stats.captures,
        timelapse_frames: tl_stats.frames,
        timelapse_bytes: tl_stats.bytes,
    })
}

async fn tools_handler() -> Json<MemfabToolsResponse> {
    Json(MemfabToolsResponse {
        version: MEMFAB_PROTOCOL_VERSION,
        tools: v1_tool_descriptors(),
    })
}

fn v1_tool_descriptors() -> Vec<Value> {
    vec![
        json!({ "name": "current", "description": "Latest indexed screen OCR capture" }),
        json!({ "name": "recent", "description": "Most recent indexed captures" }),
        json!({ "name": "search", "description": "SQLite FTS5 BM25 search across OCR captures" }),
        json!({ "name": "read", "description": "Read full episode or capture by ID" }),
        json!({ "name": "list", "description": "List episodes over optional time range" }),
        json!({ "name": "timelapse_list", "description": "List Screen Timelapse frames on exfat" }),
        json!({ "name": "timelapse_frame", "description": "Fetch a single rescaled Timelapse JPEG" }),
        json!({ "name": "schema", "description": "Inspect Memory Fabric DB schema & stats" }),
    ]
}

async fn interlock_handler(
    State(state): State<MemfabHttpState>,
    Json(req): Json<MemfabInterlockRequest>,
) -> Json<Value> {
    let paused = state
        .interlock
        .set_manual_interlock(req.msd_connected)
        .await;
    Json(json!({ "ok": true, "msdPaused": paused }))
}

async fn timelapse_days_handler(State(state): State<MemfabHttpState>) -> impl IntoResponse {
    if state.interlock.is_paused() {
        return (
            StatusCode::OK,
            Json(TimelapseDaysResponse {
                msd_paused: true,
                days: Vec::new(),
            }),
        )
            .into_response();
    }
    match state.timelapse.list_days(&state.interlock).await {
        Ok(days) => Json(TimelapseDaysResponse {
            msd_paused: false,
            days,
        })
        .into_response(),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimelapseJpegQuery {
    frame_id: String,
    max_width: Option<u32>,
    quality: Option<u8>,
}

async fn timelapse_jpeg_handler(
    State(state): State<MemfabHttpState>,
    Query(q): Query<TimelapseJpegQuery>,
) -> impl IntoResponse {
    if state.interlock.is_paused() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "timelapse paused while USB MSD is connected" })),
        )
            .into_response();
    }
    let res = if let Some(max_w) = q.max_width.filter(|&w| w > 0) {
        state
            .timelapse
            .read_frame(
                &q.frame_id,
                max_w,
                q.quality.unwrap_or(75),
                &state.interlock,
            )
            .await
            .map(|(jpeg, _, _)| jpeg)
    } else {
        state
            .timelapse
            .read_raw_frame(&q.frame_id, &state.interlock)
            .await
    };

    match res {
        Ok(jpeg) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            jpeg,
        )
            .into_response(),
        Err(err) => {
            let msg = err.to_string();
            let status = if msg.contains("invalid") || msg.contains("frameId") {
                StatusCode::BAD_REQUEST
            } else if msg.contains("MSD") {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::NOT_FOUND
            };
            (status, Json(json!({ "ok": false, "error": msg }))).into_response()
        }
    }
}

async fn purge_handler(State(state): State<MemfabHttpState>) -> impl IntoResponse {
    if state.interlock.is_paused() {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "cannot purge while USB MSD is connected" })),
        )
            .into_response();
    }
    let removed_frames = match state.timelapse.purge(&state.interlock).await {
        Ok(n) => n,
        Err(err) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };
    let removed_captures = match state.db.purge_all() {
        Ok(n) => n,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };
    Json(json!({
        "ok": true,
        "removedFrames": removed_frames,
        "removedCaptures": removed_captures,
    }))
    .into_response()
}

async fn call_tool_handler(
    State(state): State<MemfabHttpState>,
    Json(req): Json<MemfabCallRequest>,
) -> Json<MemfabCallResponse> {
    if req.version != MEMFAB_PROTOCOL_VERSION {
        return Json(MemfabCallResponse {
            version: MEMFAB_PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some(format!(
                "unsupported memfab protocol version {}",
                req.version
            )),
        });
    }

    match dispatch_call(&state, &req.name, &req.arguments).await {
        Ok(result) => Json(MemfabCallResponse {
            version: MEMFAB_PROTOCOL_VERSION,
            ok: true,
            result: Some(result),
            error: None,
        }),
        Err(err) => Json(MemfabCallResponse {
            version: MEMFAB_PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some(err.to_string()),
        }),
    }
}

async fn dispatch_call(state: &MemfabHttpState, name: &str, args: &Value) -> anyhow::Result<Value> {
    let max_chars = args
        .get("maxChars")
        .and_then(Value::as_u64)
        .unwrap_or(3000)
        .clamp(128, 16000) as usize;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(10)
        .clamp(1, 50) as usize;
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let since_ts = args.get("sinceTs").and_then(Value::as_i64);
    let until_ts = args.get("untilTs").and_then(Value::as_i64);

    match name {
        "current" => {
            let cap = state.db.latest_capture()?;
            Ok(match cap {
                None => json!({ "empty": true }),
                Some(mut c) => {
                    let (text, truncated) = truncate_chars(&c.ocr_text, max_chars);
                    c.ocr_text = text;
                    json!({ "capture": c, "truncated": truncated })
                }
            })
        }
        "recent" => {
            let caps = state.db.recent_captures_range(limit, since_ts, until_ts)?;
            let per_item = (max_chars / caps.len().max(1)).max(120);
            let mut truncated_any = false;
            let items: Vec<Value> = caps
                .into_iter()
                .map(|c| {
                    let (snip, t) = truncate_chars(&c.ocr_text, per_item);
                    truncated_any |= t;
                    json!({
                        "id": c.id,
                        "episodeId": c.episode_id,
                        "ts": c.ts,
                        "titleHint": c.title_hint,
                        "text": snip,
                        "framePath": c.frame_path,
                    })
                })
                .collect();
            Ok(json!({ "captures": items, "truncated": truncated_any }))
        }
        "search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("search requires non-empty `query`"))?;
            let hits = state.db.search_fts(query, limit, since_ts, until_ts)?;
            let mut used = 0usize;
            let mut out = Vec::new();
            let mut truncated = false;
            for h in hits {
                used += h.snippet.len() + h.title_hint.len() + 48;
                if used > max_chars && !out.is_empty() {
                    truncated = true;
                    break;
                }
                out.push(h);
            }
            Ok(json!({
                "query": query,
                "count": out.len(),
                "matches": out,
                "truncated": truncated,
            }))
        }
        "read" => {
            if let Some(capture_id) = args.get("captureId").and_then(Value::as_i64) {
                let cap = state.db.read_capture(capture_id)?;
                return Ok(match cap {
                    None => json!({ "found": false }),
                    Some(mut c) => {
                        let (text, truncated) = truncate_chars(&c.ocr_text, max_chars);
                        c.ocr_text = text;
                        json!({ "found": true, "capture": c, "truncated": truncated })
                    }
                });
            }
            let episode_id = args
                .get("episodeId")
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow::anyhow!("read requires `episodeId` or `captureId`"))?;
            let Some((mut ep, caps)) = state.db.read_episode(episode_id, limit)? else {
                return Ok(json!({ "found": false }));
            };
            let (sum, trunc) = truncate_chars(&ep.summary_text, max_chars);
            ep.summary_text = sum;
            Ok(json!({
                "found": true,
                "episode": ep,
                "captures": caps.into_iter().map(|c| {
                    let (snip, _) = truncate_chars(&c.ocr_text, 400);
                    json!({
                        "id": c.id,
                        "ts": c.ts,
                        "titleHint": c.title_hint,
                        "text": snip,
                        "framePath": c.frame_path,
                    })
                }).collect::<Vec<_>>(),
                "truncated": trunc,
            }))
        }
        "list" => {
            let episodes = state.db.list_episodes(limit, offset, since_ts, until_ts)?;
            Ok(json!({ "episodes": episodes, "count": episodes.len() }))
        }
        "timelapse_list" => {
            let date = args.get("date").and_then(Value::as_str);
            let tl_limit = if date.is_some() {
                args.get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(200)
                    .clamp(1, 2000) as usize
            } else {
                limit
            };
            let frames = state
                .timelapse
                .list_frames_for_date(date, tl_limit, since_ts, until_ts, &state.interlock)
                .await?;
            Ok(json!({
                "msdPaused": state.interlock.is_paused(),
                "count": frames.len(),
                "frames": frames,
            }))
        }
        "timelapse_frame" => {
            let frame_id = args
                .get("frameId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("timelapse_frame requires `frameId`"))?;
            let max_width = args.get("maxWidth").and_then(Value::as_u64).unwrap_or(1024) as u32;
            let quality = args.get("quality").and_then(Value::as_u64).unwrap_or(65) as u8;
            let (jpeg, w, h) = state
                .timelapse
                .read_frame(frame_id, max_width, quality, &state.interlock)
                .await?;
            Ok(json!({
                "frameId": frame_id,
                "width": w,
                "height": h,
                "imageBase64": B64.encode(jpeg),
            }))
        }
        "schema" => {
            let stats = state.db.stats()?;
            let tl = state.timelapse.stats_cached_safe(&state.interlock);
            Ok(json!({
                "version": MEMFAB_PROTOCOL_VERSION,
                "zeroBackgroundLlmTokens": true,
                "tokenizer": "unicode61",
                "tables": ["episodes", "captures", "captures_fts"],
                "ops": ["current", "recent", "search", "read", "list", "timelapse_list", "timelapse_frame", "schema"],
                "stats": stats,
                "timelapse": {
                    "paused": state.interlock.is_paused(),
                    "frames": tl.frames,
                    "bytes": tl.bytes,
                }
            }))
        }
        other => anyhow::bail!("unknown memfab operation `{other}`"),
    }
}
