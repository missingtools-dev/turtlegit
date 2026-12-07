//! The two panes and their wiring to the main window: navigation, selection,
//! keyboard, action dispatch, auto-refresh, persistence.
//!
//! All Slint callbacks land in [`Ui`], which owns both [`PaneController`]s
//! behind a `RefCell`. Rules that keep it re-entrancy safe: a borrow is never
//! held while calling into the window, and action handlers run with no borrow
//! held (the [`ActionContext`] is built first, then the borrow is dropped).

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak as RcWeak};
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use turtlegit_core::actions::{
    ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding, PaneSide, RegistryError,
};
use turtlegit_core::external;
use turtlegit_core::fileops;
use turtlegit_core::fsmodel::FsError;
use turtlegit_core::git::pane_view::affects;
use turtlegit_core::menu::{ContextMenuRegistry, MenuContext, MenuTarget};
use turtlegit_core::navigation::{
    build_context, describe_error, expand_path, home_dir, options_from_view, EnterAction, PaneState,
};
use turtlegit_core::opsupport::rename_select_end;
use turtlegit_core::selection::{ClickMods, Selection};
use turtlegit_core::settings::Settings;
use turtlegit_core::tabs::{tab_title, PaneTabsSetting, TabList, TabSetting, TAB_TITLE_MAX};

mod admin;
mod archive;
mod dnd;
mod remote;
pub(crate) use remote::session_options;

use crate::adminhub::RetryOp;
use admin::Hist;

use crate::app::AppHandle;
use crate::dialog_menu::to_model;
use crate::features::favorites::{self, Choice, StarMenu};
use crate::features::git_actions;
use crate::keys::{binding_from_text, BACKTAB};
use crate::menuview::{self, FlatMenu};
use crate::pane::{local_utc_offset_secs, sort_key_for, PaneController};
use crate::{FKey, LocationItem, MainWindow, PaneInfo, TabItem, TableKey};
use turtlegit_core::locations::{
    current_location, current_locations, shorten_path, Location, LocationKind,
};
use turtlegit_core::terminal::{parse_command, quote_arg, run_in_terminal, CommandLine, Finished};

/// Auto-refresh poll interval (a directory `stat` per pane).
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Longest folder path shown next to the command line before it is shortened.
const CMD_PATH_MAX_CHARS: usize = 48;

/// The git status is re-requested for in-repo panes every this many poll ticks, to pick up
/// edits of tracked files (they change neither the directory nor `.git/index` mtimes).
const GIT_SLOW_POLL_TICKS: u32 = 7;

/// Buttons in the F-key bar: key number and default label. F1, F2 (rename is a
/// keyboard shortcut) and F9 (the Commands menu has its own menu bar entry) have none.
const FKEY_BUTTONS: [(u8, &str); 7] = [
    (3, "View"),
    (4, "Edit"),
    (5, "Copy"),
    (6, "Move"),
    (7, "MkDir"),
    (8, "Delete"),
    (10, "Quit"),
];

/// Number, label and "is bound" of each F-key button: the label of the action bound to
/// the plain key when there is one, else the default shown as unbound.
pub fn fkey_labels(actions: &ActionRegistry) -> Vec<(u8, String, bool)> {
    FKEY_BUTTONS
        .iter()
        .map(
            |&(n, default)| match actions.find_by_key(&KeyBinding::plain(Key::F(n))) {
                Some(a) => (n, a.label.clone(), true),
                None => (n, default.to_owned(), false),
            },
        )
        .collect()
}

/// The "Commands" menu (what F9 used to open): view options, panes, theme.
fn commands_menu(admin: bool) -> Vec<turtlegit_core::menu::MenuEntry> {
    use turtlegit_core::menu::MenuEntry;
    let item = |label: &str, id: &'static str| MenuEntry::item(label, ActionId(id));
    let mut menu = vec![
        item("Search files...", "search.find"),
        item("Compare/sync directories...", "tools.compare-dirs"),
        MenuEntry::Separator,
        item("Go to path...", "pane.edit-path"),
        item("Parent folder", "pane.parent"),
        MenuEntry::Separator,
        item("Swap panes", "pane.swap"),
        item("Mirror to other pane", "pane.mirror"),
        MenuEntry::Separator,
        item("Open terminal", "app.focus-command"),
        MenuEntry::Separator,
    ];
    if admin {
        menu.push(item("Administrator mode for this tab", "tab.admin"));
        menu.push(MenuEntry::Separator);
    }
    menu.push(item("SFTP Connect...", "sftp.connect"));
    menu
}

/// The Show menu; the hidden-files entry names the state the click switches to.
fn show_menu(hidden: bool) -> Vec<turtlegit_core::menu::MenuEntry> {
    use turtlegit_core::menu::MenuEntry;
    let item = |label: &str, id: &'static str| MenuEntry::item(label, ActionId(id));
    vec![
        item(
            if hidden {
                "Don't show hidden files"
            } else {
                "Show hidden files"
            },
            "pane.toggle-hidden",
        ),
        MenuEntry::Separator,
        item("New tab", "tabs.new"),
        item("Close tab", "tabs.close"),
        item("Next tab", "tabs.next"),
        item("Previous tab", "tabs.prev"),
        item("Move tab left", "tabs.move-left"),
        item("Move tab right", "tabs.move-right"),
        MenuEntry::Separator,
        item("Refresh", "pane.refresh"),
    ]
}

/// A single ordinary character (letters, digits, punctuation, non-ASCII), not a control
/// or an arrow/function key (private-use codes).
fn is_typable(text: &str) -> bool {
    let mut it = text.chars();
    matches!((it.next(), it.next()), (Some(c), None)
        if !c.is_control() && !('\u{F700}'..='\u{F8FF}').contains(&c))
}

fn side_of(i: i32) -> PaneSide {
    if i == 0 {
        PaneSide::Left
    } else {
        PaneSide::Right
    }
}

fn index_of(side: PaneSide) -> i32 {
    match side {
        PaneSide::Left => 0,
        PaneSide::Right => 1,
    }
}

/// A finished folder-size job: tab state id, entry name, total bytes (`None`: cancelled/failed).
type SizeResult = (u64, String, Option<u64>);

struct Prompt {
    side: PaneSide,
    select: bool,
}

struct Inner {
    left: PaneController,
    right: PaneController,
    active: PaneSide,
    prompt: Option<Prompt>,
    /// Tabs of each pane. The active tab's slot is `None`: its state lives in the
    /// pane controller (`PaneController::state`); switching tabs swaps the two.
    left_tabs: TabList<Option<PaneState>>,
    right_tabs: TabList<Option<PaneState>>,
}

impl Inner {
    fn tabs(&self, side: PaneSide) -> &TabList<Option<PaneState>> {
        match side {
            PaneSide::Left => &self.left_tabs,
            PaneSide::Right => &self.right_tabs,
        }
    }

    fn tabs_mut(&mut self, side: PaneSide) -> &mut TabList<Option<PaneState>> {
        match side {
            PaneSide::Left => &mut self.left_tabs,
            PaneSide::Right => &mut self.right_tabs,
        }
    }

    /// Slint rows of the tab bar of `side`.
    fn tab_items(&self, side: PaneSide) -> Vec<TabItem> {
        let tabs = self.tabs(side);
        let active = tabs.active_index();
        tabs.items()
            .iter()
            .enumerate()
            .map(|(i, slot)| {
                let dir = if i == active {
                    &self.pane(side).state.dir
                } else {
                    slot.as_ref().map_or(&self.pane(side).state.dir, |s| &s.dir)
                };
                let admin = if i == active {
                    self.pane(side).state.is_admin()
                } else {
                    slot.as_ref().is_some_and(PaneState::is_admin)
                };
                let remote = if i == active {
                    self.pane(side).state.source.remote()
                } else {
                    slot.as_ref().and_then(|s| s.source.remote())
                };
                let archive = if i == active {
                    self.pane(side).state.source.archive()
                } else {
                    slot.as_ref().and_then(|s| s.source.archive())
                };
                TabItem {
                    title: match (remote, archive) {
                        (Some(s), _) => tab_title(Path::new(&s.target.display()), TAB_TITLE_MAX),
                        (None, Some(a)) => tab_title(&a.path, TAB_TITLE_MAX),
                        _ => tab_title(dir, TAB_TITLE_MAX),
                    }
                    .into(),
                    path: dir.to_string_lossy().as_ref().into(),
                    active: i == active,
                    admin,
                }
            })
            .collect()
    }

    fn pane(&self, side: PaneSide) -> &PaneController {
        match side {
            PaneSide::Left => &self.left,
            PaneSide::Right => &self.right,
        }
    }

    fn pane_mut(&mut self, side: PaneSide) -> &mut PaneController {
        match side {
            PaneSide::Left => &mut self.left,
            PaneSide::Right => &mut self.right,
        }
    }
}

pub struct Ui {
    window: slint::Weak<MainWindow>,
    app: AppHandle,
    actions: Arc<ActionRegistry>,
    menus: Arc<ContextMenuRegistry>,
    /// The context menu currently shown (action slots and submenu contents).
    menu: RefCell<FlatMenu>,
    /// The `ActionContext` the open context menu was built for; its actions run
    /// against this (a background click must not pick up the cursor row).
    menu_ctx: RefCell<Option<ActionContext>>,
    /// Set while the favourites (star) menu is open: its slots are not registry actions.
    star: RefCell<Option<StarMenu>>,
    inner: RefCell<Inner>,
    infos: Rc<VecModel<PaneInfo>>,
    /// Quick-location buttons (`/`, home, mounted drives), refreshed on the poll timer.
    locations: RefCell<Vec<Location>>,
    timer: Timer,
    ticks: Cell<u32>,
    /// Models behind the two tab bars.
    tab_models: [Rc<VecModel<TabItem>>; 2],
    /// Background listings of administrator tabs (see `panes/admin.rs`).
    admin_jobs: RefCell<Vec<admin::AdminJob>>,
    admin_timer: Timer,
    /// Background jobs of SFTP tabs (see `panes/remote.rs`).
    remote_jobs: RefCell<Vec<remote::RemoteJob>>,
    archive_jobs: RefCell<Vec<archive::ArchiveJob>>,
    /// Banner state of the two panes at the last poll (a helper that ended redraws the strip).
    last_banner: Cell<[i32; 2]>,
    admin_hint_shown: Cell<bool>,
    /// Folder-size jobs started by Space (state id, entry name) and their finished results.
    size_jobs: RefCell<std::collections::HashMap<(u64, String), turtlegit_core::tasks::TaskHandle>>,
    size_done: Arc<std::sync::Mutex<Vec<SizeResult>>>,
    /// The "open this tab as administrator?" card that is showing (panes/admin.rs).
    admin_offer: RefCell<Option<admin::Offer>>,
    /// Mouse drag and drop state (panes/dnd.rs).
    dnd: dnd::Dnd,
}

