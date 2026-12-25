//! A shared folder of Windows or a NAS (SMB 2 and 3) as a drive.

use std::collections::HashSet;
use std::fs::{self, File};
use std::future::Future;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, UNIX_EPOCH};

use smb2::client::Connection;
use smb2::{ClientConfig, DirectoryEntry, ErrorKind, FileIdentity, FileInfo, FileTimes, ListOptions, RenameOptions, SmbClient, Tree};

use super::servers::{Question, Server, ServerDrive, Servers};
use super::ssh::runtime;
use super::{NO_MODE, join, other, split, Control, Error, Item, ItemKind, Result, Service, CHANGED, RENAME_FAILED, VERSION_CHANGED};
use crate::remote::log::log;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// The server shows no sign of life for this long; a NAS may have to start its disks.
const SILENCE: Duration = Duration::from_secs(60);
/// How long a cancelled transfer may take to end in order, and how long cleaning up after it.
const ENDING: Duration = Duration::from_secs(5);
/// An idle connection is tried before it is used again: a telephone changes networks often.
const IDLE: Duration = Duration::from_secs(15);
const ATTEMPTS: usize = 3;
const PART: usize = 1024 * 1024;
const GUEST_REFUSED: &str = "Server nedovoluje přístup bez účtu; vyplňte uživatele.";
/// `STATUS_NOT_SAME_DEVICE`, which the library has no name for.
const NOT_SAME_DEVICE: u32 = 0xC000_00D4;
/// `STATUS_DIRECTORY_NOT_EMPTY`.
const NOT_EMPTY: u32 = 0xC000_0101;

#[derive(Default)]
struct Link {
    client: Option<(SmbClient, Arc<Tree>)>,
    used: Option<Instant>,
    /// What the user entered; kept only in memory for connecting again.
    password: Option<String>,
    closed: bool,
}

pub struct Remote {
    servers: Weak<Servers>,
    server: Server,
    link: Mutex<Link>,
}

type Answer<T> = std::result::Result<T, smb2::Error>;

/// Waits for `work`, after `cancel` only for `grace`.
fn wait<T>(cancel: &AtomicBool, grace: Duration, work: impl Future<Output = Answer<T>>) -> Answer<T> {
    let cancelled = async {
        while !cancel.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(grace).await;
    };
    runtime().block_on(async {
        tokio::select! {
            biased;
            result = work => result,
            () = cancelled => Err(smb2::Error::Cancelled),
        }
    })
}

fn is_connection(error: &smb2::Error) -> bool {
    matches!(error.kind(), ErrorKind::ConnectionLost | ErrorKind::TimedOut | ErrorKind::SessionExpired)
}

fn explain(error: &smb2::Error) -> Error {
    let message = match error.kind() {
        ErrorKind::Cancelled => return Error::Cancelled,
        ErrorKind::NotFound => "neexistuje",
        ErrorKind::AccessDenied => "přístup odepřen",
        ErrorKind::AlreadyExists => "cíl již existuje",
        ErrorKind::SharingViolation => "soubor používá jiný program",
        ErrorKind::DiskFull => "na disku serveru není místo",
        ErrorKind::InvalidName => "server takové jméno nedovoluje",
        ErrorKind::IsADirectory => "je to složka",
        ErrorKind::NotADirectory => "není to složka",
        ErrorKind::TimedOut => "server neodpovídá",
        ErrorKind::ConnectionLost => "spojení se serverem se přerušilo",
        ErrorKind::HostLookupFailed => "adresu serveru nelze najít",
        ErrorKind::DfsReferral | ErrorKind::DfsTargetNotAllowed | ErrorKind::DfsTargetUnreachable => {
            "složka je ve skutečnosti na jiném serveru; přidejte ho zvlášť"
        }
        _ if error.status().is_some_and(|status| status.0 == NOT_EMPTY) => "složka není prázdná, mohou v ní být skryté soubory nebo neplatné odkazy",
        _ => return Error::Other(error.to_string()),
    };
    Error::Other(message.to_owned())
}

/// A failure on this side, which leaves the connection as it is.
fn failure(message: &str) -> smb2::Error {
    smb2::Error::invalid_data(message)
}

fn local(error: std::io::Error) -> smb2::Error {
    failure(&error.to_string())
}

