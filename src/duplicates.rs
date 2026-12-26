//! Files with the same content under some directories, and deleting all but one of them.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use crate::model::OpError;
use crate::{filediff, portable, sys};

/// Files that differ mostly do so at the beginning, which saves reading the rest.
const BEGINNING: usize = 16 * 1024;
const BUFFER: usize = 1024 * 1024;

pub struct Query {
    pub roots: Vec<PathBuf>,
    /// Smaller files are left out; empty ones always.
    pub min_size: u64,
    pub include_hidden: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Copy {
    pub path: PathBuf,
    pub modified: Option<SystemTime>,
}

/// Files with the same content, sorted by path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Group {
    pub size: u64,
    pub copies: Vec<Copy>,
}

impl Group {
    /// What deleting all but one saves.
    pub fn extra(&self) -> u64 {
        self.size * (self.copies.len() as u64 - 1)
    }
}

pub enum Progress<'a> {
    Directory(&'a Path),
    /// Read and all bytes to be compared.
    Compared(u64, u64),
}

#[derive(Debug, Default)]
pub struct Found {
    /// Those that take the most extra place first.
    pub groups: Vec<Group>,
    pub errors: u64,
    pub cancelled: bool,
}

pub fn search(query: &Query, cancel: &AtomicBool, mut progress: impl FnMut(Progress)) -> Found {
    let mut found = Found::default();
    let mut by_size: HashMap<u64, Vec<Copy>> = HashMap::new();
    for (size, copy) in files(query, cancel, &mut found.errors, &mut progress) {
        by_size.entry(size).or_default().push(copy);
    }
    by_size.retain(|_, copies| copies.len() > 1);

    let total = by_size.iter().map(|(size, copies)| size * copies.len() as u64).sum();
    let mut done = 0;
    let state = RandomState::new();
    let mut buffer = vec![0; BUFFER];
    // The largest first: what is found before the user stops it matters the most.
    let mut sizes: Vec<(u64, Vec<Copy>)> = by_size.into_iter().collect();
    sizes.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
    for (size, mut copies) in sizes {
        copies.sort_by(|a, b| a.path.cmp(&b.path));
        let after = done + size * copies.len() as u64;
        forget_links(&mut copies);
        let mut groups = vec![copies];
        for limit in [BEGINNING as u64, u64::MAX] {
            if limit == u64::MAX && size <= BEGINNING as u64 {
                break;
            }
            let mut finer = Vec::new();
            for copies in groups {
                let mut same: Vec<Vec<Copy>> = Vec::new();
                // There may be very many files of one size, all of them different.
                let mut known: HashMap<u64, usize> = HashMap::new();
                for copy in copies {
                    let mut read = |bytes| {
                        if limit == u64::MAX {
                            progress(Progress::Compared(done + bytes, total));
                        }
                    };
                    let hash = match hash(&copy.path, limit, &state, &mut buffer, cancel, &mut read) {
                        Ok(Some(hash)) => hash,
                        Ok(None) => {
                            found.cancelled = true;
                            break;
                        }
                        Err(_) => {
                            found.errors += 1;
                            continue;
                        }
                    };
                    if limit == u64::MAX {
                        done += size;
                    }
                    let at = *known.entry(hash).or_insert(same.len());
                    match same.get_mut(at) {
                        Some(copies) => copies.push(copy),
                        None => same.push(vec![copy]),
                    }
                }
                finer.extend(same.into_iter().filter(|copies| copies.len() > 1));
            }
            groups = finer;
            if found.cancelled {
                break;
            }
        }
        if found.cancelled {
            // This size was not read to the end.
            break;
        }
        found.groups.extend(groups.into_iter().map(|copies| Group { size, copies }));
        done = after;
    }
    found.cancelled |= cancel.load(Ordering::Relaxed);
    found.groups.sort_by_key(|group| std::cmp::Reverse(group.extra()));
    found
}

/// All files of the query with their sizes.
fn files(query: &Query, cancel: &AtomicBool, errors: &mut u64, progress: &mut impl FnMut(Progress)) -> Vec<(u64, Copy)> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    // One root may be inside another.
    let mut stack: Vec<PathBuf> = query.roots.iter().rev().map(|root| portable::canonicalize(root).unwrap_or_else(|_| root.clone())).collect();
    let roots: HashSet<PathBuf> = stack.iter().cloned().collect();
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if roots.contains(&dir) && !seen.insert(dir.clone()) {
            continue;
        }
        progress(Progress::Directory(&dir));
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => {
                *errors += 1;
                continue;
            }
        };
        for entry in entries {
            let Ok((entry, metadata)) = entry.and_then(|entry| entry.metadata().map(|metadata| (entry, metadata))) else {
                *errors += 1;
                continue;
            };
            let hidden = entry.file_name().to_string_lossy().starts_with('.')
                || sys::is_hidden_attribute(sys::attributes_of(&metadata));
            if hidden && !query.include_hidden {
                continue;
            }
            if metadata.is_dir() {
                stack.push(entry.path());
            } else if metadata.is_file() && metadata.len() >= query.min_size.max(1) && !sys::is_online_only(&metadata) {
                // Reading what is only in the cloud would download it.
                files.push((metadata.len(), Copy { path: entry.path(), modified: metadata.modified().ok() }));
            }
        }
    }
    files
}

/// Two names of one file take the place only once.
fn forget_links(copies: &mut Vec<Copy>) {
    let mut seen = HashSet::new();
    copies.retain(|copy| portable::file_identity(&copy.path).map_or(true, |identity| seen.insert(identity)));
}

