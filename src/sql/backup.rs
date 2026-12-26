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
const DATABASE: &str = "_0_databaze.sql";
const ROUTINES: &str = "_1_procedury.sql";
const VIEWS: &str = "_2_pohledy.sql";
const TRIGGERS: &str = "_3_triggery.sql";
const EVENTS: &str = "_4_udalosti.sql";
/// The list of all files at the end of [`DATABASE`].
const FILES: &str = "-- Soubory zálohy:\n";
const FILE: &str = "--   ";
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

/// Files of an earlier backup by its [`DATABASE`]. Other files in the directory are not ours.
fn listed(path: &Path) -> Vec<String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let Some((_, list)) = text.rsplit_once(FILES) else { return Vec::new() };
    let names = list.lines().map_while(|line| line.strip_prefix(FILE));
    names.filter(|name| name.ends_with(".sql") && !name.contains(['/', '\\', ':'])).map(str::to_owned).collect()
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

/// Files are first written to a private directory next to their place, so that an interrupted
/// backup never looks like a whole one.
struct Staging {
    directory: PathBuf,
}

impl Staging {
    fn new(parent: &Path) -> io::Result<Staging> {
        let directory = parent.join(format!(".salamander-{}", crate::sodium::random_hex(6)));
        fs::create_dir(&directory)?;
        Ok(Staging { directory })
    }

    fn publish(&self, names: &[String], target: &Path, overwrite: bool) -> Vec<OpError> {
        let mut errors = Vec::new();
        for name in names {
            let path = target.join(name);
            let result = match overwrite || fs::symlink_metadata(&path).is_err() {
                true => fs::rename(self.directory.join(name), &path),
                false => Err(io::Error::from(io::ErrorKind::AlreadyExists)),
            };
            if let Err(error) = result {
                errors.push(OpError { source: path, target: None, error: error.to_string() });
            }
        }
        errors
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

struct Job<'a> {
    connection: &'a Connection,
    options: &'a Options,
    program: Option<Program>,
    cancel: &'a AtomicBool,
    progress: &'a mut dyn FnMut(&Path),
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
        if !self.options.overwrite && fs::symlink_metadata(directory).is_ok() {
            return Err(format!("{} už existuje; zvolte jinou složku nebo přepsání", directory.to_string_lossy()));
        }
        let objects = self.objects(database)?;
        let of = |view: bool| -> Vec<&str> {
            objects.iter().filter(|object| (object.kind == ObjectKind::View) == view).map(|object| object.name.as_str()).collect()
        };
        let (tables, views) = (of(false), of(true));
        let staging = self.staging()?;
        let mut names = Names([DATABASE, ROUTINES, VIEWS, TRIGGERS, EVENTS].map(str::to_owned).to_vec());
        let mut files = Vec::new();
        if self.options.format == Format::Csv {
            self.export(database, &tables, &staging, &mut names, &mut files)?;
        } else {
            let counts = self.counts(database)?;
            let mut statement = self.create_statement(database)?;
            if counts[0] == 0 {
                // The server does not tell that it hides something.
                statement += "-- Procedury a funkce v záloze nejsou: databáze žádné nemá, nebo je účet nesmí vidět.\n";
            }
            files.push(DATABASE.to_owned());
            if !tables.is_empty() {
                self.dump_tables(database, &[], &tables, &views, &staging, &mut names, &mut files)?;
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
                self.dump_whole(&request, file, &staging, &mut files, errors)?;
            }
            statement += FILES;
            for file in &files {
                statement += &format!("{FILE}{file}\n");
            }
            fs::write(staging.directory.join(DATABASE), statement).map_err(|error| error.to_string())?;
            // What the database does not have any more must not be restored with the rest.
            if self.options.overwrite {
                for file in listed(&directory.join(DATABASE)).into_iter().filter(|file| !files.contains(file)) {
                    match fs::remove_file(directory.join(&file)) {
                        Err(error) if error.kind() != io::ErrorKind::NotFound => {
                            errors.push(OpError { source: directory.join(&file), target: None, error: format!("zastaralý soubor zálohy nejde smazat: {error}") });
                        }
                        _ => {}
                    }
                }
            }
        }
        self.check()?;
        fs::create_dir_all(directory).map_err(|error| error.to_string())?;
        self.publish(database, staging, files, directory, errors)
    }

