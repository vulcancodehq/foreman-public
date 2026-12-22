use rayon::prelude::*;

use super::{
    BASELINE_MAX_CHANNEL_DIFF, BASELINE_MAX_VERTICAL_SHIFT, BaselineMatchResult, PixelBox,
    RgbaImage, crop_rgba, diff_images, validate_rgba_buffer,
};
use crate::error::{QaError, QaResult};

/// Checks whether `actual` matches `baseline` within `region` (default full image),
/// allowing per-channel difference `<= 16`, changed pixels `<= floor(w*h/100)`,
/// and a unique vertical shift within `±64px` (for both sub-regions and full-image overlapping bands).
pub fn baseline_match(
    baseline: &RgbaImage,
    actual: &RgbaImage,
    region: Option<PixelBox>,
) -> QaResult<BaselineMatchResult> {
    validate_rgba_buffer(baseline.width, baseline.height, &baseline.pixels)?;
    validate_rgba_buffer(actual.width, actual.height, &actual.pixels)?;
    if baseline.width != actual.width || baseline.height != actual.height {
        return Err(QaError::ImageDimensionMismatch {
            expected_width: baseline.width,
            expected_height: baseline.height,
            actual_width: actual.width,
            actual_height: actual.height,
        });
    }

    let is_full_image = region.is_none();
    let box_ = region.unwrap_or(PixelBox {
        x: 0,
        y: 0,
        width: actual.width,
        height: actual.height,
    });
    if !box_.is_valid_in(actual.width, actual.height) {
        return Err(QaError::InvalidInput {
            field: "region",
            detail: format!(
                "region {:?} out of bounds for {}x{}",
                box_, actual.width, actual.height
            ),
        });
    }

    let max_changed = ((box_.width as u64) * (box_.height as u64)) / 100;
    if let Some(changed_pixels) =
        region_within_tolerance(baseline, actual, box_, box_.y, max_changed)
    {
        let ssim = compute_region_ssim(baseline, actual, box_, 0)?;
        return Ok(BaselineMatchResult::Matched {
            shift_y: 0,
            changed_pixels,
            ssim,
        });
    }

    let matches = if is_full_image {
        full_image_shifts(baseline, actual)
    } else {
        let first_y = box_.y.saturating_sub(BASELINE_MAX_VERTICAL_SHIFT as u32);
        let last_y = box_
            .y
            .saturating_add(BASELINE_MAX_VERTICAL_SHIFT as u32)
            .min(baseline.height - box_.height);
        (first_y..=last_y)
            .into_par_iter()
            .filter(|&base_y| base_y != box_.y)
            .filter_map(|base_y| {
                region_within_tolerance(baseline, actual, box_, base_y, max_changed)
                    .map(|changed| ((base_y as i32) - (box_.y as i32), changed, box_))
            })
            .collect()
    };

    match matches.as_slice() {
        [(shift_y, changed_pixels, matched_box)] => {
            let ssim = compute_region_ssim(baseline, actual, *matched_box, *shift_y)?;
            Ok(BaselineMatchResult::Matched {
                shift_y: *shift_y,
                changed_pixels: *changed_pixels,
                ssim,
            })
        }
        [] => different_region(baseline, actual, box_, is_full_image),
        many => {
            let mut shifts: Vec<i32> = many.iter().map(|(s, _, _)| *s).collect();
            shifts.sort_unstable();
            Ok(BaselineMatchResult::Ambiguous {
                candidate_shifts: shifts,
            })
        }
    }
}

fn full_image_shifts(baseline: &RgbaImage, actual: &RgbaImage) -> Vec<(i32, u64, PixelBox)> {
    let (differing_start, differing_end) = differing_rows(baseline, actual);
    (-BASELINE_MAX_VERTICAL_SHIFT..=BASELINE_MAX_VERTICAL_SHIFT)
        .into_par_iter()
        .filter(|&dy| dy != 0)
        .filter_map(|dy| {
            let abs_dy = dy.unsigned_abs();
            if abs_dy >= actual.height {
                return None;
            }
            let overlap_h = actual.height - abs_dy;
            if overlap_h.saturating_mul(2) < actual.height {
                return None;
            }
            let act_y = if dy < 0 { abs_dy } else { 0 };
            if let Some(min_y) = differing_start
                && (min_y < act_y || differing_end >= act_y + overlap_h)
            {
                return None;
            }
            let base_y = if dy > 0 { abs_dy } else { 0 };
            let band = PixelBox {
                x: 0,
                y: act_y,
                width: actual.width,
                height: overlap_h,
            };
            let band_max_changed = ((band.width as u64) * (band.height as u64)) / 100;
            region_within_tolerance(baseline, actual, band, base_y, band_max_changed)
                .map(|changed| (dy, changed, band))
        })
        .collect()
}

