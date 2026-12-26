//! Copying, moving and deleting whole trees between the disk and remote drives.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use super::{Control, Drives, Error, Item, ItemKind, Place, Result, Service};
use crate::attrs::AttrChange;
use crate::archive::{self, JobResult};
use crate::arrived::{self, Arrived};
use crate::copied::Original;
use crate::model::OpError;
use crate::ops::{self, ConflictAction};
use crate::overwritten;
use crate::portable;

/// What a transfer needs from the application.
pub trait Listener {
    /// Bytes of the current file; `total` is 0 when unknown.
    fn progress(&mut self, path: &str, done: u64, total: u64);
    fn conflict(&mut self, source: &str, target: &str) -> ConflictAction;
}

enum End {
    Disk(PathBuf),
    Cloud(Arc<dyn Service>, Place),
}

impl End {
    fn new(drives: &Arc<Drives>, path: &Path) -> Result<End> {
        match Place::parse(path) {
            Some(place) => Ok(End::Cloud(drives.service_of(&place)?, place)),
            None => Ok(End::Disk(path.to_path_buf())),
        }
    }

    fn join(&self, name: &str) -> End {
        match self {
            End::Disk(path) => End::Disk(path.join(name)),
            End::Cloud(service, place) => End::Cloud(Arc::clone(service), place.join(name)),
        }
    }

    /// Another name in the same directory.
    fn renamed(&self, name: &str) -> End {
        match self {
            End::Disk(path) => End::Disk(path.with_file_name(name)),
            End::Cloud(service, place) => {
                let path = super::join(super::split(&place.path).0, name);
                End::Cloud(Arc::clone(service), Place { path, ..place.clone() })
            }
        }
    }

    fn text(&self) -> String {
        match self {
            End::Disk(path) => path.to_string_lossy().into_owned(),
            End::Cloud(_, place) => place.text(),
        }
    }
}

struct Job<'a> {
    moving: bool,
    cancel: &'a AtomicBool,
    listener: &'a mut dyn Listener,
    /// The answer for all further conflicts.
    all: Option<ConflictAction>,
    /// The directory everything goes to.
    root: PathBuf,
    arrived: Arrived,
    /// The answer applies also to what has arrived.
    overwrite_arrived: bool,
    result: JobResult,
}

fn disk_error(error: io::Error) -> Error {
    Error::Other(match error.kind() {
        io::ErrorKind::PermissionDenied => "přístup odepřen".to_owned(),
        io::ErrorKind::NotFound => "neexistuje".to_owned(),
        io::ErrorKind::AlreadyExists => "cíl již existuje".to_owned(),
        _ => error.to_string(),
    })
}

fn disk_item(path: &Path) -> Result<Option<Item>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(disk_error(error)),
    };
    let kind = if metadata.is_dir() {
        ItemKind::Directory
    } else if metadata.is_file() {
        ItemKind::File
    } else {
        ItemKind::Special
    };
    Ok(Some(Item {
        name: path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
        kind,
        size: metadata.len(),
        modified: None,
        mode: None,
        link: None,
    }))
}

/// Tells whether a file is still the one that was transferred.
enum Version {
    Disk(Original),
    Cloud(String),
}

/// What is in the target directory, asked for once instead of for every file.
struct Existing {
    names: HashMap<String, ItemKind>,
    ignores_case: bool,
}

impl Existing {
    fn key(&self, name: &str) -> String {
        if self.ignores_case { name.to_lowercase() } else { name.to_owned() }
    }

    fn get(&self, name: &str) -> Option<ItemKind> {
        self.names.get(&self.key(name)).copied()
    }
}

