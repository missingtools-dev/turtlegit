//! Commit search and revision resolution for the "choose a commit" dialogs.
//!
//! * [`resolve_commit`] checks what the user typed (`git rev-parse --verify <x>^{commit}`) and
//!   returns the full id plus a one-line description, or a clear error (unknown, ambiguous,
//!   not a commit).
//! * [`SearchFilter`] + [`build_command`] + [`search_page`] drive `git log` with date range,
//!   branch scope, message text (fixed string, case-insensitive; optionally every word),
//!   author and path filters, one page at a time (`limit` + "load more" via `skip`).
//! * [`parse_date`] turns forgiving date input (`2024-1-5`, `5.1.2024`, `2024/01`, `2024`,
//!   `2 weeks ago`, `yesterday`, optional `HH:MM`) into what `git log --since/--until` takes.
//!   A date-only `until` covers the whole day.
//!
//! The date filter is git's: it compares the *commit* (committer) date, which equals the shown
//! author date unless the commit was amended or rebased.

use std::path::{Path, PathBuf};

use super::log::{log_command, parse_log, Commit, LogQuery, RefLabel, RevSelection};
use super::{GitCommand, GitError, GitService};
use crate::tasks::TaskContext;

// ---------------------------------------------------------------------------------------------
// Revision resolution
// ---------------------------------------------------------------------------------------------

/// A revision that resolved to a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRev {
    /// Full 40 (or 64) hex digit id.
    pub hash: String,
    pub short: String,
    pub subject: String,
    pub author: String,
    /// `YYYY-MM-DD HH:MM` (author's time zone).
    pub date: String,
}

impl ResolvedRev {
    /// `a1b2c3d  Subject (Author, 2024-01-03 10:00)`.
    pub fn describe(&self) -> String {
        format!(
            "{}  {} ({}, {})",
            self.short, self.subject, self.author, self.date
        )
    }
}

/// Reject input that cannot be a revision before it reaches git (options, empty, control chars).
pub fn check_rev_text(text: &str) -> Result<&str, String> {
    let t = text.trim();
    if t.is_empty() {
        return Err("Enter a branch, tag or commit id".into());
    }
    if t.starts_with('-') {
        return Err("A revision cannot start with '-'".into());
    }
    if t.chars().any(|c| c.is_control()) {
        return Err("The revision contains control characters".into());
    }
    Ok(t)
}

pub fn rev_parse_command(cwd: &Path, rev: &str) -> GitCommand {
    GitCommand::new(["rev-parse", "--verify", &format!("{rev}^{{commit}}")]).cwd(cwd)
}

/// Map git's complaint about `rev` to a sentence for the user.
pub fn explain_rev_error(rev: &str, stderr: &str) -> String {
    let lower = stderr.to_lowercase();
    if lower.contains("ambiguous") {
        format!("'{rev}' is ambiguous: type more characters of the commit id")
    } else if lower.contains("not a git repository") {
        "Not a git repository".into()
    } else if lower.contains("not a commit") || lower.contains("bad object") {
        format!("'{rev}' is not a commit")
    } else {
        format!("'{rev}' is not a known branch, tag or commit")
    }
}

