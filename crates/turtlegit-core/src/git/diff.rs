//! Unified diff parser and command builders.
//!
//! [`parse_unified`] is a pure function over the bytes of `git diff` /
//! `git show` output (without color). Builders always pass `--no-color
//! --no-ext-diff --no-textconv` and force the `a/` `b/` prefixes so the parser
//! sees one stable format whatever the user's config says. Combined diffs of
//! merge commits (`diff --cc`) are recognised as files but their hunks are not
//! parsed; the builders avoid them by diffing against the first parent.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use super::GitCommand;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Add,
    Delete,
    /// `\ No newline at end of file` marker (applies to the previous line).
    NoNewline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    /// Line text without the leading `+`/`-`/space marker and without the
    /// terminating newline (a `\r` of CRLF files is kept).
    pub content: String,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    /// Text after the second `@@` (usually the enclosing function).
    pub section: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    /// `None` for added files.
    pub old_path: Option<PathBuf>,
    /// `None` for deleted files.
    pub new_path: Option<PathBuf>,
    pub status: DiffStatus,
    pub old_mode: Option<String>,
    pub new_mode: Option<String>,
    /// Similarity percent for renames/copies.
    pub similarity: Option<u8>,
    pub binary: bool,
    /// Combined (merge) diff whose hunks were skipped.
    pub combined: bool,
    pub hunks: Vec<Hunk>,
}

impl DiffFile {
    /// The path to display: the new one, or the old one for deletions.
    pub fn path(&self) -> &Path {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or(Path::new(""))
    }

    pub fn mode_changed(&self) -> bool {
        matches!((&self.old_mode, &self.new_mode), (Some(a), Some(b)) if a != b)
    }

    pub fn added_lines(&self) -> usize {
        self.count(LineKind::Add)
    }

    pub fn deleted_lines(&self) -> usize {
        self.count(LineKind::Delete)
    }

    fn count(&self, k: LineKind) -> usize {
        self.hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.kind == k)
            .count()
    }
}

/// Undo git's C-style quoting of a path (`"a\tb\303\274"`); unquoted input is returned as is.
pub fn unquote_c(s: &[u8]) -> Vec<u8> {
    let Some(inner) = s.strip_prefix(b"\"").and_then(|r| r.strip_suffix(b"\"")) else {
        return s.to_vec();
    };
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        let c = inner[i];
        if c != b'\\' || i + 1 >= inner.len() {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        match inner[i] {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(7),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'v' => out.push(11),
            d @ b'0'..=b'7' => {
                let mut v = u32::from(d - b'0');
                let mut n = 1;
                while n < 3 && i + 1 < inner.len() && matches!(inner[i + 1], b'0'..=b'7') {
                    i += 1;
                    v = v * 8 + u32::from(inner[i] - b'0');
                    n += 1;
                }
                out.push((v & 0xff) as u8);
            }
            other => out.push(other), // \\ and \"
        }
        i += 1;
    }
    out
}

fn path_from(b: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(&unquote_c(b)))
}

/// Path from a `---`/`+++` line: strip the `a/`/`b/` prefix and git's trailing TAB.
fn header_path(rest: &[u8]) -> Option<PathBuf> {
    let rest = rest.strip_suffix(b"\t").unwrap_or(rest);
    if rest == b"/dev/null" {
        return None;
    }
    let un = unquote_c(rest);
    let stripped = un
        .strip_prefix(b"a/")
        .or_else(|| un.strip_prefix(b"b/"))
        .unwrap_or(&un);
    Some(PathBuf::from(OsStr::from_bytes(stripped)))
}

