use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use crate::archive;
use crate::cloud_drives;
use crate::drive::{self, ItemKind, Place};
use crate::model::{
    format_bytes, format_modified, read_archive_directory, read_directory, quick_match, wildcard_match,
    CompareItem, DirectoryListing, EntryKind, EntryObject, FileEntry, Mask,
};
use crate::names::Typed;
use crate::ops;
use crate::portable::{self, OsStrExt};
use crate::sql;
use crate::sys::DiskSpace;
use crate::treemap::{self, ArchiveTree, Counts, Listed, Node, Scanner};
use crate::tree_ui::row_widget_at;
use crate::treemap_ui::{SizeMap, Step};
use crate::wait;

#[path = "panel_preview.rs"]
mod preview_page;
use preview_page::{PreviewPage, PreviewState};

const HISTORY_LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SortKey {
    Name,
    Extension,
    Time,
    Size,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OptionalColumn {
    Extension,
    Permissions,
    Owner,
}

/// Title of the column with permissions, which shows file attributes on Windows.
pub const PERMISSIONS_TITLE: &str = if cfg!(windows) { "Atributy" } else { "Práva" };

/// What a panel shows: a real directory, or a directory inside an archive file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Location {
    Dir(PathBuf),
    Archive { archive: PathBuf, inner: PathBuf },
    /// Directory on an SSH server; `path` is the absolute remote path.
    Remote { id: String, path: PathBuf },
    /// Directory of an account of OneDrive or Google Drive.
    Cloud(Place),
    /// A database server, its database or, only on the way, a table.
    Sql(sql::Place),
}

impl Location {
    /// Path shown in the path entry and history; inside archives it is virtual
    /// (`/data/a.zip/dir`).
    pub fn display(&self) -> PathBuf {
        match self {
            Location::Dir(dir) => dir.clone(),
            Location::Archive { archive, inner } if inner.as_os_str().is_empty() => archive.clone(),
            Location::Archive { archive, inner } => archive.join(inner),
            Location::Remote { id, path } => crate::remote::virtual_path(id, path),
            Location::Cloud(place) => PathBuf::from(place.text()),
            Location::Sql(place) => place.path(),
        }
    }

    /// Text for the path entry; remote locations show `sftp://user@host/path`.
    pub fn entry_text(&self) -> String {
        match self {
            Location::Remote { id, path } => crate::remote::pretty(id, path),
            Location::Sql(place) => place.pretty(),
            other => other.display().to_string_lossy().into_owned(),
        }
    }

    /// Display path of the parent location; `None` at the root (local or remote). The parent
    /// of an archive root is the directory containing the archive.
    pub fn parent(&self) -> Option<PathBuf> {
        match self {
            Location::Remote { path, .. } if path == Path::new("/") => None,
            Location::Cloud(place) if place.path == "/" => None,
            Location::Cloud(place) => {
                let path = drive::split(&place.path).0.to_owned();
                Some(Place { path, ..place.clone() }.text().into())
            }
            Location::Sql(place) => place.parent().map(|parent| parent.path()),
            other => other.display().parent().map(Path::to_path_buf),
        }
    }

    /// The real directory: the archive's parent when inside an archive.
    pub fn fs_dir(&self) -> PathBuf {
        match self {
            Location::Dir(dir) => dir.clone(),
            Location::Archive { archive, .. } => archive
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(portable::root_dir),
            // Remote panels have no local directory; callers must check for them first.
            Location::Remote { .. } | Location::Cloud(_) | Location::Sql(_) => portable::home_dir().unwrap_or_else(portable::root_dir),
        }
    }
}

/// What a panel is to open. Paths are examined in the loading thread, because even a question
/// whether a directory exists can take long on a sleeping, network or cloud drive.
enum Goal {
    At(Location),
    Path(PathBuf),
    /// The first of the paths that can be opened.
    FirstOf(Vec<PathBuf>),
}

/// How the panel changes once the directory is read.
#[derive(Default)]
struct Arrival {
    /// Name of the entry to place the cursor on.
    focus: Option<OsString>,
    /// Position in the history the user stepped to.
    history: Option<usize>,
    /// An automatic refresh: errors are not reported and waiting for it is not announced.
    quiet: bool,
}

struct LoadError {
    message: String,
    /// Nearest existing parent when the directory itself no longer exists.
    parent: Option<PathBuf>,
}

/// Finds out what `candidate` is (blocking).
fn resolve(candidate: &Path) -> Result<Location, String> {
    let fail = |path: &Path, error: &dyn std::fmt::Display| {
        format!("Nelze číst adresář {}: {error}", path.to_string_lossy())
    };
    match portable::canonicalize(candidate) {
        Ok(path) if path.is_dir() => Ok(Location::Dir(path)),
        Ok(path) if path.is_file() && archive::looks_like_archive(&path) => Ok(Location::Archive {
            archive: path,
            inner: PathBuf::new(),
        }),
        Ok(path) => Err(fail(&path, &"není adresář")),
        // A path inside an archive, e.g. typed into the path entry or from history.
        Err(error) => match archive::split_virtual(candidate) {
            Some((file, inner)) => Ok(Location::Archive {
                archive: portable::canonicalize(&file).unwrap_or(file),
                inner: normalize_inner(&inner),
            }),
            None => Err(fail(candidate, &error)),
        },
    }
}

/// Finds and reads the directory (blocking).
fn read_goal(goal: Goal, show_hidden: bool) -> Result<(Location, DirectoryListing), LoadError> {
    let location = match goal {
        Goal::At(location) => Ok(location),
        Goal::Path(path) => resolve(&path),
        Goal::FirstOf(paths) => {
            let mut result = Err(String::new());
            for path in paths {
                result = resolve(&path);
                if result.is_ok() {
                    break;
                }
            }
            result
        }
    }
    .map_err(|message| LoadError { message, parent: None })?;
    let listing = match &location {
        Location::Dir(dir) => read_directory(dir, show_hidden),
        Location::Archive { archive, inner } => read_archive_directory(archive, inner, show_hidden),
        Location::Remote { id, path } => crate::remote::read_directory(id, path, show_hidden),
        Location::Cloud(place) => drive::global()
            .map_err(|error| io::Error::other(error.to_string()))
            .and_then(|drives| cloud_drives::read_directory(drives, place, show_hidden)),
        Location::Sql(place) => sql::read_directory(place),
    };
    match listing {
        Ok(listing) => Ok((location, listing)),
        Err(error) => Err(LoadError {
            message: format!("Nelze číst adresář {}: {error}", location.display().to_string_lossy()),
            parent: match &location {
                Location::Dir(dir) if !dir.is_dir() => {
                    dir.ancestors().skip(1).find(|parent| parent.is_dir()).map(Path::to_path_buf)
                }
                _ => None,
            },
        }),
    }
}

/// Message over the list while a directory takes long to open.
struct WaitingCard {
    root: gtk::Box,
    spinner: gtk::Spinner,
    label: gtk::Label,
    cancel: gtk::Button,
}

impl WaitingCard {
    fn new() -> WaitingCard {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        root.add_css_class("waiting-card");
        root.set_halign(gtk::Align::Center);
        root.set_valign(gtk::Align::Center);
        root.set_margin_start(12);
        root.set_margin_end(12);
        root.set_visible(false);
        let spinner = gtk::Spinner::new();
        spinner.set_size_request(24, 24);
        let texts = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        label.set_max_width_chars(44);
        let detail = gtk::Label::new(Some("Čekám na odpověď disku, serveru nebo cloudu"));
        detail.set_xalign(0.0);
        detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
        detail.add_css_class("dim-label");
        detail.add_css_class("caption");
        texts.append(&label);
        texts.append(&detail);
        let cancel = gtk::Button::with_label("Zrušit");
        cancel.set_tooltip_text(Some("Zůstat, kde jsem (Esc)"));
        cancel.set_focus_on_click(false);
        cancel.set_valign(gtk::Align::Center);
        root.append(&spinner);
        root.append(&texts);
        root.append(&cancel);
        WaitingCard { root, spinner, label, cancel }
    }

    /// Shows what is awaited, or hides the message.
    fn show(&self, target: Option<&str>) {
        if let Some(target) = target {
            self.label.set_text(&format!("Otevírám {target}…"));
        }
        self.spinner.set_spinning(target.is_some());
        self.root.set_visible(target.is_some());
    }
}

/// Drops `.` and resolves `..` lexically inside an archive.
fn normalize_inner(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            _ => {}
        }
    }
    normalized
}

/// What the text typed in the filter lets through. `*` and `?` stand for any characters.
struct NameFilter {
    typed: Typed,
    pattern: String,
    wildcard: bool,
    anywhere: bool,
}

impl NameFilter {
    /// `anywhere` looks for the text in the whole name, otherwise the name starts with it.
    /// Nothing is filtered without a text.
    fn new(text: &str, anywhere: bool) -> Option<NameFilter> {
        if text.is_empty() {
            return None;
        }
        // The same as in the masks of groups: every name, also one without a dot.
        let typed = Typed::new(if text == "*.*" { "*" } else { text });
        let text = typed.text.clone();
        let wildcard = text.contains(['*', '?']);
        let pattern = match (wildcard, anywhere) {
            (false, _) => text,
            (true, false) => format!("{text}*"),
            (true, true) => format!("*{text}*"),
        };
        Some(NameFilter { typed, pattern, wildcard, anywhere })
    }

    fn matches(&self, folded_name: &str) -> bool {
        let name = self.typed.seen(folded_name);
        if self.wildcard {
            wildcard_match(&self.pattern, &name)
        } else if self.anywhere {
            name.contains(&self.pattern)
        } else {
            name.starts_with(&self.pattern)
        }
    }
}

struct PanelState {
    location: Location,
    /// Target of the load in flight, so repeated Backspace climbs from where it is going.
    loading: Option<Location>,
    note: Option<String>,
    show_hidden: bool,
    /// Shows the `..` row leading to the parent directory.
    show_parent_entry: bool,
    generation: Cell<u64>,
    pending_cursor: Option<(PathBuf, PathBuf)>,
    history: Vec<PathBuf>,
    history_pos: usize,
    quick_search: String,
    /// Text of the filter; only matching names are listed. Empty when nothing is filtered.
    filter: String,
    filter_anywhere: bool,
    monitor: Option<gio::FileMonitor>,
    monitored_dir: Option<PathBuf>,
    refresh_pending: bool,
    disk_space: Option<DiskSpace>,
    /// Operations act on the item under the cursor even when others are marked.
    alone: bool,
    map: MapState,
    preview: PreviewState,
}

/// The size map of the directory shown in the panel.
#[derive(Default)]
struct MapState {
    active: bool,
    /// Operations act on the item selected in the map instead of the list.
    targeted: bool,
    /// The list is being replaced, so its cursor means nothing.
    frozen: bool,
    /// Directory at the root of the tree; the panel may show one of its subdirectories.
    root: Option<Location>,
    /// Stops the running scan.
    cancel: Option<Arc<AtomicBool>>,
    counts: Counts,
}

/// The size map with its labels. It takes the place of the other panel, so that the list and
/// its map are visible together.
struct MapPage {
    root: gtk::Box,
    places_button: gtk::Button,
    hotpaths_button: gtk::Button,
    title: gtk::Label,
    map: SizeMap,
    info: gtk::Label,
    status: gtk::Label,
}

