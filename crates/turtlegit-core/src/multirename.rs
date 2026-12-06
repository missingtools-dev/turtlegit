//! Multi-rename: build new names for a set of files from masks, search/replace, case rules and a
//! counter, show conflicts before anything is touched, then rename (two phases, so swaps and
//! chains work) and keep an undo record.
//!
//! Mask tokens (in the name mask and the extension mask):
//! `[N]` name without extension, `[E]` extension, with a range `[N2-5]` (characters 2 to 5),
//! `[N3-]` (from 3), `[N-4]` (first 4), `[N2]` (character 2); `[C]` counter; `[Y]` `[M]` `[D]`
//! `[h]` `[m]` `[s]` parts of the modification time, `[YMD]` as `2026-12-06`, `[hms]` as `153000`.
//! Anything else, also an unknown `[x]`, is kept as typed.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::RegexBuilder;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaseMode {
    #[default]
    Keep,
    Lower,
    Upper,
    /// First letter of every word upper case, the rest lower case.
    Words,
    /// First letter of the name upper case, the rest lower case.
    Sentence,
}

impl CaseMode {
    pub const ALL: [CaseMode; 5] = [
        CaseMode::Keep,
        CaseMode::Lower,
        CaseMode::Upper,
        CaseMode::Words,
        CaseMode::Sentence,
    ];

