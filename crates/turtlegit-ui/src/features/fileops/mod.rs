//! File operations (steps 1.7, 1.8, 1.10): copy, move, delete, new folder /
//! file, inline rename, and the core context-menu entries.
//!
//! | action id               | key            |
//! |-------------------------|----------------|
//! | `file.copy`             | F5             |
//! | `file.move`             | F6             |
//! | `file.mkdir`            | F7             |
//! | `file.delete`           | F8, Delete     |
//! | `file.delete-permanent` | Shift+F8, Shift+Delete |
//! | `file.rename`           | F2, Shift+F6   |
//! | `file.newfile`          | Shift+F4       |
//! | `file.clip-copy`        | Ctrl+C         |
//! | `file.clip-cut`         | Ctrl+X         |
//! | `file.paste`            | Ctrl+V         |
//!
//! The action registry binds one shortcut per action, so the second key of a
//! pair is an alias action (`*.alt`) with the same handler.
//! Long operations run on the task runner (`run`), prompts live in `prompts`.

use turtlegit_core::actions::{Action, ActionContext, ActionId, ActionRegistry, Key, KeyBinding};
use turtlegit_core::menu::{
    ContextMenuProvider, ContextMenuRegistry, MenuContext, MenuEntry, MenuTarget,
};
use turtlegit_core::opsupport::OpKind;

use crate::app::AppHandle;

mod keep;
mod prompts;
mod run;

pub use run::{
    rename_conflict, rename_conflict_with, show_running_window, start_delete, start_transfer,
    RenameChoice,
};

pub use prompts::create_admin;
use prompts::NewKind;

pub const COPY: ActionId = ActionId("file.copy");
pub const MOVE: ActionId = ActionId("file.move");
pub const MKDIR: ActionId = ActionId("file.mkdir");
pub const DELETE: ActionId = ActionId("file.delete");
pub const DELETE_PERMANENT: ActionId = ActionId("file.delete-permanent");
pub const RENAME: ActionId = ActionId("file.rename");
pub const NEWFILE: ActionId = ActionId("file.newfile");
pub const CLIP_COPY: ActionId = ActionId("file.clip-copy");
pub const PASTE: ActionId = ActionId("file.paste");
pub const CLIP_CUT: ActionId = ActionId("file.clip-cut");
// Ids owned by other features, referenced by the menu only.
const OPEN: ActionId = ActionId("file.open");
const EDIT: ActionId = ActionId("file.edit");
const VIEW: ActionId = ActionId("file.view");
const PROPERTIES: ActionId = ActionId("file.properties");

thread_local! {
    /// Items of the last Ctrl+C / Ctrl+X in this app (paths, `true` = cut; they are checked
    /// again when pasted).
    static CLIPBOARD: std::cell::RefCell<(Vec<std::path::PathBuf>, bool)> =
        const { std::cell::RefCell::new((Vec::new(), false)) };
}

/// What Ctrl+V does with the clipboard content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteMode {
    /// Copied in this app: pasting into the source folder makes `Copy (N) - name`.
    OwnCopy,
    /// Copied by another application: the usual copy with the "already exists" window.
    ForeignCopy,
    /// Cut (here or elsewhere): move.
    Move,
}

/// Decide what to paste: the desktop clipboard wins (another file manager or our own Ctrl+C/X,
/// recognised by an identical list), else the internal one.
fn clipboard_content(
    desktop: Option<(Vec<std::path::PathBuf>, bool)>,
    own: &(Vec<std::path::PathBuf>, bool),
) -> (Vec<std::path::PathBuf>, PasteMode) {
    let (items, cut, is_own) = match desktop {
        Some((paths, cut)) => {
            let is_own = *own == (paths.clone(), cut);
            (paths, cut, is_own)
        }
        None => (own.0.clone(), own.1, true),
    };
    let mode = if cut {
        PasteMode::Move
    } else if is_own {
        PasteMode::OwnCopy
    } else {
        PasteMode::ForeignCopy
    };
    (items, mode)
}

/// Ctrl+C (`cut` false) and Ctrl+X (`cut` true).
fn clip_set(app: &AppHandle, ctx: &ActionContext, cut: bool) {
    let items = ctx.targets();
    let verb = if cut { "Cut" } else { "Copied" };
    app.set_status(match items.len() {
        1 => format!("{verb} 1 item to the clipboard"),
        n => format!("{verb} {n} items to the clipboard"),
    });
    // The desktop clipboard shares the items with other file managers; the internal one
    // keeps working when that is unavailable (e.g. Wayland without wl-clipboard).
    if let Err(e) = turtlegit_core::clipboard::set_files(&items, cut) {
        tracing::debug!("desktop clipboard not set: {e}");
    }
    CLIPBOARD.with(|c| *c.borrow_mut() = (items, cut));
}

