//! 0-token SQLite FTS5 Memory Fabric & MSD-interlocked Timelapse daemon (`glkvm-memfabd`).

use anyhow::{Context, Result};
use clap::Parser;
use glkvm_core::config::{
    load_config, AppConfig, DEFAULT_CONFIG_PATH, DEFAULT_KVMD_SOCK, DEFAULT_MEMFAB_SOCK,
    DEFAULT_OCR_BOXES_SOCK, DEFAULT_USTREAMER_SOCK,
};
use glkvm_core::kvmd::KvmdClient;
use glkvm_core::ocr::OcrClient;
use glkvm_core::ustreamer::UstreamerClient;
use glkvm_memfabd::db::MemfabDb;
use glkvm_memfabd::http_v1::{build_v1_router, MemfabHttpState};
use glkvm_memfabd::msd_guard::{spawn_msd_watchers, MsdInterlock};
use glkvm_memfabd::sampler::SamplerContext;
use glkvm_memfabd::timelapse::TimelapseStore;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::net::UnixListener;

#[derive(Parser)]
#[command(name = "glkvm-memfabd", version = glkvm_core::SUITE_VERSION)]
#[command(about = "0-token FTS5 Memory Fabric and MSD-interlocked Screen Timelapse daemon")]
struct Cli {
    /// Path to `/etc/kvmd/user/mcp/config.json`.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Override memfab Unix socket path.
    #[arg(long)]
    memfab_sock: Option<PathBuf>,
    /// Override SQLite FTS5 database path (ext4 only).
    #[arg(long)]
    db_path: Option<PathBuf>,
    /// Override Timelapse directory path.
    #[arg(long)]
    timelapse_dir: Option<PathBuf>,
    /// Override kvmd socket path.
    #[arg(long)]
    kvmd_sock: Option<PathBuf>,
    /// Override ustreamer socket path.
    #[arg(long)]
    ustreamer_sock: Option<PathBuf>,
    /// Override ocr-boxes socket path.
    #[arg(long)]
    ocr_boxes_sock: Option<PathBuf>,
    /// Run a single sample cycle and exit (for verification/testing).
    #[arg(long)]
    once: bool,
}

fn resolve_opt(cli: Option<PathBuf>, env_var: &str, fallback: &str) -> PathBuf {
    cli.or_else(|| std::env::var_os(env_var).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(fallback))
}

