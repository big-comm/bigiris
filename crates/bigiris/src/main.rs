// SPDX-License-Identifier: GPL-3.0-or-later
//! BigIris — modern image viewer and converter for Linux.
//!
//! Single binary, three entry modes:
//! 1. Viewer: `bigiris [FILE...]`
//! 2. Dialog: `bigiris --dialog=<name> [FILE...]` (used by file-manager service menus)
//! 3. Headless CLI: `bigiris <subcommand> ...` (used by CI/CD and quick service-menu actions)
//!
//! Modules: `codec` decodes untrusted files in a sandboxed worker process,
//! `error_text` turns library errors into translated sentences, `gui` holds
//! the viewer and the dialogs, `output_plan` groups inputs by the file they
//! write, `run_progress` records a menu-started run for its window.

// `deny`, not `forbid`: two audited `unsafe` sites are allowed, the
// `pre_exec` hook in `codec::close_inherited_descriptors` and the
// `setlocale` call at the start of `main`.
#![deny(unsafe_code)]

// Faster allocator for the multi-thread batch path. ~5-15% wall-clock
// win on a 100-file convert batch on a 16-thread CPU per the perf
// review (`mimalloc` ships with low fragmentation tuned for short-
// lived multi-thread workloads, which is exactly what every Prisma
// dialog produces). Statically linked; no runtime dep.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod codec;
mod error_text;
#[cfg(feature = "gui")]
mod gui;
mod output_plan;
mod run_progress;

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// One exit-status convention for every headless command.
const EXIT_PARTIAL: u8 = 2;

use bigimage_core::{
    AdjustOps, AnimateOptions, ConvertOutcome, CropRect, EncodeOptions, ExtentOptions, ExtentSize,
    Filter, FlipAxis, Format, Gravity, LoopMode, OverwritePolicy, QualityTarget, ResizeMode,
    Rotation,
};
use clap::{Args, Parser, Subcommand, ValueEnum};
use gettextrs::gettext;
use output_plan::{Naming, OutputSuffix, plan_outputs};

#[derive(Parser, Debug)]
#[command(
    name = "bigiris",
    version,
    about = gettext("Fast image viewer and converter for Linux"),
    long_about = None,
    after_help = gettext("Exit codes:\n  0  success (includes files skipped because they already exist)\n  1  invalid usage or fatal error before processing (nothing was written)\n  2  partial failure: one or more files could not be processed"),
)]
struct Cli {
    #[arg(
        long,
        value_name = "NAME",
        help = gettext("Open only one specific modal dialog (used by service menus)")
    )]
    dialog: Option<Dialog>,

    #[arg(long, help = gettext("Run a smoke test and exit (used in CI and after installation)"))]
    self_test: bool,

    #[arg(
        long,
        global = true,
        help = gettext("Report failures in a desktop notification (used by context menus, which do not show the terminal)")
    )]
    notify: bool,

    #[arg(
        value_name = "FILE",
        help = gettext("Files to open in the viewer (when there is no subcommand)")
    )]
    files: Vec<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(ValueEnum, Debug, Clone, Copy)]
#[value(rename_all = "kebab-case")]
enum Dialog {
    Convert,
    Resize,
    Rotate,
    Flip,
    Crop,
    Extent,
    Adjust,
    Metadata,
    Compare,
    Animate,
    RemoveBg,
    Upscale,
    Batch,
}

#[derive(ValueEnum, Debug, Clone, Copy, Default)]
#[value(rename_all = "kebab-case")]
enum OverwriteArg {
    #[default]
    #[value(help = gettext("Does not overwrite the existing file (default)"))]
    Skip,
    #[value(help = gettext("Overwrites the existing file"))]
    Replace,
    #[value(help = gettext("Generates an incremented name (foo_1.png, foo_2.png, ...)"))]
    Increment,
}

impl From<OverwriteArg> for OverwritePolicy {
    fn from(v: OverwriteArg) -> Self {
        match v {
            OverwriteArg::Skip => OverwritePolicy::Skip,
            OverwriteArg::Replace => OverwritePolicy::Replace,
            OverwriteArg::Increment => OverwritePolicy::Increment,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, Default)]
#[value(rename_all = "kebab-case")]
enum FilterArg {
    Nearest,
    Bilinear,
    CatmullRom,
    Mitchell,
    #[default]
    Lanczos3,
}

impl From<FilterArg> for Filter {
    fn from(v: FilterArg) -> Self {
        match v {
            FilterArg::Nearest => Filter::Nearest,
            FilterArg::Bilinear => Filter::Bilinear,
            FilterArg::CatmullRom => Filter::CatmullRom,
            FilterArg::Mitchell => Filter::Mitchell,
            FilterArg::Lanczos3 => Filter::Lanczos3,
        }
    }
}

#[derive(Args, Debug, Clone)]
#[group(required = true, multiple = false)]
struct ResizeModeArgs {
    #[arg(
        long = "max-edge",
        value_parser = clap::value_parser!(u32).range(1..),
        help = gettext("Maximum edge length in pixels (keeps the aspect ratio; no-op if the image is already smaller)")
    )]
    max_edge: Option<u32>,
    #[arg(
        long,
        value_parser = percent_arg,
        help = gettext("Percentage scale (e.g. 50 for half; 200 for double)")
    )]
    percent: Option<f32>,
    #[arg(long, value_name = "WxH", help = gettext("Exact WxH size (ignores the aspect ratio)"))]
    exact: Option<WxH>,
    #[arg(
        long,
        value_name = "WxH",
        help = gettext("Fits inside the WxH box, keeping the aspect ratio")
    )]
    fit: Option<WxH>,
}

