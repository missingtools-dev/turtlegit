//! Keeps Slint dialog handles (and running operations) alive while they are on
//! screen, and tracks whether a modal file-operation dialog is open.
//!
//! Dialog callbacks only hold weak handles (a strong one inside its own
//! callback would be a reference cycle), so the strong handle lives here until
//! the dialog closes. Dropping is deferred to the next event-loop turn because a
//! dialog is usually closed from inside one of its own callbacks.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::time::Duration;

use slint::{ComponentHandle, Timer, Weak};

thread_local! {
    static KEEP: RefCell<Vec<(u64, Box<dyn Any>)>> = const { RefCell::new(Vec::new()) };
    static NEXT: Cell<u64> = const { Cell::new(1) };
    static MODAL: Cell<bool> = const { Cell::new(false) };
}

pub fn keep<T: 'static>(v: T) -> u64 {
    let id = NEXT.with(|n| {
        let id = n.get();
        n.set(id + 1);
        id
    });
    KEEP.with(|k| k.borrow_mut().push((id, Box::new(v))));
    id
}

/// Drop what [`keep`] stored under `id` (on the next event-loop turn).
pub fn release(id: u64) {
    let taken = KEEP.with(|k| {
        let mut k = k.borrow_mut();
        k.iter().position(|(i, _)| *i == id).map(|p| k.remove(p))
    });
    if let Some(t) = taken {
        dispose(t);
    }
}

/// Drop `v` on the next event-loop turn.
pub fn dispose<T: 'static>(v: T) {
    Timer::single_shot(Duration::ZERO, move || drop(v));
}

/// Hide the dialog behind `weak` and release its keep-alive slot.
pub fn close_dialog<T: ComponentHandle>(weak: &Weak<T>, id: u64) {
    if let Some(d) = weak.upgrade() {
        let _ = d.hide();
    }
    release(id);
}

/// Whether a prompt dialog (copy/move, delete, name) is open.
pub fn modal_open() -> bool {
    MODAL.with(Cell::get)
}

pub fn set_modal(open: bool) {
    MODAL.with(|m| m.set(open));
}

/// Closing a modal prompt with the window manager's close button.
pub fn close_modal_on_wm_close<T: ComponentHandle>(d: &T, id: u64) {
    d.window().on_close_requested(move || {
        set_modal(false);
        release(id);
        slint::CloseRequestResponse::HideWindow
    });
}

/// Close a modal prompt.
pub fn close_modal<T: ComponentHandle>(weak: &Weak<T>, id: u64) {
    set_modal(false);
    close_dialog(weak, id);
}
