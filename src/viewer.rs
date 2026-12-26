use std::cell::Cell;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;

use crate::document::{self, Document, Failure, Limit};
use crate::model::format_bytes;
use crate::pdf_view::PdfView;
use crate::text::{self, Encoding};
use crate::wait;

const MAX_BYTES: usize = 10 * 1024 * 1024;
const MAX_HEX_BYTES: usize = 64 * 1024;
/// Rows of a spreadsheet.
const MAX_ROWS: usize = 100_000;

impl ViewerState {
    /// The page is visible rather than the text.
    fn visible_pdf(&self) -> Option<&PdfView> {
        self.pdf.as_ref().filter(|_| !self.hex.get() && self.encoding.get().is_none())
    }
}

struct Rendered {
    text: String,
    status: String,
}

struct Contents {
    /// Size of the file.
    size: u64,
    /// Its beginning.
    data: Vec<u8>,
    /// What the file means, when it is a document.
    document: Option<Result<Document, Failure>>,
}

struct ViewerState {
    data: Vec<u8>,
    /// Shown instead of the data, unless the user wants these.
    text: Option<document::Text>,
    pdf: Option<PdfView>,
    /// Why a document is shown only as data.
    failure: Option<String>,
    hex: Cell<bool>,
    /// `None` recognizes it.
    encoding: Cell<Option<Encoding>>,
    file_size: u64,
}

