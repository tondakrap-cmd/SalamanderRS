//! Browsing and backups of real servers. MariaDB is started here when it is installed. Another
//! server can be tested, too: `SALAMANDER_TEST_DATABASE=address:port:user:password` with a user
//! that may do anything. The tests touch only databases and accounts that they have created, and
//! delete them at the end. They fail when there already is a database with a name they need.

use std::collections::BTreeMap;
use std::fs;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;

use super::backup::{Format, Options};
use super::restore::{Backup, Item};
use super::*;
use crate::remote::conn::Cancel;
use crate::remote::servers::{Protocol, Tls};
use crate::sodium::Secret;

const PASSWORD: &str = "tajné;heslo \"#";

struct Database {
    process: Option<Child>,
    server: Server,
    password: String,
    /// Has encryption with a certificate of its own authority.
    authority: Option<PathBuf>,
    // The last one, so that the server has ended before.
    temp: tempfile::TempDir,
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Some(process) = &mut self.process {
            let _ = Command::new("kill").arg(process.id().to_string()).status();
            let _ = process.wait();
        }
    }
}

fn quiet(command: &mut Command) -> bool {
    let command = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    command.status().is_ok_and(|status| status.success())
}

/// An authority and a certificate for 127.0.0.1 signed by it.
fn certificates(directory: &Path) -> bool {
    let openssl = |arguments: &str| quiet(Command::new("openssl").args(arguments.split(' ')).current_dir(directory));
    fs::write(directory.join("ext"), "subjectAltName=IP:127.0.0.1\n").unwrap();
    openssl("req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 2 -subj /CN=authority")
        && openssl("req -newkey rsa:2048 -nodes -keyout server.key -out server.csr -subj /CN=server")
        && openssl("x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 -extfile ext -out server.pem")
}

impl Database {
    fn server(port: u16, user: &str) -> Server {
        Server { protocol: Protocol::MySql, host: "127.0.0.1".into(), port, user: user.into(), ..Server::new() }
    }

    /// `None` where MariaDB is not installed.
    fn start(encrypted: bool) -> Option<Database> {
        Database::start_with(encrypted, &[])
    }

    fn start_with(encrypted: bool, options: &[&str]) -> Option<Database> {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        // A server that starts deletes temporary files of another one in the same directory.
        let files = temp.path().join("tmp");
        fs::create_dir(&files).unwrap();
        let mut install = Command::new("mariadb-install-db");
        install.env("TMPDIR", &files);
        install.args(["--no-defaults", "--auth-root-authentication-method=normal", "--skip-test-db"]).arg(format!("--datadir={}", data.display()));
        let is_root = Command::new("id").arg("-u").output().is_ok_and(|output| output.stdout == b"0\n");
        if is_root {
            install.arg("--user=root");
        }
        if !quiet(&mut install) {
            eprintln!("MariaDB not available, skipping");
            return None;
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let init = temp.path().join("init.sql");
        // The server would not read other letters here in UTF-8.
        fs::write(&init, "CREATE USER 'tester'@'%' IDENTIFIED BY 'first';\nGRANT ALL ON *.* TO 'tester'@'%' WITH GRANT OPTION;\n").unwrap();
        let mut command = Command::new("mariadbd");
        command.env("TMPDIR", &files);
        command.args(["--no-defaults", "--bind-address=127.0.0.1", "--skip-name-resolve", "--character-set-server=utf8mb4"]);
        command.arg(format!("--port={port}")).arg(format!("--datadir={}", data.display()));
        command.arg(format!("--socket={}", temp.path().join("s").display())).arg(format!("--init-file={}", init.display()));
        if is_root {
            command.arg("--user=root");
        }
        command.args(options);
        if encrypted {
            assert!(certificates(temp.path()), "openssl has failed");
            for (option, file) in [("ssl-ca", "ca.pem"), ("ssl-cert", "server.pem"), ("ssl-key", "server.key")] {
                command.arg(format!("--{option}={}", temp.path().join(file).display()));
            }
        }
        let process = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let authority = encrypted.then(|| temp.path().join("ca.pem"));
        let mut database = Database { process: Some(process), server: Database::server(port, "tester"), password: "first".into(), authority, temp };
        for _ in 0..300 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                database.admin().query_drop(format!("ALTER USER 'tester'@'%' IDENTIFIED BY '{PASSWORD}'")).unwrap();
                database.password = PASSWORD.into();
                return Some(database);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("MariaDB has not started");
    }

    /// The server from the environment.
    fn given() -> Option<Database> {
        let text = std::env::var("SALAMANDER_TEST_DATABASE").ok()?;
        let parts: Vec<&str> = text.splitn(4, ':').collect();
        let [host, port, user, password] = parts[..] else { panic!("address:port:user:password") };
        let server = Server { host: host.into(), ..Database::server(port.parse().unwrap(), user) };
        Some(Database { process: None, server, password: password.into(), authority: None, temp: tempfile::tempdir().unwrap() })
    }

    fn connect(&self, tls: Tls, identity: Option<&Path>) -> Result<Connected, String> {
        let password = self.password.clone();
        let server = Server { id: Server::new().id, tls, identity: identity.map(Path::to_owned), ..self.server.clone() };
        Connection::connect(server, Box::new(move |_, _| Some(Secret::from_str(&password))), &Cancel::default())
    }

    /// A session that can change data.
    fn admin(&self) -> mysql::Conn {
        let open = |tls| {
            let options = mysql::OptsBuilder::new().ip_or_hostname(Some(self.server.host.as_str())).tcp_port(self.server.port);
            let options = options.prefer_socket(false).user(Some(self.server.user.as_str())).pass(Some(self.password.as_str()));
            mysql::Conn::new(options.ssl_opts(tls))
        };
        let mut session = match open(Some(mysql::SslOpts::default().with_danger_accept_invalid_certs(true))) {
            Err(mysql::Error::DriverError(mysql::DriverError::TlsNotSupported)) => open(None).unwrap(),
            result => result.unwrap(),
        };
        session.query_drop("SET NAMES utf8mb4").unwrap();
        session.query_drop("SET SESSION sql_mode = CONCAT(REPLACE(REPLACE(REPLACE(@@sql_mode, 'NO_BACKSLASH_ESCAPES', ''), 'ANSI_QUOTES', ''), 'ANSI', '')), autocommit = 1").unwrap();
        session
    }

    fn fill(&self) {
        let mut session = self.admin();
        for statement in SEED {
            session.query_drop(statement).unwrap_or_else(|error| panic!("{statement}: {error}"));
        }
    }

    /// Restores files of a backup into `sal_kopie` like a person would.
    fn restore(&self, program: &Path, files: &[PathBuf]) {
        let client = client(program);
        for file in files {
            let mut command = Command::new(&client);
            command.args(["--no-defaults", "--comments", "--protocol=tcp", "--default-character-set=utf8mb4", "-h", &self.server.host, "-u", &self.server.user]);
            command.arg(format!("--port={}", self.server.port)).arg("sal_kopie").env("MYSQL_PWD", &self.password);
            let output = command.stdin(fs::File::open(file).unwrap()).output().unwrap();
            assert!(output.status.success(), "{}: {}", file.display(), String::from_utf8_lossy(&output.stderr));
        }
    }
}

/// The client next to the program for backups.
fn client(program: &Path) -> PathBuf {
    let paths = ["mariadb", "mysql"].map(|name| program.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX)));
    paths.iter().find(|path| path.is_file()).unwrap_or_else(|| panic!("no client: {paths:?}")).clone()
}

#[test]
fn client_is_found_next_to_the_program() {
    let temp = tempfile::tempdir().unwrap();
    let path = |name: &str| temp.path().join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    fs::write(path("mysql"), "").unwrap();
    assert_eq!(client(&path("mysqldump")), path("mysql"));
    fs::write(path("mariadb"), "").unwrap();
    assert_eq!(client(&path("mariadb-dump")), path("mariadb"));
}

/// A way to the server that can fail on the way.
struct Relay {
    port: u16,
    fault: std::sync::Arc<std::sync::Mutex<Fault>>,
    /// The user cancels while the server is making the session read-only.
    cancel: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<Cancel>>>>,
    /// What clients have sent since then.
    sent: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// The server does not understand the request for a read-only session.
    ReadOnly,
    /// The next connection ends after the first answer of the client.
    CutOnce,
}

/// Finds the request for a read-only session, which may arrive in parts.
#[derive(Default)]
struct ReadOnlyRequest {
    /// End of what has arrived already.
    before: Vec<u8>,
}

impl ReadOnlyRequest {
    const TEXT: &'static [u8] = b"TRANSACTION READ ONLY";

    /// Place of the last byte of the request among the new bytes.
    fn end_in(&mut self, new: &[u8]) -> Option<usize> {
        let known = self.before.len();
        self.before.extend(new);
        let end = self.before.windows(Self::TEXT.len()).position(|part| part == Self::TEXT).map(|start| start + Self::TEXT.len() - 1 - known);
        // Too short for a whole request, which is thus never found twice.
        self.before.drain(..self.before.len().saturating_sub(Self::TEXT.len() - 1));
        end
    }
}

impl Relay {
    fn to(server: &Server) -> Relay {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = Relay { port: listener.local_addr().unwrap().port(), fault: std::sync::Arc::new(std::sync::Mutex::new(Fault::None)), cancel: Default::default(), sent: Default::default() };
        let (address, fault) = ((server.host.clone(), server.port), std::sync::Arc::clone(&relay.fault));
        let (cancel, sent) = (std::sync::Arc::clone(&relay.cancel), std::sync::Arc::clone(&relay.sent));
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let (mut client, mut server) = (client.unwrap(), std::net::TcpStream::connect((address.0.as_str(), address.1)).unwrap());
                let (mut from, mut to) = (server.try_clone().unwrap(), client.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut to);
                    let _ = to.shutdown(std::net::Shutdown::Both);
                });
                let fault = std::sync::Arc::clone(&fault);
                let (cancel, sent) = (std::sync::Arc::clone(&cancel), std::sync::Arc::clone(&sent));
                std::thread::spawn(move || {
                    let mut buffer = [0; 4096];
                    let mut request = ReadOnlyRequest::default();
                    while let Ok(size @ 1..) = client.read(&mut buffer) {
                        let mut fault = fault.lock().unwrap();
                        if *fault == Fault::CutOnce {
                            *fault = Fault::None;
                            break;
                        }
                        let end = request.end_in(&buffer[..size]);
                        sent.lock().unwrap().extend(&buffer[..size]);
                        if end.is_some() {
                            if let Some(cancel) = cancel.lock().unwrap().take() {
                                sent.lock().unwrap().clear();
                                cancel.cancel();
                            }
                        }
                        if let Some(end) = end.filter(|_| *fault == Fault::ReadOnly) {
                            buffer[end] = b'X';
                        }
                        drop(fault);
                        if server.write_all(&buffer[..size]).is_err() {
                            break;
                        }
                    }
                    let _ = server.shutdown(std::net::Shutdown::Both);
                    let _ = client.shutdown(std::net::Shutdown::Both);
                });
            }
        });
        relay
    }

    fn set(&self, fault: Fault) {
        *self.fault.lock().unwrap() = fault;
    }
}