/// The library wants paths without the first slash.
fn inner(path: &str) -> &str {
    path.trim_start_matches('/')
}

fn seconds(time: smb2::pack::FileTime) -> Option<i64> {
    let time = time.to_system_time()?;
    time.duration_since(UNIX_EPOCH).ok().map(|time| time.as_secs() as i64).filter(|time| *time != 0)
}

fn kind(is_directory: bool, is_link: bool) -> ItemKind {
    match (is_directory, is_link) {
        (true, true) => ItemKind::DirectoryLink,
        (true, false) => ItemKind::Directory,
        (false, true) => ItemKind::Special,
        (false, false) => ItemKind::File,
    }
}

fn item(name: &str, info: &FileInfo) -> Item {
    let kind = kind(info.is_directory, info.is_link());
    Item { name: name.to_owned(), kind, size: if kind == ItemKind::File { info.size } else { 0 }, modified: seconds(info.modified), mode: None, link: None }
}

/// Neither can be a part of a path here.
fn is_safe_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

/// The number of the file behind `name` in a listing with `index_numbers`.
fn number(entries: &[DirectoryEntry], name: &str) -> Option<u64> {
    entries.iter().find(|entry| entry.name == name)?.index_number
}

/// The numbers of the directory `path` and of the one that is really above it.
async fn numbers(tree: &Tree, connection: &mut Connection, path: &str) -> Answer<(Option<u64>, Option<u64>)> {
    let options = ListOptions::new().index_numbers(true);
    let mut reader = tree.open_directory_reader_with(connection.clone(), path, options).await?;
    // Both `.` and `..` come first.
    let entries = reader.next_batch().await?.unwrap_or_default();
    Ok((number(&entries, "."), number(&entries, "..")))
}

/// Whether the directory with number `wanted` is somewhere under `directory`.
async fn contains(tree: &Tree, connection: &mut Connection, directory: &str, wanted: u64, cancel: &AtomicBool) -> Answer<bool> {
    let (mut waiting, mut seen) = (vec![directory.to_owned()], HashSet::new());
    while let Some(path) = waiting.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(smb2::Error::Cancelled);
        }
        for entry in tree.list_directory_with(connection, &path, ListOptions::new().index_numbers(true)).await? {
            if !entry.is_directory || entry.name == "." || entry.name == ".." || !is_safe_name(&entry.name) {
                continue;
            }
            if entry.index_number == Some(wanted) {
                return Ok(true);
            }
            // Links could go round in circles.
            if entry.index_number.is_some_and(|number| seen.insert(number)) {
                waiting.push(join(&path, &entry.name));
            }
        }
    }
    Ok(false)
}

/// Samba shows a link on its side as the directory it leads to. Such a directory does not have
/// `parent` above it, or there is another one like it beside, which is looked for with `beside`.
/// The latter cannot tell which of them is the link.
async fn is_alias(tree: &Tree, connection: &mut Connection, path: &str, beside: bool) -> Answer<bool> {
    if path.is_empty() {
        return Ok(false);
    }
    let (parent, options) = (path.rsplit_once('/').map_or("", |(parent, _)| parent), ListOptions::new().index_numbers(true));
    let above = tree.stat_with_identity(connection, parent).await?.1.map(|identity| identity.index_number);
    let (own, real) = numbers(tree, connection, path).await?;
    if differs(above, real) {
        return Ok(true);
    }
    let Some(own) = own.filter(|_| beside) else { return Ok(false) };
    let siblings = tree.list_directory_with(connection, parent, options).await?;
    Ok(siblings.iter().filter(|entry| entry.name != "." && entry.name != ".." && entry.index_number == Some(own)).count() > 1)
}

/// Only known numbers can differ.
fn differs(a: Option<u64>, b: Option<u64>) -> bool {
    a.zip(b).is_some_and(|(a, b)| a != b)
}

fn alias(path: &str) -> smb2::Error {
    failure(&format!("{path}: na serveru je to odkaz na jinou složku, nebo na ni vede odkaz vedle ní; smažte ji přímo na serveru"))
}

