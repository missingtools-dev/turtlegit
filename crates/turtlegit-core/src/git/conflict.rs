//! Conflict detection and model (step 3.1); consumed by the 3-way merge editor
//! (3.2), the conflict list (3.3), abort/continue (3.4) and binary/delete/rename
//! handling (3.5). The pure line-merge engine lives in [`super::merge3`].
//!
//! # Contents
//! 1. **Listing**: [`list_conflicts`] runs `git ls-files -u -z` (the index stages are
//!    the authority; `git status` derives its `u` records from them) and
//!    classifies each path into a [`ConflictedFile`]: [`ConflictKind`], the
//!    present [`StageInfo`]s (mode + blob id of stage 1 = base, 2 = ours,
//!    3 = theirs), flags (submodule, mode/type differences, `merge=binary`
//!    attribute, `conflict-marker-size`).
//!    Rename/rename (1->2->3) is recognised ([`ConflictKind::RenameRename`] on the base
//!    path, the two destinations carry `renamed_from`). Rename/delete and
//!    rename/modify are *not* distinguishable from the index alone: git leaves them as
//!    ordinary [`ConflictKind::DeletedByThem`]/[`DeletedByUs`](ConflictKind::DeletedByUs)/
//!    [`BothModified`](ConflictKind::BothModified) entries at the destination path.
//! 2. **Context**: [`read_context`] names what "ours" and "theirs" are for the
//!    operation in progress ([`ConflictContext`]). **Stage 2 / "ours" is always git's
//!    notion**: during a *rebase* it is the branch being rebuilt (the `onto`
//!    commit plus already replayed commits) and "theirs" is the commit being replayed,
//!    i.e. the user's own work. [`ConflictContext::swapped`] tells the UI to show that
//!    hint. Labels therefore always describe stage 2 and 3 content correctly.
//! 3. **Loading sides**: [`load_sides`] reads the three blobs by id
//!    (`git cat-file blob`, equivalent to `git show :N:path` without path
//!    quoting issues) plus the working file; each side is a [`SideContent`] with
//!    binary detection (NUL in the first 8000 bytes, like git), line-ending
//!    detection and final-newline flag. Blobs above [`LoadOptions::max_bytes`] are an
//!    error ([`ConflictError::TooLarge`]). Gitlinks (submodules) are not loaded.
//! 4. **Markers**: [`parse_markers`] parses the working file written by git
//!    (2-way, diff3/zdiff3 `|||||||` section, custom marker size, CRLF, nested
//!    markers); [`has_conflict_markers`] is the conservative "are there leftovers?"
//!    check for the *mark resolved* button.
//! 5. **Applying**: [`write_resolved`], [`mark_resolved`], [`take_side`],
//!    [`resolve_delete_modify`], [`delete_path`], each with a pure command builder
//!    ([`add_command`], [`rm_command`], [`checkout_side_command`]).
//!
//! All functions that touch git are blocking: call them from a worker thread.

use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use super::repo::{self, Operation};
use super::{GitCommand, GitError, GitService};
use crate::tasks::TaskContext;

#[derive(Debug, thiserror::Error)]
pub enum ConflictError {
    #[error(transparent)]
    Git(#[from] GitError),
    #[error("i/o error on {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{what} is {size} bytes, above the {max} byte limit")]
    TooLarge { what: String, size: u64, max: u64 },
    #[error("not inside a working tree: {0}")]
    NoWorkTree(PathBuf),
    #[error("invalid path {0}: must be relative and stay inside the repository")]
    BadPath(PathBuf),
    #[error("unexpected git output: {0}")]
    Parse(String),
}

/// A repository whose working tree has conflicts: root, git dir and a git runner.
#[derive(Debug, Clone)]
pub struct ConflictRepo {
    pub root: PathBuf,
    pub git_dir: PathBuf,
    git: GitService,
    env: Vec<(OsString, OsString)>,
}

impl ConflictRepo {
    pub fn new(git: GitService, root: impl Into<PathBuf>, git_dir: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            git_dir: git_dir.into(),
            git,
            env: Vec::new(),
        }
    }

    /// Locate the repository containing `dir`.
    pub fn open(
        git: GitService,
        dir: &Path,
        ctx: Option<&TaskContext>,
    ) -> Result<Self, ConflictError> {
        let loc =
            repo::locate(&git, dir, ctx)?.ok_or_else(|| ConflictError::NoWorkTree(dir.into()))?;
        let root = loc
            .root
            .ok_or_else(|| ConflictError::NoWorkTree(dir.into()))?;
        Ok(Self::new(git, root, loc.git_dir))
    }

    /// Extra environment for every git call (tests use it for a hermetic setup).
    pub fn with_env(mut self, env: Vec<(OsString, OsString)>) -> Self {
        self.env = env;
        self
    }

    pub fn git(&self) -> &GitService {
        &self.git
    }

    /// A command in the working tree root with this repository's environment.
    pub fn command<I, S>(&self, args: I) -> GitCommand
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut c = GitCommand::new(args).cwd(&self.root);
        for (k, v) in &self.env {
            c = c.env(k, v);
        }
        c
    }

    fn run(
        &self,
        cmd: GitCommand,
        ctx: Option<&TaskContext>,
    ) -> Result<super::GitOutput, GitError> {
        let mut cmd = cmd;
        if cmd.cwd.is_none() {
            cmd.cwd = Some(self.root.clone());
        }
        for (k, v) in &self.env {
            cmd.env.push((k.clone(), v.clone()));
        }
        self.git.run_checked(&cmd, ctx)
    }
}

// ---------------------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------------------

/// What happened on each side, derived from which index stages exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConflictKind {
    /// Stages 1, 2, 3: modified on both sides ("UU").
    BothModified,
    /// Stages 2, 3: added on both sides ("AA").
    BothAdded,
    /// Stages 1, 3: deleted by us, modified by them ("DU").
    DeletedByUs,
    /// Stages 1, 2: modified by us, deleted by them ("UD").
    DeletedByThem,
    /// Stage 2 only ("AU").
    AddedByUs,
    /// Stage 3 only ("UA").
    AddedByThem,
    /// Stage 1 only ("DD").
    BothDeleted,
    /// Base path of a file renamed to different names on both sides
    /// ([`ConflictedFile::rename_targets`]); the destinations are listed separately as
    /// `AddedByUs` / `AddedByThem` with `renamed_from` set.
    RenameRename,
}

impl ConflictKind {
    /// The two-letter `git status --short` code.
    pub fn code(self) -> &'static str {
        match self {
            Self::BothModified => "UU",
            Self::BothAdded => "AA",
            Self::DeletedByUs => "DU",
            Self::DeletedByThem => "UD",
            Self::AddedByUs => "AU",
            Self::AddedByThem => "UA",
            Self::BothDeleted | Self::RenameRename => "DD",
        }
    }

    /// Whether one side deleted the file (a "keep or delete" decision, not a text merge).
    pub fn is_delete_conflict(self) -> bool {
        matches!(
            self,
            Self::DeletedByUs | Self::DeletedByThem | Self::BothDeleted | Self::RenameRename
        )
    }
}

/// One index stage of a conflicted path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageInfo {
    /// File mode, e.g. `0o100644`, `0o100755`, `0o120000` (symlink), `0o160000` (gitlink).
    pub mode: u32,
    /// Blob id (hex).
    pub oid: String,
}

impl StageInfo {
    pub fn is_gitlink(&self) -> bool {
        self.mode == 0o160000
    }
    pub fn is_symlink(&self) -> bool {
        self.mode == 0o120000
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictedFile {
    /// Path relative to the working tree root.
    pub path: PathBuf,
    pub kind: ConflictKind,
    /// Stage 1 (common ancestor), if present.
    pub base: Option<StageInfo>,
    /// Stage 2 ("ours" in git's index terms), if present.
    pub ours: Option<StageInfo>,
    /// Stage 3 ("theirs"), if present.
    pub theirs: Option<StageInfo>,
    /// At least one stage is a gitlink (submodule): not text-mergeable.
    pub submodule: bool,
    /// The present stages disagree on the file mode / type (exec bit, symlink vs file).
    pub mode_conflict: bool,
    /// `.gitattributes` says `merge=binary` or `-merge`: never merge as text.
    pub attr_binary: bool,
    /// `conflict-marker-size` attribute, default 7.
    pub marker_size: usize,
    /// For the destinations of a rename/rename: the original path.
    pub renamed_from: Option<PathBuf>,
    /// For [`ConflictKind::RenameRename`]: where ours / theirs moved the file.
    pub rename_targets: Option<(PathBuf, PathBuf)>,
    /// Our side renamed `from` to this path (found by rename detection, see
    /// [`annotate_renames`]); the index itself does not record renames.
    pub renamed_by_us: Option<PathBuf>,
    /// Their side renamed `from` to this path.
    pub renamed_by_them: Option<PathBuf>,
}

impl ConflictedFile {
    /// Both sides have content, so a text merge editor makes sense (still subject to
    /// binary detection on the loaded sides).
    pub fn is_text_mergeable(&self) -> bool {
        !self.submodule
            && !self.attr_binary
            && self.ours.is_some()
            && self.theirs.is_some()
            && !self.ours.as_ref().is_some_and(StageInfo::is_symlink)
            && !self.theirs.as_ref().is_some_and(StageInfo::is_symlink)
    }
}

/// One record of `git ls-files -u -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmergedEntry {
    pub stage: u8,
    pub info: StageInfo,
    pub path: PathBuf,
}

/// Parse `git ls-files -u -z` output (`<mode> <oid> <stage>\t<path>\0`).
pub fn parse_ls_files_unmerged(bytes: &[u8]) -> Result<Vec<UnmergedEntry>, ConflictError> {
    let mut out = Vec::new();
    for rec in bytes.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let bad = || ConflictError::Parse(String::from_utf8_lossy(rec).into_owned());
        let tab = rec.iter().position(|&b| b == b'\t').ok_or_else(bad)?;
        let (head, path) = (&rec[..tab], &rec[tab + 1..]);
        let head = std::str::from_utf8(head).map_err(|_| bad())?;
        let mut it = head.split(' ');
        let mode = u32::from_str_radix(it.next().ok_or_else(bad)?, 8).map_err(|_| bad())?;
        let oid = it.next().ok_or_else(bad)?.to_string();
        let stage: u8 = it.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
        if !(1..=3).contains(&stage) {
            return Err(bad());
        }
        out.push(UnmergedEntry {
            stage,
            info: StageInfo { mode, oid },
            path: PathBuf::from(OsStr::from_bytes(path)),
        });
    }
    Ok(out)
}

