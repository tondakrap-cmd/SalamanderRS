//! Dialogs for remote servers: server manager and editor, ssh prompts (password, host key)
//! and the password vault (create, unlock, change master password).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;

use crate::names::Typed;
use crate::remote::servers::{self, AuthMethod, Protocol, Server, Tls};
use crate::sodium::Secret;
use crate::stored::StoredFile;
use crate::vault::{self, Vault};

pub(crate) fn dialog(parent: &impl IsA<gtk::Window>, title: &str, width: i32) -> (gtk::Window, gtk::Box) {
    let window = gtk::Window::builder()
        .transient_for(parent)
        .modal(true)
        .title(title)
        .default_width(width)
        .resizable(false)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    window.set_child(Some(&content));
    (window, content)
}

pub(crate) fn label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label
}

pub(crate) fn note(text: &str) -> gtk::Label {
    let label = label(text);
    label.add_css_class("dim-label");
    label
}

pub(crate) fn buttons(window: &gtk::Window, confirm_label: &str) -> (gtk::Box, gtk::Button, gtk::Button) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_mnemonic("_Zrušit");
    let confirm = gtk::Button::with_mnemonic(confirm_label);
    confirm.add_css_class("suggested-action");
    row.append(&cancel);
    row.append(&confirm);
    window.set_default_widget(Some(&confirm));
    (row, cancel, confirm)
}

/// Secret text from a password entry. The GTK buffer cannot be wiped, but it is cleared
/// right away and our copy is wiped when dropped.
fn take_secret(entry: &gtk::PasswordEntry) -> Secret {
    let secret = Secret::from_str(&entry.text());
    entry.set_text("");
    secret
}

fn password_entry() -> gtk::PasswordEntry {
    let entry = gtk::PasswordEntry::new();
    entry.set_show_peek_icon(true);
    entry.set_activates_default(true);
    entry.set_hexpand(true);
    entry
}

/// Calls `done` exactly once, also when the window is closed with Esc or the title bar.
fn once<T: 'static>(done: impl FnOnce(Option<T>) + 'static) -> Rc<RefCell<Option<Box<dyn FnOnce(Option<T>)>>>> {
    Rc::new(RefCell::new(Some(Box::new(done))))
}

fn finish<T>(callback: &Rc<RefCell<Option<Box<dyn FnOnce(Option<T>)>>>>, value: Option<T>) {
    if let Some(callback) = callback.borrow_mut().take() {
        callback(value);
    }
}

pub(crate) fn close_on_escape(window: &gtk::Window) {
    let keys = gtk::EventControllerKey::new();
    let weak = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(keys);
}

/// Asks for a password or passphrase requested by ssh. `offer_save` shows the
/// "save to vault" check box with the given default.
pub fn ask_secret(
    parent: &impl IsA<gtk::Window>,
    title: &str,
    message: &str,
    offer_save: Option<bool>,
    done: impl FnOnce(Option<(Secret, bool)>) + 'static,
) {
    let (window, content) = dialog(parent, title, 460);
    content.append(&label(message));
    let entry = password_entry();
    content.append(&entry);
    let save = gtk::CheckButton::with_mnemonic("_Uložit heslo do šifrovaného trezoru");
    if let Some(default) = offer_save {
        save.set_active(default);
        content.append(&save);
    }
    let (row, cancel, confirm) = buttons(&window, "_Přihlásit");
    content.append(&row);
    close_on_escape(&window);

    let callback = once(done);
    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    {
        let callback = Rc::clone(&callback);
        let weak = window.downgrade();
        let entry = entry.clone();
        confirm.connect_clicked(move |_| {
            let secret = take_secret(&entry);
            finish(&callback, Some((secret, offer_save.is_some() && save.is_active())));
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });
    }
    window.connect_close_request(move |_| {
        finish(&callback, None);
        glib::Propagation::Proceed
    });
    window.present();
    entry.grab_focus();
}

