//! Archives: list, extract and create.
//!
//! Built in (pure Rust, no external program): zip, 7z (LZMA/LZMA2/BCJ; archives with other
//! methods or passwords need 7-Zip), tar, tar.gz and gz. RAR and the less common tar compressions
//! (bz2, xz, zst) go through programs installed on the system (`7z`/`7zz`/`7za`, `unrar`, `tar`):
//! the only complete RAR decoder is under a licence that cannot be combined with this program's,
//! so it is not linked in. [`Tools::detect`] finds those programs; the settings page shows what was
//! found.
//!
//! Entry names are checked before anything is written: absolute paths, `..` and links that point
//! outside the destination are refused (reported as skipped), never followed.

mod external;
mod native;
pub mod view;

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

/// A format this module can read (and for some, write).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchiveKind {
    Zip,
    SevenZ,
    Tar,
    TarGz,
    /// A single file compressed with gzip.
    Gz,
    Rar,
    TarBz2,
    TarXz,
    TarZst,
}

impl ArchiveKind {
    pub fn label(self) -> &'static str {
        match self {
            ArchiveKind::Zip => "zip",
            ArchiveKind::SevenZ => "7z",
            ArchiveKind::Tar => "tar",
            ArchiveKind::TarGz => "tar.gz",
            ArchiveKind::Gz => "gz",
            ArchiveKind::Rar => "rar",
            ArchiveKind::TarBz2 => "tar.bz2",
            ArchiveKind::TarXz => "tar.xz",
            ArchiveKind::TarZst => "tar.zst",
        }
    }

    /// Formats [`create`] can write.
    pub const CREATABLE: [ArchiveKind; 5] = [
        ArchiveKind::Zip,
        ArchiveKind::SevenZ,
        ArchiveKind::TarGz,
        ArchiveKind::Tar,
        ArchiveKind::Gz,
    ];

    /// The file name extension (without the dot) new archives get.
    pub fn extension(self) -> &'static str {
        self.label()
    }

    /// Whether this format is handled without any external program.
    pub fn is_builtin(self) -> bool {
        matches!(
            self,
            ArchiveKind::Zip
                | ArchiveKind::SevenZ
                | ArchiveKind::Tar
                | ArchiveKind::TarGz
                | ArchiveKind::Gz
        )
    }
}

/// The archive type of a file, from its name (the magic bytes settle ambiguous names).
pub fn detect(path: &Path) -> Option<ArchiveKind> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    let ends = |exts: &[&str]| exts.iter().any(|e| name.ends_with(e));
    let by_name = if ends(&[".tar.gz", ".tgz"]) {
        ArchiveKind::TarGz
    } else if ends(&[".tar.bz2", ".tbz2", ".tbz"]) {
        ArchiveKind::TarBz2
    } else if ends(&[".tar.xz", ".txz"]) {
        ArchiveKind::TarXz
    } else if ends(&[".tar.zst", ".tzst"]) {
        ArchiveKind::TarZst
    } else if ends(&[".tar"]) {
        ArchiveKind::Tar
    } else if ends(&[".gz"]) {
        ArchiveKind::Gz
    } else if ends(&[".zip", ".jar", ".war", ".apk", ".cbz", ".epub"]) {
        ArchiveKind::Zip
    } else if ends(&[".7z"]) {
        ArchiveKind::SevenZ
    } else if ends(&[".rar", ".cbr"]) {
        ArchiveKind::Rar
    } else {
        return None;
    };
    // a ".gz" that holds a tar stream is a tar.gz whatever its name says
    if by_name == ArchiveKind::Gz && gz_holds_tar(path) {
        return Some(ArchiveKind::TarGz);
    }
    Some(by_name)
}

