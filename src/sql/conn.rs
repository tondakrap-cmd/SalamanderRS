//! Connections to database servers. Their sessions are read-only: the program sends nothing that
//! would change data, and the server is told to refuse it, too. Only restoring of a backup asks
//! for another session.

use std::collections::HashMap;
use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use mysql::prelude::Queryable;
use mysql::{Conn, DriverError, Error, OptsBuilder, SslOpts};

use crate::remote::askpass::PromptKind;
use crate::remote::conn::{Cancel, PromptHandler, CANCELLED};
use crate::remote::log;
use crate::remote::servers::{Server, Tls};
use crate::sodium::Secret;

use super::Totals;

/// The server gives up a statement for the panel or the viewer after this time.
const BROWSE_LIMIT: Duration = Duration::from_secs(60);
const CONNECT_LIMIT: Duration = Duration::from_secs(15);
/// Nobody can end waiting of the library during a login, not even when the user has cancelled it.
const LOGIN_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 30 });
/// Sessions kept for further use.
const MAX_IDLE: usize = 2;
const PASSWORD_ATTEMPTS: usize = 3;

const ACCESS_DENIED: u16 = 1045;
/// MySQL closed the session because it was not used.
const DISCONNECTED: u16 = 4031;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encryption {
    None,
    /// Nobody can listen, but it is not certain who the server is.
    Unverified,
    Verified,
}

pub struct Connection {
    pub server: Server,
    pub encryption: Encryption,
    /// E.g. `MariaDB 10.11.14`.
    pub version: String,
    pub is_mariadb: bool,
    password: Secret,
    idle: Mutex<Vec<Conn>>,
    /// Databases whose contents have been read since connecting, with numbers of the readings.
    totals: Mutex<HashMap<String, (u64, Totals)>>,
    readings: AtomicU64,
}

fn registry() -> &'static Mutex<HashMap<String, Arc<Connection>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<Connection>>>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

pub fn get(id: &str) -> Option<Arc<Connection>> {
    registry().lock().unwrap().get(id).cloned()
}

/// The connection when it was made with these settings. One with other settings must not be used
/// any more, so it is closed.
pub fn get_for(server: &Server) -> Option<Arc<Connection>> {
    let connection = get(&server.id)?;
    if server.connects_like(&connection.server) {
        return Some(connection);
    }
    forget(&server.id);
    None
}

/// Disconnects without waiting for the server.
pub fn forget(id: &str) {
    let removed = registry().lock().unwrap().remove(id);
    if let Some(connection) = removed {
        log::log(&connection.label(), "DISCONNECT", "změna nastavení");
        std::thread::spawn(move || connection.disconnect());
    }
}

pub fn all() -> Vec<Arc<Connection>> {
    registry().lock().unwrap().values().cloned().collect()
}

pub fn connected(id: &str) -> Result<Arc<Connection>, String> {
    get(id).ok_or_else(|| "server není připojen; připojte se znovu (Ctrl+K)".to_owned())
}

pub fn describe(error: &Error) -> String {
    match error {
        Error::MySqlError(error) => format!("{} (chyba {})", error.message, error.code),
        Error::IoError(error) if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => "server neodpovídá".to_owned(),
        Error::IoError(error) => format!("spojení selhalo: {error}"),
        Error::TlsError(error) => format!("šifrování selhalo: {error}"),
        Error::DriverError(DriverError::ConnectTimeout) => "server neodpovídá".to_owned(),
        Error::DriverError(DriverError::CouldNotConnect(Some((_, description, _)))) => description.clone(),
        Error::DriverError(DriverError::TlsNotSupported) => "server neumí šifrované spojení".to_owned(),
        other => other.to_string(),
    }
}

/// The session is of no use any more.
fn is_lost(error: &Error) -> bool {
    match error {
        Error::MySqlError(error) => error.code == DISCONNECTED,
        Error::FromValueError(_) | Error::FromRowError(_) => false,
        _ => true,
    }
}

fn is_unreachable(error: &Error) -> bool {
    matches!(error, Error::DriverError(DriverError::ConnectTimeout | DriverError::CouldNotConnect(_)))
}