fn reload_cfg_if_changed(
    config_path: &Path,
    last_mtime: &mut Option<SystemTime>,
    cur: &mut AppConfig,
    memfab_flag: &AtomicBool,
    timelapse_flag: &AtomicBool,
) {
    let mtime = std::fs::metadata(config_path)
        .and_then(|m| m.modified())
        .ok();
    if mtime != *last_mtime {
        if let Ok(fresh) = load_config(config_path) {
            memfab_flag.store(fresh.memfab_enabled, Ordering::Release);
            timelapse_flag.store(fresh.timelapse_enabled, Ordering::Release);
            *cur = fresh;
            *last_mtime = mtime;
        }
    }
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
    let config_path = resolve_opt(cli.config, "GLKVM_MCP_CONFIG", DEFAULT_CONFIG_PATH);
    let mut cfg = load_config(&config_path).unwrap_or_default();
    let mut last_mtime = std::fs::metadata(&config_path)
        .and_then(|m| m.modified())
        .ok();

    let memfab_sock = cli
        .memfab_sock
        .or_else(|| std::env::var_os("GLKVM_MEMFAB_SOCK").map(PathBuf::from))
        .unwrap_or_else(|| {
            if cfg.memfab_socket.is_empty() {
                PathBuf::from(DEFAULT_MEMFAB_SOCK)
            } else {
                PathBuf::from(&cfg.memfab_socket)
            }
        });
    let db_path = cli
        .db_path
        .or_else(|| std::env::var_os("GLKVM_MEMFAB_DB").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(&cfg.memfab_db_path));
    let timelapse_dir = cli
        .timelapse_dir
        .or_else(|| std::env::var_os("GLKVM_TIMELAPSE_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(&cfg.timelapse_dir));
    let kvmd_sock = resolve_opt(cli.kvmd_sock, "GLKVM_KVMD_SOCK", DEFAULT_KVMD_SOCK);
    let ustreamer_sock = resolve_opt(
        cli.ustreamer_sock,
        "GLKVM_USTREAMER_SOCK",
        DEFAULT_USTREAMER_SOCK,
    );
    let ocr_boxes_sock = cli
        .ocr_boxes_sock
        .or_else(|| std::env::var_os("GLKVM_OCR_BOXES_SOCK").map(PathBuf::from))
        .unwrap_or_else(|| {
            if cfg.ocr_boxes_socket.is_empty() {
                PathBuf::from(DEFAULT_OCR_BOXES_SOCK)
            } else {
                PathBuf::from(&cfg.ocr_boxes_socket)
            }
        });

    let db = Arc::new(MemfabDb::open(&db_path)?);
    let _ = db.enforce_retention(chrono::Utc::now().timestamp(), cfg.memfab_max_db_mb, 30);

    let timelapse = Arc::new(TimelapseStore::new(timelapse_dir));
    let interlock = Arc::new(MsdInterlock::new());
    let kvmd = Arc::new(KvmdClient::new(kvmd_sock));
    let ustreamer = Arc::new(UstreamerClient::new(ustreamer_sock));
    let ocr = Arc::new(OcrClient::new(ocr_boxes_sock));

    if cli.once {
        cfg.memfab_enabled = true;
        let mut sampler =
            SamplerContext::new(db.clone(), timelapse, interlock, kvmd, ustreamer, ocr);
        let changed = sampler.sample_once(&cfg).await?;
        let stats = db.stats()?;
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "sampled": changed,
                "stats": stats,
            }))?
        );
        return Ok(());
    }

    let _ = interlock.refresh_from_kvmd(&kvmd).await;
    spawn_msd_watchers(interlock.clone(), kvmd.clone());

    let memfab_flag = Arc::new(AtomicBool::new(cfg.memfab_enabled));
    let timelapse_flag = Arc::new(AtomicBool::new(cfg.timelapse_enabled));

    if let Some(parent) = memfab_sock.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if memfab_sock.exists() {
        let _ = std::fs::remove_file(&memfab_sock);
    }
    let listener = UnixListener::bind(&memfab_sock)
        .with_context(|| format!("bind {}", memfab_sock.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&memfab_sock, std::fs::Permissions::from_mode(0o666))?;
    }

    let router = build_v1_router(MemfabHttpState {
        db: db.clone(),
        timelapse: timelapse.clone(),
        interlock: interlock.clone(),
        memfab_enabled: memfab_flag.clone(),
        timelapse_enabled: timelapse_flag.clone(),
    });

    let mut sampler = SamplerContext::new(db, timelapse, interlock, kvmd, ustreamer, ocr);
    let sampler_cfg_path = config_path.clone();
    tokio::spawn(async move {
        loop {
            reload_cfg_if_changed(
                &sampler_cfg_path,
                &mut last_mtime,
                &mut cfg,
                &memfab_flag,
                &timelapse_flag,
            );
            if cfg.memfab_enabled || cfg.timelapse_enabled {
                if let Err(err) = sampler.sample_once(&cfg).await {
                    tracing::debug!(error = %err, "memfab sample cycle skipped");
                }
            }
            let wait_secs = cfg.sample_interval_sec.max(2);
            tokio::time::sleep(Duration::from_secs(wait_secs)).await;
        }
    });

    tracing::info!(
        version = glkvm_core::SUITE_VERSION,
        sqlite_version = rusqlite::version(),
        socket = %memfab_sock.display(),
        db_path = %db_path.display(),
        "glkvm-memfabd listening"
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serve memfab.sock")?;

    let _ = std::fs::remove_file(&memfab_sock);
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
