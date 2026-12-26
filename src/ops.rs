use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::arrived::{self, path_key, Arrived};
use crate::copied::{Contents, Copied, Original, Stamp};
use crate::model::OpError;
use crate::portable;

const BUFFER_SIZE: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpKind {
    Copy,
    Move,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Completed,
    Cancelled,
}

#[derive(Debug)]
pub struct Op {
    pub kind: OpKind,
    pub sources: Vec<PathBuf>,
    pub dest_dir: PathBuf,
}

#[derive(Debug)]
pub struct Conflict {
    pub source: PathBuf,
    pub target: PathBuf,
    /// The target has just come from another source of the same operation.
    pub arrived: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConflictAction {
    Overwrite,
    Skip,
    OverwriteAll,
    SkipAll,
    /// Puts the source next to the target under an unused name.
    KeepBoth,
    KeepBothAll,
    Abort,
}

#[derive(Debug)]
pub struct OpProgress {
    pub done_files: u64,
    pub done_bytes: u64,
    pub total_files: u64,
    pub total_bytes: u64,
    pub current: PathBuf,
}

#[derive(Debug)]
pub struct OpResult {
    pub outcome: Outcome,
    pub errors: Vec<OpError>,
    pub placed: Vec<Placed>,
    /// What had been at the destination and was overwritten or merged with something, as
    /// [`path_key`]. It is not what an earlier operation has put there any more.
    pub replaced: HashSet<String>,
}

/// An item that is whole at the destination, where nothing had been under its name. Only these
/// can be undone.
#[derive(Debug)]
pub struct Placed {
    pub from: PathBuf,
    pub to: PathBuf,
    /// What a copy was like when it was made.
    pub contents: Contents,
}

#[derive(Debug)]
pub enum OpEvent {
    Preparing { current: PathBuf },
    Progress(OpProgress),
    Conflict(Conflict),
    /// The data does not seem to fit. Unlike with the others, it matters what the receiver
    /// returns: the operation goes on only when it is true.
    LowSpace { needed: u64, available: u64 },
    Finished(OpResult),
}

pub enum Work {
    Op(Op),
    /// Moves items to the given paths, such as back to where they had been.
    MoveTo(Vec<(PathBuf, PathBuf)>),
}

impl From<Op> for Work {
    fn from(op: Op) -> Work {
        Work::Op(op)
    }
}

pub fn start(
    work: impl Into<Work>,
    events: async_channel::Sender<OpEvent>,
    replies: mpsc::Receiver<ConflictAction>,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    let work = work.into();
    thread::spawn(move || {
        let mut last: Option<Instant> = None;
        let send = |event| {
            wait_while_paused(&paused, &cancel);
            match event {
                OpEvent::LowSpace { .. } => ask(event, &events, &replies, &cancel) != ConflictAction::Abort,
                // The window would only slow down copying of many small files.
                _ if last.is_some_and(|last| last.elapsed() < Duration::from_millis(50)) => !events.is_closed(),
                _ => {
                    last = Some(Instant::now());
                    events.send_blocking(event).is_ok()
                }
            }
        };
        let resolver = |conflict| ask(OpEvent::Conflict(conflict), &events, &replies, &cancel);
        let result = match work {
            Work::Op(op) => execute(op, send, resolver, &cancel),
            Work::MoveTo(items) => move_to(items, send, resolver, &cancel),
        };
        let _ = events.send_blocking(OpEvent::Finished(result));
    })
}

pub fn wait_while_paused(paused: &AtomicBool, cancel: &AtomicBool) {
    while paused.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(50));
    }
}

