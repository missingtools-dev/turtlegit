//! Archives: browse and extract (Alt+F9), extract without a dialog, pack (Alt+F5) and the
//! page that checks for 7-Zip / unrar (Commands menu). Reading and writing is
//! `turtlegit_core::archive`; this file is the dialogs and the background tasks around it.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding, PaneSide,
};
use turtlegit_core::archive::{
    create_progress, default_pack_name, detect, extract, extract_folder_name, list, pack_file_name,
    ArchiveEntry, ArchiveKind, ExtractOptions, Level, PackProgress, Selection, ToolPaths, Tools,
};
use turtlegit_core::menu::{
    ContextMenuProvider, ContextMenuRegistry, MenuContext, MenuEntry, MenuTarget,
};
use turtlegit_core::tasks::TaskOutcome;

use crate::app::AppHandle;
use crate::widgets::table::{format_date, human_size};
use crate::{ArchiveDialog, ArchiveRow, PackDialog};

pub const BROWSE: ActionId = ActionId("archive.browse");
pub const EXTRACT_HERE: ActionId = ActionId("archive.extract-here");
pub const EXTRACT_OTHER: ActionId = ActionId("archive.extract-other");
pub const PACK: ActionId = ActionId("archive.pack");
pub const TOOLS: ActionId = ActionId("settings.archives");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, menus: &mut ContextMenuRegistry) {
    let mut all = Vec::new();
    let a = app.clone();
    all.push(
        Action::new(BROWSE, "Browse archive...", move |ctx| {
            let archive = archive_target(ctx).ok_or_else(not_an_archive)?;
            open_browser(&a, archive, ctx.cwd.clone()).map_err(ActionError::Failed)
        })
        .enabled_when(|ctx: &ActionContext| archive_target(ctx).is_some())
        .with_shortcut(KeyBinding::alt(Key::F(9))),
    );
    let a = app.clone();
    all.push(
        Action::new(EXTRACT_HERE, "Extract here", move |ctx| {
            let archive = archive_target(ctx).ok_or_else(not_an_archive)?;
            let dest = ctx.cwd.join(extract_folder_name(&archive));
            quick_extract(&a, archive, dest, ctx.active_pane);
            Ok(())
        })
        .enabled_when(|ctx: &ActionContext| archive_target(ctx).is_some()),
    );
    let a = app.clone();
    all.push(
        Action::new(EXTRACT_OTHER, "Extract to other pane", move |ctx| {
            let archive = archive_target(ctx).ok_or_else(not_an_archive)?;
            let dest = ctx.other_cwd.join(extract_folder_name(&archive));
            quick_extract(&a, archive, dest, ctx.active_pane.other());
            Ok(())
        })
        .enabled_when(|ctx: &ActionContext| archive_target(ctx).is_some()),
    );
    let a = app.clone();
    all.push(
        Action::new(PACK, "Pack...", move |ctx| {
            let sources = ctx.targets();
            if sources.is_empty() {
                return Err(ActionError::Failed("Nothing to pack".into()));
            }
            open_pack(
                &a,
                sources,
                ctx.active_pane,
                ctx.cwd.clone(),
                ctx.other_cwd.clone(),
            )
            .map_err(ActionError::Failed)
        })
        .enabled_when(|ctx: &ActionContext| !ctx.targets().is_empty())
        .with_shortcut(KeyBinding::alt(Key::F(5))),
    );
    let a = app.clone();
    all.push(Action::new(TOOLS, "Archive tools...", move |_| {
        crate::features::options::open_action(&a, crate::features::options::TAB_ARCHIVES)
    }));
    for act in all {
        let id = act.id;
        if let Err(e) = actions.register(act) {
            tracing::warn!("cannot register {id}: {e}");
        }
    }
    menus.add(Box::new(ArchiveMenu));
}

fn not_an_archive() -> ActionError {
    ActionError::Failed("The item under the cursor is not an archive".into())
}

/// The archive the actions work on: the one item under the cursor (or the one marked), when its
/// name says it is an archive.
pub fn archive_target(ctx: &ActionContext) -> Option<PathBuf> {
    let targets = ctx.targets();
    match targets.as_slice() {
        [one] if one.is_file() && detect(one).is_some() => Some(one.clone()),
        _ => None,
    }
}

