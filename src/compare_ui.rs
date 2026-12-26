//! Comparing two files side by side (Shift+F3). Text is compared by lines, other data by bytes.

use std::cell::Cell;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk::glib;
use gtk::prelude::*;

use crate::dialogs;
use crate::filediff::{self, Row, RowKind};
use crate::model::{count, format_bytes};
use crate::text::{self, Decoded};
use crate::wait;

/// Of larger files only the beginning is shown, as in the viewer.
const MAX_TEXT: u64 = 10 * 1024 * 1024;
/// How much of binary files is shown, and how much of it before the first difference.
const MAX_BINARY: u64 = 64 * 1024;
const BEFORE: u64 = 256;
/// More changed lines are not examined for what has changed in them.
const MAX_SPANS: usize = 5000;

#[derive(Debug, Default)]
struct Side {
    /// As many lines as there are rows; an empty one where the other side has more.
    text: String,
    numbers: Vec<Option<u32>>,
}

#[derive(Debug)]
struct Difference {
    sides: [Side; 2],
    kinds: Vec<RowKind>,
    /// The rows where blocks of changes begin.
    blocks: Vec<usize>,
    /// The changed parts of a row, in characters.
    spans: Vec<(usize, [Range<usize>; 2])>,
    summary: String,
}

#[derive(Debug)]
enum Comparison {
    /// What to say when there is nothing to show.
    Same(String),
    Different(Difference),
}

fn describe_text(decoded: &Decoded) -> String {
    let text = &decoded.text;
    let crlf = text.matches("\r\n").count();
    let ends = match (crlf, text.matches('\n').count()) {
        (0, 0) => "bez konců řádků",
        (0, _) => "konce řádků LF",
        (crlf, all) if crlf == all => "konce řádků CRLF",
        _ => "smíšené konce řádků",
    };
    let last = if text.is_empty() || text.ends_with('\n') { "" } else { ", poslední řádek neukončený" };
    format!("{}, {ends}{last}", decoded.encoding.name())
}

fn compare(paths: &[PathBuf; 2], cancel: &AtomicBool) -> Result<Comparison, String> {
    let cancelled = || cancel.load(Ordering::Relaxed);
    let mut files = Vec::new();
    for path in paths {
        let failed = |error: io::Error| format!("Nelze přečíst {}: {error}", path.to_string_lossy());
        let metadata = fs::metadata(path).map_err(failed)?;
        if !metadata.is_file() {
            return Err(format!("Nelze porovnat {}: není běžný soubor", path.to_string_lossy()));
        }
        files.push((File::open(path).map_err(failed)?, metadata.len()));
    }
    let [(first, first_size), (second, second_size)] = &mut files[..] else { unreachable!() };
    let failed = |error: io::Error| format!("Soubory nelze přečíst: {error}");
    let difference = filediff::first_difference(first, second, &cancelled).map_err(failed)?;
    let Some(at) = difference else {
        return Ok(Comparison::Same("Soubory jsou shodné.".to_owned()));
    };
    let mut read = |from: u64, limit: u64| -> io::Result<[Vec<u8>; 2]> {
        let mut parts = [Vec::new(), Vec::new()];
        for (file, part) in [&mut *first, &mut *second].into_iter().zip(&mut parts) {
            file.seek(SeekFrom::Start(from))?;
            file.take(limit).read_to_end(part)?;
        }
        Ok(parts)
    };
    let sizes = [*first_size, *second_size];
    let texts = read(0, MAX_TEXT).map_err(failed)?;
    let decoded = [0, 1].map(|side| text::decode(&texts[side], sizes[side] > MAX_TEXT));
    let what = if decoded.iter().all(Option::is_some) { "Textové soubory" } else { "Binární soubory" };
    // What is shown as text would look the same when the difference is behind it.
    if let ([Some(left), Some(right)], true) = (&decoded, at < MAX_TEXT) {
        let shortened = if sizes.iter().any(|size| *size > MAX_TEXT) {
            format!(" (jen prvních {} souborů)", format_bytes(MAX_TEXT))
        } else {
            String::new()
        };
        return compare_texts(left, right, &shortened, &cancelled);
    }
    let from = at.saturating_sub(BEFORE) / 16 * 16;
    let parts = read(from, MAX_BINARY).map_err(failed)?;
    Ok(Comparison::Different(compare_bytes(what, &parts, from, at, sizes)))
}

