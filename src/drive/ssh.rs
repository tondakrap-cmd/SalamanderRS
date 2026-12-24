//! SSH connections for systems without the `ssh` program. The library is asynchronous; this
//! module turns it into blocking streams for the SFTP client in `remote::sftp`.

use std::borrow::Cow;
use std::fmt::Display;
use std::fs;
use std::future::Future;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse as Reply};
use russh::keys::{self, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyBase64, PublicKeyOrCertificate};
use russh::{ChannelStream, Disconnect, MethodKind, MethodSet, Preferred};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::runtime::Runtime;

use super::servers::{Answer, AuthMethod, Question, Server, Servers};
use super::{other, Error, Result};
use crate::remote::log::log;
use crate::remote::sftp::Sftp;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// For one answer of the server.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a connection that has been idle may take to prove that it still works.
const PING_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an open channel may be silent in the middle of an operation. The connection can
/// work and answer keepalives even when the SFTP server behind it has stopped.
const SILENCE: Duration = Duration::from_secs(60);
/// The same after the user cancelled: replies on their way are awaited, so that the channel can
/// be used again and an incomplete file removed.
const SILENCE_CANCELLED: Duration = Duration::from_secs(5);
const ATTEMPTS: usize = 3;

pub(super) fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(2).thread_name("ssh").enable_all().build().expect("threads for SSH cannot start")
    })
}

/// Waits for `work`, but neither after `cancel` nor longer than `limit`.
async fn within<T, E: Display>(limit: Duration, cancel: &AtomicBool, work: impl Future<Output = std::result::Result<T, E>>) -> Result<T> {
    let cancelled = async {
        while !cancel.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        // What has been cancelled before must not end with another error.
        biased;
        () = cancelled => Err(Error::Cancelled),
        result = work => result.map_err(|error| Error::Other(error.to_string())),
        () = tokio::time::sleep(limit) => other("server neodpovídá"),
    }
}

/// Waits for the server during an operation, but not when it stays silent.
fn attend(cancelled: &AtomicBool, work: impl Future<Output = io::Result<usize>>) -> io::Result<usize> {
    let silence = async {
        let start = tokio::time::Instant::now();
        let limit = || if cancelled.load(Ordering::Relaxed) { SILENCE_CANCELLED } else { SILENCE };
        while start.elapsed() < limit() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    runtime().block_on(async {
        tokio::select! {
            biased;
            result = work => result,
            () = silence => Err(io::Error::new(io::ErrorKind::TimedOut, "server neodpovídá")),
        }
    })
}

/// An SFTP session whose streams know when the running operation was cancelled.
pub struct Channel {
    sftp: Sftp,
    cancelled: Arc<AtomicBool>,
}

impl Channel {
    /// Runs `work`; `cancel` also ends its waiting for a server that has stopped.
    pub fn run<T>(&mut self, cancel: &AtomicBool, work: impl FnOnce(&mut Sftp) -> T) -> T {
        watch(cancel, &self.cancelled, || work(&mut self.sftp))
    }
}

/// Copies `cancel` to `copy` while `work` runs. The streams live longer than `cancel`, so they
/// cannot borrow it.
fn watch<T>(cancel: &AtomicBool, copy: &AtomicBool, work: impl FnOnce() -> T) -> T {
    copy.store(cancel.load(Ordering::Relaxed), Ordering::Relaxed);
    std::thread::scope(|scope| {
        // Dropped after the work, even when it panics, which ends the thread.
        let (_running, ended) = mpsc::channel::<()>();
        // Without the thread the longer limit still applies.
        let _ = std::thread::Builder::new().name("ssh-cancel".to_owned()).spawn_scoped(scope, move || {
            while ended.recv_timeout(Duration::from_millis(100)) == Err(mpsc::RecvTimeoutError::Timeout) {
                if cancel.load(Ordering::Relaxed) {
                    copy.store(true, Ordering::Relaxed);
                    break;
                }
            }
        });
        work()
    })
}

/// What the user entered; kept only in memory for connecting again.
#[derive(Default)]
pub struct Secrets {
    password: Option<String>,
    passphrase: Option<String>,
}

/// Compares the key of the server with the known ones; the questions come later.
struct Client {
    known: Vec<(String, String)>,
    shown: Arc<Mutex<Option<PublicKey>>>,
}

fn known_form(key: &PublicKey) -> (String, String) {
    (key.algorithm().as_str().to_owned(), key.public_key_base64())
}

/// The server has no reason to open channels; `$reply` refuses them when it is dropped.
macro_rules! refuse {
    ($($name:ident($($argument:ty),*);)*) => {$(
        #[allow(clippy::too_many_arguments)]
        async fn $name(&mut self, _: russh::Channel<client::Msg>, $(_: $argument,)* _: client::ChannelOpenHandle, _: &mut client::Session) -> std::result::Result<(), russh::Error> {
            Ok(())
        }
    )*};
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> std::result::Result<bool, russh::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else { return Ok(false) };
        *self.shown.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(key.clone());
        Ok(self.known.contains(&known_form(key)))
    }

    refuse! {
        server_channel_open_forwarded_tcpip(&str, u32, &str, u32);
        server_channel_open_forwarded_streamlocal(&str);
        server_channel_open_agent_forward();
        server_channel_open_session();
        server_channel_open_direct_tcpip(&str, u32, &str, u32);
        server_channel_open_direct_streamlocal(&str);
        server_channel_open_x11(&str, u32);
    }
}

