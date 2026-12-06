//! Directory compare and synchronise: find the differences between two folders (by size and
//! modification time, optionally by content) and copy or delete to make them match. The copying
//! is the file manager's own copy engine (`fileops`); deletions go to the trash unless the caller
//! asks for permanent ones.
//!
//! Folders that exist on one side only are one entry (not their contents); folders on both sides
//! are entered when `recursive` is set and never listed themselves.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::fileops::{self, always, DeleteMode, OpSummary, Resolution};
use crate::tasks::TaskContext;

#[derive(Debug, Clone, Copy)]
pub struct CompareOptions {
    pub recursive: bool,
    /// Compare the bytes of files that look equal or differ only in time (slower).
    pub by_content: bool,
    pub include_hidden: bool,
    /// Modification times closer than this many seconds count as equal.
    pub mtime_tolerance_secs: i64,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            recursive: true,
            by_content: false,
            include_hidden: true,
            mtime_tolerance_secs: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Side {
    pub size: u64,
    /// Seconds since the epoch.
    pub mtime: i64,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffState {
    LeftOnly,
    RightOnly,
    /// Both sides differ and the left one is newer.
    LeftNewer,
    RightNewer,
    /// Different content or size but the same modification time.
    Different,
    /// A folder on one side, a file on the other.
    TypeMismatch,
}

impl DiffState {
    pub fn label(self) -> &'static str {
        match self {
            DiffState::LeftOnly => "only left",
            DiffState::RightOnly => "only right",
            DiffState::LeftNewer => "left newer",
            DiffState::RightNewer => "right newer",
            DiffState::Different => "different",
            DiffState::TypeMismatch => "file/folder",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    /// Path relative to the compared folders.
    pub rel: PathBuf,
    pub left: Option<Side>,
    pub right: Option<Side>,
    pub state: DiffState,
}

#[derive(Debug, Clone, Default)]
pub struct CompareResult {
    pub entries: Vec<DiffEntry>,
    pub identical: usize,
    /// Folders or files that could not be read.
    pub unreadable: usize,
    pub cancelled: bool,
}

fn side_of(path: &Path) -> Option<(Side, bool)> {
    let md = fs::symlink_metadata(path).ok()?;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64);
    let is_dir = md.file_type().is_dir();
    Some((
        Side {
            size: if is_dir { 0 } else { md.len() },
            mtime,
            is_dir,
        },
        md.file_type().is_symlink(),
    ))
}

fn same_bytes(a: &Path, b: &Path, cancel: &dyn Fn() -> bool) -> Option<bool> {
    let (mut fa, mut fb) = (File::open(a).ok()?, File::open(b).ok()?);
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        if cancel() {
            return None;
        }
        let na = read_full(&mut fa, &mut ba)?;
        let nb = read_full(&mut fb, &mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Some(false);
        }
        if na == 0 {
            return Some(true);
        }
    }
}

fn read_full(f: &mut File, buf: &mut [u8]) -> Option<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
    }
    Some(n)
}

/// Compare `left` and `right`. `on_progress` gets the number of entries looked at.
pub fn compare(
    left: &Path,
    right: &Path,
    opts: &CompareOptions,
    cancel: &dyn Fn() -> bool,
    on_progress: &mut dyn FnMut(usize),
) -> Result<CompareResult, String> {
    for (name, p) in [("Left", left), ("Right", right)] {
        if !p.is_dir() {
            return Err(format!("{name}: {} is not a folder", p.display()));
        }
    }
    let mut result = CompareResult::default();
    let mut looked = 0usize;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        if cancel() {
            result.cancelled = true;
            break;
        }
        let names = |root: &Path| -> Option<BTreeSet<std::ffi::OsString>> {
            fs::read_dir(root.join(&rel)).ok().map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name())
                    .filter(|n| opts.include_hidden || !n.to_string_lossy().starts_with('.'))
                    .collect()
            })
        };
        let (ln, rn) = (names(left), names(right));
        if ln.is_none() || rn.is_none() {
            result.unreadable += 1;
        }
        let all: BTreeSet<_> = ln.iter().chain(rn.iter()).flatten().cloned().collect();
        let mut subdirs = Vec::new();
        for name in all {
            looked += 1;
            if looked.is_multiple_of(256) {
                on_progress(looked);
                if cancel() {
                    result.cancelled = true;
                    break;
                }
            }
            let item = rel.join(&name);
            let l = side_of(&left.join(&item));
            let r = side_of(&right.join(&item));
            let (ls, rs) = (l.map(|x| x.0), r.map(|x| x.0));
            let push = |result: &mut CompareResult, state| {
                result.entries.push(DiffEntry {
                    rel: item.clone(),
                    left: ls,
                    right: rs,
                    state,
                });
            };
            match (ls, rs) {
                (Some(_), None) => push(&mut result, DiffState::LeftOnly),
                (None, Some(_)) => push(&mut result, DiffState::RightOnly),
                (None, None) => result.unreadable += 1,
                (Some(a), Some(b)) => match (a.is_dir, b.is_dir) {
                    (true, true) => {
                        if opts.recursive {
                            subdirs.push(item.clone());
                        }
                    }
                    (true, false) | (false, true) => push(&mut result, DiffState::TypeMismatch),
                    (false, false) => {
                        let close = (a.mtime - b.mtime).abs() <= opts.mtime_tolerance_secs;
                        let equal = if a.size != b.size {
                            false
                        } else if opts.by_content {
                            match same_bytes(&left.join(&item), &right.join(&item), cancel) {
                                Some(eq) => eq,
                                None if cancel() => {
                                    result.cancelled = true;
                                    break;
                                }
                                None => {
                                    result.unreadable += 1;
                                    continue;
                                }
                            }
                        } else {
                            close
                        };
                        if equal {
                            result.identical += 1;
                        } else if close {
                            push(&mut result, DiffState::Different);
                        } else if a.mtime > b.mtime {
                            push(&mut result, DiffState::LeftNewer);
                        } else {
                            push(&mut result, DiffState::RightNewer);
                        }
                    }
                },
            }
        }
        if result.cancelled {
            break;
        }
        stack.extend(subdirs.into_iter().rev());
    }
    result.entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(result)
}

