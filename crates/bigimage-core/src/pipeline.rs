// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared primitives used by every single-file transform pipeline
//! (convert / resize / rotate / flip / crop). Extracted here so the op
//! modules stay focused on the transform itself and pick up the same
//! decode, naming, and fail-safe encoding semantics for free.

use std::path::{Path, PathBuf};

use image::{DynamicImage, ImageReader};

use crate::convert::OverwritePolicy;
use crate::encode::EncodeOptions;
use crate::{BigImageError, Format, Result};

/// Resource bounds shared by the viewer and all transforms. Decoder scratch
/// allocations are best-effort; the decoded buffer is checked explicitly.
const MAX_INPUT_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_PIXELS: u64 = 256 * 1024 * 1024;
pub(crate) const MAX_BUFFER_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) fn limit_error() -> image::ImageError {
    image::ImageError::Limits(image::error::LimitError::from_kind(
        image::error::LimitErrorKind::InsufficientMemory,
    ))
}

/// Reject oversized transformed buffers before allocating them.
pub(crate) fn check_dimensions(w: u32, h: u32, bytes_per_pixel: u8) -> Result<()> {
    let pixels = u64::from(w) * u64::from(h);
    if w == 0
        || h == 0
        || pixels > MAX_PIXELS
        || pixels.saturating_mul(u64::from(bytes_per_pixel)) > MAX_BUFFER_BYTES
    {
        return Err(BigImageError::InvalidInput(format!(
            "dimensions {w}×{h} exceed the processing limits"
        )));
    }
    Ok(())
}

/// Open a regular file within [`MAX_INPUT_BYTES`]; also its size.
pub(crate) fn open_input(input: &Path) -> image::ImageResult<(std::fs::File, u64)> {
    // Refuse special files before open, so accidental FIFO input does not block.
    let meta = std::fs::metadata(input)?;
    if !meta.is_file() || meta.len() > MAX_INPUT_BYTES {
        return Err(limit_error());
    }
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(input)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_INPUT_BYTES {
        return Err(limit_error());
    }
    Ok((file, metadata.len()))
}

/// Reader for every format but HEIC, which `image` does not know: callers
/// ask [`crate::heif::read`] first.
pub(crate) fn bounded_reader(
    input: &Path,
) -> image::ImageResult<ImageReader<std::io::BufReader<std::fs::File>>> {
    let (file, _) = open_input(input)?;
    let mut reader = ImageReader::new(std::io::BufReader::new(file)).with_guessed_format()?;
    if reader.format().is_none()
        && let Some(format) = input.extension().and_then(image::ImageFormat::from_extension)
    {
        reader.set_format(format);
    }
    if reader.format() == Some(image::ImageFormat::Avif) {
        use std::io::{Seek, SeekFrom};
        let mut data = reader.into_inner();
        crate::container_bounds::inspect(&mut data)?;
        data.seek(SeekFrom::Start(0))?;
        reader = ImageReader::with_format(data, image::ImageFormat::Avif);
    }
    if reader.format() == Some(image::ImageFormat::OpenExr) {
        use std::io::{Seek, SeekFrom};
        let mut data = reader.into_inner();
        check_exr_layers(&mut data)?;
        data.seek(SeekFrom::Start(0))?;
        reader = ImageReader::with_format(data, image::ImageFormat::OpenExr);
    }
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_BUFFER_BYTES);
    reader.limits(limits);
    Ok(reader)
}

