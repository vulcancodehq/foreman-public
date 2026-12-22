//! Synthetic RGBA PNG generators for QA and diagnostic visual tests.

use crate::fixture;

/// Returns a flat `width * height * 4` RGBA pixel buffer filled with `rgba`.
pub fn solid_rgba(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    rgba.repeat((width as usize) * (height as usize))
}

/// Fills rectangle `[x..x+w, y..y+h]` in an RGBA buffer with `rgba`.
pub fn fill_rect_rgba(pixels: &mut [u8], img_width: u32, [x, y, w, h]: [u32; 4], rgba: [u8; 4]) {
    for py in y..(y + h) {
        for px in x..(x + w) {
            let off = ((py as usize) * (img_width as usize) + (px as usize)) * 4;
            pixels[off..off + 4].copy_from_slice(&rgba);
        }
    }
}

/// Encodes an RGBA8 pixel slice into PNG bytes.
pub fn encode_rgba_png(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        fixture(
            enc.write_header()
                .and_then(|mut writer| writer.write_image_data(pixels)),
            "encode RGBA PNG",
        );
    }
    out
}

/// Generates a synthetic RGBA PNG with background `bg` and optional patched rectangle
/// `([x, y, w, h], color)`.
pub fn make_png(
    width: u32,
    height: u32,
    bg: [u8; 4],
    patch: Option<([u32; 4], [u8; 4])>,
) -> Vec<u8> {
    let mut pixels = solid_rgba(width, height, bg);
    if let Some((rect, color)) = patch {
        fill_rect_rgba(&mut pixels, width, rect, color);
    }
    encode_rgba_png(width, height, &pixels)
}

/// Generates a deterministic noisy (incompressible) RGBA PNG keyed by `seed`.
pub fn make_seeded_png(width: u32, height: u32, seed: u32) -> Vec<u8> {
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut x = seed.wrapping_add(0x9E37_79B9);
    for px in pixels.as_chunks_mut::<4>().0 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        px[0] = (x & 0xff) as u8;
        px[1] = ((x >> 8) & 0xff) as u8;
        px[2] = ((x >> 16) & 0xff) as u8;
        px[3] = 255;
    }
    encode_rgba_png(width, height, &pixels)
}