/// Deletes what is in the directory with number `above`, when it is known.
async fn delete_tree(tree: &Tree, connection: &mut Connection, path: String, above: Option<u64>, cancel: &AtomicBool) -> Answer<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(smb2::Error::Cancelled);
    }
    let info = tree.stat(connection, &path).await?;
    // A link to a directory is only a link.
    if info.is_link() {
        return tree.delete_link(connection, &path).await;
    }
    if !info.is_directory {
        return tree.delete_file(connection, &path).await;
    }
    let entries = tree.list_directory_with(connection, &path, ListOptions::new().index_numbers(true)).await?;
    if differs(above, number(&entries, "..")) {
        return Err(alias(&path));
    }
    let own = number(&entries, ".");
    for entry in entries {
        if entry.name == "." || entry.name == ".." {
            continue;
        }
        if !is_safe_name(&entry.name) {
            return Err(failure(&format!("{path}: složka obsahuje jméno, se kterým nejde pracovat")));
        }
        match Box::pin(delete_tree(tree, connection, format!("{path}/{}", entry.name), own, cancel)).await {
            // A link whose target has just been deleted.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            result => result?,
        }
    }
    tree.delete_directory(connection, &path).await
}

async fn version(tree: &Tree, connection: &mut Connection, path: &str) -> Answer<String> {
    let (info, identity) = tree.stat_with_identity(connection, path).await?;
    Ok(version_from(identity, &info))
}

fn version_from(identity: Option<FileIdentity>, info: &FileInfo) -> String {
    format!("{identity:?} {:?} {:?} {}", info.modified, info.changed, info.size)
}

impl Remote {
    pub(super) fn new(servers: Weak<Servers>, server: Server) -> Remote {
        Remote { servers, server, link: Mutex::default() }
    }

    fn link(&self) -> MutexGuard<'_, Link> {
        self.link.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn connect(&self, link: &mut Link, cancel: &AtomicBool) -> Result<()> {
        let servers = self.servers.upgrade().ok_or(Error::Cancelled)?;
        let label = self.server.label();
        log(&label, "CONNECT", &self.server.share);
        let result = self.try_connect(&servers, &mut link.password, cancel);
        match &result {
            Ok(_) => log(&label, "CONNECTED", &self.server.share),
            Err(error) => log(&label, "FAILED", &error.to_string()),
        }
        link.client = Some(result?);
        Ok(())
    }

    fn try_connect(&self, servers: &Servers, known: &mut Option<String>, cancel: &AtomicBool) -> Result<(SmbClient, Arc<Tree>)> {
        let server = &self.server;
        let is_guest = server.user.is_empty();
        let mut again = false;
        for _ in 0..ATTEMPTS {
            // Whether to store the password; `None` when it was not entered now.
            let mut save = None;
            if known.is_none() && !again && !is_guest {
                *known = servers.password(&server.id);
            }
            let password = match known.clone() {
                Some(password) => password,
                None if is_guest => String::new(),
                None => {
                    let question = Question::Password { again, save: server.save_password };
                    let answer = servers.prompts.ask(&server.display_name(), &question).ok_or(Error::Cancelled)?;
                    save = Some(answer.save);
                    answer.text
                }
            };
            let host = if server.host.contains(':') { format!("[{}]", server.host) } else { server.host.clone() };
            let config = ClientConfig {
                addr: format!("{host}:{}", server.port),
                timeout: CONNECT_TIMEOUT,
                username: server.user.clone(),
                password: password.clone(),
                domain: server.domain.clone(),
                response_timeout: Some(SILENCE),
                ..ClientConfig::default()
            };
            let mut client = match wait(cancel, Duration::ZERO, SmbClient::connect(config)) {
                Ok(client) => client,
                Err(error) if matches!(error.kind(), ErrorKind::AuthRequired | ErrorKind::GuestSessionRefused) => {
                    if is_guest {
                        return other(GUEST_REFUSED);
                    }
                    log(&server.label(), "REFUSED", "password");
                    *known = None;
                    again = true;
                    continue;
                }
                Err(error) => {
                    return match explain(&error) {
                        Error::Other(message) => other(&format!("K serveru {} se nelze připojit: {message}", server.label())),
                        error => Err(error),
                    };
                }
            };
            let tree = wait(cancel, Duration::ZERO, client.connect_share(&server.share)).map_err(|error| match error.kind() {
                ErrorKind::AccessDenied if is_guest => Error::Other(GUEST_REFUSED.to_owned()),
                ErrorKind::NotFound => Error::Other(format!("Sdílená složka „{}“ na serveru není.", server.share)),
                ErrorKind::AccessDenied => Error::Other(format!("Přístup ke sdílené složce „{}“ byl odepřen.", server.share)),
                _ => explain(&error),
            })?;
            if save == Some(true) {
                // The connection works even when the password cannot be stored.
                if let Err(error) = servers.store_password(&server.id, &password) {
                    log(&server.label(), "PASSWORD NOT STORED", &error.to_string());
                }
            }
            *known = Some(password);
            return Ok((client, Arc::new(tree)));
        }
        other("Přihlášení selhalo: server jméno nebo heslo odmítl.")
    }