fn differing_rows(baseline: &RgbaImage, actual: &RgbaImage) -> (Option<u32>, u32) {
    let row_bytes = (actual.width as usize) * 4;
    let (mut diff_min_y, mut diff_max_y): (Option<u32>, u32) = (None, 0);
    for y in 0..actual.height {
        let start = (y as usize) * row_bytes;
        if actual.pixels[start..start + row_bytes] != baseline.pixels[start..start + row_bytes] {
            diff_min_y = Some(diff_min_y.map_or(y, |m| m.min(y)));
            diff_max_y = y;
        }
    }

    (diff_min_y, diff_max_y)
}

fn different_region(
    baseline: &RgbaImage,
    actual: &RgbaImage,
    box_: PixelBox,
    is_full_image: bool,
) -> QaResult<BaselineMatchResult> {
    let (changed_pixels, ssim, regions) = if is_full_image
        || (box_.x == 0
            && box_.y == 0
            && box_.width == actual.width
            && box_.height == actual.height)
    {
        let diff = diff_images(baseline, actual, 0)?;
        (diff.changed_pixels, diff.ssim, diff.regions)
    } else {
        let ref_crop = crop_rgba(baseline, box_)?;
        let act_crop = crop_rgba(actual, box_)?;
        let diff = diff_images(&ref_crop, &act_crop, 0)?;
        let translated = diff
            .regions
            .into_iter()
            .map(|r| PixelBox {
                x: r.x + box_.x,
                y: r.y + box_.y,
                width: r.width,
                height: r.height,
            })
            .collect();
        (diff.changed_pixels, diff.ssim, translated)
    };
    Ok(BaselineMatchResult::Different {
        changed_pixels,
        ssim,
        regions,
    })
}

fn region_within_tolerance(
    baseline: &RgbaImage,
    actual: &RgbaImage,
    box_: PixelBox,
    base_y: u32,
    max_changed: u64,
) -> Option<u64> {
    let row_bytes = (box_.width as usize) * 4;
    let act_width = actual.width as usize;
    let base_width = baseline.width as usize;
    let mut changed_pixels = 0u64;

    for row in 0..box_.height {
        let act_start = (((box_.y + row) as usize) * act_width + (box_.x as usize)) * 4;
        let base_start = (((base_y + row) as usize) * base_width + (box_.x as usize)) * 4;
        let act_slice = &actual.pixels[act_start..act_start + row_bytes];
        let base_slice = &baseline.pixels[base_start..base_start + row_bytes];
        if act_slice == base_slice {
            continue;
        }
        for px in (0..row_bytes).step_by(4) {
            let mut any_diff = false;
            for ch in 0..4 {
                let d = act_slice[px + ch].abs_diff(base_slice[px + ch]);
                if d > BASELINE_MAX_CHANNEL_DIFF {
                    return None;
                }
                if d > 0 {
                    any_diff = true;
                }
            }
            if any_diff {
                changed_pixels += 1;
                if changed_pixels > max_changed {
                    return None;
                }
            }
        }
    }
    Some(changed_pixels)
}