/// `diff --git a/P b/P` -> P when both sides are identical (not a rename).
fn paths_from_diff_line(rest: &[u8]) -> Option<(PathBuf, PathBuf)> {
    if rest.starts_with(b"\"") {
        // Quoted first name: find its closing quote (skipping escapes).
        let mut i = 1;
        while i < rest.len() {
            match rest[i] {
                b'\\' => i += 2,
                b'"' => break,
                _ => i += 1,
            }
        }
        let first = rest.get(..=i)?;
        let second = rest.get(i + 2..)?;
        return Some((strip_ab(&unquote_c(first)), strip_ab(&unquote_c(second))));
    }
    // Unquoted: "a/X b/Y"; with X == Y the split is at the middle.
    let n = rest.len();
    if n >= 5 && (n - 5).is_multiple_of(2) {
        let len = (n - 5) / 2;
        let (l, r) = (&rest[..len + 2], &rest[len + 3..]);
        if rest[len + 2] == b' ' && l.starts_with(b"a/") && r.starts_with(b"b/") && l[2..] == r[2..]
        {
            return Some((strip_ab(l), strip_ab(r)));
        }
    }
    None
}

fn strip_ab(b: &[u8]) -> PathBuf {
    let s = b
        .strip_prefix(b"a/")
        .or_else(|| b.strip_prefix(b"b/"))
        .unwrap_or(b);
    PathBuf::from(OsStr::from_bytes(s))
}

fn parse_hunk_header(line: &[u8]) -> Option<Hunk> {
    // @@ -a[,b] +c[,d] @@ section
    let s = std::str::from_utf8(line).ok()?;
    let rest = s.strip_prefix("@@ -")?;
    let (ranges, section) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let range = |r: &str| -> Option<(u32, u32)> {
        match r.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (old_start, old_lines) = range(old)?;
    let (new_start, new_lines) = range(new)?;
    Some(Hunk {
        old_start,
        old_lines,
        new_start,
        new_lines,
        section: section.trim_start().to_string(),
        lines: Vec::new(),
    })
}

pub fn parse_unified(bytes: &[u8]) -> Vec<DiffFile> {
    let mut lines: Vec<&[u8]> = bytes.split(|&b| b == b'\n').collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let mut files = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        if let Some(rest) = l.strip_prefix(b"diff --git ") {
            let (file, next) = parse_file(&lines, i, paths_from_diff_line(rest));
            files.push(file);
            i = next;
        } else if let Some(rest) = l
            .strip_prefix(b"diff --cc ")
            .or_else(|| l.strip_prefix(b"diff --combined "))
        {
            let p = path_from(rest);
            let mut f = DiffFile {
                old_path: Some(p.clone()),
                new_path: Some(p),
                status: DiffStatus::Modified,
                old_mode: None,
                new_mode: None,
                similarity: None,
                binary: false,
                combined: true,
                hunks: Vec::new(),
            };
            i += 1;
            while i < lines.len() && !lines[i].starts_with(b"diff ") {
                if lines[i].starts_with(b"Binary files ") {
                    f.binary = true;
                }
                i += 1;
            }
            files.push(f);
        } else {
            i += 1;
        }
    }
    files
}

