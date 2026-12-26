//! The preview of the item under the cursor. Like the size map it takes the place of the other
//! panel and follows the cursor of the list.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gtk::glib;
use gtk::prelude::*;

use super::{bottom_labels, heading_buttons, EntryObject, Location, Panel};
use crate::model::{format_modified, EntryKind, FileEntry};
use crate::preview::{self, Content, Preview, Source};
use crate::sql;
use crate::tree_ui::{FolderTree, TreeStep};
use crate::wait::NOTICE_DELAY;

/// Files the cursor only passes are not read.
const PAUSE: Duration = Duration::from_millis(100);
/// Threads that may be stuck on a slow disk before new files have to wait for them.
const MAX_RUNNING: usize = 3;

/// Tells whether the file has changed since it was read.
type Stamp = (PathBuf, u64, Option<SystemTime>);

#[derive(Default)]
pub(super) struct PreviewState {
    active: bool,
    /// The user reads the preview: the keyboard is there instead of the list. Operations still
    /// act on the list.
    reading: bool,
    /// What is shown or being read.
    stamp: Option<Stamp>,
    /// Number of the last request; answers to older ones are thrown away.
    generation: u64,
    running: usize,
    /// The last request waits until one of the running threads ends.
    queued: bool,
    cancel: Arc<AtomicBool>,
}

pub(super) struct PreviewPage {
    pub root: gtk::Box,
    pub places_button: gtk::Button,
    pub hotpaths_button: gtk::Button,
    pub title: gtk::Label,
    /// The text, or the picture with the message over it.
    content: gtk::Stack,
    text: gtk::TextView,
    text_scroll: gtk::ScrolledWindow,
    tree: FolderTree,
    picture_page: gtk::Overlay,
    picture: gtk::Picture,
    message: gtk::Label,
    info: gtk::Label,
    status: gtk::Label,
}

impl PreviewPage {
    pub fn new() -> PreviewPage {
        let (places_button, hotpaths_button) = heading_buttons();
        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        heading.append(&places_button);
        heading.append(&hotpaths_button);
        heading.append(&title);

        let text = gtk::TextView::new();
        text.set_editable(false);
        // Without a cursor the arrows scroll.
        text.set_cursor_visible(false);
        text.set_monospace(true);
        text.set_left_margin(6);
        text.set_right_margin(6);
        let text_scroll = gtk::ScrolledWindow::new();
        text_scroll.set_child(Some(&text));
        let picture = gtk::Picture::new();
        picture.set_content_fit(gtk::ContentFit::ScaleDown);
        // Also while there is only a message, because a label cannot have the focus.
        picture.set_focusable(true);
        let message = gtk::Label::new(None);
        message.set_wrap(true);
        message.set_justify(gtk::Justification::Center);
        message.set_margin_start(12);
        message.set_margin_end(12);
        message.add_css_class("dim-label");
        let picture_page = gtk::Overlay::new();
        picture_page.set_child(Some(&picture));
        picture_page.add_overlay(&message);
        let content = gtk::Stack::new();
        content.set_vexpand(true);
        content.set_hexpand(true);
        content.add_child(&picture_page);
        content.add_child(&text_scroll);
        let tree = FolderTree::new();
        content.add_child(tree.widget());

        let (info, status) = bottom_labels();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.append(&heading);
        root.append(&content);
        root.append(&info);
        root.append(&status);
        PreviewPage {
            root,
            places_button,
            hotpaths_button,
            title,
            content,
            text,
            text_scroll,
            tree,
            picture_page,
            picture,
            message,
            info,
            status,
        }
    }

    fn shows_tree(&self) -> bool {
        self.content.visible_child().as_ref() == Some(self.tree.widget())
    }

    fn focus(&self) {
        if self.shows_tree() {
            self.tree.focus();
        } else if self.content.visible_child().as_ref() == Some(self.text_scroll.upcast_ref()) {
            self.text.grab_focus();
        } else {
            self.picture.grab_focus();
        }
    }

