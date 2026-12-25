//! OneDrive and Google Drive in the desktop application: where the accounts are kept, how they are
//! protected, and their directories for the panels.
//!
//! The tokens are sealed with a random key, which is itself in the password vault. The vault has to
//! be unlocked before the first use of an account; then the key stays in memory until the end,
//! because the services change the tokens all the time.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use crate::drive::http::Curl;
use crate::drive::transfer::{self, Listener};
use crate::drive::{self, Drives, Endpoints, Item, ItemKind, Place, Seal};
use crate::model::{DirectoryListing, EntryKind, FileEntry};
use crate::ops::ConflictAction;
use crate::remote::servers;
use crate::sodium::{self, Key, Secret};
use crate::sys::DiskSpace;

/// Name of the key in the vault; the servers there have random ones.
pub const VAULT_ID: &str = "cloud-accounts";
const ADDITIONAL: &[u8] = b"salamander-rs-cloud-accounts";

pub fn accounts_path() -> PathBuf {
    servers::default_path().with_file_name("cloud-accounts")
}

struct VaultSeal(Key);

impl Seal for VaultSeal {
    fn seal(&self, plain: &[u8]) -> Result<Vec<u8>, String> {
        let (mut sealed, data) = sodium::encrypt(&self.0, plain, ADDITIONAL);
        sealed.extend(data);
        Ok(sealed)
    }

    fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, String> {
        if sealed.len() < sodium::nonce_bytes() {
            return Err("poškozená data".to_owned());
        }
        let (nonce, data) = sealed.split_at(sodium::nonce_bytes());
        sodium::decrypt(&self.0, nonce, data, ADDITIONAL).map(|plain| plain.as_bytes().to_vec())
    }
}

/// A new key as it is stored in the vault.
pub fn new_key() -> Secret {
    Secret::from_str(&sodium::random_hex(32))
}

/// Reads the accounts with the key from the vault.
pub fn load(file: PathBuf, key: &Secret, endpoints: Endpoints) -> Result<Arc<Drives>, String> {
    let bytes = std::str::from_utf8(key.as_bytes()).ok().and_then(sodium::unhex).map(Secret::new);
    let key = bytes.and_then(|bytes| Key::from_bytes(bytes.as_bytes())).ok_or("Klíč cloudových účtů v trezoru je poškozený")?;
    let (http, seal) = (Arc::new(Curl), Arc::new(VaultSeal(key)));
    #[cfg(not(test))]
    return Ok(Drives::load(file, http, seal, endpoints));
    #[cfg(test)]
    return Ok(Drives::load(file, http, seal, endpoints, Arc::new(crate::drive::tests::Nobody)));
}

fn entry(place: &Place, item: Item) -> FileEntry {
    let (kind, is_directory) = match item.kind {
        ItemKind::Directory => (EntryKind::Directory, true),
        ItemKind::DirectoryLink => (EntryKind::Symlink, true),
        ItemKind::File => (EntryKind::File, false),
        ItemKind::Special => (EntryKind::Other, false),
    };
    let modified = item.modified.and_then(|seconds| {
        let distance = Duration::from_secs(seconds.unsigned_abs());
        if seconds < 0 { UNIX_EPOCH.checked_sub(distance) } else { UNIX_EPOCH.checked_add(distance) }
    });
    FileEntry {
        modified,
        target_is_dir: is_directory && kind == EntryKind::Symlink,
        link_target: item.link.map(PathBuf::from),
        name: item.name.clone().into(),
        folded_name: item.name.to_lowercase(),
        sort_key: crate::names::sort_key(&item.name),
        ..FileEntry::simple(PathBuf::from(place.join(&item.name).text()), kind, item.size)
    }
}

/// Lists a directory for the panel (blocking).
pub fn read_directory(drives: &Arc<Drives>, place: &Place, show_hidden: bool) -> io::Result<DirectoryListing> {
    let cancel = AtomicBool::new(false);
    let failed = |error: drive::Error| io::Error::other(error.to_string());
    let items = drives.service_of(place).map_err(failed)?.list(&place.path, &cancel).map_err(failed)?;
    let space = drives.space(place, &cancel);
    Ok(DirectoryListing {
        entries: items.into_iter().filter(|item| show_hidden || !item.name.starts_with('.')).map(|item| entry(place, item)).collect(),
        warnings: Vec::new(),
        disk_space: space.map(|(available, total)| DiskSpace { available, total }),
        note: Some(place.kind.label().to_owned()),
    })
}

/// Reports to nobody; there are no conflicts in a new directory.
struct Silent;

impl Listener for Silent {
    fn progress(&mut self, _: &str, _: u64, _: u64) {}

    fn conflict(&mut self, _: &str, _: &str) -> ConflictAction {
        ConflictAction::Abort
    }
}