/// What dialogs get of the main window (see `dialog_menu`).
struct DialogHost(RcWeak<Ui>);

impl crate::dialog_menu::Host for DialogHost {
    fn menu_for(&self, path: &Path) -> Option<(FlatMenu, ActionContext)> {
        let ui = self.0.upgrade()?;
        let mut action = ui.context();
        action.cwd = path.parent().map(Path::to_path_buf).unwrap_or(action.cwd);
        action.cursor = Some(path.to_path_buf());
        action.marked.clear();
        let tree = ui.menus.build(&MenuContext {
            action: action.clone(),
            target: MenuTarget::Selection,
        });
        let actions = Arc::clone(&ui.actions);
        let flat = menuview::flatten(&tree, &|id| {
            (
                actions.is_enabled(id, &action),
                actions.get(id).and_then(|a| a.shortcut),
            )
        });
        (!flat.top.is_empty()).then_some((flat, action))
    }

    fn invoke(&self, id: ActionId, ctx: &ActionContext) {
        if let Some(ui) = self.0.upgrade() {
            ui.invoke_with(id, ctx);
        }
    }
}

impl Ui {
    /// Create the panes (restoring paths and view options from `settings`),
    /// bind them to `window` and wire every callback.
    pub fn install(
        window: &MainWindow,
        app: AppHandle,
        actions: Arc<ActionRegistry>,
        menus: Arc<ContextMenuRegistry>,
        settings: &Settings,
    ) -> Rc<Ui> {
        let home = home_dir().unwrap_or_else(|| "/".into());
        let utc = local_utc_offset_secs();
        // one global value; older settings files stored it per pane/tab: keep what was shown
        let hidden = settings.show_hidden
            || settings.left_view.show_hidden
            || settings.right_view.show_hidden;
        let open = |side, path: &Option<std::path::PathBuf>, view, tabs: &PaneTabsSetting| {
            let (state, others) = restore_tabs(path, view, tabs, &home, hidden);
            (PaneController::new(side, state, utc), others)
        };
        let (mut left, left_tabs) = open(
            PaneSide::Left,
            &settings.left_path,
            &settings.left_view,
            &settings.left_tabs,
        );
        let (mut right, right_tabs) = open(
            PaneSide::Right,
            &settings.right_path,
            &settings.right_view,
            &settings.right_tabs,
        );
        for p in [&mut left, &mut right] {
            p.set_git(app.git_status().clone(), settings.git_overlays);
        }

        let infos = Rc::new(VecModel::from(vec![left.info(), right.info()]));
        window.set_panes(ModelRc::from(infos.clone()));
        window.set_left_rows(left.adapter.rows_model());
        window.set_left_columns(left.adapter.columns_model());
        window.set_right_rows(right.adapter.rows_model());
        window.set_right_columns(right.adapter.columns_model());
        let fkeys: Vec<FKey> = fkey_labels(&actions)
            .into_iter()
            .map(|(number, label, bound)| FKey {
                number: i32::from(number),
                label: label.into(),
                bound,
            })
            .collect();
        window.set_fkeys(ModelRc::new(VecModel::from(fkeys)));

        let ui = Rc::new(Ui {
            window: window.as_weak(),
            app,
            actions,
            menus,
            menu: RefCell::new(FlatMenu::default()),
            menu_ctx: RefCell::new(None),
            star: RefCell::new(None),
            inner: RefCell::new(Inner {
                left,
                right,
                active: PaneSide::Left,
                prompt: None,
                left_tabs,
                right_tabs,
            }),
            infos,
            locations: RefCell::new(Vec::new()),
            timer: Timer::default(),
            ticks: Cell::new(0),
            tab_models: [Rc::default(), Rc::default()],
            admin_jobs: RefCell::new(Vec::new()),
            admin_timer: Timer::default(),
            remote_jobs: RefCell::new(Vec::new()),
            archive_jobs: RefCell::new(Vec::new()),
            last_banner: Cell::new([0, 0]),
            admin_hint_shown: Cell::new(false),
            size_jobs: RefCell::default(),
            size_done: Arc::default(),
            admin_offer: RefCell::new(None),
            dnd: dnd::Dnd::default(),
        });
        window.set_left_tabs(ModelRc::from(ui.tab_models[0].clone()));
        window.set_right_tabs(ModelRc::from(ui.tab_models[1].clone()));
        ui.push_infos();
        Self::wire(&ui, window);
        ui.refresh_locations();

        let weak = Rc::downgrade(&ui);
        ui.timer.start(TimerMode::Repeated, POLL_INTERVAL, move || {
            if let Some(ui) = weak.upgrade() {
                ui.poll();
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.admin_timer
            .start(TimerMode::Repeated, Duration::from_millis(50), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.poll_admin_jobs();
                    ui.poll_remote_jobs();
                    ui.poll_archive_jobs();
                }
            });
        window.invoke_focus_table(0);
        crate::dialog_menu::install(Rc::new(DialogHost(Rc::downgrade(&ui))));
        ui
    }

    fn wire(ui: &Rc<Ui>, w: &MainWindow) {
        fn with(ui: &Rc<Ui>) -> RcWeak<Ui> {
            Rc::downgrade(ui)
        }
        macro_rules! cb {
            ($set:ident, |$ui:ident $(, $a:ident)*| $body:expr) => {{
                let weak = with(ui);
                w.$set(move |$($a),*| match weak.upgrade() {
                    Some($ui) => $body,
                    None => Default::default(),
                });
            }};
        }
        cb!(on_focus_requested, |ui, side| ui.set_active(side_of(side)));
        dnd::wire(ui, w);
        cb!(on_row_clicked, |ui, side, row, ctrl, shift| ui.row_clicked(
            side_of(side),
            row,
            ctrl,
            shift
        ));
        cb!(on_row_double_clicked, |ui, side, row| ui
            .row_double_clicked(side_of(side), row));
        cb!(on_sort_requested, |ui, side, col| ui
            .sort_requested(side_of(side), col));
        cb!(on_key_intent, |ui, side, key, ctrl, shift| ui.key_intent(
            side_of(side),
            key,
            ctrl,
            shift
        ));
        cb!(on_key_text, |ui, side, text, ctrl, alt, shift| ui.key_text(
            side_of(side),
            &text,
            ctrl,
            alt,
            shift
        ));
        cb!(on_path_submitted, |ui, side, text| ui
            .path_submitted(side_of(side), &text));
        cb!(on_fkey, |ui, n| ui.fkey(n));
        cb!(on_refresh_panes, |ui| ui.refresh_all());
        cb!(on_git_refreshed, |ui| ui.git_refreshed());
        cb!(on_branch_clicked, |ui, side| ui
            .branch_clicked(side_of(side)));
        cb!(on_banner_clicked, |ui, side| ui
            .banner_clicked(side_of(side)));
        cb!(on_offer_accepted, |ui| ui.offer_accepted());
        cb!(on_offer_cancelled, |ui| ui.offer_cancelled());
        cb!(on_pane_command, |ui, name| ui.command(&name));
        cb!(on_prompt_accepted, |ui, text| ui.prompt_accepted(&text));
        cb!(on_prompt_cancelled, |ui| ui.prompt_closed());
        cb!(on_context_requested, |ui, side, row, x, y| ui
            .context_requested(side_of(side), row, x, y));
        cb!(on_rows_marked, |ui, side, from, to, unmark| ui.rows_marked(
            side_of(side),
            from,
            to,
            unmark
        ));
        cb!(on_menubar_clicked, |ui, idx, x, y| ui.menu_bar(idx, x, y));
        cb!(on_location_clicked, |ui, side, i, new_tab| ui
            .location_clicked(side_of(side), i, new_tab));
        cb!(on_star_clicked, |ui, side, x, y| ui.star_clicked(
            side_of(side),
            x,
            y
        ));
        cb!(on_tab_clicked, |ui, side, i| ui
            .activate_tab(side_of(side), i.max(0) as usize));
        cb!(on_tab_closed, |ui, side, i| ui
            .close_tab(side_of(side), i.max(0) as usize));
        cb!(on_tab_new, |ui, side| {
            ui.set_active(side_of(side));
            ui.new_tab_from_active(side_of(side));
        });
        cb!(on_tab_moved, |ui, side, from, to| ui.move_tab(
            side_of(side),
            from.max(0) as usize,
            to.max(0) as usize
        ));
        cb!(on_row_middle_clicked, |ui, side, row| ui
            .row_middle_clicked(side_of(side), row));
        cb!(on_command_submitted, |ui, text| ui.command_submitted(&text));
        cb!(on_menu_activated, |ui, slot| ui.menu_activated(slot));
        cb!(on_menu_submenu, |ui, slot| ui.menu_submenu(slot));
        cb!(on_menu_dismissed, |ui| ui.close_menu(true));
        cb!(on_rename_accepted, |ui, side, row, text| ui
            .rename_accepted(side_of(side), row, &text));
        cb!(on_rename_cancelled, |ui, side, _row| ui
            .focus_table(side_of(side)));
    }

    // ---- small helpers -----------------------------------------------------

    fn with_window(&self, f: impl FnOnce(&MainWindow)) {
        if let Some(w) = self.window.upgrade() {
            f(&w);
        }
    }

    fn status(&self, msg: impl Into<SharedString>) {
        let msg = msg.into();
        self.with_window(|w| w.set_status(msg));
    }

    fn active(&self) -> PaneSide {
        self.inner.borrow().active
    }

    fn set_active(&self, side: PaneSide) {
        self.inner.borrow_mut().active = side;
        self.with_window(|w| w.set_active_pane(index_of(side)));
    }

    fn push_infos(&self) {
        let (mut l, mut r, dir, hidden) = {
            let i = self.inner.borrow();
            (
                i.left.info(),
                i.right.info(),
                i.pane(i.active).state.dir.clone(),
                i.pane(i.active).state.options.show_hidden,
            )
        };
        {
            let locs = self.locations.borrow();
            let i = self.inner.borrow();
            let idx =
                |side| current_location(&locs, &i.pane(side).state.dir).map_or(-1, |n| n as i32);
            l.location = idx(PaneSide::Left);
            r.location = idx(PaneSide::Right);
        }
        for (side, info) in [(PaneSide::Left, &mut l), (PaneSide::Right, &mut r)] {
            let (text, kind) = self.banner_for(side);
            info.banner = text.into();
            info.banner_kind = kind;
        }
        self.sync_hub();
        self.infos.set_row_data(0, l);
        self.infos.set_row_data(1, r);
        for side in [PaneSide::Left, PaneSide::Right] {
            let items = self.inner.borrow().tab_items(side);
            sync_model(&self.tab_models[index_of(side) as usize], items);
        }
        let short = shorten_path(&dir.to_string_lossy(), CMD_PATH_MAX_CHARS);
        self.with_window(|w| {
            w.set_cmd_path(short.into());
            w.set_hidden_shown(hidden);
        });
    }

    /// Re-read the mount table; update the buttons when it changed.
    fn refresh_locations(&self) {
        let new = current_locations(home_dir().as_deref());
        if *self.locations.borrow() == new {
            return;
        }
        let items: Vec<LocationItem> = new
            .iter()
            .map(|l| LocationItem {
                label: l.label.as_str().into(),
                removable: l.kind == LocationKind::Mount,
            })
            .collect();
        *self.locations.borrow_mut() = new;
        self.with_window(|w| w.set_locations(ModelRc::new(VecModel::from(items))));
        self.push_infos();
    }

    fn location_clicked(&self, side: PaneSide, index: i32, new_tab: bool) {
        let path = self
            .locations
            .borrow()
            .get(index.max(0) as usize)
            .map(|l| l.path.clone());
        self.set_active(side);
        if let Some(p) = path {
            if new_tab {
                self.open_tab(side, &p, None);
            } else {
                self.navigate(side, &p, None, true);
            }
        }
        self.focus_table(side);
    }

    /// Star button of `side`: show the favourites menu below it.
    fn star_clicked(&self, side: PaneSide, x: f32, y: f32) {
        self.set_active(side);
        let (star, items) = StarMenu::build(
            side,
            &favorites::list(&self.app),
            &crate::features::sftp::servers(&self.app),
        );
        let action = self.context();
        self.show_menu(
            FlatMenu {
                top: items,
                ..Default::default()
            },
            action,
            x,
            y,
        );
        *self.star.borrow_mut() = Some(star);
    }

    fn star_activated(&self, star: &StarMenu, slot: i32) {
        let side = star.side;
        match star.choose(slot) {
            Some(Choice::AddCurrent) => {
                let dir = self.inner.borrow().pane(side).state.dir.clone();
                self.status(favorites::add_current(&self.app, &dir));
            }
            Some(Choice::Manage) => {
                let dir = self.inner.borrow().pane(self.active()).state.dir.clone();
                if let Err(e) = favorites::show_manager(&self.app, &dir) {
                    self.status(format!("Cannot open the favorites: {e}"));
                }
            }
            Some(Choice::Go(path)) => {
                self.navigate(side, Path::new(&path), None, true);
            }
            Some(Choice::Connect) => self.invoke(ActionId("sftp.connect")),
            Some(Choice::Server(target, path)) => self.connect_remote(side, target, path),
            None => {}
        }
    }

    // ---- tabs --------------------------------------------------------------

    /// Open `dir` in a new tab right after the active one of `side` and show it. The
    /// new tab starts with the sort/hidden options of the current one.
    fn open_tab(&self, side: PaneSide, dir: &Path, cursor_on: Option<&str>) -> bool {
        let opened = {
            let options = self.inner.borrow().pane(side).state.options;
            PaneState::open(dir, options)
        };
        let mut new = match opened {
            Ok(n) => n,
            Err(e) => {
                self.status(describe_error(&e));
                return false;
            }
        };
        if let Some(name) = cursor_on {
            new.cursor_to_name(name);
        }
        self.insert_tab(side, new);
        true
    }

    /// Put `new` into a new tab right after the active one and show it.
    fn insert_tab(&self, side: PaneSide, new: PaneState) {
        {
            let mut i = self.inner.borrow_mut();
            let old = std::mem::replace(&mut i.pane_mut(side).state, new);
            let tabs = i.tabs_mut(side);
            *tabs.active_mut() = Some(old);
            tabs.open_after_active(None);
        }
        self.tab_shown(side);
    }

    /// Ctrl+T: a copy of the active tab (same folder, cursor on the same entry).
    fn new_tab_from_active(&self, side: PaneSide) {
        let (dir, name) = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            (st.dir.clone(), st.cursor_entry().map(|e| e.name.clone()))
        };
        let from_admin = self.is_admin_side(side);
        if self.open_tab(side, &dir, name.as_deref()) && from_admin {
            self.status("The new tab is a normal tab (administrator mode is per tab)");
        }
        self.focus_table(side);
    }

