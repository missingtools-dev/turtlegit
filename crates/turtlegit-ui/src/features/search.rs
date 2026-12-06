//! Search files (Alt+F7): find files and folders by name (glob or regular expression) and by
//! content, with the results listed while the search runs. Enter or a double click shows the file
//! in the pane that was active. The matching and walking is `turtlegit_core::search`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding, PaneSide,
};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::props::format_size;
use turtlegit_core::search::{
    run, validate, NameMode, SearchEnd, SearchHit, SearchQuery, SearchSummary,
};
use turtlegit_core::tasks::{TaskHandle, TaskOutcome};

use crate::app::AppHandle;
use crate::menuview::FlatMenu;
use crate::{SearchDialog, SearchRow};

pub const FIND: ActionId = ActionId("search.find");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(FIND, "Search files...", move |ctx| {
        // start in the folder under the cursor, else in the pane's folder
        let start = match &ctx.cursor {
            Some(p) if p.is_dir() => p.clone(),
            _ => ctx.cwd.clone(),
        };
        open_dialog(&app, ctx.active_pane, start).map_err(ActionError::Failed)
    })
    .with_shortcut(KeyBinding::alt(Key::F(7)));
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {FIND}: {e}");
    }
}

// ------------------------------------------------------------ pure logic ---

/// The query for the dialog's fields.
pub fn build_query(
    folder: &str,
    name: &str,
    name_regex: bool,
    content: &str,
    content_regex: bool,
    case_sensitive: bool,
    hidden: bool,
) -> SearchQuery {
    let mut q = SearchQuery::new(folder.trim());
    q.name = name.trim().to_string();
    q.name_mode = if name_regex {
        NameMode::Regex
    } else {
        NameMode::Glob
    };
    q.content = content.to_string();
    q.content_is_regex = content_regex;
    q.case_sensitive = case_sensitive;
    q.include_hidden = hidden;
    q
}

/// One list row for a hit (`name` is shown relative to the searched folder).
pub fn row_of(root: &Path, hit: &SearchHit) -> SearchRow {
    let rel = hit.path.strip_prefix(root).unwrap_or(&hit.path);
    let mut name = rel.to_string_lossy().into_owned();
    if hit.is_dir {
        name.push('/');
    }
    SearchRow {
        name: name.into(),
        detail: hit
            .line
            .as_ref()
            .map(|(n, text)| format!("{n}: {text}"))
            .unwrap_or_default()
            .into(),
        size: if hit.is_dir {
            String::new()
        } else {
            format_size(hit.size)
        }
        .into(),
        path: hit.path.to_string_lossy().into_owned().into(),
    }
}

/// Status line after a run.
pub fn summary_text(s: &SearchSummary) -> String {
    let found = match s.hits {
        0 => "Nothing found".to_string(),
        1 => "1 result".to_string(),
        n => format!("{n} results"),
    };
    let tail = match s.end {
        SearchEnd::Finished => String::new(),
        SearchEnd::Cancelled => " (stopped)".to_string(),
        SearchEnd::LimitReached => " (limit reached, refine the search)".to_string(),
    };
    let skipped = if s.unreadable > 0 {
        format!(", {} unreadable", s.unreadable)
    } else {
        String::new()
    };
    format!("{found}{tail}; {} items looked at{skipped}", s.scanned)
}

// ---------------------------------------------------------------- dialog ---

// The result model of the open dialog (set on the UI thread; background batches reach it through
// `upgrade_in_event_loop`, which runs there too).
thread_local! {
    static MODELS: RefCell<Option<Rc<VecModel<SearchRow>>>> = const { RefCell::new(None) };
}

