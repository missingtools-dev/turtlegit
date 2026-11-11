//! Favourite directories: the list behind the star button of each pane.
//!
//! The list is stored in `Settings::favorites` (insertion order). Everything here is pure
//! logic on `Vec<Favorite>` so it can be tested without a UI: validation, duplicate check,
//! add / update / remove / move and the label shown in the menu.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::navigation::{expand_path, PathInputError};

/// One favourite directory. `nickname` may be empty (the menu then shows the path).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Favorite {
    /// Absolute path, normalised, no trailing slash (except `/`).
    pub path: String,
    pub nickname: String,
}

impl Favorite {
    /// The text shown for this favourite: the nickname, else the full path.
    pub fn label(&self) -> &str {
        let nick = self.nickname.trim();
        if nick.is_empty() {
            &self.path
        } else {
            nick
        }
    }

    /// [`Favorite::label`] limited to `max` characters; long text is cut in the middle.
    pub fn menu_label(&self, max: usize) -> String {
        elide_middle(self.label(), max)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FavoriteError {
    #[error("the path is empty")]
    Empty,
    #[error("the path must be absolute (or start with ~)")]
    NotAbsolute,
    #[error("{0}")]
    Path(PathInputError),
    #[error("{0} is already a favorite")]
    Duplicate(String),
    #[error("no such favorite")]
    NoSuchEntry,
}

/// Result of [`add_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddOutcome {
    Added,
    AlreadyThere,
}

/// Turn text typed by the user into the stored form: `~` expanded, absolute, normalised.
pub fn normalize_input(input: &str, home: Option<&Path>) -> Result<String, FavoriteError> {
    let t = input.trim();
    if t.is_empty() {
        return Err(FavoriteError::Empty);
    }
    if !t.starts_with('~') && !Path::new(t).is_absolute() {
        return Err(FavoriteError::NotAbsolute);
    }
    let p = expand_path(t, Path::new("/"), home).map_err(|e| match e {
        PathInputError::Empty => FavoriteError::Empty,
        other => FavoriteError::Path(other),
    })?;
    Ok(p.to_string_lossy().into_owned())
}

fn position(list: &[Favorite], path: &str) -> Option<usize> {
    list.iter().position(|f| f.path == path)
}

/// Add a favourite from user input. Refused when the path is invalid or already listed.
/// Returns the index of the new entry.
pub fn add(
    list: &mut Vec<Favorite>,
    path: &str,
    nickname: &str,
    home: Option<&Path>,
) -> Result<usize, FavoriteError> {
    let path = normalize_input(path, home)?;
    if position(list, &path).is_some() {
        return Err(FavoriteError::Duplicate(path));
    }
    list.push(Favorite {
        path,
        nickname: nickname.trim().to_owned(),
    });
    Ok(list.len() - 1)
}

/// Add the directory shown in a pane, with an empty nickname (no duplicates).
pub fn add_dir(list: &mut Vec<Favorite>, dir: &Path) -> AddOutcome {
    let path = crate::navigation::normalize(dir)
        .to_string_lossy()
        .into_owned();
    if position(list, &path).is_some() {
        return AddOutcome::AlreadyThere;
    }
    list.push(Favorite {
        path,
        nickname: String::new(),
    });
    AddOutcome::Added
}

/// Change path and nickname of entry `index`; the new path may not equal another entry's.
pub fn update(
    list: &mut [Favorite],
    index: usize,
    path: &str,
    nickname: &str,
    home: Option<&Path>,
) -> Result<(), FavoriteError> {
    if index >= list.len() {
        return Err(FavoriteError::NoSuchEntry);
    }
    let path = normalize_input(path, home)?;
    if position(list, &path).is_some_and(|i| i != index) {
        return Err(FavoriteError::Duplicate(path));
    }
    list[index] = Favorite {
        path,
        nickname: nickname.trim().to_owned(),
    };
    Ok(())
}

/// Remove entry `index`.
pub fn remove(list: &mut Vec<Favorite>, index: usize) -> Result<Favorite, FavoriteError> {
    if index >= list.len() {
        return Err(FavoriteError::NoSuchEntry);
    }
    Ok(list.remove(index))
}

/// Swap entry `index` with its neighbour (`up` = towards the start). Returns the new
/// index, or `None` when it cannot move.
pub fn move_entry(list: &mut [Favorite], index: usize, up: bool) -> Option<usize> {
    let to = if up { index.checked_sub(1)? } else { index + 1 };
    if index >= list.len() || to >= list.len() {
        return None;
    }
    list.swap(index, to);
    Some(to)
}

/// Shorten `s` to at most `max` characters by replacing the middle with `...`.
pub fn elide_middle(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max || max <= 3 {
        return s.to_owned();
    }
    let keep = max - 3;
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let h: String = s.chars().take(head).collect();
    let t: String = s.chars().skip(n - tail).collect();
    format!("{h}...{t}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn home() -> Option<PathBuf> {
        Some(PathBuf::from("/home/u"))
    }

    #[test]
    fn normalize_expands_tilde_and_requires_absolute() {
        let h = home();
        assert_eq!(normalize_input("~", h.as_deref()).unwrap(), "/home/u");
        assert_eq!(
            normalize_input(" ~/docs/ ", h.as_deref()).unwrap(),
            "/home/u/docs"
        );
        assert_eq!(normalize_input("/a/b/../c/", None).unwrap(), "/a/c");
        assert_eq!(normalize_input("/", None).unwrap(), "/");
        assert_eq!(normalize_input("", None), Err(FavoriteError::Empty));
        assert_eq!(normalize_input("   ", None), Err(FavoriteError::Empty));
        assert_eq!(
            normalize_input("rel/dir", None),
            Err(FavoriteError::NotAbsolute)
        );
        assert!(matches!(
            normalize_input("~bob/x", None),
            Err(FavoriteError::Path(_))
        ));
        assert!(matches!(
            normalize_input("~", None),
            Err(FavoriteError::Path(PathInputError::NoHome))
        ));
    }

    #[test]
    fn add_refuses_duplicates_and_keeps_order() {
        let mut l = Vec::new();
        assert_eq!(add(&mut l, "/b", " Bee ", None), Ok(0));
        assert_eq!(add(&mut l, "/a", "", None), Ok(1));
        assert_eq!(
            add(&mut l, "/b/", "again", None),
            Err(FavoriteError::Duplicate("/b".into()))
        );
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].nickname, "Bee");
        assert_eq!(l[1].path, "/a");
    }

    #[test]
    fn add_dir_reports_existing() {
        let mut l = Vec::new();
        assert_eq!(add_dir(&mut l, Path::new("/x/y")), AddOutcome::Added);
        assert_eq!(l[0].nickname, "");
        assert_eq!(add_dir(&mut l, Path::new("/x/y")), AddOutcome::AlreadyThere);
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn update_checks_other_entries_only() {
        let mut l = Vec::new();
        add(&mut l, "/a", "", None).unwrap();
        add(&mut l, "/b", "B", None).unwrap();
        // same path as itself is fine (nickname change)
        update(&mut l, 1, "/b", "Bravo", None).unwrap();
        assert_eq!(l[1].nickname, "Bravo");
        assert_eq!(
            update(&mut l, 1, "/a", "x", None),
            Err(FavoriteError::Duplicate("/a".into()))
        );
        assert_eq!(l[1].path, "/b", "refused update changes nothing");
        update(&mut l, 0, "/c", "", None).unwrap();
        assert_eq!(l[0].path, "/c");
        assert_eq!(
            update(&mut l, 5, "/z", "", None),
            Err(FavoriteError::NoSuchEntry)
        );
        assert_eq!(update(&mut l, 0, "", "", None), Err(FavoriteError::Empty));
    }

    #[test]
    fn remove_and_move() {
        let mut l = Vec::new();
        for p in ["/a", "/b", "/c"] {
            add(&mut l, p, "", None).unwrap();
        }
        assert_eq!(move_entry(&mut l, 0, true), None);
        assert_eq!(move_entry(&mut l, 2, false), None);
        assert_eq!(move_entry(&mut l, 2, true), Some(1));
        assert_eq!(l[1].path, "/c");
        assert_eq!(remove(&mut l, 1).unwrap().path, "/c");
        assert_eq!(l.len(), 2);
        assert_eq!(remove(&mut l, 9), Err(FavoriteError::NoSuchEntry));
    }

    #[test]
    fn label_prefers_nickname() {
        let f = Favorite {
            path: "/some/dir".into(),
            nickname: "".into(),
        };
        assert_eq!(f.label(), "/some/dir");
        let f = Favorite {
            nickname: "Work".into(),
            ..f
        };
        assert_eq!(f.label(), "Work");
    }

    #[test]
    fn elide_middle_keeps_both_ends() {
        assert_eq!(elide_middle("short", 10), "short");
        let e = elide_middle("/home/user/projects/very/long/path/name", 20);
        assert_eq!(e.chars().count(), 20);
        assert!(e.starts_with("/home/u") && e.ends_with("/name") && e.contains("..."));
        assert_eq!(elide_middle("äöüäöüäöüäöü", 7).chars().count(), 7);
    }

    #[test]
    fn settings_round_trip_and_old_files_load() {
        let mut s = crate::settings::Settings::default();
        assert!(s.favorites.is_empty());
        add(&mut s.favorites, "/x", "X", None).unwrap();
        let text = toml::to_string_pretty(&s).unwrap();
        let back: crate::settings::Settings = toml::from_str(&text).unwrap();
        assert_eq!(back.favorites, s.favorites);
        let old: crate::settings::Settings = toml::from_str("show_hidden = true\n").unwrap();
        assert!(old.favorites.is_empty());
    }
}
