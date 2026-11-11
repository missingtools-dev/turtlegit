//! The filesystem operations the helper performs. Pure functions over validated paths; the server
//! (`server.rs`) wires them to requests. No operation spawns a process.
//!
//! Symlinks: delete, chown and chmod never follow a final symlink (chmod refuses it, chown is
//! `lchown`, delete removes the link itself); recursive walks use `openat(O_NOFOLLOW)` so a
//! directory swapped for a symlink during the walk cannot redirect them.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rustix::fs::{AtFlags, Dir, FileType, Gid, Mode, OFlags, RenameFlags, Uid, CWD};

use crate::fsmodel::EntryKind;
use crate::opsupport::TransferStats;

use super::pathcheck;
use super::proto::{Account, AdminEntry, ErrorCode, RemoteError, Summary, WriteOptions};

/// Size of one file chunk streamed to the client.
pub const CHUNK: usize = 256 * 1024;
/// Upper bound of one `write_file` (it is meant for files opened in an editor).
pub const MAX_WRITE: u64 = 512 * 1024 * 1024;
const MAX_DEPTH: usize = 2048;
/// Flush a batch of directory entries after this many bytes of names.
const LIST_BATCH_BYTES: usize = 256 * 1024;

type Res<T> = Result<T, RemoteError>;

/// Cancellation flag of one request.
#[derive(Clone, Copy)]
pub struct Ctl<'a> {
    pub cancel: &'a AtomicBool,
}

impl Ctl<'_> {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    pub fn check(&self) -> Res<()> {
        if self.is_cancelled() {
            Err(RemoteError::new(ErrorCode::Cancelled, "cancelled"))
        } else {
            Ok(())
        }
    }
}

fn refused(msg: impl Into<String>) -> RemoteError {
    RemoteError::new(ErrorCode::Refused, msg)
}

/// I/O error with the path in the message.
fn io_at(p: &Path, e: io::Error) -> RemoteError {
    let mut r = RemoteError::from(e);
    r.message = format!("{}: {}", p.display(), r.message);
    r
}

fn rx(e: rustix::io::Errno) -> io::Error {
    io::Error::from_raw_os_error(e.raw_os_error())
}

fn uid_of(u: u32) -> Res<Uid> {
    if u == u32::MAX {
        return Err(RemoteError::new(ErrorCode::BadRequest, "invalid user id"));
    }
    Ok(Uid::from_raw_unchecked(u))
}

fn gid_of(g: u32) -> Res<Gid> {
    if g == u32::MAX {
        return Err(RemoteError::new(ErrorCode::BadRequest, "invalid group id"));
    }
    Ok(Gid::from_raw_unchecked(g))
}

// --------------------------------------------------------------- entries ---

/// Facts about `path` (a final symlink is reported as such, not followed).
pub fn admin_entry(path: &Path) -> io::Result<AdminEntry> {
    let lmd = fs::symlink_metadata(path)?;
    let name = path
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_else(|| OsString::from("/"));
    Ok(entry_from_md(path, name, &lmd))
}

fn entry_from_md(path: &Path, name: OsString, lmd: &fs::Metadata) -> AdminEntry {
    let ft = lmd.file_type();
    let (kind, mut size, link_target_is_dir, link_broken, symlink_target) = if ft.is_symlink() {
        let target = fs::read_link(path).ok();
        match fs::metadata(path) {
            Ok(t) => (EntryKind::Symlink, t.len(), t.is_dir(), false, target),
            Err(_) => (EntryKind::Symlink, 0, false, true, target),
        }
    } else if ft.is_dir() {
        (EntryKind::Dir, 0, false, false, None)
    } else if ft.is_file() {
        (EntryKind::File, lmd.len(), false, false, None)
    } else {
        (EntryKind::Other, 0, false, false, None)
    };
    if link_target_is_dir {
        size = 0;
    }
    AdminEntry {
        name,
        kind,
        size,
        modified: lmd.modified().ok(),
        mode: lmd.permissions().mode() & 0o7777,
        uid: lmd.uid(),
        gid: lmd.gid(),
        symlink_target,
        link_target_is_dir,
        link_broken,
    }
}

pub fn stat(path: &Path) -> Res<AdminEntry> {
    pathcheck::check(path, false)?;
    admin_entry(path).map_err(|e| io_at(path, e))
}

