//! Filesystem model: what a pane shows. Pure data + directory listing, no UI.
//!
//! CONTRACT (step 0.3, frozen once parallel work starts). Later steps (file
//! operations, properties, search) add their own modules; they share
//! [`FsEntry`] and [`FsError`].

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    /// Socket, FIFO, device node, ...
    Other,
}

/// One row in a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsEntry {
    /// File name (lossy UTF-8 for display); use `path` for any filesystem access.
    pub name: String,
    pub path: PathBuf,
    /// Kind of the entry itself (a symlink is `Symlink`, whatever it points to).
    pub kind: EntryKind,
    /// For symlinks: whether the target is a directory (follows the link).
    pub link_target_is_dir: bool,
    /// Symlink whose target does not exist.
    pub link_broken: bool,
    pub symlink_target: Option<PathBuf>,
    /// Size in bytes of the entry (target size for symlinks to files); 0 for directories.
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// Unix permission bits (`st_mode & 0o7777`).
    pub mode: u32,
    /// Name starts with `.`.
    pub hidden: bool,
}

impl FsEntry {
    /// True for directories and for symlinks pointing at directories: Enter should navigate into it.
    pub fn is_dir_like(&self) -> bool {
        self.kind == EntryKind::Dir || (self.kind == EntryKind::Symlink && self.link_target_is_dir)
    }

    /// Extension without the dot, lowercase-agnostic as stored; `""` for none and for dotfiles like `.bashrc`.
    pub fn extension(&self) -> &str {
        match self.name.rfind('.') {
            Some(i) if i > 0 && i + 1 < self.name.len() => &self.name[i + 1..],
            _ => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Extension,
    Size,
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListOptions {
    pub show_hidden: bool,
    pub sort: SortKey,
    pub ascending: bool,
    /// Directories before files regardless of sort key/direction.
    pub dirs_first: bool,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self {
            show_hidden: false,
            sort: SortKey::Name,
            ascending: true,
            dirs_first: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FsError {
    #[error("{0} does not exist")]
    NotFound(PathBuf),
    #[error("permission denied: {0}")]
    PermissionDenied(PathBuf),
    #[error("{0} is not a directory")]
    NotADirectory(PathBuf),
    #[error("I/O error on {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
}

impl FsError {
    pub fn from_io(path: &Path, e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound => FsError::NotFound(path.to_path_buf()),
            io::ErrorKind::PermissionDenied => FsError::PermissionDenied(path.to_path_buf()),
            _ => FsError::Io {
                path: path.to_path_buf(),
                source: e,
            },
        }
    }
}

/// Read `path` and return its sorted entries (no `.`/`..`; the UI adds a parent row).
/// Entries that vanish or cannot be inspected mid-listing are skipped with a debug log.
pub fn list_dir(path: &Path, opts: &ListOptions) -> Result<Vec<FsEntry>, FsError> {
    let md = fs::metadata(path).map_err(|e| FsError::from_io(path, e))?;
    if !md.is_dir() {
        return Err(FsError::NotADirectory(path.to_path_buf()));
    }
    let rd = fs::read_dir(path).map_err(|e| FsError::from_io(path, e))?;

    let mut entries = Vec::new();
    for item in rd {
        let item = match item {
            Ok(i) => i,
            Err(e) => {
                tracing::debug!("skipping unreadable entry in {}: {e}", path.display());
                continue;
            }
        };
        match entry_for(&item.path()) {
            Ok(e) => {
                if opts.show_hidden || !e.hidden {
                    entries.push(e);
                }
            }
            Err(e) => tracing::debug!("skipping {}: {e}", item.path().display()),
        }
    }
    sort_entries(&mut entries, opts);
    Ok(entries)
}

/// Inspect a single path without following a final symlink.
pub fn entry_for(path: &Path) -> io::Result<FsEntry> {
    use std::os::unix::fs::PermissionsExt;

    let lmd = fs::symlink_metadata(path)?;
    let ft = lmd.file_type();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let (kind, mut size, link_target_is_dir, link_broken, symlink_target) = if ft.is_symlink() {
        let target = fs::read_link(path).ok();
        match fs::metadata(path) {
            Ok(tmd) => (EntryKind::Symlink, tmd.len(), tmd.is_dir(), false, target),
            Err(_) => (EntryKind::Symlink, 0, false, true, target),
        }
    } else if ft.is_dir() {
        (EntryKind::Dir, 0, false, false, None)
    } else if ft.is_file() {
        (EntryKind::File, lmd.len(), false, false, None)
    } else {
        (EntryKind::Other, 0, false, false, None)
    };
    if link_target_is_dir {
        size = 0;
    }

    Ok(FsEntry {
        hidden: name.starts_with('.'),
        name,
        path: path.to_path_buf(),
        kind,
        link_target_is_dir,
        link_broken,
        symlink_target,
        size,
        modified: lmd.modified().ok(),
        mode: lmd.permissions().mode() & 0o7777,
    })
}

/// Sort in place according to `opts` (stable; ties fall back to the name).
pub fn sort_entries(entries: &mut [FsEntry], opts: &ListOptions) {
    entries.sort_by(|a, b| {
        if opts.dirs_first {
            match (a.is_dir_like(), b.is_dir_like()) {
                (true, false) => return Ordering::Less,
                (false, true) => return Ordering::Greater,
                _ => {}
            }
        }
        let primary = match opts.sort {
            SortKey::Name => natural_cmp(&a.name, &b.name),
            SortKey::Extension => natural_cmp(a.extension(), b.extension()),
            SortKey::Size => a.size.cmp(&b.size),
            SortKey::Modified => a.modified.cmp(&b.modified),
        };
        let primary = if opts.ascending {
            primary
        } else {
            primary.reverse()
        };
        primary.then_with(|| natural_cmp(&a.name, &b.name))
    });
}

/// Case-insensitive comparison where digit runs compare numerically
/// (`file2` < `file10`). Falls back to a case-sensitive comparison for ties.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na = take_number(&mut ai);
                let nb = take_number(&mut bi);
                match na.cmp(&nb) {
                    Ordering::Equal => {}
                    o => return o,
                }
            }
            (Some(x), Some(y)) => {
                let (lx, ly) = (
                    x.to_lowercase().next().unwrap_or(x),
                    y.to_lowercase().next().unwrap_or(y),
                );
                match lx.cmp(&ly) {
                    Ordering::Equal => {
                        ai.next();
                        bi.next();
                    }
                    o => return o,
                }
            }
        }
    }
}

