//! Choosing a commit: live resolution of what the user typed ([`RevLive`]) and the "Find
//! commit" search dialog ([`open_search`]), shared by every dialog that takes a revision through
//! the `RevisionPicker` widget (`ui/widgets/revpicker.slint`).
//!
//! Host recipe (see `git_switch.rs`):
//!
//! ```ignore
//! let live = RevLive::new(app, root.clone(), |text, state| { /* set rev-info on the dialog */ });
//! dlg.on_ref_edited(move |t| live.request(&t));            // after the controller update
//! dlg.on_find_clicked(move || open_search(&app, root.clone(), picker_state, |hash| { /* set text */ }));
//! ```
//!
//! All git work runs on the task runner (cancel-aware); the rules and parsing are in
//! `turtlegit_core::git::commit_search`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use turtlegit_core::git::commit_search::{
    resolve_commit, search_page, ResolvedRev, SearchFilter, SearchHit, SearchPage, SearchScope,
};
use turtlegit_core::git::refpicker::RefPickerState;
use turtlegit_core::tasks::{TaskHandle, TaskOutcome};

use super::git_common::{git_service, report_err};
use crate::app::AppHandle;
use crate::widgets::refpicker::RefPickerController;
use crate::{CommitSearchDialog, HitRow};

// ---------------------------------------------------------------------------------------------
// Live resolution
// ---------------------------------------------------------------------------------------------

/// Outcome of resolving the typed text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevState {
    /// Nothing typed.
    Empty,
    Ok(ResolvedRev),
    Err(String),
}

impl RevState {
    /// `(text, kind)` for the `RevisionPicker`'s `info` / `info-kind` (0 none, 1 ok, 2 error).
    pub fn info(&self) -> (String, i32) {
        match self {
            RevState::Empty => (String::new(), 0),
            RevState::Ok(r) => (r.describe(), 1),
            RevState::Err(e) => (e.clone(), 2),
        }
    }
}

type Sink = Rc<dyn Fn(&str, RevState)>;

thread_local! {
    static SINKS: RefCell<HashMap<u64, Sink>> = RefCell::new(HashMap::new());
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Debounced, cancel-aware `rev-parse` of the text in a revision field. UI thread only.
pub struct RevLive {
    id: u64,
    app: AppHandle,
    root: PathBuf,
    gen: Arc<AtomicU64>,
    timer: Timer,
    task: Rc<RefCell<Option<TaskHandle>>>,
}

impl RevLive {
    /// `deliver(text, state)` runs on the UI thread, only for the latest request.
    pub fn new(
        app: &AppHandle,
        root: PathBuf,
        deliver: impl Fn(&str, RevState) + 'static,
    ) -> Rc<Self> {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        SINKS.with(|s| s.borrow_mut().insert(id, Rc::new(deliver)));
        Rc::new(Self {
            id,
            app: app.clone(),
            root,
            gen: Arc::new(AtomicU64::new(0)),
            timer: Timer::default(),
            task: Rc::new(RefCell::new(None)),
        })
    }

    /// Resolve `text` soon (after a short pause in typing); an older request is dropped.
    pub fn request(&self, text: &str) {
        let my = self.gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.timer.stop();
        if let Some(t) = self.task.borrow_mut().take() {
            t.cancel();
        }
        if text.trim().is_empty() {
            Self::deliver(self.id, text, RevState::Empty);
            return;
        }
        let (app, root, gen, id, text) = (
            self.app.clone(),
            self.root.clone(),
            Arc::clone(&self.gen),
            self.id,
            text.to_string(),
        );
        let cell = Rc::clone(&self.task);
        self.timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(180),
            move || {
                let (t_job, root_job) = (text.clone(), root.clone());
                let (app_done, gen_done, t_done) = (app.clone(), Arc::clone(&gen), text.clone());
                let h = app.runner.spawn(
                    "git-rev-resolve",
                    move |c| resolve_commit(&git_service(), &root_job, &t_job, Some(c)),
                    move |outcome| {
                        let state = match outcome {
                            TaskOutcome::Done(Ok(Ok(r))) => RevState::Ok(r),
                            TaskOutcome::Done(Ok(Err(e))) => RevState::Err(e),
                            TaskOutcome::Done(Err(e)) => RevState::Err(e.to_string()),
                            TaskOutcome::Panicked(m) => RevState::Err(m),
                            TaskOutcome::Cancelled => return,
                        };
                        let _ = app_done.window.upgrade_in_event_loop(move |_| {
                            if gen_done.load(Ordering::SeqCst) == my {
                                RevLive::deliver(id, &t_done, state);
                            }
                        });
                    },
                );
                *cell.borrow_mut() = Some(h);
            },
        );
    }

    fn deliver(id: u64, text: &str, state: RevState) {
        let sink = SINKS.with(|s| s.borrow().get(&id).cloned());
        if let Some(f) = sink {
            f(text, state);
        }
    }
}

