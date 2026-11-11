//! Remotes: listing and command builders.

use std::path::Path;

use super::GitCommand;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub fetch_url: String,
    /// Separate push URL (`pushurl`); equals `fetch_url` when not configured.
    pub push_url: String,
}

pub fn list_command(cwd: &Path) -> GitCommand {
    GitCommand::new(["remote", "-v"]).cwd(cwd)
}

/// Parse `git remote -v`: `name<TAB>url (fetch)` / `name<TAB>url (push)` lines.
/// Remotes without any URL do not appear in this output and are not returned.
pub fn parse_list(out: &str) -> Vec<Remote> {
    let mut remotes: Vec<Remote> = Vec::new();
    for line in out.lines() {
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        let (url, kind) = if let Some(u) = rest.strip_suffix(" (fetch)") {
            (u, true)
        } else if let Some(u) = rest.strip_suffix(" (push)") {
            (u, false)
        } else {
            continue;
        };
        let idx = match remotes.iter().position(|r| r.name == name) {
            Some(i) => i,
            None => {
                remotes.push(Remote {
                    name: name.to_string(),
                    fetch_url: String::new(),
                    push_url: String::new(),
                });
                remotes.len() - 1
            }
        };
        if kind {
            remotes[idx].fetch_url = url.to_string();
        } else {
            remotes[idx].push_url = url.to_string();
        }
    }
    for r in &mut remotes {
        if r.push_url.is_empty() {
            r.push_url = r.fetch_url.clone();
        }
    }
    remotes
}

fn cmd(cwd: &Path, args: &[&str]) -> GitCommand {
    GitCommand::new(args.iter().copied()).cwd(cwd)
}

/// `git remote add <name> <url>`.
pub fn add(cwd: &Path, name: &str, url: &str) -> GitCommand {
    cmd(cwd, &["remote", "add", "--", name, url])
}

/// `git remote remove <name>` (also drops its tracking branches and config).
pub fn remove(cwd: &Path, name: &str) -> GitCommand {
    cmd(cwd, &["remote", "remove", "--", name])
}

/// `git remote rename <old> <new>`.
pub fn rename(cwd: &Path, old: &str, new: &str) -> GitCommand {
    cmd(cwd, &["remote", "rename", "--", old, new])
}

/// `git remote set-url [--push] <name> <url>`.
pub fn set_url(cwd: &Path, name: &str, url: &str, push: bool) -> GitCommand {
    if push {
        cmd(cwd, &["remote", "set-url", "--push", "--", name, url])
    } else {
        cmd(cwd, &["remote", "set-url", "--", name, url])
    }
}

/// `git fetch [--prune] <remote>` (`None` = `--all`).
pub fn fetch(cwd: &Path, remote: Option<&str>, prune: bool) -> GitCommand {
    let mut a = vec!["fetch"];
    if prune {
        a.push("--prune");
    }
    match remote {
        Some(r) => a.extend(["--end-of-options", r]),
        None => a.push("--all"),
    }
    cmd(cwd, &a)
}

/// `git push -u <remote> <branch>`: publish a branch and set its upstream.
pub fn push_set_upstream(cwd: &Path, remote: &str, branch: &str) -> GitCommand {
    cmd(
        cwd,
        &["push", "--set-upstream", "--end-of-options", remote, branch],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::git::GitService;

    #[test]
    fn parse_fixture() {
        let s = "origin\thttps://h/x.git (fetch)\norigin\thttps://h/x.git (push)\n\
                 up\tgit@h:y.git (fetch)\nup\tgit@h:z.git (push)\n";
        let r = parse_list(s);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].name, "origin");
        assert_eq!(r[0].push_url, "https://h/x.git");
        assert_eq!(r[1].fetch_url, "git@h:y.git");
        assert_eq!(r[1].push_url, "git@h:z.git");
        assert!(parse_list("").is_empty());
    }

    #[test]
    fn builders_against_real_repo() {
        let svc = GitService::new();
        let remote = TestRepo::bare();
        let r = TestRepo::new();
        r.write("f", "1");
        r.commit_all("one");
        let run = |c: GitCommand| svc.run_checked(&c, None).unwrap();
        let list = || parse_list(&run(list_command(r.path())).stdout_str());
        assert!(list().is_empty());

        let url = remote.path().to_str().unwrap();
        run(add(r.path(), "origin", url));
        assert_eq!(
            list(),
            vec![Remote {
                name: "origin".into(),
                fetch_url: url.into(),
                push_url: url.into()
            }]
        );
        run(set_url(
            r.path(),
            "origin",
            "https://example.com/a b.git",
            true,
        ));
        let l = list();
        assert_eq!(l[0].fetch_url, url);
        assert_eq!(l[0].push_url, "https://example.com/a b.git");
        run(set_url(r.path(), "origin", "/tmp/elsewhere", false));
        assert_eq!(list()[0].fetch_url, "/tmp/elsewhere");
        run(set_url(r.path(), "origin", url, false));
        run(set_url(r.path(), "origin", url, true));

        run(push_set_upstream(r.path(), "origin", "main"));
        run(fetch(r.path(), Some("origin"), true));
        run(fetch(r.path(), None, false));
        run(rename(r.path(), "origin", "up"));
        assert_eq!(list()[0].name, "up");
        // upstream tracking followed the rename
        assert_eq!(
            r.git(&["rev-parse", "--abbrev-ref", "@{u}"]).trim(),
            "up/main"
        );
        run(remove(r.path(), "up"));
        assert!(list().is_empty());
        assert!(svc.run_checked(&remove(r.path(), "nope"), None).is_err());
    }
}
