//! What is in the trash of the desktop: finding, restoring and deleting. Android has
//! `trashcan`. The functions ask the disk, so they belong to a thread.

use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use trash::os_limited;
pub use trash::TrashItem;

use crate::model::OpError;
use crate::{ops, overwritten};

/// The path as the trash remembers it: the directory without links.
pub fn remembered(path: &Path) -> PathBuf {
    overwritten::real(path)
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64)
}

/// Everything in the trash, the last deleted first.
pub fn list() -> Result<Vec<TrashItem>, String> {
    let mut items = os_limited::list().map_err(|error| format!("Koš nelze přečíst: {error}"))?;
    #[cfg(windows)]
    items.iter_mut().for_each(system::complete_name);
    items.sort_by_key(|item| std::cmp::Reverse(item.time_deleted));
    Ok(items)
}

/// The name from the record Windows keeps about a deleted item: version, size and time of
/// deletion (8 bytes each), since version 2 the length of the path, and the path in UTF-16.
#[cfg(any(windows, test))]
fn recorded_name(record: &[u8]) -> Option<String> {
    let start = match u64::from_le_bytes(record.get(..8)?.try_into().ok()?) {
        1 => 24,
        2 => 28,
        _ => return None,
    };
    let units = record.get(start..)?.chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
    let path = String::from_utf16(&units.take_while(|unit| *unit != 0).collect::<Vec<_>>()).ok()?;
    path.rsplit('\\').next().filter(|name| !name.is_empty()).map(str::to_owned)
}

/// Restores items deleted from `paths` (see [`remembered`]) between the given times. Another
/// program may have deleted something of the same name later.
pub fn restore_deleted(paths: &[PathBuf], deleted: &RangeInclusive<i64>) -> Vec<OpError> {
    let fail = |path: &PathBuf, error: &str| OpError { source: path.clone(), target: None, error: error.to_owned() };
    let items = match list() {
        Ok(items) => items,
        Err(error) => return paths.first().map(|path| fail(path, &error)).into_iter().collect(),
    };
    let same = |item: &TrashItem, path: &Path| {
        let original = item.original_path();
        original == path || cfg!(windows) && original.to_string_lossy().to_lowercase() == path.to_string_lossy().to_lowercase()
    };
    let mut found = Vec::new();
    let mut errors = Vec::new();
    for path in paths {
        // Times in the trash are in whole seconds, on some disks in pairs of them.
        let then = (deleted.start() - 2)..=*deleted.end();
        match items.iter().find(|item| then.contains(&item.time_deleted) && same(item, path)) {
            Some(item) => found.push(item.clone()),
            None => errors.push(fail(path, "v koši už není")),
        }
    }
    errors.extend(put_back(found, |_| {}));
    errors
}

/// Returns items to where they were deleted. What is there under the same name stays, the
/// restored item gets another one and is reported.
pub fn restore(items: Vec<TrashItem>) -> Vec<OpError> {
    put_back(items, overwritten::anew)
}

fn put_back(items: Vec<TrashItem>, restored: impl Fn(&Path)) -> Vec<OpError> {
    let mut errors = Vec::new();
    for item in items {
        let original = item.original_path();
        let taken = fs::symlink_metadata(&original).is_ok();
        let target = if taken { ops::unused_name(&original, false) } else { Ok(original.clone()) };
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                errors.push(OpError { source: original, target: None, error: error.to_string() });
                continue;
            }
        };
        let result = fs::create_dir_all(&item.original_parent)
            .map_err(|error| error.to_string())
            .and_then(|()| system::restore(item, &target))
            .map(|()| restored(&target));
        let error = match result {
            Ok(()) if !taken => continue,
            Ok(()) => format!("jméno už je obsazené, obnoveno jako {}", target.file_name().unwrap_or_default().to_string_lossy()),
            Err(error) => error,
        };
        errors.push(OpError { source: original, target: None, error });
    }
    errors
}

/// Deletes items from the trash for good.
pub fn purge(items: Vec<TrashItem>) -> Vec<OpError> {
    let purge = |item: TrashItem| {
        let source = item.original_path();
        let error = os_limited::purge_all([item]).err()?;
        Some(OpError { source, target: None, error: error.to_string() })
    };
    items.into_iter().filter_map(purge).collect()
}

#[cfg(target_os = "linux")]
mod system {
    use std::sync::atomic::AtomicBool;

    use super::*;

    /// The library does not restore links to directories, and nothing to another disk.
    pub fn restore(item: TrashItem, target: &Path) -> Result<(), String> {
        let info = PathBuf::from(item.id);
        let trash = info.parent().and_then(Path::parent).ok_or("neplatná položka koše")?;
        let file = trash.join("files").join(info.file_stem().unwrap_or_default());
        let items = vec![(file, target.to_path_buf())];
        let result = ops::move_to(items, |_| true, |_| ops::ConflictAction::Abort, &AtomicBool::new(false));
        if let Some(error) = result.errors.into_iter().next() {
            return Err(error.error);
        }
        if result.placed.is_empty() {
            return Err("cíl mezitím vznikl".to_owned());
        }
        fs::remove_file(&info).map_err(|error| format!("obnoveno, ale záznam v koši nelze smazat: {error}"))
    }
}

