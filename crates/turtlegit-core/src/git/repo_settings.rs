//! Repository settings (step 2.12): validators, command builders and loaders behind the
//! "Settings" window. Everything here is UI-free; the window lives in
//! `turtlegit-ui/src/features/git_settings.rs`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::branch::{self, Branch};
use super::config::{ConfigEntry, ConfigScope};
use super::remote::{self, Remote};
use super::{GitCommand, GitError, GitService};
use crate::tasks::TaskContext;

// ---- scopes and effective config ---------------------------------------------------------

/// Where a configuration entry comes from (`git config --show-scope`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    System,
    Global,
    Local,
    Worktree,
    Command,
    Other,
}

impl Source {
    pub fn parse(s: &str) -> Self {
        match s {
            "system" => Self::System,
            "global" => Self::Global,
            "local" => Self::Local,
            "worktree" => Self::Worktree,
            "command" => Self::Command,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Global => "global",
            Self::Local => "local",
            Self::Worktree => "worktree",
            Self::Command => "command",
            Self::Other => "other",
        }
    }

    /// The scope to write with; `None` for read-only sources.
    pub fn writable(self) -> Option<ConfigScope> {
        match self {
            Self::Local => Some(ConfigScope::Local),
            Self::Global => Some(ConfigScope::Global),
            Self::Worktree => Some(ConfigScope::Worktree),
            _ => None,
        }
    }
}

/// `--global` toggle of the General tab.
pub fn scope_for(global: bool) -> ConfigScope {
    if global {
        ConfigScope::Global
    } else {
        ConfigScope::Local
    }
}

/// One entry of the effective configuration with its origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginEntry {
    pub source: Source,
    /// `file:/path/to/config`, `command line:` ...
    pub origin: String,
    pub entry: ConfigEntry,
}

impl OriginEntry {
    pub fn key(&self) -> &str {
        &self.entry.key
    }
    pub fn value(&self) -> &str {
        self.entry.value.as_deref().unwrap_or("")
    }
    /// Origin without the `file:` prefix.
    pub fn origin_path(&self) -> &str {
        self.origin.strip_prefix("file:").unwrap_or(&self.origin)
    }
}

pub fn effective_list_command(cwd: &Path) -> GitCommand {
    GitCommand::new(["config", "--list", "--show-scope", "--show-origin", "-z"]).cwd(cwd)
}

/// Parse `config --list --show-scope --show-origin -z`: `scope NUL origin NUL key NL value NUL`.
pub fn parse_effective(bytes: &[u8]) -> Vec<OriginEntry> {
    let toks: Vec<String> = bytes
        .split(|&b| b == 0)
        .map(|r| String::from_utf8_lossy(r).into_owned())
        .collect();
    toks.as_chunks::<3>()
        .0
        .iter()
        .filter(|c| !c[2].is_empty())
        .map(|c| {
            let entry = match c[2].split_once('\n') {
                Some((k, v)) => ConfigEntry {
                    key: k.to_string(),
                    value: Some(v.to_string()),
                },
                None => ConfigEntry {
                    key: c[2].clone(),
                    value: None,
                },
            };
            OriginEntry {
                source: Source::parse(&c[0]),
                origin: c[1].clone(),
                entry,
            }
        })
        .collect()
}

fn same_key(a: &str, b: &str) -> bool {
    // Section and variable name are case-insensitive, the subsection is not.
    let norm = |k: &str| match (k.find('.'), k.rfind('.')) {
        (Some(f), Some(l)) if f != l => format!(
            "{}{}{}",
            k[..f].to_ascii_lowercase(),
            &k[f..=l],
            k[l + 1..].to_ascii_lowercase()
        ),
        _ => k.to_ascii_lowercase(),
    };
    norm(a) == norm(b)
}

