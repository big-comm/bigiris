// SPDX-License-Identifier: GPL-3.0-or-later
//! Progress window of the quick actions a file-manager menu starts
//! (`bigiris --notify convert …`): what is running, how long it will take and
//! how it ended. The command runs on its own thread; a run that succeeds at
//! once never opens a window.

use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Instant;

use super::dialogs::batch::run_summary;
use super::*;
use crate::run_progress::{self, Run};

/// A run shorter than this shows nothing: its files are already there.
const GRACE: Duration = Duration::from_millis(500);
const TICK: Duration = Duration::from_millis(200);
/// Seconds a successful result stays once the user is looking at it.
const RESULT_SECONDS: u32 = 5;

/// How the command ended.
#[derive(Clone, Copy)]
struct Outcome {
    code: ExitCode,
    success: bool,
}

/// Run `job`, a whole command, showing its progress; its exit code. Closing
/// the window or its Cancel button stops the run after the current step.
/// Without a display, `report` gets the failure instead.
pub(crate) fn run(
    job: impl FnOnce() -> Result<ExitCode, ExitCode> + Send + 'static,
    report: impl FnOnce(&str),
) -> ExitCode {
    run_progress::track();
    let cancelled = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    {
        let cancelled = cancelled.clone();
        std::thread::spawn(move || {
            let result = crate::codec::with_cancel(cancelled, job);
            let success = result.is_ok();
            let code = result.unwrap_or_else(|code| code);
            // The receiver outlives this thread: `run` waits for the answer.
            let _ = tx.send(Outcome { code, success });
        });
    }
    // A panicking job drops the sender; its message is already on stderr.
    let crashed = Outcome { code: ExitCode::FAILURE, success: false };
    let early = match rx.recv_timeout(GRACE) {
        Ok(outcome) if outcome.success => return outcome.code,
        Ok(outcome) => Some(outcome),
        Err(mpsc::RecvTimeoutError::Disconnected) => Some(crashed),
        Err(mpsc::RecvTimeoutError::Timeout) => None,
    };
    if !has_display() || adw::init().is_err() {
        let outcome = early.unwrap_or_else(|| rx.recv().unwrap_or(crashed));
        if !outcome.success {
            report(&failure_text(&run_progress::snapshot().unwrap_or_default()));
        }
        return outcome.code;
    }

    let finished = Rc::new(Cell::new(early));
    let rx = Rc::new(rx);
    {
        let (finished, rx, cancelled) = (finished.clone(), rx.clone(), cancelled.clone());
        dialogs::run_dialog_app(move |app| {
            let poll = {
                let (finished, rx) = (finished.clone(), rx.clone());
                move || {
                    if finished.get().is_none() {
                        finished.set(match rx.try_recv() {
                            Ok(outcome) => Some(outcome),
                            Err(mpsc::TryRecvError::Disconnected) => Some(crashed),
                            Err(mpsc::TryRecvError::Empty) => None,
                        });
                    }
                    finished.get().map(|outcome| outcome.success)
                }
            };
            build_window(app, cancelled.clone(), poll).present();
        });
    }
    // Closed mid-run: let the current file end, so no `.part` is stranded.
    cancelled.store(true, Ordering::Release);
    finished.get().unwrap_or_else(|| rx.recv().unwrap_or(crashed)).code
}

