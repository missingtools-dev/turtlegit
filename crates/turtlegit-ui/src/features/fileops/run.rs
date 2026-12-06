//! Running copy / move / delete on the task runner and presenting its progress,
//! conflicts and result.
//!
//! The worker thread and the UI thread only share [`Shared`]: the worker writes
//! progress and the final result into it and asks conflicts through the
//! [`ConflictBroker`]; a 100 ms UI timer ([`Run::tick`]) reads it, shows the
//! progress / conflict dialogs and finishes the run. No Slint object ever
//! crosses a thread boundary.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Timer, TimerMode};
use turtlegit_core::actions::PaneSide;
use turtlegit_core::admin::AdminSession;
use turtlegit_core::adminmode::{any_denied, fileop_from_admin, is_denied_message, op_summary};
use turtlegit_core::fileops::{
    self, Conflict, DeleteMode, FileOpError, OpSummary, Resolution, TransferOptions,
};
use turtlegit_core::opsupport::{
    self, count_tree, elide_middle, eta_secs, failed_lines, format_duration, format_remaining,
    fraction, summary_message, ConflictBroker, FileFacts, OpKind, PendingConflict, RateTracker,
    TransferMonitor, TransferStats,
};
use turtlegit_core::tasks::{Progress, TaskContext, TaskHandle, TaskOutcome};

use super::keep::{close_dialog, dispose, keep, release};
use super::prompts;
use crate::adminhub::{Retry, RetryOp};
use crate::app::AppHandle;
use crate::pane::local_utc_offset_secs;
use crate::widgets::table::{format_date, human_size};
use crate::{ConflictDialog, ProgressDialog};

/// Progress dialog appears only for operations that take longer than this (time spent waiting
/// for a conflict answer or paused does not count).
const SHOW_AFTER: Duration = Duration::from_millis(500);
/// The UI polls the worker's numbers at about 15 Hz; the worker never posts events to the UI.
const TICK: Duration = Duration::from_millis(66);
/// Characters of a path shown in the From / To lines before the middle is elided.
const PATH_CHARS: usize = 68;

// ------------------------------------------------------- pure presentation --

/// A new name typed in the conflict dialog: valid and not taken in `dir`.
pub fn check_new_name(dir: &Path, text: &str) -> Result<(), String> {
    fileops::validate_name(text).map_err(|e| e.to_string())?;
    if std::fs::symlink_metadata(dir.join(text)).is_ok() {
        return Err(format!("\"{text}\" exists as well"));
    }
    Ok(())
}

/// Fill the "already exists" dialog with the two sides.
pub fn fill_conflict(d: &ConflictDialog, info: &opsupport::ConflictInfo) {
    let utc = utc_offset();
    d.set_source_name(info.source.name.as_str().into());
    d.set_source_info(facts_info(&info.source, utc).into());
    d.set_target_name(info.target.name.as_str().into());
    d.set_target_info(facts_info(&info.target, utc).into());
    let (sh, th) = compare_hints(&info.source, &info.target);
    d.set_source_hint(sh.into());
    d.set_target_hint(th.into());
    let dir = info.target.path.parent().unwrap_or(Path::new("/"));
    d.set_target_dir(dir.display().to_string().into());
    let same = info.source.path == info.target.path;
    d.set_same_file(same);
    if same {
        d.set_suggested_name(
            fileops::free_name(dir, info.target.path.file_name().unwrap_or_default())
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
                .into(),
        );
    }
}

/// Show the buttons (after all properties are set, so the right one gets the focus).
fn conflict_ready(d: &ConflictDialog) {
    d.set_ready(true);
}

/// What the user chose when renaming onto an existing name.
pub enum RenameChoice {
    Overwrite,
    Rename(String),
    Cancel,
}

/// The same dialog for the inline rename: `path` was renamed to `new_name`, which exists.
/// `done` gets the answer once (on the UI thread).
pub fn rename_conflict(path: &Path, new_name: &str, done: impl Fn(RenameChoice) + 'static) {
    let target = path.with_file_name(new_name);
    let info = opsupport::ConflictInfo {
        source: FileFacts::of(path),
        target: FileFacts::of(&target),
    };
    let suggested = fileops::free_name(
        target.parent().unwrap_or(Path::new("/")),
        std::ffi::OsStr::new(new_name),
    )
    .file_name()
    .map(|n| n.to_string_lossy().into_owned())
    .unwrap_or_default();
    rename_conflict_with(info, new_name, &suggested, done);
}

/// [`rename_conflict`] with facts and a suggested name gathered by the caller (an administrator
/// tab asks its helper, because this process cannot `stat` protected paths).
pub fn rename_conflict_with(
    mut info: opsupport::ConflictInfo,
    new_name: &str,
    suggested: &str,
    done: impl Fn(RenameChoice) + 'static,
) {
    let Ok(d) = crate::theme::themed(ConflictDialog::new()) else {
        done(RenameChoice::Cancel);
        return;
    };
    info.source.name = format!("{} (renamed to \"{new_name}\")", info.source.name);
    fill_conflict(&d, &info);
    d.set_single(true);
    d.set_heading(format!("\"{new_name}\" already exists in this folder.").into());
    d.set_suggested_name(suggested.into());
    conflict_ready(&d);
    let id = keep(d.clone_strong());
    super::keep::set_modal(true);
    let done = Rc::new(done);
    let finish = {
        let (weak, done) = (d.as_weak(), Rc::clone(&done));
        let fired = Rc::new(Cell::new(false));
        move |c: RenameChoice| {
            if fired.replace(true) {
                return;
            }
            super::keep::close_modal(&weak, id);
            done(c);
        }
    };
    {
        let finish = finish.clone();
        d.on_resolved(move |c| {
            finish(if c == 0 {
                RenameChoice::Overwrite
            } else {
                RenameChoice::Cancel
            })
        });
    }
    {
        let (finish, weak) = (finish.clone(), d.as_weak());
        d.on_renamed(move |text| {
            let Some(d) = weak.upgrade() else { return };
            let dir = PathBuf::from(d.get_target_dir().as_str());
            match check_new_name(&dir, &text) {
                Ok(()) => finish(RenameChoice::Rename(text.to_string())),
                Err(e) => d.set_rename_error(e.into()),
            }
        });
    }
    d.window().on_close_requested(move || {
        finish(RenameChoice::Cancel);
        slint::CloseRequestResponse::HideWindow
    });
    if d.show().is_err() {
        super::keep::set_modal(false);
        release(id);
    }
}

