//! Dragging files between the panels, to other applications and from them. Nothing is copied or
//! moved right away: dropping opens the same dialog as F5, or F6 when Shift is held.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use super::{ask_copy_move, begin_copy_move, set_active_panel, WhichPanel, WindowState};
use crate::model::{count, FileEntry};
use crate::ops::OpKind;
use crate::panel::Panel;
use crate::tree_ui::row_widget_at;
use crate::wait;

/// Says to our own windows that a panel is the source; `WindowState::dragged` has the rest.
#[derive(Clone, Debug, glib::Boxed)]
#[boxed_type(name = "SalamanderRsPanelItems")]
struct PanelItems;

/// What is being dragged from a panel of this window.
pub(super) struct Dragged {
    source: WhichPanel,
    paths: Vec<PathBuf>,
    /// An item that is not marked is dragged alone, whatever else is marked.
    alone: bool,
    /// Shift was held when the dragging began.
    shift: bool,
}

/// A dragging as a panel under the pointer sees it.
enum Coming<'a> {
    Own(&'a Dragged),
    /// Files of another application or of another window.
    Files,
}

fn is_local(panel: &Panel) -> bool {
    !panel.is_remote() && panel.archive().is_none()
}

/// The directory where the items would go; `folder` is the one under the pointer.
/// `None` when they cannot be dropped there.
fn destination(coming: &Coming, same_panel: bool, shown: &Path, folder: Option<PathBuf>) -> Option<PathBuf> {
    let Coming::Own(dragged) = coming else { return Some(folder.unwrap_or_else(|| shown.to_owned())) };
    match folder {
        // Letting go right where the dragging began is a change of mind.
        Some(folder) if dragged.paths.contains(&folder) => None,
        Some(folder) => Some(folder),
        None => (!same_panel).then(|| shown.to_owned()),
    }
}

/// Where dropping at a point of a panel leads, and the row of the directory if it is one.
fn target(state: &WindowState, which: WhichPanel, coming: &Coming, x: f64, y: f64) -> Option<(PathBuf, Option<gtk::Widget>)> {
    let panel = state.panel(which);
    let same_panel = matches!(coming, Coming::Own(dragged) if dragged.source == which);
    let is_plain = is_local(panel) && !matches!(coming, Coming::Own(dragged) if !is_local(state.panel(dragged.source)));
    if !is_plain {
        // The dialogs for archives, servers and the cloud know only what the panels show.
        return (matches!(coming, Coming::Own(_)) && !same_panel).then(|| (panel.dir(), None));
    }
    let row = panel.row_at(x, y).filter(|(_, entry)| entry.with_entry(|entry| entry.is_parent() || entry.is_dir_like()));
    let folder = row.map(|(_, entry)| entry.with_entry(|entry| entry.path.clone()));
    let widget = folder.as_ref().and_then(|_| row_widget_at(panel.view(), x, y));
    Some((destination(coming, same_panel, &panel.dir(), folder)?, widget))
}

/// Shows on which row the items would be dropped.
fn highlight(state: &WindowState, row: Option<gtk::Widget>) {
    let last = state.drop_row.replace(row.as_ref().map(|row| row.downgrade()));
    let last = last.and_then(|last| last.upgrade());
    if last != row {
        if let Some(last) = last {
            last.remove_css_class("drop-row");
        }
        if let Some(row) = row {
            row.add_css_class("drop-row");
        }
    }
}

/// What dropping does when only some actions are left; without Shift there are both.
fn kind(actions: gdk::DragAction) -> OpKind {
    if actions.contains(gdk::DragAction::COPY) {
        OpKind::Copy
    } else {
        OpKind::Move
    }
}

fn kind_by_shift(shift: bool) -> OpKind {
    if shift {
        OpKind::Move
    } else {
        OpKind::Copy
    }
}

/// Whether Shift is held now. While dragging, Wayland tells it only to the compositor.
fn is_shift_held(display: &gdk::Display) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
        // GTK does not know the state of the keyboard there.
        let _ = display;
        unsafe { GetAsyncKeyState(i32::from(VK_SHIFT)) < 0 }
    }
    #[cfg(not(windows))]
    {
        let keyboard = display.default_seat().and_then(|seat| seat.keyboard());
        keyboard.is_some_and(|keyboard| keyboard.modifier_state().contains(gdk::ModifierType::SHIFT_MASK))
    }
}

/// What the pointer should promise about our own items.
fn promised(backend: &gdk::Backend, actions: gdk::DragAction, at_start: bool, now: bool) -> OpKind {
    match backend {
        // Shift does not change the actions there.
        gdk::Backend::Win32 => kind_by_shift(now),
        // The compositor prefers what we say, unless keys pressed later say something else. Repeating
        // its choice would keep it after the keys are released.
        gdk::Backend::Wayland => kind_by_shift(at_start),
        _ => kind(actions),
    }
}

