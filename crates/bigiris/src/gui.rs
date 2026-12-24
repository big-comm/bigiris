// SPDX-License-Identifier: GPL-3.0-or-later
//! Viewer "Íris" — GTK4 + libadwaita, tuned for Plasma and other Linux
//! desktops.
//!
//! MVP+zoom/pan: `gtk::Picture` wrapped in `gtk::ScrolledWindow`. `Fit` mode
//! uses `ContentFit::Contain` and lets the picture ride the viewport; the
//! moment the user zooms, we switch to `Fill` with an explicit size request
//! so the scroll view can give actual scrollbars and pan behavior.
//!
//! The viewing surface stays intentionally quiet; advanced editing and
//! batch tools live behind the menu and the folder workflow.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use adw::prelude::*;
use gettextrs::gettext;
use gtk::{gdk, gio, glib, graphene};
use gtk4 as gtk;
use libadwaita as adw;

use crate::error_text::{
    ai_error_text, core_error_text, image_error_text, missing_model_message, no_ai_build_message,
    weights_unreadable_message,
};

mod package_install;
mod previews;
mod transfers;
mod viewer;
mod wallpaper;
mod zoom;
use package_install::{
    connect_install, install_button, installer_available, missing_packages, show_install_button,
};
use previews::{
    PreviewDebounce, build_preview_column, dynamic_image_to_texture, prepare_dialog,
    refresh_preview,
};
#[cfg(test)]
use zoom::anchor_axis;
use zoom::{PendingZoom, adjust_zoom, apply_zoom, set_zoom, zoom_in, zoom_out};

const APP_ID: &str = "com.biglinux.Iris";
const ZOOM_STEP: f64 = 1.25;
const MIN_ZOOM: f64 = 0.05;
const MAX_ZOOM: f64 = 32.0;
/// Top-of-window reveal zone for the header bar, in pixels.
const TOP_EDGE_PX: f64 = 60.0;
/// Bottom-of-window reveal zone for the film strip, in pixels. Slightly
/// taller than the strip itself (96 px) so the user can "catch" it.
const BOTTOM_EDGE_PX: f64 = 110.0;
/// Hide delay for header / strip after the cursor leaves the edge zone.
const DEFAULT_EDGE_HIDE_MS: u64 = 1500;
/// OSD pill visible duration after a nav/zoom pulse, mpv-style.
const OSD_PULSE_MS: u64 = 1200;
/// How long a save notice about dropped metadata stays on screen.
const OSD_NOTICE_MS: u64 = 6000;
/// Idle time before the cursor itself blinks out (mouse still, no key).
const CURSOR_HIDE_MS: u64 = 2000;
/// Slideshow step between auto-advances (Space toggles).
/// Pixels a secondary click may move and still open the context menu.
const CONTEXT_CLICK_SLOP: f64 = 8.0;
const DEFAULT_SLIDESHOW_INTERVAL_S: u32 = 5;

/// CSS applied app-wide. Theater is on by default for images (see
/// `build_window`); T removes the `.theater` class and restores the
/// Adwaita chrome.
const THEATER_CSS: &str = "
.theater { background-color: #101216; }
/* The canvas is dark in either color scheme, so the chrome drawn on it
   (header, error page, loading notices) takes the dark palette's colors.
   Dialogs sit beside the window content, not in it, and keep the scheme. */
.theater .viewer-chrome {
    color: #ffffff;
    --window-bg-color: #222226;
    --window-fg-color: #ffffff;
    --headerbar-bg-color: #2e2e32;
    --headerbar-fg-color: #ffffff;
    --headerbar-backdrop-color: #222226;
}
.film-strip-bar { border-radius: 14px; background-color: rgba(0, 0, 0, 0.6); }
.film-strip { padding: 6px; }
.film-strip button {
    padding: 0; min-height: 0; min-width: 0;
    border-radius: 8px; opacity: 0.6; transition: opacity 150ms ease-out;
}
.film-strip button:hover, .film-strip button:focus-visible { opacity: 1; }
.film-strip button.active-thumb {
    opacity: 1;
    outline: 2px solid @accent_color;
    outline-offset: 2px;
}
.histogram-overlay { border-radius: 12px; }
.viewer-loading { padding: 12px; border-radius: 8px; background: @window_bg_color; color: @window_fg_color; }
.plasma headerbar button { border-radius: 6px; }
.plasma .suggested-action { border-radius: 6px; }
/* The editing panel takes room from the picture: keep that room dark. */
.theater .viewer-canvas { background-color: #101216; }
.edit-panel { border-radius: 14px; background-color: rgba(24, 26, 31, 0.78); color: white; }
.edit-panel .edit-section-title { font-weight: 700; font-size: 0.85em; opacity: 0.7; }
.edit-panel scale { padding-top: 2px; padding-bottom: 2px; }
";

/// Side of each square film-strip cell, in logical pixels.
const THUMB_EDGE: u32 = 64;

const fn n_(text: &'static str) -> &'static str {
    text
}

fn translated_strings(source: &[&str]) -> gtk::StringList {
    let translated: Vec<String> = source.iter().map(|text| gettext(*text)).collect();
    gtk::StringList::new(&translated.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Accessible name for a drop-down without a visible label. GTK names a
/// combo box after its selected item and ignores its `label` property, so
/// the name comes from this hidden label, which the caller places beside it.
fn name_drop_down(drop_down: &gtk::DropDown, name: &str) -> gtk::Label {
    let label = gtk::Label::builder().label(name).visible(false).build();
    drop_down.update_relation(&[gtk::accessible::Relation::LabelledBy(&[label.upcast_ref()])]);
    label
}

/// Start the viewer event loop. Returns the exit code GTK produced.
pub fn run_viewer(files: Vec<PathBuf>) -> i32 {
    // NON_UNIQUE: a single D-Bus instance drops the activation of a viewer
    // that opens while another BigIris window is closing, so each `bigiris`
    // runs as its own process with its own event loop.
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();

    // Opening must feel instant: the requested image decodes while GTK
    // starts and the window is built, and the folder scan (arrows, film
    // strip) runs in the background off the GTK thread. A file manager
    // passes a single path, so the scan is what enables navigation.
    let preload = files.first().map(|first| {
        let loader = ViewerLoader::new();
        loader.request(LoadRequest {
            generation: 1,
            path: first.clone(),
            ops: Vec::new(),
            max_pixels: None,
            clean: None,
        });
        loader
    });
    let folder = (files.len() == 1).then(|| {
        let input = files.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let scan = gio::spawn_blocking(move || expand_to_folder_cancellable(input, &worker_cancel));
        (scan, cancel)
    });
    let startup = RefCell::new(Some((files, preload, folder)));
    app.connect_activate(move |app| {
        install_theater_css();
        let Some((files, preload, folder)) = startup.borrow_mut().take() else { return };
        let (window, state) = build_window_preloaded(app, Rc::new(files), 0, preload);
        window.present();
        let Some((scan, cancel)) = folder else { return };
        window.connect_unrealize(move |_| cancel.store(true, Ordering::Release));
        // Awaited instead of polled: nothing wakes the loop until the scan ends.
        glib::MainContext::default().spawn_local(async move {
            let Ok((files, index)) = scan.await else { return };
            if let Some(state) = state.upgrade() {
                adopt_folder(&state, files, index);
            }
        });
    });

    // Empty argv: clap already consumed the interesting bits and we don't want
    // GTK to re-parse our positional file paths as GIO URLs.
    let code = app.run_with_args::<&str>(&[]);
    i32::from(u8::from(code))
}

/// For a single file, every image in its folder in natural order and that
/// file's index; an explicit selection, or any failure, keeps the input.
#[cfg(test)]
fn expand_to_folder(files: Vec<PathBuf>) -> (Vec<PathBuf>, usize) {
    expand_to_folder_cancellable(files, &AtomicBool::new(false))
}
fn expand_to_folder_cancellable(files: Vec<PathBuf>, cancel: &AtomicBool) -> (Vec<PathBuf>, usize) {
    if files.len() != 1 {
        return (files, 0);
    }

    let target = &files[0];
    if !target.is_file() {
        return (files, 0);
    }

    // A bare file name ("photo.png") has an empty parent, which read_dir
    // cannot read: the folder is the current one.
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => return (files, 0),
    };

    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (files, 0);
    };

    let mut siblings = Vec::new();
    for entry in entries {
        if cancel.load(Ordering::Acquire) {
            return (files, 0);
        }
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if is_viewable(&path) && path.is_file() {
            siblings.push(path);
        }
        if siblings.len() > 50_000 {
            tracing::warn!("folder holds more than 50,000 images; opening only the requested one");
            return (files, 0);
        }
    }

    if siblings.len() < 2 {
        return (files, 0);
    }

    siblings.sort_by(|a, b| {
        let an = a.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let bn = b.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // Names that differ only in case fall back to the raw name, so the
        // order never depends on read_dir's.
        natural_cmp(&an, &bn).then_with(|| an.cmp(&bn))
    });

    // The file manager may pass a symlink or a relative path that differs
    // from what read_dir returns, so the canonical path decides.
    let canonical_target = target.canonicalize().ok();
    let found = siblings.iter().position(|path| {
        path == target
            || (canonical_target.as_ref().is_some_and(|p| p.file_name() == path.file_name())
                && path.canonicalize().ok() == canonical_target)
    });

    match found {
        Some(idx) => (siblings, idx),
        None => (files, 0),
    }
}

/// Whether the extension names a format [`bigimage_core::Format`] opens.
/// Sniffing every file would cost a read per folder entry just to build the
/// list; a file with a misleading extension still opens when it is the one
/// requested, since [`bigimage_core::open_image`] sniffs the content.
fn is_viewable(path: &Path) -> bool {
    path.extension().and_then(bigimage_core::Format::from_extension).is_some()
}

/// Compares runs of digits as numbers, so `2.png` sorts before `10.png` as
/// in numbered camera files (`IMG_2.jpg`). Of two equal numbers, the one
/// with fewer leading zeros comes first: `7` before `007`.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (mut i, mut j) = (0usize, 0usize);

    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let start_a = i;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            let start_b = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }

            let num_a: String = a[start_a..i].iter().collect();
            let num_b: String = b[start_b..j].iter().collect();
            let trim_a = num_a.trim_start_matches('0');
            let trim_b = num_b.trim_start_matches('0');

            // Without leading zeros, more digits means a larger number.
            let ord = trim_a.len().cmp(&trim_b.len()).then_with(|| trim_a.cmp(trim_b));
            if ord != Ordering::Equal {
                return ord;
            }
            let ord = num_a.len().cmp(&num_b.len());
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ca = a[i].to_lowercase().next().unwrap_or(a[i]);
            let cb = b[j].to_lowercase().next().unwrap_or(b[j]);
            let ord = ca.cmp(&cb);
            if ord != Ordering::Equal {
                return ord;
            }
            i += 1;
            j += 1;
        }
    }

    (a.len() - i).cmp(&(b.len() - j))
}

/// Mutable viewer state shared between the window and its controllers.
///
/// The UI is edge-triggered: cursor near the top reveals the header,
/// near the bottom reveals the film strip, and nav/zoom pulses the OSD.
/// Everywhere else is pure image, so timers are kept per-zone.
struct ViewerState {
    files: Rc<Vec<PathBuf>>,
    idx: usize,
    picture: gtk::Picture,
    scroller: gtk::ScrolledWindow,
    title: adw::WindowTitle,
    /// Weak gobject ref to the owning window. Stored as `WeakRef` (not
    /// a strong `adw::ApplicationWindow`) to break the strong-ref cycle
    /// `window → controllers → closures → Rc<state> → state.window →
    /// window`. Use [`ViewerState::window`] for a strong handle when a
    /// callback runs (the window is always alive at that point); use
    /// `window_weak.upgrade()` directly only when you need the
    /// `Option<...>` semantics for graceful no-ops post-close.
    window_weak: glib::WeakRef<adw::ApplicationWindow>,
    zoom: ZoomState,
    texture: Option<gdk::Texture>,
    zoom_pointer: Option<(f64, f64)>,
    pending_zoom: Option<PendingZoom>,
    zoom_source: Option<gtk::TickCallbackId>,
    /// Natural pixel dimensions of the currently-loaded image.
    natural: (u32, u32),
    /// Toolbar view holding the header bar; revealed/hidden by edge-reveal.
    toolbar_view: adw::ToolbarView,
    /// Bottom-center OSD revealer (mpv-style pill: name · idx · zoom).
    osd_revealer: gtk::Revealer,
    /// Label inside the OSD revealer.
    osd_label: gtk::Label,
    /// Film strip revealer (SlideUp). Separate from OSD so each zone has
    /// its own lifecycle.
    strip_revealer: gtk::Revealer,
    /// Film strip scrolled container (hidden when files.len() < 2).
    film_strip_scroll: gtk::ScrolledWindow,
    /// One button per file so we can flip `.active-thumb` on navigation.
    film_strip_buttons: Vec<gtk::Button>,
    /// File each of `film_strip_buttons` shows, so a rebuilt page keeps
    /// the thumbnails it already has.
    film_strip_paths: Vec<PathBuf>,
    film_strip_start: usize,
    /// Index the strip last highlighted and centered, so repeated refreshes
    /// for the same image (zoom steps, edge reveals) do no work.
    film_strip_active: Option<usize>,
    film_strip_box: gtk::Box,
    thumbnail_cancel: Arc<AtomicBool>,
    /// When true (accessibility override), chrome stays pinned visible.
    ui_pinned: bool,
    autohide_ui: bool,
    autohide_delay_ms: u64,
    slideshow_interval_s: u32,
    /// Theater mode darkens the chrome around the picture, no fullscreen.
    /// Enabled by default — the photo-viewer paradigm.
    theater_enabled: bool,
    /// Pending hide timers, one per zone, so each fades on its own clock.
    top_hide_source: Option<glib::SourceId>,
    bottom_hide_source: Option<glib::SourceId>,
    osd_hide_source: Option<glib::SourceId>,
    cursor_hide_source: Option<glib::SourceId>,
    /// Last pointer motion. The cursor timer is armed once and, when it
    /// fires early, re-arms for the remaining time, instead of being
    /// destroyed and recreated on every motion event.
    last_motion: std::time::Instant,
    cursor_hidden: bool,
    /// Edge zone the pointer rests in. Its controls stay while it is there.
    pointer_zone: Option<EdgeZone>,
    /// A menu of the header bar is open.
    header_menu_open: bool,
    /// Menu of a secondary click on the picture.
    context_menu: gtk::PopoverMenu,
    /// Slideshow auto-advance tick (Space toggles). `None` = stopped.
    slideshow_source: Option<glib::SourceId>,
    /// Histogram overlay, hidden until `G` toggles it.
    histogram_area: gtk::DrawingArea,
    /// RGB histogram of the shown image: `[0..256]=R, [256..512]=G, [512..768]=B`.
    histogram: [u32; 768],
    /// Current zoom level shown in the header, e.g. "23%".
    zoom_level: gtk::Label,
    /// Switches between the start page, the picture and the error page.
    stack: gtk::Stack,
    error_page: adw::StatusPage,
    /// Invisible pixels that keep the neighbors uploaded to the GPU.
    warm_slots: [gtk::Image; 2],
    /// Decode and edit rendering happen away from GTK's main loop. A
    /// generation token makes rapid navigation discard stale results.
    loader: ViewerLoader,
    load_generation: u64,
    /// Decodes the previous and next files while the current one is on
    /// screen, so arrow keys switch without waiting for a decode.
    prefetcher: ViewerLoader,
    /// File the prefetcher is decoding right now.
    prefetching: Option<PathBuf>,
    /// The current file and its neighbors, ready to show.
    frame_cache: Vec<CachedFrame>,
    /// The current file as it is on disk, kept while edits are on screen:
    /// turning these pixels is much faster than decoding the file again.
    clean_frame: Option<CachedFrame>,
    /// Files too large to keep in memory ahead of time.
    prefetch_skip: Vec<PathBuf>,
    /// False while the current file is still being decoded; prefetching
    /// waits so it never competes with the image the user asked for.
    current_ready: bool,
    /// File whose unedited pixels `texture` holds. The film strip reuses
    /// the texture for the current cell only when it matches: `texture`
    /// still shows the previous image while the next one is decoding.
    shown_path: Option<PathBuf>,
    /// The current file is the one the prefetcher is already decoding, so
    /// its result is shown instead of decoding the same file twice.
    awaiting_prefetch: bool,
    /// Thumbnails wait for the first image so they never compete with it.
    first_frame_shown: bool,
    deferred_thumbnails: Option<Box<dyn FnOnce()>>,
    /// Only shown while edits are written to disk; loading shows nothing.
    loading_spinner: adw::Spinner,
    /// The open properties window, so repeated clicks on `i` reuse it.
    /// The modification time is part of the key: after an in-place save
    /// the same path describes different pixels and metadata.
    props_dialog: Option<(adw::ApplicationWindow, PathBuf, Option<std::time::SystemTime>)>,
    /// Unsaved edits applied in memory over the decoded image; empty when
    /// the file is unchanged. `Ctrl+S` writes and clears them, and
    /// navigation is blocked while any remain.
    pending_ops: Vec<EditOp>,
    /// Operations removed by Undo, available to Redo until a new edit or
    /// navigation invalidates the branch.
    redo_ops: Vec<EditOp>,
    /// Progress and Cancel shown while the decode thread runs a heavy tool
    /// again because the edit cache lacks its result.
    heavy_render: gtk::Box,
    /// Edit history (pending, redo) that was on screen before that render;
    /// Cancel returns to it.
    heavy_restore: Option<(Vec<EditOp>, Vec<EditOp>)>,
    /// True while an atomic encode is running off the GTK thread.
    saving: bool,
    /// Inline crop widgets and, while cropping, the active selection.
    crop_ui: viewer::crop::CropUi,
    crop: Option<viewer::crop::CropSession>,
    /// Editing side panel widgets and its live state (sliders, previews).
    edit_ui: viewer::edit_panel::EditPanelUi,
    edit: viewer::edit_panel::EditPanelState,
}

/// An in-memory edit: the file is untouched until `Ctrl+S`, and `•` marks
/// the title meanwhile. Edits accumulate in `ViewerState::pending_ops` and
/// are replayed over the original decode on every push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditOp {
    RotateCw,
    RotateCcw,
    Rotate180,
    FlipH,
    FlipV,
    /// Keep `w`×`h` pixels from `(x, y)` of the image as edited so far.
    Crop {
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    },
    /// Brightness, contrast, saturation and gamma (in hundredths), as the
    /// editing panel's sliders set them. A run of consecutive `Adjust`
    /// operations is worth only its last one (see `viewer::edits`).
    Adjust {
        brightness: i32,
        contrast: i32,
        saturation: i32,
        gamma_pct: u32,
    },
    /// Resample to exactly `w`×`h` pixels with Lanczos3.
    Resize {
        w: u32,
        h: u32,
    },
    /// Turn by `tenths` of a degree (clockwise) and crop to the largest
    /// rectangle inside, so no empty corner is left. Consecutive
    /// `Straighten` operations are worth only their last one.
    Straighten {
        tenths: i32,
    },
    /// Cut the subject out with the local BiRefNet model (alpha channel).
    RemoveBackground,
    /// Enlarge by an integer factor: with Real-ESRGAN when `ai`, else with
    /// Lanczos3. The engine is chosen when the tool runs and recorded, so
    /// saving later computes the same image.
    Upscale {
        factor: u8,
        ai: bool,
    },
    /// Remove noise and compression artifacts with the local SCUNet model.
    Denoise,
}

#[derive(Debug)]
struct LoadRequest {
    generation: u64,
    path: PathBuf,
    ops: Vec<EditOp>,
    /// Skip files whose header reports more pixels than this.
    max_pixels: Option<u64>,
    /// The unedited pixels of `path`, when the viewer still holds them.
    clean: Option<CachedFrame>,
}

/// A request handed to the decode thread with its own cancel flag.
struct QueuedRequest {
    request: LoadRequest,
    cancel: Arc<AtomicBool>,
}

#[derive(Debug)]
struct DecodedFrame {
    generation: u64,
    path: PathBuf,
    /// Modification time read before decoding, to spot later changes.
    modified: Option<std::time::SystemTime>,
    /// Pixels include in-memory edits, so they do not match the file.
    edited: bool,
    pixels: Result<RawFrame, String>,
    /// The file's ICC profile was malformed; its pixels are shown as sRGB.
    icc_ignored: bool,
}

/// A decoded file kept ready on the GTK side.
#[derive(Debug, Clone)]
struct CachedFrame {
    path: PathBuf,
    modified: Option<std::time::SystemTime>,
    texture: gdk::Texture,
    natural: (u32, u32),
    histogram: Histogram,
    /// See [`DecodedFrame::icc_ignored`].
    icc_ignored: bool,
}

/// Neighbours above this size are not decoded ahead: three of them would
/// hold more than half a gigabyte of RGBA pixels.
const PREFETCH_MAX_PIXELS: u64 = 40_000_000;

/// Pixel count from the file header, read by the sandboxed codec like every
/// other byte of an untrusted file. `None` when the header cannot be probed
/// (RAW, HEIF…); those are decoded anyway.
fn header_pixels(path: &Path) -> Option<u64> {
    let (w, h) = bigimage_core::image_dimensions(path).ok()?;
    Some(u64::from(w) * u64::from(h))
}

fn file_modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

/// One coalescing decode worker per viewer. When the user holds an arrow
/// key, only the latest queued request survives, and a newer request
/// cancels the one in flight, whose generation the UI ignores anyway.
struct ViewerLoader {
    /// Images after the slow prefixes of the current edits, shared with
    /// the editing panel's tools.
    cache: Arc<Mutex<viewer::edits::EditCache>>,
    pending: Arc<(Mutex<Option<QueuedRequest>>, Condvar)>,
    results: Arc<Mutex<Option<DecodedFrame>>>,
    stopped: Arc<AtomicBool>,
    /// Cancel flag of the latest request.
    current: RefCell<Arc<AtomicBool>>,
    /// Signalled for every published result; closed when the worker stops.
    wake: viewer::Wake,
}

impl ViewerLoader {
    fn new() -> Self {
        let pending = Arc::new((Mutex::new(None::<QueuedRequest>), Condvar::new()));
        let results = Arc::new(Mutex::new(None));
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_pending = pending.clone();
        let worker_results = results.clone();
        let worker_stopped = stopped.clone();
        let wake = viewer::Wake::default();
        let worker_wake = wake.clone();
        let cache = Arc::new(Mutex::new(viewer::edits::EditCache::default()));
        let worker_cache = cache.clone();
        std::thread::Builder::new()
            .name("bigiris-viewer-decode".to_string())
            .spawn(move || {
                loop {
                    let QueuedRequest { request, cancel } = {
                        let (lock, ready) = &*worker_pending;
                        let mut slot = lock.lock().expect("viewer decode queue poisoned");
                        while slot.is_none() && !worker_stopped.load(Ordering::Relaxed) {
                            slot = ready.wait(slot).expect("viewer decode queue poisoned");
                        }
                        if worker_stopped.load(Ordering::Relaxed) {
                            break;
                        }
                        slot.take().expect("request checked above")
                    };
                    let modified = file_modified(&request.path);
                    let edited = !request.ops.is_empty();
                    let oversized = request.max_pixels.is_some_and(|max| {
                        crate::codec::with_cancel(cancel.clone(), || {
                            header_pixels(&request.path).is_some_and(|pixels| pixels > max)
                        })
                    });
                    let turned = request
                        .clean
                        .as_ref()
                        .filter(|clean| modified.is_some() && clean.modified == modified)
                        .and_then(|clean| turn_clean_frame(clean, &request.ops));
                    let pixels = if oversized {
                        Err("image too large to prefetch".to_string())
                    } else if let Some(turned) = turned {
                        Ok(turned)
                    } else {
                        crate::codec::with_cancel(cancel, || {
                            decode_frame_cached(&request.path, &request.ops, Some(&worker_cache))
                        })
                    };
                    // Noted by the decode that just ran on this thread.
                    let icc_ignored = bigimage_core::color::take_ignored_profile();
                    if worker_stopped.load(Ordering::Relaxed) {
                        break;
                    }
                    // Replace stale results instead of retaining unbounded RGBA buffers.
                    *worker_results.lock().expect("viewer result slot poisoned") =
                        Some(DecodedFrame {
                            generation: request.generation,
                            path: request.path,
                            modified,
                            edited,
                            pixels,
                            icc_ignored,
                        });
                    worker_wake.notify();
                }
            })
            .expect("could not start viewer decoder");
        let current = RefCell::new(Arc::new(AtomicBool::new(false)));
        Self { cache, pending, results, stopped, current, wake }
    }

    /// Forget cached edit results (navigation, save).
    fn clear_cache(&self) {
        self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }

    /// Whether rendering `ops` on `path` would run a heavy tool again.
    fn needs_heavy(&self, path: &Path, ops: &[EditOp]) -> bool {
        let effective = viewer::edits::effective_ops(ops);
        let modified = file_modified(path);
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .needs_heavy(path, modified, &effective)
    }

    fn request(&self, request: LoadRequest) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.current.replace(cancel.clone()).store(true, Ordering::Release);
        let (lock, ready) = &*self.pending;
        *lock.lock().expect("viewer decode queue poisoned") =
            Some(QueuedRequest { request, cancel });
        ready.notify_one();
    }

    /// Stop the latest request; its result reports the cancel as an error.
    fn cancel(&self) {
        self.current.borrow().store(true, Ordering::Release);
    }

    fn take_result(&self) -> Option<DecodedFrame> {
        self.results.lock().expect("viewer result slot poisoned").take()
    }

    fn stop(&self) {
        // Hold the condition-variable mutex to avoid a lost wakeup during shutdown.
        let (lock, ready) = &*self.pending;
        let mut slot = lock.lock().expect("viewer decode queue poisoned");
        self.stopped.store(true, Ordering::Relaxed);
        self.cancel();
        *slot = None;
        ready.notify_one();
        self.wake.close();
    }
}

impl Drop for ViewerLoader {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, Clone, Copy)]
enum ZoomState {
    /// Fit inside viewport, preserve aspect, never enlarge past 1:1.
    Fit,
    /// Explicit scale factor; `1.0` = actual pixel size.
    Scale(f64),
}

impl ViewerState {
    /// Return a strong handle to the owning window. Callbacks always run
    /// while the window is still alive (GTK only dispatches signals to
    /// live widgets), so the upgrade is guaranteed to succeed; we panic
    /// on the impossible `None` rather than thread `Option` through
    /// every single method call. Use `window_weak.upgrade()` directly
    /// when you genuinely want the `Option<...>` semantics (e.g. inside
    /// a deferred timeout that may fire post-close).
    fn window(&self) -> adw::ApplicationWindow {
        self.window_weak.upgrade().expect("window must outlive the state it owns")
    }
}

