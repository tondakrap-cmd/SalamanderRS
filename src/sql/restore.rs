//! F5 from a directory to a database server: what [`super::backup`] has made of a database becomes
//! a database again, there or on another server.

use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use mysql::prelude::Queryable;
use mysql::Error;

use super::backup::{listed, DATABASE, EVENTS, ROUTINES, TRIGGERS, VIEWS};
use super::conn::{describe, Connection};
use super::dump::{self, Program};
use super::{databases, quote};
use crate::archive::JobResult;
use crate::model::{format_bytes, OpError};
use crate::remote::log;

/// Nobody may replace accounts and what the server makes itself.
const SERVER_OWN: [&str; 4] = ["mysql", "information_schema", "performance_schema", "sys"];
/// In characters, for any server.
const MAX_NAME: usize = 64;
const DATABASE_EXISTS: u16 = 1007;

/// A backup of a whole database.
#[derive(Debug)]
pub struct Backup {
    directory: PathBuf,
    /// Its name at the time of the backup.
    pub database: String,
    /// What follows the name in the statement that creates it, e.g. the character set.
    settings: String,
    /// In the order in which they are to be restored.
    pub files: Vec<String>,
    pub size: u64,
}

/// The name of the database and what follows it in the statement that creates it.
fn definition(text: &str) -> Option<(String, String)> {
    let (_, statement) = text.split_once("\nCREATE DATABASE ")?;
    let (_, rest) = statement.split_once('`')?;
    let mut name = String::new();
    let mut chars = rest.char_indices().peekable();
    let end = loop {
        match chars.next()? {
            (_, '`') if chars.next_if(|(_, next)| *next == '`').is_some() => name.push('`'),
            (index, '`') => break index + 1,
            (_, other) => name.push(other),
        }
    };
    let (settings, _) = rest[end..].split_once(&format!(";\nUSE {};\n", quote(&name)))?;
    Some((name, settings.to_owned()))
}

/// Whether the file has its last line, i.e. nobody has cut it.
fn is_whole(path: &Path) -> std::io::Result<bool> {
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(1024)))?;
    let mut end = Vec::new();
    file.read_to_end(&mut end)?;
    Ok(end.windows(dump::END.len() + 1).any(|part| part[0] == b'\n' && &part[1..] == dump::END))
}

/// The file with a statement that the program for backups writes around routines, triggers and
/// events: `ALTER DATABASE` with the name of the original database. A database restored under
/// another name must not touch that one.
fn renamed(text: &[u8], original: &str, target: &str) -> Vec<u8> {
    let begin = format!("ALTER DATABASE {} CHARACTER SET ", quote(original)).into_bytes();
    let mut result = Vec::with_capacity(text.len());
    for line in text.split_inclusive(|byte| *byte == b'\n') {
        match line.strip_prefix(&begin[..]) {
            Some(rest) => {
                result.extend_from_slice(format!("ALTER DATABASE {} CHARACTER SET ", quote(target)).as_bytes());
                result.extend_from_slice(rest);
            }
            None => result.extend_from_slice(line),
        }
    }
    result
}

/// The name of the table from the beginning of its file, or names of all views from theirs.
fn names(directory: &Path, file: &str) -> std::io::Result<Vec<String>> {
    let is_views = file == VIEWS;
    let mut text = Vec::new();
    fs::File::open(directory.join(file))?.take(if is_views { u64::MAX } else { 16 * 1024 }).read_to_end(&mut text)?;
    let text = String::from_utf8_lossy(&text);
    let headings: &[&str] =
        if is_views { &["-- Final view structure for view "] } else { &["-- Table structure for table ", "-- Sequence structure for "] };
    let found = text.lines().filter_map(|line| headings.iter().find_map(|heading| line.strip_prefix(heading))).map(str::to_owned);
    // Data in the file of a table can look like another heading.
    Ok(found.take(if is_views { usize::MAX } else { 1 }).collect())
}

