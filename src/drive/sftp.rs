//! A server with SFTP as a drive.

use std::cell::Cell;
use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, UNIX_EPOCH};

use super::servers::{Server, ServerDrive, Servers};
use super::ssh::{self, Channel, Secrets, Session};
use super::{join, other, split, Control, Error, Item, ItemKind, Result, Service, CHANGED, RENAME_FAILED, VERSION_CHANGED};
use crate::remote::log::log;
use crate::remote::sftp::{
    Attrs, Sftp, SftpError, OPEN_CREATE, OPEN_EXCLUSIVE, OPEN_WRITE, STATUS_FAILURE, STATUS_NO_SUCH_FILE, STATUS_PERMISSION_DENIED,
};

/// An idle connection is tried before it is used again: a telephone changes networks often.
const IDLE: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Link {
    session: Option<Session>,
    /// Counts the connections; a channel of an earlier one must not come back.
    number: u64,
    idle: Vec<Channel>,
    busy: usize,
    used: Option<Instant>,
    secrets: Secrets,
    closed: bool,
}

pub struct Remote {
    servers: Weak<Servers>,
    server: Server,
    link: Mutex<Link>,
}

/// An SFTP session taken from the connection for one operation, so that a long transfer does
/// not block browsing.
struct Lease {
    channel: Channel,
    number: u64,
}

type Answer<T> = std::result::Result<T, SftpError>;

fn explain(error: SftpError) -> Error {
    match &error {
        SftpError::Cancelled => Error::Cancelled,
        SftpError::Local(message) => Error::Other(message.clone()),
        SftpError::Status { code: STATUS_NO_SUCH_FILE, .. } => Error::Other("neexistuje".to_owned()),
        SftpError::Status { code: STATUS_PERMISSION_DENIED, .. } => Error::Other("přístup odepřen".to_owned()),
        _ => Error::Other(error.to_string()),
    }
}

/// A path from the server, which has to be a complete one in UTF-8.
fn absolute(path: std::ffi::OsString) -> Result<String> {
    match path.into_string() {
        Ok(path) if path.starts_with('/') => Ok(path),
        _ => other("server vrátil neplatnou cestu"),
    }
}

/// Ends the shown name of an entry whose real name is not in UTF-8. Such a name leads nowhere:
/// without the mark it could be the name of another file, which would then be deleted instead.
const UNREADABLE: &str = " (nečitelné jméno)";

fn check(path: &str) -> Result<()> {
    if path.split('/').any(|name| name.ends_with(UNREADABLE)) {
        return other("jméno není v UTF-8, aplikace s ním neumí pracovat");
    }
    Ok(())
}

fn stamp(attrs: &Attrs) -> String {
    format!("{:?} {:?} {:?}", attrs.mtime, attrs.size, attrs.permissions)
}

/// The item called `name` at `path`, whose own attributes are `attrs`.
fn item(sftp: &mut Sftp, path: &str, name: String, attrs: &Attrs) -> Answer<Item> {
    let kind = |attrs: &Attrs| {
        if attrs.is_dir() {
            ItemKind::Directory
        } else if attrs.is_file() {
            ItemKind::File
        } else {
            ItemKind::Special
        }
    };
    let mut item = Item {
        name,
        kind: kind(attrs),
        size: if attrs.is_file() { attrs.size.unwrap_or(0) } else { 0 },
        modified: attrs.mtime.map(i64::from),
        mode: attrs.permissions,
        link: None,
    };
    if attrs.is_symlink() {
        // The attributes of a broken or forbidden link stay unknown.
        let known = |result: Answer<Attrs>| match result {
            Err(error) if error.is_connection() => Err(error),
            result => Ok(result.ok()),
        };
        let target = match sftp.readlink(Path::new(path)) {
            Err(error) if error.is_connection() => return Err(error),
            target => target.map(|target| target.to_string_lossy().into_owned()).unwrap_or_default(),
        };
        item.link = Some(target);
        if let Some(target) = known(sftp.stat(Path::new(path)))? {
            item.kind = if target.is_dir() { ItemKind::DirectoryLink } else { kind(&target) };
            if target.is_file() {
                item.size = target.size.unwrap_or(0);
                item.modified = target.mtime.map(i64::from);
                let permissions = |mode: u32| target.permissions.map_or(mode, |target| (mode & !0o7777) | (target & 0o7777));
                item.mode = item.mode.map(permissions);
            }
        }
    }
    Ok(item)
}

