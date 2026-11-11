//! Command builders for the Revert / Reset dialog family (UI: `features/git_revert.rs`):
//!
//! * discard local changes of selected files ([`build_revert_plan`] -> [`RevertPlan::commands`]),
//!   with `git restore --source=HEAD --staged --worktree` semantics;
//! * reset the current branch ([`reset_command`]);
//! * revert a commit ([`revert_commit_command`]).
//!
//! Everything here is pure (no process is started), see the tests at the bottom for the
//! integration against real throwaway repositories.

use std::path::{Path, PathBuf};

use super::branch::{self, Branch};
use super::commit::path_list_command;
use super::filelist::FileItem;
use super::parse_status::{ChangeKind, EntryKind, StatusEntry};
use super::status::FileStatus;
use super::tag::{self, Tag};
use super::GitCommand;
use super::GitService;
use crate::tasks::TaskContext;

/// Untracked files are removed with `git clean`, which has no path-file option: chunk the
/// argument list.
const CLEAN_CHUNK: usize = 200;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RevertOptions {
    /// HEAD exists; without it staged files can only be unstaged.
    pub has_head: bool,
    /// Also delete the selected untracked files.
    pub delete_untracked: bool,
}

/// What must happen to the selected files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevertPlan {
    /// Index and working copy restored from HEAD.
    pub restore: Vec<PathBuf>,
    /// Newly added files are only removed from the index (the file stays, untracked).
    pub unstage: Vec<PathBuf>,
    /// Untracked files that are deleted.
    pub clean: Vec<PathBuf>,
}

impl RevertPlan {
    pub fn is_empty(&self) -> bool {
        self.restore.is_empty() && self.unstage.is_empty() && self.clean.is_empty()
    }

    pub fn untracked_deleted(&self) -> usize {
        self.clean.len()
    }

    /// Total number of files affected.
    pub fn len(&self) -> usize {
        self.restore.len() + self.unstage.len() + self.clean.len()
    }

    pub fn commands(&self, root: &Path) -> Vec<GitCommand> {
        let mut v = Vec::new();
        if !self.restore.is_empty() {
            v.push(path_list_command(
                root,
                &["restore", "--source=HEAD", "--staged", "--worktree"],
                &self.restore,
            ));
        }
        if !self.unstage.is_empty() {
            v.push(path_list_command(
                root,
                &["rm", "--cached", "-r", "-q", "-f", "--ignore-unmatch"],
                &self.unstage,
            ));
        }
        for chunk in self.clean.chunks(CLEAN_CHUNK) {
            let mut args: Vec<std::ffi::OsString> = vec![
                "--literal-pathspecs".into(),
                "clean".into(),
                "-f".into(),
                "-q".into(),
                "--".into(),
            ];
            args.extend(chunk.iter().map(|p| p.as_os_str().to_owned()));
            v.push(GitCommand::new(args).cwd(root));
        }
        v
    }
}

fn sorted_unique(mut v: Vec<PathBuf>) -> Vec<PathBuf> {
    v.sort();
    v.dedup();
    v
}

/// Plan for the `selected` (repo-relative) paths of the status entries.
pub fn build_revert_plan(
    entries: &[StatusEntry],
    selected: &[PathBuf],
    opts: &RevertOptions,
) -> RevertPlan {
    let selected: std::collections::HashSet<&Path> =
        selected.iter().map(PathBuf::as_path).collect();
    let (mut restore, mut unstage, mut clean) = (vec![], vec![], vec![]);
    for e in entries {
        if !selected.contains(e.path.as_path()) {
            continue;
        }
        match e.kind {
            EntryKind::Ignored => {}
            EntryKind::Untracked => {
                if opts.delete_untracked {
                    clean.push(e.clean_path().to_path_buf());
                }
            }
            EntryKind::Unmerged => {
                if opts.has_head {
                    restore.push(e.path.clone());
                }
            }
            EntryKind::Changed => {
                let renamed = matches!(e.index, ChangeKind::Renamed | ChangeKind::Copied);
                if !opts.has_head || e.index == ChangeKind::Added {
                    unstage.push(e.path.clone());
                } else if renamed {
                    unstage.push(e.path.clone());
                    if let Some(o) = &e.orig_path {
                        restore.push(o.clone());
                    }
                } else {
                    restore.push(e.path.clone());
                }
            }
        }
    }
    RevertPlan {
        restore: sorted_unique(restore),
        unstage: sorted_unique(unstage),
        clean: sorted_unique(clean),
    }
}

