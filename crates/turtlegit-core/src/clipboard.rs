//! Desktop clipboard for files, shared with Dolphin, Nautilus, Nemo, Thunar and friends.
//!
//! A file copy on the clipboard is the same data under several MIME targets:
//! * `x-special/gnome-copied-files`: `copy\nfile:///a\nfile:///b` (`cut` instead of `copy` for a
//!   move); used by Nautilus, Nemo, Caja, Thunar, PCManFM.
//! * `text/uri-list`: CRLF separated `file://` URIs; used by Dolphin and everything else.
//! * `application/x-kde-cutselection`: `0` (copy) or `1` (cut); read by Dolphin.
//! * `text/plain` / `UTF8_STRING`: the plain paths, one per line, as a fallback for text fields.
//!
//! Back ends (no `unsafe` here; see `docs/dev/CLIPBOARD_NOTES.md`):
//! * X11 (and Xwayland): a small selection owner built on `x11rb`, serving every target above from
//!   a background thread until another application takes the clipboard.
//! * Wayland: the `wl-copy` / `wl-paste` tools of `wl-clipboard` when installed.
//!
//! Everything is best effort: callers keep an internal clipboard and use this one on top.
//! The text formats are pure functions (`format_*`, `parse_*`) and unit tested.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, SelectionNotifyEvent,
    WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub const MIME_GNOME: &str = "x-special/gnome-copied-files";
pub const MIME_URI_LIST: &str = "text/uri-list";
pub const MIME_KDE_CUT: &str = "application/x-kde-cutselection";
pub const MIME_TEXT: &str = "text/plain";

/// Why the desktop clipboard could not be used.
#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    #[error("no display server (DISPLAY / WAYLAND_DISPLAY) to reach the clipboard")]
    Unavailable,
    #[error("clipboard: {0}")]
    Failed(String),
}

fn failed(e: impl std::fmt::Display) -> ClipboardError {
    ClipboardError::Failed(e.to_string())
}

// ------------------------------------------------------------ formats --

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/')
}

/// `file://` URI of an absolute path, percent-encoded byte by byte (spaces, unicode, `#`, `%`...).
pub fn path_to_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if is_unreserved(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

/// Path of a `file:` URI (`file:///x`, `file://localhost/x`); `None` for other schemes or hosts.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let uri = uri.trim();
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let src = rest.as_bytes();
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() {
        let pair = if src[i] == b'%' && i + 2 < src.len() {
            hex(src[i + 1]).zip(hex(src[i + 2]))
        } else {
            None
        };
        if let Some((h, l)) = pair {
            out.push(h * 16 + l);
            i += 3;
        } else {
            out.push(src[i]);
            i += 1;
        }
    }
    Some(PathBuf::from(OsString::from_vec(out)))
}

/// `text/uri-list` body: one URI per line, CRLF, trailing CRLF.
pub fn format_uri_list(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| path_to_uri(p) + "\r\n").collect()
}

/// `x-special/gnome-copied-files` body: `copy` or `cut`, then one URI per line (no trailing newline).
pub fn format_gnome(paths: &[PathBuf], cut: bool) -> String {
    let mut s = String::from(if cut { "cut" } else { "copy" });
    for p in paths {
        s.push('\n');
        s.push_str(&path_to_uri(p));
    }
    s
}

/// Plain-text fallback: the paths, one per line.
pub fn format_text(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(p.as_os_str().as_bytes());
    }
    out
}

/// Parse a `text/uri-list`: LF or CRLF, `#` comment lines and non-file URIs are ignored.
pub fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(uri_to_path)
        .collect()
}

/// Parse `x-special/gnome-copied-files`: first line `copy` / `cut` (anything else is a copy),
/// then the URIs. Returns the paths and whether it was a cut.
pub fn parse_gnome(text: &str) -> Option<(Vec<PathBuf>, bool)> {
    let mut lines = text.lines();
    let first = lines.next()?.trim();
    let (cut, rest) = match first {
        "cut" => (true, lines.collect::<Vec<_>>().join("\n")),
        "copy" => (false, lines.collect::<Vec<_>>().join("\n")),
        // No action line: the text is a plain uri-list.
        _ => (false, text.to_owned()),
    };
    let paths = parse_uri_list(&rest);
    (!paths.is_empty()).then_some((paths, cut))
}

