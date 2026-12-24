//! Directory synchronization: compares two trees, of which one may be on an SFTP server,
//! proposes what to copy and delete, and carries it out.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::archive::JobResult;
use crate::model::{EntryKind, OpError};
use crate::ops::{self, ConflictAction, Op, OpEvent, OpKind, Outcome};
use crate::portable::{self, MetadataExt};
use crate::remote::conn::Connection;
use crate::remote::sftp::{Attrs, Sftp};
use crate::remote::{log, path_text, transfer};

/// Filesystems and SFTP store times with different precision.
const TIME_TOLERANCE: Duration = Duration::from_secs(2);

/// One of the synchronized directories.
#[derive(Clone)]
pub enum Place {
    Local(PathBuf),
    Remote { connection: Arc<Connection>, path: PathBuf },
}

impl Place {
    pub fn is_remote(&self) -> bool {
        matches!(self, Place::Remote { .. })
    }

    pub fn label(&self) -> String {
        match self {
            Place::Local(path) => path.to_string_lossy().into_owned(),
            Place::Remote { connection, path } => format!("{}:{}", connection.label(), path.to_string_lossy()),
        }
    }

    fn open(&self) -> Result<Access<'_>, String> {
        Ok(match self {
            Place::Local(path) => Access::Local(path),
            Place::Remote { connection, path } => Access::Remote {
                sftp: Box::new(connection.session()?),
                label: connection.label(),
                path,
            },
        })
    }
}

/// A directory ready to be read and written.
enum Access<'a> {
    Local(&'a Path),
    Remote { sftp: Box<Sftp>, label: String, path: &'a Path },
}

impl Access<'_> {
    fn root(&self) -> &Path {
        match self {
            Access::Local(path) => path,
            Access::Remote { path, .. } => path,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Meta {
    pub kind: EntryKind,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub mode: u32,
}

impl Meta {
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Directory
    }

    fn of_metadata(metadata: &fs::Metadata) -> Meta {
        let kind = metadata.file_type();
        Meta {
            kind: if kind.is_symlink() {
                EntryKind::Symlink
            } else if kind.is_dir() {
                EntryKind::Directory
            } else if kind.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            },
            size: metadata.len(),
            modified: metadata.modified().ok(),
            mode: metadata.mode(),
        }
    }

    fn of_attrs(attrs: &Attrs) -> Meta {
        Meta {
            kind: if attrs.is_dir() {
                EntryKind::Directory
            } else if attrs.is_symlink() {
                EntryKind::Symlink
            } else if attrs.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            },
            size: attrs.size.unwrap_or(0),
            modified: attrs.mtime.map(|seconds| UNIX_EPOCH + Duration::from_secs(u64::from(seconds))),
            mode: attrs.permissions.unwrap_or(0o644),
        }
    }

    fn unchanged(&self, now: &Meta) -> bool {
        self.kind == now.kind && self.size == now.size && time_order(self.modified, now.modified).is_eq()
    }
}

/// Times closer than the tolerance, or unknown ones, are equal.
fn time_order(left: Option<SystemTime>, right: Option<SystemTime>) -> std::cmp::Ordering {
    let (Some(left), Some(right)) = (left, right) else {
        return std::cmp::Ordering::Equal;
    };
    let difference = left.duration_since(right).unwrap_or_else(|error| error.duration());
    if difference <= TIME_TOLERANCE {
        std::cmp::Ordering::Equal
    } else {
        left.cmp(&right)
    }
}

/// Everything found under one of the directories.
#[derive(Default)]
struct Tree {
    /// Keyed by the path used for pairing with the other side.
    entries: BTreeMap<PathBuf, Found>,
    /// Paths about which nothing certain is known, so nothing in them may be changed.
    blocked: BTreeMap<PathBuf, String>,
    /// Directories containing something that was left out of `entries` on purpose.
    partial: Vec<PathBuf>,
}

struct Found {
    /// Relative path as spelled on this side.
    path: PathBuf,
    meta: Meta,
}

pub struct Options {
    pub hidden: bool,
    /// Compare the contents of files with equal sizes; local directories only.
    pub content: bool,
}

fn list(access: &mut Access, relative: &Path) -> Result<Vec<(OsString, Meta, bool)>, String> {
    let is_hidden = |name: &OsStr| name.to_string_lossy().starts_with('.');
    match access {
        Access::Local(root) => {
            let mut entries = Vec::new();
            for entry in fs::read_dir(root.join(relative)).map_err(|error| error.to_string())? {
                // A half-read directory must not look as if the rest was deleted.
                let entry = entry.map_err(|error| error.to_string())?;
                let metadata = entry.metadata().map_err(|error| error.to_string())?;
                let hidden = is_hidden(&entry.file_name())
                    || crate::sys::is_hidden_attribute(crate::sys::attributes_of(&metadata));
                entries.push((entry.file_name(), Meta::of_metadata(&metadata), hidden));
            }
            Ok(entries)
        }
        Access::Remote { sftp, path, .. } => {
            let entries = sftp.read_dir(&path.join(relative)).map_err(|error| error.to_string())?;
            if entries.iter().any(|entry| !entry.is_safe_name()) {
                return Err("server poslal neplatné jméno souboru".to_owned());
            }
            Ok(entries
                .into_iter()
                .map(|entry| {
                    let hidden = is_hidden(&entry.name);
                    (entry.name, Meta::of_attrs(&entry.attrs), hidden)
                })
                .collect())
        }
    }
}

