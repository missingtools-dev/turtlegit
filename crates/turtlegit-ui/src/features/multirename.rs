//! Multi-rename (Ctrl+M): rename the marked files (or the one under the cursor) by masks,
//! search/replace, case and counter, with a live preview. The rules live in
//! `turtlegit_core::multirename`; this file is the dialog around them. The last rename can be
//! undone (also after the dialog was closed).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::multirename::{
    apply, can_apply, plan, undo, validate, CaseMode, ItemStatus, RenameItem, RenameOptions,
    UndoRecord,
};

use crate::app::AppHandle;
use crate::{MultiRenameDialog, RenameRow};

pub const RENAME: ActionId = ActionId("file.multirename");
pub const UNDO: ActionId = ActionId("file.multirename-undo");

thread_local! {
    /// The names the last multi-rename changed (UI thread only).
    static LAST: RefCell<Option<UndoRecord>> = const { RefCell::new(None) };
}

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let open = app.clone();
    let rename = Action::new(RENAME, "Multi-rename...", move |ctx| {
        let files = renamable(&ctx.targets());
        if files.is_empty() {
            return Err(ActionError::Failed("Nothing to rename".into()));
        }
        open_dialog(&open, files).map_err(ActionError::Failed)
    })
    .enabled_when(|ctx: &ActionContext| !renamable(&ctx.targets()).is_empty())
    .with_shortcut(KeyBinding::ctrl(Key::Char('m')));
    let again = app.clone();
    let undo_action = Action::new(UNDO, "Undo last multi-rename", move |_| undo_last(&again))
        .enabled_when(|_: &ActionContext| LAST.with(|l| l.borrow().is_some()));
    for a in [rename, undo_action] {
        let id = a.id;
        if let Err(e) = actions.register(a) {
            tracing::warn!("cannot register {id}: {e}");
        }
    }
}

// ------------------------------------------------------------ pure logic ---

/// The paths that can be renamed (existing, with a file name).
pub fn renamable(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|p| p.file_name().is_some() && std::fs::symlink_metadata(p).is_ok())
        .cloned()
        .collect()
}

/// Options from the dialog fields; unreadable counter numbers fall back to 1.
#[allow(clippy::too_many_arguments)]
pub fn options_of(
    name_mask: &str,
    ext_mask: &str,
    search: &str,
    replace: &str,
    regex: bool,
    case_sensitive: bool,
    case_index: i32,
    counter: (&str, &str, &str),
    utc_offset_secs: i64,
) -> RenameOptions {
    let num = |s: &str, default: i64| s.trim().parse::<i64>().unwrap_or(default);
    RenameOptions {
        name_mask: name_mask.to_string(),
        ext_mask: ext_mask.to_string(),
        search: search.to_string(),
        replace: replace.to_string(),
        regex,
        case_sensitive,
        case_mode: usize::try_from(case_index)
            .ok()
            .and_then(|i| CaseMode::ALL.get(i).copied())
            .unwrap_or_default(),
        counter_start: num(counter.0, 1),
        counter_step: num(counter.1, 1),
        counter_digits: usize::try_from(num(counter.2, 1)).unwrap_or(1).clamp(1, 12),
        utc_offset_secs,
    }
}

/// The list rows for a plan.
pub fn rows_of(items: &[RenameItem]) -> Vec<RenameRow> {
    items
        .iter()
        .map(|i| {
            let (state, note) = match &i.status {
                ItemStatus::Unchanged => (0, String::new()),
                ItemStatus::Ready => (1, String::new()),
                ItemStatus::Conflict(why) => (2, why.clone()),
            };
            RenameRow {
                old: i.old.clone().into(),
                new: i.new.clone().into(),
                note: note.into(),
                state,
            }
        })
        .collect()
}

/// Status line under the preview.
pub fn summary(items: &[RenameItem]) -> String {
    let ready = items
        .iter()
        .filter(|i| i.status == ItemStatus::Ready)
        .count();
    let conflicts = items
        .iter()
        .filter(|i| matches!(i.status, ItemStatus::Conflict(_)))
        .count();
    let total = items.len();
    match (ready, conflicts) {
        (_, c) if c > 0 => format!("{c} of {total} names conflict: fix them to rename"),
        (0, _) => format!("{total} file(s); no name changes yet"),
        (n, _) => format!("{n} of {total} file(s) will be renamed"),
    }
}

fn undo_last(app: &AppHandle) -> Result<(), ActionError> {
    let Some(rec) = LAST.with(|l| l.borrow().clone()) else {
        return Err(ActionError::Failed("Nothing to undo".into()));
    };
    match undo(&rec) {
        Ok(()) => {
            LAST.with(|l| *l.borrow_mut() = None);
            app.set_status(format!(
                "Undone: {} file(s) have their old names again",
                rec.len()
            ));
            app.refresh_panes();
            Ok(())
        }
        Err(e) => Err(ActionError::Failed(e.to_string())),
    }
}

// ---------------------------------------------------------------- dialog ---

