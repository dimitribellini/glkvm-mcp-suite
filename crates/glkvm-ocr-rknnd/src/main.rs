//! Crash-isolated RV1126B NPU OCR daemon (`glkvm-ocr-rknnd`).

use anyhow::{Context, Result};
use clap::Parser;
use glkvm_core::config::{
    DEFAULT_OCR_BOXES_SOCK, DEFAULT_OCR_SERVICE_SOCK, DEFAULT_USTREAMER_SOCK,
};
use glkvm_core::ratelimit::RateLimiter;
use glkvm_core::ustreamer::UstreamerClient;
use glkvm_ocr_rknnd::boxes_http::{build_boxes_router, BoxesState};
use glkvm_ocr_rknnd::engine::{OcrBackend, RknnOcrEngine, UnavailableOcrEngine};
use glkvm_ocr_rknnd::kvmd_proto::serve_kvmd_ocr_socket;
use glkvm_ocr_rknnd::rknn_ffi::{RknnModel, RknnRuntime, RknnTensorType};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio::net::UnixListener;

#[derive(Parser)]
#[command(name = "glkvm-ocr-rknnd", version = glkvm_core::SUITE_VERSION)]
#[command(about = "Crash-isolated RV1126B RKNN PP-OCRv4 worker")]
struct Cli {
    /// Directory containing ppocrv4_det.rknn, ppocrv4_rec.rknn, and ppocr_keys_v1.txt.
    #[arg(long)]
    models_dir: Option<PathBuf>,
    /// Path to Rockchip RKNN runtime library.
    #[arg(long, default_value = "/usr/lib/librknnrt.so")]
    rknn_lib: PathBuf,
    /// Unix socket for GLKVM native OCR protocol.
    #[arg(long)]
    ocr_service_sock: Option<PathBuf>,
    /// Unix socket for normalized bounding-box HTTP API.
    #[arg(long)]
    ocr_boxes_sock: Option<PathBuf>,
    /// Upstream ustreamer Unix socket.
    #[arg(long)]
    ustreamer_sock: Option<PathBuf>,
    /// Standalone RKNN ABI probe: load an .rknn model, query attrs, and run a dummy inference.
    #[arg(long)]
    probe_model: Option<PathBuf>,
    /// Standalone OCR test on a local PNG/JPEG file (prints JSON boxes and timing).
    #[arg(long)]
    test_image: Option<PathBuf>,
}

fn resolve_path(cli: Option<PathBuf>, env_var: &str, default: &str) -> PathBuf {
    cli.or_else(|| std::env::var_os(env_var).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(default))
}

fn run_probe_model(rknn_lib: &Path, model_path: &Path) -> Result<()> {
    let rt = RknnRuntime::load(rknn_lib)?;
    let mut model = RknnModel::from_file(rt, model_path)?;
    let (api_ver, drv_ver) = model.sdk_version()?;
    println!("SDK API: {api_ver} | Driver: {drv_ver}");
    for (i, attr) in model.inputs.iter().enumerate() {
        println!(
            "Input[{i}]: dims={:?}, type={}, fmt={}, size={}",
            attr.dims_slice(),
            attr.tensor_type,
            attr.fmt,
            attr.size
        );
    }
    for (i, attr) in model.outputs.iter().enumerate() {
        println!(
            "Output[{i}]: dims={:?}, type={}, fmt={}, size={}",
            attr.dims_slice(),
            attr.tensor_type,
            attr.fmt,
            attr.size
        );
    }

    let in_attr = model
        .inputs
        .first()
        .copied()
        .context("model has no input tensors")?;
    let started = Instant::now();
    let outs = if in_attr.tensor_type == RknnTensorType::Float32 as u32 {
        let mut dummy = vec![0.0f32; in_attr.n_elems as usize];
        model.run_single_nhwc(
            dummy.as_mut_ptr() as *mut c_void,
            (dummy.len() * 4) as u32,
            RknnTensorType::Float32,
        )?
    } else {
        let mut dummy = vec![0u8; in_attr.n_elems as usize];
        model.run_single_nhwc(
            dummy.as_mut_ptr() as *mut c_void,
            dummy.len() as u32,
            RknnTensorType::Uint8,
        )?
    };
    println!(
        "[OK] dummy inference succeeded in {} ms (outputs={:?})",
        started.elapsed().as_millis(),
        outs.iter().map(Vec::len).collect::<Vec<_>>()
    );
    Ok(())
}

