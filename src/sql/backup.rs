//! F5 from a database server to a directory: a database becomes a directory and a table a file.

use std::fs;
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::conn::{describe, Connection};
use super::dump::{self, Program, Request};
use super::{csv, objects, quote, rows, Object, ObjectKind, Place};
use crate::archive::JobResult;
use crate::model::{format_bytes, OpError};
use crate::remote::log;

/// Files of a database besides the tables, in the order in which they are to be restored.
pub const DATABASE: &str = "_0_databaze.sql";
pub const ROUTINES: &str = "_1_procedury.sql";
pub const VIEWS: &str = "_2_pohledy.sql";
pub const TRIGGERS: &str = "_3_triggery.sql";
pub const EVENTS: &str = "_4_udalosti.sql";
/// The list of all files at the end of [`DATABASE`].
const FILES: &str = "-- Soubory zálohy:\n";
const FILE: &str = "--   ";
/// Before the number of files at the very end, so that a list that was cut is recognized.
const FILES_END: &str = "-- Konec seznamu, souborů: ";
/// The server makes their content itself.
const VIRTUAL: [&str; 3] = ["information_schema", "performance_schema", "sys"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Sql,
    Csv,
}

impl Format {
    pub const ALL: [Format; 2] = [Format::Sql, Format::Csv];

    pub fn label(self) -> &'static str {
        match self {
            Format::Sql => "SQL — záloha se strukturou i daty",
            Format::Csv => "CSV — jen data, pro Excel",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Format::Sql => "sql",
            Format::Csv => "csv",
        }
    }
}

pub struct Options {
    pub dest: PathBuf,
    pub format: Format,
    pub overwrite: bool,
    /// The program for SQL from the settings.
    pub program: Option<PathBuf>,
}

/// A name of a database or a table as a name of a file that any system can have.
fn file_name(name: &str) -> String {
    let mut output = String::new();
    for ch in name.chars() {
        if ch.is_control() || "<>:\"/\\|?*%".contains(ch) {
            output.push_str(&format!("%{:02X}", u32::from(ch)));
        } else {
            output.push(ch);
        }
    }
    let base = output.split('.').next().unwrap_or_default().trim_end().to_uppercase();
    let numbered = |prefix: &str| base.strip_prefix(prefix).is_some_and(|rest| rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit());
    let is_device = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT");
    if is_device || output.starts_with([' ', '.']) {
        output = format!("%{:02X}{}", output.as_bytes()[0], &output[1..]);
    }
    if output.ends_with([' ', '.']) {
        let last = output.pop().map_or(0, u32::from);
        output.push_str(&format!("%{last:02X}"));
    }
    output
}

/// After the name of a table chosen alone.
const TABLE_TRIGGERS: &str = ".triggery.sql";

/// Files of an earlier backup by its [`DATABASE`]. Other files in the directory are not ours.
/// When the list cannot be understood, it is not known what to replace.
pub fn listed(path: &Path) -> Result<Vec<String>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("seznam souborů dřívější zálohy {} nejde přečíst: {error}; zvolte jinou složku", path.to_string_lossy())),
    };
    let list = text.rsplit_once(FILES).and_then(|(_, list)| {
        let (list, end) = list.rsplit_once(FILES_END)?;
        let names: Vec<_> = list.lines().map(|line| line.strip_prefix(FILE)).collect();
        (end == format!("{}\n", names.len())).then_some(names)
    });
    let is_ours = |name: &&str| name.ends_with(".sql") && !name.contains(['/', '\\', ':']);
    let names = list.and_then(|lines| lines.into_iter().map(|name| name.filter(is_ours).map(str::to_owned)).collect::<Option<Vec<_>>>());
    names
        .filter(|names| names.iter().any(|name| name == DATABASE))
        .ok_or_else(|| format!("v {} chybí seznam souborů dřívější zálohy, nebo je poškozený; zvolte jinou složku", path.to_string_lossy()))
}

/// Whether the pattern of a grant, where `_` and `%` can be escaped, fits the name of a database.
fn is_like(name: &[u8], pattern: &[u8]) -> bool {
    match pattern {
        [] => name.is_empty(),
        [b'%', rest @ ..] => (0..=name.len()).any(|skipped| is_like(&name[skipped..], rest)),
        [b'\\', literal, rest @ ..] => name.first() == Some(literal) && is_like(&name[1..], rest),
        [b'_', rest @ ..] => !name.is_empty() && is_like(&name[1..], rest),
        [literal, rest @ ..] => name.first() == Some(literal) && is_like(&name[1..], rest),
    }
}

