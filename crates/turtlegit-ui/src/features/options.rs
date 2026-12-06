//! Settings > Options: one tabbed window (Integrations, File operations, Appearance, Archives)
//! that replaces the separate Integration, Appearance and Archive tools dialogs.
//!
//! The old actions stay registered and open this window on their tab: `settings.editor`
//! (Ctrl+Shift+E) -> Integrations, `settings.appearance` -> Appearance, `settings.archives`
//! -> Archives. Check boxes and the Appearance tab apply at once; Save keeps the text fields
//! (editor, terminal, size limit, archive tool paths).

use std::rc::Rc;

use slint::ComponentHandle;
use turtlegit_core::actions::{Action, ActionError, ActionId, ActionRegistry};
use turtlegit_core::archive::{tools_report, ToolPaths, Tools};
use turtlegit_core::external::{
    describe_editor, editor_setting_to_save, format_command, resolve_editor_from_env,
};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::settings::DEFAULT_EDIT_SIZE_LIMIT_MB;

use crate::app::AppHandle;
use crate::features::edit::{editor_info, env_editor};
use crate::theme;
use crate::OptionsDialog;

pub const OPTIONS: ActionId = ActionId("settings.options");

pub const TAB_INTEGRATIONS: i32 = 0;
pub const TAB_FILE_OPERATIONS: i32 = 1;
pub const TAB_APPEARANCE: i32 = 2;
pub const TAB_ARCHIVES: i32 = 3;

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let a = app.clone();
    let action = Action::new(OPTIONS, "Options...", move |_| {
        open_action(&a, TAB_INTEGRATIONS)
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {OPTIONS}: {e}");
    }
}

/// Open the window on `tab`, reporting a failure in the status bar.
pub fn open_action(app: &AppHandle, tab: i32) -> Result<(), ActionError> {
    open(app, tab).map_err(|e| {
        let msg = format!("Cannot open the options: {e}");
        app.set_status(msg.clone());
        ActionError::Failed(msg)
    })
}

fn save_flag(
    app: &AppHandle,
    weak: &slint::Weak<OptionsDialog>,
    apply: impl FnOnce(&mut turtlegit_core::settings::Settings),
) {
    let saved = match app.settings.lock() {
        Ok(mut s) => {
            apply(&mut s);
            s.save().map_err(|e| e.to_string())
        }
        Err(_) => Err("settings are unavailable".to_string()),
    };
    if let (Err(e), Some(d)) = (saved, weak.upgrade()) {
        d.set_error(format!("Could not save settings: {e}").into());
    }
}

