//! The core as the Android application sees it: plain functions over text.
//!
//! Every answer is one string of fields separated by NUL, which no file name can contain;
//! it crosses JNI in one piece instead of thousands of small objects.

use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::archive::{self, ExtractRequest, JobResult, PackFormat};
use crate::model::{self, CompareItem, EntryKind, FileEntry, Mask, OpError};
use crate::ops::{self, ConflictAction, Op, OpEvent, OpKind, Outcome};
use crate::drive::servers::{AuthMethod, Protocol, Server};
use crate::drive::{self, transfer, Drives, ItemKind, Place};
use crate::attrs::{self, AttrChange, ModeChange};
use crate::{portable, search, textfile, trashcan};

/// What a running job needs from the application.
pub trait Ui {
    /// `done` and `total` are bytes; `total` is 0 when unknown.
    fn progress(&mut self, path: &str, done: u64, total: u64);
    fn conflict(&mut self, source: &str, target: &str) -> ConflictAction;
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn seconds(time: Option<SystemTime>) -> String {
    match time.map(|time| time.duration_since(UNIX_EPOCH)) {
        Some(Ok(duration)) => duration.as_secs().to_string(),
        Some(Err(before)) => format!("-{}", before.duration().as_secs()),
        None => String::new(),
    }
}

/// `d`irectory, `f`ile, `a`rchive, `l`ink (`L` to a directory), `o`ther.
fn kind(entry: &FileEntry) -> &'static str {
    match entry.kind {
        EntryKind::Directory | EntryKind::Parent => "d",
        EntryKind::File if archive::looks_like_archive(&entry.path) => "a",
        EntryKind::File => "f",
        EntryKind::Symlink if entry.target_is_dir => "L",
        EntryKind::Symlink => "l",
        EntryKind::Other => "o",
    }
}

/// Number of fields per entry in the answer of [`list`].
const ENTRY_FIELDS: usize = 6;

/// `error, note, free bytes, total bytes`, then for each entry
/// `name, kind, size, modified (Unix time), permissions, link target`.
pub fn list(path: &Path, show_hidden: bool) -> String {
    if let Some(place) = Place::parse(path) {
        return list_cloud(&place, show_hidden).unwrap_or_else(|error| [error.to_string().as_str(), "", "", ""].join("\0"));
    }
    let listing = match archive::split_virtual(path) {
        Some((file, inner)) => model::read_archive_directory(&file, &inner, show_hidden),
        // What was hidden before it was deleted has to be seen in the trash.
        None => model::read_directory(path, show_hidden || trashcan::contains(path)),
    };
    let listing = match listing {
        Ok(listing) => listing,
        Err(error) => return [error_text(&error).as_str(), "", "", ""].join("\0"),
    };
    let mut fields = Vec::with_capacity(4 + listing.entries.len() * ENTRY_FIELDS);
    fields.push(String::new());
    fields.push(match listing.warnings.len() {
        0 => listing.note.unwrap_or_default(),
        count => format!("Nečitelných položek: {count}"),
    });
    fields.push(listing.disk_space.as_ref().map(|space| space.available.to_string()).unwrap_or_default());
    fields.push(listing.disk_space.as_ref().map(|space| space.total.to_string()).unwrap_or_default());
    for entry in &listing.entries {
        fields.push(entry.name.to_string_lossy().into_owned());
        fields.push(kind(entry).to_owned());
        fields.push(entry.size.to_string());
        fields.push(seconds(entry.modified));
        fields.push(model::format_mode(entry.mode));
        fields.push(entry.link_target.as_deref().map(text).unwrap_or_default());
    }
    fields.join("\0")
}

/// A letter like from [`kind`].
fn cloud_kind(item: &drive::Item) -> &'static str {
    match item.kind {
        ItemKind::Directory => "d",
        ItemKind::DirectoryLink => "L",
        ItemKind::File if item.link.is_some() => "l",
        // Archives on remote drives are not browsed, they have to be downloaded first.
        ItemKind::File => "f",
        ItemKind::Special => "o",
    }
}

fn optional(number: Option<impl ToString>) -> String {
    number.map(|number| number.to_string()).unwrap_or_default()
}

fn list_cloud(place: &Place, show_hidden: bool) -> drive::Result<String> {
    let (drives, cancel) = (drive::global()?, AtomicBool::new(false));
    let items = drives.service_of(place)?.list(&place.path, &cancel)?;
    let space = drives.space(place, &cancel);
    let mut fields = vec![
        String::new(),
        place.kind.label().to_owned(),
        optional(space.map(|(free, _)| free)),
        optional(space.map(|(_, total)| total)),
    ];
    for item in items {
        if !show_hidden && item.name.starts_with('.') {
            continue;
        }
        fields.extend([cloud_kind(&item).to_owned(), item.size.to_string(), optional(item.modified)]);
        fields.extend([item.mode.map(model::format_mode).unwrap_or_default(), item.link.unwrap_or_default()]);
        let at = fields.len() - (ENTRY_FIELDS - 1);
        fields.insert(at, item.name);
    }
    Ok(fields.join("\0"))
}

pub fn error_text(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::PermissionDenied => "přístup odepřen".to_owned(),
        io::ErrorKind::NotFound => "neexistuje".to_owned(),
        io::ErrorKind::AlreadyExists => "cíl již existuje".to_owned(),
        _ => error.to_string(),
    }
}

/// Reports to the application at most ten times a second.
struct Reporter<'a> {
    ui: RefCell<&'a mut dyn Ui>,
    last: std::cell::Cell<Option<Instant>>,
}

impl Reporter<'_> {
    fn progress(&self, path: &Path, done: u64, total: u64) {
        let now = Instant::now();
        if self.last.get().is_none_or(|last| now - last >= Duration::from_millis(100)) {
            self.last.set(Some(now));
            self.ui.borrow_mut().progress(&path.to_string_lossy(), done, total);
        }
    }
}