fn compare_texts(left: &Decoded, right: &Decoded, shortened: &str, cancelled: &dyn Fn() -> bool) -> Result<Comparison, String> {
    let lines = [left, right].map(|decoded| filediff::split_lines(&decoded.text));
    let diff = filediff::diff_lines(&lines[0], &lines[1], cancelled).ok_or("Porovnání zrušeno")?;
    if diff.is_same() {
        let same = if shortened.is_empty() {
            "Text je stejný, soubory se liší jen způsobem uložení.".to_owned()
        } else {
            format!("Text v porovnané části je stejný{shortened}, liší se jen způsob uložení. Zbytek se neporovnával.")
        };
        return Ok(Comparison::Same(format!(
            "{same}\n\nVlevo: {}\nVpravo: {}",
            describe_text(left),
            describe_text(right)
        )));
    }
    let side = |lines: &[&str], line: fn(&Row) -> Option<u32>| {
        let mut side = Side::default();
        for row in &diff.rows {
            let number = line(row);
            // Some characters would end a line of the window as well and break the pairs.
            let text = number.map_or("", |number| lines[number as usize]);
            side.text.extend(text.chars().map(|ch| if matches!(ch, '\r' | '\0' | '\u{2029}') { '␍' } else { ch }));
            side.text.push('\n');
            side.numbers.push(number);
        }
        side.text.pop();
        side
    };
    let changed = diff.rows.iter().enumerate().filter(|(_, row)| row.kind == RowKind::Changed && !diff.coarse);
    let spans = changed.take(MAX_SPANS).filter_map(|(at, row)| {
        let (left, right) = (lines[0][row.left? as usize], lines[1][row.right? as usize]);
        let (from_left, from_right) = filediff::changed_span(left, right);
        let characters = |text: &str, range: Range<usize>| {
            let start = text[..range.start].chars().count();
            start..start + text[range].chars().count()
        };
        Some((at, [characters(left, from_left), characters(right, from_right)]))
    });
    let summary = format!(
        "{}{shortened}, vlevo {}, vpravo {}{}",
        count(diff.hunks.len(), "rozdíl", "rozdíly", "rozdílů"),
        count(diff.removed, "odlišný řádek", "odlišné řádky", "odlišných řádků"),
        count(diff.added, "odlišný řádek", "odlišné řádky", "odlišných řádků"),
        if diff.coarse { "; rozdílů je příliš mnoho, řádky proto nejsou spárované" } else { "" }
    );
    Ok(Comparison::Different(Difference {
        sides: [side(&lines[0], |row| row.left), side(&lines[1], |row| row.right)],
        spans: spans.collect(),
        kinds: diff.rows.iter().map(|row| row.kind).collect(),
        blocks: diff.hunks,
        summary,
    }))
}

/// Compares the bytes from the offset `from`, where the first difference is at `at`. `what` are
/// the files in the summary.
fn compare_bytes(what: &str, parts: &[Vec<u8>; 2], from: u64, at: u64, sizes: [u64; 2]) -> Difference {
    let chunks = parts.each_ref().map(|part| part.chunks(16).collect::<Vec<_>>());
    let rows = chunks[0].len().max(chunks[1].len());
    let kinds: Vec<RowKind> = (0..rows)
        .map(|row| match (chunks[0].get(row), chunks[1].get(row)) {
            (Some(left), Some(right)) if left == right => RowKind::Same,
            (Some(_), Some(_)) => RowKind::Changed,
            (Some(_), None) => RowKind::Removed,
            _ => RowKind::Added,
        })
        .collect();
    let side = |chunks: &[&[u8]]| {
        let line = |row: usize| chunks.get(row).map(|bytes| text::hex_line(from + row as u64 * 16, bytes)).unwrap_or_default();
        Side { text: (0..rows).map(line).collect::<Vec<_>>().join("\n"), numbers: Vec::new() }
    };
    let size = if sizes[0] == sizes[1] {
        "velikost je stejná".to_owned()
    } else {
        format!("velikosti {} a {}", format_bytes(sizes[0]), format_bytes(sizes[1]))
    };
    Difference {
        sides: [side(&chunks[0]), side(&chunks[1])],
        blocks: (0..rows).filter(|row| kinds[*row] != RowKind::Same && (*row == 0 || kinds[row - 1] == RowKind::Same)).collect(),
        kinds,
        spans: Vec::new(),
        summary: format!("{what} se liší od bajtu {at} ({at:#x}), {size}"),
    }
}

