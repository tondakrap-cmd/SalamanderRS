//! OneDrive and Google Drive in the main window: opening accounts and operations on panels that
//! show them.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use super::{
    edit_file, ensure_vault, open_file, run_job, run_path_mutation, set_active_panel, show_error, show_operation,
    try_begin_busy, validate_name, Line, PathChange, WhichPanel, WindowState,
};
use crate::cloud_drives;
use crate::cloud_ui;
use crate::dialogs;
use crate::drive::{self, transfer, Account, Drives, Endpoints, Kind, Place};
use crate::model::count_items;
use crate::ops::{self, ConflictAction, OpEvent, OpKind};
use crate::panel::Panel;
use crate::vault::{self, Vault};
use crate::viewer;
use crate::wait;

pub(super) const CLOUD_UNSUPPORTED: &str =
    "V cloudu tato operace není podporována. K dispozici je procházení, F3 a F4, kopírování a \
     přesun (F5, F6), F2, F7, Shift+F4 a F8.";

// ---- Accounts ----

/// Unlocks the accounts when it is needed, then runs `then`.
fn with_drives(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    then: impl FnOnce(&gtk::ApplicationWindow, &Rc<WindowState>, &Arc<Drives>) + 'static,
) {
    if let Ok(drives) = drive::global() {
        return then(window, state, drives);
    }
    let opened = |state: &Rc<WindowState>| -> Result<(), String> {
        let mut vault = Vault::load(&vault::default_path())?.ok_or("Trezor neexistuje")?;
        let key = state.vault_key.borrow();
        let key = key.as_ref().ok_or("Trezor je zamčený")?;
        let secret = match vault.get(key, cloud_drives::VAULT_ID)? {
            Some(secret) => secret,
            None => {
                let secret = cloud_drives::new_key();
                vault.set(key, cloud_drives::VAULT_ID, &secret)?;
                secret
            }
        };
        drive::set_global(cloud_drives::load(cloud_drives::accounts_path(), &secret, Endpoints::default())?);
        Ok(())
    };
    ensure_vault(
        window,
        state,
        true,
        Box::new(move |window, state| match opened(state).and_then(|()| drive::global().map_err(|error| error.to_string())) {
            Ok(drives) => then(window, state, drives),
            Err(error) => show_error(window, &error),
        }),
    );
}

pub(super) fn open_cloud_manager(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let which = state.active.get();
    with_drives(window, state, move |window, state, drives| {
        let run = |action: fn(&gtk::ApplicationWindow, &Rc<WindowState>, Kind, &str, WhichPanel)| {
            let (weak_window, weak_state) = (window.downgrade(), Rc::downgrade(state));
            Box::new(move |account: &Account| {
                if let (Some(window), Some(state)) = (weak_window.upgrade(), weak_state.upgrade()) {
                    action(&window, &state, account.kind, &account.name, which);
                }
            })
        };
        let actions = cloud_ui::ManagerActions {
            open: run(open_account),
            sign_in: run(sign_in),
            gone: run(|_, state, kind, name, _| {
                for panel in [&state.left, &state.right] {
                    if panel.cloud().is_some_and(|place| place.kind == kind && place.account == name) {
                        panel.navigate_home();
                    }
                }
            }),
        };
        cloud_ui::account_manager(window, drives, actions);
    });
}

/// Shows the files of an account, after signing in when it is needed.
pub(super) fn open_account(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, kind: Kind, name: &str, which: WhichPanel) {
    let name = name.to_owned();
    with_drives(window, state, move |window, state, drives| {
        let known = drives.accounts().into_iter().find(|(account, _)| account.kind == kind && account.name == name);
        match known {
            Some((account, true)) => show_in(state, which, &account.root()),
            Some((_, false)) => sign_in(window, state, kind, &name, which),
            None => show_error(window, "Účet neexistuje."),
        }
    });
}

fn show_in(state: &Rc<WindowState>, which: WhichPanel, root: &str) {
    let panel = state.panel(which);
    panel.navigate(Path::new(root));
    set_active_panel(state, which);
    panel.focus();
}

