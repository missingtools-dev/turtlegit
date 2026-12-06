//! Log window (step 2.11): action `git.log` (Ctrl+Alt+G).
//!
//! One window (`ui/dialogs/git_log.slint`): filter bar (message/hash, author, dates, branch via
//! `RefPicker`, all branches, first parent, merges, path limit), a virtualized commit list that
//! is loaded in pages on the task runner (`--skip`/`--max-count`, next page when the scroll
//! position gets near the end), the commit detail with clickable parents, the changed files with
//! numstat, and commit actions: copy hash, create branch / tag, switch, revert, cherry-pick,
//! reset and "Compare revisions" (the Diff window of step 2.9). Git-changing actions run in the
//! shared `GitProgressWindow`; the list reloads afterwards.
//!
//! All filter/paging/command logic is in `turtlegit_core::git::logview` (unit and integration
//! tested there). Entry point for other features: [`open_log`].

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::checkout::{
    create_branch_steps, create_tag_command, CreateBranch, CreateTag,
};
use turtlegit_core::git::difftool::CompareMode;
use turtlegit_core::git::log::{parse_log, Commit};
use turtlegit_core::git::logview::{
    badges, cherry_pick_command, conflict_hint, file_list_commands, local_branches,
    parent_or_empty, parse_file_list, resolve_commit_command, short_date, stats_text, Badge,
    FileChange, LogFilter, PageState, RevChoice, RowSelection,
};
use turtlegit_core::git::progress::{GitStep, RunResult, RunStatus};
use turtlegit_core::git::revert::{
    hard_reset_confirmed, read_refs, reset_command, revert_commands, revert_confirm_text,
    revert_confirm_title, ResetMode, RevertTarget, HARD_RESET_CONFIRMATION,
};
use turtlegit_core::git::{branch, GitService};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::{TaskContext, TaskHandle, TaskOutcome};

use super::git_actions as ids;
use super::git_common::{repo_for, report_run};
use super::git_diff::{open_diff, scope_from_targets};
use super::git_keepalive;
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::widgets::refpicker::RefPickerController;
use crate::{ChangeRow, CommitRow, GitLogWindow, ParentLink, RefBadge};

/// Commits per `git log` call.
const PAGE_SIZE: usize = 400;

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let a = app.clone();
    let action = Action::new(ids::LOG, "Show log", move |ctx| open_for_context(&a, ctx))
        .with_shortcut(KeyBinding {
            key: Key::Char('g'),
            ctrl: true,
            alt: false,
            shift: true,
        });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::LOG);
    }
}

/// `git.log` handler: the selection (or cursor item) limits the log; a single file also
/// follows renames.
fn open_for_context(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    let Some(root) = repo_for(ctx).and_then(|l| l.root) else {
        let msg = "Log: not in a git repository".to_string();
        app.set_status(msg.clone());
        return Err(ActionError::Failed(msg));
    };
    let targets: Vec<PathBuf> = ctx
        .targets()
        .into_iter()
        .filter(|t| t.file_name().is_some())
        .collect();
    let (scope, _) = scope_from_targets(&root, &targets);
    let single_file = scope.len() == 1 && targets.len() == 1 && !targets[0].is_dir();
    open_log(app, &root, scope, single_file);
    Ok(())
}

// ------------------------------------------------------------ pure helpers ---

/// Row text for the "Only: ..." toggle.
pub fn scope_label(scope: &[PathBuf]) -> String {
    match scope {
        [] => String::new(),
        [one] => one.display().to_string(),
        [first, rest @ ..] => format!("{} +{}", first.display(), rest.len()),
    }
}

/// `"{n} commits"` style status text.
pub fn status_text(loaded: usize, exhausted: bool, loading: bool) -> String {
    match (loading, exhausted) {
        (true, _) if loaded == 0 => "Loading...".into(),
        (true, _) => format!("{loaded} commits loaded, loading more..."),
        (false, true) => format!("{loaded} commit{}", if loaded == 1 { "" } else { "s" }),
        (false, false) => format!("{loaded} commits loaded (scroll for more)"),
    }
}

fn to_badge(b: &Badge) -> RefBadge {
    RefBadge {
        text: b.text.clone().into(),
        kind: b.kind.code(),
    }
}

fn to_row(c: &Commit) -> CommitRow {
    let refs: Vec<RefBadge> = badges(&c.refs).iter().map(to_badge).collect();
    CommitRow {
        hash: c.short_hash().into(),
        subject: c.subject.clone().into(),
        author: c.author_name.clone().into(),
        date: short_date(&c.author_date).into(),
        refs: ModelRc::from(Rc::new(VecModel::from(refs))),
        selected: false,
        merge: c.is_merge(),
    }
}