/// The OpenEXR decoder applies the limits to the display window but decodes
/// the data window, which a header may declare far larger. The data window
/// sizes the chunk table and one block (every channel) sizes each buffer
/// exr allocates before reading it, so both are bounded up front.
fn check_exr_layers(data: &mut impl std::io::Read) -> image::ImageResult<()> {
    let meta = exr::meta::MetaData::read_from_buffered(data, false).map_err(|error| {
        image::ImageError::Decoding(image::error::DecodingError::new(
            image::ImageFormat::OpenExr.into(),
            error,
        ))
    })?;
    for header in &meta.headers {
        let pixels = (header.layer_size.x() as u64).saturating_mul(header.layer_size.y() as u64);
        // Computed here: exr's own `max_block_byte_size` overflows on huge tiles.
        let block = header.max_block_pixel_size();
        let block_bytes = (block.x() as u64)
            .saturating_mul(block.y() as u64)
            .saturating_mul(header.channels.bytes_per_pixel as u64);
        if pixels > MAX_PIXELS || block_bytes > MAX_BUFFER_BYTES {
            return Err(limit_error());
        }
    }
    Ok(())
}

pub(crate) fn bounded_dimensions(input: &Path) -> image::ImageResult<(u32, u32)> {
    use image::ImageDecoder;
    if let Some(data) = crate::heif::read(input)? {
        return crate::heif::describe(&data).map(|(size, _)| size);
    }
    let decoder = bounded_reader(input)?.into_decoder()?;
    let (w, h) = decoder.dimensions();
    if w == 0
        || h == 0
        || u64::from(w) * u64::from(h) > MAX_PIXELS
        || decoder.total_bytes() > MAX_BUFFER_BYTES
    {
        return Err(limit_error());
    }
    Ok((w, h))
}

/// Decode using the same open descriptor for header and pixel data.
pub(crate) fn decode_image(input: &Path) -> image::ImageResult<(DynamicImage, Option<Format>)> {
    if let Some(backend) = crate::backend::configured() {
        return (backend.decode)(input);
    }
    decode_local(input)
}

pub(crate) fn decode_local(input: &Path) -> image::ImageResult<(DynamicImage, Option<Format>)> {
    decode_local_with(input, true).map(|(image, format, _)| (image, format))
}

/// Decode upright pixels. With `normalize`, ICC-tagged pixels are converted
/// to sRGB and no metadata is returned; without it, pixels stay in the
/// source colour space and the raw EXIF/ICC blobs are returned so an
/// in-place save can re-attach them.
pub(crate) fn decode_local_with(
    input: &Path,
    normalize: bool,
) -> image::ImageResult<(DynamicImage, Option<Format>, crate::metadata::SourceMetadata)> {
    use image::ImageDecoder;
    if let Some(data) = crate::heif::read(input)? {
        // libheif applied the rotation; EXIF repeats it and must not turn the
        // pixels again.
        let (image, icc) = crate::heif::decode(&data)?;
        let (exif, exif_unreadable) = match normalize {
            true => (None, false),
            false => item_exif(&mut std::io::Cursor::new(&data)),
        };
        return Ok(finish(image, Format::Heic, normalize, icc, exif, exif_unreadable));
    }
    let mut reader = bounded_reader(input)?;
    let format = reader.format().and_then(Format::from_image_format);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_BUFFER_BYTES);
    if format == Some(Format::Gif) {
        use std::io::{Seek, SeekFrom};
        let mut data = reader.into_inner();
        crate::content::inspect_gif(&mut data)?;
        data.seek(SeekFrom::Start(0))?;
        reader = ImageReader::with_format(data, image::ImageFormat::Gif);
        reader.limits(limits.clone());
    }
    let mut avif_transform = crate::container_bounds::ItemTransform::default();
    let mut avif_exif = None;
    let mut exif_unreadable = false;
    if format == Some(Format::Avif) {
        use std::io::{Seek, SeekFrom};
        let mut data = reader.into_inner();
        avif_transform = crate::container_bounds::primary_item_transform(&mut data)?;
        if !normalize {
            // The AVIF decoder does not expose EXIF; the container reader does.
            data.seek(SeekFrom::Start(0))?;
            (avif_exif, exif_unreadable) = item_exif(&mut data);
        }
        data.seek(SeekFrom::Start(0))?;
        reader = ImageReader::with_format(data, image::ImageFormat::Avif);
        reader.limits(limits.clone());
    }
    let mut decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(limit_error());
    }
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let exif = match avif_exif {
        Some(exif) => Some(exif),
        None if normalize => None,
        None => decoder.exif_metadata().ok().flatten(),
    };
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let icc = decoder.icc_profile()?.filter(|profile| !profile.is_empty());
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    image = avif_transform.apply(image);
    Ok(finish(image, format, normalize, icc, exif, exif_unreadable))
}

