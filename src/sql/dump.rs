//! Backups made by the official `mariadb-dump` or `mysqldump`: finding the program, running it
//! and dividing its output into files.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use super::conn::{Connection, Encryption};

/// Names of the program, the preferred one first.
const NAMES: [&str; 2] = ["mariadb-dump", "mysqldump"];
pub const NOT_FOUND: &str = "Zálohu do SQL dělá program mariadb-dump (nebo mysqldump) a ten na počítači není. \
     Nainstalujte klientské programy MariaDB, nebo cestu k němu zadejte v Nástroje → Nastavení → Databáze. \
     Export do CSV funguje i bez něj.";
/// Longer lines are passed on in parts; every heading is shorter.
const LINE_PART: u64 = 64 * 1024;

pub struct Program {
    pub path: PathBuf,
    /// It has other options than the one of MySQL.
    is_mariadb: bool,
}

fn silent(path: &Path) -> Command {
    let mut command = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    command.stdin(Stdio::null());
    command
}

fn examine(path: PathBuf) -> Option<Program> {
    let output = silent(&path).arg("--version").output().ok().filter(|output| output.status.success())?;
    let is_mariadb = String::from_utf8_lossy(&output.stdout).contains("MariaDB");
    Some(Program { path, is_mariadb })
}

/// Directories where installers put the program without adding it to PATH.
#[cfg(windows)]
fn usual_directories() -> Vec<PathBuf> {
    let subdirectories = |dir: PathBuf, prefix: &str| -> Vec<PathBuf> {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        let named = entries.filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix));
        let mut found: Vec<PathBuf> = named.map(|entry| entry.path()).collect();
        // The newest version first.
        found.sort_by_key(|path| std::cmp::Reverse(crate::names::sort_key(&path.to_string_lossy())));
        found
    };
    let mut found = Vec::new();
    for variable in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        let Some(programs) = std::env::var_os(variable).map(PathBuf::from) else { continue };
        found.extend(subdirectories(programs.clone(), "MariaDB").into_iter().map(|dir| dir.join("bin")));
        found.extend(subdirectories(programs.join("MySQL"), "MySQL Server").into_iter().map(|dir| dir.join("bin")));
        found.extend(subdirectories(programs.join("MySQL"), "MySQL Workbench"));
    }
    found.push(PathBuf::from("C:\\xampp\\mysql\\bin"));
    found
}

#[cfg(not(windows))]
fn usual_directories() -> Vec<PathBuf> {
    vec!["/usr/local/bin".into(), "/usr/bin".into()]
}

/// The program from the settings, or else one that best fits the server. A wrong path in the
/// settings is an error, not a reason to use something else.
pub fn find(configured: Option<&Path>, is_mariadb: bool) -> Result<Program, String> {
    if let Some(path) = configured {
        let wrong = || format!("Program pro zálohu z nastavení nejde spustit: {}", path.to_string_lossy());
        return examine(path.to_path_buf()).ok_or_else(wrong);
    }
    let search = std::env::var_os("PATH").unwrap_or_default();
    // An empty item of PATH is the current directory, where anything can be.
    let directories = std::env::split_paths(&search).filter(|dir| dir.is_absolute()).chain(usual_directories());
    let candidates = directories.flat_map(|dir| NAMES.map(|name| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))));
    let mut other = None;
    let mut seen = Vec::new();
    for path in candidates.filter(|path| path.is_file()) {
        if seen.contains(&path) {
            continue;
        }
        seen.push(path.clone());
        match examine(path) {
            Some(program) if program.is_mariadb == is_mariadb => return Ok(program),
            Some(program) => other = other.or(Some(program)),
            None => {}
        }
    }
    other.ok_or_else(|| NOT_FOUND.to_owned())
}

/// A value in the file with options.
fn option(name: &str, value: &str) -> Result<String, String> {
    if value.contains(char::is_control) {
        return Err(format!("„{}“ obsahuje znaky, které záloha nepodporuje", value.escape_debug()));
    }
    Ok(format!("{name}=\"{}\"\n", value.replace('\\', "\\\\").replace('"', "\\\"")))
}

