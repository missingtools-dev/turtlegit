//! Tab list model of a pane (Total Commander style tabs): an ordered list with
//! one active tab, plus tab titles and the persisted form. Generic over what a
//! tab holds, so it has no UI or file system dependency.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::settings::PaneViewState;

/// Ordered tabs with exactly one active tab. Never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabList<T> {
    items: Vec<T>,
    active: usize,
}

impl<T> TabList<T> {
    pub fn new(first: T) -> Self {
        Self {
            items: vec![first],
            active: 0,
        }
    }

    /// Build from items; `None` when `items` is empty. `active` is clamped.
    pub fn from_items(items: Vec<T>, active: usize) -> Option<Self> {
        if items.is_empty() {
            return None;
        }
        let active = active.min(items.len() - 1);
        Some(Self { items, active })
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Always false (a list keeps at least one tab); here for API completeness.
    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn items(&self) -> &[T] {
        &self.items
    }

    pub fn items_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.items.iter_mut()
    }

    pub fn get(&self, i: usize) -> Option<&T> {
        self.items.get(i)
    }

    pub fn get_mut(&mut self, i: usize) -> Option<&mut T> {
        self.items.get_mut(i)
    }

    pub fn active(&self) -> &T {
        &self.items[self.active]
    }

    pub fn active_mut(&mut self) -> &mut T {
        &mut self.items[self.active]
    }

    /// Insert `item` right after the active tab and activate it; returns its index.
    pub fn open_after_active(&mut self, item: T) -> usize {
        let at = self.active + 1;
        self.items.insert(at, item);
        self.active = at;
        at
    }

    /// Make tab `i` active. False when out of range.
    pub fn activate(&mut self, i: usize) -> bool {
        if i < self.items.len() {
            self.active = i;
            true
        } else {
            false
        }
    }

    /// Index after `active` (wraps).
    pub fn next_index(&self) -> usize {
        (self.active + 1) % self.items.len()
    }

    /// Index before `active` (wraps).
    pub fn prev_index(&self) -> usize {
        (self.active + self.items.len() - 1) % self.items.len()
    }

    /// Remove tab `i`; `None` (nothing changes) for the last remaining tab or an
    /// out-of-range index. Closing the active tab activates its right neighbour,
    /// or the left one when it was the last; closing another keeps the active tab.
    pub fn close(&mut self, i: usize) -> Option<T> {
        if self.items.len() <= 1 || i >= self.items.len() {
            return None;
        }
        let removed = self.items.remove(i);
        if i < self.active {
            self.active -= 1;
        } else if self.active >= self.items.len() {
            self.active = self.items.len() - 1;
        }
        Some(removed)
    }

    /// Move tab `from` to position `to`; the active tab stays the same tab.
    pub fn move_tab(&mut self, from: usize, to: usize) -> bool {
        let n = self.items.len();
        if from >= n || to >= n {
            return false;
        }
        if from == to {
            return true;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        if self.active == from {
            self.active = to;
        } else if from < self.active && to >= self.active {
            self.active -= 1;
        } else if from > self.active && to <= self.active {
            self.active += 1;
        }
        true
    }
}

/// Longest tab title in characters before it is shortened.
pub const TAB_TITLE_MAX: usize = 18;

/// Title of a tab showing `dir`: the folder name (`/` for the root), shortened in the
/// middle with an ellipsis when longer than `max` characters.
pub fn tab_title(dir: &Path, max: usize) -> String {
    let name = match dir.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None => "/".to_owned(),
    };
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max || max < 4 {
        return name;
    }
    let keep = max - 1;
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push('\u{2026}');
    out.extend(&chars[chars.len() - tail..]);
    out
}

/// One tab as stored in the settings file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabSetting {
    pub path: PathBuf,
    pub view: PaneViewState,
}

impl Default for TabSetting {
    fn default() -> Self {
        Self {
            path: PathBuf::from("/"),
            view: PaneViewState::default(),
        }
    }
}

/// The remembered tabs of one pane (empty `tabs` = nothing stored, e.g. an old file).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneTabsSetting {
    pub tabs: Vec<TabSetting>,
    pub active: usize,
}