#[test]
fn relay_knows_a_request_that_arrives_in_parts() {
    use std::io::{Read, Write};
    let request = b"SET SESSION TRANSACTION READ ONLY";
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = Relay::to(&Server { host: "127.0.0.1".into(), port: listener.local_addr().unwrap().port(), ..Server::new() });
    for split in [1, 13, request.len() - 4, request.len() - 1, request.len()] {
        for fault in [Fault::None, Fault::ReadOnly] {
            relay.set(fault);
            let cancel = std::sync::Arc::new(Cancel::default());
            relay.cancel.lock().unwrap().replace(std::sync::Arc::clone(&cancel));
            let mut client = std::net::TcpStream::connect(("127.0.0.1", relay.port)).unwrap();
            let (mut server, _) = listener.accept().unwrap();
            server.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
            let mut arrived = vec![0; request.len()];
            // The second part leaves when the first one is behind the relay.
            client.write_all(&request[..split]).unwrap();
            server.read_exact(&mut arrived[..split]).unwrap();
            assert_eq!(cancel.is_cancelled(), split == request.len(), "{split}");
            client.write_all(&request[split..]).unwrap();
            server.read_exact(&mut arrived[split..]).unwrap();
            assert!(cancel.is_cancelled(), "{split}");
            let last = if fault == Fault::ReadOnly { b'X' } else { b'Y' };
            assert_eq!((&arrived[..request.len() - 1], arrived[request.len() - 1]), (&request[..request.len() - 1], last), "{split}");
        }
    }
}

/// Databases of the test alone, which end with it even when the test fails.
struct Created<'a> {
    database: &'a Database,
    names: Vec<String>,
}

impl Created<'_> {
    fn new<'a>(database: &'a Database, names: &[&str]) -> Created<'a> {
        let mut created = Created { database, names: Vec::new() };
        let mut admin = database.admin();
        for name in names {
            // Fails when there is one of somebody else.
            admin.query_drop(format!("CREATE DATABASE {name} CHARACTER SET utf8mb4")).unwrap();
            created.names.push((*name).to_owned());
        }
        created
    }

    /// A database that something else is going to create.
    fn expect(&mut self, name: &str) {
        let there: Option<String> = self.database.admin().query_first(format!("SHOW DATABASES LIKE '{name}'")).unwrap();
        assert!(there.is_none(), "{name} exists");
        self.names.push(name.to_owned());
    }
}

impl Drop for Created<'_> {
    fn drop(&mut self) {
        let mut admin = self.database.admin();
        for name in &self.names {
            let _ = admin.query_drop(format!("DROP DATABASE {name}"));
        }
    }
}

/// An account of the test alone, which ends with it even when the test fails.
struct Account<'a> {
    database: &'a Database,
    name: String,
    password: String,
}

impl Account<'_> {
    /// Has only `rights` to `sal_firma`. Its name also has what is special in the options of programs.
    fn with<'a>(database: &'a Database, rights: &str) -> Account<'a> {
        // Alone, the underscore usually means any letter.
        let mode = database.admin().query_first::<(String, String), _>("SHOW GLOBAL VARIABLES LIKE 'partial_revokes'").unwrap();
        let is_literal = mode.is_some_and(|(_, value)| value == "ON");
        Account::granted(database, &[(rights, if is_literal { "sal_firma" } else { "sal\\_firma" })])
    }

    /// With rights to databases like the patterns.
    fn granted<'a>(database: &'a Database, grants: &[(&str, &str)]) -> Account<'a> {
        let random = crate::sodium::random_hex;
        let account = Account { database, name: format!("sal \"#\\{}", random(8)), password: random(16) };
        let mut admin = database.admin();
        // Fails when there is such an account; then nothing is dropped, because it is not ours.
        if let Err(error) = admin.query_drop(format!("CREATE USER {} IDENTIFIED BY '{}'", account.quoted(), account.password)) {
            std::mem::forget(account);
            panic!("{error}");
        }
        for (rights, pattern) in grants {
            admin.query_drop(format!("GRANT {rights} ON `{pattern}`.* TO {}", account.quoted())).unwrap();
        }
        account
    }

    fn connect(&self) -> Connected {
        let password = self.password.clone();
        let server = Server { id: Server::new().id, user: self.name.clone(), ..self.database.server.clone() };
        Connection::connect(server, Box::new(move |_, _| Some(Secret::from_str(&password))), &Cancel::default()).unwrap()
    }

    fn quoted(&self) -> String {
        format!("'{}'@'%'", self.name.replace('\\', "\\\\"))
    }
}

impl Drop for Account<'_> {
    fn drop(&mut self) {
        let _ = self.database.admin().query_drop(format!("DROP USER {}", self.quoted()));
    }
}

const SEED: [&str; 15] = [
    "USE sal_firma",
    "CREATE TABLE zakaznici (id INT PRIMARY KEY AUTO_INCREMENT, jmeno VARCHAR(80), poznamka TEXT, sleva DECIMAL(8,2), \
     od DATE, logo BLOB, aktivni BIT(1), misto POINT) COMMENT='Zákazníci firmy'",
    "INSERT INTO zakaznici VALUES (1, 'Žluťoučký kůň', 'první\nřádek; \"uvozovky\"', 12.50, '2024-01-31', x'00ff10', b'1', ST_GeomFromText('POINT(1 2)')), \
     (2, '', NULL, NULL, NULL, NULL, b'0', NULL), \
     (3, 'x', '\n--\n-- Table structure for table `objednavky`\n--\n', -3, '2000-01-01', 'text', NULL, NULL)",
    "CREATE TABLE objednavky (id INT PRIMARY KEY, zakaznik INT NOT NULL, castka DECIMAL(10,2), KEY(zakaznik), \
     CONSTRAINT f FOREIGN KEY (zakaznik) REFERENCES zakaznici(id))",
    "INSERT INTO objednavky VALUES (1, 1, 100.10), (2, 1, 20), (3, 3, 0.5)",
    "CREATE TABLE `divná/tabulka%?.x` (`a``b` INT)",
    "INSERT INTO `divná/tabulka%?.x` VALUES (7)",
    "CREATE TABLE `..` (a INT)",
    "CREATE TABLE prazdna (a INT)",
    "CREATE VIEW prehled AS SELECT z.jmeno, SUM(o.castka) AS celkem FROM zakaznici z JOIN objednavky o ON o.zakaznik = z.id GROUP BY z.jmeno",
    // Its name comes before the view it needs.
    "CREATE VIEW a_prehled AS SELECT * FROM prehled",
    "CREATE TRIGGER obj_bi BEFORE INSERT ON objednavky FOR EACH ROW BEGIN\n\
     -- Table structure for table `zakaznici`\nSET NEW.castka = COALESCE(NEW.castka, 0); END",
    "CREATE PROCEDURE soucet(IN kdo INT) BEGIN SELECT SUM(castka) FROM objednavky WHERE zakaznik = kdo; END",
    "CREATE FUNCTION dvakrat(x INT) RETURNS INT DETERMINISTIC RETURN x * 2",
    "CREATE EVENT uklid ON SCHEDULE EVERY 1 DAY STARTS '2030-01-01 00:00:00' DO DELETE FROM prazdna",
];
const TABLES: [&str; 5] = ["%2E%2E.sql", "divná%2Ftabulka%25%3F.x.sql", "objednavky.sql", "prazdna.sql", "zakaznici.sql"];

/// Without times and names of databases, which differ.
fn files(directory: &Path) -> BTreeMap<String, String> {
    let content = |path: &Path| {
        let text = fs::read_to_string(path).unwrap();
        let lines = text.lines().filter(|line| !line.starts_with("-- Host:") && !line.starts_with("-- Dump completed"));
        lines.collect::<Vec<_>>().join("\n").replace("sal_kopie", "sal_firma").replace("sal_obnova", "sal_firma")
    };
    let entries = fs::read_dir(directory).unwrap().map(|entry| entry.unwrap());
    entries.map(|entry| (entry.file_name().into_string().unwrap(), content(&entry.path()))).collect()
}

/// Long values are read whole by the key of their row, whatever it consists of.
fn whole_values(database: &Database, root: &Place) {
    let _created = Created::new(database, &["sal_dlouhe"]);
    let mut admin = database.admin();
    let long = "příliš  dlouhé\n".repeat(400);
    let bytes = "00ff27".repeat(100);
    for statement in [
        "CREATE TABLE sal_dlouhe.cisla (id BIGINT UNSIGNED PRIMARY KEY, t MEDIUMTEXT, b BLOB, kratke INT)".to_owned(),
        // They differ only in the digits a floating point number does not have.
        format!("INSERT INTO sal_dlouhe.cisla VALUES (18446744073709551614, REPEAT('x', 1500), NULL, 1), (18446744073709551615, '{long}', x'{bytes}', 2)"),
        "CREATE TABLE sal_dlouhe.texty (a VARCHAR(20) COLLATE utf8mb4_czech_ci, d DATE, k VARBINARY(4), t TEXT, PRIMARY KEY(a, d, k)) CHARSET utf8mb4".to_owned(),
        format!("INSERT INTO sal_dlouhe.texty VALUES ('kůň\\'\\\\', '2024-01-31', x'00ff', '{long}'), ('kůň', '2024-01-31', x'00ff', REPEAT('y', 1500))"),
        "CREATE TABLE sal_dlouhe.bez_klice (t TEXT)".to_owned(),
        "CREATE TABLE sal_dlouhe.mezery (t TEXT)".to_owned(),
        format!("INSERT INTO sal_dlouhe.mezery VALUES {}", vec!["(REPEAT(' ', 1000))"; 50].join(", ")),
        format!("INSERT INTO sal_dlouhe.bez_klice VALUES ('{long}')"),
    ] {
        admin.query_drop(statement).unwrap();
    }
    let read = |table: &str| read_table(&root.join("sal_dlouhe").join(table), document::Limit { rows: 100, text: 1_000_000 }).unwrap();
    let value = |shown: &Shown, row: usize, column: usize| {
        let value = shown.values(row, &[column]).unwrap().remove(0).unwrap();
        (value.raw().to_owned(), value.cut)
    };
    let numbers = read("cisla");
    let shown = numbers.table.rows[1][1].as_ref().unwrap();
    assert!(shown.cut && shown.shown.ends_with('…') && !numbers.is_read(1, &[1]) && numbers.is_read(1, &[0, 3]));
    assert_eq!(value(&numbers, 1, 1), (long.clone(), false));
    assert_eq!(value(&numbers, 1, 2), (format!("0x{}", bytes.to_uppercase()), false));
    assert_eq!(value(&numbers, 0, 1), ("x".repeat(1500), false));
    let row = numbers.values(1, &[0, 1, 2, 3]).unwrap();
    assert_eq!(row[1].as_ref().unwrap().raw(), long);
    assert_eq!(row[3].as_ref().unwrap().raw(), "2");
    assert!(numbers.values(0, &[2]).unwrap()[0].is_none());
    let texts = read("texty");
    let mut found = [value(&texts, 0, 3), value(&texts, 1, 3)];
    found.sort();
    assert_eq!(found, [(long.clone(), false), ("y".repeat(1500), false)]);
    // Nothing tells which row it is.
    let without = read("bez_klice");
    let beginning: String = long.chars().take(1000).collect();
    assert!(without.is_read(0, &[0]));
    assert_eq!(value(&without, 0, 0), (beginning, true));
    // Somebody changes the row and leaves its key: an old value does not get among new ones.
    for change in ["kratke = 3", "kratke = NULL", "kratke = 2, t = REPEAT('z', 1500)", "t = 'z'", "t = NULL", "t = LEFT('{long}', 1000)", "b = LEFT(x'{bytes}', 32)"] {
        // Each alone.
        let change = change.replace("{long}", &long).replace("{bytes}", &bytes);
        admin.query_drop(format!("UPDATE sal_dlouhe.cisla SET kratke = 2, t = '{long}', b = x'{bytes}' WHERE b IS NOT NULL")).unwrap();
        assert!(numbers.values(1, &[0, 1, 2, 3]).is_ok());
        admin.query_drop(format!("UPDATE sal_dlouhe.cisla SET {change} WHERE b IS NOT NULL")).unwrap();
        assert!(numbers.values(1, &[0, 1, 2, 3]).is_err(), "{change}");
    }
    admin.query_drop("DELETE FROM sal_dlouhe.cisla WHERE b IS NOT NULL").unwrap();
    assert!(numbers.values(1, &[1]).is_err());
    // Values that look short take memory, too.
    let place = root.join("sal_dlouhe").join("mezery");
    let rows = |text| read_table(&place, document::Limit { rows: 100, text }).unwrap().table.rows.len();
    assert_eq!((rows(10_000), rows(1_000_000)), (10, 50));
}

