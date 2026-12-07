use crate::hid_guard::HidGuard;
use crate::media::{proxy_media_ws, MediaSessionManager};
use crate::server::KvmMcpServer;
use crate::webui;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, Response, StatusCode};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use axum::routing::{any, any_service, get, post};
use axum::Router;
use glkvm_core::auth::verify_bearer_constant_time;
use glkvm_core::config::{load_config, AppConfig};
use glkvm_core::kvmd::KvmdClient;
use glkvm_core::memfab::MemfabClient;
use glkvm_core::ocr::OcrClient;
use glkvm_core::ratelimit::RateLimiter;
use glkvm_core::ustreamer::UstreamerClient;
use http::Method;
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::SystemTime;
use tokio::sync::Mutex;

/// Thread-safe live config holder that reloads when the config file mtime changes.
pub struct LiveConfig {
    path: Option<PathBuf>,
    inner: RwLock<(Option<SystemTime>, AppConfig)>,
}

impl LiveConfig {
    pub fn from_path(path: PathBuf) -> Self {
        let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        let cfg = load_config(&path).unwrap_or_default();
        Self {
            path: Some(path),
            inner: RwLock::new((mtime, cfg)),
        }
    }

    pub fn from_static(cfg: AppConfig) -> Self {
        Self {
            path: None,
            inner: RwLock::new((None, cfg)),
        }
    }

    pub fn current(&self) -> AppConfig {
        if let Some(ref path) = self.path {
            let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
            {
                let guard = self.inner.read().expect("config rwlock poisoned");
                if mtime == guard.0 {
                    return guard.1.clone();
                }
            }
            if let Ok(fresh) = load_config(path) {
                let mut guard = self.inner.write().expect("config rwlock poisoned");
                *guard = (mtime, fresh.clone());
                return fresh;
            }
        }
        self.inner.read().expect("config rwlock poisoned").1.clone()
    }

    pub fn path(&self) -> Option<&PathBuf> {
        self.path.as_ref()
    }

    pub fn replace(&self, cfg: AppConfig) {
        let mtime = self
            .path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
        let mut guard = self.inner.write().expect("config rwlock poisoned");
        *guard = (mtime, cfg);
    }
}

#[derive(Clone)]
pub struct AppState {
    pub live_config: Arc<LiveConfig>,
    pub hid: Arc<HidGuard>,
    pub media: Arc<MediaSessionManager>,
    pub kvmd: Arc<KvmdClient>,
    pub ustreamer: Arc<UstreamerClient>,
    pub ocr: Arc<OcrClient>,
    pub memfab: Arc<MemfabClient>,
    pub ocr_rl: Arc<RateLimiter>,
    pub audit_log_path: PathBuf,
    pub activity_log_path: PathBuf,
    pub alerts_log_path: PathBuf,
    pub glweb_index_path: PathBuf,
}

