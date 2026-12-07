use crate::tools::{InputAction, VerifyMode};
use anyhow::{bail, Result};
use glkvm_core::coords::{chunk_relative, normalized_to_hid_abs, MouseButton};
use glkvm_core::keys::{validate_en_us_text, KeyCode};
use glkvm_core::kvmd::{HidState, KvmdClient};
use glkvm_core::ratelimit::RateLimiter;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};
use tokio::task::JoinHandle;

const MIN_KEY_DWELL_MS: u64 = 25;
const WATCHDOG_TIMEOUT_MS: u64 = 250;
const MAX_KEY_HOLD_MS: u64 = 2000;
const MAX_WAIT_STEP_MS: u64 = 5000;
const MAX_STEPS_PER_BATCH: usize = 16;
const MAX_KEYS_IN_CHORD: usize = 6;

/// Serializes all HID operations through `kvmd.sock` with RAII release and rate limiting.
#[derive(Debug, Clone)]
pub struct HidGuard {
    kvmd: Arc<KvmdClient>,
    mutex: Arc<Mutex<()>>,
    rate_limiter: Arc<RateLimiter>,
}

/// RAII guard for held keyboard keys.
///
/// Spawns a `250 ms` stall watchdog and guarantees `POST /hid/reset` on `Drop` if dropped
/// while keys remain held (cancellation, panic, or timeout).
pub struct HeldKeyGuard<'a> {
    _lock: MutexGuard<'a, ()>,
    kvmd: Arc<KvmdClient>,
    held: Vec<KeyCode>,
    watchdog: Option<JoinHandle<()>>,
}

