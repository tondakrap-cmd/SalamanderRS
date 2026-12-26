//! Archives through libarchive: browsing as directories, extracting, creating and
//! modifying (add/delete by rewriting into a temporary archive).
//!
//! Supports reading everything libarchive knows (zip, tar.*, 7z, rar, iso, cpio, deb, …)
//! and writing tar, zip, 7z and cpio with the common compression filters.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::raw::{c_char, c_int, c_long, c_uint, c_void};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::model::{EntryKind, OpError};
use crate::overwritten;
use crate::portable::{self, MetadataExt, OsStrExt, OsStringExt};
use crate::sys;

#[repr(C)]
struct RawArchive {
    _private: [u8; 0],
}

#[repr(C)]
struct RawEntry {
    _private: [u8; 0],
}

const ARCHIVE_EOF: c_int = 1;
const ARCHIVE_OK: c_int = 0;
const ARCHIVE_WARN: c_int = -20;
const ARCHIVE_FATAL: c_int = -30;

const AE_IFMT: u32 = 0o170000;
const AE_IFREG: u32 = 0o100000;
const AE_IFDIR: u32 = 0o040000;
const AE_IFLNK: u32 = 0o120000;

const FORMAT_FAMILY_MASK: c_int = 0xff0000;
const FORMAT_CPIO: c_int = 0x10000;
const FORMAT_TAR: c_int = 0x30000;
const FORMAT_TAR_PAX_RESTRICTED: c_int = 0x30003;
const FORMAT_ZIP: c_int = 0x50000;
const FORMAT_7ZIP: c_int = 0xE0000;

const FILTER_NONE: c_int = 0;
const FILTER_GZIP: c_int = 1;
const FILTER_BZIP2: c_int = 2;
const FILTER_LZMA: c_int = 5;
const FILTER_XZ: c_int = 6;
const FILTER_LZIP: c_int = 9;
const FILTER_LZ4: c_int = 13;
const FILTER_ZSTD: c_int = 14;

extern "C" {
    fn archive_read_new() -> *mut RawArchive;
    fn archive_read_support_filter_all(archive: *mut RawArchive) -> c_int;
    fn archive_read_support_format_all(archive: *mut RawArchive) -> c_int;
    fn archive_read_next_header(archive: *mut RawArchive, entry: *mut *mut RawEntry) -> c_int;
    fn archive_read_data(archive: *mut RawArchive, buffer: *mut c_void, size: usize) -> isize;
    fn archive_read_set_seek_callback(archive: *mut RawArchive, seek: SeekCallback) -> c_int;
    fn archive_read_open2(
        archive: *mut RawArchive,
        data: *mut c_void,
        open: Option<PlainCallback>,
        read: ReadCallback,
        skip: Option<SkipCallback>,
        close: Option<PlainCallback>,
    ) -> c_int;
    fn archive_set_error(archive: *mut RawArchive, number: c_int, format: *const c_char, ...);
    fn archive_read_free(archive: *mut RawArchive) -> c_int;
    fn archive_format(archive: *mut RawArchive) -> c_int;
    fn archive_format_name(archive: *mut RawArchive) -> *const c_char;
    fn archive_filter_count(archive: *mut RawArchive) -> c_int;
    fn archive_filter_code(archive: *mut RawArchive, index: c_int) -> c_int;
    fn archive_filter_name(archive: *mut RawArchive, index: c_int) -> *const c_char;
    fn archive_error_string(archive: *mut RawArchive) -> *const c_char;

    fn archive_write_new() -> *mut RawArchive;
    fn archive_write_set_format(archive: *mut RawArchive, code: c_int) -> c_int;
    fn archive_read_set_format_option(
        archive: *mut RawArchive,
        module: *const c_char,
        option: *const c_char,
        value: *const c_char,
    ) -> c_int;
    fn archive_write_set_format_option(
        archive: *mut RawArchive,
        module: *const c_char,
        option: *const c_char,
        value: *const c_char,
    ) -> c_int;
    fn archive_write_add_filter(archive: *mut RawArchive, code: c_int) -> c_int;
    fn archive_write_set_bytes_in_last_block(archive: *mut RawArchive, bytes: c_int) -> c_int;
    fn archive_write_open(
        archive: *mut RawArchive,
        data: *mut c_void,
        open: Option<PlainCallback>,
        write: WriteCallback,
        close: Option<PlainCallback>,
    ) -> c_int;
    fn archive_write_header(archive: *mut RawArchive, entry: *mut RawEntry) -> c_int;
    fn archive_write_data(archive: *mut RawArchive, buffer: *const c_void, size: usize) -> isize;
    fn archive_write_finish_entry(archive: *mut RawArchive) -> c_int;
    fn archive_write_close(archive: *mut RawArchive) -> c_int;
    fn archive_write_free(archive: *mut RawArchive) -> c_int;

    fn archive_entry_new() -> *mut RawEntry;
    fn archive_entry_free(entry: *mut RawEntry);
    fn archive_entry_pathname(entry: *mut RawEntry) -> *const c_char;
    fn archive_entry_size(entry: *mut RawEntry) -> i64;
    fn archive_entry_mtime(entry: *mut RawEntry) -> Seconds;
    fn archive_entry_mtime_nsec(entry: *mut RawEntry) -> c_long;
    fn archive_entry_mtime_is_set(entry: *mut RawEntry) -> c_int;
    fn archive_entry_filetype(entry: *mut RawEntry) -> Mode;
    fn archive_entry_perm(entry: *mut RawEntry) -> Mode;
    fn archive_entry_uname(entry: *mut RawEntry) -> *const c_char;
    fn archive_entry_gname(entry: *mut RawEntry) -> *const c_char;
    fn archive_entry_uid(entry: *mut RawEntry) -> i64;
    fn archive_entry_gid(entry: *mut RawEntry) -> i64;
    fn archive_entry_symlink(entry: *mut RawEntry) -> *const c_char;
    fn archive_entry_hardlink(entry: *mut RawEntry) -> *const c_char;
    fn archive_entry_is_encrypted(entry: *mut RawEntry) -> c_int;
    fn archive_entry_set_size(entry: *mut RawEntry, size: i64);
    fn archive_entry_set_filetype(entry: *mut RawEntry, kind: c_uint);
    fn archive_entry_set_perm(entry: *mut RawEntry, perm: Mode);
    fn archive_entry_set_mtime(entry: *mut RawEntry, seconds: Seconds, nanos: c_long);
    fn archive_entry_set_uid(entry: *mut RawEntry, uid: i64);
    fn archive_entry_set_gid(entry: *mut RawEntry, gid: i64);
}

/// `mode_t` in the libarchive ABI.
#[cfg(unix)]
type Mode = libc::mode_t;
#[cfg(windows)]
type Mode = u16;
#[cfg(unix)]
type Seconds = libc::time_t;
#[cfg(windows)]
type Seconds = i64;

/// On Unix, member names are the raw bytes of file names. On Windows the plain functions use
/// the ANSI code page, so names go through the UTF-8 variants.
#[cfg(unix)]
mod names {
    pub(super) use super::{
        archive_entry_gname as gname, archive_entry_hardlink as hardlink, archive_entry_pathname as pathname,
        archive_entry_symlink as symlink, archive_entry_uname as uname,
    };
    use super::*;

    extern "C" {
        #[link_name = "archive_entry_set_pathname"]
        pub fn set_pathname(entry: *mut RawEntry, path: *const c_char);
        #[link_name = "archive_entry_set_symlink"]
        pub fn set_symlink(entry: *mut RawEntry, target: *const c_char);
        #[link_name = "archive_entry_set_uname"]
        pub fn set_uname(entry: *mut RawEntry, name: *const c_char);
        #[link_name = "archive_entry_set_gname"]
        pub fn set_gname(entry: *mut RawEntry, name: *const c_char);
    }

    /// Names read from an archive can be written as they are.
    pub unsafe fn prepare_copy(_entry: *mut RawEntry) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(windows)]
mod names {
    use super::*;