/// The winning (last) entry for `key`.
pub fn effective<'a>(entries: &'a [OriginEntry], key: &str) -> Option<&'a OriginEntry> {
    entries.iter().rev().find(|e| same_key(e.key(), key))
}

/// The last value of `key` within one scope.
pub fn value_in<'a>(entries: &'a [OriginEntry], key: &str, source: Source) -> Option<&'a str> {
    entries
        .iter()
        .rev()
        .find(|e| e.source == source && same_key(e.key(), key))
        .map(OriginEntry::value)
}

/// Case-insensitive search over key, value and origin; empty query keeps everything.
pub fn filter_entries<'a>(entries: &'a [OriginEntry], query: &str) -> Vec<&'a OriginEntry> {
    let q = query.trim().to_lowercase();
    entries
        .iter()
        .filter(|e| {
            q.is_empty()
                || e.key().to_lowercase().contains(&q)
                || e.value().to_lowercase().contains(&q)
                || e.origin.to_lowercase().contains(&q)
        })
        .collect()
}

// ---- General tab -------------------------------------------------------------------------

/// The settings of the General tab: (key, hint).
pub const GENERAL_KEYS: [(&str, &str); 7] = [
    ("user.name", "Author name"),
    ("user.email", "Author e-mail"),
    ("core.autocrlf", "true, input or false"),
    ("core.filemode", "true or false (track the executable bit)"),
    ("pull.rebase", "true, false, merges or interactive"),
    ("init.defaultBranch", "Branch name for new repositories"),
    ("commit.gpgsign", "true or false (sign commits)"),
];

/// Validate a General-tab value. An empty value means "unset" and is always fine.
pub fn validate_general(key: &str, value: &str) -> Result<(), String> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(());
    }
    let one_of = |opts: &[&str]| {
        if opts.contains(&v.to_ascii_lowercase().as_str()) {
            Ok(())
        } else {
            Err(format!("{key}: expected {}", opts.join(", ")))
        }
    };
    match key.to_ascii_lowercase().as_str() {
        "core.autocrlf" => one_of(&["true", "input", "false"]),
        "core.filemode" | "commit.gpgsign" => one_of(&["true", "false"]),
        "pull.rebase" => one_of(&["true", "false", "merges", "interactive"]),
        "user.email" if v.contains(char::is_whitespace) => {
            Err("user.email must not contain spaces".into())
        }
        "init.defaultbranch" if v.contains(char::is_whitespace) => {
            Err("init.defaultBranch must not contain spaces".into())
        }
        _ => Ok(()),
    }
}

/// Is a GPG program available? Looks at `gpg.program` (if set) or `gpg` on `PATH`.
pub fn gpg_available(entries: &[OriginEntry]) -> bool {
    let prog = effective(entries, "gpg.program").map_or("gpg", |e| e.value());
    let p = Path::new(prog);
    if p.components().count() > 1 {
        return p.is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|d| d.join(prog).is_file()))
        .unwrap_or(false)
}

// ---- config keys and URLs ----------------------------------------------------------------

/// `section.name` or `section.subsection.name`.
pub fn validate_config_key(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("Enter a key such as user.name".into());
    }
    let (Some(first), Some(last)) = (key.find('.'), key.rfind('.')) else {
        return Err("A key needs a section and a name: section.name".into());
    };
    let section = &key[..first];
    let name = &key[last + 1..];
    let sub = (first != last).then(|| &key[first + 1..last]);
    let ident_ok = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if section.is_empty() || !ident_ok(section) {
        return Err("The section may only contain letters, digits and '-'".into());
    }
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic()) || !ident_ok(name) {
        return Err(
            "The name must start with a letter and contain only letters, digits and '-'".into(),
        );
    }
    if sub.is_some_and(|s| s.is_empty() || s.contains(['\n', '\0'])) {
        return Err("Invalid subsection".into());
    }
    Ok(())
}

pub fn validate_config_value(value: &str) -> Result<(), String> {
    if value.contains('\0') {
        return Err("The value must not contain NUL characters".into());
    }
    Ok(())
}

