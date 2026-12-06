//! The prompt dialogs in front of an operation: copy/move destination, delete
//! confirmation, new folder / new file name. They validate with the pure helpers
//! in `turtlegit_core::opsupport` and hand the confirmed work to `run`.

use std::path::{Path, PathBuf};

use slint::ComponentHandle;
use turtlegit_core::actions::{ActionContext, ActionError, ActionResult, PaneSide};
use turtlegit_core::admin::AdminSession;
use turtlegit_core::adminmode::{
    delete_admin_heading, describe_admin_error, make_dir_nested_via, owner_for_new, probe_via,
    DELETE_ADMIN_CAPTION,
};
use turtlegit_core::fileops::{self, DeleteMode};
use turtlegit_core::navigation::home_dir;
use turtlegit_core::opsupport::{
    local_probe, make_dir_nested, names_preview, plural, rename_select_end,
    resolve_transfer_target_with, OpKind,
};

use super::keep::{close_modal, close_modal_on_wm_close, keep, modal_open, set_modal};
use super::run;
use crate::adminhub::{Retry, RetryOp};
use crate::app::AppHandle;
use crate::{DeleteDialog, NameDialog, TransferDialog};

fn failed(e: impl ToString) -> ActionError {
    ActionError::Failed(e.to_string())
}

fn busy() -> ActionResult {
    Err(ActionError::Failed(
        "Finish the open dialog first".to_owned(),
    ))
}

/// `"a.txt"` for one item, `3 items` for several.
pub fn describe_targets(paths: &[PathBuf]) -> String {
    match paths {
        [one] => format!(
            "\"{}\"",
            one.file_name().map_or_else(
                || one.display().to_string(),
                |n| n.to_string_lossy().into_owned()
            )
        ),
        many => plural(many.len(), "item"),
    }
}

pub fn file_names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| {
            p.file_name()
                .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into())
        })
        .collect()
}

// ------------------------------------------------------------ copy / move --

/// The saved default of "Keep owner and permissions" (true when the settings are unavailable).
fn keep_attrs_default(app: &AppHandle) -> bool {
    app.settings
        .lock()
        .map(|s| s.transfer_keep_attrs)
        .unwrap_or(true)
}

pub fn open_transfer(app: &AppHandle, ctx: &ActionContext, kind: OpKind) -> ActionResult {
    open_transfer_with(app, ctx, kind, true)
}

/// The same dialog as F5/F6. `unmark`: clear the active pane's marks once the transfer starts
/// (false for a drag of a single unmarked row, or a drop from another application).
pub fn open_transfer_with(
    app: &AppHandle,
    ctx: &ActionContext,
    kind: OpKind,
    unmark: bool,
) -> ActionResult {
    if modal_open() {
        return busy();
    }
    if let Some(msg) = run::refuse_if_running() {
        return Err(ActionError::Failed(msg));
    }
    let sources = ctx.targets();
    let verb = if kind == OpKind::Copy { "Copy" } else { "Move" };
    let dlg = crate::theme::themed(TransferDialog::new()).map_err(failed)?;
    dlg.set_caption(verb.into());
    let hint = if sources.len() == 1 {
        " (folder, or a path with a new name)"
    } else {
        ""
    };
    dlg.set_heading(format!("{verb} {} to{hint}:", describe_targets(&sources)).into());
    dlg.set_ok_label(verb.into());
    dlg.set_keep_attrs(keep_attrs_default(app));
    dlg.set_text(ctx.other_cwd.to_string_lossy().as_ref().into());

    let id = keep(dlg.clone_strong());
    set_modal(true);
    close_modal_on_wm_close(&dlg, id);
    let weak = dlg.as_weak();
    let (app, cwd, side) = (app.clone(), ctx.cwd.clone(), ctx.active_pane);
    // a transfer that starts or ends in an administrator tab checks the destination with the helper
    let session = app.admin.transfer_session(side);
    // the destination is checked where it is: on the server when the other pane shows one
    let dest_ep = app
        .sftp
        .involves_remote(side)
        .then(|| app.sftp.ep(side.other()));
    dlg.on_accepted({
        let weak = weak.clone();
        move |text| match resolve_transfer_target_with(
            &text,
            &cwd,
            home_dir().as_deref(),
            sources.len(),
            &|p: &Path| match (&dest_ep, &session) {
                (Some(ep), _) => ep.probe(p),
                (None, Some(s)) => probe_via(s, p),
                (None, None) => local_probe(p),
            },
        ) {
            Ok(target) => {
                let keep_attrs = weak.upgrade().is_none_or(|d| d.get_keep_attrs());
                close_modal(&weak, id);
                if unmark {
                    app.pane_command("unmark");
                }
                run::start_transfer(
                    &app,
                    kind,
                    sources.clone(),
                    target.dir,
                    target.new_name,
                    side,
                    keep_attrs,
                );
            }
            Err(e) => {
                if let Some(d) = weak.upgrade() {
                    d.set_error(e.to_string().into());
                }
            }
        }
    });
    dlg.on_cancelled(move || close_modal(&weak, id));
    dlg.show().map_err(failed)?;
    // The text is set after construction, so the selection made in `init` was empty.
    dlg.invoke_focus_field();
    Ok(())
}

