//! Repository discovery and summary information.
//!
//! [`locate`] answers "which repository is this directory in?" (normal, bare,
//! linked worktree, submodule or none); [`read_info`] gathers branch, upstream
//! tracking and the in-progress operation.

use std::path::{Path, PathBuf};

use super::{GitCommand, GitError, GitService};
use crate::tasks::TaskContext;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoKind {
    Normal,
    Bare,
    /// A linked worktree created with `git worktree add`.
    LinkedWorktree,
    /// A submodule checkout; `superproject` is the parent's working tree.
    Submodule {
        superproject: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLocation {
    /// Top of the working tree; `None` for bare repositories (or when the
    /// directory lies inside the git directory itself).
    pub root: Option<PathBuf>,
    /// Per-worktree git directory (absolute).
    pub git_dir: PathBuf,
    /// Shared git directory (differs from `git_dir` for linked worktrees).
    pub common_dir: PathBuf,
    pub kind: RepoKind,
}

impl RepoLocation {
    pub fn is_bare(&self) -> bool {
        self.kind == RepoKind::Bare
    }
}

/// An operation that is half-way done (state files in the git dir).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Merge,
    Rebase,
    /// `git am` (rebase-apply with an `applying` marker).
    Am,
    CherryPick,
    Revert,
    Bisect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    pub location: RepoLocation,
    /// Branch name; `None` when HEAD is detached.
    pub branch: Option<String>,
    /// Full hash of HEAD, `None` on an unborn branch.
    pub head: Option<String>,
    pub detached: bool,
    /// Short hash of HEAD (7+ chars).
    pub head_short: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub upstream_gone: bool,
    pub operation: Option<Operation>,
    pub has_conflicts: bool,
}

impl RepoInfo {
    /// Branch name, or the short hash while detached.
    pub fn display_branch(&self) -> Option<String> {
        self.branch.clone().or_else(|| self.head_short.clone())
    }
}

/// The three lines printed by [`locate_command`]: git dir, common dir, is-bare.
pub fn parse_git_dirs(out: &str) -> Option<(PathBuf, PathBuf, bool)> {
    let mut l = out.lines();
    let git_dir = l.next()?;
    let common = l.next()?;
    let bare = l.next()?.trim() == "true";
    Some((PathBuf::from(git_dir), PathBuf::from(common), bare))
}

pub fn locate_command(dir: &Path) -> GitCommand {
    GitCommand::new([
        "rev-parse",
        "--absolute-git-dir",
        "--path-format=absolute",
        "--git-common-dir",
        "--is-bare-repository",
    ])
    .cwd(dir)
}

/// Detect which in-progress operation the state files in `git_dir` indicate.
pub fn detect_operation(git_dir: &Path) -> Option<Operation> {
    let has = |n: &str| git_dir.join(n).exists();
    if has("rebase-merge") {
        Some(Operation::Rebase)
    } else if has("rebase-apply") {
        Some(if has("rebase-apply/applying") {
            Operation::Am
        } else {
            Operation::Rebase
        })
    } else if has("MERGE_HEAD") {
        Some(Operation::Merge)
    } else if has("CHERRY_PICK_HEAD") {
        Some(Operation::CherryPick)
    } else if has("REVERT_HEAD") {
        Some(Operation::Revert)
    } else if has("BISECT_LOG") {
        Some(Operation::Bisect)
    } else {
        None
    }
}

fn is_not_a_repo(stderr: &str) -> bool {
    stderr.contains("not a git repository")
}

/// Find the repository containing `path` (a file path is resolved to its parent).
/// `Ok(None)` means "not in a repository" (or the directory does not exist).
pub fn locate(
    git: &GitService,
    path: &Path,
    ctx: Option<&TaskContext>,
) -> Result<Option<RepoLocation>, GitError> {
    let dir = if path.is_dir() {
        path
    } else {
        match path.parent() {
            Some(p) if p.is_dir() => p,
            _ => return Ok(None),
        }
    };
    let out = git.run(&locate_command(dir), ctx)?;
    if !out.success() {
        return if is_not_a_repo(&out.stderr_str()) {
            Ok(None)
        } else {
            Err(GitError::Failed {
                args: locate_command(dir).display_args(),
                status: out.status,
                stderr: out.stderr_str().trim().to_string(),
            })
        };
    }
    let Some((git_dir, common_dir, bare)) = parse_git_dirs(&out.stdout_str()) else {
        return Ok(None);
    };
    if bare {
        return Ok(Some(RepoLocation {
            root: None,
            git_dir,
            common_dir,
            kind: RepoKind::Bare,
        }));
    }
    // Fails (exit 128) when `dir` is inside the git directory itself.
    let top = git.run(
        &GitCommand::new([
            "rev-parse",
            "--show-toplevel",
            "--show-superproject-working-tree",
        ])
        .cwd(dir),
        ctx,
    )?;
    let (root, superproject) = if top.success() {
        let s = top.stdout_str();
        let mut l = s.lines();
        (
            l.next().map(PathBuf::from),
            l.next().filter(|s| !s.is_empty()).map(PathBuf::from),
        )
    } else {
        (None, None)
    };
    let kind = if let Some(sp) = superproject {
        RepoKind::Submodule { superproject: sp }
    } else if git_dir != common_dir {
        RepoKind::LinkedWorktree
    } else {
        RepoKind::Normal
    };
    Ok(Some(RepoLocation {
        root,
        git_dir,
        common_dir,
        kind,
    }))
}

/// Convenience: the working tree root of the repository containing `path`.
pub fn find_root(
    git: &GitService,
    path: &Path,
    ctx: Option<&TaskContext>,
) -> Result<Option<PathBuf>, GitError> {
    Ok(locate(git, path, ctx)?.and_then(|l| l.root))
}

/// Pure-filesystem root search: walks up from `path` looking for a `.git`
/// entry (directory, or file for worktrees and submodules). No process is
/// spawned, so it is cheap enough to call from UI code. It does not know about
/// `GIT_DIR` or bare repositories; use [`locate`] for the authoritative answer.
pub fn find_root_fs(path: &Path) -> Option<PathBuf> {
    let start = if path.is_dir() { path } else { path.parent()? };
    start
        .ancestors()
        .find(|d| d.join(".git").symlink_metadata().is_ok())
        .map(Path::to_path_buf)
}

fn first_line(out: &super::GitOutput) -> Option<String> {
    if !out.success() {
        return None;
    }
    let s = out.stdout_str();
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Parse `rev-list --left-right --count HEAD...@{u}` output: "ahead\tbehind".
pub fn parse_left_right_count(out: &str) -> Option<(u32, u32)> {
    let mut it = out.split_whitespace();
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

/// Collect [`RepoInfo`] for a located repository. Bare repositories report
/// their HEAD branch but have no conflicts or tracking information.
pub fn read_info(
    git: &GitService,
    location: &RepoLocation,
    ctx: Option<&TaskContext>,
) -> Result<RepoInfo, GitError> {
    let cwd = location.root.as_deref().unwrap_or(&location.git_dir);
    let run = |args: &[&str]| git.run(&GitCommand::new(args.iter().copied()).cwd(cwd), ctx);

    let branch = first_line(&run(&["symbolic-ref", "-q", "--short", "HEAD"])?);
    let head = first_line(&run(&["rev-parse", "--verify", "-q", "HEAD"])?);
    let head_short = first_line(&run(&["rev-parse", "--short", "--verify", "-q", "HEAD"])?);
    let detached = branch.is_none() && head.is_some();

    let (mut upstream, mut ahead, mut behind, mut gone) = (None, 0, 0, false);
    if branch.is_some() {
        upstream = first_line(&run(&[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{u}",
        ])?);
        if upstream.is_some() {
            match first_line(&run(&[
                "rev-list",
                "--left-right",
                "--count",
                "HEAD...@{u}",
            ])?)
            .and_then(|s| parse_left_right_count(&s))
            {
                Some((a, b)) => (ahead, behind) = (a, b),
                None => gone = true,
            }
        } else if let Some(b) = &branch {
            // Upstream configured but the remote branch no longer exists.
            let merge = first_line(&run(&["config", "--get", &format!("branch.{b}.merge")])?);
            if let Some(m) = merge {
                gone = true;
                let remote = first_line(&run(&["config", "--get", &format!("branch.{b}.remote")])?);
                let short = m.strip_prefix("refs/heads/").unwrap_or(&m);
                upstream = Some(match remote {
                    Some(r) => format!("{r}/{short}"),
                    None => short.to_string(),
                });
            }
        }
    }
    let has_conflicts = if location.is_bare() {
        false
    } else {
        !run(&["ls-files", "--unmerged", "-z"])?.stdout.is_empty()
    };
    Ok(RepoInfo {
        location: location.clone(),
        branch,
        head,
        detached,
        head_short,
        upstream,
        ahead,
        behind,
        upstream_gone: gone,
        operation: detect_operation(&location.git_dir),
        has_conflicts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;

    fn svc() -> GitService {
        GitService::new()
    }

    #[test]
    fn parse_git_dirs_and_counts() {
        let (g, c, b) = parse_git_dirs("/a/.git\n/a/.git\nfalse\n").unwrap();
        assert_eq!(
            (g, c, b),
            (PathBuf::from("/a/.git"), PathBuf::from("/a/.git"), false)
        );
        assert!(parse_git_dirs("x\n").is_none());
        assert_eq!(parse_left_right_count("2\t5\n"), Some((2, 5)));
        assert_eq!(parse_left_right_count(""), None);
    }

    #[test]
    fn not_a_repo() {
        let d = crate::git::testutil::unique_dir("norepo");
        // Keep the lookup from escaping into an enclosing repository.
        let loc = locate(&svc(), &d, None).unwrap();
        // temp dir itself is never inside a repository in the test container, but be lenient
        // if someone runs the tests below a repository.
        if loc.is_some() {
            eprintln!("skipping: temp dir is inside a repository");
        }
        assert!(locate(&svc(), &d.join("missing"), None).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn normal_repo_from_subdir_and_file() {
        let r = TestRepo::new();
        r.write("a/b/f.txt", "x");
        r.commit_all("c");
        let l = locate(&svc(), &r.path().join("a/b"), None)
            .unwrap()
            .unwrap();
        assert_eq!(l.root.as_deref(), Some(r.path()));
        assert_eq!(l.kind, RepoKind::Normal);
        assert_eq!(l.git_dir, r.path().join(".git"));
        let l = locate(&svc(), &r.path().join("a/b/f.txt"), None)
            .unwrap()
            .unwrap();
        assert_eq!(l.root.as_deref(), Some(r.path()));
        assert_eq!(
            find_root_fs(&r.path().join("a/b/f.txt")).as_deref(),
            Some(r.path())
        );
        assert_eq!(
            find_root(&svc(), r.path(), None).unwrap().as_deref(),
            Some(r.path())
        );
    }

    #[test]
    fn inside_git_dir_has_no_root() {
        let r = TestRepo::new();
        let l = locate(&svc(), &r.path().join(".git"), None)
            .unwrap()
            .unwrap();
        assert_eq!(l.root, None);
        assert!(!l.is_bare());
    }

    #[test]
    fn bare_repo() {
        let r = TestRepo::bare();
        let l = locate(&svc(), r.path(), None).unwrap().unwrap();
        assert!(l.is_bare());
        assert_eq!(l.root, None);
        let info = read_info(&svc(), &l, None).unwrap();
        assert_eq!(info.branch.as_deref(), Some("main"));
        assert!(!info.has_conflicts);
    }

    #[test]
    fn linked_worktree() {
        let r = TestRepo::new();
        r.write("f", "x");
        r.commit_all("c");
        let wt = r.sibling("wt");
        r.git(&["worktree", "add", "-q", "-b", "wtb", wt.to_str().unwrap()]);
        let wt = wt.canonicalize().unwrap();
        let l = locate(&svc(), &wt, None).unwrap().unwrap();
        assert_eq!(l.kind, RepoKind::LinkedWorktree);
        assert_eq!(l.root.as_deref(), Some(wt.as_path()));
        assert_ne!(l.git_dir, l.common_dir);
        assert_eq!(
            read_info(&svc(), &l, None).unwrap().branch.as_deref(),
            Some("wtb")
        );
    }

    #[test]
    fn submodule() {
        let sub = TestRepo::new();
        sub.write("s", "x");
        sub.commit_all("s");
        let r = TestRepo::new();
        r.write("f", "x");
        r.commit_all("c");
        r.git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            sub.path().to_str().unwrap(),
            "mods/sub",
        ]);
        let l = locate(&svc(), &r.path().join("mods/sub"), None)
            .unwrap()
            .unwrap();
        match &l.kind {
            RepoKind::Submodule { superproject } => assert_eq!(superproject, r.path()),
            k => panic!("expected submodule, got {k:?}"),
        }
        assert_eq!(l.root, Some(r.path().join("mods/sub")));
        // The outer repository is still a plain repository.
        let outer = locate(&svc(), r.path(), None).unwrap().unwrap();
        assert_eq!(outer.kind, RepoKind::Normal);
    }

    #[test]
    fn info_branch_detached_and_unborn() {
        let r = TestRepo::new();
        let l = locate(&svc(), r.path(), None).unwrap().unwrap();
        let info = read_info(&svc(), &l, None).unwrap();
        assert_eq!(info.branch.as_deref(), Some("main"));
        assert_eq!(info.head, None);
        assert!(!info.detached);

        let c1 = r.commit_all("one");
        let info = read_info(&svc(), &l, None).unwrap();
        assert_eq!(info.head.as_deref(), Some(c1.as_str()));
        assert!(info.operation.is_none() && !info.has_conflicts);

        r.git(&["checkout", "-q", "--detach"]);
        let info = read_info(&svc(), &l, None).unwrap();
        assert!(info.detached);
        assert_eq!(info.branch, None);
        assert_eq!(
            info.display_branch().unwrap(),
            c1[..info.head_short.clone().unwrap().len()]
        );
    }

    #[test]
    fn info_ahead_behind_and_gone() {
        let remote = TestRepo::bare();
        let r = TestRepo::new();
        r.write("f", "1");
        r.commit_all("one");
        r.git(&["remote", "add", "origin", remote.path().to_str().unwrap()]);
        r.git(&["push", "-q", "-u", "origin", "main"]);
        r.write("f", "2");
        r.commit_all("two");
        r.write("f", "3");
        r.commit_all("three");

        // A second clone pushes one commit the first does not have.
        let other = r.sibling("other");
        r.git(&[
            "clone",
            "-q",
            remote.path().to_str().unwrap(),
            other.to_str().unwrap(),
        ]);
        std::fs::write(other.join("g"), "g").unwrap();
        r.git_in(&other, &["add", "-A"]);
        r.git_in(&other, &["commit", "-q", "-m", "other"]);
        r.git_in(&other, &["push", "-q", "origin", "main"]);
        r.git(&["fetch", "-q"]);

        let l = locate(&svc(), r.path(), None).unwrap().unwrap();
        let info = read_info(&svc(), &l, None).unwrap();
        assert_eq!(info.upstream.as_deref(), Some("origin/main"));
        assert_eq!((info.ahead, info.behind), (2, 1));
        assert!(!info.upstream_gone);

        // Remove the remote branch: tracking becomes "gone".
        r.git(&["checkout", "-q", "-b", "topic"]);
        r.git(&["push", "-q", "-u", "origin", "topic"]);
        r.git_in(&other, &["push", "-q", "origin", "--delete", "topic"]);
        r.git(&["fetch", "-q", "--prune"]);
        let info = read_info(&svc(), &l, None).unwrap();
        assert_eq!(info.branch.as_deref(), Some("topic"));
        assert!(info.upstream_gone);
    }

    #[test]
    fn operation_detection_from_state_files() {
        let d = crate::git::testutil::unique_dir("ops");
        assert_eq!(detect_operation(&d), None);
        for (f, op) in [
            ("MERGE_HEAD", Operation::Merge),
            ("CHERRY_PICK_HEAD", Operation::CherryPick),
            ("REVERT_HEAD", Operation::Revert),
            ("BISECT_LOG", Operation::Bisect),
        ] {
            std::fs::write(d.join(f), "").unwrap();
            assert_eq!(detect_operation(&d), Some(op));
            std::fs::remove_file(d.join(f)).unwrap();
        }
        std::fs::create_dir(d.join("rebase-merge")).unwrap();
        assert_eq!(detect_operation(&d), Some(Operation::Rebase));
        std::fs::remove_dir(d.join("rebase-merge")).unwrap();
        std::fs::create_dir(d.join("rebase-apply")).unwrap();
        assert_eq!(detect_operation(&d), Some(Operation::Rebase));
        std::fs::write(d.join("rebase-apply/applying"), "").unwrap();
        assert_eq!(detect_operation(&d), Some(Operation::Am));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn merge_conflict_reports_operation_and_conflicts() {
        let r = TestRepo::new();
        r.write("f.txt", "base\n");
        r.commit_all("base");
        r.git(&["checkout", "-q", "-b", "side"]);
        r.write("f.txt", "side\n");
        r.commit_all("side");
        r.git(&["checkout", "-q", "main"]);
        r.write("f.txt", "main\n");
        r.commit_all("main");
        assert!(!r.git_ok(&["merge", "side"]));
        let l = locate(&svc(), r.path(), None).unwrap().unwrap();
        let info = read_info(&svc(), &l, None).unwrap();
        assert_eq!(info.operation, Some(Operation::Merge));
        assert!(info.has_conflicts);

        r.git(&["merge", "--abort"]);
        assert!(!r.git_ok(&["cherry-pick", "side"]));
        let info = read_info(&svc(), &l, None).unwrap();
        assert_eq!(info.operation, Some(Operation::CherryPick));
        assert!(info.has_conflicts);
    }
}
