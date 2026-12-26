//! Databases of MariaDB and MySQL shown as directories with tables. Everything here only reads.
//!
//! Entries use virtual paths `mysql://<server id>/database/table`, relative for the local file
//! system like those of [`crate::remote`].

pub mod backup;
pub mod conn;
pub mod csv;
pub mod dump;
#[cfg(test)]
mod tests;

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mysql::prelude::Queryable;
use mysql::Value;

use crate::document;
use crate::model::{count, format_bytes_exact, DirectoryListing, EntryKind, FileEntry};
use crate::remote::servers::Server;
use crate::remote::{log, wire_path};
use conn::{Connection, Encryption};

pub const SCHEME: &str = "mysql://";

/// What the list says about a view.
pub const VIEW: &str = "pohled";
/// Rows of a table in the viewer and in the preview.
pub const SHOWN_ROWS: usize = 1000;

/// Characters of a cell and bytes of a binary cell that are shown.
const CELL_CHARS: usize = 1000;
const CELL_BYTES: usize = 32;

/// The server, a database or a table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Place {
    pub id: String,
    pub database: Option<String>,
    pub table: Option<String>,
}

/// A name of a database or a table as a part of a path, which it may contain in any form.
fn encode(name: &str) -> String {
    let dots = name.chars().all(|ch| ch == '.');
    let mut output = String::new();
    for ch in name.chars() {
        if matches!(ch, '/' | '\\' | '%') || ch.is_control() || dots {
            let mut bytes = [0; 4];
            output.extend(ch.encode_utf8(&mut bytes).bytes().map(|byte| format!("%{byte:02X}")));
        } else {
            output.push(ch);
        }
    }
    output
}

/// What is not a valid code, stays; the user could type it.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let code = (bytes[at] == b'%').then(|| text.get(at + 1..at + 3)).flatten();
        match code.and_then(|code| u8::from_str_radix(code, 16).ok()) {
            Some(byte) => {
                output.push(byte);
                at += 3;
            }
            None => {
                output.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8(output).unwrap_or_else(|_| text.to_owned())
}

impl Place {
    pub fn root(id: &str) -> Place {
        Place { id: id.to_owned(), database: None, table: None }
    }

    /// The database in the server, or the table in the database.
    pub fn join(&self, name: &str) -> Place {
        let mut place = self.clone();
        match place.database {
            None => place.database = Some(name.to_owned()),
            Some(_) => place.table = Some(name.to_owned()),
        }
        place
    }

    pub fn path(&self) -> PathBuf {
        PathBuf::from(format!("{SCHEME}{}{}", self.id, self.inner()))
    }

    /// `/database/table`
    fn inner(&self) -> String {
        let names = [&self.database, &self.table];
        let text: String = names.into_iter().flatten().map(|name| format!("/{}", encode(name))).collect();
        if text.is_empty() { "/".to_owned() } else { text }
    }

    pub fn parent(&self) -> Option<Place> {
        self.database.as_ref()?;
        let database = self.table.as_ref().and(self.database.clone());
        Some(Place { database, table: None, ..self.clone() })
    }

    /// The name shown in the list.
    pub fn name(&self) -> &str {
        self.table.as_ref().or(self.database.as_ref()).unwrap_or(&self.id)
    }

    /// `database.table` for people.
    pub fn title(&self) -> String {
        [&self.database, &self.table].into_iter().flatten().cloned().collect::<Vec<_>>().join(".")
    }

    /// `None` when the path does not lead to a database server or is too deep.
    pub fn parse(path: &Path) -> Option<Place> {
        let bytes = wire_path(path);
        let rest = std::str::from_utf8(&bytes).ok()?.strip_prefix(SCHEME)?;
        let (id, inner) = rest.split_once('/').unwrap_or((rest, ""));
        if id.is_empty() {
            return None;
        }
        let mut names: Vec<String> = Vec::new();
        for part in inner.split('/') {
            match part {
                "" | "." => {}
                ".." => drop(names.pop()),
                part => names.push(decode(part)),
            }
        }
        let mut names = names.into_iter();
        let place = Place { id: id.to_owned(), database: names.next(), table: names.next() };
        names.next().is_none().then_some(place)
    }

    /// Human readable location, e.g. `mysql://me@host/database`, which [`Place::resolve`] understands.
    pub fn pretty(&self) -> String {
        let label = conn::get(&self.id).map(|connection| encode(&connection.label())).unwrap_or_else(|| self.id.clone());
        format!("{SCHEME}{label}{}", self.inner())
    }

    /// The path, which can also have a name or an address of a connected server in place of its id.
    pub fn resolve(path: &Path) -> Option<Place> {
        let mut place = Place::parse(path)?;
        if conn::get(&place.id).is_none() {
            let connections = conn::all();
            let servers: Vec<_> = connections.iter().map(|connection| &connection.server).collect();
            place.id = find(&servers, &place.id)?.id.clone();
        }
        Some(place)
    }
}

/// The server that is called so in a path. What the panel shows goes before what a user could type.
fn find<'a>(servers: &[&'a Server], authority: &str) -> Option<&'a Server> {
    let shown = servers.iter().find(|server| encode(&server.label()) == authority);
    let typed = || servers.iter().find(|server| server.label() == authority || server.host == authority || server.name == authority);
    shown.or_else(typed).copied()
}

