//! Administrator mode of a tab, pane side: entering and leaving, the background jobs that talk to
//! the helper (a session start blocks while the polkit password dialog is open, so nothing here
//! runs on the UI thread), the strip above the table and the pane commands.
//!
//! One listing path: a navigation in an administrator tab becomes an [`AdminJob`] whose worker
//! lists through the tab's `ListSource`; the result is applied to the very tab state that asked
//! (found by its id, the tab may have been moved or closed meanwhile) by [`Ui::poll_admin_jobs`].

use std::sync::mpsc::{channel, Receiver, TryRecvError};

use turtlegit_core::admin::{AdminError, AdminSession, ErrorCode};
use turtlegit_core::adminmode::ListSource;
use turtlegit_core::adminmode::{
    banner_state, describe_admin_error, facts_of_entry, fs_error_from_admin, is_unavailable_error,
    session_options, suggest_free_name, ENDED_TEXT, MARKER_TEXT, UNAVAILABLE_HINT, WAITING_TEXT,
};
use turtlegit_core::fsmodel::{FsEntry, ListOptions};
use turtlegit_core::opsupport::{ConflictInfo, FileFacts};

use super::*;

/// How a finished navigation is recorded in the tab's history.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Hist {
    Record,
    Keep,
    Back,
    Forward,
}

#[derive(Clone, Debug)]
pub(super) struct NavReq {
    pub target: PathBuf,
    pub cursor_on: Option<String>,
    pub hist: Hist,
    /// A typed path that turns out to be a file shows its folder with the cursor on it.
    pub file_fallback: bool,
}

/// What a job lists and why.
#[derive(Clone, Debug)]
pub(super) enum ListReq {
    /// Re-read the shown folder (cursor and marks kept).
    Reload,
    Nav(NavReq),
}

/// The card "Open this tab as administrator?" / "Retry as administrator?" that is showing.
pub(super) struct Offer {
    side: PaneSide,
    what: OfferWhat,
}

enum OfferWhat {
    /// Entering `PathBuf` was denied: open the tab as administrator and go there.
    OpenTab(PathBuf),
    /// An operation was denied: switch to administrator mode and repeat it.
    Retry(RetryOp),
}

struct JobDone {
    session: Result<Arc<AdminSession>, AdminError>,
    listing: Option<Result<Vec<FsEntry>, AdminError>>,
}

pub(super) struct AdminJob {
    state_id: u64,
    rx: Receiver<JobDone>,
    /// A session is being started (the password dialog may be open).
    starting: bool,
    req: ListReq,
    dir: PathBuf,
    /// Run this operation through the new session as soon as it exists.
    then: Option<RetryOp>,
}

/// The worker: make sure there is a living session (start, or restart a dead one), then list.
fn run_job(existing: Option<Arc<AdminSession>>, dir: PathBuf, opts: ListOptions) -> JobDone {
    let mut fresh = false;
    let session = match existing {
        Some(s) if s.is_alive() => Ok(s),
        Some(s) => {
            fresh = true;
            s.restart().map(Arc::new)
        }
        None => {
            fresh = true;
            AdminSession::start(&session_options()).map(Arc::new)
        }
    };
    let session = match session {
        Ok(s) => s,
        Err(e) => {
            return JobDone {
                session: Err(e),
                listing: None,
            }
        }
    };
    let list = |s: &Arc<AdminSession>| {
        s.list_fs_entries(&dir)
            .map(|e| turtlegit_core::adminmode::prepare_entries(e, &opts))
    };
    let mut listing = list(&session);
    let mut session = session;
    if !fresh && matches!(&listing, Err(e) if e.needs_restart()) {
        // the helper went away since the last check: one new session, one retry
        match session.restart() {
            Ok(s) => {
                session = Arc::new(s);
                listing = list(&session);
            }
            Err(e) => {
                return JobDone {
                    session: Err(e),
                    listing: None,
                }
            }
        }
    }
    JobDone {
        session: Ok(session),
        listing: Some(listing),
    }
}

impl Ui {
    // ---- queries -----------------------------------------------------------