#[cfg(test)]
fn build_window_tracked(
    app: &adw::Application,
    files: Rc<Vec<PathBuf>>,
    start_idx: usize,
) -> (adw::ApplicationWindow, std::rc::Weak<RefCell<ViewerState>>) {
    build_window_preloaded(app, files, start_idx, None)
}

/// `preload` is a loader that already received generation 1 for
/// `files[start_idx]`, so the first frame is not requested twice.
fn build_window_preloaded(
    app: &adw::Application,
    files: Rc<Vec<PathBuf>>,
    start_idx: usize,
    preload: Option<ViewerLoader>,
) -> (adw::ApplicationWindow, std::rc::Weak<RefCell<ViewerState>>) {
    let preloaded = preload.is_some();
    let settings = app_settings();
    let has_images = !files.is_empty();
    let window_width = if has_images {
        settings.as_ref().map_or(1280, |s| s.int("window-width")).max(480)
    } else {
        // Same start-page size as GNOME's image viewer (Loupe).
        600
    };
    let window_height = if has_images {
        settings.as_ref().map_or(800, |s| s.int("window-height")).max(360)
    } else {
        498
    };
    let start_maximized =
        has_images && settings.as_ref().is_some_and(|s| s.boolean("window-maximized"));
    let autohide_ui = has_images && settings.as_ref().is_none_or(|s| s.boolean("autohide-ui"));
    let autohide_delay_ms =
        settings.as_ref().map_or(DEFAULT_EDGE_HIDE_MS, |s| u64::from(s.uint("autohide-delay-ms")));
    let filmstrip_visible = settings.as_ref().is_none_or(|s| s.boolean("filmstrip-visible"));
    let slideshow_interval_s =
        settings.as_ref().map_or(DEFAULT_SLIDESHOW_INTERVAL_S, |s| s.uint("slideshow-interval-s"));
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(gettext("BigIris"))
        .default_width(window_width)
        .default_height(window_height)
        .build();
    if start_maximized {
        window.maximize();
    }

    let title = adw::WindowTitle::new(&gettext("BigIris"), "");
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&title));

    // The header buttons and main menu need `state`, so they are added
    // once it exists, further down.

    let picture = gtk::Picture::new();
    picture.set_content_fit(gtk::ContentFit::Contain);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    picture.set_halign(gtk::Align::Center);
    picture.set_valign(gtk::Align::Center);

    let scroller = gtk::ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .child(&picture)
        .build();
    // Space and the arrows reach the viewer only while no header button has
    // the focus: a click on the canvas gives it to the picture.
    picture.set_focusable(true);
    let focus_click = gtk::GestureClick::new();
    {
        let picture = picture.downgrade();
        focus_click.connect_pressed(move |_, _, _, _| {
            if let Some(picture) = picture.upgrade() {
                picture.grab_focus();
            }
        });
    }
    scroller.add_controller(focus_click);

    let status = build_dashboard(&window);
    transfers::install(&window, &status, !has_images);

    // Stack between empty-state and the viewport so we don't flash a blank
    // area when the app is launched without files.
    let stack = gtk::Stack::new();
    stack.add_named(&status, Some("empty"));
    stack.add_named(&scroller, Some("picture"));
    // Stays on screen when the current file cannot be read, so a missing or
    // broken file never leaves a silent black window.
    let error_page = adw::StatusPage::builder()
        .icon_name("image-missing-symbolic")
        .title(gettext("Could not open the image"))
        .build();
    stack.add_named(&error_page, Some("error"));

    // OSD pill (mpv-style): filename · index · zoom. Hidden by default,
    // pulses on nav/zoom. Crossfade in, slide-down on hide so it feels
    // ambient rather than chrome-y.
    let osd_label = gtk::Label::builder()
        .label("")
        .css_classes(["title-4"])
        // Long notices (dropped metadata after a save) wrap instead of
        // widening the pill past the window.
        .wrap(true)
        .max_width_chars(60)
        .justify(gtk::Justification::Center)
        .margin_start(12)
        .margin_end(12)
        .margin_top(6)
        .margin_bottom(6)
        .build();
    let osd_bin = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    osd_bin.add_css_class("osd");
    osd_bin.add_css_class("card");
    osd_bin.set_halign(gtk::Align::Center);
    osd_bin.append(&osd_label);
    let osd_revealer = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::Crossfade)
        .transition_duration(220)
        .reveal_child(false)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::End)
        .margin_bottom(120)
        .can_target(false)
        .child(&osd_bin)
        .build();

    // Film strip: horizontal row of thumbnail buttons, revealed only when
    // the cursor touches the bottom edge zone. Thumbs are built up lazily
    // (one per idle tick) so huge selections don't stall startup.
    let film_strip_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    film_strip_box.add_css_class("film-strip");
    // A rounded bar that hugs the thumbnails and scrolls when they do not
    // fit, centered like the OSD controls of GNOME's media apps.
    let film_strip_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_width(true)
        .overflow(gtk::Overflow::Hidden)
        .child(&film_strip_box)
        .build();
    film_strip_scroll.add_css_class("film-strip-bar");
    // Most mice only have a vertical wheel: it scrolls the strip sideways.
    scroll_on_wheel(&film_strip_scroll, gtk::Orientation::Horizontal);

    let film_strip_buttons = Vec::new();

    let strip_revealer = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::SlideUp)
        .transition_duration(220)
        .reveal_child(false)
        .valign(gtk::Align::End)
        .halign(gtk::Align::Center)
        .margin_start(12)
        .margin_end(12)
        .margin_bottom(12)
        .child(&film_strip_scroll)
        .build();
    // If there are fewer than two files the strip is meaningless — keep
    // it collapsed regardless of edge reveals.
    if files.len() < 2 || !filmstrip_visible {
        strip_revealer.set_can_target(false);
        strip_revealer.set_visible(false);
    }

    // Fixed size: the overlay always draws 256 bins, and a stretched widget
    // would distort the columns.
    let histogram_area = gtk::DrawingArea::builder()
        .width_request(276)
        .height_request(120)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Start)
        .margin_top(12)
        .margin_end(12)
        .visible(false)
        .build();
    histogram_area.add_css_class("osd");
    histogram_area.add_css_class("histogram-overlay");

    let loading_spinner = adw::Spinner::builder()
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    loading_spinner.add_css_class("viewer-loading");
    let heavy_cancel = gtk::Button::with_label(&gettext("Cancel"));
    heavy_cancel.set_halign(gtk::Align::Center);
    let heavy_render = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .accessible_role(gtk::AccessibleRole::Status)
        .visible(false)
        .build();
    heavy_render.add_css_class("viewer-loading");
    heavy_render.append(&adw::Spinner::new());
    heavy_render.append(&gtk::Label::new(Some(&gettext("Recomputing the edit…"))));
    heavy_render.append(&heavy_cancel);

    let overlay = gtk::Overlay::new();
    overlay.add_css_class("viewer-canvas");
    overlay.set_child(Some(&stack));
    let crop_ui = viewer::crop::build();
    overlay.add_overlay(&crop_ui.area);
    overlay.add_overlay(&osd_revealer);
    overlay.add_overlay(&strip_revealer);
    overlay.add_overlay(&histogram_area);
    let edit_ui = viewer::edit_panel::build();
    overlay.add_overlay(&edit_ui.grid);
    overlay.add_overlay(&edit_ui.revealer);
    overlay.add_overlay(&loading_spinner);
    overlay.add_overlay(&heavy_render);
    // Crop bar on top of everything; its selection layer sits right above
    // the picture (added first) so the OSD hint is not dimmed by it.
    overlay.add_overlay(&crop_ui.bar);
    // One-pixel, nearly transparent copies of the neighbors. Drawing them
    // in the normal frame makes the renderer upload them to the GPU ahead
    // of time without blocking, so an arrow key only swaps textures.
    let warm_slots = [gtk::Image::new(), gtk::Image::new()];
    for slot in &warm_slots {
        slot.set_pixel_size(1);
        slot.set_halign(gtk::Align::Start);
        slot.set_valign(gtk::Align::Start);
        slot.set_opacity(0.01);
        slot.set_can_target(false);
        slot.set_accessible_role(gtk::AccessibleRole::Presentation);
        overlay.add_overlay(slot);
    }

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_css_class("viewer-chrome");
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&overlay));
    // The first contact exposes the controls. It auto-hides shortly after
    // the image appears, while edge reveal keeps the canvas uncluttered.
    toolbar_view.set_reveal_top_bars(true);
    window.set_content(Some(&toolbar_view));

    // Images use a quiet canvas; the start page keeps normal desktop chrome.
    if has_images {
        window.add_css_class("theater");
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_ascii_lowercase();
    if desktop.contains("kde") || std::env::var_os("KDE_FULL_SESSION").is_some() {
        window.add_css_class("plasma");
    }

    let state = Rc::new(RefCell::new(ViewerState {
        files: files.clone(),
        idx: start_idx.min(files.len().saturating_sub(1)),
        picture,
        scroller: scroller.clone(),
        title: title.clone(),
        window_weak: gtk::glib::object::ObjectExt::downgrade(&window),
        zoom: ZoomState::Fit,
        texture: None,
        zoom_pointer: None,
        pending_zoom: None,
        zoom_source: None,
        natural: (0, 0),
        toolbar_view,
        osd_revealer,
        osd_label,
        strip_revealer,
        film_strip_scroll,
        film_strip_buttons,
        film_strip_paths: Vec::new(),
        film_strip_start: 0,
        film_strip_active: None,
        film_strip_box,
        thumbnail_cancel: Arc::new(AtomicBool::new(false)),
        ui_pinned: false,
        autohide_ui,
        autohide_delay_ms,
        slideshow_interval_s,
        theater_enabled: has_images,
        top_hide_source: None,
        bottom_hide_source: None,
        osd_hide_source: None,
        cursor_hide_source: None,
        last_motion: std::time::Instant::now(),
        cursor_hidden: false,
        pointer_zone: None,
        header_menu_open: false,
        context_menu: build_context_menu(&scroller),
        slideshow_source: None,
        histogram_area: histogram_area.clone(),
        zoom_level: {
            let label = gtk::Label::new(None);
            label.set_width_chars(5);
            label.add_css_class("numeric");
            label
        },
        stack: stack.clone(),
        error_page,
        warm_slots,
        histogram: [0u32; 768],
        loader: preload.unwrap_or_else(ViewerLoader::new),
        load_generation: u64::from(preloaded),
        prefetcher: ViewerLoader::new(),
        prefetching: None,
        frame_cache: Vec::new(),
        clean_frame: None,
        prefetch_skip: Vec::new(),
        current_ready: false,
        shown_path: None,
        awaiting_prefetch: false,
        first_frame_shown: false,
        deferred_thumbnails: None,
        loading_spinner,
        props_dialog: None,
        pending_ops: Vec::new(),
        redo_ops: Vec::new(),
        heavy_render,
        heavy_restore: None,
        saving: false,
        crop_ui,
        crop: None,
        edit_ui,
        edit: Default::default(),
    }));
    {
        let weak = Rc::downgrade(&state);
        heavy_cancel.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                cancel_heavy_render(&state);
            }
        });
    }

    if let Some(settings) = settings.filter(|_| has_images) {
        window.connect_close_request(move |window| {
            let maximized = window.is_maximized();
            let _ = settings.set_boolean("window-maximized", maximized);
            if !maximized {
                let _ = settings.set_int("window-width", window.width().max(480));
                let _ = settings.set_int("window-height", window.height().max(360));
            }
            glib::Propagation::Proceed
        });
    }

    // Closing is also a navigation boundary: never lose an edit because Esc
    // or the title-bar close button was pressed accidentally.
    {
        let state = state.clone();
        window.connect_close_request(move |window| {
            if state.borrow().saving {
                state.borrow().osd_label.set_text(&gettext("Wait for saving to finish"));
                pulse_osd(&state);
                return glib::Propagation::Stop;
            }
            // A slider gesture commits after a short delay; one still in
            // flight is an unsaved edit too.
            viewer::edit_panel::flush_commit(&state);
            if state.borrow().pending_ops.is_empty() {
                return glib::Propagation::Proceed;
            }
            if window.visible_dialog().is_some() {
                return glib::Propagation::Stop;
            }
            let alert = adw::AlertDialog::builder()
                .heading(gettext("Save changes?"))
                .body(gettext("The image has unsaved changes."))
                .build();
            alert.add_response("cancel", &gettext("Continue editing"));
            alert.add_response("discard", &gettext("Discard"));
            alert.add_response("save", &gettext("Save"));
            alert.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
            alert.set_response_appearance("save", adw::ResponseAppearance::Suggested);
            alert.set_default_response(Some("cancel"));
            alert.set_close_response("cancel");
            {
                let state = state.clone();
                let closing_window = window.downgrade();
                alert.connect_response(Some("save"), move |_, _| {
                    let closing_window = closing_window.clone();
                    save_edits_then(&state, move || {
                        if let Some(window) = closing_window.upgrade() {
                            window.close();
                        }
                    });
                });
            }
            let state = state.clone();
            let closing_window = window.clone();
            alert.connect_response(Some("discard"), move |_, _| {
                let mut s = state.borrow_mut();
                s.pending_ops.clear();
                s.redo_ops.clear();
                drop(s);
                closing_window.close();
            });
            alert.present(Some(window));
            glib::Propagation::Stop
        });
    }

    {
        let state = Rc::downgrade(&state);
        window.connect_destroy(move |_| {
            if let Some(state) = state.upgrade() {
                let mut s = state.borrow_mut();
                s.loader.stop();
                s.prefetcher.stop();
                s.frame_cache.clear();
                s.clean_frame = None;
                s.context_menu.unparent();
                for source in [
                    s.top_hide_source.take(),
                    s.bottom_hide_source.take(),
                    s.osd_hide_source.take(),
                    s.cursor_hide_source.take(),
                    s.slideshow_source.take(),
                ]
                .into_iter()
                .flatten()
                {
                    source.remove();
                }
                zoom::cancel_pending(&mut s);
                s.props_dialog.take();
                s.edit = Default::default();
                s.texture.take();
                s.pending_zoom = None;
                s.picture.set_paintable(None::<&gdk::Paintable>);
            }
        });
    }

    {
        let state = Rc::downgrade(&state);
        histogram_area.set_draw_func(move |_, cr, w, h| {
            if let Some(state) = state.upgrade() {
                draw_histogram(&state, cr, w, h);
            }
        });
    }

    install_viewer_actions(app, &window, &state);
    // Header layout follows GNOME's image viewer: navigation as one linked
    // pair on the left; zoom as one control that shows the current level,
    // then fullscreen, properties and the main menu on the right. Opening
    // files lives in the menu (Ctrl+O), so no two buttons share an icon.
    let has_files = !state.borrow().files.is_empty();
    let navigation = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    navigation.add_css_class("linked");
    navigation.set_visible(has_files);
    for (icon, tooltip, action) in [
        ("go-previous-symbolic", gettext("Previous image"), "win.previous"),
        ("go-next-symbolic", gettext("Next image"), "win.next"),
    ] {
        let button = gtk::Button::from_icon_name(icon);
        button.set_tooltip_text(Some(&tooltip));
        button.set_action_name(Some(action));
        navigation.append(&button);
    }
    header.pack_start(&navigation);

    header.pack_end(&build_header_menu_button(&state));

    // Icon and label: a lone pencil was easy to miss next to the menu.
    let edit_btn = gtk::ToggleButton::builder()
        .child(
            &adw::ButtonContent::builder()
                .icon_name("document-edit-symbolic")
                .label(gettext("Edit"))
                .build(),
        )
        .tooltip_text(gettext("Edit (E)"))
        .action_name("win.edit-panel")
        .visible(has_files)
        .build();
    header.pack_end(&edit_btn);

    let info_btn = gtk::Button::from_icon_name("dialog-information-symbolic");
    info_btn.set_tooltip_text(Some(&gettext("Image properties (Ctrl+I)")));
    info_btn.set_action_name(Some("win.info"));
    info_btn.set_visible(has_files);
    header.pack_end(&info_btn);

    let fullscreen_btn = gtk::Button::from_icon_name("view-fullscreen-symbolic");
    fullscreen_btn.set_tooltip_text(Some(&gettext("Fullscreen (F11)")));
    fullscreen_btn.set_action_name(Some("win.fullscreen"));
    fullscreen_btn.set_visible(has_files);
    header.pack_end(&fullscreen_btn);

    let zoom_group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    zoom_group.add_css_class("linked");
    zoom_group.set_visible(has_files);
    let zoom_out_btn = gtk::Button::from_icon_name("zoom-out-symbolic");
    zoom_out_btn.set_tooltip_text(Some(&gettext("Zoom out")));
    zoom_out_btn.set_action_name(Some("win.zoom-out"));
    zoom_group.append(&zoom_out_btn);
    let zoom_menu = gio::Menu::new();
    zoom_menu.append(Some(&gettext("Fit to window")), Some("win.zoom-fit"));
    for (label, scale) in [(gettext("Actual size (100%)"), 1.0), ("200%".to_string(), 2.0)] {
        let item = gio::MenuItem::new(Some(&label), None);
        item.set_action_and_target_value(Some("win.zoom-to"), Some(&scale.to_variant()));
        zoom_menu.append_item(&item);
    }
    let zoom_level = state.borrow().zoom_level.clone();
    let zoom_btn = gtk::MenuButton::builder()
        .child(&zoom_level)
        .menu_model(&zoom_menu)
        .tooltip_text(gettext("Zoom"))
        .build();
    keep_header_while_open(&state, &zoom_btn);
    zoom_group.append(&zoom_btn);
    let zoom_in_btn = gtk::Button::from_icon_name("zoom-in-symbolic");
    zoom_in_btn.set_tooltip_text(Some(&gettext("Zoom in")));
    zoom_in_btn.set_action_name(Some("win.zoom-in"));
    zoom_group.append(&zoom_in_btn);
    header.pack_end(&zoom_group);
    {
        // The fitted level changes with the window size.
        let scroller = state.borrow().scroller.clone();
        let state = Rc::downgrade(&state);
        scroller.hadjustment().connect_changed(move |_| {
            if let Some(Ok(s)) = state.upgrade().as_ref().map(|state| state.try_borrow()) {
                show_zoom_level(&s);
            }
        });
    }

    // Decoded frames are applied when the worker signals one, without
    // blocking GTK or waking it on a timer. At most the newest valid
    // generation is painted, so fast directory navigation remains smooth.
    // The tasks hold the state weakly and end when the loaders stop.
    for prefetch in [false, true] {
        let wake = {
            let s = state.borrow();
            if prefetch { s.prefetcher.wake.clone() } else { s.loader.wake.clone() }
        };
        let weak = Rc::downgrade(&state);
        glib::MainContext::default().spawn_local(async move {
            while wake.wait().await {
                let Some(state) = weak.upgrade() else { break };
                if prefetch {
                    let frame = state.borrow().prefetcher.take_result();
                    if let Some(frame) = frame {
                        apply_prefetched_frame(&state, frame);
                    }
                } else {
                    let frame = state.borrow().loader.take_result();
                    if let Some(frame) = frame {
                        apply_decoded_frame(&state, frame);
                    }
                }
            }
        });
    }

    if has_files {
        stack.set_visible_child_name("picture");
        if preloaded {
            sync_edit_actions(&state);
            refresh_title(&state);
        } else {
            update_display(&state);
        }
    } else {
        stack.set_visible_child_name("empty");
        title.set_title("BigIris");
    }

    // Keyboard: file nav, zoom presets, fullscreen, quit.
    let key_controller = gtk::EventControllerKey::new();
    {
        let state = Rc::downgrade(&state);
        key_controller.connect_key_pressed(move |_, key, _code, modifier| {
            state
                .upgrade()
                .map_or(glib::Propagation::Proceed, |state| handle_key(&state, key, modifier))
        });
    }
    window.add_controller(key_controller);
    viewer::crop::connect(&state, &window);
    viewer::edit_panel::connect(&state, &window);

    // Mouse-wheel zoom on the canvas only, in the capture phase so it comes
    // before the ScrolledWindow's own scrolling: the edit panel and the film
    // strip are overlays beside it and keep their wheel.
    let scroll_controller =
        gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    scroll_controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let state = Rc::downgrade(&state);
        scroll_controller.connect_scroll(move |controller, _dx, dy| {
            let Some(state) = state.upgrade() else {
                return glib::Propagation::Proceed;
            };
            // Nothing to zoom, or an in-window dialog over the picture.
            if state.borrow().texture.is_none()
                || state.borrow().window().visible_dialog().is_some()
            {
                return glib::Propagation::Proceed;
            }
            // The selection is drawn for the picture at Fit: zooming would
            // move the picture under it (as + and - are held back).
            if viewer::crop::is_active(&state) {
                return glib::Propagation::Stop;
            }
            let surface = controller.unit() == gdk::ScrollUnit::Surface;
            if let Some(factor) = zoom::scroll_factor(dy, surface) {
                // Anchored on the pointer the motion controller records.
                adjust_zoom(&state, factor, None);
                pulse_osd(&state);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }
    scroller.add_controller(scroll_controller);

    let zoom_motion = gtk::EventControllerMotion::new();
    zoom_motion.set_name(Some("bigiris-zoom-pointer"));
    for entering in [true, false] {
        let weak = Rc::downgrade(&state);
        let record = move |_: &gtk::EventControllerMotion, x, y| {
            // Crossing events can arrive while a widget is shown or hidden
            // from code that still holds the state; the next motion event
            // records the pointer then.
            if let Some(Ok(mut s)) = weak.upgrade().as_ref().map(|state| state.try_borrow_mut()) {
                s.zoom_pointer = Some((x, y));
            }
        };
        if entering {
            zoom_motion.connect_enter(record);
        } else {
            zoom_motion.connect_motion(record);
        }
    }
    scroller.add_controller(zoom_motion);

    // Double-click anywhere on the image → toggle fullscreen (matches the
    // F11 shortcut). Uses GestureClick with n-press=2 so single clicks still
    // fall through to the drag-to-pan gesture.
    let double_click = gtk::GestureClick::builder().button(1).build();
    double_click.set_propagation_phase(gtk::PropagationPhase::Bubble);
    {
        let state = Rc::downgrade(&state);
        double_click.connect_pressed(move |_, n_press, _, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            if n_press == 2 {
                let win = state.borrow().window();
                win.set_fullscreened(!win.is_fullscreen());
            }
        });
    }
    scroller.add_controller(double_click);

    // Drag-to-pan with any mouse button. GestureDrag gives us deltas relative
    // to the drag start, so we just save the scroller's adjustment values at
    // `drag_begin` and subtract from there on every `drag_update`.
    let drag = gtk::GestureDrag::builder().button(0).build();
    drag.set_propagation_phase(gtk::PropagationPhase::Capture);
    let drag_anchor: Rc<Cell<(f64, f64)>> = Rc::new(Cell::new((0.0, 0.0)));
    {
        let scr = scroller.downgrade();
        let anchor = drag_anchor.clone();
        let weak = Rc::downgrade(&state);
        drag.connect_drag_begin(move |_, _, _| {
            if let Some(state) = weak.upgrade() {
                zoom::cancel_pending(&mut state.borrow_mut());
                refresh_title(&state);
            }
            let Some(scr) = scr.upgrade() else {
                return;
            };
            anchor.set((scr.hadjustment().value(), scr.vadjustment().value()));
        });
    }
    {
        let scr = scroller.downgrade();
        let anchor = drag_anchor;
        drag.connect_drag_update(move |_, dx, dy| {
            let Some(scr) = scr.upgrade() else {
                return;
            };
            let (hx0, vy0) = anchor.get();
            scr.hadjustment().set_value(hx0 - dx);
            scr.vadjustment().set_value(vy0 - dy);
        });
    }
    scroller.add_controller(drag);
    connect_context_menu(&state);

    let weak_state = Rc::downgrade(&state);
    window.connect_unrealize(move |_| {
        if let Some(state) = weak_state.upgrade() {
            state.borrow().thumbnail_cancel.store(true, Ordering::Release);
        }
    });
    rebuild_film_strip(&state);

    // Edge-triggered reveal: cursor near the top shows the header, near
    // the bottom shows the film strip, everywhere else only restores the
    // cursor. Each zone has its own hide timer.
    let motion = gtk::EventControllerMotion::new();
    motion.set_name(Some("bigiris-edge-reveal"));
    // GTK repeats the last position when the layout under a still pointer
    // changes. That is not the user moving: it must not bring back controls
    // that were just hidden.
    let last_position = Rc::new(Cell::new(None::<(f64, f64)>));
    {
        let state = Rc::downgrade(&state);
        let last_position = last_position.clone();
        motion.connect_motion(move |_, x, y| {
            if last_position.replace(Some((x, y))) == Some((x, y)) {
                return;
            }
            if let Some(state) = state.upgrade() {
                on_pointer_motion(&state, y);
            }
        });
    }
    {
        let state = Rc::downgrade(&state);
        motion.connect_leave(move |_| {
            last_position.set(None);
            // Also emitted when the window goes, from code that may still
            // hold the state.
            if let Some(state) = state.upgrade()
                && state.try_borrow_mut().is_ok()
            {
                set_pointer_zone(&state, None);
            }
        });
    }
    window.add_controller(motion);

    // Kick off: controls are discoverable, then get out of the way.
    refresh_film_strip_active(&state);
    refresh_osd(&state);
    pulse_osd(&state);
    reveal_top(&state);
    schedule_cursor_hide(&state);

    (window, Rc::downgrade(&state))
}

/// The picture inside a film-strip cell.
fn thumb_picture(button: &gtk::Button) -> Option<gtk::Picture> {
    button.child().and_downcast::<gtk::Overlay>()?.last_child().and_downcast::<gtk::Picture>()
}

/// Decode a small film-strip frame off the GTK thread. A valid entry of the
/// shared freedesktop thumbnail cache is used when another application
/// already made one; otherwise the source codec may still need to read the
/// full image. Both go through `open_image`, i.e. the sandboxed decoder:
/// cache files are written by other programs and are untrusted too. Only
/// the downscaled RGBA buffer is handed to GDK/GPU memory.
fn decode_thumbnail(path: &Path) -> Result<(Vec<u8>, u32, u32), Box<dyn std::error::Error>> {
    let cached = viewer::cached_thumbnail(path).and_then(|entry| {
        bigimage_core::open_image(&entry)
            // allow-noisy-log: a broken cache entry falls back to the source file.
            .inspect_err(|error| tracing::debug!(?entry, %error, "unreadable cached thumbnail"))
            .ok()
    });
    let img = match cached {
        Some(img) => img,
        None => bigimage_core::open_image(path)?,
    };
    // Cells crop to a square, so the short side must cover the cell; twice
    // the cell keeps thumbnails sharp on HiDPI screens. Never upscale and
    // cap the long side: extreme aspect ratios must not allocate gigabytes.
    let (width, height) = viewer::thumbnail_dimensions(img.width(), img.height(), THUMB_EDGE * 2);
    let thumb = bigimage_core::into_srgb_rgba8(img.thumbnail(width, height));
    let (w, h) = thumb.dimensions();
    Ok((thumb.into_raw(), w, h))
}