/// Whether the account has one of the rights to the whole database, by its `SHOW GRANTS`. What is
/// not understood is not a proof. With `literal` patterns, as with `partial_revokes` of MySQL,
/// `_`, `%` and also a backslash stand only for themselves.
fn is_granted(grants: &[String], literal: bool, database: &str, rights: &[&str], global: &[&str]) -> bool {
    let is_ours = |pattern: &str| match literal {
        true => pattern == database,
        false => is_like(database.as_bytes(), pattern.as_bytes()),
    };
    let has = |list: &str, more: &[&str]| {
        let mut list = list.split(',').map(|right| right.trim().to_uppercase());
        list.any(|right| right.starts_with("ALL PRIVILEGES") || rights.contains(&&*right) || more.contains(&&*right))
    };
    // Rights to everything and to databases with a name like this.
    let parse = |line: &str, verb: &str| {
        let (list, place) = line.strip_prefix(verb)?.split_once(" ON ")?;
        if place.starts_with("*.* ") {
            return Some((has(list, global), true));
        }
        let (pattern, _) = place.strip_prefix('`')?.split_once("`.* ")?;
        is_ours(&pattern.replace("``", "`")).then(|| (has(list, &[]), false))
    };
    // MySQL can take a right to one database from a global one.
    if grants.iter().filter_map(|line| parse(line, "REVOKE ")).any(|(has, _)| has) {
        return false;
    }
    let (everywhere, here): (Vec<_>, Vec<_>) = grants.iter().filter_map(|line| parse(line, "GRANT ")).partition(|(_, is_global)| *is_global);
    // The server uses only one of the patterns that fit, so each of them has to have the right.
    everywhere.iter().any(|(has, _)| *has) || !here.is_empty() && here.iter().all(|(has, _)| *has)
}

/// Names of files that do not collide even where the case of letters does not matter.
#[derive(Default)]
struct Names(Vec<String>);

impl Names {
    fn add(&mut self, name: &str, extension: &str) -> String {
        let name = file_name(name);
        let candidates = (1..).map(|number| if number == 1 { format!("{name}{extension}") } else { format!("{name}~{number}{extension}") });
        let free = candidates.into_iter().find(|candidate| !self.0.contains(&candidate.to_lowercase()));
        let free = free.expect("there is always another number");
        self.0.push(free.to_lowercase());
        free
    }
}

/// Whether there is a directory. A link to one elsewhere is an error: what is replaced and
/// deleted in it would not be in the chosen place.
fn is_directory(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(format!("{} není složka, nebo je to odkaz jinam", path.to_string_lossy())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("{}: {error}", path.to_string_lossy())),
    }
}

fn exists(path: &Path) -> String {
    format!("{} už existuje; zvolte jinou složku nebo přepsání", path.to_string_lossy())
}

/// Files are first written to a private directory next to their place, so that an interrupted
/// backup never looks like a whole one.
struct Staging {
    directory: PathBuf,
    /// Has files of the user that could not be returned to their place.
    keep: bool,
}

impl Staging {
    fn new(parent: &Path) -> io::Result<Staging> {
        let directory = parent.join(format!(".salamander-{}", crate::sodium::random_hex(6)));
        fs::create_dir(&directory)?;
        Ok(Staging { directory, keep: false })
    }

    /// Moves the files to `target` in place of older ones and of those that are `obsolete`:
    /// either all of them, or none, and then `target` is as it was.
    fn publish(mut self, names: &[String], obsolete: &[String], target: &Path, overwrite: bool) -> Result<(), String> {
        let old = self.directory.join("old");
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut step = |from: PathBuf, to: PathBuf| match fs::rename(&from, &to) {
            Ok(()) => {
                moved.push((from, to));
                Ok(())
            }
            Err(error) => Err(error),
        };
        let mut replace = || -> Result<(), String> {
            if !is_directory(target)? {
                fs::create_dir(target).map_err(|error| format!("{}: {error}", target.to_string_lossy()))?;
            }
            fs::create_dir(&old).map_err(|error| error.to_string())?;
            for name in obsolete.iter().chain(names) {
                let path = target.join(name);
                let failed = |error: io::Error| format!("{} nejde přepsat: {error}", path.to_string_lossy());
                match fs::symlink_metadata(&path) {
                    Ok(_) if !overwrite => return Err(exists(&path)),
                    Ok(metadata) if metadata.is_dir() => return Err(format!("{} je složka", path.to_string_lossy())),
                    Ok(_) => step(path.clone(), old.join(name)).map_err(failed)?,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(failed(error)),
                }
            }
            for name in names {
                let path = target.join(name);
                step(self.directory.join(name), path.clone()).map_err(|error| format!("{} nejde zapsat: {error}", path.to_string_lossy()))?;
            }
            Ok(())
        };
        let was_there = fs::symlink_metadata(target).is_ok();
        let result = replace();
        let Err(mut error) = result else { return Ok(()) };
        let mut returned = true;
        for (from, to) in moved.iter().rev() {
            returned &= fs::rename(to, from).is_ok();
        }
        if !returned {
            self.keep = true;
            error += &format!("; část původních souborů zůstala v {}", old.to_string_lossy());
        }
        if !was_there {
            // Only when it is empty.
            let _ = fs::remove_dir(target);
        }
        Err(error)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }
}

struct Job<'a> {
    connection: &'a Connection,
    options: &'a Options,
    program: Option<Program>,
    cancel: &'a AtomicBool,
    progress: &'a mut dyn FnMut(&Path),
}

/// Encodings all of whose bytes have a counterpart in Unicode, so that a backup in UTF-8 has
/// everything. Others have holes, e.g. five bytes of cp1250, and what is there becomes `?`.
const WHOLE_ENCODINGS: [&str; 19] = [
    "utf8mb4", "utf8mb3", "utf8", "ucs2", "utf16", "utf16le", "utf32", "latin1", "latin2", "latin5", "latin7", "cp850", "cp852", "cp866",
    "keybcs2", "koi8r", "koi8u", "macce", "macroman",
];

/// What the program for backups writes differently without saying a word.
struct Loss {
    column: String,
    /// The encoding of texts; `None` for FLOAT, of which servers show only six digits.
    encoding: Option<String>,
}

