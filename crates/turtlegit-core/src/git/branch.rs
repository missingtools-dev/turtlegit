//! Branch listing (local + remote-tracking) and command builders.
//!
//! Builders only construct [`GitCommand`]s; running them (and refreshing the
//! UI afterwards) is the caller's job. Names are passed after
//! `--end-of-options` where git supports it, so a branch called `-x` cannot be
//! mistaken for an option.

use std::path::Path;

use super::GitCommand;

const FORMAT: &str = "--format=%(refname)%00%(objectname)%00%(HEAD)%00%(upstream)%00%(upstream:track,nobracket)%00%(committerdate:unix)%00%(contents:subject)%00%(symref)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    /// Short name: `feature/x` or `origin/main`.
    pub name: String,
    pub full_ref: String,
    pub is_remote: bool,
    pub is_current: bool,
    /// Tip commit hash.
    pub commit: String,
    /// Short name of the upstream (`origin/main`) for local branches.
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    /// The configured upstream no longer exists.
    pub upstream_gone: bool,
    /// Committer time of the tip, unix seconds.
    pub last_commit_time: i64,
    pub last_commit_subject: String,
}

pub fn list_command(cwd: &Path) -> GitCommand {
    GitCommand::new([
        "for-each-ref",
        FORMAT,
        "--sort=-committerdate",
        "refs/heads",
        "refs/remotes",
    ])
    .cwd(cwd)
}

/// Parse `%(upstream:track,nobracket)`: `ahead 1, behind 2`, `gone`, ``.
pub fn parse_track(s: &str) -> (u32, u32, bool) {
    let s = s.trim();
    if s == "gone" {
        return (0, 0, true);
    }
    let (mut a, mut b) = (0, 0);
    for part in s.split(", ") {
        if let Some(n) = part.strip_prefix("ahead ") {
            a = n.parse().unwrap_or(0);
        } else if let Some(n) = part.strip_prefix("behind ") {
            b = n.parse().unwrap_or(0);
        }
    }
    (a, b, false)
}

pub fn parse_list(bytes: &[u8]) -> Vec<Branch> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let f: Vec<&str> = line.splitn(8, '\0').collect();
        if f.len() < 8 {
            continue;
        }
        let full = f[0];
        let (name, is_remote) = if let Some(n) = full.strip_prefix("refs/heads/") {
            (n, false)
        } else if let Some(n) = full.strip_prefix("refs/remotes/") {
            (n, true)
        } else {
            continue;
        };
        // `refs/remotes/origin/HEAD` is a symbolic ref, not a branch.
        if !f[7].is_empty() {
            continue;
        }
        let (ahead, behind, gone) = parse_track(f[4]);
        out.push(Branch {
            name: name.to_string(),
            full_ref: full.to_string(),
            is_remote,
            is_current: f[2] == "*",
            commit: f[1].to_string(),
            upstream: (!f[3].is_empty()).then(|| short_ref(f[3])),
            ahead,
            behind,
            upstream_gone: gone,
            last_commit_time: f[5].parse().unwrap_or(0),
            last_commit_subject: f[6].to_string(),
        });
    }
    out
}

fn short_ref(r: &str) -> String {
    r.strip_prefix("refs/remotes/")
        .or_else(|| r.strip_prefix("refs/heads/"))
        .unwrap_or(r)
        .to_string()
}

// ---- command builders -------------------------------------------------------

fn cmd(cwd: &Path, args: &[&str]) -> GitCommand {
    GitCommand::new(args.iter().copied()).cwd(cwd)
}

/// `git branch <name> [<start>]` (does not switch).
pub fn create(cwd: &Path, name: &str, start: Option<&str>) -> GitCommand {
    let mut a = vec!["branch", "--end-of-options", name];
    a.extend(start);
    cmd(cwd, &a)
}

/// `git switch -c <name> [<start>]`.
pub fn create_and_switch(cwd: &Path, name: &str, start: Option<&str>) -> GitCommand {
    let mut a = vec!["switch", "-c", name];
    a.extend(start);
    cmd(cwd, &a)
}

/// `git branch -d/-D <name>`.
pub fn delete(cwd: &Path, name: &str, force: bool) -> GitCommand {
    cmd(
        cwd,
        &[
            "branch",
            if force { "-D" } else { "-d" },
            "--end-of-options",
            name,
        ],
    )
}

