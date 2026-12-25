//! Size maps for the Android application: a scan fills a map in the background and the
//! application asks for its layout as often as it wants to draw (see `treemap.rs`).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::archive;
use crate::drive::{self, ItemKind, Place};
use crate::model::EntryKind;
use crate::treemap::{self, Counts, Listed, Metrics, Node, NodeKind, Rect, Scanner};

struct Content {
    tree: Node,
    counts: Counts,
    /// The error of the scanned directory itself, or empty; `None` while the scan runs.
    result: Option<String>,
}

struct Map {
    cancel: AtomicBool,
    content: Mutex<Content>,
}

/// The maps of all windows by the numbers the application gave them.
static MAPS: Mutex<BTreeMap<String, Arc<Map>>> = Mutex::new(BTreeMap::new());

/// A panic in one scan must not disable the maps for good.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn map(id: &str) -> Option<Arc<Map>> {
    lock(&MAPS).get(id).cloned()
}

/// Prepares an empty map. Quick, so that [`close`] cannot come before it.
pub fn open(id: &str) {
    let content = Content { tree: Node::directory(OsString::new()), counts: Counts::default(), result: None };
    lock(&MAPS).insert(id.to_owned(), Arc::new(Map { cancel: AtomicBool::new(false), content: Mutex::new(content) }));
}

/// Forgets a map and stops its scan.
pub fn close(id: &str) {
    if let Some(map) = lock(&MAPS).remove(id) {
        map.cancel.store(true, Ordering::Relaxed);
    }
}

/// Reads the sizes under `path` into the map; returns when everything is read.
pub fn scan(id: &str, path: &Path) {
    let Some(map) = map(id) else { return };
    let result = fill(&map, path);
    lock(&map.content).result = Some(result.err().unwrap_or_default());
}

fn fill(map: &Map, path: &Path) -> Result<(), String> {
    let place = Place::parse(path);
    let archive = if place.is_none() { archive::split_virtual(path) } else { None };
    let index = match &archive {
        Some((file, _)) => Some(archive::index(file)?),
        None => None,
    };
    let mut list = |dir: &Path| match (&place, &index) {
        (Some(place), _) => list_remote(place, dir, &map.cancel),
        (_, Some(index)) => {
            let children = index.children(dir).ok_or("složka v archivu neexistuje")?;
            Ok(children
                .into_iter()
                .filter_map(|entry| Some(Listed { name: entry.path.file_name()?.to_os_string(), kind: entry.kind, size: entry.size }))
                .collect())
        }
        _ => treemap::list_local(dir),
    };
    let start = match (&place, archive) {
        // Directories of remote drives are relative to the shown one.
        (Some(_), _) => PathBuf::new(),
        (_, Some((_, inner))) => inner,
        _ => path.to_path_buf(),
    };
    let mut scanner = Scanner {
        list: &mut list,
        cancel: &map.cancel,
        counts: Counts::default(),
        progress: &mut |counts| lock(&map.content).counts = counts,
    };
    let result = scanner.run(&start, &mut |node| {
        lock(&map.content).tree.insert(node);
        true
    });
    let counts = scanner.counts;
    lock(&map.content).counts = counts;
    result
}

fn list_remote(root: &Place, dir: &Path, cancel: &AtomicBool) -> Result<Vec<Listed>, String> {
    let place = dir.iter().filter_map(|name| name.to_str()).fold(root.clone(), |place, name| place.join(name));
    let service = drive::global().and_then(|drives| drives.service_of(&place));
    let items = service.and_then(|service| service.list(&place.path, cancel)).map_err(|error| error.to_string())?;
    Ok(items
        .into_iter()
        .map(|item| Listed {
            kind: match item.kind {
                ItemKind::Directory => EntryKind::Directory,
                ItemKind::File => EntryKind::File,
                ItemKind::DirectoryLink | ItemKind::Special => EntryKind::Other,
            },
            size: item.size,
            name: item.name.into(),
        })
        .collect())
}

/// Fields before the categories in the answer of [`layout`].
#[cfg(test)]
const HEAD_FIELDS: usize = 7;
#[cfg(test)]
const CELL_FIELDS: usize = 11;

