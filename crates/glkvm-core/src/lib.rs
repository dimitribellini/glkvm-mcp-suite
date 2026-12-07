//! Shared configuration, auth, rate limiting, HID safety math, and local IPC clients for `glkvm-mcp-suite`.

pub mod audit;
pub mod auth;
pub mod config;
pub mod coords;
pub mod imaging;
pub mod keys;
pub mod kvmd;
pub mod memfab;
pub mod ocr;
pub mod ratelimit;
pub mod unix_http;
pub mod ustreamer;
pub mod webhooks;

pub use config::{
    AppConfig, DEFAULT_ACTIVITY_LOG_PATH, DEFAULT_AUDIT_LOG_PATH, DEFAULT_CONFIG_PATH,
    DEFAULT_GLWEB_INDEX_PATH, DEFAULT_JANUS_WS_SOCK, DEFAULT_KVMD_SOCK, DEFAULT_MEMFAB_SOCK,
    DEFAULT_OCR_BOXES_SOCK, DEFAULT_OCR_SERVICE_SOCK, DEFAULT_PION_WS_SOCK, DEFAULT_USTREAMER_SOCK,
};
pub use webhooks::DEFAULT_ALERTS_LOG_PATH;

/// Current suite semantic version from Cargo metadata.
pub const SUITE_VERSION: &str = env!("CARGO_PKG_VERSION");
