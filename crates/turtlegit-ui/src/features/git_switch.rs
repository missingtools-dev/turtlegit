//! Switch/Checkout dialog (`git.switch`, Ctrl+Shift+S), step 2.7.
//!
//! Choose a branch (a remote branch creates a tracking local branch), a tag or any typed
//! revision (both detach HEAD, with a warning), optionally create a new branch at the target,
//! optionally force. Before switching the working tree is checked: local changes that the
//! target would overwrite are listed and the user chooses Cancel / Stash and switch (re-apply
//! optional) / Force. The git work runs in the shared `GitProgressWindow`; afterwards the panes
//! are refreshed. All rules live in `turtlegit_core::git::checkout` (unit and integration
//! tested there).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, SharedString, Timer, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::checkout::{
    check_dirty, describe_head, load_repo_refs, picker_state, resolve_target, switch_steps,
    target_hint, DirtyChoice, DirtyDecision, NewBranch, RepoRefs, SwitchSpec, SwitchTarget,
};
use turtlegit_core::git::repo;
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::TaskOutcome;

use super::git_actions as ids;
use super::git_commit_search::{open_search, search_refs, RevLive};
use super::git_common::{git_service, repo_for, report_err, report_run};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::widgets::refpicker::RefPickerController;
use crate::SwitchDialog;

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ids::SWITCH, "Switch/Checkout...", move |ctx| {
        open(&app, ctx)
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('s'),
        ctrl: true,
        alt: false,
        shift: true,
    })
    .enabled_when(|ctx| repo::find_root_fs(&super::git_common::context_dir(ctx)).is_some());
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::SWITCH);
    }
}

struct State {
    root: PathBuf,
    refs: RefCell<RepoRefs>,
    picker: RefPickerController,
    live: Rc<RevLive>,
    conflicts: Rc<VecModel<SharedString>>,
    pending: RefCell<Option<SwitchSpec>>,
    /// Branch name this dialog filled in itself (so a new selection may replace it).
    auto_name: RefCell<String>,
}

thread_local! {
    static OPEN: RefCell<Option<(SwitchDialog, Rc<State>)>> = const { RefCell::new(None) };
}

fn current() -> Option<(SwitchDialog, Rc<State>)> {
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
        // Usually called from one of the dialog's own callbacks: drop it a turn later.
        Timer::single_shot(Duration::ZERO, move || drop(d));
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    if OPEN.with(|o| o.borrow().is_some()) {
        return Err(ActionError::Failed(
            "The switch dialog is already open".into(),
        ));
    }
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc.root.ok_or_else(|| {
        ActionError::Failed("A bare repository has no working tree to switch".into())
    })?;
    let (app_done, root_job, root_done) = (app.clone(), root.clone(), root);
    app.runner.spawn(
        "git-switch-load",
        move |c| load_repo_refs(&git_service(), &root_job, Some(c)),
        move |outcome| match outcome {
            TaskOutcome::Done(Ok(refs)) => {
                let a = app_done.clone();
                let _ = app_done
                    .window
                    .upgrade_in_event_loop(move |_| show(&a, root_done, refs));
            }
            TaskOutcome::Done(Err(e)) => report_err(&app_done, "Switch", e),
            TaskOutcome::Panicked(m) => report_err(&app_done, "Switch", m),
            TaskOutcome::Cancelled => {}
        },
    );
    Ok(())
}

