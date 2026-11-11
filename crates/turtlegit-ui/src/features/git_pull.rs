//! "Git Pull" (`git.pull`, step 2.8).
//!
//! Remote and remote branch default to the upstream configuration of the current branch. Mode:
//! merge / rebase / fast-forward only (the default mode is a setting, fast-forward only at first); autostash, prune, tags. When the branch has no
//! upstream the dialog says so and offers to set it (steps: fetch, `branch --set-upstream-to`,
//! pull). The run goes through the progress window; its log is classified afterwards
//! (`network_ops::classify_pull`): conflicts list the conflicted files and offer to abort the
//! merge/rebase, a dirty tree / diverged branches / missing upstream get an explanation.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use slint::ComponentHandle;
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::network_ops::{
    classify_pull, conflicted_files_command, explain_network_error, parse_conflicted_files,
    pull_command, FetchOptions, FetchTarget, PullMode, PullOptions, PullOutcome, TagMode,
};
use turtlegit_core::git::progress::{GitStep, RunResult};
use turtlegit_core::git::repo::{detect_operation, Operation};
use turtlegit_core::git::{branch, network_ops};
use turtlegit_core::menu::ContextMenuRegistry;

use super::git_actions as ids;
use super::git_common::{git_service, network_command, report_run};
use super::git_net::{branch_info, run_abort, show_result, string_model, RepoCtx, ResultView};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::GitPullDialog;

thread_local! {
    static OPEN: RefCell<Option<GitPullDialog>> = const { RefCell::new(None) };
}

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ids::PULL, "Git Pull...", move |ctx| {
        open(&app, ctx).map_err(|e| ActionError::Failed(e.to_string()))
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('l'),
        ctrl: true,
        alt: false,
        shift: true,
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::PULL);
    }
}

/// Repository state the pull depends on.
#[derive(Debug, Clone)]
pub struct PullCtx {
    pub cwd: PathBuf,
    /// `None` while HEAD is detached / unborn.
    pub branch: Option<String>,
    pub detached: bool,
    pub has_upstream: bool,
}

/// Raw dialog fields.
#[derive(Debug, Clone, Default)]
pub struct Fields {
    pub remote: String,
    pub branch: String,
    /// 0 merge, 1 rebase, 2 fast-forward only.
    pub mode: i32,
    pub autostash: bool,
    pub prune: bool,
    pub tags: bool,
    pub set_upstream: bool,
}

pub fn mode_of(i: i32) -> PullMode {
    match i {
        1 => PullMode::Rebase,
        2 => PullMode::FastForwardOnly,
        _ => PullMode::Merge,
    }
}

/// Validate and build the steps: the pull itself, preceded by fetch + set-upstream when asked
/// for on a branch without upstream.
pub fn pull_steps(c: &PullCtx, f: &Fields) -> Result<Vec<GitStep>, String> {
    let remote = f.remote.trim();
    let rbranch = f.branch.trim();
    if !c.detached && c.branch.is_none() {
        return Err("The repository has no commits yet: nothing to pull into".into());
    }
    if !c.has_upstream && !c.detached {
        if remote.is_empty() {
            return Err("Choose the remote to pull from".into());
        }
        if rbranch.is_empty() {
            return Err(format!(
                "Branch '{}' has no upstream: enter the remote branch to pull",
                c.branch.as_deref().unwrap_or("")
            ));
        }
    }
    let pull = pull_command(&PullOptions {
        cwd: c.cwd.clone(),
        remote: remote.to_string(),
        branch: rbranch.to_string(),
        mode: mode_of(f.mode),
        autostash: f.autostash,
        prune: f.prune,
        tags: f.tags,
        detached: c.detached,
    })?;
    let mut steps = Vec::new();
    if !c.has_upstream && f.set_upstream {
        let cur = c.branch.as_deref().unwrap_or_default();
        let fetch = network_ops::fetch_command(&FetchOptions {
            cwd: c.cwd.clone(),
            target: FetchTarget::Remote(remote.to_string()),
            prune: false,
            tags: TagMode::Default,
            refspec: String::new(),
        })?;
        steps.push(GitStep::new(network_command(fetch)).label(format!("Fetch {remote}")));
        steps.push(
            GitStep::new(branch::set_upstream(
                &c.cwd,
                cur,
                &format!("{remote}/{rbranch}"),
            ))
            .label(format!("Set upstream of {cur} to {remote}/{rbranch}")),
        );
    }
    let label = match mode_of(f.mode) {
        PullMode::Rebase => "Pull (rebase)",
        PullMode::FastForwardOnly => "Pull (fast-forward only)",
        PullMode::Merge => "Pull",
    };
    steps.push(GitStep::new(network_command(pull)).label(label));
    Ok(steps)
}

