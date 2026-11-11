//! Messages of the administrator protocol and their encoding (see `wire` for the framing).
//!
//! The helper accepts exactly the operations of [`Request`]; there is no "run this command" request.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::fileops::Resolution;
use crate::fsmodel::{EntryKind, FsEntry};
use crate::opsupport::{ConflictInfo, FileFacts, TransferStats};

use super::wire::{Dec, Enc, WireError};

/// Protocol version; client and helper must match exactly (they are the same binary in practice).
pub const PROTOCOL_VERSION: u32 = 1;
/// First field of the hello frame: a stray byte stream is rejected before anything else happens.
pub const HELLO_MAGIC: u32 = 0x4841_4754; // "TGAH" little endian

/// Frame kinds.
pub mod kind {
    // client -> helper
    pub const HELLO: u8 = 1;
    pub const REQUEST: u8 = 2;
    pub const CONTROL: u8 = 3;
    pub const ANSWER: u8 = 4;
    pub const DATA: u8 = 5;
    pub const DATA_END: u8 = 6;
    pub const QUIT: u8 = 7;
    // helper -> client
    pub const HELLO_ACK: u8 = 16;
    pub const RESPONSE: u8 = 17;
    pub const PROGRESS: u8 = 18;
    pub const CONFLICT: u8 = 19;
    pub const DATA_OUT: u8 = 20;
    pub const ENTRIES: u8 = 21;
    pub const BYE: u8 = 22;
}

/// Sub-commands of a CONTROL frame (the frame id names the running request).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Cancel = 0,
    Pause = 1,
    Resume = 2,
}

impl Control {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Cancel),
            1 => Some(Self::Pause),
            2 => Some(Self::Resume),
            _ => None,
        }
    }
}

// ------------------------------------------------------------- handshake ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub version: u32,
    /// Idle timeout the client asks for in seconds; 0 = helper default (5 minutes).
    pub idle_secs: u32,
}

impl Hello {
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::new();
        e.u32(HELLO_MAGIC).u32(self.version).u32(self.idle_secs);
        e.buf
    }
    pub fn decode(body: &[u8]) -> Result<Self, WireError> {
        let mut d = Dec::new(body);
        if d.u32()? != HELLO_MAGIC {
            return Err(WireError::Invalid("bad hello magic"));
        }
        let h = Self {
            version: d.u32()?,
            idle_secs: d.u32()?,
        };
        d.finish()?;
        Ok(h)
    }
}

/// What the helper tells the client about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperInfo {
    pub version: u32,
    pub pid: u32,
    /// Effective uid of the helper (0 when elevated).
    pub euid: u32,
    /// The user that asked for the elevation (`PKEXEC_UID`; the real uid when not elevated).
    pub invoker_uid: u32,
    pub invoker_gid: u32,
    pub invoker_name: String,
    pub invoker_home: PathBuf,
    /// Idle timeout in force, in seconds.
    pub idle_secs: u32,
}

impl HelperInfo {
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::new();
        e.u32(self.version)
            .u32(self.pid)
            .u32(self.euid)
            .u32(self.invoker_uid)
            .u32(self.invoker_gid)
            .str(&self.invoker_name)
            .os(self.invoker_home.as_os_str())
            .u32(self.idle_secs);
        e.buf
    }
    pub fn decode(body: &[u8]) -> Result<Self, WireError> {
        let mut d = Dec::new(body);
        let i = Self {
            version: d.u32()?,
            pid: d.u32()?,
            euid: d.u32()?,
            invoker_uid: d.u32()?,
            invoker_gid: d.u32()?,
            invoker_name: d.string()?,
            invoker_home: d.path()?,
            idle_secs: d.u32()?,
        };
        d.finish()?;
        Ok(i)
    }
}

/// Why the helper said goodbye.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByeReason {
    /// The client asked it to quit.
    Quit = 0,
    /// No request for the idle timeout.
    Idle = 1,
    VersionMismatch = 2,
    /// The client sent something the helper could not decode.
    ProtocolError = 3,
    /// Local only (never sent): the client closed the pipe.
    Closed = 4,
}

impl ByeReason {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Quit,
            1 => Self::Idle,
            2 => Self::VersionMismatch,
            4 => Self::Closed,
            _ => Self::ProtocolError,
        }
    }
}

// --------------------------------------------------------------- entries ---

