//! Repository settings (`git.settings`, Ctrl+Alt+S), step 2.12.
//!
//! One tabbed window: **General** (identity and a few core options, local or `--global`),
//! **Remotes** (add / edit / remove / test connection), **Branches** (upstream tracking),
//! **Ignore** (`.gitignore` / `.git/info/exclude` editor), **Config** (searchable effective
//! config with scope badges) and **Hooks** (read-only). Validation, command builders and
//! loaders live in `turtlegit_core::git::repo_settings`; every write runs on a worker and is
//! followed by a reload of the whole snapshot.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::checkout::upstream_check;
use turtlegit_core::git::config::{self, ConfigScope};
use turtlegit_core::git::progress::GitStep;
use turtlegit_core::git::remote;
use turtlegit_core::git::repo;
use turtlegit_core::git::repo_settings::{self as rs, IgnoreTarget, Snapshot, Source};
use turtlegit_core::git::{branch, GitCommand, GitError, GitService};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::{TaskContext, TaskOutcome};

use super::git_actions as ids;
use super::git_common::{context_dir, git_service, network_command, repo_for, report_err};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::{SettingsDialog, SettingsRow};

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ids::SETTINGS, "Repository settings...", move |ctx| {
        open(&app, ctx)
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('t'),
        ctrl: true,
        alt: false,
        shift: true,
    })
    .enabled_when(|ctx| repo::find_root_fs(&context_dir(ctx)).is_some());
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::SETTINGS);
    }
}

/// A destructive action waiting for the user's confirmation.
enum Pending {
    RemoveRemote(String),
    Unset(ConfigScope, String),
}

struct GeneralRow {
    key: &'static str,
    orig: String,
    value: String,
}

struct State {
    root: PathBuf,
    common_dir: PathBuf,
    snap: RefCell<Snapshot>,
    general: RefCell<Vec<GeneralRow>>,
    search: RefCell<String>,
    pending: RefCell<Option<Pending>>,
    general_m: Rc<VecModel<SettingsRow>>,
    remotes_m: Rc<VecModel<SettingsRow>>,
    branches_m: Rc<VecModel<SettingsRow>>,
    config_m: Rc<VecModel<SettingsRow>>,
    hooks_m: Rc<VecModel<SettingsRow>>,
    upstreams_m: Rc<VecModel<SharedString>>,
}

thread_local! {
    static OPEN: RefCell<Option<(SettingsDialog, Rc<State>)>> = const { RefCell::new(None) };
}

fn current() -> Option<(SettingsDialog, Rc<State>)> {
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

fn row(c1: impl Into<String>, c2: impl Into<String>, c3: impl Into<String>) -> SettingsRow {
    SettingsRow {
        c1: c1.into().into(),
        c2: c2.into().into(),
        c3: c3.into().into(),
        c4: SharedString::default(),
        hint: SharedString::default(),
    }
}

fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    if let Some((d, _)) = current() {
        let _ = d.show(); // already open: bring it forward
        return Ok(());
    }
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc.root.clone().unwrap_or_else(|| loc.git_dir.clone());
    let common = loc.common_dir.clone();
    let (root_job, common_job) = (root.clone(), common.clone());
    let app_done = app.clone();
    app.runner.spawn(
        "git-settings-load",
        move |c| rs::load_snapshot(&git_service(), &root_job, &common_job, &[], Some(c)),
        move |outcome| match outcome {
            TaskOutcome::Done(Ok(snap)) => {
                let a = app_done.clone();
                let _ = app_done
                    .window
                    .upgrade_in_event_loop(move |_| show(&a, root, common, snap));
            }
            TaskOutcome::Done(Err(e)) => report_err(&app_done, "Repository settings", e),
            TaskOutcome::Panicked(m) => report_err(&app_done, "Repository settings", m),
            TaskOutcome::Cancelled => {}
        },
    );
    Ok(())
}

