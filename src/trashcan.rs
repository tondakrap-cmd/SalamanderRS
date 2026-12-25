//! Trash for Android, which has none for files outside the gallery. Each storage has its own
//! hidden directory, so that throwing a file away is only a rename: `files` holds what was
//! deleted and `info` a note about each item with the place it came from.

use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// The application looks for it as well, see `Trash` in Core.kt.
const DIRECTORY: &str = ".SalamanderRS-Trash";
const NOTE: &str = ".json";
/// File systems allow 255 bytes; the rest is for a number and the extension of the note.
const LONGEST_NAME: usize = 230;

type Result<T> = std::result::Result<T, String>;

fn message(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::PermissionDenied => "přístup odepřen".to_owned(),
        io::ErrorKind::NotFound => "neexistuje".to_owned(),
        _ => error.to_string(),
    }
}

/// `path` with links in its directory resolved; it may be a link itself.
fn real(path: &Path) -> Result<PathBuf> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => fs::canonicalize(parent).map(|parent| parent.join(name)).map_err(|error| message(&error)),
        _ => Err("tuto položku nelze smazat".to_owned()),
    }
}

/// The storage with `path`: `/storage/emulated/<user>`, or `/storage/<card>`.
fn storage_of(path: &Path) -> Option<PathBuf> {
    let mut parts = path.strip_prefix("/storage").ok()?.components();
    let first = parts.next()?;
    let root = Path::new("/storage").join(first);
    Some(if first == Component::Normal("emulated".as_ref()) { root.join(parts.next()?) } else { root })
}

/// Whether `path` is the trash or in it.
pub fn contains(path: &Path) -> bool {
    path.components().any(|part| part == Component::Normal(DIRECTORY.as_ref()))
}

/// The trash with `path`, which has to be right in its `files`.
fn trash_with(path: &Path) -> Option<&Path> {
    let files = path.parent()?;
    let trash = files.parent()?;
    (files.ends_with("files") && trash.ends_with(DIRECTORY)).then_some(trash)
}

fn note_of(trash: &Path, name: &str) -> PathBuf {
    trash.join("info").join(format!("{name}{NOTE}"))
}

/// Moves `path` to the trash of its storage.
pub fn throw(path: &Path) -> Result<()> {
    let path = real(path)?;
    let storage = storage_of(&path).ok_or("tady koš není; soubor lze jen smazat natrvalo")?;
    throw_in(&storage, &path)
}

fn throw_in(storage: &Path, path: &Path) -> Result<()> {
    if path == storage {
        return Err("celé úložiště nelze smazat".to_owned());
    }
    if contains(path) {
        return Err("položka už v koši je; lze ji jen smazat natrvalo".to_owned());
    }
    fs::symlink_metadata(path).map_err(|error| message(&error))?;
    let text = path.to_str().ok_or("jméno není v UTF-8; soubor lze jen smazat natrvalo")?;
    let trash = storage.join(DIRECTORY);
    let create = |name| fs::create_dir_all(trash.join(name)).map_err(|error| format!("koš nelze vytvořit: {}", message(&error)));
    create("files")?;
    create("info")?;
    let deleted = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
    let note = json!({ "path": text, "deleted": deleted }).to_string();
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let (target, note_path) = reserve(&trash, name, note.as_bytes()).map_err(|error| format!("do koše nelze zapsat: {}", message(&error)))?;
    fs::rename(path, target).map_err(|error| {
        let _ = fs::remove_file(note_path);
        format!("nelze přesunout do koše: {}", message(&error))
    })
}