impl Drop for RevLive {
    fn drop(&mut self) {
        self.gen.fetch_add(1, Ordering::SeqCst);
        if let Some(t) = self.task.borrow_mut().take() {
            t.cancel();
        }
        SINKS.with(|s| s.borrow_mut().remove(&self.id));
    }
}

// ---------------------------------------------------------------------------------------------
// Search dialog
// ---------------------------------------------------------------------------------------------

const PAGE: usize = 50;

struct State {
    app: AppHandle,
    root: PathBuf,
    picker: RefPickerController,
    model: Rc<VecModel<HitRow>>,
    hits: RefCell<Vec<SearchHit>>,
    /// Filter of the rows shown (used by "load more").
    filter: RefCell<SearchFilter>,
    gen: Cell<u64>,
    task: RefCell<Option<TaskHandle>>,
    on_pick: Rc<dyn Fn(String)>,
}

thread_local! {
    static OPEN: RefCell<Option<(CommitSearchDialog, Rc<State>)>> = const { RefCell::new(None) };
}

fn current() -> Option<(CommitSearchDialog, Rc<State>)> {
    OPEN.with(|o| {
        o.borrow()
            .as_ref()
            .map(|(d, s)| (d.clone_strong(), Rc::clone(s)))
    })
}

fn close() {
    let taken = OPEN.with(|o| o.borrow_mut().take());
    if let Some((d, s)) = taken {
        if let Some(t) = s.task.borrow_mut().take() {
            t.cancel();
        }
        let _ = d.hide();
        // Usually called from one of the dialog's own callbacks: drop it a turn later.
        slint::Timer::single_shot(Duration::ZERO, move || drop(d));
    }
}

fn row_of(h: &SearchHit) -> HitRow {
    HitRow {
        short: h.short.clone().into(),
        subject: h.subject.clone().into(),
        author: h.author.clone().into(),
        date: h.date.clone().into(),
        refs: h.refs.clone().into(),
    }
}

fn filter_of(dlg: &CommitSearchDialog, st: &State) -> SearchFilter {
    let scope = if dlg.get_all_branches() {
        SearchScope::All
    } else {
        let t = st.picker.text();
        if t.trim().is_empty() {
            SearchScope::Head
        } else {
            SearchScope::Rev(t.trim().to_string())
        }
    };
    SearchFilter {
        scope,
        since: dlg.get_since().to_string(),
        until: dlg.get_until().to_string(),
        message: dlg.get_message().to_string(),
        all_words: dlg.get_all_words(),
        author: dlg.get_author().to_string(),
        path: dlg.get_path().to_string(),
        hide_merges: dlg.get_hide_merges(),
    }
}

/// Branch / tag list for the search dialog's branch field, taken from a host dialog's picker.
pub fn search_refs(picker: &RefPickerController) -> RefPickerState {
    let mut st = picker.with_state(Clone::clone);
    st.set_text("");
    st
}

/// Name suggested for a branch created at a picked commit: `Branch_` + the first 12 id characters.
pub fn suggested_branch_name(hash: &str) -> String {
    format!("Branch_{}", hash.chars().take(12).collect::<String>())
}

/// True when `name` is empty or was itself suggested by [`suggested_branch_name`], so a new
/// pick may replace it without overwriting something the user typed.
pub fn name_is_replaceable(name: &str) -> bool {
    let n = name.trim();
    n.is_empty() || n.starts_with("Branch_")
}

