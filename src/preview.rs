//! What the preview of a file or a directory shows; see `panel_preview.rs` for its place in the
//! window. Everything here blocks and runs in a thread.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use gtk::gdk;
use gtk::gdk_pixbuf::{Colorspace, Pixbuf};
use gtk::prelude::*;

use crate::archive::{self, ExtractRequest};
use crate::document::{self, Document, Failure};
use crate::model::{format_bytes, EntryKind};
use crate::pdf_view;
use crate::sql;
use crate::sys;
use crate::text;
use crate::tree::{Tree, LONG_LIMIT, SHORT_LIMIT};

const MAX_TEXT: usize = 256 * 1024;
const MAX_HEX: usize = 16 * 1024;
/// Laying out one very long line would hold up the window.
const MAX_LINE: usize = 2000;
/// Larger files are not unpacked just because the cursor stands on them.
const MAX_MEMBER: u64 = 20 * 1024 * 1024;
/// Longer lines of paragraphs, which are wrapped.
const MAX_PARAGRAPH: usize = 20_000;
/// Larger documents take too long to read while the cursor only goes through the list.
const MAX_DOCUMENT: u64 = 50 * 1024 * 1024;
const MAX_ROWS: usize = 1000;
/// Longer side of a page of a PDF, in pixels.
const PAGE_SIDE: u32 = 1600;
/// Longer side of the picture kept in memory.
const MAX_SIDE: i32 = 2048;
/// Pictures with more pixels would take too much memory while they are read. JPEG can be read
/// already reduced.
const MAX_PIXELS: i64 = 100_000_000;
const MAX_PIXELS_JPEG: i64 = 400_000_000;

pub enum Source {
    /// A file or a directory on this computer.
    Local(PathBuf),
    /// A file or a directory in an archive.
    Member { archive: PathBuf, inner: PathBuf, is_dir: bool, size: u64 },
    /// A table in a database.
    Table(sql::Place),
}

pub enum Content {
    Text(String),
    /// A text with long paragraphs, to be wrapped.
    Paragraphs(String),
    /// A directory, also in an archive.
    Tree(Box<Tree>),
    Image(gdk::Texture),
    /// Why there is nothing to see.
    Message(String),
}

pub struct Preview {
    pub content: Content,
    /// Kind of the content: format, encoding, counts.
    pub status: String,
}

impl Preview {
    pub fn message(text: impl Into<String>) -> Preview {
        Preview { content: Content::Message(text.into()), status: String::new() }
    }
}

/// With `patient` a large directory is read for longer, because the user works with it.
pub fn load(source: &Source, show_hidden: bool, patient: bool, cancel: &Arc<AtomicBool>) -> Preview {
    let on_disk = match source {
        // An archive could have been moved to the cloud since the panel opened it.
        Source::Local(on_disk) | Source::Member { archive: on_disk, .. } => on_disk,
        Source::Table(place) => {
            let limit = document::Limit { rows: sql::SHOWN_ROWS, text: MAX_TEXT };
            return match sql::read_table_text(place, limit) {
                Ok(table) => Preview { content: Content::Text(table.text), status: table.status },
                Err(error) => Preview::message(format!("Tabulku nelze zobrazit: {error}")),
            };
        }
    };
    // The listing in the panel may be old, so the attributes are read now, before any data.
    if let Some(message) = online_only(on_disk) {
        return Preview::message(message);
    }
    let result = match source {
        Source::Local(path) => load_local(path, show_hidden, patient, cancel),
        Source::Member { archive, inner, is_dir: true, .. } => load_archive(archive, inner, show_hidden),
        Source::Member { size, .. } if *size > MAX_MEMBER => Ok(large_member()),
        Source::Member { archive, inner, .. } => load_member(archive, inner, cancel),
        Source::Table(_) => unreachable!("returned above"),
    };
    result.unwrap_or_else(|error| Preview::message(format!("Náhled nelze zobrazit: {error}")))
}

/// Why the item is not read, when that would download it. Links count as what they lead to.
fn online_only(path: &Path) -> Option<&'static str> {
    let metadata = fs::metadata(path).ok().filter(sys::is_online_only)?;
    Some(if metadata.is_dir() {
        "Složka je jen v cloudu a náhled by její obsah stahoval."
    } else {
        "Soubor je jen v cloudu a náhled by ho stáhl.\nZobrazí ho F3."
    })
}

