//! Mouse drag and drop.
//!
//! * Pane to pane: a `DragArea` in every table row (ui/widgets/table.slint) starts the drag, a
//!   `DropArea` over each table receives it. What is dragged is decided when the drag starts
//!   (`core::dnd::drag_sources`: the marked group when the row is marked, else the row), the
//!   copy/move choice at the drop (SHIFT = move). The drop opens the F5/F6 dialog.
//! * From other applications (X11 / Xwayland): Slint's winit backend does not deliver external
//!   drops into `DropArea`, but winit reports `DroppedFile` events; they are collected here and
//!   the pane under the pointer is found with an X11 pointer query.
//! * Out to other applications (X11 / Xwayland): Slint has no native drag source, so a poll
//!   timer watches the pointer while a drag runs. When it leaves the window, Slint's in-window
//!   drag is ended with a synthetic release outside every item, and `core::xdnd` takes over with
//!   a real XDND drag. Releasing back inside the window drops on the pane there as before. The
//!   receiving application does any move itself: nothing is deleted here.

use std::time::Duration;

use slint::platform::{PointerEventButton, WindowEvent as SlintEvent};
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::DataTransfer;
use turtlegit_core::dnd;
use turtlegit_core::xdnd::{Feedback, XdndSource};

use super::*;
use crate::features::fileops::open_drop_transfer;

/// Dropped files arrive as one winit event each; wait this long for the rest of the batch.
const BATCH_WAIT: Duration = Duration::from_millis(80);
/// How often the pointer is watched while a drag runs.
/// Poll interval of a running drag. Short: the hand-over to the system drag must happen while the
/// pointer is still at the window edge (GNOME ignores a drag that starts a few pixels later).
const POLL: Duration = Duration::from_millis(8);
/// The pointer counts as leaving when its position this many ticks ahead (at its current
/// speed) is outside the window.
const LOOKAHEAD_TICKS: i32 = 3;

/// A drag in flight inside the window.
struct Drag {
    side: PaneSide,
    dir: PathBuf,
    set: dnd::DragSet,
}

/// A drag that left the window and runs as an XDND drag.
struct OutDrag {
    source: XdndSource,
    /// The in-window drag, kept in case the button is released back over a pane of ours.
    drag: Drag,
    cancelled: bool,
    dropped: bool,
}

#[derive(Default)]
pub(super) struct Dnd {
    drag: RefCell<Option<Drag>>,
    out: RefCell<Option<OutDrag>>,
    probe: RefCell<Option<dnd::PointerProbe>>,
    /// Handing over was already tried (and refused or failed) for this drag.
    out_tried: Cell<bool>,
    poll: Timer,
    shift: Cell<bool>,
    /// Pointer position at the previous poll tick (for its speed).
    prev: Cell<Option<(i32, i32)>>,
    external: RefCell<Vec<PathBuf>>,
    timer: Timer,
}

pub(super) fn wire(ui: &Rc<Ui>, w: &MainWindow) {
    w.on_drag_token(|| DataTransfer::from(SharedString::from("turtlegit-drag")));
    let weak = Rc::downgrade(ui);
    w.on_row_drag_started({
        let weak = weak.clone();
        move |side, row| {
            if let Some(ui) = weak.upgrade() {
                ui.drag_started(side_of(side), row);
            }
        }
    });
    w.on_drag_ended({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                *ui.dnd.drag.borrow_mut() = None;
                ui.with_window(|w| w.set_dnd_move(false));
            }
        }
    });
    w.on_drop_action({
        let weak = weak.clone();
        move |side, _data| weak.upgrade().map_or(0, |ui| ui.drop_action(side_of(side)))
    });
    w.on_dropped({
        let weak = weak.clone();
        move |side, _data| {
            if let Some(ui) = weak.upgrade() {
                ui.dropped(side_of(side));
            }
        }
    });
    // SHIFT state while dragging, and files dropped from other applications.
    w.window()
        .on_winit_window_event(move |_, event| match weak.upgrade() {
            Some(ui) if ui.winit_event(event) => EventResult::PreventDefault,
            _ => EventResult::Propagate,
        });
}

