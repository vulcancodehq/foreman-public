mod codec;
mod similarity;
mod tiles;

pub use codec::{decode_png_rgba, encode_png_rgba};
pub use similarity::{baseline_match, compute_region_ssim};
pub use tiles::diff_images;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::error::{QaError, QaResult};

/// Maximum accepted image width or height in pixels (prevents decompression bombs).
pub const MAX_IMAGE_DIMENSION: u32 = 16_384;

/// Maximum accepted decoded RGBA8 buffer size in bytes (64 MiB).
pub const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;

/// Maximum accepted encoded PNG payload size in bytes (32 MiB).
pub const MAX_ENCODED_PNG_BYTES: usize = 32 * 1024 * 1024;

/// Tile edge length in pixels for parallel diffing and connected-component merging.
pub const TILE_SIZE: u32 = 16;

/// Maximum number of merged difference regions emitted per diff.
pub const MAX_DIFFERENCE_REGIONS: usize = 16;

/// Maximum vertical height of a region crop image in pixels.
pub const MAX_CROP_HEIGHT: u32 = 1024;

/// Default per-channel tolerance for [`baseline_match`].
pub const BASELINE_MAX_CHANNEL_DIFF: u8 = 16;

/// Maximum vertical shift search radius (`±64px`) for [`baseline_match`].
pub const BASELINE_MAX_VERTICAL_SHIFT: i32 = 64;

/// Decoded 8-bit RGBA image stored in row-major order (`width * height * 4` bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaImage {
    /// Constructs an [`RgbaImage`] after validating dimensions and buffer length.
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> QaResult<Self> {
        validate_rgba_buffer(width, height, &pixels)?;
        Ok(Self {
            width,
            height,
            pixels,
        })
    }
}

/// Axis-aligned pixel bounding box inside an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PixelBox {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl PixelBox {
    /// Returns `true` if the box has non-zero area and fits completely inside `width x height`.
    pub fn is_valid_in(self, width: u32, height: u32) -> bool {
        self.width > 0
            && self.height > 0
            && self.x.checked_add(self.width).is_some_and(|r| r <= width)
            && self.y.checked_add(self.height).is_some_and(|b| b <= height)
    }
}

/// Result of [`diff_images`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffReport {
    pub width: u32,
    pub height: u32,
    pub total_pixels: u64,
    pub changed_pixels: u64,
    pub changed_ratio: f64,
    pub ssim: f64,
    pub regions: Vec<PixelBox>,
}

/// Discriminated outcome of [`baseline_match`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BaselineMatchResult {
    /// Region matched at a unique vertical shift within channel & pixel-ratio tolerances.
    Matched {
        shift_y: i32,
        changed_pixels: u64,
        ssim: f64,
    },
    /// Multiple distinct non-zero vertical shifts matched the region (ambiguous alignment).
    Ambiguous { candidate_shifts: Vec<i32> },
    /// No shift within `±64px` satisfied tolerance.
    Different {
        changed_pixels: u64,
        ssim: f64,
        regions: Vec<PixelBox>,
    },
}

fn checked_rgba_bytes(width: u32, height: u32) -> QaResult<usize> {
    if width == 0 || height == 0 {
        return Err(QaError::ImageBomb(format!(
            "image dimensions must be non-zero, got {width}x{height}"
        )));
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(QaError::ImageBomb(format!(
            "dimensions {width}x{height} exceed max {MAX_IMAGE_DIMENSION}x{MAX_IMAGE_DIMENSION}"
        )));
    }
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| QaError::ImageBomb("pixel buffer size overflow".to_owned()))?;
    if bytes > MAX_DECODED_BYTES {
        return Err(QaError::ImageBomb(format!(
            "decoded RGBA size {bytes} bytes exceeds cap of {MAX_DECODED_BYTES} bytes"
        )));
    }
    Ok(bytes)
}

fn validate_rgba_buffer(width: u32, height: u32, pixels: &[u8]) -> QaResult<usize> {
    let expected = checked_rgba_bytes(width, height)?;
    if pixels.len() != expected {
        return Err(QaError::InvalidInput {
            field: "pixels",
            detail: format!(
                "expected {expected} RGBA bytes for {width}x{height}, got {}",
                pixels.len()
            ),
        });
    }
    Ok(expected)
}