impl transfer::Listener for Reporter<'_> {
    fn progress(&mut self, path: &str, done: u64, total: u64) {
        Reporter::progress(self, Path::new(path), done, total);
    }

    fn conflict(&mut self, source: &str, target: &str) -> ConflictAction {
        // Time spent over the question is no reason to be silent after it.
        self.last.set(None);
        self.ui.borrow_mut().conflict(source, target)
    }
}

/// `cancelled` as 0 or 1, then one message for each error.
fn answer(cancelled: bool, errors: Vec<OpError>) -> String {
    let mut fields = vec![u8::from(cancelled).to_string()];
    fields.extend(errors.into_iter().map(|error| format!("{}: {}", text(&error.source), error.error)));
    fields.join("\0")
}

fn failed(source: &Path, error: impl Into<String>) -> String {
    let error = OpError { source: source.to_path_buf(), target: None, error: error.into() };
    answer(false, vec![error])
}

fn job_answer(result: JobResult) -> String {
    answer(result.cancelled, result.errors)
}

/// The archive that contains all `sources` and their paths inside it.
fn members(sources: &[PathBuf]) -> Option<(PathBuf, Vec<PathBuf>)> {
    let mut archive = None;
    let mut items = Vec::new();
    for source in sources {
        let (file, inner) = archive::split_virtual(source)?;
        // The archive itself is an ordinary file.
        if inner.as_os_str().is_empty() || archive.as_ref().is_some_and(|known| *known != file) {
            return None;
        }
        archive = Some(file);
        items.push(inner);
    }
    archive.map(|file| (file, items))
}

/// Runs a file operation; blocks until it is finished. `option` is `overwrite` for
/// unpacking over existing files. `trash` moves files to the trash and `restore` back; the
/// sources of `empty` are the storages whose trash is to be emptied. `attributes` changes
/// permissions and times as [`parse_change`] reads them from `option`. `save` replaces the remote
/// file `target` by the only source if it still has the version `option`.
pub fn run(
    job: &str,
    sources: Vec<PathBuf>,
    target: &Path,
    option: &str,
    cancel: &AtomicBool,
    ui: &mut dyn Ui,
) -> String {
    let in_cloud = |path: &PathBuf| Place::parse(path).is_some();
    if sources.iter().any(in_cloud) || Place::parse(target).is_some() {
        let mut reporter = Reporter { ui: RefCell::new(ui), last: Default::default() };
        return match drive::global() {
            Ok(drives) => run_cloud(drives, job, &sources, target, option, cancel, &mut reporter),
            Err(error) => failed(target, error.to_string()),
        };
    }
    let reporter = Reporter { ui: RefCell::new(ui), last: Default::default() };
    let mut progress = |path: &Path| reporter.progress(path, 0, 0);
    let overwrite = option == "overwrite";
    let into_archive = archive::split_virtual(target);
    match (job, members(&sources)) {
        ("copy", Some((file, items))) => {
            if into_archive.is_some() {
                return failed(target, "kopírovat z archivu přímo do archivu nelze");
            }
            let base = items[0].parent().unwrap_or(Path::new("")).to_path_buf();
            let request = ExtractRequest { archive: &file, items: &items, base: &base, dest: target, overwrite };
            job_answer(archive::extract(&request, cancel, &mut progress))
        }
        ("delete", Some((file, items))) => {
            job_answer(archive::modify(&file, &items, &[], Path::new(""), cancel, &mut progress))
        }
        ("move", Some(_)) => failed(target, "přesun z archivu není podporován; použijte kopírování"),
        ("copy", None) if into_archive.is_some() => {
            let (file, inner) = into_archive.expect("checked above");
            job_answer(archive::modify(&file, &[], &sources, &inner, cancel, &mut progress))
        }
        ("move", None) if into_archive.is_some() => {
            failed(target, "přesun do archivu není podporován; použijte kopírování")
        }
        ("copy" | "move", None) => {
            let kind = if job == "copy" { OpKind::Copy } else { OpKind::Move };
            let op = Op { kind, sources, dest_dir: target.to_path_buf() };
            let events = |event| {
                match event {
                    OpEvent::Preparing { current } => reporter.progress(&current, 0, 0),
                    OpEvent::Progress(state) => {
                        reporter.progress(&state.current, state.done_bytes, state.total_bytes);
                    }
                    OpEvent::Conflict(_) | OpEvent::Finished(_) => {}
                }
                true
            };
            let resolver = |conflict: ops::Conflict| {
                reporter.ui.borrow_mut().conflict(&text(&conflict.source), &text(&conflict.target))
            };
            let result = ops::execute(op, events, resolver, cancel);
            answer(result.outcome == Outcome::Cancelled, result.errors)
        }
        ("delete", None) => {
            let mut errors = Vec::new();
            for source in sources {
                if cancel.load(Ordering::Relaxed) {
                    return answer(true, errors);
                }
                reporter.progress(&source, 0, 0);
                errors.extend(ops::delete_permanently(vec![source.clone()]));
                trashcan::forget(&source);
            }
            answer(false, errors)
        }
        ("trash" | "restore", None) => {
            let change = if job == "trash" { trashcan::throw } else { trashcan::restore };
            let mut errors = Vec::new();
            for source in sources {
                if cancel.load(Ordering::Relaxed) {
                    return answer(true, errors);
                }
                reporter.progress(&source, 0, 0);
                if let Err(error) = change(&source) {
                    errors.push(OpError { source, target: None, error });
                }
            }
            answer(false, errors)
        }
        ("attributes", None) => match parse_change(option) {
            Some(change) => {
                let result = attrs::apply(&sources, &change, cancel, |path, _| reporter.progress(path, 0, 0));
                answer(result.cancelled, result.errors)
            }
            None => failed(target, "neplatné hodnoty"),
        },
        ("empty", None) => {
            let mut errors = Vec::new();
            for root in sources {
                for item in trashcan::content(&root) {
                    if cancel.load(Ordering::Relaxed) {
                        return answer(true, errors);
                    }
                    reporter.progress(&item, 0, 0);
                    errors.extend(ops::delete_permanently(vec![item.clone()]));
                    trashcan::forget(&item);
                }
                trashcan::clean(&root);
            }
            answer(false, errors)
        }
        ("unpack", _) => {
            let mut total = JobResult::default();
            for source in sources {
                let request = ExtractRequest {
                    archive: &source,
                    items: &[],
                    base: Path::new(""),
                    dest: target,
                    overwrite,
                };
                let result = archive::extract(&request, cancel, &mut progress);
                total.errors.extend(result.errors);
                if result.cancelled {
                    total.cancelled = true;
                    break;
                }
            }
            job_answer(total)
        }
        ("pack", None) => {
            let name = target.to_string_lossy().to_lowercase();
            // `.tar.gz` and others end with none of the shorter extensions.
            match PackFormat::ALL.into_iter().find(|format| name.ends_with(format.extension())) {
                Some(format) => job_answer(archive::create(target, format, &sources, cancel, &mut progress)),
                None => failed(target, "neznámý typ archivu"),
            }
        }
        _ => failed(target, "v archivu tato operace není podporována"),
    }
}

