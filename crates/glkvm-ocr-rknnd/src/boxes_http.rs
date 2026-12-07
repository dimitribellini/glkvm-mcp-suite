//! Axum HTTP server on `/run/kvmd/ocr-boxes.sock` (`GET /health`, `POST /ocr`).

use crate::engine::OcrBackend;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use glkvm_core::imaging::{dhash_hex, dhash_image};
use glkvm_core::ocr::{OcrBoxesRequest, OcrBoxesResponse, OcrHealthResponse};
use glkvm_core::ratelimit::RateLimiter;
use glkvm_core::ustreamer::UstreamerClient;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone)]
pub struct BoxesState {
    pub backend: Arc<dyn OcrBackend>,
    pub ustreamer: Arc<UstreamerClient>,
    pub limiter: Arc<RateLimiter>,
}

pub fn build_boxes_router(state: BoxesState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/ocr", post(ocr_handler))
        .with_state(state)
}

async fn health_handler(State(state): State<BoxesState>) -> Json<OcrHealthResponse> {
    Json(OcrHealthResponse {
        ok: true,
        engine: "rknn".to_string(),
        models_loaded: state.backend.is_ready(),
        sdk_version: state.backend.sdk_version(),
    })
}

async fn ocr_handler(
    State(state): State<BoxesState>,
    Json(req): Json<OcrBoxesRequest>,
) -> Response {
    if let Err(wait) = state.limiter.try_acquire() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": format!("OCR rate limit exceeded (max 2 req/s); retry after {} ms", wait.as_millis())
            })),
        )
            .into_response();
    }

    if !state.backend.is_ready() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "RKNN OCR models are not loaded (deploy ppocrv4_det.rknn and ppocrv4_rec.rknn into /userdata/glkvm-mcp/models/)"
            })),
        )
            .into_response();
    }

    let started = Instant::now();
    let img = if let Some(ref path) = req.image_path {
        match image::open(Path::new(path)) {
            Ok(i) => i,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("failed to open image {path}: {e}") })),
                )
                    .into_response();
            }
        }
    } else {
        let jpeg = match state.ustreamer.get_snapshot().await {
            Ok(b) => b,
            Err(e) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("ustreamer snapshot failed: {e}") })),
                )
                    .into_response();
            }
        };
        match image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg) {
            Ok(i) => i,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("JPEG decode failed: {e}") })),
                )
                    .into_response();
            }
        }
    };

    let frame_hash = dhash_hex(dhash_image(&img));
    let mut work_img = img;
    if let Some(r) = req.region {
        if let Err(e) = r.validate() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
        let iw = work_img.width() as f64;
        let ih = work_img.height() as f64;
        let cx = ((r.x * iw).floor() as u32).min(work_img.width().saturating_sub(1));
        let cy = ((r.y * ih).floor() as u32).min(work_img.height().saturating_sub(1));
        let cw = ((r.w * iw).round() as u32)
            .max(1)
            .min(work_img.width().saturating_sub(cx));
        let ch = ((r.h * ih).round() as u32)
            .max(1)
            .min(work_img.height().saturating_sub(cy));
        work_img = work_img.crop_imm(cx, cy, cw, ch);
    }

    let (width, height) = (work_img.width(), work_img.height());
    let backend = state.backend.clone();
    let boxes = match tokio::task::spawn_blocking(move || backend.recognize(&work_img)).await {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("RKNN OCR failed: {e}") })),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("OCR worker task panicked: {e}") })),
            )
                .into_response();
        }
    };

    let text = boxes
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    Json(OcrBoxesResponse {
        frame_hash,
        width,
        height,
        elapsed_ms: started.elapsed().as_millis() as u64,
        text,
        lines: boxes,
    })
    .into_response()
}