/// Mouse drop: open the F5/F6 dialog for exactly `ctx.targets()`.
pub fn open_drop_transfer(
    app: &AppHandle,
    ctx: &ActionContext,
    kind: OpKind,
    unmark: bool,
) -> turtlegit_core::actions::ActionResult {
    prompts::open_transfer_with(app, ctx, kind, unmark)
}

fn has_targets(ctx: &ActionContext) -> bool {
    !ctx.targets().is_empty()
}

fn has_transfer(ctx: &ActionContext) -> bool {
    has_targets(ctx) && !ctx.other_cwd.as_os_str().is_empty()
}

fn add(actions: &mut ActionRegistry, action: Action) {
    if let Err(e) = actions.register(action) {
        tracing::error!("file operation action not registered: {e}");
    }
}

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, menus: &mut ContextMenuRegistry) {
    let f = |n| KeyBinding::plain(Key::F(n));

    let h = app.clone();
    add(
        actions,
        Action::new(COPY, "Copy", move |ctx| {
            prompts::open_transfer(&h, ctx, OpKind::Copy)
        })
        .with_shortcut(f(5))
        .enabled_when(has_transfer),
    );
    let h = app.clone();
    add(
        actions,
        Action::new(MOVE, "Move", move |ctx| {
            prompts::open_transfer(&h, ctx, OpKind::Move)
        })
        .with_shortcut(f(6))
        .enabled_when(has_transfer),
    );

    // Ctrl+C remembers the targets, Ctrl+V copies them into the active folder.
    let h = app.clone();
    add(
        actions,
        Action::new(CLIP_COPY, "Copy to clipboard", move |ctx| {
            clip_set(&h, ctx, false);
            Ok(())
        })
        .with_shortcut(KeyBinding::ctrl(Key::Char('c')))
        .enabled_when(has_targets),
    );
    let h = app.clone();
    add(
        actions,
        Action::new(CLIP_CUT, "Cut to clipboard", move |ctx| {
            clip_set(&h, ctx, true);
            Ok(())
        })
        .with_shortcut(KeyBinding::ctrl(Key::Char('x')))
        .enabled_when(has_targets),
    );
    let h = app.clone();
    add(
        actions,
        Action::new(PASTE, "Paste", move |ctx| {
            let own = CLIPBOARD.with(|c| c.borrow().clone());
            let (items, mode) = clipboard_content(turtlegit_core::clipboard::get_files(), &own);
            if items.is_empty() {
                return Err(turtlegit_core::actions::ActionError::Failed(
                    "The clipboard holds no files".to_owned(),
                ));
            }
            let done = prompts::paste(&h, ctx, items, mode);
            if done.is_ok() && mode == PasteMode::Move {
                // A cut can be pasted once; the files are gone from there afterwards.
                CLIPBOARD.with(|c| *c.borrow_mut() = (Vec::new(), false));
            }
            done
        })
        .with_shortcut(KeyBinding::ctrl(Key::Char('v'))),
    );

    let h = app.clone();
    add(
        actions,
        Action::new(MKDIR, "New folder", move |ctx| {
            prompts::open_new(&h, ctx, NewKind::Folder)
        })
        .with_shortcut(f(7)),
    );
    let h = app.clone();
    add(
        actions,
        Action::new(NEWFILE, "New file", move |ctx| {
            prompts::open_new(&h, ctx, NewKind::File)
        })
        .with_shortcut(KeyBinding::shift(Key::F(4))),
    );

    // Delete: F8 / Delete (trash by default), Shift+F8 / Shift+Delete (permanent preset).
    for (id, label, key, permanent) in [
        (DELETE, "Delete", f(8), false),
        (
            ActionId("file.delete.alt"),
            "Delete",
            KeyBinding::plain(Key::Delete),
            false,
        ),
        (
            DELETE_PERMANENT,
            "Delete permanently",
            KeyBinding::shift(Key::F(8)),
            true,
        ),
        (
            ActionId("file.delete-permanent.alt"),
            "Delete permanently",
            KeyBinding::shift(Key::Delete),
            true,
        ),
    ] {
        let h = app.clone();
        add(
            actions,
            Action::new(id, label, move |ctx| {
                prompts::open_delete(&h, ctx, permanent)
            })
            .with_shortcut(key)
            .enabled_when(has_targets),
        );
    }

    // Rename: inline in the table (see panes.rs, command "rename").
    for (id, key) in [
        (RENAME, f(2)),
        (ActionId("file.rename.alt"), KeyBinding::shift(Key::F(6))),
    ] {
        let h = app.clone();
        add(
            actions,
            Action::new(id, "Rename", move |_| {
                h.pane_command("rename");
                Ok(())
            })
            .with_shortcut(key)
            .enabled_when(|ctx| ctx.cursor.is_some()),
        );
    }

    menus.add(Box::new(FileMenu));
}

/// Core entries of the context menu (priority 10; git and others come after).
struct FileMenu;