/// Sends a question for the user and waits for the answer.
pub fn ask(
    question: OpEvent,
    events: &async_channel::Sender<OpEvent>,
    replies: &mpsc::Receiver<ConflictAction>,
    cancel: &AtomicBool,
) -> ConflictAction {
    if events.send_blocking(question).is_err() {
        return ConflictAction::Abort;
    }
    loop {
        if events.is_closed() || cancel.load(Ordering::Relaxed) {
            return ConflictAction::Abort;
        }
        match replies.recv_timeout(Duration::from_millis(50)) {
            Ok(action) => return action,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return ConflictAction::Abort,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Scan {
    files: u64,
    bytes: u64,
}

struct Prepared {
    source: PathBuf,
    target: PathBuf,
    /// A copy next to the original, which needs another name.
    duplicate: bool,
    scan: Scan,
}

#[derive(Default)]
struct TopState {
    had_skip: bool,
    had_error: bool,
    cancelled: bool,
    /// Where the item is, if nothing had been there.
    placed: Option<PathBuf>,
    /// Everything copied so far.
    contents: Contents,
}

struct Engine<'a, E, R> {
    kind: OpKind,
    events: E,
    resolver: R,
    cancel: &'a AtomicBool,
    errors: Vec<OpError>,
    done_files: u64,
    done_bytes: u64,
    total_files: u64,
    total_bytes: u64,
    buffer: Vec<u8>,
    overwrite_all: bool,
    skip_all: bool,
    keep_all: bool,
    /// Directories are merged unless the user has said it about one of them.
    keep_all_directories: bool,
    aborted: bool,
    disconnected: bool,
    /// What a move may delete from the source in the end.
    copied: Copied,
    dest_dir: PathBuf,
    arrived: Arrived,
    overwrite_arrived: bool,
    placed: Vec<Placed>,
    /// See [`OpResult::replaced`].
    replaced: HashSet<String>,
}

/// Numbers temporary names, of all operations that run at once.
static COUNTER: AtomicU64 = AtomicU64::new(1);

pub(crate) fn execute<E, R>(op: Op, events: E, resolver: R, cancel: &AtomicBool) -> OpResult
where
    E: FnMut(OpEvent) -> bool,
    R: FnMut(Conflict) -> ConflictAction,
{
    let sources = op.sources.into_iter().map(|source| (source, None)).collect();
    Engine::new(op.kind, events, resolver, cancel).run_inner(sources, op.dest_dir)
}

/// See [`Work::MoveTo`].
pub(crate) fn move_to<E, R>(items: Vec<(PathBuf, PathBuf)>, events: E, resolver: R, cancel: &AtomicBool) -> OpResult
where
    E: FnMut(OpEvent) -> bool,
    R: FnMut(Conflict) -> ConflictAction,
{
    let mut directories: Vec<(PathBuf, Vec<_>)> = Vec::new();
    for (from, to) in items {
        let Some(directory) = to.parent() else { continue };
        let item = (from, to.file_name().map(OsStr::to_os_string));
        match directories.iter_mut().find(|(other, _)| other == directory) {
            Some((_, items)) => items.push(item),
            None => directories.push((directory.to_path_buf(), vec![item])),
        }
    }
    let mut engine = Engine::new(OpKind::Move, events, resolver, cancel);
    let mut all = engine.result();
    for (directory, items) in directories {
        let result = engine.run_inner(items, directory);
        all.outcome = result.outcome;
        all.errors.extend(result.errors);
        all.placed.extend(result.placed);
        all.replaced.extend(result.replaced);
        if all.outcome == Outcome::Cancelled {
            break;
        }
    }
    all
}

impl<'a, E, R> Engine<'a, E, R>
where
    E: FnMut(OpEvent) -> bool,
    R: FnMut(Conflict) -> ConflictAction,
{
    fn new(kind: OpKind, events: E, resolver: R, cancel: &'a AtomicBool) -> Self {
        Engine {
            kind,
            events,
            resolver,
            cancel,
            errors: Vec::new(),
            done_files: 0,
            done_bytes: 0,
            total_files: 0,
            total_bytes: 0,
            buffer: vec![0; BUFFER_SIZE],
            overwrite_all: false,
            skip_all: false,
            keep_all: false,
            keep_all_directories: false,
            aborted: false,
            disconnected: false,
            copied: Copied::default(),
            dest_dir: PathBuf::new(),
            arrived: Arrived::default(),
            overwrite_arrived: false,
            placed: Vec::new(),
            replaced: HashSet::new(),
        }
    }

    /// Sources and possibly their new names.
    fn run_inner(&mut self, sources: Vec<(PathBuf, Option<OsString>)>, dest_dir: PathBuf) -> OpResult {
        let dest_dir = match portable::canonicalize(&dest_dir) {
            Ok(path) if path.is_dir() => path,
            Ok(path) => {
                self.errors.push(OpError {
                    source: path,
                    target: None,
                    error: "Cíl není adresář".to_string(),
                });
                return self.result();
            }
            Err(error) => {
                self.errors.push(OpError {
                    source: dest_dir,
                    target: None,
                    error: error.to_string(),
                });
                return self.result();
            }
        };

        self.dest_dir = dest_dir.clone();

        let mut prepared = Vec::new();
        for (source, new_name) in sources {
            if self.is_cancelled() {
                break;
            }
            let Some(name) = new_name.as_deref().or(source.file_name()) else {
                self.errors.push(OpError {
                    source,
                    target: None,
                    error: "Zdroj nemá název souboru".to_string(),
                });
                continue;
            };
            let target = dest_dir.join(name);
            let metadata = match fs::symlink_metadata(&source) {
                Ok(metadata) => metadata,
                Err(error) => {
                    self.errors.push(OpError {
                        source,
                        target: Some(target),
                        error: error.to_string(),
                    });
                    continue;
                }
            };
            let duplicate = match validate_source(&source, &target, &dest_dir, &metadata) {
                Ok(same) if same && self.kind == OpKind::Move => {
                    self.errors.push(OpError {
                        source,
                        target: Some(target),
                        error: SAME_PATH.to_owned(),
                    });
                    continue;
                }
                Ok(same) => same,
                Err(error) => {
                    self.errors.push(OpError {
                        source,
                        target: Some(target),
                        error,
                    });
                    continue;
                }
            };
            match self.scan(&source) {
                Ok(scan) => prepared.push(Prepared {
                    source,
                    target,
                    duplicate,
                    scan,
                }),
                Err(error) => {
                    if self.is_cancelled() {
                        break;
                    }
                    self.errors.push(error);
                }
            }
        }

        if self.is_cancelled() {
            return self.result();
        }

        self.total_files += prepared.iter().map(|item| item.scan.files).sum::<u64>();
        self.total_bytes += prepared.iter().map(|item| item.scan.bytes).sum::<u64>();

        if !self.enough_space(&prepared, &dest_dir) {
            self.aborted = true;
            return self.result();
        }

        for item in prepared {
            if self.is_cancelled() {
                break;
            }
            let mut top = TopState::default();
            match self.kind {
                OpKind::Copy if item.duplicate => {
                    let is_dir = fs::symlink_metadata(&item.source).is_ok_and(|metadata| metadata.is_dir());
                    match unused_name(&item.target, is_dir) {
                        Ok(target) => drop(self.copy_item(&item.source, &target, None, &mut top)),
                        Err(error) => self.fail(&mut top, &item.source, Some(&item.target), error.to_string()),
                    }
                }
                OpKind::Copy => {
                    self.copy_item(&item.source, &item.target, None, &mut top);
                }
                OpKind::Move => self.move_top(&item, &mut top),
            }
            let whole = !top.had_skip && !top.had_error && !top.cancelled;
            if let Some(to) = top.placed.filter(|_| whole) {
                self.placed.push(Placed { from: item.source, to, contents: top.contents });
            }
        }
        self.result()
    }

    /// Asks when the data does not seem to fit. It still may, for example in place of what is
    /// replaced or on a file system with compression.
    fn enough_space(&mut self, prepared: &[Prepared], dest_dir: &Path) -> bool {
        let disk = |path: &Path| portable::file_identity(path).map(|(disk, _)| disk).ok();
        let dest_disk = disk(dest_dir);
        // Moving within one disk is only renaming.
        let copied = |item: &&Prepared| self.kind == OpKind::Copy || dest_disk.is_none() || disk(&item.source) != dest_disk;
        let needed = prepared.iter().filter(copied).map(|item| item.scan.bytes).sum();
        // Some remote drives do not tell and report zeros.
        match crate::sys::disk_space(dest_dir).filter(|space| space.total > 0) {
            Some(space) if needed > space.available => self.emit(OpEvent::LowSpace { needed, available: space.available }),
            _ => true,
        }
    }

    fn result(&mut self) -> OpResult {
        // A later source of this operation may have replaced an earlier one.
        self.placed.retain(|item| !self.replaced.contains(&path_key(&item.to)));
        OpResult {
            outcome: if self.aborted || self.disconnected || self.is_cancelled() {
                Outcome::Cancelled
            } else {
                Outcome::Completed
            },
            errors: std::mem::take(&mut self.errors),
            placed: std::mem::take(&mut self.placed),
            replaced: std::mem::take(&mut self.replaced),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.aborted || self.disconnected || self.cancel.load(Ordering::Relaxed)
    }

    fn emit(&mut self, event: OpEvent) -> bool {
        if self.disconnected {
            return false;
        }
        if !(self.events)(event) {
            self.disconnected = true;
            false
        } else {
            true
        }
    }

    fn preparing(&mut self, current: &Path) -> bool {
        !self.is_cancelled()
            && self.emit(OpEvent::Preparing {
                current: current.to_path_buf(),
            })
    }

    fn progress(&mut self, current: &Path) -> bool {
        self.emit(OpEvent::Progress(OpProgress {
            done_files: self.done_files,
            done_bytes: self.done_bytes,
            total_files: self.total_files,
            total_bytes: self.total_bytes,
            current: current.to_path_buf(),
        }))
    }

    fn scan(&mut self, source: &Path) -> Result<Scan, OpError> {
        if !self.preparing(source) {
            return Err(OpError {
                source: source.to_path_buf(),
                target: None,
                error: "Operace zrušena".to_string(),
            });
        }
        let metadata = fs::symlink_metadata(source).map_err(|error| OpError {
            source: source.to_path_buf(),
            target: None,
            error: error.to_string(),
        })?;
        if metadata.file_type().is_symlink() {
            return Ok(Scan { files: 1, bytes: 0 });
        }
        if metadata.is_file() {
            return Ok(Scan {
                files: 1,
                bytes: metadata.len(),
            });
        }
        if !metadata.is_dir() {
            return Ok(Scan::default());
        }

        let mut scan = Scan::default();
        let entries = fs::read_dir(source).map_err(|error| OpError {
            source: source.to_path_buf(),
            target: None,
            error: error.to_string(),
        })?;
        for entry in entries {
            if self.is_cancelled() {
                return Err(OpError {
                    source: source.to_path_buf(),
                    target: None,
                    error: "Operace zrušena".to_string(),
                });
            }
            let entry = entry.map_err(|error| OpError {
                source: source.to_path_buf(),
                target: None,
                error: error.to_string(),
            })?;
            let child = self.scan(&entry.path())?;
            scan.files = scan.files.saturating_add(child.files);
            scan.bytes = scan.bytes.saturating_add(child.bytes);
        }
        Ok(scan)
    }

    fn fail(&mut self, top: &mut TopState, source: &Path, target: Option<&Path>, error: String) {
        top.had_error = true;
        self.errors.push(OpError {
            source: source.to_path_buf(),
            target: target.map(Path::to_path_buf),
            error,
        });
    }

    /// `merge` when both are directories, which loses nothing.
    fn resolve(&mut self, source: &Path, target: &Path, merge: bool, top: &mut TopState) -> ConflictAction {
        let arrived = !merge && self.arrived.has(target, &self.dest_dir, arrived::listed);
        let action = if self.skip_all {
            ConflictAction::Skip
        } else if self.overwrite_all && (!arrived || self.overwrite_arrived) || self.keep_all && merge && !self.keep_all_directories {
            ConflictAction::Overwrite
        } else if self.keep_all {
            ConflictAction::KeepBoth
        } else {
            (self.resolver)(Conflict {
                source: source.to_path_buf(),
                target: target.to_path_buf(),
                arrived,
            })
        };
        match action {
            ConflictAction::OverwriteAll => {
                self.overwrite_all = true;
                self.overwrite_arrived |= arrived;
                self.skip_all = false;
                self.keep_all = false;
                ConflictAction::Overwrite
            }
            ConflictAction::SkipAll => {
                self.skip_all = true;
                self.overwrite_all = false;
                self.keep_all = false;
                top.had_skip = true;
                ConflictAction::Skip
            }
            ConflictAction::Skip => {
                top.had_skip = true;
                action
            }
            ConflictAction::Abort => {
                self.aborted = true;
                top.cancelled = true;
                action
            }
            ConflictAction::KeepBothAll => {
                self.keep_all = true;
                self.keep_all_directories |= merge;
                self.skip_all = false;
                self.overwrite_all = false;
                ConflictAction::KeepBoth
            }
            ConflictAction::Overwrite | ConflictAction::KeepBoth => action,
        }
    }

    fn move_top(&mut self, item: &Prepared, top: &mut TopState) {
        let source = &item.source;
        let mut target = &item.target;
        let metadata = match fs::symlink_metadata(source) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.fail(top, source, Some(target), error.to_string());
                return;
            }
        };
        if unsupported(&metadata) {
            self.fail(
                top,
                source,
                Some(target),
                "Nepodporovaný typ souboru".to_string(),
            );
            return;
        }

        let mut target_metadata = match target_metadata(target) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.fail(top, source, Some(target), error);
                return;
            }
        };
        let mut merge = metadata.is_dir()
            && target_metadata
                .as_ref()
                .is_some_and(|metadata| metadata.is_dir());
        let mut overwrite = false;
        let another;
        if target_metadata.is_some() {
            match self.resolve(source, target, merge, top) {
                ConflictAction::Overwrite => overwrite = true,
                ConflictAction::KeepBoth => {
                    another = match unused_name(target, metadata.is_dir()) {
                        Ok(another) => another,
                        Err(error) => return self.fail(top, source, Some(target), error.to_string()),
                    };
                    target = &another;
                    target_metadata = None;
                    merge = false;
                }
                ConflictAction::Skip | ConflictAction::Abort => return,
                _ => unreachable!(),
            }
        }

        let rename_overwrite = overwrite
            && !metadata.is_dir()
            && target_metadata
                .as_ref()
                .is_some_and(|metadata| !metadata.is_dir());
        if !merge && (target_metadata.is_none() || rename_overwrite) {
            if rename_overwrite && portable::same_file(source, target) {
                // POSIX rename is a successful no-op for two hard links to the
                // same inode. Removing only the source name completes the Move.
                if let Err(error) = portable::remove_file(source) {
                    self.fail(top, source, Some(target), error.to_string());
                    return;
                }
                self.arrived.add(target);
                self.replaced.insert(path_key(target));
                self.done_files = self.done_files.saturating_add(item.scan.files);
                self.done_bytes = self.done_bytes.saturating_add(item.scan.bytes);
                self.progress(source);
                return;
            }
            match fs::rename(source, target) {
                Ok(()) => {
                    self.arrived.add(target);
                    top.placed = (!rename_overwrite).then(|| target.clone());
                    if rename_overwrite {
                        self.replaced.insert(path_key(target));
                    }
                    self.done_files = self.done_files.saturating_add(item.scan.files);
                    self.done_bytes = self.done_bytes.saturating_add(item.scan.bytes);
                    self.progress(source);
                    return;
                }
                Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                    // The source is intact; use the same safe copy path as other copies.
                }
                Err(error) => {
                    self.fail(top, source, Some(target), error.to_string());
                    return;
                }
            }
        }

        if merge {
            self.copy_item(source, target, Some(ConflictAction::Overwrite), top);
        } else {
            self.copy_item(
                source,
                target,
                Some(if overwrite {
                    ConflictAction::Overwrite
                } else {
                    // No conflict was present before the EXDEV rename attempt.
                    ConflictAction::Skip
                }),
                top,
            );
        }

        if !top.had_skip && !top.had_error && !top.cancelled && !self.is_cancelled() {
            let left = self.copied.remove(source);
            top.had_error |= !left.is_empty();
            self.errors.extend(left);
        }
    }

    /// `resolved` is used by Move after it has already handled the top-level conflict.
    fn copy_item(
        &mut self,
        source: &Path,
        target: &Path,
        resolved: Option<ConflictAction>,
        top: &mut TopState,
    ) -> bool {
        if self.is_cancelled() {
            top.cancelled = true;
            return false;
        }
        let metadata = match fs::symlink_metadata(source) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.fail(top, source, Some(target), error.to_string());
                return false;
            }
        };
        if unsupported(&metadata) {
            self.fail(
                top,
                source,
                Some(target),
                "Nepodporovaný typ souboru".to_string(),
            );
            return false;
        }

        let existing = match target_metadata(target) {
            Ok(existing) => existing,
            Err(error) => {
                self.fail(top, source, Some(target), error);
                return false;
            }
        };
        let mut merge = metadata.is_dir() && existing.as_ref().is_some_and(|item| item.is_dir());
        let another;
        let mut target = target;
        let overwrite = if existing.is_some() {
            match resolved {
                Some(ConflictAction::Overwrite) => true,
                // Move uses Skip as an internal marker for an originally absent target.
                // If a target appeared meanwhile, ask rather than silently replacing it.
                _ => match self.resolve(source, target, merge, top) {
                    ConflictAction::Overwrite => true,
                    ConflictAction::KeepBoth => {
                        another = match unused_name(target, metadata.is_dir()) {
                            Ok(another) => another,
                            Err(error) => {
                                self.fail(top, source, Some(target), error.to_string());
                                return false;
                            }
                        };
                        target = &another;
                        merge = false;
                        false
                    }
                    ConflictAction::Skip | ConflictAction::Abort => return false,
                    _ => unreachable!(),
                },
            }
        } else {
            false
        };

        let original = (self.kind == OpKind::Move).then(|| Original::of(source, &metadata));
        let done = if merge && overwrite {
            self.merge_directory(source, target, top)
        } else if overwrite {
            self.copy_overwrite(source, target, &metadata, top)
        } else {
            self.copy_new(source, target, &metadata, top)
        };
        if done && !merge {
            self.arrived.add(target);
        }
        // Merging may have done a part of it.
        if merge || done && overwrite {
            self.replaced.insert(path_key(target));
        }
        // The last one to write it is the item at the top.
        top.placed = (done && !merge && !overwrite).then(|| target.to_path_buf());
        if let Some(original) = original.filter(|_| done) {
            self.copied.add(source, original);
        }
        if done && self.kind == OpKind::Copy {
            // Right away: the user may work in the destination before the operation ends.
            if let Ok(metadata) = fs::symlink_metadata(target) {
                top.contents.add(target, Stamp::of(&metadata));
            }
        }
        done
    }

    fn copy_new(
        &mut self,
        source: &Path,
        target: &Path,
        metadata: &fs::Metadata,
        top: &mut TopState,
    ) -> bool {
        if metadata.is_file() {
            return self.copy_file_new(source, target, top);
        }
        if metadata.file_type().is_symlink() {
            return self.copy_symlink_new(source, target, top);
        }
        if !metadata.is_dir() {
            self.fail(
                top,
                source,
                Some(target),
                "Nepodporovaný typ souboru".to_string(),
            );
            return false;
        }

        if let Err(error) = fs::create_dir(target) {
            self.fail(top, source, Some(target), error.to_string());
            return false;
        }
        let mut ok = self.copy_directory_children(source, target, top);
        if !self.is_cancelled() {
            if let Err(error) = preserve_mode_and_times(metadata, target) {
                self.fail(top, source, Some(target), error);
                ok = false;
            } else {
                let _ = crate::xattr::copy_all(source, target);
            }
        }
        ok
    }

    fn merge_directory(&mut self, source: &Path, target: &Path, top: &mut TopState) -> bool {
        self.copy_directory_children(source, target, top)
    }

    fn copy_directory_children(
        &mut self,
        source: &Path,
        target: &Path,
        top: &mut TopState,
    ) -> bool {
        let entries = match fs::read_dir(source) {
            Ok(entries) => entries,
            Err(error) => {
                self.fail(top, source, Some(target), error.to_string());
                return false;
            }
        };
        let mut ok = true;
        for entry in entries {
            if self.is_cancelled() {
                top.cancelled = true;
                return false;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.fail(top, source, Some(target), error.to_string());
                    ok = false;
                    continue;
                }
            };
            let child_source = entry.path();
            let child_target = target.join(entry.file_name());
            if !self.copy_item(&child_source, &child_target, None, top) {
                ok = false;
            }
        }
        ok
    }

    fn copy_file_new(&mut self, source: &Path, target: &Path, top: &mut TopState) -> bool {
        let mut input = match File::open(source) {
            Ok(file) => file,
            Err(error) => {
                self.fail(top, source, Some(target), error.to_string());
                return false;
            }
        };
        let output = match OpenOptions::new().write(true).create_new(true).open(target) {
            Ok(file) => file,
            Err(error) => {
                self.fail(top, source, Some(target), error.to_string());
                return false;
            }
        };
        let copied = self.copy_file_contents(source, target, &mut input, &output, top);
        // Panels can be used meanwhile: the user may have renamed the file or put another one in
        // its place. As long as it is open, nothing else can look like it.
        if !portable::is_at(&output, target) {
            self.fail(top, source, Some(target), NOT_THERE.to_string());
            return false;
        }
        if !copied {
            if let Err(error) = portable::remove_file(target) {
                self.fail(top, source, Some(target), error.to_string());
            }
            return false;
        }
        drop(output);
        self.finish_file(source, target, top)
    }

    fn copy_symlink_new(&mut self, source: &Path, target: &Path, top: &mut TopState) -> bool {
        let link = match fs::read_link(source) {
            Ok(link) => link,
            Err(error) => {
                self.fail(top, source, Some(target), error.to_string());
                return false;
            }
        };
        let created = fs::symlink_metadata(source).and_then(|metadata| {
            portable::symlink_like(&metadata, link, target)?;
            Ok(metadata)
        });
        match created {
            Ok(metadata) => {
                let _ = preserve_times(&metadata, target);
            }
            Err(error) => {
                self.fail(top, source, Some(target), error.to_string());
                return false;
            }
        }
        self.done_files = self.done_files.saturating_add(1);
        self.progress(source);
        true
    }

    fn copy_overwrite(
        &mut self,
        source: &Path,
        target: &Path,
        metadata: &fs::Metadata,
        top: &mut TopState,
    ) -> bool {
        // The user has agreed to replace what is there now.
        let agreed = match state(target) {
            Ok(state) => state,
            Err(error) => {
                self.fail(top, source, Some(target), error.to_string());
                return false;
            }
        };
        let staging = match self.create_staging(source, target, metadata, top) {
            Some(path) => path,
            None => return false,
        };
        let mut ok = true;
        if metadata.is_dir() {
            ok = self.copy_directory_children(source, &staging, top);
            if ok && !self.is_cancelled() {
                if let Err(error) = preserve_mode_and_times(metadata, &staging) {
                    self.fail(top, source, Some(target), error);
                    ok = false;
                } else {
                    let _ = crate::xattr::copy_all(source, &staging);
                }
            }
        }

        if !ok || self.is_cancelled() {
            top.cancelled |= self.is_cancelled();
            if let Err(error) = remove_if_exists(&staging) {
                self.fail(top, source, Some(target), error);
            }
            return false;
        }

        let unchanged = match state(target) {
            Ok(now) if now.0.is_same(&agreed.0) && now.1 == agreed.1 => Ok(()),
            Ok(_) => Err("cíl se během kopírování změnil, proto se nepřepsal".to_string()),
            Err(error) => Err(error.to_string()),
        };
        let backup = match unchanged.and_then(|()| unused_backup(target)) {
            Ok(path) => path,
            Err(error) => {
                self.fail(top, source, Some(target), error);
                if let Err(cleanup) = remove_if_exists(&staging) {
                    self.fail(top, source, Some(target), cleanup);
                }
                return false;
            }
        };
        if let Err(error) = commit_staging(&staging, target, &backup) {
            self.fail(top, source, Some(target), error);
            return false;
        }
        true
    }

    fn create_staging(
        &mut self,
        source: &Path,
        target: &Path,
        metadata: &fs::Metadata,
        top: &mut TopState,
    ) -> Option<PathBuf> {
        let parent = match target.parent() {
            Some(parent) => parent,
            None => {
                self.fail(
                    top,
                    source,
                    Some(target),
                    "Cíl nemá rodičovský adresář".to_string(),
                );
                return None;
            }
        };
        loop {
            if self.is_cancelled() {
                top.cancelled = true;
                return None;
            }
            let staging = temporary_name(parent, "tmp");
            if metadata.is_file() {
                let mut input = match File::open(source) {
                    Ok(file) => file,
                    Err(error) => {
                        self.fail(top, source, Some(target), error.to_string());
                        return None;
                    }
                };
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&staging)
                {
                    Ok(output) => {
                        if self.copy_file_contents(source, target, &mut input, &output, top) {
                            if let Err(error) =
                                preserve_mode_and_times(metadata, &staging)
                                    .map(|()| {
                                        let _ = crate::xattr::copy_all(source, &staging);
                                    })
                            {
                                self.fail(top, source, Some(target), error);
                                if let Err(cleanup) = remove_if_exists(&staging) {
                                    self.fail(top, source, Some(target), cleanup);
                                }
                                return None;
                            }
                            self.done_files = self.done_files.saturating_add(1);
                            if !self.progress(source) {
                                top.cancelled = true;
                                if let Err(cleanup) = remove_if_exists(&staging) {
                                    self.fail(top, source, Some(target), cleanup);
                                }
                                return None;
                            }
                            return Some(staging);
                        }
                        if let Err(error) = remove_if_exists(&staging) {
                            self.fail(top, source, Some(target), error);
                        }
                        return None;
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => {
                        self.fail(top, source, Some(target), error.to_string());
                        return None;
                    }
                }
            }
            if metadata.is_dir() {
                match fs::create_dir(&staging) {
                    Ok(()) => return Some(staging),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => {
                        self.fail(top, source, Some(target), error.to_string());
                        return None;
                    }
                }
            }
            if metadata.file_type().is_symlink() {
                let link = match fs::read_link(source) {
                    Ok(link) => link,
                    Err(error) => {
                        self.fail(top, source, Some(target), error.to_string());
                        return None;
                    }
                };
                match portable::symlink_like(metadata, link, &staging) {
                    Ok(()) => {
                        self.done_files = self.done_files.saturating_add(1);
                        if !self.progress(source) {
                            top.cancelled = true;
                            if let Err(cleanup) = remove_if_exists(&staging) {
                                self.fail(top, source, Some(target), cleanup);
                            }
                            return None;
                        }
                        return Some(staging);
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => {
                        self.fail(top, source, Some(target), error.to_string());
                        return None;
                    }
                }
            }
            self.fail(
                top,
                source,
                Some(target),
                "Nepodporovaný typ souboru".to_string(),
            );
            return None;
        }
    }

    fn copy_file_contents(
        &mut self,
        source: &Path,
        target: &Path,
        input: &mut File,
        mut output: &File,
        top: &mut TopState,
    ) -> bool {
        loop {
            if self.is_cancelled() {
                top.cancelled = true;
                return false;
            }
            let read = match input.read(&mut self.buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) => {
                    self.fail(top, source, Some(target), error.to_string());
                    return false;
                }
            };
            if let Err(error) = output.write_all(&self.buffer[..read]) {
                self.fail(top, source, Some(target), error.to_string());
                return false;
            }
            self.done_bytes = self.done_bytes.saturating_add(read as u64);
            if !self.progress(source) || self.is_cancelled() {
                top.cancelled = true;
                return false;
            }
        }
        true
    }

    fn finish_file(&mut self, source: &Path, target: &Path, top: &mut TopState) -> bool {
        let metadata = match fs::symlink_metadata(source) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.fail(top, source, Some(target), error.to_string());
                return false;
            }
        };
        if let Err(error) = preserve_mode_and_times(&metadata, target) {
            self.fail(top, source, Some(target), error);
            return false;
        }
        // Extended attributes and ACLs are copied best effort, like `cp -a` on filesystems
        // that may not support them.
        let _ = crate::xattr::copy_all(source, target);
        self.done_files = self.done_files.saturating_add(1);
        self.progress(source)
    }
}

