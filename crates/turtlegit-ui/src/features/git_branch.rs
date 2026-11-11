//! Create branch / create tag / manage branches (`git.branch`, Ctrl+Shift+B), step 2.7.
//!
//! One window, three modes: **Branch** (name validated with the core ref-name rules, "based
//! on" ref picker, switch after creation), **Tag** (lightweight or annotated, force) and
//! **Manage branches** (delete with an unmerged warning that offers `-D`, rename, set upstream).
//! Create actions run in the shared `GitProgressWindow`; the small manage operations run on a
//! worker and update the list in place. Rules and command builders:
//! `turtlegit_core::git::checkout` and `git::{branch, tag}`.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, SharedString, Timer, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::branch;
use turtlegit_core::git::checkout::{
    branch_detail, can_delete, check_ref_name, create_branch_steps, create_tag_command,
    delete_confirm_text, describe_head, is_not_merged_error, kind_of, load_repo_refs, picker_state,
    rename_check, unmerged_confirm_text, upstream_check, CreateBranch, CreateTag, RepoRefs,
};
use turtlegit_core::git::progress::GitStep;
use turtlegit_core::git::refpicker::RefKind;
use turtlegit_core::git::repo;
use turtlegit_core::git::{GitCommand, GitError, GitOutput};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::TaskOutcome;

use super::git_actions as ids;
use super::git_commit_search::{open_search, search_refs, RevLive};
use super::git_common::{context_dir, git_service, repo_for, report_err, report_run};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::widgets::refpicker::RefPickerController;
use crate::{BranchDialog, BranchRow};

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ids::BRANCH, "Create branch...", move |ctx| open(&app, ctx))
        .with_shortcut(KeyBinding {
            key: Key::Char('b'),
            ctrl: true,
            alt: false,
            shift: true,
        })
        .enabled_when(|ctx| repo::find_root_fs(&context_dir(ctx)).is_some());
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::BRANCH);
    }
}

struct State {
    root: PathBuf,
    refs: RefCell<RepoRefs>,
    picker: RefPickerController,
    live: Rc<RevLive>,
    rows: Rc<VecModel<BranchRow>>,
    upstreams: Rc<VecModel<SharedString>>,
    pending_delete: RefCell<Option<String>>,
    /// The card asks for `-D` (unmerged) instead of the plain "delete merged branch" question.
    pending_force: std::cell::Cell<bool>,
}

thread_local! {
    static OPEN: RefCell<Option<(BranchDialog, Rc<State>)>> = const { RefCell::new(None) };
}

fn current() -> Option<(BranchDialog, Rc<State>)> {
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

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    if OPEN.with(|o| o.borrow().is_some()) {
        return Err(ActionError::Failed(
            "The branch dialog is already open".into(),
        ));
    }
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc
        .root
        .ok_or_else(|| ActionError::Failed("A bare repository has no working tree".into()))?;
    let (app_done, root_job, root_done) = (app.clone(), root.clone(), root);
    app.runner.spawn(
        "git-branch-load",
        move |c| load_repo_refs(&git_service(), &root_job, Some(c)),
        move |outcome| match outcome {
            TaskOutcome::Done(Ok(refs)) => {
                let a = app_done.clone();
                let _ = app_done
                    .window
                    .upgrade_in_event_loop(move |_| show(&a, root_done, refs));
            }
            TaskOutcome::Done(Err(e)) => report_err(&app_done, "Create branch", e),
            TaskOutcome::Panicked(m) => report_err(&app_done, "Create branch", m),
            TaskOutcome::Cancelled => {}
        },
    );
    Ok(())
}

fn rows_of(refs: &RepoRefs) -> Vec<BranchRow> {
    let mut locals: Vec<_> = refs.branches.iter().filter(|b| !b.is_remote).collect();
    locals.sort_by(|a, b| a.name.cmp(&b.name));
    locals
        .into_iter()
        .map(|b| BranchRow {
            name: b.name.clone().into(),
            detail: branch_detail(b).into(),
            current: b.is_current,
        })
        .collect()
}

/// Push a fresh `RepoRefs` into the dialog (after a manage operation).
fn fill(dlg: &BranchDialog, st: &State) {
    let refs = st.refs.borrow();
    dlg.set_current_text(describe_head(&refs.head).into());
    st.rows.set_vec(rows_of(&refs));
    st.upstreams.set_vec(
        refs.branches
            .iter()
            .filter(|b| b.is_remote && !b.name.ends_with("/HEAD"))
            .map(|b| SharedString::from(b.name.as_str()))
            .collect::<Vec<_>>(),
    );
}

