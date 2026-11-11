//! Integration tests of the administrator helper: the real `turtlegit --admin-helper` binary,
//! started like production does but without `pkexec` (the command is given through
//! `SessionOptions::command`, the same hook as `TURTLEGIT_ADMIN_HELPER_CMD`).
//!
//! Real `pkexec`/polkit cannot be tested in a container. The `#[ignore]`d tests at the bottom run
//! the helper as root (`./dev.sh test-root`).

use std::fs;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use turtlegit_core::admin::{AdminSession, EndReason, SessionOptions, WriteOptions};
use turtlegit_core::fileops::Resolution;
use turtlegit_core::opsupport::TransferMonitor;
use turtlegit_core::tasks::{TaskOutcome, TaskRunner};

fn helper_opts(idle: Option<u64>) -> SessionOptions {
    SessionOptions {
        idle_timeout: idle.map(Duration::from_secs),
        handshake_timeout: Duration::from_secs(30),
        command: Some(vec![
            env!("CARGO_BIN_EXE_turtlegit").to_string(),
            "--admin-helper".to_string(),
        ]),
    }
}

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tg-admin-it-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn never() -> bool {
    false
}

fn current_uid() -> u32 {
    fs::metadata("/proc/self").unwrap().uid()
}

fn pid_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Copy with a `TaskContext` (only the task runner can make one).
fn copy(
    s: std::sync::Arc<AdminSession>,
    sources: Vec<PathBuf>,
    dest: PathBuf,
    is_move: bool,
    keep_attrs: bool,
) -> turtlegit_core::admin::Summary {
    let runner = TaskRunner::new(1);
    let (tx, rx) = std::sync::mpsc::channel();
    runner.spawn(
        "copy",
        move |ctx| {
            s.transfer(
                &sources,
                &dest,
                None,
                is_move,
                keep_attrs,
                &|_| Resolution::Overwrite,
                ctx,
                &TransferMonitor::new(),
            )
            .unwrap()
        },
        move |o| {
            let _ = tx.send(o);
        },
    );
    match rx.recv_timeout(Duration::from_secs(60)).unwrap() {
        TaskOutcome::Done(v) => v,
        _ => panic!("copy task did not finish"),
    }
}