/// [`run`] with some of the paths on remote drives.
fn run_cloud(
    drives: &Arc<Drives>,
    job: &str,
    sources: &[PathBuf],
    target: &Path,
    option: &str,
    cancel: &AtomicBool,
    reporter: &mut Reporter,
) -> String {
    let moving = job == "move";
    match job {
        "delete" => job_answer(transfer::delete(drives, sources, cancel, reporter)),
        "attributes" => match parse_change(option) {
            Some(change) => job_answer(transfer::set_attributes(drives, sources, &change, cancel, reporter)),
            None => failed(target, "neplatné hodnoty"),
        },
        "save" => match (sources, Place::parse(target)) {
            ([source], Some(place)) => match save_cloud(drives, source, &place, option, cancel, reporter) {
                Ok(version) => format!("0\0\0{version}"),
                Err(drive::Error::Cancelled) => answer(true, Vec::new()),
                // The application asks what to do then.
                Err(drive::Error::Other(error)) if error == textfile::CHANGED => format!("0\0{error}"),
                Err(error) => failed(target, error.to_string()),
            },
            _ => failed(target, "není ve vzdáleném úložišti"),
        },
        "copy" | "move" if Place::parse(target).is_none() && archive::split_virtual(target).is_some() => {
            failed(target, "ze vzdáleného úložiště přímo do archivu kopírovat nelze; soubory nejdřív stáhněte")
        }
        "copy" | "move" => match members(sources) {
            Some(_) if moving => failed(target, "přesun z archivu není podporován; použijte kopírování"),
            // The unpacked files go up from a temporary directory.
            Some((file, items)) => {
                let temporary = match archive::private_temp_dir() {
                    Ok(temporary) => temporary,
                    Err(error) => return failed(target, error),
                };
                let base = items[0].parent().unwrap_or(Path::new("")).to_path_buf();
                let request = ExtractRequest { archive: &file, items: &items, base: &base, dest: &temporary, overwrite: false };
                let mut result = archive::extract(&request, cancel, &mut |path| Reporter::progress(reporter, path, 0, 0));
                if !result.cancelled {
                    let unpacked: Vec<PathBuf> = items
                        .iter()
                        .filter_map(|item| Some(temporary.join(item.file_name()?)))
                        .filter(|path| fs::symlink_metadata(path).is_ok())
                        .collect();
                    let sent = transfer::run(drives, false, &unpacked, target, cancel, reporter);
                    result.errors.extend(sent.errors);
                    result.cancelled = sent.cancelled;
                }
                let _ = fs::remove_dir_all(&temporary);
                job_answer(result)
            }
            None => job_answer(transfer::run(drives, moving, sources, target, cancel, reporter)),
        },
        _ => failed(target, "ve vzdáleném úložišti archivy vytvářet ani rozbalovat nelze; soubory nejdřív stáhněte"),
    }
}

/// Reads `permissions;time;recursive`: the first in octal, the second in seconds since 1970, both
/// empty to leave them, and the last one 0 or 1.
fn parse_change(option: &str) -> Option<AttrChange> {
    let [mode, modified, recursive] = option.split(';').collect::<Vec<_>>().try_into().ok()?;
    let mode = match mode {
        "" => None,
        // What it does not name stays: setuid, setgid and sticky.
        mode => u32::from_str_radix(mode, 8).ok().filter(|mode| *mode <= 0o777).map(Some)?,
    };
    let modified = match modified {
        "" => None,
        time => {
            let seconds: i64 = time.parse().ok()?;
            let distance = Duration::from_secs(seconds.unsigned_abs());
            Some(if seconds < 0 { UNIX_EPOCH.checked_sub(distance)? } else { UNIX_EPOCH.checked_add(distance)? })
        }
    };
    let recursive = recursive == "1";
    let mode = mode.map(|set| ModeChange { set, clear: 0o777, exec_only_dirs: recursive });
    Some(AttrChange { mode, modified, recursive, ..AttrChange::default() })
}

fn save_cloud(
    drives: &Arc<Drives>,
    source: &Path,
    target: &Place,
    expected: &str,
    cancel: &AtomicBool,
    reporter: &mut Reporter,
) -> drive::Result<String> {
    let service = drives.service_of(target)?;
    if !expected.is_empty() && service.version(&target.path, cancel)? != expected {
        return Err(drive::Error::Other(textfile::CHANGED.to_owned()));
    }
    let total = fs::metadata(source).map_or(0, |metadata| metadata.len());
    let name = target.text();
    let mut progress = |done| Reporter::progress(reporter, Path::new(&name), done, total);
    service.upload(source, &target.path, true, None, &mut drive::Control { cancel, expected, progress: &mut progress })
}

/// `error, version` of a file, for `save` and [`save_text`].
pub fn version(path: &Path) -> String {
    let version = match Place::parse(path) {
        Some(place) => drive::global()
            .and_then(|drives| drives.service_of(&place))
            .and_then(|service| service.version(&place.path, &AtomicBool::new(false)))
            .map_err(|error| error.to_string()),
        None => textfile::version(path),
    };
    match version {
        Ok(version) => format!("\0{version}"),
        Err(error) => format!("{error}\0"),
    }
}

