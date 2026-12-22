// A console window must not open next to the application on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> gtk::glib::ExitCode {
    salamander_rs::run()
}