/// Consume a digit run and return its value without overflow (compares by
/// length after stripping leading zeros, then lexically).
fn take_number(it: &mut std::iter::Peekable<std::str::Chars<'_>>) -> (usize, String) {
    let mut s = String::new();
    while let Some(&c) = it.peek() {
        if c.is_ascii_digit() {
            s.push(c);
            it.next();
        } else {
            break;
        }
    }
    let trimmed = s.trim_start_matches('0').to_string();
    (trimmed.len(), trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU32, Ordering as AO};

    fn tmpdir(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "tg-fsmodel-{}-{}-{}",
            std::process::id(),
            tag,
            N.fetch_add(1, AO::SeqCst)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn write(p: &Path, bytes: usize) {
        fs::File::create(p)
            .unwrap()
            .write_all(&vec![b'x'; bytes])
            .unwrap();
    }
    fn names(v: &[FsEntry]) -> Vec<&str> {
        v.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn natural_ordering() {
        assert_eq!(natural_cmp("file2", "file10"), Ordering::Less);
        assert_eq!(natural_cmp("File", "file"), natural_cmp("File", "file")); // total
        assert_eq!(natural_cmp("a", "B"), Ordering::Less);
        assert!(natural_cmp("a01", "a1").is_ne()); // tie broken, not equal
        assert_eq!(
            natural_cmp("x99999999999999999999", "x100000000000000000000"),
            Ordering::Less
        );
        assert_eq!(natural_cmp("", "a"), Ordering::Less);
    }

    #[test]
    fn lists_sorted_dirs_first_and_hides_dotfiles() {
        let d = tmpdir("list");
        fs::create_dir(d.join("zdir")).unwrap();
        fs::create_dir(d.join("adir")).unwrap();
        write(&d.join("b10.txt"), 1);
        write(&d.join("b2.txt"), 1);
        write(&d.join(".hidden"), 1);

        let v = list_dir(&d, &ListOptions::default()).unwrap();
        assert_eq!(names(&v), ["adir", "zdir", "b2.txt", "b10.txt"]);

        let all = list_dir(
            &d,
            &ListOptions {
                show_hidden: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            names(&all),
            ["adir", "zdir", ".hidden", "b2.txt", "b10.txt"]
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn sort_by_size_descending_keeps_dirs_first() {
        let d = tmpdir("size");
        fs::create_dir(d.join("dir")).unwrap();
        write(&d.join("small"), 1);
        write(&d.join("big"), 100);
        let o = ListOptions {
            sort: SortKey::Size,
            ascending: false,
            ..Default::default()
        };
        assert_eq!(names(&list_dir(&d, &o).unwrap()), ["dir", "big", "small"]);
        let o = ListOptions {
            dirs_first: false,
            ..o
        };
        assert_eq!(names(&list_dir(&d, &o).unwrap())[..2], ["big", "small"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn extension_rules() {
        let d = tmpdir("ext");
        for n in ["a.tar.gz", ".bashrc", "noext", "trailing."] {
            write(&d.join(n), 0);
        }
        let o = ListOptions {
            show_hidden: true,
            ..Default::default()
        };
        let v = list_dir(&d, &o).unwrap();
        let ext = |n: &str| {
            v.iter()
                .find(|e| e.name == n)
                .unwrap()
                .extension()
                .to_string()
        };
        assert_eq!(ext("a.tar.gz"), "gz");
        assert_eq!(ext(".bashrc"), "");
        assert_eq!(ext("noext"), "");
        assert_eq!(ext("trailing."), "");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn symlinks_are_described_without_following_for_kind() {
        let d = tmpdir("links");
        fs::create_dir(d.join("realdir")).unwrap();
        write(&d.join("realfile"), 7);
        symlink("realdir", d.join("to_dir")).unwrap();
        symlink("realfile", d.join("to_file")).unwrap();
        symlink("missing", d.join("dangling")).unwrap();

        let v = list_dir(&d, &ListOptions::default()).unwrap();
        let get = |n: &str| v.iter().find(|e| e.name == n).unwrap();

        let to_dir = get("to_dir");
        assert_eq!(to_dir.kind, EntryKind::Symlink);
        assert!(to_dir.is_dir_like() && !to_dir.link_broken);
        assert_eq!(to_dir.symlink_target.as_deref(), Some(Path::new("realdir")));

        let to_file = get("to_file");
        assert!(!to_file.is_dir_like());
        assert_eq!(to_file.size, 7);

        let dangling = get("dangling");
        assert!(dangling.link_broken && !dangling.is_dir_like());
        // dir-like entries (real and linked) sort before plain files
        assert_eq!(names(&v)[..2], ["realdir", "to_dir"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn mode_and_size_reported() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmpdir("mode");
        let f = d.join("f");
        write(&f, 5);
        fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
        let e = entry_for(&f).unwrap();
        assert_eq!((e.size, e.mode, e.kind), (5, 0o640, EntryKind::File));
        assert!(e.modified.is_some());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn errors_are_classified() {
        let d = tmpdir("err");
        assert!(matches!(
            list_dir(&d.join("nope"), &Default::default()),
            Err(FsError::NotFound(_))
        ));
        write(&d.join("file"), 1);
        assert!(matches!(
            list_dir(&d.join("file"), &Default::default()),
            Err(FsError::NotADirectory(_))
        ));
        let _ = fs::remove_dir_all(&d);
    }
}
