//! What the feature modules may know about administrator mode.
//!
//! Actions are `Send + Sync` closures and cannot see the panes, so the pane code publishes the
//! administrator session of each pane's *active tab* here (on every change of the shown tab).
//! A file operation asks the hub which session, if any, it has to run through.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use turtlegit_core::actions::PaneSide;
use turtlegit_core::admin::{self, AdminSession};
use turtlegit_core::adminmode::route_transfer;
use turtlegit_core::opsupport::OpKind;

fn idx(side: PaneSide) -> usize {
    match side {
        PaneSide::Left => 0,
        PaneSide::Right => 1,
    }
}

/// An operation that failed for lack of permission and can be repeated through a helper.
#[derive(Debug, Clone)]
pub enum RetryOp {
    Transfer {
        kind: OpKind,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        new_name: Option<std::ffi::OsString>,
        keep_attrs: bool,
    },
    Delete {
        paths: Vec<PathBuf>,
    },
    Mkdir {
        dir: PathBuf,
        text: String,
    },
    NewFile {
        dir: PathBuf,
        text: String,
    },
    Rename {
        path: PathBuf,
        text: String,
    },
}

/// A retry waiting for the pane code: the tab of `side` switches to administrator mode first.
#[derive(Debug, Clone)]
pub struct Retry {
    pub side: PaneSide,
    pub op: RetryOp,
}

#[derive(Clone)]
pub struct AdminHub {
    sessions: Arc<Mutex<[Option<Arc<AdminSession>>; 2]>>,
    retry: Arc<Mutex<Option<Retry>>>,
    available: bool,
}

impl AdminHub {
    pub fn new() -> Self {
        if let Some(why) = admin::unavailable_reason() {
            tracing::info!("administrator mode unavailable: {why}");
        }
        Self {
            sessions: Arc::default(),
            retry: Arc::default(),
            available: admin::unavailable_reason().is_none(),
        }
    }

    /// `pkexec` and the polkit policy are installed (checked once at start).
    pub fn available(&self) -> bool {
        self.available
    }

    /// Published by the pane code for the active tab of `side`.
    pub fn set(&self, side: PaneSide, session: Option<Arc<AdminSession>>) {
        if let Ok(mut s) = self.sessions.lock() {
            s[idx(side)] = session;
        }
    }

    /// The session of the active tab of `side`, if it is an administrator tab.
    pub fn session(&self, side: PaneSide) -> Option<Arc<AdminSession>> {
        self.sessions.lock().ok().and_then(|s| s[idx(side)].clone())
    }

    pub fn is_admin(&self, side: PaneSide) -> bool {
        self.session(side).is_some()
    }

    /// Hand a failed operation to the pane code (see the commands `admin-retry` / `admin-offer`).
    pub fn set_retry(&self, r: Retry) {
        if let Ok(mut slot) = self.retry.lock() {
            *slot = Some(r);
        }
    }

    pub fn take_retry(&self) -> Option<Retry> {
        self.retry.lock().ok().and_then(|mut s| s.take())
    }

    /// The session a copy/move from the pane `from` to the other pane runs through.
    pub fn transfer_session(&self, from: PaneSide) -> Option<Arc<AdminSession>> {
        route_transfer(self.session(from), self.session(from.other()))
    }
}

impl Default for AdminHub {
    fn default() -> Self {
        Self::new()
    }
}