pub fn open(app: &AppHandle, tab: i32) -> Result<(), slint::PlatformError> {
    let dlg = theme::themed(OptionsDialog::new())?;
    dlg.set_tab(tab);

    // ---- Integrations
    let setting = app.settings.lock().ok().and_then(|s| s.editor.clone());
    let default_cmd = resolve_editor_from_env(None);
    let default_text = format_command(&default_cmd);
    let (visual, editor) = (env_editor("VISUAL"), env_editor("EDITOR"));
    let info = {
        let (v, e) = (visual, editor);
        move |field: &str, default_text: &str| {
            editor_info(field, default_text, v.as_deref(), e.as_deref())
        }
    };
    let start = format_command(&resolve_editor_from_env(setting.as_deref()));
    dlg.set_info(info(&start, &default_text).into());
    dlg.set_default_info(describe_editor(&default_cmd).into());
    dlg.set_editor(start.into());
    {
        let s = app.settings.lock().ok();
        let get = |f: &dyn Fn(&turtlegit_core::settings::Settings) -> bool, d: bool| {
            s.as_ref().map_or(d, |s| f(s))
        };
        dlg.set_terminal(
            s.as_ref()
                .and_then(|s| s.terminal.clone())
                .unwrap_or_default()
                .into(),
        );
        dlg.set_keep_open(get(&|s| s.terminal_keep_open, false));
        dlg.set_system_properties(get(&|s| s.system_properties, false));
        dlg.set_keep_attrs(get(&|s| s.transfer_keep_attrs, true));
        dlg.set_size_limit(
            s.as_ref()
                .map_or(DEFAULT_EDIT_SIZE_LIMIT_MB, |s| s.edit_size_limit_mb)
                .to_string()
                .into(),
        );
        dlg.set_sevenz_path(
            s.as_ref()
                .map(|s| s.archive_7z.clone())
                .unwrap_or_default()
                .into(),
        );
        dlg.set_unrar_path(
            s.as_ref()
                .map(|s| s.archive_unrar.clone())
                .unwrap_or_default()
                .into(),
        );
    }
    dlg.on_edited({
        let (weak, dt, info) = (dlg.as_weak(), default_text.clone(), info.clone());
        move |t| {
            if let Some(d) = weak.upgrade() {
                d.set_info(info(&t, &dt).into());
                d.set_error("".into());
            }
        }
    });
    dlg.on_reset({
        let (weak, dt, info) = (dlg.as_weak(), default_text.clone(), info);
        move || {
            if let Some(d) = weak.upgrade() {
                d.set_editor(dt.clone().into());
                d.set_info(info(&dt, &dt).into());
                d.set_error("".into());
            }
        }
    });
    dlg.on_system_properties_toggled({
        let (weak, app) = (dlg.as_weak(), app.clone());
        move |on| save_flag(&app, &weak, |s| s.system_properties = on)
    });
    dlg.on_keep_attrs_toggled({
        let (weak, app) = (dlg.as_weak(), app.clone());
        move |on| save_flag(&app, &weak, |s| s.transfer_keep_attrs = on)
    });

    // ---- Appearance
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

    // ---- Archives: detect with the typed paths and remember them
    let check = {
        let (weak, app) = (dlg.as_weak(), app.clone());
        Rc::new(move || {
            let Some(d) = weak.upgrade() else { return };
            let paths = ToolPaths {
                sevenz: d.get_sevenz_path().trim().to_string(),
                unrar: d.get_unrar_path().trim().to_string(),
            };
            d.set_report(tools_report(&Tools::detect(&paths)).into());
            if let Ok(mut s) = app.settings.lock() {
                s.archive_7z = paths.sevenz;
                s.archive_unrar = paths.unrar;
            }
        })
    };
    check();
    dlg.on_check({
        let check = Rc::clone(&check);
        move || check()
    });

    // ---- Save / Cancel
    dlg.on_cancel({
        let (weak, check) = (dlg.as_weak(), Rc::clone(&check));
        move || {
            // tool paths are remembered as soon as they were checked, like before
            check();
            if let Some(d) = weak.upgrade() {
                let _ = d.hide();
            }
        }
    });
    dlg.on_save({
        let (weak, app, check) = (dlg.as_weak(), app.clone(), check);
        move || {
            let Some(d) = weak.upgrade() else { return };
            let value = editor_setting_to_save(&d.get_editor(), &default_text);
            let term = d.get_terminal().to_string();
            let keep = d.get_keep_open();
            let Ok(limit) = d.get_size_limit().trim().parse::<u64>() else {
                d.set_tab(TAB_FILE_OPERATIONS);
                d.set_error("The size limit must be a whole number of MB (0 = never ask)".into());
                return;
            };
            check();
            let saved = match app.settings.lock() {
                Ok(mut s) => {
                    s.editor = value.clone();
                    s.terminal = Some(term.trim().to_string()).filter(|t| !t.is_empty());
                    s.terminal_keep_open = keep;
                    s.edit_size_limit_mb = limit;
                    s.save().map_err(|e| e.to_string())
                }
                Err(_) => Err("settings are unavailable".to_string()),
            };
            match saved {
                Ok(()) => {
                    app.set_status(match value {
                        Some(v) => format!("Options saved (editor: {v})"),
                        None => "Options saved (editor: default)".to_string(),
                    });
                    let _ = d.hide();
                }
                Err(e) => d.set_error(format!("Could not save settings: {e}").into()),
            }
        }
    });
    dlg.window().on_close_requested({
        let weak = dlg.as_weak();
        move || {
            if let Some(d) = weak.upgrade() {
                d.invoke_check();
            }
            slint::CloseRequestResponse::HideWindow
        }
    });
    dlg.show()
}