fn sign_in(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, kind: Kind, name: &str, which: WhichPanel) {
    let Ok(drives) = drive::global() else { return };
    if !try_begin_busy(state) {
        return show_error(window, "Předchozí operace ještě běží.");
    }
    // Only opens a port on this computer, so it does not block.
    let address = match drives.start_sign_in(kind, name) {
        Ok(address) => address,
        Err(error) => {
            state.busy.set(false);
            return show_error(window, &error.to_string());
        }
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&cancel);
    let progress = dialogs::Progress::new(window, "Přihlášení", move || stop.store(true, Ordering::Relaxed));
    progress.update("Přihlaste se v prohlížeči a pak se vraťte sem.");
    let (weak, stop) = (window.downgrade(), Arc::clone(&cancel));
    cloud_ui::browse(Some(window.upcast_ref()), &address, move |error| {
        stop.store(true, Ordering::Relaxed);
        if let Some(window) = weak.upgrade() {
            show_error(&window, &format!("Prohlížeč nejde otevřít: {error}"));
        }
    });
    let (sender, receiver) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = sender.send_blocking(drives.finish_sign_in(&cancel));
    });
    let (weak_window, weak_state) = (window.downgrade(), Rc::downgrade(state));
    let root = format!("{}://{name}", kind.key());
    glib::spawn_future_local(async move {
        let Ok(result) = receiver.recv().await else { return };
        progress.finish();
        let (Some(window), Some(state)) = (weak_window.upgrade(), weak_state.upgrade()) else { return };
        state.busy.set(false);
        match result {
            Ok(()) => show_in(&state, which, &root),
            Err(drive::Error::Cancelled) => state.flash("Přihlášení zrušeno"),
            Err(error) => show_error(&window, &format!("Přihlášení selhalo: {error}")),
        }
    });
}

// ---- Operations on panels ----

/// The entry under the cursor of a panel in the cloud and whether it is a directory.
fn cursor(panel: &Panel) -> Option<(Place, bool)> {
    let entry = panel.cursor_entry()?;
    entry.with_entry(|item| Some((Place::parse_cloud(&item.path)?, item.is_dir_like())))
}

/// Downloads a copy; `then` gets it with the version it had. Only what can be uploaded back is
/// downloaded `to_edit`.
fn with_copy(window: &gtk::ApplicationWindow, place: Place, to_edit: bool, then: impl FnOnce(&gtk::ApplicationWindow, PathBuf, String) + 'static) {
    let name = drive::split(&place.path).1;
    let text = format!("Stahuji {name}…");
    let work = move || {
        let drives = drive::global().map_err(|error| error.to_string())?;
        if to_edit {
            let converted = drives.service_of(&place).and_then(|service| service.is_converted(&place.path, &AtomicBool::new(false)));
            if converted.map_err(|error| error.to_string())? {
                return Err("tento dokument lze jen zobrazit, upravte ho na webu služby".to_owned());
            }
        }
        cloud_drives::download_to_temp(drives, &place)
    };
    wait::then(window, text, work, |window, result| match result {
        Ok((path, version)) => then(window, path, version),
        Err(error) => show_error(window, &format!("Soubor nejde otevřít: {error}")),
    });
}

pub(super) fn cloud_activate(window: &gtk::ApplicationWindow, panel: &Panel) {
    match cursor(panel) {
        Some((place, true)) => panel.navigate(Path::new(&place.text())),
        Some((place, false)) => with_copy(window, place, false, |window, path, _| open_file(window, path)),
        None => {}
    }
}

pub(super) fn cloud_view(window: &gtk::ApplicationWindow, panel: &Panel) {
    if let Some((place, false)) = cursor(panel) {
        with_copy(window, place, false, |window, path, _| viewer::open(window, &path));
    }
}

pub(super) fn cloud_open_external(window: &gtk::ApplicationWindow, panel: &Panel) {
    if let Some((place, false)) = cursor(panel) {
        with_copy(window, place, false, |window, path, _| open_file(window, path));
    }
}

/// A downloaded file whose changes go back to the cloud.
struct Edited {
    place: Place,
    copy: PathBuf,
    /// The version the copy comes from.
    version: RefCell<String>,
    uploading: Cell<bool>,
    /// Saved again during the upload.
    again: Cell<bool>,
    state: std::rc::Weak<WindowState>,
    window: glib::WeakRef<gtk::ApplicationWindow>,
}

/// An unknown version differs from every other, so that saving asks. An empty one is not checked.
fn known(version: String) -> String {
    if version.is_empty() { "unknown".to_owned() } else { version }
}

