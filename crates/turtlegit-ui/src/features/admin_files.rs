//! F3 (view) and F4 (edit) in an administrator tab.
//!
//! Both read the file through the helper into a private local copy (a 0700 folder, removed
//! afterwards): the viewer opens that copy, the editor edits it.
//!
//! Editing keeps the original's owner and permissions: every time the copy changes while the
//! editor runs, and once more when the editor ends, the copy is written back through the helper
//! (atomic replace, `expect_mtime` guards against somebody else having changed the file; then
//! nothing is overwritten and the copy is kept). An editor that detaches from its launcher at
//! once (`code` without `--wait`, `xdg-open`, some GUI editors that hand over to a running
//! instance) looks like "ended" right away; then the copy is watched for a while longer, see
//! [`DETACHED_WATCH`], and saved on every change.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use turtlegit_core::admin::{AdminEntry, AdminError, AdminSession, ErrorCode};
use turtlegit_core::adminmode::{describe_admin_error, TempCopy};
use turtlegit_core::external::edit_file_child;
use turtlegit_core::fsmodel::EntryKind;

use crate::app::AppHandle;

/// The viewer shows at most this many bytes of a file read through the helper.
const VIEW_LIMIT: u64 = 256 << 20;
/// How often the editor's copy is checked for a change.
const POLL: Duration = Duration::from_millis(400);
/// An editor that ends sooner than this after its start is assumed to have detached.
const DETACHED_AFTER: Duration = Duration::from_secs(3);
/// How long the copy of a detached editor is still watched.
pub const DETACHED_WATCH: Duration = Duration::from_secs(30 * 60);

fn name_of(p: &Path) -> String {
    p.file_name()
        .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into())
}

fn is_regular(e: &AdminEntry) -> bool {
    e.kind == EntryKind::File || (e.kind == EntryKind::Symlink && !e.link_target_is_dir)
}

