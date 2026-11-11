//! Model behind the Diff window (step 2.9), no UI code.
//!
//! * [`CompareMode`] says what is compared (working tree / index / HEAD / two revisions) and
//!   maps to the git command and to the two content [`Side`]s.
//! * [`list_changes`] returns the changed files ([`Change`]) via `git diff --raw -z -M`
//!   (renames with similarity, modes, submodule ids) plus untracked files for modes whose new
//!   side is the working tree.
//! * [`load_change`] reads **both** sides of one change (a renamed file is diffed old path at
//!   the old side against new path at the new side) and returns [`Loaded`]: text, a binary
//!   note with sizes, or "too large" (size cap, lifted by passing `limit = None`).
//! * [`load_files`] does the same for two plain files (no git; "compare files").
//! * [`patch_command`] / [`write_patch`] / [`unified_patch`] produce patches.
//!
//! All git calls go through a [`DiffRunner`], which is cancel-aware and can carry extra
//! environment variables (tests use a hermetic one).

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use super::{GitCommand, GitService};
use crate::tasks::TaskContext;

/// Files larger than this (either side) are not diffed until the user asks.
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Hash of git's empty tree: stands in for HEAD in a repository without commits.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

const SUBMODULE_MODE: &str = "160000";
const ZERO_SHA_CHAR: char = '0';

/// Where the content of one side comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Side {
    Worktree,
    Index,
    /// Any revision expression (`HEAD`, a branch, tag, commit id, `HEAD~3`).
    Rev(String),
}

/// What is compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareMode {
    WorktreeVsIndex,
    WorktreeVsHead,
    IndexVsHead,
    HeadVsRev(String),
    RevVsRev(String, String),
}

impl CompareMode {
    /// Old and new side (what the left and right column show).
    pub fn sides(&self) -> (Side, Side) {
        let head = || Side::Rev("HEAD".into());
        match self {
            CompareMode::WorktreeVsIndex => (Side::Index, Side::Worktree),
            CompareMode::WorktreeVsHead => (head(), Side::Worktree),
            CompareMode::IndexVsHead => (head(), Side::Index),
            CompareMode::HeadVsRev(r) => (head(), Side::Rev(r.clone())),
            CompareMode::RevVsRev(a, b) => (Side::Rev(a.clone()), Side::Rev(b.clone())),
        }
    }

    /// Captions of the two sides.
    pub fn titles(&self) -> (String, String) {
        let t = |s: &Side| match s {
            Side::Worktree => "Working copy".to_string(),
            Side::Index => "Index (staged)".to_string(),
            Side::Rev(r) => r.clone(),
        };
        let (a, b) = self.sides();
        (t(&a), t(&b))
    }

    /// One-line description for the window header.
    pub fn describe(&self) -> String {
        let (a, b) = self.titles();
        format!("{a}  ->  {b}")
    }

    /// Untracked files appear as additions when the new side is the working tree.
    pub fn includes_untracked(&self) -> bool {
        self.sides().1 == Side::Worktree
    }

    /// Revisions must be non-empty and must not look like options.
    pub fn validate(&self) -> Result<(), String> {
        let check = |r: &str| {
            let r = r.trim();
            if r.is_empty() {
                Err("Please choose a revision.".to_string())
            } else if r.starts_with('-') {
                Err(format!("'{r}' is not a valid revision."))
            } else {
                Ok(())
            }
        };
        match self {
            CompareMode::HeadVsRev(r) => check(r),
            CompareMode::RevVsRev(a, b) => check(a).and(check(b)),
            _ => Ok(()),
        }
    }

    /// Arguments selecting the compared trees (after the common flags).
    fn target_args(&self, head: &str) -> Vec<OsString> {
        let mut a: Vec<OsString> = Vec::new();
        match self {
            CompareMode::WorktreeVsIndex => {}
            CompareMode::IndexVsHead => a.push("--cached".into()),
            CompareMode::WorktreeVsHead => {
                a.extend(["--end-of-options".into(), head.into()]);
            }
            CompareMode::HeadVsRev(r) => {
                a.extend(["--end-of-options".into(), head.into(), r.trim().into()]);
            }
            CompareMode::RevVsRev(x, y) => {
                a.extend(["--end-of-options".into(), x.trim().into(), y.trim().into()]);
            }
        }
        a
    }
}

/// Build a `git diff` command for `mode`. `extra` flags go before the revisions; `head` is what
/// `HEAD` stands for (see [`EMPTY_TREE`]).
pub fn diff_cmd(
    root: &Path,
    mode: &CompareMode,
    paths: &[PathBuf],
    extra: &[&str],
    head: &str,
) -> GitCommand {
    let mut a: Vec<OsString> = [
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "-M",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    a.extend(extra.iter().map(OsString::from));
    a.extend(mode.target_args(head));
    if !paths.is_empty() {
        a.push("--".into());
        a.extend(paths.iter().map(|p| p.as_os_str().to_owned()));
    }
    GitCommand::new(a).cwd(root)
}

/// `git diff --binary` for the selected paths: what "Save as patch" writes.
pub fn patch_command(root: &Path, mode: &CompareMode, paths: &[PathBuf], head: &str) -> GitCommand {
    diff_cmd(root, mode, paths, &["--binary"], head)
}

/// Runs git for the diff functions: cancel-aware, optional extra environment.
pub struct DiffRunner<'a> {
    pub svc: &'a GitService,
    pub root: &'a Path,
    pub ctx: Option<&'a TaskContext>,
    pub env: Vec<(OsString, OsString)>,
}

