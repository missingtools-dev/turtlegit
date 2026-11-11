//! Stash (step 2.13): "Stash changes..." (`git.stash`, Ctrl+Alt+H) and "Stash list..."
//! (`git.stash-list`, Ctrl+Alt+Shift+H).
//!
//! The push dialog offers message, untracked files, keep-index and (when opened on a selection)
//! only the selected paths. The list window shows message / branch / date and the files of the
//! selected stash with Apply, Pop, Drop (confirmed), Create branch and Show diff (the side-by-side
//! window of `git_diff_preview`). Stash entries are addressed as `stash@{n}`; before every
//! mutating action the entry's commit id is compared with what the window displays, so a list
//! that changed meanwhile (another tool, a second window) never hits the wrong stash.
//! Commands and parsers: `turtlegit_core::git::stash`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, UNIX_EPOCH};

use slint::{ComponentHandle, ModelRc, SharedString, Timer, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::checkout::{load_repo_refs, RepoRefs};
use turtlegit_core::git::diff::file_at_revision;
use turtlegit_core::git::progress::{GitStep, RunResult};
use turtlegit_core::git::stash::{self, PushSpec, StashEntry, StashFile};
use turtlegit_core::git::GitCommand;
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::TaskOutcome;

use super::git_common::{git_service, repo_for, report_err, report_run};
use super::git_diff_preview::{open_window, prepare};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::{GitStashDialog, GitStashListWindow, StashFileRow, StashRow};

pub const STASH: ActionId = ActionId("git.stash");
pub const STASH_LIST: ActionId = ActionId("git.stash-list");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let a = app.clone();
    let push = Action::new(STASH, "Stash changes...", move |ctx| open_push(&a, ctx)).with_shortcut(
        KeyBinding {
            key: Key::Char('h'),
            ctrl: true,
            alt: false,
            shift: true,
        },
    );
    let a = app.clone();
    let list = Action::new(STASH_LIST, "Stash list...", move |ctx| open_list(&a, ctx))
        .with_shortcut(KeyBinding {
            key: Key::Char('j'),
            ctrl: true,
            alt: false,
            shift: true,
        });
    for act in [push, list] {
        let id = act.id;
        if let Err(e) = actions.register(act) {
            tracing::warn!("cannot register {id}: {e}");
        }
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

/// Repo-relative pathspecs for the selection: only items inside the repository.
pub fn selection_paths(root: &Path, targets: &[PathBuf]) -> Vec<String> {
    targets
        .iter()
        .filter_map(|t| t.strip_prefix(root).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .collect()
}

// -------------------------------------------------------------- push dialog ---

struct PushState {
    root: PathBuf,
    paths: Vec<String>,
}

thread_local! {
    static PUSH: RefCell<Option<(GitStashDialog, Rc<PushState>)>> = const { RefCell::new(None) };
    static LIST: RefCell<Option<(GitStashListWindow, Rc<ListState>)>> = const { RefCell::new(None) };
}

fn close_push() {
    if let Some((d, _)) = PUSH.with(|o| o.borrow_mut().take()) {
        let _ = d.hide();
        Timer::single_shot(Duration::ZERO, move || drop(d));
    }
}

fn open_push(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    if PUSH.with(|o| o.borrow().is_some()) {
        return Err(ActionError::Failed(
            "The stash dialog is already open".into(),
        ));
    }
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc
        .root
        .clone()
        .ok_or_else(|| ActionError::Failed("A bare repository has no working tree".into()))?;
    let marked = !ctx.marked.is_empty();
    let paths = selection_paths(&root, &ctx.targets());
    let (app_done, root_job, root_done) = (app.clone(), root.clone(), root);
    app.runner.spawn(
        "git-stash-load",
        move |c| load_repo_refs(&git_service(), &root_job, Some(c)),
        move |outcome| match outcome {
            TaskOutcome::Done(Ok(refs)) => {
                let a = app_done.clone();
                let _ = app_done
                    .window
                    .upgrade_in_event_loop(move |_| show_push(&a, root_done, refs, paths, marked));
            }
            TaskOutcome::Done(Err(e)) => report_err(&app_done, "Stash", e),
            TaskOutcome::Panicked(m) => report_err(&app_done, "Stash", m),
            TaskOutcome::Cancelled => {}
        },
    );
    Ok(())
}

/// Label of the "only the selection" checkbox.
pub fn only_label(paths: &[String]) -> String {
    match paths {
        [] => String::new(),
        [one] => format!("Only '{one}'"),
        many => format!("Only the {} selected paths", many.len()),
    }
}

fn show_push(app: &AppHandle, root: PathBuf, refs: RepoRefs, paths: Vec<String>, marked: bool) {
    if PUSH.with(|o| o.borrow().is_some()) {
        return;
    }
    let dlg = match crate::theme::themed(GitStashDialog::new()) {
        Ok(d) => d,
        Err(e) => {
            report_err(app, "Stash", e);
            return;
        }
    };
    let n = refs.changes.paths.len();
    let branch = refs
        .head
        .head
        .clone()
        .unwrap_or_else(|| "detached HEAD".into());
    if n == 0 {
        dlg.set_info(format!("{branch}: no local changes to stash").into());
        dlg.set_can_run(false);
    } else {
        dlg.set_info(format!("{branch}: {n} changed file(s)").into());
    }
    dlg.set_only_label(only_label(&paths).into());
    dlg.set_only_selected(marked && !paths.is_empty());
    let state = Rc::new(PushState { root, paths });
    dlg.on_cancelled(close_push);
    dlg.window().on_close_requested(|| {
        close_push();
        slint::CloseRequestResponse::HideWindow
    });
    dlg.on_accepted({
        let app = app.clone();
        move || {
            let Some((d, st)) = PUSH.with(|o| {
                o.borrow()
                    .as_ref()
                    .map(|(d, s)| (d.clone_strong(), Rc::clone(s)))
            }) else {
                return;
            };
            let message = d.get_message().to_string();
            let paths: &[String] = if d.get_only_selected() {
                &st.paths
            } else {
                &[]
            };
            let cmd = stash::push_command(
                &st.root,
                &PushSpec {
                    message: &message,
                    include_untracked: d.get_include_untracked(),
                    keep_index: d.get_keep_index(),
                    paths,
                },
            );
            match cmd {
                Err(e) => d.set_error(e.into()),
                Ok(cmd) => {
                    close_push();
                    let app2 = app.clone();
                    GitProgressWindow::run(
                        &app,
                        "Stash changes",
                        vec![GitStep::new(cmd).label("Stash changes")],
                        move |r| {
                            if stash::nothing_to_stash(&r.log) {
                                app2.set_status("Stash: no local changes to save");
                            } else {
                                report_run(&app2, "Stash", &r);
                            }
                            app2.refresh_panes();
                            refresh_list_later(&app2);
                        },
                    );
                }
            }
        }
    });
    if let Err(e) = dlg.show() {
        report_err(app, "Stash", e);
        return;
    }
    PUSH.with(|o| *o.borrow_mut() = Some((dlg, state)));
}

// -------------------------------------------------------------- list window ---

struct ListState {
    root: PathBuf,
    entries: RefCell<Vec<StashEntry>>,
    files: RefCell<Vec<StashFile>>,
    stash_model: Rc<VecModel<StashRow>>,
    file_model: Rc<VecModel<StashFileRow>>,
    /// Bumped on every stash selection so late file lists of a previous selection are dropped.
    generation: std::cell::Cell<u64>,
}

fn list_current() -> Option<(GitStashListWindow, Rc<ListState>)> {
    LIST.with(|o| {
        o.borrow()
            .as_ref()
            .map(|(d, s)| (d.clone_strong(), Rc::clone(s)))
    })
}

fn close_list() {
    if let Some((d, _)) = LIST.with(|o| o.borrow_mut().take()) {
        let _ = d.hide();
        Timer::single_shot(Duration::ZERO, move || drop(d));
    }
}

/// Refresh the list window when it is open (after a stash push elsewhere).
fn refresh_list_later(app: &AppHandle) {
    let app = app.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if list_current().is_some() {
            reload(&app, None);
        }
    });
}

fn open_list(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    if let Some((w, _)) = list_current() {
        let _ = w.show();
        reload(app, None);
        return Ok(());
    }
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc.root.clone().unwrap_or_else(|| loc.git_dir.clone());
    let win = crate::theme::themed(GitStashListWindow::new())
        .map_err(|e| ActionError::Failed(e.to_string()))?;
    let st = Rc::new(ListState {
        root: root.clone(),
        entries: RefCell::new(Vec::new()),
        files: RefCell::new(Vec::new()),
        stash_model: Rc::new(VecModel::default()),
        file_model: Rc::new(VecModel::default()),
        generation: std::cell::Cell::new(0),
    });
    win.set_stashes(ModelRc::from(st.stash_model.clone()));
    win.set_files(ModelRc::from(st.file_model.clone()));
    win.set_heading(
        format!(
            "Stashes of {}",
            root.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        )
        .into(),
    );
    wire_list(app, &win);
    win.show().map_err(|e| ActionError::Failed(e.to_string()))?;
    LIST.with(|o| *o.borrow_mut() = Some((win, st)));
    reload(app, None);
    Ok(())
}

fn wire_list(app: &AppHandle, win: &GitStashListWindow) {
    win.on_close_clicked(close_list);
    win.window().on_close_requested(|| {
        close_list();
        slint::CloseRequestResponse::HideWindow
    });
    win.on_select(select);
    win.on_select_file(|i| {
        if let Some((w, _)) = list_current() {
            w.set_file_selected(i);
        }
    });
    win.on_refresh({
        let app = app.clone();
        move || reload(&app, None)
    });
    win.on_apply({
        let app = app.clone();
        move || mutate(&app, Mutation::Apply)
    });
    win.on_pop({
        let app = app.clone();
        move || mutate(&app, Mutation::Pop)
    });
    win.on_drop_confirmed({
        let app = app.clone();
        move || mutate(&app, Mutation::Drop)
    });
    win.on_create_branch({
        let app = app.clone();
        move |name| mutate(&app, Mutation::Branch(name.trim().to_string()))
    });
    win.on_show_diff({
        let app = app.clone();
        move || show_diff(&app)
    });
}

fn selected_entry() -> Option<(GitStashListWindow, Rc<ListState>, StashEntry)> {
    let (w, st) = list_current()?;
    let i = usize::try_from(w.get_selected()).ok()?;
    let e = st.entries.borrow().get(i).cloned()?;
    Some((w, st, e))
}

/// Date text: local time, `YYYY-MM-DD HH:MM`.
pub fn date_text(unix: i64) -> String {
    let t = if unix >= 0 {
        UNIX_EPOCH + Duration::from_secs(unix as u64)
    } else {
        UNIX_EPOCH
    };
    crate::widgets::table::format_date(t, crate::pane::local_utc_offset_secs())
}

/// Reload the stash list on a worker; `keep` = the commit id to keep selected.
fn reload(app: &AppHandle, keep: Option<String>) {
    let Some((w, st)) = list_current() else {
        return;
    };
    w.set_busy(true);
    let root = st.root.clone();
    let weak = app.window.clone();
    app.runner.spawn(
        "git-stash-list",
        move |_| stash::load_list(&git_service(), &root).map_err(|e| e.to_string()),
        move |outcome| {
            let res = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(m) => Err(m),
                TaskOutcome::Cancelled => return,
            };
            let _ = weak.upgrade_in_event_loop(move |_| {
                let Some((w, st)) = list_current() else {
                    return;
                };
                w.set_busy(false);
                match res {
                    Err(e) => w.set_note(first_line(&e).into()),
                    Ok(list) => {
                        w.set_note("".into());
                        st.stash_model.set_vec(
                            list.iter()
                                .map(|e| StashRow {
                                    refname: e.refname.as_str().into(),
                                    branch: e.branch.as_str().into(),
                                    message: e.message.as_str().into(),
                                    date: date_text(e.time).into(),
                                })
                                .collect::<Vec<_>>(),
                        );
                        let pos = keep
                            .as_ref()
                            .and_then(|k| list.iter().position(|e| &e.sha == k))
                            .or(if list.is_empty() { None } else { Some(0) });
                        *st.entries.borrow_mut() = list;
                        match pos {
                            Some(i) => select(i as i32),
                            None => select(-1),
                        }
                    }
                }
            });
        },
    );
}

