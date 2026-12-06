//! Git integration. Everything goes through the `git` command line
//! (porcelain/plumbing output), never libgit2.
//!
//! This module defines the *command runner* contract: every git feature builds a
//! [`GitCommand`], runs it through [`GitService`] (normally from a
//! [`TaskRunner`](crate::tasks::TaskRunner) worker) and parses [`GitOutput`].
//! Output parsers for status/log/branch/diff are added in step 2.1.
//!
//! CONTRACT (step 0.3, frozen once parallel work starts).

pub mod am;
pub mod branch;
pub mod checkout;
pub mod clone_init;
pub mod commit;
pub mod commit_search;
pub mod config;
pub mod conflict;
pub mod credentials;
pub mod diff;
pub mod difftool;
pub mod filelist;
pub mod log;
pub mod logview;
pub mod merge;
pub mod merge3;
pub mod mergetool_hint;
pub mod network_ops;
pub mod operations;
pub mod pane_view;
pub mod parse_status;
pub mod progress;
pub mod refpicker;
pub mod remote;
pub mod repo;
pub mod repo_settings;
pub mod revert;
pub mod revgraph;
pub mod revgraph_view;
pub mod stash;
pub mod status;
pub mod status_service;
pub mod stream;
pub mod tag;
#[cfg(test)]
pub(crate) mod testutil;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use crate::tasks::TaskContext;

/// How often a running child is checked for exit / cancellation.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git executable `{0}` was not found; is git installed?")]
    NotInstalled(String),
    #[error("could not run git: {0}")]
    Spawn(std::io::Error),
    #[error("`git {args}` failed ({}): {stderr}", .status.map_or("killed by signal".to_string(), |s| format!("exit {s}")))]
    Failed {
        args: String,
        status: Option<i32>,
        stderr: String,
    },
    /// The task's cancel flag was set; the child process was killed.
    #[error("cancelled")]
    Cancelled,
}

/// A git invocation. Build with [`GitCommand::new`] and the chained setters.
#[derive(Debug, Clone, Default)]
pub struct GitCommand {
    pub args: Vec<OsString>,
    /// Working directory (`git -C` equivalent); `None` = process cwd.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables, applied after the defaults.
    pub env: Vec<(OsString, OsString)>,
    /// Bytes written to the child's stdin; `None` = stdin is closed.
    pub stdin: Option<Vec<u8>>,
}

impl GitCommand {
    pub fn new<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            args: args.into_iter().map(Into::into).collect(),
            ..Default::default()
        }
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(bytes.into());
        self
    }

    /// Arguments joined for log and error messages.
    pub fn display_args(&self) -> String {
        self.args
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug, Clone)]
pub struct GitOutput {
    /// Exit code; `None` if the process was killed by a signal.
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl GitOutput {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    pub fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Runs git processes. Cheap to clone; holds only the executable path.
#[derive(Debug, Clone)]
pub struct GitService {
    exe: PathBuf,
}

impl Default for GitService {
    fn default() -> Self {
        Self::new()
    }
}

impl GitService {
    /// Uses `git` from `PATH`.
    pub fn new() -> Self {
        Self {
            exe: PathBuf::from("git"),
        }
    }

    /// Use a specific executable (a configured path, or a stand-in in tests).
    pub fn with_executable(exe: impl Into<PathBuf>) -> Self {
        Self { exe: exe.into() }
    }

    /// `git --version`, trimmed (e.g. `git version 2.47.3`).
    pub fn version(&self) -> Result<String, GitError> {
        let out = self.run_checked(&GitCommand::new(["--version"]), None)?;
        Ok(out.stdout_str().trim().to_string())
    }

    /// Run and return the output whatever the exit code; errors only when git could
    /// not be started or the task was cancelled. Blocking: call from a worker thread.
    ///
    /// Defaults applied to every run: `GIT_TERMINAL_PROMPT=0` (never block waiting
    /// for a password on a terminal that does not exist), `LC_ALL=C` (stable,
    /// parseable messages) and `GIT_OPTIONAL_LOCKS=0` (background status refreshes
    /// must not take the index lock and break the user's own commands).
    /// Cancellation is polled while the child runs; on cancel the child is killed.
    pub fn run(&self, cmd: &GitCommand, ctx: Option<&TaskContext>) -> Result<GitOutput, GitError> {
        tracing::debug!("git {}", cmd.display_args());

        let mut c = Command::new(&self.exe);
        c.args(&cmd.args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if cmd.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        if let Some(dir) = &cmd.cwd {
            c.current_dir(dir);
        }
        for (k, v) in &cmd.env {
            c.env(k, v);
        }

        let mut child = c.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                GitError::NotInstalled(self.exe.to_string_lossy().into_owned())
            } else {
                GitError::Spawn(e)
            }
        })?;

        // Feed stdin and drain both pipes on their own threads so a chatty child cannot deadlock.
        let writer = cmd.stdin.clone().and_then(|bytes| {
            child.stdin.take().map(|mut si| {
                thread::spawn(move || {
                    let _ = si.write_all(&bytes); // child may exit early; not an error
                })
            })
        });
        let out_t = drain(child.stdout.take());
        let err_t = drain(child.stderr.take());

        let status = loop {
            if ctx.is_some_and(TaskContext::is_cancelled) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = join_all(writer, out_t, err_t);
                return Err(GitError::Cancelled);
            }
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => thread::sleep(POLL_INTERVAL),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = join_all(writer, out_t, err_t);
                    return Err(GitError::Spawn(e));
                }
            }
        };
        let (stdout, stderr) = join_all(writer, out_t, err_t);
        Ok(GitOutput {
            status: status.code(),
            stdout,
            stderr,
        })
    }

    /// Like [`run`](Self::run) but a non-zero exit becomes [`GitError::Failed`].
    pub fn run_checked(
        &self,
        cmd: &GitCommand,
        ctx: Option<&TaskContext>,
    ) -> Result<GitOutput, GitError> {
        let out = self.run(cmd, ctx)?;
        if out.success() {
            Ok(out)
        } else {
            Err(GitError::Failed {
                args: cmd.display_args(),
                status: out.status,
                stderr: out.stderr_str().trim().to_string(),
            })
        }
    }
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    })
}

