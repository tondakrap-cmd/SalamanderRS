//! Servers with SFTP against a small SSH server that passes the work to `sftp-server` of OpenSSH.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use russh::keys::PrivateKey;
use russh::server::{self, Auth, Msg};
use russh::{Channel, ChannelId, MethodKind, MethodSet};

use super::servers::{Answer, AuthMethod, Prompts, Question, Server};
use super::http::Curl;
use super::tests::Reversed;
use super::*;
use crate::attrs::{AttrChange, ModeChange};
use crate::archive::JobResult;
use crate::ops::ConflictAction;

type Outcome<T> = std::result::Result<T, russh::Error>;

#[derive(Default)]
struct Rules {
    password: String,
    /// Asked for after the password or the key.
    code: String,
    key: Option<String>,
    methods: Vec<MethodKind>,
}

struct Ssh {
    port: u16,
    rules: Mutex<Rules>,
    host_key: Mutex<PrivateKey>,
    connections: AtomicUsize,
    /// Closes connections made so far.
    generation: AtomicUsize,
    /// The SFTP server does not answer, although the connection works.
    stalled: AtomicBool,
}

struct Connection {
    ssh: Arc<Ssh>,
    inputs: HashMap<ChannelId, mpsc::Sender<Vec<u8>>>,
    /// The first factor was right.
    partial: bool,
}

fn new_key() -> PrivateKey {
    let mut seed = [0; 32];
    getrandom::fill(&mut seed).unwrap();
    PrivateKey::new(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed).into(), "").unwrap()
}

impl Connection {
    fn first_factor(&mut self, right: bool) -> Auth {
        if !right {
            return Auth::reject();
        }
        if self.ssh.rules.lock().unwrap().code.is_empty() {
            return Auth::Accept;
        }
        self.partial = true;
        Auth::Reject { proceed_with_methods: Some(MethodSet::from(&[MethodKind::KeyboardInteractive][..])), partial_success: true }
    }
}

impl server::Handler for Connection {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Outcome<Auth> {
        let right = user == "tonda" && password == self.ssh.rules.lock().unwrap().password;
        Ok(self.first_factor(right))
    }

    async fn auth_publickey(&mut self, _: &str, key: server::VerifiedPublicKey<'_>) -> Outcome<Auth> {
        let right = self.ssh.rules.lock().unwrap().key.as_ref() == Some(&key.public_key.to_openssh().unwrap());
        Ok(self.first_factor(right))
    }

