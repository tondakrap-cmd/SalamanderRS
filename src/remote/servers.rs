//! Database of remote servers in `~/.config/salamander-rs/servers`. Passwords are never
//! stored here; they live encrypted in the vault under the server id.

use std::io;
use std::path::{Path, PathBuf};

use crate::stored::{self, StoredFile};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthMethod {
    /// Whatever ssh tries: agent, keys, then password.
    Auto,
    Password,
    Key,
}

impl AuthMethod {
    pub const ALL: [AuthMethod; 3] = [AuthMethod::Auto, AuthMethod::Password, AuthMethod::Key];

    pub fn label(self) -> &'static str {
        match self {
            AuthMethod::Auto => "Automaticky (agent, klíče, heslo)",
            AuthMethod::Password => "Heslo",
            AuthMethod::Key => "Soukromý klíč",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            AuthMethod::Auto => "auto",
            AuthMethod::Password => "password",
            AuthMethod::Key => "key",
        }
    }

    pub fn parse(text: &str) -> AuthMethod {
        match text {
            "password" => AuthMethod::Password,
            "key" => AuthMethod::Key,
            _ => AuthMethod::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Protocol {
    Sftp,
    /// Shared folders; so far only in the Android application.
    Smb,
    /// Databases of MariaDB or MySQL; only in the desktop application.
    MySql,
}

impl Protocol {
    /// In the list of servers and as the scheme of paths.
    pub fn key(self) -> &'static str {
        match self {
            Protocol::Sftp => "sftp",
            Protocol::Smb => "smb",
            Protocol::MySql => "mysql",
        }
    }

    pub fn parse(text: &str) -> Protocol {
        match text {
            "smb" => Protocol::Smb,
            "mysql" => Protocol::MySql,
            _ => Protocol::Sftp,
        }
    }

    /// In lists of servers.
    #[cfg(feature = "gui")]
    pub fn icon(self) -> &'static str {
        match self {
            Protocol::MySql => "drive-multidisk-symbolic",
            Protocol::Sftp => "utilities-terminal-symbolic",
            Protocol::Smb => "network-server-symbolic",
        }
    }

    pub fn port(self) -> u16 {
        match self {
            Protocol::Sftp => 22,
            Protocol::Smb => 445,
            Protocol::MySql => 3306,
        }
    }
}

/// How the connection to a database is encrypted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tls {
    /// Whenever the server can do it; its certificate is not verified.
    Auto,
    /// Only with a server that has a trusted certificate.
    Verify,
    Off,
}

impl Tls {
    pub const ALL: [Tls; 3] = [Tls::Auto, Tls::Verify, Tls::Off];

