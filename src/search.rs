//! Recursive search by name mask and optional content; shared by all user interfaces.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::model::Mask;
use crate::needle::{Needle, Search};
use crate::sys;

#[derive(Clone, Debug)]
pub struct Query {
    pub root: PathBuf,
    pub mask: Mask,
    /// Content to search for; empty means name-only search.
    pub content: String,
    /// Otherwise text without diacritics is found also with them.
    pub case_sensitive: bool,
    pub include_hidden: bool,
    pub include_dirs: bool,
}

pub enum FindEvent {
    Directory(PathBuf),
    Found(PathBuf),
    Finished { found: u64, errors: u64, cancelled: bool },
}

/// Walks the tree without following symlinks. `on_event` returning false stops the search.
pub fn search(query: &Query, cancel: &AtomicBool, mut on_event: impl FnMut(FindEvent) -> bool) {
    let needle = (!query.content.is_empty()).then(|| Needle::new(&query.content, query.case_sensitive));
    let mut buffer = vec![0u8; 256 * 1024];
    let mut stack = vec![query.root.clone()];
    let (mut found, mut errors) = (0u64, 0u64);
    let mut stopped = false;

    'walk: while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) || !on_event(FindEvent::Directory(dir.clone())) {
            stopped = true;
            break;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        let mut subdirs = Vec::new();
        for entry in entries {
            if cancel.load(Ordering::Relaxed) {
                stopped = true;
                break 'walk;
            }
            let Ok(entry) = entry else {
                errors += 1;
                continue;
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !query.include_hidden && name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                errors += 1;
                continue;
            };
            if !query.include_hidden
                && entry.metadata().is_ok_and(|metadata| sys::is_hidden_attribute(sys::attributes_of(&metadata)))
            {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                subdirs.push(path.clone());
            }
            if !query.mask.finds(&name) {
                continue;
            }
            let matched = if file_type.is_dir() {
                query.include_dirs && needle.is_none()
            } else if needle.is_none() {
                true
            } else if let Some(needle) = needle.as_ref().filter(|_| file_type.is_file()) {
                match contains(&path, needle, &mut buffer, cancel) {
                    Ok(found) => found,
                    Err(_) => {
                        errors += 1;
                        false
                    }
                }
            } else {
                false
            };
            if matched {
                found += 1;
                if !on_event(FindEvent::Found(path)) {
                    stopped = true;
                    break 'walk;
                }
            }
        }
        // Reverse so that the stack pops subdirectories in directory order.
        subdirs.reverse();
        stack.extend(subdirs);
    }
    let cancelled = stopped || cancel.load(Ordering::Relaxed);
    on_event(FindEvent::Finished {
        found,
        errors,
        cancelled,
    });
}

