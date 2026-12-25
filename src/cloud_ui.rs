//! Dialogs for the accounts of OneDrive and Google Drive.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk::prelude::*;

use crate::drive::{Account, Drives, Kind};
use crate::remote_ui::{buttons, close_on_escape, dialog, note};

const GUIDE: &str = "https://github.com/tondakrap-cmd/SalamanderRS#registrace-pro-cloud";

/// Opens an address in the browser; `failed` gets the reason when it is impossible.
pub fn browse(parent: Option<&gtk::Window>, address: &str, failed: impl FnOnce(String) + 'static) {
    gtk::UriLauncher::new(address).launch(parent, gtk::gio::Cancellable::NONE, move |result| {
        if let Err(error) = result {
            failed(error.to_string());
        }
    });
}

fn alert(parent: &impl IsA<gtk::Window>, message: &str) {
    gtk::AlertDialog::builder().modal(true).message(message).build().show(Some(parent));
}

/// Asks for the data of a new account, or changes the one now called `old`; `done` gets the
/// stored account.
fn edit(parent: &gtk::Window, drives: &Arc<Drives>, account: Account, old: Option<String>, done: impl Fn(Account) + 'static) {
    let google = account.kind == Kind::GoogleDrive;
    let creating = old.is_none();
    let title = format!("{} – {}", account.kind.label(), if creating { "nový účet" } else { "upravit účet" });
    let (window, content) = dialog(parent, &title, 560);
    content.append(&note("Služba vyžaduje vlastní registraci aplikace, je zdarma. Postup ukáže tlačítko Návod."));
    let grid = gtk::Grid::new();
    grid.set_row_spacing(6);
    grid.set_column_spacing(8);
    let mut row = 0;
    let mut add = |caption: &str, value: &str, placeholder: &str| {
        let entry = gtk::Entry::new();
        entry.set_text(value);
        entry.set_placeholder_text(Some(placeholder));
        entry.set_activates_default(true);
        entry.set_hexpand(true);
        let text = gtk::Label::with_mnemonic(caption);
        text.set_xalign(0.0);
        text.set_mnemonic_widget(Some(&entry));
        grid.attach(&text, 0, row, 1, 1);
        grid.attach(&entry, 1, row, 1, 1);
        row += 1;
        entry
    };
    let name = add("_Název účtu:", &account.name, "např. Osobní");
    let client_id = add("_ID aplikace (client ID):", &account.client_id, "z registrace aplikace");
    let extra = if google {
        add("Client _secret:", &account.client_secret, "z registrace aplikace")
    } else {
        add("_Tenant:", &account.tenant, "jen pro registraci omezenou na firmu")
    };
    content.append(&grid);
    let status = note("");
    content.append(&status);
    let (row, cancel, confirm) = buttons(&window, if creating { "_Přihlásit" } else { "_Uložit" });
    let guide = gtk::Button::with_mnemonic("Ná_vod");
    row.prepend(&guide);
    content.append(&row);
    close_on_escape(&window);
    {
        let (weak, status) = (window.downgrade(), status.clone());
        guide.connect_clicked(move |_| {
            let status = status.clone();
            browse(weak.upgrade().as_ref(), GUIDE, move |error| status.set_text(&format!("{GUIDE}\n{error}")));
        });
    }
    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let (weak, drives) = (window.downgrade(), Arc::clone(drives));
    let focus = client_id.clone();
    confirm.connect_clicked(move |_| {
        let extra = extra.text().trim().to_owned();
        let (client_secret, tenant) = if google { (extra, String::new()) } else { (String::new(), extra) };
        let entered = Account {
            name: name.text().trim().to_owned(),
            client_id: client_id.text().trim().to_owned(),
            client_secret,
            tenant,
            ..account.clone()
        };
        if let Err(error) = drives.put(old.as_deref(), entered.clone()) {
            return status.set_text(&error.to_string());
        }
        if let Some(window) = weak.upgrade() {
            window.close();
        }
        done(entered);
    });
    window.present();
    focus.grab_focus();
}

/// What the main window does for the manager.
pub struct ManagerActions {
    /// Shows the files of the account.
    pub open: Box<dyn Fn(&Account)>,
    pub sign_in: Box<dyn Fn(&Account)>,
    /// Called with the former account after it was removed or renamed.
    pub gone: Box<dyn Fn(&Account)>,
}