/// Kind from the set of present stages `(base, ours, theirs)`; `None` when no stage exists.
pub fn classify(base: bool, ours: bool, theirs: bool) -> Option<ConflictKind> {
    Some(match (base, ours, theirs) {
        (true, true, true) => ConflictKind::BothModified,
        (false, true, true) => ConflictKind::BothAdded,
        (true, false, true) => ConflictKind::DeletedByUs,
        (true, true, false) => ConflictKind::DeletedByThem,
        (false, true, false) => ConflictKind::AddedByUs,
        (false, false, true) => ConflictKind::AddedByThem,
        (true, false, false) => ConflictKind::BothDeleted,
        (false, false, false) => return None,
    })
}

/// Group unmerged index entries per path (input order, which is path order, is kept) and
/// classify them, including rename/rename detection. Attribute fields keep their defaults.
pub fn build_conflicts(entries: &[UnmergedEntry]) -> Vec<ConflictedFile> {
    let mut files: Vec<ConflictedFile> = Vec::new();
    for e in entries {
        if files.last().is_none_or(|f| f.path != e.path) {
            files.push(ConflictedFile {
                path: e.path.clone(),
                kind: ConflictKind::BothModified,
                base: None,
                ours: None,
                theirs: None,
                submodule: false,
                mode_conflict: false,
                attr_binary: false,
                marker_size: 7,
                renamed_from: None,
                rename_targets: None,
                renamed_by_us: None,
                renamed_by_them: None,
            });
        }
        let f = files.last_mut().expect("just pushed");
        let slot = match e.stage {
            1 => &mut f.base,
            2 => &mut f.ours,
            _ => &mut f.theirs,
        };
        *slot = Some(e.info.clone());
    }
    for f in &mut files {
        f.kind = classify(f.base.is_some(), f.ours.is_some(), f.theirs.is_some())
            .unwrap_or(ConflictKind::BothModified);
        let stages = [&f.base, &f.ours, &f.theirs];
        let present: Vec<&StageInfo> = stages.iter().filter_map(|s| s.as_ref()).collect();
        f.submodule = present.iter().any(|s| s.is_gitlink());
        f.mode_conflict = present.windows(2).any(|w| w[0].mode != w[1].mode);
    }
    detect_rename_rename(&mut files);
    files
}

/// `P` only in stage 1, `Q` only in stage 2 and `R` only in stage 3, all with the same blob:
/// ours renamed P->Q, theirs renamed P->R.
fn detect_rename_rename(files: &mut [ConflictedFile]) {
    let bases: Vec<usize> = (0..files.len())
        .filter(|&i| files[i].kind == ConflictKind::BothDeleted)
        .collect();
    for bi in bases {
        let oid = files[bi].base.as_ref().map(|s| s.oid.clone());
        let find = |files: &[ConflictedFile], kind: ConflictKind| {
            files.iter().position(|f| {
                f.kind == kind
                    && f.renamed_from.is_none()
                    && match kind {
                        ConflictKind::AddedByUs => f.ours.as_ref().map(|s| &s.oid) == oid.as_ref(),
                        _ => f.theirs.as_ref().map(|s| &s.oid) == oid.as_ref(),
                    }
            })
        };
        // Same blob is only a heuristic (a modified rename would not match); it is cheap
        // and has no false positives for exact renames, the common case.
        if let (Some(u), Some(t)) = (
            find(files, ConflictKind::AddedByUs),
            find(files, ConflictKind::AddedByThem),
        ) {
            let base_path = files[bi].path.clone();
            files[u].renamed_from = Some(base_path.clone());
            files[t].renamed_from = Some(base_path);
            files[bi].kind = ConflictKind::RenameRename;
            files[bi].rename_targets = Some((files[u].path.clone(), files[t].path.clone()));
        }
    }
}

/// `git ls-files -u -z`
pub fn ls_unmerged_command(root: &Path) -> GitCommand {
    GitCommand::new(["ls-files", "-u", "-z"]).cwd(root)
}

/// Query `merge` and `conflict-marker-size` attributes for `paths` (NUL-separated stdin).
pub fn check_attr_command(root: &Path, paths: &[PathBuf]) -> GitCommand {
    let mut stdin = Vec::new();
    for p in paths {
        stdin.extend_from_slice(p.as_os_str().as_bytes());
        stdin.push(0);
    }
    GitCommand::new([
        "check-attr",
        "-z",
        "--stdin",
        "merge",
        "conflict-marker-size",
    ])
    .cwd(root)
    .stdin(stdin)
}

/// Apply `check-attr -z` output (`path\0attr\0value\0` triples) to `files`.
pub fn apply_attributes(files: &mut [ConflictedFile], out: &[u8]) {
    let parts: Vec<&[u8]> = out.split(|&b| b == 0).collect();
    for t in parts.windows(3).step_by(3) {
        let path = Path::new(OsStr::from_bytes(t[0]));
        let (attr, val) = (t[1], String::from_utf8_lossy(t[2]).into_owned());
        let Some(f) = files.iter_mut().find(|f| f.path == path) else {
            continue;
        };
        match attr {
            b"merge" => f.attr_binary = val == "binary" || val == "unset",
            b"conflict-marker-size" => {
                if let Ok(n) = val.parse::<usize>() {
                    if n > 0 {
                        f.marker_size = n;
                    }
                }
            }
            _ => {}
        }
    }
}

/// All conflicted paths of the working tree, in path order.
pub fn list_conflicts(
    repo: &ConflictRepo,
    ctx: Option<&TaskContext>,
) -> Result<Vec<ConflictedFile>, ConflictError> {
    let out = repo.run(ls_unmerged_command(&repo.root), ctx)?;
    let mut files = build_conflicts(&parse_ls_files_unmerged(&out.stdout)?);
    if !files.is_empty() {
        let paths: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
        // Attributes are an enhancement: failure must not hide the conflicts.
        if let Ok(o) = repo.run(check_attr_command(&repo.root, &paths), ctx) {
            apply_attributes(&mut files, &o.stdout);
        }
    }
    Ok(files)
}

// ---------------------------------------------------------------------------------------
// Rename detection (the index does not record renames: `a -> b` on one side only shows up
// as a conflict at `b` with a base stage, indistinguishable from delete/modify)
// ---------------------------------------------------------------------------------------

/// `git diff-tree -r -M --name-status -z --diff-filter=R <from> <to>`
pub fn renames_command(root: &Path, from: &str, to: &str) -> GitCommand {
    GitCommand::new([
        "diff-tree",
        "-r",
        "-M",
        "--name-status",
        "-z",
        "--diff-filter=R",
        from,
        to,
        "--",
    ])
    .cwd(root)
}

/// Parse the output of [`renames_command`] into `(old, new)` pairs.
pub fn parse_rename_pairs(bytes: &[u8]) -> Vec<(PathBuf, PathBuf)> {
    let mut it = bytes.split(|&b| b == 0).filter(|r| !r.is_empty());
    let mut out = Vec::new();
    while let Some(status) = it.next() {
        if status.first() == Some(&b'R') {
            if let (Some(a), Some(b)) = (it.next(), it.next()) {
                out.push((
                    PathBuf::from(OsStr::from_bytes(a)),
                    PathBuf::from(OsStr::from_bytes(b)),
                ));
            }
        } else {
            it.next();
        }
    }
    out
}

/// Pure part of [`annotate_renames`]: mark the files whose path is the destination of a rename
/// on our / their side. Only kinds where the rename matters get annotated.
pub fn apply_renames(
    files: &mut [ConflictedFile],
    ours: &[(PathBuf, PathBuf)],
    theirs: &[(PathBuf, PathBuf)],
) {
    let from_of = |list: &[(PathBuf, PathBuf)], to: &Path| {
        list.iter().find(|(_, t)| t == to).map(|(f, _)| f.clone())
    };
    for f in files.iter_mut() {
        if matches!(
            f.kind,
            ConflictKind::BothDeleted | ConflictKind::RenameRename
        ) || f.renamed_from.is_some()
        {
            continue;
        }
        // A side that deleted the path cannot have renamed onto it.
        if f.ours.is_some() {
            f.renamed_by_us = from_of(ours, &f.path);
        }
        if f.theirs.is_some() {
            f.renamed_by_them = from_of(theirs, &f.path);
        }
    }
}

