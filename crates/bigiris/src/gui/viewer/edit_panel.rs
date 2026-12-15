// SPDX-License-Identifier: GPL-3.0-or-later
//! Editing side panel.
//!
//! The "Edit" header button (or `E`) slides a translucent panel in from
//! the right with every edit in one place: rotate, flip, straighten and
//! crop, tone sliders, resize, the AI tools (background removal, upscale,
//! denoise) and save.
//! Everything it does is an in-memory [`EditOp`], so Undo/Redo, `Ctrl+S`
//! and the `•` in the title keep working exactly as with the menu entries.
//!
//! Sliders preview live on a downscaled working copy (at most
//! [`PREVIEW_MAX_PIXELS`]) shown in the main picture; a finished gesture
//! commits one operation and the full-resolution result comes from the
//! regular edit pipeline.
//!
//! Showing, hiding or revealing widgets emits crossing events
//! synchronously and their handlers borrow the state: no function here
//! changes visibility while a borrow is held, and every widget handler
//! uses `try_borrow`.

use super::super::*;
use super::edits::{self, AdjustValues};

/// Panel width in logical pixels.
const PANEL_WIDTH: i32 = 300;
/// Gap between the panel and the window edges.
const PANEL_MARGIN: i32 = 12;
/// Narrower windows let the panel float over the picture instead of
/// shrinking the picture to a sliver.
const OVERLAY_BELOW_WIDTH: i32 = 760;
/// Largest working copy the sliders preview on.
const PREVIEW_MAX_PIXELS: u64 = 2_000_000;
/// Quiet time after the last keyboard or wheel change before the slider
/// value is committed as an edit. Pointer drags commit on release.
const COMMIT_IDLE_MS: u64 = 150;

/// Encoding goal offered by "Save as…".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::gui) enum SaveQuality {
    Max,
    Balanced,
    Smallest,
}

const SAVE_QUALITIES: [(SaveQuality, &str); 3] = [
    (SaveQuality::Max, n_("Maximum quality")),
    (SaveQuality::Balanced, n_("Balanced")),
    (SaveQuality::Smallest, n_("Smallest file")),
];

/// Encoder options for "Save as…": the smallest file that keeps the
/// chosen visual quality (SSIMULACRA2 target), like the Prisma converter.
pub(in crate::gui) fn save_as_options(quality: SaveQuality) -> EncodeOptions {
    let target = match quality {
        SaveQuality::Max => bigimage_core::QualityTarget::Maximum,
        SaveQuality::Balanced => bigimage_core::QualityTarget::Balanced,
        SaveQuality::Smallest => bigimage_core::QualityTarget::Smallest,
    };
    EncodeOptions { target, ..EncodeOptions::default() }
}

/// One slider with its value label and reset button.
struct SliderRow {
    scale: gtk::Scale,
    value: gtk::Label,
    reset: gtk::Button,
}

/// Widgets of the panel, built hidden with the viewer.
pub(in crate::gui) struct EditPanelUi {
    pub revealer: gtk::Revealer,
    /// Alignment grid drawn over the picture while straightening.
    pub grid: gtk::DrawingArea,
    content: gtk::Box,
    original: gtk::ToggleButton,
    straighten: SliderRow,
    sliders: [SliderRow; 4],
    reset_all: gtk::Button,
    width: gtk::SpinButton,
    height: gtk::SpinButton,
    lock: gtk::ToggleButton,
    percent: gtk::SpinButton,
    resize_apply: gtk::Button,
    remove_bg: gtk::Button,
    denoise: gtk::Button,
    upscale: gtk::Button,
    factor: gtk::DropDown,
    /// Which AI tools need a package (or a build) to run.
    ai_note: gtk::Label,
    ai_install: gtk::Button,
    tool_box: gtk::Box,
    tool_progress: gtk::ProgressBar,
    tool_cancel: gtk::Button,
    tool_status: gtk::Label,
    save_as: gtk::Button,
    quality: gtk::DropDown,
    /// Set while code (not the user) moves a control, so its handler
    /// does not take the change for user input.
    syncing: Rc<Cell<bool>>,
}

/// Image a slider previews on.
struct PreviewBase {
    path: PathBuf,
    ops: Vec<EditOp>,
    image: Rc<image::RgbaImage>,
    /// Full-resolution size the working copy stands for.
    natural: (u32, u32),
}

/// A working copy and the full-resolution size it stands for.
struct WorkingCopy {
    image: Rc<image::RgbaImage>,
    natural: (u32, u32),
}

/// Unedited pixels of the current file, for "Ver original".
struct Original {
    path: PathBuf,
    texture: gdk::Texture,
    natural: (u32, u32),
}

/// A background removal, upscale or denoise running off the GTK thread.
struct ToolJob {
    cancel: Arc<AtomicBool>,
}

