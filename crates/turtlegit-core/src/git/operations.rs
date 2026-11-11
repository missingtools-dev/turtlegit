//! Conflict list, abort/continue and special conflicts (steps 3.3 - 3.5): the pure,
//! UI-independent logic on top of [`super::conflict`].
//!
//! # Contents
//! 1. **Operation commands**: [`op_command`] builds `merge|rebase|cherry-pick|revert|am`
//!    `--abort|--continue|--skip` (merge continues with `commit --no-edit`), always with
//!    `GIT_EDITOR=true` so no editor opens; [`supports`], [`op_title`], [`execute`].
//! 2. **Readiness / outcome**: [`continue_readiness`] (blocked while conflicts remain) and
//!    [`classify_outcome`] (finished / stopped on the next conflicts / failed).
//! 3. **Banner**: [`banner`] ("MERGING", "REBASING 2/5", ours/theirs names, the rebase swap
//!    note), [`read_progress`] for the step counter.
//! 4. **Per-file model**: [`Special`] (text, binary, delete/modify, rename/rename,
//!    submodule, ...), [`kind_label`], [`file_actions`] / [`choices`] (which buttons make
//!    sense), [`explanation`], [`load_snapshot`] (one worker call that gathers everything the
//!    list dialog shows), [`resolve_rename_rename`], [`take_submodule_side`].
//! 5. **External merge tool**: [`discover_mergetool`] (configured `merge.tool`, else a GUI
//!    tool on `PATH`) and [`mergetool_command`] (`git mergetool --no-prompt`).
//! 6. [`fs_signature`]: a stat-only fingerprint used to poll for changes while the list is open.
//!
//! Blocking functions (they run git) are marked; call them from a worker thread.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::conflict::{
    self, ConflictContext, ConflictError, ConflictKind, ConflictRepo, ConflictedFile, Side,
};
use super::repo::{self, Operation};
use super::{GitCommand, GitOutput};
use crate::tasks::TaskContext;

// ---------------------------------------------------------------------------------------
// Operation commands
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpAction {
    Abort,
    Continue,
    Skip,
}

/// Human name used in titles and messages.
pub fn op_name(op: Operation) -> &'static str {
    match op {
        Operation::Merge => "merge",
        Operation::Rebase => "rebase",
        Operation::Am => "patch series (am)",
        Operation::CherryPick => "cherry-pick",
        Operation::Revert => "revert",
        Operation::Bisect => "bisect",
    }
}

/// `Abort merge`, `Continue rebase`, `Skip cherry-pick`.
pub fn op_title(op: Operation, action: OpAction) -> String {
    let verb = match action {
        OpAction::Abort => "Abort",
        OpAction::Continue => "Continue",
        OpAction::Skip => "Skip",
    };
    format!("{verb} {}", op_name(op))
}

/// Whether `action` exists for `op` (a merge cannot be skipped, bisect is not handled).
pub fn supports(op: Operation, action: OpAction) -> bool {
    match op {
        Operation::Merge => action != OpAction::Skip,
        Operation::Rebase | Operation::Am | Operation::CherryPick | Operation::Revert => true,
        Operation::Bisect => false,
    }
}

/// Operations the abort/continue actions are enabled for.
pub fn is_handled(op: Operation) -> bool {
    op != Operation::Bisect
}

/// The git invocation for `action` on the half-done `op`; `None` when unsupported.
pub fn op_command(root: &Path, op: Operation, action: OpAction) -> Option<GitCommand> {
    if !supports(op, action) {
        return None;
    }
    let flag = match action {
        OpAction::Abort => "--abort",
        OpAction::Continue => "--continue",
        OpAction::Skip => "--skip",
    };
    let args: Vec<&str> = match (op, action) {
        (Operation::Merge, OpAction::Abort) => vec!["merge", "--abort"],
        (Operation::Merge, OpAction::Continue) => vec!["commit", "--no-edit"],
        (Operation::Rebase, _) => vec!["rebase", flag],
        (Operation::Am, _) => vec!["am", flag],
        (Operation::CherryPick, _) => vec!["cherry-pick", flag],
        (Operation::Revert, _) => vec!["revert", flag],
        _ => return None,
    };
    Some(
        GitCommand::new(args)
            .cwd(root)
            // never open an editor for the commit message / todo list
            .env("GIT_EDITOR", "true")
            .env("GIT_SEQUENCE_EDITOR", "true"),
    )
}

/// Run [`op_command`] with the repository's environment. Returns the raw output (a non-zero
/// exit is normal when the operation stops on the next conflicts). Blocking.
pub fn execute(
    repo: &ConflictRepo,
    op: Operation,
    action: OpAction,
    ctx: Option<&TaskContext>,
) -> Result<GitOutput, ConflictError> {
    let cmd = op_command(&repo.root, op, action).ok_or_else(|| {
        ConflictError::Parse(format!("{} is not available", op_title(op, action)))
    })?;
    let mut run = repo.command(cmd.args.clone());
    run.env.extend(cmd.env);
    Ok(repo.git().run(&run, ctx)?)
}

// ---------------------------------------------------------------------------------------
// Readiness and outcome
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// Why continuing is refused.
    Blocked(String),
}

/// Continue is only possible when no path is unmerged.
pub fn continue_readiness(op: Operation, unresolved: usize) -> Readiness {
    if unresolved == 0 {
        Readiness::Ready
    } else {
        Readiness::Blocked(format!(
            "{unresolved} file{} still {} unresolved conflicts. Resolve and mark {} resolved \
             before you continue the {}.",
            if unresolved == 1 { "" } else { "s" },
            if unresolved == 1 { "has" } else { "have" },
            if unresolved == 1 { "it" } else { "them" },
            op_name(op)
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpOutcome {
    /// The operation finished (or was aborted / skipped to the end).
    Done(String),
    /// Still in progress with new conflicts (the next rebase step, ...).
    Stopped(String),
    /// Failed without conflicts (empty commit, hook, ...): message for the user.
    Failed(String),
}

/// Interpret the state after running `action`: `ok` = exit status 0, `op_after` the operation
/// still in progress, `conflicts_after` the unmerged paths, `progress` the step counter.
pub fn classify_outcome(
    op: Operation,
    action: OpAction,
    ok: bool,
    op_after: Option<Operation>,
    conflicts_after: usize,
    progress: Option<OpProgress>,
) -> OpOutcome {
    let name = op_name(op);
    if op_after.is_some() && conflicts_after > 0 {
        let at = progress.map(|p| format!(" ({p})")).unwrap_or_default();
        return OpOutcome::Stopped(format!(
            "The {name} stopped again{at}: {conflicts_after} file{} in conflict.",
            if conflicts_after == 1 { "" } else { "s" }
        ));
    }
    if ok {
        let text = match action {
            OpAction::Abort => format!("The {name} was aborted; the previous state is restored."),
            OpAction::Continue if op_after.is_some() => {
                format!("The {name} continues; the next step succeeded.")
            }
            OpAction::Continue => format!("The {name} is complete."),
            OpAction::Skip => format!("Skipped; the {name} moved on."),
        };
        return OpOutcome::Done(text);
    }
    let hint = match (op, action) {
        (Operation::CherryPick | Operation::Revert | Operation::Rebase | Operation::Am, _)
            if action == OpAction::Continue =>
        {
            " If the commit became empty, use 'Skip' to drop it."
        }
        _ => "",
    };
    OpOutcome::Failed(format!(
        "{} failed.{hint} See the git output for details.",
        op_title(op, action)
    ))
}

// ---------------------------------------------------------------------------------------
// Banner
// ---------------------------------------------------------------------------------------

/// Step counter of a rebase / am (`rebase-merge/msgnum` of `end`, `rebase-apply/next` of `last`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpProgress {
    pub current: u32,
    pub total: u32,
}

impl std::fmt::Display for OpProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.current, self.total)
    }
}

fn read_num(p: PathBuf) -> Option<u32> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

/// Step counter of the operation, if it has one.
pub fn read_progress(git_dir: &Path, op: Operation) -> Option<OpProgress> {
    let (dir, cur, tot) = match op {
        Operation::Rebase if git_dir.join("rebase-merge").is_dir() => {
            ("rebase-merge", "msgnum", "end")
        }
        Operation::Rebase | Operation::Am => ("rebase-apply", "next", "last"),
        _ => return None,
    };
    let current = read_num(git_dir.join(dir).join(cur))?;
    let total = read_num(git_dir.join(dir).join(tot))?;
    (total > 0).then_some(OpProgress { current, total })
}

/// What the "operation in progress" banner shows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Banner {
    /// `MERGING`, `REBASING 2/5`, ...
    pub title: String,
    /// Names of ours and theirs.
    pub detail: String,
    /// Extra explanation (the rebase swap), empty if none.
    pub note: String,
}

