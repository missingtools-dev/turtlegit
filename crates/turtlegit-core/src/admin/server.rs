//! The privileged helper: reads requests from `input`, executes the fixed set of operations of
//! [`Request`] and writes responses to `output`. Started as `turtlegit --admin-helper` (through
//! `pkexec` in production, directly in tests).
//!
//! It trusts only its input stream (and even that is validated: frame sizes, paths, ids). It never
//! starts a process and never interprets a string as a command.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::fileops::{self, Conflict, FileOpError, Resolution};
use crate::opsupport::{ConflictInfo, TransferMonitor, TransferOptions, TransferStats};
use crate::tasks::TaskContext;

use super::ops::{self, Ctl};
use super::pathcheck;
use super::proto::{
    self, kind, ByeReason, Control, ErrorCode, Hello, HelperInfo, RemoteError, Reply, Request,
    Summary, PROTOCOL_VERSION,
};
use super::wire::{read_frame, write_frame, Frame};

/// Idle timeout when the client does not ask for one.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(300);
const MAX_IDLE_SECS: u32 = 24 * 3600;
/// The client must say hello within this time.
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
/// Concurrent requests (each runs on its own thread).
pub const MAX_JOBS: usize = 16;
const JOB_STACK: usize = 8 * 1024 * 1024;
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
const PATH_FOR_HELPER: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// The user on whose behalf the helper works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub uid: u32,
    pub gid: u32,
    pub name: String,
    pub home: PathBuf,
}

impl Identity {
    /// `PKEXEC_UID` when set (started by pkexec), otherwise the real uid (a helper started
    /// directly as root is its own invoker: root).
    pub fn detect() -> Self {
        let real = rustix::process::getuid().as_raw();
        let uid = std::env::var("PKEXEC_UID")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&u| u != u32::MAX)
            .unwrap_or(real);
        Self::lookup(uid)
    }

    /// Name, group and home of `uid` from `/etc/passwd`.
    pub fn lookup(uid: u32) -> Self {
        let text = fs::read_to_string("/etc/passwd").unwrap_or_default();
        for line in text.lines() {
            let f: Vec<&str> = line.split(':').collect();
            if f.len() >= 6 && f[2].parse::<u32>() == Ok(uid) {
                return Self {
                    uid,
                    gid: f[3].parse().unwrap_or(uid),
                    name: f[0].to_string(),
                    home: PathBuf::from(f[5]),
                };
            }
        }
        Self {
            uid,
            gid: if uid == rustix::process::getuid().as_raw() {
                rustix::process::getgid().as_raw()
            } else {
                uid
            },
            name: uid.to_string(),
            home: PathBuf::from("/"),
        }
    }
}

/// Settings of one server run.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub identity: Identity,
    /// Used when the hello asks for no specific idle timeout.
    pub default_idle: Duration,
}

impl ServerConfig {
    pub fn detect() -> Self {
        Self {
            identity: Identity::detect(),
            default_idle: DEFAULT_IDLE,
        }
    }
}

/// Entry point of `turtlegit --admin-helper`: sanitise the process, then serve until the client
/// closes the pipe, quits, or the idle timeout expires.
pub fn run<R, W>(input: R, output: W) -> io::Result<()>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    // The invoking user is read before the environment is wiped.
    let cfg = ServerConfig::detect();
    sanitize_process();
    run_with(input, output, &cfg).map(|_| ())
}

/// Wipe the inherited environment (pkexec already sets a minimal one), fix `PATH`, `chdir /`,
/// umask 022.
fn sanitize_process() {
    for (k, _) in std::env::vars_os() {
        std::env::remove_var(k);
    }
    std::env::set_var("PATH", PATH_FOR_HELPER);
    let _ = std::env::set_current_dir("/");
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
}

// ------------------------------------------------------------ shared state ---

struct Job {
    cancel: Arc<AtomicBool>,
    answers: Sender<Resolution>,
    data: Option<Sender<Option<Vec<u8>>>>,
    monitor: Arc<TransferMonitor>,
}

