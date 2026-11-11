//! Conflict list (`git.conflicts`, Ctrl+Alt+K), abort / continue / skip of the operation in
//! progress (`git.abort`, `git.continue`, `git.skip`) and the special conflicts (steps 3.3 - 3.5).
//!
//! The window lists the conflicted files with kind badges, an "operation in progress" banner
//! (MERGING / REBASING 2/5 / CHERRY-PICKING / REVERTING, ours and theirs, the rebase swap note)
//! and per-file buttons: merge editor, take ours / theirs (confirmed), the kind specific choices
//! (keep / accept deletion, rename names), external merge tool (`git mergetool --no-prompt`),
//! show diff, open in editor, mark resolved (warns about leftover markers). Bulk buttons act on
//! the ticked rows or on everything. It re-lists after each action and polls the index while
//! open ("Resolved: 3 of 7"); when nothing is left the continue prompt appears.
//!
//! All logic (commands, texts, which buttons) lives in `turtlegit_core::git::operations`; this
//! file only wires it to the window. Abort / continue / skip run through the progress window with
//! `GIT_EDITOR=true`; a continue that stops again (next rebase step) reopens the list.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::conflict::{self, ConflictRepo, DeleteChoice, Side};
use turtlegit_core::git::mergetool_hint::{mergetool_config_command, trust_exit_code_hint};
use turtlegit_core::git::operations::{
    self as ops, Choice, ConflictItem, FileAction, OpAction, OpOutcome, Readiness, Snapshot,
    Special,
};
use turtlegit_core::git::progress::GitStep;
use turtlegit_core::git::repo::{self, Operation};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::TaskOutcome;

use super::git_common::{git_service, repo_for, report_err};
use super::git_diff_preview::{show_file_diff_between, DiffSource};
use super::git_merge::error_lines;
use super::git_net::{show_result, ResultView};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::{ConflictRow, GitConflictsWindow, GitOpConfirmDialog};

pub const CONFLICTS: ActionId = ActionId("git.conflicts");
pub const ABORT: ActionId = ActionId("git.abort");
pub const CONTINUE: ActionId = ActionId("git.continue");
pub const SKIP: ActionId = ActionId("git.skip");

/// Opens the 3-way merge editor for `(repo_root, repo-relative path)`.
pub type OpenEditor = fn(&AppHandle, &Path, &Path);

/// The hook the list dialog calls for "Open merge editor".
const OPEN_EDITOR: OpenEditor = super::git_merge_editor::open_merge_editor;

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let a = app.clone();
    let list = Action::new(CONFLICTS, "Resolve conflicts...", move |ctx| {
        open_list(&a, ctx)
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('k'),
        ctrl: true,
        alt: false,
        shift: true,
    });
    let a = app.clone();
    let abort = Action::new(ABORT, "Abort operation...", move |ctx| {
        confirm_and_run(&a, ctx, OpAction::Abort)
    })
    .enabled_when(operation_in_progress_fs);
    let a = app.clone();
    let cont = Action::new(CONTINUE, "Continue operation", move |ctx| {
        continue_action(&a, ctx)
    })
    .enabled_when(operation_in_progress_fs);
    let a = app.clone();
    let skip = Action::new(SKIP, "Skip current commit...", move |ctx| {
        confirm_and_run(&a, ctx, OpAction::Skip)
    })
    .enabled_when(operation_in_progress_fs);
    for act in [list, abort, cont, skip] {
        let id = act.id;
        if let Err(e) = actions.register(act) {
            tracing::warn!("cannot register {id}: {e}");
        }
    }
}

/// The in-progress operation of the pane's repository from the state files (no process).
pub fn operation_fs(ctx: &ActionContext) -> Option<Operation> {
    let root = repo::find_root_fs(&super::git_common::context_dir(ctx))?;
    let git_dir = ops::git_dir_fs(&root)?;
    repo::detect_operation(&git_dir).filter(|o| ops::is_handled(*o))
}

fn operation_in_progress_fs(ctx: &ActionContext) -> bool {
    operation_fs(ctx).is_some()
}

fn conflict_repo(root: &Path, git_dir: &Path) -> ConflictRepo {
    ConflictRepo::new(git_service(), root, git_dir)
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

// ------------------------------------------------------------------------------------
// git.abort / git.skip / git.continue (no window needed)
// ------------------------------------------------------------------------------------

/// Where the operation lives, resolved from an action context.
fn locate(ctx: &ActionContext) -> Result<(PathBuf, PathBuf, Operation), ActionError> {
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc
        .root
        .clone()
        .ok_or_else(|| ActionError::Failed("A bare repository has no working tree".into()))?;
    let op = repo::detect_operation(&loc.git_dir)
        .filter(|o| ops::is_handled(*o))
        .ok_or_else(|| {
            ActionError::Failed("No merge, rebase, cherry-pick or revert is in progress".into())
        })?;
    Ok((root, loc.git_dir, op))
}

/// What an abort throws away, per operation (shown in the confirmation card).
fn abort_loss(op: Operation) -> &'static str {
    match op {
        Operation::Merge => {
            "The merged changes and every conflict resolution so far are discarded and the \
             branch goes back to its state before the merge."
        }
        Operation::Rebase => {
            "The commits already rebuilt and every conflict resolution so far are discarded and \
             the branch goes back to where it was before the rebase."
        }
        Operation::CherryPick => {
            "The picked changes and every conflict resolution so far are discarded."
        }
        Operation::Revert => "The revert and every conflict resolution so far are discarded.",
        Operation::Am => {
            "Patches already applied are removed again, conflict resolutions are discarded and \
             the branch goes back to where it was before the patch series was applied."
        }
        Operation::Bisect => "",
    }
}

