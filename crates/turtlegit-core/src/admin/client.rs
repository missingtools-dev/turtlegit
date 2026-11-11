//! Client side of the administrator protocol: [`AdminSession`] starts the helper (through `pkexec`),
//! performs the handshake and offers blocking calls (for worker threads of the
//! [`TaskRunner`](crate::tasks::TaskRunner)) and a poll-based [`Call`] handle (for UI timers).
//!
//! Threading model: one reader thread per session routes every frame to the [`Call`] it belongs to.
//! Calls can run in parallel from different threads. The per-call queues are bounded: a consumer
//! that stops draining a call (for example a viewer that stops reading) eventually stalls the
//! reader thread, hence all calls of that session, so always finish or drop a `Call`.
//! Dropping a `Call` cancels it.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::fileops::Resolution;
use crate::fsmodel::FsEntry;
use crate::opsupport::{ConflictInfo, TransferMonitor, TransferStats};
use crate::tasks::TaskContext;

use super::proto::{
    self, kind, Account, AdminEntry, ByeReason, Control, ErrorCode, Hello, HelperInfo, RemoteError,
    Reply, Request, Summary, WriteOptions, PROTOCOL_VERSION,
};
use super::wire::{read_frame, write_frame, Frame, WireError, MAX_FRAME};
use super::HELPER_CMD_ENV;

/// Chunk size of uploads (`write_file`).
const UPLOAD_CHUNK: usize = 256 * 1024;
/// Queued messages per call before the reader thread waits for the consumer.
const CALL_QUEUE: usize = 256;
/// Poll interval of the blocking waits (cancel flag, pause state).
const POLL: Duration = Duration::from_millis(50);
/// Where polkit looks for action files.
/// File name of the policy as packaged (not the action id, which has an `.admin-helper` suffix).
const POLICY_FILE_NAME: &str = "io.github.missingtools_dev.TurtleGit.policy";
const POLKIT_ACTIONS_DIR: &str = "/usr/share/polkit-1/actions";
/// Used when the installed policy file cannot be parsed.
const DEFAULT_PINNED_EXE: &str = "/usr/bin/turtlegit";
const POLKIT_EXEC_PATH_KEY: &str = "org.freedesktop.policykit.exec.path";

// ------------------------------------------------------------------ errors ---

/// Why a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndReason {
    /// We closed it (`close`, drop).
    Closed,
    /// The helper left because nothing was requested for the idle timeout. Start a new session
    /// (polkit may ask for the password again).
    Idle,
    /// The helper rejected the protocol version.
    VersionMismatch,
    /// The helper received something it could not decode.
    ProtocolError,
    /// The helper process vanished (killed, crashed, pkexec failed).
    Died {
        status: Option<String>,
        stderr: String,
    },
}

impl std::fmt::Display for EndReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EndReason::Closed => write!(f, "administrator session closed"),
            EndReason::Idle => write!(f, "administrator session ended after being idle"),
            EndReason::VersionMismatch => write!(f, "helper and application versions differ"),
            EndReason::ProtocolError => write!(f, "protocol error"),
            EndReason::Died { status, stderr } => {
                write!(f, "administrator helper stopped")?;
                if let Some(s) = status {
                    write!(f, " ({s})")?;
                }
                if !stderr.trim().is_empty() {
                    write!(f, ": {}", stderr.trim())?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    /// The running executable is not the one the polkit policy allows (`exe` vs `expected`).
    #[error(
        "administrator mode needs the installed TurtleGIT ({expected}); this copy runs from {exe}"
    )]
    NotInstalled { exe: PathBuf, expected: PathBuf },
    /// `pkexec` or the polkit policy is missing.
    #[error("administrator mode is not available: {0}")]
    Unavailable(String),
    #[error("cannot start the administrator helper: {0}")]
    Spawn(io::Error),
    /// The user dismissed the password dialog (pkexec exit status 126).
    #[error("authentication was cancelled")]
    AuthCancelled,
    /// Authentication failed or is not permitted (pkexec exit status 127).
    #[error("not authorized to run the administrator helper")]
    NotAuthorized,
    #[error("administrator helper handshake failed: {0}")]
    Handshake(String),
    #[error("application and helper use different protocol versions ({client} / {helper})")]
    VersionMismatch { client: u32, helper: u32 },
    /// The helper is gone: idle timeout, crash, killed. Start a new session.
    #[error("{0}")]
    HelperGone(EndReason),
    /// The helper refused or could not do the operation.
    #[error("{0}")]
    Remote(RemoteError),
    #[error("cancelled")]
    Cancelled,
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("{0}")]
    Io(io::Error),
}

impl AdminError {
    /// True when starting a new session may help (idle timeout, crash).
    pub fn needs_restart(&self) -> bool {
        matches!(self, AdminError::HelperGone(_))
    }
}

impl From<RemoteError> for AdminError {
    fn from(e: RemoteError) -> Self {
        if e.code == ErrorCode::Cancelled {
            AdminError::Cancelled
        } else {
            AdminError::Remote(e)
        }
    }
}