fn has_display() -> bool {
    ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// What is being done, from the subcommand's name.
fn heading(operation: &str) -> String {
    match operation {
        "convert" | "to-pdf" => gettext("Converting…"),
        "resize" => gettext("Resizing…"),
        "rotate" => gettext("Rotating…"),
        "flip" => gettext("Flipping…"),
        "crop" => gettext("Cropping…"),
        "extent" => gettext("Extending…"),
        "adjust" => gettext("Adjusting…"),
        "upscale" => gettext("Upscaling…"),
        "denoise" => gettext("Removing noise…"),
        "remove-bg" => gettext("Removing background…"),
        _ => gettext("Processing…"),
    }
}

/// `m:ss`, or `h:mm:ss` from one hour on.
fn clock(duration: Duration) -> String {
    let seconds = duration.as_secs_f64().round() as u64;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match hours {
        0 => format!("{minutes}:{seconds:02}"),
        _ => format!("{hours}:{minutes:02}:{seconds:02}"),
    }
}

fn failure_text(run: &Run) -> String {
    run.first_error
        .clone()
        .unwrap_or_else(|| gettext("Processing ended unexpectedly. Please try again."))
}

/// `poll` answers `None` while the command runs, then whether it succeeded.
fn build_window(
    app: &adw::Application,
    cancelled: Arc<AtomicBool>,
    poll: impl Fn() -> Option<bool> + 'static,
) -> adw::ApplicationWindow {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("BigIris")
        .default_width(440)
        // Below libadwaita's minimum: the card is as tall as its text.
        .height_request(1)
        .resizable(false)
        .build();

    let title = gtk::Label::builder().css_classes(["title-4"]).xalign(0.0).hexpand(true).build();
    let count = gtk::Label::builder().css_classes(["numeric", "dim-label"]).build();
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    top.append(&title);
    top.append(&count);

    let bar = gtk::ProgressBar::new();
    bar.update_property(&[gtk::accessible::Property::Label(&gettext("Processing…"))]);

    let file = gtk::Label::builder()
        .css_classes(["caption", "dim-label"])
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .xalign(0.0)
        .hexpand(true)
        .build();
    let time = gtk::Label::builder().css_classes(["caption", "numeric", "dim-label"]).build();
    let details = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    details.append(&file);
    details.append(&time);

    let result = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .max_width_chars(1)
        .hexpand(true)
        .selectable(true)
        .can_focus(false)
        .visible(false)
        .build();

    let button = gtk::Button::builder()
        .label(gettext("Cancel"))
        .halign(gtk::Align::End)
        .margin_top(4)
        .build();

    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(20)
        .margin_bottom(20)
        .margin_start(22)
        .margin_end(22)
        .build();
    column.append(&top);
    column.append(&bar);
    column.append(&details);
    column.append(&result);
    column.append(&button);
    // No header bar: the whole card drags the window.
    window.set_content(Some(&gtk::WindowHandle::builder().child(&column).build()));
    window.set_default_widget(Some(&button));

    {
        let window = window.downgrade();
        button.connect_clicked(move |_| {
            if let Some(window) = window.upgrade() {
                window.close();
            }
        });
    }

    let show_running = {
        let (title, count, bar, file, time) =
            (title.clone(), count.clone(), bar.clone(), file, time);
        move |run: &Run| {
            let now = Instant::now();
            title.set_text(&heading(run.operation));
            let (fraction, left) = run.estimate(now);
            if run.total > 0 {
                count.set_text(&format!("{}/{}", (run.done() + 1).min(run.total), run.total));
            }
            // The first file has no average to measure against.
            if fraction > 0.0 {
                bar.set_fraction(fraction)
            } else {
                bar.pulse()
            }
            file.set_text(&run.file);
            let elapsed = clock(run.elapsed(now));
            time.set_text(&match left {
                Some(left) => {
                    let left = fill(&gettext("about {time} left"), &[("time", &clock(left))]);
                    format!("{elapsed} · {left}")
                }
                None => elapsed,
            });
        }
    };

    let show_result = {
        let window = window.downgrade();
        move |run: &Run, success: bool| {
            let Some(window) = window.upgrade() else { return };
            title.set_text(&match (success, run.written + run.skipped) {
                (true, _) => gettext("Done"),
                (false, 0) => gettext("BigIris: the operation failed"),
                (false, _) => gettext("Some files were not processed"),
            });
            count.set_visible(false);
            details.set_visible(false);
            bar.set_visible(run.total > 0);
            bar.set_fraction(1.0);
            bar.add_css_class(if success { "success" } else { "error" });
            result.set_visible(true);
            result.set_text(&if run.done() > 0 {
                run_summary(&summary_of(run), &[])
            } else {
                failure_text(run)
            });
            button.set_label(&gettext("Close"));
            if success {
                close_once_seen(&window);
            }
        }
    };

    let current = || run_progress::snapshot().unwrap_or_default();
    if let Some(success) = poll() {
        show_result(&current(), success);
        return window;
    }
    show_running(&current());
    let weak = window.downgrade();
    glib::timeout_add_local(TICK, move || {
        if weak.upgrade().is_none_or(|window| !window.is_visible()) {
            // Closed mid-run: that is how the user cancels.
            cancelled.store(true, Ordering::Release);
            return glib::ControlFlow::Break;
        }
        match poll() {
            Some(success) => {
                show_result(&current(), success);
                glib::ControlFlow::Break
            }
            None => {
                show_running(&current());
                glib::ControlFlow::Continue
            }
        }
    });
    window
}

fn summary_of(run: &Run) -> batch_runner::RunSummary {
    batch_runner::RunSummary {
        ok: run.written,
        skip: run.skipped,
        unchanged: 0,
        fail: run.failed,
        first_err: run.first_error.clone(),
        elapsed: run.duration(),
        bytes_in: run.bytes_in,
        bytes_out: run.bytes_out,
        done: run.done(),
        total: run.total,
        cancelled: false,
        single: None,
    }
}

/// Close a successful result by itself, but only after the window had the
/// focus: a user busy elsewhere still finds the answer.
fn close_once_seen(window: &adw::ApplicationWindow) {
    if window.is_active() {
        batch_runner::arm_auto_close(window, RESULT_SECONDS);
        return;
    }
    window.connect_is_active_notify(|window| {
        if window.is_active() {
            batch_runner::arm_auto_close(window, RESULT_SECONDS);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_reads_as_minutes_and_seconds() {
        let at = |seconds| clock(Duration::from_secs(seconds));
        assert_eq!(at(0), "0:00");
        assert_eq!(at(68), "1:08");
        assert_eq!(at(3_600 + 125), "1:02:05");
        assert_eq!(clock(Duration::from_millis(59_600)), "1:00");
    }

    /// The window while files are being processed, after a success and after a
    /// failure. `BIGIRIS_TEST_SCREENSHOTS_DIR` keeps what it painted.
    #[test]
    #[ignore = "requires a graphical display; run alone with GSETTINGS_BACKEND=memory"]
    fn window_follows_the_run() {
        use crate::gui::lifecycle_tests::capture_window;
        use bigimage_core::ConvertOutcome;

        fn labels(widget: &gtk::Widget, out: &mut Vec<String>) {
            if !widget.is_visible() {
                return;
            }
            if let Some(label) = widget.downcast_ref::<gtk::Label>() {
                out.push(label.text().into());
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                labels(&widget, out);
                child = widget.next_sibling();
            }
        }
        let shown = |window: &adw::ApplicationWindow| {
            let mut out = Vec::new();
            labels(window.upcast_ref(), &mut out);
            out.join(" | ")
        };
        let spin = |duration: Duration| {
            let context = glib::MainContext::default();
            let deadline = Instant::now() + duration;
            while Instant::now() < deadline {
                while context.pending() {
                    context.iteration(false);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        let directory = tempfile::tempdir().unwrap();
        let (input, output) = (directory.path().join("a.heic"), directory.path().join("a.jpg"));
        std::fs::write(&input, vec![0; 2_400_000]).unwrap();
        std::fs::write(&output, vec![0; 980_000]).unwrap();
        let ran = Rc::new(Cell::new(false));
        let witness = ran.clone();
        dialogs::run_dialog_app(move |app| {
            for success in [true, false] {
                run_progress::track();
                run_progress::begin("convert", 15);
                run_progress::file(Path::new("/photos/IMG_2793.HEIC"));
                let cancelled = Arc::new(AtomicBool::new(false));
                let ended = Rc::new(Cell::new(None));
                let window = build_window(app, cancelled.clone(), {
                    let ended = ended.clone();
                    move || ended.get()
                });
                window.present();
                spin(Duration::from_millis(1_200));
                let text = shown(&window);
                assert!(text.contains("1/15") && text.contains("IMG_2793.HEIC"), "{text}");
                assert!(text.contains("0:01"), "no elapsed time: {text}");

                for _ in 0..4 {
                    let outcome = ConvertOutcome::Written { output: output.clone() };
                    run_progress::finished(&input, &outcome);
                }
                run_progress::file(Path::new("/photos/IMG_2797.HEIC"));
                spin(Duration::from_millis(300));
                let text = shown(&window);
                assert!(text.contains("5/15") && text.contains(" · "), "no estimate: {text}");
                capture_window(&window, "quick-run-progress");

                if !success {
                    run_progress::failed("could not read the image IMG_2797.HEIC: damaged");
                }
                ended.set(Some(success));
                spin(Duration::from_millis(500));
                let text = shown(&window);
                assert_eq!(text.contains("damaged"), !success, "{text}");
                assert!(!text.contains("5/15"), "still running: {text}");
                capture_window(
                    &window,
                    if success { "quick-run-done" } else { "quick-run-failed" },
                );
                assert!(!cancelled.load(Ordering::Acquire));
                window.close();
            }

            // Closing the window of a live run cancels it.
            let cancelled = Arc::new(AtomicBool::new(false));
            let window = build_window(app, cancelled.clone(), || None);
            window.present();
            spin(Duration::from_millis(300));
            window.close();
            spin(TICK * 3);
            assert!(cancelled.load(Ordering::Acquire));
            witness.set(true);
        });
        assert!(ran.get());
    }

    #[test]
    fn failure_text_prefers_the_reason() {
        let mut run = Run::default();
        assert!(!failure_text(&run).is_empty());
        run.first_error = Some("no codec".into());
        assert_eq!(failure_text(&run), "no codec");
    }
}
