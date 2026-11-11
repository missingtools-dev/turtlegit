//! Merge (step 2.13): command builder with option validation, preview classification
//! ("N commits will be merged" / up to date / fast-forward), outcome classification of the
//! merge log, the autostash step sequence and in-progress-operation helpers.
//!
//! Everything here is pure except [`compute_preview`] and [`conflicted_files`], which run
//! read-only git commands (call them from a worker).

use std::path::{Path, PathBuf};

use super::network_ops::{conflicted_files_command, parse_conflicted_files};
use super::progress::GitStep;
use super::repo::Operation;
use super::{GitCommand, GitError, GitService};
use crate::tasks::TaskContext;

/// Message of the autostash entry (also lets the UI recognise it).
pub const AUTOSTASH_MESSAGE: &str = "TurtleGIT autostash before merge";

/// Fast-forward policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FfMode {
    /// git's default: fast-forward when possible, else a merge commit.
    #[default]
    Default,
    /// Always create a merge commit (`--no-ff`).
    NoFf,
    /// Refuse unless a fast-forward is possible (`--ff-only`).
    FfOnly,
}

impl FfMode {
    pub fn from_index(i: i32) -> Self {
        match i {
            1 => FfMode::NoFf,
            2 => FfMode::FfOnly,
            _ => FfMode::Default,
        }
    }
}

/// Merge strategies the dialog offers (`-s`).
pub const STRATEGIES: [&str; 6] = ["ort", "recursive", "resolve", "octopus", "ours", "subtree"];
/// Strategy options (`-X`), without an `=value` part.
pub const STRATEGY_OPTIONS: [&str; 11] = [
    "ours",
    "theirs",
    "patience",
    "histogram",
    "minimal",
    "ignore-space-change",
    "ignore-all-space",
    "ignore-space-at-eol",
    "renormalize",
    "no-renormalize",
    "find-renames",
];

#[derive(Debug, Clone, Default)]
pub struct MergeSpec {
    pub cwd: PathBuf,
    /// Branch, tag or commit to merge into the current branch.
    pub target: String,
    pub ff: FfMode,
    pub squash: bool,
    /// `--no-commit`: stop before creating the merge commit.
    pub no_commit: bool,
    /// Custom merge commit message (empty = git's default).
    pub message: String,
    /// Empty = git's default strategy.
    pub strategy: String,
    pub strategy_options: Vec<String>,
    pub allow_unrelated: bool,
    /// Stash local changes first and re-apply them afterwards.
    pub autostash: bool,
}

/// Check the option combination; the message is meant for the dialog.
pub fn validate(s: &MergeSpec) -> Result<(), String> {
    let t = s.target.trim();
    if t.is_empty() {
        return Err("Choose the branch, tag or commit to merge".into());
    }
    if t.starts_with('-') || t.contains(char::is_whitespace) || t.contains('\0') {
        return Err(format!("'{t}' is not a valid revision"));
    }
    if s.squash && s.ff == FfMode::NoFf {
        return Err("'Squash' cannot be combined with 'No fast-forward': a squash never creates a merge commit".into());
    }
    if s.squash && s.no_commit {
        return Err("'Squash' already stops before committing; untick 'Do not commit'".into());
    }
    if s.squash && !s.message.trim().is_empty() {
        return Err("A squash merge creates no commit, so a message has no effect: clear it, or commit afterwards".into());
    }
    if s.ff == FfMode::FfOnly && !s.message.trim().is_empty() {
        return Err(
            "'Fast-forward only' creates no merge commit, so a message has no effect".into(),
        );
    }
    if s.ff == FfMode::FfOnly && s.no_commit {
        return Err("'Fast-forward only' cannot be combined with 'Do not commit'".into());
    }
    if !s.strategy.is_empty() && !STRATEGIES.contains(&s.strategy.as_str()) {
        return Err(format!("Unknown merge strategy '{}'", s.strategy));
    }
    if !s.strategy_options.is_empty() && matches!(s.strategy.as_str(), "ours" | "octopus") {
        return Err(format!(
            "Strategy options (-X) do not apply to the '{}' strategy",
            s.strategy
        ));
    }
    for o in &s.strategy_options {
        let name = o.split('=').next().unwrap_or("");
        if !STRATEGY_OPTIONS.contains(&name) {
            return Err(format!("Unknown strategy option '{o}'"));
        }
    }
    let has = |n: &str| s.strategy_options.iter().any(|o| o == n);
    if has("ours") && has("theirs") {
        return Err("Choose either 'ours' or 'theirs' as strategy option, not both".into());
    }
    Ok(())
}