    pub(super) fn is_admin_side(&self, side: PaneSide) -> bool {
        self.inner.borrow().pane(side).state.is_admin()
    }

    /// Text and kind of the strip above the table of `side` (kind 0 = no strip).
    pub(super) fn banner_for(&self, side: PaneSide) -> (String, i32) {
        let i = self.inner.borrow();
        let st = &i.pane(side).state;
        if self
            .admin_jobs
            .borrow()
            .iter()
            .any(|j| j.state_id == st.id && j.starting)
        {
            return (format!("{WAITING_TEXT}  (click or Esc to cancel)"), 3);
        }
        if st.source.is_remote() {
            drop(i);
            return self.remote_banner(side).unwrap_or_default();
        }
        if st.source.is_archive() {
            drop(i);
            return self.archive_banner(side).unwrap_or_default();
        }
        match banner_state(&st.source) {
            1 => (MARKER_TEXT.to_owned(), 1),
            2 => (ENDED_TEXT.to_owned(), 2),
            _ => (String::new(), 0),
        }
    }

    /// Publish the sessions of the shown tabs to the feature modules.
    pub(super) fn sync_hub(&self) {
        let i = self.inner.borrow();
        for side in [PaneSide::Left, PaneSide::Right] {
            let s = i.pane(side).state.source.session().cloned();
            self.app.admin.set(side, s);
        }
        drop(i);
        self.sync_sftp_hub();
    }

    /// Show the hint about the missing polkit/pkexec once per run.
    pub(super) fn admin_unavailable_hint(&self) {
        if !self.admin_hint_shown.replace(true) {
            self.status(unavailable_text());
        }
    }

    // ---- jobs --------------------------------------------------------------

    fn spawn_admin_job(
        &self,
        state_id: u64,
        existing: Option<Arc<AdminSession>>,
        dir: PathBuf,
        opts: ListOptions,
        req: ListReq,
        then: Option<RetryOp>,
    ) {
        let starting = existing.as_ref().is_none_or(|s| !s.is_alive());
        let (tx, rx) = channel();
        {
            let dir = dir.clone();
            let spawned = std::thread::Builder::new()
                .name("admin-list".into())
                .spawn(move || {
                    // a send error means the job was cancelled: the session is dropped (closed)
                    let _ = tx.send(run_job(existing, dir, opts));
                });
            if let Err(e) = spawned {
                self.status(format!("Cannot start the administrator job: {e}"));
                return;
            }
        }
        {
            let mut jobs = self.admin_jobs.borrow_mut();
            jobs.retain(|j| j.state_id != state_id); // the newest request wins
            jobs.push(AdminJob {
                state_id,
                rx,
                starting,
                req,
                dir,
                then,
            });
        }
        if starting {
            self.status(WAITING_TEXT);
        }
        self.push_infos();
    }