/// `git merge-base --is-ancestor refs/heads/<name> HEAD`: exit 0 = already merged into HEAD.
pub fn is_merged_into_head(cwd: &Path, name: &str) -> GitCommand {
    let full = format!("refs/heads/{name}");
    cmd(cwd, &["merge-base", "--is-ancestor", &full, "HEAD"])
}

/// Delete a remote-tracking branch on the remote: `git push <remote> --delete <name>`.
pub fn delete_remote(cwd: &Path, remote: &str, name: &str) -> GitCommand {
    cmd(cwd, &["push", remote, "--delete", "--end-of-options", name])
}

/// `git branch -m <old> <new>`.
pub fn rename(cwd: &Path, old: &str, new: &str) -> GitCommand {
    cmd(cwd, &["branch", "-m", "--end-of-options", old, new])
}

/// `git switch <branch>` (a remote-only name creates a tracking branch via DWIM).
pub fn switch(cwd: &Path, branch: &str) -> GitCommand {
    cmd(cwd, &["switch", "--end-of-options", branch])
}

/// `git switch --detach <rev>`.
pub fn switch_detached(cwd: &Path, rev: &str) -> GitCommand {
    cmd(cwd, &["switch", "--detach", "--end-of-options", rev])
}

/// `git checkout <rev> -- <paths>`: restore files from a revision.
pub fn checkout_paths(cwd: &Path, rev: &str, paths: &[&Path]) -> GitCommand {
    let mut c = cmd(cwd, &["checkout", "--end-of-options", rev, "--"]);
    c.args
        .extend(paths.iter().map(|p| p.as_os_str().to_owned()));
    c
}

/// `git branch --set-upstream-to=<upstream> <branch>`.
pub fn set_upstream(cwd: &Path, branch: &str, upstream: &str) -> GitCommand {
    let to = format!("--set-upstream-to={upstream}");
    cmd(cwd, &["branch", &to, "--end-of-options", branch])
}

/// `git branch --unset-upstream <branch>`.
pub fn unset_upstream(cwd: &Path, branch: &str) -> GitCommand {
    cmd(
        cwd,
        &["branch", "--unset-upstream", "--end-of-options", branch],
    )
}

/// `git check-ref-format --branch <name>`: exit 0 when the name is valid.
pub fn check_name(cwd: &Path, name: &str) -> GitCommand {
    cmd(cwd, &["check-ref-format", "--branch", name])
}