/// Ctrl+V: copy (or, after a cut, move) the clipboard items into the active folder, no prompt. Items that no longer
/// exist are dropped; pasting into the folder they came from makes `Copy (N) - name`.
pub fn paste(
    app: &AppHandle,
    ctx: &ActionContext,
    items: Vec<PathBuf>,
    mode: super::PasteMode,
) -> ActionResult {
    if modal_open() {
        return busy();
    }
    if let Some(msg) = run::refuse_if_running() {
        return Err(ActionError::Failed(msg));
    }
    // protected items cannot be checked from here; the helper reports what is missing
    let via_helper = app.admin.transfer_session(ctx.active_pane).is_some();
    let existing: Vec<PathBuf> = items
        .into_iter()
        .filter(|p| via_helper || std::fs::symlink_metadata(p).is_ok())
        .collect();
    if existing.is_empty() {
        return Err(ActionError::Failed(
            "The copied items no longer exist".to_owned(),
        ));
    }
    use super::PasteMode;
    match mode {
        PasteMode::OwnCopy => run::start_paste(
            app,
            existing,
            ctx.cwd.clone(),
            ctx.active_pane,
            keep_attrs_default(app),
        ),
        PasteMode::ForeignCopy | PasteMode::Move => {
            let kind = if mode == PasteMode::Move {
                OpKind::Move
            } else {
                OpKind::Copy
            };
            run::start_transfer(
                app,
                kind,
                existing,
                ctx.cwd.clone(),
                None,
                ctx.active_pane,
                keep_attrs_default(app),
            );
        }
    }
    Ok(())
}

// ----------------------------------------------------------------- delete --

pub fn open_delete(app: &AppHandle, ctx: &ActionContext, permanent: bool) -> ActionResult {
    if modal_open() {
        return busy();
    }
    if let Some(msg) = run::refuse_if_running() {
        return Err(ActionError::Failed(msg));
    }
    let paths = ctx.targets();
    let dlg = crate::theme::themed(DeleteDialog::new()).map_err(failed)?;
    dlg.set_names(names_preview(&file_names(&paths), 8).into());
    if app.sftp.is_remote(ctx.active_pane) {
        dlg.set_caption("Delete on the server".into());
        dlg.set_heading(
            format!(
                "Delete {} permanently from the server? There is no trash and no undo.",
                describe_targets(&paths)
            )
            .into(),
        );
        dlg.set_show_checkbox(false);
        dlg.set_permanent(true);
        dlg.set_ok_label("Delete".into());
    } else if app.admin.is_admin(ctx.active_pane) {
        // no trash as administrator: always permanent, and the text says so
        dlg.set_caption(DELETE_ADMIN_CAPTION.into());
        dlg.set_heading(delete_admin_heading(&describe_targets(&paths)).into());
        dlg.set_note("These items are deleted as root.".into());
        dlg.set_show_checkbox(false);
        dlg.set_permanent(true);
        dlg.set_ok_label("Delete as administrator".into());
    } else {
        dlg.set_heading(format!("Delete {}?", describe_targets(&paths)).into());
        dlg.set_permanent(permanent);
    }
    present_delete(app, dlg, paths, ctx.active_pane)
}

