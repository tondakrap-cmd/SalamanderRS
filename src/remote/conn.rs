//! SSH connections: the system `ssh` runs the SFTP subsystem, authentication prompts go
//! through the askpass bridge, and an ssh ControlMaster lets further sessions (transfers)
//! reuse the authenticated connection without asking again.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::askpass::{self, AskpassServer, PromptKind};
use super::log;
use super::servers::{AuthMethod, Server};
use super::sftp::{Killer, Sftp, SftpError};
use crate::sodium::Secret;

/// Answers a question of the server; `None` when the user does not want to log in.
pub type PromptHandler = Box<dyn Fn(PromptKind, &str) -> Option<Secret> + Send + Sync>;

/// The error after the user has refused to answer.
pub const CANCELLED: &str = "připojení zrušeno";

/// Lets the user end a login, also while it is waiting for the server.
#[derive(Default)]
pub struct Cancel(Mutex<CancelState>);

#[derive(Default)]
struct CancelState {
    cancelled: bool,
    end: Option<Box<dyn FnOnce() + Send>>,
}

impl Cancel {
    fn state(&self) -> MutexGuard<'_, CancelState> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn cancel(&self) {
        let end = {
            let mut state = self.state();
            state.cancelled = true;
            state.end.take()
        };
        if let Some(end) = end {
            end();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.state().cancelled
    }

    /// `end` interrupts what the login is waiting for from now on. It runs at once when the user
    /// has already cancelled.
    pub fn on_cancel(&self, end: impl FnOnce() + Send + 'static) {
        let mut state = self.state();
        if state.cancelled {
            drop(state);
            end();
        } else {
            state.end = Some(Box::new(end));
        }
    }
}

pub struct Connection {
    pub server: Server,
    pub home: PathBuf,
    control_path: PathBuf,
    browse: Mutex<Option<Sftp>>,
    sessions: Mutex<Sessions>,
    remembered: Arc<RememberedAnswers>,
    /// The user has stored a new password since.
    has_old_password: AtomicBool,
}

/// Sessions of a connection, also those that belong to running operations.
#[derive(Default)]
struct Sessions {
    open: Vec<Killer>,
    /// Nobody may open another one, not even who has got the connection before.
    closed: bool,
}

const CLOSED: &str = "server byl odpojen";

fn registry() -> &'static Mutex<HashMap<String, Arc<Connection>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<Connection>>>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

pub fn get(id: &str) -> Option<Arc<Connection>> {
    registry().lock().unwrap().get(id).cloned()
}

/// The connection when it was made with these settings. One with other settings stays connected:
/// closing it interrupts running operations, so the user has to agree first (see [`forget`]).
pub fn get_for(server: &Server) -> Option<Arc<Connection>> {
    get(&server.id).filter(|connection| {
        server.connects_like(&connection.server) && !connection.has_old_password.load(Ordering::Relaxed)
    })
}

/// Disconnects without waiting for the server.
pub fn forget(id: &str) {
    if let Some(connection) = get(id) {
        connection.unregister();
        connection.interrupt();
        std::thread::spawn(move || connection.disconnect());
    }
}

pub fn all() -> Vec<Arc<Connection>> {
    registry().lock().unwrap().values().cloned().collect()
}

/// `ssh` without a console: it must neither open a window (Windows) nor read secrets from a
/// terminal behind our back.
fn ssh_command() -> Command {
    let mut command = Command::new("ssh");
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    command
}

/// OpenSSH for Windows cannot share one connection between sessions (ControlMaster), so
/// every transfer logs in anew. Answers that led to a successful login are kept in memory
/// until the disconnect, so the user is not asked again for each of them.
struct RememberedAnswers {
    handler: PromptHandler,
    answers: Mutex<HashMap<String, Secret>>,
    connected: AtomicBool,
    /// Elsewhere ControlMaster makes this unnecessary and nothing is kept.
    enabled: bool,
}

impl RememberedAnswers {
    fn new(handler: PromptHandler, enabled: bool) -> Arc<RememberedAnswers> {
        Arc::new(RememberedAnswers { handler, answers: Mutex::default(), connected: AtomicBool::new(false), enabled })
    }

