//! Navigation logic of one pane, independent of any UI: path parsing, history
//! and [`PaneState`] (current directory, entries, sort/hidden options,
//! selection, history). The UI crate keeps one `PaneState` per side, feeds its
//! entries to the table and calls the methods below for every user intent.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::actions::{ActionContext, PaneSide};
use crate::adminmode::ListSource;
use crate::fsmodel::{self, FsEntry, FsError, ListOptions, SortKey};
use crate::selection::Selection;
use crate::settings::PaneViewState;

/// Key/name of the synthetic parent row.
pub const PARENT_NAME: &str = "..";

const HISTORY_LIMIT: usize = 200;

// ---- paths -------------------------------------------------------------------

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PathInputError {
    #[error("empty path")]
    Empty,
    #[error("cannot expand `{0}` (only ~ for the home directory is supported)")]
    UnsupportedTilde(String),
    #[error("home directory is unknown")]
    NoHome,
}

/// Home directory from `$HOME`.
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Resolve `.` and `..` lexically (no filesystem access, symlinks are not followed).
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                // `/..` is `/`; leading `..` of a relative path is kept
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Turn text typed in the path bar into an absolute, normalised path: `~` and
/// `~/x` expand to `home`, relative paths are taken relative to `base`.
pub fn expand_path(
    input: &str,
    base: &Path,
    home: Option<&Path>,
) -> Result<PathBuf, PathInputError> {
    let t = input.trim();
    if t.is_empty() {
        return Err(PathInputError::Empty);
    }
    let joined = if t == "~" || t.starts_with("~/") {
        let home = home.ok_or(PathInputError::NoHome)?;
        home.join(t[1..].trim_start_matches('/'))
    } else if t.starts_with('~') {
        return Err(PathInputError::UnsupportedTilde(t.to_owned()));
    } else {
        let p = Path::new(t);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base.join(p)
        }
    };
    Ok(normalize(&joined))
}

/// User-facing text for a failed directory read.
pub fn describe_error(e: &FsError) -> String {
    match e {
        FsError::NotFound(p) => format!("Not found: {}", p.display()),
        FsError::PermissionDenied(p) => format!("Permission denied: {}", p.display()),
        FsError::NotADirectory(p) => format!("Not a directory: {}", p.display()),
        FsError::Io { path, source } => format!("Cannot read {}: {source}", path.display()),
    }
}

// ---- history -----------------------------------------------------------------

/// Back/forward stack of visited directories.
#[derive(Debug, Clone)]
pub struct History {
    items: Vec<PathBuf>,
    pos: usize,
}

impl History {
    pub fn new(initial: PathBuf) -> Self {
        Self {
            items: vec![initial],
            pos: 0,
        }
    }

    pub fn current(&self) -> &Path {
        &self.items[self.pos]
    }

    /// Record a visit: drops the forward entries; a repeat of the current
    /// directory is ignored.
    pub fn push(&mut self, path: PathBuf) {
        if self.current() == path {
            return;
        }
        self.items.truncate(self.pos + 1);
        self.items.push(path);
        if self.items.len() > HISTORY_LIMIT {
            self.items.remove(0);
        }
        self.pos = self.items.len() - 1;
    }

    pub fn back_target(&self) -> Option<&Path> {
        self.pos
            .checked_sub(1)
            .and_then(|i| self.items.get(i))
            .map(PathBuf::as_path)
    }

    pub fn forward_target(&self) -> Option<&Path> {
        self.items.get(self.pos + 1).map(PathBuf::as_path)
    }

    /// Move one step back (call after the target was opened successfully).
    pub fn go_back(&mut self) {
        self.pos = self.pos.saturating_sub(1);
    }

    pub fn go_forward(&mut self) {
        if self.pos + 1 < self.items.len() {
            self.pos += 1;
        }
    }
}

// ---- pane state --------------------------------------------------------------

/// What Enter does on the entry under the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnterAction {
    None,
    Parent,
    EnterDir(PathBuf),
    OpenFile(PathBuf),
}

static NEXT_STATE_ID: AtomicU64 = AtomicU64::new(1);