/// The map of the subdirectory `shown` divided into an area; `line` is the height of a line of
/// text and `unit` the size of one dp, both in pixels like the area.
///
/// `state, error, files, bytes, unreadable directories` of the scan so far, `size, files` of the
/// subdirectory, its sizes by `Category::ALL`, and for each cell `parent, name, kind, size, files,
/// depth, header, x, y, width, height`. The state is `scan`, `done`, or `missing` when there is no
/// such subdirectory; the kind is `d`irectory, `r`est or the index of the category.
pub fn layout(id: &str, shown: &Path, width: f32, height: f32, line: f32, unit: f32) -> String {
    let Some(map) = map(id) else { return "missing".to_owned() };
    let content = lock(&map.content);
    let Some(node) = content.tree.find(shown) else {
        // It may not have been read yet.
        return if content.result.is_some() { "missing" } else { "scan" }.to_owned();
    };
    let metrics = Metrics {
        min_side: 3.0 * unit,
        border: 2.0 * unit,
        header: line + 2.0 * unit,
        header_min_width: line * 2.5,
        header_min_height: line * 2.0 + 4.0 * unit,
    };
    let mut fields = vec![
        if content.result.is_some() { "done" } else { "scan" }.to_owned(),
        content.result.clone().unwrap_or_default(),
        content.counts.files.to_string(),
        content.counts.bytes.to_string(),
        content.counts.errors.to_string(),
        node.size.to_string(),
        node.files.to_string(),
    ];
    fields.extend(node.categories().iter().map(u64::to_string));
    for cell in treemap::layout(node, Rect { x: 0.0, y: 0.0, width, height }, &metrics) {
        fields.push(cell.parent.map(|parent| parent.to_string()).unwrap_or_default());
        fields.push(cell.name.to_string_lossy().into_owned());
        fields.push(match cell.kind {
            NodeKind::Directory => "d".to_owned(),
            NodeKind::Rest => "r".to_owned(),
            NodeKind::File(category) => (category as usize).to_string(),
        });
        fields.extend([cell.size, cell.files, u64::from(cell.depth)].map(|number| number.to_string()));
        fields.extend([cell.header, cell.rect.x, cell.rect.y, cell.rect.width, cell.rect.height].map(|number| number.to_string()));
    }
    fields.join("\0")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::treemap::Category;
    use std::fs;

    fn ask(id: &str, shown: &str) -> Vec<String> {
        layout(id, Path::new(shown), 600.0, 400.0, 16.0, 1.0).split('\0').map(str::to_owned).collect()
    }

    fn cells(answer: &[String]) -> Vec<&[String]> {
        answer[HEAD_FIELDS + Category::COUNT..].chunks(CELL_FIELDS).collect()
    }

    #[test]
    fn maps_a_directory_and_its_subdirectories() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("a/b")).unwrap();
        fs::write(temp.path().join("a/b/film.mp4"), vec![0; 3000]).unwrap();
        fs::write(temp.path().join("text.txt"), vec![0; 1000]).unwrap();
        open("dir");
        assert_eq!(ask("dir", "")[0], "scan");
        assert_eq!(ask("dir", "a"), ["scan"], "not read yet");
        scan("dir", temp.path());

        let answer = ask("dir", "");
        assert_eq!(answer[..HEAD_FIELDS], ["done", "", "2", "4000", "0", "4000", "2"]);
        assert_eq!(answer[HEAD_FIELDS], "3000", "video");
        let all = cells(&answer);
        assert!(all.iter().all(|cell| cell.len() == CELL_FIELDS));
        let names: Vec<_> = all.iter().map(|cell| (cell[0].as_str(), cell[1].as_str(), cell[2].as_str())).collect();
        assert_eq!(names, [("", "a", "d"), ("0", "b", "d"), ("1", "film.mp4", "0"), ("", "text.txt", "5")]);

        assert_eq!(ask("dir", "a")[5], "3000");
        assert_eq!(ask("dir", "x"), ["missing"]);
        close("dir");
        assert_eq!(ask("dir", ""), ["missing"]);
    }

    #[test]
    fn maps_an_archive() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("in")).unwrap();
        fs::write(temp.path().join("in/song.mp3"), vec![7; 500]).unwrap();
        let file = temp.path().join("x.zip");
        archive::create(&file, archive::PackFormat::Zip, &[temp.path().join("in")], &AtomicBool::new(false), &mut |_| {});
        open("archive");
        scan("archive", &file);
        let answer = ask("archive", "in");
        assert_eq!((answer[0].as_str(), answer[5].as_str()), ("done", "500"));
        assert_eq!(cells(&answer)[0][1], "song.mp3");
        close("archive");
    }

    #[test]
    fn closing_stops_the_scan_and_errors_are_told() {
        let temp = tempfile::tempdir().unwrap();
        open("bad");
        scan("bad", &temp.path().join("nothing"));
        assert!(!ask("bad", "")[1].is_empty());
        let map = map("bad").unwrap();
        close("bad");
        assert!(map.cancel.load(Ordering::Relaxed));
        // Nothing to fill any more.
        scan("bad", temp.path());
    }
}
