//! F3 (view) and F4 (edit) in an SFTP tab.
//!
//! Both download the file into a private local copy (a 0700 folder, removed afterwards): the
//! viewer opens that copy, the editor edits it.
//!
//! Editing asks once per edit session, when the copy changes for the first time, whether the
//! changes may be written back; after a yes every later save in that session is uploaded without
//! asking. The upload goes into the same remote file (owner and permissions stay, see
//! `turtlegit_core::sftp::edit`). When somebody changed the server's file after it was
//! downloaded, the user is asked before it is overwritten. A no keeps the local copy and says where
//! it is. An editor that detaches from its launcher at once (`code` without `--wait`) is
//! handled like in the administrator tab: the copy is watched for a while longer.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::ComponentHandle;
use turtlegit_core::adminmode::TempCopy;
use turtlegit_core::external::{edit_check, edit_file_child, large_file_warning};
use turtlegit_core::settings::DEFAULT_EDIT_SIZE_LIMIT_MB;
use turtlegit_core::sftp::edit::{fetch, push, stamp, PushOutcome, Stamp};
use turtlegit_core::sftp::{Client, SftpError};

use crate::app::AppHandle;
use crate::widgets::table::human_size;

/// How often the editor's copy is checked for a change.
const POLL: Duration = Duration::from_millis(400);
/// An editor that ends sooner than this after its start is assumed to have detached.
const DETACHED_AFTER: Duration = Duration::from_secs(3);
/// How long the copy of a detached editor is still watched.
const DETACHED_WATCH: Duration = Duration::from_secs(30 * 60);

fn name_of(p: &Path) -> String {
    p.file_name()
        .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into())
}

/// What a change of the copy looks like: modification time and length.
fn local_stamp(p: &Path) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// The status line while a file comes down.
fn download_status(name: &str, done: u64, total: u64) -> String {
    if total > 0 {
        format!(
            "Downloading {name}: {} of {} ({}%)",
            human_size(done),
            human_size(total),
            (done.saturating_mul(100) / total).min(100)
        )
    } else {
        format!("Downloading {name}: {}", human_size(done))
    }
}

/// Download `remote` into `temp`, telling the status bar how far it is (about 5 times a second).
fn download(
    app: &AppHandle,
    client: &Client,
    remote: &Path,
    temp: &Path,
    verb: &str,
) -> Result<Stamp, String> {
    let name = name_of(remote);
    let fail = |e: SftpError| format!("Cannot {verb} {name}: {e}");
    let total = stamp(client, remote).map_err(fail)?.size;
    let last = std::cell::Cell::new(Instant::now() - Duration::from_secs(1));
    fetch(client, remote, temp, &|| false, &mut |done| {
        if last.get().elapsed() > Duration::from_millis(200) {
            last.set(Instant::now());
            app.set_status(download_status(&name, done, total));
        }
    })
    .map_err(fail)
}

/// Ask a yes/no question from a worker thread; closing the window counts as no.
fn ask(app: &AppHandle, heading: String, text: String, ok_label: &'static str) -> bool {
    let (tx, rx) = mpsc::channel::<bool>();
    let shown = app.window.upgrade_in_event_loop(move |_| {
        let Ok(dlg) = crate::theme::themed(crate::GitOpConfirmDialog::new()) else {
            return;
        };
        dlg.set_heading(heading.into());
        dlg.set_text(text.into());
        dlg.set_ok_label(ok_label.into());
        let weak = dlg.as_weak();
        let close = move || {
            if let Some(d) = weak.upgrade() {
                let _ = d.hide();
            }
        };
        let (yes, no) = (tx.clone(), tx);
        dlg.on_cancelled({
            let close = close.clone();
            move || {
                let _ = no.send(false);
                close();
            }
        });
        dlg.on_accepted(move || {
            let _ = yes.send(true);
            close();
        });
        dlg.window()
            .on_close_requested(|| slint::CloseRequestResponse::HideWindow);
        let _ = dlg.show();
    });
    // a dialog that never opened or was dropped unanswered drops its sender: no
    shown.is_ok() && rx.recv().unwrap_or(false)
}

/// F3: download `path` and show it in the viewer.
pub fn view(app: &AppHandle, client: Arc<Client>, label: String, path: PathBuf) {
    let name = name_of(&path);
    app.set_status(format!("Downloading {name}..."));
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("sftp-view".into())
        .spawn(move || {
            let temp = match TempCopy::create(&name) {
                Ok(t) => t,
                Err(e) => return app.set_status(format!("Cannot view {name}: {e}")),
            };
            if let Err(msg) = download(&app, &client, &path, temp.path(), "view") {
                return app.set_status(msg);
            }
            let shown = app.clone();
            let _ = app.window.upgrade_in_event_loop(move |_| {
                let file = temp.path().to_path_buf();
                let title = format!("{name} ({label})");
                match super::viewer::open_viewer_titled(&shown, &file, Some(title), Some(temp)) {
                    Ok(()) => shown.set_status(""),
                    Err(e) => shown.set_status(format!("Cannot view {name}: {e}")),
                }
            });
        });
    if let Err(e) = spawned {
        tracing::warn!("cannot start the viewer thread: {e}");
    }
}

/// F4: edit `path` with the configured editor and upload the changes.
pub fn edit(
    app: &AppHandle,
    client: Arc<Client>,
    label: String,
    path: PathBuf,
    setting: Option<String>,
) {
    let name = name_of(&path);
    app.set_status(format!("Downloading {name}..."));
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("sftp-edit".into())
        .spawn(move || {
            let msg = run_edit(&app, &client, &label, &path, setting.as_deref());
            app.set_status(msg);
            app.refresh_panes();
        });
    if let Err(e) = spawned {
        tracing::warn!("cannot start the editor thread: {e}");
    }
}

