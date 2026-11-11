//! Pure command builders and output parsers for `git fetch`, `git pull` and `git push`
//! (dialogs: `turtlegit-ui` features `git_fetch`, `git_pull`, `git_push`).
//!
//! * Builders validate their input and return the [`GitCommand`] (all with `--progress`; the
//!   UI wraps them with the credential environment) or a message for the user. Remote and
//!   branch names go after `--end-of-options`, so odd names cannot become options.
//! * Parsers turn git's text output into summaries ([`parse_fetch_output`],
//!   [`parse_push_output`], [`classify_pull`]) and recognise the failures worth explaining
//!   ([`explain_network_error`], [`push_problem`]).
//! * Small helpers cover conflict listing and aborting a half-done merge/rebase.

use std::path::{Path, PathBuf};

use super::repo::Operation;
use super::GitCommand;

// ------------------------------------------------------------------ names ---

/// Remote names: anything git accepts as one argument, minus whitespace, control characters,
/// `:` (looks like a URL / refspec) and a leading `-`.
pub fn validate_remote_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Choose a remote".into());
    }
    if name.starts_with('-') {
        return Err("Invalid remote name: must not start with '-'".into());
    }
    if name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Invalid remote name: contains whitespace or control characters".into());
    }
    if name.contains(':') {
        return Err("Invalid remote name: contains ':'".into());
    }
    Ok(())
}

/// Branch name rules of `git check-ref-format --branch`, checked locally so the dialog can
/// react while typing.
pub fn validate_branch_name(name: &str) -> Result<(), String> {
    let bad = |why: &str| Err(format!("Invalid branch name '{name}': {why}"));
    if name.is_empty() {
        return Err("Enter a branch name".into());
    }
    if name.starts_with('-') {
        return bad("must not start with '-'");
    }
    if name == "@" {
        return bad("'@' alone is reserved");
    }
    if name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return bad("contains whitespace or control characters");
    }
    if let Some(c) = name.chars().find(|c| "~^:?*[\\".contains(*c)) {
        return bad(&format!("contains '{c}'"));
    }
    if name.contains("..") || name.contains("@{") || name.contains("//") {
        return bad("contains '..', '@{' or '//'");
    }
    if name.ends_with('/') || name.ends_with('.') {
        return bad("must not end with '/' or '.'");
    }
    if name
        .split('/')
        .any(|p| p.starts_with('.') || p.ends_with(".lock"))
    {
        return bad("a path component starts with '.' or ends with '.lock'");
    }
    Ok(())
}

/// A fetch refspec / branch given by the user: `branch`, `+src:dst`, `refs/heads/*:refs/...`.
pub fn validate_refspec(spec: &str) -> Result<(), String> {
    if spec.is_empty() {
        return Err("Empty refspec".into());
    }
    if spec.starts_with('-') {
        return Err("Invalid refspec: must not start with '-'".into());
    }
    if spec.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Invalid refspec: contains whitespace or control characters".into());
    }
    Ok(())
}

fn cmd(cwd: &Path, args: Vec<String>) -> GitCommand {
    GitCommand::new(args).cwd(cwd)
}

// ------------------------------------------------------------------ fetch ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchTarget {
    /// `git fetch --all`.
    All,
    Remote(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TagMode {
    /// git's default (tags pointing into fetched history).
    #[default]
    Default,
    /// `--tags`: every tag.
    All,
    /// `--no-tags`.
    None,
}

#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub cwd: PathBuf,
    pub target: FetchTarget,
    pub prune: bool,
    pub tags: TagMode,
    /// Optional branch / refspec; only with a single remote.
    pub refspec: String,
}

pub fn fetch_command(o: &FetchOptions) -> Result<GitCommand, String> {
    let mut a: Vec<String> = vec!["fetch".into(), "--progress".into()];
    if o.prune {
        a.push("--prune".into());
    }
    match o.tags {
        TagMode::Default => {}
        TagMode::All => a.push("--tags".into()),
        TagMode::None => a.push("--no-tags".into()),
    }
    let spec = o.refspec.trim();
    match &o.target {
        FetchTarget::All => {
            if !spec.is_empty() {
                return Err("A branch or refspec needs a single remote, not 'all remotes'".into());
            }
            a.push("--all".into());
        }
        FetchTarget::Remote(r) => {
            validate_remote_name(r)?;
            a.extend(["--end-of-options".into(), r.clone()]);
            if !spec.is_empty() {
                validate_refspec(spec)?;
                a.push(spec.to_string());
            }
        }
    }
    Ok(cmd(&o.cwd, a))
}

// ------------------------------------------------------------------- pull ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PullMode {
    #[default]
    Merge,
    Rebase,
    FastForwardOnly,
}