/// `error, form, size, shown bytes, content` of a local file, see [`textfile::view`].
pub fn view(path: &Path, form: &str, end: bool) -> String {
    match textfile::view(path, form, end) {
        Ok(view) => ["", view.form, &view.size.to_string(), &view.shown.to_string(), &view.content].join("\0"),
        Err(error) => format!("{error}\0\0\0\0"),
    }
}

/// `error, version, format, text` of a local file for the editor.
pub fn open_text(path: &Path) -> String {
    let read = textfile::version(path).and_then(|version| Ok((version, textfile::open(path)?)));
    match read {
        Ok((version, document)) => ["", &version, &document.format, &document.text].join("\0"),
        Err(error) => format!("{error}\0\0\0"),
    }
}

/// `error, version` after replacing the content of a local file; the error `changed` means that
/// the file no longer has the version `expected`.
pub fn save_text(path: &Path, text: &str, format: &str, expected: &str) -> String {
    match textfile::save(path, text, format, expected) {
        Ok(version) => format!("\0{version}"),
        Err(error) => format!("{error}\0"),
    }
}

/// Which of `names` the mask matches: 0 or 1 for each.
pub fn matching(mask: &str, names: &[String]) -> String {
    let mask = Mask::parse(mask);
    names.iter().map(|name| if mask.matches(name) { "1" } else { "0" }).collect()
}

/// Compares two directories. Each file is `name, size, modified`; the answer has 0 or 1 for each,
/// first those on the left: 1 where it is only there, is newer or has another size.
pub fn compare(left: &[String], right: &[String]) -> String {
    let items = |fields: &[String]| -> Vec<CompareItem> {
        let time = |text: &str| UNIX_EPOCH.checked_add(Duration::from_secs(text.parse().ok()?));
        let item = |file: &[String]| CompareItem {
            name: file[0].clone().into(),
            size: file[1].parse().unwrap_or(0),
            modified: time(&file[2]),
        };
        fields.chunks_exact(3).map(item).collect()
    };
    let (left, right) = (items(left), items(right));
    let (on_left, on_right) = model::compare_listings(&left, &right);
    let mark = |found| if found { "1" } else { "0" };
    let left = left.iter().map(|item| mark(on_left.contains(&item.name)));
    left.chain(right.iter().map(|item| mark(on_right.contains(&item.name)))).collect()
}

/// `size, modified` of a file in the cloud, for the question about a conflict.
pub fn stat(path: &Path) -> String {
    let item = || {
        let place = Place::parse(path)?;
        drive::global().ok()?.service_of(&place).ok()?.stat(&place.path, &AtomicBool::new(false)).ok()?
    };
    item().map(|item| format!("{}\0{}", item.size, optional(item.modified))).unwrap_or_else(|| "\0".to_owned())
}

/// Runs a change in the cloud; an empty answer means success.
fn change_cloud(place: &Place, change: impl FnOnce(&dyn drive::Service, &AtomicBool) -> drive::Result<()>) -> String {
    let service = drive::global().and_then(|drives| drives.service_of(place));
    let result = service.and_then(|service| change(&*service, &AtomicBool::new(false)));
    result.err().map(|error| error.to_string()).unwrap_or_default()
}

fn create_cloud(place: &Place, directory: bool) -> String {
    change_cloud(place, |service, cancel| {
        if directory {
            return service.create_directory(&place.path, None, cancel);
        }
        let temporary = archive::private_temp_dir().map_err(drive::Error::Other)?;
        let empty = temporary.join("data");
        let created = fs::File::create(&empty).map_err(|error| drive::Error::Other(error.to_string())).and_then(|_| {
            let mut control = drive::Control { cancel, expected: "", progress: &mut |_| {} };
            service.upload(&empty, &place.path, false, None, &mut control).map(drop)
        });
        let _ = fs::remove_dir_all(&temporary);
        created
    })
}

/// Creates a directory or an empty file; an empty answer means success.
pub fn create(path: &Path, directory: bool) -> String {
    if let Some(place) = Place::parse(path) {
        return create_cloud(&place, directory);
    }
    if archive::split_virtual(path).is_some() {
        return "v archivu tato operace není podporována".to_owned();
    }
    let result = if directory {
        fs::create_dir(path)
    } else {
        fs::OpenOptions::new().write(true).create_new(true).open(path).map(drop)
    };
    result.err().map(|error| error_text(&error)).unwrap_or_default()
}

/// Renames without replacing another file; an empty answer means success.
pub fn rename(old: &Path, new: &Path) -> String {
    if let (Some(old), Some(new)) = (Place::parse(old), Place::parse(new)) {
        return change_cloud(&old, |service, cancel| service.rename(&old.path, &new.path, cancel));
    }
    if archive::split_virtual(old).is_some_and(|(_, inner)| !inner.as_os_str().is_empty()) {
        return "v archivu tato operace není podporována".to_owned();
    }
    // The note about where it came from belongs to the name.
    if trashcan::contains(old) {
        return "v koši přejmenovat nejde; položku nejdřív vraťte nebo přesuňte jinam".to_owned();
    }
    // Shared storage ignores case: `a` → `A` finds the renamed file itself.
    if fs::symlink_metadata(new).is_ok() && !portable::same_file(old, new) {
        return "cíl již existuje".to_owned();
    }
    fs::rename(old, new).err().map(|error| error_text(&error)).unwrap_or_default()
}

/// `error, path` of a real file with the contents of an archive member.
pub fn extract_to_temp(path: &Path) -> String {
    let result = match archive::split_virtual(path) {
        Some((file, inner)) if !inner.as_os_str().is_empty() => archive::extract_to_temp(&file, &inner),
        _ => Ok(path.to_path_buf()),
    };
    match result {
        Ok(path) => format!("\0{}", text(&path)),
        Err(error) => format!("{error}\0"),
    }
}