impl Ui {
    fn drag_started(self: &Rc<Self>, side: PaneSide, row: i32) {
        // a drag-out that is still waiting for its target must never block the next drag
        if let Some(mut stale) = self.dnd.out.borrow_mut().take() {
            tracing::debug!("dnd: dropping a stale drag-out session");
            stale.source.cancel();
            self.set_cursor(slint::winit_030::winit::window::CursorIcon::Default);
        }
        let drag = {
            let i = self.inner.borrow();
            let st = &i.pane(side).state;
            st.entry_at_row(row.max(0) as usize).map(|e| Drag {
                side,
                dir: st.dir.clone(),
                set: dnd::drag_sources(&e.path, &st.marked_paths()),
            })
        };
        *self.dnd.drag.borrow_mut() = drag;
        let shift = self.dnd.shift.get();
        self.with_window(|w| w.set_dnd_move(shift));
        tracing::debug!("dnd: drag started");
        self.dnd.out_tried.set(false);
        self.dnd.prev.set(None);
        if self.dnd.out.borrow().is_none() {
            *self.dnd.probe.borrow_mut() = dnd::PointerProbe::new();
            if self.dnd.probe.borrow().is_some() {
                self.start_poll();
            }
        }
    }

    fn start_poll(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.dnd.poll.start(TimerMode::Repeated, POLL, move || {
            if let Some(ui) = weak.upgrade() {
                ui.drag_tick();
            }
        });
    }

    fn stop_poll(&self) {
        self.dnd.poll.stop();
        *self.dnd.probe.borrow_mut() = None;
    }

    /// The window's content area in screen pixels: (left, top, right, bottom).
    fn window_rect(&self) -> Option<(i32, i32, i32, i32)> {
        let w = self.window.upgrade()?;
        w.window()
            .with_winit_window(|ww| {
                let p = ww.inner_position().ok()?;
                let s = ww.inner_size();
                Some((p.x, p.y, p.x + s.width as i32, p.y + s.height as i32))
            })
            .flatten()
    }

    /// Every 16 ms while a drag runs: detect the pointer leaving the window, then drive the
    /// XDND drag.
    fn drag_tick(&self) {
        let pointer = self.dnd.probe.borrow().as_ref().and_then(|p| p.query());
        let Some(p) = pointer else {
            self.stop_poll();
            return;
        };
        if self.dnd.out.borrow().is_none() {
            if self.dnd.drag.borrow().is_none() {
                // the in-window drag is over (dropped, cancelled)
                self.stop_poll();
                return;
            }
            // Leaving is detected early: the position a few ticks ahead at the current speed
            // already counts (a fast drag is far outside by the time a tick sees it).
            let (vx, vy) = self
                .dnd
                .prev
                .replace(Some((p.x, p.y)))
                .map_or((0, 0), |(x, y)| (p.x - x, p.y - y));
            let (ax, ay) = (p.x + vx * LOOKAHEAD_TICKS, p.y + vy * LOOKAHEAD_TICKS);
            let outside = self.window_rect().is_some_and(|(l, t, r, b)| {
                p.x < l || p.y < t || p.x >= r || p.y >= b || ax < l || ay < t || ax >= r || ay >= b
            });
            if !p.button1 || !outside {
                return;
            }
            if !self.leave_window() {
                return;
            }
        }
        self.out_tick(p);
    }

    /// Start the XDND drag for the drag in flight. False when it is not possible.
    fn leave_window(&self) -> bool {
        tracing::debug!("dnd: pointer left the window");
        if self.dnd.out_tried.replace(true) {
            return false;
        }
        let side = match &*self.dnd.drag.borrow() {
            Some(d) => d.side,
            None => return false,
        };
        if self.is_archive_side(side) {
            self.status(
                "Dragging out of an archive is not possible; drop on the other pane to copy out",
            );
            return false;
        }
        if self.is_admin_side(side) {
            self.status("Dragging out of an administrator tab is not possible (the files belong to root); use copy to the other pane");
            return false;
        }
        let paths = match &*self.dnd.drag.borrow() {
            Some(d) => d.set.paths.clone(),
            None => return false,
        };
        let began = std::time::Instant::now();
        let source = match XdndSource::start(&paths) {
            Ok(s) => s,
            Err(e) => {
                self.status(format!("Cannot drag out: {e}"));
                return false;
            }
        };
        tracing::debug!(
            took_ms = began.elapsed().as_millis() as u64,
            "dnd: XDND source ready"
        );
        let Some(drag) = self.dnd.drag.borrow_mut().take() else {
            return false;
        };
        *self.dnd.out.borrow_mut() = Some(OutDrag {
            source,
            drag,
            cancelled: false,
            dropped: false,
        });
        // End Slint's own drag: a release far outside every item (nothing is dropped, the label
        // and the drop highlight go away, `drag-finished` resets the state).
        self.with_window(|w| {
            let win = w.window();
            win.dispatch_event(SlintEvent::PointerReleased {
                position: slint::LogicalPosition::new(-1000.0, -1000.0),
                button: PointerEventButton::Left,
            });
            win.dispatch_event(SlintEvent::PointerExited);
            w.set_dnd_move(false);
        });
        true
    }

