//! Free/total space of the file system holding a folder, for the pane header
//! ("7.7 GB of 47 GB free"). Uses `statvfs` through the safe `rustix` wrapper.

use std::io;
use std::path::Path;

/// Space of the file system containing `path`, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpace {
    /// Available to unprivileged users (what `df` shows as "Avail").
    pub free: u64,
    pub total: u64,
}

pub fn disk_space(path: &Path) -> io::Result<DiskSpace> {
    let st = rustix::fs::statvfs(path)?;
    let unit = if st.f_frsize > 0 {
        st.f_frsize
    } else {
        st.f_bsize
    };
    Ok(DiskSpace {
        free: st.f_bavail.saturating_mul(unit),
        total: st.f_blocks.saturating_mul(unit),
    })
}

/// `512 B`, `7.7 GB`, `47 GB`: powers of 1024 like `df -h`, one decimal below 10.
pub fn format_space(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1023.5 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if v < 9.95 {
        format!("{v:.1} {}", UNITS[unit])
    } else {
        format!("{v:.0} {}", UNITS[unit])
    }
}

/// `7.7 GB of 47 GB free`.
pub fn free_text(s: DiskSpace) -> String {
    format!("{} of {} free", format_space(s.free), format_space(s.total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_df() {
        assert_eq!(format_space(0), "0 B");
        assert_eq!(format_space(1023), "1023 B");
        assert_eq!(format_space(1024), "1.0 KB");
        assert_eq!(format_space(8_250_000_000), "7.7 GB");
        assert_eq!(format_space(47 * 1024 * 1024 * 1024), "47 GB");
        assert_eq!(format_space(1024 * 1024 * 1024 * 1024 * 2), "2.0 TB");
        // never "1024 MB"
        assert_eq!(format_space(1024 * 1024 * 1024 - 1), "1.0 GB");
        assert_eq!(
            free_text(DiskSpace {
                free: 8_250_000_000,
                total: 47 * 1024 * 1024 * 1024
            }),
            "7.7 GB of 47 GB free"
        );
    }

    #[test]
    fn reads_the_real_file_system() {
        let s = disk_space(&std::env::temp_dir()).unwrap();
        assert!(s.total > 0);
        assert!(s.free <= s.total);
        assert!(disk_space(Path::new("/nonexistent/x")).is_err());
    }
}