fn confirm_text(op: Operation, action: OpAction) -> String {
    match action {
        OpAction::Abort => format!(
            "Abort the {}? {} This cannot be undone.",
            ops::op_name(op),
            abort_loss(op)
        ),
        OpAction::Skip => format!(
            "Skip the current commit of the {}? Its changes are dropped and the {} moves on.",
            ops::op_name(op),
            ops::op_name(op)
        ),
        OpAction::Continue => String::new(),
    }
}

fn confirm_and_run(
    app: &AppHandle,
    ctx: &ActionContext,
    action: OpAction,
) -> Result<(), ActionError> {
    let (root, git_dir, op) = locate(ctx)?;
    show_confirm(app, root, git_dir, op, action)
}

/// Ask before aborting the operation in progress in `root`, then run the abort. Every
/// "Abort merge/rebase" entry outside the conflict list (menu, result boxes) goes through this.
pub fn confirm_abort(app: &AppHandle, root: &Path, op: Operation) -> Result<(), ActionError> {
    let git_dir = ops::git_dir_fs(root)
        .ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    show_confirm(app, root.to_path_buf(), git_dir, op, OpAction::Abort)
}

fn show_confirm(
    app: &AppHandle,
    root: PathBuf,
    git_dir: PathBuf,
    op: Operation,
    action: OpAction,
) -> Result<(), ActionError> {
    if !ops::supports(op, action) {
        return Err(ActionError::Failed(format!(
            "{} is not possible for a {}",
            ops::op_title(op, action),
            ops::op_name(op)
        )));
    }
    let dlg = crate::theme::themed(GitOpConfirmDialog::new())
        .map_err(|e| ActionError::Failed(e.to_string()))?;
    dlg.set_heading(ops::op_title(op, action).into());
    dlg.set_text(confirm_text(op, action).into());
    dlg.set_ok_label(
        match action {
            OpAction::Abort => "Abort",
            _ => "Skip",
        }
        .into(),
    );
    let weak = dlg.as_weak();
    let close = move || {
        if let Some(d) = weak.upgrade() {
            let _ = d.hide();
        }
    };
    dlg.on_cancelled({
        let close = close.clone();
        move || close()
    });
    let app = app.clone();
    dlg.on_accepted(move || {
        close();
        run_operation(&app, root.clone(), git_dir.clone(), op, action);
    });
    // The handle must outlive this call: park it until the window is hidden.
    dlg.window()
        .on_close_requested(|| slint::CloseRequestResponse::HideWindow);
    dlg.show().map_err(|e| ActionError::Failed(e.to_string()))?;
    park(dlg);
    Ok(())
}

thread_local! {
    static PARKED: RefCell<Vec<GitOpConfirmDialog>> = const { RefCell::new(Vec::new()) };
    static WIN: RefCell<Option<(GitConflictsWindow, Rc<State>)>> = const { RefCell::new(None) };
}

fn park(d: GitOpConfirmDialog) {
    PARKED.with(|p| {
        let mut p = p.borrow_mut();
        p.retain(|d| d.window().is_visible());
        p.push(d);
    });
}

fn continue_action(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    let (root, git_dir, op) = locate(ctx)?;
    let app = app.clone();
    let app_done = app.clone();
    app.runner.spawn(
        "git-continue-check",
        {
            let (root, git_dir) = (root.clone(), git_dir.clone());
            move |c| {
                conflict::list_conflicts(&conflict_repo(&root, &git_dir), Some(c))
                    .map(|f| {
                        f.iter()
                            .map(|f| f.path.display().to_string())
                            .collect::<Vec<_>>()
                    })
                    .map_err(|e| e.to_string())
            }
        },
        move |outcome| {
            let res = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(m) => Err(m),
                TaskOutcome::Cancelled => return,
            };
            let a = app_done.clone();
            let _ = app_done.window.upgrade_in_event_loop(move |_| match res {
                Err(e) => report_err(&a, "Continue", e),
                Ok(files) => match ops::continue_readiness(op, files.len()) {
                    Readiness::Ready => run_operation(&a, root, git_dir, op, OpAction::Continue),
                    Readiness::Blocked(msg) => {
                        a.set_status(format!(
                            "Cannot continue the {}: conflicts remain",
                            ops::op_name(op)
                        ));
                        let open = {
                            let (a, root, git_dir) = (a.clone(), root.clone(), git_dir.clone());
                            Box::new(move || open_for(&a, root, git_dir))
                                as Box<dyn FnOnce() + Send>
                        };
                        show_result(
                            ResultView {
                                heading: format!("Cannot continue the {}", ops::op_name(op)),
                                level: 1,
                                message: msg,
                                details: files.join("\n"),
                                abort_text: "Resolve conflicts...".into(),
                            },
                            Some(open),
                        );
                    }
                },
            });
        },
    );
    Ok(())
}