    async fn auth_keyboard_interactive<'a>(&'a mut self, _: &str, _: &str, response: Option<server::Response<'a>>) -> Outcome<Auth> {
        let (password, code) = {
            let rules = self.ssh.rules.lock().unwrap();
            (rules.password.clone(), rules.code.clone())
        };
        let Some(response) = response else {
            let prompt = if self.partial { ("Verification code: ", true) } else { ("Password: ", false) };
            return Ok(Auth::Partial { name: "".into(), instructions: "".into(), prompts: vec![(prompt.0.into(), prompt.1)].into() });
        };
        let given: Vec<Vec<u8>> = response.map(|part| part.to_vec()).collect();
        let right = if self.partial { code } else { password };
        Ok(if given == [right.into_bytes()] { Auth::Accept } else { Auth::reject() })
    }

    async fn channel_open_session(&mut self, _: Channel<Msg>, reply: server::ChannelOpenHandle, _: &mut server::Session) -> Outcome<()> {
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(&mut self, channel: ChannelId, name: &str, session: &mut server::Session) -> Outcome<()> {
        assert_eq!(name, "sftp");
        let program = crate::remote::sftp::tests::sftp_server().unwrap();
        let mut child = Command::new(program).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let (mut stdin, mut stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let (sender, receiver) = mpsc::channel::<Vec<u8>>();
        self.inputs.insert(channel, sender);
        std::thread::spawn(move || receiver.iter().take_while(|data| stdin.write_all(data).is_ok()).count());
        let ssh = Arc::clone(&self.ssh);
        let (handle, runtime) = (session.handle(), tokio::runtime::Handle::current());
        std::thread::spawn(move || {
            let mut buffer = vec![0; 32 * 1024];
            while let Ok(length @ 1..) = stdout.read(&mut buffer) {
                while ssh.stalled.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                if runtime.block_on(handle.data(channel, buffer[..length].to_vec())).is_err() {
                    break;
                }
            }
            let _ = child.wait();
        });
        session.channel_success(channel)
    }

    async fn data(&mut self, channel: ChannelId, data: &[u8], _: &mut server::Session) -> Outcome<()> {
        // Some may still come after the channel was closed.
        if let Some(input) = self.inputs.get(&channel) {
            let _ = input.send(data.to_vec());
        }
        Ok(())
    }

    async fn channel_close(&mut self, channel: ChannelId, _: &mut server::Session) -> Outcome<()> {
        self.inputs.remove(&channel);
        Ok(())
    }
}

impl Ssh {
    /// `None` without `sftp-server`.
    fn start() -> Option<Arc<Ssh>> {
        crate::remote::sftp::tests::sftp_server().or_else(|| {
            eprintln!("sftp-server not found, skipping");
            None
        })?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let ssh = Arc::new(Ssh {
            port: listener.local_addr().unwrap().port(),
            rules: Mutex::new(Rules {
                password: "tajné".into(),
                methods: vec![MethodKind::Password, MethodKind::PublicKey, MethodKind::KeyboardInteractive],
                ..Rules::default()
            }),
            host_key: new_key().into(),
            connections: AtomicUsize::new(0),
            generation: AtomicUsize::new(0),
            stalled: AtomicBool::new(false),
        });
        let served = Arc::clone(&ssh);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                while let Ok((stream, _)) = listener.accept().await {
                    served.connections.fetch_add(1, Ordering::Relaxed);
                    let mut config = server::Config::default();
                    config.keys = vec![served.host_key.lock().unwrap().clone()];
                    config.methods = MethodSet::from(&served.rules.lock().unwrap().methods[..]);
                    config.auth_rejection_time = Duration::from_millis(10);
                    config.auth_rejection_time_initial = Some(Duration::ZERO);
                    let connection = Connection { ssh: Arc::clone(&served), inputs: HashMap::new(), partial: false };
                    let served = Arc::clone(&served);
                    tokio::spawn(async move {
                        let generation = served.generation.load(Ordering::Relaxed);
                        let Ok(session) = server::run_stream(Arc::new(config), stream, connection).await else { return };
                        let handle = session.handle();
                        tokio::spawn(async move {
                            while served.generation.load(Ordering::Relaxed) == generation {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            let _ = handle.disconnect(russh::Disconnect::ByApplication, String::new(), String::new()).await;
                        });
                        let _ = session.await;
                    });
                }
            });
        });
        Some(ssh)
    }

    fn drop_connections(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(100));
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    fn server(&self, name: &str) -> Server {
        Server { name: name.into(), host: "127.0.0.1".into(), port: self.port, user: "tonda".into(), ..Server::new() }
    }
}

/// Answers as told and remembers the questions.
#[derive(Default)]
pub(super) struct Script {
    answers: Mutex<VecDeque<Option<Answer>>>,
    questions: Mutex<Vec<Question>>,
}

impl Prompts for Script {
    fn ask(&self, _: &str, question: &Question) -> Option<Answer> {
        self.questions.lock().unwrap().push(question.clone());
        self.answers.lock().unwrap().pop_front().unwrap_or_else(|| panic!("{question:?}"))
    }
}

impl Script {
    pub(super) fn expect(&self, answers: &[Option<(&str, bool)>]) {
        assert!(self.answers.lock().unwrap().is_empty());
        self.answers.lock().unwrap().extend(answers.iter().map(|answer| answer.map(|(text, save)| Answer { text: text.into(), save })));
    }

    pub(super) fn asked(&self) -> Vec<Question> {
        assert!(self.answers.lock().unwrap().is_empty());
        std::mem::take(&mut self.questions.lock().unwrap())
    }
}

pub(super) const YES: Option<(&str, bool)> = Some(("", false));

struct World {
    ssh: Arc<Ssh>,
    script: Arc<Script>,
    temp: tempfile::TempDir,
    drives: Arc<Drives>,
}

pub(super) fn drives(directory: &Path, script: &Arc<Script>) -> Arc<Drives> {
    Drives::load(directory.join("accounts"), Arc::new(Curl), Arc::new(Reversed), Endpoints::default(), Arc::clone(script) as Arc<dyn Prompts>)
}

impl World {
    fn new() -> Option<World> {
        let (ssh, script, temp) = (Ssh::start()?, Arc::new(Script::default()), tempfile::tempdir().unwrap());
        let drives = drives(&temp.path().join("config"), &script);
        Some(World { ssh, script, temp, drives })
    }