/// The `git merge` command for a validated spec.
pub fn merge_command(s: &MergeSpec) -> Result<GitCommand, String> {
    validate(s)?;
    let mut a: Vec<String> = vec!["merge".into(), "--no-edit".into()];
    match s.ff {
        FfMode::Default => {}
        FfMode::NoFf => a.push("--no-ff".into()),
        FfMode::FfOnly => a.push("--ff-only".into()),
    }
    if s.squash {
        a.push("--squash".into());
    }
    if s.no_commit {
        a.push("--no-commit".into());
    }
    if !s.message.trim().is_empty() {
        a.push("-m".into());
        a.push(s.message.trim_end().to_string());
    }
    if !s.strategy.is_empty() {
        a.push("-s".into());
        a.push(s.strategy.clone());
    }
    for o in &s.strategy_options {
        a.push("-X".into());
        a.push(o.clone());
    }
    if s.allow_unrelated {
        a.push("--allow-unrelated-histories".into());
    }
    a.push("--end-of-options".into());
    a.push(s.target.trim().to_string());
    Ok(GitCommand::new(a).cwd(&s.cwd))
}

/// Steps for the progress window: the merge, wrapped in stash push / stash pop for
/// `autostash`. Only pass `autostash = true` when the tree is dirty (`stash push` of a clean
/// tree stashes nothing and the pop would take somebody else's entry).
pub fn merge_steps(s: &MergeSpec, tree_dirty: bool) -> Result<Vec<GitStep>, String> {
    let merge = merge_command(s)?;
    let mut steps = Vec::new();
    let stash = s.autostash && tree_dirty;
    if stash {
        steps.push(
            GitStep::new(
                GitCommand::new([
                    "stash",
                    "push",
                    "--include-untracked",
                    "-m",
                    AUTOSTASH_MESSAGE,
                ])
                .cwd(&s.cwd),
            )
            .label("Stash local changes"),
        );
    }
    steps.push(GitStep::new(merge).label(format!("Merge {}", s.target.trim())));
    if stash {
        steps.push(
            GitStep::new(GitCommand::new(["stash", "pop"]).cwd(&s.cwd))
                .label("Re-apply stashed changes"),
        );
    }
    Ok(steps)
}

// ------------------------------------------------------------------ preview ---

/// What merging a revision would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergePreview {
    UpToDate,
    FastForward {
        commits: u32,
    },
    /// A real merge (a merge commit unless squashed / `--no-commit`).
    Merge {
        commits: u32,
    },
    /// No common ancestor: needs 'allow unrelated histories'.
    Unrelated,
    /// Not a commit, or HEAD unborn.
    Invalid(String),
}

impl MergePreview {
    pub fn text(&self) -> String {
        match self {
            MergePreview::UpToDate => "Already up to date: nothing to merge".into(),
            MergePreview::FastForward { commits } => format!(
                "Can fast-forward: {commits} commit{} will be merged",
                plural(*commits)
            ),
            MergePreview::Merge { commits } => {
                format!("{commits} commit{} will be merged", plural(*commits))
            }
            MergePreview::Unrelated => {
                "No common history: tick 'Allow unrelated histories' to merge anyway".into()
            }
            MergePreview::Invalid(e) => e.clone(),
        }
    }
    /// Whether the preview deserves the warning colour.
    pub fn is_problem(&self) -> bool {
        matches!(self, MergePreview::Unrelated | MergePreview::Invalid(_))
    }
}

