//! 3-way merge editor window (step 3.2): action `git.resolve` (Ctrl+Alt+R) and the public
//! entry point [`open_merge_editor`] used by the conflict list.
//!
//! ```ignore
//! git_merge_editor::open_merge_editor(&app, &repo_root, Path::new("src/lib.rs"));
//! ```
//! `path` is relative to the repository root (an absolute path inside it is accepted).
//! Everything slow (listing conflicts, reading the stages, the 3-way merge) runs on
//! `app.runner`; the window opens at once with a loading state.
//!
//! # What opens
//! [`prepare`] classifies the conflicted path and decides which view to show:
//!
//! | situation | view |
//! |-----------|------|
//! | both sides have UTF-8 text | the editor: THEIRS / BASE / OURS panes + RESULT |
//! | add/add (no base) | the editor, base treated as empty, with a note |
//! | binary, non-UTF-8, `merge=binary`, symlink, too large | message + "Use ours" / "Use theirs" for the whole file (`take_side`) |
//! | delete/modify, one-sided add, both deleted | message + "Keep ..." / "Accept deletion" (`resolve_delete_modify`) |
//! | submodule | message only |
//! | path not conflicted (any more) | message |
//!
//! "Ours"/"theirs" are always git's stages 2/3. During a rebase they are swapped relative to
//! what users expect (`ConflictContext::swapped`); the window says so in its subtitle.
//!
//! # Buttons and files
//! * **Save** writes the result to the working file but leaves the path unmerged in the
//!   index (nothing is staged), so it is still listed as conflicted. Unresolved conflicts
//!   are saved as git conflict markers, so no decision is ever lost.
//! * **Mark resolved** writes the result and `git add`s it (core `write_resolved`), then
//!   closes the window. If unresolved conflicts or conflict markers remain (core
//!   `has_conflict_markers_sized`) a confirmation card asks first.
//! * **Reset** reloads the three sides from git and drops every decision (confirmation when
//!   there are unsaved changes). The editor always starts from the stages, never from the
//!   possibly half-edited working file.
//! * **Close** / the window's close button ask before discarding unsaved changes.
//!
//! The pure view-model (alignment, hunk navigation, resolution/undo state machine, manual
//! mode, save/mark decisions) is `widgets/mergeview.rs`; see its docs for manual mode.
//! Saving and marking run on the UI thread (one file write and one `git add`).

#![allow(dead_code)] // `open_merge_editor` is consumed by the conflict list (step 3.3)

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, Model, ModelNotify, ModelRc, ModelTracker, SharedString, Weak};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::conflict::{
    build_context, list_conflicts, load_sides, read_context, resolve_delete_modify, take_side,
    write_file, write_resolved, ConflictContext, ConflictError, ConflictKind, ConflictRepo,
    ConflictedFile, ContextInputs, DeleteChoice, LoadOptions, Side,
};
use turtlegit_core::git::merge3::{
    merge3, MarkerStyle, Merge3Options, Merge3Result, Resolution, Whitespace,
};
use turtlegit_core::git::status::{FileStatus, StatusProvider};
use turtlegit_core::menu::{
    ContextMenuProvider, ContextMenuRegistry, MenuContext, MenuEntry, MenuTarget,
};
use turtlegit_core::tasks::{TaskContext, TaskOutcome};

use super::git_common::{git_service, repo_for};
use super::git_keepalive;
use crate::app::AppHandle;
use crate::widgets::mergeview::{
    MarkCheck, MergeModel, ResultRow as VmResultRow, BASE, OURS, THEIRS,
};
use crate::{GitMergeEditorWindow, MergeRow, ResultRow};

/// Action id: open the merge editor for the file under the cursor if it is conflicted.
pub const RESOLVE: ActionId = ActionId("git.resolve");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, menus: &mut ContextMenuRegistry) {
    let a = app.clone();
    let action = Action::new(RESOLVE, "Open merge editor...", move |ctx| {
        resolve_for_context(&a, ctx)
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('r'),
        ctrl: true,
        alt: false,
        shift: true,
    })
    .enabled_when(|ctx| ctx.cursor.as_ref().is_some_and(|c| !c.is_dir()));
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {RESOLVE}: {e}");
    }
    menus.add(Box::new(ResolveMenu {
        status: Arc::new(app.git_status().clone()),
    }));
}

fn resolve_for_context(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    let Some(cursor) = ctx.cursor.clone() else {
        return Err(ActionError::Failed("No file under the cursor".into()));
    };
    let Some(loc) = repo_for(ctx) else {
        return Err(ActionError::Failed("Not inside a git repository".into()));
    };
    let Some(root) = loc.root else {
        return Err(ActionError::Failed("Bare repository".into()));
    };
    let rel = cursor.strip_prefix(&root).unwrap_or(&cursor).to_path_buf();
    open_merge_editor(app, &root, &rel);
    Ok(())
}

/// Context-menu entry "Open merge editor..." for a selected file that the cached git status
/// reports as conflicted (never spawns git).
pub struct ResolveMenu {
    pub status: Arc<dyn StatusProvider>,
}

impl ContextMenuProvider for ResolveMenu {
    fn name(&self) -> &str {
        "git-resolve"
    }

    fn priority(&self) -> i32 {
        51
    }

    fn entries(&self, ctx: &MenuContext) -> Vec<MenuEntry> {
        if ctx.target != MenuTarget::Selection {
            return Vec::new();
        }
        match &ctx.action.cursor {
            Some(c) if self.status.status_of(c) == Some(FileStatus::Conflicted) => {
                vec![MenuEntry::item("Open merge editor...", RESOLVE)]
            }
            _ => Vec::new(),
        }
    }
}

// ------------------------------------------------------------------ preparing ---

/// A whole-file decision offered instead of the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Ours,
    Theirs,
    Keep,
    Delete,
}

/// Data for the text editor view.
#[derive(Debug)]
pub struct TextData {
    pub file: ConflictedFile,
    pub context: ConflictContext,
    pub merge: Merge3Result,
    /// Extra remarks for the subtitle (add/add, mode conflict).
    pub notes: Vec<String>,
}

/// Data for the message view.
#[derive(Debug)]
pub struct MessageData {
    pub file: Option<ConflictedFile>,
    pub text: String,
    /// Up to two buttons: `(choice, label)`.
    pub choices: Vec<(Choice, String)>,
}

#[derive(Debug)]
pub enum Prepared {
    Text(Box<TextData>),
    Message(Box<MessageData>),
}