/// Size of a folder that was marked with Space (shown in the Size column instead of `<DIR>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirSize {
    /// Being measured: shown as `?`.
    Pending,
    Done(u64),
}

#[derive(Debug)]
pub struct PaneState {
    /// Unique per tab state (lets a background job find "its" tab after tabs moved).
    pub id: u64,
    /// Where the entries come from: the local file system or an administrator helper.
    pub source: ListSource,
    pub dir: PathBuf,
    /// Sorted entries of `dir` (without the `..` row).
    pub entries: Vec<FsEntry>,
    pub options: ListOptions,
    /// Keys are `..` (when `has_parent`) followed by the entry names.
    pub selection: Selection,
    pub history: History,
    /// Folders marked with Space and their sizes, by entry name. Entries that are no longer
    /// marked are dropped when the rows are rebuilt.
    pub dir_sizes: std::collections::HashMap<String, DirSize>,
    dir_mtime: Option<SystemTime>,
}

fn mtime_of(dir: &Path) -> Option<SystemTime> {
    fs::metadata(dir).and_then(|m| m.modified()).ok()
}

impl PaneState {
    /// Open `dir`; fails (nothing created) when it cannot be listed.
    pub fn open(dir: &Path, options: ListOptions) -> Result<Self, FsError> {
        let entries = fsmodel::list_dir(dir, &options)?;
        let mut s = Self {
            id: NEXT_STATE_ID.fetch_add(1, Ordering::Relaxed),
            source: ListSource::Local,
            dir: dir.to_path_buf(),
            entries,
            options,
            selection: Selection::new(),
            history: History::new(dir.to_path_buf()),
            dir_sizes: Default::default(),
            dir_mtime: mtime_of(dir),
        };
        s.sync_selection();
        Ok(s)
    }

    /// Open `preferred`, else the first existing ancestor, else `fallback`
    /// (e.g. the home directory), else `/`.
    pub fn open_with_fallback(
        preferred: Option<&Path>,
        fallback: &Path,
        options: ListOptions,
    ) -> Self {
        let candidates = preferred
            .into_iter()
            .flat_map(|p| p.ancestors().map(Path::to_path_buf).collect::<Vec<_>>())
            .chain([fallback.to_path_buf(), PathBuf::from("/")]);
        for c in candidates {
            if let Ok(s) = Self::open(&c, options) {
                return s;
            }
        }
        // `/` could not be listed: show an empty pane rather than abort.
        Self {
            id: NEXT_STATE_ID.fetch_add(1, Ordering::Relaxed),
            source: ListSource::Local,
            dir: PathBuf::from("/"),
            entries: Vec::new(),
            options,
            selection: Selection::new(),
            history: History::new(PathBuf::from("/")),
            dir_sizes: Default::default(),
            dir_mtime: None,
        }
    }

    pub fn has_parent(&self) -> bool {
        // the top of an archive leads out of it
        self.dir.parent().is_some() || self.source.is_archive()
    }

    /// Index of the first real entry in the row list (1 when a `..` row leads).
    pub fn base(&self) -> usize {
        usize::from(self.has_parent())
    }

    /// Re-feed the selection with the current key list (cursor/marks kept by name).
    pub fn sync_selection(&mut self) {
        let keys = self.keys();
        let unmarkable = self.base();
        self.selection.set_entries(keys, unmarkable);
    }

    fn keys(&self) -> Vec<String> {
        self.has_parent()
            .then(|| PARENT_NAME.to_owned())
            .into_iter()
            .chain(self.entries.iter().map(|e| e.name.clone()))
            .collect()
    }

    /// Entry shown in table row `row` (`None` for the `..` row or out of range).
    pub fn entry_at_row(&self, row: usize) -> Option<&FsEntry> {
        row.checked_sub(self.base())
            .and_then(|i| self.entries.get(i))
    }

    pub fn cursor_entry(&self) -> Option<&FsEntry> {
        self.entry_at_row(self.selection.cursor())
    }

