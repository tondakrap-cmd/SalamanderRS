//! Database servers in the main window: what the keys do in a panel with databases or tables.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use super::{absolute_in, run_job, save_settings, show_error, WindowState};
use crate::dialogs;
use crate::document::Limit;
use crate::model::{count, format_bytes};
use crate::ops::OpKind;
use crate::panel::Panel;
use crate::sql::{self, backup, restore, Place};
use crate::sql_ui;
use crate::table_view;
use crate::wait;

/// Bytes of the values shown by the viewer.
const MAX_TABLE: usize = 10 * 1024 * 1024;

pub(super) const SQL_UNSUPPORTED: &str =
    "V databázích to nejde, měnit je lze jen obnovou ze zálohy. K dispozici je procházení, F3 nebo Enter na tabulce (prvních \
     1000 řádků), Alt+Enter (vlastnosti), Alt+Shift+Enter (velikosti databází) a záloha do složky v druhém panelu (F5). \
     F5 ze složky zálohy do panelu se serverem databázi obnoví.";

/// What a panel with databases has under the cursor.
fn cursor(panel: &Panel) -> Option<Place> {
    panel.cursor_entry().and_then(|entry| entry.with_entry(|item| Place::parse(&item.path)))
}

pub(super) fn sql_activate(window: &gtk::ApplicationWindow, panel: &Panel) {
    match cursor(panel) {
        Some(place) if place.table.is_some() => sql_view(window, panel),
        Some(place) => panel.navigate(&place.path()),
        None => {}
    }
}

pub(super) fn sql_view(window: &gtk::ApplicationWindow, panel: &Panel) {
    let Some(place) = cursor(panel).filter(|place| place.table.is_some()) else { return };
    let title = place.title();
    let limit = Limit { rows: sql::SHOWN_ROWS, text: MAX_TABLE };
    wait::then(window, format!("Načítám {title}…"), move || sql::read_table(&place, limit), move |window, result| match result {
        Ok(table) => table_view::open(window, &title, table),
        Err(error) => show_error(window, &format!("Nelze zobrazit {title}: {error}")),
    });
}

pub(super) fn sql_info(window: &gtk::ApplicationWindow, panel: &Panel) {
    let Some(place) = cursor(panel) else { return };
    let text = format!("Zjišťuji vlastnosti {}…", place.title());
    let (shown, panel) = (place.clone(), panel.clone());
    wait::then(window, text, move || sql::describe(&place), move |window, result| match result {
        Ok(text) => {
            // The list did not know it yet.
            if let Some(entry) = sql::known_database(&shown) {
                panel.update_entry(entry);
            }
            dialogs::info(window, "Vlastnosti v databázi", &text);
        }
        Err(error) => show_error(window, &format!("Vlastnosti nelze zjistit: {error}")),
    });
}

/// Goes through the marked databases, or through all, and fills in their sizes, rows and times
/// of changes. The user can go on working; the same key ends it.
pub(super) fn count_databases(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    const KEY: &str = "Alt+Shift+Enter";
    let panel = state.active_panel().clone();
    let Some(root) = panel.sql() else { return show_error(window, super::unsupported(&panel).unwrap_or_default()) };
    if let Some(running) = state.counting.take() {
        running.store(true, Ordering::Relaxed);
        return state.flash("Zjišťování velikostí databází ukončeno");
    }
    if root.database.is_some() {
        return state.flash("Velikosti a počty řádků tabulek už jsou v seznamu");
    }
    let places: Vec<Place> = panel.marked_or_all().iter().filter_map(|path| Place::parse(path)).collect();
    if places.is_empty() {
        return;
    }
    let connection = match sql::conn::connected(&root.id) {
        Ok(connection) => connection,
        Err(error) => return show_error(window, &error),
    };
    let cancel = Arc::new(AtomicBool::new(false));
    state.counting.replace(Some(Arc::clone(&cancel)));
    let count = places.len();
    state.flash(&format!("Zjišťuji velikosti databází: 0 z {count}   ({KEY} ukončí)"));
    let (sender, receiver) = async_channel::unbounded();
    let (worker_cancel, worker_connection) = (Arc::clone(&cancel), Arc::clone(&connection));
    std::thread::spawn(move || {
        sql::count_databases(&worker_connection, places, |place, result| {
            sender.send_blocking((place, result)).is_ok() && !worker_cancel.load(Ordering::Relaxed)
        });
    });
    let (weak_state, weak_window) = (Rc::downgrade(state), window.downgrade());
    glib::spawn_future_local(async move {
        let (mut done, mut size, mut failed) = (0, 0, Vec::new());
        while let Ok((place, result)) = receiver.recv().await {
            let Some(state) = weak_state.upgrade() else { return cancel.store(true, Ordering::Relaxed) };
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            // The user has disconnected or connected anew, or the panel shows something else.
            if !connection.is_current() || panel.sql().is_none_or(|shown| shown.id != root.id) {
                cancel.store(true, Ordering::Relaxed);
                break;
            }
            done += 1;
            match result {
                Ok(totals) => {
                    size += totals.size;
                    if let Some(entry) = sql::known_database(&place) {
                        panel.update_entry(entry);
                    }
                }
                Err(error) => failed.push(format!("{}: {error}", place.name())),
            }
            state.flash(&format!("Zjišťuji velikosti databází: {done} z {count}   ({KEY} ukončí)"));
        }
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
        state.counting.take();
        if panel.sql().as_ref() == Some(&root) {
            // Puts them in order when they are sorted by what has just been found out.
            panel.reload();
        }
        let done = done - failed.len();
        state.flash(&format!("Zjištěno: {}, celkem {}", self::count(done, "databáze", "databáze", "databází"), format_bytes(size)));
        if !failed.is_empty() {
            failed.truncate(10);
            show_error(&window, &format!("Některé databáze se nepodařilo přečíst:\n{}", failed.join("\n")));
        }
    });
}

