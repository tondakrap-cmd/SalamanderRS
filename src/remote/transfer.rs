//! Recursive download, upload and delete over SFTP with progress, cancel and audit logging.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use super::conn::Connection;
use super::{log, path_text};
use super::sftp::{self, Attrs, Sftp, SftpError};
use crate::archive::JobResult;
use crate::arrived::{self, Arrived};
use crate::copied::{self, Copied, Original, Stamp};
use crate::model::format_bytes;
use crate::overwritten;
use crate::portable::{self, MetadataExt, OpenOptionsExt};

struct Job<'a> {
    sftp: &'a mut Sftp,
    label: String,
    overwrite: bool,
    cancel: &'a AtomicBool,
    progress: &'a mut dyn FnMut(&Path),
    result: JobResult,
    /// What a move may delete from the source in the end.
    copied: Copied,
    /// The directory everything goes to.
    root: PathBuf,
    arrived: Arrived,
}

/// How often the progress of one file is reported; tests need to get in between.
const REPORTED: Duration = Duration::from_millis(if cfg!(test) { 0 } else { 200 });

const ARRIVED: &str = "pod tímto jménem tam už tento přenos uložil jinou položku, proto se druhá nepřenesla";

/// Times have whole seconds on the server.
fn remote_stamp(attrs: &Attrs) -> Stamp {
    if attrs.is_symlink() {
        Stamp::Link
    } else if attrs.is_dir() {
        Stamp::Directory
    } else {
        let modified = attrs.mtime.map(|seconds| UNIX_EPOCH + Duration::from_secs(u64::from(seconds)));
        Stamp::File { size: attrs.size.unwrap_or(0), modified }
    }
}

