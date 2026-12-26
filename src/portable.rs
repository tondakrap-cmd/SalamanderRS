//! The few file system traits and calls that differ between Unix and Windows, under the
//! names std uses on Unix, so the rest of the program is written once.
//!
//! On Unix everything is a re-export of `std::os::unix`. On Windows the traits are emulated:
//! permission bits are synthesized from the read-only attribute and creation modes are
//! ignored, because files in the user profile are already private to the user.

#[cfg(unix)]
mod imp {
    use std::fs;
    use std::io;
    use std::path::Path;

    pub use std::os::unix::ffi::{OsStrExt, OsStringExt};
    #[cfg_attr(not(feature = "gui"), allow(unused_imports))]
    pub use std::os::unix::fs::{lchown, symlink, FileExt, MetadataExt, OpenOptionsExt};

    pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    /// The shared storage of older Android belongs to the system: applications create files
    /// there, but may not change their permissions and times. What was just created is then
    /// complete without them.
    pub fn if_supported(result: io::Result<()>) -> io::Result<()> {
        match result {
            Err(error) if cfg!(target_os = "android") && error.raw_os_error() == Some(libc::EPERM) => Ok(()),
            result => result,
        }
    }

    /// Links to files and to directories differ only on Windows.
    pub fn symlink_typed(target: impl AsRef<Path>, link: impl AsRef<Path>, _directory: bool) -> io::Result<()> {
        symlink(target, link)
    }

    /// Both metadata describe the same file (hard links, or one name in different case).
    pub fn same_file(left: &Path, right: &Path) -> bool {
        matches!((file_identity(left), file_identity(right)), (Ok(left), Ok(right)) if left == right)
    }

