//! Pure-Rust PP-OCRv4 CTC greedy decoder using `ppocr_keys_v1.txt`.

use crate::rknn_ffi::{f16_ordered_key, f16_to_f32};
use anyhow::{Context, Result};
use std::path::Path;

/// Character dictionary mapping CTC class indices to strings (`0` = CTC blank).
#[derive(Debug, Clone)]
pub struct CtcDictionary {
    tokens: Vec<String>,
}

impl CtcDictionary {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read PP-OCR dictionary {}", path.display()))?;
        Ok(Self::parse(&text))
    }

    pub fn parse(content: &str) -> Self {
        let mut tokens = Vec::with_capacity(6626);
        // Index 0 is reserved for CTC blank.
        tokens.push(String::new());
        for line in content.lines() {
            let trimmed = line.trim_end_matches('\r');
            tokens.push(trimmed.to_string());
        }
        // PaddleOCR `use_space_char=True` appends a space token at the end.
        tokens.push(" ".to_string());
        Self { tokens }
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.len() <= 2
    }

    /// Decode a `[timesteps x num_classes]` logits/probabilities tensor into `(text, mean_confidence)`.
    pub fn decode(&self, data: &[f32], timesteps: usize, num_classes: usize) -> (String, f32) {
        if timesteps == 0 || num_classes == 0 || data.len() < timesteps * num_classes {
            return (String::new(), 0.0);
        }

        let mut text = String::new();
        let mut conf_sum = 0.0f32;
        let mut conf_count = 0usize;
        let mut prev_idx: Option<usize> = None;

        for t in 0..timesteps {
            let row = &data[t * num_classes..(t + 1) * num_classes];
            let (best_idx, best_val) = row
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .map(|(i, &v)| (i, v))
                .unwrap_or((0, 0.0));

            if best_idx != 0 && prev_idx != Some(best_idx) {
                if let Some(tok) = self.tokens.get(best_idx) {
                    text.push_str(tok);
                    let prob = row_probability(row, best_val);
                    conf_sum += prob;
                    conf_count += 1;
                }
            }
            prev_idx = Some(best_idx);
        }

        let mean_conf = if conf_count > 0 {
            conf_sum / conf_count as f32
        } else {
            0.0
        };
        (text.trim().to_string(), mean_conf)
    }

    /// Decode a `[timesteps x num_classes]` IEEE-754 `f16` (`u16`) tensor without bulk `f32` conversion.
    pub fn decode_f16(&self, data: &[u16], timesteps: usize, num_classes: usize) -> (String, f32) {
        if timesteps == 0 || num_classes == 0 || data.len() < timesteps * num_classes {
            return (String::new(), 0.0);
        }

        let mut text = String::new();
        let mut conf_sum = 0.0f32;
        let mut conf_count = 0usize;
        let mut prev_idx: Option<usize> = None;

        for t in 0..timesteps {
            let row = &data[t * num_classes..(t + 1) * num_classes];
            let mut best_idx = 0usize;
            let mut best_u16 = row[0];
            let mut best_key = if (best_u16 & 0x7FFF) <= 0x7C00 {
                f16_ordered_key(best_u16)
            } else {
                0
            };

            for (i, &bits) in row.iter().enumerate().skip(1) {
                if (bits & 0x7FFF) > 0x7C00 {
                    continue;
                }
                let k = f16_ordered_key(bits);
                if k > best_key {
                    best_key = k;
                    best_u16 = bits;
                    best_idx = i;
                }
            }

            if best_idx != 0 && prev_idx != Some(best_idx) {
                if let Some(tok) = self.tokens.get(best_idx) {
                    text.push_str(tok);
                    let best_f32 = f16_to_f32(best_u16);
                    let prob = if (0.0..=1.0).contains(&best_f32) {
                        best_f32
                    } else {
                        let denom: f32 = row
                            .iter()
                            .map(|&bits| (f16_to_f32(bits) - best_f32).exp())
                            .sum();
                        if denom > 0.0 {
                            1.0 / denom
                        } else {
                            0.0
                        }
                    };
                    conf_sum += prob;
                    conf_count += 1;
                }
            }
            prev_idx = Some(best_idx);
        }

        let mean_conf = if conf_count > 0 {
            conf_sum / conf_count as f32
        } else {
            0.0
        };
        (text.trim().to_string(), mean_conf)
    }
}

fn row_probability(row: &[f32], max_val: f32) -> f32 {
    // If model output is already softmax probabilities in [0, 1] summing ~1, use max_val directly.
    if (0.0..=1.0).contains(&max_val) {
        let sum: f32 = row.iter().copied().sum();
        if (0.9..=1.1).contains(&sum) && row.iter().all(|&v| v >= -0.01) {
            return max_val;
        }
    }
    // Otherwise apply numerically stable softmax at `max_val`.
    let denom: f32 = row.iter().map(|&v| (v - max_val).exp()).sum();
    if denom > 0.0 {
        1.0 / denom
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctc_decodes_blanks_repeats_and_space() {
        let dict = CtcDictionary::parse("a\nb\nc");
        // tokens: 0="", 1="a", 2="b", 3="c", 4=" "
        assert_eq!(dict.len(), 5);
        let timesteps = 6;
        let classes = 5;
        let mut probs = vec![0.01f32; timesteps * classes];
        // Sequence: a, a (collapsed), blank, b, space, c -> "ab c"
        let seq = [1usize, 1, 0, 2, 4, 3];
        for (t, &c) in seq.iter().enumerate() {
            probs[t * classes + c] = 0.96;
        }
        let (txt, conf) = dict.decode(&probs, timesteps, classes);
        assert_eq!(txt, "ab c");
        assert!(conf > 0.9);

        let f16_01 = 0x211Eu16; // ~0.01
        let f16_96 = 0x3BAEu16; // ~0.96
        let mut probs_f16 = vec![f16_01; timesteps * classes];
        for (t, &c) in seq.iter().enumerate() {
            probs_f16[t * classes + c] = f16_96;
        }
        let (txt16, conf16) = dict.decode_f16(&probs_f16, timesteps, classes);
        assert_eq!(txt16, "ab c");
        assert!(conf16 > 0.9);
    }
}