impl Job<'_> {
    fn cancelled(&mut self) -> bool {
        if self.cancel.load(Ordering::Relaxed) {
            self.result.cancelled = true;
        }
        self.result.cancelled
    }

    fn fail(&mut self, source: &Path, target: Option<&Path>, error: impl ToString) {
        let error = error.to_string();
        log::log(
            &self.label,
            "ERROR",
            &format!(
                "{}{}: {error}",
                source.to_string_lossy(),
                target.map(|target| format!(" -> {}", target.to_string_lossy())).unwrap_or_default()
            ),
        );
        self.result.errors.push(crate::model::OpError {
            source: source.to_path_buf(),
            target: target.map(Path::to_path_buf),
            error,
        });
    }

    /// With `overwrite` nobody asks, and a move would then delete both sources of one file. The
    /// other disk may also ignore the case, where this one has two names.
    fn check_arrived(&mut self, target: &Path, download: bool) -> Result<(), &'static str> {
        let sftp = &mut *self.sftp;
        let again = self.arrived.has(target, &self.root, |directory, name| {
            if download {
                return arrived::listed(directory, name);
            }
            sftp.read_dir(directory).is_ok_and(|entries| entries.iter().any(|entry| entry.name == name))
        });
        if again { Err(ARRIVED) } else { Ok(()) }
    }

    fn download(&mut self, remote: &Path, local: &Path) {
        if self.cancelled() {
            return;
        }
        (self.progress)(remote);
        // Windows would open a device or an alternate stream instead of creating the file.
        if !local.file_name().and_then(|name| name.to_str()).is_none_or(portable::is_valid_name) {
            return self.fail(remote, Some(local), "jméno není v tomto systému povolené");
        }
        let attrs = match self.sftp.lstat(remote) {
            Ok(attrs) => attrs,
            Err(error) => return self.fail(remote, Some(local), error),
        };
        if attrs.is_dir() {
            match fs::symlink_metadata(local) {
                Ok(metadata) if metadata.is_dir() => overwritten::note(local),
                Ok(_) => return self.fail(remote, Some(local), "cíl existuje a není adresář"),
                Err(_) => {
                    if let Err(error) = fs::create_dir(local) {
                        return self.fail(remote, Some(local), error);
                    }
                    overwritten::anew(local);
                }
            }
            let entries = match self.sftp.read_dir(remote) {
                Ok(entries) => entries,
                Err(error) => return self.fail(remote, Some(local), error),
            };
            for entry in entries {
                if !entry.is_safe_name() {
                    self.fail(remote, Some(local), format!("server poslal neplatné jméno „{}“ — přeskočeno", entry.name.to_string_lossy()));
                    continue;
                }
                self.download(&remote.join(&entry.name), &local.join(&entry.name));
                if self.result.cancelled {
                    return;
                }
            }
            if let Some(permissions) = attrs.permissions {
                let _ = portable::set_mode(local, (permissions & 0o1777) | 0o700);
            }
            set_local_times(local, &attrs);
            self.copied.add(remote, remote_stamp(&attrs));
            self.result.done += 1;
        } else if attrs.is_symlink() {
            let target = match self.sftp.readlink(remote) {
                Ok(target) => target,
                Err(error) => return self.fail(remote, Some(local), error),
            };
            let ready = self.check_arrived(local, true).map_err(str::to_owned).and_then(|()| prepare_local_target(local, self.overwrite));
            if let Err(error) = ready {
                return self.fail(remote, Some(local), error);
            }
            // Only Windows needs to know, and the target may be downloaded later or not at all.
            let directory = cfg!(windows) && self.sftp.stat(remote).is_ok_and(|attrs| attrs.is_dir());
            match portable::symlink_typed(&target, local, directory) {
                Ok(()) => {
                    self.arrived.add(local);
                    self.copied.add(remote, remote_stamp(&attrs));
                    self.result.done += 1;
                    log::log(&self.label, "DOWNLOAD", &format!("{} -> {} (symlink)", path_text(remote), local.to_string_lossy()));
                }
                Err(error) => self.fail(remote, Some(local), error),
            }
        } else if attrs.is_file() {
            let replace = match fs::symlink_metadata(local) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return self.fail(remote, Some(local), error),
                Ok(_) if !self.overwrite => return self.fail(remote, Some(local), "cíl již existuje"),
                Ok(metadata) if metadata.is_dir() => return self.fail(remote, Some(local), "cíl je adresář"),
                Ok(_) => true,
            };
            if let Some(error) = replace.then(|| self.check_arrived(local, true).err()).flatten() {
                return self.fail(remote, Some(local), error);
            }
            // The data goes to a temporary file next to the target, which replaces the target
            // only when complete: a failed transfer never destroys an existing file.
            let part = partial_path(local);
            let file = match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part) {
                Ok(file) => file,
                Err(error) => return self.fail(remote, Some(local), error),
            };
            let progress = &mut self.progress;
            let mut last = std::time::Instant::now();
            let outcome = self.sftp.download(remote, &file, self.cancel, &mut |_| {
                if last.elapsed() >= REPORTED {
                    last = std::time::Instant::now();
                    progress(remote);
                }
            });
            drop(file);
            let outcome = outcome.and_then(|bytes| {
                // Never recreate setuid/setgid bits from a remote server.
                let mode = attrs.permissions.unwrap_or(0o644) & 0o1777;
                let _ = portable::set_mode(&part, mode);
                set_local_times(&part, &attrs);
                let placed = portable::put_in_place(&part, local, replace).map(|()| bytes);
                placed.map_err(|error| SftpError::Local(match error.kind() {
                    io::ErrorKind::AlreadyExists => "cíl mezitím vznikl".to_owned(),
                    _ => error.to_string(),
                }))
            });
            match outcome {
                Ok(bytes) => {
                    self.arrived.add(local);
                    if replace {
                        overwritten::note(local);
                    } else {
                        overwritten::anew(local);
                    }
                    self.copied.add(remote, remote_stamp(&attrs));
                    self.result.done += 1;
                    log::log(&self.label, "DOWNLOAD", &format!("{} -> {} ({})", path_text(remote), local.to_string_lossy(), format_bytes(bytes)));
                }
                Err(error) => {
                    let _ = fs::remove_file(&part);
                    if matches!(error, SftpError::Cancelled) {
                        self.result.cancelled = true;
                        log::log(&self.label, "CANCEL", &format!("stahování {}", path_text(remote)));
                    } else {
                        self.fail(remote, Some(local), error);
                    }
                }
            }
        } else {
            self.fail(remote, Some(local), "nepodporovaný typ souboru");
        }
    }

    fn upload(&mut self, local: &Path, remote: &Path) {
        if self.cancelled() {
            return;
        }
        (self.progress)(local);
        let metadata = match fs::symlink_metadata(local) {
            Ok(metadata) => metadata,
            Err(error) => return self.fail(local, Some(remote), error),
        };
        let original = Original::of(local, &metadata);
        let existing = match self.sftp.try_lstat(remote) {
            Ok(existing) => existing,
            Err(error) => return self.fail(local, Some(remote), error),
        };
        if existing.is_some() && !metadata.is_dir() {
            if let Err(error) = self.check_arrived(remote, false) {
                return self.fail(local, Some(remote), error);
            }
        }
        if metadata.is_dir() {
            match existing {
                Some(attrs) if attrs.is_dir() => {}
                Some(_) => return self.fail(local, Some(remote), "cíl existuje a není adresář"),
                None => {
                    if let Err(error) = self.sftp.mkdir(remote, metadata.mode() & 0o7777) {
                        return self.fail(local, Some(remote), error);
                    }
                }
            }
            let children = fs::read_dir(local).and_then(|entries| entries.map(|entry| Ok(entry?.file_name())).collect::<io::Result<Vec<_>>>());
            let mut children = match children {
                Ok(children) => children,
                Err(error) => return self.fail(local, Some(remote), error),
            };
            children.sort();
            for child in children {
                self.upload(&local.join(&child), &remote.join(&child));
                if self.result.cancelled {
                    return;
                }
            }
            let _ = self.sftp.setstat(remote, &times_of(&metadata));
            self.copied.add(local, original);
            self.result.done += 1;
            log::log(&self.label, "MKDIR", &path_text(remote));
        } else if metadata.file_type().is_symlink() {
            if existing.is_some() {
                if !self.overwrite {
                    return self.fail(local, Some(remote), "cíl již existuje");
                }
                if let Err(error) = self.sftp.remove(remote) {
                    return self.fail(local, Some(remote), error);
                }
            }
            let target = match fs::read_link(local) {
                Ok(target) => target,
                Err(error) => return self.fail(local, Some(remote), error),
            };
            match self.sftp.symlink(&target, remote) {
                Ok(()) => {
                    self.arrived.add(remote);
                    self.copied.add(local, original);
                    self.result.done += 1;
                    log::log(&self.label, "UPLOAD", &format!("{} -> {} (symlink)", local.to_string_lossy(), path_text(remote)));
                }
                Err(error) => self.fail(local, Some(remote), error),
            }
        } else if metadata.is_file() {
            let fresh = match &existing {
                Some(attrs) if attrs.is_dir() => return self.fail(local, Some(remote), "cíl je adresář"),
                Some(_) if !self.overwrite => return self.fail(local, Some(remote), "cíl již existuje"),
                Some(_) => false,
                None => true,
            };
            let mut file = match File::open(local) {
                Ok(file) => file,
                Err(error) => return self.fail(local, Some(remote), error),
            };
            let attrs = Attrs {
                permissions: Some(metadata.mode() & 0o777),
                ..Attrs::default()
            };
            // An existing regular file is replaced through a temporary file and an atomic
            // rename, so a failed transfer leaves it intact. Without posix-rename, write
            // access to the directory or for symlinks it is overwritten in place like scp.
            let staged = existing
                .as_ref()
                .filter(|existing| existing.is_file())
                .and_then(|existing| self.stage_upload(remote, existing.permissions.unwrap_or(0o644) & 0o7777));
            let (target, flags) = match &staged {
                Some(part) => (part.as_path(), sftp::OPEN_WRITE | sftp::OPEN_TRUNCATE),
                // It is removed again when it cannot be completed.
                None if fresh => (remote, sftp::OPEN_WRITE | sftp::OPEN_CREATE | sftp::OPEN_EXCLUSIVE),
                None => (remote, sftp::OPEN_WRITE | sftp::OPEN_CREATE | sftp::OPEN_TRUNCATE),
            };
            let progress = &mut self.progress;
            let mut last = std::time::Instant::now();
            let mut outcome = self.sftp.upload(&mut file, target, flags, &attrs, self.cancel, &mut |_| {
                if last.elapsed() >= REPORTED {
                    last = std::time::Instant::now();
                    progress(local);
                }
            });
            // Like `scp -p`: keep modification and access times.
            if outcome.is_ok() {
                let _ = self.sftp.setstat(target, &times_of(&metadata));
            }
            if let (Some(part), Ok(_)) = (&staged, &outcome) {
                if let Err(error) = self.sftp.rename(part, remote) {
                    outcome = Err(error);
                }
            }
            match outcome {
                Ok(bytes) => {
                    self.arrived.add(remote);
                    self.copied.add(local, original);
                    self.result.done += 1;
                    log::log(&self.label, "UPLOAD", &format!("{} -> {} ({})", local.to_string_lossy(), path_text(remote), format_bytes(bytes)));
                }
                Err(error) => {
                    if let Some(part) = &staged {
                        let _ = self.sftp.remove(part);
                    }
                    if matches!(error, SftpError::Cancelled) {
                        self.result.cancelled = true;
                        log::log(&self.label, "CANCEL", &format!("nahrávání {}", local.to_string_lossy()));
                    } else {
                        self.fail(local, Some(remote), error);
                    }
                }
            }
        } else {
            self.fail(local, Some(remote), "nepodporovaný typ souboru");
        }
    }

    fn download_all(&mut self, items: &[PathBuf], dest: &Path) {
        for item in items {
            let Some(name) = item.file_name() else { continue };
            self.download(item, &dest.join(name));
        }
    }

    fn upload_all(&mut self, sources: &[PathBuf], remote_dir: &Path) {
        for source in sources {
            let Some(name) = source.file_name() else { continue };
            self.upload(source, &remote_dir.join(name));
        }
    }

    /// Creates an empty temporary file next to `remote` with the given permissions; `None`
    /// when the server cannot replace files atomically or the directory is not writable.
    fn stage_upload(&mut self, remote: &Path, permissions: u32) -> Option<PathBuf> {
        if !self.sftp.has_extension("posix-rename@openssh.com") {
            return None;
        }
        let part = partial_path(remote);
        let attrs = Attrs {
            permissions: Some(permissions),
            ..Attrs::default()
        };
        let handle = self
            .sftp
            .open(&part, sftp::OPEN_WRITE | sftp::OPEN_CREATE | sftp::OPEN_EXCLUSIVE, &attrs)
            .ok()?;
        let created = self.sftp.close(&handle);
        // The server's umask may have dropped bits; keep the permissions of the replaced file.
        if created.is_err() || self.sftp.setstat(&part, &attrs).is_err() {
            let _ = self.sftp.remove(&part);
            return None;
        }
        Some(part)
    }

    /// With `only_copied` whatever was not copied before stays.
    fn delete(&mut self, remote: &Path, only_copied: bool) {
        if self.cancelled() {
            return;
        }
        (self.progress)(remote);
        let attrs = match self.sftp.lstat(remote) {
            Ok(attrs) => attrs,
            Err(error) => return self.fail(remote, None, error),
        };
        if only_copied && !self.copied.contains(remote, remote_stamp(&attrs)) {
            return self.fail(remote, None, copied::LEFT);
        }
        if attrs.is_dir() {
            let entries = match self.sftp.read_dir(remote) {
                Ok(entries) => entries,
                Err(error) => return self.fail(remote, None, error),
            };
            let errors = self.result.errors.len();
            for entry in entries {
                if !entry.is_safe_name() {
                    self.fail(remote, None, format!("server poslal neplatné jméno „{}“ — přeskočeno", entry.name.to_string_lossy()));
                    continue;
                }
                self.delete(&remote.join(&entry.name), only_copied);
                if self.result.cancelled {
                    return;
                }
            }
            // The reason why it is not empty has been reported already.
            if only_copied && self.result.errors.len() > errors {
                return;
            }
            match self.sftp.rmdir(remote) {
                Ok(()) => {
                    self.result.done += 1;
                    log::log(&self.label, "DELETE", &format!("{}/", path_text(remote)));
                }
                Err(error) => self.fail(remote, None, error),
            }
        } else {
            match self.sftp.remove(remote) {
                Ok(()) => {
                    self.result.done += 1;
                    log::log(&self.label, "DELETE", &path_text(remote));
                }
                Err(error) => self.fail(remote, None, error),
            }
        }
    }
}