    pub fn cursor_on_parent_row(&self) -> bool {
        self.has_parent() && self.selection.cursor() == 0 && !self.selection.is_empty()
    }

    /// Put the cursor on the entry called `name`; false when it is not listed.
    pub fn cursor_to_name(&mut self, name: &str) -> bool {
        match self.entries.iter().position(|e| e.name == name) {
            Some(i) => {
                let row = i + self.base();
                self.selection.set_cursor(row, false);
                true
            }
            None => false,
        }
    }

    // ---- loading and navigation ----

    /// Switch to `target` (listing it first, so a failure leaves the pane
    /// untouched). The cursor goes to `cursor_on` when given and present,
    /// else to the top. `record` adds the visit to the history.
    pub fn navigate(
        &mut self,
        target: &Path,
        cursor_on: Option<&str>,
        record: bool,
    ) -> Result<(), FsError> {
        let entries = self.source.list(target, &self.options)?;
        self.apply_listing(target, entries, cursor_on, record);
        Ok(())
    }

    /// Show `entries` as the content of `target` (the second half of [`navigate`](Self::navigate);
    /// an administrator tab lists on a worker thread and applies the result here).
    pub fn apply_listing(
        &mut self,
        target: &Path,
        entries: Vec<FsEntry>,
        cursor_on: Option<&str>,
        record: bool,
    ) {
        self.dir = target.to_path_buf();
        self.entries = entries;
        self.dir_mtime = mtime_of(target);
        self.selection = Selection::new();
        self.sync_selection();
        if let Some(n) = cursor_on {
            self.cursor_to_name(n);
        }
        if record {
            self.history.push(target.to_path_buf());
        }
    }

    /// Replace the entries of the current folder after a re-read (cursor and marks kept by name).
    pub fn apply_reload(&mut self, entries: Vec<FsEntry>) {
        self.entries = entries;
        self.dir_mtime = mtime_of(&self.dir);
        self.sync_selection();
    }

    pub fn is_admin(&self) -> bool {
        self.source.is_admin()
    }

    pub fn is_remote(&self) -> bool {
        self.source.is_remote()
    }

    /// The folder to remember for the next start: for an archive tab the folder holding it.
    pub fn persist_dir(&self) -> PathBuf {
        match self.source.archive() {
            Some(a) => a
                .path
                .parent()
                .map_or_else(|| PathBuf::from("/"), Path::to_path_buf),
            None => self.dir.clone(),
        }
    }

    /// A tab showing the inside of an archive (read only).
    pub fn is_archive(&self) -> bool {
        self.source.is_archive()
    }

    /// Show the inside of `view` from its top, keeping the view options; history starts over.
    pub fn enter_archive(&mut self, view: std::sync::Arc<crate::archive::view::ArchiveView>) {
        self.source = ListSource::Archive(view);
        self.history = History::new(PathBuf::from("/"));
        let top = PathBuf::from("/");
        let entries = self.source.list(&top, &self.options).unwrap_or_default();
        self.apply_listing(&top, entries, None, false);
    }

    /// A tab whose folders are listed on a worker thread (administrator or SFTP).
    pub fn is_async(&self) -> bool {
        self.source.is_admin() || self.source.is_remote()
    }

    /// Open a tab on an SFTP server with `entries` of `dir` already listed.
    pub fn open_remote(
        session: std::sync::Arc<crate::sftp::Session>,
        dir: &Path,
        entries: Vec<FsEntry>,
        options: ListOptions,
    ) -> Self {
        let mut s = Self {
            id: NEXT_STATE_ID.fetch_add(1, Ordering::Relaxed),
            source: ListSource::Remote(session),
            dir: dir.to_path_buf(),
            entries,
            options,
            selection: Selection::new(),
            history: History::new(dir.to_path_buf()),
            dir_sizes: Default::default(),
            dir_mtime: None,
        };
        s.sync_selection();
        s
    }

