//! Which programs have a file or something in a directory open. Windows does not delete, move or
//! overwrite such files; its message does not say which program to close.

use std::path::PathBuf;

use gtk::glib;
use gtk::prelude::*;

/// As many programs are named in the message.
const NAMED: usize = 5;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Holder {
    pub pid: u32,
    pub name: String,
}

/// Programs that have `paths` open, sorted by name. Asks the system for a while, so it belongs
/// to a thread. Programs of other users may be missing.
pub fn of(paths: &[PathBuf]) -> Vec<Holder> {
    let mut found = system::holders(paths);
    found.sort_by_cached_key(|holder| (holder.name.to_lowercase(), holder.pid));
    found.dedup_by_key(|holder| holder.pid);
    found
}

/// "Otevřeno v programu: …"; `None` when nothing was found.
pub fn describe(holders: &[Holder]) -> Option<String> {
    let mut names: Vec<(&str, usize)> = Vec::new();
    for holder in holders {
        match names.iter_mut().find(|(name, _)| *name == holder.name) {
            Some((_, count)) => *count += 1,
            None => names.push((&holder.name, 1)),
        }
    }
    let title = match names.len() {
        0 => return None,
        1 => "Otevřeno v programu",
        _ => "Otevřeno v programech",
    };
    let named: Vec<String> = names
        .iter()
        .take(NAMED)
        .map(|(name, count)| if *count == 1 { (*name).to_owned() } else { format!("{name} ({count}×)") })
        .collect();
    let rest = if names.len() > NAMED { format!(" a další ({})", names.len() - NAMED) } else { String::new() };
    Some(format!("{title}: {}{rest}", named.join(", ")))
}

/// Shows `label` with the programs that have `paths` open, once they are known.
pub fn show_in(label: &gtk::Label, paths: Vec<PathBuf>, text: impl Fn(String) -> String + 'static) {
    label.set_visible(false);
    let (sender, receiver) = async_channel::bounded(1);
    std::thread::spawn(move || sender.send_blocking(describe(&of(&paths))));
    let label = label.downgrade();
    glib::spawn_future_local(async move {
        let Ok(Some(found)) = receiver.recv().await else { return };
        if let Some(label) = label.upgrade() {
            label.set_text(&text(found));
            label.set_visible(true);
        }
    });
}

/// Whether the operation could have failed because a program uses the file.
pub fn suspected(error: &str) -> bool {
    system::CODES.iter().any(|code| error.contains(&format!("(os error {code})")))
        || cfg!(windows) && error.starts_with(crate::ops::TRASH_FAILED)
}

#[cfg(target_os = "linux")]
mod system {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::Holder;

    /// "Resource busy" and "text file busy".
    pub const CODES: &[i32] = &[16, 26];

    pub fn holders(paths: &[PathBuf]) -> Vec<Holder> {
        // The system names the real path; a link itself is not open.
        let wanted: Vec<PathBuf> =
            paths.iter().filter(|path| !path.is_symlink()).filter_map(|path| fs::canonicalize(path).ok()).collect();
        let Ok(processes) = fs::read_dir("/proc") else { return Vec::new() };
        if wanted.is_empty() {
            return Vec::new();
        }
        let process = |entry: fs::DirEntry| {
            let pid = entry.file_name().to_str()?.parse().ok().filter(|pid| *pid != std::process::id())?;
            let directory = entry.path();
            if !uses(&directory, &wanted) {
                return None;
            }
            let name = fs::read_to_string(directory.join("comm")).ok()?;
            Some(Holder { pid, name: name.trim_end().to_owned() })
        };
        processes.flatten().filter_map(process).collect()
    }

    /// The working directory, the program itself and open files.
    fn uses(process: &Path, wanted: &[PathBuf]) -> bool {
        let is_wanted = |link: PathBuf| fs::read_link(link).is_ok_and(|open| wanted.iter().any(|path| open.starts_with(path)));
        is_wanted(process.join("cwd"))
            || is_wanted(process.join("exe"))
            || fs::read_dir(process.join("fd")).is_ok_and(|files| files.flatten().any(|file| is_wanted(file.path())))
    }
}

#[cfg(windows)]
mod system {
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::ptr;

    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, ERROR_SUCCESS, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::RestartManager::{
        RmEndSession, RmGetList, RmRegisterResources, RmStartSession, CCH_RM_SESSION_KEY, RM_PROCESS_INFO,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_BASIC_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };

