//! Diff window (step 2.9): action `git.diff` (Ctrl+Alt+D) and the generic `file.compare`
//! (Ctrl+Shift+D, no git needed; also in the context menu when a pair can be resolved).
//!
//! One window (`ui/dialogs/git_diff.slint`): a mode bar (working tree vs HEAD / index,
//! index vs HEAD, HEAD vs revision, revision vs revision with two `RefPicker`s), a read-only
//! `FileList` of the changed files (filter box), and the shared `DiffView` with next/previous
//! change, side-by-side/unified, context folding and ignore-whitespace toggles.
//! All git reads run on `app.runner`; closing the window cancels them. The model (modes,
//! changes, content loading, size caps, patches) lives in `turtlegit_core::git::difftool`.
//!
//! Entry points for other features: [`open_diff`] and [`open_compare_files`].

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding, PaneSide,
};
use turtlegit_core::external::edit_file;
use turtlegit_core::git::difftool::{
    self, Change, ChangeKind, CompareMode, DiffRunner, Loaded, MAX_BYTES,
};
use turtlegit_core::git::filelist::{FileItem, FileListState};
use turtlegit_core::git::revert::read_refs;
use turtlegit_core::git::status::FileStatus;
use turtlegit_core::git::GitService;
use turtlegit_core::menu::{
    ContextMenuProvider, ContextMenuRegistry, MenuContext, MenuEntry, MenuTarget,
};
use turtlegit_core::tasks::{TaskContext, TaskHandle, TaskOutcome};
use turtlegit_core::textdiff::DiffOptions;

use super::git_actions as ids;
use super::git_commit_search::open_search;
use super::git_common::repo_for;
use super::git_keepalive;
use crate::app::AppHandle;
use crate::widgets::diffview::{DiffViewModel, DEFAULT_CONTEXT};
use crate::widgets::filelist::FileListController;
use crate::widgets::refpicker::RefPickerController;
use crate::GitDiffWindow;

pub const COMPARE: ActionId = ActionId("file.compare");

const MODE_NAMES: [&str; 5] = [
    "Working tree vs HEAD",
    "Working tree vs index",
    "Index vs HEAD",
    "HEAD vs revision",
    "Revision vs revision",
];

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, menus: &mut ContextMenuRegistry) {
    let a = app.clone();
    let diff = Action::new(ids::DIFF, "Diff", move |ctx| open_for_context(&a, ctx)).with_shortcut(
        KeyBinding {
            key: Key::Char('d'),
            ctrl: true,
            alt: false,
            shift: true,
        },
    );
    let a = app.clone();
    let compare = Action::new(COMPARE, "Compare files", move |ctx| {
        match compare_pair(ctx) {
            Ok((old, new)) => {
                open_compare_files(&a, &old, &new);
                Ok(())
            }
            Err(e) => {
                a.set_status(e.clone());
                Err(ActionError::Failed(e))
            }
        }
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('x'),
        ctrl: true,
        alt: false,
        shift: true,
    })
    .enabled_when(|ctx| {
        ctx.marked.len() >= 2
            || (!ctx.targets().is_empty() && !ctx.other_cwd.as_os_str().is_empty())
    });
    for act in [diff, compare] {
        let id = act.id;
        if let Err(e) = actions.register(act) {
            tracing::warn!("cannot register {id}: {e}");
        }
    }
    menus.add(Box::new(CompareMenu));
}

/// "Compare files" entry (after the core file entries, before the git submenu).
struct CompareMenu;

impl ContextMenuProvider for CompareMenu {
    fn name(&self) -> &str {
        "compare"
    }
    fn priority(&self) -> i32 {
        12
    }
    fn entries(&self, ctx: &MenuContext) -> Vec<MenuEntry> {
        if ctx.target == MenuTarget::Selection && compare_pair(&ctx.action).is_ok() {
            vec![MenuEntry::item("Compare files", COMPARE)]
        } else {
            Vec::new()
        }
    }
}

// ------------------------------------------------------------ pure helpers ---

/// The two files `file.compare` works on: two marked files (in marked order), or the single
/// target against the file with the same name in the other pane (left pane's file is "old").
pub fn compare_pair(ctx: &ActionContext) -> Result<(PathBuf, PathBuf), String> {
    let is_file = |p: &Path| p.is_file();
    if ctx.marked.len() > 2 {
        return Err("Mark exactly two files to compare.".into());
    }
    if ctx.marked.len() == 2 {
        return match (&ctx.marked[0], &ctx.marked[1]) {
            (a, b) if is_file(a) && is_file(b) => Ok((a.clone(), b.clone())),
            _ => Err("Only files can be compared (not folders).".into()),
        };
    }
    let mine = ctx
        .targets()
        .into_iter()
        .next()
        .ok_or("Select a file to compare.")?;
    if !is_file(&mine) {
        return Err("Only files can be compared (not folders).".into());
    }
    let name = mine.file_name().ok_or("Select a file to compare.")?;
    if ctx.other_cwd.as_os_str().is_empty() {
        return Err("Mark two files to compare.".into());
    }
    let other = ctx.other_cwd.join(name);
    if !is_file(&other) {
        return Err(format!(
            "The other pane has no file named {}; mark two files to compare.",
            name.to_string_lossy()
        ));
    }
    Ok(match ctx.active_pane {
        PaneSide::Left => (mine, other),
        PaneSide::Right => (other, mine),
    })
}

