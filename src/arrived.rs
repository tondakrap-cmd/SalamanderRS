//! What an operation has already put to its destination. "Overwrite all" was meant for what had
//! been there before, not for another source that ends up under the same name.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::Path;

/// Names that differ only in case are one file on some disks.
pub fn path_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// Only hashes of the paths, an operation may have millions of them.
#[derive(Default)]
pub struct Arrived {
    exact: HashSet<u64>,
    folded: HashSet<u64>,
}

fn hash(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

impl Arrived {
    /// `target` is what the name really was in the end. A directory only if there is nothing else
    /// in it.
    pub fn add(&mut self, target: &Path) {
        self.exact.insert(hash(target));
        self.folded.insert(hash(path_key(target)));
    }

    /// Whether `target` itself has been added, perhaps in different case.
    pub fn may_be(&self, target: &Path) -> bool {
        self.folded.contains(&hash(path_key(target)))
    }

    /// Whether the existing `target` below `root` is, or is inside, something that has arrived.
    /// When the names differ in case, `lists` tells whether a directory lists an entry with
    /// exactly this name: then it is another one.
    pub fn has(&self, target: &Path, root: &Path, mut lists: impl FnMut(&Path, &OsStr) -> bool) -> bool {
        let below = || target.ancestors().take_while(|path| *path != root);
        if below().any(|path| self.exact.contains(&hash(path))) {
            return true;
        }
        below().any(|path| self.folded.contains(&hash(path_key(path))))
            && !below().all(|path| path.parent().zip(path.file_name()).is_none_or(|(parent, name)| lists(parent, name)))
    }
}

/// For [`Arrived::has`] on the disk.
pub fn listed(directory: &Path, name: &OsStr) -> bool {
    fs::read_dir(directory).is_ok_and(|entries| entries.flatten().any(|entry| entry.file_name() == name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_in_different_case() {
        let mut arrived = Arrived::default();
        let root = Path::new("/dst");
        arrived.add(Path::new("/dst/sub/a.txt"));
        arrived.add(Path::new("/dst/Whole"));
        let folding = |target: &str| arrived.has(Path::new(target), root, |_, name| name == "a.txt" || name == "Whole" || name == "x");
        for target in ["/dst/sub/a.txt", "/dst/sub/A.txt", "/dst/SUB/a.txt", "/dst/Whole/x", "/dst/whole/x"] {
            assert!(folding(target), "{target}");
        }
        for target in ["/dst/sub/b.txt", "/dst/sub", "/dst/a.txt"] {
            assert!(!folding(target), "{target}");
        }
        assert!(arrived.may_be(Path::new("/dst/SUB/a.txt")) && !arrived.may_be(Path::new("/dst/Whole/x")));
        // Where both names are listed, they are two files.
        assert!(!arrived.has(Path::new("/dst/sub/A.txt"), root, |_, _| true));
        assert!(arrived.has(Path::new("/dst/sub/a.txt"), root, |_, _| true));
    }

    #[test]
    fn exactly_listed_names() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "").unwrap();
        assert!(listed(temp.path(), OsStr::new("a.txt")));
        assert!(!listed(temp.path(), OsStr::new("A.txt")));
        assert!(!listed(&temp.path().join("missing"), OsStr::new("a.txt")));
    }
}
