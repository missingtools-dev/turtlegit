//! Commit dialog (step 2.6): action `git.commit`, Ctrl+K.
//!
//! The logic (staging plan, commit command, message helpers, `.gitignore` editing) lives in
//! `turtlegit_core::git::commit` with unit and integration tests; this file wires it to the
//! dialog (`ui/dialogs/git_commit.slint`):
//!
//! * the repository status is read on a worker, then the dialog opens on the UI thread;
//! * the changed-files checklist is a `FileListController`; opened on a selection, only the
//!   selected files start checked;
//! * `Commit` stages exactly the checked set (reset / rm --cached / add) and commits, all as
//!   steps of one `GitProgressWindow` run; the message goes through stdin (`-F -`);
//! * an unsent message is remembered per repository for the session (cancelled or failed
//!   commit) and cleared after success.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;

use slint::ComponentHandle;
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::external;
use turtlegit_core::git::commit::{
    self, build_plan, commit_command, commit_items, merge_in_progress, read_head_message,
    read_identity_missing, read_merge_msg, read_status, relativize, subject_hint, CommitOptions,
    HintLevel, PlanOptions,
};
use turtlegit_core::git::config::{self, ConfigScope};
use turtlegit_core::git::filelist::FileListState;
use turtlegit_core::git::parse_status::{ParsedStatus, StatusEntry};
use turtlegit_core::git::progress::{GitStep, RunResult};
use turtlegit_core::git::revert::{build_revert_plan, RevertOptions};
use turtlegit_core::git::GitService;
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::TaskOutcome;

use super::git_actions as ids;
use super::git_common::{repo_for, report_run};
use super::git_diff_preview::{show_file_diff_between, DiffSource};
use super::git_keepalive;
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::widgets::filelist::FileListController;
use crate::GitCommitDialog;

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ids::COMMIT, "Commit...", move |ctx| open(&app, ctx))
        .with_shortcut(KeyBinding::ctrl(Key::Char('k')));
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::COMMIT);
    }
}

/// Messages of commits that were cancelled or failed, per repository root.
static LAST_MESSAGE: Mutex<Option<HashMap<PathBuf, String>>> = Mutex::new(None);

fn remember_message(root: &Path, msg: &str) {
    let mut g = LAST_MESSAGE.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    if msg.trim().is_empty() {
        map.remove(root);
    } else {
        map.insert(root.to_path_buf(), msg.to_string());
    }
}

fn remembered_message(root: &Path) -> Option<String> {
    let g = LAST_MESSAGE.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().and_then(|m| m.get(root).cloned())
}

/// Everything read from the repository before the dialog opens.
struct Loaded {
    root: PathBuf,
    status: ParsedStatus,
    merging: bool,
    merge_msg: Option<String>,
    identity_missing: (bool, bool),
}

fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc
        .root
        .clone()
        .ok_or_else(|| ActionError::Failed("Cannot commit in a bare repository".into()))?;
    let preselect = relativize(&root, &ctx.targets());
    let git_dir = loc.git_dir.clone();
    let (a1, a2) = (app.clone(), app.clone());
    app.set_status("Commit: reading repository status...");
    app.runner.spawn(
        "commit-load",
        move |tc| -> Result<Loaded, String> {
            let svc = GitService::new();
            let status = read_status(&svc, &root, Some(tc))?;
            let merging = merge_in_progress(&git_dir);
            Ok(Loaded {
                merge_msg: merging.then(|| read_merge_msg(&git_dir)).flatten(),
                identity_missing: read_identity_missing(&svc, &root, Some(tc))
                    .unwrap_or((false, false)),
                root,
                status,
                merging,
            })
        },
        move |outcome| {
            let result = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Cancelled => return,
                TaskOutcome::Panicked(m) => Err(m),
            };
            let app3 = a2.clone();
            let _ = a1.window.upgrade_in_event_loop(move |_| match result {
                Ok(loaded) => {
                    app3.set_status("Ready");
                    show(&app3, loaded, preselect);
                }
                Err(e) => app3.set_status(format!("Commit failed: {e}")),
            });
        },
    );
    Ok(())
}

// ----------------------------------------------------------------- dialog ---

#[derive(Clone)]
enum Pending {
    Restore(PathBuf),
}

struct State {
    root: PathBuf,
    entries: Vec<StatusEntry>,
    has_head: bool,
    merging: bool,
    preselect: Vec<PathBuf>,
    identity_missing: bool,
    pending: Option<Pending>,
    /// Message text before "amend" replaced it, and the text amend put there.
    pre_amend: String,
    amend_prefill: Option<String>,
}

