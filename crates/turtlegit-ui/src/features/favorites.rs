//! Favourite directories: the star button at the right end of each pane's location row and the
//! "Manage favorites" dialog. The list lives in `Settings::favorites`; every change is saved at
//! once. The logic (validation, duplicates, order, labels) is in `turtlegit_core::favorites`.
//!
//! The star menu is built from the live list each time it opens, so nothing needs refreshing
//! after a change. Its entries are not registry actions (the favourites are dynamic): `panes.rs`
//! shows the items built here and hands the chosen slot back to [`StarMenu::choose`].

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};
use turtlegit_core::actions::{Action, ActionError, ActionId, ActionRegistry, PaneSide};
use turtlegit_core::favorites::{self as fav, AddOutcome, Favorite};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::navigation::home_dir;

use turtlegit_core::sftp::Target;

use super::sftp::Server;
use crate::app::AppHandle;
use crate::menuview::{ItemKind, MenuItem};
use crate::theme;
use crate::{FavRow, FavoritesDialog};

pub const MANAGE: ActionId = ActionId("fav.manage");

/// Longest label in the star menu (characters); longer ones are cut in the middle.
const MENU_LABEL_MAX: usize = 42;

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    // Menu-only (Commands menu): no shortcut.
    let action = Action::new(MANAGE, "Manage favorites...", move |ctx| {
        show_manager(&app, &ctx.cwd).map_err(|e| {
            let msg = format!("Cannot open the favorites: {e}");
            app.set_status(msg.clone());
            ActionError::Failed(msg)
        })
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {MANAGE}: {e}");
    }
}

/// What a star menu entry stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    AddCurrent,
    Manage,
    Go(String),
    /// The "Connect to server..." dialog.
    Connect,
    /// A saved or ssh-config server.
    Server(Target, Option<PathBuf>),
}

/// The star menu that is open: which pane's star it belongs to and what its slots mean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarMenu {
    pub side: PaneSide,
    paths: Vec<String>,
    servers: Vec<(Target, Option<PathBuf>)>,
}

/// Slot of the "Connect to server..." entry; the servers follow it.
const SLOT_CONNECT: i32 = 1000;

impl StarMenu {
    /// Items for the menu overlay. Slot (`MenuItem::index`) 0 = Add current dir,
    /// 1 = Manage favorites, 2+ = favourite number `slot - 2`. The separator and the favourites
    /// are only present when there is at least one favourite.
    pub fn build(
        side: PaneSide,
        favorites: &[Favorite],
        servers: &[Server],
    ) -> (Self, Vec<MenuItem>) {
        let entry = |label: &str, index: i32| MenuItem {
            label: label.to_owned(),
            shortcut: String::new(),
            enabled: true,
            kind: ItemKind::Entry,
            index,
        };
        let mut items = vec![entry("Add current dir", 0), entry("Manage favorites", 1)];
        if !favorites.is_empty() {
            items.push(MenuItem {
                label: String::new(),
                shortcut: String::new(),
                enabled: false,
                kind: ItemKind::Separator,
                index: -1,
            });
            for (i, f) in favorites.iter().enumerate() {
                items.push(entry(&f.menu_label(MENU_LABEL_MAX), 2 + i as i32));
            }
        }
        let separator = || MenuItem {
            label: String::new(),
            shortcut: String::new(),
            enabled: false,
            kind: ItemKind::Separator,
            index: -1,
        };
        items.push(separator());
        items.push(entry("Connect to server...", SLOT_CONNECT));
        for (i, s) in servers.iter().enumerate() {
            let label = format!("sftp: {}", s.label);
            items.push(entry(&label, SLOT_CONNECT + 1 + i as i32));
        }
        let paths = favorites.iter().map(|f| f.path.clone()).collect();
        let servers = servers
            .iter()
            .map(|s| (s.target.clone(), s.path.clone()))
            .collect();
        (
            Self {
                side,
                paths,
                servers,
            },
            items,
        )
    }

    pub fn choose(&self, slot: i32) -> Option<Choice> {
        match slot {
            0 => Some(Choice::AddCurrent),
            1 => Some(Choice::Manage),
            SLOT_CONNECT => Some(Choice::Connect),
            n if n > SLOT_CONNECT => self
                .servers
                .get((n - SLOT_CONNECT - 1) as usize)
                .cloned()
                .map(|(t, p)| Choice::Server(t, p)),
            n if n >= 2 => self.paths.get((n - 2) as usize).cloned().map(Choice::Go),
            _ => None,
        }
    }
}