/// An authenticated connection.
pub struct Session {
    handle: client::Handle<Client>,
    /// Fingerprint of the key of the server.
    pub fingerprint: String,
}

impl Session {
    pub fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    /// Asks the server whether it is still there.
    pub fn responds(&self) -> bool {
        runtime().block_on(async { matches!(tokio::time::timeout(PING_TIMEOUT, self.handle.send_ping()).await, Ok(Ok(()))) }) && !self.is_closed()
    }

    pub fn close(&self) {
        let _ = runtime().block_on(async {
            tokio::time::timeout(PING_TIMEOUT, self.handle.disconnect(Disconnect::ByApplication, "", "")).await
        });
    }

    /// Starts another SFTP session in this connection.
    pub fn open(&self, cancel: &AtomicBool) -> Result<Channel> {
        let stream = runtime().block_on(async {
            let channel = within(ANSWER_TIMEOUT, cancel, self.handle.channel_open_session()).await?;
            within(ANSWER_TIMEOUT, cancel, channel.request_subsystem(true, "sftp")).await?;
            Ok::<Stream, Error>(channel.into_stream())
        })?;
        let (reader, writer) = tokio::io::split(stream);
        let cancelled = Arc::new(AtomicBool::new(false));
        let reader = Reader { half: Some(reader), cancelled: Arc::clone(&cancelled) };
        let writer = Writer { half: Some(writer), cancelled: Arc::clone(&cancelled) };
        match watch(cancel, &cancelled, || Sftp::new(Box::new(reader), Box::new(writer))) {
            Ok(sftp) => Ok(Channel { sftp, cancelled }),
            Err(_) if cancel.load(Ordering::Relaxed) => Err(Error::Cancelled),
            Err(error) => other(&format!("server nenabízí SFTP: {error}")),
        }
    }
}

type Stream = ChannelStream<client::Msg>;

struct Reader {
    half: Option<ReadHalf<Stream>>,
    cancelled: Arc<AtomicBool>,
}

struct Writer {
    half: Option<WriteHalf<Stream>>,
    cancelled: Arc<AtomicBool>,
}

impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.half.as_mut().map_or(Ok(0), |half| attend(&self.cancelled, half.read(buffer)))
    }
}

impl Write for Writer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.half.as_mut().map_or(Ok(0), |half| attend(&self.cancelled, half.write(data)))
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(half) = &mut self.half else { return Ok(()) };
        attend(&self.cancelled, async { half.flush().await.map(|()| 0) }).map(drop)
    }
}

// The library closes the channel from a task, which needs the runtime.
impl Drop for Reader {
    fn drop(&mut self) {
        let _guard = runtime().enter();
        self.half = None;
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _guard = runtime().enter();
        self.half = None;
    }
}

/// Connects and signs in, with questions to the user where they are needed.
pub fn connect(servers: &Servers, server: &Server, secrets: &mut Secrets, cancel: &AtomicBool) -> Result<Session> {
    log(&server.label(), "CONNECT", "");
    let result = try_connect(servers, server, secrets, cancel);
    match &result {
        Ok(session) => log(&server.label(), "CONNECTED", &session.fingerprint),
        Err(error) => log(&server.label(), "FAILED", &error.to_string()),
    }
    result
}

fn try_connect(servers: &Servers, server: &Server, secrets: &mut Secrets, cancel: &AtomicBool) -> Result<Session> {
    let mut rounds = 0;
    loop {
        rounds += 1;
        let mut session = open(servers, server, cancel)?;
        let mut login = Login { servers, server, secrets, cancel, asked: false, again: false, save: None };
        let signed_in = runtime().block_on(login.run(&mut session.handle));
        // The server does not wait for a slow answer forever; what was entered is used again.
        let too_slow = login.asked && session.is_closed();
        match signed_in {
            Ok(()) => return Ok(session),
            Err(Error::Other(_)) if too_slow && rounds < ATTEMPTS => {}
            Err(error) => {
                session.close();
                return Err(error);
            }
        }
    }
}

