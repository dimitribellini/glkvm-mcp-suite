use crate::media::MediaBackend;
use glkvm_core::coords::MouseButton;
use glkvm_core::imaging::NormRegion;
use glkvm_core::keys::KeyCode;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum InspectMode {
    Text,
    Diff,
    Status,
    Wait,
    Screenshot,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KvmInspectArgs {
    /// Mode: "text" (default NPU OCR), "diff" (session OCR delta), "status", "wait", or "screenshot".
    #[serde(default = "default_inspect_mode")]
    pub mode: InspectMode,
    /// Skip payload when frame dHash matches this 16-hex hash.
    pub if_changed_since: Option<String>,
    /// Optional normalized [0..1] crop region for screenshot or OCR.
    pub region: Option<NormRegion>,
    /// Max JPEG width for screenshot (default 1024).
    pub max_width: Option<u32>,
    /// JPEG quality 10..95 (default 65).
    pub quality: Option<u8>,
    /// Max text chars cap (default from config).
    pub max_chars: Option<usize>,
    /// Wait timeout in seconds (1..=30, default 10).
    pub timeout_sec: Option<u64>,
    /// Consider screen settled after N unchanged ms in wait mode.
    pub stable_ms: Option<u64>,
    /// Target text for wait mode (NPU OCR).
    pub search_text: Option<String>,
}

fn default_inspect_mode() -> InspectMode {
    InspectMode::Text
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum InputAction {
    Click {
        x: f64,
        y: f64,
        button: Option<MouseButton>,
        clicks: Option<u8>,
    },
    Move {
        x: f64,
        y: f64,
    },
    MoveRelative {
        #[serde(rename = "deltaX")]
        delta_x: i32,
        #[serde(rename = "deltaY")]
        delta_y: i32,
    },
    Scroll {
        #[serde(rename = "deltaX")]
        delta_x: Option<i32>,
        #[serde(rename = "deltaY")]
        delta_y: i32,
    },
    Type {
        text: String,
        slow: Option<bool>,
    },
    Keys {
        keys: Vec<KeyCode>,
        #[serde(rename = "holdMs")]
        hold_ms: Option<u64>,
    },
    WaitMs {
        ms: u64,
    },
    ResetHid,
    ClickText {
        text: String,
        index: Option<usize>,
        button: Option<MouseButton>,
        clicks: Option<u8>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum VerifyMode {
    Diff,
    Text,
    None,
    Screenshot,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvmInputArgs {
    /// Batch of 1..=16 sequential HID/wait actions executed in one turn.
    pub steps: Option<Vec<InputAction>>,
    /// Single action alternative to `steps`.
    #[serde(flatten)]
    pub single: Option<InputAction>,
    /// Post-batch verification: "diff" (default), "text", "none", or "screenshot".
    pub verify: Option<VerifyMode>,
}

impl JsonSchema for KvmInputArgs {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("KvmInputArgs")
    }

    fn json_schema(_gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "steps": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 16,
                    "description": "1..=16 sequential actions in one turn (or pass single-action fields at top level).",
                    "items": {
                        "type": "object",
                        "required": ["action"],
                        "properties": {
                            "action": {
                                "type": "string",
                                "enum": ["click_text", "click", "move", "move_relative", "scroll", "type", "keys", "wait_ms", "reset_hid"]
                            },
                            "text": { "type": "string" },
                            "index": { "type": "integer", "minimum": 0 },
                            "x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                            "y": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                            "button": { "type": "string", "enum": ["left", "right", "middle", "back", "forward"] },
                            "clicks": { "type": "integer", "minimum": 1, "maximum": 3 },
                            "deltaX": { "type": "integer" },
                            "deltaY": { "type": "integer" },
                            "slow": { "type": "boolean" },
                            "keys": { "type": "array", "items": { "type": "string" } },
                            "holdMs": { "type": "integer", "minimum": 25 },
                            "ms": { "type": "integer", "minimum": 0, "maximum": 5000 }
                        }
                    }
                },
                "action": { "type": "string", "description": "Single-step shorthand when steps is omitted." },
                "verify": { "type": "string", "enum": ["diff", "text", "none", "screenshot"], "default": "diff" }
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PowerBackend {
    Auto,
    Atx,
    Fingerbot,
    Wol,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    On,
    OffSoft,
    OffHard,
    Reset,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KvmPowerArgs {
    #[serde(default = "default_power_backend")]
    pub backend: PowerBackend,
    pub action: PowerAction,
    pub mac: Option<String>,
    /// Must be true to execute power action.
    pub confirm: Option<bool>,
    /// Audit log reason.
    pub reason: Option<String>,
}

fn default_power_backend() -> PowerBackend {
    PowerBackend::Auto
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MsdOp {
    Status,
    Connect,
    Disconnect,
    WriteRemote,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KvmMsdArgs {
    pub op: MsdOp,
    pub url: Option<String>,
    pub image: Option<String>,
    pub insecure: Option<bool>,
    /// Must be true for mutating MSD operations.
    pub confirm: Option<bool>,
    /// Audit log reason for mutating MSD operations.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryOp {
    Current,
    Recent,
    Search,
    Read,
    List,
    TimelapseList,
    TimelapseFrame,
    Schema,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvmMemoryArgs {
    pub op: MemoryOp,
    pub query: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub episode_id: Option<i64>,
    pub capture_id: Option<i64>,
    pub frame_id: Option<String>,
    pub since_ts: Option<i64>,
    pub until_ts: Option<i64>,
    pub max_chars: Option<usize>,
    pub max_width: Option<u32>,
    pub quality: Option<u8>,
}

impl JsonSchema for KvmMemoryArgs {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("KvmMemoryArgs")
    }

    fn json_schema(_gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "required": ["op"],
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["current", "recent", "search", "read", "list", "timelapse_list", "timelapse_frame", "schema"]
                },
                "query": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50 },
                "offset": { "type": "integer", "minimum": 0 },
                "episodeId": { "type": "integer" },
                "captureId": { "type": "integer" },
                "frameId": { "type": "string" },
                "sinceTs": { "type": "integer" },
                "untilTs": { "type": "integer" },
                "maxChars": { "type": "integer", "minimum": 128 },
                "maxWidth": { "type": "integer" },
                "quality": { "type": "integer" }
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaOp {
    Help,
    Create,
    Status,
    Close,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KvmMediaArgs {
    pub op: MediaOp,
    /// Signaling backend: "auto" (default: pion -> janus), "pion", or "janus".
    pub backend: Option<MediaBackend>,
    /// Session ID for op="close" (omitting closes all sessions).
    pub session_id: Option<String>,
    /// Scoped token lifetime in seconds (60..=600, default 600).
    pub ttl_sec: Option<u64>,
}
