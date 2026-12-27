use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use crate::archive;
use crate::archive_ui;
use crate::attrs::{self, AttrChange};
use crate::clipboard;
use crate::compare_ui;
use crate::config::{Config, HOTPATH_COUNT};
use crate::dialogs;
use crate::duplicates;
use crate::duplicates_ui;
use crate::find;
use crate::model::{compare_listings, count, count_items, format_bytes, format_bytes_exact, Mask, OpError};
use crate::ops::{self, Op, OpKind};
use crate::overwritten::{self, Moment};
use crate::panel::{OptionalColumn, Panel, SortKey, PERMISSIONS_TITLE};
use crate::places;
use crate::props;
use crate::rename;
use crate::rename_ui;
use crate::settings;
use crate::sync;
use crate::sync_ui;
use crate::terminal;
use crate::trash_ui;
use crate::trashed;
use crate::tree_ui::step_for_key;
use crate::treemap_ui::Step;
use crate::viewer;
use crate::wait::{self, Dismiss};

#[path = "window_remote.rs"]
mod remote_actions;
use remote_actions::*;

#[path = "window_sql.rs"]
mod sql_actions;
use sql_actions::*;

#[path = "window_cloud.rs"]
mod cloud_actions;
use cloud_actions::*;

#[path = "window_filter.rs"]
mod filter_actions;
use filter_actions::*;

#[path = "window_hotpaths.rs"]
mod hotpath_actions;
use hotpath_actions::*;

#[path = "window_operation.rs"]
mod operation;
use operation::*;

#[path = "window_update.rs"]
mod update_actions;
use update_actions::*;

#[path = "window_background.rs"]
mod background;
use background::*;

#[path = "window_drag.rs"]
mod drag;
use drag::*;

#[path = "window_menu.rs"]
mod menu;
use menu::*;

#[path = "window_undo.rs"]
mod undo;
use undo::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WhichPanel {
    Left,
    Right,
}

impl WhichPanel {
    fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

struct WindowState {
    left: Panel,
    right: Panel,
    paned: gtk::Paned,
    active: Cell<WhichPanel>,
    busy: Cell<bool>,
    config: RefCell<Config>,
    last_mask: RefCell<String>,
    /// Menu items with a check mark; see [`update_checks`].
    size_map_action: gio::SimpleAction,
    preview_action: gio::SimpleAction,
    hidden_action: gio::SimpleAction,
    message: gtk::Label,
    message_generation: Cell<u64>,
    /// Unlocked password vault key; dropped (and wiped) on lock.
    vault_key: RefCell<Option<crate::sodium::Key>>,
    vault_used: Cell<std::time::Instant>,
    /// Watches on remote files being edited (F4), uploading them on save.
    remote_edits: RefCell<Vec<gio::FileMonitor>>,
    history: History,
    updates: Updates,
    filter: FilterEntry,
    /// The open menu of the right mouse button.
    menu: RefCell<Option<gtk::PopoverMenu>>,
    background: Background,
    dragged: RefCell<Option<Dragged>>,
    /// The row the dragged items would be dropped on.
    drop_row: RefCell<Option<glib::WeakRef<gtk::Widget>>>,
    /// Ends going through the databases of a server.
    counting: RefCell<Option<Arc<AtomicBool>>>,
}

/// Renamed files, old and new paths, on this computer or on a server.
struct BatchRename {
    /// As it was then: its id stays when the user changes the address.
    server: Option<crate::remote::servers::Server>,
    pairs: Vec<(PathBuf, PathBuf)>,
}

impl WindowState {
    fn panel(&self, which: WhichPanel) -> &Panel {
        match which {
            WhichPanel::Left => &self.left,
            WhichPanel::Right => &self.right,
        }
    }

    fn active_panel(&self) -> &Panel {
        self.panel(self.active.get())
    }

    fn other_panel(&self) -> &Panel {
        self.panel(self.active.get().other())
    }

    /// Shows a short message in the bottom bar for a few seconds.
    fn flash(self: &Rc<Self>, text: &str) {
        let generation = self.message_generation.get().wrapping_add(1);
        self.message_generation.set(generation);
        self.message.set_text(text);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_secs(4), move || {
            if let Some(state) = weak.upgrade() {
                if state.message_generation.get() == generation {
                    state.message.set_text("");
                }
            }
        });
    }
}

/// Opens the main window with `open_path` (a directory, an archive or another file) on the left.
pub fn build(app: &gtk::Application, open_path: Option<PathBuf>) {
    let config = Config::load();
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Salamander RS")
        .default_width(config.width)
        .default_height(config.height)
        .build();
    if config.maximized {
        window.maximize();
    }

    let new_panel = |requested: Option<&Path>, saved: &Option<PathBuf>| {
        Panel::new(requested, saved.as_deref(), config.show_hidden, config.show_parent_entry)
    };
    let left = new_panel(open_path.as_deref(), &config.left_dir);
    let right = new_panel(None, &config.right_dir);
    for panel in [&left, &right] {
        panel.set_column_visible(OptionalColumn::Extension, config.show_ext_column);
        panel.set_column_visible(OptionalColumn::Permissions, config.show_permissions_column);
        panel.set_column_visible(OptionalColumn::Owner, config.show_owner_column);
        panel.set_filter_anywhere(config.filter_anywhere);
    }

    left.place_pages_in(&right);
    right.place_pages_in(&left);
    let hotpaths = "Rychlé složky (skok Ctrl+číslo, uložení Ctrl+Shift+číslo)";
    left.set_heading_actions(&right, ("win.places-left", "Místa a svazky (Alt+F1)"), ("win.hotpaths-left", hotpaths));
    right.set_heading_actions(&left, ("win.places-right", "Místa a svazky (Alt+F2)"), ("win.hotpaths-right", hotpaths));

    let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
    paned.set_start_child(Some(&left.root));
    paned.set_end_child(Some(&right.root));
    paned.set_resize_start_child(true);
    paned.set_resize_end_child(true);
    paned.set_shrink_start_child(false);
    paned.set_shrink_end_child(false);
    paned.set_position(config.paned_position);
    paned.set_vexpand(true);

    let message = gtk::Label::new(None);
    message.set_xalign(1.0);
    message.set_hexpand(true);
    message.set_ellipsize(gtk::pango::EllipsizeMode::Start);
    message.set_margin_end(8);

    let state = Rc::new(WindowState {
        left,
        right,
        paned: paned.clone(),
        active: Cell::new(WhichPanel::Left),
        busy: Cell::new(false),
        config: RefCell::new(config),
        last_mask: RefCell::new("*.*".to_owned()),
        size_map_action: gio::SimpleAction::new_stateful("size-map", None, &false.to_variant()),
        preview_action: gio::SimpleAction::new_stateful("preview", None, &false.to_variant()),
        hidden_action: gio::SimpleAction::new_stateful("toggle-hidden", None, &false.to_variant()),
        message,
        message_generation: Cell::new(0),
        vault_key: RefCell::new(None),
        vault_used: Cell::new(std::time::Instant::now()),
        remote_edits: RefCell::new(Vec::new()),
        history: History::default(),
        updates: Updates::new(),
        filter: FilterEntry::new(),
        menu: RefCell::default(),
        background: Background::new(),
        dragged: RefCell::default(),
        drop_row: RefCell::default(),
        counting: RefCell::default(),
    });

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let menu_bar = build_menu_bar(&state.config.borrow());
    menu_bar.set_hexpand(true);
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    top.append(&menu_bar);
    top.append(&state.filter.entry);
    content.append(&top);
    content.append(&paned);
    content.append(&state.background.list);
    content.append(&build_button_bar(&state.message, &state.updates.button));
    window.set_child(Some(&content));

    install_style();
    set_active_panel(&state, WhichPanel::Left);
    connect_panel(&window, &state, WhichPanel::Left);
    connect_panel(&window, &state, WhichPanel::Right);
    install_actions(app, &window, &state);
    install_vault_autolock(&state);
    install_filter(&window, &state);
    install_update_check(&window, &state);
    install_dump_program(&window, &state);
    install_protect_databases(&window, &state);

    // The window owns the shared state for its whole lifetime. Other callbacks
    // use weak references so the panel widgets do not form reference cycles.
    let owned_state = Rc::clone(&state);
    window.connect_close_request(move |window| {
        if owned_state.busy.get() {
            show_error(window, "Nejprve dokončete nebo zrušte probíhající operaci");
            return glib::Propagation::Stop;
        }
        if keep_open(window, &owned_state) {
            return glib::Propagation::Stop;
        }
        save_config(window, &owned_state);
        lock_vault(&owned_state);
        disconnect_all();
        glib::Propagation::Proceed
    });

    // After a dialog closes or the window is re-activated without a focused widget, keys
    // must go to the active panel rather than nowhere.
    let weak_state = Rc::downgrade(&state);
    window.connect_is_active_notify(move |window| {
        if window.is_active() && gtk::prelude::RootExt::focus(window).is_none() {
            if let Some(state) = weak_state.upgrade() {
                state.active_panel().focus();
            }
        }
    });

    // Esc stops opening a slow directory wherever the keyboard focus is.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_state = Rc::downgrade(&state);
    keys.connect_key_pressed(move |_, key, _, _| {
        let Some(state) = weak_state.upgrade().filter(|_| key == gtk::gdk::Key::Escape) else {
            return glib::Propagation::Proceed;
        };
        let Some(panel) = [state.active_panel(), state.other_panel()].into_iter().find(|panel| panel.is_waiting()) else {
            return glib::Propagation::Proceed;
        };
        panel.cancel_loading();
        glib::Propagation::Stop
    });
    window.add_controller(keys);

    window.present();
    state.left.focus();
    let unread = state.config.borrow().unread.clone();
    if let Some(unread) = unread {
        show_error(&window, &format!("Nastavení se teď neukládá: {unread}"));
    }
}

fn save_config(window: &gtk::ApplicationWindow, state: &WindowState) {
    let mut config = state.config.borrow_mut();
    config.left_dir = Some(state.left.dir());
    config.right_dir = Some(state.right.dir());
    config.show_hidden = state.left.show_hidden() || state.right.show_hidden();
    config.maximized = window.is_maximized();
    if !config.maximized {
        let (width, height) = window.default_size();
        if width > 0 && height > 0 {
            config.width = width;
            config.height = height;
        }
    }
    config.paned_position = state.paned.position();
    if let Err(error) = config.save() {
        eprintln!("salamander-rs: nelze uložit nastavení: {error}");
    }
}

fn menu_item(menu: &gio::Menu, label: &str, action: &str, accel: Option<&str>) {
    let item = gio::MenuItem::new(Some(label), Some(action));
    if let Some(accel) = accel {
        // Display-only: these keys are handled by the panel so text entries keep them.
        item.set_attribute_value("accel", Some(&accel.to_variant()));
    }
    menu.append_item(&item);
}

fn section(items: &[(&str, &str, Option<&str>)]) -> gio::Menu {
    let menu = gio::Menu::new();
    for (label, action, accel) in items {
        menu_item(&menu, label, action, *accel);
    }
    menu
}

fn build_menu_bar(_config: &Config) -> gtk::PopoverMenuBar {
    let file_menu = gio::Menu::new();
    file_menu.append_section(
        None,
        &section(&[
            ("Přejmenovat…", "win.rename", None),
            ("Hromadně přejmenovat…", "win.batch-rename", None),
            ("Vrátit poslední operaci…", "win.undo", Some("<Control>z")),
            ("Zobrazit", "win.view", None),
            ("Upravit", "win.edit", None),
            ("Nový soubor…", "win.new-file", None),
            ("Kopírovat…", "win.copy", None),
            ("Přesunout…", "win.move", None),
            ("Nová složka…", "win.mkdir", None),
            ("Vytvořit symbolický odkaz…", "win.symlink", None),
        ]),
    );
    file_menu.append_section(
        None,
        &section(&[
            ("Přesunout do koše", "win.trash", None),
            ("Trvale smazat", "win.delete", None),
            ("Koš…", "win.trash-bin", None),
        ]),
    );
    file_menu.append_section(
        None,
        &section(&[
            ("Vlastnosti…", "win.properties", None),
            ("Oprávnění a atributy…", "win.attributes", None),
            ("Spočítat obsazené místo", "win.calc-size", None),
        ]),
    );
    file_menu.append_section(
        None,
        &section(&[
            ("Zabalit…", "win.pack", None),
            ("Rozbalit…", "win.unpack", None),
            ("Otevřít v aplikaci", "win.open-external", Some("<Shift>Return")),
        ]),
    );
    file_menu.append_section(None, &section(&[("Zavřít", "win.close", None)]));

    let edit_menu = gio::Menu::new();
    edit_menu.append_section(
        None,
        &section(&[
            ("Kopírovat do schránky", "win.clip-copy", Some("<Control>c")),
            ("Vyjmout do schránky", "win.clip-cut", Some("<Control>x")),
            ("Vložit ze schránky", "win.clip-paste", Some("<Control>v")),
            ("Kopírovat cestu jako text", "win.copy-path", Some("<Control><Shift>c")),
        ]),
    );
    edit_menu.append_section(
        None,
        &section(&[
            ("Vybrat vše", "win.mark-all", Some("<Control>a")),
            ("Zrušit výběr", "win.clear-marks", Some("<Control>d")),
            ("Vybrat skupinu…", "win.select-group", Some("KP_Add")),
            ("Odznačit skupinu…", "win.unselect-group", Some("KP_Subtract")),
            ("Invertovat výběr", "win.invert-marks", Some("KP_Multiply")),
            ("Porovnat adresáře", "win.compare", None),
            ("Porovnat soubory", "win.compare-files", None),
            ("Synchronizovat složky…", "win.sync", None),
        ]),
    );

    let go_menu = gio::Menu::new();
    go_menu.append_section(
        None,
        &section(&[
            ("Levý panel: místa a svazky…", "win.places-left", None),
            ("Pravý panel: místa a svazky…", "win.places-right", None),
            ("Upravit cestu", "win.focus-path", None),
        ]),
    );
    go_menu.append_section(
        None,
        &section(&[
            ("Zpět", "win.back", None),
            ("Vpřed", "win.forward", None),
            ("Nadřazený adresář", "win.go-parent", Some("BackSpace")),
            ("Domovská složka", "win.home", None),
        ]),
    );
    go_menu.append_section(
        None,
        &section(&[
            ("Prohodit panely", "win.swap-panels", None),
            ("Stejný adresář v druhém panelu", "win.same-dir", None),
        ]),
    );
    go_menu.append_section(
        None,
        &section(&[
            ("Levý panel: rychlé složky…", "win.hotpaths-left", None),
            ("Pravý panel: rychlé složky…", "win.hotpaths-right", None),
            ("Uložit rychlou složku…", "win.hotpath-set", Some("<Control><Shift>1")),
        ]),
    );

    let view_menu = gio::Menu::new();
    view_menu.append_section(
        None,
        &section(&[
            ("Přepnout panel", "win.switch-panel", Some("Tab")),
            ("Filtr jmen", "win.filter", None),
            ("Náhled souboru", "win.preview", None),
            ("Mapa velikostí", "win.size-map", None),
            ("Zobrazit skryté položky", "win.toggle-hidden", None),
            ("Obnovit panel", "win.reload", None),
        ]),
    );
    view_menu.append_section(
        Some("Řazení"),
        &section(&[
            ("Podle jména", "win.sort-name", None),
            ("Podle přípony", "win.sort-ext", None),
            ("Podle času", "win.sort-time", None),
            ("Podle velikosti", "win.sort-size", None),
        ]),
    );
    view_menu.append_section(
        Some("Sloupce"),
        &section(&[
            ("Přípona", "win.column-ext", None),
            (PERMISSIONS_TITLE, "win.column-permissions", None),
        ]),
    );
    if !cfg!(windows) {
        menu_item(&view_menu, "Vlastník", "win.column-owner", None);
    }

    let tools_menu = gio::Menu::new();
    tools_menu.append_section(
        None,
        &section(&[
            ("Hledat soubory…", "win.find", None),
            ("Hledat duplicity…", "win.duplicates", None),
            ("Otevřít terminál zde", "win.terminal", None),
            ("Operace na pozadí", "win.background", None),
        ]),
    );
    tools_menu.append_section(None, &section(&[("Nastavení…", "win.settings", None)]));

    let help_menu = section(&[
        ("Klávesové zkratky", "win.shortcuts", None),
        ("Zkontrolovat aktualizace…", "win.update", None),
        ("O aplikaci", "win.about", None),
    ]);

    let model = gio::Menu::new();
    model.append_submenu(Some("_Soubor"), &file_menu);
    model.append_submenu(Some("Úp_ravy"), &edit_menu);
    model.append_submenu(Some("_Přejít"), &go_menu);
    model.append_submenu(Some("_Zobrazit"), &view_menu);
    model.append_submenu(Some("_Nástroje"), &tools_menu);
    let remote_menu = gio::Menu::new();
    remote_menu.append_section(
        None,
        &section(&[
            ("Připojit k serveru…", "win.servers", None),
            ("Odpojit", "win.disconnect", None),
        ]),
    );
    remote_menu.append_section(None, &section(&[("Cloudové účty…", "win.cloud-accounts", None)]));
    remote_menu.append_section(
        None,
        &section(&[
            ("Log vzdálených operací", "win.remote-log", None),
            ("Zamknout trezor hesel", "win.vault-lock", None),
            ("Změnit hlavní heslo trezoru…", "win.vault-change", None),
        ]),
    );
    model.append_submenu(Some("_Vzdálené"), &remote_menu);
    model.append_submenu(Some("Nápo_věda"), &help_menu);
    gtk::PopoverMenuBar::from_model(Some(&model))
}

