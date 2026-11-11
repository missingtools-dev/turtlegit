//! Pane tabs: new/close/switch actions. They post pane commands to the window
//! (see `AppHandle::pane_command`; the tab list lives in `panes.rs`) and act on the
//! active pane. Ctrl+Tab / Ctrl+Shift+Tab switch tabs, plain Tab still swaps panes.

use turtlegit_core::actions::{Action, ActionId, ActionRegistry, Key, KeyBinding};
use turtlegit_core::menu::ContextMenuRegistry;

use crate::app::AppHandle;

fn add(actions: &mut ActionRegistry, action: Action) {
    if let Err(e) = actions.register(action) {
        tracing::error!("tab action not registered: {e}");
    }
}

const GOTO: [(&str, &str, &str, char); 9] = [
    ("tabs.goto-1", "Go to tab 1", "tab-goto-1", '1'),
    ("tabs.goto-2", "Go to tab 2", "tab-goto-2", '2'),
    ("tabs.goto-3", "Go to tab 3", "tab-goto-3", '3'),
    ("tabs.goto-4", "Go to tab 4", "tab-goto-4", '4'),
    ("tabs.goto-5", "Go to tab 5", "tab-goto-5", '5'),
    ("tabs.goto-6", "Go to tab 6", "tab-goto-6", '6'),
    ("tabs.goto-7", "Go to tab 7", "tab-goto-7", '7'),
    ("tabs.goto-8", "Go to tab 8", "tab-goto-8", '8'),
    ("tabs.goto-9", "Go to last tab", "tab-goto-9", '9'),
];

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let table: [(&'static str, &str, &'static str, KeyBinding); 8] = [
        (
            "tabs.new",
            "New tab",
            "tab-new",
            KeyBinding::ctrl(Key::Char('t')),
        ),
        (
            "tabs.new-up",
            "New tab",
            "tab-new",
            KeyBinding::ctrl(Key::Up),
        ),
        (
            "tabs.close",
            "Close tab",
            "tab-close",
            KeyBinding::ctrl(Key::Char('w')),
        ),
        (
            "tabs.next",
            "Next tab",
            "tab-next",
            KeyBinding::ctrl(Key::Tab),
        ),
        (
            "tabs.prev",
            "Previous tab",
            "tab-prev",
            KeyBinding {
                key: Key::Tab,
                ctrl: true,
                alt: false,
                shift: true,
            },
        ),
        (
            "tabs.move-left",
            "Move tab left",
            "tab-move-left",
            KeyBinding {
                key: Key::PageUp,
                ctrl: true,
                alt: false,
                shift: true,
            },
        ),
        (
            "tabs.move-right",
            "Move tab right",
            "tab-move-right",
            KeyBinding {
                key: Key::PageDown,
                ctrl: true,
                alt: false,
                shift: true,
            },
        ),
        (
            "tabs.open-dir",
            "Open folder in new tab",
            "tab-open-dir",
            KeyBinding::ctrl(Key::Enter),
        ),
    ];
    for (id, label, command, key) in table {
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
    for (id, label, command, digit) in GOTO {
        let app = app.clone();
        add(
            actions,
            Action::new(ActionId(id), label, move |_| {
                app.pane_command(command);
                Ok(())
            })
            .with_shortcut(KeyBinding::ctrl(Key::Char(digit))),
        );
    }
}
