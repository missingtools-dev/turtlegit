//! Test-only audit of every registered action and shortcut (step 2.14).
//!
//! Builds the real registry through [`super::register_all`] (with a detached
//! `AppHandle`; handlers are never run) and checks:
//! * nothing failed to register (duplicate id or shortcut: the features only log
//!   that, so the log is captured and any such message fails the test loudly),
//! * no shortcut uses Ctrl+Alt (AltGr is Ctrl+Alt on some platforms/layouts, and
//!   Ctrl+Alt+<letter> is taken by desktop environments: lock screen, terminal...),
//! * every shortcut survives the Slint event -> `KeyBinding` translation of
//!   `keys.rs` and is not swallowed by the file table before it reaches the registry,
//! * `docs/SHORTCUTS.md` is up to date. Regenerate with
//!   `TG_WRITE_SHORTCUTS=1 ./dev.sh test -p turtlegit-ui shortcut_table`.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use slint::Weak;
use turtlegit_core::actions::{ActionRegistry, Key, KeyBinding};
use turtlegit_core::git::status_service::GitStatusService;
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::settings::Settings;
use turtlegit_core::tasks::TaskRunner;

use crate::app::AppHandle;
use crate::keys::binding_from_text;
use crate::menuview::format_shortcut;

#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The full registry plus everything the features logged while registering.
fn full_registry() -> (ActionRegistry, String) {
    let runner = Arc::new(TaskRunner::new(1));
    let app = AppHandle::with_git_status(
        Weak::default(),
        Arc::clone(&runner),
        Arc::new(Mutex::new(Settings::default())),
        GitStatusService::new(runner),
    );
    let log = LogBuf::default();
    let sink = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || sink.clone())
        .with_ansi(false)
        .finish();
    let mut actions = ActionRegistry::new();
    let mut menus = ContextMenuRegistry::new();
    tracing::subscriber::with_default(subscriber, || {
        super::register_all(&app, &mut actions, &mut menus);
    });
    let text = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    (actions, text)
}

/// The Slint key event (text, ctrl, alt, shift) a keypress of `b` produces.
fn slint_event(b: &KeyBinding) -> (String, bool, bool, bool) {
    let text = match b.key {
        Key::F(n) => char::from_u32(0xF704 + u32::from(n) - 1)
            .unwrap()
            .to_string(),
        Key::Up => "\u{F700}".into(),
        Key::Down => "\u{F701}".into(),
        Key::Left => "\u{F702}".into(),
        Key::Right => "\u{F703}".into(),
        Key::Insert => "\u{F727}".into(),
        Key::Home => "\u{F729}".into(),
        Key::End => "\u{F72B}".into(),
        Key::PageUp => "\u{F72C}".into(),
        Key::PageDown => "\u{F72D}".into(),
        Key::Delete => "\u{7f}".into(),
        Key::Enter => "\n".into(),
        Key::Escape => "\u{1b}".into(),
        Key::Tab => "\t".into(),
        Key::Backspace => "\u{8}".into(),
        Key::Space => " ".into(),
        // Shift delivers the upper-case letter.
        Key::Char(c) if b.shift => c.to_uppercase().collect(),
        Key::Char(c) => c.to_string(),
    };
    (text, b.ctrl, b.alt, b.shift)
}

/// Mirror of the keys `ui/widgets/table.slint` consumes itself (navigation,
/// selection) without forwarding them to the action registry. Keep in sync.
fn swallowed_by_table(b: &KeyBinding) -> bool {
    match b.key {
        // Ctrl+Up opens a new tab (panes.rs key_intent forwards it)
        Key::Up => !b.alt && !(b.ctrl && !b.shift),
        Key::Down => !b.alt,
        // Ctrl+Shift+PageUp/PageDown move the tab (panes.rs key_intent forwards them)
        Key::PageUp | Key::PageDown => !(b.ctrl && b.shift),
        Key::Home | Key::End | Key::Insert | Key::Escape | Key::Backspace => true,
        // Ctrl+Tab is forwarded (tab switching); plain Tab swaps panes
        Key::Tab => !b.ctrl,
        Key::Enter => !b.alt && !b.ctrl && !b.shift,
        Key::Space => !b.ctrl,
        Key::Char('a') => b.ctrl,
        Key::Char('d') => b.ctrl && !b.shift,
        Key::Char('*' | '+' | '-') => !b.ctrl && !b.alt,
        _ => false,
    }
}

fn feature_sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/features");
    let mut files = Vec::new();
    walk(&root, &mut files);
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let rel = p.strip_prefix(&root).unwrap().display().to_string();
            (rel, std::fs::read_to_string(&p).unwrap())
        })
        .collect()
}

