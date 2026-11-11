//! `git.overlays`: switch the git status overlays of the panes on or off
//! (Ctrl+Alt+O). The state lives in `Settings::git_overlays`; the pane controller
//! does the work (`panes.rs`, command `git-overlays`).

use turtlegit_core::actions::{Action, ActionId, ActionRegistry, Key, KeyBinding};
use turtlegit_core::menu::ContextMenuRegistry;

use crate::app::AppHandle;

pub const OVERLAYS: ActionId = ActionId("git.overlays");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(OVERLAYS, "Toggle git status overlays", move |_| {
        app.toggle_git_overlays();
        Ok(())
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('v'),
        ctrl: true,
        alt: false,
        shift: true,
    });
    if let Err(e) = actions.register(action) {
        tracing::error!("git.overlays not registered: {e}");
    }
}
