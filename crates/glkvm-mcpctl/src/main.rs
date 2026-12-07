//! Administrative and pre-flight CLI for `glkvm-mcp-suite`.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use glkvm_core::auth::generate_api_key;
use glkvm_core::config::{
    load_config, save_config_atomic, AppConfig, DEFAULT_CONFIG_PATH, DEFAULT_JANUS_WS_SOCK,
    DEFAULT_KVMD_SOCK, DEFAULT_PION_WS_SOCK, DEFAULT_USTREAMER_SOCK,
};
use glkvm_core::kvmd::KvmdClient;
use glkvm_core::memfab::MemfabClient;
use glkvm_core::ocr::OcrClient;
use glkvm_core::ustreamer::UstreamerClient;
use std::ffi::c_void;
use std::path::{Path, PathBuf};

const BASE_DIR: &str = "/userdata/glkvm-mcp";
const NGINX_EXTRAS_DIR: &str = "/usr/share/kvmd/extras/mcp";
const USER_SCRIPTS_DIR: &str = "/etc/kvmd/user/scripts";
const MAX_COMBINED_RSS_KB: u64 = 200 * 1024;
const MAX_USERDATA_KB: u64 = 350 * 1024;

#[derive(Parser)]
#[command(name = "glkvm-mcpctl", version = glkvm_core::SUITE_VERSION)]
#[command(about = "Manage and verify glkvm-mcp-suite on GL.iNet Comet Pro (GL-RM10)")]
struct Cli {
    /// Path to MCP config file.
    #[arg(long, default_value = DEFAULT_CONFIG_PATH)]
    config: PathBuf,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Phase 0 pre-flight check: verify bundled SQLite FTS5 and dynamic RKNN runtime loading.
    Preflight {
        /// Path to Rockchip RKNN runtime shared library on target device.
        #[arg(long, default_value = "/usr/lib/librknnrt.so")]
        rknn_lib: String,
        /// Skip loading librknnrt.so (useful on non-NPU development hosts).
        #[arg(long)]
        skip_rknn: bool,
    },
    /// Print suite version information.
    Version,
    /// Initialize `/etc/kvmd/user/mcp/config.json` with safe defaults (chmod 0600).
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Enable MCP service (and optionally memfab, timelapse, media, or destructive ops).
    Enable {
        #[arg(long)]
        memfab: bool,
        #[arg(long)]
        timelapse: bool,
        #[arg(long)]
        media: bool,
        #[arg(long)]
        destructive: bool,
    },
    /// Disable MCP service (or all optional subsystems with `--all`).
    Disable {
        #[arg(long)]
        all: bool,
    },
    /// Generate and store a new Bearer API key (`sha256:<hex>`). Plaintext shown once.
    KeyRotate,
    /// Show current configuration flags and daemon socket/process status.
    Status,
    /// Run diagnostics (config perms, kvmd/ustreamer/mcp sockets, nginx drop-ins, RSS & disk budgets).
    Doctor,
    /// Idempotently restore overlay symlinks post-OTA (`/usr/bin/glkvm-mcpctl`, nginx extras, S99glkvm-mcp).
    RestoreLinks {
        /// Also test nginx and restart `S99kvmd-nginx` and `S99glkvm-mcp`.
        #[arg(long)]
        restart: bool,
    },
}

fn verify_bundled_fts5() -> Result<String> {
    let conn = rusqlite::Connection::open_in_memory().context("open in-memory SQLite DB")?;
    let sqlite_ver = rusqlite::version().to_string();

    conn.execute_batch(
        "CREATE VIRTUAL TABLE probe USING fts5(title, body, tokenize='unicode61');
         INSERT INTO probe (title, body) VALUES ('Comet Pro', 'RV1126B NPU OCR memory fabric');",
    )
    .context("create and populate FTS5 virtual table")?;

    let matched: String = conn
        .query_row(
            "SELECT title FROM probe WHERE probe MATCH 'rv1126b'",
            [],
            |row| row.get(0),
        )
        .context("query FTS5 virtual table")?;

    if matched != "Comet Pro" {
        bail!("unexpected FTS5 query result: {matched}");
    }

    Ok(sqlite_ver)
}

