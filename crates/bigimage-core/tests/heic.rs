// SPDX-License-Identifier: GPL-3.0-or-later
//! HEIC input through the system libheif. Where it or its HEVC decoder is
//! missing the tests are skipped, unless `BIGIRIS_REQUIRE_HEIC` is set, as in
//! CI. The fixtures are synthetic 64×48 quadrants, red and green
//! over blue and white, written by libheif's `heif-enc`:
//! `heic-turned` from a JPEG with EXIF orientation 6, `heic-alpha` with a
//! vertical alpha ramp, `heic-10bit`, `heic-p3-nclx` tagged Display P3 by code
//! points only, `heic-sequence` with two frames, and `heic-tiles`, a 256×128
//! gradient cut in 64 px tiles as iPhones do.

use std::path::{Path, PathBuf};

use bigimage_core::{
    BigImageError, ConvertOutcome, EncodeOptions, Format, OverwritePolicy, Rotation, content,
    image_dimensions, open_image, open_image_for_resave, sniff_format,
};
use image::{ColorType, DynamicImage, GenericImageView};

const RED: [u8; 3] = [200, 30, 30];
const GREEN: [u8; 3] = [30, 180, 30];
const BLUE: [u8; 3] = [30, 30, 200];
const WHITE: [u8; 3] = [230, 230, 230];

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// Whether this system decodes HEIC; decided on the plainest fixture.
fn decoder_available() -> bool {
    let probe = open_image(fixture("heic-turned.heic"));
    if let Err(error) = &probe {
        assert!(std::env::var_os("BIGIRIS_REQUIRE_HEIC").is_none(), "no HEIC decoder: {error}");
        eprintln!("skipping: no HEIC decoder: {error}");
    }
    probe.is_ok()
}

/// Copy into `dir` under `name`, so outputs land there.
fn copy(dir: &Path, fixture_name: &str, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::copy(fixture(fixture_name), &path).expect("copy the fixture");
    path
}

fn written(outcome: ConvertOutcome) -> PathBuf {
    match outcome {
        ConvertOutcome::Written { output } => output,
        other => panic!("nothing written: {other:?}"),
    }
}

/// Colours at the centre of the quadrants, in reading order.
fn assert_quadrants(image: &DynamicImage, expected: [[u8; 3]; 4], tolerance: u8) {
    let rgb = image.to_rgb8();
    let (w, h) = rgb.dimensions();
    let spots = [(w / 4, h / 4), (w * 3 / 4, h / 4), (w / 4, h * 3 / 4), (w * 3 / 4, h * 3 / 4)];
    for ((x, y), expected) in spots.into_iter().zip(expected) {
        let pixel = rgb.get_pixel(x, y).0;
        assert!(
            pixel.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= tolerance),
            "{pixel:?} at {x},{y}, expected {expected:?}"
        );
    }
}

#[test]
fn turned_photo_opens_upright_once() {
    if !decoder_available() {
        return;
    }
    let path = fixture("heic-turned.heic");
    assert_eq!(sniff_format(&path), Some(Format::Heic));
    assert_eq!(image_dimensions(&path).unwrap(), (48, 64));
    let image = open_image(&path).unwrap();
    assert_eq!(image.dimensions(), (48, 64));
    assert_eq!(image.color(), ColorType::Rgb8);
    // A quarter turn clockwise of red, green / blue, white.
    assert_quadrants(&image, [BLUE, RED, WHITE, GREEN], 8);
}

#[test]
fn content_decides_not_the_name() {
    if !decoder_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let disguised = copy(dir.path(), "heic-turned.heic", "photo.jpg");
    assert_eq!(sniff_format(&disguised), Some(Format::Heic));
    assert_eq!(open_image(&disguised).unwrap().dimensions(), (48, 64));

    // iPhones export JPEGs named .HEIC through some apps.
    let jpeg = dir.path().join("photo.heic");
    image::RgbImage::new(5, 4).save_with_format(&jpeg, image::ImageFormat::Jpeg).unwrap();
    assert_eq!(sniff_format(&jpeg), Some(Format::Jpeg));
    assert_eq!(open_image(&jpeg).unwrap().dimensions(), (5, 4));
}

#[test]
fn alpha_and_deep_samples_are_kept() {
    if !decoder_available() {
        return;
    }
    let alpha = open_image(fixture("heic-alpha.heic")).unwrap();
    assert_eq!(alpha.color(), ColorType::Rgba8);
    let rgba = alpha.to_rgba8();
    assert!(rgba.get_pixel(32, 2).0[3] < 40 && rgba.get_pixel(32, 45).0[3] > 215);

    let deep = open_image(fixture("heic-10bit.heic")).unwrap();
    assert_eq!(deep.color(), ColorType::Rgb16);
    assert_quadrants(&deep, [RED, GREEN, BLUE, WHITE], 8);
}

