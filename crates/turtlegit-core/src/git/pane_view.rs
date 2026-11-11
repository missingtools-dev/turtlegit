//! Pure helpers behind the git-aware panes (step 2.2, UI side): mapping of
//! [`FileStatus`] to the row status code, the branch badge text, the burst
//! [`Coalescer`] for refresh notifications and the cheap "did the repository change
//! outside the app" [`RepoStamp`]. No UI code and no git processes here.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use super::parse_status::BranchHeader;
use super::repo::Operation;
use super::status::{FileStatus, StatusProvider};
use super::status_service::RepoSummary;
use crate::fsmodel::FsEntry;

/// Row status codes shared with the table widget (`GitTheme.status-color`):
/// 0 none, 1 modified, 2 added, 3 deleted, 4 renamed, 5 untracked, 6 conflicted, 7 ignored.
pub const ST_NONE: i32 = 0;
pub const ST_IGNORED: i32 = 7;

/// Row status code of a [`FileStatus`] (unmodified maps to 0: nothing shown).
pub fn status_code(s: FileStatus) -> i32 {
    match s {
        FileStatus::Unmodified => 0,
        FileStatus::Modified => 1,
        FileStatus::Added => 2,
        FileStatus::Deleted => 3,
        FileStatus::Renamed => 4,
        FileStatus::Untracked => 5,
        FileStatus::Conflicted => 6,
        FileStatus::Ignored => 7,
    }
}

/// Status codes of the table rows: one per entry, preceded by a `0` for the `..` row.
/// Asks the provider only when `in_repo` (so plain directories cost nothing).
pub fn statuses_for(
    provider: &dyn StatusProvider,
    entries: &[FsEntry],
    with_parent: bool,
    in_repo: bool,
) -> Vec<i32> {
    let mut v = Vec::with_capacity(entries.len() + 1);
    if with_parent {
        v.push(ST_NONE);
    }
    v.extend(entries.iter().map(|e| {
        if in_repo {
            provider.status_of(&e.path).map_or(ST_NONE, status_code)
        } else {
            ST_NONE
        }
    }));
    v
}

/// Upper-case badge text of an in-progress operation.
pub fn operation_label(op: Operation) -> &'static str {
    match op {
        Operation::Merge => "MERGING",
        Operation::Rebase => "REBASING",
        Operation::Am => "APPLYING",
        Operation::CherryPick => "CHERRY-PICKING",
        Operation::Revert => "REVERTING",
        Operation::Bisect => "BISECTING",
    }
}

/// What the pane header shows for the repository of its directory. All fields are
/// display strings; an empty `branch` means "not in a repository".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoBadge {
    /// Branch name, or the short hash when detached.
    pub branch: String,
    pub detached: bool,
    /// `↑2 ↓1`, empty when in sync or without upstream.
    pub sync: String,
    /// `MERGING`, `REBASING`, ... or empty.
    pub operation: String,
    /// `2 conflicts` or empty.
    pub conflicts: String,
    /// Status was truncated on a huge repository.
    pub limited: bool,
}

impl RepoBadge {
    pub fn is_repo(&self) -> bool {
        !self.branch.is_empty()
    }

    pub fn build(
        head: &BranchHeader,
        conflicts: usize,
        truncated: bool,
        op: Option<Operation>,
    ) -> Self {
        let mut sync = Vec::new();
        if let Some(a) = head.ahead.filter(|n| *n > 0) {
            sync.push(format!("\u{2191}{a}"));
        }
        if let Some(b) = head.behind.filter(|n| *n > 0) {
            sync.push(format!("\u{2193}{b}"));
        }
        Self {
            branch: head.display_name().unwrap_or_else(|| "(unknown)".into()),
            detached: head.detached,
            sync: sync.join(" "),
            operation: op.map(operation_label).unwrap_or_default().to_owned(),
            conflicts: match conflicts {
                0 => String::new(),
                1 => "1 conflict".to_owned(),
                n => format!("{n} conflicts"),
            },
            limited: truncated,
        }
    }