/// Dialog answer number (see conflict.slint) -> core resolution.
pub fn resolution_from_choice(choice: i32) -> Resolution {
    match choice {
        0 => Resolution::Overwrite,
        1 => Resolution::Skip,
        2 => Resolution::KeepBoth,
        3 => Resolution::OverwriteAll,
        4 => Resolution::SkipAll,
        5 => Resolution::OverwriteOlderAll,
        _ => Resolution::Cancel,
    }
}

/// Hints under the two files of the conflict dialog: how the source compares to the target.
pub fn compare_hints(source: &FileFacts, target: &FileFacts) -> (String, String) {
    let mut s: Vec<&str> = Vec::new();
    let mut t: Vec<&str> = Vec::new();
    match (source.modified, target.modified) {
        (Some(a), Some(b)) if a > b => {
            s.push("Newer");
            t.push("Older");
        }
        (Some(a), Some(b)) if a < b => {
            s.push("Older");
            t.push("Newer");
        }
        (Some(_), Some(_)) => {
            s.push("Same date");
            t.push("Same date");
        }
        _ => {}
    }
    if !source.is_dir && !target.is_dir {
        if source.size > target.size {
            s.push("Larger");
            t.push("Smaller");
        } else if source.size < target.size {
            s.push("Smaller");
            t.push("Larger");
        }
    }
    (s.join(", "), t.join(", "))
}

fn facts_info(f: &FileFacts, utc: i64) -> String {
    let date = f.modified.map(|m| format_date(m, utc)).unwrap_or_default();
    if f.is_dir {
        format!("Folder    {date}")
    } else {
        format!("{}    {date}", human_size(f.size))
    }
}

/// Snapshot of the worker's progress.
#[derive(Debug, Clone, Default)]
pub struct Snap {
    pub done: u64,
    pub total: Option<u64>,
    pub message: String,
    /// Total bytes of a transfer (0 = progress counts items).
    pub bytes_total: u64,
}

/// `(amount, pace)` lines of the progress dialog.
pub fn progress_texts(s: &Snap, speed: Option<f64>) -> (String, String) {
    let total = s.total.unwrap_or(0);
    if s.bytes_total > 0 {
        let amount = format!("{} of {}", human_size(s.done), human_size(total));
        let pace = match speed {
            Some(v) if v > 0.0 => {
                let eta = eta_secs(s.done, total, Some(v))
                    .map(|e| format!(", {} left", format_duration(e)))
                    .unwrap_or_default();
                format!("{}/s{eta}", human_size(v as u64))
            }
            _ => String::new(),
        };
        (amount, pace)
    } else {
        (format!("{} of {total} items", s.done), String::new())
    }
}

/// Everything the copy / move status window shows, as plain data.
#[derive(Debug, Clone, PartialEq)]
pub struct TransferView {
    pub title_line: String,
    pub from: String,
    pub to: String,
    /// Complete paths (tooltips of the elided lines).
    pub from_full: String,
    pub to_full: String,
    pub multi: bool,
    pub file_fraction: f32,
    pub file_percent: String,
    pub total_fraction: f32,
    pub total_percent: String,
    pub files: String,
    pub bytes: String,
}

/// `Copy: 74.1 MiB/s, 5 s left`, `Copy: paused`, `Move: starting...`.
pub fn title_line(
    kind: OpKind,
    speed: Option<f64>,
    eta: Option<u64>,
    elapsed_secs: u64,
    paused: bool,
) -> String {
    let verb = kind.verb();
    if paused {
        return format!("{verb}: paused");
    }
    match (speed.filter(|v| *v > 0.0), eta) {
        (Some(v), Some(e)) => format!(
            "{verb}: {}/s, {} left",
            human_size(v as u64),
            format_remaining(e)
        ),
        (Some(v), None) => format!(
            "{verb}: {}/s, {}",
            human_size(v as u64),
            format_remaining(elapsed_secs)
        ),
        _ => format!("{verb}: starting..."),
    }
}

fn percent(f: f32) -> String {
    format!("{:.0} %", f * 100.0)
}

/// Whole-operation fraction: bytes, or files when there are no bytes (empty files only).
pub fn total_fraction(s: &TransferStats) -> f32 {
    if s.bytes_total > 0 {
        fraction(s.bytes_done, Some(s.bytes_total))
    } else {
        fraction(s.files_done, Some(s.files_total))
    }
}