// ----------------------------------------------------------- availability ---

/// Path of the polkit action file this application installs.
pub fn policy_path() -> PathBuf {
    Path::new(POLKIT_ACTIONS_DIR).join(POLICY_FILE_NAME)
}

/// First executable called `name` in the `:`-separated `path_var`.
pub fn find_in_path(name: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path_var)
        .map(|d| d.join(name))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Administrator mode can be offered: `pkexec` is in `PATH` and the polkit policy is installed
/// (or `TURTLEGIT_ADMIN_HELPER_CMD` overrides the command, for tests and development).
pub fn is_available() -> bool {
    unavailable_reason().is_none()
}

/// Why administrator mode cannot be offered (`None` when it can): names the missing part.
pub fn unavailable_reason() -> Option<String> {
    if helper_cmd_override().is_some() {
        return None;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    if find_in_path("pkexec", &path).is_none() {
        return Some(format!(
            "pkexec not found in PATH ({})",
            path.to_string_lossy()
        ));
    }
    let pol = policy_path();
    if !pol.is_file() {
        return Some(format!("polkit policy {} is missing", pol.display()));
    }
    None
}

fn helper_cmd_override() -> Option<Vec<String>> {
    let v = std::env::var(HELPER_CMD_ENV).ok()?;
    let parts = split_command(&v);
    (!parts.is_empty()).then_some(parts)
}

/// Split a command line on whitespace, honouring `'...'` and `"..."`. No shell is involved:
/// there are no variables, globs or escapes.
pub fn split_command(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut have = false;
    for c in s.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                have = true;
            }
            (None, c) if c.is_whitespace() => {
                if have || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if have || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The executable path the installed policy pins (`exec.path` annotation).
pub fn pinned_exe_path() -> PathBuf {
    fs::read_to_string(policy_path())
        .ok()
        .and_then(|t| parse_policy_exec_path(&t))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_PINNED_EXE))
}

/// Text of the `exec.path` annotation of a policy file.
pub fn parse_policy_exec_path(xml: &str) -> Option<PathBuf> {
    let i = xml.find(POLKIT_EXEC_PATH_KEY)? + POLKIT_EXEC_PATH_KEY.len();
    let rest = &xml[i..];
    let start = rest.find('>')? + 1;
    let end = rest[start..].find('<')? + start;
    let p = rest[start..end].trim();
    p.starts_with('/').then(|| PathBuf::from(p))
}

fn current_exe() -> io::Result<PathBuf> {
    let p = fs::read_link("/proc/self/exe")?;
    // After a package upgrade the kernel appends " (deleted)"; the path itself is what counts.
    let s = p.to_string_lossy();
    Ok(match s.strip_suffix(" (deleted)") {
        Some(t) => PathBuf::from(t),
        None => p,
    })
}

/// Options of a session.
#[derive(Debug, Clone)]
pub struct SessionOptions {
    /// Idle timeout asked from the helper (default: the helper's 5 minutes).
    pub idle_timeout: Option<Duration>,
    /// How long to wait for the handshake, which includes the user typing the password.
    pub handshake_timeout: Duration,
    /// Replaces the whole command (program and arguments), mainly for tests. The environment
    /// variable `TURTLEGIT_ADMIN_HELPER_CMD` wins over it.
    pub command: Option<Vec<String>>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            idle_timeout: None,
            handshake_timeout: Duration::from_secs(300),
            command: None,
        }
    }
}

