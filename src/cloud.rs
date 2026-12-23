//! OneDrive folders and SharePoint libraries synchronized to this computer. The OneDrive
//! client for Windows keeps their list in the registry; see `sys_windows.rs` for reading it.

use std::path::{Path, PathBuf};

/// What the client knows about its folders.
#[derive(Debug, Default)]
pub struct Sources {
    /// The main OneDrive folder of every account.
    pub accounts: Vec<PathBuf>,
    /// Everything synchronized: libraries, folders shared by others and also the main folders.
    pub mounts: Vec<Mount>,
}

#[derive(Debug, Default)]
pub struct Mount {
    pub path: PathBuf,
    /// "personal", "mysite" (OneDrive for work) or "teamsite" (SharePoint); may be missing.
    pub library: String,
    /// Address on the server; may be missing.
    pub url: String,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Folders {
    pub onedrive: Vec<PathBuf>,
    pub sharepoint: Vec<PathBuf>,
}

impl Mount {
    fn is_onedrive(&self) -> bool {
        let url = self.url.to_lowercase();
        ["personal", "mysite"].iter().any(|kind| self.library.eq_ignore_ascii_case(kind))
            || url.contains("-my.sharepoint.")
            || url.contains("://d.docs.live.net")
    }
}

/// Sorts the existing folders by service, each of them once.
pub fn folders(sources: Sources, exists: impl Fn(&Path) -> bool) -> Folders {
    let key = |path: &Path| path.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    let mut seen = Vec::new();
    let mut is_new = |path: &Path| {
        let new = !path.as_os_str().is_empty() && !seen.contains(&key(path)) && exists(path);
        if new {
            seen.push(key(path));
        }
        new
    };
    let mut folders = Folders::default();
    for path in sources.accounts {
        if is_new(&path) {
            folders.onedrive.push(path);
        }
    }
    // Mounts with a known type decide about a folder before those without it.
    let (typed, untyped): (Vec<_>, Vec<_>) =
        sources.mounts.into_iter().partition(|mount| !mount.library.is_empty() || !mount.url.is_empty());
    for mount in typed.into_iter().chain(untyped) {
        if is_new(&mount.path) {
            let list = if mount.is_onedrive() { &mut folders.onedrive } else { &mut folders.sharepoint };
            list.push(mount.path);
        }
    }
    folders.sharepoint.sort_by_key(|path| key(path));
    folders
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(path: &str, library: &str, url: &str) -> Mount {
        Mount {
            path: path.into(),
            library: library.into(),
            url: url.into(),
        }
    }

    #[test]
    fn folders_are_sorted_by_service_without_duplicates() {
        let sources = Sources {
            accounts: vec![r"C:\U\OneDrive".into(), r"C:\U\OneDrive - Firma".into(), r"c:\u\onedrive\".into(), "".into()],
            mounts: vec![
                mount(r"C:\U\Firma\Obchod - Dokumenty", "", ""),
                mount(r"C:\U\Firma\Kolega", "", ""),
                mount(r"C:\U\OneDrive - Firma", "mysite", "https://firma-my.sharepoint.com/personal/ja/Documents/"),
                mount(r"C:\U\Firma\Obchod - Dokumenty", "teamsite", "https://firma.sharepoint.com/sites/obchod/"),
                mount(r"C:\U\Firma\IT - Navody", "teamsite", ""),
                mount(r"C:\U\Firma\Kolega", "", "https://firma-my.sharepoint.com/personal/kolega/"),
                mount(r"C:\U\smazana", "teamsite", ""),
            ],
        };
        let folders = folders(sources, |path| !path.ends_with(r"C:\U\smazana"));
        let expected = Folders {
            onedrive: vec![r"C:\U\OneDrive".into(), r"C:\U\OneDrive - Firma".into(), r"C:\U\Firma\Kolega".into()],
            sharepoint: vec![r"C:\U\Firma\IT - Navody".into(), r"C:\U\Firma\Obchod - Dokumenty".into()],
        };
        assert_eq!(folders, expected);
    }
}