/// File-list items for the revert dialog: changed entries inside `scope` (repo-relative
/// selected paths; empty or `""` = whole repository), all checked. Untracked files are only
/// listed when `include_untracked`.
pub fn revert_items(
    entries: &[StatusEntry],
    scope: &[PathBuf],
    include_untracked: bool,
) -> Vec<FileItem> {
    let in_scope = |p: &Path| scope.is_empty() || scope.iter().any(|s| p.starts_with(s));
    entries
        .iter()
        .filter(|e| e.kind != EntryKind::Ignored)
        .filter(|e| include_untracked || e.kind != EntryKind::Untracked)
        .filter(|e| in_scope(&e.path) || e.orig_path.as_deref().is_some_and(in_scope))
        .map(|e| FileItem {
            path: e.path.clone(),
            orig_path: e.orig_path.clone(),
            status: e.file_status(),
            staged: e.is_staged(),
            unstaged: e.is_unstaged(),
            checked: true,
        })
        .collect()
}

/// Number of untracked files among the file-list items that are checked.
pub fn checked_untracked(items: &[FileItem]) -> usize {
    items
        .iter()
        .filter(|i| i.checked && i.status == FileStatus::Untracked)
        .count()
}

// ------------------------------------------------------------------ reset ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetMode {
    /// Move the branch only; index and working copy stay.
    Soft,
    /// Move the branch and reset the index (default of git).
    Mixed,
    /// Move the branch, reset index and working copy: uncommitted work is lost.
    Hard,
}

impl ResetMode {
    pub fn flag(self) -> &'static str {
        match self {
            ResetMode::Soft => "--soft",
            ResetMode::Mixed => "--mixed",
            ResetMode::Hard => "--hard",
        }
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            0 => ResetMode::Soft,
            2 => ResetMode::Hard,
            _ => ResetMode::Mixed,
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            ResetMode::Soft => {
                "Soft: only moves the branch. All changes since that commit stay staged."
            }
            ResetMode::Mixed => {
                "Mixed: moves the branch and unstages. Your files keep their content."
            }
            ResetMode::Hard => {
                "Hard: moves the branch and overwrites all files. Uncommitted changes are LOST."
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevError {
    Empty,
    /// Starts with `-` or contains control characters.
    Invalid(String),
}

impl std::fmt::Display for RevError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RevError::Empty => f.write_str("Please choose a revision."),
            RevError::Invalid(r) => write!(f, "Not a valid revision: {r}"),
        }
    }
}

/// Trimmed revision text that is safe to pass as an argument.
pub fn check_rev(rev: &str) -> Result<String, RevError> {
    let r = rev.trim();
    if r.is_empty() {
        Err(RevError::Empty)
    } else if r.starts_with('-') || r.chars().any(char::is_control) {
        Err(RevError::Invalid(r.to_string()))
    } else {
        Ok(r.to_string())
    }
}

/// `git reset --soft|--mixed|--hard <rev>`.
pub fn reset_command(root: &Path, mode: ResetMode, rev: &str) -> Result<GitCommand, RevError> {
    let rev = check_rev(rev)?;
    Ok(GitCommand::new(["reset", mode.flag(), "--end-of-options", &rev]).cwd(root))
}

/// The text that must be typed to confirm a hard reset.
pub const HARD_RESET_CONFIRMATION: &str = "RESET";

/// Whether the typed confirmation text is accepted (case-insensitive, trimmed).
pub fn hard_reset_confirmed(typed: &str) -> bool {
    typed.trim().eq_ignore_ascii_case(HARD_RESET_CONFIRMATION)
}

/// `git revert [--no-commit] [-m 1] --no-edit <rev>`.
pub fn revert_commit_command(
    root: &Path,
    rev: &str,
    no_commit: bool,
    mainline_parent: Option<u32>,
) -> Result<GitCommand, RevError> {
    let rev = check_rev(rev)?;
    let mut a: Vec<String> = vec!["revert".into(), "--no-edit".into()];
    if no_commit {
        a.push("--no-commit".into());
    }
    if let Some(m) = mainline_parent {
        a.push("-m".into());
        a.push(m.to_string());
    }
    a.push("--end-of-options".into());
    a.push(rev);
    Ok(GitCommand::new(a).cwd(root))
}

/// A commit chosen for reverting from the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevertTarget {
    pub hash: String,
    pub subject: String,
    pub is_merge: bool,
}