struct Shared {
    out: Mutex<Box<dyn Write + Send>>,
    broken: AtomicBool,
    jobs: Mutex<HashMap<u64, Arc<Job>>>,
    last_activity: Mutex<Instant>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn send(&self, kind: u8, id: u64, body: &[u8]) -> Result<(), RemoteError> {
        let r = write_frame(&mut **lock(&self.out), kind, id, body);
        if r.is_err() {
            self.broken.store(true, Ordering::SeqCst);
            self.cancel_all();
            return Err(RemoteError::new(ErrorCode::Cancelled, "client is gone"));
        }
        Ok(())
    }

    fn cancel_all(&self) {
        for j in lock(&self.jobs).values() {
            j.cancel.store(true, Ordering::SeqCst);
            j.monitor.pause.wake();
        }
    }

    fn touch(&self) {
        *lock(&self.last_activity) = Instant::now();
    }
}

enum Event {
    Frame(Frame),
    Eof,
    Bad,
}

// -------------------------------------------------------------- main loop ---

/// Serve one client. Returns why the helper ended.
pub fn run_with<R, W>(input: R, output: W, cfg: &ServerConfig) -> io::Result<ByeReason>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let shared = Arc::new(Shared {
        out: Mutex::new(Box::new(output)),
        broken: AtomicBool::new(false),
        jobs: Mutex::new(HashMap::new()),
        last_activity: Mutex::new(Instant::now()),
    });
    let (tx, rx) = mpsc::channel::<Event>();
    thread::Builder::new()
        .name("admin-reader".into())
        .spawn(move || {
            let mut input = input;
            loop {
                match read_frame(&mut input) {
                    Ok(Some(f)) => {
                        if tx.send(Event::Frame(f)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        let _ = tx.send(Event::Eof);
                        return;
                    }
                    Err(_) => {
                        let _ = tx.send(Event::Bad);
                        return;
                    }
                }
            }
        })?;

    // ---- handshake
    let hello = match rx.recv_timeout(HELLO_TIMEOUT) {
        Ok(Event::Frame(f)) if f.kind == kind::HELLO => match Hello::decode(&f.body) {
            Ok(h) => h,
            Err(_) => return Ok(ByeReason::ProtocolError),
        },
        Ok(Event::Eof) => return Ok(ByeReason::Closed),
        _ => return Ok(ByeReason::ProtocolError),
    };
    let idle = if hello.idle_secs == 0 {
        cfg.default_idle
    } else {
        Duration::from_secs(u64::from(hello.idle_secs.min(MAX_IDLE_SECS)))
    };
    let info = HelperInfo {
        version: PROTOCOL_VERSION,
        pid: std::process::id(),
        euid: rustix::process::geteuid().as_raw(),
        invoker_uid: cfg.identity.uid,
        invoker_gid: cfg.identity.gid,
        invoker_name: cfg.identity.name.clone(),
        invoker_home: cfg.identity.home.clone(),
        idle_secs: idle.as_secs().min(u64::from(u32::MAX)) as u32,
    };
    let _ = shared.send(kind::HELLO_ACK, 0, &info.encode());
    if hello.version != PROTOCOL_VERSION {
        let _ = shared.send(kind::BYE, 0, &[ByeReason::VersionMismatch as u8]);
        return Ok(ByeReason::VersionMismatch);
    }
    shared.touch();

    // ---- requests
    let reason = loop {
        if shared.broken.load(Ordering::SeqCst) {
            break ByeReason::Closed;
        }
        let since = lock(&shared.last_activity).elapsed();
        let wait = idle
            .saturating_sub(since)
            .clamp(Duration::from_millis(5), Duration::from_millis(250));
        match rx.recv_timeout(wait) {
            Ok(Event::Frame(f)) => {
                shared.touch();
                if let Some(end) = handle_frame(&shared, cfg, f) {
                    break end;
                }
            }
            Ok(Event::Eof) | Err(RecvTimeoutError::Disconnected) => break ByeReason::Closed,
            Ok(Event::Bad) => break ByeReason::ProtocolError,
            Err(RecvTimeoutError::Timeout) => {
                if lock(&shared.jobs).is_empty() && lock(&shared.last_activity).elapsed() >= idle {
                    break ByeReason::Idle;
                }
            }
        }
    };
    if reason != ByeReason::Closed {
        let _ = shared.send(kind::BYE, 0, &[reason as u8]);
    }
    shared.cancel_all();
    // Let running jobs notice the cancellation and release their files.
    let deadline = Instant::now() + Duration::from_secs(3);
    while !lock(&shared.jobs).is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    Ok(reason)
}

