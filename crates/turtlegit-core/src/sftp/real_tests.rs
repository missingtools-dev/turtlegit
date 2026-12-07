//! End-to-end tests against a private, unprivileged `sshd` and the real `ssh` client.
//! They skip (pass) when OpenSSH or nss_wrapper is not installed.

use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use super::*;

const SSHD: &str = "/usr/sbin/sshd";
const SFTP_SERVER: &str = "/usr/lib/openssh/sftp-server";
const NSS: &str = "/usr/lib/x86_64-linux-gnu/libnss_wrapper.so";

struct Server {
    dir: PathBuf,
    home: PathBuf,
    port: u16,
    child: Child,
    opts: SessionOptions,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn keygen(path: &Path) -> bool {
    let dir = path.parent().unwrap();
    Command::new("ssh-keygen")
        .env("LD_PRELOAD", NSS)
        .env("NSS_WRAPPER_PASSWD", dir.join("passwd"))
        .env("NSS_WRAPPER_GROUP", dir.join("group"))
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn start() -> Option<Server> {
    for p in [SSHD, SFTP_SERVER, NSS] {
        if !Path::new(p).exists() {
            eprintln!("skipping: {p} not installed");
            return None;
        }
    }
    let dir = std::env::temp_dir().join(format!("tg-sshd-{}-{}", std::process::id(), nanos()));
    let home = dir.join("home");
    std::fs::create_dir_all(&home).ok()?;
    let (uid, gid) = {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(&dir).ok()?;
        (m.uid(), m.gid())
    };
    std::fs::write(
        dir.join("passwd"),
        format!("tguser:x:{uid}:{gid}:test:{}:/bin/sh\n", home.display()),
    )
    .ok()?;
    std::fs::write(dir.join("group"), format!("tggroup:x:{gid}:\n")).ok()?;
    if !keygen(&dir.join("host")) || !keygen(&dir.join("client")) {
        eprintln!("skipping: ssh-keygen missing");
        return None;
    }
    std::fs::copy(dir.join("client.pub"), dir.join("authorized_keys")).ok()?;
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        l.local_addr().ok()?.port()
    };
    std::fs::write(
        dir.join("sshd_config"),
        format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {d}/host\nPidFile {d}/pid\n\
             AuthorizedKeysFile {d}/authorized_keys\nStrictModes no\nUsePAM no\n\
             PasswordAuthentication no\nLogLevel ERROR\nSubsystem sftp /usr/bin/env LD_PRELOAD={NSS} NSS_WRAPPER_PASSWD={d}/passwd \
             NSS_WRAPPER_GROUP={d}/group {SFTP_SERVER}\n",
            d = dir.display()
        ),
    )
    .ok()?;
    let env = |k: &str, v: OsString| (OsString::from(k), v);
    let nss_env = vec![
        env("LD_PRELOAD", NSS.into()),
        env("NSS_WRAPPER_PASSWD", dir.join("passwd").into()),
        env("NSS_WRAPPER_GROUP", dir.join("group").into()),
    ];
    let child = Command::new(SSHD)
        .args(["-D", "-E"])
        .arg(dir.join("sshd.log"))
        .arg("-f")
        .arg(dir.join("sshd_config"))
        .envs(nss_env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut server = Server {
        dir: dir.clone(),
        home,
        port,
        child,
        opts: SessionOptions {
            extra_args: [
                "-F",
                "/dev/null",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "PreferredAuthentications=publickey",
            ]
            .iter()
            .map(OsString::from)
            .chain([
                OsString::from("-o"),
                format!("UserKnownHostsFile={}/known_hosts", dir.display()).into(),
                OsString::from("-i"),
                dir.join("client").into(),
            ])
            .collect(),
            extra_env: nss_env,
            ..Default::default()
        },
    };
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Some(server);
        }
        if let Ok(Some(_)) = server.child.try_wait() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    eprintln!("skipping: sshd did not start");
    None
}

fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn target(s: &Server) -> Target {
    Target {
        user: Some("tguser".into()),
        host: "127.0.0.1".into(),
        port: Some(s.port),
        identity: None,
    }
}

fn no_cancel() -> bool {
    false
}