    extern "C" {
        fn archive_entry_pathname_utf8(entry: *mut RawEntry) -> *const c_char;
        fn archive_entry_symlink_utf8(entry: *mut RawEntry) -> *const c_char;
        fn archive_entry_hardlink_utf8(entry: *mut RawEntry) -> *const c_char;
        fn archive_entry_uname_utf8(entry: *mut RawEntry) -> *const c_char;
        fn archive_entry_gname_utf8(entry: *mut RawEntry) -> *const c_char;
        fn archive_entry_copy_pathname_w(entry: *mut RawEntry, name: *const u16);
        fn archive_entry_copy_symlink_w(entry: *mut RawEntry, name: *const u16);
        fn archive_entry_copy_hardlink_w(entry: *mut RawEntry, name: *const u16);
        fn archive_entry_copy_uname_w(entry: *mut RawEntry, name: *const u16);
        fn archive_entry_copy_gname_w(entry: *mut RawEntry, name: *const u16);
    }

    type Get = unsafe extern "C" fn(*mut RawEntry) -> *const c_char;
    type Set = unsafe extern "C" fn(*mut RawEntry, *const u16);

    /// Names are always set as UTF-16. libarchive converts any other form through the local
    /// code page and silently stores an empty name when that is not possible.
    unsafe fn set(entry: *mut RawEntry, name: *const c_char, setter: Set) {
        let name = CStr::from_ptr(name).to_string_lossy().into_owned();
        setter(entry, portable::wide(OsStr::new(&name)).as_ptr());
    }

    pub unsafe fn set_pathname(entry: *mut RawEntry, name: *const c_char) {
        set(entry, name, archive_entry_copy_pathname_w);
    }

    pub unsafe fn set_symlink(entry: *mut RawEntry, name: *const c_char) {
        set(entry, name, archive_entry_copy_symlink_w);
    }

    pub unsafe fn set_uname(entry: *mut RawEntry, name: *const c_char) {
        set(entry, name, archive_entry_copy_uname_w);
    }

    pub unsafe fn set_gname(entry: *mut RawEntry, name: *const c_char) {
        set(entry, name, archive_entry_copy_gname_w);
    }

    /// Makes the names of an entry read from an archive writable, see [`set`].
    pub unsafe fn prepare_copy(entry: *mut RawEntry) -> Result<(), String> {
        let names: [(Get, Get, Set); 5] = [
            (archive_entry_pathname_utf8, archive_entry_pathname, archive_entry_copy_pathname_w),
            (archive_entry_symlink_utf8, archive_entry_symlink, archive_entry_copy_symlink_w),
            (archive_entry_hardlink_utf8, archive_entry_hardlink, archive_entry_copy_hardlink_w),
            (archive_entry_uname_utf8, archive_entry_uname, archive_entry_copy_uname_w),
            (archive_entry_gname_utf8, archive_entry_gname, archive_entry_copy_gname_w),
        ];
        for (index, (utf8, raw, setter)) in names.into_iter().enumerate() {
            let name = utf8(entry);
            if !name.is_null() {
                if *name != 0 {
                    set(entry, name, setter);
                }
            } else if index == 0 || !raw(entry).is_null() {
                return Err("archiv obsahuje jména, která nelze převést; nebyl změněn".to_owned());
            }
        }
        Ok(())
    }

    /// Names without a UTF-8 form (old archives in a local code page) are shown as they are.
    unsafe fn or(utf8: *const c_char, raw: impl FnOnce() -> *const c_char) -> *const c_char {
        if utf8.is_null() { raw() } else { utf8 }
    }

    pub unsafe fn pathname(entry: *mut RawEntry) -> *const c_char {
        or(archive_entry_pathname_utf8(entry), || archive_entry_pathname(entry))
    }

    pub unsafe fn symlink(entry: *mut RawEntry) -> *const c_char {
        or(archive_entry_symlink_utf8(entry), || archive_entry_symlink(entry))
    }

    pub unsafe fn hardlink(entry: *mut RawEntry) -> *const c_char {
        or(archive_entry_hardlink_utf8(entry), || archive_entry_hardlink(entry))
    }

    pub unsafe fn uname(entry: *mut RawEntry) -> *const c_char {
        or(archive_entry_uname_utf8(entry), || archive_entry_uname(entry))
    }

    pub unsafe fn gname(entry: *mut RawEntry) -> *const c_char {
        or(archive_entry_gname_utf8(entry), || archive_entry_gname(entry))
    }
}

/// Member name with `/` separators, as archives store it on every system.
fn member_name(path: &Path) -> Vec<u8> {
    let mut bytes = path.as_os_str().as_bytes().to_vec();
    if cfg!(windows) {
        bytes.iter_mut().filter(|byte| **byte == b'\\').for_each(|byte| *byte = b'/');
    }
    bytes
}

fn c_string(bytes: &[u8]) -> Result<CString, String> {
    CString::new(bytes).map_err(|_| "cesta obsahuje NUL".to_owned())
}

/// Copies a possibly-null C string.
unsafe fn opt_bytes(pointer: *const c_char) -> Option<Vec<u8>> {
    (!pointer.is_null()).then(|| CStr::from_ptr(pointer).to_bytes().to_vec())
}

fn error_of(archive: *mut RawArchive) -> String {
    unsafe { opt_bytes(archive_error_string(archive)) }
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_else(|| "neznámá chyba libarchive".to_owned())
}

type PlainCallback = unsafe extern "C" fn(*mut RawArchive, *mut c_void) -> c_int;
type ReadCallback = unsafe extern "C" fn(*mut RawArchive, *mut c_void, *mut *const c_void) -> isize;
type SkipCallback = unsafe extern "C" fn(*mut RawArchive, *mut c_void, i64) -> i64;
type SeekCallback = unsafe extern "C" fn(*mut RawArchive, *mut c_void, i64, c_int) -> i64;
type WriteCallback = unsafe extern "C" fn(*mut RawArchive, *mut c_void, *const c_void, usize) -> isize;

/// The file of an archive. On Windows, libarchive would open it so that every program started
/// meanwhile (`ssh`, `curl`) inherits it and the archive cannot be replaced until that ends.
struct Stream {
    file: File,
    buffer: Vec<u8>,
}

impl Stream {
    fn new(file: File, buffer: usize) -> Box<Stream> {
        Box::new(Stream { file, buffer: vec![0; buffer] })
    }
}

unsafe fn stream_failed(archive: *mut RawArchive, error: &io::Error) {
    let text = CString::new(error.to_string()).unwrap_or_default();
    archive_set_error(archive, error.raw_os_error().unwrap_or(-1), c"%s".as_ptr(), text.as_ptr());
}

unsafe extern "C" fn stream_read(archive: *mut RawArchive, stream: *mut c_void, data: *mut *const c_void) -> isize {
    let stream = &mut *stream.cast::<Stream>();
    *data = stream.buffer.as_ptr().cast();
    loop {
        match stream.file.read(&mut stream.buffer) {
            Ok(read) => return read as isize,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                stream_failed(archive, &error);
                return ARCHIVE_FATAL as isize;
            }
        }
    }
}

unsafe extern "C" fn stream_seek(archive: *mut RawArchive, stream: *mut c_void, offset: i64, whence: c_int) -> i64 {
    // SEEK_SET, SEEK_CUR and SEEK_END have these values everywhere.
    let position = match whence {
        0 => io::SeekFrom::Start(offset as u64),
        1 => io::SeekFrom::Current(offset),
        _ => io::SeekFrom::End(offset),
    };
    match (*stream.cast::<Stream>()).file.seek(position) {
        Ok(position) => position as i64,
        Err(error) => {
            stream_failed(archive, &error);
            i64::from(ARCHIVE_FATAL)
        }
    }
}

/// Skips nothing when the file cannot seek; libarchive then reads instead.
unsafe extern "C" fn stream_skip(_archive: *mut RawArchive, stream: *mut c_void, request: i64) -> i64 {
    match (*stream.cast::<Stream>()).file.seek(io::SeekFrom::Current(request)) {
        Ok(_) => request,
        Err(_) => 0,
    }
}

unsafe extern "C" fn stream_write(archive: *mut RawArchive, stream: *mut c_void, data: *const c_void, size: usize) -> isize {
    match (*stream.cast::<Stream>()).file.write_all(std::slice::from_raw_parts(data.cast(), size)) {
        Ok(()) => size as isize,
        Err(error) => {
            stream_failed(archive, &error);
            -1
        }
    }
}