/// Shows ssh's unknown-host message (with the key fingerprint) and asks for trust.
pub fn confirm_host_key(parent: &impl IsA<gtk::Window>, message: &str, done: impl FnOnce(bool) + 'static) {
    let (window, content) = dialog(parent, "Neznámý server", 620);
    let heading = label("Server zatím není mezi známými (known_hosts). Ověřte otisk klíče, \
        např. u správce serveru, než mu budete důvěřovat.");
    heading.add_css_class("heading");
    content.append(&heading);
    let text = gtk::Label::new(Some(message.trim()));
    text.set_xalign(0.0);
    text.set_wrap(true);
    text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    text.set_selectable(true);
    text.add_css_class("monospace");
    content.append(&text);
    let (row, cancel, confirm) = buttons(&window, "_Důvěřovat a připojit");
    // Trusting a new key must be a deliberate click, so Enter does not confirm.
    window.set_default_widget(None::<&gtk::Widget>);
    content.append(&row);
    close_on_escape(&window);
    let callback = once(move |value: Option<bool>| done(value.unwrap_or(false)));
    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    {
        let callback = Rc::clone(&callback);
        let weak = window.downgrade();
        confirm.connect_clicked(move |_| {
            finish(&callback, Some(true));
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });
    }
    window.connect_close_request(move |_| {
        finish(&callback, Some(false));
        glib::Propagation::Proceed
    });
    window.present();
    cancel.grab_focus();
    text.select_region(0, 0);
}

/// Creates the vault: asks for a new master password twice.
pub fn create_vault(parent: &impl IsA<gtk::Window>, done: impl FnOnce(Option<Secret>) + 'static) {
    new_master_dialog(
        parent,
        "Nový trezor hesel",
        "Hesla k serverům se ukládají zašifrovaná (Argon2id + XChaCha20-Poly1305) a odemykají \
         se hlavním heslem. Hlavní heslo se nikam neukládá a nelze je obnovit — při jeho \
         ztrátě je nutné hesla k serverům zadat znovu.",
        done,
    );
}

pub fn new_master_dialog(
    parent: &impl IsA<gtk::Window>,
    title: &str,
    explanation: &str,
    done: impl FnOnce(Option<Secret>) + 'static,
) {
    let (window, content) = dialog(parent, title, 480);
    content.append(&note(explanation));
    let grid = gtk::Grid::new();
    grid.set_row_spacing(6);
    grid.set_column_spacing(8);
    let first = password_entry();
    let second = password_entry();
    for (row, (text, entry)) in [("_Hlavní heslo:", &first), ("_Znovu:", &second)].into_iter().enumerate() {
        let caption = gtk::Label::with_mnemonic(text);
        caption.set_xalign(0.0);
        caption.set_mnemonic_widget(Some(entry));
        grid.attach(&caption, 0, row as i32, 1, 1);
        grid.attach(entry, 1, row as i32, 1, 1);
    }
    content.append(&grid);
    let status = note(&format!("Alespoň {} znaků; doporučena delší věta.", vault::MIN_MASTER_LENGTH));
    content.append(&status);
    let (row, cancel, confirm) = buttons(&window, "_Vytvořit");
    content.append(&row);
    close_on_escape(&window);
    let callback = once(done);
    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    {
        let callback = Rc::clone(&callback);
        let weak = window.downgrade();
        let (first, second) = (first.clone(), second.clone());
        confirm.connect_clicked(move |_| {
            let a = Secret::from_str(&first.text());
            let b = Secret::from_str(&second.text());
            if a.as_bytes().len() < vault::MIN_MASTER_LENGTH {
                status.set_text(&format!("Hlavní heslo musí mít alespoň {} znaků.", vault::MIN_MASTER_LENGTH));
                return;
            }
            if !crate::sodium::equal(a.as_bytes(), b.as_bytes()) {
                status.set_text("Hesla se neshodují.");
                return;
            }
            first.set_text("");
            second.set_text("");
            finish(&callback, Some(a));
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });
    }
    window.connect_close_request(move |_| {
        finish(&callback, None);
        glib::Propagation::Proceed
    });
    window.present();
    first.grab_focus();
}