struct Ctx {
    id: u64,
    app: AppHandle,
    dlg: slint::Weak<GitCommitDialog>,
    files: FileListController,
    st: RefCell<State>,
    keep_id: RefCell<Option<u64>>,
}

thread_local! {
    static OPEN: RefCell<HashMap<u64, Rc<Ctx>>> = RefCell::new(HashMap::new());
}

fn with_ctx(id: u64, f: impl FnOnce(&Rc<Ctx>)) {
    if let Some(c) = OPEN.with(|o| o.borrow().get(&id).cloned()) {
        f(&c);
    }
}

/// Run `f` on the UI thread with the dialog context `id` (if it is still open).
fn on_ui(id: u64, f: impl FnOnce(&Rc<Ctx>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_ctx(id, f));
}

fn branch_text(status: &ParsedStatus) -> String {
    let name = status
        .branch
        .display_name()
        .unwrap_or_else(|| "(unborn)".into());
    if status.branch.detached {
        format!("{name} (detached HEAD)")
    } else {
        name
    }
}

fn set_subject_hint(d: &GitCommitDialog) {
    let (n, level) = subject_hint(&d.get_message());
    d.set_subject_hint(format!("Subject: {n} characters (recommended 50, limit 72)").into());
    d.set_hint_level(match level {
        HintLevel::Ok => 0,
        HintLevel::Long => 1,
        HintLevel::TooLong => 2,
    });
}

fn show(app: &AppHandle, l: Loaded, preselect: Vec<PathBuf>) {
    let dlg = match crate::theme::themed(GitCommitDialog::new()) {
        Ok(d) => d,
        Err(e) => {
            app.set_status(format!("Cannot open commit dialog: {e}"));
            return;
        }
    };
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let files = FileListController::new();

    dlg.set_repo_text(l.root.display().to_string().into());
    dlg.set_branch_text(branch_text(&l.status).into());
    dlg.set_files(files.rows());
    let message = match (&l.merge_msg, remembered_message(&l.root)) {
        (_, Some(m)) => m,
        (Some(m), None) => m.clone(),
        (None, None) => String::new(),
    };
    dlg.set_message(message.into());
    set_subject_hint(&dlg);
    if l.merging {
        dlg.set_merge_note(
            "A merge is in progress: all tracked changes are committed as the merge commit.".into(),
        );
    }
    let ident = l.identity_missing.0 || l.identity_missing.1;
    dlg.set_identity_missing(ident);

    let sync = {
        let (files, w) = (files.clone(), dlg.as_weak());
        move || {
            if let Some(d) = w.upgrade() {
                d.set_file_counts(files.counts_text().into());
                d.set_file_cursor(files.cursor());
            }
        }
    };
    files.on_change(sync.clone());

    let ctx = Rc::new(Ctx {
        id,
        app: app.clone(),
        dlg: dlg.as_weak(),
        files,
        st: RefCell::new(State {
            root: l.root,
            entries: Vec::new(),
            has_head: false,
            merging: l.merging,
            preselect,
            identity_missing: ident,
            pending: None,
            pre_amend: String::new(),
            amend_prefill: None,
        }),
        keep_id: RefCell::new(None),
    });
    apply_status(&ctx, l.status, true);
    sync();
    wire(&ctx, &dlg);
    OPEN.with(|o| o.borrow_mut().insert(id, Rc::clone(&ctx)));
    *ctx.keep_id.borrow_mut() = Some(git_keepalive::keep(dlg.clone_strong()));
    if let Err(e) = dlg.show() {
        app.set_status(format!("Cannot show commit dialog: {e}"));
    }
}

/// Replace the file list from a fresh status, keeping the user's checks.
fn apply_status(c: &Rc<Ctx>, status: ParsedStatus, first: bool) {
    let show_unversioned = c.dlg.upgrade().is_none_or(|d| d.get_show_unversioned());
    let previous: HashMap<PathBuf, bool> = c.files.with_state(|s| {
        s.all_items()
            .iter()
            .map(|i| (i.path.clone(), i.checked))
            .collect()
    });
    let mut st = c.st.borrow_mut();
    st.has_head = status.branch.oid.is_some();
    st.entries = status.entries;
    let preselect = if first { st.preselect.clone() } else { vec![] };
    let items = commit_items(
        &st.entries,
        show_unversioned,
        &preselect,
        (!first).then_some(&previous),
    );
    drop(st);
    c.files.set_state(FileListState::from_items(items));
}

