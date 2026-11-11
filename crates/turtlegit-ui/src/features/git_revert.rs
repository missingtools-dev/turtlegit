//! Revert / Reset dialog family (step 2.10): action `git.revert` (no default shortcut).
//!
//! One window with three tabs (`ui/dialogs/git_revert.slint`):
//! 1. **Revert files**: discard local changes of the selected files. The checklist holds the
//!    changed files inside the selected paths (all checked); untracked files are only listed,
//!    and only deleted, when "also delete untracked files" is ticked. Two confirmations: the
//!    first for the discard, a second one when untracked files would be deleted.
//! 2. **Reset branch to...**: `git reset --soft|--mixed|--hard <rev>`, revision from the
//!    `RefPicker`; a hard reset needs the word `RESET` typed.
//! 3. **Revert a commit...**: `git revert [--no-commit] [-m 1] <rev>`.
//!
//! The command builders are in `turtlegit_core::git::revert` (tested there against real
//! repositories); everything runs through `GitProgressWindow`, afterwards the panes refresh.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use slint::ComponentHandle;
use turtlegit_core::actions::{Action, ActionContext, ActionError, ActionRegistry};
use turtlegit_core::git::commit::{read_identity_missing, read_status, relativize};
use turtlegit_core::git::filelist::FileListState;
use turtlegit_core::git::parse_status::{ParsedStatus, StatusEntry};
use turtlegit_core::git::progress::{GitStep, RunResult, RunStatus};
use turtlegit_core::git::revert::{
    build_revert_plan, read_refs, reset_command, revert_commit_command, revert_items, ResetMode,
    RevertOptions, RevertPlan, HARD_RESET_CONFIRMATION,
};
use turtlegit_core::git::GitService;
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::TaskOutcome;

use super::git_actions as ids;
use super::git_commit_search::{open_search, search_refs, RevLive};
use super::git_common::{repo_for, report_run};
use super::git_diff_preview::{show_file_diff_between, DiffSource};
use super::git_keepalive;
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::widgets::filelist::FileListController;
use crate::widgets::refpicker::RefPickerController;
use crate::GitRevertDialog;

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ids::REVERT, "Revert...", move |ctx| open(&app, ctx));
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::REVERT);
    }
}

// ------------------------------------------------------- pure helpers ---

/// Progress-window steps for a revert plan, labelled by what they do.
pub fn plan_steps(plan: &RevertPlan, root: &std::path::Path) -> Vec<GitStep> {
    plan.commands(root)
        .into_iter()
        .map(|cmd| {
            let has = |w: &str| cmd.args.iter().any(|a| a == w);
            let label = if has("restore") {
                "Restore files from HEAD"
            } else if has("rm") {
                "Unstage new files"
            } else {
                "Delete untracked files"
            };
            GitStep::new(cmd).label(label)
        })
        .collect()
}

pub fn first_confirm_text(plan: &RevertPlan) -> String {
    let n = plan.restore.len() + plan.unstage.len();
    let mut t = if n > 0 {
        format!(
            "{n} file(s) will lose their local changes (staged and unstaged) and are restored from HEAD."
        )
    } else {
        String::new()
    };
    if !plan.unstage.is_empty() {
        t.push_str(&format!(
            " {} newly added file(s) are only unstaged and stay on disk.",
            plan.unstage.len()
        ));
    }
    if !plan.clean.is_empty() {
        t.push_str(&format!(
            " {} untracked file(s) will be deleted from disk.",
            plan.clean.len()
        ));
    }
    t.push_str("\n\nThis cannot be undone.");
    t.trim_start().to_string()
}

pub fn second_confirm_text(plan: &RevertPlan) -> String {
    format!(
        "{} untracked file(s) are not in git. Deleting them removes them permanently: there is no way to get them back.\n\nReally delete them?",
        plan.clean.len()
    )
}

