//! UI-agnostic support for the file operation dialogs: destination checks,
//! nested folder creation, rename selection range, progress rate/ETA math,
//! operation summaries, and the worker <-> UI conflict channel.
//!
//! Everything here is plain Rust so it can be unit tested without a toolkit;
//! `turtlegit-ui` only renders it.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use crate::fileops::{self, Conflict, FileOpError, OpSummary, Resolution};
use crate::navigation::{expand_path, PathInputError};

// ------------------------------------------------------ transfer attributes --

/// Owner / permission handling of a copy or a move that has to copy (cross-device).
///
/// * `keep_attrs = true`: every copied file, directory and symlink gets the permission bits of
///   its source (full `0o7777`, setuid / setgid / sticky included; symlinks have no mode) and,
///   when the process runs as root (effective uid 0), the source's uid / gid (`lchown` for
///   symlinks). A process that is not root cannot give files away: the chown is silently skipped
///   (no error), the permissions are still kept. The owner is applied before the mode, because
///   chown clears setuid / setgid.
/// * `keep_attrs = false`: new items get `source mode & 0o777 & !umask` (special bits dropped).
///   The umask is the process umask, read from `Umask:` in `/proc/self/status` (no `unsafe`;
///   falls back to `022` when unreadable). When running as root and `target_owner` is
///   `Some((uid, gid))` the new items are chowned to it (the invoking user, supplied by the
///   caller, e.g. an administrator-mode helper); otherwise nothing is chowned.
/// * Directories get their attributes only after their contents were copied (a read-only source
///   directory does not block copying its children) and only when the copy created them: a
///   directory that already existed at the target (merge) keeps its attributes. Files that
///   replace existing files get the options applied.
/// * A move on one filesystem is a plain rename: the attributes stay as they are and these
///   options are ignored. They apply to the copy part of a cross-device move.
///
/// `target_owner` is ignored when `keep_attrs` is true and when not root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferOptions {
    pub keep_attrs: bool,
    pub target_owner: Option<(u32, u32)>,
}

impl Default for TransferOptions {
    fn default() -> Self {
        Self {
            keep_attrs: true,
            target_owner: None,
        }
    }
}

/// Effective uid of this process (from `/proc/self/status`; `u32::MAX` when unreadable, so it
/// is never taken for root).
pub fn effective_uid() -> u32 {
    proc_status_field("Uid:", 1).unwrap_or(u32::MAX)
}

/// Process umask (`Umask:` in `/proc/self/status`, octal), `0o022` when unreadable.
pub fn process_umask() -> u32 {
    let Ok(text) = fs::read_to_string("/proc/self/status") else {
        return 0o022;
    };
    text.lines()
        .find_map(|l| l.strip_prefix("Umask:"))
        .and_then(|v| u32::from_str_radix(v.trim(), 8).ok())
        .unwrap_or(0o022)
}

fn proc_status_field(key: &str, index: usize) -> Option<u32> {
    let text = fs::read_to_string("/proc/self/status").ok()?;
    let line = text.lines().find_map(|l| l.strip_prefix(key))?;
    line.split_whitespace().nth(index)?.parse().ok()
}

/// [`TransferOptions`] resolved once per run: euid and umask looked up.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AttrPlan {
    opts: TransferOptions,
    is_root: bool,
    umask: u32,
}

impl AttrPlan {
    pub(crate) fn new(opts: TransferOptions) -> Self {
        Self {
            opts,
            is_root: effective_uid() == 0,
            umask: process_umask(),
        }
    }

    /// Apply owner and mode of `src_md` to the new item `dst` (not following symlinks for the
    /// owner; a symlink gets no mode). Failures are ignored on purpose: attributes are best effort.
    pub(crate) fn apply(&self, dst: &Path, src_md: &fs::Metadata) {
        use std::os::unix::fs::{lchown, MetadataExt, PermissionsExt};
        let is_link = src_md.file_type().is_symlink();
        let owner = if self.opts.keep_attrs {
            self.is_root.then(|| (src_md.uid(), src_md.gid()))
        } else if self.is_root {
            self.opts.target_owner
        } else {
            None
        };
        if let Some((uid, gid)) = owner {
            let _ = lchown(dst, Some(uid), Some(gid));
        }
        if is_link {
            return;
        }
        let mode = if self.opts.keep_attrs {
            src_md.mode() & 0o7777
        } else {
            src_md.mode() & 0o777 & !self.umask
        };
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
    }
}

// ------------------------------------------------------------ destination --

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum DestError {
    #[error("Enter a destination folder")]
    Empty,
    #[error("{0}")]
    Path(String),
    #[error("Folder does not exist: {0}")]
    NotFound(PathBuf),
    #[error("Not a folder: {0}")]
    NotADir(PathBuf),
}