/// Repository-relative scope and preselected file from the action targets.
pub fn scope_from_targets(root: &Path, targets: &[PathBuf]) -> (Vec<PathBuf>, Option<PathBuf>) {
    let rels: Vec<PathBuf> = targets
        .iter()
        .filter_map(|t| t.strip_prefix(root).ok().map(Path::to_path_buf))
        .collect();
    if rels.iter().any(|r| r.as_os_str().is_empty()) {
        return (Vec::new(), None); // the repository root itself: everything
    }
    let select = (targets.len() == 1 && !targets[0].is_dir())
        .then(|| rels.first().cloned())
        .flatten();
    (rels, select)
}

/// Comparison mode from the combo index and the picker values.
pub fn mode_from_ui(
    index: i32,
    a: Option<String>,
    b: Option<String>,
) -> Result<CompareMode, String> {
    let need = |v: Option<String>| v.ok_or_else(|| "Please choose a revision.".to_string());
    let mode = match index {
        0 => CompareMode::WorktreeVsHead,
        1 => CompareMode::WorktreeVsIndex,
        2 => CompareMode::IndexVsHead,
        3 => CompareMode::HeadVsRev(need(b)?),
        4 => CompareMode::RevVsRev(need(a)?, need(b)?),
        _ => return Err("Unknown comparison.".into()),
    };
    mode.validate()?;
    Ok(mode)
}

/// Combo index of a mode.
pub fn mode_index(mode: &CompareMode) -> i32 {
    match mode {
        CompareMode::WorktreeVsHead => 0,
        CompareMode::WorktreeVsIndex => 1,
        CompareMode::IndexVsHead => 2,
        CompareMode::HeadVsRev(_) => 3,
        CompareMode::RevVsRev(..) => 4,
    }
}

fn file_status(k: ChangeKind) -> FileStatus {
    match k {
        ChangeKind::Modified | ChangeKind::TypeChanged => FileStatus::Modified,
        ChangeKind::Added => FileStatus::Added,
        ChangeKind::Deleted => FileStatus::Deleted,
        ChangeKind::Renamed | ChangeKind::Copied => FileStatus::Renamed,
        ChangeKind::Untracked => FileStatus::Untracked,
        ChangeKind::Unmerged => FileStatus::Conflicted,
    }
}

/// File list content for the changes (nothing checked).
pub fn list_state(changes: &[Change]) -> FileListState {
    FileListState::from_items(
        changes
            .iter()
            .map(|c| FileItem {
                path: c.path.clone(),
                orig_path: c.old_path.clone(),
                status: file_status(c.kind),
                staged: false,
                unstaged: false,
                checked: false,
            })
            .collect(),
    )
}

/// Text under the diff for non-text content; `(note, can_load_anyway)`.
pub fn note_for(loaded: &Loaded) -> Option<(String, bool)> {
    match loaded {
        Loaded::Binary { old_size, new_size } => {
            Some((difftool::binary_note(*old_size, *new_size), false))
        }
        Loaded::TooLarge { old_size, new_size } => {
            Some((difftool::too_large_note(*old_size, *new_size), true))
        }
        Loaded::Text { .. } => None,
    }
}

// ----------------------------------------------------------------- session ---

#[derive(Clone)]
enum Kind {
    Git { root: PathBuf },
    Files { old: PathBuf, new: PathBuf },
}

struct State {
    mode: CompareMode,
    scope: Vec<PathBuf>,
    select: Option<PathBuf>,
    changes: HashMap<PathBuf, Change>,
    current: Option<PathBuf>,
    vm: Option<DiffViewModel>,
    texts: Option<(String, String)>,
    info: String,
    ws: bool,
    fold: bool,
    unified: bool,
    list_task: Option<TaskHandle>,
    file_task: Option<TaskHandle>,
    list_gen: u64,
    file_gen: u64,
    refs_ready: bool,
}