fn select(i: i32) {
    let Some((w, st)) = list_current() else {
        return;
    };
    w.set_selected(i);
    w.set_file_selected(-1);
    st.files.borrow_mut().clear();
    st.file_model.set_vec(Vec::<StashFileRow>::new());
    let gen = st.generation.get() + 1;
    st.generation.set(gen);
    let Some(entry) = usize::try_from(i)
        .ok()
        .and_then(|i| st.entries.borrow().get(i).cloned())
    else {
        return;
    };
    w.set_confirm_text(
        format!(
            "Drop {} ({})? The stashed changes cannot be restored afterwards.",
            entry.refname, entry.message
        )
        .into(),
    );
    let root = st.root.clone();
    let (tx_sha, weak) = (entry.sha.clone(), w.as_weak());
    // Worker thread: plain std thread, results come back through the event loop.
    std::thread::spawn(move || {
        let res = stash::load_files(&git_service(), &root, &tx_sha).map_err(|e| e.to_string());
        let _ = slint::invoke_from_event_loop(move || {
            let Some((w, st)) = list_current() else {
                return;
            };
            if weak.upgrade().is_none() || st.generation.get() != gen {
                return;
            }
            match res {
                Ok(files) => {
                    st.file_model.set_vec(
                        files
                            .iter()
                            .map(|f| StashFileRow {
                                status: SharedString::from(f.status.to_string()),
                                path: f.path.as_str().into(),
                            })
                            .collect::<Vec<_>>(),
                    );
                    *st.files.borrow_mut() = files;
                }
                Err(e) => w.set_note(first_line(&e).into()),
            }
        });
    });
}

