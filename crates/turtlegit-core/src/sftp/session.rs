//! An SFTP connection made through the system OpenSSH client (`ssh -s <host> sftp`).
//!
//! OpenSSH does the login (keys, agent, `~/.ssh/config`, known_hosts policy, passwords through
//! the askpass helper); this module only starts the process, wires its pipes to a [`Client`]
//! and keeps what `ssh` printed on stderr for error messages.

use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use super::client::{Client, Result, SftpError};
use crate::git::credentials::{env_for, CredentialOptions};

/// Where to connect: `[user@]host[:port]`, as typed in the path bar or saved.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Target {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    pub identity: Option<PathBuf>,
}

impl Target {
    /// Parse `[user@]host[:port]` (also `[v6::addr]:port`). `None` when there is no host.
    pub fn parse(s: &str) -> Option<Target> {
        let s = s.trim();
        let (user, rest) = match s.rsplit_once('@') {
            Some((u, r)) if !u.is_empty() => (Some(u.to_string()), r),
            Some((_, r)) => (None, r),
            None => (None, s),
        };
        let (host, port) = if let Some(r) = rest.strip_prefix('[') {
            let (h, tail) = r.split_once(']')?;
            (
                h.to_string(),
                tail.strip_prefix(':').and_then(|p| p.parse().ok()),
            )
        } else if rest.matches(':').count() == 1 {
            let (h, p) = rest.split_once(':')?;
            (h.to_string(), Some(p.parse().ok()?))
        } else {
            (rest.to_string(), None)
        };
        if host.is_empty() || host.starts_with('-') || host.contains(char::is_whitespace) {
            return None;
        }
        Some(Target {
            user,
            host,
            port,
            identity: None,
        })
    }

    /// `user@host:port`, leaving out what is not set.
    pub fn display(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let mut s = String::new();
        if let Some(u) = &self.user {
            s = format!("{u}@");
        }
        s.push_str(&host);
        if let Some(p) = self.port {
            s.push_str(&format!(":{p}"));
        }
        s
    }
}

/// `sftp://[user@]host[:port][/path]` (also `ssh://`) as typed in a path bar. The path is
/// absolute on the server; `/~/x` means relative to the home folder (`x`), no path means home.
pub fn parse_url(text: &str) -> Option<(Target, Option<PathBuf>)> {
    let t = text.trim();
    let rest = t
        .strip_prefix("sftp://")
        .or_else(|| t.strip_prefix("ssh://"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], Some(&rest[i..])),
        None => (rest, None),
    };
    let target = Target::parse(authority)?;
    let path = path
        .filter(|p| *p != "/")
        .map(|p| match p.strip_prefix("/~/") {
            Some(home_rel) => PathBuf::from(home_rel),
            None if p == "/~" => PathBuf::from("."),
            None => PathBuf::from(p),
        });
    Some((target, path))
}

#[derive(Debug, Clone, Default)]
pub struct SessionOptions {
    /// ssh program; default `ssh`.
    pub ssh: Option<String>,
    /// Askpass helper (see `git::credentials`); `None` = never prompt (BatchMode).
    pub askpass: Option<PathBuf>,
    /// Directory for the shared control sockets; `None` = no connection sharing.
    pub control_dir: Option<PathBuf>,
    /// Extra `-o` style arguments (tests use them to point at a private sshd).
    pub extra_args: Vec<OsString>,
    /// Extra environment for the ssh process (tests).
    pub extra_env: Vec<(OsString, OsString)>,
    /// Keyring use for the password prompt: (account, mode), see `keyring`.
    pub keyring: Option<(super::keyring::Account, &'static str)>,
    /// End the shared ssh connection as soon as the last session to this server is dropped,
    /// instead of letting it linger for `ControlPersist` seconds (which would allow a new login
    /// without authenticating).
    pub close_shared_when_last: bool,
}

/// Live sessions per server (`user@host:port`): the shared connection is only ended when the
/// last one of a server goes away.
fn live_sessions() -> &'static Mutex<std::collections::HashMap<String, usize>> {
    static LIVE: std::sync::OnceLock<Mutex<std::collections::HashMap<String, usize>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(Default::default)
}

fn live_key(t: &Target) -> String {
    format!(
        "{}@{}:{}",
        t.user.as_deref().unwrap_or(""),
        t.host,
        t.port.unwrap_or(0)
    )
}

