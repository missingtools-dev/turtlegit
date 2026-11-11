//! Parser for `git status --porcelain=v2 --branch -z`.
//!
//! The parser is a pure function over bytes. Paths are kept as raw bytes
//! (`PathBuf` on Unix), so file names with spaces, newlines, non-UTF-8 bytes or a
//! leading dash survive. Paths are relative to the repository root.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use super::status::FileStatus;
use super::GitCommand;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Unmodified,
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Unmerged,
}

impl ChangeKind {
    pub fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            b'.' => Self::Unmodified,
            b'M' => Self::Modified,
            b'A' => Self::Added,
            b'D' => Self::Deleted,
            b'R' => Self::Renamed,
            b'C' => Self::Copied,
            b'T' => Self::TypeChanged,
            b'U' => Self::Unmerged,
            _ => return None,
        })
    }

    /// Single-letter code as in `XY`, `.` for unmodified.
    pub fn letter(self) -> char {
        match self {
            Self::Unmodified => '.',
            Self::Modified => 'M',
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Renamed => 'R',
            Self::Copied => 'C',
            Self::TypeChanged => 'T',
            Self::Unmerged => 'U',
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// Ordinary change or rename/copy (see `orig_path`).
    Changed,
    Unmerged,
    Untracked,
    Ignored,
}

/// Which side did what in an unmerged entry (`XY` of a `u` record).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    BothDeleted,
    AddedByUs,
    DeletedByThem,
    AddedByThem,
    DeletedByUs,
    BothAdded,
    BothModified,
}