pub fn transfer_view(
    kind: OpKind,
    s: &TransferStats,
    speed: Option<f64>,
    elapsed_secs: u64,
    paused: bool,
) -> TransferView {
    let total = total_fraction(s);
    let multi = s.files_total > 1;
    // One file: the single bar is the file bar; it shows the whole operation's number.
    let file = if multi {
        fraction(s.file_done, Some(s.file_total))
    } else {
        total
    };
    let eta = eta_secs(s.bytes_done, s.bytes_total, speed);
    TransferView {
        title_line: title_line(kind, speed, eta, elapsed_secs, paused),
        from_full: s.from.display().to_string(),
        to_full: s.to.display().to_string(),
        from: elide_middle(&s.from.display().to_string(), PATH_CHARS),
        to: elide_middle(&s.to.display().to_string(), PATH_CHARS),
        multi,
        file_fraction: file,
        file_percent: percent(file),
        total_fraction: total,
        total_percent: percent(total),
        files: format!("{} / {}", s.files_done, s.files_total),
        bytes: format!(
            "{} / {}",
            human_size(s.bytes_done),
            human_size(s.bytes_total)
        ),
    }
}

/// Status bar text of a copy / move: `Copy 41% (221 MiB / 540 MiB)`.
pub fn transfer_status(kind: OpKind, s: &TransferStats, paused: bool) -> String {
    let mut t = format!(
        "{} {:.0}% ({} / {})",
        kind.verb(),
        total_fraction(s) * 100.0,
        human_size(s.bytes_done),
        human_size(s.bytes_total)
    );
    if paused {
        t.push_str(" - paused");
    }
    t
}

// ------------------------------------------------------------- shared state --

enum Finish {
    Summary(OpSummary),
    Cancelled,
    Failed(String),
}

#[derive(Default)]
struct Shared {
    monitor: TransferMonitor,
    snap: Mutex<Snap>,
    broker: ConflictBroker,
    done: Mutex<Option<Finish>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn set_totals(&self, bytes: u64) {
        lock(&self.snap).bytes_total = bytes;
    }

    fn set_progress(&self, p: Progress) {
        let mut s = lock(&self.snap);
        s.done = p.done;
        s.total = p.total;
        s.message = p.message;
    }

    fn finish(&self, outcome: TaskOutcome<Result<OpSummary, FileOpError>>) {
        let f = match outcome {
            TaskOutcome::Done(Ok(s)) => Finish::Summary(s),
            TaskOutcome::Done(Err(FileOpError::Cancelled)) | TaskOutcome::Cancelled => {
                Finish::Cancelled
            }
            TaskOutcome::Done(Err(e)) => Finish::Failed(e.to_string()),
            TaskOutcome::Panicked(m) => Finish::Failed(format!("Internal error: {m}")),
        };
        *lock(&self.done) = Some(f);
    }
}

type Job = Box<dyn FnOnce(&TaskContext, &Shared) -> Result<OpSummary, FileOpError> + Send>;

// -------------------------------------------------------------- entry points --

pub fn start_transfer(
    app: &AppHandle,
    kind: OpKind,
    sources: Vec<PathBuf>,
    dest: PathBuf,
    new_name: Option<std::ffi::OsString>,
    side: PaneSide,
    keep_attrs: bool,
) {
    // A copy or move that starts or ends in an SFTP tab runs over the connection.
    if app.sftp.involves_remote(side) {
        start_transfer_sftp(app, kind, sources, dest, new_name, side, keep_attrs);
        return;
    }
    // A copy or move that starts or ends in an administrator tab runs in the helper.
    if let Some(session) = app.admin.transfer_session(side) {
        start_transfer_admin(
            app, session, kind, sources, dest, new_name, side, keep_attrs,
        );
        return;
    }
    let opts = TransferOptions {
        keep_attrs,
        target_owner: None,
    };
    let is_move = kind == OpKind::Move;
    let retry = app.admin.available().then(|| RetryOp::Transfer {
        kind,
        sources: sources.clone(),
        dest: dest.clone(),
        new_name: new_name.clone(),
        keep_attrs,
    });
    launch(
        app,
        kind,
        side,
        Vec::new(),
        retry,
        Box::new(move |ctx, shared| {
            let (_, bytes) = count_tree(&sources);
            shared.set_totals(bytes);
            let resolver = |c: &Conflict<'_>| shared.broker.ask(c, &|| ctx.is_cancelled());
            fileops::transfer_items_with(
                &sources,
                &dest,
                new_name.as_deref(),
                &resolver,
                ctx,
                is_move,
                &shared.monitor,
                &opts,
            )
        }),
    );
}

/// Copy / move through the administrator helper: the same status window, pause / resume / cancel
/// and "already exists" window as a local run. The helper relays the facts of a conflict (this
/// process cannot `stat` protected paths) and keeps owner and permissions when `keep_attrs` is set.
#[allow(clippy::too_many_arguments)]
fn start_transfer_admin(
    app: &AppHandle,
    session: Arc<AdminSession>,
    kind: OpKind,
    sources: Vec<PathBuf>,
    dest: PathBuf,
    new_name: Option<std::ffi::OsString>,
    side: PaneSide,
    keep_attrs: bool,
) {
    let is_move = kind == OpKind::Move;
    launch(
        app,
        kind,
        side,
        Vec::new(),
        None,
        Box::new(move |ctx, shared| {
            let resolver = |info: &opsupport::ConflictInfo| {
                shared.broker.ask_info(info.clone(), &|| ctx.is_cancelled())
            };
            session
                .transfer(
                    &sources,
                    &dest,
                    new_name.as_deref(),
                    is_move,
                    keep_attrs,
                    &resolver,
                    ctx,
                    &shared.monitor,
                )
                .map(op_summary)
                .map_err(fileop_from_admin)
        }),
    );
}