/// Run abort / continue / skip through the progress window, then interpret the result.
pub fn run_operation(
    app: &AppHandle,
    root: PathBuf,
    git_dir: PathBuf,
    op: Operation,
    action: OpAction,
) {
    let Some(cmd) = ops::op_command(&root, op, action) else {
        app.set_status(format!("{} is not available", ops::op_title(op, action)));
        return;
    };
    let title = ops::op_title(op, action);
    let steps = vec![GitStep::new(cmd).label(title.clone())];
    let app2 = app.clone();
    GitProgressWindow::run(app, &title, steps, move |result| {
        app2.refresh_panes();
        let (ok, log) = (result.success(), result.log.clone());
        let app3 = app2.clone();
        let (root2, git_dir2) = (root.clone(), git_dir.clone());
        app2.runner.spawn(
            "git-operation-after",
            move |c| {
                let repo = conflict_repo(&root2, &git_dir2);
                let n = conflict::list_conflicts(&repo, Some(c))
                    .map(|f| f.len())
                    .unwrap_or(0);
                let after = repo::detect_operation(&git_dir2).filter(|o| ops::is_handled(*o));
                let progress = after.and_then(|o| ops::read_progress(&git_dir2, o));
                ops::classify_outcome(op, action, ok, after, n, progress)
            },
            move |outcome| {
                let TaskOutcome::Done(out) = outcome else {
                    return;
                };
                let a = app3.clone();
                let _ = app3.window.upgrade_in_event_loop(move |_| {
                    after_operation(&a, root, git_dir, op, action, out, &log)
                });
            },
        );
    });
}

fn after_operation(
    app: &AppHandle,
    root: PathBuf,
    git_dir: PathBuf,
    op: Operation,
    action: OpAction,
    outcome: OpOutcome,
    log: &str,
) {
    let title = ops::op_title(op, action);
    match outcome {
        OpOutcome::Done(msg) => {
            app.set_status(format!("{title}: {msg}"));
            if repo::detect_operation(&git_dir).is_none() {
                close_list();
            } else {
                reload_open(app);
            }
        }
        OpOutcome::Stopped(msg) => {
            app.set_status(msg);
            open_for(app, root, git_dir);
        }
        OpOutcome::Failed(msg) => {
            app.set_status(format!("{title} failed"));
            reload_open(app);
            show_result(
                ResultView {
                    heading: format!("{title} failed"),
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

// ------------------------------------------------------------------------------------
// The list window
// ------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Pending {
    Take(Vec<PathBuf>, Side),
    Mark(Vec<PathBuf>),
    Abort(Operation),
    Skip(Operation),
}

struct State {
    root: PathBuf,
    git_dir: PathBuf,
    snapshot: RefCell<Option<Snapshot>>,
    /// Every path that was in conflict while the window was open (for "Resolved: x of y").
    seen: RefCell<BTreeSet<PathBuf>>,
    checked: RefCell<HashSet<PathBuf>>,
    /// Paths of the model rows, in order.
    row_paths: RefCell<Vec<PathBuf>>,
    model: Rc<VecModel<ConflictRow>>,
    pending: RefCell<Option<Pending>>,
    busy: Cell<bool>,
    signature: RefCell<String>,
    generation: Cell<u64>,
    timer: Timer,
}

fn current() -> Option<(GitConflictsWindow, Rc<State>)> {
    WIN.with(|o| {
        o.borrow()
            .as_ref()
            .map(|(w, s)| (w.clone_strong(), Rc::clone(s)))
    })
}

fn close_list() {
    if let Some((w, _)) = WIN.with(|o| o.borrow_mut().take()) {
        let _ = w.hide();
        slint::Timer::single_shot(Duration::ZERO, move || drop(w));
    }
}

fn reload_open(app: &AppHandle) {
    let app = app.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if current().is_some() {
            reload(&app);
        }
    });
}

fn open_list(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc
        .root
        .clone()
        .ok_or_else(|| ActionError::Failed("A bare repository has no working tree".into()))?;
    open_for(app, root, loc.git_dir);
    Ok(())
}

/// After a cherry-pick or revert that stopped on conflicts (its `log` says so): open the conflict
/// list of the repository containing `root`, like a conflicting merge does. Returns whether it
/// did. Callable from any thread; the window is opened on the UI thread.
pub fn open_after_conflict(app: &AppHandle, root: &Path, log: &str) -> bool {
    if !turtlegit_core::git::logview::mentions_conflict(log) {
        return false;
    }
    let Ok(Some(loc)) = repo::locate(&git_service(), root, None) else {
        return false;
    };
    let work = loc.root.clone().unwrap_or_else(|| root.to_path_buf());
    let (app, git_dir) = (app.clone(), loc.git_dir);
    slint::invoke_from_event_loop(move || open_for(&app, work, git_dir)).is_ok()
}

/// Open (or refresh and raise) the list window of the repository at `root`.
pub fn open_for(app: &AppHandle, root: PathBuf, git_dir: PathBuf) {
    if let Some((w, st)) = current() {
        if st.root == root {
            let _ = w.show();
            reload(app);
            return;
        }
        close_list();
    }
    let (app_done, root2, git_dir2) = (app.clone(), root.clone(), git_dir.clone());
    app.runner.spawn(
        "git-conflicts-load",
        move |c| {
            ops::load_snapshot(&conflict_repo(&root, &git_dir), Some(c)).map_err(|e| e.to_string())
        },
        move |outcome| {
            let res = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(m) => Err(m),
                TaskOutcome::Cancelled => return,
            };
            let a = app_done.clone();
            let _ = app_done.window.upgrade_in_event_loop(move |_| match res {
                Err(e) => report_err(&a, "Conflicts", e),
                Ok(snap) if snap.items.is_empty() && snap.operation().is_none() => {
                    a.set_status("No conflicted files in this repository");
                }
                Ok(snap) => show(&a, root2, git_dir2, snap),
            });
        },
    );
}

fn show(app: &AppHandle, root: PathBuf, git_dir: PathBuf, snap: Snapshot) {
    if current().is_some() {
        return;
    }
    let win = match crate::theme::themed(GitConflictsWindow::new()) {
        Ok(w) => w,
        Err(e) => {
            report_err(app, "Conflicts", e);
            return;
        }
    };
    let st = Rc::new(State {
        root: root.clone(),
        git_dir,
        snapshot: RefCell::new(None),
        seen: RefCell::new(BTreeSet::new()),
        checked: RefCell::new(HashSet::new()),
        row_paths: RefCell::new(Vec::new()),
        model: Rc::new(VecModel::default()),
        pending: RefCell::new(None),
        busy: Cell::new(false),
        signature: RefCell::new(String::new()),
        generation: Cell::new(0),
        timer: Timer::default(),
    });
    win.set_rows(ModelRc::from(st.model.clone()));
    win.set_heading(
        format!(
            "Conflicts in {}",
            root.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.display().to_string())
        )
        .into(),
    );
    wire(app, &win);
    if let Err(e) = win.show() {
        report_err(app, "Conflicts", e);
        return;
    }
    // poll the index: changes made by other tools show up without a click
    st.timer
        .start(TimerMode::Repeated, Duration::from_millis(1500), {
            let app = app.clone();
            move || {
                let Some((_, st)) = current() else { return };
                if st.busy.get() {
                    return;
                }
                let sig = ops::fs_signature(&st.git_dir);
                if sig != *st.signature.borrow() {
                    reload(&app);
                }
            }
        });
    WIN.with(|o| *o.borrow_mut() = Some((win, Rc::clone(&st))));
    apply(&st, snap);
}

