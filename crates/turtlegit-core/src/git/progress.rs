//! Pure logic behind the command progress/log window (UI: `dialogs/git_progress.rs`):
//! step sequencing, log-line classification, git `--progress` parsing and the
//! auto-close decision. No UI and no threads; the executor is a trait so it is testable
//! with a fake.
//!
//! ```ignore
//! let steps = vec![GitStep::new(fetch_cmd).label("Fetch"), GitStep::new(merge_cmd)];
//! let mut exec = StreamExecutor::new(&svc, Some(task_ctx));
//! let result = run_steps(&mut exec, &steps, &mut |ev| match ev { /* RunEvent */ _ => {} });
//! ```
//!
//! Rules of [`run_steps`]: steps run in order; a step *fails* when git exits non-zero or
//! cannot be started; the run stops at the first failure unless that step has
//! `continue_on_error` (then it is still recorded as failed, the final status is
//! [`RunStatus::Failed`] pointing at the first failed step, and later steps run);
//! cancellation stops everything at once ([`RunStatus::Cancelled`]).

use super::stream::{run_streaming, StreamKind};
use super::{GitCommand, GitError, GitOutput, GitService};
use crate::tasks::TaskContext;

/// One command of a multi-command operation.
#[derive(Debug, Clone)]
pub struct GitStep {
    pub cmd: GitCommand,
    /// Shown instead of the command line in the status text ("Fetching origin").
    pub label: Option<String>,
    /// Keep going with the next step when this one fails.
    pub continue_on_error: bool,
}

impl GitStep {
    pub fn new(cmd: GitCommand) -> Self {
        Self {
            cmd,
            label: None,
            continue_on_error: false,
        }
    }
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }
    pub fn continue_on_error(mut self) -> Self {
        self.continue_on_error = true;
        self
    }
    /// Label or `git <args>`.
    pub fn display(&self) -> String {
        self.label
            .clone()
            .unwrap_or_else(|| format!("git {}", self.cmd.display_args()))
    }
}

/// Visual class of a log line (the UI maps it to a colour).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    /// The echoed command (`$ git fetch ...`).
    Command,
    Stdout,
    Stderr,
    /// An in-place progress line (`Receiving objects: 45% ...`): the UI replaces the previous
    /// progress line of the same stage instead of appending.
    Progress,
    Warning,
    Error,
    /// Window's own messages (step summaries, "Cancelled").
    Info,
}

impl LogKind {
    /// Integer used by the Slint `LogRow.kind` (same order as the enum).
    pub fn code(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub kind: LogKind,
    pub text: String,
    /// For [`LogKind::Progress`]: the stage name (`Receiving objects`), else empty.
    pub stage: String,
}

impl LogLine {
    fn plain(kind: LogKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            stage: String::new(),
        }
    }
}

/// Parsed `Stage:  45% (45/100)` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressInfo {
    pub stage: String,
    pub percent: u8,
}

/// Parse git's `--progress` stderr lines, e.g. `Receiving objects:  45% (45/100), 1 MiB | 2 MiB/s`,
/// `remote: Counting objects: 100% (5/5), done.`, `Resolving deltas:   0% (0/3)`.
pub fn parse_progress_line(line: &str) -> Option<ProgressInfo> {
    let l = line.trim();
    let l = l.strip_prefix("remote:").map_or(l, str::trim_start);
    let (stage, rest) = l.split_once(':')?;
    let stage = stage.trim();
    if stage.is_empty() || stage.len() > 40 || stage.contains('%') {
        return None;
    }
    let rest = rest.trim_start();
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 3 || rest.as_bytes().get(digits) != Some(&b'%') {
        return None;
    }
    let percent: u32 = rest[..digits].parse().ok()?;
    (percent <= 100).then(|| ProgressInfo {
        stage: stage.to_string(),
        percent: percent as u8,
    })
}

