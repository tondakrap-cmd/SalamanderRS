//! Remote drives: OneDrive (Microsoft Graph), Google Drive and servers with SFTP or SMB.
//!
//! Their entries use paths `onedrive://<account>/path`, `gdrive://<account>/path`,
//! `sftp://<server>/path` and `smb://<server>/path`. For the local file system these are relative paths, so a local
//! operation applied by mistake fails. The servers are only for Android, the desktop application
//! has its own in `remote`. Everything here blocks and is meant for a thread.

mod google;
mod graph;
pub mod http;
pub mod oauth;
#[cfg(any(target_os = "android", test))]
pub mod servers;
#[cfg(any(target_os = "android", test))]
mod sftp;
#[cfg(any(target_os = "android", test))]
mod smb;
#[cfg(any(target_os = "android", test))]
mod ssh;
pub mod transfer;

#[cfg(all(test, unix))]
pub mod server_tests;
#[cfg(all(test, unix))]
mod smb_tests;
#[cfg(test)]
pub mod tests;

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::portable::OpenOptionsExt;
use http::Http;
use oauth::{Config, Session, SignIn, Tokens};
#[cfg(any(target_os = "android", test))]
use servers::{Prompts, Servers};
use crate::remote::servers::Protocol;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Cancelled,
    /// The service refused the request with this HTTP status.
    Status(u16, String),
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Cancelled => formatter.write_str("zrušeno"),
            Error::Status(_, message) | Error::Other(message) => formatter.write_str(message),
        }
    }
}

fn other<T>(message: &str) -> Result<T> {
    Err(Error::Other(message.to_owned()))
}

/// In [`Error::Status`] when an item cannot be renamed, but copying it might work, e.g. to
/// another disk of a server.
const RENAME_FAILED: u16 = 4;

/// The error when a file to replace is not what it was; the application then asks.
pub const VERSION_CHANGED: &str = "changed";
/// Why something was not deleted after it had been moved.
const CHANGED: &str = "zdroj se během přesunu změnil, proto zůstal na místě";

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// Percent-encodes everything except the unreserved characters.
fn encode(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => encoded.push(byte as char),
            _ => encoded += &format!("%{byte:02X}"),
        }
    }
    encoded
}

fn parse_time(text: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text.as_str()?).ok().map(|time| time.timestamp())
}

const NO_MODE: &str = "toto úložiště přístupová práva nemá";

fn format_time(seconds: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(seconds, 0).map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

// ---- Accounts ----

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Kind {
    OneDrive,
    GoogleDrive,
    /// Its "accounts" are the names of servers, see [`servers`].
    Sftp,
    /// Shared folders, servers as well.
    Smb,
}

impl Kind {
    /// Those with accounts.
    pub const CLOUD: [Kind; 2] = [Kind::OneDrive, Kind::GoogleDrive];

    /// Used in files and as the scheme of paths.
    pub fn key(self) -> &'static str {
        match self {
            Kind::OneDrive => "onedrive",
            Kind::GoogleDrive => "gdrive",
            Kind::Sftp => Protocol::Sftp.key(),
            Kind::Smb => Protocol::Smb.key(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::OneDrive => "OneDrive",
            Kind::GoogleDrive => "Google Drive",
            Kind::Sftp => "SFTP",
            Kind::Smb => "SMB",
        }
    }

    /// `None` for a cloud service.
    pub fn protocol(self) -> Option<Protocol> {
        match self {
            Kind::OneDrive | Kind::GoogleDrive => None,
            Kind::Sftp => Some(Protocol::Sftp),
            Kind::Smb => Some(Protocol::Smb),
        }
    }

    /// Only a cloud service.
    pub fn parse(key: &str) -> Option<Kind> {
        Kind::CLOUD.into_iter().find(|kind| kind.key() == key)
    }
}

/// An account at a cloud service. The application (client) id comes from the user's own
/// registration with Microsoft or Google.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Account {
    pub kind: Kind,
    /// Unique among the accounts of the same kind; a part of paths.
    pub name: String,
    pub client_id: String,
    /// Clients of Google have one, although it is not really secret in an installed program.
    pub client_secret: String,
    /// Of Microsoft: `common` for any account, otherwise the id of the organization.
    pub tenant: String,
    /// E-mail of the signed-in user.
    pub user: String,
}

