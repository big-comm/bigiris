// SPDX-License-Identifier: GPL-3.0-or-later
//! bigimage-core — shared image-processing library.
//!
//! Brand-agnostic on purpose: this crate must stay usable if the project ever
//! splits into multiple binaries. It owns decode/encode/transform pipelines;
//! GUI code never lives here.
//!
//! - `pipeline`: decode, output naming, `Skip` checks and atomic publication
//!   every transform shares; `backend`: the sandboxed decoder the binary
//!   installs; `container_bounds` and `content`: refusals before a codec
//!   allocates or a static edit drops frames, pages or entries; `heif`:
//!   HEIC input through the system libheif.
//! - Transforms: `convert`, `resize`, `rotate`, `flip`, `crop`, `extent`,
//!   `adjust`, `animate`; `preview` replays them on a thumbnail.
//! - Encoding: `format`, `encode` (settings), `optimize` (the encoders and
//!   their quality search), `color` (ICC normalization and the sRGB profile).
//! - Metadata: `metadata` (EXIF reading, what a save keeps), `exif_resave`
//!   (the EXIF an in-place save writes), `metadata_scan` (whether original
//!   bytes may be republished); `resources`: batch concurrency.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::PathBuf;

use thiserror::Error;

pub mod adjust;
pub mod animate;
pub mod backend;
pub mod color;
mod container_bounds;
pub mod content;
mod convert;
pub mod crop;
mod encode;
mod exif_resave;
pub mod extent;
pub mod flip;
mod format;
mod heif;
pub mod metadata;
mod metadata_scan;
mod optimize;
mod pipeline;
pub mod preview;
pub mod resize;
pub mod resources;
pub mod rotate;
pub mod turn;

pub use adjust::{AdjustOps, adjust_file, adjust_file_with_options};
pub use animate::{AnimateOptions, LoopMode, make_gif, make_gif_with_policy};
pub use convert::{
    ConvertOutcome, ConvertReport, OverwritePolicy, convert_file, convert_file_report,
    convert_file_to, into_srgb_rgba8,
};
pub use crop::{CropRect, crop_file, crop_file_with_options};
pub use encode::{EncodeOptions, QualityTarget};
pub use extent::{
    ExtentOptions, ExtentSize, Gravity, extent_file, extent_file_with_options, parse_hex_color,
};
pub use flip::{FlipAxis, flip_file, flip_file_with_options};
pub use format::Format;
pub use metadata::{Metadata, MetadataLoss, MetadataSupport, SourceMetadata};
pub use pipeline::TEMP_FILE_PREFIX;
pub use preview::{PreviewOp, PreviewSession};
pub use resize::{Filter, ResizeMode, resize_file};
pub use rotate::{
    Rotation, rotate_file, rotate_file_auto, rotate_file_auto_with_options,
    rotate_file_with_options,
};

/// Crate version.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Open and decode an image, dispatching the decoder by **content** (magic
/// bytes) instead of file extension.
///
/// `image::open` routes through the extension, so files like
/// `foo.png-chunking-3510624803-2-0` (Nextcloud sync), `foo.png.part`
/// (Firefox), `foo.png.crdownload` (Chrome), `foo.tmp` and friends fail with
/// "extension not recognized as an image format" even though the bytes are a
/// valid PNG/JPEG/etc. Sniffing the header avoids the false negative; on a
/// well-named file it costs the same.
///
/// # Errors
///
/// An [`image::ImageError`] when `path` cannot be read, is not a regular file,
/// exceeds the decoding limits or holds no image a decoder accepts.
pub fn open_image(path: impl AsRef<std::path::Path>) -> image::ImageResult<image::DynamicImage> {
    let path = path.as_ref();
    pipeline::decode_image(path).map(|(img, _)| img)
}