impl ResizeModeArgs {
    fn into_mode(self) -> ResizeMode {
        match self {
            Self { max_edge: Some(e), .. } => ResizeMode::MaxEdge(e),
            Self { percent: Some(p), .. } => ResizeMode::Percent(p),
            Self { exact: Some(d), .. } => ResizeMode::Exact { width: d.width, height: d.height },
            Self { fit: Some(d), .. } => ResizeMode::Fit { width: d.width, height: d.height },
            // clap enforces required=true + multiple=false on the ArgGroup, so
            // we're guaranteed exactly one of the above is Some.
            _ => unreachable!("the clap ArgGroup requires exactly one mode"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct WxH {
    width: u32,
    height: u32,
}

impl std::str::FromStr for WxH {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (w, h) = s.split_once(['x', 'X']).ok_or_else(|| {
            fill(
                &gettext("expected the WxH format (e.g. 1920x1080), got: {value}"),
                &[("value", &format!("{s:?}"))],
            )
        })?;
        let width: u32 =
            w.parse().map_err(|e| with_error(&gettext("invalid width: {error}"), e))?;
        let height: u32 =
            h.parse().map_err(|e| with_error(&gettext("invalid height: {error}"), e))?;
        if width == 0 || height == 0 {
            return Err(zero_side(s));
        }
        Ok(WxH { width, height })
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
#[value(rename_all = "verbatim")]
enum RotationArg {
    #[value(name = "90")]
    Deg90,
    #[value(name = "180")]
    Deg180,
    #[value(name = "270")]
    Deg270,
}

impl From<RotationArg> for Rotation {
    fn from(v: RotationArg) -> Self {
        match v {
            RotationArg::Deg90 => Rotation::Deg90,
            RotationArg::Deg180 => Rotation::Deg180,
            RotationArg::Deg270 => Rotation::Deg270,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
#[value(rename_all = "kebab-case")]
enum FlipAxisArg {
    Horizontal,
    Vertical,
}

impl From<FlipAxisArg> for FlipAxis {
    fn from(v: FlipAxisArg) -> Self {
        match v {
            FlipAxisArg::Horizontal => FlipAxis::Horizontal,
            FlipAxisArg::Vertical => FlipAxis::Vertical,
        }
    }
}

/// ImageMagick-style crop geometry: `WxH+X+Y`.
#[derive(Debug, Clone, Copy)]
struct CropGeom {
    rect: CropRect,
}

impl std::str::FromStr for CropGeom {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Split on first '+': "WxH" + "X+Y"
        let quoted = format!("{s:?}");
        let malformed = |template: String| fill(&template, &[("value", &quoted)]);
        let (wh, rest) = s
            .split_once('+')
            .ok_or_else(|| malformed(gettext("expected WxH+X+Y, got: {value}")))?;
        let (x, y) = rest
            .split_once('+')
            .ok_or_else(|| malformed(gettext("missing the Y offset in {value}")))?;
        let (w, h) = wh
            .split_once(['x', 'X'])
            .ok_or_else(|| malformed(gettext("missing width/height in {value}")))?;
        let width: u32 =
            w.parse().map_err(|e| with_error(&gettext("invalid width: {error}"), e))?;
        let height: u32 =
            h.parse().map_err(|e| with_error(&gettext("invalid height: {error}"), e))?;
        let x: u32 = x.parse().map_err(|e| with_error(&gettext("invalid X offset: {error}"), e))?;
        let y: u32 = y.parse().map_err(|e| with_error(&gettext("invalid Y offset: {error}"), e))?;
        if width == 0 || height == 0 {
            return Err(zero_side(s));
        }
        Ok(CropGeom { rect: CropRect::new(x, y, width, height) })
    }
}

/// Refusal of a size argument with an empty side.
fn zero_side(value: &str) -> String {
    fill(
        &gettext("width and height must be at least 1, got: {value}"),
        &[("value", &format!("{value:?}"))],
    )
}

/// A finite number that `accept` admits; `range` names the interval in the
/// refusal. NaN and infinities are refused.
fn float_arg(value: &str, range: &str, accept: impl Fn(f32) -> bool) -> Result<f32, String> {
    let number: f32 =
        value.trim().parse().map_err(|e| with_error(&gettext("not a number: {error}"), e))?;
    if number.is_finite() && accept(number) {
        return Ok(number);
    }
    Err(fill(&gettext("{value} is outside {range}"), &[("value", value), ("range", range)]))
}

/// `--percent`: the scale core accepts, (0, 1000].
fn percent_arg(value: &str) -> Result<f32, String> {
    float_arg(value, "(0, 1000]", |percent| percent > 0.0 && percent <= 1000.0)
}

/// `--contrast` and `--saturation`: [-100, 100].
fn level_arg(value: &str) -> Result<f32, String> {
    float_arg(value, "[-100, 100]", |level| (-100.0..=100.0).contains(&level))
}

/// `--gamma`: [0.1, 10].
fn gamma_arg(value: &str) -> Result<f32, String> {
    float_arg(value, "[0.1, 10]", |gamma| (0.1..=10.0).contains(&gamma))
}

/// Aspect ratio in the form `W:H` (e.g. `1:1`, `9:16`, `4:5`). Whitespace
/// around the separator is tolerated so users can quote `"9 : 16"` without
/// the parse failing.
#[derive(Debug, Clone, Copy)]
struct Aspect {
    w: u32,
    h: u32,
}

impl std::str::FromStr for Aspect {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let quoted = format!("{s:?}");
        let (a, b) = trimmed.split_once(':').ok_or_else(|| {
            fill(&gettext("expected W:H (e.g. 1:1, 9:16), got: {value}"), &[("value", &quoted)])
        })?;
        let w: u32 =
            a.trim().parse().map_err(|e| with_error(&gettext("invalid W ratio: {error}"), e))?;
        let h: u32 =
            b.trim().parse().map_err(|e| with_error(&gettext("invalid H ratio: {error}"), e))?;
        if w == 0 || h == 0 {
            return Err(fill(
                &gettext("a ratio with a zero component makes no sense: {value}"),
                &[("value", &quoted)],
            ));
        }
        Ok(Aspect { w, h })
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, Default)]
#[value(rename_all = "kebab-case")]
enum GravityArg {
    NorthWest,
    North,
    NorthEast,
    West,
    #[default]
    Center,
    East,
    SouthWest,
    South,
    SouthEast,
}

impl From<GravityArg> for Gravity {
    fn from(v: GravityArg) -> Self {
        match v {
            GravityArg::NorthWest => Gravity::NorthWest,
            GravityArg::North => Gravity::North,
            GravityArg::NorthEast => Gravity::NorthEast,
            GravityArg::West => Gravity::West,
            GravityArg::Center => Gravity::Center,
            GravityArg::East => Gravity::East,
            GravityArg::SouthWest => Gravity::SouthWest,
            GravityArg::South => Gravity::South,
            GravityArg::SouthEast => Gravity::SouthEast,
        }
    }
}

/// Required exactly-one selector between explicit size and aspect ratio.
#[derive(Args, Debug, Clone)]
#[group(required = true, multiple = false)]
struct ExtentSizeArgs {
    #[arg(long, value_name = "WxH", help = gettext("Exact canvas size in pixels (WxH)"))]
    size: Option<WxH>,
    #[arg(
        long,
        value_name = "W:H",
        help = gettext("Target ratio (W:H). The canvas is extended as little as needed to fit the image in that ratio")
    )]
    aspect: Option<Aspect>,
}

impl ExtentSizeArgs {
    fn into_size(self) -> ExtentSize {
        match self {
            Self { size: Some(d), .. } => ExtentSize::Exact { width: d.width, height: d.height },
            Self { aspect: Some(a), .. } => ExtentSize::Aspect { w: a.w, h: a.h },
            _ => unreachable!("the clap ArgGroup requires exactly one mode"),
        }
    }
}

/// Encoder settings shared by the commands that write a re-encoded image.
#[derive(Args, Debug, Clone)]
struct EncodeArgs {
    #[arg(
        long,
        value_name = "MODE",
        default_value = "balanced",
        value_parser = parse_target,
        help = gettext("Visual quality to aim for: maximum, balanced or smallest (also max, small). Each format looks for the smallest file that keeps this quality (SSIMULACRA2 85 / 80 / 70)")
    )]
    target: QualityTarget,
    #[arg(
        long,
        value_parser = clap::value_parser!(u8).range(1..=100),
        help = gettext("Fixed quality 1..100 for JPEG/WebP/AVIF, without searching (ignores --target). In WebP, 100 writes losslessly")
    )]
    quality: Option<u8>,
    #[arg(long, help = gettext("Accepted for compatibility: JPEG is always progressive"))]
    progressive: bool,
    #[arg(long, help = gettext("Slower compression and smaller files, with no extra loss: PNG and AVIF"))]
    optimize: bool,
}

impl EncodeArgs {
    fn options(self) -> EncodeOptions {
        let Self { target, quality, progressive, optimize } = self;
        EncodeOptions { quality, progressive, optimize, target, ..EncodeOptions::default() }
    }
}