/// A directory entry as the helper reports it (more than [`FsEntry`]: owner and group, raw name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminEntry {
    pub name: OsString,
    pub kind: EntryKind,
    /// Size in bytes of the entry (target size for symlinks to files); 0 for directories.
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// `st_mode & 0o7777`.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub symlink_target: Option<PathBuf>,
    pub link_target_is_dir: bool,
    pub link_broken: bool,
}

impl AdminEntry {
    /// The pane model for this entry inside `dir`.
    pub fn to_fs_entry(&self, dir: &Path) -> FsEntry {
        let name = self.name.to_string_lossy().into_owned();
        FsEntry {
            hidden: name.starts_with('.'),
            name,
            path: dir.join(&self.name),
            kind: self.kind,
            link_target_is_dir: self.link_target_is_dir,
            link_broken: self.link_broken,
            symlink_target: self.symlink_target.clone(),
            size: self.size,
            modified: self.modified,
            mode: self.mode,
        }
    }

    pub(crate) fn encode(&self, e: &mut Enc) {
        e.os(&self.name)
            .u8(match self.kind {
                EntryKind::File => 0,
                EntryKind::Dir => 1,
                EntryKind::Symlink => 2,
                EntryKind::Other => 3,
            })
            .u64(self.size)
            .time(self.modified)
            .u32(self.mode)
            .u32(self.uid)
            .u32(self.gid);
        match &self.symlink_target {
            Some(t) => e.u8(1).os(t.as_os_str()),
            None => e.u8(0),
        };
        e.bool(self.link_target_is_dir).bool(self.link_broken);
    }

    pub(crate) fn decode(d: &mut Dec<'_>) -> Result<Self, WireError> {
        let name = d.os()?;
        let kind = match d.u8()? {
            0 => EntryKind::File,
            1 => EntryKind::Dir,
            2 => EntryKind::Symlink,
            3 => EntryKind::Other,
            _ => return Err(WireError::Invalid("bad entry kind")),
        };
        let size = d.u64()?;
        let modified = d.time()?;
        let mode = d.u32()?;
        let uid = d.u32()?;
        let gid = d.u32()?;
        let symlink_target = match d.u8()? {
            0 => None,
            1 => Some(d.path()?),
            _ => return Err(WireError::Invalid("bad option tag")),
        };
        Ok(Self {
            name,
            kind,
            size,
            modified,
            mode,
            uid,
            gid,
            symlink_target,
            link_target_is_dir: d.bool()?,
            link_broken: d.bool()?,
        })
    }
}

/// Body of an ENTRIES frame: a batch of directory entries.
pub fn encode_entries(entries: &[AdminEntry]) -> Vec<u8> {
    let mut e = Enc::new();
    e.u32(entries.len() as u32);
    for en in entries {
        en.encode(&mut e);
    }
    e.buf
}

pub fn decode_entries(body: &[u8]) -> Result<Vec<AdminEntry>, WireError> {
    let mut d = Dec::new(body);
    let n = d.count()?;
    let mut v = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        v.push(AdminEntry::decode(&mut d)?);
    }
    d.finish()?;
    Ok(v)
}

// -------------------------------------------------------------- requests ---

/// Options of a write.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WriteOptions {
    /// Permission bits of the new file; `None` keeps the existing file's, else 0644.
    pub mode: Option<u32>,
    /// Owner and group of the new file; `None` keeps the existing file's, else root.
    pub owner: Option<(u32, u32)>,
    /// Fail with `Changed` when the existing file's modification time differs (edit conflict).
    pub expect_mtime: Option<SystemTime>,
    /// Fail when the file already exists.
    pub create_new: bool,
}

