//! "Merge" (`git.merge`, Ctrl+Alt+M) plus "Abort merge" (`git.merge-abort`) and "Continue
//! (commit merge)" (`git.merge-continue`), step 2.13.
//!
//! The dialog picks the revision with the ref picker, shows a preview computed on a worker
//! ("N commits will be merged" / up to date / can fast-forward) and builds the command from the
//! options (all rules in `turtlegit_core::git::merge`). The run goes through the progress window;
//! afterwards the log is classified: conflicts list the files and offer "Abort merge", a squash or
//! `--no-commit` merge explains how to finish, local changes in the way suggest autostash.
//! Conflicts are resolved in the conflict list / merge editor (`git_conflicts.rs`).
//!
//! Refused up front (result box instead of the dialog): another merge / rebase / cherry-pick /
//! revert in progress. A detached HEAD needs an explicit tick.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, Timer};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::checkout::{
    describe_head, load_repo_refs, picker_state, LocalChanges, RepoRefs,
};
use turtlegit_core::git::merge::{
    self, classify_merge, compute_preview, conflicted_files, in_progress_hint, merge_steps, FfMode,
    MergeOutcome, MergeSpec, STRATEGIES, STRATEGY_OPTIONS,
};
use turtlegit_core::git::parse_status::{self, StatusOptions};
use turtlegit_core::git::progress::{GitStep, RunResult, RunStatus};
use turtlegit_core::git::repo::{detect_operation, Operation};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::TaskOutcome;

use super::git_actions as ids;
use super::git_commit_search::{open_search, search_refs};
use super::git_common::{git_service, repo_for, report_err, report_run};
use super::git_net::{run_abort, show_result, string_model, ResultView};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::widgets::refpicker::RefPickerController;
use crate::GitMergeDialog;

pub const MERGE_ABORT: ActionId = ActionId("git.merge-abort");
pub const MERGE_CONTINUE: ActionId = ActionId("git.merge-continue");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let a = app.clone();
    let merge_action =
        Action::new(ids::MERGE, "Merge...", move |ctx| open(&a, ctx)).with_shortcut(KeyBinding {
            key: Key::Char('m'),
            ctrl: true,
            alt: false,
            shift: true,
        });
    let a = app.clone();
    let abort = Action::new(MERGE_ABORT, "Abort merge", move |ctx| abort_merge(&a, ctx))
        .enabled_when(merge_in_progress_fs);
    let a = app.clone();
    let cont = Action::new(MERGE_CONTINUE, "Continue (commit merge)", move |ctx| {
        continue_merge(&a, ctx)
    })
    .enabled_when(merge_in_progress_fs);
    for act in [merge_action, abort, cont] {
        let id = act.id;
        if let Err(e) = actions.register(act) {
            tracing::warn!("cannot register {id}: {e}");
        }
    }
}

/// Cheap check (no process): `MERGE_HEAD` in the `.git` directory of the pane's repository.
fn merge_in_progress_fs(ctx: &ActionContext) -> bool {
    turtlegit_core::git::repo::find_root_fs(&super::git_common::context_dir(ctx))
        .is_some_and(|r| r.join(".git").join("MERGE_HEAD").exists())
}

// ------------------------------------------------------------------- state ---

struct State {
    root: PathBuf,
    detached: bool,
    picker: RefPickerController,
    generation: Arc<AtomicU64>,
}

thread_local! {
    static OPEN: RefCell<Option<(GitMergeDialog, Rc<State>)>> = const { RefCell::new(None) };
}

fn current() -> Option<(GitMergeDialog, Rc<State>)> {
    OPEN.with(|o| {
        o.borrow()
            .as_ref()
            .map(|(d, s)| (d.clone_strong(), Rc::clone(s)))
    })
}

fn close() {
    let taken = OPEN.with(|o| o.borrow_mut().take());
    if let Some((d, _)) = taken {
        let _ = d.hide();
        Timer::single_shot(Duration::ZERO, move || drop(d));
    }
}

fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    if OPEN.with(|o| o.borrow().is_some()) {
        return Err(ActionError::Failed(
            "The merge dialog is already open".into(),
        ));
    }
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc
        .root
        .clone()
        .ok_or_else(|| ActionError::Failed("A bare repository has no working tree".into()))?;
    if let Some(op) = detect_operation(&loc.git_dir) {
        let files = conflicted_files(&git_service(), &root);
        show_in_progress(app, &root, op, files);
        return Ok(());
    }
    let (app_done, root_job, root_done) = (app.clone(), root.clone(), root);
    app.runner.spawn(
        "git-merge-load",
        move |c| load_repo_refs(&git_service(), &root_job, Some(c)),
        move |outcome| match outcome {
            TaskOutcome::Done(Ok(refs)) => {
                let a = app_done.clone();
                let _ = app_done
                    .window
                    .upgrade_in_event_loop(move |_| show(&a, root_done, refs));
            }
            TaskOutcome::Done(Err(e)) => report_err(&app_done, "Merge", e),
            TaskOutcome::Panicked(m) => report_err(&app_done, "Merge", m),
            TaskOutcome::Cancelled => {}
        },
    );
    Ok(())
}

/// Result box for "a merge/rebase/... is already running".
fn show_in_progress(app: &AppHandle, root: &std::path::Path, op: Operation, files: Vec<String>) {
    let view = in_progress_view(op, &files);
    let abort: Option<Box<dyn FnOnce() + Send>> = match op {
        Operation::Merge | Operation::Rebase => {
            let (app, root) = (app.clone(), root.to_path_buf());
            Some(Box::new(move || run_abort(&app, &root, op)))
        }
        _ => None,
    };
    show_result(view, abort);
}

pub fn in_progress_view(op: Operation, files: &[String]) -> ResultView {
    ResultView {
        heading: format!("A {} is already in progress", merge::operation_name(op)),
        level: 1,
        message: in_progress_hint(op),
        details: if files.is_empty() {
            String::new()
        } else {
            format!("Conflicted files:\n{}", files.join("\n"))
        },
        abort_text: match op {
            Operation::Merge => "Abort merge".into(),
            Operation::Rebase => "Abort rebase".into(),
            _ => String::new(),
        },
    }
}

fn show(app: &AppHandle, root: PathBuf, refs: RepoRefs) {
    if OPEN.with(|o| o.borrow().is_some()) {
        return;
    }
    let dlg = match crate::theme::themed(GitMergeDialog::new()) {
        Ok(d) => d,
        Err(e) => {
            report_err(app, "Merge", e);
            return;
        }
    };
    let detached = refs.head.detached;
    let picker = RefPickerController::from_state(picker_state(&refs.branches, &refs.tags, true));
    dlg.set_into_text(format!("Merge into: {}", describe_head(&refs.head)).into());
    dlg.set_ref_rows(picker.rows());
    let mut strategies = vec!["Default".to_string()];
    strategies.extend(STRATEGIES.iter().map(|s| s.to_string()));
    let mut opts = vec!["None".to_string()];
    opts.extend(STRATEGY_OPTIONS.iter().map(|s| s.to_string()));
    dlg.set_strategies(string_model(&strategies));
    dlg.set_strategy_opts(string_model(&opts));
    if detached {
        dlg.set_detached_warning(
            "HEAD is detached: the merge commit will not belong to any branch and is easy to \
             lose. Check out a branch first, or merge anyway."
                .into(),
        );
    }
    if !refs.changes.is_clean() {
        dlg.set_dirty_note(
            format!(
                "The working tree has {} changed file(s). The merge stops if it would \
                 overwrite them; 'Autostash' sets them aside meanwhile.",
                refs.changes.paths.len()
            )
            .into(),
        );
    }
    let state = Rc::new(State {
        root,
        detached,
        picker,
        generation: Arc::new(AtomicU64::new(0)),
    });

    dlg.on_ref_edited({
        let app = app.clone();
        move |t| {
            if let Some((d, s)) = current() {
                s.picker.type_text(&t);
                request_preview(&app, &d, &s);
            }
        }
    });
    dlg.on_ref_chosen({
        let app = app.clone();
        move |row| {
            if let Some((d, s)) = current() {
                if let Some(t) = s.picker.choose(row) {
                    d.set_ref_text(t.into());
                }
                request_preview(&app, &d, &s);
            }
        }
    });
    dlg.on_find_clicked({
        let app = app.clone();
        move || {
            if let Some((_, s)) = current() {
                let ps = search_refs(&s.picker);
                let app2 = app.clone();
                open_search(&app, s.root.clone(), ps, move |hash| {
                    if let Some((d, s)) = current() {
                        s.picker.set_text(&hash);
                        d.set_ref_text(hash.into());
                        request_preview(&app2, &d, &s);
                    }
                });
            }
        }
    });
    dlg.on_options_changed(|| {
        if let Some((d, _)) = current() {
            d.set_error("".into());
        }
    });
    dlg.on_cancelled(close);
    dlg.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    dlg.on_accepted({
        let app = app.clone();
        move || on_accepted(&app)
    });
    if let Err(e) = dlg.show() {
        report_err(app, "Merge", e);
        return;
    }
    OPEN.with(|o| *o.borrow_mut() = Some((dlg, state)));
}