/// An identifier in a statement.
pub fn quote(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn text(value: Value) -> Option<String> {
    match value {
        Value::NULL => None,
        Value::Bytes(bytes) => Some(String::from_utf8(bytes).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())),
        Value::Int(number) => Some(number.to_string()),
        Value::UInt(number) => Some(number.to_string()),
        other => Some(other.as_sql(true)),
    }
}

/// Rows of texts; for statements about the structure of databases.
fn rows(session: &mut mysql::Conn, statement: &str) -> mysql::Result<Vec<Vec<Option<String>>>> {
    session.query_map(statement, |row: mysql::Row| row.unwrap_raw().into_iter().map(|value| value.and_then(text)).collect())
}

/// A text in a statement. Without backslashes it means the same in every mode of the server.
fn literal(value: &str) -> String {
    let bytes: String = value.bytes().map(|byte| format!("{byte:02x}")).collect();
    format!("CONVERT(x'{bytes}' USING utf8mb4)")
}

/// `column` is exactly `value`. The first condition lets the server look only where it has to,
/// the second one does not take letters of different case for the same.
fn matches(column: &str, value: &str) -> String {
    let value = literal(value);
    format!("{column} = {value} AND BINARY {column} = BINARY {value}")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjectKind {
    Table,
    View,
    /// A generator of numbers of MariaDB.
    Sequence,
}

/// What a database contains.
#[derive(Clone, Debug)]
pub struct Object {
    pub name: String,
    pub kind: ObjectKind,
    /// An estimate; exact only for some engines.
    pub rows: Option<u64>,
    pub size: u64,
    /// In seconds since 1970, when the server knows it.
    pub modified: Option<u64>,
}

impl Object {
    fn detail(&self) -> String {
        match (self.kind, self.rows) {
            (ObjectKind::View, _) => VIEW.to_owned(),
            (ObjectKind::Sequence, _) => "sekvence".to_owned(),
            (ObjectKind::Table, Some(rows)) => format!("~{}", format_bytes_exact(rows)),
            (ObjectKind::Table, None) => String::new(),
        }
    }
}

/// What a database contains altogether.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Totals {
    pub size: u64,
    /// An estimate.
    pub rows: u64,
    /// The last change of a table the server knows about, in seconds since 1970.
    pub modified: Option<u64>,
}

impl Totals {
    fn of(objects: &[Object]) -> Totals {
        Totals {
            size: objects.iter().map(|object| object.size).sum(),
            rows: objects.iter().filter(|object| object.kind == ObjectKind::Table).filter_map(|object| object.rows).sum(),
            modified: objects.iter().filter_map(|object| object.modified).max(),
        }
    }
}

fn databases(session: &mut mysql::Conn) -> mysql::Result<Vec<String>> {
    Ok(rows(session, "SHOW DATABASES")?.into_iter().filter_map(|mut row| row.swap_remove(0)).collect())
}

/// `None` when there is no such database, or the user must not see it.
pub fn objects(session: &mut mysql::Conn, database: &str) -> mysql::Result<Option<Vec<Object>>> {
    let statement = format!(
        "SELECT TABLE_NAME, TABLE_TYPE, TABLE_ROWS, COALESCE(DATA_LENGTH, 0) + COALESCE(INDEX_LENGTH, 0), \
         FLOOR(UNIX_TIMESTAMP(UPDATE_TIME)) FROM information_schema.TABLES WHERE {}",
        matches("TABLE_SCHEMA", database)
    );
    let found = rows(session, &statement)?;
    if found.is_empty() && !databases(session)?.iter().any(|name| name == database) {
        return Ok(None);
    }
    let objects = found.into_iter().filter_map(|row| {
        let [name, kind, rows, size, modified] = <[_; 5]>::try_from(row).ok()?;
        let kind = match kind.unwrap_or_default().as_str() {
            "VIEW" | "SYSTEM VIEW" => ObjectKind::View,
            "SEQUENCE" => ObjectKind::Sequence,
            _ => ObjectKind::Table,
        };
        let number = |text: Option<String>| text.and_then(|text| text.parse::<u64>().ok());
        Some(Object { name: name?, kind, rows: number(rows), size: number(size).unwrap_or(0), modified: number(modified) })
    });
    Ok(Some(objects.collect()))
}