fn parse_file(
    lines: &[&[u8]],
    start: usize,
    header_paths: Option<(PathBuf, PathBuf)>,
) -> (DiffFile, usize) {
    let mut f = DiffFile {
        old_path: header_paths.as_ref().map(|p| p.0.clone()),
        new_path: header_paths.map(|p| p.1),
        status: DiffStatus::Modified,
        old_mode: None,
        new_mode: None,
        similarity: None,
        binary: false,
        combined: false,
        hunks: Vec::new(),
    };
    let (mut rename_from, mut rename_to): (Option<PathBuf>, Option<PathBuf>) = (None, None);
    let mut minus: Option<Option<PathBuf>> = None;
    let mut plus: Option<Option<PathBuf>> = None;
    let mut i = start + 1;
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();

    while i < lines.len() {
        let l = lines[i];
        if l.starts_with(b"diff ") {
            break;
        }
        if l.starts_with(b"@@ ") {
            let Some(mut h) = parse_hunk_header(l) else {
                i += 1;
                continue;
            };
            i += 1;
            let (mut old_no, mut new_no) = (h.old_start, h.new_start);
            let (mut old_rem, mut new_rem) = (h.old_lines, h.new_lines);
            while i < lines.len() {
                let l = lines[i];
                if l.first() == Some(&b'\\') {
                    h.lines.push(DiffLine {
                        kind: LineKind::NoNewline,
                        content: String::from_utf8_lossy(&l[1..]).trim().to_string(),
                        old_no: None,
                        new_no: None,
                    });
                    i += 1;
                    continue;
                }
                if old_rem == 0 && new_rem == 0 {
                    break;
                }
                let (kind, content) = match l.first() {
                    Some(b'+') => (LineKind::Add, &l[1..]),
                    Some(b'-') => (LineKind::Delete, &l[1..]),
                    Some(b' ') => (LineKind::Context, &l[1..]),
                    None => (LineKind::Context, l), // context line whose space was stripped
                    _ => break,
                };
                let (o, n) = match kind {
                    LineKind::Add => {
                        new_rem = new_rem.saturating_sub(1);
                        new_no += 1;
                        (None, Some(new_no - 1))
                    }
                    LineKind::Delete => {
                        old_rem = old_rem.saturating_sub(1);
                        old_no += 1;
                        (Some(old_no - 1), None)
                    }
                    _ => {
                        old_rem = old_rem.saturating_sub(1);
                        new_rem = new_rem.saturating_sub(1);
                        old_no += 1;
                        new_no += 1;
                        (Some(old_no - 1), Some(new_no - 1))
                    }
                };
                h.lines.push(DiffLine {
                    kind,
                    content: String::from_utf8_lossy(content).into_owned(),
                    old_no: o,
                    new_no: n,
                });
                i += 1;
            }
            f.hunks.push(h);
            continue;
        }
        if f.hunks.is_empty() {
            if let Some(r) = l.strip_prefix(b"old mode ") {
                f.old_mode = Some(text(r));
            } else if let Some(r) = l.strip_prefix(b"new mode ") {
                f.new_mode = Some(text(r));
            } else if let Some(r) = l.strip_prefix(b"deleted file mode ") {
                f.status = DiffStatus::Deleted;
                f.old_mode = Some(text(r));
            } else if let Some(r) = l.strip_prefix(b"new file mode ") {
                f.status = DiffStatus::Added;
                f.new_mode = Some(text(r));
            } else if let Some(r) = l.strip_prefix(b"similarity index ") {
                f.similarity = text(r).trim_end_matches('%').parse().ok();
            } else if let Some(r) = l.strip_prefix(b"rename from ") {
                f.status = DiffStatus::Renamed;
                rename_from = Some(path_from(r));
            } else if let Some(r) = l.strip_prefix(b"rename to ") {
                rename_to = Some(path_from(r));
            } else if let Some(r) = l.strip_prefix(b"copy from ") {
                f.status = DiffStatus::Copied;
                rename_from = Some(path_from(r));
            } else if let Some(r) = l.strip_prefix(b"copy to ") {
                rename_to = Some(path_from(r));
            } else if let Some(r) = l.strip_prefix(b"index ") {
                // `index a..b 100644`: the mode appears here when unchanged.
                if let Some(mode) = text(r).split(' ').nth(1) {
                    f.old_mode.get_or_insert_with(|| mode.to_string());
                    f.new_mode.get_or_insert_with(|| mode.to_string());
                }
            } else if let Some(r) = l.strip_prefix(b"--- ") {
                minus = Some(header_path(r));
            } else if let Some(r) = l.strip_prefix(b"+++ ") {
                plus = Some(header_path(r));
            } else if l.starts_with(b"Binary files ") || l.starts_with(b"GIT binary patch") {
                f.binary = true;
            }
        }
        i += 1;
    }

    // Authoritative paths from the detailed header lines.
    if let (Some(a), Some(b)) = (rename_from, rename_to) {
        f.old_path = Some(a);
        f.new_path = Some(b);
    }
    if let Some(m) = minus {
        if f.status != DiffStatus::Renamed {
            f.old_path = m;
        }
    }
    if let Some(p) = plus {
        if f.status != DiffStatus::Renamed {
            f.new_path = p;
        }
    }
    match f.status {
        DiffStatus::Added => f.old_path = None,
        DiffStatus::Deleted => f.new_path = None,
        _ => {}
    }
    (f, i)
}

