//! Tree of all the directories under one, as the preview shows it: the tree first and the files
//! of the directory itself below it, like in XTree.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::archive::Index;
use crate::model::{format_bytes, EntryKind};
use crate::sys;

/// The cursor only stops at the directory, so the disk is not read for long because of it.
const TIME_LIMIT: Duration = Duration::from_secs(1);
/// Directories and files shown; the others are only counted.
const MAX_FOLDERS: usize = 1000;
const MAX_FILES: usize = 1000;

#[derive(Default)]
struct Folder {
    name: String,
    parent: usize,
    /// Always after their parent.
    children: Vec<usize>,
    /// Files in it, after [`Tree::add_up`] also those deeper.
    files: u64,
    size: u64,
    /// There may be more in it.
    partial: bool,
    /// Why nothing is shown in it.
    note: &'static str,
}

pub struct Tree {
    /// The first one is the root.
    folders: Vec<Folder>,
    /// Files of the root.
    files: Vec<(String, u64)>,
}

/// A line break in a name would look like another item.
fn printable(name: &std::ffi::OsStr) -> String {
    name.to_string_lossy().replace(char::is_control, "\u{fffd}")
}

fn is_dot_name(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy().starts_with('.')
}

impl Tree {
    fn new() -> Tree {
        Tree { folders: vec![Folder::default()], files: Vec::new() }
    }

    fn add_folder(&mut self, parent: usize, name: String) -> usize {
        let index = self.folders.len();
        self.folders.push(Folder { name, parent, ..Folder::default() });
        self.folders[parent].children.push(index);
        index
    }

    fn add_file(&mut self, parent: usize, name: &std::ffi::OsStr, size: u64) {
        let folder = &mut self.folders[parent];
        folder.files += 1;
        folder.size = folder.size.saturating_add(size);
        if parent == 0 {
            self.files.push((printable(name), size));
        }
    }

    /// Reads a directory of this computer. It goes level by level, so that when the time is up,
    /// the deepest directories are missing and not the last ones.
    pub fn read(root: &Path, show_hidden: bool, cancel: &AtomicBool) -> Result<Tree, String> {
        Tree::read_within(root, show_hidden, cancel, TIME_LIMIT)
    }

