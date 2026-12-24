//! Servers of the user, their passwords and their known keys, for `sftp://<name>/path`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value};

use super::sftp::Remote;
use super::{hex, other, unhex, Error, Result, Seal};
use crate::portable::OpenOptionsExt;
use crate::remote::servers as list;
pub use crate::remote::servers::{AuthMethod, Server};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Question {
    /// Whether to trust the key of a server seen for the first time.
    HostKey { algorithm: String, fingerprint: String },
    /// `again` after a refused attempt; `save` is what the answer offers at first.
    Password { again: bool, save: bool },
    Passphrase { file: String, again: bool },
    /// Something the server itself asks for, e.g. a code from a telephone.
    Challenge { text: String, echo: bool },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Answer {
    pub text: String,
    /// Keep the password.
    pub save: bool,
}

/// Asks the user. Called from working threads, may block; `None` means a refusal.
pub trait Prompts: Send + Sync {
    fn ask(&self, server: &str, question: &Question) -> Option<Answer>;
}

/// `host:port`, algorithm and the key in base64.
type KnownKey = (String, String, String);

#[derive(Default)]
struct State {
    servers: Vec<Server>,
    /// Sealed, by the id of the server.
    passwords: BTreeMap<String, String>,
    known: Vec<KnownKey>,
    remotes: Vec<Arc<Remote>>,
}

pub struct Servers {
    /// The list in the format of the desktop application.
    file: PathBuf,
    passwords_file: PathBuf,
    known_file: PathBuf,
    seal: Arc<dyn Seal>,
    pub(super) prompts: Arc<dyn Prompts>,
    state: Mutex<State>,
}

fn host_of(server: &Server) -> String {
    format!("{}:{}", server.host.to_lowercase(), server.port)
}

fn write(file: &PathBuf, text: &str) -> Result<()> {
    let temporary = file.with_extension("tmp");
    let write = || {
        if let Some(directory) = file.parent() {
            fs::create_dir_all(directory)?;
        }
        let _ = fs::remove_file(&temporary);
        let mut output = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
        output.write_all(text.as_bytes())?;
        output.sync_all()?;
        fs::rename(&temporary, file)
    };
    write().map_err(|error: std::io::Error| Error::Other(format!("Údaje serverů nelze uložit: {error}")))
}

impl Servers {
    /// Keeps everything in files next to `file`.
    pub fn load(file: PathBuf, seal: Arc<dyn Seal>, prompts: Arc<dyn Prompts>) -> Arc<Servers> {
        let (passwords_file, known_file) = (file.with_file_name("server-passwords"), file.with_file_name("known-hosts"));
        let stored: Value = fs::read(&passwords_file).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default();
        let passwords = stored.as_object().into_iter().flatten();
        let known = fs::read_to_string(&known_file).unwrap_or_default();
        let known = known.lines().filter_map(|line| {
            let mut parts = line.split(' ').map(str::to_owned);
            Some((parts.next()?, parts.next()?, parts.next()?))
        });
        let state = State {
            servers: list::load(&file),
            passwords: passwords.filter_map(|(id, sealed)| Some((id.clone(), sealed.as_str()?.to_owned()))).collect(),
            known: known.collect(),
            remotes: Vec::new(),
        };
        Arc::new(Servers { file, passwords_file, known_file, seal, prompts, state: state.into() })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_servers(&self, state: &mut State, servers: Vec<Server>) -> Result<()> {
        list::save(&self.file, &servers).map_err(Error::Other)?;
        state.servers = servers;
        Ok(())
    }

    fn set_passwords(&self, state: &mut State, passwords: BTreeMap<String, String>) -> Result<()> {
        write(&self.passwords_file, &format!("{:#}\n", json!(passwords)))?;
        state.passwords = passwords;
        Ok(())
    }

    fn set_known(&self, state: &mut State, known: Vec<KnownKey>) -> Result<()> {
        write(&self.known_file, &known.iter().map(|(host, algorithm, key)| format!("{host} {algorithm} {key}\n")).collect::<String>())?;
        state.known = known;
        Ok(())
    }

    /// The servers, whether a password is stored for each and whether it is connected.
    pub fn all(&self) -> Vec<(Server, bool, bool)> {
        let state = self.state();
        let connected = |id: &str| state.remotes.iter().any(|remote| remote.server.id == id && remote.is_connected());
        state.servers.iter().map(|server| (server.clone(), state.passwords.contains_key(&server.id), connected(&server.id))).collect()
    }

    fn find(state: &State, id: &str) -> Result<Server> {
        state.servers.iter().find(|server| server.id == id).cloned().ok_or_else(|| Error::Other("Server v seznamu není.".to_owned()))
    }

    /// Adds the server, or changes the one with the same id.
    pub fn put(&self, server: Server) -> Result<()> {
        server.validate().map_err(Error::Other)?;
        if server.user.is_empty() {
            return other("Zadejte uživatelské jméno.");
        }
        // The name is a part of paths.
        let name = server.display_name();
        if name.contains(['/', '\\']) || name.contains(char::is_control) {
            return other("Název ani adresa serveru nesmí obsahovat lomítka.");
        }
        let mut state = self.state();
        let same_name = |known: &Server| known.id != server.id && known.display_name().to_lowercase() == name.to_lowercase();
        if state.servers.iter().any(same_name) {
            return other("Server s tímto názvem už existuje.");
        }
        let mut servers = state.servers.clone();
        let old = servers.iter().position(|known| known.id == server.id);
        // A password must not go to another server or under another name.
        let elsewhere = old.is_some_and(|at| (host_of(&servers[at]), &servers[at].user) != (host_of(&server), &server.user));
        if (elsewhere || !server.save_password) && state.passwords.contains_key(&server.id) {
            let mut passwords = state.passwords.clone();
            passwords.remove(&server.id);
            self.set_passwords(&mut state, passwords)?;
        }
        let id = server.id.clone();
        match old {
            Some(at) => servers[at] = server,
            None => servers.push(server),
        }
        self.set_servers(&mut state, servers)?;
        drop(state);
        self.disconnect(&id);
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        self.forget_password(id)?;
        let mut state = self.state();
        let servers = state.servers.iter().filter(|server| server.id != id).cloned().collect();
        self.set_servers(&mut state, servers)?;
        drop(state);
        self.disconnect(id);
        Ok(())
    }

    /// Closes the connection and forgets what was entered for it.
    pub fn disconnect(&self, id: &str) {
        let mut state = self.state();
        let (closed, kept) = std::mem::take(&mut state.remotes).into_iter().partition(|remote| remote.server.id == id);
        state.remotes = kept;
        drop(state);
        let closed: Vec<Arc<Remote>> = closed;
        closed.iter().for_each(|remote| remote.close());
    }

    pub(super) fn password(&self, id: &str) -> Option<String> {
        let sealed = self.state().passwords.get(id).cloned()?;
        // What cannot be opened is asked for again.
        String::from_utf8(self.seal.open(&unhex(&sealed)?).ok()?).ok()
    }

    pub(super) fn store_password(&self, id: &str, password: &str) -> Result<()> {
        let sealed = self.seal.seal(password.as_bytes()).map_err(Error::Other)?;
        let mut state = self.state();
        Self::find(&state, id)?;
        let mut passwords = state.passwords.clone();
        passwords.insert(id.to_owned(), hex(&sealed));
        self.set_passwords(&mut state, passwords)
    }

    pub fn forget_password(&self, id: &str) -> Result<()> {
        let mut state = self.state();
        let mut passwords = state.passwords.clone();
        if passwords.remove(id).is_none() {
            return Ok(());
        }
        self.set_passwords(&mut state, passwords)
    }

    /// Algorithms and keys the server has shown before.
    pub(super) fn known_keys(&self, server: &Server) -> Vec<(String, String)> {
        let host = host_of(server);
        let state = self.state();
        let known = state.known.iter().filter(|(known, ..)| *known == host);
        known.map(|(_, algorithm, key)| (algorithm.clone(), key.clone())).collect()
    }

    pub(super) fn trust(&self, server: &Server, algorithm: &str, key: &str) -> Result<()> {
        let mut state = self.state();
        let mut known = state.known.clone();
        known.push((host_of(server), algorithm.to_owned(), key.to_owned()));
        self.set_known(&mut state, known)
    }

    /// The next connection asks whether to trust the server again.
    pub fn forget_key(&self, id: &str) -> Result<()> {
        let mut state = self.state();
        let host = host_of(&Self::find(&state, id)?);
        let known = state.known.iter().filter(|(known, ..)| *known != host).cloned().collect();
        self.set_known(&mut state, known)
    }

    /// The server called `name`; connects only when it is used.
    pub(super) fn remote(self: &Arc<Self>, name: &str) -> Result<Arc<Remote>> {
        let mut state = self.state();
        let server = state.servers.iter().find(|server| server.display_name() == name).cloned();
        let server = server.ok_or_else(|| Error::Other(format!("Server „{name}“ neexistuje.")))?;
        if let Some(remote) = state.remotes.iter().find(|remote| remote.server.id == server.id) {
            return Ok(Arc::clone(remote));
        }
        let remote = Arc::new(Remote::new(Arc::downgrade(self), server));
        state.remotes.push(Arc::clone(&remote));
        Ok(remote)
    }

    /// Connects and returns the path where browsing of the server begins.
    pub fn enter(self: &Arc<Self>, id: &str) -> Result<String> {
        let name = Self::find(&self.state(), id)?.display_name();
        let start = self.remote(&name)?.start()?;
        Ok(format!("sftp://{name}{}", if start == "/" { "" } else { &start }))
    }
}
