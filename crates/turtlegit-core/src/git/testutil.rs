//! Test helpers: throwaway repositories driven by the real `git` binary.
//! Every invocation is hermetic (no system/global config, private HOME).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use super::GitCommand;

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct TestRepo {
    base: PathBuf,
    pub dir: PathBuf,
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

pub fn hermetic_env(home: &Path) -> Vec<(OsString, OsString)> {
    let kv = |k: &str, v: &str| (OsString::from(k), OsString::from(v));
    vec![
        kv("GIT_CONFIG_NOSYSTEM", "1"),
        kv("GIT_CONFIG_GLOBAL", "/dev/null"),
        (OsString::from("HOME"), home.as_os_str().to_owned()),
        kv("GIT_AUTHOR_NAME", "Test Author"),
        kv("GIT_AUTHOR_EMAIL", "author@example.com"),
        kv("GIT_COMMITTER_NAME", "Test Committer"),
        kv("GIT_COMMITTER_EMAIL", "committer@example.com"),
        kv("LC_ALL", "C"),
    ]
}

/// A unique, empty directory under the system temp dir.
pub fn unique_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let d = std::env::temp_dir().join(format!(
        "turtlegit-test-{tag}-{}-{n}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

impl TestRepo {
    /// Non-bare repository with branch `main`.
    pub fn new() -> Self {
        let base = unique_dir("repo");
        let dir = base.join("work");
        std::fs::create_dir_all(&dir).unwrap();
        let r = Self { base, dir };
        r.git(&["init", "-q", "-b", "main"]);
        r
    }

    /// Bare repository (`<base>/bare.git`); `dir` points at it.
    pub fn bare() -> Self {
        let base = unique_dir("bare");
        let dir = base.join("bare.git");
        std::fs::create_dir_all(&dir).unwrap();
        let r = Self { base, dir };
        r.git(&["init", "-q", "--bare", "-b", "main"]);
        r
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }

    pub fn home(&self) -> PathBuf {
        let h = self.base.join("home");
        std::fs::create_dir_all(&h).unwrap();
        h
    }

    /// A sibling path inside the private base directory (not created).
    pub fn sibling(&self, name: &str) -> PathBuf {
        self.base.join(name)
    }

    pub fn cmd_in(&self, dir: &Path, args: &[&str]) -> GitCommand {
        let mut c = GitCommand::new(args.iter().copied()).cwd(dir);
        for (k, v) in hermetic_env(&self.home()) {
            c = c.env(k, v);
        }
        c
    }

    fn run_in(&self, dir: &Path, args: &[&str]) -> std::process::Output {
        self.run_in_env(dir, args, &[])
    }

    fn run_in_env(
        &self,
        dir: &Path,
        args: &[&str],
        extra: &[(&str, &str)],
    ) -> std::process::Output {
        let mut c = self.cmd_in(dir, args);
        for (k, v) in extra {
            c = c.env(*k, *v);
        }
        let mut p = Command::new("git");
        p.args(&c.args).current_dir(dir).env_clear();
        if let Some(v) = std::env::var_os("PATH") {
            p.env("PATH", v);
        }
        for (k, v) in &c.env {
            p.env(k, v);
        }
        p.output().expect("git runs")
    }

    /// Run git in the repo, panic on failure, return stdout.
    pub fn git(&self, args: &[&str]) -> String {
        self.git_in(&self.dir, args)
    }

    pub fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run_in(dir, args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// `add -A` + `commit` with author and committer date `iso` (e.g. `2024-01-15T12:00:00+0000`).
    pub fn commit_all_at(&self, msg: &str, iso: &str) -> String {
        self.git(&["add", "-A"]);
        let out = self.run_in_env(
            &self.dir,
            &["commit", "-q", "--allow-empty", "-m", msg],
            &[("GIT_AUTHOR_DATE", iso), ("GIT_COMMITTER_DATE", iso)],
        );
        assert!(out.status.success(), "commit failed");
        self.git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    /// Like [`commit_all_at`](Self::commit_all_at) with another author name (and `<name>@example.com`).
    pub fn commit_all_by(&self, msg: &str, iso: &str, author: &str) -> String {
        self.git(&["add", "-A"]);
        let email = format!("{}@example.com", author.to_lowercase().replace(' ', "."));
        let out = self.run_in_env(
            &self.dir,
            &["commit", "-q", "--allow-empty", "-m", msg],
            &[
                ("GIT_AUTHOR_DATE", iso),
                ("GIT_COMMITTER_DATE", iso),
                ("GIT_AUTHOR_NAME", author),
                ("GIT_AUTHOR_EMAIL", &email),
            ],
        );
        assert!(out.status.success(), "commit failed");
        self.git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    /// Returns whether the command succeeded (for expected conflicts).
    pub fn git_ok(&self, args: &[&str]) -> bool {
        self.run_in(&self.dir, args).status.success()
    }

    pub fn write(&self, rel: &str, contents: &str) {
        let p = self.dir.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, contents).unwrap();
    }

    /// `git add -A && git commit`; returns the new commit hash.
    pub fn commit_all(&self, msg: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", msg]);
        self.git(&["rev-parse", "HEAD"]).trim().to_string()
    }
}
