//! Files the program keeps its settings in. What could not be read is never replaced by
//! defaults, and what could not be understood is first put aside.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::portable::OpenOptionsExt;

/// The content, or `None` when there is no such file. An antivirus or another window of the
/// program may keep the file from being read for a moment.
pub fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let start = Instant::now();
    loop {
        match fs::read(path) {
            Ok(data) => return Ok(Some(data)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) if start.elapsed() > Duration::from_millis(500) => return Err(error),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Like [`read`] for a file of lines. A damaged line is left out, the others are kept.
pub fn read_lines(path: &Path) -> io::Result<Option<String>> {
    let Some(data) = read(path)? else { return Ok(None) };
    let data = match String::from_utf8(data) {
        Ok(text) if !text.contains('\0') => return Ok(Some(text)),
        Ok(text) => text.into_bytes(),
        Err(error) => error.into_bytes(),
    };
    set_aside(path)?;
    let whole = data.split(|byte| *byte == b'\n').filter(|line| !line.contains(&0));
    let lines: Vec<&str> = whole.filter_map(|line| std::str::from_utf8(line).ok()).collect();
    Ok(Some(lines.join("\n")))
}

/// Copies a damaged file next to itself, because it is going to be replaced. When it fails, the
/// file must not be used: nothing else than the original has what could not be understood.
pub fn set_aside(path: &Path) -> io::Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(".bak");
    let copied = fs::copy(path, PathBuf::from(name));
    copied.map(drop).map_err(|error| io::Error::new(error.kind(), format!("je poškozený a nelze ho zálohovat: {error}")))
}

/// Replaces the file through a temporary one, so that a crash never leaves it truncated.
pub fn write(path: &Path, text: &str) -> io::Result<()> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    let temporary = path.with_extension("tmp");
    let _ = fs::remove_file(&temporary);
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

/// A file read once, when the program starts.
#[derive(Debug)]
pub struct StoredFile {
    pub path: PathBuf,
    /// Why it could not be read.
    failure: Option<String>,
}

impl StoredFile {
    pub fn open<T: Default>(path: PathBuf, read: impl FnOnce(&Path) -> io::Result<Option<T>>) -> (StoredFile, T) {
        let (content, failure) = match read(&path) {
            Ok(content) => (content.unwrap_or_default(), None),
            Err(error) => (T::default(), Some(error.to_string())),
        };
        (StoredFile { path, failure }, content)
    }

    /// Fails when the file is there, but what it contains is not known.
    pub fn write(&self, text: &str) -> io::Result<()> {
        if let Some(failure) = self.failure.as_ref().filter(|_| fs::symlink_metadata(&self.path).is_ok()) {
            return Err(io::Error::other(unread(&self.path, failure)));
        }
        write(&self.path, text)
    }
}

pub fn unread(path: &Path, failure: &str) -> String {
    format!(
        "soubor {} nešel při spuštění přečíst ({failure}), proto se nepřepisuje; spusťte program znovu",
        path.to_string_lossy()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_line_does_not_take_the_others() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        assert_eq!(read_lines(&path).unwrap(), None);
        fs::write(&path, b"a=1\nb=\xe9\nc=\0\0\nd=4\n").unwrap();
        assert_eq!(read_lines(&path).unwrap().unwrap(), "a=1\nd=4\n");
        assert_eq!(fs::read(temp.path().join("file.bak")).unwrap(), fs::read(&path).unwrap());
    }

    #[test]
    fn damaged_file_without_a_backup_is_not_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        fs::write(&path, b"a=1\nb=\xe9\n").unwrap();
        fs::create_dir(temp.path().join("file.bak")).unwrap();
        let (stored, _) = StoredFile::open(path.clone(), read_lines);
        let error = stored.write("a=2\n").unwrap_err().to_string();
        assert!(error.contains("nelze ho zálohovat"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), b"a=1\nb=\xe9\n");

        fs::remove_dir(temp.path().join("file.bak")).unwrap();
        let (stored, content) = StoredFile::open(path.clone(), read_lines);
        stored.write(&content.replace('1', "2")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"a=2\n");
    }

    #[test]
    fn unread_file_is_not_replaced() {
        let temp = tempfile::tempdir().unwrap();
        // A directory can be read as little as a file without permissions, even by root.
        let path = temp.path().join("file");
        fs::create_dir(&path).unwrap();
        let (stored, content) = StoredFile::open(path.clone(), read_lines);
        assert_eq!(content, "");
        fs::remove_dir(&path).unwrap();
        fs::write(&path, "important").unwrap();
        assert!(stored.write("defaults").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "important");

        let (stored, content) = StoredFile::open(path.clone(), read_lines);
        assert_eq!(content, "important");
        stored.write("changed").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "changed");
    }
}