#[derive(Subcommand, Debug)]
enum Command {
    #[command(about = gettext("Convert files (headless)"))]
    Convert {
        #[arg(
            long,
            help = gettext("Target format: png, jpg, webp, avif, tiff, bmp, gif, ico, pnm/ppm/pgm/pbm, tga, qoi, hdr, exr")
        )]
        to: String,
        #[command(flatten)]
        encode: EncodeArgs,
        #[arg(
            long = "overwrite",
            value_enum,
            default_value_t = OverwriteArg::Skip,
            help = gettext("What to do when the output file already exists")
        )]
        overwrite: OverwriteArg,
        #[arg(
            long,
            conflicts_with = "overwrite",
            help = gettext("Write each output over its own input; an input whose output would be another file is refused")
        )]
        in_place: bool,
        #[arg(value_name = "FILE", required = true, help = gettext("Input files"))]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Remove the metadata (EXIF, IPTC, XMP, comments) of each file by re-encoding it in its own format (headless)"))]
    StripMetadata {
        #[arg(
            long = "overwrite",
            value_enum,
            default_value_t = OverwriteArg::Skip,
            help = gettext("What to do when the output file already exists")
        )]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true, help = gettext("Input files"))]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Resize files (headless). Exactly one mode among --max-edge / --percent / --exact / --fit is required"))]
    Resize {
        #[command(flatten)]
        mode: ResizeModeArgs,
        #[arg(
            long,
            value_enum,
            default_value_t = FilterArg::Lanczos3,
            help = gettext("Interpolation kernel (default: lanczos3)")
        )]
        filter: FilterArg,
        #[arg(long, help = gettext("Target format (optional; keeps the original format if omitted)"))]
        to: Option<String>,
        #[command(flatten)]
        encode: EncodeArgs,
        #[arg(
            long = "overwrite",
            value_enum,
            default_value_t = OverwriteArg::Skip,
            help = gettext("What to do when the output file already exists")
        )]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Rotate files (headless). Right-angle rotations through a re-encode pipeline; `--auto` reads the EXIF Orientation tag and applies the right rotation"))]
    Rotate {
        #[arg(
            long,
            value_enum,
            conflicts_with = "auto",
            help = gettext("Rotation in degrees: 90 | 180 | 270")
        )]
        degrees: Option<RotationArg>,
        #[arg(
            long,
            conflicts_with = "degrees",
            help = gettext("Auto-orient from EXIF (Orientation tag)")
        )]
        auto: bool,
        #[arg(long, help = gettext("Target format (optional; keeps the original format if omitted)"))]
        to: Option<String>,
        #[arg(
            long = "overwrite",
            value_enum,
            default_value_t = OverwriteArg::Skip,
            help = gettext("What to do when the output file already exists")
        )]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Mirror files horizontally or vertically (headless)"))]
    Flip {
        #[arg(long, value_enum, help = gettext("Axis: horizontal | vertical"))]
        axis: FlipAxisArg,
        #[arg(long, help = gettext("Target format (optional)"))]
        to: Option<String>,
        #[arg(long = "overwrite", value_enum, default_value_t = OverwriteArg::Skip)]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Crop a rectangle from images (headless). Use --rect WxH+X+Y, ImageMagick style"))]
    Crop {
        #[arg(
            long,
            help = gettext("Crop geometry in the WxH+X+Y format (e.g. 800x600+100+50)")
        )]
        rect: CropGeom,
        #[arg(long, help = gettext("Target format (optional)"))]
        to: Option<String>,
        #[arg(long = "overwrite", value_enum, default_value_t = OverwriteArg::Skip)]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Extend the canvas around the image (letterbox). Exactly one mode among --size and --aspect is required. The canvas is filled with --bg and the original image is placed by --gravity"))]
    Extent {
        #[command(flatten)]
        size: ExtentSizeArgs,
        #[arg(
            long,
            default_value = "#000000",
            help = gettext("Background color in hexadecimal (#RRGGBB or #RRGGBBAA)")
        )]
        bg: String,
        #[arg(
            long,
            value_enum,
            default_value_t = GravityArg::Center,
            help = gettext("Position of the original image on the extended canvas")
        )]
        gravity: GravityArg,
        #[arg(long, help = gettext("Target format (optional)"))]
        to: Option<String>,
        #[arg(long = "overwrite", value_enum, default_value_t = OverwriteArg::Skip)]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Adjust color/tone (brightness, contrast, saturation, gamma)"))]
    Adjust {
        #[arg(
            long,
            default_value_t = 0,
            allow_negative_numbers = true,
            value_parser = clap::value_parser!(i32).range(-100..=100),
            help = gettext("Brightness -100..100 (0 = no change)")
        )]
        brightness: i32,
        #[arg(
            long,
            default_value_t = 0.0,
            allow_negative_numbers = true,
            value_parser = level_arg,
            help = gettext("Contrast -100..100 (0 = no change)")
        )]
        contrast: f32,
        #[arg(
            long,
            default_value_t = 0.0,
            allow_negative_numbers = true,
            value_parser = level_arg,
            help = gettext("Saturation -100..100 (-100 = gray, 0 = no change)")
        )]
        saturation: f32,
        #[arg(
            long,
            default_value_t = 1.0,
            value_parser = gamma_arg,
            help = gettext("Gamma 0.1..10.0 (< 1 brightens midtones, > 1 darkens)")
        )]
        gamma: f32,
        #[arg(long, help = gettext("Target format (optional)"))]
        to: Option<String>,
        #[arg(long = "overwrite", value_enum, default_value_t = OverwriteArg::Skip)]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Remove the background with local AI (BiRefNet-lite, birefnet-native package). Writes `<name>_nobg.png` (PNG with alpha) next to each image"))]
    RemoveBg {
        #[arg(
            long,
            value_enum,
            default_value_t = ModelArg::BirefnetLite,
            help = gettext("Segmentation model")
        )]
        model: ModelArg,
        #[arg(
            long = "overwrite",
            value_enum,
            default_value_t = OverwriteArg::Skip,
            help = gettext("What to do when `<name>_nobg.png` already exists")
        )]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Increase resolution by 2, 3 or 4. With the realesrgan-native package it uses AI (Real-ESRGAN); without it, Lanczos3. Writes `<name>_<pct>pct.<ext>`"))]
    Upscale {
        #[arg(long, default_value_t = 2, help = gettext("Integer factor (2, 3 or 4)"))]
        factor: u8,
        #[arg(
            long,
            value_enum,
            default_value_t = UpscaleEngineArg::Auto,
            help = gettext("Engine: auto (Real-ESRGAN if installed, otherwise Lanczos3), realesrgan (fails if missing) or lanczos")
        )]
        engine: UpscaleEngineArg,
        #[arg(
            long,
            default_value_t,
            value_enum,
            help = gettext("Overwrite policy for the output file")
        )]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Remove noise and compression artifacts with local AI (SCUNet, scunet-native package). Writes `<name>_denoised.<ext>`"))]
    Denoise {
        #[arg(
            long,
            default_value_t,
            value_enum,
            help = gettext("Overwrite policy for the output file")
        )]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Erase objects: fills the area marked in the mask with local AI (LaMa, lama-native package). Writes `<name>_inpaint.<ext>`"))]
    Inpaint {
        #[arg(
            long,
            value_name = "MASK",
            help = gettext("Mask the same size as the image: white = fill, black = keep (transparent areas are kept)")
        )]
        mask: PathBuf,
        #[arg(
            long,
            default_value_t,
            value_enum,
            help = gettext("Overwrite policy for the output file")
        )]
        overwrite: OverwriteArg,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Create an animated GIF from a sequence of images (headless)"))]
    Animate {
        #[arg(long, short = 'o', help = gettext("Output file (.gif)"))]
        output: PathBuf,
        #[arg(
            long,
            default_value_t = 100,
            help = gettext("Delay between frames in milliseconds (100 ≈ 10 fps)")
        )]
        delay: u32,
        #[arg(
            long,
            default_value_t = 0,
            help = gettext("Number of repetitions: 0 = infinite (default), 1+ = fixed")
        )]
        loop_count: u16,
        #[arg(
            long,
            default_value_t = 10,
            value_parser = clap::value_parser!(i32).range(1..=30),
            help = gettext("Encoder speed 1..30 (higher = faster, worse palette)")
        )]
        speed: i32,
        #[arg(
            long,
            default_value_t,
            value_enum,
            help = gettext("Overwrite policy for the output file")
        )]
        overwrite: OverwriteArg,
        #[arg(value_name = "FRAME", required = true, help = gettext("Frames in order (at least 1)"))]
        frames: Vec<PathBuf>,
    },
    #[command(about = gettext("Process files or folders in parallel from a TOML profile"))]
    Batch {
        #[arg(long, help = gettext("Profile file (.toml)"))]
        profile: PathBuf,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(about = gettext("Install file manager integrations"))]
    InstallIntegrations {
        #[arg(long, conflicts_with = "system", help = gettext("Install in ~/.local/share (default)"))]
        user: bool,
        #[arg(
            long,
            requires = "destdir",
            help = gettext("Stage the system-wide integrations under --destdir (packaging only)")
        )]
        system: bool,
        #[arg(
            long,
            value_name = "PATH",
            requires = "system",
            conflicts_with = "user",
            help = gettext("DESTDIR prefix for packaging (e.g. $pkgdir in the PKGBUILD). Only makes sense together with --system")
        )]
        destdir: Option<PathBuf>,
    },
    #[command(about = gettext("Remove previously installed integrations"))]
    UninstallIntegrations,
    #[command(about = gettext("Convert documents (ODT, DOCX, TXT, MD, RTF, XLSX, PPTX, etc.) to PDF with headless LibreOffice. The output is written next to the source file"))]
    ToPdf {
        #[arg(
            long = "overwrite",
            value_enum,
            default_value_t = OverwriteArg::Skip,
            help = gettext("What to do when `<name>.pdf` already exists")
        )]
        overwrite: OverwriteArg,
        #[arg(
            long,
            default_value_t = 120,
            value_parser = clap::value_parser!(u64).range(1..=3600),
            help = gettext("Maximum time per document, in seconds")
        )]
        timeout: u64,
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
}

/// Background-removal models this build can actually run.
#[derive(ValueEnum, Debug, Clone, Copy, Default)]
#[value(rename_all = "kebab-case")]
enum ModelArg {
    #[default]
    #[value(help = gettext("BiRefNet-lite (the only model available)"))]
    BirefnetLite,
}

#[derive(ValueEnum, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[value(rename_all = "kebab-case")]
enum UpscaleEngineArg {
    #[default]
    #[value(help = gettext("Real-ESRGAN when the realesrgan-native package is installed, otherwise Lanczos3"))]
    Auto,
    #[value(
        alias = "ai",
        alias = "real-esrgan",
        help = gettext("Real-ESRGAN AI (requires realesrgan-native)")
    )]
    Realesrgan,
    #[value(alias = "lanczos3", alias = "cpu", help = gettext("Lanczos3 resampling (no AI)"))]
    Lanczos,
}

fn main() -> std::process::ExitCode {
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--codec-worker") {
        // In the parent's message locale (codec::execute passes it), before
        // the worker starts a thread or reads the input.
        apply_user_locale();
        init_i18n();
        return match codec::worker() {
            Ok(code) => code,
            Err(error) => {
                // The parent quotes this sentence inside its own.
                eprintln!("{}", worker_error_text(&error));
                std::process::ExitCode::FAILURE
            }
        };
    }
    apply_user_locale();
    // Diagnostics only: the commands print their own report on stdout.
    let colour = std::io::IsTerminal::is_terminal(&std::io::stderr())
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(colour)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();

    init_i18n();

    // clap exits with 2 on usage errors; 2 means partial failure here.
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return std::process::ExitCode::from(u8::from(error.use_stderr()));
        }
    };

    codec::configure();
    NOTIFY.store(cli.notify, std::sync::atomic::Ordering::Relaxed);

    // A menu shows no terminal: its commands get a progress window.
    #[cfg(feature = "gui")]
    if cli.notify && cli.command.is_some() {
        return gui::quick_run::run(
            move || match run_and_report(cli) {
                code if code == ExitCode::SUCCESS => Ok(code),
                code => Err(code),
            },
            send_notification,
        );
    }
    run_and_report(cli)
}

fn run_and_report(cli: Cli) -> ExitCode {
    run_command(cli).unwrap_or_else(|error| {
        let message = codec::sanitize_text(&error.to_string());
        eprintln!("bigiris: {message}");
        notify_failure(&message);
        ExitCode::FAILURE
    })
}

fn run_command(cli: Cli) -> color_eyre::Result<ExitCode> {
    if cli.self_test {
        return self_test();
    }

    match cli.command {
        Some(Command::Convert { to, encode, overwrite, in_place, files }) => {
            run_convert(&to, encode.options(), overwrite.into(), in_place, &files)
        }
        Some(Command::StripMetadata { overwrite, files }) => {
            run_strip_metadata(overwrite.into(), &files)
        }
        Some(Command::Resize { mode, filter, to, encode, overwrite, files }) => run_resize(
            mode.into_mode(),
            filter.into(),
            to.as_deref(),
            encode.options(),
            overwrite.into(),
            &files,
        ),
        Some(Command::Rotate { degrees, auto, to, overwrite, files }) => {
            run_rotate(degrees, auto, to.as_deref(), overwrite.into(), &files)
        }
        Some(Command::Flip { axis, to, overwrite, files }) => {
            run_flip(axis.into(), to.as_deref(), overwrite.into(), &files)
        }
        Some(Command::Crop { rect, to, overwrite, files }) => {
            run_crop(rect.rect, to.as_deref(), overwrite.into(), &files)
        }
        Some(Command::Extent { size, bg, gravity, to, overwrite, files }) => run_extent(
            size.into_size(),
            &bg,
            gravity.into(),
            to.as_deref(),
            overwrite.into(),
            &files,
        ),
        Some(Command::Adjust { brightness, contrast, saturation, gamma, to, overwrite, files }) => {
            run_adjust(
                AdjustOps { brightness, contrast, saturation, gamma },
                to.as_deref(),
                overwrite.into(),
                &files,
            )
        }
        Some(Command::RemoveBg { model, overwrite, files }) => {
            run_remove_bg(model, overwrite.into(), &files)
        }
        Some(Command::Upscale { factor, engine, overwrite, files }) => {
            run_upscale(factor, engine, overwrite.into(), &files)
        }
        Some(Command::Denoise { overwrite, files }) => run_denoise(overwrite.into(), &files),
        Some(Command::Inpaint { mask, overwrite, files }) => {
            run_inpaint(&mask, overwrite.into(), &files)
        }
        Some(Command::Animate { output, delay, loop_count, speed, overwrite, frames }) => {
            run_animate(&output, delay, loop_count, speed, overwrite.into(), &frames)
        }
        Some(Command::Batch { profile, files }) => run_batch(&profile, &files),
        Some(Command::InstallIntegrations { destdir, .. }) => run_install(destdir),
        Some(Command::UninstallIntegrations) => run_uninstall(),
        Some(Command::ToPdf { overwrite, timeout, files }) => {
            run_to_pdf(&files, overwrite.into(), std::time::Duration::from_secs(timeout))
        }
        None => dispatch_gui(cli.dialog, &cli.files),
    }
}

