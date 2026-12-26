//! The window that looks for duplicate files; the search itself is in `duplicates.rs`.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib, pango};

use crate::dialogs;
use crate::duplicates::{search, Copy, Found, Group, Progress, Query};
use crate::model::{count, format_bytes, format_time};
use crate::wait;

const SIZES: [(&str, u64); 5] =
    [("libovolná", 1), ("100 KiB", 100 << 10), ("1 MiB", 1 << 20), ("10 MiB", 10 << 20), ("100 MiB", 100 << 20)];

mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::Row)]
    pub struct Row {
        /// To be deleted.
        #[property(get, set)]
        pub marked: Cell<bool>,
        pub group: Cell<usize>,
        /// `None` for the title of a group.
        pub copy: RefCell<Option<Copy>>,
        pub title: RefCell<String>,
        pub binding: RefCell<Option<glib::Binding>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Row {
        const NAME: &'static str = "SalamanderRsDuplicateRow";
        type Type = super::Row;
    }

    #[glib::derived_properties]
    impl ObjectImpl for Row {}
}

glib::wrapper! {
    pub struct Row(ObjectSubclass<imp::Row>);
}

impl Row {
    fn title(group: usize, text: String) -> Row {
        let row: Row = glib::Object::new();
        row.imp().group.set(group);
        row.imp().title.replace(text);
        row
    }

    fn file(group: usize, copy: Copy) -> Row {
        let row: Row = glib::Object::new();
        row.imp().group.set(group);
        row.imp().copy.replace(Some(copy));
        row
    }

    fn group(&self) -> usize {
        self.imp().group.get()
    }

    fn copy(&self) -> Option<Copy> {
        self.imp().copy.borrow().clone()
    }
}

/// The file that stays and its copies to delete.
pub type Deletion = (PathBuf, Vec<PathBuf>);
/// Called with what was really deleted.
pub type Deleted = Box<dyn FnOnce(&HashSet<PathBuf>)>;

pub struct Actions {
    pub goto: Box<dyn Fn(PathBuf)>,
    pub view: Box<dyn Fn(PathBuf)>,
    pub delete: Box<dyn Fn(Vec<Deletion>, Deleted)>,
}

struct Ui {
    window: gtk::Window,
    roots: Vec<PathBuf>,
    size: gtk::DropDown,
    hidden: gtk::CheckButton,
    list: gtk::ListView,
    selection: gtk::SingleSelection,
    rows: gio::ListStore,
    groups: RefCell<Vec<Group>>,
    status: gtk::Label,
    spinner: gtk::Spinner,
    start: gtk::Button,
    stop: gtk::Button,
    delete: gtk::Button,
    /// More marks are being changed at once.
    marking: Cell<bool>,
    cancel: RefCell<Option<Arc<AtomicBool>>>,
    actions: Actions,
}

fn label(classes: &[&str]) -> gtk::Label {
    let label = gtk::Label::new(None);
    label.set_xalign(0.0);
    label.set_css_classes(classes);
    label
}

fn row_factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let check = gtk::CheckButton::new();
        check.set_focusable(false);
        let name = label(&[]);
        name.set_ellipsize(pango::EllipsizeMode::Middle);
        name.set_width_chars(30);
        name.set_max_width_chars(30);
        let directory = label(&["dim-label"]);
        directory.set_ellipsize(pango::EllipsizeMode::Middle);
        directory.set_hexpand(true);
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        line.append(&check);
        line.append(&name);
        line.append(&directory);
        line.append(&label(&["dim-label", "numeric"]));
        item.downcast_ref::<gtk::ListItem>().expect("list item").set_child(Some(&line));
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        let (Some(line), Some(row)) = (item.child(), item.item().and_downcast::<Row>()) else { return };
        let check = line.first_child().and_downcast::<gtk::CheckButton>().expect("the check button");
        let labels = std::iter::successors(check.next_sibling(), |label| label.next_sibling());
        let labels: Vec<gtk::Label> = labels.filter_map(|label| label.downcast().ok()).collect();
        let copy = row.copy();
        let is_file = copy.is_some();
        let texts = match copy {
            Some(copy) => [
                wait::name(&copy.path),
                copy.path.parent().unwrap_or(Path::new("")).to_string_lossy().into_owned(),
                format_time(copy.modified, "%Y-%m-%d %H:%M"),
            ],
            None => [row.imp().title.borrow().clone(), String::new(), String::new()],
        };
        for (label, text) in labels.iter().zip(&texts) {
            label.set_text(text);
        }
        labels[0].set_css_classes(if is_file { &[] } else { &["heading"] });
        labels[0].set_max_width_chars(if is_file { 30 } else { -1 });
        check.set_visible(is_file);
        item.set_selectable(is_file);
        item.set_activatable(is_file);
        item.set_focusable(is_file);
        let binding = row.bind_property("marked", &check, "active").bidirectional().sync_create().build();
        row.imp().binding.replace(Some(binding));
    });
    factory.connect_unbind(|_, item| {
        let row = item.downcast_ref::<gtk::ListItem>().and_then(|item| item.item()).and_downcast::<Row>();
        if let Some(binding) = row.and_then(|row| row.imp().binding.take()) {
            binding.unbind();
        }
    });
    factory
}