/// Only [`viewer::FILM_STRIP_PAGE`] widgets and thumbnail requests exist,
/// independently of folder size; the window is centered on the current file.
fn rebuild_film_strip(state: &Rc<RefCell<ViewerState>>) {
    const PAGE: usize = viewer::FILM_STRIP_PAGE;
    let (container, files, start, cancel, kept) = {
        let mut s = state.borrow_mut();
        s.thumbnail_cancel.store(true, Ordering::Release);
        s.thumbnail_cancel = Arc::new(AtomicBool::new(false));
        s.film_strip_start = viewer::film_strip_start(s.files.len(), s.idx, PAGE);
        s.film_strip_active = None;
        let container = s.film_strip_box.clone();
        let buttons = std::mem::take(&mut s.film_strip_buttons);
        let kept: Vec<(PathBuf, gdk::Paintable)> = std::mem::take(&mut s.film_strip_paths)
            .into_iter()
            .zip(&buttons)
            .filter_map(|(path, button)| Some((path, thumb_picture(button)?.paintable()?)))
            .collect();
        (container, s.files.clone(), s.film_strip_start, s.thumbnail_cancel.clone(), kept)
    };
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    let mut buttons = Vec::new();
    let mut decoded = Vec::new();
    for (offset, path) in files.iter().skip(start).take(PAGE).enumerate() {
        // The cell's size comes from a fixed square; the picture is an overlay
        // on it, so wide or tall images are cropped instead of widening it.
        let picture = gtk::Picture::new();
        picture.set_content_fit(gtk::ContentFit::Cover);
        let thumbnail = kept.iter().find(|(kept, _)| kept == path).map(|(_, paintable)| paintable);
        picture.set_paintable(thumbnail);
        decoded.push(thumbnail.is_some());
        let cell = gtk::Overlay::new();
        let square = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        square.set_size_request(THUMB_EDGE as i32, THUMB_EDGE as i32);
        cell.set_child(Some(&square));
        cell.add_overlay(&picture);
        let button = gtk::Button::builder().child(&cell).overflow(gtk::Overflow::Hidden).build();
        let name = crate::codec::printable_name(path);
        button.set_tooltip_text(Some(&name));
        button.update_property(&[gtk::accessible::Property::Label(&name)]);
        button.add_css_class("flat");
        let weak = Rc::downgrade(state);
        button.connect_clicked(move |_| {
            let Some(state) = weak.upgrade() else { return };
            if !can_leave_current(&state) {
                return;
            }
            {
                let mut s = state.borrow_mut();
                s.idx = start + offset;
                s.zoom = ZoomState::Fit;
            }
            update_display(&state);
            pulse_osd(&state);
        });
        container.append(&button);
        buttons.push(button);
    }
    let weak_buttons: Vec<_> = buttons.iter().map(|b| b.downgrade()).collect();
    let paths: Vec<_> = files.iter().skip(start).take(PAGE).cloned().collect();
    {
        let mut s = state.borrow_mut();
        s.film_strip_buttons = buttons;
        s.film_strip_paths = paths.clone();
    }
    // The image on screen is already decoded: its thumbnail reuses the
    // texture instead of decoding the same file a second time.
    let current = state.borrow().idx.checked_sub(start).filter(|offset| *offset < paths.len());
    let weak_state = Rc::downgrade(state);
    let begin = move || {
        // Navigation rebuilds the strip before the new frame is decoded, so
        // `texture` may still be the previous image: reuse it only when it
        // is known to be this file, otherwise decode the cell like the rest.
        // A frame that arrives later paints the cell itself (show_frame).
        if let (Some(state), Some(offset)) = (weak_state.upgrade(), current) {
            let s = state.borrow();
            let button = weak_buttons.get(offset).and_then(|w| w.upgrade());
            let matches = s.current_ready && s.shown_path.as_ref() == paths.get(offset);
            if let (true, Some(texture), Some(button)) = (matches, s.texture.as_ref(), button)
                && let Some(picture) = thumb_picture(&button)
            {
                picture.set_paintable(Some(texture));
                decoded[offset] = true;
            }
        }
        start_thumbnail_decoding(paths, decoded, cancel, weak_buttons);
    };
    let mut s = state.borrow_mut();
    if s.first_frame_shown {
        drop(s);
        begin();
    } else {
        s.deferred_thumbnails = Some(Box::new(begin));
    }
}

/// Paint the current file's strip cell with the frame just shown, so the
/// strip never keeps a thumbnail of what the file looked like before.
fn paint_current_thumb(s: &ViewerState, texture: &gdk::Texture) {
    let button = s.idx.checked_sub(s.film_strip_start).and_then(|o| s.film_strip_buttons.get(o));
    if let Some(picture) = button.and_then(thumb_picture) {
        picture.set_paintable(Some(texture));
    }
}

fn start_thumbnail_decoding(
    paths: Vec<PathBuf>,
    decoded: Vec<bool>,
    cancel: Arc<AtomicBool>,
    weak_buttons: Vec<glib::WeakRef<gtk::Button>>,
) {
    // One thumbnail at a time on GIO's worker pool, awaited from the GTK
    // loop: no timer runs while waiting. `cancel` is raised when the strip
    // is rebuilt or the window goes away.
    glib::MainContext::default().spawn_local(async move {
        for (index, path) in paths.into_iter().enumerate() {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            if decoded[index] {
                continue;
            }
            let worker_cancel = cancel.clone();
            let decoded = gio::spawn_blocking(move || {
                crate::codec::with_cancel(worker_cancel, || decode_thumbnail(&path).ok())
            })
            .await;
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let Ok(Some((raw, w, h))) = decoded else { continue };
            if let Some(button) = weak_buttons.get(index).and_then(|w| w.upgrade())
                && let Some(picture) = thumb_picture(&button)
            {
                picture.set_paintable(Some(&texture_from_rgba(raw, w, h)));
            }
        }
    });
}

/// Toggle `.active-thumb` so the film strip mirrors the current selection,
/// and scroll the active thumb into the middle when the selection changed.
/// Zoom steps and pointer motion call this often; when the index is the
/// same it returns at once, so the strip keeps any manual scroll position.
fn refresh_film_strip_active(state: &Rc<RefCell<ViewerState>>) {
    let needs_rebuild = {
        let s = state.borrow();
        !s.files.is_empty()
            && (s.idx < s.film_strip_start
                || s.idx >= s.film_strip_start + s.film_strip_buttons.len())
    };
    if needs_rebuild {
        rebuild_film_strip(state);
    }
    {
        let mut s = state.borrow_mut();
        if s.film_strip_active == Some(s.idx) {
            return;
        }
        s.film_strip_active = Some(s.idx);
        let active = s.idx.checked_sub(s.film_strip_start);
        for (i, btn) in s.film_strip_buttons.iter().enumerate() {
            let selected = Some(i) == active;
            if selected {
                btn.add_css_class("active-thumb");
            } else {
                btn.remove_css_class("active-thumb");
            }
            btn.update_state(&[gtk::accessible::State::Selected(Some(selected))]);
        }
    }
    if !center_film_strip(state) {
        schedule_center_film_strip(state);
    }
}

/// Center once the strip has a layout: a freshly built or just revealed
/// strip reports zero widths until the next frame.
fn schedule_center_film_strip(state: &Rc<RefCell<ViewerState>>) {
    let strip = state.borrow().film_strip_scroll.clone();
    let weak = Rc::downgrade(state);
    let frames = Cell::new(0u32);
    strip.add_tick_callback(move |_, _| {
        frames.set(frames.get() + 1);
        let done = weak.upgrade().is_none_or(|state| center_film_strip(&state));
        if done || frames.get() > 30 {
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

/// Scroll the active thumbnail to the middle of the strip; uses the
/// button's computed bounds (allocation() was deprecated in GTK 4.12).
/// Returns false while the strip is not allocated yet.
fn center_film_strip(state: &Rc<RefCell<ViewerState>>) -> bool {
    let (btn, strip) = {
        let s = state.borrow();
        let Some(btn) =
            s.idx.checked_sub(s.film_strip_start).and_then(|i| s.film_strip_buttons.get(i))
        else {
            return false;
        };
        (btn.clone(), s.film_strip_scroll.clone())
    };
    let viewport_w = f64::from(strip.width());
    // compute_bounds returns coords in the parent (the HBox inside the
    // scroll's viewport); that's what hadjustment speaks.
    let Some(rect) = btn.parent().and_then(|parent| btn.compute_bounds(&parent)) else {
        return false;
    };
    if rect.width() <= 0.0 || viewport_w <= 0.0 {
        return false;
    }
    let target = f64::from(rect.x()) - (viewport_w - f64::from(rect.width())) / 2.0;
    strip.hadjustment().set_value(target.max(0.0));
    true
}

/// Make a vertical wheel scroll `scroller` along `axis` by GTK's own step,
/// in the capture phase: before a slider or spin button under the pointer
/// takes the wheel as a value change.
pub(in crate::gui) fn scroll_on_wheel(scroller: &gtk::ScrolledWindow, axis: gtk::Orientation) {
    let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = scroller.downgrade();
    wheel.connect_scroll(move |controller, _dx, dy| {
        let Some(scroller) = weak.upgrade() else { return glib::Propagation::Proceed };
        if dy == 0.0 {
            return glib::Propagation::Proceed;
        }
        let adjustment = match axis {
            gtk::Orientation::Horizontal => scroller.hadjustment(),
            _ => scroller.vadjustment(),
        };
        let step = if controller.unit() == gdk::ScrollUnit::Surface {
            dy
        } else {
            dy * adjustment.page_size().powf(2.0 / 3.0)
        };
        let max = (adjustment.upper() - adjustment.page_size()).max(adjustment.lower());
        adjustment.set_value((adjustment.value() + step).clamp(adjustment.lower(), max));
        glib::Propagation::Stop
    });
    scroller.add_controller(wheel);
}

/// Register a CssProvider carrying [`THEATER_CSS`] on the default display.
/// Install once per thread/display so repeated activation retains no providers.
fn install_theater_css() {
    thread_local! { static INSTALLED: Cell<bool> = const { Cell::new(false) }; }
    INSTALLED.with(|installed| {
        if installed.get() {
            return;
        }
        if let Some(display) = gdk::Display::default() {
            let provider = gtk::CssProvider::new();
            provider.load_from_string(THEATER_CSS);
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            installed.set(true);
        }
    });
}

/// Return settings only when the schema is installed. Development builds
/// continue to run from the source tree without requiring a global schema.
fn app_settings() -> Option<gio::Settings> {
    let source = gio::SettingsSchemaSource::default()?;
    let schema = source.lookup(APP_ID, true)?;
    Some(gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None))
}

/// Manual film-strip reveal (F key). Just forwards to [`reveal_bottom`]
/// so it follows the same edge-hide timing as the hover path.
fn toggle_film_strip(state: &Rc<RefCell<ViewerState>>) {
    if state.borrow().files.len() < 2 {
        return;
    }
    let currently_revealed = state.borrow().strip_revealer.reveals_child();
    if currently_revealed {
        hide_bottom(state);
    } else {
        reveal_bottom(state);
    }
}

/// Flip theater mode. Adds/removes the `.theater` CSS class on the window
/// so the scoped rules in [`THEATER_CSS`] kick in.
fn toggle_theater(state: &Rc<RefCell<ViewerState>>) {
    let (window, enable) = {
        let mut s = state.borrow_mut();
        s.theater_enabled = !s.theater_enabled;
        (s.window(), s.theater_enabled)
    };
    if enable {
        window.add_css_class("theater");
    } else {
        window.remove_css_class("theater");
    }
}

/// Compose the OSD pill text for the current file/zoom, mpv-style:
/// `name.jpg · 3/12 · 85%`.
fn osd_text(s: &ViewerState) -> String {
    if s.files.is_empty() {
        return String::new();
    }
    let name = crate::codec::printable_name(&s.files[s.idx]);
    format!("{} · {}/{} · {}", name, s.idx + 1, s.files.len(), zoom_percent_label(s))
}

/// Show the current zoom in the header and, while the OSD holds the file
/// line rather than a notice, in the OSD too: the one owner of both, so the
/// pill never keeps the zoom of the previous frame.
fn show_zoom_level(s: &ViewerState) {
    s.zoom_level.set_label(&zoom_percent_label(s));
    let line = osd_text(s);
    if let Some((file, _zoom)) = line.rsplit_once(" · ")
        && s.osd_label.label().starts_with(file)
    {
        s.osd_label.set_label(&line);
    }
}

/// Sync the OSD label to the current file/zoom without touching visibility.
fn refresh_osd(state: &Rc<RefCell<ViewerState>>) {
    let (revealer, text) = {
        let s = state.borrow();
        let text = osd_text(&s);
        s.osd_label.set_label(&text);
        (s.osd_revealer.clone(), text)
    };
    revealer.set_visible(!text.is_empty());
}

/// Parts of the window that show controls while the pointer is in them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EdgeZone {
    /// Header bar.
    Top,
    /// Film strip.
    Bottom,
}

/// Record the zone the pointer is in. The controls of the one it left are
/// due to hide from now on, unless they already did.
fn set_pointer_zone(state: &Rc<RefCell<ViewerState>>, zone: Option<EdgeZone>) {
    let left = std::mem::replace(&mut state.borrow_mut().pointer_zone, zone);
    if left == zone {
        return;
    }
    match left {
        Some(EdgeZone::Top) => arm_top_hide(state),
        Some(EdgeZone::Bottom) => arm_bottom_hide(state),
        None => {}
    }
}

/// Pointer moved — route to the appropriate zone. Called on every motion
/// event, so keep the work cheap: it's mostly math + timer juggling.
fn on_pointer_motion(state: &Rc<RefCell<ViewerState>>, y: f64) {
    // Restore the cursor and push its idle deadline back. The pending
    // timer, if any, notices the newer motion and re-arms itself.
    let armed = {
        let mut s = state.borrow_mut();
        s.last_motion = std::time::Instant::now();
        if s.cursor_hidden {
            s.cursor_hidden = false;
            s.window().set_cursor(None);
        }
        s.cursor_hide_source.is_some()
    };
    if !armed {
        schedule_cursor_hide(state);
    }

    let (window_h, pinned) = {
        let s = state.borrow();
        (f64::from(s.window().height()), s.ui_pinned)
    };
    let zone = if y <= TOP_EDGE_PX {
        Some(EdgeZone::Top)
    } else if y >= window_h - BOTTOM_EDGE_PX {
        Some(EdgeZone::Bottom)
    } else {
        None
    };
    set_pointer_zone(state, zone);
    if pinned {
        reveal_top(state);
        reveal_bottom(state);
        return;
    }
    match zone {
        Some(EdgeZone::Top) => reveal_top(state),
        Some(EdgeZone::Bottom) => reveal_bottom(state),
        None => {}
    }
}

/// Slide the header bar into view and (re)arm its hide timer.
fn reveal_top(state: &Rc<RefCell<ViewerState>>) {
    let toolbar_view = state.borrow().toolbar_view.clone();
    toolbar_view.set_reveal_top_bars(true);
    arm_top_hide(state);
}

/// Hide the header bar after the delay, unless the pointer is on it by then:
/// leaving the zone arms the timer again.
fn arm_top_hide(state: &Rc<RefCell<ViewerState>>) {
    cancel_top_hide(state);
    if state.borrow().ui_pinned || !state.borrow().autohide_ui {
        return;
    }
    let delay = state.borrow().autohide_delay_ms;
    let weak = Rc::downgrade(state);
    let id = glib::timeout_add_local_once(std::time::Duration::from_millis(delay), move || {
        if let Some(state) = weak.upgrade() {
            // This source is the one firing: forget it instead of removing it.
            let in_use = {
                let mut s = state.borrow_mut();
                s.top_hide_source = None;
                s.pointer_zone == Some(EdgeZone::Top) || s.header_menu_open
            };
            if !in_use {
                hide_top(&state);
            }
        }
    });
    state.borrow_mut().top_hide_source = Some(id);
}

fn hide_top(state: &Rc<RefCell<ViewerState>>) {
    let (keyboard_in_header, toolbar_view) = {
        let mut s = state.borrow_mut();
        s.top_hide_source = None;
        let Some(window) = s.window_weak.upgrade() else { return };
        let keyboard_in_header = gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|widget| {
            !widget.is_ancestor(&s.scroller) && !widget.is_ancestor(&s.film_strip_scroll)
        });
        (keyboard_in_header, s.toolbar_view.clone())
    };
    if !keyboard_in_header && !adw::StyleManager::default().is_high_contrast() {
        toolbar_view.set_reveal_top_bars(false);
    }
}

fn cancel_top_hide(state: &Rc<RefCell<ViewerState>>) {
    if let Some(id) = state.borrow_mut().top_hide_source.take() {
        id.remove();
    }
}

/// Slide the film strip into view (skips the motion when files < 2) and
/// (re)arm its hide timer.
fn reveal_bottom(state: &Rc<RefCell<ViewerState>>) {
    let strip = {
        let s = state.borrow();
        if s.files.len() < 2 || s.crop.is_some() {
            return;
        }
        s.strip_revealer.clone()
    };
    let first_reveal = !strip.reveals_child();
    strip.set_reveal_child(true);
    // Center the active thumbnail only on reveal, once allocated: every
    // motion at the bottom edge passes here, and would undo a manual scroll.
    if first_reveal {
        schedule_center_film_strip(state);
    }
    arm_bottom_hide(state);
}

/// Hide the film strip after the delay, like [`arm_top_hide`].
fn arm_bottom_hide(state: &Rc<RefCell<ViewerState>>) {
    cancel_bottom_hide(state);
    if state.borrow().ui_pinned || !state.borrow().autohide_ui {
        return;
    }
    let delay = state.borrow().autohide_delay_ms;
    let weak = Rc::downgrade(state);
    let id = glib::timeout_add_local_once(std::time::Duration::from_millis(delay), move || {
        if let Some(state) = weak.upgrade() {
            // This source is the one firing: forget it instead of removing it.
            let in_use = {
                let mut s = state.borrow_mut();
                s.bottom_hide_source = None;
                s.pointer_zone == Some(EdgeZone::Bottom)
            };
            if !in_use {
                hide_bottom(&state);
            }
        }
    });
    state.borrow_mut().bottom_hide_source = Some(id);
}

fn hide_bottom(state: &Rc<RefCell<ViewerState>>) {
    // The F key hides the strip directly: drop the pending timer too, or it
    // would outlive a window closed right after and touch freed state.
    cancel_bottom_hide(state);
    let (keyboard_in_strip, strip) = {
        let s = state.borrow();
        let Some(window) = s.window_weak.upgrade() else { return };
        let keyboard_in_strip = gtk::prelude::GtkWindowExt::focus(&window)
            .is_some_and(|widget| widget.is_ancestor(&s.film_strip_scroll));
        (keyboard_in_strip, s.strip_revealer.clone())
    };
    if !keyboard_in_strip && !adw::StyleManager::default().is_high_contrast() {
        strip.set_reveal_child(false);
    }
}

fn cancel_bottom_hide(state: &Rc<RefCell<ViewerState>>) {
    if let Some(id) = state.borrow_mut().bottom_hide_source.take() {
        id.remove();
    }
}

/// Show the OSD pill for `OSD_PULSE_MS` on file-change / zoom. The pill
/// is bottom-centered above the strip area so it's visible without any
/// chrome taking over.
fn pulse_osd(state: &Rc<RefCell<ViewerState>>) {
    pulse_osd_for(state, OSD_PULSE_MS);
}

/// [`pulse_osd`] for `millis`, for notices that take longer to read.
fn pulse_osd_for(state: &Rc<RefCell<ViewerState>>, millis: u64) {
    let revealer = {
        let s = state.borrow();
        if s.osd_label.label().is_empty() {
            return;
        }
        s.osd_revealer.clone()
    };
    revealer.set_reveal_child(true);
    cancel_osd_hide(state);
    if state.borrow().ui_pinned {
        return;
    }
    let weak = Rc::downgrade(state);
    let id = glib::timeout_add_local_once(std::time::Duration::from_millis(millis), move || {
        if let Some(state) = weak.upgrade() {
            state.borrow_mut().osd_hide_source = None;
            hide_osd(&state);
        }
    });
    state.borrow_mut().osd_hide_source = Some(id);
}

fn hide_osd(state: &Rc<RefCell<ViewerState>>) {
    let revealer = {
        let mut s = state.borrow_mut();
        s.osd_hide_source = None;
        s.osd_revealer.clone()
    };
    revealer.set_reveal_child(false);
}

fn cancel_osd_hide(state: &Rc<RefCell<ViewerState>>) {
    if let Some(id) = state.borrow_mut().osd_hide_source.take() {
        id.remove();
    }
}

fn schedule_cursor_hide(state: &Rc<RefCell<ViewerState>>) {
    let delay = std::time::Duration::from_millis(CURSOR_HIDE_MS);
    arm_cursor_hide(state, delay);
}

fn arm_cursor_hide(state: &Rc<RefCell<ViewerState>>, delay: std::time::Duration) {
    let s = state.borrow();
    if s.ui_pinned || !s.autohide_ui || adw::StyleManager::default().is_high_contrast() {
        return;
    }
    // An AdwDialog shares the viewer's surface, so hiding the cursor would
    // hide it inside the dialog too.
    if s.window().visible_dialog().is_some() {
        return;
    }
    drop(s);
    let weak = Rc::downgrade(state);
    let id = glib::timeout_add_local_once(delay, move || {
        let Some(state) = weak.upgrade() else { return };
        let mut s = state.borrow_mut();
        s.cursor_hide_source = None;
        // The pointer moved since this timer was armed: wait the rest.
        let full = std::time::Duration::from_millis(CURSOR_HIDE_MS);
        if let Some(rest) = full.checked_sub(s.last_motion.elapsed())
            && !rest.is_zero()
        {
            drop(s);
            arm_cursor_hide(&state, rest);
            return;
        }
        // A dialog may have opened since the timer was armed.
        let window = s.window();
        // Over controls that stay, so does the cursor.
        if window.visible_dialog().is_some()
            || s.crop.is_some()
            || s.pointer_zone.is_some()
            || s.context_menu.is_visible()
        {
            return;
        }
        let cursor = gdk::Cursor::from_name("none", None);
        window.set_cursor(cursor.as_ref());
        s.cursor_hidden = true;
    });
    if let Some(old) = state.borrow_mut().cursor_hide_source.replace(id) {
        old.remove();
    }
}

fn cancel_cursor_hide(state: &Rc<RefCell<ViewerState>>) {
    if let Some(id) = state.borrow_mut().cursor_hide_source.take() {
        id.remove();
    }
}

/// Flip the accessibility pin: when pinned, every chrome element stays
/// visible and no timer fires. When unpinned, we re-enter the natural
/// edge-triggered flow.
fn toggle_ui_pin(state: &Rc<RefCell<ViewerState>>) {
    let pinned = {
        let mut s = state.borrow_mut();
        s.ui_pinned = !s.ui_pinned;
        s.ui_pinned
    };
    if pinned {
        cancel_top_hide(state);
        cancel_bottom_hide(state);
        cancel_osd_hide(state);
        cancel_cursor_hide(state);
    }
    let (toolbar_view, strip, osd, window, has_strip, has_osd, autohide) = {
        let s = state.borrow();
        (
            s.toolbar_view.clone(),
            s.strip_revealer.clone(),
            s.osd_revealer.clone(),
            s.window(),
            s.files.len() >= 2,
            !s.osd_label.label().is_empty(),
            s.autohide_ui,
        )
    };
    if pinned || !autohide {
        toolbar_view.set_reveal_top_bars(true);
        if has_strip {
            strip.set_reveal_child(true);
        }
        if pinned && has_osd {
            osd.set_reveal_child(true);
        }
        window.set_cursor(None);
    } else {
        // Collapse back to the clean default. Upcoming motion events will
        // re-reveal edges on demand.
        toolbar_view.set_reveal_top_bars(false);
        strip.set_reveal_child(false);
        osd.set_reveal_child(false);
        schedule_cursor_hide(state);
    }
}

fn handle_key(
    state: &Rc<RefCell<ViewerState>>,
    key: gdk::Key,
    _modifier: gdk::ModifierType,
) -> glib::Propagation {
    use gdk::Key;

    if viewer::crop::is_active(state) {
        return match key {
            Key::Escape => {
                viewer::crop::cancel(state);
                glib::Propagation::Stop
            }
            Key::Return | Key::KP_Enter | Key::ISO_Enter => {
                viewer::crop::apply(state);
                glib::Propagation::Stop
            }
            Key::F11 => {
                let win = state.borrow().window();
                win.set_fullscreened(!win.is_fullscreen());
                glib::Propagation::Stop
            }
            Key::Left | Key::Right | Key::Up | Key::Down => {
                let dirs = match key {
                    Key::Left => (-1.0, 0.0),
                    Key::Right => (1.0, 0.0),
                    Key::Up => (0.0, -1.0),
                    _ => (0.0, 1.0),
                };
                let resize = _modifier.contains(gdk::ModifierType::SHIFT_MASK);
                viewer::crop::nudge_selection(state, dirs, resize);
                glib::Propagation::Stop
            }
            // Navigation, zoom and view toggles would move the picture
            // under the selection; keep Tab and the bar's own keys working.
            Key::Page_Up
            | Key::Page_Down
            | Key::Home
            | Key::End
            | Key::BackSpace
            | Key::space
            | Key::plus
            | Key::equal
            | Key::KP_Add
            | Key::minus
            | Key::KP_Subtract
            | Key::_0
            | Key::KP_0
            | Key::_1
            | Key::KP_1
            | Key::f
            | Key::F
            | Key::g
            | Key::G
            | Key::h
            | Key::H
            | Key::t
            | Key::T => glib::Propagation::Stop,
            _ => glib::Propagation::Proceed,
        };
    }

    if key == Key::Escape && cancel_heavy_render(state) {
        return glib::Propagation::Stop;
    }
    match key {
        Key::Escape if viewer::edit_panel::is_open(state) => {
            viewer::edit_panel::close(state);
            return glib::Propagation::Stop;
        }
        // Plain E only: Ctrl/Alt+E belong to other shortcuts.
        Key::e | Key::E
            if !_modifier
                .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK) =>
        {
            viewer::edit_panel::toggle(state);
            return glib::Propagation::Stop;
        }
        Key::backslash => {
            viewer::edit_panel::show_original(state, viewer::edit_panel::Source::Key, true);
            return glib::Propagation::Stop;
        }
        Key::Escape => {
            // Like GNOME's image viewer: Esc first leaves fullscreen and
            // only closes the window when it is not fullscreen.
            let window = state.borrow().window();
            if window.is_fullscreen() {
                window.unfullscreen();
            } else {
                window.close();
            }
            return glib::Propagation::Stop;
        }
        Key::F11 => {
            let win = state.borrow().window();
            win.set_fullscreened(!win.is_fullscreen());
            return glib::Propagation::Stop;
        }
        Key::Menu => {
            show_context_menu(state, None);
            return glib::Propagation::Stop;
        }
        Key::F10 if _modifier.contains(gdk::ModifierType::SHIFT_MASK) => {
            show_context_menu(state, None);
            return glib::Propagation::Stop;
        }
        Key::h | Key::H => {
            toggle_ui_pin(state);
            return glib::Propagation::Stop;
        }
        Key::t | Key::T => {
            toggle_theater(state);
            return glib::Propagation::Stop;
        }
        Key::f | Key::F => {
            toggle_film_strip(state);
            return glib::Propagation::Stop;
        }
        Key::plus | Key::equal | Key::KP_Add => {
            zoom_in(state);
            pulse_osd(state);
            return glib::Propagation::Stop;
        }
        Key::minus | Key::KP_Subtract => {
            zoom_out(state);
            pulse_osd(state);
            return glib::Propagation::Stop;
        }
        Key::_0 | Key::KP_0 => {
            set_zoom(state, ZoomState::Fit);
            pulse_osd(state);
            return glib::Propagation::Stop;
        }
        Key::_1 | Key::KP_1 => {
            set_zoom(state, ZoomState::Scale(1.0));
            pulse_osd(state);
            return glib::Propagation::Stop;
        }
        Key::space => {
            toggle_slideshow(state);
            return glib::Propagation::Stop;
        }
        Key::g | Key::G => {
            toggle_histogram(state);
            return glib::Propagation::Stop;
        }
        _ => {}
    }

    let total = state.borrow().files.len();
    if total == 0 {
        return glib::Propagation::Proceed;
    }

    let new_idx = match key {
        Key::Right | Key::Page_Down => Some((state.borrow().idx + 1) % total),
        Key::Left | Key::Page_Up | Key::BackSpace => {
            let cur = state.borrow().idx;
            Some(if cur == 0 { total - 1 } else { cur - 1 })
        }
        Key::Home => Some(0),
        Key::End => Some(total - 1),
        _ => None,
    };

    match new_idx {
        Some(idx) => {
            if !can_leave_current(state) {
                return glib::Propagation::Stop;
            }
            {
                let mut s = state.borrow_mut();
                s.idx = idx;
                // Reset to Fit on every file switch so each new image
                // shows whole rather than at the previous file's zoom.
                s.zoom = ZoomState::Fit;
            }
            update_display(state);
            pulse_osd(state);
            glib::Propagation::Stop
        }
        None => glib::Propagation::Proceed,
    }
}

