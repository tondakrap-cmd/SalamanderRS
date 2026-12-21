//! Batch rename window (Ctrl+M); the rules and the renaming itself are in `rename.rs`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::glib::{self, BoxedAnyObject};
use gtk::prelude::*;
use gtk::{gio, pango};

use crate::dialogs;
use crate::rename::{plan, LetterCase, Planned, Rules, Source, Status};

const LETTERS: [(&str, LetterCase); 5] = [
    ("Beze změny", LetterCase::Keep),
    ("malá písmena", LetterCase::Lower),
    ("VELKÁ PÍSMENA", LetterCase::Upper),
    ("První velké", LetterCase::Sentence),
    ("Každé Slovo Velké", LetterCase::Title),
];

const FIELDS: [(&str, &str); 10] = [
    ("[N]", "původní jméno"),
    ("[N1-5]", "1. až 5. znak jména ([N3-] od třetího do konce)"),
    ("[E]", "původní přípona"),
    ("[C]", "počítadlo"),
    ("[D]", "datum změny souboru, např. 2026-12-24"),
    ("[Y]", "rok"),
    ("[M]", "měsíc"),
    ("[T]", "čas, např. 18-30-00"),
    ("[P]", "jméno nadřazené složky"),
    ("[E1-3]", "1. až 3. znak přípony"),
];

struct RenameUi {
    window: gtk::Window,
    name: gtk::Entry,
    extension: gtk::Entry,
    find: gtk::Entry,
    replace: gtk::Entry,
    match_case: gtk::CheckButton,
    letters: gtk::DropDown,
    start: gtk::SpinButton,
    step: gtk::SpinButton,
    digits: gtk::SpinButton,
    rows: gio::ListStore,
    status: gtk::Label,
    accept: gtk::Button,
    sources: Vec<Source>,
    existing: HashSet<OsString>,
    remote: bool,
    plan: RefCell<Vec<Planned>>,
}

impl RenameUi {
    fn rules(&self) -> Rules {
        Rules {
            name: self.name.text().into(),
            extension: self.extension.text().into(),
            find: self.find.text().into(),
            replace: self.replace.text().into(),
            match_case: self.match_case.is_active(),
            letters: LETTERS[(self.letters.selected() as usize).min(LETTERS.len() - 1)].1,
            counter_start: self.start.value() as u64,
            counter_step: self.step.value() as u64,
            counter_digits: self.digits.value() as usize,
        }
    }

    fn update(&self) {
        let plan = plan(&self.sources, &self.rules(), &self.existing, self.remote);
        let ready = plan.iter().filter(|item| item.status == Status::Ready).count();
        let problems = plan.iter().filter(|item| matches!(item.status, Status::Problem(_))).count();
        self.status.set_text(&if problems > 0 {
            format!("Nelze přejmenovat, položek s chybou: {problems}")
        } else {
            format!("Změní se {ready} z {}", plan.len())
        });
        if problems > 0 {
            self.status.add_css_class("error");
        } else {
            self.status.remove_css_class("error");
        }
        self.accept.set_sensitive(problems == 0 && ready > 0);
        let rows: Vec<BoxedAnyObject> = plan.iter().cloned().map(BoxedAnyObject::new).collect();
        self.rows.splice(0, self.rows.n_items(), &rows);
        *self.plan.borrow_mut() = plan;
    }
}

fn text_column(title: &str, expand: bool, show: impl Fn(&Planned, &gtk::Label) + 'static) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_ellipsize(pango::EllipsizeMode::Middle);
        label.set_single_line_mode(true);
        item.downcast_ref::<gtk::ListItem>().expect("list item").set_child(Some(&label));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        if let (Some(label), Some(row)) = (item.child().and_downcast::<gtk::Label>(), item.item().and_downcast::<BoxedAnyObject>()) {
            label.set_css_classes(&[]);
            show(&row.borrow::<Planned>(), &label);
        }
    });
    let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    column.set_resizable(true);
    column.set_expand(expand);
    if !expand {
        column.set_fixed_width(220);
    }
    column
}