fn check(database: &Database) {
    let _created = Created::new(database, &["sal_firma", "sal_kopie", "sal1firma"]);
    database.fill();
    let connection = database.connect(Tls::Auto, None).unwrap();
    let root = Place::root(&connection.server.id);
    let firma = root.join("sal_firma");
    let options = |dest: &Path, format: Format, overwrite: bool| Options { dest: dest.to_owned(), format, overwrite, program: None };
    let run = |places: &[Place], options: &Options| backup::run(&connection, places, options, &AtomicBool::new(false), &mut |_| {});

    // Browsing.
    let listing = read_directory(&root).unwrap();
    assert!(listing.entries.iter().any(|entry| entry.path == firma.path() && entry.is_dir_like()));
    let listing = read_directory(&firma).unwrap();
    let mut names: Vec<(&str, &str)> = listing.entries.iter().map(|entry| (entry.name.to_str().unwrap(), entry.detail.as_str())).collect();
    names.sort_unstable();
    assert_eq!(names.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["..", "a_prehled", "divná/tabulka%?.x", "objednavky", "prazdna", "prehled", "zakaznici"]);
    assert_eq!(names[5].1, VIEW);
    assert!(read_directory(&root.join("SAL_FIRMA_neni")).is_err());
    let limit = document::Limit { rows: 2, text: 100_000 };
    let shown = read_table(&firma.join("zakaznici"), limit).unwrap();
    let table = &shown.table;
    assert!(table.status.contains("prvních 2 řádků, tabulka pokračuje") && table.rows.len() == 2, "{}", table.status);
    assert!(table.rows.iter().all(|row| row.len() == table.columns.len()));
    let has = |text: &str| table.rows.iter().flatten().any(|value| value.as_ref().is_some_and(|value| value.shown == text));
    assert!(has("0x00FF10") && has("POINT(1 2)") && table.rows.iter().flatten().any(Option::is_none), "{:?}", table.rows);
    // Line breaks are only shown as spaces.
    assert_eq!(shown.values(0, &[2]).unwrap()[0].as_ref().unwrap().raw(), "první\nřádek; \"uvozovky\"");
    whole_values(&database, &root);
    let text = read_table_text(&firma.join("zakaznici"), limit).unwrap().text;
    assert!(text.contains("Žluťoučký kůň") && text.contains("NULL"), "{text}");
    assert!(read_table_text(&firma.join("divná/tabulka%?.x"), limit).unwrap().text.contains('7'));
    assert!(read_table_text(&firma.join("a_prehled"), limit).unwrap().text.contains("120.10"));
    assert!(read_table(&firma.join("neni"), limit).is_err());
    assert!(describe(&firma.join("zakaznici")).unwrap().contains("Zákazníci firmy"));
    assert!(describe(&firma).unwrap().contains("Tabulek: 5, pohledů: 2"));
    // Spaces count, too, so the text is cut before all the rows that were read.
    let table = read_table_text(&firma.join("zakaznici"), document::Limit { rows: 10, text: 300 }).unwrap();
    let shown = table.text.matches('\n').count() - 2;
    assert!(table.truncated && shown < 3 && table.status.starts_with(&format!("prvních {shown} řádků")), "{}\n{}", table.status, table.text);

    // What is known about a database is shown also in the list of databases.
    let listed = || read_directory(&root).unwrap().entries.into_iter().find(|entry| entry.path == firma.path()).unwrap();
    assert!(listed().total.is_some());
    let slow = connection.begin_reading();
    connection.set_totals("sal_firma", connection.begin_reading(), Totals::default());
    // A reading that began earlier and ends later.
    connection.set_totals("sal_firma", slow, Totals { size: 1, ..Totals::default() });
    assert_eq!(known_database(&firma).unwrap().total, Some(0));
    let totals = count_database(&connection, &firma).unwrap();
    assert!(totals.size > 0 && totals.rows > 0);
    let entry = listed();
    assert_eq!((entry.total, entry.detail), (Some(totals.size), format!("~{}", format_bytes_exact(totals.rows))));
    assert!(count_database(&connection, &root.join("sal_neni")).is_err() && known_database(&root.join("sal_neni")).is_none());
    // The server itself refuses changes.
    assert!(connection.browse(|session| session.query_drop("DELETE FROM sal_firma.prazdna")).is_err());

    // A backup of the whole database, its restoring and another backup, which must be the same.
    let temp = database.temp.path();
    let result = run(std::slice::from_ref(&firma), &options(&temp.join("a"), Format::Sql, false));
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(fs::read_dir(temp.join("a")).unwrap().count(), 1);
    let first = files(&temp.join("a/sal_firma"));
    let others = ["_0_databaze.sql", "_1_procedury.sql", "_2_pohledy.sql", "_3_triggery.sql", "_4_udalosti.sql"];
    let mut expected: Vec<&str> = TABLES.iter().chain(&others).copied().collect();
    expected.sort_unstable();
    assert_eq!(first.keys().collect::<Vec<_>>(), expected);
    assert_eq!(result.done, 10);
    let program = dump::find(None, connection.is_mariadb).unwrap();
    // The first file would switch to the original database.
    let order: Vec<PathBuf> = TABLES.iter().chain(&others[1..]).map(|name| temp.join("a/sal_firma").join(name)).collect();
    database.restore(&program.path, &order);
    let result = run(&[root.join("sal_kopie")], &options(&temp.join("a"), Format::Sql, false));
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    for (name, content) in files(&temp.join("a/sal_kopie")) {
        assert!(content == first[&name], "{name}: {content}\n---- instead of ----\n{}", first[&name]);
    }
    let rows = |database: &str| connection.browse(|session| rows(session, &format!("SELECT * FROM {database}.a_prehled ORDER BY 1"))).unwrap();
    assert_eq!(rows("sal_kopie"), rows("sal_firma"));

    // What is there, stays, unless it is to be overwritten.
    let result = run(std::slice::from_ref(&firma), &options(&temp.join("a"), Format::Sql, false));
    assert!(result.done == 0 && result.errors.len() == 1);
    let result = run(std::slice::from_ref(&firma), &options(&temp.join("a"), Format::Sql, true));
    assert!(result.done == 10 && result.errors.is_empty());
    let result = run(&[root.join("information_schema")], &options(&temp.join("a"), Format::Sql, false));
    assert!(result.errors.len() == 1 && result.done == 0);

    // When a part could not be read, the earlier backup stays whole, although the data are newer.
    let mut admin = database.admin();
    admin.query_drop("INSERT INTO sal_firma.prazdna VALUES (5)").unwrap();
    let raw = |directory: &str| -> BTreeMap<PathBuf, Vec<u8>> {
        let paths = fs::read_dir(temp.join(directory)).unwrap().map(|entry| entry.unwrap().path());
        paths.map(|path| (path.clone(), fs::read(&path).unwrap())).collect()
    };
    #[cfg(unix)]
    for part in ["--force", "--routines", "--triggers", "--events", "--opt"] {
        use std::os::unix::fs::PermissionsExt;
        let before = raw("a/sal_firma");
        let broken = temp.join("broken");
        // The last one stands for the tables.
        let condition = if part == "--opt" { "*--no-data*|*--force*|*--version*) ;; *)".to_owned() } else { format!("*{part}*)") };
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in {condition} echo '-- cut'; echo lost >&2; exit 2;; esac\nexec '{}' \"$@\"\n",
            program.path.display()
        );
        fs::write(&broken, script).unwrap();
        fs::set_permissions(&broken, fs::Permissions::from_mode(0o755)).unwrap();
        let options = Options { program: Some(broken), ..options(&temp.join("a"), Format::Sql, true) };
        let result = run(std::slice::from_ref(&firma), &options);
        assert!(result.done == 0 && result.errors[0].error.contains("lost"), "{part}: {result:?}");
        assert!(raw("a/sal_firma") == before, "{part}");
        assert_eq!(fs::read_dir(temp.join("a")).unwrap().count(), 2);
    }
    // Neither when its list of files is damaged.
    let list = temp.join("a/sal_firma/_0_databaze.sql");
    let whole = fs::read(&list).unwrap();
    let text = String::from_utf8(whole.clone()).unwrap();
    // Without its end, or also without the last file.
    let cuts = [text.rfind("-- ").unwrap(), text.rfind("--   ").unwrap()];
    for cut in cuts {
        fs::write(&list, &text[..cut]).unwrap();
        let before = raw("a/sal_firma");
        let result = run(std::slice::from_ref(&firma), &options(&temp.join("a"), Format::Sql, true));
        assert!(result.done == 0 && result.errors[0].error.contains("poškozený") && raw("a/sal_firma") == before, "{result:?}");
    }
    fs::write(&list, whole).unwrap();
    admin.query_drop("DELETE FROM sal_firma.prazdna").unwrap();

    // Chosen tables.
    let chosen = [firma.join("objednavky"), firma.join("prehled"), firma.join("..")];
    let result = run(&chosen, &options(&temp.join("b"), Format::Sql, false));
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let found = files(&temp.join("b"));
    assert_eq!(found.keys().collect::<Vec<_>>(), ["%2E%2E.sql", "objednavky.sql", "objednavky.triggery.sql", "prehled.sql"]);
    assert_eq!(found["objednavky.sql"], first["objednavky.sql"]);
    // Triggers of an older table must not stay next to a new one.
    fs::write(temp.join("b/prazdna.triggery.sql"), "old").unwrap();
    let before = raw("b");
    let result = run(&[firma.join("prazdna")], &options(&temp.join("b"), Format::Sql, true));
    assert!(result.done == 0 && result.errors[0].error.contains("prazdna.triggery.sql") && raw("b") == before, "{result:?}");
    let result = run(&chosen, &options(&temp.join("b"), Format::Sql, true));
    assert!(result.done == 4 && result.errors.is_empty(), "{result:?}");
    // Neither a new table next to an old view or old triggers, not even when it had none before.
    #[cfg(unix)]
    for part in ["sal_firma prehled", "--triggers"] {
        use std::os::unix::fs::PermissionsExt;
        let dest = temp.join("h");
        let chosen = [firma.join("objednavky"), firma.join("prehled")];
        let _ = fs::remove_dir_all(&dest);
        assert!(run(&chosen, &options(&dest, Format::Sql, false)).errors.is_empty());
        if part == "--triggers" {
            fs::remove_file(dest.join("objednavky.triggery.sql")).unwrap();
        }
        let before = raw("h");
        admin.query_drop("UPDATE sal_firma.objednavky SET castka = castka + 1").unwrap();
        let broken = temp.join("broken");
        let script = format!("#!/bin/sh\ncase \"$*\" in *'{part}'*) echo lost >&2; exit 2;; esac\nexec '{}' \"$@\"\n", program.path.display());
        fs::write(&broken, script).unwrap();
        fs::set_permissions(&broken, fs::Permissions::from_mode(0o755)).unwrap();
        let options = Options { program: Some(broken), ..options(&dest, Format::Sql, true) };
        let result = run(&chosen, &options);
        assert!(result.done == 0 && result.errors[0].error.contains("lost"), "{part}: {result:?}");
        assert!(raw("h") == before, "{part}");
        admin.query_drop("UPDATE sal_firma.objednavky SET castka = castka - 1").unwrap();
    }
    // A table whose name looks like triggers of another one.
    admin.query_drop("CREATE TABLE sal_firma.`prazdna.triggery` (a INT)").unwrap();
    let similar = [firma.join("prazdna"), firma.join("prazdna.triggery")];
    for overwrite in [false, true] {
        let result = run(&similar, &options(&temp.join("i"), Format::Sql, overwrite));
        assert!(result.done == 2 && result.errors.is_empty(), "{result:?}");
    }
    let before = raw("i");
    let result = run(&similar[..1], &options(&temp.join("i"), Format::Sql, true));
    assert!(result.done == 0 && !result.errors[0].error.contains("smažte") && raw("i") == before, "{result:?}");
    admin.query_drop("DROP TABLE sal_firma.`prazdna.triggery`").unwrap();

    // Overwriting a backup of the whole database leaves nothing obsolete there, only files of others.
    for statement in ["CREATE TABLE sal_kopie.zrusena (a INT)", "CREATE TRIGGER sal_kopie.zr BEFORE INSERT ON sal_kopie.zrusena FOR EACH ROW SET NEW.a = 1"] {
        admin.query_drop(statement).unwrap();
    }
    let kopie = temp.join("f/sal_kopie");
    let backup = || {
        let result = run(&[root.join("sal_kopie")], &options(&temp.join("f"), Format::Sql, true));
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        files(&kopie)
    };
    assert!(backup().contains_key("zrusena.sql"));
    fs::write(kopie.join("moje.sql"), "-- MariaDB dump").unwrap();
    admin.query_drop("DROP TABLE sal_kopie.zrusena").unwrap();
    admin.query_drop("DROP TRIGGER sal_kopie.obj_bi").unwrap();
    let found = backup();
    assert!(!found.contains_key("zrusena.sql") && !found.contains_key("_3_triggery.sql"));
    assert!(found.contains_key("moje.sql") && found.contains_key("zakaznici.sql"));

    // A broken view does not spoil the rest.
    admin.query_drop("CREATE TABLE sal_kopie.docasna (a INT)").unwrap();
    admin.query_drop("CREATE VIEW sal_kopie.b_rozbity AS SELECT * FROM sal_kopie.docasna").unwrap();
    admin.query_drop("DROP TABLE sal_kopie.docasna").unwrap();
    let result = run(&[root.join("sal_kopie")], &options(&temp.join("d"), Format::Sql, false));
    assert!(result.errors.len() == 1 && result.errors[0].error.contains("b_rozbity"), "{:?}", result.errors);
    let views = &files(&temp.join("d/sal_kopie"))["_2_pohledy.sql"];
    assert!(views.contains("`prehled`") && views.contains("`a_prehled`"));

    // But it does not replace a backup that has all views.
    let before = raw("f/sal_kopie");
    let result = run(&[root.join("sal_kopie")], &options(&temp.join("f"), Format::Sql, true));
    assert!(result.done == 0 && result.errors[0].error.contains("b_rozbity") && raw("f/sal_kopie") == before, "{result:?}");

    // CSV.
    let result = run(std::slice::from_ref(&firma), &options(&temp.join("c"), Format::Csv, false));
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let table = fs::read_to_string(temp.join("c/sal_firma/zakaznici.csv")).unwrap();
    assert_eq!(
        table,
        "\u{feff}id;jmeno;poznamka;sleva;od;logo;aktivni;misto\r\n\
         1;Žluťoučký kůň;\"první\nřádek; \"\"uvozovky\"\"\";12,50;2024-01-31;0x00ff10;1;POINT(1 2)\r\n\
         2;\"\";;;;;0;\r\n\
         3;x;\"'\n--\n-- Table structure for table `objednavky`\n--\n\";-3,00;2000-01-01;0x74657874;;\r\n"
    );
    assert_eq!(fs::read_dir(temp.join("c/sal_firma")).unwrap().count(), 5);

    // A failure of the disk at the very beginning does not even start the reading.
    struct Full;
    impl std::io::Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::StorageFull.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut session = connection.job_session().unwrap();
    let selects = |session: &mut mysql::Conn| super::rows(session, "SHOW SESSION STATUS LIKE 'Com_select'").unwrap()[0][1].clone().unwrap().parse::<u32>().unwrap();
    let before = selects(&mut session);
    let result = csv::write(&mut session, ("sal_firma", "zakaznici"), &mut Full, &AtomicBool::new(false), &mut |_| {});
    assert!(matches!(result, Err(csv::Failure::Disk(error)) if error.kind() == std::io::ErrorKind::StorageFull));
    // Only the one for the names of columns.
    assert_eq!(selects(&mut session), before + 1);

    // A session that the server has closed meanwhile is replaced; others are none of our business.
    let mut other = database.admin();
    let session = || connection.browse(|session| Ok(session.connection_id())).unwrap();
    let closed = session();
    admin.query_drop(format!("KILL {closed}")).unwrap();
    assert!(read_directory(&firma).is_ok());
    assert_ne!(session(), closed);
    assert_eq!(other.query_first::<u32, _>("SELECT 1").unwrap(), Some(1));

    // An account that can only read is enough.
    let account = Account::with(database, "SELECT, SHOW VIEW, TRIGGER, EVENT");
    let reader = account.connect();
    let place = Place::root(&reader.server.id).join("sal_firma");
    let visible = read_directory(&Place::root(&reader.server.id)).unwrap();
    let visible: Vec<&str> = visible.entries.iter().filter_map(|entry| entry.name.to_str()).filter(|name| name.starts_with("sal")).collect();
    assert_eq!(visible, ["sal_firma"]);
    let result = backup::run(&reader, &[place], &options(&temp.join("e"), Format::Sql, false), &AtomicBool::new(false), &mut |_| {});
    let found = files(&temp.join("e/sal_firma"));
    for name in TABLES.iter().chain(&["_2_pohledy.sql", "_3_triggery.sql", "_4_udalosti.sql"]) {
        assert!(found[*name] == first[*name], "{name}");
    }
    // Servers hide routines from it, which the backup has to mention.
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(!found.contains_key("_1_procedury.sql") && found["_0_databaze.sql"].contains("účet nesmí vidět"));
    reader.disconnect();
    drop(account);

    // Without other rights than to read, a backup has data and says what may be missing.
    let account = Account::with(database, "SELECT, SHOW VIEW");
    let reader = account.connect();
    let place = Place::root(&reader.server.id).join("sal_firma");
    let result = backup::run(&reader, std::slice::from_ref(&place), &options(&temp.join("g"), Format::Sql, false), &AtomicBool::new(false), &mut |_| {});
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let found = files(&temp.join("g/sal_firma"));
    assert_eq!(found.len(), TABLES.len() + 2);
    assert_eq!(found["_0_databaze.sql"].matches("účet nesmí vidět").count(), 3);
    // What it does not see, must not disappear from a backup of somebody else.
    let whole = files(&temp.join("a/sal_firma"));
    let result = backup::run(&reader, std::slice::from_ref(&place), &options(&temp.join("a"), Format::Sql, true), &AtomicBool::new(false), &mut |_| {});
    assert!(result.done == 0 && result.errors.len() == 1 && result.errors[0].error.contains("nemusí vidět"), "{result:?}");
    assert!(files(&temp.join("a/sal_firma")) == whole);
    // Its own can be replaced.
    let result = backup::run(&reader, &[place], &options(&temp.join("g"), Format::Sql, true), &AtomicBool::new(false), &mut |_| {});
    assert!(result.errors.is_empty() && files(&temp.join("g/sal_firma")) == found, "{result:?}");
    reader.disconnect();
    drop(account);

    restoring(database, &connection, &first);
    hidden_triggers(database, &connection);
    if database.process.is_some() {
        settings(database);
    }
    cancel(database, &connection, &mut admin);
    count(database, &connection);
    connection.disconnect();
    assert!(read_directory(&root).is_err());
}

