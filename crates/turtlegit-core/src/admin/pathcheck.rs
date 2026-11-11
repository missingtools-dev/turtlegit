//! Path validation of the helper: every path from the client passes through here first.
//!
//! Rules (all enforced, see `docs/dev/ADMIN_HELPER.md`):
//! - absolute, no NUL, at most 4096 bytes, each name at most 255 bytes;
//! - already normalised: no `.`/`..` components, no empty components (`//`), no trailing `/`;
//! - never the helper's own binary (by path, by symlink resolution and by device/inode) and never
//!   `/proc/self`, `/proc/thread-self` or `/proc/<own pid>`.

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::proto::{ErrorCode, RemoteError};

pub const MAX_PATH: usize = 4096;
pub const MAX_NAME: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("path is empty")]
    Empty,
    #[error("path is longer than {MAX_PATH} bytes")]
    TooLong,
    #[error("path contains a NUL byte")]
    Nul,
    #[error("path is not absolute")]
    NotAbsolute,
    #[error("path is not normalised (`.`, `..`, `//` or a trailing `/`)")]
    NotNormalised,
    #[error("a name is longer than {MAX_NAME} bytes")]
    NameTooLong,
    #[error("refused: {0}")]
    Protected(&'static str),
}

impl From<PathError> for RemoteError {
    fn from(e: PathError) -> Self {
        let code = match e {
            PathError::Protected(_) => ErrorCode::Refused,
            _ => ErrorCode::InvalidPath,
        };
        RemoteError::new(code, e.to_string())
    }
}

/// Lexical checks only.
pub fn validate(p: &Path) -> Result<(), PathError> {
    let b = p.as_os_str().as_bytes();
    if b.is_empty() {
        return Err(PathError::Empty);
    }
    if b.len() > MAX_PATH {
        return Err(PathError::TooLong);
    }
    if b.contains(&0) {
        return Err(PathError::Nul);
    }
    if b[0] != b'/' {
        return Err(PathError::NotAbsolute);
    }
    if b == b"/" {
        return Ok(());
    }
    for comp in b[1..].split(|&c| c == b'/') {
        if comp.is_empty() || comp == b"." || comp == b".." {
            return Err(PathError::NotNormalised);
        }
        if comp.len() > MAX_NAME {
            return Err(PathError::NameTooLong);
        }
    }
    Ok(())
}

/// A single new file name (rename target, mkdir name): no `/`, NUL, `.`/`..`, not empty.
pub fn validate_name(n: &std::ffi::OsStr) -> Result<(), PathError> {
    let b = n.as_bytes();
    if b.is_empty() || b == b"." || b == b".." {
        return Err(PathError::NotNormalised);
    }
    if b.contains(&0) {
        return Err(PathError::Nul);
    }
    if b.contains(&b'/') {
        return Err(PathError::NotNormalised);
    }
    if b.len() > MAX_NAME {
        return Err(PathError::NameTooLong);
    }
    Ok(())
}

/// `(dev, ino)` and path of the running executable.
fn self_exe() -> Option<&'static (u64, u64, PathBuf)> {
    static EXE: OnceLock<Option<(u64, u64, PathBuf)>> = OnceLock::new();
    EXE.get_or_init(|| {
        let md = fs::metadata("/proc/self/exe").ok()?;
        let path = fs::read_link("/proc/self/exe").ok()?;
        Some((md.dev(), md.ino(), path))
    })
    .as_ref()
}

/// True when the metadata is that of the running executable (also via a hard link).
pub fn is_self_binary(md: &fs::Metadata) -> bool {
    self_exe().is_some_and(|(d, i, _)| md.dev() == *d && md.ino() == *i)
}

/// Lexical "own process" test on an already normalised path.
fn is_own_proc_path(p: &Path) -> bool {
    let pid = std::process::id().to_string();
    let mut it = p.components().skip(1); // skip RootDir
    if !it.next().is_some_and(|c| c.as_os_str() == "proc") {
        return false;
    }
    match it.next() {
        Some(c) => {
            let c = c.as_os_str();
            c == "self" || c == "thread-self" || c == pid.as_str()
        }
        None => false,
    }
}

fn is_self_exe_path(p: &Path) -> bool {
    self_exe().is_some_and(|(_, _, e)| {
        let s = e.to_string_lossy();
        let s = s.strip_suffix(" (deleted)").unwrap_or(&s);
        Path::new(s) == p
    })
}

