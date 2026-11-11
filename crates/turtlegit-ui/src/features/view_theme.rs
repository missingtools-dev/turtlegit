//! `view.theme` (Ctrl+Shift+Y): cycle the colour theme system -> light -> dark.
//! Applies to the main window immediately and to every window opened afterwards;
//! the choice is persisted in the settings (`theme`). `TURTLEGIT_THEME` overrides it.

use turtlegit_core::actions::{Action, ActionId, ActionRegistry, Key, KeyBinding};
use turtlegit_core::menu::ContextMenuRegistry;

use crate::app::AppHandle;
use crate::theme;

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ActionId("view.theme"), "Toggle theme", move |_| {
        let next = theme::next_mode(theme::mode());
        theme::set_mode(next);
        if let Ok(mut s) = app.settings.lock() {
            s.theme = theme::mode_name(next).to_string();
        }
        let _ = app.window.upgrade_in_event_loop(move |w| {
            theme::apply(&w);
            let note = if next == 0 {
                " (restart to follow the system)"
            } else {
                ""
            };
            w.set_status(format!("Theme: {}{note}", theme::mode_name(next)).into());
        });
        Ok(())
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('y'),
        ctrl: true,
        alt: false,
        shift: true,
    });
    if let Err(e) = actions.register(action) {
        tracing::error!("view.theme not registered: {e}");
    }
}