/// The answer of [`decode_local_with`] for decoded, upright pixels.
fn finish(
    mut image: DynamicImage,
    format: impl Into<Option<Format>>,
    normalize: bool,
    icc: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
    exif_unreadable: bool,
) -> (DynamicImage, Option<Format>, crate::metadata::SourceMetadata) {
    let format = format.into();
    if normalize {
        if let Some(icc) = icc {
            // A broken profile must not make the photo unreadable: its pixels
            // are shown as sRGB and the caller is told (take_ignored_profile).
            if let Err(error) = crate::color::normalize_srgb(&mut image, &icc) {
                tracing::warn!(%error, "malformed ICC profile ignored; pixels treated as sRGB");
                crate::color::note_ignored_profile();
            }
        }
        return (image, format, crate::metadata::SourceMetadata::default());
    }
    let exif = exif.filter(|exif| !exif.is_empty());
    (image, format, crate::metadata::SourceMetadata { exif, icc, exif_unreadable })
}

/// The EXIF block of an AVIF or HEIC file, and whether it has one that
/// cannot be read.
fn item_exif(data: &mut (impl std::io::BufRead + std::io::Seek)) -> (Option<Vec<u8>>, bool) {
    match avif_exif_block(data) {
        Ok(exif) => (exif, false),
        Err(reason) => {
            tracing::warn!(%reason, "EXIF item unreadable; not preserved");
            (None, true)
        }
    }
}

