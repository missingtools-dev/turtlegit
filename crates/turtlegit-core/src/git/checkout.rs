//! Switch / checkout, create branch, create tag and branch management planning (step 2.7).
//!
//! Pure, UI-free logic in front of the command builders of [`branch`] and [`tag`]:
//!
//! * [`check_ref_name`] / [`is_valid_branch_name`]: `git check-ref-format --branch` rules.
//! * [`resolve_target`] + [`SwitchSpec`] + [`switch_command`]: what the user picked
//!   (local branch, remote branch -> tracking local branch, tag/revision -> detached HEAD,
//!   optionally a new branch) and the `git switch` that does it.
//! * [`decide_dirty`] / [`DirtyDecision`]: working tree handling before a switch: which local
//!   changes would be overwritten by the target. [`switch_steps`] builds the (optional stash,
//!   switch, optional re-apply) step list for the progress window.
//! * [`create_branch_steps`], [`create_tag_command`], [`can_delete`], [`rename_check`]:
//!   validated builders for the branch dialog.
//! * [`load_repo_refs`]: everything the dialogs need in one blocking call (run on a worker).
//!
//! Names go through `--end-of-options` where git supports it and are validated not to start
//! with `-` everywhere else.

use std::path::Path;

use super::branch::{self, Branch};
use super::parse_status::{self, BranchHeader, ParsedStatus, StatusOptions};
use super::progress::GitStep;
use super::refpicker::{RefEntry, RefKind, RefPickerState};
use super::tag::{self, Tag};
use super::{GitCommand, GitError, GitService};
use crate::tasks::TaskContext;

// ---- ref name validation ----------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RefNameError {
    #[error("The name is empty")]
    Empty,
    #[error("The name must not start with '-'")]
    LeadingDash,
    #[error("'{0}' is not allowed as a name")]
    Reserved(String),
    #[error("The name must not contain '..'")]
    DoubleDot,
    #[error("The name must not contain '@{{'")]
    AtBrace,
    #[error("The name must not contain {0}")]
    BadChar(String),
    #[error("The name must not contain empty path parts ('//', leading or trailing '/')")]
    EmptyComponent,
    #[error("A part of the name must not start with '.'")]
    LeadingDot,
    #[error("A part of the name must not end with '.lock'")]
    LockSuffix,
    #[error("The name must not end with '.'")]
    TrailingDot,
}

/// Validate a branch (`branch == true`) or tag name following `git check-ref-format`.
pub fn check_ref_name(name: &str, branch: bool) -> Result<(), RefNameError> {
    if name.is_empty() {
        return Err(RefNameError::Empty);
    }
    if branch {
        if name.starts_with('-') {
            return Err(RefNameError::LeadingDash);
        }
        if name == "@" || name == "HEAD" {
            return Err(RefNameError::Reserved(name.to_string()));
        }
    }
    if name.contains("..") {
        return Err(RefNameError::DoubleDot);
    }
    if name.contains("@{") {
        return Err(RefNameError::AtBrace);
    }
    for c in name.chars() {
        let bad = match c {
            ' ' => Some("a space".to_string()),
            '~' | '^' | ':' | '?' | '*' | '[' | '\\' => Some(format!("'{c}'")),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => Some("control characters".to_string()),
            _ => None,
        };
        if let Some(b) = bad {
            return Err(RefNameError::BadChar(b));
        }
    }
    if name.ends_with('.') {
        return Err(RefNameError::TrailingDot);
    }
    for part in name.split('/') {
        if part.is_empty() {
            return Err(RefNameError::EmptyComponent);
        }
        if part.starts_with('.') {
            return Err(RefNameError::LeadingDot);
        }
        if part.ends_with(".lock") {
            return Err(RefNameError::LockSuffix);
        }
    }
    Ok(())
}

pub fn is_valid_branch_name(name: &str) -> bool {
    check_ref_name(name, true).is_ok()
}

pub fn is_valid_tag_name(name: &str) -> bool {
    check_ref_name(name, false).is_ok()
}

/// A revision typed by the user must not be mistaken for an option.
fn check_rev(rev: &str) -> Result<&str, String> {
    let r = rev.trim();
    if r.is_empty() {
        Err("Choose a branch, tag or revision".into())
    } else if r.starts_with('-') || r.contains('\0') {
        Err(format!("'{r}' is not a valid revision"))
    } else {
        Ok(r)
    }
}

// ---- repository snapshot for the dialogs ------------------------------------

/// Files with local modifications (including staged and untracked).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalChanges {
    pub paths: Vec<String>,
    /// An unresolved merge is in progress; git refuses to switch.
    pub unmerged: Vec<String>,
}