impl Remote {
    pub(super) fn new(servers: Weak<Servers>, server: Server) -> Remote {
        Remote { servers, server, link: Mutex::default() }
    }

    fn link(&self) -> MutexGuard<'_, Link> {
        self.link.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lease(&self, cancel: &AtomicBool) -> Result<Lease> {
        let mut link = self.link();
        if link.closed {
            return other("Server byl odpojen.");
        }
        let idle = link.busy == 0 && link.used.is_none_or(|used| used.elapsed() > IDLE);
        if link.session.as_ref().is_some_and(|session| session.is_closed() || (idle && !session.responds())) {
            link.session = None;
        }
        if link.session.is_none() {
            let servers = self.servers.upgrade().ok_or(Error::Cancelled)?;
            link.idle.clear();
            link.busy = 0;
            link.number += 1;
            link.session = Some(ssh::connect(&servers, &self.server, &mut link.secrets, cancel)?);
        }
        let channel = match (link.idle.pop(), &link.session) {
            (Some(channel), _) => channel,
            (None, Some(session)) => session.open(cancel)?,
            (None, None) => return Err(Error::Cancelled),
        };
        link.busy += 1;
        Ok(Lease { channel, number: link.number })
    }

    /// Takes the session back unless it is broken.
    fn release(&self, lease: Lease, usable: bool) {
        let mut link = self.link();
        if lease.number == link.number {
            link.busy = link.busy.saturating_sub(1);
            link.used = Some(Instant::now());
            if usable && !link.closed {
                link.idle.push(lease.channel);
            }
        }
    }

    /// Runs `work` with a session. After a lost connection it is repeated when nothing can go
    /// wrong by that, i.e. with `repeat`.
    fn run<T>(&self, repeat: bool, cancel: &AtomicBool, mut work: impl FnMut(&mut Sftp) -> Answer<T>) -> Result<T> {
        let mut repeat = repeat;
        loop {
            let mut lease = self.lease(cancel)?;
            let result = lease.channel.run(cancel, &mut work);
            let broken = result.as_ref().is_err_and(SftpError::is_connection);
            self.release(lease, !broken);
            // A server that has stopped was not waited for.
            if broken && cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !broken || !repeat {
                return result.map_err(explain);
            }
            repeat = false;
        }
    }

    /// Runs a change and writes it to the log.
    fn change<T>(&self, action: &str, path: &str, cancel: &AtomicBool, work: impl FnMut(&mut Sftp) -> Answer<T>) -> Result<T> {
        let result = self.run(false, cancel, work);
        match &result {
            Ok(_) => log(&self.server.label(), action, path),
            Err(error) => log(&self.server.label(), action, &format!("{path}: {error}")),
        }
        result
    }

}

impl ServerDrive for Remote {
    fn server(&self) -> &Server {
        &self.server
    }

    /// Does not wait for a connection that is just being made.
    fn is_connected(&self) -> bool {
        self.link.try_lock().is_ok_and(|link| link.session.as_ref().is_some_and(|session| !session.is_closed()))
    }

    fn close(&self) {
        let mut link = self.link();
        link.closed = true;
        link.secrets = Secrets::default();
        link.idle.clear();
        if let Some(session) = link.session.take() {
            session.close();
            log(&self.server.label(), "DISCONNECT", "");
        }
    }

    /// Where browsing begins: the chosen directory or the home of the user.
    fn start(&self) -> Result<String> {
        let wanted = if self.server.initial_dir.is_empty() { "." } else { &self.server.initial_dir };
        absolute(self.run(true, &AtomicBool::new(false), |sftp| sftp.realpath(Path::new(wanted)))?)
    }
}