    /// Show the (new) active tab of `side`: rows, badges, git refresh.
    fn tab_shown(&self, side: PaneSide) {
        self.inner.borrow_mut().pane_mut(side).sync();
        self.flush(side, true);
        let dir = self.inner.borrow().pane(side).state.dir.clone();
        self.request_git(side, &dir);
        self.status("");
    }

    fn activate_tab(&self, side: PaneSide, index: usize) {
        self.set_active(side);
        let switched = {
            let mut i = self.inner.borrow_mut();
            let cur = i.tabs(side).active_index();
            let taken = if index == cur {
                None
            } else {
                i.tabs_mut(side).get_mut(index).and_then(Option::take)
            };
            match taken {
                Some(new) => {
                    let old = std::mem::replace(&mut i.pane_mut(side).state, new);
                    let tabs = i.tabs_mut(side);
                    *tabs.active_mut() = Some(old);
                    tabs.activate(index);
                    true
                }
                None => false,
            }
        };
        if switched {
            // the folder may have changed while the tab was in the background
            self.refresh_side(side, false);
            self.tab_shown(side);
        }
        self.focus_table(side);
    }

    fn close_tab(&self, side: PaneSide, index: usize) {
        let closed = {
            let mut i = self.inner.borrow_mut();
            let was_active = i.tabs(side).active_index() == index;
            if i.tabs_mut(side).close(index).is_none() {
                None // the last tab of a pane stays
            } else {
                if was_active {
                    if let Some(st) = i.tabs_mut(side).active_mut().take() {
                        i.pane_mut(side).state = st;
                    }
                }
                Some(was_active)
            }
        };
        match closed {
            Some(true) => {
                self.refresh_side(side, false);
                self.tab_shown(side);
            }
            Some(false) => self.push_infos(),
            None => self.status("The last tab of a pane cannot be closed"),
        }
        self.focus_table(side);
    }

    /// Move tab `from` to position `to` (drag and drop, Ctrl+Shift+PageUp/PageDown).
    /// The active tab stays the same tab; the order is saved with the other settings.
    fn move_tab(&self, side: PaneSide, from: usize, to: usize) {
        let moved = self.inner.borrow_mut().tabs_mut(side).move_tab(from, to);
        if moved && from != to {
            self.push_infos();
        }
        self.focus_table(side);
    }

    /// Switch the tab of `side` to the next/previous one or to a given index.
    fn step_tab(&self, side: PaneSide, step: TabStep) {
        let (count, target) = {
            let i = self.inner.borrow();
            let t = i.tabs(side);
            let target = match step {
                TabStep::Next => t.next_index(),
                TabStep::Prev => t.prev_index(),
                TabStep::Index(n) => n,
            };
            (t.len(), target)
        };
        if target < count {
            self.activate_tab(side, target);
        }
    }

    /// Middle click on a folder row opens it in a new tab.
    fn row_middle_clicked(&self, side: PaneSide, row: i32) {
        self.set_active(side);
        self.edit_selection(side, |s, _| s.set_cursor(row.max(0) as usize, false), false);
        self.open_cursor_dir_in_tab(side);
    }

    fn open_cursor_dir_in_tab(&self, side: PaneSide) {
        let action = self.inner.borrow().pane(side).state.enter_action();
        match action {
            EnterAction::EnterDir(p) => {
                self.open_tab(side, &p, None);
            }
            EnterAction::Parent => {
                let parent = self
                    .inner
                    .borrow()
                    .pane(side)
                    .state
                    .dir
                    .parent()
                    .map(Path::to_path_buf);
                if let Some(p) = parent {
                    self.open_tab(side, &p, None);
                }
            }
            _ => self.status("Select a folder to open it in a new tab"),
        }
        self.focus_table(side);
    }

    /// Enter in the command line: `cd` changes the active pane, anything else
    /// runs in a terminal window started in the active folder.
    /// Run `cmd` in a terminal window in `dir`; the status bar shows `shown` while it runs
    /// and the exit code afterwards. False (with the reason in the status bar) on failure.
    fn run_in_terminal_window(&self, cmd: &str, shown: &str, dir: &Path) -> bool {
        let (term, keep) = self
            .app
            .settings
            .lock()
            .map(|s| (s.terminal.clone(), s.terminal_keep_open))
            .unwrap_or_default();
        let running = format!("Running: {shown}");
        let done = {
            let (window, shown, running) =
                (self.app.window.clone(), shown.to_string(), running.clone());
            move |f: Finished| {
                let text = match f {
                    Finished::Exit(code) => format!("Finished running ({code}): {shown}"),
                    Finished::TerminalClosed => {
                        format!("Terminal closed before the command finished: {shown}")
                    }
                };
                // only replace our own message, not something newer
                let _ = window.upgrade_in_event_loop(move |w| {
                    if w.get_status() == running.as_str() {
                        w.set_status(text.into());
                    }
                });
            }
        };
        match run_in_terminal(cmd, dir, term.as_deref(), keep, done) {
            Ok(()) => {
                self.status(running);
                true
            }
            Err(e) => {
                self.status(format!("Cannot run `{shown}`: {e}"));
                false
            }
        }
    }

    fn command_submitted(&self, text: &str) {
        let side = self.active();
        match parse_command(text) {
            CommandLine::Empty => {}
            CommandLine::Cd(arg) => {
                let arg = if arg.is_empty() { "~".to_string() } else { arg };
                if !self.path_submitted(side, &arg) {
                    // path_submitted reported the problem in the status bar
                    return;
                }
            }
            CommandLine::Shell(cmd) => {
                let dir = self.inner.borrow().pane(side).state.dir.clone();
                if !self.run_in_terminal_window(&cmd, &cmd, &dir) {
                    return;
                }
            }
        }
        self.with_window(|w| w.invoke_clear_command());
        self.focus_table(side);
    }