fn show(app: &AppHandle, root: PathBuf, common_dir: PathBuf, snap: Snapshot) {
    if OPEN.with(|o| o.borrow().is_some()) {
        return;
    }
    let dlg = match crate::theme::themed(SettingsDialog::new()) {
        Ok(d) => d,
        Err(e) => {
            report_err(app, "Repository settings", e);
            return;
        }
    };
    let model = |m: &Rc<VecModel<SettingsRow>>| ModelRc::from(m.clone());
    let st = Rc::new(State {
        root,
        common_dir,
        snap: RefCell::new(snap),
        general: RefCell::new(Vec::new()),
        search: RefCell::new(String::new()),
        pending: RefCell::new(None),
        general_m: Rc::default(),
        remotes_m: Rc::default(),
        branches_m: Rc::default(),
        config_m: Rc::default(),
        hooks_m: Rc::default(),
        upstreams_m: Rc::default(),
    });
    dlg.set_general(model(&st.general_m));
    dlg.set_remotes(model(&st.remotes_m));
    dlg.set_branches(model(&st.branches_m));
    dlg.set_config(model(&st.config_m));
    dlg.set_hooks(model(&st.hooks_m));
    dlg.set_upstreams(ModelRc::from(st.upstreams_m.clone()));
    dlg.set_repo_text(st.root.display().to_string().into());
    fill_general(&dlg, &st);
    fill_rest(&dlg, &st);
    load_ignore(&dlg, &st);
    wire(&dlg, app);

    if let Err(e) = dlg.show() {
        report_err(app, "Repository settings", e);
        return;
    }
    OPEN.with(|o| *o.borrow_mut() = Some((dlg, st)));
}

// ---- filling the models -------------------------------------------------------------------

fn source_of(global: bool) -> Source {
    if global {
        Source::Global
    } else {
        Source::Local
    }
}

fn fill_general(dlg: &SettingsDialog, st: &State) {
    let snap = st.snap.borrow();
    let src = source_of(dlg.get_global_scope());
    let mut rows = Vec::new();
    let mut model_rows = Vec::new();
    for (key, hint) in rs::GENERAL_KEYS {
        let v = rs::value_in(&snap.config, key, src)
            .unwrap_or("")
            .to_string();
        let eff = match rs::effective(&snap.config, key) {
            Some(e) => format!(
                "effective: {}   ({}, {})",
                e.value(),
                e.source.label(),
                e.origin_path()
            ),
            None => "not set (git default)".to_string(),
        };
        model_rows.push(SettingsRow {
            c1: key.into(),
            c2: v.clone().into(),
            c3: eff.into(),
            c4: SharedString::default(),
            hint: hint.into(),
        });
        rows.push(GeneralRow {
            key,
            orig: v.clone(),
            value: v,
        });
    }
    *st.general.borrow_mut() = rows;
    st.general_m.set_vec(model_rows);
    let gpg_on = rs::effective(&snap.config, "commit.gpgsign")
        .is_some_and(|e| e.value().eq_ignore_ascii_case("true"));
    dlg.set_general_note(
        if snap.gpg_missing {
            if gpg_on {
                "Warning: commit.gpgsign is enabled but no gpg program was found; commits will fail."
            } else {
                "Note: no gpg program was found, so commit signing is not available."
            }
        } else {
            ""
        }
        .into(),
    );
}

fn one_line(s: &str) -> String {
    s.replace('\n', " \u{23ce} ")
}

fn fill_config(dlg: &SettingsDialog, st: &State) {
    let snap = st.snap.borrow();
    let q = st.search.borrow();
    let shown = rs::filter_entries(&snap.config, &q);
    dlg.set_cfg_count(format!("{} of {} entries", shown.len(), snap.config.len()).into());
    let rows: Vec<SettingsRow> = shown
        .iter()
        .map(|e| SettingsRow {
            c1: e.source.label().into(),
            c2: e.key().into(),
            c3: one_line(e.value()).into(),
            c4: e.origin_path().into(),
            hint: SharedString::default(),
        })
        .collect();
    st.config_m.set_vec(rows);
    dlg.set_cfg_sel(-1);
}