impl PullMode {
    /// From two independent switches; rebase and ff-only exclude each other.
    pub fn from_flags(rebase: bool, ff_only: bool) -> Result<Self, String> {
        match (rebase, ff_only) {
            (true, true) => Err("'Rebase' and 'Fast-forward only' cannot be combined".into()),
            (true, false) => Ok(Self::Rebase),
            (false, true) => Ok(Self::FastForwardOnly),
            (false, false) => Ok(Self::Merge),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PullOptions {
    pub cwd: PathBuf,
    /// Empty: the configured upstream (needs an empty `branch` too).
    pub remote: String,
    /// Remote branch; empty = the upstream branch of the current branch.
    pub branch: String,
    pub mode: PullMode,
    pub autostash: bool,
    pub prune: bool,
    /// `--tags`.
    pub tags: bool,
    pub detached: bool,
}

pub fn pull_command(o: &PullOptions) -> Result<GitCommand, String> {
    if o.detached {
        return Err("HEAD is detached: check out a branch before pulling".into());
    }
    let remote = o.remote.trim();
    let branch = o.branch.trim();
    if remote.is_empty() && !branch.is_empty() {
        return Err("Choose the remote of the branch to pull".into());
    }
    let mut a: Vec<String> = vec!["pull".into(), "--progress".into()];
    match o.mode {
        PullMode::Merge => a.push("--no-rebase".into()),
        PullMode::Rebase => a.push("--rebase".into()),
        PullMode::FastForwardOnly => a.extend(["--no-rebase".into(), "--ff-only".into()]),
    }
    a.push(if o.autostash {
        "--autostash".into()
    } else {
        "--no-autostash".into()
    });
    if o.prune {
        a.push("--prune".into());
    }
    if o.tags {
        a.push("--tags".into());
    }
    if !remote.is_empty() {
        validate_remote_name(remote)?;
        a.extend(["--end-of-options".into(), remote.to_string()]);
        if !branch.is_empty() {
            validate_refspec(branch)?;
            a.push(branch.to_string());
        }
    }
    Ok(cmd(&o.cwd, a))
}

/// What a pull did, from its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullOutcome {
    UpToDate,
    FastForward,
    Merged,
    Rebased,
    /// Merge/rebase stopped on conflicts (also: applying the autostash conflicted).
    Conflict,
    /// Local changes block the merge/rebase (autostash off).
    DirtyTree,
    NoUpstream,
    /// Branches diverged and git was told not to pick merge or rebase (ff-only).
    Diverged,
    /// Finished, nothing recognisable in the output.
    Done,
}

pub fn classify_pull(log: &str) -> PullOutcome {
    let has = |s: &str| log.contains(s);
    if has("CONFLICT (")
        || has("Automatic merge failed")
        || has("Resolve all conflicts manually")
        || has("could not apply")
        || has("Could not apply")
        || has("Applying autostash resulted in conflicts")
    {
        PullOutcome::Conflict
    } else if has("would be overwritten by merge")
        || has("would be overwritten by checkout")
        || has("Please commit your changes or stash them")
        || has("You have unstaged changes")
        || has("Your index contains uncommitted changes")
        || has("cannot pull with rebase")
        || has("cannot rebase:")
    {
        PullOutcome::DirtyTree
    } else if has("There is no tracking information")
        || has("no tracking information")
        || has("has no upstream branch")
    {
        PullOutcome::NoUpstream
    } else if has("Not possible to fast-forward")
        || has("divergent branches")
        || has("Need to specify how to reconcile")
    {
        PullOutcome::Diverged
    } else if has("Already up to date")
        || has("Already up-to-date")
        || (has("is up to date.") && has("Current branch"))
    {
        PullOutcome::UpToDate
    } else if has("Successfully rebased") {
        PullOutcome::Rebased
    } else if has("Merge made by") {
        PullOutcome::Merged
    } else if has("Fast-forward") || has("\nUpdating ") || log.starts_with("Updating ") {
        PullOutcome::FastForward
    } else {
        PullOutcome::Done
    }
}

impl PullOutcome {
    /// One-line status text.
    pub fn headline(self) -> &'static str {
        match self {
            Self::UpToDate => "Already up to date",
            Self::FastForward => "Fast-forwarded to the remote state",
            Self::Merged => "Merged the remote changes (merge commit created)",
            Self::Rebased => "Rebased your commits onto the remote state",
            Self::Conflict => "Conflicts: resolve them to finish",
            Self::DirtyTree => "Local changes are in the way",
            Self::NoUpstream => "The current branch has no upstream",
            Self::Diverged => "Local and remote have diverged",
            Self::Done => "Pull finished",
        }
    }
}

/// Parse `git diff --name-only --diff-filter=U -z` (repository-relative paths).
pub fn parse_conflicted_files(out: &[u8]) -> Vec<String> {
    out.split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

pub fn conflicted_files_command(cwd: &Path) -> GitCommand {
    GitCommand::new(["diff", "--name-only", "--diff-filter=U", "-z"]).cwd(cwd)
}

/// `merge --abort` / `rebase --abort` for the half-done operation; `None` for operations a
/// pull cannot leave behind.
pub fn abort_command(cwd: &Path, op: Operation) -> Option<GitCommand> {
    let a = match op {
        Operation::Merge => ["merge", "--abort"],
        Operation::Rebase => ["rebase", "--abort"],
        _ => return None,
    };
    Some(GitCommand::new(a).cwd(cwd))
}

/// `git config --get branch.<b>.remote` / `.merge`, to preselect remote and branch.
pub fn upstream_config_command(cwd: &Path, branch: &str, key: &str) -> GitCommand {
    GitCommand::new(["config", "--get", &format!("branch.{branch}.{key}")]).cwd(cwd)
}

/// `rev-list --left-right --count <local>...<remote>/<branch>` for ahead/behind (parse with
/// `repo::parse_left_right_count`). Fails when the remote-tracking branch does not exist.
pub fn ahead_behind_command(cwd: &Path, local: &str, remote: &str, branch: &str) -> GitCommand {
    GitCommand::new([
        "rev-list".to_string(),
        "--left-right".into(),
        "--count".into(),
        format!("refs/heads/{local}...refs/remotes/{remote}/{branch}"),
    ])
    .cwd(cwd)
}

// ------------------------------------------------------------------- push ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PushTags {
    #[default]
    None,
    /// `--follow-tags`: annotated tags that point into the pushed history.
    Follow,
    /// `--tags`: every tag.
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForceMode {
    #[default]
    None,
    /// `--force-with-lease`: refuses when the remote branch moved since the last fetch.
    WithLease,
    /// Plain `--force`; the dialog must have asked for an extra confirmation.
    Force { confirmed: bool },
}

#[derive(Debug, Clone)]
pub struct PushOptions {
    pub cwd: PathBuf,
    /// Local branch; empty only when pushing tags alone.
    pub local: String,
    pub remote: String,
    /// Remote branch; empty = same name as `local`.
    pub remote_branch: String,
    pub set_upstream: bool,
    pub tags: PushTags,
    pub force: ForceMode,
    pub dry_run: bool,
    /// Delete `remote_branch` on the remote instead of pushing.
    pub delete: bool,
    pub detached: bool,
}

impl PushOptions {
    pub fn target_branch(&self) -> &str {
        let rb = self.remote_branch.trim();
        if rb.is_empty() {
            self.local.trim()
        } else {
            rb
        }
    }
}

pub fn push_command(o: &PushOptions) -> Result<GitCommand, String> {
    let remote = o.remote.trim();
    validate_remote_name(remote)?;
    let local = o.local.trim();
    let mut a: Vec<String> = vec!["push".into(), "--progress".into()];
    if o.dry_run {
        a.push("--dry-run".into());
    }
    if o.delete {
        let target = o.target_branch();
        validate_branch_name(target)?;
        if o.set_upstream {
            return Err("'Set upstream' makes no sense when deleting a remote branch".into());
        }
        if o.force != ForceMode::None || o.tags != PushTags::None {
            return Err("Force and tag options do not apply when deleting a remote branch".into());
        }
        a.extend([
            "--delete".into(),
            "--end-of-options".into(),
            remote.to_string(),
            format!("refs/heads/{target}"),
        ]);
        return Ok(cmd(&o.cwd, a));
    }
    match o.force {
        ForceMode::None => {}
        ForceMode::WithLease => a.push("--force-with-lease".into()),
        ForceMode::Force { confirmed: true } => a.push("--force".into()),
        ForceMode::Force { confirmed: false } => {
            return Err("Plain --force needs the extra confirmation".into())
        }
    }
    match o.tags {
        PushTags::None => {}
        PushTags::Follow => a.push("--follow-tags".into()),
        PushTags::All => a.push("--tags".into()),
    }
    if local.is_empty() {
        if o.tags == PushTags::None {
            return Err(if o.detached {
                "HEAD is detached: check out (or create) a branch before pushing".into()
            } else {
                "Choose the branch to push".to_string()
            });
        }
        // Tags only.
        if o.set_upstream {
            return Err("'Set upstream' needs a branch".into());
        }
        a.extend(["--end-of-options".into(), remote.to_string()]);
        return Ok(cmd(&o.cwd, a));
    }
    validate_branch_name(local)?;
    let target = o.target_branch();
    validate_branch_name(target)?;
    if o.set_upstream {
        a.push("--set-upstream".into());
    }
    a.extend([
        "--end-of-options".into(),
        remote.to_string(),
        format!("refs/heads/{local}:refs/heads/{target}"),
    ]);
    Ok(cmd(&o.cwd, a))
}

// ---------------------------------------------------------------- parsers ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefChange {
    NewBranch,
    NewTag,
    NewRef,
    /// Fast-forward `a..b`.
    Updated,
    /// Forced update `a...b`.
    Forced,
    Pruned,
    TagUpdated,
    Rejected,
    UpToDate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    pub change: RefChange,
    /// Source ref as shown by git (`main`, `v1`, `(none)`).
    pub from: String,
    /// Destination ref (`origin/main`); empty for deletions on push.
    pub to: String,
    /// `abc123..def456` for updates, else empty.
    pub range: String,
    /// The text in parentheses (`non-fast-forward`, `forced update`), else empty.
    pub note: String,
}

impl RefUpdate {
    fn describe(&self) -> String {
        let name = if self.to.is_empty() {
            &self.from
        } else {
            &self.to
        };
        let what = match self.change {
            RefChange::NewBranch => "new branch",
            RefChange::NewTag => "new tag",
            RefChange::NewRef => "new ref",
            RefChange::Updated => "updated",
            RefChange::Forced => "forced update",
            RefChange::Pruned => "deleted",
            RefChange::TagUpdated => "tag updated",
            RefChange::Rejected => "rejected",
            RefChange::UpToDate => "up to date",
        };
        let mut s = format!("{what}: {name}");
        if !self.range.is_empty() {
            s.push_str(&format!("  ({})", self.range));
        }
        if !self.note.is_empty() {
            s.push_str(&format!("  [{}]", self.note));
        }
        s
    }
}

/// Parse one ref line of fetch/push output (` * [new branch]  a -> origin/a`).
pub fn parse_ref_line(line: &str) -> Option<RefUpdate> {
    let rest = line.strip_prefix(' ')?;
    let mut ch = rest.chars();
    let flag = ch.next()?;
    let body = rest[flag.len_utf8()..].strip_prefix(' ')?.trim_start();
    let (summary, tail) = if body.starts_with('[') {
        let end = body.find(']')?;
        (&body[..=end], body[end + 1..].trim())
    } else {
        let end = body.find(char::is_whitespace)?;
        (&body[..end], body[end..].trim())
    };
    let range = if summary.starts_with('[') {
        ""
    } else if summary.contains("..") {
        summary
    } else {
        return None;
    };
    let change = match (flag, summary) {
        ('*', "[new tag]") => RefChange::NewTag,
        ('*', "[new branch]") => RefChange::NewBranch,
        ('*', _) => RefChange::NewRef,
        (' ', _) if !range.is_empty() => RefChange::Updated,
        ('+', _) => RefChange::Forced,
        ('-', _) => RefChange::Pruned,
        ('t', _) => RefChange::TagUpdated,
        ('!', _) => RefChange::Rejected,
        ('=', _) => RefChange::UpToDate,
        _ => return None,
    };
    let (refs, note) = match tail.rfind(" (") {
        Some(i) if tail.ends_with(')') => (&tail[..i], tail[i + 2..tail.len() - 1].to_string()),
        _ => (tail, String::new()),
    };
    let (from, to) = match refs.split_once(" -> ") {
        Some((f, t)) => (f.trim().to_string(), t.trim().to_string()),
        None => (refs.trim().to_string(), String::new()),
    };
    if from.is_empty() {
        return None;
    }
    Some(RefUpdate {
        change,
        from,
        to,
        range: range.to_string(),
        note,
    })
}

fn parse_ref_lines(log: &str) -> Vec<RefUpdate> {
    log.lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter_map(parse_ref_line)
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchSummary {
    pub updates: Vec<RefUpdate>,
}

impl FetchSummary {
    fn count(&self, f: impl Fn(RefChange) -> bool) -> usize {
        self.updates.iter().filter(|u| f(u.change)).count()
    }
    pub fn new_branches(&self) -> usize {
        self.count(|c| c == RefChange::NewBranch || c == RefChange::NewRef)
    }
    pub fn new_tags(&self) -> usize {
        self.count(|c| c == RefChange::NewTag)
    }
    pub fn updated(&self) -> usize {
        self.count(|c| {
            matches!(
                c,
                RefChange::Updated | RefChange::Forced | RefChange::TagUpdated
            )
        })
    }
    pub fn pruned(&self) -> usize {
        self.count(|c| c == RefChange::Pruned)
    }
    pub fn rejected(&self) -> usize {
        self.count(|c| c == RefChange::Rejected)
    }
    /// Nothing changed (ignoring "up to date" lines).
    pub fn is_empty(&self) -> bool {
        self.updates.iter().all(|u| u.change == RefChange::UpToDate)
    }
    /// `2 new branches, 1 updated, 1 pruned` / `Already up to date`.
    pub fn headline(&self) -> String {
        if self.is_empty() {
            return "Already up to date".into();
        }
        let mut parts = Vec::new();
        let plural =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let n = self.new_branches();
        if n > 0 {
            parts.push(plural(n, "new branch", "new branches"));
        }
        let n = self.new_tags();
        if n > 0 {
            parts.push(plural(n, "new tag", "new tags"));
        }
        let n = self.updated();
        if n > 0 {
            parts.push(format!("{n} updated"));
        }
        let n = self.pruned();
        if n > 0 {
            parts.push(format!("{n} pruned"));
        }
        let n = self.rejected();
        if n > 0 {
            parts.push(format!("{n} rejected"));
        }
        parts.join(", ")
    }
    /// One line per changed ref.
    pub fn details(&self) -> String {
        self.updates
            .iter()
            .filter(|u| u.change != RefChange::UpToDate)
            .map(RefUpdate::describe)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub fn parse_fetch_output(log: &str) -> FetchSummary {
    FetchSummary {
        updates: parse_ref_lines(log),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushSummary {
    pub updates: Vec<RefUpdate>,
    /// `Everything up-to-date`.
    pub up_to_date: bool,
}

impl PushSummary {
    pub fn rejected(&self) -> Vec<&RefUpdate> {
        self.updates
            .iter()
            .filter(|u| u.change == RefChange::Rejected)
            .collect()
    }
    pub fn headline(&self) -> String {
        if self.up_to_date && self.updates.iter().all(|u| u.change == RefChange::UpToDate) {
            return "Everything up to date".into();
        }
        let n = |f: fn(RefChange) -> bool| self.updates.iter().filter(|u| f(u.change)).count();
        let mut parts = Vec::new();
        let c = n(|c| matches!(c, RefChange::NewBranch | RefChange::NewRef));
        if c > 0 {
            parts.push(format!("{c} new branch{}", if c == 1 { "" } else { "es" }));
        }
        let c = n(|c| c == RefChange::NewTag);
        if c > 0 {
            parts.push(format!("{c} new tag{}", if c == 1 { "" } else { "s" }));
        }
        let c = n(|c| {
            matches!(
                c,
                RefChange::Updated | RefChange::Forced | RefChange::TagUpdated
            )
        });
        if c > 0 {
            parts.push(format!("{c} updated"));
        }
        let c = n(|c| c == RefChange::Pruned);
        if c > 0 {
            parts.push(format!("{c} deleted"));
        }
        let c = n(|c| c == RefChange::Rejected);
        if c > 0 {
            parts.push(format!("{c} rejected"));
        }
        if parts.is_empty() {
            "Pushed".into()
        } else {
            parts.join(", ")
        }
    }
    pub fn details(&self) -> String {
        self.updates
            .iter()
            .filter(|u| u.change != RefChange::UpToDate)
            .map(RefUpdate::describe)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub fn parse_push_output(log: &str) -> PushSummary {
    PushSummary {
        updates: parse_ref_lines(log),
        up_to_date: log.contains("Everything up-to-date"),
    }
}

/// Why a push failed, when the output says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushProblem {
    /// The remote has commits the local branch lacks (`non-fast-forward` / `fetch first`).
    NonFastForward,
    /// `--force-with-lease` refused: the remote branch changed since the last fetch.
    StaleLease,
    /// The remote's hooks / protection refused the update.
    RemoteRejected(String),
}

pub fn push_problem(log: &str) -> Option<PushProblem> {
    let sum = parse_push_output(log);
    let rej = sum.rejected();
    for u in &rej {
        if u.note.contains("stale info") {
            return Some(PushProblem::StaleLease);
        }
    }
    for u in &rej {
        if u.note.contains("non-fast-forward")
            || u.note.contains("fetch first")
            || u.note.contains("already exists")
        {
            return Some(PushProblem::NonFastForward);
        }
    }
    if log.contains("[rejected]") && log.contains("Updates were rejected") {
        return Some(PushProblem::NonFastForward);
    }
    rej.iter()
        .find(|u| u.note.contains("remote rejected") || u.from.contains("remote rejected"))
        .map(|u| PushProblem::RemoteRejected(u.note.clone()))
        .or_else(|| {
            log.lines()
                .find(|l| l.contains("[remote rejected]"))
                .map(|l| PushProblem::RemoteRejected(l.trim().to_string()))
        })
}

impl PushProblem {
    pub fn explanation(&self) -> String {
        match self {
            Self::NonFastForward => "The push was rejected because the remote branch has commits \
                that you do not have locally (non-fast-forward).\n\nPull (or fetch and merge/rebase) \
                first, then push again. Force-pushing would overwrite the remote commits."
                .into(),
            Self::StaleLease => "Force-with-lease refused: the remote branch changed since you \
                last fetched it, so overwriting it could destroy someone else's work.\n\nFetch, \
                look at what changed, and push again if you still want to overwrite it."
                .into(),
            Self::RemoteRejected(why) => format!(
                "The remote refused the update ({why}). This is usually a server-side hook or \
                 branch protection; nothing is wrong with your local repository."
            ),
        }
    }
}

/// Friendly text for common network / authentication failures in any fetch/pull/push log.
pub fn explain_network_error(log: &str) -> Option<String> {
    let has = |s: &str| log.contains(s);
    Some(if super::credentials::credentials_cancelled(log) {
        "Cancelled: no credentials were entered.".to_string()
    } else if has("Authentication failed") || has("could not read Username") {
        "Authentication failed: check the user name and password / access token.".to_string()
    } else if has("Permission denied (publickey") {
        "SSH authentication failed (permission denied): check that your key is loaded and is \
         authorised for this repository."
            .into()
    } else if has("Host key verification failed") {
        "SSH host key verification failed: the host is unknown or its key changed.".into()
    } else if has("Could not resolve host") || has("Could not resolve hostname") {
        "The host name could not be resolved: check the URL and your network connection.".into()
    } else if has("Connection timed out") || has("Connection refused") {
        "Could not connect to the server: check the URL and your network connection.".into()
    } else if has("does not appear to be a git repository") || has("Repository not found") {
        "The remote repository was not found: check the remote's URL.".into()
    } else if has("couldn't find remote ref") {
        "The remote does not have that branch or ref.".into()
    } else {
        return None;
    })
}

// ------------------------------------------------------------------ tests ---

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::repo::{self, parse_left_right_count};
    use crate::git::testutil::TestRepo;
    use crate::git::{GitOutput, GitService};

    fn args(c: &GitCommand) -> Vec<String> {
        c.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn fopts() -> FetchOptions {
        FetchOptions {
            cwd: PathBuf::from("/r"),
            target: FetchTarget::Remote("origin".into()),
            prune: false,
            tags: TagMode::Default,
            refspec: String::new(),
        }
    }

    fn popts() -> PullOptions {
        PullOptions {
            cwd: PathBuf::from("/r"),
            remote: "origin".into(),
            branch: "main".into(),
            mode: PullMode::Merge,
            autostash: false,
            prune: false,
            tags: false,
            detached: false,
        }
    }

    fn pushopts() -> PushOptions {
        PushOptions {
            cwd: PathBuf::from("/r"),
            local: "main".into(),
            remote: "origin".into(),
            remote_branch: String::new(),
            set_upstream: false,
            tags: PushTags::None,
            force: ForceMode::None,
            dry_run: false,
            delete: false,
            detached: false,
        }
    }

    #[test]
    fn name_validation() {
        assert!(validate_remote_name("origin").is_ok());
        assert!(validate_remote_name("my-fork.v2/é#1").is_ok());
        for bad in ["", "-x", "a b", "a\tb", "a:b"] {
            assert!(validate_remote_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_branch_name("feature/x-1").is_ok());
        for bad in [
            "",
            "-x",
            "@",
            "a b",
            "a..b",
            "a~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "a[",
            "a\\b",
            "a@{u",
            "a//b",
            "a/",
            "a.",
            ".a",
            "a/.b",
            "a.lock",
            "x/a.lock/y",
        ] {
            assert!(validate_branch_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_refspec("+refs/heads/*:refs/remotes/o/*").is_ok());
        assert!(validate_refspec("-x").is_err());
        assert!(validate_refspec("a b").is_err());
    }

    #[test]
    fn fetch_builder() {
        assert_eq!(
            args(&fetch_command(&fopts()).unwrap()),
            ["fetch", "--progress", "--end-of-options", "origin"]
        );
        let o = FetchOptions {
            prune: true,
            tags: TagMode::All,
            refspec: " main ".into(),
            ..fopts()
        };
        assert_eq!(
            args(&fetch_command(&o).unwrap()),
            [
                "fetch",
                "--progress",
                "--prune",
                "--tags",
                "--end-of-options",
                "origin",
                "main"
            ]
        );
        let o = FetchOptions {
            target: FetchTarget::All,
            tags: TagMode::None,
            ..fopts()
        };
        assert_eq!(
            args(&fetch_command(&o).unwrap()),
            ["fetch", "--progress", "--no-tags", "--all"]
        );
        let o = FetchOptions {
            target: FetchTarget::All,
            refspec: "main".into(),
            ..fopts()
        };
        assert!(fetch_command(&o).is_err());
        let o = FetchOptions {
            target: FetchTarget::Remote("-evil".into()),
            ..fopts()
        };
        assert!(fetch_command(&o).is_err());
        let o = FetchOptions {
            refspec: "--upload-pack=x".into(),
            ..fopts()
        };
        assert!(fetch_command(&o).is_err());
    }

    #[test]
    fn pull_builder() {
        assert_eq!(
            args(&pull_command(&popts()).unwrap()),
            [
                "pull",
                "--progress",
                "--no-rebase",
                "--no-autostash",
                "--end-of-options",
                "origin",
                "main"
            ]
        );
        let o = PullOptions {
            mode: PullMode::Rebase,
            autostash: true,
            prune: true,
            tags: true,
            ..popts()
        };
        assert_eq!(
            args(&pull_command(&o).unwrap()),
            [
                "pull",
                "--progress",
                "--rebase",
                "--autostash",
                "--prune",
                "--tags",
                "--end-of-options",
                "origin",
                "main"
            ]
        );
        let o = PullOptions {
            mode: PullMode::FastForwardOnly,
            remote: String::new(),
            branch: String::new(),
            ..popts()
        };
        assert_eq!(
            args(&pull_command(&o).unwrap()),
            [
                "pull",
                "--progress",
                "--no-rebase",
                "--ff-only",
                "--no-autostash"
            ]
        );
        // branch without remote, detached HEAD, odd names
        let o = PullOptions {
            remote: String::new(),
            ..popts()
        };
        assert!(pull_command(&o).is_err());
        let o = PullOptions {
            detached: true,
            ..popts()
        };
        assert!(pull_command(&o).unwrap_err().contains("detached"));
        let o = PullOptions {
            remote: "--upload-pack=x".into(),
            ..popts()
        };
        assert!(pull_command(&o).is_err());
        assert!(PullMode::from_flags(true, true).is_err());
        assert_eq!(PullMode::from_flags(true, false), Ok(PullMode::Rebase));
        assert_eq!(
            PullMode::from_flags(false, true),
            Ok(PullMode::FastForwardOnly)
        );
        assert_eq!(PullMode::from_flags(false, false), Ok(PullMode::Merge));
    }

    #[test]
    fn push_builder() {
        let a = |o: &PushOptions| args(&push_command(o).unwrap());
        assert_eq!(
            a(&pushopts()),
            [
                "push",
                "--progress",
                "--end-of-options",
                "origin",
                "refs/heads/main:refs/heads/main"
            ]
        );
        let o = PushOptions {
            set_upstream: true,
            remote_branch: "topic/x".into(),
            local: "feat".into(),
            tags: PushTags::Follow,
            force: ForceMode::WithLease,
            dry_run: true,
            ..pushopts()
        };
        assert_eq!(
            a(&o),
            [
                "push",
                "--progress",
                "--dry-run",
                "--force-with-lease",
                "--follow-tags",
                "--set-upstream",
                "--end-of-options",
                "origin",
                "refs/heads/feat:refs/heads/topic/x"
            ]
        );
        let o = PushOptions {
            force: ForceMode::Force { confirmed: true },
            tags: PushTags::All,
            ..pushopts()
        };
        assert!(a(&o).contains(&"--force".to_string()) && a(&o).contains(&"--tags".to_string()));
        let o = PushOptions {
            force: ForceMode::Force { confirmed: false },
            ..pushopts()
        };
        assert!(push_command(&o).unwrap_err().contains("confirmation"));
    }

    #[test]
    fn push_builder_edge_cases() {
        // delete
        let o = PushOptions {
            delete: true,
            remote_branch: "old".into(),
            ..pushopts()
        };
        assert_eq!(
            args(&push_command(&o).unwrap()),
            [
                "push",
                "--progress",
                "--delete",
                "--end-of-options",
                "origin",
                "refs/heads/old"
            ]
        );
        let o = PushOptions {
            delete: true,
            set_upstream: true,
            ..pushopts()
        };
        assert!(push_command(&o).is_err());
        let o = PushOptions {
            delete: true,
            force: ForceMode::WithLease,
            ..pushopts()
        };
        assert!(push_command(&o).is_err());
        // detached HEAD
        let o = PushOptions {
            local: String::new(),
            detached: true,
            ..pushopts()
        };
        assert!(push_command(&o).unwrap_err().contains("detached"));
        let o = PushOptions {
            local: String::new(),
            ..pushopts()
        };
        assert!(push_command(&o).is_err());
        // tags only
        let o = PushOptions {
            local: String::new(),
            tags: PushTags::All,
            ..pushopts()
        };
        assert_eq!(
            args(&push_command(&o).unwrap()),
            ["push", "--progress", "--tags", "--end-of-options", "origin"]
        );
        let o = PushOptions {
            local: String::new(),
            tags: PushTags::All,
            set_upstream: true,
            ..pushopts()
        };
        assert!(push_command(&o).is_err());
        // odd names
        for bad in ["-x", "a b", "a..b"] {
            let o = PushOptions {
                local: bad.into(),
                ..pushopts()
            };
            assert!(push_command(&o).is_err(), "{bad}");
            let o = PushOptions {
                remote_branch: bad.into(),
                ..pushopts()
            };
            assert!(push_command(&o).is_err(), "{bad}");
        }
        let o = PushOptions {
            remote: "-x".into(),
            ..pushopts()
        };
        assert!(push_command(&o).is_err());
        let o = PushOptions {
            remote: "wé ird#name".replace(' ', ""),
            ..pushopts()
        };
        assert!(push_command(&o).is_ok());
    }

    const FETCH_LOG: &str = "From /tmp/x/bare.git\n \
        * [new branch]      feat       -> origin/feat\n \
        * [new tag]         v1.0       -> v1.0\n   \
        1a2b3c4..5d6e7f8  main       -> origin/main\n + \
        1111111...2222222 dev        -> origin/dev  (forced update)\n - \
        [deleted]         (none)     -> origin/old\n t \
        [tag update]      v0         -> v0\n ! \
        [rejected]        x          -> y  (would clobber existing tag)\n";

    #[test]
    fn fetch_parser() {
        let s = parse_fetch_output(FETCH_LOG);
        assert_eq!(s.updates.len(), 7);
        assert_eq!(s.updates[0].change, RefChange::NewBranch);
        assert_eq!(s.updates[0].to, "origin/feat");
        assert_eq!(s.updates[1].change, RefChange::NewTag);
        assert_eq!(s.updates[2].change, RefChange::Updated);
        assert_eq!(s.updates[2].range, "1a2b3c4..5d6e7f8");
        assert_eq!(s.updates[3].change, RefChange::Forced);
        assert_eq!(s.updates[3].note, "forced update");
        assert_eq!(s.updates[4].change, RefChange::Pruned);
        assert_eq!(s.updates[4].to, "origin/old");
        assert_eq!(s.updates[5].change, RefChange::TagUpdated);
        assert_eq!(s.updates[6].change, RefChange::Rejected);
        assert_eq!(s.new_branches(), 1);
        assert_eq!(s.updated(), 3);
        assert_eq!(s.pruned(), 1);
        assert_eq!(
            s.headline(),
            "1 new branch, 1 new tag, 3 updated, 1 pruned, 1 rejected"
        );
        assert!(s.details().contains("new branch: origin/feat"));
        let e = parse_fetch_output("remote: Counting objects: 100% (5/5), done.\nFrom x\n");
        assert!(e.is_empty());
        assert_eq!(e.headline(), "Already up to date");
        assert!(parse_ref_line("Receiving objects:  45% (1/2)").is_none());
        assert!(parse_ref_line(" * garbage").is_none());
    }

    const PUSH_LOG: &str = "To /tmp/x/bare.git\n * [new branch]      main -> main\n \
        + abc1234...def5678 dev -> dev (forced update)\n - [deleted]         gone\n ! \
        [rejected]        feat -> feat (non-fast-forward)\nerror: failed to push some refs\n";

    #[test]
    fn push_parser_and_problems() {
        let s = parse_push_output(PUSH_LOG);
        assert_eq!(s.updates.len(), 4);
        assert_eq!(s.updates[2].change, RefChange::Pruned);
        assert_eq!(s.updates[2].from, "gone");
        assert_eq!(s.updates[2].to, "");
        assert_eq!(s.rejected().len(), 1);
        assert_eq!(
            s.headline(),
            "1 new branch, 1 updated, 1 deleted, 1 rejected"
        );
        assert_eq!(push_problem(PUSH_LOG), Some(PushProblem::NonFastForward));
        assert!(push_problem(PUSH_LOG)
            .unwrap()
            .explanation()
            .contains("Pull"));
        let fetch_first = " ! [rejected]        main -> main (fetch first)\n";
        assert_eq!(push_problem(fetch_first), Some(PushProblem::NonFastForward));
        let stale = " ! [rejected]        main -> main (stale info)\n";
        assert_eq!(push_problem(stale), Some(PushProblem::StaleLease));
        let hook = " ! [remote rejected] main -> main (pre-receive hook declined)\n";
        assert!(matches!(
            push_problem(hook),
            Some(PushProblem::RemoteRejected(_))
        ));
        assert_eq!(push_problem(" * [new branch] a -> a\n"), None);
        let up = parse_push_output("Everything up-to-date\n");
        assert!(up.up_to_date);
        assert_eq!(up.headline(), "Everything up to date");
    }

    #[test]
    fn pull_classifier() {
        use PullOutcome::*;
        let c = classify_pull;
        assert_eq!(c("Already up to date.\n"), UpToDate);
        assert_eq!(c("Current branch main is up to date.\n"), UpToDate);
        assert_eq!(c("Updating a..b\nFast-forward\n f | 1 +\n"), FastForward);
        assert_eq!(c("Merge made by the 'ort' strategy.\n"), Merged);
        assert_eq!(
            c("Successfully rebased and updated refs/heads/main.\n"),
            Rebased
        );
        assert_eq!(
            c("CONFLICT (content): Merge conflict in f\nAutomatic merge failed; fix conflicts"),
            Conflict
        );
        assert_eq!(c("error: could not apply abc... msg\n"), Conflict);
        assert_eq!(
            c("error: Your local changes to the following files would be overwritten by merge:\n"),
            DirtyTree
        );
        assert_eq!(
            c("error: cannot pull with rebase: You have unstaged changes.\n"),
            DirtyTree
        );
        assert_eq!(
            c("There is no tracking information for the current branch.\n"),
            NoUpstream
        );
        assert_eq!(
            c("fatal: Not possible to fast-forward, aborting.\n"),
            Diverged
        );
        assert_eq!(c("hint: You have divergent branches\n"), Diverged);
        assert_eq!(c("From x\n"), Done);
        assert!(PullOutcome::Conflict.headline().contains("Conflicts"));
    }

    #[test]
    fn network_errors() {
        let cancelled = format!(
            "{}\nfatal: could not read Username for 'https://h': terminal prompts disabled\nfatal: Authentication failed",
            super::super::credentials::ASKPASS_CANCEL_MARKER
        );
        let m = explain_network_error(&cancelled).unwrap();
        assert!(m.starts_with("Cancelled"), "{m}");
        assert!(
            explain_network_error("fatal: Authentication failed for 'x'")
                .unwrap()
                .contains("Authentication")
        );
        assert!(
            explain_network_error("git@h: Permission denied (publickey).")
                .unwrap()
                .contains("SSH")
        );
        assert!(explain_network_error("fatal: Could not resolve host: h")
            .unwrap()
            .contains("resolved"));
        assert!(explain_network_error("fatal: couldn't find remote ref zz")
            .unwrap()
            .contains("branch"));
        assert!(explain_network_error("all good").is_none());
    }

    #[test]
    fn small_builders_and_parsers() {
        assert_eq!(
            parse_conflicted_files(b"a.txt\0dir/b c.txt\0"),
            ["a.txt", "dir/b c.txt"]
        );
        assert!(parse_conflicted_files(b"").is_empty());
        let p = Path::new("/r");
        assert_eq!(
            args(&abort_command(p, Operation::Merge).unwrap()),
            ["merge", "--abort"]
        );
        assert_eq!(
            args(&abort_command(p, Operation::Rebase).unwrap()),
            ["rebase", "--abort"]
        );
        assert!(abort_command(p, Operation::CherryPick).is_none());
        assert_eq!(
            args(&ahead_behind_command(p, "a", "origin", "b")),
            [
                "rev-list",
                "--left-right",
                "--count",
                "refs/heads/a...refs/remotes/origin/b"
            ]
        );
    }

    // ---- integration: real git against a local bare "remote" -------------------

    fn run(r: &TestRepo, dir: &Path, c: GitCommand) -> GitOutput {
        let mut c = c.cwd(dir);
        for (k, v) in r.cmd_in(dir, &[]).env {
            c = c.env(k, v);
        }
        GitService::new().run(&c, None).unwrap()
    }

    /// Output text of a run, as the progress window's log would hold it.
    fn log(o: &GitOutput) -> String {
        format!("{}{}", o.stdout_str(), o.stderr_str())
    }

    struct World {
        /// Holds the base directory alive; `a` is its work tree.
        a: TestRepo,
        /// Second clone.
        b: PathBuf,
        _bare: TestRepo,
    }

    fn url_of(bare: &TestRepo) -> String {
        format!("file://{}", bare.path().display())
    }

    /// `a` with one commit pushed to the bare remote, `b` cloned from it.
    fn world() -> World {
        let bare = TestRepo::bare();
        let a = TestRepo::new();
        a.write("f.txt", "one\n");
        a.commit_all("one");
        a.git(&["remote", "add", "origin", &url_of(&bare)]);
        a.git(&["push", "-q", "-u", "origin", "main"]);
        let b = a.sibling("other");
        a.git_in(
            a.path(),
            &["clone", "-q", &url_of(&bare), b.to_str().unwrap()],
        );
        World { a, b, _bare: bare }
    }

    fn commit_in(w: &World, dir: &Path, file: &str, text: &str, msg: &str) {
        std::fs::write(dir.join(file), text).unwrap();
        w.a.git_in(dir, &["add", "-A"]);
        w.a.git_in(dir, &["commit", "-q", "-m", msg]);
    }

    #[test]
    fn it_fetch_new_commits_and_prune() {
        let w = world();
        // a pushes a new branch, a tag and a new commit on main
        w.a.git(&["switch", "-q", "-c", "feat"]);
        commit_in(&w, w.a.path(), "g.txt", "g\n", "feat commit");
        w.a.git(&["push", "-q", "origin", "feat"]);
        w.a.git(&["switch", "-q", "main"]);
        commit_in(&w, w.a.path(), "f.txt", "two\n", "two");
        w.a.git(&["tag", "-a", "-m", "rel", "v1"]);
        w.a.git(&["push", "-q", "origin", "main", "v1"]);

        let o = FetchOptions {
            cwd: w.b.clone(),
            ..fopts()
        };
        let out = run(&w.a, &w.b, fetch_command(&o).unwrap());
        assert!(out.success(), "{}", log(&out));
        let s = parse_fetch_output(&log(&out));
        assert_eq!(s.new_branches(), 1, "{s:?}");
        assert_eq!(s.new_tags(), 1, "{s:?}");
        assert_eq!(s.updated(), 1, "{s:?}");
        assert!(w.a.git_in(&w.b, &["branch", "-r"]).contains("origin/feat"));

        // nothing new
        let out = run(&w.a, &w.b, fetch_command(&o).unwrap());
        assert!(parse_fetch_output(&log(&out)).is_empty());

        // delete on the remote, fetch with prune
        w.a.git(&["push", "-q", "origin", "--delete", "feat"]);
        let out = run(&w.a, &w.b, fetch_command(&o).unwrap());
        assert_eq!(parse_fetch_output(&log(&out)).pruned(), 0);
        let o = FetchOptions { prune: true, ..o };
        let out = run(&w.a, &w.b, fetch_command(&o).unwrap());
        let s = parse_fetch_output(&log(&out));
        assert_eq!(s.pruned(), 1, "{}", log(&out));
        assert!(!w.a.git_in(&w.b, &["branch", "-r"]).contains("origin/feat"));

        // --all and an explicit refspec
        let o = FetchOptions {
            target: FetchTarget::All,
            tags: TagMode::All,
            ..o
        };
        assert!(run(&w.a, &w.b, fetch_command(&o).unwrap()).success());
        let o = FetchOptions {
            refspec: "main".into(),
            tags: TagMode::None,
            cwd: w.b.clone(),
            target: FetchTarget::Remote("origin".into()),
            prune: false,
        };
        assert!(run(&w.a, &w.b, fetch_command(&o).unwrap()).success());
    }

    fn pull_in(w: &World, mode: PullMode, autostash: bool) -> GitOutput {
        let o = PullOptions {
            cwd: w.b.clone(),
            mode,
            autostash,
            ..popts()
        };
        run(&w.a, &w.b, pull_command(&o).unwrap())
    }

    #[test]
    fn it_pull_up_to_date_ff_merge_and_rebase() {
        let w = world();
        let out = pull_in(&w, PullMode::Merge, false);
        assert_eq!(
            classify_pull(&log(&out)),
            PullOutcome::UpToDate,
            "{}",
            log(&out)
        );

        // fast-forward
        commit_in(&w, w.a.path(), "f.txt", "two\n", "two");
        w.a.git(&["push", "-q"]);
        let out = pull_in(&w, PullMode::FastForwardOnly, false);
        assert!(out.success());
        assert_eq!(
            classify_pull(&log(&out)),
            PullOutcome::FastForward,
            "{}",
            log(&out)
        );

        // diverge: b has a local commit, a pushes another
        commit_in(&w, &w.b, "local.txt", "l\n", "local");
        commit_in(&w, w.a.path(), "remote.txt", "r\n", "remote");
        w.a.git(&["push", "-q"]);
        let out = pull_in(&w, PullMode::FastForwardOnly, false);
        assert!(!out.success());
        assert_eq!(
            classify_pull(&log(&out)),
            PullOutcome::Diverged,
            "{}",
            log(&out)
        );
        let out = pull_in(&w, PullMode::Merge, false);
        assert!(out.success(), "{}", log(&out));
        assert_eq!(
            classify_pull(&log(&out)),
            PullOutcome::Merged,
            "{}",
            log(&out)
        );

        // rebase: new local commit vs new remote commit
        commit_in(&w, &w.b, "local2.txt", "l\n", "local2");
        commit_in(&w, w.a.path(), "remote2.txt", "r\n", "remote2");
        w.a.git(&["push", "-q"]);
        let out = pull_in(&w, PullMode::Rebase, false);
        assert!(out.success(), "{}", log(&out));
        assert_eq!(
            classify_pull(&log(&out)),
            PullOutcome::Rebased,
            "{}",
            log(&out)
        );
        assert!(w
            .a
            .git_in(&w.b, &["log", "--format=%s", "-3"])
            .starts_with("local2"));
    }

    #[test]
    fn it_pull_conflicts_detect_and_abort() {
        let w = world();
        for (mode, op) in [
            (PullMode::Merge, Operation::Merge),
            (PullMode::Rebase, Operation::Rebase),
        ] {
            commit_in(&w, &w.b, "f.txt", &format!("local {op:?}\n"), "local edit");
            commit_in(
                &w,
                w.a.path(),
                "f.txt",
                &format!("remote {op:?}\n"),
                "remote edit",
            );
            w.a.git(&["push", "-q"]);
            let out = pull_in(&w, mode, false);
            assert!(!out.success());
            assert_eq!(
                classify_pull(&log(&out)),
                PullOutcome::Conflict,
                "{}",
                log(&out)
            );
            let files = run(&w.a, &w.b, conflicted_files_command(&w.b));
            assert_eq!(parse_conflicted_files(&files.stdout), ["f.txt"]);
            let git_dir = w.b.join(".git");
            assert_eq!(repo::detect_operation(&git_dir), Some(op));
            let abort = abort_command(&w.b, op).unwrap();
            assert!(run(&w.a, &w.b, abort).success());
            assert_eq!(repo::detect_operation(&git_dir), None);
            // drop the local commit so the next round starts from the remote state
            w.a.git_in(&w.b, &["reset", "-q", "--hard", "origin/main"]);
        }
    }

    #[test]
    fn it_pull_dirty_tree_and_autostash() {
        let w = world();
        commit_in(&w, w.a.path(), "f.txt", "two\n", "two");
        w.a.git(&["push", "-q"]);
        std::fs::write(w.b.join("f.txt"), "dirty\n").unwrap();
        let out = pull_in(&w, PullMode::Merge, false);
        assert!(!out.success());
        assert_eq!(
            classify_pull(&log(&out)),
            PullOutcome::DirtyTree,
            "{}",
            log(&out)
        );
        // autostash cannot re-apply onto the same lines: conflict reported
        let out = pull_in(&w, PullMode::Merge, true);
        assert_eq!(
            classify_pull(&log(&out)),
            PullOutcome::Conflict,
            "{}",
            log(&out)
        );
        w.a.git_in(&w.b, &["reset", "-q", "--hard", "origin/main"]);

        // autostash with an unrelated dirty file works
        commit_in(&w, w.a.path(), "g.txt", "g\n", "g");
        w.a.git(&["push", "-q"]);
        std::fs::write(w.b.join("f.txt"), "dirty2\n").unwrap();
        let out = pull_in(&w, PullMode::Rebase, true);
        assert!(out.success(), "{}", log(&out));
        assert_eq!(
            std::fs::read_to_string(w.b.join("f.txt")).unwrap(),
            "dirty2\n"
        );
        assert!(w.b.join("g.txt").exists());
    }

    #[test]
    fn it_pull_without_upstream_and_odd_remote() {
        let w = world();
        w.a.git_in(&w.b, &["switch", "-q", "-c", "lonely"]);
        let o = PullOptions {
            cwd: w.b.clone(),
            remote: String::new(),
            branch: String::new(),
            ..popts()
        };
        let out = run(&w.a, &w.b, pull_command(&o).unwrap());
        assert_eq!(
            classify_pull(&log(&out)),
            PullOutcome::NoUpstream,
            "{}",
            log(&out)
        );
        // remote names with unusual characters still work as plain arguments
        w.a.git_in(&w.b, &["remote", "add", "up#stream/é", &url_of(&w._bare)]);
        let o = PullOptions {
            cwd: w.b.clone(),
            remote: "up#stream/é".into(),
            branch: "main".into(),
            ..popts()
        };
        let out = run(&w.a, &w.b, pull_command(&o).unwrap());
        assert!(out.success(), "{}", log(&out));
    }

    fn push_in(w: &World, o: PushOptions) -> GitOutput {
        run(&w.a, w.a.path(), push_command(&o).unwrap())
    }

    #[test]
    fn it_push_new_branch_with_upstream_and_dry_run() {
        let w = world();
        w.a.git(&["switch", "-q", "-c", "topic"]);
        commit_in(&w, w.a.path(), "t.txt", "t\n", "topic");
        let o = PushOptions {
            cwd: w.a.path().into(),
            local: "topic".into(),
            set_upstream: true,
            dry_run: true,
            ..pushopts()
        };
        let out = push_in(&w, o.clone());
        assert!(out.success(), "{}", log(&out));
        assert_eq!(
            parse_push_output(&log(&out)).updates[0].change,
            RefChange::NewBranch
        );
        assert!(!w
            .a
            .git(&["ls-remote", "--heads", "origin"])
            .contains("topic"));

        let o = PushOptions {
            dry_run: false,
            remote_branch: "renamed".into(),
            ..o
        };
        let out = push_in(&w, o);
        assert!(out.success(), "{}", log(&out));
        assert!(w
            .a
            .git(&["ls-remote", "--heads", "origin"])
            .contains("refs/heads/renamed"));
        assert_eq!(
            w.a.git(&["rev-parse", "--abbrev-ref", "topic@{u}"]).trim(),
            "origin/renamed"
        );
        let out = push_in(
            &w,
            PushOptions {
                cwd: w.a.path().into(),
                local: "topic".into(),
                remote_branch: "renamed".into(),
                ..pushopts()
            },
        );
        assert!(parse_push_output(&log(&out)).up_to_date);
    }

    #[test]
    fn it_push_rejected_force_with_lease_and_force() {
        let w = world();
        // b pushes first, so a is behind
        commit_in(&w, &w.b, "b.txt", "b\n", "from b");
        w.a.git_in(&w.b, &["push", "-q"]);
        commit_in(&w, w.a.path(), "a.txt", "a\n", "from a");
        let base = PushOptions {
            cwd: w.a.path().into(),
            ..pushopts()
        };
        let out = push_in(&w, base.clone());
        assert!(!out.success());
        assert_eq!(
            push_problem(&log(&out)),
            Some(PushProblem::NonFastForward),
            "{}",
            log(&out)
        );

        // lease with a stale view: a never fetched, but its tracking ref is up to date with the
        // *old* remote state, so the lease check passes and overwrites. Fetch first to make the
        // lease fail, which is the case the dialog warns about.
        w.a.git(&["fetch", "-q"]);
        let lease = PushOptions {
            force: ForceMode::WithLease,
            ..base.clone()
        };
        // Someone pushes again after our fetch.
        commit_in(&w, &w.b, "b2.txt", "b\n", "from b again");
        w.a.git_in(&w.b, &["push", "-q"]);
        let out = push_in(&w, lease.clone());
        assert!(!out.success());
        assert_eq!(
            push_problem(&log(&out)),
            Some(PushProblem::StaleLease),
            "{}",
            log(&out)
        );

        // after fetching the current state the lease is valid and the push goes through
        w.a.git(&["fetch", "-q"]);
        let out = push_in(&w, lease);
        assert!(out.success(), "{}", log(&out));
        let s = parse_push_output(&log(&out));
        assert_eq!(s.updates[0].change, RefChange::Forced, "{}", log(&out));

        // plain force overwrites without a fetch
        w.a.git_in(&w.b, &["fetch", "-q"]);
        w.a.git_in(&w.b, &["reset", "-q", "--hard", "origin/main"]);
        commit_in(&w, &w.b, "b3.txt", "b\n", "b3");
        w.a.git_in(&w.b, &["push", "-q"]);
        commit_in(&w, w.a.path(), "a2.txt", "a\n", "a2");
        let out = push_in(
            &w,
            PushOptions {
                force: ForceMode::Force { confirmed: true },
                ..base
            },
        );
        assert!(out.success(), "{}", log(&out));
    }

    #[test]
    fn it_push_delete_branch_and_tags() {
        let w = world();
        w.a.git(&["branch", "gone"]);
        w.a.git(&["push", "-q", "origin", "gone"]);
        assert!(w
            .a
            .git(&["ls-remote", "--heads", "origin"])
            .contains("gone"));
        let o = PushOptions {
            cwd: w.a.path().into(),
            local: String::new(),
            delete: true,
            remote_branch: "gone".into(),
            ..pushopts()
        };
        let out = push_in(&w, o);
        assert!(out.success(), "{}", log(&out));
        assert_eq!(
            parse_push_output(&log(&out)).updates[0].change,
            RefChange::Pruned
        );
        assert!(!w
            .a
            .git(&["ls-remote", "--heads", "origin"])
            .contains("gone"));

        // tags: a lightweight one needs --tags, an annotated one goes with --follow-tags
        w.a.git(&["tag", "light"]);
        w.a.git(&["tag", "-a", "-m", "m", "annot"]);
        let base = PushOptions {
            cwd: w.a.path().into(),
            ..pushopts()
        };
        let out = push_in(
            &w,
            PushOptions {
                tags: PushTags::Follow,
                ..base.clone()
            },
        );
        assert!(out.success(), "{}", log(&out));
        let tags = w.a.git(&["ls-remote", "--tags", "origin"]);
        assert!(tags.contains("annot") && !tags.contains("light"), "{tags}");
        let out = push_in(
            &w,
            PushOptions {
                local: String::new(),
                tags: PushTags::All,
                ..base
            },
        );
        assert!(out.success(), "{}", log(&out));
        assert!(w
            .a
            .git(&["ls-remote", "--tags", "origin"])
            .contains("light"));
        assert_eq!(
            parse_push_output(&log(&out)).updates[0].change,
            RefChange::NewTag
        );
    }

    #[test]
    fn it_ahead_behind_command() {
        let w = world();
        commit_in(&w, w.a.path(), "x.txt", "x\n", "x");
        let out = run(
            &w.a,
            w.a.path(),
            ahead_behind_command(w.a.path(), "main", "origin", "main"),
        );
        assert_eq!(parse_left_right_count(&out.stdout_str()), Some((1, 0)));
        let out = run(
            &w.a,
            w.a.path(),
            ahead_behind_command(w.a.path(), "main", "origin", "nope"),
        );
        assert!(!out.success());
        let out = run(
            &w.a,
            w.a.path(),
            upstream_config_command(w.a.path(), "main", "remote"),
        );
        assert_eq!(out.stdout_str().trim(), "origin");
    }
}