/// `files, directories, bytes, errors` of everything under `paths`.
pub fn measure(paths: &[PathBuf], cancel: &AtomicBool) -> String {
    let mut total = ops::Measure::default();
    for path in paths {
        match Place::parse(path) {
            Some(place) => measure_cloud(&place, cancel, &mut total),
            None => total.add(ops::measure(path, cancel)),
        }
    }
    format!("{}\0{}\0{}\0{}", total.files, total.dirs, total.bytes, total.errors)
}

fn measure_cloud(place: &Place, cancel: &AtomicBool, total: &mut ops::Measure) {
    let mut add = |item: &drive::Result<drive::Item>| match item {
        Ok(item) if item.kind == ItemKind::Directory => total.dirs += 1,
        Ok(item) => {
            total.files += 1;
            total.bytes += item.size;
        }
        Err(_) => total.errors += 1,
    };
    let result = drive::global().and_then(|drives| {
        let service = drives.service_of(place)?;
        let item = service.stat(&place.path, cancel)?.ok_or_else(|| drive::Error::Other("neexistuje".to_owned()))?;
        let is_directory = item.kind == ItemKind::Directory;
        if !is_directory {
            add(&Ok(item));
            return Ok(());
        }
        transfer::walk(&*service, place, true, cancel, &mut |_, item| {
            add(item);
            true
        })
    });
    if let Err(error) = result {
        add(&Err(error));
    }
}

/// More results would be of no use on a small screen.
const MAX_FOUND: usize = 5000;

/// `cancelled, errors`, then `path, kind, size, modified` of each match.
pub fn find(root: &Path, mask: &str, content: &str, show_hidden: bool, cancel: &AtomicBool, ui: &mut dyn Ui) -> String {
    if let Some(place) = Place::parse(root) {
        return find_cloud(&place, mask, content, show_hidden, cancel, ui);
    }
    let query = search::Query {
        root: root.to_path_buf(),
        mask: Mask::parse(mask),
        content: content.as_bytes().to_vec(),
        case_sensitive: false,
        include_hidden: show_hidden,
        include_dirs: content.is_empty(),
    };
    let reporter = Reporter { ui: RefCell::new(ui), last: Default::default() };
    let mut fields = vec![String::new(), String::new()];
    let mut count = 0;
    search::search(&query, cancel, |event| {
        match event {
            search::FindEvent::Directory(path) => reporter.progress(&path, count as u64, 0),
            search::FindEvent::Found(path) => {
                if let Ok(entry) = model::stat_entry(&path) {
                    count += 1;
                    fields.push(text(&path));
                    fields.push(kind(&entry).to_owned());
                    fields.push(entry.size.to_string());
                    fields.push(seconds(entry.modified));
                }
            }
            search::FindEvent::Finished { errors, cancelled, .. } => {
                fields[0] = u8::from(cancelled).to_string();
                fields[1] = errors.to_string();
            }
        }
        count < MAX_FOUND
    });
    fields.join("\0")
}

fn find_cloud(place: &Place, mask: &str, content: &str, show_hidden: bool, cancel: &AtomicBool, ui: &mut dyn Ui) -> String {
    if !content.is_empty() {
        return "0\0Ve vzdáleném úložišti lze hledat jen podle jména.".to_owned();
    }
    let mask = Mask::parse(mask);
    let reporter = Reporter { ui: RefCell::new(ui), last: Default::default() };
    let (mut fields, mut count, mut errors) = (vec![String::new(), String::new()], 0, 0);
    let result = drive::global().and_then(|drives| {
        let service = drives.service_of(place)?;
        transfer::walk(&*service, place, show_hidden, cancel, &mut |place, item| {
            reporter.progress(Path::new(&place.text()), count as u64, 0);
            match item {
                Ok(item) if mask.matches(&item.name) => {
                    count += 1;
                    fields.extend([place.text(), cloud_kind(item).to_owned(), item.size.to_string(), optional(item.modified)]);
                }
                Ok(_) => {}
                Err(_) => errors += 1,
            }
            count < MAX_FOUND
        })
    });
    fields[0] = u8::from(result == Err(drive::Error::Cancelled)).to_string();
    fields[1] = match result {
        Err(error) if error != drive::Error::Cancelled => error.to_string(),
        _ => errors.to_string(),
    };
    fields.join("\0")
}

/// For each account `path of the root, kind, name, client id, client secret, tenant, user,
/// signed in (0 or 1)`.
pub fn cloud_accounts() -> String {
    let accounts = drive::global().map(|drives| drives.accounts()).unwrap_or_default();
    let fields = accounts.into_iter().flat_map(|(account, signed_in)| {
        let root = account.root();
        [
            root,
            account.kind.key().to_owned(),
            account.name,
            account.client_id,
            account.client_secret,
            account.tenant,
            account.user,
            u8::from(signed_in).to_string(),
        ]
    });
    fields.collect::<Vec<_>>().join("\0")
}

/// For each server `path of the root, id, name, host, port, user, way of signing in (auto,
/// password, key), file with the key, first directory, offer to save the password, password
/// stored, connected, protocol (sftp, smb), shared folder, domain`; those about the password and
/// the connection are 0 or 1.
pub fn servers() -> String {
    let servers = drive::global().map(|drives| drives.servers.all()).unwrap_or_default();
    let flag = |value: bool| u8::from(value).to_string();
    let fields = servers.into_iter().flat_map(|(server, stored, connected)| {
        [
            format!("{}://{}", server.protocol.key(), server.display_name()),
            server.id,
            server.name,
            server.host,
            server.port.to_string(),
            server.user,
            server.auth.key().to_owned(),
            server.identity.map(|file| text(&file)).unwrap_or_default(),
            server.initial_dir,
            flag(server.save_password),
            flag(stored),
            flag(connected),
            server.protocol.key().to_owned(),
            server.share,
            server.domain,
        ]
    });
    fields.collect::<Vec<_>>().join("\0")
}