impl ContextMenuProvider for FileMenu {
    fn name(&self) -> &str {
        "file"
    }

    fn priority(&self) -> i32 {
        10
    }

    fn entries(&self, ctx: &MenuContext) -> Vec<MenuEntry> {
        match ctx.target {
            MenuTarget::Selection => vec![
                MenuEntry::item("Open", OPEN),
                MenuEntry::item("Edit", EDIT),
                MenuEntry::item("View", VIEW),
                MenuEntry::Separator,
                MenuEntry::item("Copy", COPY),
                MenuEntry::item("Move", MOVE),
                MenuEntry::item("Copy to clipboard", CLIP_COPY),
                MenuEntry::item("Cut to clipboard", CLIP_CUT),
                MenuEntry::item("Rename", RENAME),
                MenuEntry::item("Delete", DELETE),
                MenuEntry::Separator,
                MenuEntry::item("Properties", PROPERTIES),
            ],
            MenuTarget::Background => vec![
                MenuEntry::item("New folder", MKDIR),
                MenuEntry::item("New file", NEWFILE),
                MenuEntry::item("Paste", PASTE),
                MenuEntry::Separator,
                MenuEntry::item("Properties", PROPERTIES),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ctx(cursor: Option<&str>, marked: &[&str], other: &str) -> ActionContext {
        ActionContext {
            cwd: PathBuf::from("/a"),
            other_cwd: PathBuf::from(other),
            cursor: cursor.map(PathBuf::from),
            marked: marked.iter().map(PathBuf::from).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn paste_mode_follows_the_clipboard_origin() {
        let p = |n: &str| vec![PathBuf::from(n)];
        let own = (p("/a/x"), false);
        // Nothing on the desktop clipboard: the internal one (ours).
        assert_eq!(
            clipboard_content(None, &own),
            (p("/a/x"), PasteMode::OwnCopy)
        );
        // The desktop clipboard still holds exactly what we put there: ours.
        assert_eq!(
            clipboard_content(Some((p("/a/x"), false)), &own).1,
            PasteMode::OwnCopy
        );
        // Another file manager copied something else: the usual dialog on conflicts.
        assert_eq!(
            clipboard_content(Some((p("/b/y"), false)), &own),
            (p("/b/y"), PasteMode::ForeignCopy)
        );
        // Cut is a move, from anywhere.
        assert_eq!(
            clipboard_content(Some((p("/b/y"), true)), &own).1,
            PasteMode::Move
        );
        let cut = (p("/a/x"), true);
        assert_eq!(clipboard_content(None, &cut).1, PasteMode::Move);
    }

    #[test]
    fn predicates_need_targets_and_destination() {
        assert!(has_targets(&ctx(Some("/a/x"), &[], "/b")));
        assert!(has_targets(&ctx(None, &["/a/x"], "/b")));
        assert!(!has_targets(&ctx(None, &[], "/b")));
        assert!(has_transfer(&ctx(Some("/a/x"), &[], "/b")));
        assert!(!has_transfer(&ctx(Some("/a/x"), &[], "")));
        assert!(!has_transfer(&ctx(None, &[], "/b")));
    }

    #[test]
    fn menu_entries_for_selection_and_background() {
        let mut menus = ContextMenuRegistry::new();
        menus.add(Box::new(FileMenu));
        let build = |target| {
            menus.build(&MenuContext {
                action: ActionContext::default(),
                target,
            })
        };
        let labels = |m: &[MenuEntry]| -> Vec<String> {
            m.iter()
                .map(|e| match e {
                    MenuEntry::Item { label, .. } => label.clone(),
                    MenuEntry::Submenu { label, .. } => label.clone(),
                    MenuEntry::Separator => "-".into(),
                })
                .collect()
        };
        assert_eq!(
            labels(&build(MenuTarget::Selection)),
            [
                "Open",
                "Edit",
                "View",
                "-",
                "Copy",
                "Move",
                "Copy to clipboard",
                "Cut to clipboard",
                "Rename",
                "Delete",
                "-",
                "Properties"
            ]
        );
        assert_eq!(
            labels(&build(MenuTarget::Background)),
            ["New folder", "New file", "Paste", "-", "Properties"]
        );
    }

    #[test]
    fn all_shortcuts_register_without_clashes() {
        // Needs an AppHandle for the handlers, so only check the table shape here:
        // ids are unique and follow `<area>.<verb>`.
        let ids = [
            COPY,
            MOVE,
            MKDIR,
            DELETE,
            DELETE_PERMANENT,
            RENAME,
            NEWFILE,
            CLIP_COPY,
            CLIP_CUT,
            PASTE,
        ];
        for (i, a) in ids.iter().enumerate() {
            assert!(a.0.starts_with("file."));
            assert!(ids[i + 1..].iter().all(|b| b != a));
        }
    }
}