/// The stream is used until the archive is freed.
struct Reader(*mut RawArchive, #[allow(dead_code)] Box<Stream>);

impl Reader {
    fn open(path: &Path) -> Result<Reader, String> {
        portable::ensure_utf8_locale();
        let stream = Stream::new(File::open(path).map_err(|error| error.to_string())?, 64 * 1024);
        let mut reader = Reader(unsafe { archive_read_new() }, stream);
        if reader.0.is_null() {
            return Err("libarchive: nedostatek paměti".to_owned());
        }
        unsafe {
            archive_read_support_filter_all(reader.0);
            archive_read_support_format_all(reader.0);
            if cfg!(windows) {
                // These formats do not say how names are encoded; they mostly come from Unix.
                for module in [c"tar", c"cpio"] {
                    archive_read_set_format_option(reader.0, module.as_ptr(), c"hdrcharset".as_ptr(), c"UTF-8".as_ptr());
                }
            }
            let stream: *mut Stream = &mut *reader.1;
            archive_read_set_seek_callback(reader.0, stream_seek);
            if archive_read_open2(reader.0, stream.cast(), None, stream_read, Some(stream_skip), None) != ARCHIVE_OK {
                return Err(error_of(reader.0));
            }
        }
        Ok(reader)
    }

    /// Next entry header; the pointer stays valid until the next call.
    fn next(&mut self) -> Result<Option<*mut RawEntry>, String> {
        let mut entry = std::ptr::null_mut();
        match unsafe { archive_read_next_header(self.0, &mut entry) } {
            ARCHIVE_EOF => Ok(None),
            ARCHIVE_OK | ARCHIVE_WARN => Ok(Some(entry)),
            _ => Err(error_of(self.0)),
        }
    }

    fn read(&mut self, buffer: &mut [u8]) -> Result<usize, String> {
        let read = unsafe { archive_read_data(self.0, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read >= 0 {
            Ok(read as usize)
        } else {
            Err(error_of(self.0))
        }
    }

    fn format_description(&self) -> String {
        let mut text = unsafe { opt_bytes(archive_format_name(self.0)) }
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        for index in 0..unsafe { archive_filter_count(self.0) } {
            if unsafe { archive_filter_code(self.0, index) } == FILTER_NONE {
                continue;
            }
            if let Some(name) = unsafe { opt_bytes(archive_filter_name(self.0, index)) } {
                text.push_str(" + ");
                text.push_str(&String::from_utf8_lossy(&name));
            }
        }
        text
    }

    fn write_format(&self) -> Option<WriteFormat> {
        let format = unsafe { archive_format(self.0) };
        let format = match format & FORMAT_FAMILY_MASK {
            // libarchive reports the variant of the last member only. This one equals the old
            // ustar where that is enough and adds headers for other names and large files.
            FORMAT_TAR => FORMAT_TAR_PAX_RESTRICTED,
            FORMAT_CPIO => format,
            FORMAT_ZIP => FORMAT_ZIP,
            FORMAT_7ZIP => FORMAT_7ZIP,
            _ => return None,
        };
        let mut filters = Vec::new();
        for index in 0..unsafe { archive_filter_count(self.0) } {
            match unsafe { archive_filter_code(self.0, index) } {
                FILTER_NONE => {}
                code @ (FILTER_GZIP | FILTER_BZIP2 | FILTER_LZMA | FILTER_XZ | FILTER_LZIP
                | FILTER_LZ4 | FILTER_ZSTD) => filters.push(code),
                _ => return None,
            }
        }
        Some(WriteFormat { format, filters })
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        unsafe {
            archive_read_free(self.0);
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WriteFormat {
    format: c_int,
    filters: Vec<c_int>,
}

struct Writer {
    raw: *mut RawArchive,
    /// Used until the archive is freed.
    stream: Box<Stream>,
    closed: bool,
}

impl Writer {
    fn create(path: &Path, format: &WriteFormat) -> Result<Writer, String> {
        portable::ensure_utf8_locale();
        // First, because without the writer nothing would free what libarchive allocates.
        let stream = Stream::new(File::create(path).map_err(|error| error.to_string())?, 0);
        let mut writer = Writer { raw: unsafe { archive_write_new() }, stream, closed: false };
        if writer.raw.is_null() {
            return Err("libarchive: nedostatek paměti".to_owned());
        }
        unsafe {
            if archive_write_set_format(writer.raw, format.format) != ARCHIVE_OK {
                return Err(error_of(writer.raw));
            }
            if cfg!(windows) {
                // Not the local code page. Formats without the option (7z) are always Unicode.
                archive_write_set_format_option(writer.raw, std::ptr::null(), c"hdrcharset".as_ptr(), c"UTF-8".as_ptr());
            }
            for filter in &format.filters {
                if archive_write_add_filter(writer.raw, *filter) != ARCHIVE_OK {
                    return Err(error_of(writer.raw));
                }
            }
            // Files, unlike tapes, are not padded.
            archive_write_set_bytes_in_last_block(writer.raw, 1);
            let stream: *mut Stream = &mut *writer.stream;
            if archive_write_open(writer.raw, stream.cast(), None, stream_write, None) != ARCHIVE_OK {
                return Err(error_of(writer.raw));
            }
        }
        Ok(writer)
    }

    fn header(&mut self, entry: *mut RawEntry) -> Result<(), String> {
        match unsafe { archive_write_header(self.raw, entry) } {
            ARCHIVE_OK | ARCHIVE_WARN => Ok(()),
            _ => Err(error_of(self.raw)),
        }
    }

    fn data(&mut self, data: &[u8]) -> Result<(), String> {
        let mut rest = data;
        while !rest.is_empty() {
            let written = unsafe { archive_write_data(self.raw, rest.as_ptr().cast(), rest.len()) };
            if written <= 0 {
                return Err(error_of(self.raw));
            }
            rest = &rest[written as usize..];
        }
        Ok(())
    }

    fn finish_entry(&mut self) -> Result<(), String> {
        match unsafe { archive_write_finish_entry(self.raw) } {
            ARCHIVE_OK | ARCHIVE_WARN => Ok(()),
            _ => Err(error_of(self.raw)),
        }
    }

    fn close(mut self) -> Result<(), String> {
        self.closed = true;
        match unsafe { archive_write_close(self.raw) } {
            ARCHIVE_OK | ARCHIVE_WARN => Ok(()),
            _ => Err(error_of(self.raw)),
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        unsafe {
            if !self.closed {
                archive_write_close(self.raw);
            }
            archive_write_free(self.raw);
        }
    }
}

/// Owned `archive_entry` for writing new members.
struct NewEntry(*mut RawEntry);

impl NewEntry {
    fn new() -> NewEntry {
        NewEntry(unsafe { archive_entry_new() })
    }
}

impl Drop for NewEntry {
    fn drop(&mut self) {
        unsafe { archive_entry_free(self.0) }
    }
}

#[derive(Clone, Debug)]
pub struct ArchEntry {
    /// Normalized inner path without leading `/` or `./`.
    pub path: PathBuf,
    pub kind: EntryKind,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// File type and permission bits.
    pub mode: u32,
    pub owner: String,
    pub group: String,
    pub link_target: Option<PathBuf>,
    pub encrypted: bool,
    /// The stored path contained `..` and must never be extracted.
    pub unsafe_path: bool,
}

/// Turns a stored member name into a relative path of normal components.
fn normalize(bytes: &[u8]) -> (PathBuf, bool) {
    let raw = PathBuf::from(OsString::from_vec(bytes.to_vec()));
    let mut path = PathBuf::new();
    let mut unsafe_path = false;
    for component in raw.components() {
        match component {
            Component::Normal(part) => path.push(part),
            Component::ParentDir => unsafe_path = true,
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    (path, unsafe_path)
}

fn entry_info(entry: *mut RawEntry) -> ArchEntry {
    unsafe {
        let (path, unsafe_path) = normalize(&opt_bytes(names::pathname(entry)).unwrap_or_default());
        let file_type = u32::from(archive_entry_filetype(entry)) & AE_IFMT;
        let hardlink = opt_bytes(names::hardlink(entry));
        let kind = match file_type {
            AE_IFDIR => EntryKind::Directory,
            AE_IFLNK => EntryKind::Symlink,
            AE_IFREG => EntryKind::File,
            0 if hardlink.is_some() => EntryKind::File,
            _ => EntryKind::Other,
        };
        let modified = (archive_entry_mtime_is_set(entry) != 0).then(|| {
            let seconds = archive_entry_mtime(entry);
            let nanos = archive_entry_mtime_nsec(entry).clamp(0, 999_999_999) as u32;
            if seconds >= 0 {
                UNIX_EPOCH + Duration::new(seconds as u64, nanos)
            } else {
                UNIX_EPOCH - Duration::from_secs((seconds as i64).unsigned_abs())
            }
        });
        let name = |pointer: *const c_char, id: i64| {
            opt_bytes(pointer)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_else(|| id.to_string())
        };
        ArchEntry {
            kind,
            size: u64::try_from(archive_entry_size(entry)).unwrap_or(0),
            modified,
            mode: (if file_type == 0 { AE_IFREG } else { file_type }) | (u32::from(archive_entry_perm(entry)) & 0o7777),
            owner: name(names::uname(entry), archive_entry_uid(entry)),
            group: name(names::gname(entry), archive_entry_gid(entry)),
            link_target: opt_bytes(names::symlink(entry))
                .map(|bytes| PathBuf::from(OsString::from_vec(bytes))),
            encrypted: archive_entry_is_encrypted(entry) != 0,
            unsafe_path,
            path,
        }
    }
}

pub struct Index {
    pub entries: Vec<ArchEntry>,
    /// Human readable format, e.g. "POSIX pax interchange format + gzip".
    pub format: String,
    /// `None` for formats libarchive cannot write (rar, iso, …).
    pub write_format: Option<WriteFormat>,
}

impl Index {
    pub fn is_writable(&self) -> bool {
        self.write_format.is_some()
    }

    /// Direct children of `inner`, synthesizing directories that only exist implicitly
    /// as path prefixes. `None` when `inner` is not a directory in the archive.
    pub fn children(&self, inner: &Path) -> Option<Vec<ArchEntry>> {
        let mut children: BTreeMap<OsString, ArchEntry> = BTreeMap::new();
        let mut exists = inner.as_os_str().is_empty();
        for entry in &self.entries {
            if entry.path == inner {
                exists |= entry.kind == EntryKind::Directory;
                continue;
            }
            let Ok(rest) = entry.path.strip_prefix(inner) else {
                continue;
            };
            let mut components = rest.components();
            let Some(first) = components.next() else {
                continue;
            };
            exists = true;
            let name = first.as_os_str().to_owned();
            if components.next().is_none() {
                children.insert(name, entry.clone());
            } else {
                children.entry(name.clone()).or_insert_with(|| ArchEntry {
                    path: inner.join(&name),
                    kind: EntryKind::Directory,
                    size: 0,
                    modified: None,
                    mode: AE_IFDIR | 0o755,
                    owner: String::new(),
                    group: String::new(),
                    link_target: None,
                    encrypted: false,
                    unsafe_path: false,
                });
            }
        }
        exists.then(|| children.into_values().collect())
    }

    pub fn contains(&self, inner: &Path) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.path == inner || entry.path.starts_with(inner))
    }
}

/// The preview reads every archive the cursor stops at.
const CACHE_LIMIT: usize = 32;

type CacheEntry = (SystemTime, u64, Arc<Index>);

fn cache() -> &'static Mutex<HashMap<PathBuf, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Reads (or returns the cached) list of members; the cache is keyed by mtime and size.
pub fn index(path: &Path) -> Result<Arc<Index>, String> {
    let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
    let stamp = (metadata.modified().unwrap_or(UNIX_EPOCH), metadata.len());
    if let Some((modified, size, index)) = cache().lock().unwrap().get(path) {
        if (*modified, *size) == stamp {
            return Ok(Arc::clone(index));
        }
    }
    let mut reader = Reader::open(path)?;
    let mut entries = Vec::new();
    let mut description = None;
    while let Some(entry) = reader.next()? {
        if description.is_none() {
            // Format and filters are only known after the first header.
            description = Some((reader.format_description(), reader.write_format()));
        }
        let info = entry_info(entry);
        if !info.path.as_os_str().is_empty() {
            entries.push(info);
        }
    }
    let (format, write_format) = description
        .unwrap_or_else(|| (reader.format_description(), reader.write_format()));
    let index = Arc::new(Index {
        entries,
        format,
        write_format,
    });
    let mut cache = cache().lock().unwrap();
    if cache.len() >= CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (stamp.0, stamp.1, Arc::clone(&index)));
    Ok(index)
}

const EXTENSIONS: &[&str] = &[
    ".zip", ".jar", ".war", ".apk", ".7z", ".tar", ".tgz", ".tbz", ".tbz2", ".txz", ".tzst",
    ".tlz", ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz", ".tar.lzma", ".tar.lz4",
    ".rar", ".iso", ".cpio", ".deb", ".rpm", ".cab", ".xar",
];

pub fn looks_like_archive(path: &Path) -> bool {
    path.file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .is_some_and(|name| EXTENSIONS.iter().any(|extension| name.ends_with(extension)))
}

/// Splits a virtual path like `/data/a.zip/dir/file` into the archive file and the inner
/// path, when one of its ancestors is an existing archive file.
pub fn split_virtual(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut candidate = path.to_path_buf();
    loop {
        if candidate.is_file() {
            return looks_like_archive(&candidate).then(|| {
                let inner = path.strip_prefix(&candidate).unwrap_or(Path::new("")).to_path_buf();
                (candidate, inner)
            });
        }
        if candidate.exists() || !candidate.pop() {
            return None;
        }
    }
}

fn selected(path: &Path, items: &[PathBuf]) -> bool {
    items.is_empty() || items.iter().any(|item| path == item || path.starts_with(item))
}

/// Rejects writes through symlinks or files placed by earlier members ("zip slip").
fn check_parents(dest: &Path, relative: &Path) -> Result<(), String> {
    let mut current = dest.to_path_buf();
    if let Some(parent) = relative.parent() {
        for component in parent.components() {
            current.push(component);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err("cesta vede přes symbolický odkaz".to_owned());
                }
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(format!("{} není adresář", current.to_string_lossy()));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    Ok(())
}

pub struct ExtractRequest<'a> {
    pub archive: &'a Path,
    /// Inner paths to extract (files or directory subtrees); empty means everything.
    pub items: &'a [PathBuf],
    /// Inner directory stripped from member paths, i.e. the panel's current directory.
    pub base: &'a Path,
    pub dest: &'a Path,
    pub overwrite: bool,
}

#[derive(Debug, Default)]
pub struct JobResult {
    pub done: u64,
    pub errors: Vec<OpError>,
    pub cancelled: bool,
    /// Stopped by the limit of [`extract_within`].
    pub over_limit: bool,
}

impl JobResult {
    fn fail(&mut self, source: impl Into<PathBuf>, target: Option<PathBuf>, error: impl Into<String>) {
        self.errors.push(OpError {
            source: source.into(),
            target,
            error: error.into(),
        });
    }
}

const OVER_LIMIT: &str = "rozbalená data jsou větší než povolený limit";

const NOT_THERE: &str = "rozpracovaný soubor mezitím někdo smazal, přejmenoval nebo nahradil, proto není úplný";

fn remove_existing(path: &Path, overwrite: bool) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            overwritten::anew(path);
            Ok(true)
        }
        Err(error) => Err(error.to_string()),
        Ok(_) if !overwrite => Err("cíl již existuje".to_owned()),
        Ok(metadata) if metadata.is_dir() => Err("cíl je adresář".to_owned()),
        Ok(_) => {
            portable::remove_file(path).map_err(|error| error.to_string())?;
            overwritten::note(path);
            Ok(true)
        }
    }
}

pub fn extract(request: &ExtractRequest, cancel: &AtomicBool, progress: &mut dyn FnMut(&Path)) -> JobResult {
    extract_within(request, u64::MAX, cancel, progress)
}

/// Like [`extract`], but ends before more than `limit` bytes are written. All the members count:
/// an archive can hold several of the same name, though its listing shows only the last one.
pub fn extract_within(
    request: &ExtractRequest,
    limit: u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    let mut remaining = limit;
    let mut over_limit = false;
    let mut result = JobResult::default();
    let mut reader = match Reader::open(request.archive) {
        Ok(reader) => reader,
        Err(error) => {
            result.fail(request.archive, None, error);
            return result;
        }
    };
    let mut buffer = vec![0u8; 256 * 1024];
    let mut directories: Vec<(PathBuf, u32, Option<SystemTime>)> = Vec::new();
    let mut links = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        let entry = match reader.next() {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) => {
                result.fail(request.archive, None, error);
                break;
            }
        };
        let info = entry_info(entry);
        if info.path.as_os_str().is_empty() || !selected(&info.path, request.items) {
            continue;
        }
        let source = request.archive.join(&info.path);
        if info.unsafe_path {
            result.fail(source, None, "cesta v archivu obsahuje „..“ — přeskočeno");
            continue;
        }
        let Ok(relative) = info.path.strip_prefix(request.base) else {
            continue;
        };
        if relative.as_os_str().is_empty() {
            continue;
        }
        let target = request.dest.join(relative);
        // On Windows "a:b" is an alternate stream and "NUL" a device, not a new file.
        if !relative.iter().all(|name| name.to_str().is_none_or(portable::is_valid_name)) {
            result.fail(source, Some(target), "jméno není v tomto systému povolené");
            continue;
        }
        if let Err(error) = check_parents(request.dest, relative) {
            result.fail(source, Some(target), error);
            continue;
        }
        progress(&info.path);
        if let Some(parent) = target.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                result.fail(source, Some(target), error.to_string());
                continue;
            }
        }
        let hardlink = unsafe { opt_bytes(names::hardlink(entry)) };
        let outcome: Result<(), String> = match info.kind {
            EntryKind::Directory => match fs::symlink_metadata(&target) {
                Ok(metadata) if metadata.is_dir() => {
                    overwritten::note(&target);
                    Ok(())
                }
                Ok(_) => Err("cíl existuje a není adresář".to_owned()),
                Err(_) => fs::create_dir(&target).map(|()| overwritten::anew(&target)).map_err(|error| error.to_string()),
            }
            .map(|()| directories.push((target.clone(), info.mode, info.modified))),
            EntryKind::Symlink => remove_existing(&target, request.overwrite).and_then(|_| {
                let link = info.link_target.clone().unwrap_or_default();
                portable::symlink(link, &target).map_err(|error| error.to_string())?;
                links.push(target.clone());
                Ok(())
            }),
            EntryKind::File if hardlink.is_some() => {
                let (link, _) = normalize(&hardlink.unwrap_or_default());
                match link.strip_prefix(request.base) {
                    Ok(link_relative) if !link_relative.as_os_str().is_empty() => {
                        remove_existing(&target, request.overwrite).and_then(|_| {
                            fs::hard_link(request.dest.join(link_relative), &target)
                                .map_err(|error| format!("pevný odkaz: {error}"))
                        })
                    }
                    _ => Err("pevný odkaz míří mimo rozbalovanou část".to_owned()),
                }
            }
            EntryKind::File if info.encrypted => {
                Err("položka je zašifrovaná (heslo není podporováno)".to_owned())
            }
            EntryKind::File if info.size > remaining => {
                over_limit = true;
                Err(OVER_LIMIT.to_owned())
            }
            EntryKind::File => remove_existing(&target, request.overwrite).and_then(|_| {
                let mut output = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(|error| error.to_string())?;
                let copied = loop {
                    if cancel.load(Ordering::Relaxed) {
                        break Err("zrušeno".to_owned());
                    }
                    match reader.read(&mut buffer) {
                        Ok(0) => break Ok(()),
                        // Not every format says the size beforehand.
                        Ok(read) if read as u64 > remaining => {
                            over_limit = true;
                            break Err(OVER_LIMIT.to_owned());
                        }
                        Ok(read) => {
                            remaining -= read as u64;
                            if let Err(error) = output.write_all(&buffer[..read]) {
                                break Err(error.to_string());
                            }
                        }
                        Err(error) => break Err(error),
                    }
                };
                // Panels can be used meanwhile, see the same in `ops`.
                if !portable::is_at(&output, &target) {
                    return Err(NOT_THERE.to_owned());
                }
                if let Err(error) = copied {
                    let _ = fs::remove_file(&target);
                    return Err(error);
                }
                drop(output);
                // Never recreate setuid/setgid bits from untrusted archives.
                portable::if_supported(portable::set_mode(&target, info.mode & 0o1777))
                    .and_then(|()| portable::if_supported(sys::set_times(&target, None, info.modified)))
                    .map_err(|error| error.to_string())
            }),
            EntryKind::Other | EntryKind::Parent => Err("nepodporovaný typ položky".to_owned()),
        };
        match outcome {
            Ok(()) => result.done += 1,
            Err(error) => result.fail(source, Some(target), error),
        }
        if over_limit {
            result.over_limit = true;
            break;
        }
    }
    // A link may precede its target in the archive.
    for (link, error) in portable::fix_link_types(links) {
        result.fail(request.archive, Some(link), error.to_string());
    }
    // Directory permissions and times last, deepest first, so writing children cannot fail
    // on a read-only directory or bump its mtime.
    directories.sort_by(|a, b| b.0.components().count().cmp(&a.0.components().count()));
    for (directory, mode, modified) in directories {
        let _ = portable::set_mode(&directory, (mode & 0o1777) | 0o700);
        let _ = sys::set_times(&directory, None, modified);
    }
    result
}