/// Everything except the General tab (which may hold unsaved edits) and the ignore editor.
fn fill_rest(dlg: &SettingsDialog, st: &State) {
    let snap = st.snap.borrow();
    st.remotes_m.set_vec(
        snap.remotes
            .iter()
            .map(|r| row(&r.name, &r.fetch_url, &r.push_url))
            .collect::<Vec<_>>(),
    );
    let mut locals: Vec<_> = snap.branches.iter().filter(|b| !b.is_remote).collect();
    locals.sort_by(|a, b| a.name.cmp(&b.name));
    st.branches_m.set_vec(
        locals
            .iter()
            .map(|b| {
                row(
                    format!("{}{}", if b.is_current { "* " } else { "" }, b.name),
                    b.upstream.clone().unwrap_or_default(),
                    rs::tracking_text(b),
                )
            })
            .collect::<Vec<_>>(),
    );
    st.upstreams_m.set_vec(
        snap.branches
            .iter()
            .filter(|b| b.is_remote && !b.name.ends_with("/HEAD"))
            .map(|b| SharedString::from(b.name.as_str()))
            .collect::<Vec<_>>(),
    );
    st.hooks_m.set_vec(
        snap.hooks
            .iter()
            .map(|h| row(&h.name, "", h.path.display().to_string()))
            .collect::<Vec<_>>(),
    );
    dlg.set_hooks_dir(snap.hooks_dir.display().to_string().into());
    dlg.set_global_ignore(
        if snap.global_ignore_configured {
            snap.global_ignore.clone()
        } else {
            format!("{} (default, not configured)", snap.global_ignore)
        }
        .into(),
    );
    drop(snap);
    fill_config(dlg, st);
    dlg.set_remote_sel(-1);
    dlg.set_branch_sel(-1);
}

fn ignore_target(dlg: &SettingsDialog) -> IgnoreTarget {
    if dlg.get_ignore_target() == 1 {
        IgnoreTarget::InfoExclude
    } else {
        IgnoreTarget::GitIgnore
    }
}

fn load_ignore(dlg: &SettingsDialog, st: &State) {
    let path = ignore_target(dlg).path(&st.root, &st.common_dir);
    dlg.set_ignore_path(path.display().to_string().into());
    match rs::read_ignore(&path) {
        Ok(t) => {
            dlg.set_ignore_text(t.into());
            dlg.set_error("".into());
        }
        Err(e) => dlg.set_error(format!("Cannot read {}: {e}", path.display()).into()),
    }
}

// ---- running operations -------------------------------------------------------------------

type JobResult = (Result<String, String>, Result<Snapshot, GitError>);

fn run_ok(svc: &GitService, cmd: &GitCommand, c: &TaskContext) -> Result<(), String> {
    svc.run_checked(cmd, Some(c))
        .map(|_| ())
        .map_err(|e| match e {
            GitError::Failed { stderr, .. } => first_line(&stderr),
            other => first_line(&other.to_string()),
        })
}

/// `git config --unset-all`: "was not set" (exit 5) is fine.
fn run_unset(svc: &GitService, cmd: &GitCommand, c: &TaskContext) -> Result<(), String> {
    match svc.run(cmd, Some(c)) {
        Ok(o) if o.success() || o.status == Some(5) => Ok(()),
        Ok(o) => Err(first_line(&o.stderr_str())),
        Err(e) => Err(first_line(&e.to_string())),
    }
}

/// Run `job` on a worker, reload the snapshot and refresh the window.
fn run_op(
    app: &AppHandle,
    dlg: &SettingsDialog,
    st: &State,
    job: impl FnOnce(&GitService, &TaskContext) -> Result<String, String> + Send + 'static,
) {
    dlg.set_busy(true);
    dlg.set_error("".into());
    dlg.set_info("".into());
    let (root, common) = (st.root.clone(), st.common_dir.clone());
    let app_done = app.clone();
    app.runner.spawn(
        "git-settings-op",
        move |c| -> JobResult {
            let svc = git_service();
            let res = job(&svc, c);
            let snap = rs::load_snapshot(&svc, &root, &common, &[], Some(c));
            (res, snap)
        },
        move |outcome| {
            let TaskOutcome::Done(res) = outcome else {
                return;
            };
            let a = app_done.clone();
            let _ = app_done
                .window
                .upgrade_in_event_loop(move |_| op_done(&a, res));
        },
    );
}

fn op_done(app: &AppHandle, (res, snap): JobResult) {
    let Some((dlg, st)) = current() else { return };
    dlg.set_busy(false);
    if let Ok(s) = snap {
        *st.snap.borrow_mut() = s;
        let dirty = st.general.borrow().iter().any(|g| g.value != g.orig);
        let saved_general = res.is_ok() && dlg.get_tab() == 0;
        if !dirty || saved_general {
            fill_general(&dlg, &st);
        }
        fill_rest(&dlg, &st);
    }
    match res {
        Ok(msg) => {
            dlg.set_info(msg.clone().into());
            app.set_status(msg);
            app.refresh_panes();
        }
        Err(e) => dlg.set_error(e.into()),
    }
}

// ---- callbacks ----------------------------------------------------------------------------