/// Contents of the server or of a database for the panel.
fn list(place: &Place) -> Result<(Connected, Vec<FileEntry>), String> {
    let connection = conn::connected(&place.id)?;
    let entries = match &place.database {
        None => {
            let names = connection.browse(databases)?;
            names.into_iter().map(|name| database_entry(&connection, place.join(&name))).collect()
        }
        Some(database) => {
            let objects = connection.browse(|session| objects(session, database))?;
            let objects = objects.ok_or_else(|| format!("databáze „{database}“ neexistuje"))?;
            connection.set_totals(database, Totals::of(&objects));
            let entry = |object: Object| FileEntry {
                modified: object.modified.map(time),
                detail: object.detail(),
                ..entry(place.join(&object.name), EntryKind::File, object.size)
            };
            objects.into_iter().map(entry).collect()
        }
    };
    Ok((connection, entries))
}

fn time(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

/// A database with its totals, when they are known.
fn database_entry(connection: &Connection, place: Place) -> FileEntry {
    let totals = connection.totals(place.name());
    FileEntry {
        total: totals.map(|totals| totals.size),
        modified: totals.and_then(|totals| totals.modified).map(time),
        detail: totals.map(|totals| format!("~{}", format_bytes_exact(totals.rows))).unwrap_or_default(),
        ..entry(place, EntryKind::Directory, 0)
    }
}

/// The database as the list shows it with what has been found out about it.
pub fn known_database(place: &Place) -> Option<FileEntry> {
    let connection = conn::get(&place.id).filter(|_| place.database.is_some() && place.table.is_none())?;
    connection.totals(place.name())?;
    Some(database_entry(&connection, place.clone()))
}

/// Finds out the totals of a database, also for the next listings.
pub fn count_database(place: &Place) -> Result<Totals, String> {
    let database = place.database.as_ref().ok_or("není to databáze")?;
    let connection = conn::connected(&place.id)?;
    let objects = connection.browse(|session| objects(session, database))?;
    let totals = Totals::of(&objects.ok_or("databáze už neexistuje")?);
    connection.set_totals(database, totals);
    Ok(totals)
}

type Connected = std::sync::Arc<Connection>;

fn entry(place: Place, kind: EntryKind, size: u64) -> FileEntry {
    let name = place.name().to_owned();
    let folded_name = name.to_lowercase();
    FileEntry {
        sort_key: crate::names::sort_key(&name),
        folded_name,
        name: name.into(),
        attributes: Some(0),
        ..FileEntry::simple(place.path(), kind, size)
    }
}

/// Lists a server or a database for the panel (blocking; called from the loader thread).
pub fn read_directory(place: &Place) -> io::Result<DirectoryListing> {
    if place.table.is_some() {
        return Err(io::Error::other("tabulka není databáze"));
    }
    let (connection, entries) = list(place).map_err(io::Error::other)?;
    log::log(&connection.label(), "LIST", &place.inner());
    let encryption = match connection.encryption {
        Encryption::Verified => "",
        Encryption::Unverified => " · šifrováno",
        Encryption::None => " · NEŠIFROVÁNO",
    };
    Ok(DirectoryListing {
        entries,
        warnings: Vec::new(),
        disk_space: None,
        note: Some(format!("{} · jen pro čtení{encryption}", connection.version)),
    })
}

/// Sizes for the map; names are those from the paths.
pub fn read_sizes(place: &Place) -> Result<Vec<crate::treemap::Listed>, String> {
    let (_, entries) = list(place)?;
    let listed = |entry: FileEntry| crate::treemap::Listed {
        name: entry.path.file_name().unwrap_or_default().to_owned(),
        kind: entry.kind,
        size: entry.size,
    };
    Ok(entries.into_iter().map(listed).collect())
}

/// How values of a column are read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColumnKind {
    Text,
    /// A whole number.
    Integer,
    /// A number that can have a decimal point.
    Decimal,
    Binary,
    Bits,
    Geometry,
    /// Dates and types unknown to the program; the server writes them as a text.
    Other,
}

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub kind: ColumnKind,
    /// As the server writes it, e.g. `varchar(80)`.
    pub declared: String,
}

