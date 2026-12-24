//! Hot paths: ten folders the user keeps at hand under Ctrl+digit and under the star in the
//! heading of a panel.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;

use super::{digit_of_keycode, set_active_panel, show_error, WhichPanel, WindowState};
use crate::config::HOTPATH_COUNT;
use crate::dialogs;
use crate::panel::Panel;

const REMOTE_REFUSED: &str = "Složku na serveru zatím nelze uložit mezi rychlé složky; server najdete v Ctrl+K a v Alt+F1/Alt+F2";

/// Positions in the order of the keys above letters.
fn positions() -> impl Iterator<Item = usize> {
    (1..HOTPATH_COUNT).chain([0])
}

/// Reads what other instances have changed. When it fails, the paths known here are used.
pub(super) fn refresh_hotpaths(state: &WindowState) {
    if let Err(error) = state.config.borrow_mut().refresh_hotpaths() {
        eprintln!("salamander-rs: nelze načíst rychlé složky: {error}");
    }
}

/// Saves the folder of the panel; a position that is taken is replaced only when confirmed.
pub(super) fn set_hotpath(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, panel: &Panel, index: usize) {
    match panel.hotpath_target() {
        Some(target) => save_hotpath(window, state, index, target),
        None => show_error(window, REMOTE_REFUSED),
    }
}

fn save_hotpath(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, index: usize, target: PathBuf) {
    refresh_hotpaths(state);
    let old = state.config.borrow().hotpaths[index].clone();
    let Some(old) = old.filter(|old| *old != target) else {
        // Free, or the same path again.
        let expected = state.config.borrow().hotpaths[index].clone();
        store_hotpath(window, state, index, expected, target);
        return;
    };
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    dialogs::confirm(
        window,
        "Nahradit rychlou složku",
        &format!("Ctrl+{index} už vede do:\n{}\n\nNahradit složkou:\n{}?", old.to_string_lossy(), target.to_string_lossy()),
        "Nahradit",
        move || {
            if let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) {
                store_hotpath(&window, &state, index, Some(old), target);
            }
        },
    );
}

/// Saves `target` in place of `expected`; when another instance has saved something else there
/// meanwhile, the user is asked about that.
fn store_hotpath(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    index: usize,
    expected: Option<PathBuf>,
    target: PathBuf,
) {
    let result = state.config.borrow_mut().change_hotpath(index, expected.as_deref(), Some(target.clone()));
    match result {
        Ok(true) => state.flash(&format!("Rychlá složka Ctrl+{index} = {}", target.to_string_lossy())),
        Ok(false) => save_hotpath(window, state, index, target),
        Err(error) => state.flash(&format!("Nelze uložit nastavení: {error}")),
    }
}

pub(super) fn go_hotpath(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, panel: &Panel, index: usize) {
    refresh_hotpaths(state);
    let path = state.config.borrow().hotpaths[index].clone();
    match path {
        Some(path) => panel.navigate(&path),
        None => show_error(
            window,
            &format!("Rychlá složka Ctrl+{index} není nastavena (uložíte ji Ctrl+Shift+{index})"),
        ),
    }
}

/// The list under the star of a panel.
struct HotpathList {
    popover: gtk::Popover,
    list: gtk::ListBox,
    /// The paths listed; another instance may have changed them since.
    shown: RefCell<[Option<PathBuf>; HOTPATH_COUNT]>,
    window: glib::WeakRef<gtk::ApplicationWindow>,
    state: std::rc::Weak<WindowState>,
    which: WhichPanel,
}