/// List `path`; `sink` receives batches. Returns the number of entries.
pub fn list_dir(
    path: &Path,
    ctl: Ctl<'_>,
    sink: &mut dyn FnMut(Vec<AdminEntry>) -> Res<()>,
) -> Res<u64> {
    pathcheck::check(path, true)?;
    let rd = fs::read_dir(path).map_err(|e| io_at(path, e))?;
    let mut batch = Vec::new();
    let mut bytes = 0usize;
    let mut count = 0u64;
    for ent in rd {
        ctl.check()?;
        let Ok(ent) = ent else { continue };
        let p = ent.path();
        // An entry that vanished between readdir and stat is simply not listed.
        let Ok(lmd) = fs::symlink_metadata(&p) else {
            continue;
        };
        let e = entry_from_md(&p, ent.file_name(), &lmd);
        bytes += e.name.len() + 80 + e.symlink_target.as_ref().map_or(0, |t| t.as_os_str().len());
        batch.push(e);
        count += 1;
        if bytes >= LIST_BATCH_BYTES {
            sink(std::mem::take(&mut batch))?;
            bytes = 0;
        }
    }
    if !batch.is_empty() {
        sink(batch)?;
    }
    Ok(count)
}

// -------------------------------------------------------- create / rename ---

fn chown_new(p: &Path, owner: Option<(u32, u32)>) -> Res<()> {
    if let Some((u, g)) = owner {
        rustix::fs::chownat(
            CWD,
            p,
            Some(uid_of(u)?),
            Some(gid_of(g)?),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|e| io_at(p, rx(e)))?;
    }
    Ok(())
}

pub fn make_dir(parent: &Path, name: &OsStr, owner: Option<(u32, u32)>) -> Res<PathBuf> {
    pathcheck::validate_name(name)?;
    pathcheck::check(parent, true)?;
    let p = parent.join(name);
    pathcheck::check(&p, false)?;
    fs::create_dir(&p).map_err(|e| io_at(&p, e))?;
    if let Err(e) = chown_new(&p, owner) {
        let _ = fs::remove_dir(&p);
        return Err(e);
    }
    Ok(p)
}

pub fn make_file(parent: &Path, name: &OsStr, owner: Option<(u32, u32)>) -> Res<PathBuf> {
    pathcheck::validate_name(name)?;
    pathcheck::check(parent, true)?;
    let p = parent.join(name);
    pathcheck::check(&p, false)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .mode(0o644)
        .open(&p)
        .map_err(|e| io_at(&p, e))?;
    if let Err(e) = chown_new(&p, owner) {
        let _ = fs::remove_file(&p);
        return Err(e);
    }
    Ok(p)
}

/// Rename inside the directory. Without `overwrite` an existing target is an error (atomically:
/// `RENAME_NOREPLACE`).
pub fn rename(path: &Path, new_name: &OsStr, overwrite: bool) -> Res<PathBuf> {
    pathcheck::validate_name(new_name)?;
    pathcheck::check(path, false)?;
    let (parent, _) =
        pathcheck::split(path).ok_or_else(|| refused("cannot rename the root directory"))?;
    let new = parent.join(new_name);
    pathcheck::check(&new, false)?;
    if new == path {
        return Ok(new);
    }
    let r = if overwrite {
        fs::rename(path, &new)
    } else {
        rustix::fs::renameat_with(CWD, path, CWD, &new, RenameFlags::NOREPLACE).map_err(rx)
    };
    r.map_err(|e| io_at(&new, e))?;
    Ok(new)
}

// ----------------------------------------------------------------- delete ---

/// Mount points of this machine (`/proc/self/mountinfo`), empty when unreadable.
fn mount_points() -> HashSet<PathBuf> {
    let Ok(text) = fs::read(Path::new("/proc/self/mountinfo")) else {
        return HashSet::new();
    };
    text.split(|&b| b == b'\n')
        .filter_map(|line| line.split(|&b| b == b' ').nth(4))
        .map(|f| PathBuf::from(OsString::from_vec(unescape_mountinfo(f))))
        .collect()
}

/// `\040` style escapes of mountinfo fields.
fn unescape_mountinfo(f: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(f.len());
    let mut i = 0;
    while i < f.len() {
        if f[i] == b'\\'
            && i + 4 <= f.len()
            && f[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b))
        {
            let v = u32::from(f[i + 1] - b'0') * 64
                + u32::from(f[i + 2] - b'0') * 8
                + u32::from(f[i + 3] - b'0');
            out.push(v as u8);
            i += 4;
        } else {
            out.push(f[i]);
            i += 1;
        }
    }
    out
}

struct Prescan {
    files: u64,
}

/// Walk below `root` without following symlinks: count entries, find mount points and the
/// helper's own binary. Nothing is changed.
fn prescan(
    root: &Path,
    cross: bool,
    mounts: &HashSet<PathBuf>,
    root_dev: u64,
    ctl: Ctl<'_>,
    depth: usize,
    out: &mut Prescan,
) -> Res<()> {
    ctl.check()?;
    if depth > MAX_DEPTH {
        return Err(refused("directory tree is too deep"));
    }
    let md = fs::symlink_metadata(root).map_err(|e| io_at(root, e))?;
    if !md.is_dir() {
        if pathcheck::is_self_binary(&md) {
            return Err(refused(format!(
                "{} is the helper's own binary",
                root.display()
            )));
        }
        out.files += 1;
        return Ok(());
    }
    if !cross && (md.dev() != root_dev || mounts.contains(root)) {
        return Err(refused(format!(
            "{} is or contains a mount point (cross-mount delete was not requested)",
            root.display()
        )));
    }
    out.files += 1;
    for e in fs::read_dir(root).map_err(|e| io_at(root, e))? {
        let e = e.map_err(|e| io_at(root, e))?;
        prescan(&e.path(), cross, mounts, root_dev, ctl, depth + 1, out)?;
    }
    Ok(())
}

