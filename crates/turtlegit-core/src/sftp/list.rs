//! A remote folder as the pane rows ([`FsEntry`]).

use std::io;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use super::client::{Client, SftpError};
use super::proto::Attrs;
use crate::fsmodel::{EntryKind, FsEntry, FsError};

/// Links whose target is looked up (kind of target, broken or not). More links than this in
/// one folder show up as plain links, so a huge folder of links lists in one round trip.
const MAX_LINK_LOOKUPS: usize = 300;

/// Rows for the folder `dir`, unsorted and unfiltered (see `adminmode::prepare_entries`).
pub fn fs_entries(client: &Client, dir: &Path) -> Result<Vec<FsEntry>, SftpError> {
    let mut lookups = 0;
    let mut out = Vec::new();
    for e in client.read_dir(dir)? {
        if e.name == "." || e.name == ".." {
            continue;
        }
        let name = e.name.to_string_lossy().into_owned();
        let path = dir.join(&e.name);
        let a: &Attrs = &e.attrs;
        let kind = if a.is_symlink() {
            EntryKind::Symlink
        } else if a.is_dir() {
            EntryKind::Dir
        } else if a.is_regular() || a.perm.is_none() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        let mut entry = FsEntry {
            hidden: name.starts_with('.'),
            name,
            path: path.clone(),
            kind,
            link_target_is_dir: false,
            link_broken: false,
            symlink_target: None,
            size: if kind == EntryKind::Dir {
                0
            } else {
                a.size.unwrap_or(0)
            },
            modified: a
                .mtime
                .map(|t| UNIX_EPOCH + Duration::from_secs(u64::from(t))),
            mode: a.mode_bits(),
        };
        if kind == EntryKind::Symlink && lookups < MAX_LINK_LOOKUPS {
            lookups += 1;
            entry.symlink_target = client.readlink(&path).ok();
            match client.stat(&path) {
                Ok(t) => {
                    entry.link_target_is_dir = t.is_dir();
                    if !t.is_dir() {
                        entry.size = t.size.unwrap_or(0);
                    }
                }
                Err(e) if e.is_not_found() => entry.link_broken = true,
                Err(_) => {}
            }
        }
        out.push(entry);
    }
    Ok(out)
}

/// A failed read of `path` as the error of a pane listing.
pub fn fs_error(path: &Path, e: &SftpError) -> FsError {
    if e.is_not_found() {
        FsError::NotFound(path.to_path_buf())
    } else if e.is_permission_denied() {
        FsError::PermissionDenied(path.to_path_buf())
    } else {
        FsError::Io {
            path: path.to_path_buf(),
            source: io::Error::other(e.to_string()),
        }
    }
}