    /// With the server "Domov" already connected.
    fn connected() -> Option<World> {
        let world = World::new()?;
        world.drives.servers.put(world.ssh.server("Domov")).unwrap();
        world.script.expect(&[YES, Some(("tajné", false))]);
        world.service().list("/", &NO).unwrap();
        world.script.asked();
        fs::create_dir(world.root()).unwrap();
        fs::create_dir(world.local()).unwrap();
        Some(world)
    }

    /// Where the server has files of the test.
    fn root(&self) -> PathBuf {
        self.temp.path().canonicalize().unwrap().join("server")
    }

    fn local(&self) -> PathBuf {
        self.temp.path().join("local")
    }

    fn remote(&self, path: &str) -> PathBuf {
        PathBuf::from(format!("sftp://Domov{}/{path}", self.root().display()))
    }

    fn service(&self) -> Arc<dyn Service> {
        self.drives.service(Kind::Sftp, "Domov").unwrap()
    }

    fn id(&self) -> String {
        self.drives.servers.all()[0].0.id.clone()
    }

    fn run(&self, moving: bool, sources: &[PathBuf], target: &Path) -> JobResult {
        transfer::run(&self.drives, moving, sources, target, &NO, &mut Overwrite)
    }
}

pub(super) static NO: AtomicBool = AtomicBool::new(false);

pub(super) struct Overwrite;

impl transfer::Listener for Overwrite {
    fn progress(&mut self, _: &str, _: u64, _: u64) {}
    fn conflict(&mut self, _: &str, _: &str) -> ConflictAction {
        ConflictAction::Overwrite
    }
}

pub(super) fn errors(result: &JobResult) -> Vec<String> {
    result.errors.iter().map(|error| error.error.clone()).collect()
}

pub(super) fn password(again: bool, save: bool) -> Question {
    Question::Password { again, save }
}

#[test]
fn signs_in_with_a_password_and_remembers_it() {
    let Some(world) = World::new() else { return };
    let server = Server { save_password: true, initial_dir: "/usr/../usr".into(), ..world.ssh.server("Domov") };
    let servers = &world.drives.servers;
    servers.put(server.clone()).unwrap();

    // A key that the user does not trust is not remembered.
    world.script.expect(&[None]);
    assert_eq!(servers.enter(&server.id), Err(Error::Cancelled));
    let fingerprint = world.ssh.host_key.lock().unwrap().public_key().fingerprint(russh::keys::HashAlg::Sha256).to_string();
    assert_eq!(world.script.asked(), [Question::HostKey { algorithm: "ssh-ed25519".into(), fingerprint }]);

    world.script.expect(&[YES, Some(("špatné", true)), Some(("tajné", true))]);
    assert_eq!(servers.enter(&server.id).unwrap(), "sftp://Domov/usr");
    assert_eq!(world.script.asked()[1..], [password(false, true), password(true, true)]);
    assert_eq!(servers.all(), [(server.clone(), true, true)]);
    let stored = fs::read_to_string(world.temp.path().join("config/server-passwords")).unwrap();
    assert!(!stored.contains("tajné") && !stored.contains(&hex("tajné".as_bytes())));

    // The next run of the application asks for nothing.
    let later = drives(&world.temp.path().join("config"), &world.script);
    assert_eq!(later.servers.enter(&server.id).unwrap(), "sftp://Domov/usr");
    // Until the stored password stops working.
    world.ssh.rules.lock().unwrap().password = "nové".into();
    later.servers.disconnect(&server.id);
    world.script.expect(&[Some(("nové", true))]);
    later.servers.enter(&server.id).unwrap();
    assert_eq!(world.script.asked(), [password(true, true)]);
    later.servers.disconnect(&server.id);
    later.servers.enter(&server.id).unwrap();

    // It does not go to another computer, and is not kept against the will of the user.
    let elsewhere = Server { host: "localhost".into(), ..server.clone() };
    later.servers.put(elsewhere).unwrap();
    assert!(!later.servers.all()[0].1);
    world.script.expect(&[None]);
    assert_eq!(later.servers.enter(&server.id), Err(Error::Cancelled));
    world.script.asked();
    later.servers.remove(&server.id).unwrap();
    assert!(later.servers.all().is_empty());
    assert!(later.service(Kind::Sftp, "Domov").is_err());
}

