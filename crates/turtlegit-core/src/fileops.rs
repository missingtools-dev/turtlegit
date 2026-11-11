//! File operations: copy, move, delete (trash or permanent), mkdir, rename.
//!
//! All long operations take a [`TaskContext`] so they run on the
//! [`TaskRunner`](crate::tasks::TaskRunner), report byte/item progress and honour
//! cancellation. Conflicts (target already exists) are decided by a
//! caller-supplied resolver, which the UI answers by blocking the worker thread
//! on a dialog; "apply to all" answers are remembered for the rest of the run.
//!
//! Semantics worth knowing:
//! - Symlinks are copied as symlinks, never followed. Directories merge into
//!   existing directories; files conflict.
//! - File data is written to a hidden `.<name>.tg-part` file and renamed into
//!   place, so a cancelled or failed copy never leaves a half-written target and
//!   an overwrite is atomic.
//! - A failure on one top-level item is recorded in [`OpSummary::failed`] and the
//!   run continues with the next; cancellation stops everything.
//! - Moving across filesystems copies and then deletes the source, only when the
//!   copy of that item fully succeeded.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub use crate::opsupport::{effective_uid, process_umask, TransferOptions};
use crate::opsupport::{AttrPlan, TransferMonitor, TransferStats};
use crate::tasks::{Progress, TaskContext};

const CHUNK: usize = 1 << 20;

#[derive(Debug, thiserror::Error)]
pub enum FileOpError {
    #[error("cancelled")]
    Cancelled,
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("invalid name: {0}")]
    InvalidName(String),
    #[error("{0} already exists")]
    AlreadyExists(PathBuf),
    #[error("cannot copy or move {0} into itself")]
    IntoItself(PathBuf),
    /// A failure reported by another layer (the administrator helper), already worded.
    #[error("{0}")]
    Other(String),
}

impl FileOpError {
    fn io(path: &Path, source: io::Error) -> Self {
        FileOpError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Target already exists; passed to the resolver.
#[derive(Debug, Clone)]
pub struct Conflict<'a> {
    pub source: &'a Path,
    pub target: &'a Path,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Overwrite,
    Skip,
    /// Put the new item under this name in the target folder (asked again if it exists too).
    Rename(OsString),
    /// Keep both: the new item gets a free name such as `file (copy 2).txt`.
    KeepBoth,
    OverwriteAll,
    SkipAll,
    KeepBothAll,
    /// Overwrite only when the source is newer; skip otherwise (applies to all further conflicts).
    OverwriteOlderAll,
    Cancel,
}

/// Resolver that always gives the same answer (non-interactive use, tests).
pub fn always(r: Resolution) -> impl Fn(&Conflict<'_>) -> Resolution + Send + Sync {
    move |_| r.clone()
}

#[derive(Debug, Default)]
pub struct OpSummary {
    /// Top-level items completed.
    pub done: usize,
    pub skipped: usize,
    pub failed: Vec<(PathBuf, String)>,
}

impl OpSummary {
    pub fn is_clean(&self) -> bool {
        self.failed.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMode {
    Trash,
    Permanent,
}

// ---------------------------------------------------------------- names ----

/// Like [`rename_item`], but an existing item with the new name is removed first
/// (the answer "Overwrite" of the name-conflict dialog).
pub fn rename_overwrite(path: &Path, new_name: &str) -> Result<PathBuf, FileOpError> {
    validate_name(new_name)?;
    let new = path.with_file_name(new_name);
    if new == path {
        return Ok(new);
    }
    if fs::symlink_metadata(&new).is_ok() {
        remove_any(&new).map_err(|e| FileOpError::io(&new, e))?;
    }
    fs::rename(path, &new).map_err(|e| FileOpError::io(path, e))?;
    Ok(new)
}

/// A single path component usable as a file name.
pub fn validate_name(name: &str) -> Result<(), FileOpError> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(FileOpError::InvalidName(format!("`{name}` is not allowed")));
    }
    if name.contains('/') || name.contains('\0') {
        return Err(FileOpError::InvalidName(
            "must not contain `/` or NUL".into(),
        ));
    }
    if name.len() > 255 {
        return Err(FileOpError::InvalidName("longer than 255 bytes".into()));
    }
    Ok(())
}

/// Create `parent/name` as a new directory and return its path.
pub fn make_dir(parent: &Path, name: &str) -> Result<PathBuf, FileOpError> {
    validate_name(name)?;
    let p = parent.join(name);
    fs::create_dir(&p).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => FileOpError::AlreadyExists(p.clone()),
        _ => FileOpError::io(&p, e),
    })?;
    Ok(p)
}

/// Create an empty file `parent/name` (fails if it exists) and return its path.
pub fn make_file(parent: &Path, name: &str) -> Result<PathBuf, FileOpError> {
    validate_name(name)?;
    let p = parent.join(name);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&p)
        .map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => FileOpError::AlreadyExists(p.clone()),
            _ => FileOpError::io(&p, e),
        })?;
    Ok(p)
}

/// Rename within the same directory. Refuses to replace an existing item.
/// Returns the new path (the old one when the name is unchanged).
pub fn rename_item(path: &Path, new_name: &str) -> Result<PathBuf, FileOpError> {
    validate_name(new_name)?;
    if path.file_name() == Some(OsStr::new(new_name)) {
        return Ok(path.to_path_buf());
    }
    let new = path.with_file_name(new_name);
    if fs::symlink_metadata(&new).is_ok() {
        return Err(FileOpError::AlreadyExists(new));
    }
    fs::rename(path, &new).map_err(|e| FileOpError::io(path, e))?;
    Ok(new)
}

/// Name of a duplicate made by Copy + Paste in the same folder: `Copy (1) - name`,
/// `Copy (2) - name`, ... first free in `dir`. A name that already has the prefix is
/// not stacked (`Copy (1) - a.txt` -> `Copy (2) - a.txt`).
pub fn duplicate_name(dir: &Path, name: &OsStr) -> PathBuf {
    let base = strip_copy_prefix(name.as_bytes());
    for n in 1u32.. {
        let mut cand = format!("Copy ({n}) - ").into_bytes();
        cand.extend_from_slice(base);
        let p = dir.join(OsString::from_vec(cand));
        if fs::symlink_metadata(&p).is_err() {
            return p;
        }
    }
    unreachable!("u32 range exhausted")
}

/// `Copy (3) - x` -> `x`; anything else unchanged.
fn strip_copy_prefix(name: &[u8]) -> &[u8] {
    let rest = name.strip_prefix(b"Copy (").unwrap_or(name);
    if rest.len() == name.len() {
        return name;
    }
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    match rest[digits..].strip_prefix(b") - ") {
        Some(tail) if digits > 0 && !tail.is_empty() => tail,
        _ => name,
    }
}

/// `name.ext` -> `name (copy).ext`, `name (copy 2).ext`, ... first free in `dir`.
pub fn free_name(dir: &Path, name: &OsStr) -> PathBuf {
    let bytes = name.as_bytes();
    let dot = bytes.iter().rposition(|&b| b == b'.').filter(|&i| i > 0);
    let (stem, ext) = match dot {
        Some(i) => (&bytes[..i], &bytes[i..]),
        None => (bytes, &bytes[..0]),
    };
    for n in 1u32.. {
        let mut cand = stem.to_vec();
        if n == 1 {
            cand.extend_from_slice(b" (copy)");
        } else {
            cand.extend_from_slice(format!(" (copy {n})").as_bytes());
        }
        cand.extend_from_slice(ext);
        let p = dir.join(OsString::from_vec(cand));
        if fs::symlink_metadata(&p).is_err() {
            return p;
        }
    }
    unreachable!("u32 range exhausted")
}

// ------------------------------------------------------------- progress ----

struct Tracker<'a> {
    ctx: &'a TaskContext,
    total_bytes: u64,
    done_bytes: u64,
    total_items: u64,
    done_items: u64,
    /// Optional pause gate and live numbers for the status window.
    monitor: Option<&'a TransferMonitor>,
    total_files: u64,
    done_files: u64,
    cur_from: PathBuf,
    cur_to: PathBuf,
    cur_done: u64,
    cur_total: u64,
    attrs: AttrPlan,
}