/// Shown when the trash could not take some items: offer permanent deletion.
pub fn open_trash_failed(app: &AppHandle, side: PaneSide, paths: Vec<PathBuf>, reason: &str) {
    if modal_open() {
        return;
    }
    let result = crate::theme::themed(DeleteDialog::new())
        .map_err(failed)
        .and_then(|dlg| {
            dlg.set_caption("Cannot move to trash".into());
            dlg.set_heading(
                format!(
                    "{} could not be moved to the trash. Delete permanently?",
                    describe_targets(&paths)
                )
                .into(),
            );
            dlg.set_note(reason.into());
            dlg.set_names(names_preview(&file_names(&paths), 8).into());
            dlg.set_show_checkbox(false);
            dlg.set_permanent(true);
            present_delete(app, dlg, paths, side)
        });
    if let Err(ActionError::Failed(m)) = result {
        app.set_status(m);
    }
}

fn present_delete(
    app: &AppHandle,
    dlg: DeleteDialog,
    paths: Vec<PathBuf>,
    side: PaneSide,
) -> ActionResult {
    let id = keep(dlg.clone_strong());
    set_modal(true);
    close_modal_on_wm_close(&dlg, id);
    let weak = dlg.as_weak();
    let app = app.clone();
    dlg.on_accepted({
        let weak = weak.clone();
        move |permanent| {
            close_modal(&weak, id);
            let mode = if permanent {
                DeleteMode::Permanent
            } else {
                DeleteMode::Trash
            };
            app.pane_command("unmark");
            run::start_delete(&app, mode, paths.clone(), side);
        }
    });
    dlg.on_cancelled(move || close_modal(&weak, id));
    dlg.show().map_err(failed)?;
    Ok(())
}

// ---------------------------------------------------- new folder / file ----

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NewKind {
    Folder,
    File,
}

pub fn open_new(app: &AppHandle, ctx: &ActionContext, kind: NewKind) -> ActionResult {
    if modal_open() {
        return busy();
    }
    let dlg = crate::theme::themed(NameDialog::new()).map_err(failed)?;
    match kind {
        NewKind::Folder => {
            dlg.set_caption("New folder".into());
            dlg.set_heading("Folder name (a/b/c creates nested folders):".into());
        }
        NewKind::File => {
            let default = "newfile.txt";
            dlg.set_caption("New file".into());
            dlg.set_heading("Name of the new empty file:".into());
            dlg.set_text(default.into());
            dlg.set_select_end(rename_select_end(default, false));
        }
    }
    let id = keep(dlg.clone_strong());
    set_modal(true);
    close_modal_on_wm_close(&dlg, id);
    let weak = dlg.as_weak();
    let (app, cwd, side) = (app.clone(), ctx.cwd.clone(), ctx.active_pane);
    let session = app.admin.session(side);
    let remote = app.sftp.is_remote(side).then(|| app.sftp.ep(side));
    dlg.on_accepted({
        let weak = weak.clone();
        move |text| match match &remote {
            Some(ep) => create_remote(ep, &cwd, &text, kind),
            None => create_any(session.as_deref(), &cwd, &text, kind),
        } {
            Ok(path) => {
                close_modal(&weak, id);
                let what = if kind == NewKind::Folder {
                    "folder"
                } else {
                    "file"
                };
                app.set_status(format!("Created {what} {}", name_of(&path)));
                app.reveal_after_refresh(side, &path);
                app.refresh_panes();
            }
            Err(e) => {
                // not allowed in a normal tab: offer to do it as administrator instead
                if !app.admin.is_admin(side)
                    && app.admin.available()
                    && turtlegit_core::adminmode::is_denied_message(&e)
                {
                    close_modal(&weak, id);
                    let op = match kind {
                        NewKind::Folder => RetryOp::Mkdir {
                            dir: cwd.clone(),
                            text: text.to_string(),
                        },
                        NewKind::File => RetryOp::NewFile {
                            dir: cwd.clone(),
                            text: text.to_string(),
                        },
                    };
                    app.admin.set_retry(Retry { side, op });
                    app.pane_command("admin-offer");
                } else if let Some(d) = weak.upgrade() {
                    d.set_error(e.into());
                }
            }
        }
    });
    dlg.on_cancelled(move || close_modal(&weak, id));
    dlg.show().map_err(failed)?;
    dlg.invoke_focus_field();
    Ok(())
}

