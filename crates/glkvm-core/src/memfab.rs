//! Shared `v1` Unix HTTP types and client for `glkvm-memfabd` (`/run/kvmd/memfab.sock`).

use crate::unix_http::UnixHttpClient;
use anyhow::{bail, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const MEMFAB_PROTOCOL_VERSION: u32 = 1;

/// Health response returned by `glkvm-memfabd` (`GET /health`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemfabHealthResponse {
    pub ok: bool,
    pub version: u32,
    pub memfab_enabled: bool,
    pub timelapse_enabled: bool,
    pub msd_paused: bool,
    pub db_bytes: u64,
    pub episodes: u64,
    pub captures: u64,
    pub timelapse_frames: u64,
    pub timelapse_bytes: u64,
}

/// Tool descriptor list returned by `GET /v1/tools`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemfabToolsResponse {
    pub version: u32,
    pub tools: Vec<Value>,
}

/// Request sent to `POST /v1/tools/call`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemfabCallRequest {
    pub version: u32,
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

/// Response returned by `POST /v1/tools/call`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemfabCallResponse {
    pub version: u32,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Request sent to `POST /v1/interlock` before/after MSD operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemfabInterlockRequest {
    pub msd_connected: bool,
}

/// Summary of one `YYYY-MM-DD` directory inside `/userdata/media/.glkvm-timelapse/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelapseDayInfo {
    pub date: String,
    pub count: u64,
    pub bytes: u64,
}

/// Response returned by `GET /v1/timelapse/days`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelapseDaysResponse {
    pub msd_paused: bool,
    pub days: Vec<TimelapseDayInfo>,
}

/// Async client for `glkvm-memfabd` over `/run/kvmd/memfab.sock`.
#[derive(Debug, Clone)]
pub struct MemfabClient {
    http: UnixHttpClient,
}

impl MemfabClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            http: UnixHttpClient::new(socket_path),
        }
    }

    pub fn socket_path(&self) -> &Path {
        self.http.socket_path()
    }

    pub async fn health(&self) -> Result<MemfabHealthResponse> {
        self.http.get_json("/health").await
    }

    pub async fn list_tools(&self) -> Result<MemfabToolsResponse> {
        self.http.get_json("/v1/tools").await
    }

    pub async fn call_tool(&self, name: impl Into<String>, arguments: Value) -> Result<Value> {
        let req = MemfabCallRequest {
            version: MEMFAB_PROTOCOL_VERSION,
            name: name.into(),
            arguments,
        };
        let body = Bytes::from(serde_json::to_vec(&req)?);
        let resp = self
            .http
            .post_bytes("/v1/tools/call", Some((body, "application/json")))
            .await?;
        if resp.is_empty() {
            bail!("empty response from memfab.sock");
        }
        let parsed: MemfabCallResponse = serde_json::from_slice(&resp)?;
        if !parsed.ok {
            bail!(
                "{}",
                parsed
                    .error
                    .unwrap_or_else(|| "memfab tool call failed".to_string())
            );
        }
        Ok(parsed.result.unwrap_or(Value::Null))
    }

    pub async fn set_msd_interlock(&self, msd_connected: bool) -> Result<Value> {
        let body = Bytes::from(serde_json::to_vec(&MemfabInterlockRequest {
            msd_connected,
        })?);
        let resp = self
            .http
            .post_bytes("/v1/interlock", Some((body, "application/json")))
            .await?;
        Ok(serde_json::from_slice(&resp)?)
    }

    pub async fn timelapse_days(&self) -> Result<TimelapseDaysResponse> {
        self.http.get_json("/v1/timelapse/days").await
    }

    pub async fn timelapse_jpeg(
        &self,
        frame_id: &str,
        max_width: Option<u32>,
        quality: Option<u8>,
    ) -> Result<Bytes> {
        let mut path = format!(
            "/v1/timelapse/jpeg?frameId={}",
            crate::unix_http::encode_query_component(frame_id)
        );
        if let Some(w) = max_width.filter(|&w| w > 0) {
            path.push_str(&format!("&maxWidth={w}"));
        }
        if let Some(q) = quality {
            path.push_str(&format!("&quality={q}"));
        }
        self.http.get_bytes(&path).await
    }

    pub async fn purge(&self) -> Result<Value> {
        self.http
            .post_json(
                "/v1/purge",
                Some((Bytes::from_static(b"{}"), "application/json")),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn memfab_v1_contracts_roundtrip() {
        let call_req = MemfabCallRequest {
            version: MEMFAB_PROTOCOL_VERSION,
            name: "search".to_string(),
            arguments: json!({ "query": "proxmox", "limit": 5 }),
        };
        let encoded = serde_json::to_string(&call_req).unwrap();
        let decoded: MemfabCallRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, call_req);

        let call_resp = MemfabCallResponse {
            version: MEMFAB_PROTOCOL_VERSION,
            ok: true,
            result: Some(json!({ "matches": [] })),
            error: None,
        };
        let encoded_resp = serde_json::to_string(&call_resp).unwrap();
        let decoded_resp: MemfabCallResponse = serde_json::from_str(&encoded_resp).unwrap();
        assert_eq!(decoded_resp, call_resp);

        let interlock = MemfabInterlockRequest {
            msd_connected: true,
        };
        let json_val = serde_json::to_value(&interlock).unwrap();
        assert_eq!(json_val, json!({ "msdConnected": true }));
    }
}