fn request_preview(app: &AppHandle, dlg: &GitMergeDialog, st: &State) {
    dlg.set_error("".into());
    let target = st.picker.text();
    let gen = st.generation.fetch_add(1, Ordering::SeqCst) + 1;
    if target.trim().is_empty() {
        dlg.set_preview("".into());
        return;
    }
    let (root, generation) = (st.root.clone(), Arc::clone(&st.generation));
    let weak = app.window.clone();
    app.runner.spawn(
        "git-merge-preview",
        move |c| {
            compute_preview(&git_service(), &root, &target, Some(c)).map_err(|e| e.to_string())
        },
        move |outcome| {
            let TaskOutcome::Done(res) = outcome else {
                return;
            };
            if generation.load(Ordering::SeqCst) != gen {
                return; // a newer request superseded this one
            }
            let (text, problem) = match res {
                Ok(p) => (p.text(), p.is_problem()),
                Err(e) => (e.lines().next().unwrap_or("").to_string(), true),
            };
            let _ = weak.upgrade_in_event_loop(move |_| {
                if let Some((d, s)) = current() {
                    if s.generation.load(Ordering::SeqCst) == gen {
                        d.set_preview(text.into());
                        d.set_preview_problem(problem);
                    }
                }
            });
        },
    );
}

fn spec_from(dlg: &GitMergeDialog, st: &State) -> MergeSpec {
    let si = dlg.get_strategy_index();
    let oi = dlg.get_strategy_opt_index();
    MergeSpec {
        cwd: st.root.clone(),
        target: st.picker.text(),
        ff: FfMode::from_index(dlg.get_ff_mode()),
        squash: dlg.get_squash(),
        no_commit: dlg.get_no_commit(),
        message: dlg.get_message().to_string(),
        strategy: if si > 0 {
            STRATEGIES
                .get(si as usize - 1)
                .copied()
                .unwrap_or("")
                .into()
        } else {
            String::new()
        },
        strategy_options: if oi > 0 {
            STRATEGY_OPTIONS
                .get(oi as usize - 1)
                .map(|s| vec![s.to_string()])
                .unwrap_or_default()
        } else {
            Vec::new()
        },
        allow_unrelated: dlg.get_allow_unrelated(),
        autostash: dlg.get_autostash(),
    }
}