/// What to do with our own items that were dropped.
fn chosen(backend: &gdk::Backend, actions: gdk::DragAction, now: bool) -> OpKind {
    match backend {
        // The actions change only when the pointer moves, not with the key.
        gdk::Backend::X11 => kind_by_shift(now),
        _ => kind(actions),
    }
}

/// The action for a dragging over a point of a panel; empty when it cannot be dropped there.
fn moved(state: &WindowState, which: WhichPanel, drop: &gdk::Drop, x: f64, y: f64) -> gdk::DragAction {
    let dragged = state.dragged.borrow();
    let own = dragged.as_ref().filter(|_| drop.drag().is_some());
    let coming = own.map_or(Coming::Files, Coming::Own);
    let found = target(state, which, &coming, x, y);
    let display = drop.display();
    let kind = own.map_or_else(
        || kind(drop.actions()),
        |own| promised(&display.backend(), drop.actions(), own.shift, is_shift_held(&display)),
    );
    let action = match (&found, kind, own) {
        (None, ..) => gdk::DragAction::empty(),
        (_, OpKind::Copy, _) => gdk::DragAction::COPY,
        (_, OpKind::Move, Some(_)) => gdk::DragAction::MOVE,
        // Another application would delete the files before ours are copied.
        (_, OpKind::Move, None) => gdk::DragAction::empty(),
    };
    highlight(state, found.and_then(|(_, row)| row).filter(|_| !action.is_empty()));
    action
}

/// What to do with the dropped items; it is done only after the dragging ends.
type Work = Box<dyn FnOnce(&gtk::ApplicationWindow, &Rc<WindowState>)>;

fn dropped(state: &WindowState, which: WhichPanel, drop: &gdk::Drop, value: &glib::Value, x: f64, y: f64) -> Option<Work> {
    let dragged = state.dragged.borrow();
    let Some(dragged) = dragged.as_ref().filter(|_| drop.drag().is_some()) else {
        let files = value.get::<gdk::FileList>().ok()?.files();
        let paths: Vec<PathBuf> = files.iter().filter_map(|file| file.path()).collect();
        let (destination, _) = target(state, which, &Coming::Files, x, y)?;
        return Some(Box::new(move |window, state| {
            set_active_panel(state, which);
            window.present();
            if paths.is_empty() {
                return state.flash("Přetáhnout jde jen soubory uložené v počítači");
            }
            ask_copy_move(window, state, OpKind::Copy, state.panel(which), paths, None, &destination);
        }));
    };
    let (destination, _) = target(state, which, &Coming::Own(dragged), x, y)?;
    let (source, paths, alone) = (dragged.source, dragged.paths.clone(), dragged.alone);
    let display = drop.display();
    let kind = chosen(&display.backend(), drop.actions(), is_shift_held(&display));
    let is_plain = is_local(state.panel(source)) && is_local(state.panel(which));
    Some(Box::new(move |window, state| {
        set_active_panel(state, source);
        let panel = state.panel(source);
        panel.set_alone(alone);
        if is_plain {
            ask_copy_move(window, state, kind, panel, paths, panel.with_used_marks(), &destination);
        } else {
            begin_copy_move(window, state, kind);
        }
        panel.set_alone(false);
    }))
}

/// Starts dragging the row under the pointer, or all marked ones when it is one of them.
fn prepare(state: &WindowState, which: WhichPanel, x: f64, y: f64) -> Option<gdk::ContentProvider> {
    let panel = state.panel(which);
    let (position, entry) = panel.row_at(x, y)?;
    if entry.with_entry(FileEntry::is_parent) {
        return None;
    }
    panel.set_map_targeted(false);
    panel.set_preview_reading(false);
    panel.set_cursor_position(position);
    let alone = !entry.is_marked();
    panel.set_alone(alone);
    let paths = panel.selected_or_cursor();
    panel.set_alone(false);
    let mut content = vec![gdk::ContentProvider::for_value(&PanelItems.to_value())];
    if is_local(panel) {
        let files: Vec<gio::File> = paths.iter().map(gio::File::for_path).collect();
        content.push(gdk::ContentProvider::for_value(&gdk::FileList::from_array(&files).to_value()));
    }
    let shift = is_shift_held(&panel.view().display());
    state.dragged.replace(Some(Dragged { source: which, paths, alone, shift }));
    Some(gdk::ContentProvider::new_union(&content))
}

