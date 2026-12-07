//! SFTP tabs, pane side: connecting (a new tab), listing on worker threads, the strip above the
//! table, reconnecting and disconnecting.
//!
//! Same shape as `panes/admin.rs`: a navigation in a remote tab becomes a [`RemoteJob`] whose
//! worker lists through the tab's `ListSource`; the result is applied to the very tab state that
//! asked (found by its id) by [`Ui::poll_remote_jobs`]. A connect job has no tab yet: its result
//! opens one.

use std::sync::mpsc::{channel, Receiver, TryRecvError};

use turtlegit_core::adminmode::ListSource;
use turtlegit_core::fsmodel::{FsEntry, FsError, ListOptions};
use turtlegit_core::sftp::{keyring, Session, SessionOptions, SftpError, Target};

use super::admin::{Hist, NavReq};
use super::*;

pub(super) const LOST_TEXT: &str = "Connection lost - click to reconnect";

pub(super) fn strip_text(target: &Target) -> String {
    format!("SFTP {}  -  click to disconnect", target.display())
}

enum RemoteReq {
    Reload,
    Nav(NavReq),
    /// Start a new ssh session for the tab's server, then show its folder.
    Reconnect,
    /// Open a new tab on `side`.
    Connect(PaneSide),
}

struct RemoteDone {
    session: Option<Arc<Session>>,
    dir: PathBuf,
    listing: Result<Vec<FsEntry>, FsError>,
}

pub(super) struct RemoteJob {
    /// Tab state the result belongs to (0 for a connect job).
    state_id: u64,
    side: PaneSide,
    rx: Receiver<RemoteDone>,
    req: RemoteReq,
    label: String,
}

/// Options for new ssh sessions: the askpass helper (passwords, passphrases and the host-key
/// question reach the user as dialogs) and a private folder for the shared connections.
pub(crate) fn session_options() -> SessionOptions {
    let askpass = crate::features::git_askpass::default_options().askpass;
    let control_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|d| PathBuf::from(d).join("turtlegit-ssh"))
        .or_else(|| {
            // short, private fallback; the socket path must stay under ~100 characters
            let uid = turtlegit_core::fileops::effective_uid();
            Some(PathBuf::from(format!("/tmp/tg-ssh-{uid}")))
        });
    SessionOptions {
        askpass,
        control_dir,
        ..Default::default()
    }
}

impl Ui {
    pub(super) fn is_remote_side(&self, side: PaneSide) -> bool {
        self.inner.borrow().pane(side).state.is_remote()
    }

    /// Administrator and SFTP tabs list on worker threads.
    pub(super) fn is_async_side(&self, side: PaneSide) -> bool {
        self.inner.borrow().pane(side).state.is_async()
    }

    /// Publish the SFTP sessions of the shown tabs to the feature modules.
    pub(super) fn sync_sftp_hub(&self) {
        let i = self.inner.borrow();
        for side in [PaneSide::Left, PaneSide::Right] {
            let s = i.pane(side).state.source.remote().cloned();
            self.app.sftp.set(side, s);
        }
    }

    pub(super) fn remote_banner(&self, side: PaneSide) -> Option<(String, i32)> {
        let i = self.inner.borrow();
        let st = &i.pane(side).state;
        let s = st.source.remote()?;
        Some(if st.source.is_ended() {
            (LOST_TEXT.to_owned(), 5)
        } else {
            (strip_text(&s.target), 4)
        })
    }

    fn spawn_remote_job(
        &self,
        state_id: u64,
        side: PaneSide,
        req: RemoteReq,
        label: String,
        work: impl FnOnce() -> RemoteDone + Send + 'static,
    ) {
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("sftp-job".into())
            .spawn(move || {
                // a send error means the job was cancelled: a new session is dropped (closed)
                let _ = tx.send(work());
            });
        if let Err(e) = spawned {
            self.status(format!("Cannot start the SFTP job: {e}"));
            return;
        }
        {
            let mut jobs = self.remote_jobs.borrow_mut();
            if state_id != 0 {
                jobs.retain(|j| j.state_id != state_id); // the newest request wins
            }
            jobs.push(RemoteJob {
                state_id,
                side,
                rx,
                req,
                label,
            });
        }
        self.push_infos();
    }

    /// Open a new tab on the server `target` (at `path`, else the home folder).
    pub(super) fn connect_remote(&self, side: PaneSide, target: Target, path: Option<PathBuf>) {
        let label = target.display();
        let opts = self.inner.borrow().pane(side).state.options;
        self.status(format!("Connecting to {label}...  (Esc to cancel)"));
        let remember = self.remembers_password(&target);
        self.spawn_remote_job(0, side, RemoteReq::Connect(side), label, move || {
            connect_work(&target, path, &opts, remember)
        });
    }

