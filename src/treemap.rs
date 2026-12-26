//! Size map: a directory tree with the size of every part, and its layout into rectangles
//! whose area corresponds to the size (squarified treemap). Drawing is in `treemap_ui.rs`.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::archive::ArchEntry;
use crate::model::{extension_of, EntryKind};

/// More children than this cannot be told apart in a panel; the smallest are joined.
const MAX_CHILDREN: usize = 400;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Category {
    Video,
    Image,
    Audio,
    Archive,
    Document,
    Code,
    Program,
    Other,
}

impl Category {
    pub const COUNT: usize = 8;
    pub const ALL: [Category; Self::COUNT] = [
        Category::Video,
        Category::Image,
        Category::Audio,
        Category::Archive,
        Category::Document,
        Category::Code,
        Category::Program,
        Category::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::Video => "Video",
            Category::Image => "Obrázky",
            Category::Audio => "Hudba",
            Category::Archive => "Archivy",
            Category::Document => "Dokumenty",
            Category::Code => "Texty a kód",
            Category::Program => "Programy",
            Category::Other => "Ostatní",
        }
    }

    pub fn of(name: &OsStr, size: u64) -> Category {
        let name = name.to_string_lossy().to_lowercase();
        match extension_of(&name) {
            // TypeScript; a video stream is larger.
            "ts" if size < 1024 * 1024 => Category::Code,
            "mkv" | "mp4" | "avi" | "mov" | "webm" | "wmv" | "mpg" | "mpeg" | "m4v" | "ts" | "m2ts" | "vob" | "flv" | "3gp" => {
                Category::Video
            }
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "avif" | "tif" | "tiff" | "bmp" | "svg" | "raw" | "cr2"
            | "cr3" | "nef" | "arw" | "dng" | "orf" | "rw2" | "psd" | "xcf" | "kra" | "ico" => Category::Image,
            "mp3" | "flac" | "ogg" | "opus" | "wav" | "m4a" | "aac" | "wma" | "aiff" | "mid" => Category::Audio,
            "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "xz" | "txz" | "zst" | "tzst" | "bz2" | "tbz2" | "lz4" | "lzma" | "cab"
            | "iso" | "img" | "deb" | "rpm" | "apk" | "jar" | "qcow2" | "vdi" | "vmdk" | "vhd" | "vhdx" | "snap" | "flatpak" => {
                Category::Archive
            }
            "pdf" | "doc" | "docx" | "odt" | "rtf" | "xls" | "xlsx" | "ods" | "ppt" | "pptx" | "odp" | "epub" | "mobi" | "djvu"
            | "ps" => Category::Document,
            "txt" | "md" | "log" | "csv" | "json" | "xml" | "yaml" | "yml" | "toml" | "ini" | "conf" | "html" | "htm" | "css" | "js"
            | "mjs" | "tsx" | "jsx" | "rs" | "c" | "h" | "cpp" | "hpp" | "cc" | "cs" | "java" | "kt" | "py" | "rb" | "go" | "php"
            | "sh" | "sql" | "tex" | "lua" | "pl" | "swift" => Category::Code,
            "exe" | "dll" | "msi" | "so" | "bin" | "o" | "a" | "lib" | "rlib" | "appimage" | "pyc" | "class" | "wasm" | "sys" => {
                Category::Program
            }
            // "libfoo.so.1.2"
            _ if name.contains(".so.") => Category::Program,
            _ => Category::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NodeKind {
    Directory,
    File(Category),
    /// Small items of one directory joined together.
    Rest,
}

#[derive(Clone, Debug)]
pub struct Node {
    pub name: OsString,
    pub kind: NodeKind,
    pub size: u64,
    /// Files inside, 1 for a file.
    pub files: u64,
    /// The largest first.
    pub children: Vec<Node>,
    /// Sizes by category; only for directories and joined items.
    categories: Option<Box<[u64; Category::COUNT]>>,
}

impl Node {
    pub fn directory(name: OsString) -> Node {
        Node {
            name,
            kind: NodeKind::Directory,
            size: 0,
            files: 0,
            children: Vec::new(),
            categories: Some(Box::default()),
        }
    }

    pub fn file(name: OsString, size: u64) -> Node {
        Node {
            kind: NodeKind::File(Category::of(&name, size)),
            name,
            size,
            files: 1,
            children: Vec::new(),
            categories: None,
        }
    }

    pub fn categories(&self) -> [u64; Category::COUNT] {
        match (&self.categories, self.kind) {
            (Some(categories), _) => **categories,
            (None, NodeKind::File(category)) => {
                let mut categories = [0; Category::COUNT];
                categories[category as usize] = self.size;
                categories
            }
            _ => [0; Category::COUNT],
        }
    }

    fn count(&mut self, child: &Node) {
        self.size = self.size.saturating_add(child.size);
        self.files += child.files;
        let sizes = child.categories();
        let own = self.categories.get_or_insert_default();
        for (own, size) in own.iter_mut().zip(sizes) {
            *own = own.saturating_add(size);
        }
    }

    /// Adds one child to a directory whose children are already ordered.
    pub fn insert(&mut self, child: Node) {
        self.count(&child);
        let position = self.children.partition_point(|other| other.size >= child.size);
        self.children.insert(position, child);
        self.join_small();
    }

    fn set_children(&mut self, mut children: Vec<Node>) {
        for child in &children {
            self.count(child);
        }
        children.sort_by(|left, right| right.size.cmp(&left.size).then_with(|| left.name.cmp(&right.name)));
        self.children = children;
        self.join_small();
    }

    fn join_small(&mut self) {
        if self.children.len() <= MAX_CHILDREN {
            return;
        }
        let mut rest = Node {
            name: OsString::new(),
            kind: NodeKind::Rest,
            size: 0,
            files: 0,
            children: Vec::new(),
            categories: Some(Box::default()),
        };
        // An earlier joined item is always among the joined ones again.
        let previous = self.children.iter().position(|child| child.kind == NodeKind::Rest);
        if let Some(previous) = previous.map(|index| self.children.remove(index)) {
            rest.count(&previous);
        }
        for child in self.children.drain(MAX_CHILDREN - 1..) {
            rest.count(&child);
        }
        let position = self.children.partition_point(|other| other.size >= rest.size);
        self.children.insert(position, rest);
    }

    /// The directory at a relative path.
    pub fn find(&self, relative: &Path) -> Option<&Node> {
        let mut node = self;
        for part in relative {
            node = node
                .children
                .iter()
                .find(|child| child.kind == NodeKind::Directory && child.name == part)?;
        }
        Some(node)
    }
}

/// One entry reported by a listing function.
pub struct Listed {
    pub name: OsString,
    pub kind: EntryKind,
    pub size: u64,
}

/// Lists a directory; the size is used for regular files only and links are not followed.
pub type List<'a> = dyn FnMut(&Path) -> Result<Vec<Listed>, String> + 'a;

/// What a running scan has read so far.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Counts {
    pub files: u64,
    pub bytes: u64,
    /// Unreadable directories.
    pub errors: u64,
}

pub struct Scanner<'a> {
    pub list: &'a mut List<'a>,
    pub cancel: &'a AtomicBool,
    pub counts: Counts,
    /// Called for every directory.
    pub progress: &'a mut dyn FnMut(Counts),
}