    /// Push cursor/mark changes (cheap) and optionally scroll the cursor into view.
    fn flush(&self, side: PaneSide, reveal: bool) {
        let cursor = {
            let i = self.inner.borrow();
            i.pane(side).sync_flags();
            i.pane(side).state.selection.cursor()
        };
        self.push_infos();
        if reveal {
            self.with_window(|w| w.invoke_reveal(index_of(side), cursor as i32));
        }
    }

    /// Rebuild the rows of a pane (listing/sort changed), then flush.
    fn resync(&self, side: PaneSide, reveal: bool) {
        self.inner.borrow_mut().pane_mut(side).sync();
        self.flush(side, reveal);
    }

    fn focus_table(&self, side: PaneSide) {
        self.with_window(|w| w.invoke_focus_table(index_of(side)));
    }

    fn edit_selection(&self, side: PaneSide, f: impl FnOnce(&mut Selection, usize), reveal: bool) {
        {
            let mut i = self.inner.borrow_mut();
            let page = self
                .window
                .upgrade()
                .map_or(20, |w| w.invoke_page_size(index_of(side)).max(1) as usize);
            f(&mut i.pane_mut(side).state.selection, page);
        }
        self.flush(side, reveal);
    }

    // ---- navigation --------------------------------------------------------

    fn navigate(
        &self,
        side: PaneSide,
        target: &Path,
        cursor_on: Option<&str>,
        record: bool,
    ) -> bool {
        if self.is_async_side(side) {
            let hist = if record { Hist::Record } else { Hist::Keep };
            return self.async_navigate(side, target, cursor_on, hist, false);
        }
        let r = self
            .inner
            .borrow_mut()
            .pane_mut(side)
            .state
            .navigate(target, cursor_on, record);
        self.finish_nav(side, r.map(|()| true))
    }

    /// Navigation of an administrator or SFTP tab (listed on a worker thread).
    fn async_navigate(
        &self,
        side: PaneSide,
        target: &Path,
        cursor_on: Option<&str>,
        hist: Hist,
        file_fallback: bool,
    ) -> bool {
        if self.is_remote_side(side) {
            self.remote_navigate(side, target, cursor_on, hist)
        } else {
            self.admin_navigate(side, target, cursor_on, hist, file_fallback)
        }
    }

    fn async_reload(&self, side: PaneSide, user: bool) {
        if self.is_remote_side(side) {
            self.remote_reload(side, user);
        } else {
            self.admin_reload(side, user);
        }
    }

    /// Common tail of every navigation: show the result or the error.
    fn finish_nav(&self, side: PaneSide, r: Result<bool, FsError>) -> bool {
        match r {
            Ok(true) => {
                self.resync(side, true);
                // cached data is already shown; bring it up to date in the background
                let dir = self.inner.borrow().pane(side).state.dir.clone();
                self.request_git(side, &dir);
                self.status("");
                true
            }
            Ok(false) => false,
            Err(e) => {
                self.status(describe_error(&e));
                self.maybe_offer_admin(side, &e);
                false
            }
        }
    }

    /// Background git refresh for the shown folder; an administrator tab has no git.
    fn request_git(&self, side: PaneSide, dir: &Path) {
        if !self.is_async_side(side) && !self.is_archive_side(side) {
            self.app.git_status().request_refresh(dir);
        }
    }

    fn go_parent(&self, side: PaneSide) {
        // the top of an archive leads out of it
        if self.is_archive_side(side) && self.inner.borrow().pane(side).state.dir == Path::new("/")
        {
            self.leave_archive(side);
            return;
        }
        if self.is_async_side(side) {
            let (parent, from) = {
                let i = self.inner.borrow();
                let d = &i.pane(side).state.dir;
                (
                    d.parent().map(Path::to_path_buf),
                    d.file_name().map(|n| n.to_string_lossy().into_owned()),
                )
            };
            if let Some(p) = parent {
                self.async_navigate(side, &p, from.as_deref(), Hist::Record, false);
            }
            return;
        }
        let r = self.inner.borrow_mut().pane_mut(side).state.go_parent();
        self.finish_nav(side, r);
    }

    fn go_back(&self, side: PaneSide) {
        if self.is_async_side(side) {
            let (t, from) = {
                let i = self.inner.borrow();
                let st = &i.pane(side).state;
                (
                    st.history.back_target().map(Path::to_path_buf),
                    st.dir.file_name().map(|n| n.to_string_lossy().into_owned()),
                )
            };
            if let Some(t) = t {
                self.async_navigate(side, &t, from.as_deref(), Hist::Back, false);
            }
            return;
        }
        let r = self.inner.borrow_mut().pane_mut(side).state.go_back();
        self.finish_nav(side, r);
    }

    fn go_forward(&self, side: PaneSide) {
        if self.is_async_side(side) {
            let t = self
                .inner
                .borrow()
                .pane(side)
                .state
                .history
                .forward_target()
                .map(Path::to_path_buf);
            if let Some(t) = t {
                self.async_navigate(side, &t, None, Hist::Forward, false);
            }
            return;
        }
        let r = self.inner.borrow_mut().pane_mut(side).state.go_forward();
        self.finish_nav(side, r);
    }

    fn enter(&self, side: PaneSide) {
        let action = self.inner.borrow().pane(side).state.enter_action();
        match action {
            EnterAction::None => {}
            EnterAction::Parent => self.go_parent(side),
            EnterAction::EnterDir(p) => {
                self.navigate(side, &p, None, true);
            }
            // An executable program or script runs (in a terminal, like the command
            // line); anything else opens with the desktop's default application.
            EnterAction::OpenFile(_) if self.is_remote_side(side) => {
                self.status("Copy the file to the other pane to open it (F5)");
            }
            EnterAction::OpenFile(p) if external::is_runnable_program(&p) => {
                if let (Some(dir), Some(name)) = (p.parent(), p.file_name()) {
                    let shown = format!("./{}", name.to_string_lossy());
                    self.run_in_terminal_window(&quote_arg(&shown), &shown, dir);
                }
            }
            // Files of an administrator tab open in the viewer: the desktop's default
            // application would run as the normal user and could not read protected files.
            EnterAction::OpenFile(_) if self.is_admin_side(side) => {
                self.invoke(ActionId("file.view"));
            }
            // an archive file opens like a folder; a file inside one goes to the viewer
            EnterAction::OpenFile(_) if self.is_archive_side(side) => {
                self.invoke(ActionId("file.view"));
            }
            EnterAction::OpenFile(p) if self.try_open_archive(side, &p) => {}
            EnterAction::OpenFile(p) => match external::open_default(&p) {
                Ok(()) => self.status(format!("Opened {}", p.display())),
                Err(e) => self.status(format!("Cannot open {}: {e}", p.display())),
            },
        }
    }

    fn path_submitted(&self, side: PaneSide, text: &str) -> bool {
        if let Some((target, path)) = turtlegit_core::sftp::parse_url(text) {
            self.connect_remote(side, target, path);
            return true;
        }
        let base = self.inner.borrow().pane(side).state.dir.clone();
        let target = match expand_path(text, &base, home_dir().as_deref()) {
            Ok(p) => p,
            Err(e) => {
                self.status(format!("Invalid path: {e}"));
                return false;
            }
        };
        // inside an archive a path that is one of its folders stays inside; any other leaves it
        if let Some(view) = self
            .inner
            .borrow()
            .pane(side)
            .state
            .source
            .archive()
            .cloned()
        {
            if view.has_folder(&target) {
                return self.navigate(side, &target, None, true);
            }
            drop(view);
        }
        if self.is_archive_side(side) {
            self.leave_archive(side);
        }
        if self.is_async_side(side) {
            return self.async_navigate(side, &target, None, Hist::Record, true);
        }
        let r = self
            .inner
            .borrow_mut()
            .pane_mut(side)
            .state
            .navigate(&target, None, true);
        match r {
            // A file path: show its folder with the cursor on the file.
            Err(FsError::NotADirectory(_)) => match (target.parent(), target.file_name()) {
                (Some(parent), Some(name)) => {
                    self.navigate(side, parent, Some(&name.to_string_lossy()), true)
                }
                _ => false,
            },
            other => self.finish_nav(side, other.map(|()| true)),
        }
    }

    // ---- refresh -----------------------------------------------------------

    fn refresh_side(&self, side: PaneSide, report: bool) {
        if self.is_async_side(side) {
            self.async_reload(side, report);
            return;
        }
        let r = self.inner.borrow_mut().pane_mut(side).state.reload();
        match r {
            Ok(relocated) => {
                self.resync(side, relocated.is_some());
                if let Some(dir) = relocated {
                    self.status(format!("Folder is gone, moved to {}", dir.display()));
                }
            }
            Err(e) if report => self.status(describe_error(&e)),
            Err(e) => tracing::debug!("auto-refresh failed: {e}"),
        }
    }

    /// Re-read both panes (cursor and marks kept by name), then honour a pending reveal.
    fn refresh_all(&self) {
        // Immediate (not debounced) git refresh: the results arrive through `git_refreshed`.
        for side in [PaneSide::Left, PaneSide::Right] {
            if self.is_async_side(side) {
                continue;
            }
            let dir = self.inner.borrow().pane(side).state.dir.clone();
            self.app.git_status().refresh(&dir);
        }
        self.refresh_side(PaneSide::Left, true);
        self.refresh_side(PaneSide::Right, true);
        let pending_admin = self
            .app
            .peek_pending_reveal()
            .is_some_and(|(side, _)| self.is_async_side(side));
        if pending_admin {
            // applied when the listing of the administrator tab arrives (panes/admin.rs)
        } else if let Some((side, path)) = self.app.take_pending_reveal() {
            let found = {
                let mut i = self.inner.borrow_mut();
                let st = &mut i.pane_mut(side).state;
                match (path.parent(), path.file_name()) {
                    (Some(p), Some(n)) if p == st.dir => st.cursor_to_name(&n.to_string_lossy()),
                    _ => false,
                }
            };
            if found {
                self.flush(side, true);
            }
        }
    }

