use std::collections::VecDeque;

use rayon::prelude::*;

use super::{
    DiffReport, MAX_DIFFERENCE_REGIONS, PixelBox, RgbaImage, TILE_SIZE, compute_region_ssim,
    validate_rgba_buffer,
};
use crate::error::{QaError, QaResult};

/// Computes a `rayon`-parallel tile diff, 4-connected difference regions (capped at
/// [`MAX_DIFFERENCE_REGIONS`] with horizontal-band fallback), and true SSIM score.
pub fn diff_images(
    reference: &RgbaImage,
    actual: &RgbaImage,
    channel_tolerance: u8,
) -> QaResult<DiffReport> {
    validate_rgba_buffer(reference.width, reference.height, &reference.pixels)?;
    validate_rgba_buffer(actual.width, actual.height, &actual.pixels)?;
    if reference.width != actual.width || reference.height != actual.height {
        return Err(QaError::ImageDimensionMismatch {
            expected_width: reference.width,
            expected_height: reference.height,
            actual_width: actual.width,
            actual_height: actual.height,
        });
    }

    let width = reference.width;
    let height = reference.height;
    let tiles_x = width.div_ceil(TILE_SIZE) as usize;
    let tiles_y = height.div_ceil(TILE_SIZE) as usize;

    let (dirty_grid, changed_pixels) = dirty_tiles(reference, actual, channel_tolerance);
    let total_pixels = (width as u64) * (height as u64);
    let changed_ratio = if total_pixels == 0 {
        0.0
    } else {
        (changed_pixels as f64) / (total_pixels as f64)
    };

    let full_box = PixelBox {
        x: 0,
        y: 0,
        width,
        height,
    };
    let ssim = compute_region_ssim(reference, actual, full_box, 0)?;
    let regions = merge_dirty_tiles(&dirty_grid, (tiles_x, tiles_y), (width, height));

    Ok(DiffReport {
        width,
        height,
        total_pixels,
        changed_pixels,
        changed_ratio,
        ssim,
        regions,
    })
}

fn dirty_tiles(
    reference: &RgbaImage,
    actual: &RgbaImage,
    channel_tolerance: u8,
) -> (Vec<bool>, u64) {
    let (width, height) = (reference.width, reference.height);
    let tiles_x = width.div_ceil(TILE_SIZE) as usize;
    let tiles_y = height.div_ceil(TILE_SIZE) as usize;
    let tile_rows: Vec<(Vec<bool>, u64)> = (0..tiles_y)
        .into_par_iter()
        .map(|ty| {
            let mut row_dirty = vec![false; tiles_x];
            let mut row_changed = 0u64;
            let y_start = (ty as u32) * TILE_SIZE;
            let y_end = (y_start + TILE_SIZE).min(height);

            for y in y_start..y_end {
                let row_offset = (y as usize) * (width as usize) * 4;
                let row_bytes = (width as usize) * 4;
                let ref_row = &reference.pixels[row_offset..row_offset + row_bytes];
                let act_row = &actual.pixels[row_offset..row_offset + row_bytes];
                if ref_row == act_row {
                    continue;
                }
                for (tx, dirty_slot) in row_dirty.iter_mut().enumerate() {
                    let x_start = (tx as u32) * TILE_SIZE;
                    let x_end = (x_start + TILE_SIZE).min(width);
                    let mut tile_changed = 0u64;
                    for x in x_start..x_end {
                        let px = (x as usize) * 4;
                        if ref_row[px].abs_diff(act_row[px]) > channel_tolerance
                            || ref_row[px + 1].abs_diff(act_row[px + 1]) > channel_tolerance
                            || ref_row[px + 2].abs_diff(act_row[px + 2]) > channel_tolerance
                            || ref_row[px + 3].abs_diff(act_row[px + 3]) > channel_tolerance
                        {
                            tile_changed += 1;
                        }
                    }
                    if tile_changed > 0 {
                        *dirty_slot = true;
                        row_changed += tile_changed;
                    }
                }
            }
            (row_dirty, row_changed)
        })
        .collect();

    let mut dirty_grid = vec![false; tiles_x * tiles_y];
    let mut changed_pixels = 0u64;
    for (ty, (row_dirty, row_changed)) in tile_rows.into_iter().enumerate() {
        changed_pixels += row_changed;
        let base = ty * tiles_x;
        dirty_grid[base..base + tiles_x].copy_from_slice(&row_dirty);
    }

    (dirty_grid, changed_pixels)
}