impl Scanner<'_> {
    /// Reads the tree under `dir`, handing over every direct child when it is complete, so
    /// the map can be drawn while the rest is being read. Files come first.
    pub fn run(&mut self, dir: &Path, found: &mut dyn FnMut(Node) -> bool) -> Result<(), String> {
        let mut entries = (self.list)(dir)?;
        entries.sort_by_key(|entry| entry.kind == EntryKind::Directory);
        for entry in entries {
            if self.cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(node) = self.read(dir, entry) {
                if !found(node) {
                    break;
                }
            }
        }
        Ok(())
    }

    fn read(&mut self, parent: &Path, entry: Listed) -> Option<Node> {
        match entry.kind {
            EntryKind::File => {
                self.counts.files += 1;
                self.counts.bytes = self.counts.bytes.saturating_add(entry.size);
                Some(Node::file(entry.name, entry.size))
            }
            EntryKind::Directory => {
                let path = parent.join(&entry.name);
                let mut node = Node::directory(entry.name);
                (self.progress)(self.counts);
                if self.cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let children = match (self.list)(&path) {
                    Ok(entries) => entries.into_iter().filter_map(|entry| self.read(&path, entry)).collect(),
                    Err(_) => {
                        self.counts.errors += 1;
                        Vec::new()
                    }
                };
                node.set_children(children);
                Some(node)
            }
            _ => None,
        }
    }
}

