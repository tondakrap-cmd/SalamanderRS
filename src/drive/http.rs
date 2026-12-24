//! HTTP for the cloud services. The program has no TLS library of its own: Android lends its
//! Java client (`src/android.rs`), elsewhere requests are made by `curl` like in `update.rs`.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::Error;

pub struct Request<'a> {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<&'a [u8]>,
}

impl Request<'_> {
    pub fn new(method: &'static str, url: impl Into<String>) -> Request<'static> {
        Request { method, url: url.into(), headers: Vec::new(), body: None }
    }
}

/// The headers the services answer with that matter here.
#[derive(Clone, Copy, Debug)]
pub enum Header {
    Location,
    RetryAfter,
    Range,
}

impl Header {
    pub const ALL: [Header; 3] = [Header::Location, Header::RetryAfter, Header::Range];

    pub fn name(self) -> &'static str {
        match self {
            Header::Location => "Location",
            Header::RetryAfter => "Retry-After",
            Header::Range => "Range",
        }
    }
}

#[derive(Debug, Default)]
pub struct Response {
    pub status: u16,
    /// Values in the order of [`Header::ALL`].
    pub headers: [Option<String>; 3],
    /// Empty when the body went to a file.
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, header: Header) -> Option<&str> {
        self.headers[header as usize].as_deref()
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

pub trait Http: Send + Sync {
    /// Sends one request without following redirects. The body of a successful answer is
    /// written to the new file `output` when there is one; `progress` gets its size so far.
    fn send(
        &self,
        request: &Request,
        output: Option<&Path>,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> Result<Response, Error>;
}

#[cfg(not(target_os = "android"))]
pub use curl::Curl;

#[cfg(not(target_os = "android"))]
mod curl {
    use std::fs;
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::*;
    use crate::portable::OpenOptionsExt;

    pub struct Curl;

    /// Removes the directory with the exchanged data.
    struct Exchange(std::path::PathBuf);

    impl Drop for Exchange {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A value in the configuration file of curl.
    fn quoted(text: &str) -> String {
        let mut quoted = String::from("\"");
        for ch in text.chars() {
            match ch {
                '"' | '\\' => quoted.extend(['\\', ch]),
                // Would end the line; no valid address or header has them.
                '\n' | '\r' | '\0' => {}
                _ => quoted.push(ch),
            }
        }
        quoted.push('"');
        quoted
    }

    fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?.write_all(data)
    }

    impl Http for Curl {
        fn send(
            &self,
            request: &Request,
            output: Option<&Path>,
            cancel: &AtomicBool,
            progress: &mut dyn FnMut(u64),
        ) -> Result<Response, Error> {
            let failed = |error: std::io::Error| Error::Other(format!("Spojení nelze připravit: {error}"));
            let dir = Exchange(crate::archive::private_temp_dir().map_err(Error::Other)?);
            let (headers, received, sent) = (dir.0.join("headers"), dir.0.join("received"), dir.0.join("sent"));
            // Tokens must not be seen in the list of processes, so everything goes through stdin.
            let mut config = format!("url = {}\nrequest = {}\n", quoted(&request.url), quoted(request.method));
            for (name, value) in &request.headers {
                config += &format!("header = {}\n", quoted(&format!("{name}: {value}")));
            }
            if let Some(body) = request.body {
                write_private(&sent, body).map_err(failed)?;
                config += &format!("data-binary = {}\n", quoted(&format!("@{}", sent.to_string_lossy())));
                config += "header = \"Expect:\"\n";
                if !request.headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("Content-Type")) {
                    config += "header = \"Content-Type: application/octet-stream\"\n";
                }
            }
            config += &format!("dump-header = {}\n", quoted(&headers.to_string_lossy()));
            config += &format!("output = {}\n", quoted(&received.to_string_lossy()));

            let mut command = Command::new(program());
            // The first option skips ~/.curlrc.
            command
                .args(["-q", "--silent", "--show-error", "--globoff", "--connect-timeout", "20"])
                .args(["--speed-limit", "1", "--speed-time", "120", "--write-out", "%{http_code}"])
                .args(["--proto", if cfg!(test) { "=https,http" } else { "=https" }, "--config", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
            }
            let mut child = command.spawn().map_err(|error| Error::Other(format!("Nelze spustit program curl: {error}")))?;
            // A failure shows in the result of the program.
            let _ = child.stdin.take().map(|mut stdin| stdin.write_all(config.as_bytes()));
            let mut pause = Duration::from_millis(2);
            loop {
                if child.try_wait().map_err(failed)?.is_some() {
                    break;
                }
                if cancel.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::Cancelled);
                }
                if output.is_some() {
                    progress(fs::metadata(&received).map_or(0, |metadata| metadata.len()));
                }
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(100));
            }
            let result = child.wait_with_output().map_err(failed)?;
            if !result.status.success() {
                let reason = String::from_utf8_lossy(&result.stderr).trim().to_owned();
                return Err(Error::Other(format!("Spojení se službou selhalo. {reason}")));
            }
            let status = String::from_utf8_lossy(&result.stdout).trim().parse().unwrap_or(0);
            let text = fs::read(&headers).unwrap_or_default();
            let text = String::from_utf8_lossy(&text);
            let mut response = Response { status, ..Response::default() };
            for line in text.lines() {
                // A proxy or "100 Continue" puts headers of its own before those of the answer.
                if line.starts_with("HTTP/") {
                    response.headers = Default::default();
                }
                let Some((name, value)) = line.split_once(':') else { continue };
                for header in Header::ALL {
                    if name.eq_ignore_ascii_case(header.name()) {
                        response.headers[header as usize] = Some(value.trim().to_owned());
                    }
                }
            }
            match output {
                Some(output) if response.is_success() => {
                    if received.exists() {
                        // Usually another file system.
                        let copied = fs::rename(&received, output).or_else(|_| fs::copy(&received, output).map(drop));
                        copied.map_err(|error| Error::Other(error.to_string()))?;
                    } else {
                        fs::File::create(output).map_err(|error| Error::Other(error.to_string()))?;
                    }
                }
                _ => response.body = fs::read(&received).unwrap_or_default(),
            }
            Ok(response)
        }
    }

    #[cfg(not(windows))]
    fn program() -> std::path::PathBuf {
        "curl".into()
    }

    /// The one of Windows, not another one that happens to be in PATH.
    #[cfg(windows)]
    fn program() -> std::path::PathBuf {
        let system = std::env::var_os("SystemRoot").map_or_else(|| "C:\\Windows".into(), std::path::PathBuf::from);
        system.join("System32").join("curl.exe")
    }
}