/// Next file, wrapping around, at Fit zoom so each slideshow image shows
/// whole.
fn advance_one(state: &Rc<RefCell<ViewerState>>) -> bool {
    let total = state.borrow().files.len();
    if total < 2 {
        return false;
    }
    if !can_leave_current(state) {
        return false;
    }
    {
        let mut s = state.borrow_mut();
        s.idx = (s.idx + 1) % total;
        s.zoom = ZoomState::Fit;
    }
    update_display(state);
    pulse_osd(state);
    true
}

fn navigate_relative(state: &Rc<RefCell<ViewerState>>, delta: isize) {
    let total = state.borrow().files.len();
    if total < 2 {
        return;
    }
    if !can_leave_current(state) {
        return;
    }
    {
        let mut s = state.borrow_mut();
        s.idx = (s.idx as isize + delta).rem_euclid(total as isize) as usize;
        s.zoom = ZoomState::Fit;
    }
    update_display(state);
    pulse_osd(state);
}

/// Space: start or pause the slideshow; a single file has none.
fn toggle_slideshow(state: &Rc<RefCell<ViewerState>>) {
    let total = state.borrow().files.len();
    if total < 2 {
        return;
    }
    let active = state.borrow().slideshow_source.is_some();
    if active {
        if let Some(id) = state.borrow_mut().slideshow_source.take() {
            id.remove();
        }
        let s = state.borrow();
        s.osd_label.set_text(&gettext("Slideshow: paused"));
        drop(s);
        pulse_osd(state);
        return;
    }
    let interval = state.borrow().slideshow_interval_s.max(1);
    let clone = state.clone();
    let id = glib::timeout_add_seconds_local(interval, move || {
        // The window may have closed between ticks: touch no widget then.
        {
            let s = clone.borrow();
            if !s.window().is_visible() || s.files.is_empty() {
                drop(s);
                clone.borrow_mut().slideshow_source = None;
                return glib::ControlFlow::Break;
            }
        }
        if advance_one(&clone) {
            glib::ControlFlow::Continue
        } else {
            clone.borrow_mut().slideshow_source = None;
            glib::ControlFlow::Break
        }
    });
    state.borrow_mut().slideshow_source = Some(id);
    let s = state.borrow();
    s.osd_label.set_text(
        &gettext("Slideshow: every {interval} s").replace("{interval}", &interval.to_string()),
    );
    drop(s);
    pulse_osd(state);
}

/// `G`: toggle the histogram overlay. The OSD confirms it, since the small
/// overlay in the top-right corner is easy to miss.
fn toggle_histogram(state: &Rc<RefCell<ViewerState>>) {
    let area = state.borrow().histogram_area.clone();
    let now_visible = !area.is_visible();
    area.set_visible(now_visible);
    if now_visible {
        area.queue_draw();
    }
    {
        let s = state.borrow();
        s.osd_label.set_text(&if now_visible {
            gettext("Histogram on")
        } else {
            gettext("Histogram off")
        });
    }
    pulse_osd(state);
}

/// Each channel is scaled to its own peak, so a very dark photo still shows
/// a shape. Narrower than 256 pixels, a column sums its bins, so isolated
/// peaks are not lost.
fn draw_histogram(state: &Rc<RefCell<ViewerState>>, cr: &gtk::cairo::Context, w: i32, h: i32) {
    let hist = state.borrow().histogram;
    // The rounded OSD background comes from CSS; bars sit inside a margin
    // so they never touch the corners.
    const INSET: f64 = 8.0;
    cr.translate(INSET, INSET);
    let w = (f64::from(w) - 2.0 * INSET).max(1.0);
    let h = (f64::from(h) - 2.0 * INSET).max(1.0);

    let cols = (w as usize).max(1);
    let mut bars = vec![[0u32; 3]; cols];
    for (i, channel) in hist.chunks(256).enumerate() {
        for (bin, &v) in channel.iter().enumerate() {
            let col = (bin * cols) / 256;
            bars[col][i] = bars[col][i].saturating_add(v);
        }
    }
    let max_per_channel: [u32; 3] = [
        bars.iter().map(|b| b[0]).max().unwrap_or(1).max(1),
        bars.iter().map(|b| b[1]).max().unwrap_or(1).max(1),
        bars.iter().map(|b| b[2]).max().unwrap_or(1).max(1),
    ];
    let inner_h = h;
    // Drawn B, G, R so red ends on top where channels overlap.
    let channels: [(usize, (f64, f64, f64)); 3] =
        [(2, (0.20, 0.55, 1.00)), (1, (0.30, 0.90, 0.40)), (0, (1.00, 0.30, 0.30))];
    for (idx, (r, g, b)) in channels {
        cr.set_source_rgba(r, g, b, 0.75);
        for (i, bucket) in bars.iter().enumerate() {
            let v = f64::from(bucket[idx]) / f64::from(max_per_channel[idx]);
            let bar_h = v * inner_h;
            cr.rectangle(i as f64, h - bar_h, 1.0, bar_h);
        }
        let _ = cr.fill();
    }
}

/// Push an in-memory edit and render every pending edit over the file
/// again. Rendering from the original avoids cumulative drift and makes
/// Undo a pop of `pending_ops`.
fn apply_edit(state: &Rc<RefCell<ViewerState>>, op: EditOp) {
    viewer::edit_panel::flush_commit(state);
    let path = {
        let s = state.borrow();
        if s.files.is_empty() || s.saving || s.edit.busy() {
            return;
        }
        s.files[s.idx].clone()
    };
    let previous = {
        let mut s = state.borrow_mut();
        let previous = edit_history(&s);
        s.pending_ops.push(op);
        s.redo_ops.clear();
        previous
    };
    rebuild_edited_texture(state, &path, previous);
    refresh_title(state);
    sync_edit_actions(state);
    pulse_osd(state);
}

/// Render `pending_ops` over the file on disk on the decode thread.
/// `previous` is the history (pending, redo) on screen before this change:
/// when the render has to run a heavy tool again, Cancel returns to it.
fn rebuild_edited_texture(
    state: &Rc<RefCell<ViewerState>>,
    path: &Path,
    previous: (Vec<EditOp>, Vec<EditOp>),
) {
    let (ops, heavy) = {
        let s = state.borrow();
        let heavy = s.loader.needs_heavy(path, &s.pending_ops);
        (s.pending_ops.clone(), heavy)
    };
    request_frame(state, path.to_path_buf(), ops);
    let bar = {
        let mut s = state.borrow_mut();
        if heavy {
            // Edits during the render keep the history it started from.
            s.heavy_restore.get_or_insert(previous);
        } else {
            s.heavy_restore = None;
        }
        s.heavy_render.clone()
    };
    bar.set_visible(heavy);
}

/// Stop a heavy re-render and return to the history that was on screen.
/// Returns false when no such render is running.
fn cancel_heavy_render(state: &Rc<RefCell<ViewerState>>) -> bool {
    let (path, previous) = {
        let mut s = state.borrow_mut();
        let Some((pending, redo)) = s.heavy_restore.take() else { return false };
        let previous = edit_history(&s);
        s.pending_ops = pending;
        s.redo_ops = redo;
        (s.files[s.idx].clone(), previous)
    };
    rebuild_edited_texture(state, &path, previous);
    refresh_title(state);
    sync_edit_actions(state);
    viewer::edit_panel::refresh(state);
    state.borrow().osd_label.set_text(&gettext("Canceled"));
    pulse_osd(state);
    true
}

/// The current frame arrived, or the viewer left the file.
fn end_heavy_render(state: &Rc<RefCell<ViewerState>>) {
    let bar = {
        let mut s = state.borrow_mut();
        s.heavy_restore = None;
        s.heavy_render.clone()
    };
    bar.set_visible(false);
}

/// History snapshot handed to [`rebuild_edited_texture`].
fn edit_history(s: &ViewerState) -> (Vec<EditOp>, Vec<EditOp>) {
    (s.pending_ops.clone(), s.redo_ops.clone())
}

/// `img` with the light edit `op` applied; `Err` with core's reason when the
/// result would pass the processing limits, so a save never drops an edit.
fn apply_op_to_image(img: image::DynamicImage, op: EditOp) -> Result<image::DynamicImage, String> {
    Ok(match op {
        EditOp::RotateCw => img.rotate90(),
        EditOp::RotateCcw => img.rotate270(),
        EditOp::Rotate180 => img.rotate180(),
        EditOp::FlipH => img.fliph(),
        EditOp::FlipV => img.flipv(),
        EditOp::Crop { x, y, w, h } => {
            // The rectangle was chosen on this very image; clamp anyway so
            // a stale op can never ask for pixels outside it.
            let (iw, ih) = (img.width(), img.height());
            if iw == 0 || ih == 0 {
                return Ok(img);
            }
            let x = x.min(iw - 1);
            let y = y.min(ih - 1);
            img.crop_imm(x, y, w.clamp(1, iw - x), h.clamp(1, ih - y))
        }
        EditOp::Adjust { .. } => match viewer::edits::AdjustValues::from_op(op) {
            Some(values) => bigimage_core::adjust::apply_to(img, values.core()),
            None => img,
        },
        EditOp::Resize { w, h } => {
            let mode = ResizeMode::Exact { width: w.max(1), height: h.max(1) };
            bigimage_core::resize::apply_to(&img, mode, Filter::Lanczos3)
                .map_err(|error| core_error_text(&error))?
        }
        EditOp::Straighten { tenths } => {
            bigimage_core::rotate::straighten(&img, f64::from(tenths) / 10.0)
                .map_err(|error| core_error_text(&error))?
        }
        // Fallible and slow: see `apply_op`.
        EditOp::RemoveBackground | EditOp::Upscale { .. } | EditOp::Denoise => img,
    })
}

/// Heavy operations actually computed, for tests of the edit cache.
#[cfg(test)]
static HEAVY_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
fn heavy_runs() -> usize {
    HEAVY_RUNS.load(Ordering::SeqCst)
}

/// Run a slow operation (background removal, upscale, denoise), reporting
/// its [`bigimage_ai::Stage`]s through `progress`. A cancel scoped with
/// [`crate::codec::with_cancel`] stops the network at its next step.
fn apply_heavy(
    img: image::DynamicImage,
    op: EditOp,
    progress: &mut dyn FnMut(bigimage_ai::Stage),
) -> Result<image::DynamicImage, String> {
    #[cfg(test)]
    HEAVY_RUNS.fetch_add(1, Ordering::SeqCst);
    let mut control = |stage| {
        progress(stage);
        if crate::codec::cancelled() {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    };
    let result = match op {
        EditOp::RemoveBackground => {
            bigimage_ai::background::remove_background_with_progress(&img, &mut control)
        }
        EditOp::Upscale { factor, ai } => {
            let method = if ai {
                bigimage_ai::upscale::Method::RealEsrgan
            } else {
                bigimage_ai::upscale::Method::Lanczos
            };
            bigimage_ai::upscale::upscale(&img, factor.clamp(2, 4), method, &mut control)
        }
        EditOp::Denoise => bigimage_ai::denoise::denoise(&img, &mut control),
        other => return apply_op_to_image(img, other),
    };
    result.map_err(|error| ai_error_text(&error))
}

/// Why `model` cannot run now, or `None` when it can.
pub(in crate::gui) fn model_unavailable(model: &bigimage_ai::ModelInfo) -> Option<String> {
    match model.availability() {
        bigimage_ai::Availability::Ready => None,
        bigimage_ai::Availability::NotBuilt => Some(no_ai_build_message()),
        bigimage_ai::Availability::Missing { .. } if installer_available() => {
            Some(fill(&gettext("{model} is not installed."), &[("model", model.name)]))
        }
        bigimage_ai::Availability::Missing { .. } => {
            Some(missing_model_message(model.name, model.package))
        }
        bigimage_ai::Availability::Unreadable { path, error } => {
            Some(weights_unreadable_message(model.name, &path, &error))
        }
    }
}

fn apply_op(img: image::DynamicImage, op: EditOp) -> Result<image::DynamicImage, String> {
    if viewer::edits::is_heavy(&op) {
        apply_heavy(img, op, &mut |_| {})
    } else {
        apply_op_to_image(img, op)
    }
}

/// Every pending edit applied to `img`, in order, with superseded slider
/// gestures skipped.
fn render_edits(img: image::DynamicImage, ops: &[EditOp]) -> Result<image::DynamicImage, String> {
    viewer::edits::effective_ops(ops).into_iter().try_fold(img, apply_op)
}

/// `path` with `ops` applied, starting from the longest prefix already
/// in `cache` and remembering the result of every heavy operation, so
/// later edits, Undo and Redo do not run it again.
fn render_cached(
    path: &Path,
    ops: &[EditOp],
    cache: Option<&Mutex<viewer::edits::EditCache>>,
) -> Result<image::DynamicImage, String> {
    fn lock(
        cache: &Mutex<viewer::edits::EditCache>,
    ) -> std::sync::MutexGuard<'_, viewer::edits::EditCache> {
        cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    let effective = viewer::edits::effective_ops(ops);
    // Plain viewing keeps no extra copy of the decoded file.
    let cache = cache.filter(|_| !effective.is_empty());
    let modified = file_modified(path);
    let hit = cache.and_then(|cache| lock(cache).best(path, modified, &effective));
    let (mut img, done) = match hit {
        Some((len, img)) => ((*img).clone(), len),
        None => {
            let img = bigimage_core::open_image(path).map_err(|error| image_error_text(&error))?;
            if let Some(cache) = cache {
                lock(cache).insert(path, modified, Vec::new(), Arc::new(img.clone()));
            }
            (img, 0)
        }
    };
    for (i, op) in effective.iter().enumerate().skip(done) {
        img = apply_op(img, *op)?;
        if let (Some(cache), true) = (cache, viewer::edits::is_heavy(op)) {
            lock(cache).insert(path, modified, effective[..=i].to_vec(), Arc::new(img.clone()));
        }
    }
    Ok(img)
}

/// Enable the edit actions only when they can act, so their menu items and
/// shortcuts (`Ctrl+S` with nothing to save) are insensitive otherwise.
fn sync_edit_actions(state: &Rc<RefCell<ViewerState>>) {
    let s = state.borrow();
    // Crop mode suspends these actions and restores them when it ends.
    if s.crop.is_some() {
        return;
    }
    let has_ops = !s.pending_ops.is_empty();
    // A panel tool (background removal, upscale) also holds the history.
    let idle = !s.saving && !s.edit.busy();
    if let Some(action) = s.window().lookup_action("save-edits")
        && let Some(simple) = action.downcast_ref::<gio::SimpleAction>()
    {
        simple.set_enabled(has_ops && idle);
    }
    if let Some(action) = s.window().lookup_action("undo")
        && let Some(simple) = action.downcast_ref::<gio::SimpleAction>()
    {
        simple.set_enabled(has_ops && idle);
    }
    if let Some(action) = s.window().lookup_action("redo")
        && let Some(simple) = action.downcast_ref::<gio::SimpleAction>()
    {
        simple.set_enabled(!s.redo_ops.is_empty() && idle);
    }
    // Trashing during a save would let the save's final rename bring the
    // file back from the trash.
    for name in ["rotate-cw", "rotate-ccw", "rotate-180", "flip-h", "flip-v", "crop", "trash"] {
        if let Some(action) = s.window().lookup_action(name)
            && let Some(simple) = action.downcast_ref::<gio::SimpleAction>()
        {
            simple.set_enabled(idle && !s.files.is_empty());
        }
    }
    drop(s);
    viewer::edit_panel::sync_sensitivity(state);
}

fn undo_edit(state: &Rc<RefCell<ViewerState>>) {
    viewer::edit_panel::flush_commit(state);
    let (path, previous) = {
        let mut s = state.borrow_mut();
        if s.saving || s.edit.busy() {
            return;
        }
        let previous = edit_history(&s);
        let Some(op) = s.pending_ops.pop() else { return };
        s.redo_ops.push(op);
        (s.files[s.idx].clone(), previous)
    };
    rebuild_edited_texture(state, &path, previous);
    refresh_title(state);
    sync_edit_actions(state);
    pulse_osd(state);
}

fn redo_edit(state: &Rc<RefCell<ViewerState>>) {
    viewer::edit_panel::flush_commit(state);
    let (path, previous) = {
        let mut s = state.borrow_mut();
        if s.saving || s.edit.busy() {
            return;
        }
        let previous = edit_history(&s);
        let Some(op) = s.redo_ops.pop() else { return };
        s.pending_ops.push(op);
        (s.files[s.idx].clone(), previous)
    };
    rebuild_edited_texture(state, &path, previous);
    refresh_title(state);
    sync_edit_actions(state);
    pulse_osd(state);
}

/// Save the pending edits into the file itself, after a confirmation: a
/// JPEG loses quality on every re-encode.
fn save_edits(state: &Rc<RefCell<ViewerState>>) {
    save_edits_then(state, || {});
}

/// [`save_edits`], running `after_save` once the file holds the edits.
fn save_edits_then(state: &Rc<RefCell<ViewerState>>, after_save: impl FnOnce() + 'static) {
    viewer::edit_panel::flush_commit(state);
    let (window, path) = {
        let s = state.borrow();
        if s.pending_ops.is_empty() || s.files.is_empty() || s.saving {
            return;
        }
        (s.window(), s.files[s.idx].clone())
    };
    // Known before asking for confirmation: no point in a dialog that can
    // only end in a failure.
    if save_format(&path).is_none() {
        present_save_failure(state, &SaveFailure::NoEncoder);
        return;
    }
    let name = crate::codec::printable_name(&path);
    let is_jpeg = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| matches!(s.to_ascii_lowercase().as_str(), "jpg" | "jpeg"))
        .unwrap_or(false);
    // A JPEG that is only turned keeps its compressed pixels.
    let reencoded = viewer::edits::turn_of(&state.borrow().pending_ops).is_none();
    let mut body = if is_jpeg && reencoded {
        format!(
            "\"{name}\"\n\n{}",
            gettext(
                "The file will be overwritten. JPEG is re-encoded every time it is saved; this may reduce quality."
            )
        )
    } else {
        format!("\"{name}\"\n\n{}", gettext("The file will be overwritten."))
    };
    let keeps_metadata = save_format(&path)
        .is_some_and(|format| bigimage_core::metadata::preserved_by(format).is_complete());
    if !keeps_metadata {
        body.push_str("\n\n");
        body.push_str(&gettext("This format does not keep all of the photo's metadata (date, camera, color profile); anything it does not support will be removed or converted."));
    }
    let alert = adw::AlertDialog::builder().heading(gettext("Save changes?")).body(body).build();
    alert.add_response("cancel", &gettext("Cancel"));
    alert.add_response("save", &gettext("Save"));
    alert.set_response_appearance("save", adw::ResponseAppearance::Suggested);
    alert.set_default_response(Some("save"));
    alert.set_close_response("cancel");

    let state = state.clone();
    let after_save = Cell::new(Some(after_save));
    alert.connect_response(Some("save"), move |_, _| {
        if let Some(after_save) = after_save.take() {
            write_pending_edits(&state, &path, after_save);
        }
    });
    alert.present(Some(&window));
}

/// Write the pending edits of `path` to the file on a worker, then run
/// `after_save` if it succeeded.
fn write_pending_edits(
    state: &Rc<RefCell<ViewerState>>,
    path: &Path,
    after_save: impl FnOnce() + 'static,
) {
    // Read the edits now, not when the dialog opened: an undo or a
    // navigation while it was up changes what is to be written.
    let (ops, spinner) = {
        let mut s = state.borrow_mut();
        let current = s.files.get(s.idx).map(PathBuf::as_path) == Some(path);
        if !current || s.pending_ops.is_empty() || s.saving {
            return;
        }
        s.saving = true;
        (s.pending_ops.clone(), s.loading_spinner.clone())
    };
    spinner.set_visible(true);
    sync_edit_actions(state);

    let worker_path = path.to_path_buf();
    let job = gio::spawn_blocking(move || write_edits_to_disk(&worker_path, &ops));

    // Awaited on the GTK loop instead of polled on a timer.
    let state = state.clone();
    let path = path.to_path_buf();
    glib::MainContext::default().spawn_local(async move {
        // A panicking encoder ends the save as a failure.
        let result = job
            .await
            .unwrap_or_else(|_| Err(SaveFailure::Other("save worker panicked".to_string())));
        finish_save(&state, &path, result, after_save);
    });
}

/// Show how the save of `path` ended; on success the viewer adopts the
/// written file and `after_save` runs.
fn finish_save(
    state: &Rc<RefCell<ViewerState>>,
    path: &Path,
    result: Result<Vec<bigimage_core::MetadataLoss>, SaveFailure>,
    after_save: impl FnOnce(),
) {
    let dropped = result.as_ref().ok().cloned().unwrap_or_default();
    let spinner = {
        let mut s = state.borrow_mut();
        s.saving = false;
        if result.is_ok() {
            s.pending_ops.clear();
            s.redo_ops.clear();
            s.loader.clear_cache();
            s.clean_frame = None;
            // The file on disk now holds the edits: working copies
            // and the original view (hold `\`) made from the old
            // bytes are stale.
            viewer::edit_panel::forget_file_pixels(&mut s);
        }
        s.loading_spinner.clone()
    };
    spinner.set_visible(false);
    refresh_title(state);
    sync_edit_actions(state);
    match result {
        Ok(_) => {
            adopt_saved_frame(state, path);
            match metadata_loss_notice(&dropped) {
                Some(notice) => {
                    tracing::info!(?path, ?dropped, "save: metadata dropped");
                    state.borrow().osd_label.set_text(&notice);
                    pulse_osd_for(state, OSD_NOTICE_MS);
                }
                None => {
                    state.borrow().osd_label.set_text(&gettext("Saved"));
                    pulse_osd(state);
                }
            }
            after_save();
        }
        Err(failure) => {
            tracing::error!(?path, ?failure, "save: writing the edits failed");
            present_save_failure(state, &failure);
        }
    }
}

/// The texture on screen is now what the file holds: cache it under the
/// new modification time, show it in the film strip and resume the
/// neighbor prefetch that pending edits had paused.
fn adopt_saved_frame(state: &Rc<RefCell<ViewerState>>, path: &Path) {
    {
        let mut s = state.borrow_mut();
        // A frame still on its way would cache the pre-edit texture under the
        // saved file's new modification time.
        let current = s.current_ready && s.files.get(s.idx).is_some_and(|p| p == path);
        if let (true, Some(texture)) = (current, s.texture.clone()) {
            s.shown_path = Some(path.to_path_buf());
            paint_current_thumb(&s, &texture);
            let frame = CachedFrame {
                path: path.to_path_buf(),
                modified: file_modified(path),
                texture,
                natural: s.natural,
                histogram: s.histogram,
                icc_ignored: false,
            };
            s.clean_frame = Some(frame.clone());
            remember_frame(&mut s, frame);
        }
    }
    schedule_prefetch(state);
}

/// Why an in-place save did not happen, in terms the user can act on.
#[derive(Debug)]
enum SaveFailure {
    /// Animated or multi-page file (or one that cannot be inspected):
    /// re-encoding a single frame would destroy the rest.
    NotStatic,
    /// No encoder for this extension.
    NoEncoder,
    PermissionDenied,
    Other(String),
}

impl SaveFailure {
    fn from_core(error: bigimage_core::BigImageError) -> Self {
        match &error {
            bigimage_core::BigImageError::Io(io)
                if io.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                Self::PermissionDenied
            }
            _ => Self::Other(core_error_text(&error)),
        }
    }

    fn from_image(error: image::ImageError) -> Self {
        match error {
            image::ImageError::IoError(io) => Self::from_io(io),
            other => Self::Other(image_error_text(&other)),
        }
    }

    fn from_io(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            Self::PermissionDenied
        } else {
            Self::Other(error.to_string())
        }
    }

    fn message(&self) -> String {
        match self {
            Self::NotStatic => gettext(
                "This file is animated, has multiple pages or could not be checked. Rotating or flipping and saving would discard the other frames, so it was not changed.",
            ),
            Self::NoEncoder => gettext(
                "BigIris cannot write this format. The changes cannot be saved to the file itself.",
            ),
            Self::PermissionDenied => gettext("No permission to modify this file or its folder."),
            Self::Other(detail) => {
                fill(&gettext("The file was not changed. Details: {detail}"), &[("detail", detail)])
            }
        }
    }
}