/// The complete set of operations the helper performs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Keep-alive; answered with `Reply::Ok`.
    Ping,
    /// Entries arrive as ENTRIES frames, then `Reply::Listed`.
    ListDir {
        path: PathBuf,
    },
    /// Does not follow a final symlink. Answered with `Reply::Entry`.
    Stat {
        path: PathBuf,
    },
    MakeDir {
        parent: PathBuf,
        name: OsString,
        owner: Option<(u32, u32)>,
    },
    MakeFile {
        parent: PathBuf,
        name: OsString,
        owner: Option<(u32, u32)>,
    },
    /// Rename inside the same directory. Answered with `Reply::Path` (the new path).
    Rename {
        path: PathBuf,
        new_name: OsString,
        overwrite: bool,
    },
    /// Permanent delete (there is no trash for administrator operations).
    Delete {
        paths: Vec<PathBuf>,
        /// Allow descending into / deleting mount points.
        cross_mounts: bool,
    },
    /// Copy or move; progress and conflict questions are relayed to the client.
    Transfer {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        new_name: Option<OsString>,
        is_move: bool,
        /// Keep mode, timestamps (and owner, when allowed) of the sources; `false` gives new
        /// items the invoking user as owner and the default mode.
        keep_attrs: bool,
    },
    Chmod {
        path: PathBuf,
        mode: u32,
        recursive: bool,
        cross_mounts: bool,
    },
    /// Explicit owner / group change (`None` leaves that id alone). Never follows symlinks.
    Chown {
        path: PathBuf,
        uid: Option<u32>,
        gid: Option<u32>,
        recursive: bool,
        cross_mounts: bool,
    },
    /// Stream a regular file as DATA_OUT frames, then `Reply::FileRead`. `max_len` 0 = to the end.
    ReadFile {
        path: PathBuf,
        offset: u64,
        max_len: u64,
    },
    /// The client then sends DATA frames and one DATA_END; the file is replaced atomically.
    WriteFile {
        path: PathBuf,
        opts: WriteOptions,
    },
    DiskSpace {
        path: PathBuf,
    },
    /// All users and groups of the machine, for the owner pickers of the Properties dialog.
    Accounts,
    /// Size of a folder tree, counted like Dolphin (`props::dir_size`). Answered with
    /// `Reply::DirSize`; cancellable.
    DirSize {
        path: PathBuf,
    },
}

mod op {
    pub const PING: u8 = 0;
    pub const LIST_DIR: u8 = 1;
    pub const STAT: u8 = 2;
    pub const MAKE_DIR: u8 = 3;
    pub const MAKE_FILE: u8 = 4;
    pub const RENAME: u8 = 5;
    pub const DELETE: u8 = 6;
    pub const TRANSFER: u8 = 7;
    pub const CHMOD: u8 = 8;
    pub const CHOWN: u8 = 9;
    pub const READ_FILE: u8 = 10;
    pub const WRITE_FILE: u8 = 11;
    pub const DISK_SPACE: u8 = 12;
    pub const ACCOUNTS: u8 = 13;
    pub const DIR_SIZE: u8 = 14;
}

fn enc_owner(e: &mut Enc, o: Option<(u32, u32)>) {
    match o {
        Some((u, g)) => e.u8(1).u32(u).u32(g),
        None => e.u8(0),
    };
}

fn dec_owner(d: &mut Dec<'_>) -> Result<Option<(u32, u32)>, WireError> {
    match d.u8()? {
        0 => Ok(None),
        1 => Ok(Some((d.u32()?, d.u32()?))),
        _ => Err(WireError::Invalid("bad option tag")),
    }
}

fn enc_paths(e: &mut Enc, v: &[PathBuf]) {
    e.u32(v.len() as u32);
    for p in v {
        e.os(p.as_os_str());
    }
}

fn dec_paths(d: &mut Dec<'_>) -> Result<Vec<PathBuf>, WireError> {
    let n = d.count()?;
    let mut v = Vec::with_capacity(n.min(1024));
    for _ in 0..n {
        v.push(d.path()?);
    }
    Ok(v)
}