#[test]
fn refuses_wrong_passwords_and_a_changed_key() {
    let Some(world) = World::new() else { return };
    let server = world.ssh.server("Domov");
    let servers = &world.drives.servers;
    servers.put(server.clone()).unwrap();
    world.script.expect(&[YES, Some(("a", true)), Some(("b", true)), Some(("c", true))]);
    assert!(servers.enter(&server.id).unwrap_err().to_string().contains("heslo odmítl"));
    world.script.asked();
    assert!(!servers.all()[0].1);

    *world.ssh.host_key.lock().unwrap() = new_key();
    let refused = servers.enter(&server.id).unwrap_err().to_string();
    assert!(refused.contains("ZMĚNIL"), "{refused}");
    assert_eq!(world.script.asked(), []);
    servers.forget_key(&server.id).unwrap();
    world.script.expect(&[YES, Some(("tajné", false))]);
    servers.enter(&server.id).unwrap();
    assert!(!servers.all()[0].1);
}

#[test]
fn signs_in_with_a_key_and_a_code() {
    let Some(world) = World::new() else { return };
    let key = new_key();
    let file = world.temp.path().join("id_ed25519");
    fs::write(&file, key.to_openssh(Default::default()).unwrap().as_bytes()).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let encrypt = Command::new("ssh-keygen").args(["-q", "-p", "-P", "", "-N", "fráze", "-f"]).arg(&file).status();
    let encrypted = encrypt.is_ok_and(|status| status.success());
    world.ssh.rules.lock().unwrap().key = Some(russh::keys::PublicKey::from(key.public_key().key_data().clone()).to_openssh().unwrap());
    let server = Server { auth: AuthMethod::Key, identity: Some(file.clone()), ..world.ssh.server("Domov") };
    let servers = &world.drives.servers;
    servers.put(server.clone()).unwrap();
    let passphrase = |again| Question::Passphrase { file: file.to_string_lossy().into_owned(), again };
    if encrypted {
        world.script.expect(&[YES, Some(("jiná", false)), Some(("fráze", false))]);
        servers.enter(&server.id).unwrap();
        assert_eq!(world.script.asked()[1..], [passphrase(false), passphrase(true)]);
    } else {
        world.script.expect(&[YES]);
        servers.enter(&server.id).unwrap();
        world.script.asked();
    }
    // A lost connection is made again without questions.
    world.ssh.drop_connections();
    servers.enter(&server.id).unwrap();

    // With a second factor, which cannot be remembered.
    world.ssh.rules.lock().unwrap().code = "123456".into();
    servers.disconnect(&server.id);
    let first: &[Option<(&str, bool)>] = if encrypted { &[Some(("fráze", false))] } else { &[] };
    world.script.expect(first);
    world.script.answers.lock().unwrap().push_back(Some(Answer { text: "123456".into(), save: false }));
    servers.enter(&server.id).unwrap();
    assert_eq!(world.script.asked().last(), Some(&Question::Challenge { text: "Verification code:".into(), echo: true }));

    // A key the server does not know; the password helps only when it is allowed.
    world.ssh.rules.lock().unwrap().code.clear();
    world.ssh.rules.lock().unwrap().key = None;
    servers.disconnect(&server.id);
    world.script.expect(first);
    assert!(servers.enter(&server.id).unwrap_err().to_string().contains("klíč odmítl"));
    let both = Server { auth: AuthMethod::Auto, identity: Some("/missing".into()), ..server.clone() };
    servers.put(both).unwrap();
    // The only way of this server is a question that looks like a password.
    world.ssh.rules.lock().unwrap().methods = vec![MethodKind::KeyboardInteractive];
    world.script.asked();
    world.script.expect(&[Some(("tajné", false))]);
    servers.enter(&server.id).unwrap();
    assert_eq!(world.script.asked(), [password(false, false)]);
}

#[test]
fn checks_servers_and_reports_failures() {
    let Some(world) = World::new() else { return };
    let servers = &world.drives.servers;
    let good = world.ssh.server("Domov");
    servers.put(good.clone()).unwrap();
    for bad in [
        world.ssh.server("domov"),
        world.ssh.server("a/b"),
        Server { host: String::new(), ..world.ssh.server("x") },
        Server { user: String::new(), ..world.ssh.server("x") },
        Server { host: "a/b".into(), ..world.ssh.server("") },
        Server { auth: AuthMethod::Key, ..world.ssh.server("x") },
    ] {
        assert!(servers.put(bad.clone()).is_err(), "{bad:?}");
    }
    let unnamed = world.ssh.server("");
    servers.put(unnamed.clone()).unwrap();
    assert_eq!(servers.all()[1].0.display_name(), format!("tonda@127.0.0.1:{}", world.ssh.port));
    // Nobody listens there.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    servers.put(Server { port, ..good.clone() }).unwrap();
    assert!(servers.enter(&good.id).unwrap_err().to_string().contains("nelze připojit"));
    let cancelled = world.drives.service(Kind::Sftp, "Domov").unwrap().list("/", &AtomicBool::new(true));
    assert_eq!(cancelled.unwrap_err(), Error::Cancelled);
}

