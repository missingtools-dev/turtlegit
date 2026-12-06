//! File operations between the local disk and SFTP servers (copy, move, delete, mkdir, rename).
//!
//! An [`Ep`] is one end: the local file system or a connected [`Client`]. The copy engine mirrors
//! `fileops`: symlinks are copied as links, folders merge, file data goes to a hidden
//! `.<name>.tg-part` file that is renamed into place (so a cancelled or failed copy leaves no
//! half-written target and an overwrite is atomic), conflicts go to the resolver, a failure on one
//! top-level item is recorded and the run continues, cancellation stops everything.

use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::client::{Client, SftpError, Transfer, CHUNK};
use crate::adminmode::suggest_free_name;
use crate::fileops::{FileOpError, OpSummary, Resolution};
use crate::opsupport::{
    local_probe, ConflictInfo, FileFacts, Probe, TransferMonitor, TransferStats,
};

const DEFAULT_DIR_MODE: u32 = 0o755;

/// One end of a transfer.
#[derive(Clone, Default)]
pub enum Ep {
    #[default]
    Local,
    Remote(Arc<Client>),
}

/// What the engine needs to know about an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub mtime: Option<u64>,
    pub mode: u32,
}

type R<T> = Result<T, FileOpError>;

fn other(path: &Path, e: impl std::fmt::Display) -> FileOpError {
    FileOpError::Other(format!("{}: {e}", path.display()))
}

fn sftp_err(path: &Path, e: SftpError) -> FileOpError {
    match e {
        SftpError::Cancelled => FileOpError::Cancelled,
        e => other(path, e),
    }
}