fn temporary_name(directory: &Path, extension: &str) -> PathBuf {
    let number = COUNTER.fetch_add(1, Ordering::Relaxed);
    directory.join(format!(".salamander-rs-{}-{number}.{extension}", std::process::id()))
}

fn unused_backup(target: &Path) -> Result<PathBuf, String> {
    let parent = target
        .parent()
        .ok_or_else(|| "Cíl nemá rodičovský adresář".to_string())?;
    let mut names = std::iter::repeat_with(|| temporary_name(parent, "bak"));
    first_unused(&mut names).map_err(|error| error.to_string())
}

/// What is at `path`, to notice later that it is something else or has changed.
fn state(path: &Path) -> io::Result<(Original, Contents)> {
    Ok((Original::at(path)?, Contents::of(path)?))
}

const SAME_PATH: &str = "Zdroj a cíl jsou stejná cesta";
const NOT_THERE: &str = "rozpracovaný cíl mezitím někdo smazal, přejmenoval nebo nahradil, kopie proto není dokončená";

/// The first unused name like `name (2).txt`. A directory has no extension.
pub fn unused_name(path: &Path, is_dir: bool) -> io::Result<PathBuf> {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    first_unused(&mut numbered_names(&name, is_dir).map(|name| path.with_file_name(name)))
}