impl<'a> DiffRunner<'a> {
    pub fn new(svc: &'a GitService, root: &'a Path, ctx: Option<&'a TaskContext>) -> Self {
        Self {
            svc,
            root,
            ctx,
            env: Vec::new(),
        }
    }

    pub fn with_env(mut self, env: Vec<(OsString, OsString)>) -> Self {
        self.env = env;
        self
    }

    fn run(&self, mut cmd: GitCommand) -> Result<super::GitOutput, String> {
        cmd.env.extend(self.env.iter().cloned());
        self.svc.run(&cmd, self.ctx).map_err(|e| e.to_string())
    }

    fn run_checked(&self, mut cmd: GitCommand) -> Result<super::GitOutput, String> {
        cmd.env.extend(self.env.iter().cloned());
        self.svc
            .run_checked(&cmd, self.ctx)
            .map_err(|e| e.to_string())
    }

    /// What `HEAD` stands for: itself, or the empty tree before the first commit.
    pub fn head(&self) -> Result<String, String> {
        let out =
            self.run(GitCommand::new(["rev-parse", "--verify", "-q", "HEAD"]).cwd(self.root))?;
        Ok(if out.success() {
            "HEAD".into()
        } else {
            EMPTY_TREE.into()
        })
    }

    /// Full diff output of the mode for the paths (patch text).
    pub fn patch(&self, mode: &CompareMode, paths: &[PathBuf]) -> Result<Vec<u8>, String> {
        let head = self.head()?;
        Ok(self
            .run_checked(patch_command(self.root, mode, paths, &head))?
            .stdout)
    }
}

// ---- changed files -------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Untracked,
    Unmerged,
}

impl ChangeKind {
    pub fn letter(self) -> char {
        match self {
            ChangeKind::Modified | ChangeKind::TypeChanged => 'M',
            ChangeKind::Added => 'A',
            ChangeKind::Deleted => 'D',
            ChangeKind::Renamed | ChangeKind::Copied => 'R',
            ChangeKind::Untracked => '?',
            ChangeKind::Unmerged => 'U',
        }
    }
}

/// One changed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Path at the new side (the old one for deletions); relative to the repository root.
    pub path: PathBuf,
    /// Path at the old side for renames and copies.
    pub old_path: Option<PathBuf>,
    pub kind: ChangeKind,
    pub similarity: Option<u8>,
    pub old_mode: String,
    pub new_mode: String,
    pub old_sha: String,
    pub new_sha: String,
}

impl Change {
    pub fn untracked(path: PathBuf) -> Self {
        Change {
            path,
            old_path: None,
            kind: ChangeKind::Untracked,
            similarity: None,
            old_mode: "000000".into(),
            new_mode: "100644".into(),
            old_sha: String::new(),
            new_sha: String::new(),
        }
    }

    /// Path to read at the old side.
    pub fn old_side_path(&self) -> &Path {
        self.old_path.as_deref().unwrap_or(&self.path)
    }

    pub fn is_submodule(&self) -> bool {
        self.old_mode == SUBMODULE_MODE || self.new_mode == SUBMODULE_MODE
    }

    pub fn is_symlink(&self) -> bool {
        self.old_mode == "120000" || self.new_mode == "120000"
    }

    /// Human notes shown above the diff: rename, mode change, symlink, submodule.
    pub fn notes(&self) -> Vec<String> {
        let mut n = Vec::new();
        if let Some(old) = &self.old_path {
            let verb = if self.kind == ChangeKind::Copied {
                "Copied"
            } else {
                "Renamed"
            };
            n.push(match self.similarity {
                Some(s) => format!("{verb} from {} ({s}% similar)", old.display()),
                None => format!("{verb} from {}", old.display()),
            });
        }
        let real = |m: &str| !m.is_empty() && m.chars().any(|c| c != ZERO_SHA_CHAR);
        if real(&self.old_mode) && real(&self.new_mode) && self.old_mode != self.new_mode {
            n.push(format!(
                "Mode changed {} -> {}",
                self.old_mode, self.new_mode
            ));
        }
        if self.is_submodule() {
            n.push("Submodule: the commit id changed".into());
        } else if self.is_symlink() {
            n.push("Symbolic link: the link target is compared".into());
        }
        n
    }
}

fn path_of(b: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(b))
}

/// Parse `git diff --raw -z --no-abbrev -M` output.
pub fn parse_raw_z(bytes: &[u8]) -> Vec<Change> {
    let mut out = Vec::new();
    let mut toks = bytes.split(|&b| b == 0);
    while let Some(meta) = toks.next() {
        let Some(meta) = meta.strip_prefix(b":") else {
            continue;
        };
        let meta = String::from_utf8_lossy(meta);
        let f: Vec<&str> = meta.split_whitespace().collect();
        if f.len() < 5 {
            continue;
        }
        let (old_mode, new_mode, old_sha, new_sha, st) = (f[0], f[1], f[2], f[3], f[4]);
        let letter = st.chars().next().unwrap_or('M');
        let similarity = st.get(1..).and_then(|s| s.parse::<u8>().ok());
        let Some(first) = toks.next() else { break };
        let (path, old_path) = if matches!(letter, 'R' | 'C') {
            let Some(second) = toks.next() else { break };
            (path_of(second), Some(path_of(first)))
        } else {
            (path_of(first), None)
        };
        let kind = match letter {
            'A' => ChangeKind::Added,
            'D' => ChangeKind::Deleted,
            'R' => ChangeKind::Renamed,
            'C' => ChangeKind::Copied,
            'T' => ChangeKind::TypeChanged,
            'U' => ChangeKind::Unmerged,
            _ => ChangeKind::Modified,
        };
        out.push(Change {
            path,
            old_path,
            kind,
            similarity,
            old_mode: old_mode.into(),
            new_mode: new_mode.into(),
            old_sha: old_sha.into(),
            new_sha: new_sha.into(),
        });
    }
    out
}

