//! Pure building blocks of the Commit dialog (UI: `features/git_commit.rs`).
//!
//! The dialog commits *exactly* the checked set of files. Instead of `git commit --only`
//! (which cannot express "unstage this, stage that" and is refused during a merge) the index
//! is brought into the wanted state with explicit staging commands, then a plain
//! `git commit` runs:
//!
//! ```ignore
//! let plan = build_plan(&status.entries, &checked, &PlanOptions { has_head, merging, amend })?;
//! let mut steps = plan.commands(root);               // reset / rm --cached / add
//! steps.push(commit_command(root, &opts)?);          // message via stdin (`-F -`)
//! ```
//!
//! Path lists travel on stdin (`--pathspec-from-file=- --pathspec-file-nul`) together with
//! `--literal-pathspecs`, so names with spaces, newlines, a leading dash or glob characters
//! are handled byte-exactly and the argument list never gets too long.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use super::config::{self, ConfigSet};
use super::filelist::FileItem;
use super::parse_status::{self, ParsedStatus, StatusOptions};
use super::parse_status::{ChangeKind, EntryKind, StatusEntry};
use super::status::FileStatus;
use super::GitCommand;
use super::GitService;
use crate::tasks::TaskContext;

/// A command that reads its paths (NUL separated) from stdin. `args` are the sub-command and
/// its options, e.g. `["add"]` or `["rm", "--cached", "-q"]`.
pub fn path_list_command(root: &Path, args: &[&str], paths: &[PathBuf]) -> GitCommand {
    let mut a: Vec<OsString> = vec!["--literal-pathspecs".into()];
    a.extend(args.iter().map(OsString::from));
    a.push("--pathspec-from-file=-".into());
    a.push("--pathspec-file-nul".into());
    let mut stdin = Vec::new();
    for p in paths {
        stdin.extend_from_slice(p.as_os_str().as_bytes());
        stdin.push(0);
    }
    GitCommand::new(a).cwd(root).stdin(stdin)
}

fn sorted_unique(v: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    v.into_iter().collect::<BTreeSet<_>>().into_iter().collect()
}

// ------------------------------------------------------------------ plan ---

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanOptions {
    /// HEAD exists (false on an unborn branch: unstaging then means `rm --cached`).
    pub has_head: bool,
    /// A merge is in progress: everything tracked is committed, nothing may be unstaged.
    pub merging: bool,
    /// Amending: committing without any checked file is fine (message-only change).
    pub amend: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// Unresolved conflicts (paths); git refuses to commit.
    Conflicts(Vec<PathBuf>),
    NothingToCommit,
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::Conflicts(p) => {
                let list: Vec<String> = p
                    .iter()
                    .take(5)
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let more = if p.len() > 5 {
                    format!(" and {} more", p.len() - 5)
                } else {
                    String::new()
                };
                write!(
                    f,
                    "Cannot commit: {} file(s) still have merge conflicts ({}{more}). Resolve and stage them first.",
                    p.len(),
                    list.join(", ")
                )
            }
            PlanError::NothingToCommit => {
                f.write_str("Nothing to commit: no changed file is selected.")
            }
        }
    }
}

/// Index operations that make the index equal to "HEAD + the checked changes".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagingPlan {
    /// `git reset -- paths`: unchecked staged files go back to HEAD (worktree untouched).
    pub reset: Vec<PathBuf>,
    /// `git rm --cached`: unstage on an unborn branch, and stage deletions of checked files.
    pub rm_cached: Vec<PathBuf>,
    /// `git add`: checked files with unstaged changes and checked untracked files.
    pub add: Vec<PathBuf>,
    /// Number of checked files (changes that will be part of the commit).
    pub selected: usize,
}

impl StagingPlan {
    pub fn is_empty(&self) -> bool {
        self.reset.is_empty() && self.rm_cached.is_empty() && self.add.is_empty()
    }

    /// The commands, in a safe order (unstage first, then stage).
    pub fn commands(&self, root: &Path) -> Vec<GitCommand> {
        let mut v = Vec::new();
        if !self.reset.is_empty() {
            v.push(path_list_command(root, &["reset", "-q"], &self.reset));
        }
        if !self.rm_cached.is_empty() {
            v.push(path_list_command(
                root,
                &["rm", "--cached", "-r", "-q", "-f", "--ignore-unmatch"],
                &self.rm_cached,
            ));
        }
        if !self.add.is_empty() {
            v.push(path_list_command(root, &["add"], &self.add));
        }
        v
    }
}

