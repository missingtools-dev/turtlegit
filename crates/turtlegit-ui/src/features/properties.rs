//! Properties, Alt+Enter (step 1.9).
//!
//! `file.properties` shows the built-in dialog by default. With the setting
//! `system_properties` (Settings > Integration) it first asks the desktop's file manager
//! service to show its own window (`external::show_os_properties`, on a worker thread) and
//! falls back to the built-in dialog when the session has no such service. The dialog shows: name, path,
//! type, link target, size (directories are measured in a background task and
//! shown progressively), times, owner/group pickers, a permission checkbox grid
//! with an octal field kept in sync, and Apply. With several items selected the
//! dialog is a summary (count and total size) without permission editing.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::admin::{Account, AdminSession};
use turtlegit_core::adminmode::{
    account_name, apply_plan_via, describe_admin_error, path_info_via,
};
use turtlegit_core::external::{
    known_users_and_groups, mode_string, ownership, set_mode, set_owner, show_os_properties,
};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::props::{
    dir_size, format_size_long, format_time_utc, mode_to_bits, mode_to_octal, parse_octal,
    path_info, plan_apply, set_bit, ApplyPlan, DirTotals, BIT_COUNT,
};
use turtlegit_core::sftp::{ops::Ep, Session};
use turtlegit_core::tasks::{Progress, TaskHandle, TaskOutcome};

use crate::app::AppHandle;
use crate::PropertiesDialog;

pub const PROPERTIES: ActionId = ActionId("file.properties");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(PROPERTIES, "Properties", move |ctx| {
        let targets = ctx.targets();
        if targets.is_empty() {
            return Err(ActionError::Failed("Nothing selected".into()));
        }
        show_properties(
            &app,
            targets,
            app.admin.session(ctx.active_pane),
            app.sftp.session(ctx.active_pane),
        );
        Ok(())
    })
    .with_shortcut(KeyBinding::alt(Key::Enter))
    .enabled_when(|ctx: &ActionContext| !ctx.targets().is_empty());
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {PROPERTIES}: {e}");
    }
}

fn show_properties(
    app: &AppHandle,
    targets: Vec<PathBuf>,
    session: Option<Arc<AdminSession>>,
    remote: Option<Arc<Session>>,
) {
    // An administrator tab always uses the built-in dialog: the desktop's own window would
    // read and change things as the normal user.
    // The built-in dialog is the default; the desktop's own one is opt-in (Settings > Integration).
    let system = app.settings.lock().is_ok_and(|s| s.system_properties);
    if session.is_some() || remote.is_some() || targets.len() != 1 || !system {
        open_fallback(app, targets, session, remote);
        return;
    }
    let path = targets[0].clone();
    let a1 = app.clone();
    let p2 = path.clone();
    app.runner.spawn(
        "os-properties",
        move |_| show_os_properties(&path),
        move |outcome| match outcome {
            TaskOutcome::Done(Ok(())) => a1.set_status("Opened the desktop properties window"),
            TaskOutcome::Cancelled => {}
            TaskOutcome::Done(Err(e)) => {
                tracing::debug!("no OS properties dialog: {e}");
                let a3 = a1.clone();
                let _ = a1
                    .window
                    .upgrade_in_event_loop(move |_| open_fallback(&a3, vec![p2], None, None));
            }
            TaskOutcome::Panicked(m) => a1.set_status(format!("Properties failed: {m}")),
        },
    );
}

// ------------------------------------------------------------ pure logic ---

/// Count of files / folders among the selection (not following links).
pub fn summarize(paths: &[PathBuf]) -> (usize, usize) {
    let dirs = paths
        .iter()
        .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()))
        .count();
    (paths.len() - dirs, dirs)
}

/// Size line during and after a walk.
pub fn size_text(bytes: u64, t: Option<DirTotals>) -> String {
    match t {
        Some(t) => format!(
            "{}, {} files, {} folders",
            format_size_long(bytes),
            t.files,
            t.dirs
        ),
        None => format_size_long(bytes),
    }
}