struct Remover<'a> {
    ctl: Ctl<'a>,
    cross: bool,
    root_dev: u64,
    done: u64,
    total: u64,
    progress: &'a mut dyn FnMut(TransferStats),
    current: PathBuf,
}

impl Remover<'_> {
    fn tick(&mut self, p: &Path) {
        self.done += 1;
        (self.progress)(TransferStats {
            from: p.to_path_buf(),
            files_done: self.done,
            files_total: self.total,
            ..TransferStats::default()
        });
    }

    /// Remove directory `name` inside `parent` with everything below it.
    fn remove_dir_at(&mut self, parent: &OwnedFd, name: &OsStr, depth: usize) -> Res<()> {
        self.ctl.check()?;
        if depth > MAX_DEPTH {
            return Err(refused("directory tree is too deep"));
        }
        let fd = rustix::fs::openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| io_at(&self.current.join(name), rx(e)))?;
        let st = rustix::fs::fstat(&fd).map_err(|e| io_at(&self.current, rx(e)))?;
        if !self.cross && st.st_dev != self.root_dev {
            return Err(refused(format!(
                "{} is a mount point (cross-mount delete was not requested)",
                self.current.join(name).display()
            )));
        }
        let dir = Dir::read_from(&fd).map_err(|e| io_at(&self.current, rx(e)))?;
        // Collect first: removing while iterating a directory stream is allowed on Linux but the
        // listing of a large directory should not depend on it.
        let mut names: Vec<OsString> = Vec::new();
        for ent in dir {
            let ent = ent.map_err(|e| io_at(&self.current, rx(e)))?;
            let n = ent.file_name().to_bytes();
            if n == b"." || n == b".." {
                continue;
            }
            names.push(OsString::from_vec(n.to_vec()));
        }
        self.current.push(name);
        let mut result = Ok(());
        for child in names {
            if let Err(e) = self.ctl.check() {
                result = Err(e);
                break;
            }
            result = self.remove_child(&fd, &child, depth + 1);
            if result.is_err() {
                break;
            }
        }
        let here = self.current.clone();
        self.current.pop();
        result?;
        rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(|e| io_at(&here, rx(e)))?;
        self.tick(&here);
        Ok(())
    }

    fn remove_child(&mut self, dir: &OwnedFd, name: &OsStr, depth: usize) -> Res<()> {
        let st = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| io_at(&self.current.join(name), rx(e)))?;
        let full = self.current.join(name);
        if FileType::from_raw_mode(st.st_mode) == FileType::Directory {
            self.remove_dir_at(dir, name, depth)
        } else {
            rustix::fs::unlinkat(dir, name, AtFlags::empty()).map_err(|e| io_at(&full, rx(e)))?;
            self.tick(&full);
            Ok(())
        }
    }
}

/// Permanently delete `paths`. Failures are collected per path; cancellation aborts.
pub fn delete(
    paths: &[PathBuf],
    cross_mounts: bool,
    ctl: Ctl<'_>,
    progress: &mut dyn FnMut(TransferStats),
) -> Res<Summary> {
    let mounts = if cross_mounts {
        HashSet::new()
    } else {
        mount_points()
    };
    let mut summary = Summary::default();
    for p in paths {
        ctl.check()?;
        match delete_one(p, cross_mounts, &mounts, ctl, progress) {
            Ok(()) => summary.done += 1,
            Err(e) if e.code == ErrorCode::Cancelled => return Err(e),
            Err(e) => summary.failed.push((p.clone(), e.message)),
        }
    }
    Ok(summary)
}

fn delete_one(
    p: &Path,
    cross: bool,
    mounts: &HashSet<PathBuf>,
    ctl: Ctl<'_>,
    progress: &mut dyn FnMut(TransferStats),
) -> Res<()> {
    pathcheck::check(p, false)?;
    let (parent, name) = pathcheck::split(p).ok_or_else(|| refused("refusing to delete /"))?;
    let md = fs::symlink_metadata(p).map_err(|e| io_at(p, e))?;
    let parent_fd = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| io_at(parent, rx(e)))?;
    if md.is_dir() && !cross {
        let pmd = fs::symlink_metadata(parent).map_err(|e| io_at(parent, e))?;
        if pmd.dev() != md.dev() || mounts.contains(p) {
            return Err(refused(format!(
                "{} is a mount point (cross-mount delete was not requested)",
                p.display()
            )));
        }
    }
    if !md.is_dir() {
        if pathcheck::is_self_binary(&md) {
            return Err(refused("the helper's own binary"));
        }
        rustix::fs::unlinkat(&parent_fd, name, AtFlags::empty()).map_err(|e| io_at(p, rx(e)))?;
        progress(TransferStats {
            from: p.to_path_buf(),
            files_done: 1,
            files_total: 1,
            ..TransferStats::default()
        });
        return Ok(());
    }
    let mut pre = Prescan { files: 0 };
    prescan(p, cross, mounts, md.dev(), ctl, 0, &mut pre)?;
    let mut rm = Remover {
        ctl,
        cross,
        root_dev: md.dev(),
        done: 0,
        total: pre.files,
        progress,
        current: parent.to_path_buf(),
    };
    rm.remove_dir_at(&parent_fd, name, 0)
}