/// `Some(reason)` ends the loop.
fn handle_frame(shared: &Arc<Shared>, cfg: &ServerConfig, f: Frame) -> Option<ByeReason> {
    match f.kind {
        kind::QUIT => return Some(ByeReason::Quit),
        kind::REQUEST => start_job(shared, cfg, f),
        kind::CONTROL => {
            let job = lock(&shared.jobs).get(&f.id).cloned();
            if let (Some(job), Some(c)) = (job, f.body.first().and_then(|b| Control::from_u8(*b))) {
                match c {
                    Control::Cancel => {
                        job.cancel.store(true, Ordering::SeqCst);
                        job.monitor.pause.wake();
                    }
                    Control::Pause => job.monitor.pause.pause(),
                    Control::Resume => job.monitor.pause.resume(),
                }
            }
        }
        kind::ANSWER => {
            let job = lock(&shared.jobs).get(&f.id).cloned();
            match (job, proto::decode_resolution(&f.body)) {
                (Some(job), Ok(r)) => {
                    let _ = job.answers.send(r);
                }
                (_, Err(_)) => return Some(ByeReason::ProtocolError),
                _ => {}
            }
        }
        kind::DATA | kind::DATA_END => {
            let job = lock(&shared.jobs).get(&f.id).cloned();
            if let Some(tx) = job.and_then(|j| j.data.clone()) {
                let _ = tx.send(if f.kind == kind::DATA {
                    Some(f.body)
                } else {
                    None
                });
            }
        }
        // A repeated hello or an unknown kind from the client: not acceptable.
        _ => return Some(ByeReason::ProtocolError),
    }
    None
}

fn respond(shared: &Shared, id: u64, r: &Result<Reply, RemoteError>) {
    let _ = shared.send(kind::RESPONSE, id, &proto::encode_response(r));
}

fn start_job(shared: &Arc<Shared>, cfg: &ServerConfig, f: Frame) {
    let id = f.id;
    let req = match Request::decode(&f.body) {
        Ok(r) => r,
        Err(e) => {
            respond(
                shared,
                id,
                &Err(RemoteError::new(ErrorCode::BadRequest, e.to_string())),
            );
            return;
        }
    };
    let (ans_tx, ans_rx) = mpsc::channel();
    let (data_tx, data_rx) = mpsc::channel();
    let is_write = matches!(req, Request::WriteFile { .. });
    let job = Arc::new(Job {
        cancel: Arc::new(AtomicBool::new(false)),
        answers: ans_tx,
        data: is_write.then_some(data_tx),
        monitor: Arc::new(TransferMonitor::new()),
    });
    {
        let mut jobs = lock(&shared.jobs);
        if jobs.contains_key(&id) {
            drop(jobs);
            respond(
                shared,
                id,
                &Err(RemoteError::new(ErrorCode::BadRequest, "request id in use")),
            );
            return;
        }
        if jobs.len() >= MAX_JOBS {
            drop(jobs);
            respond(
                shared,
                id,
                &Err(RemoteError::new(ErrorCode::Busy, "too many requests")),
            );
            return;
        }
        jobs.insert(id, Arc::clone(&job));
    }
    let cx = JobCx {
        shared: Arc::clone(shared),
        id,
        job,
        answers: ans_rx,
        data: is_write.then_some(data_rx),
        identity: cfg.identity.clone(),
    };
    let sh = Arc::clone(shared);
    let spawned = thread::Builder::new()
        .name(format!("admin-job-{id}"))
        .stack_size(JOB_STACK)
        .spawn(move || {
            let r = execute(&cx, req);
            respond(&cx.shared, cx.id, &r);
            lock(&cx.shared.jobs).remove(&cx.id);
            cx.shared.touch();
        });
    if spawned.is_err() {
        lock(&sh.jobs).remove(&id);
        respond(
            &sh,
            id,
            &Err(RemoteError::new(ErrorCode::Busy, "cannot start a thread")),
        );
    }
}