/// Display P3 red is more saturated than the same numbers in sRGB.
#[test]
fn display_p3_code_points_are_converted() {
    if !decoder_available() {
        return;
    }
    let shown = open_image(fixture("heic-p3-nclx.heic")).unwrap().to_rgb8();
    let (raw, source) = open_image_for_resave(fixture("heic-p3-nclx.heic")).unwrap();
    assert!(source.icc.is_some(), "a copy must embed the profile of its pixels");
    let (raw, shown) = (raw.to_rgb8().get_pixel(16, 12).0, shown.get_pixel(16, 12).0);
    assert!(raw[0].abs_diff(RED[0]) <= 8, "{raw:?}");
    assert!(shown[0] > raw[0] + 8, "{raw:?} shown as {shown:?}");
}

#[test]
fn converting_and_rotating_write_other_formats() {
    if !decoder_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = copy(dir.path(), "heic-turned.heic", "IMG_1.HEIC");
    let options = EncodeOptions::default();
    let png = written(
        bigimage_core::convert_file(&source, Format::Png, &options, OverwritePolicy::Skip).unwrap(),
    );
    assert_eq!(png, dir.path().join("IMG_1.png"));
    assert_quadrants(&open_image(&png).unwrap(), [BLUE, RED, WHITE, GREEN], 8);

    // No target: a read-only format becomes JPEG.
    assert_eq!(bigimage_core::default_target(&source), Some(Format::Jpeg));
    let turned = written(
        bigimage_core::rotate_file(&source, Rotation::Deg90, None, OverwritePolicy::Skip).unwrap(),
    );
    assert_eq!(turned.extension().unwrap(), "jpg");
    assert_eq!(sniff_format(&turned), Some(Format::Jpeg));
    assert_eq!(image_dimensions(&turned).unwrap(), (64, 48));

    let refused = bigimage_core::save_image(
        DynamicImage::new_rgb8(4, 4),
        dir.path().join("out.heic"),
        Format::Heic,
        &options,
        OverwritePolicy::Replace,
    );
    assert!(matches!(refused, Err(BigImageError::Encode { .. })), "{refused:?}");
    assert!(!dir.path().join("out.heic").exists());
}

#[test]
fn saved_copy_keeps_exif_upright() {
    if !decoder_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = fixture("heic-turned.heic");
    let (image, metadata) = open_image_for_resave(&source).unwrap();
    assert!(metadata.exif.is_some() && !metadata.exif_unreadable);
    let copy = dir.path().join("copy.jpg");
    bigimage_core::save_image_preserving_metadata(
        image,
        &copy,
        Format::Jpeg,
        &EncodeOptions::default(),
        OverwritePolicy::Skip,
        &metadata,
    )
    .unwrap();
    let kept = bigimage_core::metadata::read(&copy).unwrap();
    assert!(kept.tags.iter().any(|(name, value)| name == "Make" && value == "BigIris"));
    assert_eq!(kept.orientation, Some(1));
    assert_quadrants(&open_image(&copy).unwrap(), [BLUE, RED, WHITE, GREEN], 8);
}

#[test]
fn sequences_are_not_edited_as_stills() {
    assert!(content::ensure_static(&fixture("heic-turned.heic")).is_ok());
    let refused = content::ensure_static(&fixture("heic-sequence.heic"));
    assert!(refused.is_err(), "the other frames would be lost");
}

/// A photo cut short (a download that stopped) is an error, never a picture
/// with its missing tiles filled in: the original could be deleted after it.
#[test]
fn photo_with_missing_tiles_is_refused() {
    if !decoder_available() {
        return;
    }
    let whole = fixture("heic-tiles.heic");
    assert_eq!(open_image(&whole).unwrap().dimensions(), (256, 128));
    let dir = tempfile::tempdir().unwrap();
    let cut = dir.path().join("cut.heic");
    let bytes = std::fs::read(&whole).unwrap();
    std::fs::write(&cut, &bytes[..bytes.len() * 2 / 3]).unwrap();
    assert!(open_image(&cut).is_err());
    let options = EncodeOptions::default();
    let result = bigimage_core::convert_file(&cut, Format::Jpeg, &options, OverwritePolicy::Skip);
    assert!(result.is_err(), "{result:?}");
    assert!(!dir.path().join("cut.jpg").exists());
}

/// Damaged files are refused with an error, whatever byte is hit.
#[test]
fn damaged_files_never_panic() {
    if !decoder_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let good = std::fs::read(fixture("heic-turned.heic")).unwrap();
    let path = dir.path().join("damaged.heic");
    for cut in [0, 1, 11, 40, 200, good.len() / 2, good.len() - 1] {
        std::fs::write(&path, &good[..cut]).unwrap();
        let _ = open_image(&path);
        let _ = image_dimensions(&path);
        let _ = content::ensure_static(&path);
    }
    for at in (0..good.len()).step_by(7) {
        let mut bad = good.clone();
        bad[at] ^= 0xff;
        std::fs::write(&path, &bad).unwrap();
        let _ = open_image(&path);
    }
    std::fs::write(&path, b"not an image at all").unwrap();
    assert!(open_image(&path).is_err());
}
