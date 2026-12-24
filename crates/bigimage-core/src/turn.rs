// SPDX-License-Identifier: GPL-3.0-or-later
//! Quarter turns and mirrors without touching the compressed pixels: the
//! composition of orientations, a fast RGBA turn for the screen, and the
//! JPEG save that only rewrites the EXIF orientation.
//!
//! A JPEG re-encode of a large photo takes seconds and loses quality every
//! time. The orientation tag says the same thing in two bytes, and every
//! decode here (and in the desktop's viewers and browsers) applies it.

use std::path::Path;

use image::metadata::Orientation;

use crate::convert::OverwritePolicy;
use crate::{BigImageError, Result, pipeline};

/// Bytes of a JPEG searched for its headers; a file whose first scan starts
/// later is re-encoded instead.
const MAX_HEADERS: u64 = 16 * 1024 * 1024;
/// Largest payload of a JPEG marker segment, its length field excluded.
const MAX_SEGMENT: usize = 65_533;
const EXIF_PREFIX: &[u8] = b"Exif\0\0";
const XMP_PREFIX: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const ORIENTATION_TAG: u16 = 0x0112;

/// `[[a, b], [c, d]]` of `x' = a·x + b·y`, `y' = c·x + d·y` with y downwards.
type Matrix = [[i32; 2]; 2];

const ORIENTATIONS: [(Orientation, Matrix); 8] = [
    (Orientation::NoTransforms, [[1, 0], [0, 1]]),
    (Orientation::Rotate90, [[0, -1], [1, 0]]),
    (Orientation::Rotate180, [[-1, 0], [0, -1]]),
    (Orientation::Rotate270, [[0, 1], [-1, 0]]),
    (Orientation::FlipHorizontal, [[-1, 0], [0, 1]]),
    (Orientation::FlipVertical, [[1, 0], [0, -1]]),
    // Turned first, then mirrored left to right.
    (Orientation::Rotate90FlipH, [[0, 1], [1, 0]]),
    (Orientation::Rotate270FlipH, [[0, -1], [-1, 0]]),
];

fn matrix(orientation: Orientation) -> Matrix {
    ORIENTATIONS
        .iter()
        .find(|(known, _)| *known == orientation)
        .map_or(ORIENTATIONS[0].1, |(_, matrix)| *matrix)
}

/// The single orientation equal to applying `first` and then `second`.
pub fn compose(first: Orientation, second: Orientation) -> Orientation {
    let (f, s) = (matrix(first), matrix(second));
    let cell = |row: usize, column: usize| s[row][0] * f[0][column] + s[row][1] * f[1][column];
    let product = [[cell(0, 0), cell(0, 1)], [cell(1, 0), cell(1, 1)]];
    ORIENTATIONS
        .iter()
        .find(|(_, matrix)| *matrix == product)
        .map_or(Orientation::NoTransforms, |(orientation, _)| *orientation)
}