/// One line of `--numstat -z` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumStat {
    /// `None` for binary files.
    pub added: Option<u32>,
    pub deleted: Option<u32>,
    pub path: PathBuf,
    pub orig_path: Option<PathBuf>,
}

/// Parse `git diff --numstat -z` (`added\tdeleted\tpath\0`, renames as
/// `added\tdeleted\t\0old\0new\0`).
pub fn parse_numstat_z(bytes: &[u8]) -> Vec<NumStat> {
    let mut out = Vec::new();
    let mut toks = bytes.split(|&b| b == 0);
    while let Some(t) = toks.next() {
        if t.is_empty() {
            continue;
        }
        let mut f = t.splitn(3, |&b| b == b'\t');
        let (Some(a), Some(d), Some(p)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let num = |b: &[u8]| std::str::from_utf8(b).ok().and_then(|s| s.parse().ok());
        let path_of = |b: &[u8]| PathBuf::from(OsStr::from_bytes(b));
        if p.is_empty() {
            let (Some(old), Some(new)) = (toks.next(), toks.next()) else {
                break;
            };
            out.push(NumStat {
                added: num(a),
                deleted: num(d),
                path: path_of(new),
                orig_path: Some(path_of(old)),
            });
        } else {
            out.push(NumStat {
                added: num(a),
                deleted: num(d),
                path: path_of(p),
                orig_path: None,
            });
        }
    }
    out
}

// ---- builders ---------------------------------------------------------------

/// Common flags for machine-readable output.
fn base(sub: &str, context: Option<u32>) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = vec![
        sub.into(),
        "--no-color".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--src-prefix=a/".into(),
        "--dst-prefix=b/".into(),
        "-M".into(),
    ];
    if let Some(n) = context {
        a.push(format!("--unified={n}").into());
    }
    a
}

fn with_paths(mut a: Vec<std::ffi::OsString>, paths: &[&Path]) -> Vec<std::ffi::OsString> {
    if !paths.is_empty() {
        a.push("--".into());
        a.extend(paths.iter().map(|p| p.as_os_str().to_owned()));
    }
    a
}

/// What to compare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffTarget {
    /// Working tree vs index (unstaged changes).
    WorktreeVsIndex,
    /// Index vs HEAD (staged changes).
    IndexVsHead,
    /// Working tree vs HEAD (everything uncommitted).
    WorktreeVsHead,
    /// Between two revisions.
    Between(String, String),
    /// A commit against its first parent (`git show`); works for the root commit.
    Commit(String),
}

/// Build a unified-diff command. `numstat` instead produces `--numstat -z`.
pub fn diff_command(
    cwd: &Path,
    target: &DiffTarget,
    paths: &[&Path],
    context: Option<u32>,
) -> GitCommand {
    let mut a = match target {
        DiffTarget::Commit(_) => {
            let mut a = base("show", context);
            a.push("--format=".into());
            a.push("--first-parent".into());
            a
        }
        _ => base("diff", context),
    };
    match target {
        DiffTarget::WorktreeVsIndex => {}
        DiffTarget::IndexVsHead => a.push("--cached".into()),
        DiffTarget::WorktreeVsHead => {
            a.push("--end-of-options".into());
            a.push("HEAD".into());
        }
        DiffTarget::Between(x, y) => {
            a.push("--end-of-options".into());
            a.push(x.into());
            a.push(y.into());
        }
        DiffTarget::Commit(c) => {
            a.push("--end-of-options".into());
            a.push(c.into());
        }
    }
    GitCommand::new(with_paths(a, paths)).cwd(cwd)
}