fn show(app: &AppHandle, root: PathBuf, refs: RepoRefs) {
    if OPEN.with(|o| o.borrow().is_some()) {
        return;
    }
    let dlg = match crate::theme::themed(BranchDialog::new()) {
        Ok(d) => d,
        Err(e) => {
            report_err(app, "Create branch", e);
            return;
        }
    };
    let picker = RefPickerController::from_state(picker_state(&refs.branches, &refs.tags, true));
    picker.set_text("HEAD");
    dlg.set_ref_text("HEAD".into());
    dlg.set_ref_rows(picker.rows());
    let rows = Rc::new(VecModel::<BranchRow>::default());
    let upstreams = Rc::new(VecModel::<SharedString>::default());
    dlg.set_branches(ModelRc::from(rows.clone()));
    dlg.set_upstreams(ModelRc::from(upstreams.clone()));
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
        rows,
        upstreams,
        pending_delete: RefCell::new(None),
        pending_force: std::cell::Cell::new(false),
    });
    fill(&dlg, &state);
    update_track(&dlg, &state);

    dlg.on_cancelled(close);
    dlg.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    dlg.on_ref_edited(|t| {
        if let Some((d, s)) = current() {
            s.picker.type_text(&t);
            s.live.request(&t);
            update_track(&d, &s);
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
            update_track(&d, &s);
        }
    });
    dlg.on_name_edited(|_| {
        if let Some((d, s)) = current() {
            validate_live(&d, &s);
        }
    });
    dlg.on_mode_changed(|m| {
        if let Some((d, s)) = current() {
            d.set_mode(m);
            d.set_info("".into());
            validate_live(&d, &s);
        }
    });
    dlg.on_accepted({
        let app = app.clone();
        move || on_accepted(&app)
    });
    dlg.on_select(|i| {
        if let Some((d, s)) = current() {
            on_select(&d, &s, i);
        }
    });
    dlg.on_delete_clicked({
        let app = app.clone();
        move || ask_delete(&app)
    });
    dlg.on_confirm_delete({
        let app = app.clone();
        move || {
            let force = current().is_some_and(|(_, s)| s.pending_force.get());
            on_delete(&app, force)
        }
    });
    dlg.on_keep_branch(|| {
        if let Some((d, s)) = current() {
            s.pending_delete.take();
            d.set_confirm_text("".into());
        }
    });
    dlg.on_rename_clicked({
        let app = app.clone();
        move |new| on_rename(&app, new.as_str())
    });
    dlg.on_upstream_clicked({
        let app = app.clone();
        move |up| on_upstream(&app, up.as_str())
    });

    if let Err(e) = dlg.show() {
        report_err(app, "Create branch", e);
        return;
    }
    state.live.request("HEAD");
    OPEN.with(|o| *o.borrow_mut() = Some((dlg, state)));
}

/// A commit chosen in the search dialog: put it into the picker and show what it is.
fn set_rev(hash: &str) {
    if let Some((d, s)) = current() {
        s.picker.set_text(hash);
        d.set_ref_text(hash.into());
        if d.get_mode() == 0 && super::git_commit_search::name_is_replaceable(d.get_name().as_str())
        {
            d.set_name(super::git_commit_search::suggested_branch_name(hash).into());
        }
        d.invoke_focus_picker();
        s.live.request(hash);
        update_track(&d, &s);
    }
}

/// Tracking only makes sense when the start point is a branch.
fn update_track(dlg: &BranchDialog, st: &State) {
    let refs = st.refs.borrow();
    let kind = kind_of(&st.picker.text(), &refs.branches, &refs.tags);
    dlg.set_track_enabled(matches!(
        kind,
        Some(RefKind::LocalBranch | RefKind::RemoteBranch)
    ));
    dlg.set_error("".into());
}

/// Error text for the name typed so far (empty = fine / nothing typed yet).
fn name_problem(mode: i32, name: &str, force_tag: bool, refs: &RepoRefs) -> String {
    let name = name.trim();
    if name.is_empty() {
        return String::new();
    }
    if mode == 0 {
        if let Err(e) = check_ref_name(name, true) {
            return e.to_string();
        }
        if refs.branches.iter().any(|b| !b.is_remote && b.name == name) {
            return format!("A branch named '{name}' already exists");
        }
    } else if mode == 1 {
        if let Err(e) = check_ref_name(name, false) {
            return e.to_string();
        }
        if !force_tag && refs.tags.iter().any(|t| t.name == name) {
            return format!("A tag named '{name}' already exists (tick Force to move it)");
        }
    }
    String::new()
}