/// Execute a plan on one path. Owner first: `chown` clears setuid/setgid bits,
/// so the mode must be applied afterwards.
pub fn run_plan(path: &Path, plan: &ApplyPlan, recursive: bool) -> Result<(), String> {
    if plan.user.is_some() || plan.group.is_some() {
        set_owner(path, plan.user.as_deref(), plan.group.as_deref(), recursive)
            .map_err(|e| format!("Could not change owner/group: {e}"))?;
    }
    if let Some(mode) = plan.mode {
        set_mode(path, mode, recursive)
            .map_err(|e| format!("Could not change permissions: {e}"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------- dialog ---

struct PermState {
    path: PathBuf,
    is_dir: bool,
    orig_mode: u32,
    mode: u32,
    orig_user: String,
    orig_group: String,
    /// What the running Apply task is changing; adopted when it succeeds.
    pending: Option<ApplyPlan>,
    /// Administrator tab: the helper and the machine's users and groups.
    admin: Option<AdminAccess>,
    /// SFTP tab: the connection and the server's users and groups.
    remote: Option<RemoteAccess>,
    is_symlink: bool,
}

#[derive(Clone)]
struct RemoteAccess {
    session: Arc<Session>,
    users: Vec<Account>,
    groups: Vec<Account>,
}

#[derive(Clone)]
struct AdminAccess {
    session: Arc<AdminSession>,
    users: Vec<Account>,
    groups: Vec<Account>,
}

fn string_model(v: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::from(Rc::new(VecModel::from(
        v.into_iter().map(SharedString::from).collect::<Vec<_>>(),
    )))
}

/// Make sure the current name is selectable even if it is not in passwd/group.
fn with_current(mut list: Vec<String>, current: &str) -> Vec<String> {
    if !current.is_empty() && !list.iter().any(|n| n == current) {
        list.insert(0, current.to_string());
    }
    list
}

fn open_fallback(
    app: &AppHandle,
    paths: Vec<PathBuf>,
    session: Option<Arc<AdminSession>>,
    remote: Option<Arc<Session>>,
) {
    if let Err(e) = build_dialog(app, paths, session, remote) {
        app.set_status(format!("Cannot show properties: {e}"));
    }
}

/// What the single-item dialog starts from.
struct Facts {
    info: turtlegit_core::props::PathInfo,
    mode: u32,
    user: String,
    group: String,
    users: Vec<String>,
    groups: Vec<String>,
    admin: Option<AdminAccess>,
    remote: Option<RemoteAccess>,
}

fn remote_facts(path: &Path, s: &Arc<Session>) -> Result<Facts, String> {
    let f = turtlegit_core::sftp::props::facts(&s.client, path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let (users, groups) = turtlegit_core::sftp::props::accounts(&s.client);
    let names = |l: &[Account]| l.iter().map(|a| a.name.clone()).collect::<Vec<_>>();
    Ok(Facts {
        info: f.info,
        mode: f.mode,
        user: account_name(&users, f.uid),
        group: account_name(&groups, f.gid),
        users: names(&users),
        groups: names(&groups),
        admin: None,
        remote: Some(RemoteAccess {
            session: Arc::clone(s),
            users,
            groups,
        }),
    })
}

fn facts_of(
    path: &Path,
    session: &Option<Arc<AdminSession>>,
    remote: &Option<Arc<Session>>,
) -> Result<Facts, String> {
    if let Some(r) = remote {
        return remote_facts(path, r);
    }
    let Some(s) = session else {
        let info = path_info(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let own = ownership(path).map_err(|e| e.to_string())?;
        let user = own.user.clone().unwrap_or_else(|| own.uid.to_string());
        let group = own.group.clone().unwrap_or_else(|| own.gid.to_string());
        let (users, groups) = known_users_and_groups();
        return Ok(Facts {
            info,
            mode: own.mode,
            user,
            group,
            users,
            groups,
            admin: None,
            remote: None,
        });
    };
    let e = s
        .stat(path)
        .map_err(|e| format!("{}: {}", path.display(), describe_admin_error(&e)))?;
    let (users, groups) = s.accounts().map_err(|e| describe_admin_error(&e))?;
    let name = path.file_name().unwrap_or(path.as_os_str());
    let info = path_info_via(path.parent().unwrap_or(Path::new("/")), name, &e);
    let names = |l: &[Account]| l.iter().map(|a| a.name.clone()).collect::<Vec<_>>();
    Ok(Facts {
        info,
        mode: e.mode,
        user: account_name(&users, e.uid),
        group: account_name(&groups, e.gid),
        users: names(&users),
        groups: names(&groups),
        admin: Some(AdminAccess {
            session: Arc::clone(s),
            users,
            groups,
        }),
        remote: None,
    })
}

fn build_dialog(
    app: &AppHandle,
    paths: Vec<PathBuf>,
    session: Option<Arc<AdminSession>>,
    remote: Option<Arc<Session>>,
) -> Result<(), String> {
    let dlg = crate::theme::themed(PropertiesDialog::new()).map_err(|e| e.to_string())?;
    let size_task: Rc<RefCell<Option<TaskHandle>>> = Rc::default();

    if paths.len() == 1 {
        let path = &paths[0];
        let Facts {
            info,
            mode,
            user,
            group,
            users,
            groups,
            admin,
            remote: remote_access,
        } = facts_of(path, &session, &remote)?;
        dlg.set_name(info.name.clone().into());
        dlg.set_full_path(info.full_path.clone().into());
        dlg.set_kind(info.kind.into());
        dlg.set_link_target(info.link_target.clone().unwrap_or_default().into());
        dlg.set_is_dir(info.is_dir);
        dlg.set_size_text(size_text(info.size, None).into());
        dlg.set_modified(
            info.modified
                .map(format_time_utc)
                .unwrap_or_default()
                .into(),
        );
        dlg.set_created(info.created.map(format_time_utc).unwrap_or_default().into());

        dlg.set_users(string_model(with_current(users, &user)));
        dlg.set_groups(string_model(with_current(groups, &group)));
        dlg.set_user(user.clone().into());
        dlg.set_group(group.clone().into());

        let bits = Rc::new(VecModel::from(mode_to_bits(mode).to_vec()));
        dlg.set_bits(ModelRc::from(Rc::clone(&bits)));
        dlg.set_octal(mode_to_octal(mode).into());
        dlg.set_mode_text(mode_string(mode).into());

        let state = Rc::new(RefCell::new(PermState {
            path: path.clone(),
            is_dir: info.is_dir,
            orig_mode: mode,
            mode,
            orig_user: user,
            orig_group: group,
            pending: None,
            is_symlink: info.is_symlink,
            admin: admin.clone(),
            remote: remote_access,
        }));
        wire_permissions(app, &dlg, &state, &bits);
        if info.is_dir && !info.is_symlink {
            start_size_walk(
                app,
                &dlg,
                &size_task,
                vec![path.clone()],
                0,
                session.clone(),
                remote.clone(),
            );
        }
    } else {
        let rep_ep = remote
            .as_ref()
            .map(|r| Ep::Remote(Arc::new(r.client.clone())));
        let (files, dirs) = match &session {
            _ if rep_ep.is_some() => {
                let ep = rep_ep.as_ref().unwrap();
                let d = paths
                    .iter()
                    .filter(|p| matches!(ep.lstat(p), Ok(Some(m)) if m.is_dir && !m.is_symlink))
                    .count();
                (paths.len() - d, d)
            }
            Some(s) => {
                let d = paths
                    .iter()
                    .filter(|p| {
                        s.stat(p)
                            .is_ok_and(|e| turtlegit_core::adminmode::is_dir_entry(&e))
                    })
                    .count();
                (paths.len() - d, d)
            }
            None => summarize(&paths),
        };
        dlg.set_multi(true);
        dlg.set_name(format!("{} items", paths.len()).into());
        dlg.set_kind(format!("{files} files, {dirs} folders (selection)").into());
        dlg.set_full_path(
            paths[0]
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
                .into(),
        );
        let loose: u64 = match &session {
            _ if rep_ep.is_some() => {
                let ep = rep_ep.as_ref().unwrap();
                paths
                    .iter()
                    .filter_map(|p| ep.lstat(p).ok().flatten())
                    .filter(|m| !m.is_dir)
                    .map(|m| m.size)
                    .sum()
            }
            Some(s) => paths
                .iter()
                .filter_map(|p| s.stat(p).ok())
                .filter(|e| !turtlegit_core::adminmode::is_dir_entry(e))
                .map(|e| e.size)
                .sum(),
            None => paths
                .iter()
                .filter_map(|p| std::fs::symlink_metadata(p).ok())
                .filter(|m| !m.is_dir())
                .map(|m| m.len())
                .sum(),
        };
        dlg.set_size_text(size_text(loose, None).into());
        let dir_paths: Vec<PathBuf> = paths
            .iter()
            .filter(|p| match &session {
                _ if rep_ep.is_some() => {
                    matches!(rep_ep.as_ref().unwrap().lstat(p), Ok(Some(m)) if m.is_dir && !m.is_symlink)
                }
                Some(s) => s
                    .stat(p)
                    .is_ok_and(|e| turtlegit_core::adminmode::is_dir_entry(&e)),
                None => std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()),
            })
            .cloned()
            .collect();
        if !dir_paths.is_empty() {
            start_size_walk(
                app,
                &dlg,
                &size_task,
                dir_paths,
                loose,
                session.clone(),
                remote.clone(),
            );
        }
    }

    dlg.on_dismiss({
        let (weak, task) = (dlg.as_weak(), Rc::clone(&size_task));
        move || {
            if let Some(t) = task.borrow_mut().take() {
                t.cancel();
            }
            if let Some(d) = weak.upgrade() {
                let _ = d.hide();
            }
        }
    });
    dlg.window().on_close_requested({
        let task = Rc::clone(&size_task);
        move || {
            if let Some(t) = task.borrow_mut().take() {
                t.cancel();
            }
            slint::CloseRequestResponse::HideWindow
        }
    });
    dlg.show().map_err(|e| e.to_string())
}

/// Measure `dirs` in a background task, updating the size line progressively.
fn start_size_walk(
    app: &AppHandle,
    dlg: &PropertiesDialog,
    slot: &Rc<RefCell<Option<TaskHandle>>>,
    dirs: Vec<PathBuf>,
    base_bytes: u64,
    session: Option<Arc<AdminSession>>,
    remote: Option<Arc<Session>>,
) {
    dlg.set_size_busy(true);
    let (w_progress, w_done) = (dlg.as_weak(), dlg.as_weak());
    let handle = app.runner.spawn_with_progress(
        "properties-size",
        move |ctx| {
            let mut total = DirTotals {
                bytes: base_bytes,
                ..Default::default()
            };
            for d in &dirs {
                let before = total;
                let t = match &session {
                    _ if remote.is_some() => {
                        let ep = Ep::Remote(Arc::new(remote.as_ref().unwrap().client.clone()));
                        let (files, dirs, bytes) = ep.totals(d, &|| ctx.is_cancelled());
                        DirTotals { bytes, files, dirs }
                    }
                    // the helper walks as root and answers once (no running totals)
                    Some(s) => s.dir_size(d, &|| ctx.is_cancelled()).unwrap_or_default(),
                    None => dir_size(d, &|| ctx.is_cancelled(), &mut |p| {
                        ctx.report(Progress {
                            done: before.bytes + p.bytes,
                            total: Some(before.files + p.files),
                            message: (before.dirs + p.dirs).to_string(),
                        });
                    }),
                };
                total.bytes += t.bytes;
                total.files += t.files;
                total.dirs += t.dirs;
            }
            total
        },
        move |p: Progress| {
            let text = size_text(
                p.done,
                Some(DirTotals {
                    bytes: p.done,
                    files: p.total.unwrap_or(0),
                    dirs: p.message.parse().unwrap_or(0),
                }),
            );
            let _ = w_progress.upgrade_in_event_loop(move |d| d.set_size_text(text.into()));
        },
        move |outcome| {
            if let TaskOutcome::Done(t) = outcome {
                let text = size_text(t.bytes, Some(t));
                let _ = w_done.upgrade_in_event_loop(move |d| {
                    d.set_size_text(text.into());
                    d.set_size_busy(false);
                });
            }
        },
    );
    *slot.borrow_mut() = Some(handle);
}

fn wire_permissions(
    app: &AppHandle,
    dlg: &PropertiesDialog,
    state: &Rc<RefCell<PermState>>,
    bits: &Rc<VecModel<bool>>,
) {
    dlg.on_bit_toggled({
        let (weak, state, bits) = (dlg.as_weak(), Rc::clone(state), Rc::clone(bits));
        move |i, on| {
            let mode = {
                let mut s = state.borrow_mut();
                s.mode = set_bit(s.mode, i as usize, on);
                s.mode
            };
            if (i as usize) < BIT_COUNT {
                bits.set_row_data(i as usize, on);
            }
            if let Some(d) = weak.upgrade() {
                d.set_octal(mode_to_octal(mode).into());
                d.set_octal_valid(true);
                d.set_mode_text(mode_string(mode).into());
                d.set_success("".into());
            }
        }
    });
    dlg.on_octal_edited({
        let (weak, state, bits) = (dlg.as_weak(), Rc::clone(state), Rc::clone(bits));
        move |text| {
            let Some(d) = weak.upgrade() else { return };
            d.set_success("".into());
            match parse_octal(&text) {
                Some(mode) => {
                    state.borrow_mut().mode = mode;
                    for (i, on) in mode_to_bits(mode).into_iter().enumerate() {
                        bits.set_row_data(i, on);
                    }
                    d.set_mode_text(mode_string(mode).into());
                    d.set_octal_valid(true);
                }
                None => d.set_octal_valid(false),
            }
        }
    });
    dlg.on_apply({
        let (weak, state, app) = (dlg.as_weak(), Rc::clone(state), app.clone());
        move || {
            let Some(d) = weak.upgrade() else { return };
            let (path, plan, recursive, admin, remote) = {
                let s = state.borrow();
                let recursive = s.is_dir && d.get_recursive();
                let plan = plan_apply(
                    s.orig_mode,
                    s.mode,
                    &s.orig_user,
                    &d.get_user(),
                    &s.orig_group,
                    &d.get_group(),
                    recursive,
                );
                (
                    s.path.clone(),
                    plan,
                    recursive,
                    s.admin.clone(),
                    s.remote.clone(),
                )
            };
            d.set_error("".into());
            // `set_mode` skips symlinks on purpose (chmod would change the target), so
            // do not claim success for a mode change that cannot happen.
            let is_link = match &admin {
                _ if remote.is_some() => state.borrow().is_symlink,
                Some(_) => state.borrow().is_symlink,
                None => std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()),
            };
            if plan.mode.is_some() && is_link {
                d.set_success("".into());
                d.set_error(
                    "Permissions of a symbolic link cannot be changed (they belong to its target)."
                        .into(),
                );
                return;
            }
            if plan.is_empty() {
                if d.get_close_after_apply() {
                    d.invoke_dismiss(); // OK with nothing changed just closes
                } else {
                    d.set_success("Nothing to change.".into());
                }
                return;
            }
            d.set_success("".into());
            d.set_busy(true);
            let weak = d.as_weak();
            let (plan2, path2) = (plan.clone(), path.clone());
            app.runner.spawn(
                "properties-apply",
                move |_| match &admin {
                    _ if remote.is_some() => {
                        let r = remote.as_ref().unwrap();
                        turtlegit_core::sftp::props::apply_plan(
                            &r.session.client,
                            &path2,
                            &plan2,
                            recursive,
                            &r.users,
                            &r.groups,
                        )
                    }
                    Some(a) => {
                        apply_plan_via(&a.session, &path2, &plan2, recursive, &a.users, &a.groups)
                    }
                    None => run_plan(&path2, &plan2, recursive),
                },
                move |outcome| {
                    let res = match outcome {
                        TaskOutcome::Done(r) => r,
                        TaskOutcome::Cancelled => return,
                        TaskOutcome::Panicked(m) => Err(m),
                    };
                    let _ = weak.upgrade_in_event_loop(move |d| match res {
                        Ok(()) => d.invoke_applied(true, "".into()),
                        Err(e) => d.invoke_applied(false, e.into()),
                    });
                },
            );
            state.borrow_mut().pending = Some(plan);
        }
    });
    dlg.on_applied({
        let (weak, state, app) = (dlg.as_weak(), Rc::clone(state), app.clone());
        move |ok, msg| {
            let Some(d) = weak.upgrade() else { return };
            d.set_busy(false);
            if !ok {
                state.borrow_mut().pending = None;
                d.set_error(msg);
                return;
            }
            let mut s = state.borrow_mut();
            if let Some(plan) = s.pending.take() {
                s.orig_mode = plan.mode.unwrap_or(s.orig_mode);
                s.orig_user = plan.user.unwrap_or_else(|| s.orig_user.clone());
                s.orig_group = plan.group.unwrap_or_else(|| s.orig_group.clone());
            }
            drop(s);
            app.set_status(format!("Properties applied: {}", d.get_name()));
            app.refresh_panes();
            if d.get_close_after_apply() {
                d.invoke_dismiss(); // OK: apply and close in one go
            } else {
                d.set_success("Applied.".into());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use turtlegit_core::props::{bits_to_mode, format_size};

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tg-props-ui-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn summary_counts_files_and_folders() {
        let d = tmp("sum");
        std::fs::create_dir(d.join("sub")).unwrap();
        std::fs::write(d.join("f"), "x").unwrap();
        let (f, dirs) = summarize(&[d.join("sub"), d.join("f"), d.join("missing")]);
        assert_eq!((f, dirs), (2, 1)); // a missing item counts as a file
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn size_lines() {
        assert_eq!(size_text(10, None), "10 bytes");
        let t = DirTotals {
            bytes: 2048,
            files: 3,
            dirs: 1,
        };
        assert_eq!(
            size_text(2048, Some(t)),
            "2.0 KiB (2,048 bytes), 3 files, 1 folders"
        );
    }

    #[test]
    fn run_plan_changes_mode_recursively() {
        let d = tmp("plan");
        std::fs::create_dir(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/f"), "x").unwrap();
        let plan = ApplyPlan {
            mode: Some(0o750),
            ..Default::default()
        };
        run_plan(&d, &plan, true).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&d), 0o750);
        assert_eq!(mode(&d.join("sub/f")), 0o750);
        run_plan(
            &d,
            &ApplyPlan {
                mode: Some(0o700),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(mode(&d), 0o700);
        assert_eq!(mode(&d.join("sub/f")), 0o750);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn run_plan_reports_errors() {
        let e = run_plan(
            Path::new("/nonexistent-tg/x"),
            &ApplyPlan {
                mode: Some(0o600),
                ..Default::default()
            },
            false,
        );
        assert!(e.unwrap_err().starts_with("Could not change permissions"));
        let e = run_plan(
            Path::new("/nonexistent-tg/x"),
            &ApplyPlan {
                user: Some("nobody-tg".into()),
                ..Default::default()
            },
            false,
        );
        assert!(e.unwrap_err().starts_with("Could not change owner/group"));
    }

    #[test]
    fn current_owner_is_always_listed() {
        let l = with_current(vec!["a".into(), "b".into()], "1234");
        assert_eq!(l[0], "1234");
        assert_eq!(with_current(vec!["a".into()], "a"), ["a"]);
    }

    #[test]
    fn mode_helpers_are_consistent() {
        let m = 0o640;
        assert_eq!(bits_to_mode(&mode_to_bits(m)), m);
        assert_eq!(format_size(0), "0 B");
    }
}