/// Turn tightly packed RGBA8 pixels; returns them with their new size.
/// `None` when `pixels` is not `width × height × 4` bytes.
///
/// Works in cache-sized tiles on a few threads: a 48-megapixel photo turns
/// in tens of milliseconds, while a pixel-by-pixel walk down the columns of
/// the source misses the cache on nearly every read.
pub fn turn_rgba8(
    pixels: &[u8],
    (width, height): (u32, u32),
    turn: Orientation,
) -> Option<(Vec<u8>, (u32, u32))> {
    const TILE: usize = 64;
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || w.checked_mul(h)?.checked_mul(4)? != pixels.len() {
        return None;
    }
    let m = matrix(turn);
    let (out_w, out_h) = if m[0][0] == 0 { (h, w) } else { (w, h) };
    if turn == Orientation::NoTransforms {
        return Some((pixels.to_vec(), (width, height)));
    }
    let source = pixels.as_chunks::<4>().0;
    // The inverse of an orthogonal matrix is its transpose: the source of
    // output (x, y) is `origin + x·step_x + y·step_y`.
    let (w, h) = (w as isize, h as isize);
    let index = |x: i32, y: i32| x as isize + y as isize * w;
    let step_x = index(m[0][0], m[0][1]);
    let step_y = index(m[1][0], m[1][1]);
    let last = |negative: bool, size: isize| if negative { size - 1 } else { 0 };
    let origin = last(m[0][0] + m[1][0] < 0, w) + last(m[0][1] + m[1][1] < 0, h) * w;

    let mut output = vec![0u8; pixels.len()];
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    // Small images turn faster than threads start.
    let threads = if source.len() < 1_000_000 { 1 } else { threads };
    let band_rows = out_h.div_ceil(threads).next_multiple_of(TILE);
    let turn_band = |first_row: usize, band: &mut [u8]| {
        let band = band.as_chunks_mut::<4>().0;
        let rows = band.len() / out_w;
        for tile_y in (0..rows).step_by(TILE) {
            for tile_x in (0..out_w).step_by(TILE) {
                let columns = TILE.min(out_w - tile_x);
                for row in tile_y..(tile_y + TILE).min(rows) {
                    let mut from =
                        origin + tile_x as isize * step_x + (first_row + row) as isize * step_y;
                    let start = row * out_w + tile_x;
                    for pixel in &mut band[start..start + columns] {
                        *pixel = source[from as usize];
                        from += step_x;
                    }
                }
            }
        }
    };
    if threads == 1 {
        turn_band(0, &mut output);
    } else {
        std::thread::scope(|scope| {
            for (i, band) in output.chunks_mut(band_rows * out_w * 4).enumerate() {
                let turn_band = &turn_band;
                scope.spawn(move || turn_band(i * band_rows, band));
            }
        });
    }
    Some((output, (out_w as u32, out_h as u32)))
}

/// Replace `removed` bytes at `offset` of a file with `bytes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Splice {
    /// Where the change starts, in bytes from the start of the file.
    pub offset: u64,
    /// Bytes of the source left out there.
    pub removed: u64,
    /// Bytes written in their place.
    pub bytes: Vec<u8>,
}

impl Splice {
    /// Most bytes a splice from [`jpeg_turn_in_process`] writes: one segment
    /// with its marker and length.
    pub const MAX_BYTES: usize = MAX_SEGMENT + 4;
}

/// The change that shows the JPEG at `path` with `turn` applied on top of
/// its current orientation. `None` when only a re-encode can do it safely:
/// not a JPEG, an EXIF block that cannot be edited in place, or XMP that
/// repeats the orientation and would contradict it.
///
/// Parses an untrusted file: run it in the isolated codec process.
///
/// # Errors
///
/// An [`image::ImageError`] when `path` cannot be read, is not a regular file
/// or exceeds the decoding limits.
pub fn jpeg_turn_in_process(path: &Path, turn: Orientation) -> image::ImageResult<Option<Splice>> {
    use std::io::Read;
    let (file, _) = pipeline::open_input(path)?;
    let mut head = Vec::new();
    file.take(MAX_HEADERS).read_to_end(&mut head)?;
    Ok(plan(&head, turn))
}

/// Apply `splice` to the JPEG at `path`, replacing it atomically and keeping
/// its permissions.
///
/// # Errors
///
/// - [`BigImageError::Io`]: the file cannot be read or replaced.
/// - [`BigImageError::InvalidInput`]: `splice` does not fit the file.
pub fn apply_splice(path: &Path, splice: &Splice) -> Result<()> {
    use std::io::{Read, Write};
    let (mut file, length) = pipeline::open_input(path).map_err(|error| match error {
        image::ImageError::IoError(error) => BigImageError::Io(error),
        other => BigImageError::InvalidInput(other.to_string()),
    })?;
    let mut source = Vec::with_capacity(length as usize);
    file.read_to_end(&mut source).map_err(BigImageError::Io)?;
    let start = usize::try_from(splice.offset).ok();
    let end = splice.offset.checked_add(splice.removed).and_then(|end| usize::try_from(end).ok());
    let (Some(before), Some(after)) =
        (start.and_then(|start| source.get(..start)), end.and_then(|end| source.get(end..)))
    else {
        return Err(BigImageError::InvalidInput("the edit does not fit the file".to_string()));
    };
    let mut temp = pipeline::output_temp(path, OverwritePolicy::Replace)?;
    for part in [before, &splice.bytes, after] {
        temp.as_file_mut().write_all(part).map_err(BigImageError::Io)?;
    }
    pipeline::publish_temp(temp, path.to_path_buf(), OverwritePolicy::Replace).map(|_| ())
}

