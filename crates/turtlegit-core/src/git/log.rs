//! Commit log: command builder, record parser and per-commit changed files.
//!
//! Records are separated by 0x1e and fields by NUL, both of which cannot occur
//! in commit metadata. (Commit messages are free text, but git rejects NULs;
//! a literal 0x1e inside a message would be the only way to confuse the parser.)
//! Parent hashes are included so a UI can lay out a graph later.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use super::GitCommand;

const FORMAT: &str =
    "--format=%x1e%H%x00%P%x00%an%x00%ae%x00%at%x00%aI%x00%cn%x00%ce%x00%ct%x00%D%x00%s%x00%b";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefLabel {
    Head,
    LocalBranch(String),
    RemoteBranch(String),
    Tag(String),
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub hash: String,
    /// Parent hashes, first parent first (empty for a root commit).
    pub parents: Vec<String>,
    pub author_name: String,
    pub author_email: String,
    /// Unix seconds.
    pub author_time: i64,
    /// Strict ISO 8601 with the author's timezone.
    pub author_date: String,
    pub committer_name: String,
    pub committer_email: String,
    pub committer_time: i64,
    pub refs: Vec<RefLabel>,
    pub subject: String,
    pub body: String,
}

impl Commit {
    pub fn short_hash(&self) -> &str {
        &self.hash[..self.hash.len().min(7)]
    }
    pub fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RevSelection {
    #[default]
    Head,
    /// `--all`: every ref.
    All,
    /// Specific revisions/branches/ranges (e.g. `main`, `origin/x..HEAD`).
    Revs(Vec<String>),
}

#[derive(Debug, Clone, Default)]
pub struct LogQuery {
    pub revs: RevSelection,
    pub skip: usize,
    /// `None` = unlimited (avoid on big histories; page instead).
    pub limit: Option<usize>,
    pub paths: Vec<PathBuf>,
    pub author: Option<String>,
    /// Anything git's `--since` accepts (`2 weeks ago`, `2024-01-01`).
    pub since: Option<String>,
    pub until: Option<String>,
    /// Message search (regex, case-insensitive).
    pub grep: Option<String>,
    pub no_merges: bool,
    /// `--topo-order` (needed for graph drawing); default is date order.
    pub topo_order: bool,
    /// `--follow` across renames; only valid with exactly one path.
    pub follow: bool,
}

/// `git log` for `query`, run in `cwd`.
pub fn log_command(cwd: &Path, q: &LogQuery) -> GitCommand {
    let mut a: Vec<std::ffi::OsString> = vec![
        "log".into(),
        FORMAT.into(),
        "--decorate=full".into(),
        "--no-color".into(),
        "--no-show-signature".into(),
    ];
    if q.topo_order {
        a.push("--topo-order".into());
    }
    if q.no_merges {
        a.push("--no-merges".into());
    }
    if q.follow && q.paths.len() == 1 {
        a.push("--follow".into());
    }
    if q.skip > 0 {
        a.push(format!("--skip={}", q.skip).into());
    }
    if let Some(n) = q.limit {
        a.push(format!("--max-count={n}").into());
    }
    if let Some(s) = &q.author {
        a.push(format!("--author={s}").into());
    }
    if let Some(s) = &q.since {
        a.push(format!("--since={s}").into());
    }
    if let Some(s) = &q.until {
        a.push(format!("--until={s}").into());
    }
    if let Some(s) = &q.grep {
        a.push(format!("--grep={s}").into());
        a.push("--regexp-ignore-case".into());
    }
    a.push("--end-of-options".into());
    match &q.revs {
        RevSelection::Head => a.push("HEAD".into()),
        RevSelection::All => {
            a.insert(a.len() - 1, "--all".into());
        }
        RevSelection::Revs(r) => a.extend(r.iter().map(Into::into)),
    }
    if !q.paths.is_empty() {
        a.push("--".into());
        a.extend(q.paths.iter().map(|p| p.as_os_str().to_owned()));
    }
    GitCommand::new(a).cwd(cwd)
}

pub fn parse_log(bytes: &[u8]) -> Vec<Commit> {
    bytes
        .split(|&b| b == 0x1e)
        .filter(|r| !r.iter().all(u8::is_ascii_whitespace))
        .filter_map(parse_record)
        .collect()
}

fn parse_record(rec: &[u8]) -> Option<Commit> {
    let f: Vec<String> = rec
        .splitn(12, |&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    if f.len() < 12 {
        return None;
    }
    Some(Commit {
        hash: f[0].trim().to_string(),
        parents: f[1].split_whitespace().map(str::to_string).collect(),
        author_name: f[2].clone(),
        author_email: f[3].clone(),
        author_time: f[4].parse().unwrap_or(0),
        author_date: f[5].clone(),
        committer_name: f[6].clone(),
        committer_email: f[7].clone(),
        committer_time: f[8].parse().unwrap_or(0),
        refs: parse_decorations(&f[9]),
        subject: f[10].clone(),
        body: f[11].trim_end().to_string(),
    })
}

/// Parse `%D` output produced with `--decorate=full`:
/// `HEAD -> refs/heads/main, tag: refs/tags/v1, refs/remotes/origin/main`.
pub fn parse_decorations(s: &str) -> Vec<RefLabel> {
    let mut out = Vec::new();
    for item in s.split(", ").map(str::trim).filter(|i| !i.is_empty()) {
        if item == "HEAD" {
            out.push(RefLabel::Head);
        } else if let Some(rest) = item.strip_prefix("HEAD -> ") {
            out.push(RefLabel::Head);
            out.push(label_of(rest));
        } else if let Some(t) = item.strip_prefix("tag: ") {
            out.push(RefLabel::Tag(
                t.strip_prefix("refs/tags/").unwrap_or(t).to_string(),
            ));
        } else {
            out.push(label_of(item));
        }
    }
    out
}

fn label_of(r: &str) -> RefLabel {
    if let Some(b) = r.strip_prefix("refs/heads/") {
        RefLabel::LocalBranch(b.to_string())
    } else if let Some(b) = r.strip_prefix("refs/remotes/") {
        RefLabel::RemoteBranch(b.to_string())
    } else if let Some(t) = r.strip_prefix("refs/tags/") {
        RefLabel::Tag(t.to_string())
    } else {
        RefLabel::Other(r.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Unmerged,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub status: ChangeStatus,
    /// Similarity percent for renames/copies.
    pub score: Option<u8>,
    pub path: PathBuf,
    pub orig_path: Option<PathBuf>,
}

/// Files changed by a commit (first-parent diff for merges, whole tree for the root commit).
pub fn changed_files_command(cwd: &Path, hash: &str) -> GitCommand {
    GitCommand::new([
        "show",
        "--format=",
        "--first-parent",
        "-z",
        "--name-status",
        "-M",
        "--no-color",
        "--end-of-options",
        hash,
    ])
    .cwd(cwd)
}

/// Parse `--name-status -z` output (also valid for `diff`, `diff-tree`).
pub fn parse_name_status_z(bytes: &[u8]) -> Vec<ChangedFile> {
    let mut toks = bytes.split(|&b| b == 0).filter(|t| !t.is_empty());
    let mut out = Vec::new();
    let p = |b: &[u8]| PathBuf::from(OsStr::from_bytes(b));
    while let Some(st) = toks.next() {
        let status = match st[0] {
            b'A' => ChangeStatus::Added,
            b'M' => ChangeStatus::Modified,
            b'D' => ChangeStatus::Deleted,
            b'R' => ChangeStatus::Renamed,
            b'C' => ChangeStatus::Copied,
            b'T' => ChangeStatus::TypeChanged,
            b'U' => ChangeStatus::Unmerged,
            _ => ChangeStatus::Unknown,
        };
        let score = std::str::from_utf8(&st[1..])
            .ok()
            .and_then(|s| s.parse().ok());
        if matches!(status, ChangeStatus::Renamed | ChangeStatus::Copied) {
            let (Some(old), Some(new)) = (toks.next(), toks.next()) else {
                break;
            };
            out.push(ChangedFile {
                status,
                score,
                path: p(new),
                orig_path: Some(p(old)),
            });
        } else {
            let Some(path) = toks.next() else { break };
            out.push(ChangedFile {
                status,
                score,
                path: p(path),
                orig_path: None,
            });
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::octal_escapes)] // NUL separators in byte fixtures
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::git::GitService;

    fn run_log(r: &TestRepo, q: &LogQuery) -> Vec<Commit> {
        let out = GitService::new()
            .run_checked(&log_command(r.path(), q), None)
            .unwrap();
        parse_log(&out.stdout)
    }

    #[test]
    fn decorations_fixture() {
        let d = parse_decorations(
            "HEAD -> refs/heads/main, tag: refs/tags/v1.0, refs/remotes/origin/main, refs/remotes/origin/HEAD, refs/stash",
        );
        assert_eq!(
            d,
            vec![
                RefLabel::Head,
                RefLabel::LocalBranch("main".into()),
                RefLabel::Tag("v1.0".into()),
                RefLabel::RemoteBranch("origin/main".into()),
                RefLabel::RemoteBranch("origin/HEAD".into()),
                RefLabel::Other("refs/stash".into()),
            ]
        );
        assert_eq!(parse_decorations("HEAD"), vec![RefLabel::Head]);
        assert!(parse_decorations("").is_empty());
    }

    #[test]
    fn record_fixture() {
        let rec = "\x1eaaaa\0bbbb cccc\0N\0n@x\0100\02020-01-01T00:00:00+00:00\0C\0c@x\0200\0HEAD -> refs/heads/m\0subj ect\0line1\nline2\n\n";
        let c = parse_log(rec.as_bytes());
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].parents, vec!["bbbb", "cccc"]);
        assert!(c[0].is_merge());
        assert_eq!(c[0].subject, "subj ect");
        assert_eq!(c[0].body, "line1\nline2");
        assert_eq!(c[0].committer_time, 200);
        assert_eq!(c[0].short_hash(), "aaaa");
    }

    #[test]
    fn name_status_fixture() {
        let f = parse_name_status_z(b"M\0a b\0A\0n\nl\0R095\0old\0new\0D\0gone\0");
        assert_eq!(f.len(), 4);
        assert_eq!(f[1].path, PathBuf::from("n\nl"));
        assert_eq!(f[2].status, ChangeStatus::Renamed);
        assert_eq!(f[2].score, Some(95));
        assert_eq!(f[2].orig_path, Some(PathBuf::from("old")));
        assert_eq!(f[3].status, ChangeStatus::Deleted);
    }

    fn history() -> TestRepo {
        let r = TestRepo::new();
        r.write("a.txt", "a\n");
        r.git(&["add", "-A"]);
        r.git(&[
            "commit",
            "-q",
            "-m",
            "first: ünï",
            "-m",
            "body para 1\n\nbody para 2",
        ]);
        r.write("b.txt", "b\n");
        r.commit_all("second");
        r.git(&["tag", "-a", "v1", "-m", "release"]);
        r.git(&["checkout", "-q", "-b", "side"]);
        r.write("c.txt", "c\n");
        r.git(&["add", "-A"]);
        r.git(&[
            "commit",
            "-q",
            "--author=Other Dev <other@example.com>",
            "-m",
            "side work",
        ]);
        r.git(&["checkout", "-q", "main"]);
        r.write("d.txt", "d\n");
        r.commit_all("main work");
        r.git(&["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
        r
    }

    #[test]
    fn log_real_repo_fields_paging_and_filters() {
        let r = history();
        let all = run_log(&r, &LogQuery::default());
        let subjects: Vec<_> = all.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects.len(), 5);
        assert_eq!(subjects[0], "merge side");
        assert!(all[0].is_merge());
        assert_eq!(all[0].parents.len(), 2);
        assert!(all[0].refs.contains(&RefLabel::Head));
        assert!(all[0].refs.contains(&RefLabel::LocalBranch("main".into())));
        let first = all.last().unwrap();
        assert_eq!(first.subject, "first: ünï");
        assert_eq!(first.body, "body para 1\n\nbody para 2");
        assert!(first.parents.is_empty());
        assert_eq!(first.author_name, "Test Author");
        assert!(first.author_time > 1_000_000_000);
        let second = all.iter().find(|c| c.subject == "second").unwrap();
        assert!(second.refs.contains(&RefLabel::Tag("v1".into())));

        // paging
        let page = run_log(
            &r,
            &LogQuery {
                skip: 1,
                limit: Some(2),
                ..Default::default()
            },
        );
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].hash, all[1].hash);

        // filters
        let by_path = run_log(
            &r,
            &LogQuery {
                paths: vec![PathBuf::from("b.txt")],
                ..Default::default()
            },
        );
        assert_eq!(by_path.len(), 1);
        assert_eq!(by_path[0].subject, "second");
        let grep = run_log(
            &r,
            &LogQuery {
                grep: Some("SIDE".into()),
                ..Default::default()
            },
        );
        assert_eq!(grep.len(), 2); // "side work" and "merge side"
        let nomerge = run_log(
            &r,
            &LogQuery {
                no_merges: true,
                topo_order: true,
                ..Default::default()
            },
        );
        assert_eq!(nomerge.len(), 4);
        let auth = run_log(
            &r,
            &LogQuery {
                author: Some("nobody".into()),
                ..Default::default()
            },
        );
        assert!(auth.is_empty());
        let auth = run_log(
            &r,
            &LogQuery {
                author: Some("other@example".into()),
                ..Default::default()
            },
        );
        assert_eq!(auth.len(), 1);
        assert_eq!(auth[0].subject, "side work");
        assert_eq!(auth[0].author_name, "Other Dev");
        let until = run_log(
            &r,
            &LogQuery {
                until: Some("2000-01-01".into()),
                ..Default::default()
            },
        );
        assert!(until.is_empty());
        let since = run_log(
            &r,
            &LogQuery {
                since: Some("2000-01-01".into()),
                ..Default::default()
            },
        );
        assert_eq!(since.len(), 5);
        let branch = run_log(
            &r,
            &LogQuery {
                revs: RevSelection::Revs(vec!["side".into()]),
                ..Default::default()
            },
        );
        assert_eq!(branch.len(), 3); // first, second, side work
        let everything = run_log(
            &r,
            &LogQuery {
                revs: RevSelection::All,
                ..Default::default()
            },
        );
        assert_eq!(everything.len(), 5);
    }

    #[test]
    fn option_like_rev_is_not_an_option() {
        let r = history();
        let out = GitService::new()
            .run(
                &log_command(
                    r.path(),
                    &LogQuery {
                        revs: RevSelection::Revs(vec!["--output=/tmp/should-not-exist".into()]),
                        ..Default::default()
                    },
                ),
                None,
            )
            .unwrap();
        assert!(!out.success());
    }

    #[test]
    fn changed_files_with_rename_merge_and_root() {
        let r = TestRepo::new();
        r.write("sp ace.txt", "line one\nline two\nline three\nline four\n");
        r.write("keep.txt", "k\n");
        let root = r.commit_all("root");
        r.git(&["mv", "--", "sp ace.txt", "-moved\nname.txt"]);
        r.write("added.txt", "x\n");
        r.git(&["rm", "-q", "keep.txt"]);
        let c2 = r.commit_all("changes");
        let svc = GitService::new();

        let out = svc
            .run_checked(&changed_files_command(r.path(), &root), None)
            .unwrap();
        let files = parse_name_status_z(&out.stdout);
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|f| f.status == ChangeStatus::Added));

        let out = svc
            .run_checked(&changed_files_command(r.path(), &c2), None)
            .unwrap();
        let files = parse_name_status_z(&out.stdout);
        assert_eq!(files.len(), 3);
        let ren = files
            .iter()
            .find(|f| f.status == ChangeStatus::Renamed)
            .unwrap();
        assert_eq!(ren.path, PathBuf::from("-moved\nname.txt"));
        assert_eq!(ren.orig_path, Some(PathBuf::from("sp ace.txt")));
        assert!(ren.score.unwrap() >= 50);
        assert!(files.iter().any(|f| f.status == ChangeStatus::Deleted));

        // merge commit: first-parent diff lists what the merge brought in
        r.git(&["checkout", "-q", "-b", "side", &root]);
        r.write("side.txt", "s\n");
        r.commit_all("side");
        r.git(&["checkout", "-q", "main"]);
        r.git(&["merge", "-q", "--no-ff", "-m", "m", "side"]);
        let m = r.git(&["rev-parse", "HEAD"]).trim().to_string();
        let out = svc
            .run_checked(&changed_files_command(r.path(), &m), None)
            .unwrap();
        let files = parse_name_status_z(&out.stdout);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, PathBuf::from("side.txt"));
    }
}
