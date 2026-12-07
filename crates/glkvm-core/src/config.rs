use crate::webhooks::WebhookRule;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Default configuration path preserved across GLKVM OTA updates (`S23config`).
pub const DEFAULT_CONFIG_PATH: &str = "/etc/kvmd/user/mcp/config.json";

/// Default audit log path for destructive operations (`ext4`).
pub const DEFAULT_AUDIT_LOG_PATH: &str = "/userdata/glkvm-mcp/audit.log";

/// Default rolling JSONL activity log path for all AI MCP tool calls (`ext4`).
pub const DEFAULT_ACTIVITY_LOG_PATH: &str = "/userdata/glkvm-mcp/activity.jsonl";

/// Default stock GLKVM web entry page for optional runtime `dock.js` injection.
pub const DEFAULT_GLWEB_INDEX_PATH: &str = "/usr/share/kvmd/glweb/index.html";

/// Default `kvmd` Unix domain socket (`SO_PEERCRED` USC).
pub const DEFAULT_KVMD_SOCK: &str = "/run/kvmd/kvmd.sock";

/// Default `ustreamer` Unix domain socket.
pub const DEFAULT_USTREAMER_SOCK: &str = "/run/kvmd/ustreamer.sock";

/// Default `glkvm-ocr-rknnd` bounding-box HTTP Unix socket.
pub const DEFAULT_OCR_BOXES_SOCK: &str = "/run/kvmd/ocr-boxes.sock";

/// Default `glkvm-ocr-rknnd` GLKVM binary OCR Unix socket.
pub const DEFAULT_OCR_SERVICE_SOCK: &str = "/run/kvmd/ocr-service.sock";

/// Default `glkvm-memfabd` v1 Unix domain socket.
pub const DEFAULT_MEMFAB_SOCK: &str = "/run/kvmd/memfab.sock";

/// Default GLKVM `gl-pion` WebRTC WebSocket Unix domain socket.
pub const DEFAULT_PION_WS_SOCK: &str = "/run/kvmd/pion-ws.sock";

/// Default GLKVM `kvmd-janus` WebRTC WebSocket Unix domain socket.
pub const DEFAULT_JANUS_WS_SOCK: &str = "/run/kvmd/janus-ws.sock";

fn default_true() -> bool {
    true
}

/// Persistent configuration stored at `/etc/kvmd/user/mcp/config.json` (`chmod 0600`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Master toggle for `/api/mcp` (`false` returns `403`).
    pub mcp_enabled: bool,
    /// Enable `glkvm-memfabd` indexing and the `kvm_memory` tool.
    pub memfab_enabled: bool,
    /// Enable Screen Timelapse capture into `timelapse_dir`.
    pub timelapse_enabled: bool,
    /// Explicit opt-in for destructive `kvm_power` and `kvm_msd` tools.
    pub destructive_ops_enabled: bool,
    /// Enable Phase 4 WebRTC `kvm_media` session tokens.
    pub media_sessions_enabled: bool,
    /// Expose legacy NanoKVM-Go individual tool names (`false` by default).
    pub compat_nanokvm_tools: bool,
    /// Enable integrated `/extras/mcp/` admin Web UI (protected by GLKVM cookie auth).
    #[serde(default = "default_true")]
    pub web_ui_enabled: bool,
    /// Inject fail-safe top-bar `AI & Timelapse` dock into GLKVM WebUI (`/`).
    #[serde(default = "default_true")]
    pub web_ui_dock_enabled: bool,
    /// Record plaintext `kvm_input(type=...)` strings in activity log (`false` masks secrets).
    #[serde(default)]
    pub audit_log_typed_text: bool,
    /// Stored Bearer key digest formatted as `sha256:<hex>`.
    pub api_key_sha256: String,
    /// Unix socket path where `glkvm-mcpd` listens.
    pub socket_path: String,
    /// Unix socket path exposed by `glkvm-memfabd`.
    pub memfab_socket: String,
    /// Unix socket path exposed by `glkvm-ocr-rknnd` for bounding-box JSON.
    pub ocr_boxes_socket: String,
    /// Unix socket path exposed by `glkvm-ocr-rknnd` for GLKVM native OCR protocol.
    pub ocr_service_socket: String,
    /// SQLite FTS5 database path (must reside on `ext4`, never `exfat`).
    pub memfab_db_path: String,
    /// Screen Timelapse directory on `/userdata/media` (`exfat`), interlocked with USB MSD.
    pub timelapse_dir: String,
    /// Maximum Timelapse ring size in GiB.
    pub timelapse_max_gb: u64,
    /// Maximum Memory Fabric SQLite DB size in MiB.
    pub memfab_max_db_mb: u64,
    /// Memory Fabric ambient sampling interval in seconds.
    pub sample_interval_sec: u64,
    /// Default character cap for compact MCP text/snippet replies.
    pub default_max_chars: usize,
    /// Master opt-in toggle for OCR keyword webhook alerts (`false` by default).
    #[serde(default)]
    pub webhooks_enabled: bool,
    /// Configured OCR keyword webhook alert rules.
    #[serde(default)]
    pub webhook_rules: Vec<WebhookRule>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            mcp_enabled: false,
            memfab_enabled: false,
            timelapse_enabled: false,
            destructive_ops_enabled: false,
            media_sessions_enabled: false,
            compat_nanokvm_tools: false,
            web_ui_enabled: true,
            web_ui_dock_enabled: true,
            audit_log_typed_text: false,
            api_key_sha256: String::new(),
            socket_path: "/run/kvmd/mcp.sock".to_string(),
            memfab_socket: "/run/kvmd/memfab.sock".to_string(),
            ocr_boxes_socket: "/run/kvmd/ocr-boxes.sock".to_string(),
            ocr_service_socket: "/run/kvmd/ocr-service.sock".to_string(),
            memfab_db_path: "/userdata/glkvm-mcp/memfab/memfab.db".to_string(),
            timelapse_dir: "/userdata/media/.glkvm-timelapse".to_string(),
            timelapse_max_gb: 4,
            memfab_max_db_mb: 250,
            sample_interval_sec: 10,
            default_max_chars: 4000,
            webhooks_enabled: false,
            webhook_rules: Vec::new(),
        }
    }
}