/// Resolve `text` to a commit. Blocking: run from a worker.
/// `Ok(Err(msg))` is a user-facing problem with the input, `Err` a failure to run git.
pub fn resolve_commit(
    svc: &GitService,
    cwd: &Path,
    text: &str,
    ctx: Option<&TaskContext>,
) -> Result<Result<ResolvedRev, String>, GitError> {
    let rev = match check_rev_text(text) {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    let out = svc.run(&rev_parse_command(cwd, rev), ctx)?;
    if !out.success() {
        return Ok(Err(explain_rev_error(rev, &out.stderr_str())));
    }
    let hash = out.stdout_str().trim().to_string();
    let show = GitCommand::new([
        "log",
        "-1",
        "--no-color",
        "--format=%H%x00%h%x00%an%x00%aI%x00%s",
        &hash,
    ])
    .cwd(cwd);
    let out = svc.run_checked(&show, ctx)?;
    Ok(Ok(parse_resolved(&out.stdout_str()).unwrap_or(
        ResolvedRev {
            short: hash.chars().take(7).collect(),
            hash,
            subject: String::new(),
            author: String::new(),
            date: String::new(),
        },
    )))
}

fn parse_resolved(s: &str) -> Option<ResolvedRev> {
    let f: Vec<&str> = s.trim_end_matches('\n').splitn(5, '\0').collect();
    if f.len() < 5 {
        return None;
    }
    Some(ResolvedRev {
        hash: f[0].to_string(),
        short: f[1].to_string(),
        author: f[2].to_string(),
        date: short_date(f[3]),
        subject: f[4].to_string(),
    })
}

/// `2024-01-03T10:00:05+01:00` -> `2024-01-03 10:00`.
pub fn short_date(iso: &str) -> String {
    iso.chars()
        .take(16)
        .map(|c| if c == 'T' { ' ' } else { c })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    /// Start of the period: a missing time becomes 00:00:00.
    Since,
    /// End of the period: a date without time covers the whole day (23:59:59).
    Until,
}

fn days_in_month(y: u32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
    }
}

fn num(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Year, month, optional day from the date part. Separators `-`, `.`, `/`; `YYYY-M-D`,
/// `D.M.YYYY`, `YYYYMMDD`, `YYYY-MM`, `YYYY`.
fn parse_ymd(s: &str) -> Option<(u32, Option<u32>, Option<u32>)> {
    if s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()) {
        return Some((num(&s[..4])?, Some(num(&s[4..6])?), Some(num(&s[6..])?)));
    }
    let parts: Vec<&str> = s.split(['-', '.', '/']).collect();
    match parts.as_slice() {
        [y] if y.len() == 4 => Some((num(y)?, None, None)),
        [a, b] if a.len() == 4 => Some((num(a)?, Some(num(b)?), None)),
        [a, b, c] if a.len() == 4 => Some((num(a)?, Some(num(b)?), Some(num(c)?))),
        [a, b, c] if c.len() == 4 => Some((num(c)?, Some(num(b)?), Some(num(a)?))),
        _ => None,
    }
}

fn parse_hms(s: &str, bound: Bound) -> Option<(u32, u32, u32)> {
    let p: Vec<&str> = s.split(':').collect();
    let default_sec = if bound == Bound::Until { 59 } else { 0 };
    let (h, m, sec) = match p.as_slice() {
        [h, m] => (num(h)?, num(m)?, default_sec),
        [h, m, s] => (num(h)?, num(m)?, num(s)?),
        _ => return None,
    };
    (h < 24 && m < 60 && sec < 60).then_some((h, m, sec))
}

fn is_relative(l: &str) -> bool {
    matches!(l, "now" | "today" | "yesterday" | "midnight" | "noon")
        || (l.ends_with(" ago")
            && l.split_whitespace().count() >= 3
            && l.chars().next().is_some_and(|c| c.is_ascii_digit()))
}