/// Listing of local directories. Directories of virtual filesystems such as /proc are left
/// out: their files report sizes that take no space (/proc/kcore has terabytes).
pub fn list_local(dir: &Path) -> Result<Vec<Listed>, String> {
    let mut listed = Vec::new();
    #[cfg(unix)]
    let device = {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(dir).map_err(|error| error.to_string())?.dev()
    };
    for entry in fs::read_dir(dir).map_err(|error| error.to_string())?.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let kind = if metadata.is_dir() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.dev() != device && crate::sys::disk_space(&entry.path()).is_some_and(|space| space.total == 0) {
                    continue;
                }
            }
            EntryKind::Directory
        } else if metadata.is_file() {
            EntryKind::File
        } else {
            continue;
        };
        listed.push(Listed {
            name: entry.file_name(),
            kind,
            size: metadata.len(),
        });
    }
    Ok(listed)
}

/// All directories of an archive, sorted out in one pass. The same as `archive::Index::children`,
/// which goes through the whole archive for a single directory.
pub struct ArchiveTree(HashMap<PathBuf, BTreeMap<OsString, (EntryKind, u64)>>);

impl ArchiveTree {
    pub fn new(entries: &[ArchEntry]) -> ArchiveTree {
        let mut tree = ArchiveTree(HashMap::from([(PathBuf::new(), BTreeMap::new())]));
        for entry in entries {
            if entry.kind == EntryKind::Directory {
                tree.add_directory(&entry.path);
            }
            if let (Some(parent), Some(name)) = (entry.path.parent(), entry.path.file_name()) {
                tree.add_directory(parent);
                tree.0.entry(parent.to_owned()).or_default().insert(name.to_owned(), (entry.kind, entry.size));
            }
        }
        tree
    }

    /// Some directories are only a part of the path of what is in them.
    fn add_directory(&mut self, path: &Path) {
        // What is above a known directory is known as well.
        let new: Vec<_> = path.ancestors().take_while(|dir| !self.0.contains_key(*dir)).collect();
        for dir in new.into_iter().rev() {
            if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
                self.0.entry(parent.to_owned()).or_default().entry(name.to_owned()).or_insert((EntryKind::Directory, 0));
            }
            self.0.insert(dir.to_owned(), BTreeMap::new());
        }
    }

    pub fn list(&self, dir: &Path) -> Result<Vec<Listed>, String> {
        let children = self.0.get(dir).ok_or("složka v archivu neexistuje")?;
        Ok(children.iter().map(|(name, &(kind, size))| Listed { name: name.clone(), kind, size }).collect())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.width && y < self.y + self.height
    }

    fn inset(&self, border: f32, top: f32) -> Rect {
        Rect {
            x: self.x + border,
            y: self.y + top,
            width: (self.width - 2.0 * border).max(0.0),
            height: (self.height - top - border).max(0.0),
        }
    }
}

/// A drawn rectangle. Cells are ordered so that a parent precedes everything inside it.
#[derive(Clone, Debug)]
pub struct Cell {
    pub rect: Rect,
    /// Index of the directory's cell, `None` for direct children of the shown directory.
    pub parent: Option<usize>,
    pub name: OsString,
    pub kind: NodeKind,
    pub size: u64,
    pub files: u64,
    pub depth: u32,
    /// Height of the strip with the directory name, 0 when there is no space for it.
    pub header: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    /// Cells with a shorter side are not drawn, nor divided.
    pub min_side: f32,
    pub border: f32,
    pub header: f32,
    /// Smallest size of a directory that gets a header.
    pub header_min_width: f32,
    pub header_min_height: f32,
}

pub fn layout(root: &Node, area: Rect, metrics: &Metrics) -> Vec<Cell> {
    let mut cells = Vec::new();
    divide(root, area, None, 0, metrics, &mut cells);
    cells
}

