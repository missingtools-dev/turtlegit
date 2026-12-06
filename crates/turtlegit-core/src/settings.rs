//! Persistent user settings, stored as TOML in the XDG config directory
//! (`~/.config/turtlegit/settings.toml`).
//!
//! CONTRACT (frozen; implementation pending): the public items below are used by
//! `turtlegit-ui` and must keep their signatures.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::favorites::Favorite;
use crate::tabs::PaneTabsSetting;

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid settings file {path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("no config directory available (HOME not set?)")]
    NoConfigDir,
}

/// Window geometry remembered between runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowState {
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            width: 1100,
            height: 700,
            maximized: false,
        }
    }
}

/// Default of [`Settings::edit_size_limit_mb`].
pub const DEFAULT_EDIT_SIZE_LIMIT_MB: u64 = 20;

/// All user settings. Unknown keys are ignored and missing keys fall back to
/// defaults, so older/newer files keep loading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// External editor command used by F4. `None` = `$VISUAL`/`$EDITOR`, then `xdg-open`.
    pub editor: Option<String>,
    pub show_hidden: bool,
    pub window: WindowState,
    pub left_path: Option<PathBuf>,
    pub right_path: Option<PathBuf>,
    /// Per-pane view options (sort, hidden files), restored at start.
    pub left_view: PaneViewState,
    pub right_view: PaneViewState,
    /// Open tabs per pane (empty in files written before tabs existed: the pane then
    /// starts with one tab from `*_path` / `*_view`).
    pub left_tabs: PaneTabsSetting,
    pub right_tabs: PaneTabsSetting,
    /// Show git status overlays (coloured names, dots) in the panes.
    pub git_overlays: bool,
    /// Colour theme: `system` (default), `light` or `dark`.
    pub theme: String,
    /// Terminal command prefix for the command line, e.g. `xterm -e`. `None` = auto-detect.
    pub terminal: Option<String>,
    /// Keep the terminal window open after a command line command finishes (default: yes).
    pub terminal_keep_open: bool,
    /// Default mode of the Pull dialog: `ff-only` (default), `merge` or `rebase`.
    pub pull_mode: String,
    /// Copy / Move keep owner and permissions (default for the dialog and for Ctrl+V; the dialog's
    /// check box overrides it for one operation). Default true; old files without the key load as true.
    pub transfer_keep_attrs: bool,
    /// Properties (Alt+Enter) opens the desktop's own properties window when the desktop has one
    /// (falling back to the built-in dialog if it cannot be opened). Default false: built-in dialog.
    pub system_properties: bool,
    /// F4 asks before opening a file larger than this many MiB in a text editor
    /// (default 20; 0 = never ask).
    pub edit_size_limit_mb: u64,
    /// Favourite directories (star menu of each pane), in insertion order.
    pub favorites: Vec<Favorite>,
    /// Path of the 7-Zip program (`7z`, `7zz`, `7za`); empty = search the PATH.
    pub archive_7z: String,
    /// Path of the `unrar` program; empty = search the PATH.
    pub archive_unrar: String,
    /// Saved SFTP connections (host, user, port, start folder; never a password).
    pub sftp_connections: Vec<crate::sftp::SavedConnection>,
}

/// Pull mode names accepted in `Settings::pull_mode`, in the order of the dialog's list
/// (index 0 merge, 1 rebase, 2 fast-forward only).
pub const PULL_MODES: [&str; 3] = ["merge", "rebase", "ff-only"];

impl Settings {
    /// Index of the preferred pull mode in [`PULL_MODES`]; unknown values mean fast-forward only.
    pub fn pull_mode_index(&self) -> usize {
        PULL_MODES
            .iter()
            .position(|m| *m == self.pull_mode)
            .unwrap_or(2)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            editor: None,
            show_hidden: false,
            window: WindowState::default(),
            left_path: None,
            right_path: None,
            left_view: PaneViewState::default(),
            right_view: PaneViewState::default(),
            left_tabs: PaneTabsSetting::default(),
            right_tabs: PaneTabsSetting::default(),
            git_overlays: true,
            theme: "system".into(),
            terminal: None,
            terminal_keep_open: true,
            pull_mode: "ff-only".into(),
            transfer_keep_attrs: true,
            system_properties: false,
            edit_size_limit_mb: DEFAULT_EDIT_SIZE_LIMIT_MB,
            favorites: Vec::new(),
            archive_7z: String::new(),
            archive_unrar: String::new(),
            sftp_connections: Vec::new(),
        }
    }
}

/// View options of one pane. `sort` is one of `name`, `ext`, `size`, `modified`
/// (unknown values fall back to `name`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneViewState {
    pub show_hidden: bool,
    pub sort: String,
    pub ascending: bool,
}

impl Default for PaneViewState {
    fn default() -> Self {
        Self {
            show_hidden: false,
            sort: "name".into(),
            ascending: true,
        }
    }
}