/// What is to be dumped, in one run of the program.
pub struct Request<'a> {
    pub database: &'a str,
    /// Everything but `ignored` when empty.
    pub tables: &'a [&'a str],
    pub ignored: &'a [&'a str],
    pub options: &'a [&'a str],
}

/// Runs the program. Its output goes to `sink`; a failure of the sink ends the program. The
/// error is what the program has written, also when it has finished with `--force`.
pub fn run(
    program: &Program,
    connection: &Connection,
    directory: &Path,
    request: &Request,
    cancel: &AtomicBool,
    sink: impl FnOnce(&mut dyn BufRead) -> io::Result<()>,
) -> Result<(), String> {
    let server = &connection.server;
    let password = std::str::from_utf8(connection.password().as_bytes()).unwrap_or_default();
    // In a file, the names of tables neither make the command too long nor lose their accents
    // on Windows.
    let mut file = "[client]\n".to_owned();
    file += &option("host", &server.host)?;
    file += &format!("port={}\nprotocol=tcp\n", server.port);
    file += &option("user", &server.user)?;
    let authority = server.identity.as_ref().map(|path| path.to_string_lossy().into_owned());
    if let (Encryption::Verified, Some(path)) = (connection.encryption, authority) {
        file += &option("ssl-ca", &path)?;
    }
    file += match (program.is_mariadb, connection.encryption) {
        (true, Encryption::None) => "skip-ssl\n",
        (true, Encryption::Unverified) => "ssl\nskip-ssl-verify-server-cert\n",
        (true, Encryption::Verified) => "ssl\nssl-verify-server-cert\n",
        (false, Encryption::None) => "ssl-mode=DISABLED\nloose-get-server-public-key\n",
        (false, Encryption::Unverified) => "ssl-mode=REQUIRED\n",
        (false, Encryption::Verified) => "ssl-mode=VERIFY_IDENTITY\n",
    };
    // The environment of a process is a safer place, but not every program on Windows reads it
    // in UTF-8.
    let in_file = cfg!(windows) && !password.is_ascii();
    if in_file {
        file += &option("password", password)?;
    }
    file += "[mysqldump]\ndefault-character-set=utf8mb4\nsingle-transaction\nquick\nhex-blob\nno-tablespaces\n";
    if !program.is_mariadb {
        // Only for MySQL 8 and only for replication.
        file += "loose-column-statistics=0\nloose-set-gtid-purged=OFF\n";
    }
    for table in request.ignored {
        file += &option("ignore-table", &format!("{}.{table}", request.database))?;
    }
    if request.database.contains(char::is_control) || request.tables.iter().any(|table| table.contains(char::is_control)) {
        return Err("jméno obsahuje znaky, které záloha nepodporuje".to_owned());
    }

    let options = directory.join("options.cnf");
    let cannot = |error: io::Error| format!("nelze zapsat {}: {error}", options.to_string_lossy());
    crate::stored::write(&options, &file).map_err(cannot)?;
    let mut argument = std::ffi::OsString::from("--defaults-file=");
    argument.push(&options);
    let mut command = silent(&program.path);
    command.arg(argument).args(request.options).arg("--").arg(request.database).args(request.tables);
    command.stdout(Stdio::piped()).stderr(Stdio::piped()).env_remove("MYSQL_PWD");
    if !in_file && !password.is_empty() {
        command.env("MYSQL_PWD", password);
    }
    let result = run_command(command, cancel, sink);
    let _ = fs::remove_file(&options);
    result
}