// ------------------------------------------------------- chmod and chown ---

/// Walk below a directory for chmod/chown: `visit` is called for every entry, parents first.
/// Symlinks are visited but not followed; other filesystems are skipped unless `cross`.
fn walk_tree(
    root: &Path,
    recursive: bool,
    cross: bool,
    mounts: &HashSet<PathBuf>,
    ctl: Ctl<'_>,
    summary: &mut Summary,
    visit: &mut dyn FnMut(&Path, &fs::Metadata) -> Res<()>,
) -> Res<()> {
    #[allow(clippy::too_many_arguments)]
    fn rec(
        p: &Path,
        root_dev: u64,
        depth: usize,
        cross: bool,
        mounts: &HashSet<PathBuf>,
        ctl: Ctl<'_>,
        summary: &mut Summary,
        visit: &mut dyn FnMut(&Path, &fs::Metadata) -> Res<()>,
    ) -> Res<()> {
        ctl.check()?;
        let md = match fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) => {
                summary.failed.push((p.to_path_buf(), e.to_string()));
                return Ok(());
            }
        };
        if md.is_dir() && !cross && (md.dev() != root_dev || mounts.contains(p)) && depth > 0 {
            summary.skipped += 1;
            return Ok(());
        }
        match visit(p, &md) {
            Ok(()) => summary.done += 1,
            Err(e) if e.code == ErrorCode::Cancelled => return Err(e),
            Err(e) => summary.failed.push((p.to_path_buf(), e.message)),
        }
        if md.is_dir() && depth < MAX_DEPTH {
            match fs::read_dir(p) {
                Ok(rd) => {
                    for e in rd.flatten() {
                        rec(
                            &e.path(),
                            root_dev,
                            depth + 1,
                            cross,
                            mounts,
                            ctl,
                            summary,
                            visit,
                        )?;
                    }
                }
                Err(e) => summary.failed.push((p.to_path_buf(), e.to_string())),
            }
        }
        Ok(())
    }
    let md = fs::symlink_metadata(root).map_err(|e| io_at(root, e))?;
    if !recursive || !md.is_dir() {
        visit(root, &md)?;
        summary.done += 1;
        return Ok(());
    }
    rec(root, md.dev(), 0, cross, mounts, ctl, summary, visit)
}

fn chmod_one(p: &Path, mode: u32) -> Res<()> {
    pathcheck::check(p, false)?;
    // O_NOFOLLOW: a symlink is refused (chmod on a link would change its target).
    let fd = rustix::fs::open(
        p,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        if e == rustix::io::Errno::LOOP {
            refused(format!("{} is a symbolic link; not followed", p.display()))
        } else {
            io_at(p, rx(e))
        }
    })?;
    rustix::fs::fchmod(&fd, Mode::from_raw_mode(mode & 0o7777)).map_err(|e| io_at(p, rx(e)))
}

pub fn chmod(path: &Path, mode: u32, recursive: bool, cross: bool, ctl: Ctl<'_>) -> Res<Summary> {
    pathcheck::check(path, false)?;
    if mode > 0o7777 {
        return Err(RemoteError::new(ErrorCode::BadRequest, "invalid mode"));
    }
    if recursive && path == Path::new("/") {
        return Err(refused("refusing a recursive change of /"));
    }
    let mounts = mount_points();
    let mut summary = Summary::default();
    // Symlinks inside a recursive walk are skipped (not an error).
    let mut visit = |p: &Path, md: &fs::Metadata| -> Res<()> {
        if md.file_type().is_symlink() && p != path {
            return Ok(());
        }
        chmod_one(p, mode)
    };
    walk_tree(
        path,
        recursive,
        cross,
        &mounts,
        ctl,
        &mut summary,
        &mut visit,
    )?;
    Ok(summary)
}

fn chown_one(p: &Path, uid: Option<u32>, gid: Option<u32>) -> Res<()> {
    pathcheck::check(p, false)?;
    let u = uid.map(uid_of).transpose()?;
    let g = gid.map(gid_of).transpose()?;
    rustix::fs::chownat(CWD, p, u, g, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| io_at(p, rx(e)))
}