    /// The volume and the file on it.
    pub fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
        fs::symlink_metadata(path).map(|metadata| (metadata.dev(), metadata.ino()))
    }

    pub fn open_file_identity(file: &fs::File) -> io::Result<(u64, u64)> {
        file.metadata().map(|metadata| (metadata.dev(), metadata.ino()))
    }

    /// Tells a file from another one that has got its name, size and time of modification.
    #[derive(Clone, Copy, Debug)]
    pub struct Mark {
        file: (u64, u64),
        changed: (i64, i64),
        linked: bool,
    }

    impl Mark {
        pub fn of(_path: &Path, metadata: &fs::Metadata) -> Option<Mark> {
            Some(Mark {
                file: (metadata.dev(), metadata.ino()),
                changed: (metadata.ctime(), metadata.ctime_nsec()),
                linked: metadata.nlink() > 1,
            })
        }

        /// Numbers of files say little: a new file may get the one of a deleted file, and on FAT
        /// they change by themselves. The time of the last change cannot be set, but deleting
        /// another link to the same file changes it too.
        pub fn is_same(&self, now: &Mark) -> bool {
            self.changed == now.changed || self.linked && self.file == now.file
        }
    }

    pub fn canonicalize(path: &Path) -> io::Result<std::path::PathBuf> {
        fs::canonicalize(path)
    }

    pub fn process_exists(pid: &str) -> bool {
        !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()) && Path::new("/proc").join(pid).exists()
    }

    /// Whether a name from an archive or a server can be created as one plain file here.
    pub fn is_valid_name(_name: &str) -> bool {
        true
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, File, Metadata, OpenOptions};
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::fs::{FileExt as _, FileTypeExt, MetadataExt as _, OpenOptionsExt as _};
    use std::os::windows::io::AsRawHandle;
    use std::path::{Component, Path, PathBuf, Prefix};

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, WAIT_TIMEOUT};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_READONLY,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};

    pub trait OsStrExt {
        fn as_bytes(&self) -> &[u8];
    }

    impl OsStrExt for OsStr {
        fn as_bytes(&self) -> &[u8] {
            self.as_encoded_bytes()
        }
    }

    pub trait OsStringExt {
        fn from_vec(bytes: Vec<u8>) -> OsString;
    }

    impl OsStringExt for OsString {
        /// Names from archives and servers are UTF-8; invalid sequences are replaced.
        fn from_vec(bytes: Vec<u8>) -> OsString {
            OsString::from(String::from_utf8(bytes).unwrap_or_else(|error| {
                String::from_utf8_lossy(error.as_bytes()).into_owned()
            }))
        }
    }

    const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

    fn unix_seconds(filetime: u64) -> i64 {
        (filetime as i64 - FILETIME_UNIX_EPOCH as i64).div_euclid(10_000_000)
    }

    /// Unix view of Windows metadata. There is deliberately no `ino`/`dev`: comparing made-up
    /// values would declare different files the same; use [`same_file`].
    pub trait MetadataExt {
        fn mode(&self) -> u32;
        fn uid(&self) -> u32;
        fn gid(&self) -> u32;
        fn atime(&self) -> i64;
        fn mtime(&self) -> i64;
    }

    impl MetadataExt for Metadata {
        fn mode(&self) -> u32 {
            let write = if self.file_attributes() & FILE_ATTRIBUTE_READONLY != 0 && !self.is_dir() { 0 } else { 0o200 };
            if self.file_type().is_symlink() {
                0o120777
            } else if self.is_dir() {
                0o040755
            } else {
                0o100444 | write
            }
        }

        fn uid(&self) -> u32 {
            0
        }

        fn gid(&self) -> u32 {
            0
        }

        fn atime(&self) -> i64 {
            unix_seconds(self.last_access_time())
        }

        fn mtime(&self) -> i64 {
            unix_seconds(self.last_write_time())
        }
    }

    pub trait OpenOptionsExt {
        fn mode(&mut self, mode: u32) -> &mut Self;
    }

    impl OpenOptionsExt for OpenOptions {
        fn mode(&mut self, _mode: u32) -> &mut Self {
            self
        }
    }

    pub trait FileExt {
        fn write_all_at(&self, data: &[u8], offset: u64) -> io::Result<()>;
    }

    impl FileExt for File {
        fn write_all_at(&self, mut data: &[u8], mut offset: u64) -> io::Result<()> {
            while !data.is_empty() {
                match self.seek_write(data, offset) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(written) => {
                        data = &data[written..];
                        offset += written as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        }
    }

    /// Unix permissions have no counterpart; Windows attributes are changed separately.
    /// Only a matter of Android.
    pub fn if_supported(result: io::Result<()>) -> io::Result<()> {
        result
    }

    pub fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
        Ok(())
    }

    pub fn lchown(_path: impl AsRef<Path>, _uid: Option<u32>, _gid: Option<u32>) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Windows resolves relative links only with its own separator.
    fn native_target(target: &Path) -> PathBuf {
        PathBuf::from(target.to_string_lossy().replace('/', "\\"))
    }

    pub(super) fn leads_to_directory(target: &Path, link: &Path) -> bool {
        let native = native_target(target);
        link.parent().map_or_else(|| native.clone(), |parent| parent.join(&native)).is_dir()
    }

    /// Creates a link of the type of its target, which should exist already. When the type is
    /// known from elsewhere use [`symlink_typed`], when the target may come later follow with
    /// [`super::fix_link_types`].
    pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
        let directory = leads_to_directory(target.as_ref(), link.as_ref());
        symlink_typed(target, link, directory)
    }

    /// Windows distinguishes links to files and to directories; one of the wrong type is broken.
    pub fn symlink_typed(target: impl AsRef<Path>, link: impl AsRef<Path>, directory: bool) -> io::Result<()> {
        let (native, link) = (native_target(target.as_ref()), link.as_ref());
        let result = if directory {
            std::os::windows::fs::symlink_dir(&native, link)
        } else {
            std::os::windows::fs::symlink_file(&native, link)
        };
        result.map_err(|error| match error.raw_os_error() {
            // ERROR_PRIVILEGE_NOT_HELD
            Some(1314) => io::Error::new(
                io::ErrorKind::PermissionDenied,
                "symbolické odkazy vyžadují ve Windows Režim vývojáře nebo spuštění jako správce",
            ),
            _ => error,
        })
    }

    /// The volume and the file on it; the latter is 0 where the file system does not tell.
    pub fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
        let file = OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        open_file_identity(&file)
    }

    /// Tells a file from another one that has got its name, size and time of modification.
    #[derive(Clone, Copy, Debug)]
    pub struct Mark((u64, u64));

    impl Mark {
        pub fn of(path: &Path, _metadata: &Metadata) -> Option<Mark> {
            file_identity(path).ok().map(Mark)
        }

        pub fn is_same(&self, now: &Mark) -> bool {
            self.0 == now.0
        }
    }

    pub fn open_file_identity(file: &File) -> io::Result<(u64, u64)> {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            u64::from(info.dwVolumeSerialNumber),
            u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
        ))
    }

    pub fn same_file(left: &Path, right: &Path) -> bool {
        match (file_identity(left), file_identity(right)) {
            // Some network file systems report no index at all.
            (Ok(left), Ok(right)) => left == right && left.1 != 0,
            _ => false,
        }
    }

    /// `fs::canonicalize` without the `\\?\` prefix, which other programs and people do not
    /// understand; std adds it back by itself for long paths.
    pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
        let full = fs::canonicalize(path)?;
        let mut components = full.components();
        let Some(Component::Prefix(prefix)) = components.next() else {
            return Ok(full);
        };
        // Names such as `aux` or `x.` only work with the prefix, so it stays for them.
        let plain = components
            .clone()
            .all(|component| !matches!(component, Component::Normal(name) if !name.to_str().is_some_and(is_valid_name)));
        if !plain {
            return Ok(full);
        }
        let mut simple = match prefix.kind() {
            Prefix::VerbatimDisk(letter) => OsString::from(format!("{}:", letter as char)),
            Prefix::VerbatimUNC(server, share) => {
                let mut text = OsString::from(r"\\");
                text.push(server);
                text.push(r"\");
                text.push(share);
                text
            }
            _ => return Ok(full),
        };
        simple.push(components.as_path());
        Ok(PathBuf::from(simple))
    }

    pub fn process_exists(pid: &str) -> bool {
        let Ok(pid) = pid.parse::<u32>() else {
            return false;
        };
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let running = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
            CloseHandle(handle);
            running
        }
    }

    /// Rejects names Windows would interpret instead of creating: `a:b` is an alternate data
    /// stream, `..\x` climbs out of the target, `NUL` is a device.
    pub fn is_valid_name(name: &str) -> bool {
        const DEVICES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
        if name.is_empty() || name.ends_with(['.', ' ']) {
            return false;
        }
        if name.chars().any(|ch| ch < ' ' || r#"<>:"/\|?*"#.contains(ch)) {
            return false;
        }
        let stem = name.split('.').next().unwrap_or_default().trim_end().to_uppercase();
        let port = stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|rest| rest.chars().count() == 1 && rest.chars().all(|ch| "0123456789¹²³".contains(ch)));
        !DEVICES.contains(&stem.as_str()) && !port
    }

    pub fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain([0]).collect()
    }

    /// Whether the link was created as a directory link (it must be removed as a directory).
    pub fn is_directory_link(metadata: &Metadata) -> bool {
        metadata.file_type().is_symlink_dir()
    }
}