fn show(app: &AppHandle, root: PathBuf, refs: RepoRefs) {
    if OPEN.with(|o| o.borrow().is_some()) {
        return;
    }
    let dlg = match crate::theme::themed(SwitchDialog::new()) {
        Ok(d) => d,
        Err(e) => {
            report_err(app, "Switch", e);
            return;
        }
    };
    let picker = RefPickerController::from_state(picker_state(&refs.branches, &refs.tags, true));
    let conflicts = Rc::new(VecModel::<SharedString>::default());
    dlg.set_current_text(describe_head(&refs.head).into());
    dlg.set_ref_rows(picker.rows());
    dlg.set_conflicts(ModelRc::from(conflicts.clone()));
    if !refs.changes.is_clean() {
        dlg.set_dirty_note(
            format!(
                "The working tree has {} changed file(s). They are kept when the switch does not touch them.",
                refs.changes.paths.len()
            )
            .into(),
        );
    }
    let live = RevLive::new(app, root.clone(), |_, state| {
        if let Some((d, _)) = current() {
            let (info, kind) = state.info();
            d.set_rev_info(info.into());
            d.set_rev_info_kind(kind);
        }
    });
    let state = Rc::new(State {
        root,
        refs: RefCell::new(refs),
        picker,
        live,
        conflicts,
        auto_name: RefCell::new(String::new()),
        pending: RefCell::new(None),
    });

    dlg.on_ref_edited(|t| {
        if let Some((d, s)) = current() {
            s.picker.type_text(&t);
            s.live.request(&t);
            auto_branch(&d, &s);
            refresh_info(&d, &s);
        }
    });
    dlg.on_find_clicked({
        let app = app.clone();
        move || {
            if let Some((_, s)) = current() {
                let ps = search_refs(&s.picker);
                open_search(&app, s.root.clone(), ps, |hash| set_rev(&hash));
            }
        }
    });
    dlg.on_ref_chosen(|row| {
        if let Some((d, s)) = current() {
            if let Some(t) = s.picker.choose(row) {
                s.live.request(&t);
                d.set_ref_text(t.into());
            }
            auto_branch(&d, &s);
            refresh_info(&d, &s);
        }
    });
    dlg.on_options_changed(|| {
        if let Some((d, s)) = current() {
            refresh_info(&d, &s);
        }
    });
    dlg.on_new_name_edited(|_| {
        if let Some((d, _)) = current() {
            d.set_error("".into());
        }
    });
    dlg.on_cancelled(close);
    dlg.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    dlg.on_back(|| {
        if let Some((d, s)) = current() {
            d.set_phase(0);
            s.pending.take();
        }
    });
    dlg.on_accepted({
        let app = app.clone();
        move || on_accepted(&app)
    });
    dlg.on_stash_switch({
        let app = app.clone();
        move || {
            if let Some((d, _)) = current() {
                let reapply = d.get_reapply();
                start(&app, Some(DirtyChoice::StashAndSwitch { reapply }));
            }
        }
    });
    dlg.on_force_switch({
        let app = app.clone();
        move || start(&app, Some(DirtyChoice::Force))
    });

    if let Err(e) = dlg.show() {
        report_err(app, "Switch", e);
        return;
    }
    OPEN.with(|o| *o.borrow_mut() = Some((dlg, state)));
}

/// A commit chosen in the search dialog: put it into the picker and show what it is.
fn set_rev(hash: &str) {
    if let Some((d, s)) = current() {
        s.picker.set_text(hash);
        d.set_ref_text(hash.into());
        // A picked commit has no branch of its own: offer to create one.
        d.set_create_new(true);
        if super::git_commit_search::name_is_replaceable(d.get_new_name().as_str())
            || *s.auto_name.borrow() == d.get_new_name().as_str()
        {
            let n = super::git_commit_search::suggested_branch_name(hash);
            *s.auto_name.borrow_mut() = n.clone();
            d.set_new_name(n.into());
        }
        d.invoke_focus_picker();
        s.live.request(hash);
        refresh_info(&d, &s);
    }
}

/// After the user picks or types a target: a remote branch without a local counterpart ticks
/// "create new branch" with the remote's own short name (so it can be pushed back under the same
/// name); moving to any other kind of target removes what was filled in automatically.
fn auto_branch(dlg: &SwitchDialog, st: &State) {
    let target = {
        let refs = st.refs.borrow();
        resolve_target(&st.picker.text(), &refs.branches, &refs.tags, &refs.remotes)
    };
    let name = dlg.get_new_name().to_string();
    let ours = {
        let a = st.auto_name.borrow();
        !a.is_empty() && *a == name
    };
    match target {
        Ok(SwitchTarget::Remote { local, .. }) => {
            if name.trim().is_empty() || ours {
                dlg.set_create_new(true);
                dlg.set_new_name(local.clone().into());
                dlg.set_track(true);
                *st.auto_name.borrow_mut() = local;
            }
        }
        _ if ours => {
            dlg.set_create_new(false);
            dlg.set_new_name("".into());
            st.auto_name.borrow_mut().clear();
        }
        _ => {}
    }
}