/// Changed files for `mode`, limited to `paths` (empty = everything), sorted by path.
pub fn list_changes(
    r: &DiffRunner,
    mode: &CompareMode,
    paths: &[PathBuf],
) -> Result<Vec<Change>, String> {
    mode.validate()?;
    let head = r.head()?;
    let cmd = diff_cmd(r.root, mode, paths, &["--raw", "-z", "--no-abbrev"], &head);
    let mut changes = parse_raw_z(&r.run_checked(cmd)?.stdout);
    if mode.includes_untracked() {
        let mut a: Vec<OsString> = ["ls-files", "--others", "--exclude-standard", "-z"]
            .iter()
            .map(OsString::from)
            .collect();
        if !paths.is_empty() {
            a.push("--".into());
            a.extend(paths.iter().map(|p| p.as_os_str().to_owned()));
        }
        let out = r.run_checked(GitCommand::new(a).cwd(r.root))?;
        changes.extend(
            out.stdout
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| Change::untracked(path_of(s))),
        );
    }
    changes.sort_by_cached_key(|c| c.path.to_string_lossy().to_lowercase());
    changes.dedup_by(|a, b| a.path == b.path);
    Ok(changes)
}

// ---- file contents ----------------------------------------------------------------------

/// What the window shows for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loaded {
    Text {
        old: String,
        new: String,
        old_exists: bool,
        new_exists: bool,
    },
    Binary {
        old_size: Option<u64>,
        new_size: Option<u64>,
    },
    TooLarge {
        old_size: Option<u64>,
        new_size: Option<u64>,
    },
}

/// Content of one side before interpretation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SideData {
    Missing,
    Bytes(Vec<u8>),
    TooBig(u64),
}

impl SideData {
    fn size(&self) -> Option<u64> {
        match self {
            SideData::Missing => None,
            SideData::Bytes(b) => Some(b.len() as u64),
            SideData::TooBig(n) => Some(*n),
        }
    }
}

fn is_binary(b: &[u8]) -> bool {
    b.iter().take(8000).any(|&c| c == 0)
}

/// Combine the two sides: pure, so the size/binary rules are unit-tested.
fn interpret(old: SideData, new: SideData) -> Loaded {
    if matches!(old, SideData::TooBig(_)) || matches!(new, SideData::TooBig(_)) {
        return Loaded::TooLarge {
            old_size: old.size(),
            new_size: new.size(),
        };
    }
    let bin = |s: &SideData| matches!(s, SideData::Bytes(b) if is_binary(b));
    if bin(&old) || bin(&new) {
        return Loaded::Binary {
            old_size: old.size(),
            new_size: new.size(),
        };
    }
    let exists = |s: &SideData| !matches!(s, SideData::Missing);
    let text = |s: SideData| match s {
        SideData::Bytes(b) => String::from_utf8_lossy(&b).into_owned(),
        _ => String::new(),
    };
    Loaded::Text {
        old_exists: exists(&old),
        new_exists: exists(&new),
        old: text(old),
        new: text(new),
    }
}

fn read_fs(path: &Path, limit: Option<u64>) -> Result<SideData, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SideData::Missing),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if meta.file_type().is_symlink() {
        let t = std::fs::read_link(path).map_err(|e| e.to_string())?;
        return Ok(SideData::Bytes(t.as_os_str().as_bytes().to_vec()));
    }
    if meta.is_dir() {
        return Ok(SideData::Missing); // e.g. a nested repository folder
    }
    if limit.is_some_and(|l| meta.len() > l) {
        return Ok(SideData::TooBig(meta.len()));
    }
    std::fs::read(path)
        .map(SideData::Bytes)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn read_git(
    r: &DiffRunner,
    spec: OsString,
    limit: Option<u64>,
    exists_hint: bool,
) -> Result<SideData, String> {
    if !exists_hint {
        return Ok(SideData::Missing);
    }
    if let Some(l) = limit {
        let size = r.run(
            GitCommand::new([OsString::from("cat-file"), "-s".into(), spec.clone()]).cwd(r.root),
        )?;
        if !size.success() {
            return Ok(SideData::Missing); // not present in that tree
        }
        if let Ok(n) = size.stdout_str().trim().parse::<u64>() {
            if n > l {
                return Ok(SideData::TooBig(n));
            }
        }
    }
    let out = r.run(
        GitCommand::new([OsString::from("show"), "--end-of-options".into(), spec]).cwd(r.root),
    )?;
    Ok(if out.success() {
        SideData::Bytes(out.stdout)
    } else {
        SideData::Missing
    })
}

