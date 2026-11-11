//! Quick-location buttons above each pane: `/`, the home folder and the mounted
//! removable media / extra drives. Parsing is separate from reading
//! `/proc/self/mountinfo` so it can be tested with fixed text.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationKind {
    Root,
    Home,
    Mount,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub label: String,
    pub path: PathBuf,
    pub kind: LocationKind,
}

/// One line of `/proc/self/mountinfo` reduced to what we need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub mount_point: PathBuf,
    pub fstype: String,
    pub source: String,
}

/// `\040` style octal escapes used for spaces etc. in mountinfo paths.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse the text of `/proc/self/mountinfo`. Lines that do not parse are skipped.
pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|line| {
            let (head, tail) = line.split_once(" - ")?;
            let mount_point = head.split_whitespace().nth(4)?;
            let mut t = tail.split_whitespace();
            let fstype = t.next()?.to_string();
            let source = t.next().unwrap_or("").to_string();
            Some(MountEntry {
                mount_point: PathBuf::from(unescape(mount_point)),
                fstype,
                source,
            })
        })
        .collect()
}

const PSEUDO_FS: &[&str] = &[
    "proc",
    "sysfs",
    "tmpfs",
    "devtmpfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "securityfs",
    "debugfs",
    "tracefs",
    "configfs",
    "fusectl",
    "pstore",
    "bpf",
    "mqueue",
    "hugetlbfs",
    "autofs",
    "overlay",
    "squashfs",
    "binfmt_misc",
    "efivarfs",
    "ramfs",
    "nsfs",
    "rpc_pipefs",
];

/// Folders under which desktops mount removable media and extra drives.
const MOUNT_ROOTS: &[&str] = &["/media", "/run/media", "/mnt"];

/// A mount worth a quick button: a real file system below one of [`MOUNT_ROOTS`].
pub fn is_user_mount(m: &MountEntry) -> bool {
    !PSEUDO_FS.contains(&m.fstype.as_str())
        && MOUNT_ROOTS
            .iter()
            .any(|r| m.mount_point.starts_with(r) && m.mount_point != Path::new(r))
}

/// Buttons in display order: `/`, home, then the user mounts (sorted by path).
pub fn locations(home: Option<&Path>, mounts: &[MountEntry]) -> Vec<Location> {
    let mut out = vec![Location {
        label: "/".into(),
        path: "/".into(),
        kind: LocationKind::Root,
    }];
    if let Some(h) = home {
        out.push(Location {
            label: "~".into(),
            path: h.to_path_buf(),
            kind: LocationKind::Home,
        });
    }
    let mut user: Vec<&MountEntry> = mounts.iter().filter(|m| is_user_mount(m)).collect();
    user.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
    user.dedup_by(|a, b| a.mount_point == b.mount_point);
    for m in user {
        let label = m.mount_point.file_name().map_or_else(
            || m.mount_point.display().to_string(),
            |n| n.to_string_lossy().into(),
        );
        out.push(Location {
            label,
            path: m.mount_point.clone(),
            kind: LocationKind::Mount,
        });
    }
    out
}

/// Read the live mount table.
pub fn current_locations(home: Option<&Path>) -> Vec<Location> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    locations(home, &parse_mountinfo(&text))
}

/// Index of the button that contains `dir`: the deepest matching location, the
/// root button only when nothing else matches.
pub fn current_location(locs: &[Location], dir: &Path) -> Option<usize> {
    locs.iter()
        .enumerate()
        .filter(|(_, l)| dir.starts_with(&l.path))
        .max_by_key(|(_, l)| l.path.components().count())
        .map(|(i, _)| i)
}

/// Shorten `path` to at most `max` characters for display: when too long it
/// becomes `...` followed by the tail, cut at a folder boundary when possible.
pub fn shorten_path(path: &str, max: usize) -> String {
    let n = path.chars().count();
    if n <= max || max <= 3 {
        return path.to_string();
    }
    let keep = max - 3;
    let tail: String = path.chars().skip(n - keep).collect();
    // prefer starting at a '/' so whole folder names are shown
    let tail = match tail.find('/') {
        Some(i) if i + 1 < tail.len() => tail[i..].to_string(),
        _ => tail,
    };
    format!("...{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
23 22 0:5 / /proc rw - proc proc rw
30 22 8:17 / /media/user/USB\\040STICK rw - vfat /dev/sdb1 rw
31 22 0:40 / /run/media/user/BACKUP rw - exfat /dev/sdc1 rw
32 22 0:41 / /mnt rw - ext4 /dev/sdd1 rw
33 22 0:42 / /mnt/data rw - ext4 /dev/sdd2 rw
34 22 0:43 / /media/user/ram rw - tmpfs tmpfs rw
garbage line
";

    #[test]
    fn parses_mountinfo_including_escapes() {
        let m = parse_mountinfo(INFO);
        assert_eq!(m.len(), 7);
        assert_eq!(m[2].mount_point, PathBuf::from("/media/user/USB STICK"));
        assert_eq!(m[2].fstype, "vfat");
        assert_eq!(m[2].source, "/dev/sdb1");
    }

    #[test]
    fn builds_root_home_and_mount_buttons() {
        let l = locations(Some(Path::new("/home/u")), &parse_mountinfo(INFO));
        let labels: Vec<_> = l.iter().map(|x| x.label.as_str()).collect();
        // /mnt itself and the tmpfs are not shown
        assert_eq!(labels, ["/", "~", "USB STICK", "data", "BACKUP"]);
        assert_eq!(l[0].kind, LocationKind::Root);
        assert_eq!(l[1].path, PathBuf::from("/home/u"));
        assert_eq!(l[2].path, PathBuf::from("/media/user/USB STICK"));
        let no_home = locations(None, &[]);
        assert_eq!(no_home.len(), 1);
    }

    #[test]
    fn highlights_the_deepest_containing_location() {
        let l = locations(Some(Path::new("/home/u")), &parse_mountinfo(INFO));
        assert_eq!(current_location(&l, Path::new("/home/u/docs")), Some(1));
        assert_eq!(current_location(&l, Path::new("/etc")), Some(0));
        let usb = l.iter().position(|x| x.label == "USB STICK");
        assert_eq!(
            current_location(&l, Path::new("/media/user/USB STICK/a")),
            usb
        );
        assert_eq!(current_location(&[], Path::new("/")), None);
    }

    #[test]
    fn shortens_long_paths_with_dots() {
        assert_eq!(shorten_path("/home/u", 20), "/home/u");
        let s = shorten_path("/home/user/projects/turtlegit/crates/ui", 24);
        assert!(s.starts_with("..."), "{s}");
        assert!(s.ends_with("/crates/ui"), "{s}");
        assert!(s.chars().count() <= 24, "{s}");
        // no separator inside the tail: plain cut
        assert_eq!(shorten_path("abcdefghijklmnop", 8), "...lmnop");
        assert_eq!(shorten_path("abc", 2), "abc");
    }
}