fn exists(sftp: &mut Sftp, path: &str) -> Answer<bool> {
    Ok(sftp.try_lstat(Path::new(path))?.is_some())
}

fn failure(message: &str) -> SftpError {
    SftpError::Local(message.to_owned())
}

fn delete_tree(sftp: &mut Sftp, path: &str, cancel: &AtomicBool) -> Answer<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(SftpError::Cancelled);
    }
    // A link to a directory is only a link.
    if !sftp.lstat(Path::new(path))?.is_dir() {
        return sftp.remove(Path::new(path));
    }
    for entry in sftp.read_dir(Path::new(path))? {
        match entry.name.to_str() {
            Some(name) if entry.is_safe_name() => delete_tree(sftp, &join(path, name), cancel)?,
            _ => return Err(failure(&format!("{path}: složka obsahuje jméno, se kterým nejde pracovat"))),
        }
    }
    sftp.rmdir(Path::new(path))
}

/// Puts the uploaded `part` in the place of `target`.
fn put_in_place(sftp: &mut Sftp, part: &Path, target: &Path, replace: bool) -> Answer<()> {
    if !replace {
        return sftp.rename_new(part, target);
    }
    if sftp.has_extension("posix-rename@openssh.com") {
        return sftp.rename(part, target);
    }
    // The old file stays aside until the new one is there.
    let aside = part.with_extension("old");
    sftp.rename_new(target, &aside)?;
    if let Err(error) = sftp.rename_new(part, target) {
        let _ = sftp.rename_new(&aside, target);
        return Err(error);
    }
    let _ = sftp.remove(&aside);
    Ok(())
}

fn version(sftp: &mut Sftp, path: &str) -> Answer<String> {
    let own = sftp.lstat(Path::new(path))?;
    let target = if own.is_symlink() { stamp(&sftp.stat(Path::new(path))?) } else { String::new() };
    Ok(format!("{} {target}", stamp(&own)))
}

impl Service for Remote {
    fn list(&self, directory: &str, cancel: &AtomicBool) -> Result<Vec<Item>> {
        check(directory)?;
        self.run(true, cancel, |sftp| {
            let mut items = Vec::new();
            for entry in sftp.read_dir(Path::new(directory))? {
                if !entry.is_safe_name() {
                    continue;
                }
                match entry.name.to_str() {
                    Some(name) => items.push(item(sftp, &join(directory, name), name.to_owned(), &entry.attrs)?),
                    // It can be seen, but not used.
                    None => items.push(Item {
                        name: entry.name.to_string_lossy().into_owned() + UNREADABLE,
                        kind: ItemKind::Special,
                        size: 0,
                        modified: entry.attrs.mtime.map(i64::from),
                        mode: entry.attrs.permissions,
                        link: None,
                    }),
                }
            }
            items.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(items)
        })
    }

    fn stat(&self, path: &str, cancel: &AtomicBool) -> Result<Option<Item>> {
        check(path)?;
        self.run(true, cancel, |sftp| match sftp.try_lstat(Path::new(path))? {
            Some(attrs) => item(sftp, path, split(path).1.to_owned(), &attrs).map(Some),
            None => Ok(None),
        })
    }

    fn download(&self, path: &str, output: &Path, control: &mut Control) -> Result<()> {
        check(path)?;
        let result = self.run(false, control.cancel, |sftp| {
            if !sftp.stat(Path::new(path))?.is_file() {
                return Err(failure("není to soubor"));
            }
            let file = File::create_new(output).map_err(|error| failure(&error.to_string()))?;
            let mut done = 0;
            sftp.download(Path::new(path), &file, control.cancel, &mut |bytes| {
                done += bytes;
                (control.progress)(done);
            })
        });
        log(&self.server.label(), "DOWNLOAD", &result.as_ref().map_or_else(|error| format!("{path}: {error}"), |_| path.to_owned()));
        result.map(drop)
    }