// ---------------------------------------------------------- front end --

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

fn use_wayland_tools() -> bool {
    env_set("WAYLAND_DISPLAY") && have_command("wl-copy") && have_command("wl-paste")
}

fn have_command(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

fn is_kde() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.to_ascii_uppercase().contains("KDE"))
        .unwrap_or(false)
}

/// Put `paths` on the desktop clipboard (`cut` = a move). Absolute paths only; the call returns
/// as soon as this process owns the clipboard.
pub fn set_files(paths: &[PathBuf], cut: bool) -> Result<(), ClipboardError> {
    if paths.is_empty() {
        return Err(failed("nothing to copy"));
    }
    if use_wayland_tools() {
        match wl_set(paths, cut) {
            Ok(()) => return Ok(()),
            Err(e) => tracing::debug!("wl-copy failed: {e}"),
        }
    }
    if env_set("DISPLAY") {
        return x11_set(paths, cut);
    }
    Err(ClipboardError::Unavailable)
}

/// Files on the desktop clipboard, if it holds any (`true` = the other application cut them).
pub fn get_files() -> Option<(Vec<PathBuf>, bool)> {
    if use_wayland_tools() {
        match wl_get() {
            Ok(Some(r)) => return Some(r),
            Ok(None) => return None,
            Err(e) => tracing::debug!("wl-paste failed: {e}"),
        }
    }
    if env_set("DISPLAY") {
        return x11_get()
            .map_err(|e| tracing::debug!("x11 clipboard read failed: {e}"))
            .ok()
            .flatten();
    }
    None
}

/// Choose the file data among the offered targets and decode it. `fetch` returns a target's bytes.
fn decode_offer(
    targets: &[String],
    mut fetch: impl FnMut(&str) -> Option<Vec<u8>>,
) -> Option<(Vec<PathBuf>, bool)> {
    let offered = |m: &str| targets.iter().any(|t| t == m);
    if offered(MIME_GNOME) {
        let parsed = fetch(MIME_GNOME)
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|s| parse_gnome(&s));
        if parsed.is_some() {
            return parsed;
        }
    }
    if offered(MIME_URI_LIST) {
        let paths = parse_uri_list(&String::from_utf8(fetch(MIME_URI_LIST)?).ok()?);
        if paths.is_empty() {
            return None;
        }
        let cut =
            offered(MIME_KDE_CUT) && fetch(MIME_KDE_CUT).is_some_and(|b| b.first() == Some(&b'1'));
        return Some((paths, cut));
    }
    None
}

// ------------------------------------------------------------ Wayland --

fn wl_set(paths: &[PathBuf], cut: bool) -> Result<(), ClipboardError> {
    // `wl-copy` offers one type per call: the one the desktop's file manager reads.
    let (mime, body) = if is_kde() {
        (MIME_URI_LIST, format_uri_list(paths))
    } else {
        (MIME_GNOME, format_gnome(paths, cut))
    };
    let mut child = Command::new("wl-copy")
        .args(["--type", mime])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(failed)?;
    child
        .stdin
        .take()
        .ok_or_else(|| failed("no stdin"))?
        .write_all(body.as_bytes())
        .map_err(failed)?;
    // wl-copy forks into the background and the parent exits.
    let status = child.wait().map_err(failed)?;
    if status.success() {
        Ok(())
    } else {
        Err(failed(format!("wl-copy exited with {status}")))
    }
}

/// Run a command and collect stdout, killing it after `limit`.
fn run_timeout(mut cmd: Command, limit: Duration) -> Result<Vec<u8>, ClipboardError> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(failed)?;
    let mut out = child.stdout.take().ok_or_else(|| failed("no stdout"))?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    match rx.recv_timeout(limit) {
        Ok(buf) => {
            let status = child.wait().map_err(failed)?;
            if status.success() {
                Ok(buf)
            } else {
                Err(failed(format!("exited with {status}")))
            }
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(failed("timed out"))
        }
    }
}