fn join_all(
    writer: Option<thread::JoinHandle<()>>,
    out: thread::JoinHandle<Vec<u8>>,
    err: thread::JoinHandle<Vec<u8>>,
) -> (Vec<u8>, Vec<u8>) {
    if let Some(w) = writer {
        let _ = w.join();
    }
    (
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    fn svc() -> GitService {
        GitService::new()
    }

    #[test]
    fn version_reports_git() {
        assert!(svc().version().unwrap().starts_with("git version"));
    }

    #[test]
    fn non_zero_exit_is_ok_for_run_and_error_for_run_checked() {
        let dir = std::env::temp_dir(); // not a repository
        let cmd = GitCommand::new(["rev-parse", "--git-dir"])
            .cwd(&dir)
            .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(&dir));
        let out = svc().run(&cmd, None).unwrap();
        assert!(!out.success());
        assert_eq!(out.status, Some(128));
        assert!(out.stderr_str().contains("not a git repository"));

        match svc().run_checked(&cmd, None) {
            Err(GitError::Failed {
                status,
                stderr,
                args,
            }) => {
                assert_eq!(status, Some(128));
                assert!(stderr.contains("not a git repository"));
                assert_eq!(args, "rev-parse --git-dir");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn stdin_is_passed_to_the_child() {
        let out = svc()
            .run_checked(
                &GitCommand::new(["hash-object", "--stdin"])
                    .cwd(std::env::temp_dir())
                    .stdin("hello\n"),
                None,
            )
            .unwrap();
        assert_eq!(
            out.stdout_str().trim(),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn large_output_does_not_deadlock() {
        // `git --exec-path`-style tiny output is not enough; hash a big stdin and read it back as-is.
        let big = vec![b'a'; 4 * 1024 * 1024];
        let out = svc()
            .run_checked(
                &GitCommand::new(["hash-object", "--stdin"])
                    .cwd(std::env::temp_dir())
                    .stdin(big),
                None,
            )
            .unwrap();
        assert_eq!(out.stdout_str().trim().len(), 40);
    }

    #[test]
    fn missing_executable_is_reported() {
        let s = GitService::with_executable("/nonexistent/path/git");
        assert!(matches!(
            s.run(&GitCommand::new(["--version"]), None),
            Err(GitError::NotInstalled(p)) if p.contains("nonexistent")
        ));
    }

    #[test]
    fn cancel_kills_the_child() {
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = TaskContext {
            cancel: Arc::clone(&cancel),
            progress: None,
        };
        let flag = Arc::clone(&cancel);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            flag.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        let s = GitService::with_executable("sleep"); // stand-in for a long-running git command
        let res = s.run(&GitCommand::new(["30"]), Some(&ctx));
        assert!(matches!(res, Err(GitError::Cancelled)));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn cancel_flag_already_set_prevents_a_long_wait() {
        let ctx = TaskContext {
            cancel: Arc::new(AtomicBool::new(true)),
            progress: None,
        };
        let s = GitService::with_executable("sleep");
        assert!(matches!(
            s.run(&GitCommand::new(["30"]), Some(&ctx)),
            Err(GitError::Cancelled)
        ));
    }

    #[test]
    fn default_env_is_applied_and_overridable() {
        let s = GitService::with_executable("sh");
        let out = s
            .run_checked(
                &GitCommand::new(["-c", "echo $GIT_TERMINAL_PROMPT $LC_ALL $MY_VAR"])
                    .env("MY_VAR", "v"),
                None,
            )
            .unwrap();
        assert_eq!(out.stdout_str().trim(), "0 C v");
    }
}