    fn read_within(root: &Path, show_hidden: bool, cancel: &AtomicBool, limit: Duration) -> Result<Tree, String> {
        let start = Instant::now();
        let is_over = || cancel.load(Ordering::Relaxed) || start.elapsed() > limit;
        let device = fs::metadata(root).map(|metadata| device_of(&metadata)).map_err(|error| error.to_string())?;
        let mut tree = Tree::new();
        let mut waiting = VecDeque::from([(0, root.to_path_buf())]);
        while let Some((folder, path)) = waiting.pop_front() {
            // The directory itself is read always, at least its beginning.
            if folder != 0 && is_over() {
                tree.folders[folder].partial = true;
                continue;
            }
            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) if folder == 0 => return Err(error.to_string()),
                Err(_) => {
                    tree.folders[folder].note = "nelze přečíst";
                    tree.folders[folder].partial = true;
                    continue;
                }
            };
            for (count, entry) in entries.enumerate() {
                if count % 256 == 255 && is_over() {
                    tree.folders[folder].partial = true;
                    break;
                }
                let Ok((name, metadata)) = entry.and_then(|entry| Ok((entry.file_name(), entry.metadata()?))) else {
                    continue;
                };
                if !show_hidden && (is_dot_name(&name) || sys::is_hidden_attribute(sys::attributes_of(&metadata))) {
                    continue;
                }
                let path = path.join(&name);
                if metadata.is_dir() {
                    let child = tree.add_folder(folder, printable(&name));
                    let note = if sys::is_online_only(&metadata) {
                        "jen v cloudu"
                    } else if device_of(&metadata) != device {
                        "jiný disk"
                    } else {
                        waiting.push_back((child, path));
                        continue;
                    };
                    tree.folders[child].note = note;
                    tree.folders[child].partial = true;
                } else if folder == 0 && metadata.is_symlink() && fs::metadata(&path).is_ok_and(|target| target.is_dir()) {
                    // Following links could go round in circles.
                    let child = tree.add_folder(folder, printable(&name));
                    tree.folders[child].note = "odkaz";
                } else {
                    tree.add_file(folder, &name, if metadata.is_file() { metadata.len() } else { 0 });
                }
            }
        }
        tree.add_up();
        Ok(tree)
    }

    /// Directory `inner` of an archive; directories may be known only from paths of files.
    pub fn of_archive(index: &Index, inner: &Path, show_hidden: bool) -> Tree {
        let mut tree = Tree::new();
        // By the parent and the name: whole paths of very deep directories would take much memory.
        let mut known: HashMap<(usize, OsString), usize> = HashMap::new();
        // The last one of the same name counts, as in the panel.
        let mut files: BTreeMap<(usize, OsString), u64> = BTreeMap::new();
        for entry in &index.entries {
            let Ok(relative) = entry.path.strip_prefix(inner) else { continue };
            if !show_hidden && relative.iter().any(is_dot_name) {
                continue;
            }
            let mut folder = 0;
            let mut parts = relative.iter().peekable();
            while let Some(part) = parts.next() {
                if parts.peek().is_none() && entry.kind != EntryKind::Directory {
                    files.insert((folder, part.to_owned()), entry.size);
                } else {
                    folder = *known
                        .entry((folder, part.to_owned()))
                        .or_insert_with(|| tree.add_folder(folder, printable(part)));
                }
            }
        }
        for ((folder, name), size) in files {
            tree.add_file(folder, &name, size);
        }
        tree.add_up();
        tree
    }

    fn add_up(&mut self) {
        for index in (1..self.folders.len()).rev() {
            let Folder { parent, files, size, partial, .. } = self.folders[index];
            let parent = &mut self.folders[parent];
            parent.files += files;
            parent.size = parent.size.saturating_add(size);
            parent.partial |= partial;
        }
        for index in 0..self.folders.len() {
            let mut children = std::mem::take(&mut self.folders[index].children);
            children.sort_by_cached_key(|child| self.folders[*child].name.to_lowercase());
            self.folders[index].children = children;
        }
        self.files.sort_by_cached_key(|(name, _)| name.to_lowercase());
    }

    pub fn is_empty(&self) -> bool {
        self.folders.len() == 1 && self.files.is_empty()
    }

    pub fn status(&self) -> String {
        let root = &self.folders[0];
        let (start, end) = if root.partial { ("Nejméně", ", strom není celý") } else { ("Celkem", "") };
        let folders = self.folders.len() - 1;
        format!("{start} {} souborů, {folders} adresářů — {}{end}", root.files, format_bytes(root.size))
    }

    pub fn text(&self) -> String {
        self.text_within(MAX_FOLDERS, MAX_FILES)
    }

    fn text_within(&self, max_folders: usize, max_files: usize) -> String {
        // The upper levels have precedence.
        let mut shown = vec![false; self.folders.len()];
        let mut level = VecDeque::from([0]);
        let mut left = max_folders + 1;
        while let Some(folder) = level.pop_front().filter(|_| left > 0) {
            left -= 1;
            shown[folder] = true;
            level.extend(&self.folders[folder].children);
        }

        let mut text = String::new();
        // Not by recursion, an archive can have directories thousands of levels deep.
        let mut stack = vec![(0, 0)];
        let mut prefix = String::new();
        while let Some((folder, position)) = stack.last_mut() {
            let children = &self.folders[*folder].children;
            let next = children.get(*position).filter(|child| shown[**child]);
            let Some(&child) = next else {
                if *position < children.len() {
                    text.push_str(&format!("{:>10}  {prefix}└─ … a dalších {}\n", "", children.len() - *position));
                }
                stack.pop();
                // What the parent has added.
                for _ in 0..3 {
                    prefix.pop();
                }
                continue;
            };
            *position += 1;
            let is_last = *position == children.len();
            let item = &self.folders[child];
            let size = match (item.partial, item.size) {
                (true, 0) => "?".to_owned(),
                (true, size) => format!("> {}", format_bytes(size)),
                (false, _) if item.note == "odkaz" => String::new(),
                (false, size) => format_bytes(size),
            };
            let note = if item.note.is_empty() { String::new() } else { format!("  ({})", item.note) };
            let branch = if is_last { "└─ " } else { "├─ " };
            text.push_str(&format!("{size:>10}  {prefix}{branch}{}/{note}\n", item.name));
            prefix.push_str(if is_last { "   " } else { "│  " });
            stack.push((child, 0));
        }

        if !text.is_empty() && !self.files.is_empty() {
            text.push('\n');
        }
        for (name, size) in self.files.iter().take(max_files) {
            text.push_str(&format!("{:>10}  {name}\n", format_bytes(*size)));
        }
        if self.files.len() > max_files {
            text.push_str(&format!("{:>10}  … a dalších {}\n", "", self.files.len() - max_files));
        }
        text
    }
}

#[cfg(unix)]
fn device_of(metadata: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::dev(metadata)
}