struct ArchiveMenu;

impl ContextMenuProvider for ArchiveMenu {
    fn name(&self) -> &str {
        "archive"
    }

    fn priority(&self) -> i32 {
        11
    }

    fn entries(&self, ctx: &MenuContext) -> Vec<MenuEntry> {
        if ctx.target != MenuTarget::Selection {
            return Vec::new();
        }
        let mut v = Vec::new();
        if archive_target(&ctx.action).is_some() {
            v.push(MenuEntry::item("Browse archive...", BROWSE));
            v.push(MenuEntry::item("Extract here", EXTRACT_HERE));
            v.push(MenuEntry::item("Extract to other pane", EXTRACT_OTHER));
        }
        v.push(MenuEntry::item("Pack...", PACK));
        v.push(MenuEntry::Separator);
        v
    }
}

// ------------------------------------------------------------ pure logic ---

/// The programs for the current settings.
fn tools_now(app: &AppHandle) -> Tools {
    let paths = app
        .settings
        .lock()
        .map(|s| ToolPaths {
            sevenz: s.archive_7z.clone(),
            unrar: s.archive_unrar.clone(),
        })
        .unwrap_or_default();
    Tools::detect(&paths)
}

/// What the archive window shows: the entries and which of them are ticked.
#[derive(Default)]
struct Browse {
    entries: Vec<ArchiveEntry>,
    /// Ticked paths (a folder stands for everything below it).
    picked: BTreeSet<String>,
    filter: String,
    /// Indexes into `entries` of the rows shown.
    visible: Vec<usize>,
}

impl Browse {
    fn refilter(&mut self) {
        let f = self.filter.trim().to_lowercase();
        self.visible = (0..self.entries.len())
            .filter(|&i| f.is_empty() || self.entries[i].path.to_lowercase().contains(&f))
            .collect();
    }

    /// Tick or untick the row's entry. Unticking something that is only ticked through its folder
    /// does nothing (untick the folder).
    fn toggle(&mut self, row: usize) {
        let Some(&i) = self.visible.get(row) else {
            return;
        };
        let path = self.entries[i].path.clone();
        if !self.picked.remove(&path) {
            self.picked.insert(path);
        }
    }

    fn selection(&self) -> Selection {
        Selection::new(&self.picked.iter().cloned().collect::<Vec<_>>())
    }

    /// The number of files the selection stands for (everything when nothing is ticked).
    fn picked_files(&self) -> usize {
        let sel = self.selection();
        self.entries
            .iter()
            .filter(|e| !e.is_dir && (sel.is_all() || sel.wants(&e.path)))
            .count()
    }

    fn rows(&self, utc_offset: i64) -> Vec<ArchiveRow> {
        let sel = self.selection();
        self.visible
            .iter()
            .map(|&i| {
                let e = &self.entries[i];
                let date = e
                    .mtime
                    .and_then(|s| u64::try_from(s).ok())
                    .map(|s| format_date(UNIX_EPOCH + Duration::from_secs(s), utc_offset))
                    .unwrap_or_default();
                ArchiveRow {
                    name: if e.is_dir {
                        format!("{}/", e.path)
                    } else {
                        e.path.clone()
                    }
                    .into(),
                    size: if e.is_dir {
                        SharedString::default()
                    } else {
                        human_size(e.size).into()
                    },
                    date: date.into(),
                    picked: !sel.is_all() && sel.wants(&e.path),
                    is_dir: e.is_dir,
                }
            })
            .collect()
    }
}

/// Label of the extract button.
pub fn extract_label(picked_paths: usize, files: usize) -> String {
    if picked_paths == 0 {
        "Extract all".into()
    } else {
        format!("Extract {files} file(s)")
    }
}

/// The text under the list after extracting.
pub fn extract_done_text(files: usize, skipped: usize, dest: &Path) -> String {
    let mut s = format!("Extracted {files} file(s) to {}", dest.display());
    if skipped > 0 {
        s.push_str(&format!(
            "; {skipped} left alone (already there, or a name or link that is not safe)"
        ));
    }
    s
}