fn column_kind(data_type: &str) -> ColumnKind {
    match data_type {
        "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "json" | "enum" | "set" => ColumnKind::Text,
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "year" => ColumnKind::Integer,
        "decimal" | "float" | "double" => ColumnKind::Decimal,
        "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" | "vector" => ColumnKind::Binary,
        "bit" => ColumnKind::Bits,
        "geometry" | "point" | "linestring" | "polygon" | "multipoint" | "multilinestring" | "multipolygon"
        | "geometrycollection" | "geomcollection" => ColumnKind::Geometry,
        _ => ColumnKind::Other,
    }
}

pub fn columns(session: &mut mysql::Conn, database: &str, table: &str) -> mysql::Result<Vec<Column>> {
    let statement = format!(
        "SELECT COLUMN_NAME, DATA_TYPE, COLUMN_TYPE FROM information_schema.COLUMNS WHERE {} AND {} ORDER BY ORDINAL_POSITION",
        matches("TABLE_SCHEMA", database),
        matches("TABLE_NAME", table)
    );
    let column = |row: Vec<Option<String>>| {
        let [name, data_type, declared] = <[_; 3]>::try_from(row).ok()?;
        let kind = column_kind(&data_type?.to_lowercase());
        Some(Column { name: name?, kind, declared: declared.unwrap_or_default() })
    };
    Ok(rows(session, &statement)?.into_iter().filter_map(column).collect())
}

/// What to select to get the value, or only its beginning, as a text or bytes.
fn expression(column: &Column, short: bool) -> String {
    let name = quote(&column.name);
    match column.kind {
        ColumnKind::Text if short => format!("LEFT({name}, {})", CELL_CHARS + 1),
        ColumnKind::Geometry if short => format!("LEFT(ST_AsText({name}), {})", CELL_CHARS + 1),
        ColumnKind::Geometry => format!("ST_AsText({name})"),
        // Not every server lets a vector be cut.
        ColumnKind::Binary if short && column.declared.starts_with("vector") => format!("LEFT(HEX({name}), {})", 2 * CELL_BYTES + 1),
        ColumnKind::Binary if short => format!("HEX(LEFT({name}, {}))", CELL_BYTES + 1),
        ColumnKind::Bits => format!("{name} + 0"),
        _ => name,
    }
}

/// `None` for NULL.
fn shown(value: Value, kind: ColumnKind) -> Option<String> {
    let mut text = text(value)?;
    if kind == ColumnKind::Binary {
        let long = text.len() > 2 * CELL_BYTES;
        text.truncate(2 * CELL_BYTES);
        text = format!("0x{text}{}", if long { "…" } else { "" });
    } else if let Some((end, _)) = text.char_indices().nth(CELL_CHARS) {
        text.truncate(end);
        text.push('…');
    }
    Some(document::one_line(&text))
}

fn shown_rows(number: usize, more: bool) -> String {
    match more {
        true => format!("prvních {} řádků, tabulka pokračuje", format_bytes_exact(number as u64)),
        false => format!("celá tabulka: {}", count(number, "řádek", "řádky", "řádků")),
    }
}

/// The beginning of a table.
pub fn read_table(place: &Place, limit: document::Limit) -> Result<document::Table, String> {
    let (Some(database), Some(table)) = (&place.database, &place.table) else {
        return Err("není to tabulka".to_owned());
    };
    let connection = conn::connected(&place.id)?;
    let label = connection.label();
    log::log(&label, "VIEW", &place.inner());
    let result = connection.browse(|session| {
        let columns = columns(session, database, table)?;
        let list: Vec<String> = columns.iter().map(|column| expression(column, true)).collect();
        let list = if list.is_empty() { "*".to_owned() } else { list.join(", ") };
        // One more tells whether the table goes on.
        let statement = format!("SELECT {list} FROM {}.{} LIMIT {}", quote(database), quote(table), limit.rows + 1);
        let mut result = session.query_iter(statement)?;
        let columns: Vec<(String, ColumnKind)> = match columns.is_empty() {
            true => result.columns().as_ref().iter().map(|column| (column.name_str().into_owned(), ColumnKind::Other)).collect(),
            false => columns.into_iter().map(|column| (column.name, column.kind)).collect(),
        };
        let mut rows = Vec::new();
        let (mut size, mut more) = (0, false);
        for row in result.by_ref() {
            let row = row?;
            if rows.len() == limit.rows || size >= limit.text {
                more = true;
                continue;
            }
            let values = row.unwrap_raw().into_iter().zip(&columns);
            let cells: Vec<_> = values.map(|(value, (_, kind))| shown(value.unwrap_or(Value::NULL), *kind)).collect();
            size += cells.iter().flatten().map(String::len).sum::<usize>();
            rows.push(cells);
        }
        let columns = columns.into_iter().map(|(name, kind)| document::TableColumn {
            name: document::one_line(&name),
            right: matches!(kind, ColumnKind::Integer | ColumnKind::Decimal | ColumnKind::Bits),
        });
        Ok((columns.collect(), rows, more))
    });
    let (columns, rows, more): (Vec<_>, Vec<_>, _) = result.inspect_err(|error| log::log(&label, "ERROR", error))?;
    Ok(document::Table { status: shown_rows(rows.len(), more), columns, rows })
}