    /// The saved connection for `target` asks to keep its password in the keyring.
    fn remembers_password(&self, target: &Target) -> bool {
        let Ok(s) = self.app.settings.lock() else {
            return false;
        };
        s.sftp_connections.iter().any(|c| {
            c.save_password
                && c.target().is_some_and(|t| {
                    t.host == target.host && t.user == target.user && t.port == target.port
                })
        })
    }

    /// Navigation of a remote tab.
    pub(super) fn remote_navigate(
        &self,
        side: PaneSide,
        target: &Path,
        cursor_on: Option<&str>,
        hist: Hist,
    ) -> bool {
        let (id, source, opts) = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            (st.id, st.source.clone(), st.options)
        };
        if source.is_ended() {
            self.status(LOST_TEXT);
            return false;
        }
        let dir = target.to_path_buf();
        let req = RemoteReq::Nav(NavReq {
            target: dir.clone(),
            cursor_on: cursor_on.map(str::to_owned),
            hist,
            file_fallback: false,
        });
        self.spawn_remote_job(id, side, req, String::new(), move || RemoteDone {
            session: None,
            listing: source.list(&dir, &opts),
            dir,
        });
        true
    }

    /// Re-read the folder of a remote tab. `user`: asked by the user (a lost connection is
    /// renewed); otherwise a lost connection is left alone.
    pub(super) fn remote_reload(&self, side: PaneSide, user: bool) {
        let (id, source, opts, dir) = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            (st.id, st.source.clone(), st.options, st.dir.clone())
        };
        if source.is_ended() {
            if user {
                self.reconnect_remote(side);
            }
            return;
        }
        self.spawn_remote_job(id, side, RemoteReq::Reload, String::new(), move || {
            RemoteDone {
                session: None,
                listing: source.list(&dir, &opts),
                dir,
            }
        });
    }

    /// Start a new ssh session for the tab's server (after the connection was lost).
    pub(super) fn reconnect_remote(&self, side: PaneSide) {
        let (id, target, opts, dir) = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            let Some(s) = st.source.remote() else { return };
            (st.id, s.target.clone(), st.options, st.dir.clone())
        };
        let label = target.display();
        self.status(format!("Reconnecting to {label}...  (Esc to cancel)"));
        let remember = self.remembers_password(&target);
        self.spawn_remote_job(id, side, RemoteReq::Reconnect, label, move || {
            connect_work(&target, Some(dir), &opts, remember)
        });
    }

    /// Esc: forget the running remote jobs of the tab of `side`.
    pub(super) fn cancel_remote_jobs(&self, side: PaneSide) -> bool {
        let id = self.inner.borrow().pane(side).state.id;
        let had = {
            let mut jobs = self.remote_jobs.borrow_mut();
            let before = jobs.len();
            jobs.retain(|j| !(j.state_id == id || (j.state_id == 0 && j.side == side)));
            jobs.len() != before
        };
        if had {
            self.status("Cancelled");
            self.push_infos();
        }
        had
    }

    /// Click on the strip of a connected tab: the tab is closed and the pane shows the tab it
    /// was opened from (the one on its left). A server tab that is the only tab of its pane
    /// becomes a normal tab in the home folder instead.
    pub(super) fn disconnect_remote(&self, side: PaneSide) {
        let id = self.inner.borrow().pane(side).state.id;
        self.remote_jobs.borrow_mut().retain(|j| j.state_id != id);
        let closed = {
            let mut i = self.inner.borrow_mut();
            let cur = i.tabs(side).active_index();
            let want = if cur > 0 { cur - 1 } else { 1 };
            let back = if i.tabs(side).len() > 1 {
                i.tabs_mut(side).get_mut(want).and_then(Option::take)
            } else {
                None
            };
            match back {
                Some(prev) => {
                    // dropping the old state ends the ssh session
                    i.pane_mut(side).state = prev;
                    let tabs = i.tabs_mut(side);
                    tabs.close(cur);
                    tabs.activate(if want < cur { want } else { want - 1 });
                    true
                }
                None => false,
            }
        };
        if closed {
            self.sync_hub();
            self.refresh_side(side, false);
            self.tab_shown(side);
            self.status("Disconnected");
            self.focus_table(side);
            return;
        }
        {
            let mut i = self.inner.borrow_mut();
            i.pane_mut(side).state.source = ListSource::Local;
        }
        let home = home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let r = self
            .inner
            .borrow_mut()
            .pane_mut(side)
            .state
            .navigate(&home, None, true);
        match r {
            Ok(()) => self.status("Disconnected"),
            Err(e) => self.status(format!("Disconnected. {}", describe_error(&e))),
        }
        self.resync(side, true);
        self.sync_hub();
        self.push_infos();
    }

    /// Timer: apply finished jobs.
    pub(super) fn poll_remote_jobs(self: &Rc<Self>) {
        let mut finished = Vec::new();
        {
            let mut jobs = self.remote_jobs.borrow_mut();
            let mut keep = Vec::new();
            for j in jobs.drain(..) {
                match j.rx.try_recv() {
                    Ok(done) => finished.push((j, done)),
                    Err(TryRecvError::Empty) => keep.push(j),
                    Err(TryRecvError::Disconnected) => {}
                }
            }
            *jobs = keep;
        }
        for (job, done) in finished {
            self.remote_job_done(job, done);
        }
    }

    fn remote_job_done(self: &Rc<Self>, job: RemoteJob, done: RemoteDone) {
        let RemoteDone {
            session,
            dir,
            listing,
        } = done;
        match job.req {
            RemoteReq::Connect(side) => match (session, listing) {
                (Some(session), Ok(entries)) => {
                    let options = self.inner.borrow().pane(side).state.options;
                    let new = PaneState::open_remote(session, &dir, entries, options);
                    self.insert_tab(side, new);
                    self.status(format!("Connected to {}", job.label));
                    self.focus_table(side);
                }
                (_, Err(e)) => self.status(format!("{}: {}", job.label, describe_error(&e))),
                (None, Ok(_)) => {}
            },
            RemoteReq::Reconnect => {
                let applied = self.with_state_by_id(job.state_id, |st| match (session, listing) {
                    (Some(s), Ok(entries)) => {
                        st.source = ListSource::Remote(s);
                        st.apply_reload(entries);
                        None
                    }
                    (_, Err(e)) => Some(describe_error(&e)),
                    (None, Ok(_)) => None,
                });
                match applied {
                    Some((side, _, None)) => {
                        self.resync(side, false);
                        self.status(format!("Reconnected to {}", job.label));
                    }
                    Some((_, _, Some(e))) => self.status(format!("{}: {e}", job.label)),
                    None => {} // the tab was closed meanwhile: the new session is dropped
                }
            }
            RemoteReq::Reload | RemoteReq::Nav(_) => {
                let mut error = None;
                let req = job.req;
                let applied = self.with_state_by_id(job.state_id, |st| match listing {
                    Ok(entries) => match &req {
                        RemoteReq::Nav(n) => {
                            st.apply_listing(
                                &n.target,
                                entries,
                                n.cursor_on.as_deref(),
                                n.hist == Hist::Record,
                            );
                            match n.hist {
                                Hist::Back => st.history.go_back(),
                                Hist::Forward => st.history.go_forward(),
                                _ => {}
                            }
                        }
                        _ => st.apply_reload(entries),
                    },
                    Err(e) => error = Some(describe_error(&e)),
                });
                let Some((side, _, ())) = applied else { return };
                let _ = dir;
                self.resync(side, matches!(req, RemoteReq::Nav(_)));
                match error {
                    Some(e) => self.status(e),
                    None if matches!(req, RemoteReq::Nav(_)) => self.status(""),
                    None => {}
                }
                self.keep_pending_reveal(side);
            }
        }
        self.sync_hub();
        self.push_infos();
    }
}

