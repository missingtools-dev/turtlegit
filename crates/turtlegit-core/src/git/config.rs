//! Reading and writing git configuration.
//!
//! Reads use `git config --list -z` (entries `key\nvalue\0`, a key without a
//! newline is a valueless boolean). Writes are builders returning [`GitCommand`]s.

use std::path::Path;

use super::GitCommand;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigScope {
    /// `.git/config` of the repository.
    Local,
    /// `~/.gitconfig` / `$XDG_CONFIG_HOME/git/config`.
    Global,
    /// `/etc/gitconfig` (writing normally needs root).
    System,
    /// `.git/config.worktree`.
    Worktree,
}

impl ConfigScope {
    pub fn flag(self) -> &'static str {
        match self {
            Self::Local => "--local",
            Self::Global => "--global",
            Self::System => "--system",
            Self::Worktree => "--worktree",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEntry {
    /// `section.subsection.name` with section and name lowercased by git.
    pub key: String,
    /// `None` for a valueless boolean (`[core] bare`).
    pub value: Option<String>,
}

/// All entries in file order (later entries win for single-valued keys).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigSet {
    pub entries: Vec<ConfigEntry>,
}

impl ConfigSet {
    /// Last value of `key` (keys compare case-insensitively on section/name).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|e| keys_equal(&e.key, key))
            .and_then(|e| e.value.as_deref())
    }

    /// Every value of a multi-valued key, in order.
    pub fn get_all(&self, key: &str) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|e| keys_equal(&e.key, key))
            .filter_map(|e| e.value.as_deref())
            .collect()
    }

    pub fn user_name(&self) -> Option<&str> {
        self.get("user.name")
    }

    pub fn user_email(&self) -> Option<&str> {
        self.get("user.email")
    }
}

/// Section and variable name are case-insensitive, the subsection is not.
fn keys_equal(a: &str, b: &str) -> bool {
    fn norm(k: &str) -> String {
        match (k.find('.'), k.rfind('.')) {
            (Some(f), Some(l)) if f != l => format!(
                "{}{}{}",
                k[..f].to_ascii_lowercase(),
                &k[f..=l],
                k[l + 1..].to_ascii_lowercase()
            ),
            _ => k.to_ascii_lowercase(),
        }
    }
    norm(a) == norm(b)
}

pub fn parse_list_z(bytes: &[u8]) -> ConfigSet {
    let entries = bytes
        .split(|&b| b == 0)
        .filter(|r| !r.is_empty())
        .map(|r| {
            let s = String::from_utf8_lossy(r);
            match s.split_once('\n') {
                Some((k, v)) => ConfigEntry {
                    key: k.to_string(),
                    value: Some(v.to_string()),
                },
                None => ConfigEntry {
                    key: s.into_owned(),
                    value: None,
                },
            }
        })
        .collect();
    ConfigSet { entries }
}

/// List the configuration. `scope = None` lists the merged effective config
/// (needs `cwd` inside a repository to include local settings).
pub fn list_command(cwd: &Path, scope: Option<ConfigScope>) -> GitCommand {
    let mut a = vec!["config", "--list", "-z"];
    a.extend(scope.map(ConfigScope::flag));
    GitCommand::new(a).cwd(cwd)
}

/// `git config <scope> <key> <value>`.
pub fn set(cwd: &Path, scope: ConfigScope, key: &str, value: &str) -> GitCommand {
    GitCommand::new(["config", scope.flag(), "--", key, value]).cwd(cwd)
}

/// `git config <scope> --add <key> <value>` (multi-valued keys).
pub fn add(cwd: &Path, scope: ConfigScope, key: &str, value: &str) -> GitCommand {
    GitCommand::new(["config", scope.flag(), "--add", "--", key, value]).cwd(cwd)
}

/// `git config <scope> --unset-all <key>` (exit 5 when the key was not set).
pub fn unset(cwd: &Path, scope: ConfigScope, key: &str) -> GitCommand {
    GitCommand::new(["config", scope.flag(), "--unset-all", "--", key]).cwd(cwd)
}

/// `git config --get <key>` (exit 1 when unset).
pub fn get(cwd: &Path, key: &str) -> GitCommand {
    GitCommand::new(["config", "--get", "--", key]).cwd(cwd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::git::GitService;

    #[test]
    fn parse_fixture() {
        let s = parse_list_z(
            b"user.name\nJane Doe\0user.email\njane@x\0core.bare\0url.https://h/.insteadof\nx\ny\0user.name\nSecond\0",
        );
        assert_eq!(s.entries.len(), 5);
        assert_eq!(s.user_name(), Some("Second"));
        assert_eq!(s.get("USER.Email"), Some("jane@x"));
        assert_eq!(s.get("core.bare"), None);
        assert!(s.entries[2].value.is_none());
        assert_eq!(s.get("url.https://h/.insteadOf"), Some("x\ny"));
        assert_eq!(s.get_all("user.name"), vec!["Jane Doe", "Second"]);
        assert_eq!(parse_list_z(b""), ConfigSet::default());
    }

    #[test]
    fn set_get_unset_local_and_global() {
        let r = TestRepo::new();
        let svc = GitService::new();
        // Keep `--global` writes inside the private HOME of this test.
        let env = |c: GitCommand| {
            let mut c = c;
            for (k, v) in crate::git::testutil::hermetic_env(&r.home()) {
                c = c.env(k, v);
            }
            c.env("GIT_CONFIG_GLOBAL", r.home().join("gitconfig"))
        };
        let run = |c: GitCommand| svc.run_checked(&env(c), None).unwrap();
        let list = |scope| parse_list_z(&run(list_command(r.path(), scope)).stdout);

        run(set(r.path(), ConfigScope::Local, "user.name", "Local Name"));
        run(set(r.path(), ConfigScope::Local, "user.email", "l@x"));
        run(set(
            r.path(),
            ConfigScope::Global,
            "user.name",
            "Global Name",
        ));
        run(set(
            r.path(),
            ConfigScope::Local,
            "alias.multi",
            "line1\nline2 \"q\"",
        ));
        run(add(r.path(), ConfigScope::Local, "remote.o.fetch", "a"));
        run(add(r.path(), ConfigScope::Local, "remote.o.fetch", "b"));

        let local = list(Some(ConfigScope::Local));
        assert_eq!(local.user_name(), Some("Local Name"));
        assert_eq!(local.user_email(), Some("l@x"));
        assert_eq!(local.get("alias.multi"), Some("line1\nline2 \"q\""));
        assert_eq!(local.get_all("remote.o.fetch"), vec!["a", "b"]);
        let global = list(Some(ConfigScope::Global));
        assert_eq!(global.user_name(), Some("Global Name"));
        assert_eq!(global.user_email(), None);
        let merged = list(None);
        assert_eq!(merged.user_name(), Some("Local Name")); // local wins

        run(unset(r.path(), ConfigScope::Local, "user.name"));
        assert_eq!(list(None).user_name(), Some("Global Name"));
        let out = svc
            .run(&env(unset(r.path(), ConfigScope::Local, "user.name")), None)
            .unwrap();
        assert_eq!(out.status, Some(5));
        let out = svc.run(&env(get(r.path(), "no.such")), None).unwrap();
        assert_eq!(out.status, Some(1));
        assert_eq!(run(get(r.path(), "user.email")).stdout_str().trim(), "l@x");
    }
}