fn verify_rknn_library(path: &str) -> Result<()> {
    let lib = unsafe { libloading::Library::new(path) }
        .with_context(|| format!("dlopen RKNN runtime at {path}"))?;

    let _sym: libloading::Symbol<'_, *const c_void> = unsafe { lib.get(b"rknn_init\0") }
        .with_context(|| format!("resolve symbol `rknn_init` in {path}"))?;

    Ok(())
}

fn run_preflight(rknn_lib: &str, skip_rknn: bool) -> Result<()> {
    let sqlite_ver = verify_bundled_fts5()?;
    println!("[OK] rusqlite bundled FTS5 (unicode61), SQLite {sqlite_ver}");

    if skip_rknn {
        println!("[SKIP] librknnrt check skipped (--skip-rknn)");
    } else {
        verify_rknn_library(rknn_lib)?;
        println!("[OK] loaded {rknn_lib} (rknn_init resolved)");
    }

    Ok(())
}

fn cmd_init(config_path: &Path, force: bool) -> Result<()> {
    if config_path.exists() && !force {
        println!(
            "Config already exists at {} (use --force to reset)",
            config_path.display()
        );
        return Ok(());
    }
    let cfg = AppConfig::default();
    save_config_atomic(config_path, &cfg)?;
    println!(
        "Initialized safe config at {} (0600)",
        config_path.display()
    );
    Ok(())
}

fn cmd_enable(
    config_path: &Path,
    memfab: bool,
    timelapse: bool,
    media: bool,
    destructive: bool,
) -> Result<()> {
    let mut cfg = load_config(config_path)?;
    if cfg.api_key_sha256.is_empty() {
        bail!("api_key_sha256 is empty; run `glkvm-mcpctl key-rotate` before enabling MCP");
    }
    cfg.mcp_enabled = true;
    if memfab {
        cfg.memfab_enabled = true;
    }
    if timelapse {
        cfg.timelapse_enabled = true;
    }
    if media {
        cfg.media_sessions_enabled = true;
    }
    if destructive {
        cfg.destructive_ops_enabled = true;
    }
    save_config_atomic(config_path, &cfg)?;
    println!(
        "Updated {} (mcp_enabled={}, memfab={}, timelapse={}, media={}, destructive={})",
        config_path.display(),
        cfg.mcp_enabled,
        cfg.memfab_enabled,
        cfg.timelapse_enabled,
        cfg.media_sessions_enabled,
        cfg.destructive_ops_enabled
    );
    Ok(())
}

fn cmd_disable(config_path: &Path, all: bool) -> Result<()> {
    let mut cfg = load_config(config_path)?;
    cfg.mcp_enabled = false;
    if all {
        cfg.memfab_enabled = false;
        cfg.timelapse_enabled = false;
        cfg.destructive_ops_enabled = false;
        cfg.media_sessions_enabled = false;
    }
    save_config_atomic(config_path, &cfg)?;
    println!("Updated {} (mcp_enabled=false)", config_path.display());
    Ok(())
}

fn cmd_key_rotate(config_path: &Path) -> Result<()> {
    let mut cfg = load_config(config_path)?;
    let (plaintext, digest) = generate_api_key()?;
    cfg.api_key_sha256 = digest;
    save_config_atomic(config_path, &cfg)?;
    println!(
        "Rotated Bearer API key in {} (0600).",
        config_path.display()
    );
    println!("Save this key now (it will NOT be shown again):");
    println!("{plaintext}");
    Ok(())
}