/// Remote names follow ref-name rules plus no whitespace.
pub fn validate_remote_name(name: &str) -> Result<(), String> {
    const BAD: &str = "This is not a valid remote name";
    if name.is_empty() {
        return Err("Enter a remote name".into());
    }
    if name.starts_with(['-', '.', '/']) || name.ends_with(['/', '.']) || name.ends_with(".lock") {
        return Err(BAD.into());
    }
    if name.contains("..") || name.contains("//") || name.contains("@{") {
        return Err(BAD.into());
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
    {
        return Err("A remote name must not contain spaces or special characters".into());
    }
    Ok(())
}

/// A remote URL: URL form, scp-like `user@host:path` or a local path.
pub fn validate_url(url: &str) -> Result<(), String> {
    let u = url.trim();
    if u.is_empty() {
        return Err("Enter a URL or path".into());
    }
    if u != url {
        return Err("The URL has leading or trailing spaces".into());
    }
    if u.starts_with('-') {
        return Err("A URL must not start with '-'".into());
    }
    if u.chars().any(char::is_control) {
        return Err("The URL contains control characters".into());
    }
    if let Some((scheme, rest)) = u.split_once("://") {
        let scheme_ok = !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
        let host = rest.split('/').next().unwrap_or("");
        if !scheme_ok {
            return Err("Invalid URL scheme".into());
        }
        if host.is_empty() && scheme != "file" {
            return Err("The URL has no host".into());
        }
    }
    Ok(())
}

// ---- remotes -----------------------------------------------------------------------------

/// Commands that turn `old` into (`new_name`, `new_fetch`, `new_push`), in execution order.
/// URL changes come first so they apply to the old name; the rename (which also moves tracking
/// branches) is last. A push URL equal to the fetch URL is represented by *no* `pushurl`.
pub fn remote_edit_commands(
    cwd: &Path,
    old: &Remote,
    new_name: &str,
    new_fetch: &str,
    new_push: &str,
) -> Result<Vec<GitCommand>, String> {
    validate_remote_name(new_name)?;
    validate_url(new_fetch).map_err(|e| format!("Fetch URL: {e}"))?;
    validate_url(new_push).map_err(|e| format!("Push URL: {e}"))?;
    let mut cmds = Vec::new();
    let had_custom_push = old.push_url != old.fetch_url;
    if new_fetch != old.fetch_url {
        cmds.push(remote::set_url(cwd, &old.name, new_fetch, false));
    }
    if new_push != old.push_url {
        if new_push == new_fetch {
            if had_custom_push {
                cmds.push(
                    GitCommand::new([
                        "config".to_string(),
                        "--local".into(),
                        "--unset-all".into(),
                        "--".into(),
                        format!("remote.{}.pushurl", old.name),
                    ])
                    .cwd(cwd),
                );
            }
        } else {
            cmds.push(remote::set_url(cwd, &old.name, new_push, true));
        }
    }
    if new_name != old.name {
        cmds.push(remote::rename(cwd, &old.name, new_name));
    }
    Ok(cmds)
}

/// `git ls-remote --heads <remote>`: wrap with the credential environment before running.
pub fn test_connection_command(cwd: &Path, remote: &str) -> GitCommand {
    GitCommand::new(["ls-remote", "--heads", "--end-of-options", remote]).cwd(cwd)
}

// ---- branches ----------------------------------------------------------------------------

/// "ahead 2, behind 1" / "up to date" / "upstream gone" / "" (no upstream).
pub fn tracking_text(b: &Branch) -> String {
    if b.upstream.is_none() {
        return String::new();
    }
    if b.upstream_gone {
        return "upstream gone".into();
    }
    match (b.ahead, b.behind) {
        (0, 0) => "up to date".into(),
        (a, 0) => format!("ahead {a}"),
        (0, bh) => format!("behind {bh}"),
        (a, bh) => format!("ahead {a}, behind {bh}"),
    }
}

// ---- ignore files ------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreTarget {
    /// `<worktree>/.gitignore`
    GitIgnore,
    /// `<git dir>/info/exclude` (local to this clone, never committed)
    InfoExclude,
}