fn open_dialog(app: &AppHandle, files: Vec<PathBuf>) -> Result<(), String> {
    let dlg = crate::theme::themed(MultiRenameDialog::new()).map_err(|e| e.to_string())?;
    let names: Vec<SharedString> = CaseMode::ALL.iter().map(|m| m.label().into()).collect();
    dlg.set_case_names(ModelRc::new(VecModel::from(names)));
    let offset = crate::pane::local_utc_offset_secs();
    let model = Rc::new(VecModel::<RenameRow>::default());
    dlg.set_rows(ModelRc::from(Rc::clone(&model)));
    let current: Rc<RefCell<Vec<RenameItem>>> = Rc::default();

    let recompute = {
        let (weak, model, current, files) = (
            dlg.as_weak(),
            Rc::clone(&model),
            Rc::clone(&current),
            files.clone(),
        );
        Rc::new(move || {
            let Some(d) = weak.upgrade() else { return };
            let opts = options_of(
                &d.get_name_mask(),
                &d.get_ext_mask(),
                &d.get_search(),
                &d.get_replace(),
                d.get_regex(),
                d.get_case_sensitive(),
                d.get_case_index(),
                (
                    d.get_counter_start().as_str(),
                    d.get_counter_step().as_str(),
                    d.get_counter_digits().as_str(),
                ),
                offset,
            );
            let error = validate(&opts).err().unwrap_or_default();
            let items = plan(&files, &opts);
            model.set_vec(rows_of(&items));
            d.set_can_rename(error.is_empty() && can_apply(&items));
            d.set_status(summary(&items).into());
            d.set_error(error.into());
            d.set_can_undo(LAST.with(|l| l.borrow().is_some()));
            *current.borrow_mut() = items;
        })
    };
    recompute();

    dlg.on_changed({
        let recompute = Rc::clone(&recompute);
        move || recompute()
    });
    dlg.on_rename({
        let (weak, current, app) = (dlg.as_weak(), Rc::clone(&current), app.clone());
        move || {
            let Some(d) = weak.upgrade() else { return };
            let items = current.borrow().clone();
            match apply(&items) {
                Ok(rec) => {
                    let n = rec.len();
                    LAST.with(|l| *l.borrow_mut() = Some(rec));
                    app.set_status(format!(
                        "Renamed {n} file(s) (Files menu: Undo last multi-rename)"
                    ));
                    app.refresh_panes();
                    let _ = d.hide();
                }
                Err(e) => d.set_error(e.to_string().into()),
            }
        }
    });
    dlg.on_undo({
        let (weak, app, recompute) = (dlg.as_weak(), app.clone(), Rc::clone(&recompute));
        move || {
            let Some(d) = weak.upgrade() else { return };
            match undo_last(&app) {
                Ok(()) => {
                    // the files in the dialog have their old names again
                    let _ = d.hide();
                }
                Err(e) => {
                    d.set_error(e.to_string().into());
                    recompute();
                }
            }
        }
    });
    dlg.on_cancelled({
        let weak = dlg.as_weak();
        move || {
            if let Some(d) = weak.upgrade() {
                let _ = d.hide();
            }
        }
    });
    dlg.show().map_err(|e| e.to_string())?;
    dlg.invoke_focus_first();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_parse_with_fallbacks() {
        let o = options_of(
            "[N]",
            "[E]",
            "a",
            "b",
            true,
            false,
            2,
            ("5", "x", "99"),
            3600,
        );
        assert_eq!(o.case_mode, CaseMode::Upper);
        assert_eq!(
            (o.counter_start, o.counter_step, o.counter_digits),
            (5, 1, 12)
        );
        assert!(o.regex && !o.case_sensitive);
        assert_eq!(o.utc_offset_secs, 3600);
        assert_eq!(
            options_of("", "", "", "", false, true, 99, ("", "", "-3"), 0).case_mode,
            CaseMode::Keep
        );
    }

    #[test]
    fn rows_and_summary_follow_the_plan() {
        let item = |new: &str, status| RenameItem {
            from: PathBuf::from("/x/a"),
            old: "a".into(),
            new: new.into(),
            status,
        };
        let items = vec![
            item("a", ItemStatus::Unchanged),
            item("b", ItemStatus::Ready),
            item("c", ItemStatus::Conflict("taken".into())),
        ];
        let rows = rows_of(&items);
        assert_eq!(rows.iter().map(|r| r.state).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(rows[2].note, "taken");
        assert_eq!(summary(&items), "1 of 3 names conflict: fix them to rename");
        assert_eq!(summary(&items[..2]), "1 of 2 file(s) will be renamed");
        assert_eq!(summary(&items[..1]), "1 file(s); no name changes yet");
    }

    #[test]
    fn only_existing_paths_can_be_renamed() {
        let d = std::env::temp_dir().join(format!("tg-mr-ui-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a"), b"x").unwrap();
        assert_eq!(
            renamable(&[d.join("a"), d.join("missing")]),
            vec![d.join("a")]
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