    fn set_cursor(&self, icon: slint::winit_030::winit::window::CursorIcon) {
        self.with_window(|w| {
            w.window().with_winit_window(|ww| ww.set_cursor(icon));
        });
    }

    fn out_tick(&self, p: dnd::Pointer) {
        tracing::trace!(?p, "dnd: out tick");
        use slint::winit_030::winit::window::CursorIcon;
        let inside = self
            .window_rect()
            .is_some_and(|(l, t, r, b)| p.x >= l && p.y >= t && p.x < r && p.y < b);
        let mut finish = false;
        let mut back_inside = false;
        {
            let mut guard = self.dnd.out.borrow_mut();
            let Some(o) = guard.as_mut() else {
                return;
            };
            if o.cancelled {
                self.set_cursor(CursorIcon::NotAllowed);
                finish = !p.button1;
            } else if !o.dropped {
                o.source.update(p.x, p.y, p.shift, inside);
                if !p.button1 {
                    if inside {
                        o.source.cancel();
                        back_inside = true;
                        finish = true;
                    } else if turtlegit_core::xdnd::is_wayland_session()
                        && o.source.took_data()
                        && !o.source.target_accepted()
                    {
                        // On a Wayland session the compositor runs the real drag (KDE offers
                        // its copy / move / link menu); its XDND proxy never says "accepted".
                        // Do not wait for an answer or report a failure: keep the data
                        // available while the compositor finishes the drop.
                        tracing::debug!(
                            "dnd: released on a Wayland session, the compositor handles the drop"
                        );
                        o.source.begin_linger();
                        o.dropped = true;
                    } else if o.source.drop_now() {
                        o.dropped = true;
                    } else {
                        finish = true;
                        tracing::debug!("dnd: release without an accepting target");
                        self.status("The application under the pointer did not accept the drop");
                    }
                } else {
                    self.set_cursor(match (inside, o.source.feedback()) {
                        (true, _) => CursorIcon::NotAllowed,
                        // not "accepted" by the XDND proxy says nothing on a Wayland session
                        // (the compositor decides and shows its own cursor)
                        (_, Feedback::Denied) if turtlegit_core::xdnd::is_wayland_session() => {
                            CursorIcon::Default
                        }
                        (_, Feedback::Denied) => CursorIcon::NotAllowed,
                        (_, Feedback::Copy) => CursorIcon::Copy,
                        (_, Feedback::Move) => CursorIcon::Move,
                    });
                }
            }
            if !o.source.pump() {
                tracing::debug!(
                    dropped = o.dropped,
                    cancelled = o.cancelled,
                    finished = ?o.source.finished(),
                    "dnd: the XDND session is over"
                );
                finish = true;
            }
        }
        if finish {
            tracing::debug!(
                button1 = p.button1,
                inside,
                back_inside,
                "dnd: drag-out ended"
            );
        }
        if !finish {
            return;
        }
        let out = self.dnd.out.borrow_mut().take();
        self.stop_poll();
        self.set_cursor(CursorIcon::Default);
        let Some(o) = out else {
            return;
        };
        if back_inside {
            // released over our own window after all: the in-window drop
            let target = self.pane_at(Some((p.x, p.y)));
            *self.dnd.drag.borrow_mut() = Some(o.drag);
            self.dropped(target);
        } else if o.dropped {
            if o.source.finished() == Some(false)
                || (o.source.finished().is_none() && !o.source.took_data())
            {
                self.status("The application did not accept the dropped files");
            }
            // a move was done by the receiver: both panes show the result
            self.refresh_all();
        }
    }

    /// Shift changed during a drag: update the label at the pointer, and keep the copy cursor
    /// (the window resets it to the arrow when a modifier changes without a mouse move).
    fn show_drag_mode(&self, shift: bool) {
        self.with_window(|w| {
            w.set_dnd_move(shift);
            if !shift {
                w.window().with_winit_window(|ww| {
                    ww.set_cursor(slint::winit_030::winit::window::CursorIcon::Copy);
                });
            }
        });
    }

    /// 0 refuse, 1 copy, 2 move: what a drop on `target` would do right now.
    fn drop_action(&self, target: PaneSide) -> i32 {
        match &*self.dnd.drag.borrow() {
            // an archive is read only: nothing can be dropped on it, and a drag out of it copies
            Some(_) if self.is_archive_side(target) => 0,
            Some(d) if self.is_archive_side(d.side) && dnd::is_other_pane(d.side, target) => 1,
            Some(d) if dnd::is_other_pane(d.side, target) => {
                if dnd::op_for_shift(self.dnd.shift.get())
                    == turtlegit_core::opsupport::OpKind::Move
                {
                    2
                } else {
                    1
                }
            }
            _ => 0,
        }
    }

