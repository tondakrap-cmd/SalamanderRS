use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;

use crate::holders;
use crate::model::OpError;

pub(crate) fn dialog_window(
    parent: &impl IsA<gtk::Window>,
    title: &str,
    width: i32,
) -> (gtk::Window, gtk::Box) {
    let window = gtk::Window::builder()
        .transient_for(parent)
        .modal(true)
        .title(title)
        .default_width(width)
        .resizable(false)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    window.set_child(Some(&content));
    let keys = gtk::EventControllerKey::new();
    let weak_window = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(window) = weak_window.upgrade() {
                window.close();
            }
            return gtk::glib::Propagation::Stop;
        }
        gtk::glib::Propagation::Proceed
    });
    window.add_controller(keys);
    (window, content)
}

fn dialog_buttons(window: &gtk::Window, confirm_label: &str) -> (gtk::Box, gtk::Button) {
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Zrušit");
    let confirm = gtk::Button::with_label(confirm_label);
    confirm.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&confirm);
    let weak_window = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
    });
    (buttons, confirm)
}

pub fn confirm(
    parent: &impl IsA<gtk::Window>,
    title: &str,
    message: &str,
    confirm_label: &str,
    on_confirm: impl FnOnce() + 'static,
) {
    let (window, content) = dialog_window(parent, title, 440);
    let label = gtk::Label::new(Some(message));
    label.set_wrap(true);
    label.set_xalign(0.0);
    content.append(&label);
    let (buttons, confirm) = dialog_buttons(&window, confirm_label);
    content.append(&buttons);
    // Enter confirms, Esc cancels.
    window.set_default_widget(Some(&confirm));

    let callback = Rc::new(RefCell::new(Some(on_confirm)));
    let weak_window = window.downgrade();
    confirm.connect_clicked(move |_| {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
        if let Some(callback) = callback.borrow_mut().take() {
            callback();
        }
    });
    window.present();
    if let Some(button) = window.default_widget() {
        button.grab_focus();
    }
}

pub fn prompt(
    parent: &gtk::ApplicationWindow,
    title: &str,
    label: &str,
    initial: &str,
    confirm_label: &str,
    on_confirm: impl FnOnce(String) + 'static,
) {
    let (window, content) = dialog_window(parent, title, 520);
    let label_widget = gtk::Label::new(Some(label));
    label_widget.set_xalign(0.0);
    content.append(&label_widget);
    let entry = gtk::Entry::new();
    entry.set_text(initial);
    entry.set_activates_default(true);
    content.append(&entry);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Zrušit");
    let confirm = gtk::Button::with_label(confirm_label);
    confirm.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&confirm);
    content.append(&buttons);
    window.set_default_widget(Some(&confirm));

    let weak_window = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
    });

    let callback = Rc::new(RefCell::new(Some(on_confirm)));
    let weak_window = window.downgrade();
    let weak_entry = entry.downgrade();
    confirm.connect_clicked(move |_| {
        let Some(entry) = weak_entry.upgrade() else {
            return;
        };
        let value = entry.text().to_string();
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
        if let Some(callback) = callback.borrow_mut().take() {
            callback(value);
        }
    });
    window.present();
    entry.grab_focus();
    entry.select_region(0, -1);
}

pub fn show_errors(parent: &gtk::ApplicationWindow, errors: &[OpError]) {
    if errors.is_empty() {
        return;
    }
    let (window, content) = dialog_window(parent, "Chyby operace", 680);
    let mut message = String::new();
    for error in errors.iter().take(10) {
        if !message.is_empty() {
            message.push('\n');
        }
        message.push_str(&error.source.to_string_lossy());
        if let Some(target) = &error.target {
            message.push_str(" → ");
            message.push_str(&target.to_string_lossy());
        }
        message.push_str(": ");
        message.push_str(&error.error);
    }
    if errors.len() > 10 {
        message.push_str(&format!("\n… a dalších {}", errors.len() - 10));
    }

    let label = gtk::Label::new(Some(&message));
    label.set_wrap(true);
    label.set_selectable(true);
    label.set_xalign(0.0);
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_min_content_height(120);
    scrolled.set_max_content_height(360);
    scrolled.set_propagate_natural_height(true);
    scrolled.set_child(Some(&label));
    content.append(&scrolled);

    let used = errors.iter().filter(|error| holders::suspected(&error.error)).take(10);
    let used: Vec<PathBuf> = used.flat_map(|error| std::iter::once(&error.source).chain(&error.target)).cloned().collect();
    if !used.is_empty() {
        let label = gtk::Label::new(None);
        label.set_wrap(true);
        label.set_selectable(true);
        label.set_xalign(0.0);
        content.append(&label);
        holders::show_in(&label, used, |found| format!("{found}. Operaci zopakujte, až soubor zavřete."));
    }

    let close = gtk::Button::with_label("Zavřít");
    close.set_halign(gtk::Align::End);
    content.append(&close);
    let weak_window = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
    });
    window.present();
}