const FILE_NAME: &str = "settings.toml";
const HEADER: &str = "# TurtleGIT settings (rewritten on exit; unknown keys are dropped)\n";

/// `~/.config/turtlegit` (XDG), or `None` when no home directory can be found.
pub fn config_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "turtlegit").map(|d| d.config_dir().to_path_buf())
}

fn default_path() -> Result<PathBuf, SettingsError> {
    config_dir()
        .map(|d| d.join(FILE_NAME))
        .ok_or(SettingsError::NoConfigDir)
}

impl Settings {
    /// Load from the default location. Never fails: a missing file yields defaults;
    /// a corrupt file is renamed to `settings.toml.bad` (best effort), a warning is
    /// logged via `tracing`, and defaults are returned.
    pub fn load() -> Settings {
        match default_path() {
            Ok(path) => Self::load_or_default(&path),
            Err(e) => {
                tracing::warn!("{e}; using default settings");
                Settings::default()
            }
        }
    }

    /// Lenient load from an explicit path; see [`Settings::load`].
    fn load_or_default(path: &Path) -> Settings {
        match Self::load_from(path) {
            Ok(s) => s,
            Err(SettingsError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                Settings::default()
            }
            Err(e @ SettingsError::Parse { .. }) => {
                let mut bad = path.as_os_str().to_owned();
                bad.push(".bad");
                match std::fs::rename(path, PathBuf::from(&bad)) {
                    Ok(()) => tracing::warn!("{e}; moved to {bad:?}, using defaults"),
                    Err(re) => tracing::warn!("{e}; could not back it up ({re}), using defaults"),
                }
                Settings::default()
            }
            Err(e) => {
                tracing::warn!("{e}; using default settings");
                Settings::default()
            }
        }
    }

