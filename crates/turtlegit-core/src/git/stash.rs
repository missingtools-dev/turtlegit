//! Stash (step 2.13): list parsing, per-stash file lists, and command builders for push,
//! apply, pop, drop and branch. Parsing and building are pure; running is up to the caller.

use std::path::Path;

use super::{GitCommand, GitService};

const US: char = '\u{1f}';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashEntry {
    pub index: usize,
    /// `stash@{n}`.
    pub refname: String,
    /// Commit id of the stash (to detect a list that changed under the dialog).
    pub sha: String,
    /// Branch it was made on (empty if unknown).
    pub branch: String,
    /// The message the user gave, or git's `<hash> <subject>` for an unnamed stash.
    pub message: String,
    /// Unix time of creation.
    pub time: i64,
}

/// `git stash list` with machine-readable fields, NUL-terminated records.
pub fn list_command(cwd: &Path) -> GitCommand {
    GitCommand::new(["stash", "list", "-z", "--format=%H%x1f%gd%x1f%ct%x1f%gs"]).cwd(cwd)
}

/// Split a reflog subject: `WIP on main: abc1234 subject` / `On main: message`.
pub fn parse_subject(s: &str) -> (String, String) {
    for prefix in ["WIP on ", "On "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            if let Some((branch, msg)) = rest.split_once(": ") {
                if !branch.is_empty() && !branch.contains(char::is_whitespace) {
                    return (branch.to_string(), msg.to_string());
                }
            }
        }
    }
    (String::new(), s.to_string())
}

pub fn parse_list(out: &[u8]) -> Vec<StashEntry> {
    String::from_utf8_lossy(out)
        .split('\0')
        .filter(|r| !r.trim().is_empty())
        .enumerate()
        .filter_map(|(i, rec)| {
            let mut f = rec.trim_start_matches('\n').splitn(4, US);
            let sha = f.next()?.to_string();
            let refname = f.next()?.to_string();
            let time = f.next()?.trim().parse().unwrap_or(0);
            let subject = f.next().unwrap_or("");
            let (branch, message) = parse_subject(subject);
            Some(StashEntry {
                index: i,
                refname,
                sha,
                branch,
                message,
                time,
            })
        })
        .collect()
}

/// Blocking: the stash entries of the repository.
pub fn load_list(svc: &GitService, cwd: &Path) -> Result<Vec<StashEntry>, super::GitError> {
    Ok(parse_list(
        &svc.run_checked(&list_command(cwd), None)?.stdout,
    ))
}

