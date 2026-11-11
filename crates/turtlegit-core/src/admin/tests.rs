//! Protocol + server + client tests over in-memory (socket pair) pipes, no processes.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::fileops::Resolution;
use crate::opsupport::TransferMonitor;
use crate::tasks::{TaskOutcome, TaskRunner};

use super::proto::{self, kind, ByeReason, Hello, HelperInfo, PROTOCOL_VERSION};
use super::server::{run_with, Identity, ServerConfig};
use super::wire::{read_frame, write_frame, Frame};
use super::*;

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tg-admin-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn me() -> (u32, u32) {
    (
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw(),
    )
}

fn config() -> ServerConfig {
    let (uid, gid) = me();
    ServerConfig {
        identity: Identity {
            uid,
            gid,
            name: "tester".into(),
            home: "/tmp".into(),
        },
        default_idle: Duration::from_secs(60),
    }
}

struct Rig {
    session: AdminSession,
    server: JoinHandle<ByeReason>,
    /// Kept to be able to cut the connection from the "helper" side.
    cut: UnixStream,
}

fn rig_with(opts: SessionOptions) -> Rig {
    let (a, b) = UnixStream::pair().unwrap();
    let cut = b.try_clone().unwrap();
    let br = b.try_clone().unwrap();
    let server = thread::spawn(move || run_with(br, b, &config()).unwrap());
    let session = AdminSession::from_streams(a.try_clone().unwrap(), a, &opts).unwrap();
    Rig {
        session,
        server,
        cut,
    }
}

fn rig() -> Rig {
    rig_with(SessionOptions::default())
}

fn never() -> bool {
    false
}

/// Raw protocol access to a server, for malformed-input tests.
struct Raw {
    s: UnixStream,
    server: JoinHandle<ByeReason>,
}

impl Raw {
    fn new() -> Self {
        let (a, b) = UnixStream::pair().unwrap();
        let br = b.try_clone().unwrap();
        let server = thread::spawn(move || run_with(br, b, &config()).unwrap());
        a.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        Self { s: a, server }
    }
    fn hello(&mut self, version: u32, idle: u32) {
        let h = Hello {
            version,
            idle_secs: idle,
        };
        write_frame(&mut self.s, kind::HELLO, 0, &h.encode()).unwrap();
    }
    fn send(&mut self, k: u8, id: u64, body: &[u8]) {
        write_frame(&mut self.s, k, id, body).unwrap();
    }
    fn recv(&mut self) -> Option<Frame> {
        read_frame(&mut self.s).ok().flatten()
    }
}

#[test]
fn handshake_reports_helper_facts() {
    let r = rig_with(SessionOptions {
        idle_timeout: Some(Duration::from_secs(42)),
        ..SessionOptions::default()
    });
    let i = r.session.info();
    assert_eq!(i.version, PROTOCOL_VERSION);
    assert_eq!(i.pid, std::process::id());
    assert_eq!(i.euid, me().0);
    assert_eq!(i.invoker_name, "tester");
    assert_eq!(i.invoker_home, Path::new("/tmp"));
    assert_eq!(i.idle_secs, 42);
    assert!(r.session.is_alive());
    r.session.ping().unwrap();
    r.session.close();
    assert_eq!(r.server.join().unwrap(), ByeReason::Quit);
}

#[test]
fn default_idle_timeout_is_used_when_none_requested() {
    let r = rig();
    assert_eq!(r.session.info().idle_secs, 60);
}

#[test]
fn version_mismatch_is_reported_by_the_helper() {
    let mut raw = Raw::new();
    raw.hello(PROTOCOL_VERSION + 1, 0);
    let ack = raw.recv().unwrap();
    assert_eq!(ack.kind, kind::HELLO_ACK);
    assert_eq!(
        HelperInfo::decode(&ack.body).unwrap().version,
        PROTOCOL_VERSION
    );
    let bye = raw.recv().unwrap();
    assert_eq!(bye.kind, kind::BYE);
    assert_eq!(ByeReason::from_u8(bye.body[0]), ByeReason::VersionMismatch);
    assert_eq!(raw.server.join().unwrap(), ByeReason::VersionMismatch);
}

