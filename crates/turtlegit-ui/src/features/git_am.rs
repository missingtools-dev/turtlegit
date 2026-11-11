//! "Apply patch(es)..." (`git.am`): apply a mailbox patch series with `git am`.
//!
//! The dialog takes one patch file (or mbox / folder) per line, prefilled from the patch files
//! selected in the pane, plus the `--3way` (default on) and `--signoff` options. The command runs
//! through the progress window; afterwards the state is read: a finished series is reported in
//! the status bar, a stopped one opens the conflict list (banner "APPLYING PATCH 2/3" with
//! Continue / Skip patch / Abort), anything else shows a result box with the reason.
//! Continue / skip / abort of a stopped series are the generic operation actions of
//! `git_conflicts`. Commands and interpretation: `turtlegit_core::git::am`.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Timer};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::am::{self, AmSpec};
use turtlegit_core::git::conflict::{self, ConflictRepo};
use turtlegit_core::git::operations::{self as ops, OpOutcome};
use turtlegit_core::git::progress::GitStep;
use turtlegit_core::git::repo;
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::TaskOutcome;

use super::git_common::{git_service, repo_for};
use super::git_conflicts::open_for;
use super::git_merge::error_lines;
use super::git_net::{show_result, ResultView};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::GitAmDialog;

pub const AM: ActionId = ActionId("git.am");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let a = app.clone();
    let act =
        Action::new(AM, "Apply patch(es)...", move |ctx| open(&a, ctx)).with_shortcut(KeyBinding {
            key: Key::Char('n'),
            ctrl: true,
            alt: false,
            shift: true,
        });
    let id = act.id;
    if let Err(e) = actions.register(act) {
        tracing::warn!("cannot register {id}: {e}");
    }
}

#[derive(Clone)]
struct State {
    root: PathBuf,
    git_dir: PathBuf,
    /// Relative paths in the dialog are resolved against the pane directory.
    base: PathBuf,
}

thread_local! {
    static OPEN: RefCell<Option<(GitAmDialog, Rc<State>)>> = const { RefCell::new(None) };
}

fn dialog() -> Option<GitAmDialog> {
    OPEN.with(|o| o.borrow().as_ref().map(|(d, _)| d.clone_strong()))
}

fn close() {
    if let Some((d, _)) = OPEN.with(|o| o.borrow_mut().take()) {
        let _ = d.hide();
        Timer::single_shot(Duration::ZERO, move || drop(d));
    }
}

fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    if OPEN.with(|o| o.borrow().is_some()) {
        return Err(ActionError::Failed(
            "The apply patch dialog is already open".into(),
        ));
    }
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc
        .root
        .clone()
        .ok_or_else(|| ActionError::Failed("A bare repository has no working tree".into()))?;
    if let Some(op) = repo::detect_operation(&loc.git_dir).filter(|o| ops::is_handled(*o)) {
        return Err(ActionError::Failed(format!(
            "A {} is in progress: continue or abort it before applying patches",
            ops::op_name(op)
        )));
    }
    let prefill: Vec<String> = ctx
        .targets()
        .iter()
        .filter(|p| am::looks_like_patch_name(p))
        .map(|p| p.display().to_string())
        .collect();
    let dlg =
        crate::theme::themed(GitAmDialog::new()).map_err(|e| ActionError::Failed(e.to_string()))?;
    let branch = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dlg.set_info(format!("Apply patches to {branch}").into());
    dlg.set_files(prefill.join("\n").into());
    let st = Rc::new(State {
        root,
        git_dir: loc.git_dir,
        base: ctx.cwd.clone(),
    });
    dlg.on_cancelled(close);
    dlg.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    dlg.on_accepted({
        let app = app.clone();
        move || accept(&app)
    });
    dlg.show().map_err(|e| ActionError::Failed(e.to_string()))?;
    OPEN.with(|o| *o.borrow_mut() = Some((dlg, st)));
    Ok(())
}