/// List of the accounts: open, add, edit, sign in, remove.
pub fn account_manager(parent: &gtk::ApplicationWindow, drives: &Arc<Drives>, actions: ManagerActions) {
    let (window, content) = dialog(parent, "Cloudové účty", 660);
    window.set_resizable(true);
    window.set_default_height(400);
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Browse);
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&list));
    let frame = gtk::Frame::new(None);
    frame.set_child(Some(&scrolled));
    content.append(&frame);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let button = |label: &str| {
        let button = gtk::Button::with_mnemonic(label);
        row.append(&button);
        button
    };
    let open = button("_Otevřít");
    open.add_css_class("suggested-action");
    let add_onedrive = button("Přidat One_Drive…");
    let add_google = button("Přidat _Google Drive…");
    let change = button("_Upravit…");
    let again = button("_Přihlásit znovu");
    let remove = button("O_debrat");
    content.append(&row);
    content.append(&note(
        "Přihlášení probíhá v prohlížeči, aplikace heslo nevidí. Přihlášení je uložené zašifrované \
         klíčem z trezoru hesel. Smazané soubory jdou do koše služby.",
    ));
    close_on_escape(&window);

    let shown: Rc<RefCell<Vec<(Account, bool)>>> = Rc::default();
    let refresh = {
        let (list, shown, drives) = (list.downgrade(), Rc::clone(&shown), Arc::clone(drives));
        let needing = [&open, &change, &again, &remove].map(|button| button.downgrade());
        Rc::new(move || {
            let Some(list) = list.upgrade() else { return };
            list.remove_all();
            *shown.borrow_mut() = drives.accounts();
            for (account, signed_in) in shown.borrow().iter() {
                let texts = gtk::Box::new(gtk::Orientation::Vertical, 0);
                texts.set_margin_top(4);
                texts.set_margin_bottom(4);
                texts.set_margin_start(6);
                let user = if account.user.is_empty() { "bez údajů o uživateli" } else { &account.user };
                let state = if *signed_in { user } else { "nepřihlášeno" };
                for (text, dim) in [(format!("{}: {}", account.kind.label(), account.name), false), (state.to_owned(), true)] {
                    let label = gtk::Label::new(Some(&text));
                    label.set_xalign(0.0);
                    if dim {
                        label.add_css_class("dim-label");
                        label.add_css_class("caption");
                    }
                    texts.append(&label);
                }
                list.append(&texts);
            }
            list.select_row(list.row_at_index(0).as_ref());
            let any = !shown.borrow().is_empty();
            needing.iter().filter_map(|button| button.upgrade()).for_each(|button| button.set_sensitive(any));
        })
    };
    refresh();
    let selected = {
        let (list, shown) = (list.downgrade(), Rc::clone(&shown));
        Rc::new(move || {
            let index = list.upgrade()?.selected_row()?.index();
            shown.borrow().get(usize::try_from(index).ok()?).cloned()
        })
    };
    let actions = Rc::new(actions);

    // Showing files and signing in happen in the main window.
    let leave = {
        let (weak, actions) = (window.downgrade(), Rc::clone(&actions));
        Rc::new(move |account: &Account, sign_in: bool| {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
            if sign_in { (actions.sign_in)(account) } else { (actions.open)(account) }
        })
    };
    {
        let (selected, leave) = (Rc::clone(&selected), Rc::clone(&leave));
        let enter = Rc::new(move || {
            if let Some((account, signed_in)) = selected() {
                leave(&account, !signed_in);
            }
        });
        let activated = Rc::clone(&enter);
        open.connect_clicked(move |_| enter());
        list.connect_row_activated(move |_, _| activated());
    }
    {
        let (selected, leave) = (Rc::clone(&selected), Rc::clone(&leave));
        again.connect_clicked(move |_| {
            if let Some((account, _)) = selected() {
                leave(&account, true);
            }
        });
    }
    for (button, kind) in [(&add_onedrive, Kind::OneDrive), (&add_google, Kind::GoogleDrive)] {
        let (weak, drives, leave) = (window.downgrade(), Arc::clone(drives), Rc::clone(&leave));
        button.connect_clicked(move |_| {
            let Some(window) = weak.upgrade() else { return };
            let name = if kind == Kind::OneDrive { "OneDrive" } else { "Google" }.to_owned();
            let (client_id, client_secret, tenant, user) = Default::default();
            let leave = Rc::clone(&leave);
            edit(&window, &drives, Account { kind, name, client_id, client_secret, tenant, user }, None, move |account| leave(&account, true));
        });
    }
    {
        let (weak, drives, actions) = (window.downgrade(), Arc::clone(drives), Rc::clone(&actions));
        let (selected, refresh) = (Rc::clone(&selected), Rc::clone(&refresh));
        change.connect_clicked(move |_| {
            let (Some(window), Some((account, _))) = (weak.upgrade(), selected()) else { return };
            let (refresh, actions, former) = (Rc::clone(&refresh), Rc::clone(&actions), account.clone());
            edit(&window, &drives, account.clone(), Some(account.name), move |edited| {
                if edited.name != former.name {
                    (actions.gone)(&former);
                }
                refresh();
            });
        });
    }
    {
        let (weak, drives) = (window.downgrade(), Arc::clone(drives));
        remove.connect_clicked(move |_| {
            let (Some(window), Some((account, _))) = (weak.upgrade(), selected()) else { return };
            let question = gtk::AlertDialog::builder()
                .modal(true)
                .message(format!("Odebrat {}: {}?", account.kind.label(), account.name))
                .detail("Soubory v cloudu zůstanou. Aplikace jen zapomene účet a jeho přihlášení.")
                .buttons(["Zrušit", "Odebrat"])
                .cancel_button(0)
                .default_button(0)
                .build();
            let (drives, actions, refresh, parent) = (Arc::clone(&drives), Rc::clone(&actions), Rc::clone(&refresh), window.clone());
            question.choose(Some(&window), gtk::gio::Cancellable::NONE, move |choice| {
                if choice != Ok(1) {
                    return;
                }
                match drives.remove(account.kind, &account.name) {
                    Ok(()) => (actions.gone)(&account),
                    Err(error) => alert(&parent, &error.to_string()),
                }
                refresh();
            });
        });
    }
    window.present();
    list.grab_focus();
}