/// Raw TIFF block of an AVIF or HEIC `Exif` item, `None` when it has none, or
/// why an item that may be there cannot be read (a `meta` box over
/// [`crate::container_bounds::MAX_META`], an item the reader refuses).
fn avif_exif_block(
    data: &mut (impl std::io::BufRead + std::io::Seek),
) -> std::result::Result<Option<Vec<u8>>, String> {
    use std::io::SeekFrom;
    let meta = crate::container_bounds::top_level_meta(data).map_err(|error| error.to_string())?;
    match meta {
        None => return Ok(None),
        // Too large to hand to the EXIF reader: a loss only if it declares
        // an Exif item (large grid images and profiles do not).
        Some(size) if size > crate::container_bounds::MAX_META => {
            return match crate::container_bounds::meta_declares_exif(data, size) {
                Ok(false) => Ok(None),
                _ => Err(format!("meta box of {size} bytes")),
            };
        }
        Some(_) => {}
    }
    data.seek(SeekFrom::Start(0)).map_err(|error| error.to_string())?;
    let exif = match exif::Reader::new().continue_on_error(true).read_from_container(data) {
        Ok(exif) => exif,
        // Unparsable tags still leave the block; the re-save reports it invalid.
        Err(exif::Error::PartialResult(partial)) => partial.into_inner().0,
        Err(exif::Error::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    Ok(Some(exif.buf().to_vec()))
}

/// Open and decode an upright image with shared resource bounds.
pub(crate) fn decode_with_source_format(input: &Path) -> Result<(DynamicImage, Format)> {
    crate::content::ensure_static(input)?;
    let (img, format) = decode_image(input)
        .map_err(|source| BigImageError::Decode { path: input.to_path_buf(), source })?;
    let format = format.ok_or_else(|| {
        BigImageError::UnsupportedFormat(format!(
            "input has no recognized format: {}",
            input.display()
        ))
    })?;
    Ok((img, format))
}

/// [`decode_with_source_format`] for an output in `target` (the source's
/// own format when `None`), refusing a container whose other entries that
/// output would drop (see [`crate::content::ensure_single_entry`]). Returns
/// the pixels and the resolved target.
pub(crate) fn decode_for_target(
    input: &Path,
    target: Option<Format>,
) -> Result<(DynamicImage, Format)> {
    crate::content::ensure_single_entry(input, target)?;
    let (image, source) = decode_with_source_format(input)?;
    Ok((image, target.unwrap_or(source.or_writable())))
}

/// Whether an output in `target` (`None`: the source's own) keeps the
/// format of `input`, so a run that keeps its size changes nothing.
pub(crate) fn keeps_format(input: &Path, target: Option<Format>) -> bool {
    target.is_none_or(|format| sniff_format(input) == Some(format))
}

/// Whether `a` and `b` name one existing file (same device and inode).
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Bytes [`detect`] needs from the start of a file.
pub(crate) const HEAD: u64 = 64;

/// First [`HEAD`] bytes of a regular file, read without running any decoder.
pub(crate) fn read_head(input: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(input)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut head = Vec::new();
    file.take(HEAD).read_to_end(&mut head).ok()?;
    Some(head)
}

/// Source format from magic bytes (extension as fallback) without running
/// any decoder; [`decode_with_source_format`] reports the same.
pub(crate) fn sniff_format(input: &Path) -> Option<Format> {
    detect(&read_head(input)?, input)
}

/// Format of the file at `input` starting with `head`: by content, else by
/// extension.
pub(crate) fn detect(head: &[u8], input: &Path) -> Option<Format> {
    if let Ok(format) = image::guess_format(head) {
        return Format::from_image_format(format);
    }
    if crate::heif::is_heif(head) {
        return Some(Format::Heic);
    }
    input.extension().and_then(Format::from_extension)
}

/// `Skip` short-circuit before decoding: when the destination name can be
/// computed from the path and header alone and already exists, return the
/// skip outcome without paying for a full decode.
///
/// The operation is still validated first (see [`skip_existing`]), so an
/// invalid request fails the same way whether or not the output exists.
pub(crate) fn skip_before_decode(
    input: &Path,
    suffix: &str,
    target: Option<Format>,
    policy: OverwritePolicy,
    validate: impl Fn(u32, u32) -> Result<()>,
) -> Result<Option<crate::ConvertOutcome>> {
    if !matches!(policy, OverwritePolicy::Skip) {
        return Ok(None);
    }
    let Some(target) = target.or_else(|| sniff_format(input).map(Format::or_writable)) else {
        return Ok(None);
    };
    let Ok(output) = resolve_output(input, Some(suffix), target) else {
        return Ok(None);
    };
    skip_existing(input, output, target, validate)
}

/// Skip outcome for an `output` that already exists, after the cheap checks
/// a full run would fail on: the input must be a static image (no animation
/// or extra pages) and `validate` must accept its header dimensions.
///
/// The header reports stored dimensions, before EXIF/AVIF orientation is
/// applied; the operation is rejected only when it is invalid for both the
/// stored and the transposed size, so a rotated photo is never refused
/// wrongly (the post-decode check stays authoritative).
///
/// PNM outputs are never skipped here: their extension depends on the
/// pixels (see [`content_output`]), so the decision waits for the decode.
pub(crate) fn skip_existing(
    input: &Path,
    output: PathBuf,
    target: Format,
    validate: impl Fn(u32, u32) -> Result<()>,
) -> Result<Option<crate::ConvertOutcome>> {
    if target == Format::Pnm || output.symlink_metadata().is_err() {
        return Ok(None);
    }
    crate::content::ensure_static(input)?;
    crate::content::ensure_single_entry(input, Some(target))?;
    let (w, h) = crate::image_dimensions(input)
        .map_err(|source| BigImageError::Decode { path: input.to_path_buf(), source })?;
    validate(w, h).or_else(|error| validate(h, w).map_err(|_| error))?;
    tracing::debug!(?output, "skipping existing output before decoding");
    Ok(Some(crate::ConvertOutcome::Skipped { output }))
}

/// Post-decode `Skip` check for a planned `output`. Always `false` for PNM,
/// whose final name is only known once the pixels are (see
/// [`content_output`]); publication still never overwrites under `Skip`.
pub(crate) fn existing_output(output: &Path, target: Format, policy: OverwritePolicy) -> bool {
    matches!(policy, OverwritePolicy::Skip) && target != Format::Pnm && output.exists()
}

/// Final output path for `image`: the planned one, except that a PNM
/// target takes the extension of what is actually written — `.pgm` for
/// gray, `.ppm` for colour ([`Format::extension_for`]).
pub(crate) fn content_output(output: PathBuf, target: Format, image: &DynamicImage) -> PathBuf {
    if target != Format::Pnm {
        return output;
    }
    output.with_extension(target.extension_for(image.color()))
}

/// [`encode_and_cleanup`] to the [`content_output`] path, for pipelines
/// that name their own outputs.
pub(crate) fn encode_output(
    img: DynamicImage,
    output: PathBuf,
    target: Format,
    opts: &EncodeOptions,
    policy: OverwritePolicy,
) -> Result<crate::ConvertOutcome> {
    let output = content_output(output, target, &img);
    encode_and_cleanup(img, output, target, opts, policy)
}

/// Accept-everything validator for operations valid on any static image.
pub(crate) fn any_size(_: u32, _: u32) -> Result<()> {
    Ok(())
}

/// Compute the output path.
///
/// * `suffix`: optional tag appended to the stem (e.g. `"_1080"`, `"_rot90"`).
///   `None` means "same stem" (convert's behaviour).
///
/// The overwrite policy is enforced atomically at publication. Callers may
/// still short-circuit `Skip` before decoding an existing destination.
pub(crate) fn resolve_output(
    input: &Path,
    suffix: Option<&str>,
    target: Format,
) -> Result<PathBuf> {
    resolve_output_to(input, None, suffix, target)
}

/// Like [`resolve_output`] but takes an explicit `output_dir`: `None` writes
/// next to the source file, a directory keeps the source's stem. The
/// extension is [`Format::output_extension`], which the binary's output
/// planner mirrors.
pub(crate) fn resolve_output_to(
    input: &Path,
    output_dir: Option<&Path>,
    suffix: Option<&str>,
    target: Format,
) -> Result<PathBuf> {
    let stem = input
        .file_stem()
        .ok_or_else(|| BigImageError::InvalidInput(format!("no file stem in {input:?}")))?;
    let parent = output_dir.or_else(|| input.parent()).unwrap_or_else(|| Path::new("."));
    let ext = target.output_extension(input);
    let suffix = suffix.unwrap_or("");

    let naive = {
        let mut name = std::ffi::OsString::from(stem);
        name.push(suffix);
        name.push(".");
        name.push(ext);
        parent.join(name)
    };

    Ok(naive)
}

/// Existing regular file a `Replace` publication will overwrite.
fn replaced_file(output: &Path, policy: OverwritePolicy) -> Option<std::fs::Metadata> {
    matches!(policy, OverwritePolicy::Replace)
        .then(|| std::fs::symlink_metadata(output).ok())
        .flatten()
        .filter(std::fs::Metadata::is_file)
}

/// Name prefix of the hidden file an output is written to before it is
/// published; one left behind means a crash mid-write.
pub const TEMP_FILE_PREFIX: &str = ".bigiris-";

/// A unique sibling temporary file, cleaned up on every error path.
///
/// The file is created with the mode a plain `open(2)` would use (`0o666`,
/// or the permission bits of the file a `Replace` will overwrite), so the
/// kernel applies the umask and any default ACL at creation. No `chmod` is
/// needed for new outputs, which keeps writes working on FUSE/gvfs/SMB
/// mounts that refuse `chmod`.
pub(crate) fn output_temp(
    output: &Path,
    policy: OverwritePolicy,
) -> Result<tempfile::NamedTempFile> {
    use std::os::unix::fs::PermissionsExt;
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(BigImageError::Io)?;
    let mode =
        replaced_file(output, policy).map_or(0o666, |meta| meta.permissions().mode() & 0o777);
    tempfile::Builder::new()
        .prefix(TEMP_FILE_PREFIX)
        .suffix(".part")
        .permissions(std::fs::Permissions::from_mode(mode))
        .tempfile_in(parent)
        .map_err(BigImageError::Io)
}

/// Make the rename itself durable. Best-effort: the file is already in
/// place, so a failure here is logged rather than reported as a failed write.
fn sync_parent(output: &Path) {
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if let Err(error) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
        tracing::warn!(?parent, %error, "fsync of the output directory failed");
    }
}

/// Publish a complete file atomically. Skip/Increment never overwrite an
/// existing destination, even when other threads or processes race us.
pub(crate) fn publish_temp(
    temp: tempfile::NamedTempFile,
    output: PathBuf,
    policy: OverwritePolicy,
) -> Result<crate::ConvertOutcome> {
    use std::os::unix::fs::PermissionsExt;
    // New outputs already got `0o666 & !umask` (and default ACLs) at
    // creation, see `output_temp`. A replaced file keeps its exact
    // permission bits: the umask may have narrowed them at creation, so copy
    // them again — best-effort, since some mounts refuse chmod and the
    // creation mode can only be narrower than the original, never wider.
    if let Some(meta) = replaced_file(&output, policy) {
        let wanted = meta.permissions().mode() & 0o777;
        let current = temp.as_file().metadata().map(|m| m.permissions().mode() & 0o777).ok();
        if current != Some(wanted)
            && let Err(error) =
                temp.as_file().set_permissions(std::fs::Permissions::from_mode(wanted))
        {
            tracing::warn!(?output, %error, "permissions of the replaced file not copied");
        }
    }
    temp.as_file().sync_all().map_err(BigImageError::Io)?;
    if matches!(policy, OverwritePolicy::Replace) {
        temp.persist(&output).map_err(|e| BigImageError::Io(e.error))?;
        sync_parent(&output);
        return Ok(crate::ConvertOutcome::Written { output });
    }
    let mut temp = temp;
    let mut candidate = output.clone();
    for n in 0..=9_999u32 {
        if n > 0 {
            let mut name = output.file_stem().unwrap_or_default().to_os_string();
            name.push(format!("_{n}"));
            if let Some(ext) = output.extension() {
                name.push(".");
                name.push(ext);
            }
            candidate = output.with_file_name(name);
        }
        match temp.persist_noclobber(&candidate) {
            Ok(_) => {
                sync_parent(&candidate);
                return Ok(crate::ConvertOutcome::Written { output: candidate });
            }
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                if matches!(policy, OverwritePolicy::Skip) {
                    return Ok(crate::ConvertOutcome::Skipped { output });
                }
                temp = e.file;
            }
            Err(e) => return Err(BigImageError::Io(e.error)),
        }
    }
    Err(BigImageError::NoFreeName { output })
}