fn wl_get() -> Result<Option<(Vec<PathBuf>, bool)>, ClipboardError> {
    let limit = Duration::from_millis(1500);
    let mut list = Command::new("wl-paste");
    list.arg("--list-types");
    let targets: Vec<String> = match run_timeout(list, limit) {
        Ok(b) => String::from_utf8_lossy(&b)
            .lines()
            .map(|l| l.trim().to_owned())
            .collect(),
        // "Nothing is copied" is an error exit of wl-paste: no files.
        Err(_) => return Ok(None),
    };
    Ok(decode_offer(&targets, |mime| {
        let mut c = Command::new("wl-paste");
        c.args(["--no-newline", "--type", mime]);
        run_timeout(c, limit).ok()
    }))
}

// ---------------------------------------------------------------- X11 --

struct Atoms {
    clipboard: Atom,
    targets: Atom,
    utf8: Atom,
    gnome: Atom,
    uri_list: Atom,
    kde_cut: Atom,
    text: Atom,
    text_utf8: Atom,
    prop: Atom,
    incr: Atom,
}

fn intern(conn: &RustConnection, name: &str) -> Result<Atom, ClipboardError> {
    Ok(conn
        .intern_atom(false, name.as_bytes())
        .map_err(failed)?
        .reply()
        .map_err(failed)?
        .atom)
}

impl Atoms {
    fn new(conn: &RustConnection) -> Result<Atoms, ClipboardError> {
        Ok(Atoms {
            clipboard: intern(conn, "CLIPBOARD")?,
            targets: intern(conn, "TARGETS")?,
            utf8: intern(conn, "UTF8_STRING")?,
            gnome: intern(conn, MIME_GNOME)?,
            uri_list: intern(conn, MIME_URI_LIST)?,
            kde_cut: intern(conn, MIME_KDE_CUT)?,
            text: intern(conn, MIME_TEXT)?,
            text_utf8: intern(conn, "text/plain;charset=utf-8")?,
            prop: intern(conn, "TURTLEGIT_CLIPBOARD")?,
            incr: intern(conn, "INCR")?,
        })
    }
}

fn x11_window(conn: &RustConnection, screen: usize) -> Result<u32, ClipboardError> {
    let root = conn.setup().roots[screen].root;
    let win = conn.generate_id().map_err(failed)?;
    conn.create_window(
        0,
        win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )
    .map_err(failed)?;
    Ok(win)
}