/// Set by `--notify`: a file-manager menu started this run.
static NOTIFY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Show a failure on the desktop when the run came from a file-manager menu,
/// where nobody reads stderr: in the run's window when it has one, else as a
/// notification. The details stay on stderr as always.
fn notify_failure(message: &str) {
    if NOTIFY.load(std::sync::atomic::Ordering::Relaxed) && !run_progress::aborted(message) {
        send_notification(message);
    }
}

fn send_notification(message: &str) {
    let shown = codec::close_inherited_descriptors(&mut std::process::Command::new("notify-send"))
        .args(["--app-name=BigIris", "--icon=com.biglinux.Iris", "--"])
        .arg(gettext("BigIris: the operation failed"))
        .arg(message)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if let Err(error) = shown {
        tracing::warn!(%error, "notify-send unavailable; the failure went to stderr only");
    }
}

/// Status of a run in which some files failed (exit status 2).
fn partial_failure() -> ExitCode {
    notify_failure(&gettext("Some files were not processed; see the details in the terminal."));
    ExitCode::from(EXIT_PARTIAL)
}

/// Bind the `bigiris` textdomain to `/usr/share/locale` (the system path
/// where the PKGBUILD installs compiled `.mo` catalogs). Each call returns
/// `Result`; any failure means gettext
/// silently returns source strings — acceptable graceful degrade for a
/// dev `cargo run` where no catalogs are installed yet.
fn init_i18n() {
    let locale_dir =
        std::env::var("BIGIRIS_LOCALE_DIR").unwrap_or_else(|_| "/usr/share/locale".to_owned());
    let _ = gettextrs::bindtextdomain("bigiris", locale_dir);
    let _ = gettextrs::bind_textdomain_codeset("bigiris", "UTF-8");
    let _ = gettextrs::textdomain("bigiris");
}

/// Take the user's locale from the environment, so gettext answers in it,
/// and keep its message locale for the codec workers.
#[expect(unsafe_code, reason = "setlocale is unsafe; it runs here before any thread starts")]
fn apply_user_locale() {
    use gettextrs::LocaleCategory::{LcAll, LcMessages};
    // SAFETY: setlocale is not thread-safe; `main` calls this before it, or
    // anything it calls, starts a thread.
    let messages = unsafe {
        gettextrs::setlocale(LcAll, "");
        gettextrs::setlocale(LcMessages, "")
    };
    if let Some(name) = messages.and_then(|name| String::from_utf8(name).ok()) {
        let language = std::env::var("LANGUAGE").ok();
        codec::set_message_locale(name, language);
    }
}

/// A codec worker's failure as the user reads it: core and `image` errors
/// through [`error_text`], anything else (the worker's own refusals) as is.
/// Never the sandbox's `/input.<ext>`: the parent names the user's file.
fn worker_error_text(error: &color_eyre::Report) -> String {
    use bigimage_core::BigImageError::{Decode, Encode};
    if let Some(core) = error.downcast_ref::<bigimage_core::BigImageError>() {
        return match core {
            Decode { source, .. } | Encode { source, .. } => error_text::image_error_text(source),
            other => error_text::core_error_text(other),
        };
    }
    if let Some(image) = error.downcast_ref::<image::ImageError>() {
        return error_text::image_error_text(image);
    }
    error.to_string()
}

