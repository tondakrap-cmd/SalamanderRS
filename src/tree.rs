//! Tree of all the directories under one, as the preview shows it: the tree first and the files
//! of the directory itself below it, like in XTree.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::archive::Index;
use crate::model::{format_bytes, quick_match, EntryKind};
use crate::sys;

/// The cursor of the list only stops at the directory, so the disk is not read for long because
/// of it.
pub const SHORT_LIMIT: Duration = Duration::from_secs(1);
/// The user works with the tree.
pub const LONG_LIMIT: Duration = Duration::from_secs(20);
/// A larger tree opens with only its upper levels.
const MAX_OPENED: usize = 60;

pub struct File {
    pub name: OsString,
    pub size: u64,
    pub is_link: bool,
}

#[derive(Default)]
pub struct Folder {
    /// Empty for the root.
    pub name: OsString,
    parent: usize,
    /// Always after their parent.
    children: Vec<usize>,
    pub files: Vec<File>,
    /// Number and size of the files, after [`Tree::add_up`] with those deeper.
    pub count: u64,
    pub size: u64,
    /// It was not read to its end.
    pub unread: bool,
    /// The same with those deeper.
    pub partial: bool,
    /// Why nothing is shown in it.
    pub note: &'static str,
}

pub struct Tree {
    /// The first one is the root.
    folders: Vec<Folder>,
    /// The time was up before everything was read.
    pub unfinished: bool,
    pub in_archive: bool,
}

/// A visible line of the tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Row {
    pub folder: usize,
    /// The first one of the directories joined in the line; the last one is `folder`.
    pub first: usize,
    pub depth: u32,
    /// Which lines go on below: bit 0 to the next directory beside this one, bit 1 beside its
    /// parent and so on.
    pub lines: u64,
}

impl Row {
    pub const ROOT: Row = Row { folder: 0, first: 0, depth: 0, lines: 0 };
}

/// A line break in a name would look like another item.
pub fn printable(name: &OsStr) -> String {
    name.to_string_lossy().replace(char::is_control, "\u{fffd}")
}

fn is_dot_name(name: &OsStr) -> bool {
    name.to_string_lossy().starts_with('.')
}

impl Tree {
    fn new() -> Tree {
        Tree { folders: vec![Folder::default()], unfinished: false, in_archive: false }
    }

    fn add_folder(&mut self, parent: usize, name: OsString) -> usize {
        let index = self.folders.len();
        self.folders.push(Folder { name, parent, ..Folder::default() });
        self.folders[parent].children.push(index);
        index
    }

    fn add_file(&mut self, parent: usize, file: File) {
        let folder = &mut self.folders[parent];
        folder.count += 1;
        folder.size = folder.size.saturating_add(file.size);
        folder.files.push(file);
    }

    fn leave_unread(&mut self, folder: usize, note: &'static str) {
        self.folders[folder].unread = true;
        self.folders[folder].note = note;
    }

