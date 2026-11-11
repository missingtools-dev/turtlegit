//! Pure logic behind the log viewer (step 2.11): filter -> `git log` arguments, paging state,
//! ref badges, list selection, numstat parsing and the cherry-pick / reset command builders.
//! No UI code; the Slint window lives in `turtlegit-ui` (`features/git_log.rs`).
//!
//! The commit list is loaded in pages with `--skip`/`--max-count`; [`PageState`] decides which
//! page to ask for next and drops answers of an outdated filter (generation counter).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::log::{
    changed_files_command, log_command, parse_name_status_z, ChangeStatus, ChangedFile, Commit,
    LogQuery, RefLabel, RevSelection,
};
use super::revert::check_rev;
use super::GitCommand;

// ------------------------------------------------------------------ filter ---

/// Which history to walk.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RevChoice {
    /// The current branch (`HEAD`).
    #[default]
    Head,
    /// Every ref (`--all`).
    All,
    /// A branch, tag or revision typed or picked by the user.
    Rev(String),
}

/// Everything the filter bar of the log window can express.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFilter {
    /// Message text (case-insensitive, literal), or a commit hash (prefix).
    pub text: String,
    /// Author name or e-mail (case-insensitive, literal).
    pub author: String,
    /// `YYYY-MM-DD`, inclusive; empty = no limit.
    pub date_from: String,
    pub date_to: String,
    pub rev: RevChoice,
    pub first_parent: bool,
    pub show_merges: bool,
    /// Repository-relative paths; empty = whole project.
    pub paths: Vec<PathBuf>,
    /// Follow renames (only honoured with exactly one path).
    pub follow: bool,
    /// Show just the named revision (`--no-walk`); used for a hash typed into the text box.
    pub no_walk: bool,
}

impl Default for LogFilter {
    fn default() -> Self {
        Self {
            text: String::new(),
            author: String::new(),
            date_from: String::new(),
            date_to: String::new(),
            rev: RevChoice::Head,
            first_parent: false,
            show_merges: true,
            paths: Vec::new(),
            follow: false,
            no_walk: false,
        }
    }
}

/// Is `s` a valid `YYYY-MM-DD` date?
pub fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let num = |r: std::ops::Range<usize>| s[r].parse::<u32>().ok();
    match (num(0..4), num(5..7), num(8..10)) {
        (Some(y), Some(m), Some(d)) => y >= 1970 && (1..=12).contains(&m) && (1..=31).contains(&d),
        _ => false,
    }
}

/// Does the text look like (the start of) a commit hash?
pub fn looks_like_hash(s: &str) -> bool {
    (4..=40).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_hexdigit())
}

impl LogFilter {
    /// Anything narrowing the list beyond the revision choice?
    pub fn is_filtered(&self) -> bool {
        !self.text.trim().is_empty()
            || !self.author.trim().is_empty()
            || !self.date_from.trim().is_empty()
            || !self.date_to.trim().is_empty()
            || !self.show_merges
            || !self.paths.is_empty()
    }

    /// The `LogQuery` for one page; `Err` carries a message for the filter bar.
    pub fn query(&self, skip: usize, limit: usize) -> Result<LogQuery, String> {
        let (from, to) = (self.date_from.trim(), self.date_to.trim());
        for (d, what) in [(from, "From"), (to, "To")] {
            if !d.is_empty() && !valid_date(d) {
                return Err(format!("{what} date must look like 2024-03-31"));
            }
        }
        let opt = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
        let revs = match &self.rev {
            RevChoice::Head => RevSelection::Head,
            RevChoice::All => RevSelection::All,
            RevChoice::Rev(r) => RevSelection::Revs(vec![check_rev(r).map_err(|e| e.to_string())?]),
        };
        Ok(LogQuery {
            revs,
            skip,
            limit: Some(limit),
            paths: self.paths.clone(),
            author: opt(&self.author),
            since: (!from.is_empty()).then(|| format!("{from} 00:00:00")),
            until: (!to.is_empty()).then(|| format!("{to} 23:59:59")),
            grep: opt(&self.text),
            no_merges: !self.show_merges,
            topo_order: false,
            follow: self.follow && self.paths.len() == 1,
        })
    }

