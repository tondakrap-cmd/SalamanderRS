//! What the viewer and the editor of the Android application read and write.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::text::{self, Encoding};

/// A phone shows more only with difficulty.
const VIEW_LIMIT: usize = 4 * 1024 * 1024;
const HEX_LIMIT: usize = 256 * 1024;
pub const EDIT_LIMIT: u64 = 1024 * 1024;

/// The file is not what it was when it was opened.
pub const CHANGED: &str = crate::drive::VERSION_CHANGED;

type Result<T> = std::result::Result<T, String>;

fn message(error: std::io::Error) -> String {
    crate::mobile::error_text(&error)
}

pub struct View {
    /// How the content is read: the name of an encoding, or `hex`.
    pub form: &'static str,
    pub size: u64,
    /// How many bytes of the file the content shows.
    pub shown: usize,
    pub content: String,
}

/// Reads the beginning of a file, or its `end` from the start of a line; `form` as in [`View`],
/// empty to recognize it.
pub fn view(path: &Path, form: &str, end: bool) -> Result<View> {
    let metadata = fs::metadata(path).map_err(message)?;
    if !metadata.is_file() {
        return Err("není to běžný soubor".to_owned());
    }
    let mut data = Vec::new();
    let limit = if form == "hex" { HEX_LIMIT } else { VIEW_LIMIT };
    let skipped = if end { metadata.len().saturating_sub(limit as u64) } else { 0 };
    let mut file = File::open(path).map_err(message)?;
    file.seek(SeekFrom::Start(skipped)).and_then(|_| file.take(limit as u64 + 1).read_to_end(&mut data)).map_err(message)?;
    let truncated = data.len() > limit;
    data.truncate(limit);
    if skipped > 0 && form != "hex" {
        let line = data.iter().position(|byte| *byte == b'\n').map_or(0, |at| at + 1);
        data.drain(..line);
    }
    let chosen = Encoding::ALL.into_iter().find(|encoding| encoding.name() == form);
    let decoded = match chosen {
        Some(encoding) => Some((encoding.name(), text::decode_as(&data, encoding, truncated))),
        None if form == "hex" => None,
        None => text::decode(&data, truncated).map(|decoded| (decoded.encoding.name(), decoded.text)),
    };
    let size = metadata.len().max(data.len() as u64);
    Ok(match decoded {
        Some((form, content)) => View { form, size, shown: data.len(), content },
        None => {
            data.truncate(HEX_LIMIT);
            View { form: "hex", size, shown: data.len(), content: text::hex_dump(&data) }
        }
    })
}

/// Changes with every change of a file on the disk.
pub fn version(path: &Path) -> Result<String> {
    let metadata = fs::metadata(path).map_err(message)?;
    Ok(format!("{} {:?}", metadata.len(), metadata.modified().ok()))
}

pub struct Document {
    /// `bom`, `crlf`, both or none, to be given to [`save`].
    pub format: String,
    pub text: String,
}

/// Reads a whole file for editing. Only UTF-8: what the others cannot express would be lost.
pub fn open(path: &Path) -> Result<Document> {
    let metadata = fs::metadata(path).map_err(message)?;
    if !metadata.is_file() {
        return Err("není to běžný soubor".to_owned());
    }
    if metadata.len() > EDIT_LIMIT {
        return Err("soubor je pro editor příliš velký, upravit jde nejvýš 1 MiB".to_owned());
    }
    let data = fs::read(path).map_err(message)?;
    let (bom, data) = match data.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        Some(rest) => (true, rest),
        None => (false, &data[..]),
    };
    let text = std::str::from_utf8(data).ok().filter(|text| !text.contains('\0'));
    let text = text.ok_or("upravit jde jen textový soubor v kódování UTF-8")?;
    let lines = text.matches('\n').count();
    // Mixed ends of lines stay as they are.
    let crlf = lines > 0 && text.matches("\r\n").count() == lines;
    let format = [(bom, "bom"), (crlf, "crlf")].into_iter().filter(|(used, _)| *used).map(|(_, name)| name);
    Ok(Document {
        format: format.collect::<Vec<_>>().join(" "),
        text: if crlf { text.replace("\r\n", "\n") } else { text.to_owned() },
    })
}

