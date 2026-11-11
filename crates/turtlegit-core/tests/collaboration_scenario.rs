//! Cross-feature scenario with the real `git` binary and a hermetic environment:
//! clone -> change -> commit -> push to a bare remote -> pull in a second clone ->
//! conflict -> resolve (3-way engine for one file, `take_side` for another) ->
//! continue -> push -> the first clone pulls the merge. A second test aborts instead.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use turtlegit_core::git::conflict::{
    self, ConflictKind, ConflictRepo, LoadOptions, Side as ConflictSide,
};
use turtlegit_core::git::merge3::{self, Merge3Options, Resolution};
use turtlegit_core::git::operations::{self, OpAction, OpOutcome, Readiness};
use turtlegit_core::git::repo::Operation;
use turtlegit_core::git::GitService;

struct Sandbox {
    base: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "turtlegit-scenario-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(base.join("home")).unwrap();
        Self {
            base: base.canonicalize().unwrap(),
        }
    }

    fn env(&self, who: &str) -> Vec<(OsString, OsString)> {
        let kv = |k: &str, v: &str| (OsString::from(k), OsString::from(v));
        vec![
            kv("GIT_CONFIG_NOSYSTEM", "1"),
            kv("GIT_CONFIG_GLOBAL", "/dev/null"),
            (
                OsString::from("HOME"),
                self.base.join("home").into_os_string(),
            ),
            kv("GIT_AUTHOR_NAME", who),
            kv("GIT_AUTHOR_EMAIL", "user@example.com"),
            kv("GIT_COMMITTER_NAME", who),
            kv("GIT_COMMITTER_EMAIL", "user@example.com"),
            kv("GIT_TERMINAL_PROMPT", "0"),
            kv("GIT_EDITOR", "true"),
            kv("LC_ALL", "C"),
        ]
    }

    /// Run git as `who` in `dir`; returns (success, stdout).
    fn git(&self, who: &str, dir: &Path, args: &[&str]) -> (bool, String) {
        let mut c = Command::new("git");
        c.args(args).current_dir(dir).env_clear();
        if let Some(p) = std::env::var_os("PATH") {
            c.env("PATH", p);
        }
        for (k, v) in self.env(who) {
            c.env(k, v);
        }
        let out = c.output().expect("git runs");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    fn ok(&self, who: &str, dir: &Path, args: &[&str]) -> String {
        let (ok, out) = self.git(who, dir, args);
        assert!(ok, "git {args:?} failed in {}", dir.display());
        out
    }

    fn conflict_repo(&self, who: &str, dir: &Path) -> ConflictRepo {
        ConflictRepo::open(GitService::new(), dir, None)
            .expect("repository found")
            .with_env(self.env(who))
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

const BASE_TXT: &str = "one\ntwo\nthree\nfour\nfive\n";

/// Bare remote + clone `alice` (seeded, pushed) + clone `bob`; both then edit the same
/// lines of `story.txt` and `other.txt`, alice pushes first and bob is left behind.
fn diverged(sb: &Sandbox) -> (PathBuf, PathBuf, PathBuf) {
    let bare = sb.base.join("remote.git");
    let alice = sb.base.join("alice");
    let bob = sb.base.join("bob");
    sb.ok(
        "alice",
        &sb.base,
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );

    let url = bare.to_str().unwrap();
    sb.ok("alice", &sb.base, &["clone", "-q", url, "alice"]);
    sb.ok("alice", &alice, &["checkout", "-q", "-b", "main"]);
    std::fs::write(alice.join("story.txt"), BASE_TXT).unwrap();
    std::fs::write(alice.join("other.txt"), "a\nb\nc\n").unwrap();
    sb.ok("alice", &alice, &["add", "-A"]);
    sb.ok("alice", &alice, &["commit", "-q", "-m", "initial"]);
    sb.ok("alice", &alice, &["push", "-q", "-u", "origin", "main"]);

    sb.ok("bob", &sb.base, &["clone", "-q", url, "bob"]);

    std::fs::write(alice.join("story.txt"), "one\ntwo\nALICE\nfour\nfive\n").unwrap();
    std::fs::write(alice.join("other.txt"), "a\nALICE\nc\n").unwrap();
    sb.ok("alice", &alice, &["commit", "-q", "-am", "alice edits"]);
    sb.ok("alice", &alice, &["push", "-q"]);

    std::fs::write(bob.join("story.txt"), "one\ntwo\nBOB\nfour\nfive\n").unwrap();
    std::fs::write(bob.join("other.txt"), "a\nBOB\nc\n").unwrap();
    sb.ok("bob", &bob, &["commit", "-q", "-am", "bob edits"]);

    // Bob's push is rejected (not a fast-forward) and his pull conflicts.
    let (pushed, _) = sb.git("bob", &bob, &["push", "-q"]);
    assert!(!pushed, "push must be rejected before pulling");
    let (pulled, _) = sb.git("bob", &bob, &["pull", "-q", "--no-rebase"]);
    assert!(!pulled, "pull must stop on conflicts");
    (bare, alice, bob)
}

fn repo_op(repo: &ConflictRepo) -> Option<Operation> {
    turtlegit_core::git::repo::detect_operation(&repo.git_dir)
}

#[test]
fn clone_commit_push_pull_conflict_resolve_continue() {
    let sb = Sandbox::new("resolve");
    let (_bare, alice, bob) = diverged(&sb);
    let repo = sb.conflict_repo("bob", &bob);

    // Both files are listed as both-modified.
    let files = conflict::list_conflicts(&repo, None).unwrap();
    let names: Vec<_> = files.iter().map(|f| f.path.to_str().unwrap()).collect();
    assert_eq!(names, ["other.txt", "story.txt"]);
    assert!(files.iter().all(|f| f.kind == ConflictKind::BothModified));

    // Context: a merge, so Continue is blocked while conflicts remain.
    let snap = operations::load_snapshot(&repo, None).unwrap();
    assert_eq!(snap.operation(), Some(Operation::Merge));
    assert!(matches!(
        operations::continue_readiness(Operation::Merge, files.len()),
        Readiness::Blocked(_)
    ));

    // story.txt: 3-way engine, keep both sides (ours = bob, theirs = alice).
    let story = files
        .iter()
        .find(|f| f.path == Path::new("story.txt"))
        .unwrap();
    let sides = conflict::load_sides(&repo, story, &LoadOptions::default(), None).unwrap();
    let (base, ours, theirs) = (
        sides.base.as_ref().unwrap().text().unwrap(),
        sides.ours.as_ref().unwrap().text().unwrap(),
        sides.theirs.as_ref().unwrap().text().unwrap(),
    );
    assert!(ours.contains("BOB") && theirs.contains("ALICE"));
    let merged = merge3::merge3(base, ours, theirs, &Merge3Options::default());
    assert_eq!(merged.conflict_count(), 1);
    let text = merge3::render(&merged, &[Resolution::Both]).unwrap();
    assert_eq!(text, "one\ntwo\nBOB\nALICE\nfour\nfive\n");
    conflict::write_resolved(&repo, Path::new("story.txt"), text.as_bytes(), None).unwrap();

    // other.txt: whole file from theirs (alice).
    let kept =
        conflict::take_side(&repo, Path::new("other.txt"), ConflictSide::Theirs, None).unwrap();
    assert!(kept);
    assert_eq!(
        std::fs::read_to_string(bob.join("other.txt")).unwrap(),
        "a\nALICE\nc\n"
    );

    assert!(conflict::list_conflicts(&repo, None).unwrap().is_empty());
    assert_eq!(
        operations::continue_readiness(Operation::Merge, 0),
        Readiness::Ready
    );

    // Continue = commit the merge.
    let out = operations::execute(&repo, Operation::Merge, OpAction::Continue, None).unwrap();
    assert!(out.success(), "{}", out.stderr_str());
    assert_eq!(repo_op(&repo), None, "no operation in progress any more");
    let parents = sb.ok("bob", &bob, &["log", "-1", "--format=%p"]);
    assert_eq!(parents.split_whitespace().count(), 2, "a merge commit");
    assert!(
        sb.ok("bob", &bob, &["status", "--porcelain"])
            .trim()
            .is_empty(),
        "clean tree"
    );

    // Push the merge and let alice pull it (fast-forward).
    sb.ok("bob", &bob, &["push", "-q"]);
    sb.ok("alice", &alice, &["pull", "-q", "--ff-only"]);
    assert_eq!(
        std::fs::read_to_string(alice.join("story.txt")).unwrap(),
        "one\ntwo\nBOB\nALICE\nfour\nfive\n"
    );
    assert_eq!(
        sb.ok("alice", &alice, &["rev-parse", "HEAD"]),
        sb.ok("bob", &bob, &["rev-parse", "HEAD"])
    );
}

#[test]
fn abort_restores_the_pre_merge_state() {
    let sb = Sandbox::new("abort");
    let (_bare, _alice, bob) = diverged(&sb);
    let repo = sb.conflict_repo("bob", &bob);
    let before_head = sb.ok("bob", &bob, &["rev-parse", "HEAD"]);
    assert_eq!(repo_op(&repo), Some(Operation::Merge));

    let out = operations::execute(&repo, Operation::Merge, OpAction::Abort, None).unwrap();
    assert!(out.success(), "{}", out.stderr_str());
    assert_eq!(repo_op(&repo), None);
    assert!(conflict::list_conflicts(&repo, None).unwrap().is_empty());
    assert_eq!(sb.ok("bob", &bob, &["rev-parse", "HEAD"]), before_head);
    assert_eq!(
        std::fs::read_to_string(bob.join("story.txt")).unwrap(),
        "one\ntwo\nBOB\nfour\nfive\n"
    );
    let outcome =
        operations::classify_outcome(Operation::Merge, OpAction::Abort, true, None, 0, None);
    assert!(matches!(outcome, OpOutcome::Done(_)));
}