impl Drop for ToolJob {
    /// Whoever drops the job (Cancel, navigation, the window closing) stops
    /// the network at its next step.
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

/// Progress a tool worker publishes for the panel.
#[derive(Clone, Debug)]
enum ToolProgress {
    Preparing,
    /// Loading the model (the first GPU load also builds its shaders).
    Loading,
    /// Share of the network's work done; 0 for single-step models.
    Running(f32),
    Done(Result<(), String>),
}

/// Panel state kept in the viewer.
#[derive(Default)]
pub(in crate::gui) struct EditPanelState {
    open: bool,
    /// What the AI tools lack, probed on the weights files when the panel
    /// opens instead of on every sync.
    ai: Option<AiTools>,
    /// Hidden while the crop mode owns the picture.
    suspended: bool,
    /// Values on the sliders right now.
    adjust: AdjustValues,
    straighten: i32,
    /// Slider whose gesture is being previewed or waits to be committed.
    active: Option<edits::Slider>,
    /// A pointer button is down on a slider.
    dragging: bool,
    /// A slider gesture is waiting to become an edit.
    commit_pending: bool,
    commit_source: Option<glib::SourceId>,
    preview_scheduled: bool,
    base: Option<PreviewBase>,
    /// Key of the working copy being prepared off the GTK thread.
    base_job: Option<(PathBuf, Vec<EditOp>)>,
    /// Slider preview on screen instead of the full image, with the
    /// natural size it stands for.
    preview: Option<(gdk::Texture, (u32, u32))>,
    original: Option<Original>,
    original_job: Option<PathBuf>,
    original_button: bool,
    original_key: bool,
    /// File and edits the controls were last synchronised with.
    synced: Option<(PathBuf, Vec<EditOp>)>,
    synced_natural: (u32, u32),
    tool: Option<ToolJob>,
}

impl EditPanelState {
    /// A tool is running: other edits wait until it ends.
    pub(in crate::gui) fn busy(&self) -> bool {
        self.tool.is_some()
    }
}

fn section(title: &str) -> gtk::Box {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let label = gtk::Label::builder().label(title).xalign(0.0).build();
    label.add_css_class("edit-section-title");
    section.append(&label);
    section
}

fn icon_button(icon: &str, tooltip: &str, action: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_tooltip_text(Some(tooltip));
    button.set_action_name(Some(action));
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn slider(title: &str, min: f64, max: f64, step: f64, neutral: f64) -> (gtk::Box, SliderRow) {
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, min, max, step);
    scale.set_value(neutral);
    scale.set_draw_value(false);
    scale.set_hexpand(true);
    scale.add_mark(neutral, gtk::PositionType::Bottom, None);
    scale.update_property(&[gtk::accessible::Property::Label(title)]);
    let name = gtk::Label::builder().label(title).xalign(0.0).hexpand(true).build();
    let value = gtk::Label::builder().xalign(1.0).width_chars(6).build();
    value.add_css_class("numeric");
    value.add_css_class("dim-label");
    let reset_label = fill(&gettext("Reset {setting}"), &[("setting", title)]);
    let reset = gtk::Button::from_icon_name("edit-undo-symbolic");
    reset.add_css_class("flat");
    reset.add_css_class("circular");
    reset.set_tooltip_text(Some(&reset_label));
    reset.update_property(&[gtk::accessible::Property::Label(&reset_label)]);
    reset.set_sensitive(false);
    let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    head.append(&name);
    head.append(&value);
    head.append(&reset);
    let row = gtk::Box::new(gtk::Orientation::Vertical, 0);
    row.append(&head);
    row.append(&scale);
    (row, SliderRow { scale, value, reset })
}

fn size_spin(tooltip: &str) -> gtk::SpinButton {
    let spin = gtk::SpinButton::with_range(1.0, f64::from(edits::MAX_SIDE), 1.0);
    spin.set_numeric(true);
    spin.set_width_chars(5);
    spin.set_hexpand(true);
    spin.set_tooltip_text(Some(tooltip));
    spin.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    spin
}

fn signed(value: i32) -> String {
    if value > 0 { format!("+{value}") } else { value.to_string() }
}

fn degrees_label(tenths: i32) -> String {
    let degrees = f64::from(tenths) / 10.0;
    if tenths > 0 { format!("+{degrees:.1}°") } else { format!("{degrees:.1}°") }
}

/// Models of the panel's AI tools.
const AI_MODELS: [&bigimage_ai::ModelInfo; 3] =
    [&bigimage_ai::background::MODEL, &bigimage_ai::denoise::MODEL, &bigimage_ai::upscale::MODEL];

/// What the AI tools need before they can all run, or `None`.
fn ai_note_text() -> Option<String> {
    if !bigimage_ai::engines_compiled() {
        return Some(no_ai_build_message());
    }
    let mut notes: Vec<String> = [&bigimage_ai::background::MODEL, &bigimage_ai::denoise::MODEL]
        .into_iter()
        .filter_map(model_unavailable)
        .collect();
    if !bigimage_ai::upscale::availability().is_ready() {
        notes.push(if installer_available() {
            gettext("Upscale uses Lanczos3. Real-ESRGAN (AI) is not installed.")
        } else {
            fill(
                &gettext("Upscale uses Lanczos3. For AI (Real-ESRGAN): sudo pacman -S {package}"),
                &[("package", bigimage_ai::upscale::MODEL.package)],
            )
        });
    }
    (!notes.is_empty()).then(|| notes.join("\n"))
}

/// Tooltip of an AI tool: what it does and, once loaded, where it runs.
fn tool_tooltip(what: String, device: Option<bigimage_ai::Device>) -> String {
    match device {
        Some(device) => {
            format!(
                "{what}\n{}",
                fill(&gettext("Runs on: {device}"), &[("device", &device.to_string())])
            )
        }
        None => what,
    }
}

pub(in crate::gui) fn build() -> EditPanelUi {
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_top(12)
        .margin_bottom(16)
        .margin_start(14)
        .margin_end(14)
        .build();

    let title = gtk::Label::builder().label(gettext("Edit")).xalign(0.0).hexpand(true).build();
    title.add_css_class("title-4");
    let close = gtk::Button::from_icon_name("window-close-symbolic");
    close.add_css_class("flat");
    close.add_css_class("circular");
    close.set_tooltip_text(Some(&gettext("Close (Esc)")));
    close.update_property(&[gtk::accessible::Property::Label(&gettext("Close"))]);
    close.set_action_name(Some("win.edit-panel"));
    let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    head.append(&title);
    head.append(&close);

    let original = gtk::ToggleButton::with_label(&gettext("View original"));
    original.set_tooltip_text(Some(&gettext("Shows the image without the edits (hold \\)")));

    let transform = section(&gettext("Transform"));
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_homogeneous(true);
    for (icon, tooltip, action) in [
        ("object-rotate-left-symbolic", gettext("Rotate left"), "win.rotate-ccw"),
        ("object-rotate-right-symbolic", gettext("Rotate right"), "win.rotate-cw"),
        ("object-flip-horizontal-symbolic", gettext("Flip horizontal"), "win.flip-h"),
        ("object-flip-vertical-symbolic", gettext("Flip vertical"), "win.flip-v"),
    ] {
        buttons.append(&icon_button(icon, &tooltip, action));
    }
    transform.append(&buttons);
    let (straighten_row, straighten) = slider(&gettext("Straighten"), -45.0, 45.0, 0.1, 0.0);
    straighten.scale.set_digits(1);
    straighten.scale.set_tooltip_text(Some(&gettext(
        "Rotates the photo and crops the empty edges to level the horizon",
    )));
    transform.append(&straighten_row);
    let crop = gtk::Button::builder()
        .label(gettext("Crop"))
        .tooltip_text(gettext("Crop in place (Ctrl+R)"))
        .action_name("win.crop")
        .build();
    transform.append(&crop);

    let adjust = section(&gettext("Adjustments"));
    // The sliders edit the last adjustment only: after another edit they
    // read 0 again while the earlier adjustment stays applied.
    let adjust_note = gtk::Label::builder()
        .label(gettext("Applies on top of earlier edits"))
        .wrap(true)
        .xalign(0.0)
        .build();
    adjust_note.add_css_class("dim-label");
    adjust_note.add_css_class("caption");
    adjust.append(&adjust_note);
    let (brightness_row, brightness) = slider(&gettext("Brightness"), -100.0, 100.0, 1.0, 0.0);
    let (contrast_row, contrast) = slider(&gettext("Contrast"), -100.0, 100.0, 1.0, 0.0);
    let (saturation_row, saturation) = slider(&gettext("Saturation"), -100.0, 100.0, 1.0, 0.0);
    let (gamma_row, gamma) = slider(&gettext("Gamma"), 0.1, 3.0, 0.01, 1.0);
    gamma.scale.set_digits(2);
    for row in [&brightness_row, &contrast_row, &saturation_row, &gamma_row] {
        adjust.append(row);
    }
    let reset_all = gtk::Button::with_label(&gettext("Reset adjustments"));
    adjust.append(&reset_all);

    let size = section(&gettext("Size"));
    let width = size_spin(&gettext("Width (px)"));
    let height = size_spin(&gettext("Height (px)"));
    let lock = gtk::ToggleButton::builder()
        .icon_name("changes-prevent-symbolic")
        .active(true)
        .tooltip_text(gettext("Keep aspect ratio"))
        .build();
    lock.add_css_class("flat");
    lock.update_property(&[gtk::accessible::Property::Label(&gettext("Keep aspect ratio"))]);
    let dims = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    dims.append(&width);
    dims.append(&lock);
    dims.append(&height);
    size.append(&dims);
    let percent = gtk::SpinButton::with_range(1.0, 1000.0, 1.0);
    percent.set_numeric(true);
    percent.set_value(100.0);
    percent.set_tooltip_text(Some(&gettext("Scale (%)")));
    percent.update_property(&[gtk::accessible::Property::Label(&gettext("Scale (%)"))]);
    let percent_label = gtk::Label::builder().label("%").build();
    let resize_apply = gtk::Button::with_label(&gettext("Apply"));
    resize_apply.add_css_class("suggested-action");
    resize_apply.set_hexpand(true);
    let scale_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    scale_row.append(&percent);
    scale_row.append(&percent_label);
    scale_row.append(&resize_apply);
    size.append(&scale_row);

    let tools = section(&gettext("Tools"));
    let remove_bg = gtk::Button::with_label(&gettext("Remove background (AI)"));
    tools.append(&remove_bg);
    let denoise = gtk::Button::with_label(&gettext("Remove noise (AI)"));
    tools.append(&denoise);
    let factor_names: Vec<&str> = UPSCALE_FACTORS.iter().map(|(name, _)| *name).collect();
    let factor = gtk::DropDown::builder().model(&translated_strings(&factor_names)).build();
    factor.set_tooltip_text(Some(&gettext("Factor")));
    let upscale = gtk::Button::with_label(&gettext("Upscale"));
    upscale.set_hexpand(true);
    let upscale_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    upscale_row.append(&upscale);
    upscale_row.append(&factor);
    upscale_row.append(&name_drop_down(&factor, &gettext("Factor")));
    tools.append(&upscale_row);
    let ai_note = gtk::Label::builder().wrap(true).xalign(0.0).visible(false).build();
    ai_note.add_css_class("dim-label");
    ai_note.add_css_class("caption");
    tools.append(&ai_note);
    let ai_install = install_button();
    ai_install.set_halign(gtk::Align::Start);
    tools.append(&ai_install);
    let tool_progress = gtk::ProgressBar::builder().show_text(true).hexpand(true).build();
    let tool_cancel = gtk::Button::from_icon_name("process-stop-symbolic");
    tool_cancel.set_tooltip_text(Some(&gettext("Cancel")));
    tool_cancel.update_property(&[gtk::accessible::Property::Label(&gettext("Cancel"))]);
    tool_cancel.add_css_class("flat");
    let tool_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    tool_box.set_visible(false);
    tool_box.append(&tool_progress);
    tool_box.append(&tool_cancel);
    tools.append(&tool_box);
    let tool_status = gtk::Label::builder().wrap(true).xalign(0.0).visible(false).build();
    tool_status.add_css_class("caption");
    tools.append(&tool_status);

    let save = section(&gettext("Save"));
    let save_button = gtk::Button::builder()
        .label(gettext("Save"))
        .tooltip_text(gettext("Save changes (Ctrl+S)"))
        .action_name("win.save-edits")
        .build();
    save_button.add_css_class("suggested-action");
    let save_as = gtk::Button::with_label(&gettext("Save as…"));
    let save_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    save_buttons.set_homogeneous(true);
    save_buttons.append(&save_button);
    save_buttons.append(&save_as);
    save.append(&save_buttons);
    let quality_names: Vec<&str> = SAVE_QUALITIES.iter().map(|(_, name)| *name).collect();
    let quality = gtk::DropDown::builder().model(&translated_strings(&quality_names)).build();
    quality.set_selected(1);
    quality.set_tooltip_text(Some(&gettext("Quality for Save as")));
    save.append(&quality);
    save.append(&name_drop_down(&quality, &gettext("Quality for Save as")));

    content.append(&head);
    content.append(&original);
    content.append(&transform);
    content.append(&adjust);
    content.append(&size);
    content.append(&tools);
    content.append(&save);

    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .propagate_natural_height(true)
        .child(&content)
        .build();
    crate::gui::scroll_on_wheel(&scroll, gtk::Orientation::Vertical);
    let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    frame.add_css_class("osd");
    frame.add_css_class("edit-panel");
    frame.set_overflow(gtk::Overflow::Hidden);
    frame.set_width_request(PANEL_WIDTH);
    frame.append(&scroll);
    let revealer = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::SlideLeft)
        .transition_duration(200)
        .reveal_child(false)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Fill)
        .margin_top(PANEL_MARGIN)
        .margin_bottom(PANEL_MARGIN)
        .margin_end(PANEL_MARGIN)
        .child(&frame)
        .build();
    let grid = gtk::DrawingArea::builder()
        .hexpand(true)
        .vexpand(true)
        .visible(false)
        .can_target(false)
        .build();
    EditPanelUi {
        revealer,
        grid,
        content,
        original,
        straighten,
        sliders: [brightness, contrast, saturation, gamma],
        reset_all,
        width,
        height,
        lock,
        percent,
        resize_apply,
        remove_bg,
        denoise,
        upscale,
        factor,
        ai_note,
        ai_install,
        tool_box,
        tool_progress,
        tool_cancel,
        tool_status,
        save_as,
        quality,
        syncing: Rc::new(Cell::new(false)),
    }
}