fn on_accepted(app: &AppHandle) {
    let Some((dlg, st)) = current() else { return };
    let spec = spec_from(&dlg, &st);
    if let Err(e) = merge::validate(&spec) {
        dlg.set_error(e.into());
        return;
    }
    if st.detached && !dlg.get_detached_ok() {
        dlg.set_error(
            "HEAD is detached: tick 'Merge into the detached HEAD anyway' to continue".into(),
        );
        return;
    }
    dlg.set_busy(true);
    let app_done = app.clone();
    app.runner.spawn(
        "git-merge-check",
        move |_| -> Result<(MergeSpec, bool), String> {
            // is there anything for the autostash to stash? (a stash of a clean tree would make
            // the later `stash pop` take somebody else's entry)
            let dirty = if spec.autostash {
                tree_dirty(&spec.cwd)?
            } else {
                false
            };
            Ok((spec, dirty))
        },
        move |outcome| {
            let res = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(m) => Err(m),
                TaskOutcome::Cancelled => return,
            };
            let a = app_done.clone();
            let _ = app_done
                .window
                .upgrade_in_event_loop(move |_| on_checked(&a, res));
        },
    );
}

fn tree_dirty(root: &std::path::Path) -> Result<bool, String> {
    let out = git_service()
        .run_checked(
            &parse_status::status_command(root, &StatusOptions::default()),
            None,
        )
        .map_err(|e| e.to_string())?;
    let parsed = parse_status::parse(&out.stdout).unwrap_or_default();
    Ok(!LocalChanges::from_status(&parsed).is_clean())
}

fn on_checked(app: &AppHandle, res: Result<(MergeSpec, bool), String>) {
    let Some((dlg, _)) = current() else { return };
    dlg.set_busy(false);
    match res {
        Err(e) => dlg.set_error(e.lines().next().unwrap_or("").to_string().into()),
        Ok((spec, dirty)) => match merge_steps(&spec, dirty) {
            Err(e) => dlg.set_error(e.into()),
            Ok(steps) => {
                close();
                run(app, spec, steps);
            }
        },
    }
}

/// Run the steps in the progress window and handle the outcome.
pub fn run(app: &AppHandle, spec: MergeSpec, steps: Vec<GitStep>) {
    let stashed = steps.len() == 3;
    let app2 = app.clone();
    GitProgressWindow::run(app, "Merge", steps, move |result| {
        handle_result(&app2, &spec, stashed, &result);
    });
}

fn handle_result(app: &AppHandle, spec: &MergeSpec, stashed: bool, result: &RunResult) {
    app.refresh_panes();
    let cwd = &spec.cwd;
    let outcome = classify_merge(&result.log);
    let failed_step = match result.status {
        RunStatus::Failed { step, .. } => Some(step),
        _ => None,
    };
    // index of the merge step: 1 with autostash, else 0
    let merge_idx = usize::from(stashed);
    let svc = git_service();
    if failed_step == Some(merge_idx)
        || (failed_step.is_none() && outcome == MergeOutcome::Conflict)
    {
        // The merge itself failed.
        let in_merge = svc
            .run(
                &turtlegit_core::git::GitCommand::new([
                    "rev-parse",
                    "-q",
                    "--git-path",
                    "MERGE_HEAD",
                ])
                .cwd(cwd),
                None,
            )
            .ok()
            .map(|o| {
                let p = o.stdout_str().trim().to_string();
                let p = std::path::Path::new(&p);
                if p.is_absolute() {
                    p.exists()
                } else {
                    cwd.join(p).exists()
                }
            })
            .unwrap_or(false);
        let files = if outcome == MergeOutcome::Conflict {
            conflicted_files(&svc, cwd)
        } else {
            Vec::new()
        };
        app.set_status(format!("Merge {}", outcome_status(outcome, result)));
        // No merge state and our autostash is waiting: give the user's changes back.
        if stashed && !in_merge {
            restore_stash(app, cwd);
        }
        let view = describe_failure(outcome, &result.log, &files, stashed, in_merge);
        let abort: Option<Box<dyn FnOnce() + Send>> = if in_merge {
            let (app, cwd) = (app.clone(), cwd.clone());
            Some(Box::new(move || run_abort(&app, &cwd, Operation::Merge)))
        } else {
            None
        };
        show_result(view, abort);
        return;
    }
    if stashed && failed_step == Some(2) {
        app.set_status("Merge done, but re-applying the stashed changes failed");
        show_result(
            ResultView {
                heading: "Merge done: your stashed changes conflict".into(),
                level: 1,
                message: "The merge succeeded, but re-applying your local changes (stashed \
                          before the merge) conflicted. Resolve the conflicts; the changes are \
                          still kept in the stash ('Stash list...')."
                    .into(),
                details: error_lines(&result.log),
                abort_text: String::new(),
            },
            None,
        );
        return;
    }
    if !result.success() {
        report_run(app, "Merge", result);
        return;
    }
    app.set_status(format!("Merge: {}", outcome.headline()));
    if let Some(v) = describe_success(outcome) {
        show_result(v, None);
    }
}

