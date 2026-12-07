use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

/// Exact 115 Web `KeyboardEvent.code` names supported by `kvmd` (`WEB_TO_EVDEV`).
///
/// Evdev names (`KEY_A`) and informal aliases (`Ctrl`, `Esc`, `Win`) intentionally fail deserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyCode {
    AltLeft,
    AltRight,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    AudioVolumeDown,
    AudioVolumeMute,
    AudioVolumeUp,
    Backquote,
    Backslash,
    Backspace,
    BracketLeft,
    BracketRight,
    CapsLock,
    Comma,
    ContextMenu,
    ControlLeft,
    ControlRight,
    Convert,
    Delete,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    End,
    Enter,
    Equal,
    Escape,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F20,
    Home,
    Insert,
    IntlBackslash,
    IntlRo,
    IntlYen,
    KanaMode,
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    MetaLeft,
    MetaRight,
    Minus,
    NonConvert,
    NumLock,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadAdd,
    NumpadDecimal,
    NumpadDivide,
    NumpadEnter,
    NumpadMultiply,
    NumpadSubtract,
    PageDown,
    PageUp,
    Pause,
    Period,
    Power,
    PrintScreen,
    Quote,
    ScrollLock,
    Semicolon,
    ShiftLeft,
    ShiftRight,
    Slash,
    Space,
    Tab,
}

impl KeyCode {
    /// Wire string expected by `kvmd` `/hid/events/send_key`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AltLeft => "AltLeft",
            Self::AltRight => "AltRight",
            Self::ArrowDown => "ArrowDown",
            Self::ArrowLeft => "ArrowLeft",
            Self::ArrowRight => "ArrowRight",
            Self::ArrowUp => "ArrowUp",
            Self::AudioVolumeDown => "AudioVolumeDown",
            Self::AudioVolumeMute => "AudioVolumeMute",
            Self::AudioVolumeUp => "AudioVolumeUp",
            Self::Backquote => "Backquote",
            Self::Backslash => "Backslash",
            Self::Backspace => "Backspace",
            Self::BracketLeft => "BracketLeft",
            Self::BracketRight => "BracketRight",
            Self::CapsLock => "CapsLock",
            Self::Comma => "Comma",
            Self::ContextMenu => "ContextMenu",
            Self::ControlLeft => "ControlLeft",
            Self::ControlRight => "ControlRight",
            Self::Convert => "Convert",
            Self::Delete => "Delete",
            Self::Digit0 => "Digit0",
            Self::Digit1 => "Digit1",
            Self::Digit2 => "Digit2",
            Self::Digit3 => "Digit3",
            Self::Digit4 => "Digit4",
            Self::Digit5 => "Digit5",
            Self::Digit6 => "Digit6",
            Self::Digit7 => "Digit7",
            Self::Digit8 => "Digit8",
            Self::Digit9 => "Digit9",
            Self::End => "End",
            Self::Enter => "Enter",
            Self::Equal => "Equal",
            Self::Escape => "Escape",
            Self::F1 => "F1",
            Self::F2 => "F2",
            Self::F3 => "F3",
            Self::F4 => "F4",
            Self::F5 => "F5",
            Self::F6 => "F6",
            Self::F7 => "F7",
            Self::F8 => "F8",
            Self::F9 => "F9",
            Self::F10 => "F10",
            Self::F11 => "F11",
            Self::F12 => "F12",
            Self::F20 => "F20",
            Self::Home => "Home",
            Self::Insert => "Insert",
            Self::IntlBackslash => "IntlBackslash",
            Self::IntlRo => "IntlRo",
            Self::IntlYen => "IntlYen",
            Self::KanaMode => "KanaMode",
            Self::KeyA => "KeyA",
            Self::KeyB => "KeyB",
            Self::KeyC => "KeyC",
            Self::KeyD => "KeyD",
            Self::KeyE => "KeyE",
            Self::KeyF => "KeyF",
            Self::KeyG => "KeyG",
            Self::KeyH => "KeyH",
            Self::KeyI => "KeyI",
            Self::KeyJ => "KeyJ",
            Self::KeyK => "KeyK",
            Self::KeyL => "KeyL",
            Self::KeyM => "KeyM",
            Self::KeyN => "KeyN",
            Self::KeyO => "KeyO",
            Self::KeyP => "KeyP",
            Self::KeyQ => "KeyQ",
            Self::KeyR => "KeyR",
            Self::KeyS => "KeyS",
            Self::KeyT => "KeyT",
            Self::KeyU => "KeyU",
            Self::KeyV => "KeyV",
            Self::KeyW => "KeyW",
            Self::KeyX => "KeyX",
            Self::KeyY => "KeyY",
            Self::KeyZ => "KeyZ",
            Self::MetaLeft => "MetaLeft",
            Self::MetaRight => "MetaRight",
            Self::Minus => "Minus",
            Self::NonConvert => "NonConvert",
            Self::NumLock => "NumLock",
            Self::Numpad0 => "Numpad0",
            Self::Numpad1 => "Numpad1",
            Self::Numpad2 => "Numpad2",
            Self::Numpad3 => "Numpad3",
            Self::Numpad4 => "Numpad4",
            Self::Numpad5 => "Numpad5",
            Self::Numpad6 => "Numpad6",
            Self::Numpad7 => "Numpad7",
            Self::Numpad8 => "Numpad8",
            Self::Numpad9 => "Numpad9",
            Self::NumpadAdd => "NumpadAdd",
            Self::NumpadDecimal => "NumpadDecimal",
            Self::NumpadDivide => "NumpadDivide",
            Self::NumpadEnter => "NumpadEnter",
            Self::NumpadMultiply => "NumpadMultiply",
            Self::NumpadSubtract => "NumpadSubtract",
            Self::PageDown => "PageDown",
            Self::PageUp => "PageUp",
            Self::Pause => "Pause",
            Self::Period => "Period",
            Self::Power => "Power",
            Self::PrintScreen => "PrintScreen",
            Self::Quote => "Quote",
            Self::ScrollLock => "ScrollLock",
            Self::Semicolon => "Semicolon",
            Self::ShiftLeft => "ShiftLeft",
            Self::ShiftRight => "ShiftRight",
            Self::Slash => "Slash",
            Self::Space => "Space",
            Self::Tab => "Tab",
        }
    }

    /// Returns `true` for the 8 HID modifier keys.
    pub const fn is_modifier(self) -> bool {
        matches!(
            self,
            Self::ControlLeft
                | Self::ControlRight
                | Self::ShiftLeft
                | Self::ShiftRight
                | Self::AltLeft
                | Self::AltRight
                | Self::MetaLeft
                | Self::MetaRight
        )
    }

    /// Keys that must never use bare click-without-state `send_key` (8 modifiers + `PrintScreen`).
    pub const fn forbids_bare_send_key(self) -> bool {
        self.is_modifier() || matches!(self, Self::PrintScreen)
    }
}