/// Copy / move between the panes where one of them shows an SFTP server (or both do): same
/// status window (with the speed), pause / resume / cancel and "already exists" window.
fn start_transfer_sftp(
    app: &AppHandle,
    kind: OpKind,
    sources: Vec<PathBuf>,
    dest: PathBuf,
    new_name: Option<std::ffi::OsString>,
    side: PaneSide,
    keep_attrs: bool,
) {
    let (src, dst) = (app.sftp.ep(side), app.sftp.ep(side.other()));
    let is_move = kind == OpKind::Move;
    launch(
        app,
        kind,
        side,
        Vec::new(),
        None,
        Box::new(move |ctx, shared| {
            let resolver = |info: &opsupport::ConflictInfo| {
                shared.broker.ask_info(info.clone(), &|| ctx.is_cancelled())
            };
            turtlegit_core::sftp::ops::transfer(
                &src,
                &dst,
                &sources,
                &dest,
                new_name.as_deref(),
                is_move,
                keep_attrs,
                &resolver,
                &|| ctx.is_cancelled(),
                &shared.monitor,
            )
        }),
    );
}

/// Permanent delete on an SFTP server.
fn start_delete_sftp(app: &AppHandle, paths: Vec<PathBuf>, side: PaneSide) {
    let ep = app.sftp.ep(side);
    let for_job = paths.clone();
    launch(
        app,
        OpKind::DeletePermanent,
        side,
        paths,
        None,
        Box::new(move |ctx, shared| {
            let total: u64 = for_job.iter().map(|p| ep.count(p).0).sum();
            let mut done = 0u64;
            let mut summary = OpSummary::default();
            for p in &for_job {
                if ctx.is_cancelled() {
                    return Err(FileOpError::Cancelled);
                }
                let r = ep.remove_tree(p, &mut |gone| {
                    if ctx.is_cancelled() {
                        return Err(FileOpError::Cancelled);
                    }
                    done += 1;
                    shared.set_progress(Progress {
                        done,
                        total: Some(total),
                        message: gone
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    });
                    Ok(())
                });
                match r {
                    Ok(()) => summary.done += 1,
                    Err(FileOpError::Cancelled) => return Err(FileOpError::Cancelled),
                    Err(e) => summary.failed.push((p.clone(), e.to_string())),
                }
            }
            Ok(summary)
        }),
    );
}

/// Permanent delete through the administrator helper.
fn start_delete_admin(
    app: &AppHandle,
    session: Arc<AdminSession>,
    paths: Vec<PathBuf>,
    side: PaneSide,
) {
    let for_job = paths.clone();
    launch(
        app,
        OpKind::DeletePermanent,
        side,
        paths,
        None,
        Box::new(move |ctx, shared| {
            session
                .delete(
                    &for_job,
                    false,
                    &|| ctx.is_cancelled(),
                    &mut |s: &TransferStats| {
                        shared.set_progress(Progress {
                            done: s.files_done,
                            total: Some(s.files_total),
                            message: s
                                .from
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                        });
                    },
                )
                .map(op_summary)
                .map_err(fileop_from_admin)
        }),
    );
}

/// Ctrl+V: copy `sources` into `dest`; items pasted into their own folder become
/// `Copy (N) - name` duplicates.
pub fn start_paste(
    app: &AppHandle,
    sources: Vec<PathBuf>,
    dest: PathBuf,
    side: PaneSide,
    keep_attrs: bool,
) {
    if let Some(session) = app.admin.transfer_session(side) {
        start_transfer_admin(
            app,
            session,
            OpKind::Copy,
            sources,
            dest,
            None,
            side,
            keep_attrs,
        );
        return;
    }
    let opts = TransferOptions {
        keep_attrs,
        target_owner: None,
    };
    let retry = app.admin.available().then(|| RetryOp::Transfer {
        kind: OpKind::Copy,
        sources: sources.clone(),
        dest: dest.clone(),
        new_name: None,
        keep_attrs,
    });
    launch(
        app,
        OpKind::Copy,
        side,
        Vec::new(),
        retry,
        Box::new(move |ctx, shared| {
            let (_, bytes) = count_tree(&sources);
            shared.set_totals(bytes);
            let resolver = |c: &Conflict<'_>| shared.broker.ask(c, &|| ctx.is_cancelled());
            fileops::paste_items_with(&sources, &dest, &resolver, ctx, &shared.monitor, &opts)
        }),
    );
}

pub fn start_delete(app: &AppHandle, mode: DeleteMode, paths: Vec<PathBuf>, side: PaneSide) {
    // A server has no trash: always permanent.
    if app.sftp.is_remote(side) {
        start_delete_sftp(app, paths, side);
        return;
    }
    // An administrator tab always deletes permanently, through the helper.
    if let Some(session) = app.admin.session(side) {
        start_delete_admin(app, session, paths, side);
        return;
    }
    let kind = match mode {
        DeleteMode::Trash => OpKind::Trash,
        DeleteMode::Permanent => OpKind::DeletePermanent,
    };
    let for_job = paths.clone();
    let retry = app.admin.available().then(|| RetryOp::Delete {
        paths: paths.clone(),
    });
    launch(
        app,
        kind,
        side,
        paths,
        retry,
        Box::new(move |ctx, _| fileops::delete_items(&for_job, mode, ctx)),
    );
}