/// Feature file that registers `id`: the file holding the id literal, or, for the
/// shared id catalogue (`git_actions.rs`), the file that uses its constant.
fn feature_file(sources: &[(String, String)], id: &str) -> String {
    let literal = format!("\"{id}\"");
    let Some((home, src)) = sources
        .iter()
        .find(|(f, s)| s.contains(&literal) && f != "mod.rs" && !f.ends_with("shortcut_table.rs"))
    else {
        return "?".into();
    };
    if home != "git_actions.rs" {
        return home.clone();
    }
    let name = src
        .lines()
        .find(|l| l.contains(&literal))
        .and_then(|l| l.strip_prefix("pub const "))
        .and_then(|l| l.split(':').next())
        .unwrap_or("");
    sources
        .iter()
        .find(|(f, s)| f != "git_actions.rs" && s.contains(&format!("Action::new(ids::{name},")))
        .map_or_else(|| home.clone(), |(f, _)| f.clone())
}

fn render_table(actions: &ActionRegistry) -> String {
    let sources = feature_sources();
    let mut out = String::from(
        "# Keyboard shortcuts\n\n\
         Generated from the action registry by the test `features::shortcut_table`\n\
         (`TG_WRITE_SHORTCUTS=1 ./dev.sh test -p turtlegit-ui shortcut_table` rewrites it).\n\
         Do not edit by hand.\n\n\
         | Shortcut | Action id | Label | Feature file |\n|---|---|---|---|\n",
    );
    let mut rows: Vec<_> = actions.iter().collect();
    rows.sort_by_key(|a| (a.shortcut.is_none(), a.id.0));
    for a in rows {
        let sc = a
            .shortcut
            .as_ref()
            .map_or_else(|| "-".to_string(), format_shortcut);
        out.push_str(&format!(
            "| {sc} | `{}` | {} | `features/{}` |\n",
            a.id,
            a.label.replace('|', "/"),
            feature_file(&sources, a.id.0)
        ));
    }
    out.push_str(
        "\n## Rules\n\n\
         * No shortcut uses Ctrl+Alt: AltGr is reported as Ctrl+Alt on some layouts and\n\
           desktop environments own Ctrl+Alt+<letter> (lock screen, terminal, workspaces).\n\
           Git actions use Ctrl+Shift+<letter> (Ctrl+K for commit).\n\
         * Shortcuts are only dispatched while the file table has focus; dialogs and text\n\
           fields (path bar, rename, select prompt) never trigger them.\n\
         * Table navigation keys (arrows, PgUp/PgDn, Home/End, Ins, Space, Tab, Backspace,\n\
           Enter, Ctrl+A, Ctrl+D, `*`, `+`, `-`) are reserved for the table.\n",
    );
    out
}

#[test]
fn registry_is_clean_and_shortcuts_are_reachable() {
    let (actions, log) = full_registry();
    assert!(
        !log.contains("register"),
        "registration problems (duplicate id or shortcut?):\n{log}"
    );
    assert!(actions.iter().count() > 30, "suspiciously few actions");

    let mut seen: HashMap<KeyBinding, &str> = HashMap::new();
    let mut problems = Vec::new();
    for a in actions.iter() {
        let Some(sc) = a.shortcut else { continue };
        let name = format_shortcut(&sc);
        if let Some(other) = seen.insert(sc, a.id.0) {
            problems.push(format!("DUPLICATE {name}: `{other}` and `{}`", a.id));
        }
        if sc.ctrl && sc.alt {
            problems.push(format!("`{}` uses {name}: Ctrl+Alt is forbidden", a.id));
        }
        let (text, ctrl, alt, shift) = slint_event(&sc);
        if binding_from_text(&text, ctrl, alt, shift) != Some(sc) {
            problems.push(format!(
                "`{}` {name}: key event is not translated back",
                a.id
            ));
        }
        if swallowed_by_table(&sc) {
            problems.push(format!("`{}` {name}: swallowed by the file table", a.id));
        }
        if actions.find_by_key(&sc).map(|f| f.id) != Some(a.id) {
            problems.push(format!(
                "`{}` {name}: lookup by key finds another action",
                a.id
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "shortcut problems:\n{}",
        problems.join("\n")
    );

    // The F-key bar's classic assignments must exist.
    for n in [3, 4, 5, 6, 7, 8, 10] {
        assert!(
            actions.find_by_key(&KeyBinding::plain(Key::F(n))).is_some(),
            "F{n} is not bound"
        );
    }
}

#[test]
fn shortcuts_doc_is_up_to_date() {
    let (actions, _) = full_registry();
    let generated = render_table(&actions);
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/SHORTCUTS.md");
    if std::env::var_os("TG_WRITE_SHORTCUTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &generated).unwrap();
        return;
    }
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        current == generated,
        "docs/SHORTCUTS.md is stale; regenerate with\n  TG_WRITE_SHORTCUTS=1 ./dev.sh test -p turtlegit-ui shortcut_table"
    );
}