struct Session {
    id: u64,
    app: AppHandle,
    win: slint::Weak<GitDiffWindow>,
    kind: Kind,
    files: FileListController,
    pickers: RefCell<Option<(RefPickerController, RefPickerController)>>,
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

/// `git.diff` handler.
fn open_for_context(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    let Some(root) = repo_for(ctx).and_then(|l| l.root) else {
        let msg = "Diff: not in a git repository".to_string();
        app.set_status(msg.clone());
        return Err(ActionError::Failed(msg));
    };
    let (scope, select) = scope_from_targets(&root, &ctx.targets());
    open_diff(app, &root, CompareMode::WorktreeVsHead, scope, select);
    Ok(())
}

/// Open the diff window for a repository. `scope` limits the file list to those
/// repository-relative paths (empty = all); `select` is the file to show first.
pub fn open_diff(
    app: &AppHandle,
    root: &Path,
    mode: CompareMode,
    scope: Vec<PathBuf>,
    select: Option<PathBuf>,
) {
    let kind = Kind::Git {
        root: root.to_path_buf(),
    };
    let heading = format!(
        "Diff - {}",
        root.file_name().map_or_else(
            || root.display().to_string(),
            |n| n.to_string_lossy().into_owned()
        )
    );
    if let Some(s) = create(app, kind, heading, mode, scope, select) {
        refresh_list(&s);
    }
}

/// Compare two plain files in the diff window (no git).
pub fn open_compare_files(app: &AppHandle, old: &Path, new: &Path) {
    let name = |p: &Path| {
        p.file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    };
    let heading = format!("Compare - {} / {}", name(old), name(new));
    let kind = Kind::Files {
        old: old.to_path_buf(),
        new: new.to_path_buf(),
    };
    if let Some(s) = create(
        app,
        kind,
        heading,
        CompareMode::WorktreeVsHead,
        vec![],
        None,
    ) {
        load_current(&s, Some(MAX_BYTES));
    }
}

fn create(
    app: &AppHandle,
    kind: Kind,
    heading: String,
    mode: CompareMode,
    scope: Vec<PathBuf>,
    select: Option<PathBuf>,
) -> Option<Rc<Session>> {
    let win = match crate::theme::themed(GitDiffWindow::new()) {
        Ok(w) => w,
        Err(e) => {
            app.set_status(format!("Cannot open diff window: {e}"));
            return None;
        }
    };
    let git = matches!(kind, Kind::Git { .. });
    win.set_heading(heading.into());
    win.set_git_mode(git);
    if let Kind::Files { old, new } = &kind {
        win.set_header(format!("{}  ->  {}", old.display(), new.display()).into());
    }
    win.set_show_files(git);
    win.set_has_file(!git);
    win.set_mode_names(ModelRc::from(Rc::new(VecModel::from(
        MODE_NAMES
            .iter()
            .map(|s| SharedString::from(*s))
            .collect::<Vec<_>>(),
    ))));
    win.set_mode_index(mode_index(&mode));
    win.set_patch_path(suggested_patch_path().to_string_lossy().as_ref().into());
    let files = FileListController::new();
    win.set_files(files.rows());
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let s = Rc::new(Session {
        id,
        app: app.clone(),
        win: win.as_weak(),
        kind,
        files: files.clone(),
        pickers: RefCell::new(None),
        st: RefCell::new(State {
            mode,
            scope,
            select,
            changes: HashMap::new(),
            current: None,
            vm: None,
            texts: None,
            info: String::new(),
            ws: false,
            fold: true,
            unified: false,
            list_task: None,
            file_task: None,
            list_gen: 0,
            file_gen: 0,
            refs_ready: false,
        }),
        keep_id: Cell::new(None),
    });
    wire(&s, &win);
    OPEN.with(|o| o.borrow_mut().insert(id, Rc::clone(&s)));
    s.keep_id.set(Some(git_keepalive::keep(win.clone_strong())));
    if let Err(e) = win.show() {
        tracing::error!("cannot show diff window: {e}");
    }
    Some(s)
}

fn close(s: &Rc<Session>) {
    {
        let mut st = s.st.borrow_mut();
        for t in [st.list_task.take(), st.file_task.take()]
            .into_iter()
            .flatten()
        {
            t.cancel();
        }
    }
    if let Some(w) = s.win.upgrade() {
        let _ = w.hide();
    }
    if let Some(k) = s.keep_id.take() {
        git_keepalive::release(k);
    }
    OPEN.with(|o| o.borrow_mut().remove(&s.id));
}

fn wire(s: &Rc<Session>, win: &GitDiffWindow) {
    // file list
    {
        let (files, w) = (s.files.clone(), win.as_weak());
        let sync = move || {
            if let Some(d) = w.upgrade() {
                d.set_file_counts(files.counts_text().into());
                d.set_file_cursor(files.cursor());
            }
        };
        s.files.on_change(sync);
    }
    let sid = s.id;
    win.on_file_click(move |row| {
        with_session(sid, |s| {
            s.files.row_clicked(row);
            show_cursor_file(s);
        })
    });
    win.on_file_move(move |d| {
        with_session(sid, |s| {
            s.files.move_cursor(d);
            show_cursor_file(s);
        })
    });
    win.on_file_filter(move |t| {
        with_session(sid, |s| {
            s.files.filter_edited(&t);
            show_cursor_file(s);
        })
    });
    win.on_mode_selected(move |i| {
        with_session(sid, |s| {
            if i < 3 {
                compare_clicked(s);
            } else {
                // The shown result belongs to the previous mode: drop it until Compare runs.
                clear_results(s);
                s.app
                    .set_status("Choose the revision(s), then press Compare.");
            }
        })
    });
    win.on_compare_clicked(move || with_session(sid, compare_clicked));
    // pickers
    win.on_ref_a_edited(move |t| {
        with_session(sid, |s| {
            if let Some((a, _)) = &*s.pickers.borrow() {
                a.type_text(&t);
            }
        })
    });
    win.on_ref_b_edited(move |t| {
        with_session(sid, |s| {
            if let Some((_, b)) = &*s.pickers.borrow() {
                b.type_text(&t);
            }
        })
    });
    win.on_ref_a_chosen(move |row| {
        with_session(sid, |s| {
            let text = s.pickers.borrow().as_ref().and_then(|(a, _)| a.choose(row));
            if let (Some(t), Some(w)) = (text, s.win.upgrade()) {
                w.set_ref_a_text(t.into());
            }
        })
    });
    win.on_ref_b_chosen(move |row| {
        with_session(sid, |s| {
            let text = s.pickers.borrow().as_ref().and_then(|(_, b)| b.choose(row));
            if let (Some(t), Some(w)) = (text, s.win.upgrade()) {
                w.set_ref_b_text(t.into());
            }
        })
    });
    win.on_find_a_clicked(move || find_commit(sid, true));
    win.on_find_b_clicked(move || find_commit(sid, false));
    // view
    win.on_fold_clicked(move |row| {
        with_session(sid, |s| {
            let vm = s.st.borrow().vm.clone();
            if let Some(vm) = vm {
                vm.expand_fold(row as usize);
                push_view(s);
            }
        })
    });
    win.on_selection_text(move |a, b, side| {
        let vm = OPEN.with(|o| o.borrow().get(&sid).and_then(|s| s.st.borrow().vm.clone()));
        vm.map(|vm| vm.selection_text(a as usize, b as usize, side).into())
            .unwrap_or_default()
    });
    win.on_unified_toggled(move |u| {
        with_session(sid, |s| {
            let vm = {
                let mut st = s.st.borrow_mut();
                st.unified = u;
                st.vm.clone()
            };
            if let Some(vm) = vm {
                vm.set_unified(u);
                push_view(s);
            }
        })
    });
    win.on_fold_toggled(move |on| {
        with_session(sid, |s| {
            let vm = {
                let mut st = s.st.borrow_mut();
                st.fold = on;
                st.vm.clone()
            };
            if let Some(vm) = vm {
                vm.set_context(on.then_some(DEFAULT_CONTEXT));
                push_view(s);
            }
        })
    });
    win.on_ws_toggled(move |on| {
        with_session(sid, |s| {
            s.st.borrow_mut().ws = on;
            rebuild_view(s);
        })
    });
    win.on_load_anyway(move || with_session(sid, |s| load_current(s, None)));
    win.on_copy_diff(move || with_session(sid, copy_diff));
    win.on_save_patch(move |p| with_session(sid, |s| save_patch(s, &p)));
    win.on_edit_file(move || with_session(sid, edit_current));
    win.on_close_clicked(move || with_session(sid, close));
    win.window().on_close_requested(move || {
        with_session(sid, close);
        slint::CloseRequestResponse::HideWindow
    });
}

// ------------------------------------------------------------ list loading ---

fn root_of(s: &Session) -> Option<PathBuf> {
    match &s.kind {
        Kind::Git { root } => Some(root.clone()),
        Kind::Files { .. } => None,
    }
}

fn set_note(s: &Session, note: &str, can_load: bool) {
    if let Some(w) = s.win.upgrade() {
        w.set_note(note.into());
        w.set_can_load_anyway(can_load);
    }
}

fn compare_clicked(s: &Rc<Session>) {
    let (a, b) = s
        .pickers
        .borrow()
        .as_ref()
        .map(|(a, b)| (a.value(), b.value()))
        .unwrap_or((None, None));
    let Some(w) = s.win.upgrade() else { return };
    match mode_from_ui(w.get_mode_index(), a, b) {
        Ok(mode) => {
            s.st.borrow_mut().mode = mode;
            s.st.borrow_mut().select = None;
            refresh_list(s);
        }
        Err(e) => {
            clear_view(s);
            set_note(s, &e, false);
        }
    }
}

/// Forget the shown comparison (list, lines, header, summary), e.g. when the compare mode
/// changes to one that needs the revisions chosen and Compare pressed first. A running load is
/// cancelled and its late result discarded.
fn clear_results(s: &Rc<Session>) {
    {
        let mut st = s.st.borrow_mut();
        if let Some(t) = st.list_task.take() {
            t.cancel();
        }
        if let Some(t) = st.file_task.take() {
            t.cancel();
        }
        st.list_gen += 1;
        st.file_gen += 1;
        st.changes.clear();
    }
    s.files.set_state(FileListState::default());
    clear_view(s);
    if let Some(w) = s.win.upgrade() {
        w.set_loading(false);
        w.set_header("".into());
        w.set_note("".into());
        w.set_can_load_anyway(false);
    }
}

fn clear_view(s: &Session) {
    let mut st = s.st.borrow_mut();
    st.vm = None;
    st.texts = None;
    st.current = None;
    st.info.clear();
    drop(st);
    if let Some(w) = s.win.upgrade() {
        w.set_lines(ModelRc::default());
        w.set_summary("".into());
        w.set_info("".into());
        w.set_has_file(false);
    }
}

fn refresh_list(s: &Rc<Session>) {
    let Some(root) = root_of(s) else { return };
    let (mode, scope, want_refs, gen) = {
        let mut st = s.st.borrow_mut();
        if let Some(t) = st.list_task.take() {
            t.cancel();
        }
        if let Some(t) = st.file_task.take() {
            t.cancel();
        }
        st.list_gen += 1;
        (
            st.mode.clone(),
            st.scope.clone(),
            !st.refs_ready,
            st.list_gen,
        )
    };
    if let Some(w) = s.win.upgrade() {
        w.set_loading(true);
        w.set_note("".into());
        w.set_header(mode.describe().into());
    }
    let handle = spawn(
        s,
        "diff-list",
        move |ctx| {
            let svc = GitService::new();
            let r = DiffRunner::new(&svc, &root, Some(ctx));
            let refs = if want_refs {
                read_refs(&svc, &root, Some(ctx)).ok()
            } else {
                None
            };
            let changes = difftool::list_changes(&r, &mode, &scope);
            Ok((refs, changes))
        },
        move |s, res| {
            if s.st.borrow().list_gen != gen {
                return;
            }
            match res {
                Ok((refs, changes)) => {
                    if let Some((b, t)) = refs {
                        init_pickers(s, &b, &t);
                    }
                    match changes {
                        Ok(c) => apply_list(s, c),
                        Err(e) => list_failed(s, &e),
                    }
                }
                Err(e) => list_failed(s, &e),
            }
        },
    );
    s.st.borrow_mut().list_task = Some(handle);
}

fn list_failed(s: &Session, err: &str) {
    s.files.set_state(FileListState::default());
    clear_view(s);
    if let Some(w) = s.win.upgrade() {
        w.set_loading(false);
    }
    set_note(s, &format!("Cannot compare: {err}"), false);
}

/// Open the commit search for revision A (`first`) or B; the picked full id fills the field.
fn find_commit(sid: u64, first: bool) {
    with_session(sid, |s| {
        let Some(root) = root_of(s) else { return };
        let Some(refs) = s
            .pickers
            .borrow()
            .as_ref()
            .map(|(a, b)| super::git_commit_search::search_refs(if first { a } else { b }))
        else {
            return;
        };
        open_search(&s.app, root, refs, move |hash| {
            with_session(sid, |s| {
                if let Some((a, b)) = &*s.pickers.borrow() {
                    (if first { a } else { b }).set_text(&hash);
                }
                if let Some(w) = s.win.upgrade() {
                    if first {
                        w.set_ref_a_text(hash.into());
                    } else {
                        w.set_ref_b_text(hash.into());
                    }
                }
            })
        });
    });
}

fn init_pickers(
    s: &Session,
    branches: &[turtlegit_core::git::branch::Branch],
    tags: &[turtlegit_core::git::tag::Tag],
) {
    let (a, b) = (
        RefPickerController::new(branches, tags, true),
        RefPickerController::new(branches, tags, true),
    );
    let (ta, tb) = match &s.st.borrow().mode {
        CompareMode::HeadVsRev(r) => (String::from("HEAD~1"), r.clone()),
        CompareMode::RevVsRev(x, y) => (x.clone(), y.clone()),
        _ => (String::from("HEAD~1"), String::from("HEAD")),
    };
    a.set_text(&ta);
    b.set_text(&tb);
    if let Some(w) = s.win.upgrade() {
        w.set_ref_a_rows(a.rows());
        w.set_ref_b_rows(b.rows());
        w.set_ref_a_text(ta.into());
        w.set_ref_b_text(tb.into());
    }
    *s.pickers.borrow_mut() = Some((a, b));
    s.st.borrow_mut().refs_ready = true;
}

fn apply_list(s: &Rc<Session>, changes: Vec<Change>) {
    let state = list_state(&changes);
    let select = s.st.borrow().select.clone();
    {
        let mut st = s.st.borrow_mut();
        st.changes = changes.into_iter().map(|c| (c.path.clone(), c)).collect();
        st.current = None;
    }
    s.files.set_state(state);
    let row = select.and_then(|p| {
        let n = s.files.with_state(|f| f.visible_len());
        (0..n).find(|&i| s.files.path_at(i as i32).as_ref() == Some(&p))
    });
    if let Some(r) = row {
        s.files.row_clicked(r as i32);
    }
    if s.st.borrow().changes.is_empty() {
        clear_view(s);
        if let Some(w) = s.win.upgrade() {
            w.set_loading(false);
            w.set_summary("0 files".into());
        }
        set_note(s, "No differences", false);
    } else {
        show_cursor_file(s);
    }
}

// ------------------------------------------------------------ file loading ---

/// Show the file under the list cursor (loads it unless it is already shown).
fn show_cursor_file(s: &Rc<Session>) {
    let path = Some(s.files.cursor())
        .filter(|c| *c >= 0)
        .and_then(|c| s.files.path_at(c));
    let current = s.st.borrow().current.clone();
    match path {
        Some(p) if current.as_ref() != Some(&p) => {
            s.st.borrow_mut().current = Some(p);
            load_current(s, Some(MAX_BYTES));
        }
        Some(_) => {}
        None => {
            clear_view(s);
            if let Some(w) = s.win.upgrade() {
                w.set_loading(false);
            }
            set_note(s, "No file selected", false);
        }
    }
}

fn load_current(s: &Rc<Session>, limit: Option<u64>) {
    let (gen, mode) = {
        let mut st = s.st.borrow_mut();
        if let Some(t) = st.file_task.take() {
            t.cancel();
        }
        st.file_gen += 1;
        (st.file_gen, st.mode.clone())
    };
    if let Some(w) = s.win.upgrade() {
        w.set_loading(true);
        w.set_note("".into());
    }
    let (change, labels, tag) = match &s.kind {
        Kind::Git { .. } => {
            let st = s.st.borrow();
            let Some(c) = st.current.as_ref().and_then(|p| st.changes.get(p)).cloned() else {
                return;
            };
            let (ta, tb) = mode.titles();
            let labels = (
                format!("{ta}: {}", c.old_side_path().display()),
                format!("{tb}: {}", c.path.display()),
            );
            let tag = c.path.clone();
            (Some(c), labels, tag)
        }
        Kind::Files { old, new } => (
            None,
            (old.display().to_string(), new.display().to_string()),
            new.clone(),
        ),
    };
    let kind = s.kind.clone();
    let c2 = change.clone();
    let handle = spawn(
        s,
        "diff-file",
        move |ctx| match (&kind, &c2) {
            (Kind::Git { root }, Some(c)) => {
                let svc = GitService::new();
                let r = DiffRunner::new(&svc, root, Some(ctx));
                difftool::load_change(&r, &mode, c, limit)
            }
            (Kind::Files { old, new }, _) => difftool::load_files(old, new, limit),
            _ => Err("nothing to load".into()),
        },
        move |s, res| {
            if s.st.borrow().file_gen != gen {
                return;
            }
            apply_file(s, &tag, change, labels, res);
        },
    );
    s.st.borrow_mut().file_task = Some(handle);
}

fn apply_file(
    s: &Rc<Session>,
    _tag: &Path,
    change: Option<Change>,
    labels: (String, String),
    res: Result<Loaded, String>,
) {
    let Some(w) = s.win.upgrade() else { return };
    w.set_loading(false);
    w.set_has_file(true);
    w.set_left_label(labels.0.into());
    w.set_right_label(labels.1.into());
    let mut info: Vec<String> = change.as_ref().map(Change::notes).unwrap_or_default();
    match res {
        Err(e) => {
            clear_view(s);
            w.set_has_file(true);
            set_note(s, &format!("Cannot read file: {e}"), false);
        }
        Ok(loaded) => {
            if let Some((note, can)) = note_for(&loaded) {
                {
                    let mut st = s.st.borrow_mut();
                    st.vm = None;
                    st.texts = None;
                }
                w.set_lines(ModelRc::default());
                w.set_summary("".into());
                w.set_info(info.join("\n").into());
                set_note(s, &note, can);
                return;
            }
            let Loaded::Text { old, new, .. } = loaded else {
                return;
            };
            if let Some(n) = difftool::eol_note(&old, &new) {
                info.push(n);
            }
            {
                let mut st = s.st.borrow_mut();
                st.texts = Some((old, new));
                st.info = info.join("\n");
            }
            w.set_note("".into());
            rebuild_view(s);
        }
    }
}

/// (Re)create the diff model from the loaded texts with the current toggles.
fn rebuild_view(s: &Rc<Session>) {
    let Some(w) = s.win.upgrade() else { return };
    let (texts, ws, fold, unified, labels) = {
        let st = s.st.borrow();
        let Some(t) = st.texts.clone() else { return };
        (
            t,
            st.ws,
            st.fold,
            st.unified,
            (
                w.get_left_label().to_string(),
                w.get_right_label().to_string(),
            ),
        )
    };
    let opts = DiffOptions {
        ignore_whitespace: ws,
        ..DiffOptions::default()
    };
    let vm = DiffViewModel::with_options(&texts.0, &texts.1, labels, &opts);
    vm.set_context(fold.then_some(DEFAULT_CONTEXT));
    vm.set_unified(unified);
    w.set_lines(ModelRc::from(vm.rows::<crate::DiffLine>()));
    s.st.borrow_mut().vm = Some(vm);
    push_view(s);
}

fn push_view(s: &Session) {
    let Some(w) = s.win.upgrade() else { return };
    let st = s.st.borrow();
    let Some(vm) = &st.vm else { return };
    w.set_change_starts(ModelRc::from(Rc::new(VecModel::from(vm.change_starts()))));
    w.set_gutter_chars(vm.gutter_chars());
    w.set_max_chars_left(vm.max_chars(0));
    w.set_max_chars_right(vm.max_chars(1));
    let (no_nl_old, no_nl_new) = vm.with_diff(|d| (d.old_no_final_newline, d.new_no_final_newline));
    let mut summary = if vm.is_identical() {
        if st.ws {
            "No differences (whitespace ignored)".to_string()
        } else {
            "No differences".to_string()
        }
    } else {
        format!("{} change(s)", vm.change_count())
    };
    if no_nl_old || no_nl_new {
        summary.push_str(match (no_nl_old, no_nl_new) {
            (true, true) => " - no newline at end of file (both)",
            (true, false) => " - no newline at end of old file",
            _ => " - no newline at end of new file",
        });
    }
    w.set_summary(summary.into());
    w.set_info(st.info.clone().into());
}

// ------------------------------------------------------------------ extras ---

fn display_name(s: &Session) -> Option<(String, String)> {
    let st = s.st.borrow();
    match &s.kind {
        Kind::Git { .. } => {
            let c = st.current.as_ref().and_then(|p| st.changes.get(p))?;
            Some((
                c.old_side_path().to_string_lossy().into_owned(),
                c.path.to_string_lossy().into_owned(),
            ))
        }
        Kind::Files { old, new } => {
            let n = |p: &Path| {
                p.file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
            };
            Some((n(old), n(new)))
        }
    }
}

fn copy_diff(s: &Rc<Session>) {
    let texts = s.st.borrow().texts.clone();
    let (Some((old, new)), Some((on, nn))) = (texts, display_name(s)) else {
        s.app.set_status("Nothing to copy");
        return;
    };
    let patch = difftool::unified_patch(&on, &nn, &old, &new, 3);
    if patch.is_empty() {
        s.app.set_status("No differences to copy");
        return;
    }
    if let Some(w) = s.win.upgrade() {
        w.invoke_copy_to_clipboard(patch.into());
        s.app.set_status("Unified diff copied to the clipboard");
    }
}

fn save_patch(s: &Rc<Session>, path: &str) {
    let Some(w) = s.win.upgrade() else { return };
    let path = path.trim();
    if path.is_empty() {
        w.set_patch_error("Enter a file name.".into());
        return;
    }
    let dest = PathBuf::from(path);
    let kind = s.kind.clone();
    let (mode, texts, names) = {
        let st = s.st.borrow();
        (st.mode.clone(), st.texts.clone(), display_name(s))
    };
    // only the files listed (scope), so the patch matches what the window shows
    let listed: Vec<PathBuf> = {
        let st = s.st.borrow();
        let mut v: Vec<PathBuf> = st.changes.values().map(|c| c.path.clone()).collect();
        v.extend(st.changes.values().filter_map(|c| c.old_path.clone()));
        v.sort();
        v
    };
    let d2 = dest.clone();
    let h = spawn(
        s,
        "diff-patch",
        move |ctx| {
            let bytes = match &kind {
                Kind::Git { root } => {
                    let svc = GitService::new();
                    let r = DiffRunner::new(&svc, root, Some(ctx));
                    r.patch(&mode, &listed)?
                }
                Kind::Files { .. } => {
                    let (on, nn) = names.unwrap_or_default();
                    let (o, n) = texts.unwrap_or_default();
                    difftool::unified_patch(&on, &nn, &o, &n, 3).into_bytes()
                }
            };
            difftool::write_patch(&d2, &bytes)?;
            Ok(d2)
        },
        |s, res| {
            let Some(w) = s.win.upgrade() else { return };
            match res {
                Ok(p) => {
                    w.set_patch_error("".into());
                    w.set_patch_open(false);
                    s.app.set_status(format!("Patch saved: {}", p.display()));
                }
                Err(e) => w.set_patch_error(e.into()),
            }
        },
    );
    drop(h); // independent of the list/file loads
    w.set_patch_error("".into());
}

fn edit_current(s: &Rc<Session>) {
    let path = match &s.kind {
        Kind::Git { root } => s.st.borrow().current.clone().map(|p| root.join(p)),
        Kind::Files { new, .. } => Some(new.clone()),
    };
    let Some(path) = path else { return };
    if !path.is_file() {
        s.app.set_status(format!(
            "{} does not exist in the working copy",
            path.display()
        ));
        return;
    }
    let setting = s.app.settings.lock().ok().and_then(|st| st.editor.clone());
    match edit_file(&path, setting.as_deref()) {
        Ok(()) => s.app.set_status(format!("Editing {}", path.display())),
        Err(e) => s
            .app
            .set_status(format!("Cannot edit {}: {e}", path.display())),
    }
}

/// Used when the patch prompt opens: suggest a path.
pub fn suggested_patch_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
        .join("changes.patch")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(
        active: PaneSide,
        cursor: Option<&Path>,
        marked: &[&Path],
        other: &Path,
    ) -> ActionContext {
        ActionContext {
            active_pane: active,
            cwd: cursor
                .and_then(Path::parent)
                .unwrap_or(Path::new("/"))
                .to_path_buf(),
            other_cwd: other.to_path_buf(),
            cursor: cursor.map(Path::to_path_buf),
            marked: marked.iter().map(|p| p.to_path_buf()).collect(),
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tg-diff-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn compare_pair_resolution() {
        let base = tmp("pair");
        let (l, r) = (base.join("l"), base.join("r"));
        std::fs::create_dir_all(&l).unwrap();
        std::fs::create_dir_all(&r).unwrap();
        for p in [
            l.join("a.txt"),
            r.join("a.txt"),
            l.join("only.txt"),
            l.join("b.txt"),
        ] {
            std::fs::write(p, "x").unwrap();
        }
        // same name in the other pane; left pane's file is "old" whichever pane is active
        let c = ctx(PaneSide::Left, Some(&l.join("a.txt")), &[], &r);
        assert_eq!(
            compare_pair(&c).unwrap(),
            (l.join("a.txt"), r.join("a.txt"))
        );
        let c = ctx(PaneSide::Right, Some(&r.join("a.txt")), &[], &l);
        assert_eq!(
            compare_pair(&c).unwrap(),
            (l.join("a.txt"), r.join("a.txt"))
        );
        // missing counterpart
        let c = ctx(PaneSide::Left, Some(&l.join("only.txt")), &[], &r);
        assert!(compare_pair(&c).unwrap_err().contains("only.txt"));
        // two marked files win over the cursor
        let c = ctx(
            PaneSide::Left,
            Some(&l.join("only.txt")),
            &[&l.join("a.txt"), &l.join("b.txt")],
            &r,
        );
        assert_eq!(
            compare_pair(&c).unwrap(),
            (l.join("a.txt"), l.join("b.txt"))
        );
        // three marked, directories, nothing
        let c = ctx(
            PaneSide::Left,
            None,
            &[&l.join("a.txt"), &l.join("b.txt"), &r.join("a.txt")],
            &r,
        );
        assert!(compare_pair(&c).is_err());
        let c = ctx(PaneSide::Left, Some(&l), &[], &r);
        assert!(compare_pair(&c).is_err());
        assert!(compare_pair(&ctx(PaneSide::Left, None, &[], &r)).is_err());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn scope_mapping() {
        let root = Path::new("/repo");
        let (s, sel) = scope_from_targets(root, &[PathBuf::from("/repo/src/a.rs")]);
        assert_eq!(
            (s, sel),
            (
                vec![PathBuf::from("src/a.rs")],
                Some(PathBuf::from("src/a.rs"))
            )
        );
        let (s, sel) =
            scope_from_targets(root, &[PathBuf::from("/repo/a"), PathBuf::from("/repo/b")]);
        assert_eq!((s.len(), sel), (2, None));
        // the repository root itself means "everything"
        assert_eq!(
            scope_from_targets(root, &[PathBuf::from("/repo")]),
            (vec![], None)
        );
        assert_eq!(scope_from_targets(root, &[]), (vec![], None));
    }

    #[test]
    fn mode_mapping() {
        assert_eq!(
            mode_from_ui(0, None, None).unwrap(),
            CompareMode::WorktreeVsHead
        );
        assert_eq!(
            mode_from_ui(1, None, None).unwrap(),
            CompareMode::WorktreeVsIndex
        );
        assert_eq!(
            mode_from_ui(2, None, None).unwrap(),
            CompareMode::IndexVsHead
        );
        assert_eq!(
            mode_from_ui(3, Some("x".into()), Some("v1".into())).unwrap(),
            CompareMode::HeadVsRev("v1".into())
        );
        assert_eq!(
            mode_from_ui(4, Some("a".into()), Some("b".into())).unwrap(),
            CompareMode::RevVsRev("a".into(), "b".into())
        );
        assert!(mode_from_ui(3, None, None).is_err());
        assert!(mode_from_ui(4, Some("a".into()), None).is_err());
        assert!(mode_from_ui(4, Some("-x".into()), Some("b".into())).is_err());
        assert!(mode_from_ui(9, None, None).is_err());
        for i in 0..5 {
            let m = mode_from_ui(i, Some("a".into()), Some("b".into())).unwrap();
            assert_eq!(mode_index(&m), i);
        }
        assert_eq!(MODE_NAMES.len(), 5);
    }

    #[test]
    fn notes_for_content() {
        let b = note_for(&Loaded::Binary {
            old_size: Some(10),
            new_size: None,
        })
        .unwrap();
        assert!(b.0.starts_with("Binary files differ") && !b.1);
        let t = note_for(&Loaded::TooLarge {
            old_size: Some(10_000_000),
            new_size: Some(1),
        })
        .unwrap();
        assert!(t.0.contains("too large") && t.1);
        assert!(note_for(&Loaded::Text {
            old: String::new(),
            new: String::new(),
            old_exists: true,
            new_exists: true
        })
        .is_none());
    }

    #[test]
    fn file_list_state_has_statuses() {
        let mk = |p: &str, k| Change {
            kind: k,
            ..Change::untracked(PathBuf::from(p))
        };
        let st = list_state(&[
            mk("b.txt", ChangeKind::Renamed),
            mk("a.txt", ChangeKind::Deleted),
        ]);
        assert_eq!(st.total(), 2);
        assert_eq!(st.item(0).unwrap().path, Path::new("a.txt"));
        assert_eq!(st.item(0).unwrap().status, FileStatus::Deleted);
        assert_eq!(st.item(1).unwrap().status, FileStatus::Renamed);
        assert_eq!(st.checked_count(), 0);
    }

    #[test]
    fn suggested_path_is_a_patch_file() {
        assert!(suggested_patch_path()
            .to_string_lossy()
            .ends_with("changes.patch"));
    }
}