    /// Timer tick: reload panes whose directory changed on disk.
    /// Space: toggle the mark on the cursor row; a folder that becomes marked is measured in the
    /// background (its Size cell shows `?` until the total arrives), an unmarked one loses its size.
    fn toggle_mark_measuring(&self, side: PaneSide) {
        let target = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            st.cursor_entry()
                .filter(|e| e.kind == turtlegit_core::fsmodel::EntryKind::Dir)
                .map(|e| {
                    (
                        st.id,
                        st.dir.join(&e.name),
                        e.name.clone(),
                        st.selection.is_marked(st.selection.cursor()),
                        st.source.session().cloned(),
                    )
                })
        };
        let Some((id, path, name, was_marked, session)) = target else {
            self.edit_selection(side, |s, _| s.toggle_mark(true), true);
            return;
        };
        {
            let mut i = self.inner.borrow_mut();
            let st = &mut i.pane_mut(side).state;
            if was_marked {
                st.dir_sizes.remove(&name);
            } else {
                st.dir_sizes
                    .insert(name.clone(), turtlegit_core::navigation::DirSize::Pending);
            }
        }
        if was_marked {
            if let Some(h) = self.size_jobs.borrow_mut().remove(&(id, name.clone())) {
                h.cancel();
            }
        }
        self.edit_selection(side, |s, _| s.toggle_mark(true), true);
        self.resync(side, true);
        if !was_marked {
            self.start_dir_size(id, path, name, session);
        }
    }

    fn start_dir_size(
        &self,
        id: u64,
        path: PathBuf,
        name: String,
        session: Option<Arc<turtlegit_core::admin::AdminSession>>,
    ) {
        let done = Arc::clone(&self.size_done);
        let key = name.clone();
        let handle = self.app.runner.spawn(
            "dir-size",
            move |ctx| match &session {
                Some(s) => s
                    .dir_size(&path, &|| ctx.is_cancelled())
                    .ok()
                    .map(|t| t.bytes),
                None => {
                    let t =
                        turtlegit_core::props::dir_size(&path, &|| ctx.is_cancelled(), &mut |_| {});
                    (!ctx.is_cancelled()).then_some(t.bytes)
                }
            },
            move |outcome| {
                // `None`: cancelled or unreadable; the cell goes back to <DIR>
                let bytes = match outcome {
                    turtlegit_core::tasks::TaskOutcome::Done(b) => b,
                    _ => None,
                };
                if let Ok(mut q) = done.lock() {
                    q.push((id, name, bytes));
                }
            },
        );
        self.size_jobs.borrow_mut().insert((id, key), handle);
    }

    /// Apply finished folder-size jobs (called from the poll timer).
    fn apply_dir_sizes(&self) {
        let finished: Vec<_> = match self.size_done.lock() {
            Ok(mut q) => std::mem::take(&mut *q),
            Err(_) => return,
        };
        for (id, name, bytes) in finished {
            self.size_jobs.borrow_mut().remove(&(id, name.clone()));
            let hit = self.with_state_by_id(id, |st| {
                // still marked? (an unmarked or navigated-away folder has no entry any more)
                if !st.dir_sizes.contains_key(&name) {
                    return false;
                }
                match bytes {
                    Some(b) => {
                        st.dir_sizes
                            .insert(name.clone(), turtlegit_core::navigation::DirSize::Done(b));
                    }
                    None => {
                        st.dir_sizes.remove(&name);
                    }
                }
                true
            });
            if let Some((side, true, true)) = hit {
                self.resync(side, false);
            }
        }
    }

    fn poll(&self) {
        self.apply_dir_sizes();
        let tick = self.ticks.get().wrapping_add(1);
        self.ticks.set(tick);
        let slow = tick.is_multiple_of(GIT_SLOW_POLL_TICKS);
        self.refresh_locations();
        self.poll_admin_state();
        for side in [PaneSide::Left, PaneSide::Right] {
            let changed = self.inner.borrow().pane(side).state.changed_on_disk();
            if changed {
                self.refresh_side(side, false);
            }
            // `.git/index`, HEAD and the reflog: commits/checkouts made by other programs.
            let (outside, in_repo, dir) = {
                let mut i = self.inner.borrow_mut();
                let p = i.pane_mut(side);
                let outside = p.repo_changed_outside();
                (outside, p.git_root().is_some(), p.state.dir.clone())
            };
            if in_repo && (changed || outside || slow) {
                self.app.git_status().request_refresh(&dir);
            }
        }
    }

    /// Background git refreshes finished: update overlays and badges of the affected panes.
    fn git_refreshed(&self) {
        let roots = self.app.take_git_refreshed();
        for side in [PaneSide::Left, PaneSide::Right] {
            let hit = {
                let i = self.inner.borrow();
                let dir = &i.pane(side).state.dir;
                roots.iter().any(|r| affects(r, dir))
            };
            if hit {
                self.inner.borrow_mut().pane_mut(side).apply_git();
                self.push_infos();
            }
        }
    }

    fn branch_clicked(&self, side: PaneSide) {
        self.set_active(side);
        if self.actions.get(git_actions::SWITCH).is_some() {
            self.invoke(git_actions::SWITCH);
        } else {
            self.status("Switch/Checkout is not available");
        }
    }

    // ---- mouse -------------------------------------------------------------

    fn row_clicked(&self, side: PaneSide, row: i32, ctrl: bool, shift: bool) {
        self.set_active(side);
        let mods = ClickMods { ctrl, shift };
        self.edit_selection(side, |s, _| s.click(row.max(0) as usize, mods), false);
    }

    fn row_double_clicked(&self, side: PaneSide, row: i32) {
        self.edit_selection(side, |s, _| s.set_cursor(row.max(0) as usize, false), false);
        self.enter(side);
    }

    fn sort_requested(&self, side: PaneSide, col: i32) {
        let key = {
            let i = self.inner.borrow();
            i.pane(side)
                .adapter
                .column_ids()
                .get(col.max(0) as usize)
                .and_then(|id| sort_key_for(*id))
        };
        let Some(key) = key else { return };
        self.inner.borrow_mut().pane_mut(side).state.sort_by(key);
        self.resync(side, true);
        self.focus_table(side);
    }

    // ---- keyboard ----------------------------------------------------------

    fn key_intent(&self, side: PaneSide, key: TableKey, ctrl: bool, shift: bool) {
        if self.active() != side {
            self.set_active(side);
        }
        match key {
            // Ctrl+Up opens a new tab (same as Ctrl+T)
            TableKey::Up if ctrl && !shift => {
                self.dispatch_binding(KeyBinding::ctrl(Key::Up));
            }
            TableKey::Up => self.edit_selection(side, |s, _| s.up(shift), true),
            TableKey::Down => self.edit_selection(side, |s, _| s.down(shift), true),
            TableKey::PageUp | TableKey::PageDown if ctrl && shift => {
                // Ctrl+Shift+PageUp/PageDown move the tab
                let key = if matches!(key, TableKey::PageUp) {
                    Key::PageUp
                } else {
                    Key::PageDown
                };
                self.dispatch_binding(KeyBinding {
                    key,
                    ctrl: true,
                    alt: false,
                    shift: true,
                });
            }
            TableKey::PageUp => self.edit_selection(side, |s, p| s.page_up(p, shift), true),
            TableKey::PageDown => self.edit_selection(side, |s, p| s.page_down(p, shift), true),
            TableKey::Home => self.edit_selection(side, |s, _| s.home(shift), true),
            TableKey::End => self.edit_selection(side, |s, _| s.end(shift), true),
            // Space also measures a folder it marks; Insert and every other way of marking do not
            TableKey::ToggleMark => self.toggle_mark_measuring(side),
            TableKey::ToggleMarkAdvance => {
                self.edit_selection(side, |s, _| s.toggle_mark(true), true)
            }
            TableKey::SelectAll => self.edit_selection(side, |s, _| s.select_all(), false),
            TableKey::DeselectAll => self.edit_selection(side, |s, _| s.clear(), false),
            TableKey::Invert => self.edit_selection(side, |s, _| s.invert(), false),
            TableKey::SelectPattern => self.open_prompt(side, true),
            TableKey::DeselectPattern => self.open_prompt(side, false),
            TableKey::Enter if ctrl || shift => {
                self.dispatch_binding(KeyBinding {
                    key: Key::Enter,
                    ctrl,
                    alt: false,
                    shift,
                });
            }
            TableKey::Enter => self.enter(side),
            TableKey::Backspace => self.go_parent(side),
            TableKey::Delete => {
                self.dispatch_binding(KeyBinding {
                    key: Key::Delete,
                    ctrl,
                    alt: false,
                    shift,
                });
            }
            TableKey::Rename => {
                self.dispatch_binding(KeyBinding {
                    key: Key::F(2),
                    ctrl,
                    alt: false,
                    shift,
                });
            }
            TableKey::Tab => self.switch_pane(),
            TableKey::Escape => {
                if !self.cancel_admin_jobs(side)
                    && !self.cancel_remote_jobs(side)
                    && !self.cancel_archive_jobs(side)
                {
                    self.status("");
                }
            }
        }
    }

    /// Keys the table does not use: shortcuts through the action registry.
    fn key_text(&self, side: PaneSide, text: &str, ctrl: bool, alt: bool, shift: bool) -> bool {
        if text == BACKTAB {
            self.set_active(side);
            if ctrl {
                // Ctrl+Shift+Tab (the toolkit reports Shift+Tab as Backtab)
                return self.dispatch_binding(KeyBinding {
                    key: Key::Tab,
                    ctrl: true,
                    alt: false,
                    shift: true,
                });
            }
            self.switch_pane();
            return true;
        }
        let Some(binding) = binding_from_text(text, ctrl, alt, shift) else {
            return false;
        };
        if self.active() != side {
            self.set_active(side);
        }
        if self.dispatch_binding(binding) {
            return true;
        }
        // Plain typing in a pane starts the command line (as in Total Commander).
        if !ctrl && !alt && is_typable(text) {
            self.start_command(text);
            return true;
        }
        false
    }

    /// Move to the command line with `typed` appended to what is already there.
    fn start_command(&self, typed: &str) {
        self.with_window(|w| {
            let mut full = w.invoke_command_text().to_string();
            full.push_str(typed);
            let len = full.len() as i32;
            w.invoke_start_command(full.into(), len);
        });
    }

    fn switch_pane(&self) {
        let next = self.active().other();
        self.set_active(next);
        self.focus_table(next);
        self.push_infos();
    }

    fn fkey(&self, n: i32) {
        let binding = KeyBinding::plain(Key::F(n.clamp(1, 12) as u8));
        if !self.dispatch_binding(binding) {
            self.status(format!("F{n} is not assigned"));
        }
    }

    // ---- prompt (+ / -) ----------------------------------------------------

    fn open_prompt(&self, side: PaneSide, select: bool) {
        self.inner.borrow_mut().prompt = Some(Prompt { side, select });
        let label = if select {
            "Select (*, ?, ; separates patterns):"
        } else {
            "Deselect (*, ?, ; separates patterns):"
        };
        self.with_window(|w| {
            w.set_prompt_label(label.into());
            w.set_prompt_text("*".into());
            w.set_prompt_visible(true);
        });
    }

    fn prompt_accepted(&self, text: &str) {
        let prompt = self.inner.borrow_mut().prompt.take();
        self.with_window(|w| w.set_prompt_visible(false));
        let Some(Prompt { side, select }) = prompt else {
            return;
        };
        let mut matched = 0;
        self.edit_selection(side, |s, _| matched = s.select_pattern(text, select), false);
        let verb = if select { "marked" } else { "unmarked" };
        self.status(format!("{matched} entries {verb} by `{}`", text.trim()));
        self.focus_table(side);
    }

    /// Prompt closed without a pattern (Escape or focus loss).
    fn prompt_closed(&self) {
        let prompt = self.inner.borrow_mut().prompt.take();
        if let Some(p) = prompt {
            self.with_window(|w| w.set_prompt_visible(false));
            self.focus_table(p.side);
        }
    }

    // ---- actions -----------------------------------------------------------

    /// `ActionContext` from the live panes right now.
    pub fn context(&self) -> ActionContext {
        let i = self.inner.borrow();
        let other = i.active.other();
        build_context(i.active, &i.pane(i.active).state, &i.pane(other).state)
    }

    fn dispatch_binding(&self, binding: KeyBinding) -> bool {
        match self.actions.find_by_key(&binding) {
            Some(action) => {
                let id = action.id;
                self.invoke(id);
                true
            }
            None => false,
        }
    }

    fn invoke(&self, id: ActionId) {
        let ctx = self.context(); // borrow released: handlers may call back into the UI
        self.invoke_with(id, &ctx);
    }

    fn invoke_with(&self, id: ActionId, ctx: &ActionContext) {
        if self.is_archive_side(ctx.active_pane) {
            match id.0 {
                "file.copy" => {
                    self.archive_copy_out(ctx.active_pane, ctx);
                    return;
                }
                "file.view" => {
                    self.archive_view_file(ctx.active_pane, ctx);
                    return;
                }
                _ if archive::archive_blocked(id)
                    || turtlegit_core::adminmode::is_git_action(&id) =>
                {
                    self.status(format!("{}: not available inside it", archive::READ_ONLY));
                    return;
                }
                _ => {}
            }
        }
        if matches!(id.0, "file.copy" | "file.move" | "file.paste")
            && self.is_archive_side(ctx.active_pane.other())
        {
            self.status(format!(
                "{}: nothing can be copied or moved into it",
                archive::READ_ONLY
            ));
            return;
        }
        if turtlegit_core::adminmode::is_git_action(&id) && self.is_admin_side(ctx.active_pane) {
            self.status("Git is not available in an administrator tab");
            return;
        }
        if self.is_remote_side(ctx.active_pane) {
            if turtlegit_core::adminmode::is_git_action(&id) {
                self.status("Git is not available in an SFTP tab");
                return;
            }
            if remote_blocked(id) {
                self.status("Not available in an SFTP tab");
                return;
            }
        }
        if admin_blocked(id) && self.is_admin_side(ctx.active_pane) {
            self.status("Not available in an administrator tab");
            return;
        }
        let ctx = ctx.clone();
        match self.actions.invoke(id, &ctx) {
            Ok(Ok(())) | Ok(Err(ActionError::Cancelled)) => {}
            Ok(Err(ActionError::Failed(m))) => {
                tracing::warn!("{id} failed: {m}");
                self.status(m);
            }
            Err(e @ RegistryError::Disabled(_)) => {
                let label = self
                    .actions
                    .get(id)
                    .map_or_else(String::new, |a| format!("{}: ", a.label));
                self.status(format!("{label}not available here"));
                tracing::debug!("{e}");
            }
            Err(e) => self.status(e.to_string()),
        }
    }

    /// The global "show hidden files" setting (one value for every pane and tab).
    fn hidden_files(&self) -> bool {
        self.app.settings.lock().is_ok_and(|s| s.show_hidden)
    }

    /// Set the global hidden-files option: stored in the settings, applied to the active
    /// tab of both panes now and to every background tab (which re-lists when shown).
    fn set_hidden_everywhere(&self, show: bool) {
        if let Ok(mut st) = self.app.settings.lock() {
            st.show_hidden = show;
        }
        {
            let mut i = self.inner.borrow_mut();
            for side in [PaneSide::Left, PaneSide::Right] {
                for slot in i.tabs_mut(side).items_mut() {
                    if let Some(st) = slot.as_mut() {
                        st.options.show_hidden = show;
                    }
                }
            }
        }
        for s in [PaneSide::Left, PaneSide::Right] {
            let r = self
                .inner
                .borrow_mut()
                .pane_mut(s)
                .state
                .set_show_hidden(show);
            match r {
                Ok(()) => self.resync(s, false),
                Err(e) => self.status(describe_error(&e)),
            }
        }
        self.status(if show {
            "Showing hidden files"
        } else {
            "Hiding hidden files"
        });
    }

    /// Pane-level commands posted by the builtin actions (see `features/builtin.rs`).
    fn command(self: &Rc<Self>, name: &str) {
        let side = self.active();
        match name {
            "refresh" => self.refresh_all(),
            "main-menu" => self.main_menu(),
            "compare-marked" => {
                // marked items of both panes together; the left pane's file is "old"
                let mut files = Vec::new();
                {
                    let i = self.inner.borrow();
                    for side in [PaneSide::Left, PaneSide::Right] {
                        files.extend(i.pane(side).state.marked_paths());
                    }
                }
                if files.len() != 2 {
                    self.status("Mark exactly two files to compare");
                } else if !files.iter().all(|f| f.is_file()) {
                    self.status("Only files can be compared (not folders)");
                } else {
                    crate::features::git_diff::open_compare_files(&self.app, &files[0], &files[1]);
                }
            }
            "copy-names" | "copy-paths" => {
                let targets = self.context().targets();
                if targets.is_empty() {
                    self.status("Nothing to copy");
                } else {
                    let full = name == "copy-paths";
                    let text = targets
                        .iter()
                        .map(|p| {
                            if full {
                                p.to_string_lossy().into_owned()
                            } else {
                                p.file_name().map_or_else(
                                    || p.to_string_lossy().into_owned(),
                                    |n| n.to_string_lossy().into_owned(),
                                )
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.with_window(|w| w.invoke_copy_to_clipboard(text.into()));
                    self.status(format!(
                        "Copied {} {} to the clipboard",
                        targets.len(),
                        if full { "paths" } else { "names" }
                    ));
                }
            }
            "toggle-hidden" => self.set_hidden_everywhere(!self.hidden_files()),
            "git-overlays" => {
                let on = !self.inner.borrow().left.overlays();
                for s in [PaneSide::Left, PaneSide::Right] {
                    self.inner.borrow_mut().pane_mut(s).set_overlays(on);
                }
                if let Ok(mut st) = self.app.settings.lock() {
                    st.git_overlays = on;
                }
                self.push_infos();
                self.status(if on {
                    "Git status overlays on"
                } else {
                    "Git status overlays off"
                });
            }
            "select-group" => self.open_prompt(side, true),
            "unselect-group" => self.open_prompt(side, false),
            "select-all" => self.edit_selection(side, |s, _| s.select_all(), false),
            "unselect-all" => self.edit_selection(side, |s, _| s.clear(), false),
            "invert" => self.edit_selection(side, |s, _| s.invert(), false),
            "focus-command" => self.with_window(|w| w.invoke_focus_command()),
            "hidden-on" => self.set_hidden_everywhere(true),
            "hidden-off" => self.set_hidden_everywhere(false),
            "admin-toggle" => self.toggle_admin(side),
            "sftp-connect" => {
                if let Some((side, target, path)) = self.app.take_pending_connect() {
                    self.connect_remote(side, target, path);
                }
            }
            "admin-offer" => self.offer_from_hub(),
            "admin-retry" => self.retry_from_hub(),
            "tab-new" => self.new_tab_from_active(side),
            "tab-close" => {
                let idx = self.inner.borrow().tabs(side).active_index();
                self.close_tab(side, idx);
            }
            "tab-next" => self.step_tab(side, TabStep::Next),
            "tab-prev" => self.step_tab(side, TabStep::Prev),
            "tab-open-dir" => self.open_cursor_dir_in_tab(side),
            name @ ("tab-move-left" | "tab-move-right") => {
                let (cur, len) = {
                    let i = self.inner.borrow();
                    (i.tabs(side).active_index(), i.tabs(side).len())
                };
                let to = if name == "tab-move-left" {
                    cur.checked_sub(1)
                } else {
                    Some(cur + 1).filter(|n| *n < len)
                };
                if let Some(to) = to {
                    self.move_tab(side, cur, to);
                }
            }
            n if n.starts_with("tab-goto-") => {
                if let Ok(k) = n["tab-goto-".len()..].parse::<usize>() {
                    // Ctrl+9 is the last tab, as in browsers
                    let last = self.inner.borrow().tabs(side).len() - 1;
                    let idx = if k == 9 { last } else { k.saturating_sub(1) };
                    self.step_tab(side, TabStep::Index(idx));
                }
            }
            "rename" => self.begin_rename(side, None),
            "unmark" => self.edit_selection(side, |s, _| s.clear(), false),
            "edit-path" => self.with_window(|w| w.invoke_begin_path_edit(index_of(side))),
            "back" => self.go_back(side),
            "forward" => self.go_forward(side),
            "parent" => self.go_parent(side),
            "swap" => self.swap_panes(),
            "goto" => {
                if let Some((side, path)) = self.app.take_pending_goto() {
                    self.set_active(side);
                    if path.is_dir() {
                        self.navigate(side, &path, None, true);
                    } else if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
                        self.navigate(side, dir, Some(&name.to_string_lossy()), true);
                    }
                    self.focus_table(side);
                }
            }
            "mirror" => {
                let dir = self.inner.borrow().pane(side).state.dir.clone();
                self.navigate(side.other(), &dir, None, true);
            }
            // Ctrl+Right in the left pane / Ctrl+Left in the right pane: show the folder under the
            // cursor (or, off a folder, this pane's folder) in the other pane's active tab.
            "push-right" | "push-left" => {
                let from = if name == "push-right" {
                    PaneSide::Left
                } else {
                    PaneSide::Right
                };
                if side == from {
                    let dir = {
                        let i = self.inner.borrow();
                        let st = &i.pane(side).state;
                        match st.entry_at_row(st.selection.cursor()) {
                            Some(e) if e.is_dir_like() => e.path.clone(),
                            _ => st.dir.clone(),
                        }
                    };
                    self.navigate(side.other(), &dir, None, true);
                }
            }
            other => tracing::warn!("unknown pane command `{other}`"),
        }
    }

    // ---- inline rename (F2) ------------------------------------------------

    /// Open the inline editor on the cursor row (`text` overrides the initial
    /// text, used to re-open after a failed rename).
    fn begin_rename(&self, side: PaneSide, text: Option<&str>) {
        if self.is_archive_side(side) {
            self.status(format!(
                "{}: nothing can be renamed in it",
                archive::READ_ONLY
            ));
            return;
        }
        let (row, name, is_dir) = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            let row = st.selection.cursor();
            match st.entry_at_row(row) {
                Some(e) => (row, e.name.clone(), e.is_dir_like()),
                None => return, // `..` row or empty pane
            }
        };
        let end = if text.is_some() {
            -1
        } else {
            rename_select_end(&name, is_dir)
        };
        let initial = text.map_or(name, str::to_owned);
        self.with_window(|w| w.invoke_begin_edit(index_of(side), row as i32, initial.into(), end));
    }

    fn rename_accepted(self: &Rc<Self>, side: PaneSide, row: i32, text: &str) {
        let path = {
            let i = self.inner.borrow();
            i.pane(side)
                .state
                .entry_at_row(row.max(0) as usize)
                .map(|e| e.path.clone())
        };
        let Some(path) = path else {
            return self.focus_table(side);
        };
        self.rename_to(side, path, text);
    }

    fn rename_done(&self, side: PaneSide, old: &Path, new: PathBuf) {
        if new != old {
            let name = new.file_name().map(|n| n.to_string_lossy().into_owned());
            self.status(format!("Renamed to {}", name.unwrap_or_default()));
            self.app.reveal_after_refresh(side, &new);
            self.refresh_all();
        }
        self.focus_table(side);
    }

    /// Inline rename on an SFTP server; an existing name is refused.
    fn rename_to_remote(&self, side: PaneSide, path: PathBuf, text: &str) {
        let ep = self.app.sftp.ep(side);
        let name = text.trim();
        let done = fileops::validate_name(name).and_then(|()| {
            let new = path.with_file_name(name);
            ep.rename(&path, &new).map(|()| new)
        });
        match done {
            Ok(new) => self.rename_done(side, &path, new),
            Err(e) => {
                self.status(format!("Cannot rename: {e}"));
                self.begin_rename(side, Some(text));
            }
        }
    }

    /// Rename `path` to `text`; a name that exists opens the Rename / Overwrite / Cancel dialog.
    fn rename_to(self: &Rc<Self>, side: PaneSide, path: PathBuf, text: &str) {
        if let Some(session) = self.app.admin.session(side) {
            return self.rename_to_admin(side, path, text, session);
        }
        if self.app.sftp.is_remote(side) {
            return self.rename_to_remote(side, path, text);
        }
        match fileops::rename_item(&path, text) {
            Ok(new) => self.rename_done(side, &path, new),
            Err(fileops::FileOpError::AlreadyExists(_)) => {
                let (weak, from, name) = (Rc::downgrade(self), path.clone(), text.to_owned());
                crate::features::fileops::rename_conflict(&path, text, move |choice| {
                    let Some(ui) = weak.upgrade() else { return };
                    use crate::features::fileops::RenameChoice as C;
                    match choice {
                        C::Rename(n) => ui.rename_to(side, from.clone(), &n),
                        C::Overwrite => match fileops::rename_overwrite(&from, &name) {
                            Ok(new) => ui.rename_done(side, &from, new),
                            Err(e) => {
                                ui.status(format!("Cannot rename: {e}"));
                                ui.begin_rename(side, Some(&name));
                            }
                        },
                        C::Cancel => {
                            ui.status("Rename cancelled".to_owned());
                            ui.focus_table(side);
                        }
                    }
                });
            }
            Err(e) => {
                self.status(format!("Cannot rename: {e}"));
                if self.offer_retry_admin(
                    side,
                    RetryOp::Rename {
                        path: path.clone(),
                        text: text.to_owned(),
                    },
                    &e.to_string(),
                ) {
                    return;
                }
                self.begin_rename(side, Some(text));
            }
        }
    }

    // ---- context menu (right click) ---------------------------------------

    /// Right button held while moving over rows: mark rows `from..=to` of `side` (like Space on
    /// each) and put the cursor on `to`; with `unmark` (the drag started on a marked row) the rows
    /// are unmarked instead and nothing new gets marked. The pane becomes the active one.
    fn rows_marked(&self, side: PaneSide, from: i32, to: i32, unmark: bool) {
        self.set_active(side);
        let (from, to) = (from.max(0) as usize, to.max(0) as usize);
        self.edit_selection(
            side,
            |s, _| {
                s.set_cursor(to, false);
                if unmark {
                    s.unmark_range(from, to);
                } else {
                    s.select_range(from, to, true);
                }
            },
            false,
        );
    }

    fn context_requested(&self, side: PaneSide, row: i32, x: f32, y: f32) {
        self.set_active(side);
        let on_item = row >= 0
            && self
                .inner
                .borrow()
                .pane(side)
                .state
                .entry_at_row(row as usize)
                .is_some();
        if on_item {
            let marked = self
                .inner
                .borrow()
                .pane(side)
                .state
                .selection
                .is_marked(row as usize);
            if !marked {
                // Right click on an unmarked row acts on that row only.
                self.edit_selection(
                    side,
                    |s, _| {
                        s.clear();
                        s.set_cursor(row as usize, false);
                    },
                    false,
                );
            }
        }
        let mut action = self.context();
        let target = if on_item {
            MenuTarget::Selection
        } else {
            action.cursor = None;
            action.marked.clear();
            MenuTarget::Background
        };
        let mut tree = self.menus.build(&MenuContext {
            action: action.clone(),
            target,
        });
        if self.is_async_side(side) {
            tree = turtlegit_core::adminmode::strip_git(tree);
        }
        let actions = Arc::clone(&self.actions);
        let flat = menuview::flatten(&tree, &|id| {
            (
                actions.is_enabled(id, &action),
                actions.get(id).and_then(|a| a.shortcut),
            )
        });
        if flat.top.is_empty() {
            return;
        }
        self.show_menu(flat, action, x, y);
    }

    fn show_menu(&self, flat: FlatMenu, action: ActionContext, x: f32, y: f32) {
        let top = to_model(&flat.top);
        *self.menu.borrow_mut() = flat;
        *self.menu_ctx.borrow_mut() = Some(action);
        self.with_window(|w| {
            w.set_menu_items(top);
            w.set_menu_sub_items(to_model(&[]));
            w.set_menu_x(x);
            w.set_menu_y(y);
            w.set_menu_visible(true);
        });
    }

    /// Menu bar button `idx` (0 Files, 1 Mark, 2 Settings) opens its drop-down below it.
    fn menu_bar(&self, idx: i32, x: f32, y: f32) {
        use turtlegit_core::menu::MenuEntry;
        let item = |label: &str, id: &'static str| MenuEntry::item(label, ActionId(id));
        let tree = match idx {
            0 => vec![
                item("Show properties", "file.properties"),
                MenuEntry::Separator,
                item("Multi-rename...", "file.multirename"),
                item("Undo last multi-rename", "file.multirename-undo"),
                item("Pack...", "archive.pack"),
                item("Browse archive...", "archive.browse"),
                item("Extract here", "archive.extract-here"),
                item("Extract to other pane", "archive.extract-other"),
                MenuEntry::Separator,
                item("Compare files by content", "file.compare-marked"),
                MenuEntry::Separator,
                MenuEntry::submenu(
                    "Generate checksum",
                    vec![
                        item("SHA-256", "checksum.sha256"),
                        item("SHA-1", "checksum.sha1"),
                        item("MD5", "checksum.md5"),
                        item("CRC-32", "checksum.crc32"),
                    ],
                ),
                MenuEntry::Separator,
                item("Exit", "app.quit"),
            ],
            1 => vec![
                item("Select group...", "mark.select-group"),
                item("Unselect group...", "mark.unselect-group"),
                MenuEntry::Separator,
                item("Select all", "mark.select-all"),
                item("Unselect all", "mark.unselect-all"),
                item("Invert selection", "mark.invert"),
                MenuEntry::Separator,
                item("Copy selected names to clipboard", "mark.copy-names"),
                item(
                    "Copy selected names with path to clipboard",
                    "mark.copy-paths",
                ),
            ],
            2 => commands_menu(self.app.admin.available()),
            3 => show_menu(self.hidden_files()),
            4 if self.is_async_side(self.active()) => {
                self.status("Git is not available in an administrator or SFTP tab");
                return;
            }
            4 => {
                let git = self.git_menu_entries();
                if git.is_empty() {
                    self.status("No git actions available here");
                    return;
                }
                git
            }
            _ => vec![
                item("Options...", "settings.options"),
                item("Manage favourites...", "fav.manage"),
                MenuEntry::Separator,
                item("Toggle Theme", "view.theme"),
            ],
        };
        self.open_menu_tree(&tree, x, y);
    }

    fn open_menu_tree(&self, tree: &[turtlegit_core::menu::MenuEntry], x: f32, y: f32) {
        let action = self.context();
        let actions = Arc::clone(&self.actions);
        let flat = menuview::flatten(tree, &|id| {
            (
                actions.is_enabled(id, &action),
                actions.get(id).and_then(|a| a.shortcut),
            )
        });
        self.show_menu(flat, action, x, y);
    }

    /// F9: open the Commands menu below its menu bar button.
    fn main_menu(&self) {
        self.with_window(|w| w.invoke_open_menubar(2));
    }

    /// The entries of the right-click "TurtleGIT" submenu for the current selection (inside
    /// a repository), or the clone/init entries outside one.
    fn git_menu_entries(&self) -> Vec<turtlegit_core::menu::MenuEntry> {
        use turtlegit_core::menu::MenuEntry;
        let action = self.context();
        let target = if action.targets().is_empty() {
            MenuTarget::Background
        } else {
            MenuTarget::Selection
        };
        let tree = self.menus.build(&MenuContext { action, target });
        for e in &tree {
            if let MenuEntry::Submenu { label, entries } = e {
                if label == "TurtleGIT" {
                    return entries.clone();
                }
            }
        }
        // outside a repository: the top-level git entries (Clone here, Create repository here)
        tree.into_iter()
            .filter(|e| matches!(e, MenuEntry::Item { action, .. } if action.0.starts_with("git.")))
            .collect()
    }

    fn menu_submenu(&self, slot: i32) {
        let items = self
            .menu
            .borrow()
            .subs
            .get(slot.max(0) as usize)
            .map(|s| to_model(s));
        if let Some(items) = items {
            self.with_window(|w| w.set_menu_sub_items(items));
        }
    }

    fn menu_activated(&self, slot: i32) {
        let id = self
            .menu
            .borrow()
            .actions
            .get(slot.max(0) as usize)
            .copied();
        let star = self.star.borrow_mut().take();
        let menu_ctx = self.menu_ctx.borrow_mut().take();
        self.close_menu(true);
        if let Some(star) = star {
            self.star_activated(&star, slot);
            self.focus_table(star.side);
            return;
        }
        if let Some(id) = id {
            match menu_ctx {
                Some(ctx) => self.invoke_with(id, &ctx),
                None => self.invoke(id),
            }
        }
    }

    fn close_menu(&self, refocus: bool) {
        self.with_window(|w| w.set_menu_visible(false));
        *self.star.borrow_mut() = None;
        *self.menu.borrow_mut() = FlatMenu::default();
        *self.menu_ctx.borrow_mut() = None;
        if refocus {
            self.focus_table(self.active());
        }
    }

    /// Exchange the contents of the two panes; the active pane follows its content.
    fn swap_panes(&self) {
        {
            let mut i = self.inner.borrow_mut();
            let Inner {
                left,
                right,
                active,
                left_tabs,
                right_tabs,
                ..
            } = &mut *i;
            std::mem::swap(left, right);
            std::mem::swap(left_tabs, right_tabs);
            left.side = PaneSide::Left;
            right.side = PaneSide::Right;
            *active = active.other();
        }
        let active = self.active();
        {
            let i = self.inner.borrow();
            self.with_window(|w| {
                w.set_left_rows(i.left.adapter.rows_model());
                w.set_left_columns(i.left.adapter.columns_model());
                w.set_right_rows(i.right.adapter.rows_model());
                w.set_right_columns(i.right.adapter.columns_model());
                w.set_active_pane(index_of(active));
            });
        }
        self.push_infos();
        self.focus_table(active);
    }

    // ---- persistence -------------------------------------------------------

    /// Store directories and view options for the next start.
    pub fn save_into(&self, s: &mut Settings) {
        let i = self.inner.borrow();
        s.left_path = Some(i.left.state.persist_dir());
        s.right_path = Some(i.right.state.persist_dir());
        s.show_hidden = i.left.state.options.show_hidden;
        s.left_view = i.left.state.view_state();
        s.right_view = i.right.state.view_state();
        s.git_overlays = i.left.overlays();
        s.left_tabs = tabs_setting(&i, PaneSide::Left);
        s.right_tabs = tabs_setting(&i, PaneSide::Right);
    }
}

