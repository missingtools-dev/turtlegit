//! What the feature modules may know about SFTP tabs: the connection of each pane's active tab.
//!
//! Like [`crate::adminhub`]: actions are `Send + Sync` closures that cannot see the panes, so the
//! pane code publishes the session of each pane's active tab here on every change.

use std::sync::{Arc, Mutex};

use turtlegit_core::actions::PaneSide;
use turtlegit_core::sftp::ops::Ep;
use turtlegit_core::sftp::Session;

fn idx(side: PaneSide) -> usize {
    match side {
        PaneSide::Left => 0,
        PaneSide::Right => 1,
    }
}

#[derive(Clone, Default)]
pub struct SftpHub {
    sessions: Arc<Mutex<[Option<Arc<Session>>; 2]>>,
}

impl SftpHub {
    pub fn set(&self, side: PaneSide, session: Option<Arc<Session>>) {
        if let Ok(mut s) = self.sessions.lock() {
            s[idx(side)] = session;
        }
    }

    pub fn session(&self, side: PaneSide) -> Option<Arc<Session>> {
        self.sessions.lock().ok().and_then(|s| s[idx(side)].clone())
    }

    pub fn is_remote(&self, side: PaneSide) -> bool {
        self.session(side).is_some()
    }

    /// The end of a transfer the pane `side` shows: its server, or the local disk.
    pub fn ep(&self, side: PaneSide) -> Ep {
        match self.session(side) {
            Some(s) => Ep::Remote(Arc::new(s.client.clone())),
            None => Ep::Local,
        }
    }

    /// True when a copy or move between the two panes involves a server.
    pub fn involves_remote(&self, from: PaneSide) -> bool {
        self.is_remote(from) || self.is_remote(from.other())
    }
}