#[test]
fn works_with_files_of_the_server() {
    let Some(world) = World::connected() else { return };
    let (service, root) = (world.service(), world.root());
    let at = |name: &str| root.join(name).to_str().unwrap().to_owned();
    service.create_directory(&at("dir"), None, &NO).unwrap();
    assert!(service.create_directory(&at("dir"), None, &NO).unwrap_err().to_string().contains("již existuje"));
    fs::write(root.join("dir/žluťoučký.txt"), "kůň").unwrap();
    fs::write(root.join("a.txt"), "alpha").unwrap();
    fs::set_permissions(root.join("a.txt"), fs::Permissions::from_mode(0o640)).unwrap();
    symlink("dir", root.join("to-dir")).unwrap();
    symlink("a.txt", root.join("to-file")).unwrap();
    symlink("missing", root.join("broken")).unwrap();
    let items = service.list(&at(""), &NO).unwrap();
    let seen: Vec<_> = items.iter().map(|item| (item.name.as_str(), item.kind, item.size, item.link.as_deref())).collect();
    assert_eq!(seen, [
        ("a.txt", ItemKind::File, 5, None),
        ("broken", ItemKind::Special, 0, Some("missing")),
        ("dir", ItemKind::Directory, 0, None),
        ("to-dir", ItemKind::DirectoryLink, 0, Some("dir")),
        ("to-file", ItemKind::File, 5, Some("a.txt")),
    ]);
    assert_eq!(items[0].mode, Some(0o100640));
    assert_eq!(service.list(&at("to-dir"), &NO).unwrap()[0].name, "žluťoučký.txt");
    assert_eq!(service.stat(&at("missing"), &NO).unwrap().map(|item| item.name), None);
    assert_eq!(service.stat("/", &NO).unwrap().unwrap().kind, ItemKind::Directory);
    assert!(service.space(&at(""), &NO).unwrap().is_some_and(|(free, total)| free <= total && total > 0));

    // Neither rename nor upload replaces anything on its own.
    assert!(service.rename(&at("a.txt"), &at("dir"), &NO).is_err());
    assert!(service.rename(&at("a.txt"), &at("broken"), &NO).is_err());
    let source = world.local().join("source");
    fs::write(&source, "new").unwrap();
    let mut control = Control { cancel: &NO, expected: "", progress: &mut |_| {} };
    assert!(service.upload(&source, &at("a.txt"), false, None, &mut control).is_err());
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "alpha");
    // Replacing goes through a link and keeps the permissions.
    service.upload(&source, &at("to-file"), true, None, &mut control).unwrap();
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "new");
    assert_eq!(fs::metadata(root.join("a.txt")).unwrap().permissions().mode() & 0o777, 0o640);
    assert!(root.join("to-file").is_symlink());
    assert!(service.upload(&source, &at("dir"), true, None, &mut control).is_err());
    let stopped = AtomicBool::new(true);
    let mut control = Control { cancel: &stopped, expected: "", progress: &mut |_| {} };
    assert_eq!(service.upload(&source, &at("a.txt"), true, None, &mut control), Err(Error::Cancelled));
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "new");

    // A link is deleted without what it leads to; nothing hidden stays behind.
    for name in ["to-dir", "to-file", "broken"] {
        service.delete(&at(name), None, &NO).unwrap();
    }
    let version = service.version(&at("a.txt"), &NO).unwrap();
    fs::write(root.join("a.txt"), "changed").unwrap();
    assert!(service.delete(&at("a.txt"), Some(&version), &NO).unwrap_err().to_string().contains("změnil"));
    let version = service.version(&at("dir"), &NO).unwrap();
    assert!(service.delete(&at("dir"), Some(&version), &NO).is_err());
    assert!(root.join("dir/žluťoučký.txt").exists());
    service.delete(&at("dir"), None, &NO).unwrap();
    let left: Vec<_> = fs::read_dir(&root).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(left, ["a.txt"]);
}

