//! Compare directories (Shift+F2): list what differs between the two panes' folders and
//! synchronise them in the chosen direction. The comparing and the synchronising live in
//! `turtlegit_core::dircompare` (copies use the normal copy engine, deletions go to the trash).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use turtlegit_core::actions::{
    Action, ActionError, ActionId, ActionRegistry, Key, KeyBinding, PaneSide,
};
use turtlegit_core::dircompare::{
    compare, describe, execute, item_action, plan_sync, CompareOptions, CompareResult, DiffEntry,
    DiffState, Side, SyncAction, SyncMode,
};
use turtlegit_core::fileops::{DeleteMode, OpSummary};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::{TaskHandle, TaskOutcome};

use crate::app::AppHandle;
use crate::widgets::table::{format_date, human_size};
use crate::{CmpRow, CompareDirsDialog};

pub const COMPARE: ActionId = ActionId("tools.compare-dirs");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(COMPARE, "Compare directories...", move |ctx| {
        let (left, right) = if ctx.active_pane == PaneSide::Left {
            (ctx.cwd.clone(), ctx.other_cwd.clone())
        } else {
            (ctx.other_cwd.clone(), ctx.cwd.clone())
        };
        open_dialog(&app, left, right).map_err(ActionError::Failed)
    })
    .with_shortcut(KeyBinding {
        key: Key::F(2),
        ctrl: false,
        alt: false,
        shift: true,
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {COMPARE}: {e}");
    }
}

// ------------------------------------------------------------ pure logic ---

fn side_text(side: Option<Side>, utc_offset: i64) -> String {
    match side {
        None => "\u{2014}".to_string(),
        Some(s) if s.is_dir => "<DIR>".to_string(),
        Some(s) => {
            let t = if s.mtime >= 0 {
                UNIX_EPOCH + Duration::from_secs(s.mtime as u64)
            } else {
                UNIX_EPOCH
            };
            format!("{}  {}", human_size(s.size), format_date(t, utc_offset))
        }
    }
}

/// The list row of an entry with the action the current mode takes for it.
pub fn row_of(e: &DiffEntry, action: Option<SyncAction>, include: bool, utc_offset: i64) -> CmpRow {
    let mut name = e.rel.to_string_lossy().into_owned();
    if e.left.is_some_and(|s| s.is_dir) || e.right.is_some_and(|s| s.is_dir) {
        name.push('/');
    }
    CmpRow {
        name: name.into(),
        left: side_text(e.left, utc_offset).into(),
        right: side_text(e.right, utc_offset).into(),
        state: e.state.label().into(),
        action: action.map_or("", SyncAction::symbol).into(),
        include,
        kind: match e.state {
            DiffState::LeftOnly | DiffState::LeftNewer => 0,
            DiffState::RightOnly | DiffState::RightNewer => 1,
            _ => 2,
        },
    }
}

pub fn rows_for(
    entries: &[DiffEntry],
    include: &[bool],
    mode: SyncMode,
    utc_offset: i64,
) -> Vec<CmpRow> {
    let ops = plan_sync(entries, &vec![true; entries.len()], mode);
    entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let action = ops.iter().find(|(k, _)| *k == i).map(|(_, a)| *a);
            row_of(
                e,
                action,
                include.get(i).copied().unwrap_or(true),
                utc_offset,
            )
        })
        .collect()
}

pub fn compare_summary(r: &CompareResult) -> String {
    let diffs = match r.entries.len() {
        0 => "No differences".to_string(),
        1 => "1 difference".to_string(),
        n => format!("{n} differences"),
    };
    let stopped = if r.cancelled { " (stopped)" } else { "" };
    let skipped = if r.unreadable > 0 {
        format!(", {} unreadable", r.unreadable)
    } else {
        String::new()
    };
    format!("{diffs}{stopped}; {} identical{skipped}", r.identical)
}

pub fn sync_summary(s: &OpSummary) -> String {
    if s.failed.is_empty() {
        format!("Synchronized: {} item(s) done", s.done)
    } else {
        let (path, why) = &s.failed[0];
        format!(
            "{} done, {} failed (first: {}: {why})",
            s.done,
            s.failed.len(),
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        )
    }
}

pub fn options_of(recursive: bool, by_content: bool, hidden: bool) -> CompareOptions {
    CompareOptions {
        recursive,
        by_content,
        include_hidden: hidden,
        ..Default::default()
    }
}