    /// `git log` for one page. Text and author are matched literally (`--fixed-strings`), so
    /// `a.b[1]*` finds exactly that. The text box searches messages; when it looks like a
    /// hash, the commit with that hash prefix is shown instead (see [`LogFilter::hash_probe`]).
    /// Author is a separate field because git ANDs `--grep` with `--author`.
    pub fn command(&self, root: &Path, skip: usize, limit: usize) -> Result<GitCommand, String> {
        let limit = if self.no_walk { limit.min(1) } else { limit };
        let mut cmd = log_command(root, &self.query(skip, limit)?);
        // right after `log`: options only, before the `--end-of-options` marker
        let mut extra: Vec<String> = vec!["--fixed-strings".into()];
        if self.first_parent {
            extra.push("--first-parent".into());
        }
        for (i, e) in extra.into_iter().enumerate() {
            cmd.args.insert(1 + i, e.into());
        }
        Ok(cmd)
    }

    /// For the text box: `Some(text)` when it could be a hash prefix. The caller probes it
    /// with [`resolve_commit_command`] and, when it names a commit, searches with
    /// [`LogFilter::for_hash`] instead of the text.
    pub fn hash_probe(&self) -> Option<&str> {
        let t = self.text.trim();
        looks_like_hash(t).then_some(t)
    }

    /// This filter narrowed to the single commit `full` (text cleared, other filters kept
    /// only as far as they make sense: none).
    pub fn for_hash(&self, full: &str) -> LogFilter {
        LogFilter {
            rev: RevChoice::Rev(full.to_string()),
            no_walk: true,
            show_merges: true,
            ..Default::default()
        }
    }
}

/// `git rev-parse --verify --quiet <text>^{commit}`: prints the full hash if `text` names one.
pub fn resolve_commit_command(root: &Path, text: &str) -> GitCommand {
    GitCommand::new([
        "rev-parse".to_string(),
        "--verify".into(),
        "--quiet".into(),
        "--end-of-options".into(),
        format!("{text}^{{commit}}"),
    ])
    .cwd(root)
}

// ------------------------------------------------------------------ paging ---

/// Which page to load next and which answers are still wanted.
#[derive(Debug, Clone)]
pub struct PageState {
    page_size: usize,
    loaded: usize,
    exhausted: bool,
    in_flight: bool,
    generation: u64,
}

/// A page request: `skip`/`limit` for `git log`, `generation` to hand back to [`PageState::received`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageRequest {
    pub skip: usize,
    pub limit: usize,
    pub generation: u64,
}

impl PageState {
    pub fn new(page_size: usize) -> Self {
        Self {
            page_size: page_size.max(1),
            loaded: 0,
            exhausted: false,
            in_flight: false,
            generation: 0,
        }
    }

    /// Forget everything (filter changed / reload): older answers will be ignored.
    pub fn reset(&mut self) {
        self.generation += 1;
        self.loaded = 0;
        self.exhausted = false;
        self.in_flight = false;
    }

    pub fn loaded(&self) -> usize {
        self.loaded
    }
    pub fn is_exhausted(&self) -> bool {
        self.exhausted
    }
    pub fn is_loading(&self) -> bool {
        self.in_flight
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The next page to fetch, or `None` while one is running or the history has ended.
    pub fn next_request(&mut self) -> Option<PageRequest> {
        if self.in_flight || self.exhausted {
            return None;
        }
        self.in_flight = true;
        Some(PageRequest {
            skip: self.loaded,
            limit: self.page_size,
            generation: self.generation,
        })
    }

    /// An answer with `count` commits. `false` = stale (older generation), ignore it.
    pub fn received(&mut self, generation: u64, count: usize) -> bool {
        if generation != self.generation {
            return false;
        }
        self.in_flight = false;
        self.loaded += count;
        if count < self.page_size {
            self.exhausted = true;
        }
        true
    }

    /// The request failed: allow a retry of the same page.
    pub fn failed(&mut self, generation: u64) -> bool {
        if generation != self.generation {
            return false;
        }
        self.in_flight = false;
        self.exhausted = true; // do not hammer a failing command from the scroll handler
        true
    }
}

// ------------------------------------------------------------------ badges ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeKind {
    Head,
    Branch,
    Remote,
    Tag,
    Other,
}