fn message(
    file: &ConflictedFile,
    text: impl Into<String>,
    choices: Vec<(Choice, &str)>,
) -> Prepared {
    Prepared::Message(Box::new(MessageData {
        file: Some(file.clone()),
        text: text.into(),
        choices: choices
            .into_iter()
            .map(|(c, l)| (c, l.to_string()))
            .collect(),
    }))
}

fn fallback_context() -> ConflictContext {
    build_context(&ContextInputs::default(), &|r: &str| (r.to_string(), None))
}

/// Decide what to show for `path` (relative to the repository root) and, for text
/// conflicts, run the 3-way merge. Blocking: call from a worker.
pub fn prepare(
    repo: &ConflictRepo,
    path: &Path,
    ignore_whitespace: bool,
    ctx: Option<&TaskContext>,
) -> Result<Prepared, String> {
    let files = list_conflicts(repo, ctx).map_err(|e| e.to_string())?;
    let Some(file) = files.into_iter().find(|f| f.path == path) else {
        return Ok(Prepared::Message(Box::new(MessageData {
            file: None,
            text: format!("{} is not in conflict (any more).", path.display()),
            choices: Vec::new(),
        })));
    };
    let context = read_context(repo, ctx).unwrap_or_else(|_| fallback_context());
    let (ours, theirs) = (context.ours.display(), context.theirs.display());

    if file.submodule {
        return Ok(message(
            &file,
            "This path is a submodule with a conflict. Resolve it in the submodule (check out or \
             merge the wanted commit there) and stage the result; the merge editor does not handle \
             submodules.",
            vec![],
        ));
    }
    match file.kind {
        ConflictKind::DeletedByUs => {
            return Ok(message(
                &file,
                format!("Deleted by us ({ours}), but modified by them ({theirs})."),
                vec![
                    (Choice::Keep, "Keep modified file"),
                    (Choice::Delete, "Accept deletion"),
                ],
            ))
        }
        ConflictKind::DeletedByThem => {
            return Ok(message(
                &file,
                format!("Modified by us ({ours}), but deleted by them ({theirs})."),
                vec![
                    (Choice::Keep, "Keep modified file"),
                    (Choice::Delete, "Accept deletion"),
                ],
            ))
        }
        ConflictKind::AddedByUs | ConflictKind::AddedByThem => {
            let by = if file.kind == ConflictKind::AddedByUs {
                format!("us ({ours})")
            } else {
                format!("them ({theirs})")
            };
            return Ok(message(
                &file,
                format!("Added only by {by}; the other side has no such file."),
                vec![
                    (Choice::Keep, "Keep the added file"),
                    (Choice::Delete, "Do not add it"),
                ],
            ));
        }
        ConflictKind::BothDeleted => {
            return Ok(message(
                &file,
                "Deleted on both sides.",
                vec![(Choice::Delete, "Accept deletion")],
            ))
        }
        ConflictKind::RenameRename => {
            return Ok(message(
                &file,
                "This file was renamed differently on both sides. The two new names are listed \
                 as separate conflicts; resolve those, then remove the original path.",
                vec![(Choice::Delete, "Remove the original path")],
            ))
        }
        _ => {}
    }
    let whole = vec![
        (Choice::Ours, "Use ours (whole file)"),
        (Choice::Theirs, "Use theirs (whole file)"),
    ];
    if !file.is_text_mergeable() {
        return Ok(message(
            &file,
            "This file is treated as binary (merge=binary attribute or symbolic link). Choose \
             which version to keep.",
            whole,
        ));
    }
    let sides = match load_sides(repo, &file, &LoadOptions::default(), ctx) {
        Ok(s) => s,
        Err(ConflictError::TooLarge { what, size, .. }) => {
            return Ok(message(
                &file,
                format!("The {what} is too large for the merge editor ({size} bytes). Choose which version to keep."),
                whole,
            ))
        }
        Err(e) => return Err(e.to_string()),
    };
    if sides.any_binary() || !sides.all_text() {
        return Ok(message(
            &file,
            "Binary file, or text that is not valid UTF-8: it cannot be merged line by line. \
             Choose which version to keep.",
            whole,
        ));
    }
    let text = |s: &Option<turtlegit_core::git::conflict::SideContent>| {
        s.as_ref()
            .and_then(|c| c.text())
            .unwrap_or_default()
            .to_string()
    };
    let (base, ours_t, theirs_t) = (text(&sides.base), text(&sides.ours), text(&sides.theirs));
    let mut notes = Vec::new();
    if sides.base.is_none() {
        notes.push("Added on both sides: there is no common base, it is treated as empty.".into());
    }
    if file.mode_conflict {
        notes.push("The file modes differ between the sides (resolve the mode with git).".into());
    }
    let opts = Merge3Options {
        whitespace: if ignore_whitespace {
            Whitespace::IgnoreAllSpace
        } else {
            Whitespace::Exact
        },
        ..Default::default()
    };
    let merge = merge3(&base, &ours_t, &theirs_t, &opts);
    Ok(Prepared::Text(Box::new(TextData {
        file,
        context,
        merge,
        notes,
    })))
}

/// Apply a whole-file decision. Returns the status text.
pub fn apply_choice(
    repo: &ConflictRepo,
    file: &ConflictedFile,
    choice: Choice,
    ctx: Option<&TaskContext>,
) -> Result<String, ConflictError> {
    let p = &file.path;
    match choice {
        Choice::Ours => {
            let exists = take_side(repo, p, Side::Ours, ctx)?;
            Ok(format!(
                "{}: took ours{}",
                p.display(),
                if exists { "" } else { " (deleted)" }
            ))
        }
        Choice::Theirs => {
            let exists = take_side(repo, p, Side::Theirs, ctx)?;
            Ok(format!(
                "{}: took theirs{}",
                p.display(),
                if exists { "" } else { " (deleted)" }
            ))
        }
        Choice::Keep => {
            resolve_delete_modify(repo, file, DeleteChoice::Keep, ctx)?;
            Ok(format!("{}: kept", p.display()))
        }
        Choice::Delete => {
            resolve_delete_modify(repo, file, DeleteChoice::Delete, ctx)?;
            Ok(format!("{}: deleted", p.display()))
        }
    }
}

/// Marker labels for unresolved conflicts: the branch names of the two sides.
pub fn marker_style(c: &ConflictContext) -> MarkerStyle {
    MarkerStyle {
        ours_label: c.ours.name.clone(),
        theirs_label: c.theirs.name.clone(),
        ..Default::default()
    }
}