    /// Re-read the current directory keeping cursor and marks by name. When the
    /// directory vanished, move to the nearest existing ancestor; returns that
    /// new directory in this case.
    pub fn reload(&mut self) -> Result<Option<PathBuf>, FsError> {
        match self.source.list(&self.dir, &self.options) {
            Ok(entries) => {
                self.apply_reload(entries);
                Ok(None)
            }
            Err(FsError::NotFound(_) | FsError::NotADirectory(_)) => {
                let gone = self
                    .dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                let ancestor = self
                    .dir
                    .ancestors()
                    .skip(1)
                    .find(|a| fs::metadata(a).map(|m| m.is_dir()).unwrap_or(false))
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("/"));
                self.navigate(&ancestor, gone.as_deref(), true)?;
                Ok(Some(ancestor))
            }
            Err(e) => Err(e),
        }
    }

    /// True when the directory's modification time differs from the last listing
    /// (cheap poll for auto-refresh).
    pub fn changed_on_disk(&self) -> bool {
        // An administrator tab is refreshed after its own operations, not by polling.
        !self.is_async() && !self.is_archive() && mtime_of(&self.dir) != self.dir_mtime
    }

    /// Go to the parent directory with the cursor on the one we came from.
    pub fn go_parent(&mut self) -> Result<bool, FsError> {
        let Some(parent) = self.dir.parent().map(Path::to_path_buf) else {
            return Ok(false);
        };
        let from = self
            .dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        self.navigate(&parent, from.as_deref(), true)?;
        Ok(true)
    }

    pub fn go_back(&mut self) -> Result<bool, FsError> {
        let Some(t) = self.history.back_target().map(Path::to_path_buf) else {
            return Ok(false);
        };
        let from = self
            .dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        self.navigate(&t, from.as_deref(), false)?;
        self.history.go_back();
        Ok(true)
    }

    pub fn go_forward(&mut self) -> Result<bool, FsError> {
        let Some(t) = self.history.forward_target().map(Path::to_path_buf) else {
            return Ok(false);
        };
        self.navigate(&t, None, false)?;
        self.history.go_forward();
        Ok(true)
    }

    /// What Enter on the cursor row does.
    pub fn enter_action(&self) -> EnterAction {
        if self.selection.is_empty() {
            return EnterAction::None;
        }
        if self.cursor_on_parent_row() {
            return EnterAction::Parent;
        }
        match self.cursor_entry() {
            Some(e) if e.is_dir_like() => EnterAction::EnterDir(e.path.clone()),
            Some(e) => EnterAction::OpenFile(e.path.clone()),
            None => EnterAction::None,
        }
    }

    // ---- view options ----

    /// Sort by `key`; choosing the current key again flips the direction.
    pub fn sort_by(&mut self, key: SortKey) {
        if self.options.sort == key {
            self.options.ascending = !self.options.ascending;
        } else {
            self.options.sort = key;
            self.options.ascending = true;
        }
        fsmodel::sort_entries(&mut self.entries, &self.options);
        self.sync_selection();
    }

    /// Flip hidden-file visibility and re-list. On a read error the option is
    /// left changed only if listing worked.
    pub fn set_show_hidden(&mut self, show: bool) -> Result<(), FsError> {
        let old = self.options.show_hidden;
        self.options.show_hidden = show;
        let r = self.reload().map(|_| ());
        if r.is_err() {
            self.options.show_hidden = old;
        }
        r
    }

    pub fn apply_view(&mut self, v: &PaneViewState) {
        self.options = options_from_view(v);
    }

    pub fn view_state(&self) -> PaneViewState {
        PaneViewState {
            show_hidden: self.options.show_hidden,
            sort: sort_key_name(self.options.sort).into(),
            ascending: self.options.ascending,
        }
    }

    // ---- marks and actions ----

    /// Counts and sizes for the footer line (the `..` row is not counted). Directories
    /// (and symlinks to them) count as dirs with no size; everything else as files.
    pub fn stats(&self) -> ListStats {
        let base = self.base();
        let mut st = ListStats::default();
        for (i, e) in self.entries.iter().enumerate() {
            let marked = self.selection.is_marked(i + base);
            if e.is_dir_like() {
                st.dirs += 1;
                st.marked_dirs += usize::from(marked);
            } else {
                st.files += 1;
                st.bytes += e.size;
                if marked {
                    st.marked_files += 1;
                    st.marked_bytes += e.size;
                }
            }
        }
        st
    }

    /// Sum of the sizes of the marked entries.
    pub fn marked_size(&self) -> u64 {
        if self.selection.marked_count() == 0 {
            return 0;
        }
        let base = self.base();
        self.entries
            .iter()
            .enumerate()
            .filter(|(i, _)| self.selection.is_marked(i + base))
            .map(|(_, e)| e.size)
            .sum()
    }

    /// Paths of the marked entries in list order.
    pub fn marked_paths(&self) -> Vec<PathBuf> {
        if self.selection.marked_count() == 0 {
            return Vec::new();
        }
        let base = self.base();
        self.entries
            .iter()
            .enumerate()
            .filter(|(i, _)| self.selection.is_marked(i + base))
            .map(|(_, e)| e.path.clone())
            .collect()
    }

    pub fn cursor_path(&self) -> Option<PathBuf> {
        self.cursor_entry().map(|e| e.path.clone())
    }
}

