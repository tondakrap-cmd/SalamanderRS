//! Persistent settings in `~/.config/salamander-rs/config` as simple `key=value` lines.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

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
        }
    }
}

fn config_dir() -> PathBuf {
    gtk::glib::user_config_dir().join("salamander-rs")
}

/// Replaces a file in `dir`, through a temporary one so that a crash never leaves it truncated.
fn replace(dir: &Path, name: &str, text: &str) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join(name);
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, text)?;
    fs::rename(temporary, path)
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
        replace(dir, Self::FILE, &format!("time={}\nfound={}\n", self.time, self.found))
    }
}

impl Config {
    pub fn load() -> Config {
        Config::load_from(&config_dir())
    }

    fn load_from(dir: &Path) -> Config {
        fs::read_to_string(dir.join("config"))
            .map(|text| Config::parse(&text))
            .unwrap_or_default()
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_to(&config_dir())
    }

    fn save_to(&self, dir: &Path) -> io::Result<()> {
        replace(dir, "config", &self.serialize())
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
            // Paths with newlines cannot be represented in this line format.
            if let Some(text) = path.as_deref().and_then(Path::to_str) {
                if !text.contains('\n') {
                    output.push_str(&format!("{key}={text}\n"));
                }
            }
        };
        push_path("left_dir", &self.left_dir);
        push_path("right_dir", &self.right_dir);
        for (index, hotpath) in self.hotpaths.iter().enumerate() {
            push_path(&format!("hotpath{index}"), hotpath);
        }
        output.push_str(&format!(
            "show_hidden={}\nwidth={}\nheight={}\nmaximized={}\npaned_position={}\n\
             column_ext={}\ncolumn_permissions={}\ncolumn_owner={}\nparent_entry={}\n\
             filter_anywhere={}\nupdate_check={}\n",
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
        first.hotpaths[3] = Some(PathBuf::from("/srv/data"));
        first.save_to(&dir).unwrap();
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
