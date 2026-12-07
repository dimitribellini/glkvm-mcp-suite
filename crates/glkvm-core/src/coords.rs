use anyhow::{bail, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Supported mouse buttons (`back`/`forward` map to GLKVM `up`/`down`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

impl MouseButton {
    pub const fn kvmd_name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
            Self::Back => "up",
            Self::Forward => "down",
        }
    }
}

/// Convert normalized `0.0..=1.0` coordinates to GLKVM HID absolute range `[-32768, 32767]`.
///
/// Rejects out-of-range or non-finite values explicitly instead of silently clamping.
pub fn normalized_to_hid_abs(x: f64, y: f64) -> Result<(i32, i32)> {
    if !x.is_finite() || !y.is_finite() {
        bail!("normalized coordinates must be finite numbers (got x={x}, y={y})");
    }
    if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
        bail!("normalized coordinates out of bounds [0.0, 1.0] (got x={x}, y={y})");
    }
    let to_x = ((x * 65535.0) - 32768.0).round() as i32;
    let to_y = ((y * 65535.0) - 32768.0).round() as i32;
    Ok((to_x.clamp(-32768, 32767), to_y.clamp(-32768, 32767)))
}

/// Chunk relative mouse or wheel deltas into `[-127, 127]` steps, always emitting both axes.
pub fn chunk_relative(mut dx: i32, mut dy: i32) -> Vec<(i8, i8)> {
    if dx == 0 && dy == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    while dx != 0 || dy != 0 {
        let sx = dx.clamp(-127, 127) as i8;
        let sy = dy.clamp(-127, 127) as i8;
        chunks.push((sx, sy));
        dx -= sx as i32;
        dy -= sy as i32;
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_out_of_range_coordinates() {
        assert!(normalized_to_hid_abs(1.5, 0.5).is_err());
        assert!(normalized_to_hid_abs(-0.01, 0.5).is_err());
        assert!(normalized_to_hid_abs(f64::NAN, 0.5).is_err());
        assert_eq!(normalized_to_hid_abs(0.0, 1.0).unwrap(), (-32768, 32767));
        assert_eq!(normalized_to_hid_abs(0.5, 0.5).unwrap(), (-1, -1));
    }

    #[test]
    fn chunks_relative_deltas_into_i8_range() {
        assert_eq!(
            chunk_relative(300, -150),
            vec![(127, -127), (127, -23), (46, 0)]
        );
        assert!(chunk_relative(0, 0).is_empty());
    }

    #[test]
    fn maps_back_and_forward_buttons() {
        assert_eq!(MouseButton::Back.kvmd_name(), "up");
        assert_eq!(MouseButton::Forward.kvmd_name(), "down");
    }
}