fn temp_root() -> PathBuf {
    std::env::temp_dir().join(format!("salamander-rs-{}", sys::effective_uid()))
}

/// A new directory that only the user can enter; [`cleanup_temp`] of a later run removes it.
pub fn private_temp_dir() -> Result<PathBuf, String> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = temp_root();
    fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    portable::set_mode(&root, 0o700).map_err(|error| error.to_string())?;
    loop {
        let number = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dest = root.join(format!("{}-{number}", std::process::id()));
        match fs::create_dir(&dest) {
            Ok(()) => return Ok(dest),
            // Left by an earlier process with the same id.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Extracts one member into a private temporary directory (for viewing or opening).
pub fn extract_to_temp(archive: &Path, inner: &Path) -> Result<PathBuf, String> {
    let dest = private_temp_dir()?;
    let base = inner.parent().unwrap_or(Path::new(""));
    let result = extract(
        &ExtractRequest {
            archive,
            items: &[inner.to_path_buf()],
            base,
            dest: &dest,
            overwrite: true,
        },
        &AtomicBool::new(false),
        &mut |_| {},
    );
    if let Some(error) = result.errors.first() {
        return Err(error.error.clone());
    }
    let path = dest.join(inner.file_name().unwrap_or_default());
    if path.exists() {
        Ok(path)
    } else {
        Err("položka v archivu nenalezena".to_owned())
    }
}

/// Removes temporary extractions and downloads left by earlier runs of this program.
pub fn cleanup_temp() {
    let Ok(entries) = fs::read_dir(temp_root()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Directories are named "<pid>-<n>"; keep those of instances that are still running.
        let pid = name.split('-').next().unwrap_or_default();
        if !portable::process_exists(pid) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PackFormat {
    Zip,
    TarGz,
    TarXz,
    TarZst,
    TarBz2,
    Tar,
    SevenZip,
}

impl PackFormat {
    pub const ALL: [PackFormat; 7] = [
        PackFormat::Zip,
        PackFormat::TarGz,
        PackFormat::TarXz,
        PackFormat::TarZst,
        PackFormat::TarBz2,
        PackFormat::Tar,
        PackFormat::SevenZip,
    ];

    pub fn extension(self) -> &'static str {
        match self {
            PackFormat::Zip => ".zip",
            PackFormat::TarGz => ".tar.gz",
            PackFormat::TarXz => ".tar.xz",
            PackFormat::TarZst => ".tar.zst",
            PackFormat::TarBz2 => ".tar.bz2",
            PackFormat::Tar => ".tar",
            PackFormat::SevenZip => ".7z",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PackFormat::Zip => "ZIP (.zip)",
            PackFormat::TarGz => "tar + gzip (.tar.gz)",
            PackFormat::TarXz => "tar + xz (.tar.xz)",
            PackFormat::TarZst => "tar + zstd (.tar.zst)",
            PackFormat::TarBz2 => "tar + bzip2 (.tar.bz2)",
            PackFormat::Tar => "tar bez komprese (.tar)",
            PackFormat::SevenZip => "7-Zip (.7z)",
        }
    }

    fn write_format(self) -> WriteFormat {
        let (format, filters) = match self {
            PackFormat::Zip => (FORMAT_ZIP, vec![]),
            PackFormat::TarGz => (FORMAT_TAR_PAX_RESTRICTED, vec![FILTER_GZIP]),
            PackFormat::TarXz => (FORMAT_TAR_PAX_RESTRICTED, vec![FILTER_XZ]),
            PackFormat::TarZst => (FORMAT_TAR_PAX_RESTRICTED, vec![FILTER_ZSTD]),
            PackFormat::TarBz2 => (FORMAT_TAR_PAX_RESTRICTED, vec![FILTER_BZIP2]),
            PackFormat::Tar => (FORMAT_TAR_PAX_RESTRICTED, vec![]),
            PackFormat::SevenZip => (FORMAT_7ZIP, vec![]),
        };
        WriteFormat { format, filters }
    }
}

fn to_time_parts(time: SystemTime) -> (Seconds, c_long) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (duration.as_secs() as Seconds, duration.subsec_nanos() as c_long),
        Err(error) => (-(error.duration().as_secs() as i64) as Seconds, 0),
    }
}

/// Writes `source` (recursively, without following symlinks) as member `inner`.
fn add_tree(
    writer: &mut Writer,
    source: &Path,
    inner: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    result: &mut JobResult,
    buffer: &mut [u8],
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        result.cancelled = true;
        return Ok(());
    }
    let metadata = match fs::symlink_metadata(source) {
        Ok(metadata) => metadata,
        Err(error) => {
            result.fail(source, None, error.to_string());
            return Ok(());
        }
    };
    let file_type = metadata.file_type();
    let kind = if file_type.is_dir() {
        AE_IFDIR
    } else if file_type.is_symlink() {
        AE_IFLNK
    } else if file_type.is_file() {
        AE_IFREG
    } else {
        result.fail(source, None, "nepodporovaný typ souboru");
        return Ok(());
    };
    // Open the file before writing the header so an unreadable file is skipped cleanly.
    let mut input = if kind == AE_IFREG {
        match File::open(source) {
            Ok(file) => Some(file),
            Err(error) => {
                result.fail(source, None, error.to_string());
                return Ok(());
            }
        }
    } else {
        None
    };
    progress(source);
    let entry = NewEntry::new();
    let name = c_string(&member_name(inner))?;
    let (seconds, nanos) = to_time_parts(metadata.modified().unwrap_or(UNIX_EPOCH));
    let owner = sys::user_name(metadata.uid()).and_then(|name| CString::new(name).ok());
    let group = sys::group_name(metadata.gid()).and_then(|name| CString::new(name).ok());
    let link = if kind == AE_IFLNK {
        Some(c_string(&member_name(&fs::read_link(source).map_err(|error| error.to_string())?))?)
    } else {
        None
    };
    unsafe {
        names::set_pathname(entry.0, name.as_ptr());
        archive_entry_set_filetype(entry.0, kind);
        archive_entry_set_perm(entry.0, (metadata.mode() & 0o7777) as Mode);
        archive_entry_set_mtime(entry.0, seconds, nanos);
        archive_entry_set_uid(entry.0, i64::from(metadata.uid()));
        archive_entry_set_gid(entry.0, i64::from(metadata.gid()));
        if let Some(owner) = &owner {
            names::set_uname(entry.0, owner.as_ptr());
        }
        if let Some(group) = &group {
            names::set_gname(entry.0, group.as_ptr());
        }
        archive_entry_set_size(entry.0, if kind == AE_IFREG { metadata.len() as i64 } else { 0 });
        if let Some(link) = &link {
            names::set_symlink(entry.0, link.as_ptr());
        }
    }
    writer.header(entry.0)?;
    if let Some(input) = input.as_mut() {
        // Write exactly the announced size: tar and zip headers already contain it.
        let mut remaining = metadata.len();
        while remaining > 0 {
            if cancel.load(Ordering::Relaxed) {
                result.cancelled = true;
                return Ok(());
            }
            let wanted = buffer.len().min(remaining as usize);
            let read = input.read(&mut buffer[..wanted]).map_err(|error| {
                format!("{}: {error}", source.to_string_lossy())
            })?;
            if read == 0 {
                return Err(format!("{}: soubor se během čtení zkrátil", source.to_string_lossy()));
            }
            writer.data(&buffer[..read])?;
            remaining -= read as u64;
        }
    }
    writer.finish_entry()?;
    result.done += 1;

    if kind == AE_IFDIR {
        let mut children: Vec<OsString> = match fs::read_dir(source) {
            Ok(entries) => entries.filter_map(|entry| entry.ok().map(|entry| entry.file_name())).collect(),
            Err(error) => {
                result.fail(source, None, error.to_string());
                return Ok(());
            }
        };
        children.sort();
        for child in children {
            add_tree(writer, &source.join(&child), &inner.join(&child), cancel, progress, result, buffer)?;
            if result.cancelled {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Different each time, two archives of the same name may be packed at once.
fn temporary_sibling(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let name = path.file_name().unwrap_or(OsStr::new("archive"));
    let mut temporary = OsString::from(".");
    temporary.push(name);
    temporary.push(format!(".salamander-{}-{}.tmp", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    path.with_file_name(temporary)
}

/// Finishes writing into `temporary` and gives it the name `target`, or cleans up.
fn commit(writer: Writer, temporary: &Path, target: &Path, replace: bool, mode: Option<u32>, result: &mut JobResult) {
    if result.cancelled {
        drop(writer);
        let _ = fs::remove_file(temporary);
        return;
    }
    if let Err(error) = writer.close() {
        result.fail(target, None, error);
        let _ = fs::remove_file(temporary);
        return;
    }
    if let Some(mode) = mode {
        let _ = portable::set_mode(temporary, mode & 0o7777);
    }
    if let Err(error) = portable::put_in_place(temporary, target, replace) {
        let error = if error.kind() == io::ErrorKind::AlreadyExists { EXISTS.to_owned() } else { error.to_string() };
        result.fail(target, None, error);
        let _ = fs::remove_file(temporary);
    }
}

const EXISTS: &str = "archiv již existuje";

/// Creates a new archive from `sources`, each stored under its own file name.
pub fn create(
    target: &Path,
    format: PackFormat,
    sources: &[PathBuf],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    let mut result = JobResult::default();
    if target.exists() {
        result.fail(target, None, EXISTS);
        return result;
    }
    let temporary = temporary_sibling(target);
    let mut writer = match Writer::create(&temporary, &format.write_format()) {
        Ok(writer) => writer,
        Err(error) => {
            result.fail(target, None, error);
            let _ = fs::remove_file(&temporary);
            return result;
        }
    };
    let mut buffer = vec![0u8; 256 * 1024];
    for source in sources {
        let Some(name) = source.file_name() else {
            result.fail(source, None, "zdroj nemá jméno");
            continue;
        };
        if let Err(error) = add_tree(&mut writer, source, Path::new(name), cancel, progress, &mut result, &mut buffer) {
            result.fail(source, Some(target.to_path_buf()), error);
            drop(writer);
            let _ = fs::remove_file(&temporary);
            return result;
        }
        if result.cancelled {
            break;
        }
    }
    commit(writer, &temporary, target, false, None, &mut result);
    result
}

/// Rewrites `archive` without the `remove` members and with `add` (filesystem paths)
/// stored inside directory `add_dir`. Added names replace existing members.
pub fn modify(
    archive: &Path,
    remove: &[PathBuf],
    add: &[PathBuf],
    add_dir: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> JobResult {
    let mut result = JobResult::default();
    let format = match index(archive) {
        Ok(index) => match index.write_format.clone() {
            Some(format) => format,
            None => {
                result.fail(archive, None, format!("formát {} nelze upravovat", index.format));
                return result;
            }
        },
        Err(error) => {
            result.fail(archive, None, error);
            return result;
        }
    };
    let replaced: Vec<PathBuf> = add
        .iter()
        .filter_map(|source| source.file_name().map(|name| add_dir.join(name)))
        .collect();
    let original_mode = fs::metadata(archive).ok().map(|metadata| metadata.mode());
    let temporary = temporary_sibling(archive);
    let mut reader = match Reader::open(archive) {
        Ok(reader) => reader,
        Err(error) => {
            result.fail(archive, None, error);
            return result;
        }
    };
    let mut writer = match Writer::create(&temporary, &format) {
        Ok(writer) => writer,
        Err(error) => {
            result.fail(archive, None, error);
            let _ = fs::remove_file(&temporary);
            return result;
        }
    };
    let mut buffer = vec![0u8; 256 * 1024];
    let abort = |writer: Writer, result: &mut JobResult, error: String| {
        result.fail(archive, None, error);
        drop(writer);
        let _ = fs::remove_file(&temporary);
    };

    loop {
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        let entry = match reader.next() {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) => {
                abort(writer, &mut result, error);
                return result;
            }
        };
        let info = entry_info(entry);
        let dropped = remove.iter().chain(&replaced).any(|item| info.path == *item || info.path.starts_with(item));
        if dropped {
            continue;
        }
        progress(&info.path);
        if let Err(error) = unsafe { names::prepare_copy(entry) }.and_then(|()| writer.header(entry)) {
            abort(writer, &mut result, error);
            return result;
        }
        // The target of a link is a part of the header; libarchive 3.8 still returns zeros as the
        // data of a link in 7z, which cannot be written.
        while info.kind != EntryKind::Symlink {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if let Err(error) = writer.data(&buffer[..read]) {
                        abort(writer, &mut result, error);
                        return result;
                    }
                }
                Err(error) => {
                    abort(writer, &mut result, error);
                    return result;
                }
            }
        }
        if let Err(error) = writer.finish_entry() {
            abort(writer, &mut result, error);
            return result;
        }
    }
    drop(reader);

    for source in add {
        if result.cancelled {
            break;
        }
        let Some(name) = source.file_name() else {
            continue;
        };
        if let Err(error) = add_tree(&mut writer, source, &add_dir.join(name), cancel, progress, &mut result, &mut buffer) {
            abort(writer, &mut result, error);
            return result;
        }
    }
    commit(writer, &temporary, archive, true, original_mode, &mut result);
    result
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn tree(root: &Path) -> bool {
        fs::create_dir_all(root.join("dir/sub")).unwrap();
        fs::write(root.join("dir/a.txt"), "alpha").unwrap();
        fs::write(root.join("dir/sub/b.txt"), "beta").unwrap();
        let linked = portable::test_symlink("a.txt", root.join("dir/link"));
        portable::set_mode(&root.join("dir/a.txt"), 0o640).unwrap();
        sys::set_times(&root.join("dir/a.txt"), None, Some(UNIX_EPOCH + Duration::from_secs(1_000_000_000))).unwrap();
        linked
    }

    fn pack(temp: &Path, format: PackFormat) -> (PathBuf, bool) {
        let linked = tree(&temp.join("src"));
        let archive = temp.join(format!("test{}", format.extension()));
        let result = create(&archive, format, &[temp.join("src/dir")], &AtomicBool::new(false), &mut |_| {});
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        (archive, linked)
    }

    /// The other one may be in the background.
    #[test]
    fn two_archives_of_the_same_name_at_once() {
        let temp = tempfile::tempdir().unwrap();
        let (first, second) = (temp.path().join("first.txt"), temp.path().join("second.txt"));
        fs::write(&first, vec![b'1'; 300_000]).unwrap();
        fs::write(&second, "2").unwrap();
        let archive = temp.path().join("a.zip");
        let idle = AtomicBool::new(false);
        let mut inner = None;
        let outer = create(&archive, PackFormat::Zip, &[first], &idle, &mut |_| {
            inner.get_or_insert_with(|| create(&archive, PackFormat::Zip, &[second.clone()], &idle, &mut |_| {}));
        });
        assert!(inner.unwrap().errors.is_empty());
        assert_eq!(outer.errors.len(), 1);
        assert_eq!(outer.errors[0].error, EXISTS);
        let names: Vec<_> = index(&archive).unwrap().children(Path::new("")).unwrap().iter().map(|entry| entry.path.clone()).collect();
        assert_eq!(names, [Path::new("second.txt")]);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 3);
    }

    #[test]
    fn every_pack_format_round_trips() {
        for format in PackFormat::ALL {
            let temp = tempfile::tempdir().unwrap();
            let (archive, linked) = pack(temp.path(), format);
            let index = index(&archive).unwrap();
            assert!(index.is_writable(), "{format:?}");
            let names: Vec<String> = index
                .children(Path::new("dir"))
                .unwrap()
                .iter()
                .map(|entry| entry.path.to_string_lossy().replace('\\', "/"))
                .collect();
            if linked {
                assert_eq!(names, ["dir/a.txt", "dir/link", "dir/sub"], "{format:?}");
            } else {
                assert_eq!(names, ["dir/a.txt", "dir/sub"], "{format:?}");
            }
            if format == PackFormat::Zip {
                // Members use `/` on every system.
                let raw = fs::read(&archive).unwrap();
                assert!(raw.windows(13).any(|window| window == b"dir/sub/b.txt"));
            }

            let dest = temp.path().join("out");
            fs::create_dir(&dest).unwrap();
            let result = extract(
                &ExtractRequest {
                    archive: &archive,
                    items: &[],
                    base: Path::new(""),
                    dest: &dest,
                    overwrite: false,
                },
                &AtomicBool::new(false),
                &mut |_| {},
            );
            assert!(result.errors.is_empty(), "{format:?}: {:?}", result.errors);
            assert_eq!(fs::read_to_string(dest.join("dir/sub/b.txt")).unwrap(), "beta");
            if linked {
                assert_eq!(fs::read_link(dest.join("dir/link")).unwrap(), Path::new("a.txt"));
            }
            let metadata = fs::metadata(dest.join("dir/a.txt")).unwrap();
            assert_eq!(metadata.mtime(), 1_000_000_000, "{format:?}");
            if cfg!(target_os = "linux") && format != PackFormat::SevenZip {
                assert_eq!(metadata.mode() & 0o777, 0o640, "{format:?}");
            }
        }
    }

    #[test]
    fn extracts_subtree_relative_to_base_and_respects_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        let (archive, _) = pack(temp.path(), PackFormat::TarGz);
        let dest = temp.path().join("out");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("a.txt"), "keep").unwrap();
        let items = [PathBuf::from("dir/sub"), PathBuf::from("dir/a.txt")];
        let request = |overwrite| ExtractRequest {
            archive: &archive,
            items: &items,
            base: Path::new("dir"),
            dest: &dest,
            overwrite,
        };
        let result = extract(&request(false), &AtomicBool::new(false), &mut |_| {});
        assert_eq!(result.errors.len(), 1);
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "keep");
        assert_eq!(fs::read_to_string(dest.join("sub/b.txt")).unwrap(), "beta");
        assert!(!dest.join("link").exists());

        let since = overwritten::now();
        let result = extract(&request(true), &AtomicBool::new(false), &mut |_| {});
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "alpha");
        for (path, replaced) in [("a.txt", true), ("sub/b.txt", true), ("new", false)] {
            assert_eq!(overwritten::itself_since(&overwritten::real(&dest.join(path)), since), replaced, "{path}");
        }
    }

    pub const REGULAR: u32 = AE_IFREG;

    pub fn raw_archive(path: &Path, members: &[(&str, u32, &str)]) {
        let mut writer = Writer::create(path, &PackFormat::Tar.write_format()).unwrap();
        for (name, kind, content) in members {
            let entry = NewEntry::new();
            let name = CString::new(*name).unwrap();
            let link = CString::new(*content).unwrap();
            unsafe {
                names::set_pathname(entry.0, name.as_ptr());
                archive_entry_set_filetype(entry.0, *kind);
                archive_entry_set_perm(entry.0, 0o644);
                if *kind == AE_IFLNK {
                    names::set_symlink(entry.0, link.as_ptr());
                } else {
                    archive_entry_set_size(entry.0, content.len() as i64);
                }
            }
            writer.header(entry.0).unwrap();
            if *kind == AE_IFREG {
                writer.data(content.as_bytes()).unwrap();
            }
            writer.finish_entry().unwrap();
        }
        writer.close().unwrap();
    }

    #[test]
    fn refuses_parent_traversal_and_symlinked_parents() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("evil.tar");
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        raw_archive(
            &archive,
            &[
                ("../escape.txt", AE_IFREG, "x"),
                ("link", AE_IFLNK, outside.to_str().unwrap()),
                ("link/planted.txt", AE_IFREG, "x"),
                ("ok.txt", AE_IFREG, "fine"),
            ],
        );
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let result = extract(
            &ExtractRequest {
                archive: &archive,
                items: &[],
                base: Path::new(""),
                dest: &dest,
                overwrite: false,
            },
            &AtomicBool::new(false),
            &mut |_| {},
        );
        // Without symlinks `link` cannot come from the archive and stays a plain directory.
        let linked = portable::test_symlink("x", temp.path().join("probe"));
        assert_eq!(result.errors.len(), if linked || cfg!(target_os = "android") { 2 } else { 1 }, "{:?}", result.errors);
        assert!(!temp.path().join("escape.txt").exists());
        assert!(!outside.join("planted.txt").exists());
        assert_eq!(fs::read_to_string(dest.join("ok.txt")).unwrap(), "fine");
    }

    #[test]
    fn link_preceding_its_directory_can_be_followed() {
        let temp = tempfile::tempdir().unwrap();
        if !portable::test_symlink("x", temp.path().join("probe")) {
            return;
        }
        let archive = temp.path().join("links.tar");
        raw_archive(&archive, &[("link", AE_IFLNK, "dir/sub"), ("dir/sub/a.txt", AE_IFREG, "alpha")]);
        let dest = temp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let request = ExtractRequest { archive: &archive, items: &[], base: Path::new(""), dest: &dest, overwrite: false };
        let result = extract(&request, &AtomicBool::new(false), &mut |_| {});
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(fs::read_to_string(dest.join("link/a.txt")).unwrap(), "alpha");
    }

    #[test]
    fn modify_keeps_names_of_other_members() {
        for format in PackFormat::ALL {
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("dir");
            fs::create_dir(&source).unwrap();
            // Czech and Japanese together fit no single-byte code page.
            fs::write(source.join("žluťoučký 日本.txt"), "kůň").unwrap();
            let linked = portable::test_symlink("žluťoučký 日本.txt", source.join("odkaz ř"));
            // The last member needs no extension of the tar format, the added one does.
            let plain = temp.path().join("plain.txt");
            fs::write(&plain, "p").unwrap();
            let long = format!("nový č {}.txt", "x".repeat(180));
            let added = temp.path().join(&long);
            fs::write(&added, "n").unwrap();
            let archive = temp.path().join(format!("test{}", format.extension()));
            let idle = AtomicBool::new(false);
            assert!(create(&archive, format, &[source, plain], &idle, &mut |_| {}).errors.is_empty());

            let result = modify(&archive, &[], &[added], Path::new("dir"), &idle, &mut |_| {});
            assert!(result.errors.is_empty(), "{format:?}: {:?}", result.errors);
            let index = index(&archive).unwrap();
            let children = index.children(Path::new("dir")).unwrap();
            let mut names: Vec<_> = children.iter().map(|entry| entry.path.file_name().unwrap().to_str().unwrap()).collect();
            names.sort_unstable();
            let mut expected = vec![long.as_str(), "žluťoučký 日本.txt"];
            if linked {
                expected.insert(1, "odkaz ř");
                let link = children.iter().find(|entry| entry.kind == EntryKind::Symlink).unwrap();
                assert_eq!(link.link_target.as_deref(), Some(Path::new("žluťoučký 日本.txt")), "{format:?}");
            }
            assert_eq!(names, expected, "{format:?}");
            let path = extract_to_temp(&archive, Path::new("dir/žluťoučký 日本.txt")).unwrap();
            assert_eq!(fs::read_to_string(path).unwrap(), "kůň", "{format:?}");
        }
    }

    #[test]
    fn unlabelled_names_are_read_as_utf8() {
        // GNU tar and cpio (newc), as commonly made on Linux.
        for format in [0x30004, 0x10004] {
            let temp = tempfile::tempdir().unwrap();
            let archive = temp.path().join("linux");
            let mut writer = Writer::create(&archive, &WriteFormat { format, filters: Vec::new() }).unwrap();
            let entry = NewEntry::new();
            unsafe {
                names::set_pathname(entry.0, c"žluťoučký.txt".as_ptr());
                archive_entry_set_filetype(entry.0, AE_IFREG);
                archive_entry_set_perm(entry.0, 0o644);
                archive_entry_set_size(entry.0, 0);
            }
            writer.header(entry.0).unwrap();
            writer.finish_entry().unwrap();
            writer.close().unwrap();
            let raw = fs::read(&archive).unwrap();
            let name = "žluťoučký.txt".as_bytes();
            assert!(raw.windows(name.len()).any(|window| window == name), "{format:x}");
            let index = index(&archive).unwrap();
            assert_eq!(index.children(Path::new("")).unwrap()[0].path, Path::new("žluťoučký.txt"), "{format:x}");
        }
    }

    #[test]
    fn programs_started_meanwhile_do_not_hold_the_archive() {
        let temp = tempfile::tempdir().unwrap();
        let (archive, _) = pack(temp.path(), PackFormat::Zip);
        let reader = Reader::open(&archive).unwrap();
        let mut command = if cfg!(windows) {
            let mut command = std::process::Command::new("ping");
            command.args(["-n", "30", "127.0.0.1"]);
            command
        } else {
            let mut command = std::process::Command::new("sleep");
            command.arg("30");
            command
        };
        let mut child = command.stdout(std::process::Stdio::null()).spawn().unwrap();
        drop(reader);
        let result = modify(&archive, &[PathBuf::from("dir/sub")], &[], Path::new(""), &AtomicBool::new(false), &mut |_| {});
        let running = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(running && result.errors.is_empty(), "{:?}", result.errors);
    }

    #[test]
    fn modify_adds_replaces_and_removes_members() {
        let temp = tempfile::tempdir().unwrap();
        let (archive, linked) = pack(temp.path(), PackFormat::Zip);
        let new_file = temp.path().join("a.txt");
        fs::write(&new_file, "replaced").unwrap();
        let extra = temp.path().join("extra.txt");
        fs::write(&extra, "extra").unwrap();

        let result = modify(
            &archive,
            &[PathBuf::from("dir/sub")],
            &[new_file, extra],
            Path::new("dir"),
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let index = index(&archive).unwrap();
        let names: Vec<String> = index
            .children(Path::new("dir"))
            .unwrap()
            .iter()
            .map(|entry| entry.path.to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(names[..2], ["dir/a.txt", "dir/extra.txt"]);
        assert_eq!(names.get(2).map(String::as_str), linked.then_some("dir/link"));
        let path = extract_to_temp(&archive, Path::new("dir/a.txt")).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "replaced");
        assert!(!temporary_sibling(&archive).exists());
    }

    #[test]
    fn implicit_directories_are_listed() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("implicit.tar");
        raw_archive(&archive, &[("a/b/c.txt", AE_IFREG, "c"), ("./top.txt", AE_IFREG, "t")]);
        let index = index(&archive).unwrap();
        let root: Vec<_> = index.children(Path::new("")).unwrap();
        assert_eq!(root.len(), 2);
        assert_eq!(root[0].path, Path::new("a"));
        assert_eq!(root[0].kind, EntryKind::Directory);
        assert_eq!(root[1].path, Path::new("top.txt"));
        assert_eq!(index.children(Path::new("a/b")).unwrap()[0].size, 1);
        assert!(index.children(Path::new("missing")).is_none());
        assert!(index.children(Path::new("top.txt")).is_none());
    }

    #[test]
    fn splits_virtual_paths() {
        let temp = tempfile::tempdir().unwrap();
        let (archive, _) = pack(temp.path(), PackFormat::Tar);
        assert_eq!(
            split_virtual(&archive.join("dir/sub")),
            Some((archive.clone(), PathBuf::from("dir/sub")))
        );
        assert_eq!(split_virtual(&archive), Some((archive.clone(), PathBuf::new())));
        assert_eq!(split_virtual(&temp.path().join("src/dir")), None);
        assert!(looks_like_archive(Path::new("x.TAR.GZ")));
        assert!(!looks_like_archive(Path::new("x.txt")));
    }
}
