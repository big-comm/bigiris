// SPDX-License-Identifier: GPL-3.0-or-later
//! "Set as wallpaper" through the desktop's own portal, which works the same
//! on GNOME, Plasma, Cinnamon, MATE and Xfce and lets the user preview the
//! picture before anything changes.

use std::cell::Cell;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gettextrs::gettext;
use gtk4::{gdk, gio, glib};
use image::DynamicImage;
use libadwaita::{self as adw, prelude::*};

use super::viewer::Wake;
use super::{SaveFailure, ViewerState, pulse_osd, refuse_while_loading, texture_pixels};
use bigimage_core::{ConvertOutcome, EncodeOptions, Format, OverwritePolicy};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const WALLPAPER: &str = "org.freedesktop.portal.Wallpaper";
const REQUEST: &str = "org.freedesktop.portal.Request";

/// How the desktop answered a request it accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Done,
    Canceled,
    Failed,
}

impl Answer {
    /// The first value of `Request::Response`.
    fn from_code(code: Option<u32>) -> Self {
        match code {
            Some(0) => Self::Done,
            Some(1) => Self::Canceled,
            _ => Self::Failed,
        }
    }
}

#[derive(Debug)]
enum Failure {
    /// The picture could not be written for the desktop.
    Export(SaveFailure),
    /// No portal, or one without a wallpaper backend.
    Portal(glib::Error),
    /// The desktop took the request and could not do it.
    Refused,
}

/// Ask the desktop to use the picture on screen, unsaved edits included.
pub(super) fn set_current(state: &Rc<std::cell::RefCell<ViewerState>>) {
    if state.borrow().files.is_empty() || refuse_while_loading(state) {
        return;
    }
    let (window, path, texture, edited) = {
        let s = state.borrow();
        let Some(texture) = s.texture.clone() else { return };
        (s.window(), s.files[s.idx].clone(), texture, !s.pending_ops.is_empty() || s.saving)
    };
    let action = window.lookup_action("set-wallpaper").and_downcast::<gio::SimpleAction>();
    // One request at a time: the desktop may be showing its preview.
    if let Some(action) = &action {
        action.set_enabled(false);
    }
    let weak = Rc::downgrade(state);
    glib::MainContext::default().spawn_local(async move {
        let picture =
            gio::spawn_blocking(move || picture_file(&path, &texture, edited, &export_folder()))
                .await
                .unwrap_or_else(|_| Err(SaveFailure::Other("export worker panicked".into())));
        let result = match picture {
            Ok(file) => request(&file).await,
            Err(failure) => Err(Failure::Export(failure)),
        };
        if let Some(action) = &action {
            action.set_enabled(true);
        }
        let Some(state) = weak.upgrade() else { return };
        match result {
            Ok(Answer::Done) => {
                state.borrow().osd_label.set_text(&gettext("Wallpaper changed"));
                pulse_osd(&state);
            }
            Ok(Answer::Canceled) => {}
            Ok(Answer::Failed) => present_failure(&state, &Failure::Refused),
            Err(failure) => present_failure(&state, &failure),
        }
    });
}

/// Where exported pictures go. Plasma keeps pointing at the file it is given,
/// so it has to stay; GNOME's settings list this folder.
fn export_folder() -> PathBuf {
    glib::user_data_dir().join("backgrounds")
}

/// A file every desktop shows exactly as the viewer does: the original when
/// it is an upright, unedited JPEG or PNG, otherwise the pixels on screen
/// written to `folder`.
fn picture_file(
    path: &Path,
    texture: &gdk::Texture,
    edited: bool,
    folder: &Path,
) -> Result<PathBuf, SaveFailure> {
    if !edited && shows_as_is(path) {
        return std::path::absolute(path).map_err(SaveFailure::from_io);
    }
    let pixels = texture_pixels(texture)
        .ok_or_else(|| SaveFailure::Other("the picture has an unexpected layout".to_string()))?;
    let opaque = pixels.pixels().all(|pixel| pixel[3] == 255);
    let (image, format) = if opaque {
        (DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(pixels).into_rgb8()), Format::Jpeg)
    } else {
        (DynamicImage::ImageRgba8(pixels), Format::Png)
    };
    let quality = (format == Format::Jpeg).then_some(95);
    let options = EncodeOptions { quality, fast: true, ..EncodeOptions::default() };
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(format.extension());
    // Never over an earlier picture: it may be the current wallpaper.
    let output = folder.join(name);
    match bigimage_core::save_image(image, output, format, &options, OverwritePolicy::Increment) {
        Ok(
            ConvertOutcome::Written { output }
            | ConvertOutcome::Skipped { output }
            | ConvertOutcome::Unchanged { output, .. },
        ) => Ok(output),
        Err(error) => Err(SaveFailure::from_core(error)),
    }
}