fn prepare_local_target(local: &Path, overwrite: bool) -> Result<(), String> {
    match fs::symlink_metadata(local) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            overwritten::anew(local);
            Ok(())
        }
        Err(error) => Err(error.to_string()),
        Ok(_) if !overwrite => Err("cíl již existuje".to_owned()),
        Ok(metadata) if metadata.is_dir() => Err("cíl je adresář".to_owned()),
        Ok(_) => portable::remove_file(local).map(|()| overwritten::note(local)).map_err(|error| error.to_string()),
    }
}

/// Hidden temporary name in the same directory as `target` (so a rename can replace it).
fn partial_path(target: &Path) -> PathBuf {
    target.with_file_name(format!(".salamander-part-{}", crate::sodium::random_hex(6)))
}

fn set_local_times(local: &Path, attrs: &Attrs) {
    let time = |seconds: Option<u32>| seconds.map(|seconds| UNIX_EPOCH + Duration::from_secs(u64::from(seconds)));
    let _ = crate::sys::set_times(local, time(attrs.atime), time(attrs.mtime));
}

fn times_of(metadata: &fs::Metadata) -> Attrs {
    Attrs {
        atime: u32::try_from(metadata.atime()).ok(),
        mtime: u32::try_from(metadata.mtime()).ok(),
        ..Attrs::default()
    }
}

