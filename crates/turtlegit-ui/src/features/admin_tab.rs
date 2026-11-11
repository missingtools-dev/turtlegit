//! Administrator mode of a tab: the toggle action and its context menu entry.
//!
//! `tab.admin` (Ctrl+Shift+U) switches the active tab of the active pane to administrator mode
//! (everything in the tab then runs through the polkit-started helper, see
//! `turtlegit_core::adminmode` and `panes/admin.rs`) and back. The entries are hidden when the
//! feature cannot work (no `pkexec` / polkit policy); invoking the action then only shows a hint.

use turtlegit_core::actions::{Action, ActionId, ActionRegistry, Key, KeyBinding};
use turtlegit_core::menu::{
    ContextMenuProvider, ContextMenuRegistry, MenuContext, MenuEntry, MenuTarget,
};

use crate::adminhub::AdminHub;
use crate::app::AppHandle;

pub const TOGGLE: ActionId = ActionId("tab.admin");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, menus: &mut ContextMenuRegistry) {
    let h = app.clone();
    let action = Action::new(TOGGLE, "Administrator mode for this tab", move |_| {
        h.pane_command("admin-toggle");
        Ok(())
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('u'),
        ctrl: true,
        alt: false,
        shift: true,
    });
    if let Err(e) = actions.register(action) {
        tracing::error!("admin action not registered: {e}");
    }
    menus.add(Box::new(AdminMenu {
        hub: app.admin.clone(),
    }));
}

/// Label of the toggle entry for a tab that is (not) in administrator mode.
pub fn toggle_label(admin: bool) -> &'static str {
    if admin {
        "Leave administrator mode"
    } else {
        "Open this tab as administrator"
    }
}

struct AdminMenu {
    hub: AdminHub,
}

impl ContextMenuProvider for AdminMenu {
    fn name(&self) -> &str {
        "admin-tab"
    }

    fn priority(&self) -> i32 {
        15
    }

    fn entries(&self, ctx: &MenuContext) -> Vec<MenuEntry> {
        if !self.hub.available() || ctx.target != MenuTarget::Background {
            return Vec::new();
        }
        let admin = self.hub.is_admin(ctx.action.active_pane);
        vec![MenuEntry::item(toggle_label(admin), TOGGLE)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_follow_the_state() {
        assert_eq!(toggle_label(false), "Open this tab as administrator");
        assert_eq!(toggle_label(true), "Leave administrator mode");
    }
}