/// The marker segments of a JPEG before its first scan: marker, position of
/// the `0xFF` and payload range. `None` when the headers are damaged or cut.
fn segments(jpeg: &[u8]) -> Option<Vec<(u8, usize, std::ops::Range<usize>)>> {
    if !jpeg.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut found = Vec::new();
    let mut at = 2;
    loop {
        let start = at;
        if *jpeg.get(at)? != 0xff {
            return None;
        }
        while *jpeg.get(at)? == 0xff {
            at += 1;
        }
        let marker = jpeg[at];
        at += 1;
        match marker {
            0xda => return Some(found),
            0xd8 | 0xd9 => return None,
            0x01 | 0xd0..=0xd7 => continue,
            _ => {}
        }
        let length = usize::from(u16::from_be_bytes([*jpeg.get(at)?, *jpeg.get(at + 1)?]));
        let payload = at + 2..at.checked_add(length)?;
        jpeg.get(payload.clone())?;
        at = payload.end;
        found.push((marker, start, payload));
    }
}

fn plan(jpeg: &[u8], turn: Orientation) -> Option<Splice> {
    let segments = segments(jpeg)?;
    let app1 = |prefix: &'static [u8]| {
        segments.iter().filter(move |(marker, _, payload)| {
            *marker == 0xe1 && jpeg[payload.clone()].starts_with(prefix)
        })
    };
    let repeats = |payload: &[u8]| {
        let name = b"tiff:Orientation";
        payload.windows(name.len()).any(|window| window == name)
    };
    if app1(XMP_PREFIX).any(|(_, _, payload)| repeats(&jpeg[payload.clone()])) {
        return None;
    }
    let mut exif = app1(EXIF_PREFIX);
    let (splice, wanted) = match (exif.next(), exif.next()) {
        (None, _) => {
            // Right after the JFIF header, which must stay first.
            let at = match segments.first() {
                Some((0xe0, _, payload)) => payload.end,
                _ => 2,
            };
            let bytes = segment(&with_tag(b"MM\0*\0\0\0\x08\0\0\0\0\0\0", turn)?)?;
            (Splice { offset: at as u64, removed: 0, bytes }, turn)
        }
        (Some((_, start, payload)), None) => {
            let tiff_at = payload.start + EXIF_PREFIX.len();
            let tiff = &jpeg[tiff_at..payload.end];
            match Tiff::new(tiff)?.orientation()? {
                Some(value_at) => {
                    let endian = Tiff::new(tiff)?;
                    let current = endian.word(value_at)?;
                    let wanted = compose(orientation_of(current), turn);
                    let bytes = endian.word_bytes(u16::from(wanted.to_exif())).to_vec();
                    (Splice { offset: (tiff_at + value_at) as u64, removed: 2, bytes }, wanted)
                }
                None => {
                    let bytes = segment(&with_tag(tiff, turn)?)?;
                    let removed = (payload.end - start) as u64;
                    (Splice { offset: *start as u64, removed, bytes }, turn)
                }
            }
        }
        (Some(_), Some(_)) => return None,
    };
    // The decoder has the last word on what the edited headers say.
    let (at, removed) = (splice.offset as usize, splice.removed as usize);
    let edited = [&jpeg[..at], &splice.bytes, &jpeg[at + removed..]].concat();
    let seen = image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(edited))
        .and_then(|mut decoder| image::ImageDecoder::orientation(&mut decoder));
    seen.is_ok_and(|seen| seen == wanted).then_some(splice)
}