    pub fn label(self) -> &'static str {
        match self {
            Tls::Auto => "Když to server umí",
            Tls::Verify => "Vždy a ověřit certifikát serveru",
            Tls::Off => "Nešifrovat",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Tls::Auto => "auto",
            Tls::Verify => "verify",
            Tls::Off => "off",
        }
    }

    /// What is not understood must not weaken the protection.
    fn parse(text: &str) -> Tls {
        match text {
            "auto" => Tls::Auto,
            "off" => Tls::Off,
            _ => Tls::Verify,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Server {
    pub protocol: Protocol,
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: AuthMethod,
    pub identity: Option<PathBuf>,
    pub initial_dir: String,
    /// Extra ssh arguments, e.g. `-o ProxyJump=bastion`.
    pub options: String,
    /// Offer to keep the password in the vault.
    pub save_password: bool,
    /// SMB: name of the shared folder.
    pub share: String,
    /// SMB: domain or workgroup of the user, usually empty.
    pub domain: String,
    /// Databases: `identity` is then the certificate of the authority, `initial_dir` the
    /// database to open.
    pub tls: Tls,
}

#[cfg(feature = "gui")]
fn random_id() -> String {
    crate::sodium::random_hex(8)
}

#[cfg(not(feature = "gui"))]
fn random_id() -> String {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).expect("the system has no random numbers");
    random.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Server {
    pub fn new() -> Server {
        Server {
            protocol: Protocol::Sftp,
            id: random_id(),
            name: String::new(),
            host: String::new(),
            port: 22,
            user: std::env::var("USER").unwrap_or_default(),
            auth: AuthMethod::Auto,
            identity: None,
            initial_dir: String::new(),
            options: String::new(),
            save_password: false,
            share: String::new(),
            domain: String::new(),
            tls: Tls::Auto,
        }
    }

    /// `user@host` or `user@host:port` for non-default ports.
    pub fn label(&self) -> String {
        let user = if self.user.is_empty() { String::new() } else { format!("{}@", self.user) };
        if self.port == self.protocol.port() {
            format!("{user}{}", self.host)
        } else {
            format!("{user}{}:{}", self.host, self.port)
        }
    }

    pub fn display_name(&self) -> String {
        if self.name.is_empty() {
            self.label()
        } else {
            self.name.clone()
        }
    }

    #[cfg(feature = "gui")]
    /// Whether a connection made with the settings of `other` is what these settings ask for, too.
    pub fn connects_like(&self, other: &Server) -> bool {
        *self == Server { name: self.name.clone(), save_password: self.save_password, ..other.clone() }
    }

    #[cfg(feature = "gui")]
    /// Whether both lead to the same account on the same server. What belongs to one, e.g. its
    /// password or paths, must not be used for the other, although the id stays when a server is
    /// edited. Options of ssh can change the address, too.
    pub fn same_target(&self, other: &Server) -> bool {
        let target = |server: &Server| {
            let Server { protocol, host, port, user, options, share, domain, .. } = server.clone();
            (protocol, host.to_lowercase(), port, user, options, share, domain)
        };
        target(self) == target(other)
    }

    /// Rejects values that could be taken as ssh options or break the file format.
    pub fn validate(&self) -> Result<(), String> {
        let plain = |value: &str, what: &str| -> Result<(), String> {
            if value.starts_with('-') || value.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
                Err(format!("{what} nesmí začínat „-“ ani obsahovat mezery"))
            } else {
                Ok(())
            }
        };
        if self.host.is_empty() {
            return Err("Zadejte adresu serveru".to_owned());
        }
        plain(&self.host, "Adresa serveru")?;
        // Names of accounts on Windows and in databases may have spaces and never get to a command
        // line.
        if !matches!(self.protocol, Protocol::Smb | Protocol::MySql) {
            plain(&self.user, "Uživatelské jméno")?;
        }
        if self.port == 0 {
            return Err("Neplatný port".to_owned());
        }
        for (value, what) in [
            (self.name.as_str(), "Název"),
            (self.user.as_str(), "Uživatelské jméno"),
            (self.initial_dir.as_str(), if self.protocol == Protocol::MySql { "Databáze" } else { "Počáteční adresář" }),
            (self.options.as_str(), "Volby SSH"),
            (self.share.as_str(), "Sdílená složka"),
            (self.domain.as_str(), "Doména"),
        ] {
            if value.contains(['\n', '\r']) {
                return Err(format!("{what} nesmí obsahovat konec řádku"));
            }
        }
        if self.protocol == Protocol::Smb {
            return if self.share.is_empty() || self.share.contains(['/', '\\']) {
                Err("Zadejte název sdílené složky bez lomítek; je to první část cesty za adresou serveru".to_owned())
            } else {
                Ok(())
            };
        }
        if self.protocol == Protocol::MySql {
            return if self.user.is_empty() { Err("Zadejte uživatelské jméno".to_owned()) } else { Ok(()) };
        }
        if self.auth == AuthMethod::Key && self.identity.is_none() {
            return Err("Pro ověření klíčem vyberte soubor se soukromým klíčem".to_owned());
        }
        Ok(())
    }

    /// Extra ssh arguments split on whitespace.
    pub fn extra_args(&self) -> Vec<String> {
        self.options.split_whitespace().map(str::to_owned).collect()
    }
}

#[cfg(feature = "gui")]
pub fn default_path() -> PathBuf {
    gtk::glib::user_config_dir().join("salamander-rs").join("servers")
}

pub fn parse(text: &str) -> Vec<Server> {
    let mut servers = Vec::new();
    let mut current: Option<Server> = None;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line == "[server]" {
            servers.extend(current.take());
            current = Some(Server {
                id: String::new(),
                user: String::new(),
                ..Server::new()
            });
            continue;
        }
        let (Some(server), Some((key, value))) = (current.as_mut(), line.split_once('=')) else {
            continue;
        };
        match key {
            "id" => server.id = value.to_owned(),
            "protocol" => server.protocol = Protocol::parse(value),
            "share" => server.share = value.to_owned(),
            "domain" => server.domain = value.to_owned(),
            "tls" => server.tls = Tls::parse(value),
            "name" => server.name = value.to_owned(),
            "host" => server.host = value.to_owned(),
            "port" => server.port = value.parse().unwrap_or(22),
            "user" => server.user = value.to_owned(),
            "auth" => server.auth = AuthMethod::parse(value),
            "identity" => server.identity = (!value.is_empty()).then(|| PathBuf::from(value)),
            "dir" => server.initial_dir = value.to_owned(),
            "options" => server.options = value.to_owned(),
            "save_password" => server.save_password = value == "true",
            _ => {}
        }
    }
    servers.extend(current);
    servers.retain(|server| !server.id.is_empty() && !server.host.is_empty());
    servers
}

