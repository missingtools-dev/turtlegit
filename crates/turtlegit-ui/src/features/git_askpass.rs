//! Credential prompts without a terminal (step 2.5, part A).
//!
//! The `turtlegit` binary doubles as the askpass helper for git (`GIT_ASKPASS`) and OpenSSH
//! (`SSH_ASKPASS`):
//!
//! * [`prepare_network_command`] adds the environment (`GIT_ASKPASS`, `SSH_ASKPASS`,
//!   `SSH_ASKPASS_REQUIRE=force`, `GIT_TERMINAL_PROMPT=0`, a `GIT_SSH_COMMAND` that allows
//!   one prompt) to a git command. It lazily writes the wrapper script
//!   (`<runtime dir>/turtlegit/turtlegit-askpass.sh`, mode 0700) that re-executes this binary
//!   with `TURTLEGIT_ASKPASS=1`. `git_common::network_command` calls it, so every network
//!   command (clone, fetch, pull, push, ls-remote) gets it by using that hook; use
//!   [`prepare_network_command`] directly only when not going through `git_common`.
//!   The user's configured `credential.helper`s are not touched: git consults them first and
//!   only asks the helper when they have nothing.
//! * `main()` calls [`early_branch`] first thing. When started as the helper it shows
//!   [`AskpassDialog`] (masked input for passwords/passphrases, plain text for user names,
//!   Yes/No for host-key questions), prints the answer to stdout and returns the exit code
//!   (0 = answered, 1 = cancelled). Nothing else (settings, logging, main window) is
//!   initialised in that mode.
//!
//! Verified end to end under Xvfb with xdotool, see `tests/askpass_e2e.rs`.

#![allow(dead_code)] // `prepare_network_command` is consumed by the network dialogs

use std::cell::RefCell;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::OnceLock;

use slint::ComponentHandle;
use turtlegit_core::git::credentials::{self, classify_prompt, CredentialOptions, PromptKind};
use turtlegit_core::git::GitCommand;
use turtlegit_core::sftp::keyring;

use crate::AskpassDialog;

// ----------------------------------------------------------- git side ---

/// Directory for the wrapper script: `$XDG_RUNTIME_DIR/turtlegit` (private, tmpfs), else
/// `$XDG_CACHE_HOME/turtlegit`, else `$HOME/.cache/turtlegit`.
pub fn askpass_dir_from(
    runtime: Option<&str>,
    cache: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    let non_empty = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(PathBuf::from);
    if let Some(r) = non_empty(runtime) {
        return Some(r.join("turtlegit"));
    }
    if let Some(c) = non_empty(cache) {
        return Some(c.join("turtlegit"));
    }
    non_empty(home).map(|h| h.join(".cache").join("turtlegit"))
}

fn askpass_dir() -> Option<PathBuf> {
    let get = |k| std::env::var(k).ok();
    askpass_dir_from(
        get("XDG_RUNTIME_DIR").as_deref(),
        get("XDG_CACHE_HOME").as_deref(),
        get("HOME").as_deref(),
    )
}

/// The credential options used when `git_common::set_credential_options` was never called:
/// the wrapper is written once (first use) and reused.
pub fn default_options() -> CredentialOptions {
    static OPTS: OnceLock<CredentialOptions> = OnceLock::new();
    OPTS.get_or_init(|| {
        let askpass = askpass_dir().and_then(|dir| {
            let exe = std::env::current_exe().ok()?;
            match credentials::write_askpass_wrapper(&dir, &exe) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!("cannot write askpass wrapper in {}: {e}", dir.display());
                    None
                }
            }
        });
        CredentialOptions {
            askpass,
            // Keep a custom ssh the user configured through the environment.
            ssh_command: std::env::var("GIT_SSH_COMMAND")
                .ok()
                .filter(|s| !s.trim().is_empty()),
        }
    })
    .clone()
}