/// `None` when no operation is in progress (or bisect, which has no conflicts to resolve).
pub fn banner(ctx: &ConflictContext, progress: Option<OpProgress>) -> Option<Banner> {
    let op = ctx.operation.filter(|o| is_handled(*o))?;
    let step = progress.map(|p| format!(" {p}")).unwrap_or_default();
    let (word, detail) = match op {
        Operation::Merge => (
            "MERGING",
            format!(
                "Merging {} into {}",
                ctx.theirs.name,
                if ctx.ours.name.is_empty() {
                    "the current branch"
                } else {
                    &ctx.ours.name
                }
            ),
        ),
        Operation::Rebase => (
            "REBASING",
            match &ctx.rebasing_branch {
                Some(b) => format!("Rebasing {b} onto {}", ctx.ours.name),
                None => format!("Rebasing onto {}", ctx.ours.name),
            },
        ),
        Operation::Am => ("APPLYING PATCH", "Applying a mailbox patch".to_string()),
        Operation::CherryPick => (
            "CHERRY-PICKING",
            format!("Picking {} onto {}", ctx.theirs.display(), ctx.ours.name),
        ),
        Operation::Revert => (
            "REVERTING",
            format!("Reverting {} on {}", ctx.theirs.display(), ctx.ours.name),
        ),
        Operation::Bisect => return None,
    };
    let note = if ctx.swapped && op == Operation::Am {
        format!(
            "During an am the sides are swapped like in a rebase: 'ours' is {} (the branch the \
             patches are applied to), 'theirs' is the patch being applied.",
            ctx.ours.name
        )
    } else if ctx.swapped {
        format!(
            "During a rebase the sides are swapped: 'ours' is {} (the branch being rebuilt), \
             'theirs' is {} (your commit being replayed).",
            ctx.ours.name,
            ctx.theirs.display()
        )
    } else {
        String::new()
    };
    Some(Banner {
        title: format!("{word}{step}"),
        detail: format!(
            "{detail}.  ours: {}  |  theirs: {}",
            ctx.ours.name, ctx.theirs.name
        ),
        note,
    })
}

// ---------------------------------------------------------------------------------------
// Per-file model
// ---------------------------------------------------------------------------------------

/// How a conflicted path is best resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Special {
    /// Both sides have text: merge editor, whole-file choice, external tool.
    Text,
    Binary,
    /// One side deleted the file, the other modified it (or added it).
    DeleteModify,
    BothDeleted,
    /// Base entry of a file renamed differently on both sides.
    RenameRename,
    Submodule,
    /// Symlink / type conflict: whole-file choice only.
    Symlink,
}

/// Classify a file; `binary` = a side contains NUL bytes (see [`looks_binary`]).
pub fn special_of(file: &ConflictedFile, binary: bool) -> Special {
    if file.submodule {
        Special::Submodule
    } else if file.kind == ConflictKind::RenameRename {
        Special::RenameRename
    } else if file.kind == ConflictKind::BothDeleted {
        Special::BothDeleted
    } else if file.ours.as_ref().is_some_and(|s| s.is_symlink())
        || file.theirs.as_ref().is_some_and(|s| s.is_symlink())
    {
        Special::Symlink
    } else if file.ours.is_none() || file.theirs.is_none() {
        Special::DeleteModify
    } else if binary || file.attr_binary {
        Special::Binary
    } else {
        Special::Text
    }
}

/// `both modified`, `deleted by us`, ... (by index stages only; see [`file_label`]).
pub fn kind_label(kind: ConflictKind) -> &'static str {
    match kind {
        ConflictKind::BothModified => "both modified",
        ConflictKind::BothAdded => "both added",
        ConflictKind::DeletedByUs => "deleted by us",
        ConflictKind::DeletedByThem => "deleted by them",
        ConflictKind::AddedByUs => "added by us",
        ConflictKind::AddedByThem => "added by them",
        ConflictKind::BothDeleted => "both deleted",
        ConflictKind::RenameRename => "renamed by both",
    }
}

/// The badge of a row: the stage based [`kind_label`], refined by rename detection
/// ([`ConflictedFile::renamed_by_us`] / `renamed_by_them`) so that every kind reads differently:
/// `deleted by us, modified by them`, `renamed by us, deleted by them`, `renamed by both`, ...
pub fn file_label(file: &ConflictedFile) -> String {
    let (us, them) = (file.renamed_by_us.is_some(), file.renamed_by_them.is_some());
    match file.kind {
        ConflictKind::DeletedByUs if them => "deleted by us, renamed by them".into(),
        ConflictKind::DeletedByUs => "deleted by us, modified by them".into(),
        ConflictKind::DeletedByThem if us => "renamed by us, deleted by them".into(),
        ConflictKind::DeletedByThem => "modified by us, deleted by them".into(),
        ConflictKind::BothAdded if us && them => "renamed by both to the same name".into(),
        ConflictKind::BothAdded if us => "renamed by us, added by them".into(),
        ConflictKind::BothAdded if them => "added by us, renamed by them".into(),
        ConflictKind::BothModified if us && them => "modified by both, renamed by both".into(),
        ConflictKind::BothModified if us => "modified by both, renamed by us".into(),
        ConflictKind::BothModified if them => "modified by both, renamed by them".into(),
        ConflictKind::BothDeleted => "deleted by both".into(),
        ConflictKind::RenameRename => "renamed by both, different names".into(),
        k => kind_label(k).into(),
    }
}

/// Small second badge: `binary`, `submodule`, `mode`, ...
pub fn tag_label(file: &ConflictedFile, special: Special) -> &'static str {
    match special {
        Special::Binary => "binary",
        Special::Submodule => "submodule",
        Special::Symlink => "symlink",
        _ if file.mode_conflict => "mode",
        _ => "",
    }
}

/// Text of the green "continue" bar once no conflicted file is left. `seen` is the number of
/// conflicted files the window has shown so far: with none (a patch that did not apply and left
/// nothing to resolve, an emptied commit) "all conflicts are resolved" would mislead.
pub fn ready_text(op: Operation, seen: usize) -> String {
    match (op, seen) {
        (Operation::Merge, 0) => {
            "No conflicted files. Commit the merge to finish this step.".into()
        }
        (Operation::Merge, _) => {
            "All conflicts are resolved. Commit the merge to finish this step.".into()
        }
        (Operation::Am, 0) => "The patch left no conflicts to resolve (it did not apply cleanly). \
             Fix the files by hand and stage them, then continue; or skip the patch; or abort."
            .into(),
        (_, 0) => format!(
            "No conflicted files. Continue the {}; if the commit became empty use Skip.",
            op_name(op)
        ),
        (_, _) => format!(
            "All conflicts are resolved. Continue the {} to finish this step.",
            op_name(op)
        ),
    }
}

/// Placeholder of the empty list.
pub fn empty_text(op: Option<Operation>, seen: usize) -> &'static str {
    match (op, seen) {
        (None, _) => "No conflicted files.",
        (Some(Operation::Am), 0) => "The patch did not apply cleanly and left no conflicted files.",
        (Some(_), 0) => "No conflicted files.",
        (Some(_), _) => "No conflicted files left.",
    }
}

/// Buttons of a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAction {
    MergeEditor,
    TakeOurs,
    TakeTheirs,
    Mergetool,
    MarkResolved,
    OpenInEditor,
    ShowDiff,
}

/// The generic buttons for a file (the two kind-specific [`choices`] come on top).
pub fn file_actions(special: Special) -> Vec<FileAction> {
    use FileAction::*;
    match special {
        Special::Text => vec![
            MergeEditor,
            TakeOurs,
            TakeTheirs,
            Mergetool,
            MarkResolved,
            OpenInEditor,
            ShowDiff,
        ],
        Special::Binary | Special::Submodule | Special::Symlink => {
            let mut v = vec![TakeOurs, TakeTheirs];
            if special != Special::Submodule {
                v.push(MarkResolved);
            }
            v
        }
        Special::DeleteModify | Special::BothDeleted | Special::RenameRename => vec![],
    }
}

/// What the kind-specific choice buttons do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Keep the file (the side that still has it).
    Keep,
    /// Accept the deletion.
    Delete,
    /// rename/rename: use our new name / their new name.
    OurName,
    TheirName,
    /// rename/rename: keep both copies under their two new names.
    BothNames,
}

/// Choice buttons (label, choice) of a file; at most three.
pub fn choices(file: &ConflictedFile, special: Special) -> Vec<(String, Choice)> {
    match special {
        Special::DeleteModify => {
            let keep = match file.kind {
                ConflictKind::DeletedByUs if file.renamed_by_them.is_some() => {
                    "Keep renamed file (theirs)"
                }
                ConflictKind::DeletedByThem if file.renamed_by_us.is_some() => {
                    "Keep renamed file (ours)"
                }
                ConflictKind::DeletedByUs => "Keep modified file (theirs)",
                ConflictKind::DeletedByThem => "Keep modified file (ours)",
                ConflictKind::AddedByUs => "Keep file (ours)",
                ConflictKind::AddedByThem => "Keep file (theirs)",
                _ => "Keep file",
            };
            vec![
                (keep.to_string(), Choice::Keep),
                ("Accept deletion".to_string(), Choice::Delete),
            ]
        }
        Special::BothDeleted => vec![("Accept deletion".to_string(), Choice::Delete)],
        Special::RenameRename => {
            let (o, t) = file.rename_targets.clone().unwrap_or_default();
            vec![
                (format!("Use our name ({})", o.display()), Choice::OurName),
                (
                    format!("Use their name ({})", t.display()),
                    Choice::TheirName,
                ),
                ("Keep both names".to_string(), Choice::BothNames),
            ]
        }
        _ => Vec::new(),
    }
}