    /// The connection for one operation; more of them share it without waiting for each other.
    fn lease(&self, cancel: &AtomicBool) -> Result<(Connection, Arc<Tree>)> {
        let mut link = self.link();
        if link.closed {
            return other("Server byl odpojen.");
        }
        let idle = link.used.is_none_or(|used| used.elapsed() > IDLE);
        if let Some((client, tree)) = &link.client {
            let responds = || {
                let mut connection = client.connection_for(tree).ok()?;
                let ping = runtime().block_on(async { tokio::time::timeout(ENDING, tree.stat(&mut connection, "")).await });
                ping.ok()?.is_ok().then_some(())
            };
            if client.is_disconnected() || (idle && responds().is_none()) {
                link.client = None;
            }
        }
        if link.client.is_none() {
            self.connect(&mut link, cancel)?;
        }
        link.used = Some(Instant::now());
        let (client, tree) = link.client.as_ref().ok_or(Error::Cancelled)?;
        Ok((client.connection_for(tree).map_err(|error| explain(&error))?, Arc::clone(tree)))
    }

    /// Runs `work` with the connection. After a lost one it is repeated when nothing can go
    /// wrong by that, i.e. with `repeat`.
    fn run<T, F>(&self, repeat: bool, grace: Duration, cancel: &AtomicBool, mut work: impl FnMut(Connection, Arc<Tree>) -> F) -> Answer2<T>
    where
        F: Future<Output = Answer<T>>,
    {
        let mut repeat = repeat;
        loop {
            let (connection, tree) = self.lease(cancel).map_err(Failure::Connect)?;
            let result = wait(cancel, grace, work(connection, Arc::clone(&tree)));
            let mut link = self.link();
            link.used = Some(Instant::now());
            match result {
                Err(error) if is_connection(&error) => {
                    // Another operation may have connected again in the meantime.
                    if link.client.as_ref().is_some_and(|(_, current)| Arc::ptr_eq(current, &tree)) {
                        link.client = None;
                    }
                    if cancel.load(Ordering::Relaxed) {
                        return Err(Failure::Work(smb2::Error::Cancelled));
                    }
                    if !repeat {
                        return Err(Failure::Work(error));
                    }
                    repeat = false;
                }
                result => return result.map_err(Failure::Work),
            }
        }
    }

    fn read<T, F>(&self, cancel: &AtomicBool, work: impl FnMut(Connection, Arc<Tree>) -> F) -> Answer2<T>
    where
        F: Future<Output = Answer<T>>,
    {
        self.run(true, Duration::ZERO, cancel, work)
    }

    /// Runs a change and writes it to the log.
    fn change<T, F>(&self, action: &str, path: &str, cancel: &AtomicBool, work: impl FnMut(Connection, Arc<Tree>) -> F) -> Answer2<T>
    where
        F: Future<Output = Answer<T>>,
    {
        let result = self.run(false, ENDING, cancel, work);
        self.note(action, path, &result);
        result
    }

    fn note<T>(&self, action: &str, path: &str, result: &Answer2<T>) {
        match result {
            Ok(_) => log(&self.server.label(), action, path),
            Err(error) => log(&self.server.label(), action, &format!("{path}: {}", Error::from(error))),
        }
    }

