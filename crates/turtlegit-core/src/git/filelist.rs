//! Pure state of the checkable changed-files list used by the commit, revert, stash...
//! dialogs (UI: `widgets/filelist.rs` + `ui/widgets/filelist.slint`).
//!
//! ```ignore
//! let mut list = FileListState::from_status(&parsed_status.entries);
//! list.set_filter("src/");            // case-insensitive substring; empty = show all
//! list.select(SelectPreset::Changed); // acts on the *visible* (filtered) rows
//! list.toggle(3);                     // 3 = visible row index
//! let paths = list.checked_paths();   // repo-relative, every checked item (even if filtered out)
//! list.counts_text();                 // "12 of 40 selected"
//! ```
//!
//! Row indices in this API are *visible* indices (after filtering). `all_*` methods address
//! the underlying list.

use std::path::{Path, PathBuf};

use super::parse_status::StatusEntry;
use super::status::FileStatus;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileItem {
    /// Repo-relative path (collapsed untracked directories keep their trailing `/`).
    pub path: PathBuf,
    pub orig_path: Option<PathBuf>,
    pub status: FileStatus,
    pub staged: bool,
    pub unstaged: bool,
    pub checked: bool,
}

impl FileItem {
    /// `(directory incl. trailing slash, file name)`; directory is empty for top-level files.
    pub fn split_path(&self) -> (String, String) {
        split_path(&self.path)
    }
}

pub fn split_path(path: &Path) -> (String, String) {
    let s = path.to_string_lossy();
    let trimmed = s.strip_suffix('/').unwrap_or(&s);
    let suffix = if s.ends_with('/') { "/" } else { "" };
    match trimmed.rfind('/') {
        Some(i) => (
            trimmed[..=i].to_string(),
            format!("{}{suffix}", &trimmed[i + 1..]),
        ),
        None => (String::new(), format!("{trimmed}{suffix}")),
    }
}

/// One-letter label for a status (`M A D R ? U`, `!` ignored, space unmodified).
pub fn status_letter(s: FileStatus) -> char {
    match s {
        FileStatus::Modified => 'M',
        FileStatus::Added => 'A',
        FileStatus::Deleted => 'D',
        FileStatus::Renamed => 'R',
        FileStatus::Untracked => '?',
        FileStatus::Conflicted => 'U',
        FileStatus::Ignored => '!',
        FileStatus::Unmodified => ' ',
    }
}

/// Integer code shared with the Slint widget (`FileRow.status`).
pub fn status_code(s: FileStatus) -> i32 {
    match s {
        FileStatus::Unmodified => 0,
        FileStatus::Modified => 1,
        FileStatus::Added => 2,
        FileStatus::Deleted => 3,
        FileStatus::Renamed => 4,
        FileStatus::Untracked => 5,
        FileStatus::Conflicted => 6,
        FileStatus::Ignored => 7,
    }
}

/// Header buttons of the widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectPreset {
    All,
    None,
    Invert,
    /// Everything git already tracks (no untracked files): the usual "commit" selection.
    Changed,
    Untracked,
}

#[derive(Debug, Clone, Default)]
pub struct FileListState {
    items: Vec<FileItem>,
    /// Indices into `items` of rows passing the filter, in display order.
    visible: Vec<usize>,
    filter: String,
    /// Visible index of the keyboard cursor.
    cursor: Option<usize>,
}

impl FileListState {
    /// Build from porcelain entries: ignored entries are dropped, items sorted by path
    /// (case-insensitive). Tracked changes start checked, untracked ones unchecked.
    pub fn from_status(entries: &[StatusEntry]) -> Self {
        let items = entries
            .iter()
            .filter(|e| e.file_status() != FileStatus::Ignored)
            .map(|e| {
                let status = e.file_status();
                FileItem {
                    path: e.path.clone(),
                    orig_path: e.orig_path.clone(),
                    status,
                    staged: e.is_staged(),
                    unstaged: e.is_unstaged(),
                    checked: !matches!(status, FileStatus::Untracked),
                }
            })
            .collect();
        Self::from_items(items)
    }