impl BadgeKind {
    /// Code understood by `git_log.slint`.
    pub fn code(self) -> i32 {
        match self {
            BadgeKind::Head => 0,
            BadgeKind::Branch => 1,
            BadgeKind::Remote => 2,
            BadgeKind::Tag => 3,
            BadgeKind::Other => 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    pub text: String,
    pub kind: BadgeKind,
}

/// Badges of a commit in display order: HEAD, local branches, remote branches, tags, others.
/// `origin/HEAD` style symbolic refs are dropped (noise).
pub fn badges(refs: &[RefLabel]) -> Vec<Badge> {
    let mut out = Vec::new();
    let mut push = |kind: BadgeKind, pick: &dyn Fn(&RefLabel) -> Option<String>| {
        for r in refs {
            if let Some(text) = pick(r) {
                out.push(Badge { text, kind });
            }
        }
    };
    push(BadgeKind::Head, &|r| {
        matches!(r, RefLabel::Head).then(|| "HEAD".to_string())
    });
    push(BadgeKind::Branch, &|r| match r {
        RefLabel::LocalBranch(b) => Some(b.clone()),
        _ => None,
    });
    push(BadgeKind::Remote, &|r| match r {
        RefLabel::RemoteBranch(b) if !b.ends_with("/HEAD") => Some(b.clone()),
        _ => None,
    });
    push(BadgeKind::Tag, &|r| match r {
        RefLabel::Tag(t) => Some(t.clone()),
        _ => None,
    });
    push(BadgeKind::Other, &|r| match r {
        RefLabel::Other(o) => Some(o.clone()),
        _ => None,
    });
    out
}

/// Local branch names on a commit (for "switch to branch" hints).
pub fn local_branches(c: &Commit) -> Vec<&str> {
    c.refs
        .iter()
        .filter_map(|r| match r {
            RefLabel::LocalBranch(b) => Some(b.as_str()),
            _ => None,
        })
        .collect()
}

/// `2024-03-31T12:34:56+02:00` -> `2024-03-31 12:34` (the author's own clock).
pub fn short_date(iso: &str) -> String {
    iso.get(..16)
        .map_or_else(|| iso.to_string(), |s| s.replace('T', " "))
}

// --------------------------------------------------------------- selection ---

/// Multi-selection of list rows (ctrl toggles, shift extends from the anchor).
#[derive(Debug, Clone, Default)]
pub struct RowSelection {
    selected: BTreeSet<usize>,
    anchor: Option<usize>,
    cursor: Option<usize>,
}

impl RowSelection {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn click(&mut self, row: usize, ctrl: bool, shift: bool) {
        match (ctrl, shift, self.anchor) {
            (_, true, Some(a)) => {
                if !ctrl {
                    self.selected.clear();
                }
                let (lo, hi) = (a.min(row), a.max(row));
                self.selected.extend(lo..=hi);
            }
            (true, _, _) => {
                if !self.selected.remove(&row) {
                    self.selected.insert(row);
                }
                self.anchor = Some(row);
            }
            _ => {
                self.selected.clear();
                self.selected.insert(row);
                self.anchor = Some(row);
            }
        }
        self.cursor = Some(row);
    }

    /// Plain click on `row` (replaces the selection).
    pub fn select_only(&mut self, row: usize) {
        self.click(row, false, false);
    }

    pub fn contains(&self, row: usize) -> bool {
        self.selected.contains(&row)
    }
    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }
    pub fn len(&self) -> usize {
        self.selected.len()
    }
    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }
    /// Selected rows, top (newest) first.
    pub fn rows(&self) -> Vec<usize> {
        self.selected.iter().copied().collect()
    }
    /// The row actions apply to when only one commit is meant: the cursor if selected,
    /// else the topmost selected row.
    pub fn primary(&self) -> Option<usize> {
        self.cursor
            .filter(|c| self.selected.contains(c))
            .or_else(|| self.selected.iter().next().copied())
    }
}

// ------------------------------------------------------------ changed files ---

/// One file of a commit with its numstat counts (`None` = binary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub file: ChangedFile,
    pub added: Option<u32>,
    pub deleted: Option<u32>,
}

impl FileChange {
    pub fn letter(&self) -> char {
        match self.file.status {
            ChangeStatus::Added => 'A',
            ChangeStatus::Modified => 'M',
            ChangeStatus::Deleted => 'D',
            ChangeStatus::Renamed => 'R',
            ChangeStatus::Copied => 'C',
            ChangeStatus::TypeChanged => 'T',
            ChangeStatus::Unmerged => 'U',
            ChangeStatus::Unknown => '?',
        }
    }
}

/// `git show --numstat -z` of a commit (first parent for merges).
pub fn numstat_command(cwd: &Path, hash: &str) -> GitCommand {
    GitCommand::new([
        "show",
        "--format=",
        "--first-parent",
        "-z",
        "--numstat",
        "-M",
        "--no-color",
        "--end-of-options",
        hash,
    ])
    .cwd(cwd)
}

