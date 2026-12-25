//! The window with what is in the trash: it can be restored or deleted for good.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use gtk::glib::{self, BoxedAnyObject};
use gtk::prelude::*;
use gtk::{gio, pango};

use crate::dialogs;
use crate::model::{count, format_time};
use crate::names::Typed;
use crate::trashed::TrashItem;

pub enum Action {
    Restore,
    Purge,
}

fn deleted_text(item: &TrashItem) -> String {
    let time = u64::try_from(item.time_deleted).ok().map(|seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds));
    format_time(time, "%Y-%m-%d %H:%M")
}

fn text_column(title: &str, width: Option<i32>, text: fn(&TrashItem) -> String) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_ellipsize(pango::EllipsizeMode::Middle);
        item.downcast_ref::<gtk::ListItem>().expect("list item").set_child(Some(&label));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        if let (Some(label), Some(row)) = (item.child().and_downcast::<gtk::Label>(), item.item().and_downcast::<BoxedAnyObject>()) {
            label.set_text(&text(&row.borrow::<TrashItem>()));
        }
    });
    let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    column.set_resizable(true);
    match width {
        Some(width) => column.set_fixed_width(width),
        None => column.set_expand(true),
    }
    column
}

/// `act` gets the selected items after the window closes.
pub fn open(parent: &gtk::ApplicationWindow, items: Vec<TrashItem>, act: impl Fn(Action, Vec<TrashItem>) + 'static) {
    let (window, content) = dialogs::dialog_window(parent, "Koš", 860);
    window.set_resizable(true);
    window.set_default_height(560);

    let filter_entry = gtk::SearchEntry::new();
    filter_entry.set_placeholder_text(Some("Filtr jmen (Ctrl+F)"));
    content.append(&filter_entry);

    let rows: gio::ListStore = items.into_iter().map(BoxedAnyObject::new).collect();
    let typed = Rc::new(RefCell::new(Typed::new("")));
    let filter = {
        let typed = Rc::clone(&typed);
        gtk::CustomFilter::new(move |row| {
            let row = row.downcast_ref::<BoxedAnyObject>().expect("a row of the trash");
            let name = row.borrow::<TrashItem>().name.to_string_lossy().to_lowercase();
            let typed = typed.borrow();
            typed.seen(&name).contains(&typed.text)
        })
    };
    let shown = gtk::FilterListModel::new(Some(rows), Some(filter.clone()));
    filter_entry.connect_changed(move |entry| {
        typed.replace(Typed::new(&entry.text()));
        filter.changed(gtk::FilterChange::Different);
    });
    let selection = gtk::MultiSelection::new(Some(shown));
    let view = gtk::ColumnView::new(Some(selection.clone()));
    view.append_column(&text_column("Jméno", None, |item| item.name.to_string_lossy().into_owned()));
    view.append_column(&text_column("Původní složka", None, |item| item.original_parent.to_string_lossy().into_owned()));
    view.append_column(&text_column("Smazáno", Some(150), deleted_text));
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&view));
    scrolled.add_css_class("frame");
    content.append(&scrolled);

    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_hexpand(true);
    status.add_css_class("dim-label");
    let purge = gtk::Button::with_mnemonic("Smazat _trvale…");
    let close = gtk::Button::with_mnemonic("_Zavřít");
    let restore = gtk::Button::with_mnemonic("_Obnovit");
    restore.add_css_class("suggested-action");
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.append(&status);
    for button in [&purge, &close, &restore] {
        buttons.append(button);
    }
    content.append(&buttons);

    let show_status = {
        let (status, purge, restore) = (status.downgrade(), purge.downgrade(), restore.downgrade());
        move |selection: &gtk::MultiSelection| {
            let selected = selection.selection().size();
            if let (Some(status), Some(purge), Some(restore)) = (status.upgrade(), purge.upgrade(), restore.upgrade()) {
                let all = count(selection.n_items() as usize, "položka", "položky", "položek");
                status.set_text(&if selected == 0 { all } else { format!("{all}, vybráno {selected}") });
                purge.set_sensitive(selected > 0);
                restore.set_sensitive(selected > 0);
            }
        }
    };
    show_status(&selection);
    let show = show_status.clone();
    selection.connect_selection_changed(move |selection, _, _| show(selection));
    selection.connect_items_changed(move |selection, _, _, _| show_status(selection));

    let run = {
        let (weak_window, selection) = (window.downgrade(), selection.clone());
        let act = Rc::new(act);
        Rc::new(move |action: Action| {
            let Some(window) = weak_window.upgrade() else { return };
            let chosen = selection.selection();
            let rows = (0..chosen.size() as u32).filter_map(|at| selection.item(chosen.nth(at)).and_downcast::<BoxedAnyObject>());
            let items: Vec<TrashItem> = rows.map(|row| row.borrow::<TrashItem>().clone()).collect();
            if items.is_empty() {
                return;
            }
            if let Action::Restore = action {
                window.close();
                return act(action, items);
            }
            let what = count(items.len(), "položku", "položky", "položek");
            let message = format!("Trvale smazat z koše {what}? Tuto akci nelze vrátit.");
            let (act, weak_window) = (Rc::clone(&act), window.downgrade());
            dialogs::confirm(&window, "Trvalé smazání", &message, "Smazat", move || {
                if let Some(window) = weak_window.upgrade() {
                    window.close();
                }
                act(Action::Purge, items);
            });
        })
    };
    let restoring = Rc::clone(&run);
    restore.connect_clicked(move |_| restoring(Action::Restore));
    let purging = Rc::clone(&run);
    purge.connect_clicked(move |_| purging(Action::Purge));
    let restoring = Rc::clone(&run);
    view.connect_activate(move |_, _| restoring(Action::Restore));
    let weak_window = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (weak_window, weak_view, weak_entry) = (window.downgrade(), view.downgrade(), filter_entry.downgrade());
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        use gtk::gdk::{Key, ModifierType};
        let (Some(window), Some(view), Some(entry)) = (weak_window.upgrade(), weak_view.upgrade(), weak_entry.upgrade()) else {
            return glib::Propagation::Proceed;
        };
        let filtering = entry.focus_child().is_some() || entry.has_focus();
        match key {
            Key::f | Key::F if modifiers.contains(ModifierType::CONTROL_MASK) => {
                entry.grab_focus();
            }
            Key::Escape if filtering && !entry.text().is_empty() => entry.set_text(""),
            Key::Escape => window.close(),
            Key::Down | Key::Return | Key::KP_Enter if filtering => select_first(&view),
            Key::Delete | Key::KP_Delete | Key::F8 if !filtering => run(Action::Purge),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);
    window.present();
    select_first(&view);
}

fn select_first(view: &gtk::ColumnView) {
    if view.model().is_some_and(|rows| rows.n_items() > 0) {
        let flags = gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT;
        view.scroll_to(0, None::<&gtk::ColumnViewColumn>, flags, None);
        // The first one alone does not take the focus from the filter.
        view.grab_focus();
    }
}