fn read_side(
    r: &DiffRunner,
    side: &Side,
    path: &Path,
    sha_mode: Option<(&str, &str)>,
    limit: Option<u64>,
    exists_hint: bool,
) -> Result<SideData, String> {
    // submodule: show the commit id as the content
    if let Some((mode, sha)) = sha_mode {
        if mode == SUBMODULE_MODE {
            let sha = sha.trim();
            return Ok(if sha.chars().all(|c| c == ZERO_SHA_CHAR) {
                SideData::Missing
            } else {
                SideData::Bytes(format!("Subproject commit {sha}\n").into_bytes())
            });
        }
    }
    match side {
        Side::Worktree => read_fs(&r.root.join(path), limit),
        Side::Index => {
            let mut spec = OsString::from(":");
            spec.push(path.as_os_str());
            read_git(r, spec, limit, exists_hint)
        }
        Side::Rev(rev) => {
            let mut spec = OsString::from(rev.trim());
            spec.push(":");
            spec.push(path.as_os_str());
            read_git(r, spec, limit, exists_hint)
        }
    }
}

/// Read both sides of `change`. `limit = None` lifts the size cap ("load anyway").
pub fn load_change(
    r: &DiffRunner,
    mode: &CompareMode,
    change: &Change,
    limit: Option<u64>,
) -> Result<Loaded, String> {
    let (old_side, new_side) = mode.sides();
    let old_exists = !matches!(change.kind, ChangeKind::Added | ChangeKind::Untracked);
    let new_exists = change.kind != ChangeKind::Deleted;
    let old = read_side(
        r,
        &old_side,
        change.old_side_path(),
        Some((&change.old_mode, &change.old_sha)),
        limit,
        old_exists,
    )?;
    let new = read_side(
        r,
        &new_side,
        &change.path,
        Some((&change.new_mode, &change.new_sha)),
        limit,
        new_exists,
    )?;
    Ok(interpret(old, new))
}

/// Compare two plain files (no git).
pub fn load_files(old: &Path, new: &Path, limit: Option<u64>) -> Result<Loaded, String> {
    Ok(interpret(read_fs(old, limit)?, read_fs(new, limit)?))
}

/// `Binary files differ` style text with sizes.
pub fn binary_note(old: Option<u64>, new: Option<u64>) -> String {
    let sz = |s: Option<u64>| s.map_or("-".to_string(), human_size);
    format!("Binary files differ\nold: {}   new: {}", sz(old), sz(new))
}

/// Message for the size cap; the window adds a "Load anyway" button.
pub fn too_large_note(old: Option<u64>, new: Option<u64>) -> String {
    let sz = |s: Option<u64>| s.map_or("-".to_string(), human_size);
    format!(
        "File is too large to show ({} cap)\nold: {}   new: {}",
        human_size(MAX_BYTES),
        sz(old),
        sz(new)
    )
}

