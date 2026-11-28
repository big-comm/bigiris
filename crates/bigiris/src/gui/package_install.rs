// SPDX-License-Identifier: GPL-3.0-or-later
//! Installing the weights packages of the AI models through pamac's
//! installer window, which asks for authorization and shows progress itself.

use super::*;

const INSTALLER: &str = "pamac-installer";

/// Whether the installer window can be started. Without it the GUI names
/// the `pacman` command instead of offering a button.
pub(in crate::gui) fn installer_available() -> bool {
    glib::find_program_in_path(INSTALLER).is_some()
}

/// Packages of `models` whose weights file is absent.
pub(in crate::gui) fn missing_packages(models: &[&bigimage_ai::ModelInfo]) -> Vec<&'static str> {
    models
        .iter()
        .filter(|model| matches!(model.availability(), bigimage_ai::Availability::Missing { .. }))
        .map(|model| model.package)
        .collect()
}

/// The Install button of a missing model package; hidden until
/// [`show_install_button`] finds something to install.
pub(in crate::gui) fn install_button() -> gtk::Button {
    let button = gtk::Button::builder()
        .label(gettext("Install"))
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    button.add_css_class("suggested-action");
    button
}

/// On a click, install the packages `missing` returns, wait for the
/// installer window to close, then run `installed` with the button if the
/// transaction was applied.
pub(in crate::gui) fn connect_install(
    button: &gtk::Button,
    missing: impl Fn() -> Vec<&'static str> + 'static,
    installed: impl Fn(&gtk::Button) + 'static,
) {
    let installed = Rc::new(installed);
    button.connect_clicked(move |button| {
        let packages = missing();
        if packages.is_empty() {
            installed(button);
            return;
        }
        button.set_sensitive(false);
        button.set_label(&gettext("Installing…"));
        let button = button.downgrade();
        let installed = installed.clone();
        install(&packages, move |applied| {
            let Some(button) = button.upgrade() else { return };
            button.set_sensitive(true);
            button.set_label(&gettext("Install"));
            if applied {
                installed(&button);
            }
        });
    });
}

/// Show `button` while `packages` has something to install and the
/// installer exists; the tooltip names the packages.
pub(in crate::gui) fn show_install_button(button: &gtk::Button, packages: &[&str]) {
    let shown = !packages.is_empty() && installer_available();
    button.set_visible(shown);
    if shown {
        button.set_tooltip_text(Some(&fill(
            &gettext("Install {packages} with the package manager"),
            &[("packages", &packages.join(", "))],
        )));
    }
}

/// Open the installer for `packages`; `done` runs on the main loop when it
/// closes, with whether the transaction was applied.
fn install(packages: &[&str], done: impl FnOnce(bool) + 'static) {
    let mut argv = vec![std::ffi::OsStr::new(INSTALLER), std::ffi::OsStr::new("--")];
    argv.extend(packages.iter().map(std::ffi::OsStr::new));
    // GSubprocess closes every descriptor but the standard three, so the
    // installer does not inherit the GPU's.
    let process = match gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE) {
        Ok(process) => process,
        Err(error) => {
            tracing::warn!(%error, "could not start {INSTALLER}");
            done(false);
            return;
        }
    };
    glib::spawn_future_local(async move {
        // Canceled or failed: pamac's own window already told the user.
        done(process.wait_check_future().await.is_ok());
    });
}
