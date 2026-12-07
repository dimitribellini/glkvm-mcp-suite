//! PP-OCRv4 DB + CTC recognition engine backed by Rockchip RV1126B NPU.

use crate::ctc_decode::CtcDictionary;
use crate::db_post::{extract_boxes_f16_xy, extract_boxes_xy, sort_reading_order, PixelBox};
use crate::rknn_ffi::{RknnModel, RknnOutput, RknnRuntime, RknnTensorAttr, RknnTensorType};
use anyhow::{bail, Result};
use glkvm_core::ocr::OcrBox;
use image::{DynamicImage, GenericImageView, RgbImage};
use std::ffi::c_void;
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

const DEFAULT_DET_W: u32 = 480;
const DEFAULT_DET_H: u32 = 480;
const REC_H: u32 = 48;
const REC_W: u32 = 320;
const MIN_CONFIDENCE: f32 = 0.40;
const WIDE_LINE_ASPECT: f32 = 14.0;
const MAX_TILES_PER_LINE: usize = 5;

#[derive(Debug, Clone, Copy, Default)]
pub struct OcrTiming {
    pub resize_ms: u128,
    pub det_ms: u128,
    pub db_ms: u128,
    pub rec_ms: u128,
    pub total_ms: u128,
}

pub trait OcrBackend: Send + Sync {
    fn recognize(&self, img: &DynamicImage) -> Result<Vec<OcrBox>>;
    fn sdk_version(&self) -> Option<String>;
    fn is_ready(&self) -> bool;
}

/// Fallback backend used when `.rknn` models have not yet been deployed to `/userdata/glkvm-mcp/models/`.
pub struct UnavailableOcrEngine {
    pub reason: String,
    pub sdk_ver: Option<String>,
}

impl OcrBackend for UnavailableOcrEngine {
    fn recognize(&self, _img: &DynamicImage) -> Result<Vec<OcrBox>> {
        bail!("RKNN OCR unavailable: {}", self.reason);
    }

    fn sdk_version(&self) -> Option<String> {
        self.sdk_ver.clone()
    }

    fn is_ready(&self) -> bool {
        false
    }
}

struct LoadedModels {
    det: RknnModel,
    rec: RknnModel,
    det_w: u32,
    det_h: u32,
    det_buf: Vec<u8>,
    rec_buf: Vec<u8>,
}

/// Synchronized PP-OCRv4 NPU detector + recognizer.
pub struct RknnOcrEngine {
    models: Mutex<LoadedModels>,
    dict: CtcDictionary,
    sdk_ver: Option<String>,
}

impl RknnOcrEngine {
    pub fn load(rknn_lib: &Path, models_dir: &Path) -> Result<Self> {
        let det_path = models_dir.join("ppocrv4_det.rknn");
        let rec_path = models_dir.join("ppocrv4_rec.rknn");
        let en_dict_path = models_dir.join("en_dict.txt");
        let ch_dict_path = models_dir.join("ppocr_keys_v1.txt");

        let rt = RknnRuntime::load(rknn_lib)?;
        let det = RknnModel::from_file(rt.clone(), &det_path)?;
        let rec = RknnModel::from_file(rt, &rec_path)?;

        let rec_classes = rec
            .outputs
            .first()
            .map(|a| infer_rec_classes(a.dims_slice()))
            .unwrap_or(0);
        let dict_path = if rec_classes > 0 && rec_classes <= 200 && en_dict_path.exists() {
            en_dict_path
        } else if ch_dict_path.exists() {
            ch_dict_path
        } else {
            en_dict_path
        };
        let dict = CtcDictionary::from_file(&dict_path)?;
        tracing::info!(
            dict = %dict_path.display(),
            dict_tokens = dict.len(),
            rec_classes,
            "loaded PP-OCRv4 CTC dictionary"
        );
        if rec_classes > 0 && dict.len() != rec_classes {
            if (rec_classes <= 200) != (dict.len() <= 200) {
                bail!(
                    "CTC dictionary {} ({} tokens) incompatible with {} ({} classes)",
                    dict_path.display(),
                    dict.len(),
                    rec_path.display(),
                    rec_classes
                );
            }
            tracing::warn!(
                dict = %dict_path.display(),
                dict_tokens = dict.len(),
                rec_classes,
                "CTC dictionary token count differs slightly from recognizer output classes"
            );
        }
        let sdk_ver = det
            .sdk_version()
            .ok()
            .map(|(api, drv)| format!("{api} / {drv}"));
        let (det_h, det_w) = det
            .inputs
            .first()
            .map(|a| infer_det_input_hw(a.dims_slice()))
            .unwrap_or((DEFAULT_DET_H, DEFAULT_DET_W));

        Ok(Self {
            models: Mutex::new(LoadedModels {
                det,
                rec,
                det_w,
                det_h,
                det_buf: vec![0u8; (det_w * det_h * 3) as usize],
                rec_buf: vec![0u8; (REC_H * REC_W * 3) as usize],
            }),
            dict,
            sdk_ver,
        })
    }