impl Account {
    fn check(&self) -> Result<()> {
        let values = [&self.name, &self.client_id, &self.client_secret, &self.tenant];
        if self.name.is_empty() || self.name.contains('/') {
            other("Zadejte název účtu bez lomítek.")
        } else if self.client_id.is_empty() {
            other("Zadejte ID aplikace (client ID).")
        } else if self.kind == Kind::GoogleDrive && self.client_secret.is_empty() {
            other("Zadejte client secret z Google Cloud Console.")
        } else if values.iter().any(|value| value.contains(char::is_control)) {
            other("Údaje obsahují nepovolené znaky.")
        } else {
            Ok(())
        }
    }

    pub fn root(&self) -> String {
        format!("{}://{}", self.kind.key(), self.name)
    }
}

/// A path inside an account, `/` for its root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Place {
    pub kind: Kind,
    pub account: String,
    pub path: String,
}

impl Place {
    /// Like [`Place::parse`], but only for the cloud services.
    pub fn parse_cloud(path: &Path) -> Option<Place> {
        Place::parse(path).filter(|place| place.kind.protocol().is_none())
    }

    /// `None` for paths that do not lead to a remote drive.
    pub fn parse(path: &Path) -> Option<Place> {
        let text = path.to_str()?;
        // Joining paths on Windows inserts backslashes.
        let text = if cfg!(windows) { text.replace('\\', "/") } else { text.to_owned() };
        let (scheme, rest) = text.split_once("://")?;
        let kind = [Kind::Sftp, Kind::Smb].into_iter().find(|kind| kind.key() == scheme).or_else(|| Kind::parse(scheme))?;
        let (account, path) = rest.split_once('/').unwrap_or((rest, ""));
        let mut parts: Vec<&str> = Vec::new();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => drop(parts.pop()),
                _ => parts.push(part),
            }
        }
        Some(Place { kind, account: account.to_owned(), path: format!("/{}", parts.join("/")) })
    }

    pub fn join(&self, name: &str) -> Place {
        Place { path: join(&self.path, name), ..self.clone() }
    }

    pub fn same_account(&self, other: &Place) -> bool {
        self.kind == other.kind && self.account == other.account
    }

    /// The path for the user and the application.
    pub fn text(&self) -> String {
        format!("{}://{}{}", self.kind.key(), self.account, if self.path == "/" { "" } else { &self.path })
    }
}

pub fn join(directory: &str, name: &str) -> String {
    if directory == "/" { format!("/{name}") } else { format!("{directory}/{name}") }
}

/// The directory and the name of `path`, which is not the root.
pub fn split(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some(parts) => parts,
        None => ("/", path),
    }
}

// ---- Services ----

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ItemKind {
    Directory,
    /// Can be opened like a directory, but is neither copied nor deleted with its content.
    DirectoryLink,
    /// Also a link to a file; its content is what gets transferred.
    File,
    /// Can be neither opened nor downloaded, e.g. a Google form or a notebook.
    Special,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub name: String,
    pub kind: ItemKind,
    /// 0 for documents of Google, which have a size only after the conversion.
    pub size: u64,
    /// Unix time.
    pub modified: Option<i64>,
    /// Permissions and type like in Unix, if the drive has them. A link to a file has the
    /// permissions of the file.
    pub mode: Option<u32>,
    /// Where a symbolic link leads.
    pub link: Option<String>,
}