impl Backup {
    /// Reads what is in the directory, or next to its [`DATABASE`] (blocking).
    pub fn read(path: &Path) -> Result<Backup, String> {
        let is_list = path.file_name().is_some_and(|name| name == DATABASE);
        let directory = path.parent().filter(|_| is_list).unwrap_or(path).to_owned();
        let list = directory.join(DATABASE);
        let shown = directory.to_string_lossy().into_owned();
        let mut files = if directory.is_dir() { listed(&list)? } else { Vec::new() };
        if files.is_empty() {
            return Err(format!(
                "{shown} není záloha databáze do SQL. Vyberte složku, kterou vytvořila záloha celé databáze (je v ní soubor {DATABASE}). \
                 Zálohu jen vybraných tabulek nebo CSV takhle obnovit nejde."
            ));
        }
        let text = fs::read_to_string(&list).map_err(|error| format!("{}: {error}", list.to_string_lossy()))?;
        let (database, settings) = definition(&text).ok_or_else(|| format!("v {} chybí nastavení databáze, nebo je poškozené", list.to_string_lossy()))?;
        files.retain(|file| file != DATABASE);
        // The first thing to find out, not after an hour of restoring.
        let mut size = 0;
        for file in &files {
            let path = directory.join(file);
            let failed = |error: std::io::Error| format!("záloha {shown} není úplná, {file}: {error}");
            size += fs::metadata(&path).map_err(failed)?.len();
            if !is_whole(&path).map_err(failed)? {
                return Err(format!("záloha {shown} není úplná: soubor {file} nemá konec"));
            }
        }
        Ok(Backup { directory, database, settings, files, size })
    }
}

pub struct Item {
    pub backup: Backup,
    /// The name of the restored database.
    pub target: String,
    /// The user has agreed to replace what is in the existing database.
    pub overwrite: bool,
}

/// A name that a restored database can have.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("zadejte jméno databáze".to_owned());
    }
    if name.chars().count() > MAX_NAME || name.ends_with(' ') || name.contains(char::is_control) {
        return Err(format!("„{name}“ nemůže být jméno databáze"));
    }
    if SERVER_OWN.contains(&name.to_lowercase().as_str()) {
        return Err(format!("databázi „{name}“ používá server pro sebe, obnovit do ní nejde; zvolte jiné jméno"));
    }
    Ok(())
}

/// Which of the databases are on the server (blocking).
pub fn existing(connection: &Connection, names: &[String]) -> Result<Vec<String>, String> {
    let there = connection.browse(databases)?;
    let same_case = is_case_sensitive(connection)?;
    let is_there = |name: &String| there.iter().any(|other| other == name || !same_case && other.to_lowercase() == name.to_lowercase());
    Ok(names.iter().filter(|name| is_there(name)).cloned().collect())
}

/// Servers on Windows and macOS usually do not tell `Firma` from `firma`.
fn is_case_sensitive(connection: &Connection) -> Result<bool, String> {
    Ok(connection.browse(|session| session.query_first::<u64, _>("SELECT @@lower_case_table_names"))? == Some(0))
}

/// What the user can do about an error that says little.
fn hint(error: &str) -> &'static str {
    if error.contains("ERROR 1273 ") || error.contains("(chyba 1273)") {
        " — záloha je z jiného nebo novějšího serveru, než je tento, a ten její řazení textu nezná"
    } else if error.contains("ERROR 1227 ") {
        " — záloha uvádí vlastníka (DEFINER), kterého smí nastavit jen účet správce"
    } else if error.contains("ERROR 1419 ") {
        " — server vede binární log a triggery a funkce v něm smí založit jen účet správce, nebo každý, když správce zapne \
         log_bin_trust_function_creators"
    } else {
        ""
    }
}

struct Job<'a> {
    connection: &'a Connection,
    client: Program,
    cancel: &'a AtomicBool,
    progress: &'a mut dyn FnMut(&Path),
}