    /// Build from ready items (sorted by path).
    pub fn from_items(mut items: Vec<FileItem>) -> Self {
        items.sort_by_cached_key(|i| i.path.to_string_lossy().to_lowercase());
        let mut s = Self {
            items,
            ..Self::default()
        };
        s.refilter();
        s
    }

    fn refilter(&mut self) {
        let words: Vec<String> = self
            .filter
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.visible = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                words.is_empty() || {
                    let p = it.path.to_string_lossy().to_lowercase();
                    words.iter().all(|w| p.contains(w.as_str()))
                }
            })
            .map(|(i, _)| i)
            .collect();
        self.cursor = match self.cursor {
            _ if self.visible.is_empty() => None,
            Some(c) => Some(c.min(self.visible.len() - 1)),
            None => Some(0),
        };
    }

    /// Show only paths containing every whitespace-separated word (case-insensitive).
    pub fn set_filter(&mut self, filter: &str) {
        self.filter = filter.to_string();
        self.refilter();
    }
    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn total(&self) -> usize {
        self.items.len()
    }
    pub fn visible_len(&self) -> usize {
        self.visible.len()
    }
    pub fn all_items(&self) -> &[FileItem] {
        &self.items
    }
    pub fn item(&self, visible_row: usize) -> Option<&FileItem> {
        self.visible.get(visible_row).map(|&i| &self.items[i])
    }

    pub fn checked_count(&self) -> usize {
        self.items.iter().filter(|i| i.checked).count()
    }

    /// Checked items regardless of the filter, in list order.
    pub fn checked_paths(&self) -> Vec<PathBuf> {
        self.items
            .iter()
            .filter(|i| i.checked)
            .map(|i| i.path.clone())
            .collect()
    }

    /// `12 of 40 selected`, with ` (7 shown)` appended while a filter hides rows.
    pub fn counts_text(&self) -> String {
        let mut t = format!("{} of {} selected", self.checked_count(), self.total());
        if self.visible.len() != self.items.len() {
            t.push_str(&format!(" ({} shown)", self.visible.len()));
        }
        t
    }

    /// Set one row; returns whether anything changed.
    pub fn set_checked(&mut self, visible_row: usize, checked: bool) -> bool {
        match self.visible.get(visible_row) {
            Some(&i) if self.items[i].checked != checked => {
                self.items[i].checked = checked;
                true
            }
            _ => false,
        }
    }

    pub fn toggle(&mut self, visible_row: usize) -> bool {
        match self.item(visible_row) {
            Some(it) => {
                let c = !it.checked;
                self.set_checked(visible_row, c)
            }
            None => false,
        }
    }

    /// Apply a header-button preset to the visible rows. Returns whether anything changed.
    pub fn select(&mut self, preset: SelectPreset) -> bool {
        let mut changed = false;
        for &i in &self.visible {
            let it = &mut self.items[i];
            let new = match preset {
                SelectPreset::All => true,
                SelectPreset::None => false,
                SelectPreset::Invert => !it.checked,
                SelectPreset::Changed => it.status != FileStatus::Untracked,
                SelectPreset::Untracked => it.status == FileStatus::Untracked,
            };
            changed |= it.checked != new;
            it.checked = new;
        }
        changed
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }
    pub fn set_cursor(&mut self, visible_row: usize) {
        if visible_row < self.visible.len() {
            self.cursor = Some(visible_row);
        }
    }
    /// Move the cursor by `delta` rows (clamped); returns the new position.
    pub fn move_cursor(&mut self, delta: isize) -> Option<usize> {
        if self.visible.is_empty() {
            return None;
        }
        let cur = self.cursor.unwrap_or(0) as isize;
        let new = (cur + delta).clamp(0, self.visible.len() as isize - 1) as usize;
        self.cursor = Some(new);
        self.cursor
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::parse_status::parse;

    fn item(path: &str, status: FileStatus) -> FileItem {
        FileItem {
            path: path.into(),
            orig_path: None,
            status,
            staged: false,
            unstaged: true,
            checked: status != FileStatus::Untracked,
        }
    }

    fn sample() -> FileListState {
        FileListState::from_items(vec![
            item("src/b.rs", FileStatus::Modified),
            item("README.md", FileStatus::Modified),
            item("src/a.rs", FileStatus::Added),
            item("notes.txt", FileStatus::Untracked),
            item("old/gone.rs", FileStatus::Deleted),
        ])
    }

    #[test]
    fn splits_paths() {
        assert_eq!(
            split_path(Path::new("a/b/c.rs")),
            ("a/b/".into(), "c.rs".into())
        );
        assert_eq!(split_path(Path::new("c.rs")), ("".into(), "c.rs".into()));
        assert_eq!(
            split_path(Path::new("dir/sub/")),
            ("dir/".into(), "sub/".into())
        );
        assert_eq!(split_path(Path::new("top/")), ("".into(), "top/".into()));
    }

    #[test]
    fn sorted_and_counted() {
        let l = sample();
        let names: Vec<_> = (0..5).map(|i| l.item(i).unwrap().path.clone()).collect();
        assert_eq!(
            names,
            [
                "notes.txt",
                "old/gone.rs",
                "README.md",
                "src/a.rs",
                "src/b.rs"
            ]
            .map(PathBuf::from)
        );
        assert_eq!(l.counts_text(), "4 of 5 selected");
    }

    #[test]
    fn filter_is_case_insensitive_multiword_and_keeps_checks() {
        let mut l = sample();
        l.set_filter("SRC .rs");
        assert_eq!(l.visible_len(), 2);
        assert_eq!(l.counts_text(), "4 of 5 selected (2 shown)");
        l.select(SelectPreset::None); // only visible rows
        assert_eq!(l.checked_count(), 2);
        l.set_filter("");
        assert_eq!(l.visible_len(), 5);
        assert_eq!(
            l.checked_paths(),
            ["old/gone.rs", "README.md"].map(PathBuf::from)
        );
    }

    #[test]
    fn presets() {
        let mut l = sample();
        assert!(l.select(SelectPreset::None));
        assert_eq!(l.checked_count(), 0);
        assert!(!l.select(SelectPreset::None));
        l.select(SelectPreset::All);
        assert_eq!(l.checked_count(), 5);
        l.select(SelectPreset::Changed);
        assert_eq!(l.checked_count(), 4);
        l.select(SelectPreset::Untracked);
        assert_eq!(l.checked_paths(), ["notes.txt"].map(PathBuf::from));
        l.select(SelectPreset::Invert);
        assert_eq!(l.checked_count(), 4);
    }

    #[test]
    fn toggle_and_cursor() {
        let mut l = sample();
        assert_eq!(l.cursor(), Some(0));
        assert!(l.toggle(0)); // notes.txt now checked
        assert!(l.item(0).unwrap().checked);
        assert!(!l.toggle(99));
        assert_eq!(l.move_cursor(-1), Some(0));
        assert_eq!(l.move_cursor(10), Some(4));
        l.set_filter("src");
        assert_eq!(l.cursor(), Some(1)); // clamped
        l.set_filter("zzz");
        assert_eq!(l.cursor(), None);
        assert_eq!(l.move_cursor(1), None);
    }

    #[test]
    fn from_status_entries() {
        // 1 .M modified, ? untracked, ! ignored
        let raw = b"1 .M N... 100644 100644 100644 aaaa bbbb a.txt\0? new.txt\0! target/\0";
        let p = parse(raw).unwrap();
        let l = FileListState::from_status(&p.entries);
        assert_eq!(l.total(), 2);
        assert_eq!(l.checked_paths(), ["a.txt"].map(PathBuf::from));
        assert_eq!(l.item(0).unwrap().status, FileStatus::Modified);
        assert!(l.item(0).unwrap().unstaged);
    }

    #[test]
    fn letters_and_codes_are_distinct() {
        use FileStatus::*;
        let all = [Modified, Added, Deleted, Renamed, Untracked, Conflicted];
        let letters: std::collections::HashSet<_> = all.iter().map(|s| status_letter(*s)).collect();
        let codes: std::collections::HashSet<_> = all.iter().map(|s| status_code(*s)).collect();
        assert_eq!((letters.len(), codes.len()), (6, 6));
    }
}