#[test]
fn transfers_trees_both_ways() {
    let Some(world) = World::connected() else { return };
    let (root, local) = (world.root(), world.local());
    let data: Vec<u8> = (0..3_000_017u32).map(|index| (index * 7 % 251) as u8).collect();
    fs::create_dir_all(local.join("tree/sub")).unwrap();
    fs::write(local.join("tree/big"), &data).unwrap();
    fs::write(local.join("tree/sub/empty"), "").unwrap();
    let time = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    fs::File::options().write(true).open(local.join("tree/big")).unwrap().set_modified(time).unwrap();

    let result = world.run(false, &[local.join("tree")], &world.remote(""));
    assert_eq!((errors(&result), result.cancelled), (vec![], false));
    assert!(fs::read(root.join("tree/big")).unwrap() == data);
    assert_eq!(fs::metadata(root.join("tree/big")).unwrap().modified().unwrap(), time);
    assert!(root.join("tree/sub/empty").exists());

    fs::create_dir(local.join("back")).unwrap();
    symlink("..", root.join("tree/loop")).unwrap();
    let result = world.run(true, &[world.remote("tree")], &local.join("back"));
    assert_eq!(errors(&result), ["odkaz na složku nejde kopírovat"]);
    assert!(fs::read(local.join("back/tree/big")).unwrap() == data);
    assert_eq!(fs::metadata(local.join("back/tree/big")).unwrap().modified().unwrap(), time);
    // What was not moved stays with its directory.
    assert!(root.join("tree/loop").is_symlink() && !root.join("tree/big").exists());

    // Inside the server a move is only a rename.
    fs::create_dir(root.join("other")).unwrap();
    assert_eq!(errors(&world.run(true, &[world.remote("tree")], &world.remote("other"))), Vec::<String>::new());
    assert!(root.join("other/tree/loop").is_symlink());
    assert!(!errors(&world.run(true, &[world.remote("other")], &world.remote("other/tree"))).is_empty());

    let deleted = transfer::delete(&world.drives, &[world.remote("other")], &NO, &mut Overwrite);
    assert_eq!((deleted.done, errors(&deleted)), (1, vec![]));
    assert!(!root.join("other").exists() && root.exists());
}

#[test]
fn never_loses_a_file_moved_onto_itself() {
    let Some(world) = World::connected() else { return };
    let root = world.root();
    fs::create_dir(root.join("dir")).unwrap();
    fs::write(root.join("dir/a.txt"), "alpha").unwrap();
    symlink("dir", root.join("alias")).unwrap();
    for (source, target) in [("dir/a.txt", "alias"), ("alias/a.txt", "dir")] {
        assert_eq!(errors(&world.run(true, &[world.remote(source)], &world.remote(target))), ["zdroj a cíl jsou stejné"]);
    }
    assert!(!errors(&world.run(true, &[world.remote("dir")], &world.remote("alias"))).is_empty());
    // The target is a link to the source, or the other way round.
    fs::create_dir(root.join("links")).unwrap();
    symlink("../dir/a.txt", root.join("links/a.txt")).unwrap();
    for (source, target) in [("dir/a.txt", "links"), ("links/a.txt", "dir")] {
        assert_eq!(errors(&world.run(true, &[world.remote(source)], &world.remote(target))), ["zdroj a cíl jsou stejné"]);
        assert_eq!(fs::read_to_string(root.join("dir/a.txt")).unwrap(), "alpha");
    }
    // The same computer under another name.
    world.drives.servers.put(Server { host: "localhost".into(), ..world.ssh.server("Jinak") }).unwrap();
    world.script.expect(&[YES, Some(("tajné", false))]);
    let other = PathBuf::from(format!("sftp://Jinak{}/dir", root.display()));
    let refused = errors(&world.run(true, &[world.remote("dir/a.txt")], &other));
    assert!(refused[0].contains("do stejného úložiště"), "{refused:?}");
    assert_eq!(fs::read_to_string(root.join("dir/a.txt")).unwrap(), "alpha");
}