fn open_dialog(app: &AppHandle, side: PaneSide, start: PathBuf) -> Result<(), String> {
    let dlg = crate::theme::themed(SearchDialog::new()).map_err(|e| e.to_string())?;
    let model = Rc::new(VecModel::<SearchRow>::default());
    dlg.set_rows(ModelRc::from(Rc::clone(&model)));
    dlg.set_folder(start.to_string_lossy().into_owned().into());
    let task: Rc<RefCell<Option<TaskHandle>>> = Rc::default();
    // the folder the rows are relative to
    let root: Rc<RefCell<PathBuf>> = Rc::new(RefCell::new(start));

    let stop = {
        let task = Rc::clone(&task);
        move || {
            if let Some(t) = task.borrow_mut().take() {
                t.cancel();
            }
        }
    };

    dlg.on_search({
        let (weak, model, task, root, app) = (
            dlg.as_weak(),
            Rc::clone(&model),
            Rc::clone(&task),
            Rc::clone(&root),
            app.clone(),
        );
        move || {
            let Some(d) = weak.upgrade() else { return };
            if d.get_busy() {
                return;
            }
            let q = build_query(
                &d.get_folder(),
                &d.get_name(),
                d.get_name_regex(),
                &d.get_content(),
                d.get_content_regex(),
                d.get_case_sensitive(),
                d.get_hidden(),
            );
            if q.name.is_empty() && q.content.is_empty() {
                d.set_error("Enter a name or a text to look for".into());
                return;
            }
            if let Err(e) = validate(&q) {
                let e = if e.ends_with("is not a folder") {
                    format!("Folder: {e}")
                } else {
                    e
                };
                d.set_error(e.into());
                return;
            }
            d.set_error("".into());
            d.set_status("Searching...".into());
            d.set_busy(true);
            d.set_cursor(-1);
            model.set_vec(Vec::new());
            *root.borrow_mut() = q.root.clone();

            let pending: Arc<Mutex<Vec<SearchHit>>> = Arc::default();
            let (weak_hits, weak_done) = (weak.clone(), weak.clone());
            let handle = app.runner.spawn(
                "search",
                {
                    let (pending, root) = (Arc::clone(&pending), q.root.clone());
                    move |ctx| {
                        let last = RefCell::new(Instant::now());
                        let flush = |status: Option<String>| {
                            let batch: Vec<SearchHit> = std::mem::take(
                                &mut *pending.lock().unwrap_or_else(|e| e.into_inner()),
                            );
                            let root = root.clone();
                            let _ = weak_hits.upgrade_in_event_loop(move |d| {
                                if let Some(m) = MODELS.with(|c| c.borrow().clone()) {
                                    for h in &batch {
                                        m.push(row_of(&root, h));
                                    }
                                }
                                if let Some(s) = status {
                                    d.set_status(s.into());
                                }
                            });
                            *last.borrow_mut() = Instant::now();
                        };
                        let due = || last.borrow().elapsed() > Duration::from_millis(150);
                        let result = run(
                            &q,
                            &|| ctx.is_cancelled(),
                            &mut |h| {
                                pending.lock().unwrap_or_else(|e| e.into_inner()).push(h);
                                if due() {
                                    flush(None);
                                }
                            },
                            &mut |n, dir| {
                                if due() {
                                    let shown = dir.to_string_lossy().into_owned();
                                    flush(Some(format!("Searching... {n} looked at, in {shown}")));
                                }
                            },
                        );
                        flush(None);
                        result
                    }
                },
                move |outcome| {
                    let text = match outcome {
                        TaskOutcome::Done(Ok(s)) => (summary_text(&s), String::new()),
                        TaskOutcome::Done(Err(e)) => (String::new(), e),
                        TaskOutcome::Cancelled => ("Stopped".into(), String::new()),
                        TaskOutcome::Panicked(m) => (String::new(), format!("Failed: {m}")),
                    };
                    let _ = weak_done.upgrade_in_event_loop(move |d| {
                        d.set_busy(false);
                        d.set_status(text.0.into());
                        d.set_error(text.1.into());
                        if d.get_rows().row_count() > 0 {
                            d.invoke_focus_list();
                            if d.get_cursor() < 0 {
                                d.set_cursor(0);
                            }
                        }
                    });
                },
            );
            *task.borrow_mut() = Some(handle);
        }
    });
    MODELS.with(|c| *c.borrow_mut() = Some(Rc::clone(&model)));

    dlg.on_stop({
        let stop = stop.clone();
        move || stop()
    });
    dlg.on_pick({
        let (weak, app, stop) = (dlg.as_weak(), app.clone(), stop.clone());
        move |i| {
            let Some(d) = weak.upgrade() else { return };
            let Some(row) = usize::try_from(i)
                .ok()
                .and_then(|i| d.get_rows().row_data(i))
            else {
                return;
            };
            stop();
            app.goto(side, Path::new(row.path.as_str()));
            let _ = d.hide();
        }
    });
    // right click on a hit: the same menu as for that file in a pane
    let shown: Rc<RefCell<Option<(FlatMenu, ActionContext)>>> = Rc::default();
    dlg.on_row_context({
        let (weak, shown) = (dlg.as_weak(), Rc::clone(&shown));
        move |i, x, y| {
            let Some(d) = weak.upgrade() else { return };
            let Some(row) = usize::try_from(i)
                .ok()
                .and_then(|i| d.get_rows().row_data(i))
            else {
                return;
            };
            let Some((flat, ctx)) = crate::dialog_menu::menu_for(Path::new(row.path.as_str()))
            else {
                return;
            };
            d.set_menu_items(crate::dialog_menu::to_model(&flat.top));
            d.set_menu_sub_items(crate::dialog_menu::to_model(&[]));
            d.set_menu_x(x);
            d.set_menu_y(y);
            d.set_menu_visible(true);
            *shown.borrow_mut() = Some((flat, ctx));
        }
    });
    dlg.on_menu_submenu({
        let (weak, shown) = (dlg.as_weak(), Rc::clone(&shown));
        move |slot| {
            let Some(d) = weak.upgrade() else { return };
            let sub = shown
                .borrow()
                .as_ref()
                .and_then(|(flat, _)| flat.subs.get(slot.max(0) as usize).cloned());
            if let Some(sub) = sub {
                d.set_menu_sub_items(crate::dialog_menu::to_model(&sub));
            }
        }
    });
    dlg.on_menu_activated({
        let (weak, shown) = (dlg.as_weak(), Rc::clone(&shown));
        move |slot| {
            if let Some(d) = weak.upgrade() {
                d.set_menu_visible(false);
                d.invoke_focus_list();
            }
            let picked = shown.borrow_mut().take();
            if let Some((flat, ctx)) = picked {
                if let Some(id) = flat.actions.get(slot.max(0) as usize) {
                    crate::dialog_menu::invoke(*id, &ctx);
                }
            }
        }
    });
    dlg.on_menu_dismissed({
        let (weak, shown) = (dlg.as_weak(), Rc::clone(&shown));
        move || {
            *shown.borrow_mut() = None;
            if let Some(d) = weak.upgrade() {
                d.set_menu_visible(false);
                d.invoke_focus_list();
            }
        }
    });
    dlg.on_cancelled({
        let (weak, stop) = (dlg.as_weak(), stop.clone());
        move || {
            let busy = weak.upgrade().is_some_and(|d| d.get_busy());
            stop();
            // Esc stops a running search first, a second one closes the window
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
    dlg.invoke_focus_first();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_follows_the_fields() {
        let q = build_query(" /tmp ", " *.rs ", false, "fn", true, true, true);
        assert_eq!(q.root, PathBuf::from("/tmp"));
        assert_eq!(q.name, "*.rs");
        assert_eq!(q.name_mode, NameMode::Glob);
        assert!(q.content_is_regex && q.case_sensitive && q.include_hidden);
        assert_eq!(
            build_query("/", "x", true, "", false, false, false).name_mode,
            NameMode::Regex
        );
    }

    #[test]
    fn rows_are_relative_and_folders_end_with_a_slash() {
        let root = Path::new("/r");
        let file = SearchHit {
            path: "/r/src/a.rs".into(),
            is_dir: false,
            size: 2048,
            line: Some((12, "fn a()".into())),
        };
        let r = row_of(root, &file);
        assert_eq!(r.name, "src/a.rs");
        assert_eq!(r.detail, "12: fn a()");
        assert_eq!(r.path, "/r/src/a.rs");
        let dir = SearchHit {
            path: "/r/src".into(),
            is_dir: true,
            size: 0,
            line: None,
        };
        let r = row_of(root, &dir);
        assert_eq!((r.name.as_str(), r.size.as_str()), ("src/", ""));
    }

    #[test]
    fn summary_texts() {
        let s = |hits, end, unreadable| SearchSummary {
            scanned: 40,
            hits,
            unreadable,
            end,
        };
        assert_eq!(
            summary_text(&s(0, SearchEnd::Finished, 0)),
            "Nothing found; 40 items looked at"
        );
        assert_eq!(
            summary_text(&s(1, SearchEnd::Finished, 2)),
            "1 result; 40 items looked at, 2 unreadable"
        );
        assert!(summary_text(&s(5000, SearchEnd::LimitReached, 0)).contains("limit reached"));
        assert!(summary_text(&s(3, SearchEnd::Cancelled, 0)).contains("(stopped)"));
    }
}