/// The formats offered for `sources`: gzip packs a single file only.
pub fn pack_formats(sources: &[PathBuf]) -> Vec<ArchiveKind> {
    let single_file = matches!(sources, [one]
        if std::fs::symlink_metadata(one).is_ok_and(|m| m.file_type().is_file()));
    ArchiveKind::CREATABLE
        .iter()
        .copied()
        .filter(|k| *k != ArchiveKind::Gz || single_file)
        .collect()
}

/// The archive file for the text of the path field: a relative text is taken in `default_dir`,
/// and the format's extension is added when the name does not end with it.
pub fn pack_path(text: &str, default_dir: &Path, kind: ArchiveKind) -> PathBuf {
    let full = default_dir.join(text.trim());
    let name = full
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.is_empty() {
        return full;
    }
    full.with_file_name(pack_file_name(&name, kind))
}

/// The path field's text after the format changed: an extension of the old format is swapped for
/// the new one's, anything else is left as typed.
pub fn retarget_extension(text: &str, old: ArchiveKind, new: ArchiveKind) -> String {
    let old_ext = format!(".{}", old.extension());
    if text.to_lowercase().ends_with(&old_ext) && text.len() > old_ext.len() {
        format!(
            "{}.{}",
            &text[..text.len() - old_ext.len()],
            new.extension()
        )
    } else {
        text.to_string()
    }
}

/// Why the archive `out` cannot be written, if it cannot.
pub fn pack_target_error(out: &Path) -> Option<String> {
    let name = out.file_name()?.to_string_lossy().into_owned();
    let Some(dir) = out.parent() else {
        return Some("Enter the full path of the archive".into());
    };
    if !dir.is_dir() {
        return Some(format!("Folder {} does not exist", dir.display()));
    }
    if std::fs::symlink_metadata(out).is_ok() {
        return Some(format!("{name} already exists in that folder"));
    }
    None
}

fn offset() -> i64 {
    crate::pane::local_utc_offset_secs()
}