impl Loss {
    /// Is true for a value that is not whole in a backup.
    fn condition(&self) -> String {
        let column = quote(&self.column);
        match &self.encoding {
            Some(encoding) => {
                format!("CAST(CONVERT(CONVERT({column} USING utf8mb4) USING {encoding}) AS BINARY) <> CAST({column} AS BINARY)")
            }
            // Farther than half of the distance between two neighbouring numbers of the type.
            None => format!("{column} <> 0 AND ABS((CONCAT({column}) + 0e0) - ({column} + 0e0)) > POW(2, FLOOR(LOG2(ABS({column} + 0e0))) - 24)"),
        }
    }

    fn describe(&self, table: &str, values: &str) -> String {
        let column = &self.column;
        match &self.encoding {
            Some(encoding) => format!(
                "tabulka „{table}“, sloupec „{column}“: hodnot se znaky, které v kódování {encoding} nemají význam, je {values}. \
                 V záloze jsou místo nich otazníky"
            ),
            None => format!(
                "tabulka „{table}“, sloupec „{column}“: hodnot typu FLOAT s více než 6 platnými číslicemi je {values}. V záloze jsou \
                 zaokrouhlené, protože je tak server vypisuje; přesně se zálohují typy DOUBLE a DECIMAL"
            ),
        }
    }
}

/// Copies databases, or tables of one database, to a directory (blocking).
pub fn run(connection: &Connection, places: &[Place], options: &Options, cancel: &AtomicBool, progress: &mut dyn FnMut(&Path)) -> JobResult {
    let mut result = JobResult::default();
    let fail = |result: &mut JobResult, source: PathBuf, error: String| {
        log::log(&connection.label(), "ERROR", &format!("záloha {}: {error}", source.to_string_lossy()));
        result.errors.push(OpError { source, target: None, error });
    };
    let program = match options.format {
        Format::Csv => None,
        Format::Sql => match dump::find(options.program.as_deref(), connection.is_mariadb) {
            Ok(program) => Some(program),
            Err(error) => {
                fail(&mut result, "mariadb-dump".into(), error);
                return result;
            }
        },
    };
    if let Err(error) = fs::create_dir_all(&options.dest) {
        fail(&mut result, options.dest.clone(), error.to_string());
        return result;
    }
    let mut job = Job { connection, options, program, cancel, progress };

    let mut directories = Names::default();
    for place in places.iter().filter(|place| place.table.is_none()) {
        let Some(database) = &place.database else { continue };
        let directory = options.dest.join(directories.add(database, ""));
        let done = job.database(database, &directory, &mut result.errors);
        match done {
            _ if cancel.load(Ordering::Relaxed) => break,
            Ok(files) => result.done += files,
            Err(error) => fail(&mut result, database.into(), error),
        }
    }
    let tables: Vec<&Place> = places.iter().filter(|place| place.table.is_some()).collect();
    if let Some(database) = tables.first().and_then(|place| place.database.as_ref()) {
        let names: Vec<&str> = tables.iter().filter_map(|place| place.table.as_deref()).collect();
        match job.tables(database, &names, &mut result.errors) {
            _ if cancel.load(Ordering::Relaxed) => {}
            Ok(files) => result.done += files,
            Err(error) => fail(&mut result, database.into(), error),
        }
    }
    result.cancelled = cancel.load(Ordering::Relaxed);
    result
}

const CANCELLED: &str = "zrušeno";
const KEPT: &str = "novou zálohu se nepodařilo dokončit, takže dřívější záloha zůstala beze změny";