/// Load configuration from `path` (if missing, returns `AppConfig::default()`).
pub fn load_config(path: impl AsRef<Path>) -> Result<AppConfig> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(AppConfig::default());
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read config at {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parse config at {}", path.display()))
}

/// Atomically persist `cfg` to `path` with `0o600` permissions on Unix.
pub fn save_config_atomic(path: impl AsRef<Path>, cfg: &AppConfig) -> Result<()> {
    let path = path.as_ref();
    let parent = path
        .parent()
        .context("config path must have a parent directory")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create config directory {}", parent.display()))?;

    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("config"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    let mut json = serde_json::to_string_pretty(cfg).context("serialize config")?;
    json.push('\n');

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_path)
            .with_context(|| format!("open temp config {}", tmp_path.display()))?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
    }

    #[cfg(not(unix))]
    {
        std::fs::write(&tmp_path, json.as_bytes())?;
    }

    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("rename temp config to {}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 {}", path.display()))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_safe_and_roundtrips() {
        let cfg = AppConfig::default();
        assert!(!cfg.mcp_enabled);
        assert!(!cfg.memfab_enabled);
        assert!(!cfg.timelapse_enabled);
        assert!(!cfg.destructive_ops_enabled);
        assert!(!cfg.media_sessions_enabled);
        assert!(!cfg.compat_nanokvm_tools);
        assert!(cfg.web_ui_enabled);
        assert!(cfg.web_ui_dock_enabled);
        assert!(!cfg.audit_log_typed_text);
        assert!(!cfg.webhooks_enabled);
        assert!(cfg.webhook_rules.is_empty());
        assert_eq!(cfg.socket_path, "/run/kvmd/mcp.sock");
        assert_eq!(cfg.memfab_db_path, "/userdata/glkvm-mcp/memfab/memfab.db");
        assert_eq!(cfg.default_max_chars, 4000);

        let json = serde_json::to_string_pretty(&cfg).expect("serialize default config");
        let parsed: AppConfig = serde_json::from_str(&json).expect("deserialize default config");
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn partial_json_uses_safe_defaults() {
        let parsed: AppConfig =
            serde_json::from_str(r#"{"mcp_enabled": true}"#).expect("deserialize partial config");
        assert!(parsed.mcp_enabled);
        assert!(!parsed.destructive_ops_enabled);
        assert!(parsed.web_ui_enabled);
        assert!(parsed.web_ui_dock_enabled);
        assert!(!parsed.audit_log_typed_text);
        assert!(!parsed.webhooks_enabled);
        assert!(parsed.webhook_rules.is_empty());
        assert_eq!(parsed.timelapse_max_gb, 4);
        assert_eq!(parsed.memfab_max_db_mb, 250);
    }

    #[test]
    fn save_and_load_atomic_preserves_0600() {
        let dir = std::env::temp_dir().join(format!("glkvm-cfg-test-{}", std::process::id()));
        let cfg_path = dir.join("config.json");
        let cfg = AppConfig {
            mcp_enabled: true,
            api_key_sha256: "sha256:abcd".to_string(),
            ..AppConfig::default()
        };
        save_config_atomic(&cfg_path, &cfg).expect("save atomic");
        let loaded = load_config(&cfg_path).expect("load config");
        assert_eq!(loaded, cfg);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
