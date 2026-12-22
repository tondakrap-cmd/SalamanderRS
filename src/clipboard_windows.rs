//! File clipboard in the format of Explorer: `CF_HDROP` with the list of paths and
//! "Preferred DropEffect" telling a copy from a cut.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::Duration;

use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HWND, POINT};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
use windows_sys::Win32::UI::Shell::{DragQueryFileW, DROPFILES, HDROP};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE};

use super::Pasted;
use crate::portable::wide;

/// Invisible window owning the clipboard while it is written: without an owner Windows refuses
/// `SetClipboardData`. The data stays in the clipboard after the window is gone.
struct Owner(HWND);

impl Owner {
    fn new() -> Result<Owner, String> {
        let class = wide(OsStr::new("STATIC"));
        let null = std::ptr::null_mut();
        let window = unsafe {
            CreateWindowExW(0, class.as_ptr(), std::ptr::null(), 0, 0, 0, 0, 0, HWND_MESSAGE, null, null, std::ptr::null())
        };
        if window.is_null() {
            return Err(write_error());
        }
        Ok(Owner(window))
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

fn write_error() -> String {
    format!("Nelze zapsat do schránky: {}", std::io::Error::last_os_error())
}

struct Open;

impl Open {
    fn for_reading() -> Result<Open, String> {
        Open::with_window(std::ptr::null_mut())
    }

    /// Opens the clipboard and empties it, which makes `owner` its owner.
    fn for_writing(owner: &Owner) -> Result<Open, String> {
        let open = Open::with_window(owner.0)?;
        if unsafe { EmptyClipboard() } == 0 {
            return Err(write_error());
        }
        Ok(open)
    }

    /// Another program may hold the clipboard for a moment.
    fn with_window(window: HWND) -> Result<Open, String> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(window) } != 0 {
                return Ok(Open);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err("Schránku právě používá jiný program".to_owned())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

fn drop_effect_format() -> u32 {
    unsafe { RegisterClipboardFormatW(wide(OsStr::new("Preferred DropEffect")).as_ptr()) }
}

fn publish(format: u32, data: &[u8]) -> Result<(), String> {
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, data.len());
        if memory.is_null() {
            return Err(write_error());
        }
        let target = GlobalLock(memory).cast::<u8>();
        if target.is_null() {
            GlobalFree(memory);
            return Err(write_error());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
        GlobalUnlock(memory);
        // The clipboard owns the memory only after success.
        if SetClipboardData(format, memory as HANDLE).is_null() {
            GlobalFree(memory);
            return Err(write_error());
        }
    }
    Ok(())
}

fn utf16_bytes(text: &[u16]) -> impl Iterator<Item = u8> + '_ {
    text.iter().flat_map(|unit| unit.to_le_bytes())
}

pub fn copy(paths: &[PathBuf], cut: bool) -> Result<(), String> {
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: 0,
        fWide: 1,
    };
    let header_bytes =
        unsafe { std::slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<DROPFILES>()) };
    let mut files = header_bytes.to_vec();
    for path in paths {
        files.extend(utf16_bytes(&wide(path.as_os_str())));
    }
    files.extend([0, 0]);
    let text: Vec<_> = paths.iter().map(|path| path.to_string_lossy()).collect();
    let text = wide(OsStr::new(&text.join("\r\n")));
    let effect = if cut { DROPEFFECT_MOVE } else { DROPEFFECT_COPY | DROPEFFECT_LINK };

    // The clipboard is closed first, then the window is destroyed.
    let owner = Owner::new()?;
    let _open = Open::for_writing(&owner)?;
    publish(u32::from(CF_HDROP), &files)?;
    publish(drop_effect_format(), &effect.to_le_bytes())?;
    publish(u32::from(CF_UNICODETEXT), &utf16_bytes(&text).collect::<Vec<u8>>())
}

pub fn clear() {
    if let Ok(_open) = Open::for_reading() {
        unsafe { EmptyClipboard() };
    }
}

pub fn paste() -> Result<Pasted, String> {
    let _open = Open::for_reading()?;
    if unsafe { IsClipboardFormatAvailable(u32::from(CF_HDROP)) } == 0 {
        return Err("Schránka neobsahuje soubory".to_owned());
    }
    let mut paths = Vec::new();
    unsafe {
        let drop = GetClipboardData(u32::from(CF_HDROP)) as HDROP;
        if drop.is_null() {
            return Err("Schránku nelze přečíst".to_owned());
        }
        for index in 0..DragQueryFileW(drop, u32::MAX, std::ptr::null_mut(), 0) {
            let length = DragQueryFileW(drop, index, std::ptr::null_mut(), 0);
            let mut buffer = vec![0u16; length as usize + 1];
            let copied = DragQueryFileW(drop, index, buffer.as_mut_ptr(), buffer.len() as u32);
            paths.push(PathBuf::from(OsString::from_wide(&buffer[..copied as usize])));
        }
    }
    Ok(Pasted { paths, cut: read_drop_effect() & DROPEFFECT_MOVE != 0 })
}

/// The effect published with the files; the clipboard must be open.
fn read_drop_effect() -> u32 {
    unsafe {
        let memory = GetClipboardData(drop_effect_format());
        if memory.is_null() || GlobalSize(memory) < size_of::<u32>() {
            return DROPEFFECT_COPY;
        }
        let data = GlobalLock(memory).cast::<u32>();
        if data.is_null() {
            return DROPEFFECT_COPY;
        }
        let effect = data.read_unaligned();
        GlobalUnlock(memory);
        effect
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::DataExchange::GetClipboardOwner;

    /// Wine accepts data without an owner, Windows does not, so check the owner itself.
    #[test]
    fn clipboard_has_an_owner_while_written() {
        let _guard = SERIAL.lock().unwrap();
        let owner = Owner::new().unwrap();
        let _open = Open::for_writing(&owner).unwrap();
        assert_eq!(unsafe { GetClipboardOwner() }, owner.0);
    }

    /// The clipboard is one for all tests.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn files_round_trip_through_the_clipboard() {
        let _guard = SERIAL.lock().unwrap();
        let paths = vec![PathBuf::from(r"C:\Temp\Žluťoučký kůň.txt"), PathBuf::from(r"C:\Temp\b")];
        for cut in [false, true] {
            copy(&paths, cut).unwrap();
            assert_eq!(paste().unwrap(), Pasted { paths: paths.clone(), cut });
        }
        clear();
        assert!(paste().is_err());
    }
}