impl Edited {
    fn upload(self: &Rc<Self>, overwrite: bool) {
        if self.uploading.replace(true) {
            return self.again.set(true);
        }
        let (place, copy) = (self.place.clone(), self.copy.clone());
        let expected = if overwrite { String::new() } else { self.version.borrow().clone() };
        let (sender, receiver) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            let send = || {
                let drives = drive::global()?;
                transfer::save(drives, &copy, &place, &expected, &cancel, &mut Quiet)
            };
            let _ = sender.send_blocking(send());
        });
        let edited = Rc::clone(self);
        glib::spawn_future_local(async move {
            let Ok(result) = receiver.recv().await else { return };
            edited.uploading.set(false);
            let (Some(state), Some(window)) = (edited.state.upgrade(), edited.window.upgrade()) else { return };
            let name = drive::split(&edited.place.path).1.to_owned();
            match result {
                Ok(version) => {
                    *edited.version.borrow_mut() = known(version);
                    state.flash(&format!("Změny nahrány do cloudu: {name}"));
                    state.left.reload();
                    state.right.reload();
                    if edited.again.take() {
                        edited.upload(false);
                    }
                }
                Err(drive::Error::Other(error)) if error == drive::VERSION_CHANGED => {
                    edited.again.set(false);
                    let message = format!("Soubor {name} mezitím v cloudu někdo změnil. Když ho přepíšete, ty změny se ztratí.");
                    let edited = Rc::clone(&edited);
                    dialogs::confirm(&window, "Soubor se mezitím změnil", &message, "Přepsat", move || edited.upload(true));
                }
                Err(error) => {
                    edited.again.set(false);
                    let copy = edited.copy.to_string_lossy();
                    show_error(&window, &format!("Soubor {name} se nepodařilo nahrát do cloudu: {error}\n\nVaše úpravy jsou v souboru {copy}. Nové uložení v editoru to zkusí znovu."));
                }
            }
        });
    }
}

struct Quiet;

impl transfer::Listener for Quiet {
    fn progress(&mut self, _: &str, _: u64, _: u64) {}

    fn conflict(&mut self, _: &str, _: &str) -> ConflictAction {
        ConflictAction::Abort
    }
}

/// F4: edits a downloaded copy and uploads it back whenever the editor saves it.
pub(super) fn cloud_edit(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let Some((place, is_dir)) = cursor(state.active_panel()) else { return };
    if is_dir {
        return show_error(window, "Adresář nelze upravit; použijte Enter");
    }
    let weak_state = Rc::downgrade(state);
    with_copy(window, place.clone(), true, move |window, copy, version| {
        let Some(state) = weak_state.upgrade() else { return };
        let Ok(monitor) = gio::File::for_path(&copy).monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) else {
            return show_error(window, "Nelze sledovat změny upravovaného souboru");
        };
        let edited = Rc::new(Edited {
            place,
            copy: copy.clone(),
            version: RefCell::new(known(version)),
            uploading: Cell::new(false),
            again: Cell::new(false),
            state: weak_state,
            window: window.downgrade(),
        });
        let pending = Rc::new(Cell::new(false));
        monitor.connect_changed(move |_, _, _, event| {
            if !matches!(event, gio::FileMonitorEvent::ChangesDoneHint | gio::FileMonitorEvent::Created) || pending.replace(true) {
                return;
            }
            // Editors save in bursts; upload once things settle.
            let (pending, edited) = (Rc::clone(&pending), Rc::clone(&edited));
            glib::timeout_add_local_once(Duration::from_millis(500), move || {
                pending.set(false);
                edited.upload(false);
            });
        });
        state.remote_edits.borrow_mut().push(monitor);
        edit_file(window, &copy);
        state.flash("Upravuje se kopie souboru; každé uložení v editoru se nahraje zpět do cloudu");
    });
}

pub(super) fn cloud_create(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, directory: &Place, file: bool) {
    let (panel, directory) = (state.active_panel().clone(), directory.clone());
    let (weak_state, weak_window) = (Rc::downgrade(state), window.downgrade());
    let (title, label) = if file { ("Nový soubor v cloudu", "Jméno souboru:") } else { ("Nová složka v cloudu", "Jméno složky:") };
    dialogs::prompt(window, title, label, "", "Vytvořit", move |name| {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
        if let Err(message) = validate_name(&name) {
            return show_error(&window, &message);
        }
        let place = directory.join(&name);
        let change = if file { PathChange::NewFile } else { PathChange::NewDir };
        run_path_mutation(&window, &state, panel, PathBuf::from(place.text()), change, move || {
            let created = drive::global().and_then(|drives| {
                transfer::create(&*drives.service_of(&place)?, &place.path, !file, &AtomicBool::new(false))
            });
            created.map_err(|error| format!("Vytvoření selhalo {}: {error}", place.text()))
        }, |_| {});
    });
}