/// Reads the beginning of a regular file and its size (blocking; a file in the cloud may have
/// to be downloaded first).
fn read_file(path: &Path) -> Result<Contents, String> {
    let name = path.to_string_lossy();
    let metadata = fs::metadata(path).map_err(|error| format!("Nelze otevřít {name}: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("Nelze prohlédnout {name}: není běžný soubor"));
    }
    let data = File::open(path).and_then(read_limited).map_err(|error| format!("Nelze přečíst {name}: {error}"))?;
    let document = document::open(path, document::MAX_SIZE, Limit { rows: MAX_ROWS, text: MAX_BYTES });
    Ok(Contents { size: metadata.len(), data, document })
}

/// Opens the internal viewer. Keys: Esc closes, Ctrl+F/F7 search, F3/Shift+F3 next/previous,
/// H toggles text/hex, W toggles line wrapping, E/Shift+E goes through the encodings. For the
/// keys of a PDF see [`PdfView::key`].
pub fn open(parent: &gtk::ApplicationWindow, path: &Path) {
    let path = path.to_path_buf();
    let read_path = path.clone();
    let text = format!("Načítám {}…", wait::name(&path));
    wait::then(parent, text, move || read_file(&read_path), move |parent, result| match result {
        Ok(contents) => show(parent, &path, contents),
        Err(message) => show_error(parent, &message),
    });
}

/// Shows a text made by `read` in a thread instead of a file.
pub fn open_text(parent: &gtk::ApplicationWindow, title: String, read: impl FnOnce(Limit) -> Result<document::Text, String> + Send + 'static) {
    let read = move || {
        let text = read(Limit { rows: MAX_ROWS, text: MAX_BYTES })?;
        let data = text.text.clone().into_bytes();
        Ok::<_, String>(Contents { size: data.len() as u64, data, document: Some(Ok(Document::Text(text))) })
    };
    let message = format!("Načítám {title}…");
    wait::then(parent, message, read, move |parent, result| match result {
        Ok(contents) => show(parent, Path::new(&title), contents),
        Err(error) => show_error(parent, &format!("Nelze zobrazit {title}: {error}")),
    });
}

fn show(parent: &gtk::ApplicationWindow, path: &Path, contents: Contents) {
    let window = gtk::Window::builder()
        .transient_for(parent)
        .modal(false)
        .title(format!("Prohlížeč — {}", path.to_string_lossy()))
        .default_width(900)
        .default_height(650)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.set_margin_top(6);
    content.set_margin_bottom(6);
    content.set_margin_start(6);
    content.set_margin_end(6);

    let search_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let search_entry = gtk::SearchEntry::new();
    search_entry.set_hexpand(true);
    search_entry.set_placeholder_text(Some("Hledat (Enter/F3 další, Shift+F3 předchozí)"));
    let previous = gtk::Button::from_icon_name("go-up-symbolic");
    previous.set_tooltip_text(Some("Předchozí (Shift+F3)"));
    let next = gtk::Button::from_icon_name("go-down-symbolic");
    next.set_tooltip_text(Some("Další (F3)"));
    search_box.append(&search_entry);
    search_box.append(&previous);
    search_box.append(&next);
    let revealer = gtk::Revealer::new();
    revealer.set_child(Some(&search_box));
    content.append(&revealer);

    let text_view = gtk::TextView::new();
    text_view.set_editable(false);
    text_view.set_cursor_visible(true);
    text_view.set_monospace(true);
    let buffer = text_view.buffer();
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&text_view));
    let pages = gtk::Stack::new();
    pages.add_child(&scrolled);
    content.append(&pages);

    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_hexpand(true);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let titles: Vec<_> = std::iter::once("Kódování podle obsahu").chain(Encoding::ALL.map(Encoding::name)).collect();
    let encodings = gtk::DropDown::from_strings(&titles);
    encodings.set_tooltip_text(Some("Kódování textu (E další, Shift+E předchozí)"));
    let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bottom.append(&status);
    bottom.append(&encodings);
    content.append(&bottom);
    window.set_child(Some(&content));

    let (mut text, mut pdf, mut failure) = (None, None, None);
    match contents.document {
        Some(Ok(Document::Pdf(document))) => pdf = Some(PdfView::new(document)),
        Some(Ok(Document::Text(document))) => text = Some(document),
        Some(Err(Failure::TooLarge)) => {
            failure = Some(format!("Dokument má víc než {}.", format_bytes(document::MAX_SIZE)));
        }
        Some(Err(Failure::Unreadable(message))) => failure = Some(message),
        None => {}
    }
    if text.as_ref().is_some_and(|text| text.wrap) {
        text_view.set_wrap_mode(gtk::WrapMode::WordChar);
    }
    if let Some(pdf) = &pdf {
        pages.add_child(pdf.widget());
    }
    let state = Rc::new(ViewerState {
        data: contents.data,
        text,
        pdf,
        failure,
        hex: Cell::new(false),
        encoding: Cell::new(None),
        file_size: contents.size,
    });

    let render = {
        let state = Rc::clone(&state);
        let buffer = buffer.downgrade();
        let status = status.downgrade();
        let text_view = text_view.downgrade();
        let pages = pages.downgrade();
        let text_page = scrolled.downgrade();
        move || {
            let (Some(buffer), Some(status), Some(text_view), Some(pages), Some(text_page)) =
                (buffer.upgrade(), status.upgrade(), text_view.upgrade(), pages.upgrade(), text_page.upgrade())
            else {
                return;
            };
            if let Some(pdf) = state.visible_pdf() {
                buffer.set_text("");
                pages.set_visible_child(pdf.widget());
                pdf.focus();
                status.set_text(&format!(
                    "{} — {}   (PgUp/PgDn, ←/→ strany, +/- velikost, 0 na šířku, H hex, Esc zavřít)",
                    pdf.status(),
                    format_bytes(state.file_size)
                ));
                return;
            }
            if pages.visible_child().as_ref() != Some(text_page.upcast_ref()) {
                pages.set_visible_child(&text_page);
                text_view.grab_focus();
            }
            let data = &state.data;
            let mut rendered = match &state.text {
                _ if state.hex.get() => hex_content(data),
                Some(text) if state.encoding.get().is_none() => {
                    let end = if text.truncated { ", jen začátek" } else { "" };
                    Rendered { text: text.text.clone(), status: format!("{}{end}", text.status) }
                }
                _ => render_content(data, state.encoding.get()),
            };
            if let Some(failure) = &state.failure {
                rendered.status = format!("{failure} {}", rendered.status);
            }
            buffer.set_text(&rendered.text);
            buffer.place_cursor(&buffer.start_iter());
            let wrap = match text_view.wrap_mode() {
                gtk::WrapMode::None => "",
                _ => ", zalamování",
            };
            status.set_text(&format!(
                "{} — {}{wrap}   (H text/hex, W zalamování, E kódování, Ctrl+F hledat, Esc zavřít)",
                rendered.status,
                format_bytes(state.file_size)
            ));
        }
    };
    let render = Rc::new(render);
    if let Some(pdf) = &state.pdf {
        // The view belongs to the state, which must not hold itself.
        let (weak_state, render) = (Rc::downgrade(&state), Rc::downgrade(&render));
        pdf.connect_changed(move || {
            if weak_state.upgrade().is_some_and(|state| state.visible_pdf().is_some()) {
                if let Some(render) = render.upgrade() {
                    render();
                }
            }
        });
    }

    {
        let state = Rc::clone(&state);
        let render = Rc::clone(&render);
        let text_view = text_view.downgrade();
        encodings.connect_selected_notify(move |encodings| {
            let Some(text_view) = text_view.upgrade() else { return };
            // The same place stays in view, so that the encodings can be compared.
            let top = text_view.visible_rect().y();
            let line = if state.hex.get() { 0 } else { text_view.line_at_y(top).0.line() };
            let chosen = (encodings.selected() as usize).checked_sub(1);
            state.encoding.set(chosen.and_then(|index| Encoding::ALL.get(index).copied()));
            state.hex.set(false);
            render();
            let buffer = text_view.buffer();
            buffer.place_cursor(&buffer.iter_at_line(line).unwrap_or_else(|| buffer.start_iter()));
            text_view.scroll_to_mark(&buffer.get_insert(), 0.0, true, 0.0, 0.0);
            if state.visible_pdf().is_none() {
                text_view.grab_focus();
            }
        });
    }

    let find = {
        let buffer = buffer.downgrade();
        let text_view = text_view.downgrade();
        let search_entry = search_entry.downgrade();
        move |forward: bool| {
            let (Some(buffer), Some(text_view), Some(search_entry)) =
                (buffer.upgrade(), text_view.upgrade(), search_entry.upgrade())
            else {
                return;
            };
            let needle = search_entry.text();
            if needle.is_empty() {
                return;
            }
            let flags = gtk::TextSearchFlags::CASE_INSENSITIVE | gtk::TextSearchFlags::TEXT_ONLY;
            let (start, end) = buffer
                .selection_bounds()
                .unwrap_or_else(|| {
                    let cursor = buffer.iter_at_mark(&buffer.get_insert());
                    (cursor, cursor)
                });
            let found = if forward {
                end.forward_search(&needle, flags, None)
                    .or_else(|| buffer.start_iter().forward_search(&needle, flags, None))
            } else {
                start
                    .backward_search(&needle, flags, None)
                    .or_else(|| buffer.end_iter().backward_search(&needle, flags, None))
            };
            match found {
                Some((mut match_start, match_end)) => {
                    buffer.select_range(&match_start, &match_end);
                    text_view.scroll_to_iter(&mut match_start, 0.1, false, 0.0, 0.0);
                }
                None => text_view.error_bell(),
            }
        }
    };
    let find = Rc::new(find);

    {
        let find = Rc::clone(&find);
        search_entry.connect_activate(move |_| find(true));
    }
    {
        let find = Rc::clone(&find);
        next.connect_clicked(move |_| find(true));
    }
    {
        let find = Rc::clone(&find);
        previous.connect_clicked(move |_| find(false));
    }

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let weak_window = window.downgrade();
        let revealer = revealer.downgrade();
        let search_entry = search_entry.downgrade();
        let text_view_weak = text_view.downgrade();
        let encodings = encodings.downgrade();
        let state = Rc::clone(&state);
        let render = Rc::clone(&render);
        let find = Rc::clone(&find);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            use gtk::gdk::{Key, ModifierType};
            // An open list of encodings or a context menu has its own keys.
            let focus = weak_window.upgrade().and_then(|window| gtk::prelude::GtkWindowExt::focus(&window));
            if focus.is_some_and(|widget| widget.ancestor(gtk::Popover::static_type()).is_some()) {
                return glib::Propagation::Proceed;
            }
            let ctrl = modifiers.contains(ModifierType::CONTROL_MASK);
            let shift = modifiers.contains(ModifierType::SHIFT_MASK);
            let in_search = search_entry
                .upgrade()
                .is_some_and(|entry| entry.has_focus() || entry.focus_child().is_some());
            let pdf = state.visible_pdf().filter(|_| !ctrl && !in_search);
            if pdf.is_some_and(|pdf| pdf.key(key)) {
                return glib::Propagation::Stop;
            }
            match key {
                // Pages are pictures, there is nothing to search or wrap.
                Key::f | Key::F3 | Key::F7 | Key::w | Key::W if state.visible_pdf().is_some() => {
                    if let Some(window) = weak_window.upgrade() {
                        window.error_bell();
                    }
                    glib::Propagation::Stop
                }
                Key::Escape => {
                    if in_search {
                        if let (Some(revealer), Some(view)) =
                            (revealer.upgrade(), text_view_weak.upgrade())
                        {
                            revealer.set_reveal_child(false);
                            view.grab_focus();
                        }
                    } else if let Some(window) = weak_window.upgrade() {
                        window.close();
                    }
                    glib::Propagation::Stop
                }
                Key::f if ctrl => {
                    show_search(&revealer, &search_entry);
                    glib::Propagation::Stop
                }
                Key::F7 => {
                    show_search(&revealer, &search_entry);
                    glib::Propagation::Stop
                }
                Key::F3 => {
                    find(!shift);
                    glib::Propagation::Stop
                }
                Key::h | Key::H if !ctrl && !in_search => {
                    state.hex.set(!state.hex.get());
                    render();
                    glib::Propagation::Stop
                }
                Key::e | Key::E if !ctrl && !in_search => {
                    if let Some(encodings) = encodings.upgrade() {
                        let count = Encoding::ALL.len() as u32 + 1;
                        let step = if shift { count - 1 } else { 1 };
                        encodings.set_selected((encodings.selected() + step) % count);
                    }
                    glib::Propagation::Stop
                }
                Key::w | Key::W if !ctrl && !in_search => {
                    if let Some(view) = text_view_weak.upgrade() {
                        view.set_wrap_mode(match view.wrap_mode() {
                            gtk::WrapMode::None => gtk::WrapMode::WordChar,
                            _ => gtk::WrapMode::None,
                        });
                    }
                    render();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
    }
    window.add_controller(keys);

    // Text mode falls back to a hex dump by itself for binary data.
    render();
    window.present();
    if state.visible_pdf().is_none() {
        text_view.grab_focus();
    }
}

