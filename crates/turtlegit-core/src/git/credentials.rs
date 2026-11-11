//! Non-interactive credential plumbing.
//!
//! [`GitService`](super::GitService) already sets `GIT_TERMINAL_PROMPT=0`, so git
//! never waits on a terminal. Network commands (clone, fetch, push, pull) can
//! still need a password or an SSH passphrase; this module prepares the
//! environment of such a [`GitCommand`] so the question reaches the user through
//! the GUI instead of failing or hanging.
//!
//! # How the UI crate provides the askpass helper (not built here)
//!
//! git (`GIT_ASKPASS`) and OpenSSH (`SSH_ASKPASS`) run an *executable* with the
//! prompt text as the single argument (`Username for 'https://host': `,
//! `Password for 'https://user@host': `, `Enter passphrase for key '...': `,
//! host-key questions ...) and read the answer from its stdout. The plan:
//!
//! 1. At startup the `turtlegit` binary calls [`write_askpass_wrapper`] once to
//!    create a tiny shell script in its config/cache dir that re-invokes the
//!    app itself with [`ASKPASS_MODE_ENV`] set.
//! 2. `main()` checks [`is_askpass_invocation`] first thing. If true it does not
//!    open the main window: it shows a small modal prompt (use
//!    [`classify_prompt`] to pick the title and whether the input is masked),
//!    prints the answer to stdout and exits 0 (non-zero = user cancelled).
//! 3. Network operations wrap their command with [`apply`] passing the wrapper
//!    path in [`CredentialOptions::askpass`].
//!
//! Without an askpass program [`apply`] makes git fail fast: `BatchMode=yes` for
//! SSH and empty askpass variables so nothing can block.
//!
//! Caveat: `GIT_SSH_COMMAND` overrides `core.sshCommand`; pass the user's own
//! command in [`CredentialOptions::ssh_command`] to keep custom ssh options.

use std::ffi::OsString;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::GitCommand;

/// Environment variable that tells the app binary it was started as an askpass helper.
pub const ASKPASS_MODE_ENV: &str = "TURTLEGIT_ASKPASS";

/// Line the askpass helper writes to stderr when the user cancels (or closes) the prompt.
/// git and ssh pass the helper's stderr through, so it ends up in the command log and lets
/// the result classifier tell "cancelled" from "wrong password".
pub const ASKPASS_CANCEL_MARKER: &str = "turtlegit: credential prompt cancelled by the user";

/// True when the log shows that the user cancelled a credential prompt.
pub fn credentials_cancelled(log: &str) -> bool {
    log.contains(ASKPASS_CANCEL_MARKER)
}

#[derive(Debug, Clone, Default)]
pub struct CredentialOptions {
    /// Executable git/ssh should run to ask the user; `None` = never prompt.
    pub askpass: Option<PathBuf>,
    /// ssh program or full command used for `GIT_SSH_COMMAND`; default `ssh`.
    pub ssh_command: Option<String>,
}

/// The environment variables [`apply`] sets, as pairs.
pub fn env_for(opts: &CredentialOptions) -> Vec<(OsString, OsString)> {
    let ssh = opts
        .ssh_command
        .clone()
        .unwrap_or_else(|| "ssh".to_string());
    let kv = |k: &str, v: OsString| (OsString::from(k), v);
    let mut env = vec![kv("GIT_TERMINAL_PROMPT", "0".into())];
    match &opts.askpass {
        Some(p) => {
            let p = p.as_os_str().to_owned();
            env.push(kv("GIT_ASKPASS", p.clone()));
            env.push(kv("SSH_ASKPASS", p));
            // Use SSH_ASKPASS even though a terminal or no DISPLAY may be present.
            env.push(kv("SSH_ASKPASS_REQUIRE", "force".into()));
            // BatchMode must be off for ssh to ask at all; limit retries so a wrong
            // password cannot loop forever.
            env.push(kv(
                "GIT_SSH_COMMAND",
                format!("{ssh} -o BatchMode=no -o NumberOfPasswordPrompts=1").into(),
            ));
        }
        None => {
            // An empty GIT_ASKPASS makes git fall through to "fail"; BatchMode makes ssh fail
            // instead of asking for passphrases, passwords or host-key confirmation.
            env.push(kv("GIT_ASKPASS", "".into()));
            env.push(kv("SSH_ASKPASS", "".into()));
            env.push(kv(
                "GIT_SSH_COMMAND",
                format!("{ssh} -o BatchMode=yes").into(),
            ));
        }
    }
    env
}

/// Add the credential environment to `cmd`.
pub fn apply(mut cmd: GitCommand, opts: &CredentialOptions) -> GitCommand {
    cmd.env.extend(env_for(opts));
    cmd
}

/// True when the process was started as the askpass helper.
pub fn is_askpass_invocation<I, K, V>(vars: I) -> bool
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    vars.into_iter()
        .any(|(k, v)| k.as_ref() == ASKPASS_MODE_ENV && !v.as_ref().is_empty() && v.as_ref() != "0")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    Username,
    Password,
    /// SSH key passphrase.
    Passphrase,
    /// SSH yes/no question (host key confirmation).
    Confirm,
    Other,
}

impl PromptKind {
    /// Whether the typed answer must be masked.
    pub fn is_secret(self) -> bool {
        matches!(self, Self::Password | Self::Passphrase)
    }
}