    fn find(&self, path: &str, cancel: &AtomicBool) -> Result<Option<FileInfo>> {
        let found = self.read(cancel, |mut connection, tree| async move { tree.stat(&mut connection, inner(path)).await });
        match found {
            Ok(info) => Ok(Some(info)),
            Err(Failure::Work(error)) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err((&error).into()),
        }
    }
}

/// Connecting has explained its error already.
enum Failure {
    Connect(Error),
    Work(smb2::Error),
}

type Answer2<T> = std::result::Result<T, Failure>;

impl From<&Failure> for Error {
    fn from(failure: &Failure) -> Error {
        match failure {
            Failure::Connect(error) => error.clone(),
            Failure::Work(error) => explain(error),
        }
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        (&failure).into()
    }
}

impl ServerDrive for Remote {
    fn server(&self) -> &Server {
        &self.server
    }

    /// Does not wait for a connection that is just being made.
    fn is_connected(&self) -> bool {
        self.link.try_lock().is_ok_and(|link| link.client.as_ref().is_some_and(|(client, _)| !client.is_disconnected()))
    }

    fn close(&self) {
        let mut link = self.link();
        link.closed = true;
        link.password = None;
        if let Some((mut client, tree)) = link.client.take() {
            let _ = runtime().block_on(async { tokio::time::timeout(ENDING, client.disconnect_share(&tree)).await });
            log(&self.server.label(), "DISCONNECT", "");
        }
    }

    fn start(&self) -> Result<String> {
        let path = format!("/{}", self.server.initial_dir.replace('\\', "/").trim_matches('/'));
        match self.find(&path, &AtomicBool::new(false))? {
            Some(info) if info.is_directory => Ok(path),
            _ => other(&format!("Počáteční složka „{}“ na serveru není.", self.server.initial_dir)),
        }
    }
}

impl Service for Remote {
    fn list(&self, directory: &str, cancel: &AtomicBool) -> Result<Vec<Item>> {
        let entries = self.read(cancel, |mut connection, tree| async move { tree.list_directory(&mut connection, inner(directory)).await })?;
        let entries = entries.into_iter().filter(|entry| is_safe_name(&entry.name));
        let mut items: Vec<Item> = entries
            .map(|entry| {
                let kind = kind(entry.is_directory, entry.is_link());
                let size = if kind == ItemKind::File { entry.size } else { 0 };
                Item { name: entry.name, kind, size, modified: seconds(entry.modified), mode: None, link: None }
            })
            .collect();
        items.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(items)
    }

    fn stat(&self, path: &str, cancel: &AtomicBool) -> Result<Option<Item>> {
        let name = if path == "/" { "" } else { split(path).1 };
        Ok(self.find(path, cancel)?.map(|info| item(name, &info)))
    }

