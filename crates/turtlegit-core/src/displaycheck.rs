//! Start-up check of the display session: on Wayland the app only gets drag and drop from other
//! applications when it runs through Xwayland (the toolkit has no drop events on native Wayland).
//! The packaged launcher starts it as `env -u WAYLAND_DISPLAY turtlegit`; a start from a terminal
//! gets this warning instead.

/// The environment variables that decide which display backend the toolkit picks.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DisplayEnv {
    pub xdg_session_type: Option<String>,
    pub wayland_display: Option<String>,
    pub x_display: Option<String>,
    /// `WINIT_UNIX_BACKEND` (`x11` forces Xwayland / X11).
    pub winit_backend: Option<String>,
}

impl DisplayEnv {
    pub fn from_env() -> Self {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Self {
            xdg_session_type: get("XDG_SESSION_TYPE"),
            wayland_display: get("WAYLAND_DISPLAY"),
            x_display: get("DISPLAY"),
            winit_backend: get("WINIT_UNIX_BACKEND"),
        }
    }
}

/// The warning to log when the app is about to start on native Wayland, else `None`.
pub fn native_wayland_warning(env: &DisplayEnv) -> Option<String> {
    let wayland_session = env.xdg_session_type.as_deref() == Some("wayland");
    let socket = env.wayland_display.is_some();
    let forced_x11 = env.winit_backend.as_deref() == Some("x11");
    // Native Wayland is what the toolkit picks when the Wayland socket is visible.
    if !(wayland_session || socket) || !socket || forced_x11 {
        return None;
    }
    let how = if env.x_display.is_some() {
        "start it with `env -u WAYLAND_DISPLAY turtlegit` to run it through Xwayland"
    } else {
        "no Xwayland display (DISPLAY) is available on this session"
    };
    Some(format!(
        "Starting on native Wayland, without Xwayland support: drag and drop to and from other \
         applications will not work ({how})"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(
        session: Option<&str>,
        wl: Option<&str>,
        x: Option<&str>,
        winit: Option<&str>,
    ) -> DisplayEnv {
        let s = |v: Option<&str>| v.map(String::from);
        DisplayEnv {
            xdg_session_type: s(session),
            wayland_display: s(wl),
            x_display: s(x),
            winit_backend: s(winit),
        }
    }

    #[test]
    fn native_wayland_warns_and_names_the_way_out() {
        let w = native_wayland_warning(&env(Some("wayland"), Some("wayland-0"), Some(":0"), None))
            .unwrap();
        assert!(w.contains("without Xwayland"), "{w}");
        assert!(w.contains("env -u WAYLAND_DISPLAY turtlegit"), "{w}");
        let none =
            native_wayland_warning(&env(Some("wayland"), Some("wayland-0"), None, None)).unwrap();
        assert!(none.contains("no Xwayland display"), "{none}");
    }

    #[test]
    fn xwayland_x11_and_forced_x11_do_not_warn() {
        // launcher: Wayland session, socket hidden
        assert_eq!(
            native_wayland_warning(&env(Some("wayland"), None, Some(":0"), None)),
            None
        );
        // plain X11 session
        assert_eq!(
            native_wayland_warning(&env(Some("x11"), None, Some(":0"), None)),
            None
        );
        // forced to X11
        assert_eq!(
            native_wayland_warning(&env(
                Some("wayland"),
                Some("wayland-0"),
                Some(":0"),
                Some("x11")
            )),
            None
        );
        assert_eq!(native_wayland_warning(&DisplayEnv::default()), None);
    }
}