#[test]
fn connects_again_and_browses_during_a_transfer() {
    let Some(world) = World::connected() else { return };
    let (service, root) = (world.service(), world.root());
    let path = root.to_str().unwrap().to_owned();
    assert_eq!(world.ssh.connections(), 2);
    world.ssh.drop_connections();
    service.list(&path, &NO).unwrap();
    assert_eq!(world.ssh.connections(), 3);
    assert_eq!(world.script.asked(), []);

    // Another session of the same connection, while the first one is busy.
    fs::write(root.join("big"), vec![7; 1 << 20]).unwrap();
    let mut listed = false;
    let mut progress = |_| {
        if !std::mem::replace(&mut listed, true) {
            assert_eq!(service.list(&path, &NO).unwrap().len(), 1);
        }
    };
    let mut control = Control { cancel: &NO, expected: "", progress: &mut progress };
    service.download(&format!("{path}/big"), &world.local().join("big"), &mut control).unwrap();
    assert_eq!((listed, world.ssh.connections()), (true, 3));

    world.drives.servers.disconnect(&world.id());
    assert!(!world.drives.servers.all()[0].2);
    // An operation that still holds the old connection must not open it again.
    assert!(service.list(&path, &NO).is_err());
}

#[test]
fn unreadable_names_never_lead_to_another_file() {
    use std::os::unix::ffi::OsStrExt;
    let Some(world) = World::connected() else { return };
    let (service, root) = (world.service(), world.root());
    let unreadable = root.join("dir").join(std::ffi::OsStr::from_bytes(b"\xff"));
    fs::create_dir(root.join("dir")).unwrap();
    fs::write(&unreadable, "").unwrap();
    fs::write(root.join("dir/\u{fffd}"), "").unwrap();
    let items = service.list(root.join("dir").to_str().unwrap(), &NO).unwrap();
    assert_eq!((items.len(), items[0].name.as_str(), items[1].kind), (2, "\u{fffd}", ItemKind::Special));
    let shown = world.remote("dir").join(&items[1].name);
    let deleted = transfer::delete(&world.drives, &[shown.clone()], &NO, &mut Overwrite);
    assert!(errors(&deleted)[0].contains("UTF-8"));
    assert!(errors(&world.run(true, &[shown], &world.local()))[0].contains("UTF-8"));
    // A directory with it is copied with an error and stays when it is moved.
    assert_eq!(errors(&world.run(true, &[world.remote("dir")], &world.local())).len(), 1);
    assert!(unreadable.exists() && world.local().join("dir/\u{fffd}").exists());
    assert!(!errors(&transfer::delete(&world.drives, &[world.remote("dir")], &NO, &mut Overwrite)).is_empty());
    assert!(unreadable.exists());
}

#[test]
fn a_stopped_server_does_not_block_cancelling() {
    let Some(world) = World::connected() else { return };
    let (service, root) = (world.service(), world.root());
    fs::write(root.join("big"), vec![7; 20_000_000]).unwrap();
    let path = root.join("big").to_str().unwrap().to_owned();
    let source = world.local().join("source");
    fs::write(&source, vec![7; 20_000_000]).unwrap();
    service.stat(&path, &NO).unwrap();
    let connections = world.ssh.connections();
    for upload in [false, true] {
        let cancel = AtomicBool::new(false);
        let start = std::time::Instant::now();
        let mut progress = |_| {
            world.ssh.stalled.store(true, Ordering::Relaxed);
            cancel.store(true, Ordering::Relaxed);
        };
        let mut control = Control { cancel: &cancel, expected: "", progress: &mut progress };
        let result = if upload {
            service.upload(&source, &format!("{path}-copy"), false, None, &mut control).map(drop)
        } else {
            service.download(&path, &world.local().join("target"), &mut control)
        };
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        assert!(start.elapsed() < Duration::from_secs(30));
        // Only the channel is given up, not the connection.
        world.ssh.stalled.store(false, Ordering::Relaxed);
        assert!(service.stat(&path, &NO).unwrap().is_some());
        assert_eq!(world.ssh.connections(), connections, "upload: {upload}");
    }
}

