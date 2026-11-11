//! Streaming git runner: like [`GitService::run`] but reports output *while the
//! command runs*, line by line, so a progress window can show it live.
//!
//! ```ignore
//! let out = stream::run_streaming(&svc, &cmd, Some(&task_ctx), &mut |kind, line| {
//!     println!("{kind:?}: {line}");
//! })?;
//! ```
//!
//! * Same defaults as `GitService::run` (`GIT_TERMINAL_PROMPT=0`, `LC_ALL=C`,
//!   `GIT_OPTIONAL_LOCKS=0`), same cancel semantics (child killed, `GitError::Cancelled`).
//! * Lines are split on `\n` **and** `\r`, so git's in-place progress updates
//!   (`Receiving objects:  45% (45/100)\r`) arrive as separate lines. `\r\n` counts as one
//!   terminator; empty lines from `\n\n` are kept, empty lines caused by `\r\n` are not.
//! * The callback runs on the *calling* thread (no `Send` needed). The complete raw output is
//!   also returned in [`GitOutput`], exactly as `GitService::run` would.
//! * Progress output is only produced by git when stderr is a terminal, unless the command
//!   passes `--progress` (clone/fetch/pull/push/checkout...). Add it where wanted.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use super::{GitCommand, GitError, GitOutput, GitService};
use crate::tasks::TaskContext;

const POLL: Duration = Duration::from_millis(20);

/// Which pipe a line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Stdout,
    Stderr,
}

/// Incremental splitter for `\n` / `\r` separated output (pure; unit-tested).
#[derive(Debug, Default)]
pub struct LineSplitter {
    buf: Vec<u8>,
    prev_cr: bool,
}

impl LineSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes; returns the lines completed by them (lossy UTF-8).
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        for &b in bytes {
            match b {
                b'\n' => {
                    if self.prev_cr {
                        // second half of \r\n: the line was already emitted
                        self.prev_cr = false;
                    } else {
                        out.push(self.take());
                    }
                }
                b'\r' => {
                    out.push(self.take());
                    self.prev_cr = true;
                }
                _ => {
                    self.prev_cr = false;
                    self.buf.push(b);
                }
            }
        }
        out
    }

    /// The trailing unterminated line, if any.
    pub fn finish(&mut self) -> Option<String> {
        (!self.buf.is_empty()).then(|| self.take())
    }

    fn take(&mut self) -> String {
        let s = String::from_utf8_lossy(&self.buf).into_owned();
        self.buf.clear();
        s
    }
}

type Reader = thread::JoinHandle<Vec<u8>>;

fn pump<R: Read + Send + 'static>(
    pipe: Option<R>,
    kind: StreamKind,
    tx: mpsc::Sender<(StreamKind, String)>,
) -> Reader {
    thread::spawn(move || {
        let mut raw = Vec::new();
        let Some(mut p) = pipe else { return raw };
        let mut split = LineSplitter::new();
        let mut chunk = [0u8; 4096];
        loop {
            match p.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    raw.extend_from_slice(&chunk[..n]);
                    for l in split.push(&chunk[..n]) {
                        let _ = tx.send((kind, l));
                    }
                }
            }
        }
        if let Some(l) = split.finish() {
            let _ = tx.send((kind, l));
        }
        raw
    })
}

