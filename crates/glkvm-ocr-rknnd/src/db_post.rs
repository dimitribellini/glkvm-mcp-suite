//! Pure-Rust PP-OCRv4 DB (Differentiable Binarization) probability map post-processor.

use crate::rknn_ffi::{f16_ordered_key, f16_to_f32};
use std::collections::VecDeque;

/// Detected text box in original image pixel coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct PixelBox {
    pub x1: u32,
    pub y1: u32,
    pub x2: u32,
    pub y2: u32,
    pub score: f32,
}

/// Extract axis-aligned text line boxes from a DB probability map `[map_h x map_w]`.
#[allow(clippy::too_many_arguments)]
pub fn extract_boxes(
    prob: &[f32],
    map_w: usize,
    map_h: usize,
    img_w: u32,
    img_h: u32,
    thresh: f32,
    box_thresh: f32,
    unclip_ratio: f32,
) -> Vec<PixelBox> {
    extract_boxes_xy(
        prob,
        map_w,
        map_h,
        img_w,
        img_h,
        thresh,
        box_thresh,
        unclip_ratio,
        unclip_ratio,
    )
}

/// Extract axis-aligned text line boxes with separate horizontal/vertical unclip ratios.
#[allow(clippy::too_many_arguments)]
pub fn extract_boxes_xy(
    prob: &[f32],
    map_w: usize,
    map_h: usize,
    img_w: u32,
    img_h: u32,
    thresh: f32,
    box_thresh: f32,
    unclip_x: f32,
    unclip_y: f32,
) -> Vec<PixelBox> {
    extract_boxes_inner(
        map_w,
        map_h,
        prob.len(),
        img_w,
        img_h,
        box_thresh,
        unclip_x,
        unclip_y,
        |idx| prob[idx] >= thresh,
        |idx| prob[idx],
    )
}

/// Extract axis-aligned text line boxes directly from an IEEE-754 `f16` (`u16`) DB probability map.
#[allow(clippy::too_many_arguments)]
pub fn extract_boxes_f16(
    prob_f16: &[u16],
    map_w: usize,
    map_h: usize,
    img_w: u32,
    img_h: u32,
    thresh: f32,
    box_thresh: f32,
    unclip_ratio: f32,
) -> Vec<PixelBox> {
    extract_boxes_f16_xy(
        prob_f16,
        map_w,
        map_h,
        img_w,
        img_h,
        thresh,
        box_thresh,
        unclip_ratio,
        unclip_ratio,
    )
}

/// Extract axis-aligned text line boxes from an IEEE-754 `f16` (`u16`) DB probability map with
/// independent horizontal and vertical unclip ratios so stacked terminal lines do not bleed.
#[allow(clippy::too_many_arguments)]
pub fn extract_boxes_f16_xy(
    prob_f16: &[u16],
    map_w: usize,
    map_h: usize,
    img_w: u32,
    img_h: u32,
    thresh: f32,
    box_thresh: f32,
    unclip_x: f32,
    unclip_y: f32,
) -> Vec<PixelBox> {
    let thresh_key = f16_ordered_key(f32_to_f16_approx(thresh));
    extract_boxes_inner(
        map_w,
        map_h,
        prob_f16.len(),
        img_w,
        img_h,
        box_thresh,
        unclip_x,
        unclip_y,
        |idx| {
            let bits = prob_f16[idx];
            // Positive non-NaN numbers compare monotonically via ordered key; exclude NaNs.
            (bits & 0x7FFF) <= 0x7C00 && f16_ordered_key(bits) >= thresh_key
        },
        |idx| f16_to_f32(prob_f16[idx]),
    )
}

fn f32_to_f16_approx(val: f32) -> u16 {
    let bits = val.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let mant = bits & 0x007F_FFFF;
    if exp <= 112 {
        return sign;
    }
    if exp >= 143 {
        return sign | 0x7C00;
    }
    let e16 = ((exp - 112) as u16) << 10;
    let m16 = (mant >> 13) as u16;
    sign | e16 | m16
}

