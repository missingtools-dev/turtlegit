//! Keeps Slint windows alive after `show()` (UI thread only).
//!
//! A component handle that is dropped closes its window, but the git dialogs return from
//! their action handler right after showing the window. `keep` stores the handle and returns
//! an id; `release(id)` drops it again (deferred to the event loop, because the drop may be
//! requested from inside one of the window's own callbacks).

use std::any::Any;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};

thread_local! {
    static KEPT: RefCell<Vec<(u64, Box<dyn Any>)>> = const { RefCell::new(Vec::new()) };
}
static NEXT: AtomicU64 = AtomicU64::new(1);

/// Store a window handle; returns the id for [`release`].
pub fn keep(handle: impl Any) -> u64 {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    KEPT.with(|k| k.borrow_mut().push((id, Box::new(handle))));
    id
}

/// Drop a kept handle (on the next event-loop turn).
pub fn release(id: u64) {
    let _ = slint::invoke_from_event_loop(move || {
        let dropped = KEPT.with(|k| {
            let mut k = k.borrow_mut();
            k.iter()
                .position(|(i, _)| *i == id)
                .map(|pos| k.remove(pos))
        });
        drop(dropped);
    });
}