    pub fn from_summary(s: &RepoSummary) -> Self {
        let op = git_dir_of(&s.root).and_then(|g| super::repo::detect_operation(&g));
        Self::build(&s.branch, s.conflicted, s.truncated, op)
    }
}

/// The git directory of a work tree root (`.git` directory, or the target of a
/// `gitdir:` file for worktrees and submodules).
pub fn git_dir_of(root: &Path) -> Option<PathBuf> {
    let dot = root.join(".git");
    let meta = std::fs::symlink_metadata(&dot).ok()?;
    if meta.is_dir() {
        return Some(dot);
    }
    let text = std::fs::read_to_string(&dot).ok()?;
    let target = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    let p = Path::new(target);
    Some(if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    })
}

/// Modification times of the files that change when a commit, checkout, staging or
/// merge happens, to notice changes made by other programs with three `stat` calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RepoStamp {
    pub index: Option<SystemTime>,
    pub head: Option<SystemTime>,
    pub reflog: Option<SystemTime>,
}

pub fn repo_stamp(root: &Path) -> RepoStamp {
    let Some(g) = git_dir_of(root) else {
        return RepoStamp::default();
    };
    let m = |p: PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    RepoStamp {
        index: m(g.join("index")),
        head: m(g.join("HEAD")),
        reflog: m(g.join("logs").join("HEAD")),
    }
}

/// Collapses bursts of refresh notifications (arriving on worker threads) into one
/// UI-thread update: [`Coalescer::push`] returns true only for the first push after
/// the last [`Coalescer::take`], i.e. when the caller must schedule the flush.
#[derive(Default)]
pub struct Coalescer {
    state: Mutex<(Vec<PathBuf>, bool)>,
}

impl Coalescer {
    pub fn push(&self, root: &Path) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.0.iter().any(|r| r == root) {
            s.0.push(root.to_path_buf());
        }
        !std::mem::replace(&mut s.1, true)
    }

    /// The roots collected so far; re-arms [`Coalescer::push`].
    pub fn take(&self) -> Vec<PathBuf> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.1 = false;
        std::mem::take(&mut s.0)
    }
}

