//! New versions from GitHub Releases: finding, downloading, checking and installing them.
//!
//! Requests are made by `curl`, which is a part of Windows and a dependency of the Linux
//! packages, so the program needs no TLS library of its own. A downloaded package has to have
//! the size and SHA-256 that GitHub states for it. The Linux packages are installed by the
//! package manager of the system through `pkexec`, which asks for the password; on Windows
//! the installer replaces the program after it ends.
//!
//! Everything here blocks and is meant for a thread.

use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gtk::glib;

use crate::archive;
use crate::model::format_bytes;

const REPOSITORY: &str = "tondakrap-cmd/SalamanderRS";
/// A larger package than this is not a package of this program.
const MAX_SIZE: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Version([u32; 3]);

impl Version {
    /// The version of the running program.
    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("version in Cargo.toml")
    }

    /// Three numbers, as in `Cargo.toml`; the version becomes a part of addresses and file names.
    pub fn parse(text: &str) -> Option<Version> {
        let mut parts = text.split('.');
        let mut numbers = [0; 3];
        for number in &mut numbers {
            let part = parts.next()?;
            if !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            *number = part.parse().ok()?;
        }
        parts.next().is_none().then_some(Version(numbers))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(formatter, "{major}.{minor}.{patch}")
    }
}

/// How this copy of the program was installed, and so how it is updated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Method {
    #[cfg_attr(windows, allow(dead_code))]
    Deb,
    #[cfg_attr(windows, allow(dead_code))]
    Rpm,
    #[cfg_attr(not(windows), allow(dead_code))]
    Installer,
}

impl Method {
    /// Name of the package in a release; `.github/workflows/release.yml` publishes these.
    fn package(self, version: Version) -> String {
        match self {
            Method::Deb => format!("salamander-rs_{version}-1_amd64.deb"),
            Method::Rpm => format!("salamander-rs-{version}-1.x86_64.rpm"),
            Method::Installer => format!("salamander-rs-{version}-setup.exe"),
        }
    }

    /// `None` when the program does not come from one of our packages (built from source, a
    /// package of a distribution, the unpacked zip): replacing it is then up to the user.
    #[cfg(not(windows))]
    pub fn detect() -> Option<Method> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return None;
        }
        let program = program()?;
        let owner = |command: &str, arguments: &[&str]| {
            let output = Command::new(command).args(arguments).arg(&program).stdin(Stdio::null()).output().ok()?;
            output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
        };
        if owner("dpkg-query", &["-S"]).is_some_and(|text| text.starts_with("salamander-rs:")) {
            Some(Method::Deb)
        } else if owner("rpm", &["-q", "--qf", "%{NAME}", "-f"]).is_some_and(|text| text == "salamander-rs") {
            Some(Method::Rpm)
        } else {
            None
        }
    }

    #[cfg(windows)]
    pub fn detect() -> Option<Method> {
        // <installation>\bin\salamander-rs.exe
        let program = program()?.canonicalize().ok()?;
        let installed = crate::sys::installation()?.canonicalize().ok()?;
        (program.parent()?.parent()? == installed).then_some(Method::Installer)
    }
}

/// The file of this program, also after an update has replaced it.
pub fn program() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?;
    match path.to_str().and_then(|text| text.strip_suffix(" (deleted)")) {
        Some(replaced) => Some(PathBuf::from(replaced)),
        None => Some(path),
    }
}

struct Package {
    name: String,
    size: u64,
    /// In lowercase hexadecimal digits.
    sha256: String,
}

pub struct Release {
    pub version: Version,
    /// What is new, as plain text.
    pub notes: String,
    packages: Vec<Package>,
}

impl Release {
    /// Asks GitHub for the last published release.
    pub fn latest() -> Result<Release, String> {
        let output = curl()
            .args(["--max-time", "60", "--header", "Accept: application/vnd.github+json"])
            .stdout(Stdio::piped())
            .arg(format!("https://api.github.com/repos/{REPOSITORY}/releases/latest"))
            .output()
            .map_err(no_curl)?;
        if !output.status.success() {
            return Err(curl_error(&output.stderr));
        }
        Release::parse(&output.stdout).ok_or_else(|| "GitHub poslal nečekanou odpověď.".to_owned())
    }

    fn parse(answer: &[u8]) -> Option<Release> {
        let answer: serde_json::Value = serde_json::from_slice(answer).ok()?;
        let packages = answer["assets"].as_array()?.iter().filter_map(|asset| {
            let sha256 = asset["digest"].as_str()?.strip_prefix("sha256:")?.to_ascii_lowercase();
            Some(Package { name: asset["name"].as_str()?.to_owned(), size: asset["size"].as_u64()?, sha256 })
        });
        Some(Release {
            version: Version::parse(answer["tag_name"].as_str()?.strip_prefix('v')?)?,
            notes: plain_notes(answer["body"].as_str().unwrap_or_default()),
            packages: packages.collect(),
        })
    }