/// Text to show under "details" for a failure: git's own error / hint lines.
pub fn error_lines(log: &str) -> String {
    log.lines()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("error:")
                || t.starts_with("fatal:")
                || t.starts_with("hint:")
                || l.starts_with('\t')
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What to tell the user after a pull; `files`/`op` only matter for conflicts.
pub fn describe_outcome(
    outcome: PullOutcome,
    log: &str,
    files: &[String],
    op: Option<Operation>,
) -> Option<ResultView> {
    let mk = |heading: &str, level, message: &str, details: String| ResultView {
        heading: heading.into(),
        level,
        message: message.into(),
        details,
        ..Default::default()
    };
    Some(match outcome {
        PullOutcome::Conflict => {
            let (msg, abort) = match op {
                Some(Operation::Rebase) => (
                    "The rebase stopped on conflicts. Resolve the conflicted files and mark them \
                     resolved (git add), then continue with 'git rebase --continue'. Or abort to \
                     return to the state before the pull.",
                    "Abort rebase",
                ),
                Some(_) => (
                    "The merge stopped on conflicts. Resolve the conflicted files, mark them \
                     resolved (git add) and commit to finish the merge. Or abort to return to \
                     the state before the pull.",
                    "Abort merge",
                ),
                None => (
                    "The pull succeeded, but re-applying your stashed local changes conflicted. \
                     Resolve the conflicts; your changes are still kept in the stash \
                     ('git stash list').",
                    "",
                ),
            };
            let mut v = mk(
                "Pull stopped: conflicts",
                1,
                msg,
                if files.is_empty() {
                    error_lines(log)
                } else {
                    format!("Conflicted files:\n{}", files.join("\n"))
                },
            );
            v.abort_text = abort.into();
            v
        }
        PullOutcome::DirtyTree => mk(
            "Pull blocked by local changes",
            2,
            "Your uncommitted changes would be overwritten. Commit or stash them, or tick \
             'Autostash' in the pull dialog, then pull again.",
            error_lines(log),
        ),
        PullOutcome::NoUpstream => mk(
            "No upstream configured",
            1,
            "The current branch does not track a remote branch. Open the pull dialog again, \
             choose the remote branch and tick 'Set this remote branch as upstream'.",
            String::new(),
        ),
        PullOutcome::Diverged => mk(
            "Local and remote have diverged",
            1,
            "A fast-forward is not possible because both sides have new commits. Pull again \
             with 'Merge' or 'Rebase'.",
            error_lines(log),
        ),
        _ => return None,
    })
}

fn handle_result(app: &AppHandle, cwd: &Path, git_dir: &Path, result: &RunResult) {
    app.refresh_panes();
    let outcome = classify_pull(&result.log);
    if outcome == PullOutcome::Conflict {
        let files = git_service()
            .run(&conflicted_files_command(cwd), None)
            .map(|o| parse_conflicted_files(&o.stdout))
            .unwrap_or_default();
        let op = detect_operation(git_dir);
        app.set_status("Pull: conflicts, resolve them to finish");
        if let Some(view) = describe_outcome(outcome, &result.log, &files, op) {
            let abort: Option<Box<dyn FnOnce() + Send>> = match op {
                Some(op @ (Operation::Merge | Operation::Rebase)) => {
                    let (app, cwd) = (app.clone(), cwd.to_path_buf());
                    Some(Box::new(move || run_abort(&app, &cwd, op)))
                }
                _ => None,
            };
            show_result(view, abort);
        }
        return;
    }
    if result.success() {
        app.set_status(format!("Pull: {}", outcome.headline()));
        return;
    }
    report_run(app, "Pull", result);
    let view = describe_outcome(outcome, &result.log, &[], None).or_else(|| {
        explain_network_error(&result.log).map(|why| ResultView {
            heading: "Pull failed".into(),
            level: 2,
            message: why,
            ..Default::default()
        })
    });
    if let Some(v) = view {
        show_result(v, None);
    }
}

fn fields(d: &GitPullDialog) -> Fields {
    Fields {
        remote: d.get_remote().to_string(),
        branch: d.get_remote_branch().to_string(),
        mode: d.get_mode(),
        autostash: d.get_autostash(),
        prune: d.get_prune(),
        tags: d.get_tags(),
        set_upstream: d.get_set_upstream(),
    }
}

fn revalidate(d: &GitPullDialog, c: &PullCtx, remotes: usize) {
    let verdict = if remotes == 0 {
        Err("This repository has no remotes. Add one in the repository settings.".to_string())
    } else if c.detached {
        Err("HEAD is detached: check out a branch before pulling".to_string())
    } else {
        pull_steps(c, &fields(d)).map(|_| ())
    };
    match verdict {
        Ok(()) => {
            d.set_error("".into());
            d.set_can_run(true);
        }
        Err(e) => {
            d.set_error(e.into());
            d.set_can_run(false);
        }
    }
}

fn close(weak: &slint::Weak<GitPullDialog>) {
    if let Some(d) = weak.upgrade() {
        let _ = d.hide();
    }
    let _ = slint::invoke_from_event_loop(|| OPEN.with(|o| *o.borrow_mut() = None));
}

pub fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), slint::PlatformError> {
    let Some(repo) = RepoCtx::load(app, ctx, "Pull") else {
        return Ok(());
    };
    if repo.info.location.is_bare() {
        app.set_status("Pull: a bare repository has no working tree");
        return Ok(());
    }
    let upstream = repo.upstream_parts();
    let pc = PullCtx {
        cwd: repo.cwd.clone(),
        branch: repo.info.branch.clone(),
        detached: repo.info.detached,
        has_upstream: upstream.is_some(),
    };
    let dlg = crate::theme::themed(GitPullDialog::new())?;
    if let Ok(s) = app.settings.lock() {
        dlg.set_mode(i32::try_from(s.pull_mode_index()).unwrap_or(2));
    }
    dlg.set_remotes(string_model(&repo.remotes));
    dlg.set_info(branch_info(&repo.info).into());
    match &upstream {
        Some((r, b)) => {
            dlg.set_remote(repo.default_remote(Some(r)).into());
            dlg.set_remote_branch(b.as_str().into());
        }
        None => {
            dlg.set_remote(repo.default_remote(None).into());
            dlg.set_remote_branch(pc.branch.clone().unwrap_or_default().into());
            if !pc.detached {
                dlg.set_notice(
                    format!(
                        "Branch '{}' has no upstream, so git does not know what to pull. \
                         Choose the remote branch below.",
                        pc.branch.as_deref().unwrap_or("")
                    )
                    .into(),
                );
                dlg.set_show_set_upstream(true);
            }
        }
    }
    let remotes = repo.remotes.len();
    revalidate(&dlg, &pc, remotes);

    let weak = dlg.as_weak();
    dlg.on_changed({
        let (weak, pc) = (weak.clone(), pc.clone());
        move || {
            if let Some(d) = weak.upgrade() {
                revalidate(&d, &pc, remotes);
            }
        }
    });
    dlg.on_cancel({
        let weak = weak.clone();
        move || close(&weak)
    });
    dlg.window().on_close_requested({
        let weak = weak.clone();
        move || {
            close(&weak);
            slint::CloseRequestResponse::HideWindow
        }
    });
    let git_dir = repo.git_dir.clone();
    dlg.on_pull({
        let (weak, app) = (weak.clone(), app.clone());
        move || {
            let Some(d) = weak.upgrade() else { return };
            let steps = match pull_steps(&pc, &fields(&d)) {
                Ok(s) => s,
                Err(e) => {
                    d.set_error(e.into());
                    return;
                }
            };
            close(&weak);
            let (app2, cwd, git_dir) = (app.clone(), pc.cwd.clone(), git_dir.clone());
            GitProgressWindow::run(&app, "Git Pull", steps, move |result| {
                handle_result(&app2, &cwd, &git_dir, &result);
            });
        }
    });
    dlg.show()?;
    OPEN.with(|o| *o.borrow_mut() = Some(dlg));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(has_upstream: bool) -> PullCtx {
        PullCtx {
            cwd: PathBuf::from("/r"),
            branch: Some("feat".into()),
            detached: false,
            has_upstream,
        }
    }

    fn f() -> Fields {
        Fields {
            remote: "origin".into(),
            branch: "main".into(),
            ..Default::default()
        }
    }

    #[test]
    fn plain_pull_step() {
        let s = pull_steps(&ctx(true), &f()).unwrap();
        assert_eq!(s.len(), 1);
        let c = &s[0].cmd;
        assert_eq!(
            c.display_args(),
            "pull --progress --no-rebase --no-autostash --end-of-options origin main"
        );
        assert!(c.env.iter().any(|(k, _)| k == "GIT_ASKPASS"));
    }

    #[test]
    fn modes_and_switches() {
        let o = Fields {
            mode: 1,
            autostash: true,
            prune: true,
            tags: true,
            ..f()
        };
        let a = pull_steps(&ctx(true), &o).unwrap()[0].cmd.display_args();
        assert!(a.contains("--rebase") && a.contains("--autostash") && a.contains("--tags"));
        let o = Fields { mode: 2, ..f() };
        assert!(pull_steps(&ctx(true), &o).unwrap()[0]
            .cmd
            .display_args()
            .contains("--ff-only"));
    }

    #[test]
    fn no_upstream_cases() {
        // needs an explicit branch
        let e = Fields {
            branch: String::new(),
            ..f()
        };
        assert!(pull_steps(&ctx(false), &e)
            .unwrap_err()
            .contains("no upstream"));
        // upstream known: empty branch is fine (plain pull)
        let plain = Fields {
            remote: String::new(),
            branch: String::new(),
            ..f()
        };
        assert_eq!(pull_steps(&ctx(true), &plain).unwrap().len(), 1);
        // setting the upstream adds fetch + set-upstream before the pull
        let s = pull_steps(
            &ctx(false),
            &Fields {
                set_upstream: true,
                ..f()
            },
        )
        .unwrap();
        let args: Vec<String> = s.iter().map(|s| s.cmd.display_args()).collect();
        assert_eq!(args.len(), 3);
        assert!(args[0].starts_with("fetch --progress"));
        assert_eq!(
            args[1],
            "branch --set-upstream-to=origin/main --end-of-options feat"
        );
        assert!(args[2].starts_with("pull --progress"));
        // without the option: just the pull
        assert_eq!(pull_steps(&ctx(false), &f()).unwrap().len(), 1);
    }

    #[test]
    fn detached_and_unborn() {
        let d = PullCtx {
            detached: true,
            branch: None,
            ..ctx(false)
        };
        assert!(pull_steps(&d, &f()).unwrap_err().contains("detached"));
        let u = PullCtx {
            branch: None,
            ..ctx(false)
        };
        assert!(pull_steps(&u, &f()).is_err());
    }

    #[test]
    fn outcome_descriptions() {
        let v = describe_outcome(
            PullOutcome::Conflict,
            "",
            &["a.txt".into(), "b/c.txt".into()],
            Some(Operation::Merge),
        )
        .unwrap();
        assert_eq!(v.abort_text, "Abort merge");
        assert!(v.details.contains("a.txt\nb/c.txt"));
        assert!(v.message.contains("commit"));
        let v = describe_outcome(PullOutcome::Conflict, "", &[], Some(Operation::Rebase)).unwrap();
        assert_eq!(v.abort_text, "Abort rebase");
        assert!(v.message.contains("--continue"));
        let v = describe_outcome(PullOutcome::Conflict, "", &[], None).unwrap();
        assert_eq!(v.abort_text, "");
        let v = describe_outcome(
            PullOutcome::DirtyTree,
            "$ git pull\nerror: Your local changes to the following files would be overwritten by merge:\n\tf.txt\nAborting\n",
            &[],
            None,
        )
        .unwrap();
        assert!(v.message.contains("Autostash"));
        assert!(v.details.contains("f.txt") && v.details.contains("error:"));
        assert!(describe_outcome(PullOutcome::UpToDate, "", &[], None).is_none());
        assert!(describe_outcome(PullOutcome::Diverged, "", &[], None).is_some());
    }
}