impl Tracker<'_> {
    fn check_cancel(&self) -> Result<(), FileOpError> {
        if self.ctx.is_cancelled() {
            Err(FileOpError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// A new file starts: remember what the status window shows.
    fn begin_file(&mut self, from: &Path, to: &Path, size: u64) {
        self.cur_from = from.to_path_buf();
        self.cur_to = to.to_path_buf();
        self.cur_done = 0;
        self.cur_total = size;
        self.publish();
    }

    fn publish(&self) {
        if let Some(m) = self.monitor {
            m.publish(TransferStats {
                from: self.cur_from.clone(),
                to: self.cur_to.clone(),
                file_done: self.cur_done,
                file_total: self.cur_total,
                files_done: self.done_files,
                files_total: self.total_files,
                bytes_done: self.done_bytes,
                bytes_total: self.total_bytes,
            });
        }
    }

    /// Chunk boundary: wait while paused. `Cancelled` when cancelled meanwhile.
    fn gate(&self) -> Result<(), FileOpError> {
        if let Some(m) = self.monitor {
            if !m.pause.wait_while_paused(&|| self.ctx.is_cancelled()) {
                return Err(FileOpError::Cancelled);
            }
        }
        self.check_cancel()
    }

    fn report(&self, message: &str) {
        self.publish();
        let (done, total) = if self.total_bytes > 0 {
            (self.done_bytes, self.total_bytes)
        } else {
            (self.done_items, self.total_items)
        };
        self.ctx.report(Progress {
            done,
            total: Some(total.max(1)),
            message: message.to_string(),
        });
    }
}

/// Items (folders included), bytes and non-folder entries ("files") below one source.
#[derive(Debug, Clone, Copy, Default)]
struct Counts {
    items: u64,
    bytes: u64,
    files: u64,
}

/// Count below `p` (symlinks are not followed).
fn scan_one(p: &Path) -> Counts {
    fn walk(p: &Path, c: &mut Counts) {
        let Ok(md) = fs::symlink_metadata(p) else {
            return;
        };
        c.items += 1;
        if md.is_dir() {
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    walk(&e.path(), c);
                }
            }
        } else {
            c.files += 1;
            if md.is_file() {
                c.bytes += md.len();
            }
        }
    }
    let mut c = Counts::default();
    walk(p, &mut c);
    c
}

// -------------------------------------------------------------- conflicts --

#[derive(Default)]
struct Sticky(Option<Resolution>);

enum Decision {
    Proceed,
    ProceedAt(PathBuf),
    Skip,
}

