//! F4 Edit, "open with the default application" and the editor settings (step 1.6).
//!
//! Actions:
//! - `file.edit` (F4): open the first marked file, else the cursor file, with the
//!   editor from the settings / `$VISUAL` / `$EDITOR` / desktop default.
//! - `file.open` (Ctrl+Shift+O): open the first target with the desktop default
//!   application (`xdg-open`); directories are allowed.
//! - `settings.editor` (Ctrl+Shift+E): the "Integration" dialog: editor command, and the
//!   terminal used by the command line (+ keep it open after the command ends).
//!
//! Launch errors (no terminal for a terminal editor, program missing) are shown
//! in the status bar.

use std::io;
use std::path::{Path, PathBuf};

use slint::ComponentHandle;
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, ActionResult, Key, KeyBinding,
};
use turtlegit_core::external::{
    describe_editor, edit_check, edit_file, editor_setting_to_save, format_command,
    large_file_warning, open_default, resolve_editor, resolve_editor_from_env,
};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::settings::DEFAULT_EDIT_SIZE_LIMIT_MB;

use crate::app::AppHandle;
use crate::EditorSettingsDialog;

pub const EDIT: ActionId = ActionId("file.edit");
pub const OPEN: ActionId = ActionId("file.open");
pub const SETTINGS_EDITOR: ActionId = ActionId("settings.editor");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let list = [
        Action::new(EDIT, "Edit", {
            let app = app.clone();
            move |ctx| {
                let setting = app.settings.lock().ok().and_then(|s| s.editor.clone());
                // an administrator tab edits a copy fetched through the helper and saves it back
                if let (Some(session), Some(path)) =
                    (app.admin.session(ctx.active_pane), first_target(ctx))
                {
                    super::admin_files::edit(&app, session, path, setting);
                    return Ok(());
                }
                let Some(path) = first_target(ctx) else {
                    return report(&app, Err("Nothing to edit".into()));
                };
                // a big (or binary) file is probably an accidental F4: ask first
                let limit = app
                    .settings
                    .lock()
                    .map_or(DEFAULT_EDIT_SIZE_LIMIT_MB, |s| s.edit_size_limit_mb);
                let warning = edit_check(&path)
                    .ok()
                    .and_then(|c| large_file_warning(&name_of(&path), c, limit));
                match warning {
                    None => report(&app, launch_path(&path, setting.as_deref(), edit_file)),
                    Some(text) => {
                        let app2 = app.clone();
                        confirm("Edit a large file?", &text, "Edit anyway", move || {
                            let _ =
                                report(&app2, launch_path(&path, setting.as_deref(), edit_file));
                        })
                        .map_err(|e| ActionError::Failed(e.to_string()))
                    }
                }
            }
        })
        .with_shortcut(KeyBinding::plain(Key::F(4)))
        .enabled_when({
            let hub = app.admin.clone();
            move |ctx| {
                let target = first_target(ctx);
                if hub.is_admin(ctx.active_pane) {
                    return target.is_some();
                }
                target.is_some_and(|p| p.is_file())
            }
        }),
        Action::new(OPEN, "Open with default application", {
            let app = app.clone();
            move |ctx| report(&app, launch_open(ctx, open_default))
        })
        .with_shortcut(KeyBinding {
            key: Key::Char('o'),
            ctrl: true,
            alt: false,
            shift: true,
        })
        .enabled_when(|ctx| first_target(ctx).is_some()),
        Action::new(SETTINGS_EDITOR, "Integration…", {
            let app = app.clone();
            move |_| {
                show_editor_dialog(&app).map_err(|e| {
                    let msg = format!("Cannot open editor settings: {e}");
                    app.set_status(msg.clone());
                    ActionError::Failed(msg)
                })
            }
        })
        .with_shortcut(KeyBinding {
            key: Key::Char('e'),
            ctrl: true,
            alt: false,
            shift: true,
        }),
    ];
    for a in list {
        let id = a.id;
        if let Err(e) = actions.register(a) {
            tracing::warn!("cannot register {id}: {e}");
        }
    }
}

/// First marked item, else the cursor item.
fn first_target(ctx: &ActionContext) -> Option<PathBuf> {
    ctx.targets().into_iter().next()
}

fn name_of(p: &Path) -> String {
    p.file_name()
        .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into())
}

/// Launch with an injectable launcher. `Ok` is the status message.
#[cfg(test)]
pub fn launch_edit(
    ctx: &ActionContext,
    setting: Option<&str>,
    launcher: impl FnOnce(&Path, Option<&str>) -> io::Result<()>,
) -> Result<String, String> {
    let path = first_target(ctx).ok_or("Nothing to edit")?;
    launch_path(&path, setting, launcher)
}