/// Decode `input`, apply `transform` and write the result next to it as
/// `<stem><suffix>.<ext>`, with the naming, `Skip` short-circuit (before
/// decoding), size limits and atomic publication every transform without
/// its own validation shares (flip, rotate, adjust, the AI tools). `target`
/// defaults to the source format ([`Format::or_writable`]).
///
/// # Errors
///
/// - [`BigImageError::NotStatic`] or [`BigImageError::SeveralEntries`]: the
///   output would drop frames, pages or entries of `input` (as
///   [`BigImageError::Decode`] with the worker's text when a backend is configured).
/// - [`BigImageError::Decode`]: `input` cannot be read or decoded.
/// - [`BigImageError::UnsupportedFormat`]: no format is recognized in `input`.
/// - [`BigImageError::InvalidInput`]: `input` has no file name, or the result
///   exceeds the processing limits.
/// - Any error `transform` returns.
/// - [`BigImageError::Encode`] or [`BigImageError::Io`]: the output cannot be
///   encoded, synced or published.
/// - [`BigImageError::NoFreeName`]: `Increment` finds every numbered name taken.
pub fn transform_file(
    input: impl AsRef<std::path::Path>,
    suffix: &str,
    target: Option<Format>,
    opts: &EncodeOptions,
    policy: OverwritePolicy,
    transform: impl FnOnce(image::DynamicImage) -> Result<image::DynamicImage>,
) -> Result<ConvertOutcome> {
    let input = input.as_ref();
    if let Some(skipped) =
        pipeline::skip_before_decode(input, suffix, target, policy, pipeline::any_size)?
    {
        return Ok(skipped);
    }
    let (src, target) = pipeline::decode_for_target(input, target)?;
    let output = pipeline::resolve_output(input, Some(suffix), target)?;
    if pipeline::existing_output(&output, target, policy) {
        return Ok(ConvertOutcome::Skipped { output });
    }
    let result = transform(src)?;
    pipeline::check_dimensions(result.width(), result.height(), result.color().bytes_per_pixel())?;
    pipeline::encode_output(result, output, target, opts, policy)
}

/// Publish `finished`, a complete file another program wrote on the file
/// system of `output` (in a private folder beside it), as `output` under
/// `policy`, with the guarantees of every core output: the file and then
/// its folder are synced, a replaced file keeps its permission bits, and
/// `Skip` and `Increment` never overwrite. `finished` is moved, never
/// copied; it is removed when the policy skips.
///
/// # Errors
///
/// [`BigImageError::Io`] when `finished` cannot be opened, synced or moved,
/// and [`BigImageError::NoFreeName`] when `Increment` runs out of names.
pub fn publish_finished_file(
    finished: &std::path::Path,
    output: std::path::PathBuf,
    policy: OverwritePolicy,
) -> Result<ConvertOutcome> {
    let path = tempfile::TempPath::try_from_path(finished).map_err(BigImageError::Io)?;
    let file = std::fs::File::open(&path).map_err(BigImageError::Io)?;
    pipeline::publish_temp(tempfile::NamedTempFile::from_parts(file, path), output, policy)
}

/// Format of an image file by its content (magic bytes), with the extension
/// as fallback, without decoding it.
pub fn sniff_format(path: impl AsRef<std::path::Path>) -> Option<Format> {
    pipeline::sniff_format(path.as_ref())
}

/// The format transforms write (and name their output after) for the image at
/// `path` when no target is given: its own, or [`Format::or_writable`].
pub fn default_target(path: impl AsRef<std::path::Path>) -> Option<Format> {
    pipeline::sniff_format(path.as_ref()).map(Format::or_writable)
}

/// Whether a `width × height` buffer of `bytes_per_pixel` fits the limits
/// every decode and transform enforces.
pub fn within_limits(width: u32, height: u32, bytes_per_pixel: u8) -> bool {
    pipeline::check_dimensions(width, height, bytes_per_pixel).is_ok()
}

/// Read just the dimensions of an image, dispatching the decoder by content.
/// See [`open_image`] for why this matters.
///
/// # Errors
///
/// An [`image::ImageError`] when `path` cannot be read, is not a regular file,
/// has no header a decoder accepts or declares a size over the limits.
pub fn image_dimensions(path: impl AsRef<std::path::Path>) -> image::ImageResult<(u32, u32)> {
    if let Some(backend) = backend::configured() {
        return (backend.dimensions)(path.as_ref());
    }
    pipeline::bounded_dimensions(path.as_ref())
}