    fn answer(&self, kind: PromptKind, prompt: &str) -> Option<Secret> {
        if !self.enabled || !matches!(kind, PromptKind::Password | PromptKind::Passphrase) {
            return (self.handler)(kind, prompt);
        }
        if self.connected.load(Ordering::Relaxed) {
            if let Some(answer) = self.answers.lock().unwrap().get(prompt) {
                return Some(answer.clone_secret());
            }
        }
        let answer = (self.handler)(kind, prompt)?;
        self.answers.lock().unwrap().insert(prompt.to_owned(), answer.clone_secret());
        Some(answer)
    }
}

fn ssh_args(server: &Server, control_path: &Path) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if !cfg!(windows) {
        let control_path = format!("ControlPath={}", control_path.to_string_lossy());
        args.extend(["-o", "ControlMaster=auto", "-o", &control_path, "-o", "ControlPersist=300"].map(String::from));
    }
    args.extend([
        "-o", "ServerAliveInterval=30",
        "-o", "ServerAliveCountMax=3",
        "-o", "ConnectTimeout=20",
        "-o", "StrictHostKeyChecking=ask",
        "-o", "BatchMode=no",
        "-o", "NumberOfPasswordPrompts=3",
        "-p", &server.port.to_string(),
    ]
    .map(String::from));
    if !server.user.is_empty() {
        args.extend(["-l".to_owned(), server.user.clone()]);
    }
    match server.auth {
        AuthMethod::Password => args.extend(
            ["-o", "PreferredAuthentications=password,keyboard-interactive", "-o", "PubkeyAuthentication=no"]
                .map(String::from),
        ),
        AuthMethod::Key => args.extend(["-o", "PreferredAuthentications=publickey"].map(String::from)),
        AuthMethod::Auto => {}
    }
    if let Some(identity) = &server.identity {
        args.extend(["-i".to_owned(), identity.to_string_lossy().into_owned()]);
        if server.auth == AuthMethod::Key {
            args.extend(["-o".to_owned(), "IdentitiesOnly=yes".to_owned()]);
        }
    }
    args.extend(server.extra_args());
    args
}

/// Last meaningful ssh error lines, without the usual informational warnings.
fn describe_failure(error: &SftpError, stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("Warning: Permanently added"))
        .collect();
    if lines.is_empty() {
        error.to_string()
    } else {
        lines[lines.len().saturating_sub(4)..].join("\n")
    }
}

fn sftp_command(server: &Server, control_path: &Path) -> Command {
    let mut command = ssh_command();
    command
        .args(ssh_args(server, control_path))
        .arg("-s")
        .arg("--")
        .arg(&server.host)
        .arg("sftp");
    command
}

fn spawn_sftp(server: &Server, control_path: &Path, answers: &Arc<RememberedAnswers>, cancel: &Cancel) -> Result<Sftp, String> {
    let answers = Arc::clone(answers);
    open_session(sftp_command(server, control_path), move |kind, prompt| answers.answer(kind, prompt), cancel)
}