pub use imp::*;

/// The user's home directory (`$HOME`, on Windows the profile folder).
pub fn home_dir() -> Option<std::path::PathBuf> {
    std::env::home_dir().filter(|path| !path.as_os_str().is_empty())
}

/// Fallback when there is no better directory: `/`, on Windows the system drive.
pub fn root_dir() -> std::path::PathBuf {
    if cfg!(windows) {
        let mut drive = std::env::var_os("SystemDrive").unwrap_or_else(|| "C:".into());
        drive.push("\\");
        drive.into()
    } else {
        "/".into()
    }
}

/// Whether joining `name` to a directory leads to an entry right in it. On Windows this also
/// excludes backslashes and drives: joining `C:name` would replace the whole path.
pub fn is_single_name(name: &std::ffi::OsStr) -> bool {
    use std::path::Component;
    let mut components = std::path::Path::new(name).components();
    matches!((components.next(), components.next()), (Some(Component::Normal(only)), None) if only == name)
}

/// Creates `link` with the text `target` and the type of the link described by `source`, whose
/// target need not exist (yet) next to the new link.
pub fn symlink_like(
    source: &std::fs::Metadata,
    target: impl AsRef<std::path::Path>,
    link: impl AsRef<std::path::Path>,
) -> std::io::Result<()> {
    #[cfg(windows)]
    let directory = is_directory_link(source);
    #[cfg(not(windows))]
    let directory = source.is_dir();
    symlink_typed(target, link, directory)
}