fn large_member() -> Preview {
    let limit = format_bytes(MAX_MEMBER);
    Preview::message(format!("Soubor v archivu má víc než {limit}, proto se nerozbaluje sám.\nZobrazí ho F3."))
}

fn load_local(path: &Path, show_hidden: bool, patient: bool, cancel: &Arc<AtomicBool>) -> Result<Preview, String> {
    let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.is_dir() {
        let limit = if patient { LONG_LIMIT } else { SHORT_LIMIT };
        return Ok(show_tree(Tree::read(path, show_hidden, limit, cancel)?));
    }
    if !metadata.is_file() {
        // Reading a pipe or a device could wait forever.
        return Ok(Preview::message("Zvláštní soubor nemá náhled."));
    }
    if archive::looks_like_archive(path) {
        return load_archive(path, Path::new(""), show_hidden);
    }
    load_file(path, cancel)
}

fn load_archive(archive: &Path, inner: &Path, show_hidden: bool) -> Result<Preview, String> {
    let index = archive::index(archive)?;
    if index.children(inner).is_none() {
        return Err("adresář v archivu neexistuje".to_owned());
    }
    let mut preview = show_tree(Tree::of_archive(&index, inner, show_hidden));
    if inner.as_os_str().is_empty() {
        let files = index.entries.iter().filter(|entry| entry.kind != EntryKind::Directory);
        let (count, size) = files.fold((0, 0u64), |(count, size), entry| (count + 1, size.saturating_add(entry.size)));
        preview.status = format!("Archiv {}: celkem {count} souborů, po rozbalení {}", index.format, format_bytes(size));
    }
    Ok(preview)
}

/// Unpacks the file into a temporary directory, which is removed at once.
fn load_member(archive: &Path, inner: &Path, cancel: &Arc<AtomicBool>) -> Result<Preview, String> {
    let dest = archive::private_temp_dir()?;
    let items = [inner.to_path_buf()];
    let base = inner.parent().unwrap_or(Path::new(""));
    let request = ExtractRequest { archive, items: &items, base, dest: &dest, overwrite: true };
    // The panel knows the size of only one of the members with this name, and the archive could
    // have changed since.
    let result = archive::extract_within(&request, MAX_MEMBER, cancel, &mut |_| {});
    let path = dest.join(inner.file_name().unwrap_or_default());
    let preview = match result.errors.first() {
        _ if result.over_limit => Ok(large_member()),
        Some(error) => Err(error.error.clone()),
        // A link would lead to a file on this computer.
        None if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) => {
            Err("položka v archivu nenalezena".to_owned())
        }
        None => load_file(&path, cancel),
    };
    let _ = fs::remove_dir_all(dest);
    preview
}

fn load_file(path: &Path, cancel: &Arc<AtomicBool>) -> Result<Preview, String> {
    if let Some(preview) = load_document(path, cancel) {
        return Ok(preview);
    }
    if let Some(preview) = load_image(path) {
        return Ok(preview);
    }
    let mut data = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_TEXT as u64 + 1).read_to_end(&mut data))
        .map_err(|error: io::Error| error.to_string())?;
    if data.is_empty() {
        return Ok(Preview::message("Soubor je prázdný."));
    }
    let truncated = data.len() > MAX_TEXT;
    data.truncate(MAX_TEXT);
    let beginning = |limit: usize| format!(", prvních {} (víc zobrazí F3)", format_bytes(limit as u64));
    Ok(match text::decode(&data, truncated) {
        Some(decoded) => Preview {
            content: Content::Text(shorten_lines(&decoded.text, MAX_LINE)),
            status: format!("Text, {}{}", decoded.encoding.name(), if truncated { beginning(MAX_TEXT) } else { String::new() }),
        },
        None => Preview {
            content: Content::Text(text::hex_dump(&data[..data.len().min(MAX_HEX)])),
            status: format!("Hexadecimální výpis{}", if data.len() > MAX_HEX { beginning(MAX_HEX) } else { String::new() }),
        },
    })
}

