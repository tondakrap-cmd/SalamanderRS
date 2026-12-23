//! Directory synchronization window (Ctrl+S); the comparison and copying are in `sync.rs`.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk::glib::{self, BoxedAnyObject};
use gtk::prelude::*;
use gtk::{gio, pango};

use crate::dialogs;
use crate::model::{format_bytes, format_time};
use crate::sync::{self, Action, Amount, Item, Meta, Mode, Options, Place, State};

const MODES: [(&str, Mode); 5] = [
    ("⇄  Oběma směry, novější verze vyhrává", Mode::Both),
    ("→  Doplnit a aktualizovat vpravo", Mode::ToRight),
    ("←  Doplnit a aktualizovat vlevo", Mode::ToLeft),
    ("⇒  Zrcadlit vlevo → vpravo (přebytečné vpravo smaže)", Mode::MirrorRight),
    ("⇐  Zrcadlit vpravo → vlevo (přebytečné vlevo smaže)", Mode::MirrorLeft),
];

struct SyncUi {
    window: gtk::Window,
    left: Place,
    right: Place,
    mode: gtk::DropDown,
    hidden: gtk::CheckButton,
    content: gtk::CheckButton,
    selection: gtk::SingleSelection,
    rows: gio::ListStore,
    /// Cells of the list, updated in place when actions change.
    cells: RefCell<Vec<(glib::WeakRef<gtk::ListItem>, Column)>>,
    items: RefCell<Vec<Item>>,
    status: gtk::Label,
    spinner: gtk::Spinner,
    compare: gtk::Button,
    run: gtk::Button,
    cancel: RefCell<Option<Arc<AtomicBool>>>,
    finished: Cell<bool>,
}

#[derive(Clone, Copy, PartialEq)]
enum Column {
    Path,
    Left,
    Action,
    Right,
    State,
}

fn describe(meta: Option<Meta>) -> String {
    match meta {
        None => String::new(),
        Some(meta) if meta.is_dir() => "složka".to_owned(),
        Some(meta) => format!("{}   {}", format_time(meta.modified, "%d.%m.%Y %H:%M:%S"), format_bytes(meta.size)),
    }
}

fn action_text(action: Action) -> &'static str {
    match action {
        Action::Nothing => "–",
        Action::ToRight => "→",
        Action::ToLeft => "←",
        Action::DeleteLeft => "✕ vlevo",
        Action::DeleteRight => "vpravo ✕",
    }
}

fn action_description(item: &Item) -> &'static str {
    match (item.action, item.is_dir()) {
        (Action::Nothing, _) => "Nic se nestane",
        (Action::ToRight, false) => "Zkopíruje se zleva doprava",
        (Action::ToLeft, false) => "Zkopíruje se zprava doleva",
        (Action::ToRight, true) => "Složka se vytvoří vpravo",
        (Action::ToLeft, true) => "Složka se vytvoří vlevo",
        (Action::DeleteLeft, _) => "Smaže se vlevo",
        (Action::DeleteRight, _) => "Smaže se vpravo",
    }
}

fn state_text(state: &State) -> String {
    match state {
        State::OnlyLeft => "jen vlevo".to_owned(),
        State::OnlyRight => "jen vpravo".to_owned(),
        State::LeftNewer => "vlevo novější".to_owned(),
        State::RightNewer => "vpravo novější".to_owned(),
        State::Different => "stejný čas, jiný obsah".to_owned(),
        State::Skipped(reason) => format!("vynecháno: {reason}"),
    }
}

fn count(amount: &Amount) -> String {
    let mut text = format!("souborů: {}", amount.files);
    if amount.files > 0 {
        text.push_str(&format!(" ({})", format_bytes(amount.bytes)));
    }
    if amount.dirs > 0 {
        text.push_str(&format!(", složek: {}", amount.dirs));
    }
    text
}

impl SyncUi {
    fn mode(&self) -> Mode {
        MODES[(self.mode.selected() as usize).min(MODES.len() - 1)].1
    }

