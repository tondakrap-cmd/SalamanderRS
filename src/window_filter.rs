//! The filter of names next to the menu. Every panel has a filter of its own, the entry shows
//! the one of the active panel.

use std::cell::Cell;
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use super::{highlight_active, save_settings, WhichPanel, WindowState};

pub(super) struct FilterEntry {
    pub entry: gtk::SearchEntry,
    /// The text is being replaced by the program, not by the user.
    showing: Cell<bool>,
}

impl FilterEntry {
    pub fn new() -> FilterEntry {
        let entry = gtk::SearchEntry::new();
        entry.set_placeholder_text(Some("Filtr (Ctrl+F)"));
        entry.set_tooltip_text(Some(
            "V aktivním panelu ukáže jen položky, jejichž jméno obsahuje zadaný text; * a ? zastupují \
             libovolné znaky. Enter přejde do seznamu, Esc filtr zruší.",
        ));
        entry.set_width_chars(18);
        entry.set_max_width_chars(24);
        entry.set_valign(gtk::Align::Center);
        entry.set_margin_end(6);
        entry.add_css_class("filter-entry");
        FilterEntry { entry, showing: Cell::new(false) }
    }

    /// Shows the filter of the active panel.
    pub fn show(&self, text: &str) {
        if self.entry.text() != text {
            self.showing.set(true);
            self.entry.set_text(text);
            self.showing.set(false);
        }
    }
}

pub(super) fn show_filter(state: &WindowState) {
    state.filter.show(&state.active_panel().filter());
}

pub(super) fn focus_filter(state: &WindowState) {
    state.filter.entry.grab_focus();
    state.filter.entry.select_region(0, -1);
}

pub(super) fn install_filter(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let entry = &state.filter.entry;
    let weak_state = Rc::downgrade(state);
    // Not `search-changed`, which comes only after a pause in typing.
    entry.connect_changed(move |entry| {
        if let Some(state) = weak_state.upgrade().filter(|state| !state.filter.showing.get()) {
            state.active_panel().set_filter(&entry.text());
        }
    });
    for which in [WhichPanel::Left, WhichPanel::Right] {
        let weak_state = Rc::downgrade(state);
        state.panel(which).connect_filter_changed(move || {
            if let Some(state) = weak_state.upgrade() {
                show_filter(&state);
            }
        });
    }

    // The filter works with the list, so the size map does not stay the target of operations
    // and Enter leads to the list, not to the preview.
    let focus = gtk::EventControllerFocus::new();
    let weak_state = Rc::downgrade(state);
    focus.connect_enter(move |_| {
        if let Some(state) = weak_state.upgrade() {
            state.active_panel().set_map_targeted(false);
            state.active_panel().set_preview_reading(false);
            highlight_active(&state);
        }
    });
    entry.add_controller(focus);

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_state = Rc::downgrade(state);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        use gtk::gdk::{Key, ModifierType};
        let Some(state) = weak_state.upgrade() else {
            return glib::Propagation::Proceed;
        };
        if modifiers.intersects(ModifierType::CONTROL_MASK | ModifierType::ALT_MASK | ModifierType::SHIFT_MASK) {
            return glib::Propagation::Proceed;
        }
        let panel = state.active_panel();
        match key {
            Key::Escape => {
                panel.set_filter("");
                panel.focus();
            }
            Key::Return | Key::KP_Enter | Key::Down | Key::KP_Down | Key::Tab => {
                if panel.is_empty() {
                    // Nothing to go to; the user will rather change the text.
                    state.filter.entry.error_bell();
                } else {
                    panel.focus();
                }
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    entry.add_controller(keys);

    // The choice in the settings.
    let mode = |anywhere: bool| if anywhere { "anywhere" } else { "start" }.to_variant();
    let anywhere = state.config.borrow().filter_anywhere;
    let action = gio::SimpleAction::new_stateful("filter-mode", Some(glib::VariantTy::STRING), &mode(anywhere));
    let weak_state = Rc::downgrade(state);
    action.connect_activate(move |action, target| {
        let (Some(state), Some(target)) = (weak_state.upgrade(), target.and_then(|target| target.str())) else {
            return;
        };
        let anywhere = target == "anywhere";
        action.set_state(&mode(anywhere));
        state.left.set_filter_anywhere(anywhere);
        state.right.set_filter_anywhere(anywhere);
        state.config.borrow_mut().filter_anywhere = anywhere;
        save_settings(&state);
    });
    window.add_action(&action);
}