/// Asks for the master password. `error` is shown after a failed attempt.
pub fn unlock_vault(parent: &impl IsA<gtk::Window>, error: Option<&str>, done: impl FnOnce(Option<Secret>) + 'static) {
    let (window, content) = dialog(parent, "Odemknout trezor hesel", 420);
    content.append(&label("Zadejte hlavní heslo trezoru:"));
    let entry = password_entry();
    content.append(&entry);
    if let Some(error) = error {
        let message = label(error);
        message.add_css_class("error");
        content.append(&message);
    }
    let (row, cancel, confirm) = buttons(&window, "_Odemknout");
    content.append(&row);
    close_on_escape(&window);
    let callback = once(done);
    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    {
        let callback = Rc::clone(&callback);
        let weak = window.downgrade();
        let entry = entry.clone();
        confirm.connect_clicked(move |_| {
            finish(&callback, Some(take_secret(&entry)));
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });
    }
    window.connect_close_request(move |_| {
        finish(&callback, None);
        glib::Propagation::Proceed
    });
    window.present();
    entry.grab_focus();
}

/// Result of the server editor.
pub struct EditedServer {
    pub server: Server,
    /// New password to store (only when "save password" is on and something was typed).
    pub password: Option<Secret>,
    pub forget_password: bool,
}

/// Whether the password stored for `before` must go when the server is saved as `after`. That of
/// another server or user would be sent to the new one without asking. It goes also when a new one
/// was typed, because the user may then leave the vault locked, and when none is known of, because
/// the vault may only have been unreadable for a while.
fn must_forget(before: &Server, after: &Server) -> bool {
    let is_new = before.host.is_empty();
    !is_new && (!after.same_target(before) || before.save_password && !after.save_password)
}

/// Saves the changed list and only then uses it.
fn change_list(
    servers: &RefCell<Vec<Server>>,
    change: impl FnOnce(&mut Vec<Server>),
    save: impl FnOnce(&[Server]) -> Result<(), String>,
) -> Result<(), String> {
    let mut list = servers.borrow().clone();
    change(&mut list);
    save(&list)?;
    servers.replace(list);
    Ok(())
}

/// Saves an edited server. The password goes first, so that the new address is never saved
/// together with the old one. After a failure a new password must not be stored, either.
fn save_edited(
    servers: &RefCell<Vec<Server>>,
    edited: &EditedServer,
    forget: impl FnOnce(&Server) -> Result<(), String>,
    save: impl FnOnce(&[Server]) -> Result<(), String>,
) -> Result<(), String> {
    if edited.forget_password {
        forget(&edited.server).map_err(|error| format!("Změny serveru se neuložily, protože nejde smazat jeho heslo: {error}"))?;
    }
    let server = edited.server.clone();
    let change = |list: &mut Vec<Server>| {
        match list.iter_mut().find(|known| known.id == server.id) {
            Some(existing) => *existing = server,
            None => list.push(server),
        }
        list.sort_by_key(|server| server.display_name().to_lowercase());
    };
    change_list(servers, change, save)
}