/// The first page of a PDF, or the text of another document. `None` when the file is not one.
fn load_document(path: &Path, cancel: &Arc<AtomicBool>) -> Option<Preview> {
    let limit = document::Limit { rows: MAX_ROWS, text: MAX_TEXT };
    Some(match document::open(path, MAX_DOCUMENT, limit)? {
        Ok(Document::Pdf(pdf)) => {
            let status = match pdf.pages().len() {
                1 => "PDF, 1 strana".to_owned(),
                count => format!("PDF, strana 1 z {count} (další zobrazí F3)"),
            };
            let content = match document::draw_page(&pdf, 0, f32::MAX, PAGE_SIDE, cancel) {
                Ok(picture) => Content::Image(pdf_view::texture(picture)),
                Err(message) => Content::Message(message),
            };
            Preview { content, status }
        }
        Ok(Document::Text(text)) => {
            let status = format!("{}{}", text.status, if text.truncated { ", jen začátek (víc zobrazí F3)" } else { "" });
            let content = match text.wrap {
                true => Content::Paragraphs(shorten_lines(&text.text, MAX_PARAGRAPH)),
                false => Content::Text(shorten_lines(&text.text, MAX_LINE)),
            };
            Preview { content, status }
        }
        Err(Failure::TooLarge) => {
            Preview::message(format!("Dokument má víc než {}.\nZobrazí ho F3.", format_bytes(MAX_DOCUMENT)))
        }
        Err(Failure::Unreadable(message)) => Preview::message(format!("{message}\nJeho data ukáže hexadecimálně F3.")),
    })
}

/// `None` when the file is not a picture that can be read; it is shown as other files then.
fn load_image(path: &Path) -> Option<Preview> {
    let (format, width, height) = Pixbuf::file_info(path)?;
    let name = format.name().map(|name| name.to_uppercase()).unwrap_or_default();
    let is_vector = format.is_scalable();
    let status = |width: i32, height: i32| match is_vector {
        true => format!("Obrázek {name}"),
        false => format!("Obrázek {name}, {width} × {height} bodů"),
    };
    let limit = if name == "JPEG" { MAX_PIXELS_JPEG } else { MAX_PIXELS };
    if i64::from(width) * i64::from(height) > limit {
        let content = Content::Message("Obrázek je na náhled příliš velký.\nOtevře ho Shift+Enter.".to_owned());
        return Some(Preview { content, status: status(width, height) });
    }
    let pixbuf = if is_vector || width > MAX_SIDE || height > MAX_SIDE {
        let side = if is_vector { MAX_SIDE / 2 } else { MAX_SIDE };
        Pixbuf::from_file_at_scale(path, side, side, true)
    } else {
        Pixbuf::from_file(path)
    }
    .ok()?;
    // Photographs say which side is up; from 5 on they lie on their side.
    let lies = pixbuf.option("orientation").is_some_and(|value| matches!(value.as_str(), "5" | "6" | "7" | "8"));
    let status = if lies { status(height, width) } else { status(width, height) };
    let pixbuf = pixbuf.apply_embedded_orientation().unwrap_or(pixbuf);
    Some(Preview { content: Content::Image(texture(&pixbuf)?), status })
}

fn texture(pixbuf: &Pixbuf) -> Option<gdk::Texture> {
    if pixbuf.colorspace() != Colorspace::Rgb || pixbuf.bits_per_sample() != 8 {
        return None;
    }
    let format = if pixbuf.has_alpha() { gdk::MemoryFormat::R8g8b8a8 } else { gdk::MemoryFormat::R8g8b8 };
    let stride = usize::try_from(pixbuf.rowstride()).ok()?;
    let texture = gdk::MemoryTexture::new(pixbuf.width(), pixbuf.height(), format, &pixbuf.read_pixel_bytes(), stride);
    Some(texture.upcast())
}

fn show_tree(tree: Tree) -> Preview {
    let status = tree.status();
    // An unfinished one may still get something, when the user goes to it.
    let content = if tree.is_empty() && !tree.unfinished {
        Content::Message("Složka je prázdná.".to_owned())
    } else {
        Content::Tree(Box::new(tree))
    };
    Preview { content, status }
}