impl PaneTabsSetting {
    /// Keep only tabs whose directory still exists (`exists` is injectable for tests)
    /// and re-point `active` at the same tab (or the nearest survivor).
    pub fn pruned(&self, exists: impl Fn(&Path) -> bool) -> PaneTabsSetting {
        let mut tabs = Vec::new();
        let mut active = 0;
        for (i, t) in self.tabs.iter().enumerate() {
            if exists(&t.path) {
                if i <= self.active {
                    active = tabs.len();
                }
                tabs.push(t.clone());
            }
        }
        PaneTabsSetting { tabs, active }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(n: usize, active: usize) -> TabList<usize> {
        TabList::from_items((0..n).collect(), active).unwrap()
    }

    #[test]
    fn open_inserts_after_active_and_activates() {
        let mut l = list(3, 0);
        assert_eq!(l.open_after_active(10), 1);
        assert_eq!(l.items(), &[0, 10, 1, 2]);
        assert_eq!(*l.active(), 10);
    }

    #[test]
    fn close_rules() {
        let mut l = list(3, 1);
        assert_eq!(l.close(0), Some(0)); // before active: active follows
        assert_eq!((l.active_index(), *l.active()), (0, 1));
        let mut l = list(3, 2);
        assert_eq!(l.close(2), Some(2)); // last active: left neighbour
        assert_eq!(*l.active(), 1);
        let mut l = list(3, 0);
        assert_eq!(l.close(0), Some(0)); // active: right neighbour
        assert_eq!(*l.active(), 1);
        let mut l = list(3, 0);
        assert_eq!(l.close(2), Some(2)); // other tab: active unchanged
        assert_eq!(*l.active(), 0);
        assert_eq!(l.close(9), None);
    }

    #[test]
    fn never_closes_last_tab() {
        let mut l = TabList::new('a');
        assert_eq!(l.close(0), None);
        assert_eq!(l.len(), 1);
        assert!(TabList::<u8>::from_items(vec![], 0).is_none());
    }

    #[test]
    fn next_prev_wrap() {
        let mut l = list(3, 2);
        assert_eq!(l.next_index(), 0);
        l.activate(0);
        assert_eq!(l.prev_index(), 2);
        assert!(!l.activate(3));
        let one = TabList::new(1);
        assert_eq!((one.next_index(), one.prev_index()), (0, 0));
    }

    #[test]
    fn move_keeps_active_tab() {
        let mut l = list(4, 1);
        assert!(l.move_tab(1, 3));
        assert_eq!((l.items(), *l.active()), (&[0, 2, 3, 1][..], 1));
        let mut l = list(4, 2);
        assert!(l.move_tab(0, 3));
        assert_eq!(*l.active(), 2);
        let mut l = list(4, 2);
        assert!(l.move_tab(3, 0));
        assert_eq!(*l.active(), 2);
        assert!(!l.move_tab(0, 4));
    }

    #[test]
    fn titles() {
        assert_eq!(tab_title(Path::new("/"), 18), "/");
        assert_eq!(tab_title(Path::new("/home/a/docs"), 18), "docs");
        assert_eq!(tab_title(Path::new("/x/short"), 5), "short");
        let t = tab_title(Path::new("/x/a_very_long_directory_name"), 10);
        assert_eq!(t.chars().count(), 10);
        assert!(t.contains('\u{2026}'));
        assert!(t.starts_with("a_ver") && t.ends_with("name"));
    }

    #[test]
    fn prune_drops_missing_and_keeps_active() {
        let s = PaneTabsSetting {
            tabs: ["/a", "/b", "/c"]
                .iter()
                .map(|p| TabSetting {
                    path: (*p).into(),
                    view: PaneViewState::default(),
                })
                .collect(),
            active: 2,
        };
        let p = s.pruned(|p| p != Path::new("/b"));
        assert_eq!(p.tabs.len(), 2);
        assert_eq!(p.active, 1);
        let p = s.pruned(|p| p == Path::new("/a"));
        assert_eq!((p.tabs.len(), p.active), (1, 0));
        let p = s.pruned(|_| false);
        assert!(p.tabs.is_empty());
    }
}