/// Write the copy to the server; a differing server file asks before it is overwritten.
fn save_back(
    app: &AppHandle,
    client: &Client,
    path: &Path,
    temp: &Path,
    base: &mut Stamp,
) -> Result<bool, String> {
    let name = name_of(path);
    let mut force = false;
    loop {
        match push(client, path, temp, *base, force, &|| false, &mut |_| {}) {
            Ok(PushOutcome::Saved(now)) => {
                *base = now;
                return Ok(true);
            }
            Ok(PushOutcome::Changed) => {
                let overwrite = ask(
                    app,
                    format!("{name} changed on the server"),
                    format!(
                        "{name} was changed on the server after you opened it. Overwrite it with your version?"
                    ),
                    "Overwrite",
                );
                if !overwrite {
                    return Ok(false);
                }
                force = true;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn run_edit(
    app: &AppHandle,
    client: &Client,
    label: &str,
    path: &Path,
    setting: Option<&str>,
) -> String {
    let name = name_of(path);
    let temp = match TempCopy::create(&name) {
        Ok(t) => t,
        Err(e) => return format!("Cannot edit {name}: {e}"),
    };
    let mut base = match download(app, client, path, temp.path(), "edit") {
        Ok(s) => s,
        Err(msg) => return msg,
    };
    // a big or binary file is probably an accidental F4: ask first, like for a local file
    let limit = app
        .settings
        .lock()
        .map_or(DEFAULT_EDIT_SIZE_LIMIT_MB, |s| s.edit_size_limit_mb);
    if let Some(text) = edit_check(temp.path())
        .ok()
        .and_then(|c| large_file_warning(&name, c, limit))
    {
        if !ask(app, "Edit a large file?".into(), text, "Edit anyway") {
            return format!("Did not edit {name}");
        }
    }
    let mut child = match edit_file_child(temp.path(), setting) {
        Ok(c) => c,
        Err(e) => return format!("Cannot edit {name}: {e}"),
    };
    app.set_status(format!("Editing {name} from {label}"));
    let started = Instant::now();
    let mut last = local_stamp(temp.path());
    let mut watch_until: Option<Instant> = None;
    let mut allowed = false;
    let mut saves = 0u32;
    let mut ended = false;
    loop {
        std::thread::sleep(POLL);
        let now = local_stamp(temp.path());
        if now != last {
            last = now;
            match upload_changes(
                app,
                client,
                path,
                temp.path(),
                &mut base,
                &mut allowed,
                label,
            ) {
                Step::Saved => {
                    saves += 1;
                    app.set_status(format!("Saved {name} to {label}"));
                    app.refresh_panes();
                }
                Step::Declined => return keep_message(&name, temp),
                Step::Failed(e) => {
                    app.set_status(format!(
                        "Cannot save {name}: {e} (will retry on the next save)"
                    ));
                }
            }
        }
        if !ended {
            if let Ok(Some(_)) = child.try_wait() {
                ended = true;
                if started.elapsed() < DETACHED_AFTER {
                    watch_until = Some(Instant::now() + DETACHED_WATCH);
                    app.set_status(format!(
                        "{name}: the editor detached; uploading changes for {} minutes",
                        DETACHED_WATCH.as_secs() / 60
                    ));
                }
            }
        }
        if ended && watch_until.is_none_or(|t| Instant::now() >= t) {
            break;
        }
    }
    // the last save may have happened right before the editor ended
    if local_stamp(temp.path()) != last {
        match upload_changes(
            app,
            client,
            path,
            temp.path(),
            &mut base,
            &mut allowed,
            label,
        ) {
            Step::Saved => saves += 1,
            Step::Declined => return keep_message(&name, temp),
            Step::Failed(e) => {
                let kept = temp.keep();
                return format!(
                    "Cannot save {name}: {e}. Your copy is kept in {}",
                    kept.display()
                );
            }
        }
    }
    match saves {
        0 => format!("Closed {name}: no changes were saved"),
        1 => format!("Saved {name} to {label}"),
        n => format!("Saved {name} to {label} ({n} saves)"),
    }
}

enum Step {
    Saved,
    /// The user said no (to the upload or to overwriting): keep the copy, end the session.
    Declined,
    Failed(String),
}

fn upload_changes(
    app: &AppHandle,
    client: &Client,
    path: &Path,
    temp: &Path,
    base: &mut Stamp,
    allowed: &mut bool,
    label: &str,
) -> Step {
    let name = name_of(path);
    if !*allowed {
        let yes = ask(
            app,
            format!("Upload changes to {label}?"),
            format!(
                "{name} was changed. Upload it to {label}?\n\nLater saves in this edit session are uploaded without asking."
            ),
            "Upload",
        );
        if !yes {
            return Step::Declined;
        }
        *allowed = true;
    }
    match save_back(app, client, path, temp, base) {
        Ok(true) => Step::Saved,
        Ok(false) => Step::Declined,
        Err(e) => Step::Failed(e),
    }
}

fn keep_message(name: &str, temp: TempCopy) -> String {
    let kept = temp.keep();
    format!(
        "{name} was not uploaded. Your edited copy is kept in {}",
        kept.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_status_shows_percent_and_sizes() {
        assert_eq!(
            download_status("a.log", 512 * 1024, 1024 * 1024),
            "Downloading a.log: 512 KiB of 1.0 MiB (50%)"
        );
        assert_eq!(download_status("a", 10, 0), "Downloading a: 10 B");
    }

    #[test]
    fn names() {
        assert_eq!(name_of(Path::new("/srv/www/index.html")), "index.html");
    }
}
