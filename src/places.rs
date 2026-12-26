//! "Go to" dialog (Alt+F1 / Alt+F2) — the Linux counterpart of Salamander's drive menu:
//! home and XDG folders, mounted and mountable volumes, GTK bookmarks, hot paths and history.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::ListBoxRow;

use crate::drive::Account;
use crate::model::format_bytes;
use crate::portable;
use crate::remote::servers::{Protocol, Server};
use crate::sys;
use crate::wait;

enum Target {
    Path(PathBuf),
    Volume(gio::Volume),
    Server(Server),
    Cloud(Account),
}

/// What is found out about a place in the background, because the drive may be asleep, on the
/// network or in the cloud and take long to answer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Check {
    /// Nothing; what the row says is all there is.
    Nothing,
    /// Free space.
    Space,
    /// Free space, and the place is left out when the folder does not exist.
    ExistsAndSpace,
    /// The place is left out when the folder does not exist. Free space of the local disk
    /// would be misleading for a folder in the cloud.
    #[cfg_attr(not(windows), allow(dead_code))]
    Exists,
    /// Name, kind and free space of a Windows drive.
    #[cfg(windows)]
    Drive,
}

#[derive(Debug, Default, PartialEq)]
struct Finding {
    missing: bool,
    space: Option<u64>,
    /// Better label and icon.
    name: Option<(String, &'static str)>,
}

/// Asks the drive (blocking).
fn examine(check: Check, path: &Path) -> Finding {
    let space = || sys::disk_space(path).map(|space| space.available);
    let missing = matches!(check, Check::Exists | Check::ExistsAndSpace) && !path.is_dir();
    Finding {
        missing,
        #[cfg(windows)]
        name: (check == Check::Drive).then(|| sys::describe_drive(path)),
        #[cfg(not(windows))]
        name: None,
        space: if missing || matches!(check, Check::Nothing | Check::Exists) { None } else { space() },
    }
}

struct Place {
    icon: &'static str,
    label: String,
    detail: String,
    target: Target,
    check: Check,
}

fn path_place(icon: &'static str, label: impl Into<String>, path: PathBuf, check: Check) -> Place {
    Place {
        icon,
        label: label.into(),
        detail: path.to_string_lossy().into_owned(),
        target: Target::Path(path),
        check,
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

/// Bookmarks shared with Nautilus/GTK file choosers: `file:///path optional label` lines.
fn gtk_bookmarks() -> Vec<(String, PathBuf)> {
    let file = glib::user_config_dir().join("gtk-3.0").join("bookmarks");
    let Ok(text) = fs::read_to_string(file) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (uri, label) = line.split_once(' ').unwrap_or((line, ""));
            let path = gio::File::for_uri(uri).path()?;
            let label = if label.is_empty() {
                file_name(&path)
            } else {
                label.to_owned()
            };
            Some((label, path))
        })
        .collect()
}

/// Mounted and mountable volumes, and the paths of the mounted ones.
fn mounted_volumes() -> (Vec<Place>, Vec<PathBuf>) {
    let monitor = gio::VolumeMonitor::get();
    let mut volumes = Vec::new();
    let mut seen = Vec::new();
    for mount in monitor.mounts() {
        if mount.is_shadowed() {
            continue;
        }
        let Some(path) = mount.root().path() else {
            continue;
        };
        seen.push(path.clone());
        volumes.push(path_place("drive-removable-media-symbolic", mount.name(), path, Check::Space));
    }
    for volume in monitor.volumes() {
        if volume.get_mount().is_some() || !volume.can_mount() {
            continue;
        }
        volumes.push(Place {
            icon: "drive-removable-media-symbolic",
            label: volume.name().to_string(),
            detail: "nepřipojeno — Enter připojí".to_owned(),
            target: Target::Volume(volume),
            check: Check::Nothing,
        });
    }
    (volumes, seen)
}

/// Everything that is known at once; the drives themselves are asked later, see [`Check`].
fn collect_places(hotpaths: &[Option<PathBuf>], history: &[PathBuf], servers: Vec<Server>, accounts: Vec<Account>) -> Vec<(String, Vec<Place>)> {
    let mut sections = Vec::new();

    let mut basic = Vec::new();
    if let Some(home) = portable::home_dir() {
        basic.push(path_place("user-home-symbolic", "Domovská složka", home, Check::Space));
    }
    for (directory, icon) in [
        (glib::UserDirectory::Desktop, "user-desktop-symbolic"),
        (glib::UserDirectory::Documents, "folder-documents-symbolic"),
        (glib::UserDirectory::Downloads, "folder-download-symbolic"),
        (glib::UserDirectory::Pictures, "folder-pictures-symbolic"),
    ] {
        if let Some(path) = glib::user_special_dir(directory) {
            basic.push(path_place(icon, file_name(&path), path, Check::ExistsAndSpace));
        }
    }
    if !cfg!(windows) {
        basic.push(path_place("drive-harddisk-symbolic", "Kořen systému /", PathBuf::from("/"), Check::Space));
        let trash = glib::user_data_dir().join("Trash").join("files");
        basic.push(path_place("user-trash-symbolic", "Koš", trash, Check::ExistsAndSpace));
    }
    // Drives come first on Windows, as in Salamander's own drive menu.
    #[cfg(windows)]
    sections.push((
        "Disky".to_owned(),
        sys::drives()
            .into_iter()
            .map(|root| {
                let label = format!("Disk {}", root.to_string_lossy().trim_end_matches('\\'));
                path_place("drive-harddisk-symbolic", label, root, Check::Drive)
            })
            .collect(),
    ));
    sections.push(("Místa".to_owned(), basic));
    #[cfg(windows)]
    {
        let cloud = sys::cloud_folders();
        for (title, icon, folders) in [
            ("OneDrive", "weather-overcast-symbolic", cloud.onedrive),
            ("SharePoint", "folder-publicshare-symbolic", cloud.sharepoint),
        ] {
            if !folders.is_empty() {
                let place = |path: PathBuf| path_place(icon, file_name(&path), path, Check::Exists);
                sections.push((title.to_owned(), folders.into_iter().map(place).collect()));
            }
        }
    }

    let (volumes, seen) = if cfg!(windows) { Default::default() } else { mounted_volumes() };
    if !volumes.is_empty() {
        sections.push(("Svazky".to_owned(), volumes));
    }

    let (databases, servers): (Vec<_>, Vec<_>) = servers.into_iter().partition(|server| server.protocol == Protocol::MySql);
    let server_places = |servers: Vec<Server>| -> Vec<Place> {
        let place = |server: Server| {
            let is_database = server.protocol == Protocol::MySql;
            let connected = crate::remote::conn::get(&server.id).is_some() || crate::sql::conn::get(&server.id).is_some();
            Place {
                icon: "network-server-symbolic",
                label: server.display_name(),
                detail: format!(
                    "{}{}{}",
                    if is_database { crate::sql::SCHEME } else { crate::remote::SCHEME },
                    server.label(),
                    if connected { "   ·   připojeno" } else { "" }
                ),
                target: Target::Server(server),
                check: Check::Nothing,
            }
        };
        servers.into_iter().map(place).collect()
    };
    for (title, servers) in [("Servery SSH (Ctrl+K spravuje)", servers), ("Databáze (Ctrl+K spravuje)", databases)] {
        if !servers.is_empty() {
            sections.push((title.to_owned(), server_places(servers)));
        }
    }

    let accounts: Vec<Place> = accounts
        .into_iter()
        .map(|account| Place {
            icon: "weather-overcast-symbolic",
            label: format!("{}: {}", account.kind.label(), account.name),
            detail: if account.user.is_empty() { account.root() } else { account.user.clone() },
            target: Target::Cloud(account),
            check: Check::Nothing,
        })
        .collect();
    if !accounts.is_empty() {
        sections.push(("Cloudové účty (Ctrl+Shift+K spravuje)".to_owned(), accounts));
    }

    let bookmarks: Vec<Place> = gtk_bookmarks()
        .into_iter()
        .filter(|(_, path)| !seen.contains(path))
        .map(|(label, path)| path_place("user-bookmarks-symbolic", label, path, Check::Space))
        .collect();
    if !bookmarks.is_empty() {
        sections.push(("Záložky".to_owned(), bookmarks));
    }

    let hot: Vec<Place> = hotpaths
        .iter()
        .enumerate()
        .filter_map(|(index, path)| {
            path.as_ref()
                .map(|path| path_place("starred-symbolic", format!("Ctrl+{index}"), path.clone(), Check::Space))
        })
        .collect();
    if !hot.is_empty() {
        sections.push(("Rychlé složky (Ctrl+Shift+číslo uloží)".to_owned(), hot));
    }

    let mut recent: Vec<PathBuf> = Vec::new();
    for path in history.iter().rev() {
        if !recent.contains(path) {
            recent.push(path.clone());
        }
    }
    let recent: Vec<Place> = recent
        .into_iter()
        .take(15)
        .map(|path| Place {
            icon: "document-open-recent-symbolic",
            label: match crate::sql::Place::parse(&path) {
                Some(place) if place.database.is_none() => "Databáze".to_owned(),
                Some(place) => place.name().to_owned(),
                None => path.file_name().map_or_else(|| "/".to_owned(), |name| name.to_string_lossy().into_owned()),
            },
            detail: crate::sql::Place::parse(&path).map_or_else(|| path.to_string_lossy().into_owned(), |place| place.pretty()),
            target: Target::Path(path),
            check: Check::Nothing,
        })
        .collect();
    if !recent.is_empty() {
        sections.push(("Historie".to_owned(), recent));
    }
    sections
}

pub fn open(
    parent: &gtk::ApplicationWindow,
    title: &str,
    hotpaths: &[Option<PathBuf>],
    history: &[PathBuf],
    servers: Vec<Server>,
    accounts: Vec<Account>,
    on_choose: impl Fn(PathBuf) + 'static,
    on_server: impl Fn(Server) + 'static,
    on_account: impl Fn(Account) + 'static,
) {
    let window = gtk::Window::builder()
        .transient_for(parent)
        .modal(true)
        .title(title)
        .default_width(520)
        .default_height(560)
        .build();
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Browse);
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_child(Some(&list));
    scrolled.set_vexpand(true);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&scrolled);
    let waiting = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    waiting.set_margin_top(8);
    waiting.set_margin_bottom(8);
    waiting.set_margin_start(12);
    waiting.set_margin_end(12);
    waiting.append(&wait::spinner());
    let waiting_text = gtk::Label::new(Some("Zjišťuji stav disků a složek… Přejít jinam můžete hned."));
    waiting_text.set_xalign(0.0);
    waiting_text.set_ellipsize(gtk::pango::EllipsizeMode::End);
    waiting.append(&waiting_text);
    waiting.set_visible(false);
    content.append(&waiting);
    window.set_child(Some(&content));

    let mut targets: Vec<Option<Target>> = Vec::new();
    let mut rows = Vec::new();
    let (sender, findings) = async_channel::unbounded();
    for (title, places) in collect_places(hotpaths, history, servers, accounts) {
        let header = gtk::Label::new(Some(&title));
        header.set_xalign(0.0);
        header.add_css_class("heading");
        header.set_margin_top(8);
        header.set_margin_start(8);
        let header_row = gtk::ListBoxRow::new();
        header_row.set_child(Some(&header));
        header_row.set_activatable(false);
        header_row.set_selectable(false);
        list.append(&header_row);
        let header = targets.len();
        targets.push(None);

        for place in places {
            let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row_box.set_margin_top(4);
            row_box.set_margin_bottom(4);
            row_box.set_margin_start(12);
            row_box.set_margin_end(8);
            let icon = gtk::Image::from_icon_name(place.icon);
            row_box.append(&icon);
            let texts = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let label = gtk::Label::new(Some(&place.label));
            label.set_xalign(0.0);
            let detail = gtk::Label::new(Some(&place.detail));
            detail.set_xalign(0.0);
            detail.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            detail.add_css_class("dim-label");
            detail.add_css_class("caption");
            texts.append(&label);
            texts.append(&detail);
            texts.set_hexpand(true);
            row_box.append(&texts);
            let spinner = gtk::Spinner::new();
            row_box.append(&spinner);
            list.append(&row_box);
            if let (Target::Path(path), true) = (&place.target, place.check != Check::Nothing) {
                let index = targets.len();
                let (path, check, sender) = (path.clone(), place.check, sender.clone());
                std::thread::spawn(move || {
                    let _ = sender.send_blocking((index, examine(check, &path)));
                });
                rows.push(Row {
                    index,
                    header,
                    icon,
                    label,
                    detail,
                    spinner,
                    path_text: place.detail,
                    answered: Cell::new(false),
                });
            }
            targets.push(Some(place.target));
        }
    }
    if let Some(first) = (0..targets.len())
        .find(|index| targets[*index].is_some())
        .and_then(|index| list.row_at_index(index as i32))
    {
        list.select_row(Some(&first));
    }

    drop(sender);
    show_findings(&window, &list, rows, waiting, findings);

    let targets = Rc::new(RefCell::new(targets));
    let on_choose = Rc::new(on_choose);
    let weak_window = window.downgrade();
    list.connect_row_activated(move |_, row| {
        let Some(window) = weak_window.upgrade() else {
            return;
        };
        let Ok(index) = usize::try_from(row.index()) else {
            return;
        };
        let target = targets.borrow_mut().get_mut(index).and_then(Option::take);
        match target {
            Some(Target::Path(path)) => {
                window.close();
                on_choose(path);
            }
            Some(Target::Server(server)) => {
                window.close();
                on_server(server);
            }
            Some(Target::Cloud(account)) => {
                window.close();
                on_account(account);
            }
            Some(Target::Volume(volume)) => {
                let operation = gtk::MountOperation::new(Some(&window));
                let on_choose = Rc::clone(&on_choose);
                let weak_window = window.downgrade();
                let mounted = volume.clone();
                volume.mount(
                    gio::MountMountFlags::NONE,
                    Some(&operation),
                    gio::Cancellable::NONE,
                    move |result| {
                        let Some(window) = weak_window.upgrade() else {
                            return;
                        };
                        window.close();
                        let path = mounted
                            .get_mount()
                            .and_then(|mount| mount.root().path());
                        match (result, path) {
                            (Ok(()), Some(path)) => on_choose(path),
                            (Err(error), _) => show_error(&window, &format!("Připojení selhalo: {error}")),
                            (Ok(()), None) => show_error(&window, "Svazek nemá místní cestu"),
                        }
                    },
                );
            }
            None => {}
        }
    });

    let keys = gtk::EventControllerKey::new();
    let weak_window = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(window) = weak_window.upgrade() {
                window.close();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(keys);
    window.present();
    list.grab_focus();
    if let Some(row) = list.selected_row() {
        row.grab_focus();
    }
}