/// A stash reference is exactly `stash@{N}`: nothing else may reach the command line.
pub fn valid_refname(r: &str) -> bool {
    r.strip_prefix("stash@{")
        .and_then(|x| x.strip_suffix('}'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn checked_ref(r: &str) -> Result<&str, String> {
    if valid_refname(r) {
        Ok(r)
    } else {
        Err(format!("'{r}' is not a stash reference"))
    }
}

#[derive(Debug, Clone, Default)]
pub struct PushSpec<'a> {
    pub message: &'a str,
    pub include_untracked: bool,
    pub keep_index: bool,
    /// Repo-relative paths; empty = everything.
    pub paths: &'a [String],
}

pub fn push_command(cwd: &Path, s: &PushSpec) -> Result<GitCommand, String> {
    let mut a: Vec<String> = vec!["stash".into(), "push".into()];
    if s.include_untracked {
        a.push("--include-untracked".into());
    }
    if s.keep_index {
        a.push("--keep-index".into());
    }
    let m = s.message.trim();
    if !m.is_empty() {
        a.push("-m".into());
        a.push(m.to_string());
    }
    if !s.paths.is_empty() {
        a.push("--".into());
        for p in s.paths {
            if p.is_empty() || p.contains('\0') || p.split('/').any(|c| c == "..") {
                return Err(format!("'{p}' is not a path inside the repository"));
            }
            a.push(format!(":(literal){p}"));
        }
    }
    Ok(GitCommand::new(a).cwd(cwd))
}

/// `stash apply` (`reinstate_index` = `--index`).
pub fn apply_command(
    cwd: &Path,
    refname: &str,
    reinstate_index: bool,
) -> Result<GitCommand, String> {
    let r = checked_ref(refname)?;
    let mut a = vec!["stash", "apply"];
    if reinstate_index {
        a.push("--index");
    }
    a.push(r);
    Ok(GitCommand::new(a).cwd(cwd))
}

pub fn pop_command(cwd: &Path, refname: &str, reinstate_index: bool) -> Result<GitCommand, String> {
    let r = checked_ref(refname)?;
    let mut a = vec!["stash", "pop"];
    if reinstate_index {
        a.push("--index");
    }
    a.push(r);
    Ok(GitCommand::new(a).cwd(cwd))
}

pub fn drop_command(cwd: &Path, refname: &str) -> Result<GitCommand, String> {
    Ok(GitCommand::new(["stash", "drop", checked_ref(refname)?]).cwd(cwd))
}

/// `stash branch <name> <stash>`: new branch at the stash's base commit, applies and drops.
pub fn branch_command(cwd: &Path, name: &str, refname: &str) -> Result<GitCommand, String> {
    let r = checked_ref(refname)?;
    super::network_ops::validate_branch_name(name)?;
    Ok(GitCommand::new(["stash", "branch", name, r]).cwd(cwd))
}

/// What `git stash push` printed when there was nothing to stash.
pub fn nothing_to_stash(log: &str) -> bool {
    log.contains("No local changes to save")
}

// -------------------------------------------------------------- stash files ---

/// A file stored in a stash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashFile {
    /// `M`, `A`, `D`, `T`, or `?` for an untracked file saved with `-u`.
    pub status: char,
    pub path: String,
}

/// Tracked changes: stash commit versus its base (first parent).
pub fn tracked_files_command(cwd: &Path, sha: &str) -> GitCommand {
    GitCommand::new([
        "diff",
        "--name-status",
        "-z",
        "--no-renames",
        &format!("{sha}^1"),
        sha,
    ])
    .cwd(cwd)
}

/// Untracked files saved with `-u` live in the third parent.
pub fn untracked_files_command(cwd: &Path, sha: &str) -> GitCommand {
    GitCommand::new(["ls-tree", "-r", "--name-only", "-z", &format!("{sha}^3")]).cwd(cwd)
}

/// Parse `diff --name-status -z --no-renames`: `STATUS NUL path NUL ...`.
pub fn parse_name_status(out: &[u8]) -> Vec<StashFile> {
    let s = String::from_utf8_lossy(out);
    let mut it = s.split('\0').filter(|x| !x.is_empty());
    let mut v = Vec::new();
    while let (Some(st), Some(p)) = (it.next(), it.next()) {
        v.push(StashFile {
            status: st.chars().next().unwrap_or('M'),
            path: p.to_string(),
        });
    }
    v
}

pub fn parse_untracked(out: &[u8]) -> Vec<StashFile> {
    String::from_utf8_lossy(out)
        .split('\0')
        .filter(|x| !x.is_empty())
        .map(|p| StashFile {
            status: '?',
            path: p.to_string(),
        })
        .collect()
}

/// Blocking: all files of one stash.
pub fn load_files(
    svc: &GitService,
    cwd: &Path,
    sha: &str,
) -> Result<Vec<StashFile>, super::GitError> {
    let mut files = parse_name_status(
        &svc.run_checked(&tracked_files_command(cwd, sha), None)?
            .stdout,
    );
    if let Ok(o) = svc.run(&untracked_files_command(cwd, sha), None) {
        if o.success() {
            files.extend(parse_untracked(&o.stdout));
        }
    }
    Ok(files)
}

/// Revisions whose file contents form the two sides of a diff of `file` in stash `sha`:
/// `(old, new)`; an untracked file has no old side (`None`).
pub fn diff_revs(sha: &str, file: &StashFile) -> (Option<String>, Option<String>) {
    match file.status {
        '?' => (None, Some(format!("{sha}^3"))),
        'A' => (None, Some(sha.to_string())),
        'D' => (Some(format!("{sha}^1")), None),
        _ => (Some(format!("{sha}^1")), Some(sha.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::{hermetic_env, TestRepo};

    fn run(r: &TestRepo, c: GitCommand) -> (bool, String) {
        let mut c = c;
        for (k, v) in hermetic_env(&r.home()) {
            c = c.env(k, v);
        }
        let o = GitService::new().run(&c, None).unwrap();
        (o.success(), format!("{}{}", o.stdout_str(), o.stderr_str()))
    }

    #[test]
    fn subject_parsing() {
        assert_eq!(
            parse_subject("WIP on main: abc1234 fix thing"),
            ("main".into(), "abc1234 fix thing".into())
        );
        assert_eq!(
            parse_subject("On feat/x: my: message"),
            ("feat/x".into(), "my: message".into())
        );
        assert_eq!(parse_subject("weird"), (String::new(), "weird".into()));
        assert_eq!(
            parse_subject("On : x"),
            (String::new(), "On : x".to_string())
        );
    }

    #[test]
    fn list_parsing_odd_characters() {
        let raw = "aaa\u{1f}stash@{0}\u{1f}1700000000\u{1f}On main: tab\there \"q\" ünï €\0\
                   bbb\u{1f}stash@{1}\u{1f}1600000000\u{1f}WIP on dev: 1234567 sub\0";
        let l = parse_list(raw.as_bytes());
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].refname, "stash@{0}");
        assert_eq!(l[0].message, "tab\there \"q\" ünï €");
        assert_eq!(l[0].time, 1_700_000_000);
        assert_eq!(l[1].branch, "dev");
        assert_eq!(l[1].index, 1);
        assert!(parse_list(b"").is_empty());
    }

    #[test]
    fn builders_validate() {
        let c = Path::new("/r");
        let paths = vec!["a b.txt".to_string(), "d/e".to_string()];
        let cmd = push_command(
            c,
            &PushSpec {
                message: " hi ",
                include_untracked: true,
                keep_index: true,
                paths: &paths,
            },
        )
        .unwrap();
        assert_eq!(
            cmd.display_args(),
            "stash push --include-untracked --keep-index -m hi -- :(literal)a b.txt :(literal)d/e"
        );
        assert_eq!(
            push_command(c, &PushSpec::default())
                .unwrap()
                .display_args(),
            "stash push"
        );
        let bad = vec!["../x".to_string()];
        assert!(push_command(
            c,
            &PushSpec {
                paths: &bad,
                ..Default::default()
            }
        )
        .is_err());
        assert!(valid_refname("stash@{12}"));
        assert!(!valid_refname("stash@{}"));
        assert!(!valid_refname("--index"));
        assert!(!valid_refname("stash@{1}x"));
        assert!(apply_command(c, "HEAD", false).is_err());
        assert_eq!(
            pop_command(c, "stash@{2}", true).unwrap().display_args(),
            "stash pop --index stash@{2}"
        );
        assert_eq!(
            drop_command(c, "stash@{0}").unwrap().display_args(),
            "stash drop stash@{0}"
        );
        assert!(branch_command(c, "bad name", "stash@{0}").is_err());
        assert_eq!(
            branch_command(c, "fix", "stash@{0}")
                .unwrap()
                .display_args(),
            "stash branch fix stash@{0}"
        );
    }

    #[test]
    fn name_status_parsing() {
        let f = parse_name_status(b"M\0a b.txt\0D\0gone\0A\0new/x\0");
        assert_eq!(
            f,
            vec![
                StashFile {
                    status: 'M',
                    path: "a b.txt".into()
                },
                StashFile {
                    status: 'D',
                    path: "gone".into()
                },
                StashFile {
                    status: 'A',
                    path: "new/x".into()
                },
            ]
        );
        assert_eq!(parse_untracked(b"u1\0u2\0").len(), 2);
        let m = StashFile {
            status: 'M',
            path: "p".into(),
        };
        assert_eq!(diff_revs("S", &m), (Some("S^1".into()), Some("S".into())));
        let u = StashFile {
            status: '?',
            path: "p".into(),
        };
        assert_eq!(diff_revs("S", &u), (None, Some("S^3".into())));
    }

    fn base() -> TestRepo {
        let r = TestRepo::new();
        r.write("a.txt", "a\n");
        r.write("b.txt", "b\n");
        r.commit_all("base");
        r
    }

    fn list(r: &TestRepo) -> Vec<StashEntry> {
        load_list(&GitService::new(), r.path()).unwrap()
    }

    #[test]
    fn push_untracked_pathspec_apply_pop_drop_branch() {
        let r = base();
        let (ok, log) = run(&r, push_command(r.path(), &PushSpec::default()).unwrap());
        assert!(ok);
        assert!(nothing_to_stash(&log), "{log}");
        assert!(list(&r).is_empty());

        // message, untracked
        r.write("a.txt", "a2\n");
        r.write("new file.txt", "n\n");
        let (ok, _) = run(
            &r,
            push_command(
                r.path(),
                &PushSpec {
                    message: "odd: \"msg\" ünï",
                    include_untracked: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        assert!(ok);
        assert!(!r.path().join("new file.txt").exists());
        let l = list(&r);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].message, "odd: \"msg\" ünï");
        assert_eq!(l[0].branch, "main");
        let files = load_files(&GitService::new(), r.path(), &l[0].sha).unwrap();
        assert!(files.contains(&StashFile {
            status: 'M',
            path: "a.txt".into()
        }));
        assert!(files.contains(&StashFile {
            status: '?',
            path: "new file.txt".into()
        }));

        // apply keeps the entry, restores files
        let (ok, log) = run(&r, apply_command(r.path(), "stash@{0}", false).unwrap());
        assert!(ok, "{log}");
        assert_eq!(
            std::fs::read_to_string(r.path().join("a.txt")).unwrap(),
            "a2\n"
        );
        assert!(r.path().join("new file.txt").exists());
        assert_eq!(list(&r).len(), 1);
        r.git(&["reset", "-q", "--hard"]);
        r.git(&["clean", "-fdq"]);

        // pathspec: only b.txt goes
        r.write("a.txt", "a3\n");
        r.write("b.txt", "b3\n");
        let (ok, log) = run(
            &r,
            push_command(
                r.path(),
                &PushSpec {
                    paths: &["b.txt".to_string()],
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        assert!(ok, "{log}");
        assert_eq!(
            std::fs::read_to_string(r.path().join("a.txt")).unwrap(),
            "a3\n"
        );
        assert_eq!(
            std::fs::read_to_string(r.path().join("b.txt")).unwrap(),
            "b\n"
        );
        let l = list(&r);
        assert_eq!(l.len(), 2);
        assert!(
            l[0].message.contains("base"),
            "WIP subject: {}",
            l[0].message
        );
        let f = load_files(&GitService::new(), r.path(), &l[0].sha).unwrap();
        assert_eq!(
            f,
            vec![StashFile {
                status: 'M',
                path: "b.txt".into()
            }]
        );

        // pop the newest: gone from the list, change back
        r.git(&["checkout", "-q", "--", "a.txt"]);
        let (ok, log) = run(&r, pop_command(r.path(), "stash@{0}", false).unwrap());
        assert!(ok, "{log}");
        assert_eq!(
            std::fs::read_to_string(r.path().join("b.txt")).unwrap(),
            "b3\n"
        );
        assert_eq!(list(&r).len(), 1);

        // branch from the remaining stash
        r.git(&["checkout", "-q", "--", "."]);
        let (ok, log) = run(
            &r,
            branch_command(r.path(), "from-stash", "stash@{0}").unwrap(),
        );
        assert!(ok, "{log}");
        assert_eq!(
            r.git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "from-stash"
        );
        assert!(list(&r).is_empty());

        // drop
        r.write("a.txt", "x\n");
        run(&r, push_command(r.path(), &PushSpec::default()).unwrap());
        assert_eq!(list(&r).len(), 1);
        let (ok, _) = run(&r, drop_command(r.path(), "stash@{0}").unwrap());
        assert!(ok);
        assert!(list(&r).is_empty());
    }

    #[test]
    fn keep_index_and_multiline_message_safety() {
        let r = base();
        r.write("a.txt", "staged\n");
        r.git(&["add", "a.txt"]);
        r.write("b.txt", "unstaged\n");
        let (ok, log) = run(
            &r,
            push_command(
                r.path(),
                &PushSpec {
                    keep_index: true,
                    message: "line one\nline two",
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        assert!(ok, "{log}");
        // index kept: a.txt still staged, b.txt reverted
        assert!(r.git(&["status", "--porcelain"]).contains("M  a.txt"));
        assert_eq!(
            std::fs::read_to_string(r.path().join("b.txt")).unwrap(),
            "b\n"
        );
        let l = list(&r);
        assert_eq!(l.len(), 1, "a multi-line message must not split records");
    }
}