/// Normalise forgiving date input; see the module docs. The result is either
/// `YYYY-MM-DD HH:MM:SS` or the relative expression unchanged.
pub fn parse_date(input: &str, bound: Bound) -> Result<String, String> {
    let bad = || {
        format!(
            "'{}' is not a date; use YYYY-MM-DD (optionally HH:MM), or e.g. '2 weeks ago'",
            input.trim()
        )
    };
    let t = input.trim();
    let lower = t.to_lowercase();
    if is_relative(&lower) {
        return Ok(lower);
    }
    let mut it = t.splitn(2, |c: char| c == 'T' || c.is_whitespace());
    let date_part = it.next().unwrap_or("");
    let time_part = it.next().map(str::trim).filter(|s| !s.is_empty());
    let (y, m, d) = parse_ymd(date_part).ok_or_else(bad)?;
    if !(1..=9999).contains(&y) {
        return Err(bad());
    }
    let m = m.unwrap_or(if bound == Bound::Since { 1 } else { 12 });
    if !(1..=12).contains(&m) {
        return Err(format!("'{}': the month must be 1 to 12", t));
    }
    let dim = days_in_month(y, m);
    let day = match d {
        Some(d) if (1..=dim).contains(&d) => d,
        Some(_) => return Err(format!("'{t}': there is no such day in that month")),
        None if bound == Bound::Since => 1,
        None => dim,
    };
    let (h, mi, s) = match time_part {
        Some(tp) => parse_hms(tp, bound).ok_or_else(bad)?,
        None if bound == Bound::Since => (0, 0, 0),
        None => (23, 59, 59),
    };
    Ok(format!("{y:04}-{m:02}-{day:02} {h:02}:{mi:02}:{s:02}"))
}

// ---------------------------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SearchScope {
    /// The checked-out commit's history.
    #[default]
    Head,
    /// Every ref (`--all`).
    All,
    /// One branch / tag / revision.
    Rev(String),
}

#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub scope: SearchScope,
    /// Raw user input, empty = no bound. See [`parse_date`].
    pub since: String,
    pub until: String,
    /// Text in the commit message (fixed string, case-insensitive).
    pub message: String,
    /// Split `message` at spaces and require every word (otherwise it is one phrase).
    pub all_words: bool,
    pub author: String,
    /// Repository-relative path or glob the commit touched.
    pub path: String,
    pub hide_merges: bool,
}

/// Validated, ready to run.
pub fn build_command(
    cwd: &Path,
    f: &SearchFilter,
    skip: usize,
    limit: usize,
) -> Result<GitCommand, String> {
    let opt = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
    let since = match opt(&f.since) {
        Some(s) => Some(parse_date(&s, Bound::Since)?),
        None => None,
    };
    let until = match opt(&f.until) {
        Some(s) => Some(parse_date(&s, Bound::Until)?),
        None => None,
    };
    if let (Some(a), Some(b)) = (&since, &until) {
        let abs =
            |s: &str| s.as_bytes().first().is_some_and(u8::is_ascii_digit) && !s.contains("ago");
        if abs(a) && abs(b) && a > b {
            return Err("The 'since' date is after the 'until' date".into());
        }
    }
    let revs = match &f.scope {
        SearchScope::Head => RevSelection::Head,
        SearchScope::All => RevSelection::All,
        SearchScope::Rev(r) => RevSelection::Revs(vec![check_rev_text(r)?.to_string()]),
    };
    let q = LogQuery {
        revs,
        skip,
        limit: Some(limit),
        paths: opt(&f.path).map(PathBuf::from).into_iter().collect(),
        author: opt(&f.author),
        since,
        until,
        grep: None,
        no_merges: f.hide_merges,
        ..LogQuery::default()
    };
    let mut cmd = log_command(cwd, &q);
    let mut extra: Vec<std::ffi::OsString> = Vec::new();
    if q.author.is_some() || opt(&f.message).is_some() {
        extra.push("--fixed-strings".into());
        extra.push("--regexp-ignore-case".into());
    }
    if let Some(m) = opt(&f.message) {
        if f.all_words {
            for w in m.split_whitespace() {
                extra.push(format!("--grep={w}").into());
            }
            extra.push("--all-match".into());
        } else {
            extra.push(format!("--grep={m}").into());
        }
    }
    let at = cmd
        .args
        .iter()
        .position(|a| a == "--end-of-options")
        .unwrap_or(cmd.args.len());
    cmd.args.splice(at..at, extra);
    Ok(cmd)
}

/// One result row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub hash: String,
    pub short: String,
    pub subject: String,
    pub author: String,
    /// `YYYY-MM-DD HH:MM`.
    pub date: String,
    /// `main, v1.0, origin/dev` (HEAD marker, local/remote branches, tags).
    pub refs: String,
}