/// Streams the file looking for `needle`.
fn contains(path: &Path, needle: &Needle, buffer: &mut [u8], cancel: &AtomicBool) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let mut window: Vec<u8> = Vec::with_capacity(buffer.len() + needle.overlap + 1);
    let mut search = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let read = file.read(buffer)?;
        if read == 0 {
            return Ok(search.is_some_and(|mut search: Search| search.is_at_end(&window)));
        }
        window.extend_from_slice(&buffer[..read]);
        if search.get_or_insert_with(|| needle.for_file(&buffer[..read])).is_in(&window, read) {
            return Ok(true);
        }
        // An even number, characters of UTF-16 begin at even places.
        let done = window.len().saturating_sub(needle.overlap) & !1;
        window.drain(..done);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(query: &Query) -> Vec<PathBuf> {
        let mut found = Vec::new();
        search(query, &AtomicBool::new(false), |event| {
            if let FindEvent::Found(path) = event {
                found.push(path);
            }
            true
        });
        found.sort();
        found
    }

    fn query(root: &Path, mask: &str, content: &str) -> Query {
        Query {
            root: root.to_path_buf(),
            mask: Mask::parse(mask),
            content: content.to_owned(),
            case_sensitive: false,
            include_hidden: false,
            include_dirs: true,
        }
    }

    #[test]
    fn finds_by_mask_recursively_skipping_hidden() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("a/one.rs"), "").unwrap();
        fs::write(root.join("a/b/two.RS"), "").unwrap();
        fs::write(root.join(".git/three.rs"), "").unwrap();
        fs::write(root.join("a/readme.md"), "").unwrap();

        assert_eq!(
            run(&query(root, "*.rs", "")),
            vec![root.join("a/b/two.RS"), root.join("a/one.rs")]
        );
        let mut with_hidden = query(root, "*.rs", "");
        with_hidden.include_hidden = true;
        assert_eq!(run(&with_hidden).len(), 3);
    }

    #[test]
    fn content_search_handles_case_and_chunk_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut big = vec![b'x'; 256 * 1024 - 3];
        big.extend_from_slice(b"NEEDLE");
        fs::write(root.join("big.bin"), &big).unwrap();
        fs::write(root.join("small.txt"), "a needle here").unwrap();
        fs::write(root.join("none.txt"), "nothing").unwrap();

        assert_eq!(
            run(&query(root, "*", "needle")),
            vec![root.join("big.bin"), root.join("small.txt")]
        );
        let mut sensitive = query(root, "*", "needle");
        sensitive.case_sensitive = true;
        assert_eq!(run(&sensitive), vec![root.join("small.txt")]);
    }

    #[test]
    fn first_accent_comes_late() {
        const BLOCK: usize = 256 * 1024;
        let temp = tempfile::tempdir().unwrap();
        let found = |start: usize, rest: &[u8], text: &str| {
            fs::write(temp.path().join("file"), [&vec![b'x'; start], rest].concat()).unwrap();
            !run(&query(temp.path(), "file", text)).is_empty()
        };
        // Also when the word is in two blocks.
        for start in [BLOCK, BLOCK - 1, BLOCK - 2, BLOCK - 3, 3 * BLOCK + 1] {
            assert!(found(start, b"k\xf9\xf2", "kůň"), "{start}");
            assert!(found(start, b"k\xf9\xf2 and more", "kun"), "{start}");
            // At the very end it could begin a character in UTF-8.
            assert!(found(start, b"kaf\xe9", "kafé"), "{start}");
            // UTF-8 cut by the end of the block: no letter of the old encoding is there.
            assert!(!found(start, "Ústí €€".as_bytes(), "š"), "{start}");
            assert!(found(start, "Ústí €€".as_bytes(), "ústí"), "{start}");
        }
    }

    #[test]
    fn czech_text_in_old_encodings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        // The beginning is in the previous part of the file, the end in the next one.
        let mut long = vec![b' '; 256 * 1024 - 5];
        long.extend("Příliš".as_bytes());
        fs::write(root.join("a dlouhý.txt"), &long).unwrap();
        fs::write(root.join("b windows.txt"), b"P\xd8\xcdLI\x8a \x9elut\xfd").unwrap();
        fs::write(root.join("c unicode.txt"), "\u{feff}příliš".encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>()).unwrap();
        fs::write(root.join("d jiný.txt"), "prilis").unwrap();
        assert_eq!(run(&query(root, "*", "příliš")), ["a dlouhý.txt", "b windows.txt", "c unicode.txt"].map(|name| root.join(name)));
        assert_eq!(run(&query(root, "*", "prilis")).len(), 4);
        assert_eq!(run(&query(root, "*jiny*", "")), [root.join("d jiný.txt")]);
        let sensitive = Query { case_sensitive: true, ..query(root, "*", "příliš") };
        assert_eq!(run(&sensitive), [root.join("c unicode.txt")]);
    }

    #[test]
    fn reports_finish_once_and_honours_stop() {
        let temp = tempfile::tempdir().unwrap();
        for index in 0..5 {
            fs::write(temp.path().join(format!("f{index}")), "").unwrap();
        }
        let mut found = 0;
        let mut finished = 0;
        search(
            &query(temp.path(), "*", ""),
            &AtomicBool::new(false),
            |event| match event {
                FindEvent::Found(_) => {
                    found += 1;
                    found < 2
                }
                FindEvent::Finished { cancelled, .. } => {
                    assert!(cancelled);
                    finished += 1;
                    true
                }
                FindEvent::Directory(_) => true,
            },
        );
        assert_eq!(found, 2);
        assert_eq!(finished, 1);
    }
}