/// Conflicted paths among the status entries.
pub fn conflicted_paths(entries: &[StatusEntry]) -> Vec<PathBuf> {
    entries
        .iter()
        .filter(|e| e.kind == EntryKind::Unmerged)
        .map(|e| e.path.clone())
        .collect()
}

/// Build the staging plan for the checked paths (repo-relative, as in the file list).
pub fn build_plan(
    entries: &[StatusEntry],
    checked: &[PathBuf],
    opts: &PlanOptions,
) -> Result<StagingPlan, PlanError> {
    let conflicts = conflicted_paths(entries);
    if !conflicts.is_empty() {
        return Err(PlanError::Conflicts(conflicts));
    }
    let checked: HashSet<&Path> = checked.iter().map(PathBuf::as_path).collect();
    let (mut reset, mut rm_cached, mut add) = (vec![], vec![], vec![]);
    let mut selected = 0;
    for e in entries {
        let is_checked = match e.kind {
            EntryKind::Ignored | EntryKind::Unmerged => continue,
            // everything tracked goes into a merge commit
            EntryKind::Changed if opts.merging => true,
            _ => checked.contains(e.path.as_path()),
        };
        if e.kind == EntryKind::Untracked {
            if is_checked {
                selected += 1;
                add.push(e.clean_path().to_path_buf());
            }
            continue;
        }
        if is_checked {
            selected += 1;
            if e.is_unstaged() {
                if e.worktree == ChangeKind::Deleted {
                    rm_cached.push(e.path.clone());
                } else {
                    add.push(e.path.clone());
                }
            }
        } else if e.is_staged() && !opts.merging {
            let target = if opts.has_head {
                &mut reset
            } else {
                &mut rm_cached
            };
            target.push(e.path.clone());
            // a staged rename touches both names
            if let Some(o) = &e.orig_path {
                target.push(o.clone());
            }
        }
    }
    if selected == 0 && !opts.amend && !opts.merging {
        return Err(PlanError::NothingToCommit);
    }
    Ok(StagingPlan {
        reset: sorted_unique(reset),
        rm_cached: sorted_unique(rm_cached),
        add: sorted_unique(add),
        selected,
    })
}

// ------------------------------------------------------------- file list ---

/// Convert action targets (absolute or relative to `root`) to repo-relative paths; targets
/// outside the repository are dropped. The repository root itself maps to `""`.
pub fn relativize(root: &Path, targets: &[PathBuf]) -> Vec<PathBuf> {
    let canon_root = root.canonicalize().ok();
    targets
        .iter()
        .filter_map(|t| {
            if let Ok(r) = t.strip_prefix(root) {
                return Some(r.to_path_buf());
            }
            let c = t.canonicalize().ok()?;
            c.strip_prefix(canon_root.as_deref().unwrap_or(root))
                .ok()
                .map(Path::to_path_buf)
        })
        .collect()
}

fn under(path: &Path, target: &Path) -> bool {
    path.starts_with(target)
}

/// Items of the commit file list.
///
/// * untracked files only when `show_untracked`;
/// * default checked state: tracked changes yes, untracked no;
/// * `preselect` (repo-relative selected paths): when any entry matches, only matching
///   entries start checked;
/// * `previous` (checked state by path from an earlier list) wins over the defaults, so
///   toggling "show unversioned files" or reloading keeps the user's choices.
pub fn commit_items(
    entries: &[StatusEntry],
    show_untracked: bool,
    preselect: &[PathBuf],
    previous: Option<&HashMap<PathBuf, bool>>,
) -> Vec<FileItem> {
    let visible: Vec<&StatusEntry> = entries
        .iter()
        .filter(|e| e.kind != EntryKind::Ignored)
        .filter(|e| show_untracked || e.kind != EntryKind::Untracked)
        .collect();
    let matches = |e: &StatusEntry| preselect.iter().any(|t| under(&e.path, t));
    let use_preselect = visible.iter().any(|e| matches(e));
    visible
        .into_iter()
        .map(|e| {
            let status = e.file_status();
            let default = if use_preselect {
                matches(e)
            } else {
                status != FileStatus::Untracked
            };
            FileItem {
                path: e.path.clone(),
                orig_path: e.orig_path.clone(),
                status,
                staged: e.is_staged(),
                unstaged: e.is_unstaged(),
                checked: previous
                    .and_then(|m| m.get(&e.path).copied())
                    .unwrap_or(default),
            }
        })
        .collect()
}