impl MapPage {
    fn new() -> MapPage {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        let map = SizeMap::new();
        let (info, status) = bottom_labels();
        title.set_hexpand(true);
        let (places_button, hotpaths_button) = heading_buttons();
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        heading.append(&places_button);
        heading.append(&hotpaths_button);
        heading.append(&title);
        root.append(&heading);
        root.append(&map);
        root.append(&info);
        root.append(&status);
        MapPage {
            root,
            places_button,
            hotpaths_button,
            title,
            map,
            info,
            status,
        }
    }
}

/// Buttons with the places and volumes, and with the hot paths of the panel they stand in.
fn heading_buttons() -> (gtk::Button, gtk::Button) {
    let button = |icon| {
        let button = gtk::Button::from_icon_name(icon);
        // Clicking must not steal keyboard focus from the active panel.
        button.set_focusable(false);
        button.set_focus_on_click(false);
        button.add_css_class("flat");
        button.add_css_class("places-button");
        button
    };
    let (places, hotpaths) = (button("drive-harddisk-symbolic"), button("starred-symbolic"));
    // The divider of the panels takes clicks in several pixels next to it.
    places.set_margin_start(7);
    (places, hotpaths)
}

/// Labels under the list or the map: the item under the cursor and totals.
fn bottom_labels() -> (gtk::Label, gtk::Label) {
    let info = gtk::Label::new(None);
    info.set_xalign(0.0);
    info.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    info.add_css_class("panel-info");
    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    status.add_css_class("dim-label");
    status.add_css_class("panel-status");
    (info, status)
}

/// The cells of the list and the items they show.
type Cells = Rc<RefCell<HashMap<gtk::Widget, glib::WeakRef<gtk::ListItem>>>>;

struct Columns {
    cells: Cells,
    name: gtk::ColumnViewColumn,
    extension: gtk::ColumnViewColumn,
    size: gtk::ColumnViewColumn,
    modified: gtk::ColumnViewColumn,
    permissions: gtk::ColumnViewColumn,
    owner: gtk::ColumnViewColumn,
}

#[derive(Clone)]
pub struct Panel {
    pub root: gtk::Box,
    places_button: gtk::Button,
    hotpaths_button: gtk::Button,
    pub path_entry: gtk::Entry,
    /// The list with its labels, and the size map and the preview of the other panel.
    pages: gtk::Stack,
    map_page: Rc<MapPage>,
    preview_page: Rc<PreviewPage>,
    waiting: Rc<WaitingCard>,
    view: gtk::ColumnView,
    /// Everything in the directory; what the filter lets through is in `filtered`, and
    /// `sorted` is that in the displayed order.
    store: gio::ListStore,
    filtered: gtk::FilterListModel,
    sorted: gtk::SortListModel,
    selection: gtk::SingleSelection,
    info_label: gtk::Label,
    status_label: gtk::Label,
    columns: Rc<Columns>,
    state: Rc<RefCell<PanelState>>,
}

struct WeakPanel {
    root: glib::WeakRef<gtk::Box>,
    places_button: glib::WeakRef<gtk::Button>,
    hotpaths_button: glib::WeakRef<gtk::Button>,
    path_entry: glib::WeakRef<gtk::Entry>,
    pages: glib::WeakRef<gtk::Stack>,
    map_page: Weak<MapPage>,
    preview_page: Weak<PreviewPage>,
    waiting: Weak<WaitingCard>,
    view: glib::WeakRef<gtk::ColumnView>,
    store: glib::WeakRef<gio::ListStore>,
    filtered: glib::WeakRef<gtk::FilterListModel>,
    sorted: glib::WeakRef<gtk::SortListModel>,
    selection: glib::WeakRef<gtk::SingleSelection>,
    info_label: glib::WeakRef<gtk::Label>,
    status_label: glib::WeakRef<gtk::Label>,
    columns: Weak<Columns>,
    state: Weak<RefCell<PanelState>>,
}

impl WeakPanel {
    fn upgrade(&self) -> Option<Panel> {
        Some(Panel {
            root: self.root.upgrade()?,
            places_button: self.places_button.upgrade()?,
            hotpaths_button: self.hotpaths_button.upgrade()?,
            path_entry: self.path_entry.upgrade()?,
            pages: self.pages.upgrade()?,
            map_page: self.map_page.upgrade()?,
            preview_page: self.preview_page.upgrade()?,
            waiting: self.waiting.upgrade()?,
            view: self.view.upgrade()?,
            store: self.store.upgrade()?,
            filtered: self.filtered.upgrade()?,
            sorted: self.sorted.upgrade()?,
            selection: self.selection.upgrade()?,
            info_label: self.info_label.upgrade()?,
            status_label: self.status_label.upgrade()?,
            columns: self.columns.upgrade()?,
            state: self.state.upgrade()?,
        })
    }
}

#[derive(Clone, Copy)]
enum CellKind {
    Marked,
    Name,
    Extension,
    Size,
    Modified,
    Permissions,
    Owner,
}

/// Sizes and counts shown in the status line.
#[derive(Default)]
struct Totals {
    files: u64,
    dirs: u64,
    bytes: u64,
    marked_files: u64,
    marked_dirs: u64,
    marked_bytes: u64,
}