#[allow(clippy::too_many_arguments)]
pub fn build_router(
    live_config: Arc<LiveConfig>,
    kvmd: Arc<KvmdClient>,
    ustreamer: Arc<UstreamerClient>,
    ocr: Arc<OcrClient>,
    memfab: Arc<MemfabClient>,
    media: Arc<MediaSessionManager>,
    audit_log_path: PathBuf,
    activity_log_path: PathBuf,
    alerts_log_path: PathBuf,
    glweb_index_path: PathBuf,
) -> Router {
    let hid = Arc::new(HidGuard::new(kvmd.clone()));
    let screenshot_rl = Arc::new(RateLimiter::per_second(4));
    let ocr_rl = Arc::new(RateLimiter::per_second(2));

    let mcp_server = KvmMcpServer {
        live_config: live_config.clone(),
        kvmd: kvmd.clone(),
        ustreamer: ustreamer.clone(),
        ocr: ocr.clone(),
        memfab: memfab.clone(),
        media: media.clone(),
        hid: hid.clone(),
        screenshot_rl,
        ocr_rl: ocr_rl.clone(),
        session_ocr: Arc::new(Mutex::new(HashMap::new())),
        audit_log_path: audit_log_path.clone(),
        activity_log_path: activity_log_path.clone(),
    };

    let session_mgr = Arc::new(LocalSessionManager::default());
    let mut http_cfg = StreamableHttpServerConfig::default().disable_allowed_hosts();
    http_cfg.legacy_session_mode = true;
    http_cfg.json_response = true;

    let service = StreamableHttpService::new(move || Ok(mcp_server.clone()), session_mgr, http_cfg);

    let app_state = AppState {
        live_config,
        hid,
        media,
        kvmd,
        ustreamer,
        ocr,
        memfab,
        ocr_rl,
        audit_log_path,
        activity_log_path,
        alerts_log_path,
        glweb_index_path,
    };

    Router::new()
        .route("/", get(webui::serve_glweb_index))
        .route("/index.html", get(webui::serve_glweb_index))
        .route("/extras/mcp", get(webui::redirect_extras_mcp))
        .route("/extras/mcp/", get(webui::serve_webui_index))
        .route("/extras/mcp/app.css", get(webui::serve_app_css))
        .route("/extras/mcp/app.js", get(webui::serve_app_js))
        .route("/extras/mcp/dock.js", get(webui::serve_dock_js))
        .route("/extras/mcp/api/status", get(webui::api_status))
        .route(
            "/extras/mcp/api/timelapse/days",
            get(webui::api_timelapse_days),
        )
        .route(
            "/extras/mcp/api/timelapse/frames",
            get(webui::api_timelapse_frames),
        )
        .route(
            "/extras/mcp/api/timelapse/frame",
            get(webui::api_timelapse_frame),
        )
        .route(
            "/extras/mcp/api/memory/search",
            get(webui::api_memory_search),
        )
        .route(
            "/extras/mcp/api/memory/recent",
            get(webui::api_memory_recent),
        )
        .route(
            "/extras/mcp/api/ocr/snapshot",
            post(webui::api_ocr_snapshot),
        )
        .route("/extras/mcp/api/audit", get(webui::api_audit))
        .route("/extras/mcp/api/audit/export", get(webui::api_audit_export))
        .route("/extras/mcp/api/webhooks", get(webui::api_webhooks_list))
        .route(
            "/extras/mcp/api/webhooks/config",
            post(webui::api_webhooks_config),
        )
        .route(
            "/extras/mcp/api/webhooks/rules",
            post(webui::api_webhooks_rule_upsert),
        )
        .route(
            "/extras/mcp/api/webhooks/rules/delete",
            post(webui::api_webhooks_rule_delete),
        )
        .route(
            "/extras/mcp/api/webhooks/test",
            post(webui::api_webhooks_test),
        )
        .route("/extras/mcp/api/config", post(webui::api_config_update))
        .route("/extras/mcp/api/key-rotate", post(webui::api_key_rotate))
        .route("/extras/mcp/api/hid/reset", post(webui::api_hid_reset))
        .route(
            "/extras/mcp/api/memory/purge",
            post(webui::api_memory_purge),
        )
        .route(
            "/api/mcp/media/ws",
            any(
                |State(st): State<AppState>, req: Request<Body>| async move {
                    proxy_media_ws(req, st.media.clone(), st.live_config.clone()).await
                },
            ),
        )
        .route("/api/mcp", any_service(service))
        .with_state(app_state.clone())
        .fallback(any_service(tower::service_fn(
            |_req: Request<Body>| async {
                Ok::<_, std::convert::Infallible>(
                    (
                        StatusCode::NOT_FOUND,
                        axum::Json(json!({ "error": "not found" })),
                    )
                        .into_response(),
                )
            },
        )))
        .layer(middleware::from_fn_with_state(
            app_state,
            auth_and_delete_mw,
        ))
}

async fn auth_and_delete_mw(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response<Body> {
    let path = req.uri().path();
    // WebUI routes are protected by Nginx `auth_request /auth_check;` (cookie auth);
    // `/api/mcp/media/ws` verifies scoped `glk_media_*` tokens directly.
    if path == "/api/mcp/media/ws"
        || path == "/"
        || path == "/index.html"
        || path == "/extras/mcp"
        || path.starts_with("/extras/mcp/")
    {
        return next.run(req).await;
    }

    let cfg = state.live_config.current();
    if !cfg.mcp_enabled {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(json!({ "error": "MCP service is disabled" })),
        )
            .into_response();
    }

    let auth_hdr = req
        .headers()
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());

    if !verify_bearer_constant_time(auth_hdr, &cfg.api_key_sha256) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "error": "invalid MCP API key" })),
        )
            .into_response();
    }

    if *req.method() == Method::DELETE {
        if let Err(err) = state.hid.reset().await {
            tracing::warn!(error = %err, "HID reset on DELETE /api/mcp failed");
        }
        let _ = next.run(req).await;
        return StatusCode::NO_CONTENT.into_response();
    }

    next.run(req).await
}