/// The backup in `a/sal_firma` becomes another database.
fn restoring(database: &Database, connection: &Connection, original: &BTreeMap<String, String>) {
    use std::sync::atomic::Ordering;
    const NEW: &str = "sal_obnova";
    let mut created = Created::new(database, &[]);
    created.expect(NEW);
    let mut admin = database.admin();
    let temp = database.temp.path();
    let source = temp.join("a/sal_firma");
    let read = |directory: &Path| Backup::read(directory).unwrap();
    let item = |directory: &Path, overwrite: bool| Item { backup: read(directory), target: NEW.into(), overwrite };
    let run = |item: Item| restore::run(connection, &[item], None, &AtomicBool::new(false), &mut |_| {});
    let is_there = || restore::existing(connection, &[NEW.to_owned()]).unwrap() == [NEW];
    let again = |name: &str| {
        let options = Options { dest: temp.join(name), format: Format::Sql, overwrite: false, program: None };
        let result = backup::run(connection, &[Place::root(&connection.server.id).join(NEW)], &options, &AtomicBool::new(false), &mut |_| {});
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        files(&temp.join(name).join(NEW))
    };
    let same = |found: BTreeMap<String, String>| {
        for (name, content) in original {
            assert!(found[name] == *content, "{name}: {}\n---- instead of ----\n{content}", found[name]);
        }
        assert_eq!(found.len(), original.len());
    };
    assert_eq!(read(&source).database, "sal_firma");
    let result = run(item(&source, false));
    assert!(result.errors.is_empty() && result.done == 9, "{result:?}");
    same(again("r1"));
    // `same` would not see a view that still reads the original database.
    for entry in fs::read_dir(temp.join("r1").join(NEW)).unwrap().map(|entry| entry.unwrap()) {
        assert!(!fs::read_to_string(entry.path()).unwrap().contains("sal_firma"), "{:?}", entry.path());
    }

    // What exists, stays as it is.
    admin.query_drop(format!("INSERT INTO {NEW}.prazdna VALUES (8)")).unwrap();
    let result = run(item(&source, false));
    assert!(result.done == 0 && result.errors[0].error.contains("už existuje"), "{result:?}");
    let rows: Option<u32> = admin.query_first(format!("SELECT COUNT(*) FROM {NEW}.prazdna")).unwrap();
    assert_eq!(rows, Some(1));
    // Unless the user wants to replace it, and then only what is in the backup.
    admin.query_drop(format!("CREATE TABLE {NEW}.navic (a INT)")).unwrap();
    let result = run(item(&source, true));
    assert!(result.errors.is_empty() && result.done == 9, "{result:?}");
    let mut found = again("r2");
    assert!(found.remove("navic.sql").is_some());
    found.insert("_0_databaze.sql".into(), original["_0_databaze.sql"].clone());
    same(found);
    let result = run(Item { target: "mysql".into(), ..item(&source, true) });
    assert!(result.done == 0 && result.errors[0].error.contains("pro sebe"), "{result:?}");
    admin.query_drop(format!("DROP DATABASE {NEW}")).unwrap();

    // Changes one file of a copy of the backup.
    let changed = |file: &str, change: &dyn Fn(&str) -> String| {
        let copy = temp.join("changed");
        let _ = fs::remove_dir_all(&copy);
        fs::create_dir(&copy).unwrap();
        for entry in fs::read_dir(&source).unwrap().map(|entry| entry.unwrap()) {
            fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
        }
        let text = fs::read_to_string(copy.join(file)).unwrap();
        fs::write(copy.join(file), change(&text)).unwrap();
        copy
    };
    // A failure in tables leaves nothing there, not even the tables before it.
    let copy = changed("zakaznici.sql", &|text| text.replace("INSERT INTO", "INSRT INTO"));
    let result = run(item(&copy, false));
    assert!(result.done == 0 && result.errors.len() == 1 && result.errors[0].error.contains("ERROR 1064"), "{result:?}");
    assert!(result.errors[0].error.contains("odstranil") && !is_there(), "{result:?}");
    // A file that was cut, is known before anything begins.
    let copy = changed("zakaznici.sql", &|text| text[..text.len() / 2].to_owned());
    assert!(Backup::read(&copy).unwrap_err().contains("zakaznici.sql"));
    // Nothing in a backup starts programs.
    let started = temp.join("started");
    for command in ["\\!", "system"] {
        let copy = changed("prazdna.sql", &|text| text.replace("CREATE TABLE", &format!("{command} touch '{}'\nCREATE TABLE", started.display())));
        let result = run(item(&copy, false));
        assert!(!result.errors.is_empty() && !started.exists() && !is_there(), "{command}: {result:?}");
    }
    // Without procedures the data are still of use.
    let copy = changed("_1_procedury.sql", &|text| text.replace("PROCEDURE `soucet`", "PROCDURE `soucet`"));
    let result = run(item(&copy, false));
    assert!(result.done == 8 && result.errors.len() == 1 && result.errors[0].error.contains("data jsou obnovená"), "{result:?}");
    let found = again("r3");
    assert!(found["zakaznici.sql"] == original["zakaznici.sql"] && found["_3_triggery.sql"] == original["_3_triggery.sql"]);
    admin.query_drop(format!("DROP DATABASE {NEW}")).unwrap();

    // The user cancels a long restoring.
    let long = format!("INSERT INTO `prazdna` VALUES {};\n", vec!["(1)"; 200_000].join(","));
    let copy = changed("prazdna.sql", &|text| text.replace("/*!40103 SET TIME_ZONE=@OLD_TIME_ZONE */;", &format!("{}\n/*!40103 SET TIME_ZONE=@OLD_TIME_ZONE */;", long.repeat(20))));
    for overwrite in [false, true] {
        if overwrite {
            admin.query_drop(format!("CREATE DATABASE {NEW}")).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut cancelled = None;
        let result = restore::run(connection, &[item(&copy, overwrite)], None, &cancel, &mut |path| {
            if path.to_string_lossy().contains("prazdna") {
                cancel.store(true, Ordering::Relaxed);
                cancelled.get_or_insert_with(std::time::Instant::now);
            }
        });
        assert!(result.cancelled && is_there() == overwrite, "{result:?}");
        assert!(cancelled.unwrap().elapsed() < Duration::from_secs(20));
        assert_eq!(result.errors.iter().filter(|error| error.error.contains("jen zčásti")).count(), usize::from(overwrite), "{result:?}");
    }
    admin.query_drop(format!("DROP DATABASE {NEW}")).unwrap();

    // An account that can only read changes nothing.
    let account = Account::with(database, "SELECT, SHOW VIEW");
    let reader = account.connect();
    let result = restore::run(&reader, &[item(&source, false)], None, &AtomicBool::new(false), &mut |_| {});
    assert!(result.done == 0 && result.errors[0].error.contains("nejde vytvořit") && !is_there(), "{result:?}");
    reader.disconnect();
    // Sessions for browsing are read-only all the time.
    assert!(connection.browse(|session| session.query_drop("DELETE FROM sal_firma.prazdna")).is_err());
}

/// A right that only seems to be to the database does not let the account replace a backup with
/// triggers, which the server hides from it.
fn hidden_triggers(database: &Database, connection: &Connection) {
    // Patterns with it fit only databases of this test.
    let prefix = format!("sal{}", crate::sodium::random_hex(6));
    let (first, second) = (format!("{prefix}1eu"), format!("{prefix}b"));
    let _created = Created::new(database, &[&first, &second]);
    let mut admin = database.admin();
    for (name, patterns) in [(&first, [first.clone(), format!("{prefix}_eu")]), (&second, [format!("{prefix}_"), format!("{prefix}%")])] {
        admin.query_drop(format!("CREATE TABLE {name}.t (a INT)")).unwrap();
        admin.query_drop(format!("CREATE TRIGGER {name}.tr BEFORE INSERT ON {name}.t FOR EACH ROW SET NEW.a = 1")).unwrap();
        let options = Options { dest: database.temp.path().join("hidden"), format: Format::Sql, overwrite: true, program: None };
        let run = |connection: &Connection| {
            backup::run(connection, &[Place::root(&connection.server.id).join(name)], &options, &AtomicBool::new(false), &mut |_| {})
        };
        assert!(run(connection).errors.is_empty());
        let before = files(&options.dest.join(name));
        assert!(before.contains_key("_3_triggery.sql"));
        let account = Account::granted(database, &[("SELECT, SHOW VIEW", &patterns[0]), ("TRIGGER", &patterns[1])]);
        let reader = account.connect();
        let result = run(&reader);
        assert!(result.done == 0 && result.errors.len() == 1, "{result:?}");
        assert!(files(&options.dest.join(name)) == before);
        reader.disconnect();
    }
}

/// The session is always as the settings of the server and the panel say. Only for a server
/// started here: some of the sessions are not encrypted.
fn settings(database: &Database) {
    let relay = Relay::to(&database.server);
    let through = Database { process: None, server: Server { port: relay.port, ..database.server.clone() }, password: database.password.clone(), authority: None, temp: tempfile::tempdir().unwrap() };

    // A failure on the way is not a reason to log in without encryption.
    let encryption = database.connect(Tls::Auto, None).map(|connection| {
        connection.disconnect();
        connection.encryption
    });
    relay.set(Fault::CutOnce);
    let result = through.connect(Tls::Auto, None);
    assert!(encryption != Ok(Encryption::Unverified) || result.is_err());
    relay.set(Fault::None);

    // Without a read-only session there is none, neither the first nor a later one.
    let off = through.connect(Tls::Off, None).unwrap();
    let number = off.browse(|session| Ok(session.connection_id())).unwrap();
    relay.set(Fault::ReadOnly);
    assert!(off.job_session().err().unwrap().contains("jen pro čtení"));
    assert_eq!(off.browse(|session| Ok(session.connection_id())).unwrap(), number);
    database.admin().query_drop(format!("KILL {number}")).unwrap();
    assert!(off.browse(|session| session.query_drop("SELECT 1")).unwrap_err().contains("jen pro čtení"));
    assert!(through.connect(Tls::Off, None).err().unwrap().contains("jen pro čtení"));
    relay.set(Fault::None);

    // Nothing more is asked after the user has cancelled.
    let cancel = std::sync::Arc::new(Cancel::default());
    relay.cancel.lock().unwrap().replace(std::sync::Arc::clone(&cancel));
    let server = Server { id: Server::new().id, tls: Tls::Off, ..through.server.clone() };
    let password = database.password.clone();
    let result = Connection::connect(server, Box::new(move |_, _| Some(Secret::from_str(&password))), &cancel);
    assert_eq!(result.err().unwrap(), crate::remote::conn::CANCELLED);
    let sent = String::from_utf8_lossy(&relay.sent.lock().unwrap()).into_owned();
    assert!(relay.cancel.lock().unwrap().is_none() && !sent.contains("SET"), "{sent}");

    // Other settings need another connection.
    let renamed = Server { name: "jiné jméno".into(), save_password: !off.server.save_password, ..off.server.clone() };
    assert!(conn::get_for(&renamed).is_some());
    let verified = Server { tls: Tls::Verify, ..off.server.clone() };
    assert!(conn::get_for(&verified).is_none() && conn::get(&off.server.id).is_none());
    let password = database.password.clone();
    let handler = move |_, _: &str| Some(Secret::from_str(&password));
    assert!(Connection::connect(verified, Box::new(handler.clone()), &Cancel::default()).is_err());
    // The old one does not take the new one with it.
    let new = Connection::connect(off.server.clone(), Box::new(handler), &Cancel::default()).unwrap();
    off.disconnect();
    assert!(conn::get(&new.server.id).is_some());
    new.disconnect();
}

/// Cancelling ends soon and leaves nothing behind.
fn cancel(database: &Database, connection: &Connection, admin: &mut mysql::Conn) {
    admin.query_drop("CREATE TABLE sal_kopie.velka (a INT, b VARCHAR(500))").unwrap();
    admin.query_drop("INSERT INTO sal_kopie.velka VALUES (1, REPEAT('x', 500))").unwrap();
    for _ in 0..18 {
        admin.query_drop("INSERT INTO sal_kopie.velka SELECT * FROM sal_kopie.velka").unwrap();
    }
    for format in Format::ALL {
        let dest = database.temp.path().join(format!("cancelled {format:?}"));
        let cancel = AtomicBool::new(false);
        let options = Options { dest: dest.clone(), format, overwrite: false, program: None };
        let place = Place::root(&connection.server.id).join("sal_kopie").join("velka");
        let mut cancelled = None;
        let result = backup::run(connection, &[place], &options, &cancel, &mut |path| {
            if path.to_string_lossy().contains("velka") {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                cancelled.get_or_insert_with(std::time::Instant::now);
            }
        });
        assert!(result.cancelled && result.done == 0 && result.errors.is_empty(), "{result:?}");
        assert!(cancelled.unwrap().elapsed() < Duration::from_secs(5));
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    }
}

/// The server accepts the connection and says nothing, at once or only when the library connects.
/// It keeps its end open.
#[test]
fn cancelling_disconnects_from_a_silent_server() {
    use std::io::{Read, Write};
    for greets_first in [false, true] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Database::server(listener.local_addr().unwrap().port(), "me");
        let cancel = std::sync::Arc::new(Cancel::default());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn({
            let cancel = std::sync::Arc::clone(&cancel);
            move || {
                let handler = move |_, _: &str| greets_first.then(|| Secret::from_str("x"));
                sender.send(Connection::connect(server, Box::new(handler), &cancel).map(drop))
            }
        });
        let (mut client, _) = listener.accept().unwrap();
        if greets_first {
            client.write_all(b"x").unwrap();
            client = listener.accept().unwrap().0;
        }
        std::thread::sleep(Duration::from_millis(200));
        cancel.cancel();
        // Only the library makes anybody wait.
        let limit = Duration::from_secs(if greets_first { 15 } else { 3 });
        assert_eq!(receiver.recv_timeout(limit).unwrap().unwrap_err(), crate::remote::conn::CANCELLED);
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        // The library may still say goodbye.
        client.read_to_end(&mut Vec::new()).unwrap();
    }
}