fn wire(dlg: &SettingsDialog, app: &AppHandle) {
    dlg.on_dismiss(close);
    dlg.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    dlg.on_tab_changed(|t| {
        if let Some((d, _)) = current() {
            d.set_tab(t);
            d.set_error("".into());
            d.set_info("".into());
            d.set_confirm_text("".into());
        }
    });
    dlg.on_confirm_no(|| {
        if let Some((d, s)) = current() {
            s.pending.take();
            d.set_confirm_text("".into());
        }
    });
    if let Ok(s) = app.settings.lock() {
        dlg.set_pull_mode(i32::try_from(s.pull_mode_index()).unwrap_or(2));
    }
    dlg.on_pull_mode_changed({
        let app = app.clone();
        move |index| {
            let i = usize::try_from(index)
                .unwrap_or(2)
                .min(turtlegit_core::settings::PULL_MODES.len() - 1);
            if let Ok(mut s) = app.settings.lock() {
                s.pull_mode = turtlegit_core::settings::PULL_MODES[i].to_string();
            }
        }
    });
    wire_general(dlg, app);
    wire_remotes(dlg, app);
    wire_branches(dlg, app);
    wire_ignore(dlg);
    wire_config(dlg, app);
    dlg.on_confirm_yes({
        let app = app.clone();
        move || {
            let Some((dlg, st)) = current() else { return };
            dlg.set_confirm_text("".into());
            let Some(p) = st.pending.take() else { return };
            match p {
                Pending::RemoveRemote(name) => {
                    let cmd = remote::remove(&st.root, &name);
                    run_op(&app, &dlg, &st, move |svc, c| {
                        run_ok(svc, &cmd, c).map(|()| format!("Removed remote '{name}'"))
                    });
                    dlg.set_rem_name("".into());
                    dlg.set_rem_fetch("".into());
                    dlg.set_rem_push("".into());
                }
                Pending::Unset(scope, key) => {
                    let cmd = config::unset(&st.root, scope, &key);
                    run_op(&app, &dlg, &st, move |svc, c| {
                        run_unset(svc, &cmd, c).map(|()| format!("Unset {key}"))
                    });
                }
            }
        }
    });
}

fn wire_general(dlg: &SettingsDialog, app: &AppHandle) {
    dlg.on_general_edited(|i, t| {
        if let Some((_, s)) = current() {
            if let Some(g) = s.general.borrow_mut().get_mut(i as usize) {
                g.value = t.to_string();
            }
        }
    });
    dlg.on_scope_changed(|global| {
        if let Some((d, s)) = current() {
            d.set_global_scope(global);
            d.set_error("".into());
            fill_general(&d, &s);
        }
    });
    dlg.on_save_general({
        let app = app.clone();
        move || {
            let Some((dlg, st)) = current() else { return };
            let scope = rs::scope_for(dlg.get_global_scope());
            let mut cmds: Vec<(GitCommand, bool)> = Vec::new();
            for g in st.general.borrow().iter().filter(|g| g.value != g.orig) {
                let v = g.value.trim();
                if let Err(e) = rs::validate_general(g.key, v) {
                    dlg.set_error(e.into());
                    return;
                }
                if v.is_empty() {
                    cmds.push((config::unset(&st.root, scope, g.key), true));
                } else {
                    cmds.push((config::set(&st.root, scope, g.key, v), false));
                }
            }
            if cmds.is_empty() {
                dlg.set_info("Nothing changed".into());
                return;
            }
            let n = cmds.len();
            let label = if scope == ConfigScope::Global {
                "global"
            } else {
                "local"
            };
            run_op(&app, &dlg, &st, move |svc, c| {
                for (cmd, unset) in &cmds {
                    if *unset {
                        run_unset(svc, cmd, c)?;
                    } else {
                        run_ok(svc, cmd, c)?;
                    }
                }
                Ok(format!("Saved {n} {label} setting(s)"))
            });
        }
    });
}

fn selected_remote(dlg: &SettingsDialog, st: &State) -> Option<remote::Remote> {
    let i = usize::try_from(dlg.get_remote_sel()).ok()?;
    st.snap.borrow().remotes.get(i).cloned()
}