impl ConflictKind {
    fn from_xy(x: u8, y: u8) -> Option<Self> {
        Some(match (x, y) {
            (b'D', b'D') => Self::BothDeleted,
            (b'A', b'U') => Self::AddedByUs,
            (b'U', b'D') => Self::DeletedByThem,
            (b'U', b'A') => Self::AddedByThem,
            (b'D', b'U') => Self::DeletedByUs,
            (b'A', b'A') => Self::BothAdded,
            (b'U', b'U') => Self::BothModified,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    pub kind: EntryKind,
    /// Staged column (X).
    pub index: ChangeKind,
    /// Unstaged column (Y).
    pub worktree: ChangeKind,
    /// Relative to the repository root. For untracked/ignored directories listed
    /// collapsed by git (`dir/`) the trailing slash is kept; see [`Self::is_dir_marker`].
    pub path: PathBuf,
    /// Original path of a rename/copy.
    pub orig_path: Option<PathBuf>,
    /// Similarity score of a rename/copy (percent).
    pub score: Option<u16>,
    /// Raw 4-char submodule state (`S<c><m><u>`) when the entry is a submodule.
    pub submodule: Option<String>,
    pub conflict: Option<ConflictKind>,
}

impl StatusEntry {
    /// True for collapsed `dir/` entries of untracked or ignored directories.
    pub fn is_dir_marker(&self) -> bool {
        self.path.as_os_str().as_bytes().last() == Some(&b'/')
    }

    /// Path without a trailing slash.
    pub fn clean_path(&self) -> &Path {
        let b = self.path.as_os_str().as_bytes();
        match b.strip_suffix(b"/") {
            Some(s) => Path::new(OsStr::from_bytes(s)),
            None => &self.path,
        }
    }

    pub fn is_staged(&self) -> bool {
        self.kind == EntryKind::Changed && self.index != ChangeKind::Unmodified
    }

    pub fn is_unstaged(&self) -> bool {
        self.kind == EntryKind::Changed && self.worktree != ChangeKind::Unmodified
    }

    /// Mapping onto the single overlay state shown in panes.
    pub fn file_status(&self) -> FileStatus {
        match self.kind {
            EntryKind::Unmerged => FileStatus::Conflicted,
            EntryKind::Untracked => FileStatus::Untracked,
            EntryKind::Ignored => FileStatus::Ignored,
            EntryKind::Changed => {
                use ChangeKind::*;
                let (i, w) = (self.index, self.worktree);
                if i == Added {
                    FileStatus::Added
                } else if matches!(i, Renamed | Copied) || matches!(w, Renamed | Copied) {
                    FileStatus::Renamed
                } else if i == Deleted || w == Deleted {
                    FileStatus::Deleted
                } else if i == Unmodified && w == Unmodified {
                    FileStatus::Unmodified
                } else {
                    FileStatus::Modified
                }
            }
        }
    }
}

/// `# branch.*` header lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchHeader {
    /// Commit id of HEAD, `None` for an unborn branch.
    pub oid: Option<String>,
    /// Branch name, `None` when HEAD is detached.
    pub head: Option<String>,
    pub detached: bool,
    /// Tag that points exactly at a detached HEAD (filled by the status service, not by git status).
    pub tag: Option<String>,
    pub upstream: Option<String>,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
}

impl BranchHeader {
    /// Branch name; when detached the tag at HEAD, else the short hash.
    pub fn display_name(&self) -> Option<String> {
        if let Some(h) = &self.head {
            Some(h.clone())
        } else if let (true, Some(t)) = (self.detached, &self.tag) {
            Some(t.clone())
        } else if self.detached {
            self.oid.as_ref().map(|o| o.chars().take(7).collect())
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedStatus {
    pub branch: BranchHeader,
    pub entries: Vec<StatusEntry>,
    /// Entries dropped because `parse_limited` hit its limit.
    pub truncated: bool,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("malformed porcelain v2 status record: {0}")]
pub struct StatusParseError(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UntrackedMode {
    All,
    Normal,
    No,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoredMode {
    No,
    /// Ignored directories are reported collapsed (`dir/`): cheap on huge trees.
    Traditional,
    /// `--ignored=matching`: like traditional but also lists directories that match an
    /// ignore pattern as a whole.
    Matching,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusOptions {
    pub untracked: UntrackedMode,
    pub ignored: IgnoredMode,
}

impl Default for StatusOptions {
    fn default() -> Self {
        Self {
            untracked: UntrackedMode::All,
            ignored: IgnoredMode::No,
        }
    }
}

/// `git status --porcelain=v2 --branch -z ...` run in `root`.
pub fn status_command(root: &Path, opts: &StatusOptions) -> GitCommand {
    let mut args = vec![
        "status".to_string(),
        "--porcelain=v2".into(),
        "--branch".into(),
        "-z".into(),
    ];
    args.push(
        match opts.untracked {
            UntrackedMode::All => "--untracked-files=all",
            UntrackedMode::Normal => "--untracked-files=normal",
            UntrackedMode::No => "--untracked-files=no",
        }
        .into(),
    );
    match opts.ignored {
        IgnoredMode::No => {}
        IgnoredMode::Traditional => args.push("--ignored=traditional".into()),
        IgnoredMode::Matching => args.push("--ignored=matching".into()),
    }
    GitCommand::new(args).cwd(root)
}

pub fn parse(bytes: &[u8]) -> Result<ParsedStatus, StatusParseError> {
    parse_limited(bytes, usize::MAX)
}

/// Like [`parse`] but keeps at most `max_entries` entries (sets `truncated`).
pub fn parse_limited(bytes: &[u8], max_entries: usize) -> Result<ParsedStatus, StatusParseError> {
    let mut out = ParsedStatus::default();
    let mut records = bytes.split(|&b| b == 0);
    while let Some(rec) = records.next() {
        if rec.is_empty() {
            continue;
        }
        let bad = || StatusParseError(String::from_utf8_lossy(rec).into_owned());
        let keep = out.entries.len() < max_entries;
        match rec[0] {
            b'#' => parse_header(rec, &mut out.branch),
            b'1' => {
                let f = fields(rec, 9);
                if f.len() < 9 {
                    return Err(bad());
                }
                let (x, y) = xy(f[1]).ok_or_else(bad)?;
                if keep {
                    out.entries.push(StatusEntry {
                        kind: EntryKind::Changed,
                        index: x,
                        worktree: y,
                        path: path_of(f[8]),
                        orig_path: None,
                        score: None,
                        submodule: submodule(f[2]),
                        conflict: None,
                    });
                } else {
                    out.truncated = true;
                }
            }
            b'2' => {
                let f = fields(rec, 10);
                if f.len() < 10 {
                    return Err(bad());
                }
                let (x, y) = xy(f[1]).ok_or_else(bad)?;
                // The original path is the next NUL-separated record.
                let orig = records.next().ok_or_else(bad)?;
                let score = std::str::from_utf8(&f[8][1.min(f[8].len())..])
                    .ok()
                    .and_then(|s| s.parse().ok());
                if keep {
                    out.entries.push(StatusEntry {
                        kind: EntryKind::Changed,
                        index: x,
                        worktree: y,
                        path: path_of(f[9]),
                        orig_path: Some(path_of(orig)),
                        score,
                        submodule: submodule(f[2]),
                        conflict: None,
                    });
                } else {
                    out.truncated = true;
                }
            }
            b'u' => {
                let f = fields(rec, 11);
                if f.len() < 11 || f[1].len() != 2 {
                    return Err(bad());
                }
                if keep {
                    out.entries.push(StatusEntry {
                        kind: EntryKind::Unmerged,
                        index: ChangeKind::Unmerged,
                        worktree: ChangeKind::Unmerged,
                        path: path_of(f[10]),
                        orig_path: None,
                        score: None,
                        submodule: submodule(f[2]),
                        conflict: ConflictKind::from_xy(f[1][0], f[1][1]),
                    });
                } else {
                    out.truncated = true;
                }
            }
            b'?' | b'!' => {
                if rec.len() < 3 {
                    return Err(bad());
                }
                if keep {
                    let untracked = rec[0] == b'?';
                    out.entries.push(StatusEntry {
                        kind: if untracked {
                            EntryKind::Untracked
                        } else {
                            EntryKind::Ignored
                        },
                        index: ChangeKind::Unmodified,
                        worktree: ChangeKind::Unmodified,
                        path: path_of(&rec[2..]),
                        orig_path: None,
                        score: None,
                        submodule: None,
                        conflict: None,
                    });
                } else {
                    out.truncated = true;
                }
            }
            _ => return Err(bad()),
        }
    }
    Ok(out)
}

fn fields(rec: &[u8], n: usize) -> Vec<&[u8]> {
    rec.splitn(n, |&b| b == b' ').collect()
}

fn xy(f: &[u8]) -> Option<(ChangeKind, ChangeKind)> {
    if f.len() != 2 {
        return None;
    }
    Some((ChangeKind::from_byte(f[0])?, ChangeKind::from_byte(f[1])?))
}

fn submodule(f: &[u8]) -> Option<String> {
    (f.first() == Some(&b'S')).then(|| String::from_utf8_lossy(f).into_owned())
}

fn path_of(b: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(b))
}

fn parse_header(rec: &[u8], br: &mut BranchHeader) {
    let line = String::from_utf8_lossy(rec);
    let line = line.trim_start_matches("# ");
    let Some((key, val)) = line.split_once(' ') else {
        return;
    };
    match key {
        "branch.oid" => br.oid = (val != "(initial)").then(|| val.to_string()),
        "branch.head" => {
            if val == "(detached)" {
                br.detached = true;
            } else {
                br.head = Some(val.to_string());
            }
        }
        "branch.upstream" => br.upstream = Some(val.to_string()),
        "branch.ab" => {
            for part in val.split(' ') {
                if let Some(a) = part.strip_prefix('+') {
                    br.ahead = a.parse().ok();
                } else if let Some(b) = part.strip_prefix('-') {
                    br.behind = b.parse().ok();
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::git::GitService;

    const OID: &str = "1111111111111111111111111111111111111111";

    fn rec1(xy: &str, path: &str) -> String {
        format!("1 {xy} N... 100644 100644 100644 {OID} {OID} {path}\0")
    }

    #[test]
    fn parses_headers() {
        let s = format!(
            "# branch.oid {OID}\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +3 -1\0"
        );
        let p = parse(s.as_bytes()).unwrap();
        assert_eq!(p.branch.head.as_deref(), Some("main"));
        assert_eq!(p.branch.upstream.as_deref(), Some("origin/main"));
        assert_eq!((p.branch.ahead, p.branch.behind), (Some(3), Some(1)));
        assert!(p.entries.is_empty());
    }

    #[test]
    fn parses_initial_and_detached() {
        let p = parse(b"# branch.oid (initial)\0# branch.head main\0").unwrap();
        assert_eq!(p.branch.oid, None);
        assert_eq!(p.branch.display_name().as_deref(), Some("main"));
        let s = format!("# branch.oid {OID}\0# branch.head (detached)\0");
        let p = parse(s.as_bytes()).unwrap();
        assert!(p.branch.detached);
        assert_eq!(p.branch.display_name().as_deref(), Some("1111111"));
    }

    #[test]
    fn parses_ordinary_with_spaces_and_newline() {
        let s = rec1(".M", "a b.txt") + &rec1("A.", "line\nbreak") + &rec1("MD", "-dash");
        let p = parse(s.as_bytes()).unwrap();
        assert_eq!(p.entries.len(), 3);
        assert_eq!(p.entries[0].path, PathBuf::from("a b.txt"));
        assert_eq!(p.entries[0].worktree, ChangeKind::Modified);
        assert!(!p.entries[0].is_staged() && p.entries[0].is_unstaged());
        assert_eq!(p.entries[1].path, PathBuf::from("line\nbreak"));
        assert_eq!(p.entries[1].file_status(), FileStatus::Added);
        assert_eq!(p.entries[2].path, PathBuf::from("-dash"));
        assert!(p.entries[2].is_staged() && p.entries[2].is_unstaged());
        assert_eq!(p.entries[2].file_status(), FileStatus::Deleted);
    }

    #[test]
    fn parses_rename_with_orig_path() {
        let s = format!(
            "2 R. N... 100644 100644 100644 {OID} {OID} R100 new name\0old name\0{}",
            rec1(".M", "after")
        );
        let p = parse(s.as_bytes()).unwrap();
        assert_eq!(p.entries.len(), 2);
        let e = &p.entries[0];
        assert_eq!(e.path, PathBuf::from("new name"));
        assert_eq!(e.orig_path, Some(PathBuf::from("old name")));
        assert_eq!(e.score, Some(100));
        assert_eq!(e.file_status(), FileStatus::Renamed);
        assert_eq!(p.entries[1].path, PathBuf::from("after"));
    }

    #[test]
    fn parses_unmerged_untracked_ignored() {
        let s = format!(
            "u UU N... 100644 100644 100644 100644 {OID} {OID} {OID} conflict file\0? un tracked\0! target/\0! x.o\0"
        );
        let p = parse(s.as_bytes()).unwrap();
        assert_eq!(p.entries[0].kind, EntryKind::Unmerged);
        assert_eq!(p.entries[0].conflict, Some(ConflictKind::BothModified));
        assert_eq!(p.entries[0].file_status(), FileStatus::Conflicted);
        assert_eq!(p.entries[0].path, PathBuf::from("conflict file"));
        assert_eq!(p.entries[1].file_status(), FileStatus::Untracked);
        assert_eq!(p.entries[1].path, PathBuf::from("un tracked"));
        assert_eq!(p.entries[2].file_status(), FileStatus::Ignored);
        assert!(p.entries[2].is_dir_marker());
        assert_eq!(p.entries[2].clean_path(), Path::new("target"));
        assert!(!p.entries[3].is_dir_marker());
    }

    #[test]
    fn rejects_garbage_and_limits() {
        assert!(parse(b"zzz\0").is_err());
        assert!(parse(b"1 XX bad\0").is_err());
        let s = rec1(".M", "a") + &rec1(".M", "b") + &rec1(".M", "c");
        let p = parse_limited(s.as_bytes(), 2).unwrap();
        assert_eq!(p.entries.len(), 2);
        assert!(p.truncated);
    }

    #[test]
    fn empty_output_is_ok() {
        assert_eq!(parse(b"").unwrap(), ParsedStatus::default());
    }

    #[test]
    fn real_repo_status_with_unusual_names() {
        let r = TestRepo::new();
        r.write("tracked.txt", "one\n");
        r.write(
            "old.txt",
            "some content that is long enough\nfor rename detection\n",
        );
        r.write("mod me.txt", "x\n");
        r.write(".gitignore", "*.o\nbuild/\n");
        r.commit_all("init");

        r.git(&["mv", "old.txt", "renamed ü.txt"]);
        r.write("mod me.txt", "y\n");
        r.write("-leading dash", "u\n");
        r.write("new\nline.txt", "u\n");
        r.write("ünï.txt", "u\n");
        r.write("sub dir/inner file.txt", "u\n");
        r.write("junk.o", "");
        r.write("build/out.bin", "");
        r.git(&["add", "ünï.txt"]);

        let out = GitService::new()
            .run_checked(
                &status_command(
                    r.path(),
                    &StatusOptions {
                        untracked: UntrackedMode::All,
                        ignored: IgnoredMode::Matching,
                    },
                ),
                None,
            )
            .unwrap();
        let p = parse(&out.stdout).unwrap();
        assert_eq!(p.branch.head.as_deref(), Some("main"));
        let find = |name: &str| {
            p.entries
                .iter()
                .find(|e| e.path == Path::new(name))
                .unwrap_or_else(|| panic!("{name} missing in {:?}", p.entries))
        };
        let ren = find("renamed ü.txt");
        assert_eq!(ren.orig_path.as_deref(), Some(Path::new("old.txt")));
        assert_eq!(ren.file_status(), FileStatus::Renamed);
        assert_eq!(find("mod me.txt").file_status(), FileStatus::Modified);
        assert_eq!(find("-leading dash").file_status(), FileStatus::Untracked);
        assert_eq!(find("new\nline.txt").file_status(), FileStatus::Untracked);
        assert_eq!(find("ünï.txt").file_status(), FileStatus::Added);
        assert_eq!(
            find("sub dir/inner file.txt").file_status(),
            FileStatus::Untracked
        );
        assert_eq!(find("junk.o").file_status(), FileStatus::Ignored);
        assert_eq!(find("build/").file_status(), FileStatus::Ignored);
    }

    #[test]
    fn real_repo_conflict_is_unmerged() {
        let r = TestRepo::new();
        r.write("f.txt", "base\n");
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "side"]);
        r.write("f.txt", "side\n");
        r.commit_all("side");
        r.git(&["checkout", "-q", "main"]);
        r.write("f.txt", "main\n");
        r.commit_all("main");
        assert!(!r.git_ok(&["merge", "side"]));
        let out = GitService::new()
            .run_checked(&status_command(r.path(), &StatusOptions::default()), None)
            .unwrap();
        let p = parse(&out.stdout).unwrap();
        assert_eq!(p.entries.len(), 1);
        assert_eq!(p.entries[0].conflict, Some(ConflictKind::BothModified));
    }
}