pub fn hit_of(c: &Commit) -> SearchHit {
    let refs: Vec<String> = c
        .refs
        .iter()
        .filter_map(|r| match r {
            RefLabel::Head => None,
            RefLabel::LocalBranch(n) | RefLabel::RemoteBranch(n) | RefLabel::Tag(n) => {
                Some(n.clone())
            }
            RefLabel::Other(_) => None,
        })
        .filter(|n| !n.ends_with("/HEAD"))
        .collect();
    SearchHit {
        hash: c.hash.clone(),
        short: c.short_hash().to_string(),
        subject: c.subject.clone(),
        author: c.author_name.clone(),
        date: short_date(&c.author_date),
        refs: refs.join(", "),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    /// There are more results after this page.
    pub more: bool,
}

/// Run one page of the search (`limit` rows starting at `skip`). Blocking: call from a worker.
/// The outer error is a problem with the filter, the inner one git failing.
pub fn search_page(
    svc: &GitService,
    cwd: &Path,
    f: &SearchFilter,
    skip: usize,
    limit: usize,
    ctx: Option<&TaskContext>,
) -> Result<SearchPage, String> {
    let cmd = build_command(cwd, f, skip, limit + 1)?;
    let out = svc.run(&cmd, ctx).map_err(|e| e.to_string())?;
    if !out.success() {
        let e = out.stderr_str();
        let first = e.lines().next().unwrap_or("git log failed").to_string();
        // An empty repository / unknown branch is a plain "no results" or a clear error.
        if e.contains("does not have any commits") || e.contains("'HEAD'") {
            return Ok(SearchPage::default());
        }
        return Err(first);
    }
    let mut hits: Vec<SearchHit> = parse_log(&out.stdout).iter().map(hit_of).collect();
    let more = hits.len() > limit;
    hits.truncate(limit);
    Ok(SearchPage { hits, more })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;

    fn d(s: &str, b: Bound) -> Result<String, String> {
        parse_date(s, b)
    }

    #[test]
    fn dates_are_forgiving() {
        use Bound::{Since, Until};
        assert_eq!(d("2024-01-05", Since).unwrap(), "2024-01-05 00:00:00");
        assert_eq!(d("2024-01-05", Until).unwrap(), "2024-01-05 23:59:59");
        assert_eq!(d(" 2024-1-5 ", Since).unwrap(), "2024-01-05 00:00:00");
        assert_eq!(d("2024/01/05", Since).unwrap(), "2024-01-05 00:00:00");
        assert_eq!(d("5.1.2024", Since).unwrap(), "2024-01-05 00:00:00");
        assert_eq!(d("20240105", Until).unwrap(), "2024-01-05 23:59:59");
        assert_eq!(d("2024-02", Until).unwrap(), "2024-02-29 23:59:59");
        assert_eq!(d("2023-02", Until).unwrap(), "2023-02-28 23:59:59");
        assert_eq!(d("2024", Since).unwrap(), "2024-01-01 00:00:00");
        assert_eq!(d("2024", Until).unwrap(), "2024-12-31 23:59:59");
        assert_eq!(d("2024-01-05 9:30", Since).unwrap(), "2024-01-05 09:30:00");
        assert_eq!(d("2024-01-05T09:30", Until).unwrap(), "2024-01-05 09:30:59");
        assert_eq!(
            d("2024-01-05 09:30:15", Until).unwrap(),
            "2024-01-05 09:30:15"
        );
        assert_eq!(d("2 weeks ago", Since).unwrap(), "2 weeks ago");
        assert_eq!(d("Yesterday", Since).unwrap(), "yesterday");
    }

    #[test]
    fn bad_dates_are_rejected() {
        use Bound::Since;
        for s in [
            "banana",
            "2024-13-01",
            "2024-02-30",
            "2023-02-29",
            "2024-01-05 25:00",
            "2024-01-05 10",
            "01-02",
            "weeks ago",
            "2024-00-10",
            "0000-01-01",
        ] {
            assert!(d(s, Since).is_err(), "{s} should be rejected");
        }
        assert!(d("2024-02-29", Since).is_ok());
    }

    #[test]
    fn rev_text_checks() {
        assert!(check_rev_text("").is_err());
        assert!(check_rev_text("  ").is_err());
        assert!(check_rev_text("--all").is_err());
        assert!(check_rev_text("a\nb").is_err());
        assert_eq!(check_rev_text(" abc123 ").unwrap(), "abc123");
    }

    /// main: c1(Jan 10, "Initial import") c2(Feb 15, "Fix parser bug", Bob, src/p.txt)
    ///       c3(Mar 20, "Add feature: parser cache"), tag v1 at c2;
    /// dev (from c2): d1(Feb 20, "Experimental parser rewrite").
    fn fixture() -> (TestRepo, Vec<String>) {
        let r = TestRepo::new();
        r.write("a.txt", "1");
        let c1 = r.commit_all_at("Initial import", "2024-01-10T12:00:00+0000");
        r.write("src/p.txt", "1");
        let c2 = r.commit_all_by("Fix parser bug", "2024-02-15T12:00:00+0000", "Bob Builder");
        r.git(&["tag", "v1"]);
        r.git(&["checkout", "-q", "-b", "dev"]);
        r.write("dev.txt", "1");
        let d1 = r.commit_all_at("Experimental parser rewrite", "2024-02-20T12:00:00+0000");
        r.git(&["checkout", "-q", "main"]);
        r.write("a.txt", "3");
        let c3 = r.commit_all_at("Add feature: parser cache", "2024-03-20T12:00:00+0000");
        (r, vec![c1, c2, c3, d1])
    }

    fn page(r: &TestRepo, f: &SearchFilter, skip: usize, limit: usize) -> SearchPage {
        search_page(&GitService::new(), r.path(), f, skip, limit, None).unwrap()
    }

    fn subjects(p: &SearchPage) -> Vec<&str> {
        p.hits.iter().map(|h| h.subject.as_str()).collect()
    }

    #[test]
    fn resolve_full_short_ref_and_errors() {
        let (r, ids) = fixture();
        let svc = GitService::new();
        let ok = |t: &str| resolve_commit(&svc, r.path(), t, None).unwrap();
        let full = ok(&ids[0]).unwrap();
        assert_eq!(full.hash, ids[0]);
        assert_eq!(full.subject, "Initial import");
        assert_eq!(full.date, "2024-01-10 12:00");
        assert!(full.describe().contains("Initial import"));
        let short = ok(&ids[0][..8]).unwrap();
        assert_eq!(short.hash, ids[0]);
        assert_eq!(ok("v1").unwrap().hash, ids[1]);
        assert_eq!(ok("main~1").unwrap().hash, ids[1]);
        assert_eq!(ok("dev").unwrap().hash, ids[3]);
        let e = ok("deadbeefdeadbeef").unwrap_err();
        assert!(e.contains("not a known"), "{e}");
        assert!(ok("").is_err());
        assert!(ok("--help").is_err());
        // a tree id is not a commit
        let tree = r.git(&["rev-parse", "HEAD^{tree}"]).trim().to_string();
        assert!(ok(&tree).is_err());
    }

    #[test]
    fn resolve_annotated_tag_peels() {
        let (r, ids) = fixture();
        r.git(&["tag", "-a", "v2", "-m", "release", &ids[2]]);
        let got = resolve_commit(&GitService::new(), r.path(), "v2", None)
            .unwrap()
            .unwrap();
        assert_eq!(got.hash, ids[2]);
    }

    #[test]
    fn ambiguous_abbreviation_is_reported() {
        // Git needs a real collision to report this; check the message mapping.
        let msg = explain_rev_error("abcd", "error: short object ID abcd is ambiguous");
        assert!(msg.contains("ambiguous"));
        assert!(explain_rev_error("x", "fatal: Needed a single revision").contains("not a known"));
    }

    #[test]
    fn search_all_on_head() {
        let (r, _) = fixture();
        let p = page(&r, &SearchFilter::default(), 0, 50);
        assert_eq!(
            subjects(&p),
            [
                "Add feature: parser cache",
                "Fix parser bug",
                "Initial import"
            ]
        );
        assert!(!p.more);
        assert_eq!(p.hits[0].date, "2024-03-20 12:00");
        assert_eq!(p.hits[0].short.len(), 7);
        assert_eq!(p.hits[0].refs, "main");
        assert!(p.hits[1].refs.contains("v1"));
    }

    #[test]
    fn search_by_message_case_insensitive_fixed() {
        let (r, _) = fixture();
        let f = SearchFilter {
            message: "PARSER".into(),
            ..Default::default()
        };
        assert_eq!(
            subjects(&page(&r, &f, 0, 50)),
            ["Add feature: parser cache", "Fix parser bug"]
        );
        // regex characters are literal
        let f = SearchFilter {
            message: "feature: parser".into(),
            ..Default::default()
        };
        assert_eq!(
            subjects(&page(&r, &f, 0, 50)),
            ["Add feature: parser cache"]
        );
        let f = SearchFilter {
            message: "pars.r".into(),
            ..Default::default()
        };
        assert!(page(&r, &f, 0, 50).hits.is_empty());
    }

    #[test]
    fn search_words_phrase_vs_all() {
        let (r, _) = fixture();
        // as a phrase "parser feature" matches nothing
        let mut f = SearchFilter {
            message: "parser feature".into(),
            ..Default::default()
        };
        assert!(page(&r, &f, 0, 50).hits.is_empty());
        // every word, any order
        f.all_words = true;
        assert_eq!(
            subjects(&page(&r, &f, 0, 50)),
            ["Add feature: parser cache"]
        );
        f.message = "parser bug".into();
        assert_eq!(subjects(&page(&r, &f, 0, 50)), ["Fix parser bug"]);
    }

    #[test]
    fn search_by_author_and_combined() {
        let (r, _) = fixture();
        let f = SearchFilter {
            author: "bob".into(),
            ..Default::default()
        };
        assert_eq!(subjects(&page(&r, &f, 0, 50)), ["Fix parser bug"]);
        let f = SearchFilter {
            author: "bob".into(),
            message: "initial".into(),
            ..Default::default()
        };
        assert!(page(&r, &f, 0, 50).hits.is_empty());
        let f = SearchFilter {
            author: "bob".into(),
            message: "parser".into(),
            all_words: true,
            ..Default::default()
        };
        assert_eq!(subjects(&page(&r, &f, 0, 50)), ["Fix parser bug"]);
    }

    #[test]
    fn search_by_date_range() {
        let (r, _) = fixture();
        let f = SearchFilter {
            since: "2024-02-01".into(),
            until: "2024-03-01".into(),
            ..Default::default()
        };
        assert_eq!(subjects(&page(&r, &f, 0, 50)), ["Fix parser bug"]);
        // until a date-only value includes that whole day
        let f = SearchFilter {
            until: "2024-01-10".into(),
            ..Default::default()
        };
        assert_eq!(subjects(&page(&r, &f, 0, 50)), ["Initial import"]);
        let f = SearchFilter {
            since: "2024-03-20".into(),
            ..Default::default()
        };
        assert_eq!(
            subjects(&page(&r, &f, 0, 50)),
            ["Add feature: parser cache"]
        );
        // forgiving format
        let f = SearchFilter {
            since: "1.3.2024".into(),
            ..Default::default()
        };
        assert_eq!(
            subjects(&page(&r, &f, 0, 50)),
            ["Add feature: parser cache"]
        );
    }

    #[test]
    fn bad_filters_are_errors() {
        let (r, _) = fixture();
        let svc = GitService::new();
        let run = |f: &SearchFilter| search_page(&svc, r.path(), f, 0, 10, None);
        let f = SearchFilter {
            since: "nope".into(),
            ..Default::default()
        };
        assert!(run(&f).unwrap_err().contains("not a date"));
        let f = SearchFilter {
            since: "2024-03-01".into(),
            until: "2024-02-01".into(),
            ..Default::default()
        };
        assert!(run(&f).unwrap_err().contains("after"));
        let f = SearchFilter {
            scope: SearchScope::Rev("--output=x".into()),
            ..Default::default()
        };
        assert!(run(&f).is_err());
        let f = SearchFilter {
            scope: SearchScope::Rev("nobranch".into()),
            ..Default::default()
        };
        assert!(run(&f).is_err());
    }

    #[test]
    fn search_scope_branch_and_all() {
        let (r, _) = fixture();
        let f = SearchFilter {
            message: "parser".into(),
            ..Default::default()
        };
        // current branch (main) does not see the dev commit
        assert_eq!(page(&r, &f, 0, 50).hits.len(), 2);
        let f_dev = SearchFilter {
            scope: SearchScope::Rev("dev".into()),
            message: "parser".into(),
            ..Default::default()
        };
        assert_eq!(
            subjects(&page(&r, &f_dev, 0, 50)),
            ["Experimental parser rewrite", "Fix parser bug"]
        );
        let f_all = SearchFilter {
            scope: SearchScope::All,
            message: "parser".into(),
            ..Default::default()
        };
        let p = page(&r, &f_all, 0, 50);
        assert_eq!(p.hits.len(), 3);
        assert!(p.hits.iter().any(|h| h.refs.contains("dev")));
        let f_tag = SearchFilter {
            scope: SearchScope::Rev("v1".into()),
            ..Default::default()
        };
        assert_eq!(
            subjects(&page(&r, &f_tag, 0, 50)),
            ["Fix parser bug", "Initial import"]
        );
    }

    #[test]
    fn search_path_filter() {
        let (r, _) = fixture();
        let f = SearchFilter {
            path: "src".into(),
            ..Default::default()
        };
        assert_eq!(subjects(&page(&r, &f, 0, 50)), ["Fix parser bug"]);
        let f = SearchFilter {
            path: "a.txt".into(),
            ..Default::default()
        };
        assert_eq!(
            subjects(&page(&r, &f, 0, 50)),
            ["Add feature: parser cache", "Initial import"]
        );
    }

    #[test]
    fn paging_with_load_more() {
        let (r, _) = fixture();
        let f = SearchFilter::default();
        let p1 = page(&r, &f, 0, 2);
        assert_eq!(p1.hits.len(), 2);
        assert!(p1.more);
        let p2 = page(&r, &f, 2, 2);
        assert_eq!(subjects(&p2), ["Initial import"]);
        assert!(!p2.more);
        let exact = page(&r, &f, 0, 3);
        assert_eq!(exact.hits.len(), 3);
        assert!(!exact.more);
    }

    #[test]
    fn hide_merges() {
        let (r, _) = fixture();
        r.git(&["merge", "-q", "--no-ff", "-m", "Merge dev", "dev"]);
        let f = SearchFilter::default();
        assert_eq!(subjects(&page(&r, &f, 0, 50))[0], "Merge dev");
        let f = SearchFilter {
            hide_merges: true,
            ..Default::default()
        };
        let p = page(&r, &f, 0, 50);
        assert!(!subjects(&p).contains(&"Merge dev"));
        assert!(subjects(&p).contains(&"Experimental parser rewrite"));
    }

    #[test]
    fn empty_repository_has_no_results() {
        let r = TestRepo::new();
        let p = page(&r, &SearchFilter::default(), 0, 10);
        assert!(p.hits.is_empty());
    }
}