    /// Pane to pane: the same dialog as F5 / F6 (SHIFT) for the dragged items.
    fn dropped(&self, target: PaneSide) {
        let Some(d) = self.dnd.drag.borrow_mut().take() else {
            return;
        };
        if !dnd::is_other_pane(d.side, target) {
            return;
        }
        if self.is_archive_side(target) {
            self.status("An archive is read only: nothing can be dropped on it");
            return;
        }
        let dest = self.inner.borrow().pane(target).state.dir.clone();
        let ctx = ActionContext {
            active_pane: d.side,
            cwd: d.dir,
            other_cwd: dest,
            cursor: None,
            marked: d.set.paths,
        };
        // The window's own modifier tracking misses SHIFT when the window is not focused
        // (e.g. right after a dialog closed); the X server knows the real state.
        if self.is_archive_side(d.side) {
            self.archive_copy_out(d.side, &ctx);
            return;
        }
        let shift = self.dnd.shift.get() || dnd::x11_pointer().is_some_and(|p| p.shift);
        let kind = dnd::op_for_shift(shift);
        self.start_drop(kind, &ctx, d.set.whole_marked);
    }

    fn start_drop(
        &self,
        kind: turtlegit_core::opsupport::OpKind,
        ctx: &ActionContext,
        unmark: bool,
    ) {
        if let Err(ActionError::Failed(m)) = open_drop_transfer(&self.app, ctx, kind, unmark) {
            self.status(m);
        }
    }

    /// True when the event must not reach the window (Escape that cancels a drag out).
    fn winit_event(self: &Rc<Self>, event: &WindowEvent) -> bool {
        use slint::winit_030::winit::event::ElementState;
        use slint::winit_030::winit::keyboard::{Key, NamedKey};
        match event {
            WindowEvent::KeyboardInput { event: k, .. }
                if k.state == ElementState::Pressed
                    && k.logical_key == Key::Named(NamedKey::Escape) =>
            {
                if let Some(o) = self.dnd.out.borrow_mut().as_mut() {
                    o.source.cancel();
                    o.cancelled = true;
                    return true;
                }
            }
            WindowEvent::ModifiersChanged(m) => {
                let shift = m.state().shift_key();
                self.dnd.shift.set(shift);
                if self.dnd.drag.borrow().is_some() {
                    self.show_drag_mode(shift);
                }
            }
            WindowEvent::DroppedFile(path) => {
                self.dnd.external.borrow_mut().push(path.clone());
                // the batch is handled once the burst of events is over
                let weak = Rc::downgrade(self);
                self.dnd
                    .timer
                    .start(TimerMode::SingleShot, BATCH_WAIT, move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.external_drop();
                        }
                    });
            }
            _ => {}
        }
        false
    }

    /// Files from another application were dropped on the window: onto the pane under the pointer.
    fn external_drop(&self) {
        let files = std::mem::take(&mut *self.dnd.external.borrow_mut());
        let pointer = dnd::x11_pointer();
        let target = self.pane_at(pointer.map(|p| (p.x, p.y)));
        if self.is_archive_side(target) {
            self.status("An archive is read only: nothing can be dropped on it");
            return;
        }
        if self.is_admin_side(PaneSide::Left) || self.is_admin_side(PaneSide::Right) {
            self.status("Dropping files from other applications is not available while an administrator tab is shown");
            return;
        }
        let dest = self.inner.borrow().pane(target).state.dir.clone();
        let paths = dnd::filter_dropped(files, &dest);
        if paths.is_empty() {
            self.status("Nothing to drop here (the items are already in this folder, or gone)");
            return;
        }
        let kind = dnd::op_for_shift(pointer.is_some_and(|p| p.shift));
        let ctx = ActionContext {
            active_pane: target.other(),
            cwd: dest.clone(),
            other_cwd: dest,
            cursor: None,
            marked: paths,
        };
        self.start_drop(kind, &ctx, false);
    }

    /// The pane under the screen position (pixels), or the active pane when it is unknown.
    fn pane_at(&self, pos: Option<(i32, i32)>) -> PaneSide {
        let Some((x, _)) = pos else {
            return self.active();
        };
        let Some(w) = self.window.upgrade() else {
            return self.active();
        };
        let origin = w.window().with_winit_window(|ww| {
            ww.inner_position()
                .ok()
                .map(|p| (f64::from(p.x), ww.scale_factor()))
        });
        match origin.flatten() {
            Some((left, scale)) => dnd::side_at(
                (f64::from(x) - left) / scale,
                f64::from(w.get_right_pane_x()),
            ),
            None => self.active(),
        }
    }
}
