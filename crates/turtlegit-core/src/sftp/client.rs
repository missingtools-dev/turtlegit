//! A blocking SFTP client over any pair of byte streams (the stdin/stdout of `ssh -s ... sftp`, or
//! a socket pair in tests).
//!
//! One reader thread hands every reply to the request that waits for it (by request id), so
//! several threads can use one client and a single transfer can keep many requests in flight
//! (SFTP is latency-bound otherwise: one 32 KiB read per round trip is a few hundred KiB/s on a
//! 100 ms link).

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use thiserror::Error;

use super::proto::*;

/// Bytes per read/write request.
pub const CHUNK: usize = 32 * 1024;
/// Requests in flight per transfer (2 MiB of data).
pub const WINDOW: usize = 64;

#[derive(Debug, Error)]
pub enum SftpError {
    /// The server answered with an error status.
    #[error("{message}")]
    Status {
        code: u32,
        message: String,
        what: &'static str,
    },
    #[error("SFTP protocol error: {0}")]
    Protocol(String),
    #[error("{0}")]
    Io(#[from] io::Error),
    /// The connection is gone (ssh ended, network down).
    #[error("Connection lost: {0}")]
    Disconnected(String),
    #[error("The server does not support {0}")]
    Unsupported(&'static str),
    #[error("Cancelled")]
    Cancelled,
}

impl SftpError {
    pub fn code(&self) -> Option<u32> {
        match self {
            SftpError::Status { code, .. } => Some(*code),
            _ => None,
        }
    }
    pub fn is_not_found(&self) -> bool {
        self.code() == Some(FX_NO_SUCH_FILE)
    }
    pub fn is_permission_denied(&self) -> bool {
        self.code() == Some(FX_PERMISSION_DENIED)
    }
    /// The session cannot go on: the connection broke.
    pub fn is_disconnected(&self) -> bool {
        matches!(self, SftpError::Disconnected(_))
    }
}

pub type Result<T> = std::result::Result<T, SftpError>;

/// One entry of a directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: OsString,
    /// The server's `ls -l` style line (owner and group names are in it).
    pub long: String,
    pub attrs: Attrs,
}

/// File system size of the volume a path is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeSpace {
    pub total: u64,
    pub available: u64,
}

/// An open remote file or folder.
#[derive(Debug, Clone)]
pub struct Handle(Vec<u8>);

/// What a transfer reports and honours.
pub struct Transfer<'a> {
    /// Checked between requests; `true` stops with [`SftpError::Cancelled`].
    pub cancel: &'a dyn Fn() -> bool,
    /// Called with the number of bytes moved so far in this transfer.
    pub progress: &'a mut dyn FnMut(u64),
}

struct Inner {
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    pending: Mutex<HashMap<u32, Sender<Packet>>>,
    next_id: AtomicU32,
    dead: Mutex<Option<String>>,
    extensions: Vec<(String, String)>,
}

impl Inner {
    fn mark_dead(&self, why: &str) {
        let mut d = self.dead.lock().unwrap_or_else(|e| e.into_inner());
        if d.is_none() {
            *d = Some(why.to_string());
        }
        drop(d);
        // waiters see their channel close
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn dead_reason(&self) -> Option<String> {
        self.dead.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Closes the connection (our end of the stream) when the last client handle goes away.
struct Guard(Arc<Inner>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.mark_dead("closed");
        if let Ok(mut w) = self.0.writer.lock() {
            *w = None;
        }
    }
}

#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
    _guard: Arc<Guard>,
}

/// A request that was sent; its reply arrives through [`Pending::wait`].
pub struct Pending {
    rx: Receiver<Packet>,
    inner: Arc<Inner>,
    what: &'static str,
}

impl Pending {
    pub fn wait(self) -> Result<Packet> {
        self.rx.recv().map_err(|_| {
            SftpError::Disconnected(
                self.inner
                    .dead_reason()
                    .unwrap_or_else(|| format!("no answer to {}", self.what)),
            )
        })
    }
}

/// The status of a reply as `Ok(())` or the error.
fn status_of(p: &Packet, what: &'static str) -> Result<u32> {
    if p.ty != FXP_STATUS {
        return Err(SftpError::Protocol(format!(
            "expected a status for {what}, got type {}",
            p.ty
        )));
    }
    let mut r = Reader::new(&p.body);
    let code = r.u32()?;
    let message = r.string().unwrap_or_default();
    if code == FX_OK || code == FX_EOF {
        return Ok(code);
    }
    let message = if message.is_empty() || message == "Failure" {
        format!("{what}: {}", default_status_text(code))
    } else {
        format!("{what}: {message}")
    };
    Err(SftpError::Status {
        code,
        message,
        what,
    })
}

fn default_status_text(code: u32) -> &'static str {
    match code {
        FX_NO_SUCH_FILE => "no such file or directory",
        FX_PERMISSION_DENIED => "permission denied",
        FX_FAILURE => "failed",
        FX_BAD_MESSAGE => "bad message",
        FX_NO_CONNECTION | FX_CONNECTION_LOST => "connection lost",
        FX_OP_UNSUPPORTED => "not supported by the server",
        _ => "error",
    }
}

