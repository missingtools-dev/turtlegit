use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::fake::Fake;
use super::*;

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}

fn no_cancel() -> bool {
    false
}

fn get(c: &Client, path: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    c.download(
        Path::new(path),
        0,
        0,
        &mut out,
        &mut Transfer {
            cancel: &no_cancel,
            progress: &mut |_| {},
        },
    )?;
    Ok(out)
}

fn put(c: &Client, path: &str, data: &[u8], mode: u32) -> Result<u64> {
    c.upload(
        Path::new(path),
        mode,
        &mut Cursor::new(data.to_vec()),
        &mut Transfer {
            cancel: &no_cancel,
            progress: &mut |_| {},
        },
    )
}

#[test]
fn listing_stat_and_owner_names() {
    let f = Fake::new();
    f.add_file("/home/user/a.txt", b"hello", 0o640);
    f.add_dir("/home/user/sub");
    f.add_link("/home/user/ln", "a.txt");
    f.add_link("/home/user/dead", "missing");
    let c = f.connect();
    assert_eq!(c.realpath(Path::new(".")).unwrap(), Path::new("/home/user"));
    let mut names: Vec<_> = c
        .read_dir(Path::new("/home/user"))
        .unwrap()
        .into_iter()
        .map(|e| (e.name.to_string_lossy().into_owned(), e))
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        names.iter().map(|n| n.0.as_str()).collect::<Vec<_>>(),
        ["a.txt", "dead", "ln", "sub"]
    );
    let a = &names[0].1;
    assert_eq!(a.attrs.size, Some(5));
    assert_eq!(a.attrs.mode_bits(), 0o640);
    assert!(a.attrs.is_regular());
    assert_eq!(
        owner_group_of_longname(&a.long),
        Some(("user".into(), "group".into()))
    );
    assert!(names[3].1.attrs.is_dir());
    // a symlink is a symlink for lstat and what it points at for stat
    assert!(c.lstat(Path::new("/home/user/ln")).unwrap().is_symlink());
    assert!(c.stat(Path::new("/home/user/ln")).unwrap().is_regular());
    assert_eq!(
        c.readlink(Path::new("/home/user/ln")).unwrap(),
        Path::new("a.txt")
    );
    assert!(c
        .stat(Path::new("/home/user/dead"))
        .unwrap_err()
        .is_not_found());
}

#[test]
fn a_long_listing_arrives_in_several_packets() {
    let f = Fake::new();
    f.faults.lock().unwrap().entries_per_packet = Some(3);
    for i in 0..10 {
        f.add_file(&format!("/home/user/f{i}"), b"x", 0o644);
    }
    let c = f.connect();
    assert_eq!(c.read_dir(Path::new("/home/user")).unwrap().len(), 10);
    assert!(c.read_dir(Path::new("/nope")).unwrap_err().is_not_found());
}

#[test]
fn big_files_round_trip_with_many_requests_in_flight() {
    let f = Fake::new();
    let data = pattern(3 * 1024 * 1024 + 123);
    f.add_file("/home/user/big", &data, 0o644);
    let c = f.connect();
    let mut seen = Vec::new();
    let mut out = Vec::new();
    let n = c
        .download(
            Path::new("/home/user/big"),
            0,
            0,
            &mut out,
            &mut Transfer {
                cancel: &no_cancel,
                progress: &mut |b| seen.push(b),
            },
        )
        .unwrap();
    assert_eq!(n as usize, data.len());
    assert_eq!(out, data);
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "progress only grows");
    assert_eq!(*seen.last().unwrap() as usize, data.len());

    let mut last = 0;
    let n = c
        .upload(
            Path::new("/home/user/copy"),
            0o600,
            &mut Cursor::new(data.clone()),
            &mut Transfer {
                cancel: &no_cancel,
                progress: &mut |b| last = b,
            },
        )
        .unwrap();
    assert_eq!((n as usize, last as usize), (data.len(), data.len()));
    assert_eq!(f.file("/home/user/copy").unwrap(), data);
    assert_eq!(f.entry("/home/user/copy").unwrap().mode, 0o600);
}