#[test]
fn nobody_is_asked_for_a_password_to_a_server_that_hangs_up() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Database::server(listener.local_addr().unwrap().port(), "me");
    let closing = std::thread::spawn(move || drop(listener.accept().unwrap()));
    let error = Connection::connect(server, Box::new(|_, _| panic!("asked for a password")), &Cancel::default()).err().unwrap();
    assert!(error.contains("spojení") && error != crate::remote::conn::CANCELLED, "{error}");
    closing.join().unwrap();
}

/// Only the connection of the beginning is asked, and not after failures.
fn count(database: &Database, connection: &Connected) {
    let root = Place::root(&connection.server.id);
    let missing: Vec<Place> = (0..5).map(|number| root.join(&format!("sal_neni{number}"))).collect();
    let mut results = Vec::new();
    count_databases(connection, missing, |_, result| {
        results.push(result);
        true
    });
    assert!(results.len() == 3 && results.iter().all(Result::is_err), "{results:?}");

    let places = vec![root.join("sal_firma"), root.join("sal_kopie")];
    let (mut found, mut new) = (0, None);
    count_databases(connection, places.clone(), |_, result| {
        result.unwrap();
        found += 1;
        let password = database.password.clone();
        new = Some(Connection::connect(connection.server.clone(), Box::new(move |_, _| Some(Secret::from_str(&password))), &Cancel::default()).unwrap());
        true
    });
    let new = new.unwrap();
    assert!(found == 1 && !connection.is_current() && places.iter().all(|place| new.totals(place.name()).is_none()));
    count_databases(connection, places, |_, _| panic!("the old connection was used"));
    new.disconnect();
}

