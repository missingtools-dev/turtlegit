//! SFTP: a protocol client ([`client`]) over the stdin/stdout of the system's `ssh -s sftp`
//! (see `session`), with the wire format in [`proto`]. No SSH implementation lives in this
//! program: OpenSSH does the connection, login, host keys and configuration.

pub mod client;
pub mod edit;
pub mod keyring;
pub mod list;
pub mod ops;
pub mod props;
pub mod proto;
pub mod saved;
pub mod session;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod ops_tests;
#[cfg(test)]
mod real_tests;
#[cfg(test)]
mod tests;

pub use client::{
    Client, DirEntry, Handle, Pending, Result, SftpError, Transfer, VolumeSpace, CHUNK, WINDOW,
};
pub use proto::{owner_group_of_longname, Attrs};
pub use saved::{config_hosts, user_config_hosts, SavedConnection};
pub use session::{close_shared, parse_url, ssh_args, Session, SessionOptions, Target};