fn gz_holds_tar(path: &Path) -> bool {
    use std::io::Read;
    let Ok(f) = std::fs::File::open(path) else {
        return false;
    };
    let mut dec = flate2::read::GzDecoder::new(f);
    let mut head = [0u8; 512];
    let mut n = 0;
    while n < head.len() {
        match dec.read(&mut head[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    n == 512 && &head[257..262] == b"ustar"
}

/// How hard new archives are compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Level {
    /// Keep the data as it is (fastest, largest).
    Store,
    Fast,
    #[default]
    Normal,
    Best,
}

impl Level {
    pub const ALL: [Level; 4] = [Level::Store, Level::Fast, Level::Normal, Level::Best];

    pub fn label(self) -> &'static str {
        match self {
            Level::Store => "Store (no compression)",
            Level::Fast => "Fast",
            Level::Normal => "Normal",
            Level::Best => "Best (slowest)",
        }
    }

    pub(crate) fn gzip(self) -> flate2::Compression {
        match self {
            Level::Store => flate2::Compression::none(),
            Level::Fast => flate2::Compression::fast(),
            Level::Normal => flate2::Compression::default(),
            Level::Best => flate2::Compression::best(),
        }
    }

    /// Deflate level for zip (`None` = the library default).
    pub(crate) fn deflate_level(self) -> Option<i64> {
        match self {
            Level::Store | Level::Normal => None,
            Level::Fast => Some(1),
            Level::Best => Some(9),
        }
    }

    pub(crate) fn lzma_preset(self) -> u32 {
        match self {
            Level::Store | Level::Normal => 6,
            Level::Fast => 1,
            Level::Best => 9,
        }
    }
}

impl ArchiveKind {
    /// Whether a compression level means anything for this format (plain tar does not compress).
    pub fn has_levels(self) -> bool {
        !matches!(self, ArchiveKind::Tar)
    }
}

/// One item of an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Path inside the archive, `/` separated, no leading `./`.
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    /// Seconds since the epoch, when the archive records one.
    pub mtime: Option<i64>,
}

#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("{0}")]
    Failed(String),
    /// A method or feature the built-in reader does not have (7-Zip may).
    #[error("Not supported without 7-Zip: {0}")]
    Unsupported(String),
    #[error("The archive is password protected (passwords are not supported yet)")]
    Encrypted,
    #[error("{what} needs {tool}, which was not found. Install it, or set its path in Settings > Archive tools")]
    MissingTool { what: String, tool: &'static str },
    #[error("Cancelled")]
    Cancelled,
}

impl ArchiveError {
    pub(crate) fn io(context: &str, e: impl std::fmt::Display) -> Self {
        ArchiveError::Failed(format!("{context}: {e}"))
    }
}

pub type Result<T> = std::result::Result<T, ArchiveError>;

/// Programs found on the system.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tools {
    /// `7zz`, `7z`, `7za` or `7zr`.
    pub sevenz: Option<PathBuf>,
    pub unrar: Option<PathBuf>,
    /// GNU or BSD `tar` (for tar.bz2, tar.xz, tar.zst).
    pub tar: Option<PathBuf>,
}

/// Paths the user typed in the settings (empty = search the PATH).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPaths {
    pub sevenz: String,
    pub unrar: String,
}

/// The first of `names` that is an executable file in one of the `path_var` folders.
pub fn find_in_path(names: &[&str], path_var: &OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    for name in names {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join(name);
            let ok = std::fs::metadata(&candidate)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
            if ok {
                return Some(candidate);
            }
        }
    }
    None
}

impl Tools {
    /// Search `path_var` (normally `$PATH`); a non-empty override that is an executable file wins.
    pub fn detect_in(overrides: &ToolPaths, path_var: &OsStr) -> Tools {
        let pick = |custom: &str, names: &[&str]| {
            let custom = custom.trim();
            if !custom.is_empty() {
                let p = PathBuf::from(custom);
                if p.is_file() {
                    return Some(p);
                }
            }
            find_in_path(names, path_var)
        };
        Tools {
            sevenz: pick(&overrides.sevenz, &["7zz", "7z", "7za", "7zr"]),
            unrar: pick(&overrides.unrar, &["unrar", "unrar-nonfree", "rar"]),
            tar: find_in_path(&["tar", "bsdtar"], path_var),
        }
    }

    pub fn detect(overrides: &ToolPaths) -> Tools {
        let path = std::env::var_os("PATH").unwrap_or_default();
        Self::detect_in(overrides, &path)
    }

    /// Whether `kind` can be read with what is available.
    pub fn can_read(&self, kind: ArchiveKind) -> bool {
        match kind {
            k if k.is_builtin() => true,
            ArchiveKind::Rar => self.unrar.is_some() || self.sevenz.is_some(),
            _ => self.tar.is_some(),
        }
    }
}

/// Which entries to extract: none given = everything; a folder includes what is under it.
#[derive(Debug, Clone, Default)]
pub struct Selection(Vec<String>);

impl Selection {
    pub fn new(paths: &[String]) -> Self {
        Selection(
            paths
                .iter()
                .map(|p| p.trim_matches('/').to_string())
                .filter(|p| !p.is_empty())
                .collect(),
        )
    }

    pub fn is_all(&self) -> bool {
        self.0.is_empty()
    }