/// `None` when cancelled. `read` gets the number of bytes read so far.
fn hash(path: &Path, limit: u64, state: &RandomState, buffer: &mut [u8], cancel: &AtomicBool, read: &mut dyn FnMut(u64)) -> io::Result<Option<u64>> {
    let mut file = File::open(path)?;
    let mut hasher = state.build_hasher();
    let mut done = 0;
    while done < limit {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let part = buffer.len().min(usize::try_from(limit - done).unwrap_or(usize::MAX));
        let count = match file.read(&mut buffer[..part]) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hasher.write(&buffer[..count]);
        done += count as u64;
        read(done);
    }
    Ok(Some(hasher.finish()))
}

/// Which of the files to delete may really go: the content is compared byte by byte with the
/// one that stays, because the files may have changed since the search.
pub fn confirmed(kept: &Path, deleted: Vec<PathBuf>, cancel: &AtomicBool) -> (Vec<PathBuf>, Vec<OpError>) {
    let mut errors = Vec::new();
    let same = |path: &PathBuf| {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_file() || portable::same_file(kept, path) {
            return Ok(false);
        }
        let (mut first, mut second) = (File::open(kept)?, File::open(path)?);
        filediff::first_difference(&mut first, &mut second, &|| cancel.load(Ordering::Relaxed)).map(|at| at.is_none())
    };
    let deleted = deleted.into_iter().filter(|path| {
        let error = match same(path) {
            Ok(true) => return true,
            Ok(false) => "už není stejný jako soubor, který má zůstat, proto zůstává také".to_owned(),
            Err(error) => error.to_string(),
        };
        errors.push(OpError { source: path.clone(), target: Some(kept.to_path_buf()), error });
        false
    });
    (deleted.collect(), errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(roots: &[&Path], min_size: u64, include_hidden: bool) -> Found {
        let query = Query { roots: roots.iter().map(|root| root.to_path_buf()).collect(), min_size, include_hidden };
        search(&query, &AtomicBool::new(false), |_| {})
    }

    fn names(group: &Group) -> Vec<String> {
        group.copies.iter().map(|copy| copy.path.file_name().unwrap().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn same_files_are_grouped() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        let large = |last: u8| [vec![7; 3 * BUFFER], vec![last]].concat();
        for (name, content) in [
            ("a.bin", large(1)),
            ("sub/b.bin", large(1)),
            ("sub/other.bin", large(2)),
            ("sub/deep/c.txt", b"small".to_vec()),
            ("d.txt", b"small".to_vec()),
            ("e.txt", b"SMALL".to_vec()),
            (".hidden", b"small".to_vec()),
            ("empty1", Vec::new()),
            ("empty2", Vec::new()),
        ] {
            fs::write(root.join(name), content).unwrap();
        }
        // The second name of a file saves nothing when deleted.
        let _ = fs::hard_link(root.join("e.txt"), root.join("link.txt"));
        portable::test_symlink(root.join("a.bin"), root.join("symlink.bin"));

        let found = run(&[root, &root.join("sub")], 0, false);
        assert_eq!((found.errors, found.cancelled), (0, false));
        assert_eq!(found.groups.iter().map(names).collect::<Vec<_>>(), [["a.bin", "b.bin"], ["d.txt", "c.txt"]]);
        assert_eq!(found.groups[0].extra(), 3 * BUFFER as u64 + 1);
        assert_eq!(run(&[root], 100, false).groups.len(), 1);
        assert_eq!(names(&run(&[root], 0, true).groups[1]), [".hidden", "d.txt", "c.txt"]);
        assert!(run(&[&root.join("sub/deep")], 0, true).groups.is_empty());
        assert_eq!(run(&[&root.join("none")], 0, true).errors, 1);

        let query = Query { roots: vec![root.to_path_buf()], min_size: 0, include_hidden: false };
        let cancel = AtomicBool::new(false);
        let stopped = search(&query, &cancel, |progress| {
            if matches!(progress, Progress::Compared(..)) {
                cancel.store(true, Ordering::Relaxed);
            }
        });
        assert!(stopped.cancelled && stopped.groups.is_empty());
    }

    #[test]
    fn groups_keep_their_order() {
        let temp = tempfile::tempdir().unwrap();
        for number in 0..60 {
            fs::write(temp.path().join(format!("{number:02}")), format!("{:02}", number % 20)).unwrap();
        }
        let found = run(&[temp.path()], 0, false);
        let expected: Vec<_> = (0..20).map(|first| [0, 20, 40].map(|more| format!("{:02}", first + more))).collect();
        assert_eq!(found.groups.iter().map(names).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn only_the_same_files_are_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let [kept, same, changed, gone, link] = ["kept", "same", "changed", "gone", "link"].map(|name| temp.path().join(name));
        fs::write(&kept, "content").unwrap();
        fs::write(&same, "content").unwrap();
        fs::write(&changed, "CONTENT").unwrap();
        fs::hard_link(&kept, &link).unwrap();
        let all = vec![same.clone(), changed.clone(), gone.clone(), link.clone(), kept.clone()];
        let (deleted, errors) = confirmed(&kept, all, &AtomicBool::new(false));
        assert_eq!(deleted, [same]);
        assert_eq!(errors.iter().map(|error| &error.source).collect::<Vec<_>>(), [&changed, &gone, &link, &kept]);
    }
}