    /// The page of the release for a browser.
    pub fn page(&self) -> String {
        format!("https://github.com/{REPOSITORY}/releases/tag/v{}", self.version)
    }

    fn package(&self, method: Method) -> Option<&Package> {
        let name = method.package(self.version);
        self.packages.iter().find(|package| package.name == name)
    }

    pub fn has_package(&self, method: Method) -> bool {
        self.package(method).is_some()
    }

    /// Downloads the package into a private temporary directory and checks it; `Ok(None)` when
    /// cancelled. `progress` gets the downloaded and the whole size.
    pub fn download(
        &self,
        method: Method,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<Option<PathBuf>, String> {
        let package = self.package(method).ok_or("Vydání neobsahuje balíček pro tento systém.")?;
        if package.size > MAX_SIZE {
            return Err(format!("Balíček je nečekaně velký ({}).", format_bytes(package.size)));
        }
        let path = archive::private_temp_dir()?.join(&package.name);
        let mut command = curl();
        command
            // Gives up when nothing comes for a minute, however long the whole download takes.
            .args(["--speed-limit", "1", "--speed-time", "60"])
            .args(["--max-filesize", &package.size.to_string(), "--output"])
            .arg(&path)
            .arg(format!("https://github.com/{REPOSITORY}/releases/download/v{}/{}", self.version, package.name));
        let result = transfer(&mut command, &path, package, cancel, progress).map(|()| path.clone());
        let wanted = to_install(result.map(Some), cancel);
        if !matches!(wanted, Ok(Some(_))) {
            remove(&path);
        }
        wanted
    }
}

/// Runs `command`, which writes the package to `path`, and checks what it wrote. After a cancel
/// the command is stopped; the result then does not matter, see [`to_install`].
fn transfer(
    command: &mut Command,
    path: &Path,
    package: &Package,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(), String> {
    let mut child = command.stderr(Stdio::piped()).spawn().map_err(no_curl)?;
    loop {
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) if status.success() => return verify(path, package),
            Ok(Some(_)) => {
                let mut message = Vec::new();
                let _ = child.stderr.take().map(|mut stderr| stderr.read_to_end(&mut message));
                return Err(curl_error(&message));
            }
            Err(error) => return Err(format!("Stahování selhalo: {error}")),
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(());
        }
        progress(fs::metadata(path).map_or(0, |metadata| metadata.len()), package.size);
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The package to install, if the user has not cancelled it. The cancel may come while the end
/// of the download is waited for, while the package is checked or while the result is on its way
/// to the main thread, so it is asked again right before the installation.
pub fn to_install(downloaded: Result<Option<PathBuf>, String>, cancel: &AtomicBool) -> Result<Option<PathBuf>, String> {
    if !cancel.load(Ordering::Relaxed) {
        return downloaded;
    }
    if let Ok(Some(package)) = downloaded {
        remove(&package);
    }
    Ok(None)
}

/// Removes a downloaded package with its directory.
pub fn remove(package: &Path) {
    if let Some(directory) = package.parent() {
        let _ = fs::remove_dir_all(directory);
    }
}

fn verify(path: &Path, package: &Package) -> Result<(), String> {
    let mut checksum = glib::Checksum::new(glib::ChecksumType::Sha256).ok_or("Kontrolní součet nelze spočítat.")?;
    let mut size = 0;
    let read = File::open(path).and_then(|mut file| {
        let mut buffer = vec![0; 1 << 16];
        loop {
            match file.read(&mut buffer)? {
                0 => return Ok(()),
                length => {
                    checksum.update(&buffer[..length]);
                    size += length as u64;
                }
            }
        }
    });
    read.map_err(|error| format!("Stažený balíček nelze přečíst: {error}"))?;
    if size == package.size && checksum.string().as_deref() == Some(package.sha256.as_str()) {
        Ok(())
    } else {
        Err("Stažený balíček je poškozený, nesouhlasí kontrolní součet. Zkuste to znovu.".to_owned())
    }
}

fn curl() -> Command {
    let mut command = Command::new(curl_program());
    // Without ~/.curlrc, which could change what is written where. Only HTTPS, also when redirected.
    command.args(["-q", "--silent", "--show-error", "--fail", "--location", "--proto", "=https", "--proto-redir", "=https"]);
    command.args(["--connect-timeout", "20"]).stdin(Stdio::null()).stdout(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    command
}

#[cfg(not(windows))]
fn curl_program() -> PathBuf {
    "curl".into()
}

/// The one of Windows, not another one that happens to be in PATH.
#[cfg(windows)]
fn curl_program() -> PathBuf {
    let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from("C:\\Windows"), PathBuf::from);
    system.join("System32").join("curl.exe")
}

fn no_curl(error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        "Chybí program curl, kterým se nové verze zjišťují a stahují.".to_owned()
    } else {
        format!("Nelze spustit program curl: {error}")
    }
}

fn curl_error(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let reason = text.trim();
    if reason.is_empty() {
        "Spojení s GitHubem selhalo.".to_owned()
    } else {
        format!("Spojení s GitHubem selhalo.\n{reason}")
    }
}

/// How an installation ended.
#[derive(Debug, Eq, PartialEq)]
pub enum Installed {
    Done,
    /// The user did not enter the password.
    Refused,
}

/// Installs the package with the package manager of the system. It must not be interrupted.
#[cfg(not(windows))]
pub fn install(method: Method, package: &Path) -> Result<Installed, String> {
    let (command, arguments): (&str, &[&str]) = match method {
        // Another installation may be running, typically automatic updates.
        Method::Deb => ("apt-get", &["install", "-y", "-o", "DPkg::Lock::Timeout=120"]),
        Method::Rpm => ("dnf", &["install", "-y"]),
        Method::Installer => unreachable!("only for Windows"),
    };
    let manually = || {
        let name = if method == Method::Deb { "apt" } else { "dnf" };
        let package = crate::terminal::shell_quote(&package.to_string_lossy());
        format!("Balíček můžete nainstalovat v terminálu, dokud je program spuštěný:\nsudo {name} install {package}")
    };
    // Written to a file, not to a pipe: the package manager must not be killed by a failed
    // write if this program ended.
    let log = package.with_extension("log");
    let status = File::create(&log)
        .and_then(|output| {
            let errors = output.try_clone()?;
            Command::new("pkexec")
                .arg("--disable-internal-agent")
                .arg(command)
                .args(arguments)
                .arg(package)
                .stdin(Stdio::null())
                .stdout(output)
                .stderr(errors)
                .status()
        })
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => format!("Chybí program pkexec, který žádá o heslo správce.\n\n{}", manually()),
            _ => format!("Instalaci nelze spustit: {error}\n\n{}", manually()),
        })?;
    match status.code() {
        Some(0) => Ok(Installed::Done),
        Some(126) => Ok(Installed::Refused),
        _ => {
            let output = fs::read(&log).unwrap_or_default();
            Err(format!("Instalace selhala.\n{}\n\n{}", last_lines(&String::from_utf8_lossy(&output), 8), manually()))
        }
    }
}

