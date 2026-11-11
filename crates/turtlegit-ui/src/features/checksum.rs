//! Generate checksum (SHA-256, SHA-1, MD5, CRC-32) for the selected files.
//!
//! Four actions (`checksum.sha256`, ...) open one `ChecksumDialog` per call. The
//! hashing runs on the task runner; every finished file pushes its line into
//! the dialog. Closing the dialog cancels the task.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use slint::ComponentHandle;
use turtlegit_core::actions::{Action, ActionContext, ActionError, ActionId, ActionRegistry};
use turtlegit_core::checksum::{format_line, hash_file, Algo};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::{TaskHandle, TaskOutcome};

use crate::app::AppHandle;
use crate::ChecksumDialog;

pub const SHA256: ActionId = ActionId("checksum.sha256");
pub const SHA1: ActionId = ActionId("checksum.sha1");
pub const MD5: ActionId = ActionId("checksum.md5");
pub const CRC32: ActionId = ActionId("checksum.crc32");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    for (id, algo) in [
        (SHA256, Algo::Sha256),
        (SHA1, Algo::Sha1),
        (MD5, Algo::Md5),
        (CRC32, Algo::Crc32),
    ] {
        let app = app.clone();
        let action = Action::new(id, algo.label(), move |ctx| {
            let files = regular_files(&ctx.targets());
            if files.is_empty() {
                return Err(ActionError::Failed("No files selected".into()));
            }
            if let Err(e) = open_dialog(&app, algo, files) {
                app.set_status(format!("Cannot show checksums: {e}"));
            }
            Ok(())
        })
        .enabled_when(|ctx: &ActionContext| !regular_files(&ctx.targets()).is_empty());
        if let Err(e) = actions.register(action) {
            tracing::warn!("cannot register {id}: {e}");
        }
    }
}

// ------------------------------------------------------------ pure logic ---

/// The regular files among `paths` (links are followed; directories and
/// anything that cannot be inspected are ignored).
pub fn regular_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file()))
        .cloned()
        .collect()
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// The text line for one finished file.
pub fn result_line(name: &str, result: &Result<String, String>) -> String {
    match result {
        Ok(hash) => format_line(hash, name),
        Err(e) => format!("{name}: {e}"),
    }
}

/// Append a line to the dialog text.
pub fn append_line(body: &mut String, line: &str) {
    if !body.is_empty() {
        body.push('\n');
    }
    body.push_str(line);
}

/// Status line: progress while running, then "Done" / "Cancelled".
pub fn status_text(done: usize, total: usize, finished: bool) -> String {
    if finished {
        "Done".to_string()
    } else {
        format!("Computing\u{2026} {done}/{total}")
    }
}

// ---------------------------------------------------------------- dialog ---

fn open_dialog(app: &AppHandle, algo: Algo, files: Vec<PathBuf>) -> Result<(), String> {
    let dlg = crate::theme::themed(ChecksumDialog::new()).map_err(|e| e.to_string())?;
    dlg.set_algo_label(algo.label().into());
    let total = files.len();
    dlg.set_status(status_text(0, total, false).into());

    let task: Rc<RefCell<Option<TaskHandle>>> = Rc::default();

    let weak = dlg.as_weak();
    let weak_done = dlg.as_weak();
    let handle = app.runner.spawn(
        "checksum",
        move |ctx| {
            let mut body = String::new();
            for (i, path) in files.iter().enumerate() {
                if ctx.is_cancelled() {
                    return false;
                }
                let name = display_name(path);
                let result = match hash_file(path, algo, &|| ctx.is_cancelled(), &mut |_| {}) {
                    Ok(Some(h)) => Ok(h),
                    Ok(None) => return false,
                    Err(e) => Err(e.to_string()),
                };
                append_line(&mut body, &result_line(&name, &result));
                let (text, status) = (body.clone(), status_text(i + 1, total, i + 1 == total));
                let _ = weak.upgrade_in_event_loop(move |d| {
                    d.set_body(text.into());
                    d.set_status(status.into());
                });
            }
            true
        },
        move |outcome| {
            if let TaskOutcome::Panicked(m) = outcome {
                let _ = weak_done.upgrade_in_event_loop(move |d| {
                    d.set_status(format!("Failed: {m}").into());
                });
            }
        },
    );
    *task.borrow_mut() = Some(handle);

    dlg.on_copy_clicked({
        let weak = dlg.as_weak();
        move || {
            if let Some(d) = weak.upgrade() {
                d.invoke_copy_to_clipboard(d.get_body());
            }
        }
    });
    dlg.on_dismiss({
        let (weak, task) = (dlg.as_weak(), Rc::clone(&task));
        move || {
            if let Some(t) = task.borrow_mut().take() {
                t.cancel();
            }
            if let Some(d) = weak.upgrade() {
                let _ = d.hide();
            }
        }
    });
    dlg.window().on_close_requested({
        let task = Rc::clone(&task);
        move || {
            if let Some(t) = task.borrow_mut().take() {
                t.cancel();
            }
            slint::CloseRequestResponse::HideWindow
        }
    });
    dlg.show().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_only_regular_files() {
        let dir = std::env::temp_dir().join(format!("tg-cksum-ui-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        let got = regular_files(&[dir.join("sub"), dir.join("a.txt"), dir.join("missing")]);
        assert_eq!(got, vec![dir.join("a.txt")]);
        assert!(regular_files(&[dir.join("sub")]).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lines_and_status() {
        assert_eq!(result_line("f", &Ok("ab".into())), "ab  f");
        assert_eq!(
            result_line("f", &Err("Permission denied".into())),
            "f: Permission denied"
        );
        let mut b = String::new();
        append_line(&mut b, "one");
        append_line(&mut b, "two");
        assert_eq!(b, "one\ntwo");
        assert_eq!(status_text(2, 5, false), "Computing\u{2026} 2/5");
        assert_eq!(status_text(5, 5, true), "Done");
    }
}