/// Metadata written by the encoder in addition to the pixels.
#[derive(Debug, Default)]
pub(crate) struct Extras {
    /// Raw TIFF-structured EXIF (no `Exif\0\0` prefix).
    pub(crate) exif: Option<Vec<u8>>,
    /// ICC profile describing the pixels; `None` means sRGB, for which the
    /// generated canonical profile is embedded where supported.
    pub(crate) icc: Option<Vec<u8>>,
}

/// Encode into a unique sibling and publish only after encode, flush and sync.
pub(crate) fn encode_and_cleanup(
    img: DynamicImage,
    output: PathBuf,
    target: Format,
    opts: &EncodeOptions,
    policy: OverwritePolicy,
) -> Result<crate::ConvertOutcome> {
    encode_and_cleanup_with(img, output, target, opts, policy, &Extras::default())
}

/// [`encode_and_cleanup`] with extra metadata for the encoder.
pub(crate) fn encode_and_cleanup_with(
    img: DynamicImage,
    output: PathBuf,
    target: Format,
    opts: &EncodeOptions,
    policy: OverwritePolicy,
    extras: &Extras,
) -> Result<crate::ConvertOutcome> {
    encode_keeping_smaller(img, output, target, opts, policy, extras, None)
        .map(|(outcome, _)| outcome)
}

