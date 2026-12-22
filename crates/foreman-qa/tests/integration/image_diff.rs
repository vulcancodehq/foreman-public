use foreman_qa::test_support::{fill_rect, solid_image};
use foreman_qa::{
    BASELINE_MAX_CHANNEL_DIFF, BaselineMatchResult, MAX_CROP_HEIGHT, MAX_DIFFERENCE_REGIONS,
    PixelBox, QaError, RgbaImage, baseline_match, compute_region_ssim, crop_region_png, crop_rgba,
    decode_png_rgba, diff_images, encode_png_rgba, git_blob_sha1, mark_findings,
};

fn pixel(img: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
    let offset = (y as usize * img.width as usize + x as usize) * 4;
    img.pixels[offset..offset + 4].try_into().unwrap()
}

fn push_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in tag.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ if (crc & 1) != 0 { 0xEDB8_8320 } else { 0 };
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn craft_ihdr_bomb_png(width: u32, height: u32) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_png_chunk(&mut out, b"IHDR", &ihdr);
    push_png_chunk(&mut out, b"IEND", &[]);
    out
}

#[test]
fn png_color_types_apng_and_decompression_bomb_handling() {
    let mut img = solid_image(16, 16, [20, 40, 80, 255]);
    fill_rect(
        &mut img,
        PixelBox {
            x: 4,
            y: 4,
            width: 8,
            height: 8,
        },
        [240, 120, 30, 255],
    );
    assert_eq!(
        decode_png_rgba(&encode_png_rgba(&img).unwrap()).unwrap(),
        img
    );

    let mut gray_png = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut gray_png, 2, 1);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()
            .unwrap()
            .write_image_data(&[10, 200])
            .unwrap();
    }
    let gray_dec = decode_png_rgba(&gray_png).unwrap();
    assert_eq!(pixel(&gray_dec, 0, 0), [10, 10, 10, 255]);
    assert_eq!(pixel(&gray_dec, 1, 0), [200, 200, 200, 255]);

    let mut rgb_png = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut rgb_png, 2, 1);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()
            .unwrap()
            .write_image_data(&[1, 2, 3, 4, 5, 6])
            .unwrap();
    }
    let rgb_dec = decode_png_rgba(&rgb_png).unwrap();
    assert_eq!(pixel(&rgb_dec, 0, 0), [1, 2, 3, 255]);
    assert_eq!(pixel(&rgb_dec, 1, 0), [4, 5, 6, 255]);

    let mut idx_png = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut idx_png, 2, 1);
        enc.set_color(png::ColorType::Indexed);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_palette(vec![10, 20, 30, 40, 50, 60]);
        enc.set_trns(vec![128, 255]);
        enc.write_header()
            .unwrap()
            .write_image_data(&[0, 1])
            .unwrap();
    }
    let idx_dec = decode_png_rgba(&idx_png).unwrap();
    assert_eq!(pixel(&idx_dec, 0, 0), [10, 20, 30, 128]);
    assert_eq!(pixel(&idx_dec, 1, 0), [40, 50, 60, 255]);

    let mut rgba16_png = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut rgba16_png, 1, 1);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Sixteen);
        enc.write_header()
            .unwrap()
            .write_image_data(&[0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xFF, 0xFF])
            .unwrap();
    }
    let rgba16_dec = decode_png_rgba(&rgba16_png).unwrap();
    assert_eq!(pixel(&rgba16_dec, 0, 0), [0x12, 0x56, 0x9A, 0xFF]);

    let mut apng = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut apng, 2, 2);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_animated(2, 0).unwrap();
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&[0u8; 16]).unwrap();
        writer.write_image_data(&[255u8; 16]).unwrap();
    }
    assert!(matches!(
        decode_png_rgba(&apng),
        Err(QaError::ImageDecode(_))
    ));

    assert!(matches!(
        decode_png_rgba(&craft_ihdr_bomb_png(20_000, 100)),
        Err(QaError::ImageBomb(_))
    ));
    assert!(matches!(
        decode_png_rgba(&craft_ihdr_bomb_png(5_000, 5_000)),
        Err(QaError::ImageBomb(_))
    ));
}

#[test]
fn parallel_diff_ssim_tile_merging_and_band_fallback() {
    let reference = solid_image(128, 128, [240, 240, 240, 255]);
    let same = diff_images(&reference, &reference, 0).unwrap();
    assert_eq!(same.changed_pixels, 0);
    assert!((same.ssim - 1.0).abs() < 1e-9);
    assert!(same.regions.is_empty());

    let patch = PixelBox {
        x: 16,
        y: 32,
        width: 32,
        height: 16,
    };
    let mut actual = reference.clone();
    fill_rect(&mut actual, patch, [20, 20, 20, 255]);
    let report = diff_images(&reference, &actual, 0).unwrap();
    assert_eq!(report.changed_pixels, 32 * 16);
    assert!(report.ssim < 0.99);
    assert_eq!(report.regions, vec![patch]);

    assert!(matches!(
        compute_region_ssim(
            &reference,
            &actual,
            PixelBox {
                x: 0,
                y: 4,
                width: 16,
                height: 16
            },
            -10
        ),
        Err(QaError::InvalidInput {
            field: "shift_y",
            ..
        })
    ));

    assert!(matches!(
        crop_region_png(
            &reference,
            PixelBox {
                x: 0,
                y: 0,
                width: 16,
                height: MAX_CROP_HEIGHT + 50
            }
        ),
        Err(QaError::InvalidInput {
            field: "crop_box",
            ..
        })
    ));

    let white = solid_image(320, 320, [255, 255, 255, 255]);
    let mut scattered = white.clone();
    for gy in 0..5u32 {
        for gx in 0..5u32 {
            fill_rect(
                &mut scattered,
                PixelBox {
                    x: gx * 64 + 2,
                    y: gy * 64 + 2,
                    width: 4,
                    height: 4,
                },
                [0, 0, 0, 255],
            );
        }
    }
    let banded = diff_images(&white, &scattered, 0).unwrap();
    assert!(!banded.regions.is_empty() && banded.regions.len() <= MAX_DIFFERENCE_REGIONS);
}