/// A row whose drive or folder has not answered yet.
struct Row {
    index: usize,
    /// Row with the title of the section.
    header: usize,
    icon: gtk::Image,
    label: gtk::Label,
    detail: gtk::Label,
    spinner: gtk::Spinner,
    path_text: String,
    answered: Cell<bool>,
}

/// Completes the rows as the drives answer. Those that take long get an animation, and so does
/// the bottom of the window.
fn show_findings(
    window: &gtk::Window,
    list: &gtk::ListBox,
    rows: Vec<Row>,
    waiting: gtk::Box,
    findings: async_channel::Receiver<(usize, Finding)>,
) {
    let rows = Rc::new(rows);
    let slow_rows = Rc::clone(&rows);
    let weak_waiting = waiting.downgrade();
    glib::timeout_add_local_once(wait::NOTICE_DELAY, move || {
        let slow: Vec<&Row> = slow_rows.iter().filter(|row| !row.answered.get()).collect();
        for row in &slow {
            row.spinner.set_spinning(true);
            row.detail.set_text(&format!("{}   ·   čekám na odpověď…", row.path_text));
        }
        if let Some(waiting) = weak_waiting.upgrade().filter(|_| !slow.is_empty()) {
            waiting.set_visible(true);
        }
    });

    let weak_window = window.downgrade();
    let list = list.clone();
    glib::spawn_future_local(async move {
        while let Ok((index, finding)) = findings.recv().await {
            // Closed meanwhile.
            if !weak_window.upgrade().is_some_and(|window| window.is_visible()) {
                return;
            }
            let Some(row) = rows.iter().find(|row| row.index == index) else { continue };
            row.answered.set(true);
            row.spinner.set_spinning(false);
            if let Some((label, icon)) = &finding.name {
                row.label.set_text(label);
                row.icon.set_icon_name(Some(icon));
            }
            row.detail.set_text(&match finding.space {
                Some(space) => format!("{}   ·   volno {}", row.path_text, format_bytes(space)),
                None => row.path_text.clone(),
            });
            if finding.missing {
                hide_row(&list, row);
            }
        }
        waiting.set_visible(false);
    });
}