#[cfg(test)]
#[allow(clippy::octal_escapes)] // NUL separators in byte fixtures
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::git::GitService;

    fn svc() -> GitService {
        GitService::new()
    }

    fn run(r: &TestRepo, c: GitCommand) {
        // Add the hermetic env (identity) to builder output.
        let mut c = c;
        for (k, v) in crate::git::testutil::hermetic_env(&r.home()) {
            c = c.env(k, v);
        }
        svc().run_checked(&c, None).unwrap();
    }

    fn list(r: &TestRepo) -> Vec<Branch> {
        parse_list(
            &svc()
                .run_checked(&list_command(r.path()), None)
                .unwrap()
                .stdout,
        )
    }

    #[test]
    fn merged_check_tells_merged_from_unmerged() {
        let r = TestRepo::new();
        r.write("f", "1");
        r.commit_all("one");
        run(&r, create(r.path(), "merged", None));
        run(&r, create_and_switch(r.path(), "ahead", None));
        r.write("f", "2");
        r.commit_all("two");
        run(&r, switch(r.path(), "main"));
        let ok = |n: &str| {
            svc()
                .run(&is_merged_into_head(r.path(), n), None)
                .unwrap()
                .success()
        };
        assert!(ok("merged"));
        assert!(!ok("ahead"));
    }

    #[test]
    fn track_fixture() {
        assert_eq!(parse_track("ahead 2, behind 3"), (2, 3, false));
        assert_eq!(parse_track("ahead 2"), (2, 0, false));
        assert_eq!(parse_track("behind 4"), (0, 4, false));
        assert_eq!(parse_track("gone"), (0, 0, true));
        assert_eq!(parse_track(""), (0, 0, false));
    }

    #[test]
    fn list_fixture_skips_symref() {
        let s = "refs/heads/main\0abc\0*\0refs/remotes/origin/main\0ahead 1\0100\0subj\0\n\
                 refs/remotes/origin/HEAD\0abc\0 \0\0\0100\0subj\0refs/remotes/origin/main\n\
                 refs/remotes/origin/main\0abc\0 \0\0\0100\0subj\0\n";
        let b = parse_list(s.as_bytes());
        assert_eq!(b.len(), 2);
        assert!(b[0].is_current && !b[0].is_remote);
        assert_eq!(b[0].upstream.as_deref(), Some("origin/main"));
        assert_eq!(b[0].ahead, 1);
        assert!(b[1].is_remote);
        assert_eq!(b[1].name, "origin/main");
    }

    #[test]
    fn builders_against_real_repo() {
        let remote = TestRepo::bare();
        let r = TestRepo::new();
        r.write("f", "1");
        r.commit_all("one");
        r.git(&["remote", "add", "origin", remote.path().to_str().unwrap()]);
        r.git(&["push", "-q", "-u", "origin", "main"]);

        run(&r, create(r.path(), "feature/x", None));
        run(&r, create(r.path(), "feat/dash", Some("main")));
        // `-dash` is not a valid branch name; it must be rejected, not parsed as an option.
        assert!(svc()
            .run_checked(&create(r.path(), "-dash", None), None)
            .is_err());
        run(&r, create_and_switch(r.path(), "topic", Some("main")));
        r.write("f", "2");
        r.commit_all("two");
        run(&r, rename(r.path(), "feature/x", "feature/y"));
        run(&r, set_upstream(r.path(), "feature/y", "origin/main"));

        let bs = list(&r);
        let by = |n: &str| {
            bs.iter()
                .find(|b| b.name == n)
                .unwrap_or_else(|| panic!("{n}"))
        };
        assert!(by("topic").is_current);
        assert!(!by("main").is_current);
        assert!(by("feat/dash").upstream.is_none());
        assert_eq!(by("feature/y").upstream.as_deref(), Some("origin/main"));
        assert!(by("origin/main").is_remote);
        assert_eq!(by("topic").last_commit_subject, "two");
        assert!(by("topic").last_commit_time > 1_000_000_000);
        assert!(bs.iter().all(|b| b.name != "feature/x"));

        run(&r, unset_upstream(r.path(), "feature/y"));
        assert!(list(&r)
            .iter()
            .find(|b| b.name == "feature/y")
            .unwrap()
            .upstream
            .is_none());

        run(&r, switch(r.path(), "main"));
        assert!(
            list(&r)
                .iter()
                .find(|b| b.name == "main")
                .unwrap()
                .is_current
        );
        // unmerged branch needs force
        assert!(svc()
            .run_checked(&delete(r.path(), "topic", false), None)
            .is_err());
        run(&r, delete(r.path(), "topic", true));
        run(&r, delete(r.path(), "feat/dash", false));
        run(&r, switch_detached(r.path(), "main"));
        assert!(list(&r).iter().all(|b| !b.is_current));

        // remote delete + DWIM tracking branch
        r.git(&["push", "-q", "origin", "main:refs/heads/remote-only"]);
        r.git(&["fetch", "-q"]);
        run(&r, switch(r.path(), "remote-only"));
        let b = list(&r);
        let ro = b
            .iter()
            .find(|b| b.name == "remote-only" && !b.is_remote)
            .unwrap();
        assert_eq!(ro.upstream.as_deref(), Some("origin/remote-only"));
        run(&r, switch(r.path(), "main"));
        run(&r, delete_remote(r.path(), "origin", "remote-only"));
        r.git(&["fetch", "-q", "--prune"]);
        let b = list(&r);
        let ro = b
            .iter()
            .find(|b| b.name == "remote-only" && !b.is_remote)
            .unwrap();
        assert!(ro.upstream_gone);
    }

    #[test]
    fn checkout_paths_restores_file() {
        let r = TestRepo::new();
        r.write("a b.txt", "v1\n");
        r.commit_all("one");
        r.write("a b.txt", "v2\n");
        run(
            &r,
            checkout_paths(r.path(), "HEAD", &[Path::new("a b.txt")]),
        );
        assert_eq!(
            std::fs::read_to_string(r.path().join("a b.txt")).unwrap(),
            "v1\n"
        );
    }

    #[test]
    fn name_validation() {
        let r = TestRepo::new();
        let ok = |n: &str| svc().run(&check_name(r.path(), n), None).unwrap().success();
        assert!(ok("feature/x"));
        assert!(!ok("bad name"));
        assert!(!ok("a..b"));
    }
}