pub fn hard_reset_text(branch: &str, rev: &str, dirty: usize) -> String {
    let lost = if dirty == 0 {
        "Your working copy has no uncommitted changes to lose, but later commits become unreachable from this branch.".to_string()
    } else {
        format!("{dirty} file(s) with uncommitted changes will be overwritten and their changes destroyed.")
    };
    format!("Branch \"{branch}\" will be moved to \"{rev}\" and the working copy and index are overwritten.\n{lost}\n\nThis cannot be undone.")
}

// ------------------------------------------------------------- loading ---

struct Loaded {
    root: PathBuf,
    status: ParsedStatus,
    branches: Vec<turtlegit_core::git::branch::Branch>,
    tags: Vec<turtlegit_core::git::tag::Tag>,
    identity_missing: bool,
}

fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    let loc = repo_for(ctx).ok_or_else(|| ActionError::Failed("Not in a git repository".into()))?;
    let root = loc.root.clone().ok_or_else(|| {
        ActionError::Failed("Cannot revert in a bare repository (no working copy)".into())
    })?;
    let scope = relativize(&root, &ctx.targets());
    let (a1, a2) = (app.clone(), app.clone());
    app.set_status("Revert: reading repository status...");
    app.runner.spawn(
        "revert-load",
        move |tc| -> Result<Loaded, String> {
            let svc = GitService::new();
            let status = read_status(&svc, &root, Some(tc))?;
            let (branches, tags) = read_refs(&svc, &root, Some(tc)).unwrap_or_default();
            let identity_missing = read_identity_missing(&svc, &root, Some(tc))
                .map(|(n, e)| n || e)
                .unwrap_or(false);
            Ok(Loaded {
                root,
                status,
                branches,
                tags,
                identity_missing,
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
                Ok(l) => {
                    app3.set_status("Ready");
                    show(&app3, l, scope);
                }
                Err(e) => app3.set_status(format!("Revert failed: {e}")),
            });
        },
    );
    Ok(())
}

// -------------------------------------------------------------- dialog ---

enum Pending {
    /// Revert files; `stage` 1 = first confirmation, 2 = untracked deletion.
    Revert { plan: RevertPlan, stage: u8 },
    HardReset {
        cmd: turtlegit_core::git::GitCommand,
    },
}

struct State {
    root: PathBuf,
    branch: String,
    entries: Vec<StatusEntry>,
    has_head: bool,
    scope: Vec<PathBuf>,
    identity_missing: bool,
    pending: Option<Pending>,
}

struct Ctx {
    app: AppHandle,
    dlg: slint::Weak<GitRevertDialog>,
    files: FileListController,
    pick_a: RefPickerController,
    pick_b: RefPickerController,
    live_a: Rc<RevLive>,
    live_b: Rc<RevLive>,
    st: RefCell<State>,
    id: u64,
    keep_id: RefCell<Option<u64>>,
}

thread_local! {
    static OPEN: RefCell<HashMap<u64, Rc<Ctx>>> = RefCell::new(HashMap::new());
}

fn rebuild_files(c: &Rc<Ctx>) {
    let Some(d) = c.dlg.upgrade() else { return };
    let st = c.st.borrow();
    let items = revert_items(&st.entries, &st.scope, d.get_include_untracked());
    drop(st);
    c.files.set_state(FileListState::from_items(items));
}

fn set_mode(c: &Rc<Ctx>, mode: i32) {
    let Some(d) = c.dlg.upgrade() else { return };
    d.set_mode(mode);
    d.set_error("".into());
    d.set_run_label(
        match mode {
            0 => "Revert",
            1 => "Reset",
            _ => "Revert commit",
        }
        .into(),
    );
}

fn set_reset_mode(d: &GitRevertDialog, i: i32) {
    d.set_reset_mode(i);
    d.set_reset_desc(ResetMode::from_index(i).description().into());
}

