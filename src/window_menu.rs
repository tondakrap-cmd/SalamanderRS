//! The menu under the right mouse button, the Menu key and Shift+F10. It offers what the main
//! menu has and what makes sense for the items it is about.

use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use super::{section, set_active_panel, WhichPanel, WindowState};
use crate::archive;
use crate::model::{count, FileEntry};
use crate::panel::Panel;

/// Letters of a name in the heading of the menu.
const NAME_LENGTH: usize = 40;

/// Where the items are decides what can be done with them.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Place {
    Local,
    Archive,
    Server,
    Cloud,
    Database,
}

fn place(panel: &Panel) -> Place {
    if panel.cloud().is_some() {
        Place::Cloud
    } else if panel.sql().is_some() {
        Place::Database
    } else if panel.is_remote() {
        Place::Server
    } else if panel.archive().is_some() {
        Place::Archive
    } else {
        Place::Local
    }
}

fn shortened(name: &str) -> String {
    let letters: Vec<char> = name.chars().collect();
    if letters.len() <= NAME_LENGTH {
        return name.to_owned();
    }
    let part = |letters: &[char]| letters.iter().collect::<String>();
    format!("{}…{}", part(&letters[..NAME_LENGTH / 2]), part(&letters[letters.len() - NAME_LENGTH / 2 + 1..]))
}

/// The menu for the items; the title says which they are.
fn items_menu(items: &[FileEntry], place: Place) -> gio::Menu {
    let title = match items {
        [item] => shortened(&item.name.to_string_lossy()),
        _ => count(items.len(), "označená položka", "označené položky", "označených položek"),
    };
    let one = items.len() == 1;
    if place == Place::Database {
        return database_menu(items, &title);
    }
    let directories = items.iter().filter(|item| item.is_dir_like()).count();
    let mut sections = Vec::new();
    if one {
        let mut open = vec![("Otevřít", "win.activate-entry", Some("Return"))];
        if directories == 0 {
            open.push(("Zobrazit", "win.view", None));
            if place != Place::Archive {
                open.push(("Upravit", "win.edit", None));
            }
            open.push(("Otevřít v aplikaci", "win.open-external", Some("<Shift>Return")));
        }
        sections.push(open);
    }

    let mut change = vec![("Kopírovat…", "win.copy", None)];
    if place != Place::Archive {
        change.push(("Přesunout…", "win.move", None));
        if one {
            change.push(("Přejmenovat…", "win.rename", None));
        } else if place != Place::Cloud {
            change.push(("Hromadně přejmenovat…", "win.batch-rename", None));
        }
    }
    if place == Place::Local && items.len() == 2 && directories == 0 {
        change.push(("Porovnat soubory", "win.compare-files", None));
    }
    sections.push(change);

    let mut clipboard = Vec::new();
    if place == Place::Local {
        clipboard.push(("Kopírovat do schránky", "win.clip-copy", Some("<Control>c")));
        clipboard.push(("Vyjmout do schránky", "win.clip-cut", Some("<Control>x")));
    }
    clipboard.push(("Kopírovat cestu jako text", "win.copy-path", Some("<Control><Shift>c")));
    sections.push(clipboard);

    if place == Place::Local {
        let mut pack = vec![("Zabalit…", "win.pack", None)];
        if one && directories == 0 && archive::looks_like_archive(&items[0].path) {
            pack.push(("Rozbalit…", "win.unpack", None));
        }
        sections.push(pack);
        sections.push(vec![("Přesunout do koše", "win.trash", None), ("Trvale smazat", "win.delete", None)]);
    } else {
        sections.push(vec![("Smazat…", "win.trash", None)]);
    }

    let mut about = Vec::new();
    if place == Place::Local && directories > 0 {
        about.push(("Spočítat obsazené místo", "win.calc-size", None));
    }
    if matches!(place, Place::Local | Place::Server) {
        about.push(("Oprávnění a atributy…", "win.attributes", None));
    }
    if one || place == Place::Local {
        about.push(("Vlastnosti…", "win.properties", None));
    }
    if !about.is_empty() {
        sections.push(about);
    }

    let menu = gio::Menu::new();
    for (index, items) in sections.iter().enumerate() {
        menu.append_section((index == 0).then_some(title.as_str()), &section(items));
    }
    menu
}