impl Job<'_> {
    fn check(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) { Err(CANCELLED.to_owned()) } else { Ok(()) }
    }

    fn objects(&self, database: &str) -> Result<Vec<Object>, String> {
        let objects = self.connection.browse(|session| objects(session, database))?;
        objects.ok_or_else(|| "databáze neexistuje".to_owned())
    }

    /// A whole database into its own directory.
    fn database(&mut self, database: &str, directory: &Path, errors: &mut Vec<OpError>) -> Result<u64, String> {
        if VIRTUAL.contains(&database.to_lowercase().as_str()) {
            return Err("tuto databázi si server vytváří sám, nezálohuje se".to_owned());
        }
        if is_directory(directory)? && !self.options.overwrite {
            return Err(exists(directory));
        }
        let objects = self.objects(database)?;
        let of = |view: bool| -> Vec<&str> {
            objects.iter().filter(|object| (object.kind == ObjectKind::View) == view).map(|object| object.name.as_str()).collect()
        };
        let (tables, views) = (of(false), of(true));
        let staging = self.staging()?;
        let mut names = Names([DATABASE, ROUTINES, VIEWS, TRIGGERS, EVENTS].map(str::to_owned).to_vec());
        let (mut files, mut obsolete) = (Vec::new(), Vec::new());
        if self.options.format == Format::Csv {
            self.export(database, &tables, &staging, &mut names, &mut files)?;
        } else {
            let earlier = if self.options.overwrite { listed(&directory.join(DATABASE))? } else { Vec::new() };
            self.check_rights(database, &earlier)?;
            self.check_letters(database, &[])?;
            let counts = self.counts(database)?;
            let mut statement = self.create_statement(database)?;
            for (what, _) in ["Procedury a funkce", "Triggery", "Události"].into_iter().zip(counts).filter(|(_, count)| *count == 0) {
                // The server does not tell that it hides something.
                statement += &format!("-- {what} v záloze nejsou: databáze žádné nemá, nebo je účet nesmí vidět.\n");
            }
            files.push(DATABASE.to_owned());
            if !tables.is_empty() {
                self.dump_tables(database, &[], &tables, &views, &staging, &mut names, &mut files)?;
                self.losses(database, &tables, errors)?;
            }
            // The definitions have line breaks of their own, so each kind is a separate file.
            // What cannot be read of them does not spoil the backup of the data.
            let everything: Vec<&str> = tables.iter().chain(&views).copied().collect();
            // A view that refers to something deleted would end the program.
            let (only_views, no_tables) = (["--force", "--skip-triggers"], ["--no-data", "--no-create-info"]);
            let parts: [(&str, u64, &[&str], &[&str]); 4] = [
                (ROUTINES, counts[0], &["--skip-triggers", "--routines"], &everything),
                (VIEWS, views.len() as u64, &only_views, &tables),
                (TRIGGERS, counts[1], &["--triggers"], &views),
                (EVENTS, counts[2], &["--skip-triggers", "--events"], &everything),
            ];
            for (file, count, options, ignored) in parts {
                if count == 0 {
                    continue;
                }
                let more: &[&str] = if file == VIEWS { &[] } else { &no_tables };
                let options = [options, more].concat();
                let request = Request { database, tables: &[], ignored, options: &options };
                let known = errors.len();
                self.dump_whole(&request, file, &staging, &mut files, errors)?;
                // Old definitions need not fit the new tables, so the earlier backup stays whole,
                // also when only some of the views could not be read.
                let is_there = |name: &str| fs::symlink_metadata(directory.join(name)).is_ok();
                if errors.len() > known && (is_there(file) || files.iter().any(|name| is_there(name))) {
                    return Err(KEPT.to_owned());
                }
            }
            // What the database does not have any more must not be restored with the rest.
            obsolete = earlier.into_iter().filter(|file| !files.contains(file)).collect();
            statement += FILES;
            for file in &files {
                statement += &format!("{FILE}{file}\n");
            }
            statement += &format!("{FILES_END}{}\n", files.len());
            fs::write(staging.directory.join(DATABASE), statement).map_err(|error| error.to_string())?;
        }
        self.publish(database, staging, &files, &obsolete, directory)
    }

    /// Chosen tables and views of one database right to the directory.
    fn tables(&mut self, database: &str, chosen: &[&str], errors: &mut Vec<OpError>) -> Result<u64, String> {
        let objects = self.objects(database)?;
        let is_view = |name: &str| objects.iter().any(|object| object.name == name && object.kind == ObjectKind::View);
        let (views, tables): (Vec<&str>, Vec<&str>) = chosen.iter().partition(|name| is_view(name));
        // The files are known from the beginning, so what is wrong with them is found out rather now
        // than after an hour of reading.
        let mut planned = Names::default();
        let exists_there = |file: &String| fs::symlink_metadata(self.options.dest.join(file)).is_ok();
        let is_csv = self.options.format == Format::Csv;
        let extension = format!(".{}", self.options.format.extension());
        let mut plan = |names: &[&str]| -> Vec<String> { names.iter().map(|name| planned.add(name, &extension)).collect() };
        let (mut expected, view_files) = if is_csv { (plan(chosen), Vec::new()) } else { (plan(&tables), plan(&views)) };
        expected.extend_from_slice(&view_files);
        let mut triggers = Vec::new();
        if !is_csv {
            self.check_letters(database, chosen)?;
            let with_triggers = self.with_triggers(database)?;
            for table in &tables {
                let file = planned.add(table, TABLE_TRIGGERS);
                if with_triggers.iter().any(|name| name == table) {
                    expected.push(file.clone());
                    triggers.push((*table, file));
                } else if exists_there(&file) {
                    // Whose the file is, cannot be told for sure.
                    return Err(format!(
                        "ve složce je {file}, což mohou být triggery tabulky „{table}“ z dřívější zálohy; teď je tabulka nemá, \
                         nebo je účet nevidí, takže by k nové záloze nepatřily; zvolte jinou složku"
                    ));
                }
            }
        }
        let earlier = expected.iter().find(|file| exists_there(file));
        if let Some(file) = earlier.filter(|_| !self.options.overwrite) {
            return Err(exists(&self.options.dest.join(file)));
        }

        let staging = self.staging()?;
        let (mut names, mut files) = (Names::default(), Vec::new());
        if is_csv {
            self.export(database, chosen, &staging, &mut names, &mut files)?;
        } else {
            if !tables.is_empty() {
                self.dump_tables(database, &tables, &tables, &[], &staging, &mut names, &mut files)?;
                self.losses(database, &tables, errors)?;
            }
            for (view, file) in views.iter().zip(&view_files) {
                let request = Request { database, tables: &[view], ignored: &[], options: &["--skip-triggers"] };
                self.dump_whole(&request, file, &staging, &mut files, errors)?;
            }
            for (table, file) in &triggers {
                let options = ["--triggers", "--no-data", "--no-create-info"];
                let request = Request { database, tables: &[table], ignored: &[], options: &options };
                self.dump_whole(&request, file, &staging, &mut files, errors)?;
            }
        }
        // Files from different moments need not fit together.
        if earlier.is_some() && files.len() != expected.len() {
            return Err(KEPT.to_owned());
        }
        self.publish(database, staging, &files, &[], &self.options.dest)
    }

    fn staging(&self) -> Result<Staging, String> {
        Staging::new(&self.options.dest).map_err(|error| format!("do složky nejde zapisovat: {error}"))
    }

    fn publish(&self, database: &str, staging: Staging, files: &[String], obsolete: &[String], target: &Path) -> Result<u64, String> {
        // The last moment when nothing has changed yet.
        self.check()?;
        staging.publish(files, obsolete, target, self.options.overwrite)?;
        log::log(&self.connection.label(), "BACKUP", &format!("{database} -> {} ({} souborů)", target.to_string_lossy(), files.len()));
        Ok(files.len() as u64)
    }

    fn create_statement(&self, database: &str) -> Result<String, String> {
        let statement = format!("SHOW CREATE DATABASE IF NOT EXISTS {}", quote(database));
        let row = self.connection.browse(|session| rows(session, &statement))?.pop().unwrap_or_default();
        let create = row.into_iter().nth(1).flatten().ok_or("server neprozradil nastavení databáze")?;
        Ok(format!(
            "-- Záloha databáze {}, Salamander RS\n\
             -- Obnova: F5 z této složky do panelu s databázovým serverem. Ručně: tento soubor,\n\
             -- potom soubory tabulek a nakonec soubory _1 až _4 podle čísel,\n\
             -- např. mariadb --comments --default-character-set=utf8mb4 -u uživatel -p databáze < tabulka.sql\n\
             -- (bez --comments by z procedur a triggerů zmizely komentáře).\n\
             -- Každý soubor nahradí stejnojmenné tabulky v databázi, do které se obnovuje.\n\
             {create};\nUSE {};\n",
            crate::remote::path_text(Path::new(&database.replace(char::is_control, " "))),
            quote(database)
        ))
    }

    /// The server is silent about what the account must not see, and it would look like deleted.
    /// So an earlier backup that has such things is replaced only when the account sees all.
    fn check_rights(&self, database: &str, earlier: &[String]) -> Result<(), String> {
        if earlier.is_empty() {
            return Ok(());
        }
        let grants: Vec<String> = self.connection.browse(|session| rows(session, "SHOW GRANTS"))?.into_iter().flatten().flatten().collect();
        let modes = self.connection.browse(|session| rows(session, "SHOW GLOBAL VARIABLES LIKE 'partial_revokes'"))?;
        let literal = modes.first().and_then(|row| row.get(1)?.as_deref()).is_some_and(|value| value.eq_ignore_ascii_case("on"));
        let special = [ROUTINES, TRIGGERS, EVENTS];
        let has = |file: &str| earlier.iter().any(|name| name == file);
        let has_data = earlier.iter().any(|name| !special.contains(&name.as_str()) && name != DATABASE);
        let routines = ["EXECUTE", "ALTER ROUTINE", "CREATE ROUTINE"];
        for (is_there, what, rights, global) in [
            (has_data, "tabulky", &["SELECT"][..], &[][..]),
            (has(ROUTINES), "procedury a funkce", &routines, &["SELECT", "SHOW_ROUTINE", "SHOW CREATE ROUTINE"]),
            (has(TRIGGERS), "triggery", &["TRIGGER"], &[]),
            (has(EVENTS), "události", &["EVENT"], &[]),
        ] {
            if is_there && !is_granted(&grants, literal, database, rights, global) {
                return Err(format!(
                    "dřívější záloha má {what}, ale tento účet je nemusí vidět všechny (chybí mu právo {} k celé databázi), \
                     takže by z ní mohly zmizet; zvolte jinou složku nebo jiný účet",
                    rights[0]
                ));
            }
        }
        Ok(())
    }

    /// Numbers of routines, triggers and events.
    fn counts(&self, database: &str) -> Result<[u64; 3], String> {
        let count = |table: &str, column: &str| {
            let statement = format!("SELECT COUNT(*) FROM information_schema.{table} WHERE {}", super::matches(column, database));
            let row = self.connection.browse(|session| rows(session, &statement))?.pop().unwrap_or_default();
            Ok::<_, String>(row.into_iter().flatten().next().and_then(|text| text.parse().ok()).unwrap_or(0))
        };
        Ok([count("ROUTINES", "ROUTINE_SCHEMA")?, count("TRIGGERS", "TRIGGER_SCHEMA")?, count("EVENTS", "EVENT_SCHEMA")?])
    }

    fn with_triggers(&self, database: &str) -> Result<Vec<String>, String> {
        let condition = super::matches("TRIGGER_SCHEMA", database);
        let statement = format!("SELECT DISTINCT EVENT_OBJECT_TABLE FROM information_schema.TRIGGERS WHERE {condition}");
        Ok(self.connection.browse(|session| rows(session, &statement))?.into_iter().flatten().flatten().collect())
    }

    /// All tables in one run, so that they are from the same moment.
    #[allow(clippy::too_many_arguments)]
    fn dump_tables(
        &mut self,
        database: &str,
        chosen: &[&str],
        tables: &[&str],
        ignored: &[&str],
        staging: &Staging,
        names: &mut Names,
        files: &mut Vec<String>,
    ) -> Result<(), String> {
        self.check()?;
        let named: Vec<String> = tables.iter().map(|table| names.add(table, ".sql")).collect();
        let targets: Vec<(&str, PathBuf)> = tables.iter().copied().zip(named.iter().map(|name| staging.directory.join(name))).collect();
        let request = Request { database, tables: chosen, ignored, options: &["--skip-triggers"] };
        let program = self.program.as_ref().ok_or(dump::NOT_FOUND)?;
        let progress = &mut self.progress;
        (progress)(Path::new(database));
        dump::run(program, self.connection, &request, self.cancel, |input| {
            dump::split(input, &targets, &mut |table, size| (progress)(&progress_text(database, table, size)))
        })
        .map_err(|failure| failure.message)?;
        files.extend(named);
        Ok(())
    }

    /// The programs for backups ask for UTF-8 only when they connect. They read data right even
    /// when the server has not listened, but they would garble names in their statements.
    /// Without `chosen` tables it is about the whole database.
    fn check_letters(&mut self, database: &str, chosen: &[&str]) -> Result<(), String> {
        let Some(encoding) = self.connection.imposed_encoding()? else { return Ok(()) };
        let here = |column: &str| super::matches(column, database);
        let mut statement = format!("SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS WHERE {}", here("TABLE_SCHEMA"));
        if chosen.is_empty() {
            for (table, schema, name) in
                [("ROUTINES", "ROUTINE_SCHEMA", "ROUTINE_NAME"), ("TRIGGERS", "TRIGGER_SCHEMA", "TRIGGER_NAME"), ("EVENTS", "EVENT_SCHEMA", "EVENT_NAME")]
            {
                statement += &format!(" UNION ALL SELECT '', {name} FROM information_schema.{table} WHERE {}", here(schema));
            }
        }
        let found = self.connection.browse(|session| rows(session, &statement))?;
        let names = found.iter().filter(|row| chosen.is_empty() || row[0].as_deref().is_some_and(|table| chosen.contains(&table)));
        let name = std::iter::once(database).chain(names.flatten().flatten().map(String::as_str)).find(|name| !name.is_ascii());
        let Some(name) = name else { return Ok(()) };
        Err(format!(
            "server vnucuje tomuto účtu kódování {encoding} (nastavením init_connect nebo skip-character-set-client-handshake) a program \
             pro zálohu by v něm poškodil jména s diakritikou, např. „{name}“. Zálohujte do CSV, nebo správce serveru požádejte, aby v tom \
             nastavení uvedl utf8mb4"
        ))
    }

    /// Finds values that are not whole in the backup and tells about them. The rest is of use.
    fn losses(&mut self, database: &str, tables: &[&str], errors: &mut Vec<OpError>) -> Result<(), String> {
        let statement = format!(
            "SELECT TABLE_NAME, COLUMN_NAME, DATA_TYPE, CHARACTER_SET_NAME FROM information_schema.COLUMNS WHERE {} ORDER BY TABLE_NAME, ORDINAL_POSITION",
            super::matches("TABLE_SCHEMA", database)
        );
        let mut suspects: Vec<(String, Vec<Loss>)> = Vec::new();
        for row in self.connection.browse(|session| rows(session, &statement))? {
            let Ok([Some(table), Some(column), Some(kind), encoding]) = <[_; 4]>::try_from(row) else { continue };
            let encoding = encoding.filter(|name| !WHOLE_ENCODINGS.contains(&name.as_str()) && name.bytes().all(|byte| byte.is_ascii_alphanumeric()));
            if !tables.contains(&table.as_str()) || encoding.is_none() && !kind.eq_ignore_ascii_case("float") {
                continue;
            }
            let loss = Loss { column, encoding };
            match suspects.last_mut().filter(|(last, _)| *last == table) {
                Some((_, losses)) => losses.push(loss),
                None => suspects.push((table, vec![loss])),
            }
        }
        if suspects.is_empty() {
            return Ok(());
        }
        let mut session = self.connection.job_session()?;
        let number = session.connection_id();
        let (cancel, progress) = (self.cancel, &mut self.progress);
        let connection = self.connection;
        let stop = || cancel.load(Ordering::Relaxed);
        connection.stoppable(number, stop, || {
            for (table, losses) in suspects {
                if stop() {
                    break;
                }
                (progress)(Path::new(&format!("{database}.{table} — kontrola hodnot")));
                let sums: Vec<String> = losses.iter().map(|loss| format!("COALESCE(SUM({}), 0)", loss.condition())).collect();
                let statement = format!("SELECT {} FROM {}.{}", sums.join(", "), quote(database), quote(&table));
                let mut note = |error: String| {
                    let source = Path::new(database).join(&table);
                    log::log(&connection.label(), "WARNING", &format!("záloha {}: {error}", source.to_string_lossy()));
                    errors.push(OpError { source, target: None, error });
                };
                match rows(&mut session, &statement) {
                    Ok(found) => {
                        for (loss, count) in losses.iter().zip(found.into_iter().flatten()) {
                            if let Some(count) = count.filter(|count| count != "0") {
                                note(loss.describe(&table, &count));
                            }
                        }
                    }
                    Err(_) if stop() => break,
                    Err(error) => note(format!("nepodařilo se ověřit, že jsou v záloze všechny hodnoty přesně: {}", describe(&error))),
                }
            }
        });
        self.check()
    }

    /// Other parts of a backup. An error is only noted; the rest of the backup is of use.
    fn dump_whole(&mut self, request: &Request, file: &str, staging: &Staging, files: &mut Vec<String>, errors: &mut Vec<OpError>) -> Result<(), String> {
        self.check()?;
        (self.progress)(&Path::new(request.database).join(file));
        let program = self.program.as_ref().ok_or(dump::NOT_FOUND)?;
        let path = staging.directory.join(file);
        let result = dump::run(program, self.connection, request, self.cancel, |input| dump::write_whole(input, &path));
        self.check()?;
        match result {
            Ok(()) => files.push(file.to_owned()),
            Err(failure) => {
                // With --force the file has everything that could be read.
                if request.options.contains(&"--force") && failure.is_output_complete {
                    files.push(file.to_owned());
                }
                let error = failure.message;
                let source = Path::new(request.database).join(file);
                log::log(&self.connection.label(), "ERROR", &format!("záloha {}: {error}", source.to_string_lossy()));
                errors.push(OpError { source, target: None, error });
            }
        }
        Ok(())
    }

    fn export(&mut self, database: &str, tables: &[&str], staging: &Staging, names: &mut Names, files: &mut Vec<String>) -> Result<(), String> {
        let mut session = self.connection.job_session()?;
        csv::begin_snapshot(&mut session).map_err(|error| describe(&error))?;
        let number = session.connection_id();
        let stop = AtomicBool::new(false);
        let (cancel, progress) = (self.cancel, &mut self.progress);
        self.connection.stoppable(number, || cancel.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed), || {
            for table in tables {
                let file = names.add(table, &format!(".{}", Format::Csv.extension()));
                let mut write = || -> Result<(), csv::Failure> {
                    let mut output = BufWriter::new(fs::File::create_new(staging.directory.join(&file))?);
                    let report = &mut |size| (progress)(&progress_text(database, table, size));
                    csv::write(&mut session, (database, table), &mut output, &stop, report)?;
                    output.into_inner().map_err(|error| error.into_error())?.sync_all()?;
                    Ok(())
                };
                write().map_err(|failure| match failure {
                    csv::Failure::Server(error) => format!("{table}: {}", describe(&error)),
                    csv::Failure::Disk(error) => format!("{table}: {error}"),
                })?;
                files.push(file);
            }
            Ok(())
        })
    }
}