/// Check the destination typed in the copy/move dialog: `~` expands to `home`,
/// relative paths are taken relative to `base`; the result must be an
/// existing directory.
pub fn resolve_destination(
    input: &str,
    base: &Path,
    home: Option<&Path>,
) -> Result<PathBuf, DestError> {
    resolve_destination_with(input, base, home, &local_probe)
}

/// What a path is, as far as a destination check cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Dir,
    NotDir,
    Missing,
}

/// [`Probe`] of a local path (symlinks to folders count as folders).
pub fn local_probe(p: &Path) -> Probe {
    match fs::metadata(p) {
        Ok(m) if m.is_dir() => Probe::Dir,
        Ok(_) => Probe::NotDir,
        Err(_) => Probe::Missing,
    }
}

/// [`resolve_destination`] with an injected way to look at paths (the administrator mode asks
/// its helper, because this process cannot see protected folders).
pub fn resolve_destination_with(
    input: &str,
    base: &Path,
    home: Option<&Path>,
    probe: &dyn Fn(&Path) -> Probe,
) -> Result<PathBuf, DestError> {
    let p = expand_path(input, base, home).map_err(|e| match e {
        PathInputError::Empty => DestError::Empty,
        other => DestError::Path(other.to_string()),
    })?;
    match probe(&p) {
        Probe::Dir => Ok(p),
        Probe::NotDir => Err(DestError::NotADir(p)),
        Probe::Missing => Err(DestError::NotFound(p)),
    }
}

/// Where a copy/move goes: a directory, and optionally a new name for the item.
#[derive(Debug, PartialEq, Eq)]
pub struct TransferTarget {
    pub dir: PathBuf,
    pub new_name: Option<std::ffi::OsString>,
}

/// Like [`resolve_destination`], but a single source may also be given a new
/// name: when the typed path is not an existing directory, its last component
/// becomes the new name and its parent must be an existing directory.
/// A trailing `/` always means "a directory".
pub fn resolve_transfer_target(
    input: &str,
    base: &Path,
    home: Option<&Path>,
    source_count: usize,
) -> Result<TransferTarget, DestError> {
    resolve_transfer_target_with(input, base, home, source_count, &local_probe)
}

/// [`resolve_transfer_target`] with an injected path probe (see [`resolve_destination_with`]).
pub fn resolve_transfer_target_with(
    input: &str,
    base: &Path,
    home: Option<&Path>,
    source_count: usize,
    probe: &dyn Fn(&Path) -> Probe,
) -> Result<TransferTarget, DestError> {
    let dir_err = match resolve_destination_with(input, base, home, probe) {
        Ok(dir) => {
            return Ok(TransferTarget {
                dir,
                new_name: None,
            })
        }
        Err(e) => e,
    };
    if source_count != 1 || input.trim_end().ends_with('/') {
        return Err(dir_err);
    }
    let p = expand_path(input, base, home).map_err(|_| dir_err.clone())?;
    let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
        return Err(dir_err);
    };
    if probe(parent) != Probe::Dir {
        return Err(DestError::NotFound(parent.to_path_buf()));
    }
    fileops::validate_name(&name.to_string_lossy()).map_err(|e| DestError::Path(e.to_string()))?;
    Ok(TransferTarget {
        dir: parent.to_path_buf(),
        new_name: Some(name.to_os_string()),
    })
}

// ------------------------------------------------------------------ names --

/// Split `a/b/c` into validated components. Empty segments (`a//b`, trailing
/// `/`) are ignored; absolute paths are rejected.
pub fn parse_nested_names(input: &str) -> Result<Vec<String>, FileOpError> {
    let t = input.trim();
    if t.starts_with('/') {
        return Err(FileOpError::InvalidName(
            "must be a relative name, not a path".into(),
        ));
    }
    let parts: Vec<String> = t
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if parts.is_empty() {
        return Err(FileOpError::InvalidName("the name is empty".into()));
    }
    for p in &parts {
        fileops::validate_name(p)?;
    }
    Ok(parts)
}

/// Create the (possibly nested) folder `input` below `parent`. Intermediate
/// folders that already exist are reused; the last one must be new. Returns the
/// topmost component, which is what the pane should reveal.
pub fn make_dir_nested(parent: &Path, input: &str) -> Result<PathBuf, FileOpError> {
    let parts = parse_nested_names(input)?;
    let mut cur = parent.to_path_buf();
    let last = parts.len() - 1;
    for (i, part) in parts.iter().enumerate() {
        if i == last {
            fileops::make_dir(&cur, part)?;
        } else {
            let p = cur.join(part);
            match fs::metadata(&p) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(FileOpError::AlreadyExists(p)),
                Err(_) => fileops::make_dir(&cur, part).map(|_| ())?,
            }
        }
        cur = cur.join(part);
    }
    Ok(parent.join(&parts[0]))
}