/// Links created before their target are links to files on Windows; those which turned out to
/// lead to a directory are created again. Returns the links that could not be.
pub fn fix_link_types(links: Vec<std::path::PathBuf>) -> Vec<(std::path::PathBuf, std::io::Error)> {
    #[cfg(not(windows))]
    {
        drop(links);
        Vec::new()
    }
    #[cfg(windows)]
    {
        let mut failed = Vec::new();
        let mut waiting = links;
        // A link may lead through another one, so continue as long as something changes.
        loop {
            let before = waiting.len();
            waiting.retain(|link| {
                let Ok(metadata) = std::fs::symlink_metadata(link) else { return false };
                if !metadata.file_type().is_symlink() || is_directory_link(&metadata) {
                    return false;
                }
                let Ok(target) = std::fs::read_link(link) else { return false };
                if !leads_to_directory(&target, link) {
                    return true;
                }
                if let Err(error) = std::fs::remove_file(link).and_then(|()| symlink_typed(&target, link, true)) {
                    failed.push((link.clone(), error));
                }
                false
            });
            if waiting.is_empty() || waiting.len() == before {
                return failed;
            }
        }
    }
}

/// Whether the open file is still what is at `path`: it may have been renamed and something else
/// put there.
pub fn is_at(file: &std::fs::File, path: &std::path::Path) -> bool {
    let same = |(own, there): ((u64, u64), (u64, u64))| own == there && own.1 != 0;
    if open_file_identity(file).ok().zip(file_identity(path).ok()).is_some_and(same) {
        return true;
    }
    // Some network file systems do not tell files from each other.
    let state = |metadata: std::fs::Metadata| (metadata.len(), metadata.modified().ok(), metadata.created().ok());
    let there = std::fs::symlink_metadata(path).ok().map(state);
    there.is_some() && there == file.metadata().ok().map(state)
}

/// Gives a complete temporary file its name. Unless `replace`, fails when something has appeared
/// there meanwhile. Shared storage of Android can neither rename without replacing nor make hard
/// links, so the name is first taken by an empty file.
pub fn put_in_place(part: &std::path::Path, path: &std::path::Path, replace: bool) -> std::io::Result<()> {
    if !replace {
        std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    }
    std::fs::rename(part, path).inspect_err(|_| {
        if !replace {
            let _ = std::fs::remove_file(path);
        }
    })
}

/// Removes a file or a symbolic link. Windows has directory links and junctions, which only
/// `remove_dir` can delete; it never touches their target.
pub fn remove_file(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    if std::fs::symlink_metadata(path).is_ok_and(|metadata| is_directory_link(&metadata)) {
        return std::fs::remove_dir(path);
    }
    even_read_only(path, std::fs::remove_file(path), |path| std::fs::remove_file(path))
}

/// Removes an empty directory.
pub fn remove_dir(path: &std::path::Path) -> std::io::Result<()> {
    even_read_only(path, std::fs::remove_dir(path), |path| std::fs::remove_dir(path))
}