fn scan(
    access: &mut Access,
    options: &Options,
    ignore_case: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Result<Tree, String> {
    let mut tree = Tree::default();
    let mut pending = vec![(PathBuf::new(), PathBuf::new())];
    while let Some((relative, dir_key)) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err("zrušeno".to_owned());
        }
        progress(&access.root().join(&relative));
        let entries = match list(access, &relative) {
            Ok(entries) => entries,
            // Without the top directory there is nothing to compare.
            Err(error) if relative.as_os_str().is_empty() => {
                return Err(format!("{}: {error}", access.root().to_string_lossy()));
            }
            Err(error) => {
                tree.blocked.insert(dir_key, format!("nelze přečíst: {error}"));
                continue;
            }
        };
        for (name, meta, hidden) in entries {
            if hidden && !options.hidden {
                tree.partial.push(dir_key.clone());
                continue;
            }
            let key = dir_key.join(if ignore_case {
                OsString::from(name.to_string_lossy().to_lowercase())
            } else {
                name.clone()
            });
            let path = relative.join(&name);
            if tree.entries.contains_key(&key) {
                tree.blocked.insert(key, "jména se liší jen velikostí písmen".to_owned());
                continue;
            }
            match meta.kind {
                EntryKind::Directory => pending.push((path.clone(), key.clone())),
                EntryKind::File => {}
                EntryKind::Symlink => {
                    tree.blocked.insert(key.clone(), "symbolické odkazy se nesynchronizují".to_owned());
                }
                EntryKind::Other | EntryKind::Parent => {
                    tree.blocked.insert(key.clone(), "zvláštní soubor".to_owned());
                }
            }
            tree.entries.insert(key, Found { path, meta });
        }
    }
    Ok(tree)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum State {
    OnlyLeft,
    OnlyRight,
    LeftNewer,
    RightNewer,
    /// Same time, but other size or content: it is not known which one is right.
    Different,
    /// Left out, with the reason.
    Skipped(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Nothing,
    ToRight,
    ToLeft,
    DeleteLeft,
    DeleteRight,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// The newer version wins and nothing is deleted.
    Both,
    /// Adds what is missing or older on the right.
    ToRight,
    ToLeft,
    /// Makes the right side the same as the left one, including deletions.
    MirrorRight,
    MirrorLeft,
}

/// A difference between the two sides.
#[derive(Clone, Debug)]
pub struct Item {
    pub path: PathBuf,
    pub left: Option<Meta>,
    pub right: Option<Meta>,
    pub state: State,
    pub action: Action,
    /// A directory with content that was not compared; it must not be deleted.
    partial: bool,
}

impl Item {
    pub fn is_dir(&self) -> bool {
        self.left.or(self.right).is_some_and(|meta| meta.is_dir())
    }

    pub fn allowed(&self) -> Vec<Action> {
        match self.state {
            State::OnlyLeft => vec![Action::ToRight, Action::Nothing, Action::DeleteLeft],
            State::OnlyRight => vec![Action::ToLeft, Action::Nothing, Action::DeleteRight],
            State::Skipped(_) => vec![Action::Nothing],
            _ => vec![Action::ToRight, Action::Nothing, Action::ToLeft],
        }
    }

    fn default_action(&self, mode: Mode) -> Action {
        match (mode, &self.state) {
            (_, State::Skipped(_)) => Action::Nothing,
            (Mode::Both, State::OnlyLeft | State::LeftNewer) => Action::ToRight,
            (Mode::Both, State::OnlyRight | State::RightNewer) => Action::ToLeft,
            (Mode::Both, State::Different) => Action::Nothing,
            (Mode::ToRight, State::OnlyRight | State::RightNewer) => Action::Nothing,
            (Mode::ToLeft, State::OnlyLeft | State::LeftNewer) => Action::Nothing,
            (Mode::MirrorRight, State::OnlyRight) => Action::DeleteRight,
            (Mode::MirrorLeft, State::OnlyLeft) => Action::DeleteLeft,
            (Mode::ToRight | Mode::MirrorRight, _) => Action::ToRight,
            (Mode::ToLeft | Mode::MirrorLeft, _) => Action::ToLeft,
        }
    }
}

pub fn apply_mode(items: &mut [Item], mode: Mode) {
    for item in items {
        item.action = item.default_action(mode);
    }
}

/// Changes one action. A directory takes its content along, and directories around the item
/// are adjusted: they must exist for a copied item and stay for one that is not deleted.
pub fn set_action(items: &mut [Item], index: usize, action: Action) {
    if !items[index].allowed().contains(&action) {
        return;
    }
    items[index].action = action;
    let path = items[index].path.clone();
    let is_dir = items[index].is_dir();
    for item in items.iter_mut() {
        if item.path == path {
            continue;
        }
        if is_dir && item.path.starts_with(&path) {
            if item.allowed().contains(&action) {
                item.action = action;
            }
        } else if item.is_dir() && path.starts_with(&item.path) {
            let creates = matches!(action, Action::ToLeft | Action::ToRight);
            let deleted = matches!(item.action, Action::DeleteLeft | Action::DeleteRight);
            if creates && item.allowed().contains(&action) {
                item.action = action;
            } else if deleted && item.action != action {
                item.action = Action::Nothing;
            }
        }
    }
}

fn compare_trees(
    left: Tree,
    right: Tree,
    // A server distinguishes names that Windows considers equal.
    exact_names: bool,
    mut content_equal: impl FnMut(&Path) -> Option<Result<bool, String>>,
) -> Vec<Item> {
    let mut blocked = left.blocked;
    for (path, reason) in right.blocked {
        blocked.entry(path).or_insert(reason);
    }
    let mut keys: Vec<&PathBuf> = left.entries.keys().chain(right.entries.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut items: Vec<Item> = Vec::new();
    // Set while inside a subtree that is left out; its content is not listed.
    let mut skipped: Option<PathBuf> = None;
    let mut skipped_dirs = Vec::new();
    for key in keys {
        if skipped.as_ref().is_some_and(|dir| key.starts_with(dir)) {
            continue;
        }
        let (a, b) = (left.entries.get(key), right.entries.get(key));
        let path = a.or(b).expect("one side").path.clone();
        let reason = blocked.get(key).cloned().or_else(|| {
            let (a, b) = (a?, b?);
            if a.meta.is_dir() != b.meta.is_dir() {
                Some("na jedné straně soubor, na druhé složka".to_owned())
            } else if exact_names && a.path != b.path {
                Some("jména se liší velikostí písmen".to_owned())
            } else {
                None
            }
        });
        let state = if let Some(reason) = reason {
            skipped = Some(key.clone());
            skipped_dirs.extend(key.parent().map(Path::to_path_buf));
            State::Skipped(reason)
        } else {
            match (a, b) {
                (Some(_), None) => State::OnlyLeft,
                (None, _) => State::OnlyRight,
                (Some(a), Some(b)) if a.meta.is_dir() && b.meta.is_dir() => continue,
                (Some(a), Some(b)) => {
                    let order = time_order(a.meta.modified, b.meta.modified);
                    let same_size = a.meta.size == b.meta.size;
                    let equal = match same_size.then(|| content_equal(&path)).flatten() {
                        Some(Ok(equal)) => equal,
                        Some(Err(reason)) => {
                            items.push(Item {
                                path,
                                left: Some(a.meta),
                                right: Some(b.meta),
                                state: State::Skipped(reason),
                                action: Action::Nothing,
                                partial: false,
                            });
                            continue;
                        }
                        None => same_size && order.is_eq(),
                    };
                    match order {
                        _ if equal => continue,
                        std::cmp::Ordering::Greater => State::LeftNewer,
                        std::cmp::Ordering::Less => State::RightNewer,
                        std::cmp::Ordering::Equal => State::Different,
                    }
                }
            }
        };
        items.push(Item {
            left: a.map(|found| found.meta),
            right: b.map(|found| found.meta),
            state,
            action: Action::Nothing,
            partial: false,
            path,
        });
    }
    // Paths of the listed items are spelled as on their own side, keys may be lowercase.
    let fold = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    let partial: Vec<_> = left
        .partial
        .iter()
        .chain(&right.partial)
        .chain(&skipped_dirs)
        .map(|path| fold(path))
        .collect();
    for item in items.iter_mut().filter(|item| item.is_dir()) {
        let dir = fold(&item.path);
        item.partial = partial.iter().any(|path| path.starts_with(&dir));
    }
    items
}

fn same_content(left: &Path, right: &Path, cancel: &AtomicBool) -> io::Result<bool> {
    let (mut left, mut right) = (File::open(left)?, File::open(right)?);
    let mut buffers = (vec![0; 256 * 1024], vec![0; 256 * 1024]);
    let fill = |file: &mut File, buffer: &mut [u8]| -> io::Result<usize> {
        let mut length = 0;
        while length < buffer.len() {
            match file.read(&mut buffer[length..]) {
                Ok(0) => break,
                Ok(count) => length += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(length)
    };
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("zrušeno"));
        }
        let lengths = (fill(&mut left, &mut buffers.0)?, fill(&mut right, &mut buffers.1)?);
        if lengths.0 != lengths.1 || buffers.0[..lengths.0] != buffers.1[..lengths.1] {
            return Ok(false);
        }
        if lengths.0 == 0 {
            return Ok(true);
        }
    }
}

/// Refuses directories that cannot be synchronized with each other.
pub fn check(left: &Place, right: &Place) -> Result<(), String> {
    let (Place::Local(left), Place::Local(right)) = (left, right) else {
        return if left.is_remote() && right.is_remote() {
            Err("Synchronizovat lze dvě místní složky nebo místní složku se serverem, ne dva servery.".to_owned())
        } else {
            Ok(())
        };
    };
    let real = |path: &Path| portable::canonicalize(path).map_err(|error| format!("{}: {error}", path.to_string_lossy()));
    let (left, right) = (real(left)?, real(right)?);
    if left == right {
        Err("V obou panelech je stejná složka.".to_owned())
    } else if left.starts_with(&right) || right.starts_with(&left) {
        Err("Jedna složka leží uvnitř druhé; takové složky nelze synchronizovat.".to_owned())
    } else {
        Ok(())
    }
}

/// Finds the differences (blocking). All actions are [`Action::Nothing`]; see [`apply_mode`].
pub fn compare(
    left: &Place,
    right: &Place,
    options: &Options,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Result<Vec<Item>, String> {
    check(left, right)?;
    compare_access(&mut left.open()?, &mut right.open()?, options, cancel, progress)
}

fn compare_access(
    left: &mut Access,
    right: &mut Access,
    options: &Options,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Result<Vec<Item>, String> {
    let ignore_case = cfg!(windows);
    let trees = (
        scan(left, options, ignore_case, cancel, progress)?,
        scan(right, options, ignore_case, cancel, progress)?,
    );
    let local = match (&*left, &*right) {
        (Access::Local(left), Access::Local(right)) => Some((*left, *right)),
        _ => None,
    };
    let items = compare_trees(trees.0, trees.1, ignore_case && local.is_none(), |path| {
        let (left, right) = local.filter(|_| options.content)?;
        progress(&left.join(path));
        let equal = same_content(&left.join(path), &right.join(path), cancel);
        Some(equal.map_err(|error| format!("nelze porovnat obsah: {error}")))
    });
    if cancel.load(Ordering::Relaxed) {
        return Err("zrušeno".to_owned());
    }
    Ok(items)
}

/// What the chosen actions will do in one direction.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Amount {
    pub files: u64,
    pub bytes: u64,
    /// Existing files that will be replaced.
    pub replaced: u64,
    pub dirs: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Summary {
    pub to_right: Amount,
    pub to_left: Amount,
    pub delete_left: Amount,
    pub delete_right: Amount,
}

pub fn summary(items: &[Item]) -> Summary {
    let mut summary = Summary::default();
    for item in items {
        let (amount, source, target) = match item.action {
            Action::Nothing => continue,
            Action::ToRight => (&mut summary.to_right, item.left, item.right),
            Action::ToLeft => (&mut summary.to_left, item.right, item.left),
            Action::DeleteLeft => (&mut summary.delete_left, item.left, None),
            Action::DeleteRight => (&mut summary.delete_right, item.right, None),
        };
        if item.is_dir() {
            amount.dirs += 1;
        } else {
            amount.files += 1;
            amount.bytes += source.map_or(0, |meta| meta.size);
            amount.replaced += u64::from(target.is_some());
        }
    }
    summary
}

type Trash<'a> = &'a mut dyn FnMut(Vec<PathBuf>) -> Vec<OpError>;

/// Carries out the actions (blocking). Deleted local files go to the trash.
pub fn execute(
    left: &Place,
    right: &Place,
    items: &[Item],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    let failed = |place: &Place, error: String| JobResult {
        errors: vec![OpError {
            source: PathBuf::from(place.label()),
            target: None,
            error,
        }],
        ..JobResult::default()
    };
    let mut left_access = match left.open() {
        Ok(access) => access,
        Err(error) => return failed(left, error),
    };
    let mut right_access = match right.open() {
        Ok(access) => access,
        Err(error) => return failed(right, error),
    };
    execute_access(&mut left_access, &mut right_access, items, cancel, progress, &mut ops::trash_paths)
}

fn execute_access(
    left: &mut Access,
    right: &mut Access,
    items: &[Item],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    trash: Trash,
) -> JobResult {
    let mut run = Run {
        cancel,
        progress,
        result: JobResult::default(),
    };
    let with = |action: Action| items.iter().filter(|item| item.action == action).collect::<Vec<_>>();
    run.copy(left, right, &with(Action::ToRight), |item| (item.left, item.right));
    run.copy(right, left, &with(Action::ToLeft), |item| (item.right, item.left));
    let deletions = (with(Action::DeleteLeft), with(Action::DeleteRight));
    if run.stopped() || deletions.0.is_empty() && deletions.1.is_empty() {
        return run.result;
    }
    // The "extra" file may be the only copy left of one that was renamed and not copied.
    if !run.result.errors.is_empty() {
        run.result.errors.push(OpError {
            source: PathBuf::from("Mazání"),
            target: None,
            error: "nic nebylo smazáno, protože se nepodařilo zkopírovat všechny soubory".to_owned(),
        });
        return run.result;
    }
    run.delete(left, items, Action::DeleteLeft, trash);
    run.delete(right, items, Action::DeleteRight, trash);
    run.result
}

struct Run<'a> {
    cancel: &'a AtomicBool,
    progress: &'a mut dyn FnMut(&Path),
    result: JobResult,
}

const CHANGED: &str = "soubor se od porovnání změnil, porovnejte složky znovu";
const CHANGED_INSIDE: &str = "položka se od porovnání změnila, složka proto nebyla smazána; porovnejte složky znovu";

/// The first entry in the local directory `root/dir` which differs from the compared state
/// `known` or is missing there. Entries deleted meanwhile do not matter.
fn changed_inside(
    root: &Path,
    dir: &Path,
    known: &HashMap<&Path, Meta>,
    cancel: &AtomicBool,
) -> Result<Option<PathBuf>, String> {
    let mut waiting = vec![dir.to_path_buf()];
    while let Some(dir) = waiting.pop() {
        for entry in fs::read_dir(root.join(&dir)).map_err(|error| error.to_string())? {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let entry = entry.map_err(|error| error.to_string())?;
            let path = dir.join(entry.file_name());
            let now = match fs::symlink_metadata(entry.path()) {
                Ok(metadata) => Meta::of_metadata(&metadata),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.to_string()),
            };
            match known.get(path.as_path()) {
                Some(meta) if meta.is_dir() && now.is_dir() => waiting.push(path),
                Some(meta) if !meta.is_dir() && meta.unchanged(&now) => {}
                _ => return Ok(Some(path)),
            }
        }
    }
    Ok(None)
}

/// Current state of a path; `None` when it does not exist.
fn current(access: &mut Access, relative: &Path) -> Result<Option<Meta>, String> {
    let path = access.root().join(relative);
    match access {
        Access::Local(_) => match fs::symlink_metadata(&path) {
            Ok(metadata) => Ok(Some(Meta::of_metadata(&metadata))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        },
        Access::Remote { sftp, .. } => {
            let attrs = sftp.try_lstat(&path).map_err(|error| error.to_string())?;
            Ok(attrs.as_ref().map(Meta::of_attrs))
        }
    }
}

impl Run<'_> {
    fn stopped(&mut self) -> bool {
        if self.cancel.load(Ordering::Relaxed) {
            self.result.cancelled = true;
        }
        self.result.cancelled
    }

    fn fail(&mut self, source: PathBuf, target: Option<PathBuf>, error: impl Into<String>) {
        self.result.errors.push(OpError {
            source,
            target,
            error: error.into(),
        });
    }

    fn join(&mut self, part: JobResult) {
        self.result.done += part.done;
        self.result.errors.extend(part.errors);
        self.result.cancelled |= part.cancelled;
    }

    /// Creates a directory with everything missing around it.
    fn make_dir(&mut self, target: &mut Access, relative: &Path) -> Result<(), String> {
        for dir in relative.ancestors().collect::<Vec<_>>().into_iter().rev() {
            if dir.as_os_str().is_empty() {
                continue;
            }
            match current(target, dir)? {
                Some(meta) if meta.is_dir() => continue,
                Some(_) => return Err("cíl existuje a není složka".to_owned()),
                None => {}
            }
            let path = target.root().join(dir);
            match target {
                Access::Local(_) => fs::create_dir(&path).map_err(|error| error.to_string())?,
                Access::Remote { sftp, label, .. } => {
                    sftp.mkdir(&path, 0o755).map_err(|error| error.to_string())?;
                    log::log(label, "MKDIR", &path_text(&path));
                }
            }
        }
        Ok(())
    }

    /// Permissions and times of a new directory, once its content is complete.
    fn finish_dir(&mut self, target: &mut Access, relative: &Path, meta: &Meta) {
        let path = target.root().join(relative);
        match target {
            Access::Local(_) => {
                let _ = portable::set_mode(&path, (meta.mode & 0o1777) | 0o700);
                let _ = crate::sys::set_times(&path, None, meta.modified);
            }
            Access::Remote { sftp, .. } => {
                let seconds = meta
                    .modified
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .and_then(|time| u32::try_from(time.as_secs()).ok());
                let _ = sftp.setstat(
                    &path,
                    &Attrs {
                        // Windows has no permissions to pass on.
                        permissions: (!cfg!(windows)).then_some((meta.mode & 0o1777) | 0o700),
                        atime: seconds,
                        mtime: seconds,
                        ..Attrs::default()
                    },
                );
            }
        }
    }

    fn copy(
        &mut self,
        from: &mut Access,
        to: &mut Access,
        items: &[&Item],
        sides: impl Fn(&Item) -> (Option<Meta>, Option<Meta>),
    ) {
        let mut dirs = Vec::new();
        let mut files: BTreeMap<PathBuf, Vec<&Item>> = BTreeMap::new();
        for item in items {
            if item.is_dir() {
                dirs.push(*item);
            } else {
                files.entry(item.path.parent().unwrap_or(Path::new("")).to_path_buf()).or_default().push(item);
            }
        }
        let mut created = Vec::new();
        for item in dirs {
            if self.stopped() {
                return;
            }
            match self.make_dir(to, &item.path) {
                Ok(()) => {
                    self.result.done += 1;
                    created.push(item);
                }
                Err(error) => self.fail(from.root().join(&item.path), Some(to.root().join(&item.path)), error),
            }
        }
        for (dir, items) in files {
            if self.stopped() {
                break;
            }
            let (source_dir, target_dir) = (from.root().join(&dir), to.root().join(&dir));
            if let Err(error) = self.make_dir(to, &dir) {
                self.fail(source_dir, Some(target_dir), error);
                continue;
            }
            // A target is replaced only if it still is what the user saw in the list.
            let (mut new, mut existing, mut expected) = (Vec::new(), Vec::new(), HashMap::new());
            for item in items {
                let (source, target) = (from.root().join(&item.path), to.root().join(&item.path));
                let planned = sides(item).1;
                match current(to, &item.path) {
                    Err(error) => self.fail(source, Some(target), error),
                    Ok(None) => new.push(source),
                    Ok(Some(now)) if planned.is_some_and(|planned| planned.unchanged(&now)) => {
                        expected.insert(target, now);
                        existing.push(source);
                    }
                    Ok(Some(_)) => self.fail(source, Some(target), CHANGED),
                }
            }
            for (sources, overwrite) in [(new, false), (existing, true)] {
                if sources.is_empty() || self.stopped() {
                    continue;
                }
                let part = match (&mut *from, &mut *to) {
                    (Access::Local(_), Access::Remote { sftp, label, .. }) => {
                        transfer::upload_with(sftp, label.clone(), &sources, &target_dir, overwrite, self.cancel, self.progress)
                    }
                    (Access::Remote { sftp, label, .. }, Access::Local(_)) => {
                        transfer::download_with(sftp, label.clone(), &sources, &target_dir, overwrite, self.cancel, self.progress)
                    }
                    _ => copy_local(sources, target_dir.clone(), &expected, self.cancel, self.progress),
                };
                self.join(part);
            }
        }
        // The deepest first: finishing a directory must not be undone by work inside it.
        for item in created.into_iter().rev() {
            if let Some(meta) = sides(item).0 {
                self.finish_dir(to, &item.path, &meta);
            }
        }
    }

    fn delete(&mut self, side: &mut Access, items: &[Item], action: Action, trash: Trash) {
        let on_side = |item: &Item| if action == Action::DeleteLeft { item.left } else { item.right };
        // A directory goes only with everything in it.
        let whole = |dir: &Item| {
            !dir.partial
                && items
                    .iter()
                    .filter(|item| item.path.starts_with(&dir.path))
                    .all(|item| item.action == action)
        };
        let mut covered: Option<&Path> = None;
        let mut remove = Vec::new();
        let mut dirs = Vec::new();
        for item in items.iter().filter(|item| item.action == action) {
            // Items of a directory follow it, so one remembered directory is enough.
            if covered.is_some_and(|dir| item.path.starts_with(dir)) {
                continue;
            }
            if item.is_dir() {
                if !whole(item) {
                    if item.partial {
                        self.fail(
                            side.root().join(&item.path),
                            None,
                            "složka zůstala, protože obsahuje položky vynechané z porovnání",
                        );
                    }
                    continue;
                }
                if matches!(side, Access::Local(_)) {
                    covered = Some(&item.path);
                } else {
                    dirs.push(item);
                    continue;
                }
            }
            remove.push(item);
        }
        let known: HashMap<&Path, Meta> =
            items.iter().filter_map(|item| Some((item.path.as_path(), on_side(item)?))).collect();
        for item in remove {
            if self.stopped() {
                return;
            }
            let path = side.root().join(&item.path);
            (self.progress)(&path);
            match current(side, &item.path) {
                Err(error) => {
                    self.fail(path, None, error);
                    continue;
                }
                // Already gone.
                Ok(None) => continue,
                Ok(Some(now)) => {
                    let planned = on_side(item);
                    let unchanged = if item.is_dir() {
                        now.is_dir()
                    } else {
                        planned.is_some_and(|planned| planned.unchanged(&now))
                    };
                    if !unchanged {
                        self.fail(path, None, CHANGED);
                        continue;
                    }
                }
            }
            match side {
                Access::Local(root) => {
                    // The directory goes to the trash at once, with whatever is in it now.
                    if item.is_dir() {
                        match changed_inside(root, &item.path, &known, self.cancel) {
                            Ok(None) => {}
                            Ok(Some(changed)) => {
                                self.fail(root.join(changed), None, CHANGED_INSIDE);
                                continue;
                            }
                            Err(error) => {
                                self.fail(path, None, error);
                                continue;
                            }
                        }
                        if self.stopped() {
                            return;
                        }
                    }
                    let errors = trash(vec![path]);
                    self.result.done += u64::from(errors.is_empty());
                    self.result.errors.extend(errors);
                }
                Access::Remote { sftp, label, .. } => {
                    let part = transfer::delete_with(sftp, label.clone(), &[path], self.cancel, self.progress);
                    self.join(part);
                }
            }
        }
        // Only empty directories are removed on a server, where nothing can be taken back:
        // a file that appeared since the comparison keeps its directory.
        for item in dirs.into_iter().rev() {
            if self.stopped() {
                return;
            }
            let path = side.root().join(&item.path);
            let Access::Remote { sftp, label, .. } = side else { return };
            match sftp.rmdir(&path) {
                Ok(()) => {
                    self.result.done += 1;
                    log::log(label, "DELETE", &format!("{}/", path_text(&path)));
                }
                Err(error) => self.fail(path, None, error.to_string()),
            }
        }
    }
}

fn copy_local(
    sources: Vec<PathBuf>,
    dest_dir: PathBuf,
    expected: &HashMap<PathBuf, Meta>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    let mut done = 0;
    let mut changed = Vec::new();
    let result = ops::execute(
        Op {
            kind: OpKind::Copy,
            sources,
            dest_dir: dest_dir.clone(),
        },
        |event| {
            if let OpEvent::Progress(state) = event {
                done = state.done_files;
                progress(&state.current);
            }
            true
        },
        |conflict| {
            let target = dest_dir.join(conflict.target.file_name().unwrap_or_default());
            let now = fs::symlink_metadata(&target).map(|metadata| Meta::of_metadata(&metadata));
            match (expected.get(&target), now) {
                (Some(expected), Ok(now)) if expected.unchanged(&now) => ConflictAction::Overwrite,
                _ => {
                    changed.push(OpError {
                        source: conflict.source,
                        target: Some(target),
                        error: CHANGED.to_owned(),
                    });
                    ConflictAction::Skip
                }
            }
        },
        cancel,
    );
    let mut errors = result.errors;
    errors.extend(changed);
    JobResult {
        done,
        errors,
        cancelled: result.outcome == Outcome::Cancelled,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    struct Pair {
        _temp: tempfile::TempDir,
        left: PathBuf,
        right: PathBuf,
        trash: PathBuf,
    }

    const OLD: u64 = 1_600_000_000;
    const NEW: u64 = 1_700_000_000;

    fn pair() -> Pair {
        let temp = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let path = temp.path().join(name);
            fs::create_dir(&path).unwrap();
            path
        };
        Pair {
            left: dir("left"),
            right: dir("right"),
            trash: dir("trash"),
            _temp: temp,
        }
    }

    fn put(dir: &Path, name: &str, text: &str, time: u64) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        crate::sys::set_times(&path, None, Some(UNIX_EPOCH + Duration::from_secs(time))).unwrap();
    }

    /// Files with contents and directories (ending with `/`) under `dir`.
    fn contents(dir: &Path) -> Vec<(String, String)> {
        fn walk(root: &Path, dir: &Path, found: &mut Vec<(String, String)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                if fs::symlink_metadata(&path).unwrap().is_dir() {
                    found.push((format!("{name}/"), String::new()));
                    walk(root, &path, found);
                } else {
                    found.push((name, fs::read_to_string(&path).unwrap_or_default()));
                }
            }
        }
        let mut found = Vec::new();
        walk(dir, dir, &mut found);
        found.sort();
        found
    }

    fn remote(path: &Path) -> Option<Access<'_>> {
        let server = crate::remote::sftp::tests::sftp_server()?;
        let child = Command::new(server)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Some(Access::Remote {
            sftp: Box::new(Sftp::from_child(child, None).unwrap()),
            label: "test".to_owned(),
            path,
        })
    }

    const ALL: Options = Options { hidden: true, content: false };

    fn compared(left: &mut Access, right: &mut Access, options: &Options, mode: Mode) -> Vec<Item> {
        let mut items = compare_access(left, right, options, &AtomicBool::new(false), &mut |_| {}).unwrap();
        apply_mode(&mut items, mode);
        items
    }

    /// Replaces the desktop trash, which tests must not fill.
    fn run(pair: &Pair, left: &mut Access, right: &mut Access, items: &[Item]) -> JobResult {
        let mut number = 0;
        execute_access(left, right, items, &AtomicBool::new(false), &mut |_| {}, &mut |paths| {
            for path in paths {
                number += 1;
                fs::rename(&path, pair.trash.join(number.to_string())).unwrap();
            }
            Vec::new()
        })
    }

    fn texts(items: &[Item]) -> Vec<(String, Action)> {
        items
            .iter()
            .map(|item| (item.path.to_string_lossy().replace('\\', "/"), item.action))
            .collect()
    }

    fn sample(pair: &Pair) {
        put(&pair.left, "stejný.txt", "x", OLD);
        put(&pair.right, "stejný.txt", "y", OLD + 1);
        put(&pair.left, "novější vlevo", "nový", NEW);
        put(&pair.right, "novější vlevo", "starý text", OLD);
        put(&pair.left, "novější vpravo", "starý", OLD);
        put(&pair.right, "novější vpravo", "nový text", NEW);
        put(&pair.left, "jen/vlevo/a.txt", "a", OLD);
        put(&pair.right, "nadbytek/b.txt", "b", OLD);
        put(&pair.right, "nadbytek/hloub/c.txt", "c", OLD);
    }

    #[test]
    fn both_directions_take_the_newer_version() {
        let pair = pair();
        sample(&pair);
        let (mut left, mut right) = (Access::Local(&pair.left), Access::Local(&pair.right));
        let items = compared(&mut left, &mut right, &ALL, Mode::Both);
        assert_eq!(summary(&items).to_right, Amount { files: 2, bytes: 6, replaced: 1, dirs: 2 });
        let result = run(&pair, &mut left, &mut right, &items);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.done, items.len() as u64);
        let names = |dir| contents(dir).into_iter().filter(|(name, _)| name != "stejný.txt").collect::<Vec<_>>();
        assert_eq!(names(&pair.left), names(&pair.right));
        assert_eq!(fs::read_to_string(pair.left.join("novější vpravo")).unwrap(), "nový text");
        // Times are copied too, so nothing is left to do.
        assert!(compared(&mut left, &mut right, &ALL, Mode::Both).is_empty());
        assert!(contents(&pair.trash).is_empty());
    }

    #[test]
    fn mirror_deletes_to_trash_and_update_does_not() {
        let pair = pair();
        sample(&pair);
        let (mut left, mut right) = (Access::Local(&pair.left), Access::Local(&pair.right));
        let update = compared(&mut left, &mut right, &ALL, Mode::ToRight);
        assert_eq!(summary(&update).delete_right, Amount::default());
        assert!(texts(&update).contains(&("novější vpravo".to_owned(), Action::Nothing)));
        let before = contents(&pair.left);

        let items = compared(&mut left, &mut right, &ALL, Mode::MirrorRight);
        assert_eq!(summary(&items).delete_right, Amount { files: 2, bytes: 2, replaced: 0, dirs: 2 });
        let result = run(&pair, &mut left, &mut right, &items);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(contents(&pair.left), before);
        assert!(!pair.right.join("nadbytek").exists());
        // The whole directory is one item in the trash.
        assert_eq!(fs::read_dir(&pair.trash).unwrap().count(), 1);
        assert!(pair.trash.join("1/hloub/c.txt").exists());
        assert!(compared(&mut left, &mut right, &ALL, Mode::MirrorRight).is_empty());
    }

    #[test]
    fn content_comparison_ignores_times() {
        let pair = pair();
        put(&pair.left, "a", "stejné", NEW);
        put(&pair.right, "a", "stejné", OLD);
        put(&pair.left, "b", "1", OLD);
        put(&pair.right, "b", "2", OLD);
        let (mut left, mut right) = (Access::Local(&pair.left), Access::Local(&pair.right));
        let items = compared(&mut left, &mut right, &ALL, Mode::Both);
        assert_eq!(texts(&items), [("a".to_owned(), Action::ToRight)]);
        let items = compared(&mut left, &mut right, &Options { content: true, ..ALL }, Mode::Both);
        assert_eq!(texts(&items), [("b".to_owned(), Action::Nothing)]);
        assert_eq!(items[0].state, State::Different);
    }

    #[test]
    fn changes_after_comparison_are_respected() {
        let pair = pair();
        put(&pair.left, "přepsat", "nový", NEW);
        put(&pair.right, "přepsat", "starý", OLD);
        put(&pair.left, "vznikl", "x", OLD);
        let (mut left, mut right) = (Access::Local(&pair.left), Access::Local(&pair.right));
        let items = compared(&mut left, &mut right, &ALL, Mode::MirrorRight);
        put(&pair.right, "přepsat", "mezitím upravený", NEW + 100);
        put(&pair.right, "vznikl", "cizí", NEW);
        let result = run(&pair, &mut left, &mut right, &items);
        assert_eq!(result.errors.len(), 2, "{:?}", result.errors);
        assert_eq!(fs::read_to_string(pair.right.join("přepsat")).unwrap(), "mezitím upravený");
        assert_eq!(fs::read_to_string(pair.right.join("vznikl")).unwrap(), "cizí");
    }

    #[test]
    fn directory_changed_after_comparison_is_not_deleted() {
        for name in ["nadbytek/hloub/c.txt", "nadbytek/hloub/nový.txt", "nadbytek/nová/x"] {
            let pair = pair();
            sample(&pair);
            put(&pair.right, "další/d.txt", "d", OLD);
            let (mut left, mut right) = (Access::Local(&pair.left), Access::Local(&pair.right));
            let items = compared(&mut left, &mut right, &ALL, Mode::MirrorRight);
            put(&pair.right, name, "mezitím upravený", NEW);
            fs::remove_file(pair.right.join("další/d.txt")).unwrap();
            let result = run(&pair, &mut left, &mut right, &items);
            assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
            assert_eq!(fs::read_to_string(pair.right.join(name)).unwrap(), "mezitím upravený");
            assert!(pair.right.join("nadbytek/b.txt").exists());
            // Others are deleted, also when a part of them is already gone.
            assert!(!pair.right.join("další").exists());
        }
    }

    #[test]
    fn nothing_is_deleted_after_a_failed_copy() {
        let pair = pair();
        put(&pair.left, "nové jméno", "x", OLD);
        put(&pair.right, "staré jméno", "x", OLD);
        let (mut left, mut right) = (Access::Local(&pair.left), Access::Local(&pair.right));
        let items = compared(&mut left, &mut right, &ALL, Mode::MirrorRight);
        fs::remove_file(pair.left.join("nové jméno")).unwrap();
        let result = run(&pair, &mut left, &mut right, &items);
        assert!(!result.errors.is_empty());
        assert!(pair.right.join("staré jméno").exists());
    }

    #[test]
    fn links_conflicts_and_hidden_files_are_left_alone() {
        let pair = pair();
        put(&pair.left, "typ/uvnitř", "x", OLD);
        put(&pair.right, "typ", "soubor", OLD);
        put(&pair.right, "složka/.skrytý", "x", OLD);
        put(&pair.right, "složka/vidět", "x", OLD);
        crate::portable::test_symlink("vidět", pair.right.join("odkaz"));
        let (mut left, mut right) = (Access::Local(&pair.left), Access::Local(&pair.right));
        let options = Options { hidden: false, content: false };
        let items = compared(&mut left, &mut right, &options, Mode::MirrorRight);
        let result = run(&pair, &mut left, &mut right, &items);
        // The directory keeps its hidden file, and the user is told.
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert!(pair.right.join("složka/.skrytý").exists());
        assert!(!pair.right.join("složka/vidět").exists());
        assert_eq!(fs::read_to_string(pair.right.join("typ")).unwrap(), "soubor");
        assert!(matches!(items.iter().find(|item| item.path == Path::new("typ")).unwrap().state, State::Skipped(_)));
        assert!(!items.iter().any(|item| item.path.ends_with("uvnitř")));
        assert_eq!(items.iter().any(|item| item.path == Path::new("odkaz")), fs::symlink_metadata(pair.right.join("odkaz")).is_ok());
        assert!(items.iter().filter(|item| item.path == Path::new("odkaz")).all(|item| item.action == Action::Nothing));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_source_directory_never_causes_deletion() {
        use std::os::unix::fs::PermissionsExt;
        let pair = pair();
        put(&pair.left, "tajné/a", "x", OLD);
        put(&pair.right, "tajné/a", "x", OLD);
        fs::set_permissions(pair.left.join("tajné"), fs::Permissions::from_mode(0)).unwrap();
        let readable = fs::read_dir(pair.left.join("tajné")).is_ok();
        let (mut left, mut right) = (Access::Local(&pair.left), Access::Local(&pair.right));
        let items = compared(&mut left, &mut right, &ALL, Mode::MirrorRight);
        assert!(items.iter().all(|item| item.action == Action::Nothing), "{items:?}");
        assert_eq!(items.len(), usize::from(!readable));
        fs::set_permissions(pair.left.join("tajné"), fs::Permissions::from_mode(0o700)).unwrap();

        // The same without relying on permissions, which root ignores.
        let meta = |kind| Meta { kind, size: 1, modified: None, mode: 0o644 };
        let found = |path: &str, kind| (PathBuf::from(path), Found { path: path.into(), meta: meta(kind) });
        let left = Tree {
            entries: [found("d", EntryKind::Directory)].into(),
            blocked: [(PathBuf::from("d"), "nelze přečíst".to_owned())].into(),
            partial: Vec::new(),
        };
        let right = Tree {
            entries: [found("d", EntryKind::Directory), found("d/a", EntryKind::File)].into(),
            ..Tree::default()
        };
        let mut items = compare_trees(left, right, false, |_| None);
        apply_mode(&mut items, Mode::MirrorRight);
        assert_eq!(texts(&items), [("d".to_owned(), Action::Nothing)]);
    }

    #[test]
    fn changing_an_action_adjusts_related_directories() {
        let pair = pair();
        put(&pair.right, "d/e/a", "x", OLD);
        put(&pair.right, "d/b", "x", OLD);
        let (mut left, mut right) = (Access::Local(&pair.left), Access::Local(&pair.right));
        let mut items = compared(&mut left, &mut right, &ALL, Mode::MirrorRight);
        let index = |items: &[Item], path: &str| items.iter().position(|item| item.path == Path::new(path)).unwrap();
        let keep = index(&items, "d/e/a");
        set_action(&mut items, keep, Action::Nothing);
        let expected = |d, b, e, a| [("d", d), ("d/b", b), ("d/e", e), ("d/e/a", a)].map(|(path, action)| (path.to_owned(), action));
        use Action::{DeleteRight as Del, Nothing as No, ToLeft};
        assert_eq!(texts(&items), expected(No, Del, No, No));
        set_action(&mut items, keep, Action::ToLeft);
        assert_eq!(texts(&items), expected(ToLeft, Del, ToLeft, ToLeft));
        let top = index(&items, "d");
        set_action(&mut items, top, Action::DeleteRight);
        assert_eq!(texts(&items), expected(Del, Del, Del, Del));
        // Not possible for something that exists only on the right.
        set_action(&mut items, top, Action::ToRight);
        assert_eq!(items[top].action, Del);
    }

    #[test]
    fn refuses_overlapping_directories() {
        let pair = pair();
        fs::create_dir(pair.left.join("uvnitř")).unwrap();
        let local = |path: &Path| Place::Local(path.to_path_buf());
        assert!(check(&local(&pair.left), &local(&pair.left)).is_err());
        assert!(check(&local(&pair.left), &local(&pair.left.join("uvnitř"))).is_err());
        assert!(check(&local(&pair.left), &local(&pair.right)).is_ok());
    }

    #[test]
    fn synchronizes_with_a_server() {
        let pair = pair();
        sample(&pair);
        let mut left = Access::Local(&pair.left);
        let Some(mut right) = remote(&pair.right) else {
            eprintln!("sftp-server not found, skipping");
            return;
        };
        // First both directions, so that upload and download are used.
        let items = compared(&mut left, &mut right, &ALL, Mode::Both);
        let result = run(&pair, &mut left, &mut right, &items);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(fs::read_to_string(pair.left.join("novější vpravo")).unwrap(), "nový text");
        assert_eq!(fs::read_to_string(pair.right.join("jen/vlevo/a.txt")).unwrap(), "a");
        assert!(compared(&mut left, &mut right, &ALL, Mode::Both).is_empty());

        // Then a mirror with deletions; a new file on the server is not lost.
        fs::remove_dir_all(pair.left.join("nadbytek")).unwrap();
        let items = compared(&mut left, &mut right, &ALL, Mode::MirrorRight);
        assert_eq!(summary(&items).delete_right.files, 2);
        put(&pair.right, "nadbytek/hloub/mezitím", "x", NEW);
        let result = run(&pair, &mut left, &mut right, &items);
        assert_eq!(result.errors.len(), 2, "{:?}", result.errors);
        assert!(pair.right.join("nadbytek/hloub/mezitím").exists());
        assert!(!pair.right.join("nadbytek/b.txt").exists());

        let items = compared(&mut left, &mut right, &ALL, Mode::MirrorRight);
        let result = run(&pair, &mut left, &mut right, &items);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(!pair.right.join("nadbytek").exists());
        assert!(contents(&pair.trash).is_empty());
    }
}