#[test]
fn copied_row_is_for_a_spreadsheet() {
    let value = |text: &str| Some(document::TableValue::new(text.to_owned(), false));
    let column = |kind: ColumnKind, declared: &str| Column { name: "a".into(), kind, declared: declared.into(), key: false };
    let (text, number) = (column(ColumnKind::Text, "text"), column(ColumnKind::Integer, "int"));
    let row = |columns: &[&Column], values: &[Option<document::TableValue>]| row_text(&columns.iter().map(|column| (*column).clone()).collect::<Vec<_>>(), values);
    assert_eq!(row(&[&text, &text, &text, &text], &[value("a  b"), None, value("dva\nřádky \"x\""), value("\"")]), "a  b\t\t\"dva\nřádky \"\"x\"\"\"\t\"\"\"\"");
    assert_eq!(row(&[&text, &text, &number, &text], &[value("=1+1"), value("-1+1"), value("-5"), value("-5")]), "'=1+1\t'-1+1\t-5\t-5");
    // Nothing is known about columns of some tables of the server.
    assert_eq!(row(&[&column(ColumnKind::Other, "")], &[value("=1+1")]), "'=1+1");
}

#[test]
fn mariadb_without_encryption() {
    let Some(database) = Database::start(false) else { return };
    check(&database);
    let connection = database.connect(Tls::Auto, None).unwrap();
    assert_eq!(connection.encryption, Encryption::None);
    assert!(connection.version.starts_with("MariaDB 1"));
    connection.disconnect();
    assert!(database.connect(Tls::Verify, None).is_err());
    let server = Server { user: "nobody".into(), ..database.server.clone() };
    let asked = std::sync::Arc::new(std::sync::Mutex::new(0));
    let count = std::sync::Arc::clone(&asked);
    let result = Connection::connect(server, Box::new(move |_, _| {
        *count.lock().unwrap() += 1;
        Some(Secret::from_str("wrong"))
    }), &Cancel::default());
    assert!(result.err().unwrap().contains("1045"));
    assert_eq!(*asked.lock().unwrap(), 3);
    // Cancelled while the server was answering.
    let password = database.password.clone();
    let cancel = std::sync::Arc::new(Cancel::default());
    let cancelling = std::sync::Arc::clone(&cancel);
    let result = Connection::connect(database.server.clone(), Box::new(move |_, _| {
        cancelling.cancel();
        Some(Secret::from_str(&password))
    }), &cancel);
    assert_eq!(result.err().unwrap(), crate::remote::conn::CANCELLED);
    assert!(conn::get(&database.server.id).is_none());
}

#[test]
fn mariadb_with_encryption() {
    let Some(database) = Database::start(true) else { return };
    check(&database);
    let authority = database.authority.as_deref();
    for (tls, identity, expected) in
        [(Tls::Auto, None, Encryption::Unverified), (Tls::Off, None, Encryption::None), (Tls::Verify, authority, Encryption::Verified)]
    {
        let connection = database.connect(tls, identity).unwrap();
        assert_eq!(connection.encryption, expected);
        let cipher = connection.browse(|session| rows(session, "SHOW STATUS LIKE 'Ssl_cipher'")).unwrap()[0][1].clone().unwrap_or_default();
        assert_eq!(cipher.is_empty(), tls == Tls::Off);
        // The program for backups can connect the same way.
        connection.job_session().unwrap();
        database.admin().query_drop("CREATE OR REPLACE DATABASE sal_firma").unwrap();
        let options = Options { dest: database.temp.path().join(format!("{tls:?}")), format: Format::Sql, overwrite: false, program: None };
        database.admin().query_drop("CREATE TABLE sal_firma.t (a INT)").unwrap();
        let place = Place::root(&connection.server.id).join("sal_firma");
        let result = backup::run(&connection, &[place], &options, &AtomicBool::new(false), &mut |_| {});
        assert!(result.errors.is_empty() && result.done == 2, "{result:?}");
        // Neither has the program for restoring a problem.
        let backup = Backup::read(&options.dest.join("sal_firma")).unwrap();
        let result = restore::run(&connection, &[Item { backup, target: "sal_zpet".into(), overwrite: false }], None, &AtomicBool::new(false), &mut |_| {});
        assert!(result.errors.is_empty() && result.done == 1, "{result:?}");
        database.admin().query_drop("DROP DATABASE sal_zpet").unwrap();
        connection.disconnect();
    }
    assert!(database.connect(Tls::Verify, None).is_err());
}

#[test]
fn server_from_the_environment() {
    if let Some(database) = Database::given() {
        // A server that is set up badly on purpose is only for the other test.
        if std::env::var_os("SALAMANDER_TEST_AWKWARD").is_none() {
            check(&database);
            login_file(&database);
        }
        awkward(&database);
    }
}

/// Everything that makes backups of others lose letters or end in the middle.
#[test]
fn mariadb_with_awkward_settings() {
    let options = [
        "--character-set-server=latin1",
        "--skip-character-set-client-handshake",
        "--init-connect=SET NAMES cp1250, autocommit = 0",
        "--sql-mode=ANSI,NO_BACKSLASH_ESCAPES,STRICT_ALL_TABLES,PAD_CHAR_TO_FULL_LENGTH,NO_ZERO_DATE",
        "--autocommit=0",
        "--max-allowed-packet=2M",
        "--max-statement-time=2",
        "--default-time-zone=+05:30",
    ];
    if let Some(database) = Database::start_with(false, &options) {
        awkward(&database);
        kills(&database);
    }
    // What people really have in the settings.
    if let Some(database) = Database::start_with(false, &["--character-set-server=cp1250", "--init-connect=SET NAMES utf8"]) {
        awkward(&database);
    }
    // Does not tell capital letters from others.
    if let Some(database) = Database::start_with(false, &["--lower-case-table-names=1"]) {
        capitals(&database);
    }
}