impl JsonSchema for KeyCode {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("KeyCode")
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "Exact Web KeyboardEvent.code (115 keys, e.g. KeyA, Enter, ControlLeft, ArrowUp, F1); evdev names rejected."
        })
    }
}

/// Result of pre-validating text against the `en-us` HID keymap before calling `/hid/print`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TypedTextReport {
    pub accepted: String,
    pub typed: usize,
    pub skipped_count: usize,
    pub skipped: Vec<String>,
}

/// Filter `text` to `en-us` printable ASCII (`0x20..=0x7E`) plus `\n` and `\t`, reporting skipped chars.
pub fn validate_en_us_text(text: &str) -> TypedTextReport {
    let mut accepted = String::with_capacity(text.len());
    let mut skipped = Vec::new();
    let mut typed = 0usize;

    for ch in text.chars() {
        if matches!(ch, ' '..='~' | '\n' | '\t') {
            accepted.push(ch);
            typed += 1;
        } else {
            skipped.push(ch.to_string());
        }
    }

    TypedTextReport {
        accepted,
        typed,
        skipped_count: skipped.len(),
        skipped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_and_shorthand_keys_are_rejected() {
        for invalid in [r#""KEY_A""#, r#""Ctrl""#, r#""Esc""#, r#""Win""#, r#""a""#] {
            assert!(
                serde_json::from_str::<KeyCode>(invalid).is_err(),
                "expected {invalid} to be rejected"
            );
        }
        assert_eq!(
            serde_json::from_str::<KeyCode>(r#""ControlLeft""#).unwrap(),
            KeyCode::ControlLeft
        );
        assert!(KeyCode::ControlLeft.is_modifier());
        assert!(KeyCode::PrintScreen.forbids_bare_send_key());
        assert!(!KeyCode::KeyA.forbids_bare_send_key());
    }

    #[test]
    fn validates_en_us_runes_explicitly() {
        let rep = validate_en_us_text("Hello\tWorld!\n你好🚀");
        assert_eq!(rep.accepted, "Hello\tWorld!\n");
        assert_eq!(rep.typed, 13);
        assert_eq!(rep.skipped_count, 3);
        assert_eq!(rep.skipped, vec!["你", "好", "🚀"]);
    }
}