/// Another path would not help with other errors than that it exists, such as a name too long.
fn first_unused(paths: &mut dyn Iterator<Item = PathBuf>) -> io::Result<PathBuf> {
    for path in paths {
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(path),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("nenašlo se volné jméno"))
}

/// `name (2).txt`, `name (3).txt` and so on, after `name (2).txt` from 3.
pub fn numbered_names(name: &str, is_dir: bool) -> impl Iterator<Item = String> {
    let extension = match name.rfind('.') {
        Some(at) if at > 0 && !is_dir => match name[..at].strip_suffix(".tar") {
            Some(stem) if !stem.is_empty() => stem.len(),
            _ => at,
        },
        _ => name.len(),
    };
    let (stem, extension) = name.split_at(extension);
    let numbered = stem.strip_suffix(')').and_then(|stem| stem.rsplit_once(" (")).and_then(|(stem, number)| {
        let digits = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
        Some((stem, number.parse::<u32>().ok().filter(|number| digits && !stem.is_empty() && *number < u32::MAX)?))
    });
    let (stem, last) = numbered.unwrap_or((stem, 1));
    let (stem, extension) = (stem.to_owned(), extension.to_owned());
    (last + 1..).map(move |number| format!("{stem} ({number}){extension}"))
}

/// Returns whether the source is already in the target directory.
fn validate_source(
    source: &Path,
    target: &Path,
    canonical_dest: &Path,
    metadata: &fs::Metadata,
) -> Result<bool, String> {
    let name = source
        .file_name()
        .ok_or_else(|| "Zdroj nemá název souboru".to_string())?;
    let parent = source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let lexical_source = portable::canonicalize(parent)
        .map_err(|error| error.to_string())?
        .join(name);
    if lexical_source == target {
        return Ok(true);
    }
    let canonical_target = portable::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    if !metadata.file_type().is_symlink() {
        let canonical_source = portable::canonicalize(source).map_err(|error| error.to_string())?;
        if canonical_source == canonical_target {
            return Err(SAME_PATH.to_string());
        }
        if metadata.is_dir() && canonical_dest.starts_with(&canonical_source) {
            return Err(
                "Adresář nelze kopírovat ani přesouvat do sebe nebo vlastního podstromu"
                    .to_string(),
            );
        }
    }
    Ok(false)
}

fn target_metadata(target: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(target) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn unsupported(metadata: &fs::Metadata) -> bool {
    !metadata.is_file() && !metadata.is_dir() && !metadata.file_type().is_symlink()
}

/// For a target that was just created.
fn preserve_mode_and_times(source: &fs::Metadata, target: &Path) -> Result<(), String> {
    portable::if_supported(fs::set_permissions(target, source.permissions())).map_err(|error| error.to_string())?;
    preserve_times(source, target)
}

fn preserve_times(source: &fs::Metadata, target: &Path) -> Result<(), String> {
    portable::if_supported(crate::sys::set_times(target, source.accessed().ok(), source.modified().ok()))
        .map_err(|error| format!("Nelze nastavit časy: {error}"))
}

/// Recursive size of a file or directory tree; symlinks are counted but not followed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Measure {
    pub files: u64,
    /// Directories below the measured roots (the roots themselves are not counted).
    pub dirs: u64,
    pub bytes: u64,
    pub errors: u64,
}