fn divide(node: &Node, area: Rect, parent: Option<usize>, depth: u32, metrics: &Metrics, cells: &mut Vec<Cell>) {
    let sizes: Vec<u64> = node.children.iter().map(|child| child.size).take_while(|size| *size > 0).collect();
    for (child, rect) in node.children.iter().zip(squarify(&sizes, area)) {
        if rect.width < metrics.min_side || rect.height < metrics.min_side {
            continue;
        }
        let is_dir = child.kind == NodeKind::Directory;
        let header = if is_dir && rect.width >= metrics.header_min_width && rect.height >= metrics.header_min_height {
            metrics.header
        } else {
            0.0
        };
        let index = cells.len();
        cells.push(Cell {
            rect,
            parent,
            name: child.name.clone(),
            kind: child.kind,
            size: child.size,
            files: child.files,
            depth,
            header,
        });
        if is_dir {
            let inside = rect.inset(metrics.border, header.max(metrics.border));
            divide(child, inside, Some(index), depth + 1, metrics, cells);
        }
    }
}

/// Divides `area` among descending sizes into rectangles as close to squares as possible
/// (Bruls, Huizing, van Wijk: Squarified Treemaps).
fn squarify(sizes: &[u64], area: Rect) -> Vec<Rect> {
    let total: f64 = sizes.iter().map(|size| *size as f64).sum();
    let mut rects = Vec::with_capacity(sizes.len());
    if total <= 0.0 {
        return rects;
    }
    let (mut x, mut y, mut width, mut height) = (area.x as f64, area.y as f64, area.width as f64, area.height as f64);
    let scale = width * height / total;
    let mut start = 0;
    while start < sizes.len() {
        let side = width.min(height);
        if side <= 0.0 {
            rects.resize(sizes.len(), Rect::default());
            break;
        }
        // The row grows while the worst aspect ratio in it improves.
        let largest = sizes[start] as f64 * scale;
        let mut sum = 0.0;
        let mut worst = f64::INFINITY;
        let mut end = start;
        while end < sizes.len() {
            let size = sizes[end] as f64 * scale;
            let new_sum = sum + size;
            let square = new_sum * new_sum;
            let ratio = (side * side * largest / square).max(square / (side * side * size));
            if ratio > worst {
                break;
            }
            worst = ratio;
            sum = new_sum;
            end += 1;
        }
        let thickness = sum / side;
        let mut offset = 0.0;
        for size in &sizes[start..end] {
            let length = *size as f64 * scale / thickness;
            let rect = if width >= height {
                (x, y + offset, thickness, length)
            } else {
                (x + offset, y, length, thickness)
            };
            rects.push(Rect {
                x: rect.0 as f32,
                y: rect.1 as f32,
                width: rect.2 as f32,
                height: rect.3 as f32,
            });
            offset += length;
        }
        if width >= height {
            x += thickness;
            width -= thickness;
        } else {
            y += thickness;
            height -= thickness;
        }
        start = end;
    }
    rects
}

/// The innermost cell at a point.
pub fn cell_at(cells: &[Cell], x: f32, y: f32) -> Option<usize> {
    cells.iter().rposition(|cell| cell.rect.contains(x, y))
}