/// Classify one output line for display.
pub fn classify(kind: StreamKind, line: &str) -> LogLine {
    match kind {
        StreamKind::Stdout => LogLine::plain(LogKind::Stdout, line),
        StreamKind::Stderr => {
            if let Some(p) = parse_progress_line(line) {
                return LogLine {
                    kind: LogKind::Progress,
                    text: line.trim_end().to_string(),
                    stage: p.stage,
                };
            }
            let low = line.trim_start().to_ascii_lowercase();
            let low = low
                .strip_prefix("remote:")
                .map_or(low.as_str(), str::trim_start);
            let k = if low.starts_with("fatal:")
                || low.starts_with("error:")
                || low.starts_with("fatal ")
                || low.starts_with("! [rejected]")
                || low.starts_with("! [remote rejected]")
            {
                LogKind::Error
            } else if low.starts_with("warning:") || low.starts_with("hint:") {
                LogKind::Warning
            } else {
                LogKind::Stderr
            };
            LogLine::plain(k, line)
        }
    }
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStatus {
    Succeeded,
    /// First failing step (index) with its exit code (`None` = killed by signal / not started).
    Failed {
        step: usize,
        exit_code: Option<i32>,
    },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    pub exit_code: Option<i32>,
    pub ok: bool,
}

/// Outcome handed to the host dialog's `on_finished`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunResult {
    pub status: RunStatus,
    /// One entry per step that ran (a cancelled or skipped step has none).
    pub steps: Vec<StepResult>,
    /// The whole log as plain text (what "Copy log" copies).
    pub log: String,
}

impl RunResult {
    pub fn success(&self) -> bool {
        self.status == RunStatus::Succeeded
    }
    /// Status line text: `Succeeded`, `Failed (exit code 1)`, `Cancelled`.
    pub fn status_text(&self) -> String {
        match &self.status {
            RunStatus::Succeeded => "Succeeded".into(),
            RunStatus::Cancelled => "Cancelled".into(),
            RunStatus::Failed {
                exit_code: Some(c), ..
            } => format!("Failed (exit code {c})"),
            RunStatus::Failed {
                exit_code: None, ..
            } => "Failed".into(),
        }
    }
}

/// Close the window by itself only after a clean success and when the user asked for it.
pub fn should_auto_close(checked: bool, result: &RunResult) -> bool {
    checked && result.success()
}

/// What [`run_steps`] reports while running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    StepStarted {
        index: usize,
        total: usize,
        text: String,
    },
    Line(LogLine),
    /// Percentage of the current stage; `None` = indeterminate again (new step).
    Progress(Option<ProgressInfo>),
}

/// Runs one command, reporting lines as they arrive.
pub trait StepExecutor {
    fn execute(
        &mut self,
        cmd: &GitCommand,
        on_line: &mut dyn FnMut(StreamKind, &str),
    ) -> Result<GitOutput, GitError>;
}

/// The real executor: [`run_streaming`] with the task's cancel flag.
pub struct StreamExecutor<'a> {
    svc: &'a GitService,
    ctx: Option<&'a TaskContext>,
}

impl<'a> StreamExecutor<'a> {
    pub fn new(svc: &'a GitService, ctx: Option<&'a TaskContext>) -> Self {
        Self { svc, ctx }
    }
}

impl StepExecutor for StreamExecutor<'_> {
    fn execute(
        &mut self,
        cmd: &GitCommand,
        on_line: &mut dyn FnMut(StreamKind, &str),
    ) -> Result<GitOutput, GitError> {
        run_streaming(self.svc, cmd, self.ctx, on_line)
    }
}