fn wire(app: &AppHandle, win: &GitConflictsWindow) {
    win.on_close_clicked(close_list);
    win.window().on_close_requested(|| {
        close_list();
        slint::CloseRequestResponse::HideWindow
    });
    win.on_refresh({
        let app = app.clone();
        move || reload(&app)
    });
    win.on_row_action({
        let app = app.clone();
        move |i, id| row_action(&app, i, id.as_str())
    });
    win.on_toggle_check(|i| {
        let Some((_, st)) = current() else { return };
        let Some(p) = usize::try_from(i)
            .ok()
            .and_then(|i| st.row_paths.borrow().get(i).cloned())
        else {
            return;
        };
        {
            let mut c = st.checked.borrow_mut();
            if !c.remove(&p) {
                c.insert(p);
            }
        }
        refresh_rows(&st);
    });
    win.on_toggle_all(|| {
        let Some((_, st)) = current() else { return };
        let open = open_paths(&st);
        {
            let mut c = st.checked.borrow_mut();
            if !open.is_empty() && open.iter().all(|p| c.contains(p)) {
                c.clear();
            } else {
                c.extend(open);
            }
        }
        refresh_rows(&st);
    });
    win.on_take_ours_selected({
        let app = app.clone();
        move || take_selected(&app, Side::Ours)
    });
    win.on_take_theirs_selected({
        let app = app.clone();
        move || take_selected(&app, Side::Theirs)
    });
    win.on_mark_all_resolved({
        let app = app.clone();
        move || {
            let Some((_, st)) = current() else { return };
            let all = open_paths(&st);
            if all.is_empty() {
                return;
            }
            start_mark(&app, &st, all, false);
        }
    });
    win.on_continue_clicked({
        let app = app.clone();
        move || {
            if let Some((_, st)) = current() {
                if let Some(op) = st.snapshot.borrow().as_ref().and_then(Snapshot::operation) {
                    run_operation(
                        &app,
                        st.root.clone(),
                        st.git_dir.clone(),
                        op,
                        OpAction::Continue,
                    );
                }
            }
        }
    });
    win.on_abort_clicked(|| ask_op(OpAction::Abort));
    win.on_skip_clicked(|| ask_op(OpAction::Skip));
    win.on_confirm_cancelled(|| {
        if let Some((w, st)) = current() {
            *st.pending.borrow_mut() = None;
            w.set_confirm_visible(false);
        }
    });
    win.on_confirm_accepted({
        let app = app.clone();
        move || {
            let Some((w, st)) = current() else { return };
            w.set_confirm_visible(false);
            let pending = st.pending.borrow_mut().take();
            match pending {
                Some(Pending::Take(paths, side)) => {
                    start_job(&app, &st, Job::Take(paths, side));
                }
                Some(Pending::Mark(paths)) => start_mark(&app, &st, paths, true),
                Some(Pending::Abort(op)) => run_operation(
                    &app,
                    st.root.clone(),
                    st.git_dir.clone(),
                    op,
                    OpAction::Abort,
                ),
                Some(Pending::Skip(op)) => run_operation(
                    &app,
                    st.root.clone(),
                    st.git_dir.clone(),
                    op,
                    OpAction::Skip,
                ),
                None => {}
            }
        }
    });
}

fn ask_op(action: OpAction) {
    let Some((w, st)) = current() else { return };
    let Some(op) = st.snapshot.borrow().as_ref().and_then(Snapshot::operation) else {
        return;
    };
    w.set_confirm_title(ops::op_title(op, action).into());
    w.set_confirm_text(confirm_text(op, action).into());
    w.set_confirm_ok(
        match action {
            OpAction::Abort => "Abort",
            _ => "Skip",
        }
        .into(),
    );
    *st.pending.borrow_mut() = Some(match action {
        OpAction::Skip => Pending::Skip(op),
        _ => Pending::Abort(op),
    });
    w.set_confirm_ok_primary(true);
    w.set_confirm_visible(true);
}

