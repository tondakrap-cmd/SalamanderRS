//! Updates of the program: the daily question for a new version, its announcement in the
//! main window and the installation. What is done with GitHub and packages is in `update.rs`.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use super::{save_settings, show_error, try_begin_busy, WindowState};
use crate::config::UpdateCheck;
use crate::dialogs;
use crate::model::format_bytes;
use crate::update::{self, Method, Release, Version};
use crate::wait;

const CHECK_INTERVAL: u64 = 24 * 60 * 60;

pub(super) struct Updates {
    /// Announces a new version; hidden when there is none.
    pub button: gtk::Button,
    /// The version that will run after the next start.
    installed: Cell<Version>,
    checking: Cell<bool>,
}

impl Updates {
    pub fn new() -> Updates {
        let button = gtk::Button::new();
        button.set_action_name(Some("win.update"));
        // As the buttons of the function keys: clicking must not take the keyboard focus.
        button.set_focusable(false);
        button.set_focus_on_click(false);
        button.set_visible(false);
        button.set_margin_end(4);
        button.set_margin_bottom(4);
        button.add_css_class("suggested-action");
        Updates { button, installed: Cell::new(Version::current()), checking: Cell::new(false) }
    }

    fn announce(&self, version: Option<Version>) {
        let new = version.filter(|version| *version > self.installed.get());
        if let Some(version) = new {
            self.button.set_label(&format!("Nová verze {version}"));
        }
        self.button.set_visible(new.is_some());
    }
}

/// Announces a version found earlier and looks for new ones from now on.
pub(super) fn install_update_check(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let enabled = state.config.borrow().update_check;
    let action = gio::SimpleAction::new_stateful("update-check", None, &enabled.to_variant());
    let weak_state = Rc::downgrade(state);
    action.connect_activate(move |action, _| {
        let enabled = !action.state().and_then(|state| state.get::<bool>()).unwrap_or(false);
        action.set_state(&enabled.to_variant());
        if let Some(state) = weak_state.upgrade() {
            state.config.borrow_mut().update_check = enabled;
            save_settings(&state);
            announce_known(&state);
            check_when_due(&state);
        }
    });
    window.add_action(&action);

    announce_known(state);
    check_when_due(state);
    // The program may run for days; after a failure this is also the next attempt.
    let weak_state = Rc::downgrade(state);
    glib::timeout_add_seconds_local(60 * 60, move || {
        let Some(state) = weak_state.upgrade() else {
            return glib::ControlFlow::Break;
        };
        check_when_due(&state);
        glib::ControlFlow::Continue
    });
}

/// Announces the version found last time, unless the user does not want to hear of new ones.
fn announce_known(state: &WindowState) {
    let wanted = state.config.borrow().update_check;
    state.updates.announce(Version::parse(&UpdateCheck::load().found).filter(|_| wanted));
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

/// A time in the future comes from a clock that was wrong.
fn is_due(checked: u64, now: u64) -> bool {
    checked > now || now - checked >= CHECK_INTERVAL
}

/// Asks GitHub in the background. Failures are not reported, the computer may be offline.
fn check_when_due(state: &Rc<WindowState>) {
    let due = state.config.borrow().update_check && is_due(UpdateCheck::load().time, now());
    if !due || state.updates.checking.replace(true) {
        return;
    }
    let (sender, receiver) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = sender.send_blocking(Release::latest());
    });
    let weak_state = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let result = receiver.recv().await;
        let Some(state) = weak_state.upgrade() else { return };
        state.updates.checking.set(false);
        if let Ok(Ok(release)) = result {
            remember(&state, release.version);
        }
    });
}

fn remember(state: &WindowState, found: Version) {
    // Not a part of the settings, which another instance may have changed in the meantime.
    if let Err(error) = (UpdateCheck { time: now(), found: found.to_string() }).save() {
        eprintln!("salamander-rs: nelze uložit výsledek hledání nové verze: {error}");
    }
    let wanted = state.config.borrow().update_check;
    state.updates.announce(Some(found).filter(|_| wanted));
}

