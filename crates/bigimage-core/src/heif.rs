// SPDX-License-Identifier: GPL-3.0-or-later
//! HEIC/HEIF input (iPhone photos). Read-only: the format is never a
//! conversion target. The codec itself is the system's libheif, reached
//! through `bigimage-heif`.
use std::io::{Cursor, Read};
use std::path::Path;

use bigimage_heif::{HeifError, HeifFile, Picture, Profile, Samples};
use image::error::{ImageFormatHint, UnsupportedError, UnsupportedErrorKind};
use image::{ColorType, DynamicImage, ImageBuffer, ImageError, ImageResult};

use crate::Format;

/// Largest HEIC loaded; it is read whole. Phone photos take a few MiB.
const MAX_FILE: u64 = 256 * 1024 * 1024;

/// Whether `head`, the start of a file, is an `ftyp` box naming one of the
/// HEVC brands of ISO/IEC 23008-12, as major or as compatible brand.
pub(crate) fn is_heif(head: &[u8]) -> bool {
    const BRANDS: [&[u8; 4]; 8] =
        [b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs"];
    if head.get(4..8) != Some(b"ftyp") {
        return false;
    }
    let size = head.first_chunk::<4>().map_or(0, |size| u32::from_be_bytes(*size) as usize);
    let body = &head[8..size.clamp(8, head.len())];
    // major_brand(4) minor_version(4) compatible_brands(4 each)
    let compatible = body.get(8..).unwrap_or_default().as_chunks::<4>().0.iter();
    body.first_chunk::<4>().into_iter().chain(compatible).any(|brand| BRANDS.contains(&brand))
}

fn hint() -> ImageFormatHint {
    ImageFormatHint::Name("HEIC".to_owned())
}

fn heif_error(error: HeifError) -> ImageError {
    match error {
        HeifError::Unavailable(_) => {
            ImageError::Unsupported(UnsupportedError::from_format_and_kind(
                hint(),
                UnsupportedErrorKind::GenericFeature(error.to_string()),
            ))
        }
        HeifError::Refused(_) => {
            ImageError::Decoding(image::error::DecodingError::new(hint(), error))
        }
    }
}

/// The bytes of `input` when it is a HEIC file, `None` for any other format.
/// Header and pixels are then read from the same open descriptor.
pub(crate) fn read(input: &Path) -> ImageResult<Option<Vec<u8>>> {
    let (mut file, length) = crate::pipeline::open_input(input)?;
    let mut data = Vec::new();
    file.by_ref().take(crate::pipeline::HEAD).read_to_end(&mut data)?;
    if crate::pipeline::detect(&data, input) != Some(Format::Heic) {
        return Ok(None);
    }
    if length > MAX_FILE {
        return Err(crate::pipeline::limit_error());
    }
    file.take(MAX_FILE).read_to_end(&mut data)?;
    Ok(Some(data))
}

/// Refuse a picture over the shared limits before anything is decoded.
fn open(data: &[u8]) -> ImageResult<HeifFile<'_>> {
    let file = HeifFile::open(data).map_err(heif_error)?;
    let (w, h) = file.dimensions();
    if !crate::within_limits(w, h, color_type(&file).bytes_per_pixel()) {
        return Err(crate::pipeline::limit_error());
    }
    Ok(file)
}

fn color_type(file: &HeifFile<'_>) -> ColorType {
    match (file.is_deep(), file.has_alpha()) {
        (false, false) => ColorType::Rgb8,
        (false, true) => ColorType::Rgba8,
        (true, false) => ColorType::Rgb16,
        (true, true) => ColorType::Rgba16,
    }
}

/// Displayed size and pixel layout, without decoding.
pub(crate) fn describe(data: &[u8]) -> ImageResult<((u32, u32), ColorType)> {
    let file = open(data)?;
    Ok((file.dimensions(), color_type(&file)))
}

/// Upright pixels in the source colour space and the profile describing them.
pub(crate) fn decode(data: &[u8]) -> ImageResult<(DynamicImage, Option<Vec<u8>>)> {
    let file = open(data)?;
    let icc = file.profile(crate::metadata::MAX_RESAVE_BLOB).and_then(icc_of);
    let Picture { width: w, height: h, alpha, samples } = file.decode().map_err(heif_error)?;
    let image = match (samples, alpha) {
        (Samples::Eight(data), false) => {
            ImageBuffer::from_raw(w, h, data).map(DynamicImage::ImageRgb8)
        }
        (Samples::Eight(data), true) => {
            ImageBuffer::from_raw(w, h, data).map(DynamicImage::ImageRgba8)
        }
        (Samples::Sixteen(data), false) => {
            ImageBuffer::from_raw(w, h, data).map(DynamicImage::ImageRgb16)
        }
        (Samples::Sixteen(data), true) => {
            ImageBuffer::from_raw(w, h, data).map(DynamicImage::ImageRgba16)
        }
    };
    Ok((image.ok_or_else(crate::pipeline::limit_error)?, icc))
}

/// ICC bytes for `profile`. Phones that embed no ICC mark Display P3 with
/// code points (primaries 12, transfer sRGB 13); other code points are taken
/// as sRGB, like the untagged images of every other format.
fn icc_of(profile: Profile) -> Option<Vec<u8>> {
    match profile {
        Profile::Icc(icc) => Some(icc),
        Profile::Cicp { primaries: 12, transfer: 13 } => {
            moxcms::ColorProfile::new_display_p3().encode().ok()
        }
        Profile::Cicp { .. } => None,
    }
}

/// Whether the file holds an image sequence, whose other frames a static
/// edit would drop.
pub(crate) fn is_sequence(data: &[u8]) -> std::io::Result<bool> {
    crate::content::is_avif_sequence(&mut Cursor::new(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let size = 16 + 4 * compatible.len() as u32;
        let mut out = [&size.to_be_bytes()[..], b"ftyp", major, &[0; 4]].concat();
        compatible.iter().for_each(|brand| out.extend_from_slice(*brand));
        out
    }

    #[test]
    fn hevc_brands_name_heic_and_avif_ones_do_not() {
        assert!(is_heif(&ftyp(b"heic", &[b"mif1", b"heic"])));
        assert!(is_heif(&ftyp(b"mif1", &[b"miaf", b"heix"])));
        assert!(!is_heif(&ftyp(b"avif", &[b"mif1", b"miaf"])));
        assert!(!is_heif(&ftyp(b"isom", &[b"mp42"])));
        assert!(!is_heif(b""));
        assert!(!is_heif(b"\0\0\0\0ftyp"));
        // A brand past the end of the box is other data.
        let mut short = ftyp(b"mif1", &[]);
        short.extend_from_slice(b"heic");
        assert!(!is_heif(&short));
    }
}