fn validate_live(dlg: &BranchDialog, st: &State) {
    let p = name_problem(
        dlg.get_mode(),
        dlg.get_name().as_str(),
        dlg.get_force_tag(),
        &st.refs.borrow(),
    );
    dlg.set_error(p.into());
}

fn on_accepted(app: &AppHandle) {
    let Some((dlg, st)) = current() else { return };
    let mode = dlg.get_mode();
    let name = dlg.get_name().trim().to_string();
    if name.is_empty() {
        dlg.set_error(
            if mode == 0 {
                "Enter a branch name"
            } else {
                "Enter a tag name"
            }
            .into(),
        );
        return;
    }
    let problem = name_problem(mode, &name, dlg.get_force_tag(), &st.refs.borrow());
    if !problem.is_empty() {
        dlg.set_error(problem.into());
        return;
    }
    let base = st.picker.text();
    let base = base.trim();
    let (steps, title) = if mode == 0 {
        let refs = st.refs.borrow();
        let kind = kind_of(base, &refs.branches, &refs.tags);
        let spec = CreateBranch {
            name,
            start: (!base.is_empty()).then(|| base.to_string()),
            start_kind: kind,
            track: dlg.get_track() && dlg.get_track_enabled(),
            switch: dlg.get_switch_after(),
        };
        match create_branch_steps(&st.root, &spec) {
            Ok(s) => (s, "Create branch"),
            Err(e) => {
                dlg.set_error(e.into());
                return;
            }
        }
    } else {
        let tag = CreateTag {
            name: name.clone(),
            rev: (!base.is_empty()).then(|| base.to_string()),
            message: dlg
                .get_annotated()
                .then(|| dlg.get_message().trim().to_string()),
            force: dlg.get_force_tag(),
        };
        match create_tag_command(&st.root, &tag) {
            Ok(c) => (
                vec![GitStep::new(c).label(format!("Create tag '{name}'"))],
                "Create tag",
            ),
            Err(e) => {
                dlg.set_error(e.into());
                return;
            }
        }
    };
    close();
    let app2 = app.clone();
    GitProgressWindow::run(app, title, steps, move |result| {
        report_run(&app2, title, &result);
        app2.refresh_panes();
    });
}

// ---- manage mode -----------------------------------------------------------------------

fn selected_name(dlg: &BranchDialog, st: &State) -> Option<String> {
    let i = usize::try_from(dlg.get_selected()).ok()?;
    st.rows.row_data_name(i)
}

trait RowName {
    fn row_data_name(&self, i: usize) -> Option<String>;
}
impl RowName for VecModel<BranchRow> {
    fn row_data_name(&self, i: usize) -> Option<String> {
        use slint::Model;
        self.row_data(i).map(|r| r.name.to_string())
    }
}

fn on_select(dlg: &BranchDialog, st: &State, i: i32) {
    dlg.set_selected(i);
    dlg.set_error("".into());
    dlg.set_info("".into());
    dlg.set_confirm_text("".into());
    st.pending_delete.take();
    let Some(name) = selected_name(dlg, st) else {
        return;
    };
    dlg.set_rename_text(name.clone().into());
    let refs = st.refs.borrow();
    let up = refs
        .branches
        .iter()
        .find(|b| !b.is_remote && b.name == name)
        .and_then(|b| b.upstream.clone())
        .or_else(|| {
            refs.branches
                .iter()
                .find(|b| b.is_remote)
                .map(|b| b.name.clone())
        })
        .unwrap_or_default();
    dlg.set_upstream_text(up.into());
}

/// First step of a delete: ask in the card. A branch that is not merged into HEAD goes straight
/// to a plain `-d`, which git refuses; that refusal raises the unmerged warning card.
fn ask_delete(app: &AppHandle) {
    let Some((dlg, st)) = current() else { return };
    let Some(name) = selected_name(&dlg, &st) else {
        return;
    };
    if let Err(e) = can_delete(&st.refs.borrow().branches, &name) {
        dlg.set_error(e.into());
        return;
    }
    dlg.set_error("".into());
    st.pending_force.set(false);
    *st.pending_delete.borrow_mut() = Some(name.clone());
    let cmd = branch::is_merged_into_head(&st.root, &name);
    let app_done = app.clone();
    app.runner.spawn(
        "git-branch-merged",
        move |c| {
            git_service()
                .run(&cmd, Some(c))
                .map(|o| o.success())
                .unwrap_or(false)
        },
        move |outcome| {
            let TaskOutcome::Done(merged) = outcome else {
                return;
            };
            let a = app_done.clone();
            let _ = app_done.window.upgrade_in_event_loop(move |_| {
                let Some((dlg, st)) = current() else { return };
                if merged {
                    let cur = st.refs.borrow().head.head.clone();
                    dlg.set_confirm_text(delete_confirm_text(&name, cur.as_deref()).into());
                    dlg.set_confirm_primary("Delete".into());
                } else {
                    on_delete(&a, false);
                }
            });
        },
    );
}

