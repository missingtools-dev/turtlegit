//! Helpers every git feature shares, so dialogs stay small and consistent.
//!
//! * [`git_service`]: the `GitService` to run commands with.
//! * [`context_dir`] / [`repo_for`]: which repository an `ActionContext` refers to.
//!   `repo_for` runs `git rev-parse` (a few ms): call it from a handler, not per frame.
//! * Credentials plumbing (no UI here): network commands (clone, fetch, pull, push, ls-remote)
//!   must be wrapped with [`network_command`], which adds the askpass environment from
//!   `turtlegit_core::git::credentials`. `main()` calls [`set_credential_options`] once the
//!   askpass helper exists (step "askpass"); until then network commands fail fast instead of
//!   hanging on a prompt. [`askpass_env`] returns the raw variables for code that builds its own
//!   `Command`.
//! * Status bar: [`report_ok`], [`report_err`] and [`report_run`] produce uniform messages
//!   ("Pull: succeeded", "Push failed: ...") through `AppHandle::set_status`; callable from any
//!   thread.

#![allow(dead_code)] // API for the git dialog features

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use turtlegit_core::actions::ActionContext;
use turtlegit_core::git::credentials::{self, CredentialOptions};
use turtlegit_core::git::progress::{RunResult, RunStatus};
use turtlegit_core::git::repo::{self, RepoLocation};
use turtlegit_core::git::{GitCommand, GitService};

use crate::app::AppHandle;

/// The git executable runner (git from PATH).
pub fn git_service() -> GitService {
    GitService::new()
}

/// The directory whose repository a context refers to: the cursor item when it is a
/// directory with its own `.git` (nested repository / submodule), else the pane directory.
pub fn context_dir(ctx: &ActionContext) -> PathBuf {
    if let Some(c) = &ctx.cursor {
        if c.is_dir() && c.join(".git").symlink_metadata().is_ok() {
            return c.clone();
        }
    }
    ctx.cwd.clone()
}

/// Authoritative (process-spawning) repository lookup for an action context.
/// `None`: not in a repository, or git failed.
pub fn repo_for(ctx: &ActionContext) -> Option<RepoLocation> {
    match repo::locate(&git_service(), &context_dir(ctx), None) {
        Ok(loc) => loc,
        Err(e) => {
            tracing::warn!("repository lookup failed: {e}");
            None
        }
    }
}

static CREDENTIALS: OnceLock<Mutex<Option<CredentialOptions>>> = OnceLock::new();

fn credentials_cell() -> &'static Mutex<Option<CredentialOptions>> {
    CREDENTIALS.get_or_init(|| Mutex::new(None))
}

/// Optional override of the credential options (tests, custom askpass). Not needed normally:
/// without it the app's own askpass wrapper is created on first use (`git_askpass`).
pub fn set_credential_options(opts: CredentialOptions) {
    *credentials_cell().lock().unwrap_or_else(|e| e.into_inner()) = Some(opts);
}

pub fn credential_options() -> CredentialOptions {
    let set = credentials_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    set.unwrap_or_else(super::git_askpass::default_options)
}

/// Environment for processes that may ask for a password / passphrase.
pub fn askpass_env() -> Vec<(OsString, OsString)> {
    credentials::env_for(&credential_options())
}

/// Wrap a network command (clone/fetch/pull/push/ls-remote) with the credential environment.
pub fn network_command(cmd: GitCommand) -> GitCommand {
    super::git_askpass::prepare_network_command(cmd)
}

/// Status bar: `"<what>: <detail>"`, e.g. `report_ok(app, "Commit", "created 1a2b3c4")`.
pub fn report_ok(app: &AppHandle, what: &str, detail: &str) {
    app.set_status(format!("{what}: {detail}"));
}

/// Status bar: `"<what> failed: <err>"` (first line of the error only).
pub fn report_err(app: &AppHandle, what: &str, err: impl std::fmt::Display) {
    let msg = err.to_string();
    let first = msg.lines().next().unwrap_or("").trim();
    app.set_status(format!("{what} failed: {first}"));
}

/// Status bar from a progress-window result: "Pull: succeeded", "Pull failed (exit code 1)",
/// "Pull: cancelled".
pub fn report_run(app: &AppHandle, what: &str, result: &RunResult) {
    app.set_status(run_summary(what, result));
}

/// The text [`report_run`] shows.
pub fn run_summary(what: &str, result: &RunResult) -> String {
    match &result.status {
        RunStatus::Succeeded => format!("{what}: succeeded"),
        RunStatus::Cancelled => format!("{what}: cancelled"),
        RunStatus::Failed { .. } => format!("{what} {}", result.status_text().to_lowercase()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(status: RunStatus) -> RunResult {
        RunResult {
            status,
            steps: vec![],
            log: String::new(),
        }
    }

    #[test]
    fn summaries() {
        assert_eq!(
            run_summary("Pull", &result(RunStatus::Succeeded)),
            "Pull: succeeded"
        );
        assert_eq!(
            run_summary("Pull", &result(RunStatus::Cancelled)),
            "Pull: cancelled"
        );
        assert_eq!(
            run_summary(
                "Push",
                &result(RunStatus::Failed {
                    step: 0,
                    exit_code: Some(1)
                })
            ),
            "Push failed (exit code 1)"
        );
    }

    #[test]
    fn network_command_adds_credential_env() {
        let c = network_command(GitCommand::new(["fetch"]));
        assert!(c.env.iter().any(|(k, _)| k == "GIT_ASKPASS"));
    }

    #[test]
    fn context_dir_prefers_nested_repo_cursor() {
        let base = std::env::temp_dir().join(format!("tg-ctxdir-{}", std::process::id()));
        let nested = base.join("sub");
        std::fs::create_dir_all(nested.join(".git")).unwrap();
        let ctx = ActionContext {
            cwd: base.clone(),
            cursor: Some(nested.clone()),
            ..Default::default()
        };
        assert_eq!(context_dir(&ctx), nested);
        let ctx = ActionContext {
            cwd: base.clone(),
            cursor: Some(base.join("file.txt")),
            ..Default::default()
        };
        assert_eq!(context_dir(&ctx), base);
        let _ = std::fs::remove_dir_all(&base);
    }
}