/// Re-read the status on a worker and update the list.
fn reload(c: &Rc<Ctx>) {
    let (id, root) = (c.id, c.st.borrow().root.clone());
    c.app.runner.spawn(
        "commit-reload",
        move |tc| read_status(&GitService::new(), &root, Some(tc)),
        move |outcome| {
            if let TaskOutcome::Done(Ok(status)) = outcome {
                on_ui(id, move |c| apply_status(c, status, false));
            }
        },
    );
}

fn close(c: &Rc<Ctx>) {
    if let Some(d) = c.dlg.upgrade() {
        let _ = d.hide();
    }
    if let Some(k) = c.keep_id.borrow_mut().take() {
        git_keepalive::release(k);
    }
    let id = c.id;
    let _ = slint::invoke_from_event_loop(move || {
        let removed = OPEN.with(|o| o.borrow_mut().remove(&id));
        drop(removed);
    });
}

fn show_error(c: &Rc<Ctx>, msg: impl Into<String>) {
    if let Some(d) = c.dlg.upgrade() {
        d.set_error(msg.into().into());
    }
}

fn wire(c: &Rc<Ctx>, dlg: &GitCommitDialog) {
    let files = c.files.clone();
    dlg.on_file_toggled({
        let f = files.clone();
        move |r| f.toggled(r)
    });
    dlg.on_file_preset({
        let f = files.clone();
        move |p| f.preset(p)
    });
    dlg.on_file_filter({
        let f = files.clone();
        move |t| f.filter_edited(&t)
    });
    dlg.on_file_click({
        let f = files.clone();
        move |r| f.row_clicked(r)
    });
    dlg.on_file_move({
        let f = files;
        move |d| f.move_cursor(d)
    });
    dlg.on_file_open({
        let c = Rc::clone(c);
        move |row| file_action(&c, row, FileAction::Diff)
    });
    dlg.on_file_menu({
        let c = Rc::clone(c);
        move |row, action| {
            let a = match action {
                0 => FileAction::Diff,
                1 => FileAction::Restore,
                2 => FileAction::Ignore,
                3 => FileAction::Open,
                _ => FileAction::Log,
            };
            file_action(&c, row, a);
        }
    });
    dlg.on_message_edited({
        let w = dlg.as_weak();
        move |_| {
            if let Some(d) = w.upgrade() {
                set_subject_hint(&d);
                d.set_error("".into());
            }
        }
    });
    dlg.on_unversioned_toggled({
        let c = Rc::clone(c);
        move |_| reload(&c)
    });
    dlg.on_amend_toggled({
        let c = Rc::clone(c);
        move |on| amend_toggled(&c, on)
    });
    dlg.on_save_identity({
        let c = Rc::clone(c);
        move || save_identity(&c)
    });
    dlg.on_commit({
        let c = Rc::clone(c);
        move || do_commit(&c)
    });
    dlg.on_cancel({
        let c = Rc::clone(c);
        move || cancel(&c)
    });
    dlg.window().on_close_requested({
        let c = Rc::clone(c);
        move || {
            remember_current(&c);
            close(&c);
            slint::CloseRequestResponse::HideWindow
        }
    });
    dlg.on_confirm_cancelled({
        let c = Rc::clone(c);
        move || {
            c.st.borrow_mut().pending = None;
            if let Some(d) = c.dlg.upgrade() {
                d.set_confirm_visible(false);
            }
        }
    });
    dlg.on_confirm_accepted({
        let c = Rc::clone(c);
        move || {
            if let Some(d) = c.dlg.upgrade() {
                d.set_confirm_visible(false);
            }
            let pending = c.st.borrow_mut().pending.take();
            if let Some(Pending::Restore(path)) = pending {
                restore_file(&c, path);
            }
        }
    });
}

fn remember_current(c: &Rc<Ctx>) {
    if let Some(d) = c.dlg.upgrade() {
        // while amending, the text is the old commit's message: not worth remembering
        let msg = if d.get_amend() {
            String::new()
        } else {
            d.get_message().to_string()
        };
        remember_message(&c.st.borrow().root, &msg);
    }
}

fn cancel(c: &Rc<Ctx>) {
    remember_current(c);
    close(c);
}