/// Worker: log in, find the start folder and list it.
fn connect_work(
    target: &Target,
    path: Option<PathBuf>,
    opts: &ListOptions,
    remember: bool,
) -> RemoteDone {
    let fail = |dir: PathBuf, msg: String| RemoteDone {
        session: None,
        dir: dir.clone(),
        listing: Err(FsError::Io {
            path: dir,
            source: std::io::Error::other(msg),
        }),
    };
    let session = match open_with_keyring(target, remember) {
        Ok(s) => Arc::new(s),
        Err(e) => return fail(PathBuf::from("/"), e.to_string()),
    };
    let start = path.unwrap_or_else(|| PathBuf::from("."));
    let dir = match session.client.realpath(&start) {
        Ok(p) => p,
        Err(e) => return fail(start, e.to_string()),
    };
    let listing = ListSource::Remote(Arc::clone(&session)).list(&dir, opts);
    RemoteDone {
        session: Some(session),
        dir,
        listing,
    }
}

/// Log in, answering the password prompt from the system keyring when the connection asks for
/// that: a saved password is tried once; if the server rejects it the entry is dropped and the
/// password dialog is shown (once), and what is typed there is saved. No retry loop.
fn open_with_keyring(target: &Target, remember: bool) -> Result<Session, SftpError> {
    let mut opts = session_options();
    if !remember {
        // nothing is saved: ending the last tab of the server ends the connection as well
        opts.close_shared_when_last = true;
        return Session::open(target, &opts);
    }
    let account = keyring::Account::of(target);
    let rejected = |e: &SftpError| e.to_string().contains("Permission denied");
    if keyring::lookup(&account).is_some() {
        opts.keyring = Some((account.clone(), "use"));
        match Session::open(target, &opts) {
            Err(e) if rejected(&e) => keyring::clear(&account),
            other => return other,
        }
    }
    opts.keyring = Some((account.clone(), "store"));
    let r = Session::open(target, &opts);
    if r.as_ref().is_err_and(rejected) {
        // the typed password was wrong: do not keep it
        keyring::clear(&account);
    }
    r
}
