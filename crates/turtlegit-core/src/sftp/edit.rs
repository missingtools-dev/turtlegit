//! Viewing and editing a file on a server through a local copy: download it, and (for the
//! editor) write the changed copy back into the same remote file.
//!
//! The write goes into the existing file (truncate and fill), not through a replacement file,
//! so the owner, permissions, hard links and the symlink the user pointed at stay as they were.
//! Before writing, the remote file is compared with the stamp taken at download time: when
//! somebody else changed it meanwhile, [`push`] refuses (see [`PushOutcome::Changed`]) and the
//! caller decides whether to overwrite anyway.

use std::fs::File;
use std::path::Path;

use super::client::{Client, Result, SftpError, Transfer};
use super::proto::Attrs;

/// What identifies one version of the remote file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    pub mtime: u32,
    /// Permission bits (without the file type) the file had.
    pub mode: u32,
}

impl Stamp {
    fn of(a: &Attrs) -> Stamp {
        Stamp {
            size: a.size.unwrap_or(0),
            mtime: a.mtime.unwrap_or(0),
            mode: a.mode_bits(),
        }
    }
}

/// The result of [`push`].
#[derive(Debug, PartialEq, Eq)]
pub enum PushOutcome {
    /// Written; the new stamp of the remote file.
    Saved(Stamp),
    /// The remote file is not what was downloaded: nothing was written.
    Changed,
}

/// The stamp of the regular file `path` (symbolic links are followed), or an error when it is
/// not a regular file.
pub fn stamp(client: &Client, path: &Path) -> Result<Stamp> {
    let a = client.stat(path)?;
    if !a.is_regular() {
        return Err(SftpError::Protocol("not a regular file".into()));
    }
    Ok(Stamp::of(&a))
}

/// Download `remote` into the local file `local`; `progress` gets the bytes so far.
pub fn fetch(
    client: &Client,
    remote: &Path,
    local: &Path,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u64),
) -> Result<Stamp> {
    let st = stamp(client, remote)?;
    let mut f = File::create(local)?;
    let mut t = Transfer { cancel, progress };
    client.download(remote, 0, 0, &mut f, &mut t)?;
    Ok(st)
}

/// Write the local file `local` into `remote` when the remote file still has the stamp `base`
/// (`force` skips that check). Returns the stamp of what is now on the server.
pub fn push(
    client: &Client,
    remote: &Path,
    local: &Path,
    base: Stamp,
    force: bool,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u64),
) -> Result<PushOutcome> {
    let now = stamp(client, remote)?;
    if !force && (now.size != base.size || now.mtime != base.mtime) {
        return Ok(PushOutcome::Changed);
    }
    let mut f = File::open(local)?;
    let mut t = Transfer { cancel, progress };
    client.upload(remote, now.mode, &mut f, &mut t)?;
    Ok(PushOutcome::Saved(stamp(client, remote)?))
}

#[cfg(test)]
mod tests {
    use super::super::fake::Fake;
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tg-sftpedit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn fetch_then_push_keeps_the_mode_and_updates_the_content() {
        let f = Fake::new();
        f.add_file("/srv/a.txt", b"old text", 0o640);
        let c = f.connect();
        let d = tmp("roundtrip");
        let local = d.join("a.txt");
        let mut seen = 0;
        let base = fetch(&c, Path::new("/srv/a.txt"), &local, &|| false, &mut |n| {
            seen = n
        })
        .unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), b"old text");
        assert_eq!(seen, 8);
        assert_eq!(base.mode, 0o640);
        std::fs::write(&local, b"new and longer text").unwrap();
        let out = push(
            &c,
            Path::new("/srv/a.txt"),
            &local,
            base,
            false,
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        let PushOutcome::Saved(now) = out else {
            panic!("expected a save, got {out:?}")
        };
        assert_eq!(f.file("/srv/a.txt").unwrap(), b"new and longer text");
        assert_eq!(now.size, 19);
        assert_eq!(now.mode, 0o640, "the permissions stay");
    }

    #[test]
    fn push_refuses_when_the_server_file_changed_unless_forced() {
        let f = Fake::new();
        f.add_file("/srv/a.txt", b"v1", 0o644);
        let c = f.connect();
        let d = tmp("conflict");
        let local = d.join("a.txt");
        let base = fetch(&c, Path::new("/srv/a.txt"), &local, &|| false, &mut |_| {}).unwrap();
        // somebody else writes a different length meanwhile
        f.add_file("/srv/a.txt", b"changed elsewhere", 0o644);
        std::fs::write(&local, b"mine").unwrap();
        let out = push(
            &c,
            Path::new("/srv/a.txt"),
            &local,
            base,
            false,
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out, PushOutcome::Changed);
        assert_eq!(f.file("/srv/a.txt").unwrap(), b"changed elsewhere");
        let out = push(
            &c,
            Path::new("/srv/a.txt"),
            &local,
            base,
            true,
            &|| false,
            &mut |_| {},
        )
        .unwrap();
        assert!(matches!(out, PushOutcome::Saved(_)));
        assert_eq!(f.file("/srv/a.txt").unwrap(), b"mine");
    }

    #[test]
    fn a_folder_is_not_fetched() {
        let f = Fake::new();
        f.add_dir("/srv/d");
        let c = f.connect();
        let d = tmp("dir");
        assert!(fetch(
            &c,
            Path::new("/srv/d"),
            &d.join("x"),
            &|| false,
            &mut |_| {}
        )
        .is_err());
    }
}