    pub fn wants(&self, path: &str) -> bool {
        self.0.is_empty()
            || self.0.iter().any(|s| {
                path == s
                    || path
                        .strip_prefix(s.as_str())
                        .is_some_and(|r| r.starts_with('/'))
            })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtractSummary {
    pub files: usize,
    /// Left alone: existing files (no overwrite) and refused names or links.
    pub skipped: usize,
}

/// What [`extract`] needs besides the archive.
pub struct ExtractOptions<'a> {
    pub overwrite: bool,
    pub tools: &'a Tools,
    pub cancel: &'a dyn Fn() -> bool,
}

// ------------------------------------------------------------ path rules ---

/// A safe relative path for an archive entry name, `None` for names that would escape the
/// destination (absolute, `..`) or are empty. Backslashes count as separators.
pub fn safe_rel(name: &str) -> Option<PathBuf> {
    let name = name.replace('\\', "/");
    let mut out = PathBuf::new();
    for c in Path::new(&name).components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// The listing form of an entry name: `/` separated, no `./`, no trailing slash.
pub(crate) fn clean_name(name: &str) -> String {
    let n = name.replace('\\', "/");
    let n = n.trim_start_matches("./").trim_matches('/');
    n.to_string()
}

/// Whether a link at `entry` (relative to the destination) pointing to `target` stays inside it.
pub fn link_is_safe(entry: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let mut depth = entry.components().count() as isize - 1; // folders above the link
    for c in target.components() {
        match c {
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            Component::CurDir => {}
            _ => return false,
        }
    }
    true
}

/// Whether a folder on the way from `dest` to `rel` is a symbolic link (writing through it could
/// leave the destination).
pub(crate) fn passes_symlink(dest: &Path, rel: &Path) -> bool {
    let mut cur = dest.to_path_buf();
    let parts: Vec<_> = rel.components().collect();
    for c in parts.iter().take(parts.len().saturating_sub(1)) {
        cur.push(c);
        if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

pub(crate) fn civil_to_unix(y: i64, m: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    // days from civil (Howard Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + h * 3600 + mi * 60 + s
}

/// `(year, month, day, hour, minute, second)` of a Unix time (UTC).
pub(crate) fn unix_to_civil(t: i64) -> (i64, i64, i64, i64, i64, i64) {
    let (days, rem) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

// --------------------------------------------------------------- naming ---

/// The folder name for unpacking `archive`: its name without the archive extension
/// (`a.tar.gz` -> `a`, `photos.zip` -> `photos`); the full name when it has none.
pub fn extract_folder_name(archive: &Path) -> String {
    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = name.to_lowercase();
    for ext in [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".tbz2", ".tbz", ".txz", ".tzst",
        ".zip", ".jar", ".war", ".apk", ".cbz", ".epub", ".7z", ".rar", ".cbr", ".tar", ".gz",
    ] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return name[..name.len() - ext.len()].to_string();
        }
    }
    name
}

/// A name to suggest for an archive of `sources`: the one item's own name (without the extension
/// of a file), or the name of the folder the several items are in.
pub fn default_pack_name(sources: &[PathBuf]) -> String {
    let stem_or_name = |p: &Path| {
        let is_file = std::fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_dir());
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
        match (is_file, name) {
            (true, Some(n)) => match n.rfind('.') {
                Some(i) if i > 0 => n[..i].to_string(),
                _ => n,
            },
            (_, Some(n)) => n,
            _ => String::new(),
        }
    };
    match sources {
        [one] => stem_or_name(one),
        [first, ..] => first
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "archive".to_string()),
        [] => "archive".to_string(),
    }
}

/// The file name for a new archive: `name` plus the format's extension (not doubled).
pub fn pack_file_name(name: &str, kind: ArchiveKind) -> String {
    let name = name.trim();
    let ext = format!(".{}", kind.extension());
    if name.to_lowercase().ends_with(&ext) {
        name.to_string()
    } else {
        format!("{name}{ext}")
    }
}

/// A short report of what can be opened: the built-in formats and the programs found.
pub fn tools_report(tools: &Tools) -> String {
    let line = |label: &str, p: &Option<PathBuf>, hint: &str| match p {
        Some(p) => format!("{label:<8}found: {}\n", p.display()),
        None => format!("{label:<8}not found. {hint}\n"),
    };
    let mut out = String::from("Built in: zip, 7z (LZMA / LZMA2), tar, tar.gz, gz\n\n");
    out.push_str(&line(
        "7-Zip",
        &tools.sevenz,
        "Install the package \"7zip\" (Debian, Ubuntu) or \"p7zip\" (Fedora, Arch).",
    ));
    out.push_str(&line(
        "unrar",
        &tools.unrar,
        "Install \"unrar\" (optional when 7-Zip is there).",
    ));
    out.push_str(&line("tar", &tools.tar, "Install \"tar\"."));
    out.push('\n');
    out.push_str(if tools.can_read(ArchiveKind::Rar) {
        "RAR archives: can be opened and extracted.\n"
    } else {
        "RAR archives: cannot be opened until unrar or 7-Zip is installed.\n"
    });
    out.push_str(if tools.can_read(ArchiveKind::TarXz) {
        "tar.bz2 / tar.xz / tar.zst: can be opened.\n"
    } else {
        "tar.bz2 / tar.xz / tar.zst: need tar.\n"
    });
    out
}

// ------------------------------------------------------------- dispatch ---

/// The entries of an archive, sorted by path.
pub fn list(path: &Path, kind: ArchiveKind, tools: &Tools) -> Result<Vec<ArchiveEntry>> {
    let mut entries = match kind {
        ArchiveKind::Zip => native::list_zip(path)?,
        ArchiveKind::Tar => native::list_tar(path, false)?,
        ArchiveKind::TarGz => native::list_tar(path, true)?,
        ArchiveKind::Gz => native::list_gz(path)?,
        ArchiveKind::SevenZ => match native::list_7z(path) {
            Ok(e) => e,
            Err(e) if tools.sevenz.is_some() && native::is_unsupported_7z(&e) => {
                external::list_7z(path, tools)?
            }
            Err(e) => return Err(e),
        },
        ArchiveKind::Rar => external::list_rar(path, tools)?,
        ArchiveKind::TarBz2 | ArchiveKind::TarXz | ArchiveKind::TarZst => {
            external::list_tar(path, tools)?
        }
    };
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

/// Extract `selection` of the archive into `dest` (created when missing).
pub fn extract(
    path: &Path,
    kind: ArchiveKind,
    dest: &Path,
    selection: &Selection,
    opts: &ExtractOptions<'_>,
    on_entry: &mut dyn FnMut(&str),
) -> Result<ExtractSummary> {
    std::fs::create_dir_all(dest).map_err(|e| ArchiveError::io("Cannot create the folder", e))?;
    match kind {
        ArchiveKind::Zip => native::extract_zip(path, dest, selection, opts, on_entry),
        ArchiveKind::Tar => native::extract_tar(path, false, dest, selection, opts, on_entry),
        ArchiveKind::TarGz => native::extract_tar(path, true, dest, selection, opts, on_entry),
        ArchiveKind::Gz => native::extract_gz(path, dest, selection, opts, on_entry),
        ArchiveKind::SevenZ => match native::extract_7z(path, dest, selection, opts, on_entry) {
            Err(e) if opts.tools.sevenz.is_some() && native::is_unsupported_7z(&e) => {
                external::extract_7z(path, dest, selection, opts, on_entry)
            }
            r => r,
        },
        ArchiveKind::Rar => external::extract_rar(path, dest, selection, opts, on_entry),
        ArchiveKind::TarBz2 | ArchiveKind::TarXz | ArchiveKind::TarZst => {
            external::extract_tar(path, dest, selection, opts, on_entry)
        }
    }
}

/// Make an archive of `sources` (files and folders; names inside start at their own name).
/// `out` is never included in itself. Returns the number of files stored.
pub fn create(
    kind: ArchiveKind,
    sources: &[PathBuf],
    out: &Path,
    cancel: &dyn Fn() -> bool,
    on_entry: &mut dyn FnMut(&str),
) -> Result<usize> {
    create_with_level(kind, Level::Normal, sources, out, cancel, on_entry)
}

/// [`create`] with a compression `level` (ignored by formats without one).
pub fn create_with_level(
    kind: ArchiveKind,
    level: Level,
    sources: &[PathBuf],
    out: &Path,
    cancel: &dyn Fn() -> bool,
    on_entry: &mut dyn FnMut(&str),
) -> Result<usize> {
    let mut last = String::new();
    create_progress(kind, level, sources, out, cancel, &mut |p| {
        if p.name != last {
            last.clone_from(&p.name);
            on_entry(&p.name);
        }
    })
}

/// Where a pack operation stands: the entry being stored and the whole job, in bytes of file
/// content (folders and links count as zero bytes).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackProgress {
    /// Name inside the archive of the entry being stored.
    pub name: String,
    pub file_done: u64,
    pub file_size: u64,
    pub total_done: u64,
    pub total_size: u64,
    /// Files and links stored so far / in the whole job.
    pub files_done: usize,
    pub files_total: usize,
}

/// Counts the bytes stored and reports every step to a callback.
pub(crate) struct Tracker<'a> {
    cb: &'a mut dyn FnMut(&PackProgress),
    p: PackProgress,
}