#[test]
fn copies_inside_servers_keep_permissions() {
    let Some(world) = World::connected() else { return };
    let root = world.root();
    let set = |name: &str, mode| fs::set_permissions(root.join(name), fs::Permissions::from_mode(mode)).unwrap();
    let mode = |name: &str| fs::metadata(root.join(name)).unwrap().permissions().mode() & 0o7777;
    fs::create_dir_all(root.join("private/dir")).unwrap();
    fs::create_dir(root.join("copy")).unwrap();
    for (name, wanted) in [("secret", 0o600), ("program", 0o775), ("read-only", 0o440)] {
        fs::write(root.join("private").join(name), name).unwrap();
        set(&format!("private/{name}"), wanted);
    }
    symlink("secret", root.join("private/link")).unwrap();
    set("private/dir", 0o770);
    set("private", 0o700);

    assert_eq!(errors(&world.run(false, &[world.remote("private")], &world.remote("copy"))), Vec::<String>::new());
    for (name, wanted) in [("", 0o700), ("/dir", 0o770), ("/secret", 0o600), ("/link", 0o600), ("/program", 0o775), ("/read-only", 0o440)] {
        assert_eq!(mode(&format!("copy/private{name}")), wanted, "{name}");
    }

    // A replaced file keeps its own.
    set("copy/private/secret", 0o640);
    world.run(false, &[world.remote("private/secret")], &world.remote("copy/private"));
    assert_eq!(mode("copy/private/secret"), 0o640);
}

#[test]
fn changes_attributes_of_whole_trees() {
    let Some(world) = World::connected() else { return };
    let root = world.root();
    fs::create_dir_all(root.join("dir/sub")).unwrap();
    for (name, mode) in [("dir/run", 0o755), ("dir/sub/text", 0o644), ("outside", 0o644)] {
        fs::write(root.join(name), "").unwrap();
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    symlink("../outside", root.join("dir/link")).unwrap();
    let change = |mode: u32, recursive| AttrChange {
        mode: Some(ModeChange { set: mode, clear: 0o777, exec_only_dirs: recursive }),
        modified: Some(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000)),
        recursive,
        ..AttrChange::default()
    };
    let sources = [world.remote("dir")];
    let result = transfer::set_attributes(&world.drives, &sources, &change(0o750, true), &NO, &mut Overwrite);
    assert_eq!(errors(&result), Vec::<String>::new());
    let mode = |name: &str| fs::metadata(root.join(name)).unwrap().permissions().mode() & 0o777;
    assert_eq!([mode("dir"), mode("dir/sub"), mode("dir/run"), mode("dir/sub/text"), mode("outside")], [0o750, 0o750, 0o750, 0o640, 0o644]);
    let time = |name: &str| fs::metadata(root.join(name)).unwrap().modified().unwrap();
    assert_eq!(time("dir/sub/text"), std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000));
    assert_eq!(time("dir/sub"), time("dir/sub/text"));
    // Inside first, otherwise it could not be reached any more.
    let result = transfer::set_attributes(&world.drives, &sources, &change(0, true), &NO, &mut Overwrite);
    assert_eq!(errors(&result), Vec::<String>::new());
    assert_eq!(mode("dir"), 0);
    fs::set_permissions(root.join("dir"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(mode("dir/run"), 0);
    fs::set_permissions(root.join("dir/sub"), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn upload_does_not_replace_a_newer_file() {
    let Some(world) = World::connected() else { return };
    let (service, share, local) = (world.service(), world.root(), world.local());
    let source = local.join("source");
    fs::write(&source, "mine").unwrap();
    fs::write(share.join("a.txt"), "old").unwrap();
    let path = share.join("a.txt");
    let remote = path.to_str().unwrap();
    let expected = service.version(remote, &NO).unwrap();
    // Somebody else changes it during the transfer.
    let mut progress = |_| fs::write(&path, "somebody else's").unwrap();
    let mut control = Control { cancel: &NO, expected: &expected, progress: &mut progress };
    assert_eq!(service.upload(&source, remote, true, None, &mut control), Err(Error::Other(crate::drive::VERSION_CHANGED.to_owned())));
    assert_eq!(fs::read_to_string(&path).unwrap(), "somebody else's");
    assert_eq!(fs::read_dir(&share).unwrap().count(), 1);
    let expected = service.version(remote, &NO).unwrap();
    let mut control = Control { cancel: &NO, expected: &expected, progress: &mut |_| {} };
    let version = service.upload(&source, remote, true, None, &mut control).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
    assert_eq!(version, service.version(remote, &NO).unwrap());
    // Also through a link.
    symlink("a.txt", share.join("link")).unwrap();
    let link = share.join("link");
    let expected = service.version(link.to_str().unwrap(), &NO).unwrap();
    let mut control = Control { cancel: &NO, expected: &expected, progress: &mut |_| {} };
    let version = service.upload(&source, link.to_str().unwrap(), true, None, &mut control).unwrap();
    assert!(link.is_symlink());
    assert_eq!(version, service.version(link.to_str().unwrap(), &NO).unwrap());
}