/// Revisions `(base, ours tip, their tip)` to compare for rename detection, per operation.
/// `None` when the operation does not allow a meaningful comparison (am, unknown).
fn rename_revs(
    repo: &ConflictRepo,
    context: &ConflictContext,
    ctx: Option<&TaskContext>,
) -> Option<(String, String, String)> {
    let first = |args: &[&str]| {
        repo.run(repo.command(args.iter().copied()), ctx)
            .ok()
            .map(|o| {
                o.stdout_str()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string()
            })
            .filter(|s| !s.is_empty())
    };
    let theirs = context.theirs.rev.clone()?;
    match context.operation? {
        Operation::Merge => {
            let base = first(&["merge-base", "HEAD", &theirs])?;
            Some((base, "HEAD".into(), theirs))
        }
        Operation::CherryPick | Operation::Rebase => {
            let base = first(&["rev-parse", "--verify", "-q", &format!("{theirs}^")])?;
            Some((base, "HEAD".into(), theirs))
        }
        // theirs is the parent of the reverted commit, the base is the commit itself
        Operation::Revert => {
            let parent = first(&["rev-parse", "--verify", "-q", &format!("{theirs}^")])?;
            Some((theirs, "HEAD".into(), parent))
        }
        _ => None,
    }
}

/// Fill [`ConflictedFile::renamed_by_us`] / `renamed_by_them` by comparing the merge base with
/// both tips. A failure only means no rename information (plain labels). Does nothing when no
/// file can be affected, so the common content conflict costs no extra process.
pub fn annotate_renames(
    repo: &ConflictRepo,
    files: &mut [ConflictedFile],
    context: &ConflictContext,
    ctx: Option<&TaskContext>,
) {
    let candidate = files.iter().any(|f| {
        matches!(
            f.kind,
            ConflictKind::DeletedByUs
                | ConflictKind::DeletedByThem
                | ConflictKind::BothAdded
                | ConflictKind::BothModified
        )
    });
    if !candidate {
        return;
    }
    let Some((base, ours, theirs)) = rename_revs(repo, context, ctx) else {
        return;
    };
    let pairs = |tip: &str| {
        repo.run(renames_command(&repo.root, &base, tip), ctx)
            .ok()
            .map(|o| parse_rename_pairs(&o.stdout))
            .unwrap_or_default()
    };
    let (o, t) = (pairs(&ours), pairs(&theirs));
    apply_renames(files, &o, &t);
}

// ---------------------------------------------------------------------------------------
// Operation context
// ---------------------------------------------------------------------------------------

/// What one side of the conflict is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SideLabel {
    /// Branch/tag name, or the short sha when the commit has no name.
    pub name: String,
    pub rev: Option<String>,
    pub summary: Option<String>,
}

impl SideLabel {
    /// `name`, plus the summary when known: `abc1234 Fix the thing`.
    pub fn display(&self) -> String {
        match &self.summary {
            Some(s) if !s.is_empty() => format!("{} {}", self.name, s),
            _ => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictContext {
    pub operation: Option<Operation>,
    /// Stage 2.
    pub ours: SideLabel,
    /// Stage 3.
    pub theirs: SideLabel,
    /// Rebase/am: "ours" is the upstream being rebuilt and "theirs" is the user's own commit.
    pub swapped: bool,
    /// Rebase: the branch being rebased (`rebase-merge/head-name`).
    pub rebasing_branch: Option<String>,
}

/// Raw state read from the git directory and HEAD, input of [`build_context`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextInputs {
    pub operation: Option<Operation>,
    pub head_branch: Option<String>,
    pub head_sha: Option<String>,
    pub merge_head: Option<String>,
    pub merge_msg: Option<String>,
    pub rebase_onto: Option<String>,
    /// Raw `head-name`, e.g. `refs/heads/feature`.
    pub rebase_head_name: Option<String>,
    pub rebase_head: Option<String>,
    pub cherry_pick_head: Option<String>,
    pub revert_head: Option<String>,
}

/// `refs/heads/x` -> `x`; `detached HEAD` -> `None`.
pub fn parse_head_name(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t == "detached HEAD" {
        return None;
    }
    Some(
        t.strip_prefix("refs/heads/")
            .or_else(|| t.strip_prefix("refs/remotes/"))
            .unwrap_or(t)
            .to_string(),
    )
}

/// Name of the merged branch from `MERGE_MSG` (`Merge branch 'x' into y`, `Merge remote-tracking
/// branch 'origin/x'`, `Merge tag 'v1'`, `Merge commit 'abc'`).
pub fn merge_msg_theirs(msg: &str) -> Option<String> {
    let first = msg.lines().next()?;
    let rest = first.strip_prefix("Merge ")?;
    let start = rest.find('\'')? + 1;
    let end = start + rest[start..].find('\'')?;
    Some(rest[start..end].to_string())
}

/// Resolves a revision to `(display name, summary)`. The real one asks git; tests fake it.
pub type Describe<'a> = &'a dyn Fn(&str) -> (String, Option<String>);

fn label(rev: &str, describe: Describe) -> SideLabel {
    let (name, summary) = describe(rev);
    SideLabel {
        name,
        rev: Some(rev.to_string()),
        summary,
    }
}

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// Pure naming logic, see the module docs for the ours/theirs rules.
pub fn build_context(i: &ContextInputs, describe: Describe) -> ConflictContext {
    let head_label = || match (&i.head_branch, &i.head_sha) {
        (Some(b), sha) => SideLabel {
            name: b.clone(),
            rev: sha.clone(),
            summary: None,
        },
        (None, Some(sha)) => label(sha, describe),
        (None, None) => SideLabel {
            name: "HEAD".into(),
            ..Default::default()
        },
    };
    let rebasing_branch = i.rebase_head_name.as_deref().and_then(parse_head_name);
    match i.operation {
        Some(Operation::Merge) => ConflictContext {
            operation: i.operation,
            ours: head_label(),
            theirs: match (
                &i.merge_head,
                i.merge_msg.as_deref().and_then(merge_msg_theirs),
            ) {
                (Some(rev), name) => {
                    let mut l = label(rev, describe);
                    if let Some(n) = name {
                        l.name = n;
                    }
                    l
                }
                (None, Some(n)) => SideLabel {
                    name: n,
                    ..Default::default()
                },
                (None, None) => SideLabel {
                    name: "MERGE_HEAD".into(),
                    ..Default::default()
                },
            },
            swapped: false,
            rebasing_branch: None,
        },
        Some(Operation::Rebase) | Some(Operation::Am) => ConflictContext {
            operation: i.operation,
            ours: match &i.rebase_onto {
                Some(onto) => label(onto, describe),
                None => head_label(),
            },
            theirs: match &i.rebase_head {
                // The commit being replayed: show its short sha, not a branch-ish name.
                Some(rev) => commit_label(rev, describe),
                None => SideLabel {
                    name: rebasing_branch.clone().unwrap_or_else(|| "patch".into()),
                    ..Default::default()
                },
            },
            swapped: true,
            rebasing_branch,
        },
        Some(Operation::CherryPick) => ConflictContext {
            operation: i.operation,
            ours: head_label(),
            theirs: i
                .cherry_pick_head
                .as_deref()
                .map(|r| commit_label(r, describe))
                .unwrap_or_else(|| SideLabel {
                    name: "CHERRY_PICK_HEAD".into(),
                    ..Default::default()
                }),
            swapped: false,
            rebasing_branch: None,
        },
        Some(Operation::Revert) => ConflictContext {
            operation: i.operation,
            ours: head_label(),
            theirs: i
                .revert_head
                .as_deref()
                .map(|r| {
                    let mut l = commit_label(r, describe);
                    l.name = format!("parent of {}", l.name);
                    l
                })
                .unwrap_or_else(|| SideLabel {
                    name: "REVERT_HEAD".into(),
                    ..Default::default()
                }),
            swapped: false,
            rebasing_branch: None,
        },
        Some(Operation::Bisect) | None => ConflictContext {
            operation: i.operation,
            // e.g. `git stash pop` / `git checkout -m`: no state file names the other side.
            ours: head_label(),
            theirs: SideLabel {
                name: "theirs".into(),
                ..Default::default()
            },
            swapped: false,
            rebasing_branch: None,
        },
    }
}

/// A picked/reverted commit is a commit, not a branch: always the short sha.
fn commit_label(rev: &str, describe: Describe) -> SideLabel {
    let (_, summary) = describe(rev);
    SideLabel {
        name: short(rev),
        rev: Some(rev.to_string()),
        summary,
    }
}

fn read_trimmed(p: &Path) -> Option<String> {
    let s = std::fs::read_to_string(p).ok()?;
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Read the state files of `git_dir` (HEAD names come from the caller).
pub fn read_state_files(git_dir: &Path) -> ContextInputs {
    let operation = repo::detect_operation(git_dir);
    let rb = ["rebase-merge", "rebase-apply"]
        .iter()
        .map(|d| git_dir.join(d))
        .find(|d| d.is_dir());
    let in_rb = |n: &str| rb.as_ref().and_then(|d| read_trimmed(&d.join(n)));
    ContextInputs {
        operation,
        merge_head: read_trimmed(&git_dir.join("MERGE_HEAD")),
        merge_msg: std::fs::read_to_string(git_dir.join("MERGE_MSG")).ok(),
        rebase_onto: in_rb("onto"),
        rebase_head_name: in_rb("head-name"),
        rebase_head: read_trimmed(&git_dir.join("REBASE_HEAD"))
            .or_else(|| in_rb("original-commit")),
        cherry_pick_head: read_trimmed(&git_dir.join("CHERRY_PICK_HEAD")),
        revert_head: read_trimmed(&git_dir.join("REVERT_HEAD")),
        ..Default::default()
    }
}

/// `git log -1 --format=%s <rev>` and a name for the commit (`git name-rev`, exact
/// branch/tag names only, else the short sha).
fn describe_rev(repo: &ConflictRepo, rev: &str) -> (String, Option<String>) {
    let summary = repo
        .run(repo.command(["log", "-1", "--format=%s", rev, "--"]), None)
        .ok()
        .map(|o| o.stdout_str().trim().to_string())
        .filter(|s| !s.is_empty());
    let name = repo
        .run(
            repo.command([
                "name-rev",
                "--name-only",
                "--no-undefined",
                "--refs=refs/heads/*",
                "--refs=refs/remotes/*",
                "--refs=refs/tags/*",
                rev,
            ]),
            None,
        )
        .ok()
        .map(|o| o.stdout_str().trim().to_string())
        .filter(|n| !n.is_empty() && !n.contains(['~', '^']))
        .map(|n| n.trim_end_matches("^0").to_string())
        .unwrap_or_else(|| short(rev));
    (name, summary)
}

/// Describe what ours/theirs are for the operation in progress.
pub fn read_context(
    repo: &ConflictRepo,
    ctx: Option<&TaskContext>,
) -> Result<ConflictContext, ConflictError> {
    let mut inputs = read_state_files(&repo.git_dir);
    let first = |args: &[&str]| {
        repo.run(repo.command(args.iter().copied()), ctx)
            .ok()
            .map(|o| o.stdout_str().trim().to_string())
            .filter(|s| !s.is_empty())
    };
    inputs.head_branch = first(&["symbolic-ref", "-q", "--short", "HEAD"]);
    inputs.head_sha = first(&["rev-parse", "--verify", "-q", "HEAD"]);
    let describe = |rev: &str| describe_rev(repo, rev);
    Ok(build_context(&inputs, &describe))
}

// ---------------------------------------------------------------------------------------
// Loading sides
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadOptions {
    /// Largest side that is loaded.
    pub max_bytes: u64,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            max_bytes: 32 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnding {
    /// No line terminator at all.
    None,
    Lf,
    Crlf,
    /// Both kinds occur.
    Mixed,
}

/// Loaded bytes of one side with the properties the editor needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideContent {
    pub bytes: Vec<u8>,
    /// NUL byte within the first 8000 bytes (git's heuristic).
    pub binary: bool,
    pub eol: LineEnding,
    /// The last byte is `\n` (or the content is empty).
    pub final_newline: bool,
    pub oid: Option<String>,
    pub mode: Option<u32>,
}

impl SideContent {
    pub fn from_bytes(bytes: Vec<u8>, info: Option<&StageInfo>) -> Self {
        let a = analyze(&bytes);
        Self {
            binary: a.0,
            eol: a.1,
            final_newline: a.2,
            oid: info.map(|i| i.oid.clone()),
            mode: info.map(|i| i.mode),
            bytes,
        }
    }

    /// The content as text when it is neither binary nor invalid UTF-8.
    pub fn text(&self) -> Option<&str> {
        if self.binary {
            None
        } else {
            std::str::from_utf8(&self.bytes).ok()
        }
    }
}

/// `(binary, line ending, final newline)` of some bytes.
pub fn analyze(bytes: &[u8]) -> (bool, LineEnding, bool) {
    let binary = bytes[..bytes.len().min(8000)].contains(&0);
    let (mut crlf, mut lf) = (0usize, 0usize);
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if i > 0 && bytes[i - 1] == b'\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
    }
    let eol = match (crlf, lf) {
        (0, 0) => LineEnding::None,
        (_, 0) => LineEnding::Crlf,
        (0, _) => LineEnding::Lf,
        _ => LineEnding::Mixed,
    };
    (binary, eol, bytes.is_empty() || bytes.ends_with(b"\n"))
}

/// The three index versions and the working file. `None` = that side has no such file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Sides {
    pub base: Option<SideContent>,
    pub ours: Option<SideContent>,
    pub theirs: Option<SideContent>,
    /// The file as it is on disk now (with conflict markers, or already edited).
    pub worktree: Option<SideContent>,
}

impl Sides {
    /// Any loaded side looks binary.
    pub fn any_binary(&self) -> bool {
        [&self.base, &self.ours, &self.theirs, &self.worktree]
            .iter()
            .any(|s| s.as_ref().is_some_and(|c| c.binary))
    }