/// Encode pixels atomically with shared color, format and privacy policy.
/// This is also used by the viewer and AI outputs instead of ad-hoc writes.
///
/// # Depth and alpha policy per target
///
/// Every pipeline (`convert`, `resize`, `crop`, …) funnels through the same
/// preparation step, so this table is the whole contract. "8-bit" means a
/// 16-bit or float source is reduced; "adds alpha" means an opaque source is
/// written with an opaque alpha channel.
///
/// | Target              | Written as                                                       |
/// |---------------------|------------------------------------------------------------------|
/// | PNG                 | Source type kept (L/La/Rgb/Rgba, 8 or 16-bit); float → `Rgb16`/`Rgba16` |
/// | TIFF                | As PNG, except gray+alpha (`La8`/`La16`) → `Rgba8`/`Rgba16` (no La TIFF encoder) |
/// | PNM (PGM/PPM)       | `L8`/`L16`/`Rgb8`/`Rgb16` kept; alpha flattened over white keeping depth; float → `Rgb16` |
/// | JPEG                | `Rgb8`; alpha flattened over white; 8-bit                         |
/// | AVIF                | `Rgba8`: 8-bit, adds alpha                                        |
/// | WebP, GIF, BMP, TGA, QOI | `Rgba8`: 8-bit, adds alpha                                   |
/// | ICO                 | `Rgba8`, longest edge ≤ 256 px                                    |
/// | OpenEXR             | `Rgba32F`, linear light                                           |
/// | Radiance HDR        | `Rgb32F`, linear light                                            |
///
/// PNM is written as binary PGM (P5) for gray and PPM (P6) for colour.
/// The transform pipelines name it `.pgm`/`.ppm` accordingly (see
/// [`Format::extension_for`]); with `save_image` the caller picks the path.
///
/// Float images are scene-linear; integer images are sRGB-encoded. Crossing
/// between the two applies the sRGB transfer function (clamping HDR values
/// above 1.0). Float outputs replace NaN and -inf with 0 and clamp +inf to
/// a large finite value the encoders can represent. PNG and JPEG outputs
/// carry a generated sRGB ICC profile; no source metadata is written (see [`save_image_preserving_metadata`]).
///
/// # Errors
///
/// - [`BigImageError::InvalidInput`]: the pixels prepared for `target` exceed
///   the processing limits.
/// - [`BigImageError::Encode`] or [`BigImageError::Io`]: the output cannot be
///   encoded, synced or published.
/// - [`BigImageError::NoFreeName`]: `Increment` finds every numbered name taken.
pub fn save_image(
    image: image::DynamicImage,
    output: impl AsRef<std::path::Path>,
    target: Format,
    options: &EncodeOptions,
    policy: OverwritePolicy,
) -> Result<ConvertOutcome> {
    pipeline::encode_and_cleanup(image, output.as_ref().to_path_buf(), target, options, policy)
}

/// Decode an image for an in-place re-save: upright pixels kept in the
/// source colour space, plus the source EXIF and ICC blobs. Pair with
/// [`save_image_preserving_metadata`].
///
/// With a process backend configured, this goes through the decoder
/// installed by [`backend::configure_resave`]; if none was installed the
/// pixels come back sRGB-normalised with empty metadata (nothing can be
/// re-attached, and no codec runs in this process).
///
/// # Errors
///
/// An [`image::ImageError`] when `path` cannot be read, is not a regular file,
/// exceeds the decoding limits or holds no image a decoder accepts.
pub fn open_image_for_resave(
    path: impl AsRef<std::path::Path>,
) -> image::ImageResult<(image::DynamicImage, SourceMetadata)> {
    let path = path.as_ref();
    if let Some(decode) = backend::configured_resave() {
        return decode(path).map(|(image, _, meta)| (image, meta));
    }
    if backend::configured().is_some() {
        tracing::warn!(?path, "backend cannot decode for re-saving; metadata not preserved");
        return open_image(path).map(|image| (image, SourceMetadata::default()));
    }
    pipeline::decode_local_with(path, false).map(|(image, _, meta)| (image, meta))
}