/// Starts the installer, which waits for this program to end, replaces it and starts it again.
#[cfg(windows)]
pub fn start_installer(package: &Path) -> Result<(), String> {
    let started = Command::new(package).arg("/UPDATE").spawn();
    started.map(drop).map_err(|error| format!("Instalátor nelze spustit: {error}"))
}

#[cfg_attr(windows, allow(dead_code))]
fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// The news from a description of a release in Markdown, without the instructions for
/// installation at its beginning.
fn plain_notes(body: &str) -> String {
    let body = body.replace('\r', "");
    let news = body.find("## Co je nového").map_or(body.as_str(), |start| &body[start..]);
    let lines = news.lines().map(|line| {
        let line = line.trim_start_matches('#').replace("**", "").replace('`', "");
        match line.strip_prefix("- ") {
            Some(item) => format!("• {item}"),
            None => line.trim().to_owned(),
        }
    });
    lines.collect::<Vec<_>>().join("\n").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWER: &str = r###"{
        "tag_name": "v0.10.2",
        "body": "Popis\r\n\r\n## Balíčky\r\n| a | b |\r\n\r\n## Co je nového od verze 0.7.3\r\n\r\n**Linux**\r\n- Oprava `cp`\r\n",
        "assets": [
            {"name": "salamander-rs_0.10.2-1_amd64.deb", "size": 5,
             "digest": "sha256:2CF24DBA5FB0A30E26E83B2AC5B9E29E1B161E5C1FA7425E73043362938B9824"},
            {"name": "salamander-rs-0.10.2-setup.exe", "size": 7, "digest": null}
        ]
    }"###;

    #[test]
    fn versions_are_compared_as_numbers() {
        let version = |text| Version::parse(text).unwrap();
        assert!(version("0.10.0") > version("0.9.12"));
        assert!(version("1.0.0") > version("0.99.99"));
        assert_eq!(version("0.7.6").to_string(), "0.7.6");
        for text in ["", "1", "1.2", "1.2.3.4", "1.2.x", "1.2.+3", "1..3", "0.8.0-rc1", "../../x"] {
            assert_eq!(Version::parse(text), None, "{text}");
        }
        Version::current();
    }

    #[test]
    fn release_is_read_from_the_answer_of_github() {
        let release = Release::parse(ANSWER.as_bytes()).unwrap();
        assert_eq!(release.version, Version([0, 10, 2]));
        assert_eq!(release.notes, "Co je nového od verze 0.7.3\n\nLinux\n• Oprava cp");
        assert!(release.has_package(Method::Deb));
        // Without a digest the package could not be checked.
        assert!(!release.has_package(Method::Installer));
        assert!(!release.has_package(Method::Rpm));
        assert!(Release::parse(b"{\"message\": \"Not Found\"}").is_none());
        assert!(Release::parse(b"<html>").is_none());
        assert!(Release::parse(ANSWER.replace("v0.10.2", "v0.10.2/../x").as_bytes()).is_none());
    }

    #[test]
    fn only_an_intact_package_is_accepted() {
        let release = Release::parse(ANSWER.as_bytes()).unwrap();
        let package = release.package(Method::Deb).unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), "hello").unwrap();
        assert_eq!(verify(file.path(), package), Ok(()));
        for damaged in ["hellp", "hell", "hello "] {
            fs::write(file.path(), damaged).unwrap();
            assert!(verify(file.path(), package).is_err(), "{damaged}");
        }
    }

    /// The package "hello" in a directory of its own, as [`Release::download`] makes it.
    fn package_in(parent: &Path) -> (Release, PathBuf) {
        let directory = parent.join("download");
        fs::create_dir(&directory).unwrap();
        (Release::parse(ANSWER.as_bytes()).unwrap(), directory.join("package.deb"))
    }

    #[test]
    fn cancelled_package_is_not_installed() {
        let temp = tempfile::tempdir().unwrap();
        let (_, path) = package_in(temp.path());
        fs::write(&path, "hello").unwrap();
        let cancel = AtomicBool::new(false);
        assert_eq!(to_install(Ok(Some(path.clone())), &cancel), Ok(Some(path.clone())));
        assert!(path.exists());
        assert_eq!(to_install(Err("chyba".to_owned()), &cancel), Err("chyba".to_owned()));

        // Cancelled after the thread handed the package over.
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(to_install(Ok(Some(path.clone())), &cancel), Ok(None));
        assert!(!path.parent().unwrap().exists());
        assert_eq!(to_install(Err("chyba".to_owned()), &cancel), Ok(None));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_in_the_last_wait_wins_over_a_finished_download() {
        let temp = tempfile::tempdir().unwrap();
        let (release, path) = package_in(temp.path());
        let package = release.package(Method::Deb).unwrap();
        let writer = |script: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", script, "sh"]).arg(&path);
            command
        };
        let cancel = AtomicBool::new(false);
        let mut write = writer("sleep 0.05; printf hello > \"$1\"");
        assert_eq!(transfer(&mut write, &path, package, &cancel, &mut |_, _| {}), Ok(()));

        // The download ends during the wait that follows the report of the progress.
        let mut reports = 0;
        let result = transfer(&mut write, &path, package, &cancel, &mut |_, _| {
            reports += 1;
            cancel.store(true, Ordering::Relaxed);
        });
        assert_eq!((result.clone(), reports), (Ok(()), 1));
        assert_eq!(to_install(result.map(|()| Some(path.clone())), &cancel), Ok(None));
        assert!(!path.exists());

        // A longer one is stopped.
        let started = std::time::Instant::now();
        assert_eq!(transfer(&mut writer("exec sleep 30"), &path, package, &cancel, &mut |_, _| {}), Ok(()));
        assert!(started.elapsed() < Duration::from_secs(10));
        cancel.store(false, Ordering::Relaxed);
        let failed = transfer(&mut writer("echo reason >&2; exit 22"), &path, package, &cancel, &mut |_, _| {});
        assert!(failed.unwrap_err().contains("reason"));
    }

    #[test]
    fn end_of_the_log_is_shown() {
        assert_eq!(last_lines("a\n\nb\nc\n", 2), "b\nc");
        assert_eq!(last_lines("", 2), "");
    }

    /// Run from the directory of an installed program by `.github/workflows/windows.yml`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn installed_program_is_recognized() {
        assert_eq!(Method::detect(), Some(Method::Installer));
    }

    /// Needs the network: `cargo test -- --ignored real_release`.
    #[test]
    #[ignore]
    fn real_release_is_downloaded() {
        let release = Release::latest().unwrap();
        let package = release.download(Method::Deb, &AtomicBool::new(false), &mut |_, _| {}).unwrap().unwrap();
        assert!(fs::metadata(&package).unwrap().len() > 100_000);
        remove(&package);
        assert!(!package.exists());
        let cancelled = release.download(Method::Installer, &AtomicBool::new(true), &mut |_, _| {});
        assert_eq!(cancelled, Ok(None));
    }
}