fn show_search(revealer: &glib::WeakRef<gtk::Revealer>, entry: &glib::WeakRef<gtk::SearchEntry>) {
    if let (Some(revealer), Some(entry)) = (revealer.upgrade(), entry.upgrade()) {
        revealer.set_reveal_child(true);
        entry.grab_focus();
    }
}

fn read_limited(reader: impl Read) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    reader
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut data)?;
    Ok(data)
}

fn render_content(data: &[u8], chosen: Option<Encoding>) -> Rendered {
    let truncated = data.len() > MAX_BYTES;
    let data = &data[..data.len().min(MAX_BYTES)];
    let decoded = match chosen {
        Some(encoding) => Some(text::Decoded { text: text::decode_as(data, encoding, truncated), encoding }),
        None => text::decode(data, truncated),
    };
    match decoded {
        Some(decoded) => {
            let kind = if truncated { "Zobrazeno prvních 10 MiB" } else { "Textový soubor" };
            // UTF-8 goes without saying.
            let status = match decoded.encoding {
                Encoding::Utf8 => kind.to_owned(),
                encoding => format!("{kind}, {}", encoding.name()),
            };
            Rendered { text: decoded.text, status }
        }
        None => hex_content(data),
    }
}

fn hex_content(data: &[u8]) -> Rendered {
    Rendered { text: text::hex_dump(&data[..data.len().min(MAX_HEX_BYTES)]), status: "Hexadecimální výpis".to_owned() }
}