fn open_paths(st: &State) -> Vec<PathBuf> {
    st.snapshot
        .borrow()
        .as_ref()
        .map(|s| s.items.iter().map(|i| i.file.path.clone()).collect())
        .unwrap_or_default()
}

fn item_of(st: &State, path: &Path) -> Option<ConflictItem> {
    st.snapshot
        .borrow()
        .as_ref()?
        .items
        .iter()
        .find(|i| i.file.path == path)
        .cloned()
}

/// One row of the window as plain data (testable without Slint).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RowSpec {
    pub path: String,
    pub badge: String,
    pub tag: String,
    pub explain: String,
    pub info: String,
    pub resolved: bool,
    pub checked: bool,
    pub can_editor: bool,
    pub can_ours: bool,
    pub can_theirs: bool,
    pub can_tool: bool,
    pub can_mark: bool,
    pub can_edit: bool,
    pub can_diff: bool,
    pub c1: String,
    pub c2: String,
    pub c3: String,
    pub c2_danger: bool,
}

/// Rows for every path seen so far: open conflicts with their buttons, resolved ones greyed.
pub fn make_rows(
    snap: &Snapshot,
    seen: &BTreeSet<PathBuf>,
    checked: &HashSet<PathBuf>,
) -> Vec<RowSpec> {
    seen.iter()
        .map(|p| {
            let Some(it) = snap.items.iter().find(|i| &i.file.path == p) else {
                return RowSpec {
                    path: p.display().to_string(),
                    resolved: true,
                    ..Default::default()
                };
            };
            let acts = ops::file_actions(it.special);
            let has = |a| acts.contains(&a);
            let ch = ops::choices(&it.file, it.special);
            RowSpec {
                path: p.display().to_string(),
                badge: ops::file_label(&it.file),
                tag: ops::tag_label(&it.file, it.special).into(),
                explain: ops::explanation(&it.file, it.special, &snap.context),
                info: it.info.clone(),
                resolved: false,
                checked: checked.contains(p),
                can_editor: has(FileAction::MergeEditor) && it.file.is_text_mergeable(),
                can_ours: has(FileAction::TakeOurs),
                can_theirs: has(FileAction::TakeTheirs),
                can_tool: has(FileAction::Mergetool),
                can_mark: has(FileAction::MarkResolved),
                can_edit: has(FileAction::OpenInEditor),
                can_diff: has(FileAction::ShowDiff),
                c1: ch.first().map(|c| c.0.clone()).unwrap_or_default(),
                c2: ch.get(1).map(|c| c.0.clone()).unwrap_or_default(),
                c3: ch.get(2).map(|c| c.0.clone()).unwrap_or_default(),
                c2_danger: ch.get(1).is_some_and(|c| c.1 == Choice::Delete),
            }
        })
        .collect()
}

/// "Resolved: 3 of 7" and the bar fraction.
pub fn progress_of(total: usize, open: usize) -> (String, f32) {
    let done = total.saturating_sub(open);
    let frac = if total == 0 {
        1.0
    } else {
        done as f32 / total as f32
    };
    if total == 0 {
        return ("No conflicts".to_string(), frac);
    }
    (format!("Resolved: {done} of {total}"), frac)
}

fn to_row(r: &RowSpec) -> ConflictRow {
    ConflictRow {
        path: r.path.as_str().into(),
        badge: r.badge.as_str().into(),
        tag: r.tag.as_str().into(),
        explain: r.explain.as_str().into(),
        info: r.info.as_str().into(),
        resolved: r.resolved,
        checked: r.checked,
        can_editor: r.can_editor,
        can_ours: r.can_ours,
        can_theirs: r.can_theirs,
        can_tool: r.can_tool,
        can_mark: r.can_mark,
        can_edit: r.can_edit,
        can_diff: r.can_diff,
        c1: r.c1.as_str().into(),
        c2: r.c2.as_str().into(),
        c3: r.c3.as_str().into(),
        c2_danger: r.c2_danger,
    }
}

fn refresh_rows(st: &State) {
    let snap_ref = st.snapshot.borrow();
    let Some(snap) = snap_ref.as_ref() else {
        return;
    };
    let rows = make_rows(snap, &st.seen.borrow(), &st.checked.borrow());
    *st.row_paths.borrow_mut() = st.seen.borrow().iter().cloned().collect();
    st.model
        .set_vec(rows.iter().map(to_row).collect::<Vec<_>>());
    if let Some((w, _)) = current() {
        let open = snap.items.len();
        w.set_all_checked(
            open > 0
                && snap
                    .items
                    .iter()
                    .all(|i| st.checked.borrow().contains(&i.file.path)),
        );
    }
}

