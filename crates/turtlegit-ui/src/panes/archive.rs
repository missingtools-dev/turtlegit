//! Archives shown like folders (read only), pane side.
//!
//! Enter on an archive file reads its entry list on a worker thread ([`ArchiveJob`]) and turns
//! the tab into an archive tab: from then on the folders inside are listed from the in-memory
//! view, so moving around is instant. A strip above the table says which archive it is and leaves
//! it when clicked (so does `..` at the top and Backspace there).
//!
//! What works: moving around, marking, sorting, F3 on a file (extracted to a private temporary
//! copy for the viewer) and F5 / drag to the other pane, which copies the chosen items out. Every
//! action that would change or inspect the files on disk is refused with a message.

use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use turtlegit_core::actions::ActionContext;
use turtlegit_core::adminmode::ListSource;
use turtlegit_core::archive::view::ArchiveView;
use turtlegit_core::archive::{detect, ToolPaths, Tools};

use crate::app::AppHandle;

use super::*;

/// Extensions that are archives technically but are opened by other programs: Enter keeps
/// starting those (Alt+F9 still browses them).
const OTHER_PROGRAMS: [&str; 6] = ["jar", "war", "apk", "epub", "cbz", "cbr"];

pub(super) const READ_ONLY: &str = "An archive is read only";

pub(super) struct ArchiveJob {
    state_id: u64,
    side: PaneSide,
    rx: Receiver<Result<Arc<ArchiveView>, String>>,
    label: String,
}

/// Actions that would change the files, or look at them on disk, and so have no meaning in an
/// archive tab. (F3 and F5 are handled separately.)
pub(super) fn archive_blocked(id: ActionId) -> bool {
    let n = id.0;
    matches!(
        n,
        "file.move"
            | "file.delete"
            | "file.delete-permanent"
            | "file.rename"
            | "file.mkdir"
            | "file.newfile"
            | "file.paste"
            | "file.clip-copy"
            | "file.clip-cut"
            | "file.compare"
            | "file.compare-marked"
            | "file.edit"
            | "file.open"
            | "file.properties"
            | "file.multirename"
            | "file.multirename-undo"
            | "search.find"
            | "tools.compare-dirs"
            | "tab.admin"
    ) || n.starts_with("checksum.")
        || n.starts_with("archive.")
}

/// A plain archive Enter should browse (not a jar, apk, epub...).
fn browsable(path: &Path) -> bool {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    !OTHER_PROGRAMS.contains(&ext.as_str()) && detect(path).is_some()
}

fn name_of(p: &Path) -> String {
    p.file_name()
        .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into())
}

impl Ui {
    pub(super) fn is_archive_side(&self, side: PaneSide) -> bool {
        self.inner.borrow().pane(side).state.is_archive()
    }

    fn archive_view_of(&self, side: PaneSide) -> Option<Arc<ArchiveView>> {
        self.inner
            .borrow()
            .pane(side)
            .state
            .source
            .archive()
            .cloned()
    }

    fn archive_tools(&self) -> Tools {
        let paths = self
            .app
            .settings
            .lock()
            .map(|s| ToolPaths {
                sevenz: s.archive_7z.clone(),
                unrar: s.archive_unrar.clone(),
            })
            .unwrap_or_default();
        Tools::detect(&paths)
    }

    pub(super) fn archive_banner(&self, side: PaneSide) -> Option<(String, i32)> {
        let view = self.archive_view_of(side)?;
        Some((
            format!(
                "Archive {}  (read only)  -  click to leave",
                name_of(&view.path)
            ),
            6,
        ))
    }