thread_local! {
    /// The copy / move / delete in progress. Only one runs at a time: starting a second one is
    /// refused (see [`refuse_if_running`]), which keeps the status bar, the window and the
    /// destination folders unambiguous.
    static ACTIVE: RefCell<Option<std::rc::Weak<Run>>> = const { RefCell::new(None) };
}

fn active() -> Option<Rc<Run>> {
    ACTIVE
        .with(|a| a.borrow().as_ref().and_then(std::rc::Weak::upgrade))
        .filter(|r| !r.finished.get())
}

/// `Some(message)` when a file operation is still running (its window is brought back).
pub fn refuse_if_running() -> Option<String> {
    let r = active()?;
    r.show_window();
    Some(format!(
        "{} is still running: wait for it or cancel it first",
        r.kind.title()
    ))
}

/// Status text clicked: bring the window of the running operation back.
pub fn show_running_window() {
    if let Some(r) = active() {
        r.show_window();
    }
}

fn launch(
    app: &AppHandle,
    kind: OpKind,
    side: PaneSide,
    items: Vec<PathBuf>,
    retry: Option<RetryOp>,
    job: Job,
) {
    let shared = Arc::new(Shared::default());
    let (for_job, for_progress, for_done) = (
        Arc::clone(&shared),
        Arc::clone(&shared),
        Arc::clone(&shared),
    );
    let handle = app.runner.spawn_with_progress(
        kind.title(),
        move |ctx| job(ctx, &for_job),
        move |p| for_progress.set_progress(p),
        move |outcome| for_done.finish(outcome),
    );
    let run = Rc::new(Run {
        app: app.clone(),
        kind,
        side,
        items,
        retry,
        shared,
        handle,
        started: Instant::now(),
        dialog: RefCell::new(None),
        conflict: RefCell::new(None),
        rate: RefCell::new(RateTracker::new()),
        background: Cell::new(false),
        finished: Cell::new(false),
        idle: Cell::new(Duration::ZERO),
        idle_since: Cell::new(None),
        was_paused: Cell::new(false),
        timer: Timer::default(),
        id: Cell::new(0),
    });
    run.id.set(keep(Rc::clone(&run)));
    ACTIVE.with(|a| *a.borrow_mut() = Some(Rc::downgrade(&run)));
    if let Some(w) = app.window.upgrade() {
        w.on_status_clicked(show_running_window);
    }
    let weak = Rc::downgrade(&run);
    run.timer.start(TimerMode::Repeated, TICK, move || {
        if let Some(r) = weak.upgrade() {
            r.tick();
        }
    });
}

// ------------------------------------------------------------------ UI side --

struct Run {
    app: AppHandle,
    kind: OpKind,
    side: PaneSide,
    /// Items of a delete (for the trash follow-up).
    items: Vec<PathBuf>,
    /// What the "Retry as administrator" button repeats (None: not offered).
    retry: Option<RetryOp>,
    shared: Arc<Shared>,
    handle: TaskHandle,
    started: Instant,
    dialog: RefCell<Option<ProgressDialog>>,
    conflict: RefCell<Option<ConflictDialog>>,
    rate: RefCell<RateTracker>,
    background: Cell<bool>,
    finished: Cell<bool>,
    /// Time spent paused or waiting for a conflict answer (not counted as working time).
    idle: Cell<Duration>,
    idle_since: Cell<Option<Instant>>,
    was_paused: Cell<bool>,
    timer: Timer,
    id: Cell<u64>,
}

fn utc_offset() -> i64 {
    static UTC: OnceLock<i64> = OnceLock::new();
    *UTC.get_or_init(local_utc_offset_secs)
}

impl Run {
    fn tick(self: &Rc<Self>) {
        if let Some(f) = lock(&self.shared.done).take() {
            return self.finish(f);
        }
        if self.conflict.borrow().is_none() {
            if let Some(p) = self.shared.broker.take() {
                self.show_conflict(p);
            }
        }
        self.update_progress();
    }

    fn is_transfer(&self) -> bool {
        matches!(self.kind, OpKind::Copy | OpKind::Move)
    }

    /// Working time: since the start, minus pauses and conflict questions.
    fn active_elapsed(&self) -> Duration {
        let open = self
            .idle_since
            .get()
            .map_or(Duration::ZERO, |t| t.elapsed());
        self.started
            .elapsed()
            .saturating_sub(self.idle.get() + open)
    }

    /// Track whether the run is idle (paused or asking a conflict question).
    fn track_idle(&self, idle_now: bool) {
        match (idle_now, self.idle_since.get()) {
            (true, None) => self.idle_since.set(Some(Instant::now())),
            (false, Some(t)) => {
                self.idle.set(self.idle.get() + t.elapsed());
                self.idle_since.set(None);
            }
            _ => {}
        }
    }

