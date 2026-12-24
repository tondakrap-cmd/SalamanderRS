//! The preview of the item under the cursor. Like the size map it takes the place of the other
//! panel and follows the cursor of the list.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gtk::glib;
use gtk::prelude::*;

use super::{bottom_labels, heading_buttons, Location, Panel};
use crate::model::{format_modified, EntryKind, FileEntry};
use crate::preview::{self, Content, Preview, Source};
use crate::sys;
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
            picture_page,
            picture,
            message,
            info,
            status,
        }
    }

    fn focus(&self) {
        if self.content.visible_child().as_ref() == Some(self.text_scroll.upcast_ref()) {
            self.text.grab_focus();
        } else {
            self.picture.grab_focus();
        }
    }

    fn show(&self, preview: Preview) {
        let had_focus = self.content.focus_child().is_some();
        // Large contents are not kept once they are not visible.
        let (text, texture, message) = match preview.content {
            Content::Text(text) => (text, None, String::new()),
            Content::Image(texture) => (String::new(), Some(texture), String::new()),
            Content::Message(message) => (String::new(), None, message),
        };
        if text.is_empty() {
            self.content.set_visible_child(&self.picture_page);
        } else {
            self.content.set_visible_child(&self.text_scroll);
        }
        self.message.set_text(&message);
        self.picture.set_paintable(texture.as_ref());
        self.text.buffer().set_text(&text);
        self.text_scroll.hadjustment().set_value(0.0);
        self.text_scroll.vadjustment().set_value(0.0);
        self.status.set_text(&preview.status);
        if had_focus {
            self.focus();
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
        let preview = &mut self.state.borrow_mut().preview;
        preview.reading = reading && preview.active;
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
        self.preview_page.show(Preview::message(""));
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
                self.update_preview_labels();
                self.preview_page.show(Preview::message(message));
                return;
            }
        };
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
        glib::timeout_add_local_once(NOTICE_DELAY, move || {
            let Some(panel) = weak.upgrade().filter(|panel| panel.is_last_preview(generation)) else { return };
            if !panel.state.borrow().preview.cancel.load(Ordering::Relaxed) {
                panel.update_preview_labels();
                panel.preview_page.show(Preview::message("Načítám…"));
            }
        });

        let Some(cancel) = cancel else { return };
        let show_hidden = self.show_hidden();
        let (sender, receiver) = async_channel::bounded(1);
        let thread_cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            let _ = sender.send_blocking(preview::load(&source, show_hidden, &thread_cancel));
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
                panel.update_preview_labels();
                panel.preview_page.show(result.unwrap_or_else(|_| Preview::message("Náhled nelze zobrazit.")));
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
                Location::Dir(_) if item.kind == EntryKind::File && sys::is_online_only(item.attributes) => {
                    Err("Soubor je jen v cloudu a náhled by ho stáhl.\nZobrazí ho F3.".to_owned())
                }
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
        self.preview_page.info.set_text(&info);
    }
}