impl Request {
    /// Short operation name for logs.
    pub fn name(&self) -> &'static str {
        match self {
            Request::Ping => "ping",
            Request::ListDir { .. } => "list_dir",
            Request::Stat { .. } => "stat",
            Request::MakeDir { .. } => "mkdir",
            Request::MakeFile { .. } => "mkfile",
            Request::Rename { .. } => "rename",
            Request::Delete { .. } => "delete",
            Request::Transfer { is_move: false, .. } => "copy",
            Request::Transfer { is_move: true, .. } => "move",
            Request::Chmod { .. } => "chmod",
            Request::Chown { .. } => "chown",
            Request::ReadFile { .. } => "read_file",
            Request::WriteFile { .. } => "write_file",
            Request::DiskSpace { .. } => "disk_space",
            Request::Accounts => "accounts",
            Request::DirSize { .. } => "dir_size",
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::new();
        match self {
            Request::Ping => {
                e.u8(op::PING);
            }
            Request::ListDir { path } => {
                e.u8(op::LIST_DIR).os(path.as_os_str());
            }
            Request::Stat { path } => {
                e.u8(op::STAT).os(path.as_os_str());
            }
            Request::MakeDir {
                parent,
                name,
                owner,
            } => {
                e.u8(op::MAKE_DIR).os(parent.as_os_str()).os(name);
                enc_owner(&mut e, *owner);
            }
            Request::MakeFile {
                parent,
                name,
                owner,
            } => {
                e.u8(op::MAKE_FILE).os(parent.as_os_str()).os(name);
                enc_owner(&mut e, *owner);
            }
            Request::Rename {
                path,
                new_name,
                overwrite,
            } => {
                e.u8(op::RENAME)
                    .os(path.as_os_str())
                    .os(new_name)
                    .bool(*overwrite);
            }
            Request::Delete {
                paths,
                cross_mounts,
            } => {
                e.u8(op::DELETE);
                enc_paths(&mut e, paths);
                e.bool(*cross_mounts);
            }
            Request::Transfer {
                sources,
                dest_dir,
                new_name,
                is_move,
                keep_attrs,
            } => {
                e.u8(op::TRANSFER);
                enc_paths(&mut e, sources);
                e.os(dest_dir.as_os_str());
                match new_name {
                    Some(n) => e.u8(1).os(n),
                    None => e.u8(0),
                };
                e.bool(*is_move).bool(*keep_attrs);
            }
            Request::Chmod {
                path,
                mode,
                recursive,
                cross_mounts,
            } => {
                e.u8(op::CHMOD)
                    .os(path.as_os_str())
                    .u32(*mode)
                    .bool(*recursive)
                    .bool(*cross_mounts);
            }
            Request::Chown {
                path,
                uid,
                gid,
                recursive,
                cross_mounts,
            } => {
                e.u8(op::CHOWN)
                    .os(path.as_os_str())
                    .opt_u32(*uid)
                    .opt_u32(*gid)
                    .bool(*recursive)
                    .bool(*cross_mounts);
            }
            Request::ReadFile {
                path,
                offset,
                max_len,
            } => {
                e.u8(op::READ_FILE)
                    .os(path.as_os_str())
                    .u64(*offset)
                    .u64(*max_len);
            }
            Request::WriteFile { path, opts } => {
                e.u8(op::WRITE_FILE).os(path.as_os_str());
                e.opt_u32(opts.mode);
                enc_owner(&mut e, opts.owner);
                e.time(opts.expect_mtime).bool(opts.create_new);
            }
            Request::DirSize { path } => {
                e.u8(op::DIR_SIZE).os(path.as_os_str());
            }
            Request::DiskSpace { path } => {
                e.u8(op::DISK_SPACE).os(path.as_os_str());
            }
            Request::Accounts => {
                e.u8(op::ACCOUNTS);
            }
        }
        e.buf
    }

    pub fn decode(body: &[u8]) -> Result<Self, WireError> {
        let mut d = Dec::new(body);
        let r = match d.u8()? {
            op::PING => Request::Ping,
            op::LIST_DIR => Request::ListDir { path: d.path()? },
            op::STAT => Request::Stat { path: d.path()? },
            op::MAKE_DIR => Request::MakeDir {
                parent: d.path()?,
                name: d.os()?,
                owner: dec_owner(&mut d)?,
            },
            op::MAKE_FILE => Request::MakeFile {
                parent: d.path()?,
                name: d.os()?,
                owner: dec_owner(&mut d)?,
            },
            op::RENAME => Request::Rename {
                path: d.path()?,
                new_name: d.os()?,
                overwrite: d.bool()?,
            },
            op::DELETE => Request::Delete {
                paths: dec_paths(&mut d)?,
                cross_mounts: d.bool()?,
            },
            op::TRANSFER => Request::Transfer {
                sources: dec_paths(&mut d)?,
                dest_dir: d.path()?,
                new_name: match d.u8()? {
                    0 => None,
                    1 => Some(d.os()?),
                    _ => return Err(WireError::Invalid("bad option tag")),
                },
                is_move: d.bool()?,
                keep_attrs: d.bool()?,
            },
            op::CHMOD => Request::Chmod {
                path: d.path()?,
                mode: d.u32()?,
                recursive: d.bool()?,
                cross_mounts: d.bool()?,
            },
            op::CHOWN => Request::Chown {
                path: d.path()?,
                uid: d.opt_u32()?,
                gid: d.opt_u32()?,
                recursive: d.bool()?,
                cross_mounts: d.bool()?,
            },
            op::READ_FILE => Request::ReadFile {
                path: d.path()?,
                offset: d.u64()?,
                max_len: d.u64()?,
            },
            op::WRITE_FILE => Request::WriteFile {
                path: d.path()?,
                opts: WriteOptions {
                    mode: d.opt_u32()?,
                    owner: dec_owner(&mut d)?,
                    expect_mtime: d.time()?,
                    create_new: d.bool()?,
                },
            },
            op::DISK_SPACE => Request::DiskSpace { path: d.path()? },
            op::DIR_SIZE => Request::DirSize { path: d.path()? },
            op::ACCOUNTS => Request::Accounts,
            _ => return Err(WireError::Invalid("unknown operation")),
        };
        d.finish()?;
        Ok(r)
    }
}