#[derive(Clone, Copy)]
enum FileAction {
    Diff,
    Restore,
    Ignore,
    Open,
    Log,
}

fn file_action(c: &Rc<Ctx>, row: i32, action: FileAction) {
    let Some(rel) = c.files.path_at(row) else {
        return;
    };
    let root = c.st.borrow().root.clone();
    match action {
        FileAction::Diff => {
            show_file_diff_between(&c.app, &root, &rel, DiffSource::Head, DiffSource::Worktree)
        }
        FileAction::Restore => {
            let tracked = c.st.borrow().entries.iter().any(|e| {
                e.path == rel && e.kind != turtlegit_core::git::parse_status::EntryKind::Untracked
            });
            let Some(d) = c.dlg.upgrade() else { return };
            if !tracked {
                d.set_error(
                    "Untracked files cannot be restored; use Revert... to delete them.".into(),
                );
                return;
            }
            c.st.borrow_mut().pending = Some(Pending::Restore(rel.clone()));
            d.set_confirm_title("Discard changes?".into());
            d.set_confirm_text(
                format!(
                    "All changes to \"{}\" (staged and unstaged) will be lost. This cannot be undone.",
                    rel.display()
                )
                .into(),
            );
            d.set_confirm_ok("Discard changes".into());
            d.set_confirm_visible(true);
        }
        FileAction::Ignore => match commit::append_gitignore(&root, &rel) {
            Ok(true) => {
                c.app
                    .set_status(format!("Added {} to .gitignore", rel.display()));
                reload(c);
            }
            Ok(false) => c.app.set_status("Already listed in .gitignore"),
            Err(e) => show_error(c, format!("Cannot write .gitignore: {e}")),
        },
        FileAction::Open => {
            if let Err(e) = external::open_default(&root.join(&rel)) {
                show_error(c, format!("Cannot open file: {e}"));
            }
        }
        FileAction::Log => c.app.set_status("Show log is not available from here yet"),
    }
}

fn restore_file(c: &Rc<Ctx>, rel: PathBuf) {
    let (id, root, entries, has_head) = {
        let st = c.st.borrow();
        (c.id, st.root.clone(), st.entries.clone(), st.has_head)
    };
    let plan = build_revert_plan(
        &entries,
        std::slice::from_ref(&rel),
        &RevertOptions {
            has_head,
            delete_untracked: false,
        },
    );
    let cmds = plan.commands(&root);
    let app = c.app.clone();
    c.app.runner.spawn(
        "commit-restore",
        move |tc| -> Result<(), String> {
            let svc = GitService::new();
            for cmd in &cmds {
                svc.run_checked(cmd, Some(tc)).map_err(|e| e.to_string())?;
            }
            Ok(())
        },
        move |outcome| {
            let app2 = app.clone();
            match outcome {
                TaskOutcome::Done(Ok(())) => {
                    app.set_status(format!("Restored {}", rel.display()));
                    app.refresh_panes();
                    on_ui(id, reload);
                }
                TaskOutcome::Done(Err(e)) => on_ui(id, move |c| {
                    show_error(c, format!("Restore failed: {e}"));
                    app2.refresh_panes();
                }),
                _ => {}
            }
        },
    );
}

fn amend_toggled(c: &Rc<Ctx>, on: bool) {
    let Some(d) = c.dlg.upgrade() else { return };
    d.set_error("".into());
    if on {
        c.st.borrow_mut().pre_amend = d.get_message().to_string();
        let (id, root) = (c.id, c.st.borrow().root.clone());
        c.app.runner.spawn(
            "commit-head-message",
            move |tc| read_head_message(&GitService::new(), &root, Some(tc)),
            move |outcome| match outcome {
                TaskOutcome::Done(Ok(msg)) => on_ui(id, move |c| {
                    let Some(d) = c.dlg.upgrade() else { return };
                    let mut st = c.st.borrow_mut();
                    // replace only if the user did not start typing something meanwhile
                    if d.get_amend() && d.get_message().as_str() == st.pre_amend {
                        st.amend_prefill = Some(msg.clone());
                        d.set_message(msg.into());
                        set_subject_hint(&d);
                    }
                }),
                TaskOutcome::Done(Err(e)) => on_ui(id, move |c| {
                    show_error(c, format!("Cannot read the previous commit message: {e}"));
                }),
                _ => {}
            },
        );
    } else {
        let mut st = c.st.borrow_mut();
        if st.amend_prefill.take().as_deref() == Some(d.get_message().as_str()) {
            d.set_message(st.pre_amend.clone().into());
            set_subject_hint(&d);
        }
    }
}

