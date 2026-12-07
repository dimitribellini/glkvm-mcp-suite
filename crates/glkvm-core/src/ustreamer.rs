//! Unauthenticated local `ustreamer` client (`/run/kvmd/ustreamer.sock`).

use crate::unix_http::UnixHttpClient;
use anyhow::Result;
use bytes::Bytes;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Async client for `ustreamer` over `/run/kvmd/ustreamer.sock`.
#[derive(Debug, Clone)]
pub struct UstreamerClient {
    http: UnixHttpClient,
}

impl UstreamerClient {
    /// Create a new `UstreamerClient` targeting `socket_path`.
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            http: UnixHttpClient::new(socket_path),
        }
    }

    pub fn socket_path(&self) -> &Path {
        self.http.socket_path()
    }

    /// Query `GET /state` on `ustreamer.sock`.
    pub async fn get_state(&self) -> Result<Value> {
        self.http.get_json("/state").await
    }

    /// Fetch raw JPEG bytes from `GET /snapshot` on `ustreamer.sock`.
    pub async fn get_snapshot(&self) -> Result<Bytes> {
        self.http.get_bytes("/snapshot").await
    }

    /// Fetch scaled preview JPEG bytes with fallback to `/snapshot`.
    pub async fn get_preview_snapshot(&self, max_width: u32, quality: u8) -> Result<Bytes> {
        let path = format!(
            "/snapshot?preview=true&preview_max_width={max_width}&preview_quality={quality}"
        );
        match self.http.get_bytes(&path).await {
            Ok(bytes) if !bytes.is_empty() => Ok(bytes),
            _ => self.get_snapshot().await,
        }
    }
}