/// Changes a server; an empty answer means success. The arguments of `job` are
/// `put`: id (empty for a new server), name, host, port, user, way of signing in, file with the
/// key, first directory, offer to save the password, protocol, shared folder, domain;
/// others: id.
pub fn change_server(job: &str, arguments: &[String]) -> String {
    let result = drive::global().and_then(|drives| {
        let servers = &drives.servers;
        match (job, arguments) {
            ("put", [id, name, host, port, user, auth, identity, directory, save, protocol, share, domain]) => {
                let (new, identity) = (Server::new(), identity.trim());
                servers.put(Server {
                    id: if id.is_empty() { new.id } else { id.clone() },
                    name: name.trim().to_owned(),
                    host: host.trim().to_owned(),
                    port: port.trim().parse().map_err(|_| drive::Error::Other("Neplatný port".to_owned()))?,
                    user: user.trim().to_owned(),
                    auth: AuthMethod::parse(auth),
                    identity: (!identity.is_empty()).then(|| PathBuf::from(identity)),
                    initial_dir: directory.trim().to_owned(),
                    options: String::new(),
                    save_password: save == "1",
                    protocol: Protocol::parse(protocol),
                    share: share.trim().to_owned(),
                    domain: domain.trim().to_owned(),
                })
            }
            ("remove", [id]) => servers.remove(id),
            ("disconnect", [id]) => {
                servers.disconnect(id);
                Ok(())
            }
            ("forget-key", [id]) => servers.forget_key(id),
            ("forget-password", [id]) => servers.forget_password(id),
            _ => Err(drive::Error::Other("neplatný požadavek".to_owned())),
        }
    });
    result.err().map(|error| error.to_string()).unwrap_or_default()
}

/// Connects to a server: `error, path` where browsing begins.
pub fn enter_server(id: &str) -> String {
    match drive::global().and_then(|drives| drives.servers.enter(id)) {
        Ok(path) => format!("\0{path}"),
        Err(error) => format!("{error}\0"),
    }
}

/// Changes an account; an empty answer means success. The arguments of `job` are
/// `put`: kind, name so far (empty for a new account), name, client id, client secret, tenant;
/// `remove`: kind, name; `finish`: none, waits for the browser.
pub fn change_account(job: &str, arguments: &[String], cancel: &AtomicBool) -> String {
    let result = drive::global().and_then(|drives| {
        let kind = arguments.first().and_then(|key| drive::Kind::parse(key));
        match (job, kind, arguments) {
            ("finish", ..) => drives.finish_sign_in(cancel),
            ("remove", Some(kind), [_, name]) => drives.remove(kind, name),
            ("put", Some(kind), [_, old, name, client_id, client_secret, tenant]) => {
                let account = drive::Account {
                    kind,
                    name: name.trim().to_owned(),
                    client_id: client_id.trim().to_owned(),
                    client_secret: client_secret.trim().to_owned(),
                    tenant: tenant.trim().to_owned(),
                    user: String::new(),
                };
                drives.put(Some(old.as_str()).filter(|old| !old.is_empty()), account)
            }
            _ => Err(drive::Error::Other("neplatný požadavek".to_owned())),
        }
    });
    result.err().map(|error| error.to_string()).unwrap_or_default()
}

