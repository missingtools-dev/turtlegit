//! Command building and validation for `git clone` and `git init` (step 2.5).
//!
//! Pure functions only: URL classification, folder-name derivation, argument
//! construction and input validation. The UI crate runs the resulting
//! [`GitCommand`]s through the progress window; network credentials are added
//! by the caller (`git_common::network_command`).

use std::path::{Path, PathBuf};

use super::GitCommand;

// ------------------------------------------------------------------- URLs ---

/// True when `s` (trimmed) looks like a clonable git location: `https://`, `http://`,
/// `ssh://`, `git://`, `file://`, or scp-like `user@host:path`.
pub fn looks_like_git_url(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() || s.contains(char::is_whitespace) {
        return false;
    }
    const SCHEMES: [&str; 5] = ["https://", "http://", "ssh://", "git://", "file://"];
    if SCHEMES
        .iter()
        .any(|p| s.len() > p.len() && s.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p)))
    {
        return true;
    }
    scp_like(s).is_some()
}

/// `user@host:path` (path non-empty, host without `/`). Returns `(host, path)`.
fn scp_like(s: &str) -> Option<(&str, &str)> {
    let (left, path) = s.split_once(':')?;
    if path.is_empty() || path.starts_with("//") || !left.contains('@') {
        return None;
    }
    let host = left.rsplit_once('@').map_or(left, |(_, h)| h);
    if host.is_empty() || host.contains('/') {
        return None;
    }
    Some((host, path))
}

/// Validate a URL the user typed. `Err` carries a short message for the dialog.
pub fn validate_url(url: &str) -> Result<(), String> {
    let u = url.trim();
    if u.is_empty() {
        return Err("Enter the repository URL".into());
    }
    if u.starts_with('-') {
        return Err("The URL must not start with '-'".into());
    }
    if u.contains(char::is_whitespace) {
        return Err("The URL must not contain spaces".into());
    }
    // Local paths are valid git sources too.
    if looks_like_git_url(u) || u.starts_with('/') || u.starts_with("./") || u.starts_with("../") {
        if folder_name_from_url(u).is_empty() {
            return Err("Cannot derive a folder name from the URL".into());
        }
        return Ok(());
    }
    Err("Not a git URL (use https://, ssh://, git@host:path, file:// or a local path)".into())
}

/// The folder `git clone` would create: last path component without `.git`,
/// ignoring trailing slashes. Empty when none can be derived.
pub fn folder_name_from_url(url: &str) -> String {
    let mut s = url.trim();
    if let Some(i) = s.find(['?', '#']) {
        s = &s[..i];
    }
    let s = s.trim_end_matches('/');
    let s = s.strip_suffix(".git").unwrap_or(s).trim_end_matches('/');
    // Drop scheme and authority so `https://host` alone yields an empty name.
    let rest = match s.find("://") {
        Some(i) => {
            let after = &s[i + 3..];
            match after.find('/') {
                Some(j) => &after[j..],
                None => "",
            }
        }
        None => s,
    };
    let last = rest.rsplit(['/', ':']).next().unwrap_or("").trim();
    if last == "." || last == ".." {
        return String::new();
    }
    last.to_string()
}

// ------------------------------------------------------------------ clone ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloneOptions {
    pub url: String,
    /// Directory the new folder is created in.
    pub parent: PathBuf,
    /// Folder name inside `parent`.
    pub name: String,
    pub branch: String,
    /// 0 = full history.
    pub depth: u32,
    pub recurse_submodules: bool,
    pub bare: bool,
    pub no_checkout: bool,
    /// Empty = git's default (`origin`).
    pub remote_name: String,
}

impl CloneOptions {
    pub fn target(&self) -> PathBuf {
        self.parent.join(&self.name)
    }
}

/// `git clone --progress ... -- <url> <target>`, run in `parent`. Credentials are not added.
pub fn clone_command(o: &CloneOptions) -> GitCommand {
    let mut args: Vec<String> = vec!["clone".into(), "--progress".into()];
    if !o.branch.trim().is_empty() {
        args.push("--branch".into());
        args.push(o.branch.trim().into());
    }
    if o.depth > 0 {
        args.push("--depth".into());
        args.push(o.depth.to_string());
    }
    if o.recurse_submodules {
        args.push("--recurse-submodules".into());
    }
    if o.bare {
        args.push("--bare".into());
    }
    if o.no_checkout && !o.bare {
        args.push("--no-checkout".into());
    }
    if !o.remote_name.trim().is_empty() {
        args.push("--origin".into());
        args.push(o.remote_name.trim().into());
    }
    args.push("--".into());
    args.push(o.url.trim().into());
    let mut c = GitCommand::new(args);
    c.args.push(o.target().into_os_string());
    c.cwd(o.parent.clone())
}