fn cmd_status(config_path: &Path) -> Result<()> {
    let cfg = load_config(config_path)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "version": glkvm_core::SUITE_VERSION,
            "config_path": config_path,
            "config_exists": config_path.exists(),
            "mcp_enabled": cfg.mcp_enabled,
            "memfab_enabled": cfg.memfab_enabled,
            "timelapse_enabled": cfg.timelapse_enabled,
            "media_sessions_enabled": cfg.media_sessions_enabled,
            "destructive_ops_enabled": cfg.destructive_ops_enabled,
            "web_ui_enabled": cfg.web_ui_enabled,
            "web_ui_dock_enabled": cfg.web_ui_dock_enabled,
            "audit_log_typed_text": cfg.audit_log_typed_text,
            "api_key_configured": !cfg.api_key_sha256.is_empty(),
            "mcp_socket_exists": Path::new(&cfg.socket_path).exists(),
            "memfab_socket_exists": Path::new(&cfg.memfab_socket).exists(),
            "ocr_boxes_socket_exists": Path::new(&cfg.ocr_boxes_socket).exists(),
            "ocr_service_socket_exists": Path::new(&cfg.ocr_service_socket).exists(),
            "rss_kb": total_suite_rss_kb(),
        }))?
    );
    Ok(())
}

async fn cmd_doctor(config_path: &Path) -> Result<()> {
    let mut failures = 0usize;
    let cfg = load_config(config_path)?;

    if config_path.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(config_path)?.permissions().mode() & 0o777;
            if mode == 0o600 {
                println!("[OK] config {} mode 0600", config_path.display());
            } else {
                println!(
                    "[FAIL] config {} mode {:04o} (expected 0600)",
                    config_path.display(),
                    mode
                );
                failures += 1;
            }
        }
    } else {
        println!(
            "[WARN] config {} missing (run `init`)",
            config_path.display()
        );
    }

    let kvmd = KvmdClient::new(DEFAULT_KVMD_SOCK);
    match kvmd.get_info().await {
        Ok(_) => println!("[OK] kvmd.sock reachable via SO_PEERCRED"),
        Err(e) => {
            println!("[FAIL] kvmd.sock unreachable: {e}");
            failures += 1;
        }
    }

    let ustreamer = UstreamerClient::new(DEFAULT_USTREAMER_SOCK);
    match ustreamer.get_state().await {
        Ok(_) => println!("[OK] ustreamer.sock reachable"),
        Err(e) => {
            println!("[FAIL] ustreamer.sock unreachable: {e}");
            failures += 1;
        }
    }

    if Path::new(&cfg.socket_path).exists() {
        println!("[OK] mcp socket present at {}", cfg.socket_path);
    } else {
        println!("[FAIL] mcp socket missing at {}", cfg.socket_path);
        failures += 1;
    }

    let ocr_client = OcrClient::new(&cfg.ocr_boxes_socket);
    match ocr_client.health().await {
        Ok(h) if h.models_loaded => {
            println!(
                "[OK] ocr-boxes.sock healthy (models loaded, sdk={})",
                h.sdk_version.as_deref().unwrap_or("unknown")
            );
            if Path::new(&cfg.ocr_service_socket).exists() {
                println!(
                    "[OK] kvmd ocr-service.sock active at {}",
                    cfg.ocr_service_socket
                );
            } else {
                println!("[FAIL] ocr-service.sock missing despite models loaded");
                failures += 1;
            }
        }
        Ok(_) => {
            println!("[WARN] ocr-boxes.sock reachable in degraded mode (deploy .rknn models to /userdata/glkvm-mcp/models/)");
        }
        Err(e) => {
            println!("[WARN] ocr-boxes.sock unreachable (glkvm-ocr-rknnd not running): {e}");
        }
    }

    if cfg.memfab_db_path == "/userdata/media" || cfg.memfab_db_path.starts_with("/userdata/media/")
    {
        println!(
            "[FAIL] memfab_db_path {} must reside on ext4, not exfat /userdata/media",
            cfg.memfab_db_path
        );
        failures += 1;
    }

    let memfab_client = MemfabClient::new(&cfg.memfab_socket);
    match memfab_client.health().await {
        Ok(h) => {
            println!(
                "[OK] memfab.sock healthy (v{}, episodes={}, captures={}, msd_paused={})",
                h.version, h.episodes, h.captures, h.msd_paused
            );
        }
        Err(e) => {
            if cfg.memfab_enabled {
                println!("[FAIL] memfab.sock unreachable while memfab_enabled=true: {e}");
                failures += 1;
            } else {
                println!("[OK] memfab disabled (memfab_enabled=false)");
            }
        }
    }

    for f in [
        "manifest.yaml",
        "nginx.ctx-http.conf",
        "nginx.ctx-server.conf",
    ] {
        let p = Path::new(NGINX_EXTRAS_DIR).join(f);
        if p.exists() {
            println!("[OK] nginx drop-in {}", p.display());
        } else {
            println!("[FAIL] nginx drop-in missing: {}", p.display());
            failures += 1;
        }
    }

    let autostart_hook = Path::new(USER_SCRIPTS_DIR).join("S99glkvm-mcp");
    if autostart_hook.exists() {
        println!("[OK] autostart hook {}", autostart_hook.display());
    } else {
        println!(
            "[FAIL] autostart hook missing: {}",
            autostart_hook.display()
        );
        failures += 1;
    }

    if cfg.media_sessions_enabled {
        let pion_ok = Path::new(DEFAULT_PION_WS_SOCK).exists();
        let janus_ok = Path::new(DEFAULT_JANUS_WS_SOCK).exists();
        if pion_ok || janus_ok {
            println!("[OK] media signaling socket available (pion={pion_ok}, janus={janus_ok})");
        } else {
            println!("[FAIL] media_sessions_enabled=true but neither pion-ws.sock nor janus-ws.sock exists");
            failures += 1;
        }
    }

    let rss_kb = total_suite_rss_kb();
    if rss_kb <= MAX_COMBINED_RSS_KB {
        println!(
            "[OK] combined suite RSS = {} MiB (<= 200 MiB)",
            rss_kb / 1024
        );
    } else {
        println!(
            "[FAIL] combined suite RSS = {} MiB (> 200 MiB)",
            rss_kb / 1024
        );
        failures += 1;
    }

    let disk_kb = dir_size_kb(Path::new(BASE_DIR));
    if disk_kb <= MAX_USERDATA_KB {
        println!(
            "[OK] {BASE_DIR} disk usage = {} MiB (<= 350 MiB)",
            disk_kb / 1024
        );
    } else {
        println!(
            "[FAIL] {BASE_DIR} disk usage = {} MiB (> 350 MiB)",
            disk_kb / 1024
        );
        failures += 1;
    }

    if failures > 0 {
        bail!("doctor found {failures} failing check(s)");
    }
    Ok(())
}