/// [`encode_and_cleanup_with`] that, given the `original` file the pixels
/// came from (same format as `target`), publishes the original bytes
/// instead when the new encode came out larger and the original carries
/// no metadata the encode would have stripped. Returns whether it did.
pub(crate) fn encode_keeping_smaller(
    img: DynamicImage,
    output: PathBuf,
    target: Format,
    opts: &EncodeOptions,
    policy: OverwritePolicy,
    extras: &Extras,
    original: Option<&Path>,
) -> Result<(crate::ConvertOutcome, bool)> {
    use std::io::{Seek, Write};
    let destination_bpp = crate::convert::prepared_bytes_per_pixel(img.color(), target);
    check_dimensions(img.width(), img.height(), destination_bpp)?;
    let prepared = crate::convert::prepare_for_target(img, target);
    let mut temp = output_temp(&output, policy)?;
    {
        let mut writer = std::io::BufWriter::new(temp.as_file_mut());
        encode_to_writer(&prepared, &mut writer, target, opts, extras)
            .map_err(|source| BigImageError::Encode { path: output.clone(), source })?;
        writer.flush().map_err(BigImageError::Io)?;
    }
    let mut kept = false;
    if let Some(original) = original {
        let written = temp.as_file().metadata().map_err(BigImageError::Io)?.len();
        if let Some(bytes) = smaller_original(original, &output, written, target, opts) {
            let file = temp.as_file_mut();
            file.set_len(0).map_err(BigImageError::Io)?;
            file.rewind().map_err(BigImageError::Io)?;
            file.write_all(&bytes).map_err(BigImageError::Io)?;
            kept = true;
            tracing::debug!(
                ?original,
                written,
                original_len = bytes.len(),
                "kept the smaller original"
            );
        }
    }
    publish_temp(temp, output, policy).map(|outcome| (outcome, kept))
}