/// Ends the process that shares the connection with other sessions.
fn end_master(server: &Server, control_path: &Path) {
    if cfg!(windows) {
        return;
    }
    let _ = ssh_command()
        .args([
            "-o".to_owned(),
            format!("ControlPath={}", control_path.to_string_lossy()),
            "-O".to_owned(),
            "exit".to_owned(),
            "-p".to_owned(),
            server.port.to_string(),
        ])
        .args(if server.user.is_empty() { vec![] } else { vec!["-l".to_owned(), server.user.clone()] })
        .arg("--")
        .arg(&server.host)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn home(sftp: &mut Sftp, cancel: &Cancel) -> Result<PathBuf, String> {
    sftp.realpath(Path::new(".")).map(PathBuf::from).map_err(|error| match cancel.is_cancelled() {
        true => CANCELLED.to_owned(),
        false => error.to_string(),
    })
}

/// Runs ssh and waits until its session is open. ssh would take a question without an answer for
/// a wrong one, tell it to the server and ask again, so it ends with the first one. `cancel`
/// ends it, too, until somebody else sets what is to be ended.
fn open_session(
    mut command: Command,
    answer: impl Fn(PromptKind, &str) -> Option<Secret> + Send + Sync + 'static,
    cancel: &Cancel,
) -> Result<Sftp, String> {
    if cancel.is_cancelled() {
        return Err(CANCELLED.to_owned());
    }
    let process = Arc::new(Mutex::new(None));
    let cancelled = Arc::new(AtomicBool::new(false));
    let handler = {
        let (process, cancelled) = (Killer::new(&process), Arc::clone(&cancelled));
        move |kind, prompt: &str| {
            let answer = if cancelled.load(Ordering::Relaxed) { None } else { answer(kind, prompt) };
            if answer.is_none() {
                cancelled.store(true, Ordering::Relaxed);
                process.kill();
            }
            answer
        }
    };
    let askpass = AskpassServer::start(Box::new(handler)).map_err(|error| format!("Nelze spustit askpass: {error}"))?;
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (key, value) in askpass.environment() {
        command.env(key, value);
    }
    let mut child = command.spawn().map_err(|error| format!("Nelze spustit ssh: {error}"))?;
    let stderr = child.stderr.take();
    *process.lock().unwrap() = Some(child);
    if cancelled.load(Ordering::Relaxed) {
        Killer::new(&process).kill();
    }
    let killer = Killer::new(&process);
    cancel.on_cancel(move || killer.kill());
    let stderr_text = Arc::new(Mutex::new(String::new()));
    let reader = stderr.map(|mut stderr| {
        let text = Arc::clone(&stderr_text);
        std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            while let Ok(read) = stderr.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                let mut text = text.lock().unwrap();
                text.push_str(&String::from_utf8_lossy(&buffer[..read]));
                if text.len() > 16 * 1024 {
                    let mut cut = text.len() - 16 * 1024;
                    while !text.is_char_boundary(cut) {
                        cut += 1;
                    }
                    text.drain(..cut);
                }
            }
        })
    });
    Sftp::from_shared(process, Some(Arc::clone(&stderr_text))).map_err(|error| {
        if cancelled.load(Ordering::Relaxed) || cancel.is_cancelled() {
            return CANCELLED.to_owned();
        }
        // ssh has exited; give the reader a moment to collect its last words.
        if let Some(reader) = reader {
            let started = Instant::now();
            while !reader.is_finished() && started.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let text = stderr_text.lock().unwrap().clone();
        describe_failure(&error, &text)
    })
}

impl Connection {
    /// Connects (blocking; run in a worker thread). `handler` answers ssh prompts.
    pub fn connect(server: Server, handler: PromptHandler, cancel: &Cancel) -> Result<Arc<Connection>, String> {
        server.validate()?;
        let label = server.label();
        let dir = askpass::runtime_dir().map_err(|error| format!("Nelze vytvořit runtime adresář: {error}"))?;
        let remembered = RememberedAnswers::new(handler, cfg!(windows));
        // Never shared with an older connection to a server with the same id: ssh would go on
        // through it to the old address, and its end would take this one with it.
        let control_path = dir.join(format!("cm-{}", crate::sodium::random_hex(8)));
        log::log(&label, "CONNECT", &format!("ověření: {}", server.auth.label()));
        let result = spawn_sftp(&server, &control_path, &remembered, cancel).and_then(|mut sftp| {
            let home = home(&mut sftp, cancel)?;
            Ok((sftp, home))
        });
        let (sftp, home) = match result {
            Ok(value) => value,
            Err(error) => {
                log::log(&label, "ERROR", &format!("připojení selhalo: {error}"));
                // It may already run on its own.
                if cancel.is_cancelled() {
                    end_master(&server, &control_path);
                }
                return Err(error);
            }
        };
        remembered.connected.store(true, Ordering::Relaxed);
        log::log(&label, "CONNECTED", &format!("SFTP v{}, domov {}", sftp.version, super::path_text(&home)));
        let sessions = Mutex::new(Sessions { open: vec![sftp.killer()], closed: false });
        let connection = Arc::new(Connection {
            server,
            home,
            control_path,
            browse: Mutex::new(Some(sftp)),
            sessions,
            remembered,
            has_old_password: AtomicBool::new(false),
        });
        if cancel.is_cancelled() {
            connection.disconnect();
            return Err(CANCELLED.to_owned());
        }
        registry()
            .lock()
            .unwrap()
            .insert(connection.server.id.clone(), Arc::clone(&connection));
        Ok(connection)
    }