fn run_command(mut command: Command, cancel: &AtomicBool, sink: impl FnOnce(&mut dyn BufRead) -> io::Result<()>) -> Result<(), String> {
    let mut child = command.spawn().map_err(|error| format!("nelze spustit program pro zálohu: {error}"))?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let child = Mutex::new(child);
    let kill = || drop(child.lock().unwrap().kill());
    let done = AtomicBool::new(false);
    let (written, messages, status) = std::thread::scope(|scope| {
        let messages = scope.spawn(move || {
            let mut kept = Vec::new();
            let mut stderr = stderr.into_iter().collect::<Vec<_>>().pop();
            if let Some(stderr) = &mut stderr {
                let _ = stderr.take(16 * 1024).read_to_end(&mut kept);
                // The program must not wait for somebody to read the rest.
                let _ = io::copy(stderr, &mut io::sink());
            }
            String::from_utf8_lossy(&kept).into_owned()
        });
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    return kill();
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let written = stdout.map_or(Ok(()), |stdout| sink(&mut BufReader::with_capacity(256 * 1024, stdout)));
        if written.is_err() {
            kill();
        }
        // The end of the output comes before the end of the program, which the thread above may
        // still have to kill.
        let status = loop {
            let status = child.lock().unwrap().try_wait();
            match status {
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Ok(Some(status)) => break Ok(status),
                Err(error) => break Err(error),
            }
        };
        done.store(true, Ordering::Relaxed);
        (written, messages.join().unwrap_or_default(), status)
    });
    written.map_err(|error| format!("nelze zapsat zálohu: {error}"))?;
    let is_warning = |line: &&str| line.to_lowercase().contains("warning") || line.contains("-- Warning");
    let lines: Vec<&str> = messages.lines().map(str::trim).filter(|line| !line.is_empty() && !is_warning(line)).collect();
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) if lines.is_empty() => Err(format!("program pro zálohu skončil s chybou ({status})")),
        Ok(_) => Err(lines.join("\n")),
        Err(error) => Err(error.to_string()),
    }
}

/// Passes lines, or their parts when they are long, to `each` with whether a line begins there.
fn for_each_line(input: &mut dyn BufRead, mut each: impl FnMut(&[u8], bool) -> io::Result<()>) -> io::Result<()> {
    let mut line = Vec::new();
    let mut begins = true;
    loop {
        line.clear();
        if input.take(LINE_PART).read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        each(&line, begins)?;
        begins = line.ends_with(b"\n");
    }
}

/// The last line of a complete output.
fn is_end(line: &[u8]) -> bool {
    line.starts_with(b"-- Dump completed")
}

fn incomplete() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "výstup programu není celý")
}

/// Copies the whole output to one file.
pub fn write_whole(input: &mut dyn BufRead, path: &Path) -> io::Result<()> {
    let mut output = io::BufWriter::new(fs::File::create_new(path)?);
    let mut complete = false;
    for_each_line(input, |line, begins| {
        complete |= begins && is_end(line);
        output.write_all(line)
    })?;
    output.into_inner().map_err(|error| error.into_error())?.sync_all()?;
    if complete { Ok(()) } else { Err(incomplete()) }
}

/// The table whose part of the output begins with this line.
fn heading(line: &[u8]) -> Option<String> {
    let line = std::str::from_utf8(line).ok()?.trim_end_matches(['\n', '\r']);
    let name = line.strip_prefix("-- Table structure for table ").or_else(|| line.strip_prefix("-- Sequence structure for "))?;
    let name = name.strip_prefix('`')?.strip_suffix('`')?;
    Some(name.replace("``", "`"))
}

