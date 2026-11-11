//! End-to-end test of the askpass helper protocol with the real binary.
//!
//! Needs an X server and xdotool, so the tests are `#[ignore]`d. Run them in the dev container:
//!
//! ```text
//! ./dev.sh xvfb 'cargo test -p turtlegit-ui --test askpass_e2e -- --ignored --test-threads=1'
//! ```
//!
//! The helper is started exactly like git/ssh do (`TURTLEGIT_ASKPASS=1`, prompt as argument),
//! xdotool focuses its window and types the answer; stdout and exit code are asserted.
//! `git credential fill` additionally proves the git side: it asks for user name and password
//! through `GIT_ASKPASS` (the wrapper written by `write_askpass_wrapper`).

use std::process::{Command, Stdio};
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_turtlegit");

fn xdotool(args: &[&str]) -> String {
    let out = Command::new("xdotool")
        .args(args)
        .output()
        .expect("xdotool");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Wait for the prompt window, focus it and type each key sequence in `keys`.
fn drive(keys: &[&[&str]]) {
    let id = xdotool(&[
        "search",
        "--sync",
        "--onlyvisible",
        "--name",
        "Git|SSH|Confirm",
    ]);
    let id = id.lines().next().unwrap_or("").to_string();
    assert!(!id.is_empty(), "prompt window did not appear");
    std::thread::sleep(Duration::from_millis(400));
    // Without a window manager nothing is focused: click into the window first.
    xdotool(&["mousemove", "--window", &id, "40", "60", "click", "1"]);
    xdotool(&["windowfocus", &id]);
    for k in keys {
        let mut a = vec!["key", "--delay", "40"];
        a.extend_from_slice(k);
        xdotool(&a);
    }
}

fn helper(prompt: &str) -> std::process::Child {
    Command::new(BIN)
        .arg(prompt)
        .env("TURTLEGIT_ASKPASS", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn helper")
}

#[test]
#[ignore = "needs Xvfb + xdotool"]
fn password_prompt_prints_typed_text() {
    let child = helper("Password for 'https://bob@example.com': ");
    drive(&[&["s", "3", "c", "r", "e", "t", "Return"]]);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "s3cret\n");
}

#[test]
#[ignore = "needs Xvfb + xdotool"]
fn escape_cancels_with_exit_1_and_no_output() {
    let child = helper("Username for 'https://example.com': ");
    drive(&[&["Escape"]]);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    // the marker lets the result dialogs say "Cancelled" instead of "Authentication failed"
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        turtlegit_core::git::credentials::credentials_cancelled(&err),
        "{err}"
    );
}

#[test]
#[ignore = "needs Xvfb + xdotool"]
fn cancelled_prompt_marker_reaches_git_stderr() {
    let dir = std::env::temp_dir().join(format!("tg-askpass-cancel-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wrapper = dir.join("turtlegit-askpass.sh");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nTURTLEGIT_ASKPASS=1 exec '{BIN}' \"$@\"\n"),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut git = Command::new("git")
        .args(["-c", "credential.helper=", "credential", "fill"])
        .env("GIT_ASKPASS", &wrapper)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("HOME", &dir)
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        git.stdin
            .take()
            .unwrap()
            .write_all(b"protocol=https\nhost=example.com\n\n")
            .unwrap();
    }
    drive(&[&["Escape"]]);
    // git must exit (no hung process) and its stderr must carry the marker
    let out = git.wait_with_output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        turtlegit_core::git::credentials::credentials_cancelled(&err),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "needs Xvfb + xdotool"]
fn git_credential_fill_asks_user_and_password_through_the_helper() {
    let dir = std::env::temp_dir().join(format!("tg-askpass-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wrapper = dir.join("turtlegit-askpass.sh");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nTURTLEGIT_ASKPASS=1 exec '{BIN}' \"$@\"\n"),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut git = Command::new("git")
        .args(["-c", "credential.helper=", "credential", "fill"])
        .env("GIT_ASKPASS", &wrapper)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("HOME", &dir)
        .current_dir(&dir) // the repo checkout may be a worktree that git cannot read here
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        git.stdin
            .take()
            .unwrap()
            .write_all(b"protocol=https\nhost=example.com\n\n")
            .unwrap();
    }
    drive(&[&["a", "l", "i", "c", "e", "Return"]]); // user name
    std::thread::sleep(Duration::from_millis(1500)); // second helper process
    drive(&[&["p", "w", "Return"]]); // password
    let out = git.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("username=alice"), "{text}");
    assert!(text.contains("password=pw"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}