fn run(
    sftp: &mut Sftp,
    label: String,
    root: &Path,
    overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    body: impl FnOnce(&mut Job),
) -> JobResult {
    let mut job = Job {
        sftp,
        label,
        overwrite,
        cancel,
        progress,
        result: JobResult::default(),
        copied: Copied::default(),
        root: root.to_path_buf(),
        arrived: Arrived::default(),
    };
    body(&mut job);
    job.result
}

fn with_session(connection: &Connection, body: impl FnOnce(&mut Sftp) -> JobResult) -> JobResult {
    match connection.session() {
        Ok(mut sftp) => body(&mut sftp),
        Err(error) => {
            let mut result = JobResult::default();
            result.errors.push(crate::model::OpError {
                source: PathBuf::from(connection.label()),
                target: None,
                error,
            });
            result
        }
    }
}

/// Downloads remote files or directory trees into local directory `dest`.
pub fn download(
    connection: &Connection,
    items: &[PathBuf],
    dest: &Path,
    overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    with_session(connection, |sftp| download_with(sftp, connection.label(), items, dest, overwrite, cancel, progress))
}

/// Like [`download`], and when everything has arrived, deletes from the server what was copied.
pub fn move_down(
    connection: &Connection,
    items: &[PathBuf],
    dest: &Path,
    overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    with_session(connection, |sftp| move_down_with(sftp, connection.label(), items, dest, overwrite, cancel, progress))
}