/// Divides the output into a file for each of `tables`, which are pairs of a name and a path.
/// What stands before the first table and after the last one sets up and restores the session,
/// so every file gets it. A line of the output cannot be mistaken for a heading: line breaks in
/// data are escaped, and the output must not contain views and routines.
pub fn split(input: &mut dyn BufRead, tables: &[(&str, PathBuf)], progress: &mut dyn FnMut(&str, u64)) -> io::Result<()> {
    /// Where the restoring of the session begins.
    const RESTORE: &[u8] = b"/*!40103 SET TIME_ZONE=@OLD_TIME_ZONE */;";
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let mut current: Option<(&str, io::BufWriter<fs::File>, u64)> = None;
    let mut found = Vec::new();
    // An empty line and a frame of a heading, which belong to what comes after them.
    let mut held = Vec::new();
    let (mut at_end, mut complete) = (false, false);
    let close = |current: &mut Option<(&str, io::BufWriter<fs::File>, u64)>| match current.take() {
        Some((_, output, _)) => output.into_inner().map_err(|error| error.into_error()).map(drop),
        None => Ok(()),
    };
    for_each_line(input, |line, begins| {
        if begins && !at_end {
            if matches!(line, b"\n" | b"--\n" | b"\r\n" | b"--\r\n") {
                held.extend_from_slice(line);
                return Ok(());
            }
            let table = heading(line).and_then(|name| tables.iter().find(|(table, _)| *table == name));
            if let Some((table, path)) = table.filter(|(table, _)| !found.contains(table)) {
                close(&mut current)?;
                let mut output = io::BufWriter::new(fs::File::create_new(path)?);
                output.write_all(&before)?;
                found.push(*table);
                current = Some((table, output, 0));
            } else if line.starts_with(RESTORE) {
                at_end = true;
            }
        }
        complete |= begins && at_end && is_end(line);
        let held = std::mem::take(&mut held);
        for part in [&held[..], line] {
            match &mut current {
                _ if at_end => after.extend_from_slice(part),
                None => before.extend_from_slice(part),
                Some((table, output, size)) => {
                    output.write_all(part)?;
                    *size += part.len() as u64;
                    progress(table, *size);
                }
            }
        }
        Ok(())
    })?;
    close(&mut current)?;
    if !complete {
        return Err(incomplete());
    }
    for (table, path) in tables {
        if !found.contains(table) {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("ve výstupu programu chybí tabulka „{table}“")));
        }
        let mut output = fs::OpenOptions::new().append(true).open(path)?;
        output.write_all(&after)?;
        output.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: &str = "-- MariaDB dump\n\nSET a;\n\n--\n-- Table structure for table `a``b`\n--\n\nCREATE 1;\n\
        INSERT INTO x VALUES ('-- Table structure for table `c`');\n\n--\n-- Table structure for table `c`\n--\n\n\
        -- Table structure for table `other`\nCREATE 2;\n/*!40103 SET TIME_ZONE=@OLD_TIME_ZONE */;\n\nRESTORE;\n\n-- Dump completed on 2026\n";

    #[test]
    fn output_is_divided_into_tables() {
        let temp = tempfile::tempdir().unwrap();
        let tables = [("a`b", temp.path().join("1")), ("c", temp.path().join("2"))];
        split(&mut OUTPUT.as_bytes(), &tables, &mut |_, _| {}).unwrap();
        let read = |name: &str| fs::read_to_string(temp.path().join(name)).unwrap();
        let end = "/*!40103 SET TIME_ZONE=@OLD_TIME_ZONE */;\n\nRESTORE;\n\n-- Dump completed on 2026\n";
        assert_eq!(
            read("1"),
            format!(
                "-- MariaDB dump\n\nSET a;\n\n--\n-- Table structure for table `a``b`\n--\n\nCREATE 1;\n\
                 INSERT INTO x VALUES ('-- Table structure for table `c`');\n{end}"
            )
        );
        assert!(read("2").contains("`other`\nCREATE 2;\n") && read("2").ends_with(end) && read("2").starts_with("-- MariaDB dump\n\nSET a;\n"));
    }

    #[test]
    fn incomplete_output_is_an_error() {
        for (output, name) in [(&OUTPUT[..OUTPUT.len() - 30], "c"), (OUTPUT, "missing")] {
            let temp = tempfile::tempdir().unwrap();
            let tables = [("a`b", temp.path().join("1")), (name, temp.path().join("2"))];
            assert!(split(&mut output.as_bytes(), &tables, &mut |_, _| {}).is_err());
            assert!(name == "missing" || write_whole(&mut output.as_bytes(), &temp.path().join("3")).is_err());
        }
    }

    #[test]
    fn long_lines_are_kept() {
        let temp = tempfile::tempdir().unwrap();
        let long = "x".repeat(200_000);
        let output = OUTPUT.replace("CREATE 1;", &long);
        let tables = [("a`b", temp.path().join("1")), ("c", temp.path().join("2"))];
        split(&mut output.as_bytes(), &tables, &mut |_, _| {}).unwrap();
        assert!(fs::read_to_string(temp.path().join("1")).unwrap().contains(&format!("\n{long}\nINSERT")));
    }

    #[test]
    fn options_cannot_be_broken() {
        assert_eq!(option("user", "a\\b\" #").unwrap(), "user=\"a\\\\b\\\" #\"\n");
        assert!(option("user", "a\nhost=evil").is_err());
    }
}