    /// `path` is the item shown.
    fn show(&self, preview: Preview, path: &Path) {
        let had_focus = self.content.focus_child().is_some();
        if let Content::Tree(tree) = preview.content {
            let is_other = !self.shows_tree();
            self.tree.set_tree(*tree, path.to_path_buf());
            self.content.set_visible_child(self.tree.widget());
            self.set_text("");
            self.picture.set_paintable(None::<&gtk::gdk::Paintable>);
            self.status.set_text(&preview.status);
            if had_focus && is_other {
                self.focus();
            }
            return;
        }
        // Large contents are not kept once they are not visible.
        let wrap = match preview.content {
            Content::Paragraphs(_) => gtk::WrapMode::WordChar,
            _ => gtk::WrapMode::None,
        };
        let (text, texture, message) = match preview.content {
            Content::Text(text) | Content::Paragraphs(text) => (text, None, String::new()),
            Content::Image(texture) => (String::new(), Some(texture), String::new()),
            Content::Message(message) => (String::new(), None, message),
            Content::Tree(_) => unreachable!("shown above"),
        };
        if text.is_empty() {
            self.content.set_visible_child(&self.picture_page);
        } else {
            self.content.set_visible_child(&self.text_scroll);
        }
        self.message.set_text(&message);
        self.picture.set_paintable(texture.as_ref());
        self.text.set_wrap_mode(wrap);
        self.set_text(&text);
        self.tree.clear();
        self.status.set_text(&preview.status);
        if had_focus {
            self.focus();
        }
    }

    fn set_text(&self, text: &str) {
        // The same text read again stays where the user has scrolled it.
        let buffer = self.text.buffer();
        if buffer.text(&buffer.start_iter(), &buffer.end_iter(), true) != text {
            buffer.set_text(text);
            self.text_scroll.hadjustment().set_value(0.0);
            self.text_scroll.vadjustment().set_value(0.0);
        }
    }
}

impl Panel {
    /// The preview of this panel is shown (in the place of the other panel).
    pub fn preview_active(&self) -> bool {
        self.state.borrow().preview.active
    }

    /// The keyboard is in the preview.
    pub fn preview_reading(&self) -> bool {
        self.state.borrow().preview.reading
    }

    pub fn set_preview_reading(&self, reading: bool) {
        {
            let preview = &mut self.state.borrow_mut().preview;
            let reading = reading && preview.active;
            if std::mem::replace(&mut preview.reading, reading) == reading {
                return;
            }
        }
        self.preview_page.tree.search_end();
        self.finish_tree();
    }

    /// A large directory is read only for a moment, until the user works with its tree. Then it
    /// is worth reading the rest.
    fn finish_tree(&self) {
        if self.tree_targeted() && self.preview_page.tree.is_unfinished() {
            self.update_preview(true);
        }
    }

    // ---- Tree of a directory ----

    /// The user works with the item selected in the tree rather than with the list.
    pub fn tree_targeted(&self) -> bool {
        self.preview_reading() && self.preview_page.shows_tree()
    }

    #[cfg(test)]
    pub fn tree_info_text(&self) -> String {
        self.preview_page.info.text().into()
    }

    pub fn folder_tree(&self) -> &FolderTree {
        &self.preview_page.tree
    }

    pub fn tree_step(&self, step: TreeStep) {
        if !self.preview_page.tree.is_in_files() {
            self.preview_page.tree.step(step);
        }
    }

    pub fn tree_in_files(&self) -> bool {
        self.preview_page.tree.is_in_files()
    }

    /// Goes between the tree and the files below it. False when there is nowhere to go.
    pub fn tree_go_to_files(&self, files: bool) -> bool {
        self.preview_page.tree.go_to_files(files)
    }

    /// Path of the tree, when it belongs to the item under the cursor of the list. For a moment
    /// after the cursor has moved, the last tree is still there and nothing may act on it.
    fn tree_root(&self) -> Option<PathBuf> {
        self.preview_page.tree.root().filter(|root| self.list_cursor_path().as_ref() == Some(root))
    }

    /// An item in the tree was renamed.
    pub fn await_in_tree(&self, path: &Path) {
        self.preview_page.tree.await_item(path);
    }

    /// The item selected in the tree, for operations. Those inside an archive can be used only
    /// when the panel has the archive open.
    pub(super) fn tree_entry(&self) -> Option<EntryObject> {
        let tree = &self.preview_page.tree;
        let (root, selected) = (self.tree_root()?, tree.selected()?);
        if selected.path.as_os_str().is_empty() {
            return self.list_row();
        }
        let path = root.join(&selected.path);
        if !tree.in_archive() {
            return crate::model::stat_entry(&path).ok().map(EntryObject::new);
        }
        self.archive()?;
        let kind = match (selected.is_dir, selected.is_link) {
            (true, _) => EntryKind::Directory,
            (false, true) => EntryKind::Symlink,
            (false, false) => EntryKind::File,
        };
        Some(EntryObject::new(FileEntry::simple(path, kind, selected.size)))
    }