/// What a transfer reports to and is stopped by.
pub struct Control<'a> {
    pub cancel: &'a AtomicBool,
    /// An upload replaces only a file with this version, otherwise it fails with
    /// [`VERSION_CHANGED`]. Empty for any.
    pub expected: &'a str,
    /// Gets the number of transferred bytes of the current file.
    pub progress: &'a mut dyn FnMut(u64),
}

impl Control<'_> {
    /// Compares the version just before a file is replaced.
    fn check(&self, service: &dyn Service, path: &str) -> Result<()> {
        if !self.expected.is_empty() && service.version(path, self.cancel)? != self.expected {
            return other(VERSION_CHANGED);
        }
        Ok(())
    }
}

/// A drive seen as a file system with absolute paths.
pub trait Service: Send + Sync {
    /// Reads the directory from the service, not from a cache.
    fn list(&self, directory: &str, cancel: &AtomicBool) -> Result<Vec<Item>>;
    fn stat(&self, path: &str, cancel: &AtomicBool) -> Result<Option<Item>>;
    /// Writes the content to the new file `output`.
    fn download(&self, path: &str, output: &Path, control: &mut Control) -> Result<()>;
    /// Without `replace` an existing file is left alone and an error returned. A new file gets
    /// the permissions `mode`, if the drive has them. Returns the version of what was uploaded, not
    /// of a later change by somebody else; empty when it is not known.
    fn upload(&self, source: &Path, path: &str, replace: bool, mode: Option<u32>, control: &mut Control) -> Result<String>;
    /// `mode` as in `upload`; the owner can always write to the directory.
    fn create_directory(&self, path: &str, mode: Option<u32>, cancel: &AtomicBool) -> Result<()>;
    /// Changes with every change of the item; asks the service, not a cache.
    fn version(&self, path: &str, cancel: &AtomicBool) -> Result<String>;
    /// Moves a file or a whole directory to the trash of the service, or deletes it for good
    /// where there is none. With `version`, an item
    /// that has another one by now is left alone and an error returned.
    fn delete(&self, path: &str, version: Option<&str>, cancel: &AtomicBool) -> Result<()>;
    /// Renames or moves; never replaces anything.
    fn rename(&self, from: &str, to: &str, cancel: &AtomicBool) -> Result<()>;
    /// Sets the permissions, where the drive has them, and the time of the last change.
    fn set_attributes(&self, path: &str, mode: Option<u32>, modified: Option<i64>, cancel: &AtomicBool) -> Result<()>;
    /// Free and total bytes for `path`; `None` when the service does not limit them.
    fn space(&self, path: &str, cancel: &AtomicBool) -> Result<Option<(u64, u64)>>;
    /// E-mail of the signed-in user.
    fn user(&self, cancel: &AtomicBool) -> Result<String>;
    /// The same for all accounts that lead to the same drive, whatever they are called here.
    fn identity(&self, cancel: &AtomicBool) -> Result<String>;
    /// Whether the content is only converted from a document of the service, so a file cannot
    /// replace it.
    fn is_converted(&self, _path: &str, _cancel: &AtomicBool) -> Result<bool> {
        Ok(false)
    }
    /// Whether two names that differ only in case are the same.
    fn ignores_case(&self) -> bool;
    /// The same for all paths that lead to the same item through links to directories; with
    /// `follow` also through a link to an existing file at the end.
    fn canonical(&self, path: &str, _follow: bool, _cancel: &AtomicBool) -> Result<String> {
        Ok(path.to_owned())
    }
    /// Whether the server shows a link as the directory `directory`, although it leads elsewhere.
    /// With `beside` also when one of the two is a link to the other one beside it.
    fn is_alias(&self, _directory: &str, _beside: bool, _cancel: &AtomicBool) -> Result<bool> {
        Ok(false)
    }
    /// Whether `path`, which may not exist yet, is the directory `directory` or in it, although
    /// the paths from [`Service::canonical`] do not show it.
    fn is_inside(&self, _path: &str, _directory: &str, _cancel: &AtomicBool) -> Result<bool> {
        Ok(false)
    }
}

