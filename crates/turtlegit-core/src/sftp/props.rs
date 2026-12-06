//! Properties of a remote file: facts, the accounts of the server (read from its `/etc/passwd`
//! and `/etc/group`, SFTP only knows numbers) and applying permissions / owner / group.

use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use super::client::{Client, SftpError, Transfer};
use super::proto::Attrs;
use crate::admin::Account;
use crate::adminmode::account_id;
use crate::props::{ApplyPlan, PathInfo};

/// Facts about `path` plus its owner ids and mode bits.
pub struct RemoteFacts {
    pub info: PathInfo,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

pub fn facts(client: &Client, path: &Path) -> Result<RemoteFacts, SftpError> {
    let a: Attrs = client.lstat(path)?;
    let is_symlink = a.is_symlink();
    let link_target = if is_symlink {
        client.readlink(path).ok().map(|t| t.display().to_string())
    } else {
        None
    };
    // a link to a folder is shown as the link it is; its size comes from the target
    let size = if is_symlink {
        client.stat(path).ok().and_then(|t| t.size)
    } else {
        a.size
    };
    Ok(RemoteFacts {
        info: PathInfo {
            name: path.file_name().map_or_else(
                || path.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            ),
            full_path: path.display().to_string(),
            kind: if is_symlink {
                "Symbolic link"
            } else if a.is_dir() {
                "Directory"
            } else if a.is_regular() {
                "Regular file"
            } else {
                "Other"
            },
            is_dir: a.is_dir(),
            is_symlink,
            link_target,
            size: size.unwrap_or(0),
            modified: a
                .mtime
                .map(|t| UNIX_EPOCH + Duration::from_secs(u64::from(t))),
            created: None,
        },
        uid: a.uid.unwrap_or(0),
        gid: a.gid.unwrap_or(0),
        mode: a.mode_bits(),
    })
}

fn parse_accounts(text: &str) -> Vec<Account> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let name = f.next()?;
            let _pw = f.next()?;
            let id = f.next()?.parse().ok()?;
            (!name.is_empty() && !name.starts_with('#')).then(|| Account {
                id,
                name: name.to_owned(),
            })
        })
        .collect()
}

fn read_text(client: &Client, path: &Path) -> String {
    let mut buf = Vec::new();
    let r = client.download(
        path,
        0,
        2 << 20,
        &mut buf,
        &mut Transfer {
            cancel: &|| false,
            progress: &mut |_| {},
        },
    );
    if r.is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Users and groups of the server (empty lists when the files cannot be read).
pub fn accounts(client: &Client) -> (Vec<Account>, Vec<Account>) {
    (
        parse_accounts(&read_text(client, Path::new("/etc/passwd"))),
        parse_accounts(&read_text(client, Path::new("/etc/group"))),
    )
}

fn apply_one(
    client: &Client,
    path: &Path,
    plan: &ApplyPlan,
    ids: (Option<u32>, Option<u32>),
    is_link: bool,
) -> Result<(), SftpError> {
    // owner first: chown may clear setuid / setgid, so the mode comes last. A link's own mode
    // cannot be changed over SFTP (it would change the target).
    if ids.0.is_some() || ids.1.is_some() {
        let cur = client.lstat(path)?;
        client.chown(
            path,
            ids.0.or(cur.uid).unwrap_or(0),
            ids.1.or(cur.gid).unwrap_or(0),
        )?;
    }
    if let (Some(mode), false) = (plan.mode, is_link) {
        client.chmod(path, mode)?;
    }
    Ok(())
}

fn walk(
    client: &Client,
    path: &Path,
    plan: &ApplyPlan,
    ids: (Option<u32>, Option<u32>),
    recursive: bool,
) -> Result<(), SftpError> {
    let a = client.lstat(path)?;
    apply_one(client, path, plan, ids, a.is_symlink())?;
    if recursive && a.is_dir() && !a.is_symlink() {
        for e in client.read_dir(path)? {
            if e.name == "." || e.name == ".." {
                continue;
            }
            walk(client, &path.join(&e.name), plan, ids, true)?;
        }
    }
    Ok(())
}

/// Apply a Properties plan to `path` (and below it when `recursive`).
pub fn apply_plan(
    client: &Client,
    path: &Path,
    plan: &ApplyPlan,
    recursive: bool,
    users: &[Account],
    groups: &[Account],
) -> Result<(), String> {
    let id_of = |what: &str, name: &Option<String>, list: &[Account]| match name {
        None => Ok(None),
        Some(n) => account_id(list, n)
            .map(Some)
            .ok_or_else(|| format!("Unknown {what}: {n}")),
    };
    let ids = (
        id_of("user", &plan.user, users)?,
        id_of("group", &plan.group, groups)?,
    );
    walk(client, path, plan, ids, recursive).map_err(|e| {
        if ids.0.is_some() || ids.1.is_some() {
            format!("Could not change owner, group or permissions: {e}")
        } else {
            format!("Could not change permissions: {e}")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sftp::fake::Fake;

    #[test]
    fn accounts_are_parsed_from_passwd_and_group() {
        let a = parse_accounts(
            "root:x:0:0:r:/root:/bin/sh\n# c\nbob:x:1000:1000::/h:/bin/sh\nbad\n:x:5:\n",
        );
        assert_eq!(
            a,
            [
                Account {
                    id: 0,
                    name: "root".into()
                },
                Account {
                    id: 1000,
                    name: "bob".into()
                }
            ]
        );
    }

    #[test]
    fn facts_and_apply_over_the_fake_server() {
        let f = Fake::new();
        f.add_file(
            "/etc/passwd",
            b"root:x:0:0::/root:/bin/sh\nbob:x:1000:1000::/h:/bin/sh\n",
            0o644,
        );
        f.add_file("/etc/group", b"root:x:0:\nstaff:x:50:\n", 0o644);
        f.add_dir("/home/user/d");
        f.add_file("/home/user/d/x", b"x", 0o644);
        f.add_link("/home/user/d/ln", "x");
        let c = f.connect();
        let (users, groups) = accounts(&c);
        assert_eq!((users.len(), groups.len()), (2, 2));
        let r = facts(&c, Path::new("/home/user/d/ln")).unwrap();
        assert!(r.info.is_symlink);
        assert_eq!(r.info.link_target.as_deref(), Some("x"));
        let plan = ApplyPlan {
            mode: Some(0o600),
            user: Some("bob".into()),
            group: Some("staff".into()),
        };
        apply_plan(&c, Path::new("/home/user/d"), &plan, true, &users, &groups).unwrap();
        let e = f.entry("/home/user/d/x").unwrap();
        assert_eq!((e.mode, e.uid, e.gid), (0o600, 1000, 50));
        // the link keeps its own mode but is chowned
        let l = f.entry("/home/user/d/ln").unwrap();
        assert_ne!(l.mode & 0o7777, 0o600);
        assert!(apply_plan(
            &c,
            Path::new("/home/user/d/x"),
            &ApplyPlan {
                user: Some("nobody-such".into()),
                ..Default::default()
            },
            false,
            &users,
            &groups
        )
        .is_err());
        // a plain number is taken as an id
        apply_plan(
            &c,
            Path::new("/home/user/d/x"),
            &ApplyPlan {
                user: Some("7".into()),
                ..Default::default()
            },
            false,
            &users,
            &groups,
        )
        .unwrap();
        assert_eq!(f.entry("/home/user/d/x").unwrap().uid, 7);
    }
}