#[test]
fn file_operations_round_trip() {
    let d = tmpdir("ops");
    let r = rig();
    let s = &r.session;

    let sub = s.make_dir(&d, "sub", None).unwrap();
    assert_eq!(sub, d.join("sub"));
    let f = s.make_file(&sub, "a.txt", None).unwrap();
    assert!(f.is_file());
    assert!(s.make_file(&sub, "a.txt", None).is_err());
    let renamed = s.rename(&f, "b.txt", false).unwrap();
    assert_eq!(renamed, sub.join("b.txt"));

    let listing = s.list_dir(&sub).unwrap();
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].name, "b.txt");
    assert_eq!(listing[0].uid, me().0);
    let fs_entries = s.list_fs_entries(&d).unwrap();
    assert_eq!(fs_entries[0].path, sub);
    assert!(fs_entries[0].is_dir_like());

    let st = s.stat(&renamed).unwrap();
    assert_eq!(st.size, 0);

    let sum = s.chmod(&renamed, 0o600, false, false).unwrap();
    assert_eq!(sum.done, 1);
    assert_eq!(
        fs::metadata(&renamed).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let (uid, gid) = me();
    let sum = s
        .chown(&renamed, Some(uid), Some(gid), false, false)
        .unwrap();
    assert!(sum.is_clean());

    // folder size through the helper agrees with the local walk
    let local = crate::props::dir_size(&d, &|| false, &mut |_| {});
    assert_eq!(s.dir_size(&d, &|| false).unwrap(), local);
    assert!(s.dir_size(&d.join("nope"), &|| false).is_err());

    let (free, total) = s.disk_space(&d).unwrap();
    assert!(total > 0 && free <= total);
    let (users, groups) = s.accounts().unwrap();
    assert!(users.iter().any(|u| u.name == "root"));
    assert!(!groups.is_empty());

    let mut ticks = 0;
    let sum = s
        .delete(std::slice::from_ref(&sub), false, &never, &mut |_| {
            ticks += 1
        })
        .unwrap();
    assert!(sum.is_clean() && sum.done == 1);
    assert!(!sub.exists());
    assert!(ticks >= 1);

    // Errors come back as typed remote errors.
    match s.stat(&d.join("missing")) {
        Err(AdminError::Remote(e)) => assert_eq!(e.code, ErrorCode::NotFound),
        other => panic!("{other:?}"),
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn paths_are_validated_by_the_helper() {
    let r = rig();
    let s = &r.session;
    for bad in [
        "relative/path",
        "/a/../etc",
        "/a//b",
        "/a/./b",
        "/trailing/",
        "",
    ] {
        match s.stat(Path::new(bad)) {
            Err(AdminError::Remote(e)) => {
                assert_eq!(e.code, ErrorCode::InvalidPath, "{bad:?}")
            }
            other => panic!("{bad:?}: {other:?}"),
        }
    }
    use std::os::unix::ffi::OsStrExt;
    let nul = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/a\0b"));
    assert!(matches!(
        s.stat(nul),
        Err(AdminError::Remote(e)) if e.code == ErrorCode::InvalidPath
    ));
    assert!(matches!(
        s.list_dir(Path::new("/proc/self")),
        Err(AdminError::Remote(e)) if e.code == ErrorCode::Refused
    ));
    // Own binary, directly.
    let exe = fs::read_link("/proc/self/exe").unwrap();
    assert!(matches!(
        s.delete(std::slice::from_ref(&exe), false, &never, &mut |_| {})
            .map(|s| s.failed.len()),
        Ok(1)
    ));
    assert!(exe.exists());
    // Deleting / is a per-item failure and does nothing.
    let sum = s
        .delete(&[PathBuf::from("/")], false, &never, &mut |_| {})
        .unwrap();
    assert_eq!(sum.failed.len(), 1);
    // Bad names for new items.
    assert!(matches!(
        s.make_dir(Path::new("/tmp"), "a/b", None),
        Err(AdminError::Remote(e)) if e.code == ErrorCode::InvalidPath
    ));
    assert!(matches!(
        s.rename(Path::new("/tmp/x"), "..", false),
        Err(AdminError::Remote(e)) if e.code == ErrorCode::InvalidPath
    ));
}

#[test]
fn read_and_edit_a_file_keeps_owner_and_mode() {
    let d = tmpdir("edit");
    let f = d.join("conf");
    fs::write(&f, b"line1\nline2\n").unwrap();
    fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
    let r = rig();
    let s = &r.session;

    let mut buf = Vec::new();
    let (meta, sent) = s.read_file(&f, 0, 0, &mut buf, &never).unwrap();
    assert_eq!(buf, b"line1\nline2\n");
    assert_eq!(sent, 12);
    assert_eq!(meta.mode, 0o640);

    let temp = d.join("edit.tmp");
    let meta = s.fetch_to_temp(&f, &temp, &never).unwrap();
    assert_eq!(
        fs::metadata(&temp).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::write(&temp, b"edited\n").unwrap();
    let w = s.write_back(&f, &temp, &meta, &never).unwrap();
    assert_eq!(fs::read(&f).unwrap(), b"edited\n");
    assert_eq!(w.mode, 0o640);
    assert_eq!((w.uid, w.gid), (meta.uid, meta.gid));

    // Somebody else changed the file after we fetched it: refused, file untouched.
    let m2 = s.fetch_to_temp(&f, &temp, &never).unwrap();
    thread::sleep(Duration::from_millis(20));
    fs::write(&f, b"changed elsewhere").unwrap();
    fs::write(&temp, b"mine").unwrap();
    match s.write_back(&f, &temp, &m2, &never) {
        Err(AdminError::Remote(e)) => assert_eq!(e.code, ErrorCode::Changed),
        other => panic!("{other:?}"),
    }
    assert_eq!(fs::read(&f).unwrap(), b"changed elsewhere");

    // A multi-chunk upload.
    let big: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
    let n = d.join("big.bin");
    s.write_file(
        &n,
        &WriteOptions::default(),
        &mut std::io::Cursor::new(big.clone()),
        &never,
    )
    .unwrap();
    assert_eq!(fs::read(&n).unwrap(), big);
    let mut back = Vec::new();
    s.read_file(&n, 0, 0, &mut back, &never).unwrap();
    assert_eq!(back, big);

    // Non-regular files are refused.
    let mut sink = Vec::new();
    assert!(matches!(
        s.read_file(&d, 0, 0, &mut sink, &never),
        Err(AdminError::Remote(e)) if e.code == ErrorCode::Refused
    ));
    let _ = fs::remove_dir_all(&d);
}

/// Run `f` with a real `TaskContext` (the runner builds those).
fn with_ctx<T: Send + 'static>(
    f: impl FnOnce(&crate::tasks::TaskContext) -> T + Send + 'static,
) -> T {
    let runner = TaskRunner::new(1);
    let (tx, rx) = std::sync::mpsc::channel();
    runner.spawn("admin-test", f, move |o| {
        let _ = tx.send(o);
    });
    match rx.recv_timeout(Duration::from_secs(30)).unwrap() {
        TaskOutcome::Done(v) => v,
        _ => panic!("task did not finish normally"),
    }
}

#[test]
fn copy_with_conflict_relay_progress_and_rename() {
    let d = tmpdir("copy");
    fs::create_dir_all(d.join("src/dir")).unwrap();
    fs::write(d.join("src/a.txt"), vec![1u8; 300_000]).unwrap();
    fs::write(d.join("src/dir/b.txt"), b"bbb").unwrap();
    fs::create_dir_all(d.join("dst")).unwrap();
    fs::write(d.join("dst/a.txt"), b"old").unwrap();
    let r = Arc::new(rig());
    let sources = vec![d.join("src/a.txt"), d.join("src/dir")];
    let dst = d.join("dst");
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let monitor = Arc::new(TransferMonitor::new());
    let sum = {
        let r = Arc::clone(&r);
        let asked = Arc::clone(&asked);
        let monitor = Arc::clone(&monitor);
        let dst = dst.clone();
        with_ctx(move |ctx| {
            r.session
                .transfer(
                    &sources,
                    &dst,
                    None,
                    false,
                    true,
                    &|info| {
                        asked.lock().unwrap().push(info.clone());
                        Resolution::Rename("a-renamed.txt".into())
                    },
                    ctx,
                    &monitor,
                )
                .unwrap()
        })
    };
    assert!(sum.is_clean(), "{sum:?}");
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"old");
    assert_eq!(fs::read(dst.join("a-renamed.txt")).unwrap().len(), 300_000);
    assert_eq!(fs::read(dst.join("dir/b.txt")).unwrap(), b"bbb");
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].target.path, dst.join("a.txt"));
    assert_eq!(asked[0].target.size, 3);
    assert_eq!(asked[0].source.size, 300_000);
    // The live numbers reached the monitor.
    assert!(monitor.snapshot().bytes_total >= 300_003);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn move_skip_and_overwrite() {
    let d = tmpdir("move");
    fs::create_dir_all(d.join("dst")).unwrap();
    fs::write(d.join("one"), b"1").unwrap();
    fs::write(d.join("two"), b"2").unwrap();
    fs::write(d.join("dst/one"), b"old1").unwrap();
    fs::write(d.join("dst/two"), b"old2").unwrap();
    let r = Arc::new(rig());
    let dst = d.join("dst");
    let sources = vec![d.join("one"), d.join("two")];
    let sum = {
        let (r, dst) = (Arc::clone(&r), dst.clone());
        with_ctx(move |ctx| {
            let n = std::sync::atomic::AtomicUsize::new(0);
            r.session
                .transfer(
                    &sources,
                    &dst,
                    None,
                    true,
                    true,
                    &|_| {
                        if n.fetch_add(1, Ordering::SeqCst) == 0 {
                            Resolution::Skip
                        } else {
                            Resolution::Overwrite
                        }
                    },
                    ctx,
                    &TransferMonitor::new(),
                )
                .unwrap()
        })
    };
    assert_eq!(sum.skipped, 1);
    assert_eq!(fs::read(dst.join("one")).unwrap(), b"old1");
    assert!(d.join("one").exists());
    assert_eq!(fs::read(dst.join("two")).unwrap(), b"2");
    assert!(!d.join("two").exists());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn cancelling_a_call_that_waits_for_an_answer() {
    let d = tmpdir("cancel");
    fs::create_dir_all(d.join("dst")).unwrap();
    fs::write(d.join("f"), b"new").unwrap();
    fs::write(d.join("dst/f"), b"old").unwrap();
    let r = rig();
    let mut call = r
        .session
        .call(Request::Transfer {
            sources: vec![d.join("f")],
            dest_dir: d.join("dst"),
            new_name: None,
            is_move: false,
            keep_attrs: true,
        })
        .unwrap();
    // The conflict question arrives; we do not answer but cancel.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_question = false;
    while Instant::now() < deadline && !saw_question {
        if let Some(CallEvent::Event(Event::Conflict(c))) =
            call.next_event(Duration::from_millis(50))
        {
            assert_eq!(c.target.path, d.join("dst/f"));
            saw_question = true;
        }
    }
    assert!(saw_question);
    call.cancel();
    let end = loop {
        match call.next_event(Duration::from_secs(10)) {
            Some(CallEvent::Done(r)) => break r,
            Some(_) => {}
            None => panic!("no result after cancel"),
        }
    };
    assert!(matches!(end, Err(AdminError::Cancelled)), "{end:?}");
    assert_eq!(fs::read(d.join("dst/f")).unwrap(), b"old");
    // The session keeps working.
    r.session.ping().unwrap();
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn too_many_concurrent_requests_get_busy() {
    let d = tmpdir("busy");
    fs::create_dir_all(d.join("dst")).unwrap();
    fs::write(d.join("f"), b"new").unwrap();
    fs::write(d.join("dst/f"), b"old").unwrap();
    let r = rig();
    let mk = || Request::Transfer {
        sources: vec![d.join("f")],
        dest_dir: d.join("dst"),
        new_name: None,
        is_move: false,
        keep_attrs: true,
    };
    // Each of these blocks on its conflict question.
    let mut held: Vec<Call> = (0..server::MAX_JOBS)
        .map(|_| r.session.call(mk()).unwrap())
        .collect();
    let mut extra = r.session.call(Request::Ping).unwrap();
    let res = loop {
        match extra.next_event(Duration::from_secs(10)) {
            Some(CallEvent::Done(r)) => break r,
            Some(_) => {}
            None => panic!("no answer"),
        }
    };
    match res {
        Err(AdminError::Remote(e)) => assert_eq!(e.code, ErrorCode::Busy),
        other => panic!("{other:?}"),
    }
    for c in &held {
        c.cancel();
    }
    // Drain until all end, then the helper accepts work again.
    for c in &mut held {
        loop {
            if let Some(CallEvent::Done(_)) = c.next_event(Duration::from_secs(10)) {
                break;
            }
        }
    }
    r.session.ping().unwrap();
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn idle_timeout_ends_the_session_and_is_detected() {
    let r = rig_with(SessionOptions {
        idle_timeout: Some(Duration::from_secs(1)),
        ..SessionOptions::default()
    });
    assert_eq!(r.session.info().idle_secs, 1);
    r.session.ping().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while r.session.is_alive() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!r.session.is_alive());
    assert_eq!(r.session.end_reason(), Some(EndReason::Idle));
    assert_eq!(r.server.join().unwrap(), ByeReason::Idle);
    let e = r.session.ping().unwrap_err();
    assert!(e.needs_restart(), "{e:?}");
}

#[test]
fn activity_keeps_the_helper_alive() {
    let r = rig_with(SessionOptions {
        idle_timeout: Some(Duration::from_secs(2)),
        ..SessionOptions::default()
    });
    for _ in 0..6 {
        thread::sleep(Duration::from_millis(500));
        r.session.ping().unwrap();
    }
    assert!(r.session.is_alive());
}

#[test]
fn helper_death_fails_pending_and_later_calls() {
    let d = tmpdir("death");
    fs::create_dir_all(d.join("dst")).unwrap();
    fs::write(d.join("f"), b"new").unwrap();
    fs::write(d.join("dst/f"), b"old").unwrap();
    let r = rig();
    let mut call = r
        .session
        .call(Request::Transfer {
            sources: vec![d.join("f")],
            dest_dir: d.join("dst"),
            new_name: None,
            is_move: false,
            keep_attrs: true,
        })
        .unwrap();
    thread::sleep(Duration::from_millis(200));
    r.cut.shutdown(std::net::Shutdown::Both).unwrap();
    let end = loop {
        match call.next_event(Duration::from_secs(10)) {
            Some(CallEvent::Done(r)) => break r,
            Some(_) => {}
            None => panic!("pending call was not failed"),
        }
    };
    assert!(matches!(end, Err(AdminError::HelperGone(_))), "{end:?}");
    assert!(!r.session.is_alive());
    assert!(matches!(
        r.session.end_reason(),
        Some(EndReason::Died { .. })
    ));
    assert!(r.session.ping().unwrap_err().needs_restart());
    let _ = r.server.join();
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn closing_the_pipe_ends_the_helper() {
    let r = rig();
    r.session.ping().unwrap();
    let Rig {
        session,
        server,
        cut,
        ..
    } = r;
    // Dropping the session closes the client's end (quit + EOF).
    drop(session);
    assert!(matches!(
        server.join().unwrap(),
        ByeReason::Quit | ByeReason::Closed
    ));
    drop(cut);
}

#[test]
fn bad_hello_and_garbage_do_not_panic_the_server() {
    // Wrong magic.
    let mut raw = Raw::new();
    raw.send(kind::HELLO, 0, b"\x01\x02\x03\x04\x01\0\0\0\0\0\0\0");
    assert_eq!(raw.server.join().unwrap(), ByeReason::ProtocolError);
    // A request before the hello.
    let mut raw = Raw::new();
    raw.send(kind::REQUEST, 1, &Request::Ping.encode());
    assert_eq!(raw.server.join().unwrap(), ByeReason::ProtocolError);
    // Oversized frame length.
    let mut raw = Raw::new();
    raw.s.write_all(&u32::MAX.to_le_bytes()).unwrap();
    assert_eq!(raw.server.join().unwrap(), ByeReason::ProtocolError);
    // Truncated frame, then EOF.
    let mut raw = Raw::new();
    raw.hello(PROTOCOL_VERSION, 0);
    let _ack = raw.recv().unwrap();
    raw.s.write_all(&[20, 0, 0, 0, kind::REQUEST, 1]).unwrap();
    raw.s.shutdown(std::net::Shutdown::Write).unwrap();
    let reason = raw.server.join().unwrap();
    assert_eq!(reason, ByeReason::ProtocolError);
    // An unknown frame kind after the hello.
    let mut raw = Raw::new();
    raw.hello(PROTOCOL_VERSION, 0);
    let _ack = raw.recv().unwrap();
    raw.send(99, 1, b"x");
    assert_eq!(raw.server.join().unwrap(), ByeReason::ProtocolError);
}

#[test]
fn malformed_requests_get_errors_and_the_server_survives() {
    let mut raw = Raw::new();
    raw.hello(PROTOCOL_VERSION, 0);
    let _ack = raw.recv().unwrap();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut expected = 0;
    // Random bodies with an unknown opcode, and every truncation of a valid request.
    for i in 0..300u64 {
        let n = (next() % 40) as usize;
        let mut body: Vec<u8> = (0..n).map(|_| next() as u8).collect();
        if body.is_empty() {
            body.push(200);
        }
        body[0] = 14 + (body[0] % 200);
        raw.send(kind::REQUEST, 1000 + i, &body);
        expected += 1;
    }
    let valid = Request::Transfer {
        sources: vec!["/nonexistent-a".into()],
        dest_dir: "/nonexistent-b".into(),
        new_name: Some("n".into()),
        is_move: true,
        keep_attrs: true,
    }
    .encode();
    for cut in 0..valid.len() {
        raw.send(kind::REQUEST, 5000 + cut as u64, &valid[..cut]);
        expected += 1;
    }
    let mut bad = 0;
    for _ in 0..expected {
        let f = raw.recv().expect("one response per request");
        assert_eq!(f.kind, kind::RESPONSE);
        match proto::decode_response(&f.body).unwrap() {
            Err(e) if e.code == ErrorCode::BadRequest => bad += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(bad, expected);
    // Still alive and serving.
    raw.send(kind::REQUEST, 1, &Request::Ping.encode());
    let f = raw.recv().unwrap();
    assert_eq!((f.kind, f.id), (kind::RESPONSE, 1));
    assert!(proto::decode_response(&f.body).unwrap().is_ok());
    raw.send(kind::QUIT, 0, &[]);
    assert_eq!(raw.server.join().unwrap(), ByeReason::Quit);
}

#[test]
fn duplicate_request_ids_are_rejected() {
    let d = tmpdir("dup");
    fs::create_dir_all(d.join("dst")).unwrap();
    fs::write(d.join("f"), b"new").unwrap();
    fs::write(d.join("dst/f"), b"old").unwrap();
    let mut raw = Raw::new();
    raw.hello(PROTOCOL_VERSION, 0);
    let _ack = raw.recv().unwrap();
    let t = Request::Transfer {
        sources: vec![d.join("f")],
        dest_dir: d.join("dst"),
        new_name: None,
        is_move: false,
        keep_attrs: true,
    }
    .encode();
    raw.send(kind::REQUEST, 7, &t);
    loop {
        let q = raw.recv().unwrap();
        if q.kind == kind::CONFLICT {
            break;
        }
        assert_eq!(q.kind, kind::PROGRESS);
    }
    raw.send(kind::REQUEST, 7, &Request::Ping.encode());
    let f = loop {
        let f = raw.recv().unwrap();
        if f.kind != kind::PROGRESS {
            break f;
        }
    };
    assert_eq!(f.kind, kind::RESPONSE);
    assert!(matches!(
        proto::decode_response(&f.body).unwrap(),
        Err(e) if e.code == ErrorCode::BadRequest
    ));
    raw.send(
        kind::ANSWER,
        7,
        &proto::encode_resolution(&Resolution::Skip),
    );
    // Progress frames may precede the final response.
    let done = loop {
        let f = raw.recv().unwrap();
        if f.kind == kind::RESPONSE {
            break f;
        }
    };
    assert_eq!(done.id, 7);
    assert!(proto::decode_response(&done.body).unwrap().is_ok());
    raw.send(kind::QUIT, 0, &[]);
    let _ = raw.server.join();
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn dropping_a_call_cancels_it() {
    let d = tmpdir("dropcall");
    fs::create_dir_all(d.join("dst")).unwrap();
    fs::write(d.join("f"), b"new").unwrap();
    fs::write(d.join("dst/f"), b"old").unwrap();
    let r = rig();
    for _ in 0..(server::MAX_JOBS + 4) {
        let call = r
            .session
            .call(Request::Transfer {
                sources: vec![d.join("f")],
                dest_dir: d.join("dst"),
                new_name: None,
                is_move: false,
                keep_attrs: true,
            })
            .unwrap();
        drop(call);
        thread::sleep(Duration::from_millis(5));
    }
    // All dropped calls were cancelled, so the helper has capacity again.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match r.session.ping() {
            Ok(()) => break,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Err(e) => panic!("{e:?}"),
        }
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn big_listing_arrives_in_batches() {
    let d = tmpdir("biglist");
    for i in 0..3000 {
        fs::write(
            d.join(format!(
                "file-with-a-fairly-long-name-to-fill-batches-{i:05}"
            )),
            b"",
        )
        .unwrap();
    }
    let r = rig();
    let mut call = r
        .session
        .call(Request::ListDir { path: d.clone() })
        .unwrap();
    let mut batches = 0;
    let mut total = 0;
    let done = loop {
        match call.next_event(Duration::from_secs(10)) {
            Some(CallEvent::Event(Event::Entries(v))) => {
                batches += 1;
                total += v.len();
            }
            Some(CallEvent::Done(r)) => break r.unwrap(),
            Some(_) => {}
            None => panic!("stalled"),
        }
    };
    assert_eq!(total, 3000);
    assert!(batches >= 1);
    assert!(matches!(done, Reply::Listed { count: 3000 }));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn constants_are_stable() {
    assert_eq!(HELPER_FLAG, "--admin-helper");
    assert_eq!(
        POLICY_ACTION_ID,
        "io.github.missingtools_dev.TurtleGit.admin-helper"
    );
}