/// Classify the prompt text git/ssh passes to the askpass program.
pub fn classify_prompt(prompt: &str) -> PromptKind {
    let p = prompt.trim().to_ascii_lowercase();
    if p.starts_with("username for") {
        PromptKind::Username
    } else if p.starts_with("password for") || p.contains("'s password") {
        PromptKind::Password
    } else if p.contains("passphrase") || p.starts_with("enter pin for") {
        PromptKind::Passphrase
    } else if p.contains("(yes/no") || p.contains("continue connecting") {
        PromptKind::Confirm
    } else {
        PromptKind::Other
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Contents of the wrapper script that re-invokes `exe` as the askpass helper.
pub fn askpass_wrapper_script(exe: &Path) -> String {
    format!(
        "#!/bin/sh\n{ASKPASS_MODE_ENV}=1 exec {} \"$@\"\n",
        sh_quote(&exe.to_string_lossy())
    )
}

/// Create (or refresh) the executable wrapper `<dir>/turtlegit-askpass.sh` for `exe`
/// and return its path. Safe to call at every start-up.
pub fn write_askpass_wrapper(dir: &Path, exe: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("turtlegit-askpass.sh");
    let script = askpass_wrapper_script(exe);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(script.as_str()) {
        // Write to a temp name and rename so a concurrently started git never
        // executes a half-written script.
        let tmp = dir.join(format!(".turtlegit-askpass.{}.tmp", std::process::id()));
        std::fs::write(&tmp, script)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700))?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::unique_dir;
    use std::process::Command;

    fn get(env: &[(OsString, OsString)], k: &str) -> Option<String> {
        env.iter()
            .rev()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.to_string_lossy().into_owned())
    }

    #[test]
    fn env_without_askpass_is_fail_fast() {
        let e = env_for(&CredentialOptions::default());
        assert_eq!(get(&e, "GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
        assert_eq!(get(&e, "GIT_ASKPASS").as_deref(), Some(""));
        assert_eq!(
            get(&e, "GIT_SSH_COMMAND").as_deref(),
            Some("ssh -o BatchMode=yes")
        );
    }

    #[test]
    fn env_with_askpass_routes_prompts_to_helper() {
        let e = env_for(&CredentialOptions {
            askpass: Some(PathBuf::from("/opt/tg/askpass.sh")),
            ssh_command: Some("ssh -i /k".into()),
        });
        assert_eq!(
            get(&e, "GIT_ASKPASS").as_deref(),
            Some("/opt/tg/askpass.sh")
        );
        assert_eq!(
            get(&e, "SSH_ASKPASS").as_deref(),
            Some("/opt/tg/askpass.sh")
        );
        assert_eq!(get(&e, "SSH_ASKPASS_REQUIRE").as_deref(), Some("force"));
        let ssh = get(&e, "GIT_SSH_COMMAND").unwrap();
        assert!(ssh.starts_with("ssh -i /k ") && ssh.contains("BatchMode=no"));
    }

    #[test]
    fn apply_appends_to_command_env() {
        let c = apply(
            GitCommand::new(["fetch"]).env("A", "1"),
            &CredentialOptions::default(),
        );
        assert_eq!(get(&c.env, "A").as_deref(), Some("1"));
        assert!(get(&c.env, "GIT_ASKPASS").is_some());
    }

    #[test]
    fn prompt_classification() {
        use PromptKind::*;
        let cases = [
            ("Username for 'https://github.com': ", Username),
            ("Password for 'https://u@github.com': ", Password),
            ("u@host's password: ", Password),
            (
                "Enter passphrase for key '/home/u/.ssh/id_ed25519': ",
                Passphrase,
            ),
            (
                "Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
                Confirm,
            ),
            ("something else", Other),
        ];
        for (p, k) in cases {
            assert_eq!(classify_prompt(p), k, "{p}");
        }
        assert!(Password.is_secret() && Passphrase.is_secret());
        assert!(!Username.is_secret());
    }

    #[test]
    fn cancel_marker_detected() {
        let log = format!("{ASKPASS_CANCEL_MARKER}\nfatal: could not read Username");
        assert!(credentials_cancelled(&log));
        assert!(!credentials_cancelled(
            "fatal: Authentication failed for 'x'"
        ));
    }

    #[test]
    fn askpass_invocation_detection() {
        assert!(is_askpass_invocation([(ASKPASS_MODE_ENV, "1")]));
        assert!(!is_askpass_invocation([(ASKPASS_MODE_ENV, "0")]));
        assert!(!is_askpass_invocation([("HOME", "/")]));
    }

    #[test]
    fn wrapper_script_runs_and_sets_env_marker() {
        let d = unique_dir("askpass");
        // A stand-in "app" that prints the marker and its argument.
        let app = d.join("fake app's bin");
        std::fs::write(
            &app,
            format!("#!/bin/sh\necho \"${ASKPASS_MODE_ENV}:$1\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
        let w = write_askpass_wrapper(&d.join("cfg"), &app).unwrap();
        // idempotent
        assert_eq!(write_askpass_wrapper(&d.join("cfg"), &app).unwrap(), w);
        let out = Command::new(&w).arg("Password for 'x': ").output();
        // Another test thread forking while we wrote the file can yield ETXTBSY; retry once.
        let out = match out {
            Ok(o) => o,
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
                Command::new(&w).arg("Password for 'x': ").output().unwrap()
            }
        };
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "1:Password for 'x':"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
