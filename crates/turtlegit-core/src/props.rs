//! Pure logic behind the fallback Properties dialog: permission bits <->
//! checkbox grid / octal text, what to apply, directory size walking and
//! size/time formatting.

use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Checkbox indices: 0..9 are `class * 3 + perm` (class: user, group, other;
/// perm: read, write, execute), then these three.
pub const SETUID: usize = 9;
pub const SETGID: usize = 10;
pub const STICKY: usize = 11;
pub const BIT_COUNT: usize = 12;

/// Mode mask of checkbox `index` (0..12).
pub fn bit_mask(index: usize) -> u32 {
    match index {
        0..=8 => 0o400 >> index,
        SETUID => 0o4000,
        SETGID => 0o2000,
        STICKY => 0o1000,
        _ => 0,
    }
}

/// All twelve checkbox states for a mode.
pub fn mode_to_bits(mode: u32) -> [bool; BIT_COUNT] {
    std::array::from_fn(|i| mode & bit_mask(i) != 0)
}

pub fn bits_to_mode(bits: &[bool]) -> u32 {
    bits.iter()
        .take(BIT_COUNT)
        .enumerate()
        .filter(|(_, on)| **on)
        .fold(0, |m, (i, _)| m | bit_mask(i))
}

pub fn set_bit(mode: u32, index: usize, on: bool) -> u32 {
    if on {
        mode | bit_mask(index)
    } else {
        mode & !bit_mask(index)
    }
}

/// Octal text: three digits, four when a special bit is set.
pub fn mode_to_octal(mode: u32) -> String {
    let m = mode & 0o7777;
    if m > 0o777 {
        format!("{m:04o}")
    } else {
        format!("{m:03o}")
    }
}

/// Parse 1 to 4 octal digits (at most `7777`).
pub fn parse_octal(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    u32::from_str_radix(s, 8).ok()
}

/// What Apply has to do, computed from the original and edited values.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApplyPlan {
    pub mode: Option<u32>,
    pub user: Option<String>,
    pub group: Option<String>,
}

impl ApplyPlan {
    pub fn is_empty(&self) -> bool {
        self.mode.is_none() && self.user.is_none() && self.group.is_none()
    }
}

/// Only changed fields are applied; `recursive` forces every field the user
/// has set (mode always, owner/group when not empty) onto the whole tree.
pub fn plan_apply(
    orig_mode: u32,
    new_mode: u32,
    orig_user: &str,
    new_user: &str,
    orig_group: &str,
    new_group: &str,
    recursive: bool,
) -> ApplyPlan {
    let pick = |orig: &str, new: &str| {
        let new = new.trim();
        ((new != orig || recursive) && !new.is_empty()).then(|| new.to_string())
    };
    ApplyPlan {
        mode: (new_mode & 0o7777 != orig_mode & 0o7777 || recursive).then_some(new_mode & 0o7777),
        user: pick(orig_user, new_user),
        group: pick(orig_group, new_group),
    }
}

/// Totals of a directory walk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirTotals {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
}

/// Walk `root` without following symlinks, counting like Dolphin (KIO) so both agree:
/// * a file with several hard links is counted once (by device and inode),
/// * every folder's own size (the directory entry, usually 4 KiB), the root's included, is
///   added to the bytes,
/// * a symlink to a folder counts as a (not entered) subfolder, any other symlink as a file;
///   symlinks add no bytes.
///
/// `progress` is called regularly with the running totals; the walk stops early (returning the
/// partial totals) when `cancelled` fires. Unreadable entries are skipped.
pub fn dir_size(
    root: &Path,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(DirTotals),
) -> DirTotals {
    use std::os::unix::fs::MetadataExt;
    let mut t = DirTotals::default();
    if let Ok(md) = root.symlink_metadata() {
        t.bytes += md.len();
    }
    let mut seen: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
    let mut stack = vec![root.to_path_buf()];
    let mut since_report = 0u32;
    while let Some(dir) = stack.pop() {
        if cancelled() {
            return t;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            let Ok(md) = path.symlink_metadata() else {
                continue;
            };
            if md.is_dir() {
                t.dirs += 1;
                t.bytes += md.len();
                stack.push(path);
            } else if md.file_type().is_symlink() {
                if fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
                    t.dirs += 1;
                } else {
                    t.files += 1;
                }
            } else {
                t.files += 1;
                if md.nlink() <= 1 || seen.insert((md.dev(), md.ino())) {
                    t.bytes += md.len();
                }
            }
            since_report += 1;
            if since_report >= 500 {
                since_report = 0;
                if cancelled() {
                    return t;
                }
                progress(t);
            }
        }
    }
    progress(t);
    t
}

/// `1.5 MiB`, `812 B`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

/// `1.5 MiB (1,572,864 bytes)`.
pub fn format_size_long(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let digits = bytes.to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{} ({grouped} bytes)", format_size(bytes))
}

/// `YYYY-MM-DD hh:mm:ss UTC`.
pub fn format_time_utc(t: SystemTime) -> String {
    let secs = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    };
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Human type description from metadata.
pub fn kind_label(md: &fs::Metadata) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    let ft = md.file_type();
    if ft.is_symlink() {
        "Symbolic link"
    } else if ft.is_dir() {
        "Directory"
    } else if ft.is_file() {
        "Regular file"
    } else if ft.is_fifo() {
        "Named pipe"
    } else if ft.is_socket() {
        "Socket"
    } else if ft.is_block_device() {
        "Block device"
    } else if ft.is_char_device() {
        "Character device"
    } else {
        "Other"
    }
}

/// Everything the dialog shows about one path.
#[derive(Debug, Clone)]
pub struct PathInfo {
    pub name: String,
    pub full_path: String,
    pub kind: &'static str,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub link_target: Option<String>,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
}