fn build_button_bar(message: &gtk::Label, update: &gtk::Button) -> gtk::Box {
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    bar.add_css_class("fkey-bar");
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    buttons.set_homogeneous(true);
    buttons.set_margin_start(4);
    buttons.set_margin_bottom(4);
    for (key, label, action) in [
        ("F2", "Přejmenovat", "win.rename"),
        ("F3", "Zobrazit", "win.view"),
        ("F4", "Upravit", "win.edit"),
        ("F5", "Kopírovat", "win.copy"),
        ("F6", "Přesunout", "win.move"),
        ("F7", "Nová složka", "win.mkdir"),
        ("F8", "Smazat", "win.trash"),
        ("Alt+F7", "Hledat", "win.find"),
    ] {
        let button = gtk::Button::new();
        let text = gtk::Label::new(None);
        text.set_markup(&format!("<b>{key}</b> {label}"));
        button.set_child(Some(&text));
        button.set_action_name(Some(action));
        // Clicking must not steal keyboard focus from the active panel.
        button.set_focusable(false);
        button.set_focus_on_click(false);
        button.add_css_class("flat");
        buttons.append(&button);
    }
    bar.append(&buttons);
    bar.append(message);
    bar.append(update);
    bar
}

fn install_style() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(
        ".active-panel { background-color: alpha(@theme_selected_bg_color, 0.10); }
         .file-list .marked { color: #e01b24; font-weight: bold; }
         .symlink { font-style: italic; }
         .panel-info, .panel-status { font-size: smaller; }
         .sync-list button { padding: 0 6px; min-height: 0; }
         .sync-list button.error { color: @error_color; }
         .waiting-card { padding: 14px 18px; border-radius: 8px; border: 1px solid alpha(currentColor, 0.25);
                         background-color: @theme_bg_color; box-shadow: 0 2px 8px alpha(black, 0.25); }
         .table-grid { background-color: @theme_base_color; color: @theme_text_color; }
         .filter-entry { min-height: 0; padding-top: 2px; padding-bottom: 2px; }
         .hotpaths row { padding: 2px 4px; min-height: 34px; }
         .hotpaths button { padding: 2px 4px; min-width: 0; min-height: 0; }
         .places-button { padding: 2px 6px; min-width: 0; min-height: 0; }
         .folder-tree, .folder-tree-files { background-color: @theme_base_color; }
         .folder-tree > row { padding: 0 8px; min-height: 22px; }
         .folder-tree:not(:focus-within) > row:selected { background-color: alpha(@theme_selected_bg_color, 0.25);
                                                         color: @theme_fg_color; }
         .folder-tree-name { margin-left: 6px; margin-right: 8px; }
         .folder-tree-size { font-feature-settings: \"tnum\"; }
         .folder-tree-bar { color: @theme_selected_bg_color; }
         .folder-tree:focus-within > row:selected .folder-tree-bar { color: @theme_selected_fg_color; }
         .folder-tree-heading { padding: 4px 8px; background-color: alpha(currentColor, 0.06); }
         .folder-tree-path { font-weight: bold; }
         .verdict.success { color: @success_color; }
         .verdict.error { color: @error_color; }
         .file-list row.drop-row { box-shadow: inset 0 0 0 2px @theme_selected_bg_color; }
         .background-row { padding: 1px 8px; border-top: 1px solid alpha(currentColor, 0.15); font-size: smaller; }
         .background-row.waiting { background-color: alpha(@warning_color, 0.25); }
         .background-row button { padding: 1px 6px; min-height: 0; }
         .drag-label { padding: 4px 10px; border-radius: 4px; color: @theme_selected_fg_color;
                       background-color: @theme_selected_bg_color; }
         .fkey-bar button { padding: 2px 4px; min-height: 0; }",
    );
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn set_active_panel(state: &WindowState, active: WhichPanel) {
    state.active.set(active);
    // The size map and the preview always belong to the active panel and cover the other one.
    if state.other_panel().map_active() {
        state.other_panel().hide_map();
        state.active_panel().show_map();
    } else if state.other_panel().preview_active() {
        state.other_panel().hide_preview();
        state.active_panel().show_preview();
    }
    highlight_active(state);
    update_checks(state);
    show_filter(state);
}

/// Highlights the half of the window the user works in: the active panel, or its size map or
/// preview.
fn highlight_active(state: &WindowState) {
    let (mut shown, mut other) = (state.active_panel(), state.other_panel());
    if shown.map_targeted() || shown.preview_reading() {
        std::mem::swap(&mut shown, &mut other);
    }
    other.root.remove_css_class("active-panel");
    shown.root.add_css_class("active-panel");
}

/// Check marks in the menu of what is switched on, for the active panel.
fn update_checks(state: &WindowState) {
    let panel = state.active_panel();
    state.size_map_action.set_state(&panel.map_active().to_variant());
    state.preview_action.set_state(&panel.preview_active().to_variant());
    state.hidden_action.set_state(&panel.show_hidden().to_variant());
}

fn show_size_map(state: &WindowState, show: bool) {
    let panel = state.active_panel();
    if show {
        panel.show_map();
    } else {
        panel.hide_map();
    }
    highlight_active(state);
    update_checks(state);
}

fn show_preview(state: &WindowState, show: bool) {
    let panel = state.active_panel();
    if show {
        panel.show_preview();
    } else {
        panel.hide_preview();
    }
    highlight_active(state);
    update_checks(state);
}

/// Shows the list of the other panel instead of what covers it.
fn uncover_other(state: &WindowState) {
    show_size_map(state, false);
    show_preview(state, false);
}

/// The menu keeps keyboard focus after a click, but the map and the preview are there to follow
/// the cursor of the list. It gets the focus later, because the menu is just closing.
fn focus_active_later(state: &Rc<WindowState>) {
    let weak_state = Rc::downgrade(state);
    glib::idle_add_local_once(move || {
        if let Some(state) = weak_state.upgrade() {
            state.active_panel().focus();
        }
    });
}

fn activate(window: &gtk::ApplicationWindow, action: &str) {
    gio::prelude::ActionGroupExt::activate_action(window, action, None);
}

/// The digit on a key of the row above letters: X11/evdev codes, on Windows virtual keys.
fn digit_of_keycode(keycode: u32) -> Option<usize> {
    let digit = if cfg!(windows) {
        keycode.checked_sub(0x30).filter(|digit| *digit <= 9)
    } else {
        (10..=19).contains(&keycode).then(|| (keycode - 9) % 10)
    };
    digit.map(|digit| digit as usize)
}

fn is_modifier(key: gtk::gdk::Key) -> bool {
    use gtk::gdk::Key;
    matches!(
        key,
        Key::Shift_L | Key::Shift_R | Key::Caps_Lock | Key::Control_L | Key::Control_R | Key::Alt_L | Key::Alt_R
            | Key::ISO_Level3_Shift | Key::Super_L | Key::Super_R
    )
}

/// Character typed without Ctrl/Alt/Super, used for quick search.
fn typed_char(key: gtk::gdk::Key, modifiers: gtk::gdk::ModifierType) -> Option<char> {
    use gtk::gdk::ModifierType;
    if modifiers.intersects(
        ModifierType::CONTROL_MASK | ModifierType::ALT_MASK | ModifierType::SUPER_MASK,
    ) {
        return None;
    }
    key.to_unicode().filter(|ch| !ch.is_control())
}

fn connect_panel(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, which: WhichPanel) {
    let panel = state.panel(which);

    let weak_state = Rc::downgrade(state);
    panel.path_entry.connect_has_focus_notify(move |entry| {
        if entry.has_focus() {
            if let Some(state) = weak_state.upgrade() {
                state.panel(which).set_preview_reading(false);
                set_active_panel(&state, which);
            }
        }
    });

    let click = gtk::GestureClick::new();
    let weak_state = Rc::downgrade(state);
    click.connect_pressed(move |_, _, _, _| {
        if let Some(state) = weak_state.upgrade() {
            set_active_panel(&state, which);
        }
    });
    panel.view().add_controller(click);
    let focus = gtk::EventControllerFocus::new();
    let weak_state = Rc::downgrade(state);
    focus.connect_enter(move |_| {
        if let Some(state) = weak_state.upgrade() {
            state.panel(which).set_map_targeted(false);
            state.panel(which).set_preview_reading(false);
            highlight_active(&state);
        }
    });
    panel.view().add_controller(focus);
    connect_map(window, state, which);
    connect_preview(window, state, which);
    connect_menu(window, state, which);
    connect_drag(window, state, which);

    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    panel.view().connect_activate(move |_, position| {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
            return;
        };
        set_active_panel(&state, which);
        state.panel(which).set_cursor_position(position);
        activate(&window, "activate-entry");
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    keys.connect_key_pressed(move |_, key, keycode, modifiers| {
        use gtk::gdk::{Key, ModifierType};
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
            return glib::Propagation::Proceed;
        };
        set_active_panel(&state, which);
        let panel = state.panel(which).clone();
        let ctrl = modifiers.contains(ModifierType::CONTROL_MASK);
        let shift = modifiers.contains(ModifierType::SHIFT_MASK);
        let alt = modifiers.contains(ModifierType::ALT_MASK);
        let plain = !ctrl && !shift && !alt;

        if panel.quick_search_active() {
            match key {
                Key::Escape => {
                    panel.quick_search_end();
                    return glib::Propagation::Stop;
                }
                Key::BackSpace => {
                    panel.quick_search_pop();
                    return glib::Propagation::Stop;
                }
                Key::Down if plain => {
                    panel.quick_search_next(true);
                    return glib::Propagation::Stop;
                }
                Key::Up if plain => {
                    panel.quick_search_next(false);
                    return glib::Propagation::Stop;
                }
                // Shift comes before the character typed with it.
                _ if is_modifier(key) => return glib::Propagation::Proceed,
                _ => {}
            }
            if let Some(ch) = typed_char(key, modifiers) {
                panel.quick_search_push(ch);
                return glib::Propagation::Stop;
            }
            panel.quick_search_end();
        }

        if key == Key::Escape && plain && !panel.filter().is_empty() {
            panel.set_filter("");
            return glib::Propagation::Stop;
        }

        // Hot paths use hardware keycodes of the digit row, so they also work on layouts
        // such as Czech where the unshifted row produces accented letters.
        if let Some(index) = digit_of_keycode(keycode).filter(|_| ctrl && !alt) {
            if shift {
                set_hotpath(&window, &state, &panel, index);
            } else {
                go_hotpath(&window, &state, &panel, index);
            }
            return glib::Propagation::Stop;
        }

        let action = match key {
            Key::Tab | Key::ISO_Left_Tab => Some("switch-panel"),
            Key::Return | Key::KP_Enter if alt && shift => Some("calc-size"),
            Key::Return | Key::KP_Enter if alt => Some("properties"),
            Key::Return | Key::KP_Enter if shift => Some("open-external"),
            Key::Return | Key::KP_Enter => Some("activate-entry"),
            Key::BackSpace if plain => Some("go-parent"),
            Key::Insert if plain => Some("toggle-mark"),
            Key::space if plain => Some("toggle-mark"),
            Key::Up if shift && !ctrl => {
                panel.mark_and_move(-1);
                return glib::Propagation::Stop;
            }
            Key::Down if shift && !ctrl => {
                panel.mark_and_move(1);
                return glib::Propagation::Stop;
            }
            Key::KP_Add => Some("select-group"),
            Key::KP_Subtract => Some("unselect-group"),
            Key::KP_Multiply => Some("invert-marks"),
            Key::a | Key::A if ctrl => Some("mark-all"),
            Key::d | Key::D if ctrl => Some("clear-marks"),
            Key::c | Key::C if ctrl && shift => Some("copy-path"),
            Key::c | Key::C if ctrl => Some("clip-copy"),
            Key::x | Key::X if ctrl => Some("clip-cut"),
            Key::v | Key::V if ctrl => Some("clip-paste"),
            Key::z | Key::Z if ctrl && !shift => Some("undo"),
            Key::Page_Up if ctrl => Some("go-parent"),
            Key::Page_Down if ctrl => Some("activate-entry"),
            Key::Left if ctrl && !alt => {
                open_in_panel(&state, WhichPanel::Left);
                return glib::Propagation::Stop;
            }
            Key::Right if ctrl && !alt => {
                open_in_panel(&state, WhichPanel::Right);
                return glib::Propagation::Stop;
            }
            Key::Delete if shift => Some("delete"),
            Key::Delete | Key::KP_Delete => Some("trash"),
            Key::Menu => Some("menu"),
            Key::F10 if shift => Some("menu"),
            _ => None,
        };
        if let Some(action) = action {
            activate(&window, action);
            return glib::Propagation::Stop;
        }
        if let Some(ch) = typed_char(key, modifiers).filter(|ch| *ch != ' ') {
            panel.quick_search_push(ch);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    panel.view().add_controller(keys);
}

/// Mouse and keyboard in the size map of a panel. Keys that act on the selected item are the same as in
/// the list; there are no marks and no quick search.
fn connect_map(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, which: WhichPanel) {
    let map = state.panel(which).map();
    let weak_state = Rc::downgrade(state);
    map.connect_has_focus_notify(move |map| {
        if let Some(state) = weak_state.upgrade().filter(|_| map.has_focus()) {
            state.panel(which).set_map_targeted(true);
            set_active_panel(&state, which);
        }
    });
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    map.connect_activated(move || {
        if let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) {
            set_active_panel(&state, which);
            activate(&window, "activate-entry");
        }
    });

    let keys = gtk::EventControllerKey::new();
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    keys.connect_key_pressed(move |_, key, keycode, modifiers| {
        use gtk::gdk::{Key, ModifierType};
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
            return glib::Propagation::Proceed;
        };
        let panel = state.panel(which).clone();
        let ctrl = modifiers.contains(ModifierType::CONTROL_MASK);
        let shift = modifiers.contains(ModifierType::SHIFT_MASK);
        let alt = modifiers.contains(ModifierType::ALT_MASK);
        let plain = !ctrl && !shift && !alt;
        if let Some(index) = digit_of_keycode(keycode).filter(|_| ctrl && !alt && !shift) {
            go_hotpath(&window, &state, &panel, index);
            return glib::Propagation::Stop;
        }
        let step = match key {
            Key::Up => Some(Step::Out),
            Key::Down => Some(Step::In),
            Key::Left => Some(Step::Larger),
            Key::Right => Some(Step::Smaller),
            _ => None,
        };
        if let Some(step) = step.filter(|_| plain) {
            panel.map_step(step);
            return glib::Propagation::Stop;
        }
        let action = match key {
            Key::Tab | Key::ISO_Left_Tab => "switch-panel",
            Key::Escape if plain => "size-map",
            Key::Return | Key::KP_Enter if alt && !shift => "properties",
            Key::Return | Key::KP_Enter if shift && !alt => "open-external",
            Key::Return | Key::KP_Enter if plain => "activate-entry",
            Key::BackSpace if plain => "go-parent",
            Key::Page_Up if ctrl => "go-parent",
            Key::Page_Down if ctrl => "activate-entry",
            Key::c | Key::C if ctrl && shift => "copy-path",
            Key::c | Key::C if ctrl => "clip-copy",
            Key::x | Key::X if ctrl => "clip-cut",
            Key::v | Key::V if ctrl => "clip-paste",
            Key::Delete if shift => "delete",
            Key::Delete | Key::KP_Delete => "trash",
            Key::Menu => "menu",
            Key::F10 if shift => "menu",
            _ => return glib::Propagation::Proceed,
        };
        activate(&window, action);
        glib::Propagation::Stop
    });
    map.add_controller(keys);
}

/// Keyboard in the preview of a panel. The arrows and the like scroll it. In the tree of a directory
/// the keys that act on an item are the same as in the list.
fn connect_preview(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, which: WhichPanel) {
    let preview = state.panel(which).preview_widget();
    let focus = gtk::EventControllerFocus::new();
    let weak_state = Rc::downgrade(state);
    focus.connect_enter(move |_| {
        if let Some(state) = weak_state.upgrade() {
            state.panel(which).set_preview_reading(true);
            highlight_active(&state);
        }
    });
    preview.add_controller(focus);

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    keys.connect_key_pressed(move |_, key, keycode, modifiers| {
        use gtk::gdk::{Key, ModifierType};
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
            return glib::Propagation::Proceed;
        };
        let held = modifiers & (ModifierType::CONTROL_MASK | ModifierType::SHIFT_MASK | ModifierType::ALT_MASK);
        if let Some(index) = digit_of_keycode(keycode).filter(|_| held == ModifierType::CONTROL_MASK) {
            go_hotpath(&window, &state, state.panel(which), index);
            return glib::Propagation::Stop;
        }
        let panel = state.panel(which);
        if panel.tree_targeted() {
            let (ctrl, shift, alt) = (ModifierType::CONTROL_MASK, ModifierType::SHIFT_MASK, ModifierType::ALT_MASK);
            let tree = panel.folder_tree();
            if tree.search_active() {
                match key {
                    Key::Escape if held.is_empty() => tree.search_end(),
                    Key::BackSpace if held.is_empty() => tree.search_pop(),
                    Key::Down | Key::KP_Down if held.is_empty() => tree.search_next(true),
                    Key::Up | Key::KP_Up if held.is_empty() => tree.search_next(false),
                    _ if is_modifier(key) => return glib::Propagation::Proceed,
                    _ => match typed_char(key, modifiers) {
                        Some(typed) => tree.search_push(typed),
                        None => tree.search_end(),
                    },
                }
                if tree.search_active() || matches!(key, Key::Escape | Key::BackSpace) {
                    return glib::Propagation::Stop;
                }
            }
            let step = step_for_key(key).filter(|_| (held & !shift).is_empty() && !panel.tree_in_files());
            if let Some(step) = step {
                panel.tree_step(step);
                return glib::Propagation::Stop;
            }
            let action = match key {
                // From the tree to the files, from there to the list, and back with Shift.
                Key::Tab if held.is_empty() && !panel.tree_in_files() && panel.tree_go_to_files(true) => {
                    return glib::Propagation::Stop;
                }
                Key::Tab | Key::ISO_Left_Tab if held == shift && panel.tree_in_files() => {
                    panel.tree_go_to_files(false);
                    return glib::Propagation::Stop;
                }
                Key::Return | Key::KP_Enter if held.is_empty() => {
                    panel.open_from_tree();
                    return glib::Propagation::Stop;
                }
                Key::Return | Key::KP_Enter if held == alt => Some("properties"),
                Key::Return | Key::KP_Enter if held == shift => Some("open-external"),
                Key::c | Key::C if held == ctrl | shift => Some("copy-path"),
                Key::c | Key::C if held == ctrl => Some("clip-copy"),
                Key::x | Key::X if held == ctrl => Some("clip-cut"),
                Key::Delete if held == shift => Some("delete"),
                Key::Delete | Key::KP_Delete if held.is_empty() => Some("trash"),
                Key::Menu if held.is_empty() => Some("menu"),
                Key::F10 if held == shift => Some("menu"),
                _ => None,
            };
            if let Some(action) = action {
                activate(&window, action);
                return glib::Propagation::Stop;
            }
            if let Some(typed) = typed_char(key, modifiers).filter(|typed| *typed != ' ') {
                tree.search_push(typed);
                return glib::Propagation::Stop;
            }
        }
        match key {
            Key::Tab | Key::ISO_Left_Tab => activate(&window, "switch-panel"),
            Key::Escape if held.is_empty() => activate(&window, "preview"),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    preview.add_controller(keys);
}

fn add_window_action(
    app: &gtk::Application,
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    name: &str,
    accels: &[&str],
    handler: impl Fn(&gtk::ApplicationWindow, &Rc<WindowState>) + 'static,
) {
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    let action = match name {
        "size-map" => state.size_map_action.clone(),
        "preview" => state.preview_action.clone(),
        "toggle-hidden" => state.hidden_action.clone(),
        _ => gio::SimpleAction::new(name, None),
    };
    action.connect_activate(move |_, _| {
        if let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) {
            handler(&window, &state);
        }
    });
    window.add_action(&action);
    if !accels.is_empty() {
        app.set_accels_for_action(&format!("win.{name}"), accels);
    }
}

fn add_column_toggle(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    name: &str,
    column: OptionalColumn,
    initial: bool,
) {
    let action = gio::SimpleAction::new_stateful(name, None, &initial.to_variant());
    let weak_state = Rc::downgrade(state);
    action.connect_activate(move |action, _| {
        let visible = !action
            .state()
            .and_then(|state| state.get::<bool>())
            .unwrap_or(false);
        action.set_state(&visible.to_variant());
        if let Some(state) = weak_state.upgrade() {
            state.left.set_column_visible(column, visible);
            state.right.set_column_visible(column, visible);
            {
                let mut config = state.config.borrow_mut();
                match column {
                    OptionalColumn::Extension => config.show_ext_column = visible,
                    OptionalColumn::Permissions => config.show_permissions_column = visible,
                    OptionalColumn::Owner => config.show_owner_column = visible,
                }
            }
            save_settings(&state);
        }
    });
    window.add_action(&action);
}

/// Settings changed in the menu or the settings window are saved right away.
fn save_settings(state: &WindowState) {
    if let Err(error) = state.config.borrow_mut().save() {
        eprintln!("salamander-rs: nelze uložit nastavení: {error}");
    }
}

fn add_parent_entry_toggle(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, initial: bool) {
    let action = gio::SimpleAction::new_stateful("parent-entry", None, &initial.to_variant());
    let weak_state = Rc::downgrade(state);
    action.connect_activate(move |action, _| {
        let show = !action.state().and_then(|state| state.get::<bool>()).unwrap_or(false);
        action.set_state(&show.to_variant());
        if let Some(state) = weak_state.upgrade() {
            state.left.set_show_parent_entry(show);
            state.right.set_show_parent_entry(show);
            state.config.borrow_mut().show_parent_entry = show;
            save_settings(&state);
        }
    });
    window.add_action(&action);
}

/// Why an operation on real files cannot be done in the panel.
fn unsupported(panel: &Panel) -> Option<&'static str> {
    if panel.cloud().is_some() {
        Some(CLOUD_UNSUPPORTED)
    } else if panel.sql().is_some() {
        Some(SQL_UNSUPPORTED)
    } else {
        panel.remote().map(|_| REMOTE_UNSUPPORTED)
    }
}

fn install_actions(
    app: &gtk::Application,
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
) {
    let action = |name: &str, accels: &[&str], handler: fn(&gtk::ApplicationWindow, &Rc<WindowState>)| {
        add_window_action(app, window, state, name, accels, handler);
    };
    // Actions that only make sense on real files are refused inside archives, on servers and in the cloud.
    let fs_action = |name: &str, accels: &[&str], handler: fn(&gtk::ApplicationWindow, &Rc<WindowState>)| {
        add_window_action(app, window, state, name, accels, move |window, state| {
            if let Some(message) = unsupported(state.active_panel()) {
                show_error(window, message);
            } else if state.active_panel().archive().is_some() {
                show_error(window, ARCHIVE_UNSUPPORTED);
            } else {
                handler(window, state);
            }
        });
    };
    // Actions with a separate implementation for remote panels; refused inside archives.
    let routed = |name: &str,
                  accels: &[&str],
                  local: fn(&gtk::ApplicationWindow, &Rc<WindowState>),
                  remote: fn(&gtk::ApplicationWindow, &Rc<WindowState>)| {
        add_window_action(app, window, state, name, accels, move |window, state| {
            if state.active_panel().is_remote() {
                remote(window, state);
            } else if state.active_panel().archive().is_some() {
                show_error(window, ARCHIVE_UNSUPPORTED);
            } else {
                local(window, state);
            }
        });
    };

    // Panel and navigation.
    action("switch-panel", &[], |_, state| {
        // The other panel is covered, so the keyboard goes to what covers it and back.
        let panel = state.active_panel();
        if panel.map_active() {
            panel.set_map_targeted(!panel.map_targeted());
            panel.focus();
            highlight_active(state);
            return;
        }
        if panel.preview_active() {
            panel.set_preview_reading(!panel.preview_reading());
            panel.focus();
            highlight_active(state);
            return;
        }
        let next = state.active.get().other();
        set_active_panel(state, next);
        state.panel(next).focus();
    });
    action("activate-entry", &[], |window, state| {
        activate_entry(state.active_panel(), window);
    });
    action("go-parent", &[], |_, state| state.active_panel().navigate_parent());
    action("back", &["<Alt>Left"], |_, state| state.active_panel().history_back());
    action("forward", &["<Alt>Right"], |_, state| {
        state.active_panel().history_forward()
    });
    action("home", &["<Alt>Home"], |_, state| state.active_panel().navigate_home());
    action("focus-path", &["<Control>l", "<Shift>F7"], |_, state| {
        let entry = &state.active_panel().path_entry;
        entry.grab_focus();
        entry.select_region(0, -1);
    });
    action("swap-panels", &["<Control>u"], |_, state| {
        let (left, right) = (state.left.location().display(), state.right.location().display());
        state.left.navigate(&right);
        state.right.navigate(&left);
    });
    action("same-dir", &[], |_, state| {
        let dir = state.active_panel().location().display();
        uncover_other(state);
        state.other_panel().navigate(&dir);
    });
    action("places-left", &["<Alt>F1"], |window, state| {
        open_places(window, state, WhichPanel::Left)
    });
    action("places-right", &["<Alt>F2"], |window, state| {
        open_places(window, state, WhichPanel::Right)
    });
    action("hotpaths-left", &[], |window, state| open_hotpaths(window, state, WhichPanel::Left));
    action("hotpaths-right", &[], |window, state| open_hotpaths(window, state, WhichPanel::Right));
    action("hotpath-set", &[], |window, state| {
        let weak_state = Rc::downgrade(state);
        let weak_window = window.downgrade();
        dialogs::prompt(
            window,
            "Uložit rychlou složku",
            "Číslo 0–9 (pak skok Ctrl+číslo):",
            "1",
            "Uložit",
            move |text| {
                let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade())
                else {
                    return;
                };
                match text.trim().parse::<usize>() {
                    Ok(index) if index < HOTPATH_COUNT => {
                        set_hotpath(&window, &state, state.active_panel(), index)
                    }
                    _ => show_error(&window, "Zadejte číslo 0–9"),
                }
            },
        );
    });

    // Marks.
    action("toggle-mark", &[], |_, state| {
        state.active_panel().toggle_mark_and_advance()
    });
    action("mark-all", &[], |_, state| state.active_panel().mark_all());
    action("clear-marks", &[], |_, state| state.active_panel().clear_marks());
    action("invert-marks", &[], |_, state| state.active_panel().invert_marks());
    action("select-group", &[], |window, state| begin_mark_group(window, state, true));
    action("unselect-group", &[], |window, state| begin_mark_group(window, state, false));
    action("compare", &["<Shift>F2"], compare_directories);
    action("compare-files", &["<Shift>F3"], compare_files);
    action("sync", &["<Control>s"], begin_sync);

    // View.
    action("filter", &["<Control>f"], |_, state| focus_filter(state));
    action("toggle-hidden", &["<Control>h"], |_, state| {
        state.active_panel().toggle_hidden();
        update_checks(state);
    });
    action("size-map", &["<Control>g"], |_, state| {
        show_size_map(state, !state.active_panel().map_active());
        focus_active_later(state);
    });
    action("preview", &["<Control>p"], |_, state| {
        show_preview(state, !state.active_panel().preview_active());
        focus_active_later(state);
    });
    action("reload", &["<Control>r"], |_, state| state.active_panel().reload());
    action("sort-name", &["<Control>F3"], |_, state| {
        state.active_panel().sort_by(SortKey::Name)
    });
    action("sort-ext", &["<Control>F4"], |_, state| {
        state.active_panel().sort_by(SortKey::Extension)
    });
    action("sort-time", &["<Control>F5"], |_, state| {
        state.active_panel().sort_by(SortKey::Time)
    });
    action("sort-size", &["<Control>F6"], |_, state| {
        state.active_panel().sort_by(SortKey::Size)
    });
    {
        let config = state.config.borrow();
        add_column_toggle(window, state, "column-ext", OptionalColumn::Extension, config.show_ext_column);
        add_column_toggle(
            window,
            state,
            "column-permissions",
            OptionalColumn::Permissions,
            config.show_permissions_column,
        );
        add_column_toggle(window, state, "column-owner", OptionalColumn::Owner, config.show_owner_column);
        add_parent_entry_toggle(window, state, config.show_parent_entry);
    }
    action("settings", &["<Control>comma"], |window, _| settings::open(window));

    // File operations.
    routed("rename", &["F2"], begin_rename, remote_rename);
    routed("batch-rename", &["<Control>m"], begin_batch_rename, |window, state| {
        if let Some(message) = unsupported(state.active_panel()).filter(|_| state.active_panel().remote().is_none()) {
            show_error(window, message);
        } else {
            begin_batch_rename(window, state);
        }
    });
    action("undo", &[], begin_undo);
    action("menu", &[], open_menu);
    action("background", &["<Control>b"], show_background);
    action("view", &["F3"], |window, state| {
        let panel = state.active_panel();
        if panel.is_remote() {
            remote_view(window, state);
        } else if let Some((archive, inner, is_dir)) = archive_cursor(panel) {
            if !is_dir {
                with_extracted(window, archive, inner, |window, path| viewer::open(window, &path));
            }
        } else if let Some(path) = panel.cursor_path() {
            viewer::open(window, &path);
        }
    });
    action("open-external", &[], |window, state| {
        let panel = state.active_panel();
        if panel.is_remote() {
            remote_open_external(window, state);
        } else if let Some((archive, inner, is_dir)) = archive_cursor(panel) {
            if !is_dir {
                with_extracted(window, archive, inner, open_file);
            }
        } else if let Some(path) = panel.cursor_path() {
            open_file(window, path);
        }
    });
    routed(
        "edit",
        &["F4"],
        |window, state| {
            if let Some(entry) = state.active_panel().cursor_entry() {
                let (path, is_dir) = entry.with_entry(|item| (item.path.clone(), item.is_dir_like()));
                if is_dir {
                    show_error(window, "Adresář nelze upravit; použijte Enter");
                } else {
                    edit_file(window, &path);
                }
            }
        },
        remote_edit,
    );
    routed("new-file", &["<Shift>F4"], begin_new_file, remote_new_file);
    action("copy", &["F5"], |window, state| begin_copy_move(window, state, OpKind::Copy));
    action("move", &["F6"], |window, state| begin_copy_move(window, state, OpKind::Move));
    routed("mkdir", &["F7"], begin_mkdir, remote_mkdir);
    fs_action("symlink", &["<Control><Shift>F5"], begin_symlink);
    fs_action("pack", &["<Alt>F5"], begin_pack);
    action("unpack", &["<Alt>F9"], begin_unpack);
    action("trash", &["F8"], |window, state| begin_removal(window, state, false));
    action("trash-bin", &[], open_trash);
    action("delete", &["<Shift>F8"], |window, state| begin_removal(window, state, true));
    action("properties", &["<Alt>Return"], |window, state| {
        if state.active_panel().is_remote() {
            remote_info(window, state);
        } else if state.active_panel().archive().is_some() {
            show_archive_info(window, state.active_panel());
        } else {
            open_properties(window, state, props::Page::General)
        }
    });
    routed(
        "attributes",
        &["<Control>F2"],
        |window, state| open_properties(window, state, props::Page::Permissions),
        remote_chmod,
    );
    routed("calc-size", &["<Alt><Shift>Return"], calculate_size, count_databases);

    // Clipboard.
    fs_action("clip-copy", &[], |window, state| clipboard_copy(window, state, false));
    fs_action("clip-cut", &[], |window, state| clipboard_copy(window, state, true));
    fs_action("clip-paste", &[], clipboard_paste);
    action("copy-path", &[], |window, state| {
        let paths = state.active_panel().selected_or_cursor();
        if paths.is_empty() {
            return;
        }
        let text = paths
            .iter()
            .map(|path| path.to_string_lossy())
            .collect::<Vec<_>>()
            .join("\n");
        clipboard::copy_text(&window.clipboard(), &text);
        state.flash(&format!("Cesta zkopírována: {}", paths.len()));
    });

    // Tools and application.
    fs_action("find", &["<Alt>F7"], |window, state| {
        let weak_state = Rc::downgrade(state);
        let weak_window = window.downgrade();
        find::open(
            window,
            &state.active_panel().dir(),
            move |path| {
                if let Some(state) = weak_state.upgrade() {
                    let panel = state.active_panel();
                    if let Some(parent) = path.parent() {
                        panel.navigate_and_focus(parent, Some(&path));
                    }
                    panel.focus();
                }
            },
            move |path| {
                if let Some(window) = weak_window.upgrade() {
                    viewer::open(&window, &path);
                }
            },
        );
    });
    fs_action("duplicates", &["<Alt><Shift>F7"], begin_duplicates);
    action("terminal", &["<Control>t"], |window, state| {
        if state.active_panel().is_remote() {
            remote_terminal(window, state);
        } else {
            open_terminal(window, &state.active_panel().dir())
        }
    });

    // Remote servers.
    action("servers", &["<Control>k"], open_server_manager);
    action("disconnect", &[], disconnect_active);
    action("cloud-accounts", &["<Control><Shift>k"], open_cloud_manager);
    action("remote-log", &[], |window, _| show_remote_log(window));
    action("vault-lock", &[], |_, state| lock_vault(state));
    action("vault-change", &[], change_master);
    action("close", &["<Alt>F4", "<Control>q"], |window, _| window.close());
    action("shortcuts", &["F1"], |window, _| {
        dialogs::info(window, "Klávesové zkratky", SHORTCUTS)
    });
    action("update", &[], check_update);
    action("about", &[], |window, _| {
        let about = gtk::AboutDialog::builder()
            .transient_for(window)
            .modal(true)
            .program_name("Salamander RS")
            .logo_icon_name("salamander-rs")
            .version(env!("CARGO_PKG_VERSION"))
            .comments("Dvoupanelový správce souborů inspirovaný Open Salamanderem")
            .website("https://github.com/tondakrap-cmd/SalamanderRS")
            .license(concat!(
                "Salamander RS je svobodný software pod licencí GNU GPL verze 3 nebo novější, bez záruky:\n",
                "https://www.gnu.org/licenses/gpl-3.0.html\n\n",
                // The licenses want to be in every copy of the program.
                include_str!("../assets/licenses/rustyfiles.txt"),
                "\n",
                include_str!("../assets/licenses/craft-libs.txt")
            ))
            .wrap_license(true)
            .build();
        about.present();
    });
}

const SHORTCUTS: &str = "\
Panely
  Tab — přepnout panel          Ctrl+U — prohodit panely
  Enter — otevřít               Backspace, Ctrl+PgUp — nadřazený adresář
  Alt+←/→ — historie zpět/vpřed Alt+Home — domovská složka
  Alt+F1 / Alt+F2 — místa a svazky pro levý / pravý panel
  Ctrl+← / Ctrl+→ — otevřít adresář pod kurzorem v levém / pravém panelu
  Ctrl+L, Shift+F7 — upravit cestu
  Ctrl+1…0 — rychlá složka, Ctrl+Shift+1…0 — uložit rychlou složku; seznam je pod hvězdičkou
  psaní písmen — rychlé hledání (↑/↓ další shoda, Esc konec)
  Ctrl+F — filtr: ukáže jen jména se zadaným textem (Enter do seznamu, Esc zruší filtr)

Výběr
  Insert, mezerník — označit a posunout   Shift+↑/↓ — označovat
  Num + / Num − — vybrat / odznačit skupinu podle masky
  Num * — invertovat výběr   Ctrl+A / Ctrl+D — vše / nic
  Shift+F2 — porovnat adresáře (označí odlišné soubory)
  Shift+F3 — porovnat dva soubory: dva označené, nebo soubor pod kurzorem se stejnojmenným vedle
  Ctrl+S — synchronizovat složky v panelech (i se serverem), před spuštěním ukáže rozdíly

Soubory
  Ctrl+M — hromadně přejmenovat označené
  Ctrl+Z — vrátit poslední kopírování, přesun, přejmenování, smazání do koše, novou složku nebo soubor
  F2 přejmenovat, F3 zobrazit, F4 upravit, Shift+F4 nový soubor
  F5 kopírovat, F6 přesunout, F7 nová složka, Ctrl+Shift+F5 symlink
  F8, Delete — do koše; Shift+F8, Shift+Delete — trvale smazat; Soubor → Koš… — obnovit smazané
  Alt+Enter — vlastnosti; Ctrl+F2 — oprávnění, vlastník, časy
  Alt+Shift+Enter — spočítat obsazené místo
  Shift+Enter — otevřít v přidružené aplikaci

Myš
  Pravé tlačítko, Shift+F10 nebo klávesa Menu — nabídka pro soubor pod kurzorem nebo pro označené
  Tažení do druhého panelu nebo na složku — kopírovat, se Shiftem přesunout; vždy se nejdřív zeptá
  Ctrl+klik — označit

Archivy (zip, tar.gz/xz/zst/bz2, 7z, rar, iso, deb, …)
  Enter na archivu — procházet jako adresář, Backspace — zpět ven
  F5 z archivu — rozbalit vybrané; F5 do archivu — přidat; F8 v archivu — odstranit
  Alt+F5 — zabalit výběr, Alt+F9 — rozbalit vybrané archivy
  Ctrl+C / Ctrl+X / Ctrl+V — schránka (kompatibilní s jinými správci)
  Ctrl+Shift+C — zkopírovat cestu jako text

Zobrazení a nástroje
  Ctrl+H skryté soubory, Ctrl+R obnovit, Ctrl+F3…F6 řadit jméno/přípona/čas/velikost
  Ctrl+P náhled souboru pod kurzorem v druhém panelu: text, obrázek, PDF, Word, Excel,
    strom složky a archivu
    Tab do náhledu a zpět (šipky posouvají), Esc v náhledu ho zavře
    Ve stromu: →/← rozbalit / sbalit, + - * rozbalit, sbalit, rozbalit vše, Enter otevřít v panelu,
    psaní písmen — hledání složky i ve sbalených větvích (↑/↓ další shoda, Esc konec),
    Tab na soubory pod stromem; F3, F5, F8 a další pracují s tím, co je vybrané ve stromu
  Ctrl+G mapa velikostí v druhém panelu: větší soubor = větší plocha; sleduje kurzor v seznamu
    Tab do mapy a zpět, Esc v mapě ji zavře
    ←/→ větší / menší soused, ↓ dovnitř složky, ↑ ven, Enter otevřít, F8 smazat
  Alt+F7 hledat soubory, Alt+Shift+F7 hledat duplicity v označených složkách nebo v celém panelu
  Ctrl+B — ukázat operaci poslanou tlačítkem Na pozadí
  Ctrl+T terminál, Ctrl+, nastavení, Ctrl+Q / Alt+F4 konec

Vzdálené servery (SSH/SFTP)
  Ctrl+K — správce serverů a připojení; servery jsou i v Alt+F1/Alt+F2
  Ctrl+Shift+K — účty OneDrive a Google Drive; jsou i v Alt+F1/Alt+F2
  F5/F6 — stáhnout nebo nahrát (přesunout); F4 — upravit, uložení se nahraje zpět
  F2, F7, Shift+F4, F8 — přejmenovat, složka, soubor, smazat; Ctrl+F2 — oprávnění
  Ctrl+T — terminál se SSH v aktuálním adresáři; Vzdálené → Odpojit, Log, Trezor

Databáze MariaDB a MySQL (měnit je jde jen obnovou ze zálohy)
  Ctrl+K → Nová databáze… přidá server; servery jsou i v Alt+F1/Alt+F2
  Enter — otevřít databázi; Enter nebo F3 na tabulce — prvních 1000 řádků; Alt+Enter — vlastnosti
  Alt+Shift+Enter — postupně zjistit velikost, změnu a počet řádků označených nebo všech databází
  F5 do složky v druhém panelu — záloha do SQL nebo CSV: databáze = složka, tabulka = soubor
  F5 ze složky zálohy do panelu se serverem — obnova celé databáze, i na jiný server
  V tabulce: šipky, Home/End, Ctrl+Home/End — pohyb, Enter — celá hodnota, Ctrl+F hledat,
    F — filtr řádků, F3 / Shift+F3 další / předchozí, Ctrl+C / Ctrl+Shift+C kopírovat buňku / řádek

Prohlížeč (F3)
  Ctrl+F / F7 hledat, F3 / Shift+F3 další / předchozí, H text/hex, W zalamování,
  E / Shift+E další / předchozí kódování, Esc zavřít
  PDF: PgUp/PgDn a mezerník posouvat, ←/→ předchozí / další strana, Home/End první / poslední,
    +/- (Ctrl+kolečko) velikost, 0 na šířku okna, H hex

Porovnání souborů (Shift+F3)
  Alt+↓ / Alt+↑ nebo F3 / Shift+F3 — další / předchozí rozdíl, Esc zavřít";

const ARCHIVE_UNSUPPORTED: &str =
    "V archivu tato operace není podporována. Archiv lze procházet, rozbalovat (F5), \
     doplňovat (F5 z druhého panelu) a mazat z něj (F8).";

/// `(archive, inner path, is directory)` of the cursor entry inside an archive panel.
fn archive_cursor(panel: &Panel) -> Option<(PathBuf, PathBuf, bool)> {
    let (archive, _) = panel.archive()?;
    let entry = panel.cursor_entry()?;
    let (path, is_dir) = entry.with_entry(|item| (item.path.clone(), item.is_dir_like()));
    let inner = path.strip_prefix(&archive).ok()?.to_path_buf();
    Some((archive, inner, is_dir))
}

/// Extracts one archive member to a private temporary directory in the background.
fn with_extracted(
    window: &gtk::ApplicationWindow,
    archive: PathBuf,
    inner: PathBuf,
    then: impl FnOnce(&gtk::ApplicationWindow, PathBuf) + 'static,
) {
    let text = format!("Rozbaluji {}…", wait::name(&inner));
    wait::then(window, text, move || archive::extract_to_temp(&archive, &inner), |window, result| match result {
        Ok(path) => then(window, path),
        Err(error) => show_error(window, &format!("Nelze rozbalit: {error}")),
    });
}

type JobFn = dyn FnOnce(&AtomicBool, &mut dyn FnMut(&Path)) -> archive::JobResult + Send;

/// Runs a long archive job in a worker thread with a cancellable progress window, then
/// refreshes both panels and reports errors.
fn run_job(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    title: &str,
    clear_marks: Option<Panel>,
    work: Box<JobFn>,
) {
    start_job(window, state, title, clear_marks, work, true);
}

/// Like [`run_job`], but the work cannot go to the background: what the user would start
/// meanwhile could collide with it.
fn run_exclusive_job(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    title: &str,
    clear_marks: Option<Panel>,
    work: Box<JobFn>,
) {
    start_job(window, state, title, clear_marks, work, false);
}

fn start_job(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    title: &str,
    clear_marks: Option<Panel>,
    work: Box<JobFn>,
    can_hide: bool,
) {
    if !try_begin_busy(state) {
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let progress_cancel = Arc::clone(&cancel);
    let progress = dialogs::Progress::new(window, title, move || {
        progress_cancel.store(true, Ordering::Relaxed)
    });
    let job_cancel = Arc::clone(&cancel);
    let job = Job::new(window, state, &progress.window, title, clear_marks, move || {
        job_cancel.store(true, Ordering::Relaxed)
    });
    if can_hide {
        let hidden = Rc::downgrade(&job);
        progress.add_background(&job.button(), move || hidden.upgrade().is_some_and(|job| job.hide_again()));
    }
    let (sender, receiver) = async_channel::unbounded::<Result<archive::JobResult, PathBuf>>();
    std::thread::spawn(move || {
        let mut last = std::time::Instant::now();
        let progress_sender = sender.clone();
        let mut report = |path: &Path| {
            if last.elapsed() >= Duration::from_millis(100) {
                last = std::time::Instant::now();
                let _ = progress_sender.send_blocking(Err(path.to_path_buf()));
            }
        };
        let result = work(&cancel, &mut report);
        let _ = sender.send_blocking(Ok(result));
    });
    let weak_state = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        while let Ok(message) = receiver.recv().await {
            match message {
                Err(path) => {
                    let text = path.to_string_lossy();
                    progress.update(&text);
                    job.report(None, &text);
                }
                Ok(result) => {
                    progress.finish();
                    if let Some(state) = weak_state.upgrade() {
                        state.flash(&format!(
                            "Hotovo, položek: {}{}",
                            result.done,
                            if result.cancelled { " (přerušeno)" } else { "" }
                        ));
                    }
                    job.finish(result.errors);
                    break;
                }
            }
        }
    });
}

fn absolute_in(base: &Path, typed: &str) -> PathBuf {
    let path = PathBuf::from(typed);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn begin_extract(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    archive: PathBuf,
    base: PathBuf,
) {
    let source_panel = state.active_panel().clone();
    let items = source_panel.archive_selection();
    let used_marks = source_panel.with_used_marks();
    if items.is_empty() {
        return;
    }
    let dest = state.other_panel().dir();
    let base_dest = dest.clone();
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    archive_ui::unpack_dialog(
        window,
        "Rozbalit z archivu",
        &format!("Rozbalit {} z {} do:", count_items(items.len()), archive.to_string_lossy()),
        &dest,
        false,
        "_Rozbalit",
        move |options| {
            let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
                return;
            };
            let dest = absolute_in(&base_dest, &options.dest.to_string_lossy());
            run_job(
                &window,
                &state,
                "Rozbaluji",
                used_marks,
                Box::new(move |cancel, progress| {
                    if let Err(error) = fs::create_dir_all(&dest) {
                        let mut result = archive::JobResult::default();
                        result.errors.push(crate::model::OpError {
                            source: dest,
                            target: None,
                            error: error.to_string(),
                        });
                        return result;
                    }
                    archive::extract(
                        &archive::ExtractRequest {
                            archive: &archive,
                            items: &items,
                            base: &base,
                            dest: &dest,
                            overwrite: options.overwrite,
                        },
                        cancel,
                        progress,
                    )
                }),
            );
        },
    );
}

fn begin_add_to_archive(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    archive: PathBuf,
    inner: PathBuf,
) {
    let source_panel = state.active_panel().clone();
    let sources = source_panel.selected_or_cursor();
    let used_marks = source_panel.with_used_marks();
    if sources.is_empty() {
        return;
    }
    let weak_state = Rc::downgrade(state);
    let (read_archive, read_sources, read_inner) = (archive.clone(), sources.clone(), inner.clone());
    // Number of the items that replace others in the archive.
    let examine = move || {
        let index = archive::index(&read_archive).map_err(|error| format!("Nelze číst archiv: {error}"))?;
        if !index.is_writable() {
            return Err(format!("Do archivu formátu {} nelze zapisovat", index.format));
        }
        let names = read_sources.iter().filter_map(|source| source.file_name());
        Ok(names.filter(|name| index.contains(&read_inner.join(name))).count())
    };
    let text = format!("Čtu archiv {}…", wait::name(&archive));
    wait::then(window, text, examine, move |window, replaced| {
        let replaced = match replaced {
            Ok(replaced) => replaced,
            Err(error) => return show_error(window, &error),
        };
        let mut message = format!(
            "Přidat {} do {}?",
            count_items(sources.len()),
            crate::panel::Location::Archive {
                archive: archive.clone(),
                inner: inner.clone(),
            }
            .display()
            .to_string_lossy()
        );
        if replaced > 0 {
            message.push_str(&format!("\n{replaced} stejnojmenných položek v archivu bude nahrazeno."));
        }
        let weak_window = window.downgrade();
        dialogs::confirm(window, "Přidat do archivu", &message, "Přidat", move || {
            let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
                return;
            };
            run_exclusive_job(
                &window,
                &state,
                "Přidávám do archivu",
                used_marks,
                Box::new(move |cancel, progress| {
                    archive::modify(&archive, &[], &sources, &inner, cancel, progress)
                }),
            );
        });
    });
}