// --------------------------------------------------------------- replies ---

/// Result of delete / transfer / recursive chmod and chown (same shape as `fileops::OpSummary`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub done: u64,
    pub skipped: u64,
    pub failed: Vec<(PathBuf, String)>,
}

impl Summary {
    pub fn is_clean(&self) -> bool {
        self.failed.is_empty()
    }
}

/// A user or group of the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Ok,
    Entry(AdminEntry),
    Listed {
        count: u64,
    },
    Path(PathBuf),
    Summary(Summary),
    /// After a read: facts about the file as read (for the write-back) and the bytes sent.
    FileRead {
        meta: AdminEntry,
        sent: u64,
    },
    /// After a write: facts about the new file.
    FileWritten {
        meta: AdminEntry,
    },
    DiskSpace {
        free: u64,
        total: u64,
    },
    Accounts {
        users: Vec<Account>,
        groups: Vec<Account>,
    },
    /// Totals of a folder tree.
    DirSize {
        bytes: u64,
        files: u64,
        dirs: u64,
    },
}

/// Error classes; the UI maps them to messages and decides whether to retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    Io = 1,
    NotFound = 2,
    PermissionDenied = 3,
    Exists = 4,
    InvalidPath = 5,
    /// Refused by a safety rule (own binary, /proc/self, `/`, mount point, symlink target, ...).
    Refused = 6,
    Cancelled = 7,
    BadRequest = 8,
    /// Too many concurrent requests.
    Busy = 9,
    TooLarge = 10,
    /// The file changed since it was read (`WriteOptions::expect_mtime`).
    Changed = 11,
    NotADirectory = 12,
    Internal = 13,
}

impl ErrorCode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Io,
            2 => Self::NotFound,
            3 => Self::PermissionDenied,
            4 => Self::Exists,
            5 => Self::InvalidPath,
            6 => Self::Refused,
            7 => Self::Cancelled,
            8 => Self::BadRequest,
            9 => Self::Busy,
            10 => Self::TooLarge,
            11 => Self::Changed,
            12 => Self::NotADirectory,
            _ => Self::Internal,
        }
    }
}

/// A failed request as reported by the helper.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RemoteError {
    pub code: ErrorCode,
    pub message: String,
    pub errno: Option<i32>,
}

impl RemoteError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            errno: None,
        }
    }
}

impl From<std::io::Error> for RemoteError {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind as K;
        let code = match e.kind() {
            K::NotFound => ErrorCode::NotFound,
            K::PermissionDenied => ErrorCode::PermissionDenied,
            K::AlreadyExists => ErrorCode::Exists,
            _ if e.raw_os_error() == Some(20) => ErrorCode::NotADirectory,
            _ => ErrorCode::Io,
        };
        Self {
            code,
            message: e.to_string(),
            errno: e.raw_os_error(),
        }
    }
}

fn enc_accounts(e: &mut Enc, v: &[Account]) {
    e.u32(v.len() as u32);
    for a in v {
        e.u32(a.id).str(&a.name);
    }
}

fn dec_accounts(d: &mut Dec<'_>) -> Result<Vec<Account>, WireError> {
    let n = d.count()?;
    let mut v = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        v.push(Account {
            id: d.u32()?,
            name: d.string()?,
        });
    }
    Ok(v)
}