/// Stops the comparison when it is dropped without a result.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub fn open(parent: &gtk::ApplicationWindow, left: PathBuf, right: PathBuf) {
    let cancel = Arc::<AtomicBool>::default();
    let guard = CancelOnDrop(Arc::clone(&cancel));
    let text = format!("Porovnávám {} a {}…", wait::name(&left), wait::name(&right));
    let paths = [left, right];
    let work = move || {
        let result = compare(&paths, &cancel);
        (paths, result)
    };
    wait::then(parent, text, work, move |parent, (paths, result)| {
        drop(guard);
        match result {
            Ok(Comparison::Different(difference)) => show(parent, &paths, difference),
            Ok(Comparison::Same(text)) => dialogs::info(parent, "Porovnání souborů", &text),
            Err(message) => dialogs::info(parent, "Porovnání souborů", &message),
        }
    });
}

struct View {
    text: gtk::TextView,
    gutter: Option<rows::Gutter>,
    scrolled: gtk::ScrolledWindow,
}

/// The text with colored rows and the line numbers at its left edge.
mod rows {
    use std::cell::{OnceCell, RefCell};

    use gtk::subclass::prelude::*;
    use gtk::{gdk, glib, graphene, prelude::*};

    const MARGIN: i32 = 7;

    /// Calls `draw` with the number, the top and the height of the visible lines.
    fn visible_lines(view: &gtk::TextView, mut draw: impl FnMut(usize, i32, i32)) {
        let visible = view.visible_rect();
        let (mut line, _) = view.line_at_y(visible.y());
        loop {
            let (y, height) = view.line_yrange(&line);
            if y > visible.y() + visible.height() {
                break;
            }
            draw(line.line() as usize, y, height);
            if !line.forward_line() {
                break;
            }
        }
    }

    /// The background is not made by tags: GTK 4.14 draws the one of whole lines wrongly after
    /// some movements, and that of empty lines not at all.
    #[derive(Default)]
    pub struct ColoredText {
        pub colors: RefCell<Vec<Option<gdk::RGBA>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ColoredText {
        const NAME: &'static str = "SalamanderRsColoredText";
        type Type = Text;
        type ParentType = gtk::TextView;
    }

    impl ObjectImpl for ColoredText {}
    impl WidgetImpl for ColoredText {}

    impl TextViewImpl for ColoredText {
        fn snapshot_layer(&self, layer: gtk::TextViewLayer, snapshot: gtk::Snapshot) {
            if layer == gtk::TextViewLayer::BelowText {
                let view = self.obj();
                let view: &gtk::TextView = view.upcast_ref();
                let visible = view.visible_rect();
                let colors = self.colors.borrow();
                visible_lines(view, |line, y, height| {
                    if let Some(Some(color)) = colors.get(line) {
                        let (x, width) = (visible.x() as f32, visible.width() as f32);
                        snapshot.append_color(color, &graphene::Rect::new(x, y as f32, width, height as f32));
                    }
                });
            }
            self.parent_snapshot_layer(layer, snapshot);
        }
    }

    glib::wrapper! {
        pub struct Text(ObjectSubclass<ColoredText>)
            @extends gtk::TextView, gtk::Widget,
            @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
    }

    impl Text {
        pub fn view(colors: Vec<Option<gdk::RGBA>>) -> gtk::TextView {
            let text: Text = glib::Object::new();
            text.imp().colors.replace(colors);
            text.upcast()
        }
    }

    #[derive(Default)]
    pub struct LineNumbers {
        pub view: glib::WeakRef<gtk::TextView>,
        pub numbers: OnceCell<Vec<Option<u32>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LineNumbers {
        const NAME: &'static str = "SalamanderRsLineNumbers";
        type Type = Gutter;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for LineNumbers {}

    impl WidgetImpl for LineNumbers {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            if orientation == gtk::Orientation::Vertical {
                return (0, 0, -1, -1);
            }
            let last = self.numbers.get().into_iter().flatten().flatten().max().map_or(0, |last| last + 1);
            let digits = "0".repeat(last.to_string().len());
            let width = self.obj().create_pango_layout(Some(&digits)).pixel_size().0 + 2 * MARGIN;
            (width, width, -1, -1)
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let (Some(view), Some(numbers)) = (self.view.upgrade(), self.numbers.get()) else { return };
            let area = self.obj();
            let mut color = area.color();
            color.set_alpha(color.alpha() * 0.55);
            let top = view.visible_rect().y();
            visible_lines(&view, |line, y, _| {
                let Some(Some(number)) = numbers.get(line) else { return };
                let layout = area.create_pango_layout(Some(&(number + 1).to_string()));
                let x = area.width() - MARGIN - layout.pixel_size().0;
                snapshot.save();
                snapshot.translate(&graphene::Point::new(x as f32, (y - top) as f32));
                snapshot.append_layout(&layout, &color);
                snapshot.restore();
            });
        }
    }