/// Actions that work on the real file system as the user (desktop default application,
/// checksums through `File::open`) and have no administrator counterpart.
fn admin_blocked(id: ActionId) -> bool {
    id.0 == "file.open" || id.0.starts_with("checksum.") || id.0 == "file.compare"
}

/// Actions that need a local file system (opening with another program, viewing, archives,
/// searching, comparing, the clipboard) and have no SFTP counterpart.
fn remote_blocked(id: ActionId) -> bool {
    let n = id.0;
    matches!(
        n,
        "file.open"
            | "file.compare"
            | "file.clip-copy"
            | "file.clip-cut"
            | "file.paste"
            | "file.multirename"
            | "file.multirename-undo"
            | "search.find"
            | "tools.compare-dirs"
            | "tab.admin"
    ) || n.starts_with("checksum.")
        || n.starts_with("archive.")
}

#[derive(Clone, Copy)]
enum TabStep {
    Next,
    Prev,
    Index(usize),
}

/// Make `model` show `items`: row by row when the length is unchanged (keeps the
/// repeater alive), else replaced.
fn sync_model(model: &VecModel<TabItem>, items: Vec<TabItem>) {
    if model.row_count() == items.len() {
        for (n, it) in items.into_iter().enumerate() {
            if model.row_data(n).is_none_or(|old| old != it) {
                model.set_row_data(n, it);
            }
        }
    } else {
        model.set_vec(items);
    }
}