#[allow(clippy::too_many_arguments)]
fn extract_boxes_inner<P, V>(
    map_w: usize,
    map_h: usize,
    len: usize,
    img_w: u32,
    img_h: u32,
    box_thresh: f32,
    unclip_x: f32,
    unclip_y: f32,
    is_fg: P,
    val_at: V,
) -> Vec<PixelBox>
where
    P: Fn(usize) -> bool,
    V: Fn(usize) -> f32,
{
    if map_w == 0 || map_h == 0 || img_w == 0 || img_h == 0 || len < map_w * map_h {
        return Vec::new();
    }

    let mut visited = vec![false; map_w * map_h];
    let mut queue = VecDeque::new();
    let mut boxes = Vec::new();

    let scale_x = img_w as f32 / map_w as f32;
    let scale_y = img_h as f32 / map_h as f32;

    for sy in 0..map_h {
        for sx in 0..map_w {
            let start = sy * map_w + sx;
            if visited[start] || !is_fg(start) {
                continue;
            }
            visited[start] = true;
            queue.push_back((sx, sy));

            let mut min_x = sx;
            let mut max_x = sx;
            let mut min_y = sy;
            let mut max_y = sy;
            let mut count = 0usize;
            let mut sum_prob = 0.0f32;

            while let Some((cx, cy)) = queue.pop_front() {
                let idx = cy * map_w + cx;
                count += 1;
                sum_prob += val_at(idx);
                if cx < min_x {
                    min_x = cx;
                }
                if cx > max_x {
                    max_x = cx;
                }
                if cy < min_y {
                    min_y = cy;
                }
                if cy > max_y {
                    max_y = cy;
                }

                let neighbors = [
                    (cx.wrapping_sub(1), cy, cx > 0),
                    (cx + 1, cy, cx + 1 < map_w),
                    (cx, cy.wrapping_sub(1), cy > 0),
                    (cx, cy + 1, cy + 1 < map_h),
                ];
                for (nx, ny, ok) in neighbors {
                    if !ok {
                        continue;
                    }
                    let nidx = ny * map_w + nx;
                    if !visited[nidx] && is_fg(nidx) {
                        visited[nidx] = true;
                        queue.push_back((nx, ny));
                    }
                }
            }

            let bw = (max_x - min_x + 1) as f32;
            let bh = (max_y - min_y + 1) as f32;
            if bw.min(bh) < 2.0 || count < 4 {
                continue;
            }
            let score = sum_prob / count as f32;
            if score < box_thresh {
                continue;
            }

            // Asymmetric DB unclip expansion: keep horizontal breathing room while keeping vertical
            // margins tight so closely spaced terminal lines do not overlap into neighboring crops.
            let area = bw * bh;
            let perimeter = 2.0 * (bw + bh);
            let pad_x = ((area * unclip_x) / perimeter).clamp(1.0, 12.0);
            let pad_y = ((area * unclip_y) / perimeter).clamp(0.5, 3.5);

            let ux1 = ((min_x as f32 - pad_x).max(0.0) * scale_x).floor() as u32;
            let uy1 = ((min_y as f32 - pad_y).max(0.0) * scale_y).floor() as u32;
            let ux2 = (((max_x as f32 + 1.0 + pad_x).min(map_w as f32)) * scale_x)
                .ceil()
                .min(img_w as f32) as u32;
            let uy2 = (((max_y as f32 + 1.0 + pad_y).min(map_h as f32)) * scale_y)
                .ceil()
                .min(img_h as f32) as u32;

            if ux2 > ux1 + 2 && uy2 > uy1 + 2 {
                boxes.push(PixelBox {
                    x1: ux1,
                    y1: uy1,
                    x2: ux2,
                    y2: uy2,
                    score,
                });
            }
        }
    }

    sort_reading_order(&mut boxes);
    boxes
}

/// Sort boxes top-to-bottom, grouping horizontally aligned items on the same text row left-to-right.
pub fn sort_reading_order(boxes: &mut [PixelBox]) {
    boxes.sort_by(|a, b| a.y1.cmp(&b.y1).then_with(|| a.x1.cmp(&b.x1)));
    for i in 0..boxes.len() {
        for j in (i + 1)..boxes.len() {
            let h_min = (boxes[i].y2 - boxes[i].y1)
                .min(boxes[j].y2 - boxes[j].y1)
                .max(1);
            let same_row = boxes[i].y1.abs_diff(boxes[j].y1) < (h_min / 2).max(6);
            if same_row && boxes[j].x1 < boxes[i].x1 {
                boxes.swap(i, j);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_sorts_boxes_in_reading_order() {
        let (w, h) = (32usize, 32usize);
        let mut prob = vec![0.0f32; w * h];
        // Box A (top-right): x=18..26, y=4..8
        for y in 4..8 {
            for x in 18..26 {
                prob[y * w + x] = 0.9;
            }
        }
        // Box B (top-left): x=2..10, y=5..9 (same row, slightly lower y1)
        for y in 5..9 {
            for x in 2..10 {
                prob[y * w + x] = 0.92;
            }
        }
        // Box C (bottom): x=4..16, y=20..24
        for y in 20..24 {
            for x in 4..16 {
                prob[y * w + x] = 0.85;
            }
        }

        let out = extract_boxes(&prob, w, h, 320, 320, 0.3, 0.5, 1.5);
        assert_eq!(out.len(), 3);
        // Box B (left on top row) comes first, then Box A (right on top row), then Box C.
        assert!(out[0].x1 < out[1].x1);
        assert!(out[1].y1 < out[2].y1);
    }

    #[test]
    fn extract_boxes_f16_matches_foreground() {
        let (w, h) = (32usize, 32usize);
        let mut prob_f16 = vec![0x0000u16; w * h]; // 0.0
        for y in 4..8 {
            for x in 18..26 {
                prob_f16[y * w + x] = 0x3B33; // ~0.9
            }
        }
        let out = extract_boxes_f16(&prob_f16, w, h, 320, 320, 0.3, 0.5, 1.5);
        assert_eq!(out.len(), 1);
        assert!(out[0].score > 0.85);
    }

    #[test]
    fn asymmetric_unclip_prevents_stacked_line_overlap() {
        let (w, h) = (480usize, 480usize);
        let mut prob = vec![0.0f32; w * h];
        // Two stacked terminal text cores at 480x480 resolution separated by a 4-cell gap.
        for y in 100..=105 {
            for x in 40..320 {
                prob[y * w + x] = 0.9;
            }
        }
        for y in 110..=115 {
            for x in 40..320 {
                prob[y * w + x] = 0.9;
            }
        }

        let boxes = extract_boxes_xy(&prob, w, h, 1024, 768, 0.25, 0.45, 1.75, 0.60);
        assert_eq!(boxes.len(), 2);
        assert!(
            boxes[0].y2 <= boxes[1].y1,
            "stacked boxes should not overlap vertically: {:?} vs {:?}",
            boxes[0],
            boxes[1]
        );
    }
}
