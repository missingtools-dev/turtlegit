//! Dragging files out of the window to other applications: the source side of the X11 drag and
//! drop protocol (XDND, version 5), on `x11rb`. Works on X11 and Xwayland.
//!
//! The toolkit has no native drag source, so the UI hands over to this module once the pointer
//! leaves the window. The session is *polled* (no threads): the UI feeds it the pointer position
//! and SHIFT state about every 16 ms with [`XdndSource::update`], calls [`XdndSource::pump`] to
//! handle the replies of the target and to serve the data, and ends it with
//! [`XdndSource::drop_now`] (button released) or [`XdndSource::cancel`] (Escape).
//!
//! The pointer is not grabbed by this connection: the window of the application keeps the
//! implicit grab of the pressed mouse button, which is what routes the release back to us.
//!
//! Data safety: the files are only *offered* (`text/uri-list`, `text/plain`) with the actions
//! Copy and Move. A Move is carried out by the receiving application. The old `DELETE` request
//! of the protocol is refused, so this side never removes anything.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
    SelectionNotifyEvent, Window, WindowClass, CLIENT_MESSAGE_EVENT, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::clipboard::{format_text, format_uri_list};

/// Highest protocol version spoken.
const VERSION: u32 = 5;
/// After a drop that the compositor handles itself (Wayland sessions): how long our selection
/// stays available for it to fetch the data (the copy / move menu can come seconds later).
const LINGER: Duration = Duration::from_secs(15);

/// True on a Wayland session (the app then runs through Xwayland): the compositor runs its own
/// drag for our selection, so the XDND answers of its proxy window are not the whole story.
pub fn is_wayland_session() -> bool {
    std::env::var("XDG_SESSION_TYPE").ok().as_deref() == Some("wayland")
}

/// True when the desktop is KDE Plasma (`XDG_CURRENT_DESKTOP` is a colon-separated list).
pub fn is_kde_desktop() -> bool {
    kde_in(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref())
}

fn kde_in(desktop: Option<&str>) -> bool {
    desktop.is_some_and(|d| d.split(':').any(|p| p.eq_ignore_ascii_case("KDE")))
}

/// True on a KDE Plasma Wayland session. There the XdndEnter message offers a real third type
/// instead of an empty (0) slot: KWin turns the empty slot into an offer with an empty MIME name,
/// which the Plasma desktop tries to read and waits on (QWaylandDataOffer: timeout reading from
/// pipe, 1 s each), so a drop onto the desktop only worked after about 2 s. Other sessions keep
/// the standard message.
fn kde_wayland_session() -> bool {
    is_wayland_session() && is_kde_desktop()
}

/// A target that does not answer a position within this time is asked again.
const STATUS_TIMEOUT: Duration = Duration::from_millis(600);
/// While the target has not accepted, the last position is sent again this often (a target behind
/// Xwayland, such as GNOME Files, only answers "accept" after a few positions).
const REPEAT: Duration = Duration::from_millis(100);
/// A target that has not answered at all this long after XdndEnter is sent Leave + Enter again:
/// GNOME ignores an Enter that arrives before it has registered the drag (fast drags).
const ENTER_RETRY: Duration = Duration::from_millis(250);
/// At the release: how long to wait for a late "accept" before giving up on the drop.
const ACCEPT_GRACE: Duration = Duration::from_millis(1000);
/// After the drop: how long the target may take to fetch the data and report back.
const FINISH_TIMEOUT: Duration = Duration::from_secs(60);
/// Targets older than protocol 2 send no "finished": the session ends after this.
const NO_FINISH_GRACE: Duration = Duration::from_secs(2);
/// After XdndDrop: if the target has not even asked for the data after this long, it is not
/// going to (GNOME can ignore a drop); the session ends instead of blocking the next drag.
const NO_DATA_TIMEOUT: Duration = Duration::from_secs(3);

/// Why a drag out could not start.
#[derive(Debug, thiserror::Error)]
pub enum XdndError {
    #[error("no X11 display to drag to")]
    Unavailable,
    #[error("drag and drop: {0}")]
    Failed(String),
}