#[derive(Debug, Clone)]
enum Mutation {
    Apply,
    Pop,
    Drop,
    Branch(String),
}

impl Mutation {
    fn title(&self) -> &'static str {
        match self {
            Mutation::Apply => "Apply stash",
            Mutation::Pop => "Pop stash",
            Mutation::Drop => "Drop stash",
            Mutation::Branch(_) => "Create branch from stash",
        }
    }
    fn command(&self, root: &Path, refname: &str) -> Result<GitCommand, String> {
        match self {
            Mutation::Apply => stash::apply_command(root, refname, false),
            Mutation::Pop => stash::pop_command(root, refname, false),
            Mutation::Drop => stash::drop_command(root, refname),
            Mutation::Branch(n) => stash::branch_command(root, n, refname),
        }
    }
}

/// Verify the entry is still where the window shows it, then run the command in the progress
/// window and reload.
fn mutate(app: &AppHandle, m: Mutation) {
    let Some((w, st, entry)) = selected_entry() else {
        return;
    };
    let cmd = match m.command(&st.root, &entry.refname) {
        Ok(c) => c,
        Err(e) => {
            w.set_note(e.into());
            return;
        }
    };
    w.set_branch_prompt(false);
    w.set_busy(true);
    let (root, sha, refname) = (st.root.clone(), entry.sha.clone(), entry.refname.clone());
    let (app2, weak) = (app.clone(), app.window.clone());
    app.runner.spawn(
        "git-stash-verify",
        move |_| -> Result<(), String> {
            let out = git_service()
                .run(
                    &GitCommand::new(["rev-parse", "--verify", "--quiet", &refname]).cwd(&root),
                    None,
                )
                .map_err(|e| e.to_string())?;
            if out.success() && out.stdout_str().trim() == sha {
                Ok(())
            } else {
                Err("The stash list changed meanwhile: refreshed, select the stash again.".into())
            }
        },
        move |outcome| {
            let res = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(p) => Err(p),
                TaskOutcome::Cancelled => return,
            };
            let _ = weak.upgrade_in_event_loop(move |_| {
                let Some((w, _)) = list_current() else { return };
                w.set_busy(false);
                match res {
                    Err(e) => {
                        w.set_note(e.into());
                        reload(&app2, None);
                    }
                    Ok(()) => {
                        let title = m.title();
                        let app3 = app2.clone();
                        GitProgressWindow::run(
                            &app2,
                            title,
                            vec![GitStep::new(cmd).label(title)],
                            move |r| finished(&app3, title, &r),
                        );
                    }
                }
            });
        },
    );
}