/// Explanatory sentence for a row (who did what, with the paths involved), `""` for plain
/// text conflicts.
pub fn explanation(file: &ConflictedFile, special: Special, ctx: &ConflictContext) -> String {
    let (ours, theirs) = (&ctx.ours.name, &ctx.theirs.name);
    let path = file.path.display();
    let from_us = file.renamed_by_us.as_ref().map(|f| f.display().to_string());
    let from_them = file
        .renamed_by_them
        .as_ref()
        .map(|f| f.display().to_string());
    let mut s = match special {
        Special::Text => match (&from_us, &from_them, file.kind) {
            (Some(a), Some(b), ConflictKind::BothAdded) => format!(
                "We renamed '{a}' to '{path}' ({ours}); they renamed '{b}' to '{path}' \
                 ({theirs}). Two different files got the same name: merge them or take one side."
            ),
            (Some(a), None, ConflictKind::BothAdded) => format!(
                "We renamed '{a}' to '{path}' ({ours}); they added another file with that name \
                 ({theirs}). Merge the two or take one side."
            ),
            (None, Some(b), ConflictKind::BothAdded) => format!(
                "We added '{path}' ({ours}); they renamed '{b}' to that name ({theirs}). Merge \
                 the two or take one side."
            ),
            (Some(a), _, ConflictKind::BothModified) => format!(
                "We renamed '{a}' to '{path}' ({ours}); the contents were changed on both \
                 sides. Merge the contents."
            ),
            (None, Some(b), ConflictKind::BothModified) => format!(
                "They renamed '{b}' to '{path}' ({theirs}); the contents were changed on both \
                 sides. Merge the contents."
            ),
            _ => String::new(),
        },
        Special::Binary => {
            "Binary file: it cannot be merged line by line. Choose one side as a whole.".to_string()
        }
        Special::Submodule => format!(
            "Submodule conflict: both sides moved '{}' to different commits. Choose which \
             commit to keep (the submodule's own checkout is not touched).",
            file.path.display()
        ),
        Special::Symlink => {
            "Symbolic link or file type changed on one side. Choose one side as a whole."
                .to_string()
        }
        Special::BothDeleted => {
            format!(
                "Both sides deleted '{path}' ({ours} and {theirs}). Accept the deletion to finish."
            )
        }
        Special::RenameRename => {
            let (o, t) = file.rename_targets.clone().unwrap_or_default();
            format!(
                "We renamed '{path}' to '{}' ({ours}); they renamed it to '{}' ({theirs}). Pick \
                 the name to keep (the other copy is removed) or keep both.",
                o.display(),
                t.display()
            )
        }
        Special::DeleteModify => match file.kind {
            ConflictKind::DeletedByUs => match &from_them {
                Some(f) => format!(
                    "We deleted '{f}' ({ours}); they renamed it to '{path}' ({theirs}). Keep the \
                     renamed file or accept our deletion."
                ),
                None => format!(
                    "We deleted '{path}' ({ours}); they modified it ({theirs}). Keep their \
                     modified file or accept our deletion."
                ),
            },
            ConflictKind::DeletedByThem => match &from_us {
                Some(f) => format!(
                    "We renamed '{f}' to '{path}' ({ours}); they deleted '{f}' ({theirs}). Keep \
                     the renamed file or accept their deletion."
                ),
                None => format!(
                    "We modified '{path}' ({ours}); they deleted it ({theirs}). Keep our \
                     modified file or accept their deletion."
                ),
            },
            ConflictKind::AddedByUs | ConflictKind::AddedByThem => match &file.renamed_from {
                Some(from) => format!(
                    "Destination of a rename of '{}' (renamed differently on the other side): \
                     use the 'renamed by both' entry to pick the name.",
                    from.display()
                ),
                None => {
                    let (who, side) = if file.kind == ConflictKind::AddedByUs {
                        ("We", ours)
                    } else {
                        ("They", theirs)
                    };
                    format!(
                        "{who} added '{path}' ({side}); the other side has nothing there (for \
                         example a file/folder clash). Keep the file or accept the deletion."
                    )
                }
            },
            _ => String::new(),
        },
    };
    if file.mode_conflict {
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str(
            "The file mode (executable bit / type) differs between the sides; check it after \
             resolving ('git ls-files -s').",
        );
    }
    s
}

/// NUL byte in the first 8000 bytes (git's heuristic).
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|b| *b == 0)
}

fn human_size(n: u64) -> String {
    const KIB: f64 = 1024.0;
    let f = n as f64;
    if n < 1024 {
        format!("{n} bytes")
    } else if f < KIB * KIB {
        format!("{:.1} KiB", f / KIB)
    } else {
        format!("{:.1} MiB", f / KIB / KIB)
    }
}

/// `ours: 12.0 KiB (a1b2c3d4)  |  theirs: 13 bytes (e5f6a7b8)  |  differ`
pub fn side_summary(ours: Option<(u64, &str)>, theirs: Option<(u64, &str)>) -> String {
    let one = |l: &str, s: Option<(u64, &str)>| match s {
        Some((n, oid)) => format!("{l}: {} ({})", human_size(n), &oid[..oid.len().min(8)]),
        None => format!("{l}: none"),
    };
    let rel = match (ours, theirs) {
        (Some((a, x)), Some((b, y))) => {
            if x == y {
                "identical content"
            } else if a == b {
                "same size, different content"
            } else {
                "different"
            }
        }
        _ => "",
    };
    let mut s = format!("{}  |  {}", one("ours", ours), one("theirs", theirs));
    if !rel.is_empty() {
        s.push_str("  |  ");
        s.push_str(rel);
    }
    s
}

/// One row of the list dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictItem {
    pub file: ConflictedFile,
    pub special: Special,
    /// Binary size/hash line (empty for other kinds).
    pub info: String,
}

/// Everything the list dialog shows, gathered by one blocking call.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub items: Vec<ConflictItem>,
    pub context: ConflictContext,
    pub progress: Option<OpProgress>,
}

impl Snapshot {
    pub fn operation(&self) -> Option<Operation> {
        self.context.operation
    }
}

fn blob_size(repo: &ConflictRepo, oid: &str, ctx: Option<&TaskContext>) -> Option<u64> {
    let out = repo
        .git()
        .run(&repo.command(["cat-file", "-s", oid]), ctx)
        .ok()?;
    out.success()
        .then(|| out.stdout_str().trim().parse().ok())
        .flatten()
}

/// List the conflicts and read the operation context. Blocking.
pub fn load_snapshot(
    repo: &ConflictRepo,
    ctx: Option<&TaskContext>,
) -> Result<Snapshot, ConflictError> {
    let mut files = conflict::list_conflicts(repo, ctx)?;
    let context = conflict::read_context(repo, ctx)?;
    conflict::annotate_renames(repo, &mut files, &context, ctx);
    let mut items = Vec::with_capacity(files.len());
    for file in files {
        // The two destinations of a rename/rename are part of the "renamed by both" row of the
        // base path (its choices resolve all three paths), so they get no row of their own.
        if file.renamed_from.is_some() {
            continue;
        }
        let binary = !file.submodule
            && file.ours.is_some()
            && file.theirs.is_some()
            && (file.attr_binary
                || std::fs::File::open(repo.root.join(&file.path))
                    .ok()
                    .and_then(|mut f| {
                        use std::io::Read;
                        let mut buf = vec![0u8; 8000];
                        let n = f.read(&mut buf).ok()?;
                        buf.truncate(n);
                        Some(looks_binary(&buf))
                    })
                    .unwrap_or(false));
        let special = special_of(&file, binary);
        let info = if special == Special::Binary {
            let side = |s: &Option<conflict::StageInfo>| {
                s.as_ref()
                    .and_then(|i| blob_size(repo, &i.oid, ctx).map(|n| (n, i.oid.clone())))
            };
            let (o, t) = (side(&file.ours), side(&file.theirs));
            side_summary(
                o.as_ref().map(|(n, s)| (*n, s.as_str())),
                t.as_ref().map(|(n, s)| (*n, s.as_str())),
            )
        } else {
            String::new()
        };
        items.push(ConflictItem {
            file,
            special,
            info,
        });
    }
    let progress = context
        .operation
        .and_then(|op| read_progress(&repo.git_dir, op));
    Ok(Snapshot {
        items,
        context,
        progress,
    })
}

/// Resolve a [`ConflictKind::RenameRename`] entry: keep one destination, remove the other
/// destination and the base path. Blocking.
pub fn resolve_rename_rename(
    repo: &ConflictRepo,
    file: &ConflictedFile,
    keep: Choice,
    ctx: Option<&TaskContext>,
) -> Result<(), ConflictError> {
    let (ours, theirs) = file
        .rename_targets
        .clone()
        .ok_or_else(|| ConflictError::Parse("no rename targets known".into()))?;
    if keep == Choice::BothNames {
        let _ = conflict::delete_path(repo, &file.path, ctx);
        conflict::take_side(repo, &ours, Side::Ours, ctx)?;
        conflict::take_side(repo, &theirs, Side::Theirs, ctx)?;
        return Ok(());
    }
    let (keep_path, drop_path, side) = match keep {
        Choice::OurName => (ours, theirs, Side::Ours),
        Choice::TheirName => (theirs, ours, Side::Theirs),
        _ => return Err(ConflictError::Parse("not a rename choice".into())),
    };
    // The base path only has stage 1 left: drop it from the index.
    let _ = conflict::delete_path(repo, &file.path, ctx);
    if keep_path != file.path {
        conflict::take_side(repo, &keep_path, side, ctx)?;
    }
    if drop_path != file.path && drop_path != keep_path {
        conflict::delete_path(repo, &drop_path, ctx)?;
    }
    Ok(())
}