impl RevertTarget {
    pub fn short_hash(&self) -> &str {
        &self.hash[..self.hash.len().min(7)]
    }
}

/// Question shown before reverting: `Revert commit abc1234 "subject"?` for one commit,
/// with a note about the mainline parent for merge commits.
pub fn revert_confirm_title(targets: &[RevertTarget]) -> String {
    match targets {
        [t] => format!("Revert commit {} \"{}\"?", t.short_hash(), t.subject),
        _ => format!("Revert {} commits?", targets.len()),
    }
}

/// Body text of the revert confirmation.
pub fn revert_confirm_text(targets: &[RevertTarget]) -> String {
    let mut t = String::from(
        "The changes made by the selected commit(s) are undone. Unless you tick the box \
         below, a new commit is created for each.",
    );
    if targets.len() > 1 {
        t.push_str("\n\nCommits (newest first, reverted in this order):");
        for c in targets {
            t.push_str(&format!("\n  {}  {}", c.short_hash(), c.subject));
        }
    }
    if targets.iter().any(|c| c.is_merge) {
        t.push_str(
            "\n\nMerge commit: the changes relative to its first parent are undone \
             (git revert -m 1).",
        );
    }
    t
}

/// The git commands that revert `targets` (newest first). Merge commits get `-m 1`.
/// With `no_commit` several commits are reverted by one command (separate `--no-commit`
/// runs would refuse to start on the already modified index), which cannot mix merge and
/// ordinary commits because `-m` applies to all of them.
pub fn revert_commands(
    root: &Path,
    targets: &[RevertTarget],
    no_commit: bool,
) -> Result<Vec<GitCommand>, String> {
    if targets.is_empty() {
        return Err("No commit selected".into());
    }
    let merges = targets.iter().filter(|t| t.is_merge).count();
    if no_commit && targets.len() > 1 {
        if merges != 0 && merges != targets.len() {
            return Err(
                "Staging the changes of merge and ordinary commits together is not possible: \
                 select them separately"
                    .into(),
            );
        }
        let mut a: Vec<String> = vec!["revert".into(), "--no-edit".into(), "--no-commit".into()];
        if merges > 0 {
            a.extend(["-m".into(), "1".into()]);
        }
        a.push("--end-of-options".into());
        for t in targets {
            a.push(check_rev(&t.hash).map_err(|e| e.to_string())?);
        }
        return Ok(vec![GitCommand::new(a).cwd(root)]);
    }
    targets
        .iter()
        .map(|t| {
            revert_commit_command(root, &t.hash, no_commit, t.is_merge.then_some(1))
                .map_err(|e| e.to_string())
        })
        .collect()
}

