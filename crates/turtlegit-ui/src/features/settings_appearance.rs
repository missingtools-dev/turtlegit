//! Settings > Appearance: the colour theme and hidden-files switch now live on the
//! Appearance tab of the Options window (`options.rs`); this action opens it there.

use turtlegit_core::actions::{Action, ActionId, ActionRegistry};
use turtlegit_core::menu::ContextMenuRegistry;

use crate::app::AppHandle;
use crate::features::options::{open_action, TAB_APPEARANCE};

pub const APPEARANCE: ActionId = ActionId("settings.appearance");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(APPEARANCE, "Appearance...", move |_| {
        open_action(&app, TAB_APPEARANCE)
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {APPEARANCE}: {e}");
    }
}