fn x11_set(paths: &[PathBuf], cut: bool) -> Result<(), ClipboardError> {
    let gnome = format_gnome(paths, cut).into_bytes();
    let uri_list = format_uri_list(paths).into_bytes();
    let kde_cut = if cut { b"1".to_vec() } else { b"0".to_vec() };
    let text = format_text(paths);
    let (tx, rx) = mpsc::channel::<Result<(), ClipboardError>>();
    std::thread::Builder::new()
        .name("clipboard-owner".into())
        .spawn(move || {
            let setup = (|| {
                let (conn, screen) = RustConnection::connect(None).map_err(failed)?;
                let atoms = Atoms::new(&conn)?;
                let win = x11_window(&conn, screen)?;
                conn.set_selection_owner(win, atoms.clipboard, x11rb::CURRENT_TIME)
                    .map_err(failed)?;
                conn.flush().map_err(failed)?;
                let owner = conn
                    .get_selection_owner(atoms.clipboard)
                    .map_err(failed)?
                    .reply()
                    .map_err(failed)?
                    .owner;
                if owner != win {
                    return Err(failed("could not become the clipboard owner"));
                }
                Ok((conn, atoms, win))
            })();
            let (conn, atoms, win) = match setup {
                Ok(v) => {
                    let _ = tx.send(Ok(()));
                    v
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            let data_for = |target: Atom| -> Option<(&[u8], Atom)> {
                if target == atoms.gnome {
                    Some((&gnome, atoms.gnome))
                } else if target == atoms.uri_list {
                    Some((&uri_list, atoms.uri_list))
                } else if target == atoms.kde_cut {
                    Some((&kde_cut, atoms.kde_cut))
                } else if target == atoms.text || target == atoms.text_utf8 {
                    Some((&text, target))
                } else if target == atoms.utf8 {
                    Some((&text, atoms.utf8))
                } else if target == u32::from(AtomEnum::STRING) {
                    Some((&text, u32::from(AtomEnum::STRING)))
                } else {
                    None
                }
            };
            let offered = [
                atoms.targets,
                atoms.gnome,
                atoms.uri_list,
                atoms.kde_cut,
                atoms.text,
                atoms.text_utf8,
                atoms.utf8,
                AtomEnum::STRING.into(),
            ];
            while let Ok(event) = conn.wait_for_event() {
                match event {
                    Event::SelectionClear(_) => break,
                    Event::SelectionRequest(req) => {
                        let property = if req.property == x11rb::NONE {
                            req.target
                        } else {
                            req.property
                        };
                        let ok = if req.selection != atoms.clipboard {
                            false
                        } else if req.target == atoms.targets {
                            conn.change_property32(
                                PropMode::REPLACE,
                                req.requestor,
                                property,
                                AtomEnum::ATOM,
                                &offered,
                            )
                            .is_ok()
                        } else if let Some((bytes, ty)) = data_for(req.target) {
                            bytes.len() < conn.maximum_request_bytes().saturating_sub(1024)
                                && conn
                                    .change_property8(
                                        PropMode::REPLACE,
                                        req.requestor,
                                        property,
                                        ty,
                                        bytes,
                                    )
                                    .is_ok()
                        } else {
                            false
                        };
                        let notify = SelectionNotifyEvent {
                            response_type: SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: req.time,
                            requestor: req.requestor,
                            selection: req.selection,
                            target: req.target,
                            property: if ok { property } else { x11rb::NONE },
                        };
                        let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
                        let _ = conn.flush();
                    }
                    _ => {}
                }
            }
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
        })
        .map_err(failed)?;
    rx.recv_timeout(Duration::from_secs(3))
        .map_err(|_| failed("clipboard owner did not start"))?
}

/// Ask the selection owner for `target`; `None` when it refuses, is too slow or answers with INCR.
fn x11_fetch(
    conn: &RustConnection,
    atoms: &Atoms,
    win: u32,
    target: Atom,
) -> Result<Option<(Atom, Vec<u8>)>, ClipboardError> {
    conn.delete_property(win, atoms.prop).map_err(failed)?;
    conn.convert_selection(
        win,
        atoms.clipboard,
        target,
        atoms.prop,
        x11rb::CURRENT_TIME,
    )
    .map_err(failed)?;
    conn.flush().map_err(failed)?;
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        match conn.poll_for_event().map_err(failed)? {
            Some(Event::SelectionNotify(n)) if n.requestor == win => {
                if n.property == x11rb::NONE {
                    return Ok(None);
                }
                break;
            }
            Some(_) => {}
            None => {
                if Instant::now() > deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    let reply = conn
        .get_property(true, win, atoms.prop, AtomEnum::ANY, 0, 1 << 20)
        .map_err(failed)?
        .reply()
        .map_err(failed)?;
    if reply.type_ == atoms.incr || reply.type_ == x11rb::NONE {
        return Ok(None);
    }
    Ok(Some((reply.type_, reply.value)))
}

fn x11_get() -> Result<Option<(Vec<PathBuf>, bool)>, ClipboardError> {
    let (conn, screen) = RustConnection::connect(None).map_err(failed)?;
    let atoms = Atoms::new(&conn)?;
    let win = x11_window(&conn, screen)?;
    let result = (|| {
        let Some((_, raw)) = x11_fetch(&conn, &atoms, win, atoms.targets)? else {
            return Ok(None);
        };
        // TARGETS is a list of 32-bit atoms; map them to names.
        let mut names = Vec::new();
        for chunk in raw.as_chunks::<4>().0 {
            let atom = u32::from_ne_bytes(*chunk);
            let name = conn
                .get_atom_name(atom)
                .map_err(failed)?
                .reply()
                .map_err(failed)?
                .name;
            names.push(String::from_utf8_lossy(&name).into_owned());
        }
        Ok(decode_offer(&names, |mime| {
            let atom = intern(&conn, mime).ok()?;
            x11_fetch(&conn, &atoms, win, atom)
                .ok()
                .flatten()
                .map(|(_, v)| v)
        }))
    })();
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn encodes_special_characters() {
        assert_eq!(path_to_uri(&p("/a b/c#d%e")), "file:///a%20b/c%23d%25e");
        assert_eq!(path_to_uri(&p("/é")), "file:///%C3%A9");
        assert_eq!(
            path_to_uri(&p("/plain-name_1.txt~")),
            "file:///plain-name_1.txt~"
        );
    }

    #[test]
    fn uri_round_trip() {
        for s in ["/a b/c#d%e", "/über/日本語.txt", "/x?y=1&z", "/tmp/100%"] {
            assert_eq!(uri_to_path(&path_to_uri(&p(s))), Some(p(s)), "{s}");
        }
    }

    #[test]
    fn decode_edge_cases() {
        assert_eq!(uri_to_path("file://localhost/a%20b"), Some(p("/a b")));
        assert_eq!(uri_to_path("file:///a%zz"), Some(p("/a%zz")));
        assert_eq!(uri_to_path("file:///a%2"), Some(p("/a%2")));
        assert_eq!(uri_to_path("file:///a%41"), Some(p("/aA")));
        assert_eq!(uri_to_path("http://example.com/x"), None);
        assert_eq!(uri_to_path("file://otherhost/x"), None);
        assert_eq!(uri_to_path("/no/scheme"), None);
    }

    #[test]
    fn uri_list_format_and_parse() {
        let paths = vec![p("/a b"), p("/c")];
        let text = format_uri_list(&paths);
        assert_eq!(text, "file:///a%20b\r\nfile:///c\r\n");
        assert_eq!(parse_uri_list(&text), paths);
    }

    #[test]
    fn uri_list_ignores_comments_blanks_and_foreign_uris() {
        let text = "# comment\nfile:///a\n\nhttp://x/y\r\nsmb://h/s\nfile:///b%20c\n";
        assert_eq!(parse_uri_list(text), vec![p("/a"), p("/b c")]);
    }

    #[test]
    fn gnome_copy_and_cut() {
        let paths = vec![p("/a"), p("/b c")];
        let copy = format_gnome(&paths, false);
        assert_eq!(copy, "copy\nfile:///a\nfile:///b%20c");
        assert_eq!(parse_gnome(&copy), Some((paths.clone(), false)));
        let cut = format_gnome(&paths, true);
        assert!(cut.starts_with("cut\n"));
        assert_eq!(parse_gnome(&cut), Some((paths, true)));
    }

    #[test]
    fn gnome_parse_crlf_and_missing_action() {
        assert_eq!(
            parse_gnome("cut\r\nfile:///a\r\nfile:///b\r\n"),
            Some((vec![p("/a"), p("/b")], true))
        );
        assert_eq!(
            parse_gnome("file:///a\nfile:///b"),
            Some((vec![p("/a"), p("/b")], false))
        );
        assert_eq!(parse_gnome("copy\n"), None);
        assert_eq!(parse_gnome(""), None);
    }

    #[test]
    fn plain_text_fallback() {
        assert_eq!(format_text(&[p("/a b"), p("/c")]), b"/a b\n/c");
    }

    #[test]
    fn offer_prefers_gnome_then_uri_list_with_kde_cut() {
        let targets = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let r = decode_offer(&targets(&[MIME_GNOME, MIME_URI_LIST]), |m| {
            Some(
                if m == MIME_GNOME {
                    "cut\nfile:///g"
                } else {
                    "file:///u"
                }
                .into(),
            )
        });
        assert_eq!(r, Some((vec![p("/g")], true)));
        let r = decode_offer(&targets(&[MIME_URI_LIST, MIME_KDE_CUT]), |m| {
            Some(
                if m == MIME_KDE_CUT {
                    "1"
                } else {
                    "file:///u\r\n"
                }
                .into(),
            )
        });
        assert_eq!(r, Some((vec![p("/u")], true)));
        assert_eq!(decode_offer(&targets(&["text/plain"]), |_| None), None);
    }
}