pub(super) fn cloud_rename(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let panel = state.active_panel().clone();
    let Some((old, _)) = cursor(&panel) else { return };
    let (directory, initial) = drive::split(&old.path);
    let directory = Place { path: directory.to_owned(), ..old.clone() };
    let (weak_state, weak_window) = (Rc::downgrade(state), window.downgrade());
    let initial = initial.to_owned();
    dialogs::prompt(window, "Přejmenovat v cloudu", "Nové jméno:", &initial.clone(), "Přejmenovat", move |name| {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
        if let Err(message) = validate_name(&name) {
            return show_error(&window, &message);
        }
        if name == initial {
            return;
        }
        let new = directory.join(&name);
        run_path_mutation(&window, &state, panel, PathBuf::from(new.text()), PathChange::Rename, move || {
            let renamed = drive::global()
                .and_then(|drives| drives.service_of(&old)?.rename(&old.path, &new.path, &AtomicBool::new(false)));
            renamed.map_err(|error| format!("Přejmenování selhalo {}: {error}", old.text()))
        }, |_| {});
    });
}

pub(super) fn cloud_delete(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let paths = state.active_panel().selected_or_cursor();
    let what = match paths.as_slice() {
        [] => return,
        [path] => format!("„{}“", wait::name(path)),
        paths => count_items(paths.len()),
    };
    let (weak_state, weak_window) = (Rc::downgrade(state), window.downgrade());
    dialogs::confirm(window, "Smazat v cloudu", &format!("Přesunout {what} do koše cloudové služby?"), "Přesunout do koše", move || {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
        run_job(&window, &state, "Přesouvám do koše služby", None, Box::new(move |cancel, progress| {
            match drive::global() {
                Ok(drives) => transfer::delete(drives, &paths, cancel, &mut Paths(progress)),
                Err(error) => {
                    let mut result = crate::archive::JobResult::default();
                    result.errors.push(crate::model::OpError { source: PathBuf::new(), target: None, error: error.to_string() });
                    result
                }
            }
        }));
    });
}

/// Passes on only what is being worked on.
struct Paths<'a>(&'a mut dyn FnMut(&Path));

impl transfer::Listener for Paths<'_> {
    fn progress(&mut self, path: &str, _: u64, _: u64) {
        (self.0)(Path::new(path));
    }

    fn conflict(&mut self, _: &str, _: &str) -> ConflictAction {
        ConflictAction::Abort
    }
}

pub(super) fn cloud_info(window: &gtk::ApplicationWindow, panel: &Panel) {
    let (Some((place, _)), Some(entry)) = (cursor(panel), panel.cursor_entry()) else { return };
    let size = entry.display_size();
    let time = entry.with_entry(|item| crate::model::format_time(item.modified, "%Y-%m-%d %H:%M:%S"));
    let text = format!(
        "Název: {}\nCesta: {}\nÚčet: {}: {}\nVelikost: {size}\nZměněno: {time}",
        drive::split(&place.path).1,
        place.path,
        place.kind.label(),
        place.account
    );
    dialogs::info(window, "Vlastnosti položky v cloudu", &text);
}

/// Sends the progress of a transfer to the window of the operation.
struct Reporter {
    line: Line,
    last: Option<Instant>,
}

impl transfer::Listener for Reporter {
    fn progress(&mut self, path: &str, done: u64, total: u64) {
        if done == 0 {
            // Only between files, because the server would not wait in the middle of one.
            ops::wait_while_paused(&self.line.paused, &self.line.cancel);
        }
        if self.last.is_some_and(|last| last.elapsed() < Duration::from_millis(100)) {
            return;
        }
        self.last = Some(Instant::now());
        let current = PathBuf::from(path);
        // The number of files is not known, the sizes are of the current one.
        let event = match total {
            0 => OpEvent::Preparing { current },
            _ => OpEvent::Progress(ops::OpProgress { done_files: 0, done_bytes: done, total_files: 0, total_bytes: total, current }),
        };
        let _ = self.line.events.send_blocking(event);
    }

    fn conflict(&mut self, source: &str, target: &str) -> ConflictAction {
        self.last = None;
        let conflict = ops::Conflict { source: source.into(), target: target.into(), arrived: false };
        ops::ask(OpEvent::Conflict(conflict), &self.line.events, &self.line.replies, &self.line.cancel)
    }
}