fn tabs_setting(i: &Inner, side: PaneSide) -> PaneTabsSetting {
    let tabs = i.tabs(side);
    let active = tabs.active_index();
    let mut new_active = 0;
    let mut list = Vec::new();
    for (n, slot) in tabs.items().iter().enumerate() {
        let st = if n == active {
            &i.pane(side).state
        } else {
            match slot.as_ref() {
                Some(s) => s,
                None => continue,
            }
        };
        // a tab on an SFTP server is not restored (the login needs the user)
        if st.is_remote() {
            continue;
        }
        if n <= active {
            new_active = list.len();
        }
        list.push(TabSetting {
            path: st.persist_dir(),
            view: st.view_state(),
        });
    }
    PaneTabsSetting {
        tabs: list,
        active: new_active,
    }
}

/// The active tab's state plus the tab list for a pane at start-up. Stored tabs whose
/// folder is gone are dropped; with no stored tabs (old settings file) the pane starts
/// with one tab from the legacy path/view settings.
fn restore_tabs(
    path: &Option<std::path::PathBuf>,
    view: &turtlegit_core::settings::PaneViewState,
    stored: &PaneTabsSetting,
    home: &Path,
    hidden: bool,
) -> (PaneState, TabList<Option<PaneState>>) {
    let options = |v: &turtlegit_core::settings::PaneViewState| {
        let mut o = options_from_view(v);
        o.show_hidden = hidden;
        o
    };
    let stored = stored.pruned(|p| p.is_dir());
    let mut states: Vec<Option<PaneState>> = Vec::new();
    let mut active = 0;
    for (n, t) in stored.tabs.iter().enumerate() {
        if let Ok(st) = PaneState::open(&t.path, options(&t.view)) {
            if n <= stored.active {
                active = states.len();
            }
            states.push(Some(st));
        }
    }
    if states.is_empty() {
        let st = PaneState::open_with_fallback(path.as_deref(), home, options(view));
        return (st, TabList::new(None));
    }
    let current = states[active].take().expect("active tab state");
    let list = TabList::from_items(states, active).expect("at least one tab");
    (current, list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use turtlegit_core::actions::Action;

    #[test]
    fn fkey_labels_prefer_registered_actions() {
        let mut r = ActionRegistry::new();
        r.register(
            Action::new(ActionId("t.copy"), "Copy files", |_| Ok(()))
                .with_shortcut(KeyBinding::plain(Key::F(5))),
        )
        .unwrap();
        r.register(
            Action::new(ActionId("t.x"), "Other", |_| Ok(()))
                .with_shortcut(KeyBinding::ctrl(Key::F(6))),
        )
        .unwrap();
        let l = fkey_labels(&r);
        assert_eq!(l.len(), 7); // F3-F8 and F10; no F1, F2, F9
        assert_eq!(l[0], (3, "View".to_owned(), false));
        assert_eq!(l[2], (5, "Copy files".to_owned(), true));
        assert_eq!(l[3], (6, "Move".to_owned(), false)); // only Ctrl+F6 is bound
        assert_eq!(l[6], (10, "Quit".to_owned(), false));
        assert!(l.iter().all(|(n, _, _)| ![1, 2, 9].contains(n)));
    }

    #[test]
    fn menu_items_convert_to_slint_rows() {
        use turtlegit_core::menu::MenuEntry;
        let flat = menuview::flatten(
            &[
                MenuEntry::item("Copy", ActionId("t.copy")),
                MenuEntry::Separator,
                MenuEntry::submenu("More", vec![MenuEntry::item("X", ActionId("t.x"))]),
            ],
            &|_| (true, Some(KeyBinding::plain(Key::F(5)))),
        );
        let m = to_model(&flat.top);
        assert_eq!(m.row_count(), 3);
        let first = m.row_data(0).unwrap();
        assert_eq!(first.label.as_str(), "Copy");
        assert_eq!(first.shortcut.as_str(), "F5");
        assert!(first.enabled);
        assert_eq!((first.kind, first.index), (0, 0));
        assert_eq!(m.row_data(1).unwrap().kind, 1);
        let sub = m.row_data(2).unwrap();
        assert_eq!((sub.kind, sub.index), (2, 0));
        assert_eq!(to_model(&flat.subs[0]).row_data(0).unwrap().index, 1);
    }

    #[test]
    fn typable_characters() {
        assert!(is_typable("a"));
        assert!(is_typable("Z"));
        assert!(is_typable("7"));
        assert!(is_typable("é"));
        assert!(is_typable("."));
        assert!(!is_typable(""));
        assert!(!is_typable("ab"));
        assert!(!is_typable("\n"));
        assert!(!is_typable("\u{1b}"));
        assert!(!is_typable("\u{F700}")); // arrow key
    }

    #[test]
    fn restore_tabs_drops_missing_and_keeps_active() {
        use turtlegit_core::settings::PaneViewState;
        let base = std::env::temp_dir().join(format!("tg-restore-tabs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let tab = |p: &Path| TabSetting {
            path: p.to_path_buf(),
            view: PaneViewState::default(),
        };
        let stored = PaneTabsSetting {
            tabs: vec![tab(&a), tab(&base.join("gone")), tab(&b)],
            active: 2,
        };
        let view = PaneViewState::default();
        let (cur, list) = restore_tabs(&None, &view, &stored, Path::new("/"), false);
        assert_eq!(cur.dir, b);
        assert_eq!((list.len(), list.active_index()), (2, 1));
        assert!(list.active().is_none());
        assert_eq!(list.get(0).unwrap().as_ref().unwrap().dir, a);

        // old settings file: no tabs -> one tab from the legacy path
        let (cur, list) = restore_tabs(
            &Some(a.clone()),
            &view,
            &PaneTabsSetting::default(),
            Path::new("/"),
            true,
        );
        // the global option overrides whatever each tab stored
        assert!(cur.options.show_hidden);
        assert_eq!((cur.dir, list.len()), (a, 1));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sides_map_to_indices() {
        assert_eq!(side_of(0), PaneSide::Left);
        assert_eq!(side_of(1), PaneSide::Right);
        assert_eq!(index_of(PaneSide::Right), 1);
    }
}