pub fn path_info(path: &Path) -> io::Result<PathInfo> {
    let md = fs::symlink_metadata(path)?;
    let is_symlink = md.file_type().is_symlink();
    Ok(PathInfo {
        name: path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into(),
        ),
        full_path: path.display().to_string(),
        kind: kind_label(&md),
        is_dir: md.is_dir(),
        is_symlink,
        link_target: if is_symlink {
            fs::read_link(path).ok().map(|t| t.display().to_string())
        } else {
            None
        },
        size: md.len(),
        modified: md.modified().ok(),
        created: md.created().ok(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn bit_layout() {
        assert_eq!(bit_mask(0), 0o400);
        assert_eq!(bit_mask(1), 0o200);
        assert_eq!(bit_mask(2), 0o100);
        assert_eq!(bit_mask(3), 0o040);
        assert_eq!(bit_mask(8), 0o001);
        assert_eq!(bit_mask(SETUID), 0o4000);
        assert_eq!(bit_mask(STICKY), 0o1000);
        assert_eq!(bit_mask(99), 0);
    }

    #[test]
    fn mode_bits_roundtrip_all_modes() {
        for mode in 0..=0o7777u32 {
            assert_eq!(bits_to_mode(&mode_to_bits(mode)), mode);
        }
        let b = mode_to_bits(0o754);
        assert_eq!(
            &b[..9],
            &[true, true, true, true, false, true, true, false, false]
        );
    }

    #[test]
    fn set_bit_and_octal() {
        assert_eq!(set_bit(0o644, 2, true), 0o744);
        assert_eq!(set_bit(0o644, 0, false), 0o244);
        assert_eq!(set_bit(0o755, SETGID, true), 0o2755);
        assert_eq!(mode_to_octal(0o644), "644");
        assert_eq!(mode_to_octal(0o4755), "4755");
        assert_eq!(mode_to_octal(0), "000");
    }

    #[test]
    fn octal_parsing() {
        assert_eq!(parse_octal("755"), Some(0o755));
        assert_eq!(parse_octal(" 0644 "), Some(0o644));
        assert_eq!(parse_octal("7777"), Some(0o7777));
        assert_eq!(parse_octal("8"), None);
        assert_eq!(parse_octal("12345"), None);
        assert_eq!(parse_octal(""), None);
        assert_eq!(parse_octal("rwx"), None);
    }

    #[test]
    fn apply_plan_only_changes() {
        let p = plan_apply(0o644, 0o644, "a", "a", "g", "g", false);
        assert!(p.is_empty());
        let p = plan_apply(0o644, 0o755, "a", "b", "g", "g", false);
        assert_eq!(p.mode, Some(0o755));
        assert_eq!(p.user.as_deref(), Some("b"));
        assert_eq!(p.group, None);
        let p = plan_apply(0o644, 0o644, "a", "a", "g", "", true);
        assert_eq!(p.mode, Some(0o644));
        assert_eq!(p.user.as_deref(), Some("a"));
        assert_eq!(p.group, None);
    }

    #[test]
    fn size_formatting() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1.5 KiB");
        assert_eq!(format_size(3 << 30), "3.0 GiB");
        assert_eq!(format_size_long(512), "512 bytes");
        assert_eq!(format_size_long(1_572_864), "1.5 MiB (1,572,864 bytes)");
    }

    #[test]
    fn time_formatting() {
        assert_eq!(format_time_utc(UNIX_EPOCH), "1970-01-01 00:00:00 UTC");
        assert_eq!(
            format_time_utc(UNIX_EPOCH + Duration::from_secs(1_709_164_800 + 3661)),
            "2024-02-29 01:01:01 UTC"
        );
    }

    #[test]
    fn dir_size_counts_like_dolphin_and_cancels() {
        use std::os::unix::fs::MetadataExt;
        let d = std::env::temp_dir().join(format!("tg-props-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("a/b")).unwrap();
        fs::write(d.join("x"), [0u8; 10]).unwrap();
        fs::write(d.join("a/y"), [0u8; 5]).unwrap();
        fs::write(d.join("a/b/z"), [0u8; 1]).unwrap();
        // a second name for x: counted once
        fs::hard_link(d.join("x"), d.join("a/x2")).unwrap();
        // symlink to a folder (a subfolder, not entered) and one to a file (a file, no bytes)
        std::os::unix::fs::symlink(&d, d.join("loop")).unwrap();
        std::os::unix::fs::symlink("x", d.join("lnk")).unwrap();
        let dir_bytes: u64 = [d.clone(), d.join("a"), d.join("a/b")]
            .iter()
            .map(|p| fs::symlink_metadata(p).unwrap().size())
            .sum();
        let mut last = DirTotals::default();
        let t = dir_size(&d, &|| false, &mut |p| last = p);
        assert_eq!(
            t,
            DirTotals {
                bytes: 16 + dir_bytes,
                files: 5, // x, x2 (hard link, size once), y, z, lnk
                dirs: 3   // a, b, loop
            }
        );
        assert_eq!(last, t);
        let c = dir_size(&d, &|| true, &mut |_| {});
        assert_eq!(c.files + c.dirs, 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn path_info_for_symlink() {
        let d = std::env::temp_dir().join(format!("tg-props-info-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("f"), "hi").unwrap();
        std::os::unix::fs::symlink("f", d.join("l")).unwrap();
        let i = path_info(&d.join("l")).unwrap();
        assert!(i.is_symlink);
        assert_eq!(i.link_target.as_deref(), Some("f"));
        assert_eq!(i.kind, "Symbolic link");
        let i = path_info(&d.join("f")).unwrap();
        assert_eq!((i.size, i.kind, i.name.as_str()), (2, "Regular file", "f"));
        let _ = fs::remove_dir_all(&d);
    }
}