/// Windows refuses to delete what is marked as read-only, which `remove_dir_all` ignores as well.
fn even_read_only(
    path: &std::path::Path,
    result: std::io::Result<()>,
    again: impl Fn(&std::path::Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if cfg!(not(windows)) || !matches!(&result, Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied) {
        return result;
    }
    let Ok(metadata) = std::fs::symlink_metadata(path) else { return result };
    let old = metadata.permissions();
    if !old.readonly() {
        return result;
    }
    let mut writable = old.clone();
    #[allow(clippy::permissions_set_readonly_false)]
    writable.set_readonly(false);
    std::fs::set_permissions(path, writable)?;
    again(path).inspect_err(|_| {
        let _ = std::fs::set_permissions(path, old);
    })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn hostile_names_are_rejected() {
        for bad in ["", "a:b", r"..\x", "a/b", "NUL", "nul.txt", "Com1.log", "x.", "x ", "a?b", "a\tb"] {
            assert!(!is_valid_name(bad), "{bad:?}");
        }
        for good in ["a.txt", ".gitignore", "Příliš žluťoučký", "console", "com", "com12"] {
            assert!(is_valid_name(good), "{good:?}");
        }
    }

    #[test]
    fn canonical_paths_have_no_verbatim_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let path = canonicalize(temp.path()).unwrap();
        assert!(!path.to_string_lossy().starts_with(r"\\?\"), "{path:?}");
        assert!(path.is_dir());
        assert_eq!(canonicalize(Path::new(r"C:\")).unwrap(), Path::new(r"C:\"));
    }

    #[test]
    fn identity_distinguishes_files() {
        let temp = tempfile::tempdir().unwrap();
        let (a, b) = (temp.path().join("a"), temp.path().join("b"));
        std::fs::write(&a, "1").unwrap();
        std::fs::write(&b, "1").unwrap();
        assert!(!same_file(&a, &b));
        assert!(same_file(&a, &temp.path().join("A")));
    }

    #[test]
    fn link_target_is_resolved_from_the_directory_of_the_link() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("a/b")).unwrap();
        std::fs::write(temp.path().join("a/file"), "x").unwrap();
        assert!(leads_to_directory(Path::new("b"), &temp.path().join("a/link")));
        assert!(leads_to_directory(Path::new("../a/b"), &temp.path().join("a/link")));
        assert!(!leads_to_directory(Path::new("b"), &temp.path().join("link")));
        assert!(!leads_to_directory(Path::new("file"), &temp.path().join("a/link")));
    }

    #[test]
    fn links_to_later_directories_are_corrected() {
        let temp = tempfile::tempdir().unwrap();
        let path = |name: &str| temp.path().join(name);
        // `outer` leads through `inner`, which is corrected only after it.
        if !test_symlink("inner", path("outer")) || !test_symlink("dir", path("inner")) {
            return;
        }
        assert!(test_symlink("nothing", path("broken")));
        std::fs::create_dir(path("dir")).unwrap();
        std::fs::write(path("dir/x"), "x").unwrap();
        assert!(fix_link_types(vec![path("outer"), path("inner"), path("broken")]).is_empty());
        assert_eq!(std::fs::read(path("outer/x")).unwrap(), b"x");
        assert_eq!(std::fs::read_link(path("broken")).unwrap(), Path::new("nothing"));
    }

    #[test]
    fn running_process_is_detected() {
        assert!(process_exists(&std::process::id().to_string()));
        assert!(!process_exists("x"));
    }
}

/// Makes C libraries treat names as UTF-8 in this thread even when the user's locale is not
/// UTF-8 (`LANG=C`); libarchive would lose names with other than ASCII characters.
/// Android sets the locale when the library is loaded, Windows uses UTF-16 names.
pub fn ensure_utf8_locale() {
    #[cfg(target_os = "linux")]
    unsafe {
        let codeset = std::ffi::CStr::from_ptr(libc::nl_langinfo(libc::CODESET));
        if codeset.to_bytes() == b"UTF-8" {
            return;
        }
        // One object for the whole process; it is never freed.
        static LOCALE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let locale = *LOCALE
            .get_or_init(|| libc::newlocale(libc::LC_CTYPE_MASK, c"C.UTF-8".as_ptr(), std::ptr::null_mut()) as usize);
        if locale != 0 {
            libc::uselocale(locale as libc::locale_t);
        }
    }
}

/// Creates a symlink in a test. False where the system does not allow it: Windows without
/// developer mode, Wine, which only pretends to have created it, and Android's shared storage.
/// `SALAMANDER_TEST_SYMLINKS` makes that a failure, so the tests cannot be skipped unnoticed.
#[cfg(test)]
pub fn test_symlink(target: impl AsRef<std::path::Path>, link: impl AsRef<std::path::Path>) -> bool {
    let link = link.as_ref();
    let created = symlink(target, link).is_ok()
        && std::fs::symlink_metadata(link).is_ok_and(|metadata| metadata.file_type().is_symlink());
    let required = cfg!(target_os = "linux") || std::env::var_os("SALAMANDER_TEST_SYMLINKS").is_some();
    assert!(created || !required, "{link:?} was not created");
    created
}
