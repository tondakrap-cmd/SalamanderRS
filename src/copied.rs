//! What a move has copied, so that nothing else disappears from the source: files may be added
//! there or change while the copying goes on. And what a copy was like when it was made.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::model::OpError;
use crate::portable;

pub const LEFT: &str = "během přesunu přibylo nebo se změnilo, proto zůstalo na původním místě";

/// State of one entry before it was copied.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Stamp {
    Directory,
    Link,
    File { size: u64, modified: Option<SystemTime> },
}

impl Stamp {
    pub fn of(metadata: &fs::Metadata) -> Stamp {
        if metadata.file_type().is_symlink() {
            Stamp::Link
        } else if metadata.is_dir() {
            Stamp::Directory
        } else {
            Stamp::File { size: metadata.len(), modified: metadata.modified().ok() }
        }
    }
}

/// An entry before it was copied, to recognize that it is still the same one.
#[derive(Clone, Copy, Debug)]
pub struct Original {
    stamp: Stamp,
    /// Not known on a server.
    mark: Option<portable::Mark>,
}

impl Original {
    pub fn of(path: &Path, metadata: &fs::Metadata) -> Original {
        let stamp = Stamp::of(metadata);
        // What is in a directory is compared one by one.
        let mark = if stamp == Stamp::Directory { None } else { portable::Mark::of(path, metadata) };
        Original { stamp, mark }
    }

    pub fn at(path: &Path) -> io::Result<Original> {
        fs::symlink_metadata(path).map(|metadata| Original::of(path, &metadata))
    }

    pub fn is_same(&self, now: &Original) -> bool {
        self.stamp == now.stamp && self.mark.is_none_or(|mark| now.mark.is_some_and(|now| mark.is_same(&now)))
    }
}

impl From<Stamp> for Original {
    fn from(stamp: Stamp) -> Original {
        Original { stamp, mark: None }
    }
}

/// Paths, sizes and times of a file or a whole tree in a few bytes, to recognize later whether
/// somebody has worked with it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Contents {
    entries: u64,
    sum: u64,
}

impl Contents {
    pub fn add(&mut self, path: &Path, stamp: Stamp) {
        let mut hasher = DefaultHasher::new();
        (path, stamp).hash(&mut hasher);
        self.entries += 1;
        // The order must not matter, a directory lists its entries in any.
        self.sum = self.sum.wrapping_add(hasher.finish());
    }

    /// What is on the disk now.
    pub fn of(path: &Path) -> io::Result<Contents> {
        let mut contents = Contents::default();
        contents.add_tree(path)?;
        Ok(contents)
    }