/// What a change of the copy looks like: modification time and length.
fn stamp(p: &Path) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// F3: read `path` through the helper and show it in the viewer.
pub fn view(app: &AppHandle, session: Arc<AdminSession>, path: PathBuf) {
    let name = name_of(&path);
    app.set_status(format!(
        "Reading {name} through the administrator helper..."
    ));
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("admin-view".into())
        .spawn(move || {
            let fetched = fetch_for_view(&session, &path);
            let shown = app.clone();
            match fetched {
                Ok((temp, title)) => {
                    let _ = app.window.upgrade_in_event_loop(move |_| {
                        let file = temp.path().to_path_buf();
                        if let Err(e) = super::viewer::open_viewer_titled(
                            &shown,
                            &file,
                            Some(title),
                            Some(temp),
                        ) {
                            shown.set_status(format!("Cannot view {}: {e}", file.display()));
                        } else {
                            shown.set_status("");
                        }
                    });
                }
                Err(msg) => app.set_status(msg),
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("cannot start the viewer thread: {e}");
    }
}

fn fetch_for_view(session: &AdminSession, path: &Path) -> Result<(TempCopy, String), String> {
    let name = name_of(path);
    let fail = |e: AdminError| format!("Cannot view {name}: {}", describe_admin_error(&e));
    let meta = session.stat(path).map_err(fail)?;
    if !is_regular(&meta) {
        return Err(format!("Cannot view {name}: not a regular file"));
    }
    let temp = TempCopy::create(&name).map_err(|e| format!("Cannot view {name}: {e}"))?;
    let mut f =
        std::fs::File::create(temp.path()).map_err(|e| format!("Cannot view {name}: {e}"))?;
    let (_, sent) = session
        .read_file(path, 0, VIEW_LIMIT, &mut f, &|| false)
        .map_err(fail)?;
    let title = if sent >= VIEW_LIMIT && meta.size > VIEW_LIMIT {
        format!("{name} (first {} MiB, as administrator)", VIEW_LIMIT >> 20)
    } else {
        format!("{name} (as administrator)")
    };
    Ok((temp, title))
}

/// F4: edit `path` with the configured editor and save it back through the helper.
pub fn edit(app: &AppHandle, session: Arc<AdminSession>, path: PathBuf, setting: Option<String>) {
    let name = name_of(&path);
    app.set_status(format!(
        "Fetching {name} through the administrator helper..."
    ));
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("admin-edit".into())
        .spawn(move || {
            let msg = run_edit(&app, session, &path, setting.as_deref());
            app.set_status(msg);
            app.refresh_panes();
        });
    if let Err(e) = spawned {
        tracing::warn!("cannot start the editor thread: {e}");
    }
}

/// What the status bar says after an edit session ended.
#[derive(Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved,
    /// The file changed on disk meanwhile: nothing was written.
    Conflict,
    Failed(String),
}

/// Write the copy back; a dead helper is restarted once (polkit may ask again).
fn save_back(
    session: &mut Arc<AdminSession>,
    path: &Path,
    temp: &Path,
    meta: &mut AdminEntry,
) -> SaveOutcome {
    let mut attempt = 0;
    loop {
        match session.write_back(path, temp, meta, &|| false) {
            Ok(new_meta) => {
                *meta = new_meta;
                return SaveOutcome::Saved;
            }
            Err(AdminError::Remote(r)) if r.code == ErrorCode::Changed => {
                return SaveOutcome::Conflict
            }
            Err(e) if e.needs_restart() && attempt == 0 => {
                attempt += 1;
                match session.restart() {
                    Ok(s) => *session = Arc::new(s),
                    Err(e2) => return SaveOutcome::Failed(describe_admin_error(&e2)),
                }
            }
            Err(e) => return SaveOutcome::Failed(describe_admin_error(&e)),
        }
    }
}

fn run_edit(
    app: &AppHandle,
    mut session: Arc<AdminSession>,
    path: &Path,
    setting: Option<&str>,
) -> String {
    let name = name_of(path);
    let temp = match TempCopy::create(&name) {
        Ok(t) => t,
        Err(e) => return format!("Cannot edit {name}: {e}"),
    };
    let mut meta = match session.fetch_to_temp(path, temp.path(), &|| false) {
        Ok(m) => m,
        Err(e) => return format!("Cannot edit {name}: {}", describe_admin_error(&e)),
    };
    if !is_regular(&meta) {
        return format!("Cannot edit {name}: not a regular file");
    }
    let mut child = match edit_file_child(temp.path(), setting) {
        Ok(c) => c,
        Err(e) => return format!("Cannot edit {name}: {e}"),
    };
    app.set_status(format!(
        "Editing {name} as administrator (saved when you save in the editor)"
    ));
    let started = Instant::now();
    let mut last = stamp(temp.path());
    let mut watch_until: Option<Instant> = None;
    let mut saves = 0u32;
    let mut ended = false;
    loop {
        std::thread::sleep(POLL);
        let now = stamp(temp.path());
        if now != last {
            last = now;
            match save_back(&mut session, path, temp.path(), &mut meta) {
                SaveOutcome::Saved => {
                    saves += 1;
                    app.set_status(format!("Saved {name} as administrator"));
                    app.refresh_panes();
                }
                SaveOutcome::Conflict => return conflict_message(&name, temp),
                SaveOutcome::Failed(e) => {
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
                        "{name}: the editor detached; saving changes for {} minutes",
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
    if stamp(temp.path()) != last {
        match save_back(&mut session, path, temp.path(), &mut meta) {
            SaveOutcome::Saved => saves += 1,
            SaveOutcome::Conflict => return conflict_message(&name, temp),
            SaveOutcome::Failed(e) => {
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
        1 => format!("Saved {name} as administrator"),
        n => format!("Saved {name} as administrator ({n} saves)"),
    }
}

fn conflict_message(name: &str, temp: TempCopy) -> String {
    let kept = temp.keep();
    format!(
        "{name} was changed by somebody else since it was opened: not saved. Your copy is kept in {}",
        kept.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_changes_with_content() {
        let d = std::env::temp_dir().join(format!("tg-adminfiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("x");
        assert_eq!(stamp(&f), None);
        std::fs::write(&f, "a").unwrap();
        let a = stamp(&f);
        assert!(a.is_some());
        std::fs::write(&f, "ab").unwrap();
        assert_ne!(stamp(&f), a, "the length changed");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn names() {
        assert_eq!(name_of(Path::new("/etc/hosts")), "hosts");
    }
}