/// `existing` are all names in the directory. `on_accept` gets pairs of old and new paths.
pub fn open(
    parent: &gtk::ApplicationWindow,
    sources: Vec<Source>,
    existing: HashSet<OsString>,
    remote: bool,
    on_accept: impl FnOnce(Vec<(PathBuf, PathBuf)>) + 'static,
) {
    let (window, content) = dialogs::dialog_window(parent, "Hromadné přejmenování", 820);
    window.set_resizable(true);
    window.set_default_height(620);

    let grid = gtk::Grid::new();
    grid.set_row_spacing(6);
    grid.set_column_spacing(8);
    content.append(&grid);
    let label = |text: &str, target: &gtk::Widget, column: i32, row: i32| {
        let label = gtk::Label::with_mnemonic(text);
        label.set_xalign(0.0);
        label.set_mnemonic_widget(Some(target));
        grid.attach(&label, column, row, 1, 1);
    };
    let entry = |title: &str, column: i32, row: i32, text: &str| {
        let entry = gtk::Entry::new();
        entry.set_text(text);
        entry.set_hexpand(true);
        entry.set_activates_default(true);
        label(title, entry.upcast_ref(), column, row);
        grid.attach(&entry, column + 1, row, 1, 1);
        entry
    };
    let defaults = Rules::default();
    let name = entry("_Jméno:", 0, 0, &defaults.name);
    let extension = entry("Pří_pona:", 2, 0, &defaults.extension);
    let find = entry("_Najít:", 0, 1, "");
    let replace = entry("Na_hradit za:", 2, 1, "");

    name.set_width_request(260);

    let fields = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let popover = gtk::Popover::new();
    popover.set_child(Some(&fields));
    for (field, description) in FIELDS {
        let text = gtk::Label::new(Some(&format!("{field}  {description}")));
        text.set_xalign(0.0);
        let button = gtk::Button::new();
        button.set_child(Some(&text));
        button.add_css_class("flat");
        let (weak_name, weak_popover) = (name.downgrade(), popover.downgrade());
        button.connect_clicked(move |_| {
            let (Some(name), Some(popover)) = (weak_name.upgrade(), weak_popover.upgrade()) else { return };
            popover.popdown();
            name.delete_selection();
            let mut position = name.position();
            name.insert_text(field, &mut position);
            name.grab_focus_without_selecting();
            name.set_position(position);
        });
        fields.append(&button);
    }
    let insert = gtk::MenuButton::new();
    insert.set_label("Vložit pole");
    insert.set_popover(Some(&popover));
    grid.attach(&insert, 4, 0, 1, 1);
    let match_case = gtk::CheckButton::with_mnemonic("_Rozlišovat velikost");
    grid.attach(&match_case, 4, 1, 1, 1);

    let letters = gtk::DropDown::from_strings(&LETTERS.map(|(title, _)| title));
    label("_Písmena:", letters.upcast_ref(), 0, 2);
    grid.attach(&letters, 1, 2, 1, 1);
    let counter = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let spin = |title: &str, minimum: f64, maximum: f64| {
        let spin = gtk::SpinButton::with_range(minimum, maximum, 1.0);
        spin.set_value(1.0);
        spin.set_width_chars(4);
        spin.set_max_width_chars(4);
        let label = gtk::Label::with_mnemonic(title);
        label.set_mnemonic_widget(Some(&spin));
        counter.append(&label);
        counter.append(&spin);
        spin
    };
    let start = spin("o_d", 0.0, 1e9);
    let step = spin("p_o", 1.0, 1e6);
    let digits = spin("čís_lic", 1.0, 12.0);
    // Enough digits for the names to sort by number.
    digits.set_value(sources.len().to_string().len() as f64);
    let counter_label = gtk::Label::new(Some("Počítadlo [C]:"));
    counter_label.set_xalign(0.0);
    grid.attach(&counter_label, 2, 2, 1, 1);
    grid.attach(&counter, 3, 2, 2, 1);

    let rows = gio::ListStore::new::<BoxedAnyObject>();
    let view = gtk::ColumnView::new(Some(gtk::NoSelection::new(Some(rows.clone()))));
    view.set_show_row_separators(true);
    view.append_column(&text_column("Původní jméno", true, |item, label| {
        label.set_text(&item.old.to_string_lossy());
    }));
    view.append_column(&text_column("Nové jméno", true, |item, label| {
        label.set_text(&item.new);
        label.set_css_classes(match item.status {
            Status::Unchanged => &["dim-label"],
            Status::Ready => &[],
            Status::Problem(_) => &["error"],
        });
    }));
    view.append_column(&text_column("Stav", false, |item, label| match &item.status {
        Status::Unchanged => {
            label.set_text("beze změny");
            label.set_css_classes(&["dim-label"]);
        }
        Status::Ready => label.set_text(""),
        Status::Problem(problem) => {
            label.set_text(problem);
            label.set_css_classes(&["error"]);
        }
    }));
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&view));
    content.append(&scrolled);

    let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_hexpand(true);
    let cancel = gtk::Button::with_label("Zrušit");
    let accept = gtk::Button::with_label("Přejmenovat");
    accept.add_css_class("suggested-action");
    bottom.append(&status);
    bottom.append(&cancel);
    bottom.append(&accept);
    content.append(&bottom);
    window.set_default_widget(Some(&accept));

    let ui = Rc::new(RenameUi {
        window: window.clone(),
        name,
        extension,
        find,
        replace,
        match_case,
        letters,
        start,
        step,
        digits,
        rows,
        status,
        accept,
        sources,
        existing,
        remote,
        plan: RefCell::new(Vec::new()),
    });
    let changed = |ui: &Rc<RenameUi>| {
        let weak = Rc::downgrade(ui);
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.update();
            }
        }
    };
    for entry in [&ui.name, &ui.extension, &ui.find, &ui.replace] {
        let update = changed(&ui);
        entry.connect_changed(move |_| update());
    }
    for spin in [&ui.start, &ui.step, &ui.digits] {
        let update = changed(&ui);
        spin.connect_value_changed(move |_| update());
    }
    let update = changed(&ui);
    ui.match_case.connect_toggled(move |_| update());
    let update = changed(&ui);
    ui.letters.connect_selected_notify(move |_| update());

    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let on_accept = RefCell::new(Some(on_accept));
    let weak = Rc::downgrade(&ui);
    ui.accept.connect_clicked(move |_| {
        let Some(ui) = weak.upgrade() else { return };
        let pairs: Vec<_> = ui
            .plan
            .borrow()
            .iter()
            .filter(|item| item.status == Status::Ready)
            .map(|item| (item.source.clone(), item.source.with_file_name(&item.new)))
            .collect();
        ui.window.close();
        if let Some(on_accept) = on_accept.borrow_mut().take() {
            on_accept(pairs);
        }
    });

    ui.update();
    window.present();
    ui.name.grab_focus();
    // The window owns its state until it is closed.
    let owned = RefCell::new(Some(ui));
    window.connect_close_request(move |_| {
        let ui = owned.borrow_mut().take();
        glib::idle_add_local_once(move || drop(ui));
        glib::Propagation::Proceed
    });
}