fn cmd_restore_links(config_path: &Path, restart: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let base = Path::new(BASE_DIR);
        std::fs::create_dir_all(NGINX_EXTRAS_DIR)?;
        std::fs::set_permissions(NGINX_EXTRAS_DIR, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("chmod 0755 {NGINX_EXTRAS_DIR}"))?;
        std::fs::create_dir_all(USER_SCRIPTS_DIR)?;
        std::fs::set_permissions(USER_SCRIPTS_DIR, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("chmod 0755 {USER_SCRIPTS_DIR}"))?;
        let links = [
            (
                base.join("bin/glkvm-mcpctl"),
                PathBuf::from("/usr/bin/glkvm-mcpctl"),
            ),
            (
                base.join("deploy/manifest.yaml"),
                Path::new(NGINX_EXTRAS_DIR).join("manifest.yaml"),
            ),
            (
                base.join("deploy/nginx.ctx-http.conf"),
                Path::new(NGINX_EXTRAS_DIR).join("nginx.ctx-http.conf"),
            ),
            (
                base.join("deploy/nginx.ctx-server.conf"),
                Path::new(NGINX_EXTRAS_DIR).join("nginx.ctx-server.conf"),
            ),
            (
                base.join("deploy/S99glkvm-mcp"),
                Path::new(USER_SCRIPTS_DIR).join("S99glkvm-mcp"),
            ),
            (
                base.join("deploy/S99glkvm-mcp"),
                PathBuf::from("/etc/init.d/S99glkvm-mcp"),
            ),
        ];
        for (src, dst) in links {
            if !src.exists() {
                bail!("expected source file missing: {}", src.display());
            }
            if dst.exists() || dst.symlink_metadata().is_ok() {
                let _ = std::fs::remove_file(&dst);
            }
            symlink(&src, &dst)
                .with_context(|| format!("symlink {} -> {}", dst.display(), src.display()))?;
            println!("[OK] {} -> {}", dst.display(), src.display());
        }

        if config_path.exists() {
            std::fs::set_permissions(config_path, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("chmod 0600 {}", config_path.display()))?;
            println!("[OK] enforced mode 0600 on {}", config_path.display());
        }

        let override_path = Path::new("/etc/kvmd/override.yaml");
        let snippet_path = base.join("deploy/override.yaml.snippet");
        if override_path.exists() && snippet_path.exists() {
            let cur = std::fs::read_to_string(override_path)?;
            if !cur.contains("usc:") {
                let bak = Path::new("/etc/kvmd/override.yaml.bak.glkvm-mcp");
                if !bak.exists() {
                    let _ = std::fs::copy(override_path, bak);
                }
                let snippet = std::fs::read_to_string(&snippet_path)?;
                let mut updated = cur;
                if !updated.ends_with('\n') {
                    updated.push('\n');
                }
                updated.push_str(&snippet);
                std::fs::write(override_path, updated)?;
                println!("[OK] restored kvmd USC override in /etc/kvmd/override.yaml");
            }
        }

        if restart {
            use std::process::Command;
            let st_nginx_test = Command::new("nginx")
                .args([
                    "-t",
                    "-p",
                    "/etc/kvmd/nginx",
                    "-c",
                    "/etc/kvmd/nginx-kvmd.conf",
                ])
                .status()
                .context("run nginx -t")?;
            if !st_nginx_test.success() {
                bail!("nginx config test failed");
            }
            if Path::new("/etc/init.d/S99kvmd-nginx").exists() {
                let st_nginx = Command::new("/etc/init.d/S99kvmd-nginx")
                    .arg("restart")
                    .status()
                    .context("restart S99kvmd-nginx")?;
                if !st_nginx.success() {
                    bail!("S99kvmd-nginx restart failed");
                }
                println!("[OK] restarted S99kvmd-nginx");
            }
            let st_mcp = Command::new("/etc/init.d/S99glkvm-mcp")
                .arg("restart")
                .status()
                .context("restart S99glkvm-mcp")?;
            if !st_mcp.success() {
                bail!("S99glkvm-mcp restart failed");
            }
            println!("[OK] restarted S99glkvm-mcp");
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (config_path, restart);
        bail!("restore-links is only supported on Unix targets")
    }
}