impl Panel {
    /// Opens `requested` (or the directory it lies in), otherwise the directory `saved` from
    /// the last run, otherwise the home directory.
    pub fn new(requested: Option<&Path>, saved: Option<&Path>, show_hidden: bool, show_parent_entry: bool) -> Panel {
        let home = portable::home_dir().unwrap_or_else(portable::root_dir);
        let candidates: Vec<PathBuf> = [requested, requested.and_then(Path::parent), saved, Some(&home)]
            .into_iter()
            .flatten()
            .map(Path::to_path_buf)
            .chain([portable::root_dir()])
            .collect();
        // Shown (and saved again) until something is opened.
        let start_dir = saved.unwrap_or(&home);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.set_margin_top(6);
        root.set_margin_bottom(4);
        root.set_margin_start(6);
        root.set_margin_end(6);
        let page = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let pages = gtk::Stack::new();
        pages.add_child(&page);
        root.append(&pages);

        let path_entry = gtk::Entry::new();
        path_entry.set_text(&start_dir.to_string_lossy());
        path_entry.set_tooltip_text(Some("Cesta k adresáři (Ctrl+L)"));
        path_entry.set_hexpand(true);
        let (places_button, hotpaths_button) = heading_buttons();
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        heading.append(&places_button);
        heading.append(&hotpaths_button);
        heading.append(&path_entry);
        page.append(&heading);

        let store = gio::ListStore::new::<EntryObject>();
        let filtered = gtk::FilterListModel::new(Some(store.clone()), None::<gtk::Filter>);
        let sorted = gtk::SortListModel::new(Some(filtered.clone()), None::<gtk::Sorter>);
        let section_sorter = gtk::CustomSorter::new(|left, right| {
            let rank = |object: &glib::Object| {
                // `..` first in either sort direction, then directories, then files.
                let entry = object.downcast_ref::<EntryObject>().expect("entry object");
                entry.with_entry(|item| {
                    if item.is_parent() {
                        0
                    } else if item.is_dir_like() {
                        1
                    } else {
                        2
                    }
                })
            };
            rank(left).cmp(&rank(right)).into()
        });
        sorted.set_section_sorter(Some(&section_sorter));

        let selection = gtk::SingleSelection::new(Some(sorted.clone()));
        selection.set_autoselect(true);
        selection.set_can_unselect(false);

        let view = gtk::ColumnView::new(Some(selection.clone()));
        view.set_vexpand(true);
        view.set_hexpand(true);
        view.add_css_class("file-list");

        let cells = Cells::default();
        let marked_column =
            gtk::ColumnViewColumn::new(None, Some(make_factory(CellKind::Marked, &store, &cells)));
        marked_column.set_fixed_width(24);
        view.append_column(&marked_column);

        let column = |title: &str, kind: CellKind, sorter: gtk::CustomSorter| {
            let column = gtk::ColumnViewColumn::new(Some(title), Some(make_factory(kind, &store, &cells)));
            column.set_resizable(true);
            column.set_sorter(Some(&sorter));
            view.append_column(&column);
            column
        };
        let name = column(
            "Název",
            CellKind::Name,
            entry_sorter(|left, _, right, _| compare_name_entries(left, right)),
        );
        name.set_expand(true);
        let extension = column(
            "Přípona",
            CellKind::Extension,
            entry_sorter(|left, _, right, _| {
                left.extension()
                    .cmp(right.extension())
                    .then_with(|| compare_name_entries(left, right))
            }),
        );
        let size = column(
            "Velikost",
            CellKind::Size,
            entry_sorter(|left, left_object, right, right_object| {
                left_object
                    .effective_size()
                    .cmp(&right_object.effective_size())
                    .then_with(|| compare_name_entries(left, right))
            }),
        );
        let modified = column(
            "Změněno",
            CellKind::Modified,
            entry_sorter(|left, _, right, _| {
                left.modified
                    .cmp(&right.modified)
                    .then_with(|| compare_name_entries(left, right))
            }),
        );
        let permissions = column(
            PERMISSIONS_TITLE,
            CellKind::Permissions,
            entry_sorter(|left, _, right, _| {
                // Longer numbers of rows are larger.
                (left.attributes, left.mode & 0o7777, left.detail.len(), &left.detail)
                    .cmp(&(right.attributes, right.mode & 0o7777, right.detail.len(), &right.detail))
                    .then_with(|| compare_name_entries(left, right))
            }),
        );
        let owner = column(
            "Vlastník",
            CellKind::Owner,
            entry_sorter(|left, _, right, _| {
                (&left.owner, &left.group)
                    .cmp(&(&right.owner, &right.group))
                    .then_with(|| compare_name_entries(left, right))
            }),
        );
        extension.set_visible(false);
        // Fixed widths for the narrow columns so the name column receives the remaining space;
        // all of them stay user-resizable.
        for (column, width) in [
            (&extension, 70),
            (&size, 95),
            (&modified, 135),
            (&permissions, 100),
            (&owner, 140),
        ] {
            column.set_fixed_width(width);
        }

        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_vexpand(true);
        scrolled.set_hexpand(true);
        scrolled.set_child(Some(&view));
        let waiting = Rc::new(WaitingCard::new());
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&scrolled));
        overlay.add_overlay(&waiting.root);
        page.append(&overlay);
        let (info_label, status_label) = bottom_labels();
        page.append(&info_label);
        page.append(&status_label);

        let map_page = MapPage::new();
        let preview_page = PreviewPage::new();
        // They start at the same height as the list next to them.
        let heading = gtk::SizeGroup::new(gtk::SizeGroupMode::Vertical);
        heading.add_widget(&path_entry);
        heading.add_widget(&map_page.title);
        heading.add_widget(&preview_page.title);

        let panel = Panel {
            root,
            places_button,
            hotpaths_button,
            path_entry,
            pages,
            map_page: Rc::new(map_page),
            preview_page: Rc::new(preview_page),
            waiting,
            view,
            store,
            filtered,
            sorted,
            selection,
            info_label,
            status_label,
            columns: Rc::new(Columns {
                cells,
                name,
                extension,
                size,
                modified,
                permissions,
                owner,
            }),
            state: Rc::new(RefCell::new(PanelState {
                location: Location::Dir(start_dir.to_path_buf()),
                loading: None,
                note: None,
                show_hidden,
                show_parent_entry,
                generation: Cell::new(0),
                pending_cursor: None,
                history: Vec::new(),
                history_pos: 0,
                quick_search: String::new(),
                filter: String::new(),
                filter_anywhere: true,
                monitor: None,
                monitored_dir: None,
                refresh_pending: false,
                disk_space: None,
                alone: false,
                map: MapState::default(),
                preview: PreviewState::default(),
            })),
        };

        let weak = panel.downgrade();
        panel.path_entry.connect_activate(move |_| {
            if let Some(panel) = weak.upgrade() {
                let requested = PathBuf::from(panel.path_entry.text());
                panel.navigate(&requested);
                panel.focus();
            }
        });

        let weak = panel.downgrade();
        panel.waiting.cancel.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.cancel_loading();
            }
        });

        let weak = panel.downgrade();
        panel.selection.connect_selected_item_notify(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.update_info();
                panel.follow_cursor();
                panel.update_preview(false);
            }
        });
        let weak = panel.downgrade();
        panel.store.connect_items_changed(move |_, _, _, _| {
            if let Some(panel) = weak.upgrade() {
                panel.update_status();
            }
        });

        let weak = panel.downgrade();
        panel.map().connect_select(move || {
            if let Some(panel) = weak.upgrade() {
                panel.update_map_labels();
            }
        });
        let weak = panel.downgrade();
        panel.map().connect_picked(move || {
            if let Some(panel) = weak.upgrade() {
                panel.set_map_targeted(true);
                panel.follow_map();
            }
        });
        panel.connect_tree();
        let view_sorter = panel.view.sorter();
        panel.sorted.set_sorter(view_sorter.as_ref());
        panel
            .view
            .sort_by_column(Some(&panel.columns.name), gtk::SortType::Ascending);

        panel.load(Goal::FirstOf(candidates), Arrival::default());
        panel
    }

    pub fn view(&self) -> &gtk::ColumnView {
        &self.view
    }

    /// Sets what the buttons before the path do, also while the map or the preview of
    /// `other` covers the panel: an action and a tooltip for the places and for the hot paths.
    pub fn set_heading_actions(&self, other: &Panel, places: (&str, &str), hotpaths: (&str, &str)) {
        for (button, (action, tooltip)) in [
            (&self.places_button, places),
            (&other.map_page.places_button, places),
            (&other.preview_page.places_button, places),
            (&self.hotpaths_button, hotpaths),
            (&other.map_page.hotpaths_button, hotpaths),
            (&other.preview_page.hotpaths_button, hotpaths),
        ] {
            button.set_action_name(Some(action));
            button.set_tooltip_text(Some(tooltip));
        }
    }

    /// The visible button with the hot paths of this panel; see [`Panel::set_heading_actions`].
    pub fn hotpaths_button<'a>(&'a self, other: &'a Panel) -> &'a gtk::Button {
        if other.map_active() {
            &other.map_page.hotpaths_button
        } else if other.preview_active() {
            &other.preview_page.hotpaths_button
        } else {
            &self.hotpaths_button
        }
    }

    /// Gives keyboard focus to the list, or to its size map or preview when the user works there.
    pub fn focus(&self) {
        if self.map_targeted() {
            self.map().grab_focus();
        } else if self.preview_reading() {
            self.focus_preview();
        } else {
            self.view.grab_focus();
            // The row focused last may differ from the cursor, which the map moves too.
            self.move_cursor_focus(self.selection.selected(), true);
        }
    }

    /// The real directory shown, or the directory containing the open archive.
    pub fn dir(&self) -> PathBuf {
        self.state.borrow().location.fs_dir()
    }

    #[cfg(test)]
    pub fn shown_names(&self) -> Vec<String> {
        entries(&self.sorted).map(|entry| entry.with_entry(|item| item.name.to_string_lossy().into_owned())).collect()
    }

    /// What a hot path leads to, also inside an archive. A directory on a server or in the cloud has none.
    pub fn hotpath_target(&self) -> Option<PathBuf> {
        let location = self.location();
        (!matches!(location, Location::Remote { .. } | Location::Cloud(_) | Location::Sql(_))).then(|| location.display())
    }

    pub fn location(&self) -> Location {
        self.state.borrow().location.clone()
    }

    /// `(archive file, inner directory)` when the panel shows an archive.
    pub fn archive(&self) -> Option<(PathBuf, PathBuf)> {
        match &self.state.borrow().location {
            Location::Archive { archive, inner } => Some((archive.clone(), inner.clone())),
            _ => None,
        }
    }

    /// `(server id, remote directory)` when the panel shows a remote server.
    pub fn remote(&self) -> Option<(String, PathBuf)> {
        match &self.state.borrow().location {
            Location::Remote { id, path } => Some((id.clone(), path.clone())),
            _ => None,
        }
    }

    /// As if the panel showed a directory of a connected server.
    #[cfg(test)]
    pub fn pretend_remote(&self, id: &str) {
        self.state.borrow_mut().location = Location::Remote { id: id.to_owned(), path: "/".into() };
    }

    /// The directory when the panel shows an account in the cloud.
    pub fn cloud(&self) -> Option<Place> {
        match &self.state.borrow().location {
            Location::Cloud(place) => Some(place.clone()),
            _ => None,
        }
    }

    /// The server or the database when the panel shows a database server.
    pub fn sql(&self) -> Option<sql::Place> {
        match &self.state.borrow().location {
            Location::Sql(place) => Some(place.clone()),
            _ => None,
        }
    }

    /// Databases or tables selected in a panel with a database server.
    pub fn sql_selection(&self) -> Vec<sql::Place> {
        self.selected_or_cursor().iter().filter_map(|path| sql::Place::parse(path)).collect()
    }

    /// The panel shows a server or the cloud, so its entries have no local paths.
    pub fn is_remote(&self) -> bool {
        matches!(self.state.borrow().location, Location::Remote { .. } | Location::Cloud(_) | Location::Sql(_))
    }

    /// Absolute remote paths of the selected entries in a remote panel.
    pub fn remote_selection(&self) -> Vec<PathBuf> {
        self.selected_or_cursor()
            .iter()
            .filter_map(|path| crate::remote::split_virtual(path).map(|(_, remote)| remote))
            .collect()
    }


    /// Inner paths of the selected entries when the panel shows an archive.
    pub fn archive_selection(&self) -> Vec<PathBuf> {
        let Some((archive, _)) = self.archive() else {
            return Vec::new();
        };
        self.selected_or_cursor()
            .into_iter()
            .filter_map(|path| path.strip_prefix(&archive).ok().map(Path::to_path_buf))
            .collect()
    }

    pub fn show_hidden(&self) -> bool {
        self.state.borrow().show_hidden
    }

    pub fn history(&self) -> Vec<PathBuf> {
        self.state.borrow().history.clone()
    }

    pub fn resolve_path(&self, requested: &Path) -> PathBuf {
        let mut expanded = expand_tilde(requested);
        // On Windows "D:" alone means the current directory of the drive, not its root.
        if cfg!(windows) && matches!(expanded.as_os_str().as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic()) {
            expanded.as_mut_os_string().push("\\");
        }
        // A full `sftp://` path is relative for std, but must not be joined to the location.
        let has_scheme = |scheme: &str| expanded.as_os_str().as_encoded_bytes().starts_with(scheme.as_bytes());
        let is_remote = has_scheme(crate::remote::SCHEME) || has_scheme(sql::SCHEME);
        if expanded.is_absolute() || is_remote || Place::parse_cloud(&expanded).is_some() {
            expanded
        } else {
            self.state.borrow().location.display().join(expanded)
        }
    }

    pub fn set_cursor_position(&self, position: u32) {
        if position < self.sorted.n_items() {
            self.selection.set_selected(position);
        }
    }

    pub fn toggle_hidden(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.show_hidden = !state.show_hidden;
        }
        self.reload();
    }

    pub fn set_show_parent_entry(&self, show: bool) {
        if std::mem::replace(&mut self.state.borrow_mut().show_parent_entry, show) != show {
            self.reload();
        }
    }

    pub fn set_column_visible(&self, column: OptionalColumn, visible: bool) {
        let column = match column {
            OptionalColumn::Extension => &self.columns.extension,
            OptionalColumn::Permissions => &self.columns.permissions,
            OptionalColumn::Owner => &self.columns.owner,
        };
        column.set_visible(visible && !(cfg!(windows) && std::ptr::eq(column, &self.columns.owner)));
    }

    /// Sorts by the given key; repeating the same key reverses the order.
    pub fn sort_by(&self, key: SortKey) {
        let column = match key {
            SortKey::Name => &self.columns.name,
            SortKey::Extension => &self.columns.extension,
            SortKey::Time => &self.columns.modified,
            SortKey::Size => &self.columns.size,
        };
        let order = self
            .view
            .sorter()
            .and_downcast::<gtk::ColumnViewSorter>()
            .filter(|sorter| sorter.primary_sort_column().as_ref() == Some(column))
            .map(|sorter| match sorter.primary_sort_order() {
                gtk::SortType::Ascending => gtk::SortType::Descending,
                _ => gtk::SortType::Ascending,
            })
            .unwrap_or(gtk::SortType::Ascending);
        let cursor = self.list_cursor_path();
        self.view.sort_by_column(Some(column), order);
        if let Some(position) = cursor.and_then(|path| self.find_sorted_path(&path)) {
            self.move_cursor(position);
        }
    }

    pub fn navigate_parent(&self) {
        // Inside an archive the parent of the archive root is the directory containing the
        // archive file, with the cursor on it — the same as for ordinary directories.
        let (current, parent) = {
            let state = self.state.borrow();
            let location = state.loading.as_ref().unwrap_or(&state.location);
            (location.display(), location.parent())
        };
        if let Some(parent) = parent {
            self.navigate_and_focus(&parent, Some(&current));
        }
    }

    pub fn navigate_home(&self) {
        if let Some(home) = portable::home_dir() {
            self.navigate(&home);
        }
    }

    /// Leaves the server at once, whatever becomes of opening the home directory. Its entries must
    /// not stay: with the same id another server may be connected, and operations on them would go
    /// there. The same holds for a directory that is only being opened.
    pub fn leave_server(&self, id: &str) {
        let is_there = |location: &Location| match location {
            Location::Remote { id: shown, .. } => shown == id,
            Location::Sql(place) => place.id == id,
            _ => false,
        };
        let loading = self.state.borrow().loading.clone();
        if loading.as_ref().is_some_and(is_there) {
            self.stop_loading();
        }
        if !is_there(&self.location()) {
            return;
        }
        let home = Location::Dir(portable::home_dir().unwrap_or_else(portable::root_dir));
        let empty = DirectoryListing { entries: Vec::new(), warnings: Vec::new(), disk_space: None, note: None };
        self.apply_listing(home, empty, None, true);
        match loading.filter(|target| !is_there(target)) {
            // The user is already on the way elsewhere.
            Some(target) => self.path_entry.set_text(&target.entry_text()),
            None => self.navigate_home(),
        }
    }

    pub fn history_back(&self) {
        self.history_step(-1);
    }

    pub fn history_forward(&self) {
        self.history_step(1);
    }

    fn history_step(&self, delta: isize) {
        let target = {
            let state = self.state.borrow();
            let position = state.history_pos as isize + delta;
            if position < 0 || position as usize >= state.history.len() {
                return;
            }
            (position as usize, state.history[position as usize].clone())
        };
        let (position, dir) = target;
        // When stepping back, focus the directory we came from (like Backspace does).
        let focus = (delta < 0)
            .then(|| self.state.borrow().history.get(position + 1).cloned())
            .flatten()
            .filter(|next| next.parent() == Some(dir.as_path()));
        self.open(&dir, focus.as_deref(), Some(position));
    }

    pub fn cursor_path(&self) -> Option<PathBuf> {
        self.cursor_entry()
            .map(|entry| entry.with_entry(|entry| entry.path.clone()))
    }

    /// The entry under the cursor; never the `..` row, so operations cannot act on it.
    pub fn cursor_entry(&self) -> Option<EntryObject> {
        self.cursor_row().filter(|entry| !entry.with_entry(FileEntry::is_parent))
    }

    /// The cursor stands on the `..` row.
    pub fn cursor_is_parent(&self) -> bool {
        self.cursor_row().is_some_and(|entry| entry.with_entry(FileEntry::is_parent))
    }

    fn cursor_row(&self) -> Option<EntryObject> {
        if self.map_targeted() {
            return self.map_entry();
        }
        if self.tree_targeted() {
            return self.tree_entry();
        }
        self.list_row()
    }

    /// Path under the cursor of the list, also while the user works with the size map.
    fn list_cursor_path(&self) -> Option<PathBuf> {
        self.list_row()
            .map(|entry| entry.with_entry(|item| item.path.clone()))
    }

    fn list_row(&self) -> Option<EntryObject> {
        self.selection
            .selected_item()
            .and_then(|item| item.downcast::<EntryObject>().ok())
    }

    pub fn selected_or_cursor(&self) -> Vec<PathBuf> {
        self.selected_entries()
            .iter()
            .map(|entry| entry.with_entry(|entry| entry.path.clone()))
            .collect()
    }

    /// Marked entries, or the one under the cursor. While the user works with the size map or
    /// the tree it is always the item selected there, whatever is marked in the list.
    pub fn selected_entries(&self) -> Vec<EntryObject> {
        if self.map_targeted() {
            return self.map_entry().into_iter().collect();
        }
        if self.tree_targeted() {
            return self.tree_entry().into_iter().collect();
        }
        if self.state.borrow().alone {
            return self.cursor_entry().into_iter().collect();
        }
        // In the displayed order: a batch rename numbers the files by it. What the filter hides
        // is left out: nobody would expect an operation on it.
        let marked: Vec<EntryObject> = entries(&self.sorted).filter(EntryObject::is_marked).collect();
        if marked.is_empty() {
            self.cursor_entry().into_iter().collect()
        } else {
            marked
        }
    }

    pub fn reload(&self) {
        let location = self.location();
        if self.state.borrow().loading.as_ref().is_some_and(|target| *target != location) {
            // The user is on the way to another directory; this one is refreshed only if they
            // do not get there.
            self.schedule_refresh();
            return;
        }
        self.load(Goal::At(location), Arrival::default());
    }

    pub fn reload_and_focus(&self, path: &Path) {
        self.await_in_tree(path);
        {
            let mut state = self.state.borrow_mut();
            state.pending_cursor = Some((state.location.display(), path.to_path_buf()));
        }
        if self.map_active() {
            if let Ok(relative) = path.strip_prefix(self.location().display()) {
                self.map().select(Some(relative.to_path_buf()));
            }
        }
        self.reload();
    }

    /// The same with an item just created, which is shown whatever the filter.
    pub fn reload_and_show(&self, path: &Path) {
        self.show_despite_filter(path);
        self.reload_and_focus(path);
    }

    pub fn navigate(&self, requested: &Path) {
        self.navigate_and_focus(requested, None);
    }

    /// Opens `requested` and places the cursor on `focus` (a path inside it) when present.
    pub fn navigate_and_focus(&self, requested: &Path, focus: Option<&Path>) {
        self.open(requested, focus, None);
    }

    fn open(&self, requested: &Path, focus: Option<&Path>, history: Option<usize>) {
        self.state.borrow_mut().pending_cursor = None;
        self.quick_search_end();
        let candidate = self.resolve_path(requested);

        // Remote locations: internal virtual paths or typed `sftp://user@host/path`.
        let typed = requested.to_string_lossy();
        // Paths to the cloud are relative for std, too, so they go first.
        let goal = if let Some(place) = Place::parse_cloud(&candidate) {
            if drive::global().is_err() {
                self.stop_loading();
                self.show_message("Cloudové účty jsou zamčené; otevřete účet v nabídce Vzdálené (Ctrl+Shift+K)");
                return;
            }
            Goal::At(Location::Cloud(place))
        } else if candidate.to_string_lossy().starts_with(sql::SCHEME) {
            let Some(place) = sql::Place::resolve(&candidate) else {
                self.stop_loading();
                self.show_message(&format!("Databázový server {typed} není připojen"));
                return;
            };
            Goal::At(Location::Sql(place))
        } else if typed.starts_with(crate::remote::SCHEME) || self.remote().is_some() && !requested.is_absolute() {
            let remote = crate::remote::split_virtual(&candidate)
                .filter(|(id, _)| crate::remote::conn::get(id).is_some())
                .or_else(|| crate::remote::resolve_typed(&typed));
            let Some((id, path)) = remote else {
                self.stop_loading();
                self.show_message(&format!("Server {typed} není připojen"));
                return;
            };
            Goal::At(Location::Remote { id, path })
        } else {
            Goal::Path(candidate)
        };
        let focus = focus.and_then(Path::file_name).map(OsString::from);
        self.load(goal, Arrival { focus, history, quiet: false });
    }

    /// A directory is being opened for so long that the panel says so.
    pub fn is_waiting(&self) -> bool {
        self.waiting.root.is_visible()
    }

    /// Gives up opening a directory and stays in the current one.
    pub fn cancel_loading(&self) {
        self.stop_loading();
        if self.store.n_items() == 0 {
            self.status_label.set_text("Otevření zrušeno; Ctrl+R to zkusí znovu");
        }
    }

    /// Forgets the load in flight; its thread ends by itself.
    fn stop_loading(&self) {
        let generation = self.state.borrow().generation.get().wrapping_add(1);
        self.state.borrow().generation.set(generation);
        self.state.borrow_mut().loading = None;
        self.waiting.show(None);
        self.restore_path_entry();
    }

    /// Clears all marks, also of what the filter hides.
    pub fn clear_marks(&self) {
        self.set_marks(&self.store, |_| false);
    }

    /// Clears the marks an operation has just used; what the filter hides was not a part of it.
    pub fn clear_shown_marks(&self) {
        self.set_marks(&self.filtered, |_| false);
    }

    /// The panel whose marks an operation started now uses up. The size map and the tree have
    /// their own selection, which leaves the marks alone.
    pub fn with_used_marks(&self) -> Option<Panel> {
        (!self.map_targeted() && !self.tree_targeted() && !self.state.borrow().alone).then(|| self.clone())
    }

    /// Whether operations act only on the item under the cursor; for the time of a menu or
    /// dragging that began at an item that is not marked.
    pub fn set_alone(&self, alone: bool) {
        self.state.borrow_mut().alone = alone;
    }

    /// The row under a point of the list and its position.
    pub fn row_at(&self, x: f64, y: f64) -> Option<(u32, EntryObject)> {
        // A row consists of cells and each of them has one child.
        let child = row_widget_at(&self.view, x, y)?.first_child()?.first_child()?;
        let item = self.columns.cells.borrow().get(&child)?.upgrade()?;
        Some((item.position(), item.item().and_downcast()?))
    }

    /// The point is in the titles of the columns.
    pub fn is_heading_at(&self, x: f64, y: f64) -> bool {
        let picked = self.view.pick(x, y, gtk::PickFlags::DEFAULT);
        std::iter::successors(picked, |widget| widget.parent())
            .take_while(|widget| *widget != self.view)
            .any(|widget| widget.css_name() == "header")
    }

    pub(crate) fn mark_all(&self) {
        self.set_marks(&self.filtered, |_| true);
    }

    pub fn invert_marks(&self) {
        self.set_marks(&self.filtered, |entry| !entry.is_marked());
    }

    /// Marks (or unmarks) entries matching the mask; directories only when `include_dirs`.
    pub fn mark_matching(&self, mask: &Mask, include_dirs: bool, mark: bool) {
        self.set_marks(&self.filtered, |entry| {
            let matches = entry.with_entry(|item| {
                (include_dirs || !item.is_dir_like()) && mask.matches(&item.name.to_string_lossy())
            });
            if matches {
                mark
            } else {
                entry.is_marked()
            }
        });
    }

    /// Marks exactly the entries whose names are in `names`.
    pub fn mark_names(&self, names: &HashSet<OsString>) {
        self.set_marks(&self.store, |entry| entry.with_entry(|item| names.contains(&item.name)));
    }

    fn set_marks(&self, model: &impl IsA<gio::ListModel>, decide: impl Fn(&EntryObject) -> bool) {
        for entry in entries(model) {
            if entry.with_entry(FileEntry::is_parent) {
                continue;
            }
            let marked = decide(&entry);
            if marked != entry.is_marked() {
                entry.set_marked(marked);
            }
        }
        self.update_status();
    }

    /// Regular files of the listing, used by Compare directories.
    pub fn compare_items(&self) -> Vec<CompareItem> {
        self.store
            .iter::<EntryObject>()
            .flatten()
            .filter_map(|entry| {
                entry.with_entry(|item| {
                    (item.kind == EntryKind::File).then(|| CompareItem {
                        name: item.name.clone(),
                        size: item.size,
                        modified: item.modified,
                    })
                })
            })
            .collect()
    }

    pub(crate) fn toggle_mark_and_advance(&self) {
        self.mark_and_move(1);
    }

    /// Toggles the mark under the cursor and moves the cursor by `delta` rows.
    pub fn mark_and_move(&self, delta: i32) {
        if self.map_targeted() {
            return;
        }
        // On the `..` row only the cursor moves.
        if let Some(entry) = self.cursor_entry() {
            entry.set_marked(!entry.is_marked());
            self.update_status();
        } else if !self.cursor_is_parent() {
            return;
        }
        let position = self.selection.selected();
        if position == gtk::INVALID_LIST_POSITION {
            return;
        }
        let next = position as i64 + i64::from(delta);
        if next >= 0 && (next as u32) < self.sorted.n_items() {
            self.move_cursor(next as u32);
        }
    }

    /// Calculates recursive sizes of the given directories in the background, shows them in
    /// the Size column and reports the total through `on_done`.
    pub fn calculate_sizes(
        &self,
        entries: Vec<EntryObject>,
        on_done: impl FnOnce(ops::Measure) + 'static,
    ) {
        let paths: Vec<(PathBuf, bool)> = entries
            .iter()
            .map(|entry| entry.with_entry(|item| (item.path.clone(), item.kind == EntryKind::Directory)))
            .collect();
        self.status_label.set_text("Počítám obsazené místo…");
        let (sender, receiver) = async_channel::unbounded();
        std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            for (path, is_dir) in paths {
                let measured = if is_dir {
                    ops::measure(&path, &cancel)
                } else {
                    // Files and symlinks: their own size without following links.
                    let mut single = ops::Measure::default();
                    if let Ok(metadata) = fs::symlink_metadata(&path) {
                        single.files = 1;
                        if metadata.is_file() {
                            single.bytes = metadata.len();
                        }
                    }
                    single
                };
                if sender.send_blocking((path, is_dir, measured)).is_err() {
                    return;
                }
            }
        });

        let weak = self.downgrade();
        glib::spawn_future_local(async move {
            let mut total = ops::Measure::default();
            while let Ok((path, is_dir, measured)) = receiver.recv().await {
                total.add(measured);
                if is_dir {
                    total.dirs += 1;
                }
                if let Some(panel) = weak.upgrade() {
                    if is_dir {
                        if let Some(entry) = panel.find_entry(&path) {
                            entry.set_dir_size(measured.bytes as i64);
                        }
                    }
                }
            }
            if let Some(panel) = weak.upgrade() {
                panel.update_status();
            }
            on_done(total);
        });
    }

    /// Shows what has been found out about the item, when it is still listed.
    pub fn update_entry(&self, entry: FileEntry) {
        if let Some(object) = self.find_entry(&entry.path) {
            object.update(entry);
            self.update_info();
            self.update_status();
        }
    }

    /// Everything listed, in the displayed order, when nothing is marked; otherwise the marked
    /// items. A menu opened at one item means only that one.
    pub fn marked_or_all(&self) -> Vec<PathBuf> {
        let path = |entry: &EntryObject| entry.with_entry(|item| item.path.clone());
        if self.state.borrow().alone || self.map_targeted() || self.tree_targeted() {
            return self.selected_or_cursor();
        }
        let marked: Vec<PathBuf> = entries(&self.sorted).filter(EntryObject::is_marked).map(|entry| path(&entry)).collect();
        if !marked.is_empty() {
            return marked;
        }
        entries(&self.sorted).filter(|entry| !entry.with_entry(FileEntry::is_parent)).map(|entry| path(&entry)).collect()
    }

    fn find_entry(&self, path: &Path) -> Option<EntryObject> {
        self.store
            .iter::<EntryObject>()
            .flatten()
            .find(|entry| entry.with_entry(|item| item.path == path))
    }

    // ---- Size map ----

    /// The map of this panel is shown (in the place of the other panel).
    pub fn map_active(&self) -> bool {
        self.state.borrow().map.active
    }

    /// The user works with the item selected in the map rather than with the list.
    pub fn map_targeted(&self) -> bool {
        self.state.borrow().map.targeted
    }

    pub fn set_map_targeted(&self, targeted: bool) {
        {
            let map = &mut self.state.borrow_mut().map;
            if map.targeted == (targeted && map.active) {
                return;
            }
            map.targeted = !map.targeted;
        }
        self.follow_cursor();
    }

    pub fn map(&self) -> &SizeMap {
        &self.map_page.map
    }

    pub fn map_step(&self, step: Step) {
        self.map().step(step);
    }

    /// The map and the preview of this panel will be shown in the place of `host`.
    pub fn place_pages_in(&self, host: &Panel) {
        host.pages.add_child(&self.map_page.root);
        host.pages.add_child(&self.preview_page.root);
    }

    fn map_host(&self) -> Option<gtk::Stack> {
        self.map_page.root.parent().and_downcast()
    }

    pub fn show_map(&self) {
        let Some(host) = self.map_host().filter(|_| !self.map_active()) else {
            return;
        };
        self.hide_preview();
        self.state.borrow_mut().map.active = true;
        host.set_visible_child(&self.map_page.root);
        self.map().select(self.list_cursor_name());
        self.update_map(false);
        self.update_map_labels();
    }

    pub fn hide_map(&self) {
        let Some(host) = self.map_host().filter(|_| self.map_active()) else {
            return;
        };
        let targeted = self.map_targeted();
        self.stop_scan();
        self.state.borrow_mut().map = MapState::default();
        // The tree may be large; it is read again next time.
        self.map().set_tree(Node::directory(OsString::new()));
        // First, otherwise the panel that appears would take the focus.
        if targeted {
            self.focus();
        }
        host.set_visible_child(&host.first_child().expect("page with the list"));
    }

    /// Selects the item under the cursor of the list in the map.
    fn follow_cursor(&self) {
        {
            let map = &self.state.borrow().map;
            if !map.active || map.targeted || map.frozen {
                return;
            }
        }
        // Something inside the directory under the cursor may stay selected.
        let name = self.list_cursor_name();
        let selected = self.map().selected_path();
        let top = selected.as_ref().and_then(|path| path.iter().next());
        if top != name.as_ref().map(|name| name.as_os_str()) {
            self.map().select(name);
        }
    }

    /// Moves the cursor of the list to the item selected in the map, or to the directory
    /// with it.
    fn follow_map(&self) {
        let Some(selected) = self.map().selected_path() else { return };
        let Some(top) = selected.iter().next() else { return };
        let path = self.location().display().join(top);
        if let Some(position) = self.find_sorted_path(&path) {
            self.move_cursor_focus(position, false);
        }
    }

    /// Name of the item under the cursor of the list; the `..` row has none.
    fn list_cursor_name(&self) -> Option<PathBuf> {
        self.list_row()
            .filter(|entry| !entry.with_entry(FileEntry::is_parent))
            .map(|entry| entry.with_entry(|item| PathBuf::from(&item.name)))
    }

    fn map_entry(&self) -> Option<EntryObject> {
        let selected = self.map().selected()?;
        let location = self.location();
        let path = location.display().join(&selected.path);
        let entry = match location {
            Location::Dir(_) => crate::model::stat_entry(&path).ok()?,
            _ => {
                let kind = if selected.is_dir { EntryKind::Directory } else { EntryKind::File };
                FileEntry::simple(path, kind, selected.size)
            }
        };
        Some(EntryObject::new(entry))
    }

    fn map_info(&self) -> String {
        let Some(selected) = self.map().selected() else {
            // Links, items joined with other small ones, or not read yet.
            return match self.map().selected_path() {
                Some(path) => format!("{}   (v mapě není)", path.to_string_lossy()),
                None => String::new(),
            };
        };
        let mut text = format!(
            "{}   {}   {}",
            selected.path.to_string_lossy(),
            format_bytes(selected.size),
            self.map().share(selected.size)
        );
        if selected.is_dir {
            text.push_str(&format!("   souborů: {}", selected.files));
        }
        text
    }

    fn map_status(&self) -> String {
        let state = self.state.borrow();
        let (size, files) = self.map().totals();
        let mut text = if state.map.cancel.is_some() {
            format!(
                "Počítám velikosti… {} v {} souborech",
                format_bytes(state.map.counts.bytes),
                state.map.counts.files
            )
        } else {
            format!("Mapa velikostí: {} v {files} souborech", format_bytes(size))
        };
        if state.map.counts.errors > 0 {
            text.push_str(&format!(", nečitelných složek: {}", state.map.counts.errors));
        }
        if let Some(space) = state.disk_space {
            text.push_str(&format!(
                "   |   Volno {} z {}",
                format_bytes(space.available),
                format_bytes(space.total)
            ));
        }
        text
    }

    fn update_map_labels(&self) {
        if self.map_active() {
            let page = &self.map_page;
            page.title.set_text(&format!("Mapa velikostí: {}", self.location().entry_text()));
            page.info.set_text(&self.map_info());
            page.status.set_text(&self.map_status());
        }
    }

    /// Shows the current directory in the map. It is read only when the tree does not have it
    /// yet, or when `again` is set.
    fn update_map(&self, again: bool) {
        let location = self.location();
        let relative = {
            let state = self.state.borrow();
            state
                .map
                .root
                .as_ref()
                .and_then(|root| location.display().strip_prefix(root.display()).map(Path::to_path_buf).ok())
        };
        if !again && relative.is_some_and(|relative| self.map().show_directory(&relative)) {
            return;
        }
        self.scan(location, again);
    }

    fn stop_scan(&self) {
        if let Some(cancel) = self.state.borrow_mut().map.cancel.take() {
            cancel.store(true, AtomicOrdering::Relaxed);
        }
    }

    /// Reads the tree in the background. A new directory appears gradually; a directory read
    /// again (`keep`) stays as it was until the new tree is complete.
    fn scan(&self, location: Location, keep: bool) {
        self.stop_scan();
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let map = &mut self.state.borrow_mut().map;
            map.cancel = Some(Arc::clone(&cancel));
            map.counts = Counts::default();
            if !keep {
                map.root = Some(location.clone());
            }
        }
        if !keep {
            self.map().set_placeholder("Počítám velikosti…");
            self.map().set_tree(Node::directory(OsString::new()));
        }

        type Batch = (Vec<Node>, Counts);
        let (sender, receiver) = async_channel::unbounded::<Result<Batch, Option<String>>>();
        let worker_cancel = Arc::clone(&cancel);
        let worker_location = location.clone();
        std::thread::spawn(move || {
            let result = scan_location(&worker_location, &worker_cancel, &mut |nodes, counts| {
                sender.send_blocking(Ok((nodes, counts))).is_ok()
            });
            let _ = sender.send_blocking(Err(result.err()));
        });

        let weak = self.downgrade();
        glib::spawn_future_local(async move {
            let mut fresh = keep.then(|| Node::directory(OsString::new()));
            while let Ok(message) = receiver.recv().await {
                let Some(panel) = weak.upgrade() else {
                    cancel.store(true, AtomicOrdering::Relaxed);
                    return;
                };
                if cancel.load(AtomicOrdering::Relaxed) {
                    return;
                }
                match message {
                    Ok((nodes, counts)) => {
                        panel.state.borrow_mut().map.counts = counts;
                        match &mut fresh {
                            Some(tree) => nodes.into_iter().for_each(|node| tree.insert(node)),
                            None if nodes.is_empty() => {}
                            None => {
                                panel.map().insert(nodes);
                                panel.map().refresh();
                            }
                        }
                    }
                    Err(error) => {
                        {
                            let map = &mut panel.state.borrow_mut().map;
                            map.cancel = None;
                            map.root = Some(location.clone());
                        }
                        panel.map().set_placeholder(&match error {
                            Some(error) => format!("Nelze spočítat velikosti: {error}"),
                            None => "Žádné soubory s nenulovou velikostí".to_owned(),
                        });
                        if let Some(tree) = fresh.take() {
                            panel.map().set_tree(tree);
                            // The panel may show another directory by now.
                            panel.update_map(false);
                        }
                    }
                }
                panel.update_map_labels();
            }
        });
    }

    // ---- Quick search (typing a name jumps to it) ----

    pub fn quick_search_active(&self) -> bool {
        !self.state.borrow().quick_search.is_empty()
    }

    /// Extends the quick-search text; returns false (and keeps the old text) when no entry
    /// matches the extended text.
    pub fn quick_search_push(&self, ch: char) -> bool {
        let mut query = self.state.borrow().quick_search.clone();
        query.push(ch);
        match self.find_quick_match(&query, 0, true) {
            Some(position) => {
                self.state.borrow_mut().quick_search = query;
                self.move_cursor(position);
                self.update_info();
                true
            }
            None => {
                self.view.error_bell();
                false
            }
        }
    }

    pub fn quick_search_pop(&self) {
        let query = {
            let mut state = self.state.borrow_mut();
            state.quick_search.pop();
            state.quick_search.clone()
        };
        if !query.is_empty() {
            if let Some(position) = self.find_quick_match(&query, 0, true) {
                self.move_cursor(position);
            }
        }
        self.update_info();
    }

    pub fn quick_search_next(&self, forward: bool) {
        let query = self.state.borrow().quick_search.clone();
        let current = self.selection.selected();
        if query.is_empty() || current == gtk::INVALID_LIST_POSITION {
            return;
        }
        let start = if forward {
            current + 1
        } else if current == 0 {
            return;
        } else {
            current - 1
        };
        if let Some(position) = self.find_quick_match(&query, start, forward) {
            self.move_cursor(position);
        }
    }

    pub fn quick_search_end(&self) {
        let was_active = !std::mem::take(&mut self.state.borrow_mut().quick_search).is_empty();
        if was_active {
            self.update_info();
        }
    }

    fn find_quick_match(&self, query: &str, start: u32, forward: bool) -> Option<u32> {
        let is_match = quick_match(query);
        let matches = |position: u32| {
            self.sorted
                .item(position)
                .and_downcast::<EntryObject>()
                .is_some_and(|entry| {
                    entry.with_entry(|item| !item.is_parent() && is_match(&item.folded_name))
                })
        };
        let count = self.sorted.n_items();
        if forward {
            (start..count).find(|&position| matches(position))
        } else {
            (0..=start.min(count.saturating_sub(1)))
                .rev()
                .find(|&position| matches(position))
        }
    }

    // ---- Filter ----

    pub fn filter(&self) -> String {
        self.state.borrow().filter.clone()
    }

    /// Nothing is listed: the directory is empty or the filter lets nothing through.
    pub fn is_empty(&self) -> bool {
        self.sorted.n_items() == 0
    }

    /// Lists only names with `text`; everything when it is empty. The cursor stays on its item,
    /// or goes to the first one listed.
    pub fn set_filter(&self, text: &str) {
        if self.state.borrow().filter != text {
            self.state.borrow_mut().filter = text.to_owned();
            self.update_filter();
        }
    }

    /// The filter looks for its text anywhere in names, or at their beginning.
    pub fn set_filter_anywhere(&self, anywhere: bool) {
        self.state.borrow_mut().filter_anywhere = anywhere;
        if !self.filter().is_empty() {
            self.update_filter();
        }
    }

    /// Runs when the filter changes, also when the panel drops it on the way to another directory.
    pub fn connect_filter_changed(&self, changed: impl Fn() + 'static) {
        self.filtered.connect_filter_notify(move |_| changed());
    }

    /// Drops the filter when it hides the item `path` of the directory shown, because the user
    /// is to see it.
    fn show_despite_filter(&self, path: &Path) {
        let hidden = {
            let state = self.state.borrow();
            if path.parent() != Some(&state.location.display()) {
                return;
            }
            let name = path.file_name().map(|name| name.to_string_lossy().to_lowercase());
            match (NameFilter::new(&state.filter, state.filter_anywhere), name) {
                (Some(filter), Some(name)) => !filter.matches(&name),
                _ => false,
            }
        };
        if hidden {
            self.set_filter("");
        }
    }

    fn update_filter(&self) {
        self.quick_search_end();
        let had_focus = self.has_focus();
        let cursor = self.list_cursor_path();
        let on_parent = self.list_row().is_some_and(|entry| entry.with_entry(FileEntry::is_parent));
        self.state.borrow_mut().map.frozen = true;
        self.install_filter();
        // The `..` row is always listed, but it is not what the user looks for.
        let kept = cursor.filter(|_| self.filter().is_empty() || !on_parent);
        let position = kept.and_then(|path| self.find_sorted_path(&path)).or_else(|| {
            let rows = self.sorted.n_items();
            let first = self.sorted.item(0).and_downcast::<EntryObject>()?;
            Some(u32::from(rows > 1 && first.with_entry(FileEntry::is_parent)))
        });
        if let Some(position) = position {
            self.move_cursor_focus(position, had_focus);
        }
        // The focused row may have been removed.
        if had_focus && !self.has_focus() {
            self.view.grab_focus();
        }
        self.state.borrow_mut().map.frozen = false;
        self.follow_cursor();
        self.update_preview(false);
        self.update_info();
        self.update_status();
    }

    fn install_filter(&self) {
        let filter = {
            let state = self.state.borrow();
            NameFilter::new(&state.filter, state.filter_anywhere)
        };
        let filter = filter.map(|filter| {
            gtk::CustomFilter::new(move |object| {
                let entry = object.downcast_ref::<EntryObject>().expect("entry object");
                entry.with_entry(|item| item.is_parent() || filter.matches(&item.folded_name))
            })
        });
        self.filtered.set_filter(filter.as_ref());
    }

    // ---- Cursor and focus ----

    /// The list has keyboard focus (also in a window that is not active).
    fn has_focus(&self) -> bool {
        self.view
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|focus| focus == self.view || focus.is_ancestor(&self.view))
    }

    /// Moves the cursor (selection and keyboard focus) to `position` and scrolls to it.
    pub fn move_cursor(&self, position: u32) {
        self.move_cursor_focus(position, self.has_focus());
    }

    fn move_cursor_focus(&self, position: u32, focus: bool) {
        if position >= self.sorted.n_items() {
            return;
        }
        if focus {
            self.view.scroll_to(
                position,
                None::<&gtk::ColumnViewColumn>,
                gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT,
                None,
            );
        } else {
            self.selection.set_selected(position);
            self.view.scroll_to(
                position,
                None::<&gtk::ColumnViewColumn>,
                gtk::ListScrollFlags::empty(),
                None,
            );
        }
    }

    fn downgrade(&self) -> WeakPanel {
        WeakPanel {
            root: self.root.downgrade(),
            places_button: self.places_button.downgrade(),
            hotpaths_button: self.hotpaths_button.downgrade(),
            path_entry: self.path_entry.downgrade(),
            pages: self.pages.downgrade(),
            map_page: Rc::downgrade(&self.map_page),
            preview_page: Rc::downgrade(&self.preview_page),
            waiting: Rc::downgrade(&self.waiting),
            view: self.view.downgrade(),
            store: self.store.downgrade(),
            filtered: self.filtered.downgrade(),
            sorted: self.sorted.downgrade(),
            selection: self.selection.downgrade(),
            info_label: self.info_label.downgrade(),
            status_label: self.status_label.downgrade(),
            columns: Rc::downgrade(&self.columns),
            state: Rc::downgrade(&self.state),
        }
    }

    fn load(&self, goal: Goal, arrival: Arrival) {
        let target = match &goal {
            Goal::At(location) => location.clone(),
            Goal::Path(path) => Location::Dir(path.clone()),
            Goal::FirstOf(paths) => Location::Dir(paths[0].clone()),
        };
        let target_text = target.entry_text();
        let (generation, show_hidden) = {
            let mut state = self.state.borrow_mut();
            state.generation.set(state.generation.get().wrapping_add(1));
            state.loading = Some(target);
            (state.generation.get(), state.show_hidden)
        };
        self.path_entry.set_text(&target_text);

        let (sender, receiver) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = sender.send_blocking(read_goal(goal, show_hidden));
        });

        if self.is_waiting() {
            self.waiting.show(Some(&target_text));
        } else if !arrival.quiet {
            let weak = self.downgrade();
            glib::timeout_add_local_once(wait::NOTICE_DELAY, move || {
                if let Some(panel) = weak.upgrade() {
                    let current = {
                        let state = panel.state.borrow();
                        state.loading.is_some() && state.generation.get() == generation
                    };
                    if current {
                        panel.waiting.show(Some(&target_text));
                    }
                }
            });
        }

        let weak = self.downgrade();
        glib::spawn_future_local(async move {
            let result = receiver.recv().await.unwrap_or_else(|_| {
                Err(LoadError {
                    message: "Čtení adresáře selhalo".to_owned(),
                    parent: None,
                })
            });
            let Some(panel) = weak.upgrade() else {
                return;
            };
            if panel.state.borrow().generation.get() != generation {
                return;
            }
            panel.state.borrow_mut().loading = None;
            panel.waiting.show(None);
            match result {
                Ok((location, listing)) => {
                    if let Some(name) = arrival.focus {
                        let dir = location.display();
                        let path = dir.join(name);
                        panel.show_despite_filter(&path);
                        panel.state.borrow_mut().pending_cursor = Some((dir, path));
                    }
                    panel.apply_listing(location, listing, arrival.history, arrival.quiet);
                }
                Err(error) => {
                    panel.restore_path_entry();
                    if !arrival.quiet {
                        panel.show_message(&error.message);
                    } else if let Some(parent) = error.parent {
                        // The shown directory was deleted or unmounted: go to the nearest
                        // existing parent instead of showing entries that no longer exist.
                        panel.navigate(&parent);
                    }
                }
            }
        });
    }

    fn apply_listing(&self, location: Location, listing: DirectoryListing, history: Option<usize>, quiet: bool) {
        let same_directory = self.state.borrow().location == location;
        let dir = location.display();
        // Replacing the rows destroys the focused row widget, so remember whether the list
        // had keyboard focus and give it back afterwards.
        let had_focus = self.has_focus();
        let previous_cursor = same_directory.then(|| self.list_cursor_path()).flatten();
        let previous_position = self.selection.selected();
        let mut marked_paths = HashSet::new();
        let mut dir_sizes = HashMap::new();
        if same_directory {
            for entry in self.store.iter::<EntryObject>().flatten() {
                entry.with_entry(|item| {
                    if entry.is_marked() {
                        marked_paths.insert(item.path.clone());
                    }
                    // Not the size of a database, which the listing knows better.
                    if let Ok(size) = u64::try_from(entry.dir_size()) {
                        dir_sizes.insert(item.path.clone(), size);
                    }
                });
            }
        }

        let parent_row = self
            .state
            .borrow()
            .show_parent_entry
            .then(|| location.parent())
            .flatten()
            .map(|parent| EntryObject::new(FileEntry::parent_link(parent)));
        let items: Vec<EntryObject> = parent_row
            .into_iter()
            .chain(listing.entries.into_iter().map(|entry| {
                let marked = marked_paths.contains(&entry.path);
                let size = dir_sizes.get(&entry.path).copied();
                let object = EntryObject::new(entry);
                object.set_marked(marked);
                if let Some(size) = size {
                    object.set_dir_size(size as i64);
                }
                object
            }))
            .collect();
        self.state.borrow_mut().map.frozen = true;
        if !same_directory && !self.filter().is_empty() {
            // The filter belongs to the directory left. Its list is emptied first, so that it is
            // not sorted whole again.
            self.store.remove_all();
            self.state.borrow_mut().filter.clear();
            self.install_filter();
        }
        self.store.splice(0, self.store.n_items(), &items);

        {
            let mut state = self.state.borrow_mut();
            state.location = location.clone();
            state.disk_space = listing.disk_space;
            state.note = listing.note.clone();
            match history {
                Some(position) => state.history_pos = position,
                None => {
                    if state.history.get(state.history_pos) != Some(&dir) {
                        let keep = (state.history_pos + 1).min(state.history.len());
                        state.history.truncate(keep);
                        state.history.push(dir.clone());
                        if state.history.len() > HISTORY_LIMIT {
                            state.history.remove(0);
                        }
                        state.history_pos = state.history.len() - 1;
                    }
                }
            }
        }
        self.path_entry.set_text(&location.entry_text());
        match &location {
            Location::Dir(real) => self.watch_directory(real),
            Location::Archive { .. } | Location::Remote { .. } | Location::Cloud(_) | Location::Sql(_) => self.unwatch(),
        }
        let title = if matches!(location, Location::Sql(_)) { "Řádků" } else { PERMISSIONS_TITLE };
        self.columns.permissions.set_title(Some(title));

        let pending_path = {
            let mut state = self.state.borrow_mut();
            if state
                .pending_cursor
                .as_ref()
                .is_some_and(|(pending_dir, _)| pending_dir == &dir)
            {
                state.pending_cursor.take().map(|(_, path)| path)
            } else {
                None
            }
        };

        let desired_path = pending_path.or(previous_cursor);
        let count = self.sorted.n_items();
        let position = desired_path
            .as_ref()
            .and_then(|path| self.find_sorted_path(path))
            // A deleted cursor item: stay at the same row rather than jumping to the top.
            .or_else(|| {
                (same_directory && previous_position != gtk::INVALID_LIST_POSITION && count > 0)
                    .then(|| previous_position.min(count - 1))
            })
            .or_else(|| (count > 0).then_some(0));
        if let Some(position) = position {
            self.move_cursor_focus(position, had_focus);
        }
        if had_focus && !self.has_focus() {
            self.view.grab_focus();
        }
        self.state.borrow_mut().map.frozen = false;
        if self.map_active() {
            // The directory the user came from is selected, as in the list.
            if same_directory {
                self.follow_cursor();
            } else {
                self.map().select(self.list_cursor_name());
            }
            self.update_map(same_directory && !quiet);
            self.update_map_labels();
        }
        // The list does not tell when the file a link leads to has changed.
        let on_link = self.list_row().is_some_and(|row| row.with_entry(|item| item.kind == EntryKind::Symlink));
        self.update_preview(same_directory && (!quiet || on_link));
        self.update_info();
        self.update_status();

        if !listing.warnings.is_empty() && !quiet {
            let mut message = format!("Varování při čtení adresáře {}:", dir.to_string_lossy());
            for warning in listing.warnings.iter().take(10) {
                message.push_str(&format!(
                    "\n{}: {}",
                    warning.source.to_string_lossy(),
                    warning.error
                ));
            }
            if listing.warnings.len() > 10 {
                message.push_str(&format!("\n… a dalších {}", listing.warnings.len() - 10));
            }
            self.show_message(&message);
        }
    }

    /// Watches the current directory with inotify (via GIO) and refreshes the listing shortly
    /// after changes, so external modifications show up without Ctrl+R.
    fn watch_directory(&self, dir: &Path) {
        if self.state.borrow().monitored_dir.as_deref() == Some(dir) {
            return;
        }
        let monitor = gio::File::for_path(dir)
            .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
            .ok();
        if let Some(monitor) = &monitor {
            monitor.set_rate_limit(500);
            let weak = self.downgrade();
            monitor.connect_changed(move |_, _, _, event| {
                if matches!(
                    event,
                    gio::FileMonitorEvent::ChangesDoneHint | gio::FileMonitorEvent::PreUnmount
                ) {
                    return;
                }
                if let Some(panel) = weak.upgrade() {
                    panel.schedule_refresh();
                }
            });
        }
        let mut state = self.state.borrow_mut();
        if let Some(old) = state.monitor.take() {
            old.cancel();
        }
        state.monitor = monitor;
        state.monitored_dir = Some(dir.to_path_buf());
    }

    fn unwatch(&self) {
        let mut state = self.state.borrow_mut();
        if let Some(old) = state.monitor.take() {
            old.cancel();
        }
        state.monitored_dir = None;
    }

    fn schedule_refresh(&self) {
        if std::mem::replace(&mut self.state.borrow_mut().refresh_pending, true) {
            return;
        }
        let weak = self.downgrade();
        glib::timeout_add_local_once(Duration::from_millis(300), move || {
            if let Some(panel) = weak.upgrade() {
                panel.state.borrow_mut().refresh_pending = false;
                if panel.state.borrow().loading.is_some() {
                    // The refresh must not stop the directory being opened.
                    panel.schedule_refresh();
                } else {
                    panel.load(Goal::At(panel.location()), Arrival { quiet: true, ..Arrival::default() });
                }
            }
        });
    }

    fn update_info(&self) {
        let query = self.state.borrow().quick_search.clone();
        if !query.is_empty() {
            self.info_label
                .set_markup(&format!("Rychlé hledání: <b>{}</b>", glib::markup_escape_text(&query)));
            return;
        }
        let row = self.list_row();
        if row.as_ref().is_some_and(|entry| entry.with_entry(FileEntry::is_parent)) {
            self.info_label.set_text("..   (nadřazená složka)");
            return;
        }
        let text = row
            .map(|entry| {
                let size = entry.display_size();
                entry.with_entry(|item| {
                    let mut text = item.name.to_string_lossy().into_owned();
                    if let Some(target) = &item.link_target {
                        text.push_str(" → ");
                        text.push_str(&target.to_string_lossy());
                    }
                    text.push_str(&format!("   {size}   {}   {}", format_modified(item.modified), item.mode_text()));
                    // Local files on Windows and files in the cloud have no owner and group.
                    if item.attributes.is_none() && !(item.owner.is_empty() && item.group.is_empty()) {
                        text.push_str(&format!("   {}:{}", item.owner, item.group));
                    }
                    text
                })
            })
            .unwrap_or_default();
        self.info_label.set_text(&text);
    }

    fn update_status(&self) {
        let mut totals = Totals::default();
        for entry in entries(&self.filtered) {
            if entry.with_entry(FileEntry::is_parent) {
                continue;
            }
            let is_dir = entry.with_entry(FileEntry::is_dir_like);
            let size = entry.effective_size();
            if is_dir {
                totals.dirs += 1;
            } else {
                totals.files += 1;
            }
            totals.bytes += size;
            if entry.is_marked() {
                if is_dir {
                    totals.marked_dirs += 1;
                } else {
                    totals.marked_files += 1;
                }
                totals.marked_bytes += size;
            }
        }
        let mut text = if totals.marked_files + totals.marked_dirs > 0 {
            format!(
                "Vybráno {} z {} souborů, {} z {} adresářů — {} z {}",
                totals.marked_files,
                totals.files,
                totals.marked_dirs,
                totals.dirs,
                format_bytes(totals.marked_bytes),
                format_bytes(totals.bytes)
            )
        } else {
            format!(
                "{} souborů, {} adresářů — {}",
                totals.files,
                totals.dirs,
                format_bytes(totals.bytes)
            )
        };
        let filter = self.filter();
        if !filter.is_empty() {
            let (mut all, mut marked) = (0, 0);
            for entry in self.store.iter::<EntryObject>().flatten() {
                all += u64::from(!entry.with_entry(FileEntry::is_parent));
                marked += u64::from(entry.is_marked());
            }
            let hidden_marks = match marked - totals.marked_files - totals.marked_dirs {
                0 => String::new(),
                count => format!(", skryté označené: {count}"),
            };
            text.insert_str(0, &format!("Filtr „{filter}“: {} z {all}{hidden_marks}   |   ", totals.files + totals.dirs));
        }
        if let Some(note) = &self.state.borrow().note {
            text.insert_str(0, &format!("{note}   |   "));
        }
        if let Some(space) = self.state.borrow().disk_space {
            text.push_str(&format!(
                "   |   Volno {} z {}",
                format_bytes(space.available),
                format_bytes(space.total)
            ));
        }
        self.status_label.set_text(&text);
    }

    fn find_sorted_path(&self, path: &Path) -> Option<u32> {
        (0..self.sorted.n_items()).find(|&position| {
            self.sorted
                .item(position)
                .and_then(|item| item.downcast::<EntryObject>().ok())
                .is_some_and(|entry| entry.with_entry(|entry| entry.path == path))
        })
    }

    fn restore_path_entry(&self) {
        let text = self.state.borrow().location.entry_text();
        self.path_entry.set_text(&text);
    }

    fn show_message(&self, message: &str) {
        let parent = self.root.root().and_downcast::<gtk::Window>();
        let dialog = gtk::AlertDialog::builder()
            .modal(true)
            .message(message)
            .build();
        dialog.show(parent.as_ref());
    }
}