impl<'a> Tracker<'a> {
    pub(crate) fn new(
        items: &[(PathBuf, String, bool)],
        cb: &'a mut dyn FnMut(&PackProgress),
    ) -> Self {
        let mut p = PackProgress::default();
        for (path, _, is_dir) in items {
            if *is_dir {
                continue;
            }
            p.files_total += 1;
            if let Ok(md) = std::fs::symlink_metadata(path) {
                if md.file_type().is_file() {
                    p.total_size += md.len();
                }
            }
        }
        Self { cb, p }
    }

    /// An entry starts; `size` is the content that will be read for it.
    pub(crate) fn start(&mut self, name: &str, size: u64) {
        self.p.name = name.to_string();
        self.p.file_done = 0;
        self.p.file_size = size;
        (self.cb)(&self.p);
    }

    pub(crate) fn advance(&mut self, n: u64) {
        self.p.file_done += n;
        self.p.total_done += n;
        (self.cb)(&self.p);
    }

    /// A file or link is stored.
    pub(crate) fn file_done(&mut self) {
        self.p.files_done += 1;
        (self.cb)(&self.p);
    }
}

/// A reader that reports what passes through it to a [`Tracker`].
pub(crate) struct CountRead<'t, 'a, R> {
    pub(crate) inner: R,
    pub(crate) tracker: &'t mut Tracker<'a>,
}