fn begin_archive_delete(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, archive: PathBuf) {
    let items = state.active_panel().archive_selection();
    if items.is_empty() {
        return;
    }
    let weak_state = Rc::downgrade(state);
    let read_archive = archive.clone();
    let writable = move || archive::index(&read_archive).is_ok_and(|index| index.is_writable());
    let text = format!("Čtu archiv {}…", wait::name(&archive));
    wait::then(window, text, writable, move |window, writable| {
        if !writable {
            show_error(window, "Tento formát archivu je jen pro čtení");
            return;
        }
        let weak_window = window.downgrade();
        dialogs::confirm(
            window,
            "Odstranit z archivu",
            &format!(
                "Odstranit {} z archivu {}? Tuto akci nelze vrátit.",
                count_items(items.len()),
                archive.to_string_lossy()
            ),
            "Odstranit",
            move || {
                let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
                    return;
                };
                run_exclusive_job(
                    &window,
                    &state,
                    "Odstraňuji z archivu",
                    None,
                    Box::new(move |cancel, progress| {
                        archive::modify(&archive, &items, &[], Path::new(""), cancel, progress)
                    }),
                );
            },
        );
    });
}

fn begin_pack(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    if state.busy.get() {
        return;
    }
    let source_panel = state.active_panel().clone();
    let sources = source_panel.selected_or_cursor();
    let used_marks = source_panel.with_used_marks();
    if sources.is_empty() {
        return;
    }
    let dest_dir = if state.other_panel().archive().is_none() {
        state.other_panel().dir()
    } else {
        source_panel.dir()
    };
    let default_name = if sources.len() == 1 {
        let name = sources[0]
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        archive_ui::strip_archive_extension(&name).to_owned()
    } else {
        source_panel
            .dir()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "archiv".to_owned())
    };
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    archive_ui::pack_dialog(window, sources.len(), &dest_dir, &default_name, move |target, format| {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
            return;
        };
        let target = absolute_in(&source_panel.dir(), &target.to_string_lossy());
        run_job(
            &window,
            &state,
            &format!("Balím do {}", format.label()),
            used_marks,
            Box::new(move |cancel, progress| {
                if target.exists() {
                    let mut result = archive::JobResult::default();
                    result.errors.push(crate::model::OpError {
                        source: target,
                        target: None,
                        error: "soubor již existuje".to_owned(),
                    });
                    return result;
                }
                archive::create(&target, format, &sources, cancel, progress)
            }),
        );
    });
}