/// Reads the sizes under a location, passing on finished parts about ten times a second.
fn scan_location(
    location: &Location,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(Vec<Node>, Counts) -> bool,
) -> Result<(), String> {
    let mut tree = None;
    let mut session = None;
    let mut list = |dir: &Path| -> Result<Vec<Listed>, String> {
        match location {
            Location::Dir(_) => treemap::list_local(dir),
            Location::Archive { archive, .. } => {
                let tree = match &tree {
                    Some(tree) => tree,
                    None => tree.insert(ArchiveTree::new(&archive::index(archive)?.entries)),
                };
                tree.list(dir)
            }
            // `dir` is relative to the shown directory, which stands for the root.
            Location::Cloud(place) => {
                let parts = dir.components().filter_map(|part| match part {
                    std::path::Component::Normal(name) => name.to_str(),
                    _ => None,
                });
                let place = parts.fold(place.clone(), |place, name| place.join(name));
                let service = drive::global().and_then(|drives| drives.service_of(&place));
                let items = service.and_then(|service| service.list(&place.path, cancel)).map_err(|error| error.to_string())?;
                Ok(items
                    .into_iter()
                    .map(|item| Listed {
                        kind: match item.kind {
                            ItemKind::Directory => EntryKind::Directory,
                            ItemKind::File => EntryKind::File,
                            ItemKind::DirectoryLink | ItemKind::Special => EntryKind::Other,
                        },
                        size: item.size,
                        name: item.name.into(),
                    })
                    .collect())
            }
            Location::Sql(place) => {
                let parts = dir.components().filter_map(|part| match part {
                    std::path::Component::Normal(name) => sql::Place::parse(&place.path().join(name)),
                    _ => None,
                });
                sql::read_sizes(&parts.last().unwrap_or_else(|| place.clone()))
            }
            Location::Remote { id, .. } => {
                let session = match &mut session {
                    Some(session) => session,
                    // Separate from browsing, which would wait for the scan otherwise.
                    None => session.insert(crate::remote::conn::get(id).ok_or("server není připojen")?.session()?),
                };
                let entries = session.read_dir(dir).map_err(|error| error.to_string())?;
                Ok(entries
                    .into_iter()
                    .filter(|entry| entry.is_safe_name())
                    .map(|entry| Listed {
                        kind: if entry.attrs.is_dir() {
                            EntryKind::Directory
                        } else if entry.attrs.is_file() {
                            EntryKind::File
                        } else {
                            EntryKind::Other
                        },
                        size: entry.attrs.size.unwrap_or(0),
                        name: entry.name,
                    })
                    .collect())
            }
        }
    };
    let cloud_root = PathBuf::from("/");
    let start = match location {
        Location::Dir(dir) => dir,
        Location::Cloud(_) | Location::Sql(_) => &cloud_root,
        Location::Archive { inner, .. } => inner,
        Location::Remote { path, .. } => path,
    };

    const INTERVAL: Duration = Duration::from_millis(120);
    let batch = RefCell::new((Vec::new(), Counts::default(), Instant::now()));
    let report = RefCell::new(report);
    let flush = |force: bool| {
        let (nodes, counts, last) = &mut *batch.borrow_mut();
        if !force && last.elapsed() < INTERVAL {
            return true;
        }
        *last = Instant::now();
        (report.borrow_mut())(std::mem::take(nodes), *counts)
    };
    let mut progress = |counts: Counts| {
        batch.borrow_mut().1 = counts;
        flush(false);
    };
    let mut scanner = Scanner {
        list: &mut list,
        cancel,
        counts: Counts::default(),
        progress: &mut progress,
    };
    let result = scanner.run(start, &mut |node| {
        batch.borrow_mut().0.push(node);
        flush(false)
    });
    let counts = scanner.counts;
    batch.borrow_mut().1 = counts;
    flush(true);
    result
}