fn show(app: &AppHandle, l: Loaded, scope: Vec<PathBuf>) {
    let dlg = match crate::theme::themed(GitRevertDialog::new()) {
        Ok(d) => d,
        Err(e) => {
            app.set_status(format!("Cannot open revert dialog: {e}"));
            return;
        }
    };
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let files = FileListController::new();
    let pick_a = RefPickerController::new(&l.branches, &l.tags, true);
    let pick_b = RefPickerController::new(&l.branches, &l.tags, true);

    let branch = l
        .status
        .branch
        .display_name()
        .unwrap_or_else(|| "(unborn)".into());
    dlg.set_repo_text(l.root.display().to_string().into());
    dlg.set_branch_text(branch.clone().into());
    dlg.set_files(files.rows());
    dlg.set_ref_rows_a(pick_a.rows());
    dlg.set_ref_rows_b(pick_b.rows());
    set_reset_mode(&dlg, 1);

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

    let live_a = RevLive::new(app, l.root.clone(), {
        let w = dlg.as_weak();
        move |_, state| {
            if let Some(d) = w.upgrade() {
                let (info, kind) = state.info();
                d.set_rev_info_a(info.into());
                d.set_rev_info_kind_a(kind);
            }
        }
    });
    let live_b = RevLive::new(app, l.root.clone(), {
        let w = dlg.as_weak();
        move |_, state| {
            if let Some(d) = w.upgrade() {
                let (info, kind) = state.info();
                d.set_rev_info_b(info.into());
                d.set_rev_info_kind_b(kind);
            }
        }
    });
    let ctx = Rc::new(Ctx {
        app: app.clone(),
        dlg: dlg.as_weak(),
        files,
        pick_a,
        pick_b,
        live_a,
        live_b,
        st: RefCell::new(State {
            root: l.root,
            branch,
            has_head: l.status.branch.oid.is_some(),
            entries: l.status.entries,
            scope,
            identity_missing: l.identity_missing,
            pending: None,
        }),
        id,
        keep_id: RefCell::new(None),
    });
    set_mode(&ctx, 0);
    rebuild_files(&ctx);
    sync();
    wire(&ctx, &dlg);
    OPEN.with(|o| o.borrow_mut().insert(id, Rc::clone(&ctx)));
    *ctx.keep_id.borrow_mut() = Some(git_keepalive::keep(dlg.clone_strong()));
    if let Err(e) = dlg.show() {
        app.set_status(format!("Cannot show revert dialog: {e}"));
    }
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

fn wire(c: &Rc<Ctx>, dlg: &GitRevertDialog) {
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
        move |row| {
            if let Some(rel) = c.files.path_at(row) {
                let root = c.st.borrow().root.clone();
                show_file_diff_between(&c.app, &root, &rel, DiffSource::Head, DiffSource::Worktree);
            }
        }
    });
    dlg.on_mode_selected({
        let c = Rc::clone(c);
        move |m| set_mode(&c, m)
    });
    dlg.on_include_untracked_toggled({
        let c = Rc::clone(c);
        move |_| rebuild_files(&c)
    });
    dlg.on_reset_mode_selected({
        let w = dlg.as_weak();
        move |i| {
            if let Some(d) = w.upgrade() {
                set_reset_mode(&d, i);
            }
        }
    });
    for (picker, live, is_a) in [
        (c.pick_a.clone(), Rc::clone(&c.live_a), true),
        (c.pick_b.clone(), Rc::clone(&c.live_b), false),
    ] {
        let w = dlg.as_weak();
        let (p2, l2) = (picker.clone(), Rc::clone(&live));
        let edited = move |t: slint::SharedString| {
            picker.type_text(&t);
            live.request(&t);
        };
        let chosen = move |row: i32| {
            if let (Some(t), Some(d)) = (p2.choose(row), w.upgrade()) {
                l2.request(&t);
                if is_a {
                    d.set_ref_text_a(t.into());
                } else {
                    d.set_ref_text_b(t.into());
                }
            }
        };
        let find = {
            let c = Rc::clone(c);
            move || {
                let (picker, live) = if is_a {
                    (c.pick_a.clone(), Rc::clone(&c.live_a))
                } else {
                    (c.pick_b.clone(), Rc::clone(&c.live_b))
                };
                let (w, root) = (c.dlg.clone(), c.st.borrow().root.clone());
                open_search(&c.app, root, search_refs(&picker), move |hash| {
                    picker.set_text(&hash);
                    live.request(&hash);
                    if let Some(d) = w.upgrade() {
                        if is_a {
                            d.set_ref_text_a(hash.into());
                        } else {
                            d.set_ref_text_b(hash.into());
                        }
                    }
                });
            }
        };
        if is_a {
            dlg.on_ref_a_edited(edited);
            dlg.on_ref_a_chosen(chosen);
            dlg.on_find_a_clicked(find);
        } else {
            dlg.on_ref_b_edited(edited);
            dlg.on_ref_b_chosen(chosen);
            dlg.on_find_b_clicked(find);
        }
    }
    dlg.on_run({
        let c = Rc::clone(c);
        move || run(&c)
    });
    dlg.on_cancel({
        let c = Rc::clone(c);
        move || close(&c)
    });
    dlg.window().on_close_requested({
        let c = Rc::clone(c);
        move || {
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
        move || confirm_accepted(&c)
    });
}