fn begin_unpack(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    if state.busy.get() {
        return;
    }
    if let Some(message) = unsupported(state.active_panel()) {
        show_error(window, message);
        return;
    }
    if state.active_panel().archive().is_some() {
        // Inside an archive Alt+F9 extracts the selection, like F5.
        begin_copy_move(window, state, OpKind::Copy);
        return;
    }
    let archives: Vec<PathBuf> = state
        .active_panel()
        .selected_entries()
        .iter()
        .filter(|entry| !entry.with_entry(|item| item.is_dir_like()))
        .map(|entry| entry.with_entry(|item| item.path.clone()))
        .filter(|path| archive::looks_like_archive(path))
        .collect();
    if archives.is_empty() {
        show_error(window, "Vyberte archivy k rozbalení (zip, tar.gz, 7z, …)");
        return;
    }
    let dest = if state.other_panel().archive().is_none() {
        state.other_panel().dir()
    } else {
        state.active_panel().dir()
    };
    let base_dest = dest.clone();
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    archive_ui::unpack_dialog(
        window,
        "Rozbalit archivy",
        &format!("Rozbalit {} archivů do:", archives.len()),
        &dest,
        true,
        "_Rozbalit",
        move |options| {
            let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
                return;
            };
            let dest = absolute_in(&base_dest, &options.dest.to_string_lossy());
            run_job(
                &window,
                &state,
                "Rozbaluji archivy",
                None,
                Box::new(move |cancel, progress| {
                    let mut total = archive::JobResult::default();
                    for source in &archives {
                        let target = if options.subfolder {
                            let name = source
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            dest.join(archive_ui::strip_archive_extension(&name))
                        } else {
                            dest.clone()
                        };
                        if let Err(error) = fs::create_dir_all(&target) {
                            total.errors.push(crate::model::OpError {
                                source: target,
                                target: None,
                                error: error.to_string(),
                            });
                            continue;
                        }
                        let result = archive::extract(
                            &archive::ExtractRequest {
                                archive: source,
                                items: &[],
                                base: Path::new(""),
                                dest: &target,
                                overwrite: options.overwrite,
                            },
                            cancel,
                            progress,
                        );
                        total.done += result.done;
                        total.errors.extend(result.errors);
                        if result.cancelled {
                            total.cancelled = true;
                            break;
                        }
                    }
                    total
                }),
            );
        },
    );
}