/// Body of a RESPONSE frame.
pub fn encode_response(r: &Result<Reply, RemoteError>) -> Vec<u8> {
    let mut e = Enc::new();
    match r {
        Err(err) => {
            e.u8(0).u8(err.code as u8).str(&err.message);
            match err.errno {
                Some(n) => e.u8(1).u32(n as u32),
                None => e.u8(0),
            };
        }
        Ok(reply) => {
            e.u8(1);
            match reply {
                Reply::Ok => {
                    e.u8(0);
                }
                Reply::Entry(en) => {
                    e.u8(1);
                    en.encode(&mut e);
                }
                Reply::Listed { count } => {
                    e.u8(2).u64(*count);
                }
                Reply::Path(p) => {
                    e.u8(3).os(p.as_os_str());
                }
                Reply::Summary(s) => {
                    e.u8(4)
                        .u64(s.done)
                        .u64(s.skipped)
                        .u32(s.failed.len() as u32);
                    for (p, m) in &s.failed {
                        e.os(p.as_os_str()).str(m);
                    }
                }
                Reply::FileRead { meta, sent } => {
                    e.u8(5);
                    meta.encode(&mut e);
                    e.u64(*sent);
                }
                Reply::FileWritten { meta } => {
                    e.u8(6);
                    meta.encode(&mut e);
                }
                Reply::DiskSpace { free, total } => {
                    e.u8(7).u64(*free).u64(*total);
                }
                Reply::DirSize { bytes, files, dirs } => {
                    e.u8(9).u64(*bytes).u64(*files).u64(*dirs);
                }
                Reply::Accounts { users, groups } => {
                    e.u8(8);
                    enc_accounts(&mut e, users);
                    enc_accounts(&mut e, groups);
                }
            }
        }
    }
    e.buf
}

pub fn decode_response(body: &[u8]) -> Result<Result<Reply, RemoteError>, WireError> {
    let mut d = Dec::new(body);
    let out = if d.u8()? == 0 {
        let code = ErrorCode::from_u8(d.u8()?);
        let message = d.string()?;
        let errno = match d.u8()? {
            0 => None,
            1 => Some(d.u32()? as i32),
            _ => return Err(WireError::Invalid("bad option tag")),
        };
        Err(RemoteError {
            code,
            message,
            errno,
        })
    } else {
        Ok(match d.u8()? {
            0 => Reply::Ok,
            1 => Reply::Entry(AdminEntry::decode(&mut d)?),
            2 => Reply::Listed { count: d.u64()? },
            3 => Reply::Path(d.path()?),
            4 => {
                let done = d.u64()?;
                let skipped = d.u64()?;
                let n = d.count()?;
                let mut failed = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    failed.push((d.path()?, d.string()?));
                }
                Reply::Summary(Summary {
                    done,
                    skipped,
                    failed,
                })
            }
            5 => Reply::FileRead {
                meta: AdminEntry::decode(&mut d)?,
                sent: d.u64()?,
            },
            6 => Reply::FileWritten {
                meta: AdminEntry::decode(&mut d)?,
            },
            7 => Reply::DiskSpace {
                free: d.u64()?,
                total: d.u64()?,
            },
            8 => Reply::Accounts {
                users: dec_accounts(&mut d)?,
                groups: dec_accounts(&mut d)?,
            },
            9 => Reply::DirSize {
                bytes: d.u64()?,
                files: d.u64()?,
                dirs: d.u64()?,
            },
            _ => return Err(WireError::Invalid("unknown reply")),
        })
    };
    d.finish()?;
    Ok(out)
}

// ------------------------------------------------- progress and conflicts ---

pub fn encode_progress(s: &TransferStats) -> Vec<u8> {
    let mut e = Enc::new();
    e.os(s.from.as_os_str())
        .os(s.to.as_os_str())
        .u64(s.file_done)
        .u64(s.file_total)
        .u64(s.files_done)
        .u64(s.files_total)
        .u64(s.bytes_done)
        .u64(s.bytes_total);
    e.buf
}

pub fn decode_progress(body: &[u8]) -> Result<TransferStats, WireError> {
    let mut d = Dec::new(body);
    let s = TransferStats {
        from: d.path()?,
        to: d.path()?,
        file_done: d.u64()?,
        file_total: d.u64()?,
        files_done: d.u64()?,
        files_total: d.u64()?,
        bytes_done: d.u64()?,
        bytes_total: d.u64()?,
    };
    d.finish()?;
    Ok(s)
}