/// New path and (added, deleted) per entry of `--numstat -z` output. Renames come as
/// `a\td\t\0old\0new\0`, everything else as `a\td\tpath\0`.
pub fn parse_numstat_z(bytes: &[u8]) -> Vec<(PathBuf, Option<u32>, Option<u32>)> {
    use std::os::unix::ffi::OsStrExt;
    let mut toks = bytes.split(|&b| b == 0).peekable();
    let mut out = Vec::new();
    let path = |b: &[u8]| PathBuf::from(std::ffi::OsStr::from_bytes(b));
    while let Some(head) = toks.next() {
        // git separates commits (none here) with a newline; strip leading ones
        let head = head.strip_prefix(b"\n").unwrap_or(head);
        if head.is_empty() {
            continue;
        }
        let mut parts = head.splitn(3, |&b| b == b'\t');
        let (Some(a), Some(d), Some(p)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let num = |s: &[u8]| std::str::from_utf8(s).ok().and_then(|s| s.parse().ok());
        let target = if p.is_empty() {
            let (_old, new) = (toks.next(), toks.next());
            match new {
                Some(n) => path(n),
                None => break,
            }
        } else {
            path(p)
        };
        out.push((target, num(a), num(d)));
    }
    out
}

/// Join name-status and numstat output of the same commit.
pub fn merge_stats(
    files: Vec<ChangedFile>,
    stats: &[(PathBuf, Option<u32>, Option<u32>)],
) -> Vec<FileChange> {
    files
        .into_iter()
        .map(|file| {
            let st = stats.iter().find(|(p, _, _)| *p == file.path);
            FileChange {
                added: st.and_then(|s| s.1),
                deleted: st.and_then(|s| s.2),
                file,
            }
        })
        .collect()
}

/// Both commands needed for the file list of a commit.
pub fn file_list_commands(cwd: &Path, hash: &str) -> (GitCommand, GitCommand) {
    (changed_files_command(cwd, hash), numstat_command(cwd, hash))
}

/// Parse the outputs of [`file_list_commands`].
pub fn parse_file_list(name_status: &[u8], numstat: &[u8]) -> Vec<FileChange> {
    merge_stats(parse_name_status_z(name_status), &parse_numstat_z(numstat))
}

/// `+12 -3` style text for the stats column.
pub fn stats_text(c: &FileChange) -> String {
    match (c.added, c.deleted) {
        (Some(a), Some(d)) => format!("+{a} -{d}"),
        _ => "binary".to_string(),
    }
}

/// Old side of "this file in this commit": the first parent, or the empty tree for a root commit.
pub fn parent_or_empty(c: &Commit) -> String {
    c.parents
        .first()
        .cloned()
        .unwrap_or_else(|| super::difftool::EMPTY_TREE.to_string())
}

// ---------------------------------------------------------------- commands ---

/// `git cherry-pick [-m 1] --end-of-options <rev>`; merge commits pick the first-parent side.
pub fn cherry_pick_command(root: &Path, c: &Commit) -> GitCommand {
    let mut a: Vec<String> = vec!["cherry-pick".into()];
    if c.is_merge() {
        a.extend(["-m".into(), "1".into()]);
    }
    a.extend(["--end-of-options".into(), c.hash.clone()]);
    GitCommand::new(a).cwd(root)
}

/// `git cherry-pick --abort`.
pub fn cherry_pick_abort_command(root: &Path) -> GitCommand {
    GitCommand::new(["cherry-pick", "--abort"]).cwd(root)
}

/// Did the output of a failed pick/revert mention a conflict?
pub fn mentions_conflict(log: &str) -> bool {
    let l = log.to_ascii_lowercase();
    l.contains("conflict") || l.contains("could not apply") || l.contains("could not revert")
}

/// Status-bar text after a failed cherry-pick / revert.
pub fn conflict_hint(what: &str, log: &str) -> String {
    if mentions_conflict(log) {
        format!(
            "{what} stopped with conflicts: open \"Resolve conflicts...\" (Ctrl+Shift+K) to \
             resolve them and continue, or abort the {} there",
            what.to_ascii_lowercase()
        )
    } else {
        format!("{what} failed")
    }
}

// ------------------------------------------------------------------- tests ---

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::log::parse_log;
    use crate::git::testutil::TestRepo;
    use crate::git::GitService;

    fn args(c: &GitCommand) -> Vec<String> {
        c.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn run(r: &TestRepo, f: &LogFilter, skip: usize, limit: usize) -> Vec<Commit> {
        let mut cmd = f.command(r.path(), skip, limit).unwrap();
        for (k, v) in crate::git::testutil::hermetic_env(&r.home()) {
            cmd = cmd.env(k, v);
        }
        let out = GitService::new().run_checked(&cmd, None).unwrap();
        parse_log(&out.stdout)
    }

    #[test]
    fn dates_and_hashes() {
        assert!(valid_date("2024-02-29"));
        assert!(!valid_date("2024-13-01"));
        assert!(!valid_date("24-1-1"));
        assert!(!valid_date("2024/01/01"));
        assert!(!valid_date("2024-01-0x"));
        assert!(looks_like_hash("abcd"));
        assert!(looks_like_hash("0123456789abcdef"));
        assert!(!looks_like_hash("abc"));
        assert!(!looks_like_hash("abcg"));
    }

    #[test]
    fn filter_maps_to_args() {
        let f = LogFilter {
            text: "fix [x]".into(),
            author: "bob".into(),
            date_from: "2024-01-01".into(),
            date_to: "2024-01-31".into(),
            rev: RevChoice::Rev("feature/x".into()),
            first_parent: true,
            show_merges: false,
            paths: vec![PathBuf::from("src/a b.rs")],
            follow: true,
            no_walk: false,
        };
        let a = args(&f.command(Path::new("/r"), 600, 300).unwrap());
        assert_eq!(a[0], "log");
        assert!(a[1..3].contains(&"--fixed-strings".to_string()));
        assert!(a.contains(&"--first-parent".to_string()));
        assert!(a.contains(&"--no-merges".to_string()));
        assert!(a.contains(&"--follow".to_string()));
        assert!(a.contains(&"--skip=600".to_string()));
        assert!(a.contains(&"--max-count=300".to_string()));
        assert!(a.contains(&"--grep=fix [x]".to_string()));
        assert!(a.contains(&"--author=bob".to_string()));
        assert!(a.contains(&"--since=2024-01-01 00:00:00".to_string()));
        assert!(a.contains(&"--until=2024-01-31 23:59:59".to_string()));
        let eoo = a.iter().position(|x| x == "--end-of-options").unwrap();
        assert!(a[1..eoo].iter().all(|x| x.starts_with("--")));
        assert_eq!(&a[eoo + 1..], ["feature/x", "--", "src/a b.rs"]);
    }

    #[test]
    fn filter_rejects_bad_input() {
        let mut f = LogFilter {
            date_from: "yesterday".into(),
            ..Default::default()
        };
        assert!(f.query(0, 10).unwrap_err().contains("From"));
        f.date_from.clear();
        f.rev = RevChoice::Rev("--output=/tmp/x".into());
        assert!(f.query(0, 10).is_err());
        f.rev = RevChoice::Rev("  ".into());
        assert!(f.query(0, 10).is_err());
        // follow needs exactly one path
        f.rev = RevChoice::All;
        f.follow = true;
        f.paths = vec!["a".into(), "b".into()];
        assert!(!f.query(0, 10).unwrap().follow);
        assert!(f.is_filtered());
        assert!(!LogFilter::default().is_filtered());
        assert_eq!(
            LogFilter {
                text: " abcd ".into(),
                ..Default::default()
            }
            .hash_probe(),
            Some("abcd")
        );
    }

    #[test]
    fn paging_state() {
        let mut p = PageState::new(100);
        let r = p.next_request().unwrap();
        assert_eq!((r.skip, r.limit), (0, 100));
        assert!(p.next_request().is_none(), "one request at a time");
        assert!(p.is_loading());
        assert!(p.received(r.generation, 100));
        let r2 = p.next_request().unwrap();
        assert_eq!(r2.skip, 100);
        // filter change while the request is running: the answer is stale
        p.reset();
        assert!(!p.received(r2.generation, 100));
        assert_eq!(p.loaded(), 0);
        let r3 = p.next_request().unwrap();
        assert_eq!(r3.skip, 0);
        assert!(p.received(r3.generation, 40));
        assert!(p.is_exhausted());
        assert!(p.next_request().is_none());
        p.reset();
        let r4 = p.next_request().unwrap();
        assert!(p.failed(r4.generation));
        assert!(p.is_exhausted());
    }

    #[test]
    fn badges_order_and_noise() {
        let refs = crate::git::log::parse_decorations(
            "HEAD -> refs/heads/main, tag: refs/tags/v1, refs/remotes/origin/main, refs/remotes/origin/HEAD, refs/heads/dev, refs/stash",
        );
        let b: Vec<(String, BadgeKind)> = badges(&refs)
            .into_iter()
            .map(|b| (b.text, b.kind))
            .collect();
        assert_eq!(
            b,
            vec![
                ("HEAD".into(), BadgeKind::Head),
                ("main".into(), BadgeKind::Branch),
                ("dev".into(), BadgeKind::Branch),
                ("origin/main".into(), BadgeKind::Remote),
                ("v1".into(), BadgeKind::Tag),
                ("refs/stash".into(), BadgeKind::Other),
            ]
        );
        assert_eq!(short_date("2024-03-31T12:34:56+02:00"), "2024-03-31 12:34");
        assert_eq!(short_date("x"), "x");
    }

    #[test]
    fn row_selection() {
        let mut s = RowSelection::default();
        s.click(3, false, false);
        assert_eq!(s.rows(), vec![3]);
        s.click(6, false, true);
        assert_eq!(s.rows(), vec![3, 4, 5, 6]);
        s.click(1, true, false);
        assert_eq!(s.rows(), vec![1, 3, 4, 5, 6]);
        assert_eq!(s.primary(), Some(1));
        s.click(1, true, false);
        assert!(!s.contains(1));
        assert_eq!(s.primary(), Some(3));
        s.select_only(9);
        assert_eq!((s.rows(), s.len()), (vec![9], 1));
        s.clear();
        assert!(s.is_empty() && s.primary().is_none());
    }

    #[test]
    fn numstat_parsing() {
        let b = b"3\t1\ta b.txt\0-\t-\tbin.png\x000\t0\t\0old.txt\0new.txt\0";
        let p = parse_numstat_z(b);
        assert_eq!(
            p,
            vec![
                (PathBuf::from("a b.txt"), Some(3), Some(1)),
                (PathBuf::from("bin.png"), None, None),
                (PathBuf::from("new.txt"), Some(0), Some(0)),
            ]
        );
        let files = parse_name_status_z(b"M\0a b.txt\0A\0bin.png\0R100\0old.txt\0new.txt\0");
        let m = merge_stats(files, &p);
        assert_eq!(m[0].letter(), 'M');
        assert_eq!(stats_text(&m[0]), "+3 -1");
        assert_eq!(stats_text(&m[1]), "binary");
        assert_eq!(m[2].letter(), 'R');
        assert_eq!(m[2].file.orig_path, Some(PathBuf::from("old.txt")));
    }

    #[test]
    fn cherry_pick_commands() {
        let mk = |parents: &[&str]| Commit {
            hash: "abc123".into(),
            parents: parents.iter().map(|s| s.to_string()).collect(),
            author_name: String::new(),
            author_email: String::new(),
            author_time: 0,
            author_date: String::new(),
            committer_name: String::new(),
            committer_email: String::new(),
            committer_time: 0,
            refs: vec![],
            subject: String::new(),
            body: String::new(),
        };
        let a = args(&cherry_pick_command(Path::new("/r"), &mk(&["p"])));
        assert_eq!(a, ["cherry-pick", "--end-of-options", "abc123"]);
        let a = args(&cherry_pick_command(Path::new("/r"), &mk(&["p", "q"])));
        assert_eq!(a, ["cherry-pick", "-m", "1", "--end-of-options", "abc123"]);
        assert_eq!(parent_or_empty(&mk(&["p", "q"])), "p");
        assert_eq!(parent_or_empty(&mk(&[])), crate::git::difftool::EMPTY_TREE);
        assert!(
            conflict_hint("Cherry-pick", "CONFLICT (content): x").contains("abort the cherry-pick")
        );
        assert_eq!(conflict_hint("Revert", "error: dirty"), "Revert failed");
    }

    // ---- integration against throwaway repositories ----

    fn author(r: &TestRepo, name: &str, msg: &str) -> String {
        r.git(&[
            "commit",
            "-q",
            &format!("--author={name} <{name}@example.com>"),
            "--allow-empty",
            "-m",
            msg,
        ]);
        r.git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    #[test]
    fn text_filter_is_literal_and_matches_author_or_message() {
        let r = TestRepo::new();
        author(&r, "alice", "plain start");
        author(&r, "alice", "fix a.b[1]* thing");
        author(&r, "alice", "fixture aXb1 other");
        author(&r, "bob", "unrelated");
        let f = |text: &str, who: &str| LogFilter {
            text: text.into(),
            author: who.into(),
            ..Default::default()
        };
        let subjects = |c: Vec<Commit>| c.into_iter().map(|c| c.subject).collect::<Vec<_>>();
        // regex metacharacters are literal
        assert_eq!(
            subjects(run(&r, &f("a.b[1]*", ""), 0, 50)),
            ["fix a.b[1]* thing"]
        );
        // case-insensitive
        assert_eq!(subjects(run(&r, &f("UNRELATED", ""), 0, 50)), ["unrelated"]);
        // the text box searches messages only (git ANDs --grep with --author), the author
        // box is the separate filter
        assert!(run(&r, &f("bob", ""), 0, 50).is_empty());
        // hash prefix: resolved, then shown alone
        let head = r.git(&["rev-parse", "HEAD~2"]).trim().to_string();
        let probe = f(&head[..8], "");
        assert_eq!(probe.hash_probe(), Some(&head[..8]));
        let mut rc = resolve_commit_command(r.path(), &head[..8]);
        for (k, v) in crate::git::testutil::hermetic_env(&r.home()) {
            rc = rc.env(k, v);
        }
        let full = GitService::new()
            .run_checked(&rc, None)
            .unwrap()
            .stdout_str();
        assert_eq!(full.trim(), head);
        let one = run(&r, &probe.for_hash(full.trim()), 0, 50);
        assert_eq!(subjects(one), ["fix a.b[1]* thing"]);
        // author field
        assert_eq!(run(&r, &f("", "alice@example"), 0, 50).len(), 3);
        // a leading dash is just text
        assert!(run(&r, &f("--all", ""), 0, 50).is_empty());
    }

    #[test]
    fn merges_first_parent_refs_and_dates() {
        let r = TestRepo::new();
        r.write("a.txt", "1\n");
        r.commit_all("base");
        r.git(&["switch", "-q", "-c", "side"]);
        r.write("b.txt", "1\n");
        r.commit_all("side work");
        r.git(&["switch", "-q", "main"]);
        r.write("c.txt", "1\n");
        r.commit_all("main work");
        r.git(&["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
        r.git(&["tag", "v1", "HEAD~1"]);

        let all = run(&r, &LogFilter::default(), 0, 50);
        assert_eq!(all.len(), 4);
        let nomerge = run(
            &r,
            &LogFilter {
                show_merges: false,
                ..Default::default()
            },
            0,
            50,
        );
        assert_eq!(nomerge.len(), 3);
        let fp = run(
            &r,
            &LogFilter {
                first_parent: true,
                ..Default::default()
            },
            0,
            50,
        );
        let subj: Vec<_> = fp.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subj, ["merge side", "main work", "base"]);
        // branch selector
        let side = run(
            &r,
            &LogFilter {
                rev: RevChoice::Rev("side".into()),
                ..Default::default()
            },
            0,
            50,
        );
        assert_eq!(side.len(), 2);
        // --all sees the same here, badges carry the tag and HEAD
        let b = badges(&all[0].refs);
        assert!(b.iter().any(|b| b.kind == BadgeKind::Head));
        let tagged = all.iter().find(|c| c.subject == "main work").unwrap();
        assert!(badges(&tagged.refs)
            .iter()
            .any(|b| b.kind == BadgeKind::Tag && b.text == "v1"));
        // dates: everything was committed just now
        let today = r.git(&["log", "-1", "--format=%cd", "--date=short"]);
        let day = today.trim().to_string();
        let on_day = LogFilter {
            date_from: day.clone(),
            date_to: day,
            ..Default::default()
        };
        assert_eq!(run(&r, &on_day, 0, 50).len(), 4);
        let old = LogFilter {
            date_to: "2001-01-01".into(),
            ..Default::default()
        };
        assert!(run(&r, &old, 0, 50).is_empty());
        // file list of the merge: first-parent side
        let svc = GitService::new();
        let (ns, st) = file_list_commands(r.path(), &all[0].hash);
        let mut ns = ns;
        let mut st = st;
        for (k, v) in crate::git::testutil::hermetic_env(&r.home()) {
            ns = ns.env(k.clone(), v.clone());
            st = st.env(k, v);
        }
        let list = parse_file_list(
            &svc.run_checked(&ns, None).unwrap().stdout,
            &svc.run_checked(&st, None).unwrap().stdout,
        );
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].file.path, PathBuf::from("b.txt"));
        assert_eq!((list[0].added, list[0].deleted), (Some(1), Some(0)));
    }

    #[test]
    fn path_history_follows_renames_with_stats() {
        let r = TestRepo::new();
        r.write("old.txt", "a\nb\nc\nd\ne\nf\n");
        r.commit_all("add old");
        r.git(&["mv", "old.txt", "new.txt"]);
        let rename = r.commit_all("rename");
        r.write("new.txt", "a\nb\nc\nd\ne\nf\ng\n");
        r.commit_all("edit new");
        let f = |follow| LogFilter {
            paths: vec![PathBuf::from("new.txt")],
            follow,
            ..Default::default()
        };
        assert_eq!(run(&r, &f(false), 0, 50).len(), 2);
        assert_eq!(run(&r, &f(true), 0, 50).len(), 3);
        let svc = GitService::new();
        let (ns, st) = file_list_commands(r.path(), &rename);
        let list = parse_file_list(
            &svc.run_checked(&ns, None).unwrap().stdout,
            &svc.run_checked(&st, None).unwrap().stdout,
        );
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].letter(), 'R');
        assert_eq!(list[0].file.path, PathBuf::from("new.txt"));
        assert_eq!(list[0].file.orig_path, Some(PathBuf::from("old.txt")));
        assert_eq!((list[0].added, list[0].deleted), (Some(0), Some(0)));
    }

    #[test]
    fn three_thousand_commits_page_through() {
        let r = TestRepo::new();
        // fast-import: 3000 commits in one go
        let mut s = String::new();
        for i in 0..3000 {
            s.push_str(&format!(
                "commit refs/heads/main\ncommitter T <t@x> {} +0000\ndata 8\nc{:06}\n",
                1_600_000_000 + i,
                i
            ));
            if i == 0 {
                s.push_str("M 100644 inline f.txt\ndata 2\nx\n");
            }
            s.push('\n');
        }
        let c = r
            .cmd_in(r.path(), &["fast-import", "--quiet"])
            .stdin(s.into_bytes());
        GitService::new().run_checked(&c, None).unwrap();
        let f = LogFilter::default();
        let mut page = PageState::new(500);
        let mut seen: Vec<String> = Vec::new();
        let mut requests = 0;
        while let Some(req) = page.next_request() {
            requests += 1;
            let got = run(&r, &f, req.skip, req.limit);
            assert!(page.received(req.generation, got.len()));
            seen.extend(got.into_iter().map(|c| c.hash));
        }
        assert_eq!(seen.len(), 3000);
        assert_eq!(requests, 7); // 6 full pages + 1 empty
        let unique: std::collections::HashSet<_> = seen.iter().collect();
        assert_eq!(unique.len(), 3000, "no duplicates or gaps between pages");
        assert!(page.is_exhausted());
    }

    #[test]
    fn cherry_pick_and_conflict_through_git() {
        let r = TestRepo::new();
        r.write("f.txt", "base\n");
        r.commit_all("base");
        r.git(&["switch", "-q", "-c", "other"]);
        r.write("g.txt", "g\n");
        let clean = r.commit_all("add g");
        r.write("f.txt", "other change\n");
        let conflicting = r.commit_all("change f");
        r.git(&["switch", "-q", "main"]);
        r.write("f.txt", "main change\n");
        r.commit_all("main change f");
        let svc = GitService::new();
        let commit_of = |h: &str| {
            let out = r.git(&["log", "-1", "--format=%H"]);
            let _ = out;
            let q = LogQuery {
                revs: RevSelection::Revs(vec![h.to_string()]),
                limit: Some(1),
                ..Default::default()
            };
            let mut cmd = log_command(r.path(), &q);
            for (k, v) in crate::git::testutil::hermetic_env(&r.home()) {
                cmd = cmd.env(k, v);
            }
            parse_log(&svc.run_checked(&cmd, None).unwrap().stdout).remove(0)
        };
        let with_env = |mut c: GitCommand| {
            for (k, v) in crate::git::testutil::hermetic_env(&r.home()) {
                c = c.env(k, v);
            }
            c
        };
        svc.run_checked(
            &with_env(cherry_pick_command(r.path(), &commit_of(&clean))),
            None,
        )
        .unwrap();
        assert!(r.path().join("g.txt").exists());
        let bad = svc
            .run(
                &with_env(cherry_pick_command(r.path(), &commit_of(&conflicting))),
                None,
            )
            .unwrap();
        assert!(!bad.success());
        assert!(mentions_conflict(&bad.stderr_str()) || mentions_conflict(&bad.stdout_str()));
        svc.run_checked(&with_env(cherry_pick_abort_command(r.path())), None)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(r.path().join("f.txt")).unwrap(),
            "main change\n"
        );
    }
}