    /// Enter on a file: browse it when it is an archive this program can read. False: not one,
    /// the caller opens it the usual way.
    pub(super) fn try_open_archive(&self, side: PaneSide, path: &Path) -> bool {
        if !browsable(path) {
            return false;
        }
        let Some(kind) = detect(path) else {
            return false;
        };
        let tools = self.archive_tools();
        if !tools.can_read(kind) {
            return false;
        }
        let id = self.inner.borrow().pane(side).state.id;
        let label = name_of(path);
        self.status(format!("Reading {label}...  (Esc to cancel)"));
        let (tx, rx) = channel();
        let file = path.to_path_buf();
        let spawned = std::thread::Builder::new()
            .name("archive-open".into())
            .spawn(move || {
                let _ = tx.send(
                    ArchiveView::open(&file, kind, &tools)
                        .map(Arc::new)
                        .map_err(|e| e.to_string()),
                );
            });
        if let Err(e) = spawned {
            self.status(format!("Cannot read the archive: {e}"));
            return true;
        }
        let mut jobs = self.archive_jobs.borrow_mut();
        jobs.retain(|j| j.state_id != id);
        jobs.push(ArchiveJob {
            state_id: id,
            side,
            rx,
            label,
        });
        true
    }

    /// Esc: forget a running "read the archive" job of `side`.
    pub(super) fn cancel_archive_jobs(&self, side: PaneSide) -> bool {
        let mut jobs = self.archive_jobs.borrow_mut();
        let before = jobs.len();
        jobs.retain(|j| j.side != side);
        let had = jobs.len() != before;
        drop(jobs);
        if had {
            self.status("Cancelled");
        }
        had
    }

    /// Timer: show the archives whose listing is ready.
    pub(super) fn poll_archive_jobs(self: &Rc<Self>) {
        let mut finished = Vec::new();
        {
            let mut jobs = self.archive_jobs.borrow_mut();
            let mut keep = Vec::new();
            for j in jobs.drain(..) {
                match j.rx.try_recv() {
                    Ok(done) => finished.push((j, done)),
                    Err(TryRecvError::Empty) => keep.push(j),
                    Err(TryRecvError::Disconnected) => {}
                }
            }
            *jobs = keep;
        }
        for (job, done) in finished {
            match done {
                Ok(view) => {
                    let applied = self.with_state_by_id(job.state_id, |st| st.enter_archive(view));
                    if let Some((side, _, ())) = applied {
                        self.resync(side, true);
                        self.status(format!("{} - read only", job.label));
                        self.focus_table(side);
                    }
                }
                Err(e) => self.status(format!("{}: {e}", job.label)),
            }
            self.push_infos();
        }
    }

    /// Leave the archive of `side`: the tab shows the folder that holds the archive again, with
    /// the cursor on it.
    pub(super) fn leave_archive(&self, side: PaneSide) {
        let Some(view) = self.archive_view_of(side) else {
            return;
        };
        self.inner.borrow_mut().pane_mut(side).state.source = ListSource::Local;
        let parent = view
            .path
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        let name = name_of(&view.path);
        self.navigate(side, &parent, Some(&name), true);
        self.push_infos();
    }

    /// F5 (or a drag to the other pane) in an archive tab: copy the chosen items into the folder
    /// of the other pane.
    pub(super) fn archive_copy_out(&self, side: PaneSide, ctx: &ActionContext) {
        let Some(view) = self.archive_view_of(side) else {
            return;
        };
        let names: Vec<String> = ctx
            .targets()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if names.is_empty() {
            self.status("Nothing to copy");
            return;
        }
        let other = side.other();
        if self.is_archive_side(other) {
            self.status(format!("{READ_ONLY}: nothing can be copied into it"));
            return;
        }
        if self.is_async_side(other) {
            self.status(
                "Copy out of an archive into a local folder (not an administrator or SFTP tab)",
            );
            return;
        }
        let dest = self.inner.borrow().pane(other).state.dir.clone();
        let clashes = view.clashes(&names, &dest);
        if clashes.is_empty() {
            archive_copy_start(&self.app, view, names, dest, false);
            return;
        }
        let shown: Vec<&str> = clashes.iter().take(5).map(String::as_str).collect();
        let text = format!(
            "{} item(s) already exist in {}:\n{}{}\n\nOverwrite them?",
            clashes.len(),
            dest.display(),
            shown.join(", "),
            if clashes.len() > 5 { ", ..." } else { "" }
        );
        let app = self.app.clone();
        let asked = crate::features::edit::confirm(
            "Overwrite existing items?",
            &text,
            "Overwrite",
            move || archive_copy_start(&app, Arc::clone(&view), names.clone(), dest.clone(), true),
        );
        if let Err(e) = asked {
            self.status(format!("Cannot ask: {e}"));
        }
    }