pub fn edit_server(
    parent: &impl IsA<gtk::Window>,
    server: Server,
    has_stored_password: bool,
    done: impl FnOnce(EditedServer) + 'static,
) {
    let creating = server.host.is_empty();
    let is_database = server.protocol == Protocol::MySql;
    let title = match (is_database, creating) {
        (false, true) => "Nový server",
        (false, false) => "Upravit server",
        (true, true) => "Nová databáze",
        (true, false) => "Upravit databázi",
    };
    let (window, content) = dialog(parent, title, 560);
    let grid = gtk::Grid::new();
    grid.set_row_spacing(6);
    grid.set_column_spacing(8);
    let mut row = 0;
    let mut add = |caption: &str, widget: &gtk::Widget| {
        let text = gtk::Label::with_mnemonic(caption);
        text.set_xalign(0.0);
        text.set_mnemonic_widget(Some(widget));
        widget.set_hexpand(true);
        grid.attach(&text, 0, row, 1, 1);
        grid.attach(widget, 1, row, 1, 1);
        row += 1;
    };
    let entry = |text: &str, placeholder: &str| {
        let entry = gtk::Entry::new();
        entry.set_text(text);
        entry.set_placeholder_text(Some(placeholder));
        entry.set_activates_default(true);
        entry
    };
    let name = entry(&server.name, "např. Produkční web");
    let host = entry(&server.host, if is_database { "adresa serveru MariaDB nebo MySQL" } else { "adresa nebo jméno z ~/.ssh/config" });
    let port = gtk::SpinButton::with_range(1.0, 65535.0, 1.0);
    port.set_value(f64::from(server.port));
    let user = entry(&server.user, "uživatel na serveru");
    let labels: Vec<&str> = AuthMethod::ALL.iter().map(|method| method.label()).collect();
    let auth = gtk::DropDown::from_strings(&labels);
    auth.set_selected(AuthMethod::ALL.iter().position(|method| *method == server.auth).unwrap_or(0) as u32);
    let tls = gtk::DropDown::from_strings(&Tls::ALL.map(Tls::label));
    tls.set_selected(Tls::ALL.iter().position(|tls| *tls == server.tls).unwrap_or(0) as u32);
    let identity_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let identity = entry(
        &server.identity.as_deref().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
        if is_database { "soubor .pem, když ho nevydala veřejná autorita (nepovinné)" } else { "~/.ssh/id_ed25519 (nepovinné)" },
    );
    identity.set_hexpand(true);
    let browse = gtk::Button::with_label("…");
    identity_row.append(&identity);
    identity_row.append(&browse);
    let dir = entry(&server.initial_dir, if is_database { "všechny databáze" } else { "domovský adresář" });
    let options = entry(&server.options, "např. -o ProxyJump=bastion");
    add("_Název:", name.upcast_ref());
    add("_Server:", host.upcast_ref());
    add("_Port:", port.upcast_ref());
    add("_Uživatel:", user.upcast_ref());
    if is_database {
        add("_Databáze:", dir.upcast_ref());
        add("Ši_frování:", tls.upcast_ref());
        add("_Certifikát CA:", identity_row.upcast_ref());
    } else {
        add("_Ověření:", auth.upcast_ref());
        add("_Klíč:", identity_row.upcast_ref());
        add("_Adresář:", dir.upcast_ref());
        add("_Volby SSH:", options.upcast_ref());
    }
    content.append(&grid);

    let save = gtk::CheckButton::with_mnemonic("Ukládat _heslo do šifrovaného trezoru");
    save.set_active(server.save_password);
    content.append(&save);
    let password = password_entry();
    password.set_placeholder_text(Some(if has_stored_password {
        "uloženo; vyplňte pro změnu, nebo když měníte server či uživatele"
    } else {
        "nepovinné; jinak se zeptá při připojení"
    }));
    password.set_sensitive(server.save_password);
    let password_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let password_label = gtk::Label::with_mnemonic("Hes_lo:");
    password_label.set_mnemonic_widget(Some(&password));
    password_row.append(&password_label);
    password_row.append(&password);
    content.append(&password_row);
    let forget = gtk::CheckButton::with_mnemonic("_Smazat uložené heslo");
    if has_stored_password {
        content.append(&forget);
    }
    {
        let password = password.clone();
        save.connect_toggled(move |check| password.set_sensitive(check.is_active()));
    }
    content.append(&note(if is_database {
        "Program z databáze jen čte. K procházení a záloze dat stačí účet s právy SELECT a SHOW VIEW, \
         která nic změnit nedovolí. Triggery a události server ukáže jen účtu s právy TRIGGER a EVENT; \
         ta je ale dovolují i měnit. Co účet nevidí, v záloze nebude, stejně jako většinou procedury."
    } else {
        "Přihlášení klíčem a ssh-agent fungují automaticky, stejně jako nastavení z ~/.ssh/config. \
         Při prvním připojení se zobrazí otisk klíče serveru k potvrzení."
    }));
    let status = note("");
    content.append(&status);
    let (buttons_row, cancel, confirm) = buttons(&window, "_Uložit");
    content.append(&buttons_row);
    close_on_escape(&window);

    {
        let window = window.clone();
        let identity = identity.clone();
        browse.connect_clicked(move |_| {
            let title = if is_database { "Certifikát autority" } else { "Soukromý klíč" };
            let chooser = gtk::FileDialog::builder().title(title).modal(true).build();
            if let Some(ssh) = crate::portable::home_dir().map(|home| home.join(".ssh")).filter(|_| !is_database) {
                chooser.set_initial_folder(Some(&gtk::gio::File::for_path(ssh)));
            }
            let identity = identity.clone();
            chooser.open(Some(&window), gtk::gio::Cancellable::NONE, move |result| {
                if let Ok(file) = result {
                    if let Some(path) = file.path() {
                        identity.set_text(&path.to_string_lossy());
                    }
                }
            });
        });
    }
    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let done = Rc::new(RefCell::new(Some(done)));
    let weak = window.downgrade();
    let focus = if creating { host.clone() } else { name.clone() };
    confirm.connect_clicked(move |_| {
        let identity_text = identity.text().trim().to_owned();
        let identity_path = (!identity_text.is_empty()).then(|| {
            identity_text
                .strip_prefix("~/")
                .and_then(|rest| crate::portable::home_dir().map(|home| home.join(rest)))
                .unwrap_or_else(|| PathBuf::from(&identity_text))
        });
        let edited = Server {
            id: server.id.clone(),
            name: name.text().trim().to_owned(),
            host: host.text().trim().to_owned(),
            port: port.value() as u16,
            user: user.text().trim().to_owned(),
            auth: AuthMethod::ALL[auth.selected() as usize],
            identity: identity_path,
            initial_dir: dir.text().trim().to_owned(),
            options: options.text().trim().to_owned(),
            save_password: save.is_active(),
            tls: Tls::ALL[tls.selected() as usize],
            ..server.clone()
        };
        if let Err(error) = edited.validate() {
            status.set_text(&error);
            return;
        }
        let typed = take_secret(&password);
        let result = EditedServer {
            password: (edited.save_password && !typed.is_empty()).then_some(typed),
            forget_password: forget.is_active()
                || has_stored_password && !edited.save_password
                || must_forget(&server, &edited),
            server: edited,
        };
        if let Some(window) = weak.upgrade() {
            window.close();
        }
        if let Some(done) = done.borrow_mut().take() {
            done(result);
        }
    });
    window.present();
    focus.grab_focus();
}