fn move_down_with(
    sftp: &mut Sftp,
    label: String,
    items: &[PathBuf],
    dest: &Path,
    overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    run(sftp, label, dest, overwrite, cancel, progress, |job| {
        job.download_all(items, dest);
        if job.result.errors.is_empty() && !job.cancelled() {
            items.iter().filter(|item| item.file_name().is_some()).for_each(|item| job.delete(item, true));
        }
    })
}

pub fn download_with(
    sftp: &mut Sftp,
    label: String,
    items: &[PathBuf],
    dest: &Path,
    overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    run(sftp, label, dest, overwrite, cancel, progress, |job| job.download_all(items, dest))
}

/// Uploads local files or directory trees into remote directory `remote_dir`.
pub fn upload(
    connection: &Connection,
    sources: &[PathBuf],
    remote_dir: &Path,
    overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    with_session(connection, |sftp| upload_with(sftp, connection.label(), sources, remote_dir, overwrite, cancel, progress))
}

/// Like [`upload`], and when everything has arrived, deletes from the disk what was copied.
pub fn move_up(
    connection: &Connection,
    sources: &[PathBuf],
    remote_dir: &Path,
    overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    with_session(connection, |sftp| move_up_with(sftp, connection.label(), sources, remote_dir, overwrite, cancel, progress))
}

fn move_up_with(
    sftp: &mut Sftp,
    label: String,
    sources: &[PathBuf],
    remote_dir: &Path,
    overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    run(sftp, label, remote_dir, overwrite, cancel, progress, |job| {
        job.upload_all(sources, remote_dir);
        if job.result.errors.is_empty() && !job.cancelled() {
            for source in sources.iter().filter(|source| source.file_name().is_some()) {
                job.result.errors.extend(job.copied.remove(source));
            }
        }
    })
}

pub fn upload_with(
    sftp: &mut Sftp,
    label: String,
    sources: &[PathBuf],
    remote_dir: &Path,
    overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    run(sftp, label, remote_dir, overwrite, cancel, progress, |job| job.upload_all(sources, remote_dir))
}

/// Deletes remote files and directory trees.
pub fn delete(connection: &Connection, items: &[PathBuf], cancel: &AtomicBool, progress: &mut dyn FnMut(&Path)) -> JobResult {
    with_session(connection, |sftp| delete_with(sftp, connection.label(), items, cancel, progress))
}

pub fn delete_with(sftp: &mut Sftp, label: String, items: &[PathBuf], cancel: &AtomicBool, progress: &mut dyn FnMut(&Path)) -> JobResult {
    run(sftp, label, Path::new(""), false, cancel, progress, |job| {
        for item in items {
            job.delete(item, false);
        }
    })
}

/// Downloads one file into a private temporary directory for viewing or opening.
pub fn download_to_temp(connection: &Connection, remote: &Path) -> Result<PathBuf, String> {
    let root = std::env::temp_dir().join(format!("salamander-rs-{}", crate::sys::effective_uid()));
    fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    portable::set_mode(&root, 0o700).map_err(|error| error.to_string())?;
    let dest = root.join(format!("{}-remote-{}", std::process::id(), crate::sodium::random_hex(4)));
    fs::create_dir(&dest).map_err(|error| error.to_string())?;
    let result = download(connection, &[remote.to_path_buf()], &dest, true, &AtomicBool::new(false), &mut |_| {});
    if let Some(error) = result.errors.first() {
        return Err(error.error.clone());
    }
    Ok(dest.join(remote.file_name().unwrap_or_default()))
}

