//! Tags: listing and command builders.

use std::path::Path;

use super::GitCommand;

const FORMAT: &str = "--format=%(refname:short)%00%(objecttype)%00%(objectname)%00%(*objectname)%00%(creatordate:unix)%00%(taggername)%00%(contents:subject)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub name: String,
    /// Annotated (has its own tag object) vs lightweight.
    pub annotated: bool,
    /// The tagged commit (peeled for annotated tags).
    pub target: String,
    /// Tag object id for annotated tags.
    pub object: Option<String>,
    /// Tagger date for annotated tags, commit date otherwise (unix seconds).
    pub time: i64,
    pub tagger: Option<String>,
    /// Annotation subject (annotated) or the commit subject (lightweight).
    pub subject: String,
}

pub fn list_command(cwd: &Path) -> GitCommand {
    GitCommand::new(["for-each-ref", FORMAT, "--sort=-creatordate", "refs/tags"]).cwd(cwd)
}

pub fn parse_list(bytes: &[u8]) -> Vec<Tag> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.splitn(7, '\0').collect();
            if f.len() < 7 {
                return None;
            }
            let annotated = f[1] == "tag";
            Some(Tag {
                name: f[0].to_string(),
                annotated,
                target: if annotated && !f[3].is_empty() {
                    f[3].to_string()
                } else {
                    f[2].to_string()
                },
                object: annotated.then(|| f[2].to_string()),
                time: f[4].parse().unwrap_or(0),
                tagger: (annotated && !f[5].is_empty()).then(|| f[5].to_string()),
                subject: f[6].to_string(),
            })
        })
        .collect()
}

/// Create a tag at `rev` (`None` = HEAD). With a message the tag is annotated.
pub fn create(
    cwd: &Path,
    name: &str,
    rev: Option<&str>,
    message: Option<&str>,
    force: bool,
) -> GitCommand {
    let mut a = vec!["tag"];
    if force {
        a.push("--force");
    }
    if let Some(m) = message {
        a.extend(["-a", "-m", m]);
    }
    a.extend(["--end-of-options", name]);
    a.extend(rev);
    GitCommand::new(a).cwd(cwd)
}

pub fn delete(cwd: &Path, name: &str) -> GitCommand {
    GitCommand::new(["tag", "-d", "--end-of-options", name]).cwd(cwd)
}

/// `git push <remote> refs/tags/<name>`.
pub fn push(cwd: &Path, remote: &str, name: &str) -> GitCommand {
    GitCommand::new([
        "push".to_string(),
        "--end-of-options".into(),
        remote.into(),
        format!("refs/tags/{name}"),
    ])
    .cwd(cwd)
}

/// `git push <remote> --delete refs/tags/<name>`.
pub fn delete_remote(cwd: &Path, remote: &str, name: &str) -> GitCommand {
    GitCommand::new([
        "push".to_string(),
        "--delete".into(),
        "--end-of-options".into(),
        remote.into(),
        format!("refs/tags/{name}"),
    ])
    .cwd(cwd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::git::GitService;

    #[test]
    fn parse_fixture() {
        let s = "v1\0tag\0tagobj\0commit1\x00100\0Some One\0Release\nlite\0commit\0commit2\0\x00200\0\0subject\n";
        let t = parse_list(s.as_bytes());
        assert_eq!(t.len(), 2);
        assert!(t[0].annotated);
        assert_eq!(t[0].target, "commit1");
        assert_eq!(t[0].object.as_deref(), Some("tagobj"));
        assert_eq!(t[0].tagger.as_deref(), Some("Some One"));
        assert!(!t[1].annotated);
        assert_eq!(t[1].target, "commit2");
        assert_eq!(t[1].tagger, None);
    }

    #[test]
    fn builders_against_real_repo() {
        let svc = GitService::new();
        let r = TestRepo::new();
        r.write("f", "1");
        let c1 = r.commit_all("one");
        r.write("f", "2");
        let c2 = r.commit_all("two");
        let run = |c: GitCommand| {
            let mut c = c;
            for (k, v) in crate::git::testutil::hermetic_env(&r.home()) {
                c = c.env(k, v);
            }
            svc.run_checked(&c, None).unwrap()
        };
        run(create(r.path(), "lite", Some(&c1), None, false));
        run(create(r.path(), "v2", None, Some("Release two"), false));
        assert!(svc
            .run_checked(&create(r.path(), "lite", None, None, false), None)
            .is_err());
        run(create(r.path(), "lite", Some(&c2), None, true));

        let tags = parse_list(&run(list_command(r.path())).stdout);
        let by = |n: &str| tags.iter().find(|t| t.name == n).unwrap();
        assert_eq!(tags.len(), 2);
        assert!(by("v2").annotated);
        assert_eq!(by("v2").target, c2);
        assert_eq!(by("v2").subject, "Release two");
        assert_eq!(by("v2").tagger.as_deref(), Some("Test Committer"));
        assert!(!by("lite").annotated);
        assert_eq!(by("lite").target, c2);
        assert_eq!(by("lite").subject, "two");

        // push and delete on a local bare remote
        let remote = TestRepo::bare();
        r.git(&["remote", "add", "origin", remote.path().to_str().unwrap()]);
        run(push(r.path(), "origin", "v2"));
        assert!(remote.git(&["tag", "-l"]).contains("v2"));
        run(delete_remote(r.path(), "origin", "v2"));
        assert!(!remote.git(&["tag", "-l"]).contains("v2"));
        run(delete(r.path(), "lite"));
        assert_eq!(parse_list(&run(list_command(r.path())).stdout).len(), 1);
    }
}