fn failed(e: impl std::fmt::Display) -> XdndError {
    XdndError::Failed(e.to_string())
}

/// What the pointer should look like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feedback {
    /// No target under the pointer, or it refuses.
    Denied,
    Copy,
    Move,
}

/// The two actions offered; SHIFT chooses Move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragAction {
    Copy,
    Move,
}

/// Move while SHIFT is held, else Copy.
pub fn action_for_shift(shift: bool) -> DragAction {
    if shift {
        DragAction::Move
    } else {
        DragAction::Copy
    }
}

/// Root coordinates packed as in XdndPosition / XdndStatus: x in the high 16 bits.
pub fn pack_xy(x: i32, y: i32) -> u32 {
    (u32::from(x.clamp(0, 0xFFFF) as u16) << 16) | u32::from(y.clamp(0, 0xFFFF) as u16)
}

/// Inverse of [`pack_xy`].
pub fn unpack_xy(v: u32) -> (i32, i32) {
    ((v >> 16) as i32, (v & 0xFFFF) as i32)
}

/// Rectangle (x, y, w, h) in which the target does not want position messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        self.w > 0
            && self.h > 0
            && x >= self.x
            && x < self.x + self.w
            && y >= self.y
            && y < self.y + self.h
    }
}

/// The reply of a target to a position: accepted?, silence rectangle, wants every position,
/// action atom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusReply {
    pub accept: bool,
    pub always: bool,
    pub rect: Rect,
    pub action: Atom,
}

/// Decode the data of an XdndStatus message (`l[0]` is the target window).
pub fn parse_status(d: [u32; 5]) -> StatusReply {
    let (x, y) = unpack_xy(d[2]);
    let (w, h) = unpack_xy(d[3]);
    StatusReply {
        accept: d[1] & 1 != 0,
        always: d[1] & 2 != 0,
        rect: Rect { x, y, w, h },
        action: d[4],
    }
}

/// `l[1]` of XdndEnter: protocol version in the top byte, bit 0 set when more than three types.
pub fn enter_flags(version: u32, more_than_three: bool) -> u32 {
    (version << 24) | u32::from(more_than_three)
}

/// Version to speak with a target that announced `aware` in its XdndAware property.
pub fn negotiate_version(aware: u32) -> u32 {
    aware.min(VERSION)
}

/// From the windows under the pointer, outermost first, the one that gets the drag: the
/// innermost XdndAware window. `aware(w)` is its announced version.
pub fn pick_target(
    chain: &[Window],
    aware: impl Fn(Window) -> Option<u32>,
) -> Option<(Window, u32)> {
    chain.iter().rev().find_map(|&w| aware(w).map(|v| (w, v)))
}

/// The XDND way to find the receiver: for each candidate (innermost window under the pointer
/// first, the root last) an `XdndProxy` that points to itself and is aware wins, else the window
/// itself when it is XdndAware. Returns (window, where the messages go, version). GNOME's
/// compositor, for instance, is reached through a proxy on a window that is not aware itself.
pub fn pick_target_proxied(
    candidates: &[Window],
    proxy: impl Fn(Window) -> Option<u32>,
    aware: impl Fn(Window) -> Option<u32>,
) -> Option<(Window, Window, u32)> {
    for &w in candidates {
        if let Some(p) = proxy(w).filter(|&p| p != 0) {
            if proxy(p) == Some(p) {
                if let Some(v) = aware(p) {
                    return Some((w, p, v));
                }
            }
        }
        if let Some(v) = aware(w) {
            return Some((w, w, v));
        }
    }
    None
}

struct Atoms {
    aware: Atom,
    enter: Atom,
    position: Atom,
    status: Atom,
    leave: Atom,
    drop: Atom,
    finished: Atom,
    selection: Atom,
    proxy: Atom,
    action_copy: Atom,
    action_move: Atom,
    action_list: Atom,
    targets: Atom,
    uri_list: Atom,
    text_plain: Atom,
    utf8: Atom,
    wm_pid: Atom,
}