fn shows_as_is(path: &Path) -> bool {
    let Ok(information) = crate::codec::information(path) else { return false };
    let common = matches!(information.format.as_deref(), Some("Jpeg" | "Png"));
    let upright = information
        .metadata
        .is_some_and(|metadata| metadata.orientation.is_none_or(|orientation| orientation == 1));
    common && upright
}

/// Hand `file` to the wallpaper portal and wait for the user's answer.
async fn request(file: &Path) -> Result<Answer, Failure> {
    let portal = Failure::Portal;
    let bus = gio::bus_get_future(gio::BusType::Session).await.map_err(portal)?;
    ask(&bus, file).await
}

async fn ask(bus: &gio::DBusConnection, file: &Path) -> Result<Answer, Failure> {
    let file =
        std::fs::File::open(file).map_err(|error| Failure::Export(SaveFailure::from_io(error)))?;
    // The answer is a signal on a path derived from this token. Listening
    // before the call leaves no gap in which it could be missed.
    let token = format!("bigiris_{}", glib::random_int());
    let sender = bus.unique_name().unwrap_or_default();
    let sender = sender.trim_start_matches(':').replace('.', "_");
    let handle = format!("{PORTAL_PATH}/request/{sender}/{token}");
    let answered = Wake::default();
    let code = Rc::new(Cell::new(None::<u32>));
    let _subscription = {
        let (answered, code) = (answered.clone(), code.clone());
        bus.subscribe_to_signal(
            Some(PORTAL),
            Some(REQUEST),
            Some("Response"),
            Some(&handle),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                code.set(signal.parameters.try_child_value(0).and_then(|value| value.get()));
                answered.notify();
            },
        )
    };
    let options = glib::VariantDict::new(None);
    options.insert("handle_token", token.as_str());
    options.insert("show-preview", true);
    options.insert("set-on", "background");
    let parameters = glib::Variant::tuple_from_iter([
        "".to_variant(),
        glib::variant::Handle(0).to_variant(),
        options.end(),
    ]);
    let descriptors = gio::UnixFDList::from_array([OwnedFd::from(file)]);
    bus.call_with_unix_fd_list_future(
        Some(PORTAL),
        PORTAL_PATH,
        WALLPAPER,
        "SetWallpaperFile",
        Some(&parameters),
        None,
        gio::DBusCallFlags::NONE,
        -1,
        Some(&descriptors),
    )
    .await
    .map_err(Failure::Portal)?;
    answered.wait().await;
    Ok(Answer::from_code(code.get()))
}