    pub fn label(self) -> &'static str {
        match self {
            CaseMode::Keep => "Keep case",
            CaseMode::Lower => "all lower case",
            CaseMode::Upper => "ALL UPPER CASE",
            CaseMode::Words => "First Letter Of Each Word",
            CaseMode::Sentence => "First letter only",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RenameOptions {
    pub name_mask: String,
    pub ext_mask: String,
    pub search: String,
    pub replace: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub case_mode: CaseMode,
    pub counter_start: i64,
    pub counter_step: i64,
    /// Minimum digits of the counter (zero padded).
    pub counter_digits: usize,
    /// Offset from UTC in seconds for the date tokens.
    pub utc_offset_secs: i64,
}

impl Default for RenameOptions {
    fn default() -> Self {
        Self {
            name_mask: "[N]".into(),
            ext_mask: "[E]".into(),
            search: String::new(),
            replace: String::new(),
            regex: false,
            case_sensitive: true,
            case_mode: CaseMode::Keep,
            counter_start: 1,
            counter_step: 1,
            counter_digits: 1,
            utc_offset_secs: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemStatus {
    /// The name stays as it is.
    Unchanged,
    /// Will be renamed.
    Ready,
    /// Cannot be renamed; the text says why.
    Conflict(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameItem {
    pub from: PathBuf,
    pub old: String,
    pub new: String,
    pub status: ItemStatus,
}

/// What was renamed, for [`undo`]: `(path now, path before)` pairs.
pub type UndoRecord = Vec<(PathBuf, PathBuf)>;

#[derive(Debug, thiserror::Error)]
pub enum RenameError {
    #[error("{0}")]
    Invalid(String),
    #[error("Cannot rename {name}: {reason}")]
    Io { name: String, reason: String },
}

// ------------------------------------------------------------------ masks ---

fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        // a leading dot is part of the name (".bashrc"), as are names with no dot
        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

/// `[Nx-y]` range: `spec` is the text after the letter. `None` = no range given or not valid.
fn range_of(spec: &str) -> Option<(usize, Option<usize>)> {
    if spec.is_empty() {
        return None;
    }
    let num = |s: &str| s.parse::<usize>().ok().filter(|&n| n >= 1);
    match spec.split_once('-') {
        None => num(spec).map(|n| (n, Some(n))),
        Some(("", to)) => num(to).map(|n| (1, Some(n))),
        Some((from, "")) => num(from).map(|n| (n, None)),
        Some((from, to)) => Some((num(from)?, Some(num(to)?))),
    }
}

fn slice_chars(s: &str, (from, to): (usize, Option<usize>)) -> String {
    s.chars()
        .skip(from - 1)
        .take(to.map_or(usize::MAX, |t| (t + 1).saturating_sub(from)))
        .collect()
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

struct Stamp {
    y: i64,
    mo: u32,
    d: u32,
    h: i64,
    mi: i64,
    s: i64,
}

fn stamp(t: Option<SystemTime>, offset: i64) -> Stamp {
    let secs = match t.map(|t| t.duration_since(UNIX_EPOCH)) {
        Some(Ok(d)) => d.as_secs() as i64,
        Some(Err(e)) => -(e.duration().as_secs() as i64),
        None => 0,
    } + offset;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, mo, d) = civil_from_days(days);
    Stamp {
        y,
        mo,
        d,
        h: rem / 3600,
        mi: rem % 3600 / 60,
        s: rem % 60,
    }
}

/// Expand the tokens of `mask` for one file.
fn expand(mask: &str, base: &str, ext: &str, counter: &str, st: &Stamp) -> String {
    let mut out = String::new();
    let chars: Vec<char> = mask.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(len) = chars[i + 1..].iter().position(|&c| c == ']') {
                let token: String = chars[i + 1..i + 1 + len].iter().collect();
                let value = match token.as_str() {
                    "C" => Some(counter.to_string()),
                    "Y" => Some(format!("{:04}", st.y)),
                    "M" => Some(format!("{:02}", st.mo)),
                    "D" => Some(format!("{:02}", st.d)),
                    "h" => Some(format!("{:02}", st.h)),
                    "m" => Some(format!("{:02}", st.mi)),
                    "s" => Some(format!("{:02}", st.s)),
                    "YMD" => Some(format!("{:04}-{:02}-{:02}", st.y, st.mo, st.d)),
                    "hms" => Some(format!("{:02}{:02}{:02}", st.h, st.mi, st.s)),
                    t => {
                        let (src, spec) = match t.chars().next() {
                            Some('N') => (base, &t[1..]),
                            Some('E') => (ext, &t[1..]),
                            _ => ("", "x"),
                        };
                        if spec.is_empty() {
                            Some(src.to_string())
                        } else if t.starts_with(['N', 'E']) {
                            range_of(spec).map(|r| slice_chars(src, r))
                        } else {
                            None
                        }
                    }
                };
                if let Some(v) = value {
                    out.push_str(&v);
                    i += len + 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn apply_case(name: &str, mode: CaseMode) -> String {
    match mode {
        CaseMode::Keep => name.to_string(),
        CaseMode::Lower => name.to_lowercase(),
        CaseMode::Upper => name.to_uppercase(),
        CaseMode::Words => {
            let mut out = String::new();
            let mut start = true;
            for c in name.chars() {
                if c.is_alphanumeric() {
                    if start {
                        out.extend(c.to_uppercase());
                    } else {
                        out.extend(c.to_lowercase());
                    }
                    start = false;
                } else {
                    out.push(c);
                    start = true;
                }
            }
            out
        }
        CaseMode::Sentence => {
            let mut chars = name.chars();
            match chars.next() {
                Some(f) => f
                    .to_uppercase()
                    .chain(chars.flat_map(char::to_lowercase))
                    .collect(),
                None => String::new(),
            }
        }
    }
}

/// Checks the search expression (`Ok` when empty or when it is no regex search).
pub fn validate(opts: &RenameOptions) -> Result<(), String> {
    if opts.regex && !opts.search.is_empty() {
        RegexBuilder::new(&opts.search)
            .case_insensitive(!opts.case_sensitive)
            .build()
            .map(|_| ())
            .map_err(|e| format!("Search: {e}"))
    } else {
        Ok(())
    }
}

fn valid_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        Err("The new name is empty".into())
    } else if name == "." || name == ".." {
        Err("Not a valid name".into())
    } else if name.contains('/') || name.contains('\0') {
        Err("A name cannot contain '/'".into())
    } else if name.len() > 255 {
        Err("The name is longer than 255 bytes".into())
    } else {
        Ok(())
    }
}

/// The new name of one file (without checking conflicts).
fn new_name(
    old: &str,
    mtime: Option<SystemTime>,
    index: usize,
    opts: &RenameOptions,
    re: Option<&regex::Regex>,
) -> String {
    let (base, ext) = split_name(old);
    let counter = {
        let n = opts.counter_start + opts.counter_step * index as i64;
        let digits = opts.counter_digits.max(1);
        if n < 0 {
            format!("-{:0w$}", -n, w = digits)
        } else {
            format!("{n:0digits$}")
        }
    };
    let st = stamp(mtime, opts.utc_offset_secs);
    let nb = expand(&opts.name_mask, base, ext, &counter, &st);
    let ne = expand(&opts.ext_mask, base, ext, &counter, &st);
    let mut full = if ne.is_empty() {
        nb
    } else {
        format!("{nb}.{ne}")
    };
    if !opts.search.is_empty() {
        full = match re {
            Some(re) => re.replace_all(&full, opts.replace.as_str()).into_owned(),
            None => full,
        };
    }
    apply_case(&full, opts.case_mode)
}

/// Plan the renames of `files` (in the order given: the counter follows it). Nothing is touched.
pub fn plan(files: &[PathBuf], opts: &RenameOptions) -> Vec<RenameItem> {
    let re = if opts.search.is_empty() {
        None
    } else {
        let pattern = if opts.regex {
            opts.search.clone()
        } else {
            regex::escape(&opts.search)
        };
        RegexBuilder::new(&pattern)
            .case_insensitive(!opts.case_sensitive)
            .build()
            .ok()
    };
    let bad_search = !opts.search.is_empty() && re.is_none();
    let mut items: Vec<RenameItem> = files
        .iter()
        .enumerate()
        .map(|(i, from)| {
            let old = from
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mtime = fs::symlink_metadata(from).and_then(|m| m.modified()).ok();
            let new = if bad_search {
                old.clone()
            } else {
                new_name(&old, mtime, i, opts, re.as_ref())
            };
            let status = if new == old {
                ItemStatus::Unchanged
            } else {
                match valid_name(&new) {
                    Ok(()) => ItemStatus::Ready,
                    Err(e) => ItemStatus::Conflict(e),
                }
            };
            RenameItem {
                from: from.clone(),
                old,
                new,
                status,
            }
        })
        .collect();

    // conflicts: two files to one name, or a name taken by a file that stays
    let target = |it: &RenameItem| it.from.with_file_name(&it.new);
    let moving: HashSet<&Path> = items
        .iter()
        .filter(|it| it.status == ItemStatus::Ready)
        .map(|it| it.from.as_path())
        .collect();
    let mut count: HashMap<PathBuf, usize> = HashMap::new();
    for it in items.iter().filter(|it| it.status == ItemStatus::Ready) {
        *count.entry(target(it)).or_default() += 1;
    }
    let mut verdicts: Vec<Option<String>> = Vec::with_capacity(items.len());
    for it in &items {
        if it.status != ItemStatus::Ready {
            verdicts.push(None);
            continue;
        }
        let t = target(it);
        let taken_by_stayer = |p: &Path| {
            // another item that keeps its name (or an unrelated file on disk)
            fs::symlink_metadata(p).is_ok() && !moving.contains(p)
        };
        verdicts.push(if count.get(&t).copied().unwrap_or(0) > 1 {
            Some("Same new name as another file".into())
        } else if taken_by_stayer(&t) {
            Some("A file with this name already exists".into())
        } else {
            None
        });
    }
    for (it, v) in items.iter_mut().zip(verdicts) {
        if let Some(reason) = v {
            it.status = ItemStatus::Conflict(reason);
        }
    }
    items
}

/// Whether [`apply`] may run: something to rename and no conflicts.
pub fn can_apply(items: &[RenameItem]) -> bool {
    items.iter().any(|i| i.status == ItemStatus::Ready)
        && !items
            .iter()
            .any(|i| matches!(i.status, ItemStatus::Conflict(_)))
}

fn io_err(path: &Path, e: &std::io::Error) -> RenameError {
    RenameError::Io {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        reason: e.to_string(),
    }
}

/// Rename every `(from, to)`: first all to temporary names, then to the final ones, so that swaps
/// and chains (`a -> b`, `b -> c`) work. On a failure everything done so far is put back.
fn rename_all(pairs: &[(PathBuf, PathBuf)]) -> Result<(), RenameError> {
    let tag = std::process::id();
    let temps: Vec<PathBuf> = pairs
        .iter()
        .enumerate()
        .map(|(i, (from, _))| from.with_file_name(format!(".tgrename-{tag}-{i}")))
        .collect();
    for (stage1, ((from, _), tmp)) in pairs.iter().zip(&temps).enumerate() {
        if let Err(e) = fs::rename(from, tmp) {
            for ((from, _), tmp) in pairs.iter().zip(&temps).take(stage1) {
                let _ = fs::rename(tmp, from);
            }
            return Err(io_err(from, &e));
        }
    }
    for (stage2, ((_, to), tmp)) in pairs.iter().zip(&temps).enumerate() {
        // never replace an existing file (the plan said none was in the way)
        let result = if fs::symlink_metadata(to).is_ok() {
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "a file with this name exists",
            ))
        } else {
            fs::rename(tmp, to)
        };
        if let Err(e) = result {
            for ((_, to), tmp) in pairs.iter().zip(&temps).take(stage2) {
                let _ = fs::rename(to, tmp);
            }
            for ((from, _), tmp) in pairs.iter().zip(&temps) {
                let _ = fs::rename(tmp, from);
            }
            return Err(io_err(to, &e));
        }
    }
    Ok(())
}

/// Rename the `Ready` items. Refuses when the plan has conflicts.
pub fn apply(items: &[RenameItem]) -> Result<UndoRecord, RenameError> {
    if !can_apply(items) {
        return Err(RenameError::Invalid(
            "Nothing to rename, or some names conflict".into(),
        ));
    }
    let pairs: Vec<(PathBuf, PathBuf)> = items
        .iter()
        .filter(|i| i.status == ItemStatus::Ready)
        .map(|i| (i.from.clone(), i.from.with_file_name(&i.new)))
        .collect();
    rename_all(&pairs)?;
    Ok(pairs.into_iter().map(|(from, to)| (to, from)).collect())
}

/// Put the names of a previous [`apply`] back.
pub fn undo(record: &UndoRecord) -> Result<(), RenameError> {
    if let Some((now, _)) = record
        .iter()
        .find(|(now, _)| fs::symlink_metadata(now).is_err())
    {
        return Err(RenameError::Invalid(format!(
            "{} is gone, cannot undo",
            now.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        )));
    }
    rename_all(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "tg-mrename-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn touch(d: &Path, names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|n| {
                let p = d.join(n);
                fs::write(&p, n).unwrap();
                p
            })
            .collect()
    }

    fn news(items: &[RenameItem]) -> Vec<&str> {
        items.iter().map(|i| i.new.as_str()).collect()
    }

    #[test]
    fn default_masks_change_nothing() {
        let d = dir();
        let f = touch(&d, &["a.txt", ".bashrc", "noext", "x.tar.gz"]);
        let items = plan(&f, &RenameOptions::default());
        assert!(items.iter().all(|i| i.status == ItemStatus::Unchanged));
        assert_eq!(news(&items), ["a.txt", ".bashrc", "noext", "x.tar.gz"]);
        assert!(!can_apply(&items));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn tokens_ranges_and_counter() {
        let d = dir();
        let f = touch(&d, &["holiday.jpeg", "party.png"]);
        let o = RenameOptions {
            name_mask: "img_[C]_[N1-3]".into(),
            ext_mask: "[E]".into(),
            counter_start: 7,
            counter_step: 3,
            counter_digits: 3,
            ..Default::default()
        };
        assert_eq!(news(&plan(&f, &o)), ["img_007_hol.jpeg", "img_010_par.png"]);
        let o = RenameOptions {
            name_mask: "[N2-]-[N-2]-[N2]-[N9]-[x]-[N0]".into(),
            ..Default::default()
        };
        assert_eq!(news(&plan(&f[..1], &o)), ["oliday-ho-o--[x]-[N0].jpeg"]);
        let o = RenameOptions {
            name_mask: "[N]".into(),
            ext_mask: "[E1-2]".into(),
            ..Default::default()
        };
        assert_eq!(news(&plan(&f[..1], &o)), ["holiday.jp"]);
        let o = RenameOptions {
            ext_mask: String::new(),
            ..Default::default()
        };
        assert_eq!(
            news(&plan(&f[..1], &o)),
            ["holiday"],
            "empty extension mask drops the dot"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn date_tokens_use_the_modification_time_and_offset() {
        let d = dir();
        let f = touch(&d, &["a.txt"]);
        let t = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000); // 2023-11-14 22:13:20 UTC
        fs::File::options()
            .write(true)
            .open(&f[0])
            .unwrap()
            .set_modified(t)
            .unwrap();
        let o = RenameOptions {
            name_mask: "[YMD]_[hms]_[Y][M][D][h][m][s]".into(),
            ..Default::default()
        };
        assert_eq!(
            news(&plan(&f, &o)),
            ["2023-11-14_221320_20231114221320.txt"]
        );
        let o = RenameOptions {
            utc_offset_secs: 2 * 3600,
            ..o
        };
        assert_eq!(
            news(&plan(&f, &o)),
            ["2023-11-15_001320_20231115001320.txt"]
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn search_replace_literal_regex_and_case() {
        let d = dir();
        let f = touch(&d, &["My File (1).TXT"]);
        let lit = RenameOptions {
            search: " (1)".into(),
            replace: "_1".into(),
            ..Default::default()
        };
        assert_eq!(news(&plan(&f, &lit)), ["My File_1.TXT"]);
        let re = RenameOptions {
            search: r"(\w+) (\w+)".into(),
            replace: "$2-$1".into(),
            regex: true,
            ..Default::default()
        };
        assert_eq!(news(&plan(&f, &re)), ["File-My (1).TXT"]);
        let ci = RenameOptions {
            search: "my".into(),
            replace: "Our".into(),
            case_sensitive: false,
            ..Default::default()
        };
        assert_eq!(news(&plan(&f, &ci)), ["Our File (1).TXT"]);
        let cs = RenameOptions {
            case_sensitive: true,
            ..ci
        };
        assert_eq!(plan(&f, &cs)[0].status, ItemStatus::Unchanged);
        let bad = RenameOptions {
            search: "(".into(),
            regex: true,
            ..Default::default()
        };
        assert!(validate(&bad).is_err());
        assert_eq!(
            plan(&f, &bad)[0].status,
            ItemStatus::Unchanged,
            "a bad regex changes nothing"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn case_modes() {
        assert_eq!(
            apply_case("hello WORLD-foo.TXT", CaseMode::Lower),
            "hello world-foo.txt"
        );
        assert_eq!(
            apply_case("hello World.txt", CaseMode::Upper),
            "HELLO WORLD.TXT"
        );
        assert_eq!(
            apply_case("hELLO wORLD-foo_bar.TXT", CaseMode::Words),
            "Hello World-Foo_Bar.Txt"
        );
        assert_eq!(
            apply_case("hELLO wORLD.TXT", CaseMode::Sentence),
            "Hello world.txt"
        );
        assert_eq!(apply_case("", CaseMode::Sentence), "");
    }

    #[test]
    fn invalid_names_are_conflicts() {
        let d = dir();
        let f = touch(&d, &["a.txt"]);
        for mask in ["", "a/b"] {
            let o = RenameOptions {
                name_mask: mask.into(),
                ext_mask: String::new(),
                ..Default::default()
            };
            let items = plan(&f, &o);
            assert!(
                matches!(items[0].status, ItemStatus::Conflict(_)),
                "{mask:?}"
            );
            assert!(!can_apply(&items));
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn duplicate_and_existing_targets_conflict() {
        let d = dir();
        let f = touch(&d, &["a.txt", "b.txt", "keep.dat"]);
        let same = RenameOptions {
            name_mask: "same".into(),
            ..Default::default()
        };
        let items = plan(&f[..2], &same);
        assert!(items
            .iter()
            .all(|i| matches!(i.status, ItemStatus::Conflict(_))));
        let onto_existing = RenameOptions {
            name_mask: "keep".into(),
            ext_mask: "dat".into(),
            ..Default::default()
        };
        let items = plan(&f[..1], &onto_existing);
        assert_eq!(
            items[0].status,
            ItemStatus::Conflict("A file with this name already exists".into())
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn chains_and_swaps_are_not_conflicts_and_work() {
        let d = dir();
        // a -> b, b -> c (the name b is freed by the same run)
        let f = touch(&d, &["1.txt", "2.txt"]);
        let o = RenameOptions {
            name_mask: "[C]".into(),
            counter_start: 2,
            ..Default::default()
        };
        let items = plan(&f, &o);
        assert_eq!(news(&items), ["2.txt", "3.txt"]);
        assert!(can_apply(&items), "{items:?}");
        let undo_rec = apply(&items).unwrap();
        assert_eq!(fs::read_to_string(d.join("2.txt")).unwrap(), "1.txt");
        assert_eq!(fs::read_to_string(d.join("3.txt")).unwrap(), "2.txt");
        assert!(!d.join("1.txt").exists());
        undo(&undo_rec).unwrap();
        assert_eq!(fs::read_to_string(d.join("1.txt")).unwrap(), "1.txt");
        assert_eq!(fs::read_to_string(d.join("2.txt")).unwrap(), "2.txt");
        assert!(!d.join("3.txt").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_swap_works_through_temporary_names() {
        let d = dir();
        let f = touch(&d, &["a", "b"]);
        let pairs = vec![(f[0].clone(), d.join("b")), (f[1].clone(), d.join("a"))];
        rename_all(&pairs).unwrap();
        assert_eq!(fs::read_to_string(d.join("a")).unwrap(), "b");
        assert_eq!(fs::read_to_string(d.join("b")).unwrap(), "a");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failure_puts_everything_back() {
        let d = dir();
        let f = touch(&d, &["a.txt", "b.txt"]);
        let o = RenameOptions {
            name_mask: "new_[N]".into(),
            ..Default::default()
        };
        let items = plan(&f, &o);
        fs::remove_file(&f[1]).unwrap(); // vanishes between preview and rename
        let err = apply(&items).unwrap_err();
        assert!(err.to_string().contains("b.txt"), "{err}");
        assert!(d.join("a.txt").exists(), "the first rename was rolled back");
        assert!(!d.join("new_a.txt").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn undo_refuses_when_a_file_is_gone() {
        let d = dir();
        let f = touch(&d, &["a.txt"]);
        let o = RenameOptions {
            name_mask: "z".into(),
            ..Default::default()
        };
        let rec = apply(&plan(&f, &o)).unwrap();
        fs::remove_file(d.join("z.txt")).unwrap();
        assert!(undo(&rec).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_substring_of_the_name_keeps_the_extension() {
        let d = dir();
        let f = touch(&d, &["abcdefgh.txt"]);
        let o = RenameOptions {
            name_mask: "[N3-5]".into(),
            ext_mask: "[E]".into(),
            ..Default::default()
        };
        assert_eq!(news(&plan(&f, &o)), ["cde.txt"]);
        let _ = fs::remove_dir_all(&d);
    }
}