/// Write the settings file now (a crash or kill must not lose the list).
fn persist(app: &AppHandle) {
    if let Ok(s) = app.settings.lock() {
        if let Err(e) = s.save() {
            tracing::warn!("could not save settings: {e}");
        }
    }
}

/// The current list (a copy).
pub fn list(app: &AppHandle) -> Vec<Favorite> {
    app.settings
        .lock()
        .map(|s| s.favorites.clone())
        .unwrap_or_default()
}

/// "Add current dir": add `dir` (no duplicates) and return the status bar message.
pub fn add_current(app: &AppHandle, dir: &Path) -> String {
    let outcome = match app.settings.lock() {
        Ok(mut s) => fav::add_dir(&mut s.favorites, dir),
        Err(_) => return "Cannot add the favorite (settings are locked)".into(),
    };
    match outcome {
        AddOutcome::Added => {
            persist(app);
            format!("Added {} to the favorites", dir.display())
        }
        AddOutcome::AlreadyThere => format!("{} is already a favorite", dir.display()),
    }
}

// ---- the dialog -------------------------------------------------------------------------

thread_local! {
    static OPEN: RefCell<Option<Weak<FavoritesDialog>>> = const { RefCell::new(None) };
}

struct State {
    app: AppHandle,
    rows: Rc<VecModel<FavRow>>,
    /// Path the fields get when nothing is selected (directory of the active pane).
    default_path: String,
}

fn to_row(f: &Favorite) -> FavRow {
    FavRow {
        nickname: f.nickname.as_str().into(),
        path: f.path.as_str().into(),
    }
}

impl State {
    fn reload(&self) {
        let rows: Vec<FavRow> = list(&self.app).iter().map(to_row).collect();
        self.rows.set_vec(rows);
    }

    fn with_list<R>(&self, f: impl FnOnce(&mut Vec<Favorite>) -> R) -> Option<R> {
        self.app
            .settings
            .lock()
            .ok()
            .map(|mut s| f(&mut s.favorites))
    }

    /// Fill the fields from row `i`, or with the defaults (new entry) for -1.
    fn select(&self, dlg: &FavoritesDialog, i: i32) {
        dlg.set_error(SharedString::new());
        dlg.set_info(SharedString::new());
        let fav = usize::try_from(i)
            .ok()
            .and_then(|i| list(&self.app).get(i).cloned());
        match fav {
            Some(f) => {
                dlg.set_selected(i);
                dlg.set_path_text(f.path.as_str().into());
                dlg.set_nick_text(f.nickname.as_str().into());
            }
            None => {
                dlg.set_selected(-1);
                dlg.set_path_text(self.default_path.as_str().into());
                dlg.set_nick_text(SharedString::new());
            }
        }
    }

    fn fail(dlg: &FavoritesDialog, e: impl std::fmt::Display) {
        dlg.set_info(SharedString::new());
        dlg.set_error(e.to_string().into());
    }

    fn done(&self, dlg: &FavoritesDialog, info: &str) {
        persist(&self.app);
        self.reload();
        dlg.set_error(SharedString::new());
        dlg.set_info(info.into());
    }
}