    /// Recognize text lines and return per-stage timing breakdown.
    pub fn recognize_with_timing(&self, img: &DynamicImage) -> Result<(Vec<OcrBox>, OcrTiming)> {
        let total_started = Instant::now();
        let (orig_w, orig_h) = (img.width(), img.height());
        if orig_w == 0 || orig_h == 0 {
            return Ok((Vec::new(), OcrTiming::default()));
        }

        let mut guard = self.models.lock().expect("RKNN OCR mutex poisoned");
        let LoadedModels {
            det,
            rec,
            det_w,
            det_h,
            det_buf,
            rec_buf,
        } = &mut *guard;
        let (det_w, det_h) = (*det_w, *det_h);

        // 1. Resize source frame to detector NHWC u8 using fast fixed-point bilinear resampling.
        let t_resize = Instant::now();
        resize_region_rgb_fast_at(
            img, 0, 0, orig_w, orig_h, det_w, det_h, 0, 0, det_w, det_buf,
        );
        let resize_ms = t_resize.elapsed().as_millis();

        // 2. Run PP-OCRv4 text detector and inspect f16/f32 output buffer in-place.
        let t_det = Instant::now();
        let det_input_type = det
            .inputs
            .first()
            .map(|a| a.tensor_type)
            .unwrap_or(RknnTensorType::Uint8 as u32);
        let det_out_type = det
            .outputs
            .first()
            .map(|a| a.tensor_type)
            .unwrap_or(RknnTensorType::Float16 as u32);
        let det_want_float = det_out_type != RknnTensorType::Float16 as u32;

        let mut db_ms = 0u128;
        let boxes: Vec<PixelBox> = if det_input_type == RknnTensorType::Float32 as u32 {
            let mut f32_buf = rgb_u8_to_imagenet_f32(det_buf);
            let buf_ptr = f32_buf.as_mut_ptr() as *mut c_void;
            let byte_len = (f32_buf.len() * std::mem::size_of::<f32>()) as u32;
            det.run_single_nhwc_raw(
                buf_ptr,
                byte_len,
                RknnTensorType::Float32,
                det_want_float,
                |outs, out_attrs| {
                    let t_db = Instant::now();
                    let res = postprocess_det_outputs(
                        outs,
                        out_attrs,
                        det_want_float,
                        det_w,
                        det_h,
                        orig_w,
                        orig_h,
                    );
                    db_ms = t_db.elapsed().as_millis();
                    res
                },
            )?
        } else {
            let buf_ptr = det_buf.as_mut_ptr() as *mut c_void;
            let byte_len = det_buf.len() as u32;
            det.run_single_nhwc_raw(
                buf_ptr,
                byte_len,
                RknnTensorType::Uint8,
                det_want_float,
                |outs, out_attrs| {
                    let t_db = Instant::now();
                    let res = postprocess_det_outputs(
                        outs,
                        out_attrs,
                        det_want_float,
                        det_w,
                        det_h,
                        orig_w,
                        orig_h,
                    );
                    db_ms = t_db.elapsed().as_millis();
                    res
                },
            )?
        };
        let det_ms = t_det.elapsed().as_millis().saturating_sub(db_ms);

        if boxes.is_empty() {
            return Ok((
                Vec::new(),
                OcrTiming {
                    resize_ms,
                    det_ms,
                    db_ms,
                    rec_ms: 0,
                    total_ms: total_started.elapsed().as_millis(),
                },
            ));
        }

        // 3. Recognize each cropped text box (tiling wide lines into overlapping 48x320 chunks).
        let t_rec = Instant::now();
        let rec_input_type = rec
            .inputs
            .first()
            .map(|a| a.tensor_type)
            .unwrap_or(RknnTensorType::Uint8 as u32);
        let rec_out_type = rec
            .outputs
            .first()
            .map(|a| a.tensor_type)
            .unwrap_or(RknnTensorType::Float16 as u32);
        let rec_want_float = rec_out_type != RknnTensorType::Float16 as u32;

        let mut results = Vec::with_capacity(boxes.len());
        let mut f32_rec_scratch = if rec_input_type == RknnTensorType::Float32 as u32 {
            Vec::with_capacity(rec_buf.len())
        } else {
            Vec::new()
        };

        // Split any vertically merged multi-line boxes universally (light/dark UIs & terminals).
        let mut expanded = Vec::with_capacity(boxes.len());
        for pb in boxes {
            expanded.extend(split_merged_box_valleys(img, &pb));
        }
        sort_reading_order(&mut expanded);

        for pb in expanded {
            let bw = pb.x2.saturating_sub(pb.x1);
            let bh = pb.y2.saturating_sub(pb.y1);
            // Skip wide thin horizontal divider rules (e.g. `-----`), while keeping short 6..9px labels.
            if bw < 3 || bh < 6 || (bh < 10 && bw > bh.saturating_mul(8)) {
                continue;
            }
            let pad_x = ((bw as f32) * 0.05).clamp(5.0, 14.0).round() as u32;
            let pad_y = ((bh as f32) * 0.06).clamp(1.0, 3.0).round() as u32;
            let cx1 = pb.x1.saturating_sub(pad_x);
            let cy1 = pb.y1.saturating_sub(pad_y);
            let cx2 = (pb.x2 + pad_x).min(orig_w);
            let cy2 = (pb.y2 + pad_y).min(orig_h);
            let cw = cx2.saturating_sub(cx1);
            let ch = cy2.saturating_sub(cy1);
            if cw < 3 || ch < 3 {
                continue;
            }

            let tiles = compute_horizontal_tiles(cx1, cw, ch);
            const REC_PAD_V: u32 = 4;
            let inner_h = REC_H - REC_PAD_V * 2;

            let mut chunk_texts: Vec<String> = Vec::with_capacity(tiles.len());
            let mut weighted_conf = 0.0f32;
            let mut total_chars = 0usize;

            for (tx, tw) in tiles {
                let ratio = tw as f32 / ch.max(1) as f32;
                let raw_target_w = (inner_h as f32 * ratio).ceil() as u32;
                let pad_l = if raw_target_w + 8 <= REC_W { 4 } else { 0 };
                let max_inner_w = REC_W.saturating_sub(pad_l * 2).max(1);
                let target_w = raw_target_w.clamp(1, max_inner_w);

                resize_region_rgb_fast_at(
                    img, tx, cy1, tw, ch, target_w, inner_h, pad_l, REC_PAD_V, REC_W, rec_buf,
                );
                let bg_rgb =
                    normalize_rec_crop_rect(rec_buf, pad_l, REC_PAD_V, target_w, inner_h, REC_W);
                if ch < 22 {
                    sharpen_rec_rect(rec_buf, pad_l, REC_PAD_V, target_w, inner_h, REC_W);
                }
                fill_rec_margins(rec_buf, pad_l, REC_PAD_V, target_w, inner_h, REC_W, bg_rgb);

                let decoded = if rec_input_type == RknnTensorType::Float32 as u32 {
                    f32_rec_scratch.clear();
                    f32_rec_scratch.extend(rec_buf.iter().map(|&b| b as f32 * (1.0 / 255.0)));
                    let buf_ptr = f32_rec_scratch.as_mut_ptr() as *mut c_void;
                    let byte_len = (f32_rec_scratch.len() * std::mem::size_of::<f32>()) as u32;
                    rec.run_single_nhwc_raw(
                        buf_ptr,
                        byte_len,
                        RknnTensorType::Float32,
                        rec_want_float,
                        |outs, out_attrs| {
                            decode_rec_outputs(&self.dict, outs, out_attrs, rec_want_float)
                        },
                    )?
                } else {
                    let buf_ptr = rec_buf.as_mut_ptr() as *mut c_void;
                    let byte_len = rec_buf.len() as u32;
                    rec.run_single_nhwc_raw(
                        buf_ptr,
                        byte_len,
                        RknnTensorType::Uint8,
                        rec_want_float,
                        |outs, out_attrs| {
                            decode_rec_outputs(&self.dict, outs, out_attrs, rec_want_float)
                        },
                    )?
                };

                if let Some((txt, conf)) = decoded {
                    if !txt.is_empty() {
                        let char_cnt = txt.chars().count().max(1);
                        weighted_conf += conf * char_cnt as f32;
                        total_chars += char_cnt;
                        chunk_texts.push(txt);
                    }
                }
            }

            if total_chars == 0 {
                continue;
            }
            let text = stitch_overlapping_chunks(&chunk_texts);
            let conf = weighted_conf / total_chars as f32;
            if text.is_empty()
                || conf < MIN_CONFIDENCE
                || text
                    .chars()
                    .all(|c| matches!(c, '.' | '-' | '_' | '=' | '~' | ' '))
            {
                continue;
            }

            let nx = pb.x1 as f32 / orig_w as f32;
            let ny = pb.y1 as f32 / orig_h as f32;
            let nw = (pb.x2 - pb.x1) as f32 / orig_w as f32;
            let nh = (pb.y2 - pb.y1) as f32 / orig_h as f32;

            results.push(OcrBox {
                text,
                confidence: conf,
                x: nx,
                y: ny,
                w: nw,
                h: nh,
                cx: nx + nw * 0.5,
                cy: ny + nh * 0.5,
            });
        }

        let rec_ms = t_rec.elapsed().as_millis();
        let total_ms = total_started.elapsed().as_millis();
        Ok((
            results,
            OcrTiming {
                resize_ms,
                det_ms,
                db_ms,
                rec_ms,
                total_ms,
            },
        ))
    }
}