impl IgnoreTarget {
    pub fn path(self, root: &Path, common_dir: &Path) -> PathBuf {
        match self {
            Self::GitIgnore => root.join(".gitignore"),
            Self::InfoExclude => common_dir.join("info").join("exclude"),
        }
    }
}

/// Read an ignore file; a missing file is empty text. Line endings are normalised to `\n`.
pub fn read_ignore(path: &Path) -> std::io::Result<String> {
    match std::fs::read(path) {
        Ok(b) => Ok(String::from_utf8_lossy(&b).replace("\r\n", "\n")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

/// Text as it is stored: `\n` line endings, one trailing newline, nothing for blank text.
pub fn normalize_ignore(text: &str) -> String {
    let t = text.replace("\r\n", "\n").replace('\r', "\n");
    let t = t.trim_end_matches(['\n', ' ', '\t']);
    if t.is_empty() {
        String::new()
    } else {
        format!("{t}\n")
    }
}

/// Write an ignore file (creating `info/` as needed); returns what was written.
pub fn write_ignore(path: &Path, text: &str) -> std::io::Result<String> {
    let out = normalize_ignore(text);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, &out)?;
    Ok(out)
}

/// Path of the global ignore file: `core.excludesFile` (with `~` expanded) or git's default
/// `$XDG_CONFIG_HOME/git/ignore` / `~/.config/git/ignore`. The bool tells whether it is configured.
pub fn global_ignore_path(entries: &[OriginEntry]) -> (String, bool) {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(e) = effective(entries, "core.excludesFile") {
        let v = e.value();
        let p = match (v.strip_prefix("~/"), &home) {
            (Some(rest), Some(h)) => h.join(rest).display().to_string(),
            _ => v.to_string(),
        };
        return (p, true);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".config")))
        .unwrap_or_default();
    (base.join("git").join("ignore").display().to_string(), false)
}

// ---- hooks -------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hook {
    pub name: String,
    pub path: PathBuf,
}

/// Active hooks: executable files that are not `*.sample`, sorted by name.
pub fn list_hooks(dir: &Path) -> Vec<Hook> {
    use std::os::unix::fs::PermissionsExt;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<Hook> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let meta = std::fs::metadata(e.path()).ok()?;
            let active = meta.is_file()
                && meta.permissions().mode() & 0o111 != 0
                && !name.ends_with(".sample");
            active.then(|| Hook {
                name,
                path: e.path(),
            })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

// ---- snapshot ----------------------------------------------------------------------------

/// Everything the Settings window shows, read in one go on a worker.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub config: Vec<OriginEntry>,
    pub remotes: Vec<Remote>,
    /// Local and remote-tracking branches.
    pub branches: Vec<Branch>,
    pub hooks_dir: PathBuf,
    pub hooks: Vec<Hook>,
    pub global_ignore: String,
    pub global_ignore_configured: bool,
    pub gpg_missing: bool,
}