fn intern(conn: &RustConnection, name: &str) -> Result<Atom, XdndError> {
    Ok(conn
        .intern_atom(false, name.as_bytes())
        .map_err(failed)?
        .reply()
        .map_err(failed)?
        .atom)
}

impl Atoms {
    fn new(conn: &RustConnection) -> Result<Atoms, XdndError> {
        Ok(Atoms {
            aware: intern(conn, "XdndAware")?,
            enter: intern(conn, "XdndEnter")?,
            position: intern(conn, "XdndPosition")?,
            status: intern(conn, "XdndStatus")?,
            leave: intern(conn, "XdndLeave")?,
            drop: intern(conn, "XdndDrop")?,
            finished: intern(conn, "XdndFinished")?,
            selection: intern(conn, "XdndSelection")?,
            proxy: intern(conn, "XdndProxy")?,
            action_copy: intern(conn, "XdndActionCopy")?,
            action_move: intern(conn, "XdndActionMove")?,
            action_list: intern(conn, "XdndActionList")?,
            targets: intern(conn, "TARGETS")?,
            uri_list: intern(conn, "text/uri-list")?,
            text_plain: intern(conn, "text/plain")?,
            utf8: intern(conn, "UTF8_STRING")?,
            wm_pid: intern(conn, "_NET_WM_PID")?,
        })
    }

    fn action(&self, a: DragAction) -> Atom {
        match a {
            DragAction::Copy => self.action_copy,
            DragAction::Move => self.action_move,
        }
    }
}

/// The window currently receiving the drag.
struct Target {
    /// The window that is the target (inside its toplevel).
    window: Window,
    /// Where the messages go: the window itself or its XdndProxy.
    dest: Window,
    version: u32,
    /// The answer to the last position: accepted, and with which action.
    accepted: bool,
    action: Atom,
    rect: Rect,
    always: bool,
    /// A position was sent and its status is not back yet.
    waiting_since: Option<Instant>,
    /// A newer position to send as soon as the status arrives.
    pending: Option<(i32, i32, DragAction)>,
    last: (i32, i32, DragAction),
    /// When the last position went out.
    sent_at: Instant,
    /// When XdndEnter was last sent.
    entered_at: Instant,
    answered: bool,
}

enum Phase {
    Dragging,
    /// XdndDrop sent at this time; serving the data until XdndFinished.
    Dropped(Instant, u32),
    Done,
}

/// One drag out of the window.
pub struct XdndSource {
    conn: RustConnection,
    root: Window,
    win: Window,
    atoms: Atoms,
    own_pid: u32,
    third_type: bool,
    uri_list: Vec<u8>,
    text: Vec<u8>,
    target: Option<Target>,
    phase: Phase,
    last_pointer: Option<(i32, i32, bool)>,
    /// When the drag began and whether the window list was logged for a missing target.
    began: Instant,
    dumped: bool,
    /// The target has asked for the data (it is taking the drop).
    served: std::cell::Cell<bool>,
    /// Result of the one-time search for the compositor's off-screen drag window.
    stage: std::cell::Cell<Option<Option<(Window, Window, u32)>>>,
    /// Result of the target's XdndFinished (accepted the drop), when it came.
    finished: Option<bool>,
}