#[cfg(windows)]
mod system {
    use super::*;

    /// The library asks the shell for the name, which leaves out the extensions that Explorer
    /// hides. The item would then not be found and would lose its extension when restored.
    pub fn complete_name(item: &mut TrashItem) {
        // The deleted `$Rabc.txt` has its record in `$Iabc.txt`.
        let path = Path::new(&item.id);
        let record = path.file_name().and_then(|name| name.to_str()?.strip_prefix("$R")).map(|rest| path.with_file_name(format!("$I{rest}")));
        if let Some(name) = record.and_then(|record| recorded_name(&fs::read(record).ok()?)) {
            item.name = name.into();
        }
    }

    pub fn restore(mut item: TrashItem, target: &Path) -> Result<(), String> {
        item.name = target.file_name().unwrap_or_default().to_owned();
        os_limited::restore_all([item]).map_err(|error| match error {
            trash::Error::Os { description, .. } => description,
            error => error.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portable;

    #[test]
    fn name_in_the_record_of_windows() {
        let path: Vec<u8> = "C:\\Fotky\\léto.2024.jpg\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let head = |version: u64| [version.to_le_bytes(), [7; 8], [9; 8]].concat();
        let old = [head(1), path.clone(), vec![0; 100]].concat();
        let new = [head(2), 23u32.to_le_bytes().to_vec(), path].concat();
        for record in [&old, &new] {
            assert_eq!(recorded_name(record).as_deref(), Some("léto.2024.jpg"));
        }
        for record in [&new[..5], &new[..26], &new[..28], &head(3)] {
            assert_eq!(recorded_name(record), None);
        }
    }

    /// Uses the trash of the user, so it cleans up after itself.
    #[test]
    fn deleted_items_come_back() {
        // A temporary directory on another disk may have no trash.
        let temp = tempfile::tempdir_in(portable::home_dir().unwrap()).unwrap();
        let root = portable::canonicalize(temp.path()).unwrap();
        let [file, directory, link] = ["příliš žluťoučký.txt", "složka", "odkaz"].map(|name| root.join(name));
        fs::write(&file, "první").unwrap();
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("uvnitř"), "x").unwrap();
        let mut paths = vec![file.clone(), directory.clone()];
        if portable::test_symlink(&directory, &link) {
            paths.push(link.clone());
        }
        let trash = |paths: &[PathBuf]| {
            let since = now();
            let errors = ops::trash_paths(paths.to_vec());
            assert!(errors.is_empty(), "{errors:?}");
            since..=now()
        };
        let deleted = trash(&paths);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

        let before = overwritten::now();
        let errors = restore_deleted(&paths, &deleted);
        assert!(errors.is_empty(), "{errors:?}");
        // An earlier operation with the same items can still be undone.
        assert!(!paths.iter().any(|path| overwritten::since(path, before)));
        assert_eq!(fs::read_to_string(&file).unwrap(), "první");
        assert!(directory.join("uvnitř").exists());
        assert_eq!(link.is_symlink(), paths.len() == 3);
        let errors = restore_deleted(&paths[..1], &deleted);
        assert_eq!(errors[0].error, "v koši už není");

        // The name is used again meanwhile, and deleted as well.
        let deleted = trash(&paths[..1]);
        while deleted.contains(&now()) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        fs::write(&file, "druhý").unwrap();
        let later = trash(&paths[..1]);
        assert!(restore_deleted(&paths[..1], &later).is_empty());
        assert_eq!(fs::read_to_string(&file).unwrap(), "druhý");
        trash(&paths[..1]);
        fs::write(&file, "druhý").unwrap();
        let errors = restore_deleted(&paths[..1], &deleted);
        assert_eq!(errors[0].error, "jméno už je obsazené, obnoveno jako příliš žluťoučký (2).txt");
        assert_eq!(fs::read_to_string(&file).unwrap(), "druhý");
        assert_eq!(fs::read_to_string(root.join("příliš žluťoučký (2).txt")).unwrap(), "první");

        let ours = || list().unwrap().into_iter().filter(|item| item.original_path() == file).collect::<Vec<_>>();
        assert_eq!(ours().len(), 1);
        fs::remove_file(&file).unwrap();
        // This may be anything that had once been there.
        assert!(restore(ours()).is_empty());
        assert!(overwritten::itself_since(&file, before));
        assert!(ops::trash_paths(vec![file.clone()]).is_empty());
        assert!(purge(ours()).is_empty());
        assert!(ours().is_empty());
    }
}