/// Run `cmd`, calling `on_line` for every output line as it arrives.
/// Blocking: call from a worker thread. Errors only when git could not be started or
/// the task was cancelled; a non-zero exit is reported in the returned [`GitOutput`].
pub fn run_streaming(
    svc: &GitService,
    cmd: &GitCommand,
    ctx: Option<&TaskContext>,
    on_line: &mut dyn FnMut(StreamKind, &str),
) -> Result<GitOutput, GitError> {
    tracing::debug!("git (streaming) {}", cmd.display_args());
    let mut c = Command::new(&svc.exe);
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
            GitError::NotInstalled(svc.exe.to_string_lossy().into_owned())
        } else {
            GitError::Spawn(e)
        }
    })?;

    let writer = cmd.stdin.clone().and_then(|bytes| {
        child.stdin.take().map(|mut si| {
            thread::spawn(move || {
                let _ = si.write_all(&bytes);
            })
        })
    });
    let (tx, rx) = mpsc::channel();
    let out_t = pump(child.stdout.take(), StreamKind::Stdout, tx.clone());
    let err_t = pump(child.stderr.take(), StreamKind::Stderr, tx);

    let mut status = None;
    loop {
        if ctx.is_some_and(TaskContext::is_cancelled) {
            let _ = child.kill();
            let _ = child.wait();
            // Readers end when the pipes close; not joined so a stray grandchild cannot hang us.
            return Err(GitError::Cancelled);
        }
        match rx.recv_timeout(POLL) {
            Ok((k, l)) => on_line(k, &l),
            Err(RecvTimeoutError::Timeout) => {}
            // Both pipes closed: the process is (about to be) done.
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(Some(st)) => status = Some(st),
                Ok(None) => {}
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GitError::Spawn(e));
                }
            }
        }
    }
    let st = match status {
        Some(st) => st,
        None => child.wait().map_err(GitError::Spawn)?,
    };
    if let Some(w) = writer {
        let _ = w.join();
    }
    Ok(GitOutput {
        status: st.code(),
        stdout: out_t.join().unwrap_or_default(),
        stderr: err_t.join().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::tasks::{TaskOutcome, TaskRunner};
    use std::sync::mpsc;
    use std::time::Instant;

    fn split_all(chunks: &[&[u8]]) -> Vec<String> {
        let mut s = LineSplitter::new();
        let mut out: Vec<String> = chunks.iter().flat_map(|c| s.push(c)).collect();
        out.extend(s.finish());
        out
    }

    #[test]
    fn splits_on_lf_cr_and_crlf() {
        assert_eq!(split_all(&[b"a\nb\n"]), ["a", "b"]);
        assert_eq!(
            split_all(&[b"p 1%\rp 2%\rp 3%, done.\n"]),
            ["p 1%", "p 2%", "p 3%, done."]
        );
        assert_eq!(split_all(&[b"a\r\nb\r\n"]), ["a", "b"]);
        assert_eq!(split_all(&[b"a\n\nb"]), ["a", "", "b"]);
        assert_eq!(split_all(&[b""]), Vec::<String>::new());
    }

    #[test]
    fn crlf_split_across_chunks_and_partial_lines() {
        assert_eq!(split_all(&[b"ab", b"c\r", b"\nd", b"e\n"]), ["abc", "de"]);
        assert_eq!(split_all(&[b"x\r", b"y"]), ["x", "y"]);
    }

    #[test]
    fn invalid_utf8_is_lossy() {
        assert_eq!(split_all(&[b"a\xffb\n"]), ["a\u{fffd}b"]);
    }

    fn hermetic(repo: &TestRepo, args: &[&str]) -> GitCommand {
        repo.cmd_in(repo.path(), args)
    }

    #[test]
    fn streams_stdout_and_stderr_lines_and_returns_raw_output() {
        let repo = TestRepo::new();
        repo.write("a.txt", "x");
        let mut lines = Vec::new();
        let out = run_streaming(
            &GitService::new(),
            &hermetic(&repo, &["add", "-v", "a.txt"]),
            None,
            &mut |k, l| lines.push((k, l.to_string())),
        )
        .unwrap();
        assert!(out.success());
        assert_eq!(lines, [(StreamKind::Stdout, "add 'a.txt'".to_string())]);
        assert_eq!(out.stdout_str(), "add 'a.txt'\n");

        let mut errs = Vec::new();
        let out = run_streaming(
            &GitService::new(),
            &hermetic(&repo, &["rev-parse", "--verify", "nope"]),
            None,
            &mut |k, l| errs.push((k, l.to_string())),
        )
        .unwrap();
        assert!(!out.success());
        assert!(errs.iter().all(|(k, _)| *k == StreamKind::Stderr));
        assert!(!errs.is_empty());
        assert_eq!(out.stderr_str().lines().count(), errs.len());
    }

    #[test]
    fn progress_lines_arrive_separately_for_clone() {
        let src = TestRepo::new();
        for i in 0..30 {
            src.write(&format!("f{i}.txt"), &format!("{i}"));
        }
        src.commit_all("c");
        let dest = src.sibling("clone");
        let mut cmd = src.cmd_in(
            src.path(),
            &[
                "clone",
                "--progress",
                "--no-local",
                src.path().to_str().unwrap(),
                dest.to_str().unwrap(),
            ],
        );
        cmd.cwd = Some(src.sibling(""));
        let mut lines = Vec::new();
        let out = run_streaming(&GitService::new(), &cmd, None, &mut |_, l| {
            lines.push(l.to_string())
        })
        .unwrap();
        assert!(out.success(), "{}", out.stderr_str());
        assert!(dest.join("f0.txt").exists());
        assert!(
            lines.iter().any(|l| l.contains("Cloning into")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains('%')),
            "no progress lines: {lines:?}"
        );
        assert!(lines.iter().all(|l| !l.contains('\r')));
    }

    #[test]
    fn cancel_kills_child() {
        let runner = TaskRunner::new(1);
        let (tx, rx) = mpsc::channel();
        // The runner works with any executable: `sleep` stands in for a long git command.
        let cmd = GitCommand::new(["30"]);
        let started = Instant::now();
        let handle = runner.spawn(
            "stream-cancel",
            move |ctx| {
                let svc = GitService::with_executable("sleep");
                run_streaming(&svc, &cmd, Some(ctx), &mut |_, _| {})
            },
            move |o: TaskOutcome<Result<GitOutput, GitError>>| {
                let _ = tx.send(matches!(o, TaskOutcome::Cancelled));
            },
        );
        thread::sleep(Duration::from_millis(300));
        handle.cancel();
        assert!(rx.recv_timeout(Duration::from_secs(10)).unwrap());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn missing_executable_is_reported() {
        let svc = GitService::with_executable("/nonexistent/git-xyz");
        let r = run_streaming(&svc, &GitCommand::new(["--version"]), None, &mut |_, _| {});
        assert!(matches!(r, Err(GitError::NotInstalled(_))));
    }
}