    fn update_progress(self: &Rc<Self>) {
        let transfer = self.is_transfer();
        let paused = transfer && self.shared.monitor.pause.is_paused();
        self.track_idle(paused || self.conflict.borrow().is_some());
        let elapsed = self.active_elapsed();
        let snap = lock(&self.shared.snap).clone();
        let stats = self.shared.monitor.snapshot();
        let done_bytes = if transfer {
            stats.bytes_done
        } else {
            snap.done
        };
        if (transfer && stats.bytes_total > 0) || (!transfer && snap.bytes_total > 0) {
            if paused {
                self.was_paused.set(true);
            } else {
                if self.was_paused.replace(false) {
                    self.rate.borrow_mut().reset();
                }
                self.rate
                    .borrow_mut()
                    .push(self.started.elapsed().as_secs_f64(), done_bytes);
            }
        }
        let speed = self.rate.borrow().speed();
        let frac = if transfer {
            total_fraction(&stats)
        } else {
            fraction(snap.done, snap.total)
        };

        // Not while a conflict question is open: the later window would cover its buttons.
        if self.dialog.borrow().is_none()
            && !self.background.get()
            && elapsed >= SHOW_AFTER
            && self.conflict.borrow().is_none()
        {
            self.open_dialog(false);
        }
        if let Some(d) = self.dialog.borrow().as_ref() {
            if transfer {
                let v = transfer_view(self.kind, &stats, speed, elapsed.as_secs(), paused);
                d.set_title_line(v.title_line.as_str().into());
                d.set_from_text(v.from.as_str().into());
                d.set_from_full(v.from_full.as_str().into());
                d.set_to_full(v.to_full.as_str().into());
                d.set_to_text(v.to.as_str().into());
                d.set_multi(v.multi);
                d.set_file_fraction(v.file_fraction);
                d.set_file_percent(v.file_percent.as_str().into());
                d.set_total_fraction(v.total_fraction);
                d.set_total_percent(v.total_percent.as_str().into());
                d.set_files_text(v.files.as_str().into());
                d.set_bytes_text(v.bytes.as_str().into());
                d.set_paused(paused);
                d.set_caption(format!("{} - {:.0} %", self.kind.title(), frac * 100.0).into());
            } else {
                let (amount, pace) = progress_texts(&snap, speed);
                d.set_current(snap.message.as_str().into());
                d.set_fraction(frac);
                d.set_amount(amount.as_str().into());
                d.set_pace(pace.as_str().into());
            }
        }
        if let Some(w) = self.app.window.upgrade() {
            w.set_progress(frac);
            // Also while the progress dialog is open: the status bar must not freeze at the
            // percentage it showed before the dialog appeared.
            if transfer {
                if stats.files_total > 0 {
                    w.set_status(transfer_status(self.kind, &stats, paused).into());
                }
            } else if !snap.message.is_empty() {
                w.set_status(
                    format!(
                        "{}: {} ({:.0}%)",
                        self.kind.title(),
                        snap.message,
                        frac * 100.0
                    )
                    .into(),
                );
            }
        }
    }

    /// Bring the status window back (after "Background", or from the status text).
    fn show_window(self: &Rc<Self>) {
        if self.dialog.borrow().is_some() || self.finished.get() {
            return;
        }
        self.background.set(false);
        if self.conflict.borrow().is_none() {
            self.open_dialog(false);
            self.update_progress();
        }
    }

    /// Create and show the progress dialog (`finished`: result view).
    fn open_dialog(self: &Rc<Self>, finished: bool) {
        let Ok(d) = crate::theme::themed(ProgressDialog::new()) else {
            return;
        };
        d.set_caption(self.kind.title().into());
        d.set_finished(finished);
        d.set_transfer(self.is_transfer());
        let me = Rc::downgrade(self);
        d.on_pause_clicked({
            let me = me.clone();
            move || {
                if let Some(r) = me.upgrade() {
                    let pause = &r.shared.monitor.pause;
                    if pause.is_paused() {
                        pause.resume();
                    } else {
                        pause.pause();
                    }
                    r.update_progress();
                }
            }
        });
        d.on_cancel_clicked({
            let me = me.clone();
            move || {
                if let Some(r) = me.upgrade() {
                    r.handle.cancel();
                    // A paused worker notices the cancel at once.
                    r.shared.monitor.pause.wake();
                    if let Some(d) = r.dialog.borrow().as_ref() {
                        d.set_current("Cancelling...".into());
                    }
                }
            }
        });
        d.on_background_clicked({
            let me = me.clone();
            move || {
                if let Some(r) = me.upgrade() {
                    // A paused operation would sit there unseen: it continues in the background.
                    r.shared.monitor.pause.resume();
                    r.background.set(true);
                    if let Some(d) = r.dialog.borrow_mut().take() {
                        let _ = d.hide();
                        dispose(d);
                    }
                }
            }
        });
        d.window().on_close_requested({
            let me = me.clone();
            move || {
                // Closing a running operation's window sends it to the background.
                if let Some(r) = me.upgrade() {
                    r.shared.monitor.pause.resume();
                    r.background.set(true);
                    if let Some(d) = r.dialog.borrow_mut().take() {
                        dispose(d);
                    }
                }
                slint::CloseRequestResponse::HideWindow
            }
        });
        if d.show().is_ok() {
            *self.dialog.borrow_mut() = Some(d);
        }
    }

