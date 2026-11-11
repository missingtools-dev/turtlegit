//! Shared application handle given to every feature module.
//!
//! Actions are `Send + Sync` closures (see `turtlegit_core::actions`), so they
//! cannot capture UI-thread-only state such as `Rc` or the panes themselves.
//! Features capture a clone of [`AppHandle`] instead and talk to the UI through
//! it: everything here is safe to call from any thread; UI changes are posted
//! to the Slint event loop.
//!
//! Action handlers are invoked on the UI thread, so a handler may create and show
//! a Slint dialog window directly (`MyDialog::new()?.show()`); long work must go
//! to `runner` and report back with `AppHandle::set_status` / `refresh_panes`.

#![allow(dead_code)] // API surface for feature modules; used as they land

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Weak};
use turtlegit_core::actions::PaneSide;
use turtlegit_core::git::pane_view::Coalescer;
use turtlegit_core::git::status_service::GitStatusService;
use turtlegit_core::settings::Settings;
use turtlegit_core::tasks::TaskRunner;

use crate::adminhub::AdminHub;
use crate::MainWindow;

#[derive(Clone)]
pub struct AppHandle {
    pub window: Weak<MainWindow>,
    /// Background worker pool for anything slow.
    pub runner: Arc<TaskRunner>,
    pub settings: Arc<Mutex<Settings>>,
    pending_reveal: Arc<Mutex<Option<(PaneSide, PathBuf)>>>,
    git_status: GitStatusService,
    git_refreshed: Arc<Coalescer>,
    /// Administrator sessions of the panes' active tabs (see `adminhub.rs`).
    pub admin: AdminHub,
}

impl AppHandle {
    pub fn new(
        window: Weak<MainWindow>,
        runner: Arc<TaskRunner>,
        settings: Arc<Mutex<Settings>>,
    ) -> Self {
        let git = GitStatusService::new(Arc::clone(&runner));
        Self::with_git_status(window, runner, settings, git)
    }

    /// Like [`AppHandle::new`] with the app-wide git status service (created in `main`).
    /// Registers the service's refresh callback: finished background refreshes are
    /// coalesced and posted to the UI thread (`MainWindow::git-refreshed`).
    pub fn with_git_status(
        window: Weak<MainWindow>,
        runner: Arc<TaskRunner>,
        settings: Arc<Mutex<Settings>>,
        git_status: GitStatusService,
    ) -> Self {
        let git_refreshed = Arc::new(Coalescer::default());
        {
            let (window, coalescer) = (window.clone(), Arc::clone(&git_refreshed));
            git_status.on_refreshed(move |root| {
                if coalescer.push(root) {
                    let _ = window.upgrade_in_event_loop(|w| w.invoke_git_refreshed());
                }
            });
        }
        Self {
            window,
            runner,
            settings,
            pending_reveal: Arc::default(),
            git_status,
            git_refreshed,
            admin: AdminHub::new(),
        }
    }

    /// The shared, cached git status of all repositories (cheap to clone, never blocks).
    pub fn git_status(&self) -> &GitStatusService {
        &self.git_status
    }

    /// For the pane controller: repositories refreshed since the last call.
    pub fn take_git_refreshed(&self) -> Vec<PathBuf> {
        self.git_refreshed.take()
    }

    /// Toggle the git overlays of the panes (action `git.overlays`).
    pub fn toggle_git_overlays(&self) {
        self.pane_command("git-overlays");
    }

    /// Show a message in the status bar.
    pub fn set_status(&self, message: impl Into<String>) {
        let message = message.into();
        let _ = self
            .window
            .upgrade_in_event_loop(move |w| w.set_status(message.into()));
    }

    /// Ask both panes to re-read their directories (after files changed).
    pub fn refresh_panes(&self) {
        let _ = self
            .window
            .upgrade_in_event_loop(|w| w.invoke_refresh_panes());
    }

    /// Run a pane-level command (`refresh`, `toggle-hidden`, `edit-path`, `back`,
    /// `forward`, `parent`, `swap`, `mirror`, `rename`, `unmark`) on the active pane; see `panes.rs`.
    pub fn pane_command(&self, name: &'static str) {
        let _ = self
            .window
            .upgrade_in_event_loop(move |w| w.invoke_pane_command(name.into()));
    }

    /// Close the main window (settings are saved by the close handler).
    pub fn quit(&self) {
        let _ = self.window.upgrade_in_event_loop(|w| {
            w.window()
                .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        });
    }

    /// After the next refresh, put the cursor on `path` in `side` (e.g. a new folder).
    pub fn reveal_after_refresh(&self, side: PaneSide, path: &Path) {
        if let Ok(mut p) = self.pending_reveal.lock() {
            *p = Some((side, path.to_path_buf()));
        }
    }

    /// The pending reveal request without taking it.
    pub fn peek_pending_reveal(&self) -> Option<(PaneSide, PathBuf)> {
        self.pending_reveal.lock().ok().and_then(|p| p.clone())
    }

    /// For the pane controller: take the pending reveal request, if any.
    pub fn take_pending_reveal(&self) -> Option<(PaneSide, PathBuf)> {
        self.pending_reveal.lock().ok().and_then(|mut p| p.take())
    }
}