/// Like [`save_image`], but writes the source metadata back — for saving
/// edits over the original file without losing capture date, camera, GPS
/// or a wide-gamut colour profile.
///
/// `image` must be in the colour space described by `source.icc` (as
/// returned by [`open_image_for_resave`]) and already upright: EXIF is
/// re-attached with `Orientation` reset to 1. Where the target cannot embed
/// that profile (or its colour model does not match the written pixels),
/// pixels are converted to sRGB instead. What each format keeps is reported
/// by [`metadata::preserved_by`]; what a particular save dropped, by
/// [`save_image_preserving_metadata_report`]. `options.strip_metadata` is
/// ignored: the whole point of this call is to keep the user's own metadata.
///
/// EXIF is rebuilt from the source's primary-image fields (IFD0, Exif, GPS,
/// interoperability) with `Orientation` 1 and `PixelXDimension`/
/// `PixelYDimension` set to the saved size; the IFD1 thumbnail, which shows
/// the image before the edit, is not written. The `MakerNote` is copied as
/// opaque bytes: a vendor note addressed by absolute offsets loses its
/// meaning, and previews inside it stay. Fields the writer cannot encode are
/// reported as [`MetadataLoss::ExifFieldsDropped`]. XMP is not carried: the
/// vendored encoders cannot write it.
///
/// `options` is used as given. For an in-place JPEG save pass the source's
/// quality, e.g. `quality: metadata::estimate_jpeg_quality(path)`: with
/// `None` the encoder searches for `options.target`, which can re-compress
/// a high-quality original below its own quality.
///
/// # Errors
///
/// As [`save_image`]; metadata that cannot be written is dropped, never an error.
pub fn save_image_preserving_metadata(
    image: image::DynamicImage,
    output: impl AsRef<std::path::Path>,
    target: Format,
    options: &EncodeOptions,
    policy: OverwritePolicy,
    source: &SourceMetadata,
) -> Result<ConvertOutcome> {
    save_image_preserving_metadata_report(image, output, target, options, policy, source)
        .map(|report| report.outcome)
}

/// Result of [`save_image_preserving_metadata_report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResaveOutcome {
    /// What happened to the output file.
    pub outcome: ConvertOutcome,
    /// Source metadata that is not in the written file (empty when
    /// everything was kept or the source had none).
    pub dropped: Vec<metadata::MetadataLoss>,
}

/// [`save_image_preserving_metadata`], also reporting which source
/// metadata could not be written, so the UI can tell the user (e.g. "the
/// colour profile was converted to sRGB", "EXIF too large for this format").
///
/// # Errors
///
/// As [`save_image`]; metadata that cannot be written is reported in
/// [`ResaveOutcome::dropped`], never as an error.
pub fn save_image_preserving_metadata_report(
    image: image::DynamicImage,
    output: impl AsRef<std::path::Path>,
    target: Format,
    options: &EncodeOptions,
    policy: OverwritePolicy,
    source: &SourceMetadata,
) -> Result<ResaveOutcome> {
    use metadata::{MAX_RESAVE_BLOB, MetadataLoss};
    // JPEG APP1 segments hold at most 65533 bytes, including `Exif\0\0`.
    const MAX_JPEG_EXIF: usize = 65_533 - 6;
    let mut image = image;
    let support = metadata::preserved_by(target);
    let mut extras = pipeline::Extras::default();
    let mut dropped = Vec::new();
    if let Some(icc) = source.icc.as_deref().filter(|icc| !icc.is_empty()) {
        let gray = convert::writes_gray(image.color(), target);
        let matches_pixels = match icc.get(16..20) {
            Some(b"RGB ") => !gray,
            Some(b"GRAY") => gray,
            _ => false,
        };
        if support.icc && matches_pixels && icc.len() <= MAX_RESAVE_BLOB {
            extras.icc = Some(icc.to_vec());
        } else {
            let loss = match color::normalize_srgb_applied(&mut image, icc) {
                Ok(true) if !support.icc => MetadataLoss::IccUnsupported,
                Ok(true) => MetadataLoss::IccMismatched,
                Ok(false) => MetadataLoss::IccDiscarded,
                Err(error) => {
                    tracing::warn!(%error, "source ICC profile dropped while re-saving");
                    MetadataLoss::IccDiscarded
                }
            };
            dropped.push(loss);
        }
    }
    if let Some(exif) = source.exif.as_deref().filter(|exif| !exif.is_empty()) {
        let limit = if target == Format::Jpeg { MAX_JPEG_EXIF } else { MAX_RESAVE_BLOB };
        if !support.exif {
            dropped.push(MetadataLoss::ExifUnsupported);
        } else if exif.len() > MAX_RESAVE_BLOB {
            dropped.push(MetadataLoss::ExifTooLarge);
        } else {
            match exif_resave::resave_exif(exif, (image.width(), image.height())) {
                None => dropped.push(MetadataLoss::ExifInvalid),
                Some(rebuilt) if rebuilt.tiff.len() > limit => {
                    dropped.push(MetadataLoss::ExifTooLarge);
                }
                Some(rebuilt) => {
                    if rebuilt.dropped_fields {
                        dropped.push(MetadataLoss::ExifFieldsDropped);
                    }
                    extras.exif = Some(rebuilt.tiff);
                }
            }
        }
    } else if source.exif_unreadable {
        dropped.push(MetadataLoss::ExifInvalid);
    }
    let outcome = pipeline::encode_and_cleanup_with(
        image,
        output.as_ref().to_path_buf(),
        target,
        options,
        policy,
        &extras,
    )?;
    Ok(ResaveOutcome { outcome, dropped })
}