    fn tree_info(&self) -> String {
        let tree = &self.preview_page.tree;
        let mut info = tree.info();
        let inside = tree.selected().is_some_and(|selected| !selected.path.as_os_str().is_empty());
        if inside && tree.in_archive() && self.archive().is_none() {
            info.push_str("   (pracovat s ním jde až po otevření archivu, Enter)");
        }
        info
    }

    /// Opens in the list the directory selected in the tree, or the one with the selected file.
    pub fn open_from_tree(&self) {
        let tree = &self.preview_page.tree;
        let (Some(root), Some(selected)) = (self.tree_root(), tree.selected()) else { return };
        let path = if selected.path.as_os_str().is_empty() { root } else { root.join(selected.path) };
        self.set_preview_reading(false);
        self.focus();
        if selected.is_dir {
            self.navigate(&path);
        } else if let Some(parent) = path.parent() {
            self.navigate_and_focus(parent, Some(&path));
        }
    }

    pub(super) fn connect_tree(&self) {
        let weak = self.downgrade();
        self.preview_page.tree.connect_select(move || {
            if let Some(panel) = weak.upgrade() {
                panel.update_preview_labels();
            }
        });
        let weak = self.downgrade();
        self.preview_page.tree.connect_open(move || {
            if let Some(panel) = weak.upgrade() {
                panel.open_from_tree();
            }
        });
    }

    pub fn preview_widget(&self) -> &gtk::Box {
        &self.preview_page.root
    }

    pub(super) fn focus_preview(&self) {
        self.preview_page.focus();
    }

    fn preview_host(&self) -> Option<gtk::Stack> {
        self.preview_page.root.parent().and_downcast()
    }

    pub fn show_preview(&self) {
        let Some(host) = self.preview_host().filter(|_| !self.preview_active()) else {
            return;
        };
        self.hide_map();
        self.state.borrow_mut().preview.active = true;
        host.set_visible_child(&self.preview_page.root);
        self.update_preview(true);
    }

    pub fn hide_preview(&self) {
        let Some(host) = self.preview_host().filter(|_| self.preview_active()) else {
            return;
        };
        let was_reading = self.preview_reading();
        self.next_generation();
        {
            let preview = &mut self.state.borrow_mut().preview;
            preview.active = false;
            preview.reading = false;
            preview.stamp = None;
        }
        // First, otherwise the panel that appears would take the focus and become the active one.
        if was_reading {
            self.focus();
        }
        host.set_visible_child(&host.first_child().expect("page with the list"));
        self.preview_page.show(Preview::message(""), Path::new(""));
    }

    /// Throws away what is being read.
    fn next_generation(&self) -> u64 {
        let preview = &mut self.state.borrow_mut().preview;
        preview.cancel.store(true, Ordering::Relaxed);
        preview.cancel = Arc::default();
        preview.queued = false;
        preview.generation += 1;
        preview.generation
    }

    /// Shows the item under the cursor. It is read only when it is another one or has changed,
    /// or when `again` is set.
    pub(super) fn update_preview(&self, again: bool) {
        if !self.preview_active() || self.state.borrow().map.frozen {
            return;
        }
        let stamp = self.list_row().map(|row| row.with_entry(|item| (item.path.clone(), item.size, item.modified)));
        if !again && self.state.borrow().preview.stamp == stamp {
            return;
        }
        self.state.borrow_mut().preview.stamp = stamp;
        let generation = self.next_generation();
        let weak = self.downgrade();
        glib::timeout_add_local_once(PAUSE, move || {
            if let Some(panel) = weak.upgrade() {
                panel.read_preview(generation);
            }
        });
    }

    fn is_last_preview(&self, generation: u64) -> bool {
        let preview = &self.state.borrow().preview;
        preview.active && preview.generation == generation
    }