/// Values come through a backup byte by byte, whatever the settings and the encodings are.
fn awkward(database: &Database) {
    const ENCODINGS: [&str; 12] =
        ["latin1", "latin2", "cp1250", "cp852", "keybcs2", "macce", "utf8", "utf8mb4", "ucs2", "utf16", "cp1251", "ascii"];
    let _created = Created::new(database, &["sal_kody"]);
    let mut created = Created::new(database, &[]);
    created.expect("sal_kody_nova");
    let mut admin = database.admin();
    // The server runs `init_connect` only for those who are no administrators.
    let rights = "SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, INDEX, REFERENCES, LOCK TABLES, CREATE VIEW, SHOW VIEW, TRIGGER, \
                  EVENT, CREATE ROUTINE, ALTER ROUTINE, EXECUTE";
    let account = Account::granted(database, &[(rights, "sal_kody"), (rights, "sal_kody_nova")]);
    let connection = account.connect();
    let mut session = connection.writable_session().unwrap();
    let mut run = |statement: &str| session.query_drop(statement).unwrap_or_else(|error| panic!("{error}: {statement}"));
    run("ALTER DATABASE sal_kody CHARACTER SET cp1250");
    run("USE sal_kody");
    let columns: Vec<String> = ENCODINGS.iter().map(|name| format!("c_{name} VARCHAR(60) CHARACTER SET {name}")).collect();
    run(&format!("CREATE TABLE `žluťoučká tabulka` (id INT PRIMARY KEY AUTO_INCREMENT, `sloupec ěšč` INT COMMENT 'řeřicha', {}) COMMENT 'Příliš žluťoučký kůň'", columns.join(", ")));
    let texts = [
        "Příliš žluťoučký kůň úpěl ďábelské ódy".to_owned(),
        "ĚŠČŘŽÝÁÍÉÚŮŤĎŇÓ \\\\ \\' \" ` % _".to_owned(),
        "řádek\\nřádek\\r\\n\\t\\0\\Z;\\n-- Dump completed\\nDELIMITER ;;\\n".to_owned(),
        "končí mezerou  ".to_owned(),
        String::new(),
    ];
    for text in &texts {
        for name in ENCODINGS {
            run(&format!("INSERT IGNORE INTO `žluťoučká tabulka` (c_{name}) VALUES ('{text}')"));
        }
    }
    // UTF-8 in a column that says latin1: what programs with a wrong encoding leave there. It is
    // for the user to repair; the backup must not make it worse.
    run("INSERT INTO `žluťoučká tabulka` (c_latin1, c_utf8mb4, c_utf16) VALUES (x'C59965C599C2A080FF', '😀 a ů', '😀')");
    run("CREATE TABLE hodnoty (id BIGINT UNSIGNED, d DOUBLE, n DECIMAL(65,30), b VARBINARY(300), l LONGBLOB, e ENUM('žába','kůň') CHARACTER SET cp1250, \
         s SET('á','č') CHARACTER SET latin2, t TIMESTAMP NULL, dt DATETIME(6), z DATE, y YEAR, bi BIT(64), j JSON, g BIGINT AS (y + 1) STORED)");
    let all: String = (0..=255u8).map(|byte| format!("{byte:02x}")).collect();
    run(&format!("INSERT INTO hodnoty (id, d, n, b, l, e, s, t, dt, z, y, bi, j) VALUES \
         (18446744073709551614, 1.7976931348623157e308, 12345678901234567890123456789012345.123456789012345678901234567890, x'{all}', x'{all}', 'kůň', 'á,č', \
          '2026-03-29 02:30:00', '2026-12-31 23:59:59.999999', '0000-00-00', 2026, b'1', '{{\"klíč\": \"ů\"}}'), \
         (0, 0.1, -0.1, '', NULL, NULL, '', NULL, NULL, NULL, NULL, NULL, NULL), (1, 0.30000000000000004, 1, x'5c27220a0d001a', REPEAT('x', 700000), 'žába', 'č', \
          '2026-10-25 02:30:00', '0000-00-00 00:00:00', '2026-02-28', 1901, b'0', '[]')"));
    // An encoding with two bytes, whose second byte can be a backslash, and zero as a number.
    run("CREATE TABLE nula (id INT PRIMARY KEY AUTO_INCREMENT, t VARCHAR(20) CHARACTER SET sjis, u TEXT CHARACTER SET gbk)");
    run("SET SESSION sql_mode = 'NO_AUTO_VALUE_ON_ZERO'");
    run("INSERT INTO nula VALUES (0, x'955C8E5C', x'815C'), (5, NULL, 'x')");
    run("SET SESSION sql_mode = ''");
    run("CREATE VIEW pohled AS SELECT id, 'žlutá ěšč' AS `barva ř` FROM nula WHERE CONCAT('ř', id) <> 'ř9'");
    // Made by a program in another encoding, and then the database gets another one.
    let latin2 = b"SET NAMES latin2;\n\
        CREATE PROCEDURE postup(x VARCHAR(20)) COMMENT '\xf8e\xf8icha' SELECT '\xe8e\xb9tina', x;\n\
        CREATE EVENT udalost ON SCHEDULE EVERY 1 DAY STARTS '2030-01-01 02:00:00' DO SELECT '\xe8';\n";
    let client = dump::find_client(None, connection.is_mariadb).unwrap();
    dump::feed(&client, &connection, "sal_kody", Box::new(&latin2[..]), &AtomicBool::new(false), &mut |_| {}).unwrap();
    // MySQL has a binary log, and then usually only an administrator may make triggers.
    let trigger = b"SET NAMES latin2;\nCREATE TRIGGER spoust BEFORE INSERT ON nula FOR EACH ROW SET NEW.t = CONCAT(NEW.t, '\xe8');\n";
    let created_trigger = dump::feed(&client, &connection, "sal_kody", Box::new(&trigger[..]), &AtomicBool::new(false), &mut |_| {});
    let has_trigger = created_trigger.is_ok();
    assert!(has_trigger || created_trigger.unwrap_err().contains("ERROR 1419 "));
    session.query_drop("ALTER DATABASE sal_kody CHARACTER SET latin1").unwrap();
    if connection.is_mariadb {
        session.query_drop("CREATE SEQUENCE poradi START WITH 7 INCREMENT BY 3").unwrap();
        session.query_drop("SELECT NEXTVAL(poradi)").unwrap();
    }
    drop(session);

    // Every value of every table in hexadecimal digits, and what routines are made of.
    let content = |database: &str| {
        let mut session = connection.job_session().unwrap();
        session.query_drop("SET SESSION time_zone = '+00:00'").unwrap();
        let mut content = Vec::new();
        let columns = rows(&mut session, &format!("SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, CHARACTER_SET_NAME, COLUMN_COMMENT FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = '{database}' ORDER BY TABLE_NAME, ORDINAL_POSITION")).unwrap();
        for column in &columns {
            let (table, name) = (column[0].as_deref().unwrap(), column[1].as_deref().unwrap());
            let statement = format!("SELECT HEX(CAST({} AS BINARY)) FROM {}.{}", quote(name), quote(database), quote(table));
            content.push(format!("{column:?} {:?}", rows(&mut session, &statement).unwrap()));
        }
        for (what, name) in [("PROCEDURE", "postup"), ("TRIGGER", "spoust"), ("EVENT", "udalost")] {
            if what == "TRIGGER" && !has_trigger {
                continue;
            }
            let mut row: mysql::Row = session.query_first(format!("SHOW CREATE {what} {}.{name}", quote(database))).unwrap().unwrap();
            // MySQL also tells when a trigger was made.
            content.push(format!("{:?}", (0..row.len().min(6)).map(|index| row.take::<mysql::Value, _>(index)).collect::<Vec<_>>()));
        }
        let encoding: Option<String> = session.query_first(format!("SELECT DEFAULT_COLLATION_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = '{database}'")).unwrap();
        content.push(format!("{encoding:?}"));
        content
    };
    let same = |found: &[String], expected: &[String]| {
        assert_eq!(found.len(), expected.len());
        for (found, expected) in found.iter().zip(expected) {
            assert!(found == expected, "{found:.3000}\n---- instead of ----\n{expected:.3000}");
        }
    };
    let backup = |name: &str, format: Format| {
        let options = Options { dest: database.temp.path().join(name), format, overwrite: false, program: None };
        let place = Place::root(&connection.server.id).join("sal_kody");
        let result = backup::run(&connection, &[place], &options, &AtomicBool::new(false), &mut |_| {});
        (options.dest.join("sal_kody"), result)
    };
    if connection.imposed_encoding().unwrap().is_some() {
        // The program for backups would write other names.
        let (directory, result) = backup("w0", Format::Sql);
        assert!(result.errors.len() == 1 && result.errors[0].error.contains("s diakritikou") && !directory.exists(), "{:?}", result.errors);
        let (directory, result) = backup("w0", Format::Csv);
        assert!(result.errors.is_empty() && directory.join("žluťoučká tabulka.csv").is_file(), "{:?}", result.errors);
        let mut session = connection.writable_session().unwrap();
        session.query_drop("RENAME TABLE sal_kody.`žluťoučká tabulka` TO sal_kody.tabulka").unwrap();
        session.query_drop("ALTER TABLE sal_kody.tabulka CHANGE `sloupec ěšč` sloupec INT COMMENT 'řeřicha'").unwrap();
        session.query_drop("CREATE OR REPLACE VIEW sal_kody.pohled AS SELECT id, 'žlutá ěšč' AS barva FROM sal_kody.nula").unwrap();
    }
    let before = content("sal_kody");
    let backup = |name: &str| backup(name, Format::Sql);
    let restore = |directory: &Path, overwrite: bool| {
        let item = Item { backup: Backup::read(directory).unwrap(), target: "sal_kody_nova".into(), overwrite };
        restore::run(&connection, &[item], None, &AtomicBool::new(false), &mut |_| {})
    };
    let (directory, result) = backup("w1");
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let result = restore(&directory, false);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    same(&content("sal_kody_nova"), &before);
    // Nothing that the server only warns about stays a secret.
    let hodnoty = directory.join("hodnoty.sql");
    let text = fs::read_to_string(&hodnoty).unwrap();
    fs::write(&hodnoty, text.replace("`y` year(4)", "`y` tinyint(4)").replace("`y` year ", "`y` tinyint ")).unwrap();
    let result = restore(&directory, true);
    assert!(result.errors.len() == 1 && result.errors[0].error.contains("změnil") && result.errors[0].error.contains("'y'"), "{:?}", result.errors);
    fs::write(&hodnoty, text).unwrap();
    // Neither the original one nor the encoding of a replaced one is any different.
    same(&content("sal_kody"), &before);
    admin.query_drop("ALTER DATABASE sal_kody_nova CHARACTER SET utf8mb4").unwrap();
    let result = restore(&directory, true);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let mut replaced = content("sal_kody_nova");
    assert!(replaced.pop().unwrap().contains("utf8mb4"));
    same(&replaced, &before[..before.len() - 1]);
    // A failure among the routines does not leave it changed either.
    let events = directory.join("_4_udalosti.sql");
    let text = fs::read(&events).unwrap();
    let position = text.windows(6).position(|part| part == b"EVENT ").unwrap();
    let position = position + text[position..].windows(9).position(|part| part == b"`udalost`").unwrap();
    let begin = text[position + 9..].windows(9).position(|part| part == b"`udalost`").unwrap() + position + 9;
    let broken = [&text[..begin], b"###", &text[begin..]].concat();
    fs::write(&events, broken).unwrap();
    let result = restore(&directory, true);
    assert!(result.errors.len() == 1 && result.errors[0].error.contains("data jsou obnovená"), "{:?}", result.errors);
    assert!(content_encoding(&mut admin, "sal_kody_nova").contains("utf8mb4"));
    admin.query_drop("DROP DATABASE sal_kody_nova").unwrap();

    // What the program for backups cannot write is told, and the rest is there.
    let mut session = connection.writable_session().unwrap();
    session.query_drop("CREATE TABLE sal_kody.ztraty (id INT, w VARCHAR(9) CHARACTER SET cp1250, f FLOAT, g FLOAT(10,2))").unwrap();
    session.query_drop("INSERT INTO sal_kody.ztraty VALUES (1, 'ěšč', 1.5, 1.23), (2, x'81', 0.1, 1234567.25), (3, NULL, 16777215, NULL)").unwrap();
    let (directory, result) = backup("w2");
    let errors: Vec<&str> = result.errors.iter().map(|error| error.error.as_str()).collect();
    assert!(errors.len() == 2 && errors[0].contains("cp1250 nemají význam, je 1.") && errors[1].contains("„f“") && errors[1].contains("je 1."), "{errors:?}");
    assert!(directory.join("ztraty.sql").is_file());
    session.query_drop("DROP TABLE sal_kody.ztraty").unwrap();

    // A row that the server would not take back is known before anything begins.
    let limit: u64 = session.query_first("SELECT @@max_allowed_packet").unwrap().unwrap();
    // Settings of a server change only when it is there for this.
    if limit <= 4 << 20 && (database.process.is_some() || std::env::var_os("SALAMANDER_TEST_AWKWARD").is_some()) {
        session.query_drop(format!("INSERT INTO sal_kody.hodnoty (id, l) VALUES (9, REPEAT('x', {}))", limit * 3 / 4)).unwrap();
        let (directory, result) = backup("w3");
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let result = restore(&directory, false);
        assert!(result.errors.len() == 1 && result.errors[0].error.contains(&format!("max_allowed_packet = {}", limit * 2)), "{:?}", result.errors);
        assert!(restore::existing(&connection, &["sal_kody_nova".into()]).unwrap().is_empty());
        admin.query_drop(format!("SET GLOBAL max_allowed_packet = {}", limit * 2)).unwrap();
        let connection = account.connect();
        let item = Item { backup: Backup::read(&directory).unwrap(), target: "sal_kody_nova".into(), overwrite: false };
        let result = restore::run(&connection, &[item], None, &AtomicBool::new(false), &mut |_| {});
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        connection.disconnect();
        same(&content("sal_kody_nova"), &content("sal_kody"));
        admin.query_drop(format!("SET GLOBAL max_allowed_packet = {limit}")).unwrap();
    }
    connection.disconnect();
}