/// Parse the depth field: empty = 0 (full clone).
pub fn parse_depth(s: &str) -> Result<u32, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(0);
    }
    match s.parse::<u32>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err("Depth must be a positive number".into()),
    }
}

/// Problem with the folder name, or with the target not being absent/empty.
pub fn validate_target(parent: &Path, name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Enter a folder name".into());
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err("Invalid folder name".into());
    }
    if parent.as_os_str().is_empty() {
        return Err("Choose a destination directory".into());
    }
    if parent.exists() && !parent.is_dir() {
        return Err("The destination is not a directory".into());
    }
    let target = parent.join(name);
    match std::fs::symlink_metadata(&target) {
        Err(_) => Ok(()),
        Ok(m) if m.is_dir() => match std::fs::read_dir(&target) {
            Ok(mut it) => {
                if it.next().is_none() {
                    Ok(())
                } else {
                    Err(format!("'{name}' already exists and is not empty"))
                }
            }
            Err(e) => Err(format!("Cannot read '{name}': {e}")),
        },
        Ok(_) => Err(format!("'{name}' already exists")),
    }
}

// ------------------------------------------------------------------- init ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitOptions {
    pub dir: PathBuf,
    pub bare: bool,
    /// Empty = git's default.
    pub branch: String,
    /// Make an initial commit (ignored for bare repositories).
    pub initial_commit: bool,
    pub gitignore: bool,
    pub readme: bool,
}

/// Branch name check good enough for the dialog (git has the last word).
pub fn validate_branch_name(name: &str) -> Result<(), String> {
    let n = name.trim();
    if n.is_empty() {
        return Ok(()); // git's default
    }
    let bad = n.starts_with('-')
        || n.starts_with('/')
        || n.ends_with('/')
        || n.ends_with('.')
        || n.ends_with(".lock")
        || n.contains("..")
        || n.contains("//")
        || n.contains("@{")
        || n == "@"
        || n.chars()
            .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c));
    if bad {
        Err("Invalid branch name".into())
    } else {
        Ok(())
    }
}

/// `git init [--bare] [--initial-branch=X]`, run inside `dir` (which must exist).
pub fn init_command(o: &InitOptions) -> GitCommand {
    let mut args = vec!["init".to_string()];
    if o.bare {
        args.push("--bare".into());
    }
    if !o.branch.trim().is_empty() {
        args.push(format!("--initial-branch={}", o.branch.trim()));
    }
    GitCommand::new(args).cwd(o.dir.clone())
}

pub const GITIGNORE_TEMPLATE: &str = "# Build output\ntarget/\nbuild/\ndist/\nnode_modules/\n\n# Logs and temporary files\n*.log\n*.tmp\n*.swp\n*~\n\n# OS files\n.DS_Store\nThumbs.db\n";

pub fn readme_template(dir: &Path) -> String {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into());
    format!("# {name}\n")
}

/// Files the dialog generates, as `(file name, contents)`.
pub fn generated_files(o: &InitOptions) -> Vec<(&'static str, String)> {
    let mut v = Vec::new();
    if o.gitignore && !o.bare {
        v.push((".gitignore", GITIGNORE_TEMPLATE.to_string()));
    }
    if o.readme && !o.bare {
        v.push(("README.md", readme_template(&o.dir)));
    }
    v
}