fn show_archive_info(window: &gtk::ApplicationWindow, panel: &Panel) {
    let (Some((archive, inner, _)), Some(entry)) = (archive_cursor(panel), panel.cursor_entry()) else {
        return;
    };
    let read_archive = archive.clone();
    let format = move || archive::index(&read_archive).map(|index| index.format.clone()).unwrap_or_default();
    let text = format!("Čtu archiv {}…", wait::name(&archive));
    wait::then(window, text, format, move |window, format| {
        let size = entry.display_size();
        let text = entry.with_entry(|item| {
            let mut text = format!(
                "Název: {}\nCesta v archivu: {}\nArchiv: {}\nFormát: {format}\nVelikost: {size}\n\
                 Změněno: {}\nOprávnění: {}\nVlastník: {}:{}",
                item.name.to_string_lossy(),
                inner.to_string_lossy(),
                archive.to_string_lossy(),
                crate::model::format_time(item.modified, "%Y-%m-%d %H:%M:%S"),
                item.mode_text(),
                item.owner,
                item.group
            );
            if let Some(target) = &item.link_target {
                text.push_str(&format!("\nCíl odkazu: {}", target.to_string_lossy()));
            }
            text
        });
        dialogs::info(window, "Vlastnosti položky archivu", &text);
    });
}

fn try_begin_busy(state: &WindowState) -> bool {
    if state.busy.get() {
        false
    } else {
        state.busy.set(true);
        true
    }
}

fn open_in_panel(state: &Rc<WindowState>, target: WhichPanel) {
    let active = state.active_panel();
    let path = active
        .cursor_entry()
        .filter(|entry| entry.with_entry(|item| item.is_dir_like()))
        .map(|entry| entry.with_entry(|item| item.path.clone()))
        .unwrap_or_else(|| active.location().display());
    // A directory opened in the other panel is to be seen.
    if state.active.get() != target {
        uncover_other(state);
    }
    state.panel(target).navigate(&path);
}

fn open_places(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, which: WhichPanel) {
    let panel = state.panel(which).clone();
    let title = match which {
        WhichPanel::Left => "Levý panel — přejít na",
        WhichPanel::Right => "Pravý panel — přejít na",
    };
    refresh_hotpaths(state);
    let hotpaths = state.config.borrow().hotpaths.clone();
    let weak_state = Rc::downgrade(state);
    let server_state = Rc::downgrade(state);
    let server_window = window.downgrade();
    let (cloud_state, cloud_window) = (Rc::downgrade(state), window.downgrade());
    let servers = crate::remote::servers::load(&crate::remote::servers::default_path());
    places::open(
        window,
        title,
        &hotpaths,
        &panel.history(),
        servers,
        crate::drive::stored_accounts(&crate::cloud_drives::accounts_path()),
        move |path| {
            panel.navigate(&path);
            if let Some(state) = weak_state.upgrade() {
                set_active_panel(&state, which);
            }
            panel.focus();
        },
        move |server| {
            if let (Some(state), Some(window)) = (server_state.upgrade(), server_window.upgrade()) {
                connect_server(&window, &state, server, which);
            }
        },
        move |account| {
            if let (Some(state), Some(window)) = (cloud_state.upgrade(), cloud_window.upgrade()) {
                open_account(&window, &state, account.kind, &account.name, which);
            }
        },
    );
}

fn begin_mark_group(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, mark: bool) {
    let initial = state.last_mask.borrow().clone();
    let weak_state = Rc::downgrade(state);
    let (title, button) = if mark {
        ("Vybrat skupinu", "Vybrat")
    } else {
        ("Odznačit skupinu", "Odznačit")
    };
    dialogs::prompt_with_check(
        window,
        title,
        "Maska (např. *.txt;*.md, vyloučení za |):",
        &initial,
        "Včetně _adresářů",
        false,
        button,
        move |mask, include_dirs| {
            if let Some(state) = weak_state.upgrade() {
                state
                    .active_panel()
                    .mark_matching(&Mask::parse(&mask), include_dirs, mark);
                *state.last_mask.borrow_mut() = mask;
            }
        },
    );
}

fn compare_directories(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let (left, right) = compare_listings(&state.left.compare_items(), &state.right.compare_items());
    state.left.mark_names(&left);
    state.right.mark_names(&right);
    if left.is_empty() && right.is_empty() {
        dialogs::info(window, "Porovnat adresáře", "Soubory v obou adresářích jsou shodné (podle jména, velikosti a času).");
    } else {
        state.flash(&format!(
            "Odlišné soubory označeny: vlevo {}, vpravo {}",
            left.len(),
            right.len()
        ));
    }
}

/// Two marked files, or the one under the cursor with the file of the same name in the other
/// panel, or with the one under the cursor there.
fn compare_files(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let on_disk = |panel: &Panel| !panel.is_remote() && panel.archive().is_none();
    let (active, other) = (state.active_panel(), state.other_panel());
    let selected = active.selected_or_cursor();
    let pair = match &selected[..] {
        [first, second] => Some((first.clone(), second.clone())),
        [one] if on_disk(other) => {
            let same_name = one.file_name().map(|name| other.dir().join(name)).filter(|path| path.is_file() && path != one);
            let found = same_name.or_else(|| match &other.selected_or_cursor()[..] {
                [found] if found != one => Some(found.clone()),
                _ => None,
            });
            // The left file belongs to the left side.
            found.map(|found| if state.active.get() == WhichPanel::Left { (one.clone(), found) } else { (found, one.clone()) })
        }
        _ => None,
    };
    if !on_disk(active) || selected.len() == 1 && !on_disk(other) {
        return show_error(window, "Porovnat lze jen soubory v počítači. Ze serveru, cloudu nebo archivu je nejprve zkopírujte.");
    }
    match pair {
        Some((left, right)) => compare_ui::open(window, left, right),
        None => show_error(window, "Označte dva soubory, nebo dejte kurzor na soubor, který je i v druhém panelu."),
    }
}

fn calculate_size(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let entries = state.active_panel().selected_entries();
    if entries.is_empty() {
        return;
    }
    let weak_window = window.downgrade();
    state.active_panel().calculate_sizes(entries, move |total| {
        if let Some(window) = weak_window.upgrade() {
            let mut text = format!(
                "Obsazené místo: {} ({} B)\nSouborů: {}\nAdresářů: {}",
                format_bytes(total.bytes),
                format_bytes_exact(total.bytes),
                total.files,
                total.dirs
            );
            if total.errors > 0 {
                text.push_str(&format!("\nNečitelných položek: {}", total.errors));
            }
            dialogs::info(&window, "Obsazené místo", &text);
        }
    });
}