/// The bytes of `original` when they are smaller than `written` and can be
/// published as-is at `output`: the file is a regular file still in
/// `target` format, of the kind the output's name promises, and either
/// metadata stripping is off or it carries none.
fn smaller_original(
    original: &Path,
    output: &Path,
    written: u64,
    target: Format,
    opts: &EncodeOptions,
) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(original).ok()?;
    if !meta.is_file() || meta.len() >= written {
        return None;
    }
    let bytes = std::fs::read(original).ok()?;
    let format = image::guess_format(&bytes).ok().and_then(Format::from_image_format)?;
    if format != target
        || (opts.strip_metadata && crate::metadata_scan::carries_metadata(&bytes, format))
    {
        return None;
    }
    // A PNM output is named after the written pixels (`.pgm` or `.ppm`), so
    // a PBM or PAM original cannot stand in for it.
    if target == Format::Pnm {
        let kind = match bytes.get(..2)? {
            b"P2" | b"P5" => "pgm",
            b"P3" | b"P6" => "ppm",
            _ => return None,
        };
        if output.extension() != Some(std::ffi::OsStr::new(kind)) {
            return None;
        }
    }
    Some(bytes)
}

fn encode_to_writer(
    img: &DynamicImage,
    writer: &mut (impl std::io::Write + std::io::Seek),
    target: Format,
    opts: &EncodeOptions,
    extras: &Extras,
) -> image::ImageResult<()> {
    let icc = || match &extras.icc {
        Some(icc) => Ok(Some(icc.clone())),
        None => crate::color::srgb_profile().map(Some),
    };
    // Which profile each format embeds: JPEG always (generated sRGB unless
    // the caller matched a source profile to the pixels); PNG a custom one,
    // or sRGB for RGB pixels only (the generated profile is RGB); WebP and
    // TIFF only a caller-provided one; the rest none.
    let icc = match target {
        Format::Jpeg => icc()?,
        Format::Png
            if extras.icc.is_some()
                || matches!(
                    img.color(),
                    image::ColorType::Rgb8
                        | image::ColorType::Rgba8
                        | image::ColorType::Rgb16
                        | image::ColorType::Rgba16
                ) =>
        {
            icc()?
        }
        Format::WebP | Format::Tiff => extras.icc.clone(),
        _ => None,
    };
    let exif = match target {
        Format::Jpeg | Format::Png | Format::WebP | Format::Avif => extras.exif.as_deref(),
        _ => None,
    };
    if let Some(bytes) = crate::optimize::encode(img, target, opts, icc.as_deref(), exif)? {
        writer.write_all(&bytes)?;
        return Ok(());
    }
    match target {
        Format::Pnm => write_pnm(img, writer),
        _ => match target.to_image_format() {
            Some(format) => img.write_to(writer, format),
            None => Err(crate::optimize::read_only_error(target)),
        },
    }
}

