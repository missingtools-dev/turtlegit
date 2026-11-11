//! Command progress/log window shared by every git dialog (clone, push, pull, ...).
//!
//! ```ignore
//! use turtlegit_core::git::progress::{GitStep, RunResult};
//! use crate::dialogs::git_progress::GitProgressWindow;
//!
//! let steps = vec![
//!     GitStep::new(fetch_cmd).label("Fetch origin"),
//!     GitStep::new(merge_cmd).label("Merge"),
//! ];
//! GitProgressWindow::run(&app, "Pull", steps, move |result: RunResult| {
//!     // Runs on the UI thread, once, after the last step (success, failure or cancel).
//!     app.refresh_panes();
//! });
//! ```
//!
//! * Steps run sequentially on the app's `TaskRunner` through the streaming runner
//!   (`turtlegit_core::git::stream`), so output appears live. Add `--progress` to network
//!   commands to get percentage lines; they drive the progress bar and replace each other in
//!   the log instead of piling up. Without percentages the bar is indeterminate.
//! * Stops at the first failing step unless the step is `continue_on_error()`.
//! * Buttons: Cancel (sets the task's cancel flag, the child git is killed), Close (enabled
//!   when finished), Copy log, "Close automatically when done". Closing the window while a
//!   command runs cancels it. The checkbox state is remembered for the session (not saved to
//!   disk); `GitProgressOptions::auto_close` overrides the initial value for one window.
//! * The window closes itself after a *successful* run when the box is ticked
//!   ([`should_auto_close`]); `on_finished` is still called.
//! * Network commands need credentials plumbing: build them with
//!   `features::git_common::network_command`.
//! * The window is non-modal and independent of the host dialog; the host may close itself
//!   right after calling `run`.

#![allow(dead_code)] // consumed by the git dialogs (steps 2.5 - 2.13)

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use turtlegit_core::git::progress::{
    run_steps, should_auto_close, GitStep, LogKind, LogLine, RunEvent, RunResult, RunStatus,
    StreamExecutor,
};
use turtlegit_core::git::GitService;
use turtlegit_core::tasks::{TaskHandle, TaskOutcome};

use crate::app::AppHandle;
use crate::{GitProgressDialog, LogRow};

/// Keep at most this many rows; the oldest are dropped in blocks.
const MAX_LOG_ROWS: usize = 20_000;
const DROP_BLOCK: usize = 2_000;

/// Remembered for the session: the last state of the "Close automatically" box.
static AUTO_CLOSE: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Strong handles of open windows (UI thread only): keeps them alive after `show()`.
    static OPEN: RefCell<Vec<(u64, GitProgressDialog)>> = const { RefCell::new(Vec::new()) };
}
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub struct GitProgressOptions {
    /// Git executable to use (default: `git` from PATH).
    pub service: Option<GitService>,
    /// Initial state of "Close automatically when done" (default: last user choice).
    pub auto_close: Option<bool>,
}

pub struct GitProgressWindow;

impl GitProgressWindow {
    /// Open the window and run `steps`. See the module docs.
    pub fn run(
        app: &AppHandle,
        title: &str,
        steps: Vec<GitStep>,
        on_finished: impl FnOnce(RunResult) + Send + 'static,
    ) {
        Self::run_with(
            app,
            title,
            steps,
            GitProgressOptions::default(),
            on_finished,
        );
    }