fn io_err(path: &Path, e: io::Error) -> FileOpError {
    FileOpError::Io {
        path: path.to_path_buf(),
        source: e,
    }
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn local_meta(m: &fs::Metadata) -> Meta {
    Meta {
        is_dir: m.is_dir(),
        is_symlink: m.file_type().is_symlink(),
        size: m.len(),
        mtime: m.modified().ok().map(secs),
        mode: m.mode() & 0o7777,
    }
}

fn remote_meta(a: &super::proto::Attrs) -> Meta {
    Meta {
        is_dir: a.is_dir(),
        is_symlink: a.is_symlink(),
        size: a.size.unwrap_or(0),
        mtime: a.mtime.map(u64::from),
        mode: a.mode_bits(),
    }
}

fn part_name(name: &OsStr) -> OsString {
    let mut s = OsString::from(".");
    s.push(name);
    s.push(".tg-part");
    s
}

impl Ep {
    pub fn is_remote(&self) -> bool {
        matches!(self, Ep::Remote(_))
    }

    pub fn same(&self, other: &Ep) -> bool {
        match (self, other) {
            (Ep::Local, Ep::Local) => true,
            (Ep::Remote(a), Ep::Remote(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// `None` when `path` does not exist (symlinks are not followed).
    pub fn lstat(&self, path: &Path) -> R<Option<Meta>> {
        match self {
            Ep::Local => match fs::symlink_metadata(path) {
                Ok(m) => Ok(Some(local_meta(&m))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(io_err(path, e)),
            },
            Ep::Remote(c) => match c.lstat(path) {
                Ok(a) => Ok(Some(remote_meta(&a))),
                Err(e) if e.is_not_found() => Ok(None),
                Err(e) => Err(sftp_err(path, e)),
            },
        }
    }

    /// What `path` is, following links (for checking a destination).
    pub fn probe(&self, path: &Path) -> Probe {
        match self {
            Ep::Local => local_probe(path),
            Ep::Remote(c) => match c.stat(path) {
                Ok(a) if a.is_dir() => Probe::Dir,
                Ok(_) => Probe::NotDir,
                Err(_) => Probe::Missing,
            },
        }
    }

    /// `a/b/c` below `dir`: existing intermediate folders are reused, the last must be new.
    /// Returns the topmost component (the path to reveal).
    pub fn mkdir_nested(&self, dir: &Path, text: &str) -> R<PathBuf> {
        let names = crate::opsupport::parse_nested_names(text)?;
        let mut cur = dir.to_path_buf();
        let mut first = None;
        for (n, name) in names.iter().enumerate() {
            cur.push(name);
            let last = n + 1 == names.len();
            match self.lstat(&cur)? {
                Some(m) if m.is_dir && !last => {}
                Some(_) => return Err(FileOpError::AlreadyExists(cur)),
                None => self.mkdir(&cur, DEFAULT_DIR_MODE)?,
            }
            first.get_or_insert_with(|| cur.clone());
        }
        first.ok_or_else(|| FileOpError::InvalidName(text.to_owned()))
    }

    pub fn list(&self, dir: &Path) -> R<Vec<(OsString, Meta)>> {
        match self {
            Ep::Local => {
                let mut out = Vec::new();
                for e in fs::read_dir(dir).map_err(|e| io_err(dir, e))? {
                    let e = e.map_err(|e| io_err(dir, e))?;
                    if let Ok(m) = fs::symlink_metadata(e.path()) {
                        out.push((e.file_name(), local_meta(&m)));
                    }
                }
                Ok(out)
            }
            Ep::Remote(c) => Ok(c
                .read_dir(dir)
                .map_err(|e| sftp_err(dir, e))?
                .into_iter()
                .filter(|e| e.name != "." && e.name != "..")
                .map(|e| (e.name, remote_meta(&e.attrs)))
                .collect()),
        }
    }

    pub fn mkdir(&self, path: &Path, mode: u32) -> R<()> {
        match self {
            Ep::Local => {
                fs::create_dir(path).map_err(|e| io_err(path, e))?;
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
                Ok(())
            }
            Ep::Remote(c) => c.mkdir(path, mode).map_err(|e| sftp_err(path, e)),
        }
    }

    /// Create an empty file; fails when it exists.
    pub fn create_file(&self, path: &Path) -> R<()> {
        match self {
            Ep::Local => fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(|_| ())
                .map_err(|e| io_err(path, e)),
            Ep::Remote(c) => {
                if self.lstat(path)?.is_some() {
                    return Err(FileOpError::AlreadyExists(path.to_path_buf()));
                }
                c.upload(
                    path,
                    0o644,
                    &mut io::empty(),
                    &mut Transfer {
                        cancel: &|| false,
                        progress: &mut |_| {},
                    },
                )
                .map(|_| ())
                .map_err(|e| sftp_err(path, e))
            }
        }
    }

    /// Rename within this end; an existing target is an error.
    pub fn rename(&self, from: &Path, to: &Path) -> R<()> {
        if self.lstat(to)?.is_some() {
            return Err(FileOpError::AlreadyExists(to.to_path_buf()));
        }
        match self {
            Ep::Local => fs::rename(from, to).map_err(|e| io_err(from, e)),
            Ep::Remote(c) => c.rename(from, to, false).map_err(|e| sftp_err(from, e)),
        }
    }

    fn remove_file(&self, path: &Path) -> R<()> {
        match self {
            Ep::Local => fs::remove_file(path).map_err(|e| io_err(path, e)),
            Ep::Remote(c) => c.remove(path).map_err(|e| sftp_err(path, e)),
        }
    }

    fn remove_dir(&self, path: &Path) -> R<()> {
        match self {
            Ep::Local => fs::remove_dir(path).map_err(|e| io_err(path, e)),
            Ep::Remote(c) => c.rmdir(path).map_err(|e| sftp_err(path, e)),
        }
    }

    /// Delete a file, link or whole folder tree permanently. `tick` is called after every
    /// removed entry (progress / cancel check: an `Err` stops the deletion).
    pub fn remove_tree(&self, path: &Path, tick: &mut dyn FnMut(&Path) -> R<()>) -> R<()> {
        match self.lstat(path)? {
            None => Ok(()),
            Some(m) if m.is_dir && !m.is_symlink => {
                for (name, _) in self.list(path)? {
                    self.remove_tree(&path.join(name), tick)?;
                }
                self.remove_dir(path)?;
                tick(path)
            }
            Some(_) => {
                self.remove_file(path)?;
                tick(path)
            }
        }
    }

    /// Number of files and bytes below `path` (the path itself counts when it is a file).
    pub fn count(&self, path: &Path) -> (u64, u64) {
        match self.lstat(path) {
            Ok(Some(m)) if m.is_dir && !m.is_symlink => {
                let mut t = (0, 0);
                for (name, _) in self.list(path).unwrap_or_default() {
                    let c = self.count(&path.join(name));
                    t = (t.0 + c.0, t.1 + c.1);
                }
                t
            }
            Ok(Some(m)) => (1, if m.is_symlink { 0 } else { m.size }),
            _ => (0, 0),
        }
    }

    /// `(files, folders, bytes)` below `path` (links count as files); stops early when cancelled.
    pub fn totals(&self, path: &Path, cancelled: &dyn Fn() -> bool) -> (u64, u64, u64) {
        let mut t = (0, 0, 0);
        self.totals_into(path, cancelled, &mut t);
        t
    }

    fn totals_into(&self, path: &Path, cancelled: &dyn Fn() -> bool, t: &mut (u64, u64, u64)) {
        if cancelled() {
            return;
        }
        match self.lstat(path) {
            Ok(Some(m)) if m.is_dir && !m.is_symlink => {
                for (name, c) in self.list(path).unwrap_or_default() {
                    if c.is_dir && !c.is_symlink {
                        t.1 += 1;
                        self.totals_into(&path.join(name), cancelled, t);
                    } else {
                        t.0 += 1;
                        t.2 += if c.is_symlink { 0 } else { c.size };
                    }
                }
            }
            Ok(Some(m)) => {
                t.0 += 1;
                t.2 += if m.is_symlink { 0 } else { m.size };
            }
            _ => {}
        }
    }

    fn facts(&self, path: &Path, m: &Meta) -> FileFacts {
        FileFacts {
            name: path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            path: path.to_path_buf(),
            is_dir: m.is_dir,
            size: m.size,
            modified: m.mtime.map(|s| UNIX_EPOCH + Duration::from_secs(s)),
        }
    }
}

// ------------------------------------------------------------------ transfer --

/// Sticky answer of a conflict ("apply to all").
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sticky {
    Overwrite,
    Skip,
    KeepBoth,
    OlderOnly,
}

struct Run<'a> {
    src: &'a Ep,
    dst: &'a Ep,
    keep_attrs: bool,
    resolver: &'a dyn Fn(&ConflictInfo) -> Resolution,
    cancelled: &'a dyn Fn() -> bool,
    monitor: &'a TransferMonitor,
    stats: RefCell<TransferStats>,
    sticky: Cell<Option<Sticky>>,
    /// Something below the current top-level item was skipped (so a move must keep the source).
    skipped_inside: Cell<bool>,
}

impl Run<'_> {
    fn check(&self) -> R<()> {
        if (self.cancelled)() {
            return Err(FileOpError::Cancelled);
        }
        if !self.monitor.pause.wait_while_paused(self.cancelled) {
            return Err(FileOpError::Cancelled);
        }
        Ok(())
    }

    fn publish(&self) {
        self.monitor.publish(self.stats.borrow().clone());
    }

    /// Decide what happens to an existing target. `Ok(None)` = skip.
    fn resolve(&self, from: &Path, sm: &Meta, to: &Path, tm: &Meta) -> R<Option<(PathBuf, bool)>> {
        let older = |s: &Meta, t: &Meta| s.mtime.unwrap_or(0) > t.mtime.unwrap_or(0);
        match self.sticky.get() {
            Some(Sticky::Overwrite) => return Ok(Some((to.to_path_buf(), true))),
            Some(Sticky::Skip) => return Ok(None),
            Some(Sticky::OlderOnly) => {
                return Ok(older(sm, tm).then(|| (to.to_path_buf(), true)));
            }
            Some(Sticky::KeepBoth) => return Ok(Some((self.free_name(to), false))),
            None => {}
        }
        let mut to = to.to_path_buf();
        let mut tm = *tm;
        loop {
            let info = ConflictInfo {
                source: self.src.facts(from, sm),
                target: self.dst.facts(&to, &tm),
            };
            let sticky = match (self.resolver)(&info) {
                Resolution::Overwrite => return Ok(Some((to, true))),
                Resolution::Skip => return Ok(None),
                Resolution::KeepBoth => return Ok(Some((self.free_name(&to), false))),
                Resolution::OverwriteAll => Sticky::Overwrite,
                Resolution::SkipAll => Sticky::Skip,
                Resolution::KeepBothAll => Sticky::KeepBoth,
                Resolution::OverwriteOlderAll => Sticky::OlderOnly,
                Resolution::Cancel => return Err(FileOpError::Cancelled),
                Resolution::Rename(name) => {
                    let dir = to.parent().unwrap_or(Path::new("/"));
                    let cand = dir.join(&name);
                    match self.dst.lstat(&cand)? {
                        None => return Ok(Some((cand, false))),
                        Some(m) => {
                            to = cand;
                            tm = m;
                            continue;
                        }
                    }
                }
            };
            self.sticky.set(Some(sticky));
            return Ok(match sticky {
                Sticky::Overwrite => Some((to, true)),
                Sticky::Skip => None,
                Sticky::KeepBoth => Some((self.free_name(&to), false)),
                Sticky::OlderOnly => older(sm, &tm).then_some((to, true)),
            });
        }
    }

    fn free_name(&self, to: &Path) -> PathBuf {
        let dir = to.parent().unwrap_or(Path::new("/"));
        let name = to.file_name().unwrap_or_default().to_string_lossy();
        let taken = |n: &str| self.dst.lstat(&dir.join(n)).ok().flatten().is_some();
        dir.join(suggest_free_name(&name, &taken))
    }

    fn item(&self, from: &Path, to: &Path) -> R<()> {
        self.check()?;
        let Some(sm) = self.src.lstat(from)? else {
            return Err(other(from, "no longer exists"));
        };
        let existing = self.dst.lstat(to)?;
        if sm.is_dir && !sm.is_symlink {
            match existing {
                Some(m) if m.is_dir && !m.is_symlink => {}
                Some(_) => return Err(FileOpError::AlreadyExists(to.to_path_buf())),
                None => self.dst.mkdir(
                    to,
                    if self.keep_attrs {
                        sm.mode
                    } else {
                        DEFAULT_DIR_MODE
                    },
                )?,
            }
            for (name, _) in self.src.list(from)? {
                self.item(&from.join(&name), &to.join(&name))?;
            }
            if self.keep_attrs {
                self.set_attrs(to, &sm);
            }
            return Ok(());
        }
        let (to, overwrite) = match existing {
            None => (to.to_path_buf(), false),
            Some(tm) if tm.is_dir && !tm.is_symlink => {
                return Err(FileOpError::AlreadyExists(to.to_path_buf()))
            }
            Some(tm) => match self.resolve(from, &sm, to, &tm)? {
                Some(r) => r,
                None => {
                    self.skipped_inside.set(true);
                    self.skip_stats(&sm);
                    return Ok(());
                }
            },
        };
        if sm.is_symlink {
            self.copy_link(from, &to, overwrite)
        } else {
            self.copy_file(from, &sm, &to, overwrite)
        }
    }

    fn skip_stats(&self, sm: &Meta) {
        let mut s = self.stats.borrow_mut();
        s.files_done += 1;
        s.bytes_done += sm.size;
        drop(s);
        self.publish();
    }

    fn copy_link(&self, from: &Path, to: &Path, overwrite: bool) -> R<()> {
        let target = match self.src {
            Ep::Local => fs::read_link(from).map_err(|e| io_err(from, e))?,
            Ep::Remote(c) => c.readlink(from).map_err(|e| sftp_err(from, e))?,
        };
        if overwrite {
            self.dst.remove_file(to)?;
        }
        match self.dst {
            Ep::Local => {
                std::os::unix::fs::symlink(&target, to).map_err(|e| io_err(to, e))?;
            }
            Ep::Remote(c) => c.symlink(&target, to).map_err(|e| sftp_err(to, e))?,
        }
        let mut s = self.stats.borrow_mut();
        s.files_done += 1;
        drop(s);
        self.publish();
        Ok(())
    }

    fn set_attrs(&self, to: &Path, sm: &Meta) {
        match self.dst {
            Ep::Local => {
                let _ = fs::set_permissions(to, fs::Permissions::from_mode(sm.mode));
                if let (Some(t), false) = (sm.mtime, sm.is_dir) {
                    if let Ok(f) = fs::File::open(to) {
                        let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(t));
                    }
                }
            }
            Ep::Remote(c) => {
                let _ = c.chmod(to, sm.mode);
                if let Some(t) = sm.mtime {
                    let _ = c.set_times(to, t as u32, t as u32);
                }
            }
        }
    }

    fn copy_file(&self, from: &Path, sm: &Meta, to: &Path, overwrite: bool) -> R<()> {
        let dir = to.parent().unwrap_or(Path::new("/"));
        let part = dir.join(part_name(to.file_name().unwrap_or_default()));
        {
            let mut s = self.stats.borrow_mut();
            s.from = from.to_path_buf();
            s.to = to.to_path_buf();
            s.file_done = 0;
            s.file_total = sm.size;
        }
        self.publish();
        let base = self.stats.borrow().bytes_done;
        let result = self.pump(from, &part, sm, base);
        if let Err(e) = result {
            let _ = self.dst.remove_file(&part);
            return Err(e);
        }
        let placed = match self.dst {
            Ep::Local => fs::rename(&part, to).map_err(|e| io_err(to, e)),
            Ep::Remote(c) => c.rename(&part, to, overwrite).map_err(|e| sftp_err(to, e)),
        };
        if let Err(e) = placed {
            let _ = self.dst.remove_file(&part);
            return Err(e);
        }
        // keep the time stamp (and the mode, unless asked not to: new files get the source mode
        // limited by the server's umask, as sftp does)
        match self.dst {
            Ep::Local => {
                let _ = fs::set_permissions(to, fs::Permissions::from_mode(sm.mode));
            }
            Ep::Remote(c) => {
                let _ = c.chmod(to, sm.mode);
            }
        }
        if let Some(t) = sm.mtime {
            match self.dst {
                Ep::Local => {
                    if let Ok(f) = fs::File::open(to) {
                        let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(t));
                    }
                }
                Ep::Remote(c) => {
                    let _ = c.set_times(to, t as u32, t as u32);
                }
            }
        }
        let mut s = self.stats.borrow_mut();
        s.files_done += 1;
        s.bytes_done = base + sm.size;
        s.file_done = sm.size;
        drop(s);
        self.publish();
        Ok(())
    }

    /// Move the data of one file into `part`.
    fn pump(&self, from: &Path, part: &Path, sm: &Meta, base: u64) -> R<()> {
        let progress = |b: u64| {
            {
                let mut s = self.stats.borrow_mut();
                s.file_done = b;
                s.bytes_done = base + b;
            }
            self.publish();
            // a paused transfer stops asking for more data here
            let _ = self.monitor.pause.wait_while_paused(self.cancelled);
        };
        let cancel = || (self.cancelled)();
        let mut progress = progress;
        let mut tr = Transfer {
            cancel: &cancel,
            progress: &mut progress,
        };
        let mode = sm.mode & 0o777;
        match (self.src, self.dst) {
            (Ep::Local, Ep::Remote(c)) => {
                let mut f = fs::File::open(from).map_err(|e| io_err(from, e))?;
                c.upload(part, mode.max(0o600), &mut f, &mut tr)
                    .map(|_| ())
                    .map_err(|e| sftp_err(part, e))
            }
            (Ep::Remote(c), Ep::Local) => {
                let mut f = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(part)
                    .or_else(|_| {
                        let _ = fs::remove_file(part);
                        fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(part)
                    })
                    .map_err(|e| io_err(part, e))?;
                c.download(from, 0, 0, &mut f, &mut tr)
                    .map_err(|e| sftp_err(from, e))?;
                f.flush().map_err(|e| io_err(part, e))
            }
            (Ep::Remote(a), Ep::Remote(b)) => {
                let (tx, rx) = sync_channel::<Vec<u8>>(16);
                std::thread::scope(|scope| {
                    let down = scope.spawn(move || {
                        let mut w = ChanWriter(tx);
                        a.download(
                            from,
                            0,
                            0,
                            &mut w,
                            &mut Transfer {
                                cancel: &|| false, // ends when the upload side drops the channel
                                progress: &mut |_| {},
                            },
                        )
                    });
                    let mut r = ChanReader::new(rx);
                    let up = b.upload(part, mode.max(0o600), &mut r, &mut tr);
                    drop(r); // unblocks the downloader if the upload failed
                    let down = down.join().unwrap_or(Err(SftpError::Disconnected(
                        "download thread failed".into(),
                    )));
                    match (up, down) {
                        (Err(SftpError::Cancelled), _) | (_, Err(SftpError::Cancelled)) => {
                            Err(FileOpError::Cancelled)
                        }
                        (Err(e), _) => Err(sftp_err(part, e)),
                        (_, Err(e)) => Err(sftp_err(from, e)),
                        _ => Ok(()),
                    }
                })
            }
            (Ep::Local, Ep::Local) => Err(other(from, "local to local is not handled here")),
        }
    }
}

struct ChanWriter(SyncSender<Vec<u8>>);

impl Write for ChanWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .send(buf.to_vec())
            .map(|_| buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "upload ended"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ChanReader {
    rx: Receiver<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
}

impl ChanReader {
    fn new(rx: Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            cur: Vec::new(),
            pos: 0,
        }
    }
}

impl Read for ChanReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.cur.len() {
            match self.rx.recv() {
                Ok(v) => {
                    self.cur = v;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = buf.len().min(self.cur.len() - self.pos).min(CHUNK);
        buf[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Copy or move `sources` (on `src`) into the folder `dest` (on `dst`). `new_name` renames a
/// single source. At least one end is remote.
#[allow(clippy::too_many_arguments)]
pub fn transfer(
    src: &Ep,
    dst: &Ep,
    sources: &[PathBuf],
    dest: &Path,
    new_name: Option<&OsStr>,
    is_move: bool,
    keep_attrs: bool,
    resolver: &dyn Fn(&ConflictInfo) -> Resolution,
    cancelled: &dyn Fn() -> bool,
    monitor: &TransferMonitor,
) -> R<OpSummary> {
    let run = Run {
        src,
        dst,
        keep_attrs,
        resolver,
        cancelled,
        monitor,
        stats: RefCell::new(TransferStats::default()),
        sticky: Cell::new(None),
        skipped_inside: Cell::new(false),
    };
    {
        let mut s = run.stats.borrow_mut();
        for p in sources {
            let (f, b) = src.count(p);
            s.files_total += f;
            s.bytes_total += b;
        }
    }
    run.publish();
    let mut summary = OpSummary::default();
    for from in sources {
        run.check()?;
        let name = match (new_name, sources.len()) {
            (Some(n), 1) => n.to_os_string(),
            _ => from.file_name().unwrap_or_default().to_os_string(),
        };
        let to = dest.join(&name);
        if src.same(dst) && (from == &to || to.starts_with(from)) {
            summary.failed.push((
                from.clone(),
                "cannot copy or move an item into itself".into(),
            ));
            continue;
        }
        run.skipped_inside.set(false);
        let outcome = run.item(from, &to).and_then(|()| {
            if is_move && !run.skipped_inside.get() {
                src.remove_tree(from, &mut |_| run.check())
            } else {
                Ok(())
            }
        });
        match outcome {
            Ok(()) if run.skipped_inside.get() => summary.skipped += 1,
            Ok(()) => summary.done += 1,
            Err(FileOpError::Cancelled) => return Err(FileOpError::Cancelled),
            Err(e) => summary.failed.push((from.clone(), e.to_string())),
        }
    }
    Ok(summary)
}