impl LocalChanges {
    pub fn from_status(st: &ParsedStatus) -> Self {
        let mut out = Self::default();
        for e in &st.entries {
            let p = e.clean_path().to_string_lossy().into_owned();
            if e.conflict.is_some() {
                out.unmerged.push(p.clone());
            }
            out.paths.push(p);
        }
        out
    }
    pub fn is_clean(&self) -> bool {
        self.paths.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
pub struct RepoRefs {
    pub head: BranchHeader,
    pub branches: Vec<Branch>,
    pub tags: Vec<Tag>,
    pub remotes: Vec<String>,
    pub changes: LocalChanges,
}

/// Blocking: run from a worker thread.
pub fn load_repo_refs(
    svc: &GitService,
    root: &Path,
    ctx: Option<&TaskContext>,
) -> Result<RepoRefs, GitError> {
    let st = svc.run_checked(
        &parse_status::status_command(root, &StatusOptions::default()),
        ctx,
    )?;
    let parsed = parse_status::parse(&st.stdout).unwrap_or_default();
    let branches = branch::parse_list(&svc.run_checked(&branch::list_command(root), ctx)?.stdout);
    let tags = tag::parse_list(&svc.run_checked(&tag::list_command(root), ctx)?.stdout);
    let remotes = svc
        .run_checked(&GitCommand::new(["remote"]).cwd(root), ctx)?
        .stdout_str()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    Ok(RepoRefs {
        changes: LocalChanges::from_status(&parsed),
        head: parsed.branch,
        branches,
        tags,
        remotes,
    })
}

/// `On branch main`, `Detached HEAD at 1a2b3c4`, ...
pub fn describe_head(h: &BranchHeader) -> String {
    match (&h.head, h.detached, &h.oid) {
        (Some(b), _, _) => format!("branch {b}"),
        (None, true, Some(o)) => format!("detached HEAD at {}", &o[..o.len().min(7)]),
        _ => "no commits yet".into(),
    }
}

/// Picker state whose branch rows also show `ahead/behind` of the upstream.
pub fn picker_state(branches: &[Branch], tags: &[Tag], allow_free: bool) -> RefPickerState {
    let mut entries = Vec::new();
    for b in branches {
        if b.name == "HEAD" || (b.is_remote && b.name.ends_with("/HEAD")) {
            continue;
        }
        entries.push(RefEntry {
            name: b.name.clone(),
            kind: if b.is_remote {
                RefKind::RemoteBranch
            } else {
                RefKind::LocalBranch
            },
            is_current: b.is_current,
            detail: branch_detail(b),
        });
    }
    for t in tags {
        entries.push(RefEntry {
            name: t.name.clone(),
            kind: RefKind::Tag,
            is_current: false,
            detail: t.subject.clone(),
        });
    }
    RefPickerState::new(entries, allow_free)
}

/// `1a2b3c4  +1 -2 origin/main` (ahead/behind of the upstream when known).
pub fn branch_detail(b: &Branch) -> String {
    let mut s: String = b.commit.chars().take(7).collect();
    if b.upstream_gone {
        s.push_str("  upstream gone");
    } else if let Some(u) = &b.upstream {
        s.push_str(&format!("  \u{2191}{} \u{2193}{} {u}", b.ahead, b.behind));
    }
    s
}

/// What kind of ref `text` names: local branch before remote branch before tag.
pub fn kind_of(text: &str, branches: &[Branch], tags: &[Tag]) -> Option<RefKind> {
    let t = text.trim();
    if branches.iter().any(|b| !b.is_remote && b.name == t) {
        Some(RefKind::LocalBranch)
    } else if branches.iter().any(|b| b.is_remote && b.name == t) {
        Some(RefKind::RemoteBranch)
    } else if tags.iter().any(|x| x.name == t) {
        Some(RefKind::Tag)
    } else {
        None
    }
}

// ---- switching --------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchTarget {
    Local(String),
    /// A remote-tracking branch: a local tracking branch `local` is created.
    Remote {
        remote_ref: String,
        local: String,
    },
    /// Detached HEAD at the tag.
    Tag(String),
    /// Detached HEAD at any revision.
    Detached(String),
}

impl SwitchTarget {
    pub fn is_detached(&self) -> bool {
        matches!(self, Self::Tag(_) | Self::Detached(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBranch {
    pub name: String,
    /// Set up upstream tracking (only meaningful when the start is a branch).
    pub track: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchSpec {
    pub target: SwitchTarget,
    /// Create this branch at the target and switch to it (the target is then the start point).
    pub new_branch: Option<NewBranch>,
    /// Discard local changes.
    pub force: bool,
}

/// Split `origin/feature/x` into (`origin`, `feature/x`), preferring the longest known remote.
pub fn split_remote<'a>(name: &'a str, remotes: &[String]) -> Option<(&'a str, &'a str)> {
    let known = remotes
        .iter()
        .filter(|r| {
            name.len() > r.len() + 1
                && name.starts_with(r.as_str())
                && name[r.len()..].starts_with('/')
        })
        .max_by_key(|r| r.len());
    match known {
        Some(r) => Some((&name[..r.len()], &name[r.len() + 1..])),
        None => name.split_once('/'),
    }
}

/// Map the picker text to a target. A remote branch whose short name already exists locally
/// switches to that local branch.
pub fn resolve_target(
    text: &str,
    branches: &[Branch],
    tags: &[Tag],
    remotes: &[String],
) -> Result<SwitchTarget, String> {
    let t = check_rev(text)?;
    Ok(match kind_of(t, branches, tags) {
        Some(RefKind::LocalBranch) => SwitchTarget::Local(t.to_string()),
        Some(RefKind::RemoteBranch) => {
            let (_, local) = split_remote(t, remotes)
                .ok_or_else(|| format!("'{t}' is not a remote branch name"))?;
            if branches.iter().any(|b| !b.is_remote && b.name == local) {
                SwitchTarget::Local(local.to_string())
            } else {
                SwitchTarget::Remote {
                    remote_ref: t.to_string(),
                    local: local.to_string(),
                }
            }
        }
        Some(RefKind::Tag) => SwitchTarget::Tag(t.to_string()),
        _ => SwitchTarget::Detached(t.to_string()),
    })
}

/// Text shown under the picker: what switching to `target` will do.
/// The flag marks a detached HEAD (shown as a warning).
pub fn target_hint(target: &SwitchTarget, branches: &[Branch]) -> (String, bool) {
    match target {
        SwitchTarget::Local(n) => {
            let b = branches.iter().find(|b| !b.is_remote && b.name == *n);
            match b {
                Some(b) if b.is_current => (format!("Already on '{n}'."), false),
                Some(b) if b.behind > 0 || b.ahead > 0 => (
                    format!(
                        "Local branch ({} ahead, {} behind {}).",
                        b.ahead,
                        b.behind,
                        b.upstream.as_deref().unwrap_or("its upstream")
                    ),
                    false,
                ),
                _ => ("Local branch.".into(), false),
            }
        }
        SwitchTarget::Remote { remote_ref, local } => (
            format!("Remote branch: a local branch '{local}' tracking {remote_ref} will be created."),
            false,
        ),
        SwitchTarget::Tag(_) => (
            "Tag: HEAD will be detached. Commits made there belong to no branch; create a branch to keep them.".into(),
            true,
        ),
        SwitchTarget::Detached(_) => (
            "Revision: HEAD will be detached. Commits made there belong to no branch; create a branch to keep them.".into(),
            true,
        ),
    }
}

impl SwitchSpec {
    /// The revision the working tree will be at (for conflict detection).
    pub fn compare_rev(&self) -> String {
        match &self.target {
            SwitchTarget::Local(n) => n.clone(),
            SwitchTarget::Remote { remote_ref, .. } => remote_ref.clone(),
            SwitchTarget::Tag(t) => format!("refs/tags/{t}"),
            SwitchTarget::Detached(r) => r.clone(),
        }
    }

    /// Validate user input (new branch name, ...).
    pub fn validate(&self) -> Result<(), String> {
        if let Some(nb) = &self.new_branch {
            check_ref_name(&nb.name, true).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// One-line description for logs: `Switch to feature`, `Create 'x' from v1.0 and switch`.
    pub fn describe(&self) -> String {
        let to = match &self.target {
            SwitchTarget::Local(n) | SwitchTarget::Tag(n) | SwitchTarget::Detached(n) => n.clone(),
            SwitchTarget::Remote { remote_ref, .. } => remote_ref.clone(),
        };
        match &self.new_branch {
            Some(nb) => format!("Create '{}' from {to} and switch", nb.name),
            None => match &self.target {
                SwitchTarget::Remote { local, .. } => {
                    format!("Switch to new tracking branch '{local}'")
                }
                t if t.is_detached() => format!("Check out {to} (detached HEAD)"),
                _ => format!("Switch to {to}"),
            },
        }
    }
}

/// The `git switch` for `spec`.
pub fn switch_command(cwd: &Path, spec: &SwitchSpec) -> GitCommand {
    let mut a: Vec<String> = vec!["switch".into()];
    if spec.force {
        a.push("--force".into());
    }
    if let Some(nb) = &spec.new_branch {
        a.extend(["-c".into(), nb.name.clone()]);
        let start_is_branch = matches!(
            spec.target,
            SwitchTarget::Local(_) | SwitchTarget::Remote { .. }
        );
        if start_is_branch && nb.track {
            a.push("--track".into());
        } else if matches!(spec.target, SwitchTarget::Remote { .. }) {
            a.push("--no-track".into());
        }
        a.push(spec.compare_rev());
    } else {
        match &spec.target {
            SwitchTarget::Local(n) => a.extend(["--end-of-options".into(), n.clone()]),
            SwitchTarget::Remote { remote_ref, local } => a.extend([
                "-c".into(),
                local.clone(),
                "--track".into(),
                remote_ref.clone(),
            ]),
            SwitchTarget::Tag(_) | SwitchTarget::Detached(_) => {
                a.extend([
                    "--detach".into(),
                    "--end-of-options".into(),
                    spec.compare_rev(),
                ]);
            }
        }
    }
    GitCommand::new(a).cwd(cwd)
}

// ---- dirty working tree ---------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirtyDecision {
    /// Nothing to worry about.
    Clean,
    /// Local changes exist but do not touch files that differ in the target: git carries them over.
    Carry(Vec<String>),
    /// Local changes would be overwritten: ask (cancel / stash and switch / force).
    Conflicts(Vec<String>),
    /// An unresolved merge blocks any switch.
    Unmerged(Vec<String>),
}

/// `changed` = files that differ between HEAD and the target.
pub fn decide_dirty(local: &LocalChanges, changed: &[String]) -> DirtyDecision {
    if !local.unmerged.is_empty() {
        return DirtyDecision::Unmerged(local.unmerged.clone());
    }
    if local.is_clean() {
        return DirtyDecision::Clean;
    }
    let conflicting: Vec<String> = local
        .paths
        .iter()
        .filter(|p| changed.iter().any(|c| c == *p))
        .cloned()
        .collect();
    if conflicting.is_empty() {
        DirtyDecision::Carry(local.paths.clone())
    } else {
        DirtyDecision::Conflicts(conflicting)
    }
}

/// `git diff --name-only -z --no-renames HEAD <rev>`.
pub fn changed_between_command(cwd: &Path, rev: &str) -> GitCommand {
    GitCommand::new([
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        "HEAD",
        rev,
        "--",
    ])
    .cwd(cwd)
}

pub fn parse_nul_paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect()
}

/// Blocking: classify the working tree against the target of `spec`.
pub fn check_dirty(
    svc: &GitService,
    cwd: &Path,
    local: &LocalChanges,
    spec: &SwitchSpec,
    ctx: Option<&TaskContext>,
) -> Result<DirtyDecision, GitError> {
    if local.is_clean() {
        return Ok(DirtyDecision::Clean);
    }
    let out = svc.run_checked(&changed_between_command(cwd, &spec.compare_rev()), ctx)?;
    Ok(decide_dirty(local, &parse_nul_paths(&out.stdout)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyChoice {
    /// Just switch.
    Plain,
    /// `git stash push -u`, switch, optionally `git stash pop`.
    StashAndSwitch { reapply: bool },
    /// `git switch --force`.
    Force,
}

pub fn stash_push_command(cwd: &Path, message: &str) -> GitCommand {
    GitCommand::new(["stash", "push", "--include-untracked", "-m", message]).cwd(cwd)
}

pub fn stash_pop_command(cwd: &Path) -> GitCommand {
    GitCommand::new(["stash", "pop"]).cwd(cwd)
}

/// Steps for the progress window.
pub fn switch_steps(cwd: &Path, spec: &SwitchSpec, choice: DirtyChoice) -> Vec<GitStep> {
    let mut spec = spec.clone();
    spec.force = choice == DirtyChoice::Force;
    let label = spec.describe();
    let mut steps = Vec::new();
    if let DirtyChoice::StashAndSwitch { .. } = choice {
        let msg = format!("TurtleGIT: before switching ({})", spec.compare_rev());
        steps.push(GitStep::new(stash_push_command(cwd, &msg)).label("Stash local changes"));
    }
    steps.push(GitStep::new(switch_command(cwd, &spec)).label(label));
    if choice == (DirtyChoice::StashAndSwitch { reapply: true }) {
        steps.push(GitStep::new(stash_pop_command(cwd)).label("Re-apply stashed changes"));
    }
    steps
}

// ---- create branch / tag ----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateBranch {
    pub name: String,
    /// Start point, `None` = HEAD.
    pub start: Option<String>,
    /// What the start point is (for tracking), if known.
    pub start_kind: Option<RefKind>,
    pub track: bool,
    pub switch: bool,
}

pub fn create_branch_steps(cwd: &Path, c: &CreateBranch) -> Result<Vec<GitStep>, String> {
    check_ref_name(&c.name, true).map_err(|e| e.to_string())?;
    let start = match &c.start {
        Some(s) if !s.trim().is_empty() => Some(check_rev(s)?.to_string()),
        _ => None,
    };
    let from = start.clone().unwrap_or_else(|| "HEAD".into());
    let is_branch = matches!(
        c.start_kind,
        Some(RefKind::LocalBranch | RefKind::RemoteBranch)
    );
    let flag = if is_branch && c.track {
        Some("--track")
    } else if c.start_kind == Some(RefKind::RemoteBranch) {
        Some("--no-track")
    } else {
        None
    };
    let cmd = if c.switch {
        let mut a = vec!["switch".to_string(), "-c".into(), c.name.clone()];
        a.extend(flag.map(String::from));
        a.extend(start);
        GitCommand::new(a).cwd(cwd)
    } else {
        let mut a = vec!["branch".to_string()];
        a.extend(flag.map(String::from));
        a.extend(["--end-of-options".into(), c.name.clone()]);
        a.extend(start);
        GitCommand::new(a).cwd(cwd)
    };
    let label = if c.switch {
        format!("Create branch '{}' from {from} and switch", c.name)
    } else {
        format!("Create branch '{}' from {from}", c.name)
    };
    Ok(vec![GitStep::new(cmd).label(label)])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTag {
    pub name: String,
    pub rev: Option<String>,
    /// Annotated tag with this message; `None` = lightweight.
    pub message: Option<String>,
    pub force: bool,
}

pub fn create_tag_command(cwd: &Path, t: &CreateTag) -> Result<GitCommand, String> {
    check_ref_name(&t.name, false).map_err(|e| e.to_string())?;
    if t.name.starts_with('-') {
        return Err(RefNameError::LeadingDash.to_string());
    }
    let rev = match &t.rev {
        Some(r) if !r.trim().is_empty() => Some(check_rev(r)?.to_string()),
        _ => None,
    };
    let msg = match &t.message {
        Some(m) if m.trim().is_empty() => {
            return Err("An annotated tag needs a message".into());
        }
        Some(m) => Some(m.as_str()),
        None => None,
    };
    Ok(tag::create(cwd, &t.name, rev.as_deref(), msg, t.force))
}

// ---- manage branches ------------------------------------------------------------------

/// Can the local branch be deleted (exists, not checked out)?
pub fn can_delete(branches: &[Branch], name: &str) -> Result<(), String> {
    match branches.iter().find(|b| !b.is_remote && b.name == name) {
        None => Err(format!("There is no local branch '{name}'")),
        Some(b) if b.is_current => Err(format!(
            "'{name}' is checked out; switch to another branch first"
        )),
        Some(_) => Ok(()),
    }
}

/// Question shown before deleting a branch (git deletes it only if merged, `-d`).
pub fn delete_confirm_text(name: &str, current: Option<&str>) -> String {
    format!(
        "Delete branch '{name}'? It is already merged into {}.",
        current.unwrap_or("HEAD")
    )
}

/// Second question when git refused the `-d` delete because commits would be lost.
pub fn unmerged_confirm_text(name: &str) -> String {
    format!(
        "Branch '{name}' is not fully merged: its commits exist nowhere else and would be lost. Delete it anyway?"
    )
}

/// `git branch -d` refused because the branch has unmerged commits.
pub fn is_not_merged_error(stderr: &str) -> bool {
    stderr.contains("not fully merged")
}

pub fn rename_check(branches: &[Branch], old: &str, new: &str) -> Result<(), String> {
    check_ref_name(new, true).map_err(|e| e.to_string())?;
    if old == new {
        return Err("The new name is the same as the old one".into());
    }
    if branches.iter().any(|b| !b.is_remote && b.name == new) {
        return Err(format!("A branch named '{new}' already exists"));
    }
    Ok(())
}

pub fn upstream_check(branches: &[Branch], upstream: &str) -> Result<(), String> {
    if branches.iter().any(|b| b.is_remote && b.name == upstream) {
        Ok(())
    } else {
        Err(format!("'{upstream}' is not a remote branch"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::{hermetic_env, TestRepo};

    #[test]
    fn delete_confirm_texts() {
        assert_eq!(
            delete_confirm_text("x", Some("main")),
            "Delete branch 'x'? It is already merged into main."
        );
        assert!(delete_confirm_text("x", None).ends_with("into HEAD."));
        assert!(unmerged_confirm_text("x").contains("not fully merged"));
    }

    fn svc() -> GitService {
        GitService::new()
    }

    fn run(r: &TestRepo, c: GitCommand) -> Result<(), GitError> {
        let mut c = c;
        for (k, v) in hermetic_env(&r.home()) {
            c = c.env(k, v);
        }
        svc().run_checked(&c, None).map(|_| ())
    }

    fn run_steps_ok(r: &TestRepo, steps: Vec<GitStep>) -> Result<(), GitError> {
        for s in steps {
            run(r, s.cmd)?;
        }
        Ok(())
    }

    fn refs(r: &TestRepo) -> RepoRefs {
        load_repo_refs(&svc(), r.path(), None).unwrap()
    }

    fn head(r: &TestRepo) -> String {
        r.git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim().into()
    }

    /// main: f=1, branch `other`: f=2 (one commit ahead), tag v1 on main's tip.
    fn fixture() -> TestRepo {
        let r = TestRepo::new();
        r.write("f", "1");
        r.write("g", "g");
        r.commit_all("one");
        r.git(&["tag", "v1"]);
        r.git(&["switch", "-q", "-c", "other"]);
        r.write("f", "2");
        r.commit_all("two");
        r.git(&["switch", "-q", "main"]);
        r
    }

    fn spec(target: SwitchTarget) -> SwitchSpec {
        SwitchSpec {
            target,
            new_branch: None,
            force: false,
        }
    }

    // -- pure --

    #[test]
    fn name_rules() {
        for ok in [
            "main",
            "feature/x",
            "a-b_c.d",
            "v1.0",
            "ünï",
            "a@b",
            "x/y/z",
        ] {
            assert!(is_valid_branch_name(ok), "{ok}");
        }
        for bad in [
            "", "-x", "@", "HEAD", "a..b", "a b", "a~1", "a^", "a:b", "a?", "a*", "a[", "a\\b",
            "a@{b", "/a", "a/", "a//b", ".a", "a/.b", "a.lock", "a.lock/b", "a.", "a\tb", "a\x7f",
        ] {
            assert!(!is_valid_branch_name(bad), "{bad:?}");
        }
        assert!(is_valid_tag_name("v1"));
        assert!(!is_valid_tag_name("a b"));
    }

    #[test]
    fn name_rules_match_git() {
        let r = TestRepo::new();
        let names = [
            "main",
            "feature/x",
            "a-b_c.d",
            "v1.0",
            "ünï",
            "a@b",
            "x/y/z",
            "",
            "-x",
            // `@` and `@{-1}` are not listed: `--branch` expands them (to HEAD / the previous
            // branch) instead of validating, while `git branch @` is refused (we reject both).
            "HEAD",
            "a..b",
            "a b",
            "a~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "a[",
            "a\\b",
            "a@{b",
            "/a",
            "a/",
            "a//b",
            ".a",
            "a/.b",
            "a.lock",
            "a.lock/b",
            "a.",
            "a\tb",
            "a\x7f",
            "@x",
            "x@",
            "a.b.",
            "refs/heads/x",
            "a{b",
            "a}b",
            "A/B",
            "1",
            "--",
            "a/b.lock",
            "a/.lock",
        ];
        for n in names {
            let git_ok = svc()
                .run(&branch::check_name(r.path(), n), None)
                .unwrap()
                .success();
            assert_eq!(is_valid_branch_name(n), git_ok, "name {n:?}");
        }
    }

    #[test]
    fn split_remote_prefers_longest() {
        let rem = vec!["origin".to_string(), "up/stream".to_string()];
        assert_eq!(split_remote("origin/a/b", &rem), Some(("origin", "a/b")));
        assert_eq!(split_remote("up/stream/x", &rem), Some(("up/stream", "x")));
        assert_eq!(split_remote("other/x", &rem), Some(("other", "x")));
        assert_eq!(split_remote("plain", &rem), None);
    }

    fn br(name: &str, remote: bool) -> Branch {
        Branch {
            name: name.into(),
            full_ref: String::new(),
            is_remote: remote,
            is_current: false,
            commit: "abcdef0123".into(),
            upstream: None,
            ahead: 0,
            behind: 0,
            upstream_gone: false,
            last_commit_time: 0,
            last_commit_subject: String::new(),
        }
    }

    #[test]
    fn resolve_targets() {
        let branches = vec![
            br("main", false),
            br("origin/main", true),
            br("origin/new", true),
        ];
        let tags = vec![];
        let rem = vec!["origin".to_string()];
        let r = |t: &str| resolve_target(t, &branches, &tags, &rem);
        assert_eq!(r("main"), Ok(SwitchTarget::Local("main".into())));
        // remote branch whose local twin exists switches to the local one
        assert_eq!(r("origin/main"), Ok(SwitchTarget::Local("main".into())));
        assert_eq!(
            r("origin/new"),
            Ok(SwitchTarget::Remote {
                remote_ref: "origin/new".into(),
                local: "new".into()
            })
        );
        assert_eq!(r("abc123"), Ok(SwitchTarget::Detached("abc123".into())));
        assert!(r("").is_err());
        assert!(r("--force").is_err());
        let tags = vec![Tag {
            name: "v1".into(),
            annotated: false,
            target: String::new(),
            object: None,
            time: 0,
            tagger: None,
            subject: String::new(),
        }];
        assert_eq!(
            resolve_target("v1", &branches, &tags, &rem),
            Ok(SwitchTarget::Tag("v1".into()))
        );
    }

    #[test]
    fn switch_command_shapes() {
        let c = |s: &SwitchSpec| switch_command(Path::new("."), s).display_args();
        assert_eq!(
            c(&spec(SwitchTarget::Local("a".into()))),
            "switch --end-of-options a"
        );
        assert_eq!(
            c(&spec(SwitchTarget::Tag("v1".into()))),
            "switch --detach --end-of-options refs/tags/v1"
        );
        assert_eq!(
            c(&spec(SwitchTarget::Remote {
                remote_ref: "origin/x".into(),
                local: "x".into()
            })),
            "switch -c x --track origin/x"
        );
        let mut s = spec(SwitchTarget::Local("a".into()));
        s.force = true;
        s.new_branch = Some(NewBranch {
            name: "n".into(),
            track: true,
        });
        assert_eq!(c(&s), "switch --force -c n --track a");
        s.new_branch = Some(NewBranch {
            name: "n".into(),
            track: false,
        });
        s.target = SwitchTarget::Remote {
            remote_ref: "origin/a".into(),
            local: "a".into(),
        };
        assert_eq!(c(&s), "switch --force -c n --no-track origin/a");
        s.target = SwitchTarget::Tag("v1".into());
        assert_eq!(c(&s), "switch --force -c n refs/tags/v1");
    }

    #[test]
    fn dirty_decisions() {
        let lc = |p: &[&str]| LocalChanges {
            paths: p.iter().map(|s| s.to_string()).collect(),
            unmerged: vec![],
        };
        let ch = vec!["f".to_string()];
        assert_eq!(decide_dirty(&lc(&[]), &ch), DirtyDecision::Clean);
        assert_eq!(
            decide_dirty(&lc(&["g"]), &ch),
            DirtyDecision::Carry(vec!["g".into()])
        );
        assert_eq!(
            decide_dirty(&lc(&["g", "f"]), &ch),
            DirtyDecision::Conflicts(vec!["f".into()])
        );
        let mut m = lc(&["f"]);
        m.unmerged = vec!["f".into()];
        assert!(matches!(decide_dirty(&m, &ch), DirtyDecision::Unmerged(_)));
        assert_eq!(parse_nul_paths(b"a\0b c\0"), vec!["a", "b c"]);
    }

    #[test]
    fn step_lists() {
        let s = spec(SwitchTarget::Local("a".into()));
        let d = |c| {
            switch_steps(Path::new("."), &s, c)
                .iter()
                .map(|x| x.cmd.display_args())
                .collect::<Vec<_>>()
        };
        assert_eq!(d(DirtyChoice::Plain), vec!["switch --end-of-options a"]);
        assert_eq!(
            d(DirtyChoice::Force),
            vec!["switch --force --end-of-options a"]
        );
        let st = d(DirtyChoice::StashAndSwitch { reapply: true });
        assert_eq!(st.len(), 3);
        assert!(st[0].starts_with("stash push --include-untracked -m"));
        assert_eq!(st[2], "stash pop");
        assert_eq!(d(DirtyChoice::StashAndSwitch { reapply: false }).len(), 2);
    }

    #[test]
    fn validation_helpers() {
        let mut cur = br("main", false);
        cur.is_current = true;
        let bs = vec![cur, br("x", false), br("origin/x", true)];
        assert!(target_hint(&SwitchTarget::Tag("v".into()), &bs).1);
        assert!(!target_hint(&SwitchTarget::Local("x".into()), &bs).1);
        assert!(target_hint(&SwitchTarget::Local("main".into()), &bs)
            .0
            .starts_with("Already"));
        assert!(can_delete(&bs, "x").is_ok());
        assert!(can_delete(&bs, "main").is_err());
        assert!(can_delete(&bs, "nope").is_err());
        assert!(can_delete(&bs, "origin/x").is_err());
        assert!(rename_check(&bs, "x", "y").is_ok());
        assert!(rename_check(&bs, "x", "main").is_err());
        assert!(rename_check(&bs, "x", "x").is_err());
        assert!(rename_check(&bs, "x", "a b").is_err());
        assert!(upstream_check(&bs, "origin/x").is_ok());
        assert!(upstream_check(&bs, "x").is_err());
        assert!(is_not_merged_error(
            "error: the branch 'x' is not fully merged."
        ));
    }

    #[test]
    fn create_branch_command_shapes() {
        let c = |cb: CreateBranch| {
            create_branch_steps(Path::new("."), &cb).map(|s| s[0].cmd.display_args())
        };
        let base = CreateBranch {
            name: "n".into(),
            start: None,
            start_kind: None,
            track: false,
            switch: true,
        };
        assert_eq!(c(base.clone()).unwrap(), "switch -c n");
        let mut b = base.clone();
        b.switch = false;
        b.start = Some("v1".into());
        assert_eq!(c(b.clone()).unwrap(), "branch --end-of-options n v1");
        b.start_kind = Some(RefKind::RemoteBranch);
        assert_eq!(
            c(b.clone()).unwrap(),
            "branch --no-track --end-of-options n v1"
        );
        b.track = true;
        assert_eq!(c(b).unwrap(), "branch --track --end-of-options n v1");
        let mut bad = base.clone();
        bad.name = "a b".into();
        assert!(c(bad).is_err());
        let mut bad = base;
        bad.start = Some("-x".into());
        assert!(c(bad).is_err());
    }

    #[test]
    fn tag_command_validation() {
        let t = |name: &str, msg: Option<&str>| {
            create_tag_command(
                Path::new("."),
                &CreateTag {
                    name: name.into(),
                    rev: None,
                    message: msg.map(String::from),
                    force: false,
                },
            )
        };
        assert!(t("v1", None).is_ok());
        assert!(t("v 1", None).is_err());
        assert!(t("-v", None).is_err());
        assert!(t("v1", Some("  ")).is_err());
        assert!(t("v1", Some("m"))
            .unwrap()
            .display_args()
            .contains("-a -m m"));
    }

    // -- real git --

    #[test]
    fn switch_local_and_dirty_flows() {
        let r = fixture();
        let rf = refs(&r);
        assert_eq!(rf.head.head.as_deref(), Some("main"));
        assert!(rf.changes.is_clean());
        // clean switch to a local branch
        let s = spec(SwitchTarget::Local("other".into()));
        run_steps_ok(&r, switch_steps(r.path(), &s, DirtyChoice::Plain)).unwrap();
        assert_eq!(head(&r), "other");
        r.git(&["switch", "-q", "main"]);

        // local change to a file that does not differ: carried over
        r.write("g", "g-local");
        let rf = refs(&r);
        let d = check_dirty(&svc(), r.path(), &rf.changes, &s, None).unwrap();
        assert!(matches!(d, DirtyDecision::Carry(_)), "{d:?}");
        run_steps_ok(&r, switch_steps(r.path(), &s, DirtyChoice::Plain)).unwrap();
        assert_eq!(
            std::fs::read_to_string(r.path().join("g")).unwrap(),
            "g-local"
        );
        r.git(&["checkout", "-q", "g"]);
        r.git(&["switch", "-q", "main"]);

        // conflicting change: plain switch fails, decision says so
        r.write("f", "1-local");
        let rf = refs(&r);
        let d = check_dirty(&svc(), r.path(), &rf.changes, &s, None).unwrap();
        assert_eq!(d, DirtyDecision::Conflicts(vec!["f".into()]));
        assert!(run_steps_ok(&r, switch_steps(r.path(), &s, DirtyChoice::Plain)).is_err());
        assert_eq!(head(&r), "main");

        // stash and switch without re-apply
        run_steps_ok(
            &r,
            switch_steps(r.path(), &s, DirtyChoice::StashAndSwitch { reapply: false }),
        )
        .unwrap();
        assert_eq!(head(&r), "other");
        assert_eq!(std::fs::read_to_string(r.path().join("f")).unwrap(), "2");
        assert_eq!(r.git(&["stash", "list"]).lines().count(), 1);
        r.git(&["stash", "drop", "-q"]);
        r.git(&["switch", "-q", "main"]);

        // stash + re-apply with an untracked file that collides with the target
        r.git(&["switch", "-q", "-c", "withu"]);
        r.write("u.txt", "u");
        r.commit_all("add u");
        r.git(&["switch", "-q", "main"]);
        r.write("u.txt", "local u");
        let s2 = spec(SwitchTarget::Local("withu".into()));
        let rf = refs(&r);
        let d = check_dirty(&svc(), r.path(), &rf.changes, &s2, None).unwrap();
        assert!(matches!(d, DirtyDecision::Conflicts(_)), "{d:?}");
        run_steps_ok(
            &r,
            switch_steps(
                r.path(),
                &s2,
                DirtyChoice::StashAndSwitch { reapply: false },
            ),
        )
        .unwrap();
        assert_eq!(head(&r), "withu");
        assert_eq!(
            std::fs::read_to_string(r.path().join("u.txt")).unwrap(),
            "u"
        );
        r.git(&["stash", "drop", "-q"]);
        r.git(&["switch", "-q", "main"]);

        // stash + re-apply on a non-conflicting stash (tracked change in a file the target keeps)
        r.write("g", "g2");
        r.write("new.txt", "n");
        run_steps_ok(
            &r,
            switch_steps(r.path(), &s, DirtyChoice::StashAndSwitch { reapply: true }),
        )
        .unwrap();
        assert_eq!(head(&r), "other");
        assert_eq!(std::fs::read_to_string(r.path().join("g")).unwrap(), "g2");
        assert_eq!(
            std::fs::read_to_string(r.path().join("new.txt")).unwrap(),
            "n"
        );
        assert!(r.git(&["stash", "list"]).is_empty());
        r.git(&["checkout", "-q", "g"]);
        std::fs::remove_file(r.path().join("new.txt")).unwrap();
        r.git(&["switch", "-q", "main"]);

        // force discards
        r.write("f", "1-local");
        run_steps_ok(&r, switch_steps(r.path(), &s, DirtyChoice::Force)).unwrap();
        assert_eq!(head(&r), "other");
        assert_eq!(std::fs::read_to_string(r.path().join("f")).unwrap(), "2");
        assert!(refs(&r).changes.is_clean());
    }

    #[test]
    fn switch_remote_creates_tracking_branch() {
        let remote = TestRepo::bare();
        let r = fixture();
        r.git(&["remote", "add", "origin", remote.path().to_str().unwrap()]);
        r.git(&["push", "-q", "origin", "main", "other"]);
        r.git(&["fetch", "-q", "origin"]);
        r.git(&["branch", "-D", "other"]);
        let rf = refs(&r);
        assert_eq!(rf.remotes, vec!["origin"]);
        let t = resolve_target("origin/other", &rf.branches, &rf.tags, &rf.remotes).unwrap();
        assert!(matches!(t, SwitchTarget::Remote { .. }));
        run_steps_ok(&r, switch_steps(r.path(), &spec(t), DirtyChoice::Plain)).unwrap();
        assert_eq!(head(&r), "other");
        assert_eq!(
            r.git(&["rev-parse", "--abbrev-ref", "other@{upstream}"])
                .trim(),
            "origin/other"
        );
        // upstream info shows up in the picker detail
        let rf = refs(&r);
        let b = rf.branches.iter().find(|b| b.name == "other").unwrap();
        assert!(branch_detail(b).contains("origin/other"));
    }

    #[test]
    fn switch_tag_and_revision_detach() {
        let r = fixture();
        let s = spec(SwitchTarget::Tag("v1".into()));
        run_steps_ok(&r, switch_steps(r.path(), &s, DirtyChoice::Plain)).unwrap();
        assert_eq!(head(&r), "HEAD");
        assert!(!r.git_ok(&["symbolic-ref", "-q", "HEAD"]));
        let v1 = r.git(&["rev-parse", "v1^{commit}"]);
        assert_eq!(r.git(&["rev-parse", "HEAD"]), v1);
        let rf = refs(&r);
        assert!(rf.head.detached);
        assert!(describe_head(&rf.head).starts_with("detached HEAD at "));
        // typed revision (other~0 is a revision expression, not a ref name)
        let s = spec(SwitchTarget::Detached("other~0".into()));
        run_steps_ok(&r, switch_steps(r.path(), &s, DirtyChoice::Plain)).unwrap();
        assert_eq!(
            r.git(&["rev-parse", "HEAD"]),
            r.git(&["rev-parse", "other"])
        );
        // an unknown revision fails cleanly
        let s = spec(SwitchTarget::Detached("nonexistent".into()));
        assert!(run_steps_ok(&r, switch_steps(r.path(), &s, DirtyChoice::Plain)).is_err());
    }

    #[test]
    fn switch_creating_a_new_branch() {
        let r = fixture();
        let mut s = spec(SwitchTarget::Tag("v1".into()));
        s.new_branch = Some(NewBranch {
            name: "from-tag".into(),
            track: false,
        });
        run_steps_ok(&r, switch_steps(r.path(), &s, DirtyChoice::Plain)).unwrap();
        assert_eq!(head(&r), "from-tag");
        let mut s = spec(SwitchTarget::Local("other".into()));
        s.new_branch = Some(NewBranch {
            name: "tracking-local".into(),
            track: true,
        });
        run_steps_ok(&r, switch_steps(r.path(), &s, DirtyChoice::Plain)).unwrap();
        assert_eq!(
            r.git(&["rev-parse", "--abbrev-ref", "tracking-local@{upstream}"])
                .trim(),
            "other"
        );
        // existing name fails
        assert!(run_steps_ok(&r, switch_steps(r.path(), &s, DirtyChoice::Plain)).is_err());
    }

    #[test]
    fn create_branch_variants() {
        let r = fixture();
        let mk = |name: &str, start: Option<&str>, switch: bool| CreateBranch {
            name: name.into(),
            start: start.map(String::from),
            start_kind: None,
            track: false,
            switch,
        };
        // from HEAD, no switch
        run_steps_ok(
            &r,
            create_branch_steps(r.path(), &mk("a", None, false)).unwrap(),
        )
        .unwrap();
        assert_eq!(head(&r), "main");
        assert!(r.git_ok(&["rev-parse", "--verify", "-q", "refs/heads/a"]));
        // from a tag and switch
        run_steps_ok(
            &r,
            create_branch_steps(r.path(), &mk("b", Some("v1"), true)).unwrap(),
        )
        .unwrap();
        assert_eq!(head(&r), "b");
        // from a commit id and from another branch
        let id = r.git(&["rev-parse", "other"]).trim().to_string();
        run_steps_ok(
            &r,
            create_branch_steps(r.path(), &mk("c", Some(&id), false)).unwrap(),
        )
        .unwrap();
        assert_eq!(r.git(&["rev-parse", "c"]).trim(), id);
        // duplicate fails
        assert!(run_steps_ok(
            &r,
            create_branch_steps(r.path(), &mk("a", None, false)).unwrap()
        )
        .is_err());
        // invalid names never reach git
        assert!(create_branch_steps(r.path(), &mk("x..y", None, false)).is_err());
    }

    #[test]
    fn tag_creation() {
        let r = fixture();
        let t = |name: &str, msg: Option<&str>, force: bool, rev: Option<&str>| CreateTag {
            name: name.into(),
            rev: rev.map(String::from),
            message: msg.map(String::from),
            force,
        };
        run(
            &r,
            create_tag_command(r.path(), &t("light", None, false, None)).unwrap(),
        )
        .unwrap();
        run(
            &r,
            create_tag_command(
                r.path(),
                &t("ann", Some("Release one"), false, Some("other")),
            )
            .unwrap(),
        )
        .unwrap();
        let tags = tag::parse_list(
            &svc()
                .run_checked(&tag::list_command(r.path()), None)
                .unwrap()
                .stdout,
        );
        let light = tags.iter().find(|x| x.name == "light").unwrap();
        let ann = tags.iter().find(|x| x.name == "ann").unwrap();
        assert!(!light.annotated);
        assert!(ann.annotated);
        assert_eq!(ann.subject, "Release one");
        assert_eq!(ann.target, r.git(&["rev-parse", "other"]).trim());
        // existing tag needs force
        assert!(run(
            &r,
            create_tag_command(r.path(), &t("light", None, false, Some("other"))).unwrap()
        )
        .is_err());
        run(
            &r,
            create_tag_command(r.path(), &t("light", None, true, Some("other"))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            r.git(&["rev-parse", "light"]),
            r.git(&["rev-parse", "other"])
        );
    }

    #[test]
    fn delete_rename_upstream() {
        let remote = TestRepo::bare();
        let r = fixture();
        r.git(&["remote", "add", "origin", remote.path().to_str().unwrap()]);
        r.git(&["push", "-q", "origin", "main"]);
        r.git(&["fetch", "-q", "origin"]);
        // unmerged: -d refuses, -D works
        let out = svc()
            .run(&branch::delete(r.path(), "other", false), None)
            .unwrap();
        assert!(!out.success());
        assert!(
            is_not_merged_error(&out.stderr_str()),
            "{}",
            out.stderr_str()
        );
        run(&r, branch::delete(r.path(), "other", true)).unwrap();
        assert!(!r.git_ok(&["rev-parse", "--verify", "-q", "refs/heads/other"]));
        // merged branch deletes with -d
        r.git(&["branch", "merged"]);
        run(&r, branch::delete(r.path(), "merged", false)).unwrap();
        // rename
        r.git(&["branch", "old"]);
        let rf = refs(&r);
        rename_check(&rf.branches, "old", "new/name").unwrap();
        run(&r, branch::rename(r.path(), "old", "new/name")).unwrap();
        assert!(r.git_ok(&["rev-parse", "--verify", "-q", "refs/heads/new/name"]));
        // upstream
        let rf = refs(&r);
        upstream_check(&rf.branches, "origin/main").unwrap();
        run(
            &r,
            branch::set_upstream(r.path(), "new/name", "origin/main"),
        )
        .unwrap();
        assert_eq!(
            r.git(&["rev-parse", "--abbrev-ref", "new/name@{upstream}"])
                .trim(),
            "origin/main"
        );
        // deleting the current branch is refused up front
        let rf = refs(&r);
        assert!(can_delete(&rf.branches, "main").is_err());
    }
}