fn save_identity(c: &Rc<Ctx>) {
    let Some(d) = c.dlg.upgrade() else { return };
    let (name, email) = (
        d.get_id_name().trim().to_string(),
        d.get_id_email().trim().to_string(),
    );
    if name.is_empty() || email.is_empty() || !email.contains('@') {
        d.set_error("Enter your name and a valid email address.".into());
        return;
    }
    let (id, root) = (c.id, c.st.borrow().root.clone());
    c.app.runner.spawn(
        "commit-identity",
        move |tc| -> Result<(), String> {
            let svc = GitService::new();
            for (k, v) in [("user.name", &name), ("user.email", &email)] {
                svc.run_checked(&config::set(&root, ConfigScope::Global, k, v), Some(tc))
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        },
        move |outcome| match outcome {
            TaskOutcome::Done(Ok(())) => on_ui(id, |c| {
                c.st.borrow_mut().identity_missing = false;
                if let Some(d) = c.dlg.upgrade() {
                    d.set_identity_missing(false);
                    d.set_error("".into());
                }
                c.app.set_status("Saved user.name and user.email");
            }),
            TaskOutcome::Done(Err(e)) => {
                on_ui(id, move |c| show_error(c, format!("Cannot save: {e}")))
            }
            _ => {}
        },
    );
}

fn do_commit(c: &Rc<Ctx>) {
    let Some(d) = c.dlg.upgrade() else { return };
    let opts = CommitOptions {
        message: d.get_message().to_string(),
        amend: d.get_amend(),
        signoff: d.get_signoff(),
        author_name: if d.get_show_author() {
            d.get_author_name().to_string()
        } else {
            String::new()
        },
        author_email: if d.get_show_author() {
            d.get_author_email().to_string()
        } else {
            String::new()
        },
        author_date: if d.get_show_author() {
            d.get_author_date().to_string()
        } else {
            String::new()
        },
    };
    let st = c.st.borrow();
    if st.merging && opts.amend {
        d.set_error("A merge is in progress: it cannot be combined with amending.".into());
        return;
    }
    if st.identity_missing {
        d.set_error(
            "Git needs your name and email first: fill in the fields above and press Save.".into(),
        );
        return;
    }
    let commit_cmd = match commit_command(&st.root, &opts) {
        Ok(cmd) => cmd,
        Err(e) => {
            d.set_error(e.to_string().into());
            return;
        }
    };
    let plan = match build_plan(
        &st.entries,
        &c.files.checked_paths(),
        &PlanOptions {
            has_head: st.has_head,
            merging: st.merging,
            amend: opts.amend,
        },
    ) {
        Ok(p) => p,
        Err(e) => {
            d.set_error(e.to_string().into());
            return;
        }
    };
    let root = st.root.clone();
    drop(st);

    let mut steps: Vec<GitStep> = Vec::new();
    let labels = [
        "Unstage unchecked files",
        "Stage deleted files",
        "Stage files",
    ];
    let cmds = plan.commands(&root);
    // commands() emits reset, rm, add in that order, skipping empty ones
    let mut which = Vec::new();
    if !plan.reset.is_empty() {
        which.push(0);
    }
    if !plan.rm_cached.is_empty() {
        which.push(1);
    }
    if !plan.add.is_empty() {
        which.push(2);
    }
    for (cmd, w) in cmds.into_iter().zip(which) {
        steps.push(GitStep::new(cmd).label(labels[w]));
    }
    steps.push(GitStep::new(commit_cmd).label(if opts.amend { "Amend commit" } else { "Commit" }));

    remember_message(&root, if opts.amend { "" } else { &opts.message });
    close(c);
    let app = c.app.clone();
    GitProgressWindow::run(&c.app, "Commit", steps, move |result: RunResult| {
        if result.success() {
            remember_message(&root, "");
        }
        report_run(&app, "Commit", &result);
        app.refresh_panes();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsent_message_is_remembered_per_repository() {
        let (a, b) = (Path::new("/tmp/repo-a"), Path::new("/tmp/repo-b"));
        remember_message(a, "work in progress");
        assert_eq!(remembered_message(a).as_deref(), Some("work in progress"));
        assert_eq!(remembered_message(b), None);
        remember_message(a, "  \n");
        assert_eq!(remembered_message(a), None);
    }
}