/// End (as UTF-8 byte offset) of the initial selection in the inline rename
/// editor: the stem for files with an extension, `-1` (everything) otherwise.
pub fn rename_select_end(name: &str, is_dir: bool) -> i32 {
    if is_dir {
        return -1;
    }
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => i as i32,
        _ => -1,
    }
}

/// At most `max` names, one per line, then `... and N more`.
pub fn names_preview(names: &[String], max: usize) -> String {
    let mut out: Vec<String> = names.iter().take(max).cloned().collect();
    if names.len() > max {
        out.push(format!("... and {} more", names.len() - max));
    }
    out.join("\n")
}

pub fn plural(n: usize, singular: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {singular}s")
    }
}

// -------------------------------------------------------------- summaries --

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Copy,
    Move,
    Trash,
    DeletePermanent,
}

impl OpKind {
    pub fn title(self) -> &'static str {
        match self {
            OpKind::Copy => "Copying",
            OpKind::Move => "Moving",
            OpKind::Trash => "Moving to trash",
            OpKind::DeletePermanent => "Deleting",
        }
    }

    /// Noun of the status window's title line (`Copy: 12 MiB/s, 5 s left`).
    pub fn verb(self) -> &'static str {
        match self {
            OpKind::Copy => "Copy",
            OpKind::Move => "Move",
            OpKind::Trash => "Trash",
            OpKind::DeletePermanent => "Delete",
        }
    }

    fn past(self) -> &'static str {
        match self {
            OpKind::Copy => "Copied",
            OpKind::Move => "Moved",
            OpKind::Trash => "Moved to trash:",
            OpKind::DeletePermanent => "Deleted",
        }
    }
}

/// One-line result such as `Copied 3 items, 1 skipped, 2 failed`.
pub fn summary_message(kind: OpKind, s: &OpSummary) -> String {
    let mut msg = if s.done == 0 && (s.skipped > 0 || !s.failed.is_empty()) {
        match kind {
            OpKind::Copy => "Nothing copied".to_owned(),
            OpKind::Move => "Nothing moved".to_owned(),
            OpKind::Trash => "Nothing moved to trash".to_owned(),
            OpKind::DeletePermanent => "Nothing deleted".to_owned(),
        }
    } else {
        format!("{} {}", kind.past(), plural(s.done, "item"))
    };
    if s.skipped > 0 {
        msg.push_str(&format!(", {} skipped", s.skipped));
    }
    if !s.failed.is_empty() {
        msg.push_str(&format!(", {} failed", s.failed.len()));
    }
    msg
}

/// Failed items as display lines (`name: reason`).
pub fn failed_lines(s: &OpSummary) -> Vec<String> {
    s.failed
        .iter()
        .map(|(p, why)| {
            let name = p
                .file_name()
                .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into());
            // Core errors already start with the full path; keep the reason only.
            let prefix = format!("{}: ", p.display());
            let reason = why.strip_prefix(&prefix).unwrap_or(why);
            format!("{name}: {reason}")
        })
        .collect()
}

// ---------------------------------------------------------- rate and ETA --

/// Moving-window transfer speed estimate. Times are seconds from any fixed
/// origin (injected so the math is testable).
#[derive(Debug, Default)]
pub struct RateTracker {
    samples: VecDeque<(f64, u64)>,
}

const RATE_WINDOW_SECS: f64 = 3.0;

impl RateTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget the history (after a pause, so the idle time does not drag the speed down).
    pub fn reset(&mut self) {
        self.samples.clear();
    }

    pub fn push(&mut self, now: f64, done: u64) {
        if let Some(&(_, last)) = self.samples.back() {
            if done < last {
                self.samples.clear(); // counter restarted
            }
        }
        self.samples.push_back((now, done));
        while self.samples.len() > 2 && now - self.samples[1].0 >= RATE_WINDOW_SECS {
            self.samples.pop_front();
        }
    }

    /// Bytes per second, once at least 0.25 s of history exists.
    pub fn speed(&self) -> Option<f64> {
        let (t0, d0) = *self.samples.front()?;
        let (t1, d1) = *self.samples.back()?;
        let dt = t1 - t0;
        (dt >= 0.25).then(|| (d1 - d0) as f64 / dt)
    }
}

/// Remaining seconds, `None` when unknown (no speed or no total).
pub fn eta_secs(done: u64, total: u64, speed: Option<f64>) -> Option<u64> {
    let speed = speed.filter(|s| *s > 0.0)?;
    Some((total.saturating_sub(done) as f64 / speed).ceil() as u64)
}