/// Rows of a model over the list. The models filtering and sorting it do not tell the type of
/// their items, so the typed iterator of GIO refuses them.
fn entries(model: &impl IsA<gio::ListModel>) -> impl Iterator<Item = EntryObject> + '_ {
    (0..model.n_items()).filter_map(|position| model.item(position).and_downcast())
}

fn expand_tilde(path: &Path) -> PathBuf {
    let Ok(rest) = path.strip_prefix("~") else {
        return path.to_path_buf();
    };
    let Some(home) = portable::home_dir() else {
        return path.to_path_buf();
    };
    home.join(rest)
}

fn compare_name_entries(left: &FileEntry, right: &FileEntry) -> Ordering {
    left.sort_key.cmp(&right.sort_key).then_with(|| {
        left.name
            .as_os_str()
            .as_bytes()
            .cmp(right.name.as_os_str().as_bytes())
    })
}

fn entry_sorter(
    compare: impl Fn(&FileEntry, &EntryObject, &FileEntry, &EntryObject) -> Ordering + 'static,
) -> gtk::CustomSorter {
    gtk::CustomSorter::new(move |left, right| {
        let left = left.downcast_ref::<EntryObject>().expect("entry object");
        let right = right.downcast_ref::<EntryObject>().expect("entry object");
        left.with_entry(|l| right.with_entry(|r| compare(l, left, r, right)))
            .into()
    })
}