fn show_error(parent: &gtk::ApplicationWindow, message: &str) {
    gtk::AlertDialog::builder()
        .modal(true)
        .message(message)
        .build()
        .show(Some(parent));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_dump_contains_offset_bytes_and_ascii() {
        let rendered = render_content(&[0x00, 0x41, 0xff], None);
        assert!(rendered.text.contains("00000000"));
        assert!(rendered.text.contains("00 41 ff"));
        assert!(rendered.text.contains(".A."));
    }

    #[test]
    fn reader_is_limited_to_ten_mib_plus_one() {
        let input = io::repeat(b'x').take((MAX_BYTES + 2) as u64);
        let data = read_limited(input).unwrap();
        assert_eq!(data.len(), MAX_BYTES + 1);
        assert!(data.iter().all(|byte| *byte == b'x'));
    }

    #[test]
    fn valid_utf8_is_displayed_as_text() {
        let rendered = render_content("Příliš žluťoučký kůň\n".as_bytes(), None);
        assert_eq!(rendered.text, "Příliš žluťoučký kůň\n");
        assert_eq!(rendered.status, "Textový soubor");
    }

    #[test]
    fn older_czech_text_is_no_binary_data() {
        let rendered = render_content(b"\x9akola\n", None);
        assert_eq!((rendered.text.as_str(), rendered.status.as_str()), ("škola\n", "Textový soubor, Windows-1250"));
        let rendered = render_content(b"ne\xbe\n", Some(Encoding::Iso8859_2));
        assert_eq!((rendered.text.as_str(), rendered.status.as_str()), ("než\n", "Textový soubor, ISO 8859-2"));
    }

    #[test]
    fn truncated_multibyte_sequence_at_limit_uses_valid_prefix() {
        let mut data = vec![b'a'; MAX_BYTES - 1];
        data.extend_from_slice(&[0xe2, 0x82]);
        let rendered = render_content(&data, None);
        assert_eq!(rendered.text.len(), MAX_BYTES - 1);
        assert!(rendered.text.bytes().all(|byte| byte == b'a'));
        assert_eq!(rendered.status, "Zobrazeno prvních 10 MiB");
    }
}