    /// The user has stored a new password: the next choice of the server logs in anew, and until
    /// then a transfer asks rather than offers the old one again and again.
    pub fn password_changed(&self) {
        self.has_old_password.store(true, Ordering::Relaxed);
        self.remembered.answers.lock().unwrap().clear();
    }

    pub fn label(&self) -> String {
        self.server.label()
    }

    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        self.sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// This connection, or the current one when the user has connected to the same server again.
    pub fn current(self: &Arc<Self>) -> Arc<Connection> {
        get(&self.server.id).filter(|current| current.server.same_target(&self.server)).unwrap_or_else(|| Arc::clone(self))
    }

    /// A separate SFTP session for a long transfer, multiplexed over the ControlMaster.
    pub fn session(&self) -> Result<Sftp, String> {
        if self.sessions().closed {
            return Err(CLOSED.to_owned());
        }
        self.track(spawn_sftp(&self.server, &self.control_path, &self.remembered, &Cancel::default())?)
    }

    /// Notes a session, unless the connection was closed while it was being opened.
    fn track(&self, session: Sftp) -> Result<Sftp, String> {
        let mut sessions = self.sessions();
        if sessions.closed {
            session.killer().kill();
            return Err(CLOSED.to_owned());
        }
        sessions.open.retain(Killer::is_needed);
        sessions.open.push(session.killer());
        Ok(session)
    }

    /// Ends what runs over this connection. Without a ControlMaster (Windows) each session has a
    /// connection of its own and would go on, e.g. delete what it has moved.
    fn interrupt(&self) {
        let mut sessions = self.sessions();
        sessions.closed = true;
        sessions.open.drain(..).for_each(|session| session.kill());
    }

    /// Runs `operation` on the shared browsing session, reconnecting once if it died.
    pub fn browse<R>(&self, operation: impl Fn(&mut Sftp) -> Result<R, SftpError>) -> Result<R, String> {
        let mut session = self.browse.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for attempt in 0..2 {
            if session.is_none() {
                *session = Some(self.session()?);
            }
            match operation(session.as_mut().expect("session present")) {
                Ok(value) => return Ok(value),
                Err(error) if error.is_connection() && attempt == 0 => *session = None,
                Err(error) => return Err(error.to_string()),
            }
        }
        unreachable!("the loop returns on the second attempt")
    }

    /// Command line for an interactive shell in `dir`, reusing the ControlMaster.
    pub fn terminal_command(&self, dir: &Path) -> Vec<String> {
        let mut command = vec!["ssh".to_owned()];
        command.extend(ssh_args(&self.server, &self.control_path));
        let quoted = format!("'{}'", super::path_text(dir).replace('\'', "'\\''"));
        command.extend([
            "-t".to_owned(),
            "--".to_owned(),
            self.server.host.clone(),
            format!("cd {quoted} && exec \"$SHELL\" -l"),
        ]);
        command
    }

    /// Leaves a newer connection to the same server registered.
    fn unregister(&self) {
        let mut registry = registry().lock().unwrap();
        if registry.get(&self.server.id).is_some_and(|current| std::ptr::eq(&**current, self)) {
            registry.remove(&self.server.id);
            drop(registry);
            log::log(&self.label(), "DISCONNECT", "");
        }
    }

    /// Closes the sessions and the ControlMaster.
    pub fn disconnect(&self) {
        self.unregister();
        // First, because browsing may be waiting for the server.
        self.interrupt();
        *self.browse.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        end_master(&self.server, &self.control_path);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Test server set up by the developer (see README): 127.0.0.1:2222 with a key.
    pub fn test_server(known_hosts: &Path) -> Option<Server> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let key = home.join("srs-sshtest/client_ed25519");
        if !key.is_file() || std::net::TcpStream::connect("127.0.0.1:2222").is_err() {
            eprintln!("test sshd on 127.0.0.1:2222 not available, skipping");
            return None;
        }
        let mut server = Server::new();
        server.id = format!("test{}", crate::sodium::random_hex(4));
        server.host = "127.0.0.1".to_owned();
        server.port = 2222;
        server.auth = AuthMethod::Key;
        server.identity = Some(key);
        server.options = format!("-o UserKnownHostsFile={}", known_hosts.to_string_lossy());
        Some(server)
    }