/// Addresses of the services; tests replace them.
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub microsoft_login: String,
    pub graph: String,
    pub google_auth: String,
    pub google_token: String,
    pub google_drive: String,
    pub google_upload: String,
}

impl Default for Endpoints {
    fn default() -> Endpoints {
        Endpoints {
            microsoft_login: "https://login.microsoftonline.com".into(),
            graph: "https://graph.microsoft.com/v1.0".into(),
            google_auth: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            google_token: "https://oauth2.googleapis.com/token".into(),
            google_drive: "https://www.googleapis.com/drive/v3".into(),
            google_upload: "https://www.googleapis.com/upload/drive/v3".into(),
        }
    }
}

/// Protects the stored tokens with a key of the system.
pub trait Seal: Send + Sync {
    fn seal(&self, plain: &[u8]) -> std::result::Result<Vec<u8>, String>;
    fn open(&self, sealed: &[u8]) -> std::result::Result<Vec<u8>, String>;
}

struct Entry {
    account: Account,
    tokens: Tokens,
    service: Option<Arc<dyn Service>>,
    /// Free and total bytes, asked for only once in a while.
    space: Option<(Instant, Option<(u64, u64)>)>,
    /// Counts the sign-ins; a session from an earlier one must not store its tokens.
    sign_ins: u64,
    aliases: google::Aliases,
}

impl Entry {
    fn new(account: Account, tokens: Tokens) -> Entry {
        Entry { account, tokens, service: None, space: None, sign_ins: 0, aliases: Default::default() }
    }
}

/// All accounts, kept in one file, and the servers.
pub struct Drives {
    file: PathBuf,
    http: Arc<dyn Http>,
    seal: Arc<dyn Seal>,
    endpoints: Endpoints,
    #[cfg(any(target_os = "android", test))]
    pub servers: Arc<Servers>,
    entries: Mutex<Vec<Entry>>,
    waiting: Mutex<Option<(Account, SignIn)>>,
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digits = text.as_bytes();
    let byte = |pair: &[u8]| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok();
    if digits.len() % 2 == 0 { digits.chunks(2).map(byte).collect() } else { None }
}

const SPACE_AGE: Duration = Duration::from_secs(60);
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(600);

/// The accounts in `file` without their tokens, so no key is needed.
pub fn stored_accounts(file: &Path) -> Vec<Account> {
    let stored: Value = fs::read(file).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default();
    stored["accounts"].as_array().into_iter().flatten().filter_map(account_from).collect()
}

fn account_from(item: &Value) -> Option<Account> {
    let text = |key: &str| item[key].as_str().unwrap_or_default().to_owned();
    Some(Account {
        kind: Kind::parse(&text("kind"))?,
        name: text("name"),
        client_id: text("client_id"),
        client_secret: text("client_secret"),
        tenant: text("tenant"),
        user: text("user"),
    })
}

impl Drives {
    /// The servers are kept next to `file`, too.
    pub fn load(file: PathBuf, http: Arc<dyn Http>, seal: Arc<dyn Seal>, endpoints: Endpoints, #[cfg(any(target_os = "android", test))] prompts: Arc<dyn Prompts>) -> Arc<Drives> {
        let stored: Value = fs::read(&file).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default();
        let mut entries = Vec::new();
        for item in stored["accounts"].as_array().into_iter().flatten() {
            let Some(account) = account_from(item) else { continue };
            // What cannot be opened only means signing in again.
            let opened = unhex(item["tokens"].as_str().unwrap_or_default()).and_then(|sealed| seal.open(&sealed).ok());
            let opened: Value = opened.and_then(|plain| serde_json::from_slice(&plain).ok()).unwrap_or_default();
            let tokens = Tokens {
                access: opened["access"].as_str().unwrap_or_default().to_owned(),
                expires: opened["expires"].as_i64().unwrap_or(0),
                refresh: opened["refresh"].as_str().unwrap_or_default().to_owned(),
            };
            entries.push(Entry::new(account, tokens));
        }
        #[cfg(any(target_os = "android", test))]
        let servers = Servers::load(file.with_file_name("servers"), Arc::clone(&seal), prompts);
        Arc::new(Drives {
            file,
            http,
            seal,
            endpoints,
            #[cfg(any(target_os = "android", test))]
            servers,
            entries: entries.into(),
            waiting: Mutex::default(),
        })
    }