/// F5 and F6 when at least one panel shows the cloud and none an archive or a server.
pub(super) fn begin_cloud_transfer(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, kind: OpKind) {
    let source_panel = state.active_panel().clone();
    let sources = source_panel.selected_or_cursor();
    let used_marks = source_panel.with_used_marks();
    let what = match sources.as_slice() {
        [] => return,
        [path] => format!("„{}“", wait::name(path)),
        paths => count_items(paths.len()),
    };
    let target = state.other_panel().location().display();
    let (title, verb) = match kind {
        OpKind::Copy => ("Kopírování", "Kopírovat"),
        OpKind::Move => ("Přesouvání", "Přesunout"),
    };
    let (weak_state, weak_window) = (Rc::downgrade(state), window.downgrade());
    dialogs::prompt(window, verb, &format!("{verb} {what} do:"), &target.to_string_lossy(), verb, move |target| {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
        let target = source_panel.resolve_path(Path::new(&target));
        if Place::parse_cloud(&target).is_none() && !target.is_absolute() {
            return show_error(&window, "Zadejte úplnou cestu ke složce v počítači nebo v cloudu.");
        }
        let drives = match drive::global() {
            Ok(drives) => drives,
            Err(error) => return show_error(&window, &error.to_string()),
        };
        if !try_begin_busy(&state) {
            return;
        }
        show_operation(&window, &state, used_marks, title, move |line| {
            std::thread::spawn(move || {
                let (events, cancel) = (line.events.clone(), Arc::clone(&line.cancel));
                let mut reporter = Reporter { line, last: None };
                let result = transfer::run(drives, kind == OpKind::Move, &sources, &target, &cancel, &mut reporter);
                let outcome = if result.cancelled { ops::Outcome::Cancelled } else { ops::Outcome::Completed };
                let _ = events.send_blocking(OpEvent::Finished(ops::OpResult {
                    outcome,
                    errors: result.errors,
                    placed: Vec::new(),
                    replaced: Default::default(),
                }));
            });
        }, |_, _| {});
    });
}

/// A part of the test of the window, GTK works only in one thread.
#[cfg(test)]
pub(super) fn panel_shows_the_cloud(wait_for: fn(&str, &dyn Fn() -> bool)) {
    let drives = drive::tests::shared();
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("a.txt");
    std::fs::write(&file, "alfa").unwrap();
    let root = Place::parse_cloud(Path::new("onedrive://Práce")).unwrap();
    let service = drives.service_of(&root).unwrap();
    transfer::create(&*service, "/složka", true, &AtomicBool::new(false)).unwrap();

    let send = |overwrite: ConflictAction| {
        let (events, received) = async_channel::unbounded();
        let (answer, replies) = std::sync::mpsc::channel();
        answer.send(overwrite).unwrap();
        let mut reporter = Reporter { line: Line { events, replies, cancel: Arc::default(), paused: Arc::default() }, last: None };
        let target = Path::new("onedrive://Práce/složka");
        let result = transfer::run(drives, false, &[file.clone()], target, &AtomicBool::new(false), &mut reporter);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        drop(reporter);
        std::iter::from_fn(|| received.recv_blocking().ok()).filter(|event| matches!(event, OpEvent::Conflict(_))).count()
    };
    assert_eq!((send(ConflictAction::Abort), send(ConflictAction::Skip)), (0, 1));

    let panel = Panel::new(Some(temp.path()), None, false, false);
    wait_for("directory", &|| panel.shown_names() == ["a.txt"]);
    panel.navigate(Path::new("onedrive://Práce/složka"));
    wait_for("cloud", &|| panel.cloud().is_some() && panel.shown_names() == ["a.txt"]);
    assert!(panel.is_remote() && panel.remote().is_none() && panel.hotpath_target().is_none());
    assert_eq!(panel.selected_or_cursor(), [PathBuf::from("onedrive://Práce/složka/a.txt")]);
    assert_eq!(cursor(&panel).unwrap().0.path, "/složka/a.txt");
    // Names typed into the path entry belong to the shown directory.
    assert_eq!(Place::parse_cloud(&panel.resolve_path(Path::new("../b"))).unwrap().path, "/b");
    panel.navigate_parent();
    wait_for("parent", &|| panel.shown_names() == ["složka"]);
    assert_eq!(cursor(&panel).map(|(place, is_dir)| (place.path, is_dir)), Some(("/složka".to_owned(), true)));
    // Also from a server, whose panel takes relative paths as its own.
    panel.pretend_remote("test");
    assert!(panel.remote().is_some());
    panel.navigate(Path::new("onedrive://Práce/složka"));
    wait_for("cloud from a server", &|| panel.cloud().is_some_and(|place| place.path == "/složka") && panel.shown_names() == ["a.txt"]);
    panel.navigate(temp.path());
    wait_for("back", &|| panel.cloud().is_none() && panel.shown_names() == ["a.txt"]);
}