/// A tag outside 1..=8 means nothing: decoders show the pixels as stored.
fn orientation_of(value: u16) -> Orientation {
    u8::try_from(value).ok().and_then(Orientation::from_exif).unwrap_or(Orientation::NoTransforms)
}

/// An `APP1` segment holding `tiff`.
fn segment(tiff: &[u8]) -> Option<Vec<u8>> {
    let length = EXIF_PREFIX.len() + tiff.len();
    if length > MAX_SEGMENT {
        return None;
    }
    let length = u16::try_from(length + 2).ok()?.to_be_bytes();
    Some([&[0xff, 0xe1][..], &length, EXIF_PREFIX, tiff].concat())
}

struct Tiff<'a> {
    data: &'a [u8],
    little: bool,
}

impl<'a> Tiff<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        let little = match data.get(..4)? {
            b"II*\0" => true,
            b"MM\0*" => false,
            _ => return None,
        };
        Some(Self { data, little })
    }

    fn word(&self, at: usize) -> Option<u16> {
        let bytes: [u8; 2] = self.data.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.little { u16::from_le_bytes(bytes) } else { u16::from_be_bytes(bytes) })
    }

    fn word_bytes(&self, value: u16) -> [u8; 2] {
        if self.little { value.to_le_bytes() } else { value.to_be_bytes() }
    }

    fn long_bytes(&self, value: u32) -> [u8; 4] {
        if self.little { value.to_le_bytes() } else { value.to_be_bytes() }
    }

    /// Offset of the first IFD and its entry count, checked to lie inside.
    fn ifd0(&self) -> Option<(usize, usize)> {
        let bytes: [u8; 4] = self.data.get(4..8)?.try_into().ok()?;
        let at = if self.little { u32::from_le_bytes(bytes) } else { u32::from_be_bytes(bytes) };
        let at = usize::try_from(at).ok()?;
        let count = usize::from(self.word(at)?);
        // Entries, then the link to the next IFD.
        self.data.get(at..at.checked_add(2 + count * 12 + 4)?)?;
        Some((at, count))
    }

    /// Where the orientation value is stored, `Some(None)` when the block
    /// has none, `None` when it cannot be edited (damaged, repeated or of an
    /// unexpected type).
    #[expect(clippy::option_option, reason = "damaged and absent are different answers")]
    fn orientation(&self) -> Option<Option<usize>> {
        let (ifd, count) = self.ifd0()?;
        let mut found = None;
        for entry in (0..count).map(|i| ifd + 2 + i * 12) {
            if self.word(entry)? != ORIENTATION_TAG {
                continue;
            }
            let one_short = [self.word_bytes(3).as_slice(), &self.long_bytes(1)].concat();
            if found.is_some() || self.data.get(entry + 2..entry + 8)? != one_short {
                return None;
            }
            found = Some(entry + 8);
        }
        Some(found)
    }
}