    /// Everything loaded is valid UTF-8 text (what [`super::merge3`] needs).
    pub fn all_text(&self) -> bool {
        [&self.base, &self.ours, &self.theirs]
            .iter()
            .all(|s| s.as_ref().is_none_or(|c| c.text().is_some()))
    }
}

/// `git cat-file -s <oid>`
pub fn blob_size_command(root: &Path, oid: &str) -> GitCommand {
    GitCommand::new(["cat-file", "-s", oid]).cwd(root)
}

/// `git cat-file blob <oid>`
pub fn blob_command(root: &Path, oid: &str) -> GitCommand {
    GitCommand::new(["cat-file", "blob", oid]).cwd(root)
}

fn load_blob(
    repo: &ConflictRepo,
    info: &Option<StageInfo>,
    what: &str,
    opts: &LoadOptions,
    ctx: Option<&TaskContext>,
) -> Result<Option<SideContent>, ConflictError> {
    let Some(info) = info else { return Ok(None) };
    if info.is_gitlink() {
        return Ok(Some(SideContent::from_bytes(Vec::new(), Some(info))));
    }
    let size: u64 = repo
        .run(blob_size_command(&repo.root, &info.oid), ctx)?
        .stdout_str()
        .trim()
        .parse()
        .map_err(|_| ConflictError::Parse(format!("size of {}", info.oid)))?;
    if size > opts.max_bytes {
        return Err(ConflictError::TooLarge {
            what: what.to_string(),
            size,
            max: opts.max_bytes,
        });
    }
    let out = repo.run(blob_command(&repo.root, &info.oid), ctx)?;
    Ok(Some(SideContent::from_bytes(out.stdout, Some(info))))
}

/// Check that `rel` is relative and does not escape the working tree.
pub fn checked_relative(rel: &Path) -> Result<&Path, ConflictError> {
    if rel.as_os_str().is_empty()
        || rel
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(ConflictError::BadPath(rel.into()));
    }
    Ok(rel)
}

/// Load base/ours/theirs from the index stages and the working file.
pub fn load_sides(
    repo: &ConflictRepo,
    file: &ConflictedFile,
    opts: &LoadOptions,
    ctx: Option<&TaskContext>,
) -> Result<Sides, ConflictError> {
    let abs = repo.root.join(checked_relative(&file.path)?);
    let worktree = match std::fs::symlink_metadata(&abs) {
        Ok(md) if md.is_file() => {
            if md.len() > opts.max_bytes {
                return Err(ConflictError::TooLarge {
                    what: "working file".into(),
                    size: md.len(),
                    max: opts.max_bytes,
                });
            }
            let bytes = std::fs::read(&abs).map_err(|e| ConflictError::Io {
                path: abs.clone(),
                source: e,
            })?;
            Some(SideContent::from_bytes(bytes, None))
        }
        Ok(md) if md.file_type().is_symlink() => {
            let t = std::fs::read_link(&abs).map_err(|e| ConflictError::Io {
                path: abs.clone(),
                source: e,
            })?;
            Some(SideContent::from_bytes(t.into_os_string().into_vec(), None))
        }
        _ => None,
    };
    Ok(Sides {
        base: load_blob(repo, &file.base, "base", opts, ctx)?,
        ours: load_blob(repo, &file.ours, "ours", opts, ctx)?,
        theirs: load_blob(repo, &file.theirs, "theirs", opts, ctx)?,
        worktree,
    })
}

// ---------------------------------------------------------------------------------------
// Conflict markers
// ---------------------------------------------------------------------------------------

/// One conflict block found in a file. Line numbers are 0-based and `lines` covers the
/// start marker through the end marker (end exclusive). Content lines have no terminator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerRegion {
    pub lines: Range<usize>,
    pub ours_label: String,
    pub base_label: Option<String>,
    pub theirs_label: String,
    pub ours: Vec<String>,
    /// `Some` for diff3/zdiff3 style blocks (possibly empty).
    pub base: Option<Vec<String>>,
    pub theirs: Vec<String>,
}

/// The label if `line` is a marker of exactly `size` copies of `ch` (optionally followed
/// by a space and a label), as git writes them.
fn marker(line: &str, ch: char, size: usize) -> Option<&str> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let n = line.chars().take_while(|&c| c == ch).count();
    if n != size {
        return None;
    }
    let rest = &line[size * ch.len_utf8()..];
    if rest.is_empty() {
        Some("")
    } else {
        rest.strip_prefix(' ')
    }
}

/// Parse with git's default marker size 7.
pub fn parse_markers(text: &str) -> Vec<MarkerRegion> {
    parse_markers_sized(text, 7)
}