/// Databases can only be read.
fn database_menu(items: &[FileEntry], title: &str) -> gio::Menu {
    let menu = gio::Menu::new();
    let one = items.len() == 1;
    if one {
        menu.append_section(Some(title), &section(&[("Otevřít", "win.activate-entry", Some("Return"))]));
    }
    let copy = [("Zálohovat do druhého panelu…", "win.copy", None), ("Kopírovat cestu jako text", "win.copy-path", Some("<Control><Shift>c"))];
    menu.append_section((!one).then_some(title), &section(&copy));
    let mut about = Vec::new();
    if items.iter().all(FileEntry::is_dir_like) {
        about.push(("Zjistit velikost a počet řádků", "win.calc-size", None));
    }
    if one {
        about.push(("Vlastnosti…", "win.properties", None));
    }
    if !about.is_empty() {
        menu.append_section(None, &section(&about));
    }
    menu
}

/// The menu for the place outside the items.
fn directory_menu(place: Place) -> gio::Menu {
    let menu = gio::Menu::new();
    if !matches!(place, Place::Archive | Place::Database) {
        menu.append_section(
            None,
            &section(&[("Nová složka…", "win.mkdir", None), ("Nový soubor…", "win.new-file", None)]),
        );
    }
    let mut here = Vec::new();
    if place == Place::Local {
        let paste = [("Vložit ze schránky", "win.clip-paste", Some("<Control>v"))];
        menu.append_section(None, &section(&paste));
        here.push(("Hledat soubory…", "win.find", None));
    }
    if matches!(place, Place::Local | Place::Server) {
        here.push(("Otevřít terminál zde", "win.terminal", None));
    }
    here.push(("Obnovit panel", "win.reload", None));
    menu.append_section(None, &section(&here));
    menu
}

/// Shows the menu of the active panel at a point of `widget`. `items` is false outside them.
fn show(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, widget: &gtk::Widget, at: (f64, f64), items: bool) {
    let panel = state.active_panel();
    let entries: Vec<FileEntry> = if items {
        panel.selected_entries().iter().map(|entry| entry.with_entry(FileEntry::clone)).collect()
    } else {
        Vec::new()
    };
    let place = place(panel);
    let menu = if entries.is_empty() { directory_menu(place) } else { items_menu(&entries, place) };
    let Some(parent) = window.child() else { return };
    let point = gtk::graphene::Point::new(at.0 as f32, at.1 as f32);
    let point = widget.compute_point(&parent, &point).unwrap_or(point);

    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    popover.set_parent(&parent);
    popover.set_has_arrow(false);
    // Beside the point, because only then a high menu moves up when it does not fit below.
    popover.set_valign(gtk::Align::Start);
    popover.set_position(gtk::PositionType::Right);
    popover.set_pointing_to(Some(&gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1)));
    let weak_state = Rc::downgrade(state);
    popover.connect_closed(move |popover| {
        let popover = popover.clone();
        if let Some(state) = weak_state.upgrade() {
            state.active_panel().focus();
        }
        let weak_state = weak_state.clone();
        // The chosen action comes only after closing.
        glib::idle_add_local_once(move || {
            popover.unparent();
            let Some(state) = weak_state.upgrade() else { return };
            let is_last = state.menu.borrow().as_ref() == Some(&popover);
            if is_last {
                state.menu.replace(None);
                state.left.set_alone(false);
                state.right.set_alone(false);
            }
        });
    });
    state.menu.replace(Some(popover.clone()));
    popover.popup();
}

/// Opens the menu from the keyboard at the item with the focus.
pub(super) fn open_menu(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let panel = state.active_panel();
    panel.set_alone(false);
    if panel.map_targeted() {
        let map = panel.map();
        let at = map.selected_point().unwrap_or((f64::from(map.width()) / 2.0, f64::from(map.height()) / 2.0));
        return show(window, state, map.upcast_ref(), at, true);
    }
    let Some(focused) = gtk::prelude::RootExt::focus(window) else { return };
    let at = (32.0, f64::from(focused.height()));
    let items = !panel.selected_entries().is_empty();
    show(window, state, &focused, at, items);
}

fn right_click(widget: &impl IsA<gtk::Widget>, pressed: impl Fn(f64, f64) + 'static) {
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_SECONDARY);
    click.connect_pressed(move |click, _, x, y| {
        click.set_state(gtk::EventSequenceState::Claimed);
        pressed(x, y);
    });
    widget.add_controller(click);
}