    fn add_tree(&mut self, path: &Path) -> io::Result<()> {
        let stamp = Stamp::of(&fs::symlink_metadata(path)?);
        self.add(path, stamp);
        if stamp == Stamp::Directory {
            for entry in fs::read_dir(path)? {
                self.add_tree(&entry?.path())?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Copied {
    entries: HashMap<PathBuf, Original>,
}

impl Copied {
    /// `original` is from the time before the copying began.
    pub fn add(&mut self, path: &Path, original: impl Into<Original>) {
        self.entries.insert(path.to_path_buf(), original.into());
    }

    pub fn contains(&self, path: &Path, now: impl Into<Original>) -> bool {
        self.entries.get(path).is_some_and(|original| original.is_same(&now.into()))
    }

    /// Deletes everything copied from `root` on the disk and reports what had to stay.
    pub fn remove(&self, root: &Path) -> Vec<OpError> {
        let mut errors = Vec::new();
        self.remove_entry(root, &mut errors);
        errors
    }

    /// Returns whether the entry is gone.
    fn remove_entry(&self, path: &Path, errors: &mut Vec<OpError>) -> bool {
        let mut fail = |error: String| {
            errors.push(OpError { source: path.to_path_buf(), target: None, error });
            false
        };
        let now = match Original::at(path) {
            Ok(now) => now,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
            Err(error) => return fail(error.to_string()),
        };
        if !self.contains(path, now) {
            return fail(LEFT.to_owned());
        }
        if now.stamp != Stamp::Directory {
            return match portable::remove_file(path) {
                Ok(()) => true,
                Err(error) => fail(error.to_string()),
            };
        }
        let entries = match fs::read_dir(path).and_then(|entries| entries.collect::<io::Result<Vec<_>>>()) {
            Ok(entries) => entries,
            Err(error) => return fail(error.to_string()),
        };
        let mut empty = true;
        for entry in entries {
            empty &= self.remove_entry(&entry.path(), errors);
        }
        // The reason why it is not empty is already among the errors.
        if !empty {
            return false;
        }
        match portable::remove_dir(path) {
            Ok(()) => true,
            Err(error) => {
                let error = if error.kind() == io::ErrorKind::DirectoryNotEmpty { LEFT.to_owned() } else { error.to_string() };
                errors.push(OpError { source: path.to_path_buf(), target: None, error });
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_tree(copied: &mut Copied, path: &Path) {
        let original = Original::at(path).unwrap();
        copied.add(path, original);
        if original.stamp == Stamp::Directory {
            for entry in fs::read_dir(path).unwrap() {
                add_tree(copied, &entry.unwrap().path());
            }
        }
    }

    #[test]
    fn only_what_was_copied_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        fs::create_dir(root.join("done")).unwrap();
        for name in ["a", "sub/b", "sub/deep/c", "done/d"] {
            fs::write(root.join(name), "old").unwrap();
        }
        let mut copied = Copied::default();
        add_tree(&mut copied, &root);
        fs::write(root.join("sub/deep/new"), "added").unwrap();
        fs::write(root.join("sub/b"), "changed").unwrap();
        fs::create_dir(root.join("empty")).unwrap();

        let errors = copied.remove(&root);
        let mut left: Vec<_> = errors.iter().map(|error| error.source.strip_prefix(&root).unwrap().to_path_buf()).collect();
        left.sort();
        assert_eq!(left, [Path::new("empty"), Path::new("sub/b"), Path::new("sub/deep/new")]);
        assert!(errors.iter().all(|error| error.error == LEFT));
        assert_eq!(fs::read_to_string(root.join("sub/deep/new")).unwrap(), "added");
        assert_eq!(fs::read_to_string(root.join("sub/b")).unwrap(), "changed");
        for name in ["a", "sub/deep/c", "done"] {
            assert!(!root.join(name).exists(), "{name}");
        }
    }

    #[test]
    fn another_file_with_the_same_size_and_time_stays() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        fs::create_dir(&root).unwrap();
        let time = SystemTime::now() - std::time::Duration::from_secs(1000);
        let write = |path: &Path, text: &str| {
            fs::write(path, text).unwrap();
            crate::sys::set_times(path, None, Some(time)).unwrap();
        };
        for name in ["replaced", "rewritten", "same", "linked"] {
            write(&root.join(name), "before");
        }
        fs::hard_link(root.join("linked"), root.join("linked too")).unwrap();
        let mut copied = Copied::default();
        add_tree(&mut copied, &root);
        // Times on the disk are not finer than a tick of the system clock.
        std::thread::sleep(std::time::Duration::from_millis(50));
        write(&temp.path().join("new"), "AFTER!");
        fs::rename(temp.path().join("new"), root.join("replaced")).unwrap();
        fs::remove_file(root.join("rewritten")).unwrap();
        write(&root.join("rewritten"), "AFTER!");

        let errors = copied.remove(&root);
        assert_eq!(errors.len(), 2, "{errors:?}");
        for name in ["replaced", "rewritten"] {
            assert_eq!(fs::read_to_string(root.join(name)).unwrap(), "AFTER!");
        }
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    }

    #[test]
    fn unchanged_tree_disappears_whole() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        let outside = temp.path().join("outside");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "keep").unwrap();
        fs::write(root.join("sub/a"), "a").unwrap();
        portable::test_symlink(&outside, root.join("link"));
        let mut permissions = fs::metadata(root.join("sub/a")).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(root.join("sub/a"), permissions).unwrap();
        // Windows marks directories with their own icon as read-only.
        #[cfg(windows)]
        crate::sys::set_attributes(&root.join("sub"), 1).unwrap();

        let mut copied = Copied::default();
        add_tree(&mut copied, &root);
        let errors = copied.remove(&root);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!root.exists());
        assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "keep");
    }
}
