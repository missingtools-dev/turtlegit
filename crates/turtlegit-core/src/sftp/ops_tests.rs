use std::cell::RefCell;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::fake::Fake;
use super::ops::{transfer, Ep};
use crate::fileops::{FileOpError, OpSummary, Resolution};
use crate::opsupport::{ConflictInfo, TransferMonitor};

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tg-sftpops-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn remote(f: &Fake) -> Ep {
    Ep::Remote(Arc::new(f.connect()))
}

fn run(
    src: &Ep,
    dst: &Ep,
    sources: &[&Path],
    dest: &Path,
    is_move: bool,
    resolver: &dyn Fn(&ConflictInfo) -> Resolution,
) -> Result<OpSummary, FileOpError> {
    let sources: Vec<PathBuf> = sources.iter().map(|p| p.to_path_buf()).collect();
    transfer(
        src,
        dst,
        &sources,
        dest,
        None,
        is_move,
        true,
        resolver,
        &|| false,
        &TransferMonitor::new(),
    )
}

fn never(_: &ConflictInfo) -> Resolution {
    panic!("no conflict expected")
}

#[test]
fn a_local_tree_is_uploaded_with_links_modes_and_times() {
    let f = Fake::new();
    let d = tmp("up");
    let t = d.join("tree");
    fs::create_dir_all(t.join("sub")).unwrap();
    fs::write(t.join("a.txt"), b"AAA").unwrap();
    fs::write(t.join("sub/b.bin"), vec![7u8; 100_000]).unwrap();
    std::os::unix::fs::symlink("a.txt", t.join("ln")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(t.join("a.txt"), fs::Permissions::from_mode(0o640)).unwrap();
    let want_mtime = fs::metadata(t.join("a.txt"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let r = remote(&f);
    let s = run(
        &Ep::Local,
        &r,
        &[&t],
        Path::new("/home/user"),
        false,
        &never,
    )
    .unwrap();
    assert_eq!((s.done, s.skipped, s.failed.len()), (1, 0, 0));
    assert_eq!(f.file("/home/user/tree/a.txt").unwrap(), b"AAA");
    assert_eq!(f.file("/home/user/tree/sub/b.bin").unwrap().len(), 100_000);
    let e = f.entry("/home/user/tree/a.txt").unwrap();
    assert_eq!((e.mode, u64::from(e.mtime)), (0o640, want_mtime));
    assert!(f.exists("/home/user/tree/ln"));
    // no part files left behind
    let names = f.names("/home/user/tree");
    assert!(names.iter().all(|n| !n.ends_with(".tg-part")), "{names:?}");
    assert!(t.exists(), "a copy keeps the source");
    fs::remove_dir_all(d).ok();
}

#[test]
fn a_remote_tree_is_downloaded_and_moves_remove_the_source() {
    let f = Fake::new();
    f.add_dir("/home/user/t");
    f.add_file("/home/user/t/x", b"xx", 0o600);
    f.add_dir("/home/user/t/in");
    f.add_file("/home/user/t/in/y", &vec![1u8; 70_000], 0o644);
    f.add_link("/home/user/t/ln", "x");
    let d = tmp("down");
    let r = remote(&f);
    let s = run(
        &r,
        &Ep::Local,
        &[Path::new("/home/user/t")],
        &d,
        true,
        &never,
    )
    .unwrap();
    assert_eq!(s.done, 1);
    assert_eq!(fs::read(d.join("t/x")).unwrap(), b"xx");
    assert_eq!(fs::read(d.join("t/in/y")).unwrap().len(), 70_000);
    assert_eq!(fs::read_link(d.join("t/ln")).unwrap(), Path::new("x"));
    assert!(!f.exists("/home/user/t"), "moved: source is gone");
    fs::remove_dir_all(d).ok();
}

#[test]
fn remote_to_remote_goes_through_this_machine() {
    let a = Fake::new();
    let b = Fake::new();
    let data: Vec<u8> = (0..900_000u32).map(|i| (i % 251) as u8).collect();
    a.add_file("/home/user/big", &data, 0o644);
    let s = run(
        &remote(&a),
        &remote(&b),
        &[Path::new("/home/user/big")],
        Path::new("/home/user"),
        false,
        &never,
    )
    .unwrap();
    assert_eq!(s.done, 1);
    assert_eq!(b.file("/home/user/big").unwrap(), data);
}

#[test]
fn conflicts_follow_the_answers() {
    let d = tmp("conf");
    fs::write(d.join("f"), b"new").unwrap();
    for (answer, expect, names) in [
        (Resolution::Overwrite, &b"new"[..], 1),
        (Resolution::Skip, &b"old"[..], 1),
        (Resolution::KeepBoth, &b"old"[..], 2),
        (Resolution::Rename(OsString::from("g")), &b"old"[..], 2),
    ] {
        let f = Fake::new();
        f.add_file("/home/user/f", b"old", 0o644);
        let asked = RefCell::new(0);
        let s = run(
            &Ep::Local,
            &remote(&f),
            &[&d.join("f")],
            Path::new("/home/user"),
            false,
            &|info: &ConflictInfo| {
                *asked.borrow_mut() += 1;
                assert_eq!(info.target.size, 3);
                answer.clone()
            },
        )
        .unwrap();
        assert_eq!(*asked.borrow(), 1);
        assert_eq!(f.file("/home/user/f").unwrap(), expect, "{answer:?}");
        let n = f
            .names("/home/user")
            .iter()
            .filter(|n| !n.starts_with('.'))
            .count();
        assert_eq!(n, names, "{answer:?}: {:?}", f.names("/home/user"));
        assert_eq!(s.skipped, usize::from(answer == Resolution::Skip));
    }
    fs::remove_dir_all(d).ok();
}

#[test]
fn apply_to_all_asks_only_once_and_a_skip_keeps_the_moved_source() {
    let d = tmp("all");
    for n in ["a", "b", "c"] {
        fs::write(d.join(n), n).unwrap();
    }
    let f = Fake::new();
    for n in ["a", "b", "c"] {
        f.add_file(&format!("/home/user/{n}"), b"old", 0o644);
    }
    let asked = RefCell::new(0);
    let s = run(
        &Ep::Local,
        &remote(&f),
        &[&d.join("a"), &d.join("b"), &d.join("c")],
        Path::new("/home/user"),
        true,
        &|_: &ConflictInfo| {
            *asked.borrow_mut() += 1;
            Resolution::SkipAll
        },
    )
    .unwrap();
    assert_eq!(*asked.borrow(), 1);
    assert_eq!((s.done, s.skipped), (0, 3));
    assert_eq!(f.file("/home/user/a").unwrap(), b"old");
    assert!(
        d.join("a").exists(),
        "skipped items are not removed by a move"
    );
    fs::remove_dir_all(d).ok();
}

#[test]
fn cancelling_stops_the_run_and_leaves_no_part_file() {
    let d = tmp("cancel");
    fs::write(d.join("big"), vec![3u8; 3 << 20]).unwrap();
    let f = Fake::new();
    let polls = std::sync::atomic::AtomicUsize::new(0);
    let sources = vec![d.join("big")];
    let r = transfer(
        &Ep::Local,
        &remote(&f),
        &sources,
        Path::new("/home/user"),
        None,
        false,
        true,
        &never,
        &|| polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 8,
        &TransferMonitor::new(),
    );
    assert!(matches!(r, Err(FileOpError::Cancelled)), "{r:?}");
    assert!(!f.exists("/home/user/big"));
    assert!(f
        .names("/home/user")
        .iter()
        .all(|n| !n.ends_with(".tg-part")));
    fs::remove_dir_all(d).ok();
}

#[test]
fn a_failing_item_is_reported_and_the_run_continues() {
    let d = tmp("fail");
    fs::write(d.join("ok"), b"1").unwrap();
    let f = Fake::new();
    let s = run(
        &Ep::Local,
        &remote(&f),
        &[&d.join("missing"), &d.join("ok")],
        Path::new("/home/user"),
        false,
        &never,
    )
    .unwrap();
    assert_eq!((s.done, s.failed.len()), (1, 1));
    assert!(f.exists("/home/user/ok"));
    fs::remove_dir_all(d).ok();
}

#[test]
fn delete_rename_and_create_on_the_server() {
    let f = Fake::new();
    f.add_dir("/home/user/t");
    f.add_file("/home/user/t/a", b"a", 0o644);
    f.add_dir("/home/user/t/s");
    f.add_file("/home/user/t/s/b", b"b", 0o644);
    let r = remote(&f);
    let mut n = 0;
    r.remove_tree(Path::new("/home/user/t"), &mut |_| {
        n += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(n, 4);
    assert!(!f.exists("/home/user/t"));
    r.create_file(Path::new("/home/user/new")).unwrap();
    assert!(r.create_file(Path::new("/home/user/new")).is_err());
    r.rename(Path::new("/home/user/new"), Path::new("/home/user/n2"))
        .unwrap();
    assert!(f.exists("/home/user/n2") && !f.exists("/home/user/new"));
    r.mkdir(Path::new("/home/user/dd"), 0o700).unwrap();
    assert_eq!(r.count(Path::new("/home/user")), (1, 0));
}