/// Binary PGM (P5) or PPM (P6) at the prepared depth. The vendored PNM
/// encoder writes PAM (P7) by default — which many viewers cannot open and
/// which contradicts the `.pgm`/`.ppm` name — and its P5/P6 headers only
/// take 8-bit samples. Netpbm stores 16-bit samples big-endian.
fn write_pnm(img: &DynamicImage, writer: &mut impl std::io::Write) -> image::ImageResult<()> {
    use image::ColorType;
    let rgb8;
    let img = match img.color() {
        ColorType::L8 | ColorType::L16 | ColorType::Rgb8 | ColorType::Rgb16 => img,
        // prepare_for_target never produces these; stay total anyway.
        _ => {
            rgb8 = DynamicImage::ImageRgb8(img.to_rgb8());
            &rgb8
        }
    };
    let (magic, maxval) = match img.color() {
        ColorType::L8 => ("P5", 255),
        ColorType::L16 => ("P5", 65535),
        ColorType::Rgb16 => ("P6", 65535),
        _ => ("P6", 255),
    };
    write!(writer, "{magic}\n{} {}\n{maxval}\n", img.width(), img.height())?;
    match img {
        DynamicImage::ImageLuma16(b) => write_be16(b.as_raw(), writer)?,
        DynamicImage::ImageRgb16(b) => write_be16(b.as_raw(), writer)?,
        other => writer.write_all(other.as_bytes())?,
    }
    Ok(())
}

fn write_be16(samples: &[u16], writer: &mut impl std::io::Write) -> std::io::Result<()> {
    let mut chunk = Vec::with_capacity(64 * 1024);
    for part in samples.chunks(32 * 1024) {
        chunk.clear();
        chunk.extend(part.iter().flat_map(|v| v.to_be_bytes()));
        writer.write_all(&chunk)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
        [&((content.len() + 8) as u32).to_be_bytes()[..], kind, content].concat()
    }

    /// An AVIF `meta` over the 1 MiB read cap: an EXIF loss only when it
    /// declares an Exif item.
    #[test]
    fn oversized_meta_exif_loss_when_declared() {
        let file = |item_type: &[u8; 4]| {
            let infe = bx(b"infe", &[&[2, 0, 0, 0, 0, 1, 0, 0][..], item_type, b"\0"].concat());
            let iinf = bx(b"iinf", &[&[0, 0, 0, 0, 0, 1][..], &infe].concat());
            let padding = bx(b"free", &vec![0; 1_100_000]);
            let meta = bx(b"meta", &[&[0, 0, 0, 0][..], &iinf, &padding].concat());
            [bx(b"ftyp", b"avif\0\0\0\0mif1"), meta].concat()
        };
        let read = |bytes: Vec<u8>| avif_exif_block(&mut std::io::Cursor::new(bytes));
        assert_eq!(read(file(b"av01")), Ok(None));
        assert!(read(file(b"Exif")).is_err());
    }
}
