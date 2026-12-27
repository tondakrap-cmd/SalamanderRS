//! Dialogs for databases: where and how to back them up, and the program that does it.

use std::path::{Path, PathBuf};

use gtk::prelude::*;

use crate::remote_ui::{buttons, close_on_escape, dialog, label, note};
use crate::sql::backup::Format;

pub struct BackupOptions {
    pub dest: PathBuf,
    pub format: Format,
    pub overwrite: bool,
}

pub fn backup_dialog(parent: &gtk::ApplicationWindow, message: &str, dest: &Path, on_confirm: impl Fn(BackupOptions) + 'static) {
    let (window, content) = dialog(parent, "Zálohovat databázi", 560);
    content.append(&label(message));
    let entry = gtk::Entry::new();
    entry.set_text(&dest.to_string_lossy());
    entry.set_activates_default(true);
    content.append(&entry);
    let formats = gtk::DropDown::from_strings(&Format::ALL.map(Format::label));
    let format_label = gtk::Label::with_mnemonic("_Formát:");
    format_label.set_mnemonic_widget(Some(&formats));
    formats.set_hexpand(true);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.append(&format_label);
    row.append(&formats);
    content.append(&row);
    let overwrite = gtk::CheckButton::with_mnemonic("_Přepsat existující soubory");
    content.append(&overwrite);
    content.append(&note(
        "Databáze bude složka a tabulka soubor. CSV nezachová strukturu, klíče ani pohledy, \
         proto jako záloha nestačí.",
    ));
    let (buttons_row, cancel, confirm) = buttons(&window, "Zá_lohovat");
    content.append(&buttons_row);
    close_on_escape(&window);
    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let weak = window.downgrade();
    let focus = entry.clone();
    confirm.connect_clicked(move |_| {
        let Some(window) = weak.upgrade().filter(|window| window.is_visible()) else { return };
        let options = BackupOptions {
            dest: PathBuf::from(entry.text().as_str()),
            format: Format::ALL[formats.selected() as usize],
            overwrite: overwrite.is_active(),
        };
        window.close();
        on_confirm(options);
    });
    window.present();
    focus.grab_focus();
}

/// Page of the settings; the path is the state of the action `win.dump-program`. The window
/// has actions of the main one.
pub fn settings_page(window: &gtk::Window, parent: &gtk::ApplicationWindow) -> gtk::Widget {
    const ACTION: &str = "dump-program";
    let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
    page.set_margin_start(6);
    let heading = gtk::Label::new(None);
    heading.set_markup("<b>Program pro zálohu MariaDB a MySQL</b>");
    heading.set_xalign(0.0);
    page.append(&heading);
    let entry = gtk::Entry::new();
    entry.set_hexpand(true);
    entry.set_placeholder_text(Some("najde se sám"));
    let current = parent.action_state(ACTION).and_then(|state| state.get::<String>());
    entry.set_text(&current.unwrap_or_default());
    let browse = gtk::Button::with_label("…");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_margin_start(12);
    row.append(&entry);
    row.append(&browse);
    page.append(&row);
    let hint = note(
        "Cesta k mariadb-dump nebo mysqldump. Potřebuje ho jen záloha do SQL (F5 z databázového \
         serveru); instaluje se s klientskými programy MariaDB nebo MySQL. Obnova používá program \
         mariadb nebo mysql, který bývá ve stejné složce.",
    );
    hint.set_margin_start(12);
    page.append(&hint);
    let heading = gtk::Label::new(None);
    heading.set_markup("<b>Obnova ze zálohy</b>");
    heading.set_xalign(0.0);
    heading.set_margin_top(12);
    page.append(&heading);
    let protect = gtk::CheckButton::with_label("Při obnově nepřepisovat existující databázi");
    protect.set_action_name(Some("win.protect-databases"));
    protect.set_margin_start(12);
    page.append(&protect);
    let hint = note(
        "Obnovit pak jde jen pod jménem, které na serveru ještě není. Bez této volby se program před \
         přepsáním zeptá; tabulky ze zálohy nahradí stejnojmenné a nejde to vrátit.",
    );
    hint.set_margin_start(40);
    page.append(&hint);
    let weak_parent = parent.downgrade();
    entry.connect_changed(move |entry| {
        if let Some(parent) = weak_parent.upgrade() {
            parent.change_action_state(ACTION, &entry.text().trim().to_variant());
        }
    });
    let weak_window = window.downgrade();
    browse.connect_clicked(move |_| {
        let Some(window) = weak_window.upgrade() else { return };
        let chooser = gtk::FileDialog::builder().title("Program pro zálohu").modal(true).build();
        let entry = entry.clone();
        chooser.open(Some(&window), gtk::gio::Cancellable::NONE, move |result| {
            if let Some(path) = result.ok().and_then(|file| file.path()) {
                entry.set_text(&path.to_string_lossy());
            }
        });
    });
    page.upcast()
}