    fn show_cell(&self, list_item: &gtk::ListItem, column: Column) {
        let items = self.items.borrow();
        let row = list_item.item().and_downcast::<BoxedAnyObject>();
        let Some(index) = row.map(|row| *row.borrow::<usize>()) else { return };
        let (Some(item), Some(child)) = (items.get(index), list_item.child()) else { return };
        if column == Column::Action {
            let Some(button) = child.downcast_ref::<gtk::Button>() else { return };
            button.set_label(action_text(item.action));
            button.set_tooltip_text(Some(action_description(item)));
            button.set_sensitive(item.allowed().len() > 1);
            let delete = matches!(item.action, Action::DeleteLeft | Action::DeleteRight);
            button.set_css_classes(if delete { &["flat", "error"] } else { &["flat"] });
            return;
        }
        let Some(label) = child.downcast_ref::<gtk::Label>() else { return };
        let text = match column {
            Column::Path if item.is_dir() => format!("{}{}", item.path.to_string_lossy(), std::path::MAIN_SEPARATOR),
            Column::Path => item.path.to_string_lossy().into_owned(),
            Column::Left => describe(item.left),
            Column::Right => describe(item.right),
            _ => state_text(&item.state),
        };
        label.set_text(&text);
        label.set_tooltip_text(matches!(column, Column::Path | Column::State).then_some(text.as_str()));
        if item.action == Action::Nothing {
            label.add_css_class("dim-label");
        } else {
            label.remove_css_class("dim-label");
        }
    }

    /// Shows changed actions without touching the rows, so the list does not move.
    fn refresh(&self) {
        self.cells.borrow_mut().retain(|(cell, _)| cell.upgrade().is_some());
        for (cell, column) in self.cells.borrow().iter() {
            if let Some(cell) = cell.upgrade() {
                self.show_cell(&cell, *column);
            }
        }
        let items = self.items.borrow();
        let summary = sync::summary(&items);
        let mut parts = Vec::new();
        for (title, amount) in [
            ("→ vpravo", &summary.to_right),
            ("← vlevo", &summary.to_left),
            ("smazat vlevo", &summary.delete_left),
            ("smazat vpravo", &summary.delete_right),
        ] {
            if amount.files + amount.dirs > 0 {
                parts.push(format!("{title}: {}", count(amount)));
            }
        }
        let skipped = items.iter().filter(|item| matches!(item.state, State::Skipped(_))).count();
        if skipped > 0 {
            parts.push(format!("vynecháno: {skipped}"));
        }
        self.run.set_sensitive(items.iter().any(|item| item.action != Action::Nothing));
        self.status.set_text(&match parts.is_empty() {
            true if items.is_empty() => "Složky jsou shodné.".to_owned(),
            true => format!("Rozdílů: {}, nic se neprovede", items.len()),
            false => parts.join("   |   "),
        });
    }

    fn cycle(&self, index: usize) {
        {
            let mut items = self.items.borrow_mut();
            let Some(item) = items.get(index) else { return };
            let allowed = item.allowed();
            let position = allowed.iter().position(|action| *action == item.action).unwrap_or(0);
            let next = allowed[(position + 1) % allowed.len()];
            sync::set_action(&mut items, index, next);
        }
        self.refresh();
    }

    fn stop(&self) {
        if let Some(cancel) = self.cancel.borrow_mut().take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn start(self: &Rc<Self>) {
        self.stop();
        let cancel = Arc::new(AtomicBool::new(false));
        *self.cancel.borrow_mut() = Some(Arc::clone(&cancel));
        self.items.borrow_mut().clear();
        self.rows.remove_all();
        self.run.set_sensitive(false);
        self.compare.set_label("Zastavit");
        self.status.set_text("Porovnávám…");
        self.spinner.set_spinning(true);
        let options = Options {
            hidden: self.hidden.is_active(),
            content: self.content.is_active(),
        };
        let (left, right) = (self.left.clone(), self.right.clone());
        let (sender, receiver) = async_channel::unbounded::<Result<Result<Vec<Item>, String>, PathBuf>>();
        let worker_cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            let mut last = Instant::now();
            let progress_sender = sender.clone();
            let result = sync::compare(&left, &right, &options, &worker_cancel, &mut |path: &Path| {
                if last.elapsed() >= Duration::from_millis(100) {
                    last = Instant::now();
                    let _ = progress_sender.send_blocking(Err(path.to_path_buf()));
                }
            });
            let _ = sender.send_blocking(Ok(result));
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(message) = receiver.recv().await {
                let Some(ui) = weak.upgrade() else { return };
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                match message {
                    Err(path) => ui.status.set_text(&format!("Porovnávám {}", path.to_string_lossy())),
                    Ok(result) => {
                        ui.cancel.borrow_mut().take();
                        ui.spinner.set_spinning(false);
                        ui.compare.set_label("Porovnat znovu");
                        match result {
                            Ok(items) => ui.show(items),
                            Err(error) => ui.status.set_text(&format!("Nelze porovnat: {error}")),
                        }
                    }
                }
            }
        });
    }

    fn show(&self, mut items: Vec<Item>) {
        sync::apply_mode(&mut items, self.mode());
        let rows: Vec<BoxedAnyObject> = (0..items.len()).map(BoxedAnyObject::new).collect();
        *self.items.borrow_mut() = items;
        self.rows.splice(0, self.rows.n_items(), &rows);
        self.refresh();
    }

    fn confirmation(&self) -> String {
        let summary = sync::summary(&self.items.borrow());
        let mut lines = Vec::new();
        for (side, place, amount) in [("doprava", &self.right, &summary.to_right), ("doleva", &self.left, &summary.to_left)] {
            if amount.files + amount.dirs > 0 {
                let mut line = format!("Zkopírovat {side} do {}\n    {}", place.label(), count(amount));
                if amount.replaced > 0 {
                    line.push_str(&format!(", z toho přepíše: {}", amount.replaced));
                }
                lines.push(line);
            }
        }
        for (place, amount) in [(&self.left, &summary.delete_left), (&self.right, &summary.delete_right)] {
            if amount.files + amount.dirs > 0 {
                let how = if place.is_remote() { "TRVALE smazat z" } else { "Přesunout do koše z" };
                lines.push(format!("{how} {}\n    {}", place.label(), count(amount)));
            }
        }
        lines.join("\n\n")
    }
}

