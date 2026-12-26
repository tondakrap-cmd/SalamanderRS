//! Documents the preview and the viewer can read: PDF as pictures of pages, Word and Excel as
//! text. The formats are read by craft-libs, https://github.com/storytold/craft-libs. Everything
//! here blocks and runs in a thread.

use std::fs::{self, File};
use std::io::Read;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use craft_pdf::interpret::InterpreterSettings;
use craft_pdf::raster::{self, RenderCache};
use craft_pdf::syntax::{DecryptionError, LoadPdfError, Pdf};
use craft_pdf::OpenError;
use craft_sheet::{builtin_format, col_letters, Value, Visibility};
use craft_wordmodel::numbering::Counters;
use craft_wordmodel::section::NumFormat;
use craft_wordmodel::{Block, Blocks, Document as WordDocument};

use crate::sheet_format::SheetNumber;

/// Larger documents are not read; all of the file has to be in memory.
pub const MAX_SIZE: u64 = 256 * 1024 * 1024;
/// Where `%PDF-` can stand, because some programs write something before it.
const PDF_HEAD: usize = 1024;
/// Wider columns of a table are not padded.
const MAX_COLUMN_WIDTH: usize = 40;
/// Tables in cells of tables.
const MAX_DEPTH: usize = 16;

const PASSWORD: &str = "Dokument je chráněný heslem.";
const DAMAGED: &str = "Dokument je poškozený nebo má nepodporovanou verzi formátu.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Pdf,
    Word,
    Sheet,
}

/// How much of a document is made into text.
#[derive(Clone, Copy)]
pub struct Limit {
    /// Rows of all sheets together.
    pub rows: usize,
    /// Bytes of the text.
    pub text: usize,
}

pub struct Text {
    pub text: String,
    pub status: String,
    /// Paragraphs, which need wrapping; a table would fall apart.
    pub wrap: bool,
    /// The document goes on.
    pub truncated: bool,
}

pub enum Failure {
    TooLarge,
    /// Why the document cannot be shown.
    Unreadable(String),
}

pub enum Document {
    Pdf(Pdf),
    Text(Text),
}

/// Recognizes a document by the beginning of the file and its name. Both are needed: many other
/// formats are ZIP or OLE files too, and `.xls` is often a text or HTML.
fn kind(path: &Path, head: &[u8]) -> Option<Kind> {
    let extension = path.extension().map(|extension| extension.to_string_lossy().to_lowercase()).unwrap_or_default();
    if head.starts_with(b"%PDF-") || extension == "pdf" && head.windows(5).any(|bytes| bytes == b"%PDF-") {
        return Some(Kind::Pdf);
    }
    if !is_zip(head) && !head.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
        return None;
    }
    match extension.as_str() {
        "doc" | "dot" | "docx" | "docm" | "dotx" | "dotm" => Some(Kind::Word),
        "xls" | "xlt" | "xlsx" | "xlsm" | "xltx" | "xltm" | "xlsb" => Some(Kind::Sheet),
        _ => None,
    }
}

fn is_zip(data: &[u8]) -> bool {
    data.starts_with(b"PK\x03\x04")
}

/// `None` when the file is not a document, or an error says why it cannot be shown. Documents
/// over `max_size` are not read.
pub fn open(path: &Path, max_size: u64, limit: Limit) -> Option<Result<Document, Failure>> {
    let mut file = File::open(path).ok()?;
    let mut data = Vec::new();
    file.by_ref().take(PDF_HEAD as u64).read_to_end(&mut data).ok()?;
    let kind = kind(path, &data)?;
    let max_size = max_size.min(MAX_SIZE);
    if fs::metadata(path).ok()?.len() > max_size {
        return Some(Err(Failure::TooLarge));
    }
    // The file could be growing.
    if let Err(error) = file.take(max_size).read_to_end(&mut data) {
        return Some(Err(Failure::Unreadable(error.to_string())));
    }
    if data.len() as u64 > max_size {
        return Some(Err(Failure::TooLarge));
    }
    // A damaged file must not end the program or leave the window waiting.
    let result = catch_unwind(AssertUnwindSafe(|| match kind {
        Kind::Pdf => open_pdf(data).map(Document::Pdf),
        Kind::Word => read_word(&data, limit).map(Document::Text),
        Kind::Sheet => read_sheets(&data, limit).map(Document::Text),
    }));
    Some(result.unwrap_or_else(|_| Err(DAMAGED.to_owned())).map_err(Failure::Unreadable))
}

// ---- PDF ----

fn open_pdf(data: Vec<u8>) -> Result<Pdf, String> {
    let pdf = craft_pdf::open(Arc::new(data), None).map_err(|error| match error {
        OpenError::Load(LoadPdfError::Decryption(DecryptionError::PasswordProtected)) => PASSWORD,
        _ => DAMAGED,
    })?;
    if pdf.pages().is_empty() {
        return Err("Dokument nemá žádnou stranu.".to_owned());
    }
    Ok(pdf)
}