/// Build the [`ActionContext`] for an invocation from the two live panes.
pub fn build_context(
    active: PaneSide,
    active_pane: &PaneState,
    other: &PaneState,
) -> ActionContext {
    ActionContext {
        active_pane: active,
        cwd: active_pane.dir.clone(),
        other_cwd: other.dir.clone(),
        cursor: active_pane.cursor_path(),
        marked: active_pane.marked_paths(),
    }
}

/// What the footer line shows about a listing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListStats {
    pub files: usize,
    pub dirs: usize,
    /// Sum of the file sizes.
    pub bytes: u64,
    pub marked_files: usize,
    pub marked_dirs: usize,
    pub marked_bytes: u64,
}

/// List options for a persisted view state.
pub fn options_from_view(v: &PaneViewState) -> ListOptions {
    ListOptions {
        show_hidden: v.show_hidden,
        sort: parse_sort_key(&v.sort),
        ascending: v.ascending,
        ..ListOptions::default()
    }
}

pub fn sort_key_name(k: SortKey) -> &'static str {
    match k {
        SortKey::Name => "name",
        SortKey::Extension => "ext",
        SortKey::Size => "size",
        SortKey::Modified => "modified",
    }
}

pub fn parse_sort_key(s: &str) -> SortKey {
    match s {
        "ext" => SortKey::Extension,
        "size" => SortKey::Size,
        "modified" => SortKey::Modified,
        _ => SortKey::Name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn tmpdir(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "tg-nav-{}-{}-{}",
            std::process::id(),
            tag,
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// root/{a_dir/{inner.txt}, b_dir, file1.txt, file2.txt, .hidden}
    fn fixture(tag: &str) -> PathBuf {
        let d = tmpdir(tag);
        fs::create_dir_all(d.join("a_dir")).unwrap();
        fs::create_dir_all(d.join("b_dir")).unwrap();
        fs::write(d.join("a_dir/inner.txt"), "i").unwrap();
        fs::write(d.join("file1.txt"), "1234").unwrap();
        fs::write(d.join("file2.txt"), "12345678").unwrap();
        fs::write(d.join(".hidden"), "h").unwrap();
        d
    }

    #[test]
    fn an_archive_tab_walks_its_folders_and_has_a_row_to_leave() {
        use crate::archive::view::ArchiveView;
        use crate::archive::{ArchiveEntry, ArchiveKind, Tools};
        let e = |p: &str, d: bool| ArchiveEntry {
            path: p.into(),
            is_dir: d,
            size: 3,
            mtime: None,
        };
        let view = ArchiveView::from_entries(
            Path::new("/x/a.zip"),
            ArchiveKind::Zip,
            &Tools::default(),
            &[e("docs/a.txt", false), e("top.txt", false)],
        );
        let d = fixture("archive");
        let mut s = PaneState::open(&d, ListOptions::default()).unwrap();
        s.enter_archive(std::sync::Arc::new(view));
        assert!(s.is_archive() && !s.is_async());
        assert_eq!(s.dir, Path::new("/"));
        assert!(
            s.has_parent(),
            "the top of an archive has a row to leave it"
        );
        assert_eq!(names(&s), ["docs", "top.txt"]);
        s.navigate(Path::new("/docs"), None, true).unwrap();
        assert_eq!(names(&s), ["a.txt"]);
        assert!(s.go_parent().unwrap());
        assert_eq!(s.dir, Path::new("/"));
        assert!(
            !s.go_parent().unwrap(),
            "leaving the archive is the caller's job"
        );
        assert!(s.navigate(Path::new("/nope"), None, true).is_err());
        assert!(!s.changed_on_disk());
    }

    fn names(s: &PaneState) -> Vec<&str> {
        s.entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn normalize_resolves_dots() {
        assert_eq!(
            normalize(Path::new("/a/b/../c/./d/")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(normalize(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(normalize(Path::new("/a/../../b")), PathBuf::from("/b"));
        assert_eq!(normalize(Path::new("a/../..")), PathBuf::from(".."));
        assert_eq!(normalize(Path::new("")), PathBuf::from("."));
    }

    #[test]
    fn expand_path_cases() {
        let base = Path::new("/work/proj");
        let home = Path::new("/home/me");
        let ex = |s| expand_path(s, base, Some(home));
        assert_eq!(ex("~"), Ok(PathBuf::from("/home/me")));
        assert_eq!(ex("~/docs/"), Ok(PathBuf::from("/home/me/docs")));
        assert_eq!(ex("  /usr//lib "), Ok(PathBuf::from("/usr/lib")));
        assert_eq!(ex("src/../x"), Ok(PathBuf::from("/work/proj/x")));
        assert_eq!(ex(".."), Ok(PathBuf::from("/work")));
        assert_eq!(ex("   "), Err(PathInputError::Empty));
        assert!(matches!(
            ex("~bob/x"),
            Err(PathInputError::UnsupportedTilde(_))
        ));
        assert_eq!(expand_path("~/x", base, None), Err(PathInputError::NoHome));
        assert_eq!(expand_path("/abs", base, None), Ok(PathBuf::from("/abs")));
    }

    #[test]
    fn history_stack() {
        let mut h = History::new("/a".into());
        assert!(h.back_target().is_none() && h.forward_target().is_none());
        h.push("/b".into());
        h.push("/b".into()); // repeat ignored
        h.push("/c".into());
        assert_eq!(h.current(), Path::new("/c"));
        assert_eq!(h.back_target(), Some(Path::new("/b")));
        h.go_back();
        h.go_back();
        assert_eq!(h.current(), Path::new("/a"));
        assert_eq!(h.forward_target(), Some(Path::new("/b")));
        h.go_back(); // already at start
        assert_eq!(h.current(), Path::new("/a"));
        h.go_forward();
        h.push("/d".into()); // drops /c
        assert_eq!(h.forward_target(), None);
        assert_eq!(h.back_target(), Some(Path::new("/b")));
    }

    #[test]
    fn history_is_capped() {
        let mut h = History::new("/0".into());
        for i in 1..HISTORY_LIMIT + 50 {
            h.push(format!("/{i}").into());
        }
        assert_eq!(h.items.len(), HISTORY_LIMIT);
        assert_eq!(h.current(), Path::new(&format!("/{}", HISTORY_LIMIT + 49)));
    }

    #[test]
    fn parent_row_is_unmarkable_and_untargetable() {
        let d = fixture("parentrow");
        let mut s = PaneState::open(&d, ListOptions::default()).unwrap();
        assert!(s.has_parent());
        assert_eq!(s.selection.len(), s.entries.len() + 1);
        assert_eq!(s.selection.cursor_key(), Some(".."));
        assert!(s.cursor_entry().is_none());
        assert!(s.selection.targets().is_empty());
        s.selection.toggle_mark(false);
        assert_eq!(s.selection.marked_count(), 0);
        s.selection.select_all();
        assert_eq!(s.selection.marked_count(), s.entries.len());
        assert_eq!(s.enter_action(), EnterAction::Parent);
        // context at ".." has no cursor target
        let other = PaneState::open(&d, ListOptions::default()).unwrap();
        let ctx = build_context(PaneSide::Left, &s, &other);
        assert_eq!(ctx.cursor, None);
        assert_eq!(ctx.marked.len(), 4);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn root_has_no_parent_row() {
        let s = PaneState::open(Path::new("/"), ListOptions::default()).unwrap();
        assert!(!s.has_parent());
        assert_eq!(s.base(), 0);
        assert_eq!(s.selection.len(), s.entries.len());
    }

    #[test]
    fn enter_and_parent_restore_cursor() {
        let d = fixture("enter");
        let mut s = PaneState::open(&d, ListOptions::default()).unwrap();
        assert_eq!(names(&s), vec!["a_dir", "b_dir", "file1.txt", "file2.txt"]);
        s.cursor_to_name("a_dir");
        let EnterAction::EnterDir(p) = s.enter_action() else {
            panic!("expected dir")
        };
        s.navigate(&p, None, true).unwrap();
        assert_eq!(names(&s), vec!["inner.txt"]);
        assert_eq!(s.selection.cursor(), 0); // on ".."
        s.selection.set_cursor(1, false);
        assert!(matches!(s.enter_action(), EnterAction::OpenFile(_)));
        assert!(s.go_parent().unwrap());
        assert_eq!(s.dir, d);
        assert_eq!(s.selection.cursor_key(), Some("a_dir"));
        // history: back to a_dir, forward to d again
        assert!(s.go_back().unwrap());
        assert_eq!(s.dir, d.join("a_dir"));
        assert!(s.go_forward().unwrap());
        assert_eq!(s.dir, d);
        assert!(!s.go_forward().unwrap());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn symlink_to_dir_is_entered() {
        let d = fixture("symlink");
        std::os::unix::fs::symlink(d.join("b_dir"), d.join("link")).unwrap();
        let mut s = PaneState::open(&d, ListOptions::default()).unwrap();
        s.cursor_to_name("link");
        assert!(matches!(s.enter_action(), EnterAction::EnterDir(_)));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn failed_navigation_keeps_state() {
        let d = fixture("fail");
        let mut s = PaneState::open(&d, ListOptions::default()).unwrap();
        s.cursor_to_name("file1.txt");
        s.selection.toggle_mark(false);
        let r = s.navigate(&d.join("nope"), None, true);
        assert!(matches!(r, Err(FsError::NotFound(_))));
        let r = s.navigate(&d.join("file1.txt"), None, true);
        assert!(matches!(r, Err(FsError::NotADirectory(_))));
        assert_eq!(s.dir, d);
        assert_eq!(s.selection.marked_count(), 1);
        assert_eq!(s.history.back_target(), None);
        let msg = describe_error(&FsError::PermissionDenied("/root".into()));
        assert_eq!(msg, "Permission denied: /root");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn reload_keeps_cursor_and_marks_by_name() {
        let d = fixture("reload");
        let mut s = PaneState::open(&d, ListOptions::default()).unwrap();
        s.cursor_to_name("file1.txt");
        s.selection.toggle_mark(false);
        s.cursor_to_name("file2.txt");
        fs::write(d.join("a_new.txt"), "n").unwrap();
        fs::remove_file(d.join("file1.txt")).unwrap();
        assert!(s.reload().unwrap().is_none());
        assert_eq!(s.selection.cursor_key(), Some("file2.txt"));
        assert_eq!(s.selection.marked_count(), 0); // vanished mark dropped
        assert!(names(&s).contains(&"a_new.txt"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn reload_of_deleted_dir_climbs_to_ancestor() {
        let d = fixture("gone");
        let mut s = PaneState::open(&d.join("b_dir"), ListOptions::default()).unwrap();
        fs::remove_dir(d.join("b_dir")).unwrap();
        assert_eq!(s.reload().unwrap(), Some(d.clone()));
        assert_eq!(s.dir, d);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn changed_on_disk_detects_new_entries() {
        let d = fixture("mtime");
        let s = PaneState::open(&d, ListOptions::default()).unwrap();
        assert!(!s.changed_on_disk());
        // directory mtime has coarse granularity on some filesystems: set it explicitly
        let f = fs::File::open(&d).unwrap();
        f.set_modified(SystemTime::now() + std::time::Duration::from_secs(100))
            .unwrap();
        assert!(s.changed_on_disk());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn sort_and_hidden_toggle() {
        let d = fixture("sort");
        let mut s = PaneState::open(&d, ListOptions::default()).unwrap();
        s.cursor_to_name("file2.txt");
        s.sort_by(SortKey::Size);
        assert!(s.options.ascending);
        assert_eq!(names(&s), vec!["a_dir", "b_dir", "file1.txt", "file2.txt"]);
        s.sort_by(SortKey::Size);
        assert!(!s.options.ascending);
        assert_eq!(names(&s), vec!["a_dir", "b_dir", "file2.txt", "file1.txt"]);
        assert_eq!(s.selection.cursor_key(), Some("file2.txt"));
        s.set_show_hidden(true).unwrap();
        assert!(names(&s).contains(&".hidden"));
        assert_eq!(s.selection.cursor_key(), Some("file2.txt"));
        let v = s.view_state();
        assert_eq!(v.sort, "size");
        assert!(v.show_hidden && !v.ascending);
        let mut t = PaneState::open(&d, ListOptions::default()).unwrap();
        t.apply_view(&v);
        assert_eq!(t.options.sort, SortKey::Size);
        assert_eq!(parse_sort_key("bogus"), SortKey::Name);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn stats_count_files_dirs_and_marked() {
        let d = fixture("stats");
        let mut p = PaneState::open(&d, ListOptions::default()).unwrap();
        // visible: a_dir, b_dir (dirs) and file1.txt (4 B), file2.txt (8 B); `..` is not counted
        let st = p.stats();
        assert_eq!((st.files, st.dirs, st.bytes), (2, 2, 12));
        assert_eq!(
            (st.marked_files, st.marked_dirs, st.marked_bytes),
            (0, 0, 0)
        );
        p.selection.select_pattern("file1*", true);
        p.selection.select_pattern("a_dir", true);
        let st = p.stats();
        assert_eq!(
            (st.marked_files, st.marked_dirs, st.marked_bytes),
            (1, 1, 4)
        );
        assert_eq!((st.files, st.dirs, st.bytes), (2, 2, 12)); // totals unchanged
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn context_from_two_panes() {
        let d = fixture("ctx");
        let mut left = PaneState::open(&d, ListOptions::default()).unwrap();
        let right = PaneState::open(&d.join("a_dir"), ListOptions::default()).unwrap();
        left.cursor_to_name("file1.txt");
        let ctx = build_context(PaneSide::Left, &left, &right);
        assert_eq!(ctx.active_pane, PaneSide::Left);
        assert_eq!(ctx.cwd, d);
        assert_eq!(ctx.other_cwd, d.join("a_dir"));
        assert_eq!(ctx.cursor, Some(d.join("file1.txt")));
        assert!(ctx.marked.is_empty());
        assert_eq!(ctx.targets(), vec![d.join("file1.txt")]);
        left.selection.select_pattern("file*", true);
        assert_eq!(left.marked_size(), 12);
        let ctx = build_context(PaneSide::Right, &right, &left);
        assert_eq!(ctx.cwd, d.join("a_dir"));
        assert_eq!(ctx.other_cwd, d);
        let ctx = build_context(PaneSide::Left, &left, &right);
        assert_eq!(ctx.marked, vec![d.join("file1.txt"), d.join("file2.txt")]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn open_with_fallback_walks_up() {
        let d = fixture("fallback");
        let s = PaneState::open_with_fallback(
            Some(&d.join("gone/deeper")),
            Path::new("/"),
            ListOptions::default(),
        );
        assert_eq!(s.dir, d);
        let s = PaneState::open_with_fallback(None, &d, ListOptions::default());
        assert_eq!(s.dir, d);
        fs::remove_dir_all(&d).unwrap();
    }
}