impl Measure {
    pub fn add(&mut self, other: Measure) {
        self.files += other.files;
        self.dirs += other.dirs;
        self.bytes += other.bytes;
        self.errors += other.errors;
    }
}

pub fn measure(path: &Path, cancel: &AtomicBool) -> Measure {
    let mut total = Measure::default();
    let mut stack = vec![(path.to_path_buf(), true)];
    while let Some((current, is_root)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(_) => {
                total.errors += 1;
                continue;
            }
        };
        if !metadata.is_dir() {
            total.files += 1;
            if metadata.is_file() {
                total.bytes += metadata.len();
            }
            continue;
        }
        if !is_root {
            total.dirs += 1;
        }
        match fs::read_dir(&current) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => stack.push((entry.path(), false)),
                        Err(_) => total.errors += 1,
                    }
                }
            }
            Err(_) => total.errors += 1,
        }
    }
    total
}

fn remove_if_exists(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                fs::remove_dir_all(path).map_err(|error| error.to_string())
            } else {
                portable::remove_file(path).map_err(|error| error.to_string())
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn commit_staging(staging: &Path, target: &Path, backup: &Path) -> Result<(), String> {
    if let Err(error) = fs::rename(target, backup) {
        let mut message = format!("Nelze zálohovat cíl {}: {error}", target.to_string_lossy());
        if let Err(cleanup) = remove_if_exists(staging) {
            message.push_str(&format!(
                "; navíc nelze odstranit staging {}: {cleanup}",
                staging.to_string_lossy()
            ));
        }
        return Err(message);
    }

    if let Err(error) = fs::rename(staging, target) {
        let main = format!(
            "Nelze dokončit přepsání cíle {}: {error}",
            target.to_string_lossy()
        );
        if let Err(rollback) = fs::rename(backup, target) {
            return Err(format!(
                "{main}; rollback selhal: {rollback}; zachovaný backup {} a staging {}",
                backup.to_string_lossy(),
                staging.to_string_lossy()
            ));
        }
        let mut message = main;
        if let Err(cleanup) = remove_if_exists(staging) {
            message.push_str(&format!(
                "; navíc nelze odstranit staging {}: {cleanup}",
                staging.to_string_lossy()
            ));
        }
        return Err(message);
    }

    if let Err(error) = remove_if_exists(backup) {
        return Err(format!(
            "Cíl byl přepsán, ale backup {} nelze odstranit: {error}",
            backup.to_string_lossy()
        ));
    }
    Ok(())
}

/// Android has no trash of its own, see `trashcan`.
#[cfg(not(target_os = "android"))]
pub fn trash_paths(paths: Vec<PathBuf>) -> Vec<OpError> {
    let mut errors = Vec::new();
    for path in paths {
        if let Err(error) = trash::delete(&path) {
            errors.push(OpError {
                source: path,
                target: None,
                error: trash_error(error),
            });
        }
    }
    errors
}

/// The beginning of messages of the system about the trash.
pub const TRASH_FAILED: &str = "Nelze přesunout do koše";

/// The library describes its errors for programmers and in English.
#[cfg(not(target_os = "android"))]
fn trash_error(error: trash::Error) -> String {
    match error {
        #[cfg(target_os = "linux")]
        trash::Error::FileSystem { path, source } => format!("{TRASH_FAILED}: {}: {source}", path.to_string_lossy()),
        trash::Error::Os { description, .. } => format!("{TRASH_FAILED}: {description}"),
        // Windows says no more when a program uses the file.
        trash::Error::Unknown { .. } if cfg!(windows) => TRASH_FAILED.to_owned(),
        trash::Error::Unknown { description } => format!("{TRASH_FAILED}: {description}"),
        trash::Error::CouldNotAccess { .. } => format!("{TRASH_FAILED}: soubor neexistuje nebo k němu nemáte přístup"),
        trash::Error::TargetedRoot => format!("{TRASH_FAILED}: je to kořenový adresář"),
        error => format!("{TRASH_FAILED}: {error}"),
    }
}

pub fn delete_permanently(paths: Vec<PathBuf>) -> Vec<OpError> {
    let mut errors = Vec::new();
    for path in paths {
        let result = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                fs::remove_dir_all(&path)
            }
            Ok(_) => portable::remove_file(&path),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            errors.push(OpError {
                source: path,
                target: None,
                error: error.to_string(),
            });
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tempfile::TempDir;

    fn no_cancel() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    fn run(op: Op, resolver: impl FnMut(Conflict) -> ConflictAction) -> OpResult {
        let cancel = no_cancel();
        execute(op, |_| true, resolver, &cancel)
    }

    fn copy(sources: Vec<PathBuf>, dest: &Path) -> Op {
        Op {
            kind: OpKind::Copy,
            sources,
            dest_dir: dest.to_path_buf(),
        }
    }

    #[test]
    fn recursive_copy_preserves_tree_and_relative_symlink() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("a");
        let dest = temp.path().join("dest");
        fs::create_dir_all(source.join("b")).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("x.txt"), "x").unwrap();
        fs::write(source.join("b/y.txt"), "y").unwrap();
        let linked = crate::portable::test_symlink("b", source.join("link"))
            && crate::portable::test_symlink("missing-target", source.join("broken"));

        let result = run(copy(vec![source], &dest), |_| ConflictAction::Abort);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.outcome, Outcome::Completed);
        assert_eq!(fs::read(dest.join("a/x.txt")).unwrap(), b"x");
        assert_eq!(fs::read(dest.join("a/b/y.txt")).unwrap(), b"y");
        if !linked {
            return;
        }
        assert_eq!(fs::read_link(dest.join("a/link")).unwrap(), Path::new("b"));
        // On Windows only a link of the right type can be followed.
        assert_eq!(fs::read(dest.join("a/link/y.txt")).unwrap(), b"y");
        assert!(fs::symlink_metadata(dest.join("a/link"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_link(dest.join("a/broken")).unwrap(),
            Path::new("missing-target")
        );
    }

    #[test]
    fn conflict_skip_preserves_both_files() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source.txt");
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(&source, "new").unwrap();
        fs::write(dest.join("source.txt"), "old").unwrap();

        let result = run(copy(vec![source.clone()], &dest), |_| ConflictAction::Skip);
        assert!(result.errors.is_empty());
        assert_eq!(fs::read_to_string(source).unwrap(), "new");
        assert_eq!(fs::read_to_string(dest.join("source.txt")).unwrap(), "old");
    }

    #[test]
    fn conflict_overwrite_replaces_file() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source.txt");
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(&source, "new").unwrap();
        fs::write(dest.join("source.txt"), "old").unwrap();

        let result = run(copy(vec![source], &dest), |_| ConflictAction::Overwrite);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(fs::read_to_string(dest.join("source.txt")).unwrap(), "new");
    }

    #[test]
    fn move_overwrite_between_hard_links_removes_source_name() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source.txt");
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(&source, "contents").unwrap();
        fs::hard_link(&source, dest.join("source.txt")).unwrap();

        let result = run(
            Op {
                kind: OpKind::Move,
                sources: vec![source.clone()],
                dest_dir: dest.clone(),
            },
            |_| ConflictAction::Overwrite,
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(!source.exists());
        assert_eq!(
            fs::read_to_string(dest.join("source.txt")).unwrap(),
            "contents"
        );
    }

    #[test]
    fn directory_merge_preserves_unrelated_target() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("tree");
        let dest = temp.path().join("dest");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::create_dir_all(dest.join("tree")).unwrap();
        fs::write(source.join("sub/new.txt"), "new").unwrap();
        fs::write(dest.join("tree/unrelated.txt"), "keep").unwrap();

        let result = run(copy(vec![source], &dest), |_| ConflictAction::Overwrite);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            fs::read_to_string(dest.join("tree/sub/new.txt")).unwrap(),
            "new"
        );
        assert_eq!(
            fs::read_to_string(dest.join("tree/unrelated.txt")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn skip_all_does_not_call_resolver_again() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("tree");
        let dest = temp.path().join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir_all(dest.join("tree")).unwrap();
        for name in ["one", "two"] {
            fs::write(source.join(name), "new").unwrap();
            fs::write(dest.join("tree").join(name), "old").unwrap();
        }
        let mut calls = 0;
        let result = run(copy(vec![source], &dest), |_| {
            calls += 1;
            if calls == 1 {
                ConflictAction::Overwrite
            } else {
                ConflictAction::SkipAll
            }
        });
        assert!(result.errors.is_empty());
        assert_eq!(calls, 2);
        assert_eq!(fs::read_to_string(dest.join("tree/one")).unwrap(), "old");
        assert_eq!(fs::read_to_string(dest.join("tree/two")).unwrap(), "old");
    }

    fn moving(sources: Vec<PathBuf>, dest: &Path) -> Op {
        Op { kind: OpKind::Move, ..copy(sources, dest) }
    }

    /// Something is added to the source while it is being moved.
    #[test]
    fn move_keeps_what_was_added_meanwhile() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("tree");
        let dest = temp.path().join("dest");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::create_dir_all(dest.join("tree")).unwrap();
        fs::write(source.join("sub/a.txt"), "a").unwrap();
        let mut added = false;
        let events = |event| {
            // The second report about the file comes when it has been copied.
            if matches!(event, OpEvent::Progress(state) if state.done_files == 1) && !added {
                added = true;
                fs::write(source.join("late.txt"), "late").unwrap();
                fs::write(source.join("sub/late.txt"), "late").unwrap();
            }
            true
        };
        let result = execute(moving(vec![source.clone()], &dest), events, |_| ConflictAction::Overwrite, &no_cancel());
        assert!(added);
        for name in ["late.txt", "sub/late.txt"] {
            // Whether the copying has still noticed it depends on the system.
            assert!(source.join(name).exists() || dest.join("tree").join(name).exists(), "{name} is lost");
        }
        assert!(!source.join("sub/a.txt").exists());
        assert_eq!(fs::read_to_string(dest.join("tree/sub/a.txt")).unwrap(), "a");
        assert_eq!(result.errors.is_empty(), !source.exists(), "{:?}", result.errors);
    }

    #[test]
    fn overwrite_all_asks_before_losing_another_source() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let temp = TempDir::new().unwrap();
            let path = |name: &str| temp.path().join(name);
            for (name, text) in [("1/a.txt", "first"), ("2/A.txt", "second"), ("dest/a.txt", "old"), ("dest/A.txt", "old")] {
                fs::create_dir_all(path(name).parent().unwrap()).unwrap();
                fs::write(path(name), text).unwrap();
            }
            for (name, text) in [("1/b.txt", "first"), ("2/b.txt", "second"), ("dest/b.txt", "old")] {
                fs::write(path(name), text).unwrap();
            }
            // Whole directories: the first is moved in one piece, the second is merged into it.
            for (name, text) in [("1/dir/x/c.txt", "first"), ("2/dir/x/c.txt", "second"), ("2/dir/d.txt", "second")] {
                fs::create_dir_all(path(name).parent().unwrap()).unwrap();
                fs::write(path(name), text).unwrap();
            }
            let sources = ["1/b.txt", "2/b.txt", "1/dir", "2/dir"].map(path).to_vec();
            let mut asked = Vec::new();
            let result = run(Op { kind, ..copy(sources, &path("dest")) }, |conflict| {
                asked.push((conflict.target.file_name().unwrap().to_owned(), conflict.arrived));
                if conflict.arrived { ConflictAction::Skip } else { ConflictAction::OverwriteAll }
            });
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(asked, [("b.txt".into(), false), ("b.txt".into(), true), ("c.txt".into(), true)]);
            assert_eq!(fs::read_to_string(path("dest/b.txt")).unwrap(), "first");
            assert_eq!(fs::read_to_string(path("2/b.txt")).unwrap(), "second");
            assert_eq!(fs::read_to_string(path("dest/dir/x/c.txt")).unwrap(), "first");
            assert_eq!(fs::read_to_string(path("2/dir/x/c.txt")).unwrap(), "second");
            assert_eq!(fs::read_to_string(path("dest/dir/d.txt")).unwrap(), "second");

            // Confirmed for them as well. A disk that tells the case has two files there.
            let one = portable::same_file(&path("dest/a.txt"), &path("dest/A.txt"));
            let sources = ["1/a.txt", "2/A.txt"].map(path).to_vec();
            let mut asked = 0;
            run(Op { kind, ..copy(sources, &path("dest")) }, |_| {
                asked += 1;
                ConflictAction::OverwriteAll
            });
            assert_eq!(asked, if one { 2 } else { 1 });
            assert_eq!(fs::read_to_string(path("dest/a.txt")).unwrap(), if one { "second" } else { "first" });
            assert_eq!(fs::read_to_string(path("dest/A.txt")).unwrap(), "second");
        }
    }

    #[test]
    fn overwrite_all_asks_before_losing_what_was_kept_too() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let temp = TempDir::new().unwrap();
            let path = |name: &str| temp.path().join(name);
            for name in ["src/x", "src/y", "src/x (2)", "dest/x", "dest/y"] {
                fs::create_dir_all(path(name).parent().unwrap()).unwrap();
                fs::write(path(name), name).unwrap();
            }
            let mut asked = Vec::new();
            let result = run(Op { kind, ..copy(["src/x", "src/y", "src/x (2)"].map(path).to_vec(), &path("dest")) }, |conflict| {
                asked.push((conflict.target.file_name().unwrap().to_owned(), conflict.arrived));
                match asked.len() {
                    1 => ConflictAction::KeepBoth,
                    2 => ConflictAction::OverwriteAll,
                    _ => ConflictAction::Skip,
                }
            });
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(asked, [("x".into(), false), ("y".into(), false), ("x (2)".into(), true)]);
            for (name, text) in [("dest/x", "dest/x"), ("dest/x (2)", "src/x"), ("dest/y", "src/y"), ("src/x (2)", "src/x (2)")] {
                assert_eq!(fs::read_to_string(path(name)).unwrap(), text, "{name}");
            }
        }
    }

    /// Panels can be used while an operation runs in the background.
    #[test]
    fn unfinished_copy_leaves_what_has_taken_its_place() {
        for cancelled in [true, false] {
            for removed in [true, false] {
                let temp = TempDir::new().unwrap();
                let path = |name: &str| temp.path().join(name);
                for name in ["src", "new", "dst"] {
                    fs::create_dir(path(name)).unwrap();
                }
                fs::write(path("src/x"), vec![1; 3 * BUFFER_SIZE]).unwrap();
                fs::write(path("new/x"), "new").unwrap();
                let cancel = no_cancel();
                let mut moved = false;
                let events = |event| {
                    let OpEvent::Progress(progress) = event else { return true };
                    if !moved && progress.done_bytes > 0 {
                        moved = true;
                        if removed {
                            fs::remove_file(path("dst/x")).unwrap();
                        } else {
                            fs::rename(path("dst/x"), path("dst/partial")).unwrap();
                        }
                        let result = run(moving(vec![path("new/x")], &path("dst")), |_| panic!("nothing is there"));
                        assert!(result.errors.is_empty(), "{:?}", result.errors);
                        cancel.store(cancelled, Ordering::Relaxed);
                    }
                    true
                };
                let result = execute(copy(vec![path("src/x")], &path("dst")), events, |_| panic!("nothing is there"), &cancel);
                assert!(moved);
                assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
                assert_eq!(result.errors[0].error, NOT_THERE);
                assert!(result.placed.is_empty());
                assert_eq!(fs::read_to_string(path("dst/x")).unwrap(), "new");
                assert_eq!(fs::metadata(path("src/x")).unwrap().len(), 3 * BUFFER_SIZE as u64);
            }
        }
    }

    /// The same for a file the user has agreed to replace.
    #[test]
    fn another_file_is_not_replaced() {
        for whole in [false, true] {
            let temp = TempDir::new().unwrap();
            let path = |name: &str| temp.path().join(name);
            for name in ["src", "new", "dst"] {
                fs::create_dir(path(name)).unwrap();
            }
            fs::write(path("src/x"), vec![1; 3 * BUFFER_SIZE]).unwrap();
            fs::write(path("new/x"), "new").unwrap();
            fs::write(path("dst/x"), "old").unwrap();
            let mut moved = false;
            let events = |event| {
                if matches!(event, OpEvent::Progress(progress) if progress.done_bytes > 0) && !moved {
                    moved = true;
                    if whole {
                        run(moving(vec![path("new/x")], &path("dst")), |_| ConflictAction::Overwrite);
                    }
                }
                true
            };
            let result = execute(copy(vec![path("src/x")], &path("dst")), events, |_| ConflictAction::Overwrite, &no_cancel());
            assert!(moved);
            assert_eq!(result.errors.len(), usize::from(whole), "{:?}", result.errors);
            assert_eq!(fs::read(path("dst/x")).unwrap() == b"new", whole);
            assert_eq!(fs::read_dir(path("dst")).unwrap().count(), 1);
        }
    }

    #[test]
    fn name_too_long_for_a_number() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let temp = TempDir::new().unwrap();
            let name = "x".repeat(255);
            let (source, dest) = (temp.path().join("src"), temp.path().join("dest"));
            for directory in [&source, &dest] {
                fs::create_dir(directory).unwrap();
                fs::write(directory.join(&name), directory.to_string_lossy().as_bytes()).unwrap();
                fs::write(directory.join("y"), "y").unwrap();
            }
            let op = Op { kind, ..copy(vec![source.join(&name), source.join("y")], &dest) };
            let result = run(op, |_| ConflictAction::KeepBothAll);
            assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
            assert!(source.join(&name).exists() && dest.join("y (2)").exists());
            assert!(unused_name(&dest.join(&name), false).is_err());
        }
    }

    #[test]
    fn names_with_numbers() {
        let first = |name: &str, is_dir| numbered_names(name, is_dir).next().unwrap();
        assert_eq!(first("a.txt", false), "a (2).txt");
        assert_eq!(first("a (2).txt", false), "a (3).txt");
        assert_eq!(first("záloha.tar.gz", false), "záloha (2).tar.gz");
        assert_eq!(first("Makefile", false), "Makefile (2)");
        assert_eq!(first(".bashrc", false), ".bashrc (2)");
        assert_eq!(first(".tar.gz", false), ".tar (2).gz");
        assert_eq!(first("v1.2", true), "v1.2 (2)");
        assert_eq!(first("(1).txt", false), "(1) (2).txt");
        assert_eq!(first("a (+1).txt", false), "a (+1) (2).txt");
        assert_eq!(first("a (99999999999).txt", false), "a (99999999999) (2).txt");
        assert_eq!(numbered_names("a", false).nth(9).unwrap(), "a (11)");
    }

    #[test]
    fn keep_both() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let temp = TempDir::new().unwrap();
            let path = |name: &str| temp.path().join(name);
            let read = |name: &str| fs::read_to_string(path(name)).unwrap();
            for name in ["src/a.txt", "src/dir/b.txt", "src/dir/c.txt", "dest/a.txt", "dest/a (2).txt", "dest/dir/b.txt"] {
                fs::create_dir_all(path(name).parent().unwrap()).unwrap();
                fs::write(path(name), name).unwrap();
            }
            // A file with a file next to it, the directory is merged at first.
            let sources = ["src/a.txt", "src/dir"].map(path).to_vec();
            let result = run(Op { kind, ..copy(sources, &path("dest")) }, |_| ConflictAction::KeepBothAll);
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!((read("dest/a.txt"), read("dest/a (2).txt")), ("dest/a.txt".into(), "dest/a (2).txt".into()));
            assert_eq!(read("dest/a (3).txt"), "src/a.txt");
            assert_eq!((read("dest/dir/b.txt"), read("dest/dir/b (2).txt")), ("dest/dir/b.txt".into(), "src/dir/b.txt".into()));
            assert_eq!(read("dest/dir/c.txt"), "src/dir/c.txt");
            assert_eq!(path("src/a.txt").exists() || path("src/dir").exists(), kind == OpKind::Copy);

            // The whole directory next to the other one.
            fs::create_dir_all(path("src/dir")).unwrap();
            fs::write(path("src/dir/d.txt"), "new").unwrap();
            let mut asked = 0;
            let result = run(Op { kind, ..copy(vec![path("src/dir")], &path("dest")) }, |_| {
                asked += 1;
                ConflictAction::KeepBoth
            });
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!((asked, read("dest/dir (2)/d.txt")), (1, "new".into()));
            assert!(!path("dest/dir/d.txt").exists());
            assert_eq!(path("src/dir").exists(), kind == OpKind::Copy);
        }
    }

    #[test]
    fn copy_next_to_the_original() {
        let temp = TempDir::new().unwrap();
        let path = |name: &str| temp.path().join(name);
        fs::create_dir(path("dir")).unwrap();
        fs::write(path("dir/a.txt"), "a").unwrap();
        fs::write(path("b.txt"), "b").unwrap();
        for _ in 0..2 {
            let result = run(copy(vec![path("dir"), path("b.txt")], temp.path()), |_| panic!("nothing to ask about"));
            assert!(result.errors.is_empty(), "{:?}", result.errors);
        }
        for name in ["dir", "dir (2)", "dir (3)"] {
            assert_eq!(fs::read_to_string(path(name).join("a.txt")).unwrap(), "a");
        }
        assert!(path("b (2).txt").exists() && path("b (3).txt").exists());
        // Through a link the target is the source itself.
        #[cfg(unix)]
        {
            fs::create_dir(path("links")).unwrap();
            std::os::unix::fs::symlink(path("b.txt"), path("links/b.txt")).unwrap();
            let result = run(copy(vec![path("b.txt")], &path("links")), |_| panic!("nothing to ask about"));
            assert_eq!((result.errors.len(), fs::read_dir(path("links")).unwrap().count()), (1, 1));
        }
        // Moving there has no meaning.
        let result = run(Op { kind: OpKind::Move, ..copy(vec![path("b.txt")], temp.path()) }, |_| panic!("nothing to ask about"));
        assert_eq!(result.errors.len(), 1);
        assert!(path("b.txt").exists() && !path("b (4).txt").exists());
    }

    #[test]
    fn move_merge_nested_skip_preserves_entire_top_level_source() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("tree");
        let dest = temp.path().join("dest");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::create_dir_all(dest.join("tree/sub")).unwrap();
        fs::write(source.join("sub/skip.txt"), "source skip").unwrap();
        fs::write(source.join("sub/copied.txt"), "copied").unwrap();
        fs::write(dest.join("tree/sub/skip.txt"), "target keep").unwrap();
        fs::write(dest.join("tree/unrelated.txt"), "unrelated").unwrap();

        let result = run(
            Op {
                kind: OpKind::Move,
                sources: vec![source.clone()],
                dest_dir: dest.clone(),
            },
            |conflict| {
                if fs::symlink_metadata(&conflict.source).unwrap().is_dir() {
                    ConflictAction::Overwrite
                } else {
                    ConflictAction::Skip
                }
            },
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(source.join("sub/skip.txt").exists());
        assert!(source.join("sub/copied.txt").exists());
        assert_eq!(
            fs::read_to_string(dest.join("tree/sub/skip.txt")).unwrap(),
            "target keep"
        );
        assert_eq!(
            fs::read_to_string(dest.join("tree/sub/copied.txt")).unwrap(),
            "copied"
        );
        assert_eq!(
            fs::read_to_string(dest.join("tree/unrelated.txt")).unwrap(),
            "unrelated"
        );
    }

    #[test]
    fn only_new_whole_items_can_be_undone() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let temp = TempDir::new().unwrap();
            let [source, dest] = ["source", "dest"].map(|name| temp.path().join(name));
            for path in ["source/new", "source/merged", "dest/merged"] {
                fs::create_dir_all(temp.path().join(path)).unwrap();
            }
            for path in ["source/new/x", "source/merged/x", "source/over", "source/both", "source/skip", "dest/over", "dest/both", "dest/skip"] {
                fs::write(temp.path().join(path), path).unwrap();
            }
            let sources = ["new", "merged", "over", "both", "skip"].map(|name| source.join(name)).to_vec();
            let result = run(Op { kind, sources, dest_dir: dest.clone() }, |conflict| {
                match conflict.source.file_name().unwrap().to_str().unwrap() {
                    "both" => ConflictAction::KeepBoth,
                    "skip" => ConflictAction::Skip,
                    _ => ConflictAction::Overwrite,
                }
            });
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            let dest = portable::canonicalize(&dest).unwrap();
            let placed: Vec<_> = result.placed.iter().map(|item| (item.from.clone(), item.to.clone())).collect();
            assert_eq!(placed, [(source.join("new"), dest.join("new")), (source.join("both"), dest.join("both (2)"))]);
            if kind == OpKind::Copy {
                continue;
            }
            // Back to two directories, one of the names is used again.
            let other = temp.path().join("other");
            fs::create_dir(&other).unwrap();
            fs::write(source.join("both"), "newer").unwrap();
            let back = vec![(dest.join("new"), other.join("renamed")), (dest.join("both (2)"), source.join("both"))];
            let mut asked = Vec::new();
            let resolver = |conflict: Conflict| {
                asked.push(conflict.target);
                ConflictAction::KeepBoth
            };
            let result = move_to(back, |_| true, resolver, &no_cancel());
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(asked.len(), 1);
            assert_eq!(result.placed.len(), 2);
            assert_eq!(fs::read_to_string(other.join("renamed/x")).unwrap(), "source/new/x");
            assert_eq!(fs::read_to_string(source.join("both")).unwrap(), "newer");
            assert_eq!(fs::read_to_string(source.join("both (2)")).unwrap(), "source/both");
        }
    }

    #[test]
    fn work_in_a_copied_directory_is_noticed() {
        type Change = fn(&Path);
        let changes: [(&str, Change); 4] = [
            ("nothing", |_| {}),
            ("changed", |tree| fs::write(tree.join("sub/x"), "longer than before").unwrap()),
            ("added", |tree| fs::write(tree.join("sub/new"), "").unwrap()),
            ("removed", |tree| fs::remove_file(tree.join("y")).unwrap()),
        ];
        for (name, change) in changes {
            // Before the operation ends and after it.
            for during in [true, false] {
                let temp = TempDir::new().unwrap();
                let path = |name: &str| temp.path().join(name);
                fs::create_dir_all(path("source/tree/sub/empty")).unwrap();
                fs::create_dir(path("dest")).unwrap();
                for file in ["source/tree/sub/x", "source/tree/y", "source/over", "dest/over"] {
                    fs::write(path(file), file).unwrap();
                }
                portable::test_symlink("y", path("source/tree/link"));
                let sources = vec![path("source/tree"), path("source/over")];
                let result = run(Op { kind: OpKind::Copy, sources, dest_dir: path("dest") }, |_| {
                    if during {
                        change(&path("dest/tree"));
                    }
                    ConflictAction::Skip
                });
                assert!(result.errors.is_empty(), "{:?}", result.errors);
                let [copy] = &result.placed[..] else { panic!("{:?}", result.placed) };
                if !during {
                    assert_eq!(Contents::of(&copy.to).unwrap(), copy.contents);
                    change(&copy.to);
                }
                assert_eq!(Contents::of(&copy.to).unwrap() == copy.contents, name == "nothing", "{name} {during}");
            }
        }
    }

    #[test]
    fn copy_and_move_reject_self_and_directory_subtree() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let temp = TempDir::new().unwrap();
            let source = temp.path().join("tree");
            fs::create_dir_all(source.join("sub")).unwrap();
            fs::write(source.join("file.txt"), "keep").unwrap();

            let same = run(
                Op {
                    kind,
                    sources: vec![source.join("file.txt")],
                    dest_dir: source.clone(),
                },
                |_| ConflictAction::Overwrite,
            );
            // A copy gets another name.
            assert_eq!(same.errors.is_empty(), kind == OpKind::Copy);
            assert_eq!(source.join("file (2).txt").exists(), kind == OpKind::Copy);
            assert_eq!(fs::read_to_string(source.join("file.txt")).unwrap(), "keep");

            let nested = run(
                Op {
                    kind,
                    sources: vec![source.clone()],
                    dest_dir: source.join("sub"),
                },
                |_| ConflictAction::Overwrite,
            );
            assert!(!nested.errors.is_empty());
            assert!(source.join("file.txt").exists());
            assert!(!source.join("sub/tree").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn fifo_is_rejected_without_opening_it() {
        let temp = TempDir::new().unwrap();
        let fifo = temp.path().join("fifo");
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());

        let result = run(copy(vec![fifo.clone()], &dest), |_| ConflictAction::Abort);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.errors[0].error, "Nepodporovaný typ souboru");
        assert!(fifo.exists());
        assert!(target_metadata(&dest.join("fifo")).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn failed_staging_preserves_move_source_and_original_target() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("tree");
        let dest = temp.path().join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("good.txt"), "source").unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(source.join("fifo"))
            .status()
            .unwrap();
        assert!(status.success());
        fs::write(dest.join("tree"), "original target").unwrap();

        let result = run(
            Op {
                kind: OpKind::Move,
                sources: vec![source.clone()],
                dest_dir: dest.clone(),
            },
            |_| ConflictAction::Overwrite,
        );
        assert!(result
            .errors
            .iter()
            .any(|error| error.error == "Nepodporovaný typ souboru"));
        assert_eq!(
            fs::read_to_string(dest.join("tree")).unwrap(),
            "original target"
        );
        assert_eq!(
            fs::read_to_string(source.join("good.txt")).unwrap(),
            "source"
        );
        assert!(source.join("fifo").exists());
    }

    #[test]
    fn preset_cancel_changes_nothing() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source.txt");
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(&source, "source").unwrap();
        fs::write(dest.join("unrelated"), "keep").unwrap();
        let cancel = AtomicBool::new(true);

        let result = execute(
            copy(vec![source.clone()], &dest),
            |_| true,
            |_| ConflictAction::Abort,
            &cancel,
        );
        assert_eq!(result.outcome, Outcome::Cancelled);
        assert_eq!(fs::read_to_string(source).unwrap(), "source");
        assert_eq!(fs::read_to_string(dest.join("unrelated")).unwrap(), "keep");
        assert!(target_metadata(&dest.join("source.txt")).unwrap().is_none());
    }

    #[test]
    fn start_delivers_exactly_one_finished_to_live_receiver() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source.txt");
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(&source, "contents").unwrap();
        let (events_tx, events_rx) = async_channel::bounded(16);
        let (_replies_tx, replies_rx) = mpsc::channel();

        let handle = start(
            copy(vec![source], &dest),
            events_tx,
            replies_rx,
            no_cancel(),
            Arc::default(),
        );
        let mut finished = 0;
        while let Ok(event) = events_rx.recv_blocking() {
            if matches!(event, OpEvent::Finished(_)) {
                finished += 1;
            }
        }
        handle.join().unwrap();
        assert_eq!(finished, 1);
        assert_eq!(
            fs::read_to_string(dest.join("source.txt")).unwrap(),
            "contents"
        );
    }

    #[test]
    fn paused_operation_waits_and_can_be_cancelled() {
        for cancelled in [false, true] {
            let temp = TempDir::new().unwrap();
            let dest = temp.path().join("dest");
            fs::create_dir(&dest).unwrap();
            fs::write(temp.path().join("a.txt"), "contents").unwrap();
            let (events_tx, events_rx) = async_channel::unbounded();
            let (_replies_tx, replies_rx) = mpsc::channel();
            let (cancel, paused) = (no_cancel(), Arc::new(AtomicBool::new(true)));
            let op = copy(vec![temp.path().join("a.txt")], &dest);
            let handle = start(op, events_tx, replies_rx, Arc::clone(&cancel), Arc::clone(&paused));
            thread::sleep(Duration::from_millis(150));
            assert!(events_rx.is_empty() && !handle.is_finished());
            if cancelled { &cancel } else { &paused }.store(cancelled, Ordering::Relaxed);
            handle.join().unwrap();
            assert_eq!(dest.join("a.txt").exists(), !cancelled);
        }
    }

    /// A file with a hole may have more bytes than the disk.
    #[cfg(unix)]
    #[test]
    fn asks_when_the_data_does_not_fit() {
        let temp = TempDir::new().unwrap();
        let (source, dest) = (temp.path().join("big"), temp.path().join("dest"));
        fs::create_dir(&dest).unwrap();
        let space = crate::sys::disk_space(temp.path()).unwrap();
        File::create(&source).unwrap().set_len(space.available + (1 << 36)).unwrap();
        for kind in [OpKind::Copy, OpKind::Move] {
            let mut asked = 0;
            let events = |event| {
                if let OpEvent::LowSpace { needed, available } = event {
                    assert!(needed > available);
                    asked += 1;
                    return false;
                }
                true
            };
            let op = Op { kind, ..copy(vec![source.clone()], &dest) };
            let result = execute(op, events, |_| ConflictAction::Abort, &no_cancel());
            // Within one disk it is only renamed.
            assert_eq!((asked, result.outcome == Outcome::Cancelled), if kind == OpKind::Copy { (1, true) } else { (0, false) });
            assert_eq!(dest.join("big").exists(), kind == OpKind::Move);
        }
    }

    #[test]
    fn disconnected_event_receiver_exits_without_waiting_for_reply() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source.txt");
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(&source, "new").unwrap();
        fs::write(dest.join("source.txt"), "old").unwrap();
        let (events_tx, events_rx) = async_channel::bounded(1);
        let (_replies_tx, replies_rx) = mpsc::channel();
        drop(events_rx);

        let handle = start(
            copy(vec![source], &dest),
            events_tx,
            replies_rx,
            no_cancel(),
            Arc::default(),
        );
        handle.join().unwrap();
        assert_eq!(fs::read_to_string(dest.join("source.txt")).unwrap(), "old");
    }

    #[test]
    fn disconnect_after_conflict_event_interrupts_reply_wait() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source.txt");
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(&source, "new").unwrap();
        fs::write(dest.join("source.txt"), "old").unwrap();
        let (events_tx, events_rx) = async_channel::bounded(8);
        let (_replies_tx, replies_rx) = mpsc::channel();

        let handle = start(
            copy(vec![source], &dest),
            events_tx,
            replies_rx,
            no_cancel(),
            Arc::default(),
        );
        loop {
            match events_rx.recv_blocking() {
                Ok(OpEvent::Conflict(_)) => break,
                Ok(_) => {}
                Err(error) => panic!("operation ended before conflict: {error}"),
            }
        }
        drop(events_rx);
        handle.join().unwrap();
        assert_eq!(fs::read_to_string(dest.join("source.txt")).unwrap(), "old");
    }

    #[test]
    fn copy_preserves_modification_time() {
        use crate::portable::MetadataExt;
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("tree");
        let dest = temp.path().join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("file"), "x").unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_234_567_890);
        crate::sys::set_times(&source.join("file"), None, Some(old)).unwrap();
        crate::sys::set_times(&source, None, Some(old)).unwrap();

        let result = run(copy(vec![source], &dest), |_| ConflictAction::Abort);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(fs::metadata(dest.join("tree/file")).unwrap().mtime(), 1_234_567_890);
        assert_eq!(fs::metadata(dest.join("tree")).unwrap().mtime(), 1_234_567_890);
    }

    #[test]
    fn measure_counts_tree_without_following_symlinks() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("tree");
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("one"), "12345").unwrap();
        fs::write(root.join("a/b/two"), "123").unwrap();
        let linked = crate::portable::test_symlink("/", root.join("a/root-link"));

        let measured = measure(&root, &AtomicBool::new(false));
        assert_eq!(
            measured,
            Measure {
                files: 2 + u64::from(linked),
                dirs: 2,
                bytes: 8,
                errors: 0
            }
        );
    }

    #[test]
    fn commit_missing_staging_rolls_back_original_target() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("target");
        let staging = temp.path().join("missing-staging");
        let backup = temp.path().join("backup");
        fs::write(&target, "original").unwrap();

        let error = commit_staging(&staging, &target, &backup).unwrap_err();
        assert!(!error.is_empty());
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
        assert!(!backup.exists());
        assert!(!staging.exists());
    }

    #[test]
    fn successful_commit_replaces_target_and_removes_backup() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("target");
        let staging = temp.path().join("staging");
        let backup = temp.path().join("backup");
        fs::write(&target, "old").unwrap();
        fs::write(&staging, "new").unwrap();

        commit_staging(&staging, &target, &backup).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert!(!staging.exists());
        assert!(!backup.exists());
    }
}