/// Errors returned by core pipelines. Exhaustive, so the app's translated
/// text for each variant fails to build when one is added.
#[derive(Debug, Error)]
pub enum BigImageError {
    /// IO failure.
    #[error("io: {0}")]
    Io(#[source] std::io::Error),

    /// User-supplied argument or path is malformed.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// Requested format is not implemented.
    #[error("unsupported format: {0}")]
    UnsupportedFormat(String),

    /// Decoder failed on a given file.
    #[error("decode failed for {path}: {source}")]
    Decode {
        /// Path of the file that failed to decode.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: image::ImageError,
    },

    /// Encoder failed while writing a target.
    #[error("encode failed for {path}: {source}")]
    Encode {
        /// Destination path we were writing to.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: image::ImageError,
    },

    /// Pipeline cancelled by caller.
    #[error("cancelled")]
    Cancelled,

    /// An animated or multi-page image given to an edit that writes one
    /// picture, which would drop the other frames or pages.
    #[error("animated or multi-page image: static editing stopped to avoid losing content")]
    NotStatic,

    /// An icon with several sizes or a multi-part OpenEXR written back to
    /// its own format, which would keep only one entry.
    #[error("icon with several sizes or multi-part EXR: writing it back would keep only one")]
    SeveralEntries,

    /// `increment` found every numbered name up to `_9999` taken.
    #[error("too many files with the same name: {}", .output.display())]
    NoFreeName {
        /// The name the numbering started from.
        output: PathBuf,
    },

    /// Catch-all for messages not yet promoted to variants.
    #[error("{0}")]
    Other(String),
}

/// Alias for pipeline results.
pub type Result<T> = std::result::Result<T, BigImageError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_set() {
        assert!(!version().is_empty());
    }

    #[test]
    fn transform_file_names_skips_and_writes_like_the_builtin_transforms() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("photo.png");
        image::RgbImage::from_pixel(4, 2, image::Rgb([10, 20, 30])).save(&input).unwrap();
        let opts = EncodeOptions::default();
        let double =
            |img: image::DynamicImage| Ok(img.resize_exact(8, 4, image::imageops::Nearest));
        let out =
            transform_file(&input, "_x2", None, &opts, OverwritePolicy::Skip, double).unwrap();
        let ConvertOutcome::Written { output } = out else { panic!("not written: {out:?}") };
        assert_eq!(output, dir.path().join("photo_x2.png"));
        assert_eq!(image_dimensions(&output).unwrap(), (8, 4));
        // Skip never runs the transform again.
        let out = transform_file(&input, "_x2", None, &opts, OverwritePolicy::Skip, |_| {
            panic!("transform ran for an existing output")
        })
        .unwrap();
        assert!(matches!(out, ConvertOutcome::Skipped { .. }));
        // Errors of the transform come back as they are; nothing is written.
        let failed = transform_file(
            &input,
            "_err",
            Some(Format::Jpeg),
            &opts,
            OverwritePolicy::Skip,
            |_| Err(BigImageError::Other("model missing".into())),
        );
        assert!(failed.unwrap_err().to_string().contains("model missing"));
        assert!(!dir.path().join("photo_err.jpg").exists());
    }

    #[test]
    fn sniffed_helpers_open_files_with_misleading_extensions() {
        // Regression: Nextcloud `.chunking-*`, browser `.part`/`.crdownload`,
        // and `.tmp` files routinely contain valid PNG/JPEG bytes under a
        // suffix that `image::open` / `image::image_dimensions` reject.
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.png");
        image::RgbImage::from_pixel(8, 4, image::Rgb([10, 20, 30])).save(&real).unwrap();
        let chunked = dir.path().join("real.png-chunking-3510624803-2-0");
        std::fs::copy(&real, &chunked).unwrap();

        // Upstream API fails on the bad extension…
        assert!(image::open(&chunked).is_err());
        assert!(image::image_dimensions(&chunked).is_err());
        // …our sniffed helpers handle it.
        assert_eq!(image_dimensions(&chunked).unwrap(), (8, 4));
        assert_eq!(open_image(&chunked).unwrap().to_rgb8().dimensions(), (8, 4));
    }
}