fn column(ui: &Rc<SyncUi>, title: &str, kind: Column, width: i32) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let weak = Rc::downgrade(ui);
    factory.connect_setup(move |_, item| {
        let Some(ui) = weak.upgrade() else { return };
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        if kind == Column::Action {
            let button = gtk::Button::new();
            button.set_focusable(false);
            let (weak, weak_item) = (Rc::downgrade(&ui), item.downgrade());
            button.connect_clicked(move |_| {
                let (Some(ui), Some(item)) = (weak.upgrade(), weak_item.upgrade()) else { return };
                ui.selection.set_selected(item.position());
                ui.cycle(item.position() as usize);
            });
            item.set_child(Some(&button));
        } else {
            let label = gtk::Label::new(None);
            label.set_xalign(if kind == Column::Left { 1.0 } else { 0.0 });
            label.set_single_line_mode(true);
            label.set_ellipsize(if kind == Column::Path { pango::EllipsizeMode::Middle } else { pango::EllipsizeMode::End });
            item.set_child(Some(&label));
        }
        ui.cells.borrow_mut().push((item.downgrade(), kind));
    });
    let weak = Rc::downgrade(ui);
    factory.connect_bind(move |_, item| {
        if let Some(ui) = weak.upgrade() {
            ui.show_cell(item.downcast_ref::<gtk::ListItem>().expect("list item"), kind);
        }
    });
    let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    column.set_resizable(true);
    if width > 0 {
        column.set_fixed_width(width);
    } else {
        column.set_expand(true);
    }
    column
}