/// Run `steps` in order (see the module docs for the stop rules).
pub fn run_steps(
    exec: &mut dyn StepExecutor,
    steps: &[GitStep],
    sink: &mut dyn FnMut(RunEvent),
) -> RunResult {
    let mut log = String::new();
    let mut results = Vec::new();
    let mut first_failure: Option<(usize, Option<i32>)> = None;
    let mut cancelled = false;

    fn emit(sink: &mut dyn FnMut(RunEvent), log: &mut String, line: LogLine) {
        log.push_str(&line.text);
        log.push('\n');
        sink(RunEvent::Line(line));
    }

    for (i, step) in steps.iter().enumerate() {
        sink(RunEvent::StepStarted {
            index: i,
            total: steps.len(),
            text: step.display(),
        });
        sink(RunEvent::Progress(None));
        // one log row per line: arguments may contain newlines (e.g. commit messages)
        let echo = format!(
            "$ git {}",
            step.cmd.display_args().replace(['\n', '\r'], " ")
        );
        emit(sink, &mut log, LogLine::plain(LogKind::Command, echo));

        let res = exec.execute(&step.cmd, &mut |kind, text| {
            let line = classify(kind, text);
            if line.kind == LogKind::Progress {
                if let Some(p) = parse_progress_line(text) {
                    sink(RunEvent::Progress(Some(p)));
                }
                // Progress updates are transient: shown live, not kept in the plain-text log.
                sink(RunEvent::Line(line));
            } else {
                log.push_str(&line.text);
                log.push('\n');
                sink(RunEvent::Line(line));
            }
        });
        match res {
            Ok(out) => {
                let ok = out.success();
                results.push(StepResult {
                    exit_code: out.status,
                    ok,
                });
                if !ok {
                    let msg = match out.status {
                        Some(c) => format!("git exited with code {c}"),
                        None => "git was terminated by a signal".to_string(),
                    };
                    emit(sink, &mut log, LogLine::plain(LogKind::Error, msg));
                    first_failure.get_or_insert((i, out.status));
                    if !step.continue_on_error {
                        break;
                    }
                }
            }
            Err(GitError::Cancelled) => {
                emit(sink, &mut log, LogLine::plain(LogKind::Info, "Cancelled."));
                cancelled = true;
                break;
            }
            Err(e) => {
                results.push(StepResult {
                    exit_code: None,
                    ok: false,
                });
                emit(
                    sink,
                    &mut log,
                    LogLine::plain(LogKind::Error, e.to_string()),
                );
                first_failure.get_or_insert((i, None));
                if !step.continue_on_error {
                    break;
                }
            }
        }
    }
    let status = if cancelled {
        RunStatus::Cancelled
    } else if let Some((step, exit_code)) = first_failure {
        RunStatus::Failed { step, exit_code }
    } else {
        RunStatus::Succeeded
    };
    RunResult {
        status,
        steps: results,
        log,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;

    #[test]
    fn parses_progress_lines() {
        let p = parse_progress_line("Receiving objects:  45% (45/100), 1.2 MiB | 1 MiB/s").unwrap();
        assert_eq!((p.stage.as_str(), p.percent), ("Receiving objects", 45));
        let p = parse_progress_line("remote: Counting objects: 100% (5/5), done.").unwrap();
        assert_eq!((p.stage.as_str(), p.percent), ("Counting objects", 100));
        assert_eq!(
            parse_progress_line("Resolving deltas:   0% (0/3)")
                .unwrap()
                .percent,
            0
        );
        assert!(parse_progress_line("Cloning into 'x'...").is_none());
        assert!(parse_progress_line("fatal: unable to access 'https://h:80%/'").is_none());
        assert!(parse_progress_line("Total 5 (delta 0): 150% bad").is_none());
        assert!(parse_progress_line(": 5%").is_none());
        assert!(parse_progress_line("").is_none());
    }

    #[test]
    fn classifies_lines() {
        assert_eq!(classify(StreamKind::Stdout, "hi").kind, LogKind::Stdout);
        assert_eq!(
            classify(StreamKind::Stderr, "fatal: bad").kind,
            LogKind::Error
        );
        assert_eq!(
            classify(StreamKind::Stderr, "remote: error: nope").kind,
            LogKind::Error
        );
        assert_eq!(
            classify(StreamKind::Stderr, "warning: crlf").kind,
            LogKind::Warning
        );
        assert_eq!(
            classify(StreamKind::Stderr, "From host:r").kind,
            LogKind::Stderr
        );
        let l = classify(StreamKind::Stderr, "Receiving objects:  5% (1/20)");
        assert_eq!(
            (l.kind, l.stage.as_str()),
            (LogKind::Progress, "Receiving objects")
        );
    }

    type Scripted = Result<(Option<i32>, Vec<(StreamKind, &'static str)>), GitError>;
    struct Fake {
        script: Vec<Scripted>,
        ran: Vec<String>,
    }
    impl StepExecutor for Fake {
        fn execute(
            &mut self,
            cmd: &GitCommand,
            on_line: &mut dyn FnMut(StreamKind, &str),
        ) -> Result<GitOutput, GitError> {
            self.ran.push(cmd.display_args());
            let (status, lines) = self.script.remove(0)?;
            for (k, l) in lines {
                on_line(k, l);
            }
            Ok(GitOutput {
                status,
                stdout: vec![],
                stderr: vec![],
            })
        }
    }
    fn step(name: &str) -> GitStep {
        GitStep::new(GitCommand::new([name]))
    }
    fn run(fake: &mut Fake, steps: &[GitStep]) -> (RunResult, Vec<RunEvent>) {
        let mut ev = Vec::new();
        let r = run_steps(fake, steps, &mut |e| ev.push(e));
        (r, ev)
    }

    #[test]
    fn all_steps_succeed() {
        let mut f = Fake {
            script: vec![
                Ok((Some(0), vec![(StreamKind::Stdout, "a")])),
                Ok((Some(0), vec![])),
            ],
            ran: vec![],
        };
        let (r, ev) = run(&mut f, &[step("one"), step("two").label("Second")]);
        assert_eq!(r.status, RunStatus::Succeeded);
        assert_eq!(r.steps.len(), 2);
        assert_eq!(r.log, "$ git one\na\n$ git two\n");
        assert!(ev.contains(&RunEvent::StepStarted {
            index: 1,
            total: 2,
            text: "Second".into()
        }));
    }

    #[test]
    fn stops_at_first_failure() {
        let mut f = Fake {
            script: vec![
                Ok((Some(1), vec![(StreamKind::Stderr, "fatal: x")])),
                Ok((Some(0), vec![])),
            ],
            ran: vec![],
        };
        let (r, _) = run(&mut f, &[step("one"), step("two")]);
        assert_eq!(
            r.status,
            RunStatus::Failed {
                step: 0,
                exit_code: Some(1)
            }
        );
        assert_eq!(f.ran, ["one"]);
        assert_eq!(r.status_text(), "Failed (exit code 1)");
        assert!(r.log.contains("git exited with code 1"));
    }

    #[test]
    fn continue_on_error_runs_next_but_stays_failed() {
        let mut f = Fake {
            script: vec![Ok((Some(2), vec![])), Ok((Some(0), vec![]))],
            ran: vec![],
        };
        let (r, _) = run(&mut f, &[step("one").continue_on_error(), step("two")]);
        assert_eq!(f.ran, ["one", "two"]);
        assert_eq!(
            r.status,
            RunStatus::Failed {
                step: 0,
                exit_code: Some(2)
            }
        );
        assert_eq!(r.steps.len(), 2);
    }

    #[test]
    fn cancel_stops_everything() {
        let mut f = Fake {
            script: vec![Err(GitError::Cancelled), Ok((Some(0), vec![]))],
            ran: vec![],
        };
        let (r, _) = run(&mut f, &[step("one").continue_on_error(), step("two")]);
        assert_eq!(r.status, RunStatus::Cancelled);
        assert_eq!(f.ran, ["one"]);
        assert!(!should_auto_close(true, &r));
    }

    #[test]
    fn spawn_error_is_failure_without_code() {
        let mut f = Fake {
            script: vec![Err(GitError::NotInstalled("git".into()))],
            ran: vec![],
        };
        let (r, _) = run(&mut f, &[step("one")]);
        assert_eq!(
            r.status,
            RunStatus::Failed {
                step: 0,
                exit_code: None
            }
        );
        assert_eq!(r.status_text(), "Failed");
    }

    #[test]
    fn progress_events_emitted_for_stderr_progress() {
        let mut f = Fake {
            script: vec![Ok((
                Some(0),
                vec![(StreamKind::Stderr, "Receiving objects:  50% (1/2)")],
            ))],
            ran: vec![],
        };
        let (_, ev) = run(&mut f, &[step("clone")]);
        assert!(ev.contains(&RunEvent::Progress(Some(ProgressInfo {
            stage: "Receiving objects".into(),
            percent: 50
        }))));
    }

    #[test]
    fn auto_close_decision() {
        let ok = RunResult {
            status: RunStatus::Succeeded,
            steps: vec![],
            log: String::new(),
        };
        let bad = RunResult {
            status: RunStatus::Failed {
                step: 0,
                exit_code: Some(1),
            },
            ..ok.clone()
        };
        assert!(should_auto_close(true, &ok));
        assert!(!should_auto_close(false, &ok));
        assert!(!should_auto_close(true, &bad));
    }

    #[test]
    fn real_git_steps_end_to_end() {
        let repo = TestRepo::new();
        repo.write("a", "1");
        let svc = GitService::new();
        let mut exec = StreamExecutor::new(&svc, None);
        let steps = [
            GitStep::new(repo.cmd_in(repo.path(), &["add", "-v", "a"])),
            GitStep::new(repo.cmd_in(repo.path(), &["rev-parse", "--verify", "nope"])),
            GitStep::new(repo.cmd_in(repo.path(), &["status"])),
        ];
        let r = run_steps(&mut exec, &steps, &mut |_| {});
        assert_eq!(r.steps.len(), 2);
        assert!(matches!(
            r.status,
            RunStatus::Failed {
                step: 1,
                exit_code: Some(128)
            }
        ));
        assert!(r.log.contains("add 'a'"));
    }
}