/// Other disks are connected to directories by links there, which are not followed.
#[cfg(not(unix))]
fn device_of(_metadata: &fs::Metadata) -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::tests::{raw_archive, REGULAR};

    fn sample() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let file = |path: &str, size: usize| {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x".repeat(size)).unwrap();
        };
        file("b/deep/er/c.txt", 3);
        file("b/d.txt", 20);
        file("A/e.txt", 100);
        file("z.txt", 1);
        file(".hidden/f.txt", 1000);
        fs::create_dir(dir.path().join("c")).unwrap();
        dir
    }

    const EXPECTED: &str = "     100 B  ├─ A/
      23 B  ├─ b/
       3 B  │  └─ deep/
       3 B  │     └─ er/
       0 B  └─ c/

       1 B  z.txt
";

    fn read(path: &Path, limit: Duration) -> Tree {
        Tree::read_within(path, false, &AtomicBool::new(false), limit).unwrap()
    }

    #[test]
    fn tree_and_files_of_the_directory() {
        let dir = sample();
        let tree = read(dir.path(), Duration::MAX);
        assert_eq!(tree.text(), EXPECTED);
        assert_eq!(tree.status(), "Celkem 4 souborů, 5 adresářů — 124 B");
        let all = Tree::read_within(dir.path(), true, &AtomicBool::new(false), Duration::MAX).unwrap();
        assert!(all.text().contains(".hidden/"));
        assert!(Tree::read(&dir.path().join("missing"), false, &AtomicBool::new(false)).is_err());
        assert!(read(&dir.path().join("c"), Duration::MAX).is_empty());
    }

    #[test]
    fn unfinished_tree_says_so() {
        let dir = sample();
        let tree = read(dir.path(), Duration::ZERO);
        // The directory itself is complete.
        assert!(tree.text().contains("         ?  ├─ b/\n"), "{}", tree.text());
        assert!(tree.text().contains("z.txt"));
        assert_eq!(tree.status(), "Nejméně 1 souborů, 3 adresářů — 1 B, strom není celý");
    }

    #[test]
    fn upper_levels_are_shown_first() {
        let dir = sample();
        let text = read(dir.path(), Duration::MAX).text_within(3, 0);
        assert_eq!(
            text,
            "     100 B  ├─ A/
      23 B  ├─ b/
            │  └─ … a dalších 1
       0 B  └─ c/

            … a dalších 1
"
        );
        let text = read(dir.path(), Duration::MAX).text_within(2, 1);
        assert!(text.contains("            └─ … a dalších 1\n"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        let dir = sample();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("circle")).unwrap();
        let text = read(dir.path(), Duration::MAX).text();
        assert!(text.contains("            └─ circle/  (odkaz)\n"), "{text}");
    }

    #[test]
    fn tree_of_an_archive() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.tar");
        // Directories have no entries of their own, `z.txt` is there twice.
        let deep = format!("top/{}f", "d/".repeat(3000));
        let hundred = "x".repeat(100);
        let twenty = "x".repeat(20);
        let members = [
            ("top/b/deep/er/c.txt", REGULAR, "xxx"),
            ("top/z.txt", REGULAR, "long"),
            ("top/A/e.txt", REGULAR, &hundred),
            ("top/b/d.txt", REGULAR, &twenty),
            ("top/.hidden/f", REGULAR, "x"),
            ("top/z.txt", REGULAR, "x"),
            ("other/g", REGULAR, "x"),
        ];
        raw_archive(&archive, &members);
        let tree = Tree::of_archive(&crate::archive::index(&archive).unwrap(), Path::new("top"), false);
        assert_eq!(tree.text(), EXPECTED.replace("       0 B  └─ c/\n", "").replace("├─ b/", "└─ b/").replace('│', " "));
        assert_eq!(tree.status(), "Celkem 4 souborů, 4 adresářů — 124 B");

        let archive = dir.path().join("deep.tar");
        raw_archive(&archive, &[(&deep, REGULAR, "x")]);
        let tree = Tree::of_archive(&crate::archive::index(&archive).unwrap(), Path::new(""), false);
        assert_eq!(tree.status(), "Celkem 1 souborů, 3001 adresářů — 1 B");
        assert_eq!(tree.text().lines().count(), MAX_FOLDERS + 1);
    }

    #[cfg(windows)]
    #[test]
    fn directories_in_the_cloud_are_not_read() {
        let dir = sample();
        sys::test_set_offline(&dir.path().join("b"));
        let text = read(dir.path(), Duration::MAX).text();
        assert!(text.contains("├─ b/  (jen v cloudu)\n"), "{text}");
        assert!(!text.contains("deep"));
    }
}