fn total_suite_rss_kb() -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let comm_path = entry.path().join("comm");
        let Ok(comm) = std::fs::read_to_string(comm_path) else {
            continue;
        };
        let comm = comm.trim();
        if !matches!(comm, "glkvm-mcpd" | "glkvm-ocr-rknnd" | "glkvm-memfabd") {
            continue;
        }
        if let Ok(status) = std::fs::read_to_string(entry.path().join("status")) {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    if let Some(kb_str) = rest.split_whitespace().next() {
                        if let Ok(kb) = kb_str.parse::<u64>() {
                            total += kb;
                        }
                    }
                }
            }
        }
    }
    total
}

fn dir_size_kb(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                bytes += meta.len();
            } else if meta.is_dir() {
                bytes += dir_size_kb(&entry.path()) * 1024;
            }
        }
    }
    bytes / 1024
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Preflight {
            rknn_lib,
            skip_rknn,
        } => run_preflight(&rknn_lib, skip_rknn),
        Commands::Version => {
            println!("glkvm-mcpctl {}", glkvm_core::SUITE_VERSION);
            Ok(())
        }
        Commands::Init { force } => cmd_init(&cli.config, force),
        Commands::Enable {
            memfab,
            timelapse,
            media,
            destructive,
        } => cmd_enable(&cli.config, memfab, timelapse, media, destructive),
        Commands::Disable { all } => cmd_disable(&cli.config, all),
        Commands::KeyRotate => cmd_key_rotate(&cli.config),
        Commands::Status => cmd_status(&cli.config),
        Commands::Doctor => cmd_doctor(&cli.config).await,
        Commands::RestoreLinks { restart } => cmd_restore_links(&cli.config, restart),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_sqlite_fts5_works() {
        let ver = verify_bundled_fts5().expect("bundled SQLite FTS5 probe");
        assert!(!ver.is_empty());
    }
}