/// Waits until the server begins to speak, so that cancelling can end the wait. Later the
/// library does not let anybody reach the connection until the login is complete.
fn wait_for_server(server: &Server, cancel: &Cancel) -> Result<(), String> {
    let failed = |error: io::Error| match error.kind() {
        _ if cancel.is_cancelled() => CANCELLED.to_owned(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "server neodpovídá".to_owned(),
        _ => format!("spojení selhalo: {error}"),
    };
    let mut result = Err(io::Error::new(io::ErrorKind::NotFound, "adresa serveru neexistuje"));
    for address in (server.host.as_str(), server.port).to_socket_addrs().map_err(failed)? {
        if result.is_ok() || cancel.is_cancelled() {
            break;
        }
        result = TcpStream::connect_timeout(&address, CONNECT_LIMIT);
    }
    let stream = result.map_err(failed)?;
    // On Windows nothing wakes a thread that waits in a blocking call, so it looks repeatedly.
    stream.set_nonblocking(true).map_err(failed)?;
    let started = Instant::now();
    loop {
        check(cancel)?;
        match stream.peek(&mut [0]) {
            Ok(0) => return Err("server hned zavřel spojení".to_owned()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && started.elapsed() < BROWSE_LIMIT => {
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result.map(drop).map_err(failed),
        }
    }
}

fn check(cancel: &Cancel) -> Result<(), String> {
    if cancel.is_cancelled() { Err(CANCELLED.to_owned()) } else { Ok(()) }
}

fn open(server: &Server, password: &Secret, encryption: Encryption, read_limit: Duration) -> Result<Conn, Error> {
    let mut session = log_in(server, password, encryption, read_limit)?;
    // The server can be set up to take no notice of the encoding that the client asks for in the
    // beginning, or to change it and other things for every new session. Its mode changes even
    // how it quotes names.
    session.query_drop("SET NAMES utf8mb4")?;
    session.query_drop("SET SESSION sql_mode = '', autocommit = 1")?;
    Ok(session)
}

/// A session as the server has made it.
fn log_in(server: &Server, password: &Secret, encryption: Encryption, read_limit: Duration) -> Result<Conn, Error> {
    let password = std::str::from_utf8(password.as_bytes()).unwrap_or_default();
    let tls = match encryption {
        Encryption::None => None,
        Encryption::Unverified => Some(SslOpts::default().with_danger_accept_invalid_certs(true)),
        Encryption::Verified => Some(SslOpts::default().with_root_cert_path(server.identity.clone())),
    };
    let options = OptsBuilder::new()
        .ip_or_hostname(Some(server.host.as_str()))
        .tcp_port(server.port)
        // Would leave the chosen address for a local socket.
        .prefer_socket(false)
        .user(Some(server.user.as_str()))
        .pass((!password.is_empty()).then_some(password))
        .tcp_connect_timeout(Some(CONNECT_LIMIT))
        .read_timeout(Some(read_limit))
        .write_timeout(Some(read_limit))
        .ssl_opts(tls);
    Conn::new(options)
}

/// Settings of the session.
fn prepare(session: &mut Conn, limit: Option<Duration>, cancel: &Cancel) -> Result<(), String> {
    // Also reading can change data, e.g. a view that calls a function.
    session.query_drop("SET SESSION TRANSACTION READ ONLY").map_err(|error| match is_lost(&error) {
        true => describe(&error),
        false => format!("server nepovolil spojení jen pro čtení: {}", describe(&error)),
    })?;
    let seconds = limit.map_or(0, |limit| limit.as_secs());
    // Each is only for some servers, so none of them has to succeed.
    for statement in [
        // MariaDB counts in seconds, MySQL in milliseconds.
        format!("SET SESSION max_statement_time = {seconds}"),
        format!("SET SESSION max_execution_time = {}", seconds * 1000),
        // MySQL remembers sizes of tables for a day.
        "SET SESSION information_schema_stats_expiry = 0".to_owned(),
        // The disk may be slower than the server.
        "SET SESSION net_write_timeout = 3600".to_owned(),
    ] {
        check(cancel)?;
        match session.query_drop(statement) {
            Err(error) if is_lost(&error) => return Err(describe(&error)),
            _ => {}
        }
    }
    Ok(())
}

/// Opens a session only for the login and finds out whether it can be encrypted.
fn first_session(server: &Server, password: &Secret, cancel: &Cancel) -> Result<(Conn, Encryption), Error> {
    let open = |encryption| open(server, password, encryption, LOGIN_LIMIT).map(|session| (session, encryption));
    match server.tls {
        Tls::Off => open(Encryption::None),
        Tls::Verify => open(Encryption::Verified),
        Tls::Auto => match open(Encryption::Unverified) {
            // After any other failure the server may well be able to encrypt.
            Err(Error::DriverError(DriverError::TlsNotSupported)) if !cancel.is_cancelled() => {
                log::log(&server.label(), "TLS", "bez šifrování: server ho neumí");
                open(Encryption::None)
            }
            result => result,
        },
    }
}

/// `10.11.14-MariaDB-0ubuntu0.24.04.1` as `MariaDB 10.11.14`.
fn version_text(version: &str) -> (String, bool) {
    let is_mariadb = version.contains("MariaDB");
    // MariaDB 10 pretends to be MySQL 5.5.5 for old programs.
    let number = version.strip_prefix("5.5.5-").unwrap_or(version).split('-').next().unwrap_or_default();
    (format!("{} {number}", if is_mariadb { "MariaDB" } else { "MySQL" }), is_mariadb)
}

impl Connection {
    /// Connects (blocking; run in a worker thread). `handler` is asked for the password.
    pub fn connect(server: Server, handler: PromptHandler, cancel: &Cancel) -> Result<Arc<Connection>, String> {
        server.validate()?;
        let label = server.label();
        log::log(&label, "CONNECT", &format!("databáze, šifrování: {}", server.tls.label()));
        let result = Connection::log_in(server, handler, cancel).and_then(|connection| check(cancel).map(|()| connection));
        match &result {
            Ok(connection) => {
                let encryption = match connection.encryption {
                    Encryption::None => "nešifrováno",
                    Encryption::Unverified => "šifrováno, certifikát neověřen",
                    Encryption::Verified => "šifrováno, certifikát ověřen",
                };
                log::log(&label, "CONNECTED", &format!("{}, {encryption}", connection.version));
                registry().lock().unwrap().insert(connection.server.id.clone(), Arc::clone(connection));
            }
            Err(error) => log::log(&label, "ERROR", &format!("připojení selhalo: {error}")),
        }
        result
    }

    fn log_in(server: Server, handler: PromptHandler, cancel: &Cancel) -> Result<Arc<Connection>, String> {
        wait_for_server(&server, cancel)?;
        let question = format!("Heslo uživatele {} k databázovému serveru {}:", server.user, server.display_name());
        let mut message = question.clone();
        for attempt in 1..=PASSWORD_ATTEMPTS {
            let password = handler(PromptKind::Password, &message).ok_or(CANCELLED)?;
            check(cancel)?;
            let session = first_session(&server, &password, cancel);
            check(cancel)?;
            match session {
                Ok((mut session, encryption)) => {
                    let version = session.query_first::<String, _>("SELECT VERSION()").map_err(|error| describe(&error))?;
                    check(cancel)?;
                    let (version, is_mariadb) = version_text(&version.unwrap_or_default());
                    prepare(&mut session, Some(BROWSE_LIMIT), cancel)?;
                    // It is not kept, because the server has little time to answer in it.
                    let idle = Mutex::default();
                    return Ok(Arc::new(Connection { server, encryption, version, is_mariadb, password, idle, totals: Mutex::default(), readings: AtomicU64::new(0) }));
                }
                Err(Error::MySqlError(error)) if error.code == ACCESS_DENIED && attempt < PASSWORD_ATTEMPTS => {
                    message = format!("Server přihlášení odmítl: {}\n\n{question}", error.message);
                }
                // Old servers offer only what is considered broken today.
                Err(error) if server.tls == Tls::Auto && !matches!(error, Error::MySqlError(_)) && !is_unreachable(&error) => {
                    let hint = "Jestli server umí jen zastaralé šifrování, zvolte v jeho nastavení „Nešifrovat“.";
                    return Err(format!("{}\n\n{hint}", describe(&error)));
                }
                Err(error) => return Err(describe(&error)),
            }
        }
        unreachable!("the last attempt returns")
    }

    pub fn label(&self) -> String {
        self.server.label()
    }

    /// Nobody has disconnected it or connected anew meanwhile.
    pub fn is_current(&self) -> bool {
        get(&self.server.id).is_some_and(|current| std::ptr::eq(&*current, self))
    }

    pub fn totals(&self, database: &str) -> Option<Totals> {
        self.totals.lock().unwrap().get(database).map(|(_, totals)| *totals)
    }

    /// The number of a reading of totals that is just beginning.
    pub fn begin_reading(&self) -> u64 {
        self.readings.fetch_add(1, Ordering::Relaxed)
    }

    /// A slow reading does not replace the result of one that began later.
    pub fn set_totals(&self, database: &str, reading: u64, totals: Totals) {
        let mut known = self.totals.lock().unwrap();
        if known.get(database).is_none_or(|(newest, _)| *newest <= reading) {
            known.insert(database.to_owned(), (reading, totals));
        }
    }

    /// After the database was restored.
    pub fn forget_totals(&self, database: &str) {
        self.totals.lock().unwrap().remove(database);
    }

    pub fn password(&self) -> &Secret {
        &self.password
    }

    fn session(&self, limit: Option<Duration>) -> Result<Conn, String> {
        // The server ends a long statement by itself. A session for a copy waits longer, but not
        // forever for a server that is gone.
        let read_limit = limit.map_or(Duration::from_secs(3600), |limit| limit + CONNECT_LIMIT);
        let mut session = open(&self.server, &self.password, self.encryption, read_limit).map_err(|error| describe(&error))?;
        prepare(&mut session, limit, &Cancel::default())?;
        Ok(session)
    }

    /// A session for a long operation.
    pub fn job_session(&self) -> Result<Conn, String> {
        self.session(None)
    }

    /// The encoding that the server gives to a program that asks for UTF-8, when it is another one.
    pub fn imposed_encoding(&self) -> Result<Option<String>, String> {
        let mut session = log_in(&self.server, &self.password, self.encryption, BROWSE_LIMIT).map_err(|error| describe(&error))?;
        let encoding: Option<String> = session.query_first("SELECT @@character_set_client").map_err(|error| describe(&error))?;
        // Names have only the letters that the older UTF-8 has, too.
        Ok(encoding.filter(|name| !name.starts_with("utf8")))
    }

    /// A session that can create and delete a database.
    pub fn writable_session(&self) -> Result<Conn, String> {
        let mut session = open(&self.server, &self.password, self.encryption, Duration::from_secs(3600)).map_err(|error| describe(&error))?;
        // For a statement that the server has not given up yet after its client ended.
        session.query_drop("SET SESSION lock_wait_timeout = 60").map_err(|error| describe(&error))?;
        Ok(session)
    }

    /// Runs a short operation, again in a new session when the kept one has died meanwhile.
    pub fn browse<R>(&self, operation: impl Fn(&mut Conn) -> mysql::Result<R>) -> Result<R, String> {
        let idle = || self.idle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            let kept = idle().pop();
            let was_kept = kept.is_some();
            let mut session = match kept {
                Some(session) => session,
                None => self.session(Some(BROWSE_LIMIT))?,
            };
            let result = operation(&mut session);
            match &result {
                // Its closing may take long, too, when the server is gone.
                Err(error) if is_lost(error) => {
                    // A statement that ran into the limit would only do so again.
                    let timed_out = matches!(error, Error::IoError(error) if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock));
                    if was_kept && !timed_out {
                        continue;
                    }
                }
                _ => {
                    let mut idle = idle();
                    if idle.len() < MAX_IDLE {
                        idle.push(session);
                    }
                }
            }
            return result.map_err(|error| describe(&error));
        }
    }

    /// Runs `work`; when it is to `stop`, the server ends the session `number`, so that nobody
    /// waits for the rest of a large table.
    pub fn stoppable<R>(&self, number: u32, stop: impl Fn() -> bool + Sync, work: impl FnOnce() -> R) -> R {
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    if stop() {
                        let _ = self.browse(|session| session.query_drop(format!("KILL {number}")));
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
            let result = work();
            done.store(true, Ordering::Relaxed);
            result
        })
    }

    pub fn disconnect(&self) {
        let mut registry = registry().lock().unwrap();
        // There may already be a newer connection to the same server.
        let is_registered = registry.get(&self.server.id).is_some_and(|current| std::ptr::eq(&**current, self));
        if is_registered {
            registry.remove(&self.server.id);
        }
        drop(registry);
        if is_registered {
            log::log(&self.label(), "DISCONNECT", "");
        }
        self.idle.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_for_people() {
        assert_eq!(version_text("10.11.14-MariaDB-0ubuntu0.24.04.1"), ("MariaDB 10.11.14".to_owned(), true));
        assert_eq!(version_text("5.5.5-10.3.39-MariaDB"), ("MariaDB 10.3.39".to_owned(), true));
        assert_eq!(version_text("8.0.46-0ubuntu0.24.04.6"), ("MySQL 8.0.46".to_owned(), false));
    }
}