/// F5 when at least one of the panels shows databases.
pub(super) fn begin_sql_copy(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, kind: OpKind) {
    let (source, target) = (state.active_panel().clone(), state.other_panel());
    let Some(place) = source.sql() else {
        return begin_restore(window, state, kind);
    };
    if kind == OpKind::Move {
        return show_error(window, SQL_UNSUPPORTED);
    }
    if target.sql().is_some() {
        return show_error(window, "Kopírovat rovnou mezi servery zatím nejde. Databázi nejdřív zálohujte do složky (F5) a pak ji z ní F5 obnovte na druhém serveru.");
    }
    if target.is_remote() || target.archive().is_some() {
        return show_error(window, "Databáze jde zálohovat jen do místní složky; otevřete ji v druhém panelu.");
    }
    let connection = match sql::conn::connected(&place.id) {
        Ok(connection) => connection,
        Err(error) => return show_error(window, &error),
    };
    let places = source.sql_selection();
    let used_marks = source.with_used_marks();
    let what = match &places[..] {
        [] => return,
        [one] => format!("„{}“", one.title()),
        [first, ..] if first.table.is_none() => count(places.len(), "databázi", "databáze", "databází"),
        _ => format!("{} z databáze „{}“", count(places.len(), "tabulku", "tabulky", "tabulek"), place.title()),
    };
    let base = target.dir();
    let (weak_state, weak_window) = (Rc::downgrade(state), window.downgrade());
    let message = format!("Zálohovat {what} z {} do složky:", connection.label());
    sql_ui::backup_dialog(window, &message, &base.clone(), move |chosen| {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
        let options = backup::Options {
            dest: absolute_in(&base, &chosen.dest.to_string_lossy()),
            format: chosen.format,
            overwrite: chosen.overwrite,
            program: state.config.borrow().dump_program.clone(),
        };
        let (connection, places) = (connection.clone(), places.clone());
        run_job(
            &window,
            &state,
            "Zálohuji databázi",
            used_marks.clone(),
            Box::new(move |cancel, progress: &mut dyn FnMut(&Path)| backup::run(&connection, &places, &options, cancel, progress)),
        );
    });
}

/// F5 from a directory to a server: restores backups of whole databases.
fn begin_restore(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, kind: OpKind) {
    let (source, target) = (state.active_panel().clone(), state.other_panel());
    let Some(place) = target.sql() else { return };
    if kind == OpKind::Move {
        return show_error(window, "Přesunout do databáze nic nejde. Zálohu z ní obnoví F5.");
    }
    if source.is_remote() || source.archive().is_some() {
        return show_error(window, "Databázi jde obnovit jen ze zálohy v místní složce; nejdřív ji tam zkopírujte.");
    }
    let connection = match sql::conn::connected(&place.id) {
        Ok(connection) => connection,
        Err(error) => return show_error(window, &error),
    };
    let paths = source.selected_or_cursor();
    if paths.is_empty() {
        return;
    }
    let used_marks = source.with_used_marks();
    let weak_state = Rc::downgrade(state);
    let read = move || paths.iter().map(|path| restore::Backup::read(path)).collect::<Result<Vec<_>, _>>();
    wait::then(window, "Čtu zálohu…".to_owned(), read, move |window, backups| {
        let Some(state) = weak_state.upgrade() else { return };
        let mut backups = match backups {
            Ok(backups) => backups,
            Err(error) => return show_error(window, &error),
        };
        let files = count(backups.iter().map(|backup| backup.files.len()).sum(), "soubor", "soubory", "souborů");
        let size = format_bytes(backups.iter().map(|backup| backup.size).sum());
        let rest = if state.config.borrow().protect_databases {
            "Existující databázi program nepřepíše (Nástroje → Nastavení → Databáze)."
        } else {
            "Když databáze na serveru už je, program se před přepsáním zeptá."
        };
        let to = connection.label();
        let title = "Obnovit databázi ze zálohy";
        let (weak_state, weak_window) = (Rc::downgrade(&state), window.downgrade());
        if backups.len() == 1 {
            let backup = backups.remove(0);
            let name = backup.database.clone();
            let label = format!("Obnovit „{name}“ ({files}, {size})\nna server {to} pod jménem:\n\n{rest}");
            dialogs::prompt(window, title, &label, &name, "Obnovit", move |target| {
                let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
                let item = restore::Item { backup, target: target.trim().to_owned(), overwrite: false };
                restore_items(&window, &state, connection, vec![item], used_marks);
            });
        } else {
            let names: Vec<String> = backups.iter().take(10).map(|backup| format!("„{}“", backup.database)).collect();
            let more = if backups.len() > names.len() { " a další" } else { "" };
            let what = count(backups.len(), "databázi", "databáze", "databází");
            let message = format!("Obnovit {what} ({files}, {size}) na server {to}?\n\n{}{more}\n\n{rest}", names.join(", "));
            dialogs::confirm(window, title, &message, "Obnovit", move || {
                let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
                let item = |backup: restore::Backup| restore::Item { target: backup.database.clone(), backup, overwrite: false };
                restore_items(&window, &state, connection, backups.into_iter().map(item).collect(), used_marks);
            });
        }
    });
}

