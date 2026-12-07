//! Saved SFTP passwords in the system keyring, through `secret-tool` (package `libsecret-tools`).
//!
//! Nothing is stored by this program itself: the password goes to the desktop's secret service
//! (GNOME Keyring, KWallet's secret service, ...) under the attributes
//! `application=turtlegit service=sftp user=.. host=.. port=..` and never into the settings
//! file. No `secret-tool` or no running secret service means no saving, with no weaker fallback.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::session::Target;

/// Environment of the ssh process that tells the askpass helper which entry to use.
pub const ENV_USER: &str = "TURTLEGIT_KR_USER";
pub const ENV_HOST: &str = "TURTLEGIT_KR_HOST";
pub const ENV_PORT: &str = "TURTLEGIT_KR_PORT";
/// `use` = answer the password prompt from the keyring, `store` = ask, then save the answer.
pub const ENV_MODE: &str = "TURTLEGIT_KR_MODE";
/// Overrides the program name (tests point it at a fake).
pub const ENV_PROGRAM: &str = "TURTLEGIT_SECRET_TOOL";

/// One keyring entry: the account of a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub user: String,
    pub host: String,
    pub port: u16,
}

impl Account {
    pub fn of(target: &Target) -> Account {
        Account {
            user: target.user.clone().unwrap_or_default(),
            host: target.host.clone(),
            port: target.port.unwrap_or(22),
        }
    }

    /// The account described by the helper's environment, if complete.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Option<Account> {
        let host = get(ENV_HOST).filter(|h| !h.is_empty())?;
        Some(Account {
            user: get(ENV_USER).unwrap_or_default(),
            host,
            port: get(ENV_PORT)?.parse().ok()?,
        })
    }

    pub fn env(&self, mode: &str) -> Vec<(String, String)> {
        vec![
            (ENV_USER.into(), self.user.clone()),
            (ENV_HOST.into(), self.host.clone()),
            (ENV_PORT.into(), self.port.to_string()),
            (ENV_MODE.into(), mode.into()),
        ]
    }

    fn attrs(&self) -> Vec<String> {
        [
            ("application", "turtlegit".to_owned()),
            ("service", "sftp".into()),
            ("user", self.user.clone()),
            ("host", self.host.clone()),
            ("port", self.port.to_string()),
        ]
        .into_iter()
        .flat_map(|(k, v)| [k.to_owned(), v])
        .collect()
    }

    fn label(&self) -> String {
        format!("TurtleGIT SFTP {}@{}:{}", self.user, self.host, self.port)
    }
}

fn program() -> String {
    std::env::var(ENV_PROGRAM)
        .ok()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "secret-tool".into())
}

struct Out {
    ok: bool,
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
}

/// Run secret-tool with a time limit (a missing session bus can make it hang).
fn run(args: &[String], stdin: Option<&str>) -> Result<Out, String> {
    let mut child = Command::new(program())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "secret-tool is not installed (package libsecret-tools)".to_owned()
            } else {
                format!("cannot start secret-tool: {e}")
            }
        })?;
    if let Some(mut si) = child.stdin.take() {
        if let Some(t) = stdin {
            let _ = si.write_all(t.as_bytes());
        }
    }
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > Duration::from_secs(10) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the keyring did not answer".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    }
    let o = child.wait_with_output().map_err(|e| e.to_string())?;
    Ok(Out {
        ok: o.status.success(),
        code: o.status.code(),
        stdout: o.stdout,
        stderr: String::from_utf8_lossy(&o.stderr).trim().to_owned(),
    })
}

/// `Ok(())` when passwords can be saved, else the reason in words for the dialog.
pub fn availability() -> Result<(), String> {
    // An unknown entry answers with exit code 1 and no message; a missing service or bus prints
    // an error.
    let probe = vec![
        "lookup".to_owned(),
        "application".into(),
        "turtlegit-probe".into(),
    ];
    let o = run(&probe, None)?;
    if o.ok || (o.code == Some(1) && o.stderr.is_empty()) {
        Ok(())
    } else if o.stderr.is_empty() {
        Err("the system keyring is not available".into())
    } else {
        Err(format!(
            "the system keyring is not available ({})",
            o.stderr
        ))
    }
}

/// The saved password, if there is one.
pub fn lookup(a: &Account) -> Option<String> {
    let mut args = vec!["lookup".to_owned()];
    args.extend(a.attrs());
    let o = run(&args, None).ok()?;
    let s = String::from_utf8(o.stdout).ok()?;
    (o.ok && !s.is_empty()).then_some(s)
}

pub fn store(a: &Account, password: &str) -> Result<(), String> {
    let mut args = vec!["store".to_owned(), format!("--label={}", a.label())];
    args.extend(a.attrs());
    let o = run(&args, Some(password))?;
    if o.ok {
        Ok(())
    } else {
        Err(if o.stderr.is_empty() {
            "the keyring refused to store the password".into()
        } else {
            o.stderr
        })
    }
}

/// Forget the saved password (nothing to do when there is none).
pub fn clear(a: &Account) {
    let mut args = vec!["clear".to_owned()];
    args.extend(a.attrs());
    let _ = run(&args, None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    /// The program override is process-wide: tests that use it run one at a time.
    static LOCK: Mutex<()> = Mutex::new(());

    /// A fake `secret-tool` that keeps entries as files in `dir`.
    fn fake(dir: &std::path::Path) -> std::path::PathBuf {
        let p = dir.join("secret-tool");
        let script = format!(
            "#!/bin/sh\nd='{}/db'\nmkdir -p \"$d\"\ncmd=$1; shift\n\
             case \"$1\" in --label=*) shift;; esac\n\
             key=$(echo \"$*\" | tr -c 'A-Za-z0-9\\n' '_')\n\
             case $cmd in\n\
             store) cat > \"$d/$key\";;\n\
             lookup) [ -f \"$d/$key\" ] && cat \"$d/$key\" || exit 1;;\n\
             clear) rm -f \"$d/$key\";;\n\
             esac\n",
            dir.display()
        );
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn acct() -> Account {
        Account {
            user: "bob".into(),
            host: "h.example".into(),
            port: 2222,
        }
    }

    #[test]
    fn store_lookup_clear_round_trip() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let d = std::env::temp_dir().join(format!("tg-kr-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::env::set_var(ENV_PROGRAM, fake(&d));
        assert_eq!(availability(), Ok(()));
        assert_eq!(lookup(&acct()), None);
        store(&acct(), "s3cret pw").unwrap();
        assert_eq!(lookup(&acct()).as_deref(), Some("s3cret pw"));
        let other = Account { port: 22, ..acct() };
        assert_eq!(lookup(&other), None);
        clear(&acct());
        assert_eq!(lookup(&acct()), None);
        std::env::remove_var(ENV_PROGRAM);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_tool_is_reported() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var(ENV_PROGRAM, "/nonexistent/secret-tool");
        let e = availability().unwrap_err();
        std::env::remove_var(ENV_PROGRAM);
        assert!(e.contains("not installed"), "{e}");
    }

    #[test]
    fn account_env_round_trip() {
        let env = acct().env("use");
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(Account::from_env(get), Some(acct()));
        assert_eq!(Account::from_env(|_| None), None);
        let t = Target {
            user: Some("u".into()),
            host: "h".into(),
            port: None,
            identity: None,
        };
        assert_eq!(Account::of(&t).port, 22);
    }
}