fn apply(st: &Rc<State>, snap: Snapshot) {
    {
        let mut seen = st.seen.borrow_mut();
        seen.extend(snap.items.iter().map(|i| i.file.path.clone()));
        let open: HashSet<&PathBuf> = snap.items.iter().map(|i| &i.file.path).collect();
        st.checked.borrow_mut().retain(|p| open.contains(p));
    }
    *st.signature.borrow_mut() = ops::fs_signature(&st.git_dir);
    let Some((w, _)) = current() else { return };
    let op = snap.operation().filter(|o| ops::is_handled(*o));
    let banner = ops::banner(&snap.context, snap.progress);
    let b = banner.unwrap_or_default();
    w.set_banner_title(b.title.into());
    w.set_banner_detail(b.detail.into());
    w.set_banner_note(b.note.into());
    let (text, frac) = progress_of(st.seen.borrow().len(), snap.items.len());
    w.set_progress_text(text.into());
    w.set_progress(frac);
    let open = snap.items.is_empty();
    w.set_ready(open && op.is_some());
    if let Some(op) = op {
        w.set_ready_text(ops::ready_text(op, st.seen.borrow().len()).into());
        w.set_continue_text(
            match op {
                Operation::Merge => "Commit merge".to_string(),
                _ => ops::op_title(op, OpAction::Continue),
            }
            .into(),
        );
        w.set_abort_text(ops::op_title(op, OpAction::Abort).into());
        w.set_skip_text(
            if ops::supports(op, OpAction::Skip) {
                match op {
                    Operation::Am => "Skip patch",
                    _ => "Skip commit",
                }
            } else {
                ""
            }
            .into(),
        );
    } else {
        w.set_abort_text("".into());
        w.set_skip_text("".into());
    }
    w.set_empty_text(ops::empty_text(op, st.seen.borrow().len()).into());
    *st.snapshot.borrow_mut() = Some(snap);
    refresh_rows(st);
}

fn reload(app: &AppHandle) {
    let Some((w, st)) = current() else { return };
    w.set_busy(true);
    let gen = st.generation.get() + 1;
    st.generation.set(gen);
    let (root, git_dir) = (st.root.clone(), st.git_dir.clone());
    let weak = app.window.clone();
    app.runner.spawn(
        "git-conflicts-reload",
        move |c| {
            ops::load_snapshot(&conflict_repo(&root, &git_dir), Some(c)).map_err(|e| e.to_string())
        },
        move |outcome| {
            let res = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(m) => Err(m),
                TaskOutcome::Cancelled => return,
            };
            let _ = weak.upgrade_in_event_loop(move |_| {
                let Some((w, st)) = current() else { return };
                if st.generation.get() != gen {
                    return;
                }
                w.set_busy(st.busy.get());
                match res {
                    Err(e) => w.set_note(first_line(&e).into()),
                    Ok(snap) => apply(&st, snap),
                }
            });
        },
    );
}

// ------------------------------------------------------------------------------------
// Actions on rows
// ------------------------------------------------------------------------------------

fn side_name(snap: &Snapshot, side: Side) -> String {
    let label = match side {
        Side::Ours => &snap.context.ours,
        Side::Theirs => &snap.context.theirs,
    };
    let word = if side == Side::Ours { "ours" } else { "theirs" };
    format!("{word} ({})", label.name)
}

fn ask_take(st: &State, w: &GitConflictsWindow, paths: Vec<PathBuf>, side: Side) {
    let snap_ref = st.snapshot.borrow();
    let Some(snap) = snap_ref.as_ref() else {
        return;
    };
    let what = match paths.as_slice() {
        [one] => format!("'{}'", one.display()),
        many => format!("{} files", many.len()),
    };
    let mut text = format!(
        "Resolve {what} completely with {}? The other side's changes in {} are discarded.",
        side_name(snap, side),
        if paths.len() == 1 {
            "this file"
        } else {
            "these files"
        }
    );
    if snap.context.swapped {
        text.push_str(if snap.operation() == Some(Operation::Am) {
            " Careful: while applying patches 'ours' is the branch you apply them to and 'theirs' is the patch."
        } else {
            " Careful: while rebasing 'ours' is the branch you rebase onto and 'theirs' is your own commit."
        });
    }
    w.set_confirm_title(
        format!(
            "Take {} for the whole file?",
            if side == Side::Ours { "ours" } else { "theirs" }
        )
        .into(),
    );
    w.set_confirm_text(text.into());
    w.set_confirm_ok("Take".into());
    w.set_confirm_ok_primary(false);
    *st.pending.borrow_mut() = Some(Pending::Take(paths, side));
    w.set_confirm_visible(true);
}

fn take_selected(_app: &AppHandle, side: Side) {
    let Some((w, st)) = current() else { return };
    let paths: Vec<PathBuf> = {
        let checked = st.checked.borrow();
        st.snapshot
            .borrow()
            .as_ref()
            .map(|s| {
                s.items
                    .iter()
                    .filter(|i| {
                        checked.contains(&i.file.path) && i.special != Special::RenameRename
                    })
                    .map(|i| i.file.path.clone())
                    .collect()
            })
            .unwrap_or_default()
    };
    if paths.is_empty() {
        w.set_note("Tick the files first (use the checkboxes or 'Select all').".into());
        return;
    }
    ask_take(&st, &w, paths, side);
}

fn row_action(app: &AppHandle, row: i32, id: &str) {
    let Some((w, st)) = current() else { return };
    let Some(path) = usize::try_from(row)
        .ok()
        .and_then(|i| st.row_paths.borrow().get(i).cloned())
    else {
        return;
    };
    let Some(item) = item_of(&st, &path) else {
        return;
    };
    w.set_note("".into());
    match id {
        "editor" => OPEN_EDITOR(app, &st.root, &path),
        "ours" => ask_take(&st, &w, vec![path], Side::Ours),
        "theirs" => ask_take(&st, &w, vec![path], Side::Theirs),
        "c1" | "c2" | "c3" => {
            let ch = ops::choices(&item.file, item.special);
            let idx = match id {
                "c1" => 0,
                "c2" => 1,
                _ => 2,
            };
            if let Some((_, choice)) = ch.get(idx) {
                start_job(app, &st, Job::Choice(path, *choice));
            }
        }
        "mark" => start_mark(app, &st, vec![path], false),
        "tool" => start_tool(app, &st, path),
        "edit" => {
            let abs = st.root.join(&path);
            let setting = app.settings.lock().ok().and_then(|s| s.editor.clone());
            match turtlegit_core::external::edit_file(&abs, setting.as_deref()) {
                Ok(()) => app.set_status(format!("Editing {}", abs.display())),
                Err(e) => w.set_note(format!("Cannot open the editor: {e}").into()),
            }
        }
        "diff" => {
            show_file_diff_between(app, &st.root, &path, DiffSource::Head, DiffSource::Worktree)
        }
        _ => {}
    }
}