fn expect_ok(p: Packet, what: &'static str) -> Result<()> {
    status_of(&p, what).map(|_| ())
}

impl Client {
    /// Start the protocol over `reader`/`writer` (version exchange, then the reader thread).
    pub fn connect(
        mut reader: Box<dyn Read + Send>,
        mut writer: Box<dyn Write + Send>,
    ) -> Result<Client> {
        let mut init = Writer::default();
        init.u32(3);
        writer.write_all(&frame(FXP_INIT, &init.0))?;
        writer.flush()?;
        let first = read_packet(&mut reader)?;
        if first.ty != FXP_VERSION {
            return Err(SftpError::Protocol(format!(
                "the server did not answer the SFTP handshake (type {})",
                first.ty
            )));
        }
        let mut r = Reader::new(&first.body);
        let version = r.u32()?;
        if version < 3 {
            return Err(SftpError::Protocol(format!(
                "the server speaks SFTP version {version}, version 3 is needed"
            )));
        }
        let mut extensions = Vec::new();
        while r.remaining() > 0 {
            let (Ok(name), Ok(data)) = (r.string(), r.string()) else {
                break;
            };
            extensions.push((name, data));
        }
        let inner = Arc::new(Inner {
            writer: Mutex::new(Some(writer)),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU32::new(1),
            dead: Mutex::new(None),
            extensions,
        });
        let for_thread = Arc::clone(&inner);
        std::thread::Builder::new()
            .name("sftp-reader".into())
            .spawn(move || loop {
                match read_packet(&mut reader) {
                    Ok(p) => {
                        if p.body.len() < 4 {
                            for_thread.mark_dead("malformed reply");
                            return;
                        }
                        let id = u32::from_be_bytes([p.body[0], p.body[1], p.body[2], p.body[3]]);
                        let tx = for_thread
                            .pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&id);
                        if let Some(tx) = tx {
                            let _ = tx.send(Packet {
                                ty: p.ty,
                                body: p.body[4..].to_vec(),
                            });
                        }
                    }
                    Err(e) => {
                        for_thread.mark_dead(&if e.kind() == io::ErrorKind::UnexpectedEof {
                            "the connection was closed".to_string()
                        } else {
                            e.to_string()
                        });
                        return;
                    }
                }
            })
            .map_err(SftpError::Io)?;
        Ok(Client {
            _guard: Arc::new(Guard(Arc::clone(&inner))),
            inner,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.inner.dead_reason().is_none()
    }

    /// Why the connection ended, once it did.
    pub fn dead_reason(&self) -> Option<String> {
        self.inner.dead_reason()
    }

    pub fn has_extension(&self, name: &str) -> bool {
        self.inner.extensions.iter().any(|(n, _)| n == name)
    }

    /// Send a request without waiting for the answer.
    pub fn send(
        &self,
        ty: u8,
        what: &'static str,
        build: impl FnOnce(&mut Writer),
    ) -> Result<Pending> {
        if let Some(why) = self.inner.dead_reason() {
            return Err(SftpError::Disconnected(why));
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        self.inner
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let mut w = Writer::default();
        w.u32(id);
        build(&mut w);
        let bytes = frame(ty, &w.0);
        let written = {
            let mut guard = self.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(out) => out.write_all(&bytes).and_then(|()| out.flush()),
                None => Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed")),
            }
        };
        if let Err(e) = written {
            self.inner.mark_dead(&e.to_string());
            return Err(SftpError::Disconnected(e.to_string()));
        }
        Ok(Pending {
            rx,
            inner: Arc::clone(&self.inner),
            what,
        })
    }

    fn call(&self, ty: u8, what: &'static str, build: impl FnOnce(&mut Writer)) -> Result<Packet> {
        self.send(ty, what, build)?.wait()
    }

    // ---- metadata -----------------------------------------------------------

    fn attrs_call(&self, ty: u8, what: &'static str, path: &Path) -> Result<Attrs> {
        let p = self.call(ty, what, |w| {
            w.path(path);
        })?;
        match p.ty {
            FXP_ATTRS => Ok(Reader::new(&p.body).attrs()?),
            _ => status_of(&p, what).and_then(|_| {
                Err(SftpError::Protocol(format!(
                    "no attributes in the answer to {what}"
                )))
            }),
        }
    }

    /// Attributes of `path`, following a final symlink.
    pub fn stat(&self, path: &Path) -> Result<Attrs> {
        self.attrs_call(FXP_STAT, "stat", path)
    }

    /// Attributes of `path` itself (a symlink is reported as a symlink).
    pub fn lstat(&self, path: &Path) -> Result<Attrs> {
        self.attrs_call(FXP_LSTAT, "stat", path)
    }

    pub fn setstat(&self, path: &Path, attrs: &Attrs) -> Result<()> {
        let p = self.call(FXP_SETSTAT, "change attributes", |w| {
            w.path(path).attrs(attrs);
        })?;
        expect_ok(p, "change attributes")
    }

    pub fn chmod(&self, path: &Path, mode: u32) -> Result<()> {
        self.setstat(
            path,
            &Attrs {
                perm: Some(mode & 0o7777),
                ..Default::default()
            },
        )
    }

    pub fn chown(&self, path: &Path, uid: u32, gid: u32) -> Result<()> {
        self.setstat(
            path,
            &Attrs {
                uid: Some(uid),
                gid: Some(gid),
                ..Default::default()
            },
        )
    }

    pub fn set_times(&self, path: &Path, atime: u32, mtime: u32) -> Result<()> {
        self.setstat(
            path,
            &Attrs {
                atime: Some(atime),
                mtime: Some(mtime),
                ..Default::default()
            },
        )
    }

    pub fn realpath(&self, path: &Path) -> Result<PathBuf> {
        let p = self.call(FXP_REALPATH, "resolve path", |w| {
            w.path(path);
        })?;
        match p.ty {
            FXP_NAME => {
                let mut r = Reader::new(&p.body);
                let n = r.u32()?;
                if n == 0 {
                    return Err(SftpError::Protocol("empty answer to realpath".into()));
                }
                Ok(PathBuf::from(r.os_string()?))
            }
            _ => status_of(&p, "resolve path")
                .and_then(|_| Err(SftpError::Protocol("unexpected answer to realpath".into()))),
        }
    }

    pub fn readlink(&self, path: &Path) -> Result<PathBuf> {
        let p = self.call(FXP_READLINK, "read link", |w| {
            w.path(path);
        })?;
        match p.ty {
            FXP_NAME => {
                let mut r = Reader::new(&p.body);
                if r.u32()? == 0 {
                    return Err(SftpError::Protocol("empty answer to readlink".into()));
                }
                Ok(PathBuf::from(r.os_string()?))
            }
            _ => status_of(&p, "read link")
                .and_then(|_| Err(SftpError::Protocol("unexpected answer to readlink".into()))),
        }
    }

    /// Total and available bytes of the volume holding `path` (OpenSSH's `statvfs` extension).
    pub fn volume_space(&self, path: &Path) -> Result<VolumeSpace> {
        const NAME: &str = "statvfs@openssh.com";
        if !self.has_extension(NAME) {
            return Err(SftpError::Unsupported("disk space queries"));
        }
        let p = self.call(FXP_EXTENDED, "disk space", |w| {
            w.str(NAME).path(path);
        })?;
        if p.ty != FXP_EXTENDED_REPLY {
            return status_of(&p, "disk space")
                .and_then(|_| Err(SftpError::Protocol("unexpected answer to statvfs".into())));
        }
        let mut r = Reader::new(&p.body);
        let (_bsize, frsize, blocks, _bfree, bavail) =
            (r.u64()?, r.u64()?, r.u64()?, r.u64()?, r.u64()?);
        Ok(VolumeSpace {
            total: blocks.saturating_mul(frsize),
            available: bavail.saturating_mul(frsize),
        })
    }

    // ---- directories --------------------------------------------------------

    /// All entries of `dir` (without `.` and `..`), in the server's order.
    pub fn read_dir(&self, dir: &Path) -> Result<Vec<DirEntry>> {
        let p = self.call(FXP_OPENDIR, "open folder", |w| {
            w.path(dir);
        })?;
        let handle = self.handle_of(p, "open folder")?;
        let mut out = Vec::new();
        let result = (|| -> Result<()> {
            loop {
                let p = self.call(FXP_READDIR, "read folder", |w| {
                    w.bytes(&handle.0);
                })?;
                match p.ty {
                    FXP_NAME => {
                        let mut r = Reader::new(&p.body);
                        let n = r.u32()?;
                        for _ in 0..n {
                            let name = r.os_string()?;
                            let long = r.string()?;
                            let attrs = r.attrs()?;
                            if name != "." && name != ".." {
                                out.push(DirEntry { name, long, attrs });
                            }
                        }
                    }
                    _ => {
                        if status_of(&p, "read folder")? == FX_EOF {
                            return Ok(());
                        }
                    }
                }
            }
        })();
        let _ = self.close(&handle);
        result.map(|()| out)
    }

    pub fn mkdir(&self, path: &Path, mode: u32) -> Result<()> {
        let p = self.call(FXP_MKDIR, "create folder", |w| {
            w.path(path).attrs(&Attrs {
                perm: Some(mode & 0o7777),
                ..Default::default()
            });
        })?;
        expect_ok(p, "create folder")
    }

    pub fn rmdir(&self, path: &Path) -> Result<()> {
        let p = self.call(FXP_RMDIR, "remove folder", |w| {
            w.path(path);
        })?;
        expect_ok(p, "remove folder")
    }

    pub fn remove(&self, path: &Path) -> Result<()> {
        let p = self.call(FXP_REMOVE, "delete", |w| {
            w.path(path);
        })?;
        expect_ok(p, "delete")
    }

    /// Rename `from` to `to`. With `overwrite` an existing target is replaced atomically when the
    /// server has `posix-rename@openssh.com`, else it is deleted first (not atomic).
    pub fn rename(&self, from: &Path, to: &Path, overwrite: bool) -> Result<()> {
        const POSIX: &str = "posix-rename@openssh.com";
        if overwrite && self.has_extension(POSIX) {
            let p = self.call(FXP_EXTENDED, "rename", |w| {
                w.str(POSIX).path(from).path(to);
            })?;
            return expect_ok(p, "rename");
        }
        if overwrite && self.lstat(to).is_ok() {
            self.remove(to)?;
        }
        let p = self.call(FXP_RENAME, "rename", |w| {
            w.path(from).path(to);
        })?;
        expect_ok(p, "rename")
    }

    /// Create the symlink `link` pointing at `target`. (OpenSSH's server takes the two names in
    /// this order, which is the reverse of what the draft says.)
    pub fn symlink(&self, target: &Path, link: &Path) -> Result<()> {
        let p = self.call(FXP_SYMLINK, "create link", |w| {
            w.path(target).path(link);
        })?;
        expect_ok(p, "create link")
    }

    // ---- files --------------------------------------------------------------

    fn handle_of(&self, p: Packet, what: &'static str) -> Result<Handle> {
        match p.ty {
            FXP_HANDLE => Ok(Handle(Reader::new(&p.body).bytes()?.to_vec())),
            _ => status_of(&p, what).and_then(|_| {
                Err(SftpError::Protocol(format!(
                    "no handle in the answer to {what}"
                )))
            }),
        }
    }

    pub fn open(&self, path: &Path, flags: u32, attrs: &Attrs) -> Result<Handle> {
        let p = self.call(FXP_OPEN, "open file", |w| {
            w.path(path).u32(flags).attrs(attrs);
        })?;
        self.handle_of(p, "open file")
    }

    pub fn close(&self, h: &Handle) -> Result<()> {
        let p = self.call(FXP_CLOSE, "close", |w| {
            w.bytes(&h.0);
        })?;
        expect_ok(p, "close")
    }

    fn send_read(&self, h: &Handle, offset: u64, len: u32) -> Result<Pending> {
        self.send(FXP_READ, "read file", |w| {
            w.bytes(&h.0).u64(offset).u32(len);
        })
    }

    /// Read `limit` bytes (0 = to the end) of `path` from `offset` into `sink`, with a window of
    /// requests in flight. Returns the bytes written to `sink`.
    pub fn download(
        &self,
        path: &Path,
        offset: u64,
        limit: u64,
        sink: &mut dyn Write,
        t: &mut Transfer<'_>,
    ) -> Result<u64> {
        let h = self.open(path, OPEN_READ, &Attrs::default())?;
        let result = self.download_open(&h, offset, limit, sink, t);
        let _ = self.close(&h);
        result
    }

    fn download_open(
        &self,
        h: &Handle,
        offset: u64,
        limit: u64,
        sink: &mut dyn Write,
        t: &mut Transfer<'_>,
    ) -> Result<u64> {
        let end = if limit == 0 {
            u64::MAX
        } else {
            offset.saturating_add(limit)
        };
        let mut next = offset;
        let mut done = 0u64;
        let mut queue: VecDeque<(u64, u32, Pending)> = VecDeque::new();
        loop {
            while queue.len() < WINDOW && next < end {
                let len = (end - next).min(CHUNK as u64) as u32;
                queue.push_back((next, len, self.send_read(h, next, len)?));
                next += u64::from(len);
            }
            let Some((off, len, pending)) = queue.pop_front() else {
                return Ok(done);
            };
            if (t.cancel)() {
                return Err(SftpError::Cancelled);
            }
            let p = pending.wait()?;
            match p.ty {
                FXP_DATA => {
                    let data = Reader::new(&p.body).bytes()?.to_vec();
                    if data.is_empty() {
                        return Ok(done); // nothing more
                    }
                    if data.len() > len as usize {
                        return Err(SftpError::Protocol("a read returned too much data".into()));
                    }
                    sink.write_all(&data)?;
                    done += data.len() as u64;
                    (t.progress)(done);
                    if data.len() < len as usize {
                        // short read: ask again for the rest, ahead of the later requests
                        let got = data.len() as u32;
                        let again = self.send_read(h, off + u64::from(got), len - got)?;
                        queue.push_front((off + u64::from(got), len - got, again));
                    }
                }
                _ => {
                    if status_of(&p, "read file")? == FX_EOF {
                        return Ok(done);
                    }
                }
            }
        }
    }

    /// Create (or truncate) `path` and fill it from `source`, with a window of writes in flight.
    /// `mode` is the permission the new file gets. Returns the bytes written.
    pub fn upload(
        &self,
        path: &Path,
        mode: u32,
        source: &mut dyn Read,
        t: &mut Transfer<'_>,
    ) -> Result<u64> {
        let h = self.open(
            path,
            OPEN_WRITE | OPEN_CREAT | OPEN_TRUNC,
            &Attrs {
                perm: Some(mode & 0o7777),
                ..Default::default()
            },
        )?;
        let result = self.upload_open(&h, source, t);
        let closed = self.close(&h);
        let n = result?;
        closed?;
        Ok(n)
    }

    fn upload_open(&self, h: &Handle, source: &mut dyn Read, t: &mut Transfer<'_>) -> Result<u64> {
        let mut off = 0u64;
        let mut acked = 0u64;
        let mut inflight: VecDeque<(u64, Pending)> = VecDeque::new();
        let mut buf = vec![0u8; CHUNK];
        let wait_one = |inflight: &mut VecDeque<(u64, Pending)>,
                        acked: &mut u64,
                        t: &mut Transfer<'_>|
         -> Result<()> {
            if let Some((len, p)) = inflight.pop_front() {
                expect_ok(p.wait()?, "write file")?;
                *acked += len;
                (t.progress)(*acked);
            }
            Ok(())
        };
        loop {
            if (t.cancel)() {
                return Err(SftpError::Cancelled);
            }
            let mut n = 0;
            while n < CHUNK {
                let k = source.read(&mut buf[n..])?;
                if k == 0 {
                    break;
                }
                n += k;
            }
            if n == 0 {
                break;
            }
            let pending = self.send(FXP_WRITE, "write file", |w| {
                w.bytes(&h.0).u64(off).bytes(&buf[..n]);
            })?;
            inflight.push_back((n as u64, pending));
            off += n as u64;
            while inflight.len() >= WINDOW {
                wait_one(&mut inflight, &mut acked, t)?;
            }
            if n < CHUNK {
                break;
            }
        }
        while !inflight.is_empty() {
            wait_one(&mut inflight, &mut acked, t)?;
        }
        Ok(off)
    }
}
