//! End-to-end smoke test: start the real binary under Xvfb with a throwaway HOME and XDG
//! directories, wait for the window, take a screenshot, press a few keys and quit with F10.
//!
//! Needs an X server, xdotool and ImageMagick (`import`), so it is `#[ignore]`d. Run it in the
//! dev container:
//!
//! ```text
//! ./dev.sh xvfb 'cargo test -p turtlegit-ui --test smoke -- --ignored'
//! ```
//!
//! Asserts: the window appears, the screenshot is a non-trivial PNG (not one flat colour),
//! the process is still alive after Tab/Down, exits with status 0 on F10, and
//! `<XDG_CONFIG_HOME>/turtlegit/settings.toml` was written on exit.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_turtlegit");

fn xdotool(args: &[&str]) -> String {
    let out = Command::new("xdotool")
        .args(args)
        .output()
        .expect("xdotool is installed");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("turtlegit-smoke-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn key(window: &str, k: &str) {
    xdotool(&["key", "--window", window, "--delay", "60", k]);
    std::thread::sleep(Duration::from_millis(300));
}

/// Number of distinct colours in the screenshot (ImageMagick), as a cheap "was drawn" check.
fn distinct_colours(png: &Path) -> usize {
    let out = Command::new("convert")
        .arg(png)
        .args(["-format", "%k", "info:"])
        .output()
        .expect("ImageMagick convert");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

#[test]
#[ignore = "needs Xvfb + xdotool + ImageMagick"]
fn starts_navigates_and_quits_with_f10() {
    let root = scratch("run");
    let home = root.join("home");
    let config = root.join("config");
    let data = root.join("data");
    let state = root.join("state");
    let files = root.join("files");
    for d in [&home, &config, &data, &state, &files] {
        std::fs::create_dir_all(d).unwrap();
    }
    for n in ["alpha.txt", "beta.txt", "gamma.txt"] {
        std::fs::write(files.join(n), n).unwrap();
    }
    std::fs::create_dir(files.join("subdir")).unwrap();

    let mut child = Command::new(BIN)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", &data)
        .env("XDG_STATE_HOME", &state)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&files)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn turtlegit");

    // The window has the class "turtlegit"; fall back to any visible window.
    let id = {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let id = xdotool(&["search", "--onlyvisible", "--class", "turtlegit"]);
            if let Some(first) = id.lines().next().filter(|s| !s.is_empty()) {
                break first.to_string();
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "app exited before showing a window"
            );
            assert!(Instant::now() < deadline, "no window within 20 s");
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    std::thread::sleep(Duration::from_millis(1500)); // first render + directory listing

    let shot = root.join("window.png");
    let st = Command::new("import")
        .args(["-window", "root"])
        .arg(&shot)
        .status()
        .expect("ImageMagick import");
    assert!(st.success());
    assert!(
        distinct_colours(&shot) > 20,
        "screenshot looks blank ({} colours)",
        distinct_colours(&shot)
    );

    // No window manager: click into the window so it receives the keys.
    xdotool(&["mousemove", "--window", &id, "300", "200", "click", "1"]);
    xdotool(&["windowfocus", &id]);
    key(&id, "Tab");
    key(&id, "Down");
    key(&id, "Up");
    assert!(
        child.try_wait().unwrap().is_none(),
        "app died on navigation keys"
    );

    key(&id, "F10");
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("app did not exit within 10 s of F10");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(status.code(), Some(0), "exit status");

    let settings = config.join("turtlegit").join("settings.toml");
    let text = std::fs::read_to_string(&settings)
        .unwrap_or_else(|e| panic!("{} not written: {e}", settings.display()));
    assert!(!text.trim().is_empty(), "settings.toml is empty");

    let _ = std::fs::remove_dir_all(&root);
}