/// Load a [`Snapshot`]. `env` is added to every command (tests use it for a hermetic setup).
pub fn load_snapshot(
    svc: &GitService,
    root: &Path,
    common_dir: &Path,
    env: &[(OsString, OsString)],
    ctx: Option<&TaskContext>,
) -> Result<Snapshot, GitError> {
    let run = |mut c: GitCommand| {
        for (k, v) in env {
            c = c.env(k, v);
        }
        svc.run_checked(&c, ctx)
    };
    let config = parse_effective(&run(effective_list_command(root))?.stdout);
    let remotes = remote::parse_list(&run(remote::list_command(root))?.stdout_str());
    let branches = branch::parse_list(&run(branch::list_command(root))?.stdout);
    let hooks_dir = match effective(&config, "core.hooksPath") {
        Some(e) if !e.value().is_empty() => {
            let p = PathBuf::from(e.value());
            if p.is_absolute() {
                p
            } else {
                root.join(p)
            }
        }
        _ => common_dir.join("hooks"),
    };
    let (global_ignore, global_ignore_configured) = global_ignore_path(&config);
    let gpg_missing = !gpg_available(&config);
    Ok(Snapshot {
        hooks: list_hooks(&hooks_dir),
        hooks_dir,
        config,
        remotes,
        branches,
        global_ignore,
        global_ignore_configured,
        gpg_missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::config as cfg;
    use crate::git::testutil::{hermetic_env, TestRepo};

    fn env_for(r: &TestRepo) -> Vec<(OsString, OsString)> {
        let mut e = hermetic_env(&r.home());
        e.retain(|(k, _)| k != "GIT_CONFIG_GLOBAL");
        e.push((
            "GIT_CONFIG_GLOBAL".into(),
            r.home().join("gitconfig").into(),
        ));
        e
    }

    fn run(r: &TestRepo, c: GitCommand) -> super::super::GitOutput {
        let mut c = c;
        for (k, v) in env_for(r) {
            c = c.env(k, v);
        }
        GitService::new().run_checked(&c, None).unwrap()
    }

    #[test]
    fn parse_effective_fixture() {
        let b = b"system\0file:/etc/gitconfig\0core.x\ny\0local\0file:.git/config\0core.bare\0global\0command line:\0user.name\nA B\0";
        let v = parse_effective(b);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].source, Source::System);
        assert_eq!(v[0].value(), "y");
        assert_eq!(v[1].entry.value, None);
        assert_eq!(v[2].origin_path(), "command line:");
        assert_eq!(effective(&v, "USER.name").unwrap().value(), "A B");
        assert_eq!(value_in(&v, "user.name", Source::Local), None);
        assert!(parse_effective(b"").is_empty());
        assert_eq!(filter_entries(&v, "a b").len(), 1);
        assert_eq!(filter_entries(&v, "").len(), 3);
        assert_eq!(filter_entries(&v, "gitconfig").len(), 1);
    }

    #[test]
    fn scopes() {
        assert_eq!(scope_for(true), ConfigScope::Global);
        assert_eq!(scope_for(false), ConfigScope::Local);
        assert_eq!(Source::parse("local").writable(), Some(ConfigScope::Local));
        assert_eq!(Source::parse("system").writable(), None);
        assert_eq!(Source::parse("weird"), Source::Other);
    }

    #[test]
    fn key_validation() {
        for ok in [
            "user.name",
            "alias.co",
            "remote.my-origin.url",
            "url.https://h/.insteadOf",
        ] {
            assert!(validate_config_key(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "noname", ".x", "a.", "a b.c", "1.2x", "a.1b", "a..b", "a.b\nc.d", "ü.x",
        ] {
            assert!(validate_config_key(bad).is_err(), "{bad:?}");
        }
        assert!(validate_config_value("a\0b").is_err());
        assert!(validate_config_value("multi\nline").is_ok());
    }

    #[test]
    fn general_validation() {
        assert!(validate_general("core.autocrlf", "input").is_ok());
        assert!(validate_general("core.autocrlf", "yes").is_err());
        assert!(validate_general("core.filemode", "maybe").is_err());
        assert!(validate_general("pull.rebase", "merges").is_ok());
        assert!(validate_general("commit.gpgsign", "").is_ok());
        assert!(validate_general("user.email", "a b@c").is_err());
        assert!(validate_general("user.name", "Jane Doe").is_ok());
    }

    #[test]
    fn name_and_url_validation() {
        assert!(validate_remote_name("origin").is_ok());
        assert!(validate_remote_name("up-stream_2").is_ok());
        for bad in ["", "-x", "a b", "a..b", "x.lock", "a:b", ".h", "a/"] {
            assert!(validate_remote_name(bad).is_err(), "{bad:?}");
        }
        for ok in [
            "https://example.com/a.git",
            "git@github.com:me/r.git",
            "/tmp/some dir/r.git",
            "../rel",
            "file:///tmp/r",
            "ssh://git@h:22/r",
        ] {
            assert!(validate_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            " x",
            "-oProxy=x",
            "https://",
            "ht tp://x",
            "a\nb",
            "://x",
        ] {
            assert!(validate_url(bad).is_err(), "{bad:?}");
        }
    }

    fn remote(name: &str, f: &str, p: &str) -> Remote {
        Remote {
            name: name.into(),
            fetch_url: f.into(),
            push_url: p.into(),
        }
    }

    fn texts(c: &[GitCommand]) -> Vec<String> {
        c.iter().map(|c| c.display_args()).collect()
    }

    #[test]
    fn remote_edit_command_construction() {
        let cwd = Path::new("/r");
        let old = remote("origin", "https://a/x", "https://a/x");
        assert!(
            remote_edit_commands(cwd, &old, "origin", "https://a/x", "https://a/x")
                .unwrap()
                .is_empty()
        );
        let c = remote_edit_commands(cwd, &old, "up", "https://b/x", "https://b/x").unwrap();
        assert_eq!(
            texts(&c),
            vec![
                "remote set-url -- origin https://b/x".to_string(),
                "remote rename -- origin up".to_string()
            ]
        );
        let c = remote_edit_commands(cwd, &old, "origin", "https://a/x", "ssh://p/x").unwrap();
        assert_eq!(texts(&c), vec!["remote set-url --push -- origin ssh://p/x"]);
        let custom = remote("origin", "https://a/x", "ssh://p/x");
        let c = remote_edit_commands(cwd, &custom, "origin", "https://a/x", "https://a/x").unwrap();
        assert_eq!(
            texts(&c),
            vec!["config --local --unset-all -- remote.origin.pushurl"]
        );
        assert!(remote_edit_commands(cwd, &old, "bad name", "u", "u").is_err());
        assert!(remote_edit_commands(cwd, &old, "o", "", "u").is_err());
        assert_eq!(
            test_connection_command(cwd, "origin").display_args(),
            "ls-remote --heads --end-of-options origin"
        );
    }

    #[test]
    fn remote_edit_against_real_repo() {
        let r = TestRepo::new();
        run(&r, remote::add(r.path(), "origin", "/tmp/one"));
        run(&r, remote::set_url(r.path(), "origin", "/tmp/push", true));
        let list = || remote::parse_list(&run(&r, remote::list_command(r.path())).stdout_str());
        let old = list().remove(0);
        for c in remote_edit_commands(r.path(), &old, "up", "/tmp/two", "/tmp/two").unwrap() {
            run(&r, c);
        }
        assert_eq!(list(), vec![remote("up", "/tmp/two", "/tmp/two")]);
    }

    #[test]
    fn tracking_texts() {
        let mut b = Branch {
            name: "main".into(),
            full_ref: "refs/heads/main".into(),
            is_remote: false,
            is_current: true,
            commit: String::new(),
            upstream: None,
            ahead: 0,
            behind: 0,
            upstream_gone: false,
            last_commit_time: 0,
            last_commit_subject: String::new(),
        };
        assert_eq!(tracking_text(&b), "");
        b.upstream = Some("o/main".into());
        assert_eq!(tracking_text(&b), "up to date");
        b.ahead = 2;
        assert_eq!(tracking_text(&b), "ahead 2");
        b.behind = 1;
        assert_eq!(tracking_text(&b), "ahead 2, behind 1");
        b.upstream_gone = true;
        assert_eq!(tracking_text(&b), "upstream gone");
    }

    #[test]
    fn ignore_helpers() {
        assert_eq!(normalize_ignore("a\r\nb\r\n\r\n\n"), "a\nb\n");
        assert_eq!(normalize_ignore("  \n\n"), "");
        assert_eq!(normalize_ignore("*.o"), "*.o\n");
        let r = TestRepo::new();
        let common = r.path().join(".git");
        let p = IgnoreTarget::InfoExclude.path(r.path(), &common);
        assert!(p.ends_with(".git/info/exclude"));
        let g = IgnoreTarget::GitIgnore.path(r.path(), &common);
        assert_eq!(read_ignore(&g).unwrap(), "");
        assert_eq!(
            write_ignore(&g, "target/\r\n*.log").unwrap(),
            "target/\n*.log\n"
        );
        assert_eq!(read_ignore(&g).unwrap(), "target/\n*.log\n");
        write_ignore(&p, "secret\n").unwrap();
        r.write("secret", "x");
        r.write("a.log", "x");
        let st = r.git(&["status", "--porcelain", "-uall"]);
        assert!(!st.contains("secret") && !st.contains("a.log"), "{st}");
    }

    #[test]
    fn hooks_listing() {
        use std::os::unix::fs::PermissionsExt;
        let r = TestRepo::new();
        let dir = r.path().join(".git").join("hooks");
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |n: &str, mode: u32| {
            std::fs::write(dir.join(n), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(dir.join(n), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mk("pre-commit", 0o755);
        mk("pre-push.sample", 0o755);
        mk("commit-msg", 0o644);
        mk("post-merge", 0o700);
        let names: Vec<_> = list_hooks(&dir).into_iter().map(|h| h.name).collect();
        assert_eq!(names, vec!["post-merge", "pre-commit"]);
        assert!(list_hooks(&r.path().join("nope")).is_empty());
    }

    #[test]
    fn snapshot_and_global_scope_stay_in_sandbox() {
        let r = TestRepo::new();
        r.write("f", "1");
        r.commit_all("one");
        let bare = TestRepo::bare();
        let url = bare.path().to_str().unwrap();
        run(&r, remote::add(r.path(), "origin", url));
        run(&r, remote::push_set_upstream(r.path(), "origin", "main"));
        let set = |s, k: &str, v: &str| run(&r, cfg::set(r.path(), s, k, v));
        set(ConfigScope::Local, "user.name", "Local");
        set(ConfigScope::Global, "user.name", "Glob");
        set(ConfigScope::Global, "user.email", "g@x");
        set(ConfigScope::Local, "alias.st", "status -s");
        let common = r.path().join(".git");
        let load = || load_snapshot(&GitService::new(), r.path(), &common, &env_for(&r), None);
        let s = load().unwrap();
        let name = effective(&s.config, "user.name").unwrap();
        assert_eq!((name.value(), name.source), ("Local", Source::Local));
        assert_eq!(
            value_in(&s.config, "user.name", Source::Global),
            Some("Glob")
        );
        let email = effective(&s.config, "user.email").unwrap();
        assert_eq!(email.source, Source::Global);
        assert!(email.origin_path().ends_with("gitconfig"));
        assert_eq!(s.remotes.len(), 1);
        let local = |s: &Snapshot| {
            s.branches
                .iter()
                .filter(|b| !b.is_remote)
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(s.branches.len(), 2);
        assert_eq!(local(&s)[0].upstream.as_deref(), Some("origin/main"));
        assert_eq!(tracking_text(&local(&s)[0]), "up to date");
        assert!(s.hooks.is_empty());
        run(&r, branch::unset_upstream(r.path(), "main"));
        assert_eq!(local(&load().unwrap())[0].upstream, None);
        let g = std::fs::read_to_string(r.home().join("gitconfig")).unwrap();
        assert!(g.contains("Glob") && g.contains("g@x"));
    }
}