impl XdndSource {
    /// Open the connection, announce the data (`XdndSelection`) and the actions Copy | Move.
    pub fn start(paths: &[PathBuf]) -> Result<XdndSource, XdndError> {
        if paths.is_empty() {
            return Err(failed("nothing to drag"));
        }
        let (conn, screen) = RustConnection::connect(None).map_err(|_| XdndError::Unavailable)?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn)?;
        let win = conn.generate_id().map_err(failed)?;
        conn.create_window(
            0,
            win,
            root,
            -10,
            -10,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )
        .map_err(failed)?;
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.action_list,
            AtomEnum::ATOM,
            &[atoms.action_copy, atoms.action_move],
        )
        .map_err(failed)?;
        conn.set_selection_owner(win, atoms.selection, x11rb::CURRENT_TIME)
            .map_err(failed)?;
        let owner = conn
            .get_selection_owner(atoms.selection)
            .map_err(failed)?
            .reply()
            .map_err(failed)?
            .owner;
        if owner != win {
            return Err(failed("could not own XdndSelection"));
        }
        Ok(XdndSource {
            conn,
            root,
            win,
            atoms,
            own_pid: std::process::id(),
            third_type: kde_wayland_session(),
            uri_list: format_uri_list(paths).into_bytes(),
            text: format_text(paths),
            target: None,
            phase: Phase::Dragging,
            last_pointer: None,
            began: Instant::now(),
            dumped: false,
            served: std::cell::Cell::new(false),
            stage: std::cell::Cell::new(None),
            finished: None,
        })
    }

    fn send(&self, dest: Window, ty: Atom, data: [u32; 5]) {
        let ev = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: dest,
            type_: ty,
            data: data.into(),
        };
        let _ = self.conn.send_event(false, dest, EventMask::NO_EVENT, ev);
        let _ = self.conn.flush();
    }

    /// Name of an atom, for the trace log.
    fn atom_name(&self, atom: Atom) -> String {
        self.conn
            .get_atom_name(atom)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.name).into_owned())
            .unwrap_or_else(|| format!("#{atom}"))
    }

    fn prop_u32(&self, win: Window, prop: Atom) -> Option<u32> {
        let r = self
            .conn
            .get_property(false, win, prop, AtomEnum::ANY, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let v = r.value32()?.next();
        v
    }

    /// Windows under the pointer, outermost first.
    fn chain(&self) -> Vec<Window> {
        let mut out = Vec::new();
        let mut w = self.root;
        while out.len() < 32 {
            let Some(child) = self
                .conn
                .query_pointer(w)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.child)
            else {
                break;
            };
            if child == x11rb::NONE {
                break;
            }
            out.push(child);
            w = child;
        }
        out
    }

    /// The window that receives the drag at the pointer, or `None` (nothing XDND-aware there, or
    /// it belongs to this process).
    fn find_target(&self) -> Option<Target> {
        let mut candidates: Vec<Window> = self.chain().into_iter().rev().collect();
        candidates.push(self.root);
        let (window, dest, version) = pick_target_proxied(
            &candidates,
            |w| self.prop_u32(w, self.atoms.proxy),
            |w| self.prop_u32(w, self.atoms.aware),
        )
        .or_else(|| self.stage_target())?;
        if self.prop_u32(window, self.atoms.wm_pid) == Some(self.own_pid) {
            return None;
        }
        Some(Target {
            window,
            dest,
            version: negotiate_version(version),
            accepted: false,
            action: self.atoms.action_copy,
            rect: Rect::default(),
            always: false,
            waiting_since: None,
            pending: None,
            last: (i32::MIN, i32::MIN, DragAction::Copy),
            sent_at: Instant::now(),
            entered_at: Instant::now(),
            answered: false,
        })
    }

    fn send_enter(&self, t: &Target) {
        self.send(
            t.dest,
            self.atoms.enter,
            [
                self.win,
                enter_flags(t.version, false),
                self.atoms.uri_list,
                self.atoms.text_plain,
                if self.third_type { self.atoms.utf8 } else { 0 },
            ],
        );
    }

    fn send_position(&self, t: &mut Target, x: i32, y: i32, action: DragAction) {
        self.send(
            t.dest,
            self.atoms.position,
            [
                self.win,
                0,
                pack_xy(x, y),
                x11rb::CURRENT_TIME,
                self.atoms.action(action),
            ],
        );
        t.waiting_since = Some(Instant::now());
        t.sent_at = Instant::now();
        t.pending = None;
        t.last = (x, y, action);
    }

    fn leave_target(&mut self) {
        if let Some(t) = self.target.take() {
            self.send(t.dest, self.atoms.leave, [self.win, 0, 0, 0, 0]);
        }
    }

    /// A target that never answered gets Leave + Enter again (and a position), see [`ENTER_RETRY`].
    fn reenter_if_silent(&mut self) {
        let Some(mut t) = self.target.take() else {
            return;
        };
        if !t.answered && t.entered_at.elapsed() > ENTER_RETRY && t.last.0 != i32::MIN {
            tracing::debug!(window = t.dest, "xdnd: no answer, entering again");
            self.send(t.dest, self.atoms.leave, [self.win, 0, 0, 0, 0]);
            self.send_enter(&t);
            t.entered_at = Instant::now();
            let (x, y, a) = t.last;
            self.send_position(&mut t, x, y, a);
        }
        self.target = Some(t);
    }

    /// New pointer state (root coordinates). `inside_own` is true while the pointer is over the
    /// window the drag started from (that window is never a target).
    pub fn update(&mut self, x: i32, y: i32, shift: bool, inside_own: bool) {
        if !matches!(self.phase, Phase::Dragging) {
            return;
        }
        self.reenter_if_silent();
        let action = action_for_shift(shift);
        if self.last_pointer == Some((x, y, shift)) && !inside_own {
            self.retry_stale();
            return;
        }
        self.last_pointer = Some((x, y, shift));
        if inside_own {
            self.leave_target();
            return;
        }
        let found = self.find_target();
        if found.is_none()
            && self.target.is_none()
            && !self.dumped
            && self.began.elapsed() > Duration::from_millis(500)
        {
            self.dumped = true;
            self.dump_windows(x, y);
        }
        let same = matches!((&self.target, &found), (Some(a), Some(b)) if a.window == b.window);
        if !same {
            self.leave_target();
            if let Some(t) = found {
                self.send_enter(&t);
                self.target = Some(t);
            }
        }
        if let Some(mut t) = self.target.take() {
            let moved_out_of_rect = !(t.rect.contains(x, y) && !t.always && t.last.2 == action);
            if t.last == (i32::MIN, i32::MIN, DragAction::Copy) || moved_out_of_rect {
                if t.waiting_since.is_some() {
                    t.pending = Some((x, y, action));
                } else {
                    self.send_position(&mut t, x, y, action);
                }
            }
            self.target = Some(t);
        }
    }

    /// On a Wayland session (Xwayland) the compositor receives drags over its own surfaces
    /// through tiny off-screen XdndAware windows that never lie under the pointer; those
    /// answered in every drag that worked on GNOME. Used only when nothing was found at the
    /// pointer. `None` on other sessions, and when no such window exists.
    fn stage_target(&self) -> Option<(Window, Window, u32)> {
        if let Some(cached) = self.stage.get() {
            return cached;
        }
        let found = (|| {
            if std::env::var("XDG_SESSION_TYPE").ok().as_deref() != Some("wayland") {
                return None;
            }
            let tree = self.conn.query_tree(self.root).ok()?.reply().ok()?;
            tree.children.iter().rev().find_map(|&w| {
                let v = self.prop_u32(w, self.atoms.aware)?;
                if self.prop_u32(w, self.atoms.wm_pid) == Some(self.own_pid) {
                    return None;
                }
                let g = self.conn.get_geometry(w).ok()?.reply().ok()?;
                (g.width == 1 && g.height == 1).then_some((w, w, v))
            })
        })();
        self.stage.set(Some(found));
        found
    }

    /// Diagnostics (debug log): the top-level X windows and the XDND properties, logged once per
    /// drag when no target was found for a while. Helps to see what Xwayland / the compositor
    /// exposes under the pointer.
    fn dump_windows(&self, x: i32, y: i32) {
        let Some(tree) = self
            .conn
            .query_tree(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        tracing::debug!(
            x,
            y,
            count = tree.children.len(),
            root_proxy = ?self.prop_u32(self.root, self.atoms.proxy),
            root_aware = ?self.prop_u32(self.root, self.atoms.aware),
            chain = ?self.chain(),
            "xdnd: no target found, X windows:"
        );
        for w in tree.children.iter().rev().take(40) {
            let geo = self.conn.get_geometry(*w).ok().and_then(|c| c.reply().ok());
            let attrs = self
                .conn
                .get_window_attributes(*w)
                .ok()
                .and_then(|c| c.reply().ok());
            tracing::debug!(
                window = *w,
                geometry = ?geo.map(|g| (g.x, g.y, g.width, g.height)),
                map_state = ?attrs.map(|a| a.map_state),
                aware = ?self.prop_u32(*w, self.atoms.aware),
                proxy = ?self.prop_u32(*w, self.atoms.proxy),
                pid = ?self.prop_u32(*w, self.atoms.wm_pid),
                "xdnd: window"
            );
        }
    }

    /// A target that never answers must not freeze the drag: ask again after a while. A target
    /// that answered "not accepted" is asked again every [`REPEAT`] while the pointer rests on it,
    /// so a late "accept" is noticed even without mouse movement.
    fn retry_stale(&mut self) {
        let Some(mut t) = self.target.take() else {
            return;
        };
        let due = match t.waiting_since {
            Some(s) => s.elapsed() > STATUS_TIMEOUT,
            None => !t.accepted && t.last.0 != i32::MIN && t.sent_at.elapsed() > REPEAT,
        };
        if due {
            let (x, y, a) = t.pending.unwrap_or(t.last);
            self.send_position(&mut t, x, y, a);
        }
        self.target = Some(t);
    }

    /// At the release over a target that has not accepted (yet), or with none found yet: keep
    /// looking for a target and asking for an answer for a short while (Xwayland / the compositor
    /// can take a few hundred milliseconds to offer one).
    fn grace_for_accept(&mut self) {
        let end = Instant::now() + ACCEPT_GRACE;
        while Instant::now() < end && !self.target.as_ref().is_some_and(|t| t.accepted) {
            if let Some((x, y, shift)) = self.last_pointer {
                if self.target.is_none() {
                    // force a new look at the window under the pointer
                    self.last_pointer = None;
                    self.update(x, y, shift, false);
                } else {
                    self.retry_stale();
                }
            }
            self.reenter_if_silent();
            self.pump();
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// What the pointer should show now.
    pub fn feedback(&self) -> Feedback {
        match &self.target {
            None => Feedback::Denied,
            Some(t) if !t.answered => {
                match action_for_shift(self.last_pointer.is_some_and(|p| p.2)) {
                    DragAction::Copy => Feedback::Copy,
                    DragAction::Move => Feedback::Move,
                }
            }
            Some(t) if !t.accepted => Feedback::Denied,
            Some(t) if t.action == self.atoms.action_move => Feedback::Move,
            Some(_) => Feedback::Copy,
        }
    }

    /// The button was released over the target: drop, or leave when it does not accept.
    /// Returns true when the drop was sent (the session then serves the data until the target
    /// reports back; keep calling [`XdndSource::pump`]).
    pub fn drop_now(&mut self) -> bool {
        if !matches!(self.phase, Phase::Dragging) {
            return false;
        }
        if !self.target.as_ref().is_some_and(|t| t.accepted) {
            self.grace_for_accept();
        }
        match self.target.as_ref() {
            Some(t) if t.accepted => {
                self.send(
                    t.dest,
                    self.atoms.drop,
                    [self.win, 0, x11rb::CURRENT_TIME, 0, 0],
                );
                self.phase = Phase::Dropped(Instant::now(), t.version);
                true
            }
            _ => {
                self.leave_target();
                self.phase = Phase::Done;
                false
            }
        }
    }

    /// Abort (Escape): tell the target to forget the drag.
    pub fn cancel(&mut self) {
        if matches!(self.phase, Phase::Dragging) {
            self.leave_target();
            self.phase = Phase::Done;
        }
    }

    /// The target's report after a drop: `Some(true)` accepted, `Some(false)` refused.
    /// The target has said it accepts the drop at the current position.
    pub fn target_accepted(&self) -> bool {
        self.target.as_ref().is_some_and(|t| t.accepted)
    }

    /// Keep serving the data for [`LINGER`] after the button was released without a drop of our
    /// own (the compositor does the drop on Wayland).
    pub fn begin_linger(&mut self) {
        let back = FINISH_TIMEOUT.saturating_sub(LINGER);
        let at = Instant::now()
            .checked_sub(back)
            .unwrap_or_else(Instant::now);
        self.leave_target();
        self.phase = Phase::Dropped(at, VERSION);
    }

    /// The target asked for the data (it took the drop).
    pub fn took_data(&self) -> bool {
        self.served.get()
    }

    pub fn finished(&self) -> Option<bool> {
        self.finished
    }

    /// Handle the messages of the target and the data requests. Returns false once the session is
    /// over (cancelled, left without drop, finished or timed out).
    pub fn pump(&mut self) -> bool {
        while let Ok(Some(event)) = self.conn.poll_for_event() {
            match &event {
                Event::ClientMessage(m) => tracing::trace!(
                    kind = if m.type_ == self.atoms.status {
                        "status"
                    } else if m.type_ == self.atoms.finished {
                        "finished"
                    } else {
                        "other"
                    },
                    from = m.window,
                    data = ?m.data.as_data32(),
                    "xdnd: client message"
                ),
                Event::SelectionRequest(r) => tracing::trace!(
                    target_is = if r.target == self.atoms.targets {
                        "TARGETS"
                    } else if r.target == self.atoms.uri_list {
                        "text/uri-list"
                    } else {
                        "other"
                    },
                    requestor = r.requestor,
                    target_name = %self.atom_name(r.target),
                    "xdnd: selection request"
                ),
                other => tracing::trace!(?other, "xdnd: event"),
            }
            match event {
                Event::ClientMessage(m) if m.format == 32 => {
                    let d = m.data.as_data32();
                    if m.type_ == self.atoms.status {
                        self.on_status(d);
                    } else if m.type_ == self.atoms.finished {
                        self.finished = Some(d[1] & 1 != 0);
                        self.phase = Phase::Done;
                    }
                }
                Event::SelectionRequest(req) => self.serve(&req),
                _ => {}
            }
        }
        match self.phase {
            Phase::Dragging => true,
            Phase::Dropped(at, version) => {
                if !self.served.get() && at.elapsed() > NO_DATA_TIMEOUT {
                    tracing::debug!("xdnd: the target never asked for the data, giving up");
                    return false;
                }
                let limit = if version >= 2 {
                    FINISH_TIMEOUT
                } else {
                    NO_FINISH_GRACE
                };
                at.elapsed() < limit
            }
            Phase::Done => false,
        }
    }

    fn on_status(&mut self, d: [u32; 5]) {
        let r = parse_status(d);
        let Some(mut t) = self.target.take() else {
            return;
        };
        if t.window == d[0] || t.dest == d[0] {
            t.accepted = r.accept;
            t.action = r.action;
            t.rect = r.rect;
            t.always = r.always;
            t.answered = true;
            t.waiting_since = None;
            if let (Some((x, y, a)), true) = (t.pending, matches!(self.phase, Phase::Dragging)) {
                self.send_position(&mut t, x, y, a);
            }
        }
        self.target = Some(t);
    }

    fn serve(&self, req: &x11rb::protocol::xproto::SelectionRequestEvent) {
        let a = &self.atoms;
        let property = if req.property == x11rb::NONE {
            req.target
        } else {
            req.property
        };
        let ok = if req.selection != a.selection {
            false
        } else if req.target == a.targets {
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    req.requestor,
                    property,
                    AtomEnum::ATOM,
                    &[
                        a.targets,
                        a.uri_list,
                        a.text_plain,
                        a.utf8,
                        AtomEnum::STRING.into(),
                    ],
                )
                .is_ok()
        } else {
            if req.target == a.uri_list || req.target == a.text_plain || req.target == a.utf8 {
                self.served.set(true);
            }
            let data: Option<(&[u8], Atom)> = if req.target == a.uri_list {
                Some((&self.uri_list, a.uri_list))
            } else if req.target == a.text_plain
                || req.target == a.utf8
                || req.target == u32::from(AtomEnum::STRING)
            {
                Some((&self.text, req.target))
            } else {
                // includes DELETE: the receiver does a move itself, we never delete
                None
            };
            match data {
                Some((bytes, ty)) => {
                    bytes.len() < self.conn.maximum_request_bytes().saturating_sub(1024)
                        && self
                            .conn
                            .change_property8(PropMode::REPLACE, req.requestor, property, ty, bytes)
                            .is_ok()
                }
                None => false,
            }
        };
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: if ok { property } else { x11rb::NONE },
        };
        let _ = self
            .conn
            .send_event(false, req.requestor, EventMask::NO_EVENT, notify);
        let _ = self.conn.flush();
    }
}