fn plural(n: u32) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// Pure classification: `base` is the merge base (None = unrelated), `count` the number of
/// commits in `HEAD..target`.
pub fn classify_preview(head: &str, target: &str, base: Option<&str>, count: u32) -> MergePreview {
    match base {
        None => MergePreview::Unrelated,
        Some(b) if b == target => MergePreview::UpToDate,
        Some(b) if b == head => MergePreview::FastForward { commits: count },
        Some(_) => MergePreview::Merge { commits: count },
    }
}

/// Blocking (worker): classify merging `target` into HEAD.
pub fn compute_preview(
    svc: &GitService,
    cwd: &Path,
    target: &str,
    ctx: Option<&TaskContext>,
) -> Result<MergePreview, GitError> {
    let target = target.trim();
    if target.is_empty() {
        return Ok(MergePreview::Invalid("Choose what to merge".into()));
    }
    if target.starts_with('-') {
        return Ok(MergePreview::Invalid(format!(
            "'{target}' is not a valid revision"
        )));
    }
    let rev = |what: &str| {
        let c = GitCommand::new([
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{what}^{{commit}}"),
        ])
        .cwd(cwd);
        svc.run(&c, ctx).map(|o| {
            let s = o.stdout_str().trim().to_string();
            (o.success() && !s.is_empty()).then_some(s)
        })
    };
    let Some(head) = rev("HEAD")? else {
        return Ok(MergePreview::Invalid(
            "The current branch has no commits yet: nothing to merge into".into(),
        ));
    };
    let Some(tgt) = rev(target)? else {
        return Ok(MergePreview::Invalid(format!(
            "'{target}' is not a known branch, tag or commit"
        )));
    };
    let base = svc.run(&GitCommand::new(["merge-base", &head, &tgt]).cwd(cwd), ctx)?;
    let base = base.success().then(|| base.stdout_str().trim().to_string());
    let count = svc
        .run(
            &GitCommand::new(["rev-list", "--count", &format!("{head}..{tgt}")]).cwd(cwd),
            ctx,
        )?
        .stdout_str()
        .trim()
        .parse()
        .unwrap_or(0);
    Ok(classify_preview(&head, &tgt, base.as_deref(), count))
}

// ------------------------------------------------------------------ outcomes ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeOutcome {
    UpToDate,
    FastForward,
    /// A merge commit was created.
    Merged,
    /// `--squash`: changes are staged, nothing committed.
    SquashStaged,
    /// `--no-commit`: merged, waiting for the commit.
    StoppedBeforeCommit,
    Conflict,
    /// Local changes (or untracked files) would be overwritten.
    DirtyTree,
    UnrelatedHistories,
    /// `--ff-only` but a fast-forward is impossible.
    NotFastForward,
    Other,
}

/// Classify the text of a merge run (the progress log).
pub fn classify_merge(log: &str) -> MergeOutcome {
    let has = |s: &str| log.contains(s);
    if has("CONFLICT (") || has("Automatic merge failed") {
        MergeOutcome::Conflict
    } else if has("would be overwritten by merge") || has("Please commit your changes or stash") {
        MergeOutcome::DirtyTree
    } else if has("refusing to merge unrelated histories") {
        MergeOutcome::UnrelatedHistories
    } else if has("Not possible to fast-forward") {
        MergeOutcome::NotFastForward
    } else if has("Squash commit -- not updating HEAD") {
        MergeOutcome::SquashStaged
    } else if has("stopped before committing as requested") {
        MergeOutcome::StoppedBeforeCommit
    } else if has("Already up to date") {
        MergeOutcome::UpToDate
    } else if log
        .lines()
        .any(|l| l.trim() == "Fast-forward" || l.starts_with("Fast-forward"))
    {
        MergeOutcome::FastForward
    } else if has("Merge made by the") {
        MergeOutcome::Merged
    } else {
        MergeOutcome::Other
    }
}