    fn show_conflict(self: &Rc<Self>, pending: PendingConflict) {
        let Ok(d) = crate::theme::themed(ConflictDialog::new()) else {
            pending.answer(Resolution::Cancel);
            return;
        };
        // The status window goes away while the question is open (both are always-on-top and
        // would cover each other); it comes back when the question is answered.
        if let Some(d) = self.dialog.borrow().as_ref() {
            let _ = d.hide();
        }
        fill_conflict(&d, &pending.info);
        conflict_ready(&d);

        let cell = Rc::new(RefCell::new(Some(pending)));
        let me = Rc::downgrade(self);
        let answer = {
            let cell = Rc::clone(&cell);
            move |res: Resolution| {
                if let Some(p) = cell.borrow_mut().take() {
                    p.answer(res);
                }
                if let Some(r) = me.upgrade() {
                    if let Some(d) = r.conflict.borrow_mut().take() {
                        let _ = d.hide();
                        dispose(d);
                    }
                    if let Some(d) = r.dialog.borrow().as_ref() {
                        let _ = d.show();
                    }
                }
            }
        };
        {
            let answer = answer.clone();
            d.on_resolved(move |c| answer(resolution_from_choice(c)));
        }
        {
            let (answer, weak) = (answer.clone(), d.as_weak());
            d.on_renamed(move |text| {
                let Some(d) = weak.upgrade() else { return };
                let dir = PathBuf::from(d.get_target_dir().as_str());
                match check_new_name(&dir, &text) {
                    Ok(()) => answer(Resolution::Rename(text.as_str().into())),
                    Err(e) => d.set_rename_error(e.into()),
                }
            });
        }
        d.window().on_close_requested(move || {
            answer(Resolution::Cancel);
            slint::CloseRequestResponse::HideWindow
        });
        if d.show().is_ok() {
            *self.conflict.borrow_mut() = Some(d);
        } else if let Some(p) = cell.borrow_mut().take() {
            p.answer(Resolution::Cancel);
        }
    }

    fn finish(self: &Rc<Self>, f: Finish) {
        self.timer.stop();
        self.finished.set(true);
        if let Some(d) = self.conflict.borrow_mut().take() {
            let _ = d.hide();
            dispose(d);
        }
        if let Some(w) = self.app.window.upgrade() {
            w.set_progress(-1.0);
        }
        let mut problems: Option<(String, Vec<String>)> = None;
        let mut trash_failed: Option<(Vec<PathBuf>, String)> = None;
        let mut denied = false;
        match f {
            Finish::Summary(s) => {
                let msg = summary_message(self.kind, &s);
                self.app.set_status(msg.clone());
                if self.kind == OpKind::Trash && !s.failed.is_empty() {
                    let retry = s
                        .failed
                        .iter()
                        .map(|(p, _)| p.clone())
                        .filter(|p| self.items.contains(p))
                        .collect();
                    let reason = failed_lines(&s).into_iter().next().unwrap_or_default();
                    trash_failed = Some((retry, reason));
                } else if !s.is_clean() {
                    denied = any_denied(&s.failed);
                    problems = Some((msg, failed_lines(&s)));
                }
            }
            Finish::Cancelled => self.app.set_status("Cancelled"),
            Finish::Failed(e) => {
                self.app.set_status(e.clone());
                denied = is_denied_message(&e);
                problems = Some((e, Vec::new()));
            }
        }
        self.app.refresh_panes();

        // Auto-close on clean success; otherwise turn the dialog into the result view.
        if let Some(d) = self.dialog.borrow_mut().take() {
            let _ = d.hide();
            dispose(d);
        }
        if let Some((summary, lines)) = problems {
            let retry = self.retry.clone().filter(|_| denied).map(|op| Retry {
                side: self.side,
                op,
            });
            show_result(&self.app, self.kind, &summary, &lines, retry);
        }
        if let Some((paths, reason)) = trash_failed {
            if !paths.is_empty() {
                prompts::open_trash_failed(&self.app, self.side, paths, &reason);
            }
        }
        release(self.id.get());
    }
}