/// Callbacks of the server manager, implemented by the main window.
pub struct ManagerActions {
    pub connect: Box<dyn Fn(Server)>,
    pub saved: Box<dyn Fn(&Server, Option<Secret>)>,
    pub forget_password: Box<dyn Fn(&Server) -> Result<(), String>>,
    pub deleted: Box<dyn Fn(&Server)>,
    pub vault: Box<dyn Fn() -> Option<Vault>>,
}

/// Every word of the filter is in the name or the address of the server; `ssh` and `sql` mean its
/// kind.
fn passes(server: &Server, filter: &str) -> bool {
    let text = format!("{}\n{}", server.display_name(), server.label()).to_lowercase();
    filter.split_whitespace().all(|word| match word.to_lowercase().as_str() {
        "sql" => server.protocol == Protocol::MySql,
        "ssh" => server.protocol != Protocol::MySql,
        _ => {
            let word = Typed::new(word);
            word.seen(&text).contains(&word.text)
        }
    })
}

/// Ctrl+F leads to the filter. There Enter connects, arrows choose the server and Esc first
/// clears the text.
fn install_filter_keys(window: &gtk::Window, filter: &gtk::SearchEntry, list: &gtk::ListBox, connect: Rc<dyn Fn()>) {
    use gtk::gdk::{Key, ModifierType};
    let focus_list = {
        let list = list.downgrade();
        move || {
            let Some(row) = list.upgrade().and_then(|list| list.selected_row()) else { return false };
            row.grab_focus()
        }
    };
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = filter.downgrade();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let Some(filter) = weak.upgrade() else { return glib::Propagation::Proceed };
        match key {
            Key::Escape if !filter.text().is_empty() => filter.set_text(""),
            Key::Return | Key::KP_Enter => connect(),
            Key::Down | Key::KP_Down if modifiers.is_empty() => {
                if !focus_list() {
                    filter.error_bell();
                }
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    filter.add_controller(keys);

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = filter.downgrade();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let Some(filter) = weak.upgrade().filter(|_| matches!(key, Key::f | Key::F) && modifiers.contains(ModifierType::CONTROL_MASK)) else {
            return glib::Propagation::Proceed;
        };
        filter.grab_focus();
        filter.select_region(0, -1);
        glib::Propagation::Stop
    });
    window.add_controller(keys);
}