/// Substitute `{name}` placeholders of a translated template in one pass,
/// so a value that itself contains `{…}` (a file name) is never expanded.
pub(crate) fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let value = after.find('}').and_then(|close| {
            let key = &after[..close];
            values.iter().find(|(name, _)| *name == key).map(|(_, value)| (close, *value))
        });
        match value {
            Some((close, value)) => {
                out.push_str(value);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `template` with its `{error}` placeholder replaced by `error`.
fn with_error(template: &str, error: impl std::fmt::Display) -> String {
    fill(template, &[("error", &error.to_string())])
}

fn self_test() -> color_eyre::Result<ExitCode> {
    codec::self_test()?;
    println!(
        "bigiris self-test OK [sandbox + decode]  (bigiris={}+{}  core={}  ai={} [engines={}]  integrations={})",
        env!("CARGO_PKG_VERSION"),
        env!("BIGIRIS_BUILD_ID"),
        bigimage_core::version(),
        bigimage_ai::version(),
        bigimage_ai::engines_compiled(),
        bigimage_integrations::version(),
    );
    Ok(ExitCode::SUCCESS)
}

/// `--target` and the profile `target`.
fn parse_target(value: &str) -> Result<QualityTarget, String> {
    QualityTarget::parse(value).ok_or_else(|| {
        fill(
            &gettext("invalid quality target: {value}; use maximum, balanced or smallest"),
            &[("value", &format!("{value:?}"))],
        )
    })
}

/// `in_place` replaces each input with its output and refuses an input
/// whose output is another file (another format, or no extension), which
/// a replace would clobber.
fn run_convert(
    to: &str,
    opts: EncodeOptions,
    policy: OverwritePolicy,
    in_place: bool,
    files: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    let target = parse_format(to)?;
    let policy = if in_place { OverwritePolicy::Replace } else { policy };
    tracing::info!(?target, ?opts, ?policy, in_place, count = files.len(), "convert");
    let naming = Naming::image(Some(target), policy, OutputSuffix::None);
    run_per_file(files, "convert", naming, |f| {
        // Publishing replaces the link itself and leaves its target as it was.
        if in_place && std::fs::symlink_metadata(f).is_ok_and(|meta| meta.is_symlink()) {
            return Err(bigimage_core::BigImageError::Other(fill(
                &gettext("not converted in place: {path} is a symbolic link"),
                &[("path", &codec::printable_path(f))],
            )));
        }
        let output_extension = match target {
            Format::Pnm => pnm_output_extension(f).unwrap_or("ppm").as_ref(),
            _ => target.output_extension(f),
        };
        if in_place && f.extension() != Some(output_extension) {
            let output = codec::printable_path(&f.with_extension(output_extension));
            return Err(bigimage_core::BigImageError::Other(fill(
                &gettext("not converted in place: the output would be {path}"),
                &[("path", &output)],
            )));
        }
        let report = bigimage_core::convert_file_report(f, None, target, &opts, policy)?;
        note_kept_original(f, report.kept_original);
        Ok(report.outcome)
    })
}

/// A convert to each file's own format: the encoders write no EXIF, IPTC,
/// XMP or comments, and the default options never publish the original
/// bytes when they carry any.
fn run_strip_metadata(policy: OverwritePolicy, files: &[PathBuf]) -> color_eyre::Result<ExitCode> {
    let opts = EncodeOptions::default();
    tracing::info!(?policy, count = files.len(), "strip-metadata");
    let naming = Naming::image(None, policy, OutputSuffix::None);
    run_per_file(files, "strip-metadata", naming, |f| {
        let format = bigimage_core::default_target(f).ok_or_else(|| {
            bigimage_core::BigImageError::UnsupportedFormat(codec::printable_path(f))
        })?;
        let report = bigimage_core::convert_file_report(f, None, format, &opts, policy)?;
        note_kept_original(f, report.kept_original);
        Ok(report.outcome)
    })
}

/// The extension of a PNM output of `input`, by its magic number: core
/// writes gray pixels (P1, P2, P4, P5) as `.pgm` and colour (P3, P6) as
/// `.ppm`. `None` for PAM, whose pixels decide, and for anything else.
fn pnm_output_extension(input: &Path) -> Option<&'static str> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut magic = [0; 2];
    // Non-blocking, so a FIFO named as an input cannot hang the run.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(input)
        .ok()?;
    file.read_exact(&mut magic).ok()?;
    match &magic {
        b"P1" | b"P2" | b"P4" | b"P5" => Some("pgm"),
        b"P3" | b"P6" => Some("ppm"),
        _ => None,
    }
}

/// Same-format conversions publish the original when re-encoding would
/// only make it larger and it carries no metadata.
fn note_kept_original(input: &Path, kept_original: bool) {
    if kept_original {
        // allow-noisy-log: `info` lines are part of the command's report.
        println!(
            "info {}: {}",
            codec::printable_path(input),
            gettext("the original was already smaller; copied without recompression")
        );
    }
}

fn run_resize(
    mode: ResizeMode,
    filter: Filter,
    to: Option<&str>,
    opts: EncodeOptions,
    policy: OverwritePolicy,
    files: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    let target = parse_optional_target(to)?;
    tracing::info!(?mode, ?filter, ?target, ?opts, ?policy, count = files.len(), "resize");
    let naming = Naming::image(target, policy, OutputSuffix::Fixed(mode.filename_suffix()));
    run_per_file(files, "resize", naming, |f| {
        bigimage_core::resize_file(f, mode, filter, target, &opts, policy)
    })
}

/// `--auto` reads each file's EXIF Orientation; otherwise `degrees` is required.
fn run_rotate(
    degrees: Option<RotationArg>,
    auto: bool,
    to: Option<&str>,
    policy: OverwritePolicy,
    files: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    let target = parse_optional_target(to)?;
    if auto {
        tracing::info!(?target, ?policy, count = files.len(), "rotate auto (EXIF)");
        let suffix = OutputSuffix::Fixed(bigimage_core::rotate::AUTO_ROTATE_SUFFIX.into());
        return run_per_file(files, "rotate", Naming::image(target, policy, suffix), |f| {
            bigimage_core::rotate_file_auto(f, target, policy)
        });
    }
    let rotation: Rotation = degrees
        .ok_or_else(|| {
            color_eyre::eyre::eyre!(gettext("rotate: use --degrees 90|180|270 or --auto"))
        })?
        .into();
    tracing::info!(?rotation, ?target, ?policy, count = files.len(), "rotate");
    let suffix = OutputSuffix::Fixed(rotation.filename_suffix().into());
    run_per_file(files, "rotate", Naming::image(target, policy, suffix), |f| {
        bigimage_core::rotate_file(f, rotation, target, policy)
    })
}

fn run_flip(
    axis: FlipAxis,
    to: Option<&str>,
    policy: OverwritePolicy,
    files: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    let target = parse_optional_target(to)?;
    tracing::info!(?axis, ?target, ?policy, count = files.len(), "flip");
    let suffix = OutputSuffix::Fixed(axis.filename_suffix().into());
    run_per_file(files, "flip", Naming::image(target, policy, suffix), |f| {
        bigimage_core::flip_file(f, axis, target, policy)
    })
}

fn run_crop(
    rect: CropRect,
    to: Option<&str>,
    policy: OverwritePolicy,
    files: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    let target = parse_optional_target(to)?;
    tracing::info!(?rect, ?target, ?policy, count = files.len(), "crop");
    let suffix = OutputSuffix::Fixed(rect.filename_suffix());
    run_per_file(files, "crop", Naming::image(target, policy, suffix), |f| {
        bigimage_core::crop_file(f, rect, target, policy)
    })
}

fn run_extent(
    size: ExtentSize,
    bg: &str,
    gravity: Gravity,
    to: Option<&str>,
    policy: OverwritePolicy,
    files: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    let target = parse_optional_target(to)?;
    let background = bigimage_core::parse_hex_color(bg).map_err(|_invalid| {
        let value = format!("{bg:?}");
        let refusal = gettext("invalid --bg: {value}; use #RRGGBB or #RRGGBBAA");
        color_eyre::eyre::eyre!(fill(&refusal, &[("value", &value)]))
    })?;
    let opts = ExtentOptions { size, background, gravity };
    tracing::info!(?opts, ?target, ?policy, count = files.len(), "extent");
    let suffix = match size.filename_suffix() {
        Some(suffix) => OutputSuffix::Fixed(suffix),
        None => OutputSuffix::PerImage(bigimage_core::extent::EXTENT_SUFFIX),
    };
    let naming = Naming::image(target, policy, suffix);
    run_per_file(files, "extent", naming, |f| bigimage_core::extent_file(f, opts, target, policy))
}

fn run_adjust(
    ops: AdjustOps,
    to: Option<&str>,
    policy: OverwritePolicy,
    files: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    let target = parse_optional_target(to)?;
    tracing::info!(?ops, ?target, ?policy, count = files.len(), "adjust");
    let suffix = OutputSuffix::Fixed(ops.filename_suffix());
    run_per_file(files, "adjust", Naming::image(target, policy, suffix), |f| {
        bigimage_core::adjust_file(f, ops, target, policy)
    })
}

fn parse_optional_target(to: Option<&str>) -> color_eyre::Result<Option<Format>> {
    to.map(parse_format).transpose()
}

/// `--to`. The refusal quotes the value: core's reason is English and says
/// no more.
fn parse_format(value: &str) -> color_eyre::Result<Format> {
    Format::parse(value).map_err(|_unsupported| {
        let value = format!("{value:?}");
        color_eyre::eyre::eyre!(with_error(&gettext("invalid target format: {error}"), value))
    })
}

fn run_per_file<F>(
    files: &[PathBuf],
    op_name: &'static str,
    naming: Naming,
    mut op: F,
) -> color_eyre::Result<ExitCode>
where
    F: FnMut(&PathBuf) -> bigimage_core::Result<ConvertOutcome>,
{
    let groups =
        plan_outputs(files, &naming).map_err(|message| color_eyre::eyre::eyre!(message))?;
    let mut written = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    // Outputs of this run, to catch per-image names that still collided.
    let mut outputs = std::collections::HashSet::new();

    run_progress::begin(op_name, groups.iter().map(Vec::len).sum());
    for f in groups.iter().flatten() {
        if codec::cancelled() {
            break;
        }
        run_progress::file(f);
        let result = op(f);
        if bigimage_core::color::take_ignored_profile() {
            note_ignored_profile(f);
        }
        match result {
            Ok(ConvertOutcome::Written { output })
                if matches!(naming.suffix, OutputSuffix::PerImage(_))
                    && !outputs.insert(output.clone()) =>
            {
                failed += 1;
                let output = codec::printable_path(&output);
                let message = fill(
                    &gettext("replaced the output of another input: {path}"),
                    &[("path", &output)],
                );
                run_progress::failed(&message);
                eprintln!("err {}: {message}", codec::printable_path(f));
            }
            Ok(ConvertOutcome::Written { output }) => {
                written += 1;
                println!("ok  {} -> {}", codec::printable_path(f), codec::printable_path(&output));
                run_progress::finished(f, &ConvertOutcome::Written { output });
            }
            Ok(skip @ (ConvertOutcome::Skipped { .. } | ConvertOutcome::Unchanged { .. })) => {
                skipped += 1;
                run_progress::finished(f, &skip);
                println!("skip {} ({})", codec::printable_path(f), skip_note(&skip));
            }
            Err(error) => {
                failed += 1;
                let message = error_text::core_error_text(&error);
                run_progress::failed(&message);
                eprintln!("err {}: {message}", codec::printable_path(f));
            }
        }
    }

    eprintln!("{}", tally(op_name, written, skipped, failed));

    if failed > 0 {
        return Ok(partial_failure());
    }
    Ok(ExitCode::SUCCESS)
}

/// The input's colour profile was malformed and its pixels were used as
/// sRGB; the conversion went on.
fn note_ignored_profile(input: &Path) {
    eprintln!(
        "info {}: {}",
        codec::printable_path(input),
        gettext("the color profile is corrupted; colors were treated as sRGB")
    );
}

/// Why a `skip` line wrote nothing.
fn skip_note(outcome: &ConvertOutcome) -> String {
    match outcome {
        ConvertOutcome::Unchanged { .. } => gettext("nothing would change"),
        ConvertOutcome::Skipped { output } | ConvertOutcome::Written { output } => {
            exists_note(output)
        }
    }
}

/// An existing output kept under `skip`.
fn exists_note(output: &Path) -> String {
    fill(&gettext("already exists: {path}"), &[("path", &codec::printable_path(output))])
}

/// Closing line of a command that processed several files.
fn tally(operation: &str, written: usize, skipped: usize, failed: usize) -> String {
    fill(
        &gettext("{operation}: {written} written, {skipped} skipped, {failed} failed"),
        &[
            ("operation", operation),
            ("written", &written.to_string()),
            ("skipped", &skipped.to_string()),
            ("failed", &failed.to_string()),
        ],
    )
}

fn run_remove_bg(
    model: ModelArg,
    policy: OverwritePolicy,
    files: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    tracing::info!(?model, ?policy, count = files.len(), "remove-bg");
    require_model(&bigimage_ai::background::MODEL)?;
    let naming = Naming::image(Some(Format::Png), policy, OutputSuffix::Fixed("_nobg".into()));
    let groups =
        plan_outputs(files, &naming).map_err(|message| color_eyre::eyre::eyre!(message))?;

    let mut ok = 0usize;
    let mut skipped = 0usize;
    let mut fail = 0usize;
    // Loaded on first use: skipping existing outputs needs no model.
    let mut slot = None;
    run_progress::begin("remove-bg", groups.iter().map(Vec::len).sum());
    for f in groups.iter().flatten() {
        if codec::cancelled() {
            break;
        }
        run_progress::file(f);
        let dest = output_plan::remove_bg_output(f);
        if policy == OverwritePolicy::Skip && dest.exists() {
            skipped += 1;
            println!("skip {} ({})", codec::printable_path(f), exists_note(&dest));
            run_progress::finished(f, &ConvertOutcome::Skipped { output: dest });
            continue;
        }
        let session = match &mut slot {
            Some(session) => session,
            None => {
                let session = bigimage_ai::background::BgSession::new(unless_cancelled)
                    .map_err(|e| color_eyre::eyre::eyre!(error_text::ai_error_text(&e)))?;
                report_device("remove-bg", bigimage_ai::background::device());
                slot.insert(session)
            }
        };
        let result = remove_bg_one(f, dest, policy, session);
        if bigimage_core::color::take_ignored_profile() {
            note_ignored_profile(f);
        }
        if let Ok(outcome) = &result {
            run_progress::finished(f, outcome);
        }
        match result {
            Ok(ConvertOutcome::Written { output }) => {
                ok += 1;
                println!("ok  {} -> {}", codec::printable_path(f), codec::printable_path(&output));
            }
            Ok(skip @ (ConvertOutcome::Skipped { .. } | ConvertOutcome::Unchanged { .. })) => {
                skipped += 1;
                println!("skip {} ({})", codec::printable_path(f), skip_note(&skip));
            }
            Err(error) => {
                fail += 1;
                run_progress::failed(&error);
                eprintln!("err {}: {error}", codec::printable_path(f));
            }
        }
    }
    eprintln!("{}", tally("remove-bg", ok, skipped, fail));
    if fail > 0 {
        return Ok(partial_failure());
    }
    Ok(ExitCode::SUCCESS)
}

/// The error is the translated sentence the report prints.
fn remove_bg_one(
    path: &Path,
    dest: PathBuf,
    policy: OverwritePolicy,
    session: &mut bigimage_ai::background::BgSession,
) -> Result<ConvertOutcome, String> {
    let core = |error| error_text::core_error_text(&error);
    bigimage_core::content::ensure_static(path).map_err(core)?;
    let img =
        bigimage_core::open_image(path).map_err(|error| error_text::image_error_text(&error))?;
    let out_img = session
        .process_with_progress(&img, unless_cancelled)
        .map_err(|error| error_text::ai_error_text(&error))?;
    bigimage_core::save_image(out_img, dest, Format::Png, &EncodeOptions::default(), policy)
        .map_err(core)
}

/// Refuse to start when `model` cannot run: not built in, or its weights
/// package is missing (the message names the package to install).
fn require_model(model: &bigimage_ai::ModelInfo) -> color_eyre::Result<()> {
    match model.availability() {
        bigimage_ai::Availability::Ready => Ok(()),
        bigimage_ai::Availability::NotBuilt => {
            Err(color_eyre::eyre::eyre!(error_text::no_ai_build_message()))
        }
        bigimage_ai::Availability::Missing { path } => Err(color_eyre::eyre::eyre!(fill(
            &gettext(
                "{model} is not installed ({path} does not exist). Install it with: {command}"
            ),
            &[
                ("model", model.name),
                ("path", &codec::printable_path(&path)),
                ("command", &model.install_command()),
            ],
        ))),
        bigimage_ai::Availability::Unreadable { path, error } => Err(color_eyre::eyre::eyre!(
            error_text::weights_unreadable_message(model.name, &path, &error)
        )),
    }
}

/// Say once where a model runs (CPU or which GPU).
fn report_device(op: &str, device: Option<bigimage_ai::Device>) {
    if let Some(device) = device {
        eprintln!("{op}: {device}");
    }
}

/// Stops a model between steps once the run's window was closed.
fn unless_cancelled(_: bigimage_ai::Stage) -> ControlFlow<()> {
    if codec::cancelled() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
}

/// A model error inside a core pipeline, already translated.
fn ai_error(error: bigimage_ai::AiError) -> bigimage_core::BigImageError {
    bigimage_core::BigImageError::Other(error_text::ai_error_text(&error))
}

/// Upscale by 2, 3 or 4: Real-ESRGAN when installed (or asked for), else
/// Lanczos3. Output `<stem>_<pct>pct.<ext>` either way, as before.
fn run_upscale(
    factor: u8,
    engine: UpscaleEngineArg,
    policy: OverwritePolicy,
    files: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    use bigimage_ai::upscale::Method;
    if !(2..=4).contains(&factor) {
        return Err(color_eyre::eyre::eyre!(fill(
            &gettext("invalid factor: {factor}. Use 2, 3 or 4."),
            &[("factor", &factor.to_string())],
        )));
    }
    let method = match engine {
        UpscaleEngineArg::Lanczos => Method::Lanczos,
        UpscaleEngineArg::Realesrgan => {
            require_model(&bigimage_ai::upscale::MODEL)?;
            Method::RealEsrgan
        }
        UpscaleEngineArg::Auto => {
            let method = Method::auto();
            if method == Method::Lanczos {
                eprintln!(
                    "upscale: {}",
                    fill(
                        &gettext("Real-ESRGAN unavailable; using Lanczos3. To use AI: {command}"),
                        &[("command", &bigimage_ai::upscale::MODEL.install_command())],
                    )
                );
            }
            method
        }
    };
    tracing::info!(factor, ?method, ?policy, count = files.len(), "upscale");
    let opts = bigimage_core::EncodeOptions::default();
    if method == Method::Lanczos {
        let mode = ResizeMode::Percent(f32::from(factor) * 100.0);
        let suffix = OutputSuffix::Fixed(mode.filename_suffix());
        return run_per_file(files, "upscale", Naming::image(None, policy, suffix), |f| {
            bigimage_core::resize_file(f, mode, Filter::Lanczos3, None, &opts, policy)
        });
    }
    let suffix = format!("_{}pct", u32::from(factor) * 100);
    let mut reported = false;
    let naming = Naming::image(None, policy, OutputSuffix::Fixed(suffix.clone()));
    run_per_file(files, "upscale", naming, |f| {
        let outcome = bigimage_core::transform_file(f, &suffix, None, &opts, policy, |img| {
            bigimage_ai::upscale::upscale(&img, factor, method, unless_cancelled).map_err(ai_error)
        });
        if !reported && bigimage_ai::upscale::device().is_some() {
            reported = true;
            report_device("upscale", bigimage_ai::upscale::device());
        }
        outcome
    })
}

/// Encoding for denoise and inpaint, which keep the source's format: a
/// lossy one is re-encoded, at the target closest to the source.
fn retouch_options() -> EncodeOptions {
    EncodeOptions { target: QualityTarget::Maximum, ..EncodeOptions::default() }
}

/// Remove noise with SCUNet. Output `<stem>_denoised.<ext>`.
fn run_denoise(policy: OverwritePolicy, files: &[PathBuf]) -> color_eyre::Result<ExitCode> {
    require_model(&bigimage_ai::denoise::MODEL)?;
    tracing::info!(?policy, count = files.len(), "denoise");
    let opts = retouch_options();
    let mut reported = false;
    let naming = Naming::image(None, policy, OutputSuffix::Fixed("_denoised".into()));
    run_per_file(files, "denoise", naming, |f| {
        let outcome = bigimage_core::transform_file(f, "_denoised", None, &opts, policy, |img| {
            bigimage_ai::denoise::denoise(&img, unless_cancelled).map_err(ai_error)
        });
        if !reported && bigimage_ai::denoise::device().is_some() {
            reported = true;
            report_device("denoise", bigimage_ai::denoise::device());
        }
        outcome
    })
}

/// Fill the white area of `mask` with LaMa. Output `<stem>_inpaint.<ext>`.
fn run_inpaint(
    mask: &Path,
    policy: OverwritePolicy,
    files: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    require_model(&bigimage_ai::inpaint::MODEL)?;
    let mask_error = |error: &str| {
        color_eyre::eyre::eyre!(fill(
            &gettext("mask {path}: {error}"),
            &[("path", &codec::printable_path(mask)), ("error", error),],
        ))
    };
    let core = |error| mask_error(&error_text::core_error_text(&error));
    bigimage_core::content::ensure_static(mask).map_err(core)?;
    let mask_image = bigimage_core::open_image(mask)
        .map_err(|error| mask_error(&error_text::image_error_text(&error)))?;
    let mask_image = bigimage_ai::inpaint::mask_from_image(&mask_image);
    let areas = bigimage_ai::inpaint::plans(&mask_image)
        .map_err(|error| mask_error(&error_text::ai_error_text(&error)))?;
    if areas.is_empty() {
        return Err(mask_error(&gettext("marks no area (paint the areas to erase white)")));
    }
    tracing::info!(?mask, ?policy, count = files.len(), "inpaint");
    let opts = retouch_options();
    let mut reported = false;
    let naming = Naming::image(None, policy, OutputSuffix::Fixed("_inpaint".into()));
    run_per_file(files, "inpaint", naming, |f| {
        let outcome = bigimage_core::transform_file(f, "_inpaint", None, &opts, policy, |img| {
            bigimage_ai::inpaint::inpaint(&img, &mask_image, unless_cancelled).map_err(ai_error)
        });
        if !reported && bigimage_ai::inpaint::device().is_some() {
            reported = true;
            report_device("inpaint", bigimage_ai::inpaint::device());
        }
        outcome
    })
}

fn run_animate(
    output: &std::path::Path,
    delay_ms: u32,
    loop_count: u16,
    speed: i32,
    policy: OverwritePolicy,
    frames: &[PathBuf],
) -> color_eyre::Result<ExitCode> {
    let loop_mode = match loop_count {
        0 => LoopMode::Infinite,
        1 => LoopMode::Once,
        n => LoopMode::Finite(n),
    };
    let opts = AnimateOptions { delay_ms, loop_mode, speed };
    tracing::info!(?output, ?opts, ?policy, frames = frames.len(), "animate");
    match bigimage_core::make_gif_with_policy(frames, output, opts, policy) {
        Ok(ConvertOutcome::Written { output }) => {
            let count = fill(&gettext("{count} frame(s)"), &[("count", &frames.len().to_string())]);
            println!("ok  {count} -> {}", codec::printable_path(&output));
            Ok(ExitCode::SUCCESS)
        }
        Ok(skip @ (ConvertOutcome::Skipped { .. } | ConvertOutcome::Unchanged { .. })) => {
            println!("skip animate ({})", skip_note(&skip));
            Ok(ExitCode::SUCCESS)
        }
        // Frames were read but could not be turned into the animation.
        Err(e) => {
            eprintln!("err animate: {}", error_text::core_error_text(&e));
            Ok(partial_failure())
        }
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchProfile {
    /// Target extension/name accepted by `Format::parse`.
    format: String,
    quality: Option<u8>,
    /// maximum | balanced | smallest (or max | small).
    target: Option<String>,
    #[serde(default)]
    progressive: bool,
    #[serde(default)]
    optimize: bool,
    #[serde(default = "default_batch_overwrite")]
    overwrite: String,
    output_dir: Option<PathBuf>,
}

fn default_batch_overwrite() -> String {
    "skip".to_string()
}

fn unreadable(path: &Path, error: &std::io::Error) -> color_eyre::Report {
    color_eyre::eyre::eyre!(fill(
        &gettext("could not read {path}: {error}"),
        &[("path", &codec::printable_path(path)), ("error", &error.to_string())],
    ))
}

fn run_batch(profile: &std::path::Path, inputs: &[PathBuf]) -> color_eyre::Result<ExitCode> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};

    let text = std::fs::read_to_string(profile).map_err(|e| unreadable(profile, &e))?;
    let profile: BatchProfile = toml::from_str(&text).map_err(|e| {
        color_eyre::eyre::eyre!(with_error(&gettext("invalid TOML profile: {error}"), e))
    })?;
    if profile.quality.is_some_and(|quality| !(1..=100).contains(&quality)) {
        return Err(color_eyre::eyre::eyre!(gettext("quality must be between 1 and 100")));
    }
    let format = Format::parse(&profile.format).map_err(|_unsupported| {
        let value = format!("{:?}", profile.format);
        color_eyre::eyre::eyre!(with_error(&gettext("invalid profile format: {error}"), value))
    })?;
    let target = match profile.target.as_deref() {
        None => QualityTarget::default(),
        Some(value) => parse_target(value).map_err(|e| color_eyre::eyre::eyre!("{e}"))?,
    };
    let policy = match profile.overwrite.trim().to_ascii_lowercase().as_str() {
        "skip" => OverwritePolicy::Skip,
        "replace" => OverwritePolicy::Replace,
        "increment" => OverwritePolicy::Increment,
        other => {
            return Err(color_eyre::eyre::eyre!(fill(
                &gettext("invalid overwrite: {value}; use skip, replace or increment"),
                &[("value", &format!("{other:?}"))],
            )));
        }
    };
    let output_plan::BatchFiles { inputs: mut files, earlier_outputs } =
        output_plan::batch_files(inputs, format, profile.output_dir.as_deref(), policy)
            .map_err(|message| color_eyre::eyre::eyre!(message))?;
    files.sort();
    if files.is_empty() {
        return Err(color_eyre::eyre::eyre!(gettext("no images found for the batch")));
    }
    let naming = Naming {
        output_dir: profile.output_dir.clone(),
        extension: Some(format.extension()),
        policy,
        suffix: OutputSuffix::None,
    };
    // Each group shares one destination and runs in order on one worker,
    // which keeps `increment` numbering deterministic.
    let groups =
        plan_outputs(&files, &naming).map_err(|message| color_eyre::eyre::eyre!(message))?;
    // Only now: a refused run leaves no new folder behind.
    if let Some(dir) = &profile.output_dir {
        std::fs::create_dir_all(dir).map_err(|e| {
            color_eyre::eyre::eyre!(fill(
                &gettext("could not create {path}: {error}"),
                &[("path", &codec::printable_path(dir)), ("error", &e.to_string())],
            ))
        })?;
    }

    let total: usize = groups.iter().map(Vec::len).sum();
    let opts = EncodeOptions {
        quality: profile.quality,
        progressive: profile.progressive,
        optimize: profile.optimize,
        target,
        ..EncodeOptions::default()
    };
    let flat: Vec<PathBuf> = groups.iter().flatten().cloned().collect();
    let worker_count = bigimage_core::resources::batch_worker_count(&flat).min(groups.len());
    let groups = Arc::new(groups);
    let output_dir = Arc::new(profile.output_dir);
    let next = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();
    tracing::info!(?format, ?policy, total, worker_count, "batch");

    let workers: Vec<_> = (0..worker_count)
        .map(|_| {
            let groups = groups.clone();
            let output_dir = output_dir.clone();
            let next = next.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some(group) = groups.get(idx) else { break };
                    for input in group {
                        let result = bigimage_core::convert_file_to(
                            input,
                            output_dir.as_deref(),
                            format,
                            &opts,
                            policy,
                        )
                        .map_err(|error| error_text::core_error_text(&error));
                        let ignored_profile = bigimage_core::color::take_ignored_profile();
                        if tx.send((input.clone(), result, ignored_profile)).is_err() {
                            return;
                        }
                    }
                }
            })
        })
        .collect();
    drop(tx);

    let mut ok = 0usize;
    let mut skipped = earlier_outputs.len();
    let mut failed = 0usize;
    for (entry, source) in &earlier_outputs {
        let note = fill(
            &gettext("the output of {path} in this batch"),
            &[("path", &codec::printable_path(source))],
        );
        println!("skip {} ({note})", codec::printable_path(entry));
    }
    for (done, (input, result, ignored_profile)) in rx.into_iter().enumerate() {
        if ignored_profile {
            note_ignored_profile(&input);
        }
        match result {
            Ok(ConvertOutcome::Written { output }) => {
                ok += 1;
                println!(
                    "[{}/{}] ok   {} -> {}",
                    done + 1,
                    total,
                    codec::printable_path(&input),
                    codec::printable_path(&output)
                );
            }
            Ok(skip @ (ConvertOutcome::Skipped { .. } | ConvertOutcome::Unchanged { .. })) => {
                skipped += 1;
                println!(
                    "[{}/{}] skip {} ({})",
                    done + 1,
                    total,
                    codec::printable_path(&input),
                    skip_note(&skip)
                );
            }
            Err(error) => {
                failed += 1;
                eprintln!(
                    "[{}/{}] error {}: {error}",
                    done + 1,
                    total,
                    codec::printable_path(&input)
                );
            }
        }
    }
    for worker in workers {
        if worker.join().is_err() {
            failed += 1;
            eprintln!("err batch: {}", gettext("a worker ended unexpectedly"));
        }
    }
    eprintln!("{}", tally("batch", ok, skipped, failed));
    if failed > 0 {
        return Ok(partial_failure());
    }
    Ok(ExitCode::SUCCESS)
}