/// The command that starts the helper: `$TURTLEGIT_ADMIN_HELPER_CMD`, `opts.command`, or
/// `pkexec <installed turtlegit> --admin-helper`.
///
/// Errors: [`AdminError::Unavailable`] without `pkexec`, [`AdminError::NotInstalled`] when this
/// executable is not the one the polkit policy allows.
pub fn helper_command(opts: &SessionOptions) -> Result<Command, AdminError> {
    if let Some(parts) = helper_cmd_override().or_else(|| opts.command.clone()) {
        let mut c = Command::new(&parts[0]);
        c.args(&parts[1..]);
        return Ok(c);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let pkexec = find_in_path("pkexec", &path)
        .ok_or_else(|| AdminError::Unavailable("pkexec was not found".into()))?;
    let pinned = pinned_exe_path();
    let exe = current_exe().map_err(AdminError::Spawn)?;
    let same = exe == pinned
        || matches!((fs::canonicalize(&exe), fs::canonicalize(&pinned)), (Ok(a), Ok(b)) if a == b);
    if !same {
        return Err(AdminError::NotInstalled {
            exe,
            expected: pinned,
        });
    }
    let mut c = Command::new(pkexec);
    c.arg(&pinned).arg("--admin-helper");
    Ok(c)
}

// ------------------------------------------------------------ session core ---

enum Msg {
    Event(Event),
    Done(Result<Reply, RemoteError>),
    Gone(EndReason),
}

/// Something a running call reports before it finishes.
#[derive(Debug)]
pub enum Event {
    /// Copy / move / delete progress (the numbers of the transfer status window).
    Progress(TransferStats),
    /// A copy or move needs a decision; answer with [`Call::answer_conflict`].
    Conflict(ConflictInfo),
    /// A batch of directory entries.
    Entries(Vec<AdminEntry>),
    /// A chunk of the file being read.
    Data(Vec<u8>),
}

struct Inner {
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    calls: Mutex<HashMap<u64, SyncSender<Msg>>>,
    next_id: AtomicU64,
    end: Mutex<Option<EndReason>>,
    closing: AtomicBool,
    bye: Mutex<Option<ByeReason>>,
    child: Mutex<Option<Child>>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Inner {
    fn ended(&self) -> Option<EndReason> {
        lock(&self.end).clone()
    }

    fn send(&self, kind: u8, id: u64, body: &[u8]) -> Result<(), AdminError> {
        if let Some(r) = self.ended() {
            return Err(AdminError::HelperGone(r));
        }
        let res = {
            let mut guard = lock(&self.writer);
            match guard.as_mut() {
                None => return Err(AdminError::HelperGone(EndReason::Closed)),
                Some(w) => write_frame(&mut **w, kind, id, body),
            }
        };
        match res {
            Ok(()) => Ok(()),
            Err(WireError::TooLarge) => Err(AdminError::Protocol("message too large".into())),
            Err(_) => {
                // The reader thread notices EOF and records the reason; give it a moment.
                let deadline = Instant::now() + Duration::from_millis(500);
                while self.ended().is_none() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(AdminError::HelperGone(self.ended().unwrap_or(
                    EndReason::Died {
                        status: None,
                        stderr: self.stderr_text(),
                    },
                )))
            }
        }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&lock(&self.stderr_tail)).into_owned()
    }

    /// Exit status of the helper process, waiting briefly for it to be reaped.
    fn exit_status(&self) -> Option<ExitStatus> {
        let deadline = Instant::now() + Duration::from_millis(800);
        loop {
            {
                let mut g = lock(&self.child);
                match g.as_mut()?.try_wait() {
                    Ok(Some(s)) => return Some(s),
                    Ok(None) => {}
                    Err(_) => return None,
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn end_reason_for_eof(&self) -> EndReason {
        if self.closing.load(Ordering::SeqCst) {
            return EndReason::Closed;
        }
        match *lock(&self.bye) {
            Some(ByeReason::Idle) => return EndReason::Idle,
            Some(ByeReason::VersionMismatch) => return EndReason::VersionMismatch,
            Some(ByeReason::ProtocolError) => return EndReason::ProtocolError,
            Some(ByeReason::Quit | ByeReason::Closed) => return EndReason::Closed,
            None => {}
        }
        let status = self.exit_status().map(|s| s.to_string());
        EndReason::Died {
            status,
            stderr: self.stderr_text(),
        }
    }

    /// Reader thread exit: record the reason, fail every pending call.
    fn finish(&self, reason: EndReason) {
        *lock(&self.end) = Some(reason.clone());
        let pending: Vec<_> = lock(&self.calls).drain().collect();
        for (_, tx) in pending {
            let _ = tx.send(Msg::Gone(reason.clone()));
        }
    }

    fn dispatch(&self, f: Frame) -> Result<(), WireError> {
        match f.kind {
            kind::BYE => {
                *lock(&self.bye) = Some(ByeReason::from_u8(*f.body.first().unwrap_or(&3)));
                return Err(WireError::Invalid("bye"));
            }
            kind::RESPONSE => {
                let r = proto::decode_response(&f.body)?;
                let tx = lock(&self.calls).remove(&f.id);
                if let Some(tx) = tx {
                    let _ = tx.send(Msg::Done(r));
                }
                return Ok(());
            }
            _ => {}
        }
        let ev = match f.kind {
            kind::PROGRESS => Event::Progress(proto::decode_progress(&f.body)?),
            kind::CONFLICT => Event::Conflict(proto::decode_conflict(&f.body)?),
            kind::ENTRIES => Event::Entries(proto::decode_entries(&f.body)?),
            kind::DATA_OUT => Event::Data(f.body),
            _ => return Err(WireError::Invalid("unexpected frame from helper")),
        };
        // Clone the sender out of the lock: sending may block on a full queue.
        let tx = lock(&self.calls).get(&f.id).cloned();
        if let Some(tx) = tx {
            let _ = tx.send(Msg::Event(ev));
        }
        Ok(())
    }
}

fn reader_loop(
    inner: Arc<Inner>,
    mut input: Box<dyn Read + Send>,
    ack: mpsc::Sender<Result<HelperInfo, String>>,
) {
    let mut acked = false;
    let reason = loop {
        match read_frame(&mut input) {
            Ok(Some(f)) if !acked => {
                if f.kind == kind::HELLO_ACK {
                    match HelperInfo::decode(&f.body) {
                        Ok(info) => {
                            acked = true;
                            let _ = ack.send(Ok(info));
                            continue;
                        }
                        Err(e) => {
                            let _ = ack.send(Err(e.to_string()));
                            break EndReason::ProtocolError;
                        }
                    }
                }
                let _ = ack.send(Err("unexpected first message".into()));
                break EndReason::ProtocolError;
            }
            Ok(Some(f)) => {
                if inner.dispatch(f).is_err() {
                    // After a goodbye the helper is leaving whether or not the pipe closes yet.
                    let bye = *lock(&inner.bye);
                    break match bye {
                        Some(_) => inner.end_reason_for_eof(),
                        None => EndReason::ProtocolError,
                    };
                }
            }
            Ok(None) => break inner.end_reason_for_eof(),
            Err(_) => {
                break if inner.closing.load(Ordering::SeqCst) {
                    EndReason::Closed
                } else {
                    inner.end_reason_for_eof()
                }
            }
        }
    };
    if !acked {
        let _ = ack.send(Err(format!("the helper closed the connection ({reason})")));
    }
    inner.finish(reason);
    // Reap the helper process (no zombie after an idle exit).
    let _ = inner.exit_status();
}

// ----------------------------------------------------------------- session ---

/// A running administrator helper and the connection to it. One per administrator tab.
pub struct AdminSession {
    inner: Arc<Inner>,
    info: HelperInfo,
    opts: SessionOptions,
}

impl std::fmt::Debug for AdminSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminSession")
            .field("info", &self.info)
            .field("alive", &self.is_alive())
            .finish()
    }
}

impl AdminSession {
    /// Start the helper (`pkexec ...`, the desktop shows the password prompt) and shake hands.
    /// Blocks until the user answered the prompt or `opts.handshake_timeout` passed: call it
    /// from a worker thread.
    pub fn start(opts: &SessionOptions) -> Result<Self, AdminError> {
        Self::from_command(helper_command(opts)?, opts)
    }

    /// Like [`start`](Self::start) with an explicit command.
    pub fn from_command(mut cmd: Command, opts: &SessionOptions) -> Result<Self, AdminError> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(AdminError::Spawn)?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take();
        let tail = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut e) = stderr {
            let tail = Arc::clone(&tail);
            thread::spawn(move || {
                let mut buf = [0u8; 1024];
                while let Ok(n) = e.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut t = lock(&tail);
                    t.extend_from_slice(&buf[..n]);
                    let excess = t.len().saturating_sub(4096);
                    t.drain(..excess);
                }
            });
        }
        Self::connect(
            Box::new(stdout),
            Box::new(stdin),
            Some(child),
            tail,
            opts.clone(),
        )
    }

    /// A session over existing streams (no process): tests and in-process helpers.
    pub fn from_streams<R, W>(
        reader: R,
        writer: W,
        opts: &SessionOptions,
    ) -> Result<Self, AdminError>
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::connect(
            Box::new(reader),
            Box::new(writer),
            None,
            Arc::new(Mutex::new(Vec::new())),
            opts.clone(),
        )
    }

    fn connect(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        child: Option<Child>,
        stderr_tail: Arc<Mutex<Vec<u8>>>,
        opts: SessionOptions,
    ) -> Result<Self, AdminError> {
        let inner = Arc::new(Inner {
            writer: Mutex::new(Some(writer)),
            calls: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            end: Mutex::new(None),
            closing: AtomicBool::new(false),
            bye: Mutex::new(None),
            child: Mutex::new(child),
            stderr_tail,
        });
        let (ack_tx, ack_rx) = mpsc::channel();
        {
            let inner = Arc::clone(&inner);
            thread::Builder::new()
                .name("admin-client-reader".into())
                .spawn(move || reader_loop(inner, reader, ack_tx))
                .map_err(AdminError::Io)?;
        }
        let hello = Hello {
            version: PROTOCOL_VERSION,
            idle_secs: opts
                .idle_timeout
                .map_or(0, |d| d.as_secs().clamp(1, u64::from(u32::MAX)) as u32),
        };
        // pkexec starts the helper only after authentication: the hello waits in the pipe.
        let sent = inner.send(kind::HELLO, 0, &hello.encode());
        let outcome = match sent {
            Ok(()) => ack_rx.recv_timeout(opts.handshake_timeout),
            Err(_) => ack_rx.recv_timeout(Duration::from_secs(2)),
        };
        let fail = |inner: &Arc<Inner>, e: AdminError| {
            inner.closing.store(true, Ordering::SeqCst);
            if let Some(c) = lock(&inner.child).as_mut() {
                let _ = c.kill();
                let _ = c.wait();
            }
            e
        };
        match outcome {
            Ok(Ok(info)) => {
                if info.version != PROTOCOL_VERSION {
                    return Err(fail(
                        &inner,
                        AdminError::VersionMismatch {
                            client: PROTOCOL_VERSION,
                            helper: info.version,
                        },
                    ));
                }
                Ok(Self { inner, info, opts })
            }
            Ok(Err(msg)) => {
                // The helper (or pkexec) went away before answering.
                let status = inner.exit_status();
                let stderr = inner.stderr_text();
                let err = match status.and_then(|s| s.code()) {
                    Some(126) => AdminError::AuthCancelled,
                    Some(127) => AdminError::NotAuthorized,
                    _ if stderr.trim().is_empty() => AdminError::Handshake(msg),
                    _ => AdminError::Handshake(format!("{msg}: {}", stderr.trim())),
                };
                Err(fail(&inner, err))
            }
            Err(_) => Err(fail(
                &inner,
                AdminError::Handshake("timed out waiting for the helper".into()),
            )),
        }
    }

    /// What the helper reported about itself (pid, euid, invoking user and home, idle timeout).
    pub fn info(&self) -> &HelperInfo {
        &self.info
    }

    /// False once the helper ended (idle timeout, crash, closed). Cheap; poll it from the UI.
    pub fn is_alive(&self) -> bool {
        self.inner.ended().is_none()
    }

    /// Why the session ended, `None` while it runs.
    pub fn end_reason(&self) -> Option<EndReason> {
        self.inner.ended()
    }

    /// Start a fresh session with the same options (after [`EndReason::Idle`] or a crash). The
    /// password prompt may appear again.
    pub fn restart(&self) -> Result<AdminSession, AdminError> {
        AdminSession::start(&self.opts)
    }

    /// Ask the helper to quit and close the pipe. Running calls fail with `HelperGone(Closed)`.
    pub fn close(&self) {
        self.inner.closing.store(true, Ordering::SeqCst);
        let _ = self.inner.send(kind::QUIT, 0, &[]);
        *lock(&self.inner.writer) = None;
        // Reap the process in the background so no zombie is left behind.
        if let Some(mut child) = lock(&self.inner.child).take() {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }

    /// Start a request and return its handle without waiting.
    pub fn call(&self, req: Request) -> Result<Call, AdminError> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::sync_channel(CALL_QUEUE);
        {
            // Register under the end lock's protection: a call registered after the reader
            // finished would wait forever.
            let mut calls = lock(&self.inner.calls);
            if let Some(r) = self.inner.ended() {
                return Err(AdminError::HelperGone(r));
            }
            calls.insert(id, tx);
        }
        if let Err(e) = self.inner.send(kind::REQUEST, id, &req.encode()) {
            lock(&self.inner.calls).remove(&id);
            return Err(e);
        }
        Ok(Call {
            id,
            rx,
            inner: Arc::clone(&self.inner),
            finished: false,
            cancel_sent: AtomicBool::new(false),
        })
    }

    fn run(&self, req: Request) -> Result<Reply, AdminError> {
        self.call(req)?.wait(&|| false)
    }

    // ---- blocking conveniences

    pub fn ping(&self) -> Result<(), AdminError> {
        self.run(Request::Ping).map(|_| ())
    }

    pub fn list_dir(&self, path: &Path) -> Result<Vec<AdminEntry>, AdminError> {
        let mut all = Vec::new();
        let mut call = self.call(Request::ListDir {
            path: path.to_path_buf(),
        })?;
        call.drive(&mut |_| {}, &mut |ev| {
            if let Event::Entries(mut v) = ev {
                all.append(&mut v);
            }
            None
        })?;
        Ok(all)
    }

    /// [`list_dir`](Self::list_dir) converted for a pane.
    pub fn list_fs_entries(&self, path: &Path) -> Result<Vec<FsEntry>, AdminError> {
        Ok(self
            .list_dir(path)?
            .iter()
            .map(|e| e.to_fs_entry(path))
            .collect())
    }

    pub fn stat(&self, path: &Path) -> Result<AdminEntry, AdminError> {
        match self.run(Request::Stat {
            path: path.to_path_buf(),
        })? {
            Reply::Entry(e) => Ok(e),
            _ => Err(unexpected()),
        }
    }

    pub fn make_dir(
        &self,
        parent: &Path,
        name: &str,
        owner: Option<(u32, u32)>,
    ) -> Result<PathBuf, AdminError> {
        self.path_reply(Request::MakeDir {
            parent: parent.to_path_buf(),
            name: OsString::from(name),
            owner,
        })
    }

    pub fn make_file(
        &self,
        parent: &Path,
        name: &str,
        owner: Option<(u32, u32)>,
    ) -> Result<PathBuf, AdminError> {
        self.path_reply(Request::MakeFile {
            parent: parent.to_path_buf(),
            name: OsString::from(name),
            owner,
        })
    }

    pub fn rename(
        &self,
        path: &Path,
        new_name: &str,
        overwrite: bool,
    ) -> Result<PathBuf, AdminError> {
        self.path_reply(Request::Rename {
            path: path.to_path_buf(),
            new_name: OsString::from(new_name),
            overwrite,
        })
    }

    fn path_reply(&self, req: Request) -> Result<PathBuf, AdminError> {
        match self.run(req)? {
            Reply::Path(p) => Ok(p),
            _ => Err(unexpected()),
        }
    }

    /// Permanent delete. `cancelled` is polled; `progress` receives the throttled numbers.
    pub fn delete(
        &self,
        paths: &[PathBuf],
        cross_mounts: bool,
        cancelled: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(&TransferStats),
    ) -> Result<Summary, AdminError> {
        let call = self.call(Request::Delete {
            paths: paths.to_vec(),
            cross_mounts,
        })?;
        summary(call.drive_cancellable(cancelled, &mut |ev| {
            if let Event::Progress(s) = &ev {
                progress(s);
            }
            None
        })?)
    }

    pub fn chmod(
        &self,
        path: &Path,
        mode: u32,
        recursive: bool,
        cross_mounts: bool,
    ) -> Result<Summary, AdminError> {
        summary(self.run(Request::Chmod {
            path: path.to_path_buf(),
            mode,
            recursive,
            cross_mounts,
        })?)
    }

    /// Explicit owner / group change (`None` keeps that id).
    pub fn chown(
        &self,
        path: &Path,
        uid: Option<u32>,
        gid: Option<u32>,
        recursive: bool,
        cross_mounts: bool,
    ) -> Result<Summary, AdminError> {
        summary(self.run(Request::Chown {
            path: path.to_path_buf(),
            uid,
            gid,
            recursive,
            cross_mounts,
        })?)
    }

    /// `(free, total)` bytes of the file system holding `path`.
    pub fn disk_space(&self, path: &Path) -> Result<(u64, u64), AdminError> {
        match self.run(Request::DiskSpace {
            path: path.to_path_buf(),
        })? {
            Reply::DiskSpace { free, total } => Ok((free, total)),
            _ => Err(unexpected()),
        }
    }

    /// Size of the folder tree at `path`, counted like Dolphin; `cancelled` aborts the walk.
    pub fn dir_size(
        &self,
        path: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<crate::props::DirTotals, AdminError> {
        match self
            .call(Request::DirSize {
                path: path.to_path_buf(),
            })?
            .wait(cancelled)?
        {
            Reply::DirSize { bytes, files, dirs } => {
                Ok(crate::props::DirTotals { bytes, files, dirs })
            }
            _ => Err(unexpected()),
        }
    }

    /// `(users, groups)` of the machine.
    pub fn accounts(&self) -> Result<(Vec<Account>, Vec<Account>), AdminError> {
        match self.run(Request::Accounts)? {
            Reply::Accounts { users, groups } => Ok((users, groups)),
            _ => Err(unexpected()),
        }
    }

    /// Copy or move, with the same shape as `fileops::transfer_items`: progress goes to
    /// `monitor`, the pause switch of `monitor` is forwarded, conflicts are decided by `resolver`
    /// (which runs on the calling thread and may block on a dialog) and `ctx` cancels.
    #[allow(clippy::too_many_arguments)]
    pub fn transfer(
        &self,
        sources: &[PathBuf],
        dest_dir: &Path,
        new_name: Option<&std::ffi::OsStr>,
        is_move: bool,
        keep_attrs: bool,
        resolver: &dyn Fn(&ConflictInfo) -> Resolution,
        ctx: &TaskContext,
        monitor: &TransferMonitor,
    ) -> Result<Summary, AdminError> {
        let mut call = self.call(Request::Transfer {
            sources: sources.to_vec(),
            dest_dir: dest_dir.to_path_buf(),
            new_name: new_name.map(|n| n.to_os_string()),
            is_move,
            keep_attrs,
        })?;
        let mut paused = false;
        let reply = call.drive(
            &mut |c| {
                if ctx.is_cancelled() {
                    c.cancel();
                }
                let now = monitor.pause.is_paused();
                if now != paused {
                    paused = now;
                    if now {
                        c.pause();
                    } else {
                        c.resume();
                    }
                }
            },
            &mut |ev| match ev {
                Event::Progress(s) => {
                    monitor.publish(s);
                    None
                }
                Event::Conflict(info) => Some(resolver(&info)),
                _ => None,
            },
        )?;
        summary(reply)
    }

    /// Stream (part of) a regular file into `sink`; returns the file's facts and the bytes sent.
    /// This is what the viewer (F3) uses; call it on a worker thread.
    pub fn read_file(
        &self,
        path: &Path,
        offset: u64,
        max_len: u64,
        sink: &mut dyn Write,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(AdminEntry, u64), AdminError> {
        let call = self.call(Request::ReadFile {
            path: path.to_path_buf(),
            offset,
            max_len,
        })?;
        let mut io_err: Option<io::Error> = None;
        let reply = call.drive_cancellable(cancelled, &mut |ev| {
            if let (Event::Data(d), None) = (ev, &io_err) {
                if let Err(e) = sink.write_all(&d) {
                    io_err = Some(e);
                }
            }
            None
        });
        if let Some(e) = io_err {
            return Err(AdminError::Io(e));
        }
        match reply? {
            Reply::FileRead { meta, sent } => Ok((meta, sent)),
            _ => Err(unexpected()),
        }
    }

    /// Replace `path` atomically with what `source` yields. See [`WriteOptions`].
    pub fn write_file(
        &self,
        path: &Path,
        opts: &WriteOptions,
        source: &mut dyn Read,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<AdminEntry, AdminError> {
        let call = self.call(Request::WriteFile {
            path: path.to_path_buf(),
            opts: opts.clone(),
        })?;
        let mut buf = vec![0u8; UPLOAD_CHUNK.min(MAX_FRAME)];
        loop {
            if cancelled() {
                call.cancel();
                break;
            }
            match source.read(&mut buf) {
                Ok(0) => {
                    call.finish_data()?;
                    break;
                }
                Ok(n) => call.send_data(&buf[..n])?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    call.cancel();
                    let _ = call.wait(&|| false);
                    return Err(AdminError::Io(e));
                }
            }
        }
        match call.wait(cancelled)? {
            Reply::FileWritten { meta } => Ok(meta),
            _ => Err(unexpected()),
        }
    }

    /// Editing, step 1 (F4): copy `path` to the local file `temp` and return the facts needed by
    /// [`write_back`](Self::write_back). The temp file is created with mode 0600; the caller owns and
    /// deletes it.
    pub fn fetch_to_temp(
        &self,
        path: &Path,
        temp: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<AdminEntry, AdminError> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(temp)
            .map_err(AdminError::Io)?;
        let (meta, _) = self.read_file(path, 0, 0, &mut f, cancelled)?;
        f.flush().map_err(AdminError::Io)?;
        Ok(meta)
    }

    /// Editing, step 2: write the edited local file back. Owner and mode of the original are
    /// kept, and the write fails with `Remote(Changed)` when the file changed since `meta`.
    pub fn write_back(
        &self,
        path: &Path,
        temp: &Path,
        meta: &AdminEntry,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<AdminEntry, AdminError> {
        let mut f = fs::File::open(temp).map_err(AdminError::Io)?;
        let opts = WriteOptions {
            mode: Some(meta.mode),
            owner: Some((meta.uid, meta.gid)),
            expect_mtime: meta.modified,
            create_new: false,
        };
        self.write_file(path, &opts, &mut f, cancelled)
    }
}

impl Drop for AdminSession {
    fn drop(&mut self) {
        self.close();
    }
}

fn unexpected() -> AdminError {
    AdminError::Protocol("unexpected reply from the helper".into())
}

fn summary(r: Reply) -> Result<Summary, AdminError> {
    match r {
        Reply::Summary(s) => Ok(s),
        _ => Err(unexpected()),
    }
}

// -------------------------------------------------------------------- call ---

/// A running request. Poll it ([`try_event`](Self::try_event), [`next_event`](Self::next_event))
/// or block ([`wait`](Self::wait), [`drive`](Self::drive)). Dropping it cancels the request.
pub struct Call {
    id: u64,
    rx: Receiver<Msg>,
    inner: Arc<Inner>,
    finished: bool,
    cancel_sent: AtomicBool,
}

/// One step of a polled call.
#[derive(Debug)]
pub enum CallEvent {
    Event(Event),
    /// The final result; the call is over afterwards.
    Done(Result<Reply, AdminError>),
}

impl Call {
    pub fn id(&self) -> u64 {
        self.id
    }

    fn control(&self, c: Control) {
        let _ = self.inner.send(kind::CONTROL, self.id, &[c as u8]);
    }

    /// Ask the helper to stop; the call ends with `Err(AdminError::Cancelled)` (or with the
    /// result when it was already done). Safe to call repeatedly.
    pub fn cancel(&self) {
        if !self.cancel_sent.swap(true, Ordering::SeqCst) {
            self.control(Control::Cancel);
        }
    }

    pub fn pause(&self) {
        self.control(Control::Pause);
    }

    pub fn resume(&self) {
        self.control(Control::Resume);
    }

    /// Answer an [`Event::Conflict`].
    pub fn answer_conflict(&self, r: Resolution) {
        let _ = self
            .inner
            .send(kind::ANSWER, self.id, &proto::encode_resolution(&r));
    }

    /// Upload side of `write_file`: one chunk of at most 4 MiB.
    pub fn send_data(&self, chunk: &[u8]) -> Result<(), AdminError> {
        self.inner.send(kind::DATA, self.id, chunk)
    }

    /// Upload side of `write_file`: no more data.
    pub fn finish_data(&self) -> Result<(), AdminError> {
        self.inner.send(kind::DATA_END, self.id, &[])
    }

    fn convert(&mut self, m: Msg) -> CallEvent {
        match m {
            Msg::Event(e) => CallEvent::Event(e),
            Msg::Done(r) => {
                self.finished = true;
                CallEvent::Done(r.map_err(AdminError::from))
            }
            Msg::Gone(reason) => {
                self.finished = true;
                CallEvent::Done(Err(AdminError::HelperGone(reason)))
            }
        }
    }

    /// Next event without blocking; `None` when nothing is pending (or the call is over).
    pub fn try_event(&mut self) -> Option<CallEvent> {
        if self.finished {
            return None;
        }
        match self.rx.try_recv() {
            Ok(m) => Some(self.convert(m)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.finished = true;
                Some(CallEvent::Done(Err(self.gone())))
            }
        }
    }

    /// Next event, waiting up to `timeout`.
    pub fn next_event(&mut self, timeout: Duration) -> Option<CallEvent> {
        if self.finished {
            return None;
        }
        match self.rx.recv_timeout(timeout) {
            Ok(m) => Some(self.convert(m)),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                self.finished = true;
                Some(CallEvent::Done(Err(self.gone())))
            }
        }
    }

    fn gone(&self) -> AdminError {
        AdminError::HelperGone(self.inner.ended().unwrap_or(EndReason::Closed))
    }

    /// Run to the end. `tick` is called about every 50 ms (check cancel flags, pause state);
    /// `on_event` sees every event and may answer a conflict by returning `Some(resolution)`.
    pub fn drive(
        &mut self,
        tick: &mut dyn FnMut(&Call),
        on_event: &mut dyn FnMut(Event) -> Option<Resolution>,
    ) -> Result<Reply, AdminError> {
        loop {
            tick(self);
            match self.next_event(POLL) {
                None => {}
                Some(CallEvent::Done(r)) => return r,
                Some(CallEvent::Event(ev)) => {
                    let is_conflict = matches!(ev, Event::Conflict(_));
                    let answer = on_event(ev);
                    if let (true, Some(r)) = (is_conflict, answer) {
                        self.answer_conflict(r);
                    }
                }
            }
        }
    }

    fn drive_cancellable(
        mut self,
        cancelled: &dyn Fn() -> bool,
        on_event: &mut dyn FnMut(Event) -> Option<Resolution>,
    ) -> Result<Reply, AdminError> {
        self.drive(
            &mut |c| {
                if cancelled() {
                    c.cancel();
                }
            },
            on_event,
        )
    }

    /// Block until the result; events are discarded (conflicts are answered with `Cancel`).
    pub fn wait(self, cancelled: &dyn Fn() -> bool) -> Result<Reply, AdminError> {
        self.drive_cancellable(cancelled, &mut |ev| {
            matches!(ev, Event::Conflict(_)).then_some(Resolution::Cancel)
        })
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if !self.finished {
            lock(&self.inner.calls).remove(&self.id);
            self.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn policy_file_name_matches_packaged_file() {
        assert!(super::policy_path().ends_with("io.github.missingtools_dev.TurtleGit.policy"));
        assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/io.github.missingtools_dev.TurtleGit.policy")
            .is_file());
    }

    use super::*;

    #[test]
    fn command_splitting() {
        assert_eq!(split_command("a b  c"), ["a", "b", "c"]);
        assert_eq!(
            split_command(r#"sh -c 'echo "a b"' "x y""#),
            ["sh", "-c", "echo \"a b\"", "x y"]
        );
        assert_eq!(split_command(r#""" a"#), ["", "a"]);
        assert!(split_command("   ").is_empty());
    }

    #[test]
    fn policy_exec_path_is_parsed() {
        let xml = r#"<action id="x"><annotate key="org.freedesktop.policykit.exec.path">/usr/local/bin/turtlegit</annotate></action>"#;
        assert_eq!(
            parse_policy_exec_path(xml),
            Some(PathBuf::from("/usr/local/bin/turtlegit"))
        );
        assert_eq!(parse_policy_exec_path("<policyconfig/>"), None);
        let rel = r#"<annotate key="org.freedesktop.policykit.exec.path">turtlegit</annotate>"#;
        assert_eq!(parse_policy_exec_path(rel), None);
    }

    #[test]
    fn find_in_path_finds_executables_only() {
        let sh = find_in_path("sh", std::ffi::OsStr::new("/nonexistent:/usr/bin:/bin"));
        assert!(sh.is_some());
        assert!(
            find_in_path("definitely-not-a-program", std::ffi::OsStr::new("/usr/bin")).is_none()
        );
    }

    #[test]
    fn command_override_via_options() {
        let opts = SessionOptions {
            command: Some(vec!["/bin/true".into(), "--x".into()]),
            ..SessionOptions::default()
        };
        // The environment variable would win; it is not set in unit tests of this module.
        if std::env::var_os(HELPER_CMD_ENV).is_none() {
            let c = helper_command(&opts).unwrap();
            assert_eq!(c.get_program(), "/bin/true");
            assert_eq!(c.get_args().collect::<Vec<_>>(), ["--x"]);
        }
    }

    #[test]
    fn end_reason_messages() {
        let r = EndReason::Died {
            status: Some("exit status: 1".into()),
            stderr: "boom\n".into(),
        };
        assert!(r.to_string().contains("boom"));
        assert!(EndReason::Idle.to_string().contains("idle"));
    }
}