    #[test]
    fn ssh_arguments_never_put_host_before_options() {
        let mut server = Server::new();
        server.host = "example.com".to_owned();
        server.user = "me".to_owned();
        server.auth = AuthMethod::Password;
        let args = ssh_args(&server, Path::new("/run/x/cm-1"));
        assert_eq!(args.contains(&"ControlPath=/run/x/cm-1".to_owned()), cfg!(unix));
        assert!(args.contains(&"PubkeyAuthentication=no".to_owned()));
        assert!(!args.contains(&"example.com".to_owned()));
    }

    /// Registered like a real connection, but without ssh.
    pub fn registered(server: &Server, session: Option<Sftp>) -> Arc<Connection> {
        with_answers(server, session, RememberedAnswers::new(Box::new(|_, _| None), true))
    }

    fn with_answers(server: &Server, session: Option<Sftp>, remembered: Arc<RememberedAnswers>) -> Arc<Connection> {
        let sessions = Mutex::new(Sessions { open: session.iter().map(Sftp::killer).collect(), closed: false });
        let connection = Arc::new(Connection {
            server: server.clone(),
            home: PathBuf::from("/"),
            control_path: std::env::temp_dir().join(format!("cm-{}", crate::sodium::random_hex(8))),
            browse: Mutex::new(session),
            sessions,
            remembered,
            has_old_password: AtomicBool::new(false),
        });
        registry().lock().unwrap().insert(server.id.clone(), Arc::clone(&connection));
        connection
    }

    /// As if `session` was opened by [`Connection::session`].
    pub fn with_session(connection: &Connection, session: Sftp) -> Sftp {
        connection.track(session).unwrap()
    }