fn present_failure(state: &Rc<std::cell::RefCell<ViewerState>>, failure: &Failure) {
    let body = match failure {
        Failure::Export(failure) => {
            tracing::warn!(?failure, "exporting the wallpaper failed");
            failure.message()
        }
        Failure::Portal(error) => {
            tracing::warn!(%error, "no wallpaper portal");
            gettext("This desktop does not let applications change the wallpaper.")
        }
        Failure::Refused => gettext("The desktop did not accept this image."),
    };
    let window = state.borrow().window();
    let alert = adw::AlertDialog::builder()
        .heading(gettext("Could not set the wallpaper"))
        .body(body)
        .build();
    alert.add_response("close", &gettext("Close"));
    alert.present(Some(&window));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texture(pixel: [u8; 4]) -> gdk::Texture {
        super::super::texture_from_rgba(pixel.repeat(6 * 4), 6, 4)
    }

    /// Only an upright, unedited JPEG or PNG is handed over as it is; the
    /// rest is exported without ever replacing an earlier picture.
    #[test]
    fn picture_file_exports_what_a_desktop_could_show_differently() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("backgrounds");
        let path = dir.path().join("photo.jpg");
        let image = image::RgbImage::from_pixel(6, 4, image::Rgb([200, 30, 30]));
        image.save(&path).unwrap();
        let opaque = texture([200, 30, 30, 255]);
        assert_eq!(picture_file(&path, &opaque, false, &folder).unwrap(), path);
        assert!(!folder.exists());

        let first = picture_file(&path, &opaque, true, &folder).unwrap();
        let second = picture_file(&path, &opaque, true, &folder).unwrap();
        assert_eq!(first, folder.join("photo.jpg"));
        assert_ne!(first, second);
        assert_eq!(image::image_dimensions(&second).unwrap(), (6, 4));

        let clear = picture_file(&path, &texture([9, 9, 9, 100]), true, &folder).unwrap();
        assert_eq!(clear.extension().unwrap(), "png");
        assert_eq!(image::open(clear).unwrap().to_rgba8().get_pixel(0, 0)[3], 100);

        // Turned by its EXIF orientation, or in a format some desktops lack.
        let turn = image::metadata::Orientation::Rotate90;
        let splice = bigimage_core::turn::jpeg_turn_in_process(&path, turn).unwrap().unwrap();
        bigimage_core::turn::apply_splice(&path, &splice).unwrap();
        let exported = picture_file(&path, &opaque, false, &folder).unwrap();
        assert!(exported.starts_with(&folder));
        let webp = dir.path().join("photo.webp");
        image.save(&webp).unwrap();
        assert!(picture_file(&webp, &opaque, false, &folder).unwrap().starts_with(&folder));
    }

    #[test]
    fn portal_codes_map_to_answers() {
        assert_eq!(Answer::from_code(Some(0)), Answer::Done);
        assert_eq!(Answer::from_code(Some(1)), Answer::Canceled);
        assert_eq!(Answer::from_code(Some(2)), Answer::Failed);
        assert_eq!(Answer::from_code(None), Answer::Failed);
    }

    /// A stand-in portal on a private bus answers with each code in turn;
    /// it must receive the file itself and the options.
    #[test]
    #[ignore = "owns the portal's bus name; run under dbus-run-session"]
    fn portal_receives_the_file_and_its_answer_comes_back() {
        const INTERFACE: &str = r#"<node><interface name="org.freedesktop.portal.Wallpaper">
            <method name="SetWallpaperFile">
              <arg type="s" direction="in"/><arg type="h" direction="in"/>
              <arg type="a{sv}" direction="in"/><arg type="o" direction="out"/>
            </method></interface></node>"#;
        let context = glib::MainContext::default();
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").expect("private session bus");
        let connect = || {
            let flags = gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION;
            gio::DBusConnection::for_address_sync(&address, flags, None, gio::Cancellable::NONE)
                .unwrap()
        };
        let (portal, client) = (connect(), connect());
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"picture").unwrap();

        let owned = context
            .block_on(portal.call_future(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                Some(&(PORTAL, 4u32).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                -1,
            ))
            .unwrap();
        assert_eq!(owned.child_value(0).get::<u32>(), Some(1), "a real portal is on this bus");

        let code = Rc::new(Cell::new(0u32));
        let node = gio::DBusNodeInfo::for_xml(INTERFACE).unwrap();
        let interface = node.lookup_interface(WALLPAPER).unwrap();
        let answer = code.clone();
        let _object = portal
            .register_object(PORTAL_PATH, &interface)
            .method_call(move |bus, sender, _, _, _, parameters, invocation| {
                let options = glib::VariantDict::new(Some(&parameters.child_value(2)));
                let token = options.lookup::<String>("handle_token").unwrap().unwrap();
                assert_eq!(options.lookup::<bool>("show-preview").unwrap(), Some(true));
                let list = invocation.message().unix_fd_list().unwrap();
                let mut received = String::new();
                let mut file = std::fs::File::from(list.get(0).unwrap());
                std::io::Read::read_to_string(&mut file, &mut received).unwrap();
                assert_eq!(received, "picture");
                let sender = sender.unwrap().trim_start_matches(':').replace('.', "_");
                let path = format!("{PORTAL_PATH}/request/{sender}/{token}");
                let handle = glib::variant::ObjectPath::try_from(path.clone()).unwrap();
                invocation.return_value(Some(&(handle,).to_variant()));
                let results = glib::VariantDict::new(None).end();
                let answer = glib::Variant::tuple_from_iter([answer.get().to_variant(), results]);
                bus.emit_signal(None, &path, REQUEST, "Response", Some(&answer)).unwrap();
            })
            .build()
            .unwrap();
        for (sent, expected) in
            [(0, Answer::Done), (1, Answer::Canceled), (2, Answer::Failed), (0, Answer::Done)]
        {
            code.set(sent);
            assert_eq!(context.block_on(ask(&client, file.path())).unwrap(), expected);
        }
    }
}