const NOTIFY_KEY: &str = "salamander-rs-notify";

fn make_factory(kind: CellKind, store: &gio::ListStore, cells: &Cells) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let weak_store = store.downgrade();
    let known = Rc::clone(cells);
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        let child: gtk::Widget = match kind {
            CellKind::Name => {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                row.append(&gtk::Image::new());
                let label = gtk::Label::new(None);
                label.set_xalign(0.0);
                label.set_ellipsize(gtk::pango::EllipsizeMode::End);
                row.append(&label);
                row.upcast()
            }
            _ => {
                let label = gtk::Label::new(None);
                label.set_xalign(match kind {
                    CellKind::Marked => 0.5,
                    CellKind::Size => 1.0,
                    _ => 0.0,
                });
                if matches!(kind, CellKind::Permissions) {
                    label.add_css_class("monospace");
                }
                if matches!(kind, CellKind::Owner | CellKind::Extension) {
                    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
                }
                label.upcast()
            }
        };

        // Ctrl+click toggles the mark like in Salamander.
        let click = gtk::GestureClick::new();
        let weak_item = item.downgrade();
        let weak_store = weak_store.clone();
        click.connect_pressed(move |gesture, _, _, _| {
            if !gesture
                .current_event_state()
                .contains(gtk::gdk::ModifierType::CONTROL_MASK)
            {
                return;
            }
            let (Some(item), Some(store)) = (weak_item.upgrade(), weak_store.upgrade()) else {
                return;
            };
            if let Some(entry) = item
                .item()
                .and_downcast::<EntryObject>()
                .filter(|entry| !entry.with_entry(FileEntry::is_parent))
            {
                entry.set_marked(!entry.is_marked());
                // Lets the panel refresh its status line (rows are kept for the same item).
                if let Some(position) = store.find(&entry) {
                    store.items_changed(position, 1, 1);
                }
            }
        });
        child.add_controller(click);
        item.set_child(Some(&child));
        known.borrow_mut().insert(child, item.downgrade());
    });
    let known = Rc::clone(cells);
    factory.connect_teardown(move |_, item| {
        if let Some(child) = item.downcast_ref::<gtk::ListItem>().and_then(|item| item.child()) {
            known.borrow_mut().remove(&child);
        }
    });

    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        let Some(child) = item.child() else {
            return;
        };
        let Some(entry) = item.item().and_downcast::<EntryObject>() else {
            return;
        };
        update_cell(kind, &child, &entry);
        // Marks and computed sizes change without the item being replaced in the model, so
        // the cell follows property notifications.
        let weak_child = child.downgrade();
        let handler = entry.connect_notify_local(None, move |entry, _| {
            if let Some(child) = weak_child.upgrade() {
                update_cell(kind, &child, entry);
            }
        });
        unsafe {
            child.set_data(NOTIFY_KEY, (entry.downgrade(), handler));
        }
    });

    factory.connect_unbind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        if let Some(child) = item.child() {
            let data = unsafe {
                child.steal_data::<(glib::WeakRef<EntryObject>, glib::SignalHandlerId)>(NOTIFY_KEY)
            };
            if let Some((entry, handler)) = data {
                if let Some(entry) = entry.upgrade() {
                    entry.disconnect(handler);
                }
            }
        }
    });

    factory
}