/// Final summary window with the failed items (stays until closed).
fn show_result(
    app: &AppHandle,
    kind: OpKind,
    summary: &str,
    lines: &[String],
    retry: Option<Retry>,
) {
    let Ok(d) = crate::theme::themed(ProgressDialog::new()) else {
        return;
    };
    d.set_caption(format!("{} - finished", kind.title()).into());
    d.set_finished(true);
    d.set_failed(true);
    d.set_summary(summary.into());
    d.set_failures(lines.join("\n").into());
    d.set_can_retry_admin(retry.is_some());
    let id = keep(d.clone_strong());
    let weak = d.as_weak();
    if let Some(retry) = retry {
        let (app, weak) = (app.clone(), d.as_weak());
        d.on_retry_admin_clicked(move || {
            close_dialog(&weak, id);
            // the tab of the pane the operation started in switches to administrator mode and
            // the operation runs again through the helper (panes/admin.rs, command admin-retry)
            app.admin.set_retry(retry.clone());
            app.pane_command("admin-retry");
        });
    }
    d.on_close_clicked(move || close_dialog(&weak, id));
    d.window().on_close_requested(move || {
        release(id);
        slint::CloseRequestResponse::HideWindow
    });
    let _ = d.show();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration as D, SystemTime, UNIX_EPOCH};

    fn facts(size: u64, secs: u64, is_dir: bool) -> FileFacts {
        FileFacts {
            name: "f".into(),
            path: PathBuf::from("/x/f"),
            is_dir,
            size,
            modified: Some(UNIX_EPOCH + D::from_secs(secs)),
        }
    }

    #[test]
    fn dialog_choices_map_to_resolutions() {
        use Resolution::*;
        let all = [
            Overwrite,
            Skip,
            KeepBoth,
            OverwriteAll,
            SkipAll,
            OverwriteOlderAll,
            Cancel,
        ];
        for (i, r) in all.iter().enumerate() {
            assert_eq!(resolution_from_choice(i as i32), *r);
        }
        assert_eq!(resolution_from_choice(99), Cancel);
        assert_eq!(resolution_from_choice(-1), Cancel);
    }

    #[test]
    fn hints_compare_source_with_target() {
        let (s, t) = compare_hints(&facts(10, 200, false), &facts(5, 100, false));
        assert_eq!(
            (s.as_str(), t.as_str()),
            ("Newer, Larger", "Older, Smaller")
        );
        let (s, t) = compare_hints(&facts(5, 100, false), &facts(5, 100, false));
        assert_eq!((s.as_str(), t.as_str()), ("Same date", "Same date"));
        let (s, _) = compare_hints(&facts(1, 50, false), &facts(5, 100, false));
        assert_eq!(s, "Older, Smaller");
        let (s, _) = compare_hints(&facts(1, 50, true), &facts(5, 100, true));
        assert_eq!(s, "Older", "no size hint for folders");
        let mut no_time = facts(1, 1, false);
        no_time.modified = None::<SystemTime>;
        assert_eq!(compare_hints(&no_time, &facts(2, 1, false)).0, "Smaller");
    }

    #[test]
    fn progress_text_for_bytes_and_items() {
        let bytes = Snap {
            done: 50 << 20,
            total: Some(200 << 20),
            message: "a".into(),
            bytes_total: 200 << 20,
        };
        let (amount, pace) = progress_texts(&bytes, Some((10u64 << 20) as f64));
        assert_eq!(amount, "50 MiB of 200 MiB");
        assert_eq!(pace, "10 MiB/s, 0:15 left");
        assert_eq!(progress_texts(&bytes, None).1, "");
        let items = Snap {
            done: 3,
            total: Some(10),
            message: String::new(),
            bytes_total: 0,
        };
        assert_eq!(progress_texts(&items, None).0, "3 of 10 items");
    }

    fn stats(files: (u64, u64), bytes: (u64, u64), file: (u64, u64)) -> TransferStats {
        TransferStats {
            from: PathBuf::from("/src/a.bin"),
            to: PathBuf::from("/dst/a.bin"),
            file_done: file.0,
            file_total: file.1,
            files_done: files.0,
            files_total: files.1,
            bytes_done: bytes.0,
            bytes_total: bytes.1,
        }
    }

    #[test]
    fn title_line_shows_speed_time_left_or_state() {
        let mib = (1u64 << 20) as f64;
        assert_eq!(
            title_line(OpKind::Copy, Some(10.0 * mib), Some(5), 3, false),
            "Copy: 10 MiB/s, 5 s left"
        );
        assert_eq!(
            title_line(OpKind::Move, Some(2.0 * mib), None, 75, false),
            "Move: 2.0 MiB/s, 1 min 15 s"
        );
        assert_eq!(
            title_line(OpKind::Copy, None, None, 0, false),
            "Copy: starting..."
        );
        assert_eq!(
            title_line(OpKind::Copy, Some(mib), Some(1), 0, true),
            "Copy: paused"
        );
    }

    #[test]
    fn one_file_has_one_bar_several_files_two() {
        let one = transfer_view(
            OpKind::Copy,
            &stats((0, 1), (50, 200), (50, 200)),
            None,
            0,
            false,
        );
        assert!(!one.multi);
        assert_eq!(one.file_percent, "25 %");
        assert_eq!(one.files, "0 / 1");
        let many = transfer_view(
            OpKind::Copy,
            &stats((1, 2), (150, 200), (50, 100)),
            Some(100.0),
            2,
            false,
        );
        assert!(many.multi);
        assert_eq!(many.file_percent, "50 %");
        assert_eq!(many.total_percent, "75 %");
        assert_eq!(many.files, "1 / 2");
        assert_eq!(many.bytes, "150 B / 200 B");
        assert!(many.title_line.ends_with("1 s left"), "{}", many.title_line);
    }

    #[test]
    fn long_paths_are_elided_in_the_middle() {
        let mut s = stats((0, 1), (0, 10), (0, 10));
        s.from = PathBuf::from(format!("/home/{}/file.bin", "d/".repeat(60)));
        let v = transfer_view(OpKind::Copy, &s, None, 0, false);
        assert_eq!(v.from.chars().count(), PATH_CHARS);
        assert!(v.from.starts_with("/home/") && v.from.ends_with("file.bin"));
        assert!(v.from.contains("..."));
    }

    #[test]
    fn empty_files_count_by_files_not_bytes() {
        let s = stats((1, 4), (0, 0), (0, 0));
        assert_eq!(total_fraction(&s), 0.25);
        assert_eq!(
            transfer_view(OpKind::Copy, &s, None, 0, false).bytes,
            "0 B / 0 B"
        );
    }

    #[test]
    fn status_bar_text_for_a_background_copy() {
        let s = stats((0, 1), (221 << 20, 540 << 20), (0, 1));
        assert_eq!(
            transfer_status(OpKind::Copy, &s, false),
            "Copy 41% (221 MiB / 540 MiB)"
        );
        assert!(transfer_status(OpKind::Move, &s, true).ends_with("- paused"));
    }

    #[test]
    fn finish_maps_task_outcomes() {
        let sh = Shared::default();
        sh.finish(TaskOutcome::Cancelled);
        assert!(matches!(lock(&sh.done).take(), Some(Finish::Cancelled)));
        sh.finish(TaskOutcome::Done(Err(FileOpError::Cancelled)));
        assert!(matches!(lock(&sh.done).take(), Some(Finish::Cancelled)));
        sh.finish(TaskOutcome::Done(Ok(OpSummary::default())));
        assert!(matches!(lock(&sh.done).take(), Some(Finish::Summary(_))));
        sh.finish(TaskOutcome::Panicked("boom".into()));
        assert!(matches!(lock(&sh.done).take(), Some(Finish::Failed(m)) if m.contains("boom")));
    }
}