#[derive(Debug, Clone)]
enum Job {
    Take(Vec<PathBuf>, Side),
    Choice(PathBuf, Choice),
}

/// Outcome of a worker job.
#[derive(Default)]
struct JobResult {
    errors: Vec<String>,
    /// Files that still contain conflict markers (mark resolved was not done for them).
    with_markers: Vec<PathBuf>,
    done: usize,
}

fn start_job(app: &AppHandle, st: &Rc<State>, job: Job) {
    let items: Vec<ConflictItem> = match &job {
        Job::Take(paths, _) => paths.iter().filter_map(|p| item_of(st, p)).collect(),
        Job::Choice(p, _) => item_of(st, p).into_iter().collect(),
    };
    run_worker(app, st, move |repo, c| {
        let mut r = JobResult::default();
        for it in &items {
            let res = match &job {
                Job::Take(_, side) => match it.special {
                    Special::Submodule => ops::take_submodule_side(repo, &it.file, *side, Some(c)),
                    Special::RenameRename => continue,
                    _ => conflict::take_side(repo, &it.file.path, *side, Some(c)).map(|_| ()),
                },
                Job::Choice(_, choice) => match choice {
                    Choice::Keep => {
                        conflict::resolve_delete_modify(repo, &it.file, DeleteChoice::Keep, Some(c))
                    }
                    Choice::Delete => conflict::resolve_delete_modify(
                        repo,
                        &it.file,
                        DeleteChoice::Delete,
                        Some(c),
                    ),
                    Choice::OurName | Choice::TheirName | Choice::BothNames => {
                        ops::resolve_rename_rename(repo, &it.file, *choice, Some(c))
                    }
                },
            };
            match res {
                Ok(()) => r.done += 1,
                Err(e) => r.errors.push(format!(
                    "{}: {}",
                    it.file.path.display(),
                    first_line(&e.to_string())
                )),
            }
        }
        r
    });
}

fn start_mark(app: &AppHandle, st: &Rc<State>, paths: Vec<PathBuf>, force: bool) {
    let items: Vec<ConflictItem> = paths.iter().filter_map(|p| item_of(st, p)).collect();
    run_worker(app, st, move |repo, c| {
        let mut r = JobResult::default();
        for it in &items {
            let res = if force {
                conflict::mark_resolved(repo, &it.file.path, Some(c)).map(Ok)
            } else {
                conflict::mark_resolved_checked(repo, &it.file, Some(c))
            };
            match res {
                Ok(Ok(())) => r.done += 1,
                Ok(Err(_)) => r.with_markers.push(it.file.path.clone()),
                Err(e) => r.errors.push(format!(
                    "{}: {}",
                    it.file.path.display(),
                    first_line(&e.to_string())
                )),
            }
        }
        r
    });
}

fn run_worker(
    app: &AppHandle,
    st: &Rc<State>,
    job: impl FnOnce(&ConflictRepo, &turtlegit_core::tasks::TaskContext) -> JobResult + Send + 'static,
) {
    if st.busy.get() {
        return;
    }
    st.busy.set(true);
    if let Some((w, _)) = current() {
        w.set_busy(true);
    }
    let repo = conflict_repo(&st.root, &st.git_dir);
    let weak = app.window.clone();
    let app2 = app.clone();
    app.runner.spawn(
        "git-conflicts-job",
        move |c| job(&repo, c),
        move |outcome| {
            let res = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(m) => JobResult {
                    errors: vec![m],
                    ..Default::default()
                },
                TaskOutcome::Cancelled => JobResult::default(),
            };
            let _ = weak.upgrade_in_event_loop(move |_| {
                let Some((w, st)) = current() else { return };
                st.busy.set(false);
                w.set_busy(false);
                app2.refresh_panes();
                if !res.errors.is_empty() {
                    w.set_note(res.errors.join("; ").into());
                }
                if !res.with_markers.is_empty() {
                    let names: Vec<String> = res
                        .with_markers
                        .iter()
                        .take(5)
                        .map(|p| p.display().to_string())
                        .collect();
                    w.set_confirm_title("Conflict markers remain".into());
                    w.set_confirm_text(
                        format!(
                            "{} file(s) still contain conflict markers (<<<<<<<, =======, >>>>>>>): {}{}. Mark them resolved anyway?",
                            res.with_markers.len(),
                            names.join(", "),
                            if res.with_markers.len() > 5 { ", ..." } else { "" }
                        )
                        .into(),
                    );
                    w.set_confirm_ok("Mark resolved".into());
                    w.set_confirm_ok_primary(false);
                    *st.pending.borrow_mut() = Some(Pending::Mark(res.with_markers));
                    w.set_confirm_visible(true);
                }
                reload(&app2);
            });
        },
    );
}