/// Opaque RGBA pixels, 8 bits per channel.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Size of a page in points, with its rotation.
pub fn page_size(pdf: &Pdf, page: usize) -> Option<(f32, f32)> {
    let (width, height) = pdf.pages().get(page)?.render_dimensions();
    (width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0).then_some((width, height))
}

pub const PAGE_FAILED: &str = "Stranu nelze zobrazit.";

/// Draws a page. `scale` is in pixels per point and is reduced for pages that would be larger
/// than `max_side`.
pub fn draw_page(pdf: &Pdf, page: usize, scale: f32, max_side: u32, cancel: &Arc<AtomicBool>) -> Result<Picture, String> {
    let failed = || PAGE_FAILED.to_owned();
    let (width, height) = page_size(pdf, page).ok_or_else(failed)?;
    let scale = scale.min(max_side.min(raster::MAX_SIDE) as f32 / width.max(height));
    let size = [width, height].map(|side| ((side * scale).round() as u32).clamp(1, raster::MAX_SIDE));
    let options = raster::Options {
        scale: [scale; 2],
        size: Some(size),
        background: [255; 4],
        ..raster::Options::default()
    };
    let settings = InterpreterSettings { cancelled: Some(Arc::clone(cancel)), ..InterpreterSettings::default() };
    let raster = raster::render(&pdf.pages()[page], &RenderCache::new(), &settings, &options).map_err(|_| failed())?;
    Ok(Picture { width: raster.width, height: raster.height, pixels: raster.bytes().to_vec() })
}

// ---- Word ----

fn read_word(data: &[u8], limit: Limit) -> Result<Text, String> {
    use craft_doc_binary::DocbinError;
    use craft_docx::DocxError;

    // The name says little: Word opens a document with the other extension too. An encrypted
    // .docx is an OLE file.
    let (document, format) = if is_zip(data) || craft_docx::is_encrypted(data) {
        let document = craft_docx::read(data).map_err(|error| match error {
            DocxError::PasswordRequired | DocxError::WrongPassword | DocxError::Encryption(_) => PASSWORD,
            _ => DAMAGED,
        })?;
        (document, "Word")
    } else {
        let document = craft_doc_binary::read(data).map_err(|error| match error {
            DocbinError::PasswordRequired | DocbinError::WrongPassword | DocbinError::Encryption(_) => PASSWORD,
            _ => DAMAGED,
        })?;
        (document, "Word 97–2003")
    };
    let mut writer = WordWriter { document: &document, counters: Counters::default(), limit: limit.text, truncated: false };
    let mut text = String::new();
    writer.blocks(&document.body, 0, &mut text);
    if text.trim().is_empty() {
        text = "(Dokument neobsahuje text.)".to_owned();
    }
    Ok(Text { text, status: format!("Text dokumentu {format}"), wrap: true, truncated: writer.truncated })
}

struct WordWriter<'a> {
    document: &'a WordDocument,
    counters: Counters,
    limit: usize,
    truncated: bool,
}

impl WordWriter<'_> {
    fn blocks(&mut self, blocks: &Blocks, depth: usize, output: &mut String) {
        for block in blocks {
            if output.len() >= self.limit {
                self.truncated = true;
                return;
            }
            match &**block {
                Block::Para(paragraph) => {
                    let numbering = paragraph
                        .props
                        .numbering
                        .or_else(|| self.document.styles.resolve_para(&paragraph.props).numbering)
                        .filter(|numbering| numbering.num != 0);
                    let label = numbering.and_then(|numbering| {
                        let (label, level) =
                            self.counters.next_label(&self.document.numbering, numbering.num, numbering.level)?;
                        // Bullets are often from a font with its own codes.
                        let label = if matches!(level.format, NumFormat::Bullet) { "•".to_owned() } else { label };
                        Some((label, usize::from(numbering.level)))
                    });
                    if let Some((label, level)) = label.filter(|(label, _)| !label.is_empty()) {
                        output.push_str(&"    ".repeat(level.min(8)));
                        output.push_str(&label);
                        output.push(' ');
                    }
                    // Without what was deleted with tracked changes.
                    output.push_str(&readable(&paragraph.final_text()));
                    output.push('\n');
                    if cut(output, self.limit) {
                        self.truncated = true;
                        return;
                    }
                    if paragraph.section.is_some() {
                        self.counters.section_break(&self.document.numbering);
                    }
                }
                Block::Table(table) if depth < MAX_DEPTH => {
                    let mut rows = Vec::new();
                    let mut size = output.len();
                    for row in &table.rows {
                        if size >= self.limit {
                            self.truncated = true;
                            break;
                        }
                        let mut cells = Vec::new();
                        for (column, cell) in row.cells.iter().enumerate() {
                            if size >= self.limit {
                                self.truncated = true;
                                break;
                            }
                            let mut text = String::new();
                            self.blocks(&cell.blocks, depth + 1, &mut text);
                            let text = one_line(&text);
                            if !text.is_empty() {
                                size += text.len();
                                cells.push((column, CellText { text, right: false }));
                            }
                        }
                        rows.push(cells);
                    }
                    self.truncated |= !write_table(&rows, self.limit, output);
                }
                Block::Table(_) => {}
            }
        }
    }
}