fn open_properties(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, page: props::Page) {
    if state.busy.get() {
        return;
    }
    let paths = state.active_panel().selected_or_cursor();
    if paths.is_empty() {
        return;
    }
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    props::open(window, paths, page, move |paths, change| {
        if let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) {
            run_attr_change(&window, &state, paths, change);
        }
    });
}

fn run_attr_change(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    paths: Vec<PathBuf>,
    change: AttrChange,
) {
    if !try_begin_busy(state) {
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let progress_cancel = Arc::clone(&cancel);
    let progress = Rc::new(dialogs::Progress::new(
        window,
        &format!("Měním atributy ({})", props::describe_change(&change)),
        move || progress_cancel.store(true, Ordering::Relaxed),
    ));
    let (sender, receiver) = async_channel::unbounded::<Result<attrs::AttrResult, (PathBuf, u64)>>();
    std::thread::spawn(move || {
        let mut last = std::time::Instant::now();
        let progress_sender = sender.clone();
        let result = attrs::apply(&paths, &change, &cancel, |path, count| {
            if last.elapsed() >= Duration::from_millis(100) {
                last = std::time::Instant::now();
                let _ = progress_sender.send_blocking(Err((path.to_path_buf(), count)));
            }
        });
        let _ = sender.send_blocking(Ok(result));
    });

    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    glib::spawn_future_local(async move {
        while let Ok(message) = receiver.recv().await {
            match message {
                Err((path, count)) => {
                    progress.update(&format!("{count} — {}", path.to_string_lossy()));
                }
                Ok(result) => {
                    progress.finish();
                    if let Some(state) = weak_state.upgrade() {
                        state.busy.set(false);
                        state.left.reload();
                        state.right.reload();
                        let mut text = format!("Změněno položek: {}", result.changed);
                        if result.cancelled {
                            text.push_str(" (přerušeno)");
                        }
                        state.flash(&text);
                    }
                    if let Some(window) = weak_window.upgrade() {
                        dialogs::show_errors(&window, &result.errors);
                    }
                    break;
                }
            }
        }
    });
}

fn clipboard_copy(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, cut: bool) {
    let paths = state.active_panel().selected_or_cursor();
    if paths.is_empty() {
        return;
    }
    if let Err(error) = clipboard::copy_files(&window.clipboard(), &paths, cut) {
        state.flash(&error);
        return;
    }
    state.flash(&format!(
        "{} do schránky: {}",
        if cut { "Vyjmuto" } else { "Zkopírováno" },
        count(paths.len(), "položka", "položky", "položek")
    ));
}

fn clipboard_paste(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    if state.busy.get() {
        return;
    }
    let clip = window.clipboard();
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    glib::spawn_future_local(async move {
        let result = clipboard::paste_files(&clip).await;
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
            return;
        };
        match result {
            Ok(pasted) if !pasted.paths.is_empty() => {
                if !try_begin_busy(&state) {
                    return;
                }
                let panel = state.active_panel().clone();
                if pasted.cut {
                    // A cut can only be pasted once.
                    clipboard::clear(&clip);
                }
                run_copy_move(
                    &window,
                    &state,
                    None,
                    Op {
                        kind: if pasted.cut { OpKind::Move } else { OpKind::Copy },
                        sources: pasted.paths,
                        dest_dir: panel.dir(),
                    },
                );
            }
            Ok(_) => {}
            Err(error) => state.flash(&error),
        }
    });
}

fn begin_rename(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    if state.busy.get() {
        return;
    }
    let panel = state.active_panel().clone();
    let Some(old_path) = panel.cursor_path() else {
        return;
    };
    let initial = old_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    dialogs::prompt(
        window,
        "Přejmenovat",
        "Nové jméno:",
        &initial,
        "Přejmenovat",
        move |name| {
            let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
                return;
            };
            if let Err(message) = validate_name(&name) {
                show_error(&window, &message);
                return;
            }
            let Some(parent) = old_path.parent() else {
                show_error(&window, "Přejmenovávaná položka nemá nadřazený adresář");
                return;
            };
            let new_path = parent.join(name);
            if new_path == old_path {
                return;
            }
            // On case-insensitive filesystems (FAT, exFAT, NTFS) a case-only rename finds the
            // "target" already existing as the very same inode; that is allowed. Any other
            // existing target is refused so rename never silently replaces a file.
            let worker_new = new_path.clone();
            let history = state.history.clone();
            run_path_mutation(
                &window,
                &state,
                panel,
                new_path,
                PathChange::Rename,
                move || {
                    if !crate::portable::same_file(&old_path, &worker_new) {
                        ensure_free(&worker_new)?;
                    }
                    let since = overwritten::now();
                    fs::rename(&old_path, &worker_new)
                        .map_err(|error| format!("Přejmenování selhalo {}: {error}", worker_new.to_string_lossy()))?;
                    history.add(Done::renamed(BatchRename { server: None, pairs: vec![(old_path, worker_new)] }, since));
                    Ok(())
                },
                |_| {},
            );
        },
    );
}

/// Renames all marked files (or the one under the cursor) by a mask, locally or on a server.
fn begin_batch_rename(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    if state.busy.get() {
        return;
    }
    let panel = state.active_panel().clone();
    let used_marks = panel.with_used_marks();
    let sources: Vec<_> = panel
        .selected_entries()
        .iter()
        .map(|entry| {
            entry.with_entry(|item| rename::Source {
                path: item.path.clone(),
                is_dir: item.is_dir_like(),
                modified: item.modified,
            })
        })
        .collect();
    let Some(dir) = sources.first().and_then(|source| source.path.parent()).map(Path::to_path_buf) else {
        state.flash("Označte soubory k přejmenování");
        return;
    };
    let server = match panel.remote() {
        Some((id, _)) => match crate::remote::conn::get(&id) {
            Some(connection) => Some(connection.server.clone()),
            None => return show_error(window, "Server už není připojen; připojte se znovu (Ctrl+K)"),
        },
        None => None,
    };
    let remote = server.is_some();

    let text = format!("Čtu složku {}…", wait::name(&dir));
    let read_names = move || match crate::remote::split_virtual(&dir).filter(|_| remote) {
        Some((id, path)) => crate::remote::conn::get(&id)
            .ok_or_else(|| "server není připojen".to_owned())
            .and_then(|connection| connection.browse(|sftp| sftp.read_dir(&path)))
            .map(|entries| entries.into_iter().map(|entry| entry.name).collect()),
        None => fs::read_dir(&dir)
            .and_then(|entries| entries.map(|entry| entry.map(|entry| entry.file_name())).collect())
            .map_err(|error| error.to_string()),
    };
    let weak_state = Rc::downgrade(state);
    wait::then(window, text, read_names, move |window, names| {
        let names = match names {
            Ok(names) => names,
            Err(error) => return show_error(window, &format!("Nelze přečíst složku: {error}")),
        };
        let parent = window.clone();
        rename_ui::open(window, sources, names, remote, move |pairs| {
            if let Some(state) = weak_state.upgrade() {
                if let [(_, renamed)] = pairs.as_slice() {
                    panel.await_in_tree(renamed);
                }
                run_batch_rename(&parent, &state, used_marks, "Přejmenovávám", BatchRename { server, pairs }, None);
            }
        });
    });
}

fn run_batch_rename(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    clear_marks: Option<Panel>,
    title: &str,
    batch: BatchRename,
    undone: Option<Moment>,
) {
    let history = state.history.clone();
    run_exclusive_job(
        window,
        state,
        title,
        clear_marks,
        Box::new(move |cancel, progress| rename_batch(batch, undone, &history, cancel, progress)),
    );
}

/// The work of [`run_batch_rename`]; `undone` is when the renaming that it returns began.
fn rename_batch(
    batch: BatchRename,
    undone: Option<Moment>,
    history: &History,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> archive::JobResult {
    let connection = batch.server.as_ref().map(|server| match crate::remote::conn::get(&server.id) {
        Some(connection) if connection.server.same_target(server) => Ok(connection),
        // The same path can be there as well.
        Some(_) => Err("připojen je už jiný server".to_owned()),
        None => Err("server není připojen".to_owned()),
    });
    let since = undone.unwrap_or_else(overwritten::now);
    let renamed = rename::execute(&batch.pairs, connection.is_some(), cancel, progress, &mut |from, to| match &connection {
        None => rename::rename_local(from, to),
        Some(Err(error)) => Err(error.clone()),
        Some(Ok(connection)) => {
            let remote = |path| crate::remote::split_virtual(path).map(|(_, path)| path).ok_or("neplatná cesta");
            crate::remote::transfer::rename(connection, &remote(from)?, &remote(to)?)
        }
    });
    let result = archive::JobResult {
        done: renamed.done.len() as u64,
        errors: renamed.errors,
        cancelled: renamed.cancelled,
        ..Default::default()
    };
    // What an interrupted undo did not return can be tried again.
    let pairs = if undone.is_some() {
        let back = |(from, to): (PathBuf, PathBuf)| (to, from);
        batch.pairs.into_iter().filter(|pair| !renamed.done.contains(pair)).map(back).collect()
    } else {
        renamed.done
    };
    history.add(Done::renamed(BatchRename { server: batch.server, pairs }, since));
    result
}

/// Synchronizes the directories shown in the two panels.
fn begin_sync(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    if state.busy.get() {
        return;
    }
    let place = |panel: &Panel| {
        if panel.archive().is_some() {
            Err("Synchronizovat lze jen složky, ne archivy.".to_owned())
        } else if panel.cloud().is_some() {
            Err("Synchronizace s cloudem zatím není podporována.".to_owned())
        } else if panel.sql().is_some() {
            Err("Databáze synchronizovat nejde; F5 je zálohuje do složky a z ní obnoví.".to_owned())
        } else if let Some((id, path)) = panel.remote() {
            let connection = crate::remote::conn::get(&id).ok_or("Server už není připojen; připojte se znovu (Ctrl+K)")?;
            Ok(sync::Place::Remote { connection, path })
        } else {
            Ok(sync::Place::Local(panel.dir()))
        }
    };
    let (left, right) = match place(&state.left).and_then(|left| Ok((left, place(&state.right)?))) {
        Ok(places) => places,
        Err(error) => return show_error(window, &error),
    };
    let weak_state = Rc::downgrade(state);
    let (check_left, check_right) = (left.clone(), right.clone());
    let check = move || sync::check(&check_left, &check_right);
    wait::then(window, "Kontroluji složky…".to_owned(), check, move |window, checked| {
        if let Err(error) = checked {
            return show_error(window, &error);
        }
        let weak_window = window.downgrade();
        let (job_left, job_right) = (left.clone(), right.clone());
        sync_ui::open(window, left, right, move |items| {
            let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
            run_job(
                &window,
                &state,
                "Synchronizuji",
                None,
                Box::new(move |cancel, progress| sync::execute(&job_left, &job_right, &items, cancel, progress)),
            );
        });
    });
}

fn begin_mkdir(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    begin_create(window, state, false);
}

fn begin_new_file(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    begin_create(window, state, true);
}

fn begin_create(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, file: bool) {
    if state.busy.get() {
        return;
    }
    let panel = state.active_panel().clone();
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    let (title, label, button) = if file {
        ("Nový soubor", "Jméno souboru:", "Vytvořit a upravit")
    } else {
        ("Nová složka", "Jméno složky (lze i a/b/c):", "Vytvořit")
    };
    dialogs::prompt(window, title, label, "", button, move |name| {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
            return;
        };
        // Nested folders like Salamander: "a/b/c" creates the whole chain.
        let valid = if file {
            validate_name(&name)
        } else {
            name.split(NAME_SEPARATORS)
                .filter(|part| !part.is_empty())
                .try_for_each(validate_name)
                .and_then(|()| {
                    if name.trim_matches(NAME_SEPARATORS).is_empty() {
                        Err("Jméno nesmí být prázdné".to_owned())
                    } else {
                        Ok(())
                    }
                })
        };
        if let Err(message) = valid {
            show_error(&window, &message);
            return;
        }
        let new_path = panel.dir().join(name.trim_matches(NAME_SEPARATORS));
        let worker_path = new_path.clone();
        let history = state.history.clone();
        if file {
            // The editor opens only after the file really exists.
            let edited = new_path.clone();
            run_path_mutation(
                &window,
                &state,
                panel,
                new_path,
                PathChange::NewFile,
                move || {
                    ensure_free(&worker_path)?;
                    let created = fs::OpenOptions::new().write(true).create_new(true).open(&worker_path);
                    created.map_err(|error| format!("Vytvoření souboru selhalo {}: {error}", worker_path.to_string_lossy()))?;
                    history.add(Done::Created(vec![worker_path]));
                    Ok(())
                },
                move |window| edit_file(window, &edited),
            );
            return;
        }
        // Focus the first created component in the current directory.
        let focus = panel
            .dir()
            .join(Path::new(name.trim_matches(NAME_SEPARATORS)).components().next().map_or_else(
                || PathBuf::from(&name),
                |component| PathBuf::from(component.as_os_str()),
            ));
        run_path_mutation(
            &window,
            &state,
            panel,
            focus,
            PathChange::NewDir,
            move || {
                ensure_free(&worker_path)?;
                let created = worker_path.ancestors().take_while(|path| !path.exists()).map(Path::to_path_buf).collect();
                fs::create_dir_all(&worker_path)
                    .map_err(|error| format!("Vytvoření složky selhalo {}: {error}", worker_path.to_string_lossy()))?;
                history.add(Done::Created(created));
                Ok(())
            },
            |_| {},
        );
    });
}

fn begin_symlink(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    if state.busy.get() {
        return;
    }
    let sources = state.active_panel().selected_or_cursor();
    if sources.is_empty() {
        return;
    }
    let dest_dir = state.other_panel().dir();
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    let create = move |links: Vec<(PathBuf, PathBuf)>| {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
            return;
        };
        let work = move || {
            let mut errors = Vec::new();
            for (target, link) in links {
                if let Err(error) = crate::portable::symlink(&target, &link) {
                    errors.push(crate::model::OpError {
                        source: target,
                        target: Some(link),
                        error: error.to_string(),
                    });
                }
            }
            errors
        };
        run_quietly(&window, &state, "Vytvářím symbolické odkazy…", work, |window, state, errors| {
            state.left.reload();
            state.right.reload();
            dialogs::show_errors(window, &errors);
        });
    };
    if sources.len() == 1 {
        let source = sources[0].clone();
        let initial = dest_dir.join(source.file_name().unwrap_or_default());
        dialogs::prompt(
            window,
            "Vytvořit symbolický odkaz",
            &format!("Odkaz na {} vytvořit jako:", source.to_string_lossy()),
            &initial.to_string_lossy(),
            "Vytvořit",
            move |link| create(vec![(source, PathBuf::from(link))]),
        );
    } else {
        let count = sources.len();
        dialogs::confirm(
            window,
            "Vytvořit symbolické odkazy",
            &format!(
                "Vytvořit {count} symbolických odkazů v {}?",
                dest_dir.to_string_lossy()
            ),
            "Vytvořit",
            move || {
                create(
                    sources
                        .into_iter()
                        .map(|source| {
                            let link = dest_dir.join(source.file_name().unwrap_or_default());
                            (source, link)
                        })
                        .collect(),
                )
            },
        );
    }
}

