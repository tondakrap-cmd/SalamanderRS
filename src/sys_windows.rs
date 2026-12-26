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

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, GetDiskFreeSpaceExW, GetDriveTypeW, GetFileAttributesW, GetLogicalDrives, GetVolumeInformationW,
    SetFileAttributesW, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES, INVALID_FILE_ATTRIBUTES,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegEnumValueW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Diagnostics::Debug::{SetThreadErrorMode, SEM_FAILCRITICALERRORS};
use windows_sys::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::cloud;
use crate::portable::wide;

/// Locks the file, creating it, until the result is dropped; `None` when another process has it.
pub fn try_lock(path: &Path) -> io::Result<Option<std::fs::File>> {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match OpenOptions::new().create(true).truncate(false).write(true).share_mode(0).open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
        Err(error) => Err(error),
    }
}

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

/// Creates a directory that only the user, administrators and the system can enter, whatever
/// its parent allows.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    // Inherits nothing; full access for the owner, the system and administrators, also inside.
    let text = wide(OsStr::new("D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"));
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 0,
    };
    unsafe {
        let descriptor = &mut attributes.lpSecurityDescriptor;
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), SDDL_REVISION_1, descriptor, std::ptr::null_mut()) == 0 {
            return Err(io::Error::last_os_error());
        }
        let created = CreateDirectoryW(wide(path.as_os_str()).as_ptr(), &attributes);
        let result = if created == 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
        LocalFree(attributes.lpSecurityDescriptor);
        result
    }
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
    // An empty card reader must not make Windows ask for a disk.
    unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, std::ptr::null_mut()) };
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

/// Roots of all drives; does not touch the drives themselves.
pub fn drives() -> Vec<PathBuf> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|index| mask & (1 << index) != 0)
        .map(|index| PathBuf::from(format!("{}:\\", char::from(b'A' + index))))
        .collect()
}

/// Name and icon of a drive. A sleeping or network drive may take long to answer.
pub fn describe_drive(root: &Path) -> (String, &'static str) {
    // An empty card reader or DVD drive has no name, and Windows must not ask the user to
    // insert a disk.
    unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, std::ptr::null_mut()) };
    let root_wide = wide(root.as_os_str());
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
    let letter = root.to_string_lossy();
    (format!("{name} ({})", letter.trim_end_matches('\\')), icon)
}

/// A registry key of the current user, open for reading.
struct RegistryKey(HKEY);