    /// Reads a directory of this computer. It goes level by level, so that when the time is up,
    /// the deepest directories are missing and not the last ones.
    pub fn read(root: &Path, show_hidden: bool, limit: Duration, cancel: &AtomicBool) -> Result<Tree, String> {
        let start = Instant::now();
        let is_over = || cancel.load(Ordering::Relaxed) || start.elapsed() > limit;
        let device = fs::metadata(root).map(|metadata| device_of(&metadata)).map_err(|error| error.to_string())?;
        let mut tree = Tree::new();
        let mut waiting = VecDeque::from([(0, root.to_path_buf())]);
        while let Some((folder, path)) = waiting.pop_front() {
            // The directory itself is read always, at least its beginning.
            if folder != 0 && is_over() {
                tree.leave_unread(folder, "");
                tree.unfinished = true;
                continue;
            }
            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) if folder == 0 => return Err(error.to_string()),
                Err(_) => {
                    tree.leave_unread(folder, "nelze přečíst");
                    continue;
                }
            };
            for (count, entry) in entries.enumerate() {
                if count % 256 == 255 && is_over() {
                    tree.leave_unread(folder, "");
                    tree.unfinished = true;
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
                    let child = tree.add_folder(folder, name);
                    let note = if sys::is_online_only(&metadata) {
                        "jen v cloudu"
                    } else if device_of(&metadata) != device {
                        "jiný disk"
                    } else {
                        waiting.push_back((child, path));
                        continue;
                    };
                    tree.leave_unread(child, note);
                } else if folder == 0 && metadata.is_symlink() && fs::metadata(&path).is_ok_and(|target| target.is_dir()) {
                    // Following links could go round in circles.
                    let child = tree.add_folder(folder, name);
                    tree.folders[child].note = "odkaz";
                } else {
                    let size = if metadata.is_file() { metadata.len() } else { 0 };
                    tree.add_file(folder, File { name, size, is_link: metadata.is_symlink() });
                }
            }
        }
        tree.add_up();
        Ok(tree)
    }

    /// Directory `inner` of an archive; directories may be known only from paths of files.
    pub fn of_archive(index: &Index, inner: &Path, show_hidden: bool) -> Tree {
        let mut tree = Tree::new();
        tree.in_archive = true;
        // By the parent and the name: whole paths of very deep directories would take much memory.
        let mut known: HashMap<(usize, OsString), usize> = HashMap::new();
        // The last one of the same name counts, as in the panel.
        let mut files: BTreeMap<(usize, OsString), (u64, bool)> = BTreeMap::new();
        for entry in &index.entries {
            let Ok(relative) = entry.path.strip_prefix(inner) else { continue };
            if !show_hidden && relative.iter().any(is_dot_name) {
                continue;
            }
            let mut folder = 0;
            let mut parts = relative.iter().peekable();
            while let Some(part) = parts.next() {
                if parts.peek().is_none() && entry.kind != EntryKind::Directory {
                    files.insert((folder, part.to_owned()), (entry.size, entry.kind == EntryKind::Symlink));
                } else {
                    folder = *known
                        .entry((folder, part.to_owned()))
                        .or_insert_with(|| tree.add_folder(folder, part.to_owned()));
                }
            }
        }
        for ((folder, name), (size, is_link)) in files {
            tree.add_file(folder, File { name, size, is_link });
        }
        tree.add_up();
        tree
    }

    fn add_up(&mut self) {
        let key = |name: &OsStr| crate::names::sort_key(&name.to_string_lossy());
        for index in (0..self.folders.len()).rev() {
            let folder = &mut self.folders[index];
            folder.partial |= folder.unread;
            folder.files.sort_by_cached_key(|file| key(&file.name));
            let Folder { parent, count, size, partial, .. } = *folder;
            if index > 0 {
                let parent = &mut self.folders[parent];
                parent.count += count;
                parent.size = parent.size.saturating_add(size);
                parent.partial |= partial;
            }
        }
        for index in 0..self.folders.len() {
            let mut children = std::mem::take(&mut self.folders[index].children);
            children.sort_by_cached_key(|child| key(&self.folders[*child].name));
            self.folders[index].children = children;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.folders.len() == 1 && self.folders[0].files.is_empty()
    }

    pub fn folder(&self, folder: usize) -> &Folder {
        &self.folders[folder]
    }

    /// Rows of an older tree may be drawn once more while they are being replaced.
    pub fn contains(&self, folder: usize) -> bool {
        folder < self.folders.len()
    }

    pub fn has_children(&self, folder: usize) -> bool {
        !self.folders[folder].children.is_empty()
    }

    pub fn status(&self) -> String {
        let root = &self.folders[0];
        let (start, end) = if root.partial { ("Nejméně", ", strom není celý") } else { ("Celkem", "") };
        let folders = self.folders.len() - 1;
        format!("{start} {} souborů, {folders} adresářů — {}{end}", root.count, format_bytes(root.size))
    }

    /// Size for the user; empty when it says nothing.
    pub fn size_text(&self, folder: usize) -> String {
        let folder = &self.folders[folder];
        match (folder.partial, folder.size) {
            (true, 0) => "?".to_owned(),
            (true, size) => format!("> {}", format_bytes(size)),
            (false, 0) if !folder.note.is_empty() => String::new(),
            (false, size) => format_bytes(size),
        }
    }

    /// Directories from the root to this one, without the root.
    fn way(&self, mut folder: usize) -> Vec<usize> {
        let mut way = Vec::new();
        while folder != 0 {
            way.push(folder);
            folder = self.folders[folder].parent;
        }
        way.reverse();
        way
    }

    /// Path relative to the root.
    pub fn path(&self, folder: usize) -> PathBuf {
        self.way(folder).into_iter().map(|folder| &self.folders[folder].name).collect()
    }

    fn child(&self, folder: usize, name: &OsStr) -> Option<usize> {
        self.folders[folder].children.iter().copied().find(|child| self.folders[*child].name == name)
    }

    /// The directory at a relative path, or the nearest one above it that exists.
    pub fn nearest(&self, path: &Path) -> usize {
        let mut folder = 0;
        for name in path {
            match self.child(folder, name) {
                Some(child) => folder = child,
                None => break,
            }
        }
        folder
    }

    /// The directory at a relative path, or the directory and the position of the file there.
    pub fn find(&self, path: &Path) -> Option<(usize, Option<usize>)> {
        let folder = self.nearest(path);
        if self.path(folder) == path {
            return Some((folder, None));
        }
        if Some(self.path(folder).as_path()) != path.parent() {
            return None;
        }
        let file = self.folders[folder].files.iter().position(|file| Some(file.name.as_os_str()) == path.file_name())?;
        Some((folder, Some(file)))
    }

    /// Directories that contain only one other are joined with it in one line. This is the last
    /// one of them.
    pub fn joined(&self, mut folder: usize) -> usize {
        while folder != 0 {
            match &self.folders[folder] {
                Folder { children, files, unread: false, .. } if children.len() == 1 && files.is_empty() => folder = children[0],
                _ => break,
            }
        }
        folder
    }

    /// Names in a line: of the directories above the last one, and of the last one.
    pub fn names(&self, row: &Row) -> (String, String) {
        let mut above = String::new();
        let mut folder = row.first;
        while folder != row.folder {
            above.push_str(&printable(&self.folders[folder].name));
            above.push('/');
            folder = self.folders[folder].children[0];
        }
        (above, printable(&self.folders[folder].name))
    }

    /// Visible lines below the given one.
    pub fn rows(&self, from: Row, expanded: &[bool]) -> Vec<Row> {
        let mut rows = Vec::new();
        // Not by recursion, an archive can have directories thousands of levels deep.
        let mut stack = vec![from];
        while let Some(row) = stack.pop() {
            if row != from {
                rows.push(row);
            }
            if !expanded[row.folder] {
                continue;
            }
            let children = &self.folders[row.folder].children;
            for (index, &first) in children.iter().enumerate().rev() {
                let goes_on = u64::from(index + 1 < children.len());
                let folder = self.joined(first);
                stack.push(Row { folder, first, depth: row.depth + 1, lines: row.lines << 1 | goes_on });
            }
        }
        rows
    }

    /// Directories of the typed name, in the order of the tree and also those that are now
    /// collapsed; the first one of each line. The number says which is the first one from the line of `start` on.
    pub fn search(&self, typed: &str, start: usize) -> (Vec<usize>, usize) {
        let is_match = quick_match(typed);
        let is_match = |folder: usize| is_match(&self.folders[folder].name.to_string_lossy().to_lowercase());
        let start = self.joined(start);
        let mut before = start != 0;
        let mut first = 0;
        let mut found = Vec::new();
        for row in self.rows(Row::ROOT, &vec![true; self.folders.len()]) {
            before &= row.folder != start;
            let mut folder = row.first;
            while folder != row.folder && !is_match(folder) {
                folder = self.folders[folder].children[0];
            }
            if is_match(folder) {
                found.push(folder);
                first += usize::from(before);
            }
        }
        // After the last one it goes on from the beginning.
        let first = if first < found.len() { first } else { 0 };
        (found, first)
    }

    /// Expands everything above the directory.
    pub fn reveal(&self, folder: usize, expanded: &mut [bool]) {
        for above in self.way(folder) {
            expanded[self.folders[above].parent] = true;
        }
    }

    /// A small tree is shown whole and a large one only to the level that is still easy to
    /// survey.
    pub fn open(&self) -> Vec<bool> {
        let mut expanded = vec![false; self.folders.len()];
        let mut level = vec![0];
        let mut shown = 1;
        while !level.is_empty() {
            let next: Vec<usize> =
                level.iter().flat_map(|folder| &self.folders[*folder].children).map(|child| self.joined(*child)).collect();
            shown += next.len();
            if level != [0] && shown > MAX_OPENED {
                break;
            }
            for folder in level {
                expanded[folder] = true;
            }
            level = next;
        }
        expanded
    }

    /// The same directories expanded as in an older tree of the same place.
    pub fn open_like(&self, old: &Tree, old_expanded: &[bool]) -> Vec<bool> {
        let mut expanded = self.open();
        let mut stack = vec![(0, 0)];
        while let Some((folder, old_folder)) = stack.pop() {
            if old.has_children(old_folder) {
                expanded[folder] = old_expanded[old_folder];
            }
            let known: HashMap<&OsStr, usize> =
                old.folders[old_folder].children.iter().map(|child| (old.folders[*child].name.as_os_str(), *child)).collect();
            for &child in &self.folders[folder].children {
                if let Some(old_child) = known.get(self.folders[child].name.as_os_str()) {
                    stack.push((child, *old_child));
                }
            }
        }
        expanded
    }

    /// Position of a file that was selected in an older tree of the same place. When the file is
    /// gone, it is the one that took its position, but never one of another directory.
    pub fn file_again(&self, folder: usize, old: &Tree, old_folder: usize, position: usize) -> Option<usize> {
        let old_file = old.folders[old_folder].files.get(position)?;
        if self.path(folder) != old.path(old_folder) {
            return None;
        }
        let files = &self.folders[folder].files;
        files.iter().position(|file| file.name == old_file.name).or_else(|| Some(position.min(files.len().checked_sub(1)?)))
    }

    /// Expands or collapses the directory with everything in it.
    pub fn set_all(&self, folder: usize, expanded: &mut [bool], expand: bool) {
        let mut stack = vec![folder];
        while let Some(folder) = stack.pop() {
            expanded[folder] = expand;
            stack.extend(&self.folders[folder].children);
        }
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

    fn read(path: &Path, limit: Duration) -> Tree {
        Tree::read(path, false, limit, &AtomicBool::new(false)).unwrap()
    }

    /// Lines drawn with characters, with sizes, and the files of the root.
    fn drawing(tree: &Tree, expanded: &[bool]) -> String {
        let mut text = String::new();
        for row in tree.rows(Row::ROOT, expanded) {
            for level in (1..row.depth).rev() {
                text.push_str(if row.lines >> level & 1 == 1 { "│ " } else { "  " });
            }
            let (above, name) = tree.names(&row);
            let branch = if row.lines & 1 == 1 { "├" } else { "└" };
            let closed = if tree.has_children(row.folder) && !expanded[row.folder] { "+" } else { "" };
            text.push_str(&format!("{branch} {above}{name}{closed} {}\n", tree.size_text(row.folder)));
        }
        for file in &tree.folder(0).files {
            text.push_str(&format!("{} {}\n", file.name.to_string_lossy(), file.size));
        }
        text
    }

    fn opened(tree: &Tree) -> String {
        drawing(tree, &tree.open())
    }

    const EXPECTED: &str = "├ A 100 B
├ b 23 B
│ └ deep/er 3 B
└ c 0 B
z.txt 1
";

    #[test]
    fn tree_with_joined_directories() {
        let dir = sample();
        let tree = read(dir.path(), Duration::MAX);
        assert_eq!(opened(&tree), EXPECTED);
        assert_eq!(tree.status(), "Celkem 4 souborů, 5 adresářů — 124 B");
        assert_eq!(tree.path(tree.nearest(Path::new("b/deep/er"))), Path::new("b/deep/er"));
        assert_eq!(tree.path(tree.nearest(Path::new("b/gone/er"))), Path::new("b"));
        let folder = tree.nearest(Path::new("b"));
        assert_eq!(tree.find(Path::new("b")), Some((folder, None)));
        assert_eq!(tree.find(Path::new("b/d.txt")), Some((folder, Some(0))));
        assert_eq!(tree.find(Path::new("b/gone")), None);
        assert_eq!(tree.find(Path::new("b/gone/d.txt")), None);
        let all = Tree::read(dir.path(), true, Duration::MAX, &AtomicBool::new(false)).unwrap();
        assert!(opened(&all).contains(".hidden"));
        assert!(Tree::read(&dir.path().join("missing"), false, SHORT_LIMIT, &AtomicBool::new(false)).is_err());
        assert!(read(&dir.path().join("c"), Duration::MAX).is_empty());
    }

    #[test]
    fn unfinished_tree_says_so() {
        let dir = sample();
        let tree = read(dir.path(), Duration::ZERO);
        // The directory itself is complete.
        assert_eq!(opened(&tree), "├ A ?\n├ b ?\n└ c ?\nz.txt 1\n");
        assert!(tree.unfinished);
        assert_eq!(tree.status(), "Nejméně 1 souborů, 3 adresářů — 1 B, strom není celý");
    }

    #[test]
    fn searching_by_name() {
        let dir = sample();
        fs::create_dir_all(dir.path().join("c/Dee")).unwrap();
        fs::write(dir.path().join("c/file"), "").unwrap();
        let tree = read(dir.path(), Duration::MAX);
        let at = |path: &str| tree.nearest(Path::new(path));
        // Also in the middle of a line.
        assert_eq!(tree.search("dee", 0), (vec![at("b/deep"), at("c/Dee")], 0));
        assert_eq!(tree.search("DEEP", 0), (vec![at("b/deep")], 0));
        assert_eq!(tree.search("er", 0), (vec![at("b/deep/er")], 0));
        assert_eq!(tree.search("?e", 0).0.len(), 2);
        assert_eq!(tree.search("file", 0), (vec![], 0));
        // From where the user is, and then from the beginning.
        assert_eq!(tree.search("dee", at("b/deep")).1, 0);
        assert_eq!(tree.search("dee", at("c")).1, 1);
        assert_eq!(tree.search("a", at("c")), (vec![at("A")], 0));

        let mut expanded = vec![false; expanded_len(&tree)];
        tree.reveal(at("b/deep/er"), &mut expanded);
        assert_eq!(drawing(&tree, &expanded), "├ A 100 B\n├ b 23 B\n│ └ deep/er 3 B\n└ c+ 0 B\nz.txt 1\n");
    }

    fn expanded_len(tree: &Tree) -> usize {
        tree.open().len()
    }

    #[test]
    fn expanding_and_collapsing() {
        let dir = sample();
        let tree = read(dir.path(), Duration::MAX);
        let mut expanded = tree.open();
        tree.set_all(0, &mut expanded, false);
        assert_eq!(drawing(&tree, &expanded), "z.txt 1\n");
        expanded[0] = true;
        assert!(drawing(&tree, &expanded).contains("├ b+ 23 B\n└ c"));
        // It stays so in the tree read again, also with something new.
        fs::create_dir(dir.path().join("b/new")).unwrap();
        fs::create_dir(dir.path().join("a2")).unwrap();
        let again = read(dir.path(), Duration::MAX);
        let mut expanded = again.open_like(&tree, &expanded);
        assert!(drawing(&again, &expanded).contains("├ a2 0 B\n├ b+ 23 B\n└ c"));
        again.set_all(0, &mut expanded, true);
        assert!(drawing(&again, &expanded).contains("│ ├ deep/er 3 B\n│ └ new 0 B\n"));
    }

    #[test]
    fn selected_file_is_found_by_name() {
        let dir = sample();
        let file = |name: &str| dir.path().join("b").join(name);
        fs::write(file("f.txt"), "").unwrap();
        let old = read(dir.path(), Duration::MAX);
        let old_folder = old.nearest(Path::new("b"));
        // The files are d.txt and f.txt.
        let again = |position| {
            let tree = read(dir.path(), Duration::MAX);
            let folder = tree.nearest(Path::new("b"));
            let found = tree.file_again(folder, &old, old_folder, position)?;
            Some(tree.folder(folder).files[found].name.to_string_lossy().into_owned())
        };
        fs::write(file("a.txt"), "").unwrap();
        assert_eq!(again(0).as_deref(), Some("d.txt"));
        assert_eq!(again(1).as_deref(), Some("f.txt"));
        fs::remove_file(file("a.txt")).unwrap();
        fs::remove_file(file("d.txt")).unwrap();
        assert_eq!(again(0).as_deref(), Some("f.txt"));
        fs::remove_file(file("f.txt")).unwrap();
        assert_eq!(again(0), None);
        // The nearest directory left has other files.
        fs::remove_dir_all(dir.path().join("b")).unwrap();
        assert_eq!(again(0), None);
    }

    #[test]
    fn large_tree_opens_with_upper_levels() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..100 {
            fs::create_dir_all(dir.path().join(format!("{}/{index}/x", index % 10))).unwrap();
        }
        let tree = read(dir.path(), Duration::MAX);
        assert_eq!(tree.rows(Row::ROOT, &tree.open()).len(), 10);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        let dir = sample();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("circle")).unwrap();
        let tree = read(dir.path(), Duration::MAX);
        let link = tree.nearest(Path::new("circle"));
        assert_eq!(tree.folder(link).note, "odkaz");
        assert!(!tree.has_children(link));
        assert_eq!(tree.size_text(link), "");
    }

    #[test]
    fn tree_of_an_archive() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.tar");
        // Directories have no entries of their own, `z.txt` is there twice.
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
        assert_eq!(opened(&tree), "├ A 100 B\n└ b 23 B\n  └ deep/er 3 B\nz.txt 1\n");
        assert_eq!(tree.status(), "Celkem 4 souborů, 4 adresářů — 124 B");

        // Every other directory has a file, so they are not joined.
        let deep: Vec<String> = (1..1500).map(|depth| format!("{}f", "d/e/".repeat(depth))).collect();
        let members: Vec<_> = deep.iter().map(|path| (path.as_str(), REGULAR, "x")).collect();
        let archive = dir.path().join("deep.tar");
        raw_archive(&archive, &members);
        let tree = Tree::of_archive(&crate::archive::index(&archive).unwrap(), Path::new(""), false);
        let mut expanded = tree.open();
        tree.set_all(0, &mut expanded, true);
        let rows = tree.rows(Row::ROOT, &expanded);
        assert_eq!(rows.len(), 1499);
        assert_eq!(tree.names(&rows[1000]), ("d/".to_owned(), "e".to_owned()));
        assert_eq!(rows[1498].depth, 1499);
    }

    #[cfg(windows)]
    #[test]
    fn directories_in_the_cloud_are_not_read() {
        let dir = sample();
        sys::test_set_offline(&dir.path().join("b"));
        let tree = read(dir.path(), Duration::MAX);
        let cloud = tree.nearest(Path::new("b/deep"));
        assert_eq!(tree.path(cloud), Path::new("b"));
        assert_eq!(tree.folder(cloud).note, "jen v cloudu");
    }
}