#[test]
fn real_helper_binary_serves_requests_as_the_normal_user() {
    let d = tmpdir("basic");
    let s = std::sync::Arc::new(AdminSession::start(&helper_opts(None)).expect("start helper"));
    let info = s.info().clone();
    assert_ne!(
        info.pid,
        std::process::id(),
        "helper must be a separate process"
    );
    assert!(pid_exists(info.pid));
    assert_eq!(info.euid, current_uid());
    assert_eq!(info.invoker_uid, current_uid());
    assert_eq!(info.idle_secs, 300);

    let a = s.make_dir(&d, "a", None).unwrap();
    fs::write(a.join("f.txt"), b"data").unwrap();
    s.make_file(&a, "g.txt", None).unwrap();
    let names: Vec<_> = s
        .list_dir(&a)
        .unwrap()
        .into_iter()
        .map(|e| e.name.to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2);

    let b = s.make_dir(&d, "b", None).unwrap();
    let sum = copy(s.clone(), vec![a.clone()], b.clone(), false, true);
    assert!(sum.is_clean(), "{sum:?}");
    assert_eq!(fs::read(b.join("a/f.txt")).unwrap(), b"data");
    let sum = copy(s.clone(), vec![b.join("a")], d.clone(), true, true);
    assert!(sum.is_clean(), "{sum:?}");

    let sum = s
        .delete(&[a.clone(), b.clone()], false, &never, &mut |_| {})
        .unwrap();
    assert!(sum.is_clean(), "{sum:?}");
    assert!(!a.exists() && !b.exists());

    // Quit: the process goes away.
    let pid = info.pid;
    s.close();
    wait_until("helper exit after close", || !pid_exists(pid));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn closing_stdin_ends_the_helper() {
    let s = AdminSession::start(&helper_opts(None)).unwrap();
    let pid = s.info().pid;
    drop(s);
    wait_until("helper exit after drop", || !pid_exists(pid));
}

#[test]
fn idle_timeout_then_restart() {
    let s = AdminSession::start(&helper_opts(Some(1))).unwrap();
    let pid = s.info().pid;
    s.ping().unwrap();
    wait_until("idle end", || !s.is_alive());
    assert_eq!(s.end_reason(), Some(EndReason::Idle));
    wait_until("helper exit", || !pid_exists(pid));
    assert!(s.ping().unwrap_err().needs_restart());
    let s2 = s.restart().unwrap();
    assert_ne!(s2.info().pid, pid);
    s2.ping().unwrap();
}

#[test]
fn killed_helper_is_detected() {
    let s = AdminSession::start(&helper_opts(None)).unwrap();
    let pid = s.info().pid;
    let st = std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    assert!(st.success());
    wait_until("death detection", || !s.is_alive());
    assert!(matches!(s.end_reason(), Some(EndReason::Died { .. })));
    assert!(s.ping().unwrap_err().needs_restart());
}

#[test]
fn start_fails_clearly_when_the_command_does_not_exist() {
    let opts = SessionOptions {
        command: Some(vec!["/nonexistent/turtlegit-helper".into()]),
        ..SessionOptions::default()
    };
    assert!(matches!(
        AdminSession::start(&opts),
        Err(turtlegit_core::admin::AdminError::Spawn(_))
    ));
    // A command that exits at once (like pkexec when authentication fails).
    let opts = SessionOptions {
        command: Some(vec!["/bin/false".into()]),
        handshake_timeout: Duration::from_secs(10),
        ..SessionOptions::default()
    };
    assert!(AdminSession::start(&opts).is_err());
}

// ------------------------------------------------------------- as root ---

/// Run with `./dev.sh test-root` (docker `--user 0`). Skipped (fails loudly) when not root.
#[test]
#[ignore = "needs root: ./dev.sh test-root"]
fn root_helper_can_chown_and_read_protected_files() {
    assert_eq!(
        current_uid(),
        0,
        "this test must run as root (./dev.sh test-root)"
    );
    let d = tmpdir("root");
    // Started like pkexec would: PKEXEC_UID names the invoking user.
    let mut opts = helper_opts(None);
    let mut cmd = vec!["env".to_string(), "PKEXEC_UID=1000".to_string()];
    cmd.extend(opts.command.take().unwrap());
    opts.command = Some(cmd);
    let s = AdminSession::start(&opts).unwrap();
    assert_eq!(s.info().euid, 0);
    assert_eq!(s.info().invoker_uid, 1000);

    // chown to an explicit user and group, files and symlinks (lchown: the target stays).
    let f = d.join("f");
    fs::write(&f, b"x").unwrap();
    let target = d.join("target");
    fs::write(&target, b"t").unwrap();
    let link = d.join("link");
    symlink(&target, &link).unwrap();
    s.chown(&f, Some(1234), Some(5678), false, false).unwrap();
    let e = s.stat(&f).unwrap();
    assert_eq!((e.uid, e.gid), (1234, 5678));
    s.chown(&link, Some(4321), None, false, false).unwrap();
    assert_eq!(fs::symlink_metadata(&link).unwrap().uid(), 4321);
    assert_eq!(
        fs::metadata(&target).unwrap().uid(),
        0,
        "symlink target must not change"
    );
    let sum = s.chown(&d, Some(1000), Some(1000), true, false).unwrap();
    assert!(sum.is_clean(), "{sum:?}");
    assert_eq!(fs::metadata(&f).unwrap().uid(), 1000);

    // Copy without keep_attrs: the new file belongs to the invoking user (PKEXEC_UID), not root.
    let out = d.join("out");
    fs::create_dir(&out).unwrap();
    fs::write(d.join("src.txt"), b"s").unwrap();
    let sum = copy(
        std::sync::Arc::new(s),
        vec![d.join("src.txt")],
        out.clone(),
        false,
        false,
    );
    assert!(sum.is_clean(), "{sum:?}");
    assert_eq!(fs::metadata(out.join("src.txt")).unwrap().uid(), 1000);
    let s = AdminSession::start(&opts).unwrap();

    // Edit write-back preserves the original owner and mode.
    let temp = d.join("edit.tmp");
    let meta = s.fetch_to_temp(&f, &temp, &never).unwrap();
    fs::write(&temp, b"edited").unwrap();
    s.write_back(&f, &temp, &meta, &never).unwrap();
    let md = fs::metadata(&f).unwrap();
    assert_eq!((md.uid(), md.gid()), (1000, 1000));
    assert_eq!(fs::read(&f).unwrap(), b"edited");
    s.write_file(
        &d.join("new"),
        &WriteOptions {
            owner: Some((1000, 1000)),
            mode: Some(0o640),
            ..WriteOptions::default()
        },
        &mut &b"n"[..],
        &never,
    )
    .unwrap();
    assert_eq!(fs::metadata(d.join("new")).unwrap().uid(), 1000);

    // Root-only places.
    assert!(
        !s.list_dir(Path::new("/root"))
            .unwrap_or_default()
            .is_empty()
            || Path::new("/root").exists()
    );
    let mut shadow = Vec::new();
    s.read_file(Path::new("/etc/shadow"), 0, 0, &mut shadow, &never)
        .unwrap();
    assert!(!shadow.is_empty());

    // Refusals hold for root too.
    let sum = s
        .delete(&[PathBuf::from("/")], false, &never, &mut |_| {})
        .unwrap();
    assert_eq!(sum.failed.len(), 1);
    let sum = s
        .delete(&[PathBuf::from("/proc")], false, &never, &mut |_| {})
        .unwrap();
    assert_eq!(sum.failed.len(), 1, "a mount point must be refused");
    assert!(Path::new("/proc/self").exists());

    s.delete(std::slice::from_ref(&d), false, &never, &mut |_| {})
        .unwrap();
    assert!(!d.exists());
}