/// Single quick operations on the browsing session, each logged.
pub fn mkdir(connection: &Connection, path: &Path) -> Result<(), String> {
    let result = connection.browse(|sftp| sftp.mkdir(path, 0o755));
    log_result(connection, "MKDIR", &path_text(path), &result);
    result
}

pub fn rename(connection: &Connection, from: &Path, to: &Path) -> Result<(), String> {
    let result = connection.browse(|sftp| {
        if sftp.try_lstat(to)?.is_some() {
            return Err(SftpError::Status {
                code: sftp::STATUS_FAILURE,
                message: "cíl již existuje".to_owned(),
            });
        }
        sftp.rename(from, to)
    });
    log_result(connection, "RENAME", &format!("{} -> {}", path_text(from), path_text(to)), &result);
    result
}

pub fn chmod(connection: &Connection, path: &Path, mode: u32) -> Result<(), String> {
    let attrs = Attrs {
        permissions: Some(mode & 0o7777),
        ..Attrs::default()
    };
    let result = connection.browse(|sftp| sftp.setstat(path, &attrs));
    log_result(connection, "CHMOD", &format!("{:04o} {}", mode & 0o7777, path_text(path)), &result);
    result
}

pub fn create_file(connection: &Connection, path: &Path) -> Result<(), String> {
    let result = connection.browse(|sftp| {
        let handle = sftp.open(path, sftp::OPEN_WRITE | sftp::OPEN_CREATE | sftp::OPEN_EXCLUSIVE, &Attrs { permissions: Some(0o644), ..Attrs::default() })?;
        sftp.close(&handle)
    });
    log_result(connection, "CREATE", &path_text(path), &result);
    result
}