/// Parse conflict blocks. Handles 2-way and diff3/zdiff3 blocks, CRLF, and nesting: a
/// start marker inside an open block opens a nested block whose lines (including its
/// `=======` and end marker) are plain content of the outer section. Blocks that are
/// never closed, and stray separators outside blocks, are ignored here (but
/// [`has_conflict_markers`] still flags unclosed starts).
pub fn parse_markers_sized(text: &str, size: usize) -> Vec<MarkerRegion> {
    #[derive(PartialEq)]
    enum Sec {
        Ours,
        Base,
        Theirs,
    }
    struct Open {
        start: usize,
        sec: Sec,
        depth: usize,
        ours_label: String,
        base_label: Option<String>,
        ours: Vec<String>,
        base: Option<Vec<String>>,
        theirs: Vec<String>,
    }
    let mut out = Vec::new();
    let mut open: Option<Open> = None;
    for (i, raw) in text.split('\n').enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        match open.as_mut() {
            None => {
                if let Some(label) = marker(line, '<', size) {
                    open = Some(Open {
                        start: i,
                        sec: Sec::Ours,
                        depth: 0,
                        ours_label: label.to_string(),
                        base_label: None,
                        ours: vec![],
                        base: None,
                        theirs: vec![],
                    });
                }
            }
            Some(o) => {
                let content = |o: &mut Open, l: &str| match o.sec {
                    Sec::Ours => o.ours.push(l.to_string()),
                    Sec::Base => o.base.get_or_insert_with(Vec::new).push(l.to_string()),
                    Sec::Theirs => o.theirs.push(l.to_string()),
                };
                if marker(line, '<', size).is_some() {
                    o.depth += 1;
                    content(o, line);
                } else if let Some(label) = marker(line, '>', size) {
                    if o.depth > 0 {
                        o.depth -= 1;
                        content(o, line);
                    } else if o.sec == Sec::Theirs {
                        let o = open.take().expect("open");
                        out.push(MarkerRegion {
                            lines: o.start..i + 1,
                            ours_label: o.ours_label,
                            base_label: o.base_label,
                            theirs_label: label.to_string(),
                            ours: o.ours,
                            base: o.base,
                            theirs: o.theirs,
                        });
                    } else {
                        // `>>>>>>>` before `=======`: malformed, keep as content.
                        content(o, line);
                    }
                } else if o.depth == 0 && marker(line, '|', size).is_some() && o.sec == Sec::Ours {
                    o.sec = Sec::Base;
                    o.base_label = marker(line, '|', size).map(str::to_string);
                    o.base = Some(Vec::new());
                } else if o.depth == 0
                    && marker(line, '=', size) == Some("")
                    && o.sec != Sec::Theirs
                {
                    o.sec = Sec::Theirs;
                } else {
                    content(o, line);
                }
            }
        }
    }
    out
}

/// True when `text` still contains conflict markers: a `<<<<<<<` or `>>>>>>>` line (marker
/// size 7) or any complete block. Deliberately conservative, so a lone `=======` (a
/// Markdown/RST heading) does not count.
pub fn has_conflict_markers(text: &str) -> bool {
    has_conflict_markers_sized(text, 7)
}

pub fn has_conflict_markers_sized(text: &str, size: usize) -> bool {
    text.split('\n')
        .any(|l| marker(l, '<', size).is_some() || marker(l, '>', size).is_some())
}

// ---------------------------------------------------------------------------------------
// Applying resolutions
// ---------------------------------------------------------------------------------------

/// Which index side a whole-file choice means. These are git's terms, see [`ConflictContext`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Stage 2, `git checkout --ours`.
    Ours,
    /// Stage 3, `git checkout --theirs`.
    Theirs,
}

impl Side {
    fn flag(self) -> &'static str {
        match self {
            Side::Ours => "--ours",
            Side::Theirs => "--theirs",
        }
    }
}

fn literal(args: &[&str], path: &Path) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec!["--literal-pathspecs".into()];
    a.extend(args.iter().map(OsString::from));
    a.push("--".into());
    a.push(path.as_os_str().to_owned());
    a
}

/// `git add -- <path>` (marks the path resolved).
pub fn add_command(root: &Path, path: &Path) -> GitCommand {
    GitCommand::new(literal(&["add"], path)).cwd(root)
}

/// `git rm -q -f -- <path>`: resolve by deleting (works on unmerged paths, with or without
/// a working file).
pub fn rm_command(root: &Path, path: &Path) -> GitCommand {
    GitCommand::new(literal(&["rm", "-q", "-f"], path)).cwd(root)
}

/// `git checkout --ours|--theirs -- <path>`
pub fn checkout_side_command(root: &Path, side: Side, path: &Path) -> GitCommand {
    GitCommand::new(literal(&["checkout", side.flag()], path)).cwd(root)
}

/// Overwrite the working file with `bytes` (no staging). The path must stay inside the tree.
pub fn write_file(repo: &ConflictRepo, path: &Path, bytes: &[u8]) -> Result<(), ConflictError> {
    let abs = repo.root.join(checked_relative(path)?);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ConflictError::Io {
            path: parent.into(),
            source: e,
        })?;
    }
    std::fs::write(&abs, bytes).map_err(|e| ConflictError::Io {
        path: abs,
        source: e,
    })
}

/// `git add` the path: the conflict is over. Does not check for leftover markers; see
/// [`mark_resolved_checked`].
pub fn mark_resolved(
    repo: &ConflictRepo,
    path: &Path,
    ctx: Option<&TaskContext>,
) -> Result<(), ConflictError> {
    checked_relative(path)?;
    repo.run(add_command(&repo.root, path), ctx)?;
    Ok(())
}

/// The refusal of [`mark_resolved_checked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkersRemain;

/// Like [`mark_resolved`] but returns `Ok(Err(MarkersRemain))` without staging when the
/// working file is text that still contains conflict markers (`marker_size` from
/// [`ConflictedFile::marker_size`]).
pub fn mark_resolved_checked(
    repo: &ConflictRepo,
    file: &ConflictedFile,
    ctx: Option<&TaskContext>,
) -> Result<Result<(), MarkersRemain>, ConflictError> {
    let abs = repo.root.join(checked_relative(&file.path)?);
    if let Ok(bytes) = std::fs::read(&abs) {
        if let Ok(t) = std::str::from_utf8(&bytes) {
            if has_conflict_markers_sized(t, file.marker_size) {
                return Ok(Err(MarkersRemain));
            }
        }
    }
    mark_resolved(repo, &file.path, ctx)?;
    Ok(Ok(()))
}

/// Write the merged result and stage it.
pub fn write_resolved(
    repo: &ConflictRepo,
    path: &Path,
    bytes: &[u8],
    ctx: Option<&TaskContext>,
) -> Result<(), ConflictError> {
    write_file(repo, path, bytes)?;
    mark_resolved(repo, path, ctx)
}

/// Resolve by deleting the path from index and working tree.
pub fn delete_path(
    repo: &ConflictRepo,
    path: &Path,
    ctx: Option<&TaskContext>,
) -> Result<(), ConflictError> {
    checked_relative(path)?;
    repo.run(rm_command(&repo.root, path), ctx)?;
    Ok(())
}

fn has_stage(
    repo: &ConflictRepo,
    path: &Path,
    stage: u8,
    ctx: Option<&TaskContext>,
) -> Result<bool, ConflictError> {
    let out = repo.run(
        GitCommand::new(literal(&["ls-files", "-u", "-z"], path)).cwd(&repo.root),
        ctx,
    )?;
    Ok(parse_ls_files_unmerged(&out.stdout)?
        .iter()
        .any(|e| e.stage == stage && e.path == path))
}

/// Resolve the whole file in favour of one side: check that side out and stage it. If
/// that side has no such file (it deleted it) the path is deleted instead.
/// Returns `true` when the file now exists.
pub fn take_side(
    repo: &ConflictRepo,
    path: &Path,
    side: Side,
    ctx: Option<&TaskContext>,
) -> Result<bool, ConflictError> {
    checked_relative(path)?;
    let stage = if side == Side::Ours { 2 } else { 3 };
    if !has_stage(repo, path, stage, ctx)? {
        delete_path(repo, path, ctx)?;
        return Ok(false);
    }
    repo.run(checkout_side_command(&repo.root, side, path), ctx)?;
    mark_resolved(repo, path, ctx)?;
    Ok(true)
}

/// The decision for delete/modify (and add-by-one-side) conflicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteChoice {
    /// Keep the file as the side that still has it.
    Keep,
    /// Delete the file.
    Delete,
}