impl<R: std::io::Read> std::io::Read for CountRead<'_, '_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.tracker.advance(n as u64);
        Ok(n)
    }
}

/// [`create_with_level`] with byte-accurate progress for the entry and for the whole job.
pub fn create_progress(
    kind: ArchiveKind,
    level: Level,
    sources: &[PathBuf],
    out: &Path,
    cancel: &dyn Fn() -> bool,
    on_entry: &mut dyn FnMut(&PackProgress),
) -> Result<usize> {
    if !ArchiveKind::CREATABLE.contains(&kind) {
        return Err(ArchiveError::Failed(format!(
            "Cannot create {} archives",
            kind.label()
        )));
    }
    if sources.is_empty() {
        return Err(ArchiveError::Failed("Nothing to pack".into()));
    }
    let result = match kind {
        ArchiveKind::Zip => native::create_zip(sources, out, level, cancel, on_entry),
        ArchiveKind::SevenZ => native::create_7z(sources, out, level, cancel, on_entry),
        ArchiveKind::Tar => native::create_tar(sources, out, false, level, cancel, on_entry),
        ArchiveKind::TarGz => native::create_tar(sources, out, true, level, cancel, on_entry),
        ArchiveKind::Gz => native::create_gz(sources, out, level, cancel, on_entry),
        _ => unreachable!("checked above"),
    };
    if result.is_err() {
        // never leave half an archive behind
        let _ = std::fs::remove_file(out);
    }
    result
}

/// The files and folders to store for `sources`: `(path on disk, name inside, is dir)`, folders
/// before their content, `out` left out, links kept as links.
pub(crate) fn walk_sources(sources: &[PathBuf], out: &Path) -> Vec<(PathBuf, String, bool)> {
    fn visit(path: &Path, name: String, out: &Path, acc: &mut Vec<(PathBuf, String, bool)>) {
        if path == out {
            return;
        }
        let Ok(md) = std::fs::symlink_metadata(path) else {
            return;
        };
        if md.file_type().is_dir() {
            acc.push((path.to_path_buf(), name.clone(), true));
            let mut kids: Vec<_> = std::fs::read_dir(path)
                .map(|rd| rd.flatten().map(|e| e.file_name()).collect())
                .unwrap_or_default();
            kids.sort();
            for k in kids {
                visit(
                    &path.join(&k),
                    format!("{name}/{}", k.to_string_lossy()),
                    out,
                    acc,
                );
            }
        } else {
            acc.push((path.to_path_buf(), name, false));
        }
    }
    let mut acc = Vec::new();
    for s in sources {
        if let Some(n) = s.file_name() {
            visit(s, n.to_string_lossy().into_owned(), out, &mut acc);
        }
    }
    acc
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod time_tests {
    use super::*;

    #[test]
    fn civil_conversions_round_trip() {
        for t in [0i64, 86_399, 1_700_000_000, 951_782_400, 4_102_444_800] {
            let (y, m, d, h, mi, s) = unix_to_civil(t);
            assert_eq!(civil_to_unix(y, m, d, h, mi, s), t, "{t}");
        }
        assert_eq!(unix_to_civil(1_700_000_000), (2023, 11, 14, 22, 13, 20));
    }
}