fn wire_remotes(dlg: &SettingsDialog, app: &AppHandle) {
    dlg.on_remote_select(|i| {
        let Some((d, s)) = current() else { return };
        d.set_remote_sel(i);
        d.set_error("".into());
        if let Some(r) = selected_remote(&d, &s) {
            d.set_rem_name(r.name.into());
            d.set_rem_fetch(r.fetch_url.into());
            d.set_rem_push(r.push_url.into());
        }
    });
    dlg.on_remote_add({
        let app = app.clone();
        move || {
            let Some((dlg, st)) = current() else { return };
            let name = dlg.get_rem_name().trim().to_string();
            let fetch = dlg.get_rem_fetch().trim().to_string();
            let push = dlg.get_rem_push().trim().to_string();
            let push = if push.is_empty() { fetch.clone() } else { push };
            let check = rs::validate_remote_name(&name)
                .and_then(|()| rs::validate_url(&fetch).map_err(|e| format!("Fetch URL: {e}")))
                .and_then(|()| rs::validate_url(&push).map_err(|e| format!("Push URL: {e}")));
            if let Err(e) = check {
                dlg.set_error(e.into());
                return;
            }
            if st.snap.borrow().remotes.iter().any(|r| r.name == name) {
                dlg.set_error(format!("A remote named '{name}' already exists").into());
                return;
            }
            let mut cmds = vec![remote::add(&st.root, &name, &fetch)];
            if push != fetch {
                cmds.push(remote::set_url(&st.root, &name, &push, true));
            }
            run_op(&app, &dlg, &st, move |svc, c| {
                for cmd in &cmds {
                    run_ok(svc, cmd, c)?;
                }
                Ok(format!("Added remote '{name}'"))
            });
        }
    });
    dlg.on_remote_apply({
        let app = app.clone();
        move || {
            let Some((dlg, st)) = current() else { return };
            let Some(old) = selected_remote(&dlg, &st) else {
                return;
            };
            let name = dlg.get_rem_name().trim().to_string();
            let fetch = dlg.get_rem_fetch().trim().to_string();
            let push = dlg.get_rem_push().trim().to_string();
            let push = if push.is_empty() { fetch.clone() } else { push };
            if name != old.name && st.snap.borrow().remotes.iter().any(|r| r.name == name) {
                dlg.set_error(format!("A remote named '{name}' already exists").into());
                return;
            }
            let cmds = match rs::remote_edit_commands(&st.root, &old, &name, &fetch, &push) {
                Ok(c) => c,
                Err(e) => {
                    dlg.set_error(e.into());
                    return;
                }
            };
            if cmds.is_empty() {
                dlg.set_info("Nothing changed".into());
                return;
            }
            run_op(&app, &dlg, &st, move |svc, c| {
                for cmd in &cmds {
                    run_ok(svc, cmd, c)?;
                }
                Ok(format!("Updated remote '{name}'"))
            });
        }
    });
    dlg.on_remote_remove(|| {
        let Some((dlg, st)) = current() else { return };
        let Some(r) = selected_remote(&dlg, &st) else {
            return;
        };
        dlg.set_confirm_text(
            format!(
                "Remove remote '{}'? Its remote-tracking branches and settings are deleted from this repository.",
                r.name
            )
            .into(),
        );
        dlg.set_confirm_yes_text("Remove".into());
        *st.pending.borrow_mut() = Some(Pending::RemoveRemote(r.name));
    });
    dlg.on_remote_test({
        let app = app.clone();
        move || {
            let Some((dlg, st)) = current() else { return };
            let Some(r) = selected_remote(&dlg, &st) else {
                return;
            };
            let cmd = network_command(rs::test_connection_command(&st.root, &r.name));
            let step = GitStep::new(cmd).label(format!("Test connection to '{}'", r.name));
            let app2 = app.clone();
            GitProgressWindow::run(&app, "Test connection", vec![step], move |result| {
                super::git_common::report_run(&app2, "Test connection", &result);
            });
        }
    });
}

fn selected_branch(dlg: &SettingsDialog, st: &State) -> Option<String> {
    let i = usize::try_from(dlg.get_branch_sel()).ok()?;
    let r = st.branches_m.row_data(i)?;
    Some(r.c1.trim_start_matches("* ").to_string())
}