/// Create `text` below `dir` through the helper of an administrator tab (the retry of a failed
/// local creation).
pub fn create_admin(
    session: &AdminSession,
    dir: &Path,
    text: &str,
    folder: bool,
) -> Result<PathBuf, String> {
    let kind = if folder {
        NewKind::Folder
    } else {
        NewKind::File
    };
    create_any(Some(session), dir, text, kind)
}

/// [`create`] locally, or through the helper of an administrator tab.
fn create_any(
    session: Option<&AdminSession>,
    cwd: &Path,
    text: &str,
    kind: NewKind,
) -> Result<PathBuf, String> {
    let Some(s) = session else {
        return create(cwd, text, kind).map_err(|e| e.to_string());
    };
    match kind {
        NewKind::Folder => make_dir_nested_via(s, cwd, text),
        NewKind::File => {
            let name = text.trim();
            match fileops::validate_name(name) {
                Ok(()) => s.make_file(cwd, name, owner_for_new(s, cwd)),
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    .map_err(|e| describe_admin_error(&e))
}

/// New folder / file on an SFTP server.
fn create_remote(
    ep: &turtlegit_core::sftp::ops::Ep,
    cwd: &Path,
    text: &str,
    kind: NewKind,
) -> Result<PathBuf, String> {
    match kind {
        NewKind::Folder => ep.mkdir_nested(cwd, text),
        NewKind::File => {
            let name = text.trim();
            fileops::validate_name(name)
                .and_then(|()| ep.create_file(&cwd.join(name)).map(|()| cwd.join(name)))
        }
    }
    .map_err(|e| e.to_string())
}

fn name_of(p: &Path) -> String {
    p.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// Create the folder (nested allowed) or file; returns the path to reveal.
fn create(cwd: &Path, text: &str, kind: NewKind) -> Result<PathBuf, fileops::FileOpError> {
    match kind {
        NewKind::Folder => make_dir_nested(cwd, text),
        NewKind::File => fileops::make_file(cwd, text.trim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_descriptions() {
        assert_eq!(describe_targets(&[PathBuf::from("/a/b.txt")]), "\"b.txt\"");
        assert_eq!(
            describe_targets(&[
                PathBuf::from("/a"),
                PathBuf::from("/b"),
                PathBuf::from("/c")
            ]),
            "3 items"
        );
        assert_eq!(
            file_names(&[PathBuf::from("/x/one"), PathBuf::from("/x/two")]),
            vec!["one", "two"]
        );
    }

    #[test]
    fn create_folder_and_file() {
        let d = std::env::temp_dir().join(format!("tg-prompts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(create(&d, "x/y", NewKind::Folder).unwrap(), d.join("x"));
        assert!(d.join("x/y").is_dir());
        assert_eq!(
            create(&d, " n.txt ", NewKind::File).unwrap(),
            d.join("n.txt")
        );
        assert!(d.join("n.txt").is_file());
        assert!(create(&d, "n.txt", NewKind::File).is_err(), "no overwrite");
        assert!(
            create(&d, "a/b.txt", NewKind::File).is_err(),
            "no path in a file name"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