fn status_code(letter: char) -> i32 {
    match letter {
        'M' | 'T' => 1,
        'A' => 2,
        'D' => 3,
        'R' | 'C' => 4,
        'U' => 6,
        _ => 0,
    }
}

fn to_change_row(f: &FileChange) -> ChangeRow {
    let path = match &f.file.orig_path {
        Some(old) => format!("{} -> {}", old.display(), f.file.path.display()),
        None => f.file.path.display().to_string(),
    };
    ChangeRow {
        letter: f.letter().to_string().into(),
        status: status_code(f.letter()),
        path: path.into(),
        stats: stats_text(f).into(),
    }
}

/// Totals line over the file list.
pub fn files_summary(files: &[FileChange]) -> String {
    let (a, d) = files.iter().fold((0u64, 0u64), |(a, d), f| {
        (
            a + u64::from(f.added.unwrap_or(0)),
            d + u64::from(f.deleted.unwrap_or(0)),
        )
    });
    format!(
        "{} file{}, +{a} -{d}",
        files.len(),
        if files.len() == 1 { "" } else { "s" }
    )
}

// ----------------------------------------------------------------- session ---

struct State {
    /// What the filter bar asked for (before hash resolution).
    filter: LogFilter,
    /// The filter the pages are loaded with (the hash probe may have narrowed it).
    effective: Option<LogFilter>,
    page: PageState,
    commits: Vec<Commit>,
    sel: RowSelection,
    shown_sel: Vec<usize>,
    task: Option<TaskHandle>,
    files_task: Option<TaskHandle>,
    files_gen: u64,
    files: Vec<FileChange>,
    files_cursor: i32,
    shown: Option<String>,
    jump: Option<String>,
    refs_task: Option<TaskHandle>,
}

struct Session {
    id: u64,
    app: AppHandle,
    win: slint::Weak<GitLogWindow>,
    root: PathBuf,
    scope: Vec<PathBuf>,
    rows: Rc<VecModel<CommitRow>>,
    files: Rc<VecModel<ChangeRow>>,
    picker: RefCell<Option<RefPickerController>>,
    st: RefCell<State>,
    keep_id: Cell<Option<u64>>,
}

thread_local! {
    static OPEN: RefCell<HashMap<u64, Rc<Session>>> = RefCell::new(HashMap::new());
}
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn with_session(id: u64, f: impl FnOnce(&Rc<Session>)) {
    if let Some(s) = OPEN.with(|o| o.borrow().get(&id).cloned()) {
        f(&s);
    }
}

fn on_ui(id: u64, f: impl FnOnce(&Rc<Session>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_session(id, f));
}

/// Run `job` on the worker pool; `done` runs on the UI thread if the window is still open.
fn spawn<T: Send + 'static>(
    s: &Session,
    name: &str,
    job: impl FnOnce(&TaskContext) -> Result<T, String> + Send + 'static,
    done: impl FnOnce(&Rc<Session>, Result<T, String>) + Send + 'static,
) -> TaskHandle {
    let id = s.id;
    s.app.runner.spawn(name, job, move |outcome| {
        let r = match outcome {
            TaskOutcome::Done(r) => r,
            TaskOutcome::Cancelled => return,
            TaskOutcome::Panicked(m) => Err(m),
        };
        on_ui(id, move |s| done(s, r));
    })
}

/// Open the log window of the repository at `root`. `scope` (repository-relative) limits the
/// history to those paths; `follow` follows renames (single file).
pub fn open_log(app: &AppHandle, root: &Path, scope: Vec<PathBuf>, follow: bool) {
    open_session(app, root, scope, follow);
}

/// Open the log of all branches with `hash` selected (the revision graph's "Show in log").
pub fn open_log_at(app: &AppHandle, root: &Path, hash: &str) {
    let Some(win) = crate::theme::themed(GitLogWindow::new())
        .map_err(|e| app.set_status(format!("Cannot open log window: {e}")))
        .ok()
    else {
        return;
    };
    win.set_all_branches(true);
    if let Some(s) = start_session(app, root, Vec::new(), false, win) {
        s.st.borrow_mut().jump = Some(hash.to_string());
    }
}

fn open_session(app: &AppHandle, root: &Path, scope: Vec<PathBuf>, follow: bool) {
    let win = match crate::theme::themed(GitLogWindow::new()) {
        Ok(w) => w,
        Err(e) => {
            app.set_status(format!("Cannot open log window: {e}"));
            return;
        }
    };
    start_session(app, root, scope, follow, win);
}