fn wire_branches(dlg: &SettingsDialog, app: &AppHandle) {
    dlg.on_branch_select(|i| {
        let Some((d, s)) = current() else { return };
        d.set_branch_sel(i);
        d.set_error("".into());
        if let Some(r) = usize::try_from(i)
            .ok()
            .and_then(|i| s.branches_m.row_data(i))
        {
            d.set_upstream_text(r.c2);
        }
    });
    dlg.on_set_upstream({
        let app = app.clone();
        move || {
            let Some((dlg, st)) = current() else { return };
            let Some(name) = selected_branch(&dlg, &st) else {
                return;
            };
            let up = dlg.get_upstream_text().trim().to_string();
            if let Err(e) = upstream_check(&st.snap.borrow().branches, &up) {
                dlg.set_error(e.into());
                return;
            }
            let cmd = branch::set_upstream(&st.root, &name, &up);
            run_op(&app, &dlg, &st, move |svc, c| {
                run_ok(svc, &cmd, c).map(|()| format!("'{name}' now tracks {up}"))
            });
        }
    });
    dlg.on_unset_upstream({
        let app = app.clone();
        move || {
            let Some((dlg, st)) = current() else { return };
            let Some(name) = selected_branch(&dlg, &st) else {
                return;
            };
            let cmd = branch::unset_upstream(&st.root, &name);
            run_op(&app, &dlg, &st, move |svc, c| {
                run_ok(svc, &cmd, c).map(|()| format!("'{name}' no longer has an upstream"))
            });
            dlg.set_upstream_text("".into());
        }
    });
}

fn wire_ignore(dlg: &SettingsDialog) {
    dlg.on_ignore_target_changed(|t| {
        if let Some((d, s)) = current() {
            d.set_ignore_target(t);
            d.set_info("".into());
            load_ignore(&d, &s);
        }
    });
    dlg.on_ignore_reload(|| {
        if let Some((d, s)) = current() {
            d.set_info("".into());
            load_ignore(&d, &s);
        }
    });
    dlg.on_ignore_save(|| {
        let Some((d, s)) = current() else { return };
        let path = ignore_target(&d).path(&s.root, &s.common_dir);
        match rs::write_ignore(&path, d.get_ignore_text().as_str()) {
            Ok(written) => {
                d.set_ignore_text(written.into());
                d.set_error("".into());
                d.set_info(format!("Saved {}", path.display()).into());
            }
            Err(e) => d.set_error(format!("Cannot save {}: {e}", path.display()).into()),
        }
    });
}

fn wire_config(dlg: &SettingsDialog, app: &AppHandle) {
    dlg.on_cfg_search_edited(|q| {
        if let Some((d, s)) = current() {
            *s.search.borrow_mut() = q.to_string();
            fill_config(&d, &s);
        }
    });
    dlg.on_cfg_select(|i| {
        let Some((d, s)) = current() else { return };
        d.set_cfg_sel(i);
        d.set_error("".into());
        if let Some(r) = usize::try_from(i).ok().and_then(|i| s.config_m.row_data(i)) {
            d.set_cfg_key(r.c2.clone());
            // the model shows a one-line value; fetch the real one from the snapshot
            let snap = s.snap.borrow();
            let src = Source::parse(r.c1.as_str());
            let v = rs::value_in(&snap.config, r.c2.as_str(), src)
                .unwrap_or("")
                .to_string();
            d.set_cfg_value(v.into());
            d.set_cfg_global(src == Source::Global);
        }
    });
    dlg.on_cfg_apply({
        let app = app.clone();
        move || {
            let Some((dlg, st)) = current() else { return };
            let key = dlg.get_cfg_key().trim().to_string();
            let value = dlg.get_cfg_value().to_string();
            if let Err(e) =
                rs::validate_config_key(&key).and_then(|()| rs::validate_config_value(&value))
            {
                dlg.set_error(e.into());
                return;
            }
            let scope = rs::scope_for(dlg.get_cfg_global());
            let cmd = config::set(&st.root, scope, &key, &value);
            run_op(&app, &dlg, &st, move |svc, c| {
                run_ok(svc, &cmd, c).map(|()| format!("Set {key}"))
            });
        }
    });
    dlg.on_cfg_unset(|| {
        let Some((dlg, st)) = current() else { return };
        let key = dlg.get_cfg_key().trim().to_string();
        if let Err(e) = rs::validate_config_key(&key) {
            dlg.set_error(e.into());
            return;
        }
        let scope = rs::scope_for(dlg.get_cfg_global());
        let label = if scope == ConfigScope::Global {
            "global"
        } else {
            "local"
        };
        dlg.set_confirm_text(
            format!("Remove all values of '{key}' from the {label} configuration?").into(),
        );
        dlg.set_confirm_yes_text("Unset".into());
        *st.pending.borrow_mut() = Some(Pending::Unset(scope, key));
    });
}