/// Opens a connection to a server with a trusted key.
fn open(servers: &Servers, server: &Server, cancel: &AtomicBool) -> Result<Session> {
    loop {
        let known = servers.known_keys(server);
        let shown = Arc::new(Mutex::new(None));
        // The server has to show the kind of key that is known.
        let mut preferred = Preferred::default();
        let is_known = |algorithm: &keys::Algorithm| known.iter().any(|(name, _)| match algorithm {
            keys::Algorithm::Rsa { .. } => name == "ssh-rsa",
            algorithm => name == algorithm.as_str(),
        });
        let mut algorithms = preferred.key.into_owned();
        algorithms.sort_by_key(|algorithm| !is_known(algorithm));
        preferred.key = Cow::Owned(algorithms);
        let mut config = client::Config::default();
        config.preferred = preferred;
        config.keepalive_interval = Some(Duration::from_secs(10));
        let client = Client { known: known.clone(), shown: Arc::clone(&shown) };
        let result = runtime().block_on(async {
            let address = (server.host.as_str(), server.port);
            let socket = within(CONNECT_TIMEOUT, cancel, tokio::net::TcpStream::connect(address)).await?;
            let _ = socket.set_nodelay(true);
            within(ANSWER_TIMEOUT, cancel, client::connect_stream(Arc::new(config), socket, client)).await
        });
        let key: Option<PublicKey> = shown.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        let error = match (result, &key) {
            (Ok(handle), Some(key)) => return Ok(Session { handle, fingerprint: key.fingerprint(HashAlg::Sha256).to_string() }),
            (Ok(_), None) => return other("server neukázal svůj klíč"),
            (Err(Error::Cancelled), _) => return Err(Error::Cancelled),
            (Err(error), _) => error,
        };
        let Some(key) = key.filter(|key| !known.contains(&known_form(key))) else {
            return other(&format!("K serveru {} se nelze připojit: {error}", server.label()));
        };
        let (algorithm, encoded) = known_form(&key);
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        if !known.is_empty() {
            log(&server.label(), "KEY CHANGED", &format!("{algorithm} {fingerprint}"));
            return other(&format!(
                "KLÍČ SERVERU SE ZMĚNIL ({algorithm} {fingerprint}). Může jít o útok. Pokud o změně víte, \
                 použijte ve správě serverů „Zapomenout klíč serveru“."
            ));
        }
        let question = Question::HostKey { algorithm: algorithm.clone(), fingerprint: fingerprint.clone() };
        if servers.prompts.ask(&server.display_name(), &question).is_none() {
            return Err(Error::Cancelled);
        }
        servers.trust(server, &algorithm, &encoded)?;
        log(&server.label(), "KEY TRUSTED", &format!("{algorithm} {fingerprint}"));
    }
}

/// One attempt to sign in.
struct Login<'a> {
    servers: &'a Servers,
    server: &'a Server,
    secrets: &'a mut Secrets,
    cancel: &'a AtomicBool,
    /// The user was asked for something.
    asked: bool,
    /// The last password was refused.
    again: bool,
    /// Whether to store the entered password; `None` when it was not entered now.
    save: Option<bool>,
}

fn refused(result: AuthResult) -> Option<(MethodSet, bool)> {
    match result {
        AuthResult::Success => None,
        AuthResult::Failure { remaining_methods, partial_success } => Some((remaining_methods, partial_success)),
    }
}