/// Replaces the content of an existing file at once, so that a failure leaves the old one.
/// Returns [`CHANGED`] as the error when the file no longer has `expected` version; an empty one
/// stands for any. The answer is the version of the new content.
pub fn save(path: &Path, text: &str, format: &str, expected: &str) -> Result<String> {
    // A link stays and the file it leads to is changed.
    let path = crate::portable::canonicalize(path).map_err(message)?;
    if !expected.is_empty() && version(&path)? != expected {
        return Err(CHANGED.to_owned());
    }
    let mut data = Vec::with_capacity(text.len() + 3);
    if format.contains("bom") {
        data.extend([0xef, 0xbb, 0xbf]);
    }
    data.extend(if format.contains("crlf") { text.replace('\n', "\r\n") } else { text.to_owned() }.bytes());
    let directory = path.parent().ok_or("není to soubor")?;
    let mut random = [0; 6];
    getrandom::fill(&mut random).map_err(|error| error.to_string())?;
    let name: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let part = directory.join(format!(".salamander-part-{name}"));
    let write = || {
        let mut file = File::options().write(true).create_new(true).open(&part)?;
        file.write_all(&data)?;
        // Shared storage of Android has no permissions of its own.
        let _ = file.set_permissions(fs::metadata(&path)?.permissions());
        file.sync_all()
    };
    let replace = || {
        write().map_err(message)?;
        // Again, writing takes a while.
        if !expected.is_empty() && version(&path)? != expected {
            return Err(CHANGED.to_owned());
        }
        // The new name does not change it.
        let new = version(&part)?;
        fs::rename(&part, &path).map_err(message).map(|()| new)
    };
    replace().inspect_err(|_| {
        let _ = fs::remove_file(&part);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edited_file_keeps_its_format() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a.txt");
        for (data, format, text, result) in [
            ("a\nb", "", "a\nb", "a\nbž\n"),
            ("\u{feff}a\r\nb\r\n", "bom crlf", "a\nb\n", "\u{feff}a\r\nb\r\nž\r\n"),
            // Mixed ends of lines
            ("a\r\nb\n", "", "a\r\nb\n", "a\r\nb\nž\n"),
        ] {
            fs::write(&path, data).unwrap();
            let document = open(&path).unwrap();
            assert_eq!((document.format.as_str(), document.text.as_str()), (format, text));
            let new = save(&path, &(document.text + "ž\n"), &document.format, &version(&path).unwrap()).unwrap();
            assert_eq!(new, version(&path).unwrap());
            assert_eq!(fs::read_to_string(&path).unwrap(), result);
        }
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);

        let old = version(&path).unwrap();
        fs::write(&path, "someone else's").unwrap();
        assert_eq!(save(&path, "mine", "", &old), Err(CHANGED.to_owned()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "someone else's");
        save(&path, "mine", "", "").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");

        fs::write(&path, b"\x9akola").unwrap();
        assert!(open(&path).is_err());
        fs::write(&path, b"a\0b").unwrap();
        assert!(open(&path).is_err());
        fs::write(&path, vec![b'a'; EDIT_LIMIT as usize + 1]).unwrap();
        assert!(open(&path).is_err());
        assert!(open(temp.path()).is_err());
    }

    #[test]
    fn views_text_and_binary_data() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a");
        fs::write(&path, b"\x9akola\n").unwrap();
        let shown = view(&path, "", false).unwrap();
        assert_eq!((shown.form, shown.content.as_str(), shown.size, shown.shown), ("Windows-1250", "škola\n", 6, 6));
        assert!(view(&path, "hex", false).unwrap().content.starts_with("00000000  9a 6b"));
        assert_eq!(view(&path, "UTF-8", false).unwrap().content, "\u{fffd}kola\n");
        fs::write(&path, vec![0; HEX_LIMIT + 5]).unwrap();
        let shown = view(&path, "", false).unwrap();
        assert_eq!((shown.form, shown.size, shown.shown), ("hex", HEX_LIMIT as u64 + 5, HEX_LIMIT));
        assert!(view(temp.path(), "", false).is_err());

        let line = "2026-12-25 záznam\n";
        fs::write(&path, line.repeat(VIEW_LIMIT / line.len() + 1000) + "poslední\n").unwrap();
        let shown = view(&path, "", true).unwrap();
        assert!(shown.content.starts_with(line) && shown.content.ends_with("\nposlední\n") && (shown.shown as u64) < shown.size);
        assert!(!view(&path, "", false).unwrap().content.contains("poslední"));
    }
}
