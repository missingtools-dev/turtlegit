//! Built-in pane-level actions: quit, refresh, hidden files, path bar, history,
//! parent, swap panes. They post pane commands to the window (see
//! `AppHandle::pane_command`), so the handlers stay `Send + Sync`.

use turtlegit_core::actions::{Action, ActionId, ActionRegistry, Key, KeyBinding};
use turtlegit_core::menu::ContextMenuRegistry;

use crate::app::AppHandle;

fn add(actions: &mut ActionRegistry, action: Action) {
    if let Err(e) = actions.register(action) {
        tracing::error!("builtin action not registered: {e}");
    }
}

fn pane_action(
    app: &AppHandle,
    actions: &mut ActionRegistry,
    (id, label, command): (&'static str, &str, &'static str),
    key: KeyBinding,
) {
    let app = app.clone();
    add(
        actions,
        Action::new(ActionId(id), label, move |_| {
            app.pane_command(command);
            Ok(())
        })
        .with_shortcut(key),
    );
}

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let quit = app.clone();
    add(
        actions,
        Action::new(ActionId("app.quit"), "Quit", move |_| {
            quit.quit();
            Ok(())
        })
        .with_shortcut(KeyBinding::plain(Key::F(10))),
    );
    // Bring back a copy / move status window that was sent to the background.
    add(
        actions,
        Action::new(
            ActionId("file.show-progress"),
            "Show copy/move progress",
            |_| {
                super::fileops::show_running_window();
                Ok(())
            },
        )
        .with_shortcut(KeyBinding {
            key: Key::Char('w'),
            ctrl: true,
            alt: false,
            shift: true,
        }),
    );
    let menu = app.clone();
    add(
        actions,
        Action::new(ActionId("app.menu"), "Commands", move |_| {
            menu.pane_command("main-menu");
            Ok(())
        })
        .with_shortcut(KeyBinding::plain(Key::F(9))),
    );
    // Menu-only commands (the keys + - Ctrl+A etc. are handled by the table itself).
    for (id, label, command) in [
        ("mark.select-group", "Select group", "select-group"),
        ("mark.unselect-group", "Unselect group", "unselect-group"),
        ("mark.select-all", "Select all", "select-all"),
        ("mark.unselect-all", "Unselect all", "unselect-all"),
        ("mark.invert", "Invert selection", "invert"),
        (
            "file.compare-marked",
            "Compare files by content",
            "compare-marked",
        ),
        (
            "mark.copy-names",
            "Copy selected names to clipboard",
            "copy-names",
        ),
        (
            "mark.copy-paths",
            "Copy selected names with path to clipboard",
            "copy-paths",
        ),
    ] {
        let app = app.clone();
        add(
            actions,
            Action::new(ActionId(id), label, move |_| {
                app.pane_command(command);
                Ok(())
            }),
        );
    }
    let focus = app.clone();
    add(
        actions,
        Action::new(ActionId("app.focus-command"), "Command line", move |_| {
            focus.pane_command("focus-command");
            Ok(())
        })
        .with_shortcut(KeyBinding::ctrl(Key::Char(';'))),
    );
    let ctrl = |ch| KeyBinding::ctrl(Key::Char(ch));
    let table = [
        (("pane.refresh", "Refresh", "refresh"), ctrl('r')),
        (
            (
                "pane.toggle-hidden",
                "Show/hide hidden files",
                "toggle-hidden",
            ),
            ctrl('h'),
        ),
        (("pane.edit-path", "Edit path", "edit-path"), ctrl('l')),
        (("pane.back", "Back", "back"), KeyBinding::alt(Key::Left)),
        (
            ("pane.forward", "Forward", "forward"),
            KeyBinding::alt(Key::Right),
        ),
        (
            ("pane.parent", "Parent folder", "parent"),
            KeyBinding::alt(Key::Up),
        ),
        (("pane.swap", "Swap panes", "swap"), ctrl('u')),
        (
            (
                "pane.push-right",
                "Show folder in the right pane",
                "push-right",
            ),
            KeyBinding::ctrl(Key::Right),
        ),
        (
            (
                "pane.push-left",
                "Show folder in the left pane",
                "push-left",
            ),
            KeyBinding::ctrl(Key::Left),
        ),
        (
            (
                "pane.mirror",
                "Open this folder in the other pane",
                "mirror",
            ),
            ctrl('o'),
        ),
    ];
    for (names, key) in table {
        pane_action(app, actions, names, key);
    }
}