/// Crops `box_` from `image` into a new [`RgbaImage`].
pub fn crop_rgba(image: &RgbaImage, box_: PixelBox) -> QaResult<RgbaImage> {
    validate_rgba_buffer(image.width, image.height, &image.pixels)?;
    if !box_.is_valid_in(image.width, image.height) {
        return Err(QaError::InvalidInput {
            field: "crop_box",
            detail: format!(
                "crop box {:?} out of bounds for {}x{}",
                box_, image.width, image.height
            ),
        });
    }
    let row_bytes = (box_.width as usize) * 4;
    let mut pixels = Vec::with_capacity(row_bytes * (box_.height as usize));
    let stride = (image.width as usize) * 4;
    for row in 0..box_.height {
        let src_start = ((box_.y + row) as usize) * stride + (box_.x as usize) * 4;
        pixels.extend_from_slice(&image.pixels[src_start..src_start + row_bytes]);
    }
    RgbaImage::new(box_.width, box_.height, pixels)
}

/// Validates `box_` against `image` bounds, clamps crop height to [`MAX_CROP_HEIGHT`],
/// and encodes the cropped region as PNG.
pub fn crop_region_png(image: &RgbaImage, mut box_: PixelBox) -> QaResult<Vec<u8>> {
    if !box_.is_valid_in(image.width, image.height) {
        return Err(QaError::InvalidInput {
            field: "crop_box",
            detail: format!(
                "crop box {:?} out of bounds for {}x{}",
                box_, image.width, image.height
            ),
        });
    }
    if box_.height > MAX_CROP_HEIGHT {
        box_.height = MAX_CROP_HEIGHT;
    }
    let cropped = crop_rgba(image, box_)?;
    encode_png_rgba(&cropped)
}

/// Renders crisp 3px high-contrast bounding boxes (`#E11D48`) over `image` for each finding region.
pub fn mark_findings(image: &RgbaImage, boxes: &[PixelBox]) -> QaResult<RgbaImage> {
    validate_rgba_buffer(image.width, image.height, &image.pixels)?;
    let mut out = image.clone();
    const COLOR: [u8; 4] = [225, 29, 72, 255];
    const STROKE: u32 = 3;

    for &box_ in boxes {
        if !box_.is_valid_in(out.width, out.height) {
            return Err(QaError::InvalidInput {
                field: "finding_box",
                detail: format!(
                    "finding box {:?} out of bounds for {}x{}",
                    box_, out.width, out.height
                ),
            });
        }
        let (x0, y0) = (box_.x, box_.y);
        let (x1, y1) = (box_.x + box_.width - 1, box_.y + box_.height - 1);

        for t in 0..STROKE {
            let top = (y0 + t).min(y1);
            let bottom = y1.saturating_sub(t).max(y0);
            for x in x0..=x1 {
                put_pixel(&mut out, x, top, COLOR);
                put_pixel(&mut out, x, bottom, COLOR);
            }
            let left = (x0 + t).min(x1);
            let right = x1.saturating_sub(t).max(x0);
            for y in y0..=y1 {
                put_pixel(&mut out, left, y, COLOR);
                put_pixel(&mut out, right, y, COLOR);
            }
        }
    }
    Ok(out)
}

#[inline]
fn put_pixel(img: &mut RgbaImage, x: u32, y: u32, rgba: [u8; 4]) {
    let off = ((y as usize) * (img.width as usize) + (x as usize)) * 4;
    img.pixels[off..off + 4].copy_from_slice(&rgba);
}

/// Computes lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

/// Computes the exact Git blob OID (`SHA-1("blob <len>\0" || bytes)`) as a 40-char lowercase hex string.
pub fn git_blob_sha1(bytes: &[u8]) -> String {
    let header = format!("blob {}\0", bytes.len());
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(header.as_bytes());
    ctx.update(bytes);
    hex_lower(ctx.finish().as_ref())
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(bytes)
}