#[test]
fn empty_files_and_exact_chunk_multiples() {
    let f = Fake::new();
    let c = f.connect();
    for size in [
        0,
        1,
        CHUNK - 1,
        CHUNK,
        CHUNK + 1,
        CHUNK * WINDOW,
        CHUNK * WINDOW + 5,
    ] {
        let data = pattern(size);
        let path = format!("/home/user/s{size}");
        assert_eq!(put(&c, &path, &data, 0o644).unwrap() as usize, size);
        assert_eq!(get(&c, &path).unwrap(), data, "size {size}");
    }
}

#[test]
fn short_reads_are_completed() {
    let f = Fake::new();
    let data = pattern(200_000);
    f.add_file("/home/user/f", &data, 0o644);
    f.faults.lock().unwrap().max_read = Some(1000);
    let c = f.connect();
    assert_eq!(get(&c, "/home/user/f").unwrap(), data);
}

#[test]
fn a_range_can_be_read() {
    let f = Fake::new();
    let data = pattern(100_000);
    f.add_file("/home/user/f", &data, 0o644);
    let c = f.connect();
    let mut out = Vec::new();
    c.download(
        Path::new("/home/user/f"),
        70_000,
        5_000,
        &mut out,
        &mut Transfer {
            cancel: &no_cancel,
            progress: &mut |_| {},
        },
    )
    .unwrap();
    assert_eq!(out, &data[70_000..75_000]);
}

#[test]
fn a_transfer_can_be_cancelled() {
    let f = Fake::new();
    f.add_file("/home/user/f", &pattern(4 << 20), 0o644);
    let c = f.connect();
    let polls = AtomicUsize::new(0);
    let cancel = || polls.fetch_add(1, Ordering::Relaxed) > 5;
    let mut out = Vec::new();
    let e = c
        .download(
            Path::new("/home/user/f"),
            0,
            0,
            &mut out,
            &mut Transfer {
                cancel: &cancel,
                progress: &mut |_| {},
            },
        )
        .unwrap_err();
    assert!(matches!(e, SftpError::Cancelled), "{e}");
    assert!(out.len() < 4 << 20);
    // the connection is still good
    assert!(c.stat(Path::new("/home/user")).is_ok());

    let polls = AtomicUsize::new(0);
    let cancel = || polls.fetch_add(1, Ordering::Relaxed) > 3;
    let e = c
        .upload(
            Path::new("/home/user/up"),
            0o644,
            &mut Cursor::new(pattern(4 << 20)),
            &mut Transfer {
                cancel: &cancel,
                progress: &mut |_| {},
            },
        )
        .unwrap_err();
    assert!(matches!(e, SftpError::Cancelled));
}

#[test]
fn folders_rename_delete_and_links() {
    let f = Fake::new();
    f.add_file("/home/user/a", b"A", 0o644);
    f.add_file("/home/user/b", b"B", 0o644);
    let c = f.connect();
    c.mkdir(Path::new("/home/user/d"), 0o750).unwrap();
    assert_eq!(f.entry("/home/user/d").unwrap().mode, 0o750);
    assert!(c.mkdir(Path::new("/home/user/d"), 0o750).is_err(), "exists");
    c.rename(
        Path::new("/home/user/a"),
        Path::new("/home/user/d/a2"),
        false,
    )
    .unwrap();
    assert!(f.exists("/home/user/d/a2") && !f.exists("/home/user/a"));
    // plain rename onto an existing name fails, with overwrite it replaces
    assert!(c
        .rename(
            Path::new("/home/user/d/a2"),
            Path::new("/home/user/b"),
            false
        )
        .is_err());
    c.rename(
        Path::new("/home/user/d/a2"),
        Path::new("/home/user/b"),
        true,
    )
    .unwrap();
    assert_eq!(f.file("/home/user/b").unwrap(), b"A");
    // a non-empty folder cannot be removed
    c.rename(
        Path::new("/home/user/b"),
        Path::new("/home/user/d/x"),
        false,
    )
    .unwrap();
    assert!(c.rmdir(Path::new("/home/user/d")).is_err());
    c.remove(Path::new("/home/user/d/x")).unwrap();
    c.rmdir(Path::new("/home/user/d")).unwrap();
    assert!(c
        .remove(Path::new("/home/user/d"))
        .unwrap_err()
        .is_not_found());
    // symlinks keep their target text
    c.symlink(Path::new("../x/y"), Path::new("/home/user/l"))
        .unwrap();
    assert_eq!(
        c.readlink(Path::new("/home/user/l")).unwrap(),
        Path::new("../x/y")
    );
}