impl MergeOutcome {
    pub fn headline(self) -> &'static str {
        match self {
            MergeOutcome::UpToDate => "already up to date",
            MergeOutcome::FastForward => "fast-forwarded",
            MergeOutcome::Merged => "merge commit created",
            MergeOutcome::SquashStaged => "changes squashed and staged (not committed)",
            MergeOutcome::StoppedBeforeCommit => "merged, stopped before committing",
            MergeOutcome::Conflict => "conflicts, resolve them to finish",
            MergeOutcome::DirtyTree => "blocked by local changes",
            MergeOutcome::UnrelatedHistories => "unrelated histories",
            MergeOutcome::NotFastForward => "cannot fast-forward",
            MergeOutcome::Other => "finished",
        }
    }
}

// --------------------------------------------------------- operation helpers ---

/// Conflicted (unmerged) paths, repo-relative. Blocking.
pub fn conflicted_files(svc: &GitService, cwd: &Path) -> Vec<String> {
    svc.run(&conflicted_files_command(cwd), None)
        .map(|o| parse_conflicted_files(&o.stdout))
        .unwrap_or_default()
}

/// `git commit --no-edit`: finishes a merge whose conflicts are resolved (or a `--no-commit`
/// merge). Fails while paths are unmerged.
pub fn continue_command(cwd: &Path) -> GitCommand {
    GitCommand::new(["commit", "--no-edit"]).cwd(cwd)
}

/// `git merge --abort`.
pub fn abort_command(cwd: &Path) -> GitCommand {
    GitCommand::new(["merge", "--abort"]).cwd(cwd)
}

/// Human name of an in-progress operation.
pub fn operation_name(op: Operation) -> &'static str {
    match op {
        Operation::Merge => "merge",
        Operation::Rebase => "rebase",
        Operation::Am => "mailbox patch (am)",
        Operation::CherryPick => "cherry-pick",
        Operation::Revert => "revert",
        Operation::Bisect => "bisect",
    }
}

