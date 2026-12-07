//! Scoped 10-minute WebRTC media session tokens and Unix WebSocket proxy (`/api/mcp/media/ws`).

use crate::app::LiveConfig;
use axum::body::Body;
use axum::http::{HeaderValue, Request, Response, StatusCode};
use axum::response::IntoResponse;
use hyper_util::rt::TokioIo;
use rand::Rng;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const MAX_ACTIVE_MEDIA_SESSIONS: usize = 4;
const MIN_MEDIA_TTL_SEC: u64 = 60;
const MAX_MEDIA_TTL_SEC: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MediaBackend {
    Auto,
    Pion,
    Janus,
}

impl MediaBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            MediaBackend::Auto => "auto",
            MediaBackend::Pion => "pion",
            MediaBackend::Janus => "janus",
        }
    }
}

#[derive(Debug, Clone)]
struct MediaSession {
    session_id: String,
    backend: MediaBackend,
    socket_path: PathBuf,
    token_sha256: [u8; 32],
    expires_at: Instant,
    expires_at_unix: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedMediaSession {
    pub session_id: String,
    pub backend: String,
    pub token: String,
    pub ws_path: String,
    pub ttl_sec: u64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaSessionInfo {
    pub session_id: String,
    pub backend: String,
    pub remaining_sec: u64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaStatusReport {
    pub pion_available: bool,
    pub janus_available: bool,
    pub active_sessions: Vec<MediaSessionInfo>,
}

pub struct MediaSessionManager {
    pion_sock: PathBuf,
    janus_sock: PathBuf,
    sessions: Mutex<HashMap<String, MediaSession>>,
}

impl MediaSessionManager {
    pub fn new(pion_sock: impl Into<PathBuf>, janus_sock: impl Into<PathBuf>) -> Self {
        Self {
            pion_sock: pion_sock.into(),
            janus_sock: janus_sock.into(),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn resolve_backend(&self, requested: MediaBackend) -> anyhow::Result<(MediaBackend, PathBuf)> {
        match requested {
            MediaBackend::Auto => {
                if self.pion_sock.exists() {
                    Ok((MediaBackend::Pion, self.pion_sock.clone()))
                } else if self.janus_sock.exists() {
                    Ok((MediaBackend::Janus, self.janus_sock.clone()))
                } else {
                    anyhow::bail!(
                        "no WebRTC signaling socket found ({} or {})",
                        self.pion_sock.display(),
                        self.janus_sock.display()
                    );
                }
            }
            MediaBackend::Pion => {
                if !self.pion_sock.exists() {
                    anyhow::bail!("pion socket missing at {}", self.pion_sock.display());
                }
                Ok((MediaBackend::Pion, self.pion_sock.clone()))
            }
            MediaBackend::Janus => {
                if !self.janus_sock.exists() {
                    anyhow::bail!("janus socket missing at {}", self.janus_sock.display());
                }
                Ok((MediaBackend::Janus, self.janus_sock.clone()))
            }
        }
    }

    pub fn create(
        &self,
        requested: MediaBackend,
        ttl_sec: Option<u64>,
    ) -> anyhow::Result<CreatedMediaSession> {
        let (backend, socket_path) = self.resolve_backend(requested)?;
        let ttl = ttl_sec
            .unwrap_or(MAX_MEDIA_TTL_SEC)
            .clamp(MIN_MEDIA_TTL_SEC, MAX_MEDIA_TTL_SEC);

        let now = Instant::now();
        let mut guard = self.sessions.lock().expect("media sessions mutex poisoned");
        guard.retain(|_, s| s.expires_at > now);

        if guard.len() >= MAX_ACTIVE_MEDIA_SESSIONS {
            anyhow::bail!("maximum concurrent media sessions ({MAX_ACTIVE_MEDIA_SESSIONS}) reached; close one first");
        }

        let mut id_bytes = [0u8; 8];
        let mut tok_bytes = [0u8; 32];
        let mut rng = rand::rng();
        rng.fill_bytes(&mut id_bytes);
        rng.fill_bytes(&mut tok_bytes);

        let session_id = format!("med_{}", hex::encode(id_bytes));
        let token = format!("glk_media_{}", hex::encode(tok_bytes));
        let token_sha256: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let expires_at = now + Duration::from_secs(ttl);
        let expires_at_unix = chrono::Utc::now().timestamp() + ttl as i64;

        guard.insert(
            session_id.clone(),
            MediaSession {
                session_id: session_id.clone(),
                backend,
                socket_path,
                token_sha256,
                expires_at,
                expires_at_unix,
            },
        );

        let ws_path = format!("/api/mcp/media/ws?token={token}");
        Ok(CreatedMediaSession {
            session_id,
            backend: backend.as_str().to_string(),
            token,
            ws_path,
            ttl_sec: ttl,
            expires_at: expires_at_unix,
        })
    }

    pub fn verify_token(&self, token: &str) -> Option<(String, PathBuf, Duration)> {
        if token.is_empty() {
            return None;
        }
        let presented: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let now = Instant::now();
        let mut guard = self.sessions.lock().expect("media sessions mutex poisoned");
        guard.retain(|_, s| s.expires_at > now);

        let mut matched: Option<(String, PathBuf, Duration)> = None;
        for s in guard.values() {
            let mut diff = 0u8;
            for (&a, &b) in presented.iter().zip(s.token_sha256.iter()) {
                diff |= a ^ b;
            }
            if diff == 0 {
                let rem = s.expires_at.saturating_duration_since(now);
                matched = Some((s.session_id.clone(), s.socket_path.clone(), rem));
            }
        }
        matched
    }

    pub fn status(&self) -> MediaStatusReport {
        let now = Instant::now();
        let mut guard = self.sessions.lock().expect("media sessions mutex poisoned");
        guard.retain(|_, s| s.expires_at > now);

        let mut active: Vec<MediaSessionInfo> = guard
            .values()
            .map(|s| MediaSessionInfo {
                session_id: s.session_id.clone(),
                backend: s.backend.as_str().to_string(),
                remaining_sec: s.expires_at.saturating_duration_since(now).as_secs(),
                expires_at: s.expires_at_unix,
            })
            .collect();
        active.sort_by(|a, b| a.session_id.cmp(&b.session_id));

        MediaStatusReport {
            pion_available: Path::new(&self.pion_sock).exists(),
            janus_available: Path::new(&self.janus_sock).exists(),
            active_sessions: active,
        }
    }

    pub fn close(&self, session_id: Option<&str>) -> usize {
        let mut guard = self.sessions.lock().expect("media sessions mutex poisoned");
        match session_id {
            Some(id) => usize::from(guard.remove(id).is_some()),
            None => {
                let count = guard.len();
                guard.clear();
                count
            }
        }
    }
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Handle `GET /api/mcp/media/ws?token=<glk_media_...>`, authenticating token and bridging WebSocket to `pion-ws.sock`/`janus-ws.sock`.
pub async fn proxy_media_ws(
    req: Request<Body>,
    media_mgr: Arc<MediaSessionManager>,
    live_config: Arc<LiveConfig>,
) -> Response<Body> {
    let cfg = live_config.current();
    if !cfg.mcp_enabled || !cfg.media_sessions_enabled {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(json!({ "error": "media sessions are disabled" })),
        )
            .into_response();
    }

    let token = query_param(req.uri().query(), "token").unwrap_or_default();
    let Some((session_id, backend_sock, remaining_ttl)) = media_mgr.verify_token(&token) else {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "error": "invalid or expired media session token" })),
        )
            .into_response();
    };

    let Some(ws_key) = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string)
    else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "error": "missing Sec-WebSocket-Key upgrade header" })),
        )
            .into_response();
    };

    let ws_ver = req
        .headers()
        .get("sec-websocket-version")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("13")
        .to_string();
    let ws_proto = req
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);

    let mut backend_stream = match UnixStream::connect(&backend_sock).await {
        Ok(s) => s,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                axum::Json(json!({
                    "error": format!("failed to connect WebRTC backend {}: {err}", backend_sock.display())
                })),
            )
                .into_response();
        }
    };

    let mut upgrade_req = format!(
        "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: {ws_ver}\r\n"
    );
    if let Some(ref proto) = ws_proto {
        upgrade_req.push_str(&format!("Sec-WebSocket-Protocol: {proto}\r\n"));
    }
    upgrade_req.push_str("\r\n");

    if let Err(err) = backend_stream.write_all(upgrade_req.as_bytes()).await {
        return (
            StatusCode::BAD_GATEWAY,
            axum::Json(json!({ "error": format!("backend WS handshake write failed: {err}") })),
        )
            .into_response();
    }

    let mut hdr_buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 512];
    let hdr_end = loop {
        match backend_stream.read(&mut tmp).await {
            Ok(0) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    axum::Json(json!({ "error": "backend closed connection during WS handshake" })),
                )
                    .into_response();
            }
            Ok(n) => {
                hdr_buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if hdr_buf.len() > 16384 {
                    return (
                        StatusCode::BAD_GATEWAY,
                        axum::Json(json!({ "error": "backend WS handshake headers too large" })),
                    )
                        .into_response();
                }
            }
            Err(err) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    axum::Json(
                        json!({ "error": format!("backend WS handshake read failed: {err}") }),
                    ),
                )
                    .into_response();
            }
        }
    };

    let raw_hdrs = String::from_utf8_lossy(&hdr_buf[..hdr_end]);
    let status_line = raw_hdrs.lines().next().unwrap_or("");
    if !status_line.contains(" 101 ") {
        return (
            StatusCode::BAD_GATEWAY,
            axum::Json(json!({ "error": format!("backend rejected WS upgrade: {status_line}") })),
        )
            .into_response();
    }

    let mut accept_hdr: Option<String> = None;
    let mut resp_proto: Option<String> = None;
    for line in raw_hdrs.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                accept_hdr = Some(v.trim().to_string());
            } else if k.trim().eq_ignore_ascii_case("sec-websocket-protocol") {
                resp_proto = Some(v.trim().to_string());
            }
        }
    }

    let tail = hdr_buf[hdr_end..].to_vec();
    tokio::spawn(async move {
        match hyper::upgrade::on(req).await {
            Ok(upgraded) => {
                let mut client_io = TokioIo::new(upgraded);
                if !tail.is_empty() {
                    if let Err(err) = client_io.write_all(&tail).await {
                        tracing::debug!(session_id = %session_id, error = %err, "media WS initial write failed");
                        return;
                    }
                }
                let _ = tokio::time::timeout(
                    remaining_ttl,
                    tokio::io::copy_bidirectional(&mut client_io, &mut backend_stream),
                )
                .await;
            }
            Err(err) => {
                tracing::debug!(session_id = %session_id, error = %err, "client WS upgrade failed");
            }
        }
    });

    let mut builder = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(http::header::CONNECTION, "Upgrade")
        .header(http::header::UPGRADE, "websocket");
    if let Some(acc) = accept_hdr {
        if let Ok(hv) = HeaderValue::from_str(&acc) {
            builder = builder.header("Sec-WebSocket-Accept", hv);
        }
    }
    if let Some(proto) = resp_proto {
        if let Ok(hv) = HeaderValue::from_str(&proto) {
            builder = builder.header("Sec-WebSocket-Protocol", hv);
        }
    }
    builder.body(Body::empty()).unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to build WS 101 response",
        )
            .into_response()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_tokens_verify_and_revoke_and_enforce_cap() {
        let dir = std::env::temp_dir().join(format!("glkvm-media-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let pion = dir.join("pion-ws.sock");
        let janus = dir.join("janus-ws.sock");
        std::fs::write(&pion, b"").unwrap();
        std::fs::write(&janus, b"").unwrap();

        let mgr = MediaSessionManager::new(&pion, &janus);
        let s1 = mgr.create(MediaBackend::Auto, Some(300)).unwrap();
        assert_eq!(s1.backend, "pion");
        assert!(s1.token.starts_with("glk_media_"));
        assert!(mgr.verify_token(&s1.token).is_some());
        assert!(mgr.verify_token("glk_media_wrong").is_none());

        for _ in 0..3 {
            mgr.create(MediaBackend::Janus, Some(120)).unwrap();
        }
        assert!(mgr.create(MediaBackend::Auto, None).is_err());

        let st = mgr.status();
        assert!(st.pion_available);
        assert!(st.janus_available);
        assert_eq!(st.active_sessions.len(), 4);

        assert_eq!(mgr.close(Some(&s1.session_id)), 1);
        assert!(mgr.verify_token(&s1.token).is_none());
        assert_eq!(mgr.close(None), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