/// Resolve [`ConflictKind::DeletedByUs`] / `DeletedByThem` / `AddedByUs` / `AddedByThem` /
/// `BothDeleted` conflicts.
pub fn resolve_delete_modify(
    repo: &ConflictRepo,
    file: &ConflictedFile,
    choice: DeleteChoice,
    ctx: Option<&TaskContext>,
) -> Result<(), ConflictError> {
    match choice {
        DeleteChoice::Delete => delete_path(repo, &file.path, ctx),
        DeleteChoice::Keep => {
            let side = if file.ours.is_some() {
                Side::Ours
            } else {
                Side::Theirs
            };
            take_side(repo, &file.path, side, ctx).map(|_| ())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::{hermetic_env, TestRepo};
    use std::collections::HashMap;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn entry(stage: u8, mode: u32, oid: &str, path: &str) -> UnmergedEntry {
        UnmergedEntry {
            stage,
            info: StageInfo {
                mode,
                oid: oid.into(),
            },
            path: p(path),
        }
    }

    // ---- parsers --------------------------------------------------------------------------

    #[test]
    fn parses_ls_files_unmerged() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let raw =
            format!("100644 {a} 1\tsrc/x y.rs\0100755 {b} 2\tsrc/x y.rs\0160000 {a} 3\tsub\0");
        let e = parse_ls_files_unmerged(raw.as_bytes()).unwrap();
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].stage, 1);
        assert_eq!(e[0].path, p("src/x y.rs"));
        assert_eq!(e[1].info.mode, 0o100755);
        assert!(e[2].info.is_gitlink());
        assert!(parse_ls_files_unmerged(b"").unwrap().is_empty());
        assert!(parse_ls_files_unmerged(b"garbage\0").is_err());
        assert!(parse_ls_files_unmerged(format!("100644 {a} 9\tf\0").as_bytes()).is_err());
    }

    #[test]
    fn classification_covers_all_stage_combinations() {
        use ConflictKind::*;
        assert_eq!(classify(true, true, true), Some(BothModified));
        assert_eq!(classify(false, true, true), Some(BothAdded));
        assert_eq!(classify(true, false, true), Some(DeletedByUs));
        assert_eq!(classify(true, true, false), Some(DeletedByThem));
        assert_eq!(classify(false, true, false), Some(AddedByUs));
        assert_eq!(classify(false, false, true), Some(AddedByThem));
        assert_eq!(classify(true, false, false), Some(BothDeleted));
        assert_eq!(classify(false, false, false), None);
        assert_eq!(DeletedByUs.code(), "DU");
        assert!(DeletedByThem.is_delete_conflict());
        assert!(!BothAdded.is_delete_conflict());
    }

    #[test]
    fn build_groups_and_flags() {
        let e = [
            entry(1, 0o100644, "o1", "a.txt"),
            entry(2, 0o100755, "o2", "a.txt"),
            entry(3, 0o100644, "o3", "a.txt"),
            entry(2, 0o160000, "s2", "sub"),
            entry(3, 0o160000, "s3", "sub"),
            entry(3, 0o100644, "n", "new.txt"),
        ];
        let f = build_conflicts(&e);
        assert_eq!(f.len(), 3);
        assert_eq!(f[0].kind, ConflictKind::BothModified);
        assert!(f[0].mode_conflict && !f[0].submodule);
        assert!(f[0].is_text_mergeable());
        assert_eq!(f[1].kind, ConflictKind::BothAdded);
        assert!(f[1].submodule && !f[1].is_text_mergeable());
        assert_eq!(f[2].kind, ConflictKind::AddedByThem);
        assert!(f[2].base.is_none() && f[2].ours.is_none());
    }

    #[test]
    fn rename_rename_is_detected() {
        let e = [
            entry(1, 0o100644, "same", "f"),
            entry(3, 0o100644, "same", "g1"),
            entry(2, 0o100644, "same", "g2"),
        ];
        // ls-files order is by path
        let f = build_conflicts(&e);
        assert_eq!(f[0].kind, ConflictKind::RenameRename);
        assert_eq!(f[0].rename_targets, Some((p("g2"), p("g1"))));
        assert_eq!(f[1].renamed_from, Some(p("f")));
        assert_eq!(f[2].renamed_from, Some(p("f")));
        // unrelated adds are not rename/rename
        let e = [
            entry(1, 0o100644, "x", "f"),
            entry(3, 0o100644, "y", "g1"),
            entry(2, 0o100644, "z", "g2"),
        ];
        assert_eq!(build_conflicts(&e)[0].kind, ConflictKind::BothDeleted);
    }

    #[test]
    fn attributes_are_applied() {
        let mut f = build_conflicts(&[
            entry(2, 0o100644, "a", "a.bin"),
            entry(3, 0o100644, "b", "a.bin"),
            entry(2, 0o100644, "a", "b.txt"),
            entry(3, 0o100644, "b", "b.txt"),
        ]);
        let out = b"a.bin\0merge\0binary\0a.bin\0conflict-marker-size\0unspecified\0b.txt\0merge\0unspecified\0b.txt\0conflict-marker-size\09\0";
        apply_attributes(&mut f, out);
        assert!(f[0].attr_binary && !f[0].is_text_mergeable());
        assert_eq!(f[0].marker_size, 7);
        assert!(!f[1].attr_binary);
        assert_eq!(f[1].marker_size, 9);
    }

    #[test]
    fn analyze_detects_binary_eol_and_final_newline() {
        assert_eq!(analyze(b""), (false, LineEnding::None, true));
        assert_eq!(analyze(b"a\nb\n"), (false, LineEnding::Lf, true));
        assert_eq!(analyze(b"a\r\nb"), (false, LineEnding::Crlf, false));
        assert_eq!(analyze(b"a\r\nb\n"), (false, LineEnding::Mixed, true));
        assert_eq!(analyze(b"no newline"), (false, LineEnding::None, false));
        assert!(analyze(b"ab\0cd").0);
        let big_text_then_nul = [vec![b'a'; 9000], vec![0]].concat();
        assert!(
            !analyze(&big_text_then_nul).0,
            "only the first 8000 bytes count"
        );
        let c = SideContent::from_bytes(b"x\0".to_vec(), None);
        assert!(c.text().is_none());
        assert_eq!(
            SideContent::from_bytes(b"hi\n".to_vec(), None).text(),
            Some("hi\n")
        );
        assert!(SideContent::from_bytes(vec![0xff, 0xfe, b'\n'], None)
            .text()
            .is_none());
    }

    #[test]
    fn checked_relative_rejects_escapes() {
        assert!(checked_relative(Path::new("a/b.txt")).is_ok());
        assert!(checked_relative(Path::new("../x")).is_err());
        assert!(checked_relative(Path::new("/etc/passwd")).is_err());
        assert!(checked_relative(Path::new("")).is_err());
    }

    // ---- markers --------------------------------------------------------------------------

    #[test]
    fn parses_two_way_markers() {
        let t = "a\n<<<<<<< HEAD\nours1\nours2\n=======\ntheirs1\n>>>>>>> feature\nz\n";
        let r = parse_markers(t);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].lines, 1..7);
        assert_eq!(r[0].ours_label, "HEAD");
        assert_eq!(r[0].theirs_label, "feature");
        assert_eq!(r[0].ours, vec!["ours1", "ours2"]);
        assert_eq!(r[0].theirs, vec!["theirs1"]);
        assert!(r[0].base.is_none() && r[0].base_label.is_none());
    }

    #[test]
    fn parses_diff3_and_multiple_regions_with_crlf() {
        let t = "<<<<<<< a\r\nO\r\n||||||| base\r\nB\r\n=======\r\nT\r\n>>>>>>> b\r\nmid\r\n<<<<<<< a\r\n=======\r\nonly theirs\r\n>>>>>>> b\r\n";
        let r = parse_markers(t);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].ours, vec!["O"]);
        assert_eq!(r[0].base, Some(vec!["B".to_string()]));
        assert_eq!(r[0].base_label.as_deref(), Some("base"));
        assert_eq!(r[1].ours, Vec::<String>::new());
        assert_eq!(r[1].theirs, vec!["only theirs"]);
        assert_eq!(r[1].lines, 8..12);
        // zdiff3 with empty base section
        let r = parse_markers("<<<<<<< a\n||||||| b\n=======\nt\n>>>>>>> c\n");
        assert_eq!(r[0].base, Some(vec![]));
    }

    #[test]
    fn custom_marker_size_and_non_markers() {
        let t = "<<<<<<<<<< a\nx\n==========\ny\n>>>>>>>>>> b\n";
        assert!(parse_markers(t).is_empty(), "size 7 does not match 10");
        assert_eq!(parse_markers_sized(t, 10).len(), 1);
        // 8 chars, or text glued to the marker, is not a marker
        assert!(!has_conflict_markers("<<<<<<<< x\n>>>>>>>>\n"));
        assert!(!has_conflict_markers("<<<<<<<x\n"));
        assert!(has_conflict_markers_sized(t, 10));
        assert!(!has_conflict_markers_sized(t, 7));
    }

    #[test]
    fn nested_and_odd_markers() {
        let t = "<<<<<<< o\ninner start\n<<<<<<< x\nq\n=======\nr\n>>>>>>> y\nafter\n=======\nt\n>>>>>>> t\n";
        let r = parse_markers(t);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].lines, 0..11);
        assert_eq!(r[0].ours.len(), 7);
        assert_eq!(r[0].theirs, vec!["t"]);
        // unterminated block is ignored by the parser but flagged by the check
        let u = "<<<<<<< a\nx\n=======\ny\n";
        assert!(parse_markers(u).is_empty());
        assert!(has_conflict_markers(u));
        // markdown heading underline alone is no leftover conflict
        assert!(!has_conflict_markers("Title\n=======\ntext\n"));
        // end before separator is malformed
        assert!(parse_markers("<<<<<<< a\n>>>>>>> b\n").is_empty());
        assert!(has_conflict_markers("<<<<<<< a\n>>>>>>> b\n"));
    }

    // ---- context --------------------------------------------------------------------------

    fn fake(rev: &str) -> (String, Option<String>) {
        let names: HashMap<&str, &str> = [("onto1", "main"), ("mh", "feature")].into();
        (
            names.get(rev).map_or_else(|| short(rev), |s| s.to_string()),
            Some(format!("subject of {rev}")),
        )
    }

    #[test]
    fn head_name_and_merge_msg_parsing() {
        assert_eq!(
            parse_head_name("refs/heads/feature/x\n"),
            Some("feature/x".into())
        );
        assert_eq!(parse_head_name("detached HEAD"), None);
        assert_eq!(
            merge_msg_theirs("Merge branch 'dev' into main\n\n# Conflicts:"),
            Some("dev".into())
        );
        assert_eq!(
            merge_msg_theirs("Merge remote-tracking branch 'origin/x'"),
            Some("origin/x".into())
        );
        assert_eq!(merge_msg_theirs("Merge tag 'v1'"), Some("v1".into()));
        assert_eq!(merge_msg_theirs("Fix things"), None);
    }

    #[test]
    fn merge_context_names() {
        let i = ContextInputs {
            operation: Some(Operation::Merge),
            head_branch: Some("main".into()),
            head_sha: Some("h".into()),
            merge_head: Some("mh".into()),
            merge_msg: Some("Merge branch 'feature-x'".into()),
            ..Default::default()
        };
        let c = build_context(&i, &fake);
        assert_eq!(c.ours.name, "main");
        assert_eq!(c.theirs.name, "feature-x");
        assert_eq!(c.theirs.rev.as_deref(), Some("mh"));
        assert!(!c.swapped);
        // no MERGE_MSG: the described name is used
        let i = ContextInputs {
            merge_msg: None,
            ..i
        };
        assert_eq!(build_context(&i, &fake).theirs.name, "feature");
    }

    #[test]
    fn rebase_context_swaps_sides() {
        let i = ContextInputs {
            operation: Some(Operation::Rebase),
            head_branch: None,
            head_sha: Some("1234567890".into()),
            rebase_onto: Some("onto1".into()),
            rebase_head_name: Some("refs/heads/topic".into()),
            rebase_head: Some("abcdef0123".into()),
            ..Default::default()
        };
        let c = build_context(&i, &fake);
        assert!(c.swapped);
        assert_eq!(c.ours.name, "main");
        assert_eq!(c.theirs.name, "abcdef0");
        assert_eq!(c.theirs.summary.as_deref(), Some("subject of abcdef0123"));
        assert_eq!(c.rebasing_branch.as_deref(), Some("topic"));
        assert_eq!(c.theirs.display(), "abcdef0 subject of abcdef0123");
    }

    #[test]
    fn cherry_pick_revert_and_no_operation_context() {
        let base = ContextInputs {
            head_branch: Some("main".into()),
            head_sha: Some("h".into()),
            cherry_pick_head: Some("0123456789".into()),
            revert_head: Some("9876543210".into()),
            ..Default::default()
        };
        let c = build_context(
            &ContextInputs {
                operation: Some(Operation::CherryPick),
                ..base.clone()
            },
            &fake,
        );
        assert_eq!(c.ours.name, "main");
        assert_eq!(c.theirs.name, "0123456");
        let c = build_context(
            &ContextInputs {
                operation: Some(Operation::Revert),
                ..base.clone()
            },
            &fake,
        );
        assert_eq!(c.theirs.name, "parent of 9876543");
        let c = build_context(&base, &fake);
        assert_eq!(c.operation, None);
        assert_eq!(c.theirs.name, "theirs");
        // detached HEAD uses the short sha through describe
        let c = build_context(
            &ContextInputs {
                head_sha: Some("fedcba9876".into()),
                ..Default::default()
            },
            &fake,
        );
        assert_eq!(c.ours.name, "fedcba9");
    }

    // ---- command builders -----------------------------------------------------------------

    fn args(c: &GitCommand) -> Vec<String> {
        c.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn command_builders() {
        let r = Path::new("/r");
        let f = Path::new("-weird name");
        assert_eq!(
            args(&add_command(r, f)),
            ["--literal-pathspecs", "add", "--", "-weird name"]
        );
        assert_eq!(
            args(&rm_command(r, f)),
            ["--literal-pathspecs", "rm", "-q", "-f", "--", "-weird name"]
        );
        assert_eq!(
            args(&checkout_side_command(r, Side::Theirs, f)),
            [
                "--literal-pathspecs",
                "checkout",
                "--theirs",
                "--",
                "-weird name"
            ]
        );
        assert_eq!(args(&ls_unmerged_command(r)), ["ls-files", "-u", "-z"]);
        assert_eq!(args(&blob_command(r, "abc")), ["cat-file", "blob", "abc"]);
        let c = check_attr_command(r, &[p("a"), p("b c")]);
        assert_eq!(c.stdin.as_deref(), Some(&b"a\0b c\0"[..]));
        assert_eq!(c.cwd.as_deref(), Some(r));
    }

    // ---- integration with real git --------------------------------------------------------

    fn crepo(t: &TestRepo) -> ConflictRepo {
        ConflictRepo::new(GitService::new(), t.path(), t.path().join(".git"))
            .with_env(hermetic_env(&t.home()))
    }

    fn base_lines() -> String {
        (1..=10).map(|i| format!("line {i}\n")).collect()
    }

    /// main and `other` diverge on file `f`; returns the repo in the state after
    /// `git merge other` failed (when `merge` is set).
    fn diverge(
        t: &TestRepo,
        base: &[(&str, &str)],
        main_edit: impl Fn(&TestRepo),
        other_edit: impl Fn(&TestRepo),
    ) {
        for (n, c) in base {
            t.write(n, c);
        }
        t.commit_all("base");
        t.git(&["checkout", "-q", "-b", "other"]);
        other_edit(t);
        t.commit_all("other change");
        t.git(&["checkout", "-q", "main"]);
        main_edit(t);
        t.commit_all("main change");
    }

    fn modify(t: &TestRepo, old: &str, new: &str) {
        let c = std::fs::read_to_string(t.path().join("f")).unwrap();
        t.write("f", &c.replace(old, new));
    }

    #[test]
    fn real_merge_both_modified() {
        let t = TestRepo::new();
        diverge(
            &t,
            &[("f", &base_lines())],
            |t| modify(t, "line 5\n", "main five\n"),
            |t| modify(t, "line 5\n", "other five\n"),
        );
        assert!(!t.git_ok(&["merge", "other"]));
        let r = crepo(&t);
        let files = list_conflicts(&r, None).unwrap();
        assert_eq!(files.len(), 1);
        let f = &files[0];
        assert_eq!(f.path, p("f"));
        assert_eq!(f.kind, ConflictKind::BothModified);
        assert!(f.base.is_some() && f.ours.is_some() && f.theirs.is_some());
        assert_eq!(f.marker_size, 7);

        let ctx = read_context(&r, None).unwrap();
        assert_eq!(ctx.operation, Some(Operation::Merge));
        assert_eq!(ctx.ours.name, "main");
        assert_eq!(ctx.theirs.name, "other");
        assert_eq!(ctx.theirs.summary.as_deref(), Some("other change"));
        assert!(!ctx.swapped);

        let sides = load_sides(&r, f, &LoadOptions::default(), None).unwrap();
        assert_eq!(sides.base.as_ref().unwrap().text().unwrap(), base_lines());
        assert!(sides
            .ours
            .as_ref()
            .unwrap()
            .text()
            .unwrap()
            .contains("main five"));
        assert!(sides
            .theirs
            .as_ref()
            .unwrap()
            .text()
            .unwrap()
            .contains("other five"));
        let wt = sides.worktree.as_ref().unwrap().text().unwrap();
        assert!(has_conflict_markers(wt));
        assert_eq!(parse_markers(wt).len(), 1);
        assert!(sides.all_text() && !sides.any_binary());

        // the engine reproduces git's working file (default merge style, labels aside)
        let m3 = super::super::merge3::merge3(
            sides.base.as_ref().unwrap().text().unwrap(),
            sides.ours.as_ref().unwrap().text().unwrap(),
            sides.theirs.as_ref().unwrap().text().unwrap(),
            &Default::default(),
        );
        assert_eq!(m3.conflict_count(), 1);

        // marking resolved with markers present is refused, then works once edited
        assert_eq!(
            mark_resolved_checked(&r, f, None).unwrap(),
            Err(MarkersRemain)
        );
        write_resolved(&r, &f.path, b"resolved\n", None).unwrap();
        assert!(list_conflicts(&r, None).unwrap().is_empty());
        assert_eq!(t.git(&["show", ":f"]), "resolved\n");
        assert_eq!(mark_resolved_checked(&r, f, None).unwrap(), Ok(()));
    }

    #[test]
    fn real_take_side_whole_file() {
        let t = TestRepo::new();
        diverge(
            &t,
            &[("f", &base_lines()), ("g", &base_lines())],
            |t| {
                modify(t, "line 2\n", "main\n");
                t.write("g", "main g\n");
            },
            |t| {
                modify(t, "line 2\n", "other\n");
                t.write("g", "other g\n");
            },
        );
        assert!(!t.git_ok(&["merge", "other"]));
        let r = crepo(&t);
        assert_eq!(list_conflicts(&r, None).unwrap().len(), 2);
        assert!(take_side(&r, Path::new("f"), Side::Theirs, None).unwrap());
        assert!(take_side(&r, Path::new("g"), Side::Ours, None).unwrap());
        assert!(list_conflicts(&r, None).unwrap().is_empty());
        assert!(std::fs::read_to_string(t.path().join("f"))
            .unwrap()
            .contains("other"));
        assert_eq!(
            std::fs::read_to_string(t.path().join("g")).unwrap(),
            "main g\n"
        );
    }

    #[test]
    fn real_add_add() {
        let t = TestRepo::new();
        diverge(
            &t,
            &[("keep", "k\n")],
            |t| t.write("n", "main version\n"),
            |t| t.write("n", "other version\n"),
        );
        assert!(!t.git_ok(&["merge", "other"]));
        let r = crepo(&t);
        let files = list_conflicts(&r, None).unwrap();
        assert_eq!(files[0].kind, ConflictKind::BothAdded);
        assert!(files[0].base.is_none());
        let s = load_sides(&r, &files[0], &LoadOptions::default(), None).unwrap();
        assert!(s.base.is_none());
        assert_eq!(s.ours.unwrap().text(), Some("main version\n"));
        assert_eq!(s.theirs.unwrap().text(), Some("other version\n"));
    }

    #[test]
    fn real_delete_modify_both_directions() {
        // main deletes, other modifies => DeletedByUs
        let t = TestRepo::new();
        diverge(
            &t,
            &[("f", &base_lines()), ("g", &base_lines())],
            |t| {
                t.git(&["rm", "-q", "f"]);
                modify_file(t, "g", "line 3\n", "main g\n");
            },
            |t| {
                modify(t, "line 3\n", "other\n");
                t.git(&["rm", "-q", "g"]);
            },
        );
        assert!(!t.git_ok(&["merge", "other"]));
        let r = crepo(&t);
        let files = list_conflicts(&r, None).unwrap();
        let kinds: Vec<_> = files.iter().map(|f| (f.path.clone(), f.kind)).collect();
        assert_eq!(
            kinds,
            vec![
                (p("f"), ConflictKind::DeletedByUs),
                (p("g"), ConflictKind::DeletedByThem)
            ]
        );
        let s = load_sides(&r, &files[0], &LoadOptions::default(), None).unwrap();
        assert!(s.ours.is_none() && s.theirs.is_some() && s.base.is_some());
        // f: keep modified version; g: delete
        resolve_delete_modify(&r, &files[0], DeleteChoice::Keep, None).unwrap();
        resolve_delete_modify(&r, &files[1], DeleteChoice::Delete, None).unwrap();
        assert!(list_conflicts(&r, None).unwrap().is_empty());
        assert!(t.path().join("f").exists());
        assert!(!t.path().join("g").exists());
    }

    fn modify_file(t: &TestRepo, name: &str, old: &str, new: &str) {
        let c = std::fs::read_to_string(t.path().join(name)).unwrap();
        t.write(name, &c.replace(old, new));
    }

    #[test]
    fn real_take_deleted_side_deletes() {
        let t = TestRepo::new();
        diverge(
            &t,
            &[("f", &base_lines())],
            |t| {
                t.git(&["rm", "-q", "f"]);
            },
            |t| modify(t, "line 3\n", "other\n"),
        );
        assert!(!t.git_ok(&["merge", "other"]));
        let r = crepo(&t);
        // "ours" deleted the file: taking ours deletes it
        assert!(!take_side(&r, Path::new("f"), Side::Ours, None).unwrap());
        assert!(list_conflicts(&r, None).unwrap().is_empty());
        assert!(!t.path().join("f").exists());
    }

    #[test]
    fn real_rename_modify_conflicts_at_destination() {
        let t = TestRepo::new();
        diverge(
            &t,
            &[("f", &base_lines())],
            |t| {
                t.git(&["mv", "f", "renamed"]);
                modify_file(t, "renamed", "line 5\n", "main five\n");
            },
            |t| modify(t, "line 5\n", "other five\n"),
        );
        assert!(!t.git_ok(&["merge", "other"]));
        let files = list_conflicts(&crepo(&t), None).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, p("renamed"));
        assert_eq!(files[0].kind, ConflictKind::BothModified);
    }

    #[test]
    fn real_rename_rename() {
        let t = TestRepo::new();
        diverge(
            &t,
            &[("f", &base_lines())],
            |t| {
                t.git(&["mv", "f", "g2"]);
            },
            |t| {
                t.git(&["mv", "f", "g1"]);
            },
        );
        assert!(!t.git_ok(&["merge", "other"]));
        let files = list_conflicts(&crepo(&t), None).unwrap();
        assert_eq!(files.len(), 3, "{files:?}");
        let rr = files
            .iter()
            .find(|f| f.kind == ConflictKind::RenameRename)
            .unwrap();
        assert_eq!(rr.path, p("f"));
        assert_eq!(rr.rename_targets, Some((p("g2"), p("g1"))));
        assert_eq!(
            files
                .iter()
                .filter(|f| f.renamed_from == Some(p("f")))
                .count(),
            2
        );
    }

    #[test]
    fn real_binary_conflict() {
        let t = TestRepo::new();
        let bin = |tag: u8| [b"PNG\0".as_slice(), &[tag; 16]].concat();
        let write_bin =
            |t: &TestRepo, tag: u8| std::fs::write(t.path().join("img.bin"), bin(tag)).unwrap();
        write_bin(&t, 0);
        t.commit_all("base");
        t.git(&["checkout", "-q", "-b", "other"]);
        write_bin(&t, 2);
        t.commit_all("other");
        t.git(&["checkout", "-q", "main"]);
        write_bin(&t, 1);
        t.commit_all("main");
        assert!(!t.git_ok(&["merge", "other"]));
        let r = crepo(&t);
        let files = list_conflicts(&r, None).unwrap();
        assert_eq!(files[0].kind, ConflictKind::BothModified);
        let s = load_sides(&r, &files[0], &LoadOptions::default(), None).unwrap();
        assert!(s.any_binary() && !s.all_text());
        assert_eq!(s.ours.as_ref().unwrap().bytes, bin(1));
        assert_eq!(s.theirs.as_ref().unwrap().bytes, bin(2));
        // too-large guard
        let tiny = LoadOptions { max_bytes: 4 };
        assert!(matches!(
            load_sides(&r, &files[0], &tiny, None),
            Err(ConflictError::TooLarge { .. })
        ));
        take_side(&r, Path::new("img.bin"), Side::Theirs, None).unwrap();
        assert_eq!(std::fs::read(t.path().join("img.bin")).unwrap(), bin(2));
    }

    #[test]
    fn real_attributes_marker_size_and_merge_binary() {
        let t = TestRepo::new();
        diverge(
            &t,
            &[
                (
                    ".gitattributes",
                    "f conflict-marker-size=11\nh merge=binary\n",
                ),
                ("f", &base_lines()),
                ("h", "one\n"),
            ],
            |t| {
                modify(t, "line 5\n", "main\n");
                t.write("h", "main h\n");
            },
            |t| {
                modify(t, "line 5\n", "other\n");
                t.write("h", "other h\n");
            },
        );
        assert!(!t.git_ok(&["merge", "other"]));
        let files = list_conflicts(&crepo(&t), None).unwrap();
        let f = files.iter().find(|f| f.path == p("f")).unwrap();
        let h = files.iter().find(|f| f.path == p("h")).unwrap();
        assert_eq!(f.marker_size, 11);
        assert!(!f.attr_binary && h.attr_binary);
        let wt = std::fs::read_to_string(t.path().join("f")).unwrap();
        assert_eq!(parse_markers_sized(&wt, 11).len(), 1);
        assert!(parse_markers(&wt).is_empty());
    }

    #[test]
    fn real_rebase_conflict_swaps_ours_and_theirs() {
        let t = TestRepo::new();
        t.write("f", &base_lines());
        t.commit_all("base");
        t.git(&["checkout", "-q", "-b", "topic"]);
        modify(&t, "line 5\n", "topic five\n");
        t.commit_all("topic change");
        t.git(&["checkout", "-q", "main"]);
        modify(&t, "line 5\n", "main five\n");
        t.commit_all("main change");
        t.git(&["checkout", "-q", "topic"]);
        assert!(!t.git_ok(&["rebase", "main"]));
        let r = crepo(&t);
        let files = list_conflicts(&r, None).unwrap();
        assert_eq!(files[0].kind, ConflictKind::BothModified);
        let c = read_context(&r, None).unwrap();
        assert_eq!(c.operation, Some(Operation::Rebase));
        assert!(c.swapped);
        assert_eq!(c.ours.name, "main");
        assert_eq!(c.rebasing_branch.as_deref(), Some("topic"));
        assert_eq!(c.theirs.summary.as_deref(), Some("topic change"));
        // stage 2 is the upstream side, stage 3 the replayed commit
        let s = load_sides(&r, &files[0], &LoadOptions::default(), None).unwrap();
        assert!(s.ours.unwrap().text().unwrap().contains("main five"));
        assert!(s.theirs.unwrap().text().unwrap().contains("topic five"));
        // --theirs during rebase = the user's replayed commit
        take_side(&r, Path::new("f"), Side::Theirs, None).unwrap();
        assert!(std::fs::read_to_string(t.path().join("f"))
            .unwrap()
            .contains("topic five"));
        assert!(t.git_ok(&["-c", "core.editor=true", "rebase", "--continue"]));
    }

    #[test]
    fn real_cherry_pick_conflict() {
        let t = TestRepo::new();
        diverge(
            &t,
            &[("f", &base_lines())],
            |t| modify(t, "line 5\n", "main five\n"),
            |t| modify(t, "line 5\n", "picked five\n"),
        );
        let picked = t.git(&["rev-parse", "other"]).trim().to_string();
        assert!(!t.git_ok(&["cherry-pick", "other"]));
        let r = crepo(&t);
        assert_eq!(list_conflicts(&r, None).unwrap().len(), 1);
        let c = read_context(&r, None).unwrap();
        assert_eq!(c.operation, Some(Operation::CherryPick));
        assert_eq!(c.ours.name, "main");
        assert_eq!(c.theirs.name, picked[..7]);
        assert_eq!(c.theirs.summary.as_deref(), Some("other change"));
        assert!(!c.swapped);
    }

    #[test]
    fn real_symlink_path_traversal_is_rejected() {
        let t = TestRepo::new();
        t.write("a", "x\n");
        t.commit_all("base");
        let r = crepo(&t);
        assert!(matches!(
            write_file(&r, Path::new("../escape"), b"x"),
            Err(ConflictError::BadPath(_))
        ));
        assert!(matches!(
            mark_resolved(&r, Path::new("/etc/passwd"), None),
            Err(ConflictError::BadPath(_))
        ));
    }

    #[test]
    fn open_finds_root_and_git_dir() {
        let t = TestRepo::new();
        t.write("a", "x\n");
        t.commit_all("base");
        let sub = t.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let r = ConflictRepo::open(GitService::new(), &sub, None).unwrap();
        assert_eq!(r.root, t.path());
        assert_eq!(r.git_dir, t.path().join(".git"));
        assert!(list_conflicts(&r.with_env(hermetic_env(&t.home())), None)
            .unwrap()
            .is_empty());
        assert!(ConflictRepo::open(GitService::new(), Path::new("/proc"), None).is_err());
    }
}