/// What a menu entry of the list does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// Sync entry `.0` only, with this action.
    SyncItem(usize, SyncAction),
    /// Show the two versions of the file side by side.
    CompareFiles(usize),
}

fn action_words(a: SyncAction) -> &'static str {
    match a {
        SyncAction::CopyToRight => "copy to the right",
        SyncAction::CopyToLeft => "copy to the left",
        SyncAction::DeleteRight => "delete on the right",
        SyncAction::DeleteLeft => "delete on the left",
    }
}

/// The entries `(label, enabled)` and what they do, for the right-clicked entry `i`.
fn menu_choices(i: usize, e: &DiffEntry, mode: SyncMode) -> (Vec<(String, bool)>, Vec<Choice>) {
    let mut labels = Vec::new();
    let mut choices = Vec::new();
    if let Some(a) = item_action(e.state, mode) {
        labels.push((format!("Sync this item only ({})", action_words(a)), true));
        choices.push(Choice::SyncItem(i, a));
    }
    let both_files = matches!((e.left, e.right), (Some(l), Some(r)) if !l.is_dir && !r.is_dir);
    if both_files {
        labels.push(("Compare contents side-by-side".to_string(), true));
        choices.push(Choice::CompareFiles(i));
    }
    (labels, choices)
}

/// The question before synchronising `ops`.
fn confirm_text(ops: &[(usize, SyncAction)]) -> String {
    let mut text = format!("{}.", describe(ops));
    if ops
        .iter()
        .any(|(_, a)| matches!(a, SyncAction::DeleteLeft | SyncAction::DeleteRight))
    {
        text.push_str(" Deleted items go to the trash.");
    }
    text
}

// ---------------------------------------------------------------- dialog ---

struct Cmp {
    left: PathBuf,
    right: PathBuf,
    entries: Vec<DiffEntry>,
    include: Vec<bool>,
}

type Mailbox<T> = Arc<Mutex<Option<T>>>;