fn outcome_status(o: MergeOutcome, r: &RunResult) -> String {
    match o {
        MergeOutcome::Other => r.status_text().to_lowercase(),
        o => o.headline().to_string(),
    }
}

/// Put an autostash back after a merge that did not start.
fn restore_stash(app: &AppHandle, cwd: &std::path::Path) {
    let steps = vec![
        GitStep::new(turtlegit_core::git::GitCommand::new(["stash", "pop"]).cwd(cwd))
            .label("Re-apply stashed changes"),
    ];
    let app2 = app.clone();
    GitProgressWindow::run(app, "Restore stashed changes", steps, move |r| {
        report_run(&app2, "Restore stashed changes", &r);
        app2.refresh_panes();
    });
}

/// git's own error / hint lines out of a log.
pub fn error_lines(log: &str) -> String {
    log.lines()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("error:")
                || t.starts_with("fatal:")
                || t.starts_with("hint:")
                || t.starts_with("CONFLICT")
                || l.starts_with('\t')
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Result box for a merge that failed or stopped on conflicts.
pub fn describe_failure(
    outcome: MergeOutcome,
    log: &str,
    files: &[String],
    stashed: bool,
    in_merge: bool,
) -> ResultView {
    let stash_note = if stashed && in_merge {
        " Your local changes were stashed before the merge and stay in the stash until you \
         pop them ('Stash list...')."
    } else {
        ""
    };
    let mk = |heading: &str, level, message: String, details: String| ResultView {
        heading: heading.into(),
        level,
        message,
        details,
        abort_text: String::new(),
    };
    match outcome {
        MergeOutcome::Conflict => {
            let mut v = mk(
                "Merge stopped: conflicts",
                1,
                format!(
                    "Open 'Resolve conflicts...' (Ctrl+Shift+K, Git menu) to resolve the conflicted \
                     files and mark them resolved, then use 'Continue (commit merge)' to \
                     finish. 'Abort merge' returns to the state before the merge.{stash_note}"
                ),
                if files.is_empty() {
                    error_lines(log)
                } else {
                    format!("Conflicted files:\n{}", files.join("\n"))
                },
            );
            if in_merge {
                v.abort_text = "Abort merge".into();
            }
            v
        }
        MergeOutcome::DirtyTree => mk(
            "Merge blocked by local changes",
            2,
            "Your uncommitted changes (or untracked files) would be overwritten. Commit or \
             stash them, or tick 'Autostash' in the merge dialog, then merge again."
                .into(),
            error_lines(log),
        ),
        MergeOutcome::UnrelatedHistories => mk(
            "Unrelated histories",
            1,
            "The two histories share no commit. Tick 'Allow unrelated histories' to merge \
             them anyway."
                .into(),
            String::new(),
        ),
        MergeOutcome::NotFastForward => mk(
            "Cannot fast-forward",
            1,
            "Both sides have new commits, so 'Fast-forward only' is not possible. Merge with \
             the default or 'No fast-forward' policy."
                .into(),
            String::new(),
        ),
        _ => mk(
            "Merge failed",
            2,
            format!("git reported an error.{stash_note}"),
            error_lines(log),
        ),
    }
}

/// Result box for successes that need a next step.
pub fn describe_success(outcome: MergeOutcome) -> Option<ResultView> {
    let mk = |heading: &str, message: &str| ResultView {
        heading: heading.into(),
        level: 0,
        message: message.into(),
        ..Default::default()
    };
    match outcome {
        MergeOutcome::SquashStaged => Some(mk(
            "Squash merge staged",
            "The changes are staged but nothing is committed. Review them and commit with \
             'Commit...'.",
        )),
        MergeOutcome::StoppedBeforeCommit => Some(mk(
            "Merged, not committed",
            "The merge went well and stopped before committing as requested. Review the result \
             and use 'Continue (commit merge)' (or 'Commit...') to create the merge commit, or \
             'Abort merge' to undo it.",
        )),
        _ => None,
    }
}

// ----------------------------------------------------- abort / continue ---

fn abort_merge(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc.root.clone().unwrap_or_else(|| loc.git_dir.clone());
    match detect_operation(&loc.git_dir) {
        Some(Operation::Merge) => {
            run_abort(app, &root, Operation::Merge);
            Ok(())
        }
        _ => Err(ActionError::Failed("No merge in progress".into())),
    }
}

fn continue_merge(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc.root.clone().unwrap_or_else(|| loc.git_dir.clone());
    if detect_operation(&loc.git_dir) != Some(Operation::Merge) {
        return Err(ActionError::Failed("No merge in progress".into()));
    }
    let files = conflicted_files(&git_service(), &root);
    if !files.is_empty() {
        show_result(
            ResultView {
                heading: "Conflicts remain".into(),
                level: 1,
                message: "Resolve these files and mark them resolved (git add) before \
                          committing the merge."
                    .into(),
                details: files.join("\n"),
                abort_text: "Abort merge".into(),
            },
            Some(Box::new({
                let (app, root) = (app.clone(), root);
                move || run_abort(&app, &root, Operation::Merge)
            })),
        );
        return Ok(());
    }
    let steps = vec![GitStep::new(merge::continue_command(&root)).label("Commit the merge")];
    let app2 = app.clone();
    GitProgressWindow::run(app, "Continue merge", steps, move |r| {
        report_run(&app2, "Merge commit", &r);
        app2.refresh_panes();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_progress_views() {
        let v = in_progress_view(Operation::Merge, &["a".into(), "b".into()]);
        assert_eq!(v.abort_text, "Abort merge");
        assert!(v.details.contains("a\nb"));
        assert!(in_progress_view(Operation::CherryPick, &[])
            .abort_text
            .is_empty());
        assert_eq!(
            in_progress_view(Operation::Rebase, &[]).abort_text,
            "Abort rebase"
        );
    }

    #[test]
    fn failure_descriptions() {
        let v = describe_failure(MergeOutcome::Conflict, "", &["f.txt".into()], true, true);
        assert_eq!(v.abort_text, "Abort merge");
        assert!(v.details.contains("f.txt"));
        assert!(v.message.contains("stash"));
        assert!(v.message.contains("Resolve conflicts"));
        let v = describe_failure(
            MergeOutcome::DirtyTree,
            "error: x would be overwritten\n\tf\n",
            &[],
            false,
            false,
        );
        assert!(v.message.contains("Autostash") && v.details.contains("\tf"));
        assert!(v.abort_text.is_empty());
        assert!(
            describe_failure(MergeOutcome::NotFastForward, "", &[], false, false)
                .message
                .contains("Fast-forward only")
        );
    }

    #[test]
    fn success_descriptions() {
        assert!(describe_success(MergeOutcome::SquashStaged).is_some());
        assert!(describe_success(MergeOutcome::StoppedBeforeCommit)
            .unwrap()
            .message
            .contains("Continue"));
        assert!(describe_success(MergeOutcome::Merged).is_none());
        assert!(describe_success(MergeOutcome::FastForward).is_none());
    }

    #[test]
    fn error_line_filter() {
        let l = error_lines("$ git merge x\nerror: boom\nhello\n\tfile\nCONFLICT (content): a\n");
        assert_eq!(l, "error: boom\n\tfile\nCONFLICT (content): a");
    }
}
