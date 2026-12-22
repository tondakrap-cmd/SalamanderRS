//! The core as the Android application sees it: plain functions over text.
//!
//! Every answer is one string of fields separated by NUL, which no file name can contain;
//! it crosses JNI in one piece instead of thousands of small objects.

use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::archive::{self, ExtractRequest, JobResult, PackFormat};
use crate::model::{self, EntryKind, FileEntry, Mask, OpError};
use crate::ops::{self, ConflictAction, Op, OpEvent, OpKind, Outcome};
use crate::{portable, search};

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
    let listing = match archive::split_virtual(path) {
        Some((file, inner)) => model::read_archive_directory(&file, &inner, show_hidden),
        None => model::read_directory(path, show_hidden),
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

fn error_text(error: &io::Error) -> String {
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
/// unpacking over existing files.
pub fn run(
    job: &str,
    sources: Vec<PathBuf>,
    target: &Path,
    option: &str,
    cancel: &AtomicBool,
    ui: &mut dyn Ui,
) -> String {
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
                errors.extend(ops::delete_permanently(vec![source]));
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

/// Creates a directory or an empty file; an empty answer means success.
pub fn create(path: &Path, directory: bool) -> String {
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
    if archive::split_virtual(old).is_some_and(|(_, inner)| !inner.as_os_str().is_empty()) {
        return "v archivu tato operace není podporována".to_owned();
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
        total.add(ops::measure(path, cancel));
    }
    format!("{}\0{}\0{}\0{}", total.files, total.dirs, total.bytes, total.errors)
}

/// More results would be of no use on a small screen.
const MAX_FOUND: usize = 5000;

/// `cancelled, errors`, then `path, kind, size, modified` of each match.
pub fn find(root: &Path, mask: &str, content: &str, show_hidden: bool, cancel: &AtomicBool, ui: &mut dyn Ui) -> String {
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
}