/// Add the askpass environment to a network command (clone, fetch, pull, push, ls-remote).
pub fn prepare_network_command(cmd: GitCommand) -> GitCommand {
    let mut opts = super::git_common::credential_options();
    if opts.ssh_command.is_none() {
        // `GIT_SSH_COMMAND` (set by `credentials::apply`) overrides `core.sshCommand`, so
        // carry the user's configured command over instead of silently dropping it.
        opts.ssh_command = configured_ssh_command(cmd.cwd.as_deref());
    }
    credentials::apply(cmd, &opts)
}

/// `git config --get core.sshCommand` as seen from `cwd` (local, global, system).
fn configured_ssh_command(cwd: Option<&std::path::Path>) -> Option<String> {
    let mut c = GitCommand::new(["config", "--get", "core.sshCommand"]);
    if let Some(d) = cwd.filter(|d| d.is_dir()) {
        c = c.cwd(d);
    }
    let out = turtlegit_core::git::GitService::new().run(&c, None).ok()?;
    let v = out.stdout_str().trim().to_string();
    (out.success() && !v.is_empty()).then_some(v)
}

// ------------------------------------------------------------ prompt side ---

/// How the prompt window should look and answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSpec {
    pub title: String,
    pub secret: bool,
    /// Yes/No buttons instead of a text field.
    pub confirm: bool,
    /// ssh's `SSH_ASKPASS_PROMPT=confirm` protocol: the answer is the exit code only.
    pub exit_code_answer: bool,
    /// `SSH_ASKPASS_PROMPT=none`: just an information message with an OK button.
    pub info_only: bool,
}

/// Decide the window from the prompt text and the optional `SSH_ASKPASS_PROMPT` value.
pub fn prompt_spec(prompt: &str, ssh_prompt_kind: Option<&str>) -> PromptSpec {
    let kind = classify_prompt(prompt);
    let (confirm, exit_code_answer, info_only) = match ssh_prompt_kind {
        Some("confirm") => (true, true, false),
        Some("none") => (false, false, true),
        _ => (kind == PromptKind::Confirm, false, false),
    };
    let title = match kind {
        _ if info_only => "SSH message",
        PromptKind::Username => "Git user name",
        PromptKind::Password => "Git password",
        PromptKind::Passphrase => "SSH key passphrase",
        PromptKind::Confirm => "Confirm connection",
        PromptKind::Other if confirm => "Confirm",
        PromptKind::Other => "Git credentials",
    };
    PromptSpec {
        title: title.into(),
        secret: kind.is_secret(),
        confirm,
        exit_code_answer,
        info_only,
    }
}

/// What the user did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Text(String),
    Yes,
    No,
    Cancelled,
}

/// stdout text (if any) and process exit code for an answer.
pub fn render_answer(spec: &PromptSpec, a: &Answer) -> (Option<String>, i32) {
    match a {
        Answer::Cancelled => (None, 1),
        Answer::Text(t) => (Some(format!("{t}\n")), 0),
        Answer::Yes if spec.exit_code_answer || spec.info_only => (None, 0),
        Answer::Yes => (Some("yes\n".into()), 0),
        Answer::No if spec.exit_code_answer => (None, 1),
        Answer::No => (Some("no\n".into()), 0),
    }
}

/// `Some(prompt)` when the environment says this process is the askpass helper.
pub fn askpass_request<I, K, V>(vars: I, args: &[String]) -> Option<String>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    if !credentials::is_askpass_invocation(vars) {
        return None;
    }
    let prompt = args.join(" ");
    Some(if prompt.trim().is_empty() {
        "Input required".into()
    } else {
        prompt
    })
}