    /// Strict load from an explicit path. A missing file is an `Io` error.
    pub fn load_from(path: &Path) -> Result<Settings, SettingsError> {
        let text = std::fs::read_to_string(path).map_err(|source| {
            // Non-UTF-8 content surfaces as InvalidData; treat it as corrupt.
            if source.kind() == std::io::ErrorKind::InvalidData {
                SettingsError::Parse {
                    path: path.to_path_buf(),
                    message: source.to_string(),
                }
            } else {
                SettingsError::Io {
                    path: path.to_path_buf(),
                    source,
                }
            }
        })?;
        toml::from_str(&text).map_err(|e| SettingsError::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })
    }

    /// Save to the default location (creating the directory), atomically.
    pub fn save(&self) -> Result<(), SettingsError> {
        self.save_to(&default_path()?)
    }

    /// Save to an explicit path (creating parent directories), atomically
    /// (write temp file in the same directory, then rename).
    pub fn save_to(&self, path: &Path) -> Result<(), SettingsError> {
        let io = |source: std::io::Error| SettingsError::Io {
            path: path.to_path_buf(),
            source,
        };
        let body = toml::to_string_pretty(self).map_err(|e| {
            io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                e.to_string(),
            ))
        })?;
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        std::fs::create_dir_all(dir).map_err(io)?;
        let mut tmp_name = path.file_name().unwrap_or_default().to_owned();
        tmp_name.push(format!(".tmp{}", std::process::id()));
        let tmp = dir.join(tmp_name);
        let result = std::fs::write(&tmp, format!("{HEADER}{body}"))
            .and_then(|()| std::fs::rename(&tmp, path));
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(io(e));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn pull_mode_defaults_to_fast_forward_only() {
        let s = Settings::default();
        assert_eq!(s.pull_mode, "ff-only");
        assert_eq!(s.pull_mode_index(), 2);
        let s = Settings {
            pull_mode: "rebase".into(),
            ..Default::default()
        };
        assert_eq!(s.pull_mode_index(), 1);
        let s = Settings {
            pull_mode: "bogus".into(),
            ..Default::default()
        };
        assert_eq!(s.pull_mode_index(), 2);
    }

    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn tmp_dir(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "turtlegit-settings-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn git_overlays_default_on_and_round_trips() {
        assert!(Settings::default().git_overlays);
        let d = tmp_dir("ov");
        let p = d.join(FILE_NAME);
        std::fs::write(&p, "show_hidden = true\n").unwrap();
        assert!(Settings::load_or_default(&p).git_overlays);
        std::fs::write(&p, "git_overlays = false\n").unwrap();
        assert!(!Settings::load_or_default(&p).git_overlays);
    }

    #[test]
    fn round_trip() {
        let d = tmp_dir("rt");
        let p = d.join(FILE_NAME);
        let s = Settings {
            editor: Some("kate".into()),
            show_hidden: true,
            window: WindowState {
                width: 800,
                height: 600,
                maximized: true,
            },
            left_path: Some("/tmp/a b".into()),
            right_path: Some("/home/x/é".into()),
            right_view: PaneViewState {
                show_hidden: true,
                sort: "size".into(),
                ascending: false,
            },
            ..Settings::default()
        };
        s.save_to(&p).unwrap();
        assert_eq!(Settings::load_from(&p).unwrap(), s);
    }

    #[test]
    fn tabs_round_trip_and_old_files_have_none() {
        use crate::tabs::{PaneTabsSetting, TabSetting};
        let d = tmp_dir("tabs");
        let p = d.join(FILE_NAME);
        std::fs::write(&p, "left_path = \"/tmp\"\n").unwrap();
        let old = Settings::load_from(&p).unwrap();
        assert!(old.left_tabs.tabs.is_empty() && old.right_tabs.tabs.is_empty());
        let s = Settings {
            left_tabs: PaneTabsSetting {
                tabs: vec![
                    TabSetting {
                        path: "/a".into(),
                        view: PaneViewState::default(),
                    },
                    TabSetting {
                        path: "/b c".into(),
                        view: PaneViewState {
                            show_hidden: true,
                            sort: "size".into(),
                            ascending: false,
                        },
                    },
                ],
                active: 1,
            },
            ..Settings::default()
        };
        s.save_to(&p).unwrap();
        assert_eq!(Settings::load_from(&p).unwrap(), s);
    }

    #[test]
    fn missing_file() {
        let d = tmp_dir("missing");
        let p = d.join(FILE_NAME);
        assert!(matches!(
            Settings::load_from(&p),
            Err(SettingsError::Io { .. })
        ));
        assert_eq!(Settings::load_or_default(&p), Settings::default());
    }

    #[test]
    fn partial_file_fills_defaults() {
        let d = tmp_dir("partial");
        let p = d.join(FILE_NAME);
        std::fs::write(&p, "show_hidden = true\n[window]\nwidth = 5\n").unwrap();
        let s = Settings::load_from(&p).unwrap();
        assert!(s.show_hidden);
        assert_eq!(s.window.width, 5);
        assert_eq!(s.window.height, WindowState::default().height);
        assert_eq!(s.editor, None);
    }

    #[test]
    fn unknown_keys_ignored() {
        let d = tmp_dir("unknown");
        let p = d.join(FILE_NAME);
        std::fs::write(&p, "future = 1\nshow_hidden = true\n[x]\ny = 2\n").unwrap();
        assert!(Settings::load_from(&p).unwrap().show_hidden);
    }

    #[test]
    fn corrupt_file_is_renamed_and_defaults_returned() {
        let d = tmp_dir("corrupt");
        let p = d.join(FILE_NAME);
        std::fs::write(&p, "this is = = not toml [").unwrap();
        assert!(matches!(
            Settings::load_from(&p),
            Err(SettingsError::Parse { .. })
        ));
        assert_eq!(Settings::load_or_default(&p), Settings::default());
        assert!(!p.exists());
        let bad = d.join("settings.toml.bad");
        assert_eq!(
            std::fs::read_to_string(bad).unwrap(),
            "this is = = not toml ["
        );
    }

    #[test]
    fn wrong_type_is_parse_error() {
        let d = tmp_dir("type");
        let p = d.join(FILE_NAME);
        std::fs::write(&p, "show_hidden = \"yes\"\n").unwrap();
        assert!(matches!(
            Settings::load_from(&p),
            Err(SettingsError::Parse { .. })
        ));
    }

    #[test]
    fn atomic_save_leaves_no_temp_file_and_overwrites() {
        let d = tmp_dir("atomic");
        let p = d.join(FILE_NAME);
        Settings::default().save_to(&p).unwrap();
        let s = Settings {
            show_hidden: true,
            ..Settings::default()
        };
        s.save_to(&p).unwrap();
        assert_eq!(Settings::load_from(&p).unwrap(), s);
        let names: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(FILE_NAME)]);
    }

    #[test]
    fn save_creates_parent_dirs() {
        let d = tmp_dir("parents");
        let p = d.join("a").join("b").join(FILE_NAME);
        Settings::default().save_to(&p).unwrap();
        assert!(p.is_file());
    }

    #[test]
    fn save_to_unwritable_target_is_io_error_without_temp() {
        let d = tmp_dir("ioerr");
        let p = d.join(FILE_NAME);
        std::fs::create_dir(&p).unwrap(); // rename file over a directory fails
        let r = Settings::default().save_to(&p);
        assert!(matches!(r, Err(SettingsError::Io { .. })));
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
    }

    #[test]
    fn paths_with_special_characters_round_trip() {
        let d = tmp_dir("paths");
        let p = d.join(FILE_NAME);
        let s = Settings {
            left_path: Some(PathBuf::from("/tmp/quote\"back\\slash 'x' ünï\tcode")),
            right_path: Some(PathBuf::from("/tmp/日本語/[dir]")),
            ..Settings::default()
        };
        s.save_to(&p).unwrap();
        assert_eq!(Settings::load_from(&p).unwrap(), s);
    }
}