    fn entries(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn save(&self, entries: &[Entry]) -> Result<()> {
        let mut accounts = Vec::new();
        for Entry { account, tokens, .. } in entries {
            let plain = json!({ "access": tokens.access, "expires": tokens.expires, "refresh": tokens.refresh });
            let sealed = if tokens.refresh.is_empty() {
                Vec::new()
            } else {
                self.seal.seal(plain.to_string().as_bytes()).map_err(Error::Other)?
            };
            accounts.push(json!({
                "kind": account.kind.key(), "name": account.name, "client_id": account.client_id,
                "client_secret": account.client_secret, "tenant": account.tenant, "user": account.user,
                "tokens": hex(&sealed),
            }));
        }
        let text = format!("{:#}\n", json!({ "accounts": accounts }));
        let temporary = self.file.with_extension("tmp");
        let write = || {
            if let Some(directory) = self.file.parent() {
                fs::create_dir_all(directory)?;
            }
            let _ = fs::remove_file(&temporary);
            let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            fs::rename(&temporary, &self.file)
        };
        write().map_err(|error| Error::Other(format!("Cloudové účty nelze uložit: {error}")))
    }

    /// The accounts and whether each of them is signed in.
    pub fn accounts(&self) -> Vec<(Account, bool)> {
        self.entries().iter().map(|entry| (entry.account.clone(), !entry.tokens.refresh.is_empty())).collect()
    }

    /// Adds the account, or changes the one now called `old`.
    pub fn put(&self, old: Option<&str>, mut account: Account) -> Result<()> {
        account.check()?;
        let mut entries = self.entries();
        let at = old.and_then(|old| entries.iter().position(|entry| entry.account.kind == account.kind && entry.account.name == old));
        let taken = entries.iter().enumerate().any(|(index, entry)| {
            Some(index) != at && entry.account.kind == account.kind && entry.account.name.to_lowercase() == account.name.to_lowercase()
        });
        if taken {
            return other("Účet s tímto názvem už existuje.");
        }
        // What cannot be stored must not stay in memory either.
        let Some(at) = at else {
            entries.push(Entry::new(account, Tokens::default()));
            return self.save(&entries).inspect_err(|_| drop(entries.pop()));
        };
        let entry = &mut entries[at];
        let before = (entry.account.clone(), entry.tokens.clone());
        account.user.clone_from(&entry.account.user);
        // Tokens belong to the application that got them.
        let same = |a: &Account, b: &Account| (&a.client_id, &a.client_secret, &a.tenant) == (&b.client_id, &b.client_secret, &b.tenant);
        if !same(&entry.account, &account) {
            entry.tokens = Tokens::default();
        }
        entry.service = None;
        entry.account = account;
        let saved = self.save(&entries);
        if saved.is_err() {
            (entries[at].account, entries[at].tokens) = before;
        }
        saved
    }

    pub fn remove(&self, kind: Kind, name: &str) -> Result<()> {
        let mut entries = self.entries();
        let Some(at) = entries.iter().position(|entry| entry.account.kind == kind && entry.account.name == name) else {
            return Ok(());
        };
        let removed = entries.remove(at);
        let saved = self.save(&entries);
        if saved.is_err() {
            entries.insert(at, removed);
        }
        saved
    }

    /// Returns the address to open in the browser; [`Drives::finish_sign_in`] then waits for it.
    pub fn start_sign_in(&self, kind: Kind, name: &str) -> Result<String> {
        let account = self.entries().iter().map(|entry| &entry.account).find(|account| account.kind == kind && account.name == name).cloned();
        let account = account.ok_or_else(|| Error::Other("Účet neexistuje.".to_owned()))?;
        let mut waiting = self.waiting.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let sign_in = SignIn::start(Config::new(&account, &self.endpoints))?;
        let url = sign_in.url.clone();
        *waiting = Some((account, sign_in));
        Ok(url)
    }

    pub fn finish_sign_in(self: &Arc<Self>, cancel: &AtomicBool) -> Result<()> {
        let waiting = self.waiting.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        let (account, sign_in) = waiting.ok_or_else(|| Error::Other("Přihlášení nezačalo.".to_owned()))?;
        let tokens = sign_in.finish(&*self.http, SIGN_IN_TIMEOUT, cancel)?;
        self.set_tokens(&account, &tokens, None)?;
        let user = self.service(account.kind, &account.name)?.user(cancel)?;
        let mut entries = self.entries();
        if let Some(entry) = entries.iter_mut().find(|entry| entry.account == account) {
            entry.account.user = user;
        }
        self.save(&entries)
    }

    /// `session` is the number of the sign-in that refreshed the tokens, `None` for a new sign-in.
    fn set_tokens(&self, account: &Account, tokens: &Tokens, session: Option<u64>) -> Result<()> {
        let mut entries = self.entries();
        // The account may have been changed or removed in the meantime.
        let entry = entries.iter_mut().find(|entry| {
            let known = &entry.account;
            (known.kind, &known.name, &known.client_id) == (account.kind, &account.name, &account.client_id)
        });
        let Some(entry) = entry else { return Ok(()) };
        match session {
            Some(session) if session != entry.sign_ins => return Ok(()),
            Some(_) => {}
            // The service still has the old tokens, maybe of another user.
            None => {
                entry.sign_ins += 1;
                entry.service = None;
            }
        }
        entry.tokens = tokens.clone();
        entry.space = None;
        self.save(&entries)
    }

    pub fn service(self: &Arc<Self>, kind: Kind, name: &str) -> Result<Arc<dyn Service>> {
        #[cfg(any(target_os = "android", test))]
        if let Some(protocol) = kind.protocol() {
            return Ok(self.servers.remote(protocol, name)?);
        }
        let mut entries = self.entries();
        let entry = entries.iter_mut().find(|entry| entry.account.kind == kind && entry.account.name == name);
        let entry = entry.ok_or_else(|| Error::Other(format!("Účet „{name}“ ({}) neexistuje.", kind.label())))?;
        if entry.tokens.refresh.is_empty() {
            return other("Účet není přihlášený; přihlaste ho v nabídce Cloudové účty.");
        }
        if let Some(service) = &entry.service {
            return Ok(Arc::clone(service));
        }
        let (drives, account, session) = (Arc::downgrade(self), entry.account.clone(), entry.sign_ins);
        let changed = move |tokens: &Tokens| {
            if let Some(drives) = drives.upgrade() {
                // The tokens in memory work even when they cannot be stored.
                let _ = drives.set_tokens(&account, tokens, Some(session));
            }
        };
        let config = Config::new(&entry.account, &self.endpoints);
        let session = Session::new(Arc::clone(&self.http), config, entry.tokens.clone(), Box::new(changed));
        let service: Arc<dyn Service> = match kind {
            Kind::OneDrive => Arc::new(graph::Graph::new(session, self.endpoints.graph.clone())),
            Kind::GoogleDrive => {
                let (base, upload) = (self.endpoints.google_drive.clone(), self.endpoints.google_upload.clone());
                Arc::new(google::Google::new(session, base, upload, Arc::clone(&entry.aliases)))
            }
            Kind::Sftp | Kind::Smb => unreachable!("servers have no accounts"),
        };
        entry.service = Some(Arc::clone(&service));
        Ok(service)
    }

    pub fn service_of(self: &Arc<Self>, place: &Place) -> Result<Arc<dyn Service>> {
        self.service(place.kind, &place.account)
    }

    /// Free and total bytes. Not knowing them is no reason to fail.
    pub fn space(self: &Arc<Self>, place: &Place, cancel: &AtomicBool) -> Option<(u64, u64)> {
        // A server may have more disks and answers at once.
        if place.kind.protocol().is_some() {
            return self.service_of(place).ok()?.space(&place.path, cancel).ok().flatten();
        }
        let find = |entry: &&mut Entry| entry.account.kind == place.kind && entry.account.name == place.account;
        if let Some((asked, space)) = self.entries().iter_mut().find(find)?.space {
            if asked.elapsed() < SPACE_AGE {
                return space;
            }
        }
        let space = self.service_of(place).ok()?.space(&place.path, cancel).ok().flatten();
        self.entries().iter_mut().find(find)?.space = Some((Instant::now(), space));
        space
    }

    /// The next listing asks for the free space again.
    pub fn forget_space(&self) {
        self.entries().iter_mut().for_each(|entry| entry.space = None);
    }
}

static GLOBAL: OnceLock<Arc<Drives>> = OnceLock::new();

/// Sets the accounts of the running program; later calls change nothing.
pub fn set_global(drives: Arc<Drives>) {
    let _ = GLOBAL.set(drives);
}

pub fn global() -> Result<&'static Arc<Drives>> {
    GLOBAL.get().ok_or_else(|| Error::Other("Cloudové účty nejsou k dispozici.".to_owned()))
}