fn enc_facts(e: &mut Enc, f: &FileFacts) {
    e.str(&f.name)
        .os(f.path.as_os_str())
        .bool(f.is_dir)
        .u64(f.size)
        .time(f.modified);
}

fn dec_facts(d: &mut Dec<'_>) -> Result<FileFacts, WireError> {
    Ok(FileFacts {
        name: d.string()?,
        path: d.path()?,
        is_dir: d.bool()?,
        size: d.u64()?,
        modified: d.time()?,
    })
}

pub fn encode_conflict(c: &ConflictInfo) -> Vec<u8> {
    let mut e = Enc::new();
    enc_facts(&mut e, &c.source);
    enc_facts(&mut e, &c.target);
    e.buf
}

pub fn decode_conflict(body: &[u8]) -> Result<ConflictInfo, WireError> {
    let mut d = Dec::new(body);
    let c = ConflictInfo {
        source: dec_facts(&mut d)?,
        target: dec_facts(&mut d)?,
    };
    d.finish()?;
    Ok(c)
}

pub fn encode_resolution(r: &Resolution) -> Vec<u8> {
    let mut e = Enc::new();
    match r {
        Resolution::Overwrite => e.u8(0),
        Resolution::Skip => e.u8(1),
        Resolution::Rename(n) => e.u8(2).os(n),
        Resolution::KeepBoth => e.u8(3),
        Resolution::OverwriteAll => e.u8(4),
        Resolution::SkipAll => e.u8(5),
        Resolution::KeepBothAll => e.u8(6),
        Resolution::OverwriteOlderAll => e.u8(7),
        Resolution::Cancel => e.u8(8),
    };
    e.buf
}