/// Convert each file to PDF with `soffice --headless --convert-to pdf`, next
/// to its source: the office formats LibreOffice reads, which BigOCRPDF
/// (images and existing PDFs only) does not cover.
fn run_to_pdf(
    files: &[PathBuf],
    policy: OverwritePolicy,
    timeout: std::time::Duration,
) -> color_eyre::Result<ExitCode> {
    tracing::info!(?policy, ?timeout, count = files.len(), "to-pdf");
    // Checked once, so a missing LibreOffice is one error, not one per file.
    let soffice_path = which_soffice().ok_or_else(|| {
        color_eyre::eyre::eyre!(gettext(
            "LibreOffice (`soffice`) not found in PATH. Install `libreoffice-fresh` (recommended) or `libreoffice-still` (e.g. `sudo pacman -S libreoffice-fresh`)."
        ))
    })?;
    let naming =
        Naming { output_dir: None, extension: Some("pdf"), policy, suffix: OutputSuffix::None };
    let groups =
        plan_outputs(files, &naming).map_err(|message| color_eyre::eyre::eyre!(message))?;

    let mut ok = 0usize;
    let mut skipped = 0usize;
    let mut fail = 0usize;
    run_progress::begin("to-pdf", groups.iter().map(Vec::len).sum());
    for file in groups.iter().flatten() {
        if codec::cancelled() {
            break;
        }
        run_progress::file(file);
        let result = to_pdf_one(&soffice_path, file, policy, timeout);
        if let Ok(outcome) = &result {
            run_progress::finished(file, outcome);
        }
        match result {
            Ok(ConvertOutcome::Written { output }) => {
                ok += 1;
                println!(
                    "ok  {} -> {}",
                    codec::printable_path(file),
                    codec::printable_path(&output)
                );
            }
            Ok(skip @ (ConvertOutcome::Skipped { .. } | ConvertOutcome::Unchanged { .. })) => {
                skipped += 1;
                println!("skip {} ({})", codec::printable_path(file), skip_note(&skip));
            }
            Err(e) => {
                fail += 1;
                let message = codec::sanitize_text(&e.to_string());
                run_progress::failed(&message);
                eprintln!("err {}: {message}", codec::printable_path(file));
            }
        }
    }
    eprintln!("{}", tally("to-pdf", ok, skipped, fail));
    if fail > 0 {
        return Ok(partial_failure());
    }
    Ok(ExitCode::SUCCESS)
}