/// Looks for duplicates under `roots`.
pub fn open(parent: &gtk::ApplicationWindow, roots: Vec<PathBuf>, actions: Actions) {
    let window = gtk::Window::builder()
        .transient_for(parent)
        .title("Hledat duplicity")
        .default_width(900)
        .default_height(620)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    window.set_child(Some(&content));

    let place = label(&[]);
    let names: Vec<_> = roots.iter().map(|root| root.to_string_lossy()).collect();
    place.set_text(&format!("Soubory se stejným obsahem v: {}", names.join(", ")));
    place.set_ellipsize(pango::EllipsizeMode::End);
    content.append(&place);

    let options = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let size = gtk::DropDown::from_strings(&SIZES.map(|(name, _)| name));
    let size_label = gtk::Label::with_mnemonic("_Nejmenší velikost:");
    size_label.set_mnemonic_widget(Some(&size));
    let hidden = gtk::CheckButton::with_mnemonic("Včetně _skrytých");
    options.append(&size_label);
    options.append(&size);
    options.append(&hidden);
    let marks_label = gtk::Label::new(Some("Označit ke smazání:"));
    marks_label.set_hexpand(true);
    marks_label.set_xalign(1.0);
    options.append(&marks_label);
    let older = gtk::Button::with_mnemonic("Sta_rší");
    older.set_tooltip_text(Some("V každé skupině zůstane nejnovější soubor"));
    let newer = gtk::Button::with_mnemonic("No_vější");
    newer.set_tooltip_text(Some("V každé skupině zůstane nejstarší soubor"));
    let none = gtk::Button::with_mnemonic("Nic (_0)");
    for button in [&older, &newer, &none] {
        options.append(button);
    }
    content.append(&options);

    let rows = gio::ListStore::new::<Row>();
    let selection = gtk::SingleSelection::new(Some(rows.clone()));
    let list = gtk::ListView::new(Some(selection.clone()), Some(row_factory()));
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&list));
    scrolled.add_css_class("frame");
    content.append(&scrolled);

    let status = label(&[]);
    status.set_ellipsize(pango::EllipsizeMode::Middle);
    let spinner = gtk::Spinner::new();
    let status_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    status_row.append(&spinner);
    status_row.append(&status);
    content.append(&status_row);

    let view = gtk::Button::with_mnemonic("_Zobrazit (F3)");
    let goto = gtk::Button::with_mnemonic("_Přejít na soubor");
    let delete = gtk::Button::with_mnemonic("Do _koše… (F8)");
    let stop = gtk::Button::with_mnemonic("Zas_tavit");
    let start = gtk::Button::with_mnemonic("_Hledat");
    start.add_css_class("suggested-action");
    let close = gtk::Button::with_mnemonic("Zavří_t");
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    for button in [&view, &goto, &delete, &stop, &start, &close] {
        buttons.append(button);
    }
    content.append(&buttons);
    window.set_default_widget(Some(&start));

    let ui = Rc::new(Ui {
        window,
        roots,
        size,
        hidden,
        list,
        selection,
        rows,
        groups: RefCell::default(),
        status,
        spinner,
        start,
        stop,
        delete,
        marking: Cell::new(false),
        cancel: RefCell::default(),
        actions,
    });
    ui.finish("Insert nebo mezerník označí soubor ke smazání.");

    let weak = Rc::downgrade(&ui);
    let on_click = |button: &gtk::Button, act: fn(&Rc<Ui>)| {
        let weak = Weak::clone(&weak);
        button.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                act(&ui);
            }
        });
    };
    on_click(&ui.start, Ui::start);
    on_click(&ui.stop, |ui| ui.stop());
    on_click(&ui.delete, Ui::delete);
    on_click(&view, |ui| ui.view());
    on_click(&goto, |ui| ui.goto());
    on_click(&close, |ui| ui.window.close());
    on_click(&older, |ui| ui.mark(|copies| copies.iter().rev().max_by_key(|copy| copy.modified).map(|copy| copy.path.clone())));
    on_click(&newer, |ui| ui.mark(|copies| copies.iter().min_by_key(|copy| copy.modified).map(|copy| copy.path.clone())));
    on_click(&none, |ui| ui.mark(|_| None));
    let weak_ui = Weak::clone(&weak);
    ui.list.connect_activate(move |_, _| {
        if let Some(ui) = weak_ui.upgrade() {
            ui.goto();
        }
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(move |_, key, _, _| {
        use gtk::gdk::Key;
        let Some(ui) = weak.upgrade() else { return glib::Propagation::Proceed };
        let in_list = ui.list.focus_child().is_some();
        match key {
            Key::Escape if ui.cancel.borrow().is_some() => ui.stop(),
            // The list of sizes closes itself.
            Key::Escape if ui.size.observe_children().n_items() > 0 && ui.size.state_flags().contains(gtk::StateFlags::CHECKED) => {
                return glib::Propagation::Proceed
            }
            Key::Escape => ui.window.close(),
            Key::F3 => ui.view(),
            Key::F8 | Key::Delete | Key::KP_Delete => ui.delete(),
            Key::Insert | Key::KP_Insert | Key::space if in_list => ui.toggle(),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    ui.window.add_controller(keys);
    // The window keeps the UI state alive; stop a running search when it closes.
    let owned = Rc::clone(&ui);
    ui.window.connect_close_request(move |_| {
        owned.stop();
        glib::Propagation::Proceed
    });
    ui.window.present();
    ui.start.grab_focus();
}

impl Ui {
    fn start(self: &Rc<Self>) {
        if self.cancel.borrow().is_some() {
            return;
        }
        let query = Query {
            roots: self.roots.clone(),
            min_size: SIZES.get(self.size.selected() as usize).map_or(1, |(_, size)| *size),
            include_hidden: self.hidden.is_active(),
        };
        self.show(Vec::new());
        let cancel = Arc::<AtomicBool>::default();
        self.cancel.replace(Some(Arc::clone(&cancel)));
        self.status.set_text("Prohledávám…");
        self.spinner.set_spinning(true);
        self.start.set_sensitive(false);
        self.stop.set_sensitive(true);

        let (sender, receiver) = async_channel::unbounded::<Result<Found, String>>();
        std::thread::spawn(move || {
            let mut last = Instant::now();
            let found = search(&query, &cancel, |progress| {
                if last.elapsed() < Duration::from_millis(100) {
                    return;
                }
                last = Instant::now();
                let _ = sender.send_blocking(Err(match progress {
                    Progress::Directory(directory) => format!("Prohledávám {}", directory.to_string_lossy()),
                    Progress::Compared(done, total) => {
                        format!("Porovnávám obsah: {} z {}", format_bytes(done), format_bytes(total))
                    }
                }));
            });
            let _ = sender.send_blocking(Ok(found));
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(message) = receiver.recv().await {
                let Some(ui) = weak.upgrade() else { return };
                match message {
                    Err(text) => ui.status.set_text(&text),
                    Ok(found) => {
                        let mut text = if found.cancelled { "Zastaveno. " } else { "" }.to_owned();
                        if found.groups.is_empty() {
                            text.push_str("Žádné duplicity nenalezeny.");
                        }
                        if found.errors > 0 {
                            text.push_str(&format!(" Nečitelných položek: {}.", found.errors));
                        }
                        ui.show(found.groups);
                        ui.finish(&text);
                        if ui.rows.n_items() > 1 {
                            let flags = gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT;
                            ui.list.scroll_to(1, flags, None);
                            ui.list.grab_focus();
                        }
                    }
                }
            }
        });
    }

    fn stop(&self) {
        if let Some(cancel) = self.cancel.borrow().as_ref() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn finish(&self, text: &str) {
        self.cancel.replace(None);
        self.spinner.set_spinning(false);
        self.start.set_sensitive(true);
        self.stop.set_sensitive(false);
        self.show_status(text);
    }

    /// The result of the search and what is marked.
    fn show_status(&self, text: &str) {
        let groups = self.groups.borrow();
        let marked: Vec<u64> = self.files().filter(|(row, _)| row.marked()).map(|(row, _)| groups[row.group()].size).collect();
        self.delete.set_sensitive(!marked.is_empty());
        let mut parts = Vec::new();
        if !groups.is_empty() {
            let extra = groups.iter().map(Group::extra).sum();
            parts.push(format!("{}, zbytečně zabírají {}", count(groups.len(), "skupina", "skupiny", "skupin"), format_bytes(extra)));
        }
        if !marked.is_empty() {
            let marks = count(marked.len(), "označený soubor", "označené soubory", "označených souborů");
            parts.push(format!("{marks}, {}", format_bytes(marked.iter().sum())));
        }
        if !text.trim().is_empty() {
            parts.push(text.trim().to_owned());
        }
        self.status.set_text(&parts.join(" — "));
    }

    fn files(&self) -> impl Iterator<Item = (Row, Copy)> + '_ {
        self.rows.iter::<Row>().flatten().filter_map(|row| row.copy().map(|copy| (row, copy)))
    }

    fn show(self: &Rc<Self>, groups: Vec<Group>) {
        let mut rows = Vec::new();
        for (index, group) in groups.iter().enumerate() {
            let title = format!(
                "{} po {}, zbytečně {}",
                count(group.copies.len(), "soubor", "soubory", "souborů"),
                format_bytes(group.size),
                format_bytes(group.extra())
            );
            rows.push(Row::title(index, title));
            rows.extend(group.copies.iter().map(|copy| Row::file(index, copy.clone())));
        }
        for row in &rows {
            let weak = Rc::downgrade(self);
            row.connect_marked_notify(move |_| {
                if let Some(ui) = weak.upgrade().filter(|ui| !ui.marking.get()) {
                    ui.show_status("");
                }
            });
        }
        self.groups.replace(groups);
        self.rows.splice(0, self.rows.n_items(), &rows);
    }

    /// Marks everything but the file that `kept` chooses in each group; nothing without it.
    fn mark(&self, kept: impl Fn(&[Copy]) -> Option<PathBuf>) {
        let kept: Vec<Option<PathBuf>> = self.groups.borrow().iter().map(|group| kept(&group.copies)).collect();
        self.marking.set(true);
        for (row, copy) in self.files() {
            row.set_marked(kept[row.group()].as_ref().is_some_and(|kept| *kept != copy.path));
        }
        self.marking.set(false);
        self.show_status("");
    }

    /// Changes the mark under the cursor and goes on to the next file.
    fn toggle(&self) {
        let Some(row) = self.selection.selected_item().and_downcast::<Row>().filter(|row| row.copy().is_some()) else { return };
        row.set_marked(!row.marked());
        let next = (self.selection.selected() + 1..self.rows.n_items())
            .find(|at| self.rows.item(*at).and_downcast::<Row>().is_some_and(|row| row.copy().is_some()));
        if let Some(next) = next {
            self.list.scroll_to(next, gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT, None);
        }
    }

    fn selected(&self) -> Option<PathBuf> {
        Some(self.selection.selected_item().and_downcast::<Row>()?.copy()?.path)
    }

    fn view(&self) {
        if let Some(path) = self.selected() {
            (self.actions.view)(path);
        }
    }

    fn goto(&self) {
        if let Some(path) = self.selected() {
            (self.actions.goto)(path);
        }
    }

    fn delete(self: &Rc<Self>) {
        let mut parts = vec![(Vec::new(), Vec::new()); self.groups.borrow().len()];
        for (row, copy) in self.files() {
            let (kept, deleted) = &mut parts[row.group()];
            if row.marked() { deleted } else { kept }.push(copy.path);
        }
        parts.retain(|(_, deleted)| !deleted.is_empty());
        if parts.is_empty() {
            return;
        }
        if let Some((_, all)) = parts.iter().find(|(kept, _)| kept.is_empty()) {
            let text = format!(
                "Nezůstal by žádný ze stejných souborů, například {}.\n\nV každé skupině nechte aspoň jeden neoznačený.",
                all[0].to_string_lossy()
            );
            return dialogs::info(&self.window, "Hledat duplicity", &text);
        }
        let deletions: Vec<Deletion> = parts.into_iter().map(|(mut kept, deleted)| (kept.swap_remove(0), deleted)).collect();
        let number = deletions.iter().map(|(_, deleted)| deleted.len()).sum();
        let message = format!(
            "Přesunout do koše {}?\n\nObsah se předtím ještě jednou porovná s tím, co zůstane.",
            count(number, "označený soubor", "označené soubory", "označených souborů")
        );
        let weak = Rc::downgrade(self);
        dialogs::confirm(&self.window, "Přesunout do koše", &message, "Přesunout do koše", move || {
            let Some(ui) = weak.upgrade() else { return };
            let weak = Rc::downgrade(&ui);
            (ui.actions.delete)(
                deletions,
                Box::new(move |deleted| {
                    if let Some(ui) = weak.upgrade() {
                        ui.forget(deleted);
                    }
                }),
            );
        });
    }

    /// Takes deleted files out of the list.
    fn forget(self: &Rc<Self>, deleted: &HashSet<PathBuf>) {
        let mut groups = self.groups.take();
        for group in &mut groups {
            group.copies.retain(|copy| !deleted.contains(&copy.path));
        }
        groups.retain(|group| group.copies.len() > 1);
        self.show(groups);
        self.show_status("");
        self.list.grab_focus();
    }
}