    /// The server does not answer to browsing until this is dropped.
    pub fn delay(connection: &Connection) -> MutexGuard<'_, Option<Sftp>> {
        connection.browse.lock().unwrap()
    }

    #[test]
    fn disconnecting_ends_only_sessions_of_the_connection() {
        let open = || crate::remote::sftp::tests::local_session();
        let (Some(browsing), Some(job), Some(late), Some(other)) = (open(), open(), open(), open()) else { return };
        let server = |host: &str| Server { host: host.to_owned(), ..Server::new() };
        let (closed, kept) = (registered(&server("a.invalid"), Some(browsing)), registered(&server("b.invalid"), None));
        let (mut job, mut other) = (with_session(&closed, job), with_session(&kept, other));
        assert!(job.stat(Path::new("/")).is_ok() && closed.browse(|sftp| sftp.stat(Path::new("/"))).is_ok());
        closed.disconnect();
        assert!(job.stat(Path::new("/")).is_err());
        assert_eq!(closed.browse(|sftp| sftp.stat(Path::new("/"))).err().unwrap(), CLOSED);
        // One that was only being opened.
        assert_eq!(closed.track(late).err().unwrap(), CLOSED);
        assert!(other.stat(Path::new("/")).is_ok());
        kept.disconnect();
    }

    /// ssh is replaced by a program that asks three times and does not end by itself.
    #[cfg(unix)]
    #[test]
    fn refused_question_ends_the_login() {
        let temp = tempfile::tempdir().unwrap();
        let address = temp.path().join("address");
        let run = |answer: Option<&'static str>| {
            let mut command = Command::new("sh");
            command.args(["-c", "printf '%s\\n%s' \"$SALAMANDER_ASKPASS_TOKEN\" \"$SALAMANDER_ASKPASS_SOCKET\" > \"$0.new\"; mv \"$0.new\" \"$0\"; exec sleep 5"]).arg(&address);
            let asked = Arc::new(Mutex::new(0));
            let count = Arc::clone(&asked);
            let asking = std::thread::spawn({
                let address = address.clone();
                move || {
                    let started = Instant::now();
                    while !address.exists() && started.elapsed() < Duration::from_secs(5) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    let text = std::fs::read_to_string(&address).unwrap();
                    std::fs::remove_file(&address).unwrap();
                    let (token, socket) = text.split_once('\n').unwrap();
                    for _ in 0..3 {
                        let _ = askpass::request(Path::new(socket), token, "me@host's password: ");
                    }
                }
            });
            let started = Instant::now();
            let result = open_session(command, move |_, _| {
                *count.lock().unwrap() += 1;
                answer.map(Secret::from_str)
            }, &Cancel::default());
            let elapsed = started.elapsed();
            asking.join().unwrap();
            let asked = *asked.lock().unwrap();
            (result.err().unwrap(), asked, elapsed)
        };
        let (error, asked, elapsed) = run(None);
        assert_eq!((error.as_str(), asked), (CANCELLED, 1));
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
        let (error, asked, _) = run(Some("wrong"));
        assert!(error != CANCELLED && asked == 3, "{error}");
    }

    /// ssh is replaced by a program that opens the session and then says nothing more.
    #[cfg(unix)]
    #[test]
    fn cancelling_ends_ssh_that_waits_for_the_server() {
        let command = |answer: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", &format!("{answer}exec sleep 20")]);
            command
        };
        // The first one does not even answer that the session is open.
        for answer in ["", r"printf '\000\000\000\005\002\000\000\000\003'; "] {
            let cancel = Arc::new(Cancel::default());
            let cancelling = std::thread::spawn({
                let cancel = Arc::clone(&cancel);
                move || {
                    std::thread::sleep(Duration::from_millis(500));
                    cancel.cancel();
                }
            });
            let started = Instant::now();
            let result = open_session(command(answer), |_, _| None, &cancel).and_then(|mut sftp| {
                assert!(!answer.is_empty() && !cancel.is_cancelled());
                home(&mut sftp, &cancel)
            });
            // Its output is closed only by its end.
            assert_eq!(result.unwrap_err(), CANCELLED);
            assert!(started.elapsed() < Duration::from_secs(5));
            cancelling.join().unwrap();
            assert_eq!(open_session(command(answer), |_, _| None, &cancel).err().unwrap(), CANCELLED);
        }
    }

    #[test]
    fn cancelling_before_there_is_something_to_end() {
        let ended = Arc::new(Mutex::new(Vec::new()));
        let end = |name: &'static str| {
            let ended = Arc::clone(&ended);
            move || ended.lock().unwrap().push(name)
        };
        let cancel = Cancel::default();
        cancel.on_cancel(end("replaced"));
        cancel.on_cancel(end("current"));
        cancel.cancel();
        cancel.cancel();
        cancel.on_cancel(end("late"));
        assert!(cancel.is_cancelled() && *ended.lock().unwrap() == ["current", "late"]);
    }

    #[test]
    fn new_password_needs_another_connection() {
        let server = Server { host: "a.invalid".to_owned(), save_password: true, ..Server::new() };
        let answers = Mutex::new(vec!["new", "old"]);
        let handler = move |_, _: &str| answers.lock().unwrap().pop().map(Secret::from_str);
        let remembered = RememberedAnswers::new(Box::new(handler), true);
        let connection = with_answers(&server, None, remembered);
        let answer = || connection.remembered.answer(PromptKind::Password, "password:").unwrap().as_bytes().to_vec();
        assert_eq!(answer(), b"old");
        connection.remembered.connected.store(true, Ordering::Relaxed);
        assert_eq!(answer(), b"old");
        assert!(get_for(&Server { save_password: false, ..server.clone() }).is_some());

        connection.password_changed();
        assert_eq!(answer(), b"new");
        assert!(get_for(&server).is_none() && get(&server.id).is_some());
        connection.disconnect();
    }

    #[test]
    fn other_settings_need_another_connection() {
        let server = Server { host: "old.invalid".to_owned(), user: "me".to_owned(), ..Server::new() };
        let old = registered(&server, None);
        let is_old = |server: &Server| get_for(server).is_some_and(|connection| Arc::ptr_eq(&connection, &old));

        assert!(is_old(&server));
        assert!(is_old(&Server { name: "jiné jméno".to_owned(), save_password: !server.save_password, ..server.clone() }));
        let moved = Server { host: "new.invalid".to_owned(), ..server.clone() };
        for changed in [
            moved.clone(),
            Server { port: 2222, ..server.clone() },
            Server { user: "you".to_owned(), ..server.clone() },
            Server { auth: AuthMethod::Password, ..server.clone() },
            Server { identity: Some("/key".into()), ..server.clone() },
            Server { options: "-o ProxyJump=bastion".to_owned(), ..server.clone() },
        ] {
            assert!(get_for(&changed).is_none(), "{changed:?}");
        }
        // Only the user may decide to interrupt what runs over it.
        assert!(is_old(&server));

        // Nobody gets it from now on, however long its end takes, and who has got it before, e.g.
        // a file opened by F4, does not connect again.
        assert!(Arc::ptr_eq(&old.current(), &old));
        forget(&server.id);
        assert!(get(&server.id).is_none());
        assert_eq!(old.session().err().unwrap(), CLOSED);
        // The old one does not take the new one with it.
        let new = registered(&moved, None);
        old.disconnect();
        assert!(get_for(&moved).is_some_and(|connection| Arc::ptr_eq(&connection, &new)));
        // Nor does it go to another server.
        assert!(Arc::ptr_eq(&old.current(), &old));
        new.disconnect();
        assert!(get(&server.id).is_none());
        let again = registered(&Server { name: "jiné jméno".to_owned(), ..server }, None);
        assert!(Arc::ptr_eq(&old.current(), &again));
        again.disconnect();
    }

    #[test]
    fn new_settings_do_not_go_through_the_old_connection() {
        let temp = tempfile::tempdir().unwrap();
        let known_hosts = temp.path().join("known_hosts");
        let Some(server) = test_server(&known_hosts) else { return };
        let keys = Command::new("ssh-keyscan")
            .args(["-p", "2222", "-t", "ed25519", "127.0.0.1", "localhost"])
            .output()
            .unwrap();
        std::fs::write(&known_hosts, &keys.stdout).unwrap();
        let connect = |server: &Server| Connection::connect(server.clone(), Box::new(|_, _| None), &Cancel::default());
        let old = connect(&server).unwrap();
        // Nobody listens there, so only the old connection could answer.
        assert!(connect(&Server { port: 1, ..server.clone() }).is_err());

        let moved = Server { host: "localhost".to_owned(), ..server };
        assert!(get_for(&moved).is_none());
        let new = connect(&moved).unwrap();
        old.disconnect();
        assert!(get_for(&moved).is_some_and(|connection| Arc::ptr_eq(&connection, &new)));
        // The session that was open and another one over the same ssh.
        let mut browse = new.browse.lock().unwrap();
        assert!(browse.as_mut().unwrap().stat(Path::new("/etc")).unwrap().is_dir());
        drop(browse);
        assert!(cfg!(windows) || new.control_path.exists() && !old.control_path.exists());
        assert!(new.session().unwrap().stat(Path::new("/etc")).unwrap().is_dir());
        new.disconnect();
    }

    #[test]
    fn connects_through_real_ssh_with_host_key_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let known_hosts = temp.path().join("known_hosts");
        let Some(server) = test_server(&known_hosts) else { return };
        // The askpass helper is the application binary; tests run as a different binary,
        // so this test exercises everything except the helper by pre-trusting the key.
        let status = Command::new("ssh-keyscan")
            .args(["-p", "2222", "-t", "ed25519", "127.0.0.1"])
            .output()
            .unwrap();
        std::fs::write(&known_hosts, &status.stdout).unwrap();
        let connection = Connection::connect(server, Box::new(|_, _| None), &Cancel::default()).unwrap();
        assert!(connection.home.is_absolute());
        let listing = connection.browse(|sftp| sftp.read_dir(Path::new("/etc"))).unwrap();
        assert!(listing.iter().any(|entry| entry.name == "hostname"));
        // A second session reuses the ControlMaster.
        let mut session = connection.session().unwrap();
        assert!(session.stat(Path::new("/etc/hostname")).unwrap().is_file());
        drop(session);
        connection.disconnect();
        assert!(get(&connection.server.id).is_none());
    }

    #[test]
    fn unknown_host_key_is_refused_without_confirmation() {
        let temp = tempfile::tempdir().unwrap();
        let known_hosts = temp.path().join("known_hosts");
        let Some(server) = test_server(&known_hosts) else { return };
        let error = Connection::connect(server, Box::new(|_, _| None), &Cancel::default()).err().unwrap();
        assert!(error.to_lowercase().contains("host key verification failed"), "{error}");
    }
}