/// Why a new merge cannot start while `op` is in progress, with the way out.
pub fn in_progress_hint(op: Operation) -> String {
    match op {
        Operation::Merge => "A merge is already in progress. Resolve the conflicted files and \
            commit to finish it ('Continue (commit merge)'), or abort it with 'Abort merge'."
            .into(),
        Operation::Rebase => "A rebase is in progress. Finish it ('git rebase --continue') or \
            abort it ('git rebase --abort') before merging."
            .into(),
        Operation::CherryPick => "A cherry-pick is in progress. Finish it ('git cherry-pick \
            --continue') or abort it ('git cherry-pick --abort') before merging."
            .into(),
        Operation::Revert => "A revert is in progress. Finish it ('git revert --continue') or \
            abort it ('git revert --abort') before merging."
            .into(),
        Operation::Am => "A 'git am' is in progress. Finish it ('git am --continue') or abort it \
            ('git am --abort') before merging."
            .into(),
        Operation::Bisect => "A bisect is in progress. End it ('git bisect reset') before \
            merging."
            .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::repo::detect_operation;
    use crate::git::testutil::{hermetic_env, TestRepo};

    fn spec(cwd: &Path, target: &str) -> MergeSpec {
        MergeSpec {
            cwd: cwd.to_path_buf(),
            target: target.into(),
            ..Default::default()
        }
    }

    fn args(s: &MergeSpec) -> String {
        merge_command(s).unwrap().display_args()
    }

    #[test]
    fn builder_defaults_and_flags() {
        let mut s = spec(Path::new("/r"), " feat ");
        assert_eq!(args(&s), "merge --no-edit --end-of-options feat");
        s.ff = FfMode::NoFf;
        s.message = "Merge it\n".into();
        s.strategy = "recursive".into();
        s.strategy_options = vec!["theirs".into()];
        s.allow_unrelated = true;
        s.no_commit = true;
        assert_eq!(
            args(&s),
            "merge --no-edit --no-ff --no-commit -m Merge it -s recursive -X theirs \
             --allow-unrelated-histories --end-of-options feat"
        );
        let s2 = MergeSpec {
            squash: true,
            ..spec(Path::new("/r"), "x")
        };
        assert!(args(&s2).contains("--squash"));
        let s3 = MergeSpec {
            ff: FfMode::FfOnly,
            ..spec(Path::new("/r"), "x")
        };
        assert!(args(&s3).contains("--ff-only"));
    }

    #[test]
    fn validation_conflicts() {
        let base = spec(Path::new("/r"), "x");
        let bad = |f: fn(&mut MergeSpec)| {
            let mut s = base.clone();
            f(&mut s);
            validate(&s).unwrap_err()
        };
        assert!(bad(|s| s.target = "  ".into()).contains("Choose"));
        assert!(bad(|s| s.target = "--upload-pack=x".into()).contains("not a valid"));
        assert!(bad(|s| s.target = "a b".into()).contains("not a valid"));
        assert!(bad(|s| {
            s.squash = true;
            s.ff = FfMode::NoFf
        })
        .contains("Squash"));
        assert!(bad(|s| {
            s.squash = true;
            s.no_commit = true
        })
        .contains("Squash"));
        assert!(bad(|s| {
            s.squash = true;
            s.message = "m".into()
        })
        .contains("message"));
        assert!(bad(|s| {
            s.ff = FfMode::FfOnly;
            s.no_commit = true
        })
        .contains("Fast-forward"));
        assert!(bad(|s| s.strategy = "bogus".into()).contains("Unknown merge strategy"));
        assert!(bad(|s| {
            s.strategy = "ours".into();
            s.strategy_options = vec!["theirs".into()]
        })
        .contains("do not apply"));
        assert!(bad(|s| s.strategy_options = vec!["nope".into()]).contains("Unknown strategy"));
        assert!(
            bad(|s| s.strategy_options = vec!["ours".into(), "theirs".into()]).contains("either")
        );
        // find-renames accepts a value
        let mut ok = base;
        ok.strategy_options = vec!["find-renames=70".into()];
        assert!(validate(&ok).is_ok());
    }

    #[test]
    fn steps_with_autostash() {
        let mut s = spec(Path::new("/r"), "x");
        s.autostash = true;
        let st = merge_steps(&s, true).unwrap();
        let a: Vec<_> = st.iter().map(|s| s.cmd.display_args()).collect();
        assert!(a[0].starts_with("stash push --include-untracked -m TurtleGIT"));
        assert!(a[1].starts_with("merge "));
        assert_eq!(a[2], "stash pop");
        assert_eq!(merge_steps(&s, false).unwrap().len(), 1);
        s.autostash = false;
        assert_eq!(merge_steps(&s, true).unwrap().len(), 1);
    }

    #[test]
    fn preview_classification_and_text() {
        assert_eq!(classify_preview("h", "t", None, 3), MergePreview::Unrelated);
        assert_eq!(
            classify_preview("h", "t", Some("t"), 0),
            MergePreview::UpToDate
        );
        assert_eq!(
            classify_preview("h", "t", Some("h"), 2),
            MergePreview::FastForward { commits: 2 }
        );
        assert_eq!(
            classify_preview("h", "t", Some("b"), 1),
            MergePreview::Merge { commits: 1 }
        );
        assert_eq!(
            MergePreview::Merge { commits: 1 }.text(),
            "1 commit will be merged"
        );
        assert!(MergePreview::FastForward { commits: 3 }
            .text()
            .contains("fast-forward"));
        assert!(MergePreview::UpToDate.text().contains("up to date"));
    }

    #[test]
    fn outcome_classification() {
        use MergeOutcome::*;
        let c = classify_merge;
        assert_eq!(c("$ git merge x\nAlready up to date.\n"), UpToDate);
        assert_eq!(c("Updating a..b\nFast-forward\n f | 1 +\n"), FastForward);
        assert_eq!(c("Merge made by the 'ort' strategy.\n f | 1 +\n"), Merged);
        assert_eq!(
            c("Updating a..b\nFast-forward\nSquash commit -- not updating HEAD\n"),
            SquashStaged
        );
        assert_eq!(
            c("Automatic merge went well; stopped before committing as requested\n"),
            StoppedBeforeCommit
        );
        assert_eq!(
            c("CONFLICT (content): Merge conflict in a\nAutomatic merge failed; fix conflicts\n"),
            Conflict
        );
        assert_eq!(
            c("error: Your local changes to the following files would be overwritten by merge:\n"),
            DirtyTree
        );
        assert_eq!(
            c("fatal: refusing to merge unrelated histories\n"),
            UnrelatedHistories
        );
        assert_eq!(
            c("fatal: Not possible to fast-forward, aborting.\n"),
            NotFastForward
        );
        assert_eq!(c("hello"), Other);
    }

    // ---- integration with throwaway repositories ----

    fn hermetic(r: &TestRepo, c: GitCommand) -> GitCommand {
        let mut c = c;
        for (k, v) in hermetic_env(&r.home()) {
            c = c.env(k, v);
        }
        c
    }

    /// Run the steps like the progress window: stop at the first failure; return the
    /// combined output of what ran and whether all succeeded.
    fn run_steps(r: &TestRepo, steps: Vec<GitStep>) -> (bool, String) {
        let svc = GitService::new();
        let mut log = String::new();
        for s in steps {
            let o = svc.run(&hermetic(r, s.cmd), None).unwrap();
            log.push_str(&o.stdout_str());
            log.push_str(&o.stderr_str());
            if !o.success() {
                return (false, log);
            }
        }
        (true, log)
    }

    fn merge(r: &TestRepo, s: &MergeSpec) -> (bool, String) {
        run_steps(r, merge_steps(s, true).unwrap())
    }

    /// main: a.txt=base; feat: +b.txt commit; main: +c.txt commit (diverged).
    fn diverged() -> TestRepo {
        let r = TestRepo::new();
        r.write("a.txt", "base\n");
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "feat"]);
        r.write("b.txt", "b\n");
        r.commit_all("feat work");
        r.git(&["checkout", "-q", "main"]);
        r.write("c.txt", "c\n");
        r.commit_all("main work");
        r
    }

    fn parents(r: &TestRepo) -> usize {
        r.git(&["rev-list", "--parents", "-n1", "HEAD"])
            .split_whitespace()
            .count()
            - 1
    }

    #[test]
    fn preview_against_real_repo() {
        let r = diverged();
        let svc = GitService::new();
        let p = |t: &str| compute_preview(&svc, r.path(), t, None).unwrap();
        // env: compute_preview does not use the hermetic env, but only reads objects
        assert_eq!(p("feat"), MergePreview::Merge { commits: 1 });
        assert_eq!(p("main"), MergePreview::UpToDate);
        assert!(matches!(p("nope"), MergePreview::Invalid(_)));
        assert!(matches!(p("--bad"), MergePreview::Invalid(_)));
        assert!(matches!(p(""), MergePreview::Invalid(_)));
        r.git(&["checkout", "-q", "-b", "behind", "main~1"]);
        assert_eq!(p("main"), MergePreview::FastForward { commits: 1 });
        r.git(&["checkout", "-q", "--orphan", "other"]);
        r.git(&["rm", "-rfq", "."]);
        r.write("z.txt", "z\n");
        r.commit_all("unrelated root");
        r.git(&["checkout", "-q", "main"]);
        assert_eq!(p("other"), MergePreview::Unrelated);
        let empty = TestRepo::new();
        assert!(matches!(
            compute_preview(&svc, empty.path(), "x", None).unwrap(),
            MergePreview::Invalid(m) if m.contains("no commits")
        ));
    }

    #[test]
    fn merge_commit_noff_ff_squash_nocommit() {
        // default on diverged: merge commit
        let r = diverged();
        let (ok, log) = merge(&r, &spec(r.path(), "feat"));
        assert!(ok, "{log}");
        assert_eq!(classify_merge(&log), MergeOutcome::Merged);
        assert_eq!(parents(&r), 2);
        assert!(r.path().join("b.txt").exists());

        // fast-forward, default policy
        let r = diverged();
        r.git(&["checkout", "-q", "-b", "behind", "main~1"]);
        let (ok, log) = merge(&r, &spec(r.path(), "main"));
        assert!(
            ok && classify_merge(&log) == MergeOutcome::FastForward,
            "{log}"
        );
        assert_eq!(parents(&r), 1);

        // no-ff on a fast-forwardable merge creates a merge commit, custom message used
        let r = diverged();
        r.git(&["checkout", "-q", "-b", "behind", "main~1"]);
        let mut s = spec(r.path(), "main");
        s.ff = FfMode::NoFf;
        s.message = "custom message".into();
        let (ok, log) = merge(&r, &s);
        assert!(ok, "{log}");
        assert_eq!(parents(&r), 2);
        assert_eq!(
            r.git(&["log", "-1", "--format=%s"]).trim(),
            "custom message"
        );

        // ff-only fails on diverged history
        let r = diverged();
        let mut s = spec(r.path(), "feat");
        s.ff = FfMode::FfOnly;
        let (ok, log) = merge(&r, &s);
        assert!(!ok);
        assert_eq!(classify_merge(&log), MergeOutcome::NotFastForward);

        // squash: staged, no commit, no MERGE_HEAD
        let r = diverged();
        let head = r.git(&["rev-parse", "HEAD"]);
        let mut s = spec(r.path(), "feat");
        s.squash = true;
        let (ok, log) = merge(&r, &s);
        assert!(ok, "{log}");
        assert_eq!(classify_merge(&log), MergeOutcome::SquashStaged);
        assert_eq!(r.git(&["rev-parse", "HEAD"]), head);
        assert!(r.git(&["status", "--porcelain"]).contains("A  b.txt"));
        assert_eq!(detect_operation(&r.path().join(".git")), None);

        // no-commit: merge in progress, then continue creates the merge commit
        let r = diverged();
        let mut s = spec(r.path(), "feat");
        s.no_commit = true;
        let (ok, log) = merge(&r, &s);
        assert!(ok, "{log}");
        assert_eq!(classify_merge(&log), MergeOutcome::StoppedBeforeCommit);
        assert_eq!(
            detect_operation(&r.path().join(".git")),
            Some(Operation::Merge)
        );
        let (ok, log) = run_steps(&r, vec![GitStep::new(continue_command(r.path()))]);
        assert!(ok, "{log}");
        assert_eq!(parents(&r), 2);
        assert_eq!(detect_operation(&r.path().join(".git")), None);

        // already up to date
        let (ok, log) = merge(&r, &spec(r.path(), "feat"));
        assert!(ok && classify_merge(&log) == MergeOutcome::UpToDate);
    }

    fn conflicting() -> TestRepo {
        let r = TestRepo::new();
        r.write("f.txt", "one\n");
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "feat"]);
        r.write("f.txt", "feature\n");
        r.commit_all("feat");
        r.git(&["checkout", "-q", "main"]);
        r.write("f.txt", "main\n");
        r.commit_all("main");
        r
    }

    #[test]
    fn conflict_then_abort_and_continue() {
        let r = conflicting();
        let before = r.git(&["rev-parse", "HEAD"]);
        let (ok, log) = merge(&r, &spec(r.path(), "feat"));
        assert!(!ok);
        assert_eq!(classify_merge(&log), MergeOutcome::Conflict);
        let svc = GitService::new();
        assert_eq!(conflicted_files(&svc, r.path()), vec!["f.txt".to_string()]);
        assert_eq!(
            detect_operation(&r.path().join(".git")),
            Some(Operation::Merge)
        );
        // continue while unresolved fails
        let (ok, _) = run_steps(&r, vec![GitStep::new(continue_command(r.path()))]);
        assert!(!ok);
        let (ok, log) = run_steps(&r, vec![GitStep::new(abort_command(r.path()))]);
        assert!(ok, "{log}");
        assert_eq!(r.git(&["rev-parse", "HEAD"]), before);
        assert_eq!(detect_operation(&r.path().join(".git")), None);
        assert!(conflicted_files(&svc, r.path()).is_empty());

        // resolve and continue
        let (ok, _) = merge(&r, &spec(r.path(), "feat"));
        assert!(!ok);
        r.write("f.txt", "resolved\n");
        r.git(&["add", "f.txt"]);
        let (ok, log) = run_steps(&r, vec![GitStep::new(continue_command(r.path()))]);
        assert!(ok, "{log}");
        assert_eq!(parents(&r), 2);

        // -X theirs resolves it automatically
        let r = conflicting();
        let mut s = spec(r.path(), "feat");
        s.strategy_options = vec!["theirs".into()];
        let (ok, log) = merge(&r, &s);
        assert!(ok, "{log}");
        assert_eq!(
            std::fs::read_to_string(r.path().join("f.txt")).unwrap(),
            "feature\n"
        );
    }

    #[test]
    fn unrelated_histories() {
        let r = TestRepo::new();
        r.write("a.txt", "a\n");
        r.commit_all("a");
        r.git(&["checkout", "-q", "--orphan", "other"]);
        r.git(&["rm", "-rfq", "."]);
        r.write("z.txt", "z\n");
        r.commit_all("z");
        r.git(&["checkout", "-q", "main"]);
        let (ok, log) = merge(&r, &spec(r.path(), "other"));
        assert!(!ok);
        assert_eq!(classify_merge(&log), MergeOutcome::UnrelatedHistories);
        let mut s = spec(r.path(), "other");
        s.allow_unrelated = true;
        let (ok, log) = merge(&r, &s);
        assert!(ok, "{log}");
        assert_eq!(parents(&r), 2);
    }

    #[test]
    fn dirty_tree_and_autostash() {
        // feat changes f.txt; main has uncommitted edits to f.txt
        let make = || {
            let r = TestRepo::new();
            r.write("f.txt", "one\ntwo\nthree\n");
            r.write("g.txt", "g\n");
            r.commit_all("base");
            r.git(&["checkout", "-q", "-b", "feat"]);
            r.write("f.txt", "ONE\ntwo\nthree\n");
            r.commit_all("feat");
            r.git(&["checkout", "-q", "main"]);
            r.write("f.txt", "one\ntwo\nTHREE\n");
            r.write("untracked.txt", "u\n");
            r
        };
        // plain: refused, git's error classified, tree untouched
        let r = make();
        let (ok, log) = merge(&r, &spec(r.path(), "feat"));
        assert!(!ok);
        assert_eq!(classify_merge(&log), MergeOutcome::DirtyTree);
        assert_eq!(r.git(&["stash", "list"]), "");

        // autostash: stash, merge, pop; everything back, nothing left in the stash
        let r = make();
        let mut s = spec(r.path(), "feat");
        s.autostash = true;
        let (ok, log) = merge(&r, &s);
        assert!(ok, "{log}");
        assert_eq!(
            std::fs::read_to_string(r.path().join("f.txt")).unwrap(),
            "ONE\ntwo\nTHREE\n"
        );
        assert!(r.path().join("untracked.txt").exists());
        assert_eq!(r.git(&["stash", "list"]), "");

        // autostash with a failing merge (ff-only on diverged): the pop is skipped, the
        // changes stay in the stash entry carrying AUTOSTASH_MESSAGE
        let r = make();
        r.git(&["add", "-A"]);
        r.git(&["commit", "-q", "-m", "main side"]);
        r.write("g.txt", "dirty\n");
        let mut s = spec(r.path(), "feat");
        s.autostash = true;
        s.ff = FfMode::FfOnly;
        let (ok, _) = merge(&r, &s);
        assert!(!ok);
        assert!(r.git(&["stash", "list"]).contains(AUTOSTASH_MESSAGE));
    }

    #[test]
    fn hints_name_the_way_out() {
        assert!(in_progress_hint(Operation::Merge).contains("Abort merge"));
        assert!(in_progress_hint(Operation::CherryPick).contains("--abort"));
        assert_eq!(operation_name(Operation::Rebase), "rebase");
    }
}