fn finished(app: &AppHandle, title: &str, r: &RunResult) {
    report_run(app, title, r);
    if !r.success() && r.log.contains("CONFLICT") {
        app.set_status(format!(
            "{title}: conflicts, resolve them in the working tree"
        ));
    }
    app.refresh_panes();
    let app = app.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if list_current().is_some() {
            reload(&app, None);
        }
    });
}

fn show_diff(app: &AppHandle) {
    let Some((w, st, entry)) = selected_entry() else {
        return;
    };
    let Some(file) = usize::try_from(w.get_file_selected())
        .ok()
        .and_then(|i| st.files.borrow().get(i).cloned())
    else {
        return;
    };
    let (old_rev, new_rev) = stash::diff_revs(&entry.sha, &file);
    let root = st.root.clone();
    let path = PathBuf::from(&file.path);
    let heading = format!("{} - {}", entry.refname, file.path);
    let labels = (
        old_rev
            .as_ref()
            .map(|_| format!("Base of {}: {}", entry.refname, file.path))
            .unwrap_or_else(|| "(not in base)".into()),
        new_rev
            .as_ref()
            .map(|_| format!("{}: {}", entry.refname, file.path))
            .unwrap_or_else(|| "(deleted)".into()),
    );
    let weak = app.window.clone();
    let app2 = app.clone();
    app.runner.spawn(
        "git-stash-diff",
        move |_| -> Result<_, String> {
            let svc = git_service();
            let load = |rev: &Option<String>| -> Result<Option<Vec<u8>>, String> {
                match rev {
                    None => Ok(None),
                    Some(r) => svc
                        .run(&file_at_revision(&root, r, &path), None)
                        .map(|o| o.success().then_some(o.stdout))
                        .map_err(|e| e.to_string()),
                }
            };
            Ok(prepare(load(&old_rev)?, load(&new_rev)?))
        },
        move |outcome| {
            let res = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(p) => Err(p),
                TaskOutcome::Cancelled => return,
            };
            let _ = weak.upgrade_in_event_loop(move |_| match res {
                Ok(p) => open_window(&heading, labels, p),
                Err(e) => app2.set_status(format!("Stash diff failed: {}", first_line(&e))),
            });
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_is_made_repo_relative() {
        let root = Path::new("/r");
        let t = vec![
            PathBuf::from("/r/a/b.txt"),
            PathBuf::from("/other/x"),
            PathBuf::from("/r"),
        ];
        assert_eq!(selection_paths(root, &t), vec!["a/b.txt".to_string()]);
    }

    #[test]
    fn checkbox_labels() {
        assert_eq!(only_label(&[]), "");
        assert_eq!(only_label(&["a".into()]), "Only 'a'");
        assert_eq!(
            only_label(&["a".into(), "b".into()]),
            "Only the 2 selected paths"
        );
    }

    #[test]
    fn dates_are_formatted() {
        let s = date_text(1_700_000_000);
        assert_eq!(s.len(), 16);
        assert!(s.starts_with("2023-11-1"));
    }
}
