//! Settings > Appearance: colour theme (system / light / dark) and the hidden-files
//! switch, which applies to both panes. Changes take effect at once and are saved
//! with the other settings on exit.

use slint::ComponentHandle;
use turtlegit_core::actions::{Action, ActionError, ActionId, ActionRegistry};
use turtlegit_core::menu::ContextMenuRegistry;

use crate::app::AppHandle;
use crate::theme;
use crate::AppearanceDialog;

pub const APPEARANCE: ActionId = ActionId("settings.appearance");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(APPEARANCE, "Appearance…", move |_| {
        show_dialog(&app).map_err(|e| {
            let msg = format!("Cannot open the appearance settings: {e}");
            app.set_status(msg.clone());
            ActionError::Failed(msg)
        })
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {APPEARANCE}: {e}");
    }
}

fn show_dialog(app: &AppHandle) -> Result<(), slint::PlatformError> {
    let dlg = theme::themed(AppearanceDialog::new())?;
    dlg.set_theme_index(i32::from(theme::mode()));
    dlg.set_show_hidden(app.window.upgrade().is_some_and(|w| w.get_hidden_shown()));

    dlg.on_theme_changed({
        let (app, weak) = (app.clone(), dlg.as_weak());
        move |index| {
            let mode = u8::try_from(index).unwrap_or(0).min(2);
            theme::set_mode(mode);
            if let Ok(mut s) = app.settings.lock() {
                s.theme = theme::mode_name(mode).to_string();
            }
            if let Some(d) = weak.upgrade() {
                theme::apply(&d);
            }
            let _ = app.window.upgrade_in_event_loop(move |w| {
                theme::apply(&w);
                let note = if mode == 0 {
                    " (restart to follow the system)"
                } else {
                    ""
                };
                w.set_status(format!("Theme: {}{note}", theme::mode_name(mode)).into());
            });
        }
    });
    dlg.on_hidden_changed({
        let app = app.clone();
        move |on| {
            if let Ok(mut s) = app.settings.lock() {
                s.show_hidden = on;
            }
            app.pane_command(if on { "hidden-on" } else { "hidden-off" });
        }
    });
    dlg.on_close_clicked({
        let weak = dlg.as_weak();
        move || {
            if let Some(d) = weak.upgrade() {
                let _ = d.hide();
            }
        }
    });
    dlg.show()
}