/// External merge tool: configured `merge.tool`, else a GUI tool on PATH. Runs on its own
/// thread (it blocks until the tool is closed); the list is refreshed afterwards.
fn start_tool(app: &AppHandle, st: &Rc<State>, path: PathBuf) {
    let (root, git_dir) = (st.root.clone(), st.git_dir.clone());
    if let Some((w, _)) = current() {
        w.set_note(format!("Starting the merge tool for {}...", path.display()).into());
    }
    let app2 = app.clone();
    std::thread::spawn(move || {
        let repo = conflict_repo(&root, &git_dir);
        let configured = git_service()
            .run(
                &repo.command(ops::configured_mergetool_command(&root).args),
                None,
            )
            .ok()
            .filter(|o| o.success())
            .map(|o| o.stdout_str().trim().to_string());
        let choice = ops::discover_mergetool(configured.as_deref(), ops::which);
        // A custom tool without trustExitCode makes git ask on a terminal: say so (non-blocking).
        let hint = match &choice {
            ops::MergetoolChoice::Configured(tool) => git_service()
                .run(&mergetool_config_command(&root), None)
                .ok()
                .and_then(|o| trust_exit_code_hint(tool, &o.stdout_str())),
            _ => None,
        };
        if let Some(h) = hint.clone() {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some((w, _)) = current() {
                    w.set_note(h.into());
                }
            });
        }
        let mut msg = match ops::mergetool_command(&root, &choice, &path) {
            None => match choice {
                ops::MergetoolChoice::None(hint) => hint,
                _ => String::new(),
            },
            Some(cmd) => match git_service().run(&repo.command(cmd.args.clone()), None) {
                Ok(o) if o.success() => format!("Merge tool finished for {}", path.display()),
                Ok(o) => format!(
                    "Merge tool did not resolve {}: {}",
                    path.display(),
                    first_line(&format!(
                        "{}\n{}",
                        o.stderr_str().trim(),
                        o.stdout_str().trim()
                    ))
                ),
                Err(e) => format!("Merge tool failed: {e}"),
            },
        };
        if let Some(h) = hint {
            msg = format!("{msg}  {h}");
        }
        let _ = slint::invoke_from_event_loop(move || {
            app2.refresh_panes();
            if let Some((w, _)) = current() {
                w.set_note(msg.into());
                reload(&app2);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use turtlegit_core::git::conflict::{
        ConflictContext, ConflictKind, ConflictedFile, SideLabel, StageInfo,
    };

    fn st(mode: u32) -> StageInfo {
        StageInfo {
            mode,
            oid: "a".repeat(40),
        }
    }

    fn item(path: &str, kind: ConflictKind, special: Special) -> ConflictItem {
        let (b, o, t) = match kind {
            ConflictKind::BothModified => (true, true, true),
            ConflictKind::DeletedByUs => (true, false, true),
            _ => (false, true, true),
        };
        ConflictItem {
            file: ConflictedFile {
                path: path.into(),
                kind,
                base: b.then(|| st(0o100644)),
                ours: o.then(|| st(0o100644)),
                theirs: t.then(|| st(0o100644)),
                submodule: false,
                mode_conflict: false,
                attr_binary: false,
                marker_size: 7,
                renamed_from: None,
                rename_targets: None,
                renamed_by_us: None,
                renamed_by_them: None,
            },
            special,
            info: String::new(),
        }
    }

    fn snap(items: Vec<ConflictItem>) -> Snapshot {
        let l = |n: &str| SideLabel {
            name: n.into(),
            ..Default::default()
        };
        Snapshot {
            items,
            context: ConflictContext {
                operation: Some(Operation::Merge),
                ours: l("main"),
                theirs: l("feature"),
                swapped: false,
                rebasing_branch: None,
            },
            progress: None,
        }
    }

    #[test]
    fn progress_text() {
        assert_eq!(
            progress_of(7, 4),
            ("Resolved: 3 of 7".to_string(), 3.0 / 7.0)
        );
        assert_eq!(progress_of(0, 0).0, "No conflicts");
        assert_eq!(progress_of(2, 0).1, 1.0);
    }

    #[test]
    fn rows_show_buttons_by_kind_and_keep_resolved_files() {
        let s = snap(vec![
            item("a.txt", ConflictKind::BothModified, Special::Text),
            item("gone.txt", ConflictKind::DeletedByUs, Special::DeleteModify),
        ]);
        let seen: BTreeSet<PathBuf> = ["a.txt", "gone.txt", "done.txt"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let checked: HashSet<PathBuf> = [PathBuf::from("a.txt")].into();
        let rows = make_rows(&s, &seen, &checked);
        assert_eq!(rows.len(), 3);
        let a = &rows[0];
        assert!(
            a.can_editor && a.can_ours && a.can_theirs && a.can_tool && a.can_mark && a.checked
        );
        assert_eq!(a.badge, "both modified");
        assert!(a.c1.is_empty());
        let g = &rows[2];
        assert_eq!(g.path, "gone.txt");
        assert!(!g.can_ours && !g.can_editor);
        assert!(g.c1.contains("Keep modified") && g.c2 == "Accept deletion");
        assert!(g.explain.contains("We deleted"));
        let d = &rows[1];
        assert!(d.resolved && !d.can_mark && d.badge.is_empty());
    }

    #[test]
    fn editor_hook_is_bound_to_the_merge_editor() {
        let f: OpenEditor = OPEN_EDITOR;
        let real: OpenEditor = super::super::git_merge_editor::open_merge_editor;
        assert_eq!(f as usize, real as usize);
    }

    #[test]
    fn confirm_texts_name_the_operation() {
        assert!(confirm_text(Operation::Rebase, OpAction::Abort).contains("Abort the rebase"));
        assert!(confirm_text(Operation::CherryPick, OpAction::Skip).contains("cherry-pick"));
    }
}