    fn upload(&self, source: &Path, path: &str, replace: bool, mode: Option<u32>, control: &mut Control) -> Result<String> {
        check(path)?;
        let local = |error: std::io::Error| failure(&error.to_string());
        let mut random = [0; 6];
        getrandom::fill(&mut random).map_err(|error| Error::Other(error.to_string()))?;
        let part_name = format!(".salamander-part-{}", super::hex(&random));
        let stale = Cell::new(false);
        let result = self.change("UPLOAD", path, control.cancel, |sftp| {
            let old = sftp.try_lstat(Path::new(path))?;
            if old.is_some() && !replace {
                return Err(failure("cíl již existuje"));
            }
            // The file behind a link is replaced, not the link.
            let target = match &old {
                Some(old) if old.is_symlink() => sftp.realpath(Path::new(path))?.into(),
                _ => Path::new(path).to_path_buf(),
            };
            let old = if old.is_some() { Some(sftp.stat(&target)?) } else { None };
            if old.as_ref().is_some_and(|old| !old.is_file()) {
                return Err(failure("cíl není soubor"));
            }
            let part = target.with_file_name(&part_name);
            let metadata = fs::metadata(source).map_err(local)?;
            let mut file = File::open(source).map_err(local)?;
            // Until it is complete, nobody else needs to see a file that others could not read.
            let mode = old.as_ref().map_or(mode, |old| old.permissions).map(|mode| mode & 0o777);
            let attrs = Attrs { permissions: mode, ..Attrs::default() };
            let mut done = 0;
            let mut progress = |bytes| {
                done += bytes;
                (control.progress)(done);
            };
            let flags = OPEN_WRITE | OPEN_CREATE | OPEN_EXCLUSIVE;
            let mut send = || -> Answer<String> {
                let sent = sftp.upload(&mut file, &part, flags, &attrs, control.cancel, &mut progress)?;
                let changed = sent != metadata.len() || fs::metadata(source).map_err(local)?.len() != sent;
                if changed || sftp.stat(&part)?.size.is_some_and(|size| size != sent) {
                    return Err(failure("soubor se během nahrávání změnil"));
                }
                // Only an administrator can keep the owner of somebody else's file.
                if let Some(old) = &old {
                    let _ = sftp.setstat(&part, &Attrs { uid: old.uid, gid: old.gid, ..Attrs::default() });
                }
                // The server may have left something out when it created the file.
                if mode.is_some() {
                    let _ = sftp.setstat(&part, &Attrs { permissions: mode, ..Attrs::default() });
                }
                let modified = metadata.modified().ok().and_then(|time| time.duration_since(UNIX_EPOCH).ok());
                if let Some(modified) = modified.and_then(|time| u32::try_from(time.as_secs()).ok()) {
                    let _ = sftp.setstat(&part, &Attrs { atime: Some(modified), mtime: Some(modified), ..Attrs::default() });
                }
                if !control.expected.is_empty() && version(sftp, path)? != control.expected {
                    stale.set(true);
                    return Err(failure(CHANGED));
                }
                // The name does not belong to the version, except for the link that stays.
                let new = stamp(&sftp.stat(&part)?);
                let link = if target == Path::new(path) { None } else { Some(stamp(&sftp.lstat(Path::new(path))?)) };
                put_in_place(sftp, &part, &target, old.is_some())?;
                Ok(match link {
                    Some(link) => format!("{link} {new}"),
                    None => format!("{new} "),
                })
            };
            let result = send();
            // Without a connection it cannot be cleaned up.
            if result.as_ref().is_err_and(|error| !error.is_connection()) {
                let _ = sftp.remove(&part);
            }
            result
        });
        if stale.get() { other(VERSION_CHANGED) } else { result }
    }

    fn create_directory(&self, path: &str, mode: Option<u32>, cancel: &AtomicBool) -> Result<()> {
        check(path)?;
        self.change("MKDIR", path, cancel, |sftp| {
            if exists(sftp, path)? {
                return Err(failure("cíl již existuje"));
            }
            let mode = mode.map(|mode| mode & 0o777 | 0o700);
            sftp.mkdir(Path::new(path), mode.unwrap_or(0o777))?;
            if mode.is_some() {
                let _ = sftp.setstat(Path::new(path), &Attrs { permissions: mode, ..Attrs::default() });
            }
            Ok(())
        })
    }