/// Convert one document in a private LibreOffice profile and a private
/// output folder, then publish the PDF with the overwrite policy.
///
/// soffice exits 0 when it cannot load a document or when another instance
/// owns the profile, so success means "a PDF exists in the private
/// staging folder", not the status.
fn to_pdf_one(
    soffice: &Path,
    file: &Path,
    policy: OverwritePolicy,
    timeout: std::time::Duration,
) -> color_eyre::Result<ConvertOutcome> {
    use color_eyre::eyre::eyre;
    use std::os::unix::process::CommandExt;
    // Absolute paths: a relative name such as `-doc.txt` would be an option.
    // Not canonical: a symlink keeps its own name and folder for the PDF,
    // matching how the outputs were planned.
    let io = |error: std::io::Error| eyre!(error_text::io_error_text(&error));
    let file = std::path::absolute(file).map_err(io)?;
    if !file.is_file() {
        return Err(eyre!(gettext("not a regular file")));
    }
    let dir = file.parent().unwrap_or(Path::new("/"));
    let stem = file.file_stem().ok_or_else(|| eyre!(gettext("invalid file name")))?;
    let mut name = stem.to_os_string();
    name.push(".pdf");
    let destination = dir.join(&name);
    if policy == OverwritePolicy::Skip && destination.exists() {
        return Ok(ConvertOutcome::Skipped { output: destination });
    }
    // Same folder as the destination, so publishing is an atomic rename.
    let staging =
        tempfile::Builder::new().prefix(".bigiris-pdf-").tempdir_in(dir).map_err(|e| {
            let error = error_text::io_error_text(&e);
            eyre!(with_error(&gettext("could not write in the document's folder: {error}"), error))
        })?;
    let profile = tempfile::Builder::new().prefix("bigiris-soffice-").tempdir().map_err(|e| {
        let error = error_text::io_error_text(&e);
        eyre!(with_error(&gettext("could not create a temporary folder: {error}"), error))
    })?;
    let soffice_failed = |e: std::io::Error| {
        let error = error_text::io_error_text(&e);
        eyre!(with_error(&gettext("could not run soffice: {error}"), error))
    };
    let mut child = codec::close_inherited_descriptors(&mut std::process::Command::new(soffice))
        .arg(format!("-env:UserInstallation={}", file_url(profile.path())))
        .args(["--headless", "--norestore", "--nolockcheck", "--convert-to", "pdf", "--outdir"])
        .arg(staging.path())
        .arg(&file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // soffice forks soffice.bin; a group lets the timeout reach both.
        .process_group(0)
        .spawn()
        .map_err(soffice_failed)?;
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(soffice_failed)? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let group = rustix::process::Pid::from_child(&child);
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            let _ = child.wait();
            return Err(eyre!(fill(
                &gettext("soffice exceeded the {seconds} s limit"),
                &[("seconds", &timeout.as_secs().to_string())],
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let produced = staging.path().join(&name);
    // The staging folder is new and private, so anything there is fresh;
    // no mtime comparison, which clock skew on NFS/SMB would break.
    let produced_pdf =
        std::fs::symlink_metadata(&produced).is_ok_and(|meta| meta.is_file() && meta.len() > 0);
    if !produced_pdf {
        return Err(eyre!(fill(
            &gettext("soffice did not produce the PDF ({status})"),
            &[("status", &codec::exit_status_text(status))],
        )));
    }
    bigimage_core::publish_finished_file(&produced, destination, policy)
        .map_err(|error| eyre!(error_text::core_error_text(&error)))
}

/// `file://` URL for a local path, percent-encoding everything but RFC 3986
/// unreserved characters and `/`.
fn file_url(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut url = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

/// `soffice`, LibreOffice's command name on every distribution, from `PATH`.
fn which_soffice() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("soffice");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// `--system` requires `--destdir`: a package stages the system-wide files and
/// owns them, so nothing outside a package writes `/usr/share`.
fn run_install(destdir: Option<PathBuf>) -> color_eyre::Result<ExitCode> {
    let report = match destdir {
        Some(dir) => {
            tracing::info!(destdir = %dir.display(), "install-integrations (destdir)");
            bigimage_integrations::install_to_destdir(&dir)
        }
        None => {
            let scope = bigimage_integrations::Scope::User;
            tracing::info!(?scope, "install-integrations");
            bigimage_integrations::install(scope).map_err(|e| {
                color_eyre::eyre::eyre!(with_error(&gettext("installation failed: {error}"), e))
            })?
        }
    };
    print_install_report(
        &report,
        &gettext("installed"),
        &gettext("installed in total: {files} file(s) in {managers} file manager(s)"),
    );
    if report.is_success() { Ok(ExitCode::SUCCESS) } else { Ok(partial_failure()) }
}

fn run_uninstall() -> color_eyre::Result<ExitCode> {
    // Uninstall always runs against the user scope for now; a system-level
    // uninstall would require root and typically the distro package handles
    // it via `makepkg` / `.install` hooks.
    let scope = bigimage_integrations::Scope::User;
    tracing::info!(?scope, "uninstall-integrations");
    let report = bigimage_integrations::uninstall(scope)
        .map_err(|e| color_eyre::eyre::eyre!(with_error(&gettext("removal failed: {error}"), e)))?;
    print_install_report(
        &report,
        &gettext("removed"),
        &gettext("removed in total: {files} file(s) in {managers} file manager(s)"),
    );
    if report.is_success() { Ok(ExitCode::SUCCESS) } else { Ok(partial_failure()) }
}

/// `done` is the status of a manager whose files were written or removed;
/// `summary` takes `{files}` and `{managers}`.
fn print_install_report(report: &bigimage_integrations::Report, done: &str, summary: &str) {
    for outcome in &report.outcomes {
        let status = if outcome.error.is_some() {
            gettext("FAILED")
        } else if outcome.packaged {
            // The package ships it system-wide: nothing personal was written
            // and stale copies from earlier user installs were removed.
            // Without this it read "unchanged", as if install were a no-op.
            gettext("provided by the package")
        } else if outcome.files.is_empty() {
            if outcome.detected { gettext("unchanged") } else { gettext("skipped") }
        } else {
            done.to_owned()
        };
        let detected = if outcome.detected { gettext("detected") } else { gettext("not in PATH") };
        let files =
            fill(&gettext("{count} file(s)"), &[("count", &format!("{:>2}", outcome.files.len()))]);
        println!("  {:<22}  [{status}]  {files}  ({detected})", outcome.fm.display_name());
        if let Some(err) = &outcome.error {
            eprintln!("    -> {}", codec::sanitize_text(&err.clone()));
        }
    }
    let kept = report.outcomes.iter().flat_map(|outcome| &outcome.kept);
    for path in kept.chain(&report.app_files_kept) {
        let path = codec::printable_path(path);
        println!(
            "  {}",
            fill(&gettext("kept, not written by BigIris: {path}"), &[("path", &path)])
        );
    }
    for path in &report.app_files_removed {
        let path = codec::printable_path(path);
        println!(
            "  {}",
            fill(&gettext("removed, the package provides it: {path}"), &[("path", &path)])
        );
    }
    for error in &report.app_errors {
        eprintln!("  {}", codec::sanitize_text(&with_error(&gettext("FAILED: {error}"), error)));
    }
    eprintln!(
        "{}",
        fill(
            summary,
            &[
                ("files", &report.files_touched().to_string()),
                ("managers", &report.outcomes.len().to_string()),
            ],
        )
    );
}

fn dispatch_gui(dialog: Option<Dialog>, files: &[PathBuf]) -> color_eyre::Result<ExitCode> {
    #[cfg(not(feature = "gui"))]
    {
        if let Some(d) = dialog {
            eprintln!(
                "{}",
                fill(
                    &gettext(
                        "warning: this build lacks the `gui` feature. Dialog '{dialog}' ignored (rebuild with --features gui)."
                    ),
                    &[("dialog", &format!("{d:?}"))],
                )
            );
        } else if files.is_empty() {
            eprintln!(
                "{}",
                gettext(
                    "warning: this build lacks the `gui` feature. Viewer unavailable (rebuild with --features gui)."
                )
            );
        } else {
            eprintln!(
                "{}",
                gettext(
                    "warning: this build lacks the `gui` feature. Viewer unavailable; files received:"
                )
            );
            for f in files {
                eprintln!("  - {}", codec::printable_path(f));
            }
        }
        Ok(ExitCode::SUCCESS)
    }

    #[cfg(feature = "gui")]
    {
        // Leave one core to the desktop while a model runs (the CLI uses
        // them all).
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        bigimage_ai::set_threads(cores.saturating_sub(1).max(1));
        let code = match dialog {
            Some(Dialog::Convert) => gui::run_convert_dialog(files.to_vec()),
            Some(Dialog::Resize) => gui::run_resize_dialog(files.to_vec()),
            Some(Dialog::Rotate) => gui::run_rotate_dialog(files.to_vec()),
            Some(Dialog::Flip) => gui::run_flip_dialog(files.to_vec()),
            Some(Dialog::Adjust) => gui::run_adjust_dialog(files.to_vec()),
            Some(Dialog::Metadata) => gui::run_metadata_dialog(files.to_vec()),
            Some(Dialog::Compare) => gui::run_compare_dialog(files.to_vec()),
            Some(Dialog::Animate) => gui::run_animate_dialog(files.to_vec()),
            Some(Dialog::RemoveBg) => gui::run_remove_bg_dialog(files.to_vec()),
            Some(Dialog::Crop) => gui::run_crop_dialog(files.to_vec()),
            Some(Dialog::Extent) => gui::run_extent_dialog(files.to_vec()),
            Some(Dialog::Upscale) => gui::run_upscale_dialog(files.to_vec()),
            Some(Dialog::Batch) => gui::run_batch_dialog(files.to_vec()),
            None => gui::run_viewer(files.to_vec()),
        };
        // GApplication statuses fit in a byte; anything else is a failure.
        Ok(u8::try_from(code).map_or(ExitCode::FAILURE, ExitCode::from))
    }
}