/// The beginning of a table as columns of a text.
pub fn read_table_text(place: &Place, limit: document::Limit) -> Result<document::Text, String> {
    let table = read_table(place, limit)?;
    let status = table.status.clone();
    let (text, cut) = table.into_text(limit.text);
    // With its spaces the text can be cut earlier. Two of its whole lines are the heading.
    let status = if cut { shown_rows(text.matches('\n').count().saturating_sub(2), true) } else { status };
    Ok(document::Text { text, status, wrap: false, truncated: cut })
}

/// What the server says about a database or a table.
pub fn describe(place: &Place) -> Result<String, String> {
    let connection = conn::connected(&place.id)?;
    let mut lines = vec![
        format!("Název: {}", place.name()),
        format!("Server: {} ({})", connection.server.display_name(), connection.label()),
        format!("Verze: {}", connection.version),
    ];
    let Some(database) = &place.database else { return Ok(lines.join("\n")) };
    let Some(table) = &place.table else {
        let found = connection.browse(|session| {
            let statement = "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME FROM information_schema.SCHEMATA WHERE ";
            let charset = rows(session, &(statement.to_owned() + &matches("SCHEMA_NAME", database)))?;
            Ok((charset, objects(session, database)?.unwrap_or_default()))
        });
        let (charset, objects) = found?;
        let totals = Totals::of(&objects);
        connection.set_totals(database, totals);
        let number = |kind| objects.iter().filter(|object| object.kind == kind).count();
        lines.push(format!("Tabulek: {}, pohledů: {}", number(ObjectKind::Table), number(ObjectKind::View)));
        lines.push(format!("Velikost: {}", crate::model::format_bytes(totals.size)));
        lines.push(format!("Řádků: asi {}", format_bytes_exact(totals.rows)));
        if totals.modified.is_some() {
            lines.push(format!("Změněno: {}", crate::model::format_modified(totals.modified.map(time))));
        }
        let charset: Vec<String> = charset.into_iter().flatten().flatten().collect();
        lines.push(format!("Kódování: {}", charset.join(", ")));
        return Ok(lines.join("\n"));
    };
    let (facts, columns) = connection.browse(|session| {
        let statement = format!(
            "SELECT ENGINE, TABLE_ROWS, DATA_LENGTH, INDEX_LENGTH, TABLE_COLLATION, CREATE_TIME, UPDATE_TIME, TABLE_COMMENT \
             FROM information_schema.TABLES WHERE {} AND {}",
            matches("TABLE_SCHEMA", database),
            matches("TABLE_NAME", table)
        );
        Ok((rows(session, &statement)?, columns(session, database, table)?))
    })?;
    let Some(facts) = facts.into_iter().next() else { return Err("tabulka neexistuje".to_owned()) };
    let size = |text: &str| text.parse().map_or_else(|_| text.to_owned(), crate::model::format_bytes);
    let rows = |text: &str| text.parse().map_or_else(|_| text.to_owned(), |rows| format!("asi {}", format_bytes_exact(rows)));
    let same = |text: &str| text.to_owned();
    let titles: [(&str, &dyn Fn(&str) -> String); 8] = [
        ("Úložiště", &same),
        ("Řádků", &rows),
        ("Data", &size),
        ("Indexy", &size),
        ("Řazení", &same),
        ("Vytvořeno", &same),
        ("Změněno", &same),
        ("Komentář", &same),
    ];
    for ((title, show), value) in titles.into_iter().zip(facts) {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            lines.push(format!("{title}: {}", show(&value)));
        }
    }
    const SHOWN: usize = 30;
    lines.push(String::new());
    lines.push(format!("Sloupce ({}):", columns.len()));
    lines.extend(columns.iter().take(SHOWN).map(|column| format!("  {}  {}", column.name, column.declared)));
    if columns.len() > SHOWN {
        lines.push("  …".to_owned());
    }
    Ok(lines.join("\n"))
}