impl<'a> HeldKeyGuard<'a> {
    fn new(lock: MutexGuard<'a, ()>, kvmd: Arc<KvmdClient>, watchdog_ms: u64) -> Self {
        let wd_kvmd = kvmd.clone();
        let watchdog = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(watchdog_ms)).await;
            tracing::warn!(
                watchdog_ms,
                "HidGuard stall watchdog triggered; resetting HID"
            );
            let _ = wd_kvmd.hid_reset().await;
        });
        Self {
            _lock: lock,
            kvmd,
            held: Vec::new(),
            watchdog: Some(watchdog),
        }
    }

    async fn press(&mut self, key: KeyCode) -> Result<()> {
        // Never send bare send_key for modifiers or PrintScreen; always explicit state=true.
        self.kvmd
            .hid_send_key(key.as_str(), Some(true), false)
            .await?;
        self.held.push(key);
        Ok(())
    }

    async fn release_all(&mut self) -> Result<()> {
        if let Some(wd) = self.watchdog.take() {
            wd.abort();
        }
        let mut release_err = None;
        while let Some(key) = self.held.pop() {
            let finish = self.held.is_empty();
            if let Err(err) = self
                .kvmd
                .hid_send_key(key.as_str(), Some(false), finish)
                .await
            {
                release_err = Some(err);
                break;
            }
        }
        if let Some(err) = release_err {
            let _ = self.kvmd.hid_reset().await;
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for HeldKeyGuard<'_> {
    fn drop(&mut self) {
        if let Some(wd) = self.watchdog.take() {
            wd.abort();
        }
        if !self.held.is_empty() {
            let kvmd = self.kvmd.clone();
            self.held.clear();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = kvmd.hid_reset().await;
                });
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct BatchReport {
    pub completed_steps: usize,
    pub total_steps: usize,
    pub failed_step: Option<usize>,
    pub error: Option<String>,
    pub results: Vec<Value>,
}

impl HidGuard {
    pub fn new(kvmd: Arc<KvmdClient>) -> Self {
        Self {
            kvmd,
            mutex: Arc::new(Mutex::new(())),
            rate_limiter: Arc::new(RateLimiter::per_second(20)),
        }
    }

    pub async fn reset(&self) -> Result<()> {
        let _lock = self.mutex.lock().await;
        self.kvmd.hid_reset().await
    }

    pub async fn get_hid_state(&self) -> Result<HidState> {
        self.kvmd.get_hid().await
    }

    fn check_rate_limit(&self) -> Result<()> {
        if let Err(wait) = self.rate_limiter.try_acquire() {
            bail!(
                "HID rate limit (20 req/s) exceeded; retry after {}ms",
                wait.as_millis().max(1)
            );
        }
        Ok(())
    }

    async fn ensure_hid_ready(
        &self,
        need_keyboard: bool,
        need_mouse: bool,
        desired_absolute: Option<bool>,
    ) -> Result<()> {
        let mut hid = self.kvmd.get_hid().await?;
        if !hid.enabled || !hid.connected || !hid.online {
            bail!(
                "USB HID gadget unavailable (enabled={}, connected={}, online={})",
                hid.enabled,
                hid.connected,
                hid.online
            );
        }
        if need_keyboard && !hid.keyboard.online {
            bail!("USB keyboard gadget disconnected (keyboard.online=false)");
        }
        if need_mouse && !hid.mouse.online {
            bail!("USB mouse gadget disconnected (mouse.online=false)");
        }
        if let Some(want_abs) = desired_absolute {
            if hid.mouse.absolute != want_abs {
                let target_mode = if want_abs { "usb" } else { "usb_rel" };
                self.kvmd.hid_set_params_mouse_output(target_mode).await?;
                hid = self.kvmd.get_hid().await?;
                if hid.mouse.absolute != want_abs {
                    bail!(
                        "failed to switch mouse_output to {target_mode} (mouse.absolute={})",
                        hid.mouse.absolute
                    );
                }
            }
        }
        Ok(())
    }

    /// Execute one non-OCR HID/wait step under the HID mutex.
    pub async fn execute_step(&self, step: &InputAction) -> Result<Value> {
        self.execute_one(step).await
    }

    /// Execute `1..=16` sequential input steps under the HID mutex, failing fast on first error.
    pub async fn execute_steps(&self, steps: &[InputAction]) -> BatchReport {
        if steps.is_empty() || steps.len() > MAX_STEPS_PER_BATCH {
            return BatchReport {
                completed_steps: 0,
                total_steps: steps.len(),
                failed_step: Some(0),
                error: Some(format!(
                    "steps must contain between 1 and {MAX_STEPS_PER_BATCH} actions (got {})",
                    steps.len()
                )),
                results: Vec::new(),
            };
        }

        let mut results = Vec::with_capacity(steps.len());
        for (idx, step) in steps.iter().enumerate() {
            match self.execute_one(step).await {
                Ok(val) => results.push(val),
                Err(err) => {
                    return BatchReport {
                        completed_steps: idx,
                        total_steps: steps.len(),
                        failed_step: Some(idx),
                        error: Some(err.to_string()),
                        results,
                    };
                }
            }
        }

        BatchReport {
            completed_steps: steps.len(),
            total_steps: steps.len(),
            failed_step: None,
            error: None,
            results,
        }
    }

    async fn execute_one(&self, step: &InputAction) -> Result<Value> {
        match step {
            InputAction::WaitMs { ms } => {
                if *ms > MAX_WAIT_STEP_MS {
                    bail!("wait_ms cannot exceed {MAX_WAIT_STEP_MS}ms (got {ms})");
                }
                tokio::time::sleep(Duration::from_millis(*ms)).await;
                Ok(json!({ "action": "wait_ms", "ms": ms }))
            }
            InputAction::ResetHid => {
                self.check_rate_limit()?;
                self.reset().await?;
                Ok(json!({ "action": "reset_hid", "ok": true }))
            }
            InputAction::ClickText { .. } => {
                bail!("click_text requires Phase 2 NPU OCR worker (not yet enabled)")
            }
            InputAction::Move { x, y } => {
                let (to_x, to_y) = normalized_to_hid_abs(*x, *y)?;
                self.check_rate_limit()?;
                let _lock = self.mutex.lock().await;
                self.ensure_hid_ready(false, true, Some(true)).await?;
                self.kvmd.hid_send_mouse_move(to_x, to_y).await?;
                Ok(json!({ "action": "move", "toX": to_x, "toY": to_y }))
            }
            InputAction::Click {
                x,
                y,
                button,
                clicks,
            } => {
                let button = button.unwrap_or(MouseButton::Left);
                let clicks = clicks.unwrap_or(1);
                if !(1..=3).contains(&clicks) {
                    bail!("clicks must be 1..=3 (got {clicks})");
                }
                let (to_x, to_y) = normalized_to_hid_abs(*x, *y)?;
                self.check_rate_limit()?;
                let _lock = self.mutex.lock().await;
                self.ensure_hid_ready(false, true, Some(true)).await?;
                self.kvmd.hid_send_mouse_move(to_x, to_y).await?;
                let btn_name = button.kvmd_name();
                for _ in 0..clicks {
                    self.kvmd
                        .hid_send_mouse_button(btn_name, Some(true))
                        .await?;
                    tokio::time::sleep(Duration::from_millis(MIN_KEY_DWELL_MS)).await;
                    self.kvmd
                        .hid_send_mouse_button(btn_name, Some(false))
                        .await?;
                }
                Ok(json!({
                    "action": "click",
                    "button": btn_name,
                    "clicks": clicks,
                    "toX": to_x,
                    "toY": to_y
                }))
            }
            InputAction::MoveRelative { delta_x, delta_y } => {
                let chunks = chunk_relative(*delta_x, *delta_y);
                self.check_rate_limit()?;
                let _lock = self.mutex.lock().await;
                self.ensure_hid_ready(false, true, Some(false)).await?;
                for (dx, dy) in &chunks {
                    self.kvmd.hid_send_mouse_relative(*dx, *dy).await?;
                }
                Ok(json!({
                    "action": "move_relative",
                    "chunks": chunks.len(),
                    "deltaX": delta_x,
                    "deltaY": delta_y
                }))
            }
            InputAction::Scroll { delta_x, delta_y } => {
                let chunks = chunk_relative(delta_x.unwrap_or(0), *delta_y);
                self.check_rate_limit()?;
                let _lock = self.mutex.lock().await;
                self.ensure_hid_ready(false, true, None).await?;
                for (dx, dy) in &chunks {
                    self.kvmd.hid_send_mouse_wheel(*dx, *dy).await?;
                }
                Ok(json!({
                    "action": "scroll",
                    "chunks": chunks.len(),
                    "deltaX": delta_x.unwrap_or(0),
                    "deltaY": delta_y
                }))
            }
            InputAction::Type { text, slow } => {
                let report = validate_en_us_text(text);
                self.check_rate_limit()?;
                let _lock = self.mutex.lock().await;
                self.ensure_hid_ready(true, false, None).await?;
                if !report.accepted.is_empty() {
                    self.kvmd
                        .hid_print(&report.accepted, "en-us", slow.unwrap_or(false))
                        .await?;
                }
                Ok(json!({
                    "action": "type",
                    "typed": report.typed,
                    "skippedCount": report.skipped_count,
                    "skipped": report.skipped
                }))
            }
            InputAction::Keys { keys, hold_ms } => {
                if keys.is_empty() || keys.len() > MAX_KEYS_IN_CHORD {
                    bail!(
                        "keys chord must have 1..={MAX_KEYS_IN_CHORD} keys (got {})",
                        keys.len()
                    );
                }
                if let Some(ms) = *hold_ms {
                    if ms > MAX_KEY_HOLD_MS {
                        bail!("holdMs cannot exceed {MAX_KEY_HOLD_MS}ms (got {ms})");
                    }
                }
                let dwell_ms = hold_ms.unwrap_or(MIN_KEY_DWELL_MS).max(MIN_KEY_DWELL_MS);
                let watchdog_ms = dwell_ms.saturating_add(WATCHDOG_TIMEOUT_MS);
                self.check_rate_limit()?;
                let lock = self.mutex.lock().await;
                self.ensure_hid_ready(true, false, None).await?;
                let mut guard = HeldKeyGuard::new(lock, self.kvmd.clone(), watchdog_ms);
                for &k in keys {
                    if k.forbids_bare_send_key() && keys.len() == 1 {
                        // Explicit press + dwell + release via HeldKeyGuard (never bare send_key).
                    }
                    guard.press(k).await?;
                }
                tokio::time::sleep(Duration::from_millis(dwell_ms)).await;
                guard.release_all().await?;
                Ok(json!({
                    "action": "keys",
                    "keys": keys,
                    "holdMs": dwell_ms
                }))
            }
        }
    }
}

/// Default verification mode helper for `kvm_input`.
pub fn default_verify_mode() -> VerifyMode {
    VerifyMode::Diff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn held_key_guard_drop_triggers_hid_reset_on_unix_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let sock_path =
            std::env::temp_dir().join(format!("glkvm-hidguard-drop-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(4);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some(first_line) = req.lines().next() {
                        let _ = tx.send(first_line.to_string()).await;
                    }
                    let body = r#"{"ok":true,"result":{}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let kvmd = Arc::new(KvmdClient::new(&sock_path));
        let hid = HidGuard::new(kvmd.clone());
        {
            let lock = hid.mutex.lock().await;
            let mut guard = HeldKeyGuard::new(lock, kvmd, WATCHDOG_TIMEOUT_MS);
            guard.press(KeyCode::ControlLeft).await.unwrap();
            // Intentionally drop without calling release_all()!
        }

        let mut seen = Vec::new();
        for _ in 0..2 {
            if let Ok(Some(line)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                seen.push(line);
            }
        }
        assert!(
            seen.iter().any(|l| l.contains("/hid/events/send_key")),
            "expected send_key in {seen:?}"
        );
        assert!(
            seen.iter().any(|l| l.contains("/hid/reset")),
            "expected Drop-triggered /hid/reset in {seen:?}"
        );
        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn keys_hold_ms_over_250ms_does_not_trigger_watchdog_reset() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let sock_path = std::env::temp_dir().join(format!(
            "glkvm-hidguard-hold-300ms-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(8);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("").to_string();
                    let _ = tx.send(first_line.clone()).await;
                    let body = if first_line.starts_with("GET /hid ") {
                        r#"{"ok":true,"result":{"busy":false,"connected":true,"enabled":true,"online":true,"keyboard":{"online":true},"mouse":{"online":true,"absolute":true}}}"#
                    } else {
                        r#"{"ok":true,"result":{}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let kvmd = Arc::new(KvmdClient::new(&sock_path));
        let hid = HidGuard::new(kvmd);
        hid.execute_step(&InputAction::Keys {
            keys: vec![KeyCode::Enter],
            hold_ms: Some(300),
        })
        .await
        .expect("300ms hold should succeed without watchdog reset");

        // Wait briefly to confirm aborted watchdog never fires.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut seen = Vec::new();
        while let Ok(line) = rx.try_recv() {
            seen.push(line);
        }

        assert!(
            seen.iter()
                .any(|l| l.contains("/hid/events/send_key?key=Enter&state=true")),
            "expected press in {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|l| l.contains("/hid/events/send_key?key=Enter&state=false&finish=true")),
            "expected clean release in {seen:?}"
        );
        assert!(
            !seen.iter().any(|l| l.contains("/hid/reset")),
            "watchdog should not fire /hid/reset for valid hold_ms=300: {seen:?}"
        );
        let _ = std::fs::remove_file(&sock_path);
    }
}