/// `tiff` with an orientation entry. The first IFD is written again at the
/// end with the entry added, so every offset in the block stays valid.
fn with_tag(tiff: &[u8], orientation: Orientation) -> Option<Vec<u8>> {
    let block = Tiff::new(tiff)?;
    let (ifd, count) = block.ifd0()?;
    let entries = &tiff[ifd + 2..ifd + 2 + count * 12];
    let next = &tiff[ifd + 2 + count * 12..][..4];
    // Entries are sorted by tag.
    let position = (0..count)
        .find(|i| block.word(ifd + 2 + i * 12).is_some_and(|tag| tag > ORIENTATION_TAG))
        .unwrap_or(count);
    let mut out = tiff.to_vec();
    out.resize(tiff.len().next_multiple_of(2), 0);
    let moved = block.long_bytes(u32::try_from(out.len()).ok()?);
    out[4..8].copy_from_slice(&moved);
    out.extend(block.word_bytes(u16::try_from(count + 1).ok()?));
    out.extend(&entries[..position * 12]);
    out.extend(block.word_bytes(ORIENTATION_TAG));
    out.extend(block.word_bytes(3));
    out.extend(block.long_bytes(1));
    out.extend(block.word_bytes(u16::from(orientation.to_exif())));
    out.extend([0, 0]);
    out.extend(&entries[position * 12..]);
    out.extend(next);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, RgbImage, RgbaImage};

    fn all() -> impl Iterator<Item = Orientation> {
        ORIENTATIONS.iter().map(|(orientation, _)| *orientation)
    }

    fn turned(image: &DynamicImage, turn: Orientation) -> DynamicImage {
        let mut image = image.clone();
        image.apply_orientation(turn);
        image
    }

    fn sample(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgba8(RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([x as u8, y as u8, (x / 256) as u8 ^ (y / 256) as u8, 255])
        }))
    }

    #[test]
    fn composition_matches_turning_twice() {
        let image = sample(3, 2);
        for first in all() {
            for second in all() {
                assert_eq!(
                    turned(&image, compose(first, second)),
                    turned(&turned(&image, first), second),
                    "{first:?} then {second:?}"
                );
            }
        }
    }

    /// Sizes around the tile edge, one row, one column, and one large enough
    /// for several threads.
    #[test]
    fn fast_turn_matches_the_image_crate() {
        for (w, h) in [(1, 1), (1, 9), (9, 1), (64, 65), (131, 70), (1301, 807)] {
            let image = sample(w, h);
            for turn in all() {
                let (pixels, size) = turn_rgba8(image.as_bytes(), (w, h), turn).unwrap();
                let expected = turned(&image, turn);
                assert_eq!(size, (expected.width(), expected.height()));
                assert!(pixels == expected.as_bytes(), "{w}x{h} {turn:?}");
            }
        }
        assert!(turn_rgba8(&[0; 7], (1, 2), Orientation::Rotate90).is_none());
        assert!(turn_rgba8(&[], (0, 0), Orientation::Rotate90).is_none());
    }

    /// A 16x8 JPEG without EXIF, with a JFIF header.
    fn plain_jpeg() -> Vec<u8> {
        let image = RgbImage::from_fn(16, 8, |x, y| image::Rgb([x as u8 * 15, y as u8 * 30, 90]));
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Jpeg).unwrap();
        out.into_inner()
    }

    fn with_segments(payloads: &[Vec<u8>]) -> Vec<u8> {
        let mut jpeg = plain_jpeg();
        let mut extra = Vec::new();
        for payload in payloads {
            extra.extend([0xff, 0xe1]);
            extra.extend(u16::try_from(payload.len() + 2).unwrap().to_be_bytes());
            extra.extend(payload);
        }
        jpeg.splice(2..2, extra);
        jpeg
    }

    /// `Make` (0x010f, stored after the IFD) and `ResolutionUnit` (0x0128),
    /// with `orientation` between them when given.
    fn tiff(little: bool, orientation: Option<u16>) -> Vec<u8> {
        let word = |v: u16| if little { v.to_le_bytes() } else { v.to_be_bytes() };
        let long = |v: u32| if little { v.to_le_bytes() } else { v.to_be_bytes() };
        let count = 2 + u16::from(orientation.is_some());
        let make_at = 8 + 2 + u32::from(count) * 12 + 4;
        let mut out = if little { b"II*\0".to_vec() } else { b"MM\0*".to_vec() };
        out.extend(long(8));
        out.extend(word(count));
        out.extend([&word(0x010f)[..], &word(2), &long(7), &long(make_at)].concat());
        if let Some(value) = orientation {
            out.extend([&word(0x0112)[..], &word(3), &long(1), &word(value), &[0, 0]].concat());
        }
        out.extend([&word(0x0128)[..], &word(3), &long(1), &word(2), &[0, 0]].concat());
        out.extend(long(0));
        out.extend(b"Camera\0");
        out
    }

    fn exif(tiff: &[u8]) -> Vec<u8> {
        [EXIF_PREFIX, tiff].concat()
    }

    fn turn_file(jpeg: &[u8], turn: Orientation) -> Option<Vec<u8>> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.jpg");
        std::fs::write(&path, jpeg).unwrap();
        let splice = jpeg_turn_in_process(&path, turn).unwrap()?;
        assert!(splice.bytes.len() <= Splice::MAX_BYTES);
        apply_splice(&path, &splice).unwrap();
        Some(std::fs::read(&path).unwrap())
    }

    fn decode(jpeg: &[u8]) -> DynamicImage {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.jpg");
        std::fs::write(&path, jpeg).unwrap();
        pipeline::decode_local(&path).unwrap().0
    }

    /// Every turn on every kind of EXIF shows exactly the turned pixels, the
    /// other fields survive and four turns in a row come back.
    #[test]
    fn jpeg_turn_changes_the_orientation_and_no_pixel() {
        let mut sources = vec![("no EXIF", plain_jpeg())];
        for little in [true, false] {
            sources.push(("no tag", with_segments(&[exif(&tiff(little, None))])));
            for value in [0, 1, 3, 6, 7, 8, 9] {
                sources.push(("tag", with_segments(&[exif(&tiff(little, Some(value)))])));
            }
        }
        for (name, source) in &sources {
            let before = decode(source);
            for turn in all() {
                let after = turn_file(source, turn).unwrap_or_else(|| panic!("{name} {turn:?}"));
                assert!(decode(&after) == turned(&before, turn), "{name} {turn:?}");
                if *name != "no EXIF" {
                    let fields = exif::Reader::new()
                        .read_from_container(&mut std::io::Cursor::new(&after))
                        .unwrap();
                    let make = fields.get_field(exif::Tag::Make, exif::In::PRIMARY).unwrap();
                    assert!(make.display_value().to_string().contains("Camera"), "{name}");
                    assert!(
                        fields.get_field(exif::Tag::ResolutionUnit, exif::In::PRIMARY).is_some()
                    );
                }
            }
            let mut again = source.clone();
            for _ in 0..4 {
                again = turn_file(&again, Orientation::Rotate90).unwrap();
            }
            assert!(decode(&again) == before, "{name}");
        }
    }

    #[test]
    fn jpeg_turn_leaves_doubtful_files_to_a_reencode() {
        let xmp = |text: &str| [XMP_PREFIX, text.as_bytes()].concat();
        let block = exif(&tiff(true, Some(1)));
        let mut long_type = tiff(true, Some(1));
        long_type[24] = 4;
        let mut far_ifd = tiff(true, Some(1));
        far_ifd[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        for (name, jpeg) in [
            ("png", b"\x89PNG\r\n\x1a\n".to_vec()),
            ("empty", Vec::new()),
            ("cut", plain_jpeg()[..30].to_vec()),
            ("two EXIF blocks", with_segments(&[block.clone(), block.clone()])),
            ("XMP orientation", with_segments(&[xmp("<x tiff:Orientation=\"1\"/>")])),
            ("LONG orientation", with_segments(&[exif(&long_type)])),
            ("IFD outside", with_segments(&[exif(&far_ifd)])),
            ("not TIFF", with_segments(&[exif(b"garbage!")])),
        ] {
            assert_eq!(plan(&jpeg, Orientation::Rotate90), None, "{name}");
        }
        // XMP that says nothing about the orientation is no obstacle.
        let harmless = with_segments(&[xmp("<x dc:title=\"a\"/>"), block.clone()]);
        assert!(plan(&harmless, Orientation::Rotate90).is_some());
        // Damaged headers never panic.
        let full = with_segments(&[block]);
        for at in 0..full.len().min(400) {
            let mut broken = full.clone();
            broken[at] ^= 0xff;
            let _ = plan(&broken, Orientation::Rotate90);
            let _ = plan(&full[..at], Orientation::Rotate90);
        }
    }

    #[test]
    fn splice_outside_the_file_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.jpg");
        std::fs::write(&path, b"abc").unwrap();
        for (offset, removed) in [(4, 0), (2, 2), (u64::MAX, 1)] {
            let splice = Splice { offset, removed, bytes: vec![1] };
            assert!(apply_splice(&path, &splice).is_err());
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"abc");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