fn on_delete(app: &AppHandle, force: bool) {
    let Some((dlg, st)) = current() else { return };
    let name = st.pending_delete.borrow().clone();
    let Some(name) = name else { return };
    if let Err(e) = can_delete(&st.refs.borrow().branches, &name) {
        dlg.set_error(e.into());
        return;
    }
    dlg.set_confirm_text("".into());
    manage_op(
        app,
        branch::delete(&st.root, &name, force),
        format!("Deleted branch '{name}'"),
        Some(name),
    );
}

fn on_rename(app: &AppHandle, new: &str) {
    let Some((dlg, st)) = current() else { return };
    let Some(old) = selected_name(&dlg, &st) else {
        return;
    };
    let new = new.trim();
    if let Err(e) = rename_check(&st.refs.borrow().branches, &old, new) {
        dlg.set_error(e.into());
        return;
    }
    manage_op(
        app,
        branch::rename(&st.root, &old, new),
        format!("Renamed '{old}' to '{new}'"),
        None,
    );
}

fn on_upstream(app: &AppHandle, up: &str) {
    let Some((dlg, st)) = current() else { return };
    let Some(name) = selected_name(&dlg, &st) else {
        return;
    };
    let up = up.trim();
    if let Err(e) = upstream_check(&st.refs.borrow().branches, up) {
        dlg.set_error(e.into());
        return;
    }
    manage_op(
        app,
        branch::set_upstream(&st.root, &name, up),
        format!("'{name}' now tracks {up}"),
        None,
    );
}

type ManageResult = (Result<GitOutput, GitError>, Result<RepoRefs, GitError>);

/// Run one quick command on a worker, then reload the refs and update the list.
/// `delete_of`: the branch a non-forced delete was for (an unmerged refusal asks to force).
fn manage_op(app: &AppHandle, cmd: GitCommand, ok: String, delete_of: Option<String>) {
    let Some((dlg, st)) = current() else { return };
    dlg.set_busy(true);
    dlg.set_error("".into());
    dlg.set_info("".into());
    let root = st.root.clone();
    let app_done = app.clone();
    let forced = cmd.args.iter().any(|a| a == "-D");
    app.runner.spawn(
        "git-branch-manage",
        move |c| -> ManageResult {
            let svc = git_service();
            let out = svc.run(&cmd, Some(c));
            let refs = load_repo_refs(&svc, &root, Some(c));
            (out, refs)
        },
        move |outcome| {
            let TaskOutcome::Done(res) = outcome else {
                return;
            };
            let a = app_done.clone();
            let _ = app_done
                .window
                .upgrade_in_event_loop(move |_| manage_done(&a, res, ok, delete_of, forced));
        },
    );
}

fn manage_done(
    app: &AppHandle,
    (out, refs): ManageResult,
    ok: String,
    delete_of: Option<String>,
    forced: bool,
) {
    let Some((dlg, st)) = current() else { return };
    dlg.set_busy(false);
    if let Ok(r) = refs {
        *st.refs.borrow_mut() = r;
        fill(&dlg, &st);
    }
    match out {
        Ok(o) if o.success() => {
            dlg.set_selected(-1);
            dlg.set_info(ok.clone().into());
            app.set_status(ok);
            app.refresh_panes();
        }
        Ok(o) => {
            let err = o.stderr_str();
            match delete_of {
                Some(name) if !forced && is_not_merged_error(&err) => {
                    dlg.set_confirm_text(unmerged_confirm_text(&name).into());
                    dlg.set_confirm_primary("Delete anyway (-D)".into());
                    st.pending_force.set(true);
                    *st.pending_delete.borrow_mut() = Some(name);
                }
                _ => dlg.set_error(first_line(&err).into()),
            }
        }
        Err(e) => dlg.set_error(first_line(&e.to_string()).into()),
    }
}