/// Restores backups (blocking). `configured` is the program for backups from the settings; the
/// one for restoring is usually next to it.
pub fn run(connection: &Connection, items: &[Item], configured: Option<&Path>, cancel: &AtomicBool, progress: &mut dyn FnMut(&Path)) -> JobResult {
    let mut result = JobResult::default();
    let fail = |errors: &mut Vec<OpError>, source: PathBuf, error: String| {
        log::log(&connection.label(), "ERROR", &format!("obnova {}: {error}", source.to_string_lossy()));
        errors.push(OpError { source, target: None, error });
    };
    let client = match dump::find_client(configured, connection.is_mariadb) {
        Ok(client) => client,
        Err(error) => {
            fail(&mut result.errors, "mariadb".into(), error);
            return result;
        }
    };
    let mut job = Job { connection, client, cancel, progress };
    for item in items {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut errors = Vec::new();
        match job.database(item, &mut errors) {
            Ok(files) => result.done += files,
            Err(error) => errors.push((item.backup.directory.clone(), error)),
        }
        for (source, error) in errors {
            fail(&mut result.errors, source, error);
        }
        connection.forget_totals(&item.target);
    }
    result.cancelled = cancel.load(Ordering::Relaxed);
    result
}

impl Job<'_> {
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// The number of restored files; what is missing in the database, goes to `errors`.
    fn database(&mut self, item: &Item, errors: &mut Vec<(PathBuf, String)>) -> Result<u64, String> {
        let (backup, target) = (&item.backup, item.target.as_str());
        check_name(target)?;
        self.check_names(backup)?;
        self.check_packets(backup)?;
        if self.is_cancelled() {
            return Ok(0);
        }
        if !item.overwrite {
            // The server itself refuses to create what is there, so nothing can get between
            // looking for the database and creating it.
            let statement = format!("CREATE DATABASE {}{}", quote(target), backup.settings);
            self.connection.writable_session()?.query_drop(statement).map_err(|error| match &error {
                Error::MySqlError(error) if error.code == DATABASE_EXISTS => format!(
                    "databáze „{target}“ na serveru už existuje a zůstala beze změny; zvolte jiné jméno, \
                     nebo přepsání povolte v Nástroje → Nastavení → Databáze"
                ),
                _ => {
                    let error = describe(&error);
                    format!("databázi „{target}“ nejde vytvořit: {error}{}", hint(&error))
                }
            })?;
        }
        log::log(&self.connection.label(), "RESTORE", &format!("{} -> {target}", backup.directory.to_string_lossy()));
        let encoding = self.encoding(target);
        let result = self.files(item, errors);
        // The files with routines change it for a while, and a failure in them leaves it so. In
        // a database that was there before, it is not what the backup should change at all.
        let is_back = encoding.and_then(|before| {
            // A new database is gone after a failure.
            if result.is_err() && !item.overwrite || self.is_cancelled() && !item.overwrite || self.encoding(target)? == before {
                return Ok(());
            }
            let (encoding, collation) = before;
            let statement = format!("ALTER DATABASE {} CHARACTER SET {encoding} COLLATE {collation}", quote(target));
            self.connection.writable_session()?.query_drop(statement).map_err(|error| describe(&error))
        });
        if let Err(error) = is_back {
            errors.push((backup.directory.clone(), format!("nepodařilo se ověřit výchozí kódování databáze „{target}“: {error}")));
        }
        result
    }

    /// The default encoding and collation of a database.
    fn encoding(&self, database: &str) -> Result<(String, String), String> {
        let statement = format!(
            "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME FROM information_schema.SCHEMATA WHERE {}",
            super::matches("SCHEMA_NAME", database)
        );
        self.connection.browse(|session| session.query_first(&statement))?.ok_or_else(|| "databáze na serveru není".to_owned())
    }

    fn files(&mut self, item: &Item, errors: &mut Vec<(PathBuf, String)>) -> Result<u64, String> {
        let (backup, target) = (&item.backup, item.target.as_str());
        let mut done = 0;
        for file in &backup.files {
            let restored = if self.is_cancelled() { Err(String::new()) } else { self.file(backup, file, target) };
            let error = match restored {
                Ok(difference) => {
                    done += 1;
                    if let Some(difference) = difference {
                        errors.push((backup.directory.join(file), difference));
                    }
                    continue;
                }
                Err(error) => error,
            };
            if self.is_cancelled() {
                return match self.withdraw(item) {
                    Some(rest) => Err(format!("obnova byla přerušena; {rest}")),
                    None => Ok(0),
                };
            }
            let error = format!("{error}{}", hint(&error));
            // Without them the data are still of use.
            if [ROUTINES, VIEWS, TRIGGERS, EVENTS].contains(&file.as_str()) {
                errors.push((backup.directory.join(file), format!("{error} (data jsou obnovená)")));
                continue;
            }
            let rest = self.withdraw(item).unwrap_or_else(|| format!("nedokončenou databázi „{target}“ program ze serveru zase odstranil"));
            return Err(format!("{file}: {error}; {rest}"));
        }
        Ok(done)
    }

    /// One of two tables or views whose names differ only in case would silently replace the other one.
    fn check_names(&self, backup: &Backup) -> Result<(), String> {
        if is_case_sensitive(self.connection)? {
            return Ok(());
        }
        let mut known = std::collections::HashMap::new();
        for file in &backup.files {
            for name in names(&backup.directory, file).map_err(|error| format!("{file}: {error}"))? {
                if let Some(other) = known.insert(name.to_lowercase(), name.clone()) {
                    return Err(format!(
                        "tabulky nebo pohledy {other} a {name} se liší jen velikostí písmen a tento server je nerozlišuje. Nic se nezměnilo"
                    ));
                }
            }
        }
        Ok(())
    }

    /// A row can be longer in a backup than the server accepts in one statement, even the server
    /// that the backup is from. Better to know it before anything begins.
    fn check_packets(&mut self, backup: &Backup) -> Result<(), String> {
        let limit = self.connection.browse(|session| session.query_first::<u64, _>("SELECT @@max_allowed_packet"))?.unwrap_or(u64::MAX);
        for file in &backup.files {
            let path = backup.directory.join(file);
            let failed = |error: std::io::Error| format!("{file}: {error}");
            if fs::metadata(&path).map_err(failed)?.len() < limit {
                continue;
            }
            (self.progress)(Path::new(&format!("Kontroluji {file}")));
            let longest = dump::longest_statement(&path, self.cancel).map_err(failed)?;
            if longest >= limit {
                return Err(format!(
                    "{file} obsahuje příkaz dlouhý {}, ale server přijme nejvýš {}. Nic se nezměnilo. Správce serveru \
                     to povolí příkazem: SET GLOBAL max_allowed_packet = {}; potom se připojte znovu",
                    format_bytes(longest),
                    format_bytes(limit),
                    // A multiple of 1024 is what the server takes; more than 1 GiB it does not.
                    (longest + 1).next_power_of_two().min(1 << 30)
                ));
            }
        }
        Ok(())
    }

    fn file(&mut self, backup: &Backup, file: &str, target: &str) -> Result<Option<String>, String> {
        let path = backup.directory.join(file);
        let input: std::io::Result<Box<dyn BufRead>> = if [ROUTINES, TRIGGERS, EVENTS].contains(&file) {
            fs::read(&path).map(|text| Box::new(Cursor::new(renamed(&text, &backup.database, target))) as _)
        } else {
            fs::File::open(&path).map(|file| Box::new(BufReader::with_capacity(256 * 1024, file)) as _)
        };
        let input = input.map_err(|error| error.to_string())?;
        let progress = &mut self.progress;
        dump::feed(&self.client, self.connection, target, input, self.cancel, &mut |size| {
            (progress)(Path::new(&format!("{target} ← {file} — {}", format_bytes(size))));
        })
    }

    /// After a failure: a database that this restoring has created is deleted, so that it does
    /// not look like a whole one. Returns what the user has to know when something stays.
    fn withdraw(&self, item: &Item) -> Option<String> {
        let target = &item.target;
        if item.overwrite {
            return Some(format!("databáze „{target}“ je teď obnovená jen zčásti, obnovte ji znovu"));
        }
        let delete = || {
            let mut session = self.connection.writable_session()?;
            session.query_drop(format!("DROP DATABASE {}", quote(target))).map_err(|error| describe(&error))
        };
        let error = delete().err()?;
        log::log(&self.connection.label(), "ERROR", &format!("odstranění nedokončené databáze {target}: {error}"));
        Some(format!("na serveru zůstala neúplná databáze „{target}“, kterou se nepodařilo odstranit: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definition_of_a_database() {
        let text = |name: &str, settings: &str| format!("-- Záloha\nCREATE DATABASE /*!32312 IF NOT EXISTS*/ {}{settings};\nUSE {};\n-- Soubory", quote(name), quote(name));
        for (name, settings) in [
            ("firma", " /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci */"),
            ("a`b", " /*!40100 DEFAULT CHARACTER SET utf8mb4 */ /*!80016 DEFAULT ENCRYPTION='N' */"),
            ("`", " COMMENT 'x;\ny'"),
            ("žlutá", ""),
        ] {
            assert_eq!(definition(&text(name, settings)), Some((name.to_owned(), settings.to_owned())));
        }
        for broken in ["", "\nCREATE DATABASE x", "\nCREATE DATABASE `x", "\nCREATE DATABASE `x`;\nUSE `y`;\n"] {
            assert_eq!(definition(broken), None, "{broken}");
        }
    }

    #[test]
    fn original_database_is_not_touched() {
        let text = b"ALTER DATABASE `a``b` CHARACTER SET latin2 COLLATE latin2_general_ci ;\nSELECT '\xe8 ALTER DATABASE `a``b` CHARACTER SET x';\nALTER DATABASE `c` CHARACTER SET x ;;\nend";
        let expected = b"ALTER DATABASE `n``w` CHARACTER SET latin2 COLLATE latin2_general_ci ;\nSELECT '\xe8 ALTER DATABASE `a``b` CHARACTER SET x';\nALTER DATABASE `c` CHARACTER SET x ;;\nend";
        assert_eq!(renamed(text, "a`b", "n`w"), expected);
    }

    #[test]
    fn names_of_restored_databases() {
        for name in ["firma", "a`b", "žlutá 2026", &"ž".repeat(64)] {
            assert!(check_name(name).is_ok(), "{name}");
        }
        for name in ["", "x ", "a\nb", "mysql", "MySQL", "sys", "information_schema", &"x".repeat(65)] {
            assert!(check_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn only_a_whole_backup_is_read() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("firma");
        assert!(Backup::read(&directory).unwrap_err().contains("není záloha"));
        fs::create_dir(&directory).unwrap();
        assert!(Backup::read(&directory).unwrap_err().contains("není záloha"));
        let list = directory.join(DATABASE);
        let text = format!("-- x\nCREATE DATABASE `f`;\nUSE `f`;\n-- Soubory zálohy:\n--   {DATABASE}\n--   a.sql\n-- Konec seznamu, souborů: 2\n");
        fs::write(&list, &text).unwrap();
        assert!(Backup::read(&directory).unwrap_err().contains("není úplná, a.sql"));
        let table = "INSERT;\n-- Dump completed on 2026\n";
        fs::write(directory.join("a.sql"), &table[..12]).unwrap();
        assert!(Backup::read(&directory).unwrap_err().contains("nemá konec"));
        fs::write(directory.join("a.sql"), "x".repeat(5000) + table).unwrap();
        for path in [&directory, &list] {
            let backup = Backup::read(path).unwrap();
            assert_eq!((backup.database.as_str(), &backup.files[..], &backup.directory), ("f", &["a.sql".to_owned()][..], &directory));
            assert_eq!(backup.size, 5000 + table.len() as u64);
        }
        fs::write(&list, text.replace("CREATE", "create")).unwrap();
        assert!(Backup::read(&directory).unwrap_err().contains("nastavení databáze"));
    }
}
