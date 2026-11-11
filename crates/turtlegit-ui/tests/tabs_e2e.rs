//! Pane tabs end to end under Xvfb: middle click on the "/" location button, Ctrl+T, Ctrl+W,
//! Ctrl+Tab, then F10; the saved settings must hold the expected tabs.
//!
//! ```text
//! ./dev.sh xvfb 'cargo test -p turtlegit-ui --test tabs_e2e -- --ignored'
//! ```

use std::path::PathBuf;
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

fn key(window: &str, k: &str) {
    xdotool(&["key", "--window", window, "--delay", "60", k]);
    std::thread::sleep(Duration::from_millis(400));
}

#[test]
#[ignore = "needs Xvfb + xdotool"]
fn tabs_open_close_switch_and_persist() {
    let root: PathBuf = std::env::temp_dir().join(format!("turtlegit-tabs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let files = root.join("files");
    let config = root.join("config");
    for d in [&files, &config, &root.join("home")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::create_dir_all(config.join("turtlegit")).unwrap();
    std::fs::write(
        config.join("turtlegit/settings.toml"),
        format!(
            "left_path = \"{0}\"\nright_path = \"{0}\"\n",
            files.display()
        ),
    )
    .unwrap();

    let mut child = Command::new(BIN)
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn turtlegit");
    let id = {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let id = xdotool(&["search", "--onlyvisible", "--class", "turtlegit"]);
            if let Some(first) = id.lines().next().filter(|s| !s.is_empty()) {
                break first.to_string();
            }
            assert!(Instant::now() < deadline, "no window within 20 s");
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    std::thread::sleep(Duration::from_millis(1500));
    xdotool(&["windowfocus", &id]);

    // middle click on "/" (first location button of the left pane): new tab showing "/"
    xdotool(&["mousemove", "--window", &id, "17", "40", "click", "2"]);
    std::thread::sleep(Duration::from_millis(500));
    key(&id, "ctrl+t");
    key(&id, "ctrl+w");
    key(&id, "ctrl+Tab");
    key(&id, "ctrl+w"); // closes the first tab (active after wrap)
    key(&id, "ctrl+t");
    key(&id, "ctrl+shift+Tab");
    key(&id, "F10");

    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "no exit after F10");
        std::thread::sleep(Duration::from_millis(100));
    }
    let text = std::fs::read_to_string(config.join("turtlegit/settings.toml")).unwrap();
    let (left, right) = text.split_once("[right_tabs]").expect("right_tabs saved");
    let left = left.split_once("[left_tabs]").expect("left_tabs saved").1;
    // [files, "/"] -> +t [files, "/", "/"] -> -w [files, "/"] -> ctrl+Tab/ctrl+w drops files
    // -> ["/"] -> +t ["/", "/"], ctrl+shift+Tab wraps to the first
    assert_eq!(left.matches("[[left_tabs.tabs]]").count(), 2, "{text}");
    assert_eq!(left.matches("path = \"/\"").count(), 2, "{text}");
    assert!(left.contains("active = 0"), "{text}");
    assert_eq!(right.matches("[[right_tabs.tabs]]").count(), 1, "{text}");
    let _ = std::fs::remove_dir_all(&root);
}

struct Session {
    child: std::process::Child,
    id: String,
    root: PathBuf,
    config: PathBuf,
}

/// Start the app with `settings` (a settings.toml body) in a scratch environment.
fn launch(tag: &str, settings: &str) -> Session {
    let root: PathBuf =
        std::env::temp_dir().join(format!("turtlegit-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let config = root.join("config");
    std::fs::create_dir_all(config.join("turtlegit")).unwrap();
    std::fs::create_dir_all(root.join("home")).unwrap();
    for d in ["a", "b", "c"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    let body = settings.replace("@ROOT@", &root.display().to_string());
    std::fs::write(config.join("turtlegit/settings.toml"), body).unwrap();
    let child = Command::new(BIN)
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn turtlegit");
    let deadline = Instant::now() + Duration::from_secs(20);
    let id = loop {
        let id = xdotool(&["search", "--onlyvisible", "--class", "turtlegit"]);
        if let Some(first) = id.lines().next().filter(|s| !s.is_empty()) {
            break first.to_string();
        }
        assert!(Instant::now() < deadline, "no window within 20 s");
        std::thread::sleep(Duration::from_millis(200));
    };
    std::thread::sleep(Duration::from_millis(1500));
    xdotool(&["windowfocus", &id]);
    Session {
        child,
        id,
        root,
        config,
    }
}

impl Session {
    /// F10 and the saved settings text.
    fn quit(mut self) -> String {
        key(&self.id, "F10");
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "no exit after F10");
            std::thread::sleep(Duration::from_millis(100));
        }
        let text = std::fs::read_to_string(self.config.join("turtlegit/settings.toml")).unwrap();
        let _ = std::fs::remove_dir_all(&self.root);
        text
    }
}

const THREE_TABS: &str = "left_path = \"@ROOT@/a\"\nright_path = \"@ROOT@/a\"\n\
[left_tabs]\nactive = 0\n\
[[left_tabs.tabs]]\npath = \"@ROOT@/a\"\n\
[[left_tabs.tabs]]\npath = \"@ROOT@/b\"\n\
[[left_tabs.tabs]]\npath = \"@ROOT@/c\"\n";

/// Order of the saved tab folders (last path component) and the saved active index.
fn saved_left(text: &str) -> (Vec<String>, String) {
    let left = text.split_once("[left_tabs]").expect("left_tabs").1;
    let left = left.split_once("[right_tabs]").map_or(left, |x| x.0);
    let names = left
        .lines()
        .filter_map(|l| l.strip_prefix("path = \""))
        .map(|p| {
            p.trim_end_matches('"')
                .rsplit('/')
                .next()
                .unwrap()
                .to_string()
        })
        .collect();
    let active = left
        .lines()
        .find(|l| l.starts_with("active ="))
        .unwrap_or("")
        .to_string();
    (names, active)
}

#[test]
#[ignore = "needs Xvfb + xdotool"]
fn tabs_reorder_with_keyboard_persists() {
    let s = launch("tabs-kbd", THREE_TABS);
    // [a b c], a active: Ctrl+Shift+PageDown twice -> [b c a], a active (index 2)
    key(&s.id, "ctrl+shift+Next");
    key(&s.id, "ctrl+shift+Next");
    key(&s.id, "ctrl+shift+Next"); // already last: no change
                                   // Ctrl+Shift+PageUp once -> [b a c], a active (index 1)
    key(&s.id, "ctrl+shift+Prior");
    let text = s.quit();
    let (names, active) = saved_left(&text);
    assert_eq!(names, ["b", "a", "c"], "{text}");
    assert_eq!(active, "active = 1", "{text}");
}

#[test]
#[ignore = "needs Xvfb + xdotool"]
fn tabs_reorder_with_mouse_drag_and_click_activates() {
    let s = launch("tabs-drag", THREE_TABS);
    // Tab row of the left pane: y = 65 in the 1100x700 window at the origin (no window manager).
    let tab_y = std::env::var("TG_TAB_Y").unwrap_or_else(|_| "65".into());
    let y = tab_y.as_str();
    // a plain click on the second tab only activates it
    xdotool(&["mousemove", "--window", &s.id, "110", y, "click", "1"]);
    std::thread::sleep(Duration::from_millis(400));
    // drag the second tab (b) onto the first one (a): [b a c], b stays active
    xdotool(&["mousemove", "--window", &s.id, "110", y, "mousedown", "1"]);
    for x in ["100", "85", "70", "50", "30"] {
        xdotool(&["mousemove", "--window", &s.id, x, y]);
        std::thread::sleep(Duration::from_millis(80));
    }
    xdotool(&["mouseup", "1"]);
    std::thread::sleep(Duration::from_millis(400));
    let text = s.quit();
    let (names, active) = saved_left(&text);
    assert_eq!(names, ["b", "a", "c"], "{text}");
    assert_eq!(active, "active = 0", "{text}");
}

/// Level tab rows: screenshots of the three cases in both themes into `TG_SHOTS_DIR`
/// (skipped when unset); inspect them by eye, nothing is asserted about pixels.
#[test]
#[ignore = "needs Xvfb + xdotool + ImageMagick"]
fn tabs_level_rows_screenshots() {
    let Ok(dir) = std::env::var("TG_SHOTS_DIR") else {
        return;
    };
    let two = |side: &str| {
        format!(
            "[{side}_tabs]\nactive = 0\n[[{side}_tabs.tabs]]\npath = \"@ROOT@/a\"\n\
             [[{side}_tabs.tabs]]\npath = \"@ROOT@/b\"\n"
        )
    };
    for theme in ["light", "dark"] {
        for (case, extra) in [
            ("none", String::new()),
            ("left", two("left")),
            ("right", two("right")),
        ] {
            let body = format!(
                "theme = \"{theme}\"\nleft_path = \"@ROOT@/a\"\nright_path = \"@ROOT@/a\"\n{extra}"
            );
            let s = launch(&format!("shot-{theme}-{case}"), &body);
            Command::new("import")
                .args(["-window", "root", &format!("{dir}/{theme}-{case}.png")])
                .status()
                .expect("ImageMagick import");
            s.quit();
        }
    }
}