// --------------------------------------------------------------- commit ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitOptions {
    pub message: String,
    pub amend: bool,
    pub signoff: bool,
    /// Author override: both name and email, or neither.
    pub author_name: String,
    pub author_email: String,
    /// Free-form author date (anything `git commit --date` accepts); empty = now.
    pub author_date: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    EmptyMessage,
    AuthorIncomplete,
    BadAuthor(String),
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommitError::EmptyMessage => f.write_str("Please enter a commit message."),
            CommitError::AuthorIncomplete => {
                f.write_str("Author override needs both a name and an email (or leave both empty).")
            }
            CommitError::BadAuthor(s) => write!(f, "Invalid author {s}"),
        }
    }
}

/// `git commit -F - ...` in `root`; the message goes through stdin.
pub fn commit_command(root: &Path, o: &CommitOptions) -> Result<GitCommand, CommitError> {
    let message = o.message.trim_end().to_string();
    if message.trim().is_empty() {
        return Err(CommitError::EmptyMessage);
    }
    let mut args: Vec<String> = vec!["commit".into(), "-F".into(), "-".into()];
    args.push("--cleanup=whitespace".into());
    if o.amend {
        args.push("--amend".into());
    }
    if o.signoff {
        args.push("--signoff".into());
    }
    let (name, email) = (o.author_name.trim(), o.author_email.trim());
    match (name.is_empty(), email.is_empty()) {
        (true, true) => {}
        (false, false) => {
            let bad = |s: &str| s.contains(['<', '>', '\n', '\r']);
            if bad(name) || bad(email) || email.contains(char::is_whitespace) {
                return Err(CommitError::BadAuthor(format!("{name} <{email}>")));
            }
            args.push(format!("--author={name} <{email}>"));
        }
        _ => return Err(CommitError::AuthorIncomplete),
    }
    let date = o.author_date.trim();
    if !date.is_empty() {
        args.push(format!("--date={date}"));
    }
    Ok(GitCommand::new(args)
        .cwd(root)
        .stdin(format!("{message}\n").into_bytes()))
}

/// `git log -1 --format=%B` for the amend prefill.
pub fn head_message_command(root: &Path) -> GitCommand {
    GitCommand::new(["log", "-1", "--format=%B"]).cwd(root)
}

/// Raw `MERGE_MSG` stripped of comment lines and surrounding blank lines.
pub fn clean_merge_msg(raw: &str) -> String {
    let kept: Vec<&str> = raw.lines().filter(|l| !l.starts_with('#')).collect();
    kept.join("\n").trim().to_string()
}

/// Message prefilled during a merge, `None` when `MERGE_MSG` is absent or empty.
pub fn read_merge_msg(git_dir: &Path) -> Option<String> {
    let raw = std::fs::read(git_dir.join("MERGE_MSG")).ok()?;
    let m = clean_merge_msg(&String::from_utf8_lossy(&raw));
    (!m.is_empty()).then_some(m)
}

