//! SFTP: the "Connect to server..." dialog, saved connections and the entries of the star menu.
//!
//! The connection itself belongs to the pane code (`panes/remote.rs`: a new tab, listing on worker
//! threads); this module only collects what to connect to and hands it over with
//! [`AppHandle::request_connect`]. Saved connections live in `Settings::sftp_connections`
//! (never a password); the hosts of `~/.ssh/config` are offered next to them.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};
use turtlegit_core::actions::{Action, ActionError, ActionId, ActionRegistry, PaneSide};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::navigation::home_dir;
use turtlegit_core::sftp::{keyring, user_config_hosts, SavedConnection, Target};

use crate::app::AppHandle;
use crate::theme;
use crate::{ConnRow, ConnectDialog};

pub const CONNECT: ActionId = ActionId("sftp.connect");

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    // Menu-only (Commands menu and star menu): no shortcut.
    let action = Action::new(CONNECT, "Connect to server...", move |ctx| {
        show(&app, ctx.active_pane).map_err(|e| {
            let msg = format!("Cannot open the connect dialog: {e}");
            app.set_status(msg.clone());
            ActionError::Failed(msg)
        })
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {CONNECT}: {e}");
    }
}

/// One place to connect to, as offered in lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub label: String,
    pub target: Target,
    pub path: Option<PathBuf>,
    /// From `~/.ssh/config` rather than saved here.
    pub from_config: bool,
}

/// Saved connections first, then the aliases of `~/.ssh/config` that are not saved already.
pub fn servers(app: &AppHandle) -> Vec<Server> {
    let saved: Vec<SavedConnection> = app
        .settings
        .lock()
        .map(|s| s.sftp_connections.clone())
        .unwrap_or_default();
    let mut out: Vec<Server> = saved
        .iter()
        .filter_map(|c| {
            Some(Server {
                label: c.label(),
                target: c.target()?,
                path: c.start_path(),
                from_config: false,
            })
        })
        .collect();
    if let Some(home) = home_dir() {
        for h in user_config_hosts(&home) {
            if saved.iter().any(|c| c.host.trim() == h) {
                continue;
            }
            if let Some(target) = Target::parse(&h) {
                out.push(Server {
                    label: h,
                    target,
                    path: None,
                    from_config: true,
                });
            }
        }
    }
    out
}

fn persist(app: &AppHandle) {
    if let Ok(s) = app.settings.lock() {
        if let Err(e) = s.save() {
            tracing::warn!("could not save settings: {e}");
        }
    }
}

thread_local! {
    static OPEN: RefCell<Option<Weak<ConnectDialog>>> = const { RefCell::new(None) };
}

struct State {
    app: AppHandle,
    side: PaneSide,
    rows: Rc<VecModel<ConnRow>>,
    /// What the rows stand for (same order).
    entries: RefCell<Vec<Server>>,
}

impl State {
    fn reload(&self) {
        let entries = servers(&self.app);
        let rows: Vec<ConnRow> = entries
            .iter()
            .map(|s| ConnRow {
                label: s.label.as_str().into(),
                detail: s.target.display().into(),
                kind: i32::from(s.from_config),
            })
            .collect();
        self.rows.set_vec(rows);
        *self.entries.borrow_mut() = entries;
    }

    fn select(&self, d: &ConnectDialog, i: i32) {
        d.set_error(SharedString::new());
        d.set_notice(SharedString::new());
        let saved = usize::try_from(i)
            .ok()
            .and_then(|i| self.entries.borrow().get(i).cloned());
        let Some(s) = saved else {
            d.set_selected(-1);
            return;
        };
        d.set_selected(i);
        d.set_server_text(s.target.host.as_str().into());
        d.set_user_text(s.target.user.clone().unwrap_or_default().as_str().into());
        d.set_port_text(
            s.target
                .port
                .map(|p| p.to_string())
                .unwrap_or_default()
                .as_str()
                .into(),
        );
        d.set_folder_text(
            s.path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
                .as_str()
                .into(),
        );
        d.set_name_text(if s.from_config { "" } else { s.label.as_str() }.into());
        let remembered = self.app.settings.lock().is_ok_and(|st| {
            st.sftp_connections
                .iter()
                .any(|c| c.save_password && !s.from_config && c.label() == s.label)
        });
        d.set_remember_password(remembered && d.get_keyring_problem().is_empty());
    }

    /// The fields as a saved connection, or why they are not one.
    fn from_fields(d: &ConnectDialog) -> Result<SavedConnection, String> {
        let port_text = d.get_port_text();
        let port = match port_text.trim() {
            "" => 0,
            t => t
                .parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or("The port must be a number from 1 to 65535")?,
        };
        let mut server = d.get_server_text().trim().to_owned();
        let (mut user, mut port, mut path) =
            (d.get_user_text().trim().to_owned(), port, String::new());
        // `user@host:port` typed into the server field
        if let Some(t) = Target::parse(&server) {
            if t.user.is_some() || t.port.is_some() {
                server = t.host;
                if let Some(u) = t.user {
                    user = u;
                }
                if let Some(p) = t.port {
                    port = p;
                }
            }
        }
        let folder = d.get_folder_text();
        if !folder.trim().is_empty() {
            path = folder.trim().to_owned();
        }
        let c = SavedConnection {
            name: d.get_name_text().trim().to_owned(),
            host: server,
            user,
            port,
            path,
            identity: String::new(),
            save_password: d.get_remember_password()
                && d.get_keyring_problem().is_empty()
                && !d.get_name_text().trim().is_empty(),
        };
        if c.target().is_none() {
            return Err("Enter the server (host name or address)".into());
        }
        Ok(c)
    }

