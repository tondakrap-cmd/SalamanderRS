//! Database servers in the main window: what the keys do in a panel with databases or tables.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::prelude::*;

use super::{absolute_in, run_job, save_settings, show_error, WindowState};
use crate::dialogs;
use crate::document::Limit;
use crate::model::count;
use crate::ops::OpKind;
use crate::panel::Panel;
use crate::sql::{self, backup, Place};
use crate::sql_ui;
use crate::viewer;
use crate::wait;

pub(super) const SQL_UNSUPPORTED: &str =
    "Databáze jsou zatím jen pro čtení. K dispozici je procházení, F3 nebo Enter na tabulce (prvních \
     1000 řádků), Alt+Enter (vlastnosti) a záloha do složky v druhém panelu (F5).";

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
    viewer::open_text(window, place.title(), move |limit| sql::read_table(&place, Limit { rows: sql::SHOWN_ROWS, ..limit }));
}

pub(super) fn sql_info(window: &gtk::ApplicationWindow, panel: &Panel) {
    let Some(place) = cursor(panel) else { return };
    let text = format!("Zjišťuji vlastnosti {}…", place.title());
    wait::then(window, text, move || sql::describe(&place), |window, result| match result {
        Ok(text) => dialogs::info(window, "Vlastnosti v databázi", &text),
        Err(error) => show_error(window, &format!("Vlastnosti nelze zjistit: {error}")),
    });
}

/// F5 when at least one of the panels shows databases.
pub(super) fn begin_sql_copy(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, kind: OpKind) {
    let (source, target) = (state.active_panel().clone(), state.other_panel());
    let Some(place) = source.sql() else {
        return show_error(window, "Databáze jsou zatím jen pro čtení, kopírovat do nich nejde.");
    };
    if kind == OpKind::Move {
        return show_error(window, SQL_UNSUPPORTED);
    }
    if target.sql().is_some() {
        return show_error(window, "Kopírování mezi databázemi zatím není podporováno. V druhém panelu otevřete složku a F5 do ní databázi zálohuje.");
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