fn ask(c: &Rc<Ctx>, title: &str, text: &str, ok: &str, require: &str) {
    if let Some(d) = c.dlg.upgrade() {
        d.set_confirm_title(title.into());
        d.set_confirm_text(text.into());
        d.set_confirm_ok(ok.into());
        d.set_confirm_require(require.into());
        d.set_confirm_visible(true);
    }
}

fn run(c: &Rc<Ctx>) {
    let Some(d) = c.dlg.upgrade() else { return };
    d.set_error("".into());
    match d.get_mode() {
        0 => start_revert_files(c, &d),
        1 => start_reset(c, &d),
        _ => start_revert_commit(c, &d),
    }
}

fn start_revert_files(c: &Rc<Ctx>, d: &GitRevertDialog) {
    let st = c.st.borrow();
    let checked = c.files.checked_paths();
    let plan = build_revert_plan(
        &st.entries,
        &checked,
        &RevertOptions {
            has_head: st.has_head,
            delete_untracked: d.get_include_untracked(),
        },
    );
    if plan.is_empty() {
        d.set_error("Nothing to revert: no changed file is checked.".into());
        return;
    }
    let text = first_confirm_text(&plan);
    drop(st);
    c.st.borrow_mut().pending = Some(Pending::Revert { plan, stage: 1 });
    ask(c, "Discard local changes?", &text, "Discard changes", "");
}

fn start_reset(c: &Rc<Ctx>, d: &GitRevertDialog) {
    let Some(rev) = c.pick_a.value() else {
        d.set_error("Please choose the revision to reset to.".into());
        return;
    };
    let mode = ResetMode::from_index(d.get_reset_mode());
    let (root, branch, dirty) = {
        let st = c.st.borrow();
        (
            st.root.clone(),
            st.branch.clone(),
            st.entries
                .iter()
                .filter(|e| e.kind != turtlegit_core::git::parse_status::EntryKind::Untracked)
                .count(),
        )
    };
    let cmd = match reset_command(&root, mode, &rev) {
        Ok(cmd) => cmd,
        Err(e) => {
            d.set_error(e.to_string().into());
            return;
        }
    };
    if mode == ResetMode::Hard {
        c.st.borrow_mut().pending = Some(Pending::HardReset { cmd });
        ask(
            c,
            "Hard reset: discard all uncommitted work?",
            &hard_reset_text(&branch, &rev, dirty),
            "Hard reset",
            HARD_RESET_CONFIRMATION,
        );
    } else {
        execute(
            c,
            "Reset",
            vec![GitStep::new(cmd).label(format!("Reset {} to {rev}", mode.flag()))],
        );
    }
}