/// `--numstat -z` variant of [`diff_command`] (cheap summary for file lists).
pub fn numstat_command(cwd: &Path, target: &DiffTarget, paths: &[&Path]) -> GitCommand {
    let mut c = diff_command(cwd, target, paths, None);
    // Insert right after the subcommand so it precedes `--end-of-options`/`--`.
    c.args.insert(1, "-z".into());
    c.args.insert(2, "--numstat".into());
    c
}

/// Raw content of `path` at `rev` (`git show rev:path`); `path` is relative to
/// the repository root.
pub fn file_at_revision(cwd: &Path, rev: &str, path: &Path) -> GitCommand {
    let mut spec = std::ffi::OsString::from(rev);
    spec.push(":");
    spec.push(path.as_os_str());
    GitCommand::new([
        std::ffi::OsString::from("show"),
        "--end-of-options".into(),
        spec,
    ])
    .cwd(cwd)
}

#[cfg(test)]
#[allow(clippy::octal_escapes)] // NUL separators in byte fixtures
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::git::GitService;

    #[test]
    fn unquote_cases() {
        assert_eq!(unquote_c(b"plain"), b"plain");
        assert_eq!(unquote_c(b"\"a\\tb\\\"c\\\\\""), b"a\tb\"c\\");
        assert_eq!(unquote_c(b"\"\\303\\274\""), "ü".as_bytes());
        assert_eq!(unquote_c(b"\"a\\nb\""), b"a\nb");
    }

    const BASIC: &str = "\
diff --git a/src/main.rs b/src/main.rs
index 1111111..2222222 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,4 +1,5 @@ fn main() {
 keep
-old
+new
+extra
 tail
\\ No newline at end of file
@@ -10 +11 @@
-x
+y
";

    #[test]
    fn basic_hunks_and_line_numbers() {
        let f = parse_unified(BASIC.as_bytes());
        assert_eq!(f.len(), 1);
        let f = &f[0];
        assert_eq!(f.path(), Path::new("src/main.rs"));
        assert_eq!(f.status, DiffStatus::Modified);
        assert_eq!(f.old_mode.as_deref(), Some("100644"));
        assert!(!f.mode_changed());
        assert_eq!(f.hunks.len(), 2);
        let h = &f.hunks[0];
        assert_eq!(
            (h.old_start, h.old_lines, h.new_start, h.new_lines),
            (1, 4, 1, 5)
        );
        assert_eq!(h.section, "fn main() {");
        let kinds: Vec<_> = h.lines.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            vec![
                LineKind::Context,
                LineKind::Delete,
                LineKind::Add,
                LineKind::Add,
                LineKind::Context,
                LineKind::NoNewline
            ]
        );
        assert_eq!(h.lines[1].old_no, Some(2));
        assert_eq!(h.lines[1].new_no, None);
        assert_eq!(h.lines[2].new_no, Some(2));
        assert_eq!(h.lines[4].old_no, Some(3));
        assert_eq!(h.lines[4].new_no, Some(4));
        let h2 = &f.hunks[1];
        assert_eq!(
            (h2.old_start, h2.old_lines, h2.new_start, h2.new_lines),
            (10, 1, 11, 1)
        );
        assert_eq!(f.added_lines(), 3);
        assert_eq!(f.deleted_lines(), 2);
    }

    #[test]
    fn rename_mode_binary_added_deleted_fixtures() {
        let d = "\
diff --git a/old name.txt b/new name.txt
similarity index 90%
rename from old name.txt
rename to new name.txt
index 1..2 100644
--- a/old name.txt\t
+++ b/new name.txt\t
@@ -1 +1 @@
-a
+b
diff --git a/script.sh b/script.sh
old mode 100644
new mode 100755
diff --git a/img.png b/img.png
index 1..2 100644
Binary files a/img.png and b/img.png differ
diff --git a/new.txt b/new.txt
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/new.txt
@@ -0,0 +1,2 @@
+one
+two
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 3333333..0000000
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
";
        let f = parse_unified(d.as_bytes());
        assert_eq!(f.len(), 5);
        assert_eq!(f[0].status, DiffStatus::Renamed);
        assert_eq!(f[0].old_path.as_deref(), Some(Path::new("old name.txt")));
        assert_eq!(f[0].new_path.as_deref(), Some(Path::new("new name.txt")));
        assert_eq!(f[0].similarity, Some(90));
        assert_eq!(f[0].hunks.len(), 1);
        assert!(f[1].mode_changed());
        assert_eq!(f[1].new_mode.as_deref(), Some("100755"));
        assert!(f[1].hunks.is_empty());
        assert!(f[2].binary);
        assert_eq!(f[2].path(), Path::new("img.png"));
        assert_eq!(f[3].status, DiffStatus::Added);
        assert_eq!(f[3].old_path, None);
        assert_eq!(f[3].added_lines(), 2);
        assert_eq!(f[4].status, DiffStatus::Deleted);
        assert_eq!(f[4].new_path, None);
        assert_eq!(f[4].old_path.as_deref(), Some(Path::new("gone.txt")));
    }

    #[test]
    fn content_lines_that_look_like_headers() {
        let d = "\
diff --git a/f b/f
--- a/f
+++ b/f
@@ -1,2 +1,2 @@
--- not a header
+++ not a header either
 diff --git a/x b/x
";
        let f = parse_unified(d.as_bytes());
        assert_eq!(f.len(), 1);
        // Hunk counts (2 old, 2 new) decide where the hunk ends, not the line text.
        assert_eq!(f[0].hunks[0].lines.len(), 3);
        assert_eq!(f[0].hunks[0].lines[2].kind, LineKind::Context);
        assert_eq!(f[0].hunks[0].lines[0].kind, LineKind::Delete);
        assert_eq!(f[0].hunks[0].lines[0].content, "-- not a header");
    }

    #[test]
    fn numstat_fixture() {
        let n = parse_numstat_z(b"3\t1\ta b.txt\0-\t-\timg.png\05\t0\t\0old\0new\0");
        assert_eq!(n.len(), 3);
        assert_eq!((n[0].added, n[0].deleted), (Some(3), Some(1)));
        assert_eq!(n[1].added, None);
        assert_eq!(n[2].orig_path, Some(PathBuf::from("old")));
        assert_eq!(n[2].path, PathBuf::from("new"));
    }

    fn run(r: &TestRepo, c: GitCommand) -> Vec<u8> {
        let _ = r;
        GitService::new().run_checked(&c, None).unwrap().stdout
    }

    #[test]
    fn real_repo_all_targets() {
        let r = TestRepo::new();
        r.write("a.txt", "1\n2\n3\n");
        r.write("sp ace/ünï\"q.txt", "x\n");
        r.write("-dash.txt", "d\n");
        r.write("run.sh", "#!/bin/sh\n");
        r.write("bin.dat", "bin\0ary\n");
        r.write(
            "big.txt",
            "line one\nline two\nline three\nline four\nline five\n",
        );
        let c1 = r.commit_all("one");

        r.write("a.txt", "1\nTWO\n3\n4");
        r.write("sp ace/ünï\"q.txt", "y\n");
        r.write("-dash.txt", "e\n");
        r.write("bin.dat", "bin\0changed\n");
        r.git(&["mv", "big.txt", "big renamed.txt"]);
        r.write("added.txt", "new\n");
        r.git(&["add", "added.txt"]);
        {
            use std::os::unix::fs::PermissionsExt;
            let p = r.path().join("run.sh");
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let wt = DiffTarget::WorktreeVsHead;

        let files = parse_unified(&run(&r, diff_command(r.path(), &wt, &[], None)));
        let by = |n: &str| {
            files
                .iter()
                .find(|f| f.path() == Path::new(n))
                .unwrap_or_else(|| {
                    panic!(
                        "{n} not in {:?}",
                        files.iter().map(|f| f.path()).collect::<Vec<_>>()
                    )
                })
        };
        let a = by("a.txt");
        assert_eq!(a.added_lines(), 2);
        assert_eq!(a.deleted_lines(), 1);
        assert!(a.hunks[0]
            .lines
            .iter()
            .any(|l| l.kind == LineKind::NoNewline));
        assert_eq!(by("sp ace/ünï\"q.txt").added_lines(), 1);
        assert_eq!(by("-dash.txt").added_lines(), 1);
        assert!(by("bin.dat").binary);
        assert_eq!(by("added.txt").status, DiffStatus::Added);
        assert!(by("run.sh").mode_changed());
        // git only detects the rename once both sides are in the index
        assert!(
            files.iter().any(|f| f.path() == Path::new("big.txt"))
                || files.iter().any(|f| f.status == DiffStatus::Renamed)
        );

        // unstaged-only vs staged-only
        let unstaged = parse_unified(&run(
            &r,
            diff_command(r.path(), &DiffTarget::WorktreeVsIndex, &[], Some(1)),
        ));
        assert!(unstaged.iter().all(|f| f.path() != Path::new("added.txt")));
        let staged = parse_unified(&run(
            &r,
            diff_command(r.path(), &DiffTarget::IndexVsHead, &[], None),
        ));
        assert!(staged.iter().any(|f| f.path() == Path::new("added.txt")));
        assert!(staged.iter().any(|f| f.status == DiffStatus::Renamed
            && f.old_path.as_deref() == Some(Path::new("big.txt"))));

        // path filter
        let one = parse_unified(&run(
            &r,
            diff_command(r.path(), &wt, &[Path::new("a.txt")], None),
        ));
        assert_eq!(one.len(), 1);

        // numstat
        let ns = parse_numstat_z(&run(&r, numstat_command(r.path(), &wt, &[])));
        assert!(ns
            .iter()
            .any(|n| n.path == Path::new("bin.dat") && n.added.is_none()));
        assert!(ns
            .iter()
            .any(|n| n.path == Path::new("a.txt") && n.added == Some(2)));
        assert!(ns.iter().any(|n| n.path == Path::new("sp ace/ünï\"q.txt")));

        // commits
        let c2 = r.commit_all("two");
        let between = parse_unified(&run(
            &r,
            diff_command(
                r.path(),
                &DiffTarget::Between(c1.clone(), c2.clone()),
                &[],
                None,
            ),
        ));
        assert!(between.len() >= 6);
        let show = parse_unified(&run(
            &r,
            diff_command(r.path(), &DiffTarget::Commit(c2.clone()), &[], None),
        ));
        assert_eq!(show.len(), between.len());
        let root = parse_unified(&run(
            &r,
            diff_command(r.path(), &DiffTarget::Commit(c1.clone()), &[], None),
        ));
        assert!(root.iter().all(|f| f.status == DiffStatus::Added));

        // file at revision
        let old = run(&r, file_at_revision(r.path(), &c1, Path::new("a.txt")));
        assert_eq!(old, b"1\n2\n3\n");
        let new = run(
            &r,
            file_at_revision(r.path(), "HEAD", Path::new("sp ace/ünï\"q.txt")),
        );
        assert_eq!(new, b"y\n");
    }

    #[test]
    fn quoted_rename_paths_real_repo() {
        let r = TestRepo::new();
        r.write(
            "tab\there.txt",
            "content content content\nmore content here\nand more\n",
        );
        r.commit_all("one");
        r.git(&["mv", "tab\there.txt", "new\nline.txt"]);
        let files = parse_unified(&run(
            &r,
            diff_command(r.path(), &DiffTarget::IndexVsHead, &[], None),
        ));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].status, DiffStatus::Renamed);
        assert_eq!(
            files[0].old_path.as_deref(),
            Some(Path::new("tab\there.txt"))
        );
        assert_eq!(
            files[0].new_path.as_deref(),
            Some(Path::new("new\nline.txt"))
        );
    }
}