fn log_result(connection: &Connection, action: &str, detail: &str, result: &Result<(), String>) {
    match result {
        Ok(()) => log::log(&connection.label(), action, detail),
        Err(error) => log::log(&connection.label(), "ERROR", &format!("{action} {detail}: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::sftp::tests::local_session;

    fn tree(root: &Path) {
        fs::create_dir_all(root.join("dir/sub")).unwrap();
        fs::write(root.join("dir/a.txt"), "alpha").unwrap();
        fs::write(root.join("dir/sub/b.bin"), vec![7u8; 100_000]).unwrap();
        crate::portable::symlink("a.txt", root.join("dir/link")).unwrap();
        crate::sys::set_times(&root.join("dir/a.txt"), None, Some(UNIX_EPOCH + Duration::from_secs(1_100_000_000))).unwrap();
    }

    #[test]
    fn interrupted_move_deletes_nothing_on_the_server() {
        use crate::remote::{conn::tests::{registered, with_session}, servers::Server};
        let (Some(first), Some(second)) = (local_session(), local_session()) else { return };
        let temp = tempfile::tempdir().unwrap();
        let [remote, local] = ["remote", "local"].map(|name| temp.path().join(name));
        fs::create_dir(&local).unwrap();
        tree(&remote);
        let server = |host: &str| Server { host: host.to_owned(), ..Server::new() };
        let (left, kept) = (registered(&server("a.invalid"), None), registered(&server("b.invalid"), None));
        let (mut first, mut second) = (with_session(&left, first), with_session(&kept, second));
        let no = AtomicBool::new(false);
        let items = [remote.join("dir")];

        // The user connects elsewhere while the files are coming.
        let mut disconnect = |_: &Path| left.disconnect();
        let result = move_down_with(&mut first, "test".to_owned(), &items, &local, true, &no, &mut disconnect);
        assert!(!result.errors.is_empty());
        assert!(remote.join("dir/a.txt").exists() && remote.join("dir/sub/b.bin").exists());

        // Another server goes on.
        let result = move_down_with(&mut second, "test".to_owned(), &items, &local, true, &no, &mut |_| {});
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(!remote.join("dir").exists() && local.join("dir/sub/b.bin").exists());
        kept.disconnect();
    }

    #[test]
    fn upload_download_and_delete_trees() {
        let Some(mut sftp) = local_session() else { return };
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("local");
        let remote = temp.path().join("remote");
        let back = temp.path().join("back");
        for dir in [&local, &remote, &back] {
            fs::create_dir(dir).unwrap();
        }
        tree(&local);
        let no = AtomicBool::new(false);

        let up = upload_with(&mut sftp, "test".to_owned(), &[local.join("dir")], &remote, false, &no, &mut |_| {});
        assert!(up.errors.is_empty(), "{:?}", up.errors);
        assert_eq!(fs::read(remote.join("dir/sub/b.bin")).unwrap().len(), 100_000);
        assert_eq!(fs::read_link(remote.join("dir/link")).unwrap(), Path::new("a.txt"));
        assert_eq!(fs::metadata(remote.join("dir/a.txt")).unwrap().mtime(), 1_100_000_000);

        // Without overwrite existing files are reported, with overwrite replaced.
        fs::write(local.join("dir/a.txt"), "changed").unwrap();
        let again = upload_with(&mut sftp, "test".to_owned(), &[local.join("dir/a.txt")], &remote.join("dir"), false, &no, &mut |_| {});
        assert_eq!(again.errors.len(), 1);
        assert_eq!(fs::read_to_string(remote.join("dir/a.txt")).unwrap(), "alpha");
        let forced = upload_with(&mut sftp, "test".to_owned(), &[local.join("dir/a.txt")], &remote.join("dir"), true, &no, &mut |_| {});
        assert!(forced.errors.is_empty(), "{:?}", forced.errors);
        assert_eq!(fs::read_to_string(remote.join("dir/a.txt")).unwrap(), "changed");

        // Overwriting goes through a temporary file: the replaced file keeps its permissions
        // and nothing is left behind on either side.
        portable::set_mode(&remote.join("dir/a.txt"), 0o640).unwrap();
        fs::write(local.join("dir/a.txt"), "third").unwrap();
        let staged = upload_with(&mut sftp, "test".to_owned(), &[local.join("dir/a.txt")], &remote.join("dir"), true, &no, &mut |_| {});
        assert!(staged.errors.is_empty(), "{:?}", staged.errors);
        assert_eq!(fs::read_to_string(remote.join("dir/a.txt")).unwrap(), "third");
        assert_eq!(fs::metadata(remote.join("dir/a.txt")).unwrap().mode() & 0o777, 0o640);
        fs::write(local.join("dir/a.txt"), "local copy").unwrap();
        let since = overwritten::now();
        let replaced = download_with(&mut sftp, "test".to_owned(), &[remote.join("dir/a.txt")], &local.join("dir"), true, &no, &mut |_| {});
        assert!(replaced.errors.is_empty(), "{:?}", replaced.errors);
        let changed = |path: &Path| overwritten::itself_since(&overwritten::real(path), since);
        assert!(changed(&local.join("dir/a.txt")) && !changed(&local.join("dir")));
        assert_eq!(fs::read_to_string(local.join("dir/a.txt")).unwrap(), "third");
        let leftovers = |dir: &Path| {
            fs::read_dir(dir).unwrap().flatten().filter(|entry| entry.file_name().to_string_lossy().starts_with(".salamander-part")).count()
        };
        assert_eq!(leftovers(&remote.join("dir")) + leftovers(&local.join("dir")), 0);

        let since = overwritten::now();
        let down = download_with(&mut sftp, "test".to_owned(), &[remote.join("dir")], &back, false, &no, &mut |_| {});
        assert!(down.errors.is_empty(), "{:?}", down.errors);
        let back_there = overwritten::real(&back);
        assert!(!overwritten::since(&back_there, since) && overwritten::since(&back_there.join("dir/a.txt"), since));
        assert_eq!(fs::read_to_string(back.join("dir/a.txt")).unwrap(), "third");
        assert_eq!(fs::read(back.join("dir/sub/b.bin")).unwrap(), vec![7u8; 100_000]);
        assert_eq!(fs::read_link(back.join("dir/link")).unwrap(), Path::new("a.txt"));

        let deleted = delete_with(&mut sftp, "test".to_owned(), &[remote.join("dir")], &no, &mut |_| {});
        assert!(deleted.errors.is_empty(), "{:?}", deleted.errors);
        assert!(!remote.join("dir").exists());
        assert!(back.join("dir/sub/b.bin").exists());
    }

    #[test]
    fn names_that_meet_do_not_replace_each_other() {
        let Some(mut sftp) = local_session() else { return };
        let temp = tempfile::tempdir().unwrap();
        let no = AtomicBool::new(false);
        for down in [false, true] {
            let path = |name: &str| temp.path().join(format!("{down}/{name}"));
            for name in ["1/x", "2/x", "3/a", "3/A", "dest/x", "dest/a", "dest/A"] {
                fs::create_dir_all(path(name).parent().unwrap()).unwrap();
                fs::write(path(name), name).unwrap();
            }
            let transfer = if down { move_down_with } else { move_up_with };
            let mut run = |items: &[&str]| {
                let items: Vec<_> = items.iter().map(|name| path(name)).collect();
                transfer(&mut sftp, "test".to_owned(), &items, &path("dest"), true, &no, &mut |_| {}).errors
            };
            let errors = run(&["1/x", "2/x"]);
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!((&errors[0].source, errors[0].error.as_str()), (&path("2/x"), ARRIVED));
            assert_eq!(fs::read_to_string(path("dest/x")).unwrap(), "1/x");
            assert!(path("1/x").exists() && path("2/x").exists());
            // Two files on both sides.
            let errors = run(&["3/a", "3/A"]);
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(fs::read_to_string(path("dest/a")).unwrap(), "3/a");
            assert_eq!(fs::read_to_string(path("dest/A")).unwrap(), "3/A");
        }
    }

    /// Panels can be used while a transfer runs in the background.
    #[test]
    fn unfinished_transfer_leaves_what_has_taken_its_place() {
        let Some(mut sftp) = local_session() else { return };
        let temp = tempfile::tempdir().unwrap();
        let path = |name: &str| temp.path().join(name);
        fs::create_dir(path("dest")).unwrap();
        fs::write(path("x"), vec![1; 5_000_000]).unwrap();
        for replaced in [false, true] {
            for down in [false, true] {
                let cancel = AtomicBool::new(false);
                let transfer = if down { download_with } else { upload_with };
                let mut progress = |_: &Path| {
                    let begun = if down { fs::read_dir(path("dest")).unwrap().count() > 0 } else { path("dest/x").exists() };
                    if begun {
                        if replaced {
                            let _ = fs::remove_file(path("dest/x"));
                            fs::write(path("dest/x"), "other").unwrap();
                        }
                        // A download notices what has appeared when it is complete.
                        cancel.store(!(down && replaced), Ordering::Relaxed);
                    }
                };
                let result = transfer(&mut sftp, "test".to_owned(), &[path("x")], &path("dest"), true, &cancel, &mut progress);
                assert_eq!((result.done, result.cancelled), (0, !(down && replaced)), "{:?}", result.errors);
                assert_eq!(result.errors.len(), usize::from(down && replaced), "{:?}", result.errors);
                assert_eq!(fs::read_to_string(path("dest/x")).ok(), replaced.then(|| "other".to_owned()));
                assert_eq!(fs::read_dir(path("dest")).unwrap().count(), usize::from(replaced));
                let _ = fs::remove_file(path("dest/x"));
            }
        }
        // Nothing is removed when the name has been taken before the beginning.
        fs::write(path("dest/x"), "other").unwrap();
        let mut file = File::open(path("x")).unwrap();
        let flags = sftp::OPEN_WRITE | sftp::OPEN_CREATE | sftp::OPEN_EXCLUSIVE;
        assert!(sftp.upload(&mut file, &path("dest/x"), flags, &Attrs::default(), &AtomicBool::new(false), &mut |_| {}).is_err());
        assert_eq!(fs::read_to_string(path("dest/x")).unwrap(), "other");
    }

    /// Something is added to the source while it is being moved.
    #[test]
    fn move_keeps_what_was_added_meanwhile() {
        let Some(mut sftp) = local_session() else { return };
        let temp = tempfile::tempdir().unwrap();
        let no = AtomicBool::new(false);
        for down in [false, true] {
            let (source, dest) = (temp.path().join(format!("source {down}")), temp.path().join(format!("dest {down}")));
            fs::create_dir(&source).unwrap();
            fs::create_dir(&dest).unwrap();
            tree(&source);
            let mut progress = |path: &Path| {
                if path.ends_with("sub/b.bin") {
                    fs::write(source.join("dir/a.txt"), "changed meanwhile").unwrap();
                    fs::write(source.join("dir/new.txt"), "new").unwrap();
                }
            };
            let items = [source.join("dir")];
            let transfer = if down { move_down_with } else { move_up_with };
            let result = transfer(&mut sftp, "test".to_owned(), &items, &dest, false, &no, &mut progress);
            // What was copied only after the change could go as well.
            for (name, text) in [("dir/a.txt", "changed meanwhile"), ("dir/new.txt", "new")] {
                let copied = fs::read_to_string(dest.join(name)).is_ok_and(|copied| copied == text);
                let left = fs::read_to_string(source.join(name)).is_ok_and(|left| left == text);
                assert!(copied || left, "{name} is lost");
                assert_eq!(left, result.errors.iter().any(|error| error.source == source.join(name)), "{:?}", result.errors);
            }
            assert!(source.join("dir/new.txt").exists());
            assert!(!source.join("dir/sub").exists() && dest.join("dir/sub/b.bin").exists());

            // Without changes nothing is left.
            fs::remove_dir_all(dest.join("dir")).unwrap();
            let result = transfer(&mut sftp, "test".to_owned(), &items, &dest, false, &no, &mut |_| {});
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert!(!source.join("dir").exists());
            assert_eq!(fs::read_to_string(dest.join("dir/new.txt")).unwrap(), "new");
        }
    }
}
