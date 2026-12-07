use anyhow::{bail, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::DynamicImage;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::io::Cursor;

/// Normalized `[0.0, 1.0]` crop region.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NormRegion {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl NormRegion {
    pub fn validate(self) -> Result<()> {
        for v in [self.x, self.y, self.w, self.h] {
            if !v.is_finite() {
                bail!("region fields must be finite");
            }
        }
        if !(0.0..=1.0).contains(&self.x)
            || !(0.0..=1.0).contains(&self.y)
            || self.w <= 0.0
            || self.h <= 0.0
            || self.x + self.w > 1.0 + 1e-6
            || self.y + self.h > 1.0 + 1e-6
        {
            bail!(
                "invalid normalized region x={}, y={}, w={}, h={}",
                self.x,
                self.y,
                self.w,
                self.h
            );
        }
        Ok(())
    }
}

/// Processed screenshot ready for MCP response or frame-hash caching.
#[derive(Debug, Clone)]
pub struct ProcessedImage {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub dhash: u64,
    pub frame_hash: String,
}

/// Compute 64-bit difference hash (dHash) from an encoded JPEG frame.
pub fn dhash_jpeg(jpeg: &[u8]) -> Result<u64> {
    let img = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .context("decode JPEG for dHash")?;
    Ok(dhash_image(&img))
}

/// Compute 64-bit dHash from an already decoded image (9x8 luma horizontal gradients).
pub fn dhash_image(img: &DynamicImage) -> u64 {
    let small = img.resize_exact(9, 8, FilterType::Triangle).to_luma8();
    let mut hash = 0u64;
    for y in 0..8 {
        for x in 0..8 {
            let left = small.get_pixel(x, y)[0];
            let right = small.get_pixel(x + 1, y)[0];
            if left > right {
                hash |= 1u64 << (y * 8 + x);
            }
        }
    }
    hash
}

pub fn dhash_hex(hash: u64) -> String {
    format!("{hash:016x}")
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Optionally crop, downscale to `max_width`, re-encode JPEG at `quality`, and compute dHash.
pub fn process_screenshot(
    jpeg: &[u8],
    region: Option<NormRegion>,
    max_width: u32,
    quality: u8,
) -> Result<ProcessedImage> {
    if let Some(r) = region {
        r.validate()?;
    }
    let mut img = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .context("decode JPEG screenshot")?;

    let full_dhash = dhash_image(&img);

    if let Some(r) = region {
        let iw = img.width() as f64;
        let ih = img.height() as f64;
        let cx = ((r.x * iw).floor() as u32).min(img.width().saturating_sub(1));
        let cy = ((r.y * ih).floor() as u32).min(img.height().saturating_sub(1));
        let cw = ((r.w * iw).round() as u32)
            .max(1)
            .min(img.width().saturating_sub(cx));
        let ch = ((r.h * ih).round() as u32)
            .max(1)
            .min(img.height().saturating_sub(cy));
        img = img.crop_imm(cx, cy, cw, ch);
    }

    let max_width = max_width.clamp(64, 3840);
    if img.width() > max_width {
        let new_h = ((img.height() as u64 * max_width as u64) / img.width() as u64).max(1) as u32;
        img = img.resize_exact(max_width, new_h, FilterType::Triangle);
    }

    let quality = quality.clamp(10, 95);
    let rgb = img.to_rgb8();
    let (width, height) = (rgb.width(), rgb.height());
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(Cursor::new(&mut out), quality);
    encoder
        .encode(rgb.as_raw(), width, height, image::ExtendedColorType::Rgb8)
        .context("encode resized JPEG")?;

    Ok(ProcessedImage {
        jpeg: out,
        width,
        height,
        dhash: full_dhash,
        frame_hash: dhash_hex(full_dhash),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn synthetic_jpeg(w: u32, h: u32, shift: u8) -> Vec<u8> {
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let v = ((x + y) as u8).wrapping_add(shift);
                img.put_pixel(x, y, Rgb([v, v / 2, 255 - v]));
            }
        }
        let mut buf = Vec::new();
        JpegEncoder::new_with_quality(Cursor::new(&mut buf), 80)
            .encode(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        buf
    }

    #[test]
    fn dhash_is_stable_and_process_resizes() {
        let jpg = synthetic_jpeg(1920, 1080, 0);
        let h1 = dhash_jpeg(&jpg).unwrap();
        let h2 = dhash_jpeg(&jpg).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(hamming_distance(h1, h2), 0);

        let proc = process_screenshot(
            &jpg,
            Some(NormRegion {
                x: 0.1,
                y: 0.1,
                w: 0.5,
                h: 0.5,
            }),
            400,
            65,
        )
        .unwrap();
        assert_eq!(proc.width, 400);
        assert_eq!(proc.frame_hash, dhash_hex(h1));
        assert!(!proc.jpeg.is_empty());
    }
}