fn accept(app: &AppHandle) {
    let Some((d, st)) = OPEN.with(|o| {
        o.borrow()
            .as_ref()
            .map(|(d, s)| (d.clone_strong(), Rc::clone(s)))
    }) else {
        return;
    };
    let files = match am::check_files(&am::parse_file_list(&d.get_files()), &st.base) {
        Ok(f) => f,
        Err(e) => {
            d.set_error(e.into());
            return;
        }
    };
    let spec = AmSpec {
        files,
        three_way: d.get_three_way(),
        signoff: d.get_signoff(),
    };
    let cmd = match am::am_command(&st.root, &spec) {
        Ok(c) => c,
        Err(e) => {
            d.set_error(e.into());
            return;
        }
    };
    // git refuses a dirty index only after it has created its state directory: check first.
    d.set_error("Checking the index...".into());
    let (app2, st2) = (app.clone(), (*st).clone());
    app.runner.spawn(
        "git-am-precheck",
        {
            let (root, git_dir) = (st.root.clone(), st.git_dir.clone());
            move |c| {
                let repo = ConflictRepo::new(git_service(), &root, &git_dir);
                am::has_staged_changes(&repo, Some(c)).map_err(|e| e.to_string())
            }
        },
        move |outcome| {
            let res = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(m) => Err(m),
                TaskOutcome::Cancelled => return,
            };
            let a = app2.clone();
            let _ = app2.window.upgrade_in_event_loop(move |_| match res {
                Ok(true) => {
                    if let Some(d) = dialog() {
                        d.set_error(
                            "The index has staged changes: commit or stash them first.".into(),
                        );
                    }
                }
                Ok(false) => {
                    close();
                    run(&a, &st2, cmd);
                }
                Err(e) => {
                    if let Some(d) = dialog() {
                        d.set_error(format!("Cannot check the index: {e}").into());
                    }
                }
            });
        },
    );
}

fn run(app: &AppHandle, st: &State, cmd: turtlegit_core::git::GitCommand) {
    let steps = vec![GitStep::new(cmd).label("Apply patch(es)")];
    let app2 = app.clone();
    let (root, git_dir) = (st.root.clone(), st.git_dir.clone());
    GitProgressWindow::run(app, "Apply patch(es)", steps, move |result| {
        app2.refresh_panes();
        let (ok, log) = (result.success(), result.log.clone());
        let app3 = app2.clone();
        let (root2, git_dir2, log2) = (root.clone(), git_dir.clone(), log.clone());
        app2.runner.spawn(
            "git-am-after",
            move |c| {
                let repo = ConflictRepo::new(git_service(), &root2, &git_dir2);
                let n = conflict::list_conflicts(&repo, Some(c))
                    .map(|f| f.len())
                    .unwrap_or(0);
                let after = repo::detect_operation(&git_dir2).filter(|o| ops::is_handled(*o));
                if am::leftover_state(ok, &log2, after) {
                    // refused before the first patch: forget the empty state (never --abort)
                    let _ = git_service().run(&am::quit_command(&root2), Some(c));
                    return am::classify_start(ok, &log2, None, 0, None);
                }
                let progress = after.and_then(|o| ops::read_progress(&git_dir2, o));
                am::classify_start(ok, &log2, after, n, progress)
            },
            move |outcome| {
                let TaskOutcome::Done(out) = outcome else {
                    return;
                };
                let a = app3.clone();
                let _ = app3
                    .window
                    .upgrade_in_event_loop(move |_| finished(&a, root, git_dir, out, &log));
            },
        );
    });
}

fn finished(app: &AppHandle, root: PathBuf, git_dir: PathBuf, outcome: OpOutcome, log: &str) {
    app.refresh_panes();
    match outcome {
        OpOutcome::Done(msg) => app.set_status(format!("Apply patch(es): {msg}")),
        OpOutcome::Stopped(msg) => {
            app.set_status(msg);
            open_for(app, root, git_dir);
        }
        OpOutcome::Failed(msg) => {
            app.set_status("Apply patch(es) failed");
            show_result(
                ResultView {
                    heading: "Applying the patches failed".into(),
                    level: 2,
                    message: msg,
                    details: error_lines(log),
                    abort_text: String::new(),
                },
                None,
            );
        }
    }
}