pub(super) fn connect_drag(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, which: WhichPanel) {
    let view = state.panel(which).view();
    let source = gtk::DragSource::new();
    source.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE);
    let weak = Rc::downgrade(state);
    source.connect_prepare(move |_, x, y| prepare(&*weak.upgrade()?, which, x, y));
    let weak = Rc::downgrade(state);
    source.connect_drag_begin(move |_, drag| {
        let Some(state) = weak.upgrade() else { return };
        let dragged = state.dragged.borrow();
        let text = match dragged.as_ref().map(|dragged| &dragged.paths[..]) {
            Some([path]) => wait::name(path),
            Some(paths) => count(paths.len(), "položka", "položky", "položek"),
            None => return,
        };
        let label = gtk::Label::new(Some(&text));
        label.add_css_class("drag-label");
        if let Ok(icon) = gtk::DragIcon::for_drag(drag).downcast::<gtk::DragIcon>() {
            icon.set_child(Some(&label));
        }
    });
    let weak = Rc::downgrade(state);
    source.connect_drag_end(move |_, _, _| {
        if let Some(state) = weak.upgrade() {
            state.dragged.replace(None);
            highlight(&state, None);
        }
    });
    view.add_controller(source);

    let target = gtk::DropTarget::new(glib::Type::INVALID, gdk::DragAction::COPY | gdk::DragAction::MOVE);
    target.set_types(&[PanelItems::static_type(), gdk::FileList::static_type()]);
    let weak = Rc::downgrade(state);
    let over = move |target: &gtk::DropTarget, x: f64, y: f64| match (weak.upgrade(), target.current_drop()) {
        (Some(state), Some(drop)) => moved(&state, which, &drop, x, y),
        _ => gdk::DragAction::empty(),
    };
    target.connect_enter(over.clone());
    target.connect_motion(over);
    let weak = Rc::downgrade(state);
    target.connect_leave(move |_| {
        if let Some(state) = weak.upgrade() {
            highlight(&state, None);
        }
    });
    let weak = Rc::downgrade(state);
    let weak_window = window.downgrade();
    target.connect_drop(move |target, value, x, y| {
        let (Some(state), Some(drop)) = (weak.upgrade(), target.current_drop()) else { return false };
        highlight(&state, None);
        let Some(work) = dropped(&state, which, &drop, value, x, y) else { return false };
        let (weak, weak_window) = (weak.clone(), weak_window.clone());
        glib::idle_add_local_once(move || {
            if let (Some(state), Some(window)) = (weak.upgrade(), weak_window.upgrade()) {
                work(&window, &state);
            }
        });
        true
    });
    view.add_controller(target);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations() {
        let path = |path: &str| PathBuf::from(path);
        let dragged = Dragged { source: WhichPanel::Left, paths: vec![path("/a/x"), path("/a/dir")], alone: false, shift: false };
        let own = Coming::Own(&dragged);
        let shown = Path::new("/b");
        assert_eq!(destination(&own, false, shown, None), Some(path("/b")));
        assert_eq!(destination(&own, true, Path::new("/a"), None), None);
        assert_eq!(destination(&own, true, Path::new("/a"), Some(path("/a/other"))), Some(path("/a/other")));
        assert_eq!(destination(&own, true, Path::new("/a"), Some(path("/a/dir"))), None);
        assert_eq!(destination(&Coming::Files, false, shown, None), Some(path("/b")));
        assert_eq!(destination(&Coming::Files, false, shown, Some(path("/b/dir"))), Some(path("/b/dir")));
    }

    #[test]
    fn shift_moves() {
        use gdk::Backend::{Wayland, Win32, X11};
        const COPY: gdk::DragAction = gdk::DragAction::COPY;
        const MOVE: gdk::DragAction = gdk::DragAction::MOVE;
        let both = COPY | MOVE;
        // Held all the time, as the actions come from GTK.
        assert!(promised(&X11, MOVE, true, true) == OpKind::Move && chosen(&X11, MOVE, true) == OpKind::Move);
        assert!(promised(&Wayland, both, true, true) == OpKind::Move && chosen(&Wayland, MOVE, false) == OpKind::Move);
        assert!(promised(&Win32, both, true, true) == OpKind::Move && chosen(&Win32, MOVE, true) == OpKind::Move);
        // Pressed only over the target, without moving the pointer.
        assert!(chosen(&X11, both, true) == OpKind::Move);
        // Released there.
        assert!(chosen(&X11, MOVE, false) == OpKind::Copy);
        assert!(promised(&Wayland, MOVE, false, false) == OpKind::Copy);
        assert!(promised(&Win32, both, true, false) == OpKind::Copy);
        // Not at all.
        for backend in &[X11, Wayland, Win32] {
            assert!(promised(backend, both, false, false) == OpKind::Copy && chosen(backend, COPY, false) == OpKind::Copy);
        }
    }
}