/// Explain a failed save and offer a way out: navigation stays blocked
/// while edits are pending, so the user can discard them from here.
fn present_save_failure(state: &Rc<RefCell<ViewerState>>, failure: &SaveFailure) {
    let window = state.borrow().window();
    let alert = adw::AlertDialog::builder()
        .heading(gettext("Could not save"))
        .body(failure.message())
        .build();
    alert.add_response("keep", &gettext("Keep changes"));
    alert.add_response("discard", &gettext("Discard changes"));
    alert.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
    alert.set_default_response(Some("keep"));
    alert.set_close_response("keep");
    let weak = Rc::downgrade(state);
    alert.connect_response(Some("discard"), move |_, _| {
        if let Some(state) = weak.upgrade() {
            discard_edits(&state);
        }
    });
    alert.present(Some(&window));
}

/// Drop every pending edit and show the file as it is on disk.
fn discard_edits(state: &Rc<RefCell<ViewerState>>) {
    let (path, previous) = {
        let mut s = state.borrow_mut();
        if s.saving || s.files.is_empty() {
            return;
        }
        let previous = edit_history(&s);
        s.pending_ops.clear();
        s.redo_ops.clear();
        (s.files[s.idx].clone(), previous)
    };
    rebuild_edited_texture(state, &path, previous);
    refresh_title(state);
    sync_edit_actions(state);
}

/// Replace the file atomically with the edits applied, keeping permissions,
/// EXIF and color profile where the format allows and a JPEG's source
/// quality. Returns the metadata that could not be kept.
fn write_edits_to_disk(
    path: &Path,
    ops: &[EditOp],
) -> Result<Vec<bigimage_core::MetadataLoss>, SaveFailure> {
    let target = if path.symlink_metadata().map_err(SaveFailure::from_io)?.file_type().is_symlink()
    {
        path.canonicalize().map_err(SaveFailure::from_io)?
    } else {
        path.to_path_buf()
    };
    let format = save_format(&target).ok_or(SaveFailure::NoEncoder)?;
    // The confined decoder reports animation as a generic decode error,
    // so any failure here is presented as "not a static image".
    bigimage_core::content::ensure_static(&target)
        // Detected by content: an in-place save drops the other entries of
        // a container whatever its name says.
        .and_then(|()| bigimage_core::content::ensure_single_entry(&target, None))
        .map_err(|error| {
            tracing::warn!(%error, "save: file is not a static image");
            SaveFailure::NotStatic
        })?;
    if let Some(turn) = viewer::edits::turn_of(ops) {
        // Turns that cancel each other out leave the file as it is.
        if turn == image::metadata::Orientation::NoTransforms {
            return Ok(Vec::new());
        }
        if format == Format::Jpeg && turn_jpeg_in_place(&target, turn)? {
            return Ok(Vec::new());
        }
    }
    let (img, extras) = crate::codec::open_for_resave(&target).map_err(SaveFailure::from_image)?;
    let edited = render_edits(img, ops).map_err(SaveFailure::Other)?;
    let report = bigimage_core::save_image_preserving_metadata_report(
        edited,
        target,
        format,
        &resave_options(format, extras.quality),
        OverwritePolicy::Replace,
        &extras.source,
    )
    .map_err(SaveFailure::from_core)?;
    Ok([extras.losses(), report.dropped].concat())
}

/// Turn a JPEG by rewriting its EXIF orientation: no quality is lost and
/// nothing is encoded. False when the file has to be re-encoded instead.
fn turn_jpeg_in_place(
    path: &Path,
    turn: image::metadata::Orientation,
) -> Result<bool, SaveFailure> {
    match crate::codec::plan_turn(path, turn) {
        Ok(Some(splice)) => bigimage_core::turn::apply_splice(path, &splice)
            .map(|()| true)
            .map_err(SaveFailure::from_core),
        Ok(None) => Ok(false),
        Err(error) => {
            tracing::warn!(%error, "save: orientation not editable, re-encoding");
            Ok(false)
        }
    }
}

/// Encoder options for an in-place save, which may be repeated on the
/// same file: a JPEG keeps the quality its source was estimated at, WebP
/// stays lossless as before, and everything else aims for the highest
/// visual target (PNG stays lossless) to avoid generation loss.
fn resave_options(format: Format, source_quality: Option<u8>) -> EncodeOptions {
    let default = EncodeOptions {
        target: bigimage_core::QualityTarget::Maximum,
        // The window waits for this save.
        fast: true,
        ..EncodeOptions::default()
    };
    match format {
        Format::Jpeg => EncodeOptions { quality: source_quality.or(default.quality), ..default },
        Format::WebP => EncodeOptions { quality: Some(100), ..default },
        _ => default,
    }
}

/// OSD notice after a save that could not keep some source metadata, or
/// `None` when everything survived.
fn metadata_loss_notice(dropped: &[bigimage_core::MetadataLoss]) -> Option<String> {
    use bigimage_core::MetadataLoss;
    let mut reasons: Vec<String> = Vec::new();
    for loss in dropped {
        let reason = match loss {
            MetadataLoss::ExifUnsupported => gettext("the format does not store EXIF"),
            MetadataLoss::ExifTooLarge => gettext("EXIF too large for this format"),
            MetadataLoss::ExifInvalid => gettext("invalid EXIF"),
            MetadataLoss::IccUnsupported | MetadataLoss::IccMismatched => {
                gettext("color profile converted to sRGB")
            }
            MetadataLoss::IccDiscarded => gettext("invalid color profile ignored"),
            _ => gettext("unsupported metadata"),
        };
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    if reasons.is_empty() {
        return None;
    }
    Some(fill(
        &gettext("Saved. Some metadata could not be kept: {list}"),
        &[("list", &reasons.join("; "))],
    ))
}

/// Encoder for an in-place save of `path`, chosen by its extension.
fn save_format(path: &Path) -> Option<Format> {
    image::ImageFormat::from_path(path).ok().and_then(Format::from_image_format)
}

/// Zoom level as the user sees it. Fitting shows the actual percentage,
/// like GNOME's image viewer, instead of a mode name.
fn zoom_percent_label(s: &ViewerState) -> String {
    if s.texture.is_none() {
        return "—".to_string();
    }
    let viewport = (
        s.scroller.hadjustment().page_size().max(f64::from(s.scroller.width())) as i32,
        s.scroller.vadjustment().page_size().max(f64::from(s.scroller.height())) as i32,
    );
    let scale = effective_scale(zoom::requested_zoom(s), s.natural, viewport);
    format!("{}%", (scale * 100.0).round() as i32)
}

/// Effective on-screen scale factor — used to anchor zoom-in from `Fit` at
/// the current visual size, so the first click doesn't teleport the image.
fn effective_scale(zoom: ZoomState, natural: (u32, u32), viewport: (i32, i32)) -> f64 {
    match zoom {
        ZoomState::Scale(s) => s,
        ZoomState::Fit => {
            if natural.0 == 0 || natural.1 == 0 || viewport.0 <= 0 || viewport.1 <= 0 {
                return 1.0;
            }
            let sx = f64::from(viewport.0) / f64::from(natural.0);
            let sy = f64::from(viewport.1) / f64::from(natural.1);
            sx.min(sy).min(1.0)
        }
    }
}

fn update_display(state: &Rc<RefCell<ViewerState>>) {
    let path = {
        let s = state.borrow();
        s.files[s.idx].clone()
    };
    state.borrow_mut().clean_frame = None;
    // Reaching another file starts a new edit history. `pending_ops` is
    // guaranteed empty by the navigation guard, while a redo-only branch
    // (after undoing back to the original) must not leak into the next image.
    state.borrow_mut().redo_ops.clear();
    // An AI tool still running belongs to the previous file: its result
    // would be dropped, and it would keep the new file's edits locked.
    viewer::edit_panel::cancel_tool(state);
    end_heavy_render(state);
    state.borrow().loader.clear_cache();
    sync_edit_actions(state);
    if !show_cached_frame(state, &path) {
        let in_flight = state.borrow().prefetching.as_ref() == Some(&path);
        if in_flight {
            let mut s = state.borrow_mut();
            zoom::cancel_pending(&mut s);
            // Drop any older decode still running for the previous file.
            s.load_generation = s.load_generation.wrapping_add(1);
            s.current_ready = false;
            s.awaiting_prefetch = true;
        } else {
            request_frame(state, path, Vec::new());
        }
    }
    refresh_title(state);
}

/// Show `path` from the prefetch cache. Returns false when it is not
/// there or the file changed on disk since it was decoded.
fn show_cached_frame(state: &Rc<RefCell<ViewerState>>, path: &Path) -> bool {
    let modified = file_modified(path);
    let icc_ignored = {
        let mut s = state.borrow_mut();
        let Some(pos) = s.frame_cache.iter().position(|frame| frame.path == path) else {
            return false;
        };
        if modified.is_none() || s.frame_cache[pos].modified != modified {
            s.frame_cache.remove(pos);
            return false;
        }
        let frame = s.frame_cache[pos].clone();
        zoom::cancel_pending(&mut s);
        s.load_generation = s.load_generation.wrapping_add(1);
        s.awaiting_prefetch = false;
        s.current_ready = true;
        s.clean_frame = Some(frame.clone());
        show_frame(&mut s, frame.texture, frame.natural, frame.histogram, Some(path));
        frame.icc_ignored
    };
    show_page(state, "picture");
    if icc_ignored {
        notice_ignored_profile(state);
    }
    schedule_prefetch(state);
    true
}

/// Tell the user the shown file's color profile is broken and was ignored.
fn notice_ignored_profile(state: &Rc<RefCell<ViewerState>>) {
    let osd = state.borrow().osd_label.clone();
    osd.set_text(&gettext("This image's color profile is corrupted; colors may be inaccurate"));
    pulse_osd_for(state, OSD_NOTICE_MS);
}

/// Switch the central stack to `page` (`picture`, `error` or `empty`).
/// Takes the state rather than a borrow: a page switch moves widgets under
/// the pointer, whose crossing handlers borrow the state synchronously.
fn show_page(state: &Rc<RefCell<ViewerState>>, page: &str) {
    let stack = state.borrow().stack.clone();
    stack.set_visible_child_name(page);
}

/// `clean` names the file when `texture` holds its unedited pixels; edited
/// previews pass `None` so the film strip never shows unsaved edits. The
/// caller shows the `picture` page with [`show_page`] once its borrow ends.
fn show_frame(
    s: &mut ViewerState,
    texture: gdk::Texture,
    natural: (u32, u32),
    histogram: Histogram,
    clean: Option<&Path>,
) {
    s.natural = natural;
    s.histogram = histogram;
    s.shown_path = clean.map(Path::to_path_buf);
    if clean.is_some() {
        paint_current_thumb(s, &texture);
    }
    s.texture = Some(texture);
    apply_zoom(s);
    show_zoom_level(s);
    s.histogram_area.queue_draw();
}

/// Keep the cached neighbors drawn in the invisible warm-up slots.
fn refresh_warm_slots(s: &ViewerState) {
    let neighbors = neighbor_paths(s);
    for (i, slot) in s.warm_slots.iter().enumerate() {
        let texture = neighbors
            .get(i)
            .and_then(|path| s.frame_cache.iter().find(|frame| &frame.path == path))
            .map(|frame| frame.texture.clone());
        slot.set_paintable(texture.as_ref());
    }
}

fn remember_frame(s: &mut ViewerState, frame: CachedFrame) {
    if u64::from(frame.natural.0) * u64::from(frame.natural.1) > PREFETCH_MAX_PIXELS {
        return;
    }
    s.frame_cache.retain(|cached| cached.path != frame.path);
    s.frame_cache.push(frame);
}

/// Previous and next files, nearest first, without the current one.
fn neighbor_paths(s: &ViewerState) -> Vec<PathBuf> {
    let total = s.files.len();
    if total < 2 {
        return Vec::new();
    }
    let next = (s.idx + 1) % total;
    let previous = (s.idx + total - 1) % total;
    let mut paths = vec![s.files[next].clone()];
    if previous != next {
        paths.push(s.files[previous].clone());
    }
    paths
}

/// Decode the next missing neighbor, one at a time, once the current
/// image is on screen, and free frames outside the neighbors.
fn schedule_prefetch(state: &Rc<RefCell<ViewerState>>) {
    let mut s = state.borrow_mut();
    let wanted = neighbor_paths(&s);
    let current = s.files.get(s.idx).cloned();
    s.frame_cache
        .retain(|frame| current.as_ref() == Some(&frame.path) || wanted.contains(&frame.path));
    refresh_warm_slots(&s);
    if !s.current_ready || s.prefetching.is_some() || !s.pending_ops.is_empty() {
        return;
    }
    let missing = wanted.into_iter().find(|path| {
        !s.frame_cache.iter().any(|frame| &frame.path == path) && !s.prefetch_skip.contains(path)
    });
    if let Some(path) = missing {
        s.prefetching = Some(path.clone());
        s.prefetcher.request(LoadRequest {
            generation: 0,
            path,
            ops: Vec::new(),
            max_pixels: Some(PREFETCH_MAX_PIXELS),
            clean: None,
        });
    }
}

fn apply_prefetched_frame(state: &Rc<RefCell<ViewerState>>, frame: DecodedFrame) {
    let mut shown = false;
    let fallback = {
        let mut s = state.borrow_mut();
        s.prefetching = None;
        let is_current = s.awaiting_prefetch
            && s.pending_ops.is_empty()
            && s.files.get(s.idx).is_some_and(|path| path == &frame.path);
        match frame.pixels {
            Ok((raw, w, h, histogram)) => {
                let too_large = u64::from(w) * u64::from(h) > PREFETCH_MAX_PIXELS;
                if too_large {
                    s.prefetch_skip.push(frame.path.clone());
                }
                if is_current || (!too_large && neighbor_paths(&s).contains(&frame.path)) {
                    let texture = texture_from_rgba(raw, w, h);
                    let cached = CachedFrame {
                        path: frame.path.clone(),
                        modified: frame.modified,
                        texture: texture.clone(),
                        natural: (w, h),
                        histogram,
                        icc_ignored: frame.icc_ignored,
                    };
                    if is_current {
                        s.clean_frame = Some(cached.clone());
                    }
                    remember_frame(&mut s, cached);
                    if is_current {
                        zoom::cancel_pending(&mut s);
                        s.awaiting_prefetch = false;
                        s.current_ready = true;
                        show_frame(&mut s, texture, (w, h), histogram, Some(&frame.path));
                        shown = true;
                    }
                }
                None
            }
            // Let the regular loader report the error for the current file.
            Err(_) if is_current => {
                s.awaiting_prefetch = false;
                Some(frame.path)
            }
            Err(_) => {
                s.prefetch_skip.push(frame.path);
                None
            }
        }
    };
    match fallback {
        Some(path) => request_frame(state, path, Vec::new()),
        None => {
            if shown {
                show_page(state, "picture");
                if frame.icc_ignored {
                    notice_ignored_profile(state);
                }
            }
            schedule_prefetch(state);
        }
    }
    viewer::edit_panel::refresh(state);
}

/// Splice the sibling list found in the background into a viewer that was
/// opened with only the requested file. The visible image stays as it is.
fn adopt_folder(state: &Rc<RefCell<ViewerState>>, mut files: Vec<PathBuf>, index: usize) {
    let strip = {
        let mut s = state.borrow_mut();
        if files.len() < 2 || s.files.len() != 1 || index >= files.len() {
            return;
        }
        // Keep the exact path of the frame already requested, so a decode
        // still in flight is not discarded as stale.
        files[index] = s.files[0].clone();
        s.files = Rc::new(files);
        s.idx = index;
        s.strip_revealer.clone()
    };
    if app_settings().is_none_or(|settings| settings.boolean("filmstrip-visible")) {
        strip.set_visible(true);
        strip.set_can_target(true);
    }
    let window = state.borrow().window();
    for name in ["previous", "next"] {
        if let Some(action) = window.lookup_action(name).and_downcast::<gio::SimpleAction>() {
            action.set_enabled(true);
        }
    }
    rebuild_film_strip(state);
    refresh_title(state);
    refresh_film_strip_active(state);
    schedule_prefetch(state);
}

/// Never discard edits as a side effect of navigation. The user can save or
/// undo them first; slideshow also stops so it cannot repeatedly nag or skip.
fn can_leave_current(state: &Rc<RefCell<ViewerState>>) -> bool {
    viewer::edit_panel::flush_commit(state);
    if state.borrow().pending_ops.is_empty() {
        return true;
    }
    state.borrow().osd_label.set_text(&gettext("Save or undo changes before navigating"));
    pulse_osd(state);
    false
}

fn request_frame(state: &Rc<RefCell<ViewerState>>, path: PathBuf, ops: Vec<EditOp>) {
    let mut s = state.borrow_mut();
    zoom::cancel_pending(&mut s);
    s.load_generation = s.load_generation.wrapping_add(1);
    s.current_ready = false;
    s.awaiting_prefetch = false;
    let clean = s.clean_frame.clone().filter(|frame| frame.path == path);
    let generation = s.load_generation;
    s.loader.request(LoadRequest { generation, path, ops, max_pixels: None, clean });
}

fn apply_decoded_frame(state: &Rc<RefCell<ViewerState>>, frame: DecodedFrame) {
    let is_current = {
        let s = state.borrow();
        frame.generation == s.load_generation
            && s.files.get(s.idx).is_some_and(|path| path == &frame.path)
    };
    if !is_current {
        return;
    }

    end_heavy_render(state);
    let spinner = {
        let s = state.borrow();
        (!s.saving).then(|| s.loading_spinner.clone())
    };
    if let Some(spinner) = spinner {
        spinner.set_visible(false);
    }
    let mut s = state.borrow_mut();
    if !s.first_frame_shown {
        s.first_frame_shown = true;
        if let Some(begin) = s.deferred_thumbnails.take() {
            glib::idle_add_local_once(begin);
        }
    }
    zoom::cancel_pending(&mut s);
    s.current_ready = true;
    match frame.pixels {
        Ok((raw, w, h, histogram)) => {
            let texture = texture_from_rgba(raw, w, h);
            if !frame.edited {
                let cached = CachedFrame {
                    path: frame.path.clone(),
                    modified: frame.modified,
                    texture: texture.clone(),
                    natural: (w, h),
                    histogram,
                    icc_ignored: frame.icc_ignored,
                };
                s.clean_frame = Some(cached.clone());
                remember_frame(&mut s, cached);
            }
            let clean = (!frame.edited).then_some(frame.path.as_path());
            show_frame(&mut s, texture, (w, h), histogram, clean);
            drop(s);
            show_page(state, "picture");
            if frame.icc_ignored {
                notice_ignored_profile(state);
            }
        }
        Err(error) => {
            tracing::error!(path = ?frame.path, %error, "loading the image failed");
            s.texture = None;
            s.shown_path = None;
            s.picture.set_paintable(gdk::Paintable::NONE);
            // The reason tells a damaged file from an update that needs a
            // restart or a missing sandbox.
            let name = crate::codec::printable_name(&frame.path);
            let description = format!("{name}\n{error}");
            s.error_page.set_description(Some(&glib::markup_escape_text(&description)));
            show_zoom_level(&s);
            drop(s);
            show_page(state, "error");
        }
    }
    schedule_prefetch(state);
    viewer::edit_panel::refresh(state);
    viewer::edit_panel::sync_sensitivity(state);
}

/// The main menu, for the less frequent functions; navigation stays in the
/// header bar. Items name `win.<name>` actions from [`install_viewer_actions`].
fn build_header_menu_button(state: &Rc<RefCell<ViewerState>>) -> gtk::MenuButton {
    let menu = gio::Menu::new();
    let has_images = !state.borrow().files.is_empty();
    let files = gio::Menu::new();
    files.append(Some(&gettext("Open images…")), Some("win.open"));
    files.append(Some(&gettext("Paste image files")), Some("win.paste"));
    if has_images {
        files.append(Some(&gettext("Copy image")), Some("win.copy"));
        files.append(Some(&gettext("Set as wallpaper")), Some("win.set-wallpaper"));
        files.append(Some(&gettext("Print…")), Some("win.print"));
    } else {
        files.append(Some(&gettext("Process a folder…")), Some("win.batch-folder"));
    }
    menu.append_section(None, &files);
    if has_images {
        // Every edit lives in the side panel; the menu only opens it.
        let edit = gio::Menu::new();
        edit.append(Some(&gettext("Edit image")), Some("win.edit-panel"));
        edit.append(Some(&gettext("Undo")), Some("win.undo"));
        edit.append(Some(&gettext("Redo")), Some("win.redo"));
        menu.append_section(None, &edit);
        let changes = gio::Menu::new();
        changes.append(Some(&gettext("Save changes")), Some("win.save-edits"));
        changes.append(Some(&gettext("Move to trash")), Some("win.trash"));
        menu.append_section(None, &changes);
    }
    let help = gio::Menu::new();
    help.append(Some(&gettext("Keyboard shortcuts")), Some("win.shortcuts"));
    help.append(Some(&gettext("About BigIris")), Some("app.about"));
    menu.append_section(None, &help);

    let btn = gtk::MenuButton::new();
    btn.set_icon_name("open-menu-symbolic");
    btn.set_tooltip_text(Some(&gettext("Main menu")));
    btn.set_menu_model(Some(&menu));
    keep_header_while_open(state, &btn);
    btn
}

/// What a right click, a two-finger tap or a long press on the picture
/// offers: the main menu's items about the picture itself.
fn build_context_menu(parent: &gtk::ScrolledWindow) -> gtk::PopoverMenu {
    let menu = gio::Menu::new();
    for section in [
        [(gettext("Set as wallpaper"), "win.set-wallpaper"), (gettext("Copy image"), "win.copy")],
        [(gettext("Edit image"), "win.edit-panel"), (gettext("Properties"), "win.info")],
    ] {
        let items = gio::Menu::new();
        for (label, action) in section {
            items.append(Some(&label), Some(action));
        }
        menu.append_section(None, &items);
    }
    let trash = gio::Menu::new();
    trash.append(Some(&gettext("Move to trash")), Some("win.trash"));
    menu.append_section(None, &trash);
    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    popover.set_has_arrow(false);
    popover.set_halign(gtk::Align::Start);
    popover.set_parent(parent);
    popover
}

/// Open the context menu at `(x, y)` of the canvas, or at its center.
fn show_context_menu(state: &Rc<RefCell<ViewerState>>, at: Option<(f64, f64)>) {
    let (popover, scroller, window) = {
        let s = state.borrow();
        if s.files.is_empty() || s.crop.is_some() || s.window().visible_dialog().is_some() {
            return;
        }
        (s.context_menu.clone(), s.scroller.clone(), s.window())
    };
    let (x, y) =
        at.unwrap_or((f64::from(scroller.width()) / 2.0, f64::from(scroller.height()) / 2.0));
    popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    // The menu inherits the canvas cursor, which hides while idle.
    window.set_cursor(None);
    state.borrow_mut().cursor_hidden = false;
    popover.popup();
}

fn connect_context_menu(state: &Rc<RefCell<ViewerState>>) {
    let scroller = state.borrow().scroller.clone();
    // On release, because dragging with this button pans the picture. A
    // touchpad's two-finger tap arrives as the same button.
    let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
    let pressed = Rc::new(Cell::new((0.0, 0.0)));
    {
        let pressed = pressed.clone();
        click.connect_pressed(move |_, _, x, y| pressed.set((x, y)));
    }
    {
        let weak = Rc::downgrade(state);
        click.connect_released(move |_, _, x, y| {
            let (from_x, from_y) = pressed.get();
            let dragged = (x - from_x).hypot(y - from_y) > CONTEXT_CLICK_SLOP;
            if let (false, Some(state)) = (dragged, weak.upgrade()) {
                show_context_menu(&state, Some((x, y)));
            }
        });
    }
    scroller.add_controller(click);
    let press = gtk::GestureLongPress::builder().touch_only(true).build();
    {
        let weak = Rc::downgrade(state);
        press.connect_pressed(move |_, x, y| {
            if let Some(state) = weak.upgrade() {
                show_context_menu(&state, Some((x, y)));
            }
        });
    }
    scroller.add_controller(press);
}

/// Pin the header bar while the menu of `button` is open: the auto-hide
/// timer would otherwise fire with the pointer inside it and close the menu.
fn keep_header_while_open(state: &Rc<RefCell<ViewerState>>, button: &gtk::MenuButton) {
    let state = Rc::downgrade(state);
    button.connect_active_notify(move |button| {
        if let Some(state) = state.upgrade() {
            state.borrow_mut().header_menu_open = button.is_active();
            reveal_top(&state);
        }
    });
}

/// Register the actions behind the main menu and the header buttons, with
/// their keyboard accelerators.
fn install_viewer_actions(
    app: &adw::Application,
    window: &adw::ApplicationWindow,
    state: &Rc<RefCell<ViewerState>>,
) {
    let picture = state.borrow().picture.clone();
    let about = gio::SimpleAction::new("about", None);
    {
        let window = window.downgrade();
        let picture = picture.clone();
        about.connect_activate(move |_, _| {
            if let Some(window) = window.upgrade() {
                focus_picture_after(&present_about_dialog(&window), &picture);
            }
        });
    }
    app.add_action(&about);

    let fullscreen = gio::SimpleAction::new("fullscreen", None);
    {
        let window = window.downgrade();
        fullscreen.connect_activate(move |_, _| {
            let Some(window) = window.upgrade() else {
                return;
            };
            window.set_fullscreened(!window.is_fullscreen());
        });
    }
    window.add_action(&fullscreen);

    let open = gio::SimpleAction::new("open", None);
    {
        let window = window.downgrade();
        open.connect_activate(move |_, _| {
            if let Some(window) = window.upgrade() {
                open_file_chooser(&window);
            }
        });
    }
    window.add_action(&open);

    let batch_folder = gio::SimpleAction::new("batch-folder", None);
    {
        let window = window.downgrade();
        batch_folder.connect_activate(move |_, _| {
            if let Some(window) = window.upgrade() {
                open_batch_folder_dialog(&window);
            }
        });
    }
    window.add_action(&batch_folder);

    // Image actions are disabled on the start page: an enabled item that
    // does nothing misleads, and GTK closes the popover when one is hovered.
    let has_files = !state.borrow().files.is_empty();
    let has_multiple = state.borrow().files.len() > 1;

    for (name, delta) in [("previous", -1isize), ("next", 1isize)] {
        let action = gio::SimpleAction::new(name, None);
        action.set_enabled(has_multiple);
        let state = Rc::downgrade(state);
        action.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            navigate_relative(&state, delta);
        });
        window.add_action(&action);
    }

    for (name, operation) in [
        ("zoom-in", zoom_in as fn(&Rc<RefCell<ViewerState>>)),
        ("zoom-out", zoom_out as fn(&Rc<RefCell<ViewerState>>)),
    ] {
        let action = gio::SimpleAction::new(name, None);
        action.set_enabled(has_files);
        let state = Rc::downgrade(state);
        action.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            operation(&state);
            pulse_osd(&state);
        });
        window.add_action(&action);
    }
    let zoom_fit = gio::SimpleAction::new("zoom-fit", None);
    zoom_fit.set_enabled(has_files);
    {
        let state = Rc::downgrade(state);
        zoom_fit.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            set_zoom(&state, ZoomState::Fit);
            pulse_osd(&state);
        });
    }
    window.add_action(&zoom_fit);
    let zoom_to = gio::SimpleAction::new("zoom-to", Some(glib::VariantTy::DOUBLE));
    zoom_to.set_enabled(has_files);
    {
        let state = Rc::downgrade(state);
        zoom_to.connect_activate(move |_, scale| {
            let (Some(state), Some(scale)) = (state.upgrade(), scale.and_then(|v| v.get::<f64>()))
            else {
                return;
            };
            set_zoom(&state, ZoomState::Scale(scale));
            pulse_osd(&state);
        });
    }
    window.add_action(&zoom_to);

    let copy = gio::SimpleAction::new("copy", None);
    copy.set_enabled(has_files);
    {
        let state = Rc::downgrade(state);
        copy.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            copy_current_to_clipboard(&state);
        });
    }
    window.add_action(&copy);

    let wallpaper = gio::SimpleAction::new("set-wallpaper", None);
    wallpaper.set_enabled(has_files);
    {
        let state = Rc::downgrade(state);
        wallpaper.connect_activate(move |_, _| {
            if let Some(state) = state.upgrade() {
                wallpaper::set_current(&state);
            }
        });
    }
    window.add_action(&wallpaper);

    let undo = gio::SimpleAction::new("undo", None);
    undo.set_enabled(false);
    {
        let state = Rc::downgrade(state);
        undo.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            undo_edit(&state);
        });
    }
    window.add_action(&undo);

    let redo = gio::SimpleAction::new("redo", None);
    redo.set_enabled(false);
    {
        let state = Rc::downgrade(state);
        redo.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            redo_edit(&state);
        });
    }
    window.add_action(&redo);

    let edits = [
        ("rotate-cw", EditOp::RotateCw),
        ("rotate-ccw", EditOp::RotateCcw),
        ("rotate-180", EditOp::Rotate180),
        ("flip-h", EditOp::FlipH),
        ("flip-v", EditOp::FlipV),
    ];
    for (name, op) in edits {
        let action = gio::SimpleAction::new(name, None);
        action.set_enabled(has_files);
        {
            let state = Rc::downgrade(state);
            action.connect_activate(move |_, _| {
                let Some(state) = state.upgrade() else {
                    return;
                };
                apply_edit(&state, op);
            });
        }
        window.add_action(&action);
    }

    // Enabled by `sync_edit_actions` once there is something to save.
    let save_edits_action = gio::SimpleAction::new("save-edits", None);
    save_edits_action.set_enabled(false);
    {
        let state = Rc::downgrade(state);
        save_edits_action.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            save_edits(&state);
        });
    }
    window.add_action(&save_edits_action);
    app.set_accels_for_action("win.save-edits", &["<Ctrl>S"]);

    let print = gio::SimpleAction::new("print", None);
    print.set_enabled(has_files);
    {
        let state = Rc::downgrade(state);
        print.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            print_current(&state);
        });
    }
    window.add_action(&print);

    let info = gio::SimpleAction::new("info", None);
    info.set_enabled(has_files);
    {
        let state = Rc::downgrade(state);
        info.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            show_metadata_for_current(&state);
        });
    }
    window.add_action(&info);

    // Crops in place on the main picture; the crop becomes an edit like a
    // rotation (Ctrl+Z, Ctrl+S).
    let crop = gio::SimpleAction::new("crop", None);
    crop.set_enabled(has_files);
    {
        let state = Rc::downgrade(state);
        crop.connect_activate(move |_, _| {
            if let Some(state) = state.upgrade() {
                viewer::crop::enter(&state);
            }
        });
    }
    window.add_action(&crop);

    // win.remove-bg / win.upscale open the Prisma dialog for the current
    // image in a process of its own.
    for (name, dialog) in [("remove-bg", "remove-bg"), ("upscale", "upscale")] {
        let action = gio::SimpleAction::new(name, None);
        action.set_enabled(has_files);
        let state = Rc::downgrade(state);
        let dialog = dialog.to_string();
        action.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            let Some(path) = path_for_external_tool(&state) else { return };
            let flag = std::ffi::OsString::from(format!("--dialog={dialog}"));
            let window = state.borrow().window();
            transfers::launch(&window, vec![flag, "--".into(), path.into_os_string()]);
        });
        window.add_action(&action);
    }

    let trash = gio::SimpleAction::new("trash", None);
    trash.set_enabled(has_files);
    {
        let state = Rc::downgrade(state);
        trash.connect_activate(move |_, _| {
            let Some(state) = state.upgrade() else {
                return;
            };
            trash_current(&state);
        });
    }
    window.add_action(&trash);

    // The start page has nothing to show fullscreen.
    let fullscreen_action = window.lookup_action("fullscreen").and_downcast::<gio::SimpleAction>();
    if let Some(action) = fullscreen_action {
        action.set_enabled(has_files);
    }

    // Keyboard help uses a bounded, scrollable in-window dialog.
    let shortcuts = gio::SimpleAction::new("shortcuts", None);
    {
        let window = window.downgrade();
        shortcuts.connect_activate(move |_, _| {
            if let Some(window) = window.upgrade() {
                focus_picture_after(&present_shortcuts_dialog(&window), &picture);
            }
        });
    }
    window.add_action(&shortcuts);

    app.set_accels_for_action("win.open", &["<Ctrl>o"]);
    app.set_accels_for_action("win.print", &["<Ctrl>p"]);
    app.set_accels_for_action("win.info", &["<Ctrl>i"]);
    app.set_accels_for_action("win.crop", &["<Ctrl>r"]);
    app.set_accels_for_action("win.remove-bg", &["<Ctrl>b"]);
    app.set_accels_for_action("win.upscale", &["<Ctrl>u"]);
    app.set_accels_for_action("win.shortcuts", &["<Ctrl>question"]);
    app.set_accels_for_action("win.fullscreen", &["F11"]);
    app.set_accels_for_action("app.about", &["F1"]);
    install_field_key_shortcuts(window);
}