/// `0:07`, `2:05`, `1:02:03`.
pub fn format_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Fraction 0..=1 (0 when the total is unknown or zero).
pub fn fraction(done: u64, total: Option<u64>) -> f32 {
    match total {
        Some(t) if t > 0 => (done as f64 / t as f64).clamp(0.0, 1.0) as f32,
        _ => 0.0,
    }
}

/// Number of items and bytes below `paths` (symlinks are not followed).
pub fn count_tree(paths: &[PathBuf]) -> (u64, u64) {
    fn walk(p: &Path, items: &mut u64, bytes: &mut u64) {
        let Ok(md) = fs::symlink_metadata(p) else {
            return;
        };
        *items += 1;
        if md.is_dir() {
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    walk(&e.path(), items, bytes);
                }
            }
        } else if md.is_file() {
            *bytes += md.len();
        }
    }
    let (mut items, mut bytes) = (0, 0);
    for p in paths {
        walk(p, &mut items, &mut bytes);
    }
    (items, bytes)
}

// ------------------------------------------------- pause gate and monitor --

/// How often a paused worker looks at the cancel flag (a cancel cannot notify the gate itself,
/// because the task handle only sets a flag). A wake-up every 100 ms is not a busy loop.
const PAUSE_POLL: Duration = Duration::from_millis(100);

/// Pause / resume gate shared by the UI and a copy worker.
///
/// The worker calls [`wait_while_paused`](Self::wait_while_paused) at every chunk boundary: it
/// returns at once when not paused, otherwise it sleeps on a condition variable (no spinning)
/// until [`resume`](Self::resume), [`wake`](Self::wake) or the cancel flag.
#[derive(Debug, Default)]
pub struct PauseControl {
    paused: Mutex<bool>,
    changed: std::sync::Condvar,
    #[cfg(test)]
    wakeups: std::sync::atomic::AtomicUsize,
}

impl PauseControl {
    pub fn new() -> Self {
        Self::default()
    }

    fn flag(&self) -> std::sync::MutexGuard<'_, bool> {
        self.paused.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn pause(&self) {
        *self.flag() = true;
    }

    pub fn resume(&self) {
        *self.flag() = false;
        self.changed.notify_all();
    }

    pub fn is_paused(&self) -> bool {
        *self.flag()
    }

    /// Wake a paused worker so it re-checks the cancel flag at once (call after cancelling).
    pub fn wake(&self) {
        let _guard = self.flag();
        self.changed.notify_all();
    }

    /// Worker side: block while paused. Returns `false` when `cancelled()` became true (the
    /// caller must stop), `true` when it may continue.
    pub fn wait_while_paused(&self, cancelled: &dyn Fn() -> bool) -> bool {
        let mut paused = self.flag();
        while *paused {
            if cancelled() {
                return false;
            }
            let (guard, _) = self
                .changed
                .wait_timeout(paused, PAUSE_POLL)
                .unwrap_or_else(|e| e.into_inner());
            paused = guard;
            #[cfg(test)]
            self.wakeups
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        !cancelled()
    }
}

/// What the status window shows about a running copy / move; written by the worker after every
/// chunk, read by the UI on its own timer (so the UI never receives a flood of events).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferStats {
    /// File being copied (empty between files).
    pub from: PathBuf,
    pub to: PathBuf,
    pub file_done: u64,
    pub file_total: u64,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

/// Pause gate plus live numbers of one transfer.
#[derive(Debug, Default)]
pub struct TransferMonitor {
    pub pause: PauseControl,
    stats: Mutex<TransferStats>,
}

impl TransferMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> TransferStats {
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Worker side: replace the numbers.
    pub fn publish(&self, s: TransferStats) {
        *self.stats.lock().unwrap_or_else(|e| e.into_inner()) = s;
    }
}

/// `5 s`, `2 min 05 s`, `1 h 02 min` (time left, as in the status window's title line).
pub fn format_remaining(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} s")
    } else if secs < 3600 {
        format!("{} min {:02} s", secs / 60, secs % 60)
    } else {
        format!("{} h {:02} min", secs / 3600, secs / 60 % 60)
    }
}

/// Shorten `s` to at most `max` characters by replacing the middle with `...`
/// (`/home/a/.../deep/file.bin`), keeping the start and the end.
pub fn elide_middle(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max || max < 5 {
        return s.to_owned();
    }
    let keep = max - 3;
    let tail = keep.div_ceil(2);
    let head = keep - tail;
    let mut out: String = chars[..head].iter().collect();
    out.push_str("...");
    out.extend(&chars[chars.len() - tail..]);
    out
}

// ------------------------------------------------------- conflict channel --