pub fn human_size(n: u64) -> String {
    const U: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let (mut v, mut i) = (n as f64, 0);
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Line-ending summary (`None` when both sides agree). The text diff ignores CR, so this is
/// the only place a CRLF <-> LF change shows up.
pub fn eol_note(old: &str, new: &str) -> Option<String> {
    let kind = |s: &str| {
        if s.is_empty() || !s.contains('\n') {
            None
        } else if s.contains("\r\n") {
            Some("CRLF")
        } else {
            Some("LF")
        }
    };
    match (kind(old), kind(new)) {
        (Some(a), Some(b)) if a != b => Some(format!("Line endings changed: {a} -> {b}")),
        _ => None,
    }
}

/// Unified diff text of two contents (for "copy diff"), git style headers.
pub fn unified_patch(
    old_name: &str,
    new_name: &str,
    old: &str,
    new: &str,
    context: usize,
) -> String {
    let body = similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(context)
        .missing_newline_hint(true)
        .header(&format!("a/{old_name}"), &format!("b/{new_name}"))
        .to_string();
    if body.is_empty() {
        return String::new();
    }
    format!("diff --git a/{old_name} b/{new_name}\n{body}")
}

/// Write patch bytes to `dest`; refuses empty patches and directories.
pub fn write_patch(dest: &Path, patch: &[u8]) -> Result<(), String> {
    if patch.is_empty() {
        return Err("There are no changes to put into a patch.".into());
    }
    if dest.is_dir() {
        return Err(format!("{} is a folder.", dest.display()));
    }
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.is_dir() {
            return Err(format!("Folder {} does not exist.", parent.display()));
        }
    }
    std::fs::write(dest, patch).map_err(|e| format!("{}: {e}", dest.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::{hermetic_env, TestRepo};

    // ---- pure ----

    #[test]
    fn mode_sides_and_titles() {
        assert_eq!(
            CompareMode::WorktreeVsHead.sides(),
            (Side::Rev("HEAD".into()), Side::Worktree)
        );
        assert_eq!(
            CompareMode::WorktreeVsIndex.sides(),
            (Side::Index, Side::Worktree)
        );
        assert_eq!(
            CompareMode::IndexVsHead.sides(),
            (Side::Rev("HEAD".into()), Side::Index)
        );
        let m = CompareMode::RevVsRev("v1".into(), "main~2".into());
        assert_eq!(m.titles(), ("v1".to_string(), "main~2".to_string()));
        assert!(CompareMode::WorktreeVsIndex.includes_untracked());
        assert!(!CompareMode::IndexVsHead.includes_untracked());
        assert!(!m.includes_untracked());
    }

    fn args(c: &GitCommand) -> Vec<String> {
        c.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn mode_to_command_mapping() {
        let root = Path::new("/r");
        let tail = |m: &CompareMode, paths: &[PathBuf]| -> Vec<String> {
            let a = args(&diff_cmd(root, m, paths, &["--raw"], "HEAD"));
            a[a.iter().position(|x| x == "--raw").unwrap() + 1..].to_vec()
        };
        assert!(tail(&CompareMode::WorktreeVsIndex, &[]).is_empty());
        assert_eq!(tail(&CompareMode::IndexVsHead, &[]), ["--cached"]);
        assert_eq!(
            tail(&CompareMode::WorktreeVsHead, &[]),
            ["--end-of-options", "HEAD"]
        );
        assert_eq!(
            tail(&CompareMode::HeadVsRev(" v1 ".into()), &[]),
            ["--end-of-options", "HEAD", "v1"]
        );
        assert_eq!(
            tail(
                &CompareMode::RevVsRev("a".into(), "b".into()),
                &[PathBuf::from("x y"), PathBuf::from("d")]
            ),
            ["--end-of-options", "a", "b", "--", "x y", "d"]
        );
        // unborn HEAD is replaced
        let a = args(&diff_cmd(
            root,
            &CompareMode::WorktreeVsHead,
            &[],
            &[],
            EMPTY_TREE,
        ));
        assert!(a.contains(&EMPTY_TREE.to_string()) && !a.contains(&"HEAD".to_string()));
        let p = args(&patch_command(root, &CompareMode::IndexVsHead, &[], "HEAD"));
        assert!(p.contains(&"--binary".to_string()) && p.contains(&"--no-color".to_string()));
    }

    #[test]
    fn validation() {
        assert!(CompareMode::HeadVsRev("".into()).validate().is_err());
        assert!(CompareMode::HeadVsRev("--output=x".into())
            .validate()
            .is_err());
        assert!(CompareMode::RevVsRev("a".into(), " ".into())
            .validate()
            .is_err());
        assert!(CompareMode::RevVsRev("a".into(), "HEAD~2".into())
            .validate()
            .is_ok());
        assert!(CompareMode::WorktreeVsHead.validate().is_ok());
    }

    #[test]
    fn parse_raw_rename_and_modes() {
        let z = "\
:100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 M\0a.txt\0\
:100644 100644 3333333333333333333333333333333333333333 3333333333333333333333333333333333333333 R086\0old name.txt\0new.txt\0\
:000000 100755 0000000000000000000000000000000000000000 4444444444444444444444444444444444444444 A\0run.sh\0\
:160000 160000 5555555555555555555555555555555555555555 6666666666666666666666666666666666666666 M\0sub\0";
        let c = parse_raw_z(z.as_bytes());
        assert_eq!(c.len(), 4);
        assert_eq!(c[0].kind, ChangeKind::Modified);
        assert_eq!(c[1].kind, ChangeKind::Renamed);
        assert_eq!(c[1].similarity, Some(86));
        assert_eq!(c[1].old_path.as_deref(), Some(Path::new("old name.txt")));
        assert_eq!(c[1].path, Path::new("new.txt"));
        assert!(c[1].notes()[0].contains("86% similar"));
        assert_eq!(c[2].kind, ChangeKind::Added);
        assert!(c[2].notes().is_empty()); // new file: no "mode change" noise
        assert!(c[3].is_submodule());
        assert!(c[3].notes().iter().any(|n| n.contains("Submodule")));
        let mode_only = Change {
            old_mode: "100644".into(),
            new_mode: "100755".into(),
            ..Change::untracked("x".into())
        };
        assert!(mode_only.notes()[0].contains("100644 -> 100755"));
    }

    #[test]
    fn interpret_rules() {
        assert_eq!(
            interpret(SideData::Missing, SideData::Bytes(b"new\n".to_vec())),
            Loaded::Text {
                old: String::new(),
                new: "new\n".into(),
                old_exists: false,
                new_exists: true
            }
        );
        assert_eq!(
            interpret(
                SideData::Bytes(b"a\0b".to_vec()),
                SideData::Bytes(vec![1; 10])
            ),
            Loaded::Binary {
                old_size: Some(3),
                new_size: Some(10)
            }
        );
        assert_eq!(
            interpret(SideData::TooBig(9_000_000), SideData::Missing),
            Loaded::TooLarge {
                old_size: Some(9_000_000),
                new_size: None
            }
        );
        // invalid UTF-8 is shown lossily
        assert!(matches!(
            interpret(SideData::Bytes(vec![0xff, b'a']), SideData::Missing),
            Loaded::Text { old, .. } if old.ends_with('a')
        ));
    }

    #[test]
    fn size_cap_for_files_and_lifting_it() {
        let dir = crate::git::testutil::unique_dir("cap");
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::write(&a, vec![b'x'; 100]).unwrap();
        std::fs::write(&b, "y\n").unwrap();
        assert!(matches!(
            load_files(&a, &b, Some(50)).unwrap(),
            Loaded::TooLarge {
                old_size: Some(100),
                new_size: Some(2)
            }
        ));
        assert!(matches!(
            load_files(&a, &b, None).unwrap(),
            Loaded::Text { .. }
        ));
        assert!(matches!(
            load_files(&a, &dir.join("missing"), Some(50)).unwrap(),
            Loaded::TooLarge { .. }
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn notes_text() {
        assert!(binary_note(Some(1536), None).contains("1.5 KiB"));
        assert!(binary_note(Some(1), Some(2)).starts_with("Binary files differ"));
        assert!(too_large_note(Some(10_000_000), None).contains("9.5 MiB"));
        assert_eq!(human_size(0), "0 B");
        assert_eq!(
            eol_note("a\r\nb\r\n", "a\nb\n").unwrap(),
            "Line endings changed: CRLF -> LF"
        );
        assert_eq!(eol_note("a\n", "b\n"), None);
        assert_eq!(eol_note("", "a\r\n"), None);
    }

    #[test]
    fn unified_patch_text() {
        let p = unified_patch("f.txt", "f.txt", "a\nb\nc\n", "a\nB\nc", 1);
        assert!(p.starts_with("diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n"));
        assert!(p.contains("-b\n") && p.contains("+B\n"));
        assert!(p.contains("No newline at end of file"));
        assert_eq!(unified_patch("f", "f", "x\n", "x\n", 3), "");
    }

    #[test]
    fn write_patch_rules() {
        let dir = crate::git::testutil::unique_dir("patch");
        let f = dir.join("out.patch");
        assert!(write_patch(&f, b"").is_err());
        assert!(write_patch(&dir, b"x").unwrap_err().contains("folder"));
        assert!(write_patch(&dir.join("no/such/x.patch"), b"x").is_err());
        write_patch(&f, b"diff\n").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"diff\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    // ---- throwaway repositories ----

    fn runner<'a>(svc: &'a GitService, repo: &'a TestRepo) -> DiffRunner<'a> {
        DiffRunner::new(svc, repo.path(), None).with_env(hermetic_env(&repo.home()))
    }

    fn load(r: &DiffRunner, m: &CompareMode, c: &Change) -> Loaded {
        load_change(r, m, c, Some(MAX_BYTES)).unwrap()
    }

    fn find<'a>(cs: &'a [Change], path: &str) -> &'a Change {
        cs.iter()
            .find(|c| c.path == Path::new(path))
            .unwrap_or_else(|| panic!("{path} not in {cs:?}"))
    }

    /// main: a.txt, del.txt, bin.dat, crlf.txt, run.sh, old.txt (rename source)
    fn fixture() -> TestRepo {
        let r = TestRepo::new();
        r.write("a.txt", "one\ntwo\nthree\n");
        r.write("del.txt", "gone\n");
        r.write("bin.dat", "bin\0ary");
        r.write("crlf.txt", "x\r\ny\r\n");
        r.write("run.sh", "echo\n");
        r.write("old.txt", &"keep line\n".repeat(20));
        r.commit_all("first");
        r.git(&["tag", "v1"]);
        r
    }

    #[test]
    fn worktree_vs_index_and_head_and_index_vs_head() {
        let repo = fixture();
        let svc = GitService::new();
        let r = runner(&svc, &repo);
        // staged change, then a further unstaged change, plus an untracked file
        repo.write("a.txt", "one\nTWO\nthree\n");
        repo.git(&["add", "a.txt"]);
        repo.write("a.txt", "one\nTWO\nthree\nfour\n");
        repo.write("new.txt", "fresh\n");

        let wi = list_changes(&r, &CompareMode::WorktreeVsIndex, &[]).unwrap();
        assert_eq!(wi.len(), 2);
        assert_eq!(find(&wi, "new.txt").kind, ChangeKind::Untracked);
        let Loaded::Text { old, new, .. } =
            load(&r, &CompareMode::WorktreeVsIndex, find(&wi, "a.txt"))
        else {
            panic!()
        };
        assert_eq!(
            (old.as_str(), new.as_str()),
            ("one\nTWO\nthree\n", "one\nTWO\nthree\nfour\n")
        );
        let Loaded::Text {
            old,
            new,
            old_exists,
            new_exists,
        } = load(&r, &CompareMode::WorktreeVsIndex, find(&wi, "new.txt"))
        else {
            panic!()
        };
        assert_eq!(
            (old, new.as_str(), old_exists, new_exists),
            (String::new(), "fresh\n", false, true)
        );

        let wh = list_changes(&r, &CompareMode::WorktreeVsHead, &[]).unwrap();
        assert_eq!(wh.len(), 2);
        let Loaded::Text { old, new, .. } =
            load(&r, &CompareMode::WorktreeVsHead, find(&wh, "a.txt"))
        else {
            panic!()
        };
        assert_eq!(
            (old.as_str(), new.as_str()),
            ("one\ntwo\nthree\n", "one\nTWO\nthree\nfour\n")
        );

        let ih = list_changes(&r, &CompareMode::IndexVsHead, &[]).unwrap();
        assert_eq!(ih.len(), 1); // no untracked in index-vs-head
        let Loaded::Text { old, new, .. } = load(&r, &CompareMode::IndexVsHead, &ih[0]) else {
            panic!()
        };
        assert_eq!(
            (old.as_str(), new.as_str()),
            ("one\ntwo\nthree\n", "one\nTWO\nthree\n")
        );
    }

    #[test]
    fn revision_modes_branches_tags_and_relative() {
        let repo = fixture();
        repo.write("a.txt", "one\ntwo\nthree\nfour\n");
        repo.commit_all("second");
        repo.git(&["checkout", "-q", "-b", "feature"]);
        repo.write("a.txt", "one\ntwo\nthree\nfour\nfive\n");
        repo.commit_all("third");
        let svc = GitService::new();
        let r = runner(&svc, &repo);

        let m = CompareMode::HeadVsRev("v1".into());
        let cs = list_changes(&r, &m, &[]).unwrap();
        assert_eq!(cs.len(), 1);
        let Loaded::Text { old, new, .. } = load(&r, &m, &cs[0]) else {
            panic!()
        };
        assert_eq!(old.lines().count(), 5); // HEAD side is the old side
        assert_eq!(new.lines().count(), 3);

        for (a, b, olds, news) in [
            ("v1", "main", 3, 4),
            ("main", "feature", 4, 5),
            ("HEAD~2", "HEAD", 3, 5),
        ] {
            let m = CompareMode::RevVsRev(a.into(), b.into());
            let cs = list_changes(&r, &m, &[]).unwrap();
            assert_eq!(cs.len(), 1, "{a}..{b}");
            let Loaded::Text { old, new, .. } = load(&r, &m, &cs[0]) else {
                panic!()
            };
            assert_eq!(
                (old.lines().count(), new.lines().count()),
                (olds, news),
                "{a}..{b}"
            );
        }
        // commit id works too
        let id = repo.git(&["rev-parse", "v1"]).trim().to_string();
        assert_eq!(
            list_changes(&r, &CompareMode::RevVsRev(id, "HEAD".into()), &[])
                .unwrap()
                .len(),
            1
        );
        assert!(list_changes(&r, &CompareMode::HeadVsRev("nope".into()), &[]).is_err());
    }

    #[test]
    fn path_scope() {
        let repo = fixture();
        repo.write("a.txt", "changed\n");
        repo.write("sub/b.txt", "b\n");
        repo.commit_all("sub");
        repo.write("sub/b.txt", "b2\n");
        repo.write("a.txt", "changed again\n");
        let svc = GitService::new();
        let r = runner(&svc, &repo);
        let all = list_changes(&r, &CompareMode::WorktreeVsHead, &[]).unwrap();
        assert_eq!(all.len(), 2);
        let sub = list_changes(&r, &CompareMode::WorktreeVsHead, &[PathBuf::from("sub")]).unwrap();
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].path, Path::new("sub/b.txt"));
    }

    #[test]
    fn renames_diff_old_against_new_content() {
        let repo = fixture();
        repo.git(&["mv", "old.txt", "renamed.txt"]);
        let mut text = "keep line\n".repeat(20);
        text.push_str("added\n");
        repo.write("renamed.txt", &text);
        let svc = GitService::new();
        let r = runner(&svc, &repo);
        {
            let mode = CompareMode::WorktreeVsHead;
            let cs = list_changes(&r, &mode, &[]).unwrap();
            let c = find(&cs, "renamed.txt");
            assert_eq!(c.kind, ChangeKind::Renamed, "{cs:?}");
            assert_eq!(c.old_path.as_deref(), Some(Path::new("old.txt")));
            assert!(c.similarity.unwrap() > 80);
            let Loaded::Text { old, new, .. } = load(&r, &mode, c) else {
                panic!()
            };
            // not "all added": the old side has the real old content
            assert_eq!(old.lines().count(), 20);
            assert_eq!(new.lines().count(), 21);
            let d = crate::textdiff::diff(&old, &new);
            assert_eq!(d.changed_rows(), 1);
        }
        // after committing, revision-vs-revision keeps the rename too
        repo.commit_all("rename");
        let m = CompareMode::RevVsRev("v1".into(), "HEAD".into());
        let cs = list_changes(&r, &m, &[]).unwrap();
        assert_eq!(find(&cs, "renamed.txt").kind, ChangeKind::Renamed);
        let Loaded::Text { old, .. } = load(&r, &m, find(&cs, "renamed.txt")) else {
            panic!()
        };
        assert_eq!(old.lines().count(), 20);
    }

    #[test]
    fn additions_deletions_binary_modes_crlf() {
        let repo = fixture();
        std::fs::remove_file(repo.path().join("del.txt")).unwrap();
        repo.write("added.txt", "x\n");
        repo.git(&["add", "added.txt"]);
        repo.write("bin.dat", "bin\0changed!!");
        repo.write("crlf.txt", "x\ny\n");
        let sh = repo.path().join("run.sh");
        let mut perm = std::fs::metadata(&sh).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
        std::fs::set_permissions(&sh, perm).unwrap();
        let svc = GitService::new();
        let r = runner(&svc, &repo);
        let m = CompareMode::WorktreeVsHead;
        let cs = list_changes(&r, &m, &[]).unwrap();

        let d = find(&cs, "del.txt");
        assert_eq!(d.kind, ChangeKind::Deleted);
        assert!(
            matches!(load(&r, &m, d), Loaded::Text { old_exists: true, new_exists: false, ref old, .. } if old == "gone\n")
        );
        let a = find(&cs, "added.txt");
        assert_eq!(a.kind, ChangeKind::Added);
        assert!(matches!(
            load(&r, &m, a),
            Loaded::Text {
                old_exists: false,
                new_exists: true,
                ..
            }
        ));
        assert_eq!(
            load(&r, &m, find(&cs, "bin.dat")),
            Loaded::Binary {
                old_size: Some(7),
                new_size: Some(13)
            }
        );
        let rs = find(&cs, "run.sh");
        assert!(
            rs.notes().iter().any(|n| n.contains("100644 -> 100755")),
            "{rs:?}"
        );
        let Loaded::Text { old, new, .. } = load(&r, &m, rs) else {
            panic!()
        };
        assert_eq!(old, new);
        let c = find(&cs, "crlf.txt");
        let Loaded::Text { old, new, .. } = load(&r, &m, c) else {
            panic!()
        };
        assert_eq!(
            eol_note(&old, &new).unwrap(),
            "Line endings changed: CRLF -> LF"
        );
        assert!(crate::textdiff::diff(&old, &new).is_identical());
    }

    #[test]
    fn large_file_cap_and_load_anyway() {
        let repo = fixture();
        repo.write("a.txt", &"line\n".repeat(30));
        repo.commit_all("big");
        repo.write("a.txt", &format!("{}x\n", "line\n".repeat(30)));
        let svc = GitService::new();
        let r = runner(&svc, &repo);
        let m = CompareMode::WorktreeVsHead;
        let cs = list_changes(&r, &m, &[]).unwrap();
        let capped = load_change(&r, &m, &cs[0], Some(100)).unwrap();
        assert!(
            matches!(
                capped,
                Loaded::TooLarge {
                    old_size: Some(150),
                    new_size: Some(152)
                }
            ),
            "{capped:?}"
        );
        assert!(matches!(
            load_change(&r, &m, &cs[0], None).unwrap(),
            Loaded::Text { .. }
        ));
        // git side is probed with cat-file too
        let m = CompareMode::IndexVsHead;
        repo.git(&["add", "a.txt"]);
        let cs = list_changes(&r, &m, &[]).unwrap();
        assert!(matches!(
            load_change(&r, &m, &cs[0], Some(100)).unwrap(),
            Loaded::TooLarge { .. }
        ));
    }

    #[test]
    fn symlink_and_submodule_content() {
        let repo = fixture();
        std::os::unix::fs::symlink("a.txt", repo.path().join("link")).unwrap();
        repo.commit_all("link");
        std::fs::remove_file(repo.path().join("link")).unwrap();
        std::os::unix::fs::symlink("del.txt", repo.path().join("link")).unwrap();
        let svc = GitService::new();
        let r = runner(&svc, &repo);
        let m = CompareMode::WorktreeVsHead;
        let cs = list_changes(&r, &m, &[]).unwrap();
        let c = find(&cs, "link");
        assert!(c.is_symlink());
        assert!(
            matches!(load(&r, &m, c), Loaded::Text { ref old, ref new, .. } if old == "a.txt" && new == "del.txt")
        );

        // submodule pointer shown as "Subproject commit"
        let sub_sha = "1234567890123456789012345678901234567890";
        repo.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{sub_sha},mod"),
        ]);
        let ih = list_changes(&r, &CompareMode::IndexVsHead, &[]).unwrap();
        let s = find(&ih, "mod");
        assert!(s.is_submodule());
        let Loaded::Text {
            new, old_exists, ..
        } = load(&r, &CompareMode::IndexVsHead, s)
        else {
            panic!()
        };
        assert!(!old_exists);
        assert_eq!(new, format!("Subproject commit {sub_sha}\n"));
    }

    #[test]
    fn first_commit_unborn_head() {
        let repo = TestRepo::new();
        repo.write("f.txt", "hi\n");
        repo.git(&["add", "f.txt"]);
        let svc = GitService::new();
        let r = runner(&svc, &repo);
        for m in [CompareMode::IndexVsHead, CompareMode::WorktreeVsHead] {
            let cs = list_changes(&r, &m, &[]).unwrap();
            assert_eq!(cs.len(), 1, "{m:?}");
            assert_eq!(cs[0].kind, ChangeKind::Added);
        }
    }

    #[test]
    fn save_patch_roundtrip() {
        let repo = fixture();
        repo.write("a.txt", "one\nTWO\nthree\n");
        repo.write("bin.dat", "bin\0other");
        let svc = GitService::new();
        let r = runner(&svc, &repo);
        let bytes = r.patch(&CompareMode::WorktreeVsHead, &[]).unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains("-two\n+TWO\n") && text.contains("GIT binary patch"));
        let dest = repo.sibling("out.patch");
        write_patch(&dest, &bytes).unwrap();
        // the saved patch applies to a pristine checkout
        repo.git(&["checkout", "-q", "--", "."]);
        repo.git(&["apply", dest.to_str().unwrap()]);
        assert_eq!(
            std::fs::read_to_string(repo.path().join("a.txt")).unwrap(),
            "one\nTWO\nthree\n"
        );
        // nothing to save -> error
        repo.git(&["checkout", "-q", "--", "."]);
        let empty = r.patch(&CompareMode::WorktreeVsHead, &[]).unwrap();
        assert!(write_patch(&dest, &empty).is_err());
    }

    #[test]
    fn ignore_whitespace_option() {
        use crate::textdiff::{diff_with, DiffOptions};
        let o = DiffOptions {
            ignore_whitespace: true,
            ..Default::default()
        };
        let d = diff_with("a  b\n\tc\nd\n", "a b\nc\nD\n", &o);
        assert_eq!(d.changed_rows(), 1);
        assert!(!crate::textdiff::diff("a  b\n", "a b\n").is_identical());
        assert!(diff_with("a  b\n", "a b\n", &o).is_identical());
    }
}
