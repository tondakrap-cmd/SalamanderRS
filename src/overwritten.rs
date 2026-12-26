//! What has been put in place of something else on this computer. Undoing an earlier operation
//! would then return something else than it had put there. Everything that writes to the disk
//! tells it here and right away, because operations overlap.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

use crate::arrived::path_key;
use crate::portable;

/// Orders the changes in time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Moment(u64);

/// When it happened the last time.
#[derive(Clone, Copy, Default)]
struct Last {
    itself: Moment,
    /// To anything in the directory.
    inside: Moment,
    /// It has gone, with everything in it.
    gone: Moment,
}

/// Only hashes of the paths, there may be very many of them.
struct Log {
    now: Moment,
    paths: HashMap<u64, Last>,
    limit: usize,
    /// Nothing is known about what was before.
    known_since: Moment,
}

fn hash(path: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}

impl Log {
    fn new(limit: usize) -> Self {
        Log { now: Moment(0), paths: HashMap::new(), limit, known_since: Moment(0) }
    }

    fn begin(&mut self) {
        if self.paths.len() >= self.limit {
            self.paths = HashMap::new();
            self.known_since = self.now;
        }
        self.now.0 += 1;
    }

    fn note(&mut self, path: &Path) {
        self.begin();
        let key = path_key(path);
        let mut ancestors = Path::new(&key).ancestors();
        if let Some(path) = ancestors.next() {
            self.paths.entry(hash(path)).or_default().itself = self.now;
        }
        for directory in ancestors {
            self.paths.entry(hash(directory)).or_default().inside = self.now;
        }
    }

    fn anew(&mut self, path: &Path) {
        self.begin();
        self.paths.entry(hash(Path::new(&path_key(path)))).or_default().gone = self.now;
    }

    fn last(&self, path: &Path) -> Last {
        let key = path_key(path);
        let mut ancestors = Path::new(&key).ancestors().map(|path| self.paths.get(&hash(path)).copied().unwrap_or_default());
        let mut last = ancestors.next().unwrap_or_default();
        last.gone = ancestors.map(|directory| directory.gone).fold(last.gone, Moment::max);
        last
    }

    fn itself_since(&self, path: &Path, since: Moment) -> bool {
        let last = self.last(path);
        since < self.known_since || last.itself.max(last.gone) > since
    }

    fn since(&self, path: &Path, since: Moment) -> bool {
        self.itself_since(path, since) || self.last(path).inside > since
    }
}

static LOG: LazyLock<Mutex<Log>> = LazyLock::new(|| Mutex::new(Log::new(500_000)));

fn log() -> MutexGuard<'static, Log> {
    LOG.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The path without links to directories on the way. What is at it may be a link.
pub fn real(path: &Path) -> PathBuf {
    let directory = path.parent().and_then(|directory| portable::canonicalize(directory).ok());
    directory.zip(path.file_name()).map_or_else(|| path.to_path_buf(), |(directory, name)| directory.join(name))
}

/// Something else is at `path` now, or a directory there is being merged with another one.
pub fn note(path: &Path) {
    let path = real(path);
    log().note(&path);
}

/// What an operation has put to `path` or into it is not there any more: it was deleted for good,
/// or the place was empty and now has something that cannot be undone, such as a downloaded file.
pub fn anew(path: &Path) {
    let path = real(path);
    log().anew(&path);
}

/// To be asked for before an item is put to its place.
pub fn now() -> Moment {
    log().now
}

/// Whether what was put to the [`real`] `path` after `since` has been replaced. Names that differ only in
/// case are taken as one, and after very many changes everything old is taken as replaced.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn itself_since(path: &Path, since: Moment) -> bool {
    log().itself_since(path, since)
}

/// The same, or whether anything in that directory has been.
pub fn since(path: &Path, since: Moment) -> bool {
    log().since(path, since)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_opened_by_a_link() {
        let temp = tempfile::tempdir().unwrap();
        let root = portable::canonicalize(temp.path()).unwrap();
        std::fs::create_dir(root.join("dir")).unwrap();
        let link = root.join("link");
        if !portable::test_symlink(root.join("dir"), &link) {
            return;
        }
        assert_eq!((real(&link.join("x")), real(&link)), (root.join("dir/x"), link.clone()));
        let before = now();
        note(&link.join("x"));
        assert!(itself_since(&root.join("dir/x"), before) && since(&root.join("dir"), before));
        assert!(!since(&link, before));
    }

    #[test]
    fn order_of_changes() {
        let mut log = Log::new(9);
        let start = log.now;
        log.note(Path::new("/dest/Tree/x"));
        let after = log.now;
        for (path, itself, any) in
            [("/dest/tree/x", true, true), ("/dest/tree", false, true), ("/dest", false, true), ("/dest/tree/y", false, false), ("/dest/tree/x/z", false, false)]
        {
            let path = Path::new(path);
            assert_eq!((log.itself_since(path, start), log.since(path, start)), (itself, any), "{path:?}");
            assert!(!log.since(path, after));
        }
        // What has gone took everything in it along.
        log.anew(Path::new("/dest/tree"));
        for (path, gone) in [("/dest/tree", true), ("/dest/Tree/y/z", true), ("/dest", false), ("/dest/tree2", false)] {
            assert_eq!((log.itself_since(Path::new(path), after), log.since(Path::new(path), after)), (gone, gone), "{path}");
        }
        let after = log.now;
        // When there is too much of it, the old is not known any more.
        for name in 0..4 {
            log.note(&Path::new("/other").join(name.to_string()));
        }
        assert_eq!(log.known_since, Moment(0));
        let full = log.now;
        log.note(Path::new("/other/last"));
        assert!(log.paths.len() < 9);
        assert!(log.since(Path::new("/dest/tree/y"), after) && log.itself_since(Path::new("/dest/tree/y"), after));
        assert!(!log.since(Path::new("/dest/tree/y"), full) && log.since(Path::new("/other/last"), full));
    }
}