    fn read_preview(&self, generation: u64) {
        if !self.is_last_preview(generation) {
            return;
        }
        let source = match self.preview_source() {
            Ok(source) => source,
            Err(message) => {
                self.preview_page.show(Preview::message(message), Path::new(""));
                self.update_preview_labels();
                return;
            }
        };
        let path = self.state.borrow().preview.stamp.as_ref().map(|(path, ..)| path.clone()).unwrap_or_default();
        let patient = self.preview_reading();
        let cancel = {
            let preview = &mut self.state.borrow_mut().preview;
            if preview.running >= MAX_RUNNING {
                preview.queued = true;
                None
            } else {
                preview.running += 1;
                Some(Arc::clone(&preview.cancel))
            }
        };

        // The last file stays until then, so that the preview does not flicker.
        let weak = self.downgrade();
        let shown_path = path.clone();
        glib::timeout_add_local_once(NOTICE_DELAY, move || {
            let Some(panel) = weak.upgrade().filter(|panel| panel.is_last_preview(generation)) else { return };
            if panel.state.borrow().preview.cancel.load(Ordering::Relaxed) {
                return;
            }
            let page = &panel.preview_page;
            if page.tree.root().as_deref() == Some(&shown_path) {
                // The user may already walk in it.
                page.status.set_text("Dočítám strom…");
            } else {
                page.show(Preview::message("Načítám…"), &shown_path);
                panel.update_preview_labels();
            }
        });

        let Some(cancel) = cancel else { return };
        let show_hidden = self.show_hidden();
        let (sender, receiver) = async_channel::bounded(1);
        let thread_cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            let _ = sender.send_blocking(preview::load(&source, show_hidden, patient, &thread_cancel));
        });
        let weak = self.downgrade();
        glib::spawn_future_local(async move {
            let result = receiver.recv().await;
            let Some(panel) = weak.upgrade() else { return };
            let queued = {
                let preview = &mut panel.state.borrow_mut().preview;
                preview.running -= 1;
                std::mem::take(&mut preview.queued).then_some(preview.generation)
            };
            if panel.is_last_preview(generation) {
                // Done; nothing is awaited any more.
                cancel.store(true, Ordering::Relaxed);
                let preview = result.unwrap_or_else(|_| Preview::message("Náhled nelze zobrazit."));
                panel.preview_page.show(preview, &path);
                panel.update_preview_labels();
                // The user may have come here before there was a tree.
                if !patient {
                    panel.finish_tree();
                }
            } else if let Some(waiting) = queued {
                panel.read_preview(waiting);
            }
        });
    }

    /// What to read, or a message why nothing is read.
    fn preview_source(&self) -> Result<Source, String> {
        let row = self.list_row().ok_or("Není co zobrazit.")?;
        let location = self.location();
        row.with_entry(|item| {
            if item.is_parent() {
                return Err("Nadřazená složka".to_owned());
            }
            match location {
                Location::Dir(_) => Ok(Source::Local(item.path.clone())),
                Location::Archive { archive, .. } => match item.kind {
                    EntryKind::File | EntryKind::Directory => {
                        let inner = item.path.strip_prefix(&archive).map_err(|error| error.to_string())?.to_path_buf();
                        Ok(Source::Member { archive, inner, is_dir: item.is_dir_like(), size: item.size })
                    }
                    _ => Err(match &item.link_target {
                        Some(target) => format!("Symbolický odkaz\n{}", target.to_string_lossy()),
                        None => "Zvláštní soubor nemá náhled.".to_owned(),
                    }),
                },
                Location::Cloud(_) if item.is_dir_like() => Err("Složka v cloudu".to_owned()),
                Location::Cloud(_) => {
                    Err("Soubor je v cloudu a náhled by ho stahoval.\nStáhne a zobrazí ho F3.".to_owned())
                }
                Location::Sql(_) => match sql::Place::parse(&item.path) {
                    // A view can be a long question to the server, and the cursor only passes by.
                    Some(_) if item.detail == sql::VIEW => Err("Pohled do databáze.\nZobrazí ho F3.".to_owned()),
                    Some(place) if place.table.is_some() => Ok(Source::Table(place)),
                    _ => Err("Databáze".to_owned()),
                },
                Location::Remote { .. } if item.is_dir_like() => Err("Složka na serveru".to_owned()),
                Location::Remote { .. } => {
                    Err("Soubor je na serveru a náhled by ho stahoval.\nStáhne a zobrazí ho F3.".to_owned())
                }
            }
        })
    }

    fn update_preview_labels(&self) {
        let row = self.list_row().filter(|row| !row.with_entry(FileEntry::is_parent));
        let (title, info) = match &row {
            Some(row) => row.with_entry(|item| {
                let info = format!("{}   {}", row.display_size(), format_modified(item.modified));
                (format!("Náhled: {}", item.name.to_string_lossy()), info)
            }),
            None => ("Náhled".to_owned(), String::new()),
        };
        self.preview_page.title.set_text(&title);
        let page = &self.preview_page;
        match page.tree.search_text().filter(|_| page.shows_tree()) {
            Some(search) => page.info.set_markup(&search),
            None => page.info.set_text(&if page.shows_tree() { self.tree_info() } else { info }),
        }
    }
}