impl OcrBackend for RknnOcrEngine {
    fn sdk_version(&self) -> Option<String> {
        self.sdk_ver.clone()
    }

    fn is_ready(&self) -> bool {
        true
    }

    fn recognize(&self, img: &DynamicImage) -> Result<Vec<OcrBox>> {
        let (boxes, _) = self.recognize_with_timing(img)?;
        Ok(boxes)
    }
}

fn postprocess_det_outputs(
    outs: &[RknnOutput],
    out_attrs: &[RknnTensorAttr],
    want_float: bool,
    det_w: u32,
    det_h: u32,
    orig_w: u32,
    orig_h: u32,
) -> Result<Vec<PixelBox>> {
    let out = outs
        .first()
        .ok_or_else(|| anyhow::anyhow!("det model produced 0 outputs"))?;
    if out.buf.is_null() || out.size == 0 {
        return Ok(Vec::new());
    }
    let det_dims = out_attrs
        .first()
        .map(|a| a.dims_slice().to_vec())
        .unwrap_or_default();
    let (map_h, map_w) = infer_hw(&det_dims, det_h as usize, det_w as usize);

    if want_float {
        let count = out.size as usize / std::mem::size_of::<f32>();
        let prob = unsafe { std::slice::from_raw_parts(out.buf as *const f32, count) };
        Ok(extract_boxes_xy(
            prob, map_w, map_h, orig_w, orig_h, 0.25, 0.45, 1.75, 0.60,
        ))
    } else {
        let count = out.size as usize / std::mem::size_of::<u16>();
        let prob_f16 = unsafe { std::slice::from_raw_parts(out.buf as *const u16, count) };
        Ok(extract_boxes_f16_xy(
            prob_f16, map_w, map_h, orig_w, orig_h, 0.25, 0.45, 1.75, 0.60,
        ))
    }
}

fn decode_rec_outputs(
    dict: &CtcDictionary,
    outs: &[RknnOutput],
    out_attrs: &[RknnTensorAttr],
    want_float: bool,
) -> Result<Option<(String, f32)>> {
    let Some(out) = outs.first() else {
        return Ok(None);
    };
    if out.buf.is_null() || out.size == 0 {
        return Ok(None);
    }
    let rec_dims = out_attrs
        .first()
        .map(|a| a.dims_slice().to_vec())
        .unwrap_or_default();

    if want_float {
        let count = out.size as usize / std::mem::size_of::<f32>();
        let logits = unsafe { std::slice::from_raw_parts(out.buf as *const f32, count) };
        let (timesteps, num_classes) = infer_ctc_dims(&rec_dims, logits.len(), dict.len());
        Ok(Some(dict.decode(logits, timesteps, num_classes)))
    } else {
        let count = out.size as usize / std::mem::size_of::<u16>();
        let logits_f16 = unsafe { std::slice::from_raw_parts(out.buf as *const u16, count) };
        let (timesteps, num_classes) = infer_ctc_dims(&rec_dims, logits_f16.len(), dict.len());
        Ok(Some(dict.decode_f16(logits_f16, timesteps, num_classes)))
    }
}