/// Open the dialog (or raise the one that is open). `active_dir` prefills the path field.
pub fn show_manager(app: &AppHandle, active_dir: &Path) -> Result<(), slint::PlatformError> {
    if let Some(dlg) = OPEN.with(|o| o.borrow().as_ref().and_then(Weak::upgrade)) {
        return dlg.show();
    }
    let dlg = theme::themed(FavoritesDialog::new())?;
    let state = Rc::new(State {
        app: app.clone(),
        rows: Rc::new(VecModel::default()),
        default_path: active_dir.to_string_lossy().into_owned(),
    });
    state.reload();
    dlg.set_rows(ModelRc::from(state.rows.clone()));
    state.select(&dlg, -1);

    dlg.on_select({
        let (state, weak) = (state.clone(), dlg.as_weak());
        move |i| {
            if let Some(d) = weak.upgrade() {
                // clicking the selected row again leaves edit mode (a new entry)
                let i = if i == d.get_selected() { -1 } else { i };
                state.select(&d, i);
            }
        }
    });
    dlg.on_add_clicked({
        let (state, weak) = (state.clone(), dlg.as_weak());
        move |path, nick| {
            let Some(d) = weak.upgrade() else { return };
            let home = home_dir();
            match state.with_list(|l| fav::add(l, &path, &nick, home.as_deref())) {
                Some(Ok(index)) => {
                    state.done(&d, "Added.");
                    state.select(&d, index as i32);
                    d.set_info("Added.".into());
                }
                Some(Err(e)) => State::fail(&d, e),
                None => State::fail(&d, "settings are locked"),
            }
        }
    });
    dlg.on_update_clicked({
        let (state, weak) = (state.clone(), dlg.as_weak());
        move |path, nick| {
            let Some(d) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(d.get_selected()) else {
                State::fail(&d, "Select a favorite to update");
                return;
            };
            let home = home_dir();
            match state.with_list(|l| fav::update(l, index, &path, &nick, home.as_deref())) {
                Some(Ok(())) => {
                    state.done(&d, "Updated.");
                    state.select(&d, index as i32);
                    d.set_info("Updated.".into());
                }
                Some(Err(e)) => State::fail(&d, e),
                None => State::fail(&d, "settings are locked"),
            }
        }
    });
    dlg.on_remove_clicked({
        let (state, weak) = (state.clone(), dlg.as_weak());
        move || {
            let Some(d) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(d.get_selected()) else {
                return;
            };
            match state.with_list(|l| fav::remove(l, index)) {
                Some(Ok(_)) => {
                    state.done(&d, "Removed.");
                    state.select(&d, -1);
                    d.set_info("Removed.".into());
                }
                Some(Err(e)) => State::fail(&d, e),
                None => State::fail(&d, "settings are locked"),
            }
        }
    });
    dlg.on_move_clicked({
        let (state, weak) = (state.clone(), dlg.as_weak());
        move |up| {
            let Some(d) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(d.get_selected()) else {
                return;
            };
            if let Some(Some(to)) = state.with_list(|l| fav::move_entry(l, index, up)) {
                state.done(&d, "");
                d.set_selected(to as i32);
            }
        }
    });
    dlg.on_close_clicked({
        let weak = dlg.as_weak();
        move || {
            if let Some(d) = weak.upgrade() {
                let _ = d.hide();
            }
        }
    });

    OPEN.with(|o| *o.borrow_mut() = Some(dlg.as_weak()));
    // The dialog is kept alive by Slint while shown; the state lives in its callbacks.
    dlg.show()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(path: &str, nick: &str) -> Favorite {
        Favorite {
            path: path.into(),
            nickname: nick.into(),
        }
    }

    #[test]
    fn empty_menu_has_the_fixed_entries() {
        let (m, items) = StarMenu::build(PaneSide::Left, &[], &[]);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].label, "Add current dir");
        assert_eq!(items[1].label, "Manage favorites");
        assert_eq!(items[2].kind, ItemKind::Separator);
        assert_eq!(items[3].label, "Connect to server...");
        assert_eq!(m.choose(items[3].index), Some(Choice::Connect));
        assert_eq!(m.choose(0), Some(Choice::AddCurrent));
        assert_eq!(m.choose(1), Some(Choice::Manage));
        assert_eq!(m.choose(2), None);
    }

    #[test]
    fn favourites_follow_a_separator_with_nickname_or_path() {
        let favs = [f("/a/b", "Bee"), f("/c", "")];
        let (m, items) = StarMenu::build(PaneSide::Right, &favs, &[]);
        assert_eq!(items.len(), 7);
        assert_eq!(items[2].kind, ItemKind::Separator);
        assert_eq!(items[3].label, "Bee");
        assert_eq!(items[4].label, "/c");
        assert_eq!(m.side, PaneSide::Right);
        assert_eq!(m.choose(items[3].index), Some(Choice::Go("/a/b".into())));
        assert_eq!(m.choose(items[4].index), Some(Choice::Go("/c".into())));
    }

    #[test]
    fn servers_follow_the_connect_entry() {
        let srv = |label: &str, host: &str| Server {
            label: label.into(),
            target: Target::parse(host).unwrap(),
            path: None,
            from_config: false,
        };
        let (m, items) = StarMenu::build(
            PaneSide::Left,
            &[],
            &[srv("NAS", "me@nas"), srv("web", "web")],
        );
        assert_eq!(items[4].label, "sftp: NAS");
        match m.choose(items[5].index) {
            Some(Choice::Server(t, None)) => assert_eq!(t.host, "web"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn long_paths_are_cut_in_the_middle() {
        let long = format!("/home/user/{}/end", "x".repeat(120));
        let (_, items) = StarMenu::build(PaneSide::Left, &[f(&long, "")], &[]);
        let l = &items[3].label;
        assert_eq!(l.chars().count(), MENU_LABEL_MAX);
        assert!(l.contains("...") && l.starts_with("/home") && l.ends_with("/end"));
    }
}