    use super::Holder;
    use crate::portable::{self, wide};

    /// Access denied, sharing violation, lock violation, directory not empty (a deleted file
    /// stays there until the program closes it).
    pub const CODES: &[i32] = &[5, 32, 33, 145];

    /// The files of a directory that are asked about.
    const MAX_FILES: usize = 2000;
    const MAX_SINGLE: usize = 64;

    pub fn holders(paths: &[PathBuf]) -> Vec<Holder> {
        let files = files_of(paths);
        // One file of a protected system program makes the whole question fail.
        let mut found = ask(&files).unwrap_or_else(|| {
            files.iter().take(MAX_SINGLE).filter_map(|file| ask(std::slice::from_ref(file))).flatten().collect()
        });
        let directories: Vec<PathBuf> =
            paths.iter().filter(|path| path.is_dir()).filter_map(|path| portable::canonicalize(path).ok()).collect();
        for holder in working_in(&directories) {
            if found.iter().all(|other| other.pid != holder.pid) {
                found.push(holder);
            }
        }
        found
    }

    fn files_of(paths: &[PathBuf]) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut queue: VecDeque<PathBuf> = paths.iter().cloned().collect();
        while let Some(path) = queue.pop_front().filter(|_| files.len() < MAX_FILES) {
            // Not through links, they may lead anywhere.
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() => {
                    queue.extend(fs::read_dir(&path).into_iter().flatten().flatten().map(|entry| entry.path()));
                }
                Ok(metadata) if metadata.is_file() => files.push(path),
                _ => {}
            }
        }
        files
    }

    /// Asks the Restart Manager, which installers use before they replace files. It knows only
    /// files, not directories.
    fn ask(files: &[PathBuf]) -> Option<Vec<Holder>> {
        if files.is_empty() {
            return Some(Vec::new());
        }
        let mut session = 0;
        let mut key = [0; CCH_RM_SESSION_KEY as usize + 1];
        if unsafe { RmStartSession(&mut session, 0, key.as_mut_ptr()) } != ERROR_SUCCESS {
            return None;
        }
        let holders = holders_in(session, files);
        unsafe { RmEndSession(session) };
        holders
    }

    fn holders_in(session: u32, files: &[PathBuf]) -> Option<Vec<Holder>> {
        let names: Vec<Vec<u16>> = files.iter().map(|file| wide(file.as_os_str())).collect();
        let names: Vec<*const u16> = names.iter().map(|name| name.as_ptr()).collect();
        for names in names.chunks(256) {
            let result = unsafe {
                RmRegisterResources(session, names.len() as u32, names.as_ptr(), 0, ptr::null(), 0, ptr::null())
            };
            if result != ERROR_SUCCESS {
                return None;
            }
        }
        let mut list: Vec<RM_PROCESS_INFO> = Vec::new();
        // Other programs may open the files meanwhile.
        for _ in 0..4 {
            let (mut needed, mut count, mut reasons) = (0, list.len() as u32, 0);
            match unsafe { RmGetList(session, &mut needed, &mut count, list.as_mut_ptr(), &mut reasons) } {
                ERROR_SUCCESS => {
                    let holder = |info: &RM_PROCESS_INFO| Holder {
                        pid: info.Process.dwProcessId,
                        name: text(&info.strAppName),
                    };
                    return Some(list.iter().take(count as usize).map(holder).collect());
                }
                ERROR_MORE_DATA => list.resize(needed as usize + 4, RM_PROCESS_INFO::default()),
                _ => return None,
            }
        }
        None
    }

    fn text(wide: &[u16]) -> String {
        String::from_utf16_lossy(wide.split(|unit| *unit == 0).next().unwrap_or_default())
    }

    /// Programs working in the directories, such as a command prompt opened there.
    fn working_in(directories: &[PathBuf]) -> Vec<Holder> {
        if directories.is_empty() {
            return Vec::new();
        }
        let works_there = |holder: &Holder| {
            let directory = working_directory(holder.pid);
            directory.is_some_and(|directory| directories.iter().any(|wanted| directory.starts_with(wanted)))
        };
        processes().into_iter().filter(works_there).collect()
    }

    fn processes() -> Vec<Holder> {
        let mut processes = Vec::new();
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return processes;
        }
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = unsafe { Process32FirstW(snapshot, &mut entry) };
        while more != 0 {
            processes.push(Holder { pid: entry.th32ProcessID, name: text(&entry.szExeFile) });
            more = unsafe { Process32NextW(snapshot, &mut entry) };
        }
        unsafe { CloseHandle(snapshot) };
        processes
    }

    fn working_directory(pid: u32) -> Option<PathBuf> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
        if process.is_null() {
            return None;
        }
        let directory = read_working_directory(process);
        unsafe { CloseHandle(process) };
        // The same directory can have more names (`RUNNER~1`).
        portable::canonicalize(Path::new(&directory?)).ok()
    }

    /// There is no function for it: the path is in the start parameters, to which the process
    /// environment block points. The offsets are those of 64-bit Windows since Vista.
    fn read_working_directory(process: HANDLE) -> Option<String> {
        const PARAMETERS: usize = 0x20;
        const DIRECTORY_LENGTH: usize = 0x38;
        const DIRECTORY_TEXT: usize = 0x40;
        /// Reads into `output`, which may hold any bytes.
        fn read<T: Copy>(process: HANDLE, address: usize, output: &mut [T]) -> Option<()> {
            let size = size_of_val(output);
            let mut done = 0;
            let result = unsafe {
                ReadProcessMemory(process, address as *const c_void, output.as_mut_ptr().cast(), size, &mut done)
            };
            (result != 0 && done == size).then_some(())
        }
        let mut information = PROCESS_BASIC_INFORMATION::default();
        let result = unsafe {
            NtQueryInformationProcess(
                process,
                ProcessBasicInformation,
                (&raw mut information).cast(),
                size_of::<PROCESS_BASIC_INFORMATION>() as u32,
                ptr::null_mut(),
            )
        };
        let block = information.PebBaseAddress as usize;
        if result != 0 || block == 0 {
            return None;
        }
        let (mut parameters, mut length, mut address) = ([0usize], [0u16], [0usize]);
        read(process, block + PARAMETERS, &mut parameters)?;
        read(process, parameters[0] + DIRECTORY_LENGTH, &mut length)?;
        read(process, parameters[0] + DIRECTORY_TEXT, &mut address)?;
        let mut directory = vec![0u16; usize::from(length[0]) / 2];
        read(process, address[0], &mut directory)?;
        Some(String::from_utf16_lossy(&directory))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::process::{Command, Stdio};

    fn holder(pid: u32, name: &str) -> Holder {
        Holder { pid, name: name.to_owned() }
    }

    #[test]
    fn description() {
        assert_eq!(describe(&[]), None);
        assert_eq!(describe(&[holder(1, "bash")]).unwrap(), "Otevřeno v programu: bash");
        let many: Vec<Holder> = ["a", "b", "b", "c", "d", "e", "f", "g"].map(|name| holder(1, name)).into();
        assert_eq!(describe(&many).unwrap(), "Otevřeno v programech: a, b (2×), c, d, e a další (2)");
    }

    #[test]
    fn suspicion() {
        let error = |code| std::io::Error::from_raw_os_error(code).to_string();
        assert!(suspected(&error(if cfg!(windows) { 32 } else { 16 })));
        assert!(!suspected(&error(2)));
        assert!(!suspected("Cíl není adresář"));
    }

    #[test]
    fn programs_are_found() {
        let temp = tempfile::tempdir().unwrap();
        let [held, free, inner, empty] = ["held.txt", "free.txt", "inner", "empty"].map(|name| temp.path().join(name));
        fs::write(&held, "x").unwrap();
        fs::write(&free, "x").unwrap();
        fs::create_dir_all(inner.join("deep")).unwrap();
        fs::create_dir(&empty).unwrap();
        let mut command = if cfg!(windows) { Command::new("ping") } else { Command::new("sleep") };
        let mut child = command
            .args(if cfg!(windows) { &["-n", "60", "127.0.0.1"][..] } else { &["60"] })
            .current_dir(inner.join("deep"))
            .stdin(File::open(&held).unwrap())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let holds = |path: &PathBuf| of(std::slice::from_ref(path)).iter().any(|holder| holder.pid == child.id());
        let found = [&held, &inner, &temp.path().to_path_buf(), &free, &empty].map(holds);
        let names = of(&[held]);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(found, [true, true, true, false, false], "{names:?}");
        assert!(names.iter().all(|holder| !holder.name.is_empty()));
    }
}