/// Fixed-point bilinear RGB region sampler avoiding heap allocations and floating-point math.
#[allow(clippy::too_many_arguments)]
pub fn resize_region_rgb_fast(
    img: &DynamicImage,
    sx: u32,
    sy: u32,
    sw: u32,
    sh: u32,
    dst_w: u32,
    dst_h: u32,
    dst_stride_px: u32,
    dst: &mut [u8],
) {
    resize_region_rgb_fast_at(img, sx, sy, sw, sh, dst_w, dst_h, 0, 0, dst_stride_px, dst);
}

#[allow(clippy::too_many_arguments)]
fn resize_region_rgb_fast_at(
    img: &DynamicImage,
    sx: u32,
    sy: u32,
    sw: u32,
    sh: u32,
    dst_w: u32,
    dst_h: u32,
    dst_x_off: u32,
    dst_y_off: u32,
    dst_stride_px: u32,
    dst: &mut [u8],
) {
    match img {
        DynamicImage::ImageRgb8(rgb) => resample_raw(
            rgb.as_raw(),
            img.width(),
            3,
            sx,
            sy,
            sw,
            sh,
            dst_w,
            dst_h,
            dst_x_off,
            dst_y_off,
            dst_stride_px,
            dst,
        ),
        DynamicImage::ImageRgba8(rgba) => resample_raw(
            rgba.as_raw(),
            img.width(),
            4,
            sx,
            sy,
            sw,
            sh,
            dst_w,
            dst_h,
            dst_x_off,
            dst_y_off,
            dst_stride_px,
            dst,
        ),
        DynamicImage::ImageLuma8(gray) => resample_raw(
            gray.as_raw(),
            img.width(),
            1,
            sx,
            sy,
            sw,
            sh,
            dst_w,
            dst_h,
            dst_x_off,
            dst_y_off,
            dst_stride_px,
            dst,
        ),
        other => {
            let owned: RgbImage = other.crop_imm(sx, sy, sw, sh).to_rgb8();
            resample_raw(
                owned.as_raw(),
                sw,
                3,
                0,
                0,
                sw,
                sh,
                dst_w,
                dst_h,
                dst_x_off,
                dst_y_off,
                dst_stride_px,
                dst,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resample_raw(
    src: &[u8],
    src_img_w: u32,
    channels: usize,
    sx: u32,
    sy: u32,
    sw: u32,
    sh: u32,
    dst_w: u32,
    dst_h: u32,
    dst_x_off: u32,
    dst_y_off: u32,
    dst_stride_px: u32,
    dst: &mut [u8],
) {
    if sw == 0 || sh == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }

    let mut x_lut = Vec::with_capacity(dst_w as usize);
    let sw_m1 = sw.saturating_sub(1) as u64;
    let dw_m1 = dst_w.saturating_sub(1).max(1) as u64;
    for dx in 0..dst_w {
        let fx_fp = if dst_w > 1 && sw > 1 {
            ((dx as u64 * sw_m1) << 8) / dw_m1
        } else {
            0
        };
        let x0 = (fx_fp >> 8) as u32;
        let x1 = (x0 + 1).min(sw - 1);
        let wx = (fx_fp & 0xFF) as u32;
        let off0 = (sx + x0) as usize * channels;
        let off1 = (sx + x1) as usize * channels;
        x_lut.push((off0, off1, wx, 256 - wx));
    }

    let src_row_bytes = src_img_w as usize * channels;
    let dst_row_bytes = dst_stride_px as usize * 3;
    let dst_x_bytes = dst_x_off as usize * 3;
    let sh_m1 = sh.saturating_sub(1) as u64;
    let dh_m1 = dst_h.saturating_sub(1).max(1) as u64;

    for dy in 0..dst_h {
        let fy_fp = if dst_h > 1 && sh > 1 {
            ((dy as u64 * sh_m1) << 8) / dh_m1
        } else {
            0
        };
        let y0 = sy + (fy_fp >> 8) as u32;
        let y1 = sy + (((fy_fp >> 8) as u32) + 1).min(sh - 1);
        let wy = (fy_fp & 0xFF) as u32;
        let inv_wy = 256 - wy;

        let row0 = &src[y0 as usize * src_row_bytes..][..src_row_bytes];
        let row1 = &src[y1 as usize * src_row_bytes..][..src_row_bytes];
        let dst_row = &mut dst[(dst_y_off + dy) as usize * dst_row_bytes + dst_x_bytes..]
            [..(dst_w as usize * 3)];

        match channels {
            3 | 4 => {
                for (dx_idx, &(off0, off1, wx, inv_wx)) in x_lut.iter().enumerate() {
                    let w00 = inv_wx * inv_wy;
                    let w10 = wx * inv_wy;
                    let w01 = inv_wx * wy;
                    let w11 = wx * wy;
                    let out_idx = dx_idx * 3;
                    for c in 0..3 {
                        let p00 = row0[off0 + c] as u32;
                        let p10 = row0[off1 + c] as u32;
                        let p01 = row1[off0 + c] as u32;
                        let p11 = row1[off1 + c] as u32;
                        dst_row[out_idx + c] =
                            ((p00 * w00 + p10 * w10 + p01 * w01 + p11 * w11 + 32768) >> 16) as u8;
                    }
                }
            }
            1 => {
                for (dx_idx, &(off0, off1, wx, inv_wx)) in x_lut.iter().enumerate() {
                    let w00 = inv_wx * inv_wy;
                    let w10 = wx * inv_wy;
                    let w01 = inv_wx * wy;
                    let w11 = wx * wy;
                    let v = ((row0[off0] as u32 * w00
                        + row0[off1] as u32 * w10
                        + row1[off0] as u32 * w01
                        + row1[off1] as u32 * w11
                        + 32768)
                        >> 16) as u8;
                    let out_idx = dx_idx * 3;
                    dst_row[out_idx] = v;
                    dst_row[out_idx + 1] = v;
                    dst_row[out_idx + 2] = v;
                }
            }
            _ => {}
        }
    }
}

fn rgb_u8_to_imagenet_f32(raw: &[u8]) -> Vec<f32> {
    const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
    const STD: [f32; 3] = [0.229, 0.224, 0.225];
    let mut out = Vec::with_capacity(raw.len());
    for chunk in raw.chunks_exact(3) {
        out.push(((chunk[0] as f32 / 255.0) - MEAN[0]) / STD[0]);
        out.push(((chunk[1] as f32 / 255.0) - MEAN[1]) / STD[1]);
        out.push(((chunk[2] as f32 / 255.0) - MEAN[2]) / STD[2]);
    }
    out
}

fn infer_det_input_hw(dims: &[u32]) -> (u32, u32) {
    match dims {
        [_, h, w, c] if *c == 3 && *h >= 64 && *w >= 64 => (*h, *w),
        [_, c, h, w] if *c == 3 && *h >= 64 && *w >= 64 => (*h, *w),
        _ => (DEFAULT_DET_H, DEFAULT_DET_W),
    }
}

/// Universally split a vertically merged box into separate single-line boxes when an internal
/// uniform background valley (>= 2 px) separates balanced foreground bands (works on light or dark UIs).
pub fn split_merged_box_valleys(img: &DynamicImage, pb: &PixelBox) -> Vec<PixelBox> {
    let bw = pb.x2.saturating_sub(pb.x1);
    let bh = pb.y2.saturating_sub(pb.y1);
    if bh < 18 || bw < 6 || pb.x2 > img.width() || pb.y2 > img.height() {
        return vec![pb.clone()];
    }

    let px_at = |x: u32, y: u32| -> [u8; 3] {
        match img {
            DynamicImage::ImageRgb8(rgb) => {
                let p = rgb.get_pixel(x, y);
                [p[0], p[1], p[2]]
            }
            DynamicImage::ImageRgba8(rgba) => {
                let p = rgba.get_pixel(x, y);
                [p[0], p[1], p[2]]
            }
            DynamicImage::ImageLuma8(gray) => {
                let v = gray.get_pixel(x, y)[0];
                [v, v, v]
            }
            other => {
                let p = other.get_pixel(x, y);
                [p[0], p[1], p[2]]
            }
        }
    };

    let mut bg_sum = [0u64; 3];
    let mut bg_cnt = 0u64;
    for x in pb.x1..pb.x2 {
        let top = px_at(x, pb.y1);
        bg_sum[0] += top[0] as u64;
        bg_sum[1] += top[1] as u64;
        bg_sum[2] += top[2] as u64;
        bg_cnt += 1;
        let bot = px_at(x, pb.y2 - 1);
        bg_sum[0] += bot[0] as u64;
        bg_sum[1] += bot[1] as u64;
        bg_sum[2] += bot[2] as u64;
        bg_cnt += 1;
    }
    for y in (pb.y1 + 1)..(pb.y2 - 1) {
        let left = px_at(pb.x1, y);
        bg_sum[0] += left[0] as u64;
        bg_sum[1] += left[1] as u64;
        bg_sum[2] += left[2] as u64;
        bg_cnt += 1;
        let right = px_at(pb.x2 - 1, y);
        bg_sum[0] += right[0] as u64;
        bg_sum[1] += right[1] as u64;
        bg_sum[2] += right[2] as u64;
        bg_cnt += 1;
    }
    if bg_cnt == 0 {
        return vec![pb.clone()];
    }
    let bg = [
        (bg_sum[0] / bg_cnt) as i32,
        (bg_sum[1] / bg_cnt) as i32,
        (bg_sum[2] / bg_cnt) as i32,
    ];

    let max_diff = |rgb: [u8; 3]| -> i32 {
        (rgb[0] as i32 - bg[0])
            .abs()
            .max((rgb[1] as i32 - bg[1]).abs())
            .max((rgb[2] as i32 - bg[2]).abs())
    };

    let mut max_dist = 0i32;
    for y in pb.y1..pb.y2 {
        for x in pb.x1..pb.x2 {
            let d = max_diff(px_at(x, y));
            if d > max_dist {
                max_dist = d;
            }
        }
    }
    if max_dist < 28 {
        return vec![pb.clone()];
    }

    let delta = (max_dist / 3).clamp(24, 60);
    let min_fg_cols = (bw as usize / 45).max(1);
    let mut active = vec![false; bh as usize];
    for (ry, slot) in active.iter_mut().enumerate() {
        let y = pb.y1 + ry as u32;
        let mut fg = 0usize;
        for x in pb.x1..pb.x2 {
            if max_diff(px_at(x, y)) >= delta {
                fg += 1;
            }
        }
        *slot = fg >= min_fg_cols;
    }

    // Bridge single-pixel internal gaps so multi-part glyphs never split.
    let mut bridged = active.clone();
    for ry in 1..active.len().saturating_sub(1) {
        if !active[ry] && active[ry - 1] && active[ry + 1] {
            bridged[ry] = true;
        }
    }

    let mut bands: Vec<(u32, u32)> = Vec::new();
    let mut ry = 0usize;
    while ry < bridged.len() {
        if !bridged[ry] {
            ry += 1;
            continue;
        }
        let start = ry as u32;
        while ry < bridged.len() && bridged[ry] {
            ry += 1;
        }
        let end = ry as u32;
        bands.push((start, end));
    }

    if bands.len() < 2 {
        return vec![pb.clone()];
    }
    let min_h = bands.iter().map(|&(s, e)| e - s).min().unwrap_or(0);
    let max_h = bands.iter().map(|&(s, e)| e - s).max().unwrap_or(0);
    if min_h < 7 || min_h.saturating_mul(2) < max_h {
        return vec![pb.clone()];
    }

    let mut out = Vec::with_capacity(bands.len());
    for (bs, be) in bands {
        let mut min_col = bw;
        let mut max_col = 0u32;
        for y in (pb.y1 + bs)..(pb.y1 + be) {
            for rx in 0..bw {
                if max_diff(px_at(pb.x1 + rx, y)) >= delta {
                    if rx < min_col {
                        min_col = rx;
                    }
                    if rx >= max_col {
                        max_col = rx + 1;
                    }
                }
            }
        }
        if max_col <= min_col {
            continue;
        }
        let bx1 = pb.x1 + min_col.saturating_sub(2);
        let bx2 = (pb.x1 + max_col + 2).min(pb.x2);
        let by1 = pb.y1 + bs;
        let by2 = pb.y1 + be;
        if bx2 > bx1 + 2 && by2 > by1 + 2 {
            out.push(PixelBox {
                x1: bx1,
                y1: by1,
                x2: bx2,
                y2: by2,
                score: pb.score,
            });
        }
    }

    if out.len() >= 2 {
        out
    } else {
        vec![pb.clone()]
    }
}

/// Stretch contrast and invert dark-background text crops (e.g. TTY/terminals with dim text on
/// black) so PP-OCRv4 sees crisp dark-on-light glyphs, returning the RGB fill color to use for
/// padding margins around the crop.
pub fn normalize_rec_crop(rec_buf: &mut [u8], target_w: u32, rec_h: u32, rec_w: u32) -> [u8; 3] {
    normalize_rec_crop_rect(rec_buf, 0, 0, target_w, rec_h, rec_w)
}

fn normalize_rec_crop_rect(
    rec_buf: &mut [u8],
    x_off: u32,
    y_off: u32,
    rect_w: u32,
    rect_h: u32,
    stride_w: u32,
) -> [u8; 3] {
    if rect_w == 0 || rect_h == 0 || x_off + rect_w > stride_w {
        return [255, 255, 255];
    }
    let row_stride = (stride_w * 3) as usize;
    let x_bytes = (x_off * 3) as usize;
    let valid_bytes = (rect_w * 3) as usize;
    if rec_buf.len() < ((y_off + rect_h) as usize - 1) * row_stride + x_bytes + valid_bytes {
        return [255, 255, 255];
    }

    let mut border_sum = [0u64; 3];
    let mut border_luma_sum = 0u64;
    let mut border_cnt = 0u64;

    let mut sample_px = |x: u32, y: u32| {
        let idx = (y_off + y) as usize * row_stride + (x_off + x) as usize * 3;
        let r = rec_buf[idx] as u64;
        let g = rec_buf[idx + 1] as u64;
        let b = rec_buf[idx + 2] as u64;
        border_sum[0] += r;
        border_sum[1] += g;
        border_sum[2] += b;
        border_luma_sum += (77 * r + 150 * g + 29 * b) >> 8;
        border_cnt += 1;
    };

    for x in 0..rect_w {
        sample_px(x, 0);
        if rect_h > 1 {
            sample_px(x, rect_h - 1);
        }
    }
    for y in 1..rect_h.saturating_sub(1) {
        sample_px(0, y);
        if rect_w > 1 {
            sample_px(rect_w - 1, y);
        }
    }

    let bg_rgb = if border_cnt > 0 {
        [
            (border_sum[0] / border_cnt) as u8,
            (border_sum[1] / border_cnt) as u8,
            (border_sum[2] / border_cnt) as u8,
        ]
    } else {
        [255, 255, 255]
    };
    let bg_luma = if border_cnt > 0 {
        (border_luma_sum / border_cnt) as u32
    } else {
        255
    };

    if bg_luma >= 95 {
        return bg_rgb;
    }

    let mut hist = [0u32; 256];
    for ry in 0..rect_h as usize {
        let start = (y_off as usize + ry) * row_stride + x_bytes;
        let row = &rec_buf[start..start + valid_bytes];
        for px in row.chunks_exact(3) {
            let luma = ((77 * px[0] as u32 + 150 * px[1] as u32 + 29 * px[2] as u32) >> 8) as usize;
            hist[luma.min(255)] += 1;
        }
    }

    let total_px = rect_w * rect_h;
    let p2_target = (total_px / 50).max(1);
    let p99_target = ((total_px * 99) / 100).max(p2_target + 1);

    let mut cum = 0u32;
    let mut p2 = 0u8;
    let mut p99 = 255u8;
    let mut found_p2 = false;
    for (val, &cnt) in hist.iter().enumerate() {
        cum += cnt;
        if !found_p2 && cum >= p2_target {
            p2 = val as u8;
            found_p2 = true;
        }
        if cum >= p99_target {
            p99 = val as u8;
            break;
        }
    }

    let span = p99.saturating_sub(p2);
    if span < 24 {
        return bg_rgb;
    }

    let span_u32 = span as u32;
    for ry in 0..rect_h as usize {
        let start = (y_off as usize + ry) * row_stride + x_bytes;
        let row = &mut rec_buf[start..start + valid_bytes];
        for px in row.chunks_exact_mut(3) {
            for c in px.iter_mut() {
                let stretched =
                    ((((*c).saturating_sub(p2)) as u32 * 255) / span_u32).min(255) as u8;
                *c = 255u8.saturating_sub(stretched);
            }
        }
    }

    [255, 255, 255]
}

fn sharpen_rec_rect(
    rec_buf: &mut [u8],
    x_off: u32,
    y_off: u32,
    rect_w: u32,
    rect_h: u32,
    stride_w: u32,
) {
    if rect_w < 3 || rect_h < 3 {
        return;
    }
    let row_stride = (stride_w * 3) as usize;
    let snap = rec_buf.to_vec();
    for ry in 1..(rect_h as usize - 1) {
        let y = y_off as usize + ry;
        for rx in 1..(rect_w as usize - 1) {
            let x = x_off as usize + rx;
            let base = y * row_stride + x * 3;
            for c in 0..3 {
                let center = snap[base + c] as i32;
                let n = snap[(y - 1) * row_stride + x * 3 + c] as i32;
                let s = snap[(y + 1) * row_stride + x * 3 + c] as i32;
                let w = snap[y * row_stride + (x - 1) * 3 + c] as i32;
                let e = snap[y * row_stride + (x + 1) * 3 + c] as i32;
                let avg = (n + s + w + e) / 4;
                // Gentle 3x3 unsharp boost (strength ~0.35) for upscaled small glyphs.
                let out = center + ((center - avg) * 90) / 256;
                rec_buf[base + c] = out.clamp(0, 255) as u8;
            }
        }
    }
}

fn fill_rec_margins(
    rec_buf: &mut [u8],
    x_off: u32,
    y_off: u32,
    rect_w: u32,
    rect_h: u32,
    stride_w: u32,
    bg_rgb: [u8; 3],
) {
    let row_stride = (stride_w * 3) as usize;
    let total_h = rec_buf.len() / row_stride;
    let x_start = x_off as usize;
    let x_end = (x_off + rect_w).min(stride_w) as usize;
    let y_start = y_off as usize;
    let y_end = (y_off + rect_h).min(total_h as u32) as usize;

    for y in 0..total_h {
        let row = &mut rec_buf[y * row_stride..(y + 1) * row_stride];
        if y < y_start || y >= y_end {
            for px in row.chunks_exact_mut(3) {
                px[0] = bg_rgb[0];
                px[1] = bg_rgb[1];
                px[2] = bg_rgb[2];
            }
        } else {
            for px in row[..x_start * 3].chunks_exact_mut(3) {
                px[0] = bg_rgb[0];
                px[1] = bg_rgb[1];
                px[2] = bg_rgb[2];
            }
            for px in row[x_end * 3..].chunks_exact_mut(3) {
                px[0] = bg_rgb[0];
                px[1] = bg_rgb[1];
                px[2] = bg_rgb[2];
            }
        }
    }
}

fn infer_rec_classes(dims: &[u32]) -> usize {
    match dims {
        [_, t, c] if *t > 0 && *c > 0 => *c as usize,
        [t, c] if *t > 0 && *c > 0 => *c as usize,
        _ => 0,
    }
}

/// Split wide text lines (aspect > `WIDE_LINE_ASPECT`) into overlapping horizontal recognition
/// windows so long terminal/UI lines are not crushed into `48x320`.
pub fn compute_horizontal_tiles(x1: u32, cw: u32, ch: u32) -> Vec<(u32, u32)> {
    let aspect = cw as f32 / ch.max(1) as f32;
    if aspect <= WIDE_LINE_ASPECT {
        return vec![(x1, cw)];
    }
    let ideal_chunk = ((ch as f32 * 12.0).round() as u32).max(ch).min(cw);
    let ideal_overlap = ((ch as f32 * 2.0).round() as u32).min(ideal_chunk / 2);
    let ideal_step = ideal_chunk.saturating_sub(ideal_overlap).max(1);
    let n_tiles = ((cw.saturating_sub(ideal_overlap)).div_ceil(ideal_step) as usize)
        .clamp(2, MAX_TILES_PER_LINE);
    let chunk_w = ideal_chunk
        .max(cw.div_ceil(n_tiles as u32).saturating_add(ideal_overlap))
        .min(cw);
    let span = cw.saturating_sub(chunk_w);
    (0..n_tiles)
        .map(|i| {
            let offset = (span as u64 * i as u64 / (n_tiles - 1) as u64) as u32;
            (x1 + offset, chunk_w)
        })
        .collect()
}

/// Merge adjacent horizontal recognition chunks by trimming boundary overlap, tolerating up to
/// one clipped glyph at either tile edge when an exact overlap >= 2 is not present.
pub fn stitch_overlapping_chunks(chunks: &[String]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        let cur = chunk.trim();
        if cur.is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str(cur);
            continue;
        }
        let out_chars: Vec<char> = out.chars().collect();
        let cur_chars: Vec<char> = cur.chars().collect();

        if let Some((keep_out, skip_cur)) = find_chunk_overlap(&out_chars, &cur_chars) {
            out = out_chars[..keep_out].iter().collect();
            for &c in &cur_chars[skip_cur..] {
                out.push(c);
            }
        } else {
            out.push_str(cur);
        }
    }
    out
}

fn find_chunk_overlap(out_chars: &[char], cur_chars: &[char]) -> Option<(usize, usize)> {
    let max_exact = out_chars.len().min(cur_chars.len()).min(14);
    for ov in (2..=max_exact).rev() {
        if out_chars[out_chars.len() - ov..] == cur_chars[..ov] {
            return Some((out_chars.len(), ov));
        }
    }
    for (trim_out, trim_cur) in [(1usize, 0usize), (0, 1), (1, 1)] {
        if out_chars.len() <= trim_out + 2 || cur_chars.len() <= trim_cur + 2 {
            continue;
        }
        let out_end = out_chars.len() - trim_out;
        let cur_avail = cur_chars.len() - trim_cur;
        let max_tol = out_end.min(cur_avail).min(12);
        for ov in (3..=max_tol).rev() {
            if out_chars[out_end - ov..out_end] == cur_chars[trim_cur..trim_cur + ov] {
                return Some((out_end, trim_cur + ov));
            }
        }
    }
    None
}

fn infer_hw(dims: &[u32], default_h: usize, default_w: usize) -> (usize, usize) {
    // Handle [1, 1, H, W] (NCHW) or [1, H, W, 1] (NHWC)
    match dims {
        [_, c, h, w] if *c == 1 && *h > 1 && *w > 1 => (*h as usize, *w as usize),
        [_, h, w, c] if *c == 1 && *h > 1 && *w > 1 => (*h as usize, *w as usize),
        [_, h, w] if *h > 1 && *w > 1 => (*h as usize, *w as usize),
        _ => (default_h, default_w),
    }
}

fn infer_ctc_dims(dims: &[u32], total_elems: usize, dict_len: usize) -> (usize, usize) {
    match dims {
        [_, t, c] if *t > 0 && *c > 0 => (*t as usize, *c as usize),
        [t, c] if *t > 0 && *c > 0 => (*t as usize, *c as usize),
        _ if dict_len > 0 && total_elems.is_multiple_of(dict_len) => {
            (total_elems / dict_len, dict_len)
        }
        _ => (40, total_elems / 40),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizontal_tiling_and_stitching_preserve_long_lines() {
        assert_eq!(compute_horizontal_tiles(10, 80, 20), vec![(10, 80)]);

        let tiles = compute_horizontal_tiles(10, 602, 20);
        assert_eq!(tiles.len(), 3);
        assert_eq!(tiles.first().unwrap().0, 10);
        let last = tiles.last().unwrap();
        assert_eq!(last.0 + last.1, 612);

        let stitched = stitch_overlapping_chunks(&[
            "quadrata@pve-dxb:~$ sudo".to_string(),
            "sudo: command not found".to_string(),
        ]);
        assert_eq!(stitched, "quadrata@pve-dxb:~$ sudo: command not found");

        let tol_stitched = stitch_overlapping_chunks(&[
            "Welcome to the Proxmox Virtual Enviror".to_string(),
            "vironment. Please".to_string(),
        ]);
        assert_eq!(
            tol_stitched,
            "Welcome to the Proxmox Virtual Environment. Please"
        );

        let trim_cur = stitch_overlapping_chunks(&[
            "configure this server".to_string(),
            "sserver - connect".to_string(),
        ]);
        assert_eq!(trim_cur, "configure this server - connect");
    }

    #[test]
    fn normalize_rec_crop_inverts_dark_terminal_and_preserves_light_ui() {
        let mut dark = vec![0u8; (REC_H * REC_W * 3) as usize];
        let target_w = 120u32;
        // Fill dim gray-on-black foreground glyphs across inner rows.
        for y in 12..34 {
            for x in 10..40 {
                let idx = (y * REC_W + x) as usize * 3;
                dark[idx] = 140;
                dark[idx + 1] = 140;
                dark[idx + 2] = 140;
            }
        }
        let fill = normalize_rec_crop(&mut dark, target_w, REC_H, REC_W);
        assert_eq!(fill, [255, 255, 255]);
        // Black background should invert to white (255), dim gray foreground to near black (0).
        assert_eq!(dark[0], 255);
        let fg_idx = (20 * REC_W + 20) as usize * 3;
        assert!(
            dark[fg_idx] <= 5,
            "expected crisp dark text, got {}",
            dark[fg_idx]
        );

        let mut light = vec![245u8; (REC_H * REC_W * 3) as usize];
        for y in 12..34 {
            for x in 10..40 {
                let idx = (y * REC_W + x) as usize * 3;
                light[idx] = 20;
                light[idx + 1] = 20;
                light[idx + 2] = 20;
            }
        }
        let light_fill = normalize_rec_crop(&mut light, target_w, REC_H, REC_W);
        assert!(light_fill[0] >= 240);
        assert_eq!(light[fg_idx], 20);
    }

    #[test]
    fn valley_splitter_handles_light_and_dark_stacked_lines_without_splitting_single_lines() {
        // 1. Dark terminal box containing two stacked lines of different widths (`Name` / `vibecode`).
        let mut dark = RgbImage::from_pixel(160, 48, image::Rgb([12, 14, 16]));
        for y in 6..15 {
            for x in 10..48 {
                dark.put_pixel(x, y, image::Rgb([190, 195, 200]));
            }
        }
        for y in 20..30 {
            for x in 10..95 {
                dark.put_pixel(x, y, image::Rgb([190, 195, 200]));
            }
        }
        let dark_dyn = DynamicImage::ImageRgb8(dark);
        let merged_dark = PixelBox {
            x1: 6,
            y1: 2,
            x2: 102,
            y2: 34,
            score: 0.88,
        };
        let split_dark = split_merged_box_valleys(&dark_dyn, &merged_dark);
        assert_eq!(split_dark.len(), 2);
        assert!(split_dark[0].x2 < split_dark[1].x2);
        assert!(split_dark[0].y2 <= split_dark[1].y1);

        // 2. Light Windows/macOS dialog box containing two stacked dark-text rows.
        let mut light = RgbImage::from_pixel(160, 48, image::Rgb([244, 246, 248]));
        for y in 5..14 {
            for x in 12..100 {
                light.put_pixel(x, y, image::Rgb([25, 30, 38]));
            }
        }
        for y in 19..28 {
            for x in 12..80 {
                light.put_pixel(x, y, image::Rgb([25, 30, 38]));
            }
        }
        let light_dyn = DynamicImage::ImageRgb8(light);
        let split_light = split_merged_box_valleys(&light_dyn, &merged_dark);
        assert_eq!(split_light.len(), 2);

        // 3. Tall single-line heading (no internal horizontal gap) stays a single box.
        let mut heading = RgbImage::from_pixel(160, 48, image::Rgb([245, 245, 245]));
        for y in 6..28 {
            for x in 10..110 {
                heading.put_pixel(x, y, image::Rgb([20, 20, 20]));
            }
        }
        let heading_dyn = DynamicImage::ImageRgb8(heading);
        let single = split_merged_box_valleys(&heading_dyn, &merged_dark);
        assert_eq!(single.len(), 1);
    }
}