/// Call first in `main()`: runs the helper and returns the exit code when this process was
/// started as the askpass helper, `None` for a normal start.
pub fn early_branch() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let vars: Vec<(String, String)> = std::env::vars().collect();
    let prompt = askpass_request(vars.iter().map(|(k, v)| (k.as_str(), v.as_str())), &args)?;
    let ssh_kind = std::env::var("SSH_ASKPASS_PROMPT").ok();
    let spec = prompt_spec(&prompt, ssh_kind.as_deref());
    // SFTP password saved in the system keyring: only the "password:" prompt, never others
    let account = (classify_prompt(&prompt) == PromptKind::Password)
        .then(|| keyring::Account::from_env(|k| std::env::var(k).ok()))
        .flatten();
    let keyring_mode = std::env::var(keyring::ENV_MODE).ok();
    if let (Some(a), Some("use")) = (&account, keyring_mode.as_deref()) {
        if let Some(pw) = keyring::lookup(a) {
            let mut so = std::io::stdout().lock();
            let _ = so.write_all(format!("{pw}\n").as_bytes());
            let _ = so.flush();
            return Some(0);
        }
    }
    let answer = ask(&prompt, &spec).unwrap_or(Answer::Cancelled);
    if let (Some(a), Answer::Text(t)) = (&account, &answer) {
        if keyring_mode.is_some() && !t.is_empty() {
            if let Err(e) = keyring::store(a, t) {
                eprintln!("TurtleGIT: password not saved: {e}");
            }
        }
    }
    let (out, code) = render_answer(&spec, &answer);
    if answer == Answer::Cancelled {
        // Reaches the command log through git/ssh, see `credentials_cancelled`.
        eprintln!("{}", credentials::ASKPASS_CANCEL_MARKER);
    }
    if let Some(text) = out {
        let mut so = std::io::stdout().lock();
        let _ = so.write_all(text.as_bytes());
        let _ = so.flush();
    }
    Some(code)
}