/// Downloads a file to a new private directory and returns its path. The version is asked for
/// first, so a change during the download is found out.
pub fn download_to_temp(drives: &Arc<Drives>, place: &Place) -> Result<(PathBuf, String), String> {
    let cancel = AtomicBool::new(false);
    let service = drives.service_of(place).map_err(|error| error.to_string())?;
    let version = service.version(&place.path, &cancel).map_err(|error| error.to_string())?;
    let directory = crate::archive::private_temp_dir()?;
    let result = transfer::run(drives, false, &[PathBuf::from(place.text())], &directory, &cancel, &mut Silent);
    let found = fs::read_dir(&directory).ok().and_then(|mut entries| entries.next()?.ok());
    match (result.errors.first(), found) {
        (None, Some(found)) => Ok((found.path(), version)),
        (error, _) => {
            let _ = fs::remove_dir_all(&directory);
            Err(error.map_or_else(|| "soubor se nepodařilo stáhnout".to_owned(), |error| error.error.clone()))
        }
    }
}

/// Path, size and time of a file in the cloud for a question (blocking).
pub fn describe(path: &Path) -> Option<String> {
    let place = Place::parse_cloud(path)?;
    let item = drive::global().ok()?.service_of(&place).ok()?.stat(&place.path, &AtomicBool::new(false)).ok()??;
    let entry = entry(&place, item);
    let time = crate::model::format_time(entry.modified, "%Y-%m-%d %H:%M:%S");
    Some(format!("{}\n    {}, {time}", place.text(), crate::model::format_size(&entry)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::tests::Fake;
    use crate::drive::Kind;

    #[test]
    fn accounts_are_kept_under_the_key_from_the_vault() {
        let temp = tempfile::tempdir().unwrap();
        let (file, fake, key) = (temp.path().join("accounts"), Fake::start(), new_key());
        // Signed in with another protection, so the tokens have to be sealed again.
        drop(fake.drives(&file));
        let drives = load(file.clone(), &key, fake.endpoints()).unwrap();
        fake.sign_in(&drives, Kind::OneDrive);
        let signed_in = |key: &Secret| {
            let drives = load(file.clone(), key, fake.endpoints()).unwrap();
            drives.accounts().iter().filter(|(_, signed_in)| *signed_in).count()
        };
        assert_eq!(signed_in(&key), 1);
        assert_eq!(signed_in(&new_key()), 0);
        assert!(load(file.clone(), &Secret::from_str("short"), fake.endpoints()).is_err());
        // The names can be listed without the key, the tokens are not readable.
        let stored = drive::stored_accounts(&file);
        assert_eq!(stored.iter().map(|account| account.root()).collect::<Vec<_>>(), ["onedrive://Práce", "gdrive://Práce"]);
        assert!(!fs::read_to_string(&file).unwrap().contains("refresh"));
    }

    #[test]
    fn directories_and_copies() {
        let temp = tempfile::tempdir().unwrap();
        let (fake, key) = (Fake::start(), new_key());
        drop(fake.drives(&temp.path().join("accounts")));
        let drives = load(temp.path().join("accounts"), &key, fake.endpoints()).unwrap();
        fake.sign_in(&drives, Kind::OneDrive);
        let root = Place::parse_cloud(Path::new("onedrive://Práce")).unwrap();
        let service = drives.service_of(&root).unwrap();
        let cancel = AtomicBool::new(false);
        transfer::create(&*service, "/složka", true, &cancel).unwrap();
        transfer::create(&*service, "/.skrytý", false, &cancel).unwrap();
        fs::write(temp.path().join("a.txt"), "alfa").unwrap();
        let sent = transfer::run(&drives, false, &[temp.path().join("a.txt")], Path::new("onedrive://Práce/složka"), &cancel, &mut Silent);
        assert!(sent.errors.is_empty(), "{:?}", sent.errors);

        let names = |hidden| read_directory(&drives, &root, hidden).unwrap().entries.iter().map(|entry| entry.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(false), ["složka"]);
        assert_eq!(names(true).len(), 2);
        let inner = read_directory(&drives, &root.join("složka"), false).unwrap().entries;
        assert_eq!((inner[0].path.as_path(), inner[0].size), (Path::new("onedrive://Práce/složka/a.txt"), 4));
        assert!(inner[0].modified.is_some());

        let place = root.join("složka").join("a.txt");
        let (copy, version) = download_to_temp(&drives, &place).unwrap();
        assert_eq!(fs::read_to_string(&copy).unwrap(), "alfa");
        fs::write(&copy, "beta").unwrap();
        transfer::save(&drives, &copy, &place, &version, &cancel, &mut Silent).unwrap();
        // The copy comes from the former version.
        let refused = transfer::save(&drives, &copy, &place, &version, &cancel, &mut Silent);
        assert_eq!(refused.unwrap_err().to_string(), drive::VERSION_CHANGED);
        assert!(download_to_temp(&drives, &root.join("není")).is_err());
        let _ = fs::remove_dir_all(copy.parent().unwrap());
    }
}