fn resolve(
    src: &Path,
    dst: &Path,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    sticky: &mut Sticky,
) -> Result<Decision, FileOpError> {
    let mut choice = match &sticky.0 {
        Some(r) => r.clone(),
        None => resolver(&Conflict {
            source: src,
            target: dst,
        }),
    };
    if choice == Resolution::OverwriteOlderAll {
        sticky.0 = Some(choice.clone());
        let newer = match (
            fs::metadata(src).and_then(|m| m.modified()),
            fs::metadata(dst).and_then(|m| m.modified()),
        ) {
            (Ok(s), Ok(d)) => s > d,
            _ => true,
        };
        choice = if newer {
            Resolution::Overwrite
        } else {
            Resolution::Skip
        };
    }
    Ok(match choice {
        Resolution::Cancel => return Err(FileOpError::Cancelled),
        Resolution::Skip => Decision::Skip,
        Resolution::SkipAll => {
            sticky.0 = Some(choice.clone());
            Decision::Skip
        }
        Resolution::Overwrite => Decision::Proceed,
        Resolution::OverwriteAll => {
            sticky.0 = Some(choice.clone());
            Decision::Proceed
        }
        Resolution::Rename(name) => {
            let np = dst.parent().unwrap_or(Path::new("/")).join(name);
            if fs::symlink_metadata(&np).is_err() {
                Decision::ProceedAt(np)
            } else {
                // The new name is taken as well: ask again about that one.
                return resolve(src, &np, resolver, sticky);
            }
        }
        Resolution::KeepBoth | Resolution::KeepBothAll => {
            if choice == Resolution::KeepBothAll {
                sticky.0 = Some(choice.clone());
            }
            let dir = dst.parent().unwrap_or(Path::new("/"));
            Decision::ProceedAt(free_name(dir, dst.file_name().unwrap_or_default()))
        }
        Resolution::OverwriteOlderAll => unreachable!("mapped above"),
    })
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

fn remove_any(p: &Path) -> io::Result<()> {
    let md = fs::symlink_metadata(p)?;
    if md.is_dir() {
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    }
}

// ------------------------------------------------------------------ copy ---

/// Copy `src` to exactly `dst` (already conflict-resolved: `dst` may exist and
/// will then be replaced for files / merged for directories).
fn copy_node(
    src: &Path,
    dst: &Path,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    sticky: &mut Sticky,
    t: &mut Tracker<'_>,
) -> Result<bool, FileOpError> {
    t.check_cancel()?;
    let md = fs::symlink_metadata(src).map_err(|e| FileOpError::io(src, e))?;
    let target_md = fs::symlink_metadata(dst).ok();

    if md.is_dir() {
        match &target_md {
            Some(m) if m.is_dir() => {} // merge
            Some(_) => return Err(FileOpError::AlreadyExists(dst.to_path_buf())),
            None => fs::create_dir(dst).map_err(|e| FileOpError::io(dst, e))?,
        }
        let created = target_md.is_none();
        let filled = (|| -> Result<bool, FileOpError> {
            let mut all_ok = true;
            let rd = fs::read_dir(src).map_err(|e| FileOpError::io(src, e))?;
            let mut children: Vec<_> = rd.flatten().map(|e| e.file_name()).collect();
            children.sort();
            for name in children {
                let (s, d) = (src.join(&name), dst.join(&name));
                // Children that already exist at the target are conflicts like any other.
                let src_is_dir = fs::symlink_metadata(&s).is_ok_and(|m| m.is_dir());
                let dst_md = fs::symlink_metadata(&d).ok();
                let conflict = dst_md.as_ref().is_some_and(|m| !(src_is_dir && m.is_dir()));
                let dest = if conflict {
                    match resolve(&s, &d, resolver, sticky)? {
                        Decision::Skip => {
                            all_ok = false;
                            continue;
                        }
                        Decision::Proceed => {
                            remove_any(&d).map_err(|e| FileOpError::io(&d, e))?;
                            d
                        }
                        Decision::ProceedAt(p) => p,
                    }
                } else {
                    d
                };
                all_ok &= copy_node(&s, &dest, resolver, sticky, t)?;
            }
            Ok(all_ok)
        })();
        let all_ok = match filled {
            Ok(all_ok) => all_ok,
            Err(e) => {
                // A directory this copy created and could not fill (unreadable source, failing
                // child) is removed again, so no empty or half-filled target is left behind.
                // Cancelling keeps what was copied so far.
                if created && !matches!(e, FileOpError::Cancelled) {
                    let _ = fs::remove_dir_all(dst);
                }
                return Err(e);
            }
        };
        // Owner and mode last, so read-only source dirs can still be filled. A directory that
        // already existed (merge) keeps its attributes.
        if created {
            t.attrs.apply(dst, &md);
        }
        t.done_items += 1;
        return Ok(all_ok);
    }

    if md.file_type().is_symlink() {
        let link = fs::read_link(src).map_err(|e| FileOpError::io(src, e))?;
        if target_md.is_some() {
            remove_any(dst).map_err(|e| FileOpError::io(dst, e))?;
        }
        std::os::unix::fs::symlink(&link, dst).map_err(|e| FileOpError::io(dst, e))?;
        t.attrs.apply(dst, &md);
        t.done_items += 1;
        t.done_files += 1;
        return Ok(true);
    }

    if !md.is_file() {
        return Err(FileOpError::io(
            src,
            io::Error::new(
                io::ErrorKind::Unsupported,
                "special files (sockets, devices, FIFOs) are not copied",
            ),
        ));
    }

    // Regular file: write to a part file, then rename into place.
    let part = dst.with_file_name({
        let mut n = OsString::from(".");
        n.push(dst.file_name().unwrap_or_default());
        n.push(".tg-part");
        n
    });
    t.begin_file(src, dst, md.len());
    let result = copy_file_data(src, &part, &md, t);
    match result {
        Ok(()) => {
            if let Some(m) = &target_md {
                if m.is_dir() {
                    let _ = fs::remove_file(&part);
                    return Err(FileOpError::AlreadyExists(dst.to_path_buf()));
                }
            }
            fs::rename(&part, dst).map_err(|e| {
                let _ = fs::remove_file(&part);
                FileOpError::io(dst, e)
            })?;
            t.done_items += 1;
            t.done_files += 1;
            Ok(true)
        }
        Err(e) => {
            let _ = fs::remove_file(&part);
            Err(e)
        }
    }
}

/// Debug builds only: `TURTLEGIT_COPY_DELAY_MS=40` sleeps that long after every chunk, so a copy
/// can be watched (pause, cancel, screenshots) without gigabytes of data. Release builds ignore it.
#[cfg(debug_assertions)]
fn debug_slow_down() {
    use std::sync::OnceLock;
    static DELAY: OnceLock<u64> = OnceLock::new();
    let ms = *DELAY.get_or_init(|| {
        std::env::var("TURTLEGIT_COPY_DELAY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    });
    if ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

#[cfg(not(debug_assertions))]
fn debug_slow_down() {}

fn copy_file_data(
    src: &Path,
    part: &Path,
    md: &fs::Metadata,
    t: &mut Tracker<'_>,
) -> Result<(), FileOpError> {
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut input = fs::File::open(src).map_err(|e| FileOpError::io(src, e))?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(part)
        .map_err(|e| FileOpError::io(part, e))?;
    let mut buf = vec![0u8; CHUNK];
    t.report(&name);
    loop {
        t.gate()?;
        let n = input.read(&mut buf).map_err(|e| FileOpError::io(src, e))?;
        if n == 0 {
            break;
        }
        output
            .write_all(&buf[..n])
            .map_err(|e| FileOpError::io(part, e))?;
        t.done_bytes += n as u64;
        t.cur_done += n as u64;
        t.report(&name);
        debug_slow_down();
    }
    output.flush().map_err(|e| FileOpError::io(part, e))?;
    // mtime first (chmod / chown do not touch it), then owner and mode (chown clears setuid).
    if let Ok(m) = md.modified() {
        let _ = output.set_modified(m);
    }
    drop(output);
    t.attrs.apply(part, md);
    Ok(())
}

/// Both trees have the same entries; regular files have the same size.
fn same_shape(src: &Path, dst: &Path) -> bool {
    let (Ok(a), Ok(b)) = (fs::symlink_metadata(src), fs::symlink_metadata(dst)) else {
        return false;
    };
    if a.is_dir() {
        if !b.is_dir() {
            return false;
        }
        let Ok(rd) = fs::read_dir(src) else {
            return false;
        };
        rd.flatten()
            .all(|e| same_shape(&e.path(), &dst.join(e.file_name())))
    } else if a.is_file() {
        b.is_file() && a.len() == b.len()
    } else {
        true
    }
}

fn refuses_into_itself(src: &Path, dest_dir: &Path) -> bool {
    match (fs::canonicalize(src), fs::canonicalize(dest_dir)) {
        (Ok(s), Ok(d)) => fs::symlink_metadata(src).is_ok_and(|m| m.is_dir()) && d.starts_with(&s),
        _ => false,
    }
}

/// Copy `sources` into the directory `dest_dir`.
pub fn copy_items(
    sources: &[PathBuf],
    dest_dir: &Path,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    ctx: &TaskContext,
) -> Result<OpSummary, FileOpError> {
    transfer(sources, dest_dir, None, resolver, ctx, false)
}

/// Like [`copy_items`], but the single source is stored under `new_name`.
pub fn copy_items_as(
    sources: &[PathBuf],
    dest_dir: &Path,
    new_name: Option<&OsStr>,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    ctx: &TaskContext,
) -> Result<OpSummary, FileOpError> {
    transfer(sources, dest_dir, new_name, resolver, ctx, false)
}

/// Like [`move_items`], but the single source is stored under `new_name`.
pub fn move_items_as(
    sources: &[PathBuf],
    dest_dir: &Path,
    new_name: Option<&OsStr>,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    ctx: &TaskContext,
) -> Result<OpSummary, FileOpError> {
    transfer(sources, dest_dir, new_name, resolver, ctx, true)
}

/// Move `sources` into the directory `dest_dir` (rename when possible, otherwise copy + delete).
pub fn move_items(
    sources: &[PathBuf],
    dest_dir: &Path,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    ctx: &TaskContext,
) -> Result<OpSummary, FileOpError> {
    transfer(sources, dest_dir, None, resolver, ctx, true)
}

/// Copy (`is_move` false) or move `sources` into `dest_dir` like [`copy_items_as`] /
/// [`move_items_as`], with a [`TransferMonitor`]: the copy pauses at the next chunk boundary
/// while `monitor.pause` is set (the half-written part file stays open; cancelling while paused
/// removes it) and the monitor receives the live numbers for the status window.
///
/// Uses [`TransferOptions::default`] (keep owner and permissions); see [`transfer_items_with`].
pub fn transfer_items(
    sources: &[PathBuf],
    dest_dir: &Path,
    new_name: Option<&OsStr>,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    ctx: &TaskContext,
    is_move: bool,
    monitor: &TransferMonitor,
) -> Result<OpSummary, FileOpError> {
    transfer_items_with(
        sources,
        dest_dir,
        new_name,
        resolver,
        ctx,
        is_move,
        monitor,
        &TransferOptions::default(),
    )
}

/// [`transfer_items`] with explicit [`TransferOptions`] (owner / permission handling of every
/// copied item; see that type for the exact semantics, including that a same-filesystem move is a
/// rename and ignores the options).
#[allow(clippy::too_many_arguments)]
pub fn transfer_items_with(
    sources: &[PathBuf],
    dest_dir: &Path,
    new_name: Option<&OsStr>,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    ctx: &TaskContext,
    is_move: bool,
    monitor: &TransferMonitor,
    opts: &TransferOptions,
) -> Result<OpSummary, FileOpError> {
    transfer_impl(
        sources,
        dest_dir,
        new_name,
        resolver,
        ctx,
        is_move,
        Some(monitor),
        false,
        None,
        *opts,
    )
}

/// Paste (Ctrl+V) of copied `sources` into `dest_dir`: like [`transfer_items`] as a copy, but an
/// item that is pasted into its own folder becomes a duplicate named by [`duplicate_name`].
///
/// Uses [`TransferOptions::default`]; see [`paste_items_with`].
pub fn paste_items(
    sources: &[PathBuf],
    dest_dir: &Path,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    ctx: &TaskContext,
    monitor: &TransferMonitor,
) -> Result<OpSummary, FileOpError> {
    paste_items_with(
        sources,
        dest_dir,
        resolver,
        ctx,
        monitor,
        &TransferOptions::default(),
    )
}

/// [`paste_items`] with explicit [`TransferOptions`].
pub fn paste_items_with(
    sources: &[PathBuf],
    dest_dir: &Path,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    ctx: &TaskContext,
    monitor: &TransferMonitor,
    opts: &TransferOptions,
) -> Result<OpSummary, FileOpError> {
    transfer_impl(
        sources,
        dest_dir,
        None,
        resolver,
        ctx,
        false,
        Some(monitor),
        false,
        Some(duplicate_name),
        *opts,
    )
}

fn transfer(
    sources: &[PathBuf],
    dest_dir: &Path,
    new_name: Option<&OsStr>,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    ctx: &TaskContext,
    is_move: bool,
) -> Result<OpSummary, FileOpError> {
    transfer_impl(
        sources,
        dest_dir,
        new_name,
        resolver,
        ctx,
        is_move,
        None,
        false,
        Some(free_name),
        TransferOptions::default(),
    )
}

/// `force_copy`: skip the rename shortcut of a move (tests; stands in for a cross-device move).
#[allow(clippy::too_many_arguments)]
fn transfer_impl(
    sources: &[PathBuf],
    dest_dir: &Path,
    new_name: Option<&OsStr>,
    resolver: &dyn Fn(&Conflict<'_>) -> Resolution,
    ctx: &TaskContext,
    is_move: bool,
    monitor: Option<&TransferMonitor>,
    force_copy: bool,
    same_dir_name: Option<fn(&Path, &OsStr) -> PathBuf>,
    opts: TransferOptions,
) -> Result<OpSummary, FileOpError> {
    let counts: Vec<Counts> = sources.iter().map(|s| scan_one(s)).collect();
    let mut t = Tracker {
        ctx,
        total_bytes: counts.iter().map(|c| c.bytes).sum(),
        done_bytes: 0,
        total_items: counts.iter().map(|c| c.items).sum(),
        done_items: 0,
        monitor,
        total_files: counts.iter().map(|c| c.files).sum(),
        done_files: 0,
        cur_from: PathBuf::new(),
        cur_to: PathBuf::new(),
        cur_done: 0,
        cur_total: 0,
        attrs: AttrPlan::new(opts),
    };
    t.publish();
    let mut sticky = Sticky::default();
    let mut summary = OpSummary::default();

    for (src, count) in sources.iter().zip(&counts) {
        t.check_cancel()?;
        let Some(name) = new_name.or_else(|| src.file_name()) else {
            summary
                .failed
                .push((src.clone(), "has no file name".into()));
            continue;
        };
        let mut dst = dest_dir.join(name);

        if refuses_into_itself(src, dest_dir) {
            summary.failed.push((
                src.clone(),
                FileOpError::IntoItself(src.clone()).to_string(),
            ));
            continue;
        }
        // Source and target are the same item.
        if same_file(src, &dst) {
            if is_move {
                summary.skipped += 1;
                continue;
            }
            match same_dir_name {
                Some(f) => dst = f(dest_dir, name),
                // Copy onto itself: ask (overwrite makes no sense, it is skipped).
                None => match resolve(src, &dst, resolver, &mut sticky)? {
                    Decision::ProceedAt(p) => dst = p,
                    Decision::Skip | Decision::Proceed => {
                        summary.skipped += 1;
                        continue;
                    }
                },
            }
        } else if fs::symlink_metadata(&dst).is_ok() {
            let both_dirs = fs::symlink_metadata(src).is_ok_and(|m| m.is_dir())
                && fs::symlink_metadata(&dst).is_ok_and(|m| m.is_dir());
            if !both_dirs {
                match resolve(src, &dst, resolver, &mut sticky)? {
                    Decision::Skip => {
                        summary.skipped += 1;
                        continue;
                    }
                    Decision::Proceed => {
                        if let Err(e) = remove_any(&dst) {
                            summary.failed.push((dst.clone(), e.to_string()));
                            continue;
                        }
                    }
                    Decision::ProceedAt(p) => dst = p,
                }
            }
        }

        let outcome = if is_move && !force_copy && fs::symlink_metadata(&dst).is_err() {
            match fs::rename(src, &dst) {
                Ok(()) => {
                    t.done_items += count.items;
                    t.done_files += count.files;
                    t.done_bytes += count.bytes;
                    Ok(true)
                }
                Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                    copy_node(src, &dst, resolver, &mut sticky, &mut t)
                }
                Err(e) => Err(FileOpError::io(src, e)),
            }
        } else {
            copy_node(src, &dst, resolver, &mut sticky, &mut t)
        };

        match outcome {
            Ok(complete) => {
                if is_move && complete && fs::symlink_metadata(src).is_ok() {
                    // The source goes only after the copy is verified (same shape and sizes).
                    if !same_shape(src, &dst) {
                        summary.failed.push((
                            src.clone(),
                            "copy could not be verified; source kept".into(),
                        ));
                        continue;
                    }
                    if let Err(e) = remove_any(src) {
                        summary.failed.push((
                            src.clone(),
                            format!("copied, but could not remove source: {e}"),
                        ));
                        continue;
                    }
                }
                if is_move && !complete {
                    summary
                        .failed
                        .push((src.clone(), "some items were skipped; source kept".into()));
                    continue;
                }
                summary.done += 1;
            }
            Err(FileOpError::Cancelled) => return Err(FileOpError::Cancelled),
            Err(e) => summary.failed.push((src.clone(), e.to_string())),
        }
        t.report(
            &src.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
    }
    Ok(summary)
}

// ---------------------------------------------------------------- delete ---

/// Delete `paths`, to the trash or permanently. Failures are collected per item.
pub fn delete_items(
    paths: &[PathBuf],
    mode: DeleteMode,
    ctx: &TaskContext,
) -> Result<OpSummary, FileOpError> {
    let mut summary = OpSummary::default();
    let total = paths.len() as u64;
    for (i, p) in paths.iter().enumerate() {
        if ctx.is_cancelled() {
            return Err(FileOpError::Cancelled);
        }
        ctx.report(Progress {
            done: i as u64,
            total: Some(total.max(1)),
            message: p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        });
        let res = match mode {
            DeleteMode::Permanent => remove_any(p).map_err(|e| FileOpError::io(p, e)),
            DeleteMode::Trash => trash(p),
        };
        match res {
            Ok(()) => summary.done += 1,
            Err(e) => summary.failed.push((p.clone(), e.to_string())),
        }
    }
    Ok(summary)
}

/// Move one item to the user's trash: `gio trash` when available (handles other
/// mounts and desktop integration), otherwise the XDG home trash
/// (`$XDG_DATA_HOME/Trash`). The home trash only works for items on the same
/// filesystem as it; others fail with an I/O error so the caller can offer
/// permanent deletion.
pub fn trash(path: &Path) -> Result<(), FileOpError> {
    match Command::new("gio")
        .arg("trash")
        .arg("--")
        .arg(path)
        .output()
    {
        Ok(out) if out.status.success() => return Ok(()),
        Ok(_) | Err(_) => {} // fall back
    }
    let root = home_trash_dir().ok_or_else(|| {
        FileOpError::io(
            path,
            io::Error::new(io::ErrorKind::NotFound, "no trash directory (HOME not set)"),
        )
    })?;
    trash_to(path, &root).map(|_| ())
}

fn home_trash_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|d| d.data_dir().join("Trash"))
}

/// Trash into an explicit trash root (`<root>/files`, `<root>/info`) following the
/// freedesktop.org Trash specification. Returns the path inside `files/`.
pub fn trash_to(path: &Path, trash_root: &Path) -> Result<PathBuf, FileOpError> {
    let abs = fs::canonicalize(path.parent().unwrap_or(Path::new(".")))
        .map_err(|e| FileOpError::io(path, e))?;
    let abs = abs.join(
        path.file_name()
            .ok_or_else(|| FileOpError::InvalidName("no file name".into()))?,
    );
    fs::symlink_metadata(&abs).map_err(|e| FileOpError::io(path, e))?;

    let files = trash_root.join("files");
    let info = trash_root.join("info");
    for d in [&files, &info] {
        fs::create_dir_all(d).map_err(|e| FileOpError::io(d, e))?;
    }

    // Unique name: the info file is created exclusively, which reserves the name.
    let base = abs.file_name().unwrap_or_default().to_os_string();
    let mut n = 0u32;
    let (name, mut info_file) = loop {
        let mut cand = base.clone();
        if n > 0 {
            cand.push(format!(".{n}"));
        }
        let mut info_name = cand.clone();
        info_name.push(".trashinfo");
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(info.join(&info_name))
        {
            Ok(f) if fs::symlink_metadata(files.join(&cand)).is_err() => break (cand, f),
            Ok(_) => {
                let _ = fs::remove_file(info.join(&info_name));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(FileOpError::io(&info.join(&info_name), e)),
        }
        n += 1;
    };
    let mut info_path = info.join(&name);
    info_path.as_mut_os_string().push(".trashinfo");

    let content = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode_path(&abs),
        local_iso_now()
    );
    if let Err(e) = info_file.write_all(content.as_bytes()) {
        let _ = fs::remove_file(&info_path);
        return Err(FileOpError::io(&info_path, e));
    }

    let dest = files.join(&name);
    if let Err(e) = fs::rename(&abs, &dest) {
        let _ = fs::remove_file(&info_path);
        return Err(FileOpError::io(&abs, e));
    }
    Ok(dest)
}

fn percent_encode_path(p: &Path) -> String {
    let mut out = String::new();
    for &b in p.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `YYYY-MM-DDThh:mm:ss` in local time (via `date`), falling back to UTC.
fn local_iso_now() -> String {
    if let Ok(out) = Command::new("date").arg("+%Y-%m-%dT%H:%M:%S").output() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() && s.len() == 19 {
            return s;
        }
    }
    utc_iso(SystemTime::now())
}

/// UTC `YYYY-MM-DDThh:mm:ss` for a time (civil-from-days algorithm).
fn utc_iso(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    fn tmp(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "tg-fileops-{}-{}-{}",
            std::process::id(),
            tag,
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn ctx() -> TaskContext {
        TaskContext {
            cancel: Arc::new(AtomicBool::new(false)),
            progress: None,
        }
    }
    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }
    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap()
    }
    fn v(p: &[&Path]) -> Vec<PathBuf> {
        p.iter().map(|p| p.to_path_buf()).collect()
    }

    #[test]
    fn copy_file_and_tree_preserving_mode_and_symlinks() {
        let d = tmp("copy");
        let (src, dst) = (d.join("src"), d.join("dst"));
        write(&src.join("a.txt"), "A");
        write(&src.join("sub/b.txt"), "B");
        fs::set_permissions(src.join("a.txt"), fs::Permissions::from_mode(0o751)).unwrap();
        symlink("a.txt", src.join("link")).unwrap();
        fs::create_dir(&dst).unwrap();

        let s = copy_items(&v(&[&src]), &dst, &always(Resolution::Skip), &ctx()).unwrap();
        assert_eq!((s.done, s.skipped, s.failed.len()), (1, 0, 0));
        assert_eq!(read(&dst.join("src/a.txt")), "A");
        assert_eq!(read(&dst.join("src/sub/b.txt")), "B");
        assert_eq!(
            fs::metadata(dst.join("src/a.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o751
        );
        assert_eq!(
            fs::read_link(dst.join("src/link")).unwrap(),
            Path::new("a.txt")
        );
        assert!(src.join("a.txt").exists(), "source untouched");
        assert!(fs::read_dir(dst.join("src")).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tg-part")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn conflict_resolutions() {
        let d = tmp("conf");
        let dst = d.join("dst");
        write(&d.join("f.txt"), "new");
        write(&dst.join("f.txt"), "old");
        let src = v(&[&d.join("f.txt")]);

        let s = copy_items(&src, &dst, &always(Resolution::Skip), &ctx()).unwrap();
        assert_eq!((s.done, s.skipped), (0, 1));
        assert_eq!(read(&dst.join("f.txt")), "old");

        copy_items(&src, &dst, &always(Resolution::KeepBoth), &ctx()).unwrap();
        assert_eq!(read(&dst.join("f (copy).txt")), "new");
        assert_eq!(read(&dst.join("f.txt")), "old");

        copy_items(&src, &dst, &always(Resolution::Overwrite), &ctx()).unwrap();
        assert_eq!(read(&dst.join("f.txt")), "new");

        let r = copy_items(&src, &dst, &always(Resolution::Cancel), &ctx());
        assert!(matches!(r, Err(FileOpError::Cancelled)));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn sticky_all_answers_ask_only_once() {
        let d = tmp("sticky");
        let dst = d.join("dst");
        for n in ["1", "2", "3"] {
            write(&d.join(format!("s/{n}")), "new");
            write(&dst.join(n), "old");
        }
        let asked = Mutex::new(0);
        let resolver = |_: &Conflict<'_>| {
            *asked.lock().unwrap() += 1;
            Resolution::OverwriteAll
        };
        let srcs: Vec<_> = ["1", "2", "3"]
            .iter()
            .map(|n| d.join("s").join(n))
            .collect();
        let s = copy_items(&srcs, &dst, &resolver, &ctx()).unwrap();
        assert_eq!(s.done, 3);
        assert_eq!(*asked.lock().unwrap(), 1);
        assert!(["1", "2", "3"].iter().all(|n| read(&dst.join(n)) == "new"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn directories_merge_and_nested_conflicts_are_resolved() {
        let d = tmp("merge");
        write(&d.join("a/x"), "new-x");
        write(&d.join("a/y"), "new-y");
        write(&d.join("dst/a/x"), "old-x");
        write(&d.join("dst/a/z"), "old-z");
        copy_items(
            &v(&[&d.join("a")]),
            &d.join("dst"),
            &always(Resolution::Skip),
            &ctx(),
        )
        .unwrap();
        assert_eq!(read(&d.join("dst/a/x")), "old-x");
        assert_eq!(read(&d.join("dst/a/y")), "new-y");
        assert_eq!(read(&d.join("dst/a/z")), "old-z");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn copy_onto_itself_makes_a_copy_and_dir_into_itself_is_refused() {
        let d = tmp("self");
        write(&d.join("f.txt"), "x");
        copy_items(
            &v(&[&d.join("f.txt")]),
            &d,
            &always(Resolution::Skip),
            &ctx(),
        )
        .unwrap();
        assert_eq!(read(&d.join("f (copy).txt")), "x");

        write(&d.join("dir/inner"), "i");
        let s = copy_items(
            &v(&[&d.join("dir")]),
            &d.join("dir"),
            &always(Resolution::Skip),
            &ctx(),
        )
        .unwrap();
        assert_eq!(s.failed.len(), 1);
        assert!(s.failed[0].1.contains("into itself"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn move_renames_and_removes_source() {
        let d = tmp("move");
        write(&d.join("a/f"), "F");
        fs::create_dir(d.join("dst")).unwrap();
        let s = move_items(
            &v(&[&d.join("a")]),
            &d.join("dst"),
            &always(Resolution::Skip),
            &ctx(),
        )
        .unwrap();
        assert_eq!(s.done, 1);
        assert!(!d.join("a").exists());
        assert_eq!(read(&d.join("dst/a/f")), "F");
        // same location is a no-op
        let s = move_items(
            &v(&[&d.join("dst/a")]),
            &d.join("dst"),
            &always(Resolution::Skip),
            &ctx(),
        )
        .unwrap();
        assert_eq!((s.done, s.skipped), (0, 1));
        assert!(d.join("dst/a/f").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn move_with_skipped_conflict_keeps_source() {
        let d = tmp("moveskip");
        write(&d.join("a/x"), "new");
        write(&d.join("a/y"), "new");
        write(&d.join("dst/a/x"), "old");
        let s = move_items(
            &v(&[&d.join("a")]),
            &d.join("dst"),
            &always(Resolution::Skip),
            &ctx(),
        )
        .unwrap();
        assert_eq!(s.failed.len(), 1);
        assert!(d.join("a/x").exists(), "source kept because x was skipped");
        assert_eq!(read(&d.join("dst/a/y")), "new");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn copying_an_unreadable_folder_leaves_no_target_behind() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("unreadable");
        write(&d.join("src/locked/inner"), "secret");
        write(&d.join("src/open/ok"), "fine");
        write(&d.join("dst/keep"), "mine");
        fs::set_permissions(d.join("src/locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(d.join("src/locked")).is_ok(); // running as root
                                                                   // the unreadable folder itself
        let s = copy_items(
            &v(&[&d.join("src/locked")]),
            &d.join("dst"),
            &always(Resolution::Skip),
            &ctx(),
        )
        .unwrap();
        // a parent whose child cannot be read: this copy created `top`, so it is removed whole
        let s2 = copy_items(
            &v(&[&d.join("src")]),
            &d.join("dst"),
            &always(Resolution::Skip),
            &ctx(),
        )
        .unwrap();
        fs::set_permissions(d.join("src/locked"), fs::Permissions::from_mode(0o755)).unwrap();
        if !readable {
            assert_eq!(s.failed.len(), 1, "the error is still reported");
            assert!(
                !d.join("dst/locked").exists(),
                "no empty target folder left"
            );
            assert_eq!(s2.failed.len(), 1);
            assert!(
                !d.join("dst/src").exists(),
                "nothing this copy created is left"
            );
        }
        assert_eq!(
            read(&d.join("dst/keep")),
            "mine",
            "existing content is untouched"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn cancel_mid_copy_leaves_no_part_files() {
        let d = tmp("cancel");
        write(&d.join("big"), &"x".repeat(3 * CHUNK));
        fs::create_dir(d.join("dst")).unwrap();
        let c = TaskContext {
            cancel: Arc::new(AtomicBool::new(false)),
            progress: None,
        };
        let flag = Arc::clone(&c.cancel);
        let c = TaskContext {
            cancel: c.cancel,
            progress: Some(Arc::new(move |p: Progress| {
                if p.done > 0 {
                    flag.store(true, Ordering::Relaxed);
                }
            })),
        };
        let r = copy_items(
            &v(&[&d.join("big")]),
            &d.join("dst"),
            &always(Resolution::Skip),
            &c,
        );
        assert!(matches!(r, Err(FileOpError::Cancelled)));
        assert_eq!(fs::read_dir(d.join("dst")).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn progress_reaches_total_bytes() {
        let d = tmp("prog");
        write(&d.join("f"), &"y".repeat(CHUNK + 10));
        fs::create_dir(d.join("dst")).unwrap();
        let last = Arc::new(Mutex::new(None));
        let l = Arc::clone(&last);
        let c = TaskContext {
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Some(Arc::new(move |p| *l.lock().unwrap() = Some(p))),
        };
        copy_items(
            &v(&[&d.join("f")]),
            &d.join("dst"),
            &always(Resolution::Skip),
            &c,
        )
        .unwrap();
        let p = last.lock().unwrap().clone().unwrap();
        assert_eq!(
            (p.done, p.total),
            ((CHUNK + 10) as u64, Some((CHUNK + 10) as u64))
        );
        let _ = fs::remove_dir_all(&d);
    }

    // ---- chunked copy with a monitor: pause / resume / cancel / move ----

    fn counted(sizes: &[usize], d: &Path) -> Vec<PathBuf> {
        sizes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let p = d.join(format!("f{i}"));
                write(&p, &"z".repeat(*n));
                p
            })
            .collect()
    }

    #[test]
    fn monitor_reports_chunked_progress_and_final_numbers() {
        let d = tmp("mon");
        let src = counted(&[3 * CHUNK + 5, 10], &d);
        fs::create_dir(d.join("dst")).unwrap();
        let reports = Arc::new(Mutex::new(Vec::<u64>::new()));
        let r = Arc::clone(&reports);
        let c = TaskContext {
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Some(Arc::new(move |p: Progress| r.lock().unwrap().push(p.done))),
        };
        let mon = TransferMonitor::new();
        let s = transfer_items(
            &src,
            &d.join("dst"),
            None,
            &always(Resolution::Skip),
            &c,
            false,
            &mon,
        )
        .unwrap();
        assert_eq!(s.done, 2);
        let st = mon.snapshot();
        assert_eq!((st.files_done, st.files_total), (2, 2));
        assert_eq!(st.bytes_done, (3 * CHUNK + 15) as u64);
        assert_eq!(st.bytes_total, st.bytes_done);
        assert_eq!(st.from, d.join("f1"));
        assert_eq!(st.to, d.join("dst").join("f1"));
        assert_eq!((st.file_done, st.file_total), (10, 10));
        let reps = reports.lock().unwrap();
        assert!(reps.len() >= 5, "a report per chunk: {reps:?}");
        assert!(reps.windows(2).all(|w| w[0] <= w[1]), "monotonic");
        let _ = fs::remove_dir_all(&d);
    }

    /// Run a transfer on a thread; `on_chunk` runs on the worker after every progress report.
    fn spawn_copy(
        src: Vec<PathBuf>,
        dst: PathBuf,
        is_move: bool,
        force_copy: bool,
        mon: Arc<TransferMonitor>,
        cancel: Arc<AtomicBool>,
        on_chunk: impl Fn(u64) + Send + Sync + 'static,
    ) -> std::thread::JoinHandle<Result<OpSummary, FileOpError>> {
        std::thread::spawn(move || {
            let c = TaskContext {
                cancel,
                progress: Some(Arc::new(move |p: Progress| on_chunk(p.done))),
            };
            transfer_impl(
                &src,
                &dst,
                None,
                &always(Resolution::Skip),
                &c,
                is_move,
                Some(&mon),
                force_copy,
                Some(free_name),
                TransferOptions::default(),
            )
        })
    }

    #[test]
    fn pause_stops_at_a_chunk_boundary_and_resume_continues() {
        let d = tmp("pause");
        let src = counted(&[8 * CHUNK], &d);
        fs::create_dir(d.join("dst")).unwrap();
        let mon = Arc::new(TransferMonitor::new());
        let m = Arc::clone(&mon);
        let once = AtomicBool::new(false);
        let job = spawn_copy(
            src,
            d.join("dst"),
            false,
            false,
            Arc::clone(&mon),
            Arc::new(AtomicBool::new(false)),
            move |done| {
                if done >= 2 * CHUNK as u64 && !once.swap(true, Ordering::SeqCst) {
                    m.pause.pause();
                }
            },
        );
        std::thread::sleep(std::time::Duration::from_millis(400));
        let a = mon.snapshot().bytes_done;
        assert!(
            a >= 2 * CHUNK as u64 && a < 8 * CHUNK as u64,
            "stopped at {a}"
        );
        assert_eq!(a % CHUNK as u64, 0, "on a chunk boundary");
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(mon.snapshot().bytes_done, a, "counter frozen while paused");
        let part = d.join("dst").join(".f0.tg-part");
        assert_eq!(fs::metadata(&part).unwrap().len(), a, "part file kept open");
        assert!(!d.join("dst").join("f0").exists());
        mon.pause.resume();
        let s = job.join().unwrap().unwrap();
        assert_eq!(s.done, 1);
        assert_eq!(
            fs::metadata(d.join("dst").join("f0")).unwrap().len(),
            (8 * CHUNK) as u64
        );
        assert_eq!(read(&d.join("dst").join("f0")), "z".repeat(8 * CHUNK));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn cancel_while_paused_removes_the_partial_file() {
        let d = tmp("pausecancel");
        let src = counted(&[8 * CHUNK], &d);
        fs::create_dir(d.join("dst")).unwrap();
        let mon = Arc::new(TransferMonitor::new());
        let m = Arc::clone(&mon);
        let cancel = Arc::new(AtomicBool::new(false));
        let job = spawn_copy(
            src,
            d.join("dst"),
            false,
            false,
            Arc::clone(&mon),
            Arc::clone(&cancel),
            move |done| {
                if done >= CHUNK as u64 {
                    m.pause.pause();
                }
            },
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(d.join("dst").join(".f0.tg-part").exists());
        cancel.store(true, Ordering::Relaxed);
        mon.pause.wake();
        assert!(matches!(job.join().unwrap(), Err(FileOpError::Cancelled)));
        assert_eq!(fs::read_dir(d.join("dst")).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn move_by_copy_deletes_the_source_only_after_the_copy() {
        let d = tmp("movecopy");
        let src = counted(&[2 * CHUNK + 1], &d);
        fs::create_dir(d.join("dst")).unwrap();
        let (sp, seen) = (src[0].clone(), Arc::new(AtomicBool::new(true)));
        let s2 = Arc::clone(&seen);
        let job = spawn_copy(
            src,
            d.join("dst"),
            true,
            true,
            Arc::new(TransferMonitor::new()),
            Arc::new(AtomicBool::new(false)),
            move |done| {
                // While chunks are still being written the source must exist.
                if done < (2 * CHUNK + 1) as u64 && !sp.exists() {
                    s2.store(false, Ordering::SeqCst);
                }
            },
        );
        let s = job.join().unwrap().unwrap();
        assert_eq!(s.done, 1);
        assert!(
            seen.load(Ordering::SeqCst),
            "source existed during the copy"
        );
        assert!(!d.join("f0").exists(), "source removed afterwards");
        assert_eq!(
            fs::metadata(d.join("dst").join("f0")).unwrap().len(),
            (2 * CHUNK + 1) as u64
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn cancelled_move_by_copy_leaves_sources_untouched() {
        let d = tmp("movecancel");
        let src = counted(&[4 * CHUNK, 100], &d);
        fs::create_dir(d.join("dst")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = Arc::clone(&cancel);
        let job = spawn_copy(
            src,
            d.join("dst"),
            true,
            true,
            Arc::new(TransferMonitor::new()),
            Arc::clone(&cancel),
            move |done| {
                if done >= CHUNK as u64 {
                    c2.store(true, Ordering::Relaxed);
                }
            },
        );
        assert!(matches!(job.join().unwrap(), Err(FileOpError::Cancelled)));
        assert_eq!(
            fs::metadata(d.join("f0")).unwrap().len(),
            (4 * CHUNK) as u64
        );
        assert!(d.join("f1").exists());
        assert_eq!(fs::read_dir(d.join("dst")).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rename_move_counts_as_done_in_the_monitor() {
        let d = tmp("moverename");
        let src = counted(&[1000, 24], &d);
        fs::create_dir(d.join("dst")).unwrap();
        let mon = TransferMonitor::new();
        transfer_items(
            &src,
            &d.join("dst"),
            None,
            &always(Resolution::Skip),
            &ctx(),
            true,
            &mon,
        )
        .unwrap();
        let st = mon.snapshot();
        assert_eq!((st.files_done, st.files_total), (2, 2));
        assert_eq!((st.bytes_done, st.bytes_total), (1024, 1024));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn same_shape_detects_size_differences() {
        let d = tmp("shape");
        write(&d.join("a"), "123");
        write(&d.join("b"), "12");
        assert!(same_shape(&d.join("a"), &d.join("a")));
        assert!(!same_shape(&d.join("a"), &d.join("b")));
        assert!(!same_shape(&d.join("a"), &d.join("missing")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn delete_permanent_handles_files_dirs_and_symlinks_without_following() {
        let d = tmp("del");
        write(&d.join("keep/precious"), "p");
        write(&d.join("dir/f"), "f");
        symlink(d.join("keep"), d.join("dir/link")).unwrap();
        write(&d.join("file"), "x");
        let s = delete_items(
            &v(&[&d.join("dir"), &d.join("file"), &d.join("missing")]),
            DeleteMode::Permanent,
            &ctx(),
        )
        .unwrap();
        assert_eq!((s.done, s.failed.len()), (2, 1));
        assert!(!d.join("dir").exists() && !d.join("file").exists());
        assert!(d.join("keep/precious").exists(), "link target must survive");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn trash_follows_the_freedesktop_layout_and_uniquifies() {
        let d = tmp("trash");
        let root = d.join("Trash");
        write(&d.join("a/doc name.txt"), "1");
        let t1 = trash_to(&d.join("a/doc name.txt"), &root).unwrap();
        assert_eq!(read(&t1), "1");
        assert!(!d.join("a/doc name.txt").exists());
        write(&d.join("a/doc name.txt"), "2");
        let t2 = trash_to(&d.join("a/doc name.txt"), &root).unwrap();
        assert_ne!(t1, t2);
        let info = read(&root.join("info/doc name.txt.trashinfo"));
        assert!(info.starts_with("[Trash Info]\nPath="));
        assert!(info.contains("doc%20name.txt"));
        let date_line = info
            .lines()
            .find(|l| l.starts_with("DeletionDate="))
            .unwrap();
        assert_eq!(date_line.len(), "DeletionDate=".len() + 19);
        assert!(root.join("info/doc name.txt.1.trashinfo").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn utc_iso_known_values() {
        assert_eq!(utc_iso(UNIX_EPOCH), "1970-01-01T00:00:00");
        assert_eq!(
            utc_iso(UNIX_EPOCH + std::time::Duration::from_secs(951_782_400 + 3661)),
            "2000-02-29T01:01:01"
        );
        assert_eq!(
            utc_iso(UNIX_EPOCH + std::time::Duration::from_secs(1_709_164_800)),
            "2024-02-29T00:00:00"
        );
    }

    #[test]
    fn names_and_rename() {
        let d = tmp("names");
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_name("ok name.txt").is_ok());
        let dir = make_dir(&d, "new").unwrap();
        assert!(matches!(
            make_dir(&d, "new"),
            Err(FileOpError::AlreadyExists(_))
        ));
        let f = make_file(&d, "f.txt").unwrap();
        assert!(matches!(
            make_file(&d, "f.txt"),
            Err(FileOpError::AlreadyExists(_))
        ));
        let r = rename_item(&f, "g.txt").unwrap();
        assert_eq!(r, d.join("g.txt"));
        assert!(matches!(
            rename_item(&r, "new"),
            Err(FileOpError::AlreadyExists(_))
        ));
        assert_eq!(rename_item(&r, "g.txt").unwrap(), r);
        assert!(rename_item(&dir, "a/b").is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn copy_and_move_with_new_name() {
        let d = tmp("asname");
        let (src, dst) = (d.join("src"), d.join("dst"));
        fs::create_dir_all(&dst).unwrap();
        write(&src, "data");
        let name = OsStr::new("renamed.txt");
        let s = copy_items_as(
            &v(&[&src]),
            &dst,
            Some(name),
            &always(Resolution::Skip),
            &ctx(),
        )
        .unwrap();
        assert_eq!(s.done, 1);
        assert_eq!(fs::read_to_string(dst.join("renamed.txt")).unwrap(), "data");
        assert!(src.exists());
        let s = move_items_as(
            &v(&[&src]),
            &dst,
            Some(OsStr::new("m.txt")),
            &always(Resolution::Skip),
            &ctx(),
        )
        .unwrap();
        assert_eq!(s.done, 1);
        assert!(!src.exists() && dst.join("m.txt").exists());
    }

    #[test]
    fn duplicate_names_count_up_and_do_not_stack() {
        let d = tmp("dupname");
        let n = |name: &str| duplicate_name(&d, OsStr::new(name));
        assert_eq!(n("a.txt"), d.join("Copy (1) - a.txt"));
        write(&d.join("Copy (1) - a.txt"), "x");
        assert_eq!(n("a.txt"), d.join("Copy (2) - a.txt"));
        // Duplicating a duplicate gives the next number, not a nested prefix.
        assert_eq!(n("Copy (1) - a.txt"), d.join("Copy (2) - a.txt"));
        write(&d.join("Copy (3) - a.txt"), "x");
        assert_eq!(n("a.txt"), d.join("Copy (2) - a.txt"));
        // Only a complete prefix is stripped.
        assert_eq!(n("Copy (x) - b"), d.join("Copy (1) - Copy (x) - b"));
        assert_eq!(n("Copy () - b"), d.join("Copy (1) - Copy () - b"));
        assert_eq!(n("Copy (4) - "), d.join("Copy (1) - Copy (4) - "));
    }

    #[test]
    fn paste_duplicates_in_the_same_folder_and_copies_elsewhere() {
        let d = tmp("paste");
        write(&d.join("a/f.txt"), "one");
        write(&d.join("a/dir/g.txt"), "two");
        fs::create_dir_all(d.join("b")).unwrap();
        let mon = TransferMonitor::default();
        let srcs = v(&[&d.join("a/f.txt"), &d.join("a/dir")]);
        let go =
            |to: &Path| paste_items(&srcs, to, &always(Resolution::Skip), &ctx(), &mon).unwrap();
        assert_eq!(go(&d.join("a")).done, 2);
        assert_eq!(go(&d.join("a")).done, 2);
        assert_eq!(read(&d.join("a/Copy (1) - f.txt")), "one");
        assert_eq!(read(&d.join("a/Copy (2) - f.txt")), "one");
        assert_eq!(read(&d.join("a/Copy (2) - dir/g.txt")), "two");
        assert_eq!(go(&d.join("b")).done, 2);
        assert_eq!(read(&d.join("b/f.txt")), "one");
        assert!(d.join("a/f.txt").exists());
    }

    #[test]
    fn rename_overwrite_replaces_files_and_folders() {
        let d = tmp("renover");
        write(&d.join("a"), "A");
        write(&d.join("b"), "B");
        assert_eq!(rename_overwrite(&d.join("a"), "b").unwrap(), d.join("b"));
        assert_eq!(read(&d.join("b")), "A");
        assert!(!d.join("a").exists());
        write(&d.join("f"), "F");
        write(&d.join("dir/x"), "X");
        rename_overwrite(&d.join("f"), "dir").unwrap();
        assert_eq!(read(&d.join("dir")), "F");
        assert!(rename_overwrite(&d.join("dir"), "bad/name").is_err());
    }

    #[test]
    fn copy_onto_itself_asks_and_can_rename_or_skip() {
        let d = tmp("selfask");
        write(&d.join("f.txt"), "one");
        let mon = TransferMonitor::default();
        let srcs = v(&[&d.join("f.txt")]);
        let run = |r: Resolution| {
            transfer_items(&srcs, &d, None, &always(r), &ctx(), false, &mon).unwrap()
        };
        let s = run(Resolution::Skip);
        assert_eq!((s.done, s.skipped), (0, 1));
        let s = run(Resolution::Overwrite);
        assert_eq!((s.done, s.skipped), (0, 1));
        assert_eq!(read(&d.join("f.txt")), "one");
        let s = run(Resolution::Rename("g.txt".into()));
        assert_eq!(s.done, 1);
        assert_eq!(read(&d.join("g.txt")), "one");
        // The chosen name exists too: the resolver is asked about that target next.
        let asked = Mutex::new(Vec::new());
        let again = |c: &Conflict<'_>| {
            let mut a = asked.lock().unwrap();
            a.push(c.target.to_path_buf());
            if a.len() == 1 {
                Resolution::Rename("g.txt".into())
            } else {
                Resolution::Skip
            }
        };
        let s = transfer_items(&srcs, &d, None, &again, &ctx(), false, &mon).unwrap();
        assert_eq!(s.skipped, 1);
        assert_eq!(*asked.lock().unwrap(), [d.join("f.txt"), d.join("g.txt")]);
        assert!(matches!(
            transfer_items(
                &srcs,
                &d,
                None,
                &always(Resolution::Cancel),
                &ctx(),
                false,
                &mon
            ),
            Err(FileOpError::Cancelled)
        ));
    }

    #[test]
    fn free_name_patterns() {
        let d = tmp("free");
        write(&d.join("a.tar.gz"), "");
        assert_eq!(
            free_name(&d, OsStr::new("a.tar.gz")),
            d.join("a.tar (copy).gz")
        );
        write(&d.join("a.tar (copy).gz"), "");
        assert_eq!(
            free_name(&d, OsStr::new("a.tar.gz")),
            d.join("a.tar (copy 2).gz")
        );
        assert_eq!(
            free_name(&d, OsStr::new(".bashrc")),
            d.join(".bashrc (copy)")
        );
        let _ = fs::remove_dir_all(&d);
    }

    // ------------------------------------------------ keep owner / permissions --

    fn mode_of(p: &Path) -> u32 {
        fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    fn copy_with(src: &[PathBuf], dst: &Path, opts: TransferOptions) -> OpSummary {
        transfer_items_with(
            src,
            dst,
            None,
            &always(Resolution::Overwrite),
            &ctx(),
            false,
            &TransferMonitor::new(),
            &opts,
        )
        .unwrap()
    }

    #[test]
    fn keep_attrs_keeps_modes_including_special_bits() {
        let d = tmp("attr-keep");
        let (src, dst) = (d.join("src"), d.join("dst"));
        write(&src.join("run.sh"), "#!/bin/sh");
        write(&src.join("sub/f"), "x");
        fs::set_permissions(src.join("run.sh"), fs::Permissions::from_mode(0o4755)).unwrap();
        fs::set_permissions(src.join("sub"), fs::Permissions::from_mode(0o2750)).unwrap();
        fs::create_dir(&dst).unwrap();
        let s = copy_with(&v(&[&src]), &dst, TransferOptions::default());
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(mode_of(&dst.join("src/run.sh")), 0o4755);
        assert_eq!(mode_of(&dst.join("src/sub")), 0o2750, "setgid dir kept");
        assert_eq!(mode_of(&dst.join("src")), mode_of(&src));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn no_keep_attrs_applies_umask_and_drops_special_bits() {
        let d = tmp("attr-nokeep");
        let (src, dst) = (d.join("src"), d.join("dst"));
        write(&src.join("run.sh"), "#!/bin/sh");
        write(&src.join("sub/f"), "x");
        fs::set_permissions(src.join("run.sh"), fs::Permissions::from_mode(0o4777)).unwrap();
        fs::set_permissions(src.join("sub"), fs::Permissions::from_mode(0o2777)).unwrap();
        fs::create_dir(&dst).unwrap();
        let opts = TransferOptions {
            keep_attrs: false,
            target_owner: None,
        };
        let s = copy_with(&v(&[&src]), &dst, opts);
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        let um = process_umask();
        assert_eq!(mode_of(&dst.join("src/run.sh")), 0o777 & !um);
        assert_eq!(mode_of(&dst.join("src/sub")), 0o777 & !um);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn read_only_source_dir_and_0555_dir_are_copied_with_contents() {
        let d = tmp("attr-ro");
        let (src, dst) = (d.join("src"), d.join("dst"));
        write(&src.join("sub/f"), "x");
        fs::set_permissions(src.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::create_dir(&dst).unwrap();
        let s = copy_with(&v(&[&src]), &dst, TransferOptions::default());
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(read(&dst.join("src/sub/f")), "x");
        assert_eq!(mode_of(&dst.join("src/sub")), 0o555);
        // Unticked: the directory is made read-only too (0555 & !umask) after being filled.
        let dst2 = d.join("dst2");
        fs::create_dir(&dst2).unwrap();
        let opts = TransferOptions {
            keep_attrs: false,
            target_owner: None,
        };
        let s = copy_with(&v(&[&src]), &dst2, opts);
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(read(&dst2.join("src/sub/f")), "x");
        for p in [src.join("sub"), dst.join("src/sub"), dst2.join("src/sub")] {
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn merging_leaves_existing_directory_attributes_alone() {
        let d = tmp("attr-merge");
        let (src, dst) = (d.join("src"), d.join("dst"));
        write(&src.join("f"), "new");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o700)).unwrap();
        write(&dst.join("src/f"), "old");
        fs::set_permissions(dst.join("src"), fs::Permissions::from_mode(0o775)).unwrap();
        fs::set_permissions(src.join("f"), fs::Permissions::from_mode(0o700)).unwrap();
        let s = copy_with(&v(&[&src]), &dst, TransferOptions::default());
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(mode_of(&dst.join("src")), 0o775, "merged dir untouched");
        assert_eq!(read(&dst.join("src/f")), "new");
        assert_eq!(
            mode_of(&dst.join("src/f")),
            0o700,
            "replacing file gets options"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn symlinks_are_copied_as_links_with_either_option() {
        let d = tmp("attr-link");
        let (src, dst) = (d.join("src"), d.join("dst"));
        write(&src.join("t"), "x");
        symlink("t", src.join("l")).unwrap();
        symlink("missing", src.join("dangling")).unwrap();
        fs::create_dir(&dst).unwrap();
        for keep in [true, false] {
            let out = dst.join(format!("k{keep}"));
            fs::create_dir(&out).unwrap();
            let opts = TransferOptions {
                keep_attrs: keep,
                target_owner: None,
            };
            let s = copy_with(&v(&[&src]), &out, opts);
            assert!(s.failed.is_empty(), "{:?}", s.failed);
            assert_eq!(fs::read_link(out.join("src/l")).unwrap(), Path::new("t"));
            assert_eq!(
                fs::read_link(out.join("src/dangling")).unwrap(),
                Path::new("missing")
            );
        }
        let _ = fs::remove_dir_all(&d);
    }

    /// Owner assertions only make sense as root; as a normal user (the `./dev.sh` container runs as
    /// uid 1000) this checks the "silently skip chown" path instead: copying must not fail.
    #[test]
    fn owner_is_kept_only_as_root_and_never_fails_otherwise() {
        let d = tmp("attr-owner");
        let (src, dst) = (d.join("src"), d.join("dst"));
        write(&src.join("f"), "x");
        symlink("f", src.join("l")).unwrap();
        fs::create_dir(&dst).unwrap();
        let s = copy_with(&v(&[&src]), &dst, TransferOptions::default());
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        let me = fs::metadata(&d).unwrap();
        let got = fs::symlink_metadata(dst.join("src/f")).unwrap();
        assert_eq!((got.uid(), got.gid()), (me.uid(), me.gid()));
        let _ = fs::remove_dir_all(&d);
    }

    /// Run as root, once, by hand (ignored by default):
    /// `docker run --rm --user 0 -v "$PWD:/work" -w /work -e CARGO_HOME=/work/.cargo-home \
    ///    turtlegit-dev cargo test -p turtlegit-core root_chown -- --ignored`
    /// (a separate `--target-dir` avoids root-owned files in `target/`).
    #[test]
    #[ignore = "needs euid 0"]
    fn root_chown_keep_and_target_owner() {
        assert_eq!(effective_uid(), 0, "run this test as root");
        let d = tmp("attr-root");
        let (src, dst) = (d.join("src"), d.join("dst"));
        write(&src.join("sub/f"), "x");
        symlink("sub/f", src.join("l")).unwrap();
        for p in [&src, &src.join("sub"), &src.join("sub/f")] {
            std::os::unix::fs::chown(p, Some(1234), Some(2345)).unwrap();
        }
        std::os::unix::fs::lchown(src.join("l"), Some(1234), Some(2345)).unwrap();
        fs::set_permissions(src.join("sub/f"), fs::Permissions::from_mode(0o4755)).unwrap();
        fs::create_dir(&dst).unwrap();
        let ids = |p: &Path| {
            let m = fs::symlink_metadata(p).unwrap();
            (m.uid(), m.gid())
        };
        copy_with(&v(&[&src]), &dst, TransferOptions::default());
        for p in ["src", "src/sub", "src/sub/f", "src/l"] {
            assert_eq!(ids(&dst.join(p)), (1234, 2345), "{p}");
        }
        assert_eq!(
            mode_of(&dst.join("src/sub/f")),
            0o4755,
            "setuid survives chown"
        );

        let dst2 = d.join("dst2");
        fs::create_dir(&dst2).unwrap();
        let opts = TransferOptions {
            keep_attrs: false,
            target_owner: Some((1000, 1000)),
        };
        copy_with(&v(&[&src]), &dst2, opts);
        for p in ["src", "src/sub", "src/sub/f", "src/l"] {
            assert_eq!(ids(&dst2.join(p)), (1000, 1000), "{p}");
        }
        assert_eq!(mode_of(&dst2.join("src/sub/f")), 0o755 & !process_umask());
        let _ = fs::remove_dir_all(&d);
    }
}