/// Separators of nested folders typed into "New folder".
const NAME_SEPARATORS: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };

fn validate_name(name: &str) -> Result<(), String> {
    if cfg!(windows) && !crate::portable::is_valid_name(name) {
        return Err("Jméno nesmí být prázdné, obsahovat znaky < > : \" / \\ | ? *, končit tečkou \
                    nebo mezerou ani být jménem zařízení (NUL, COM1, …)"
            .to_owned());
    }
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        Err("Jméno nesmí být prázdné, . ani .. a nesmí obsahovat / nebo NUL".to_owned())
    } else {
        Ok(())
    }
}

/// Refuses an existing target, so that nothing is silently replaced (blocking).
fn ensure_free(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(format!("Cíl {} již existuje", path.to_string_lossy())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Nelze ověřit cíl {}: {error}", path.to_string_lossy())),
    }
}

/// Runs a change of files without progress in a thread; a message with an animation appears
/// when it takes long. The change cannot be stopped halfway, so closing the message only hides
/// it. No other operation may start until it ends.
fn run_quietly<T: Send + 'static>(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    text: &str,
    work: impl FnOnce() -> T + Send + 'static,
    then: impl FnOnce(&gtk::ApplicationWindow, &Rc<WindowState>, T) + 'static,
) {
    if !try_begin_busy(state) {
        return;
    }
    let weak_state = Rc::downgrade(state);
    let window = window.clone();
    let text = text.to_owned();
    glib::spawn_future_local(async move {
        let result = wait::run(&window, text, Dismiss::Hide, work).await;
        let Some(state) = weak_state.upgrade() else { return };
        state.busy.set(false);
        if let Some(result) = result {
            then(&window, &state, result);
        }
    });
}

#[derive(Clone, Copy)]
enum PathChange {
    Rename,
    NewFile,
    NewDir,
}

impl PathChange {
    fn verb(self) -> &'static str {
        match self {
            PathChange::Rename => "Přejmenovávám",
            PathChange::NewFile => "Vytvářím soubor",
            PathChange::NewDir => "Vytvářím složku",
        }
    }

    /// Shows the changed path in the panel. A failure changes nothing there: without the filter
    /// the marks it hides would become a part of the next operation.
    fn finish(self, panel: &Panel, new_path: &Path, result: &Result<(), String>) {
        if result.is_err() {
            return;
        }
        match self {
            // A filter stays for renaming one file after another.
            PathChange::Rename => panel.reload_and_focus(new_path),
            PathChange::NewFile | PathChange::NewDir => panel.reload_and_show(new_path),
        }
    }
}

/// Changes one path and places the cursor of the panel on `new_path`.
fn run_path_mutation(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    panel: Panel,
    new_path: PathBuf,
    change: PathChange,
    operation: impl FnOnce() -> Result<(), String> + Send + 'static,
    then: impl FnOnce(&gtk::ApplicationWindow) + 'static,
) {
    let text = format!("{} {}…", change.verb(), wait::name(&new_path));
    run_quietly(window, state, &text, operation, move |window, _, result| {
        change.finish(&panel, &new_path, &result);
        match result {
            Ok(()) => then(window),
            Err(error) => show_error(window, &error),
        }
    });
}

fn begin_removal(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, permanent: bool) {
    if state.busy.get() {
        return;
    }
    if state.active_panel().is_remote() {
        begin_remote_delete(window, state);
        return;
    }
    if let Some((archive, _)) = state.active_panel().archive() {
        begin_archive_delete(window, state, archive);
        return;
    }
    let paths = state.active_panel().selected_or_cursor();
    if paths.is_empty() {
        return;
    }
    let count = paths.len();
    let what = if count == 1 {
        format!(
            "„{}“",
            paths[0]
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        )
    } else {
        count_items(count)
    };
    let (title, message, button) = if permanent {
        (
            "Trvalé smazání",
            format!("Trvale smazat {what}? Tuto akci nelze vrátit."),
            "Smazat",
        )
    } else {
        (
            "Přesunout do koše",
            format!("Přesunout {what} do koše?"),
            "Přesunout do koše",
        )
    };
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    dialogs::confirm(window, title, &message, button, move || {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
            return;
        };
        let history = state.history.clone();
        let work = move || {
            if permanent {
                return ops::delete_permanently(paths);
            }
            move_to_trash(paths, &history)
        };
        let text = if permanent { "Mažu" } else { "Přesouvám do koše" };
        run_quietly(&window, &state, &format!("{text} {what}…"), work, |window, state, errors| {
            state.left.reload();
            state.right.reload();
            dialogs::show_errors(window, &errors);
        });
    });
}

/// Moves files to the trash so that it can be undone (blocking).
fn move_to_trash(paths: Vec<PathBuf>, history: &History) -> Vec<OpError> {
    // Their directory may be deleted as well.
    let remembered: Vec<_> = paths.iter().map(|path| (path.clone(), trashed::remembered(path))).collect();
    let since = trashed::now();
    let errors = ops::trash_paths(paths);
    let deleted = |path: &PathBuf| errors.iter().all(|error| error.source != *path);
    let done = remembered.into_iter().filter(|(path, _)| deleted(path)).map(|(_, remembered)| remembered);
    history.add(Done::Trashed(done.collect(), since..=trashed::now()));
    errors
}

/// Looks for duplicates in the marked directories, or in the shown one.
fn begin_duplicates(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    let panel = state.active_panel();
    let marked = panel.selected_entries().into_iter().filter(|entry| entry.is_marked() || panel.map_targeted() || panel.tree_targeted());
    let directories = marked.filter(|entry| entry.with_entry(|item| item.is_dir_like()));
    let mut roots: Vec<PathBuf> = directories.map(|entry| entry.with_entry(|item| item.path.clone())).collect();
    if roots.is_empty() {
        roots.push(panel.dir());
    }
    let weak_window = window.downgrade();
    let view = move |path: PathBuf| {
        if let Some(window) = weak_window.upgrade() {
            viewer::open(&window, &path);
        }
    };
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    let goto = move |path: PathBuf| {
        if let (Some(state), Some(window), Some(parent)) = (weak_state.upgrade(), weak_window.upgrade(), path.parent()) {
            state.active_panel().navigate_and_focus(parent, Some(&path));
            state.active_panel().focus();
            window.present();
        }
    };
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    let delete = move |deletions: Vec<duplicates_ui::Deletion>, deleted: duplicates_ui::Deleted| {
        let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
        let history = state.history.clone();
        let work = move || {
            let mut paths = Vec::new();
            let mut errors = Vec::new();
            for (kept, copies) in deletions {
                let (same, different) = duplicates::confirmed(&kept, copies, &AtomicBool::new(false));
                paths.extend(same);
                errors.extend(different);
            }
            let failed = move_to_trash(paths.clone(), &history);
            let failures: HashSet<&PathBuf> = failed.iter().map(|error| &error.source).collect();
            let gone: HashSet<PathBuf> = paths.into_iter().filter(|path| !failures.contains(path)).collect();
            errors.extend(failed);
            (gone, errors)
        };
        run_quietly(&window, &state, "Porovnávám a přesouvám do koše…", work, |window, state, (gone, errors)| {
            state.left.reload();
            state.right.reload();
            deleted(&gone);
            dialogs::show_errors(window, &errors);
        });
    };
    let actions = duplicates_ui::Actions { goto: Box::new(goto), view: Box::new(view), delete: Box::new(delete) };
    duplicates_ui::open(window, roots, actions);
}

fn open_trash(window: &gtk::ApplicationWindow, state: &Rc<WindowState>) {
    if state.busy.get() {
        return;
    }
    let weak_state = Rc::downgrade(state);
    wait::then(window, "Čtu koš…".to_owned(), trashed::list, move |window, items| {
        let items = match items {
            Ok(items) if items.is_empty() => return dialogs::info(window, "Koš", "Koš je prázdný."),
            Ok(items) => items,
            Err(error) => return show_error(window, &error),
        };
        let weak_window = window.downgrade();
        trash_ui::open(window, items, move |action, items| {
            let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else { return };
            let (text, work): (_, fn(Vec<trashed::TrashItem>) -> _) = match action {
                trash_ui::Action::Restore => ("Obnovuji z koše…", trashed::restore),
                trash_ui::Action::Purge => ("Mažu z koše…", trashed::purge),
            };
            run_quietly(&window, &state, text, move || work(items), |window, state, errors| {
                state.left.reload();
                state.right.reload();
                dialogs::show_errors(window, &errors);
            });
        });
    });
}

fn begin_copy_move(window: &gtk::ApplicationWindow, state: &Rc<WindowState>, kind: OpKind) {
    if state.busy.get() {
        return;
    }
    let active_archive = state.active_panel().archive();
    let other_archive = state.other_panel().archive();
    let active_remote = state.active_panel().remote().is_some();
    let other_remote = state.other_panel().remote().is_some();
    if state.active_panel().sql().is_some() || state.other_panel().sql().is_some() {
        begin_sql_copy(window, state, kind);
        return;
    }
    if state.active_panel().cloud().is_some() || state.other_panel().cloud().is_some() {
        if active_remote || other_remote {
            show_error(window, "Kopírování mezi serverem a cloudem není podporováno; použijte místní adresář");
        } else if active_archive.is_some() || other_archive.is_some() {
            show_error(window, "Přenos mezi archivem a cloudem není podporován; archiv nejprve rozbalte");
        } else {
            begin_cloud_transfer(window, state, kind);
        }
        return;
    }
    if active_remote || other_remote {
        if active_remote && other_remote {
            show_error(window, "Kopírování mezi dvěma vzdálenými panely není podporováno; použijte místní adresář");
        } else if active_archive.is_some() || other_archive.is_some() {
            show_error(window, "Přenos mezi archivem a serverem není podporován; archiv nejprve rozbalte");
        } else if active_remote {
            begin_download(window, state, kind);
        } else {
            begin_upload(window, state, kind);
        }
        return;
    }
    if kind == OpKind::Move && (active_archive.is_some() || other_archive.is_some()) {
        show_error(window, "Přesun z archivu nebo do archivu není podporován; použijte F5 a potom F8");
        return;
    }
    match (active_archive, other_archive) {
        (Some(_), Some(_)) => {
            show_error(window, "Kopírování mezi dvěma archivy není podporováno");
            return;
        }
        (Some((archive, inner)), None) => {
            begin_extract(window, state, archive, inner);
            return;
        }
        (None, Some((archive, inner))) => {
            begin_add_to_archive(window, state, archive, inner);
            return;
        }
        (None, None) => {}
    }
    let panel = state.active_panel();
    ask_copy_move(window, state, kind, panel, panel.selected_or_cursor(), panel.with_used_marks(), &state.other_panel().dir());
}

/// Asks where to copy or move files and does it. `panel` shows what a relative path begins with.
fn ask_copy_move(
    window: &gtk::ApplicationWindow,
    state: &Rc<WindowState>,
    kind: OpKind,
    panel: &Panel,
    sources: Vec<PathBuf>,
    used_marks: Option<Panel>,
    destination: &Path,
) {
    if sources.is_empty() || state.busy.get() {
        return;
    }
    let panel = panel.clone();
    let count = sources.len();
    let what = if count == 1 {
        format!(
            "„{}“",
            sources[0]
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        )
    } else {
        count_items(count)
    };
    let (title, label, button) = match kind {
        OpKind::Copy => ("Kopírovat", format!("Kopírovat {what} do:"), "Kopírovat"),
        OpKind::Move => ("Přesunout", format!("Přesunout {what} do:"), "Přesunout"),
    };
    let weak_state = Rc::downgrade(state);
    let weak_window = window.downgrade();
    dialogs::prompt(
        window,
        title,
        &label,
        &destination.to_string_lossy(),
        button,
        move |destination| {
            let (Some(state), Some(window)) = (weak_state.upgrade(), weak_window.upgrade()) else {
                return;
            };
            let dest_dir = panel.resolve_path(Path::new(&destination));
            if !dest_dir.is_absolute() {
                show_error(&window, "Na server kopírujte do panelu připojeného k serveru (Ctrl+K)");
                return;
            }
            if !try_begin_busy(&state) {
                return;
            }
            run_copy_move(
                &window,
                &state,
                used_marks,
                Op {
                    kind,
                    sources,
                    dest_dir,
                },
            );
        },
    );
}

fn activate_entry(panel: &Panel, window: &gtk::ApplicationWindow) {
    if panel.cursor_is_parent() {
        panel.navigate_parent();
        return;
    }
    if panel.is_remote() {
        remote_activate(window, panel);
        return;
    }
    if let Some((archive, inner, is_dir)) = archive_cursor(panel) {
        if is_dir {
            panel.navigate(&archive.join(inner));
        } else {
            with_extracted(window, archive, inner, open_file);
        }
        return;
    }
    let Some(entry) = panel.cursor_entry() else {
        return;
    };
    let (path, is_dir) = entry.with_entry(|item| (item.path.clone(), item.is_dir_like()));
    if is_dir {
        panel.navigate(&path);
        return;
    }
    let panel = panel.clone();
    let text = format!("Otevírám {}…", wait::name(&path));
    let examined = path.clone();
    wait::then(window, text, move || fs::metadata(&examined), move |window, metadata| match metadata {
        Ok(metadata) if metadata.is_dir() => panel.navigate(&path),
        // Like Salamander, Enter on an archive opens it as a directory (Shift+Enter runs
        // the associated application).
        Ok(metadata) if metadata.is_file() && archive::looks_like_archive(&path) => {
            panel.navigate(&path)
        }
        Ok(metadata) if metadata.is_file() => open_file(window, path),
        Ok(_) => show_error(
            window,
            &format!(
                "Nelze otevřít {}: není běžný soubor ani adresář",
                path.to_string_lossy()
            ),
        ),
        Err(error) => show_error(
            window,
            &format!("Nelze otevřít {}: {error}", path.to_string_lossy()),
        ),
    });
}

/// F4 on Windows: the program registered for editing the type, otherwise Notepad.
#[cfg(windows)]
fn edit_file(window: &gtk::ApplicationWindow, path: &Path) {
    let path = path.to_path_buf();
    launch(window, format!("Otevírám {}…", wait::name(&path)), move || {
        crate::sys::shell_execute("edit", &path).or_else(|_| {
            let started = std::process::Command::new("notepad.exe").arg(&path).spawn();
            started.map(drop).map_err(|error| format!("Nelze spustit Poznámkový blok: {error}"))
        })
    });
}

/// Opens a file like a double click in Explorer; an unknown type offers a choice of programs.
#[cfg(windows)]
fn open_file(window: &gtk::ApplicationWindow, path: PathBuf) {
    launch(window, format!("Otevírám {}…", wait::name(&path)), move || {
        crate::sys::shell_execute("open", &path)
            .or_else(|_| crate::sys::shell_execute("openas", &path))
            .map_err(|error| format!("Nelze otevřít {}: {error}", path.to_string_lossy()))
    });
}

/// Starts a program in a thread; reading it, or the file it opens, may take long.
fn launch(window: &gtk::ApplicationWindow, text: String, start: impl FnOnce() -> Result<(), String> + Send + 'static) {
    let window = window.clone();
    glib::spawn_future_local(async move {
        if let Some(Err(message)) = wait::run(&window, text, Dismiss::Hide, start).await {
            show_error(&window, &message);
        }
    });
}