    glib::wrapper! {
        pub struct Gutter(ObjectSubclass<LineNumbers>)
            @extends gtk::Widget,
            @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
    }

    impl Gutter {
        pub fn new(view: &gtk::TextView, numbers: Vec<Option<u32>>) -> Gutter {
            let gutter: Gutter = glib::Object::new();
            gutter.add_css_class("monospace");
            gutter.set_overflow(gtk::Overflow::Hidden);
            gutter.imp().view.set(Some(view));
            let _ = gutter.imp().numbers.set(numbers);
            gutter
        }
    }
}

fn side_view(path: &Path, side: Side, index: usize, difference: &Highlight) -> (gtk::Box, View) {
    let text = rows::Text::view(row_colors(&difference.kinds, index));
    text.set_editable(false);
    text.set_cursor_visible(false);
    text.set_monospace(true);
    text.set_wrap_mode(gtk::WrapMode::None);
    text.set_left_margin(6);
    text.set_right_margin(6);
    let buffer = text.buffer();
    buffer.set_text(&side.text);
    mark_spans(&buffer, &difference.spans, index);
    let gutter = (!side.numbers.is_empty()).then(|| rows::Gutter::new(&text, side.numbers));
    text.set_gutter(gtk::TextWindowType::Left, gutter.as_ref());
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_vexpand(true);
    scrolled.set_hexpand(true);
    scrolled.set_child(Some(&text));
    let name = gtk::Label::new(Some(&path.to_string_lossy()));
    name.set_ellipsize(gtk::pango::EllipsizeMode::Start);
    name.set_xalign(0.0);
    name.set_tooltip_text(Some(&path.to_string_lossy()));
    let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
    column.append(&name);
    column.append(&scrolled);
    (column, View { text, gutter, scrolled })
}

struct Highlight {
    kinds: Vec<RowKind>,
    spans: Vec<(usize, [Range<usize>; 2])>,
}

/// They have to be seen on a light and on a dark background.
fn row_colors(kinds: &[RowKind], side: usize) -> Vec<Option<gtk::gdk::RGBA>> {
    let color = |red, green, blue, alpha| Some(gtk::gdk::RGBA::new(red, green, blue, alpha));
    let color = |kind: &RowKind| match (kind, side) {
        (RowKind::Same, _) => None,
        (RowKind::Changed, _) => color(0.95, 0.75, 0.1, 0.22),
        (RowKind::Removed, 0) => color(0.9, 0.2, 0.2, 0.22),
        (RowKind::Added, 1) => color(0.2, 0.75, 0.3, 0.25),
        _ => color(0.5, 0.5, 0.5, 0.22),
    };
    kinds.iter().map(color).collect()
}

fn mark_spans(buffer: &gtk::TextBuffer, spans: &[(usize, [Range<usize>; 2])], side: usize) {
    let tag = gtk::TextTag::builder().background_rgba(&gtk::gdk::RGBA::new(0.95, 0.6, 0.0, 0.5)).build();
    buffer.tag_table().add(&tag);
    for (row, ranges) in spans {
        let place = |at: usize| buffer.iter_at_line_offset(*row as i32, at as i32);
        if let (Some(from), Some(to)) = (place(ranges[side].start), place(ranges[side].end)) {
            buffer.apply_tag(&tag, &from, &to);
        }
    }
}

fn show(parent: &gtk::ApplicationWindow, paths: &[PathBuf; 2], difference: Difference) {
    let window = gtk::Window::builder()
        .transient_for(parent)
        .modal(false)
        .title(format!("Porovnání — {} a {}", wait::name(&paths[0]), wait::name(&paths[1])))
        .default_width(1100)
        .default_height(700)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.set_margin_top(6);
    content.set_margin_bottom(6);
    content.set_margin_start(6);
    content.set_margin_end(6);
    window.set_child(Some(&content));

    let Difference { sides, kinds, blocks, spans, summary } = difference;
    let highlight = Highlight { kinds, spans };
    let [left, right] = sides;
    let (left_column, left) = side_view(&paths[0], left, 0, &highlight);
    let (right_column, right) = side_view(&paths[1], right, 1, &highlight);
    let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
    paned.set_start_child(Some(&left_column));
    paned.set_end_child(Some(&right_column));
    paned.set_position(545);
    paned.set_vexpand(true);
    content.append(&paned);

    let status = gtk::Label::new(Some(&format!("{summary}   (Alt+↓ / Alt+↑ další / předchozí rozdíl, Esc zavřít)")));
    status.set_xalign(0.0);
    status.set_hexpand(true);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let place = gtk::Label::new(None);
    let previous = gtk::Button::from_icon_name("go-up-symbolic");
    previous.set_tooltip_text(Some("Předchozí rozdíl (Alt+↑)"));
    let next = gtk::Button::from_icon_name("go-down-symbolic");
    next.set_tooltip_text(Some("Další rozdíl (Alt+↓)"));
    let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bottom.append(&status);
    bottom.append(&place);
    bottom.append(&previous);
    bottom.append(&next);
    content.append(&bottom);

    synchronize(&left, &right);
    synchronize(&right, &left);

    let current = Rc::new(Cell::new(None::<usize>));
    let go = {
        let weak_view = left.text.downgrade();
        let place = place.downgrade();
        let current = Rc::clone(&current);
        Rc::new(move |forward: bool| {
            let (Some(view), Some(place)) = (weak_view.upgrade(), place.upgrade()) else { return };
            let last = blocks.len() - 1;
            let index = match current.get() {
                None => 0,
                Some(index) if forward => (index + 1).min(last),
                Some(index) => index.saturating_sub(1),
            };
            if current.replace(Some(index)) == Some(index) {
                view.error_bell();
            }
            place.set_text(&format!("{} / {}", index + 1, blocks.len()));
            let buffer = view.buffer();
            if let Some(line) = buffer.iter_at_line(blocks[index] as i32) {
                let mark = buffer.mark("block").unwrap_or_else(|| buffer.create_mark(Some("block"), &line, true));
                buffer.move_mark(&mark, &line);
                view.scroll_to_mark(&mark, 0.0, true, 0.0, 0.25);
            }
        })
    };
    for (button, forward) in [(&previous, false), (&next, true)] {
        let go = Rc::clone(&go);
        button.connect_clicked(move |_| go(forward));
    }
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_window = window.downgrade();
    let go_by_key = Rc::clone(&go);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        use gtk::gdk::{Key, ModifierType};
        let alt = modifiers.contains(ModifierType::ALT_MASK);
        let shift = modifiers.contains(ModifierType::SHIFT_MASK);
        match key {
            Key::Escape => {
                if let Some(window) = weak_window.upgrade() {
                    window.close();
                }
            }
            Key::Down if alt => go_by_key(true),
            Key::Up if alt => go_by_key(false),
            Key::F3 => go_by_key(!shift),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);
    window.present();
    left.text.grab_focus();
    // The heights of lines are not known before the text is shown.
    glib::idle_add_local_once(move || go(true));
}

/// Scrolls `to` with `from`. The same rows are kept side by side, whatever their height.
fn synchronize(from: &View, to: &View) {
    let (from_text, to_text) = (from.text.downgrade(), to.text.downgrade());
    let gutter = from.gutter.as_ref().map(|gutter| gutter.downgrade());
    let to_vertical = to.scrolled.vadjustment();
    from.scrolled.vadjustment().connect_value_changed(move |adjustment| {
        let (Some(from), Some(to)) = (from_text.upgrade(), to_text.upgrade()) else { return };
        if let Some(gutter) = gutter.as_ref().and_then(|gutter| gutter.upgrade()) {
            gutter.queue_draw();
        }
        let value = adjustment.value();
        let (line, top) = from.line_at_y(value as i32);
        let Some(other) = to.buffer().iter_at_line(line.line()) else { return };
        let wanted = f64::from(to.line_yrange(&other).0) + value - f64::from(top);
        // Small steps back would never end.
        if (to_vertical.value() - wanted).abs() >= 1.0 {
            to_vertical.set_value(wanted);
        }
    });
    let to_horizontal = to.scrolled.hadjustment();
    from.scrolled.hadjustment().connect_value_changed(move |adjustment| {
        if (to_horizontal.value() - adjustment.value()).abs() >= 1.0 {
            to_horizontal.set_value(adjustment.value());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(left: &[u8], right: &[u8]) -> Comparison {
        let temp = tempfile::tempdir().unwrap();
        let paths = ["left", "right"].map(|name| temp.path().join(name));
        fs::write(&paths[0], left).unwrap();
        fs::write(&paths[1], right).unwrap();
        compare(&paths, &AtomicBool::new(false)).unwrap()
    }

    fn different(left: &[u8], right: &[u8]) -> Difference {
        match run(left, right) {
            Comparison::Different(difference) => difference,
            Comparison::Same(text) => panic!("{text}"),
        }
    }

    #[test]
    fn texts_are_lined_up() {
        let result = different("a\npříliš\nc\n".as_bytes(), "a\npřílis\nx\ny\nc\n".as_bytes());
        assert_eq!(result.sides[0].text, "a\npříliš\n\n\nc");
        assert_eq!(result.sides[1].text, "a\npřílis\nx\ny\nc");
        assert_eq!(result.sides[0].numbers, [Some(0), Some(1), None, None, Some(2)]);
        assert_eq!(result.blocks, [1]);
        assert_eq!(result.spans, [(1, [5..6, 5..6])]);
        assert_eq!(result.summary, "1 rozdíl, vlevo 1 odlišný řádek, vpravo 3 odlišné řádky");
    }

    #[test]
    fn the_same_text_saved_differently() {
        assert!(matches!(run(b"abc", b"abc"), Comparison::Same(text) if text == "Soubory jsou shodné."));
        let Comparison::Same(text) = run("kůň\nžába\n".as_bytes(), b"k\xf9\xf2\r\n\x9e\xe1ba") else { panic!() };
        assert!(text.contains("Vlevo: UTF-8, konce řádků LF\n"), "{text}");
        assert!(text.contains("Vpravo: Windows-1250, konce řádků CRLF, poslední řádek neukončený"), "{text}");
        // What ends a line only for the window does not break the pairs.
        let result = different("a\rb\nc".as_bytes(), "a\u{2029}b\nd".as_bytes());
        assert_eq!(result.sides.each_ref().map(|side| side.text.lines().count()), [2, 2]);
    }

    #[test]
    fn difference_behind_the_shown_text() {
        let text = "řádek\n".repeat(MAX_TEXT as usize / 8 + 100);
        let result = different(format!("{text}a").as_bytes(), format!("{text}bc").as_bytes());
        let at = text.len();
        assert!(result.summary.starts_with(&format!("Textové soubory se liší od bajtu {at} ")), "{}", result.summary);
        assert_eq!(result.blocks.len(), 1);
        // The same characters have other codes in the two encodings.
        let old = |ch: u8| [&b"\xf8\xe1dek\n".repeat(MAX_TEXT as usize / 6 + 100)[..], &[b'\n', ch, b'\n']].concat();
        let (mut left, mut right) = (old(b'a'), old(b'b'));
        left.splice(0..0, *b"\x9akola\n");
        right.splice(0..0, *b"\xb9kola\n");
        let Comparison::Same(text) = run(&left, &right) else { panic!() };
        assert!(text.contains("Zbytek se neporovnával"), "{text}");
    }

    #[test]
    fn bytes_from_the_first_difference() {
        let mut left = vec![0u8; 5000];
        let mut right = left.clone();
        left[1000] = 1;
        right.truncate(4000);
        let result = different(&left, &right);
        assert!(result.summary.contains("od bajtu 1000 (0x3e8), velikosti"), "{}", result.summary);
        assert!(result.sides[0].text.starts_with("000002e0  00"));
        // 0x3e0 is the first different row, then the rows only on the left.
        assert_eq!(result.blocks, [16, (4000 - 0x2e0) / 16]);
        assert_eq!(result.kinds[16], RowKind::Changed);
        assert_eq!(result.kinds.last(), Some(&RowKind::Removed));
        assert_eq!(result.sides.each_ref().map(|side| side.text.split('\n').count()), [result.kinds.len(); 2]);
        assert!(different(&left, b"text").summary.starts_with("Binární"));
    }

    #[test]
    fn errors() {
        let temp = tempfile::tempdir().unwrap();
        let none = temp.path().join("none");
        let cancel = AtomicBool::new(false);
        assert!(compare(&[none.clone(), none], &cancel).unwrap_err().contains("none"));
        let directory = temp.path().to_path_buf();
        assert!(compare(&[directory.clone(), directory], &cancel).unwrap_err().contains("není běžný soubor"));
    }
}