/// The `ssh` arguments (without the program name) for `target`.
pub fn ssh_args(target: &Target, opts: &SessionOptions) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec!["-s".into()];
    let mut o = |s: String| {
        a.push("-o".into());
        a.push(s.into());
    };
    o("ServerAliveInterval=15".into());
    o("ServerAliveCountMax=3".into());
    o("ConnectTimeout=20".into());
    if opts.askpass.is_some() {
        o("BatchMode=no".into());
        o("NumberOfPasswordPrompts=1".into());
    } else {
        o("BatchMode=yes".into());
    }
    if let Some(dir) = &opts.control_dir {
        o("ControlMaster=auto".into());
        o(format!("ControlPath={}/%C", dir.display()));
        o("ControlPersist=60".into());
    }
    if let Some(p) = target.port {
        a.push("-p".into());
        a.push(p.to_string().into());
    }
    if let Some(u) = &target.user {
        a.push("-l".into());
        a.push(u.into());
    }
    if let Some(i) = &target.identity {
        a.push("-i".into());
        a.push(i.into());
    }
    a.extend(opts.extra_args.iter().cloned());
    a.push("--".into());
    a.push((&target.host).into());
    a.push("sftp".into());
    a
}

/// Ask the shared (ControlMaster) connection to `target` to exit, so the next login has to
/// authenticate again. A lingering master (`ControlPersist`) would let a new session in without
/// any password for up to a minute. Does nothing without a control directory; sessions that
/// still use the master are cut ("connection lost" in their tab).
pub fn close_shared(target: &Target, opts: &SessionOptions) {
    let Some(dir) = &opts.control_dir else { return };
    let ssh = opts.ssh.clone().unwrap_or_else(|| "ssh".into());
    let mut cmd = Command::new(ssh);
    cmd.arg("-o")
        .arg(format!("ControlPath={}/%C", dir.display()))
        .args(["-O", "exit"]);
    if let Some(p) = target.port {
        cmd.arg("-p").arg(p.to_string());
    }
    if let Some(u) = &target.user {
        cmd.arg("-l").arg(u);
    }
    // same extras as the sessions (tests point them at a private sshd and a fake passwd)
    cmd.args(opts.extra_args.iter())
        .envs(opts.extra_env.iter().cloned());
    cmd.arg("--")
        .arg(&target.host)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(mut c) = cmd.spawn() {
        for _ in 0..50 {
            if matches!(c.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// A running connection. Dropping it ends the ssh process.
pub struct Session {
    pub client: Client,
    pub target: Target,
    child: Mutex<Child>,
    stderr: Arc<Mutex<String>>,
    /// Options to end the shared connection with when this is the last session.
    close_with: Option<SessionOptions>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Session({})", self.target.display())
    }
}

impl Session {
    pub fn open(target: &Target, opts: &SessionOptions) -> Result<Session> {
        if let Some(dir) = &opts.control_dir {
            let _ = std::fs::create_dir_all(dir);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        let ssh = opts.ssh.clone().unwrap_or_else(|| "ssh".into());
        let mut cmd = Command::new(&ssh);
        cmd.args(ssh_args(target, opts))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env_for(&CredentialOptions {
            askpass: opts.askpass.clone(),
            ssh_command: None,
        }) {
            cmd.env(k, v);
        }
        if let Some((account, mode)) = &opts.keyring {
            cmd.envs(account.env(mode));
        }
        cmd.envs(opts.extra_env.iter().cloned());
        let mut child = cmd.spawn().map_err(|e| {
            SftpError::Io(std::io::Error::new(
                e.kind(),
                format!("cannot start {ssh}: {e}"),
            ))
        })?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let mut err_pipe = child.stderr.take().expect("piped");
        let stderr = Arc::new(Mutex::new(String::new()));
        let sink = stderr.clone();
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while let Ok(n) = err_pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut s = sink.lock().unwrap();
                if s.len() < 16 * 1024 {
                    s.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
            }
        });
        let client = match Client::connect(Box::new(stdout), Box::new(stdin)) {
            Ok(c) => c,
            Err(e) => {
                // ssh usually exits by itself right after printing why; kill it if it does not
                for _ in 0..20 {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                let why = clean_stderr(&stderr.lock().unwrap());
                return Err(if why.is_empty() {
                    e
                } else {
                    SftpError::Disconnected(why)
                });
            }
        };
        *live_sessions()
            .lock()
            .unwrap()
            .entry(live_key(target))
            .or_default() += 1;
        Ok(Session {
            client,
            target: target.clone(),
            child: Mutex::new(child),
            stderr,
            close_with: opts.close_shared_when_last.then(|| opts.clone()),
        })
    }

    /// Process id of the ssh child.
    pub fn ssh_pid(&self) -> u32 {
        self.child.lock().unwrap().id()
    }

    /// What ssh printed on stderr so far, without blank lines.
    pub fn log(&self) -> String {
        clean_stderr(&self.stderr.lock().unwrap())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let last = {
            let mut live = live_sessions().lock().unwrap();
            let n = live.entry(live_key(&self.target)).or_default();
            *n = n.saturating_sub(1);
            *n == 0
        };
        if last {
            if let Some(opts) = self.close_with.take() {
                let target = self.target.clone();
                // `ssh -O exit` takes a moment: not on the thread that dropped the session
                std::thread::spawn(move || close_shared(&target, &opts));
            }
        }
    }
}

fn clean_stderr(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("Warning: Permanently added"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_parse_and_print() {
        let t = Target::parse("bob@example.org:2222").unwrap();
        assert_eq!(
            (t.user.as_deref(), t.host.as_str(), t.port),
            (Some("bob"), "example.org", Some(2222))
        );
        assert_eq!(t.display(), "bob@example.org:2222");
        assert_eq!(Target::parse("host").unwrap().display(), "host");
        let v6 = Target::parse("me@[::1]:22").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("::1", Some(22)));
        assert_eq!(v6.display(), "me@[::1]:22");
        assert_eq!(Target::parse("::1").unwrap().host, "::1");
        assert!(Target::parse("").is_none());
        assert!(Target::parse("user@").is_none());
        assert!(Target::parse("-oProxyCommand=x").is_none());
        assert!(Target::parse("host:notaport").is_none());
    }

    #[test]
    fn urls_split_into_target_and_path() {
        let (t, p) = parse_url("sftp://bob@host:2200/var/log").unwrap();
        assert_eq!(t.display(), "bob@host:2200");
        assert_eq!(p, Some(PathBuf::from("/var/log")));
        assert_eq!(parse_url("sftp://host").unwrap().1, None);
        assert_eq!(parse_url("ssh://host/").unwrap().1, None);
        assert_eq!(
            parse_url("sftp://h/~/docs").unwrap().1,
            Some(PathBuf::from("docs"))
        );
        assert_eq!(parse_url("sftp://h/~").unwrap().1, Some(PathBuf::from(".")));
        assert!(parse_url("https://host/x").is_none());
        assert!(parse_url("sftp:///x").is_none());
    }

    #[test]
    fn arguments_are_built_for_the_subsystem() {
        let mut t = Target::parse("bob@h:2200").unwrap();
        t.identity = Some("/k".into());
        let a: Vec<String> = ssh_args(
            &t,
            &SessionOptions {
                askpass: Some("/ap".into()),
                control_dir: Some("/run/tg".into()),
                ..Default::default()
            },
        )
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
        let j = a.join(" ");
        assert!(j.starts_with("-s "), "{j}");
        assert!(j.contains("ControlPath=/run/tg/%C"), "{j}");
        assert!(j.contains("BatchMode=no") && !j.contains("BatchMode=yes"));
        assert!(j.contains("-p 2200 -l bob -i /k"), "{j}");
        assert!(j.ends_with("-- h sftp"), "{j}");
        let b = ssh_args(&t, &SessionOptions::default()).join(&OsString::from(" "));
        assert!(b.to_string_lossy().contains("BatchMode=yes"));
        assert!(!b.to_string_lossy().contains("Control"));
    }

    #[test]
    fn a_failing_ssh_reports_its_message() {
        let r = Session::open(
            &Target::parse("nobody@127.0.0.1:1").unwrap(),
            &SessionOptions::default(),
        );
        // either ssh is missing (Io) or refuses the connection (Disconnected with its text)
        assert!(r.is_err());
    }
}