fn run_test_image(rknn_lib: &Path, models_dir: &Path, image_path: &Path) -> Result<()> {
    let engine = RknnOcrEngine::load(rknn_lib, models_dir)?;
    let img = image::open(image_path)
        .with_context(|| format!("open test image {}", image_path.display()))?;
    let (boxes, timing) = engine.recognize_with_timing(&img)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "image": image_path,
            "width": img.width(),
            "height": img.height(),
            "resizeMs": timing.resize_ms,
            "detMs": timing.det_ms,
            "dbMs": timing.db_ms,
            "recMs": timing.rec_ms,
            "elapsedMs": timing.total_ms,
            "count": boxes.len(),
            "lines": boxes,
        }))?
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let models_dir = resolve_path(
        cli.models_dir,
        "GLKVM_OCR_MODELS_DIR",
        "/userdata/glkvm-mcp/models",
    );
    let ocr_service_sock = resolve_path(
        cli.ocr_service_sock,
        "GLKVM_OCR_SERVICE_SOCK",
        DEFAULT_OCR_SERVICE_SOCK,
    );
    let ocr_boxes_sock = resolve_path(
        cli.ocr_boxes_sock,
        "GLKVM_OCR_BOXES_SOCK",
        DEFAULT_OCR_BOXES_SOCK,
    );
    let ustreamer_sock = resolve_path(
        cli.ustreamer_sock,
        "GLKVM_USTREAMER_SOCK",
        DEFAULT_USTREAMER_SOCK,
    );

    if let Some(ref model_path) = cli.probe_model {
        return run_probe_model(&cli.rknn_lib, model_path);
    }
    if let Some(ref image_path) = cli.test_image {
        return run_test_image(&cli.rknn_lib, &models_dir, image_path);
    }

    let backend: Arc<dyn OcrBackend> = match RknnOcrEngine::load(&cli.rknn_lib, &models_dir) {
        Ok(engine) => {
            tracing::info!(
                models_dir = %models_dir.display(),
                sdk = ?engine.sdk_version(),
                "loaded PP-OCRv4 RKNN models on RV1126B NPU"
            );
            Arc::new(engine)
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                models_dir = %models_dir.display(),
                "RKNN models unavailable; starting boxes socket in degraded mode without binding kvmd ocr-service.sock"
            );
            let _ = std::fs::remove_file(&ocr_service_sock);
            Arc::new(UnavailableOcrEngine {
                reason: err.to_string(),
                sdk_ver: None,
            })
        }
    };

    let ustreamer = Arc::new(UstreamerClient::new(&ustreamer_sock));
    let shared_limiter = Arc::new(RateLimiter::per_second(2));

    if let Some(parent) = ocr_boxes_sock.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if ocr_boxes_sock.exists() {
        let _ = std::fs::remove_file(&ocr_boxes_sock);
    }
    let boxes_listener = UnixListener::bind(&ocr_boxes_sock)
        .with_context(|| format!("bind {}", ocr_boxes_sock.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ocr_boxes_sock, std::fs::Permissions::from_mode(0o666))?;
    }

    let boxes_router = build_boxes_router(BoxesState {
        backend: backend.clone(),
        ustreamer: ustreamer.clone(),
        limiter: shared_limiter.clone(),
    });

    if backend.is_ready() {
        let svc_sock = ocr_service_sock.clone();
        let svc_backend = backend.clone();
        let svc_ustream = ustreamer.clone();
        let svc_lim = shared_limiter.clone();
        tokio::spawn(async move {
            if let Err(err) =
                serve_kvmd_ocr_socket(&svc_sock, svc_backend, svc_ustream, svc_lim).await
            {
                tracing::error!(error = %err, "ocr-service.sock listener failed");
            }
        });
    }

    tracing::info!(
        version = glkvm_core::SUITE_VERSION,
        boxes_sock = %ocr_boxes_sock.display(),
        service_active = backend.is_ready(),
        "glkvm-ocr-rknnd listening"
    );

    axum::serve(boxes_listener, boxes_router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serve ocr-boxes.sock")?;

    let _ = std::fs::remove_file(&ocr_boxes_sock);
    let _ = std::fs::remove_file(&ocr_service_sock);
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
