//! Shared folders against a real Samba, which needs root to know the passwords of its users.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use super::server_tests::{drives, errors, password, Overwrite, Script, NO};
use super::servers::{Protocol, Server};
use super::*;

struct Samba {
    process: Child,
    port: u16,
    script: Arc<Script>,
    drives: Arc<Drives>,
    // The last one, so that the server has ended before.
    temp: tempfile::TempDir,
}

impl Drop for Samba {
    fn drop(&mut self) {
        // It has children for the connections, which end with it.
        let _ = Command::new("kill").arg(self.process.id().to_string()).status();
        let _ = self.process.wait();
    }
}

const SMBD: &str = "/usr/sbin/smbd";

impl Samba {
    /// `None` where it cannot run.
    fn start() -> Option<Samba> {
        let is_root = Command::new("id").arg("-u").output().is_ok_and(|output| output.stdout == b"0\n");
        if !Path::new(SMBD).exists() || !is_root {
            eprintln!("Samba or root not available, skipping");
            return None;
        }
        let temp = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let directory = temp.path().display();
        for name in ["state", "share", "local"] {
            fs::create_dir(temp.path().join(name)).unwrap();
        }
        let config = temp.path().join("smb.conf");
        let text = format!(
            "[global]\nsmb ports = {port}\ninterfaces = 127.0.0.1/8\nbind interfaces only = yes\nserver min protocol = SMB2\n\
             disable netbios = yes\nload printers = no\nserver role = standalone server\nmap to guest = never\n\
             passdb backend = tdbsam:{directory}/state/passdb.tdb\nlog file = {directory}/state/log\n\
             pid directory = {directory}/state\nlock directory = {directory}/state\nstate directory = {directory}/state\n\
             cache directory = {directory}/state\nprivate dir = {directory}/state\nncalrpc dir = {directory}/state/ncalrpc\n\
             [data]\npath = {directory}/share\nread only = no\nguest ok = no\n\
             [nested]\npath = {directory}/share/src/sub\nread only = no\nguest ok = no\n"
        );
        fs::write(&config, text).unwrap();
        let mut add = Command::new("smbpasswd").arg("-c").arg(&config).args(["-s", "-a", "root"]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        std::io::Write::write_all(&mut add.stdin.take().unwrap(), "tajné\ntajné\n".as_bytes()).unwrap();
        assert!(add.wait().unwrap().success());
        let mut command = Command::new(SMBD);
        command.arg("--foreground").arg("-s").arg(&config);
        let process = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let script = Arc::new(Script::default());
        let samba = Samba { process, port, drives: drives(&temp.path().join("config"), &script), script, temp };
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Some(samba);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("Samba has not started");
    }

    fn connected() -> Option<Samba> {
        let samba = Samba::start()?;
        samba.drives.servers.put(samba.server()).unwrap();
        samba.script.expect(&[Some(("tajné", false))]);
        samba.service().list("/", &NO).unwrap();
        samba.script.asked();
        Some(samba)
    }

    fn server(&self) -> Server {
        Server {
            protocol: Protocol::Smb,
            name: "NAS".into(),
            host: "127.0.0.1".into(),
            port: self.port,
            user: "root".into(),
            share: "data".into(),
            ..Server::new()
        }
    }

    fn share(&self) -> PathBuf {
        self.temp.path().join("share")
    }

    fn local(&self) -> PathBuf {
        self.temp.path().join("local")
    }

    fn service(&self) -> Arc<dyn Service> {
        self.drives.service(Kind::Smb, "NAS").unwrap()
    }

    fn run(&self, moving: bool, source: PathBuf, target: &Path) -> Vec<String> {
        errors(&transfer::run(&self.drives, moving, &[source], target, &NO, &mut Overwrite))
    }
}

#[test]
fn signs_in_to_a_shared_folder() {
    let Some(samba) = Samba::start() else { return };
    let servers = &samba.drives.servers;
    fs::create_dir(samba.share().join("Fotky")).unwrap();
    let server = Server { save_password: true, initial_dir: "\\Fotky\\".into(), ..samba.server() };
    servers.put(server.clone()).unwrap();
    samba.script.expect(&[Some(("wrong", true)), Some(("tajné", true))]);
    assert_eq!(servers.enter(&server.id).unwrap(), "smb://NAS/Fotky");
    assert_eq!(samba.script.asked(), [password(false, true), password(true, true)]);
    assert!(servers.all()[0].1);
    assert!(servers.all()[0].2);

    // The next time without a question.
    servers.disconnect(&server.id);
    assert!(!servers.all()[0].2);
    assert_eq!(samba.service().list("/", &NO).unwrap()[0].name, "Fotky");
    assert!(samba.drives.service(Kind::Sftp, "NAS").is_err());

    for (server, expected) in [
        (Server { share: "nic".into(), ..server.clone() }, "„nic“ na serveru není"),
        (Server { initial_dir: "nic".into(), ..server.clone() }, "Počáteční složka"),
        (Server { user: String::new(), ..server.clone() }, "bez účtu"),
    ] {
        servers.put(server.clone()).unwrap();
        let error = servers.enter(&server.id).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn works_with_shared_files() {
    let Some(samba) = Samba::connected() else { return };
    let (service, share) = (samba.service(), samba.share());
    fs::write(share.join("a.txt"), "alpha").unwrap();
    service.create_directory("/Složka", None, &NO).unwrap();
    assert!(service.create_directory("/Složka", None, &NO).unwrap_err().to_string().contains("již existuje"));
    let items = service.list("/", &NO).unwrap();
    assert_eq!(items.iter().map(|item| (item.name.as_str(), item.kind, item.size)).collect::<Vec<_>>(), [("Složka", ItemKind::Directory, 0), ("a.txt", ItemKind::File, 5)]);
    assert!(items[1].modified.unwrap() > 1_700_000_000);
    assert_eq!(service.stat("/nic", &NO).unwrap().map(|item| item.name), None);
    assert_eq!(service.stat("/Složka/nic", &NO).unwrap().map(|item| item.name), None);
    assert_eq!(service.stat("/", &NO).unwrap().unwrap().kind, ItemKind::Directory);

    service.rename("/a.txt", "/A.txt", &NO).unwrap();
    assert!(share.join("A.txt").exists() && !share.join("a.txt").exists());
    fs::write(share.join("b.txt"), "beta").unwrap();
    assert!(service.rename("/b.txt", "/A.txt", &NO).unwrap_err().to_string().contains("již existuje"));
    assert_eq!(fs::read_to_string(share.join("A.txt")).unwrap(), "alpha");

    // Something else under the same name is not deleted, nor a directory that is not empty.
    let version = service.version("/A.txt", &NO).unwrap();
    fs::write(share.join("A.txt"), "delta").unwrap();
    assert!(service.delete("/A.txt", Some(&version), &NO).unwrap_err().to_string().contains(CHANGED));
    fs::write(share.join("Složka/c"), "").unwrap();
    let version = service.version("/Složka", &NO).unwrap();
    assert!(service.delete("/Složka", Some(&version), &NO).is_err());
    service.delete("/Složka", None, &NO).unwrap();
    assert!(!share.join("Složka").exists() && service.delete("/", None, &NO).is_err());

    service.set_attributes("/A.txt", None, Some(1_000_000_000), &NO).unwrap();
    assert_eq!(service.stat("/A.txt", &NO).unwrap().unwrap().modified, Some(1_000_000_000));
    assert!(service.set_attributes("/A.txt", Some(0o600), None, &NO).is_err());
    assert!(service.space("/", &NO).unwrap().unwrap().1 > 0);
}

#[test]
fn transfers_shared_trees_both_ways() {
    let Some(samba) = Samba::connected() else { return };
    let (share, local) = (samba.share(), samba.local());
    let data: Vec<u8> = (0..5_000_017u32).map(|index| (index * 7 % 251) as u8).collect();
    fs::create_dir_all(local.join("strom/pod")).unwrap();
    fs::write(local.join("strom/velký"), &data).unwrap();
    fs::write(local.join("strom/pod/co? to: je"), "").unwrap();
    let time = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    fs::File::options().write(true).open(local.join("strom/velký")).unwrap().set_modified(time).unwrap();
    let root = Path::new("smb://NAS");
    for _ in 0..2 {
        // The second time over the first.
        assert_eq!(samba.run(false, local.join("strom"), root), Vec::<String>::new());
        assert!(fs::read(share.join("strom/velký")).unwrap() == data);
        assert_eq!(fs::metadata(share.join("strom/velký")).unwrap().modified().unwrap(), time);
        assert_eq!(fs::read_dir(share.join("strom")).unwrap().count(), 2);
    }
    let back = local.join("zpět");
    fs::create_dir(&back).unwrap();
    assert_eq!(samba.run(true, root.join("strom"), &back), Vec::<String>::new());
    assert!(fs::read(back.join("strom/velký")).unwrap() == data);
    assert_eq!(fs::metadata(back.join("strom/velký")).unwrap().modified().unwrap(), time);
    assert!(back.join("strom/pod/co? to: je").exists() && !share.join("strom").exists());
}

#[test]
fn shared_files_are_not_lost_through_links_and_other_names() {
    let Some(samba) = Samba::connected() else { return };
    let share = samba.share();
    fs::create_dir(share.join("dir")).unwrap();
    fs::write(share.join("dir/a.txt"), "alpha").unwrap();
    symlink("dir", share.join("alias")).unwrap();
    samba.drives.servers.put(Server { id: "2".into(), name: "Jinak".into(), host: "localhost".into(), ..samba.server() }).unwrap();
    samba.script.expect(&[Some(("tajné", false))]);
    for (source, target) in [("NAS/dir/a.txt", "NAS/alias"), ("NAS/alias/a.txt", "NAS/dir"), ("NAS/dir/a.txt", "NAS/DIR"), ("NAS/dir/a.txt", "Jinak/dir"), ("NAS/dir", "NAS/alias")] {
        for moving in [false, true] {
            let (source, target) = (format!("smb://{source}"), format!("smb://{target}"));
            let errors = samba.run(moving, source.clone().into(), Path::new(&target));
            if !moving && target == "smb://NAS/DIR" {
                // The same directory of the same share: a second copy next to the original.
                assert_eq!(errors, Vec::<String>::new());
                assert_eq!(fs::read_to_string(share.join("dir/a (2).txt")).unwrap(), "alpha");
                fs::remove_file(share.join("dir/a (2).txt")).unwrap();
            } else {
                assert_eq!(errors.len(), 1, "{source} {target}: {errors:?}");
            }
            assert_eq!(fs::read_to_string(share.join("dir/a.txt")).unwrap(), "alpha");
            assert_eq!(fs::read_dir(share.join("dir")).unwrap().count(), 1);
        }
    }
}

#[test]
fn cancelled_upload_leaves_nothing_and_connection_recovers() {
    let Some(samba) = Samba::connected() else { return };
    let (service, share) = (samba.service(), samba.share());
    let source = samba.local().join("source");
    fs::write(&source, vec![7; 60_000_000]).unwrap();
    fs::write(share.join("old"), "old").unwrap();
    let cancel = AtomicBool::new(false);
    let mut progress = |_| cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut control = Control { cancel: &cancel, expected: "", progress: &mut progress };
    assert_eq!(service.upload(&source, "/old", true, None, &mut control), Err(Error::Cancelled));
    assert_eq!(fs::read_dir(&share).unwrap().count(), 1);
    assert_eq!(fs::read_to_string(share.join("old")).unwrap(), "old");

    // The process of the connection is a child of the server.
    let _ = Command::new("pkill").args(["-KILL", "-P", &samba.process.id().to_string()]).status();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(service.list("/", &NO).unwrap().len(), 1);
}

#[test]
fn links_on_the_server_do_not_lead_out_of_a_tree() {
    let Some(samba) = Samba::connected() else { return };
    let (service, share, local) = (samba.service(), samba.share(), samba.local());
    fs::create_dir_all(share.join("keep/sub")).unwrap();
    fs::write(share.join("keep/a.txt"), "alpha").unwrap();
    fs::write(share.join("keep/sub/b.txt"), "beta").unwrap();
    symlink("keep", share.join("beside")).unwrap();
    symlink("keep/sub", share.join("deeper")).unwrap();
    let kept = || {
        assert_eq!(fs::read_to_string(share.join("keep/a.txt")).unwrap(), "alpha");
        assert_eq!(fs::read_to_string(share.join("keep/sub/b.txt")).unwrap(), "beta");
    };
    for (index, target) in ["../keep", "..", ".", "../keep/sub"].into_iter().enumerate() {
        let name = format!("tree{index}");
        fs::create_dir(share.join(&name)).unwrap();
        symlink(target, share.join(&name).join("link")).unwrap();
        let path = format!("/{name}");
        assert!(service.delete(&path, None, &NO).unwrap_err().to_string().contains("odkaz"), "{target}");
        kept();
        let mut seen = 0;
        transfer::walk(&*service, &Place::parse(Path::new(&format!("smb://NAS{path}"))).unwrap(), true, &NO, &mut |_, _| {
            seen += 1;
            true
        })
        .unwrap();
        assert_eq!(seen, 1);
        for moving in [false, true] {
            let errors = samba.run(moving, format!("smb://NAS{path}").into(), &local);
            assert_eq!(errors.len(), 1, "{target}: {errors:?}");
            kept();
        }
    }
    for path in ["beside", "deeper"] {
        assert!(service.delete(&format!("/{path}"), None, &NO).unwrap_err().to_string().contains("odkaz"));
        assert_eq!(samba.run(true, format!("smb://NAS/{path}").into(), &local).len(), 1);
        kept();
    }

    // Both ends of this link are in the deleted tree.
    fs::create_dir_all(share.join("whole/real/sub")).unwrap();
    fs::write(share.join("whole/real/sub/c.txt"), "gamma").unwrap();
    symlink("real", share.join("whole/link")).unwrap();
    // Samba keeps a directory with a link that leads nowhere any more.
    if let Err(error) = service.delete("/whole", None, &NO) {
        assert!(error.to_string().contains("není prázdná"), "{error}");
    }
    assert!(!share.join("whole/real").exists());
    kept();
    fs::create_dir_all(share.join("plain/sub/deep")).unwrap();
    fs::write(share.join("plain/sub/deep/d.txt"), "delta").unwrap();
    service.delete("/plain", None, &NO).unwrap();
    assert!(!share.join("plain").exists());
}

#[test]
fn directory_does_not_get_into_itself_through_a_link() {
    let Some(samba) = Samba::connected() else { return };
    let share = samba.share();
    fs::create_dir_all(share.join("src/sub/deep/src")).unwrap();
    fs::write(share.join("src/a.txt"), "alpha").unwrap();
    symlink("src/sub", share.join("alias")).unwrap();
    symlink("..", share.join("src/up")).unwrap();
    for target in ["alias", "alias/deep"] {
        for moving in [false, true] {
            let errors = samba.run(moving, "smb://NAS/src".into(), &Path::new("smb://NAS").join(target));
            assert_eq!(errors.len(), 1, "{target}: {errors:?}");
            assert!(errors[0].contains("do ní samotné"), "{errors:?}");
            assert_eq!(fs::read_to_string(share.join("src/a.txt")).unwrap(), "alpha");
            assert_eq!(fs::read_dir(share.join("src/sub")).unwrap().count(), 1);
            assert_eq!(fs::read_dir(share.join("src/sub/deep/src")).unwrap().count(), 0);
        }
    }
    // A link elsewhere is a target like any other.
    fs::create_dir_all(share.join("other/sub")).unwrap();
    fs::create_dir(share.join("plain")).unwrap();
    symlink("other/sub", share.join("away")).unwrap();
    assert_eq!(samba.run(false, "smb://NAS/plain".into(), Path::new("smb://NAS/away")), Vec::<String>::new());
    assert!(share.join("other/sub/plain").is_dir());
}

#[test]
fn directory_does_not_get_into_itself_through_another_share() {
    let Some(samba) = Samba::connected() else { return };
    let share = samba.share();
    fs::create_dir_all(share.join("src/sub")).unwrap();
    fs::create_dir_all(share.join("free/pod")).unwrap();
    fs::write(share.join("src/a.txt"), "alpha").unwrap();
    samba.drives.servers.put(Server { id: "2".into(), name: "Nested".into(), share: "nested".into(), ..samba.server() }).unwrap();
    samba.script.expect(&[Some(("tajné", false))]);
    for _ in 0..2 {
        for moving in [false, true] {
            let errors = samba.run(moving, "smb://NAS/src".into(), Path::new("smb://Nested"));
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(errors[0].contains("do ní samotné"), "{errors:?}");
            assert_eq!(fs::read_to_string(share.join("src/a.txt")).unwrap(), "alpha");
            assert!(fs::read_dir(share.join("src/sub")).unwrap().all(|entry| entry.unwrap().file_name() == "src"));
        }
        // The second time with a directory to merge with.
        fs::create_dir_all(share.join("src/sub/src")).unwrap();
    }
    assert_eq!(samba.run(true, "smb://NAS/free".into(), Path::new("smb://Nested")), Vec::<String>::new());
    assert!(share.join("src/sub/free/pod").is_dir() && !share.join("free").exists());
    assert_eq!(fs::read_dir(share.join("src/sub")).unwrap().count(), 2);
}

#[test]
fn upload_does_not_replace_a_newer_file() {
    let Some(samba) = Samba::connected() else { return };
    let (service, share, local) = (samba.service(), samba.share(), samba.local());
    let source = local.join("source");
    fs::write(&source, "mine").unwrap();
    fs::write(share.join("a.txt"), "old").unwrap();
    let path = share.join("a.txt");
    let remote = "/a.txt";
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
}
