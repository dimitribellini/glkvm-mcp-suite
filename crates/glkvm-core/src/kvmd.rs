//! Typed `kvmd` Unix domain socket client (`/run/kvmd/kvmd.sock` via `SO_PEERCRED`).

use crate::unix_http::{encode_query_component, UnixHttpClient};
use anyhow::{bail, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Standard GLKVM JSON envelope `{ "ok": bool, "result": ... }`.
#[derive(Debug, Clone, Deserialize)]
pub struct KvmdEnvelope<T> {
    pub ok: bool,
    pub result: T,
}

/// Error payload returned inside `{ "ok": false, "result": { "error": ..., "error_msg": ... } }`.
#[derive(Debug, Clone, Deserialize)]
pub struct KvmdErrorBody {
    pub error: Option<String>,
    pub error_msg: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HidOutputs {
    #[serde(default)]
    pub active: String,
    #[serde(default)]
    pub available: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HidKeyboardState {
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub outputs: Option<HidOutputs>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HidMouseState {
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub absolute: bool,
    #[serde(default)]
    pub outputs: Option<HidOutputs>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HidState {
    #[serde(default)]
    pub busy: bool,
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub online: bool,
    pub keyboard: HidKeyboardState,
    pub mouse: HidMouseState,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AtxState {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub busy: bool,
    #[serde(default)]
    pub power: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MsdDriveState {
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub cdrom: bool,
    #[serde(default)]
    pub image: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MsdState {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub busy: bool,
    pub drive: Option<MsdDriveState>,
    pub drive_partition: Option<MsdDriveState>,
    #[serde(default)]
    pub storage: Value,
}

/// Async client for `kvmd` over `/run/kvmd/kvmd.sock`.
#[derive(Debug, Clone)]
pub struct KvmdClient {
    http: UnixHttpClient,
}

impl KvmdClient {
    /// Create a new `KvmdClient` targeting `socket_path`.
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            http: UnixHttpClient::new(socket_path),
        }
    }

    pub fn socket_path(&self) -> &Path {
        self.http.socket_path()
    }

    async fn get_ok<T: serde::de::DeserializeOwned>(&self, path_and_query: &str) -> Result<T> {
        let bytes = self.http.get_bytes(path_and_query).await?;
        decode_kvmd_result(&bytes, path_and_query)
    }

    async fn post_ok(
        &self,
        path_and_query: &str,
        body: Option<(Bytes, &'static str)>,
    ) -> Result<Value> {
        let bytes = self.http.post_bytes(path_and_query, body).await?;
        decode_kvmd_result(&bytes, path_and_query)
    }

    pub async fn get_info(&self) -> Result<Value> {
        self.get_ok("/info").await
    }

    pub async fn get_hid(&self) -> Result<HidState> {
        self.get_ok("/hid").await
    }

    pub async fn hid_reset(&self) -> Result<()> {
        let _: Value = self.post_ok("/hid/reset", None).await?;
        Ok(())
    }

    pub async fn hid_set_params_mouse_output(&self, mouse_output: &str) -> Result<()> {
        let q = encode_query_component(mouse_output);
        let _: Value = self
            .post_ok(&format!("/hid/set_params?mouse_output={q}"), None)
            .await?;
        Ok(())
    }

    pub async fn hid_send_key(&self, key: &str, state: Option<bool>, finish: bool) -> Result<()> {
        let mut path = format!("/hid/events/send_key?key={}", encode_query_component(key));
        if let Some(s) = state {
            path.push_str(&format!("&state={}", if s { "true" } else { "false" }));
        }
        if finish {
            path.push_str("&finish=true");
        }
        let _: Value = self.post_ok(&path, None).await?;
        Ok(())
    }

    pub async fn hid_send_mouse_button(&self, button: &str, state: Option<bool>) -> Result<()> {
        let mut path = format!(
            "/hid/events/send_mouse_button?button={}",
            encode_query_component(button)
        );
        if let Some(s) = state {
            path.push_str(&format!("&state={}", if s { "true" } else { "false" }));
        }
        let _: Value = self.post_ok(&path, None).await?;
        Ok(())
    }

    pub async fn hid_send_mouse_move(&self, to_x: i32, to_y: i32) -> Result<()> {
        let path = format!("/hid/events/send_mouse_move?to_x={to_x}&to_y={to_y}");
        let _: Value = self.post_ok(&path, None).await?;
        Ok(())
    }

    pub async fn hid_send_mouse_relative(&self, delta_x: i8, delta_y: i8) -> Result<()> {
        let path = format!("/hid/events/send_mouse_relative?delta_x={delta_x}&delta_y={delta_y}");
        let _: Value = self.post_ok(&path, None).await?;
        Ok(())
    }

    pub async fn hid_send_mouse_wheel(&self, delta_x: i8, delta_y: i8) -> Result<()> {
        let path = format!("/hid/events/send_mouse_wheel?delta_x={delta_x}&delta_y={delta_y}");
        let _: Value = self.post_ok(&path, None).await?;
        Ok(())
    }

    pub async fn hid_print(&self, text: &str, keymap: &str, slow: bool) -> Result<()> {
        let path = format!(
            "/hid/print?keymap={}&slow={}",
            encode_query_component(keymap),
            if slow { "true" } else { "false" }
        );
        let _: Value = self
            .post_ok(
                &path,
                Some((Bytes::copy_from_slice(text.as_bytes()), "text/plain")),
            )
            .await?;
        Ok(())
    }

    pub async fn get_atx(&self) -> Result<AtxState> {
        self.get_ok("/atx").await
    }

    pub async fn atx_power(&self, action: &str) -> Result<Value> {
        let path = format!("/atx/power?action={}", encode_query_component(action));
        self.post_ok(&path, None).await
    }

    pub async fn fingerbot_exist(&self) -> Result<bool> {
        let v: Value = self.get_ok("/fingerbot/exist").await?;
        Ok(v.get("exist").and_then(Value::as_bool).unwrap_or(false))
    }

    pub async fn fingerbot_click(&self) -> Result<Value> {
        self.post_ok("/fingerbot/click", None).await
    }

    pub async fn wol_wake(&self, mac: &str) -> Result<Value> {
        let path = format!("/wol/wake?mac={}", encode_query_component(mac));
        self.post_ok(&path, None).await
    }

    pub async fn get_msd(&self) -> Result<MsdState> {
        self.get_ok("/msd").await
    }

    pub async fn msd_set_params(&self, image: Option<&str>) -> Result<Value> {
        let path = match image {
            Some(img) => format!("/msd/set_params?image={}", encode_query_component(img)),
            None => "/msd/set_params".to_string(),
        };
        self.post_ok(&path, None).await
    }

    pub async fn msd_set_connected(&self, connected: bool) -> Result<Value> {
        let path = format!(
            "/msd/set_connected?connected={}",
            if connected { "true" } else { "false" }
        );
        self.post_ok(&path, None).await
    }

    /// Stream `/msd/write_remote` NDJSON response lines and return all parsed JSON events.
    pub async fn msd_write_remote(
        &self,
        url: &str,
        image: Option<&str>,
        insecure: bool,
    ) -> Result<Vec<Value>> {
        let mut path = format!(
            "/msd/write_remote?url={}&insecure={}",
            encode_query_component(url),
            if insecure { "true" } else { "false" }
        );
        if let Some(img) = image {
            path.push_str(&format!("&image={}", encode_query_component(img)));
        }
        let bytes = self.http.post_bytes(&path, None).await?;
        let text = String::from_utf8_lossy(&bytes);
        let mut events = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                events.push(v);
            }
        }
        Ok(events)
    }
}

fn decode_kvmd_result<T: serde::de::DeserializeOwned>(bytes: &[u8], op: &str) -> Result<T> {
    let raw: Value = serde_json::from_slice(bytes)?;
    let ok = raw.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        let err_name = raw
            .pointer("/result/error")
            .and_then(Value::as_str)
            .unwrap_or("KvmdError");
        let err_msg = raw
            .pointer("/result/error_msg")
            .and_then(Value::as_str)
            .unwrap_or("unknown kvmd error");
        bail!("kvmd {op} returned ok=false ({err_name}: {err_msg})");
    }
    let result = raw.get("result").cloned().unwrap_or(Value::Null);
    Ok(serde_json::from_value(result)?)
}