pub(super) fn open_hotpaths(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, which: WhichPanel) {
    let panel = state.panel(which);
    let popover = gtk::Popover::new();
    popover.set_parent(panel.hotpaths_button(state.panel(which.other())));
    popover.set_position(gtk::PositionType::Bottom);
    // The buttons of the left panel are at the edge of the window.
    popover.set_halign(gtk::Align::Start);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let title = gtk::Label::new(Some("Rychlé složky"));
    title.set_xalign(0.0);
    title.add_css_class("heading");
    content.append(&title);
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Browse);
    list.add_css_class("hotpaths");
    content.append(&list);
    let hint = gtk::Label::new(Some(if panel.remote().is_some() {
        "Složku na serveru sem zatím nelze uložit."
    } else {
        "Číslice nebo Enter přejde do složky, Delete ji odebere."
    }));
    hint.set_xalign(0.0);
    hint.add_css_class("dim-label");
    hint.add_css_class("caption");
    content.append(&hint);
    popover.set_child(Some(&content));

    let ui = Rc::new(HotpathList {
        popover,
        list,
        shown: RefCell::default(),
        window: window.downgrade(),
        state: Rc::downgrade(state),
        which,
    });
    ui.fill(None);

    let weak = Rc::downgrade(&ui);
    ui.list.connect_row_activated(move |_, row| {
        if let Some(ui) = weak.upgrade() {
            ui.choose(row.index());
        }
    });
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = Rc::downgrade(&ui);
    keys.connect_key_pressed(move |_, key, keycode, modifiers| {
        use gtk::gdk::{Key, ModifierType};
        let Some(ui) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        if modifiers.intersects(ModifierType::ALT_MASK | ModifierType::SHIFT_MASK) {
            return glib::Propagation::Proceed;
        }
        let keypad = || key.to_unicode().and_then(|ch| ch.to_digit(10)).map(|digit| digit as usize);
        if let Some(index) = digit_of_keycode(keycode).or_else(keypad) {
            if ui.path(index).is_some() {
                ui.go(index);
            } else {
                ui.popover.error_bell();
            }
            return glib::Propagation::Stop;
        }
        if matches!(key, Key::Delete | Key::KP_Delete) {
            if let Some(index) = ui.list.selected_row().and_then(|row| positions().nth(row.index() as usize)) {
                ui.remove(index);
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    ui.popover.add_controller(keys);

    // The popover keeps its state alive until it is closed.
    let owned = RefCell::new(Some(Rc::clone(&ui)));
    ui.popover.connect_closed(move |popover| {
        let Some(ui) = owned.borrow_mut().take() else { return };
        let popover = popover.clone();
        // Later, because the popover is just closing and a button in it may be handling a click.
        glib::idle_add_local_once(move || {
            popover.unparent();
            let (Some(state), Some(window)) = (ui.state.upgrade(), ui.window.upgrade()) else { return };
            if window.is_active() {
                state.active_panel().focus();
            }
        });
    });
    ui.popover.popup();
    ui.focus_row(0);
}

impl HotpathList {
    fn path(&self, index: usize) -> Option<PathBuf> {
        self.shown.borrow()[index].clone()
    }

    /// Lists the positions; keyboard focus goes to the position `focus`.
    fn fill(self: &Rc<Self>, focus: Option<usize>) {
        let Some(state) = self.state.upgrade() else { return };
        self.list.remove_all();
        let current = state.panel(self.which).hotpath_target();
        refresh_hotpaths(&state);
        let hotpaths = state.config.borrow().hotpaths.clone();
        for index in positions() {
            self.list.append(&self.row(index, hotpaths[index].as_deref(), current.as_deref()));
        }
        *self.shown.borrow_mut() = hotpaths;
        if let Some(row) = focus.and_then(|focus| positions().position(|index| index == focus)) {
            self.focus_row(row as i32);
        }
    }

    fn focus_row(&self, row: i32) {
        if let Some(row) = self.list.row_at_index(row) {
            self.list.select_row(Some(&row));
            row.grab_focus();
        }
    }

    fn row(self: &Rc<Self>, index: usize, path: Option<&Path>, current: Option<&Path>) -> gtk::Box {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let digit = gtk::Label::new(None);
        digit.set_markup(&format!("<b>{index}</b>"));
        digit.set_width_chars(2);
        row.append(&digit);

        let texts = gtk::Box::new(gtk::Orientation::Vertical, 0);
        texts.set_hexpand(true);
        texts.set_valign(gtk::Align::Center);
        let label = |text: &str, dim: bool| {
            let label = gtk::Label::new(Some(text));
            label.set_xalign(0.0);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            label.set_width_chars(34);
            label.set_max_width_chars(34);
            if dim {
                label.add_css_class("dim-label");
            }
            texts.append(&label);
            label
        };
        let button = |icon: &str, tooltip: &str, run: fn(&Rc<HotpathList>, usize)| {
            let button = gtk::Button::from_icon_name(icon);
            button.set_tooltip_text(Some(tooltip));
            button.set_valign(gtk::Align::Center);
            button.set_focusable(false);
            button.add_css_class("flat");
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(ui) = weak.upgrade() {
                    run(&ui, index);
                }
            });
            button
        };
        match path {
            Some(path) => {
                label(&path.file_name().unwrap_or(path.as_os_str()).to_string_lossy(), false);
                label(&path.to_string_lossy(), true).add_css_class("caption");
                row.set_tooltip_text(Some(&path.to_string_lossy()));
            }
            None => {
                label("volné", true);
            }
        }
        row.append(&texts);
        if let Some(current) = current.filter(|current| path != Some(*current)) {
            let tooltip = format!("Uložit sem složku z panelu: {}", current.to_string_lossy());
            row.append(&button("document-save-symbolic", &tooltip, HotpathList::save));
        }
        if path.is_some() {
            row.append(&button("user-trash-symbolic", "Odebrat z rychlých složek (složka zůstane)", HotpathList::remove));
        }
        row
    }

    fn choose(self: &Rc<Self>, row: i32) {
        let Some(index) = positions().nth(row as usize) else { return };
        if self.path(index).is_some() {
            self.go(index);
        } else {
            self.save(index);
        }
    }

    fn go(self: &Rc<Self>, index: usize) {
        let (Some(state), Some(path)) = (self.state.upgrade(), self.path(index)) else { return };
        state.panel(self.which).navigate(&path);
        set_active_panel(&state, self.which);
        self.popover.popdown();
    }

    fn save(self: &Rc<Self>, index: usize) {
        let (Some(state), Some(window)) = (self.state.upgrade(), self.window.upgrade()) else { return };
        self.popover.popdown();
        set_hotpath(&window, &state, state.panel(self.which), index);
    }

    fn remove(self: &Rc<Self>, index: usize) {
        let (Some(state), Some(path)) = (self.state.upgrade(), self.path(index)) else { return };
        let result = state.config.borrow_mut().change_hotpath(index, Some(&path), None);
        match result {
            Ok(true) => state.flash(&format!("Rychlá složka Ctrl+{index} odebrána")),
            Ok(false) => state.flash(&format!("Rychlou složku Ctrl+{index} mezitím změnilo jiné okno programu")),
            Err(error) => state.flash(&format!("Nelze uložit nastavení: {error}")),
        }
        self.fill(Some(index));
    }
}