/// True while `MERGE_HEAD` exists.
pub fn merge_in_progress(git_dir: &Path) -> bool {
    git_dir.join("MERGE_HEAD").exists()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintLevel {
    Ok,
    /// Longer than 50 characters.
    Long,
    /// Longer than 72 characters (too long for most tools).
    TooLong,
}

/// Length of the subject (first line) in characters and how it compares to 50/72.
pub fn subject_hint(message: &str) -> (usize, HintLevel) {
    let n = message.lines().next().unwrap_or("").chars().count();
    let level = match n {
        0..=50 => HintLevel::Ok,
        51..=72 => HintLevel::Long,
        _ => HintLevel::TooLong,
    };
    (n, level)
}

// --------------------------------------------------------------- identity ---

/// Which of `user.name` / `user.email` are unset in the effective configuration.
pub fn identity_missing(cfg: &ConfigSet) -> (bool, bool) {
    let unset = |k| cfg.get(k).is_none_or(|v| v.trim().is_empty());
    (unset("user.name"), unset("user.email"))
}

// ------------------------------------------------------------- git readers ---

/// `git status` of `root` (all untracked files listed), parsed.
pub fn read_status(
    svc: &GitService,
    root: &Path,
    ctx: Option<&TaskContext>,
) -> Result<ParsedStatus, String> {
    let cmd = parse_status::status_command(root, &StatusOptions::default());
    let out = svc.run_checked(&cmd, ctx).map_err(|e| e.to_string())?;
    parse_status::parse(&out.stdout).map_err(|e| e.to_string())
}

/// Whether `user.name` / `user.email` are missing (see [`identity_missing`]).
pub fn read_identity_missing(
    svc: &GitService,
    root: &Path,
    ctx: Option<&TaskContext>,
) -> Result<(bool, bool), String> {
    let out = svc
        .run_checked(&config::list_command(root, None), ctx)
        .map_err(|e| e.to_string())?;
    Ok(identity_missing(&config::parse_list_z(&out.stdout)))
}

/// Full message of HEAD (for amending), trailing blank lines removed.
pub fn read_head_message(
    svc: &GitService,
    root: &Path,
    ctx: Option<&TaskContext>,
) -> Result<String, String> {
    let out = svc
        .run_checked(&head_message_command(root), ctx)
        .map_err(|e| e.to_string())?;
    Ok(out.stdout_str().trim_end().to_string())
}

// -------------------------------------------------------------- gitignore ---

/// `.gitignore` line that ignores exactly `rel` (anchored to the repository root).
pub fn ignore_pattern(rel: &Path) -> String {
    let s = rel.to_string_lossy();
    let mut out = String::from("/");
    let chars: Vec<char> = s.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        match c {
            '*' | '?' | '[' | ']' | '\\' => {
                out.push('\\');
                out.push(*c);
            }
            ' ' if i + 1 == chars.len() => out.push_str("\\ "),
            _ => out.push(*c),
        }
    }
    out
}