/// `lchown` of `path` (and below it when `recursive`).
pub fn chown(
    path: &Path,
    uid: Option<u32>,
    gid: Option<u32>,
    recursive: bool,
    cross: bool,
    ctl: Ctl<'_>,
) -> Res<Summary> {
    pathcheck::check(path, false)?;
    if uid.is_none() && gid.is_none() {
        return Err(RemoteError::new(
            ErrorCode::BadRequest,
            "neither owner nor group given",
        ));
    }
    if recursive && path == Path::new("/") {
        return Err(refused("refusing a recursive change of /"));
    }
    let mounts = mount_points();
    let mut summary = Summary::default();
    let mut visit = |p: &Path, _md: &fs::Metadata| chown_one(p, uid, gid);
    walk_tree(
        path,
        recursive,
        cross,
        &mounts,
        ctl,
        &mut summary,
        &mut visit,
    )?;
    Ok(summary)
}

// ------------------------------------------------------------- file data ---

/// Stream a regular file (symlinks are followed) through `sink` in chunks.
pub fn read_file(
    path: &Path,
    offset: u64,
    max_len: u64,
    ctl: Ctl<'_>,
    sink: &mut dyn FnMut(&[u8]) -> Res<()>,
) -> Res<(AdminEntry, u64)> {
    pathcheck::check(path, true)?;
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| io_at(path, rx(e)))?;
    let mut f = fs::File::from(fd);
    let md = f.metadata().map_err(|e| io_at(path, e))?;
    if !md.is_file() {
        return Err(refused(format!("{} is not a regular file", path.display())));
    }
    if pathcheck::is_self_binary(&md) {
        return Err(refused("the helper's own binary"));
    }
    let name = path
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_default();
    let mut meta = entry_from_md(path, name, &md);
    meta.kind = EntryKind::File;
    meta.symlink_target = None;
    if offset > 0 {
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| io_at(path, e))?;
    }
    let mut remaining = if max_len == 0 { u64::MAX } else { max_len };
    let mut sent = 0u64;
    let mut buf = vec![0u8; CHUNK];
    while remaining > 0 {
        ctl.check()?;
        let want = remaining.min(CHUNK as u64) as usize;
        let n = match f.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_at(path, e)),
        };
        sink(&buf[..n])?;
        sent += n as u64;
        remaining -= n as u64;
    }
    Ok((meta, sent))
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Replace `path` atomically with the bytes `source` yields (`Ok(None)` ends the stream).
/// Mode and owner of an existing file are kept unless `opts` says otherwise.
pub fn write_file(
    path: &Path,
    opts: &WriteOptions,
    ctl: Ctl<'_>,
    source: &mut dyn FnMut() -> Res<Option<Vec<u8>>>,
) -> Res<AdminEntry> {
    pathcheck::check(path, true)?;
    // Writing through a symlink edits its target (like every editor does).
    let target: PathBuf = match fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() => {
            let t = fs::canonicalize(path).map_err(|e| io_at(path, e))?;
            pathcheck::check(&t, false)?;
            t
        }
        _ => path.to_path_buf(),
    };
    let existing = fs::symlink_metadata(&target).ok();
    if let Some(md) = &existing {
        if !md.is_file() {
            return Err(refused(format!(
                "{} is not a regular file",
                target.display()
            )));
        }
        if opts.create_new {
            return Err(RemoteError::new(
                ErrorCode::Exists,
                format!("{} already exists", target.display()),
            ));
        }
        if let Some(exp) = opts.expect_mtime {
            if md.modified().ok() != Some(exp) {
                return Err(RemoteError::new(
                    ErrorCode::Changed,
                    format!("{} was changed meanwhile", target.display()),
                ));
            }
        }
    }
    let dir = target
        .parent()
        .ok_or_else(|| refused("cannot write to the root directory"))?;
    let tmp = dir.join(format!(
        ".tg-admin-{}-{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Res<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| io_at(&tmp, e))?;
        let mut total = 0u64;
        while let Some(chunk) = source()? {
            ctl.check()?;
            total += chunk.len() as u64;
            if total > MAX_WRITE {
                return Err(RemoteError::new(ErrorCode::TooLarge, "file is too large"));
            }
            f.write_all(&chunk).map_err(|e| io_at(&tmp, e))?;
        }
        ctl.check()?;
        f.sync_all().map_err(|e| io_at(&tmp, e))?;
        let mode = opts
            .mode
            .or_else(|| existing.as_ref().map(|m| m.mode() & 0o7777))
            .unwrap_or(0o644);
        let owner = opts
            .owner
            .or_else(|| existing.as_ref().map(|m| (m.uid(), m.gid())));
        if let Some((u, g)) = owner {
            rustix::fs::fchown(&f, Some(uid_of(u)?), Some(gid_of(g)?))
                .map_err(|e| io_at(&tmp, rx(e)))?;
        }
        // After chown: it would clear setuid bits.
        rustix::fs::fchmod(&f, Mode::from_raw_mode(mode & 0o7777))
            .map_err(|e| io_at(&tmp, rx(e)))?;
        fs::rename(&tmp, &target).map_err(|e| io_at(&target, e))
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    admin_entry(&target).map_err(|e| io_at(&target, e))
}

// ------------------------------------------------------------- misc ops ---

/// `(bytes, files, dirs)` of the tree below `path`, counted like Dolphin.
pub fn dir_size(path: &Path, ctl: Ctl<'_>) -> Res<(u64, u64, u64)> {
    pathcheck::check(path, true)?;
    let md = fs::symlink_metadata(path).map_err(|e| io_at(path, e))?;
    if !md.is_dir() {
        return Err(RemoteError::new(
            ErrorCode::NotADirectory,
            "not a directory",
        ));
    }
    let t = crate::props::dir_size(path, &|| ctl.is_cancelled(), &mut |_| {});
    ctl.check()?;
    Ok((t.bytes, t.files, t.dirs))
}

pub fn disk_space(path: &Path) -> Res<(u64, u64)> {
    pathcheck::check(path, true)?;
    let s = crate::diskspace::disk_space(path).map_err(|e| io_at(path, e))?;
    Ok((s.free, s.total))
}

fn parse_ids(text: &str, id_field: usize) -> Vec<Account> {
    let mut v: Vec<Account> = text
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some(Account {
                name: f.first()?.to_string(),
                id: f.get(id_field)?.parse().ok()?,
            })
        })
        .collect();
    v.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.name.cmp(&b.name)));
    v
}