/// Prompt with an entry and a check box, e.g. "Select group" with "include directories".
pub fn prompt_with_check(
    parent: &gtk::ApplicationWindow,
    title: &str,
    label: &str,
    initial: &str,
    check_label: &str,
    check_initial: bool,
    confirm_label: &str,
    on_confirm: impl FnOnce(String, bool) + 'static,
) {
    let (window, content) = dialog_window(parent, title, 440);
    let label_widget = gtk::Label::new(Some(label));
    label_widget.set_xalign(0.0);
    content.append(&label_widget);
    let entry = gtk::Entry::new();
    entry.set_text(initial);
    entry.set_activates_default(true);
    content.append(&entry);
    let check = gtk::CheckButton::with_mnemonic(check_label);
    check.set_active(check_initial);
    content.append(&check);
    let (buttons, confirm) = dialog_buttons(&window, confirm_label);
    content.append(&buttons);
    window.set_default_widget(Some(&confirm));

    let callback = Rc::new(RefCell::new(Some(on_confirm)));
    let weak_window = window.downgrade();
    let weak_entry = entry.downgrade();
    let weak_check = check.downgrade();
    confirm.connect_clicked(move |_| {
        let (Some(entry), Some(check)) = (weak_entry.upgrade(), weak_check.upgrade()) else {
            return;
        };
        let value = entry.text().to_string();
        let checked = check.is_active();
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
        if let Some(callback) = callback.borrow_mut().take() {
            callback(value, checked);
        }
    });
    window.present();
    entry.grab_focus();
    entry.select_region(0, -1);
}

/// Informational window with selectable text and a Close button.
pub fn info(parent: &impl IsA<gtk::Window>, title: &str, text: &str) {
    let (window, content) = dialog_window(parent, title, 460);
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_selectable(true);
    label.set_wrap(true);
    content.append(&label);
    let close = gtk::Button::with_label("Zavřít");
    close.set_halign(gtk::Align::End);
    content.append(&close);
    window.set_default_widget(Some(&close));
    let weak_window = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
    });
    window.present();
    close.grab_focus();
    // A selectable label selects all its text when it receives focus first.
    label.select_region(0, 0);
}

type Hide = Box<dyn Fn() -> bool>;

/// Simple modal progress window with a pulsing bar, a text line and a Cancel button.
pub struct Progress {
    pub window: gtk::Window,
    label: gtk::Label,
    buttons: gtk::Box,
    /// See [`Progress::add_background`].
    hide: Rc<RefCell<Option<Hide>>>,
}

impl Progress {
    pub fn new(parent: &gtk::ApplicationWindow, title: &str, on_cancel: impl Fn() + 'static) -> Progress {
        let (window, content) = dialog_window(parent, title, 520);
        let bar = gtk::ProgressBar::new();
        content.append(&bar);
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        content.append(&label);
        let cancel = gtk::Button::with_label("Zrušit");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        buttons.append(&cancel);
        content.append(&buttons);
        let on_cancel = Rc::new(on_cancel);
        let cancel_callback = Rc::clone(&on_cancel);
        cancel.connect_clicked(move |_| cancel_callback());
        let hide = Rc::new(RefCell::new(None::<Hide>));
        let hidden = Rc::clone(&hide);
        window.connect_close_request(move |_| {
            if !hidden.borrow().as_ref().is_some_and(|hide| hide()) {
                on_cancel();
            }
            gtk::glib::Propagation::Stop
        });
        // The bar moves on its own: the work may be waiting for a drive and report nothing.
        let weak_bar = bar.downgrade();
        gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            let Some(bar) = weak_bar.upgrade() else {
                return gtk::glib::ControlFlow::Break;
            };
            bar.pulse();
            gtk::glib::ControlFlow::Continue
        });
        window.present();
        Progress { window, label, buttons, hide }
    }

    /// Adds the button that sends the work to the background. `hide` is called when the window
    /// is being closed; if it returns true, the work goes on.
    pub fn add_background(&self, button: &gtk::Button, hide: impl Fn() -> bool + 'static) {
        self.buttons.prepend(button);
        self.hide.replace(Some(Box::new(hide)));
    }

    pub fn update(&self, text: &str) {
        self.label.set_text(text);
    }

    pub fn finish(&self) {
        // Closing would re-trigger the cancel handler; destroy instead.
        self.window.destroy();
    }
}
