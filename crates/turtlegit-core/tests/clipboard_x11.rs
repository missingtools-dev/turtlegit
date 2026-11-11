//! Desktop clipboard against a real X server, checked with `xclip` from the outside.
//! Needs Xvfb + xclip, so the tests are `#[ignore]`d. Run them in the dev container:
//! `./dev.sh xvfb 'cargo test -p turtlegit-core --test clipboard_x11 -- --ignored --test-threads=1'`

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use turtlegit_core::clipboard;

fn xclip_out(target: &str) -> String {
    let out = Command::new("xclip")
        .args(["-selection", "clipboard", "-o", "-t", target])
        .output()
        .expect("xclip");
    assert!(out.status.success(), "xclip -t {target} failed");
    String::from_utf8(out.stdout).unwrap()
}

fn xclip_set(target: &str, data: &str) {
    let mut child = Command::new("xclip")
        .args(["-selection", "clipboard", "-i", "-t", target])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("xclip");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(data.as_bytes())
        .unwrap();
    // xclip stays in the background as the selection owner; its parent exits.
    child.wait().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
}

#[test]
#[ignore = "needs Xvfb + xclip"]
fn we_set_xclip_reads() {
    let paths = vec![PathBuf::from("/tmp/a b"), PathBuf::from("/tmp/ü#1")];
    clipboard::set_files(&paths, false).unwrap();
    let targets = xclip_out("TARGETS");
    for t in [
        clipboard::MIME_GNOME,
        clipboard::MIME_URI_LIST,
        clipboard::MIME_KDE_CUT,
        "UTF8_STRING",
    ] {
        assert!(
            targets.lines().any(|l| l == t),
            "missing target {t} in {targets}"
        );
    }
    assert_eq!(
        xclip_out(clipboard::MIME_GNOME),
        "copy\nfile:///tmp/a%20b\nfile:///tmp/%C3%BC%231"
    );
    assert_eq!(
        xclip_out(clipboard::MIME_URI_LIST),
        "file:///tmp/a%20b\r\nfile:///tmp/%C3%BC%231\r\n"
    );
    assert_eq!(xclip_out(clipboard::MIME_KDE_CUT), "0");
    assert_eq!(xclip_out("UTF8_STRING"), "/tmp/a b\n/tmp/ü#1");
    // Reading our own clipboard back through the API.
    assert_eq!(clipboard::get_files(), Some((paths.clone(), false)));
    // A second set replaces the first (the old owner gets SelectionClear).
    clipboard::set_files(&paths[..1], true).unwrap();
    assert_eq!(xclip_out(clipboard::MIME_GNOME), "cut\nfile:///tmp/a%20b");
    assert_eq!(clipboard::get_files(), Some((paths[..1].to_vec(), true)));
}

#[test]
#[ignore = "needs Xvfb + xclip"]
fn xclip_sets_we_read() {
    xclip_set(
        clipboard::MIME_GNOME,
        "cut\nfile:///x/y%20z\nhttp://skip/me\nfile:///q",
    );
    assert_eq!(
        clipboard::get_files(),
        Some((vec![PathBuf::from("/x/y z"), PathBuf::from("/q")], true))
    );
    xclip_set(clipboard::MIME_URI_LIST, "# c\r\nfile:///only%23one\r\n");
    assert_eq!(
        clipboard::get_files(),
        Some((vec![PathBuf::from("/only#one")], false))
    );
    xclip_set("text/plain", "just text");
    assert_eq!(clipboard::get_files(), None);
}