/// Users from `/etc/passwd`, groups from `/etc/group` (sorted by id).
pub fn accounts() -> (Vec<Account>, Vec<Account>) {
    let users = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let groups = fs::read_to_string("/etc/group").unwrap_or_default();
    (parse_ids(&users, 2), parse_ids(&groups, 2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tg-ops-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn ctl(flag: &AtomicBool) -> Ctl<'_> {
        Ctl { cancel: flag }
    }

    #[test]
    fn mountinfo_unescape() {
        assert_eq!(unescape_mountinfo(b"/a\\040b"), b"/a b");
        assert_eq!(unescape_mountinfo(b"/plain"), b"/plain");
        assert_eq!(unescape_mountinfo(b"/x\\04"), b"/x\\04");
    }

    #[test]
    fn list_and_stat() {
        let d = tmpdir("list");
        fs::write(d.join("f"), b"abc").unwrap();
        fs::create_dir(d.join("sub")).unwrap();
        symlink("f", d.join("ln")).unwrap();
        symlink("nowhere", d.join("bad")).unwrap();
        let flag = AtomicBool::new(false);
        let mut got = Vec::new();
        let n = list_dir(&d, ctl(&flag), &mut |b| {
            got.extend(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(n, 4);
        got.sort_by(|a, b| a.name.cmp(&b.name));
        let by = |n: &str| got.iter().find(|e| e.name == n).unwrap();
        assert_eq!(by("f").size, 3);
        assert_eq!(by("sub").kind, EntryKind::Dir);
        assert_eq!(by("ln").kind, EntryKind::Symlink);
        assert!(!by("ln").link_broken);
        assert!(by("bad").link_broken);
        assert_eq!(by("f").uid, rustix::process::getuid().as_raw());
        let e = stat(&d.join("ln")).unwrap();
        assert_eq!(e.symlink_target.as_deref(), Some(Path::new("f")));
        assert_eq!(
            stat(&d.join("missing")).unwrap_err().code,
            ErrorCode::NotFound
        );
        assert_eq!(
            list_dir(&d.join("f"), ctl(&flag), &mut |_| Ok(()))
                .unwrap_err()
                .code,
            ErrorCode::NotADirectory
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn mkdir_mkfile_rename() {
        let d = tmpdir("create");
        let p = make_dir(&d, "a".as_ref(), None).unwrap();
        assert!(p.is_dir());
        assert_eq!(
            make_dir(&d, "a".as_ref(), None).unwrap_err().code,
            ErrorCode::Exists
        );
        assert_eq!(
            make_dir(&d, "x/y".as_ref(), None).unwrap_err().code,
            ErrorCode::InvalidPath
        );
        make_file(&d, "f".as_ref(), None).unwrap();
        assert_eq!(
            make_file(&d, "f".as_ref(), None).unwrap_err().code,
            ErrorCode::Exists
        );
        let n = rename(&d.join("f"), "g".as_ref(), false).unwrap();
        assert_eq!(n, d.join("g"));
        make_file(&d, "h".as_ref(), None).unwrap();
        assert_eq!(
            rename(&d.join("g"), "h".as_ref(), false).unwrap_err().code,
            ErrorCode::Exists
        );
        rename(&d.join("g"), "h".as_ref(), true).unwrap();
        assert!(!d.join("g").exists() && d.join("h").exists());
        assert_eq!(
            rename(&d.join("h"), "../h".as_ref(), false)
                .unwrap_err()
                .code,
            ErrorCode::InvalidPath
        );
        assert_eq!(
            rename(Path::new("/"), "x".as_ref(), false)
                .unwrap_err()
                .code,
            ErrorCode::Refused
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn delete_tree_symlinks_and_refusals() {
        let d = tmpdir("delete");
        let outside = tmpdir("delete-outside");
        fs::write(outside.join("keep"), b"x").unwrap();
        fs::create_dir_all(d.join("t/deep/er")).unwrap();
        fs::write(d.join("t/deep/er/f"), b"1").unwrap();
        fs::write(d.join("t/f2"), b"2").unwrap();
        // A symlink to a directory elsewhere: the link goes, the target stays.
        symlink(&outside, d.join("t/link")).unwrap();
        let flag = AtomicBool::new(false);
        let mut ticks = 0;
        let s = delete(&[d.join("t")], false, ctl(&flag), &mut |_| ticks += 1).unwrap();
        assert!(s.is_clean(), "{s:?}");
        assert_eq!(s.done, 1);
        assert!(ticks >= 5);
        assert!(!d.join("t").exists());
        assert!(outside.join("keep").exists());
        // A symlink given directly: removes the link only.
        symlink(&outside, d.join("l2")).unwrap();
        let s = delete(&[d.join("l2")], false, ctl(&flag), &mut |_| {}).unwrap();
        assert!(s.is_clean() && outside.join("keep").exists());
        // Root and missing paths are per-item failures, not panics.
        let s = delete(
            &[PathBuf::from("/"), d.join("nope")],
            false,
            ctl(&flag),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(s.failed.len(), 2);
        assert!(s.failed[0].1.contains("root") || s.failed[0].1.contains('/'));
        // Own binary.
        let exe = fs::read_link("/proc/self/exe").unwrap();
        let s = delete(std::slice::from_ref(&exe), false, ctl(&flag), &mut |_| {}).unwrap();
        assert_eq!(s.failed.len(), 1);
        assert!(exe.exists());
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn delete_refuses_mount_point_inside() {
        // /proc is a mount point on every Linux system the tests run on.
        let flag = AtomicBool::new(false);
        let mounts = mount_points();
        assert!(mounts.contains(Path::new("/proc")));
        let r = delete_one(Path::new("/proc"), false, &mounts, ctl(&flag), &mut |_| {});
        assert_eq!(r.unwrap_err().code, ErrorCode::Refused);
        // The same must hold with an empty mount list: device numbers differ.
        let r = delete_one(
            Path::new("/proc"),
            false,
            &HashSet::new(),
            ctl(&flag),
            &mut |_| {},
        );
        assert_eq!(r.unwrap_err().code, ErrorCode::Refused);
    }

    #[test]
    fn delete_can_be_cancelled() {
        let d = tmpdir("cancel");
        fs::create_dir_all(d.join("t")).unwrap();
        for i in 0..20 {
            fs::write(d.join(format!("t/{i}")), b"x").unwrap();
        }
        let flag = AtomicBool::new(false);
        let r = delete(&[d.join("t")], false, ctl(&flag), &mut |_| {
            flag.store(true, Ordering::Relaxed)
        });
        assert_eq!(r.unwrap_err().code, ErrorCode::Cancelled);
        assert!(d.join("t").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn chmod_rules() {
        let d = tmpdir("chmod");
        fs::create_dir(d.join("t")).unwrap();
        fs::write(d.join("t/f"), b"x").unwrap();
        symlink("/etc/hostname", d.join("t/l")).unwrap();
        let flag = AtomicBool::new(false);
        let s = chmod(&d.join("t/f"), 0o600, false, false, ctl(&flag)).unwrap();
        assert_eq!(s.done, 1);
        assert_eq!(fs::metadata(d.join("t/f")).unwrap().mode() & 0o777, 0o600);
        // A symlink target is refused, not followed.
        let e = chmod(&d.join("t/l"), 0o777, false, false, ctl(&flag)).unwrap_err();
        assert_eq!(e.code, ErrorCode::Refused);
        // Recursive: links inside are skipped, files and dirs are changed.
        let s = chmod(&d.join("t"), 0o750, true, false, ctl(&flag)).unwrap();
        assert!(s.is_clean(), "{s:?}");
        assert_eq!(fs::metadata(d.join("t/f")).unwrap().mode() & 0o777, 0o750);
        assert_eq!(fs::metadata(d.join("t")).unwrap().mode() & 0o777, 0o750);
        assert_eq!(
            chmod(Path::new("/"), 0o755, true, false, ctl(&flag))
                .unwrap_err()
                .code,
            ErrorCode::Refused
        );
        assert_eq!(
            chmod(&d.join("t/f"), 0o17777, false, false, ctl(&flag))
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn chown_validation_and_self_chown() {
        let d = tmpdir("chown");
        fs::write(d.join("f"), b"x").unwrap();
        symlink("f", d.join("l")).unwrap();
        let flag = AtomicBool::new(false);
        let me = rustix::process::getuid().as_raw();
        let mygid = rustix::process::getgid().as_raw();
        // Changing to the current owner always works, even unprivileged; links are not followed.
        let s = chown(
            &d.join("l"),
            Some(me),
            Some(mygid),
            false,
            false,
            ctl(&flag),
        )
        .unwrap();
        assert_eq!(s.done, 1);
        let s = chown(&d, Some(me), None, true, false, ctl(&flag)).unwrap();
        assert!(s.is_clean(), "{s:?}");
        assert_eq!(s.done, 3);
        assert_eq!(
            chown(&d, None, None, false, false, ctl(&flag))
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            chown(&d, Some(u32::MAX), None, false, false, ctl(&flag))
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            chown(Path::new("/"), Some(0), None, true, false, ctl(&flag))
                .unwrap_err()
                .code,
            ErrorCode::Refused
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn read_and_write_file() {
        let d = tmpdir("rw");
        let f = d.join("f.txt");
        fs::write(&f, b"hello world").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
        let flag = AtomicBool::new(false);
        let mut data = Vec::new();
        let (meta, sent) = read_file(&f, 6, 0, ctl(&flag), &mut |b| {
            data.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(data, b"world");
        assert_eq!(sent, 5);
        assert_eq!(meta.size, 11);
        assert_eq!(meta.mode, 0o640);
        let mut part = Vec::new();
        read_file(&f, 0, 4, ctl(&flag), &mut |b| {
            part.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(part, b"hell");
        // Directories and missing files are refused.
        assert_eq!(
            read_file(&d, 0, 0, ctl(&flag), &mut |_| Ok(()))
                .unwrap_err()
                .code,
            ErrorCode::Refused
        );
        assert_eq!(
            read_file(&d.join("x"), 0, 0, ctl(&flag), &mut |_| Ok(()))
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );

        // Write back: keeps mode, stale mtime is detected.
        let mut chunks = vec![b"new ".to_vec(), b"content".to_vec()].into_iter();
        let opts = WriteOptions {
            expect_mtime: meta.modified,
            ..WriteOptions::default()
        };
        let w = write_file(&f, &opts, ctl(&flag), &mut || Ok(chunks.next())).unwrap();
        assert_eq!(fs::read(&f).unwrap(), b"new content");
        assert_eq!(w.mode, 0o640);
        assert_eq!(w.size, 11);
        let stale = WriteOptions {
            expect_mtime: Some(std::time::UNIX_EPOCH),
            ..WriteOptions::default()
        };
        let e = write_file(&f, &stale, ctl(&flag), &mut || Ok(None)).unwrap_err();
        assert_eq!(e.code, ErrorCode::Changed);
        assert_eq!(fs::read(&f).unwrap(), b"new content");
        // create_new on an existing file; explicit mode on a new one; no temp files left over.
        let e = write_file(
            &f,
            &WriteOptions {
                create_new: true,
                ..WriteOptions::default()
            },
            ctl(&flag),
            &mut || Ok(None),
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::Exists);
        let n = d.join("new");
        let mut once = Some(b"x".to_vec());
        let w = write_file(
            &n,
            &WriteOptions {
                mode: Some(0o600),
                ..WriteOptions::default()
            },
            ctl(&flag),
            &mut || Ok(once.take()),
        )
        .unwrap();
        assert_eq!(w.mode, 0o600);
        // A failing source removes the temp file and leaves the target alone.
        let e = write_file(&f, &WriteOptions::default(), ctl(&flag), &mut || {
            Err(RemoteError::new(ErrorCode::Cancelled, "x"))
        })
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::Cancelled);
        assert_eq!(fs::read(&f).unwrap(), b"new content");
        let names: Vec<_> = fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        // Through a symlink the target is edited.
        symlink(&f, d.join("lnk")).unwrap();
        let mut once = Some(b"via link".to_vec());
        write_file(
            &d.join("lnk"),
            &WriteOptions::default(),
            ctl(&flag),
            &mut || Ok(once.take()),
        )
        .unwrap();
        assert_eq!(fs::read(&f).unwrap(), b"via link");
        assert!(fs::symlink_metadata(d.join("lnk"))
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn accounts_and_disk_space() {
        let (users, groups) = accounts();
        assert!(users.iter().any(|u| u.id == 0 && u.name == "root"));
        assert!(groups.iter().any(|g| g.id == 0));
        let (free, total) = disk_space(Path::new("/")).unwrap();
        assert!(total > 0 && free <= total);
        let p = parse_ids("a:x:5:6\n#c\nbad\nb:x:notnum\n", 2);
        assert_eq!(
            p,
            vec![Account {
                id: 5,
                name: "a".into()
            }]
        );
    }
}
