//! Program start: command line, clean-up after earlier runs and the GTK application.

use std::path::PathBuf;

use gtk::prelude::*;

use crate::{archive, remote, window};

pub fn run() -> gtk::glib::ExitCode {
    // ssh runs this binary as its SSH_ASKPASS helper; answer and exit before starting GTK.
    if let Some(code) = remote::askpass::askpass_main() {
        std::process::exit(code);
    }
    // `salamander-rs PATH` (or a file:// URI from a file manager) opens a directory or an archive
    // in the left panel; for other files their directory. What the path is finds the panel, so
    // that a slow drive does not hold up the window. Relative paths (`salamander-rs .`) are
    // made absolute.
    let open_path = std::env::args_os().nth(1).map(|arg| {
        let text = arg.to_string_lossy();
        let path = if text.starts_with("file://") {
            gtk::gio::File::for_uri(&text).path()
        } else {
            None
        };
        let path = path.unwrap_or_else(|| PathBuf::from(&arg));
        std::path::absolute(&path).unwrap_or(path)
    });
    #[cfg(windows)]
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        // Windows has no session bus; without this GLib tries to start one (gdbus.exe).
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", "disabled:");
    }
    archive::cleanup_temp();
    remote::askpass::cleanup_stale();

    let app = gtk::Application::builder()
        .application_id("cz.k4.salamander-rs")
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| window::build(app, open_path.clone()));
    // Arguments are handled above; GTK must not interpret them as files to open.
    app.run_with_args::<&str>(&[])
}