impl RegistryKey {
    fn open(path: &str) -> Option<RegistryKey> {
        let mut key = std::ptr::null_mut();
        let path = wide(OsStr::new(path));
        let error = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_READ, &mut key) };
        (error == 0).then_some(RegistryKey(key))
    }

    /// A text value; environment variables in it are expanded.
    fn text(&self, name: &str) -> Option<OsString> {
        let name = wide(OsStr::new(name));
        let mut text = vec![0u16; 32768];
        let mut size = (text.len() * 2) as u32;
        let error = unsafe {
            RegGetValueW(
                self.0,
                std::ptr::null(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                text.as_mut_ptr().cast(),
                &mut size,
            )
        };
        let length = text.iter().position(|unit| *unit == 0)?;
        (error == 0 && length > 0).then(|| OsString::from_wide(&text[..length]))
    }

    fn subkeys(&self) -> Vec<String> {
        self.names(|index, name, length| unsafe {
            RegEnumKeyExW(
                self.0,
                index,
                name,
                length,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        })
        .into_iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
    }

    fn value_names(&self) -> Vec<OsString> {
        self.names(|index, name, length| unsafe {
            RegEnumValueW(
                self.0,
                index,
                name,
                length,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        })
    }

    fn names(&self, read: impl Fn(u32, *mut u16, *mut u32) -> u32) -> Vec<OsString> {
        // The longest name of a value, with the terminating zero.
        let mut name = vec![0u16; 16384];
        (0..)
            .map_while(|index| {
                let mut length = name.len() as u32;
                (read(index, name.as_mut_ptr(), &mut length) == 0).then(|| OsString::from_wide(&name[..length as usize]))
            })
            .collect()
    }
}

impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

/// Where the installer put the program, if it did (`packaging/windows/installer.nsi`).
pub fn installation() -> Option<PathBuf> {
    let key = RegistryKey::open("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Salamander RS")?;
    key.text("InstallLocation").map(PathBuf::from)
}

/// OneDrive folders and SharePoint libraries synchronized to this computer.
pub fn cloud_folders() -> cloud::Folders {
    let mut sources = cloud_sources("Software");
    for variable in ["OneDriveConsumer", "OneDriveCommercial", "OneDrive"] {
        sources.accounts.extend(std::env::var_os(variable).map(PathBuf::from));
    }
    cloud::folders(sources)
}

fn cloud_sources(software: &str) -> cloud::Sources {
    let mut sources = cloud::Sources::default();
    let each = |path: String, found: &mut dyn FnMut(&str, RegistryKey)| {
        for name in RegistryKey::open(&path).map(|key| key.subkeys()).unwrap_or_default() {
            let path = format!("{path}\\{name}");
            if let Some(key) = RegistryKey::open(&path) {
                found(&path, key);
            }
        }
    };
    each(format!("{software}\\Microsoft\\OneDrive\\Accounts"), &mut |account, key| {
        sources.accounts.extend(key.text("UserFolder").map(PathBuf::from));
        // Names of the values are the synchronized folders of an organization.
        each(format!("{account}\\Tenants"), &mut |_, tenant| {
            sources.mounts.extend(tenant.value_names().into_iter().map(|path| cloud::Mount {
                path: path.into(),
                ..Default::default()
            }));
        });
    });
    each(format!("{software}\\SyncEngines\\Providers\\OneDrive"), &mut |_, key| {
        let text = |name| key.text(name).unwrap_or_default();
        sources.mounts.push(cloud::Mount {
            path: text("MountPoint").into(),
            library: text("LibraryType").to_string_lossy().into_owned(),
            url: text("UrlNamespace").to_string_lossy().into_owned(),
        });
    });
    sources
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

/// Reading the file or listing the directory would first download it from the cloud (or recall
/// it from an archive). [`attributes_of`] does not tell, it keeps only what the user can change.
pub fn is_online_only(metadata: &std::fs::Metadata) -> bool {
    const REMOTE: u32 =
        FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN;
    metadata.file_attributes() & REMOTE != 0
}

/// Makes the file or directory look as if its data were elsewhere.
#[cfg(test)]
pub fn test_set_offline(path: &Path) {
    let name = wide(path.as_os_str());
    assert_ne!(unsafe { SetFileAttributesW(name.as_ptr(), FILE_ATTRIBUTE_OFFLINE) }, 0);
}

/// Runs `verb` ("open", "edit", "openas") on a file like a double click in Explorer. Blocks
/// until the program starts, which may include downloading the file from the cloud, so it is
/// meant for a thread of its own.
pub fn shell_execute(verb: &str, path: &Path) -> Result<(), String> {
    let verb = wide(OsStr::new(verb));
    let file = wide(path.as_os_str());
    let directory = wide(path.parent().unwrap_or(path).as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // The thread has no message loop and may end right after the call.
        fMask: SEE_MASK_NOASYNC,
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpDirectory: directory.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // Extensions of the shell need COM.
    let com = unsafe { CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32) };
    unsafe { ShellExecuteExW(&mut info) };
    if com >= 0 {
        unsafe { CoUninitialize() };
    }
    let code = info.hInstApp as isize;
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
    fn private_directory_inherits_no_access() {
        let temp = tempfile::tempdir().unwrap();
        let everyone = std::process::Command::new("icacls").arg(temp.path()).args(["/grant", "*S-1-1-0:(OI)(CI)F"]).output().unwrap();
        assert!(everyone.status.success());
        let access = |path: &Path| {
            let output = std::process::Command::new("icacls").arg(path).args(["/findsid", "*S-1-1-0"]).output().unwrap();
            String::from_utf8_lossy(&output.stdout).contains(&*path.file_name().unwrap().to_string_lossy())
        };
        let (open, private) = (temp.path().join("open"), temp.path().join("private"));
        std::fs::write(&open, "x").unwrap();
        create_private_dir(&private).unwrap();
        let secret = private.join("secret");
        std::fs::write(&secret, "x").unwrap();
        assert!(access(&open) && !access(&private) && !access(&secret));
        assert_eq!(std::fs::read(&secret).unwrap(), b"x");
        assert!(create_private_dir(&private).is_err());
    }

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
        let drive = drives().into_iter().find(|drive| drive == Path::new("C:\\")).unwrap();
        assert!(describe_drive(&drive).0.ends_with(" (C:)"));
    }

    #[test]
    fn cloud_folders_are_read_from_the_registry() {
        let software = format!("Software\\SalamanderRS-test-{}", std::process::id());
        let reg = |arguments: &[&str]| {
            assert!(std::process::Command::new("reg").args(arguments).output().unwrap().status.success());
        };
        let add = |key: &str, name: &str, kind: &str, data: &str| {
            let key = format!("HKCU\\{software}\\{key}");
            reg(&["add", &key, "/v", name, "/t", kind, "/d", data, "/f"]);
        };
        let account = "Microsoft\\OneDrive\\Accounts\\Business1";
        add(account, "UserFolder", "REG_SZ", "C:\\U\\OneDrive - Žluťák");
        add(&format!("{account}\\Tenants\\Žluťák"), "C:\\U\\Žluťák\\Obchod", "REG_DWORD", "1");
        let provider = "SyncEngines\\Providers\\OneDrive\\abc";
        add(provider, "MountPoint", "REG_SZ", "C:\\U\\Žluťák\\IT");
        add(provider, "LibraryType", "REG_SZ", "teamsite");
        let sources = cloud_sources(&software);
        reg(&["delete", &format!("HKCU\\{software}"), "/f"]);

        assert_eq!(sources.accounts, [PathBuf::from("C:\\U\\OneDrive - Žluťák")]);
        let mounts: Vec<_> = sources.mounts.iter().map(|mount| (mount.path.to_str().unwrap(), &*mount.library)).collect();
        assert_eq!(mounts, [("C:\\U\\Žluťák\\Obchod", ""), ("C:\\U\\Žluťák\\IT", "teamsite")]);
        assert!(cloud_sources("Software\\neexistuje").mounts.is_empty());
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