/// Asked for by the user: always says how it ended.
pub(super) fn check_update(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let weak_state = Rc::downgrade(state);
    let find = || Release::latest().map(|release| (release, Method::detect()));
    wait::then(window, "Zjišťuji, jestli je nová verze…".to_owned(), find, move |window, result| {
        let Some(state) = weak_state.upgrade() else { return };
        let (release, method) = match result {
            Ok(found) => found,
            Err(error) => return show_error(window, &error),
        };
        remember(&state, release.version);
        let installed = state.updates.installed.get();
        if release.version > installed {
            offer(window, &state, release, method);
        } else if installed > Version::current() {
            dialogs::info(window, "Aktualizace", &format!("Verze {installed} je nainstalovaná a použije se po novém spuštění programu."));
        } else {
            dialogs::info(window, "Aktualizace", &format!("Máte nejnovější verzi ({installed})."));
        }
    });
}

fn offer(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, release: Release, method: Option<Method>) {
    let method = method.filter(|method| release.has_package(*method));
    let (dialog, content) = dialogs::dialog_window(window, "Nová verze", 600);
    let title = gtk::Label::new(None);
    title.set_markup(&format!("<b>Je k dispozici Salamander RS {}</b>", release.version));
    title.set_xalign(0.0);
    content.append(&title);

    let text = match method {
        Some(Method::Installer) => "Program se po stažení zavře, nainstaluje novou verzi a znovu se spustí.",
        Some(_) => "Po stažení se systém zeptá na heslo správce a balíček nainstaluje.",
        None => {
            "Tato kopie programu není nainstalovaná z balíčku pro tento systém, takže se neumí \
             aktualizovat sama. Novou verzi najdete na stránce vydání."
        }
    };
    let explanation = gtk::Label::new(Some(&format!("Nyní používáte verzi {}. {text}", Version::current())));
    explanation.set_xalign(0.0);
    explanation.set_wrap(true);
    content.append(&explanation);

    if !release.notes.is_empty() {
        let notes = gtk::Label::new(Some(&release.notes));
        notes.set_xalign(0.0);
        notes.set_yalign(0.0);
        notes.set_wrap(true);
        for margin in [gtk::Label::set_margin_start, gtk::Label::set_margin_end, gtk::Label::set_margin_top, gtk::Label::set_margin_bottom] {
            margin(&notes, 8);
        }
        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_hscrollbar_policy(gtk::PolicyType::Never);
        scrolled.set_min_content_height(120);
        scrolled.set_max_content_height(300);
        scrolled.set_propagate_natural_height(true);
        scrolled.set_has_frame(true);
        scrolled.set_child(Some(&notes));
        content.append(&scrolled);
    }

    let page = gtk::Button::with_label("Stránka vydání");
    let later = gtk::Button::with_label("Později");
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    page.set_hexpand(true);
    page.set_halign(gtk::Align::Start);
    buttons.append(&page);
    buttons.append(&later);
    content.append(&buttons);

    let address = release.page();
    let weak_window = window.downgrade();
    page.connect_clicked(move |_| {
        gtk::UriLauncher::new(&address).launch(weak_window.upgrade().as_ref(), gio::Cancellable::NONE, |_| {});
    });
    let weak_dialog = dialog.downgrade();
    later.connect_clicked(move |_| {
        if let Some(dialog) = weak_dialog.upgrade() {
            dialog.close();
        }
    });
    let default = match method {
        None => page,
        Some(method) => {
            let install = gtk::Button::with_label("Aktualizovat");
            install.add_css_class("suggested-action");
            buttons.append(&install);
            let release = RefCell::new(Some(release));
            let (weak_dialog, weak_window, weak_state) = (dialog.downgrade(), window.downgrade(), Rc::downgrade(state));
            install.connect_clicked(move |_| {
                if let Some(dialog) = weak_dialog.upgrade() {
                    dialog.close();
                }
                if let (Some(window), Some(state), Some(release)) = (weak_window.upgrade(), weak_state.upgrade(), release.take()) {
                    download(&window, &state, release, method);
                }
            });
            install
        }
    };
    dialog.set_default_widget(Some(&default));
    dialog.present();
    default.grab_focus();
}