pub fn serialize(servers: &[Server]) -> String {
    let mut text = String::from("# Salamander RS — vzdálené servery (hesla jsou v šifrovaném trezoru)\n");
    for server in servers {
        text.push_str(&format!(
            "\n[server]\nid={}\nname={}\nhost={}\nport={}\nuser={}\nauth={}\nidentity={}\ndir={}\noptions={}\nsave_password={}\n",
            server.id,
            server.name,
            server.host,
            server.port,
            server.user,
            server.auth.key(),
            server.identity.as_deref().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
            server.initial_dir,
            server.options,
            server.save_password,
        ));
        if server.protocol == Protocol::Smb {
            text.push_str(&format!("protocol=smb\nshare={}\ndomain={}\n", server.share, server.domain));
        }
        if server.protocol == Protocol::MySql {
            text.push_str(&format!("protocol=mysql\ntls={}\n", server.tls.key()));
        }
    }
    text
}

/// For [`StoredFile::open`].
pub fn read(path: &Path) -> io::Result<Option<Vec<Server>>> {
    Ok(stored::read_lines(path)?.map(|text| parse(&text)))
}

/// Only to show or use the servers, not to save them again.
pub fn load(path: &Path) -> Vec<Server> {
    read(path).ok().flatten().unwrap_or_default()
}

pub fn save(file: &StoredFile, servers: &[Server]) -> Result<(), String> {
    file.write(&serialize(servers)).map_err(|error| format!("Nelze uložit seznam serverů: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_round_trip() {
        let mut a = Server::new();
        a.name = "Produkce".to_owned();
        a.host = "example.com".to_owned();
        a.user = "admin".to_owned();
        a.port = 2222;
        a.auth = AuthMethod::Key;
        a.identity = Some(PathBuf::from("/home/u/.ssh/id_ed25519"));
        a.initial_dir = "/var/www".to_owned();
        a.options = "-o ProxyJump=bastion".to_owned();
        a.save_password = true;
        let mut b = Server::new();
        b.host = "10.0.0.5".to_owned();
        let c = Server { protocol: Protocol::Smb, host: "nas".to_owned(), port: 445, share: "Fotky 2026".to_owned(), domain: "DOMA".to_owned(), ..Server::new() };
        assert!(c.label().ends_with("nas") && c.validate().is_ok());
        assert!(Server { share: "a/b".to_owned(), ..c.clone() }.validate().is_err());
        let c = Server { user: "Jan Novák".to_owned(), ..c };
        assert!(c.validate().is_ok());
        assert!(Server { protocol: Protocol::Sftp, ..c.clone() }.validate().is_err());
        assert!(Server { user: "a\nshare=b".to_owned(), ..c.clone() }.validate().is_err());
        let d = Server {
            protocol: Protocol::MySql,
            host: "db".to_owned(),
            port: 3306,
            user: "zálohy".to_owned(),
            identity: Some("/etc/ca.pem".into()),
            initial_dir: "firma".to_owned(),
            tls: Tls::Verify,
            ..Server::new()
        };
        assert_eq!(d.label(), "zálohy@db");
        assert!(d.validate().is_ok() && Server { user: String::new(), ..d.clone() }.validate().is_err());
        assert_eq!(Tls::parse("?"), Tls::Verify);
        let servers = vec![a.clone(), b.clone(), c, d];
        assert_eq!(parse(&serialize(&servers)), servers);
        assert_eq!(a.label(), "admin@example.com:2222");
        assert_eq!(a.extra_args(), ["-o", "ProxyJump=bastion"]);

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers");
        let (file, none) = StoredFile::open(path.clone(), read);
        assert!(none.is_empty());
        save(&file, &servers).unwrap();
        assert_eq!(load(&path), servers);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn same_target_is_the_same_account_on_the_same_server() {
        let server = Server { host: "a.example".to_owned(), user: "me".to_owned(), ..Server::new() };
        let renamed = Server { name: "Jiný název".to_owned(), initial_dir: "/srv".to_owned(), auth: AuthMethod::Password, save_password: true, ..server.clone() };
        assert!(server.same_target(&renamed));
        for changed in [
            Server { host: "b.example".to_owned(), ..server.clone() },
            Server { port: 2222, ..server.clone() },
            Server { user: "you".to_owned(), ..server.clone() },
            Server { options: "-o HostName=b.example".to_owned(), ..server.clone() },
        ] {
            assert!(!server.same_target(&changed), "{changed:?}");
        }
    }

    #[test]
    fn validation_rejects_option_injection() {
        let mut server = Server::new();
        server.host = "-oProxyCommand=evil".to_owned();
        assert!(server.validate().is_err());
        server.host = "ok.example".to_owned();
        server.user = "-l".to_owned();
        assert!(server.validate().is_err());
        server.user = "me".to_owned();
        assert!(server.validate().is_ok());
        server.name = "a\nb".to_owned();
        assert!(server.validate().is_err());
        server.name.clear();
        server.auth = AuthMethod::Key;
        assert!(server.validate().is_err());
    }
}
