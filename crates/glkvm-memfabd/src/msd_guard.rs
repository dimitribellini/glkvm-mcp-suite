//! USB MSD safety interlock monitoring `/run/kvmd/kvmd.sock` (`GET /msd` + `/ws` events).

use glkvm_core::kvmd::KvmdClient;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::Mutex;

/// Coordinates MSD connection state and active Timelapse file I/O so no handle stays open on `/userdata/media`.
pub struct MsdInterlock {
    /// Conservative fail-closed initial state: `true` (paused) until `kvmd` confirms MSD disconnected.
    msd_connected: AtomicBool,
    /// Explicit manual lock requested by `glkvm-mcpd` (`POST /v1/interlock`) around `kvm_msd` ops.
    manual_override: AtomicBool,
    /// Serializes Timelapse disk I/O with interlock transitions.
    pub io_lock: Mutex<()>,
}

impl Default for MsdInterlock {
    fn default() -> Self {
        Self::new()
    }
}

impl MsdInterlock {
    pub fn new() -> Self {
        Self {
            msd_connected: AtomicBool::new(true),
            manual_override: AtomicBool::new(false),
            io_lock: Mutex::new(()),
        }
    }

    /// Create an interlock already in a known test state (unit tests only).
    pub fn new_for_test(paused: bool) -> Self {
        Self {
            msd_connected: AtomicBool::new(paused),
            manual_override: AtomicBool::new(false),
            io_lock: Mutex::new(()),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.manual_override.load(Ordering::Acquire) || self.msd_connected.load(Ordering::Acquire)
    }

    pub fn update_from_msd_json(&self, v: &Value) -> bool {
        let drive_conn = v
            .pointer("/drive/connected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let part_conn = v
            .pointer("/drive_partition/connected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let busy = v.get("busy").and_then(Value::as_bool).unwrap_or(false);
        let connected = drive_conn || part_conn || busy;
        self.msd_connected.store(connected, Ordering::Release);
        connected
    }

    /// Poll `GET /msd` via `kvmd.sock` (`SO_PEERCRED`); fails safe (`true` = paused) if unreachable.
    pub async fn refresh_from_kvmd(&self, kvmd: &KvmdClient) -> bool {
        match kvmd.get_msd().await {
            Ok(state) => {
                let drive_conn = state.drive.as_ref().is_some_and(|d| d.connected);
                let part_conn = state.drive_partition.as_ref().is_some_and(|d| d.connected);
                let connected = drive_conn || part_conn || state.busy;
                self.msd_connected.store(connected, Ordering::Release);
                self.is_paused()
            }
            Err(err) => {
                tracing::debug!(error = %err, "kvmd /msd poll unavailable; pausing timelapse safely");
                self.msd_connected.store(true, Ordering::Release);
                true
            }
        }
    }

    /// Wait for any active file handle in `TimelapseStore` to close, then set/clear manual interlock.
    pub async fn set_manual_interlock(&self, connected: bool) -> bool {
        let _guard = self.io_lock.lock().await;
        self.manual_override.store(connected, Ordering::Release);
        self.is_paused()
    }
}

/// Spawn background 2s `/msd` poller + `/ws` event listener over `/run/kvmd/kvmd.sock`.
pub fn spawn_msd_watchers(interlock: Arc<MsdInterlock>, kvmd: Arc<KvmdClient>) {
    let poll_interlock = interlock.clone();
    let poll_kvmd = kvmd.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(2));
        loop {
            ticker.tick().await;
            let _ = poll_interlock.refresh_from_kvmd(&poll_kvmd).await;
        }
    });

    let ws_sock = kvmd.socket_path().to_path_buf();
    let ws_interlock = interlock;
    tokio::spawn(async move {
        loop {
            if let Err(err) = watch_kvmd_ws(&ws_sock, &ws_interlock).await {
                tracing::debug!(error = %err, "kvmd /ws watcher disconnected; retrying");
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
}

async fn watch_kvmd_ws(sock_path: &PathBuf, interlock: &MsdInterlock) -> anyhow::Result<()> {
    let mut stream = UnixStream::connect(sock_path).await?;
    let req = concat!(
        "GET /ws HTTP/1.1\r\n",
        "Host: localhost\r\n",
        "Upgrade: websocket\r\n",
        "Connection: Upgrade\r\n",
        "Sec-WebSocket-Key: Z2xrdm0tbWVtZmFiZA==\r\n",
        "Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;

    let mut hdr_buf = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            anyhow::bail!("EOF during /ws handshake");
        }
        hdr_buf.push(byte[0]);
        if hdr_buf.ends_with(b"\r\n\r\n") || hdr_buf.len() >= 8192 {
            break;
        }
    }
    let hdr = String::from_utf8_lossy(&hdr_buf);
    if !hdr.starts_with("HTTP/1.1 101") && !hdr.starts_with("HTTP/1.0 101") {
        anyhow::bail!(
            "unexpected /ws handshake status: {}",
            hdr.lines().next().unwrap_or("")
        );
    }

    loop {
        let (opcode, payload) = read_ws_frame(&mut stream).await?;
        match opcode {
            0x8 => anyhow::bail!("server closed /ws"),
            0x9 => {
                // Ping -> Pong (masked empty payload from client)
                let pong = [0x8A, 0x80, 0, 0, 0, 0];
                stream.write_all(&pong).await?;
            }
            0x1 | 0x0 => {
                if let Ok(v) = serde_json::from_slice::<Value>(&payload) {
                    if v.get("event_type").and_then(Value::as_str) == Some("msd_state") {
                        if let Some(ev) = v.get("event") {
                            let paused = interlock.update_from_msd_json(ev);
                            tracing::debug!(
                                msd_paused = paused,
                                "updated interlock from kvmd /ws msd_state"
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

async fn read_ws_frame(stream: &mut UnixStream) -> anyhow::Result<(u8, Vec<u8>)> {
    let mut b = [0u8; 2];
    stream.read_exact(&mut b).await?;
    let opcode = b[0] & 0x0F;
    let masked = (b[1] & 0x80) != 0;
    let mut len = (b[1] & 0x7F) as u64;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).await?;
        len = u16::from_be_bytes(ext) as u64;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext).await?;
        len = u64::from_be_bytes(ext);
    }
    if len > 2 * 1024 * 1024 {
        anyhow::bail!("ws frame too large: {len}");
    }
    let mask = if masked {
        let mut m = [0u8; 4];
        stream.read_exact(&mut m).await?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; len as usize];
    stream.read_exact(&mut payload).await?;
    if let Some(m) = mask {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= m[i % 4];
        }
    }
    Ok((opcode, payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn interlock_parses_drive_and_partition_states() {
        let guard = MsdInterlock::new();
        assert!(guard.is_paused());

        assert!(!guard.update_from_msd_json(&json!({
            "busy": false,
            "drive": { "connected": false },
            "drive_partition": { "connected": false }
        })));
        assert!(!guard.is_paused());

        assert!(guard.update_from_msd_json(&json!({
            "busy": false,
            "drive": { "connected": false },
            "drive_partition": { "connected": true }
        })));
        assert!(guard.is_paused());
    }

    #[tokio::test]
    async fn manual_interlock_toggles_and_restores_immediately() {
        let guard = MsdInterlock::new_for_test(false);
        assert!(!guard.is_paused());
        assert!(guard.set_manual_interlock(true).await);
        assert!(!guard.set_manual_interlock(false).await);
    }
}