/// The window cannot be closed and no file operation started until the installation ends.
fn download(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, release: Release, method: Method) {
    if !state.background.is_empty() || !try_begin_busy(state) {
        return show_error(window, "Nejprve dokončete nebo zrušte probíhající operaci");
    }
    let version = release.version;
    let cancel = Arc::new(AtomicBool::new(false));
    let (progress_cancel, install_cancel) = (Arc::clone(&cancel), Arc::clone(&cancel));
    let progress = dialogs::Progress::new(window, &format!("Stahování verze {version}"), move || {
        progress_cancel.store(true, Ordering::Relaxed)
    });
    let (sender, receiver) = async_channel::unbounded();
    std::thread::spawn(move || {
        let result = release.download(method, &cancel, &mut |done, total| {
            let _ = sender.send_blocking(Err((done, total)));
        });
        let _ = sender.send_blocking(Ok(result));
    });
    let (window, state) = (window.clone(), Rc::clone(state));
    glib::spawn_future_local(async move {
        let result = loop {
            match receiver.recv().await {
                Ok(Err((done, total))) => progress.update(&format!("{} z {}", format_bytes(done), format_bytes(total))),
                Ok(Ok(result)) => break result,
                Err(_) => break Err("Stahování selhalo.".to_owned()),
            }
        };
        // Nothing can come between this question and the installation, both are in the main thread.
        let result = update::to_install(result, &install_cancel);
        progress.finish();
        match result {
            Ok(Some(package)) => install(&window, &state, version, method, package).await,
            Ok(None) => state.busy.set(false),
            Err(error) => {
                state.busy.set(false);
                show_error(&window, &error);
            }
        }
    });
}

#[cfg(windows)]
async fn install(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, _: Version, _: Method, package: PathBuf) {
    state.busy.set(false);
    match update::start_installer(&package) {
        // The installer waits for it.
        Ok(()) => window.close(),
        Err(error) => {
            update::remove(&package);
            show_error(window, &error);
        }
    }
}

#[cfg(not(windows))]
async fn install(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, version: Version, method: Method, package: PathBuf) {
    let installed = package.clone();
    let text = format!("Instaluji verzi {version}…");
    let result = wait::run(window, text, wait::Dismiss::Hide, move || update::install(method, &installed)).await;
    state.busy.set(false);
    match result {
        Some(Ok(update::Installed::Done)) => {
            update::remove(&package);
            state.updates.installed.set(version);
            state.updates.announce(None);
            offer_restart(window, version);
        }
        Some(Ok(update::Installed::Refused)) => {
            update::remove(&package);
            state.flash("Aktualizace zrušena");
        }
        // The message says where the package is.
        Some(Err(error)) => dialogs::info(window, "Aktualizace", &error),
        None => dialogs::info(window, "Aktualizace", "Instalace neočekávaně skončila."),
    }
}

#[cfg(not(windows))]
fn offer_restart(window: &gtk::ApplicationWindow, version: Version) {
    let weak_window = window.downgrade();
    let text = format!("Verze {version} je nainstalovaná a použije se po novém spuštění programu. Spustit ho znovu teď?");
    dialogs::confirm(window, "Aktualizace", &text, "Spustit znovu", move || {
        let (Some(window), Some(program)) = (weak_window.upgrade(), update::program()) else { return };
        // Closing saves the folders of the panels, which the new process then opens.
        window.close();
        if window.is_visible() {
            // An operation is still running.
            return;
        }
        if let Err(error) = std::process::Command::new(program).stdin(std::process::Stdio::null()).spawn() {
            eprintln!("salamander-rs: nelze spustit novou verzi: {error}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_is_due_once_a_day() {
        let now = 1_800_000_000;
        assert!(is_due(0, now));
        assert!(!is_due(now, now));
        assert!(!is_due(now - CHECK_INTERVAL + 1, now));
        assert!(is_due(now - CHECK_INTERVAL, now));
        assert!(is_due(now + 60, now));
    }
}