pub fn decode_resolution(body: &[u8]) -> Result<Resolution, WireError> {
    let mut d = Dec::new(body);
    let r = match d.u8()? {
        0 => Resolution::Overwrite,
        1 => Resolution::Skip,
        2 => Resolution::Rename(d.os()?),
        3 => Resolution::KeepBoth,
        4 => Resolution::OverwriteAll,
        5 => Resolution::SkipAll,
        6 => Resolution::KeepBothAll,
        7 => Resolution::OverwriteOlderAll,
        8 => Resolution::Cancel,
        _ => return Err(WireError::Invalid("unknown resolution")),
    };
    d.finish()?;
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn entry(name: &str) -> AdminEntry {
        AdminEntry {
            name: name.into(),
            kind: EntryKind::Symlink,
            size: 12,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::new(1_000_000, 5)),
            mode: 0o4755,
            uid: 1000,
            gid: 100,
            symlink_target: Some("/etc/hosts".into()),
            link_target_is_dir: false,
            link_broken: true,
        }
    }

    #[test]
    fn requests_round_trip() {
        let reqs = vec![
            Request::Ping,
            Request::ListDir {
                path: "/etc".into(),
            },
            Request::Stat { path: "/".into() },
            Request::MakeDir {
                parent: "/a".into(),
                name: "b".into(),
                owner: Some((1, 2)),
            },
            Request::MakeFile {
                parent: "/a".into(),
                name: "b".into(),
                owner: None,
            },
            Request::Rename {
                path: "/a/b".into(),
                new_name: "c".into(),
                overwrite: true,
            },
            Request::Delete {
                paths: vec!["/a".into(), "/b".into()],
                cross_mounts: false,
            },
            Request::Transfer {
                sources: vec!["/a".into()],
                dest_dir: "/b".into(),
                new_name: Some("x".into()),
                is_move: true,
                keep_attrs: false,
            },
            Request::Chmod {
                path: "/a".into(),
                mode: 0o644,
                recursive: true,
                cross_mounts: false,
            },
            Request::Chown {
                path: "/a".into(),
                uid: Some(0),
                gid: None,
                recursive: false,
                cross_mounts: true,
            },
            Request::ReadFile {
                path: "/a".into(),
                offset: 5,
                max_len: 10,
            },
            Request::WriteFile {
                path: "/a".into(),
                opts: WriteOptions {
                    mode: Some(0o600),
                    owner: Some((0, 0)),
                    expect_mtime: Some(SystemTime::UNIX_EPOCH),
                    create_new: true,
                },
            },
            Request::DiskSpace { path: "/".into() },
            Request::DirSize { path: "/x".into() },
            Request::Accounts,
        ];
        for r in reqs {
            assert_eq!(Request::decode(&r.encode()).unwrap(), r, "{}", r.name());
        }
    }

    #[test]
    fn truncated_requests_never_panic() {
        let full = Request::Transfer {
            sources: vec!["/a".into(), "/b".into()],
            dest_dir: "/c".into(),
            new_name: Some("n".into()),
            is_move: false,
            keep_attrs: true,
        }
        .encode();
        for cut in 0..full.len() {
            assert!(Request::decode(&full[..cut]).is_err());
        }
        let mut extra = full.clone();
        extra.push(0);
        assert!(Request::decode(&extra).is_err());
    }

    #[test]
    fn replies_round_trip() {
        let replies: Vec<Result<Reply, RemoteError>> = vec![
            Ok(Reply::Ok),
            Ok(Reply::Entry(entry("e"))),
            Ok(Reply::Listed { count: 4 }),
            Ok(Reply::Path("/x".into())),
            Ok(Reply::Summary(Summary {
                done: 1,
                skipped: 2,
                failed: vec![("/f".into(), "boom".into())],
            })),
            Ok(Reply::FileRead {
                meta: entry("r"),
                sent: 9,
            }),
            Ok(Reply::FileWritten { meta: entry("w") }),
            Ok(Reply::DiskSpace { free: 1, total: 2 }),
            Ok(Reply::DirSize {
                bytes: 1,
                files: 2,
                dirs: 3,
            }),
            Ok(Reply::Accounts {
                users: vec![Account {
                    id: 0,
                    name: "root".into(),
                }],
                groups: vec![],
            }),
            Err(RemoteError {
                code: ErrorCode::Changed,
                message: "m".into(),
                errno: Some(13),
            }),
            Err(RemoteError::new(ErrorCode::Refused, "no")),
        ];
        for r in replies {
            assert_eq!(decode_response(&encode_response(&r)).unwrap(), r);
        }
    }

    #[test]
    fn entries_batch_and_conversion() {
        let v = vec![entry("a"), entry(".b")];
        let back = decode_entries(&encode_entries(&v)).unwrap();
        assert_eq!(back, v);
        let fe = back[1].to_fs_entry(Path::new("/d"));
        assert!(fe.hidden);
        assert_eq!(fe.path, Path::new("/d/.b"));
    }

    #[test]
    fn resolutions_and_conflicts_round_trip() {
        for r in [
            Resolution::Overwrite,
            Resolution::Skip,
            Resolution::Rename("n".into()),
            Resolution::KeepBoth,
            Resolution::OverwriteAll,
            Resolution::SkipAll,
            Resolution::KeepBothAll,
            Resolution::OverwriteOlderAll,
            Resolution::Cancel,
        ] {
            assert_eq!(decode_resolution(&encode_resolution(&r)).unwrap(), r);
        }
        let facts = |n: &str| FileFacts {
            name: n.into(),
            path: format!("/x/{n}").into(),
            is_dir: false,
            size: 3,
            modified: None,
        };
        let c = ConflictInfo {
            source: facts("a"),
            target: facts("b"),
        };
        assert_eq!(decode_conflict(&encode_conflict(&c)).unwrap(), c);
        let s = TransferStats {
            from: "/a".into(),
            to: "/b".into(),
            file_done: 1,
            file_total: 2,
            files_done: 3,
            files_total: 4,
            bytes_done: 5,
            bytes_total: 6,
        };
        assert_eq!(decode_progress(&encode_progress(&s)).unwrap(), s);
    }

    #[test]
    fn hello_checks_magic() {
        let h = Hello {
            version: 1,
            idle_secs: 30,
        };
        assert_eq!(Hello::decode(&h.encode()).unwrap(), h);
        assert!(Hello::decode(b"\0\0\0\0\x01\0\0\0\0\0\0\0").is_err());
        let info = HelperInfo {
            version: 1,
            pid: 2,
            euid: 0,
            invoker_uid: 1000,
            invoker_gid: 1000,
            invoker_name: "me".into(),
            invoker_home: "/home/me".into(),
            idle_secs: 300,
        };
        assert_eq!(HelperInfo::decode(&info.encode()).unwrap(), info);
    }
}