/// The right mouse button in the list, the size map and the tree of a panel.
pub(super) fn connect_menu(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, which: WhichPanel) {
    let panel = state.panel(which);
    let (weak_window, weak_state) = (window.downgrade(), Rc::downgrade(state));
    let upgrade = move || Some((weak_window.upgrade()?, weak_state.upgrade()?));

    let context = upgrade.clone();
    right_click(panel.view(), move |x, y| {
        let Some((window, state)) = context() else { return };
        let panel = state.panel(which);
        if panel.is_heading_at(x, y) {
            return;
        }
        set_active_panel(&state, which);
        panel.set_map_targeted(false);
        panel.set_preview_reading(false);
        panel.quick_search_end();
        let entry = panel.row_at(x, y).map(|(position, entry)| {
            panel.set_cursor_position(position);
            entry
        });
        panel.focus();
        let entry = entry.filter(|entry| !entry.with_entry(FileEntry::is_parent));
        // An item that is not marked is meant alone, whatever else is marked.
        panel.set_alone(entry.as_ref().is_some_and(|entry| !entry.is_marked()));
        show(&window, &state, panel.view().upcast_ref(), (x, y), entry.is_some());
    });

    let context = upgrade.clone();
    right_click(panel.map(), move |x, y| {
        let Some((window, state)) = context() else { return };
        set_active_panel(&state, which);
        let map = state.panel(which).map();
        map.grab_focus();
        if map.pick_at(x, y) {
            show(&window, &state, map.upcast_ref(), (x, y), true);
        }
    });

    let tree = panel.folder_tree();
    for list in tree.lists() {
        let context = upgrade.clone();
        let view = list.clone();
        right_click(&list, move |x, y| {
            let Some((window, state)) = context() else { return };
            let panel = state.panel(which);
            if panel.folder_tree().pick_at(&view, x, y) && panel.tree_targeted() {
                show(&window, &state, view.upcast_ref(), (x, y), true);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::model::EntryKind;

    fn actions(menu: &gio::Menu) -> Vec<String> {
        let model = menu.upcast_ref::<gio::MenuModel>();
        let sections = (0..model.n_items()).filter_map(|index| model.item_link(index, gio::MENU_LINK_SECTION));
        let attribute = |section: &gio::MenuModel, index| section.item_attribute_value(index, gio::MENU_ATTRIBUTE_ACTION, None);
        sections
            .flat_map(|section| (0..section.n_items()).filter_map(|index| attribute(&section, index)?.get::<String>()).collect::<Vec<_>>())
            .collect()
    }

    fn entry(name: &str, kind: EntryKind) -> FileEntry {
        FileEntry::simple(Path::new("/x").join(name), kind, 1)
    }

    #[test]
    fn menus_offer_what_can_be_done() {
        let file = entry("a.zip", EntryKind::File);
        let directory = entry("dir", EntryKind::Directory);
        let has = |items: &[FileEntry], place, action: &str| actions(&items_menu(items, place)).contains(&format!("win.{action}"));
        let one = std::slice::from_ref(&file);
        assert!(has(one, Place::Local, "unpack") && has(one, Place::Local, "edit") && has(one, Place::Local, "rename"));
        assert!(!has(one, Place::Archive, "edit") && !has(one, Place::Archive, "move") && has(one, Place::Archive, "trash"));
        assert!(!has(one, Place::Server, "delete") && has(one, Place::Server, "attributes"));
        assert!(!has(one, Place::Cloud, "attributes"));
        let two = [file.clone(), entry("b", EntryKind::File)];
        assert!(has(&two, Place::Local, "compare-files") && !has(&two, Place::Local, "rename"));
        assert!(has(&two, Place::Local, "batch-rename") && !has(&two, Place::Cloud, "batch-rename"));
        assert!(!has(&[file, directory.clone()], Place::Local, "compare-files"));
        assert!(!has(&[directory.clone()], Place::Local, "view") && has(&[directory], Place::Local, "calc-size"));
        assert_eq!(actions(&directory_menu(Place::Archive)), ["win.reload"]);
    }

    #[test]
    fn long_names_are_shortened() {
        assert_eq!(shortened("krátké jméno.txt"), "krátké jméno.txt");
        let name = shortened(&format!("{}.tar.gz", "ž".repeat(200)));
        assert_eq!(name.chars().count(), NAME_LENGTH);
        assert!(name.contains('…') && name.ends_with(".tar.gz"));
    }
}