/// Text under the picker for the current input.
fn refresh_info(dlg: &SwitchDialog, st: &State) {
    let refs = st.refs.borrow();
    dlg.set_error("".into());
    let text = st.picker.text();
    if text.trim().is_empty() {
        dlg.set_target_info("".into());
        dlg.set_target_warn(false);
        return;
    }
    match resolve_target(&text, &refs.branches, &refs.tags, &refs.remotes) {
        Ok(t) => {
            let is_branch = matches!(t, SwitchTarget::Local(_) | SwitchTarget::Remote { .. });
            dlg.set_track_enabled(is_branch);
            let (hint, warn) = if dlg.get_create_new() {
                (format!("The new branch starts at {}.", text.trim()), false)
            } else {
                target_hint(&t, &refs.branches)
            };
            dlg.set_target_info(hint.into());
            dlg.set_target_warn(warn);
        }
        Err(e) => {
            dlg.set_target_info(e.into());
            dlg.set_target_warn(true);
        }
    }
}

fn build_spec(dlg: &SwitchDialog, st: &State) -> Result<SwitchSpec, String> {
    let refs = st.refs.borrow();
    let target = resolve_target(&st.picker.text(), &refs.branches, &refs.tags, &refs.remotes)?;
    let is_branch = matches!(target, SwitchTarget::Local(_) | SwitchTarget::Remote { .. });
    let new_branch = dlg.get_create_new().then(|| NewBranch {
        name: dlg.get_new_name().trim().to_string(),
        track: dlg.get_track() && is_branch,
    });
    let spec = SwitchSpec {
        target,
        new_branch,
        force: dlg.get_force(),
    };
    spec.validate()?;
    if let Some(nb) = &spec.new_branch {
        if refs
            .branches
            .iter()
            .any(|b| !b.is_remote && b.name == nb.name)
        {
            return Err(format!("A branch named '{}' already exists", nb.name));
        }
    }
    Ok(spec)
}

fn on_accepted(app: &AppHandle) {
    let Some((dlg, st)) = current() else { return };
    let spec = match build_spec(&dlg, &st) {
        Ok(s) => s,
        Err(e) => {
            dlg.set_error(e.into());
            return;
        }
    };
    if spec.force {
        *st.pending.borrow_mut() = Some(spec);
        start(app, Some(DirtyChoice::Force));
        return;
    }
    dlg.set_busy(true);
    dlg.set_error("".into());
    let root = st.root.clone();
    let app_done = app.clone();
    app.runner.spawn(
        "git-switch-check",
        move |c| -> Result<(SwitchSpec, DirtyDecision), String> {
            let svc = git_service();
            let refs = load_repo_refs(&svc, &root, Some(c)).map_err(|e| e.to_string())?;
            let d = check_dirty(&svc, &root, &refs.changes, &spec, Some(c))
                .map_err(|e| e.to_string())?;
            Ok((spec, d))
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

fn on_checked(app: &AppHandle, res: Result<(SwitchSpec, DirtyDecision), String>) {
    let Some((dlg, st)) = current() else { return };
    dlg.set_busy(false);
    match res {
        Err(e) => dlg.set_error(first_line(&e).into()),
        Ok((spec, DirtyDecision::Clean | DirtyDecision::Carry(_))) => {
            *st.pending.borrow_mut() = Some(spec);
            start(app, Some(DirtyChoice::Plain));
        }
        Ok((spec, DirtyDecision::Conflicts(files))) => {
            *st.pending.borrow_mut() = Some(spec);
            st.conflicts.set_vec(
                files
                    .into_iter()
                    .map(SharedString::from)
                    .collect::<Vec<_>>(),
            );
            dlg.set_phase(1);
        }
        Ok((_, DirtyDecision::Unmerged(_))) => dlg.set_error(
            "There are unresolved merge conflicts; resolve or abort the merge first.".into(),
        ),
    }
}

/// Close the dialog and run the switch in the progress window.
fn start(app: &AppHandle, choice: Option<DirtyChoice>) {
    let Some((dlg, st)) = current() else { return };
    // `force` from the form goes through `pending`; the conflict view's buttons too.
    let spec = match st.pending.borrow().clone() {
        Some(s) => s,
        None => match build_spec(&dlg, &st) {
            Ok(s) => s,
            Err(e) => {
                dlg.set_error(e.into());
                return;
            }
        },
    };
    let steps = switch_steps(&st.root, &spec, choice.unwrap_or(DirtyChoice::Plain));
    close();
    let app2 = app.clone();
    GitProgressWindow::run(app, "Switch/Checkout", steps, move |result| {
        report_run(&app2, "Switch", &result);
        app2.refresh_panes();
    });
}