// ------------------------------------------------------------------ sync ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// Copy what is missing or newer on the left to the right. Nothing is deleted.
    LeftToRight,
    RightToLeft,
    /// Missing items go to the other side, the newer of two versions overwrites the older.
    /// Entries that differ with the same time are left alone.
    TwoWay,
    /// Make the right equal to the left: copy everything that differs and delete what exists only
    /// on the right.
    MirrorLeftToRight,
}

impl SyncMode {
    pub const ALL: [SyncMode; 4] = [
        SyncMode::LeftToRight,
        SyncMode::RightToLeft,
        SyncMode::TwoWay,
        SyncMode::MirrorLeftToRight,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SyncMode::LeftToRight => "Update right from left (no deletes)",
            SyncMode::RightToLeft => "Update left from right (no deletes)",
            SyncMode::TwoWay => "Both ways (newer wins, no deletes)",
            SyncMode::MirrorLeftToRight => "Mirror left to right (deletes extras on the right)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncAction {
    CopyToRight,
    CopyToLeft,
    DeleteRight,
    DeleteLeft,
}

impl SyncAction {
    pub fn symbol(self) -> &'static str {
        match self {
            SyncAction::CopyToRight => "\u{2192}",
            SyncAction::CopyToLeft => "\u{2190}",
            SyncAction::DeleteRight => "\u{2715} right",
            SyncAction::DeleteLeft => "left \u{2715}",
        }
    }
}

/// What "sync this item only" does: what `mode` does with it, else an item that exists on one side
/// only is copied to the other, and of two versions the newer one wins. Two different versions with
/// the same time (or a file against a folder) have no direction: `None`.
pub fn item_action(state: DiffState, mode: SyncMode) -> Option<SyncAction> {
    use DiffState::*;
    action_for(state, mode).or(match state {
        LeftOnly | LeftNewer => Some(SyncAction::CopyToRight),
        RightOnly | RightNewer => Some(SyncAction::CopyToLeft),
        Different | TypeMismatch => None,
    })
}

/// The action `mode` takes for an entry in `state` (`None` = leave it alone).
pub fn action_for(state: DiffState, mode: SyncMode) -> Option<SyncAction> {
    use DiffState::*;
    use SyncAction::*;
    match (mode, state) {
        (_, TypeMismatch) => None,
        (SyncMode::LeftToRight, LeftOnly | LeftNewer | Different) => Some(CopyToRight),
        (SyncMode::RightToLeft, RightOnly | RightNewer | Different) => Some(CopyToLeft),
        (SyncMode::TwoWay, LeftOnly | LeftNewer) => Some(CopyToRight),
        (SyncMode::TwoWay, RightOnly | RightNewer) => Some(CopyToLeft),
        (SyncMode::MirrorLeftToRight, LeftOnly | LeftNewer | RightNewer | Different) => {
            Some(CopyToRight)
        }
        (SyncMode::MirrorLeftToRight, RightOnly) => Some(DeleteRight),
        _ => None,
    }
}