fn start_revert_commit(c: &Rc<Ctx>, d: &GitRevertDialog) {
    let Some(rev) = c.pick_b.value() else {
        d.set_error("Please choose the commit to revert.".into());
        return;
    };
    let no_commit = d.get_no_commit();
    if c.st.borrow().identity_missing && !no_commit {
        d.set_error(
            "Git needs user.name and user.email to create the revert commit. Set them in the Commit dialog first, or tick \"Do not commit\".".into(),
        );
        return;
    }
    let root = c.st.borrow().root.clone();
    match revert_commit_command(&root, &rev, no_commit, d.get_mainline().then_some(1)) {
        Ok(cmd) => execute(
            c,
            "Revert commit",
            vec![GitStep::new(cmd).label(format!("Revert {rev}"))],
        ),
        Err(e) => d.set_error(e.to_string().into()),
    }
}

fn confirm_accepted(c: &Rc<Ctx>) {
    let pending = c.st.borrow_mut().pending.take();
    match pending {
        None => {
            if let Some(d) = c.dlg.upgrade() {
                d.set_confirm_visible(false);
            }
        }
        Some(Pending::Revert { plan, stage }) => {
            if stage == 1 && !plan.clean.is_empty() {
                // second confirmation, only because files outside git are deleted
                let text = second_confirm_text(&plan);
                c.st.borrow_mut().pending = Some(Pending::Revert { plan, stage: 2 });
                ask(
                    c,
                    "Delete untracked files?",
                    &text,
                    "Delete permanently",
                    "",
                );
                return;
            }
            hide_confirm(c);
            let root = c.st.borrow().root.clone();
            execute(c, "Revert", plan_steps(&plan, &root));
        }
        Some(Pending::HardReset { cmd }) => {
            // the overlay keeps its button disabled until the word is typed
            hide_confirm(c);
            execute(
                c,
                "Hard reset",
                vec![GitStep::new(cmd).label("git reset --hard")],
            );
        }
    }
}

fn hide_confirm(c: &Rc<Ctx>) {
    if let Some(d) = c.dlg.upgrade() {
        d.set_confirm_visible(false);
    }
}

/// Close the dialog and run `steps` in a progress window; refresh the panes afterwards.
fn execute(c: &Rc<Ctx>, title: &str, steps: Vec<GitStep>) {
    let app = c.app.clone();
    let what = title.to_string();
    let root = c.st.borrow().root.clone();
    close(c);
    GitProgressWindow::run(&c.app, title, steps, move |result: RunResult| {
        report_run(&app, &what, &result);
        if what == "Revert commit" && matches!(result.status, RunStatus::Failed { .. }) {
            super::git_conflicts::open_after_conflict(&app, &root, &result.log);
        }
        app.refresh_panes();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn steps_are_labelled() {
        let plan = RevertPlan {
            restore: vec!["a".into()],
            unstage: vec!["b".into()],
            clean: vec!["c".into()],
        };
        let steps = plan_steps(&plan, Path::new("/r"));
        let labels: Vec<String> = steps.iter().map(GitStep::display).collect();
        assert_eq!(
            labels,
            [
                "Restore files from HEAD",
                "Unstage new files",
                "Delete untracked files"
            ]
        );
        assert!(plan_steps(&RevertPlan::default(), Path::new("/r")).is_empty());
    }

    #[test]
    fn confirmation_texts_name_the_counts() {
        let plan = RevertPlan {
            restore: vec!["a".into(), "b".into()],
            unstage: vec!["n".into()],
            clean: vec!["u".into()],
        };
        let t = first_confirm_text(&plan);
        assert!(t.contains("3 file(s) will lose"), "{t}");
        assert!(t.contains("1 untracked"), "{t}");
        assert!(t.contains("cannot be undone"));
        assert!(second_confirm_text(&plan).contains("1 untracked file(s)"));
        let h = hard_reset_text("main", "HEAD~3", 4);
        assert!(h.contains("main") && h.contains("HEAD~3") && h.contains("4 file(s)"));
        assert!(hard_reset_text("main", "x", 0).contains("no uncommitted"));
    }
}