    fn save(&self, d: &ConnectDialog) -> Option<SavedConnection> {
        let c = match Self::from_fields(d) {
            Ok(c) => c,
            Err(e) => {
                d.set_error(e.into());
                return None;
            }
        };
        if let Ok(mut s) = self.app.settings.lock() {
            let same = |o: &SavedConnection| {
                if c.name.is_empty() {
                    o.name.is_empty() && o.host == c.host && o.user == c.user && o.port == c.port
                } else {
                    o.name == c.name
                }
            };
            match s.sftp_connections.iter_mut().find(|o| same(o)) {
                Some(o) => {
                    // a saved password belongs to user, host and port: drop the old one when
                    // those changed or saving was switched off
                    let old = o.target().map(|t| keyring::Account::of(&t));
                    let new = c.target().map(|t| keyring::Account::of(&t));
                    if let Some(old) =
                        old.filter(|old| !c.save_password || Some(old) != new.as_ref())
                    {
                        keyring::clear(&old);
                    }
                    // keep a key file chosen by editing the settings file
                    let identity = std::mem::take(&mut o.identity);
                    *o = SavedConnection {
                        identity,
                        ..c.clone()
                    };
                }
                None => s.sftp_connections.push(c.clone()),
            }
        }
        persist(&self.app);
        self.reload();
        Some(c)
    }
}

/// Delete the saved password of `target` from the keyring and end a lingering shared ssh
/// connection to it (which would let the next login in without asking).
fn forget_password(target: &Target) {
    keyring::clear(&keyring::Account::of(target));
    let target = target.clone();
    std::thread::spawn(move || {
        turtlegit_core::sftp::close_shared(&target, &crate::panes::session_options());
    });
}

/// Open the dialog (or raise the one that is open); Connect opens a tab in the pane `side`.
pub fn show(app: &AppHandle, side: PaneSide) -> Result<(), slint::PlatformError> {
    if let Some(dlg) = OPEN.with(|o| o.borrow().as_ref().and_then(Weak::upgrade)) {
        return dlg.show();
    }
    let dlg = theme::themed(ConnectDialog::new())?;
    let state = Rc::new(State {
        app: app.clone(),
        side,
        rows: Rc::new(VecModel::default()),
        entries: RefCell::new(Vec::new()),
    });
    state.reload();
    dlg.set_keyring_problem(keyring::availability().err().unwrap_or_default().into());
    dlg.set_rows(ModelRc::from(state.rows.clone()));
    dlg.on_select({
        let (state, weak) = (state.clone(), dlg.as_weak());
        move |i| {
            if let Some(d) = weak.upgrade() {
                state.select(&d, i);
            }
        }
    });
    dlg.on_save_clicked({
        let (state, weak) = (state.clone(), dlg.as_weak());
        move || {
            if let Some(d) = weak.upgrade() {
                state.save(&d);
            }
        }
    });
    dlg.on_forget_clicked({
        let (state, weak) = (state.clone(), dlg.as_weak());
        move || {
            let Some(d) = weak.upgrade() else { return };
            let entries = state.entries.borrow().clone();
            let Some(sel) = usize::try_from(d.get_selected())
                .ok()
                .and_then(|i| entries.get(i))
            else {
                return;
            };
            forget_password(&sel.target);
            d.set_error(SharedString::new());
            d.set_notice(
                "The saved password is deleted from the keyring; the next connect asks for it again."
                    .into(),
            );
        }
    });
    dlg.on_remove_clicked({
        let (state, weak) = (state.clone(), dlg.as_weak());
        move || {
            let Some(d) = weak.upgrade() else { return };
            let entries = state.entries.borrow().clone();
            let Some(sel) = usize::try_from(d.get_selected())
                .ok()
                .and_then(|i| entries.get(i))
            else {
                return;
            };
            if sel.from_config {
                return;
            }
            if let Ok(mut s) = state.app.settings.lock() {
                let label = sel.label.clone();
                for c in s.sftp_connections.iter().filter(|c| c.label() == label) {
                    if let Some(t) = c.target() {
                        forget_password(&t);
                    }
                }
                s.sftp_connections.retain(|c| c.label() != label);
            }
            persist(&state.app);
            state.reload();
            state.select(&d, -1);
        }
    });
    dlg.on_connect_clicked({
        let (state, weak) = (state.clone(), dlg.as_weak());
        move || {
            let Some(d) = weak.upgrade() else { return };
            match State::from_fields(&d) {
                Ok(c) => {
                    // a named connection that was typed here is saved on the way
                    if !c.name.is_empty() {
                        state.save(&d);
                    }
                    if let Some(t) = c.target() {
                        state.app.request_connect(state.side, t, c.start_path());
                    }
                    let _ = d.hide();
                }
                Err(e) => d.set_error(e.into()),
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
    dlg.show()
}