fn icon_for(entry: &FileEntry) -> gio::Icon {
    if entry.is_parent() {
        return gio::ThemedIcon::new("go-up").upcast();
    }
    let content_type = if entry.is_dir_like() {
        glib::GString::from("inode/directory")
    } else if entry.kind == EntryKind::Symlink {
        glib::GString::from("inode/symlink")
    } else if entry.kind == EntryKind::Other {
        glib::GString::from("inode/x-generic")
    } else if entry.mode & 0o111 != 0 && entry.extension().is_empty() {
        glib::GString::from("application/x-executable")
    } else {
        gio::content_type_guess(Some(Path::new(&entry.name)), None).0
    };
    gio::content_type_get_icon(&content_type)
}

fn update_cell(kind: CellKind, child: &gtk::Widget, entry: &EntryObject) {
    if entry.is_marked() {
        child.add_css_class("marked");
    } else {
        child.remove_css_class("marked");
    }
    let label = match kind {
        CellKind::Name => child
            .last_child()
            .and_downcast::<gtk::Label>()
            .expect("name label"),
        _ => child.clone().downcast::<gtk::Label>().expect("cell label"),
    };
    let text = match kind {
        CellKind::Marked => if entry.is_marked() { "●" } else { "" }.to_owned(),
        CellKind::Name => entry.with_entry(|item| {
            if let Some(image) = child.first_child().and_downcast::<gtk::Image>() {
                image.set_from_gicon(&icon_for(item));
            }
            if item.is_hidden() {
                label.add_css_class("dim-label");
            } else {
                label.remove_css_class("dim-label");
            }
            if item.kind == EntryKind::Symlink {
                label.add_css_class("symlink");
            } else {
                label.remove_css_class("symlink");
            }
            item.name.to_string_lossy().into_owned()
        }),
        CellKind::Extension => entry.with_entry(|item| item.extension().to_owned()),
        CellKind::Size => entry.display_size(),
        _ if entry.with_entry(FileEntry::is_parent) => String::new(),
        CellKind::Modified => entry.with_entry(|item| format_modified(item.modified)),
        CellKind::Permissions => entry.with_entry(FileEntry::mode_text),
        CellKind::Owner if entry.with_entry(|item| item.owner.is_empty() && item.group.is_empty()) => String::new(),
        CellKind::Owner => entry.with_entry(|item| format!("{}:{}", item.owner, item.group)),
    };
    label.set_text(&text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_of_names() {
        let matches = |text: &str, anywhere: bool, name: &str| {
            NameFilter::new(text, anywhere).expect("filter").matches(&name.to_lowercase())
        };
        assert!(NameFilter::new("", true).is_none());
        // Anywhere in the name, whatever the case.
        assert!(matches("ROK", true, "zpráva-rok-2025.pdf"));
        assert!(matches("Žluť", true, "moje ŽLUŤOUČKÝ.txt"));
        assert!(!matches("rok", true, "zpráva.pdf"));
        // At the beginning.
        assert!(matches("zpr", false, "Zpráva.pdf"));
        assert!(!matches("rok", false, "zpráva-rok-2025.pdf"));
        // Without diacritics also names that have them, but not the other way.
        assert!(matches("prilis", true, "Moje Příliš.txt"));
        assert!(matches("z*kun", false, "Žluťoučký kůň.txt"));
        assert!(!matches("příliš", true, "prilis.txt"));
        // Wildcards in both.
        assert!(matches("rok*.pdf", true, "zpráva-rok-2025.pdf"));
        assert!(!matches("rok*.pdf", false, "zpráva-rok-2025.pdf"));
        assert!(matches("*rok", false, "zpráva-rok-2025.pdf"));
        assert!(matches("img_???.", false, "IMG_001.jpg"));
        assert!(!matches("img_???.", false, "IMG_01.jpg"));
        assert!(matches("*.*", true, "Makefile"));
        assert!(matches("*.txt", false, "*copy.txt"));
        assert!(matches("*.*", false, "***abc"));
        // Nothing else is special.
        assert!(matches("[a]", true, "x[a].txt"));
        assert!(!matches("[a]", true, "a.txt"));
    }

    #[test]
    fn parent_locations() {
        assert_eq!(Location::Dir(PathBuf::from("/")).parent(), None);
        assert_eq!(Location::Dir(PathBuf::from("/home/me")).parent(), Some(PathBuf::from("/home")));
        let archive = |inner: &str| Location::Archive {
            archive: PathBuf::from("/data/a.zip"),
            inner: PathBuf::from(inner),
        };
        assert_eq!(archive("").parent(), Some(PathBuf::from("/data")));
        assert_eq!(archive("dir/sub").parent(), Some(PathBuf::from("/data/a.zip/dir")));
        let remote = |path: &str| Location::Remote { id: "abc".to_owned(), path: PathBuf::from(path) };
        assert_eq!(remote("/").parent(), None);
        assert_eq!(remote("/srv").parent(), Some(PathBuf::from("sftp://abc/")));
        assert_eq!(remote("/srv/www").parent(), Some(PathBuf::from("sftp://abc/srv")));
    }
}