    pub fn run_with(
        app: &AppHandle,
        title: &str,
        steps: Vec<GitStep>,
        opts: GitProgressOptions,
        on_finished: impl FnOnce(RunResult) + Send + 'static,
    ) {
        let dialog = match crate::theme::themed(GitProgressDialog::new()) {
            Ok(d) => d,
            Err(e) => {
                tracing::error!("cannot open progress window: {e}");
                app.set_status(format!("Cannot open progress window: {e}"));
                on_finished(RunResult {
                    status: RunStatus::Failed {
                        step: 0,
                        exit_code: None,
                    },
                    steps: vec![],
                    log: e.to_string(),
                });
                return;
            }
        };
        dialog.set_heading(title.into());
        dialog.set_log(ModelRc::from(std::rc::Rc::new(
            VecModel::<LogRow>::default(),
        )));
        dialog.set_auto_close(
            opts.auto_close
                .unwrap_or_else(|| AUTO_CLOSE.load(Ordering::Relaxed)),
        );
        dialog.set_step_text(
            steps
                .first()
                .map(|s| s.display())
                .unwrap_or_default()
                .into(),
        );

        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let weak = dialog.as_weak();
        let pump = Arc::new(Pump::default());
        let slot: Arc<Mutex<Option<RunResult>>> = Arc::default();
        let svc = opts.service.unwrap_or_default();

        let handle: TaskHandle = {
            let (pump_w, pump_d) = (Arc::clone(&pump), Arc::clone(&pump));
            let (weak_w, weak_d) = (weak.clone(), weak.clone());
            let (slot_w, slot_d) = (Arc::clone(&slot), Arc::clone(&slot));
            app.runner.spawn(
                "git-progress",
                move |ctx| {
                    let mut exec = StreamExecutor::new(&svc, Some(ctx));
                    let result = run_steps(&mut exec, &steps, &mut |ev| pump_w.push(&weak_w, ev));
                    *slot_w.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                },
                move |outcome: TaskOutcome<()>| {
                    let taken = slot_d.lock().unwrap_or_else(|e| e.into_inner()).take();
                    let result = match (outcome, taken) {
                        (_, Some(r)) => r,
                        (TaskOutcome::Cancelled, None) => RunResult {
                            status: RunStatus::Cancelled,
                            steps: vec![],
                            log: String::new(),
                        },
                        (TaskOutcome::Panicked(m), None) => RunResult {
                            status: RunStatus::Failed {
                                step: 0,
                                exit_code: None,
                            },
                            steps: vec![],
                            log: m,
                        },
                        (TaskOutcome::Done(()), None) => RunResult {
                            status: RunStatus::Failed {
                                step: 0,
                                exit_code: None,
                            },
                            steps: vec![],
                            log: String::new(),
                        },
                    };
                    let _ = weak_d.upgrade_in_event_loop(move |dlg| {
                        apply_events(&dlg, pump_d.take());
                        finish(&dlg, id, &result);
                        on_finished(result);
                    });
                },
            )
        };

        dialog.on_cancel({
            let (handle, weak) = (handle.clone(), weak.clone());
            move || request_cancel(&handle, &weak)
        });
        dialog.on_close_clicked({
            let weak = weak.clone();
            move || close_window(&weak, id)
        });
        dialog.on_copy_log({
            let weak = weak.clone();
            move || {
                if let Some(d) = weak.upgrade() {
                    d.invoke_copy_to_clipboard(log_text(&d).into());
                }
            }
        });
        dialog.on_auto_close_toggled(|on| AUTO_CLOSE.store(on, Ordering::Relaxed));
        dialog.window().on_close_requested({
            let (handle, weak) = (handle, weak.clone());
            move || {
                match weak.upgrade() {
                    // Running: closing means cancelling; the window stays until git is gone.
                    Some(d) if d.get_state() == 0 => {
                        request_cancel(&handle, &weak);
                        slint::CloseRequestResponse::KeepWindowShown
                    }
                    _ => {
                        unregister(id);
                        slint::CloseRequestResponse::HideWindow
                    }
                }
            }
        });

        if let Err(e) = dialog.show() {
            tracing::error!("cannot show progress window: {e}");
        }
        OPEN.with(|o| o.borrow_mut().push((id, dialog)));
    }
}

/// Events queued by the worker and flushed to the UI thread in batches, so a chatty
/// command (thousands of lines) does not flood the event loop.
#[derive(Default)]
struct Pump {
    queue: Mutex<Vec<RunEvent>>,
    scheduled: AtomicBool,
}