// ----------------------------------------------------------------- a job ---

struct JobCx {
    shared: Arc<Shared>,
    id: u64,
    job: Arc<Job>,
    answers: Receiver<Resolution>,
    data: Option<Receiver<Option<Vec<u8>>>>,
    identity: Identity,
}

impl JobCx {
    fn ctl(&self) -> Ctl<'_> {
        Ctl {
            cancel: &self.job.cancel,
        }
    }
    fn send(&self, kind: u8, body: &[u8]) -> Result<(), RemoteError> {
        self.shared.send(kind, self.id, body)
    }
    fn cancelled(&self) -> bool {
        self.job.cancel.load(Ordering::SeqCst)
    }
    /// A throttled progress callback.
    fn progress_sink(&self) -> impl FnMut(TransferStats) + '_ {
        let mut last: Option<Instant> = None;
        move |s: TransferStats| {
            if last.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
                last = Some(Instant::now());
                let _ = self.send(kind::PROGRESS, &proto::encode_progress(&s));
            }
        }
    }
}

fn execute(cx: &JobCx, req: Request) -> Result<Reply, RemoteError> {
    let ctl = cx.ctl();
    match req {
        Request::Ping => Ok(Reply::Ok),
        Request::ListDir { path } => {
            let count = ops::list_dir(&path, ctl, &mut |batch| {
                cx.send(kind::ENTRIES, &proto::encode_entries(&batch))
            })?;
            Ok(Reply::Listed { count })
        }
        Request::Stat { path } => ops::stat(&path).map(Reply::Entry),
        Request::MakeDir {
            parent,
            name,
            owner,
        } => ops::make_dir(&parent, &name, owner).map(Reply::Path),
        Request::MakeFile {
            parent,
            name,
            owner,
        } => ops::make_file(&parent, &name, owner).map(Reply::Path),
        Request::Rename {
            path,
            new_name,
            overwrite,
        } => ops::rename(&path, &new_name, overwrite).map(Reply::Path),
        Request::Delete {
            paths,
            cross_mounts,
        } => {
            let mut sink = cx.progress_sink();
            ops::delete(&paths, cross_mounts, ctl, &mut sink).map(Reply::Summary)
        }
        Request::Transfer {
            sources,
            dest_dir,
            new_name,
            is_move,
            keep_attrs,
        } => transfer(
            cx,
            &sources,
            &dest_dir,
            new_name.as_deref(),
            is_move,
            keep_attrs,
        ),
        Request::Chmod {
            path,
            mode,
            recursive,
            cross_mounts,
        } => ops::chmod(&path, mode, recursive, cross_mounts, ctl).map(Reply::Summary),
        Request::Chown {
            path,
            uid,
            gid,
            recursive,
            cross_mounts,
        } => ops::chown(&path, uid, gid, recursive, cross_mounts, ctl).map(Reply::Summary),
        Request::ReadFile {
            path,
            offset,
            max_len,
        } => {
            let (meta, sent) = ops::read_file(&path, offset, max_len, ctl, &mut |chunk| {
                cx.send(kind::DATA_OUT, chunk)
            })?;
            Ok(Reply::FileRead { meta, sent })
        }
        Request::WriteFile { path, opts } => {
            let rx = cx
                .data
                .as_ref()
                .ok_or_else(|| RemoteError::new(ErrorCode::Internal, "no data channel"))?;
            let meta = ops::write_file(&path, &opts, ctl, &mut || loop {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(chunk) => return Ok(chunk),
                    Err(RecvTimeoutError::Timeout) if !cx.cancelled() => {}
                    Err(_) => return Err(RemoteError::new(ErrorCode::Cancelled, "cancelled")),
                }
            })?;
            Ok(Reply::FileWritten { meta })
        }
        Request::DirSize { path } => {
            let (bytes, files, dirs) = ops::dir_size(&path, ctl)?;
            Ok(Reply::DirSize { bytes, files, dirs })
        }
        Request::DiskSpace { path } => {
            let (free, total) = ops::disk_space(&path)?;
            Ok(Reply::DiskSpace { free, total })
        }
        Request::Accounts => {
            let (users, groups) = ops::accounts();
            Ok(Reply::Accounts { users, groups })
        }
    }
}