/// Append `rel` to `<root>/.gitignore` (created if needed). Returns `false` when an
/// identical line is already there.
pub fn append_gitignore(root: &Path, rel: &Path) -> io::Result<bool> {
    let file = root.join(".gitignore");
    let line = ignore_pattern(rel);
    let existing = match std::fs::read(&file) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    if existing
        .split(|&b| b == b'\n')
        .any(|l| l.strip_suffix(b"\r").unwrap_or(l) == line.as_bytes())
    {
        return Ok(false);
    }
    let mut data = existing;
    if !data.is_empty() && data.last() != Some(&b'\n') {
        data.push(b'\n');
    }
    data.extend_from_slice(line.as_bytes());
    data.push(b'\n');
    std::fs::write(&file, data)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::parse_status::{self, StatusOptions};
    use crate::git::testutil::{hermetic_env, TestRepo};
    use crate::git::GitService;

    fn run(repo: &TestRepo, cmds: &[GitCommand]) {
        let svc = GitService::new();
        for c in cmds {
            let mut c = c.clone();
            for (k, v) in hermetic_env(&repo.home()) {
                c = c.env(k, v);
            }
            svc.run_checked(&c, None).unwrap_or_else(|e| panic!("{e}"));
        }
    }

    fn status(repo: &TestRepo) -> parse_status::ParsedStatus {
        let c = parse_status::status_command(repo.path(), &StatusOptions::default());
        let out = GitService::new().run_checked(&c, None).unwrap();
        parse_status::parse(&out.stdout).unwrap()
    }

    fn entry(kind: EntryKind, x: ChangeKind, y: ChangeKind, path: &str) -> StatusEntry {
        StatusEntry {
            kind,
            index: x,
            worktree: y,
            path: path.into(),
            orig_path: None,
            score: None,
            submodule: None,
            conflict: None,
        }
    }

    use ChangeKind::{Added, Deleted, Modified, Renamed, Unmodified as Un};

    fn p<S: AsRef<str>>(s: S) -> PathBuf {
        PathBuf::from(s.as_ref())
    }

    const OPTS: PlanOptions = PlanOptions {
        has_head: true,
        merging: false,
        amend: false,
    };

    #[test]
    fn plan_classifies_entries() {
        let entries = vec![
            entry(EntryKind::Changed, Un, Modified, "mod.txt"),
            entry(EntryKind::Changed, Un, Deleted, "del.txt"),
            entry(EntryKind::Changed, Added, Un, "staged-new.txt"),
            entry(EntryKind::Changed, Modified, Un, "staged-mod.txt"),
            entry(EntryKind::Changed, Modified, Modified, "both.txt"),
            entry(EntryKind::Untracked, Un, Un, "new.txt"),
            entry(EntryKind::Untracked, Un, Un, "other-new.txt"),
        ];
        let checked = vec![
            p("mod.txt"),
            p("del.txt"),
            p("new.txt"),
            p("staged-mod.txt"),
        ];
        let plan = build_plan(&entries, &checked, &OPTS).unwrap();
        assert_eq!(plan.add, vec![p("mod.txt"), p("new.txt")]);
        assert_eq!(plan.rm_cached, vec![p("del.txt")]);
        // unchecked staged files are unstaged; checked staged-only needs nothing
        assert_eq!(plan.reset, vec![p("both.txt"), p("staged-new.txt")]);
        assert_eq!(plan.selected, 4);
    }

    #[test]
    fn plan_rename_unstages_both_names() {
        let mut r = entry(EntryKind::Changed, Renamed, Un, "new name.txt");
        r.orig_path = Some(p("old.txt"));
        let other = entry(EntryKind::Changed, Un, Modified, "x.txt");
        let plan = build_plan(&[r.clone(), other.clone()], &[p("x.txt")], &OPTS).unwrap();
        assert_eq!(plan.reset, vec![p("new name.txt"), p("old.txt")]);
        // checked rename: nothing to do for it
        let plan = build_plan(&[r, other], &[p("new name.txt")], &OPTS).unwrap();
        assert!(plan.reset.is_empty() && plan.add.is_empty());
        assert_eq!(plan.selected, 1);
    }

    #[test]
    fn plan_errors() {
        let entries = vec![entry(EntryKind::Changed, Un, Modified, "a")];
        assert_eq!(
            build_plan(&entries, &[], &OPTS),
            Err(PlanError::NothingToCommit)
        );
        // amend and merge may commit without a selection
        let amend = PlanOptions {
            amend: true,
            ..OPTS
        };
        assert!(build_plan(&entries, &[], &amend).is_ok());
        let conflicted = vec![
            entry(EntryKind::Unmerged, Modified, Modified, "c.txt"),
            entry(EntryKind::Changed, Un, Modified, "a"),
        ];
        assert_eq!(
            build_plan(&conflicted, &[p("a")], &OPTS),
            Err(PlanError::Conflicts(vec![p("c.txt")]))
        );
        assert!(PlanError::Conflicts(vec![p("c.txt")])
            .to_string()
            .contains("c.txt"));
    }

    #[test]
    fn plan_unborn_branch_uses_rm_cached() {
        let entries = vec![
            entry(EntryKind::Changed, Added, Un, "a"),
            entry(EntryKind::Changed, Added, Un, "b"),
        ];
        let o = PlanOptions {
            has_head: false,
            ..OPTS
        };
        let plan = build_plan(&entries, &[p("a")], &o).unwrap();
        assert_eq!(plan.rm_cached, vec![p("b")]);
        assert!(plan.reset.is_empty());
    }

    #[test]
    fn plan_merge_commits_all_tracked_and_never_unstages() {
        let entries = vec![
            entry(EntryKind::Changed, Modified, Un, "a"),
            entry(EntryKind::Changed, Un, Modified, "b"),
            entry(EntryKind::Untracked, Un, Un, "u"),
        ];
        let o = PlanOptions {
            merging: true,
            ..OPTS
        };
        let plan = build_plan(&entries, &[], &o).unwrap();
        assert_eq!(plan.add, vec![p("b")]);
        assert!(plan.reset.is_empty());
    }

    #[test]
    fn commands_carry_paths_on_stdin() {
        let plan = StagingPlan {
            add: vec![p("-dash"), p("sp ace"), p("nl\nname"), p("*.rs")],
            reset: vec![p("r")],
            ..Default::default()
        };
        let cmds = plan.commands(Path::new("/repo"));
        assert_eq!(cmds.len(), 2);
        assert_eq!(
            cmds[0].display_args(),
            "--literal-pathspecs reset -q --pathspec-from-file=- --pathspec-file-nul"
        );
        assert_eq!(cmds[0].stdin.as_deref(), Some(&b"r\0"[..]));
        assert_eq!(
            cmds[1].stdin.as_deref(),
            Some(&b"-dash\0sp ace\0nl\nname\0*.rs\0"[..])
        );
        assert_eq!(cmds[1].cwd.as_deref(), Some(Path::new("/repo")));
    }

    #[test]
    fn commit_command_options() {
        let base = CommitOptions {
            message: "Subject\n\nBody\n\n".into(),
            ..Default::default()
        };
        let c = commit_command(Path::new("/r"), &base).unwrap();
        assert_eq!(c.display_args(), "commit -F - --cleanup=whitespace");
        assert_eq!(c.stdin.as_deref(), Some(&b"Subject\n\nBody\n"[..]));
        let full = CommitOptions {
            amend: true,
            signoff: true,
            author_name: " Jane Doe ".into(),
            author_email: "jane@example.com".into(),
            author_date: "2020-01-02T03:04:05".into(),
            ..base.clone()
        };
        let c = commit_command(Path::new("/r"), &full).unwrap();
        let d = c.display_args();
        assert!(d.contains("--amend") && d.contains("--signoff"));
        assert!(d.contains("--author=Jane Doe <jane@example.com>"));
        assert!(d.contains("--date=2020-01-02T03:04:05"));
        let none = CommitOptions {
            message: " \n".into(),
            ..Default::default()
        };
        assert_eq!(
            commit_command(Path::new("/r"), &none).unwrap_err(),
            CommitError::EmptyMessage
        );
        let half = CommitOptions {
            author_name: "x".into(),
            ..base.clone()
        };
        assert_eq!(
            commit_command(Path::new("/r"), &half).unwrap_err(),
            CommitError::AuthorIncomplete
        );
        let bad = CommitOptions {
            author_name: "x".into(),
            author_email: "a<b>".into(),
            ..base
        };
        assert!(matches!(
            commit_command(Path::new("/r"), &bad),
            Err(CommitError::BadAuthor(_))
        ));
    }

    #[test]
    fn subject_hint_levels() {
        assert_eq!(subject_hint(""), (0, HintLevel::Ok));
        assert_eq!(subject_hint(&"a".repeat(50)).1, HintLevel::Ok);
        assert_eq!(subject_hint(&"a".repeat(51)).1, HintLevel::Long);
        assert_eq!(
            subject_hint(&format!("{}\nbody", "a".repeat(73))).1,
            HintLevel::TooLong
        );
        assert_eq!(subject_hint("ünï\nlong body line").0, 3);
    }

    #[test]
    fn merge_msg_cleaning_and_identity() {
        assert_eq!(
            clean_merge_msg("Merge branch 'x'\n\n# Conflicts:\n#\ta.txt\n"),
            "Merge branch 'x'"
        );
        let cfg = crate::git::config::parse_list_z(b"user.name\nA\0core.bare\nfalse\0");
        assert_eq!(identity_missing(&cfg), (false, true));
        assert_eq!(identity_missing(&ConfigSet::default()), (true, true));
    }

    #[test]
    fn items_defaults_preselect_and_previous() {
        let entries = vec![
            entry(EntryKind::Changed, Un, Modified, "src/a.rs"),
            entry(EntryKind::Changed, Un, Modified, "src/b.rs"),
            entry(EntryKind::Changed, Un, Modified, "doc/c.md"),
            entry(EntryKind::Untracked, Un, Un, "new.txt"),
            entry(EntryKind::Ignored, Un, Un, "ign"),
        ];
        let checked = |v: &[FileItem]| -> Vec<String> {
            v.iter()
                .filter(|i| i.checked)
                .map(|i| i.path.display().to_string())
                .collect()
        };
        let items = commit_items(&entries, true, &[], None);
        assert_eq!(items.len(), 4);
        assert_eq!(checked(&items), ["src/a.rs", "src/b.rs", "doc/c.md"]);
        assert_eq!(commit_items(&entries, false, &[], None).len(), 3);
        // selected directory + file
        let items = commit_items(&entries, true, &[p("src"), p("new.txt")], None);
        assert_eq!(checked(&items), ["src/a.rs", "src/b.rs", "new.txt"]);
        // selection without any change falls back to the default
        let items = commit_items(&entries, true, &[p("README")], None);
        assert_eq!(checked(&items).len(), 3);
        // previous choices win
        let prev: HashMap<PathBuf, bool> = [(p("src/a.rs"), false), (p("new.txt"), true)]
            .into_iter()
            .collect();
        let items = commit_items(&entries, true, &[], Some(&prev));
        assert_eq!(checked(&items), ["src/b.rs", "doc/c.md", "new.txt"]);
    }

    #[test]
    fn relativize_handles_outside_and_root() {
        let r = Path::new("/repo");
        let got = relativize(r, &[p("/repo/a/b"), p("/elsewhere/x"), p("/repo")]);
        assert_eq!(got, vec![p("a/b"), p("")]);
    }

    #[test]
    fn gitignore_patterns_and_append() {
        assert_eq!(ignore_pattern(Path::new("a/b.txt")), "/a/b.txt");
        assert_eq!(
            ignore_pattern(Path::new("we*ird[1].txt")),
            "/we\\*ird\\[1\\].txt"
        );
        assert_eq!(ignore_pattern(Path::new("trail ")), "/trail\\ ");
        let dir = crate::git::testutil::unique_dir("ign");
        assert!(append_gitignore(&dir, Path::new("x.log")).unwrap());
        assert!(!append_gitignore(&dir, Path::new("x.log")).unwrap());
        std::fs::write(dir.join(".gitignore"), "no-newline").unwrap();
        assert!(append_gitignore(&dir, Path::new("y")).unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            "no-newline\n/y\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- real git ----------------------------------------------------------

    fn committed_files(repo: &TestRepo) -> Vec<String> {
        repo.git(&["show", "--name-status", "--format=", "-z", "HEAD"])
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    }

    fn commit_checked(repo: &TestRepo, checked: &[&str], msg: &str) {
        let st = status(repo);
        let checked: Vec<PathBuf> = checked.iter().map(PathBuf::from).collect();
        let opts = PlanOptions {
            has_head: st.branch.oid.is_some(),
            merging: merge_in_progress(&repo.path().join(".git")),
            amend: false,
        };
        let plan = build_plan(&st.entries, &checked, &opts).unwrap();
        let mut cmds = plan.commands(repo.path());
        let co = CommitOptions {
            message: msg.into(),
            ..Default::default()
        };
        cmds.push(commit_command(repo.path(), &co).unwrap());
        run(repo, &cmds);
    }

    #[test]
    fn commits_exactly_the_checked_set_with_odd_names() {
        let repo = TestRepo::new();
        repo.write("keep.txt", "k\n");
        repo.write("gone.txt", "g\n");
        repo.write("staged-other.txt", "s\n");
        repo.write("ren-old.txt", "r\n");
        repo.commit_all("base");

        repo.write("keep.txt", "k2\n");
        std::fs::remove_file(repo.path().join("gone.txt")).unwrap();
        repo.write("staged-other.txt", "s2\n");
        repo.git(&["add", "staged-other.txt"]); // staged but NOT checked below
        repo.git(&["mv", "ren-old.txt", "ren-new.txt"]); // staged rename, unchecked
        for n in [
            "-dash.txt",
            "sp ace.txt",
            "*star*.txt",
            "[b].txt",
            "uni é.txt",
            "nl\nname.txt",
        ] {
            repo.write(n, "x\n");
        }
        repo.write("unchecked-new.txt", "u\n");

        commit_checked(
            &repo,
            &[
                "keep.txt",
                "gone.txt",
                "-dash.txt",
                "sp ace.txt",
                "*star*.txt",
                "[b].txt",
                "uni é.txt",
                "nl\nname.txt",
            ],
            "partial",
        );
        let mut files = committed_files(&repo);
        files.sort();
        let mut want: Vec<String> = [
            "M",
            "keep.txt",
            "D",
            "gone.txt",
            "A",
            "-dash.txt",
            "A",
            "sp ace.txt",
            "A",
            "*star*.txt",
            "A",
            "[b].txt",
            "A",
            "uni é.txt",
            "A",
            "nl\nname.txt",
        ]
        .map(String::from)
        .to_vec();
        want.sort();
        assert_eq!(files, want);
        // the unchecked staged changes are still there, only unstaged
        let st = status(&repo);
        let left: Vec<String> = st
            .entries
            .iter()
            .map(|e| e.path.display().to_string())
            .collect();
        for f in ["staged-other.txt", "unchecked-new.txt", "ren-old.txt"] {
            assert!(left.iter().any(|l| l == f), "{f} missing in {left:?}");
        }
        assert_eq!(
            std::fs::read_to_string(repo.path().join("staged-other.txt")).unwrap(),
            "s2\n"
        );
        assert!(repo.path().join("ren-new.txt").exists());
    }

    #[test]
    fn checked_rename_commits_as_rename() {
        let repo = TestRepo::new();
        repo.write("old.txt", "some content\nmore\n");
        repo.commit_all("base");
        repo.git(&["mv", "old.txt", "new.txt"]);
        repo.write("other.txt", "o\n");
        commit_checked(&repo, &["new.txt"], "rename");
        let log = repo.git(&["show", "--name-status", "--format=", "-M", "HEAD"]);
        assert!(log.starts_with("R100"), "{log}");
        assert!(!log.contains("other"));
    }

    #[test]
    fn first_commit_on_unborn_branch_respects_selection() {
        let repo = TestRepo::new();
        repo.write("a.txt", "a\n");
        repo.write("b.txt", "b\n");
        repo.git(&["add", "-A"]);
        commit_checked(&repo, &["a.txt"], "first");
        assert_eq!(committed_files(&repo), ["A", "a.txt"]);
        assert!(status(&repo).entries.iter().any(|e| e.path == p("b.txt")));
    }

    #[test]
    fn amend_changes_message_and_adds_files() {
        let repo = TestRepo::new();
        repo.write("a.txt", "a\n");
        repo.commit_all("old message");
        repo.write("b.txt", "b\n");
        let st = status(&repo);
        let plan = build_plan(
            &st.entries,
            &[p("b.txt")],
            &PlanOptions {
                has_head: true,
                amend: true,
                merging: false,
            },
        )
        .unwrap();
        let mut cmds = plan.commands(repo.path());
        cmds.push(
            commit_command(
                repo.path(),
                &CommitOptions {
                    message: "new message".into(),
                    amend: true,
                    signoff: true,
                    author_name: "Zed".into(),
                    author_email: "z@example.com".into(),
                    author_date: "2001-02-03T04:05:06".into(),
                },
            )
            .unwrap(),
        );
        run(&repo, &cmds);
        assert_eq!(repo.git(&["rev-list", "--count", "HEAD"]).trim(), "1");
        let msg = repo.git(&["log", "-1", "--format=%B"]);
        assert!(msg.starts_with("new message") && msg.contains("Signed-off-by: Test Committer"));
        assert_eq!(
            repo.git(&["log", "-1", "--format=%an <%ae>"]).trim(),
            "Zed <z@example.com>"
        );
        assert!(repo
            .git(&["log", "-1", "--format=%ad", "--date=iso-strict"])
            .starts_with("2001-02-03T04:05:06"));
        assert_eq!(committed_files(&repo), ["A", "a.txt", "A", "b.txt"]);
        // the amend prefill command returns the HEAD message
        let out = GitService::new()
            .run_checked(&head_message_command(repo.path()), None)
            .unwrap();
        assert!(out.stdout_str().starts_with("new message"));
    }

    #[test]
    fn merge_in_progress_commit_uses_merge_msg_and_all_files() {
        let repo = TestRepo::new();
        repo.write("f.txt", "1\n");
        repo.write("g.txt", "1\n");
        repo.commit_all("base");
        repo.git(&["checkout", "-q", "-b", "topic"]);
        repo.write("f.txt", "topic\n");
        repo.write("g.txt", "topic\n");
        repo.commit_all("topic");
        repo.git(&["checkout", "-q", "main"]);
        repo.write("f.txt", "main\n");
        repo.commit_all("main");
        assert!(!repo.git_ok(&["merge", "topic"]));
        let st = status(&repo);
        assert!(matches!(
            build_plan(&st.entries, &[], &OPTS),
            Err(PlanError::Conflicts(_))
        ));
        // resolve f.txt (stage), g.txt auto-merged with the same change -> staged
        repo.write("f.txt", "resolved\n");
        repo.git(&["add", "f.txt"]);
        let git_dir = repo.path().join(".git");
        assert!(merge_in_progress(&git_dir));
        let msg = read_merge_msg(&git_dir).unwrap();
        assert!(msg.starts_with("Merge branch 'topic'"), "{msg}");
        // user "unchecks" everything: a merge commit still takes all tracked changes
        commit_checked(&repo, &[], &msg);
        assert_eq!(
            repo.git(&["rev-list", "--parents", "-n1", "HEAD"])
                .split_whitespace()
                .count(),
            3
        );
        assert!(!merge_in_progress(&git_dir));
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
    }
}