/// Takes a missing folder out of the list, with the title of a section left empty.
fn hide_row(list: &gtk::ListBox, row: &Row) {
    let at = |index: usize| i32::try_from(index).ok().and_then(|index| list.row_at_index(index));
    let Some(widget) = at(row.index) else { return };
    let had_focus = widget.has_focus();
    widget.set_visible(false);
    let mut section = (row.header + 1..).map_while(at).take_while(ListBoxRow::is_selectable);
    if !section.any(|row| row.is_visible()) {
        if let Some(header) = at(row.header) {
            header.set_visible(false);
        }
    }
    if list.selected_row().as_ref() == Some(&widget) {
        let mut candidates = (0..).map_while(at).filter(|row| row.is_selectable() && row.is_visible());
        if let Some(first) = candidates.next() {
            list.select_row(Some(&first));
            if had_focus {
                first.grab_focus();
            }
        }
    }
}

fn show_error(window: &gtk::Window, message: &str) {
    let parent = window.transient_for();
    gtk::AlertDialog::builder()
        .modal(true)
        .message(message)
        .build()
        .show(parent.as_ref());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_folders_are_recognised() {
        let temp = tempfile::tempdir().unwrap();
        let gone = temp.path().join("gone");
        assert!(examine(Check::Exists, &gone).missing);
        assert!(examine(Check::ExistsAndSpace, &gone).missing);
        assert_eq!(examine(Check::Exists, temp.path()), Finding::default());
        assert!(examine(Check::ExistsAndSpace, temp.path()).space.is_some());
        // A hot path is kept even when its drive is not connected.
        assert!(!examine(Check::Space, &gone).missing);
    }
}