#[test]
fn baseline_match_full_image_vertical_shift_subregion_translation_and_ambiguity() {
    let mut base = solid_image(128, 256, [250, 250, 250, 255]);
    for dy in 0..40u32 {
        let tone = (40 + dy * 4) as u8;
        fill_rect(
            &mut base,
            PixelBox {
                x: 20,
                y: 80 + dy,
                width: 88,
                height: 1,
            },
            [tone, 60, 200u8.saturating_sub(tone), 255],
        );
    }

    let mut slight = base.clone();
    fill_rect(
        &mut slight,
        PixelBox {
            x: 20,
            y: 80,
            width: 4,
            height: 4,
        },
        [40 + BASELINE_MAX_CHANNEL_DIFF, 60, 160, 255],
    );
    assert!(matches!(
        baseline_match(&base, &slight, None).unwrap(),
        BaselineMatchResult::Matched { shift_y: 0, .. }
    ));

    let mut shifted = solid_image(128, 256, [250, 250, 250, 255]);
    for dy in 0..40u32 {
        let tone = (40 + dy * 4) as u8;
        fill_rect(
            &mut shifted,
            PixelBox {
                x: 20,
                y: 56 + dy,
                width: 88,
                height: 1,
            },
            [tone, 60, 200u8.saturating_sub(tone), 255],
        );
    }
    assert!(matches!(
        baseline_match(&base, &shifted, None).unwrap(),
        BaselineMatchResult::Matched { shift_y: 24, .. }
    ));
    assert!(matches!(
        baseline_match(
            &base,
            &shifted,
            Some(PixelBox {
                x: 20,
                y: 56,
                width: 88,
                height: 40
            })
        )
        .unwrap(),
        BaselineMatchResult::Matched { shift_y: 24, .. }
    ));

    let mut sub_diff = base.clone();
    fill_rect(
        &mut sub_diff,
        PixelBox {
            x: 40,
            y: 96,
            width: 16,
            height: 16,
        },
        [255, 0, 0, 255],
    );
    let sub_box = PixelBox {
        x: 32,
        y: 80,
        width: 48,
        height: 48,
    };
    match baseline_match(&base, &sub_diff, Some(sub_box)).unwrap() {
        BaselineMatchResult::Different { regions, .. } => {
            assert!(!regions.is_empty());
            assert!(regions.iter().all(|r| r.x >= sub_box.x && r.y >= sub_box.y));
        }
        other => panic!("expected Different with translated regions, got {other:?}"),
    }

    let mut amb_base = solid_image(64, 160, [100, 100, 100, 255]);
    let bar = PixelBox {
        x: 0,
        y: 40,
        width: 64,
        height: 16,
    };
    fill_rect(&mut amb_base, bar, [10, 10, 10, 255]);
    assert!(matches!(
        baseline_match(
            &amb_base,
            &solid_image(64, 160, [100, 100, 100, 255]),
            Some(bar)
        )
        .unwrap(),
        BaselineMatchResult::Ambiguous { .. }
    ));
}

#[test]
fn crop_mark_findings_and_git_blob_sha1_padding_boundaries() {
    let img = solid_image(64, 64, [255, 255, 255, 255]);
    let box_ = PixelBox {
        x: 10,
        y: 12,
        width: 20,
        height: 18,
    };
    let cropped = crop_rgba(&img, box_).unwrap();
    assert_eq!((cropped.width, cropped.height), (20, 18));

    let marked = mark_findings(&img, &[box_]).unwrap();
    assert_eq!(pixel(&marked, 10, 12), [225, 29, 72, 255]);
    assert_eq!(pixel(&marked, 29, 29), [225, 29, 72, 255]);
    assert_eq!(pixel(&marked, 0, 0), [255, 255, 255, 255]);

    // Ground-truth `git hash-object --stdin` vectors including 55/56/63/64-byte SHA-1 block boundaries
    // (`blob 47\0` + 47 = 55, `blob 48\0` + 48 = 56, `blob 55\0` + 55 = 63, `blob 56\0` + 56 = 64).
    assert_eq!(
        git_blob_sha1(b""),
        "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
    );
    assert_eq!(
        git_blob_sha1(b"hello world\n"),
        "3b18e512dba79e4c8300dd08aeb37f8e728b8dad"
    );
    assert_eq!(
        git_blob_sha1(&[b'a'; 47]),
        "5e3bf7e629b4908cce461530c17a64365cb47303"
    );
    assert_eq!(
        git_blob_sha1(&[b'a'; 48]),
        "12d42395b020f44bb7710113b31f688d0ebeda7c"
    );
    assert_eq!(
        git_blob_sha1(&[b'a'; 55]),
        "d1985ddc2983785702b9a90effd5aff2f7cfdca4"
    );
    assert_eq!(
        git_blob_sha1(&[b'a'; 56]),
        "1f973e890f52da1f22fa7e5620a628bc4ee74cb3"
    );
}