/// Shortcuts whose keys a focused text field also uses. Application
/// accelerators run before the focused widget, so these sit on the window
/// in the bubble phase: a size field gets Delete, R, Ctrl+C, Ctrl+V and
/// Ctrl+Z first, and the viewer only what the field leaves.
const FIELD_KEY_SHORTCUTS: [(&str, &str); 8] = [
    ("win.trash", "Delete"),
    ("win.rotate-cw", "R"),
    ("win.rotate-ccw", "<Shift>R"),
    ("win.copy", "<Ctrl>c"),
    ("win.paste", "<Ctrl>v"),
    ("win.undo", "<Ctrl>z"),
    // The menu shows the last shortcut added for an action.
    ("win.redo", "<Ctrl>y"),
    ("win.redo", "<Ctrl><Shift>z"),
];

fn install_field_key_shortcuts(window: &adw::ApplicationWindow) {
    let controller = gtk::ShortcutController::new();
    for (action, trigger) in FIELD_KEY_SHORTCUTS {
        let trigger = gtk::ShortcutTrigger::parse_string(trigger).expect("valid shortcut literal");
        controller
            .add_shortcut(gtk::Shortcut::new(Some(trigger), Some(gtk::NamedAction::new(action))));
    }
    window.add_controller(controller);
}

/// File for the crop / remove-background / upscale dialogs. They run in
/// another process and read the file from disk, so unsaved in-memory edits
/// would silently be ignored, and a save in progress may replace the file
/// under them: ask the user to save or undo first, like navigation does.
fn path_for_external_tool(state: &Rc<RefCell<ViewerState>>) -> Option<PathBuf> {
    let message = {
        let s = state.borrow();
        if s.files.is_empty() {
            return None;
        }
        if s.saving {
            gettext("Wait for saving to finish")
        } else if !s.pending_ops.is_empty() {
            gettext("Save or undo your changes before using this tool")
        } else {
            return Some(s.files[s.idx].clone());
        }
    };
    state.borrow().osd_label.set_text(&message);
    pulse_osd(state);
    None
}

/// The chosen images open in a new viewer process, which leaves this
/// window's list and edit history alone.
fn open_file_chooser(window: &adw::ApplicationWindow) {
    let dialog = image_file_dialog(&gettext("Open images"));
    let parent = window.clone();
    dialog.open_multiple(Some(window), gio::Cancellable::NONE, move |result| {
        let Ok(list) = result else { return };
        let paths = local_paths(&list);
        // open_files puts "--" first, so a file named like an option is not
        // parsed as one.
        transfers::open_files(&parent, paths, false);
    });
}

/// Copy the shown pixels, edits included, not the file path.
fn copy_current_to_clipboard(state: &Rc<RefCell<ViewerState>>) {
    let (window, texture) = {
        let s = state.borrow();
        if s.files.is_empty() {
            return;
        }
        (s.window(), s.texture.clone())
    };
    if refuse_while_loading(state) {
        return;
    }
    if let Some(texture) = texture {
        window.clipboard().set_texture(&texture);
    }
}

/// While the current frame is still decoding, `texture` holds the previous
/// file or edit: say so instead of copying or printing it.
fn refuse_while_loading(state: &Rc<RefCell<ViewerState>>) -> bool {
    if state.borrow().current_ready {
        return false;
    }
    state.borrow().osd_label.set_text(&gettext("Wait for the image to finish loading"));
    pulse_osd(state);
    true
}

/// Print the image on one page, scaled to fit with its aspect ratio kept.
fn print_current(state: &Rc<RefCell<ViewerState>>) {
    let (window, path, edited) = {
        let s = state.borrow();
        if s.files.is_empty() {
            return;
        }
        // With unsaved rotate/flip the page must match the screen, not the
        // file on disk: print the edited texture already in memory.
        let edited = s.texture.clone().filter(|_| !s.pending_ops.is_empty());
        (s.window(), s.files[s.idx].clone(), edited)
    };
    if edited.is_some() && refuse_while_loading(state) {
        return;
    }
    if let Some(texture) = edited {
        match cairo_surface_from_texture(&texture) {
            Some(surface) => present_print_dialog(&window, &path, surface),
            None => show_print_error(&window, &gettext("Could not prepare the page")),
        }
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let closing = cancel.clone();
    let closing_handler = window.connect_unrealize(move |_| closing.store(true, Ordering::Release));
    let input = path.clone();
    window.set_cursor_from_name(Some("wait"));
    let job = gio::spawn_blocking(move || {
        crate::codec::with_cancel(cancel, || {
            bigimage_core::open_image(input)
                .map(|image| {
                    let rgba = bigimage_core::into_srgb_rgba8(image);
                    let size = rgba.dimensions();
                    (premultiply_for_cairo(rgba.into_raw()), size)
                })
                .map_err(|error| image_error_text(&error))
        })
    });
    let weak = window.downgrade();
    glib::MainContext::default().spawn_local(async move {
        let result = job.await.unwrap_or_else(|_| Err(gettext("Print preparation failed")));
        let Some(window) = weak.upgrade() else { return };
        if !window.is_visible() {
            return;
        }
        window.disconnect(closing_handler);
        window.set_cursor(None);
        match result {
            Ok((pixels, (width, height))) => {
                match gtk::cairo::ImageSurface::create_for_data(
                    pixels,
                    gtk::cairo::Format::ARgb32,
                    width as i32,
                    height as i32,
                    width as i32 * 4,
                ) {
                    Ok(surface) => {
                        present_print_dialog(&window, &path, surface);
                    }
                    _ => {
                        show_print_error(&window, &gettext("Could not prepare the page"));
                    }
                }
            }
            Err(error) => show_print_error(&window, &error),
        }
    });
}

/// GDK's default download format is premultiplied BGRA/ARGB in native
/// order, i.e. exactly cairo's ARGB32.
fn cairo_surface_from_texture(texture: &gdk::Texture) -> Option<gtk::cairo::ImageSurface> {
    let (width, height) = (texture.width(), texture.height());
    let stride = gtk::cairo::Format::ARgb32.stride_for_width(u32::try_from(width).ok()?).ok()?;
    let mut pixels = vec![0u8; usize::try_from(stride).ok()? * usize::try_from(height).ok()?];
    texture.download(&mut pixels, usize::try_from(stride).ok()?);
    gtk::cairo::ImageSurface::create_for_data(
        pixels,
        gtk::cairo::Format::ARgb32,
        width,
        height,
        stride,
    )
    .ok()
}

/// Cairo ARGB32 stores premultiplied components in native byte order.
fn premultiply_for_cairo(mut rgba: Vec<u8>) -> Vec<u8> {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        let r = (u32::from(pixel[0]) * alpha + 127) / 255;
        let g = (u32::from(pixel[1]) * alpha + 127) / 255;
        let b = (u32::from(pixel[2]) * alpha + 127) / 255;
        *pixel = ((alpha << 24) | (r << 16) | (g << 8) | b).to_ne_bytes();
    }
    rgba
}

fn show_print_error(window: &adw::ApplicationWindow, error: &str) {
    let dialog =
        adw::AlertDialog::builder().heading(gettext("Could not print")).body(error).build();
    dialog.add_response("close", &gettext("Close"));
    dialog.present(Some(window));
}

fn present_print_dialog(
    window: &adw::ApplicationWindow,
    path: &Path,
    surface: gtk::cairo::ImageSurface,
) {
    let op = gtk::PrintOperation::new();
    op.set_n_pages(1);
    op.set_job_name(
        &path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "BigIris".into()),
    );
    op.connect_draw_page(move |_, ctx, _| {
        let iw = f64::from(surface.width());
        let ih = f64::from(surface.height());
        let cr = ctx.cairo_context();
        let scale = (ctx.width() / iw).min(ctx.height() / ih);
        cr.translate((ctx.width() - iw * scale) / 2.0, (ctx.height() - ih * scale) / 2.0);
        cr.scale(scale, scale);
        if let Err(error) = cr.set_source_surface(&surface, 0.0, 0.0).and_then(|_| cr.paint()) {
            tracing::warn!(%error, "rendering the page failed");
        }
    });
    if let Err(error) = op.run(gtk::PrintOperationAction::PrintDialog, Some(window)) {
        tracing::warn!(%error, "print dialog failed");
        show_print_error(window, &error.to_string());
    }
}

fn show_metadata_for_current(state: &Rc<RefCell<ViewerState>>) {
    let (window, path) = {
        let s = state.borrow();
        if s.files.is_empty() {
            return;
        }
        (s.window(), s.files[s.idx].clone())
    };
    // A window already open for this image is raised; one for another
    // image is replaced. An in-place save keeps the path but changes the file, so the
    // modification time is compared too.
    let modified = file_modified(&path);
    let existing = state.borrow_mut().props_dialog.take();
    if let Some((dialog, shown, shown_modified)) = existing {
        if shown == path && shown_modified == modified {
            dialog.present();
            state.borrow_mut().props_dialog = Some((dialog, shown, shown_modified));
            return;
        }
        dialog.destroy();
    }
    let Some(app) = window.application().and_downcast::<adw::Application>() else { return };
    let dialog = build_properties_window(&app, &path);
    close_on_escape(dialog.upcast_ref());
    // Attached to the viewer: GTK then drops minimize/maximize, as for any
    // dialog, and the window closes with its parent.
    dialog.set_transient_for(Some(&window));
    dialog.set_destroy_with_parent(true);
    {
        let state = Rc::downgrade(state);
        dialog.connect_close_request(move |closing| {
            if let Some(state) = state.upgrade() {
                let mut s = state.borrow_mut();
                if s.props_dialog.as_ref().is_some_and(|(open, ..)| open == closing) {
                    s.props_dialog = None;
                }
            }
            glib::Propagation::Proceed
        });
    }
    state.borrow_mut().props_dialog = Some((dialog.clone(), path, modified));
    dialog.present();
}

/// After a confirmation, move the shown file to the trash and show its
/// neighbor (see [`remove_current_file`]).
fn trash_current(state: &Rc<RefCell<ViewerState>>) {
    let (window, path) = {
        let s = state.borrow();
        if s.files.is_empty() || s.saving {
            return;
        }
        (s.window(), s.files[s.idx].clone())
    };
    let name = crate::codec::printable_name(&path);
    let alert = adw::AlertDialog::builder()
        .heading(gettext("Move to trash?"))
        .body(format!(
            "\"{name}\"\n\n{}",
            gettext("The file will be moved to the trash. You can restore it later.")
        ))
        .build();
    alert.add_response("cancel", &gettext("Cancel"));
    alert.add_response("trash", &gettext("Move"));
    alert.set_response_appearance("trash", adw::ResponseAppearance::Destructive);
    alert.set_default_response(Some("cancel"));
    alert.set_close_response("cancel");

    let weak = Rc::downgrade(state);
    alert.connect_response(Some("trash"), move |_, _| {
        let Some(state) = weak.upgrade() else { return };
        // A save may have started while the dialog was open.
        if state.borrow().saving {
            return;
        }
        let file = gio::File::for_path(&path);
        match file.trash(gio::Cancellable::NONE) {
            Ok(()) => {
                tracing::info!(?path, "trash ok");
                remove_current_file(&state, &path);
            }
            Err(error) => {
                tracing::warn!(?path, %error, "trash failed");
                let window = state.borrow().window();
                let alert = adw::AlertDialog::builder()
                    .heading(gettext("Could not move to trash"))
                    .body(format!("\"{name}\"\n\n{}", error.message()))
                    .build();
                alert.add_response("close", &gettext("Close"));
                alert.present(Some(&window));
            }
        }
    });
    alert.present(Some(&window));
}

/// Drop `path` (the file on screen) from the list after it went to the
/// trash and show its neighbor: the next one, or the previous when it was
/// the last. The window closes only when the list becomes empty.
fn remove_current_file(state: &Rc<RefCell<ViewerState>>, path: &Path) {
    let remaining = {
        let mut s = state.borrow_mut();
        let Some(position) = s.files.iter().position(|p| p == path) else { return };
        let mut files = s.files.as_ref().clone();
        files.remove(position);
        // The edits belonged to the file that is gone.
        s.pending_ops.clear();
        s.redo_ops.clear();
        s.frame_cache.retain(|frame| frame.path != path);
        s.prefetch_skip.retain(|p| p != path);
        s.idx = position.min(files.len().saturating_sub(1));
        s.zoom = ZoomState::Fit;
        s.files = Rc::new(files);
        s.files.len()
    };
    if remaining == 0 {
        let window = state.borrow().window();
        window.close();
        return;
    }
    if remaining < 2 {
        let (strip, window) = {
            let s = state.borrow();
            (s.strip_revealer.clone(), s.window())
        };
        strip.set_reveal_child(false);
        strip.set_visible(false);
        strip.set_can_target(false);
        for name in ["previous", "next"] {
            if let Some(action) = window.lookup_action(name).and_downcast::<gio::SimpleAction>() {
                action.set_enabled(false);
            }
        }
        if let Some(id) = state.borrow_mut().slideshow_source.take() {
            id.remove();
        }
    }
    rebuild_film_strip(state);
    update_display(state);
    pulse_osd(state);
}

