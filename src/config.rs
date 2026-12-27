//! Persistent settings in `~/.config/salamander-rs/config` as simple `key=value` lines.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::stored;
use crate::sys;

pub const HOTPATH_COUNT: usize = 10;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub left_dir: Option<PathBuf>,
    pub right_dir: Option<PathBuf>,
    pub show_hidden: bool,
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
    pub paned_position: i32,
    pub show_ext_column: bool,
    pub show_permissions_column: bool,
    pub show_owner_column: bool,
    /// Shows the `..` row leading to the parent directory.
    pub show_parent_entry: bool,
    pub hotpaths: [Option<PathBuf>; HOTPATH_COUNT],
    /// The filter looks for its text anywhere in names, otherwise at their beginning.
    pub filter_anywhere: bool,
    /// Looks for new versions by itself.
    pub update_check: bool,
    /// The program for backups of databases; found by itself when not set.
    pub dump_program: Option<PathBuf>,
    /// Restoring of a backup never touches a database that exists.
    pub protect_databases: bool,
    /// Why the stored settings could not be read. They are not replaced then.
    pub unread: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            left_dir: None,
            right_dir: None,
            show_hidden: false,
            width: 1200,
            height: 700,
            maximized: false,
            paned_position: 600,
            show_ext_column: false,
            show_permissions_column: true,
            show_owner_column: false,
            show_parent_entry: false,
            hotpaths: Default::default(),
            filter_anywhere: true,
            update_check: true,
            dump_program: None,
            protect_databases: true,
            unread: None,
        }
    }
}

fn config_dir() -> PathBuf {
    gtk::glib::user_config_dir().join("salamander-rs")
}