#[test]
fn real_ssh_lists_transfers_and_changes_permissions() {
    let Some(s) = start() else { return };
    std::fs::write(s.home.join("hello.txt"), b"hello").unwrap();
    let session = Session::open(&target(&s), &s.opts).unwrap_or_else(|e| {
        panic!(
            "login: {e}\n{}",
            std::fs::read_to_string(s.dir.join("sshd.log")).unwrap_or_default()
        )
    });
    let c = &session.client;
    let home = c.realpath(Path::new(".")).unwrap();
    assert_eq!(home, s.home.canonicalize().unwrap());
    let names: Vec<_> = c
        .read_dir(&home)
        .unwrap()
        .into_iter()
        .map(|e| e.name.to_string_lossy().into_owned())
        .collect();
    assert!(names.contains(&"hello.txt".to_string()), "{names:?}");

    let data: Vec<u8> = (0..1_500_000u32).map(|i| (i % 253) as u8).collect();
    let up = home.join("up.bin");
    c.upload(
        &up,
        0o640,
        &mut Cursor::new(data.clone()),
        &mut Transfer {
            cancel: &no_cancel,
            progress: &mut |_| {},
        },
    )
    .unwrap();
    assert_eq!(std::fs::read(s.home.join("up.bin")).unwrap(), data);
    let mut back = Vec::new();
    c.download(
        &up,
        0,
        0,
        &mut back,
        &mut Transfer {
            cancel: &no_cancel,
            progress: &mut |_| {},
        },
    )
    .unwrap();
    assert_eq!(back, data);

    c.chmod(&up, 0o600).unwrap();
    assert_eq!(c.stat(&up).unwrap().mode_bits(), 0o600);
    c.mkdir(&home.join("d"), 0o755).unwrap();
    c.rename(&up, &home.join("d/moved.bin"), false).unwrap();
    assert!(s.home.join("d/moved.bin").exists());
    c.symlink(Path::new("d/moved.bin"), &home.join("ln"))
        .unwrap();
    assert!(c.lstat(&home.join("ln")).unwrap().is_symlink());
    assert!(c.stat(&home.join("nope")).unwrap_err().is_not_found());
    // listing shows owner and group names from the long name
    let e = c
        .read_dir(&home)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "hello.txt")
        .unwrap();
    assert_eq!(
        owner_group_of_longname(&e.long),
        Some(("tguser".into(), "tggroup".into()))
    );
    c.remove(&home.join("d/moved.bin")).unwrap();
    c.rmdir(&home.join("d")).unwrap();
}

#[test]
fn real_ssh_login_with_unknown_key_is_refused_with_a_reason() {
    let Some(s) = start() else { return };
    let other = s.dir.join("other");
    assert!(keygen(&other));
    let mut opts = s.opts.clone();
    let n = opts.extra_args.len();
    opts.extra_args[n - 1] = other.into();
    let err = match Session::open(&target(&s), &opts) {
        Ok(_) => panic!("must not log in"),
        Err(e) => e,
    };
    assert!(
        err.to_string().to_lowercase().contains("permission denied"),
        "{err}"
    );
}

#[test]
fn real_ssh_connection_loss_is_detected() {
    let Some(mut s) = start() else { return };
    let session = Session::open(&target(&s), &s.opts).unwrap();
    assert!(session.client.stat(Path::new("/")).is_ok());
    // killing sshd does not end established sessions; kill the ssh process instead
    // by dropping the server then asking again after the session's ssh notices nothing:
    // the ssh child is ours, so end it directly.
    let _ = s.child.kill();
    let pid = session.ssh_pid();
    let _ = Command::new("kill").arg(pid.to_string()).status();
    for _ in 0..50 {
        if !session.client.is_alive() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(!session.client.is_alive());
    assert!(session
        .client
        .stat(Path::new("/"))
        .unwrap_err()
        .is_disconnected());
}

#[test]
fn the_shared_connection_ends_with_the_last_session_when_asked() {
    let Some(s) = start() else { return };
    let ctl = std::env::temp_dir().join(format!("tgc-{}", std::process::id()));
    let mut opts = s.opts.clone();
    opts.control_dir = Some(ctl.clone());
    opts.close_shared_when_last = true;
    let sockets = || std::fs::read_dir(&ctl).map(|d| d.count()).unwrap_or(0);
    let wait_for = |want_open: bool| {
        for _ in 0..100 {
            if (sockets() > 0) == want_open {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    };
    let a = Session::open(&target(&s), &opts).expect("first session");
    let b = Session::open(&target(&s), &opts).expect("second session");
    assert!(wait_for(true), "a shared connection should exist");
    drop(a);
    std::thread::sleep(std::time::Duration::from_millis(600));
    assert!(sockets() > 0, "one session is still using it");
    assert!(b.client.realpath(std::path::Path::new(".")).is_ok());
    drop(b);
    assert!(
        wait_for(false),
        "the last session ends the shared connection"
    );
    let _ = std::fs::remove_dir_all(&ctl);
}