/// Compact keyboard reference using widgets supported by GTK 4.12 / Adwaita 1.5.
fn present_shortcuts_dialog(parent: &adw::ApplicationWindow) -> adw::Dialog {
    parent.set_cursor(None);
    let shortcuts: [(String, Vec<(&str, String)>); 6] = [
        (
            gettext("Navigation"),
            vec![
                ("Left Right", gettext("Previous / next")),
                ("Home End", gettext("First / last")),
                ("space", gettext("Slideshow (auto-advance)")),
            ],
        ),
        (
            gettext("Zoom"),
            vec![
                ("plus minus", gettext("Zoom in / out")),
                ("0", gettext("Fit to window")),
                ("1", gettext("Actual size (100%)")),
                ("scroll_wheel", gettext("Continuous zoom")),
            ],
        ),
        (
            gettext("Window"),
            vec![
                ("F11", gettext("Fullscreen")),
                ("T", gettext("Theater mode")),
                ("F", gettext("Thumbnail strip")),
                ("G", gettext("RGB histogram")),
                ("H", gettext("Keep controls visible")),
                ("Escape", gettext("Leave fullscreen or close")),
            ],
        ),
        (
            gettext("Editing"),
            vec![
                ("<ctrl>Z", gettext("Undo")),
                ("<ctrl><shift>Z", gettext("Redo")),
                ("R", gettext("Rotate right")),
                ("<Shift>R", gettext("Rotate left")),
                ("<ctrl>R", gettext("Crop…")),
                ("Left Right Up Down", gettext("Crop: move the selection")),
                (
                    "<shift>Left <shift>Right <shift>Up <shift>Down",
                    gettext("Crop: resize the selection"),
                ),
                ("<ctrl>B", gettext("Remove background (AI)…")),
                ("<ctrl>U", gettext("Upscale…")),
                ("<ctrl>S", gettext("Save changes")),
                ("E", gettext("Editing panel")),
                ("backslash", gettext("View original (hold)")),
            ],
        ),
        (
            gettext("File"),
            vec![
                ("<ctrl>O", gettext("Open images")),
                ("<ctrl>C", gettext("Copy image")),
                ("<ctrl>V", gettext("Paste image files")),
                ("<ctrl>P", gettext("Print")),
                ("<ctrl>I", gettext("Properties")),
                ("Delete", gettext("Move to trash")),
            ],
        ),
        (
            gettext("Help"),
            vec![("<ctrl>question", gettext("This dialog")), ("F1", gettext("About"))],
        ),
    ];
    // One scrolling page with a group per category, like GNOME's own
    // shortcut windows: everything is visible without picking a category.
    let page = adw::PreferencesPage::new();
    for (name, entries) in shortcuts {
        let group = adw::PreferencesGroup::builder().title(name).build();
        for (accel, desc) in entries {
            let key_text = if accel == "scroll_wheel" {
                gettext("Mouse wheel")
            } else {
                accel
                    .split_whitespace()
                    .map(|key| {
                        gtk::accelerator_parse(key).map_or_else(
                            || key.to_owned(),
                            |(key, modifiers)| {
                                gtk::accelerator_get_label(key, modifiers).to_string()
                            },
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            let keys = gtk::Label::builder().label(key_text).valign(gtk::Align::Center).build();
            keys.add_css_class("dim-label");
            keys.add_css_class("numeric");
            let row = adw::ActionRow::builder().title(desc).use_markup(false).build();
            row.add_suffix(&keys);
            group.add(&row);
        }
        page.add(&group);
    }
    let layout = adw::ToolbarView::new();
    layout.add_top_bar(&adw::HeaderBar::new());
    layout.set_content(Some(&page));
    let dialog = adw::Dialog::builder()
        .title(gettext("Keyboard shortcuts"))
        .content_width(440)
        .content_height(520)
        .child(&layout)
        .build();
    dialog.present(Some(parent));
    dialog
}

/// Give the picture the keyboard focus once `dialog` closes, so Space and
/// the arrows reach the viewer instead of the menu button that opened it.
fn focus_picture_after(dialog: &impl IsA<adw::Dialog>, picture: &gtk::Picture) {
    let picture = picture.downgrade();
    dialog.connect_closed(move |_| {
        if let Some(picture) = picture.upgrade() {
            picture.grab_focus();
        }
    });
}

/// About dialog with project, license and support links.
fn present_about_dialog(parent: &adw::ApplicationWindow) -> adw::AboutDialog {
    // The idle timer may have hidden the cursor, and the dialog's pages
    // need it.
    parent.set_cursor(None);

    let about = adw::AboutDialog::builder()
        .application_name("BigIris")
        .application_icon(APP_ID)
        .version(env!("CARGO_PKG_VERSION"))
        .developer_name("BigCommunity Team")
        .copyright("© 2026 BigCommunity Team")
        .license_type(gtk::License::Gpl30)
        .website("https://github.com/big-comm/bigiris")
        .issue_url("https://github.com/big-comm/bigiris/issues")
        .developers(vec!["BigCommunity Team".to_string()])
        .designers(vec!["BigCommunity Team".to_string()])
        .translator_credits("BigCommunity Team")
        .comments(gettext(
            "Image viewer and converter for Linux. Fast, keyboard accessible and integrated with your file manager.",
        ))
        .build();
    // About has navigable pages; its own native window keeps credits usable
    // even when the compact start page is shorter than those pages.
    about.set_content_width(360);
    about.set_content_height(540);
    about.present(None::<&gtk::Widget>);
    if let Some(window) = about.root().and_downcast::<gtk::Window>() {
        window.set_transient_for(Some(parent));
        window.set_modal(true);
        window.set_destroy_with_parent(true);
    }
    about
}

/// Compact start page with two actions and file-manager drop/paste support.
fn build_dashboard(window: &adw::ApplicationWindow) -> gtk::Widget {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
    content.set_valign(gtk::Align::Center);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(20);
    content.set_margin_end(20);
    let icon = gtk::Image::from_icon_name(APP_ID);
    icon.set_pixel_size(128);
    content.append(&icon);
    // Short windows get a smaller icon so the actions stay in view.
    if let Ok(condition) = adw::BreakpointCondition::parse("max-height: 440px") {
        let compact = adw::Breakpoint::new(condition);
        compact.add_setter(&icon, "pixel-size", Some(&64.to_value()));
        window.add_breakpoint(compact);
    }
    let title = gtk::Label::new(Some(&gettext("Open your images")));
    title.add_css_class("title-1");
    title.set_wrap(true);
    content.append(&title);
    let hint = gtk::Label::new(Some(&gettext("Drop images here or paste files with Ctrl+V.")));
    hint.add_css_class("dim-label");
    hint.set_wrap(true);
    hint.set_justify(gtk::Justification::Center);
    hint.set_max_width_chars(38);
    content.append(&hint);
    let actions = gtk::Box::new(gtk::Orientation::Vertical, 10);
    actions.set_margin_top(12);
    let open_btn = gtk::Button::builder()
        .label(gettext("Open images…"))
        .css_classes(["pill", "suggested-action"])
        .build();
    {
        let window = window.downgrade();
        open_btn.connect_clicked(move |_| {
            if let Some(window) = window.upgrade() {
                open_files_dialog(&window);
            }
        });
    }
    actions.append(&open_btn);
    let folder_btn = gtk::Button::builder().label(gettext("Process a folder…")).build();
    {
        let window = window.downgrade();
        folder_btn.connect_clicked(move |_| {
            if let Some(window) = window.upgrade() {
                open_batch_folder_dialog(&window);
            }
        });
    }
    actions.append(&folder_btn);
    content.append(&actions);
    let clamp = adw::Clamp::builder().maximum_size(320).child(&content).build();
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .child(&clamp)
        .build()
        .upcast()
}

fn open_batch_folder_dialog(window: &adw::ApplicationWindow) {
    let dialog = gtk::FileDialog::builder()
        .title(gettext("Select a folder with images"))
        .modal(true)
        .build();
    let parent = window.clone();
    let window = window.clone();
    dialog.select_folder(Some(&parent), gio::Cancellable::NONE, move |result| {
        let Ok(folder) = result else { return };
        let Some(path) = folder.path() else { return };
        let args = vec!["--dialog=batch".into(), "--".into(), path.into_os_string()];
        if transfers::launch(&window, args) {
            window.close();
        }
    });
}

/// A modal file chooser that lists the files the viewer shows: those whose
/// extension is one of [`Format::spellings`], as the folder scan takes them.
pub(in crate::gui) fn image_file_dialog(title: &str) -> gtk::FileDialog {
    let dialog = gtk::FileDialog::builder().title(title).modal(true).build();
    let filter = gtk::FileFilter::new();
    filter.set_name(Some(&gettext("Images")));
    for format in Format::readable() {
        for spelling in format.spellings() {
            filter.add_suffix(spelling);
        }
    }
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    dialog.set_filters(Some(&filters));
    dialog
}

/// The local paths of a file chooser's result; remote entries have none.
pub(in crate::gui) fn local_paths(files: &gio::ListModel) -> Vec<PathBuf> {
    (0..files.n_items())
        .filter_map(|i| files.item(i))
        .filter_map(|o| o.downcast::<gio::File>().ok())
        .filter_map(|f| f.path())
        .collect()
}

fn open_files_dialog(window: &adw::ApplicationWindow) {
    let dialog = image_file_dialog(&gettext("Select images"));

    let window = window.clone();
    let parent = window.clone();
    dialog.open_multiple(Some(&parent), None::<&gio::Cancellable>, move |result| {
        let Ok(files) = result else { return };
        let paths = local_paths(&files);
        if paths.is_empty() {
            return;
        }
        transfers::open_files(&window, paths, true);
    });
}

fn refresh_title(state: &Rc<RefCell<ViewerState>>) {
    let s = state.borrow();
    if s.files.is_empty() {
        return;
    }
    let base_name = crate::codec::printable_name(&s.files[s.idx]);
    // A leading `•` marks unsaved edits, as in GNOME's image viewer and editor.
    let name = if s.pending_ops.is_empty() { base_name } else { format!("• {base_name}") };
    let subtitle = gettext("{current} of {total}")
        .replace("{current}", &(s.idx + 1).to_string())
        .replace("{total}", &s.files.len().to_string());
    s.title.set_title(&name);
    s.title.set_subtitle(&subtitle);
    // Screen readers and window switchers read the toplevel's own title.
    s.window().set_title(Some(&name));
    s.picture.update_property(&[gtk::accessible::Property::Label(&name)]);
    s.zoom_level.set_label(&zoom_percent_label(&s));
    drop(s);
    refresh_osd(state);
    refresh_film_strip_active(state);
    viewer::edit_panel::refresh(state);
}

type Histogram = [u32; 768];
type RawFrame = (Vec<u8>, u32, u32, Histogram);

fn decode_frame(path: &Path, ops: &[EditOp]) -> Result<RawFrame, String> {
    decode_frame_cached(path, ops, None)
}

fn decode_frame_cached(
    path: &Path,
    ops: &[EditOp],
    cache: Option<&Mutex<viewer::edits::EditCache>>,
) -> Result<RawFrame, String> {
    let edited = render_cached(path, ops, cache)?;
    // Float (EXR/HDR) pixels are linear: encode them to sRGB for display.
    let rgba = bigimage_core::into_srgb_rgba8(edited);
    let (w, h) = rgba.dimensions();
    let raw = rgba.into_raw();
    let histogram = sampled_histogram(&raw);
    Ok((raw, w, h, histogram))
}

/// `frame` with `ops` applied, when they only turn or mirror it: the result
/// is the one a decode would give, without starting a sandboxed codec.
fn turn_clean_frame(frame: &CachedFrame, ops: &[EditOp]) -> Option<RawFrame> {
    let turn = viewer::edits::turn_of(ops)?;
    let pixels = texture_bytes(&frame.texture)?;
    let (raw, (w, h)) = bigimage_core::turn::turn_rgba8(&pixels, frame.natural, turn)?;
    // The histogram counts colours, which stay the same.
    Some((raw, w, h, frame.histogram))
}

/// Tightly packed RGBA8 pixels of a viewer texture. Without a copy: that is
/// how [`texture_from_rgba`] stores them.
fn texture_bytes(texture: &gdk::Texture) -> Option<glib::Bytes> {
    let mut downloader = gdk::TextureDownloader::new(texture);
    downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (pixels, stride) = downloader.download_bytes();
    (stride == usize::try_from(texture.width()).ok()? * 4).then_some(pixels)
}

/// The pixels of a viewer texture as an image of their own.
fn texture_pixels(texture: &gdk::Texture) -> Option<image::RgbaImage> {
    let (w, h) = (texture.width().try_into().ok()?, texture.height().try_into().ok()?);
    image::RgbaImage::from_raw(w, h, texture_bytes(texture)?.to_vec())
}

fn texture_from_rgba(raw: Vec<u8>, w: u32, h: u32) -> gdk::Texture {
    let stride = (w as usize) * 4;
    let bytes = glib::Bytes::from_owned(raw);
    gdk::MemoryTexture::new(w as i32, h as i32, gdk::MemoryFormat::R8g8b8a8, &bytes, stride)
        .upcast()
}

/// The overlay draws each channel relative to its own peak, so a regular
/// sample of about a million pixels gives the same shape as a full count
/// at a fraction of the cost on large photos.
fn sampled_histogram(rgba: &[u8]) -> Histogram {
    let pixels = rgba.as_chunks::<4>().0;
    let step = (pixels.len() / 1_000_000).max(1);
    let mut h = [0u32; 768];
    for px in pixels.iter().step_by(step) {
        h[px[0] as usize] += 1;
        h[256 + px[1] as usize] += 1;
        h[512 + px[2] as usize] += 1;
    }
    h
}

// --------------------------------------------------------------------------
// Dialog modals (Prisma) — launched by service menus via `bigiris --dialog=X`.
// --------------------------------------------------------------------------

use bigimage_core::{
    AdjustOps, AnimateOptions, CropRect, EncodeOptions, ExtentOptions, ExtentSize, Filter,
    FlipAxis, Format, Gravity, LoopMode, OverwritePolicy, PreviewOp, PreviewSession, ResizeMode,
    Rotation, adjust_file, convert_file_to, crop_file, extent_file, flip_file, metadata,
    resize_file, rotate_file,
};
use image::DynamicImage;
use std::time::Duration;

mod batch_runner;
mod dialogs;
pub(crate) mod quick_run;
pub use dialogs::*;

#[cfg(test)]
mod anchor_tests {
    use super::anchor_axis;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "{a} != {b}");
    }

    #[test]
    fn panned_image_anchors_cursor_point() {
        let (adj, max, _) = anchor_axis(500.0, 500.0, 1.0, 1.2, 2000.0, 1000.0);
        approx(max, 1400.0);
        approx(adj, 700.0);
    }

    #[test]
    fn fit_to_scale_anchors_over_letterbox() {
        let (adj, max, pic) = anchor_axis(600.0, 0.0, 0.5, 1.0, 1000.0, 1000.0);
        approx(pic, 1000.0);
        approx(max, 0.0);
        approx(adj, 0.0);
    }

    #[test]
    fn fit_to_scale_anchors_x_axis_wider_than_viewport() {
        let (adj, max, _) = anchor_axis(800.0, 0.0, 0.5, 1.0, 2000.0, 1000.0);
        approx(max, 1000.0);
        approx(adj, 800.0);
    }

    #[test]
    fn content_smaller_than_viewport_has_zero_scroll() {
        let (adj, max, pic) = anchor_axis(500.0, 0.0, 1.0, 1.5, 400.0, 1000.0);
        approx(pic, 600.0);
        approx(max, 0.0);
        approx(adj, 0.0);
    }

    #[test]
    fn edit_ops_map_to_expected_transforms() {
        use super::{EditOp, apply_op_to_image};
        use image::{DynamicImage, Rgba, RgbaImage};
        // 2×1, red on the left and green on the right: turned clockwise it
        // is 1×2 with red on top.
        let mut src = RgbaImage::new(2, 1);
        src.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        src.put_pixel(1, 0, Rgba([0, 255, 0, 255]));
        let img = DynamicImage::ImageRgba8(src);

        let cw = apply_op_to_image(img.clone(), EditOp::RotateCw).unwrap().to_rgba8();
        assert_eq!(cw.dimensions(), (1, 2));
        assert_eq!(cw.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(cw.get_pixel(0, 1).0, [0, 255, 0, 255]);

        let ccw = apply_op_to_image(img.clone(), EditOp::RotateCcw).unwrap().to_rgba8();
        assert_eq!(ccw.dimensions(), (1, 2));
        assert_eq!(ccw.get_pixel(0, 0).0, [0, 255, 0, 255]);
        assert_eq!(ccw.get_pixel(0, 1).0, [255, 0, 0, 255]);

        let r180 = apply_op_to_image(img.clone(), EditOp::Rotate180).unwrap().to_rgba8();
        assert_eq!(r180.dimensions(), (2, 1));
        assert_eq!(r180.get_pixel(0, 0).0, [0, 255, 0, 255]);
        assert_eq!(r180.get_pixel(1, 0).0, [255, 0, 0, 255]);

        let fh = apply_op_to_image(img.clone(), EditOp::FlipH).unwrap().to_rgba8();
        assert_eq!(fh.get_pixel(0, 0).0, [0, 255, 0, 255]);
        assert_eq!(fh.get_pixel(1, 0).0, [255, 0, 0, 255]);

        let fv = apply_op_to_image(img, EditOp::FlipV).unwrap().to_rgba8();
        // One pixel tall: a vertical flip changes nothing.
        assert_eq!(fv.dimensions(), (2, 1));
        assert_eq!(fv.get_pixel(0, 0).0, [255, 0, 0, 255]);
    }

    #[test]
    fn heavy_edits_are_computed_once_per_prefix() {
        use super::{EditOp, heavy_runs, render_cached};
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("small.png");
        image::RgbImage::from_pixel(8, 6, image::Rgb([10, 200, 30])).save(&path).unwrap();
        let cache = std::sync::Mutex::new(crate::gui::viewer::edits::EditCache::default());
        let runs = heavy_runs();
        let up = EditOp::Upscale { factor: 2, ai: false };
        let img = render_cached(&path, &[up], Some(&cache)).unwrap();
        assert_eq!((img.width(), img.height()), (16, 12));
        assert_eq!(heavy_runs(), runs + 1);
        // Later edits, an undo back to the heavy step and a slider gesture
        // all start from the cached result.
        for ops in [
            vec![up, EditOp::RotateCw],
            vec![up],
            vec![up, EditOp::Straighten { tenths: 30 }, EditOp::Straighten { tenths: 10 }],
        ] {
            render_cached(&path, &ops, Some(&cache)).unwrap();
        }
        assert_eq!(heavy_runs(), runs + 1, "upscale ran again");
        let turned = render_cached(&path, &[up, EditOp::RotateCw], Some(&cache)).unwrap();
        assert_eq!((turned.width(), turned.height()), (12, 16));
        // Without a cache (saving) it is recomputed.
        render_cached(&path, &[up], None).unwrap();
        assert_eq!(heavy_runs(), runs + 2);
    }

    #[test]
    fn edited_save_is_atomic_and_preserves_permissions() {
        use super::{EditOp, write_edits_to_disk};
        use image::{Rgb, RgbImage};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("photo.png");
        RgbImage::from_pixel(3, 2, Rgb([10, 20, 30])).save(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        write_edits_to_disk(&path, &[EditOp::RotateCw]).unwrap();

        let saved = image::open(&path).unwrap();
        assert_eq!((saved.width(), saved.height()), (2, 3));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry.file_name().to_string_lossy().starts_with(bigimage_core::TEMP_FILE_PREFIX)
            })
            .collect();
        assert!(leftovers.is_empty(), "atomic save left a temporary file behind");
    }

    #[test]
    fn refused_edit_fails_the_save() {
        use super::{EditOp, SaveFailure, write_edits_to_disk};
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("photo.png");
        image::RgbImage::from_pixel(3, 2, image::Rgb([10, 20, 30])).save(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        // Past the processing limits: core refuses before allocating.
        let huge = EditOp::Resize { w: 100_000, h: 100_000 };
        let result = write_edits_to_disk(&path, &[EditOp::RotateCw, huge]);
        assert!(matches!(result, Err(SaveFailure::Other(_))));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    /// An icon with several sizes under a PNG name keeps them all.
    #[test]
    fn misnamed_icon_save_is_refused() {
        use super::{EditOp, SaveFailure, write_edits_to_disk};
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("icon.png");
        let entries: Vec<_> = [16u32, 32]
            .into_iter()
            .map(|size| {
                let pixels =
                    image::RgbaImage::from_pixel(size, size, image::Rgba([9, 90, 200, 255]));
                image::codecs::ico::IcoFrame::as_png(
                    pixels.as_raw(),
                    size,
                    size,
                    image::ExtendedColorType::Rgba8,
                )
                .unwrap()
            })
            .collect();
        image::codecs::ico::IcoEncoder::new(std::fs::File::create(&path).unwrap())
            .encode_images(&entries)
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let result = write_edits_to_disk(&path, &[EditOp::FlipH]);
        assert!(matches!(result, Err(SaveFailure::NotStatic)));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn in_place_jpeg_save_keeps_the_source_quality() {
        use super::resave_options;
        use bigimage_core::{EncodeOptions, Format};
        assert_eq!(resave_options(Format::Jpeg, Some(92)).quality, Some(92));
        assert_eq!(resave_options(Format::Jpeg, None).quality, EncodeOptions::default().quality);
        // Only JPEG keeps a source quality; WebP stays lossless and the
        // rest aim for the highest visual target.
        assert_eq!(resave_options(Format::Png, Some(92)).quality, EncodeOptions::default().quality);
        assert_eq!(resave_options(Format::Png, None).target, bigimage_core::QualityTarget::Maximum);
        assert_eq!(resave_options(Format::WebP, Some(92)).quality, Some(100));
    }

    #[test]
    fn dropped_metadata_is_explained_once_per_reason() {
        use super::metadata_loss_notice;
        use bigimage_core::MetadataLoss;
        assert_eq!(metadata_loss_notice(&[]), None);
        let notice = metadata_loss_notice(&[
            MetadataLoss::IccUnsupported,
            MetadataLoss::IccMismatched,
            MetadataLoss::ExifTooLarge,
        ])
        .unwrap();
        assert_eq!(
            notice,
            "Saved. Some metadata could not be kept: \
             color profile converted to sRGB; EXIF too large for this format"
        );
    }

    #[test]
    fn histogram_counts_channels_and_ignores_alpha() {
        use super::sampled_histogram;
        // Pure red, pure green with zero alpha, pure blue: alpha is ignored.
        let rgba = vec![
            255, 0, 0, 255, //
            0, 255, 0, 0, //
            0, 0, 255, 255,
        ];
        let h = sampled_histogram(&rgba);
        // R: bin 255 += 1 (pixel 0); bin 0 += 2 (pixels 1, 2).
        assert_eq!(h[255], 1);
        assert_eq!(h[0], 2);
        // G: bin 255 += 1 (pixel 1); bin 0 += 2 (pixels 0, 2).
        assert_eq!(h[256 + 255], 1);
        assert_eq!(h[256], 2);
        // B: bin 255 += 1 (pixel 2); bin 0 += 2 (pixels 0, 1).
        assert_eq!(h[512 + 255], 1);
        assert_eq!(h[512], 2);
        // Each channel counts every pixel once.
        let sum = |chan: &[u32]| -> u32 { chan.iter().sum() };
        assert_eq!(sum(&h[0..256]), 3);
        assert_eq!(sum(&h[256..512]), 3);
        assert_eq!(sum(&h[512..768]), 3);
    }

    #[test]
    fn zoom_out_preserves_anchor() {
        let (adj, max, _) = anchor_axis(500.0, 700.0, 1.2, 1.0, 2000.0, 1000.0);
        approx(max, 1000.0);
        approx(adj, 500.0);
    }

    #[test]
    fn default_crop_is_centered_half() {
        use super::default_crop;
        let r = default_crop(100, 60);
        assert_eq!((r.width, r.height), (50, 30));
        assert_eq!((r.x, r.y), (25, 15));
    }

    #[test]
    fn default_crop_handles_degenerate_sizes() {
        // 1×1 → rect is forced to (0,0,1,1), never zero.
        let r = super::default_crop(1, 1);
        assert_eq!((r.x, r.y, r.width, r.height), (0, 0, 1, 1));
    }

    #[test]
    fn contain_fit_letterboxes_wider_widget_than_image() {
        use super::contain_fit;
        // Widget 400×200, image 200×200 → scale 1.0 (height bound),
        // letterbox 100px left + 100px right.
        let (s, ox, oy) = contain_fit(400.0, 200.0, 200.0, 200.0);
        assert!((s - 1.0).abs() < 1e-9);
        assert!((ox - 100.0).abs() < 1e-9);
        assert!(oy.abs() < 1e-9);
    }

    #[test]
    fn contain_fit_scales_down_and_centers() {
        use super::contain_fit;
        // Widget 300×300, image 600×300 → scale 0.5, letterboxed vertically.
        let (s, ox, oy) = contain_fit(300.0, 300.0, 600.0, 300.0);
        assert!((s - 0.5).abs() < 1e-9);
        assert!(ox.abs() < 1e-9);
        assert!((oy - 75.0).abs() < 1e-9);
    }

    #[test]
    fn contain_fit_degenerate_inputs_return_identity() {
        assert_eq!(super::contain_fit(0.0, 100.0, 100.0, 100.0), (1.0, 0.0, 0.0));
        assert_eq!(super::contain_fit(100.0, 100.0, 0.0, 100.0), (1.0, 0.0, 0.0));
    }

    #[test]
    fn decide_drag_mode_picks_resize_when_near_corner() {
        use super::{CropDragMode, decide_drag_mode};
        // Widget 400×400, image 200×200 at scale 2, centered (ox=oy=0).
        // Rect at (50,50,100,100) natural → widget corners at (100,100)..(300,300).
        let mode = decide_drag_mode(
            (98.0, 102.0), // ~2px from top-left handle
            (50.0, 50.0, 100.0, 100.0),
            (2.0, 0.0, 0.0),
            (200, 200),
        );
        match mode {
            CropDragMode::ResizeCorner { anchor_nat, click_nat } => {
                assert_eq!(anchor_nat, (150.0, 150.0)); // opposite = bottom-right
                assert_eq!(click_nat, (50.0, 50.0));
            }
            other => panic!("expected ResizeCorner, got {other:?}"),
        }
    }

    #[test]
    fn decide_drag_mode_picks_move_when_strictly_inside() {
        use super::{CropDragMode, decide_drag_mode};
        let mode = decide_drag_mode(
            (200.0, 200.0), // middle of the rect in widget space (nat 100,100)
            (50.0, 50.0, 100.0, 100.0),
            (2.0, 0.0, 0.0),
            (200, 200),
        );
        match mode {
            CropDragMode::Move { rect0, .. } => {
                assert_eq!(rect0, (50.0, 50.0, 100.0, 100.0));
            }
            other => panic!("expected Move, got {other:?}"),
        }
    }

    #[test]
    fn decide_drag_mode_picks_new_selection_when_outside() {
        use super::{CropDragMode, decide_drag_mode};
        let mode = decide_drag_mode(
            (20.0, 20.0), // far from rect at widget (100,100)-(300,300)
            (50.0, 50.0, 100.0, 100.0),
            (2.0, 0.0, 0.0),
            (200, 200),
        );
        match mode {
            CropDragMode::NewSelection { anchor_nat } => {
                assert_eq!(anchor_nat, (10.0, 10.0));
            }
            other => panic!("expected NewSelection, got {other:?}"),
        }
    }

    #[test]
    fn apply_drag_move_preserves_size_and_clamps() {
        use super::{CropDragMode, apply_drag};
        let mode =
            CropDragMode::Move { rect0: (50.0, 50.0, 100.0, 100.0), click_nat: (100.0, 100.0) };
        // Small move → shift preserved.
        let r = apply_drag(mode, (10.0, -20.0), (200, 200));
        assert_eq!(r, (60.0, 30.0, 100.0, 100.0));
        // Huge move → clamped at image edge, size still preserved.
        let r = apply_drag(mode, (1_000.0, 1_000.0), (200, 200));
        assert_eq!(r, (100.0, 100.0, 100.0, 100.0));
    }

    #[test]
    fn apply_drag_resize_corner_anchors_opposite() {
        use super::{CropDragMode, apply_drag};
        // Anchor is bottom-right (150,150); click started top-left (50,50).
        let mode =
            CropDragMode::ResizeCorner { anchor_nat: (150.0, 150.0), click_nat: (50.0, 50.0) };
        // Move click corner by (+20, +10) in natural pixels.
        let r = apply_drag(mode, (20.0, 10.0), (200, 200));
        // New click = (70, 60); rect becomes (70, 60, 80, 90).
        assert_eq!(r, (70.0, 60.0, 80.0, 90.0));
    }

    #[test]
    fn upscale_doubles_dimensions_lanczos() {
        // The Lanczos3 upscale is `resize_file` at factor × 100 %.
        use bigimage_core::{
            ConvertOutcome, EncodeOptions, Filter, OverwritePolicy, ResizeMode, resize_file,
        };
        use image::{Rgb, RgbImage};
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("src.png");
        RgbImage::from_pixel(30, 20, Rgb([10, 20, 30])).save(&path).unwrap();

        let opts = EncodeOptions::default();
        let outcome = resize_file(
            &path,
            ResizeMode::Percent(200.0),
            Filter::Lanczos3,
            None,
            &opts,
            OverwritePolicy::Replace,
        )
        .expect("resize_file at 200 % should succeed");
        assert!(matches!(outcome, ConvertOutcome::Written { .. }));

        // Output name follows resize's Percent suffix: "_200pct".
        let out = dir.path().join("src_200pct.png");
        assert!(out.exists(), "expected output missing: {}", out.display());
        let decoded = image::open(&out).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (60, 40));
    }

    #[test]
    fn upscale_factors_are_restricted_to_2_3_4() {
        // Preserve the contract the CLI advertises — if a future refactor
        // opens the range, this test prompts us to revisit the UI presets.
        let factors: Vec<u8> = super::UPSCALE_FACTORS.iter().map(|(_, f)| *f).collect();
        assert_eq!(factors, vec![2, 3, 4]);
    }

    #[test]
    fn nobg_output_path_is_png_sibling_with_suffix() {
        use crate::output_plan::remove_bg_output;
        use std::path::PathBuf;

        let p = remove_bg_output(&PathBuf::from("/tmp/foo/bar.jpg"));
        assert_eq!(p, PathBuf::from("/tmp/foo/bar_nobg.png"));

        // No extension: still a PNG in the same folder.
        let p = remove_bg_output(&PathBuf::from("/tmp/foo/bar"));
        assert_eq!(p, PathBuf::from("/tmp/foo/bar_nobg.png"));

        // A bare file name stays relative to the working directory.
        let p = remove_bg_output(&PathBuf::from("solo.png"));
        assert_eq!(p, PathBuf::from("solo_nobg.png"));

        // A PNG keeps its own extension spelling.
        let p = remove_bg_output(&PathBuf::from("Scan.PNG"));
        assert_eq!(p, PathBuf::from("Scan_nobg.PNG"));
    }
}

#[cfg(test)]
mod folder_nav_tests {
    use super::{expand_to_folder, is_viewable, natural_cmp};
    use std::cmp::Ordering;
    use std::path::{Path, PathBuf};

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"").expect("write test file");
        path
    }

    #[test]
    fn digits_compare_as_numbers_not_text() {
        assert_eq!(natural_cmp("2.png", "10.png"), Ordering::Less);
        assert_eq!(natural_cmp("10.png", "2.png"), Ordering::Greater);
        assert_eq!(natural_cmp("100.png", "99.png"), Ordering::Greater);
    }

    #[test]
    fn equal_values_order_by_leading_zeros() {
        assert_eq!(natural_cmp("7.png", "007.png"), Ordering::Less);
        assert_eq!(natural_cmp("7.png", "7.png"), Ordering::Equal);
    }

    #[test]
    fn text_compares_case_insensitively() {
        assert_eq!(natural_cmp("alpha.png", "Beta.png"), Ordering::Less);
        assert_eq!(natural_cmp("IMG_2.jpg", "img_10.jpg"), Ordering::Less);
    }

    #[test]
    fn viewable_follows_the_core_format_table() {
        assert!(is_viewable(Path::new("a.png")));
        assert!(is_viewable(Path::new("a.JPEG")));
        assert!(is_viewable(Path::new("a.avif")));
        assert!(is_viewable(Path::new("IMG_0001.HEIC")));
        assert!(!is_viewable(Path::new("a.txt")));
        assert!(!is_viewable(Path::new("no-extension")));
    }

    #[test]
    fn single_file_expands_to_its_folder_in_natural_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["10.png", "2.png", "1.png", "notes.txt"] {
            touch(dir.path(), name);
        }
        let clicked = dir.path().join("2.png");

        let (files, idx) = expand_to_folder(vec![clicked]);

        let names: Vec<String> =
            files.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["1.png", "2.png", "10.png"], "the .txt is left out");
        assert_eq!(idx, 1, "opens at the clicked file");
    }

    #[test]
    fn explicit_selection_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = touch(dir.path(), "1.png");
        let b = touch(dir.path(), "2.png");
        touch(dir.path(), "3.png");

        let (files, idx) = expand_to_folder(vec![a.clone(), b.clone()]);

        assert_eq!(files, vec![a, b], "the command-line selection is kept");
        assert_eq!(idx, 0);
    }

    #[test]
    fn lone_image_in_folder_stays_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let only = touch(dir.path(), "only.png");
        touch(dir.path(), "read-me.txt");

        let (files, idx) = expand_to_folder(vec![only.clone()]);

        assert_eq!(files, vec![only]);
        assert_eq!(idx, 0);
    }

    #[test]
    fn missing_file_falls_back_to_the_input() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ghost = dir.path().join("missing.png");

        let (files, idx) = expand_to_folder(vec![ghost.clone()]);

        assert_eq!(files, vec![ghost]);
        assert_eq!(idx, 0);
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn prisma_formats_match_tested_core_formats() {
        let formats: std::collections::HashSet<_> =
            CONVERT_FORMATS.iter().map(|(_, format)| *format).collect();
        assert_eq!(formats.len(), CONVERT_FORMATS.len(), "duplicate UI format");
        assert_eq!(formats, Format::all().iter().copied().collect());
    }

    #[test]
    fn idle_decoder_exits_when_loader_is_dropped() {
        let loader = ViewerLoader::new();
        let witness = Arc::downgrade(&loader.pending);
        drop(loader);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while witness.upgrade().is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(witness.upgrade().is_none(), "idle decoder retained its queue after shutdown");
    }

    // Capture only our synthetic windows, never the user's desktop.
    pub(in crate::gui) fn capture_window(window: &impl IsA<gtk::Widget>, name: &str) {
        let window = window.as_ref();
        let Some(directory) = std::env::var_os("BIGIRIS_TEST_SCREENSHOTS_DIR") else { return };
        let directory = PathBuf::from(directory);
        std::fs::create_dir_all(&directory).unwrap();
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_millis(150);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let paintable = gtk::WidgetPaintable::new(Some(window));
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(&snapshot, f64::from(window.width()), f64::from(window.height()));
        let node = snapshot.to_node().expect("window must have rendered content");
        let texture = window
            .native()
            .and_then(|native| native.renderer())
            .expect("window renderer")
            .render_texture(&node, None);
        texture.save_to_png(directory.join(format!("{name}.png"))).unwrap();
    }

    fn exercise_pointer_zoom(app: &adw::Application, directory: &Path) {
        let source = directory.join("zoom-grid.png");
        image::RgbImage::from_fn(1600, 1200, |x, y| {
            image::Rgb([(x / 8 % 256) as u8, (y / 8 % 256) as u8, 100])
        })
        .save(&source)
        .unwrap();
        let (window, witness) = build_window_tracked(app, Rc::new(vec![source.clone(), source]), 0);
        window.set_default_size(640, 500);
        let state = witness.upgrade().unwrap();
        {
            let mut s = state.borrow_mut();
            s.autohide_ui = false;
            s.ui_pinned = true;
        }
        window.present();
        let animations_before = window.settings().is_gtk_enable_animations();
        window.settings().set_gtk_enable_animations(true);
        let context = glib::MainContext::default();
        let wait = |condition: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !condition() {
                while context.pending() {
                    context.iteration(false);
                }
                assert!(std::time::Instant::now() < deadline, "zoom did not settle");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&|| state.borrow().natural == (1600, 1200) && state.borrow().scroller.width() > 0);
        // Allow the first real allocation after decode, not just header math.
        for _ in 0..10 {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let point = {
            let s = state.borrow();
            (
                s.scroller.hadjustment().page_size() * 0.68,
                s.scroller.vadjustment().page_size() * 0.52,
            )
        };
        let image_point = || {
            let s = state.borrow();
            let bounds = s.picture.compute_bounds(&s.scroller).unwrap();
            let paintable = s.picture.paintable().unwrap();
            let (iw, ih) =
                (f64::from(paintable.intrinsic_width()), f64::from(paintable.intrinsic_height()));
            let (pw, ph) = (f64::from(s.picture.width()), f64::from(s.picture.height()));
            let mut scale = (pw / iw).min(ph / ih);
            if s.picture.content_fit() == gtk::ContentFit::ScaleDown {
                scale = scale.min(1.0);
            }
            let origin = (
                f64::from(bounds.x()) + (pw - iw * scale) / 2.0,
                f64::from(bounds.y()) + (ph - ih * scale) / 2.0,
            );
            (
                (point.0 - origin.0) / (iw * scale) * f64::from(s.natural.0),
                (point.1 - origin.1) / (ih * scale) * f64::from(s.natural.1),
            )
        };
        let rendered_pixel = || {
            let until = std::time::Instant::now() + Duration::from_millis(80);
            while std::time::Instant::now() < until {
                while context.pending() {
                    context.iteration(false);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let point_in_window = state
                .borrow()
                .scroller
                .compute_point(&window, &graphene::Point::new(point.0 as f32, point.1 as f32))
                .unwrap();
            let snapshot = gtk::Snapshot::new();
            gtk::WidgetPaintable::new(Some(&window)).snapshot(
                &snapshot,
                f64::from(window.width()),
                f64::from(window.height()),
            );
            let node = snapshot.to_node().unwrap();
            let texture = window.renderer().unwrap().render_texture(&node, None);
            let path = directory.join("zoom-render.png");
            texture.save_to_png(&path).unwrap();
            *image::open(path)
                .unwrap()
                .to_rgba8()
                .get_pixel(point_in_window.x().round() as u32, point_in_window.y().round() as u32)
        };
        let frame_trace = Rc::new(RefCell::new(Vec::new()));
        let clock = window.frame_clock().unwrap();
        let weak = Rc::downgrade(&state);
        let trace = frame_trace.clone();
        let sample_signal = clock.connect_after_paint(move |clock| {
            let Some(state) = weak.upgrade() else { return };
            let s = state.borrow();
            let Some(bounds) = s.picture.compute_bounds(&s.scroller) else { return };
            let Some(paintable) = s.picture.paintable() else { return };
            let iw = f64::from(paintable.intrinsic_width());
            let ih = f64::from(paintable.intrinsic_height());
            let pw = f64::from(s.picture.width());
            let ph = f64::from(s.picture.height());
            let mut scale = (pw / iw).min(ph / ih);
            if s.picture.content_fit() == gtk::ContentFit::ScaleDown {
                scale = scale.min(1.0);
            }
            let x = f64::from(bounds.x()) + (pw - iw * scale) / 2.0;
            let y = f64::from(bounds.y()) + (ph - ih * scale) / 2.0;
            trace.borrow_mut().push((
                (point.0 - x) / (iw * scale) * 1600.0,
                (point.1 - y) / (ih * scale) * 1200.0,
                iw * scale,
                ih * scale,
                clock.frame_time(),
            ));
        });
        let before = image_point();
        let pixel_before = rendered_pixel();
        capture_window(&window, "zoom-fit");
        let controllers = state.borrow().scroller.observe_controllers();
        let motion = (0..controllers.n_items())
            .find_map(|index| {
                controllers.item(index)?.downcast::<gtk::EventControllerMotion>().ok().filter(
                    |controller| controller.name().as_deref() == Some("bigiris-zoom-pointer"),
                )
            })
            .expect("canvas pointer controller");
        motion.emit_by_name::<()>("motion", &[&point.0, &point.1]);
        let reports = RefCell::new(Vec::new());
        let anchored = |name: &str, expected: (f64, f64)| {
            wait(&|| state.borrow().pending_zoom.is_none());
            let actual = image_point();
            assert!(
                (actual.0 - expected.0).abs() < 3.0 && (actual.1 - expected.1).abs() < 3.0,
                "displayed point drifted: {expected:?} -> {actual:?}"
            );
            let pixel = rendered_pixel();
            assert!(
                pixel.0.iter().zip(pixel_before.0).all(|(a, b)| a.abs_diff(b) <= 2),
                "rendered pixel drifted: {pixel_before:?} -> {pixel:?}"
            );
            let frames = std::mem::take(&mut *frame_trace.borrow_mut());
            assert!(!frames.is_empty(), "no painted frames for {name}");
            let area = {
                let s = state.borrow();
                (s.scroller.hadjustment().page_size(), s.scroller.vadjustment().page_size())
            };
            // When a side is smaller than the viewport, GTK centers it and
            // cannot scroll it. Compare to the constrained geometric target;
            // once scrolling is possible the original point remains anchored.
            let projected =
                |natural_point: f64, natural: f64, size: f64, cursor: f64, page: f64| {
                    let padding = ((page - size) / 2.0).max(0.0);
                    let target = (natural_point / natural * size - cursor + padding)
                        .clamp(0.0, (size - page).max(0.0));
                    (cursor + target - padding) / size * natural
                };
            assert!(
                frames.iter().all(|&(x, y, width, height, _)| {
                    let px = projected(expected.0, 1600.0, width, point.0, area.0);
                    let py = projected(expected.1, 1200.0, height, point.1, area.1);
                    (x - px).abs() * width / 1600.0 < 1.5 && (y - py).abs() * height / 1200.0 < 1.5
                }),
                "zoom drift during painted frames ({name}): before={expected:?}, frames={frames:?}"
            );
            let first = frames.first().unwrap().2;
            let last = frames.last().unwrap().2;
            let increasing = last >= first;
            assert!(
                name == "direction-change"
                    || frames.windows(2).all(|pair| if increasing {
                        pair[1].2 >= pair[0].2 - 1.0
                    } else {
                        pair[1].2 <= pair[0].2 + 1.0
                    }),
                "zoom reversed during transition ({name}): {frames:?}"
            );
            if name == "direction-change" {
                assert!(frames.windows(2).any(|p| p[1].2 < p[0].2 - 1.0));
                assert!(frames.windows(2).any(|p| p[1].2 > p[0].2 + 1.0));
            }
            let intermediate = frames
                .iter()
                .filter(|frame| frame.2 > first.min(last) + 1.0 && frame.2 < first.max(last) - 1.0)
                .count();
            let animations = window.settings().is_gtk_enable_animations();
            if animations && (last - first).abs() > 32.0 {
                assert!(intermediate >= 2, "zoom skipped intermediate scales ({name}): {frames:?}");
            }
            reports.borrow_mut().push(serde_json::json!({"case":name,
                "animations":animations,"anchor":expected,"cursor":point,"viewport":area,
                "max_screen_error":1.5,"frames":frames,"intermediate_frames":intermediate}));
        };
        handle_key(&state, gdk::Key::plus, gdk::ModifierType::empty());
        anchored("first-in", before);
        let rapid_anchor = image_point();
        for _ in 0..4 {
            handle_key(&state, gdk::Key::plus, gdk::ModifierType::empty());
        }
        anchored("rapid-in", rapid_anchor);
        let reversal_anchor = image_point();
        zoom_out(&state);
        wait(&|| frame_trace.borrow().len() >= 4);
        assert!(state.borrow().pending_zoom.is_some(), "reversal test missed the animation");
        zoom_in(&state);
        anchored("direction-change", reversal_anchor);
        let toolbar_anchor = image_point();
        zoom_out(&state); // the toolbar action uses the same selected point
        anchored("toolbar-out", toolbar_anchor);
        let full_anchor = image_point();
        handle_key(&state, gdk::Key::_1, gdk::ModifierType::empty());
        anchored("100-percent", full_anchor);
        assert_eq!(state.borrow().picture.width(), 1600);
        assert_eq!(state.borrow().picture.height(), 1200);
        assert_eq!(state.borrow().zoom_level.label(), "100%", "header zoom level is stale");
        capture_window(&window, "zoom-pointer-100pct");
        let reduced_anchor = image_point();
        window.settings().set_gtk_enable_animations(false);
        zoom_out(&state);
        anchored("reduced-motion", reduced_anchor);
        window.settings().set_gtk_enable_animations(true);
        zoom_in(&state);
        let drag = (0..controllers.n_items())
            .find_map(|index| controllers.item(index)?.downcast::<gtk::GestureDrag>().ok())
            .unwrap();
        drag.emit_by_name::<()>("drag-begin", &[&point.0, &point.1]);
        assert!(state.borrow().pending_zoom.is_none(), "animation fought manual pan");
        if let Some(folder) = std::env::var_os("BIGIRIS_TEST_ZOOM_REPORT_DIR") {
            let folder = PathBuf::from(folder);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join("painted-frames.json"),
                serde_json::to_vec_pretty(&reports.into_inner()).unwrap(),
            )
            .unwrap();
        }
        clock.disconnect(sample_signal);
        window.settings().set_gtk_enable_animations(animations_before);
        zoom_in(&state);
        handle_key(&state, gdk::Key::_0, gdk::ModifierType::empty());
        assert!(state.borrow().pending_zoom.is_none());
        zoom_in(&state);
        navigate_relative(&state, 1);
        assert!(state.borrow().pending_zoom.is_none(), "old zoom survived navigation");
        wait(&|| state.borrow().texture.is_some() && !state.borrow().loading_spinner.is_visible());
        zoom_in(&state);
        window.destroy();
        drop(state);
        drop(window);
        wait(&|| witness.upgrade().is_none());
    }

    fn exercise_prefetch(app: &adw::Application, directory: &Path) {
        let files: Vec<_> = ["prefetch-a.png", "prefetch-b.png", "prefetch-c.png"]
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let path = directory.join(name);
                image::RgbImage::from_pixel(64, 48, image::Rgb([i as u8 * 100, 50, 50]))
                    .save(&path)
                    .unwrap();
                path
            })
            .collect();
        let (window, witness) = build_window_tracked(app, Rc::new(files.clone()), 0);
        window.present();
        let state = witness.upgrade().unwrap();
        let context = glib::MainContext::default();
        let wait = |what: &str, condition: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !condition() {
                while context.pending() {
                    context.iteration(false);
                }
                assert!(std::time::Instant::now() < deadline, "prefetch: {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let cached = |path: &PathBuf| state.borrow().frame_cache.iter().any(|f| &f.path == path);
        wait("neighbors were not decoded", &|| {
            cached(&files[1]) && cached(&files[2]) && state.borrow().prefetching.is_none()
        });
        assert!(
            state.borrow().warm_slots.iter().all(|slot| slot.paintable().is_some()),
            "neighbors are not kept uploaded"
        );

        // The next image is on screen as soon as the key is handled.
        let expected = state
            .borrow()
            .frame_cache
            .iter()
            .find(|f| f.path == files[1])
            .map(|f| f.texture.clone())
            .unwrap();
        navigate_relative(&state, 1);
        assert_eq!(state.borrow().texture.as_ref(), Some(&expected), "cached frame not shown");
        assert!(state.borrow().current_ready);

        // A neighbor rewritten after it was decoded is read again.
        wait("new neighbors were not decoded", &|| {
            cached(&files[2]) && cached(&files[0]) && state.borrow().prefetching.is_none()
        });
        std::thread::sleep(Duration::from_millis(20));
        image::RgbImage::from_pixel(80, 60, image::Rgb([0, 200, 0])).save(&files[2]).unwrap();
        navigate_relative(&state, 1);
        wait("changed file was not reloaded", &|| state.borrow().natural == (80, 60));

        window.destroy();
        drop(state);
        drop(window);
        wait("viewer state leaked", &|| witness.upgrade().is_none());
    }

    fn find_widget(
        widget: &impl IsA<gtk::Widget>,
        predicate: &mut impl FnMut(&gtk::Widget) -> bool,
    ) -> Option<gtk::Widget> {
        let widget = widget.as_ref();
        if predicate(widget) {
            return Some(widget.clone());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(found) = find_widget(&current, predicate) {
                return Some(found);
            }
            child = current.next_sibling();
        }
        None
    }

    fn exercise_start_dialogs(app: &adw::Application) {
        let context = glib::MainContext::default();
        let settle = || {
            let until = std::time::Instant::now() + Duration::from_millis(300);
            while std::time::Instant::now() < until {
                while context.pending() {
                    context.iteration(false);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        if let Some(settings) = app_settings() {
            settings.set_int("window-width", 1280).unwrap();
            settings.set_int("window-height", 800).unwrap();
            settings.set_boolean("window-maximized", true).unwrap();
        }
        let (window, state) = build_window_tracked(app, Rc::new(Vec::new()), 0);
        window.present();
        settle();
        assert!(!window.is_maximized(), "start page inherited viewer maximization");
        assert!(
            window.width() <= 620 && window.height() <= 520,
            "start page grew to {}x{}",
            window.width(),
            window.height()
        );
        for text in [gettext("Open images…"), gettext("Process a folder…")] {
            let button = find_widget(&window, &mut |widget| {
                widget
                    .clone()
                    .downcast::<gtk::Button>()
                    .is_ok_and(|button| button.label().as_deref() == Some(text.as_str()))
            })
            .expect("start page action");
            let bounds = button.compute_bounds(&window).unwrap();
            assert!(
                button.is_mapped()
                    && bounds.y() >= 0.0
                    && bounds.y() + bounds.height() <= window.height() as f32,
                "start page action is clipped: {text}, {bounds:?}"
            );
        }
        capture_window(&window, "welcome");
        let menu = find_widget(&window, &mut |widget| {
            widget
                .clone()
                .downcast::<gtk::MenuButton>()
                .is_ok_and(|button| button.icon_name().as_deref() == Some("open-menu-symbolic"))
        })
        .unwrap()
        .downcast::<gtk::MenuButton>()
        .unwrap();
        menu.popup();
        settle();
        let popover = menu.popover().unwrap();
        assert!(popover.height() <= 280, "start menu grew to {}px", popover.height());
        capture_window(&popover, "welcome-menu");
        menu.popdown();
        settle();

        // Credits must fit independently of the small main window.
        let about = present_about_dialog(&window);
        settle();
        let about_window = about.root().and_downcast::<gtk::Window>().unwrap();
        capture_window(&about_window, "about");
        let credits = find_widget(&about, &mut |widget| {
            widget.clone().downcast::<adw::ActionRow>().is_ok_and(|row| {
                row.action_name().as_deref() == Some("navigation.push")
                    && row
                        .action_target_value()
                        .is_some_and(|target| target.str() == Some("credits"))
            })
        })
        .expect("credits navigation row")
        .downcast::<adw::ActionRow>()
        .unwrap();
        gtk::prelude::WidgetExt::activate(&credits);
        settle();
        settle();
        let mut team_labels = Vec::new();
        find_widget(&about, &mut |widget| {
            if let Some(label) = widget
                .clone()
                .downcast::<gtk::Label>()
                .ok()
                .filter(|label| widget.is_mapped() && label.text() == "BigCommunity Team")
            {
                team_labels.push(label);
            }
            false
        });
        assert_eq!(team_labels.len(), 3, "credits did not display all three roles");
        for label in team_labels {
            let bounds = label.compute_bounds(&about_window).unwrap();
            assert!(
                bounds.y() >= 0.0 && bounds.y() + bounds.height() <= about_window.height() as f32,
                "credit label extends beyond the window: {bounds:?}"
            );
        }
        capture_window(&about_window, "credits");
        about.close();
        settle();

        present_shortcuts_dialog(&window);
        settle();
        let dialog = window.visible_dialog().unwrap();
        assert!(
            dialog.child().unwrap().height() <= window.height(),
            "shortcuts exceeded the window"
        );
        capture_window(&window, "shortcuts");
        dialog.close();
        settle();
        window.set_default_size(360, 420);
        settle();
        capture_window(&window, "welcome-narrow");
        assert!(
            state.upgrade().unwrap().borrow().toolbar_view.reveals_top_bars(),
            "start page hid its window controls while idle"
        );
        present_shortcuts_dialog(&window);
        settle();
        capture_window(&window, "shortcuts-narrow");
        window.visible_dialog().unwrap().close();
        settle();
        drop(dialog);
        drop(about_window);
        drop(about);
        drop(credits);
        drop(menu);
        drop(popover);
        window.destroy();
        drop(window);
        settle();
        assert!(state.upgrade().is_none(), "start page retained its state after closing");
        if let Some(settings) = app_settings() {
            assert_eq!(settings.int("window-width"), 1280);
            assert_eq!(settings.int("window-height"), 800);
            settings.set_boolean("window-maximized", false).unwrap();
        }
    }

    #[test]
    #[ignore = "requires a graphical display; run alone with GSETTINGS_BACKEND=memory"]
    fn viewer_lifecycle_releases_state_and_workers() {
        assert_eq!(
            std::env::var("GSETTINGS_BACKEND").as_deref(),
            Ok("memory"),
            "synthetic GUI tests require GSETTINGS_BACKEND=memory"
        );
        crate::init_i18n();
        adw::init().expect("GTK display required");
        if std::env::var_os("BIGIRIS_LOCALE_DIR").is_some() {
            let language = std::env::var("LANGUAGE").unwrap_or_default();
            let expected = match language.as_str() {
                "pt_BR" => "Abrir imagens…",
                "fr" => "Ouvrir des images…",
                "he" => "פתיחת תמונות…",
                _ => panic!("localized GUI probe expects pt_BR, fr or he"),
            };
            assert_eq!(gettext("Open images…"), expected, "GUI did not load the requested catalog");
        }
        if let Ok(scheme) = std::env::var("BIGIRIS_TEST_COLOR_SCHEME") {
            let scheme = match scheme.as_str() {
                "light" => adw::ColorScheme::ForceLight,
                "dark" => adw::ColorScheme::ForceDark,
                _ => panic!("test color scheme must be light or dark"),
            };
            adw::StyleManager::default().set_color_scheme(scheme);
        }
        let app = adw::Application::builder()
            .application_id("com.biglinux.Iris.QualityProbe")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        exercise_start_dialogs(&app);
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fixture <&>.png");
        image::RgbImage::from_pixel(320, 240, image::Rgb([10, 20, 30])).save(&source).unwrap();
        let context = glib::MainContext::default();
        for index in 0..30 {
            let (window, state) = build_window_tracked(&app, Rc::new(vec![source.clone()]), 0);
            window.present();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while state.upgrade().is_some_and(|s| s.borrow().natural == (0, 0)) {
                while context.pending() {
                    context.iteration(false);
                }
                assert!(std::time::Instant::now() < deadline, "viewer failed to decode fixture");
                std::thread::sleep(Duration::from_millis(5));
            }
            if index == 0 {
                capture_window(&window, "viewer");
            }
            let window_witness = window.downgrade();
            window.destroy();
            drop(window);
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while state.upgrade().is_some() && std::time::Instant::now() < deadline {
                while context.pending() {
                    context.iteration(false);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                state.upgrade().is_none(),
                "viewer state leaked: references={}, window_alive={}",
                state.strong_count(),
                window_witness.upgrade().is_some()
            );
        }
        exercise_pointer_zoom(&app, dir.path());
        exercise_prefetch(&app, dir.path());

        // A file that cannot be read keeps an error page on screen.
        let missing = dir.path().join("missing <&>.jpg");
        let (window, witness) = build_window_tracked(&app, Rc::new(vec![missing]), 0);
        window.present();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while witness
            .upgrade()
            .is_some_and(|s| s.borrow().stack.visible_child_name().as_deref() != Some("error"))
        {
            while context.pending() {
                context.iteration(false);
            }
            assert!(std::time::Instant::now() < deadline, "missing file left no error page");
            std::thread::sleep(Duration::from_millis(5));
        }
        let description = witness.upgrade().unwrap().borrow().error_page.description().unwrap();
        let (name, reason) = description.split_once('\n').unwrap();
        assert_eq!(name, "missing &lt;&amp;&gt;.jpg");
        assert!(!reason.is_empty(), "no reason under the name");
        assert_eq!(window.title().as_deref(), Some("missing <&>.jpg"));
        window.destroy();
        drop(window);
        while context.pending() {
            context.iteration(false);
        }

        // A large collection creates only one page of GTK thumbnails.
        let (large, witness) =
            build_window_tracked(&app, Rc::new(vec![source.clone(); 10_000]), 9_500);
        large.present();
        {
            let state = witness.upgrade().unwrap();
            assert_eq!(state.borrow().film_strip_buttons.len(), 41);
            state.borrow_mut().idx = 9_999;
            refresh_film_strip_active(&state);
            let state = state.borrow();
            assert!(state.film_strip_buttons.len() <= 41);
            assert!(state.idx >= state.film_strip_start);
            assert!(state.idx < state.film_strip_start + state.film_strip_buttons.len());
        }
        large.destroy();
        drop(large);
        while context.pending() {
            context.iteration(false);
        }
        assert!(witness.upgrade().is_none(), "large collection retained viewer state");

        let files = Rc::new(vec![source.clone(), source]);
        type DialogBuilder = fn(&adw::Application, Rc<Vec<PathBuf>>) -> adw::ApplicationWindow;
        fn batch(app: &adw::Application, files: Rc<Vec<PathBuf>>) -> adw::ApplicationWindow {
            build_batch_dialog(app, Rc::new(RefCell::new(files.as_ref().clone())))
        }
        fn properties(app: &adw::Application, files: Rc<Vec<PathBuf>>) -> adw::ApplicationWindow {
            build_properties_window(app, &files[0])
        }
        for (index, builder) in [
            build_convert_dialog as DialogBuilder,
            build_resize_dialog,
            build_rotate_dialog,
            build_crop_dialog,
            build_extent_dialog,
            build_upscale_dialog,
            build_flip_dialog,
            build_adjust_dialog,
            build_compare_dialog,
            build_animate_dialog,
            build_remove_bg_dialog,
            batch,
            properties,
        ]
        .into_iter()
        .enumerate()
        {
            let window = builder(&app, files.clone());
            let witness = window.downgrade();
            window.present();
            while context.pending() {
                context.iteration(false);
            }
            capture_window(&window, &format!("prisma-{index:02}"));
            window.destroy();
            drop(window);
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while witness.upgrade().is_some() && std::time::Instant::now() < deadline {
                while context.pending() {
                    context.iteration(false);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(witness.upgrade().is_none(), "Prisma window {index} leaked after destroy");
        }
    }
}

#[cfg(test)]
mod print_pixel_tests {
    #[test]
    fn cairo_pixels_premultiply_alpha_in_native_order() {
        let result =
            super::premultiply_for_cairo(vec![200, 100, 50, 128, 255, 1, 240, 0, 2, 3, 4, 255]);
        let values: Vec<_> =
            result.as_chunks::<4>().0.iter().map(|p| u32::from_ne_bytes(*p)).collect();
        assert_eq!(values, vec![0x80643219, 0x00000000, 0xff020304]);
    }

    /// Unsaved edits are printed from the texture: same layout as the
    /// on-disk path above.
    #[test]
    fn edited_texture_becomes_a_premultiplied_cairo_surface() {
        let texture = super::texture_from_rgba(vec![200, 100, 50, 128, 2, 3, 4, 255], 2, 1);
        let mut surface = super::cairo_surface_from_texture(&texture).unwrap();
        assert_eq!((surface.width(), surface.height()), (2, 1));
        let data = surface.data().unwrap();
        let values: Vec<_> =
            data[..8].as_chunks::<4>().0.iter().map(|p| u32::from_ne_bytes(*p)).collect();
        assert_eq!(values, vec![0x80643219, 0xff020304]);
    }
}

#[cfg(test)]
mod float_display_tests {
    /// Linear 0.5 must reach the screen as sRGB ≈188, not as a bare 128.
    #[test]
    fn linear_float_images_display_in_srgb() {
        let dir = tempfile::tempdir().unwrap();
        let exr = dir.path().join("half.exr");
        let linear = image::Rgba32FImage::from_pixel(4, 2, image::Rgba([0.5, 0.5, 0.5, 1.0]));
        linear.save(&exr).unwrap();
        let hdr = dir.path().join("half.hdr");
        image::Rgb32FImage::from_pixel(4, 2, image::Rgb([0.5, 0.5, 0.5])).save(&hdr).unwrap();
        for path in [exr, hdr] {
            let (raw, w, h, _) = super::decode_frame(&path, &[]).unwrap();
            assert_eq!((w, h), (4, 2));
            let pixel = &raw[..4];
            assert!(pixel[..3].iter().all(|v| v.abs_diff(188) <= 1), "{path:?}: {pixel:?}");
            assert_eq!(pixel[3], 255);
        }
    }
}