/// Validate `p` and refuse everything that would let the helper touch itself.
/// `follow_final` says whether the operation follows a symlink at the end of the path
/// (read/write of file data, listing): then the resolved target is checked as well.
pub fn check(p: &Path, follow_final: bool) -> Result<(), PathError> {
    validate(p)?;
    let lexical = |q: &Path| -> Result<(), PathError> {
        if is_own_proc_path(q) {
            return Err(PathError::Protected("the helper's own /proc entry"));
        }
        if is_self_exe_path(q) {
            return Err(PathError::Protected("the helper's own binary"));
        }
        Ok(())
    };
    lexical(p)?;
    // Symlinks in the directories on the way (e.g. /tmp/x -> /proc/self).
    if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
        if let Ok(real_parent) = fs::canonicalize(parent) {
            lexical(&real_parent.join(name))?;
        }
    }
    if follow_final {
        if let Ok(real) = fs::canonicalize(p) {
            lexical(&real)?;
        }
    }
    let md = if follow_final {
        fs::metadata(p)
    } else {
        fs::symlink_metadata(p)
    };
    if let Ok(md) = md {
        if is_self_binary(&md) {
            return Err(PathError::Protected("the helper's own binary"));
        }
    }
    Ok(())
}

/// Parent of a validated path plus the validated file name; `/` has none.
pub fn split(p: &Path) -> Option<(&Path, &std::ffi::OsStr)> {
    Some((p.parent()?, p.file_name()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_rules() {
        for ok in ["/", "/a", "/a/b.c", "/a b/ü"] {
            assert_eq!(validate(Path::new(ok)), Ok(()), "{ok}");
        }
        for (bad, why) in [
            ("", PathError::Empty),
            ("a/b", PathError::NotAbsolute),
            ("./a", PathError::NotAbsolute),
            ("/a/../b", PathError::NotNormalised),
            ("/a/./b", PathError::NotNormalised),
            ("/a//b", PathError::NotNormalised),
            ("/a/", PathError::NotNormalised),
            ("//a", PathError::NotNormalised),
            ("/a\0b", PathError::Nul),
        ] {
            assert_eq!(validate(Path::new(bad)), Err(why), "{bad:?}");
        }
        let long = format!("/{}", "a".repeat(256));
        assert_eq!(validate(Path::new(&long)), Err(PathError::NameTooLong));
        let long = format!("/{}", "a/".repeat(2100));
        assert!(validate(Path::new(long.trim_end_matches('/'))).is_err());
    }

    #[test]
    fn names() {
        assert!(validate_name("ok".as_ref()).is_ok());
        for bad in ["", ".", "..", "a/b", "a\0"] {
            assert!(validate_name(bad.as_ref()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn own_process_entries_are_refused() {
        for p in ["/proc/self", "/proc/self/exe", "/proc/thread-self/fd/1"] {
            assert!(matches!(
                check(Path::new(p), false),
                Err(PathError::Protected(_))
            ));
        }
        let own = format!("/proc/{}/mem", std::process::id());
        assert!(matches!(
            check(Path::new(&own), false),
            Err(PathError::Protected(_))
        ));
        // Other pids and /proc itself are fine.
        assert!(check(Path::new("/proc"), false).is_ok());
        assert!(check(Path::new("/proc/1"), false).is_ok());
    }

    #[test]
    fn own_binary_is_refused_directly_via_symlink_and_hardlink() {
        let exe = fs::read_link("/proc/self/exe").unwrap();
        assert!(matches!(check(&exe, false), Err(PathError::Protected(_))));
        let dir = std::env::temp_dir().join(format!("tg-pathcheck-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let link = dir.join("sym");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&exe, &link).unwrap();
        // Following the link reaches the binary, the link itself is just a link.
        assert!(matches!(check(&link, true), Err(PathError::Protected(_))));
        assert!(check(&link, false).is_ok());
        let hard = dir.join("hard");
        let _ = fs::remove_file(&hard);
        if fs::hard_link(&exe, &hard).is_ok() {
            assert!(matches!(check(&hard, false), Err(PathError::Protected(_))));
        }
        // A symlinked directory pointing at /proc/self is refused for entries below it.
        let ps = dir.join("ps");
        let _ = fs::remove_file(&ps);
        std::os::unix::fs::symlink("/proc/self", &ps).unwrap();
        assert!(matches!(
            check(&ps.join("exe"), false),
            Err(PathError::Protected(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }
}