/// Restores the backups, unless their databases exist and the user does not want to replace them.
fn restore_items(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    connection: Arc<sql::conn::Connection>,
    mut items: Vec<restore::Item>,
    used_marks: Option<Panel>,
) {
    if let Some(error) = items.iter().find_map(|item| restore::check_name(&item.target).err()) {
        return show_error(window, &error);
    }
    let names: Vec<String> = items.iter().map(|item| item.target.clone()).collect();
    let looking = Arc::clone(&connection);
    let weak_state = Rc::downgrade(state);
    wait::then(window, "Zjišťuji, co na serveru je…".to_owned(), move || restore::existing(&looking, &names), move |window, there| {
        let Some(state) = weak_state.upgrade() else { return };
        let there = match there {
            Ok(there) => there,
            Err(error) => return show_error(window, &format!("Databázi nejde obnovit: {error}")),
        };
        let start = move |window: &gtk::ApplicationWindow, state: &Rc<WindowState>, items: Vec<restore::Item>| {
            let program = state.config.borrow().dump_program.clone();
            run_job(
                window,
                state,
                "Obnovuji databázi",
                used_marks,
                Box::new(move |cancel, progress: &mut dyn FnMut(&Path)| restore::run(&connection, &items, program.as_deref(), cancel, progress)),
            );
        };
        if there.is_empty() {
            return start(window, &state, items);
        }
        let names = there.iter().map(|name| format!("„{name}“")).collect::<Vec<_>>().join(", ");
        if state.config.borrow().protect_databases {
            return show_error(
                window,
                &format!(
                    "Na serveru už je: {names}. Nic se nezměnilo.\n\nObnovte zálohu pod jiným jménem, nebo přepsání povolte v \
                     Nástroje → Nastavení → Databáze."
                ),
            );
        }
        for item in &mut items {
            item.overwrite = there.contains(&item.target);
        }
        let message = format!(
            "Na serveru už je: {names}.\n\nTabulky ze zálohy nahradí stejnojmenné tabulky i s daty, ostatní zůstanou. \
             Nejde to vrátit, a když se obnova přeruší, zůstane databáze obnovená jen zčásti."
        );
        let (weak_state, weak_window) = (Rc::downgrade(&state), window.downgrade());
        dialogs::confirm(window, "Přepsat existující databázi?", &message, "Přepsat", move || {
            let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
            start(&window, &state, items);
        });
    });
}

/// Whether restoring leaves databases that exist alone, as an action for the settings.
pub(super) fn install_protect_databases(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let protect = state.config.borrow().protect_databases;
    let action = gio::SimpleAction::new_stateful("protect-databases", None, &protect.to_variant());
    let weak_state = Rc::downgrade(state);
    action.connect_activate(move |action, _| {
        let protect = !action.state().and_then(|state| state.get::<bool>()).unwrap_or(true);
        action.set_state(&protect.to_variant());
        if let Some(state) = weak_state.upgrade() {
            state.config.borrow_mut().protect_databases = protect;
            save_settings(&state);
        }
    });
    window.add_action(&action);
}

/// The path to the program for backups as an action, so that the settings can change it.
pub(super) fn install_dump_program(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let current = state.config.borrow().dump_program.as_ref().map(|path| path.to_string_lossy().into_owned());
    let action = gio::SimpleAction::new_stateful("dump-program", None, &current.unwrap_or_default().to_variant());
    let weak_state = Rc::downgrade(state);
    action.connect_change_state(move |action, value| {
        let (Some(value), Some(state)) = (value, weak_state.upgrade()) else { return };
        let text = value.get::<String>().unwrap_or_default();
        action.set_state(value);
        state.config.borrow_mut().dump_program = (!text.is_empty()).then(|| PathBuf::from(text));
        save_settings(&state);
    });
    window.add_action(&action);
}