fn content_encoding(session: &mut mysql::Conn, database: &str) -> String {
    let statement = format!("SELECT DEFAULT_COLLATION_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = '{database}'");
    session.query_first(statement).unwrap().unwrap()
}

/// The connection ends in the middle of restoring. Only for a server of our own.
fn kills(database: &Database) {
    let _created = Created::new(database, &["sal_kody"]);
    let mut admin = database.admin();
    admin.query_drop("SET SESSION max_statement_time = 0").unwrap();
    admin.query_drop("CREATE TABLE sal_kody.velka (a VARCHAR(200))").unwrap();
    admin.query_drop("INSERT INTO sal_kody.velka SELECT REPEAT('ž', 90) FROM information_schema.COLUMNS").unwrap();
    for _ in 0..6 {
        admin.query_drop("INSERT INTO sal_kody.velka SELECT * FROM sal_kody.velka").unwrap();
    }
    let connection = database.connect(Tls::Auto, None).unwrap();
    let options = Options { dest: database.temp.path().join("k"), format: Format::Sql, overwrite: false, program: None };
    let result = backup::run(&connection, &[Place::root(&connection.server.id).join("sal_kody")], &options, &AtomicBool::new(false), &mut |_| {});
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let backup = Backup::read(&options.dest.join("sal_kody")).unwrap();
    let mut killed = false;
    let result = restore::run(&connection, &[Item { backup, target: "sal_kody_nova".into(), overwrite: false }], None, &AtomicBool::new(false), &mut |_| {
        if !killed {
            let clients: Vec<u64> = admin.query("SELECT ID FROM information_schema.PROCESSLIST WHERE DB = 'sal_kody_nova'").unwrap();
            for client in clients {
                killed |= admin.query_drop(format!("KILL {client}")).is_ok();
            }
        }
    });
    assert!(killed && result.done == 0 && result.errors.len() == 1 && result.errors[0].error.contains("odstranil"), "{killed} {result:?}");
    assert!(restore::existing(&connection, &["sal_kody_nova".into()]).unwrap().is_empty());
    connection.disconnect();
}

/// The backup is from a server that knows capital letters.
fn capitals(database: &Database) {
    let _created = Created::new(database, &["sal_kody"]);
    database.admin().query_drop("CREATE TABLE sal_kody.tabulka (a INT)").unwrap();
    database.admin().query_drop("CREATE VIEW sal_kody.prvni AS SELECT 1 AS a").unwrap();
    database.admin().query_drop("CREATE VIEW sal_kody.druhy AS SELECT 2 AS a").unwrap();
    let connection = database.connect(Tls::Auto, None).unwrap();
    assert_eq!(restore::existing(&connection, &["SAL_Kody".into(), "jina".into()]).unwrap(), ["SAL_Kody"]);
    let options = Options { dest: database.temp.path().join("c"), format: Format::Sql, overwrite: false, program: None };
    let result = backup::run(&connection, &[Place::root(&connection.server.id).join("sal_kody")], &options, &AtomicBool::new(false), &mut |_| {});
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let directory = options.dest.join("sal_kody");
    let refused = || {
        let item = Item { backup: Backup::read(&directory).unwrap(), target: "sal_kody_nova".into(), overwrite: false };
        let result = restore::run(&connection, &[item], None, &AtomicBool::new(false), &mut |_| {});
        assert!(result.errors.len() == 1 && result.errors[0].error.contains("velikostí písmen"), "{result:?}");
        assert!(restore::existing(&connection, &["sal_kody_nova".into()]).unwrap().is_empty());
    };
    // Two views, and a view with a table.
    let views = directory.join("_2_pohledy.sql");
    let text = fs::read_to_string(&views).unwrap();
    for other in ["Prvni", "TABULKA"] {
        fs::write(&views, text.replace("`druhy`", &format!("`{other}`"))).unwrap();
        refused();
    }
    fs::write(&views, text).unwrap();
    let text = fs::read_to_string(directory.join("tabulka.sql")).unwrap();
    fs::write(directory.join("TABULKA%2.sql"), text.replace("`tabulka`", "`Tabulka`")).unwrap();
    let list = fs::read_to_string(directory.join("_0_databaze.sql")).unwrap();
    let list = list.replace("--   tabulka.sql\n", "--   tabulka.sql\n--   TABULKA%2.sql\n").replace("souborů: 3", "souborů: 4");
    fs::write(directory.join("_0_databaze.sql"), list).unwrap();
    refused();
    connection.disconnect();
}

/// The program of MySQL must not go to a server from the user's login file instead of ours.
fn login_file(database: &Database) {
    let connection = database.connect(Tls::Auto, None).unwrap();
    let program = dump::find(None, connection.is_mariadb).unwrap().path;
    connection.disconnect();
    let editor = program.with_file_name("mysql_config_editor");
    let Some(other) = editor.is_file().then(|| Database::start(false)).flatten() else { return };
    // The same account and the same table with something else.
    let quoted = |text: &str| text.replace('\\', "\\\\").replace('\'', "''");
    let (user, password) = (quoted(&database.server.user), quoted(&database.password));
    let mut admin = other.admin();
    admin.query_drop(format!("CREATE OR REPLACE USER '{user}'@'%' IDENTIFIED BY '{password}'")).unwrap();
    admin.query_drop(format!("GRANT ALL ON *.* TO '{user}'@'%'")).unwrap();
    let server = Database::server(other.server.port, &database.server.user);
    let wrong = Database { process: None, server, password: database.password.clone(), authority: None, temp: tempfile::tempdir().unwrap() };
    let _created = [database, &wrong].map(|server| Created::new(server, &["sal_firma"]));
    for (server, value) in [(database, "right"), (&wrong, "wrong")] {
        let mut admin = server.admin();
        admin.query_drop("CREATE TABLE sal_firma.t (a CHAR(5))").unwrap();
        admin.query_drop(format!("INSERT INTO sal_firma.t VALUES ('{value}')")).unwrap();
    }
    let file = other.temp.path().join("login.cnf");
    let mut command = Command::new(editor);
    command.args(["set", "--login-path=client", "--host=127.0.0.1"]).arg(format!("--port={}", other.server.port));
    assert!(quiet(command.env("MYSQL_TEST_LOGIN_FILE", &file)) && file.is_file());
    // Another process, because its environment is different.
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "sql::tests::dump_with_a_login_file"]).env("SALAMANDER_TEST_LOGIN", "1").env("MYSQL_TEST_LOGIN_FILE", &file);
    let output = command.output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
}

/// Only as a part of the test above.
#[test]
fn dump_with_a_login_file() {
    let Some(database) = std::env::var_os("SALAMANDER_TEST_LOGIN").and_then(|_| Database::given()) else { return };
    let connection = database.connect(Tls::Auto, None).unwrap();
    let options = Options { dest: database.temp.path().join("login"), format: Format::Sql, overwrite: false, program: None };
    let place = Place::root(&connection.server.id).join("sal_firma");
    let result = backup::run(&connection, &[place], &options, &AtomicBool::new(false), &mut |_| {});
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let table = fs::read_to_string(options.dest.join("sal_firma/t.sql")).unwrap();
    assert!(table.contains("right") && !table.contains("wrong"), "{table}");
}

#[test]
fn paths_of_databases_and_tables() {
    let place = Place::root("ab12").join("fir%ma/x").join("..");
    assert_eq!(place.path(), Path::new("mysql://ab12/fir%25ma%2Fx/%2E%2E"));
    assert_eq!(Place::parse(&place.path()), Some(place.clone()));
    assert_eq!((place.name(), place.title().as_str()), ("..", "fir%ma/x..."));
    assert_eq!(place.parent().unwrap().parent().unwrap(), Place::root("ab12"));
    assert_eq!(Place::root("ab12").parent(), None);
    assert_eq!(Place::root("ab12").path(), Path::new("mysql://ab12/"));
    let parse = |path: &str| Place::parse(Path::new(path));
    assert_eq!(parse("mysql://ab12"), Some(Place::root("ab12")));
    assert_eq!(parse("mysql://ab12/a/b/../"), Some(Place::root("ab12").join("a")));
    assert_eq!(parse("mysql://ab12/100%"), Some(Place::root("ab12").join("100%")));
    assert_eq!(parse("mysql://ab12/a/b/c"), None);
    assert_eq!(parse("mysql:///a"), None);
    assert_eq!(parse("sftp://ab12/a"), None);
    assert!(!place.path().is_absolute());
}

#[test]
fn shown_address_leads_back_to_the_server() {
    let users = ["a%2Fb", "a/b", "a\\b", "a%b", "me", ""];
    let servers: Vec<Server> = users.iter().map(|user| Server { id: format!("id {user}"), ..Database::server(3307, user) }).collect();
    let servers: Vec<&Server> = servers.iter().collect();
    for server in &servers {
        let shown = format!("{SCHEME}{}/firma", encode(&server.label()));
        let place = Place::parse(Path::new(&shown)).unwrap();
        assert_eq!(place.database.as_deref(), Some("firma"), "{shown}");
        assert_eq!(find(&servers, &place.id).unwrap().id, server.id, "{shown}");
    }
    // As a user would type it.
    assert_eq!(find(&servers, "a%b@127.0.0.1:3307").unwrap().user, "a%b");
    assert_eq!(find(&servers, "127.0.0.1:3307").unwrap().user, "");
    assert!(find(&servers, "you@127.0.0.1:3307").is_none());
}

#[test]
fn texts_in_statements() {
    assert_eq!(quote("a`b"), "`a``b`");
    assert_eq!(literal("a'"), "CONVERT(x'6127' USING utf8mb4)");
}