impl Pump {
    fn push(self: &Arc<Self>, weak: &slint::Weak<GitProgressDialog>, ev: RunEvent) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ev);
        if !self.scheduled.swap(true, Ordering::AcqRel) {
            let pump = Arc::clone(self);
            let _ = weak.upgrade_in_event_loop(move |dlg| {
                pump.scheduled.store(false, Ordering::Release);
                apply_events(&dlg, pump.take());
            });
        }
    }

    fn take(&self) -> Vec<RunEvent> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn request_cancel(handle: &TaskHandle, weak: &slint::Weak<GitProgressDialog>) {
    handle.cancel();
    if let Some(d) = weak.upgrade() {
        d.set_status_text("Cancelling...".into());
    }
}

fn close_window(weak: &slint::Weak<GitProgressDialog>, id: u64) {
    if let Some(d) = weak.upgrade() {
        let _ = d.hide();
    }
    unregister(id);
}

fn unregister(id: u64) {
    // Dropping the handle can run while Slint is inside one of its callbacks; defer it.
    let _ = slint::invoke_from_event_loop(move || {
        OPEN.with(|o| o.borrow_mut().retain(|(i, _)| *i != id));
    });
}

fn log_text(dlg: &GitProgressDialog) -> String {
    let mut s = String::new();
    for r in dlg.get_log().iter() {
        s.push_str(&r.text);
        s.push('\n');
    }
    s
}

fn to_row(l: &LogLine) -> LogRow {
    LogRow {
        kind: row_kind(l.kind),
        // The monospace font has no tab glyph (git's "\tmodified:" lines showed a box).
        text: l.text.replace('\t', "    ").into(),
        stage: l.stage.clone().into(),
    }
}

/// Slint `LogRow.kind` order (documented in git_progress.slint).
fn row_kind(k: LogKind) -> i32 {
    match k {
        LogKind::Command => 0,
        LogKind::Stdout => 1,
        LogKind::Stderr => 2,
        LogKind::Progress => 3,
        LogKind::Warning => 4,
        LogKind::Error => 5,
        LogKind::Info => 6,
    }
}

fn apply_events(dlg: &GitProgressDialog, events: Vec<RunEvent>) {
    if events.is_empty() {
        return;
    }
    let model = dlg.get_log();
    let Some(vm) = model.as_any().downcast_ref::<VecModel<LogRow>>() else {
        return;
    };
    for ev in events {
        match ev {
            RunEvent::StepStarted { index, total, text } => {
                let t = if total > 1 {
                    format!("Step {} of {total}: {text}", index + 1)
                } else {
                    text
                };
                dlg.set_step_text(t.into());
            }
            RunEvent::Progress(None) => {
                dlg.set_progress(-1.0);
                dlg.set_stage_text("".into());
            }
            RunEvent::Progress(Some(p)) => {
                dlg.set_progress(f32::from(p.percent) / 100.0);
                dlg.set_stage_text(format!("{}: {}%", p.stage, p.percent).into());
            }
            RunEvent::Line(l) => {
                let row = to_row(&l);
                let replace = l.kind == LogKind::Progress
                    && vm.row_count() > 0
                    && vm
                        .row_data(vm.row_count() - 1)
                        .is_some_and(|last| last.kind == row.kind && last.stage == row.stage);
                if replace {
                    vm.set_row_data(vm.row_count() - 1, row);
                } else {
                    vm.push(row);
                }
            }
        }
    }
    if vm.row_count() > MAX_LOG_ROWS {
        for _ in 0..DROP_BLOCK {
            vm.remove(0);
        }
    }
}

fn finish(dlg: &GitProgressDialog, id: u64, result: &RunResult) {
    let (state, progress) = match result.status {
        RunStatus::Succeeded => (1, 1.0),
        RunStatus::Failed { .. } => (2, dlg.get_progress().max(0.0)),
        RunStatus::Cancelled => (3, dlg.get_progress().max(0.0)),
    };
    dlg.set_state(state);
    dlg.set_progress(progress);
    dlg.set_status_text(result.status_text().into());
    dlg.set_stage_text("".into());
    if should_auto_close(dlg.get_auto_close(), result) {
        close_window(&dlg.as_weak(), id);
    }
}