    fn download(&self, path: &str, output: &Path, control: &mut Control) -> Result<()> {
        let (cancel, progress) = (control.cancel, Mutex::new(&mut *control.progress));
        let progress = &progress;
        let result = self.run(false, Duration::ZERO, cancel, |mut connection, tree| async move {
            let mut download = tree.download(&mut connection, inner(path)).await?;
            let mut file = File::create_new(output).map_err(local)?;
            let size = download.size();
            let mut done = 0;
            while let Some(chunk) = download.next_chunk().await {
                let chunk = chunk?;
                file.write_all(&chunk).map_err(local)?;
                done += chunk.len() as u64;
                (progress.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))(done);
            }
            if done != size {
                return Err(failure("soubor se během stahování změnil"));
            }
            Ok(())
        });
        self.note("DOWNLOAD", path, &result);
        Ok(result?)
    }

    fn upload(&self, source: &Path, path: &str, replace: bool, _: Option<u32>, control: &mut Control) -> Result<String> {
        match self.find(path, control.cancel)? {
            Some(_) if !replace => return other("cíl již existuje"),
            Some(info) if info.is_directory || info.is_link() => return other("cíl není soubor"),
            _ => {}
        }
        let mut random = [0; 6];
        getrandom::fill(&mut random).map_err(|error| Error::Other(error.to_string()))?;
        let part = join(split(path).0, &format!(".salamander-part-{}", super::hex(&random)));
        let part = part.as_str();
        let (cancel, expected, progress) = (control.cancel, control.expected, Mutex::new(&mut *control.progress));
        let (progress, stale) = (&progress, &AtomicBool::new(false));
        let result = self.change("UPLOAD", path, cancel, |mut connection, tree| async move {
            let metadata = fs::metadata(source).map_err(local)?;
            let mut file = File::open(source).map_err(local)?;
            let mut writer = tree.create_file_writer_exclusive(connection.clone(), inner(part)).await?;
            let mut buffer = vec![0; PART];
            let mut sent = 0;
            loop {
                let length = file.read(&mut buffer).map_err(local)?;
                if length == 0 {
                    break;
                }
                writer.write_chunk(&buffer[..length]).await?;
                sent += length as u64;
                (progress.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))(writer.bytes_written());
                if cancel.load(Ordering::Relaxed) {
                    writer.abort().await?;
                    return Err(smb2::Error::Cancelled);
                }
            }
            if let Ok(modified) = metadata.modified() {
                // Some servers do not allow it; the file is more important.
                let _ = writer.set_times(FileTimes::new().set_modified(modified)).await;
            }
            let stored = writer.finish().await?;
            if stored != sent || sent != metadata.len() || fs::metadata(source).map_err(local)?.len() != sent {
                return Err(failure("soubor se během nahrávání změnil"));
            }
            if !expected.is_empty() && version(&tree, &mut connection, inner(path)).await? != expected {
                stale.store(true, Ordering::Relaxed);
                return Err(failure(CHANGED));
            }
            let options = RenameOptions::new().replace_if_exists(replace);
            let (own, identity) = tree.stat_with_identity(&mut connection, inner(part)).await?;
            tree.rename_with(&mut connection, inner(part), inner(path), options).await?;
            // The rename itself changes the version. It is ours only if the rest is the same.
            Ok(match tree.stat_with_identity(&mut connection, inner(path)).await {
                Ok((info, found)) if (found, info.modified, info.size) == (identity, own.modified, own.size) => version_from(found, &info),
                _ => String::new(),
            })
        });
        if result.is_err() {
            self.remove_part(part);
        }
        if stale.load(Ordering::Relaxed) {
            return other(VERSION_CHANGED);
        }
        Ok(result?)
    }

    fn create_directory(&self, path: &str, _: Option<u32>, cancel: &AtomicBool) -> Result<()> {
        Ok(self.change("MKDIR", path, cancel, |mut connection, tree| async move { tree.create_directory(&mut connection, inner(path)).await })?)
    }

    fn version(&self, path: &str, cancel: &AtomicBool) -> Result<String> {
        Ok(self.read(cancel, |mut connection, tree| async move { version(&tree, &mut connection, inner(path)).await })?)
    }

    /// There is no trash that the protocol could use, everything is deleted for good.
    fn delete(&self, path: &str, wanted: Option<&str>, cancel: &AtomicBool) -> Result<()> {
        if path == "/" {
            return other("celou sdílenou složku smazat nejde");
        }
        let path = inner(path);
        let Some(wanted) = wanted else {
            return Ok(self.change("DELETE", path, cancel, |mut connection, tree| async move {
                let info = tree.stat(&mut connection, path).await?;
                if info.is_directory && !info.is_link() && is_alias(&tree, &mut connection, path, true).await? {
                    return Err(alias(path));
                }
                delete_tree(&tree, &mut connection, path.to_owned(), None, cancel).await
            })?);
        };
        Ok(self.change("DELETE", path, cancel, |mut connection, tree| async move {
            let info = tree.stat(&mut connection, path).await?;
            if version(&tree, &mut connection, path).await? != wanted {
                return Err(failure(CHANGED));
            }
            // The server refuses to delete a directory with something in it.
            if info.is_directory { tree.delete_directory(&mut connection, path).await } else { tree.delete_file(&mut connection, path).await }
        })?)
    }

    fn rename(&self, from: &str, to: &str, cancel: &AtomicBool) -> Result<()> {
        // The server itself refuses to replace something, and allows a change of case.
        let result = self.change("RENAME", &format!("{from} -> {to}"), cancel, |mut connection, tree| async move {
            tree.rename(&mut connection, inner(from), inner(to)).await
        });
        match result {
            Err(Failure::Work(error)) if error.status().is_some_and(|status| status.0 == NOT_SAME_DEVICE) => {
                Err(Error::Status(RENAME_FAILED, error.to_string()))
            }
            result => Ok(result?),
        }
    }

    fn set_attributes(&self, path: &str, mode: Option<u32>, modified: Option<i64>, cancel: &AtomicBool) -> Result<()> {
        if mode.is_some() {
            return other(NO_MODE);
        }
        let Some(time) = modified else { return Ok(()) };
        let Some(modified) = u64::try_from(time).ok().and_then(|time| UNIX_EPOCH.checked_add(Duration::from_secs(time))) else {
            return other("datum před rokem 1970 nastavit nejde");
        };
        Ok(self.change("SETTIME", path, cancel, |mut connection, tree| async move {
            tree.set_times(&mut connection, inner(path), FileTimes::new().set_modified(modified)).await
        })?)
    }

    fn space(&self, _: &str, cancel: &AtomicBool) -> Result<Option<(u64, u64)>> {
        let space = self.read(cancel, |mut connection, tree| async move { tree.fs_info(&mut connection).await })?;
        Ok(Some((space.free_bytes, space.total_bytes)).filter(|(_, total)| *total > 0))
    }

    fn user(&self, _: &AtomicBool) -> Result<String> {
        Ok(self.server.label())
    }

    /// The directory behind the share: one computer may have more addresses and users.
    fn identity(&self, cancel: &AtomicBool) -> Result<String> {
        let (_, identity) = self.read(cancel, |mut connection, tree| async move { tree.stat_with_identity(&mut connection, "").await })?;
        Ok(match identity {
            Some(identity) => format!("{identity:?}"),
            None => format!("{}/{}", self.server.label(), self.server.share).to_lowercase(),
        })
    }

    fn ignores_case(&self) -> bool {
        true
    }

    fn canonical(&self, path: &str, follow: bool, cancel: &AtomicBool) -> Result<String> {
        if follow {
            let (_, identity) = self.read(cancel, |mut connection, tree| async move { tree.stat_with_identity(&mut connection, inner(path)).await })?;
            return Ok(identity.map_or_else(|| path.to_owned(), |identity| format!("{identity:?}")));
        }
        if path == "/" {
            return Ok(path.to_owned());
        }
        let (directory, name) = split(path);
        let resolved = self.read(cancel, |mut connection, tree| async move { tree.resolve(&mut connection, inner(directory)).await })?;
        Ok(join(&format!("/{}", inner(&resolved.path)), name))
    }

    fn is_alias(&self, directory: &str, beside: bool, cancel: &AtomicBool) -> Result<bool> {
        Ok(self.read(cancel, |mut connection, tree| async move { is_alias(&tree, &mut connection, inner(directory), beside).await })?)
    }

    /// Samba does not tell about links on its side, but they lead to the same file.
    fn is_inside(&self, path: &str, directory: &str, cancel: &AtomicBool) -> Result<bool> {
        Ok(self.read(cancel, |mut connection, tree| async move {
            let (_, wanted) = tree.stat_with_identity(&mut connection, inner(directory)).await?;
            let (mut path, mut nearest, mut through_alias) = (path, None, false);
            while wanted.is_some() && path != "/" {
                match tree.stat_with_identity(&mut connection, inner(path)).await {
                    Ok((_, found)) if found == wanted => return Ok(true),
                    Ok((info, _)) if info.is_directory => {
                        if nearest.is_none() {
                            nearest = numbers(&tree, &mut connection, inner(path)).await?.0;
                        }
                        through_alias |= info.is_link() || is_alias(&tree, &mut connection, inner(path), false).await?;
                    }
                    Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
                path = split(path).0;
            }
            // The directories above the path are not the real ones then.
            match nearest {
                Some(nearest) if through_alias => contains(&tree, &mut connection, inner(directory), nearest, cancel).await,
                _ => Ok(false),
            }
        })?)
    }
}

impl Remote {
    /// Without a connection an incomplete file has to stay.
    fn remove_part(&self, part: &str) {
        let link = self.link();
        let Some((client, tree)) = &link.client else { return };
        if let Ok(mut connection) = client.connection_for(tree) {
            let _ = runtime().block_on(async { tokio::time::timeout(ENDING, tree.delete_file(&mut connection, inner(part))).await });
        }
    }
}