    fn version(&self, path: &str, cancel: &AtomicBool) -> Result<String> {
        check(path)?;
        self.run(true, cancel, |sftp| version(sftp, path))
    }

    /// There is no trash, everything is deleted for good.
    fn delete(&self, path: &str, version: Option<&str>, cancel: &AtomicBool) -> Result<()> {
        check(path)?;
        if path == "/" {
            return other("celý server smazat nejde");
        }
        if let Some(version) = version {
            let is_directory = self.run(true, cancel, |sftp| Ok(sftp.lstat(Path::new(path))?.is_dir()))?;
            if self.version(path, cancel)? != version {
                return other(CHANGED);
            }
            // The server refuses to delete a directory with something in it.
            return self.change("DELETE", path, cancel, |sftp| {
                if is_directory { sftp.rmdir(Path::new(path)) } else { sftp.remove(Path::new(path)) }
            });
        }
        self.change("DELETE", path, cancel, |sftp| delete_tree(sftp, path, cancel))
    }

    fn rename(&self, from: &str, to: &str, cancel: &AtomicBool) -> Result<()> {
        check(from).and_then(|()| check(to))?;
        let mut between_disks = false;
        let result = self.change("RENAME", &format!("{from} -> {to}"), cancel, |sftp| {
            if exists(sftp, to)? {
                return Err(failure("cíl již existuje"));
            }
            sftp.rename_new(Path::new(from), Path::new(to)).inspect_err(|error| between_disks = error.code() == Some(STATUS_FAILURE))
        });
        match result {
            Err(Error::Other(message)) if between_disks => Err(Error::Status(RENAME_FAILED, message)),
            result => result,
        }
    }

    fn set_attributes(&self, path: &str, mode: Option<u32>, modified: Option<i64>, cancel: &AtomicBool) -> Result<()> {
        check(path)?;
        let modified = match modified.map(u32::try_from) {
            Some(Err(_)) => return other("server tak staré ani tak vzdálené datum neumí"),
            modified => modified.and_then(|time| time.ok()),
        };
        self.change("SETSTAT", path, cancel, |sftp| {
            // The protocol sets both times or none.
            let accessed = match modified {
                Some(modified) => Some(sftp.stat(Path::new(path))?.atime.unwrap_or(modified)),
                None => None,
            };
            let permissions = mode.map(|mode| mode & 0o7777);
            sftp.setstat(Path::new(path), &Attrs { permissions, atime: accessed, mtime: modified, ..Attrs::default() })
        })
    }

    fn space(&self, path: &str, cancel: &AtomicBool) -> Result<Option<(u64, u64)>> {
        let space = self.run(true, cancel, |sftp| sftp.statvfs(Path::new(path)))?;
        Ok(space.map(|space| (space.available, space.total)))
    }

    fn user(&self, _: &AtomicBool) -> Result<String> {
        Ok(self.server.label())
    }

    /// The key: one computer may have more addresses and users.
    fn identity(&self, cancel: &AtomicBool) -> Result<String> {
        self.run(true, cancel, |_| Ok(()))?;
        self.link().session.as_ref().map(|session| session.fingerprint.clone()).ok_or(Error::Cancelled)
    }

    fn ignores_case(&self) -> bool {
        false
    }

    fn canonical(&self, path: &str, follow: bool, cancel: &AtomicBool) -> Result<String> {
        check(path)?;
        if follow {
            return absolute(self.run(true, cancel, |sftp| sftp.realpath(Path::new(path)))?);
        }
        if path == "/" {
            return Ok(path.to_owned());
        }
        let (directory, name) = split(path);
        let directory = self.run(true, cancel, |sftp| sftp.realpath(Path::new(directory)))?;
        Ok(join(&absolute(directory)?, name))
    }
}