/// Shortens the text to `limit` bytes. True when something was cut off.
fn cut(text: &mut String, limit: usize) -> bool {
    let long = text.len() > limit;
    if long {
        text.truncate(text.floor_char_boundary(limit));
    }
    long
}

/// Without characters that a text view shows as boxes; line and page breaks are kept as lines.
fn readable(text: &str) -> String {
    text.chars()
        .filter_map(|character| match character {
            '\u{b}' | '\u{c}' | '\r' | '\u{2028}' | '\u{2029}' => Some('\n'),
            '\t' | '\n' => Some(character),
            // Soft hyphens and places of objects.
            '\u{ad}' | '\u{fffc}' => None,
            _ if character.is_control() => None,
            _ => Some(character),
        })
        .collect()
}

pub fn one_line(text: &str) -> String {
    readable(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---- Tables ----

pub struct CellText {
    pub text: String,
    /// Numbers are aligned to the right.
    pub right: bool,
}

/// Cells of a row that show something, with their columns in ascending order.
type RowText = Vec<(usize, CellText)>;

/// Writes the rows as columns of the same width. Long cells stay whole and only move the rest
/// of their row. False when the output was cut at the limit; in a table with few cells it is
/// mostly space, which has to count too.
fn write_table(rows: &[RowText], limit: usize, output: &mut String) -> bool {
    let mut widths = Vec::new();
    for (column, cell) in rows.iter().flatten() {
        if widths.len() <= *column {
            widths.resize(column + 1, 0);
        }
        widths[*column] = cell.text.chars().count().min(MAX_COLUMN_WIDTH).max(widths[*column]);
    }
    for row in rows {
        if output.len() >= limit {
            return false;
        }
        let start = output.len();
        let mut next = 0;
        for (column, cell) in row {
            if next > 0 {
                output.push_str(" │ ");
            }
            for width in &widths[next..*column] {
                output.extend(std::iter::repeat_n(' ', *width));
                output.push_str(" │ ");
            }
            let space = " ".repeat(widths[*column].saturating_sub(cell.text.chars().count()));
            let (before, after) = if cell.right { (space.as_str(), "") } else { ("", space.as_str()) };
            output.extend([before, &cell.text, after]);
            next = column + 1;
        }
        output.truncate(start + output[start..].trim_end().len());
        output.push('\n');
        if cut(output, limit) {
            return false;
        }
    }
    true
}

pub struct TableColumn {
    pub name: String,
    /// Numbers are aligned to the right.
    pub right: bool,
}

/// A value of a table of a database.
#[derive(Debug)]
pub struct TableValue {
    /// Without line breaks.
    pub shown: String,
    /// As it is in the table, when it is shown differently, e.g. always when it is `cut`.
    pub raw: Option<String>,
    /// It is only the beginning of a long value.
    pub cut: bool,
}

impl TableValue {
    pub fn new(raw: String, cut: bool) -> TableValue {
        let mut shown = one_line(&raw);
        if cut {
            shown.push('…');
        }
        TableValue { raw: (shown != raw).then_some(raw), shown, cut }
    }

    /// Bytes it takes.
    pub fn size(&self) -> usize {
        self.shown.len() + self.raw.as_ref().map_or(0, String::len)
    }

    /// `whole` was read later; it is still the same value as far as this one goes.
    pub fn is_beginning_of(&self, whole: &TableValue) -> bool {
        match self.cut {
            // The value went on.
            true => whole.raw().len() > self.raw().len() && whole.raw().starts_with(self.raw()),
            false => whole.raw() == self.raw(),
        }
    }

    pub fn raw(&self) -> &str {
        self.raw.as_deref().unwrap_or(&self.shown)
    }
}

/// The beginning of a table of a database.
pub struct Table {
    pub columns: Vec<TableColumn>,
    /// `None` for NULL.
    pub rows: Vec<Vec<Option<TableValue>>>,
    /// How much of the table it is.
    pub status: String,
}

impl Table {
    /// Aligned columns with underlined names, and whether the text was cut at the limit. Long
    /// values are shortened, so that they do not move the rest of their row.
    pub fn into_text(self, limit: usize) -> (String, bool) {
        let rights: Vec<bool> = self.columns.iter().map(|column| column.right).collect();
        let heading = self.columns.into_iter().map(|column| (column.name, false)).collect();
        let rows = self.rows.into_iter().map(|row| {
            row.into_iter().zip(&rights).map(|(value, right)| (value.map_or_else(|| "NULL".to_owned(), |value| value.shown), *right)).collect()
        });
        let cell = |(mut text, right): (String, bool)| {
            if text.chars().count() > MAX_COLUMN_WIDTH {
                let end = text.char_indices().nth(MAX_COLUMN_WIDTH - 1).map_or(text.len(), |(end, _)| end);
                text.truncate(end);
                text.push('…');
            }
            CellText { text, right }
        };
        let rows: Vec<RowText> = std::iter::once(heading)
            .chain(rows)
            .map(|row: Vec<_>| row.into_iter().map(cell).enumerate().collect())
            .collect();
        let mut text = String::new();
        let complete = write_table(&rows, limit, &mut text);
        if let Some(end) = text.find('\n') {
            let line: String = text[..end].chars().map(|ch| if ch == '│' { '┼' } else { '─' }).collect();
            text.insert_str(end + 1, &(line + "\n"));
        }
        (text, !complete)
    }
}

// ---- Excel ----

/// Rows of a sheet with their numbers, only with cells that show something.
type SheetRows = Vec<(u32, Vec<(u32, CellText)>)>;

struct SheetWriter {
    limit: Limit,
    rows: usize,
    size: usize,
    truncated: bool,
    /// Every sheet in turn.
    sheets: Vec<(String, SheetRows)>,
}

impl SheetWriter {
    fn sheet(&mut self, name: &str, visibility: Visibility) {
        let hidden = if visibility == Visibility::Visible { "" } else { " (skrytý)" };
        self.sheets.push((format!("List {name}{hidden}"), Vec::new()));
    }

    /// False when there is no room for more. Cells are read only while there is some: many can
    /// share one long text of the file.
    fn row(&mut self, index: u32, cells: impl Iterator<Item = (u32, Value, String)>, date_1904: bool) -> bool {
        if self.rows >= self.limit.rows || self.size >= self.limit.text {
            self.truncated = true;
            return false;
        }
        let mut shown = Vec::new();
        for (column, value, format) in cells {
            if self.size >= self.limit.text {
                self.truncated = true;
                break;
            }
            let mut cell = cell_text(&value, &format, date_1904);
            if !cell.text.is_empty() {
                self.truncated |= cut(&mut cell.text, self.limit.text - self.size);
                self.size += cell.text.len() + 3;
                shown.push((column, cell));
            }
        }
        // A damaged file can have them in any order, or some twice.
        shown.sort_by_key(|(column, _)| *column);
        shown.dedup_by_key(|(column, _)| *column);
        if let Some((_, rows)) = self.sheets.last_mut().filter(|_| !shown.is_empty()) {
            self.rows += 1;
            rows.push((index, shown));
        }
        !self.truncated
    }

    /// `count` is the number of all sheets.
    fn finish(mut self, format: &str, count: usize) -> Text {
        let mut text = String::new();
        if self.truncated {
            // There was no room for any row of the last one, so it only seems to be empty.
            self.sheets.pop_if(|(_, rows)| rows.is_empty());
        }
        for (heading, rows) in self.sheets {
            if text.len() >= self.limit.text {
                self.truncated = true;
                break;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&heading);
            text.push_str("\n\n");
            if rows.is_empty() {
                text.push_str("(prázdný)\n");
                continue;
            }
            // Columns without anything are left out; the letters say which these are.
            let mut columns: Vec<u32> = rows.iter().flat_map(|(_, cells)| cells.iter().map(|(column, _)| *column)).collect();
            columns.sort_unstable();
            columns.dedup();
            let letters = columns.iter().map(|column| CellText { text: col_letters(*column), right: false });
            let heading = CellText { text: String::new(), right: false };
            let mut table: Vec<RowText> = vec![std::iter::once(heading).chain(letters).enumerate().collect()];
            table.extend(rows.into_iter().map(|(index, cells)| {
                let number = CellText { text: (index + 1).to_string(), right: true };
                let cells = cells.into_iter().filter_map(|(column, cell)| Some((1 + columns.binary_search(&column).ok()?, cell)));
                std::iter::once((0, number)).chain(cells).collect()
            }));
            self.truncated |= !write_table(&table, self.limit.text, &mut text);
        }
        let sheets = match count {
            1 => "1 list".to_owned(),
            2..=4 => format!("{count} listy"),
            _ => format!("{count} listů"),
        };
        Text { text, status: format!("Tabulka {format}, {sheets}"), wrap: false, truncated: self.truncated }
    }
}

/// The formula of a cell whose result the file does not have; nothing is calculated here.
fn or_formula(value: Value, formula: Option<&str>) -> Value {
    match (value, formula) {
        // The text is in another cell that shares it.
        (Value::Empty, Some("")) => Value::Text("(vzorec bez uloženého výsledku)".into()),
        (Value::Empty, Some(formula)) => Value::Text(format!("={formula}").into()),
        (value, _) => value,
    }
}

fn cell_text(value: &Value, format: &str, date_1904: bool) -> CellText {
    let (text, right) = match value {
        Value::Empty => (String::new(), false),
        Value::Text(text) => (one_line(text), false),
        Value::Bool(value) => (if *value { "PRAVDA" } else { "NEPRAVDA" }.to_owned(), false),
        Value::Error(error) => (error.to_string(), false),
        Value::Number(number) => (SheetNumber { value: *number, date_1904 }.show(format), true),
    };
    CellText { text, right }
}

fn read_sheets(data: &[u8], limit: Limit) -> Result<Text, String> {
    let writer = SheetWriter { limit, rows: 0, size: 0, truncated: false, sheets: Vec::new() };
    if is_zip(data) {
        read_xlsx(data, writer)
    } else if craft_docx::is_encrypted(data) {
        // The same encrypted package as of Word.
        Err(PASSWORD.to_owned())
    } else {
        read_xls(data, writer)
    }
}

fn read_xls(data: &[u8], mut writer: SheetWriter) -> Result<Text, String> {
    let workbook = craft_xls::read(data)
        .map_err(|error| match error {
            craft_xls::Error::Encrypted | craft_xls::Error::UnsupportedEncryption(_) | craft_xls::Error::WrongPassword => PASSWORD,
            _ => DAMAGED,
        })?
        .workbook;
    for sheet in &workbook.sheets {
        if writer.truncated {
            break;
        }
        writer.sheet(&sheet.name, sheet.visibility);
        let cells: Vec<_> = sheet.cells.iter().collect();
        for row in cells.chunk_by(|(first, _), (second, _)| first.row == second.row) {
            let index = row[0].0.row;
            let cells = row.iter().map(|(at, cell)| {
                let format = cell.format.and_then(|format| workbook.formats.get(usize::from(format)));
                let value = or_formula(cell.value.clone(), cell.formula.as_ref().map(|formula| formula.text.as_str()));
                (at.col, value, format.map(|format| format.number_format.clone()).unwrap_or_default())
            });
            if !writer.row(index, cells, workbook.date_1904) {
                break;
            }
        }
    }
    Ok(writer.finish("Excel 97–2003", workbook.sheets.len()))
}

fn read_xlsx(data: &[u8], mut writer: SheetWriter) -> Result<Text, String> {
    use craft_xlsx::{Error, Limits, Package, SheetKind};

    let damaged = |_: Error| DAMAGED.to_owned();
    let mut package = Package::open(data, &Limits::default()).map_err(damaged)?;
    let workbook = package.workbook().map_err(damaged)?;
    let strings = package.shared_strings().map_err(damaged)?;
    // Without them the dates are only numbers.
    let styles = package.styles().ok().flatten();
    let sheets: Vec<_> = workbook.sheets.iter().filter(|sheet| sheet.kind == SheetKind::Worksheet).collect();
    for sheet in &sheets {
        if writer.truncated {
            break;
        }
        writer.sheet(&sheet.name, sheet.visibility);
        let result = package.sheet(sheet, |row| {
            let cells = row.cells.iter().map(|cell| {
                let mut format = styles.as_ref().and_then(|styles| styles.cell_number_format(cell.style)).unwrap_or_default();
                if format.is_empty() && matches!(cell.value, craft_xlsx::CellValue::Date(_)) {
                    format = builtin_format(22).unwrap_or_default();
                }
                let value = cell.value.resolve(&strings, workbook.date_1904);
                let value = or_formula(value, cell.formula.as_ref().map(|formula| formula.text.as_str()));
                (cell.at.col, value, format.to_owned())
            });
            // An error is the only way to stop.
            if writer.row(row.index, cells, workbook.date_1904) { Ok(()) } else { Err(Error::TooLarge(String::new())) }
        });
        if result.is_err() && !writer.truncated {
            return Err(DAMAGED.to_owned());
        }
    }
    Ok(writer.finish("Excel", sheets.len()))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use craft_wordmodel::{CharProps, ListKind, Paragraph, Table};
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    const LIMIT: Limit = Limit { rows: 100, text: 10_000 };

    /// A PDF with pages of these sizes in points; the left half of each is blue.
    pub fn pdf(pages: &[(u32, u32)]) -> Vec<u8> {
        let kids: String = (0..pages.len()).map(|index| format!("{} 0 R ", 3 + 2 * index)).collect();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", pages.len()),
        ];
        for (index, (width, height)) in pages.iter().enumerate() {
            let content = format!("0 0 1 rg 0 0 {} {height} re f", width / 2);
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Contents {} 0 R >>",
                4 + 2 * index
            ));
            objects.push(format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()));
        }
        let mut data = "%PDF-1.4\n".to_owned();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(data.len());
            data.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
        }
        let start = data.len();
        data.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1));
        data.extend(offsets.iter().map(|offset| format!("{offset:010} 00000 n \n")));
        data.push_str(&format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n", objects.len() + 1));
        data.into_bytes()
    }

    /// A document with a list and a table.
    pub fn word() -> WordDocument {
        let mut document = WordDocument::from_text("Žluťoučký kůň\nprvní\ndruhý\nkonec");
        let list = Arc::make_mut(&mut document.numbering).add_list(ListKind::Numbered);
        for block in &mut document.body[1..3] {
            let Block::Para(paragraph) = Arc::make_mut(block) else { panic!("not a paragraph") };
            paragraph.props.numbering =
                Some(craft_wordmodel::props::NumRef { num: list, level: 0 });
        }
        let mut table = Table::new(2, 2, 400.0);
        for (row, texts) in [["Jméno", "Věk"], ["Žofie Nováková", "42"]].iter().enumerate() {
            for (column, text) in texts.iter().enumerate() {
                let paragraph = Paragraph::with_text(text, CharProps::default());
                table.rows[row].cells[column].blocks = vec![craft_wordmodel::para_block(paragraph)];
            }
        }
        document.body.insert(3, Arc::new(Block::Table(table)));
        document
    }

    struct Files(tempfile::TempDir);

    impl Files {
        fn new() -> Files {
            Files(tempfile::tempdir().unwrap())
        }

        fn write(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.0.path().join(name);
            fs::write(&path, data).unwrap();
            path
        }

        fn open(&self, name: &str, data: &[u8], limit: Limit) -> Option<Result<Document, Failure>> {
            open(&self.write(name, data), MAX_SIZE, limit)
        }

        fn text(&self, name: &str, data: &[u8], limit: Limit) -> Text {
            match self.open(name, data, limit) {
                Some(Ok(Document::Text(text))) => text,
                Some(Err(Failure::Unreadable(message))) => panic!("{message}"),
                _ => panic!("not a text"),
            }
        }

        fn failure(&self, name: &str, data: &[u8]) -> String {
            match self.open(name, data, LIMIT) {
                Some(Err(Failure::Unreadable(message))) => message,
                _ => panic!("no failure"),
            }
        }
    }

    #[test]
    fn documents_are_known_by_name_and_content() {
        let zip = b"PK\x03\x04";
        let ole = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";
        for (name, head, expected) in [
            ("a.PDF", &b"%PDF-1.7"[..], Some(Kind::Pdf)),
            ("without extension", b"%PDF-1.7", Some(Kind::Pdf)),
            ("a.pdf", b"\n\n%PDF-1.7", Some(Kind::Pdf)),
            ("a.txt", b"It begins with %PDF-1.7", None),
            ("a.docx", zip, Some(Kind::Word)),
            ("a.doc", ole, Some(Kind::Word)),
            ("a.XLSX", zip, Some(Kind::Sheet)),
            ("a.xls", ole, Some(Kind::Sheet)),
            ("a.zip", zip, None),
            ("a.msi", ole, None),
            // Written by many web applications.
            ("a.xls", b"<html><table>", None),
            ("a.doc", b"{\\rtf1", None),
        ] {
            assert_eq!(kind(Path::new(name), head), expected, "{name}");
        }
    }

    #[test]
    fn word_documents_old_and_new() {
        let files = Files::new();
        let expected = "Žluťoučký kůň\n1. první\n2. druhý\nJméno          │ Věk\nŽofie Nováková │ 42\nkonec\n";
        for (name, data, status) in [
            ("a.docx", craft_docx::write(&word()).unwrap(), "Text dokumentu Word"),
            ("a.doc", craft_doc_binary::write(&word()).unwrap(), "Text dokumentu Word 97–2003"),
        ] {
            let text = files.text(name, &data, LIMIT);
            assert_eq!((text.text.as_str(), text.status.as_str()), (expected, status), "{name}");
            assert!(text.wrap && !text.truncated);
        }
        let data = craft_docx::write(&WordDocument::from_text(&"řádek\n".repeat(1000))).unwrap();
        let text = files.text("long.docx", &data, Limit { rows: 1, text: 100 });
        assert!(text.truncated && text.text.len() < 120, "{}", text.text.len());
        let empty = craft_docx::write(&WordDocument::from_text("")).unwrap();
        assert!(files.text("empty.docx", &empty, LIMIT).text.contains("neobsahuje"));
    }

    #[test]
    fn spreadsheets_old_and_new() {
        let files = Files::new();
        let rows = r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="C1"><v>12.5</v></c></row>
            <row r="4"><c r="A4" t="b"><v>1</v></c><c r="C4"><v>100</v></c></row>"#;
        let data = craft_xlsx::testing::workbook(&[("Ceník", rows), ("Nic", "")], &["Čaj\nzelený"]).unwrap();
        let text = files.text("a.xlsx", &data, LIMIT);
        let expected = "List Ceník\n\n  │ A          │ C\n1 │ Čaj zelený │ 12,5\n4 │ PRAVDA     │  100\n\nList Nic\n\n(prázdný)\n";
        assert_eq!((text.text.as_str(), text.status.as_str()), (expected, "Tabulka Excel, 2 listy"));
        assert!(!text.wrap && !text.truncated);

        let row = |cells: &[&str]| cells.iter().map(|cell| cell.to_string()).collect::<Vec<_>>();
        let data = craft_xls::testing::workbook(&[("List1", vec![row(&["Datum", "", "x"]), row(&["date:46380"])])]).unwrap();
        let text = files.text("a.xls", &data, LIMIT);
        assert_eq!(text.text, "List List1\n\n  │ A          │ C\n1 │ Datum      │ x\n2 │ 24.12.2026\n");
        assert_eq!(text.status, "Tabulka Excel 97–2003, 1 list");
    }

    #[test]
    fn long_spreadsheets_are_cut() {
        let files = Files::new();
        let rows: String = (1..=50).map(|row| format!(r#"<row r="{row}"><c r="A{row}"><v>{row}</v></c></row>"#)).collect();
        let sheets: Vec<_> = ["a", "b", "c", "d", "e"].iter().map(|name| (*name, rows.as_str())).collect();
        let data = craft_xlsx::testing::workbook(&sheets, &[]).unwrap();
        // The second sheet ends exactly at the limit.
        for (rows, last) in [(60, "10 │ 10\n"), (100, "50 │ 50\n")] {
            let text = files.text("a.xlsx", &data, Limit { rows, text: 100_000 });
            assert!(text.truncated && text.text.ends_with(last), "{}", text.text);
            assert_eq!(text.text.matches("List ").count(), 2);
            assert!(text.status.ends_with("5 listů"));
        }
        assert!(!files.text("a.xlsx", &data, Limit { rows: 250, text: 100_000 }).truncated);
    }

    /// Every cell in its own column, so nearly all of the table is only space.
    #[test]
    fn space_in_tables_counts_too() {
        let files = Files::new();
        let rows: String = (0..1000)
            .map(|index| format!(r#"<row r="{0}"><c r="{1}{0}"><v>7</v></c></row>"#, index + 1, col_letters(index)))
            .collect();
        let data = craft_xlsx::testing::workbook(&[("a", &rows), ("b", &rows)], &[]).unwrap();
        let text = files.text("a.xlsx", &data, Limit { rows: 100_000, text: 100_000 });
        assert!(text.truncated && text.text.len() <= 100_000, "{}", text.text.len());
        assert!(!text.text.contains("List b"));
        assert!(text.text.lines().any(|line| line.ends_with(" 7")));

        let mut table = Table::new(500, 20, 400.0);
        for (index, row) in table.rows.iter_mut().enumerate() {
            let paragraph = Paragraph::with_text("dlouhý text buňky", CharProps::default());
            row.cells[index % 20].blocks = vec![craft_wordmodel::para_block(paragraph)];
        }
        let mut document = WordDocument::new();
        document.body = vec![Arc::new(Block::Table(table))];
        let text = files.text("a.docx", &craft_docx::write(&document).unwrap(), LIMIT);
        assert!(text.truncated && text.text.len() <= LIMIT.text, "{}", text.text.len());
    }

    #[test]
    fn long_paragraphs_and_cells_are_cut() {
        let files = Files::new();
        let long = "ž".repeat(LIMIT.text);
        let mut table = Table::new(1, 1, 400.0);
        table.rows[0].cells[0].blocks = WordDocument::from_text(&long).body;
        let mut with_table = WordDocument::new();
        with_table.body = vec![Arc::new(Block::Table(table))];
        // An odd limit is in the middle of a character.
        for text in [LIMIT.text, LIMIT.text - 1] {
            for document in [&WordDocument::from_text(&long), &with_table] {
                let data = craft_docx::write(document).unwrap();
                let text = files.text("a.docx", &data, Limit { text, ..LIMIT });
                assert!(text.truncated && (9_990..=LIMIT.text).contains(&text.text.len()), "{}", text.text.len());
            }
            let rows = format!(r#"<row r="1"><c r="A1" t="inlineStr"><is><t>{long}</t></is></c></row>"#);
            let data = craft_xlsx::testing::workbook(&[("a", &rows)], &[]).unwrap();
            let text = files.text("a.xlsx", &data, Limit { text, ..LIMIT });
            assert!(text.truncated && (9_990..=LIMIT.text).contains(&text.text.len()), "{}", text.text.len());
        }
    }

    /// Text that has no room is not even read; the cells can share one long string.
    #[test]
    fn wide_rows_are_read_only_to_the_limit() {
        let mut read = 0;
        let mut writer = SheetWriter { limit: LIMIT, rows: 0, size: 0, truncated: false, sheets: Vec::new() };
        writer.sheet("a", Visibility::Visible);
        let text: Arc<str> = "x".repeat(3000).into();
        let cells = (0..128).inspect(|_| read += 1).map(|column| (column, Value::Text(text.clone()), String::new()));
        assert!(!writer.row(0, cells, false));
        assert!(read <= 5, "{read}");
        assert!(writer.size <= LIMIT.text + 3, "{}", writer.size);
        let text = writer.finish("Excel", 1);
        assert!(text.truncated && text.text.contains("1 │ xxx") && text.text.len() <= LIMIT.text);
    }

    #[test]
    fn formulas_without_results() {
        let rows = r#"<row r="1"><c r="A1"><f>SUM(1,2)</f></c><c r="B1"><f>SUM(1,2)</f><v></v></c>
            <c r="C1"><f>SUM(1,2)</f><v>3</v></c><c r="D1"><f>1-1</f><v>0</v></c>
            <c r="E1"><f t="shared" si="0"/></c><c r="F1" t="str"><f>""</f><v></v></c></row>"#;
        let data = craft_xlsx::testing::workbook(&[("a", rows)], &[]).unwrap();
        let text = Files::new().text("a.xlsx", &data, LIMIT).text;
        let line = text.lines().last().unwrap();
        assert_eq!(line, "1 │ =SUM(1,2) │ =SUM(1,2) │ 3 │ 0 │ (vzorec bez uloženého výsledku)");
    }

    #[test]
    fn cells_out_of_order() {
        let rows = r#"<row r="1"><c r="C1"><v>3</v></c><c r="A1"><v>1</v></c><c r="C1"><v>4</v></c></row>"#;
        let data = craft_xlsx::testing::workbook(&[("a", rows)], &[]).unwrap();
        assert_eq!(Files::new().text("a.xlsx", &data, LIMIT).text, "List a\n\n  │ A │ C\n1 │ 1 │ 3\n");
    }

    #[test]
    fn unreadable_documents() {
        let files = Files::new();
        let package = craft_docx::write(&word()).unwrap();
        let locked = craft_docx::encrypt_with_spin_count(&package, "heslo", 10).unwrap();
        for name in ["a.docx", "a.xlsx"] {
            assert_eq!(files.failure(name, &locked), PASSWORD, "{name}");
            assert_eq!(files.failure(name, &package[..package.len() / 2]), DAMAGED, "{name}");
        }
        for name in ["a.doc", "a.xls"] {
            assert_eq!(files.failure(name, b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1 and nothing"), DAMAGED, "{name}");
        }
        assert_eq!(files.failure("a.pdf", b"%PDF-1.7 and nothing"), DAMAGED);
        let path = files.write("large.docx", &package);
        assert!(matches!(open(&path, package.len() as u64 - 1, LIMIT), Some(Err(Failure::TooLarge))));
        assert!(matches!(open(&path, package.len() as u64, LIMIT), Some(Ok(_))));
        assert!(open(&files.0.path().join("missing.pdf"), MAX_SIZE, LIMIT).is_none());
    }

    #[test]
    fn pages_are_drawn() {
        let files = Files::new();
        let Some(Ok(Document::Pdf(document))) = files.open("a.pdf", &pdf(&[(200, 100), (100, 300)]), LIMIT) else {
            panic!("not a PDF")
        };
        assert_eq!(document.pages().len(), 2);
        assert_eq!(page_size(&document, 1), Some((100.0, 300.0)));
        assert_eq!(page_size(&document, 2), None);
        let cancel = Arc::default();
        let picture = draw_page(&document, 0, 2.0, 1000, &cancel).unwrap();
        assert_eq!((picture.width, picture.height), (400, 200));
        let pixel = |x: usize, y: usize| &picture.pixels[(y * 400 + x) * 4..][..4];
        assert_eq!((pixel(50, 100), pixel(350, 100)), (&[0, 0, 255, 255][..], &[255; 4][..]));
        // Reduced to the largest side.
        let picture = draw_page(&document, 1, f32::MAX, 600, &cancel).unwrap();
        assert_eq!((picture.width, picture.height), (200, 600));
        assert!(draw_page(&document, 2, 1.0, 1000, &cancel).is_err());
        cancel.store(true, Ordering::Relaxed);
        assert!(draw_page(&document, 0, 1.0, 1000, &cancel).is_err());
    }
}