#[test]
fn permissions_owner_times_and_volume_space() {
    let f = Fake::new();
    f.add_file("/home/user/a", b"A", 0o644);
    let c = f.connect();
    c.chmod(Path::new("/home/user/a"), 0o4755).unwrap();
    assert_eq!(f.entry("/home/user/a").unwrap().mode, 0o4755);
    c.chown(Path::new("/home/user/a"), 0, 5).unwrap();
    let e = f.entry("/home/user/a").unwrap();
    assert_eq!((e.uid, e.gid), (0, 5));
    c.set_times(Path::new("/home/user/a"), 10, 1_600_000_000)
        .unwrap();
    assert_eq!(f.entry("/home/user/a").unwrap().mtime, 1_600_000_000);
    assert!(c.chmod(Path::new("/home/user/none"), 0o600).is_err());
    let v = c.volume_space(Path::new("/")).unwrap();
    assert_eq!((v.total, v.available), (1000 * 4096, 300 * 4096));
}

#[test]
fn permission_denied_is_reported_as_such() {
    let f = Fake::new();
    f.add_dir("/secret");
    f.add_file("/secret/x", b"x", 0o600);
    f.faults.lock().unwrap().deny = vec!["/secret".into()];
    let c = f.connect();
    let e = c.read_dir(Path::new("/secret")).unwrap_err();
    assert!(e.is_permission_denied(), "{e}");
    assert!(e.to_string().to_lowercase().contains("denied"), "{e}");
    assert!(get(&c, "/secret/x").unwrap_err().is_permission_denied());
    assert!(c
        .mkdir(Path::new("/secret/n"), 0o755)
        .unwrap_err()
        .is_permission_denied());
    assert!(c
        .chmod(Path::new("/secret/x"), 0o777)
        .unwrap_err()
        .is_permission_denied());
}

#[test]
fn a_dropped_connection_fails_every_waiter_and_later_calls() {
    let f = Fake::new();
    f.add_file("/home/user/f", &pattern(2 << 20), 0o644);
    f.faults.lock().unwrap().drop_after = Some(6);
    let c = f.connect();
    let e = get(&c, "/home/user/f").unwrap_err();
    assert!(e.is_disconnected(), "{e}");
    assert!(!c.is_alive());
    let e = c.stat(Path::new("/")).unwrap_err();
    assert!(e.is_disconnected(), "{e}");
    assert!(c.dead_reason().is_some());
}

#[test]
fn several_threads_share_one_connection() {
    let f = Fake::new();
    f.faults.lock().unwrap().read_delay = Some(Duration::from_micros(200));
    let datas: Vec<Vec<u8>> = (0..4).map(|i| pattern(300_000 + i * 7919)).collect();
    for (i, d) in datas.iter().enumerate() {
        f.add_file(&format!("/home/user/f{i}"), d, 0o644);
    }
    let c = f.connect();
    let handles: Vec<_> = (0..4)
        .map(|i| {
            let c = c.clone();
            std::thread::spawn(move || get(&c, &format!("/home/user/f{i}")).unwrap())
        })
        .collect();
    for (i, h) in handles.into_iter().enumerate() {
        assert_eq!(h.join().unwrap(), datas[i], "file {i}");
    }
}

#[test]
fn dropping_the_last_client_ends_the_connection() {
    let f = Fake::new();
    let c = f.connect();
    let c2 = c.clone();
    drop(c);
    assert!(c2.stat(Path::new("/")).is_ok(), "a clone keeps it open");
    drop(c2);
    // the fake's thread sees the stream end and stops; nothing to assert beyond not hanging
}

#[test]
fn garbage_instead_of_a_handshake_is_an_error() {
    use std::os::unix::net::UnixStream;
    let (a, b) = UnixStream::pair().unwrap();
    std::thread::spawn(move || {
        use std::io::Write;
        let mut b = b;
        let _ = b.write_all(b"Permission denied (publickey).\n");
    });
    let r = a.try_clone().unwrap();
    assert!(Client::connect(Box::new(r), Box::new(a)).is_err());
}