/// Does a refresh of repository `root` affect a pane showing `dir`?
pub fn affects(root: &Path, dir: &Path) -> bool {
    dir.starts_with(root) || root.starts_with(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsmodel::{list_dir, ListOptions};
    use crate::git::status_service::{GitStatusService, StatusConfig};
    use crate::git::testutil::{hermetic_env, TestRepo};
    use crate::git::GitService;
    use crate::tasks::TaskRunner;
    use std::collections::HashMap;
    use std::sync::mpsc::channel;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn status_codes() {
        let all = [
            (FileStatus::Unmodified, 0),
            (FileStatus::Modified, 1),
            (FileStatus::Added, 2),
            (FileStatus::Deleted, 3),
            (FileStatus::Renamed, 4),
            (FileStatus::Untracked, 5),
            (FileStatus::Conflicted, 6),
            (FileStatus::Ignored, ST_IGNORED),
        ];
        for (s, c) in all {
            assert_eq!(status_code(s), c);
        }
    }

    fn head(name: Option<&str>, oid: Option<&str>, detached: bool) -> BranchHeader {
        BranchHeader {
            oid: oid.map(Into::into),
            head: name.map(Into::into),
            detached,
            ..Default::default()
        }
    }

    #[test]
    fn badge_detached_on_tag_shows_tag() {
        let mut h = head(None, Some("abcdef0123"), true);
        assert_eq!(RepoBadge::build(&h, 0, false, None).branch, "abcdef0");
        h.tag = Some("v1.0".into());
        let b = RepoBadge::build(&h, 0, false, None);
        assert_eq!(b.branch, "v1.0");
        assert!(b.detached);
    }

    #[test]
    fn badge_plain_branch() {
        let b = RepoBadge::build(&head(Some("main"), Some("abc"), false), 0, false, None);
        assert_eq!(b.branch, "main");
        assert!(b.is_repo() && !b.detached && !b.limited);
        assert_eq!(
            (b.sync.as_str(), b.operation.as_str(), b.conflicts.as_str()),
            ("", "", "")
        );
    }

    #[test]
    fn badge_ahead_behind() {
        let mut h = head(Some("dev"), Some("abc"), false);
        h.ahead = Some(2);
        h.behind = Some(0);
        assert_eq!(RepoBadge::build(&h, 0, false, None).sync, "\u{2191}2");
        h.behind = Some(3);
        assert_eq!(
            RepoBadge::build(&h, 0, false, None).sync,
            "\u{2191}2 \u{2193}3"
        );
        h.ahead = Some(0);
        assert_eq!(RepoBadge::build(&h, 0, false, None).sync, "\u{2193}3");
    }

    #[test]
    fn badge_detached_shows_short_sha() {
        let h = head(None, Some("0123456789abcdef"), true);
        let b = RepoBadge::build(&h, 0, false, None);
        assert_eq!(b.branch, "0123456");
        assert!(b.detached);
    }

    #[test]
    fn badge_operation_conflicts_limited() {
        let h = head(Some("main"), Some("abc"), false);
        let b = RepoBadge::build(&h, 1, true, Some(Operation::Merge));
        assert_eq!(b.operation, "MERGING");
        assert_eq!(b.conflicts, "1 conflict");
        assert!(b.limited);
        let b = RepoBadge::build(&h, 4, false, Some(Operation::Rebase));
        assert_eq!(
            (b.operation.as_str(), b.conflicts.as_str()),
            ("REBASING", "4 conflicts")
        );
        assert_eq!(operation_label(Operation::CherryPick), "CHERRY-PICKING");
    }

    #[test]
    fn badge_unborn_and_unknown() {
        // unborn branch: name known, no oid
        let b = RepoBadge::build(&head(Some("main"), None, false), 0, false, None);
        assert_eq!(b.branch, "main");
        let b = RepoBadge::build(&head(None, None, false), 0, false, None);
        assert_eq!(b.branch, "(unknown)");
        assert!(!RepoBadge::default().is_repo());
    }

    #[test]
    fn coalescer_schedules_once_per_burst() {
        let c = Coalescer::default();
        assert!(c.push(Path::new("/a")));
        assert!(!c.push(Path::new("/b")));
        assert!(!c.push(Path::new("/a")));
        assert_eq!(c.take(), vec![PathBuf::from("/a"), PathBuf::from("/b")]);
        assert!(c.push(Path::new("/a")));
        assert_eq!(c.take(), vec![PathBuf::from("/a")]);
        assert!(c.take().is_empty());
    }

    #[test]
    fn affects_is_prefix_either_way() {
        assert!(affects(Path::new("/r"), Path::new("/r/sub")));
        assert!(affects(Path::new("/r"), Path::new("/r")));
        assert!(affects(Path::new("/r/inner"), Path::new("/r")));
        assert!(!affects(Path::new("/r"), Path::new("/other")));
        assert!(!affects(Path::new("/r"), Path::new("/rx")));
    }

    struct Fake(HashMap<PathBuf, FileStatus>);
    impl StatusProvider for Fake {
        fn status_of(&self, p: &Path) -> Option<FileStatus> {
            self.0.get(p).copied()
        }
        fn branch_of(&self, _: &Path) -> Option<String> {
            None
        }
    }

    fn entry(name: &str) -> FsEntry {
        FsEntry {
            name: name.into(),
            path: PathBuf::from("/r").join(name),
            kind: crate::fsmodel::EntryKind::File,
            link_target_is_dir: false,
            link_broken: false,
            symlink_target: None,
            size: 0,
            modified: None,
            mode: 0,
            hidden: false,
        }
    }

    #[test]
    fn statuses_align_with_rows() {
        let mut m = HashMap::new();
        m.insert(PathBuf::from("/r/a"), FileStatus::Modified);
        m.insert(PathBuf::from("/r/c"), FileStatus::Ignored);
        let f = Fake(m);
        let es = [entry("a"), entry("b"), entry("c")];
        assert_eq!(statuses_for(&f, &es, true, true), vec![0, 1, 0, 7]);
        assert_eq!(statuses_for(&f, &es, false, true), vec![1, 0, 7]);
        assert_eq!(statuses_for(&f, &es, true, false), vec![0, 0, 0, 0]);
    }

    #[test]
    fn stamp_changes_with_commit_and_git_dir_resolution() {
        let r = TestRepo::new();
        assert_eq!(git_dir_of(&r.dir), Some(r.dir.join(".git")));
        std::fs::write(r.dir.join("f"), "1").unwrap();
        r.commit_all("one");
        let s1 = repo_stamp(&r.dir);
        assert!(s1.head.is_some() && s1.reflog.is_some());
        std::thread::sleep(Duration::from_millis(1100));
        r.commit_all("two");
        assert_ne!(repo_stamp(&r.dir), s1);
        assert_eq!(
            repo_stamp(Path::new("/nonexistent-x")),
            RepoStamp::default()
        );
        // gitdir file
        let d = r.dir.join("wt");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(".git"), "gitdir: ../.git\n").unwrap();
        assert_eq!(git_dir_of(&d), Some(d.join("../.git")));
    }

    #[test]
    fn real_repo_rows_get_statuses_after_refresh() {
        let r = TestRepo::new();
        let w = &r.dir;
        std::fs::create_dir_all(w.join("sub/deep")).unwrap();
        for f in ["mod.txt", "del.txt", "sub/deep/inner.txt", "keep.txt"] {
            std::fs::write(w.join(f), "x").unwrap();
        }
        std::fs::write(w.join(".gitignore"), "*.log\n").unwrap();
        r.commit_all("base");
        std::fs::write(w.join("mod.txt"), "changed").unwrap();
        std::fs::write(w.join("sub/deep/inner.txt"), "changed").unwrap();
        std::fs::write(w.join("new.txt"), "n").unwrap();
        r.git(&["add", "new.txt"]);
        std::fs::write(w.join("u.txt"), "u").unwrap();
        std::fs::write(w.join("x.log"), "i").unwrap();

        let cfg = StatusConfig {
            debounce: Duration::from_millis(50),
            extra_env: hermetic_env(&r.home()),
            ..Default::default()
        };
        let svc =
            GitStatusService::with_config(Arc::new(TaskRunner::new(2)), GitService::new(), cfg);
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        svc.on_refreshed(move |p| {
            let _ = tx.lock().unwrap().send(p.to_path_buf());
        });
        assert!(svc.refresh(w));
        rx.recv_timeout(Duration::from_secs(20)).unwrap();

        let entries = list_dir(
            w,
            &ListOptions {
                show_hidden: false,
                ..Default::default()
            },
        )
        .unwrap();
        let codes = statuses_for(&svc, &entries, true, svc.ensure(w).is_some());
        let by_name: HashMap<&str, i32> = entries
            .iter()
            .zip(codes.iter().skip(1))
            .map(|(e, c)| (e.name.as_str(), *c))
            .collect();
        assert_eq!(codes[0], 0);
        assert_eq!(by_name["mod.txt"], 1);
        assert_eq!(by_name["new.txt"], 2);
        assert_eq!(by_name["u.txt"], 5);
        assert_eq!(by_name["x.log"], 7);
        assert_eq!(by_name["keep.txt"], 0);
        assert_eq!(by_name["sub"], 1, "folder shows the worst status below");
        let badge = RepoBadge::from_summary(&svc.summary(w).unwrap());
        assert_eq!(badge.branch, "main");

        // outside a repository nothing is reported
        let outside = crate::git::testutil::unique_dir("outside");
        std::fs::write(outside.join("f"), "x").unwrap();
        let es = list_dir(&outside, &ListOptions::default()).unwrap();
        assert!(svc.ensure(&outside).is_none());
        assert!(statuses_for(&svc, &es, false, false)
            .iter()
            .all(|c| *c == 0));
        let _ = std::fs::remove_dir_all(outside);
    }
}