/// Show the prompt window and wait for the answer. `None` when no window can be shown.
fn ask(prompt: &str, spec: &PromptSpec) -> Option<Answer> {
    let dlg = crate::theme::themed(AskpassDialog::new()).ok()?;
    dlg.set_heading(spec.title.as_str().into());
    dlg.set_prompt(prompt.trim().into());
    dlg.set_secret(spec.secret);
    dlg.set_confirm(spec.confirm);
    dlg.set_info_only(spec.info_only);
    let answer: Rc<RefCell<Option<Answer>>> = Rc::default();
    let finish =
        |a: Answer, answer: &Rc<RefCell<Option<Answer>>>, weak: slint::Weak<AskpassDialog>| {
            *answer.borrow_mut() = Some(a);
            if let Some(d) = weak.upgrade() {
                let _ = d.hide();
            }
        };
    dlg.on_accepted({
        let (answer, weak) = (Rc::clone(&answer), dlg.as_weak());
        move |t| finish(Answer::Text(t.to_string()), &answer, weak.clone())
    });
    dlg.on_answered_yes({
        let (answer, weak) = (Rc::clone(&answer), dlg.as_weak());
        move |yes| {
            finish(
                if yes { Answer::Yes } else { Answer::No },
                &answer,
                weak.clone(),
            )
        }
    });
    dlg.on_cancelled({
        let (answer, weak) = (Rc::clone(&answer), dlg.as_weak());
        move || finish(Answer::Cancelled, &answer, weak.clone())
    });
    dlg.window()
        .on_close_requested(|| slint::CloseRequestResponse::HideWindow);
    dlg.show().ok()?;
    dlg.run().ok()?;
    let a = answer.borrow_mut().take();
    Some(a.unwrap_or(Answer::Cancelled))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use turtlegit_core::git::credentials::ASKPASS_MODE_ENV;

    #[test]
    fn core_ssh_command_is_carried_into_git_ssh_command() {
        let dir = std::env::temp_dir().join(format!("tg-sshcmd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        git(&["config", "core.sshCommand", "ssh -i /tmp/k"]);
        let c = prepare_network_command(GitCommand::new(["fetch"]).cwd(&dir));
        let _ = std::fs::remove_dir_all(&dir);
        if std::env::var_os("GIT_SSH_COMMAND").is_none() {
            let v = get(&c, "GIT_SSH_COMMAND").unwrap();
            assert!(v.starts_with("ssh -i /tmp/k "), "{v}");
            assert!(v.contains("BatchMode=no"), "{v}");
        }
    }

    fn get(c: &GitCommand, k: &str) -> Option<String> {
        c.env
            .iter()
            .rev()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.to_string_lossy().into_owned())
    }

    #[test]
    fn dir_preference() {
        assert_eq!(
            askpass_dir_from(Some("/run/user/1"), Some("/c"), Some("/h")),
            Some(PathBuf::from("/run/user/1/turtlegit"))
        );
        assert_eq!(
            askpass_dir_from(Some(""), Some("/c"), Some("/h")),
            Some(PathBuf::from("/c/turtlegit"))
        );
        assert_eq!(
            askpass_dir_from(None, None, Some("/h")),
            Some(PathBuf::from("/h/.cache/turtlegit"))
        );
        assert_eq!(askpass_dir_from(None, None, None), None);
    }

    #[test]
    fn network_command_env_is_complete() {
        let d = std::env::temp_dir().join(format!("tg-askpass-env-{}", std::process::id()));
        let w = credentials::write_askpass_wrapper(&d, Path::new("/bin/true")).unwrap();
        crate::features::git_common::set_credential_options(CredentialOptions {
            askpass: Some(w.clone()),
            ssh_command: None,
        });
        let c = prepare_network_command(GitCommand::new(["fetch"]));
        let w = w.to_string_lossy().into_owned();
        assert_eq!(get(&c, "GIT_ASKPASS").as_deref(), Some(w.as_str()));
        assert_eq!(get(&c, "SSH_ASKPASS").as_deref(), Some(w.as_str()));
        assert_eq!(get(&c, "SSH_ASKPASS_REQUIRE").as_deref(), Some("force"));
        assert_eq!(get(&c, "GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
        assert!(get(&c, "GIT_SSH_COMMAND").unwrap().contains("BatchMode=no"));
        // wrapper content and mode
        let script = std::fs::read_to_string(&w).unwrap();
        assert!(script.starts_with("#!/bin/sh\n") && script.contains("TURTLEGIT_ASKPASS=1 exec"));
        let mode = std::fs::metadata(&w).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn specs() {
        let s = prompt_spec("Password for 'https://u@h': ", None);
        assert!(s.secret && !s.confirm);
        assert_eq!(s.title, "Git password");
        let s = prompt_spec("Username for 'https://h': ", None);
        assert!(!s.secret && !s.confirm);
        let s = prompt_spec("Enter passphrase for key '/k': ", None);
        assert!(s.secret);
        let s = prompt_spec(
            "Are you sure you want to continue connecting (yes/no)? ",
            None,
        );
        assert!(s.confirm && !s.exit_code_answer);
        let s = prompt_spec("Host key changed. Continue?", Some("confirm"));
        assert!(s.confirm && s.exit_code_answer);
        assert!(prompt_spec("Hello", Some("none")).info_only);
    }

    #[test]
    fn answers() {
        let text = prompt_spec("Username for 'x': ", None);
        assert_eq!(
            render_answer(&text, &Answer::Text("bob".into())),
            (Some("bob\n".into()), 0)
        );
        assert_eq!(render_answer(&text, &Answer::Cancelled), (None, 1));
        let old = prompt_spec("continue connecting (yes/no)?", None);
        assert_eq!(render_answer(&old, &Answer::Yes), (Some("yes\n".into()), 0));
        assert_eq!(render_answer(&old, &Answer::No), (Some("no\n".into()), 0));
        let new = prompt_spec("ok?", Some("confirm"));
        assert_eq!(render_answer(&new, &Answer::Yes), (None, 0));
        assert_eq!(render_answer(&new, &Answer::No), (None, 1));
    }

    #[test]
    fn early_detection() {
        let args = vec!["Password for 'x': ".to_string()];
        assert_eq!(
            askpass_request([(ASKPASS_MODE_ENV, "1")], &args).as_deref(),
            Some("Password for 'x': ")
        );
        assert!(askpass_request([("HOME", "/")], &args).is_none());
        assert!(askpass_request([(ASKPASS_MODE_ENV, "0")], &args).is_none());
        assert_eq!(
            askpass_request([(ASKPASS_MODE_ENV, "1")], &[]).as_deref(),
            Some("Input required")
        );
    }
}