impl EditPanelUi {
    fn values(&self) -> AdjustValues {
        let [b, c, s, g] = &self.sliders;
        AdjustValues {
            brightness: b.scale.value().round() as i32,
            contrast: c.scale.value().round() as i32,
            saturation: s.scale.value().round() as i32,
            gamma_pct: (g.scale.value() * 100.0).round().max(1.0) as u32,
        }
    }

    fn straighten_tenths(&self) -> i32 {
        (self.straighten.scale.value() * 10.0).round() as i32
    }

    fn show_values(&self, values: AdjustValues, tenths: i32) {
        let [b, c, s, g] = &self.sliders;
        b.value.set_text(&signed(values.brightness));
        c.value.set_text(&signed(values.contrast));
        s.value.set_text(&signed(values.saturation));
        g.value.set_text(&format!("{:.2}", f64::from(values.gamma_pct) / 100.0));
        let neutral = AdjustValues::NEUTRAL;
        b.reset.set_sensitive(values.brightness != neutral.brightness);
        c.reset.set_sensitive(values.contrast != neutral.contrast);
        s.reset.set_sensitive(values.saturation != neutral.saturation);
        g.reset.set_sensitive(values.gamma_pct != neutral.gamma_pct);
        self.straighten.value.set_text(&degrees_label(tenths));
        self.straighten.reset.set_sensitive(tenths != 0);
        self.sync_reset_all();
    }

    /// Reset adjustments works only on sliders away from neutral that the
    /// panel lets the user move.
    fn sync_reset_all(&self) {
        let usable = self.sliders[0].scale.is_sensitive();
        self.reset_all.set_sensitive(usable && self.values() != AdjustValues::NEUTRAL);
    }

    /// Apply resizes only to a size other than the image's own.
    fn sync_resize_apply(&self, natural: (u32, u32)) {
        let size = (self.width.value() as u32, self.height.value() as u32);
        self.resize_apply.set_sensitive(self.width.is_sensitive() && size != natural);
    }

    /// Move the sliders without treating it as user input.
    fn set_values(&self, values: AdjustValues, tenths: i32) {
        self.syncing.set(true);
        let [b, c, s, g] = &self.sliders;
        b.scale.set_value(f64::from(values.brightness));
        c.scale.set_value(f64::from(values.contrast));
        s.scale.set_value(f64::from(values.saturation));
        g.scale.set_value(f64::from(values.gamma_pct) / 100.0);
        self.straighten.scale.set_value(f64::from(tenths) / 10.0);
        self.syncing.set(false);
        self.show_values(values, tenths);
    }

    fn set_size(&self, size: (u32, u32)) {
        self.syncing.set(true);
        self.width.set_value(f64::from(size.0));
        self.height.set_value(f64::from(size.1));
        self.percent.set_value(100.0);
        self.syncing.set(false);
    }

    fn quality(&self) -> SaveQuality {
        SAVE_QUALITIES.get(self.quality.selected() as usize).map_or(SaveQuality::Balanced, |q| q.0)
    }

    fn upscale_factor(&self) -> u8 {
        UPSCALE_FACTORS.get(self.factor.selected() as usize).map_or(2, |(_, factor)| *factor)
    }
}

/// Widgets the panel needs without keeping the state borrowed.
#[derive(Clone)]
struct Handles {
    content: gtk::Box,
    original: gtk::ToggleButton,
    scales: [gtk::Scale; 5],
    width: gtk::SpinButton,
    height: gtk::SpinButton,
    lock: gtk::ToggleButton,
    percent: gtk::SpinButton,
    save_as: gtk::Button,
    quality: gtk::DropDown,
    factor: gtk::DropDown,
    resize_apply: gtk::Button,
    remove_bg: gtk::Button,
    denoise: gtk::Button,
    upscale: gtk::Button,
    ai_note: gtk::Label,
    ai_install: gtk::Button,
    tool_cancel: gtk::Button,
    grid: gtk::DrawingArea,
    tool_box: gtk::Box,
    tool_progress: gtk::ProgressBar,
    tool_status: gtk::Label,
}

fn handles(s: &ViewerState) -> Handles {
    let ui = &s.edit_ui;
    let [b, c, sat, g] = &ui.sliders;
    Handles {
        content: ui.content.clone(),
        original: ui.original.clone(),
        scales: [
            b.scale.clone(),
            c.scale.clone(),
            sat.scale.clone(),
            g.scale.clone(),
            ui.straighten.scale.clone(),
        ],
        width: ui.width.clone(),
        height: ui.height.clone(),
        lock: ui.lock.clone(),
        percent: ui.percent.clone(),
        save_as: ui.save_as.clone(),
        quality: ui.quality.clone(),
        factor: ui.factor.clone(),
        resize_apply: ui.resize_apply.clone(),
        remove_bg: ui.remove_bg.clone(),
        denoise: ui.denoise.clone(),
        upscale: ui.upscale.clone(),
        ai_note: ui.ai_note.clone(),
        ai_install: ui.ai_install.clone(),
        tool_cancel: ui.tool_cancel.clone(),
        grid: ui.grid.clone(),
        tool_box: ui.tool_box.clone(),
        tool_progress: ui.tool_progress.clone(),
        tool_status: ui.tool_status.clone(),
    }
}

pub(in crate::gui) fn is_open(state: &Rc<RefCell<ViewerState>>) -> bool {
    state.borrow().edit.open
}

/// What a panel button does.
type Run = fn(&Rc<RefCell<ViewerState>>);