/// Path relative to the shown directory; `None` for joined small items.
pub fn cell_path(cells: &[Cell], index: usize) -> Option<PathBuf> {
    if cells.get(index)?.kind == NodeKind::Rest {
        return None;
    }
    let mut names = Vec::new();
    let mut current = Some(index);
    while let Some(index) = current {
        names.push(&cells[index].name);
        current = cells[index].parent;
    }
    Some(names.into_iter().rev().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive;

    const METRICS: Metrics = Metrics {
        min_side: 3.0,
        border: 2.0,
        header: 16.0,
        header_min_width: 40.0,
        header_min_height: 34.0,
    };

    #[test]
    fn archive_tree_is_the_same_as_its_directories() {
        let entry = |(path, kind, size): &(&str, EntryKind, u64)| ArchEntry {
            path: path.into(),
            kind: *kind,
            size: *size,
            modified: None,
            mode: 0,
            owner: String::new(),
            group: String::new(),
            link_target: None,
            encrypted: false,
            unsafe_path: false,
        };
        use EntryKind::{Directory, File, Symlink};
        let entries: Vec<_> = [
            ("a/b/c/deep.txt", File, 1),
            ("a/b", Directory, 0),
            ("a/twice", File, 2),
            ("a/twice", File, 3),
            ("empty", Directory, 0),
            ("top.txt", File, 4),
            ("link", Symlink, 0),
            // Odd archives have a file and a directory of the same name.
            ("file", File, 5),
            ("file/inside", File, 6),
            ("directory/inside", File, 7),
            ("directory", File, 8),
        ]
        .iter()
        .map(entry)
        .collect();
        let tree = ArchiveTree::new(&entries);
        let index = archive::Index { entries, format: String::new(), write_format: None };
        let paths = ["", "a", "a/b", "a/b/c", "a/b/c/deep.txt", "a/twice", "empty", "top.txt", "link", "file", "directory", "nothing", "a/nothing"];
        for path in paths.map(Path::new) {
            let expected = index.children(path).map(|children| {
                children.into_iter().map(|entry| (entry.path.file_name().unwrap().to_owned(), entry.kind, entry.size)).collect::<Vec<_>>()
            });
            let found = tree.list(path).ok().map(|all| all.into_iter().map(|one| (one.name, one.kind, one.size)).collect::<Vec<_>>());
            assert_eq!(found, expected, "{path:?}");
        }
    }

    fn area(width: f32, height: f32) -> Rect {
        Rect { x: 0.0, y: 0.0, width, height }
    }

    fn scan(dir: &Path) -> (Node, Counts) {
        let mut root = Node::directory(OsString::new());
        let cancel = AtomicBool::new(false);
        let mut scanner = Scanner {
            list: &mut list_local,
            cancel: &cancel,
            counts: Counts::default(),
            progress: &mut |_| {},
        };
        scanner
            .run(dir, &mut |node| {
                root.insert(node);
                true
            })
            .unwrap();
        let counts = scanner.counts;
        (root, counts)
    }

    #[test]
    fn areas_match_sizes_and_do_not_overlap() {
        let sizes = [600u64, 600, 400, 300, 200, 200, 100, 1];
        for (width, height) in [(600.0, 400.0), (90.0, 700.0), (1000.0, 20.0)] {
            let rects = squarify(&sizes, area(width, height));
            assert_eq!(rects.len(), sizes.len());
            let total: u64 = sizes.iter().sum();
            for (rect, size) in rects.iter().zip(sizes) {
                let expected = width * height * size as f32 / total as f32;
                assert!((rect.width * rect.height - expected).abs() < expected * 0.01 + 0.5, "{rect:?} {expected}");
                assert!(rect.x >= -0.01 && rect.y >= -0.01);
                assert!(rect.x + rect.width <= width + 0.1 && rect.y + rect.height <= height + 0.1, "{rect:?}");
            }
            for (index, a) in rects.iter().enumerate() {
                for b in &rects[index + 1..] {
                    let x = (a.x + a.width).min(b.x + b.width) - a.x.max(b.x);
                    let y = (a.y + a.height).min(b.y + b.height) - a.y.max(b.y);
                    assert!(x < 0.01 || y < 0.01, "{a:?} {b:?}");
                }
            }
        }
        // The example of the paper: the first two are above each other, 3 : 2.
        let rects = squarify(&[6, 6, 4, 3, 2, 2, 1], area(6.0, 4.0));
        assert_eq!((rects[0].width, rects[0].height), (3.0, 2.0));
        assert_eq!((rects[1].x, rects[1].y), (0.0, 2.0));
        assert!(squarify(&[], area(5.0, 5.0)).is_empty());
        assert_eq!(squarify(&[5, 5], area(0.0, 5.0)).len(), 2);
        assert!(squarify(&[u64::MAX, u64::MAX, 1], area(50.0, 5.0)).iter().all(|rect| rect.width.is_finite()));
    }

    #[test]
    fn scans_a_tree_and_finds_cells() {
        let temp = tempfile::tempdir().unwrap();
        let write = |name: &str, size: usize| {
            let path = temp.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![0; size]).unwrap();
        };
        write("video.mkv", 5000);
        write("fotky/léto/a.jpg", 3000);
        write("fotky/b.jpg", 1000);
        write(".skryté/x.txt", 500);
        write("nula", 0);
        portable_link(temp.path());

        let (root, counts) = scan(temp.path());
        assert_eq!(counts, Counts { files: 5, bytes: 9500, errors: 0 });
        assert_eq!((root.size, root.files), (9500, 5));
        assert_eq!(root.size, crate::ops::measure(temp.path(), &AtomicBool::new(false)).bytes);
        assert_eq!(root.categories()[Category::Image as usize], 4000);
        assert_eq!(root.children[0].name, "video.mkv");
        assert_eq!(root.find(Path::new("fotky/léto")).unwrap().size, 3000);
        assert!(root.find(Path::new("video.mkv")).is_none());

        let cells = layout(&root, area(400.0, 300.0), &METRICS);
        let photo = cells.iter().position(|cell| cell.name == "a.jpg").unwrap();
        assert_eq!(cell_path(&cells, photo).unwrap(), Path::new("fotky/léto/a.jpg"));
        let rect = cells[photo].rect;
        assert_eq!(cell_at(&cells, rect.x + rect.width / 2.0, rect.y + rect.height / 2.0), Some(photo));
        // The strip with the name belongs to the directory itself.
        let folder = cells.iter().position(|cell| cell.name == "fotky").unwrap();
        assert!(cells[folder].header > 0.0);
        assert_eq!(cell_at(&cells, cells[folder].rect.x + 5.0, cells[folder].rect.y + 5.0), Some(folder));
        assert_eq!(cell_at(&cells, 500.0, 5.0), None);
        assert!(!cells.iter().any(|cell| cell.name == "nula"));
        for cell in &cells {
            if let Some(parent) = cell.parent {
                let outer = cells[parent].rect;
                assert!(cell.rect.x >= outer.x && cell.rect.y >= outer.y + cells[parent].header);
                assert!(cell.rect.x + cell.rect.width <= outer.x + outer.width + 0.01);
                assert!(cell.rect.y + cell.rect.height <= outer.y + outer.height + 0.01);
            }
        }
    }

    /// A link to the parent directory must not be followed.
    fn portable_link(dir: &Path) {
        crate::portable::test_symlink("..", dir.join("odkaz"));
    }

    #[test]
    fn small_items_are_joined() {
        let mut root = Node::directory(OsString::new());
        for size in 0..1000u64 {
            root.insert(Node::file(format!("{size}.jpg").into(), size));
        }
        assert_eq!(root.children.len(), MAX_CHILDREN);
        assert_eq!((root.size, root.files), (999 * 500, 1000));
        let rest: Vec<_> = root.children.iter().filter(|child| child.kind == NodeKind::Rest).collect();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].files, 1000 - MAX_CHILDREN as u64 + 1);
        assert_eq!(root.children.iter().map(|child| child.size).sum::<u64>(), root.size);
        assert_eq!(root.categories()[Category::Image as usize], root.size);
        let cells = layout(&root, area(800.0, 600.0), &METRICS);
        let joined = cells.iter().position(|cell| cell.kind == NodeKind::Rest).unwrap();
        assert_eq!(cell_path(&cells, joined), None);
    }

    #[test]
    fn stops_when_cancelled_and_counts_errors() {
        let cancel = AtomicBool::new(false);
        let mut list = |dir: &Path| {
            if dir.ends_with("tajné") {
                return Err("přístup odepřen".to_owned());
            }
            let kind = if dir == Path::new("/") { EntryKind::Directory } else { EntryKind::File };
            Ok(["a", "tajné", "z"].map(|name| Listed { name: name.into(), kind, size: 10 }).into())
        };
        let mut scanner = Scanner {
            list: &mut list,
            cancel: &cancel,
            counts: Counts::default(),
            progress: &mut |_| {},
        };
        let mut found = Vec::new();
        scanner
            .run(Path::new("/"), &mut |node| {
                found.push(node.size);
                if found.len() == 2 {
                    cancel.store(true, Ordering::Relaxed);
                }
                true
            })
            .unwrap();
        assert_eq!(found, [30, 0]);
        assert_eq!(scanner.counts.errors, 1);
    }
}