/// [`launch_edit`] for a known path.
fn launch_path(
    path: &Path,
    setting: Option<&str>,
    launcher: impl FnOnce(&Path, Option<&str>) -> io::Result<()>,
) -> Result<String, String> {
    let path = path.to_path_buf();
    if path.is_dir() {
        return Err(format!("{} is a directory", name_of(&path)));
    }
    launcher(&path, setting)
        .map(|()| format!("Editing {}", name_of(&path)))
        .map_err(|e| format!("Cannot edit {}: {e}", name_of(&path)))
}

pub fn launch_open(
    ctx: &ActionContext,
    launcher: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<String, String> {
    let path = first_target(ctx).ok_or("Nothing to open")?;
    launcher(&path)
        .map(|()| format!("Opened {}", name_of(&path)))
        .map_err(|e| format!("Cannot open {}: {e}", name_of(&path)))
}

thread_local! {
    static PARKED: std::cell::RefCell<Vec<crate::GitOpConfirmDialog>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A small centred question window; `on_ok` runs when the user confirms.
fn confirm(
    heading: &str,
    text: &str,
    ok_label: &str,
    on_ok: impl Fn() + 'static,
) -> Result<(), slint::PlatformError> {
    let dlg = crate::theme::themed(crate::GitOpConfirmDialog::new())?;
    dlg.set_heading(heading.into());
    dlg.set_text(text.into());
    dlg.set_ok_label(ok_label.into());
    let weak = dlg.as_weak();
    let close = move || {
        if let Some(d) = weak.upgrade() {
            let _ = d.hide();
        }
    };
    dlg.on_cancelled({
        let close = close.clone();
        move || close()
    });
    dlg.on_accepted(move || {
        close();
        on_ok();
    });
    dlg.window()
        .on_close_requested(|| slint::CloseRequestResponse::HideWindow);
    dlg.show()?;
    PARKED.with(|p| {
        let mut p = p.borrow_mut();
        p.retain(|d| d.window().is_visible());
        p.push(dlg);
    });
    Ok(())
}

fn report(app: &AppHandle, r: Result<String, String>) -> ActionResult {
    match r {
        Ok(msg) => {
            app.set_status(msg);
            Ok(())
        }
        Err(mut msg) => {
            if msg.contains("was not found") {
                msg.push_str(" - set an editor with Ctrl+Shift+E");
            }
            app.set_status(msg.clone());
            Err(ActionError::Failed(msg))
        }
    }
}

/// Text of the "Will run" line for what the field would resolve to.
pub fn editor_info(
    field: &str,
    default_text: &str,
    visual: Option<&str>,
    editor: Option<&str>,
) -> String {
    let user = editor_setting_to_save(field, default_text);
    describe_editor(&resolve_editor(user.as_deref(), visual, editor))
}

fn env_editor(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|s| !s.trim().is_empty())
}

fn show_editor_dialog(app: &AppHandle) -> Result<(), slint::PlatformError> {
    let setting = app.settings.lock().ok().and_then(|s| s.editor.clone());
    let default_cmd = resolve_editor_from_env(None);
    let default_text = format_command(&default_cmd);
    let (visual, editor) = (env_editor("VISUAL"), env_editor("EDITOR"));
    let info = {
        let (v, e) = (visual.clone(), editor.clone());
        move |field: &str, default_text: &str| {
            editor_info(field, default_text, v.as_deref(), e.as_deref())
        }
    };

    let dlg = crate::theme::themed(EditorSettingsDialog::new())?;
    let start = format_command(&resolve_editor_from_env(setting.as_deref()));
    dlg.set_info(info(&start, &default_text).into());
    dlg.set_default_info(describe_editor(&default_cmd).into());
    dlg.set_editor(start.into());
    {
        let (term, keep) = app
            .settings
            .lock()
            .map(|s| (s.terminal.clone().unwrap_or_default(), s.terminal_keep_open))
            .unwrap_or_default();
        dlg.set_terminal(term.into());
        dlg.set_keep_open(keep);
        dlg.set_keep_attrs(
            app.settings
                .lock()
                .map(|s| s.transfer_keep_attrs)
                .unwrap_or(true),
        );
    }
    dlg.set_size_limit(
        app.settings
            .lock()
            .map_or(DEFAULT_EDIT_SIZE_LIMIT_MB, |s| s.edit_size_limit_mb)
            .to_string()
            .into(),
    );
    dlg.set_system_properties(
        app.settings
            .lock()
            .map(|s| s.system_properties)
            .unwrap_or(false),
    );
    dlg.on_system_properties_toggled({
        let (weak, app) = (dlg.as_weak(), app.clone());
        move |on| {
            let saved = match app.settings.lock() {
                Ok(mut s) => {
                    s.system_properties = on;
                    s.save().map_err(|e| e.to_string())
                }
                Err(_) => Err("settings are unavailable".to_string()),
            };
            if let (Err(e), Some(d)) = (saved, weak.upgrade()) {
                d.set_error(format!("Could not save settings: {e}").into());
            }
        }
    });
    dlg.on_keep_attrs_toggled({
        let (weak, app) = (dlg.as_weak(), app.clone());
        move |on| {
            let saved = match app.settings.lock() {
                Ok(mut s) => {
                    s.transfer_keep_attrs = on;
                    s.save().map_err(|e| e.to_string())
                }
                Err(_) => Err("settings are unavailable".to_string()),
            };
            if let (Err(e), Some(d)) = (saved, weak.upgrade()) {
                d.set_error(format!("Could not save settings: {e}").into());
            }
        }
    });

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
        let (weak, dt, info) = (dlg.as_weak(), default_text.clone(), info.clone());
        move || {
            if let Some(d) = weak.upgrade() {
                d.set_editor(dt.clone().into());
                d.set_info(info(&dt, &dt).into());
                d.set_error("".into());
            }
        }
    });
    dlg.on_cancel({
        let weak = dlg.as_weak();
        move || {
            if let Some(d) = weak.upgrade() {
                let _ = d.hide();
            }
        }
    });
    dlg.on_save({
        let (weak, app) = (dlg.as_weak(), app.clone());
        move |t| {
            let value = editor_setting_to_save(&t, &default_text);
            let (term, keep, limit) = weak
                .upgrade()
                .map(|d| {
                    (
                        d.get_terminal().to_string(),
                        d.get_keep_open(),
                        d.get_size_limit().to_string(),
                    )
                })
                .unwrap_or_default();
            let Ok(limit) = limit.trim().parse::<u64>() else {
                if let Some(d) = weak.upgrade() {
                    d.set_error(
                        "The size limit must be a whole number of MB (0 = never ask)".into(),
                    );
                }
                return;
            };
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
            let Some(d) = weak.upgrade() else { return };
            match saved {
                Ok(()) => {
                    app.set_status(match value {
                        Some(v) => format!("Editor set to {v}"),
                        None => "Editor reset to the default".to_string(),
                    });
                    let _ = d.hide();
                }
                Err(e) => d.set_error(format!("Could not save settings: {e}").into()),
            }
        }
    });
    dlg.show()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn ctx(cursor: Option<&str>, marked: &[&str]) -> ActionContext {
        ActionContext {
            cursor: cursor.map(PathBuf::from),
            marked: marked.iter().map(PathBuf::from).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn edit_prefers_first_marked_file() {
        let seen = RefCell::new(None);
        let r = launch_edit(
            &ctx(Some("/t/cur.txt"), &["/t/a.txt", "/t/b.txt"]),
            Some("kate"),
            |p, s| {
                *seen.borrow_mut() = Some((p.to_path_buf(), s.map(String::from)));
                Ok(())
            },
        );
        assert_eq!(r.unwrap(), "Editing a.txt");
        assert_eq!(
            seen.into_inner().unwrap(),
            (PathBuf::from("/t/a.txt"), Some("kate".to_string()))
        );
    }

    #[test]
    fn edit_uses_cursor_without_marks_and_reports_errors() {
        let r = launch_edit(&ctx(Some("/t/c.txt"), &[]), None, |_, _| {
            Err(io::Error::other("no terminal emulator found"))
        });
        assert_eq!(
            r.unwrap_err(),
            "Cannot edit c.txt: no terminal emulator found"
        );
        assert_eq!(
            launch_edit(&ctx(None, &[]), None, |_, _| Ok(())).unwrap_err(),
            "Nothing to edit"
        );
    }

    #[test]
    fn edit_rejects_directories() {
        let d = std::env::temp_dir();
        let c = ActionContext {
            cursor: Some(d),
            ..Default::default()
        };
        assert!(launch_edit(&c, None, |_, _| panic!("must not launch")).is_err());
    }

    #[test]
    fn open_default_launches_first_target() {
        let r = launch_open(&ctx(Some("/t/x.pdf"), &[]), |p| {
            assert_eq!(p, Path::new("/t/x.pdf"));
            Ok(())
        });
        assert_eq!(r.unwrap(), "Opened x.pdf");
        let e = launch_open(&ctx(Some("/t/x"), &[]), |_| {
            Err(io::Error::new(io::ErrorKind::NotFound, "xdg-open missing"))
        });
        assert!(e.unwrap_err().contains("xdg-open missing"));
    }

    #[test]
    fn editor_info_strings() {
        assert_eq!(
            editor_info("nano", "nano", None, Some("nano")),
            "nano  (from $EDITOR), runs in a terminal window"
        );
        assert_eq!(
            editor_info("", "nano", None, Some("nano")),
            "nano  (from $EDITOR), runs in a terminal window"
        );
        assert_eq!(
            editor_info("code -w", "nano", None, Some("nano")),
            "code -w  (from your setting)"
        );
    }
}