/// Wire the panel widgets and the `win.edit-panel` toggle.
pub(in crate::gui) fn connect(state: &Rc<RefCell<ViewerState>>, window: &adw::ApplicationWindow) {
    let has_files = !state.borrow().files.is_empty();
    let action = gio::SimpleAction::new_stateful("edit-panel", None, &false.to_variant());
    action.set_enabled(has_files);
    {
        let weak = Rc::downgrade(state);
        action.connect_change_state(move |action, value| {
            let Some(open) = value.and_then(|v| v.get::<bool>()) else { return };
            action.set_state(&open.to_variant());
            if let Some(state) = weak.upgrade() {
                set_open(&state, open);
            }
        });
    }
    window.add_action(&action);

    let ui = handles(&state.borrow());
    let syncing = state.borrow().edit_ui.syncing.clone();

    // Sliders: preview on every change, commit when the gesture ends.
    for (index, scale) in ui.scales.iter().enumerate() {
        let kind = if index == 4 { edits::Slider::Straighten } else { edits::Slider::Adjust };
        let weak = Rc::downgrade(state);
        let syncing = syncing.clone();
        scale.connect_value_changed(move |_| {
            if syncing.get() {
                return;
            }
            if let Some(state) = weak.upgrade() {
                slider_moved(&state, kind);
            }
        });
        // A legacy controller sees press and release even after the
        // slider's own drag gesture claims the pointer.
        let pointer = gtk::EventControllerLegacy::new();
        pointer.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(state);
        pointer.connect_event(move |_, event| {
            let Some(state) = weak.upgrade() else { return glib::Propagation::Proceed };
            match event.event_type() {
                gdk::EventType::ButtonPress | gdk::EventType::TouchBegin => {
                    if let Ok(mut s) = state.try_borrow_mut() {
                        s.edit.dragging = true;
                    }
                }
                gdk::EventType::ButtonRelease
                | gdk::EventType::TouchEnd
                | gdk::EventType::TouchCancel => {
                    let was =
                        state.try_borrow_mut().map(|mut s| std::mem::take(&mut s.edit.dragging));
                    if matches!(was, Ok(true)) {
                        // After GTK applied the release to the slider.
                        let weak = Rc::downgrade(&state);
                        glib::idle_add_local_once(move || {
                            if let Some(state) = weak.upgrade() {
                                flush_commit(&state);
                            }
                        });
                    }
                }
                _ => {}
            }
            glib::Propagation::Proceed
        });
        scale.add_controller(pointer);
    }
    // A reset turns itself insensitive, which drops keyboard focus: hand it
    // to the slider it reset (the first one for "Reset adjustments").
    let resets: Vec<(gtk::Button, Option<usize>, gtk::Scale)> = {
        let s = state.borrow();
        let sliders = &s.edit_ui.sliders;
        let mut resets: Vec<_> = sliders
            .iter()
            .enumerate()
            .map(|(i, slider)| (slider.reset.clone(), Some(i), slider.scale.clone()))
            .collect();
        resets.push((s.edit_ui.reset_all.clone(), None, sliders[0].scale.clone()));
        resets
    };
    for (button, index, scale) in resets {
        let weak = Rc::downgrade(state);
        button.connect_clicked(move |button| {
            let Some(state) = weak.upgrade() else { return };
            let had_focus = button.has_focus();
            reset_adjust(&state, index);
            if had_focus && !button.is_sensitive() {
                scale.grab_focus();
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        let (reset, scale) = {
            let s = state.borrow();
            (s.edit_ui.straighten.reset.clone(), s.edit_ui.straighten.scale.clone())
        };
        reset.connect_clicked(move |button| {
            let Some(state) = weak.upgrade() else { return };
            let had_focus = button.has_focus();
            reset_straighten(&state);
            if had_focus && !button.is_sensitive() {
                scale.grab_focus();
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        ui.grid.set_draw_func(move |area, cr, width, height| {
            let Some(state) = weak.upgrade() else { return };
            let Ok(s) = state.try_borrow() else { return };
            draw_grid(&s, area, cr, f64::from(width), f64::from(height));
        });
    }

    // Size fields: Apply follows whether the size differs from the image.
    for spin in [ui.width.clone(), ui.height.clone()] {
        let weak = Rc::downgrade(state);
        spin.connect_value_changed(move |_| {
            if let Some(Ok(s)) = weak.upgrade().as_ref().map(|state| state.try_borrow()) {
                s.edit_ui.sync_resize_apply(s.natural);
            }
        });
    }
    // Size fields: the lock keeps the proportion of the current image.
    for width_changed in [true, false] {
        let spin = if width_changed { ui.width.clone() } else { ui.height.clone() };
        let weak = Rc::downgrade(state);
        let syncing = syncing.clone();
        spin.connect_value_changed(move |spin| {
            if syncing.get() {
                return;
            }
            let Some(state) = weak.upgrade() else { return };
            let Ok(s) = state.try_borrow() else { return };
            let ui = &s.edit_ui;
            if !ui.lock.is_active() {
                return;
            }
            let other = edits::locked_side(spin.value() as u32, s.natural, width_changed);
            let target = if width_changed { ui.height.clone() } else { ui.width.clone() };
            drop(s);
            syncing.set(true);
            target.set_value(f64::from(other));
            syncing.set(false);
        });
    }
    {
        let weak = Rc::downgrade(state);
        let percent = state.borrow().edit_ui.percent.clone();
        percent.connect_value_changed(move |percent| {
            if syncing.get() {
                return;
            }
            let Some(state) = weak.upgrade() else { return };
            let Ok(s) = state.try_borrow() else { return };
            let (w, h) = edits::percent_size(s.natural, percent.value());
            let (width, height) = (s.edit_ui.width.clone(), s.edit_ui.height.clone());
            drop(s);
            syncing.set(true);
            width.set_value(f64::from(w));
            height.set_value(f64::from(h));
            syncing.set(false);
        });
    }
    {
        let weak = Rc::downgrade(state);
        let lock = state.borrow().edit_ui.lock.clone();
        lock.connect_toggled(move |lock| {
            lock.set_icon_name(if lock.is_active() {
                "changes-prevent-symbolic"
            } else {
                "changes-allow-symbolic"
            });
            // Locking again snaps the height back to the proportion.
            let Some(state) = weak.upgrade() else { return };
            if lock.is_active() {
                let Ok(s) = state.try_borrow() else { return };
                let height = edits::locked_side(s.edit_ui.width.value() as u32, s.natural, true);
                let target = s.edit_ui.height.clone();
                let syncing = s.edit_ui.syncing.clone();
                drop(s);
                syncing.set(true);
                target.set_value(f64::from(height));
                syncing.set(false);
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        connect_install(
            &ui.ai_install,
            || missing_packages(&AI_MODELS),
            move |_| {
                let Some(state) = weak.upgrade() else { return };
                state.borrow_mut().edit.ai = None;
                sync_sensitivity(&state);
            },
        );
    }
    let buttons: [(gtk::Button, Run); 6] = [
        (ui.resize_apply.clone(), apply_resize),
        (ui.save_as.clone(), choose_save_as),
        (ui.remove_bg.clone(), |state| run_tool(state, EditOp::RemoveBackground)),
        (ui.denoise.clone(), |state| run_tool(state, EditOp::Denoise)),
        (ui.upscale.clone(), |state| {
            let factor = state.borrow().edit_ui.upscale_factor();
            // Recorded with the edit, so saving later uses the same engine.
            let ai =
                bigimage_ai::upscale::Method::auto() == bigimage_ai::upscale::Method::RealEsrgan;
            run_tool(state, EditOp::Upscale { factor, ai });
        }),
        (ui.tool_cancel.clone(), cancel_tool),
    ];
    for (button, run) in buttons {
        let weak = Rc::downgrade(state);
        button.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                run(&state);
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        ui.original.connect_toggled(move |button| {
            if let Some(state) = weak.upgrade() {
                show_original(&state, Source::Button, button.is_active());
            }
        });
    }

    // `\` shows the original only while held.
    let keys = gtk::EventControllerKey::new();
    {
        let weak = Rc::downgrade(state);
        keys.connect_key_released(move |_, key, _, _| {
            if key == gdk::Key::backslash
                && let Some(state) = weak.upgrade()
            {
                show_original(&state, Source::Key, false);
            }
        });
    }
    window.add_controller(keys);

    // The reserved width depends on the window width.
    for property in ["default-width", "maximized", "fullscreened"] {
        let weak = Rc::downgrade(state);
        window.connect_notify_local(Some(property), move |_, _| {
            if let Some(state) = weak.upgrade() {
                // After GTK allocated the new size.
                glib::idle_add_local_once(move || apply_reserved_space(&state));
            }
        });
    }
}

/// Open or close the panel. Use the `win.edit-panel` action so the
/// header button follows; this only moves the widgets.
fn set_open(state: &Rc<RefCell<ViewerState>>, open: bool) {
    {
        let mut s = state.borrow_mut();
        if s.edit.open == open {
            return;
        }
        s.edit.open = open;
        // A weights package may have been installed since the last look.
        if open {
            s.edit.ai = None;
        }
    }
    if !open {
        flush_commit(state);
        hide_original(state);
        // Give the AI models' memory (and GPU) back; unloading waits for a
        // run in progress, so it stays off the main loop.
        std::thread::spawn(bigimage_ai::unload_all);
    }
    refresh(state);
    sync_sensitivity(state);
    reveal(state);
}

/// Toggle through the action, as the header button and `E` do.
pub(in crate::gui) fn toggle(state: &Rc<RefCell<ViewerState>>) {
    let window = state.borrow().window();
    if let Some(action) = window.lookup_action("edit-panel")
        && action.is_enabled()
    {
        let open = action.state().and_then(|v| v.get::<bool>()).unwrap_or(false);
        action.change_state(&(!open).to_variant());
    }
}

/// Close the panel (Esc).
pub(in crate::gui) fn close(state: &Rc<RefCell<ViewerState>>) {
    let window = state.borrow().window();
    if let Some(action) = window.lookup_action("edit-panel") {
        action.change_state(&false.to_variant());
    }
}

/// Hide the panel while the crop mode owns the picture, and bring it
/// back afterwards.
pub(in crate::gui) fn suspend(state: &Rc<RefCell<ViewerState>>, suspended: bool) {
    {
        let mut s = state.borrow_mut();
        if s.edit.suspended == suspended {
            return;
        }
        s.edit.suspended = suspended;
    }
    if suspended {
        flush_commit(state);
    }
    reveal(state);
}

fn reveal(state: &Rc<RefCell<ViewerState>>) {
    let (revealer, shown) = {
        let s = state.borrow();
        (s.edit_ui.revealer.clone(), s.edit.open && !s.edit.suspended)
    };
    if shown {
        revealer.set_visible(true);
    }
    revealer.set_reveal_child(shown);
    apply_reserved_space(state);
}

/// Keep the picture, OSD, histogram and film strip clear of the panel,
/// unless the window is too narrow for both.
fn apply_reserved_space(state: &Rc<RefCell<ViewerState>>) {
    let Ok(s) = state.try_borrow() else { return };
    let Some(window) = s.window_weak.upgrade() else { return };
    let shown = s.edit.open && !s.edit.suspended;
    let reserve = if shown && window.width() >= OVERLAY_BELOW_WIDTH {
        // The panel may be wider than requested when a translation is long.
        let width = s
            .edit_ui
            .revealer
            .child()
            .map_or(PANEL_WIDTH, |panel| panel.measure(gtk::Orientation::Horizontal, -1).1);
        width.max(PANEL_WIDTH) + 2 * PANEL_MARGIN
    } else {
        0
    };
    let widgets = (
        s.stack.clone(),
        s.osd_revealer.clone(),
        s.loading_spinner.clone(),
        s.heavy_render.clone(),
        s.strip_revealer.clone(),
        s.histogram_area.clone(),
        s.edit_ui.grid.clone(),
    );
    drop(s);
    let (stack, osd, spinner, heavy, strip, histogram, grid) = widgets;
    if stack.margin_end() == reserve {
        return;
    }
    stack.set_margin_end(reserve);
    grid.set_margin_end(reserve);
    osd.set_margin_end(reserve);
    spinner.set_margin_end(reserve);
    heavy.set_margin_end(reserve);
    strip.set_margin_end(12 + reserve);
    histogram.set_margin_end(12 + reserve);
}

/// Width the panel takes from the picture right now (0 when it floats).
#[cfg(test)]
pub(in crate::gui) fn reserved_width(s: &ViewerState) -> i32 {
    s.stack.margin_end()
}

/// Enable the controls that work right now. Transform and save buttons
/// follow their actions; the rest is driven from here.
pub(in crate::gui) fn sync_sensitivity(state: &Rc<RefCell<ViewerState>>) {
    let Ok(s) = state.try_borrow() else { return };
    let usable = !s.saving && !s.files.is_empty() && s.texture.is_some() && !s.edit.busy();
    let saving = s.saving;
    let ui = handles(&s);
    let cached = s.edit.ai.clone();
    drop(s);
    let ai = cached.unwrap_or_else(|| {
        let ai = AiTools::probe();
        if let Ok(mut s) = state.try_borrow_mut() {
            s.edit.ai = Some(ai.clone());
        }
        ai
    });
    for scale in &ui.scales {
        scale.set_sensitive(usable);
    }
    for widget in [
        ui.width.upcast_ref::<gtk::Widget>(),
        ui.height.upcast_ref(),
        ui.lock.upcast_ref(),
        ui.percent.upcast_ref(),
        ui.save_as.upcast_ref(),
        ui.quality.upcast_ref(),
        ui.original.upcast_ref(),
        ui.upscale.upcast_ref(),
        ui.factor.upcast_ref(),
    ] {
        widget.set_sensitive(usable);
    }
    sync_ai_tools(&ui, usable, ai);
    ui.content.set_sensitive(!saving);
    if let Ok(s) = state.try_borrow() {
        s.edit_ui.sync_reset_all();
        s.edit_ui.sync_resize_apply(s.natural);
    }
}

/// Availability of the AI tools' weights.
#[derive(Clone)]
struct AiTools {
    remove_bg: Option<String>,
    denoise: Option<String>,
    upscale_ready: bool,
    note: Option<String>,
    /// Packages the Install button offers.
    missing: Vec<&'static str>,
}

impl AiTools {
    fn probe() -> Self {
        Self {
            remove_bg: model_unavailable(&bigimage_ai::background::MODEL),
            denoise: model_unavailable(&bigimage_ai::denoise::MODEL),
            upscale_ready: bigimage_ai::upscale::availability().is_ready(),
            note: ai_note_text(),
            missing: missing_packages(&AI_MODELS),
        }
    }
}

/// Sensitivity, tooltips and the install note of the AI tools.
fn sync_ai_tools(ui: &Handles, usable: bool, ai: AiTools) {
    let AiTools { remove_bg, denoise, upscale_ready, note, missing } = ai;
    ui.remove_bg.set_sensitive(usable && remove_bg.is_none());
    ui.denoise.set_sensitive(usable && denoise.is_none());
    ui.remove_bg.set_tooltip_text(Some(&remove_bg.unwrap_or_else(|| {
        tool_tooltip(
            gettext("Cuts out the main subject with BiRefNet-lite, on your computer"),
            bigimage_ai::background::device(),
        )
    })));
    ui.denoise.set_tooltip_text(Some(&denoise.unwrap_or_else(|| {
        tool_tooltip(
            gettext("Cleans up noise and compression artifacts with SCUNet, on your computer"),
            bigimage_ai::denoise::device(),
        )
    })));
    let upscale = if upscale_ready {
        tool_tooltip(gettext("Real-ESRGAN (AI), on your computer"), bigimage_ai::upscale::device())
    } else {
        gettext("Lanczos3 (no AI)")
    };
    ui.upscale.set_tooltip_text(Some(&upscale));
    ui.ai_note.set_visible(note.is_some());
    ui.ai_note.set_text(note.as_deref().unwrap_or(""));
    show_install_button(&ui.ai_install, &missing);
}

/// Bring the controls in line with the current file and edits: after
/// Undo/Redo, navigation, a save or a new frame. Slider values the user
/// is still moving are left alone.
pub(in crate::gui) fn refresh(state: &Rc<RefCell<ViewerState>>) {
    let Ok(mut s) = state.try_borrow_mut() else { return };
    let Some(path) = s.files.get(s.idx).cloned() else { return };
    let key = (path.clone(), s.pending_ops.clone());
    let edits_changed = s.edit.synced.as_ref() != Some(&key);
    let gesture = s.edit.dragging || s.edit.commit_pending;
    let mut reset = false;
    if edits_changed && !gesture {
        s.edit.adjust = edits::trailing_adjust(&s.pending_ops);
        s.edit.straighten = edits::trailing_straighten(&s.pending_ops);
        s.edit.synced = Some(key);
        reset = true;
    }
    if s.edit.original.as_ref().is_some_and(|o| o.path != path) {
        s.edit.original = None;
    }
    if s.edit.base.as_ref().is_some_and(|b| b.path != path) {
        s.edit.base = None;
    }
    // The real frame replaces the preview once it shows the slider values.
    let mut repaint = false;
    if s.edit.preview.is_some() && settled(&s) {
        s.edit.preview = None;
        repaint = true;
    }
    let natural = (s.natural != s.edit.synced_natural && s.current_ready).then_some(s.natural);
    if let Some(natural) = natural {
        s.edit.synced_natural = natural;
    }
    if repaint {
        zoom::apply_zoom(&s);
    }
    let (values, tenths) = (s.edit.adjust, s.edit.straighten);
    drop(s);
    {
        let s = state.borrow();
        if reset {
            s.edit_ui.set_values(values, tenths);
        } else {
            s.edit_ui.show_values(values, tenths);
        }
        if let Some(natural) = natural {
            s.edit_ui.set_size(natural);
        }
    }
    update_grid(state);
}

/// No gesture is pending and the frame on screen shows the slider values.
fn settled(s: &ViewerState) -> bool {
    !s.edit.dragging
        && !s.edit.commit_pending
        && s.current_ready
        && s.edit.adjust == edits::trailing_adjust(&s.pending_ops)
        && s.edit.straighten == edits::trailing_straighten(&s.pending_ops)
}

/// The texture to paint instead of the edited image, with the natural
/// size it stands for: the original while "Ver original" is on, or the
/// slider preview.
pub(in crate::gui) fn display_override(s: &ViewerState) -> Option<(gdk::Texture, (u32, u32))> {
    let current = s.files.get(s.idx)?;
    if (s.edit.original_button || s.edit.original_key)
        && let Some(original) = s.edit.original.as_ref().filter(|o| &o.path == current)
    {
        return Some((original.texture.clone(), original.natural));
    }
    s.edit.preview.clone()
}

fn slider_moved(state: &Rc<RefCell<ViewerState>>, kind: edits::Slider) {
    // Moving another slider finishes the previous gesture first.
    let other_pending = state
        .try_borrow()
        .is_ok_and(|s| s.edit.commit_pending && s.edit.active.is_some_and(|a| a != kind));
    if other_pending {
        flush_commit(state);
    }
    {
        let Ok(mut s) = state.try_borrow_mut() else { return };
        if s.saving || s.files.is_empty() || s.edit.busy() {
            return;
        }
        match kind {
            edits::Slider::Adjust => s.edit.adjust = s.edit_ui.values(),
            edits::Slider::Straighten => s.edit.straighten = s.edit_ui.straighten_tenths(),
        }
        s.edit.active = Some(kind);
    }
    {
        let s = state.borrow();
        s.edit_ui.show_values(s.edit.adjust, s.edit.straighten);
    }
    schedule_preview(state);
    schedule_commit(state);
}

fn reset_adjust(state: &Rc<RefCell<ViewerState>>, index: Option<usize>) {
    flush_other(state, edits::Slider::Adjust);
    let (values, tenths) = {
        let s = state.borrow();
        let mut values = s.edit.adjust;
        let neutral = AdjustValues::NEUTRAL;
        match index {
            Some(0) => values.brightness = neutral.brightness,
            Some(1) => values.contrast = neutral.contrast,
            Some(2) => values.saturation = neutral.saturation,
            Some(_) => values.gamma_pct = neutral.gamma_pct,
            None => values = neutral,
        }
        (values, s.edit.straighten)
    };
    state.borrow().edit_ui.set_values(values, tenths);
    {
        let mut s = state.borrow_mut();
        s.edit.adjust = values;
        s.edit.active = Some(edits::Slider::Adjust);
        s.edit.commit_pending = true;
    }
    schedule_preview(state);
    flush_commit(state);
}

fn reset_straighten(state: &Rc<RefCell<ViewerState>>) {
    flush_other(state, edits::Slider::Straighten);
    let values = state.borrow().edit.adjust;
    state.borrow().edit_ui.set_values(values, 0);
    {
        let mut s = state.borrow_mut();
        s.edit.straighten = 0;
        s.edit.active = Some(edits::Slider::Straighten);
        s.edit.commit_pending = true;
    }
    schedule_preview(state);
    flush_commit(state);
}

/// Commit a pending gesture of the other slider before this one starts.
fn flush_other(state: &Rc<RefCell<ViewerState>>, kind: edits::Slider) {
    let other = state.borrow().edit.active.is_some_and(|active| active != kind);
    if other {
        flush_commit(state);
    }
}

fn schedule_commit(state: &Rc<RefCell<ViewerState>>) {
    let dragging = {
        let mut s = state.borrow_mut();
        s.edit.commit_pending = true;
        if let Some(id) = s.edit.commit_source.take() {
            id.remove();
        }
        s.edit.dragging
    };
    // A pointer drag commits on release instead.
    if dragging {
        return;
    }
    let weak = Rc::downgrade(state);
    let id = glib::timeout_add_local_once(Duration::from_millis(COMMIT_IDLE_MS), move || {
        if let Some(state) = weak.upgrade() {
            state.borrow_mut().edit.commit_source = None;
            if !state.borrow().edit.dragging {
                flush_commit(&state);
            }
        }
    });
    state.borrow_mut().edit.commit_source = Some(id);
}

/// Commit a slider gesture still waiting for its idle time or release.
/// Called before anything else changes the edit history, so the gesture
/// is never lost.
pub(in crate::gui) fn flush_commit(state: &Rc<RefCell<ViewerState>>) {
    let pending = {
        let Ok(mut s) = state.try_borrow_mut() else { return };
        s.edit.dragging = false;
        if let Some(id) = s.edit.commit_source.take() {
            id.remove();
        }
        std::mem::take(&mut s.edit.commit_pending)
    };
    if pending {
        commit(state);
    }
}

fn commit(state: &Rc<RefCell<ViewerState>>) {
    let op = {
        let s = state.borrow();
        match s.edit.active {
            Some(edits::Slider::Adjust) => edits::adjust_commit(&s.pending_ops, s.edit.adjust),
            Some(edits::Slider::Straighten) => {
                edits::straighten_commit(&s.pending_ops, s.edit.straighten)
            }
            None => None,
        }
    };
    match op {
        Some(op) => apply_edit(state, op),
        // Back where it started: drop the preview.
        None => {
            {
                let mut s = state.borrow_mut();
                if s.edit.preview.take().is_some() {
                    zoom::apply_zoom(&s);
                }
            }
            update_grid(state);
        }
    }
}

fn schedule_preview(state: &Rc<RefCell<ViewerState>>) {
    {
        let mut s = state.borrow_mut();
        if s.edit.preview_scheduled {
            return;
        }
        s.edit.preview_scheduled = true;
    }
    let weak = Rc::downgrade(state);
    glib::idle_add_local_once(move || {
        if let Some(state) = weak.upgrade() {
            state.borrow_mut().edit.preview_scheduled = false;
            render_preview(&state);
        }
    });
}

fn render_preview(state: &Rc<RefCell<ViewerState>>) {
    let kind = {
        let mut s = state.borrow_mut();
        // The full-resolution frame may already show these values.
        if settled(&s) {
            if s.edit.preview.take().is_some() {
                zoom::apply_zoom(&s);
            }
            None
        } else {
            s.edit.active
        }
    };
    let preview = kind.and_then(|kind| {
        let base = preview_base(state, kind)?;
        let s = state.borrow();
        let source = image::DynamicImage::ImageRgba8((*base.image).clone());
        Some(match kind {
            edits::Slider::Adjust => {
                (bigimage_core::adjust::apply_to(source, s.edit.adjust.core()), base.natural)
            }
            edits::Slider::Straighten => {
                let degrees = f64::from(s.edit.straighten) / 10.0;
                let (w, h) = base.natural;
                let natural = bigimage_core::rotate::straightened_size(w, h, degrees);
                match bigimage_core::rotate::straighten(&source, degrees) {
                    Ok(straightened) => (straightened, natural),
                    Err(error) => {
                        tracing::warn!(%error, "straighten preview refused");
                        return None;
                    }
                }
            }
        })
    });
    if let Some((image, natural)) = preview {
        let rgba = image.into_rgba8();
        let (w, h) = rgba.dimensions();
        let texture = texture_from_rgba(rgba.into_raw(), w, h);
        let mut s = state.borrow_mut();
        s.edit.preview = Some((texture, natural));
        zoom::apply_zoom(&s);
    }
    update_grid(state);
}

/// Show the alignment grid while a straighten preview is on screen.
fn update_grid(state: &Rc<RefCell<ViewerState>>) {
    let Ok(s) = state.try_borrow() else { return };
    let show = s.edit.preview.is_some() && s.edit.active == Some(edits::Slider::Straighten);
    let grid = s.edit_ui.grid.clone();
    drop(s);
    if grid.is_visible() != show {
        grid.set_visible(show);
    }
    grid.queue_draw();
}

/// Thirds in white and finer lines in faint white, over the picture only.
fn draw_grid(s: &ViewerState, area: &gtk::DrawingArea, cr: &gtk::cairo::Context, w: f64, h: f64) {
    let Some((_, natural)) = s.edit.preview.as_ref() else { return };
    let bounds = s
        .picture
        .compute_bounds(area)
        .map(|b| (f64::from(b.x()), f64::from(b.y()), f64::from(b.width()), f64::from(b.height())))
        .unwrap_or((0.0, 0.0, w, h));
    let fit = super::crop::scale_down_fit(bounds, *natural);
    let (x, y) = (fit.ox, fit.oy);
    let (gw, gh) = (f64::from(natural.0) * fit.scale, f64::from(natural.1) * fit.scale);
    if gw <= 0.0 || gh <= 0.0 {
        return;
    }
    for (divisions, alpha) in [(9, 0.22), (3, 0.6)] {
        cr.set_source_rgba(1.0, 1.0, 1.0, alpha);
        cr.set_line_width(1.0);
        for i in 1..divisions {
            let fx = (x + gw * f64::from(i) / f64::from(divisions)).round() + 0.5;
            let fy = (y + gh * f64::from(i) / f64::from(divisions)).round() + 0.5;
            cr.move_to(fx, y);
            cr.line_to(fx, y + gh);
            cr.move_to(x, fy);
            cr.line_to(x + gw, fy);
        }
        let _ = cr.stroke();
    }
}

/// The working copy for the current edits and `kind`, or `None` while it
/// is being prepared (the preview is drawn when it arrives).
fn preview_base(state: &Rc<RefCell<ViewerState>>, kind: edits::Slider) -> Option<WorkingCopy> {
    let (path, ops, from_texture, cache) = {
        let s = state.borrow();
        let path = s.files.get(s.idx)?.clone();
        let ops = edits::base_ops(&s.pending_ops, kind);
        if let Some(base) = s.edit.base.as_ref().filter(|b| b.path == path && b.ops == ops) {
            return Some(WorkingCopy { image: base.image.clone(), natural: base.natural });
        }
        // The picture on screen already is the base when no gesture of
        // this slider is being replaced and it is up to date.
        let replaces = edits::effective_ops(&s.pending_ops) != ops;
        let from_texture = (!replaces && s.current_ready)
            .then(|| s.texture.clone().map(|texture| (texture, s.natural)))
            .flatten();
        if from_texture.is_none() && s.edit.base_job.as_ref() == Some(&(path.clone(), ops.clone()))
        {
            return None;
        }
        (path, ops, from_texture, s.loader.cache.clone())
    };
    if let Some((texture, natural)) = from_texture {
        let image = Rc::new(downscale(texture_rgba(&texture)));
        state.borrow_mut().edit.base =
            Some(PreviewBase { path, ops, image: image.clone(), natural });
        return Some(WorkingCopy { image, natural });
    }
    state.borrow_mut().edit.base_job = Some((path.clone(), ops.clone()));
    let job_path = path.clone();
    let job_ops = ops.clone();
    let job = gio::spawn_blocking(move || {
        let edited = render_cached(&job_path, &job_ops, Some(&cache)).ok()?;
        let natural = (edited.width(), edited.height());
        Some((downscale(bigimage_core::into_srgb_rgba8(edited)), natural))
    });
    let weak = Rc::downgrade(state);
    glib::MainContext::default().spawn_local(async move {
        let result = job.await.ok().flatten();
        let Some(state) = weak.upgrade() else { return };
        {
            let mut s = state.borrow_mut();
            if s.edit.base_job.as_ref() == Some(&(path.clone(), ops.clone())) {
                s.edit.base_job = None;
            }
            let still =
                s.files.get(s.idx) == Some(&path) && edits::base_ops(&s.pending_ops, kind) == ops;
            match result {
                Some((image, natural)) if still => {
                    s.edit.base = Some(PreviewBase { path, ops, image: Rc::new(image), natural });
                }
                _ => return,
            }
        }
        schedule_preview(&state);
    });
    None
}

/// RGBA pixels of a texture.
pub(in crate::gui) fn texture_rgba(texture: &gdk::Texture) -> image::RgbaImage {
    let (w, h) = (texture.width().max(0) as u32, texture.height().max(0) as u32);
    let mut downloader = gdk::TextureDownloader::new(texture);
    downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (bytes, stride) = downloader.download_bytes();
    let row = w as usize * 4;
    let mut raw = Vec::with_capacity(row * h as usize);
    for y in 0..h as usize {
        raw.extend_from_slice(&bytes[y * stride..y * stride + row]);
    }
    image::RgbaImage::from_raw(w, h, raw).unwrap_or_default()
}

fn downscale(image: image::RgbaImage) -> image::RgbaImage {
    let (w, h) = edits::preview_size(image.dimensions(), PREVIEW_MAX_PIXELS);
    if (w, h) == image.dimensions() {
        return image;
    }
    let source = image::DynamicImage::ImageRgba8(image);
    match bigimage_core::resize::apply_to(
        &source,
        ResizeMode::Exact { width: w, height: h },
        Filter::Bilinear,
    ) {
        Ok(small) => small.into_rgba8(),
        Err(_) => source.into_rgba8(),
    }
}

/// Who asked for the original: the panel toggle or the held `\` key.
#[derive(Clone, Copy)]
pub(in crate::gui) enum Source {
    Button,
    Key,
}

/// Show the edited image again, the toggle off and a held backslash
/// forgotten.
pub(in crate::gui) fn hide_original(state: &Rc<RefCell<ViewerState>>) {
    let original = state.borrow().edit_ui.original.clone();
    original.set_active(false);
    show_original(state, Source::Key, false);
}

/// Show (or stop showing) the unedited image.
pub(in crate::gui) fn show_original(state: &Rc<RefCell<ViewerState>>, source: Source, on: bool) {
    let need = {
        let Ok(mut s) = state.try_borrow_mut() else { return };
        if s.files.is_empty() {
            return;
        }
        match source {
            Source::Button => s.edit.original_button = on,
            Source::Key => s.edit.original_key = on,
        }
        let wanted = s.edit.original_button || s.edit.original_key;
        let path = s.files[s.idx].clone();
        let loaded = s.edit.original.as_ref().is_some_and(|o| o.path == path);
        if wanted && !loaded {
            // Without edits the picture on screen is the original.
            if s.pending_ops.is_empty() && s.current_ready {
                if let Some(texture) = s.texture.clone() {
                    let natural = s.natural;
                    s.edit.original = Some(Original { path: path.clone(), texture, natural });
                }
            } else if let Some(frame) = s.frame_cache.iter().find(|f| f.path == path) {
                let (texture, natural) = (frame.texture.clone(), frame.natural);
                s.edit.original = Some(Original { path: path.clone(), texture, natural });
            }
        }
        let loaded = s.edit.original.as_ref().is_some_and(|o| o.path == path);
        zoom::apply_zoom(&s);
        (wanted && !loaded && s.edit.original_job.as_ref() != Some(&path)).then_some(path)
    };
    let Some(path) = need else { return };
    state.borrow_mut().edit.original_job = Some(path.clone());
    let job_path = path.clone();
    let job = gio::spawn_blocking(move || decode_frame(&job_path, &[]));
    let weak = Rc::downgrade(state);
    glib::MainContext::default().spawn_local(async move {
        let result = job.await;
        let Some(state) = weak.upgrade() else { return };
        let mut s = state.borrow_mut();
        if s.edit.original_job.as_ref() == Some(&path) {
            s.edit.original_job = None;
        }
        if let Ok(Ok((raw, w, h, _))) = result
            && s.files.get(s.idx) == Some(&path)
        {
            let texture = texture_from_rgba(raw, w, h);
            s.edit.original = Some(Original { path, texture, natural: (w, h) });
            zoom::apply_zoom(&s);
        }
    });
}

/// Push the size fields as a resize edit.
fn apply_resize(state: &Rc<RefCell<ViewerState>>) {
    let (w, h, natural) = {
        let s = state.borrow();
        let ui = &s.edit_ui;
        (ui.width.value() as u32, ui.height.value() as u32, s.natural)
    };
    if (w, h) == natural || w == 0 || h == 0 {
        return;
    }
    // Refused here, where the size is chosen: the pipeline would keep the
    // image as is and leave an edit that does nothing.
    if !bigimage_core::within_limits(w, h, 4) {
        let message = fill(
            &gettext("{width}×{height} exceeds the processing limit"),
            &[("width", &w.to_string()), ("height", &h.to_string())],
        );
        let osd = state.borrow().osd_label.clone();
        osd.set_text(&message);
        pulse_osd(state);
        return;
    }
    apply_edit(state, EditOp::Resize { w, h });
}

/// Run an AI tool (background removal, upscale, denoise) on the edited
/// image off the GTK thread, with progress and a Cancel button, then push
/// it as an edit.
/// The result goes into the edit cache first, so the pipeline that
/// renders the new edit list finds it instead of computing it again.
pub(in crate::gui) fn run_tool(state: &Rc<RefCell<ViewerState>>, op: EditOp) {
    flush_commit(state);
    let ui = handles(&state.borrow());
    let refusal = {
        let s = state.borrow();
        if s.files.is_empty() || s.saving || s.edit.busy() || s.texture.is_none() {
            return;
        }
        match op {
            EditOp::RemoveBackground => model_unavailable(&bigimage_ai::background::MODEL),
            EditOp::Denoise => model_unavailable(&bigimage_ai::denoise::MODEL),
            EditOp::Upscale { ai: true, .. } => model_unavailable(&bigimage_ai::upscale::MODEL),
            _ => None,
        }
    };
    if let Some(message) = refusal {
        ui.tool_status.set_text(&message);
        ui.tool_status.set_visible(true);
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let (path, ops, cache) = {
        let mut s = state.borrow_mut();
        s.edit.tool = Some(ToolJob { cancel: cancel.clone() });
        (s.files[s.idx].clone(), s.pending_ops.clone(), s.loader.cache.clone())
    };
    ui.tool_status.set_visible(false);
    ui.tool_progress.set_fraction(0.0);
    ui.tool_progress.set_text(Some(&gettext("Preparing…")));
    ui.tool_box.set_visible(true);
    sync_edit_actions(state);

    let shared = Arc::new(Mutex::new(ToolProgress::Preparing));
    let wake = viewer::Wake::default();
    {
        let shared = shared.clone();
        let wake = wake.clone();
        let cancel = cancel.clone();
        let path = path.clone();
        let ops = ops.clone();
        std::thread::spawn(move || {
            // Ends the wait on the GTK side even if the worker panics.
            struct CloseOnDrop(viewer::Wake);
            impl Drop for CloseOnDrop {
                fn drop(&mut self) {
                    self.0.close();
                }
            }
            let _close = CloseOnDrop(wake.clone());
            let publish = |progress: ToolProgress| {
                *shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = progress;
                wake.notify();
            };
            let result = crate::codec::with_cancel(cancel.clone(), || {
                let modified = file_modified(&path);
                let base = render_cached(&path, &ops, Some(&cache))?;
                if cancel.load(Ordering::Acquire) {
                    return Err(String::new());
                }
                publish(ToolProgress::Running(0.0));
                let out = apply_heavy(base, op, &mut |stage| {
                    publish(match stage {
                        bigimage_ai::Stage::Loading => ToolProgress::Loading,
                        bigimage_ai::Stage::Running(share) => ToolProgress::Running(share),
                    });
                })?;
                if !cancel.load(Ordering::Acquire) {
                    let mut key = edits::effective_ops(&ops);
                    key.push(op);
                    cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(
                        &path,
                        modified,
                        key,
                        Arc::new(out),
                    );
                }
                Ok(())
            });
            publish(ToolProgress::Done(result));
        });
    }

    let weak = Rc::downgrade(state);
    glib::MainContext::default().spawn_local(async move {
        let snapshot = || shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        while wake.wait().await {
            if !cancel.load(Ordering::Acquire) {
                show_tool_progress(&ui.tool_progress, &snapshot(), op);
            }
        }
        let Some(state) = weak.upgrade() else { return };
        // Cancelled: the panel was already given back.
        if cancel.load(Ordering::Acquire) {
            return;
        }
        state.borrow_mut().edit.tool = None;
        ui.tool_box.set_visible(false);
        sync_edit_actions(&state);
        // The tooltips now name the device the model loaded on.
        sync_sensitivity(&state);
        let result = match snapshot() {
            ToolProgress::Done(result) => result,
            _ => Err(gettext("Processing ended unexpectedly. Please try again.")),
        };
        match result {
            Ok(()) => {
                let unchanged = {
                    let s = state.borrow();
                    s.files.get(s.idx) == Some(&path) && s.pending_ops == ops
                };
                if unchanged {
                    apply_edit(&state, op);
                }
            }
            Err(error) => {
                tracing::warn!(%error, ?op, "panel tool failed");
                ui.tool_status.set_text(&error);
                ui.tool_status.set_visible(true);
            }
        }
    });
}

fn show_tool_progress(bar: &gtk::ProgressBar, progress: &ToolProgress, op: EditOp) {
    match progress {
        ToolProgress::Preparing | ToolProgress::Done(_) => bar.pulse(),
        ToolProgress::Loading => {
            bar.pulse();
            bar.set_text(Some(&gettext("Loading the model…")));
        }
        ToolProgress::Running(share) => {
            // Single-step models report 0 until they finish.
            if *share > 0.0 {
                bar.set_fraction(f64::from(*share));
            } else {
                bar.pulse();
            }
            bar.set_text(Some(&match op {
                EditOp::RemoveBackground => gettext("Removing background…"),
                EditOp::Denoise => gettext("Removing noise…"),
                _ => gettext("Upscaling…"),
            }));
        }
    }
}

/// Drop the working copies and the original made from the file's previous
/// bytes, after a save replaced them.
pub(in crate::gui) fn forget_file_pixels(s: &mut ViewerState) {
    s.edit.base = None;
    s.edit.base_job = None;
    s.edit.original = None;
    s.edit.original_job = None;
}

/// Give the panel back at once; a result that still arrives is dropped.
pub(in crate::gui) fn cancel_tool(state: &Rc<RefCell<ViewerState>>) {
    let job = state.borrow_mut().edit.tool.take();
    let Some(job) = job else { return };
    job.cancel.store(true, Ordering::Release);
    let ui = handles(&state.borrow());
    ui.tool_box.set_visible(false);
    ui.tool_status.set_text(&gettext("Canceled"));
    ui.tool_status.set_visible(true);
    sync_edit_actions(state);
}

/// Ask where to save a copy of the edited image.
fn choose_save_as(state: &Rc<RefCell<ViewerState>>) {
    flush_commit(state);
    let (window, path) = {
        let s = state.borrow();
        if s.files.is_empty() || s.saving || s.edit.busy() {
            return;
        }
        (s.window(), s.files[s.idx].clone())
    };
    let stem = path.file_stem().map_or_else(|| "image".into(), |s| s.to_string_lossy());
    let extension = save_format(&path).map_or("png", |format| format.extension());
    let name = fill(&gettext("{name}-edited"), &[("name", &stem)]);
    let dialog = gtk::FileDialog::builder()
        .title(gettext("Save as"))
        .modal(true)
        .initial_name(format!("{name}.{extension}"))
        .build();
    if let Some(folder) = path.parent() {
        dialog.set_initial_folder(Some(&gio::File::for_path(folder)));
    }
    let weak = Rc::downgrade(state);
    dialog.save(Some(&window), None::<&gio::Cancellable>, move |result| {
        let (Some(state), Ok(file)) = (weak.upgrade(), result) else { return };
        if let Some(target) = file.path() {
            save_copy(&state, target);
        }
    });
}

/// Write the edited image to `target` without touching the open file.
pub(in crate::gui) fn save_copy(state: &Rc<RefCell<ViewerState>>, target: PathBuf) {
    flush_commit(state);
    let (source, ops, quality) = {
        let s = state.borrow();
        if s.files.is_empty() || s.saving || s.edit.busy() {
            return;
        }
        (s.files[s.idx].clone(), s.pending_ops.clone(), s.edit_ui.quality())
    };
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    if same(&source, &target) {
        state.borrow().osd_label.set_text(&gettext("To change the file itself, use Save."));
        pulse_osd_for(state, OSD_NOTICE_MS);
        return;
    }
    let Some(format) = save_format(&target) else {
        present_copy_failure(state, &SaveFailure::NoEncoder);
        return;
    };
    let options = save_as_options(quality);
    let spinner = {
        let mut s = state.borrow_mut();
        s.saving = true;
        s.loading_spinner.clone()
    };
    spinner.set_visible(true);
    sync_edit_actions(state);
    let worker_target = target.clone();
    let job =
        gio::spawn_blocking(move || write_copy(&source, &worker_target, &ops, format, &options));
    let weak = Rc::downgrade(state);
    glib::MainContext::default().spawn_local(async move {
        let result =
            job.await.unwrap_or_else(|_| Err(SaveFailure::Other("save worker panicked".into())));
        let Some(state) = weak.upgrade() else { return };
        let spinner = {
            let mut s = state.borrow_mut();
            s.saving = false;
            s.loading_spinner.clone()
        };
        spinner.set_visible(false);
        sync_edit_actions(&state);
        match result {
            Ok(dropped) => {
                adopt_copy(&state, &target);
                let name = crate::codec::printable_name(&target);
                let notice = metadata_loss_notice(&dropped)
                    .unwrap_or_else(|| fill(&gettext("Copy saved: {name}"), &[("name", &name)]));
                state.borrow().osd_label.set_text(&notice);
                pulse_osd_for(&state, OSD_NOTICE_MS);
            }
            Err(failure) => {
                tracing::error!(?target, ?failure, "save as failed");
                present_copy_failure(&state, &failure);
            }
        }
    });
}

/// Decode `source` for a re-save (keeping its metadata), apply `ops` and
/// publish the result atomically at `target`.
pub(in crate::gui) fn write_copy(
    source: &Path,
    target: &Path,
    ops: &[EditOp],
    format: Format,
    options: &EncodeOptions,
) -> Result<Vec<bigimage_core::MetadataLoss>, SaveFailure> {
    let (img, extras) = crate::codec::open_for_resave(source).map_err(SaveFailure::from_image)?;
    let edited = render_edits(img, ops).map_err(SaveFailure::Other)?;
    let report = bigimage_core::save_image_preserving_metadata_report(
        edited,
        target,
        format,
        options,
        OverwritePolicy::Replace,
        &extras.source,
    )
    .map_err(SaveFailure::from_core)?;
    Ok([extras.losses(), report.dropped].concat())
}

fn present_copy_failure(state: &Rc<RefCell<ViewerState>>, failure: &SaveFailure) {
    let window = state.borrow().window();
    let body = match failure {
        SaveFailure::NoEncoder => {
            gettext("BigIris cannot write this format. Use, for example, .png, .jpg or .webp.")
        }
        other => other.message(),
    };
    let alert = adw::AlertDialog::builder().heading(gettext("Could not save")).body(body).build();
    alert.add_response("close", &gettext("Close"));
    alert.present(Some(&window));
}

/// A copy saved next to the open file joins the folder list, so the
/// arrows and the film strip reach it.
fn adopt_copy(state: &Rc<RefCell<ViewerState>>, target: &Path) {
    let changed = {
        let mut s = state.borrow_mut();
        let Some(current) = s.files.get(s.idx).cloned() else { return };
        let folder = |p: &Path| p.parent().and_then(|d| d.canonicalize().ok());
        if folder(&current).is_none() || folder(&current) != folder(target) || !is_viewable(target)
        {
            return;
        }
        // Same name as a file already listed: its cached pixels are stale.
        s.frame_cache.retain(|frame| frame.path != target);
        s.prefetch_skip.retain(|path| path != target);
        if s.files.iter().any(|path| path == target) {
            false
        } else {
            let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
            let key = name(target).unwrap_or_default();
            let mut files = (*s.files).clone();
            let at = files
                .iter()
                .position(|p| natural_cmp(&key, &name(p).unwrap_or_default()).is_lt())
                .unwrap_or(files.len());
            files.insert(at, target.to_path_buf());
            if at <= s.idx {
                s.idx += 1;
            }
            s.files = Rc::new(files);
            if app_settings().is_none_or(|settings| settings.boolean("filmstrip-visible")) {
                s.strip_revealer.set_can_target(true);
            }
            true
        }
    };
    if changed {
        let (window, strip, many) = {
            let s = state.borrow();
            (s.window(), s.strip_revealer.clone(), s.files.len() > 1)
        };
        if many && strip.can_target() {
            strip.set_visible(true);
        }
        for name in ["previous", "next"] {
            if let Some(action) = window.lookup_action(name).and_downcast::<gio::SimpleAction>() {
                action.set_enabled(many);
            }
        }
    }
    rebuild_film_strip(state);
    refresh_title(state);
    refresh_film_strip_active(state);
    schedule_prefetch(state);
}

#[cfg(test)]
impl EditPanelState {
    pub(in crate::gui) fn is_shown(&self) -> bool {
        self.open && !self.suspended
    }

    pub(in crate::gui) fn has_preview(&self) -> bool {
        self.preview.is_some()
    }

    pub(in crate::gui) fn set_dragging(&mut self, dragging: bool) {
        self.dragging = dragging;
    }
}

#[cfg(test)]
impl EditPanelUi {
    pub(in crate::gui) fn scale(&self, index: usize) -> gtk::Scale {
        self.sliders[index].scale.clone()
    }

    pub(in crate::gui) fn reset(&self, index: usize) -> gtk::Button {
        self.sliders[index].reset.clone()
    }

    pub(in crate::gui) fn straighten_scale(&self) -> gtk::Scale {
        self.straighten.scale.clone()
    }

    pub(in crate::gui) fn slider_values(&self) -> AdjustValues {
        self.values()
    }

    pub(in crate::gui) fn size_controls(
        &self,
    ) -> (gtk::SpinButton, gtk::SpinButton, gtk::ToggleButton, gtk::SpinButton, gtk::Button) {
        (
            self.width.clone(),
            self.height.clone(),
            self.lock.clone(),
            self.percent.clone(),
            self.resize_apply.clone(),
        )
    }

    pub(in crate::gui) fn tool_controls(
        &self,
    ) -> (gtk::Button, gtk::Button, gtk::DropDown, gtk::Box, gtk::Label) {
        (
            self.remove_bg.clone(),
            self.upscale.clone(),
            self.factor.clone(),
            self.tool_box.clone(),
            self.tool_status.clone(),
        )
    }

    pub(in crate::gui) fn ai_controls(&self) -> (gtk::Button, gtk::Label, gtk::Button) {
        (self.denoise.clone(), self.ai_note.clone(), self.ai_install.clone())
    }

    pub(in crate::gui) fn original_button(&self) -> gtk::ToggleButton {
        self.original.clone()
    }

    pub(in crate::gui) fn content(&self) -> gtk::Box {
        self.content.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_as_quality_maps_onto_the_visual_target() {
        use bigimage_core::QualityTarget;
        for (choice, target) in [
            (SaveQuality::Max, QualityTarget::Maximum),
            (SaveQuality::Balanced, QualityTarget::Balanced),
            (SaveQuality::Smallest, QualityTarget::Smallest),
        ] {
            let opts = save_as_options(choice);
            assert_eq!(opts.target, target);
            // A target, not a fixed quality: the encoder searches.
            assert_eq!(opts.quality, None);
        }
    }
}