    /// Chosen tables and views of one database right to the directory.
    fn tables(&mut self, database: &str, chosen: &[&str], errors: &mut Vec<OpError>) -> Result<u64, String> {
        let objects = self.objects(database)?;
        let is_view = |name: &str| objects.iter().any(|object| object.name == name && object.kind == ObjectKind::View);
        let (views, tables): (Vec<&str>, Vec<&str>) = chosen.iter().partition(|name| is_view(name));
        let staging = self.staging()?;
        let (mut names, mut files) = (Names::default(), Vec::new());
        if self.options.format == Format::Csv {
            self.export(database, chosen, &staging, &mut names, &mut files)?;
        } else {
            if !tables.is_empty() {
                self.dump_tables(database, &tables, &tables, &[], &staging, &mut names, &mut files)?;
            }
            for view in views {
                let file = names.add(view, ".sql");
                let request = Request { database, tables: &[view], ignored: &[], options: &["--skip-triggers"] };
                self.dump_whole(&request, &file, &staging, &mut files, errors)?;
            }
            for table in self.with_triggers(database)?.iter().filter(|table| tables.contains(&table.as_str())) {
                let file = names.add(table, ".triggery.sql");
                let options = ["--triggers", "--no-data", "--no-create-info"];
                let request = Request { database, tables: &[table], ignored: &[], options: &options };
                self.dump_whole(&request, &file, &staging, &mut files, errors)?;
            }
        }
        self.check()?;
        let target = self.options.dest.clone();
        self.publish(database, staging, files, &target, errors)
    }

    fn staging(&self) -> Result<Staging, String> {
        Staging::new(&self.options.dest).map_err(|error| format!("do složky nejde zapisovat: {error}"))
    }

    fn publish(&self, database: &str, staging: Staging, files: Vec<String>, target: &Path, errors: &mut Vec<OpError>) -> Result<u64, String> {
        let failed = staging.publish(&files, target, self.options.overwrite);
        let done = (files.len() - failed.len()) as u64;
        errors.extend(failed);
        log::log(&self.connection.label(), "BACKUP", &format!("{database} -> {} ({done} souborů)", target.to_string_lossy()));
        Ok(done)
    }

    fn create_statement(&self, database: &str) -> Result<String, String> {
        let statement = format!("SHOW CREATE DATABASE IF NOT EXISTS {}", quote(database));
        let row = self.connection.browse(|session| rows(session, &statement))?.pop().unwrap_or_default();
        let create = row.into_iter().nth(1).flatten().ok_or("server neprozradil nastavení databáze")?;
        Ok(format!(
            "-- Záloha databáze {}, Salamander RS\n\
             -- Obnova: tento soubor, potom soubory tabulek a nakonec soubory _1 až _4 podle čísel.\n\
             -- Např. mariadb --comments --default-character-set=utf8mb4 -u uživatel -p databáze < tabulka.sql\n\
             -- (bez --comments by z procedur a triggerů zmizely komentáře).\n\
             -- Každý soubor nahradí stejnojmenné tabulky v databázi, do které se obnovuje.\n\
             {create};\nUSE {};\n",
            crate::remote::path_text(Path::new(&database.replace(char::is_control, " "))),
            quote(database)
        ))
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
        dump::run(program, self.connection, &staging.directory, &request, self.cancel, |input| {
            dump::split(input, &targets, &mut |table, size| (progress)(&progress_text(database, table, size)))
        })?;
        files.extend(named);
        Ok(())
    }

    /// Other parts of a backup. An error is only noted; the rest of the backup is of use.
    fn dump_whole(&mut self, request: &Request, file: &str, staging: &Staging, files: &mut Vec<String>, errors: &mut Vec<OpError>) -> Result<(), String> {
        self.check()?;
        (self.progress)(&Path::new(request.database).join(file));
        let program = self.program.as_ref().ok_or(dump::NOT_FOUND)?;
        let path = staging.directory.join(file);
        let result = dump::run(program, self.connection, &staging.directory, request, self.cancel, |input| dump::write_whole(input, &path));
        self.check()?;
        match result {
            Ok(()) => files.push(file.to_owned()),
            Err(error) => {
                // With --force the file has everything that could be read.
                if request.options.contains(&"--force") && path.is_file() {
                    files.push(file.to_owned());
                }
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