impl<'a> Job<'a> {
    fn new(moving: bool, root: &Path, cancel: &'a AtomicBool, listener: &'a mut dyn Listener) -> Job<'a> {
        Job {
            moving,
            cancel,
            listener,
            all: None,
            root: root.to_path_buf(),
            arrived: Arrived::default(),
            overwrite_arrived: false,
            result: JobResult::default(),
        }
    }

    fn check_cancel(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) { Err(Error::Cancelled) } else { Ok(()) }
    }

    /// Records a failure of one item. Only a cancel ends the whole job.
    fn note(&mut self, source: &End, target: Option<&End>, error: Error) -> Result<()> {
        if error == Error::Cancelled {
            return Err(error);
        }
        self.result.errors.push(OpError {
            source: PathBuf::from(source.text()),
            target: target.map(|target| PathBuf::from(target.text())),
            error: error.to_string(),
        });
        Ok(())
    }

    fn item(&self, end: &End) -> Result<Option<Item>> {
        match end {
            End::Disk(path) => disk_item(path),
            End::Cloud(service, place) => service.stat(&place.path, self.cancel),
        }
    }

    fn children(&self, end: &End) -> Result<Vec<Item>> {
        match end {
            End::Disk(path) => {
                let mut items = Vec::new();
                for entry in fs::read_dir(path).map_err(disk_error)? {
                    let entry = entry.map_err(disk_error)?;
                    if entry.file_name().to_str().is_none() {
                        return Err(Error::Other(format!("{}: jméno není v UTF-8", entry.path().to_string_lossy())));
                    }
                    items.extend(disk_item(&entry.path())?);
                }
                items.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(items)
            }
            End::Cloud(service, place) => service.list(&place.path, self.cancel),
        }
    }

    /// `Existing` of a directory; `new` was just created and is empty.
    fn existing(&self, directory: &End, new: bool) -> Result<Option<Existing>> {
        let End::Cloud(service, place) = directory else { return Ok(None) };
        let mut existing = Existing { names: HashMap::new(), ignores_case: service.ignores_case() };
        if !new {
            for item in service.list(&place.path, self.cancel)? {
                let key = existing.key(&item.name);
                existing.names.insert(key, item.kind);
            }
        }
        Ok(Some(existing))
    }

    /// Whether the target is there, or could be, because this job has put it there.
    fn has_arrived(&self, target: &End) -> bool {
        self.arrived.has(Path::new(&target.text()), &self.root, |directory, name| match target {
            End::Disk(_) => arrived::listed(directory, name),
            End::Cloud(service, _) => !service.ignores_case(),
        })
    }

    /// Asks what to do with a file that exists; the answer is about this one only.
    fn replace(&mut self, source: &End, target: &End) -> Result<ConflictAction> {
        let arrived = self.has_arrived(target);
        let action = match self.all {
            Some(action) if !arrived || self.overwrite_arrived || action != ConflictAction::OverwriteAll => action,
            _ => {
                let action = self.listener.conflict(&source.text(), &target.text());
                self.overwrite_arrived |= arrived && action == ConflictAction::OverwriteAll;
                action
            }
        };
        let one = match action {
            ConflictAction::Overwrite | ConflictAction::Skip | ConflictAction::KeepBoth => return Ok(action),
            ConflictAction::OverwriteAll => ConflictAction::Overwrite,
            ConflictAction::SkipAll => ConflictAction::Skip,
            ConflictAction::KeepBothAll => ConflictAction::KeepBoth,
            ConflictAction::Abort => return Err(Error::Cancelled),
        };
        self.all = Some(action);
        Ok(one)
    }

    /// The first unused name like `name (2).txt` next to `target`.
    fn unused(&self, target: &End, item: &Item) -> Result<End> {
        for name in ops::numbered_names(&item.name, item.kind == ItemKind::Directory) {
            let other = target.renamed(&name);
            if self.item(&other)?.is_none() {
                return Ok(other);
            }
        }
        super::other("nenašlo se volné jméno")
    }

    /// Two accounts may lead to the same drive. A file moved onto itself would then be lost,
    /// and paths cannot tell, because equal names on Google Drive get a number in each account.
    fn check_accounts(&self, source: &End, target: &End) -> Result<()> {
        if let (End::Cloud(service, from), End::Cloud(other, to)) = (source, target) {
            if from.kind == to.kind && !from.same_account(to) && service.identity(self.cancel)? == other.identity(self.cancel)? {
                return Err(Error::Other(format!(
                    "účty „{}“ a „{}“ vedou do stejného úložiště; otevřete oba panely přes jeden z nich",
                    from.account, to.account
                )));
            }
        }
        Ok(())
    }

    /// One computer may offer the same files by more protocols. A file moved onto itself would
    /// then be lost, and the servers have nothing in common that would tell.
    fn check_servers(&self, source: &End, item: &Item, target: &End) -> Result<()> {
        let (End::Cloud(_, from), End::Cloud(service, to)) = (source, target) else { return Ok(()) };
        if from.kind.protocol().is_none() || to.kind.protocol().is_none() || from.same_account(to) {
            return Ok(());
        }
        match service.stat(&to.path, self.cancel)? {
            Some(old) if (old.size, old.modified) == (item.size, item.modified) => {
                super::other("cíl má stejnou velikost i čas a může to být týž soubor na stejném serveru; zdroj proto zůstal")
            }
            _ => Ok(()),
        }
    }

    /// The same for a directory, whose copy in itself would never end: puts a directory with
    /// an unused name into the target and looks whether it has appeared in the source.
    fn check_overlap(&self, source: &End, item: &Item, directory: &End, existing: Option<&Existing>) -> Result<()> {
        let (End::Cloud(service, from), End::Cloud(target_service, to)) = (source, directory) else { return Ok(()) };
        if item.kind != ItemKind::Directory || from.kind.protocol().is_none() || to.kind.protocol().is_none() || from.same_account(to) {
            return Ok(());
        }
        let present = existing.and_then(|existing| existing.get(&item.name));
        let to = if present == Some(ItemKind::Directory) { to.join(&item.name) } else { to.clone() };
        let mut random = [0; 6];
        getrandom::fill(&mut random).map_err(|error| Error::Other(error.to_string()))?;
        let name = format!(".salamander-check-{}", super::hex(&random));
        let mark = to.join(&name);
        target_service.create_directory(&mark.path, None, self.cancel)?;
        let mut found = false;
        let walked = walk(&**service, from, true, self.cancel, &mut |_, item| {
            found |= item.as_ref().is_ok_and(|item| item.name == name);
            !found
        });
        // Also after a cancel.
        let removed = target_service.delete(&mark.path, None, &AtomicBool::new(false));
        walked?;
        removed?;
        if found { super::other("složku nelze umístit do ní samotné") } else { Ok(()) }
    }

    /// Copies or moves one item into `directory`. Returns whether all of it arrived.
    fn transfer(&mut self, source: &End, item: &Item, directory: &End, existing: Option<&Existing>) -> Result<bool> {
        self.check_cancel()?;
        let target = directory.join(&item.name);
        match self.try_transfer(source, item, &target, existing) {
            Ok(complete) => Ok(complete),
            Err(error) => self.note(source, Some(&target), error).map(|()| false),
        }
    }

    fn try_transfer(&mut self, source: &End, item: &Item, target: &End, existing: Option<&Existing>) -> Result<bool> {
        self.listener.progress(&source.text(), 0, item.size);
        if matches!(target, End::Disk(_)) {
            let single = portable::is_single_name(std::ffi::OsStr::new(&item.name));
            if !single || !portable::is_valid_name(&item.name) {
                return super::other("jméno není v tomto systému povolené");
            }
        }
        let mut present = match existing {
            // The list is from the beginning.
            Some(existing) if !self.arrived.may_be(Path::new(&target.text())) => existing.get(&item.name),
            _ => self.item(target)?.map(|item| item.kind),
        };
        let mut target = target;
        let another;
        let same_account = match (source, target) {
            (End::Cloud(service, from), End::Cloud(_, to)) if from.same_account(to) => Some((service, from, to)),
            _ => None,
        };
        if let Some((service, from, to)) = same_account {
            let key = |path: &str| if service.ignores_case() { path.to_lowercase() } else { path.to_owned() };
            let canonical = |path: &str, follow| service.canonical(path, follow, self.cancel).map(|path| key(&path));
            let (from_key, to_key) = (canonical(&from.path, false)?, canonical(&to.path, false)?);
            if from_key == to_key {
                if self.moving {
                    return super::other("zdroj a cíl jsou stejné");
                }
                // A copy next to the original.
                another = self.unused(target, item)?;
                return self.put(source, item, &another, None);
            }
            // An upload goes through a link, which may lead to the source.
            if (item.kind, present) == (ItemKind::File, Some(ItemKind::File)) && canonical(&from.path, true)? == canonical(&to.path, true)? {
                return super::other("zdroj a cíl jsou stejné");
            }
            let is_inside = || item.kind == ItemKind::Directory && service.is_inside(&to.path, &from.path, self.cancel).unwrap_or(true);
            if to_key.starts_with(&format!("{from_key}/")) || is_inside() {
                return super::other("složku nelze umístit do ní samotné");
            }
            if self.moving && present.is_none() {
                match service.rename(&from.path, &to.path, self.cancel) {
                    Ok(()) => {
                        self.arrived.add(Path::new(&target.text()));
                        self.result.done += 1;
                        return Ok(true);
                    }
                    // To another disk of the server it has to go as a copy.
                    Err(Error::Status(super::RENAME_FAILED, _)) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        if item.kind == ItemKind::File && present == Some(ItemKind::File) {
            match self.replace(source, target)? {
                ConflictAction::Overwrite => {}
                ConflictAction::KeepBoth => {
                    another = self.unused(target, item)?;
                    target = &another;
                    present = None;
                }
                _ => return Ok(false),
            }
        }
        self.put(source, item, target, present)
    }

    /// The user has already agreed to replace what is `present`.
    fn put(&mut self, source: &End, item: &Item, target: &End, present: Option<ItemKind>) -> Result<bool> {
        match (item.kind, present) {
            (ItemKind::Directory, None | Some(ItemKind::Directory)) => self.directory(source, item, target, present.is_none()),
            (ItemKind::Directory, Some(_)) => super::other("cíl existuje a není složka"),
            (ItemKind::DirectoryLink, _) => super::other("odkaz na složku nejde kopírovat"),
            (_, Some(ItemKind::Directory | ItemKind::DirectoryLink)) => super::other("cíl je složka"),
            (ItemKind::Special, _) => super::other("tuto položku nejde kopírovat"),
            (ItemKind::File, present) => {
                if self.moving && present.is_some() {
                    self.check_servers(source, item, target)?;
                }
                let version = if self.moving { Some(self.version(source)?) } else { None };
                self.file(source, item, target, present.is_some())?;
                self.arrived.add(Path::new(&target.text()));
                if let End::Disk(path) = target {
                    if present.is_some() { overwritten::note(path) } else { overwritten::anew(path) }
                }
                if let Some(version) = version {
                    self.delete_source(source, &version)?;
                }
                self.result.done += 1;
                Ok(true)
            }
        }
    }

    fn directory(&mut self, source: &End, item: &Item, target: &End, new: bool) -> Result<bool> {
        if let End::Cloud(service, place) = source {
            // Moving would delete files elsewhere, and a link upwards would never end.
            if service.is_alias(&place.path, self.moving, self.cancel)? {
                return super::other("na serveru je to odkaz na jinou složku, nebo na ni vede odkaz vedle ní; takovou složku nejde přenést");
            }
        }
        if new {
            match target {
                End::Disk(path) => fs::create_dir(path).map(|()| overwritten::anew(path)).map_err(disk_error)?,
                End::Cloud(service, place) => service.create_directory(&place.path, item.mode, self.cancel)?,
            }
            self.arrived.add(Path::new(&target.text()));
        } else if let End::Disk(path) = target {
            overwritten::note(path);
        }
        let children = self.children(source)?;
        let existing = self.existing(target, new)?;
        let mut complete = true;
        for child in children {
            complete &= self.transfer(&source.join(&child.name), &child, target, existing.as_ref())?;
        }
        if self.moving && complete {
            self.delete_source_directory(source)?;
        }
        self.result.done += 1;
        Ok(complete)
    }

    fn version(&self, source: &End) -> Result<Version> {
        match source {
            End::Disk(path) => Original::at(path).map(Version::Disk).map_err(disk_error),
            End::Cloud(service, place) => service.version(&place.path, self.cancel).map(Version::Cloud),
        }
    }

    /// Removes a file that was moved, unless it has changed since it had `version`.
    fn delete_source(&self, source: &End, version: &Version) -> Result<()> {
        match (source, version) {
            (End::Cloud(service, place), Version::Cloud(version)) => service.delete(&place.path, Some(version), self.cancel),
            (End::Disk(path), Version::Disk(version)) if version.is_same(&Original::at(path).map_err(disk_error)?) => {
                fs::remove_file(path).map_err(disk_error)
            }
            _ => super::other(super::CHANGED),
        }
    }

    /// Removes a directory whose content was moved, unless something has been added meanwhile.
    fn delete_source_directory(&self, source: &End) -> Result<()> {
        match source {
            End::Disk(path) => fs::remove_dir(path).map_err(disk_error),
            End::Cloud(service, place) => {
                let version = service.version(&place.path, self.cancel)?;
                if !service.list(&place.path, self.cancel)?.is_empty() {
                    return super::other("do složky mezitím něco přibylo, proto zůstala na místě");
                }
                service.delete(&place.path, Some(&version), self.cancel)
            }
        }
    }

    /// Reports the progress of one file.
    fn control<R>(&mut self, name: &str, total: u64, body: impl FnOnce(&mut Control) -> R) -> R {
        let listener = &mut *self.listener;
        body(&mut Control { cancel: self.cancel, expected: "", progress: &mut |done| listener.progress(name, done, total) })
    }

    fn file(&mut self, source: &End, item: &Item, target: &End, replace: bool) -> Result<()> {
        let name = source.text();
        match (source, target) {
            (End::Cloud(service, place), End::Disk(path)) => {
                // The data goes next to the target and replaces it only when complete.
                let part = partial(path)?;
                let received = self.control(&name, item.size, |control| service.download(&place.path, &part, control));
                let finished = received.and_then(|()| {
                    if let Some(modified) = item.modified.and_then(|seconds| u64::try_from(seconds).ok()) {
                        let _ = crate::sys::set_times(&part, None, Some(UNIX_EPOCH + Duration::from_secs(modified)));
                    }
                    portable::put_in_place(&part, path, replace).map_err(disk_error)
                });
                if finished.is_err() {
                    let _ = fs::remove_file(&part);
                }
                finished
            }
            (End::Disk(path), End::Cloud(service, place)) => {
                self.control(&name, item.size, |control| service.upload(path, &place.path, replace, item.mode, control)).map(drop)
            }
            (End::Cloud(from, from_place), End::Cloud(to, to_place)) => {
                let directory = archive::private_temp_dir().map_err(Error::Other)?;
                let file = directory.join("data");
                let copied = self.control(&name, item.size, |control| from.download(&from_place.path, &file, control)).and_then(|()| {
                    if let Some(modified) = item.modified.and_then(|seconds| u64::try_from(seconds).ok()) {
                        let _ = crate::sys::set_times(&file, None, Some(UNIX_EPOCH + Duration::from_secs(modified)));
                    }
                    self.control(&name, item.size, |control| to.upload(&file, &to_place.path, replace, item.mode, control))
                });
                let _ = fs::remove_dir_all(&directory);
                copied.map(drop)
            }
            (End::Disk(_), End::Disk(_)) => super::other("tuto operaci dělá jiná část programu"),
        }
    }

    fn change_item(&mut self, service: &Arc<dyn Service>, place: &Place, item: &Item, change: &AttrChange) -> Result<()> {
        self.check_cancel()?;
        let end = End::Cloud(service.clone(), place.clone());
        self.listener.progress(&place.text(), 0, 0);
        // A link would change what it leads to.
        if item.link.is_some() || matches!(item.kind, ItemKind::DirectoryLink | ItemKind::Special) {
            return Ok(());
        }
        let is_directory = item.kind == ItemKind::Directory;
        if change.recursive && is_directory {
            let refused = match service.is_alias(&place.path, false, self.cancel) {
                Ok(false) => None,
                Ok(true) => Some(Error::Other("na serveru je to odkaz na jinou složku".to_owned())),
                Err(error) => Some(error),
            };
            if let Some(error) = refused {
                return self.note(&end, None, error);
            }
        }
        // Unknown permissions would lose the bits that are to stay.
        let old = item.mode.unwrap_or(if is_directory { 0o755 } else { 0o644 });
        let mode = change.mode.map(|mode| mode.apply(old, is_directory));
        let modified = change.modified.map(|time| match time.duration_since(UNIX_EPOCH) {
            Ok(after) => after.as_secs() as i64,
            Err(before) => -(before.duration().as_secs() as i64),
        });
        // Its content could not be reached after the owner has lost access.
        let closes = mode.is_some_and(|mode| mode & 0o500 != 0o500);
        for own in [!closes, closes] {
            if own {
                match service.set_attributes(&place.path, mode, modified, self.cancel) {
                    Ok(()) => self.result.done += 1,
                    Err(error) => self.note(&end, None, error)?,
                }
            } else if change.recursive && is_directory {
                match service.list(&place.path, self.cancel) {
                    Ok(items) => {
                        for item in items {
                            self.change_item(service, &place.join(&item.name), &item, change)?;
                        }
                    }
                    Err(error) => self.note(&end, None, error)?,
                }
            }
        }
        Ok(())
    }

    fn finish(mut self, result: Result<()>) -> JobResult {
        self.result.cancelled |= result.is_err();
        self.result
    }
}

/// An unused hidden name in the directory of `target`.
fn partial(target: &Path) -> Result<PathBuf> {
    let mut random = [0; 6];
    getrandom::fill(&mut random).map_err(|error| Error::Other(error.to_string()))?;
    Ok(target.with_file_name(format!(".salamander-part-{}", super::hex(&random))))
}

/// Copies or moves `sources` into `directory`; at least one side is a remote drive.
pub fn run(
    drives: &Arc<Drives>,
    moving: bool,
    sources: &[PathBuf],
    directory: &Path,
    cancel: &AtomicBool,
    listener: &mut dyn Listener,
) -> JobResult {
    let mut job = Job::new(moving, directory, cancel, listener);
    let mut body = || -> Result<()> {
        let start = End::new(drives, directory).and_then(|end| match job.item(&end)?.map(|item| item.kind) {
            Some(ItemKind::Directory | ItemKind::DirectoryLink) => Ok((job.existing(&end, false)?, end)),
            Some(_) => super::other("cíl není složka"),
            None => super::other("cílová složka neexistuje"),
        });
        let (existing, target) = match start {
            Ok(start) => start,
            Err(error) => return job.note(&End::Disk(directory.to_path_buf()), None, error),
        };
        for path in sources {
            let found = End::new(drives, path).and_then(|end| {
                job.check_accounts(&end, &target)?;
                let item = job.item(&end)?.ok_or_else(|| Error::Other("neexistuje".to_owned()))?;
                job.check_overlap(&end, &item, &target, existing.as_ref())?;
                Ok((end, item))
            });
            match found {
                Ok((source, item)) if !item.name.is_empty() => {
                    job.transfer(&source, &item, &target, existing.as_ref())?;
                }
                Ok((source, _)) => job.note(&source, None, Error::Other("celé úložiště nelze přenést najednou".to_owned()))?,
                Err(error) => job.note(&End::Disk(path.clone()), None, error)?,
            }
        }
        Ok(())
    };
    let result = body();
    drives.forget_space();
    job.finish(result)
}

/// Creates a directory or an empty file.
pub fn create(service: &dyn Service, path: &str, directory: bool, cancel: &AtomicBool) -> Result<()> {
    if directory {
        return service.create_directory(path, None, cancel);
    }
    let temporary = archive::private_temp_dir().map_err(Error::Other)?;
    let empty = temporary.join("data");
    let created = fs::File::create(&empty).map_err(|error| Error::Other(error.to_string())).and_then(|_| {
        service.upload(&empty, path, false, None, &mut Control { cancel, expected: "", progress: &mut |_| {} }).map(drop)
    });
    let _ = fs::remove_dir_all(&temporary);
    created
}

/// Replaces the file `target` by the local file `source` if it still has the version `expected`;
/// otherwise the error is [`super::VERSION_CHANGED`]. An empty version is not checked.
/// Returns the version of what was saved, empty when it is not known.
pub fn save(
    drives: &Arc<Drives>,
    source: &Path,
    target: &Place,
    expected: &str,
    cancel: &AtomicBool,
    listener: &mut dyn Listener,
) -> Result<String> {
    let service = drives.service_of(target)?;
    if !expected.is_empty() && service.version(&target.path, cancel)? != expected {
        return super::other(super::VERSION_CHANGED);
    }
    let total = fs::metadata(source).map_or(0, |metadata| metadata.len());
    let name = target.text();
    let mut progress = |done| listener.progress(&name, done, total);
    service.upload(source, &target.path, true, None, &mut Control { cancel, expected, progress: &mut progress })
}

/// Deletes `sources`, all of them on remote drives.
pub fn delete(drives: &Arc<Drives>, sources: &[PathBuf], cancel: &AtomicBool, listener: &mut dyn Listener) -> JobResult {
    let mut job = Job::new(false, Path::new(""), cancel, listener);
    let mut body = || -> Result<()> {
        for path in sources {
            job.check_cancel()?;
            job.listener.progress(&path.to_string_lossy(), 0, 0);
            let deleted = match End::new(drives, path) {
                Ok(End::Cloud(service, place)) => service.delete(&place.path, None, cancel),
                Ok(End::Disk(_)) => super::other("není ve vzdáleném úložišti"),
                Err(error) => Err(error),
            };
            match deleted {
                Ok(()) => job.result.done += 1,
                Err(error) => job.note(&End::Disk(path.clone()), None, error)?,
            }
        }
        Ok(())
    };
    let result = body();
    drives.forget_space();
    job.finish(result)
}

/// Changes the permissions and the time of `sources`, all of them on remote drives.
pub fn set_attributes(
    drives: &Arc<Drives>,
    sources: &[PathBuf],
    change: &AttrChange,
    cancel: &AtomicBool,
    listener: &mut dyn Listener,
) -> JobResult {
    let mut job = Job::new(false, Path::new(""), cancel, listener);
    let mut body = || -> Result<()> {
        for path in sources {
            let found = End::new(drives, path).and_then(|end| {
                let item = job.item(&end)?.ok_or_else(|| Error::Other("neexistuje".to_owned()))?;
                Ok((end, item))
            });
            match found {
                Ok((End::Cloud(service, place), item)) => job.change_item(&service, &place, &item, change)?,
                Ok((end, _)) => job.note(&end, None, Error::Other("není ve vzdáleném úložišti".to_owned()))?,
                Err(error) => job.note(&End::Disk(path.clone()), None, error)?,
            }
        }
        Ok(())
    };
    let result = body();
    job.finish(result)
}

/// Visits everything under `start`, hidden entries and what is in them only with `hidden`;
/// `visit` returns false to stop.
pub fn walk(
    service: &dyn Service,
    start: &Place,
    hidden: bool,
    cancel: &AtomicBool,
    visit: &mut dyn FnMut(&Place, &Result<Item>) -> bool,
) -> Result<()> {
    let mut waiting = vec![start.clone()];
    while let Some(directory) = waiting.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        // A link upwards would never end.
        let items = match service.is_alias(&directory.path, false, cancel) {
            Ok(true) if directory != *start => continue,
            Ok(_) | Err(Error::Cancelled) => service.list(&directory.path, cancel),
            Err(error) => Err(error),
        };
        let items = match items {
            Ok(items) => items,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) => {
                if !visit(&directory, &Err(error)) {
                    return Ok(());
                }
                continue;
            }
        };
        for item in items {
            if !hidden && item.name.starts_with('.') {
                continue;
            }
            let place = directory.join(&item.name);
            let is_directory = item.kind == ItemKind::Directory;
            if !visit(&place, &Ok(item)) {
                return Ok(());
            }
            if is_directory {
                waiting.push(place);
            }
        }
    }
    Ok(())
}