/// Used by the services: a name with a slash or a control character would break paths.
fn clean_name(name: &str) -> String {
    let name: String = name.chars().map(|ch| if ch == '/' || ch.is_control() { '_' } else { ch }).collect();
    if name.is_empty() || name == "." || name == ".." { format!("_{name}") } else { name }
}

/// What the service has of an uploaded file.
enum Stored {
    /// This many bytes from the beginning; it waits for more.
    Part(u64),
    /// All of it as the version, see [`Service::upload`].
    Complete(String),
}

/// Reads parts of `source` of the announced `size` and passes them to `send` with their offset.
/// Succeeds only when the service confirms that it has the complete file. The last part, which
/// changes the file on the service, goes only after `check`.
fn send_parts(
    source: &Path,
    size: u64,
    part: usize,
    control: &mut Control,
    check: impl Fn(&Control) -> Result<()>,
    mut send: impl FnMut(&[u8], u64, &AtomicBool) -> Result<Stored>,
) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let failed = |error: std::io::Error| Error::Other(format!("soubor nelze číst: {error}"));
    let mut file = fs::File::open(source).map_err(failed)?;
    let mut offset = 0;
    let mut buffer = Vec::with_capacity(part.min(size as usize));
    while offset < size {
        buffer.clear();
        let wanted = (size - offset).min(part as u64);
        file.seek(SeekFrom::Start(offset)).map_err(failed)?;
        (&mut file).take(wanted).read_to_end(&mut buffer).map_err(failed)?;
        if buffer.len() as u64 != wanted {
            return other("soubor se během nahrávání změnil");
        }
        let end = offset + wanted;
        if end == size {
            check(control)?;
        }
        match send(&buffer, offset, control.cancel)? {
            Stored::Complete(version) if end == size => {
                (control.progress)(size);
                return Ok(version);
            }
            // The service may take less than it was sent; the rest is sent again.
            Stored::Part(stored) if stored > offset && stored <= end => offset = stored,
            _ => break,
        }
        (control.progress)(offset);
    }
    other("služba nepotvrdila přijetí celého souboru")
}

/// Size and time of modification of a file to upload.
fn source_info(source: &Path) -> Result<(u64, Option<String>)> {
    let metadata = fs::metadata(source).map_err(|error| Error::Other(format!("soubor nelze číst: {error}")))?;
    let modified = metadata.modified().ok().and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    Ok((metadata.len(), modified.and_then(|time| format_time(time.as_secs() as i64))))
}