    /// Navigation of an administrator tab: list through the helper on a worker thread.
    pub(super) fn admin_navigate(
        &self,
        side: PaneSide,
        target: &Path,
        cursor_on: Option<&str>,
        hist: Hist,
        file_fallback: bool,
    ) -> bool {
        let (id, session, opts) = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            (st.id, st.source.session().cloned(), st.options)
        };
        self.spawn_admin_job(
            id,
            session,
            target.to_path_buf(),
            opts,
            ListReq::Nav(NavReq {
                target: target.to_path_buf(),
                cursor_on: cursor_on.map(str::to_owned),
                hist,
                file_fallback,
            }),
            None,
        );
        true
    }

    /// Re-read the folder of an administrator tab. `user`: asked by the user (a dead session is
    /// renewed, which may show the password dialog); otherwise a dead session is left alone.
    pub(super) fn admin_reload(&self, side: PaneSide, user: bool) {
        let (id, session, opts, dir) = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            (
                st.id,
                st.source.session().cloned(),
                st.options,
                st.dir.clone(),
            )
        };
        if !user && session.as_ref().is_none_or(|s| !s.is_alive()) {
            return;
        }
        self.spawn_admin_job(id, session, dir, opts, ListReq::Reload, None);
    }

    /// Esc (or a click on the waiting strip): forget the running jobs of the tab of `side`.
    pub(super) fn cancel_admin_jobs(&self, side: PaneSide) -> bool {
        let id = self.inner.borrow().pane(side).state.id;
        let had = {
            let mut jobs = self.admin_jobs.borrow_mut();
            let before = jobs.len();
            jobs.retain(|j| j.state_id != id);
            jobs.len() != before
        };
        if had {
            self.status("Cancelled");
            self.push_infos();
        }
        had
    }

    /// Find the tab state with `id` in either pane (active slot or background tab).
    pub(super) fn with_state_by_id<R>(
        &self,
        id: u64,
        f: impl FnOnce(&mut PaneState) -> R,
    ) -> Option<(PaneSide, bool, R)> {
        let mut i = self.inner.borrow_mut();
        for side in [PaneSide::Left, PaneSide::Right] {
            if i.pane(side).state.id == id {
                let r = f(&mut i.pane_mut(side).state);
                return Some((side, true, r));
            }
            let n = i.tabs(side).len();
            for k in 0..n {
                let hit = i
                    .tabs(side)
                    .get(k)
                    .and_then(|s| s.as_ref())
                    .is_some_and(|s| s.id == id);
                if hit {
                    let st = i.tabs_mut(side).get_mut(k).and_then(|s| s.as_mut())?;
                    return Some((side, false, f(st)));
                }
            }
        }
        None
    }

    /// Timer: apply finished jobs.
    pub(super) fn poll_admin_jobs(self: &Rc<Self>) {
        let mut finished: Vec<(AdminJob, JobDone)> = Vec::new();
        {
            let mut jobs = self.admin_jobs.borrow_mut();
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
            self.admin_job_done(job, done);
        }
    }

    fn admin_job_done(self: &Rc<Self>, job: AdminJob, done: JobDone) {
        let session = match done.session {
            Ok(s) => s,
            Err(e) => {
                self.report_admin_error(&e);
                self.push_infos();
                return;
            }
        };
        let JobDone { listing, .. } = done;
        let req = job.req.clone();
        let dir = job.dir.clone();
        let mut fallback: Option<(PaneSide, PathBuf, String)> = None;
        let mut error: Option<String> = None;
        let applied = self.with_state_by_id(job.state_id, |st| {
            st.source = ListSource::Admin(session);
            match listing {
                Some(Ok(entries)) => match &req {
                    ListReq::Reload => st.apply_reload(entries),
                    ListReq::Nav(n) => {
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
                },
                Some(Err(e)) => {
                    let fe = fs_error_from_admin(&dir, &e);
                    if let (ListReq::Nav(n), FsError::NotADirectory(_)) = (&req, &fe) {
                        if n.file_fallback {
                            if let (Some(p), Some(name)) = (n.target.parent(), n.target.file_name())
                            {
                                fallback = Some((
                                    PaneSide::Left,
                                    p.to_path_buf(),
                                    name.to_string_lossy().into_owned(),
                                ));
                            }
                        }
                    }
                    error = Some(describe_error(&fe));
                }
                None => {}
            }
        });
        let Some((side, _active, ())) = applied else {
            return; // the tab was closed meanwhile: dropping the session closes it
        };
        if let Some((_, parent, name)) = fallback {
            error = None;
            self.admin_navigate(side, &parent, Some(&name), Hist::Record, false);
        }
        self.resync(side, matches!(req, ListReq::Nav(_)));
        self.sync_hub();
        match error {
            Some(e) => self.status(e),
            None if job.starting => {
                self.status("Administrator mode: actions in this tab run as root");
            }
            None => {
                if matches!(req, ListReq::Nav(_)) {
                    self.status("");
                }
            }
        }
        self.keep_pending_reveal(side);
        self.push_infos();
        if let Some(op) = job.then {
            self.run_retry(side, op);
        }
    }

    /// A reveal requested for a pane is applied once the reload that follows the operation arrived.
    pub(super) fn keep_pending_reveal(&self, side: PaneSide) {
        if let Some((s, path)) = self.app.take_pending_reveal() {
            let found = {
                let mut i = self.inner.borrow_mut();
                let st = &mut i.pane_mut(side).state;
                s == side
                    && match (path.parent(), path.file_name()) {
                        (Some(p), Some(n)) if p == st.dir => {
                            st.cursor_to_name(&n.to_string_lossy())
                        }
                        _ => false,
                    }
            };
            if found {
                self.flush(side, true);
            } else if s != side {
                self.app.reveal_after_refresh(s, &path);
            }
        }
    }

    fn report_admin_error(&self, e: &AdminError) {
        let mut text = describe_admin_error(e);
        if is_unavailable_error(e) {
            text = format!("{text} ({UNAVAILABLE_HINT})");
        }
        self.status(text);
    }

    // ---- entering and leaving ---------------------------------------------

    /// The `tab.admin` action: switch the active tab of the active pane.
    pub(super) fn toggle_admin(&self, side: PaneSide) {
        if self.is_admin_side(side) {
            self.leave_admin(side);
        } else {
            self.enter_admin(side);
        }
        self.focus_table(side);
    }

    pub(super) fn enter_admin(&self, side: PaneSide) {
        if !self.app.admin.available() {
            self.admin_unavailable_hint();
            return;
        }
        let (id, dir, opts) = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            (st.id, st.dir.clone(), st.options)
        };
        self.spawn_admin_job(id, None, dir, opts, ListReq::Reload, None);
    }

    /// Back to a normal tab: the session closes, the folder is listed as the user.
    pub(super) fn leave_admin(&self, side: PaneSide) {
        let id = {
            let mut i = self.inner.borrow_mut();
            let st = &mut i.pane_mut(side).state;
            st.source = ListSource::Local;
            st.id
        };
        self.admin_jobs.borrow_mut().retain(|j| j.state_id != id);
        let r = self.inner.borrow_mut().pane_mut(side).state.reload();
        match r {
            Ok(_) => self.status("Left administrator mode"),
            Err(e) => {
                // do not keep showing what only root could read
                let mut i = self.inner.borrow_mut();
                let st = &mut i.pane_mut(side).state;
                st.entries.clear();
                st.sync_selection();
                drop(i);
                self.status(format!("Left administrator mode. {}", describe_error(&e)));
            }
        }
        self.resync(side, true);
        self.sync_hub();
        self.push_infos();
    }

    /// Click on the strip: leave (admin), renew (ended), cancel (waiting).
    pub(super) fn banner_clicked(&self, side: PaneSide) {
        self.set_active(side);
        let (_, kind) = self.banner_for(side);
        match kind {
            1 => self.leave_admin(side),
            2 => self.admin_reload(side, true),
            4 => self.disconnect_remote(side),
            5 => self.reconnect_remote(side),
            6 => self.leave_archive(side),
            3 => {
                self.cancel_admin_jobs(side);
            }
            _ => {}
        }
        self.focus_table(side);
    }

    /// Timer: redraw the strips when a helper went away (idle timeout, crash).
    pub(super) fn poll_admin_state(&self) {
        let now = [
            banner_state(&self.inner.borrow().left.state.source),
            banner_state(&self.inner.borrow().right.state.source),
        ];
        if now != self.last_banner.replace(now) {
            self.push_infos();
        }
    }

    // ---- rename ------------------------------------------------------------

    /// Inline rename in an administrator tab. A name that exists opens the same Rename /
    /// Overwrite / Cancel window, filled with the facts the helper reports.
    pub(super) fn rename_to_admin(
        self: &Rc<Self>,
        side: PaneSide,
        path: PathBuf,
        text: &str,
        session: Arc<AdminSession>,
    ) {
        match session.rename(&path, text, false) {
            Ok(new) => self.rename_done(side, &path, new),
            Err(AdminError::Remote(r)) if r.code == ErrorCode::Exists => {
                let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
                let facts = |p: &Path| {
                    session
                        .stat(p)
                        .map(|e| facts_of_entry(p.parent().unwrap_or(Path::new("/")), &e))
                        .unwrap_or_else(|_| FileFacts::of(p))
                };
                let info = ConflictInfo {
                    source: facts(&path),
                    target: facts(&dir.join(text)),
                };
                let suggested = {
                    let i = self.inner.borrow();
                    let taken = |n: &str| i.pane(side).state.entries.iter().any(|e| e.name == n);
                    suggest_free_name(text, &taken)
                };
                let (weak, from, name) = (Rc::downgrade(self), path.clone(), text.to_owned());
                crate::features::fileops::rename_conflict_with(info, text, &suggested, move |c| {
                    let Some(ui) = weak.upgrade() else { return };
                    use crate::features::fileops::RenameChoice as C;
                    match c {
                        C::Rename(n) => ui.rename_to(side, from.clone(), &n),
                        C::Overwrite => match session.rename(&from, &name, true) {
                            Ok(new) => ui.rename_done(side, &from, new),
                            Err(e) => {
                                ui.status(format!("Cannot rename: {}", describe_admin_error(&e)));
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
                self.status(format!("Cannot rename: {}", describe_admin_error(&e)));
                self.begin_rename(side, Some(text));
            }
        }
    }

    // ---- offers and retries ------------------------------------------------

    /// A read of a folder failed in a normal tab: when it was a permission problem, offer to
    /// open the tab as administrator (or hint once that polkit is missing).
    pub(super) fn maybe_offer_admin(&self, side: PaneSide, e: &FsError) {
        let Some(dir) = turtlegit_core::adminmode::denied_path(e) else {
            return;
        };
        if self.is_admin_side(side) {
            return;
        }
        if !self.app.admin.available() {
            if !self.admin_hint_shown.replace(true) {
                self.status(format!("{}  ({})", describe_error(e), unavailable_text()));
            }
            return;
        }
        self.show_offer(
            Offer {
                side,
                what: OfferWhat::OpenTab(dir.to_path_buf()),
            },
            turtlegit_core::adminmode::open_as_admin_question(dir),
            "Open as administrator",
        );
    }

    /// An operation failed for lack of permission: offer to repeat it as administrator. True when
    /// the card is showing (the caller then does not reopen its own editor).
    pub(super) fn offer_retry_admin(&self, side: PaneSide, op: RetryOp, reason: &str) -> bool {
        if self.is_admin_side(side)
            || !self.app.admin.available()
            || !turtlegit_core::adminmode::is_denied_message(reason)
        {
            return false;
        }
        let text = format!(
            "{}\nRetry as administrator?",
            turtlegit_core::adminmode::retry_question(&retry_label(&op))
        );
        self.show_offer(
            Offer {
                side,
                what: OfferWhat::Retry(op),
            },
            text,
            "Retry as administrator",
        );
        true
    }

    fn show_offer(&self, offer: Offer, text: String, ok_label: &str) {
        *self.admin_offer.borrow_mut() = Some(offer);
        let ok = ok_label.to_owned();
        self.with_window(|w| {
            w.set_offer_text(text.into());
            w.set_offer_ok_label(ok.into());
            w.set_offer_visible(true);
        });
    }

    /// Command `admin-offer`: a feature module left a failed operation in the hub.
    pub(super) fn offer_from_hub(&self) {
        if let Some(r) = self.app.admin.take_retry() {
            self.offer_retry_admin(r.side, r.op, "permission denied");
        }
    }

    /// Command `admin-retry` (button of the result window): no question, go.
    pub(super) fn retry_from_hub(self: &Rc<Self>) {
        if let Some(r) = self.app.admin.take_retry() {
            self.begin_retry(r.side, r.op);
        }
    }

    pub(super) fn offer_accepted(self: &Rc<Self>) {
        let offer = self.admin_offer.borrow_mut().take();
        let Some(Offer { side, what }) = offer else {
            return;
        };
        match what {
            OfferWhat::OpenTab(target) => {
                let (id, opts) = {
                    let i = self.inner.borrow();
                    (i.pane(side).state.id, i.pane(side).state.options)
                };
                self.spawn_admin_job(
                    id,
                    None,
                    target.clone(),
                    opts,
                    ListReq::Nav(NavReq {
                        target,
                        cursor_on: None,
                        hist: Hist::Record,
                        file_fallback: false,
                    }),
                    None,
                );
            }
            OfferWhat::Retry(op) => self.begin_retry(side, op),
        }
        self.focus_table(side);
    }

    pub(super) fn offer_cancelled(&self) {
        let side = self.admin_offer.borrow_mut().take().map(|o| o.side);
        self.focus_table(side.unwrap_or_else(|| self.active()));
    }

    /// Switch the tab of `side` to administrator mode (when it is not yet) and run `op`.
    fn begin_retry(self: &Rc<Self>, side: PaneSide, op: RetryOp) {
        if !self.app.admin.available() {
            self.admin_unavailable_hint();
            return;
        }
        let (id, dir, opts, session) = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            (
                st.id,
                st.dir.clone(),
                st.options,
                st.source.session().cloned(),
            )
        };
        if session.as_ref().is_some_and(|s| s.is_alive()) {
            self.run_retry(side, op);
        } else {
            self.spawn_admin_job(id, session, dir, opts, ListReq::Reload, Some(op));
        }
    }

    /// Run a failed operation again through the helper of `side` (the session exists by now).
    fn run_retry(self: &Rc<Self>, side: PaneSide, op: RetryOp) {
        use crate::features::fileops as ops;
        use turtlegit_core::fileops::DeleteMode;
        let Some(session) = self.app.admin.session(side) else {
            self.status("Administrator mode is not active in this tab");
            return;
        };
        match op {
            RetryOp::Transfer {
                kind,
                sources,
                dest,
                new_name,
                keep_attrs,
            } => ops::start_transfer(&self.app, kind, sources, dest, new_name, side, keep_attrs),
            RetryOp::Delete { paths } => {
                ops::start_delete(&self.app, DeleteMode::Permanent, paths, side)
            }
            RetryOp::Mkdir { dir, text } => self.create_retry(side, &session, &dir, &text, true),
            RetryOp::NewFile { dir, text } => self.create_retry(side, &session, &dir, &text, false),
            RetryOp::Rename { path, text } => self.rename_to_admin(side, path, &text, session),
        }
    }

    fn create_retry(
        &self,
        side: PaneSide,
        session: &AdminSession,
        dir: &Path,
        text: &str,
        folder: bool,
    ) {
        match crate::features::fileops::create_admin(session, dir, text, folder) {
            Ok(p) => {
                self.status(format!(
                    "Created {} as administrator",
                    p.file_name()
                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
                ));
                self.app.reveal_after_refresh(side, &p);
                self.refresh_all();
            }
            Err(e) => self.status(format!("Cannot create {text}: {e}")),
        }
    }

    /// Close every session (application exit).
    pub fn close_admin_sessions(&self) {
        self.admin_jobs.borrow_mut().clear();
        let mut i = self.inner.borrow_mut();
        for side in [PaneSide::Left, PaneSide::Right] {
            if let Some(s) = i.pane(side).state.source.session() {
                s.close();
            }
            let n = i.tabs(side).len();
            for k in 0..n {
                if let Some(Some(st)) = i.tabs_mut(side).get_mut(k) {
                    if let Some(s) = st.source.session() {
                        s.close();
                    }
                }
            }
        }
    }
}

/// Short description of a failed operation for the "Retry as administrator?" card.
fn retry_label(op: &RetryOp) -> String {
    use turtlegit_core::opsupport::plural;
    let name = |p: &Path| {
        p.file_name().map_or_else(
            || p.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    };
    match op {
        RetryOp::Transfer { kind, sources, .. } => {
            format!("{} of {}", kind.title(), plural(sources.len(), "item"))
        }
        RetryOp::Delete { paths } => format!("Delete of {}", plural(paths.len(), "item")),
        RetryOp::Mkdir { text, .. } => format!("Creating folder {text}"),
        RetryOp::NewFile { text, .. } => format!("Creating file {text}"),
        RetryOp::Rename { path, text } => format!("Renaming {} to {text}", name(path)),
    }
}

/// The hint with the concrete reason (which part is missing) when it is known.
fn unavailable_text() -> String {
    match turtlegit_core::admin::unavailable_reason() {
        Some(why) => format!("{UNAVAILABLE_HINT}: {why}"),
        None => UNAVAILABLE_HINT.to_string(),
    }
}