/// Window subtitle: what ours and theirs are (and the rebase warning).
pub fn subtitle(c: &ConflictContext, notes: &[String]) -> String {
    let mut parts = Vec::new();
    if c.swapped {
        parts.push(
            "Rebase: OURS is the branch being rebuilt (upstream), THEIRS is your commit being \
             replayed"
                .to_string(),
        );
    } else {
        parts.push(format!(
            "OURS = {}, THEIRS = {}",
            c.ours.display(),
            c.theirs.display()
        ));
    }
    parts.extend(notes.iter().cloned());
    parts.join("  -  ")
}

// --------------------------------------------------------------------- window ---

struct PaneRows {
    vm: Rc<RefCell<MergeModel>>,
    notify: ModelNotify,
}

fn no_str(n: usize) -> SharedString {
    if n == 0 {
        SharedString::default()
    } else {
        n.to_string().into()
    }
}

impl Model for PaneRows {
    type Data = MergeRow;

    fn row_count(&self) -> usize {
        self.vm.borrow().row_count()
    }

    fn row_data(&self, row: usize) -> Option<MergeRow> {
        let r = self.vm.borrow().row(row)?;
        let [t, b, o] = r.cells;
        debug_assert_eq!((THEIRS, BASE, OURS), (0, 1, 2));
        Some(MergeRow {
            kind: r.kind as i32,
            first: r.first,
            current: r.current,
            resolved: r.resolved,
            choice: r.choice,
            hunk: r.conflict.map_or(-1, |c| c as i32),
            t_no: no_str(t.no),
            t_text: t.text.into(),
            b_no: no_str(b.no),
            b_text: b.text.into(),
            o_no: no_str(o.no),
            o_text: o.text.into(),
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

struct ResultRows {
    vm: Rc<RefCell<MergeModel>>,
    notify: ModelNotify,
}

fn to_result_row(r: VmResultRow) -> ResultRow {
    ResultRow {
        kind: r.kind as i32,
        first: r.first,
        current: r.current,
        hunk: r.conflict.map_or(-1, |c| c as i32),
        no: no_str(r.no),
        text: r.text.into(),
    }
}

impl Model for ResultRows {
    type Data = ResultRow;

    fn row_count(&self) -> usize {
        let m = self.vm.borrow();
        if m.is_manual() {
            0
        } else {
            m.result_row_count()
        }
    }

    fn row_data(&self, row: usize) -> Option<ResultRow> {
        self.vm.borrow().result_row(row).map(to_result_row)
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
    None,
    Close,
    Reset,
    Mark,
    Whitespace(bool),
}

struct St {
    file: Option<ConflictedFile>,
    choices: Vec<Choice>,
    pending: Pending,
    ws: bool,
    generation: u64,
    closed: bool,
}

struct Editor {
    id: u64,
    app: AppHandle,
    win: Weak<GitMergeEditorWindow>,
    repo: ConflictRepo,
    path: PathBuf,
    vm: Rc<RefCell<MergeModel>>,
    rows: Rc<PaneRows>,
    results: Rc<ResultRows>,
    keep_id: Cell<u64>,
    st: RefCell<St>,
}

thread_local! {
    static EDITORS: RefCell<HashMap<u64, Rc<Editor>>> = RefCell::new(HashMap::new());
    static OPEN: RefCell<HashSet<(PathBuf, PathBuf)>> = RefCell::new(HashSet::new());
}
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn with_editor(id: u64, f: impl FnOnce(&Rc<Editor>)) {
    let ed = EDITORS.with(|e| e.borrow().get(&id).cloned());
    if let Some(ed) = ed {
        f(&ed);
    }
}

/// Open the 3-way merge editor for `path` (relative to `repo_root`). UI thread only.
pub fn open_merge_editor(app: &AppHandle, repo_root: &Path, path: &Path) {
    let rel = path.strip_prefix(repo_root).unwrap_or(path).to_path_buf();
    let key = (repo_root.to_path_buf(), rel.clone());
    if OPEN.with(|o| o.borrow().contains(&key)) {
        app.set_status(format!(
            "{} is already open in a merge editor",
            rel.display()
        ));
        return;
    }
    let win = match crate::theme::themed(GitMergeEditorWindow::new()) {
        Ok(w) => w,
        Err(e) => {
            tracing::error!("cannot open merge editor: {e}");
            return;
        }
    };
    let repo = ConflictRepo::open(git_service(), repo_root, None)
        .unwrap_or_else(|_| ConflictRepo::new(git_service(), repo_root, repo_root.join(".git")));
    OPEN.with(|o| o.borrow_mut().insert(key));
    let vm = Rc::new(RefCell::new(MergeModel::default()));
    let rows = Rc::new(PaneRows {
        vm: Rc::clone(&vm),
        notify: ModelNotify::default(),
    });
    let results = Rc::new(ResultRows {
        vm: Rc::clone(&vm),
        notify: ModelNotify::default(),
    });
    win.set_rows(ModelRc::from(Rc::clone(&rows)));
    win.set_result_rows(ModelRc::from(Rc::clone(&results)));
    win.set_heading(format!("Merge - {}", rel.display()).into());
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ed = Rc::new(Editor {
        id,
        app: app.clone(),
        win: win.as_weak(),
        repo,
        path: rel,
        vm,
        rows,
        results,
        keep_id: Cell::new(0),
        st: RefCell::new(St {
            file: None,
            choices: Vec::new(),
            pending: Pending::None,
            ws: false,
            generation: 0,
            closed: false,
        }),
    });
    ed.keep_id.set(git_keepalive::keep(win.clone_strong()));
    EDITORS.with(|e| e.borrow_mut().insert(id, Rc::clone(&ed)));
    ed.wire(&win);
    if let Err(e) = win.show() {
        tracing::error!("cannot show merge editor: {e}");
        ed.close();
        return;
    }
    ed.start_load();
}

impl Editor {
    fn wire(self: &Rc<Self>, win: &GitMergeEditorWindow) {
        macro_rules! hook {
            ($on:ident, |$ed:ident $(, $arg:ident)*| $body:expr) => {{
                let id = self.id;
                win.$on(move |$($arg),*| with_editor(id, |$ed| $body));
            }};
        }
        hook!(on_prev_conflict, |e| e.navigate(false));
        hook!(on_next_conflict, |e| e.navigate(true));
        hook!(on_take, |e, k| e.take(k));
        hook!(on_take_all, |e, k| e.take_all(k));
        hook!(on_undo, |e| e.undo_redo(true));
        hook!(on_redo, |e| e.undo_redo(false));
        hook!(on_ws_toggled, |e, on| e.ws_toggled(on));
        hook!(on_save, |e| {
            e.save();
        });
        hook!(on_mark_resolved, |e| e.mark_clicked());
        hook!(on_reset_clicked, |e| e.ask_or(Pending::Reset));
        hook!(on_close_clicked, |e| e.ask_or(Pending::Close));
        hook!(on_row_clicked, |e, h| e.row_clicked(h));
        hook!(on_start_manual, |e| e.start_manual());
        hook!(on_reset_to_hunks, |e| e.reset_to_hunks());
        hook!(on_result_edited, |e, t| e.result_edited(t.to_string()));
        hook!(on_choice, |e, i| e.choose(i));
        hook!(on_confirm_accepted, |e| e.confirm(true));
        hook!(on_confirm_cancelled, |e| e.confirm(false));
        let id = self.id;
        win.window().on_close_requested(move || {
            let mut close = true;
            with_editor(id, |e| {
                if e.needs_confirmation() && !e.st.borrow().closed {
                    e.ask(Pending::Close);
                    close = false;
                } else {
                    e.release();
                }
            });
            if close {
                slint::CloseRequestResponse::HideWindow
            } else {
                slint::CloseRequestResponse::KeepWindowShown
            }
        });
    }

    fn say(&self, msg: impl Into<String>) {
        if let Some(w) = self.win.upgrade() {
            w.set_status(msg.into().into());
        }
    }

    // ---- loading

    fn start_load(&self) {
        let (generation, ws) = {
            let mut st = self.st.borrow_mut();
            st.generation += 1;
            (st.generation, st.ws)
        };
        if let Some(w) = self.win.upgrade() {
            w.set_mode(0);
            w.set_busy(true);
            w.set_status("".into());
        }
        let (repo, path, id) = (self.repo.clone(), self.path.clone(), self.id);
        let weak = self.win.clone();
        self.app.runner.spawn(
            "merge-editor-load",
            move |ctx| prepare(&repo, &path, ws, Some(ctx)),
            move |outcome| {
                let result = match outcome {
                    TaskOutcome::Done(r) => r,
                    TaskOutcome::Cancelled => return,
                    TaskOutcome::Panicked(m) => Err(m),
                };
                let _ = weak.upgrade_in_event_loop(move |_| {
                    with_editor(id, |e| e.loaded(generation, result));
                });
            },
        );
    }

    fn loaded(&self, generation: u64, result: Result<Prepared, String>) {
        {
            let st = self.st.borrow();
            if st.closed || st.generation != generation {
                return;
            }
        }
        let Some(w) = self.win.upgrade() else { return };
        w.set_busy(false);
        match result {
            Err(e) => {
                self.show_message(
                    &w,
                    format!("Cannot load the conflict: {e}"),
                    None,
                    Vec::new(),
                );
            }
            Ok(Prepared::Message(m)) => {
                let MessageData {
                    file,
                    text,
                    choices,
                } = *m;
                self.show_message(&w, text, file, choices);
            }
            Ok(Prepared::Text(t)) => {
                let TextData {
                    file,
                    context,
                    merge,
                    notes,
                } = *t;
                let model = MergeModel::new(merge, marker_style(&context));
                let n = model.conflict_count();
                let first = model.current();
                *self.vm.borrow_mut() = model;
                w.set_t_label(format!("THEIRS (stage 3)  {}", context.theirs.display()).into());
                w.set_o_label(format!("OURS (stage 2)  {}", context.ours.display()).into());
                w.set_b_label(
                    if file.base.is_some() {
                        "BASE (common ancestor)"
                    } else {
                        "BASE (none: empty)"
                    }
                    .into(),
                );
                w.set_subtitle(subtitle(&context, &notes).into());
                self.st.borrow_mut().file = Some(file);
                w.set_mode(1);
                w.set_result_text("".into());
                self.refresh();
                self.say(if n == 0 {
                    "No conflicting hunks: the changes merge cleanly. Check the result and click \
                     'Mark resolved'."
                } else {
                    "Pick a version for every conflict, then Save or Mark resolved."
                });
                if let Some(c) = first {
                    self.scroll_to_conflict(c);
                }
            }
        }
    }

    fn show_message(
        &self,
        w: &GitMergeEditorWindow,
        text: String,
        file: Option<ConflictedFile>,
        choices: Vec<(Choice, String)>,
    ) {
        w.set_message(text.into());
        w.set_choice_a(
            choices
                .first()
                .map(|c| c.1.clone())
                .unwrap_or_default()
                .into(),
        );
        w.set_choice_b(
            choices
                .get(1)
                .map(|c| c.1.clone())
                .unwrap_or_default()
                .into(),
        );
        {
            let mut st = self.st.borrow_mut();
            st.choices = choices.iter().map(|c| c.0).collect();
            st.file = file;
        }
        w.set_subtitle("".into());
        w.set_mode(2);
    }

    // ---- view updates

    /// Push every derived property and reset both row models.
    fn refresh(&self) {
        let Some(w) = self.win.upgrade() else { return };
        self.push_flags(&w);
        {
            let m = self.vm.borrow();
            w.set_gutter_chars(m.gutter_chars() as i32);
            w.set_max_chars_t(m.max_chars(THEIRS) as i32);
            w.set_max_chars_b(m.max_chars(BASE) as i32);
            w.set_max_chars_o(m.max_chars(OURS) as i32);
            w.set_max_chars_r(m.result_max_chars() as i32);
        }
        self.rows.notify.reset();
        self.results.notify.reset();
    }

    fn push_flags(&self, w: &GitMergeEditorWindow) {
        let m = self.vm.borrow();
        w.set_manual(m.is_manual());
        w.set_current_conflict(m.current().map_or(-1, |c| c as i32));
        w.set_conflict_count(m.conflict_count() as i32);
        w.set_unresolved(m.unresolved() as i32);
        w.set_can_resolve(m.can_resolve());
        w.set_can_undo(m.can_undo());
        w.set_can_redo(m.can_redo());
        w.set_dirty(m.dirty());
        w.set_hunk_state(hunk_state(&m).into());
    }

    fn scroll_to_conflict(&self, c: usize) {
        let (top, res) = {
            let m = self.vm.borrow();
            (
                m.conflict_rows(c).map(|r| r.start),
                m.conflict_result_row(c),
            )
        };
        if let Some(w) = self.win.upgrade() {
            if let Some(t) = top {
                w.invoke_scroll_top_to(t as i32);
            }
            if let Some(r) = res {
                w.invoke_scroll_result_to(r as i32);
            }
        }
    }

    // ---- user actions

    fn navigate(&self, forward: bool) {
        let c = {
            let mut m = self.vm.borrow_mut();
            if forward {
                m.next_conflict()
            } else {
                m.prev_conflict()
            }
        };
        if let Some(c) = c {
            self.refresh();
            self.scroll_to_conflict(c);
        }
    }

    fn row_clicked(&self, conflict: i32) {
        if conflict < 0 {
            return;
        }
        if self.vm.borrow_mut().goto(conflict as usize) {
            self.refresh();
            // keep the clicked pane where it is, align the other pane
            let res = self.vm.borrow().conflict_result_row(conflict as usize);
            if let (Some(w), Some(r)) = (self.win.upgrade(), res) {
                w.invoke_scroll_result_to(r as i32);
            }
        }
    }

    fn take(&self, kind: i32) {
        let res = match kind {
            0 => Some(Resolution::Ours),
            1 => Some(Resolution::Theirs),
            2 => Some(Resolution::Both),
            3 => Some(Resolution::BothReversed),
            4 => Some(Resolution::Base),
            _ => None,
        };
        let (changed, advance) = {
            let mut m = self.vm.borrow_mut();
            let cur = m.current();
            let was_open = cur.is_some_and(|c| m.resolution(c).is_none());
            let changed = m.resolve_current(res.clone());
            let advance = match cur {
                Some(c) if changed && was_open && res.is_some() => {
                    let next = m.next_unresolved_after(c);
                    if let Some(n) = next {
                        m.goto(n);
                    }
                    next
                }
                _ => None,
            };
            (changed, advance)
        };
        if changed {
            self.refresh();
            let target = advance.or(self.vm.borrow().current());
            if let Some(c) = target {
                self.scroll_to_conflict(c);
            }
        }
    }

    fn take_all(&self, side: i32) {
        let r = if side == 0 {
            Resolution::Ours
        } else {
            Resolution::Theirs
        };
        let n = self.vm.borrow_mut().resolve_all_unresolved(r);
        if n > 0 {
            self.refresh();
            self.say(format!(
                "Took {} for the {n} remaining conflict(s).",
                if side == 0 { "ours" } else { "theirs" }
            ));
        }
    }

    fn undo_redo(&self, undo: bool) {
        let changed = {
            let mut m = self.vm.borrow_mut();
            if undo {
                m.undo()
            } else {
                m.redo()
            }
        };
        if changed {
            if let Some(w) = self.win.upgrade() {
                let m = self.vm.borrow();
                if m.is_manual() {
                    w.set_result_text(m.editor_text().into());
                }
            }
            self.refresh();
        }
    }

    fn start_manual(&self) {
        let text = self.vm.borrow_mut().start_manual();
        if let Some(text) = text {
            if let Some(w) = self.win.upgrade() {
                w.set_result_text(text.into());
            }
            self.refresh();
            self.say("Manual edit mode: the result is now free text. 'Reset to hunks' goes back.");
        }
    }

    fn result_edited(&self, text: String) {
        self.vm.borrow_mut().edit_manual(text);
        if let Some(w) = self.win.upgrade() {
            self.push_flags(&w);
        }
    }

    fn reset_to_hunks(&self) {
        if self.vm.borrow_mut().reset_to_hunks() {
            self.refresh();
            self.say("Back to hunk mode: manual edits dropped (Undo brings them back).");
        }
    }

    fn ws_toggled(&self, on: bool) {
        if self.vm.borrow().dirty() {
            self.ask(Pending::Whitespace(on));
        } else {
            self.st.borrow_mut().ws = on;
            self.start_load();
        }
    }

    // ---- saving / marking

    /// Write the result to the working file (stays unmerged in the index).
    fn save(&self) -> bool {
        let text = self.vm.borrow().output_text();
        match write_file(&self.repo, &self.path, text.as_bytes()) {
            Ok(()) => {
                self.vm.borrow_mut().mark_saved();
                if let Some(w) = self.win.upgrade() {
                    self.push_flags(&w);
                }
                self.say(format!(
                    "Saved {} (still conflicted in the index until 'Mark resolved').",
                    self.path.display()
                ));
                true
            }
            Err(e) => {
                self.say(format!("Save failed: {e}"));
                false
            }
        }
    }

    fn marker_size(&self) -> usize {
        self.st.borrow().file.as_ref().map_or(7, |f| f.marker_size)
    }

    fn mark_clicked(&self) {
        let check = self.vm.borrow().mark_check(self.marker_size());
        match check {
            MarkCheck::Ready => {}
            warn => {
                let text = warn.message().unwrap_or_default();
                self.st.borrow_mut().pending = Pending::Mark;
                self.show_confirm("Conflicts remain", &text, "Mark resolved anyway");
                return;
            }
        }
        self.do_mark();
    }

    fn do_mark(&self) {
        let text = self.vm.borrow().output_text();
        match write_resolved(&self.repo, &self.path, text.as_bytes(), None) {
            Ok(()) => {
                self.finish(format!("{}: marked resolved", self.path.display()));
            }
            Err(e) => self.say(format!("Mark resolved failed: {e}")),
        }
    }

    /// Whole-file choice from the message view.
    fn choose(&self, index: i32) {
        let (file, choice) = {
            let st = self.st.borrow();
            (st.file.clone(), st.choices.get(index as usize).copied())
        };
        let (Some(file), Some(choice)) = (file, choice) else {
            return;
        };
        match apply_choice(&self.repo, &file, choice, None) {
            Ok(msg) => self.finish(msg),
            Err(e) => self.say(format!("Failed: {e}")),
        }
    }

    /// Resolution done: refresh the panes and close without asking.
    fn finish(&self, status: String) {
        self.app.set_status(status);
        let root = self.repo.root.clone();
        self.app.git_status().request_refresh(&root);
        self.app.refresh_panes();
        self.close();
    }

    // ---- confirmation card

    fn needs_confirmation(&self) -> bool {
        self.st.borrow().file.is_some() && self.vm.borrow().dirty() && self.win_mode_is_editor()
    }

    fn win_mode_is_editor(&self) -> bool {
        self.win.upgrade().is_some_and(|w| w.get_mode() == 1)
    }

    /// Run the action at once, or after confirmation if there is unsaved work.
    fn ask_or(&self, p: Pending) {
        if self.needs_confirmation() {
            self.ask(p);
        } else {
            self.run_pending(p);
        }
    }

    fn ask(&self, p: Pending) {
        self.st.borrow_mut().pending = p;
        match p {
            Pending::Close => self.show_confirm(
                "Discard unsaved changes?",
                "Your decisions in this window have not been saved. Close anyway?",
                "Discard and close",
            ),
            Pending::Reset => self.show_confirm(
                "Reset the merge?",
                "All decisions and manual edits are dropped and the three sides are reloaded.",
                "Reset",
            ),
            Pending::Whitespace(_) => self.show_confirm(
                "Merge again?",
                "Changing the whitespace option merges again from the three sides and drops your \
                 decisions in this window.",
                "Merge again",
            ),
            Pending::Mark | Pending::None => {}
        }
    }

    fn show_confirm(&self, title: &str, text: &str, ok: &str) {
        if let Some(w) = self.win.upgrade() {
            w.set_confirm_title(title.into());
            w.set_confirm_text(text.into());
            w.set_confirm_ok(ok.into());
            w.set_confirm_visible(true);
        }
    }

    fn confirm(&self, accepted: bool) {
        let p = std::mem::replace(&mut self.st.borrow_mut().pending, Pending::None);
        if let Some(w) = self.win.upgrade() {
            w.set_confirm_visible(false);
            if !accepted {
                if let Pending::Whitespace(on) = p {
                    w.set_ws_ignore(!on);
                }
            }
        }
        if accepted {
            self.run_pending(p);
        }
    }

    fn run_pending(&self, p: Pending) {
        match p {
            Pending::None => {}
            Pending::Close => self.close(),
            Pending::Reset => self.start_load(),
            Pending::Mark => self.do_mark(),
            Pending::Whitespace(on) => {
                self.st.borrow_mut().ws = on;
                self.start_load();
            }
        }
    }

    // ---- closing

    fn release(&self) {
        let first = {
            let mut st = self.st.borrow_mut();
            !std::mem::replace(&mut st.closed, true)
        };
        if !first {
            return;
        }
        OPEN.with(|o| {
            o.borrow_mut()
                .remove(&(self.repo.root.clone(), self.path.clone()))
        });
        git_keepalive::release(self.keep_id.get());
        // `with_editor` works on a clone, so dropping the registry entry here is safe.
        EDITORS.with(|e| e.borrow_mut().remove(&self.id));
    }

    fn close(&self) {
        self.release();
        if let Some(w) = self.win.upgrade() {
            let _ = w.hide();
        }
    }
}

/// "Conflict 2 of 5: took ours" for the toolbar.
pub fn hunk_state(m: &MergeModel) -> String {
    if m.is_manual() {
        return "Manual edit mode".into();
    }
    match m.current() {
        None => "No conflicts".into(),
        Some(c) => {
            let what = match m.resolution(c) {
                None => "unresolved",
                Some(Resolution::Ours) => "took ours",
                Some(Resolution::Theirs) => "took theirs",
                Some(Resolution::Both) => "took both (ours, theirs)",
                Some(Resolution::BothReversed) => "took both (theirs, ours)",
                Some(Resolution::Base) => "took base",
                Some(Resolution::Custom(_)) => "custom",
            };
            format!("Conflict {} of {}: {what}", c + 1, m.conflict_count())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::process::Command;
    use turtlegit_core::git::conflict::list_conflicts as list;

    struct T {
        base: PathBuf,
        dir: PathBuf,
    }

    impl Drop for T {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn env_of(home: &Path) -> Vec<(OsString, OsString)> {
        let kv = |k: &str, v: &str| (OsString::from(k), OsString::from(v));
        vec![
            kv("GIT_CONFIG_NOSYSTEM", "1"),
            kv("GIT_CONFIG_GLOBAL", "/dev/null"),
            (OsString::from("HOME"), home.as_os_str().to_owned()),
            kv("GIT_AUTHOR_NAME", "A"),
            kv("GIT_AUTHOR_EMAIL", "a@example.com"),
            kv("GIT_COMMITTER_NAME", "C"),
            kv("GIT_COMMITTER_EMAIL", "c@example.com"),
            kv("GIT_EDITOR", "true"),
            kv("LC_ALL", "C"),
        ]
    }

    impl T {
        fn new(tag: &str) -> Self {
            let base =
                std::env::temp_dir().join(format!("tg-mergeed-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let dir = base.join("work");
            std::fs::create_dir_all(&dir).unwrap();
            let base = base.canonicalize().unwrap();
            let dir = base.join("work");
            let t = T { base, dir };
            t.git(&["init", "-q", "-b", "main"]);
            t
        }

        fn cmd(&self, args: &[&str]) -> std::process::Output {
            let mut c = Command::new("git");
            c.args(args).current_dir(&self.dir);
            for (k, v) in env_of(&self.base) {
                c.env(k, v);
            }
            c.output().unwrap()
        }

        fn git(&self, args: &[&str]) -> String {
            let o = self.cmd(args);
            assert!(
                o.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8_lossy(&o.stdout).into_owned()
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            std::fs::write(self.dir.join(name), bytes).unwrap();
        }

        fn commit(&self, msg: &str) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", msg]);
        }

        fn repo(&self) -> ConflictRepo {
            ConflictRepo::open(git_service(), &self.dir, None)
                .unwrap()
                .with_env(env_of(&self.base))
        }

        /// `file` has `base` on main, `ours` on main and `theirs` on topic; then merge topic
        /// (conflicting).
        fn conflict(&self, file: &str, base: &[u8], ours: &[u8], theirs: &[u8]) {
            self.write(file, base);
            self.commit("base");
            self.git(&["checkout", "-q", "-b", "topic"]);
            self.write(file, theirs);
            self.commit("theirs");
            self.git(&["checkout", "-q", "main"]);
            self.write(file, ours);
            self.commit("ours");
            let o = self.cmd(&["merge", "topic"]);
            assert!(!o.status.success(), "merge unexpectedly clean");
        }

        fn unmerged(&self) -> String {
            self.git(&["ls-files", "-u"])
        }

        fn read(&self, name: &str) -> Vec<u8> {
            std::fs::read(self.dir.join(name)).unwrap()
        }
    }

    const BASE: &str = "a\nb\nc\nd\ne\nf\ng\nh\ni\n";
    const OURS: &str = "a\nB1\nc\nd\nE1\nf\ng\nH1\ni\n";
    const THEIRS: &str = "a\nB2\nc\nd\nE2\nf\ng\nh\ni\n";

    fn text_model(t: &T, file: &str) -> (MergeModel, ConflictedFile) {
        match prepare(&t.repo(), Path::new(file), false, None).unwrap() {
            Prepared::Text(d) => (MergeModel::new(d.merge, marker_style(&d.context)), d.file),
            other => panic!("expected the text editor, got {other:?}"),
        }
    }

    #[test]
    fn resolve_text_conflicts_through_the_model_and_mark_resolved() {
        let t = T::new("text");
        t.conflict("f.txt", BASE.as_bytes(), OURS.as_bytes(), THEIRS.as_bytes());
        let (mut m, file) = text_model(&t, "f.txt");
        assert_eq!(m.conflict_count(), 2);
        assert!(m.mark_check(file.marker_size).message().is_some());

        m.resolve(0, Some(Resolution::Ours));
        // save keeps the index conflicted and writes markers for the open conflict
        let text = m.output_text();
        write_file(&t.repo(), Path::new("f.txt"), text.as_bytes()).unwrap();
        let saved = String::from_utf8(t.read("f.txt")).unwrap();
        assert!(
            saved.contains("B1\n") && saved.contains("<<<<<<< "),
            "{saved}"
        );
        assert!(!t.unmerged().is_empty(), "save must not stage");

        m.resolve(1, Some(Resolution::Both));
        assert_eq!(m.mark_check(file.marker_size), MarkCheck::Ready);
        let out = m.output_text();
        write_resolved(&t.repo(), Path::new("f.txt"), out.as_bytes(), None).unwrap();
        assert_eq!(
            String::from_utf8(t.read("f.txt")).unwrap(),
            "a\nB1\nc\nd\nE1\nE2\nf\ng\nH1\ni\n"
        );
        assert!(t.unmerged().is_empty());
        assert!(list(&t.repo(), None).unwrap().is_empty());
        t.git(&["commit", "-q", "--no-edit"]);
        assert_eq!(t.git(&["status", "--porcelain"]), "");
    }

    #[test]
    fn take_all_theirs_and_undo() {
        let t = T::new("all");
        t.conflict("f.txt", BASE.as_bytes(), OURS.as_bytes(), THEIRS.as_bytes());
        let (mut m, _) = text_model(&t, "f.txt");
        m.resolve_all_unresolved(Resolution::Theirs);
        assert!(m.undo());
        assert_eq!(m.unresolved(), 2);
        m.redo();
        write_resolved(
            &t.repo(),
            Path::new("f.txt"),
            m.output_text().as_bytes(),
            None,
        )
        .unwrap();
        // ours changed h->H1 where theirs did not: kept; conflicts take theirs
        assert_eq!(
            String::from_utf8(t.read("f.txt")).unwrap(),
            "a\nB2\nc\nd\nE2\nf\ng\nH1\ni\n"
        );
        assert!(t.unmerged().is_empty());
    }

    #[test]
    fn manual_edit_warns_on_markers_then_marks() {
        let t = T::new("manual");
        t.conflict("f.txt", BASE.as_bytes(), OURS.as_bytes(), THEIRS.as_bytes());
        let (mut m, file) = text_model(&t, "f.txt");
        let start = m.start_manual().unwrap();
        assert!(start.contains("<<<<<<<"));
        assert!(matches!(
            m.mark_check(file.marker_size),
            MarkCheck::Warn { markers: true, .. }
        ));
        m.edit_manual("hand merged\n".into());
        assert_eq!(m.mark_check(file.marker_size), MarkCheck::Ready);
        write_resolved(
            &t.repo(),
            Path::new("f.txt"),
            m.output_text().as_bytes(),
            None,
        )
        .unwrap();
        assert_eq!(t.read("f.txt"), b"hand merged\n");
        assert!(t.unmerged().is_empty());
    }

    #[test]
    fn crlf_file_keeps_its_line_endings() {
        let t = T::new("crlf");
        let crlf = |s: &str| s.replace('\n', "\r\n").into_bytes();
        t.conflict("w.txt", &crlf(BASE), &crlf(OURS), &crlf(THEIRS));
        let (mut m, _) = text_model(&t, "w.txt");
        m.resolve_all_unresolved(Resolution::Ours);
        write_resolved(
            &t.repo(),
            Path::new("w.txt"),
            m.output_text().as_bytes(),
            None,
        )
        .unwrap();
        assert_eq!(
            t.read("w.txt"),
            crlf("a\nB1\nc\nd\nE1\nf\ng\nH1\ni\n"),
            "all lines stay CRLF"
        );
        // manual mode converts typed LF back to CRLF
        let t2 = T::new("crlf2");
        t2.conflict("w.txt", &crlf(BASE), &crlf(OURS), &crlf(THEIRS));
        let (mut m, _) = text_model(&t2, "w.txt");
        m.start_manual();
        m.edit_manual("x\ny\n".into());
        assert_eq!(m.output_text(), "x\r\ny\r\n");
    }

    #[test]
    fn add_add_has_empty_base_and_a_note() {
        let t = T::new("addadd");
        t.write("keep.txt", b"k\n");
        t.commit("init");
        t.git(&["checkout", "-q", "-b", "topic"]);
        t.write("n.txt", b"theirs line\n");
        t.commit("theirs");
        t.git(&["checkout", "-q", "main"]);
        t.write("n.txt", b"ours line\n");
        t.commit("ours");
        assert!(!t.cmd(&["merge", "topic"]).status.success());
        match prepare(&t.repo(), Path::new("n.txt"), false, None).unwrap() {
            Prepared::Text(d) => {
                assert!(d.notes.iter().any(|n| n.contains("no common base")));
                assert!(d.file.base.is_none());
                let mut m = MergeModel::new(d.merge, marker_style(&d.context));
                assert_eq!(m.conflict_count(), 1);
                m.resolve_all_unresolved(Resolution::BothReversed);
                write_resolved(
                    &t.repo(),
                    Path::new("n.txt"),
                    m.output_text().as_bytes(),
                    None,
                )
                .unwrap();
                assert_eq!(t.read("n.txt"), b"theirs line\nours line\n");
            }
            other => panic!("{other:?}"),
        }
        assert!(t.unmerged().is_empty());
    }

    #[test]
    fn delete_modify_offers_keep_or_delete() {
        let t = T::new("delmod");
        t.conflict_delete_modify();
        let p = prepare(&t.repo(), Path::new("f.txt"), false, None).unwrap();
        let Prepared::Message(m) = p else {
            panic!("expected message")
        };
        assert!(m.text.contains("Deleted by us"), "{}", m.text);
        let kinds: Vec<_> = m.choices.iter().map(|c| c.0).collect();
        assert_eq!(kinds, [Choice::Keep, Choice::Delete]);
        let file = m.file.unwrap();
        apply_choice(&t.repo(), &file, Choice::Keep, None).unwrap();
        assert_eq!(t.read("f.txt"), b"a\nmodified by them\n");
        assert!(t.unmerged().is_empty());

        let t = T::new("delmod2");
        t.conflict_delete_modify();
        let Prepared::Message(m) = prepare(&t.repo(), Path::new("f.txt"), false, None).unwrap()
        else {
            panic!()
        };
        apply_choice(&t.repo(), &m.file.unwrap(), Choice::Delete, None).unwrap();
        assert!(!t.dir.join("f.txt").exists());
        assert!(t.unmerged().is_empty());
    }

    impl T {
        /// main deletes f.txt, topic modifies it.
        fn conflict_delete_modify(&self) {
            self.write("f.txt", b"a\nb\n");
            self.commit("base");
            self.git(&["checkout", "-q", "-b", "topic"]);
            self.write("f.txt", b"a\nmodified by them\n");
            self.commit("theirs");
            self.git(&["checkout", "-q", "main"]);
            self.git(&["rm", "-q", "f.txt"]);
            self.git(&["commit", "-q", "-m", "delete"]);
            assert!(!self.cmd(&["merge", "topic"]).status.success());
        }
    }

    #[test]
    fn binary_conflict_takes_a_whole_side() {
        let t = T::new("bin");
        t.conflict("b.bin", b"base\0\x01", b"ours\0\x02", b"theirs\0\x03");
        let Prepared::Message(m) = prepare(&t.repo(), Path::new("b.bin"), false, None).unwrap()
        else {
            panic!("binary must not open the text editor")
        };
        let kinds: Vec<_> = m.choices.iter().map(|c| c.0).collect();
        assert_eq!(kinds, [Choice::Ours, Choice::Theirs]);
        apply_choice(&t.repo(), &m.file.unwrap(), Choice::Theirs, None).unwrap();
        assert_eq!(t.read("b.bin"), b"theirs\0\x03");
        assert!(t.unmerged().is_empty());
    }

    #[test]
    fn non_utf8_text_falls_back_to_whole_file_choice() {
        let t = T::new("latin1");
        t.conflict(
            "l.txt",
            b"caf\xe9\nx\n",
            b"caf\xe9\nours\n",
            b"caf\xe9\ntheirs\n",
        );
        let p = prepare(&t.repo(), Path::new("l.txt"), false, None).unwrap();
        assert!(matches!(p, Prepared::Message(m) if m.choices.len() == 2));
    }

    #[test]
    fn not_conflicted_path_gives_a_message() {
        let t = T::new("clean");
        t.write("a.txt", b"x\n");
        t.commit("init");
        let p = prepare(&t.repo(), Path::new("a.txt"), false, None).unwrap();
        assert!(
            matches!(p, Prepared::Message(m) if m.text.contains("not in conflict") && m.choices.is_empty())
        );
    }

    #[test]
    fn whitespace_option_changes_the_merge() {
        let t = T::new("ws");
        t.conflict("w.txt", b"a\nb\nc\n", b"a\n  b\nc\n", b"a\nB\nc\n");
        let exact = prepare(&t.repo(), Path::new("w.txt"), false, None).unwrap();
        let ignoring = prepare(&t.repo(), Path::new("w.txt"), true, None).unwrap();
        let count = |p: Prepared| match p {
            Prepared::Text(d) => d.merge.conflict_count(),
            other => panic!("{other:?}"),
        };
        assert_eq!(count(exact), 1);
        assert_eq!(count(ignoring), 0, "ours only re-indented: theirs wins");
    }

    #[test]
    fn rebase_context_is_swapped() {
        let t = T::new("rebase");
        t.write("f.txt", BASE.as_bytes());
        t.commit("base");
        t.git(&["checkout", "-q", "-b", "topic"]);
        t.write("f.txt", THEIRS.as_bytes());
        t.commit("topic change");
        t.git(&["checkout", "-q", "main"]);
        t.write("f.txt", OURS.as_bytes());
        t.commit("main change");
        t.git(&["checkout", "-q", "topic"]);
        assert!(!t.cmd(&["rebase", "main"]).status.success());
        match prepare(&t.repo(), Path::new("f.txt"), false, None).unwrap() {
            Prepared::Text(d) => {
                assert!(d.context.swapped);
                assert!(subtitle(&d.context, &d.notes).starts_with("Rebase:"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn marker_labels_use_branch_names() {
        let t = T::new("labels");
        t.conflict("f.txt", BASE.as_bytes(), OURS.as_bytes(), THEIRS.as_bytes());
        let (m, _) = text_model(&t, "f.txt");
        let text = m.output_text();
        assert!(text.contains("<<<<<<< main"), "{text}");
        assert!(text.contains(">>>>>>> topic"), "{text}");
    }

    #[test]
    fn hunk_state_text() {
        let merge = merge3("a\n", "b\n", "c\n", &Merge3Options::default());
        let mut m = MergeModel::new(merge, MarkerStyle::default());
        assert_eq!(hunk_state(&m), "Conflict 1 of 1: unresolved");
        m.resolve_current(Some(Resolution::Base));
        assert_eq!(hunk_state(&m), "Conflict 1 of 1: took base");
        m.start_manual();
        assert_eq!(hunk_state(&m), "Manual edit mode");
        assert_eq!(hunk_state(&MergeModel::default()), "No conflicts");
    }

    struct Fake(Option<FileStatus>);
    impl StatusProvider for Fake {
        fn status_of(&self, _: &Path) -> Option<FileStatus> {
            self.0
        }
        fn branch_of(&self, _: &Path) -> Option<String> {
            None
        }
    }

    #[test]
    fn menu_entry_only_for_conflicted_selection() {
        let ctx = |target| MenuContext {
            action: ActionContext {
                cwd: PathBuf::from("/r"),
                cursor: Some(PathBuf::from("/r/f.txt")),
                ..Default::default()
            },
            target,
        };
        let conflicted = ResolveMenu {
            status: Arc::new(Fake(Some(FileStatus::Conflicted))),
        };
        assert_eq!(
            conflicted.entries(&ctx(MenuTarget::Selection)),
            [MenuEntry::item("Open merge editor...", RESOLVE)]
        );
        assert!(conflicted.entries(&ctx(MenuTarget::Background)).is_empty());
        let clean = ResolveMenu {
            status: Arc::new(Fake(Some(FileStatus::Modified))),
        };
        assert!(clean.entries(&ctx(MenuTarget::Selection)).is_empty());
        let unknown = ResolveMenu {
            status: Arc::new(Fake(None)),
        };
        assert!(unknown.entries(&ctx(MenuTarget::Selection)).is_empty());
    }
}