fn merge_dirty_tiles(dirty: &[bool], grid: (usize, usize), image: (u32, u32)) -> Vec<PixelBox> {
    let components = connected_tiles(dirty, grid, image);
    if components.len() <= MAX_DIFFERENCE_REGIONS {
        return components;
    }
    let mut bands = dirty_bands(dirty, grid, image);
    merge_closest_bands(&mut bands);
    bands
}

fn connected_tiles(
    dirty: &[bool],
    (tiles_x, tiles_y): (usize, usize),
    image: (u32, u32),
) -> Vec<PixelBox> {
    let mut visited = vec![false; tiles_x * tiles_y];
    let mut components = Vec::new();
    let mut queue = VecDeque::new();

    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let start = ty * tiles_x + tx;
            if !dirty[start] || visited[start] {
                continue;
            }
            visited[start] = true;
            queue.push_back((tx, ty));
            let (mut min_tx, mut max_tx, mut min_ty, mut max_ty) = (tx, tx, ty, ty);

            while let Some((cx, cy)) = queue.pop_front() {
                min_tx = min_tx.min(cx);
                max_tx = max_tx.max(cx);
                min_ty = min_ty.min(cy);
                max_ty = max_ty.max(cy);

                let neighbors = [
                    cx.checked_sub(1).map(|nx| (nx, cy)),
                    (cx + 1 < tiles_x).then_some((cx + 1, cy)),
                    cy.checked_sub(1).map(|ny| (cx, ny)),
                    (cy + 1 < tiles_y).then_some((cx, cy + 1)),
                ];
                for (nx, ny) in neighbors.into_iter().flatten() {
                    let idx = ny * tiles_x + nx;
                    if dirty[idx] && !visited[idx] {
                        visited[idx] = true;
                        queue.push_back((nx, ny));
                    }
                }
            }

            components.push(tile_bounds_to_box((min_tx, max_tx, min_ty, max_ty), image));
        }
    }

    components
}

fn dirty_bands(
    dirty: &[bool],
    (tiles_x, tiles_y): (usize, usize),
    image: (u32, u32),
) -> Vec<PixelBox> {
    let mut bands = Vec::new();
    let mut current: Option<(usize, usize, usize, usize)> = None;
    for ty in 0..tiles_y {
        let mut row_min: Option<usize> = None;
        let mut row_max: usize = 0;
        for tx in 0..tiles_x {
            if dirty[ty * tiles_x + tx] {
                row_min = Some(row_min.map_or(tx, |m| m.min(tx)));
                row_max = row_max.max(tx);
            }
        }
        match (current, row_min) {
            (Some((min_tx, max_tx, min_ty, _)), Some(rmin)) => {
                current = Some((min_tx.min(rmin), max_tx.max(row_max), min_ty, ty));
            }
            (None, Some(rmin)) => {
                current = Some((rmin, row_max, ty, ty));
            }
            (Some((min_tx, max_tx, min_ty, max_ty)), None) => {
                bands.push(tile_bounds_to_box((min_tx, max_tx, min_ty, max_ty), image));
                current = None;
            }
            (None, None) => {}
        }
    }
    if let Some((min_tx, max_tx, min_ty, max_ty)) = current {
        bands.push(tile_bounds_to_box((min_tx, max_tx, min_ty, max_ty), image));
    }

    bands
}

fn merge_closest_bands(bands: &mut Vec<PixelBox>) {
    while bands.len() > MAX_DIFFERENCE_REGIONS {
        let mut best_idx = 0usize;
        let mut best_gap = u32::MAX;
        for i in 0..(bands.len() - 1) {
            let gap = bands[i + 1].y.saturating_sub(bands[i].y + bands[i].height);
            if gap < best_gap {
                best_gap = gap;
                best_idx = i;
            }
        }
        let b = bands.remove(best_idx + 1);
        let a = &mut bands[best_idx];
        let min_x = a.x.min(b.x);
        let min_y = a.y.min(b.y);
        let max_x = (a.x + a.width).max(b.x + b.width);
        let max_y = (a.y + a.height).max(b.y + b.height);
        *a = PixelBox {
            x: min_x,
            y: min_y,
            width: max_x - min_x,
            height: max_y - min_y,
        };
    }
}

fn tile_bounds_to_box(
    (min_tx, max_tx, min_ty, max_ty): (usize, usize, usize, usize),
    (width, height): (u32, u32),
) -> PixelBox {
    let x = (min_tx as u32) * TILE_SIZE;
    let y = (min_ty as u32) * TILE_SIZE;
    let x2 = (((max_tx + 1) as u32) * TILE_SIZE).min(width);
    let y2 = (((max_ty + 1) as u32) * TILE_SIZE).min(height);
    PixelBox {
        x,
        y,
        width: x2.saturating_sub(x),
        height: y2.saturating_sub(y),
    }
}