    /// F3 / Enter on a file inside an archive: extract it to a private copy and view that.
    pub(super) fn archive_view_file(&self, side: PaneSide, ctx: &ActionContext) {
        let Some(view) = self.archive_view_of(side) else {
            return;
        };
        let Some(path) = ctx.cursor.clone() else {
            return;
        };
        let name = name_of(&path);
        if self
            .inner
            .borrow()
            .pane(side)
            .state
            .cursor_entry()
            .is_some_and(|e| e.is_dir_like())
        {
            self.status("A folder cannot be viewed");
            return;
        }
        self.status(format!("Extracting {name}..."));
        let app = self.app.clone();
        let spawned = std::thread::Builder::new()
            .name("archive-view".into())
            .spawn(move || {
                let temp = match turtlegit_core::adminmode::TempCopy::create(&name) {
                    Ok(t) => t,
                    Err(e) => return app.set_status(format!("Cannot view {name}: {e}")),
                };
                let Some(dir) = temp.path().parent().map(Path::to_path_buf) else {
                    return;
                };
                let entry = path.to_string_lossy().into_owned();
                if let Err(e) = view.copy_out(&[entry], &dir, true, &|| false, &mut |_| {}) {
                    return app.set_status(format!("Cannot view {name}: {e}"));
                }
                let title = format!("{name} ({})", name_of(&view.path));
                let shown = app.clone();
                let _ = app.window.upgrade_in_event_loop(move |_| {
                    let file = temp.path().to_path_buf();
                    match crate::features::viewer::open_viewer_titled(
                        &shown,
                        &file,
                        Some(title),
                        Some(temp),
                    ) {
                        Ok(()) => shown.set_status(""),
                        Err(e) => shown.set_status(format!("Cannot view {name}: {e}")),
                    }
                });
            });
        if let Err(e) = spawned {
            self.status(format!("Cannot start the viewer: {e}"));
        }
    }
}

fn archive_copy_start(
    app_handle: &AppHandle,
    view: Arc<ArchiveView>,
    names: Vec<String>,
    dest: PathBuf,
    overwrite: bool,
) {
    let total = names.len();
    app_handle.set_status(format!(
        "Copying {total} item(s) out of {}...",
        name_of(&view.path)
    ));
    let (app, app_done) = (app_handle.clone(), app_handle.clone());
    let archive = name_of(&view.path);
    app_handle.runner.spawn(
        "archive-copy-out",
        move |ctx| {
            let last = std::cell::Cell::new(Instant::now());
            view.copy_out(&names, &dest, overwrite, &|| ctx.is_cancelled(), &mut |n| {
                if last.get().elapsed() > Duration::from_millis(150) {
                    last.set(Instant::now());
                    app.set_status(format!("Extracting {n}"));
                }
            })
            .map_err(|e| e.to_string())
        },
        move |outcome| {
            let msg = match outcome {
                turtlegit_core::tasks::TaskOutcome::Done(Ok(r)) if r.skipped > 0 => {
                    format!(
                        "Copied {} file(s) out of {archive}, {} left alone",
                        r.files, r.skipped
                    )
                }
                turtlegit_core::tasks::TaskOutcome::Done(Ok(r)) => {
                    format!("Copied {} file(s) out of {archive}", r.files)
                }
                turtlegit_core::tasks::TaskOutcome::Done(Err(e)) => format!("Copy failed: {e}"),
                turtlegit_core::tasks::TaskOutcome::Cancelled => "Stopped".into(),
                turtlegit_core::tasks::TaskOutcome::Panicked(m) => format!("Failed: {m}"),
            };
            app_done.set_status(msg);
            app_done.refresh_panes();
        },
    );
}
