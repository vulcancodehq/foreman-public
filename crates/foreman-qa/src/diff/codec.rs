use std::io::Cursor;

use super::{
    MAX_DECODED_BYTES, MAX_ENCODED_PNG_BYTES, RgbaImage, checked_rgba_bytes, validate_rgba_buffer,
};
use crate::error::{QaError, QaResult};

/// Decodes a static PNG byte slice to RGBA8 while enforcing strict dimension, APNG,
/// ancillary-chunk, and memory caps.
pub fn decode_png_rgba(bytes: &[u8]) -> QaResult<RgbaImage> {
    if bytes.is_empty() {
        return Err(QaError::ImageDecode("empty PNG buffer".to_owned()));
    }
    if bytes.len() > MAX_ENCODED_PNG_BYTES {
        return Err(QaError::ImageBomb(format!(
            "encoded PNG size {} exceeds cap of {MAX_ENCODED_PNG_BYTES} bytes",
            bytes.len()
        )));
    }

    reject_oversized_ihdr_header(bytes)?;

    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_limits(png::Limits {
        bytes: MAX_DECODED_BYTES,
    });
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );

    let map_png_err = |err: png::DecodingError| match err {
        png::DecodingError::LimitsExceeded => {
            QaError::ImageBomb("PNG decoder memory limit exceeded".to_owned())
        }
        other => QaError::ImageDecode(other.to_string()),
    };

    let mut reader = decoder.read_info().map_err(map_png_err)?;
    let (info_width, info_height, is_animated) = {
        let info = reader.info();
        (info.width, info.height, info.animation_control.is_some())
    };
    if is_animated {
        return Err(QaError::ImageDecode(
            "animated PNG (APNG) is not supported".to_owned(),
        ));
    }
    let expected_rgba = checked_rgba_bytes(info_width, info_height)?;

    let out_len = reader
        .output_buffer_size()
        .ok_or_else(|| QaError::ImageBomb("PNG output buffer size overflow".to_owned()))?;
    if out_len > MAX_DECODED_BYTES {
        return Err(QaError::ImageBomb(format!(
            "PNG decoder output buffer {out_len} exceeds cap of {MAX_DECODED_BYTES} bytes"
        )));
    }

    let mut raw = vec![0u8; out_len];
    let frame = reader.next_frame(&mut raw).map_err(map_png_err)?;
    if frame.width != info_width || frame.height != info_height {
        return Err(QaError::ImageDecode(format!(
            "PNG frame dimensions {}x{} differ from IHDR {}x{}",
            frame.width, frame.height, info_width, info_height
        )));
    }
    let pixels = decode_frame_pixels(&frame, raw, expected_rgba)?;
    RgbaImage::new(info_width, info_height, pixels)
}

fn reject_oversized_ihdr_header(bytes: &[u8]) -> QaResult<()> {
    if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let declared_w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let declared_h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        checked_rgba_bytes(declared_w, declared_h)?;
    }

    Ok(())
}

fn decode_frame_pixels(
    frame: &png::OutputInfo,
    mut raw: Vec<u8>,
    expected_rgba: usize,
) -> QaResult<Vec<u8>> {
    let frame_len = frame.buffer_size();
    let px_count = frame.width as usize * frame.height as usize;
    let data = &raw[..frame_len];

    Ok(match frame.color_type {
        png::ColorType::Rgba => {
            if frame_len != expected_rgba {
                return Err(QaError::ImageDecode(format!(
                    "unexpected RGBA frame length {frame_len}, expected {expected_rgba}"
                )));
            }
            raw.truncate(frame_len);
            raw
        }
        png::ColorType::Rgb => expand_channels::<3>(data, px_count, expected_rgba, "RGB", |c| {
            [c[0], c[1], c[2], 255]
        })?,
        png::ColorType::GrayscaleAlpha => {
            expand_channels::<2>(data, px_count, expected_rgba, "GrayscaleAlpha", |c| {
                [c[0], c[0], c[0], c[1]]
            })?
        }
        png::ColorType::Grayscale => {
            expand_channels::<1>(data, px_count, expected_rgba, "Grayscale", |c| {
                [c[0], c[0], c[0], 255]
            })?
        }
        other => {
            return Err(QaError::ImageDecode(format!(
                "unsupported decoded color type {other:?}"
            )));
        }
    })
}

fn expand_channels<const N: usize>(
    data: &[u8],
    px_count: usize,
    expected_rgba: usize,
    label: &str,
    mut to_rgba: impl FnMut(&[u8; N]) -> [u8; 4],
) -> QaResult<Vec<u8>> {
    const {
        assert!(N > 0);
    }
    if px_count.checked_mul(N) != Some(data.len()) {
        return Err(QaError::ImageDecode(format!(
            "unexpected {label} frame length"
        )));
    }
    let mut out = Vec::with_capacity(expected_rgba);
    for px in data.as_chunks::<N>().0 {
        out.extend_from_slice(&to_rgba(px));
    }
    Ok(out)
}

/// Encodes an [`RgbaImage`] to a standard RGBA8 PNG byte vector.
pub fn encode_png_rgba(image: &RgbaImage) -> QaResult<Vec<u8>> {
    validate_rgba_buffer(image.width, image.height, &image.pixels)?;
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|err| QaError::ImageEncode(err.to_string()))?;
        writer
            .write_image_data(&image.pixels)
            .map_err(|err| QaError::ImageEncode(err.to_string()))?;
    }
    Ok(out)
}