fn from_fileop(e: FileOpError) -> RemoteError {
    match e {
        FileOpError::Cancelled => RemoteError::new(ErrorCode::Cancelled, "cancelled"),
        FileOpError::Io { path, source } => {
            let mut r = RemoteError::from(source);
            r.message = format!("{}: {}", path.display(), r.message);
            r
        }
        FileOpError::InvalidName(m) => RemoteError::new(ErrorCode::InvalidPath, m),
        e @ FileOpError::AlreadyExists(_) => RemoteError::new(ErrorCode::Exists, e.to_string()),
        e @ FileOpError::IntoItself(_) => RemoteError::new(ErrorCode::Refused, e.to_string()),
        FileOpError::Other(m) => RemoteError::new(ErrorCode::Internal, m),
    }
}

/// Copy or move through the `fileops` machinery; progress frames and conflict questions go to
/// the client.
///
/// New items are owned by the invoking user (`target_owner` = PKEXEC_UID and its group).
fn transfer(
    cx: &JobCx,
    sources: &[PathBuf],
    dest_dir: &std::path::Path,
    new_name: Option<&std::ffi::OsStr>,
    is_move: bool,
    keep_attrs: bool,
) -> Result<Reply, RemoteError> {
    for s in sources {
        pathcheck::check(s, false)?;
        if s.parent().is_none() {
            return Err(RemoteError::new(
                ErrorCode::Refused,
                "cannot copy or move /",
            ));
        }
    }
    pathcheck::check(dest_dir, true)?;
    if let Some(n) = new_name {
        pathcheck::validate_name(n)?;
    }
    let ctx = TaskContext {
        cancel: Arc::clone(&cx.job.cancel),
        progress: None,
    };
    let monitor = Arc::clone(&cx.job.monitor);
    let resolver = |c: &Conflict<'_>| -> Resolution {
        // Answers to an earlier question that arrived late are stale.
        while cx.answers.try_recv().is_ok() {}
        let info = ConflictInfo::from_conflict(c);
        if cx
            .send(kind::CONFLICT, &proto::encode_conflict(&info))
            .is_err()
        {
            return Resolution::Cancel;
        }
        loop {
            match cx.answers.recv_timeout(Duration::from_millis(100)) {
                Ok(r) => return r,
                Err(RecvTimeoutError::Timeout) if !cx.cancelled() => {}
                Err(_) => return Resolution::Cancel,
            }
        }
    };
    // New items belong to the invoking user (PKEXEC_UID), not to root; with `keep_attrs` the
    // sources' owner wins (the options type documents the precedence).
    let opts = TransferOptions {
        keep_attrs,
        target_owner: Some((cx.identity.uid, cx.identity.gid)),
    };
    let done = AtomicBool::new(false);
    let shared = &*cx.shared;
    let id = cx.id;
    let result = thread::scope(|scope| {
        scope.spawn(|| {
            let mut last = TransferStats::default();
            while !done.load(Ordering::SeqCst) {
                let now = monitor.snapshot();
                if now != last {
                    let _ = shared.send(kind::PROGRESS, id, &proto::encode_progress(&now));
                    last = now;
                }
                thread::sleep(PROGRESS_EVERY);
            }
            let now = monitor.snapshot();
            if now != last {
                let _ = shared.send(kind::PROGRESS, id, &proto::encode_progress(&now));
            }
        });
        let r = fileops::transfer_items_with(
            sources, dest_dir, new_name, &resolver, &ctx, is_move, &monitor, &opts,
        );
        done.store(true, Ordering::SeqCst);
        r
    });
    let s = result.map_err(from_fileop)?;
    Ok(Reply::Summary(Summary {
        done: s.done as u64,
        skipped: s.skipped as u64,
        failed: s.failed,
    }))
}