/// Commands after `git init` for the optional initial commit: stage the generated
/// files (only those present) and commit; an empty commit when none were generated.
pub fn initial_commit_commands(o: &InitOptions, files: &[&str]) -> Vec<GitCommand> {
    if !o.initial_commit || o.bare {
        return vec![];
    }
    let mut v = Vec::new();
    if !files.is_empty() {
        let mut args = vec!["add".to_string(), "--".to_string()];
        args.extend(files.iter().map(|s| s.to_string()));
        v.push(GitCommand::new(args).cwd(o.dir.clone()));
    }
    v.push(GitCommand::new(["commit", "--allow-empty", "-m", "Initial commit"]).cwd(o.dir.clone()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::{hermetic_env, unique_dir};
    use crate::git::GitService;

    #[test]
    fn url_detection() {
        for u in [
            "https://github.com/a/b.git",
            "HTTPS://x/y",
            "ssh://git@host/a/b",
            "git@github.com:a/b.git",
            "file:///tmp/x",
            "git://h/r",
            "  https://h/r.git \n",
        ] {
            assert!(looks_like_git_url(u), "{u}");
        }
        for u in [
            "",
            "hello",
            "hello world",
            "https://",
            "host:path",
            "some text: with spaces",
        ] {
            assert!(!looks_like_git_url(u), "{u}");
        }
    }

    #[test]
    fn url_validation() {
        assert!(validate_url("https://h/a/b.git").is_ok());
        assert!(validate_url("/srv/repos/x.git").is_ok());
        assert!(validate_url("").is_err());
        assert!(validate_url("--upload-pack=evil").is_err());
        assert!(validate_url("not a url").is_err());
        assert!(validate_url("random").is_err());
        assert!(validate_url("https://host/").is_err());
    }

    #[test]
    fn folder_names() {
        let cases = [
            ("https://github.com/user/repo.git", "repo"),
            ("https://github.com/user/repo", "repo"),
            ("https://github.com/user/repo/", "repo"),
            ("https://github.com/user/repo.git/", "repo"),
            ("https://github.com/user/repo.git?x=1#f", "repo"),
            ("git@github.com:user/repo.git", "repo"),
            ("git@github.com:repo.git", "repo"),
            ("ssh://git@host:2222/srv/git/my.proj.git", "my.proj"),
            ("file:///tmp/a/b.git", "b"),
            ("/srv/x/", "x"),
            ("../rel/dir.git", "dir"),
            ("  https://h/r.git  ", "r"),
            ("https://host", ""),
            ("https://host/", ""),
            ("", ""),
        ];
        for (u, n) in cases {
            assert_eq!(folder_name_from_url(u), n, "{u}");
        }
    }

    #[test]
    fn clone_command_building() {
        let o = CloneOptions {
            url: " https://h/r.git ".into(),
            parent: "/tmp/p".into(),
            name: "r".into(),
            branch: "dev".into(),
            depth: 3,
            recurse_submodules: true,
            bare: false,
            no_checkout: true,
            remote_name: "up".into(),
        };
        let c = clone_command(&o);
        let args: Vec<String> = c
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "clone",
                "--progress",
                "--branch",
                "dev",
                "--depth",
                "3",
                "--recurse-submodules",
                "--no-checkout",
                "--origin",
                "up",
                "--",
                "https://h/r.git",
                "/tmp/p/r"
            ]
        );
        assert_eq!(c.cwd.as_deref(), Some(Path::new("/tmp/p")));
        let plain = clone_command(&CloneOptions {
            url: "u".into(),
            parent: "/p".into(),
            name: "n".into(),
            bare: true,
            no_checkout: true,
            ..Default::default()
        });
        assert!(!plain.display_args().contains("--no-checkout"));
        assert!(plain.display_args().contains("--bare"));
    }

    #[test]
    fn depth_parsing() {
        assert_eq!(parse_depth(""), Ok(0));
        assert_eq!(parse_depth(" 5 "), Ok(5));
        assert!(parse_depth("0").is_err());
        assert!(parse_depth("x").is_err());
        assert!(parse_depth("-1").is_err());
    }

    #[test]
    fn target_validation() {
        let d = unique_dir("target");
        assert!(validate_target(&d, "new").is_ok());
        assert!(validate_target(&d, "").is_err());
        assert!(validate_target(&d, "a/b").is_err());
        assert!(validate_target(&d, "..").is_err());
        std::fs::create_dir(d.join("empty")).unwrap();
        assert!(validate_target(&d, "empty").is_ok());
        std::fs::create_dir(d.join("full")).unwrap();
        std::fs::write(d.join("full/f"), "x").unwrap();
        assert!(validate_target(&d, "full").is_err());
        std::fs::write(d.join("file"), "x").unwrap();
        assert!(validate_target(&d, "file").is_err());
        assert!(validate_target(&d.join("file"), "x").is_err());
        assert!(validate_target(&d.join("missing"), "x").is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn branch_names() {
        for ok in ["main", "feature/x", "v1.0", ""] {
            assert!(validate_branch_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "-x", "a b", "a..b", "a:b", "x.lock", "/x", "x/", "a@{b", "a~",
        ] {
            assert!(validate_branch_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn init_command_and_files() {
        let o = InitOptions {
            dir: "/p/x".into(),
            bare: false,
            branch: "trunk".into(),
            initial_commit: true,
            gitignore: true,
            readme: true,
        };
        let c = init_command(&o);
        assert_eq!(c.display_args(), "init --initial-branch=trunk");
        let files = generated_files(&o);
        assert_eq!(files.len(), 2);
        assert_eq!(files[1].1, "# x\n");
        let cmds = initial_commit_commands(&o, &[".gitignore", "README.md"]);
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].display_args(), "add -- .gitignore README.md");
        assert!(initial_commit_commands(&o, &[])[0]
            .display_args()
            .starts_with("commit"));
        let bare = InitOptions { bare: true, ..o };
        assert!(init_command(&bare).display_args().contains("--bare"));
        assert!(generated_files(&bare).is_empty());
        assert!(initial_commit_commands(&bare, &[]).is_empty());
    }

    fn run(c: GitCommand, home: &Path) -> String {
        let mut c = c;
        for (k, v) in hermetic_env(home) {
            c = c.env(k, v);
        }
        GitService::new()
            .run_checked(&c, None)
            .unwrap()
            .stdout_str()
    }

    fn git(dir: &Path, args: &[&str], home: &Path) -> String {
        run(GitCommand::new(args.iter().copied()).cwd(dir), home)
    }

    /// Source repository with branches `main` (3 commits) and `dev`.
    fn source(home: &Path) -> (PathBuf, String) {
        let base = unique_dir("clone-src");
        let src = base.join("src");
        std::fs::create_dir_all(&src).unwrap();
        run(
            init_command(&InitOptions {
                dir: src.clone(),
                branch: "main".into(),
                ..Default::default()
            }),
            home,
        );
        for i in 0..3 {
            std::fs::write(src.join("f.txt"), format!("v{i}")).unwrap();
            git(&src, &["add", "-A"], home);
            git(&src, &["commit", "-q", "-m", &format!("c{i}")], home);
        }
        git(&src, &["checkout", "-q", "-b", "dev"], home);
        std::fs::write(src.join("dev.txt"), "d").unwrap();
        git(&src, &["add", "-A"], home);
        git(&src, &["commit", "-q", "-m", "on dev"], home);
        git(&src, &["checkout", "-q", "main"], home);
        let url = format!("file://{}", src.display());
        (base, url)
    }

    fn opts(url: &str, parent: &Path, name: &str) -> CloneOptions {
        CloneOptions {
            url: url.into(),
            parent: parent.into(),
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn clone_integration_plain_branch_depth_bare() {
        let home = unique_dir("clone-home");
        let (base, url) = source(&home);
        let dest = base.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        assert_eq!(folder_name_from_url(&url), "src");

        // plain
        validate_target(&dest, "plain").unwrap();
        run(clone_command(&opts(&url, &dest, "plain")), &home);
        assert!(dest.join("plain/f.txt").exists());
        let n = git(&dest.join("plain"), &["rev-list", "--count", "HEAD"], &home);
        assert_eq!(n.trim(), "3");
        assert!(validate_target(&dest, "plain").is_err());

        // branch + custom remote name
        let o = CloneOptions {
            branch: "dev".into(),
            remote_name: "up".into(),
            ..opts(&url, &dest, "br")
        };
        run(clone_command(&o), &home);
        assert!(dest.join("br/dev.txt").exists());
        assert_eq!(git(&dest.join("br"), &["remote"], &home).trim(), "up");

        // shallow
        let o = CloneOptions {
            depth: 1,
            ..opts(&url, &dest, "shallow")
        };
        run(clone_command(&o), &home);
        let n = git(
            &dest.join("shallow"),
            &["rev-list", "--count", "HEAD"],
            &home,
        );
        assert_eq!(n.trim(), "1");

        // bare
        let o = CloneOptions {
            bare: true,
            ..opts(&url, &dest, "b.git")
        };
        run(clone_command(&o), &home);
        assert!(dest.join("b.git/HEAD").exists() && !dest.join("b.git/f.txt").exists());

        // no checkout
        let o = CloneOptions {
            no_checkout: true,
            ..opts(&url, &dest, "nc")
        };
        run(clone_command(&o), &home);
        assert!(dest.join("nc/.git").exists() && !dest.join("nc/f.txt").exists());

        // failure surfaces as an error
        let mut bad = clone_command(&opts("file:///definitely/not/here", &dest, "bad"));
        for (k, v) in hermetic_env(&home) {
            bad = bad.env(k, v);
        }
        assert!(GitService::new().run_checked(&bad, None).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn init_integration_with_initial_commit() {
        let home = unique_dir("init-home");
        let dir = unique_dir("init").join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        let o = InitOptions {
            dir: dir.clone(),
            branch: "trunk".into(),
            initial_commit: true,
            gitignore: true,
            readme: true,
            ..Default::default()
        };
        run(init_command(&o), &home);
        let mut names = vec![];
        for (n, c) in generated_files(&o) {
            std::fs::write(dir.join(n), c).unwrap();
            names.push(n);
        }
        for c in initial_commit_commands(&o, &names) {
            run(c, &home);
        }
        let b = git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"], &home);
        assert_eq!(b.trim(), "trunk");
        let files = git(&dir, &["ls-files"], &home);
        assert_eq!(files.trim(), ".gitignore\nREADME.md");

        let bare = unique_dir("init-bare");
        run(
            init_command(&InitOptions {
                dir: bare.clone(),
                bare: true,
                ..Default::default()
            }),
            &home,
        );
        assert!(bare.join("HEAD").exists() && !bare.join(".git").exists());
    }
}