/// Server database window: list, connect, add, edit, duplicate, delete.
pub fn server_manager(parent: &gtk::ApplicationWindow, actions: ManagerActions) {
    let window = gtk::Window::builder()
        .transient_for(parent)
        .modal(true)
        .title("Vzdálené servery")
        .default_width(720)
        .default_height(440)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    window.set_child(Some(&content));
    let filter = gtk::SearchEntry::new();
    filter.set_placeholder_text(Some("Filtr (Ctrl+F): název, adresa, ssh, sql"));
    filter.set_tooltip_text(Some("Ukáže jen servery, které obsahují všechna zadaná slova. Slovo ssh nebo sql vybere druh serveru. Enter připojí vybraný server, Esc filtr zruší."));
    content.append(&filter);
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Browse);
    let nothing = gtk::Label::new(Some("Žádný server"));
    nothing.add_css_class("dim-label");
    nothing.set_margin_top(12);
    nothing.set_margin_bottom(12);
    list.set_placeholder(Some(&nothing));
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&list));
    let frame = gtk::Frame::new(None);
    frame.set_child(Some(&scrolled));
    content.append(&frame);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let connect = gtk::Button::with_mnemonic("_Připojit");
    connect.add_css_class("suggested-action");
    let add = gtk::Button::with_mnemonic("_Nový SSH…");
    let add_database = gtk::Button::with_mnemonic("Nová _databáze…");
    let edit = gtk::Button::with_mnemonic("_Upravit…");
    let duplicate = gtk::Button::with_mnemonic("Dup_likovat");
    let delete = gtk::Button::with_mnemonic("_Smazat");
    let close = gtk::Button::with_mnemonic("Za_vřít");
    close.set_hexpand(true);
    close.set_halign(gtk::Align::End);
    for button in [&connect, &add, &add_database, &edit, &duplicate, &delete, &close] {
        row.append(button);
    }
    content.append(&row);
    content.append(&note(
        "Enter připojí vybraný server do aktivního panelu. Hesla jsou jen v šifrovaném trezoru; \
         práce se servery se zapisuje do logu (Vzdálené → Log vzdálených operací).",
    ));
    close_on_escape(&window);

    let (file, known) = StoredFile::open(servers::default_path(), servers::read);
    let servers = Rc::new(RefCell::new(known));
    let actions = Rc::new(actions);
    let refresh: Rc<dyn Fn(Option<&str>)> = {
        let list = list.downgrade();
        let servers = Rc::clone(&servers);
        let actions = Rc::clone(&actions);
        let filter = filter.downgrade();
        Rc::new(move |select: Option<&str>| {
            let (Some(list), Some(filter)) = (list.upgrade(), filter.upgrade()) else { return };
            // A server just added or changed is to be seen.
            let shown = |server: &&Server| passes(server, &filter.text());
            if servers.borrow().iter().any(|server| select == Some(server.id.as_str()) && !shown(&server)) {
                // Calls this again.
                filter.set_text("");
            }
            list.remove_all();
            let vault = (actions.vault)();
            let mut selected_row = None;
            for server in servers.borrow().iter().filter(shown) {
                let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                line.set_margin_top(4);
                line.set_margin_bottom(4);
                line.set_margin_start(6);
                line.append(&gtk::Image::from_icon_name(server.protocol.icon()));
                let texts = gtk::Box::new(gtk::Orientation::Vertical, 0);
                let title = gtk::Label::new(Some(&server.display_name()));
                title.set_xalign(0.0);
                let mut detail_text = match server.protocol {
                    Protocol::MySql => format!("{} — databáze MariaDB / MySQL", server.label()),
                    _ => format!("{} — {}", server.label(), server.auth.label()),
                };
                if vault.as_ref().is_some_and(|vault| vault.contains(&server.id)) {
                    detail_text.push_str(" — heslo v trezoru");
                }
                let detail = gtk::Label::new(Some(&detail_text));
                detail.set_xalign(0.0);
                detail.add_css_class("dim-label");
                detail.add_css_class("caption");
                texts.append(&title);
                texts.append(&detail);
                line.append(&texts);
                let item = gtk::ListBoxRow::new();
                item.set_child(Some(&line));
                item.set_widget_name(&server.id);
                list.append(&item);
                if select == Some(server.id.as_str()) {
                    selected_row = Some(item);
                }
            }
            if let Some(item) = selected_row.or_else(|| list.row_at_index(0)) {
                list.select_row(Some(&item));
            }
        })
    };
    refresh(None);
    {
        let refresh = Rc::clone(&refresh);
        // Not `search-changed`, which comes only after a pause in typing.
        filter.connect_changed(move |_| refresh(None));
    }

    let selected = {
        let list = list.downgrade();
        let servers = Rc::clone(&servers);
        Rc::new(move || -> Option<Server> {
            let id = list.upgrade()?.selected_row()?.widget_name().to_string();
            servers.borrow().iter().find(|server| server.id == id).cloned()
        })
    };
    let save = Rc::new(move |list: &[Server]| servers::save(&file, list));
    let report = {
        let window = window.downgrade();
        Rc::new(move |error: String| {
            if let Some(window) = window.upgrade() {
                gtk::AlertDialog::builder().modal(true).message(error).build().show(Some(&window));
            }
        })
    };
    let open_editor = {
        let window = window.downgrade();
        let servers = Rc::clone(&servers);
        let refresh = Rc::clone(&refresh);
        let (save, report) = (Rc::clone(&save), Rc::clone(&report));
        let actions = Rc::clone(&actions);
        Rc::new(move |server: Server| {
            let Some(window) = window.upgrade() else { return };
            let has_password = (actions.vault)().is_some_and(|vault| vault.contains(&server.id));
            let servers = Rc::clone(&servers);
            let refresh = Rc::clone(&refresh);
            let (save, report) = (Rc::clone(&save), Rc::clone(&report));
            let actions = Rc::clone(&actions);
            edit_server(&window, server, has_password, move |edited| {
                if let Err(error) = save_edited(&servers, &edited, |server| (actions.forget_password)(server), |list| save(list)) {
                    return report(error);
                }
                (actions.saved)(&edited.server, edited.password);
                refresh(Some(&edited.server.id));
            });
        })
    };

    {
        let selected = Rc::clone(&selected);
        let actions = Rc::clone(&actions);
        let weak = window.downgrade();
        let do_connect: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(server) = selected() {
                if let Some(window) = weak.upgrade() {
                    window.close();
                }
                (actions.connect)(server);
            }
        });
        let again = Rc::clone(&do_connect);
        connect.connect_clicked(move |_| again());
        install_filter_keys(&window, &filter, &list, Rc::clone(&do_connect));
        list.connect_row_activated(move |_, _| do_connect());
    }
    {
        let open_editor = Rc::clone(&open_editor);
        add.connect_clicked(move |_| open_editor(Server::new()));
    }
    {
        let open_editor = Rc::clone(&open_editor);
        add_database.connect_clicked(move |_| {
            let protocol = Protocol::MySql;
            open_editor(Server { protocol, port: protocol.port(), user: String::new(), ..Server::new() })
        });
    }
    {
        let open_editor = Rc::clone(&open_editor);
        let selected = Rc::clone(&selected);
        edit.connect_clicked(move |_| {
            if let Some(server) = selected() {
                open_editor(server);
            }
        });
    }
    {
        let open_editor = Rc::clone(&open_editor);
        let selected = Rc::clone(&selected);
        duplicate.connect_clicked(move |_| {
            if let Some(server) = selected() {
                let mut copy = server.clone();
                copy.id = Server::new().id;
                copy.name = format!("{} (kopie)", server.display_name());
                open_editor(copy);
            }
        });
    }
    {
        let selected = Rc::clone(&selected);
        let servers = Rc::clone(&servers);
        let refresh = Rc::clone(&refresh);
        let (save, report) = (Rc::clone(&save), Rc::clone(&report));
        let actions = Rc::clone(&actions);
        let weak = window.downgrade();
        delete.connect_clicked(move |_| {
            let (Some(server), Some(window)) = (selected(), weak.upgrade()) else { return };
            let servers = Rc::clone(&servers);
            let refresh = Rc::clone(&refresh);
            let (save, report) = (Rc::clone(&save), Rc::clone(&report));
            let actions = Rc::clone(&actions);
            let alert = gtk::AlertDialog::builder()
                .modal(true)
                .message(format!("Smazat server {}?", server.display_name()))
                .detail("Smaže se i jeho uložené heslo v trezoru.")
                .buttons(["Zrušit", "Smazat"])
                .cancel_button(0)
                .default_button(0)
                .build();
            alert.choose(Some(&window), gtk::gio::Cancellable::NONE, move |choice| {
                if choice == Ok(1) {
                    if let Err(error) = change_list(&servers, |list| list.retain(|item| item.id != server.id), |list| save(list)) {
                        return report(error);
                    }
                    (actions.deleted)(&server);
                    refresh(None);
                }
            });
        });
    }
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    window.present();
    list.grab_focus();
    if let Some(row) = list.selected_row() {
        row.grab_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_password_stays_only_with_its_server() {
        let before = Server { host: "a.example".to_owned(), user: "me".to_owned(), save_password: true, ..Server::new() };
        assert!(!must_forget(&before, &Server { name: "Jiný název".to_owned(), ..before.clone() }));
        assert!(must_forget(&before, &Server { save_password: false, ..before.clone() }));
        assert!(must_forget(&before, &Server { host: "b.example".to_owned(), ..before.clone() }));
        assert!(must_forget(&before, &Server { port: 2222, ..before.clone() }));
        assert!(must_forget(&before, &Server { user: "you".to_owned(), ..before.clone() }));
        assert!(must_forget(&before, &Server { protocol: Protocol::MySql, host: "b.example".to_owned(), ..before.clone() }));
        // Nothing can be stored for a new one, so not even a damaged vault prevents adding it.
        assert!(!must_forget(&Server { host: String::new(), ..before.clone() }, &before));
    }

    #[test]
    fn filter_of_servers() {
        let ssh = Server { name: "Zálohy".to_owned(), host: "nas.example".to_owned(), user: "me".to_owned(), ..Server::new() };
        let database = Server { protocol: Protocol::MySql, name: "Účetnictví".to_owned(), host: "db.example".to_owned(), ..Server::new() };
        let found = |filter: &str| (passes(&ssh, filter), passes(&database, filter));
        assert_eq!(found(""), (true, true));
        assert_eq!(found(" example "), (true, true));
        assert_eq!(found("SSH"), (true, false));
        assert_eq!(found("sql"), (false, true));
        assert_eq!(found("ucetni sql"), (false, true));
        assert_eq!(found("ucetni ssh"), (false, false));
        assert_eq!(found("me@nas"), (true, false));

        // The kind is not looked for in names and addresses.
        let ssh = Server { host: "sql-backup.example".to_owned(), ..ssh };
        let database = Server { host: "ssh.example".to_owned(), ..database };
        let found = |filter: &str| (passes(&ssh, filter), passes(&database, filter));
        assert_eq!(found("sql"), (false, true));
        assert_eq!(found("ssh"), (true, false));
        assert_eq!(found("ssh sql-"), (true, false));
        assert_eq!(found("sql ssh.ex"), (false, true));
        assert_eq!(found("sql zalohy"), (false, false));
    }

    #[test]
    fn passwords_do_not_mix_when_a_file_fails() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers");
        let before = Server { host: "a.example".to_owned(), save_password: true, ..Server::new() };
        let (file, _) = StoredFile::open(path.clone(), servers::read);
        servers::save(&file, std::slice::from_ref(&before)).unwrap();
        let list = RefCell::new(vec![before.clone()]);
        let after = Server { host: "b.example".to_owned(), ..before.clone() };
        let forget_password = must_forget(&before, &after);
        let edited = EditedServer { server: after.clone(), password: Some(Secret::from_str("b")), forget_password };
        let is_unchanged = || *list.borrow() == [before.clone()] && servers::load(&path) == [before.clone()];

        // The vault cannot be read: a directory is there.
        let unreadable = |server: &Server| vault::forget(temp.path(), &server.id).map(drop);
        assert!(save_edited(&list, &edited, unreadable, |list| servers::save(&file, list)).is_err());
        assert!(is_unchanged());

        // The list cannot be written.
        std::fs::create_dir(path.with_extension("tmp")).unwrap();
        assert!(save_edited(&list, &edited, |_| Ok(()), |list| servers::save(&file, list)).is_err());
        assert!(is_unchanged());

        std::fs::remove_dir(path.with_extension("tmp")).unwrap();
        save_edited(&list, &edited, |_| Ok(()), |list| servers::save(&file, list)).unwrap();
        assert_eq!((list.borrow().clone(), servers::load(&path)), (vec![after.clone()], vec![after]));
    }
}