impl Drop for XdndSource {
    fn drop(&mut self) {
        if matches!(self.phase, Phase::Dragging) {
            self.leave_target();
        }
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_chooses_move() {
        assert_eq!(action_for_shift(false), DragAction::Copy);
        assert_eq!(action_for_shift(true), DragAction::Move);
    }

    #[test]
    fn coordinates_pack_and_unpack() {
        assert_eq!(unpack_xy(pack_xy(1234, 567)), (1234, 567));
        assert_eq!(pack_xy(1, 2), 0x0001_0002);
        // off-screen values are clamped, never wrapped into the other half
        assert_eq!(unpack_xy(pack_xy(-5, 70000)), (0, 0xFFFF));
    }

    #[test]
    fn status_message_is_decoded() {
        let s = parse_status([7, 0b11, pack_xy(10, 20), pack_xy(30, 40), 99]);
        assert!(s.accept && s.always);
        assert_eq!(
            s.rect,
            Rect {
                x: 10,
                y: 20,
                w: 30,
                h: 40
            }
        );
        assert_eq!(s.action, 99);
        assert!(!parse_status([7, 0, 0, 0, 0]).accept);
    }

    #[test]
    fn silence_rectangle() {
        let r = Rect {
            x: 10,
            y: 10,
            w: 5,
            h: 5,
        };
        assert!(r.contains(10, 10) && r.contains(14, 14));
        assert!(!r.contains(15, 10) && !r.contains(9, 10));
        assert!(
            !Rect::default().contains(0, 0),
            "an empty rectangle silences nothing"
        );
    }

    #[test]
    fn version_and_enter_flags() {
        assert_eq!(negotiate_version(3), 3);
        assert_eq!(negotiate_version(9), 5);
        assert_eq!(enter_flags(5, false), 5 << 24);
        assert_eq!(enter_flags(5, true), (5 << 24) | 1);
    }

    #[test]
    fn proxy_on_a_window_that_is_not_aware_is_followed() {
        // candidates: innermost first, root (1) last
        let c = [30, 20, 1];
        let proxy = |w: Window| match w {
            1 => Some(99),  // the root points to the proxy window
            99 => Some(99), // which points to itself
            _ => None,
        };
        let aware = |w: Window| (w == 99).then_some(5);
        assert_eq!(pick_target_proxied(&c, proxy, aware), Some((1, 99, 5)));
        // an aware window nearer the pointer wins over the root's proxy
        let aware2 = |w: Window| (w == 99 || w == 20).then_some(5);
        assert_eq!(pick_target_proxied(&c, proxy, aware2), Some((20, 20, 5)));
        // a proxy that does not point to itself is ignored
        let bad = |w: Window| (w == 1).then_some(99);
        assert_eq!(pick_target_proxied(&c, bad, aware), None);
    }

    #[test]
    fn innermost_aware_window_is_the_target() {
        let chain = [10, 20, 30];
        let got = pick_target(&chain, |w| (w == 10 || w == 20).then_some(5));
        assert_eq!(got, Some((20, 5)));
        assert_eq!(pick_target(&chain, |_| None), None);
        assert_eq!(pick_target(&[], |_| Some(5)), None);
    }
}

#[cfg(test)]
mod kde_tests {
    use super::kde_in;

    #[test]
    fn detects_kde_in_desktop_list() {
        assert!(kde_in(Some("KDE")));
        assert!(kde_in(Some("ubuntu:KDE")));
        assert!(!kde_in(Some("ubuntu:GNOME")));
        assert!(!kde_in(Some("X-Cinnamon")));
        assert!(!kde_in(None));
    }
}
