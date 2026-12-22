//! Windows counterpart of `sys_unix.rs`: file times, volumes, attributes and starting
//! programs through the Win32 API. Users and groups have no numeric ids here, so those
//! lookups find nothing.

use std::ffi::{OsStr, OsString};
use std::fs::{FileTimes, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetFileAttributesW, GetLogicalDrives, GetVolumeInformationW,
    SetFileAttributesW, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES, INVALID_FILE_ATTRIBUTES,
};
use windows_sys::Win32::System::Diagnostics::Debug::{SetThreadErrorMode, SEM_FAILCRITICALERRORS};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::portable::wide;

pub fn user_name(_uid: u32) -> Option<String> {
    None
}

pub fn group_name(_gid: u32) -> Option<String> {
    None
}

pub fn user_id(_name: &str) -> Option<u32> {
    None
}

pub fn group_id(_name: &str) -> Option<u32> {
    None
}

/// Temporary directories are per user already; the value only completes their names.
pub fn effective_uid() -> u32 {
    1
}

pub fn all_users() -> Vec<String> {
    Vec::new()
}

pub fn all_groups() -> Vec<String> {
    Vec::new()
}

/// Sets access and/or modification time without following a final symlink.
pub fn set_times(path: &Path, accessed: Option<SystemTime>, modified: Option<SystemTime>) -> io::Result<()> {
    if accessed.is_none() && modified.is_none() {
        return Ok(());
    }
    let mut times = FileTimes::new();
    if let Some(accessed) = accessed {
        times = times.set_accessed(accessed);
    }
    if let Some(modified) = modified {
        times = times.set_modified(modified);
    }
    // Backup semantics open directories too.
    OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?
        .set_times(times)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiskSpace {
    pub available: u64,
    pub total: u64,
}

pub fn disk_space(path: &Path) -> Option<DiskSpace> {
    let mut space = DiskSpace { available: 0, total: 0 };
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide(path.as_os_str()).as_ptr(),
            &mut space.available,
            &mut space.total,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(space)
}

pub struct Drive {
    pub root: PathBuf,
    pub label: String,
    pub icon: &'static str,
}

/// Drives with their volume names. An empty card reader or DVD drive has no name, and
/// Windows must not ask the user to insert a disk.
pub fn drives() -> Vec<Drive> {
    unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, std::ptr::null_mut()) };
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|index| mask & (1 << index) != 0)
        .map(|index| {
            let letter = char::from(b'A' + index);
            let root = format!("{letter}:\\");
            let root_wide = wide(OsStr::new(&root));
            let (kind, icon) = match unsafe { GetDriveTypeW(root_wide.as_ptr()) } {
                2 => ("Vyměnitelný disk", "drive-removable-media-symbolic"),
                4 => ("Síťový disk", "folder-remote-symbolic"),
                5 => ("Optická mechanika", "media-optical-symbolic"),
                _ => ("Místní disk", "drive-harddisk-symbolic"),
            };
            let mut name = [0u16; 261];
            let named = kind != "Síťový disk"
                && unsafe {
                    GetVolumeInformationW(
                        root_wide.as_ptr(),
                        name.as_mut_ptr(),
                        name.len() as u32,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        0,
                    )
                } != 0;
            let length = name.iter().position(|unit| *unit == 0).unwrap_or(0);
            let name = OsString::from_wide(&name[..length]).to_string_lossy().into_owned();
            let name = if named && !name.is_empty() { name } else { kind.to_owned() };
            Drive {
                root: PathBuf::from(root),
                label: format!("{name} ({letter}:)"),
                icon,
            }
        })
        .collect()
}

/// The attributes a user can change, as `(bit, letter, label, tooltip)`.
pub const ATTRIBUTES: [(u32, char, &str, &str); 4] = [
    (FILE_ATTRIBUTE_READONLY, 'R', "_Jen pro čtení", "Soubor nelze změnit ani přepsat"),
    (FILE_ATTRIBUTE_HIDDEN, 'H', "_Skrytý", "V panelu se zobrazí jen se zapnutými skrytými položkami"),
    (FILE_ATTRIBUTE_SYSTEM, 'S', "Sys_témový", "Soubor patří operačnímu systému"),
    (FILE_ATTRIBUTE_ARCHIVE, 'A', "_Archivovat", "Soubor se od poslední zálohy změnil"),
];

const CHANGEABLE: u32 =
    FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_ARCHIVE;

pub fn attributes_of(metadata: &std::fs::Metadata) -> Option<u32> {
    Some(metadata.file_attributes() & CHANGEABLE)
}

/// Replaces the changeable attributes and leaves the others (compression, …) alone.
pub fn set_attributes(path: &Path, attributes: u32) -> io::Result<()> {
    let name = wide(path.as_os_str());
    let current = unsafe { GetFileAttributesW(name.as_ptr()) };
    if current == INVALID_FILE_ATTRIBUTES {
        return Err(io::Error::last_os_error());
    }
    let mut new = current & !CHANGEABLE | attributes & CHANGEABLE;
    if new == 0 {
        new = FILE_ATTRIBUTE_NORMAL;
    }
    if unsafe { SetFileAttributesW(name.as_ptr(), new) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn is_hidden_attribute(attributes: Option<u32>) -> bool {
    attributes.is_some_and(|attributes| attributes & FILE_ATTRIBUTE_HIDDEN != 0)
}

pub fn format_attributes(attributes: u32) -> String {
    ATTRIBUTES
        .iter()
        .map(|(bit, letter, _, _)| if attributes & bit != 0 { *letter } else { '-' })
        .collect()
}

/// Runs `verb` ("open", "edit", "openas") on a file like a double click in Explorer.
pub fn shell_execute(verb: &str, path: &Path) -> Result<(), String> {
    let verb = wide(OsStr::new(verb));
    let file = wide(path.as_os_str());
    let directory = wide(path.parent().unwrap_or(path).as_os_str());
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            directory.as_ptr(),
            SW_SHOWNORMAL,
        )
    } as isize;
    match code {
        33.. => Ok(()),
        31 => Err("k tomuto typu souboru není přiřazená aplikace".to_owned()),
        5 => Err("přístup odepřen".to_owned()),
        2 | 3 => Err("soubor nenalezen".to_owned()),
        code => Err(format!("chyba {code}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn set_times_works_on_files_and_directories() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("a");
        std::fs::write(&file, "x").unwrap();
        let time = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        for path in [file.as_path(), temp.path()] {
            set_times(path, None, Some(time)).unwrap();
            assert_eq!(std::fs::metadata(path).unwrap().modified().unwrap(), time);
        }
    }

    #[test]
    fn disk_space_and_drives_are_reported() {
        let space = disk_space(Path::new("C:\\")).unwrap();
        assert!(space.total > 0 && space.available <= space.total);
        assert!(drives().iter().any(|drive| drive.root == Path::new("C:\\")));
    }

    #[test]
    fn attributes_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("a");
        std::fs::write(&file, "x").unwrap();
        set_attributes(&file, FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN).unwrap();
        let attributes = attributes_of(&std::fs::metadata(&file).unwrap());
        // Wine keeps the archive bit whatever it is told.
        let without_archive = attributes.map(|bits| format_attributes(bits & !FILE_ATTRIBUTE_ARCHIVE));
        assert_eq!(without_archive.as_deref(), Some("RH--"));
        assert!(is_hidden_attribute(attributes));
        set_attributes(&file, 0).unwrap();
        let attributes = attributes_of(&std::fs::metadata(&file).unwrap()).unwrap();
        assert_eq!(attributes & (FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN), 0);
    }
}