/// `error, address` to open in the browser; `finish` of [`change_account`] follows.
pub fn start_sign_in(kind: &str, name: &str) -> String {
    let kind = drive::Kind::parse(kind).ok_or_else(|| drive::Error::Other("neplatný požadavek".to_owned()));
    match kind.and_then(|kind| drive::global()?.start_sign_in(kind, name)) {
        Ok(url) => format!("\0{url}"),
        Err(error) => format!("{error}\0"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Script {
        action: ConflictAction,
        conflicts: usize,
    }

    impl Ui for Script {
        fn progress(&mut self, _path: &str, _done: u64, _total: u64) {}

        fn conflict(&mut self, _source: &str, _target: &str) -> ConflictAction {
            self.conflicts += 1;
            self.action
        }
    }

    fn job(job: &str, sources: &[PathBuf], target: &Path, option: &str) -> (String, usize) {
        let mut ui = Script { action: ConflictAction::Skip, conflicts: 0 };
        let answer = run(job, sources.to_vec(), target, option, &AtomicBool::new(false), &mut ui);
        (answer, ui.conflicts)
    }

    fn names(path: &Path) -> Vec<String> {
        let answer = list(path, true);
        let fields: Vec<&str> = answer.split('\0').collect();
        assert_eq!(fields[0], "", "{answer:?}");
        assert_eq!((fields.len() - 4) % ENTRY_FIELDS, 0);
        let mut names: Vec<String> =
            fields[4..].chunks(ENTRY_FIELDS).map(|entry| format!("{}{}", entry[1], entry[0])).collect();
        names.sort();
        names
    }

    #[test]
    fn copies_packs_and_browses_like_the_application() {
        let temp = tempfile::tempdir().unwrap();
        let (left, right) = (temp.path().join("left"), temp.path().join("right"));
        fs::create_dir_all(left.join("dir")).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("dir/žluťoučký.txt"), "kůň").unwrap();
        fs::write(left.join("a.txt"), "a").unwrap();
        let sources = [left.join("dir"), left.join("a.txt")];

        assert_eq!(job("copy", &sources, &right, ""), ("0".to_owned(), 0));
        assert_eq!(names(&right), ["ddir", "fa.txt"]);
        fs::write(left.join("a.txt"), "changed").unwrap();
        assert_eq!(job("copy", &sources[1..], &right, ""), ("0".to_owned(), 1));
        assert_eq!(fs::read_to_string(right.join("a.txt")).unwrap(), "a");

        let archive = right.join("all.tar.gz");
        assert_eq!(job("pack", &sources, &archive, "").0, "0");
        assert_eq!(names(&archive), ["ddir", "fa.txt"]);
        assert_eq!(names(&archive.join("dir")), ["fžluťoučký.txt"]);

        // Out of the archive, over an existing file only when asked to.
        let member = [archive.join("a.txt")];
        assert!(job("copy", &member, &right, "").0.contains("již existuje"));
        assert_eq!(job("copy", &member, &right, "overwrite").0, "0");
        assert_eq!(fs::read_to_string(right.join("a.txt")).unwrap(), "changed");
        let nested = [archive.join("dir/žluťoučký.txt")];
        assert_eq!(job("copy", &nested, &right, "").0, "0");
        assert_eq!(fs::read_to_string(right.join("žluťoučký.txt")).unwrap(), "kůň");
        assert_eq!(extract_to_temp(&nested[0]).split('\0').next(), Some(""));

        // Into the archive and removing from it.
        fs::write(left.join("new"), "n").unwrap();
        assert_eq!(job("copy", &[left.join("new")], &archive.join("dir"), "").0, "0");
        assert_eq!(names(&archive.join("dir")), ["fnew", "fžluťoučký.txt"]);
        assert_eq!(job("delete", &[archive.join("dir")], Path::new(""), "").0, "0");
        assert_eq!(names(&archive), ["fa.txt"]);
        assert!(job("move", &member, &left, "").0.starts_with("0\0"));

        let unpacked = temp.path().join("unpacked");
        fs::create_dir(&unpacked).unwrap();
        assert_eq!(job("unpack", &[archive.clone()], &unpacked, "").0, "0");
        assert_eq!(names(&unpacked), ["fa.txt"]);
        // An archive as such is a file like any other.
        assert_eq!(job("delete", &[archive.clone()], Path::new(""), "").0, "0");
        assert!(!archive.exists());
    }

    #[test]
    fn rename_and_create_never_replace() {
        let temp = tempfile::tempdir().unwrap();
        let (a, b) = (temp.path().join("a"), temp.path().join("b"));
        assert_eq!(create(&a, false), "");
        assert_eq!(create(&b, true), "");
        assert_eq!(create(&a, true), "cíl již existuje");
        assert_eq!(create(&a, false), "cíl již existuje");
        assert_eq!(rename(&a, &b), "cíl již existuje");
        assert_eq!(rename(&a, &temp.path().join("c")), "");
        assert!(!a.exists() && b.is_dir());
        assert!(!list(&a, true).starts_with('\0'));
    }

    #[test]
    fn changes_attributes_and_marks() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("dir");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("a"), "").unwrap();
        let time = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
        assert_eq!(job("attributes", &[directory.clone()], Path::new(""), ";1000000000;0").0, "0");
        let wanted = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        assert!(time(&directory) == wanted && time(&directory.join("a")) != wanted);
        assert_eq!(job("attributes", &[directory.clone()], Path::new(""), ";1000000000;1").0, "0");
        assert_eq!(time(&directory.join("a")), wanted);
        assert!(job("attributes", &[directory], Path::new(""), "999;;0").0.starts_with("0\0"));

        let texts = |texts: &[&str]| texts.iter().map(|text| text.to_string()).collect::<Vec<_>>();
        assert_eq!(matching("*.jpg;*.png|tmp*", &texts(&["A.JPG", "tmp.png", "b.txt"])), "100");
        let left = texts(&["same", "1", "100", "newer", "1", "200", "only", "1", ""]);
        let right = texts(&["newer", "1", "100", "same", "1", "101"]);
        assert_eq!(compare(&left, &right), "01100");
    }

    #[test]
    fn find_and_measure() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("dir")).unwrap();
        fs::write(temp.path().join("dir/one.txt"), "needle here").unwrap();
        fs::write(temp.path().join("two.txt"), "nothing").unwrap();
        let mut ui = Script { action: ConflictAction::Skip, conflicts: 0 };
        let mut search = |mask: &str, content: &str| {
            let answer = find(temp.path(), mask, content, false, &AtomicBool::new(false), &mut ui);
            assert!(answer.starts_with("0\x000"), "{answer:?}");
            (answer.split('\0').count() - 2) / 4
        };
        assert_eq!(search("*.txt", ""), 2);
        assert_eq!(search("*.txt", "NEEDLE"), 1);
        assert_eq!(search("dir", ""), 1);
        assert_eq!(measure(&[temp.path().join("dir")], &AtomicBool::new(false)), "1\x000\x0011\x000");
    }

    #[test]
    fn cloud_works_like_a_directory() {
        let temp = tempfile::tempdir().unwrap();
        let fake = drive::tests::Fake::start();
        let drives = fake.drives(&temp.path().join("accounts"));
        fake.sign_in(&drives, drive::Kind::GoogleDrive);
        drive::set_global(Arc::clone(&drives));
        let root = PathBuf::from("gdrive://Práce");
        let left = temp.path().join("left");
        fs::create_dir(&left).unwrap();
        fs::write(left.join("a.txt"), "alpha").unwrap();
        fs::write(left.join(".hidden"), "").unwrap();

        assert_eq!(create(&root.join("dir"), true), "");
        assert_eq!(create(&root.join("dir/new"), false), "");
        assert_ne!(create(&root.join("dir"), true), "");
        assert_eq!(rename(&root.join("dir/new"), &root.join("dir/old.txt")), "");
        assert_eq!(job("copy", &[left.join("a.txt"), left.join(".hidden")], &root, ""), ("0".to_owned(), 0));
        assert_eq!(names(&root), ["ddir", "f.hidden", "fa.txt"]);
        assert!(!list(&root, false).contains(".hidden"));
        assert!(list(&root, true).starts_with("\0Google Drive\x00750\x001000\0"));
        assert_eq!(names(&root.join("dir")), ["fold.txt"]);
        assert!(!list(&root.join("missing"), true).starts_with('\0'));
        assert!(stat(&root.join("a.txt")).starts_with("5\0"));
        assert_eq!(measure(&[root.join("dir"), root.join("a.txt")], &AtomicBool::new(false)), "2\x000\x005\x000");
        assert_eq!(job("copy", &[root.join("a.txt")], temp.path(), ""), ("0".to_owned(), 0));
        assert_eq!(fs::read_to_string(temp.path().join("a.txt")).unwrap(), "alpha");

        assert_eq!(create(&root.join(".private"), true), "");
        assert_eq!(create(&root.join(".private/report.txt"), false), "");
        let mut ui = Script { action: ConflictAction::Skip, conflicts: 0 };
        let found = find(&root, "*.txt", "", false, &AtomicBool::new(false), &mut ui);
        assert!(found.starts_with("0\x000\0") && found.contains("gdrive://Práce/dir/old.txt"), "{found:?}");
        assert_eq!(found.split('\0').count(), 2 + 2 * 4);
        let found = find(&root, "*.txt", "", true, &AtomicBool::new(false), &mut ui);
        assert!(found.contains("gdrive://Práce/.private/report.txt"), "{found:?}");
        assert_eq!(job("delete", &[root.join(".private")], Path::new(""), "").0, "0");

        // A downloaded copy is edited and goes back only over what was downloaded.
        let (copy, remote) = (temp.path().join("a.txt"), root.join("a.txt"));
        let first = version(&remote);
        assert!(first.starts_with('\0'), "{first:?}");
        assert!(view(&copy, "", false).ends_with("\0alpha"));
        let opened = open_text(&copy);
        let opened: Vec<&str> = opened.split('\0').collect();
        assert_eq!((opened[0], opened[3]), ("", "alpha"));
        assert_eq!(save_text(&copy, "beta", opened[2], opened[1]), version(&copy));
        assert_eq!(save_text(&copy, "gamma", opened[2], opened[1]), "changed\0");
        assert_eq!(job("save", &[copy.clone()], &remote, &first[1..]).0, format!("0\0{}", version(&remote)));
        assert!(stat(&remote).starts_with("4\0"));
        assert_eq!(job("save", &[copy.clone()], &remote, &first[1..]).0, "0\0changed");
        assert!(job("save", &[copy], &remote, "").0.starts_with("0\0\0"));

        // Out of an archive; into one only through the disk.
        let archive = left.join("all.zip");
        assert_eq!(job("pack", &[left.join("a.txt")], &archive, "").0, "0");
        assert_eq!(job("copy", &[archive.join("a.txt")], &root.join("dir"), "").0, "0");
        assert_eq!(names(&root.join("dir")), ["fa.txt", "fold.txt"]);
        assert!(job("copy", &[root.join("a.txt")], &archive, "").0.contains("nejdřív stáhněte"));
        assert!(job("pack", &[root.join("a.txt")], &left.join("x.zip"), "").0.contains("nejdřív stáhněte"));
        assert_eq!(job("move", &[root.join("dir")], &left, "").0, "0");
        assert_eq!(names(&left.join("dir")), ["fa.txt", "fold.txt"]);
        assert_eq!(job("delete", &[root.join("a.txt")], Path::new(""), "").0, "0");
        assert_eq!(names(&root), ["f.hidden"]);

        let accounts = cloud_accounts();
        let accounts: Vec<&str> = accounts.split('\0').collect();
        assert_eq!(accounts.len(), 2 * 8);
        assert_eq!(accounts[8..], ["gdrive://Práce", "gdrive", "Práce", "client", "secret", "", "user@gmail.com", "1"]);
        let change = |job: &str, arguments: &[&str]| {
            change_account(job, &arguments.iter().map(|text| (*text).to_owned()).collect::<Vec<_>>(), &AtomicBool::new(false))
        };
        assert_eq!(change("put", &["onedrive", "", " Doma ", "client", "", ""]), "");
        assert_ne!(change("put", &["onedrive", "", "Doma", "client", "", ""]), "");
        assert!(start_sign_in("onedrive", "Doma").starts_with("\0http"));
        assert_eq!(change("remove", &["onedrive", "Doma"]), "");
        assert_eq!(drives.accounts().len(), 2);

        let change = |job: &str, arguments: &[&str]| {
            change_server(job, &arguments.iter().map(|text| (*text).to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(servers(), "");
        assert_eq!(change("put", &["", "Domov", "localhost", "x", "me", "auto", "", "", "0", "sftp", "", ""]), "Neplatný port");
        assert_eq!(change("put", &["", " Domov ", "localhost", "1", "me", "key", "/key", "www", "1", "sftp", "", ""]), "");
        assert_eq!(change("put", &["", "NAS", "nas", "445", "", "auto", "", "", "0", "smb", "data", "DOMA"]), "");
        assert!(servers().ends_with("smb\0data\0DOMA") && servers().contains("smb://NAS"));
        let answer = servers();
        let fields: Vec<&str> = answer.split('\0').collect();
        assert_eq!(change("remove", &fields[16..17]), "");
        let fields = &fields[..15];
        assert_eq!((fields[0], &fields[2..]), ("sftp://Domov", &["Domov", "localhost", "1", "me", "key", "/key", "www", "1", "0", "0", "sftp", "", ""][..]));
        assert!(enter_server(fields[1]).ends_with('\0') && !list(Path::new("sftp://Domov"), true).starts_with('\0'));
        for job in ["disconnect", "forget-key", "forget-password", "remove"] {
            assert_eq!(change(job, &fields[1..2]), "", "{job}");
        }
        assert_ne!(change("sing", &fields[1..2]), "");
        assert_eq!(servers(), "");
    }

    #[test]
    fn emptied_trash_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let trash = temp.path().join(".SalamanderRS-Trash");
        fs::create_dir_all(trash.join("files/dir/sub")).unwrap();
        fs::create_dir(trash.join("info")).unwrap();
        fs::write(trash.join("files/.hidden"), "").unwrap();
        fs::write(trash.join("info/.hidden.json"), "{}").unwrap();
        assert!(list(&trash.join("files"), false).contains(".hidden"));
        assert!(job("restore", &[trash.join("files/.hidden")], Path::new(""), "").0.contains("není známo"));
        assert!(rename(&trash.join("files/.hidden"), &trash.join("files/seen")).contains("v koši"));
        assert_eq!(job("delete", &[trash.join("files/.hidden")], Path::new(""), "").0, "0");
        assert!(!trash.join("info/.hidden.json").exists());
        assert_eq!(job("empty", &[temp.path().to_path_buf()], Path::new(""), "").0, "0");
        assert!(!trash.exists() && temp.path().exists());
        // A place without a storage of Android has no trash.
        fs::write(temp.path().join("a"), "").unwrap();
        assert!(job("trash", &[temp.path().join("a")], Path::new(""), "").0.contains("koš není"));
        assert!(temp.path().join("a").exists());
    }
}