fn shorten_lines(text: &str, limit: usize) -> String {
    let mut result = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let content = line.strip_suffix('\n').map_or(line, |line| line.strip_suffix('\r').unwrap_or(line));
        match content.char_indices().nth(limit) {
            Some((end, _)) => {
                result.push_str(&content[..end]);
                result.push_str(" …");
                result.push_str(&line[content.len()..]);
            }
            None => result.push_str(line),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::PackFormat;

    fn load_path(path: &Path) -> Preview {
        load(&Source::Local(path.to_path_buf()), false, false, &Arc::default())
    }

    fn text_of(preview: &Preview) -> &str {
        match &preview.content {
            Content::Text(text) | Content::Paragraphs(text) | Content::Message(text) => text,
            Content::Image(_) => panic!("a picture instead of a text"),
            Content::Tree(_) => panic!("a tree instead of a text"),
        }
    }

    /// Files right in a directory.
    fn files_of(preview: &Preview) -> Vec<&str> {
        let Content::Tree(tree) = &preview.content else { panic!("not a tree") };
        tree.folder(0).files.iter().filter_map(|file| file.name.to_str()).collect()
    }

    #[test]
    fn texts_and_binary_data() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        fs::write(&file, b"\x9akola").unwrap();
        let preview = load_path(&file);
        assert_eq!((text_of(&preview), preview.status.as_str()), ("škola", "Text, Windows-1250"));

        fs::write(&file, b"\0\x01\x02").unwrap();
        let preview = load_path(&file);
        assert!(text_of(&preview).starts_with("00000000  00 01 02"));
        assert_eq!(preview.status, "Hexadecimální výpis");

        fs::write(&file, "x".repeat(MAX_TEXT + 1)).unwrap();
        let preview = load_path(&file);
        assert_eq!(text_of(&preview).chars().count(), MAX_LINE + 2);
        assert!(preview.status.contains("prvních"));

        fs::write(&file, "").unwrap();
        assert!(matches!(load_path(&file).content, Content::Message(_)));
        assert!(matches!(load_path(&dir.path().join("missing")).content, Content::Message(_)));
    }

    #[test]
    fn only_longer_lines_are_shortened() {
        for ending in ["", "\n", "\r\n"] {
            for length in [MAX_LINE - 1, MAX_LINE] {
                let text = format!("{}{ending}", "ž".repeat(length));
                assert_eq!(shorten_lines(&text, MAX_LINE), text);
            }
            let text = format!("{}{ending}", "ž".repeat(MAX_LINE + 1));
            assert_eq!(shorten_lines(&text, MAX_LINE), format!("{} …{ending}", "ž".repeat(MAX_LINE)));
        }
    }

    #[cfg(windows)]
    #[test]
    fn items_in_the_cloud_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        let folder = dir.path().join("folder");
        fs::write(&file, "obsah").unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("inside.txt"), "x").unwrap();
        assert_eq!(text_of(&load_path(&file)), "obsah");
        assert_eq!(files_of(&load_path(&folder)), ["inside.txt"]);
        for path in [&file, &folder] {
            sys::test_set_offline(path);
            assert!(text_of(&load_path(path)).contains("jen v cloudu"), "{path:?}");
        }
        let source = Source::Member { archive: file, inner: "a".into(), is_dir: true, size: 0 };
        assert!(text_of(&load(&source, false, false, &Arc::default())).contains("jen v cloudu"));
    }

    #[test]
    fn limit_counts_what_is_really_unpacked() {
        use crate::archive::tests::{raw_archive, REGULAR};
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.tar");
        let large = "x".repeat(MAX_MEMBER as usize + 1);
        let cancel = Arc::new(AtomicBool::new(false));
        // The size as the panel knows it.
        let member = || {
            let source = Source::Member { archive: archive.clone(), inner: "report.txt".into(), is_dir: false, size: 5 };
            load(&source, false, false, &cancel)
        };
        raw_archive(&archive, &[("report.txt", REGULAR, "first"), ("report.txt", REGULAR, "last")]);
        assert_eq!(text_of(&member()), "last");
        raw_archive(&archive, &[("report.txt", REGULAR, &large), ("report.txt", REGULAR, "small")]);
        assert_eq!(archive::index(&archive).unwrap().children(Path::new("")).unwrap()[0].size, 5);
        assert!(text_of(&member()).contains("víc než"));
        // Each of them would fit, but not both.
        let half = &large[..large.len() / 2 + 1];
        raw_archive(&archive, &[("report.txt", REGULAR, half), ("report.txt", REGULAR, half)]);
        assert!(text_of(&member()).contains("víc než"));
        // The archive has changed since the panel listed it.
        raw_archive(&archive, &[("report.txt", REGULAR, &large)]);
        assert!(text_of(&member()).contains("víc než"));
    }

    #[test]
    fn unfinished_directory_is_not_called_empty() {
        let dir = tempfile::tempdir().unwrap();
        let empty = Tree::read(dir.path(), false, LONG_LIMIT, &AtomicBool::new(false)).unwrap();
        assert!(text_of(&show_tree(empty)).contains("prázdná"));
        // The time is up before the first item that is not hidden.
        for index in 0..300 {
            fs::write(dir.path().join(format!(".{index}")), "").unwrap();
        }
        let tree = Tree::read(dir.path(), false, std::time::Duration::ZERO, &AtomicBool::new(false)).unwrap();
        assert!(tree.is_empty() && tree.unfinished);
        assert!(files_of(&show_tree(tree)).is_empty());
    }

    #[test]
    fn archives_and_files_inside() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("note.txt"), "obsah").unwrap();
        let archive = dir.path().join("a.zip");
        let cancel = Arc::new(AtomicBool::new(false));
        let result = archive::create(&archive, PackFormat::Zip, &[tree], &cancel, &mut |_| {});
        assert!(result.errors.is_empty(), "{:?}", result.errors);

        let preview = load_path(&archive);
        assert!(files_of(&preview).is_empty());
        assert!(preview.status.contains("celkem 1 souborů"), "{}", preview.status);

        let member = |inner: &str, is_dir, size| {
            let source = Source::Member { archive: archive.clone(), inner: inner.into(), is_dir, size };
            load(&source, false, false, &cancel)
        };
        assert_eq!(files_of(&member("tree", true, 0)), ["note.txt"]);
        assert_eq!(text_of(&member("tree/note.txt", false, 5)), "obsah");
        assert!(text_of(&member("tree/note.txt", false, MAX_MEMBER + 1)).contains("F3"));
        assert!(text_of(&member("tree/other", false, 5)).contains("nelze"));
    }

    #[test]
    fn pictures_are_reduced() {
        let dir = tempfile::tempdir().unwrap();
        // Known by the content, not by the name.
        let file = dir.path().join("picture");
        let save = |width, height| {
            let pixbuf = Pixbuf::new(Colorspace::Rgb, false, 8, width, height).unwrap();
            pixbuf.fill(0x3366_99ff);
            pixbuf.savev(&file, "png", &[]).unwrap();
            let preview = load_path(&file);
            match preview.content {
                Content::Image(texture) => (texture.width(), texture.height(), preview.status),
                _ => panic!("not a picture"),
            }
        };
        assert_eq!(save(30, 20), (30, 20, "Obrázek PNG, 30 × 20 bodů".to_owned()));
        assert_eq!(save(4096, 1024), (2048, 512, "Obrázek PNG, 4096 × 1024 bodů".to_owned()));
        // A damaged one is shown as any other file.
        fs::write(&file, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0").unwrap();
        assert!(text_of(&load_path(&file)).starts_with("00000000  89 50"));
    }

    #[test]
    fn documents() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.pdf");
        for (pages, expected) in [(1, "PDF, 1 strana"), (3, "PDF, strana 1 z 3 (další zobrazí F3)")] {
            fs::write(&file, document::tests::pdf(&vec![(200, 100); pages])).unwrap();
            let preview = load_path(&file);
            assert_eq!(preview.status, expected);
            let Content::Image(texture) = preview.content else { panic!("not a picture") };
            assert_eq!((texture.width(), texture.height()), (1600, 800));
        }
        fs::write(&file, "%PDF-1.7").unwrap();
        assert!(text_of(&load_path(&file)).starts_with("Dokument je poškozený"));

        let file = dir.path().join("a.docx");
        fs::write(&file, craft_docx::write(&document::tests::word()).unwrap()).unwrap();
        let preview = load_path(&file);
        assert!(matches!(&preview.content, Content::Paragraphs(text) if text.starts_with("Žluťoučký kůň\n1. první")));
        assert_eq!(preview.status, "Text dokumentu Word");

        // Also in an archive.
        let archive = dir.path().join("a.zip");
        let cancel = Arc::default();
        archive::create(&archive, PackFormat::Zip, &[file], &cancel, &mut |_| {});
        let source = Source::Member { archive, inner: "a.docx".into(), is_dir: false, size: 5 };
        assert!(text_of(&load(&source, false, false, &cancel)).starts_with("Žluťoučký"));
    }
}