/// Open the search dialog. `on_pick(full_hash)` runs when the user selects a commit; the
/// dialog closes itself. Only one search dialog exists at a time.
pub fn open_search(
    app: &AppHandle,
    root: PathBuf,
    refs: RefPickerState,
    on_pick: impl Fn(String) + 'static,
) {
    if let Some((d, _)) = current() {
        let _ = d.show(); // bring it up again
        return;
    }
    let dlg = match crate::theme::themed(CommitSearchDialog::new()) {
        Ok(d) => d,
        Err(e) => {
            report_err(app, "Find commit", e);
            return;
        }
    };
    let picker = RefPickerController::from_state(refs);
    let model = Rc::new(VecModel::<HitRow>::default());
    dlg.set_ref_rows(picker.rows());
    dlg.set_hits(ModelRc::from(model.clone()));
    let state = Rc::new(State {
        app: app.clone(),
        root,
        picker,
        model,
        hits: RefCell::new(Vec::new()),
        filter: RefCell::new(SearchFilter::default()),
        gen: Cell::new(0),
        task: RefCell::new(None),
        on_pick: Rc::new(on_pick),
    });

    dlg.on_ref_edited(|t| {
        if let Some((_, s)) = current() {
            s.picker.type_text(&t);
        }
    });
    dlg.on_ref_chosen(|row| {
        if let Some((d, s)) = current() {
            if let Some(t) = s.picker.choose(row) {
                d.set_ref_text(t.into());
            }
        }
    });
    dlg.on_search(|| run(true));
    dlg.on_load_more(|| run(false));
    dlg.on_pick(pick);
    dlg.on_cancelled(close);
    dlg.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    if let Err(e) = dlg.show() {
        report_err(app, "Find commit", e);
        return;
    }
    OPEN.with(|o| *o.borrow_mut() = Some((dlg, state)));
    // Show the default results right away (same as pressing Search).
    run(true);
}

fn pick(i: i32) {
    let Some((_, st)) = current() else { return };
    let hash = usize::try_from(i)
        .ok()
        .and_then(|i| st.hits.borrow().get(i).map(|h| h.hash.clone()));
    let Some(hash) = hash else { return };
    let cb = Rc::clone(&st.on_pick);
    close();
    cb(hash);
}

/// Start a search (`reset`) or load the next page with the same filter.
fn run(reset: bool) {
    let Some((dlg, st)) = current() else { return };
    if dlg.get_busy() {
        return;
    }
    let (filter, skip) = if reset {
        let f = filter_of(&dlg, &st);
        *st.filter.borrow_mut() = f.clone();
        (f, 0)
    } else {
        (st.filter.borrow().clone(), st.hits.borrow().len())
    };
    dlg.set_busy(true);
    dlg.set_error("".into());
    dlg.set_status("Searching...".into());
    let my = st.gen.get() + 1;
    st.gen.set(my);
    let root = st.root.clone();
    let app = st.app.clone();
    let h = st.app.runner.spawn(
        "git-commit-search",
        move |c| search_page(&git_service(), &root, &filter, skip, PAGE, Some(c)),
        move |outcome| {
            let res: Result<SearchPage, String> = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(m) => Err(m),
                TaskOutcome::Cancelled => return,
            };
            let _ = app
                .window
                .upgrade_in_event_loop(move |_| deliver(my, reset, res));
        },
    );
    *st.task.borrow_mut() = Some(h);
}

fn deliver(my: u64, reset: bool, res: Result<SearchPage, String>) {
    let Some((dlg, st)) = current() else { return };
    if st.gen.get() != my {
        return;
    }
    dlg.set_busy(false);
    match res {
        Err(e) => {
            dlg.set_error(e.into());
            dlg.set_status("".into());
            if reset {
                st.hits.borrow_mut().clear();
                st.model.set_vec(Vec::new());
                dlg.set_cursor(-1);
                dlg.set_more(false);
            }
        }
        Ok(page) => {
            if reset {
                st.hits.borrow_mut().clear();
                st.model.set_vec(Vec::new());
                dlg.set_cursor(-1);
            }
            for h in &page.hits {
                st.model.push(row_of(h));
            }
            st.hits.borrow_mut().extend(page.hits);
            dlg.set_more(page.more);
            let n = st.hits.borrow().len();
            dlg.set_status(
                match (n, page.more) {
                    (0, _) => "No commits match".to_string(),
                    (n, true) => format!("{n} commits shown, more available (Load more)"),
                    (1, false) => "1 commit".to_string(),
                    (n, false) => format!("{n} commits"),
                }
                .into(),
            );
            if reset && n > 0 {
                dlg.set_cursor(0);
                dlg.invoke_focus_list();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn suggested_name_uses_twelve_chars() {
        assert_eq!(
            super::suggested_branch_name("8ac598cfd0917777aaaa"),
            "Branch_8ac598cfd091"
        );
        assert!(super::name_is_replaceable(""));
        assert!(super::name_is_replaceable("Branch_1234"));
        assert!(!super::name_is_replaceable("feature/x"));
    }
}