impl Login<'_> {
    // The questions block; the connection lives in other threads of the runtime meanwhile.
    fn ask(&mut self, question: &Question) -> Result<Answer> {
        self.asked = true;
        self.servers.prompts.ask(&self.server.display_name(), question).ok_or(Error::Cancelled)
    }

    fn password(&mut self) -> Result<String> {
        if self.secrets.password.is_none() && !self.again {
            self.secrets.password = self.servers.password(&self.server.id);
        }
        if let Some(password) = &self.secrets.password {
            return Ok(password.clone());
        }
        let answer = self.ask(&Question::Password { again: self.again, save: self.server.save_password })?;
        self.save = Some(answer.save);
        self.secrets.password = Some(answer.text.clone());
        Ok(answer.text)
    }

    async fn run(&mut self, handle: &mut client::Handle<Client>) -> Result<()> {
        let user = &self.server.user;
        let Some((mut methods, _)) = refused(within(ANSWER_TIMEOUT, self.cancel, handle.authenticate_none(user)).await?) else {
            return Ok(());
        };
        let identity = self.server.identity.clone().filter(|_| self.server.auth != AuthMethod::Password);
        if let Some(file) = identity {
            let only_key = self.server.auth == AuthMethod::Key;
            match self.key(&file) {
                Ok(key) => match self.offer(handle, key).await? {
                    None => return Ok(()),
                    // The key was right, but the server wants something more.
                    Some((remaining, true)) => methods = remaining,
                    Some(_) if only_key => return other("Server klíč odmítl."),
                    Some((remaining, false)) => methods = remaining,
                },
                Err(Error::Other(error)) if !only_key => log(&self.server.label(), "KEY UNUSABLE", &error),
                Err(error) => return Err(error),
            }
        }
        for _ in 0..ATTEMPTS {
            let (by_password, by_questions) = (methods.contains(&MethodKind::Password), methods.contains(&MethodKind::KeyboardInteractive));
            if !by_password && !by_questions {
                return other(if handle.is_closed() { "Server ukončil spojení." } else { "Server neumožňuje přihlášení heslem." });
            }
            if by_password {
                let password = self.password()?;
                match refused(within(ANSWER_TIMEOUT, self.cancel, handle.authenticate_password(user, password)).await?) {
                    None => return self.accepted(),
                    Some((remaining, true)) => {
                        methods = remaining;
                        continue;
                    }
                    Some(_) => {}
                }
            }
            if by_questions && self.questions(handle).await? {
                return self.accepted();
            }
            if handle.is_closed() {
                return other("Server ukončil spojení.");
            }
            log(&self.server.label(), "REFUSED", "password");
            self.secrets.password = None;
            self.again = true;
        }
        other("Přihlášení selhalo: server heslo odmítl.")
    }

    fn accepted(&mut self) -> Result<()> {
        // The connection works even when the password cannot be stored.
        if let (Some(true), Some(password)) = (self.save, &self.secrets.password) {
            if let Err(error) = self.servers.store_password(&self.server.id, password) {
                log(&self.server.label(), "PASSWORD NOT STORED", &error.to_string());
            }
        }
        Ok(())
    }

    fn key(&mut self, file: &std::path::Path) -> Result<PrivateKey> {
        let name = file.to_string_lossy().into_owned();
        let unusable = |error: &dyn Display| Error::Other(format!("Klíč {name} nejde použít: {error}"));
        let length = fs::metadata(file).map_err(|error| unusable(&error))?.len();
        if length > 1 << 20 {
            return Err(unusable(&"soubor je příliš velký"));
        }
        let text = fs::read_to_string(file).map_err(|error| unusable(&error))?;
        match keys::decode_secret_key(&text, None) {
            Err(keys::Error::KeyIsEncrypted) => {}
            result => return result.map_err(|error| unusable(&error)),
        }
        for attempt in 0..ATTEMPTS {
            let passphrase = match self.secrets.passphrase.take() {
                Some(passphrase) => passphrase,
                None => self.ask(&Question::Passphrase { file: name.clone(), again: attempt > 0 })?.text,
            };
            if let Ok(key) = keys::decode_secret_key(&text, Some(&passphrase)) {
                self.secrets.passphrase = Some(passphrase);
                return Ok(key);
            }
        }
        Err(unusable(&"heslo klíče nesouhlasí"))
    }

    async fn offer(&mut self, handle: &mut client::Handle<Client>, key: PrivateKey) -> Result<Option<(MethodSet, bool)>> {
        let hash = match key.algorithm() {
            keys::Algorithm::Rsa { .. } => {
                // Servers that do not tell are new enough for SHA-2.
                within(ANSWER_TIMEOUT, self.cancel, handle.best_supported_rsa_hash()).await?.unwrap_or(Some(HashAlg::Sha512))
            }
            _ => None,
        };
        let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
        Ok(refused(within(ANSWER_TIMEOUT, self.cancel, handle.authenticate_publickey(&self.server.user, key)).await?))
    }

    /// Answers the questions of the server: the one for a password by itself, others with the user.
    async fn questions(&mut self, handle: &mut client::Handle<Client>) -> Result<bool> {
        let mut reply = within(ANSWER_TIMEOUT, self.cancel, handle.authenticate_keyboard_interactive_start(&self.server.user, None)).await?;
        let mut password_given = false;
        loop {
            let prompts = match reply {
                Reply::Success => return Ok(true),
                Reply::Failure { .. } => return Ok(false),
                Reply::InfoRequest { prompts, .. } => prompts,
            };
            let mut responses = Vec::new();
            for prompt in prompts {
                let text = prompt.prompt.to_lowercase();
                let for_password = !prompt.echo && !password_given && ["passwo", "heslo"].iter().any(|word| text.contains(word));
                responses.push(if for_password {
                    password_given = true;
                    self.password()?
                } else {
                    self.ask(&Question::Challenge { text: prompt.prompt.trim().to_owned(), echo: prompt.echo })?.text
                });
            }
            reply = within(ANSWER_TIMEOUT, self.cancel, handle.authenticate_keyboard_interactive_respond(responses)).await?;
        }
    }
}