/// Keeps other instances from changing the settings until the result is dropped. They hold the
/// lock only for a moment.
fn lock(dir: &Path) -> io::Result<fs::File> {
    fs::create_dir_all(dir)?;
    let path = dir.join("config.lock");
    let start = Instant::now();
    loop {
        if let Some(lock) = sys::try_lock(&path)? {
            return Ok(lock);
        }
        if start.elapsed() > Duration::from_secs(2) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "nastavení právě ukládá jiné okno programu"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The last look for a new version. It has a file of its own, because it is written without the
/// user doing anything: the settings of this instance may be older than those another one saved.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpdateCheck {
    /// In seconds since 1970.
    pub time: u64,
    /// The newest version known then.
    pub found: String,
}

impl UpdateCheck {
    const FILE: &str = "update-check";

    pub fn load() -> UpdateCheck {
        UpdateCheck::load_from(&config_dir())
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_to(&config_dir())
    }

    fn load_from(dir: &Path) -> UpdateCheck {
        let text = fs::read_to_string(dir.join(Self::FILE)).unwrap_or_default();
        let value = |key| text.lines().filter_map(|line| line.split_once('=')).find(|(name, _)| *name == key).map(|(_, value)| value.trim());
        UpdateCheck {
            time: value("time").and_then(|time| time.parse().ok()).unwrap_or(0),
            found: value("found").unwrap_or_default().to_owned(),
        }
    }

    fn save_to(&self, dir: &Path) -> io::Result<()> {
        stored::write(&dir.join(Self::FILE), &format!("time={}\nfound={}\n", self.time, self.found))
    }
}

/// The path as a value on a line; paths with newlines cannot be represented.
fn line_text(path: &Path) -> Option<&str> {
    path.to_str().filter(|text| !text.contains('\n') && !text.ends_with('\r'))
}

impl Config {
    pub fn load() -> Config {
        Config::load_from(&config_dir())
    }

    fn load_from(dir: &Path) -> Config {
        match Config::stored(dir) {
            Ok(stored) => stored.unwrap_or_default(),
            Err(error) => Config { unread: Some(stored::unread(&dir.join("config"), &error.to_string())), ..Config::default() },
        }
    }

    /// The settings on the disk; `None` when there are none.
    fn stored(dir: &Path) -> io::Result<Option<Config>> {
        Ok(stored::read_lines(&dir.join("config"))?.map(|text| Config::parse(&text)))
    }

    /// Saves everything but the hot paths. Those are saved at once when they change, so the disk
    /// has them right, while another instance may have changed them since this one read them.
    pub fn save(&mut self) -> io::Result<()> {
        self.save_to(&config_dir())
    }

    fn save_to(&mut self, dir: &Path) -> io::Result<()> {
        let _lock = lock(dir)?;
        let found = Config::stored(dir)?;
        if let (Some(unread), true) = (&self.unread, found.is_some()) {
            return Err(io::Error::other(unread.clone()));
        }
        self.hotpaths = found.map_or_else(|| self.hotpaths.clone(), |stored| stored.hotpaths);
        stored::write(&dir.join("config"), &self.serialize())
    }

    /// Takes over the hot paths changed by other instances.
    pub fn refresh_hotpaths(&mut self) -> io::Result<()> {
        self.refresh_hotpaths_from(&config_dir())
    }

    fn refresh_hotpaths_from(&mut self, dir: &Path) -> io::Result<()> {
        if let Some(stored) = Config::stored(dir)? {
            self.hotpaths = stored.hotpaths;
        }
        Ok(())
    }

    /// Saves one hot path and nothing else, provided that it still is `expected`, which the
    /// user knows about. Otherwise only takes over the current ones and returns false.
    pub fn change_hotpath(&mut self, index: usize, expected: Option<&Path>, path: Option<PathBuf>) -> io::Result<bool> {
        self.change_hotpath_in(&config_dir(), index, expected, path)
    }

    fn change_hotpath_in(
        &mut self,
        dir: &Path,
        index: usize,
        expected: Option<&Path>,
        path: Option<PathBuf>,
    ) -> io::Result<bool> {
        if path.as_deref().is_some_and(|path| line_text(path).is_none()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "cesta obsahuje nepodporované znaky"));
        }
        let _lock = lock(dir)?;
        let mut stored = Config::stored(dir)?.unwrap_or_else(|| self.clone());
        let unchanged = stored.hotpaths[index].as_deref() == expected;
        if unchanged {
            stored.hotpaths[index] = path;
            stored::write(&dir.join("config"), &stored.serialize())?;
        }
        self.hotpaths = stored.hotpaths;
        Ok(unchanged)
    }

    pub fn parse(text: &str) -> Config {
        let mut config = Config::default();
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            if line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let path = || (!value.is_empty()).then(|| PathBuf::from(value));
            let flag = || value.trim() == "true";
            let number = |default: i32| value.trim().parse().unwrap_or(default);
            match key {
                "left_dir" => config.left_dir = path(),
                "right_dir" => config.right_dir = path(),
                "show_hidden" => config.show_hidden = flag(),
                "width" => config.width = number(config.width).max(400),
                "height" => config.height = number(config.height).max(300),
                "maximized" => config.maximized = flag(),
                "paned_position" => config.paned_position = number(config.paned_position).max(0),
                "column_ext" => config.show_ext_column = flag(),
                "column_permissions" => config.show_permissions_column = flag(),
                "column_owner" => config.show_owner_column = flag(),
                "parent_entry" => config.show_parent_entry = flag(),
                "filter_anywhere" => config.filter_anywhere = flag(),
                "update_check" => config.update_check = flag(),
                "dump_program" => config.dump_program = path(),
                // Only a clear word takes the protection away.
                "protect_databases" => config.protect_databases = value.trim() != "false",
                _ => {
                    if let Some(index) = key
                        .strip_prefix("hotpath")
                        .and_then(|index| index.parse::<usize>().ok())
                        .filter(|index| *index < HOTPATH_COUNT)
                    {
                        config.hotpaths[index] = path();
                    }
                }
            }
        }
        config
    }

    pub fn serialize(&self) -> String {
        let mut output = String::from("# Salamander RS settings\n");
        let mut push_path = |key: &str, path: &Option<PathBuf>| {
            if let Some(text) = path.as_deref().and_then(line_text) {
                output.push_str(&format!("{key}={text}\n"));
            }
        };
        push_path("left_dir", &self.left_dir);
        push_path("right_dir", &self.right_dir);
        push_path("dump_program", &self.dump_program);
        for (index, hotpath) in self.hotpaths.iter().enumerate() {
            push_path(&format!("hotpath{index}"), hotpath);
        }
        output.push_str(&format!(
            "show_hidden={}\nwidth={}\nheight={}\nmaximized={}\npaned_position={}\n\
             column_ext={}\ncolumn_permissions={}\ncolumn_owner={}\nparent_entry={}\n\
             filter_anywhere={}\nupdate_check={}\nprotect_databases={}\n",
            self.show_hidden,
            self.width,
            self.height,
            self.maximized,
            self.paned_position,
            self.show_ext_column,
            self.show_permissions_column,
            self.show_owner_column,
            self.show_parent_entry,
            self.filter_anywhere,
            self.update_check,
            self.protect_databases,
        ));
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_all_fields() {
        let mut config = Config {
            left_dir: Some(PathBuf::from("/home/user/projekty")),
            right_dir: Some(PathBuf::from("/tmp/a=b")),
            show_hidden: true,
            width: 1600,
            height: 900,
            maximized: true,
            paned_position: 777,
            show_ext_column: true,
            show_permissions_column: false,
            show_owner_column: true,
            show_parent_entry: true,
            hotpaths: Default::default(),
            filter_anywhere: false,
            update_check: false,
            dump_program: Some(PathBuf::from("/opt/maria db/mariadb-dump")),
            protect_databases: false,
            unread: None,
        };
        config.hotpaths[1] = Some(PathBuf::from("/srv/data"));
        config.hotpaths[0] = Some(PathBuf::from("/etc"));
        assert_eq!(Config::parse(&config.serialize()), config);
    }

    #[test]
    fn check_for_updates_keeps_settings_of_another_instance() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("salamander-rs");
        Config::default().save_to(&dir).unwrap();
        // Both start with the same settings and the second one asks GitHub.
        let mut first = Config::load_from(&dir);
        let second = Config::load_from(&dir);
        first.update_check = false;
        first.save_to(&dir).unwrap();
        assert!(first.change_hotpath_in(&dir, 3, None, Some(PathBuf::from("/srv/data"))).unwrap());
        let check = UpdateCheck { time: 1_800_000_000, found: "0.8.1".to_owned() };
        check.save_to(&dir).unwrap();

        assert_eq!(Config::load_from(&dir), first);
        assert_ne!(second, first);
        // The first one does not have to ask again.
        assert_eq!(UpdateCheck::load_from(&dir), check);
        // And its settings do not lose the answer.
        first.save_to(&dir).unwrap();
        assert_eq!(UpdateCheck::load_from(&dir), check);
    }

    #[test]
    fn instances_do_not_lose_hot_paths_of_each_other() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("salamander-rs");
        let path = |text: &str| Some(PathBuf::from(text));
        let mut first = Config::load_from(&dir);
        let mut second = Config::load_from(&dir);

        // Another position than the one saved by the first instance meanwhile.
        assert!(first.change_hotpath_in(&dir, 1, None, path("/a")).unwrap());
        assert!(second.change_hotpath_in(&dir, 2, None, path("/b")).unwrap());
        let stored = Config::load_from(&dir);
        assert_eq!((&stored.hotpaths[1], &stored.hotpaths[2]), (&path("/a"), &path("/b")));

        // The same position: refused, and the second instance learns what is there.
        assert!(first.change_hotpath_in(&dir, 3, None, path("/first")).unwrap());
        assert!(!second.change_hotpath_in(&dir, 3, None, path("/second")).unwrap());
        assert_eq!(second.hotpaths[3], path("/first"));
        assert_eq!(Config::load_from(&dir).hotpaths[3], path("/first"));
        // After the user has confirmed it.
        assert!(second.change_hotpath_in(&dir, 3, Some(Path::new("/first")), path("/second")).unwrap());

        // Other settings, saved also when a window closes, return neither old paths nor removed ones.
        assert!(second.change_hotpath_in(&dir, 1, Some(Path::new("/a")), None).unwrap());
        first.show_hidden = true;
        first.save_to(&dir).unwrap();
        let stored = Config::load_from(&dir);
        assert!(stored.show_hidden);
        assert_eq!(stored.hotpaths[..4], [None, None, path("/b"), path("/second")]);
        // And a hot path does not return old settings.
        assert!(second.change_hotpath_in(&dir, 4, None, path("/c")).unwrap());
        assert!(Config::load_from(&dir).show_hidden);
    }

    #[test]
    fn unread_settings_are_not_replaced_by_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config");
        // A directory can be read as little as a file without permissions, even by root.
        fs::create_dir(&file).unwrap();
        let mut config = Config::load_from(temp.path());
        assert!(config.unread.is_some());
        fs::remove_dir(&file).unwrap();
        let text = "width=1500\nshow_hidden=true\nhotpath1=/srv\n";
        fs::write(&file, text).unwrap();
        assert!(config.save_to(temp.path()).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
        // A hot path goes to what is stored.
        assert!(config.change_hotpath_in(temp.path(), 2, None, Some(PathBuf::from("/x"))).unwrap());
        let stored = Config::load_from(temp.path());
        assert_eq!((stored.width, stored.show_hidden, stored.hotpaths[1].is_some()), (1500, true, true));
    }

    #[test]
    fn one_damaged_line_keeps_the_other_settings() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config");
        fs::write(&file, b"left_dir=/caf\xe9\nwidth=1500\nhotpath1=/srv\n").unwrap();
        let mut config = Config::load_from(temp.path());
        assert_eq!((config.left_dir.clone(), config.width), (None, 1500));
        config.save_to(temp.path()).unwrap();
        assert_eq!(Config::load_from(temp.path()).hotpaths[1], Some(PathBuf::from("/srv")));
        assert!(fs::read(temp.path().join("config.bak")).unwrap().starts_with(b"left_dir=/caf\xe9"));
    }

    #[test]
    fn hot_paths_saved_at_once_are_all_kept() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("salamander-rs");
        std::thread::scope(|scope| {
            for index in 0..HOTPATH_COUNT {
                let dir = &dir;
                scope.spawn(move || {
                    let path = PathBuf::from(format!("/{index}"));
                    assert!(Config::default().change_hotpath_in(dir, index, None, Some(path)).unwrap());
                });
            }
        });
        assert!(Config::load_from(&dir).hotpaths.iter().all(Option::is_some));
    }

    #[test]
    fn hot_path_that_cannot_be_stored_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        assert!(config.change_hotpath_in(temp.path(), 1, None, Some(PathBuf::from("/a\nb"))).is_err());
        assert_eq!(config, Config::default());
    }

    #[test]
    fn update_check_survives_garbage() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(UpdateCheck::load_from(temp.path()), UpdateCheck::default());
        fs::write(temp.path().join("update-check"), "x\ntime=abc\nfound= 0.8.1\r\n").unwrap();
        assert_eq!(UpdateCheck::load_from(temp.path()), UpdateCheck { time: 0, found: "0.8.1".to_owned() });
    }

    #[test]
    fn ignores_garbage_and_clamps_sizes() {
        let config = Config::parse("nonsense\nwidth=10\nhotpath42=/x\nheight=abc\n");
        assert_eq!(config.width, 400);
        assert_eq!(config.height, 700);
        assert!(config.hotpaths.iter().all(Option::is_none));
    }
}
