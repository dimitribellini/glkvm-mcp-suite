//! MCP Streamable HTTP daemon (`glkvm-mcpd`) listening on `/run/kvmd/mcp.sock`.

use anyhow::{Context, Result};
use glkvm_core::config::{
    DEFAULT_ACTIVITY_LOG_PATH, DEFAULT_AUDIT_LOG_PATH, DEFAULT_CONFIG_PATH,
    DEFAULT_GLWEB_INDEX_PATH, DEFAULT_JANUS_WS_SOCK, DEFAULT_KVMD_SOCK, DEFAULT_PION_WS_SOCK,
    DEFAULT_USTREAMER_SOCK,
};
use glkvm_core::kvmd::KvmdClient;
use glkvm_core::memfab::MemfabClient;
use glkvm_core::ocr::OcrClient;
use glkvm_core::ustreamer::UstreamerClient;
use glkvm_core::webhooks::DEFAULT_ALERTS_LOG_PATH;
use glkvm_mcpd::app::{build_router, LiveConfig};
use glkvm_mcpd::media::MediaSessionManager;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::UnixListener;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config_path = env_path("GLKVM_MCP_CONFIG", DEFAULT_CONFIG_PATH);
    let kvmd_sock = env_path("GLKVM_KVMD_SOCK", DEFAULT_KVMD_SOCK);
    let ustreamer_sock = env_path("GLKVM_USTREAMER_SOCK", DEFAULT_USTREAMER_SOCK);
    let audit_log_path = env_path("GLKVM_AUDIT_LOG", DEFAULT_AUDIT_LOG_PATH);
    let activity_log_path = env_path("GLKVM_ACTIVITY_LOG", DEFAULT_ACTIVITY_LOG_PATH);
    let alerts_log_path = env_path("GLKVM_ALERTS_LOG", DEFAULT_ALERTS_LOG_PATH);
    let glweb_index_path = env_path("GLKVM_GLWEB_INDEX", DEFAULT_GLWEB_INDEX_PATH);

    let live_config = Arc::new(LiveConfig::from_path(config_path.clone()));
    let initial = live_config.current();
    let mcp_sock = std::env::var_os("GLKVM_MCP_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&initial.socket_path));
    let ocr_boxes_sock = std::env::var_os("GLKVM_OCR_BOXES_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&initial.ocr_boxes_socket));
    let memfab_sock = std::env::var_os("GLKVM_MEMFAB_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&initial.memfab_socket));
    let pion_ws_sock = env_path("GLKVM_PION_WS_SOCK", DEFAULT_PION_WS_SOCK);
    let janus_ws_sock = env_path("GLKVM_JANUS_WS_SOCK", DEFAULT_JANUS_WS_SOCK);

    prepare_socket_parent(&mcp_sock)?;
    if mcp_sock.exists() {
        std::fs::remove_file(&mcp_sock)
            .with_context(|| format!("remove stale socket {}", mcp_sock.display()))?;
    }

    let listener = UnixListener::bind(&mcp_sock)
        .with_context(|| format!("bind Unix listener at {}", mcp_sock.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&mcp_sock, std::fs::Permissions::from_mode(0o666))
            .with_context(|| format!("chmod 0666 {}", mcp_sock.display()))?;
    }

    let memfab_client = Arc::new(MemfabClient::new(memfab_sock));
    glkvm_mcpd::webhooks::spawn_webhook_watcher(
        live_config.clone(),
        memfab_client.clone(),
        activity_log_path.clone(),
        alerts_log_path.clone(),
    );

    let router = build_router(
        live_config,
        Arc::new(KvmdClient::new(kvmd_sock)),
        Arc::new(UstreamerClient::new(ustreamer_sock)),
        Arc::new(OcrClient::new(ocr_boxes_sock)),
        memfab_client,
        Arc::new(MediaSessionManager::new(pion_ws_sock, janus_ws_sock)),
        audit_log_path,
        activity_log_path,
        alerts_log_path,
        glweb_index_path,
    );

    tracing::info!(
        version = glkvm_core::SUITE_VERSION,
        socket = %mcp_sock.display(),
        config = %config_path.display(),
        "glkvm-mcpd listening"
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serve axum over Unix socket")?;

    let _ = std::fs::remove_file(&mcp_sock);
    Ok(())
}

fn env_path(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

fn prepare_socket_parent(sock: &Path) -> Result<()> {
    if let Some(parent) = sock.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create socket parent dir {}", parent.display()))?;
    }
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