fn start_session(
    app: &AppHandle,
    root: &Path,
    scope: Vec<PathBuf>,
    follow: bool,
    win: GitLogWindow,
) -> Option<Rc<Session>> {
    let name = root.file_name().map_or_else(
        || root.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    win.set_heading(format!("Log - {name}").into());
    win.set_has_scope(!scope.is_empty());
    win.set_single_file(!scope.is_empty() && follow);
    win.set_scope_text(scope_label(&scope).into());
    win.set_follow(true);
    let rows = Rc::new(VecModel::<CommitRow>::default());
    let files = Rc::new(VecModel::<ChangeRow>::default());
    win.set_rows(ModelRc::from(rows.clone()));
    win.set_files(ModelRc::from(files.clone()));
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let s = Rc::new(Session {
        id,
        app: app.clone(),
        win: win.as_weak(),
        root: root.to_path_buf(),
        scope,
        rows,
        files,
        picker: RefCell::new(None),
        st: RefCell::new(State {
            filter: LogFilter::default(),
            effective: None,
            page: PageState::new(PAGE_SIZE),
            commits: Vec::new(),
            sel: RowSelection::default(),
            shown_sel: Vec::new(),
            task: None,
            files_task: None,
            files_gen: 0,
            files: Vec::new(),
            files_cursor: -1,
            shown: None,
            jump: None,
            refs_task: None,
        }),
        keep_id: Cell::new(None),
    });
    wire(&s, &win);
    OPEN.with(|o| o.borrow_mut().insert(id, Rc::clone(&s)));
    s.keep_id.set(Some(git_keepalive::keep(win.clone_strong())));
    if let Err(e) = win.show() {
        tracing::error!("cannot show log window: {e}");
    }
    load_refs(&s);
    reload(&s);
    Some(s)
}

fn close(s: &Rc<Session>) {
    {
        let mut st = s.st.borrow_mut();
        for t in [st.task.take(), st.files_task.take(), st.refs_task.take()]
            .into_iter()
            .flatten()
        {
            t.cancel();
        }
        st.page.reset();
    }
    if let Some(w) = s.win.upgrade() {
        let _ = w.hide();
    }
    if let Some(k) = s.keep_id.take() {
        git_keepalive::release(k);
    }
    OPEN.with(|o| o.borrow_mut().remove(&s.id));
}

fn wire(s: &Rc<Session>, win: &GitLogWindow) {
    let sid = s.id;
    win.on_close_clicked(move || with_session(sid, close));
    win.on_apply_filter(move || with_session(sid, reload));
    win.on_load_more(move || with_session(sid, load_next));
    win.on_ref_edited(move |t| {
        with_session(sid, |s| {
            if let Some(p) = &*s.picker.borrow() {
                p.type_text(&t);
            }
        })
    });
    win.on_ref_chosen(move |row| {
        with_session(sid, |s| {
            let text = s.picker.borrow().as_ref().and_then(|p| p.choose(row));
            if let (Some(t), Some(w)) = (text, s.win.upgrade()) {
                w.set_ref_text(t.into());
                reload(s);
            }
        })
    });
    win.on_find_clicked(move || {
        with_session(sid, |s| {
            let Some(refs) = s
                .picker
                .borrow()
                .as_ref()
                .map(super::git_commit_search::search_refs)
            else {
                return;
            };
            let id = s.id;
            super::git_commit_search::open_search(&s.app, s.root.clone(), refs, move |hash| {
                with_session(id, |s| {
                    if let Some(p) = &*s.picker.borrow() {
                        p.set_text(&hash);
                    }
                    if let Some(w) = s.win.upgrade() {
                        w.set_ref_text(hash.into());
                        w.set_all_branches(false);
                    }
                    reload(s);
                })
            });
        })
    });
    win.on_row_clicked(move |row, ctrl, shift| {
        with_session(sid, |s| {
            if let Ok(r) = usize::try_from(row) {
                if r < s.st.borrow().commits.len() {
                    s.st.borrow_mut().sel.click(r, ctrl, shift);
                    selection_changed(s);
                }
            }
        })
    });
    win.on_row_double_clicked(move |row| {
        with_session(sid, |s| {
            let c = usize::try_from(row)
                .ok()
                .and_then(|r| s.st.borrow().commits.get(r).cloned());
            if let Some(c) = c {
                let mode = CompareMode::RevVsRev(parent_or_empty(&c), c.hash.clone());
                open_diff(&s.app, &s.root, mode, Vec::new(), None);
            }
        })
    });
    win.on_move_cursor(move |delta, shift| with_session(sid, |s| move_cursor(s, delta, shift)));
    win.on_jump(move |h| with_session(sid, |s| jump_to(s, h.as_str())));
    win.on_file_click(move |i| {
        with_session(sid, |s| {
            s.st.borrow_mut().files_cursor = i;
            if let Some(w) = s.win.upgrade() {
                w.set_files_cursor(i);
            }
        })
    });
    win.on_file_open(move |i| with_session(sid, |s| open_file_diff(s, i)));
    win.on_act(move |a| with_session(sid, |s| act(s, a)));
    win.on_revert_accepted(move || with_session(sid, revert_ok));
    win.on_revert_cancelled({
        let w = win.as_weak();
        move || {
            if let Some(w) = w.upgrade() {
                w.set_revert_visible(false);
            }
        }
    });
    win.on_prompt_cancel(move || {
        with_session(sid, |s| {
            if let Some(w) = s.win.upgrade() {
                w.set_prompt_kind(0);
            }
        })
    });
    win.on_prompt_ok(move || with_session(sid, prompt_ok));
    win.window().on_close_requested(move || {
        with_session(sid, close);
        slint::CloseRequestResponse::HideWindow
    });
}

// ----------------------------------------------------------------- loading ---

fn load_refs(s: &Rc<Session>) {
    let root = s.root.clone();
    let h = spawn(
        s,
        "log-refs",
        move |ctx| read_refs(&GitService::new(), &root, Some(ctx)),
        |s, res| {
            if let Ok((b, t)) = res {
                let p = RefPickerController::new(&b, &t, true);
                if let Some(w) = s.win.upgrade() {
                    w.set_ref_rows(p.rows());
                }
                *s.picker.borrow_mut() = Some(p);
            }
        },
    );
    s.st.borrow_mut().refs_task = Some(h);
}

/// The filter as the window shows it.
fn read_filter(s: &Session, w: &GitLogWindow) -> LogFilter {
    let rev_text = w.get_ref_text().trim().to_string();
    let rev = if w.get_all_branches() {
        RevChoice::All
    } else if rev_text.is_empty() {
        RevChoice::Head
    } else {
        RevChoice::Rev(rev_text)
    };
    let scoped = w.get_has_scope() && !w.get_whole_project();
    LogFilter {
        text: w.get_filter_text().to_string(),
        author: w.get_filter_author().to_string(),
        date_from: w.get_date_from().to_string(),
        date_to: w.get_date_to().to_string(),
        rev,
        first_parent: w.get_first_parent(),
        show_merges: w.get_show_merges(),
        paths: if scoped { s.scope.clone() } else { Vec::new() },
        follow: scoped && w.get_single_file() && w.get_follow(),
        no_walk: false,
    }
}

/// Start over with the filter bar's values.
fn reload(s: &Rc<Session>) {
    let Some(w) = s.win.upgrade() else { return };
    let filter = read_filter(s, &w);
    w.set_filter_error("".into());
    if let Err(e) = filter.query(0, 1) {
        w.set_filter_error(e.into());
        return;
    }
    {
        let mut st = s.st.borrow_mut();
        if let Some(t) = st.task.take() {
            t.cancel();
        }
        st.page.reset();
        st.commits.clear();
        st.sel.clear();
        st.shown_sel.clear();
        st.effective = None;
        st.jump = None;
        st.filter = filter;
    }
    s.rows.set_vec(Vec::new());
    w.set_cursor(-1);
    w.set_sel_count(0);
    w.set_can_compare(false);
    show_detail(s);
    load_next(s);
}

/// Fetch the next page (no-op while one is running or the history has ended).
fn load_next(s: &Rc<Session>) {
    let (req, filter) = {
        let mut st = s.st.borrow_mut();
        let Some(req) = st.page.next_request() else {
            return;
        };
        (
            req,
            st.effective.clone().unwrap_or_else(|| st.filter.clone()),
        )
    };
    update_status(s);
    let root = s.root.clone();
    let first = req.skip == 0;
    let handle = spawn(
        s,
        "log-page",
        move |ctx| {
            let svc = GitService::new();
            let mut filter = filter;
            if first {
                if let Some(probe) = filter.hash_probe().map(str::to_string) {
                    let out = svc
                        .run(&resolve_commit_command(&root, &probe), Some(ctx))
                        .map_err(|e| e.to_string())?;
                    let full = out.stdout_str().trim().to_string();
                    if out.success() && !full.is_empty() {
                        filter = filter.for_hash(&full);
                    }
                }
            }
            let cmd = filter.command(&root, req.skip, req.limit)?;
            let out = svc
                .run_checked(&cmd, Some(ctx))
                .map_err(|e| e.to_string())?;
            Ok((filter, parse_log(&out.stdout)))
        },
        move |s, res| match res {
            Ok((filter, commits)) => page_loaded(s, req.generation, filter, commits),
            Err(e) => {
                if !s.st.borrow_mut().page.failed(req.generation) {
                    return;
                }
                if let Some(w) = s.win.upgrade() {
                    w.set_filter_error(
                        format!("git log failed: {}", e.lines().next().unwrap_or("")).into(),
                    );
                }
                update_status(s);
            }
        },
    );
    s.st.borrow_mut().task = Some(handle);
}

fn page_loaded(s: &Rc<Session>, generation: u64, filter: LogFilter, commits: Vec<Commit>) {
    {
        let mut st = s.st.borrow_mut();
        if !st.page.received(generation, commits.len()) {
            return;
        }
        if st.effective.is_none() {
            st.effective = Some(filter);
        }
    }
    let first = s.rows.row_count() == 0;
    s.rows.extend(commits.iter().map(to_row));
    s.st.borrow_mut().commits.extend(commits);
    if first && s.rows.row_count() > 0 {
        s.st.borrow_mut().sel.select_only(0);
        selection_changed(s);
    }
    // a pending "jump to parent" keeps paging until the commit shows up
    let jump = s.st.borrow().jump.clone();
    if let Some(h) = jump {
        jump_to(s, &h);
    }
    update_status(s);
}

fn update_status(s: &Session) {
    let st = s.st.borrow();
    let text = status_text(
        st.page.loaded(),
        st.page.is_exhausted(),
        st.page.is_loading(),
    );
    if let Some(w) = s.win.upgrade() {
        w.set_status(text.into());
        w.set_loading(st.page.is_loading());
    }
}

// --------------------------------------------------------------- selection ---

/// Push selection flags to the rows that changed and refresh the detail.
fn selection_changed(s: &Rc<Session>) {
    let (old, new, cursor, count, compare) = {
        let mut st = s.st.borrow_mut();
        let new = st.sel.rows();
        let old = std::mem::replace(&mut st.shown_sel, new.clone());
        (old, new, st.sel.cursor(), st.sel.len(), st.sel.len() == 2)
    };
    let mut touched = old;
    touched.extend(new.iter().copied());
    touched.sort_unstable();
    touched.dedup();
    for i in touched {
        if let Some(mut row) = s.rows.row_data(i) {
            let want = new.binary_search(&i).is_ok();
            if row.selected != want {
                row.selected = want;
                s.rows.set_row_data(i, row);
            }
        }
    }
    if let Some(w) = s.win.upgrade() {
        w.set_cursor(cursor.and_then(|c| i32::try_from(c).ok()).unwrap_or(-1));
        w.set_sel_count(i32::try_from(count).unwrap_or(0));
        w.set_can_compare(compare);
    }
    show_detail(s);
}

fn move_cursor(s: &Rc<Session>, delta: i32, shift: bool) {
    let (len, cur) = {
        let st = s.st.borrow();
        (st.commits.len(), st.sel.cursor())
    };
    if len == 0 {
        return;
    }
    let cur = cur.unwrap_or(0) as i64;
    let next = (cur + i64::from(delta)).clamp(0, len as i64 - 1) as usize;
    s.st.borrow_mut().sel.click(next, false, shift);
    selection_changed(s);
    if next + 5 >= len {
        load_next(s);
    }
}

fn jump_to(s: &Rc<Session>, hash: &str) {
    let pos = s.st.borrow().commits.iter().position(|c| c.hash == hash);
    if let Some(i) = pos {
        {
            let mut st = s.st.borrow_mut();
            st.jump = None;
            st.sel.select_only(i);
        }
        selection_changed(s);
        return;
    }
    let exhausted = s.st.borrow().page.is_exhausted();
    if exhausted {
        s.st.borrow_mut().jump = None;
        s.app
            .set_status("That commit is not in the current (filtered) list");
    } else {
        s.st.borrow_mut().jump = Some(hash.to_string());
        load_next(s);
    }
}

/// The commit the detail pane and the single-commit actions refer to.
fn primary(s: &Session) -> Option<Commit> {
    let st = s.st.borrow();
    st.sel.primary().and_then(|i| st.commits.get(i).cloned())
}

fn selected_commits(s: &Session) -> Vec<Commit> {
    let st = s.st.borrow();
    st.sel
        .rows()
        .into_iter()
        .filter_map(|i| st.commits.get(i).cloned())
        .collect()
}

fn show_detail(s: &Rc<Session>) {
    let Some(w) = s.win.upgrade() else { return };
    let Some(c) = primary(s) else {
        w.set_d_has(false);
        s.files.set_vec(Vec::new());
        w.set_files_summary("".into());
        let mut st = s.st.borrow_mut();
        st.shown = None;
        st.files.clear();
        if let Some(t) = st.files_task.take() {
            t.cancel();
        }
        return;
    };
    if s.st.borrow().shown.as_deref() == Some(c.hash.as_str()) {
        return;
    }
    s.st.borrow_mut().shown = Some(c.hash.clone());
    w.set_d_has(true);
    w.set_d_hash(c.hash.clone().into());
    w.set_d_author(format!("{} <{}>", c.author_name, c.author_email).into());
    w.set_d_committer(format!("{} <{}>", c.committer_name, c.committer_email).into());
    w.set_d_dates(
        format!(
            "Authored {}   Committed {}",
            short_date(&c.author_date),
            format_unix(c.committer_time)
        )
        .into(),
    );
    let parents: Vec<ParentLink> = c
        .parents
        .iter()
        .map(|p| ParentLink {
            short: p[..p.len().min(7)].into(),
            hash: p.clone().into(),
        })
        .collect();
    w.set_d_parents(ModelRc::from(Rc::new(VecModel::from(parents))));
    let refs: Vec<RefBadge> = badges(&c.refs).iter().map(to_badge).collect();
    w.set_d_refs(ModelRc::from(Rc::new(VecModel::from(refs))));
    let msg = if c.body.is_empty() {
        c.subject.clone()
    } else {
        format!("{}\n\n{}", c.subject, c.body)
    };
    w.set_d_message(msg.into());
    load_files(s, &c);
}

/// `2024-03-31 12:34` (UTC) from unix seconds.
fn format_unix(t: i64) -> String {
    let secs = t.max(0) as u64;
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
    format!("{} UTC", crate::widgets::table::format_date(when, 0))
}

fn load_files(s: &Rc<Session>, c: &Commit) {
    let gen = {
        let mut st = s.st.borrow_mut();
        if let Some(t) = st.files_task.take() {
            t.cancel();
        }
        st.files_gen += 1;
        st.files_cursor = -1;
        st.files_gen
    };
    s.files.set_vec(Vec::new());
    if let Some(w) = s.win.upgrade() {
        w.set_files_loading(true);
        w.set_files_cursor(-1);
        w.set_files_summary("".into());
    }
    let (root, hash) = (s.root.clone(), c.hash.clone());
    let h = spawn(
        s,
        "log-files",
        move |ctx| {
            let svc = GitService::new();
            let (ns, st) = file_list_commands(&root, &hash);
            let ns = svc.run_checked(&ns, Some(ctx)).map_err(|e| e.to_string())?;
            let st = svc.run_checked(&st, Some(ctx)).map_err(|e| e.to_string())?;
            Ok(parse_file_list(&ns.stdout, &st.stdout))
        },
        move |s, res| {
            if s.st.borrow().files_gen != gen {
                return;
            }
            let Some(w) = s.win.upgrade() else { return };
            w.set_files_loading(false);
            match res {
                Ok(files) => {
                    s.files
                        .set_vec(files.iter().map(to_change_row).collect::<Vec<_>>());
                    w.set_files_summary(files_summary(&files).into());
                    s.st.borrow_mut().files = files;
                }
                Err(e) => {
                    w.set_files_summary(format!("error: {}", e.lines().next().unwrap_or("")).into())
                }
            }
        },
    );
    s.st.borrow_mut().files_task = Some(h);
}

fn open_file_diff(s: &Rc<Session>, i: i32) {
    let (Some(c), Some(f)) = (primary(s), {
        let st = s.st.borrow();
        usize::try_from(i)
            .ok()
            .and_then(|i| st.files.get(i).cloned())
    }) else {
        return;
    };
    let mut scope = vec![f.file.path.clone()];
    scope.extend(f.file.orig_path.clone());
    let mode = CompareMode::RevVsRev(parent_or_empty(&c), c.hash);
    open_diff(&s.app, &s.root, mode, scope, Some(f.file.path));
}

// ----------------------------------------------------------------- actions ---

fn act(s: &Rc<Session>, action: i32) {
    let commits = selected_commits(s);
    let Some(one) = primary(s) else { return };
    match action {
        0 => {
            let text = commits
                .iter()
                .map(|c| c.hash.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(w) = s.win.upgrade() {
                w.invoke_copy_to_clipboard(text.into());
            }
            s.app.set_status(format!(
                "Copied {} commit hash{}",
                commits.len(),
                if commits.len() == 1 { "" } else { "es" }
            ));
        }
        1 | 2 | 6 => open_prompt(s, action, &one),
        3 => {
            let (cmd, label) = match local_branches(&one).as_slice() {
                [b] => (
                    branch::switch(&s.root, b),
                    format!("Switch to branch '{b}'"),
                ),
                _ => (
                    branch::switch_detached(&s.root, &one.hash),
                    format!("Check out {} (detached HEAD)", one.short_hash()),
                ),
            };
            run_steps(s, "Switch/Checkout", vec![GitStep::new(cmd).label(label)]);
        }
        4 => {
            // Confirmation first; `revert_ok` runs the commands.
            let targets = revert_targets(&commits);
            if let Some(w) = s.win.upgrade() {
                w.set_revert_title(revert_confirm_title(&targets).into());
                w.set_revert_text(revert_confirm_text(&targets).into());
                w.set_revert_no_commit(false);
                w.set_revert_visible(true);
            }
        }
        5 => {
            // oldest first: the list is newest first
            let steps = commits
                .iter()
                .rev()
                .map(|c| {
                    GitStep::new(cherry_pick_command(&s.root, c)).label(format!(
                        "Cherry-pick {} {}",
                        c.short_hash(),
                        c.subject
                    ))
                })
                .collect();
            run_steps(s, "Cherry-pick", steps);
        }
        7 => compare_selected(s, &commits),
        _ => {}
    }
}

/// The selected commits as revert targets (the list is newest first, as git needs when
/// reverting a series).
fn revert_targets(commits: &[Commit]) -> Vec<RevertTarget> {
    commits
        .iter()
        .map(|c| RevertTarget {
            hash: c.hash.clone(),
            subject: c.subject.clone(),
            is_merge: c.is_merge(),
        })
        .collect()
}

fn revert_ok(s: &Rc<Session>) {
    let Some(w) = s.win.upgrade() else { return };
    w.set_revert_visible(false);
    let no_commit = w.get_revert_no_commit();
    let commits = selected_commits(s);
    let targets = revert_targets(&commits);
    match revert_commands(&s.root, &targets, no_commit) {
        Ok(cmds) => {
            let per_commit = !(no_commit && targets.len() > 1);
            let steps = cmds
                .into_iter()
                .enumerate()
                .map(|(i, cmd)| {
                    let label = match targets.get(i).filter(|_| per_commit) {
                        Some(t) => format!("Revert {}", t.short_hash()),
                        None => format!("Revert {} commits (stage changes)", targets.len()),
                    };
                    GitStep::new(cmd).label(label)
                })
                .collect();
            run_steps(s, "Revert", steps);
        }
        Err(e) => s.app.set_status(format!("Revert: {e}")),
    }
}

fn compare_selected(s: &Rc<Session>, commits: &[Commit]) {
    if let [newer, older] = commits {
        // list order is newest first, so the lower row is the older commit
        let mode = CompareMode::RevVsRev(older.hash.clone(), newer.hash.clone());
        open_diff(&s.app, &s.root, mode, Vec::new(), None);
    } else {
        s.app.set_status("Select exactly two commits to compare");
    }
}

fn open_prompt(s: &Rc<Session>, action: i32, c: &Commit) {
    let Some(w) = s.win.upgrade() else { return };
    let (kind, title) = match action {
        1 => (1, format!("New branch at {}:", c.short_hash())),
        2 => (2, format!("New tag at {}:", c.short_hash())),
        _ => (3, format!("Reset current branch to {}:", c.short_hash())),
    };
    w.set_prompt_title(title.into());
    w.set_prompt_name("".into());
    w.set_prompt_message("".into());
    w.set_prompt_confirm("".into());
    w.set_prompt_error("".into());
    w.set_prompt_mode(1);
    w.set_prompt_flag(false);
    w.set_prompt_kind(kind);
}

fn prompt_ok(s: &Rc<Session>) {
    let Some(w) = s.win.upgrade() else { return };
    let Some(c) = primary(s) else { return };
    let fail = |m: String| w.set_prompt_error(m.into());
    let name = w.get_prompt_name().trim().to_string();
    let (title, steps) = match w.get_prompt_kind() {
        1 => {
            let spec = CreateBranch {
                name,
                start: Some(c.hash.clone()),
                start_kind: None,
                track: false,
                switch: w.get_prompt_flag(),
            };
            match create_branch_steps(&s.root, &spec) {
                Ok(steps) => ("Create branch", steps),
                Err(e) => return fail(e),
            }
        }
        2 => {
            let msg = w.get_prompt_message().trim().to_string();
            let spec = CreateTag {
                name: name.clone(),
                rev: Some(c.hash.clone()),
                message: (!msg.is_empty()).then_some(msg),
                force: false,
            };
            match create_tag_command(&s.root, &spec) {
                Ok(cmd) => (
                    "Create tag",
                    vec![GitStep::new(cmd).label(format!("Create tag '{name}'"))],
                ),
                Err(e) => return fail(e),
            }
        }
        3 => {
            let mode = ResetMode::from_index(w.get_prompt_mode());
            if mode == ResetMode::Hard && !hard_reset_confirmed(w.get_prompt_confirm().as_str()) {
                return fail(format!(
                    "A hard reset discards uncommitted work: type {HARD_RESET_CONFIRMATION} to confirm"
                ));
            }
            match reset_command(&s.root, mode, &c.hash) {
                Ok(cmd) => (
                    "Reset",
                    vec![GitStep::new(cmd).label(format!(
                        "Reset current branch to {} ({})",
                        c.short_hash(),
                        mode.flag()
                    ))],
                ),
                Err(e) => return fail(e.to_string()),
            }
        }
        _ => return,
    };
    w.set_prompt_kind(0);
    run_steps(s, title, steps);
}

/// Run git steps in the progress window; afterwards report, refresh panes and reload the log.
fn run_steps(s: &Rc<Session>, title: &'static str, steps: Vec<GitStep>) {
    if steps.is_empty() {
        return;
    }
    let (app, sid, root) = (s.app.clone(), s.id, s.root.clone());
    if let Some(w) = s.win.upgrade() {
        w.set_busy(true);
    }
    GitProgressWindow::run(&s.app, title, steps, move |result: RunResult| {
        match &result.status {
            RunStatus::Failed { .. } if matches!(title, "Cherry-pick" | "Revert") => {
                app.set_status(conflict_hint(title, &result.log));
                super::git_conflicts::open_after_conflict(&app, &root, &result.log);
            }
            _ => report_run(&app, title, &result),
        }
        app.refresh_panes();
        on_ui(sid, |s| {
            if let Some(w) = s.win.upgrade() {
                w.set_busy(false);
            }
            reload(s);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::SharedString;
    use turtlegit_core::git::log::ChangeStatus;
    use turtlegit_core::git::log::ChangedFile;

    #[test]
    fn labels_and_status_text() {
        assert_eq!(scope_label(&[]), "");
        assert_eq!(scope_label(&[PathBuf::from("src/a.rs")]), "src/a.rs");
        assert_eq!(
            scope_label(&[PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c")]),
            "a +2"
        );
        assert_eq!(status_text(0, false, true), "Loading...");
        assert_eq!(
            status_text(400, false, true),
            "400 commits loaded, loading more..."
        );
        assert_eq!(status_text(1, true, false), "1 commit");
        assert_eq!(status_text(3000, true, false), "3000 commits");
        assert!(status_text(400, false, false).contains("scroll"));
    }

    #[test]
    fn file_rows_and_summary() {
        let f = |status, path: &str, old: Option<&str>, a, d| FileChange {
            file: ChangedFile {
                status,
                score: None,
                path: PathBuf::from(path),
                orig_path: old.map(PathBuf::from),
            },
            added: a,
            deleted: d,
        };
        let files = vec![
            f(ChangeStatus::Modified, "a.rs", None, Some(3), Some(1)),
            f(
                ChangeStatus::Renamed,
                "n.rs",
                Some("o.rs"),
                Some(0),
                Some(0),
            ),
            f(ChangeStatus::Added, "img.png", None, None, None),
        ];
        assert_eq!(files_summary(&files), "3 files, +3 -1");
        let rows: Vec<ChangeRow> = files.iter().map(to_change_row).collect();
        assert_eq!(rows[1].path, SharedString::from("o.rs -> n.rs"));
        assert_eq!(rows[1].status, 4);
        assert_eq!(rows[2].stats, SharedString::from("binary"));
        assert_eq!(status_code('D'), 3);
    }
}
