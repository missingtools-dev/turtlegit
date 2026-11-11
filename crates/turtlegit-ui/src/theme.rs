//! Light/dark theme: one source of truth (Slint `Palette.color-scheme`, driven through the
//! `Theme.mode` property of every window). Mode precedence: env var `TURTLEGIT_THEME`
//! (`dark|light|system`, developer override, never persisted), then the persisted
//! setting, then `system`.

use std::sync::atomic::{AtomicU8, Ordering};

use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Global};

use crate::Theme;

static MODE: AtomicU8 = AtomicU8::new(0);

/// Parse `system|light|dark` (case-insensitive) into the `Theme.mode` value.
pub fn parse_mode(s: &str) -> Option<u8> {
    match s.trim().to_ascii_lowercase().as_str() {
        "system" | "auto" | "" => Some(0),
        "light" => Some(1),
        "dark" => Some(2),
        _ => None,
    }
}

pub fn mode_name(mode: u8) -> &'static str {
    match mode {
        1 => "light",
        2 => "dark",
        _ => "system",
    }
}

/// Next mode in the toggle cycle system -> light -> dark -> system.
pub fn next_mode(mode: u8) -> u8 {
    (mode + 1) % 3
}

/// Set the process-wide mode at startup; `TURTLEGIT_THEME` overrides `saved`.
pub fn init(saved: &str) {
    let env = std::env::var("TURTLEGIT_THEME").ok();
    let mode = env
        .as_deref()
        .and_then(parse_mode)
        .or_else(|| parse_mode(saved))
        .unwrap_or(0);
    MODE.store(mode, Ordering::Relaxed);
}

pub fn mode() -> u8 {
    MODE.load(Ordering::Relaxed)
}

pub fn set_mode(mode: u8) {
    MODE.store(mode, Ordering::Relaxed);
}

/// Apply the current mode to a freshly created window. Call right after `X::new()`.
pub fn apply<C: ComponentHandle + 'static>(c: &C)
where
    for<'a> Theme<'a>: Global<'a, C>,
{
    c.global::<Theme>().set_mode(i32::from(mode()));
    // Arrow keys on a dialog button move the focus like Tab / Shift+Tab. Delivered on the next
    // event-loop turn, not from inside the key handler that asked for it.
    let weak = c.as_weak();
    c.global::<Theme>().on_move_focus(move |forward| {
        let weak = weak.clone();
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            if let Some(c) = weak.upgrade() {
                let key = if forward { Key::Tab } else { Key::Backtab };
                c.window()
                    .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            }
        });
    });
}

thread_local! {
    static MAIN: std::cell::RefCell<Option<slint::Weak<crate::MainWindow>>> =
        const { std::cell::RefCell::new(None) };
}

/// Remember the main window: dialogs are centred over it.
pub fn set_main(w: &crate::MainWindow) {
    MAIN.with(|m| *m.borrow_mut() = Some(w.as_weak()));
}

/// Centre `dlg` over the main window (window managers differ: some put new windows in the top left
/// corner, others in the middle of the screen). Done a few times shortly after creation because
/// the size is known only once the window is shown; stops as soon as the user moved the dialog.
/// A no-op where the platform ignores window positions (Wayland).
fn center_over_main<C: ComponentHandle + 'static>(dlg: &C) {
    use slint::{PhysicalPosition, Timer};
    use std::time::Duration;
    let weak = dlg.as_weak();
    let last = std::rc::Rc::new(std::cell::Cell::new(None::<PhysicalPosition>));
    for ms in [0u64, 40, 120, 300] {
        let (weak, last) = (weak.clone(), std::rc::Rc::clone(&last));
        Timer::single_shot(Duration::from_millis(ms), move || {
            let (Some(d), Some(main)) = (
                weak.upgrade(),
                MAIN.with(|m| m.borrow().as_ref().and_then(slint::Weak::upgrade)),
            ) else {
                return;
            };
            let (dw, mw) = (d.window(), main.window());
            let (ds, ms_) = (dw.size(), mw.size());
            if ds.width == 0 || ms_.width == 0 {
                return;
            }
            if let Some(l) = last.get() {
                if dw.position() != l {
                    return; // moved by the user
                }
            }
            let mp = mw.position();
            let x = mp.x + (ms_.width as i32 - ds.width as i32).max(0) / 2;
            let y = mp.y + (ms_.height as i32 - ds.height as i32).max(0) / 2;
            let target = PhysicalPosition::new(x, y);
            if dw.position() != target {
                dw.set_position(target);
            }
            last.set(Some(target));
        });
    }
}

/// `themed(X::new())`: apply the current mode to the window if it was created, and place a
/// dialog over the main window.
pub fn themed<C: ComponentHandle + 'static, E>(created: Result<C, E>) -> Result<C, E>
where
    for<'a> Theme<'a>: Global<'a, C>,
{
    if let Ok(c) = &created {
        apply(c);
        center_over_main(c);
    }
    created
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modes() {
        assert_eq!(parse_mode("Dark"), Some(2));
        assert_eq!(parse_mode(" light "), Some(1));
        assert_eq!(parse_mode("system"), Some(0));
        assert_eq!(parse_mode("purple"), None);
        assert_eq!(next_mode(2), 0);
        assert_eq!(mode_name(2), "dark");
    }
}