/// Opens the window and starts comparing. `on_run` gets the items with the chosen actions.
pub fn open(parent: &gtk::ApplicationWindow, left: Place, right: Place, on_run: impl FnOnce(Vec<Item>) + 'static) {
    let (window, content) = dialogs::dialog_window(parent, "Synchronizovat složky", 1080);
    window.set_resizable(true);
    window.set_default_height(660);

    let places = gtk::Grid::new();
    places.set_column_spacing(8);
    for (row, (title, place)) in [("Vlevo:", &left), ("Vpravo:", &right)].into_iter().enumerate() {
        let title = gtk::Label::new(Some(title));
        title.set_xalign(0.0);
        let path = gtk::Label::new(Some(&place.label()));
        path.set_xalign(0.0);
        path.set_ellipsize(pango::EllipsizeMode::Middle);
        path.add_css_class("heading");
        places.attach(&title, 0, row as i32, 1, 1);
        places.attach(&path, 1, row as i32, 1, 1);
    }
    content.append(&places);

    let options = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let mode = gtk::DropDown::from_strings(&MODES.map(|(title, _)| title));
    let hidden = gtk::CheckButton::with_mnemonic("Včetně _skrytých");
    hidden.set_active(true);
    let by_content = gtk::CheckButton::with_mnemonic("Porovnat _obsah");
    if left.is_remote() || right.is_remote() {
        by_content.set_sensitive(false);
        by_content.set_tooltip_text(Some("Se serverem se porovnává jen velikost a čas"));
    } else {
        by_content.set_tooltip_text(Some("Stejně velké soubory se porovnají celé; trvá to déle"));
    }
    options.append(&mode);
    options.append(&hidden);
    options.append(&by_content);
    content.append(&options);

    let rows = gio::ListStore::new::<BoxedAnyObject>();
    let selection = gtk::SingleSelection::new(Some(rows.clone()));
    let view = gtk::ColumnView::new(Some(selection.clone()));
    view.set_show_row_separators(true);
    view.set_reorderable(false);
    view.add_css_class("sync-list");
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&view));
    content.append(&scrolled);

    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_ellipsize(pango::EllipsizeMode::Middle);
    let spinner = gtk::Spinner::new();
    let status_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    status_row.append(&spinner);
    status_row.append(&status);
    content.append(&status_row);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let hint = gtk::Label::new(Some("Směr změníte kliknutím na šipku nebo mezerníkem."));
    hint.set_xalign(0.0);
    hint.set_hexpand(true);
    hint.add_css_class("dim-label");
    let compare = gtk::Button::with_label("Porovnat znovu");
    let close = gtk::Button::with_label("Zavřít");
    let run = gtk::Button::with_label("Synchronizovat…");
    run.add_css_class("suggested-action");
    buttons.append(&hint);
    for button in [&compare, &close, &run] {
        buttons.append(button);
    }
    content.append(&buttons);

    let ui = Rc::new(SyncUi {
        window: window.clone(),
        left,
        right,
        mode,
        hidden,
        content: by_content,
        selection,
        rows,
        cells: RefCell::new(Vec::new()),
        items: RefCell::new(Vec::new()),
        status,
        spinner,
        compare,
        run,
        cancel: RefCell::new(None),
        finished: Cell::new(false),
    });
    for (title, kind, width) in [
        ("Položka", Column::Path, 0),
        ("Vlevo", Column::Left, 220),
        ("Akce", Column::Action, 100),
        ("Vpravo", Column::Right, 220),
        ("Rozdíl", Column::State, 190),
    ] {
        view.append_column(&column(&ui, title, kind, width));
    }

    let weak = Rc::downgrade(&ui);
    ui.mode.connect_selected_notify(move |_| {
        if let Some(ui) = weak.upgrade() {
            sync::apply_mode(&mut ui.items.borrow_mut(), ui.mode());
            // While comparing, the mode is applied to the result.
            if ui.cancel.borrow().is_none() {
                ui.refresh();
            }
        }
    });
    for check in [&ui.hidden, &ui.content] {
        let weak = Rc::downgrade(&ui);
        check.connect_toggled(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.start();
            }
        });
    }
    let weak = Rc::downgrade(&ui);
    ui.compare.connect_clicked(move |_| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.cancel.borrow().is_some() {
            ui.stop();
            ui.compare.set_label("Porovnat znovu");
            ui.spinner.set_spinning(false);
            ui.status.set_text("Porovnání bylo zastaveno.");
        } else {
            ui.start();
        }
    });
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let on_run = Rc::new(RefCell::new(Some(on_run)));
    let weak = Rc::downgrade(&ui);
    ui.run.connect_clicked(move |_| {
        let Some(ui) = weak.upgrade() else { return };
        let on_run = Rc::clone(&on_run);
        let weak = Rc::downgrade(&ui);
        dialogs::confirm(&ui.window, "Synchronizovat složky", &ui.confirmation(), "Synchronizovat", move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.finished.replace(true) {
                return;
            }
            let items = ui.items.take();
            ui.window.close();
            if let Some(on_run) = on_run.borrow_mut().take() {
                on_run(items);
            }
        });
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = Rc::downgrade(&ui);
    keys.connect_key_pressed(move |_, key, _, _| {
        let Some(ui) = weak.upgrade().filter(|_| key == gtk::gdk::Key::space) else {
            return glib::Propagation::Proceed;
        };
        let selected = ui.selection.selected();
        if selected != gtk::INVALID_LIST_POSITION {
            ui.cycle(selected as usize);
        }
        glib::Propagation::Stop
    });
    view.add_controller(keys);

    ui.start();
    window.present();
    view.grab_focus();
    // The window owns its state until it is closed.
    let owned = RefCell::new(Some(ui));
    window.connect_close_request(move |_| {
        if let Some(ui) = owned.borrow_mut().take() {
            ui.stop();
            glib::idle_add_local_once(move || drop(ui));
        }
        glib::Propagation::Proceed
    });
}