/// What the conflict dialog shows about one side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFacts {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

impl FileFacts {
    pub fn of(path: &Path) -> Self {
        let md = fs::symlink_metadata(path).ok();
        Self {
            name: path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            path: path.to_path_buf(),
            is_dir: md.as_ref().is_some_and(|m| m.is_dir()),
            size: md.as_ref().map_or(0, |m| m.len()),
            modified: md.and_then(|m| m.modified().ok()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictInfo {
    pub source: FileFacts,
    pub target: FileFacts,
}

impl ConflictInfo {
    pub fn from_conflict(c: &Conflict<'_>) -> Self {
        Self {
            source: FileFacts::of(c.source),
            target: FileFacts::of(c.target),
        }
    }
}

/// A question the worker is blocked on. Dropping it without answering makes the
/// worker treat it as `Cancel`.
#[derive(Debug)]
pub struct PendingConflict {
    pub info: ConflictInfo,
    reply: Sender<Resolution>,
}

impl PendingConflict {
    pub fn answer(self, r: Resolution) {
        let _ = self.reply.send(r);
    }
}

/// Hand-over point between the worker thread running a file operation (which
/// calls [`ask`](Self::ask) from its resolver and blocks) and the UI thread
/// (which polls [`take`](Self::take), shows a dialog and answers).
#[derive(Default)]
pub struct ConflictBroker {
    pending: Mutex<Option<PendingConflict>>,
}

const POLL: Duration = Duration::from_millis(25);

impl ConflictBroker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Worker side: publish the conflict and wait for the answer. Returns
    /// `Cancel` when `cancelled()` turns true or the UI drops the question.
    pub fn ask(&self, c: &Conflict<'_>, cancelled: &dyn Fn() -> bool) -> Resolution {
        self.ask_info(ConflictInfo::from_conflict(c), cancelled)
    }

    /// Like [`ask`](Self::ask) for facts that were gathered elsewhere (the administrator helper
    /// relays them because this process cannot `stat` protected paths).
    pub fn ask_info(&self, info: ConflictInfo, cancelled: &dyn Fn() -> bool) -> Resolution {
        let (tx, rx) = mpsc::channel();
        self.set(Some(PendingConflict { info, reply: tx }));
        loop {
            match rx.recv_timeout(POLL) {
                Ok(r) => return r,
                Err(RecvTimeoutError::Disconnected) => return Resolution::Cancel,
                Err(RecvTimeoutError::Timeout) => {
                    if cancelled() {
                        self.set(None);
                        return Resolution::Cancel;
                    }
                }
            }
        }
    }

    /// UI side: take the open question, if any.
    pub fn take(&self) -> Option<PendingConflict> {
        self.set(None)
    }

    pub fn has_pending(&self) -> bool {
        self.pending.lock().is_ok_and(|p| p.is_some())
    }

    fn set(&self, v: Option<PendingConflict>) -> Option<PendingConflict> {
        match self.pending.lock() {
            Ok(mut p) => std::mem::replace(&mut *p, v),
            Err(e) => std::mem::replace(&mut *e.into_inner(), v),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tg-opsupport-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn transfer_target_allows_new_name_for_single_source() {
        let d = tmp("target");
        fs::create_dir_all(d.join("sub")).unwrap();
        fs::write(d.join("file"), "x").unwrap();
        // existing dir: keep name
        assert_eq!(
            resolve_transfer_target("sub", &d, None, 1),
            Ok(TransferTarget {
                dir: d.join("sub"),
                new_name: None
            })
        );
        // new name inside an existing dir
        assert_eq!(
            resolve_transfer_target("sub/new.txt", &d, None, 1),
            Ok(TransferTarget {
                dir: d.join("sub"),
                new_name: Some("new.txt".into())
            })
        );
        // bare new name: relative to the base directory
        assert_eq!(
            resolve_transfer_target("other", &d, None, 1)
                .unwrap()
                .new_name,
            Some("other".into())
        );
        // an existing file is a rename-and-overwrite candidate
        assert_eq!(
            resolve_transfer_target("file", &d, None, 1)
                .unwrap()
                .new_name,
            Some("file".into())
        );
        // multiple sources need a directory; trailing slash means directory
        assert!(resolve_transfer_target("sub/new.txt", &d, None, 2).is_err());
        assert!(resolve_transfer_target("sub/missing/", &d, None, 1).is_err());
        // missing parent
        assert!(matches!(
            resolve_transfer_target("nope/x", &d, None, 1),
            Err(DestError::NotFound(_))
        ));
    }

    #[test]
    fn destination_expansion_and_validation() {
        let d = tmp("dest");
        fs::create_dir_all(d.join("home/sub")).unwrap();
        fs::write(d.join("file"), "x").unwrap();
        let home = d.join("home");
        assert_eq!(
            resolve_destination("~/sub", &d, Some(&home)),
            Ok(home.join("sub"))
        );
        assert_eq!(
            resolve_destination("home/sub/", &d, None),
            Ok(home.join("sub"))
        );
        assert_eq!(
            resolve_destination("home/../home", &d, None),
            Ok(home.clone())
        );
        assert_eq!(resolve_destination("  ", &d, None), Err(DestError::Empty));
        assert_eq!(
            resolve_destination("nope", &d, None),
            Err(DestError::NotFound(d.join("nope")))
        );
        assert_eq!(
            resolve_destination("file", &d, None),
            Err(DestError::NotADir(d.join("file")))
        );
        assert!(matches!(
            resolve_destination("~/x", &d, None),
            Err(DestError::Path(_))
        ));
        assert!(matches!(
            resolve_destination("~bob", &d, Some(&home)),
            Err(DestError::Path(_))
        ));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn nested_name_parsing() {
        assert_eq!(parse_nested_names("a").unwrap(), vec!["a"]);
        assert_eq!(
            parse_nested_names(" a/b//c/ ").unwrap(),
            vec!["a", "b", "c"]
        );
        assert!(parse_nested_names("").is_err());
        assert!(parse_nested_names("/abs/x").is_err());
        assert!(parse_nested_names("a/../b").is_err());
        assert!(parse_nested_names("a/./b").is_err());
        assert!(parse_nested_names("///").is_err());
        assert!(parse_nested_names(&"x".repeat(256)).is_err());
    }

    #[test]
    fn nested_mkdir_reuses_existing_parents_and_refuses_existing_leaf() {
        let d = tmp("mkdir");
        let first = make_dir_nested(&d, "a/b/c").unwrap();
        assert_eq!(first, d.join("a"));
        assert!(d.join("a/b/c").is_dir());
        // `a/b` exists, `d` is new
        assert_eq!(make_dir_nested(&d, "a/b/d").unwrap(), d.join("a"));
        assert!(d.join("a/b/d").is_dir());
        assert!(matches!(
            make_dir_nested(&d, "a/b/c"),
            Err(FileOpError::AlreadyExists(_))
        ));
        assert!(matches!(
            make_dir_nested(&d, "a"),
            Err(FileOpError::AlreadyExists(_))
        ));
        fs::write(d.join("f"), "").unwrap();
        assert!(make_dir_nested(&d, "f/x").is_err());
        // single new folder
        assert_eq!(make_dir_nested(&d, "solo").unwrap(), d.join("solo"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rename_selection_covers_the_stem_only() {
        assert_eq!(rename_select_end("report.txt", false), 6);
        assert_eq!(rename_select_end("archive.tar.gz", false), 11);
        assert_eq!(rename_select_end("README", false), -1);
        assert_eq!(rename_select_end(".bashrc", false), -1);
        assert_eq!(rename_select_end("trailing.", false), -1);
        assert_eq!(rename_select_end("my.dir", true), -1);
        // UTF-8: offsets are bytes
        assert_eq!(rename_select_end("äö.txt", false), 4);
    }

    #[test]
    fn preview_and_plural() {
        let n: Vec<String> = (1..=5).map(|i| format!("f{i}")).collect();
        assert_eq!(names_preview(&n, 10), "f1\nf2\nf3\nf4\nf5");
        assert_eq!(names_preview(&n, 2), "f1\nf2\n... and 3 more");
        assert_eq!(plural(1, "item"), "1 item");
        assert_eq!(plural(0, "item"), "0 items");
    }

    #[test]
    fn summaries() {
        let mut s = OpSummary {
            done: 3,
            ..Default::default()
        };
        assert_eq!(summary_message(OpKind::Copy, &s), "Copied 3 items");
        s.skipped = 1;
        s.failed
            .push((PathBuf::from("/a/b"), "/a/b: denied".into()));
        assert_eq!(
            summary_message(OpKind::Move, &s),
            "Moved 3 items, 1 skipped, 1 failed"
        );
        s.done = 0;
        s.skipped = 0;
        assert_eq!(
            summary_message(OpKind::DeletePermanent, &s),
            "Nothing deleted, 1 failed"
        );
        assert_eq!(failed_lines(&s), vec!["b: denied"]);
        let one = OpSummary {
            done: 1,
            ..Default::default()
        };
        assert_eq!(summary_message(OpKind::Copy, &one), "Copied 1 item");
        assert_eq!(
            summary_message(OpKind::Trash, &one),
            "Moved to trash: 1 item"
        );
    }

    #[test]
    fn rate_and_eta() {
        let mut r = RateTracker::new();
        assert_eq!(r.speed(), None);
        r.push(0.0, 0);
        assert_eq!(r.speed(), None, "too little history");
        r.push(1.0, 1000);
        assert_eq!(r.speed(), Some(1000.0));
        r.push(2.0, 3000);
        assert_eq!(r.speed(), Some(1500.0));
        // old samples fall out of the 3 s window
        r.push(10.0, 3000);
        r.push(11.0, 3000);
        assert_eq!(r.speed(), Some(0.0));
        assert_eq!(eta_secs(0, 100, Some(0.0)), None);
        assert_eq!(eta_secs(0, 100, None), None);
        assert_eq!(eta_secs(50, 100, Some(10.0)), Some(5));
        assert_eq!(eta_secs(0, 101, Some(10.0)), Some(11));
        assert_eq!(eta_secs(200, 100, Some(10.0)), Some(0));
        r.push(0.0, 0); // counter restart resets
        assert_eq!(r.speed(), None);
    }

    #[test]
    fn durations_and_fractions() {
        assert_eq!(format_duration(7), "0:07");
        assert_eq!(format_duration(125), "2:05");
        assert_eq!(format_duration(3723), "1:02:03");
        assert_eq!(fraction(50, Some(200)), 0.25);
        assert_eq!(fraction(5, Some(0)), 0.0);
        assert_eq!(fraction(5, None), 0.0);
        assert_eq!(fraction(500, Some(200)), 1.0);
    }

    #[test]
    fn tree_counting() {
        let d = tmp("count");
        fs::create_dir_all(d.join("s/t")).unwrap();
        fs::write(d.join("s/a"), "12345").unwrap();
        fs::write(d.join("s/t/b"), "123").unwrap();
        assert_eq!(count_tree(&[d.join("s")]), (4, 8));
        assert_eq!(count_tree(&[d.join("missing")]), (0, 0));
        let _ = fs::remove_dir_all(&d);
    }

    fn conflict_files(d: &Path) -> (PathBuf, PathBuf) {
        let (s, t) = (d.join("s.txt"), d.join("t.txt"));
        fs::write(&s, "12345").unwrap();
        fs::write(&t, "1").unwrap();
        (s, t)
    }

    #[test]
    fn broker_delivers_the_answer_and_facts() {
        let d = tmp("broker");
        let (s, t) = conflict_files(&d);
        let broker = Arc::new(ConflictBroker::new());
        let b2 = Arc::clone(&broker);
        let worker = thread::spawn(move || {
            b2.ask(
                &Conflict {
                    source: &s,
                    target: &t,
                },
                &|| false,
            )
        });
        let pending = loop {
            if let Some(p) = broker.take() {
                break p;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(pending.info.source.size, 5);
        assert_eq!(pending.info.target.size, 1);
        assert_eq!(pending.info.target.name, "t.txt");
        assert!(!broker.has_pending());
        pending.answer(Resolution::OverwriteOlderAll);
        assert_eq!(worker.join().unwrap(), Resolution::OverwriteOlderAll);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn broker_relays_given_facts() {
        let facts = |n: &str, size: u64| FileFacts {
            name: n.to_owned(),
            path: PathBuf::from("/root/x").join(n),
            is_dir: false,
            size,
            modified: None,
        };
        let info = ConflictInfo {
            source: facts("a", 7),
            target: facts("a", 9),
        };
        let broker = Arc::new(ConflictBroker::new());
        let b2 = Arc::clone(&broker);
        let i2 = info.clone();
        let worker = thread::spawn(move || b2.ask_info(i2, &|| false));
        let p = loop {
            if let Some(p) = broker.take() {
                break p;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(p.info, info);
        p.answer(Resolution::Skip);
        assert_eq!(worker.join().unwrap(), Resolution::Skip);
    }

    #[test]
    fn cancel_unblocks_a_waiting_worker() {
        let d = tmp("cancel");
        let (s, t) = conflict_files(&d);
        let broker = Arc::new(ConflictBroker::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let (b2, c2) = (Arc::clone(&broker), Arc::clone(&cancel));
        let worker = thread::spawn(move || {
            b2.ask(
                &Conflict {
                    source: &s,
                    target: &t,
                },
                &|| c2.load(Ordering::Relaxed),
            )
        });
        while !broker.has_pending() {
            thread::sleep(Duration::from_millis(5));
        }
        let started = Instant::now();
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(worker.join().unwrap(), Resolution::Cancel);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!broker.has_pending(), "stale question is withdrawn");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn dropping_the_question_cancels() {
        let d = tmp("drop");
        let (s, t) = conflict_files(&d);
        let broker = Arc::new(ConflictBroker::new());
        let b2 = Arc::clone(&broker);
        let worker = thread::spawn(move || {
            b2.ask(
                &Conflict {
                    source: &s,
                    target: &t,
                },
                &|| false,
            )
        });
        let p = loop {
            if let Some(p) = broker.take() {
                break p;
            }
            thread::sleep(Duration::from_millis(5));
        };
        drop(p);
        assert_eq!(worker.join().unwrap(), Resolution::Cancel);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn pause_gate_passes_when_not_paused() {
        let p = PauseControl::new();
        assert!(!p.is_paused());
        assert!(p.wait_while_paused(&|| false));
        assert!(!p.wait_while_paused(&|| true) || !p.is_paused());
    }

    #[test]
    fn pause_blocks_until_resume() {
        let p = Arc::new(PauseControl::new());
        p.pause();
        let (p2, passed) = (Arc::clone(&p), Arc::new(AtomicBool::new(false)));
        let flag = Arc::clone(&passed);
        let worker = thread::spawn(move || {
            let ok = p2.wait_while_paused(&|| false);
            flag.store(true, Ordering::SeqCst);
            ok
        });
        thread::sleep(Duration::from_millis(250));
        assert!(!passed.load(Ordering::SeqCst), "still blocked while paused");
        p.resume();
        assert!(worker.join().unwrap(), "continues after resume");
        assert!(passed.load(Ordering::SeqCst));
    }

    #[test]
    fn cancel_wakes_a_paused_worker() {
        let p = Arc::new(PauseControl::new());
        let cancel = Arc::new(AtomicBool::new(false));
        p.pause();
        let (p2, c2) = (Arc::clone(&p), Arc::clone(&cancel));
        let worker = thread::spawn(move || p2.wait_while_paused(&|| c2.load(Ordering::SeqCst)));
        thread::sleep(Duration::from_millis(50));
        let t = Instant::now();
        cancel.store(true, Ordering::SeqCst);
        p.wake();
        assert!(!worker.join().unwrap(), "false = stop");
        assert!(t.elapsed() < Duration::from_millis(90), "woken at once");
        assert!(p.is_paused(), "cancelling does not touch the flag");
    }

    #[test]
    fn cancel_without_wake_is_noticed_by_polling() {
        let p = Arc::new(PauseControl::new());
        let cancel = Arc::new(AtomicBool::new(false));
        p.pause();
        let (p2, c2) = (Arc::clone(&p), Arc::clone(&cancel));
        let worker = thread::spawn(move || p2.wait_while_paused(&|| c2.load(Ordering::SeqCst)));
        thread::sleep(Duration::from_millis(30));
        cancel.store(true, Ordering::SeqCst);
        assert!(!worker.join().unwrap());
    }

    #[test]
    fn paused_worker_does_not_spin() {
        let p = Arc::new(PauseControl::new());
        p.pause();
        let p2 = Arc::clone(&p);
        let worker = thread::spawn(move || p2.wait_while_paused(&|| false));
        thread::sleep(Duration::from_millis(1000));
        let wakeups = p.wakeups.load(Ordering::Relaxed);
        p.resume();
        assert!(worker.join().unwrap());
        assert!(wakeups <= 12, "{wakeups} wake-ups in one second");
    }

    #[test]
    fn remaining_time_and_elision_helpers() {
        assert_eq!(format_remaining(5), "5 s");
        assert_eq!(format_remaining(125), "2 min 05 s");
        assert_eq!(format_remaining(3723), "1 h 02 min");
        assert_eq!(elide_middle("short", 10), "short");
        let e = elide_middle("/home/user/projects/very/deep/folder/file.bin", 20);
        assert_eq!(e.chars().count(), 20);
        assert!(e.starts_with("/home/us") && e.ends_with("/file.bin") && e.contains("..."));
        assert_eq!(elide_middle("äöüäöüäöüäöü", 7).chars().count(), 7);
    }

    #[test]
    fn rate_tracker_reset_and_eta() {
        let mut r = RateTracker::new();
        r.push(0.0, 0);
        r.push(1.0, 100);
        assert_eq!(r.speed(), Some(100.0));
        assert_eq!(eta_secs(100, 1000, r.speed()), Some(9));
        r.reset();
        assert_eq!(r.speed(), None);
        r.push(10.0, 100);
        assert_eq!(r.speed(), None, "needs history again");
    }

    #[test]
    fn monitor_publishes_snapshots() {
        let m = TransferMonitor::new();
        assert_eq!(m.snapshot(), TransferStats::default());
        m.publish(TransferStats {
            bytes_done: 5,
            bytes_total: 10,
            ..Default::default()
        });
        assert_eq!(m.snapshot().bytes_done, 5);
    }
}