fn open_dialog(app: &AppHandle, left: PathBuf, right: PathBuf) -> Result<(), String> {
    let dlg = crate::theme::themed(CompareDirsDialog::new()).map_err(|e| e.to_string())?;
    let modes: Vec<SharedString> = SyncMode::ALL.iter().map(|m| m.label().into()).collect();
    dlg.set_mode_names(ModelRc::new(VecModel::from(modes)));
    dlg.set_left_path(left.to_string_lossy().into_owned().into());
    dlg.set_right_path(right.to_string_lossy().into_owned().into());
    let offset = crate::pane::local_utc_offset_secs();
    let model = Rc::new(VecModel::<CmpRow>::default());
    dlg.set_rows(ModelRc::from(Rc::clone(&model)));
    let st = Rc::new(RefCell::new(Cmp {
        left,
        right,
        entries: Vec::new(),
        include: Vec::new(),
    }));
    let task: Rc<RefCell<Option<TaskHandle>>> = Rc::default();
    let compare_box: Mailbox<Result<CompareResult, String>> = Arc::default();
    let sync_box: Mailbox<OpSummary> = Arc::default();
    // what the open confirmation will do
    let pending: Rc<RefCell<Vec<(usize, SyncAction)>>> = Rc::default();

    let mode_of = |d: &CompareDirsDialog| {
        usize::try_from(d.get_mode_index())
            .ok()
            .and_then(|i| SyncMode::ALL.get(i).copied())
            .unwrap_or(SyncMode::LeftToRight)
    };
    let refresh = {
        let (weak, st, model) = (dlg.as_weak(), Rc::clone(&st), Rc::clone(&model));
        Rc::new(move || {
            let Some(d) = weak.upgrade() else { return };
            let s = st.borrow();
            let mode = mode_of(&d);
            model.set_vec(rows_for(&s.entries, &s.include, mode, offset));
            d.set_can_sync(!plan_sync(&s.entries, &s.include, mode).is_empty());
        })
    };

    dlg.on_compare({
        let (weak, st, task, mailbox, app) = (
            dlg.as_weak(),
            Rc::clone(&st),
            Rc::clone(&task),
            Arc::clone(&compare_box),
            app.clone(),
        );
        move || {
            let Some(d) = weak.upgrade() else { return };
            if d.get_busy() {
                return;
            }
            let (l, r) = (
                PathBuf::from(d.get_left_path().trim()),
                PathBuf::from(d.get_right_path().trim()),
            );
            let opts = options_of(d.get_recursive(), d.get_by_content(), d.get_hidden());
            for (name, p) in [("Left", &l), ("Right", &r)] {
                if !p.is_dir() {
                    d.set_error(format!("{name}: {} is not a folder", p.display()).into());
                    return;
                }
            }
            d.set_error("".into());
            d.set_busy(true);
            d.set_status("Comparing...".into());
            {
                let mut s = st.borrow_mut();
                s.left = l.clone();
                s.right = r.clone();
            }
            let (weak_p, weak_d, mailbox) = (weak.clone(), weak.clone(), Arc::clone(&mailbox));
            let handle = app.runner.spawn(
                "compare-dirs",
                move |ctx| {
                    let last = std::cell::Cell::new(Instant::now());
                    compare(&l, &r, &opts, &|| ctx.is_cancelled(), &mut |n| {
                        if last.get().elapsed() > Duration::from_millis(150) {
                            last.set(Instant::now());
                            let _ = weak_p.upgrade_in_event_loop(move |d| {
                                d.set_status(format!("Comparing... {n} entries").into());
                            });
                        }
                    })
                },
                move |outcome| {
                    let result = match outcome {
                        TaskOutcome::Done(r) => r,
                        TaskOutcome::Cancelled => Err("Stopped".to_string()),
                        TaskOutcome::Panicked(m) => Err(format!("Failed: {m}")),
                    };
                    *mailbox.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                    let _ = weak_d.upgrade_in_event_loop(|d| d.invoke_done_comparing());
                },
            );
            *task.borrow_mut() = Some(handle);
        }
    });
    dlg.on_done_comparing({
        let (weak, st, mailbox, refresh) = (
            dlg.as_weak(),
            Rc::clone(&st),
            Arc::clone(&compare_box),
            Rc::clone(&refresh),
        );
        move || {
            let Some(d) = weak.upgrade() else { return };
            d.set_busy(false);
            let result = mailbox.lock().unwrap_or_else(|e| e.into_inner()).take();
            match result {
                Some(Ok(r)) => {
                    d.set_status(compare_summary(&r).into());
                    d.set_error("".into());
                    let mut s = st.borrow_mut();
                    s.include = vec![true; r.entries.len()];
                    s.entries = r.entries;
                    d.set_cursor(-1);
                    drop(s);
                    refresh();
                    d.invoke_focus_list();
                }
                Some(Err(e)) => {
                    d.set_status("".into());
                    d.set_error(e.into());
                }
                None => {}
            }
        }
    });
    dlg.on_stop({
        let task = Rc::clone(&task);
        move || {
            if let Some(t) = task.borrow_mut().take() {
                t.cancel();
            }
        }
    });
    dlg.on_mode_changed({
        let refresh = Rc::clone(&refresh);
        move || refresh()
    });
    dlg.on_toggle({
        let (st, refresh) = (Rc::clone(&st), Rc::clone(&refresh));
        move |i| {
            if let Ok(i) = usize::try_from(i) {
                if let Some(flag) = st.borrow_mut().include.get_mut(i) {
                    *flag = !*flag;
                }
                refresh();
            }
        }
    });
    dlg.on_show_in_panes({
        let (st, app) = (Rc::clone(&st), app.clone());
        move |i| {
            let s = st.borrow();
            let Some(e) = usize::try_from(i).ok().and_then(|i| s.entries.get(i)) else {
                return;
            };
            // each pane shows its side's folder (the item's own folder when it exists there)
            let show = |root: &Path, side: PaneSide, present: bool| {
                let p = root.join(&e.rel);
                if present {
                    app.goto(side, &p);
                } else {
                    app.goto(side, p.parent().unwrap_or(root));
                }
            };
            show(&s.left, PaneSide::Left, e.left.is_some());
            show(&s.right, PaneSide::Right, e.right.is_some());
        }
    });
    dlg.on_sync_clicked({
        let (weak, st, pending) = (dlg.as_weak(), Rc::clone(&st), Rc::clone(&pending));
        move || {
            let Some(d) = weak.upgrade() else { return };
            let ops = plan_sync(&st.borrow().entries, &st.borrow().include, mode_of(&d));
            d.set_confirm_text(confirm_text(&ops).into());
            *pending.borrow_mut() = ops;
            d.set_confirm_visible(true);
        }
    });
    // right click: sync this item only, and compare the two versions of a file side by side
    let shown: Rc<RefCell<Vec<Choice>>> = Rc::default();
    dlg.on_row_context({
        let (weak, st, shown) = (dlg.as_weak(), Rc::clone(&st), Rc::clone(&shown));
        move |i, x, y| {
            let Some(d) = weak.upgrade() else { return };
            let (labels, choices) = {
                let s = st.borrow();
                let Some(e) = usize::try_from(i).ok().and_then(|i| s.entries.get(i)) else {
                    return;
                };
                menu_choices(usize::try_from(i).unwrap_or(0), e, mode_of(&d))
            };
            if choices.is_empty() {
                return;
            }
            let items = crate::dialog_menu::simple_items(&labels);
            d.set_menu_items(crate::dialog_menu::to_model(&items));
            d.set_menu_sub_items(crate::dialog_menu::to_model(&[]));
            d.set_menu_x(x);
            d.set_menu_y(y);
            d.set_menu_visible(true);
            *shown.borrow_mut() = choices;
        }
    });
    dlg.on_menu_activated({
        let (weak, st, shown, pending, app) = (
            dlg.as_weak(),
            Rc::clone(&st),
            Rc::clone(&shown),
            Rc::clone(&pending),
            app.clone(),
        );
        move |slot| {
            let Some(d) = weak.upgrade() else { return };
            d.set_menu_visible(false);
            d.invoke_focus_list();
            let choice = shown.borrow().get(slot.max(0) as usize).copied();
            let s = st.borrow();
            match choice {
                Some(Choice::SyncItem(i, action)) => {
                    let ops = vec![(i, action)];
                    d.set_confirm_text(confirm_text(&ops).into());
                    *pending.borrow_mut() = ops;
                    d.set_confirm_visible(true);
                }
                Some(Choice::CompareFiles(i)) => {
                    if let Some(e) = s.entries.get(i) {
                        crate::features::git_diff::open_compare_files(
                            &app,
                            &s.left.join(&e.rel),
                            &s.right.join(&e.rel),
                        );
                    }
                }
                None => {}
            }
        }
    });
    dlg.on_menu_dismissed({
        let weak = dlg.as_weak();
        move || {
            if let Some(d) = weak.upgrade() {
                d.set_menu_visible(false);
                d.invoke_focus_list();
            }
        }
    });
    dlg.on_menu_submenu(|_| {});
    dlg.on_sync_cancelled({
        let weak = dlg.as_weak();
        move || {
            if let Some(d) = weak.upgrade() {
                d.set_confirm_visible(false);
            }
        }
    });
    dlg.on_sync_accepted({
        let (weak, st, task, mailbox, app, pending) = (
            dlg.as_weak(),
            Rc::clone(&st),
            Rc::clone(&task),
            Arc::clone(&sync_box),
            app.clone(),
            Rc::clone(&pending),
        );
        move || {
            let Some(d) = weak.upgrade() else { return };
            d.set_confirm_visible(false);
            let (entries, ops, left, right) = {
                let s = st.borrow();
                let ops = std::mem::take(&mut *pending.borrow_mut());
                (s.entries.clone(), ops, s.left.clone(), s.right.clone())
            };
            if ops.is_empty() {
                return;
            }
            d.set_busy(true);
            d.set_status("Synchronizing...".into());
            let (weak_d, mailbox) = (weak.clone(), Arc::clone(&mailbox));
            let handle = app.runner.spawn(
                "sync-dirs",
                move |ctx| execute(&left, &right, &entries, &ops, DeleteMode::Trash, ctx),
                move |outcome| {
                    let summary = match outcome {
                        TaskOutcome::Done(s) => s,
                        _ => OpSummary {
                            failed: vec![(PathBuf::from("synchronize"), "stopped".into())],
                            ..Default::default()
                        },
                    };
                    *mailbox.lock().unwrap_or_else(|e| e.into_inner()) = Some(summary);
                    let _ = weak_d.upgrade_in_event_loop(|d| d.invoke_done_syncing());
                },
            );
            *task.borrow_mut() = Some(handle);
        }
    });
    dlg.on_done_syncing({
        let (weak, mailbox, app) = (dlg.as_weak(), Arc::clone(&sync_box), app.clone());
        move || {
            let Some(d) = weak.upgrade() else { return };
            d.set_busy(false);
            if let Some(s) = mailbox.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let text = sync_summary(&s);
                app.set_status(text.clone());
                app.refresh_panes();
                // compare again: what is left (and whether it worked) shows in the list
                d.invoke_compare();
                d.set_status(text.into());
            }
        }
    });
    dlg.on_cancelled({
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
    dlg.show().map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(size: u64, mtime: i64) -> Option<Side> {
        Some(Side {
            size,
            mtime,
            is_dir: false,
        })
    }

    #[test]
    fn rows_show_sides_state_and_action() {
        let e = DiffEntry {
            rel: "a/b.txt".into(),
            left: side(2048, 1_700_000_000),
            right: None,
            state: DiffState::LeftOnly,
        };
        let r = row_of(&e, Some(SyncAction::CopyToRight), true, 0);
        assert_eq!(r.name, "a/b.txt");
        assert_eq!(r.left, "2.0 KiB  2023-11-14 22:13");
        assert_eq!(r.right, "\u{2014}");
        assert_eq!(
            (r.state.as_str(), r.action.as_str(), r.kind),
            ("only left", "\u{2192}", 0)
        );
        let dir = DiffEntry {
            rel: "d".into(),
            left: Some(Side {
                size: 0,
                mtime: 0,
                is_dir: true,
            }),
            right: None,
            state: DiffState::LeftOnly,
        };
        let r = row_of(&dir, None, false, 0);
        assert_eq!(
            (r.name.as_str(), r.left.as_str(), r.action.as_str()),
            ("d/", "<DIR>", "")
        );
        assert!(!r.include);
    }

    #[test]
    fn rows_follow_the_mode() {
        let entries = vec![
            DiffEntry {
                rel: "x".into(),
                left: side(1, 10),
                right: None,
                state: DiffState::LeftOnly,
            },
            DiffEntry {
                rel: "y".into(),
                left: None,
                right: side(1, 10),
                state: DiffState::RightOnly,
            },
        ];
        let rows = rows_for(&entries, &[true, true], SyncMode::LeftToRight, 0);
        assert_eq!(
            (rows[0].action.as_str(), rows[1].action.as_str()),
            ("\u{2192}", "")
        );
        let rows = rows_for(&entries, &[true, true], SyncMode::MirrorLeftToRight, 0);
        assert_eq!(rows[1].action, "\u{2715} right");
    }

    #[test]
    fn summaries() {
        let r = CompareResult {
            entries: Vec::new(),
            identical: 4,
            unreadable: 1,
            cancelled: false,
        };
        assert_eq!(
            compare_summary(&r),
            "No differences; 4 identical, 1 unreadable"
        );
        let ok = OpSummary {
            done: 3,
            ..Default::default()
        };
        assert_eq!(sync_summary(&ok), "Synchronized: 3 item(s) done");
        let bad = OpSummary {
            done: 1,
            failed: vec![("/x/f.txt".into(), "denied".into())],
            ..Default::default()
        };
        assert_eq!(
            sync_summary(&bad),
            "1 done, 1 failed (first: f.txt: denied)"
        );
    }

    #[test]
    fn the_menu_depends_on_where_the_item_exists() {
        let file = |size| {
            Some(Side {
                size,
                mtime: 5,
                is_dir: false,
            })
        };
        let only_left = DiffEntry {
            rel: "a".into(),
            left: file(1),
            right: None,
            state: DiffState::LeftOnly,
        };
        let (labels, choices) = menu_choices(3, &only_left, SyncMode::LeftToRight);
        assert_eq!(labels.len(), 1, "only the sync entry: {labels:?}");
        assert_eq!(
            choices,
            [Choice::SyncItem(3, SyncAction::CopyToRight)],
            "one item, toward the side that lacks it"
        );
        assert!(labels[0].0.starts_with("Sync this item only"));
        let both = DiffEntry {
            rel: "a".into(),
            left: file(1),
            right: file(2),
            state: DiffState::LeftNewer,
        };
        let (_, choices) = menu_choices(0, &both, SyncMode::LeftToRight);
        assert_eq!(
            choices,
            [
                Choice::SyncItem(0, SyncAction::CopyToRight),
                Choice::CompareFiles(0)
            ]
        );
        // folders have nothing to compare side by side
        let dirs = DiffEntry {
            left: Some(Side {
                size: 0,
                mtime: 1,
                is_dir: true,
            }),
            right: Some(Side {
                size: 0,
                mtime: 2,
                is_dir: true,
            }),
            ..both
        };
        assert!(!menu_choices(0, &dirs, SyncMode::TwoWay)
            .1
            .contains(&Choice::CompareFiles(0)));
    }
}