/// Computes mean 8×8-window Rec.601 luminance SSIM over `box_` with vertical shift `shift_y`
/// (`base_y = box_.y + shift_y`).
pub fn compute_region_ssim(
    baseline: &RgbaImage,
    actual: &RgbaImage,
    box_: PixelBox,
    shift_y: i32,
) -> QaResult<f64> {
    validate_rgba_buffer(baseline.width, baseline.height, &baseline.pixels)?;
    validate_rgba_buffer(actual.width, actual.height, &actual.pixels)?;
    if !box_.is_valid_in(actual.width, actual.height) {
        return Err(QaError::InvalidInput {
            field: "box_",
            detail: format!(
                "SSIM box {:?} out of bounds for actual {}x{}",
                box_, actual.width, actual.height
            ),
        });
    }
    let base_origin_y =
        box_.y
            .checked_add_signed(shift_y)
            .ok_or_else(|| QaError::InvalidInput {
                field: "shift_y",
                detail: format!(
                    "vertical shift {shift_y} underflows box y={} in baseline",
                    box_.y
                ),
            })?;
    let base_box = PixelBox {
        x: box_.x,
        y: base_origin_y,
        width: box_.width,
        height: box_.height,
    };
    if !base_box.is_valid_in(baseline.width, baseline.height) {
        return Err(QaError::InvalidInput {
            field: "shift_y",
            detail: format!(
                "shifted baseline box {:?} out of bounds for baseline {}x{}",
                base_box, baseline.width, baseline.height
            ),
        });
    }

    Ok(mean_ssim(baseline, actual, box_, base_origin_y))
}

fn mean_ssim(baseline: &RgbaImage, actual: &RgbaImage, box_: PixelBox, base_origin_y: u32) -> f64 {
    const WINDOW: u32 = 8;
    const C1: f64 = (0.01 * 255.0) * (0.01 * 255.0);
    const C2: f64 = (0.03 * 255.0) * (0.03 * 255.0);

    let blocks_x = box_.width.div_ceil(WINDOW) as usize;
    let blocks_y = box_.height.div_ceil(WINDOW) as usize;
    let act_width = actual.width as usize;
    let base_width = baseline.width as usize;

    let (sum_ssim, block_count): (f64, usize) = (0..blocks_y)
        .into_par_iter()
        .map(|by| {
            let y0 = (by as u32) * WINDOW;
            let y1 = (y0 + WINDOW).min(box_.height);
            let mut local_sum = 0.0f64;
            let mut local_count = 0usize;

            for bx in 0..blocks_x {
                let x0 = (bx as u32) * WINDOW;
                let x1 = (x0 + WINDOW).min(box_.width);

                let (mut n, mut sum_x, mut sum_y, mut sum_xx, mut sum_yy, mut sum_xy) =
                    (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);

                for dy in y0..y1 {
                    let ay = (box_.y + dy) as usize;
                    let by_px = (base_origin_y + dy) as usize;
                    for dx in x0..x1 {
                        let ax = (box_.x + dx) as usize;
                        let a_off = (ay * act_width + ax) * 4;
                        let b_off = (by_px * base_width + ax) * 4;
                        let lx = luma(&baseline.pixels[b_off..b_off + 4]);
                        let ly = luma(&actual.pixels[a_off..a_off + 4]);
                        sum_x += lx;
                        sum_y += ly;
                        sum_xx += lx * lx;
                        sum_yy += ly * ly;
                        sum_xy += lx * ly;
                        n += 1.0;
                    }
                }

                if n > 0.0 {
                    let mu_x = sum_x / n;
                    let mu_y = sum_y / n;
                    let var_x = (sum_xx / n - mu_x * mu_x).max(0.0);
                    let var_y = (sum_yy / n - mu_y * mu_y).max(0.0);
                    let cov_xy = sum_xy / n - mu_x * mu_y;
                    let num = (2.0 * mu_x * mu_y + C1) * (2.0 * cov_xy + C2);
                    let den = (mu_x * mu_x + mu_y * mu_y + C1) * (var_x + var_y + C2);
                    let score = if den > 0.0 {
                        (num / den).clamp(-1.0, 1.0)
                    } else {
                        1.0
                    };
                    local_sum += score;
                    local_count += 1;
                }
            }
            (local_sum, local_count)
        })
        .reduce(|| (0.0, 0), |a, b| (a.0 + b.0, a.1 + b.1));

    if block_count == 0 {
        1.0
    } else {
        (sum_ssim / (block_count as f64)).clamp(-1.0, 1.0)
    }
}

#[inline]
fn luma(rgba: &[u8]) -> f64 {
    0.299 * f64::from(rgba[0]) + 0.587 * f64::from(rgba[1]) + 0.114 * f64::from(rgba[2])
}
