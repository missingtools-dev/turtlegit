//! Administrator mode: a privileged helper process and its client.
//!
//! The application itself never runs as root. For an administrator tab it starts a second copy of
//! its own binary as `pkexec /usr/bin/turtlegit --admin-helper`; the desktop's polkit agent asks
//! for the password (TurtleGIT never sees it). The helper ([`server`]) executes only the fixed
//! operations of [`proto::Request`] (list, stat, mkdir, mkfile, rename, delete, copy/move, chmod,
//! chown, read/write file, disk space, accounts), never a shell and never an arbitrary command.
//!
//! UI entry points:
//! - [`is_available`]: hide the feature when `false` (no `pkexec` or no polkit policy installed).
//! - [`AdminSession::start`]: spawn + handshake (blocks while the password dialog is open, call it
//!   from a worker thread). One session per administrator tab.
//! - [`AdminSession::is_alive`] / [`AdminSession::end_reason`] / [`AdminSession::restart`]: the
//!   helper ends on its own after the idle timeout (default 5 minutes); the tab detects that and
//!   starts a new session (polkit may ask again).
//! - Blocking operations (`list_dir`, `transfer`, `delete`, `read_file`, `write_file`, ...) for
//!   worker threads; [`AdminSession::call`] returning a pollable [`Call`] for UI timers.
//!
//! See `docs/dev/ADMIN_HELPER.md` for the protocol, the security rules and how to test.

pub mod client;
pub mod ops;
pub mod pathcheck;
pub mod proto;
pub mod server;
pub mod wire;

#[cfg(test)]
mod policy_tests;
#[cfg(test)]
mod tests;

pub use client::{
    helper_command, is_available, policy_path, unavailable_reason, AdminError, AdminSession, Call,
    CallEvent, EndReason, Event, SessionOptions,
};
pub use proto::{
    Account, AdminEntry, ErrorCode, HelperInfo, RemoteError, Reply, Request, Summary, WriteOptions,
    PROTOCOL_VERSION,
};

/// Polkit action id (also the file name stem of the policy file).
pub const POLICY_ACTION_ID: &str = "io.github.missingtools_dev.TurtleGit.admin-helper";

/// Environment variable that replaces the helper command (whitespace separated, no shell), for
/// tests and development: e.g. `TURTLEGIT_ADMIN_HELPER_CMD="target/debug/turtlegit --admin-helper"`.
pub const HELPER_CMD_ENV: &str = "TURTLEGIT_ADMIN_HELPER_CMD";

/// Command line flag of the helper mode of the main binary.
pub const HELPER_FLAG: &str = "--admin-helper";