/// Finds a free name in the trash. The note is created first and nobody else gets its name.
fn reserve(trash: &Path, name: &str, note: &[u8]) -> io::Result<(PathBuf, PathBuf)> {
    let (stem, extension) = match name.rfind('.').filter(|dot| *dot > 0 && name.len() - dot <= 20) {
        Some(dot) => name.split_at(dot),
        None => (name, ""),
    };
    let mut length = stem.len().min(LONGEST_NAME - extension.len());
    while !stem.is_char_boundary(length) {
        length -= 1;
    }
    let stem = &stem[..length];
    let mut counter = 1;
    loop {
        let free = if counter == 1 { format!("{stem}{extension}") } else { format!("{stem} ({counter}){extension}") };
        counter += 1;
        let (target, note_path) = (trash.join("files").join(&free), note_of(trash, &free));
        // Something without a note may have been put there by hand.
        if fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        match fs::OpenOptions::new().write(true).create_new(true).open(&note_path) {
            Ok(mut file) => {
                file.write_all(note).inspect_err(|_| {
                    let _ = fs::remove_file(&note_path);
                })?;
                return Ok((target, note_path));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

/// Puts an item of the trash back to where it was deleted.
pub fn restore(path: &Path) -> Result<()> {
    let path = real(path)?;
    let trash = trash_with(&path).ok_or("vrátit lze jen celou položku přímo z koše")?;
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let note_path = note_of(trash, name);
    let unknown = "není známo, odkud byla smazána; přesuňte ji ručně";
    let note: Value = fs::read(&note_path).ok().and_then(|note| serde_json::from_slice(&note).ok()).ok_or(unknown)?;
    let target = PathBuf::from(note["path"].as_str().ok_or(unknown)?);
    // Other applications can write to the storage, too.
    let storage = trash.parent().unwrap_or(trash);
    let inside = target.strip_prefix(storage).is_ok_and(|rest| rest.components().all(|part| matches!(part, Component::Normal(_))));
    if !inside || target == storage || contains(&target) {
        return Err(unknown.to_owned());
    }
    if fs::symlink_metadata(&target).is_ok() {
        return Err(format!("{} již existuje", target.display()));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("{}: {}", parent.display(), message(&error)))?;
    }
    fs::rename(&path, &target).map_err(|error| format!("{}: {}", target.display(), message(&error)))?;
    let _ = fs::remove_file(note_path);
    Ok(())
}

/// Drops the note about an item that is no longer in the trash.
pub fn forget(path: &Path) {
    if let (Some(trash), Some(name)) = (trash_with(path), path.file_name().and_then(|name| name.to_str())) {
        if fs::symlink_metadata(path).is_err() {
            let _ = fs::remove_file(note_of(trash, name));
        }
    }
}

/// What the trash of the storage `root` holds.
pub fn content(root: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(root.join(DIRECTORY).join("files")).into_iter().flatten().flatten();
    entries.map(|entry| entry.path()).collect()
}

/// Removes the notes that are left in the emptied trash of `root` and the trash itself.
pub fn clean(root: &Path) {
    let trash = root.join(DIRECTORY);
    // Fails when something is still there, and the notes are then needed.
    if fs::remove_dir(trash.join("files")).is_ok() {
        let _ = fs::remove_dir_all(trash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn storage() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        (temp, root)
    }

    #[test]
    fn storages_are_recognized() {
        let of = |path: &str| storage_of(Path::new(path));
        // Paths are compared, their text has backslashes on Windows.
        assert_eq!(of("/storage/emulated/0/DCIM/a.jpg").as_deref(), Some(Path::new("/storage/emulated/0")));
        assert_eq!(of("/storage/1234-ABCD/a").as_deref(), Some(Path::new("/storage/1234-ABCD")));
        assert_eq!((of("/storage"), of("/storage/emulated"), of("/data/a")), (None, None, None));
    }

    #[test]
    fn deleted_items_return_to_their_place() {
        let (_temp, root) = storage();
        let (first, second) = (root.join("a/x.txt"), root.join("b/x.txt"));
        for (path, text) in [(&first, "first"), (&second, "second")] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
            throw_in(&root, path).unwrap();
            assert!(!path.exists());
        }
        let files = root.join(DIRECTORY).join("files");
        assert_eq!(fs::read_to_string(files.join("x (2).txt")).unwrap(), "second");
        assert!(throw_in(&root, &files.join("x.txt")).is_err());
        assert!(throw_in(&root, &root).is_err());

        // The directory is gone as well.
        fs::remove_dir(root.join("b")).unwrap();
        restore(&files.join("x (2).txt")).unwrap();
        assert_eq!(fs::read_to_string(&second).unwrap(), "second");

        // Nothing is replaced.
        fs::write(&first, "new").unwrap();
        assert!(restore(&files.join("x.txt")).unwrap_err().contains("již existuje"));
        assert_eq!(fs::read_to_string(&first).unwrap(), "new");
        fs::remove_file(&first).unwrap();
        restore(&files.join("x.txt")).unwrap();
        assert_eq!(fs::read_dir(root.join(DIRECTORY).join("info")).unwrap().count(), 0);
        clean(&root);
        assert!(!root.join(DIRECTORY).exists());
    }

    #[test]
    fn notes_cannot_lead_out_of_the_storage() {
        let (_temp, root) = storage();
        throw_in(&root, &{
            let path = root.join("a");
            fs::write(&path, "a").unwrap();
            path
        })
        .unwrap();
        let trash = root.join(DIRECTORY);
        let item = trash.join("files/a");
        let outside = root.parent().unwrap().join("salamander-outside");
        for target in [outside.clone(), root.join("x/../../salamander-outside"), trash.join("files/b"), root.clone()] {
            fs::write(note_of(&trash, "a"), json!({ "path": target }).to_string()).unwrap();
            assert!(restore(&item).unwrap_err().contains("není známo"), "{target:?}");
        }
        assert!(item.exists() && !outside.exists());
        clean(&root);
        assert!(item.exists());
        fs::remove_file(&item).unwrap();
        forget(&item);
        assert!(!note_of(&trash, "a").exists());
    }

    #[test]
    fn long_names_fit() {
        let (_temp, root) = storage();
        for text in ["one", "two"] {
            let path = root.join(format!("{}.jpeg", "ž".repeat(125)));
            fs::write(&path, text).unwrap();
            throw_in(&root, &path).unwrap();
        }
        let mut items = content(&root);
        items.sort();
        assert_eq!(items.len(), 2);
        for item in items {
            assert!(item.extension().unwrap() == "jpeg");
            restore(&item).unwrap();
            fs::remove_file(root.join(format!("{}.jpeg", "ž".repeat(125)))).unwrap();
        }
    }
}