/// Branches and tags of the repository for the revision pickers.
pub fn read_refs(
    svc: &GitService,
    root: &Path,
    ctx: Option<&TaskContext>,
) -> Result<(Vec<Branch>, Vec<Tag>), String> {
    let b = svc
        .run_checked(&branch::list_command(root), ctx)
        .map_err(|e| e.to_string())?;
    let t = svc
        .run_checked(&tag::list_command(root), ctx)
        .map_err(|e| e.to_string())?;
    Ok((branch::parse_list(&b.stdout), tag::parse_list(&t.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::parse_status::{self, StatusOptions};
    use crate::git::testutil::{hermetic_env, TestRepo};
    use crate::git::GitService;
    use ChangeKind::{Added, Deleted, Modified, Renamed, Unmodified as Un};

    fn p<S: AsRef<str>>(s: S) -> PathBuf {
        PathBuf::from(s.as_ref())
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

    const OPTS: RevertOptions = RevertOptions {
        has_head: true,
        delete_untracked: false,
    };

    #[test]
    fn plan_per_kind() {
        let mut ren = entry(EntryKind::Changed, Renamed, Un, "new.txt");
        ren.orig_path = Some(p("old.txt"));
        let entries = vec![
            entry(EntryKind::Changed, Un, Modified, "m"),
            entry(EntryKind::Changed, Un, Deleted, "d"),
            entry(EntryKind::Changed, Deleted, Un, "sd"),
            entry(EntryKind::Changed, Added, Un, "a"),
            entry(EntryKind::Unmerged, Modified, Modified, "u"),
            ren,
            entry(EntryKind::Untracked, Un, Un, "untracked"),
            entry(EntryKind::Changed, Un, Modified, "not-selected"),
        ];
        let sel: Vec<PathBuf> = ["m", "d", "sd", "a", "u", "new.txt", "untracked"]
            .iter()
            .map(p)
            .collect();
        let plan = build_revert_plan(&entries, &sel, &OPTS);
        assert_eq!(
            plan.restore,
            vec![p("d"), p("m"), p("old.txt"), p("sd"), p("u")]
        );
        assert_eq!(plan.unstage, vec![p("a"), p("new.txt")]);
        assert!(plan.clean.is_empty(), "untracked kept unless ticked");
        let plan = build_revert_plan(
            &entries,
            &sel,
            &RevertOptions {
                delete_untracked: true,
                ..OPTS
            },
        );
        assert_eq!(plan.clean, vec![p("untracked")]);
        assert_eq!(plan.len(), 8);
    }

    #[test]
    fn plan_without_head_only_unstages() {
        let entries = vec![entry(EntryKind::Changed, Added, Modified, "a")];
        let plan = build_revert_plan(
            &entries,
            &[p("a")],
            &RevertOptions {
                has_head: false,
                delete_untracked: false,
            },
        );
        assert_eq!(plan.unstage, vec![p("a")]);
        assert!(plan.restore.is_empty());
    }

    #[test]
    fn commands_shape() {
        let plan = RevertPlan {
            restore: vec![p("-a b")],
            unstage: vec![p("n")],
            clean: (0..450).map(|i| p(format!("u{i}"))).collect(),
        };
        let cmds = plan.commands(Path::new("/r"));
        assert_eq!(cmds.len(), 2 + 3);
        assert!(cmds[0]
            .display_args()
            .starts_with("--literal-pathspecs restore --source=HEAD --staged --worktree"));
        assert_eq!(cmds[0].stdin.as_deref(), Some(&b"-a b\0"[..]));
        assert!(cmds[1].display_args().contains("rm --cached"));
        assert_eq!(cmds[2].args.len(), 5 + 200);
        assert_eq!(cmds[4].args.len(), 5 + 50);
        assert!(RevertPlan::default().commands(Path::new("/r")).is_empty());
    }

    #[test]
    fn items_scope_and_untracked() {
        let mut ren = entry(EntryKind::Changed, Renamed, Un, "b/new");
        ren.orig_path = Some(p("a/old"));
        let entries = vec![
            entry(EntryKind::Changed, Un, Modified, "a/x"),
            entry(EntryKind::Changed, Un, Modified, "c/y"),
            entry(EntryKind::Untracked, Un, Un, "a/u"),
            ren,
        ];
        let names = |v: Vec<FileItem>| -> Vec<String> {
            v.iter().map(|i| i.path.display().to_string()).collect()
        };
        assert_eq!(
            names(revert_items(&entries, &[p("a")], false)),
            ["a/x", "b/new"]
        );
        assert_eq!(
            names(revert_items(&entries, &[p("a")], true)),
            ["a/x", "a/u", "b/new"]
        );
        assert_eq!(revert_items(&entries, &[], false).len(), 3);
        assert_eq!(revert_items(&entries, &[p("")], false).len(), 3);
        assert!(revert_items(&entries, &[p("a")], true)
            .iter()
            .all(|i| i.checked));
    }

    #[test]
    fn reset_and_revert_builders() {
        let c = reset_command(Path::new("/r"), ResetMode::Hard, " HEAD~2 ").unwrap();
        assert_eq!(c.display_args(), "reset --hard --end-of-options HEAD~2");
        assert_eq!(
            reset_command(Path::new("/r"), ResetMode::Soft, " ").unwrap_err(),
            RevError::Empty
        );
        assert!(matches!(
            reset_command(Path::new("/r"), ResetMode::Soft, "--hard"),
            Err(RevError::Invalid(_))
        ));
        assert_eq!(ResetMode::from_index(0), ResetMode::Soft);
        assert_eq!(ResetMode::from_index(1), ResetMode::Mixed);
        assert_eq!(ResetMode::from_index(2), ResetMode::Hard);
        assert!(hard_reset_confirmed(" reset "));
        assert!(!hard_reset_confirmed("res"));
        let c = revert_commit_command(Path::new("/r"), "abc123", true, Some(1)).unwrap();
        assert_eq!(
            c.display_args(),
            "revert --no-edit --no-commit -m 1 --end-of-options abc123"
        );
        let c = revert_commit_command(Path::new("/r"), "abc123", false, None).unwrap();
        assert_eq!(c.display_args(), "revert --no-edit --end-of-options abc123");
        assert!(revert_commit_command(Path::new("/r"), "-x", false, None).is_err());
    }

    // ---- real git ----------------------------------------------------------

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

    fn revert_in(repo: &TestRepo, selected: &[&str], delete_untracked: bool) {
        let st = status(repo);
        let sel: Vec<PathBuf> = selected.iter().map(p).collect();
        let plan = build_revert_plan(
            &st.entries,
            &sel,
            &RevertOptions {
                has_head: st.branch.oid.is_some(),
                delete_untracked,
            },
        );
        run(repo, &plan.commands(repo.path()));
    }

    #[test]
    fn revert_files_in_real_repo() {
        let repo = TestRepo::new();
        repo.write("m.txt", "orig\n");
        repo.write("d.txt", "orig\n");
        repo.write("sd.txt", "orig\n");
        repo.write("keep.txt", "orig\n");
        repo.write("old name.txt", "same content here\nline2\n");
        repo.commit_all("base");
        repo.write("m.txt", "changed\n");
        repo.git(&["add", "m.txt"]);
        repo.write("m.txt", "changed again\n"); // staged + unstaged
        std::fs::remove_file(repo.path().join("d.txt")).unwrap();
        repo.git(&["rm", "-q", "sd.txt"]);
        repo.write("keep.txt", "changed\n");
        repo.write("added.txt", "new\n");
        repo.git(&["add", "added.txt"]);
        repo.git(&["mv", "old name.txt", "new name.txt"]);
        repo.write("-untracked.txt", "u\n");
        repo.write("other-untracked.txt", "u\n");

        revert_in(
            &repo,
            &[
                "m.txt",
                "d.txt",
                "sd.txt",
                "added.txt",
                "new name.txt",
                "-untracked.txt",
            ],
            false,
        );
        let read = |f: &str| std::fs::read_to_string(repo.path().join(f)).unwrap();
        assert_eq!(read("m.txt"), "orig\n");
        assert_eq!(read("d.txt"), "orig\n");
        assert_eq!(read("sd.txt"), "orig\n");
        assert_eq!(read("keep.txt"), "changed\n", "unselected stays");
        assert_eq!(read("old name.txt"), "same content here\nline2\n");
        assert!(
            repo.path().join("added.txt").exists(),
            "added file stays on disk"
        );
        assert!(
            repo.path().join("-untracked.txt").exists(),
            "untracked kept"
        );
        let st = repo.git(&["status", "--porcelain"]);
        assert!(st.contains("?? added.txt"), "{st}");
        assert!(st.contains("?? \"new name.txt\""), "{st}");
        assert!(st.contains(" M keep.txt"), "{st}");
        assert!(!st.contains(" d.txt") && !st.contains("old name"), "{st}");

        // now delete untracked
        revert_in(&repo, &["-untracked.txt", "added.txt"], true);
        assert!(!repo.path().join("-untracked.txt").exists());
        assert!(!repo.path().join("added.txt").exists());
        assert!(repo.path().join("other-untracked.txt").exists());
    }

    #[test]
    fn revert_conflicted_file_restores_head_version() {
        let repo = TestRepo::new();
        repo.write("f.txt", "1\n");
        repo.commit_all("base");
        repo.git(&["checkout", "-q", "-b", "topic"]);
        repo.write("f.txt", "topic\n");
        repo.commit_all("topic");
        repo.git(&["checkout", "-q", "main"]);
        repo.write("f.txt", "main\n");
        repo.commit_all("main");
        assert!(!repo.git_ok(&["merge", "topic"]));
        revert_in(&repo, &["f.txt"], false);
        assert_eq!(
            std::fs::read_to_string(repo.path().join("f.txt")).unwrap(),
            "main\n"
        );
        assert_eq!(repo.git(&["diff", "--name-only", "--diff-filter=U"]), "");
    }

    #[test]
    fn revert_in_unborn_repo_unstages() {
        let repo = TestRepo::new();
        repo.write("a.txt", "a\n");
        repo.git(&["add", "a.txt"]);
        revert_in(&repo, &["a.txt"], false);
        assert_eq!(repo.git(&["status", "--porcelain"]), "?? a.txt\n");
    }

    fn history() -> TestRepo {
        let repo = TestRepo::new();
        repo.write("f.txt", "1\n");
        repo.commit_all("c1");
        repo.write("f.txt", "2\n");
        repo.commit_all("c2");
        repo.write("g.txt", "3\n");
        repo.commit_all("c3");
        repo
    }

    #[test]
    fn reset_modes() {
        // soft: HEAD moves, index and worktree keep c3
        let repo = history();
        run(
            &repo,
            &[reset_command(repo.path(), ResetMode::Soft, "HEAD~1").unwrap()],
        );
        assert_eq!(repo.git(&["log", "-1", "--format=%s"]).trim(), "c2");
        assert_eq!(repo.git(&["status", "--porcelain"]), "A  g.txt\n");
        // mixed: index reset, file kept
        let repo = history();
        run(
            &repo,
            &[reset_command(repo.path(), ResetMode::Mixed, "HEAD~1").unwrap()],
        );
        assert_eq!(repo.git(&["status", "--porcelain"]), "?? g.txt\n");
        // hard: file gone, dirty change lost
        let repo = history();
        repo.write("f.txt", "dirty\n");
        run(
            &repo,
            &[reset_command(repo.path(), ResetMode::Hard, "HEAD~2").unwrap()],
        );
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
        assert_eq!(
            std::fs::read_to_string(repo.path().join("f.txt")).unwrap(),
            "1\n"
        );
        assert!(!repo.path().join("g.txt").exists());
        // a bad revision fails cleanly
        let c = reset_command(repo.path(), ResetMode::Hard, "no-such-rev").unwrap();
        let mut c = c;
        for (k, v) in hermetic_env(&repo.home()) {
            c = c.env(k, v);
        }
        assert!(GitService::new().run_checked(&c, None).is_err());
    }

    #[test]
    fn revert_confirmation_texts_and_commands() {
        let t = |h: &str, s: &str, m: bool| RevertTarget {
            hash: h.into(),
            subject: s.into(),
            is_merge: m,
        };
        let one = [t("abcdef0123456", "Fix thing", false)];
        assert_eq!(
            revert_confirm_title(&one),
            "Revert commit abcdef0 \"Fix thing\"?"
        );
        assert!(!revert_confirm_text(&one).contains("-m 1"));
        let merge = [t("abc", "Merge x", true)];
        assert!(revert_confirm_text(&merge).contains("first parent"));
        let c = revert_commands(Path::new("/r"), &merge, true).unwrap();
        assert_eq!(
            c[0].display_args(),
            "revert --no-edit --no-commit -m 1 --end-of-options abc"
        );
        let two = [t("a1", "x", false), t("b2", "y", false)];
        assert_eq!(revert_confirm_title(&two), "Revert 2 commits?");
        assert_eq!(
            revert_commands(Path::new("/r"), &two, false).unwrap().len(),
            2
        );
        let c = revert_commands(Path::new("/r"), &two, true).unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(
            c[0].display_args(),
            "revert --no-edit --no-commit --end-of-options a1 b2"
        );
        let mixed = [t("a1", "x", false), t("b2", "y", true)];
        assert!(revert_commands(Path::new("/r"), &mixed, true).is_err());
        assert!(revert_commands(Path::new("/r"), &[], false).is_err());
        let bad = [t("-x", "y", false)];
        assert!(revert_commands(Path::new("/r"), &bad, false).is_err());
    }

    #[test]
    fn revert_commit_variants() {
        let repo = history();
        let c3 = repo.git(&["rev-parse", "HEAD"]).trim().to_string();
        run(
            &repo,
            &[revert_commit_command(repo.path(), &c3, false, None).unwrap()],
        );
        assert_eq!(
            repo.git(&["log", "-1", "--format=%s"]).trim(),
            "Revert \"c3\""
        );
        assert!(!repo.path().join("g.txt").exists());
        // --no-commit leaves the change staged
        let repo = history();
        let c2 = repo.git(&["rev-parse", "HEAD~1"]).trim().to_string();
        run(
            &repo,
            &[revert_commit_command(repo.path(), &c2, true, None).unwrap()],
        );
        assert_eq!(repo.git(&["log", "-1", "--format=%s"]).trim(), "c3");
        assert_eq!(repo.git(&["status", "--porcelain"]), "M  f.txt\n");
        // merge commit with -m 1
        let repo = history();
        repo.git(&["checkout", "-q", "-b", "side"]);
        repo.write("s.txt", "s\n");
        repo.commit_all("side");
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "--no-ff", "-q", "-m", "merge side", "side"]);
        let m = repo.git(&["rev-parse", "HEAD"]).trim().to_string();
        run(
            &repo,
            &[revert_commit_command(repo.path(), &m, false, Some(1)).unwrap()],
        );
        assert!(!repo.path().join("s.txt").exists());
    }
}