fn progress_text(database: &str, table: &str, size: u64) -> PathBuf {
    PathBuf::from(format!("{database}.{table} — {}", format_bytes(size)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staged(parent: &Path, names: &[&str]) -> Staging {
        let staging = Staging::new(parent).unwrap();
        for name in names {
            fs::write(staging.directory.join(name), format!("new {name}")).unwrap();
        }
        staging
    }

    fn contents(directory: &Path) -> Vec<(String, Vec<u8>)> {
        let entries = fs::read_dir(directory).unwrap().map(|entry| entry.unwrap());
        let mut found: Vec<_> = entries.map(|entry| (entry.file_name().into_string().unwrap(), fs::read(entry.path()).unwrap_or_default())).collect();
        found.sort();
        found
    }

    #[test]
    fn rights_to_the_whole_database() {
        let is_granted = |grants: &[&str], rights: &[&str], global: &[&str]| {
            is_granted(&grants.iter().map(|line| (*line).to_owned()).collect::<Vec<_>>(), false, "sal_firma", rights, global)
        };
        for grant in [
            "GRANT ALL PRIVILEGES ON *.* TO `a`@`%` WITH GRANT OPTION",
            "GRANT SELECT, TRIGGER ON *.* TO `a`@`%`",
            "GRANT SELECT, TRIGGER ON `sal\\_firma`.* TO `a`@`%`",
            "GRANT TRIGGER ON `sal%`.* TO `a`@`%`",
            "GRANT ALL PRIVILEGES ON `sal_firma`.* TO `a`@`%`",
        ] {
            assert!(is_granted(&["GRANT USAGE ON *.* TO `a`@`%`", grant], &["TRIGGER"], &[]), "{grant}");
            assert!(!is_granted(&[grant, "REVOKE TRIGGER ON `sal_firma`.* FROM `a`@`%`"], &["TRIGGER"], &[]));
        }
        for grant in [
            "GRANT USAGE ON *.* TO `a`@`%`",
            "GRANT SELECT, SHOW VIEW ON `sal_firma`.* TO `a`@`%`",
            "GRANT TRIGGER ON `sal_firma`.`t` TO `a`@`%`",
            "GRANT TRIGGER ON `sal\\_kopie`.* TO `a`@`%`",
            "GRANT TRIGGER ON `sal`.* TO `a`@`%`",
            "GRANT `TRIGGER`@`%` TO `a`@`%`",
        ] {
            assert!(!is_granted(&[grant], &["TRIGGER"], &["SELECT"]), "{grant}");
        }
        assert!(is_granted(&["GRANT SELECT ON *.* TO `a`@`%`"], &["EXECUTE"], &["SELECT"]));

        let trigger = |grants: [&str; 2], literal: bool, database: &str| super::is_granted(&grants.map(str::to_owned), literal, database, &["TRIGGER"], &[]);
        // `_` can be only itself.
        let grants = ["GRANT SELECT ON `sales1eu`.* TO `a`@`%`", "GRANT TRIGGER ON `sales_eu`.* TO `a`@`%`"];
        assert!(!trigger(grants, true, "sales1eu") && trigger(grants, true, "sales_eu"));
        assert!(!trigger(["GRANT USAGE ON *.* TO `a`@`%`", "GRANT TRIGGER ON `sales%`.* TO `a`@`%`"], true, "sales1eu"));
        let grants = ["GRANT USAGE ON *.* TO `a`@`%`", "GRANT TRIGGER ON `sales\\_eu`.* TO `a`@`%`"];
        assert!(!trigger(grants, true, "sales_eu") && trigger(grants, false, "sales_eu"));
        // Rights of two patterns do not add up.
        let grants = ["GRANT SELECT ON `d_`.* TO `a`@`%`", "GRANT TRIGGER ON `d%`.* TO `a`@`%`"];
        assert!(!trigger(grants, false, "db") && trigger(grants, false, "dbb"));
        assert!(trigger(["GRANT TRIGGER ON *.* TO `a`@`%`", "GRANT SELECT ON `d%`.* TO `a`@`%`"], false, "db"));
    }

    #[test]
    fn list_of_an_earlier_backup() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(DATABASE);
        assert_eq!(listed(&path), Ok(Vec::new()));
        let list = |names: &[&str]| -> String {
            let lines: String = names.iter().map(|name| format!("{FILE}{name}\n")).collect();
            format!("CREATE;\n{FILES}{lines}{FILES_END}{}\n", names.len())
        };
        let whole = list(&[DATABASE, "a.sql", TRIGGERS]);
        fs::write(&path, &whole).unwrap();
        assert_eq!(listed(&path).unwrap(), [DATABASE, "a.sql", TRIGGERS]);
        // Wherever it is cut, also after a whole line.
        for end in (0..whole.len()).filter(|end| whole.is_char_boundary(*end)) {
            fs::write(&path, &whole[..end]).unwrap();
            assert!(listed(&path).unwrap_err().contains("poškozený"), "{}", &whole[..end]);
        }
        let missing = whole.replace(&format!("{FILE}a.sql\n"), "");
        for broken in [missing, list(&[DATABASE, "../b.sql"]), list(&["a.sql"]), list(&[]), format!("{whole}DROP;\n"), whole.replace(FILES_END, &format!("DROP;\n{FILES_END}"))] {
            fs::write(&path, &broken).unwrap();
            assert!(listed(&path).unwrap_err().contains("poškozený"), "{broken}");
        }
        fs::write(&path, b"\xff").unwrap();
        assert!(listed(&path).unwrap_err().contains("nejde přečíst"));
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(listed(&path).is_err());
    }

    #[test]
    fn files_are_replaced_all_or_none() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("firma");
        let names = ["a", "b", "c"].map(str::to_owned);
        let gone = ["gone".to_owned(), "missing".to_owned()];
        fs::create_dir(&target).unwrap();
        for name in ["a", "b", "gone", "mine"] {
            fs::write(target.join(name), format!("old {name}")).unwrap();
        }
        let before = contents(&target);

        // The last file cannot be moved.
        assert!(staged(temp.path(), &["a", "b"]).publish(&names, &gone, &target, true).is_err());
        assert_eq!(contents(&target), before);
        // A directory in place of a file is not ours.
        fs::create_dir(target.join("c")).unwrap();
        assert!(staged(temp.path(), &["a", "b", "c"]).publish(&names, &gone, &target, true).unwrap_err().contains("složka"));
        fs::remove_dir(target.join("c")).unwrap();
        assert_eq!(contents(&target), before);
        assert!(staged(temp.path(), &["a", "b", "c"]).publish(&names, &gone, &target, false).is_err());
        assert_eq!(contents(&target), before);
        // A new directory does not stay after a failure.
        let new = temp.path().join("new");
        assert!(staged(temp.path(), &["a"]).publish(&names, &[], &new, false).is_err());
        assert!(!new.exists());

        staged(temp.path(), &["a", "b", "c"]).publish(&names, &gone, &target, true).unwrap();
        let expected = [("a", "new a"), ("b", "new b"), ("c", "new c"), ("mine", "old mine")];
        assert_eq!(contents(&target), expected.map(|(name, text)| (name.to_owned(), text.as_bytes().to_vec())));
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn links_to_directories_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let (elsewhere, link) = (temp.path().join("elsewhere"), temp.path().join("firma"));
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("a"), "old").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        assert!(is_directory(&link).is_err());
        assert!(staged(temp.path(), &["a"]).publish(&["a".to_owned()], &[], &link, true).is_err());
        assert_eq!(contents(&elsewhere), [("a".to_owned(), b"old".to_vec())]);
    }

    #[test]
    fn names_of_files_work_everywhere() {
        assert_eq!(file_name("zákazníci 2026"), "zákazníci 2026");
        assert_eq!(file_name("a/b\\c%?.x"), "a%2Fb%5Cc%25%3F.x");
        assert_eq!(file_name("aux"), "%61ux");
        assert_eq!(file_name("Com1.x"), "%43om1.x");
        assert_eq!(file_name("common"), "common");
        assert_eq!(file_name(".."), "%2E%2E");
        assert_eq!(file_name("x "), "x%20");
        let mut names = Names(vec![VIEWS.to_owned()]);
        assert_eq!(names.add("Log", ".sql"), "Log.sql");
        assert_eq!(names.add("log", ".sql"), "log~2.sql");
        assert_eq!(names.add("_2_pohledy", ".sql"), "_2_pohledy~2.sql");
    }
}