/// Submodule conflict: stage the gitlink of one side (`git update-index --cacheinfo`); the
/// submodule's own checkout is left alone. Blocking.
pub fn take_submodule_side(
    repo: &ConflictRepo,
    file: &ConflictedFile,
    side: Side,
    ctx: Option<&TaskContext>,
) -> Result<(), ConflictError> {
    conflict::checked_relative(&file.path)?;
    let stage = match side {
        Side::Ours => &file.ours,
        Side::Theirs => &file.theirs,
    };
    match stage {
        None => {
            conflict::delete_path(repo, &file.path, ctx)?;
        }
        Some(info) => {
            let mut cmd = repo.command(["update-index", "--add", "--cacheinfo"]);
            cmd.args
                .push(format!("{:o},{},{}", info.mode, info.oid, file.path.display()).into());
            repo.git().run_checked(&cmd, ctx)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// External merge tool
// ---------------------------------------------------------------------------------------

/// GUI merge tools tried (in this order) when `merge.tool` is not configured.
pub const GUI_MERGETOOLS: [&str; 6] =
    ["meld", "kdiff3", "xxdiff", "kompare", "bcompare", "p4merge"];
/// Tools that need a terminal: not usable from a terminal-less launch.
pub const TERMINAL_MERGETOOLS: [&str; 6] = [
    "vimdiff", "vimdiff1", "vimdiff2", "vimdiff3", "nvimdiff", "emerge",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergetoolChoice {
    /// `merge.tool` from the git config: let git pick it (no `--tool`).
    Configured(String),
    /// Found on `PATH`: pass `--tool=<name>`.
    Discovered(String),
    /// Nothing usable; the text is the hint for the user.
    None(String),
}

/// Decide which tool to use. `configured` = `git config merge.tool`; `on_path(name)` tells
/// whether the executable exists (see [`which`]).
pub fn discover_mergetool(
    configured: Option<&str>,
    on_path: impl Fn(&str) -> bool,
) -> MergetoolChoice {
    if let Some(c) = configured.map(str::trim).filter(|c| !c.is_empty()) {
        if TERMINAL_MERGETOOLS.contains(&c) {
            return MergetoolChoice::None(format!(
                "merge.tool is '{c}', which needs a terminal. Set a graphical tool, e.g. \
                 'git config --global merge.tool meld'."
            ));
        }
        return MergetoolChoice::Configured(c.to_string());
    }
    if let Some(t) = GUI_MERGETOOLS.iter().find(|t| on_path(t)) {
        return MergetoolChoice::Discovered((*t).to_string());
    }
    let hint = if TERMINAL_MERGETOOLS.iter().any(|t| on_path(t)) {
        "Only a terminal tool (vimdiff) was found, which cannot be started from here. \
         Install meld or kdiff3, or set 'git config merge.tool <tool>'."
    } else {
        "No merge tool is configured and none was found. Install meld or kdiff3, or set \
         'git config merge.tool <tool>'."
    };
    MergetoolChoice::None(hint.to_string())
}

/// Executable lookup on `PATH`.
pub fn which(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(d.join(name))
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
    })
}

/// `git config --get merge.tool`.
pub fn configured_mergetool_command(root: &Path) -> GitCommand {
    GitCommand::new(["config", "--get", "merge.tool"]).cwd(root)
}

/// `git mergetool --no-prompt [--tool=<tool>] -- <path>`; stdin is closed, so nothing
/// waits for a terminal.
pub fn mergetool_command(root: &Path, tool: &MergetoolChoice, path: &Path) -> Option<GitCommand> {
    let mut args: Vec<OsString> = vec![
        "--literal-pathspecs".into(),
        "mergetool".into(),
        "--no-prompt".into(),
    ];
    match tool {
        MergetoolChoice::Configured(_) => {}
        MergetoolChoice::Discovered(t) => args.push(format!("--tool={t}").into()),
        MergetoolChoice::None(_) => return None,
    }
    args.push("--".into());
    args.push(path.as_os_str().to_owned());
    Some(GitCommand::new(args).cwd(root))
}

// ---------------------------------------------------------------------------------------
// Change detection
// ---------------------------------------------------------------------------------------

/// The git directory of the working tree `root` without spawning git (`.git` directory, or
/// the `gitdir:` pointer of a linked worktree / submodule).
pub fn git_dir_fs(root: &Path) -> Option<PathBuf> {
    let dot = root.join(".git");
    if dot.is_dir() {
        return Some(dot);
    }
    let text = std::fs::read_to_string(&dot).ok()?;
    let target = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    let p = PathBuf::from(target);
    Some(if p.is_absolute() { p } else { root.join(p) })
}

/// Stat-only fingerprint (index mtime/size, operation, step counter): when it changes the
/// conflict list must be reloaded.
pub fn fs_signature(git_dir: &Path) -> String {
    let meta = std::fs::metadata(git_dir.join("index")).ok();
    let (mtime, len) = meta
        .map(|m| {
            let t = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (t, m.len())
        })
        .unwrap_or((0, 0));
    let op = repo::detect_operation(git_dir);
    let prog = op.and_then(|o| read_progress(git_dir, o));
    format!("{mtime}:{len}:{op:?}:{prog:?}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::conflict::{SideLabel, StageInfo};
    use crate::git::testutil::{hermetic_env, TestRepo};
    use crate::git::GitService;

    fn repo_for(r: &TestRepo) -> ConflictRepo {
        ConflictRepo::new(GitService::new(), r.path(), r.path().join(".git"))
            .with_env(hermetic_env(&r.home()))
    }

    fn stage(mode: u32) -> StageInfo {
        StageInfo {
            mode,
            oid: "a".repeat(40),
        }
    }

    fn file(kind: ConflictKind) -> ConflictedFile {
        let (b, o, t) = match kind {
            ConflictKind::BothModified => (true, true, true),
            ConflictKind::BothAdded => (false, true, true),
            ConflictKind::DeletedByUs => (true, false, true),
            ConflictKind::DeletedByThem => (true, true, false),
            ConflictKind::AddedByUs => (false, true, false),
            ConflictKind::AddedByThem => (false, false, true),
            ConflictKind::BothDeleted | ConflictKind::RenameRename => (true, false, false),
        };
        ConflictedFile {
            path: "f.txt".into(),
            kind,
            base: b.then(|| stage(0o100644)),
            ours: o.then(|| stage(0o100644)),
            theirs: t.then(|| stage(0o100644)),
            submodule: false,
            mode_conflict: false,
            attr_binary: false,
            marker_size: 7,
            renamed_from: None,
            rename_targets: None,
            renamed_by_us: None,
            renamed_by_them: None,
        }
    }

    fn label(n: &str) -> SideLabel {
        SideLabel {
            name: n.into(),
            ..Default::default()
        }
    }

    fn ctx(op: Operation, swapped: bool) -> ConflictContext {
        ConflictContext {
            operation: Some(op),
            ours: label("main"),
            theirs: label("feature"),
            swapped,
            rebasing_branch: swapped.then(|| "feature".to_string()),
        }
    }

    // ---- pure logic ------------------------------------------------------------------

    #[test]
    fn commands_for_every_operation_and_action() {
        let root = Path::new("/r");
        let args = |op, a| op_command(root, op, a).map(|c| c.display_args());
        use OpAction::*;
        use Operation::*;
        assert_eq!(args(Merge, Abort).as_deref(), Some("merge --abort"));
        assert_eq!(args(Merge, Continue).as_deref(), Some("commit --no-edit"));
        assert_eq!(args(Merge, Skip), None);
        for (op, name) in [
            (Rebase, "rebase"),
            (CherryPick, "cherry-pick"),
            (Revert, "revert"),
            (Am, "am"),
        ] {
            assert_eq!(args(op, Abort), Some(format!("{name} --abort")));
            assert_eq!(args(op, Continue), Some(format!("{name} --continue")));
            assert_eq!(args(op, Skip), Some(format!("{name} --skip")));
        }
        assert_eq!(args(Bisect, Abort), None);
        let c = op_command(root, Rebase, Continue).unwrap();
        assert!(c.env.iter().any(|(k, v)| k == "GIT_EDITOR" && v == "true"));
        assert_eq!(c.cwd.as_deref(), Some(root));
        assert_eq!(op_title(CherryPick, Skip), "Skip cherry-pick");
    }

    #[test]
    fn readiness_blocks_while_conflicts_remain() {
        assert_eq!(continue_readiness(Operation::Merge, 0), Readiness::Ready);
        match continue_readiness(Operation::Rebase, 2) {
            Readiness::Blocked(m) => {
                assert!(m.contains("2 files") && m.contains("have") && m.contains("rebase"))
            }
            r => panic!("{r:?}"),
        }
        match continue_readiness(Operation::Merge, 1) {
            Readiness::Blocked(m) => assert!(m.starts_with("1 file still has")),
            r => panic!("{r:?}"),
        }
    }

    #[test]
    fn outcomes() {
        use OpAction::*;
        let p = Some(OpProgress {
            current: 2,
            total: 5,
        });
        let o = classify_outcome(
            Operation::Rebase,
            Continue,
            false,
            Some(Operation::Rebase),
            1,
            p,
        );
        assert!(matches!(&o, OpOutcome::Stopped(m) if m.contains("2/5")));
        let o = classify_outcome(Operation::Merge, Continue, true, None, 0, None);
        assert_eq!(o, OpOutcome::Done("The merge is complete.".into()));
        let o = classify_outcome(
            Operation::CherryPick,
            Continue,
            false,
            Some(Operation::CherryPick),
            0,
            None,
        );
        assert!(matches!(&o, OpOutcome::Failed(m) if m.contains("Skip")));
        let o = classify_outcome(Operation::Revert, Abort, true, None, 0, None);
        assert!(matches!(o, OpOutcome::Done(m) if m.contains("aborted")));
    }

    #[test]
    fn banner_texts() {
        let b = banner(&ctx(Operation::Merge, false), None).unwrap();
        assert_eq!(b.title, "MERGING");
        assert!(b.detail.contains("feature into main") && b.note.is_empty());
        let b = banner(
            &ctx(Operation::Rebase, true),
            Some(OpProgress {
                current: 2,
                total: 5,
            }),
        )
        .unwrap();
        assert_eq!(b.title, "REBASING 2/5");
        assert!(b.detail.contains("Rebasing feature onto main"));
        assert!(b.note.contains("swapped"));
        assert_eq!(
            banner(&ctx(Operation::CherryPick, false), None)
                .unwrap()
                .title,
            "CHERRY-PICKING"
        );
        assert_eq!(
            banner(&ctx(Operation::Revert, false), None).unwrap().title,
            "REVERTING"
        );
        assert!(banner(&ctx(Operation::Bisect, false), None).is_none());
        let none = ConflictContext {
            operation: None,
            ..ctx(Operation::Merge, false)
        };
        assert!(banner(&none, None).is_none());
    }

    #[test]
    fn kinds_map_to_actions_and_choices() {
        let c = ctx(Operation::Merge, false);
        let f = file(ConflictKind::BothModified);
        assert_eq!(special_of(&f, false), Special::Text);
        assert_eq!(special_of(&f, true), Special::Binary);
        assert!(file_actions(Special::Text).contains(&FileAction::MergeEditor));
        assert!(file_actions(Special::Binary).contains(&FileAction::TakeOurs));
        assert!(!file_actions(Special::Binary).contains(&FileAction::MergeEditor));
        assert!(!file_actions(Special::Submodule).contains(&FileAction::MarkResolved));

        let du = file(ConflictKind::DeletedByUs);
        let sp = special_of(&du, false);
        assert_eq!(sp, Special::DeleteModify);
        let ch = choices(&du, sp);
        assert_eq!(ch.len(), 2);
        assert!(ch[0].0.contains("theirs") && ch[0].1 == Choice::Keep && ch[1].1 == Choice::Delete);
        assert!(explanation(&du, sp, &c).contains("We deleted"));
        let ud = file(ConflictKind::DeletedByThem);
        assert!(choices(&ud, Special::DeleteModify)[0].0.contains("ours"));

        let dd = file(ConflictKind::BothDeleted);
        assert_eq!(special_of(&dd, false), Special::BothDeleted);
        assert_eq!(choices(&dd, Special::BothDeleted).len(), 1);

        let mut rr = file(ConflictKind::RenameRename);
        rr.rename_targets = Some(("a.txt".into(), "b.txt".into()));
        assert_eq!(special_of(&rr, false), Special::RenameRename);
        let ch = choices(&rr, Special::RenameRename);
        assert!(ch[0].0.contains("a.txt") && ch[1].0.contains("b.txt"));
        assert!(explanation(&rr, Special::RenameRename, &c).contains("they renamed it to"));

        let mut sm = file(ConflictKind::BothModified);
        sm.submodule = true;
        assert_eq!(special_of(&sm, false), Special::Submodule);
        assert!(explanation(&sm, Special::Submodule, &c).contains("Submodule"));

        let mut mode = file(ConflictKind::BothModified);
        mode.mode_conflict = true;
        assert_eq!(tag_label(&mode, Special::Text), "mode");
        assert!(explanation(&mode, Special::Text, &c).contains("file mode"));
        assert_eq!(kind_label(ConflictKind::BothAdded), "both added");
    }

    #[test]
    fn binary_summary_line() {
        let a = "a1b2c3d4e5".to_string();
        let b = "f6a7b8c9d0".to_string();
        let s = side_summary(Some((2048, &a)), Some((12, &b)));
        assert_eq!(
            s,
            "ours: 2.0 KiB (a1b2c3d4)  |  theirs: 12 bytes (f6a7b8c9)  |  different"
        );
        assert!(
            side_summary(Some((5, &a)), Some((5, &b))).ends_with("same size, different content")
        );
        assert!(side_summary(Some((5, &a)), None).contains("theirs: none"));
        assert!(looks_binary(b"ab\0cd") && !looks_binary(b"text"));
    }

    #[test]
    fn mergetool_discovery_and_command() {
        let none = |_: &str| false;
        assert_eq!(
            discover_mergetool(Some("kdiff3"), none),
            MergetoolChoice::Configured("kdiff3".into())
        );
        assert!(matches!(
            discover_mergetool(Some("vimdiff"), none),
            MergetoolChoice::None(m) if m.contains("terminal")
        ));
        assert_eq!(
            discover_mergetool(None, |n| n == "kdiff3" || n == "vimdiff"),
            MergetoolChoice::Discovered("kdiff3".into())
        );
        assert_eq!(
            discover_mergetool(Some(" "), |n| n == "meld"),
            MergetoolChoice::Discovered("meld".into())
        );
        assert!(matches!(
            discover_mergetool(None, |n| n == "vimdiff"),
            MergetoolChoice::None(m) if m.contains("vimdiff")
        ));
        assert!(matches!(
            discover_mergetool(None, none),
            MergetoolChoice::None(m) if m.contains("No merge tool")
        ));
        let root = Path::new("/r");
        let p = Path::new("a b.txt");
        assert_eq!(
            mergetool_command(root, &MergetoolChoice::Configured("x".into()), p)
                .unwrap()
                .display_args(),
            "--literal-pathspecs mergetool --no-prompt -- a b.txt"
        );
        assert!(
            mergetool_command(root, &MergetoolChoice::Discovered("meld".into()), p)
                .unwrap()
                .display_args()
                .contains("--tool=meld")
        );
        assert!(mergetool_command(root, &MergetoolChoice::None(String::new()), p).is_none());
    }

    #[test]
    fn progress_files_and_signature() {
        let d = crate::git::testutil::unique_dir("opsig");
        let g = d.join("rebase-merge");
        std::fs::create_dir_all(&g).unwrap();
        assert_eq!(read_progress(&d, Operation::Rebase), None);
        std::fs::write(g.join("msgnum"), "2\n").unwrap();
        std::fs::write(g.join("end"), "5\n").unwrap();
        assert_eq!(
            read_progress(&d, Operation::Rebase),
            Some(OpProgress {
                current: 2,
                total: 5
            })
        );
        let s1 = fs_signature(&d);
        std::fs::write(g.join("msgnum"), "3\n").unwrap();
        assert_ne!(s1, fs_signature(&d));
        assert_eq!(git_dir_fs(&d), None);
        std::fs::write(d.join(".git"), "gitdir: ../elsewhere\n").unwrap();
        assert_eq!(git_dir_fs(&d), Some(d.join("../elsewhere")));
        let _ = std::fs::remove_dir_all(&d);
    }

    // ---- integration: real conflicts ---------------------------------------------------

    /// base commit on main, `side` branch changing `f.txt`, main changing it too.
    fn conflicted_pair() -> TestRepo {
        let r = TestRepo::new();
        r.write("f.txt", "base\n");
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "side"]);
        r.write("f.txt", "side\n");
        r.commit_all("side");
        r.git(&["checkout", "-q", "main"]);
        r.write("f.txt", "main\n");
        r.commit_all("main");
        r
    }

    fn read(r: &TestRepo, f: &str) -> String {
        std::fs::read_to_string(r.path().join(f)).unwrap()
    }

    fn op_of(r: &TestRepo) -> Option<Operation> {
        repo::detect_operation(&r.path().join(".git"))
    }

    #[test]
    fn merge_resolve_then_continue() {
        let r = conflicted_pair();
        assert!(!r.git_ok(&["merge", "side"]));
        let repo = repo_for(&r);
        let snap = load_snapshot(&repo, None).unwrap();
        assert_eq!(snap.items.len(), 1);
        assert_eq!(snap.items[0].special, Special::Text);
        assert_eq!(snap.operation(), Some(Operation::Merge));
        assert_eq!(snap.context.theirs.name, "side");
        assert_eq!(
            banner(&snap.context, snap.progress).unwrap().title,
            "MERGING"
        );
        assert!(matches!(
            continue_readiness(Operation::Merge, snap.items.len()),
            Readiness::Blocked(_)
        ));
        // continue refused by git while unmerged
        let out = execute(&repo, Operation::Merge, OpAction::Continue, None).unwrap();
        assert!(!out.success());

        conflict::take_side(&repo, Path::new("f.txt"), Side::Theirs, None).unwrap();
        assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
        let out = execute(&repo, Operation::Merge, OpAction::Continue, None).unwrap();
        assert!(out.success(), "{}", out.stderr_str());
        assert_eq!(op_of(&r), None);
        assert_eq!(read(&r, "f.txt"), "side\n");
        assert_eq!(
            r.git(&["rev-list", "--parents", "-1", "HEAD"])
                .split_whitespace()
                .count(),
            3
        );
    }

    #[test]
    fn merge_abort_restores_state() {
        let r = conflicted_pair();
        let before = r.git(&["rev-parse", "HEAD"]);
        assert!(!r.git_ok(&["merge", "side"]));
        let repo = repo_for(&r);
        let out = execute(&repo, Operation::Merge, OpAction::Abort, None).unwrap();
        assert!(out.success());
        assert_eq!(op_of(&r), None);
        assert_eq!(r.git(&["rev-parse", "HEAD"]), before);
        assert_eq!(read(&r, "f.txt"), "main\n");
        assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
        assert!(execute(&repo, Operation::Merge, OpAction::Skip, None).is_err());
    }

    /// feature: c1 (a.txt, clean), c2 (f.txt, conflicts), c3 (b.txt, clean); main changes f.txt.
    fn rebase_setup() -> TestRepo {
        let r = TestRepo::new();
        r.write("f.txt", "base\n");
        r.write("a.txt", "a\n");
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "feature"]);
        r.write("a.txt", "a2\n");
        r.commit_all("c1");
        r.write("f.txt", "feature\n");
        r.commit_all("c2");
        r.write("b.txt", "b\n");
        r.commit_all("c3");
        r.git(&["checkout", "-q", "main"]);
        r.write("f.txt", "main\n");
        r.commit_all("main change");
        r.git(&["checkout", "-q", "feature"]);
        r
    }

    #[test]
    fn rebase_second_step_conflict_resolve_and_continue() {
        let r = rebase_setup();
        assert!(!r.git_ok(&["rebase", "main"]));
        let repo = repo_for(&r);
        let snap = load_snapshot(&repo, None).unwrap();
        assert_eq!(snap.operation(), Some(Operation::Rebase));
        assert_eq!(
            snap.progress,
            Some(OpProgress {
                current: 2,
                total: 3
            })
        );
        assert!(snap.context.swapped);
        let b = banner(&snap.context, snap.progress).unwrap();
        assert_eq!(b.title, "REBASING 2/3");
        assert!(b.note.contains("swapped"));
        assert_eq!(snap.items.len(), 1);

        // resolve with the user's own commit ("theirs" while rebasing)
        conflict::take_side(&repo, Path::new("f.txt"), Side::Theirs, None).unwrap();
        let out = execute(&repo, Operation::Rebase, OpAction::Continue, None).unwrap();
        assert!(out.success(), "{} {}", out.stdout_str(), out.stderr_str());
        assert_eq!(op_of(&r), None);
        assert_eq!(read(&r, "f.txt"), "feature\n");
        assert!(r.path().join("b.txt").exists());
        assert_eq!(r.git(&["rev-list", "--count", "main..feature"]).trim(), "3");
    }

    #[test]
    fn rebase_abort_and_skip() {
        let r = rebase_setup();
        let before = r.git(&["rev-parse", "HEAD"]);
        assert!(!r.git_ok(&["rebase", "main"]));
        let repo = repo_for(&r);
        let out = execute(&repo, Operation::Rebase, OpAction::Abort, None).unwrap();
        assert!(out.success());
        assert_eq!(op_of(&r), None);
        assert_eq!(r.git(&["rev-parse", "HEAD"]), before);
        assert_eq!(r.git(&["branch", "--show-current"]).trim(), "feature");

        // skip: the conflicting commit c2 is dropped, c3 is replayed
        assert!(!r.git_ok(&["rebase", "main"]));
        let out = execute(&repo, Operation::Rebase, OpAction::Skip, None).unwrap();
        assert!(out.success(), "{}", out.stderr_str());
        assert_eq!(op_of(&r), None);
        assert_eq!(read(&r, "f.txt"), "main\n");
        assert!(r.path().join("b.txt").exists());
        assert_eq!(r.git(&["rev-list", "--count", "main..feature"]).trim(), "2");
    }

    #[test]
    fn rebase_continue_stops_at_next_conflict() {
        let r = TestRepo::new();
        r.write("f.txt", "base\n");
        r.write("g.txt", "base\n");
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "feature"]);
        r.write("f.txt", "feature f\n");
        r.commit_all("c1");
        r.write("g.txt", "feature g\n");
        r.commit_all("c2");
        r.git(&["checkout", "-q", "main"]);
        r.write("f.txt", "main f\n");
        r.write("g.txt", "main g\n");
        r.commit_all("main");
        r.git(&["checkout", "-q", "feature"]);
        assert!(!r.git_ok(&["rebase", "main"]));
        let repo = repo_for(&r);
        conflict::take_side(&repo, Path::new("f.txt"), Side::Ours, None).unwrap();
        let out = execute(&repo, Operation::Rebase, OpAction::Continue, None).unwrap();
        let snap = load_snapshot(&repo, None).unwrap();
        assert_eq!(snap.items.len(), 1);
        assert_eq!(snap.items[0].file.path, PathBuf::from("g.txt"));
        let o = classify_outcome(
            Operation::Rebase,
            OpAction::Continue,
            out.success(),
            snap.operation(),
            snap.items.len(),
            snap.progress,
        );
        assert!(
            matches!(o, OpOutcome::Stopped(ref m) if m.contains("2/2")),
            "{o:?}"
        );
    }

    #[test]
    fn cherry_pick_continue_abort_skip() {
        let r = conflicted_pair();
        let before = r.git(&["rev-parse", "HEAD"]);
        let repo = repo_for(&r);

        assert!(!r.git_ok(&["cherry-pick", "side"]));
        let snap = load_snapshot(&repo, None).unwrap();
        assert_eq!(
            banner(&snap.context, snap.progress).unwrap().title,
            "CHERRY-PICKING"
        );
        conflict::take_side(&repo, Path::new("f.txt"), Side::Theirs, None).unwrap();
        let out = execute(&repo, Operation::CherryPick, OpAction::Continue, None).unwrap();
        assert!(out.success(), "{}", out.stderr_str());
        assert_eq!(op_of(&r), None);
        assert_eq!(read(&r, "f.txt"), "side\n");
        assert_eq!(r.git(&["log", "-1", "--format=%s"]).trim(), "side");

        r.git(&["reset", "-q", "--hard", before.trim()]);
        assert!(!r.git_ok(&["cherry-pick", "side"]));
        let out = execute(&repo, Operation::CherryPick, OpAction::Abort, None).unwrap();
        assert!(out.success());
        assert_eq!(op_of(&r), None);
        assert_eq!(r.git(&["rev-parse", "HEAD"]), before);
        assert_eq!(read(&r, "f.txt"), "main\n");

        assert!(!r.git_ok(&["cherry-pick", "side"]));
        let out = execute(&repo, Operation::CherryPick, OpAction::Skip, None).unwrap();
        assert!(out.success(), "{}", out.stderr_str());
        assert_eq!(op_of(&r), None);
        assert_eq!(r.git(&["rev-parse", "HEAD"]), before);
    }

    #[test]
    fn revert_continue_abort_skip() {
        let r = TestRepo::new();
        r.write("f.txt", "one\n");
        r.commit_all("base");
        r.write("f.txt", "two\n");
        let target = r.commit_all("two");
        r.write("f.txt", "three\n");
        r.commit_all("three");
        let before = r.git(&["rev-parse", "HEAD"]);
        let repo = repo_for(&r);

        assert!(!r.git_ok(&["revert", "--no-edit", &target]));
        let snap = load_snapshot(&repo, None).unwrap();
        assert_eq!(
            banner(&snap.context, snap.progress).unwrap().title,
            "REVERTING"
        );
        assert_eq!(snap.items.len(), 1);
        conflict::take_side(&repo, Path::new("f.txt"), Side::Theirs, None).unwrap();
        let out = execute(&repo, Operation::Revert, OpAction::Continue, None).unwrap();
        assert!(out.success(), "{} {}", out.stdout_str(), out.stderr_str());
        assert_eq!(op_of(&r), None);
        assert!(r.git(&["log", "-1", "--format=%s"]).starts_with("Revert"));

        r.git(&["reset", "-q", "--hard", before.trim()]);
        assert!(!r.git_ok(&["revert", "--no-edit", &target]));
        assert!(execute(&repo, Operation::Revert, OpAction::Abort, None)
            .unwrap()
            .success());
        assert_eq!(op_of(&r), None);
        assert_eq!(r.git(&["rev-parse", "HEAD"]), before);

        assert!(!r.git_ok(&["revert", "--no-edit", &target]));
        let out = execute(&repo, Operation::Revert, OpAction::Skip, None).unwrap();
        assert!(out.success(), "{}", out.stderr_str());
        assert_eq!(op_of(&r), None);
        assert_eq!(r.git(&["rev-parse", "HEAD"]), before);
    }

    #[test]
    fn delete_modify_both_choices() {
        for keep in [true, false] {
            let r = TestRepo::new();
            r.write("f.txt", "base\n");
            r.write("other.txt", "x\n");
            r.commit_all("base");
            r.git(&["checkout", "-q", "-b", "side"]);
            r.write("f.txt", "modified\n");
            r.commit_all("modify");
            r.git(&["checkout", "-q", "main"]);
            r.git(&["rm", "-q", "f.txt"]);
            r.commit_all("delete");
            assert!(!r.git_ok(&["merge", "side"]));
            let repo = repo_for(&r);
            let snap = load_snapshot(&repo, None).unwrap();
            let it = &snap.items[0];
            assert_eq!(it.file.kind, ConflictKind::DeletedByUs);
            assert_eq!(it.special, Special::DeleteModify);
            let c = choices(&it.file, it.special);
            let choice = if keep { c[0].1 } else { c[1].1 };
            conflict::resolve_delete_modify(
                &repo,
                &it.file,
                if choice == Choice::Keep {
                    conflict::DeleteChoice::Keep
                } else {
                    conflict::DeleteChoice::Delete
                },
                None,
            )
            .unwrap();
            assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
            assert_eq!(r.path().join("f.txt").exists(), keep);
            if keep {
                assert_eq!(read(&r, "f.txt"), "modified\n");
            }
            assert!(execute(&repo, Operation::Merge, OpAction::Continue, None)
                .unwrap()
                .success());
        }
    }

    #[test]
    fn binary_conflict_info_and_take_side() {
        let r = TestRepo::new();
        std::fs::write(r.path().join("b.bin"), [0u8, 1, 2]).unwrap();
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "side"]);
        std::fs::write(r.path().join("b.bin"), [0u8, 9, 9, 9, 9]).unwrap();
        r.commit_all("side");
        r.git(&["checkout", "-q", "main"]);
        std::fs::write(r.path().join("b.bin"), [0u8, 7, 7]).unwrap();
        r.commit_all("main");
        assert!(!r.git_ok(&["merge", "side"]));
        let repo = repo_for(&r);
        let snap = load_snapshot(&repo, None).unwrap();
        assert_eq!(snap.items[0].special, Special::Binary);
        assert!(
            snap.items[0].info.contains("ours: 3 bytes"),
            "{}",
            snap.items[0].info
        );
        assert!(snap.items[0].info.contains("theirs: 5 bytes"));
        conflict::take_side(&repo, Path::new("b.bin"), Side::Theirs, None).unwrap();
        assert_eq!(
            std::fs::read(r.path().join("b.bin")).unwrap(),
            [0u8, 9, 9, 9, 9]
        );
        assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
    }

    #[test]
    fn rename_rename_conflict_is_resolved_by_name() {
        for ours in [true, false] {
            let r = TestRepo::new();
            r.write("orig.txt", "line one\nline two\nline three\nline four\n");
            r.commit_all("base");
            r.git(&["checkout", "-q", "-b", "side"]);
            r.git(&["mv", "orig.txt", "theirs-name.txt"]);
            r.commit_all("rename theirs");
            r.git(&["checkout", "-q", "main"]);
            r.git(&["mv", "orig.txt", "ours-name.txt"]);
            r.commit_all("rename ours");
            assert!(!r.git_ok(&["merge", "side"]));
            let repo = repo_for(&r);
            let snap = load_snapshot(&repo, None).unwrap();
            let rr = snap
                .items
                .iter()
                .find(|i| i.special == Special::RenameRename)
                .unwrap_or_else(|| panic!("no rename/rename in {:?}", snap.items));
            let ch = choices(&rr.file, rr.special);
            assert_eq!(ch.len(), 3);
            resolve_rename_rename(
                &repo,
                &rr.file,
                if ours {
                    Choice::OurName
                } else {
                    Choice::TheirName
                },
                None,
            )
            .unwrap();
            let left = load_snapshot(&repo, None).unwrap();
            assert!(left.items.is_empty(), "{:?}", left.items);
            assert!(!r.path().join("orig.txt").exists());
            assert_eq!(r.path().join("ours-name.txt").exists(), ours);
            assert_eq!(r.path().join("theirs-name.txt").exists(), !ours);
            assert!(execute(&repo, Operation::Merge, OpAction::Continue, None)
                .unwrap()
                .success());
        }
    }

    #[test]
    fn submodule_conflict_takes_one_gitlink() {
        let r = TestRepo::new();
        let oid = |c: char| c.to_string().repeat(40);
        let set = |c: char| {
            r.git(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},sub", oid(c)),
            ]);
        };
        r.write("x.txt", "x\n");
        set('1');
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "side"]);
        set('3');
        r.git(&["commit", "-q", "-m", "side"]);
        r.git(&["checkout", "-q", "main"]);
        set('2');
        r.git(&["commit", "-q", "-m", "main"]);
        assert!(!r.git_ok(&["merge", "side"]));
        let repo = repo_for(&r);
        let snap = load_snapshot(&repo, None).unwrap();
        let it = &snap.items[0];
        assert_eq!(it.special, Special::Submodule, "{:?}", it.file);
        take_submodule_side(&repo, &it.file, Side::Theirs, None).unwrap();
        assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
        assert!(r.git(&["ls-files", "-s", "sub"]).contains(&oid('3')));
    }

    #[test]
    fn mergetool_runs_a_configured_tool_without_terminal() {
        let r = conflicted_pair();
        r.git(&["config", "merge.tool", "fake"]);
        r.git(&[
            "config",
            "mergetool.fake.cmd",
            "printf 'tool result\\n' > \"$MERGED\"",
        ]);
        r.git(&["config", "mergetool.fake.trustExitCode", "true"]);
        r.git(&["config", "mergetool.keepBackup", "false"]);
        assert!(!r.git_ok(&["merge", "side"]));
        let repo = repo_for(&r);
        let out = repo
            .git()
            .run(
                &repo.command(configured_mergetool_command(r.path()).args),
                None,
            )
            .unwrap();
        assert_eq!(out.stdout_str().trim(), "fake");
        let choice = discover_mergetool(Some(out.stdout_str().trim()), which);
        let cmd = mergetool_command(&repo.root, &choice, Path::new("f.txt")).unwrap();
        let out = repo.git().run(&repo.command(cmd.args), None).unwrap();
        assert!(out.success(), "{} {}", out.stdout_str(), out.stderr_str());
        assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
        assert_eq!(read(&r, "f.txt"), "tool result\n");
    }

    #[test]
    fn signature_changes_when_the_index_changes() {
        let r = conflicted_pair();
        assert!(!r.git_ok(&["merge", "side"]));
        let g = r.path().join(".git");
        let s1 = fs_signature(&g);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let repo = repo_for(&r);
        conflict::take_side(&repo, Path::new("f.txt"), Side::Ours, None).unwrap();
        assert_ne!(s1, fs_signature(&g));
        assert_eq!(git_dir_fs(r.path()), Some(g));
    }

    // ---- conflict kinds: labels, explanations and resolutions on scratch repos ---------------

    /// `base_files` committed, then `side` (branch `side`) and `main` edits, then a merge that
    /// stops with conflicts. Returns the repository and its snapshot.
    fn merge_scenario(
        base_files: &[(&str, &str)],
        side: impl Fn(&TestRepo),
        main: impl Fn(&TestRepo),
    ) -> (TestRepo, ConflictRepo, Snapshot) {
        let r = TestRepo::new();
        for (n, c) in base_files {
            r.write(n, c);
        }
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "side"]);
        side(&r);
        r.commit_all("side change");
        r.git(&["checkout", "-q", "main"]);
        main(&r);
        r.commit_all("main change");
        assert!(!r.git_ok(&["merge", "side"]));
        let repo = repo_for(&r);
        let snap = load_snapshot(&repo, None).unwrap();
        (r, repo, snap)
    }

    const BODY: &str = "line one\nline two\nline three\nline four\nline five\n";

    fn row<'a>(snap: &'a Snapshot, path: &str) -> &'a ConflictItem {
        snap.items
            .iter()
            .find(|i| i.file.path == Path::new(path))
            .unwrap_or_else(|| panic!("no row {path} in {:?}", snap.items))
    }

    fn text_of(snap: &Snapshot, path: &str) -> (String, String, Vec<String>) {
        let it = row(snap, path);
        (
            file_label(&it.file),
            explanation(&it.file, it.special, &snap.context),
            choices(&it.file, it.special)
                .into_iter()
                .map(|c| c.0)
                .collect(),
        )
    }

    #[test]
    fn ready_and_empty_texts_do_not_claim_resolved_conflicts_that_never_existed() {
        assert!(ready_text(Operation::Am, 0).contains("did not apply cleanly"));
        assert!(ready_text(Operation::Am, 2).starts_with("All conflicts are resolved"));
        assert!(ready_text(Operation::Rebase, 0).contains("Skip"));
        assert!(ready_text(Operation::Merge, 1).contains("Commit the merge"));
        assert!(empty_text(Some(Operation::Am), 0).contains("did not apply"));
        assert_eq!(
            empty_text(Some(Operation::Rebase), 3),
            "No conflicted files left."
        );
        assert_eq!(empty_text(None, 0), "No conflicted files.");
    }

    #[test]
    fn parses_rename_pairs() {
        let raw = b"R100\0old name\0new name\0R090\0a\0b\0";
        assert_eq!(
            conflict::parse_rename_pairs(raw),
            vec![
                (PathBuf::from("old name"), PathBuf::from("new name")),
                (PathBuf::from("a"), PathBuf::from("b"))
            ]
        );
        assert!(conflict::parse_rename_pairs(b"").is_empty());
        // non-rename records carry one path and are skipped without desynchronising
        assert_eq!(conflict::parse_rename_pairs(b"M\0x\0R100\0a\0b\0").len(), 1);
    }

    #[test]
    fn every_kind_has_its_own_label() {
        let mut all = std::collections::HashSet::new();
        let mut add = |f: &ConflictedFile| assert!(all.insert(file_label(f)), "{}", file_label(f));
        for k in [
            ConflictKind::BothModified,
            ConflictKind::BothAdded,
            ConflictKind::DeletedByUs,
            ConflictKind::DeletedByThem,
            ConflictKind::AddedByUs,
            ConflictKind::AddedByThem,
            ConflictKind::BothDeleted,
            ConflictKind::RenameRename,
        ] {
            add(&file(k));
        }
        let mut f = file(ConflictKind::DeletedByThem);
        f.renamed_by_us = Some("old.txt".into());
        add(&f);
        let mut f = file(ConflictKind::DeletedByUs);
        f.renamed_by_them = Some("old.txt".into());
        add(&f);
        let mut f = file(ConflictKind::BothAdded);
        f.renamed_by_us = Some("x".into());
        add(&f);
        f.renamed_by_them = Some("y".into());
        add(&f);
        f.renamed_by_us = None;
        add(&f);
    }

    #[test]
    fn rename_by_us_deleted_by_them() {
        let (r, repo, snap) = merge_scenario(
            &[("a.txt", BODY)],
            |r| {
                r.git(&["rm", "-q", "a.txt"]);
            },
            |r| {
                r.git(&["mv", "a.txt", "b.txt"]);
            },
        );
        assert_eq!(snap.items.len(), 1);
        let (label, expl, ch) = text_of(&snap, "b.txt");
        assert_eq!(label, "renamed by us, deleted by them");
        assert!(expl.contains("We renamed 'a.txt' to 'b.txt'"), "{expl}");
        assert!(expl.contains("they deleted 'a.txt'"), "{expl}");
        assert_eq!(ch, ["Keep renamed file (ours)", "Accept deletion"]);
        // keep
        let it = row(&snap, "b.txt").clone();
        conflict::resolve_delete_modify(&repo, &it.file, conflict::DeleteChoice::Keep, None)
            .unwrap();
        assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
        assert_eq!(read(&r, "b.txt"), BODY);
        assert!(!r.path().join("a.txt").exists());
        assert!(execute(&repo, Operation::Merge, OpAction::Continue, None)
            .unwrap()
            .success());
    }

    #[test]
    fn rename_by_us_deleted_by_them_accept_deletion() {
        let (r, repo, snap) = merge_scenario(
            &[("a.txt", BODY)],
            |r| {
                r.git(&["rm", "-q", "a.txt"]);
            },
            |r| {
                r.git(&["mv", "a.txt", "b.txt"]);
            },
        );
        let it = row(&snap, "b.txt").clone();
        conflict::resolve_delete_modify(&repo, &it.file, conflict::DeleteChoice::Delete, None)
            .unwrap();
        assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
        assert!(!r.path().join("b.txt").exists() && !r.path().join("a.txt").exists());
        assert!(execute(&repo, Operation::Merge, OpAction::Continue, None)
            .unwrap()
            .success());
    }

    #[test]
    fn deleted_by_us_renamed_by_them() {
        let (r, repo, snap) = merge_scenario(
            &[("a.txt", BODY)],
            |r| {
                r.git(&["mv", "a.txt", "b.txt"]);
            },
            |r| {
                r.git(&["rm", "-q", "a.txt"]);
            },
        );
        let (label, expl, ch) = text_of(&snap, "b.txt");
        assert_eq!(label, "deleted by us, renamed by them");
        assert!(expl.contains("We deleted 'a.txt'"), "{expl}");
        assert!(expl.contains("they renamed it to 'b.txt'"), "{expl}");
        assert_eq!(ch, ["Keep renamed file (theirs)", "Accept deletion"]);
        let it = row(&snap, "b.txt").clone();
        conflict::resolve_delete_modify(&repo, &it.file, conflict::DeleteChoice::Keep, None)
            .unwrap();
        assert_eq!(read(&r, "b.txt"), BODY);
        assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
    }

    #[test]
    fn delete_modify_both_directions_read_differently_from_renames() {
        let (_r, _repo, snap) = merge_scenario(
            &[("a.txt", BODY), ("b.txt", BODY)],
            |r| {
                r.write("a.txt", &format!("{BODY}theirs\n"));
                r.git(&["rm", "-q", "b.txt"]);
            },
            |r| {
                r.git(&["rm", "-q", "a.txt"]);
                r.write("b.txt", &format!("{BODY}ours\n"));
            },
        );
        let (l, e, c) = text_of(&snap, "a.txt");
        assert_eq!(l, "deleted by us, modified by them");
        assert!(
            e.starts_with("We deleted 'a.txt'") && e.contains("they modified it"),
            "{e}"
        );
        assert_eq!(c[0], "Keep modified file (theirs)");
        let (l, e, c) = text_of(&snap, "b.txt");
        assert_eq!(l, "modified by us, deleted by them");
        assert!(
            e.starts_with("We modified 'b.txt'") && e.contains("they deleted it"),
            "{e}"
        );
        assert_eq!(c[0], "Keep modified file (ours)");
    }

    #[test]
    fn rename_rename_different_names_one_row_three_choices() {
        let (r, repo, snap) = merge_scenario(
            &[("orig.txt", BODY)],
            |r| {
                r.git(&["mv", "orig.txt", "theirs-name.txt"]);
            },
            |r| {
                r.git(&["mv", "orig.txt", "ours-name.txt"]);
            },
        );
        // the two destinations are folded into the base row
        assert_eq!(snap.items.len(), 1, "{:?}", snap.items);
        let (l, e, c) = text_of(&snap, "orig.txt");
        assert_eq!(l, "renamed by both, different names");
        assert!(
            e.contains("We renamed 'orig.txt' to 'ours-name.txt'"),
            "{e}"
        );
        assert!(e.contains("they renamed it to 'theirs-name.txt'"), "{e}");
        assert_eq!(c.len(), 3);
        assert_eq!(c[2], "Keep both names");
        let it = row(&snap, "orig.txt").clone();
        resolve_rename_rename(&repo, &it.file, Choice::BothNames, None).unwrap();
        assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
        assert!(r.path().join("ours-name.txt").exists());
        assert!(r.path().join("theirs-name.txt").exists());
        assert!(!r.path().join("orig.txt").exists());
        assert!(execute(&repo, Operation::Merge, OpAction::Continue, None)
            .unwrap()
            .success());
    }

    #[test]
    fn renamed_by_both_to_the_same_name() {
        let (r, repo, snap) = merge_scenario(
            &[
                ("a.txt", BODY),
                ("b.txt", "other\nfile\ncontent\nhere\nnow\n"),
            ],
            |r| {
                r.git(&["mv", "b.txt", "z.txt"]);
            },
            |r| {
                r.git(&["mv", "a.txt", "z.txt"]);
            },
        );
        let it = row(&snap, "z.txt");
        assert_eq!(it.file.kind, ConflictKind::BothAdded);
        let (l, e, _) = text_of(&snap, "z.txt");
        assert_eq!(l, "renamed by both to the same name");
        assert!(e.contains("'a.txt'") && e.contains("'b.txt'"), "{e}");
        // whole-file choice works
        conflict::take_side(&repo, Path::new("z.txt"), Side::Theirs, None).unwrap();
        assert_eq!(read(&r, "z.txt"), "other\nfile\ncontent\nhere\nnow\n");
        assert!(load_snapshot(&repo, None).unwrap().items.is_empty());
    }

    #[test]
    fn renamed_by_us_added_by_them() {
        let (_r, _repo, snap) = merge_scenario(
            &[("a.txt", BODY)],
            |r| r.write("b.txt", "they added this\n"),
            |r| {
                r.git(&["mv", "a.txt", "b.txt"]);
            },
        );
        let (l, e, _) = text_of(&snap, "b.txt");
        assert_eq!(l, "renamed by us, added by them");
        assert!(e.contains("We renamed 'a.txt' to 'b.txt'"), "{e}");
        assert!(e.contains("they added another file"), "{e}");
    }

    #[test]
    fn modified_by_both_and_renamed_by_us() {
        let (_r, _repo, snap) = merge_scenario(
            &[("a.txt", BODY)],
            |r| r.write("a.txt", &BODY.replace("three", "THEIRS")),
            |r| {
                r.git(&["mv", "a.txt", "b.txt"]);
                r.write("b.txt", &BODY.replace("three", "OURS"));
            },
        );
        let (l, e, c) = text_of(&snap, "b.txt");
        assert_eq!(l, "modified by both, renamed by us");
        assert!(e.contains("We renamed 'a.txt' to 'b.txt'"), "{e}");
        assert!(c.is_empty());
        assert_eq!(row(&snap, "b.txt").special, Special::Text);
    }

    #[test]
    fn plain_content_conflict_has_no_rename_noise() {
        let r = conflicted_pair();
        assert!(!r.git_ok(&["merge", "side"]));
        let snap = load_snapshot(&repo_for(&r), None).unwrap();
        let (l, e, _) = text_of(&snap, "f.txt");
        assert_eq!(l, "both modified");
        assert_eq!(e, "");
    }

    #[test]
    fn cherry_pick_rename_delete_is_detected() {
        let r = TestRepo::new();
        r.write("a.txt", BODY);
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "side"]);
        r.git(&["rm", "-q", "a.txt"]);
        let pick = r.commit_all("delete");
        r.git(&["checkout", "-q", "main"]);
        r.git(&["mv", "a.txt", "b.txt"]);
        r.commit_all("rename");
        assert!(!r.git_ok(&["cherry-pick", &pick]));
        let snap = load_snapshot(&repo_for(&r), None).unwrap();
        assert_eq!(snap.operation(), Some(Operation::CherryPick));
        let (l, _, _) = text_of(&snap, "b.txt");
        assert_eq!(l, "renamed by us, deleted by them");
    }

    #[test]
    fn rebase_rename_delete_is_detected() {
        // rebasing 'feature' (deletes a.txt) onto main (renamed a.txt): during a rebase the
        // renaming side is "ours" (the upstream) and the replayed commit is "theirs".
        let r = TestRepo::new();
        r.write("a.txt", BODY);
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "feature"]);
        r.git(&["rm", "-q", "a.txt"]);
        r.commit_all("delete");
        r.git(&["checkout", "-q", "main"]);
        r.git(&["mv", "a.txt", "b.txt"]);
        r.commit_all("rename");
        r.git(&["checkout", "-q", "feature"]);
        assert!(!r.git_ok(&["rebase", "main"]));
        let snap = load_snapshot(&repo_for(&r), None).unwrap();
        assert_eq!(snap.operation(), Some(Operation::Rebase));
        let (l, _, _) = text_of(&snap, "b.txt");
        assert_eq!(l, "renamed by us, deleted by them");
    }
}
