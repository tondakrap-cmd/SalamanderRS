//! Work that may wait for a sleeping disk, a network share or a file being downloaded from the
//! cloud. It runs in a thread, and when it takes long, a small window with an animation says
//! what the program waits for instead of the whole program not responding.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;

use crate::dialogs;

/// Shorter waits are not announced; the message would only flash.
pub const NOTICE_DELAY: Duration = Duration::from_millis(400);

/// What closing the window does.
#[derive(Clone, Copy, PartialEq)]
pub enum Dismiss {
    /// The result is dropped; for work that only finds something out.
    Cancel,
    /// The work goes on without the window and its result is still handled.
    Hide,
}

pub fn spinner() -> gtk::Spinner {
    let spinner = gtk::Spinner::new();
    spinner.set_spinning(true);
    spinner
}

/// Name of a file for the message.
pub fn name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

/// Runs `work` in a thread; `None` when the user cancelled it.
pub async fn run<T: Send + 'static>(
    parent: &gtk::ApplicationWindow,
    text: String,
    dismiss: Dismiss,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = sender.send_blocking(work());
    });

    let done = Rc::new(Cell::new(false));
    let cancelled = Rc::new(Cell::new(false));
    let notice = Rc::new(RefCell::new(None::<gtk::Window>));
    {
        let weak_parent = parent.downgrade();
        let (done, cancelled, notice) = (Rc::clone(&done), Rc::clone(&cancelled), Rc::clone(&notice));
        let receiver = receiver.clone();
        glib::timeout_add_local_once(NOTICE_DELAY, move || {
            let Some(parent) = weak_parent.upgrade().filter(|_| !done.get()) else {
                return;
            };
            let window = notice_window(&parent, &text, dismiss);
            window.connect_close_request(move |_| {
                if dismiss == Dismiss::Cancel {
                    cancelled.set(true);
                    receiver.close();
                }
                glib::Propagation::Proceed
            });
            window.present();
            *notice.borrow_mut() = Some(window);
        });
    }

    let result = receiver.recv().await.ok();
    done.set(true);
    let window = notice.borrow_mut().take();
    if let Some(window) = window {
        // Closing would take it for the user's cancel.
        window.destroy();
    }
    result.filter(|_| !cancelled.get())
}

/// Like [`run`], with the result passed to `then` together with the window.
pub fn then<T: Send + 'static>(
    parent: &gtk::ApplicationWindow,
    text: String,
    work: impl FnOnce() -> T + Send + 'static,
    then: impl FnOnce(&gtk::ApplicationWindow, T) + 'static,
) {
    let weak_parent = parent.downgrade();
    glib::spawn_future_local(async move {
        let Some(parent) = weak_parent.upgrade() else { return };
        if let Some(result) = run(&parent, text, Dismiss::Cancel, work).await {
            then(&parent, result);
        }
    });
}

fn notice_window(parent: &gtk::ApplicationWindow, text: &str, dismiss: Dismiss) -> gtk::Window {
    let (window, content) = dialogs::dialog_window(parent, "Čekejte prosím", 440);
    window.set_destroy_with_parent(true);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    let spinner = spinner();
    spinner.set_size_request(32, 32);
    row.append(&spinner);
    let texts = gtk::Box::new(gtk::Orientation::Vertical, 4);
    texts.set_hexpand(true);
    texts.set_valign(gtk::Align::Center);
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    texts.append(&label);
    let detail = gtk::Label::new(Some("Program pracuje a čeká na odpověď disku, sítě nebo cloudu."));
    detail.set_xalign(0.0);
    detail.set_wrap(true);
    detail.add_css_class("dim-label");
    detail.add_css_class("caption");
    texts.append(&detail);
    row.append(&texts);
    content.append(&row);

    let button = gtk::Button::with_label(match dismiss {
        Dismiss::Cancel => "Zrušit",
        Dismiss::Hide => "Pokračovat na pozadí",
    });
    button.set_halign(gtk::Align::End);
    let weak_window = window.downgrade();
    button.connect_clicked(move |_| {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
    });
    content.append(&button);
    window
}