/// Opens a file in the desktop's default text editor (F4), falling back to its own type.
#[cfg(not(windows))]
fn edit_file(window: &gtk::ApplicationWindow, path: &Path) {
    let Some(app) = gio::AppInfo::default_for_type("text/plain", false) else {
        open_file(window, path.to_path_buf());
        return;
    };
    let context = WidgetExt::display(window).app_launch_context();
    if let Err(error) = app.launch(&[gio::File::for_path(path)], Some(&context)) {
        show_error(window, &format!("Nelze spustit editor {}: {error}", app.name()));
    }
}

fn open_terminal(window: &gtk::ApplicationWindow, dir: &Path) {
    let dir = dir.to_path_buf();
    launch(window, "Spouštím terminál…".to_owned(), move || terminal::launch(&dir, None));
}

/// Opens a file in its default application (mimeapps.list via GIO). xdg-open is not used:
/// on some desktops (e.g. LXQt without qtxdg-tools) it fails with exit status 3.
#[cfg(not(windows))]
fn open_file(window: &gtk::ApplicationWindow, path: PathBuf) {
    let text = format!("Otevírám {}…", wait::name(&path));
    let queried = path.clone();
    let content_type = move || {
        gio::File::for_path(&queried)
            .query_info(
                gio::FILE_ATTRIBUTE_STANDARD_CONTENT_TYPE,
                gio::FileQueryInfoFlags::NONE,
                gio::Cancellable::NONE,
            )
            .ok()
            .and_then(|info| info.content_type())
            .unwrap_or_else(|| gio::content_type_guess(Some(&queried), None).0)
    };
    wait::then(window, text, content_type, move |window, content_type| {
        let file = gio::File::for_path(&path);
        match gio::AppInfo::default_for_type(&content_type, false) {
            Some(app) => launch_app(window, &app, &file),
            None => choose_app(window, &file, &content_type),
        }
    });
}

#[cfg(not(windows))]
fn launch_app(window: &gtk::ApplicationWindow, app: &gio::AppInfo, file: &gio::File) {
    let context = WidgetExt::display(window).app_launch_context();
    if let Err(error) = app.launch(std::slice::from_ref(file), Some(&context)) {
        show_error(window, &format!("Nelze spustit {}: {error}", app.name()));
    }
}

/// No default application for the type: lets the user pick one (remembered as last used).
#[cfg(not(windows))]
#[allow(deprecated)]
fn choose_app(window: &gtk::ApplicationWindow, file: &gio::File, content_type: &str) {
    let dialog = gtk::AppChooserDialog::new(Some(window), gtk::DialogFlags::MODAL, file);
    dialog.set_title(Some("Otevřít pomocí"));
    dialog.widget().downcast::<gtk::AppChooserWidget>().map(|widget| widget.set_show_all(true)).ok();
    let weak_window = window.downgrade();
    let file = file.clone();
    let content_type = content_type.to_owned();
    dialog.connect_response(move |dialog, response| {
        let app = (response == gtk::ResponseType::Ok).then(|| dialog.app_info()).flatten();
        dialog.destroy();
        let (Some(app), Some(window)) = (app, weak_window.upgrade()) else {
            return;
        };
        let _ = app.set_as_last_used_for_type(&content_type);
        launch_app(&window, &app, &file);
    });
    dialog.present();
}

fn show_error(window: &gtk::ApplicationWindow, message: &str) {
    let dialog = gtk::AlertDialog::builder()
        .modal(true)
        .message(message)
        .build();
    dialog.show(Some(window));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_ui::TreeStep;

    /// Handles events until `done`.
    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let start = std::time::Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(20), "{what}");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The only test with widgets, because GTK stays with the thread that initialized it.
    #[test]
    fn panel_with_filter() {
        if gtk::init().is_err() {
            eprintln!("skipped: no display");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = crate::portable::canonicalize(temp.path()).unwrap();
        for name in ["a.txt", "b.txt", "taken.pdf"] {
            fs::write(root.join(name), "").unwrap();
        }
        let panel = Panel::new(Some(&root), None, false, false);
        let shown = || panel.shown_names();
        wait_for("directory", || shown().len() == 3);

        // Operations take only what is listed.
        panel.mark_all();
        panel.set_filter("TXT");
        assert_eq!(shown(), ["a.txt", "b.txt"]);
        assert_eq!(panel.selected_or_cursor(), [root.join("a.txt"), root.join("b.txt")]);

        // A failure keeps the filter and what is marked.
        for change in [PathChange::NewFile, PathChange::NewDir, PathChange::Rename] {
            change.finish(&panel, &root.join("taken.pdf"), &Err("existuje".to_owned()));
            assert_eq!(panel.filter(), "TXT");
            assert_eq!(panel.selected_or_cursor(), [root.join("a.txt"), root.join("b.txt")]);
        }

        // A new item is to be seen; the filter stays when it lists it, and after a rename.
        fs::write(root.join("c.txt"), "").unwrap();
        PathChange::NewFile.finish(&panel, &root.join("c.txt"), &Ok(()));
        wait_for("c.txt", || shown().len() == 3);
        fs::rename(root.join("c.txt"), root.join("c.md")).unwrap();
        PathChange::Rename.finish(&panel, &root.join("c.md"), &Ok(()));
        wait_for("rename", || shown().len() == 2);
        assert_eq!(panel.filter(), "TXT");
        panel.clear_marks();
        fs::create_dir(root.join("new")).unwrap();
        PathChange::NewDir.finish(&panel, &root.join("new"), &Ok(()));
        wait_for("new", || panel.cursor_path() == Some(root.join("new")));
        assert_eq!(panel.filter(), "");
        assert_eq!(shown().len(), 5);

        // The filter does not follow to another directory.
        panel.set_filter("new");
        panel.navigate(&root.join("new"));
        wait_for("another directory", || panel.dir() == root.join("new"));
        assert_eq!(panel.filter(), "");

        // A hot path saved inside an archive leads back there.
        let packed_path = root.join("a.zip");
        fs::create_dir_all(root.join("new/docs")).unwrap();
        fs::write(root.join("new/docs/inside.txt"), "x").unwrap();
        let packed = archive::create(
            &packed_path,
            archive::PackFormat::Zip,
            &[root.join("new/docs")],
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert!(packed.errors.is_empty(), "{:?}", packed.errors);
        panel.navigate(&packed_path.join("docs"));
        wait_for("archive", || shown() == ["inside.txt"]);
        let target = panel.hotpath_target().unwrap();
        assert_eq!(target, packed_path.join("docs"));
        panel.navigate(&root);
        wait_for("back", || panel.dir() == root && panel.archive().is_none());
        panel.navigate(&target);
        wait_for("archive again", || shown() == ["inside.txt"]);

        leaving_a_server();
        operations_from_the_tree();
        crate::pdf_view::tests::pages_that_fail(|what, done| wait_for(what, done));
    }

    /// Another server with the same id must not get operations on entries of the one left.
    fn leaving_a_server() {
        use crate::remote::{conn::tests::{delay, registered}, servers::Server, sftp::tests::local_session, virtual_path};
        let (Some(first), Some(second)) = (local_session(), local_session()) else { return };
        let temp = tempfile::tempdir().unwrap();
        let root = crate::portable::canonicalize(temp.path()).unwrap();
        fs::create_dir(root.join("remote")).unwrap();
        fs::write(root.join("remote/file"), "").unwrap();
        let panel = Panel::new(Some(&root), None, false, false);
        wait_for("directory", || panel.shown_names() == ["remote"]);

        // The answer of the first server comes only after the second one is connected.
        let server = Server { host: "a.invalid".to_owned(), ..Server::new() };
        let old = registered(&server, Some(first));
        let there = virtual_path(&server.id, &root.join("remote"));
        let answer = delay(&old);
        panel.navigate(&there);
        wait_for("the first server is asked", || Arc::strong_count(&old) == 3);
        panel.leave_server(&server.id);
        let new = registered(&Server { host: "b.invalid".to_owned(), ..server.clone() }, Some(second));
        drop(answer);
        wait_for("the first server has answered", || Arc::strong_count(&old) == 1);
        let since = std::time::Instant::now();
        wait_for("a moment", || since.elapsed() > Duration::from_millis(300));
        assert!(panel.remote().is_none());
        assert_eq!(panel.shown_names(), ["remote"]);

        // What is shown goes at once, before anything else is read.
        panel.navigate(&there);
        wait_for("the second server", || panel.shown_names() == ["file"]);
        panel.mark_all();
        panel.leave_server("another");
        assert_eq!(panel.remote_selection().len(), 1);
        panel.leave_server(&server.id);
        assert!(panel.remote().is_none() && panel.cursor_entry().is_none());
        assert_eq!(panel.selected_or_cursor(), [] as [PathBuf; 0]);
        old.disconnect();
        new.disconnect();
    }

    /// What operations started in the tree of the preview act on.
    fn operations_from_the_tree() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::portable::canonicalize(temp.path()).unwrap();
        for path in ["a/data.txt", "a/more.txt", "b/data.txt", "c.txt"] {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(root.join(path), "").unwrap();
        }
        let panel = Panel::new(Some(&root), None, false, false);
        let other = Panel::new(Some(&root), None, false, false);
        panel.place_pages_in(&other);
        let names = ["a", "b", "c.txt"];
        wait_for("directory", || panel.shown_names() == names);
        let go_to = |name: &str| panel.set_cursor_position(names.iter().position(|other| *other == name).unwrap() as u32);

        // Marks in the list belong to operations started there.
        panel.mark_all();
        assert!(panel.with_used_marks().is_some());
        go_to("a");
        panel.show_preview();
        panel.set_preview_reading(true);
        wait_for("tree", || panel.tree_targeted());
        assert_eq!(panel.selected_or_cursor(), [root.join("a")]);
        assert!(panel.with_used_marks().is_none());
        assert!(panel.tree_go_to_files(true));
        assert_eq!(panel.selected_or_cursor(), [root.join("a/data.txt")]);

        // A renamed file stays selected, although others are now before it.
        fs::rename(root.join("a/data.txt"), root.join("a/z.txt")).unwrap();
        PathChange::Rename.finish(&panel, &root.join("a/z.txt"), &Ok(()));
        wait_for("renamed", || panel.selected_or_cursor() != [] as [PathBuf; 0]);
        assert_eq!(panel.selected_or_cursor(), [root.join("a/z.txt")]);

        // Until the tree of another directory is read, nothing may act on the last one, nor on
        // the marks.
        go_to("b");
        assert!(panel.tree_targeted());
        assert_eq!(panel.selected_or_cursor(), [] as [PathBuf; 0]);
        assert!(panel.cursor_entry().is_none());
        panel.open_from_tree();
        assert!(panel.tree_targeted());
        wait_for("another tree", || panel.selected_or_cursor() == [root.join("b")]);
        assert_eq!(panel.dir(), root);

        searching_in_the_tree();
    }

    fn searching_in_the_tree() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::portable::canonicalize(temp.path()).unwrap().join("root");
        for path in ["a/x/deep/1.txt", "a/x/2.txt", "b/x/dee/3.txt", "b/x/dee/4.txt", "b/5.txt", "c/6.txt"] {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(root.join(path), "").unwrap();
        }
        let panel = Panel::new(root.parent(), None, false, false);
        let other = Panel::new(root.parent(), None, false, false);
        panel.place_pages_in(&other);
        wait_for("directory", || panel.shown_names() == ["root"]);
        panel.show_preview();
        panel.set_preview_reading(true);
        wait_for("tree", || panel.tree_targeted());
        let tree = panel.folder_tree();
        let is_at = |path: &str| assert_eq!(panel.selected_or_cursor(), [root.join(path)], "{:?}", tree.search_text());
        tree.step(TreeStep::Collapse);
        let collapsed = tree.shown_rows();
        assert_eq!(collapsed, 4);

        // Only the way to the one found is expanded.
        tree.search_push('D');
        is_at("a/x/deep");
        assert_eq!(tree.shown_rows(), 5);
        tree.search_next(true);
        is_at("b/x/dee");
        assert_eq!(tree.shown_rows(), 5);
        tree.search_next(true);
        is_at("a/x/deep");
        tree.search_next(false);
        is_at("b/x/dee");
        // Nothing has such a name.
        tree.search_push('x');
        is_at("b/x/dee");
        assert!(tree.search_text().unwrap().contains("<b>D</b>   2. z 2"));

        // The tree read again meanwhile does not stop it.
        fs::create_dir(root.join("a/d")).unwrap();
        panel.reload();
        wait_for("read again", || tree.search_text().is_some_and(|text| text.contains("3. z 3")));
        is_at("b/x/dee");
        assert_eq!(tree.shown_rows(), 5);

        // Without the last character it is where it was.
        tree.search_pop();
        assert!(!tree.search_active());
        is_at("");
        assert_eq!(tree.shown_rows(), 4);

        // When it ends, the one found stays, and its files can be searched.
        tree.search_push('?');
        tree.search_push('e');
        tree.search_push('e');
        tree.search_next(true);
        tree.search_end();
        is_at("b/x/dee");
        assert!(panel.tree_go_to_files(true));
        tree.search_push('4');
        is_at("b/x/dee/4.txt");
        tree.search_end();
        is_at("b/x/dee/4.txt");

        // Also in the files it began at a name, not at a position.
        tree.search_push('3');
        is_at("b/x/dee/3.txt");
        for name in ["0.txt", "33.txt"] {
            fs::write(root.join("b/x/dee").join(name), "").unwrap();
        }
        panel.reload();
        wait_for("read again", || tree.search_text().is_some_and(|text| text.contains("1. z 2")));
        is_at("b/x/dee/3.txt");
        tree.search_pop();
        is_at("b/x/dee/4.txt");

        // The name belongs to the first of two joined directories, which are then divided.
        assert!(panel.tree_go_to_files(false));
        tree.search_push('x');
        is_at("b/x/dee");
        fs::create_dir(root.join("b/x/other")).unwrap();
        panel.reload();
        wait_for("divided", || panel.selected_or_cursor() == [root.join("b/x")]);
        assert!(tree.search_text().unwrap().contains("<b>x</b>   2. z 2"), "{:?}", tree.search_text());

        // Both directories have the name. The one selected stays also after they were joined.
        tree.search_end();
        tree.search_push('?');
        tree.search_next(true);
        while panel.selected_or_cursor() != [root.join("b/x/dee")] {
            tree.search_next(true);
        }
        let place = |text: &str| tree.search_text().is_some_and(|shown| shown.contains(text));
        let divided = tree.search_text().unwrap();
        fs::rename(root.join("b/x/other"), root.with_file_name("away")).unwrap();
        panel.reload();
        wait_for("joined", || !place(&divided));
        is_at("b/x/dee");
        fs::rename(root.with_file_name("away"), root.join("b/x/other")).unwrap();
        panel.reload();
        wait_for("divided again", || place(&divided) || panel.selected_or_cursor() != [root.join("b/x/dee")]);
        is_at("b/x/dee");
        assert!(place(&divided));
        tree.search_end();
        tree.step(TreeStep::Out);
        is_at("b/x");
        tree.search_push('x');

        // A click on the mark ends it, although the same directory stays selected.
        assert!(panel.tree_info_text().contains("Hledání"));
        tree.toggle_selected();
        assert!(!tree.search_active());
        is_at("b/x");
        assert!(!panel.tree_info_text().contains("Hledání"));

        cloud_actions::panel_shows_the_cloud(|what, done| wait_for(what, done));
    }
}