thread_local! {
    /// Open archive windows' state, by id, so a finished background task can reach it.
    static BROWSES: RefCell<HashMap<u64, Rc<RefCell<Browse>>>> = RefCell::new(HashMap::new());
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

// -------------------------------------------------------- quick extract ---

/// Extract the whole archive into `dest` in the background; never overwrites.
fn quick_extract(app: &AppHandle, archive: PathBuf, dest: PathBuf, side: PaneSide) {
    let Some(kind) = detect(&archive) else {
        app.set_status("Not an archive");
        return;
    };
    let tools = tools_now(app);
    app.set_status(format!("Extracting {} ...", archive.display()));
    let (app_done, dest_done) = (app.clone(), dest.clone());
    app.runner.spawn(
        "extract",
        move |ctx| {
            let cancel = || ctx.is_cancelled();
            extract(
                &archive,
                kind,
                &dest,
                &Selection::default(),
                &ExtractOptions {
                    overwrite: false,
                    tools: &tools,
                    cancel: &cancel,
                },
                &mut |_| {},
            )
            .map_err(|e| e.to_string())
        },
        move |outcome| {
            match outcome {
                TaskOutcome::Done(Ok(s)) => {
                    app_done.set_status(extract_done_text(s.files, s.skipped, &dest_done));
                    app_done.reveal_after_refresh(side, &dest_done);
                }
                TaskOutcome::Done(Err(e)) => app_done.set_status(format!("Extract failed: {e}")),
                TaskOutcome::Cancelled => app_done.set_status("Extract stopped"),
                TaskOutcome::Panicked(m) => app_done.set_status(format!("Extract failed: {m}")),
            }
            app_done.refresh_panes();
        },
    );
}

// --------------------------------------------------------------- browse ---

fn open_browser(app: &AppHandle, archive: PathBuf, cwd: PathBuf) -> Result<(), String> {
    let kind = detect(&archive).ok_or("Not an archive")?;
    let tools = tools_now(app);
    let dlg = crate::theme::themed(ArchiveDialog::new()).map_err(|e| e.to_string())?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let state: Rc<RefCell<Browse>> = Rc::default();
    BROWSES.with(|b| b.borrow_mut().insert(id, Rc::clone(&state)));
    let model = Rc::new(VecModel::<ArchiveRow>::default());
    dlg.set_rows(ModelRc::from(Rc::clone(&model)));
    dlg.set_archive_name(
        archive
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
            .into(),
    );
    let default_dest = cwd.join(extract_folder_name(&archive));
    dlg.set_dest(default_dest.to_string_lossy().into_owned().into());
    dlg.set_busy(true);
    dlg.set_status("Reading the archive...".into());
    let task: Rc<RefCell<Option<turtlegit_core::tasks::TaskHandle>>> = Rc::default();

    // shows the rows and the labels for the current state
    let refresh = {
        let (weak, model, state) = (dlg.as_weak(), Rc::clone(&model), Rc::clone(&state));
        Rc::new(move || {
            let Some(d) = weak.upgrade() else { return };
            let st = state.borrow();
            model.set_vec(st.rows(offset()));
            d.set_extract_label(extract_label(st.picked.len(), st.picked_files()).into());
        })
    };

    // list the archive in the background
    {
        let weak = dlg.as_weak();
        let path = archive.clone();
        let handle = app.runner.spawn(
            "archive-list",
            move |_| list(&path, kind, &tools).map_err(|e| e.to_string()),
            move |outcome| {
                let result = match outcome {
                    TaskOutcome::Done(r) => r,
                    TaskOutcome::Cancelled => Err("Stopped".to_string()),
                    TaskOutcome::Panicked(m) => Err(format!("Failed: {m}")),
                };
                let _ = weak.upgrade_in_event_loop(move |d| {
                    d.set_busy(false);
                    match result {
                        Ok(entries) => {
                            let files = entries.iter().filter(|e| !e.is_dir).count();
                            d.set_status(format!("{files} file(s) in the archive").into());
                            if let Some(st) = BROWSES.with(|b| b.borrow().get(&id).cloned()) {
                                let mut st = st.borrow_mut();
                                st.entries = entries;
                                st.refilter();
                            }
                            d.invoke_refilled();
                        }
                        Err(e) => d.set_error(e.into()),
                    }
                });
            },
        );
        *task.borrow_mut() = Some(handle);
    }
    dlg.on_refilled({
        let refresh = Rc::clone(&refresh);
        move || refresh()
    });
    dlg.on_filter_changed({
        let (weak, state, refresh) = (dlg.as_weak(), Rc::clone(&state), Rc::clone(&refresh));
        move || {
            let Some(d) = weak.upgrade() else { return };
            {
                let mut st = state.borrow_mut();
                st.filter = d.get_filter().to_string();
                st.refilter();
            }
            d.set_cursor(-1);
            refresh();
        }
    });
    dlg.on_toggle({
        let (state, refresh) = (Rc::clone(&state), Rc::clone(&refresh));
        move |row| {
            if let Ok(row) = usize::try_from(row) {
                state.borrow_mut().toggle(row);
                refresh();
            }
        }
    });
    dlg.on_extract({
        let (weak, state, app, task) = (
            dlg.as_weak(),
            Rc::clone(&state),
            app.clone(),
            Rc::clone(&task),
        );
        let archive = archive.clone();
        move || {
            let Some(d) = weak.upgrade() else { return };
            if d.get_busy() {
                return;
            }
            let dest = PathBuf::from(d.get_dest().trim());
            if dest.as_os_str().is_empty() {
                d.set_error("Enter a folder to extract to".into());
                return;
            }
            if dest.exists() && !dest.is_dir() {
                d.set_error(format!("{} is a file, not a folder", dest.display()).into());
                return;
            }
            d.set_error("".into());
            d.set_busy(true);
            d.set_status("Extracting...".into());
            let selection = state.borrow().selection();
            let overwrite = d.get_overwrite();
            let tools = tools_now(&app);
            let (archive, dest_job, dest_done) = (archive.clone(), dest.clone(), dest.clone());
            let (weak_progress, weak_done, app_done) = (weak.clone(), weak.clone(), app.clone());
            let handle = app.runner.spawn(
                "extract",
                move |ctx| {
                    let cancel = || ctx.is_cancelled();
                    let last = RefCell::new(Instant::now());
                    let count = RefCell::new(0usize);
                    extract(
                        &archive,
                        kind,
                        &dest_job,
                        &selection,
                        &ExtractOptions {
                            overwrite,
                            tools: &tools,
                            cancel: &cancel,
                        },
                        &mut |name| {
                            *count.borrow_mut() += 1;
                            if last.borrow().elapsed() > Duration::from_millis(150) {
                                *last.borrow_mut() = Instant::now();
                                let text = format!("Extracting {}: {name}", count.borrow());
                                let _ = weak_progress
                                    .upgrade_in_event_loop(move |d| d.set_status(text.into()));
                            }
                        },
                    )
                    .map_err(|e| e.to_string())
                },
                move |outcome| {
                    let (status, error, ok) = match outcome {
                        TaskOutcome::Done(Ok(s)) => (
                            extract_done_text(s.files, s.skipped, &dest_done),
                            String::new(),
                            true,
                        ),
                        TaskOutcome::Done(Err(e)) => (String::new(), e, false),
                        TaskOutcome::Cancelled => ("Stopped".into(), String::new(), false),
                        TaskOutcome::Panicked(m) => (String::new(), format!("Failed: {m}"), false),
                    };
                    if ok {
                        app_done.set_status(status.clone());
                    }
                    app_done.refresh_panes();
                    let _ = weak_done.upgrade_in_event_loop(move |d| {
                        d.set_busy(false);
                        d.set_status(status.into());
                        d.set_error(error.into());
                        if ok {
                            let _ = d.hide();
                        }
                    });
                },
            );
            *task.borrow_mut() = Some(handle);
        }
    });
    let stop = {
        let task = Rc::clone(&task);
        move || {
            if let Some(t) = task.borrow().as_ref() {
                t.cancel();
            }
        }
    };
    dlg.on_stop({
        let stop = stop.clone();
        move || stop()
    });
    dlg.on_cancelled({
        let (weak, stop) = (dlg.as_weak(), stop.clone());
        move || {
            let busy = weak.upgrade().is_some_and(|d| d.get_busy());
            stop();
            if !busy {
                if let Some(d) = weak.upgrade() {
                    let _ = d.hide();
                }
            }
        }
    });
    dlg.window().on_close_requested({
        let stop = stop.clone();
        move || {
            stop();
            BROWSES.with(|b| b.borrow_mut().remove(&id));
            slint::CloseRequestResponse::HideWindow
        }
    });
    dlg.show().map_err(|e| e.to_string())?;
    dlg.invoke_focus_list();
    Ok(())
}

// ----------------------------------------------------------------- pack ---

/// What the Pack window shows for one progress report.
#[derive(Debug, PartialEq)]
struct PackView {
    current: String,
    file_fraction: f32,
    file_percent: String,
    total_fraction: f32,
    total_percent: String,
    /// More than one file: the second ("total") bar is shown.
    multi: bool,
    files_text: String,
    bytes_text: String,
}

fn pack_view(p: &PackProgress) -> PackView {
    let ratio = |done: u64, all: u64| {
        if all == 0 {
            0.0
        } else {
            (done as f64 / all as f64).clamp(0.0, 1.0) as f32
        }
    };
    let file_fraction = ratio(p.file_done, p.file_size);
    // a job of only empty files and folders has no bytes: count files instead
    let total_fraction = if p.total_size > 0 {
        ratio(p.total_done, p.total_size)
    } else {
        ratio(p.files_done as u64, p.files_total as u64)
    };
    let percent = |f: f32| format!("{}%", (f * 100.0).floor() as u32);
    PackView {
        current: p.name.clone(),
        file_fraction,
        file_percent: percent(file_fraction),
        total_fraction,
        total_percent: percent(total_fraction),
        multi: p.files_total > 1,
        files_text: format!("{} / {} file(s)", p.files_done, p.files_total),
        bytes_text: format!(
            "{} / {}",
            human_size(p.total_done),
            human_size(p.total_size)
        ),
    }
}

fn open_pack(
    app: &AppHandle,
    sources: Vec<PathBuf>,
    side: PaneSide,
    cwd: PathBuf,
    other: PathBuf,
) -> Result<(), String> {
    let dlg = crate::theme::themed(PackDialog::new()).map_err(|e| e.to_string())?;
    let formats = pack_formats(&sources);
    dlg.set_format_names(ModelRc::new(VecModel::from(
        formats
            .iter()
            .map(|k| SharedString::from(k.label()))
            .collect::<Vec<_>>(),
    )));
    let first = sources
        .first()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dlg.set_items_text(
        if sources.len() == 1 {
            format!("Pack {first}")
        } else {
            format!("Pack {} items ({first}, ...)", sources.len())
        }
        .into(),
    );
    dlg.set_level_names(ModelRc::new(VecModel::from(
        Level::ALL
            .iter()
            .map(|l| SharedString::from(l.label()))
            .collect::<Vec<_>>(),
    )));
    dlg.set_level_index(2);
    // like Total Commander: into the folder of the other pane; the user can change all of it
    let first_kind = formats.first().copied().unwrap_or(ArchiveKind::Zip);
    dlg.set_has_level(first_kind.has_levels());
    dlg.set_path(
        pack_path(&default_pack_name(&sources), &other, first_kind)
            .to_string_lossy()
            .into_owned()
            .into(),
    );
    let task: Rc<RefCell<Option<turtlegit_core::tasks::TaskHandle>>> = Rc::default();
    let formats = Rc::new(formats);
    // the format shown before the last change, to swap the extension in the path field
    let shown: Rc<std::cell::Cell<ArchiveKind>> = Rc::new(std::cell::Cell::new(first_kind));
    dlg.on_format_changed({
        let (weak, formats, shown) = (dlg.as_weak(), Rc::clone(&formats), Rc::clone(&shown));
        move || {
            let Some(d) = weak.upgrade() else { return };
            let Some(kind) = usize::try_from(d.get_format_index())
                .ok()
                .and_then(|i| formats.get(i).copied())
            else {
                return;
            };
            d.set_path(retarget_extension(&d.get_path(), shown.get(), kind).into());
            d.set_has_level(kind.has_levels());
            shown.set(kind);
        }
    });

    dlg.on_pack({
        let (weak, app, task, formats, sources, cwd, other) = (
            dlg.as_weak(),
            app.clone(),
            Rc::clone(&task),
            Rc::clone(&formats),
            sources.clone(),
            cwd,
            other,
        );
        move || {
            let Some(d) = weak.upgrade() else { return };
            if d.get_busy() {
                return;
            }
            let Some(kind) = usize::try_from(d.get_format_index())
                .ok()
                .and_then(|i| formats.get(i).copied())
            else {
                return;
            };
            let level = usize::try_from(d.get_level_index())
                .ok()
                .and_then(|i| Level::ALL.get(i).copied())
                .unwrap_or_default();
            if d.get_path().trim().is_empty() {
                d.set_error("Enter the full path of the archive".into());
                return;
            }
            let out = pack_path(&d.get_path(), &other, kind);
            if let Some(e) = pack_target_error(&out) {
                d.set_error(e.into());
                return;
            }
            d.set_error("".into());
            d.set_busy(true);
            d.set_status("Packing...".into());
            d.set_current("Preparing...".into());
            d.set_file_fraction(0.0);
            d.set_file_percent("0%".into());
            d.set_total_fraction(0.0);
            d.set_total_percent("0%".into());
            d.set_files_text("".into());
            d.set_bytes_text("".into());
            d.set_multi(false);
            let dest = out.parent().map(Path::to_path_buf).unwrap_or_default();
            let sources = sources.clone();
            let (weak_progress, weak_done, app_done, out_done) =
                (weak.clone(), weak.clone(), app.clone(), out.clone());
            let target_side = if dest == cwd { side } else { side.other() };
            let handle = app.runner.spawn(
                "pack",
                move |ctx| {
                    let cancel = || ctx.is_cancelled();
                    let last = RefCell::new(Instant::now());
                    create_progress(kind, level, &sources, &out, &cancel, &mut |p| {
                        // the window is refreshed about ten times a second, not per chunk
                        let finished = p.total_size > 0 && p.total_done == p.total_size;
                        if !finished && last.borrow().elapsed() < Duration::from_millis(100) {
                            return;
                        }
                        *last.borrow_mut() = Instant::now();
                        let view = pack_view(p);
                        let _ = weak_progress.upgrade_in_event_loop(move |d| {
                            d.set_current(view.current.into());
                            d.set_file_fraction(view.file_fraction);
                            d.set_file_percent(view.file_percent.into());
                            d.set_total_fraction(view.total_fraction);
                            d.set_total_percent(view.total_percent.into());
                            d.set_multi(view.multi);
                            d.set_files_text(view.files_text.into());
                            d.set_bytes_text(view.bytes_text.into());
                        });
                    })
                    .map_err(|e| e.to_string())
                },
                move |outcome| {
                    let (status, error, ok) = match outcome {
                        TaskOutcome::Done(Ok(n)) => (
                            format!("Packed {n} file(s) into {}", out_done.display()),
                            String::new(),
                            true,
                        ),
                        TaskOutcome::Done(Err(e)) => (String::new(), e, false),
                        TaskOutcome::Cancelled => ("Stopped".into(), String::new(), false),
                        TaskOutcome::Panicked(m) => (String::new(), format!("Failed: {m}"), false),
                    };
                    if ok {
                        app_done.set_status(status.clone());
                        app_done.reveal_after_refresh(target_side, &out_done);
                    }
                    app_done.refresh_panes();
                    let _ = weak_done.upgrade_in_event_loop(move |d| {
                        d.set_busy(false);
                        d.set_status(status.into());
                        d.set_error(error.into());
                        if ok {
                            let _ = d.hide();
                        }
                    });
                },
            );
            *task.borrow_mut() = Some(handle);
        }
    });
    let stop = {
        let task = Rc::clone(&task);
        move || {
            if let Some(t) = task.borrow().as_ref() {
                t.cancel();
            }
        }
    };
    dlg.on_stop({
        let stop = stop.clone();
        move || stop()
    });
    dlg.on_cancelled({
        let (weak, stop) = (dlg.as_weak(), stop.clone());
        move || {
            let busy = weak.upgrade().is_some_and(|d| d.get_busy());
            stop();
            if !busy {
                if let Some(d) = weak.upgrade() {
                    let _ = d.hide();
                }
            }
        }
    });
    dlg.window().on_close_requested({
        let stop = stop.clone();
        move || {
            stop();
            slint::CloseRequestResponse::HideWindow
        }
    });
    dlg.show().map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, is_dir: bool) -> ArchiveEntry {
        ArchiveEntry {
            path: path.into(),
            is_dir,
            size: 10,
            mtime: Some(0),
        }
    }

    fn browse() -> Browse {
        let mut b = Browse {
            entries: vec![
                entry("docs", true),
                entry("docs/a.txt", false),
                entry("docs/b.md", false),
                entry("src/main.rs", false),
            ],
            ..Browse::default()
        };
        b.refilter();
        b
    }

    #[test]
    fn pack_view_shows_percentages_and_counts() {
        let v = pack_view(&PackProgress {
            name: "proj/big.bin".into(),
            file_done: 50,
            file_size: 200,
            total_done: 1050,
            total_size: 2000,
            files_done: 3,
            files_total: 7,
        });
        assert_eq!(
            (v.file_percent.as_str(), v.total_percent.as_str()),
            ("25%", "52%")
        );
        assert!(v.multi);
        assert_eq!(v.files_text, "3 / 7 file(s)");
        let one = pack_view(&PackProgress {
            files_total: 1,
            ..PackProgress::default()
        });
        assert!(!one.multi);
        assert_eq!(one.file_percent, "0%");
        // only folders: counted by files, never divides by zero
        let empty = pack_view(&PackProgress {
            files_done: 1,
            files_total: 2,
            ..PackProgress::default()
        });
        assert_eq!(empty.total_percent, "50%");
    }

    #[test]
    fn nothing_ticked_means_everything() {
        let b = browse();
        assert_eq!(b.picked_files(), 3);
        assert_eq!(extract_label(0, 3), "Extract all");
        assert!(b.rows(0).iter().all(|r| !r.picked));
    }

    #[test]
    fn a_ticked_folder_takes_its_content() {
        let mut b = browse();
        b.toggle(0); // docs
        assert_eq!(b.picked_files(), 2);
        let rows = b.rows(0);
        assert_eq!(
            rows.iter().map(|r| r.picked).collect::<Vec<_>>(),
            [true, true, true, false]
        );
        assert_eq!(rows[0].name, "docs/");
        assert_eq!(extract_label(1, 2), "Extract 2 file(s)");
        b.toggle(0);
        assert_eq!(b.picked_files(), 3, "unticked again");
    }

    #[test]
    fn the_filter_narrows_the_rows_and_toggles_follow_them() {
        let mut b = browse();
        b.filter = "MAIN".into();
        b.refilter();
        assert_eq!(b.visible, vec![3]);
        b.toggle(0);
        assert!(b.picked.contains("src/main.rs"));
        b.toggle(7); // out of range: ignored
        assert_eq!(b.picked.len(), 1);
    }

    #[test]
    fn formats_and_targets_for_packing() {
        let d = std::env::temp_dir().join(format!("tg-archive-ui-{}", std::process::id()));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("f.txt"), b"x").unwrap();
        assert!(pack_formats(&[d.join("f.txt")]).contains(&ArchiveKind::Gz));
        assert!(!pack_formats(&[d.join("sub")]).contains(&ArchiveKind::Gz));
        assert!(!pack_formats(&[d.join("f.txt"), d.join("sub")]).contains(&ArchiveKind::Gz));

        assert!(pack_target_error(&d.join("new.zip")).is_none());
        assert!(pack_target_error(&d.join("f.txt"))
            .unwrap()
            .contains("already"));
        assert!(pack_target_error(&d.join("nope/x.zip"))
            .unwrap()
            .starts_with("Folder"));
        // the path field: relative texts go to the default folder, the extension is added once
        assert_eq!(
            pack_path("backup", &d, ArchiveKind::TarGz),
            d.join("backup.tar.gz")
        );
        assert_eq!(
            pack_path(" /var/tmp/x.zip ", &d, ArchiveKind::Zip),
            PathBuf::from("/var/tmp/x.zip")
        );
        assert_eq!(
            pack_path("sub/y", &d, ArchiveKind::SevenZ),
            d.join("sub/y.7z")
        );
        assert_eq!(
            retarget_extension("/a/b.zip", ArchiveKind::Zip, ArchiveKind::TarGz),
            "/a/b.tar.gz"
        );
        assert_eq!(
            retarget_extension("/a/b.tar.gz", ArchiveKind::TarGz, ArchiveKind::Gz),
            "/a/b.gz"
        );
        assert_eq!(
            retarget_extension("/a/b", ArchiveKind::Zip, ArchiveKind::SevenZ),
            "/a/b"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn done_text_mentions_what_was_left_alone() {
        let p = Path::new("/x/out");
        assert_eq!(extract_done_text(3, 0, p), "Extracted 3 file(s) to /x/out");
        assert!(extract_done_text(3, 2, p).contains("2 left alone"));
    }

    #[test]
    fn only_a_single_archive_file_is_a_target() {
        let d = std::env::temp_dir().join(format!("tg-archive-ui-t-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.zip"), b"x").unwrap();
        std::fs::write(d.join("b.txt"), b"x").unwrap();
        let ctx = |cursor: &str, marked: Vec<PathBuf>| ActionContext {
            active_pane: PaneSide::Left,
            cwd: d.clone(),
            other_cwd: d.clone(),
            cursor: Some(d.join(cursor)),
            marked,
        };
        assert_eq!(archive_target(&ctx("a.zip", vec![])), Some(d.join("a.zip")));
        assert_eq!(archive_target(&ctx("b.txt", vec![])), None);
        assert_eq!(
            archive_target(&ctx("a.zip", vec![d.join("a.zip"), d.join("b.txt")])),
            None
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