/// `(entry index, action)` for every included entry the mode acts on.
pub fn plan_sync(
    entries: &[DiffEntry],
    include: &[bool],
    mode: SyncMode,
) -> Vec<(usize, SyncAction)> {
    entries
        .iter()
        .enumerate()
        .filter(|(i, _)| include.get(*i).copied().unwrap_or(true))
        .filter_map(|(i, e)| action_for(e.state, mode).map(|a| (i, a)))
        .collect()
}

/// "Copy 3 to the right, 1 to the left, delete 2 on the right".
pub fn describe(ops: &[(usize, SyncAction)]) -> String {
    let count = |a| ops.iter().filter(|(_, x)| *x == a).count();
    let mut parts = Vec::new();
    for (a, text) in [
        (SyncAction::CopyToRight, "Copy {} to the right"),
        (SyncAction::CopyToLeft, "Copy {} to the left"),
        (SyncAction::DeleteRight, "delete {} on the right"),
        (SyncAction::DeleteLeft, "delete {} on the left"),
    ] {
        let n = count(a);
        if n > 0 {
            parts.push(text.replace("{}", &n.to_string()));
        }
    }
    if parts.is_empty() {
        "Nothing to do".to_string()
    } else {
        parts.join(", ")
    }
}

/// Carry out `ops` (indices into `entries`). Copies overwrite; deletions use `delete_mode`.
pub fn execute(
    left: &Path,
    right: &Path,
    entries: &[DiffEntry],
    ops: &[(usize, SyncAction)],
    delete_mode: DeleteMode,
    ctx: &TaskContext,
) -> OpSummary {
    let mut summary = OpSummary::default();
    let fail = |summary: &mut OpSummary, p: PathBuf, e: String| summary.failed.push((p, e));
    for (i, action) in ops {
        if ctx.is_cancelled() {
            break;
        }
        let rel = &entries[*i].rel;
        let (from_root, to_root) = match action {
            SyncAction::CopyToRight => (left, right),
            _ => (right, left),
        };
        match action {
            SyncAction::CopyToRight | SyncAction::CopyToLeft => {
                let src = from_root.join(rel);
                let dest_dir = to_root.join(rel.parent().unwrap_or(Path::new("")));
                if let Err(e) = fs::create_dir_all(&dest_dir) {
                    fail(&mut summary, src, e.to_string());
                    continue;
                }
                match fileops::copy_items(
                    std::slice::from_ref(&src),
                    &dest_dir,
                    &always(Resolution::Overwrite),
                    ctx,
                ) {
                    Ok(s) => {
                        summary.done += s.done;
                        summary.skipped += s.skipped;
                        summary.failed.extend(s.failed);
                    }
                    Err(e) => fail(&mut summary, src, e.to_string()),
                }
            }
            SyncAction::DeleteRight | SyncAction::DeleteLeft => {
                let root = if *action == SyncAction::DeleteRight {
                    right
                } else {
                    left
                };
                let victim = root.join(rel);
                match fileops::delete_items(std::slice::from_ref(&victim), delete_mode, ctx) {
                    Ok(s) => {
                        summary.done += s.done;
                        summary.failed.extend(s.failed);
                    }
                    Err(e) => fail(&mut summary, victim, e.to_string()),
                }
            }
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_item_syncs_toward_the_side_that_lacks_it_whatever_the_mode() {
        use DiffState::*;
        for mode in SyncMode::ALL {
            let left_only = item_action(LeftOnly, mode);
            assert!(
                matches!(
                    left_only,
                    Some(SyncAction::CopyToRight) | Some(SyncAction::DeleteLeft)
                ),
                "{mode:?} {left_only:?}"
            );
            assert_eq!(item_action(TypeMismatch, mode), None);
        }
        assert_eq!(
            item_action(RightOnly, SyncMode::LeftToRight),
            Some(SyncAction::CopyToLeft),
            "the mode would leave it alone; one item still has a clear direction"
        );
        assert_eq!(
            item_action(RightNewer, SyncMode::LeftToRight),
            Some(SyncAction::CopyToLeft)
        );
        assert_eq!(item_action(Different, SyncMode::TwoWay), None);
        assert_eq!(
            item_action(Different, SyncMode::RightToLeft),
            Some(SyncAction::CopyToLeft)
        );
    }

    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    fn pair() -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "tg-dircmp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (l, r) = (base.join("L"), base.join("R"));
        fs::create_dir_all(&l).unwrap();
        fs::create_dir_all(&r).unwrap();
        (base, l, r)
    }

    fn put(root: &Path, rel: &str, text: &str, secs: u64) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, text).unwrap();
        let t = UNIX_EPOCH + std::time::Duration::from_secs(secs);
        File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    fn run(l: &Path, r: &Path, o: &CompareOptions) -> CompareResult {
        compare(l, r, o, &|| false, &mut |_| {}).unwrap()
    }

    fn states(res: &CompareResult) -> Vec<(String, DiffState)> {
        res.entries
            .iter()
            .map(|e| (e.rel.to_string_lossy().into_owned(), e.state))
            .collect()
    }

    fn ctx() -> TaskContext {
        TaskContext {
            cancel: Arc::new(AtomicBool::new(false)),
            progress: None,
        }
    }

    fn scenario() -> (PathBuf, PathBuf, PathBuf) {
        let (b, l, r) = pair();
        put(&l, "same.txt", "abc", 1000);
        put(&r, "same.txt", "abc", 1001); // within the tolerance
        put(&l, "newer_left.txt", "new!", 2000);
        put(&r, "newer_left.txt", "old", 1000);
        put(&l, "newer_right.txt", "old", 1000);
        put(&r, "newer_right.txt", "new!", 2000);
        put(&l, "only_left.txt", "l", 1000);
        put(&r, "only_right.txt", "r", 1000);
        put(&l, "same_time.txt", "aaa", 1000);
        put(&r, "same_time.txt", "bbbb", 1000);
        put(&l, "sub/deep/x.txt", "x", 1000);
        put(&r, "sub/deep/x.txt", "x", 1000);
        put(&l, "sub/only/y.txt", "y", 1000);
        put(&l, "dir_or_file", "file", 1000);
        fs::create_dir_all(r.join("dir_or_file")).unwrap();
        (b, l, r)
    }

    #[test]
    fn finds_every_kind_of_difference() {
        let (b, l, r) = scenario();
        let res = run(&l, &r, &CompareOptions::default());
        assert_eq!(
            states(&res),
            vec![
                ("dir_or_file".to_string(), DiffState::TypeMismatch),
                ("newer_left.txt".into(), DiffState::LeftNewer),
                ("newer_right.txt".into(), DiffState::RightNewer),
                ("only_left.txt".into(), DiffState::LeftOnly),
                ("only_right.txt".into(), DiffState::RightOnly),
                ("same_time.txt".into(), DiffState::Different),
                ("sub/only".into(), DiffState::LeftOnly), // a whole folder is one entry
            ]
        );
        assert_eq!(res.identical, 2, "same.txt and sub/deep/x.txt");
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn not_recursive_skips_common_folders() {
        let (b, l, r) = scenario();
        let o = CompareOptions {
            recursive: false,
            ..Default::default()
        };
        let res = run(&l, &r, &o);
        assert!(res.entries.iter().all(|e| !e.rel.starts_with("sub")));
        assert_eq!(res.identical, 1);
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn content_compare_sees_equal_files_with_other_times_and_changed_files_with_equal_size() {
        let (b, l, r) = pair();
        put(&l, "moved_time.txt", "same bytes", 1000);
        put(&r, "moved_time.txt", "same bytes", 9000);
        put(&l, "edited.txt", "aaaa", 1000);
        put(&r, "edited.txt", "bbbb", 1000);
        let by_time = run(&l, &r, &CompareOptions::default());
        // by time alone: edited.txt (same size, same time) looks identical, moved_time.txt differs
        assert_eq!(
            states(&by_time),
            vec![("moved_time.txt".to_string(), DiffState::RightNewer)]
        );
        let by_bytes = run(
            &l,
            &r,
            &CompareOptions {
                by_content: true,
                ..Default::default()
            },
        );
        assert_eq!(
            states(&by_bytes),
            vec![("edited.txt".to_string(), DiffState::Different)]
        );
        assert_eq!(by_bytes.identical, 1, "moved_time.txt has the same bytes");
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn hidden_files_can_be_skipped_and_bad_folders_are_errors() {
        let (b, l, r) = pair();
        put(&l, ".hidden", "h", 1000);
        let o = CompareOptions {
            include_hidden: false,
            ..Default::default()
        };
        assert!(run(&l, &r, &o).entries.is_empty());
        assert_eq!(run(&l, &r, &CompareOptions::default()).entries.len(), 1);
        assert!(compare(&l.join("nope"), &r, &o, &|| false, &mut |_| {})
            .unwrap_err()
            .starts_with("Left:"));
        let cancelled = compare(&l, &r, &o, &|| true, &mut |_| {}).unwrap();
        assert!(cancelled.cancelled);
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn the_modes_choose_their_actions() {
        use DiffState::*;
        use SyncAction::*;
        let table = [
            (
                SyncMode::LeftToRight,
                [
                    Some(CopyToRight),
                    None,
                    Some(CopyToRight),
                    None,
                    Some(CopyToRight),
                    None,
                ],
            ),
            (
                SyncMode::RightToLeft,
                [
                    None,
                    Some(CopyToLeft),
                    None,
                    Some(CopyToLeft),
                    Some(CopyToLeft),
                    None,
                ],
            ),
            (
                SyncMode::TwoWay,
                [
                    Some(CopyToRight),
                    Some(CopyToLeft),
                    Some(CopyToRight),
                    Some(CopyToLeft),
                    None,
                    None,
                ],
            ),
            (
                SyncMode::MirrorLeftToRight,
                [
                    Some(CopyToRight),
                    Some(DeleteRight),
                    Some(CopyToRight),
                    Some(CopyToRight),
                    Some(CopyToRight),
                    None,
                ],
            ),
        ];
        let order = [
            LeftOnly,
            RightOnly,
            LeftNewer,
            RightNewer,
            Different,
            TypeMismatch,
        ];
        for (mode, expected) in table {
            for (state, want) in order.iter().zip(expected) {
                assert_eq!(action_for(*state, mode), want, "{mode:?} {state:?}");
            }
        }
    }

    #[test]
    fn sync_left_to_right_copies_without_deleting() {
        let (b, l, r) = scenario();
        let res = run(&l, &r, &CompareOptions::default());
        let ops = plan_sync(&res.entries, &[], SyncMode::LeftToRight);
        assert_eq!(
            describe(&ops),
            "Copy 4 to the right",
            "newer_left, only_left, same_time and the folder sub/only"
        );
        let s = execute(&l, &r, &res.entries, &ops, DeleteMode::Permanent, &ctx());
        assert!(s.is_clean(), "{:?}", s.failed);
        assert_eq!(
            fs::read_to_string(r.join("newer_left.txt")).unwrap(),
            "new!"
        );
        assert_eq!(fs::read_to_string(r.join("sub/only/y.txt")).unwrap(), "y");
        assert_eq!(fs::read_to_string(r.join("same_time.txt")).unwrap(), "aaa");
        assert!(r.join("only_right.txt").exists(), "nothing is deleted");
        assert_eq!(
            fs::read_to_string(r.join("newer_right.txt")).unwrap(),
            "new!",
            "right newer: untouched"
        );
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn mirror_deletes_the_extras_and_excluded_rows_are_left_alone() {
        let (b, l, r) = scenario();
        let res = run(&l, &r, &CompareOptions::default());
        let mut include = vec![true; res.entries.len()];
        let skip = res
            .entries
            .iter()
            .position(|e| e.rel == Path::new("only_left.txt"))
            .unwrap();
        include[skip] = false;
        let ops = plan_sync(&res.entries, &include, SyncMode::MirrorLeftToRight);
        assert!(describe(&ops).contains("delete 1 on the right"));
        let s = execute(&l, &r, &res.entries, &ops, DeleteMode::Permanent, &ctx());
        assert!(s.is_clean(), "{:?}", s.failed);
        assert!(!r.join("only_right.txt").exists());
        assert!(!r.join("only_left.txt").exists(), "unticked row");
        assert_eq!(
            fs::read_to_string(r.join("newer_right.txt")).unwrap(),
            "old",
            "mirror overwrites"
        );
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn two_way_moves_each_side_forward() {
        let (b, l, r) = scenario();
        let res = run(&l, &r, &CompareOptions::default());
        let ops = plan_sync(&res.entries, &[], SyncMode::TwoWay);
        let s = execute(&l, &r, &res.entries, &ops, DeleteMode::Permanent, &ctx());
        assert!(s.is_clean(), "{:?}", s.failed);
        assert_eq!(
            fs::read_to_string(l.join("newer_right.txt")).unwrap(),
            "new!"
        );
        assert_eq!(
            fs::read_to_string(r.join("newer_left.txt")).unwrap(),
            "new!"
        );
        assert!(l.join("only_right.txt").exists() && r.join("only_left.txt").exists());
        assert_eq!(
            fs::read_to_string(l.join("same_time.txt")).unwrap(),
            "aaa",
            "ambiguous: left alone"
        );
        let again = run(&l, &r, &CompareOptions::default());
        assert_eq!(
            states(&again)
                .iter()
                .map(|s| s.0.as_str())
                .collect::<Vec<_>>(),
            vec!["dir_or_file", "same_time.txt"],
            "only the entries the mode does not touch remain"
        );
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn describe_nothing() {
        assert_eq!(describe(&[]), "Nothing to do");
    }
}
