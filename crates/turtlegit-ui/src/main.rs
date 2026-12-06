//! TurtleGIT application shell: main window, settings, logging, task runner,
//! action registry and feature registration.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use slint::{CloseRequestResponse, ComponentHandle, LogicalSize};
use turtlegit_core::actions::ActionRegistry;
use turtlegit_core::git::status_service::GitStatusService;
use turtlegit_core::logging;
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::settings::Settings;
use turtlegit_core::tasks::TaskRunner;

mod adminhub;
mod app;
mod dialog_menu;
mod dialogs;
mod features;
mod keys;
mod menuview;
mod pane;
mod panes;
mod sftphub;
mod theme;
mod widgets;

slint::include_modules!();

use app::AppHandle;

impl_table_glue!(TableRow, TableColumn, ColumnAlign);

/// Worker threads for background jobs (file operations, git commands, ...).
const TASK_WORKERS: usize = 4;

/// Wayland app-id / X11 WM_CLASS; matches `StartupWMClass` in the .desktop file.
const APP_ID: &str = "turtlegit";

fn main() -> Result<(), slint::PlatformError> {
    // Administrator helper (started through pkexec): no GUI, no logging setup, only the pipes.
    if std::env::args().nth(1).as_deref() == Some(turtlegit_core::admin::HELPER_FLAG) {
        let code = match turtlegit_core::admin::server::run(std::io::stdin(), std::io::stdout()) {
            Ok(()) => 0,
            Err(_) => 1,
        };
        std::process::exit(code);
    }
    // Started as the GIT_ASKPASS / SSH_ASKPASS helper: only show the prompt, then exit.
    if let Some(code) = features::git_askpass::early_branch() {
        std::process::exit(code);
    }
    // Handled before any window/Slint initialisation so it works without a display.
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            println!("turtlegit {}", turtlegit_core::version());
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!(
                "turtlegit {}\nUsage: turtlegit [--version|--help]",
                turtlegit_core::version()
            );
            return Ok(());
        }
        _ => {}
    }
    let _log_guard = logging::init();
    tracing::info!("TurtleGIT {} starting", turtlegit_core::version());
    let display_env = turtlegit_core::displaycheck::DisplayEnv::from_env();
    tracing::info!(?display_env, "display session");
    if let Some(w) = turtlegit_core::displaycheck::native_wayland_warning(&display_env) {
        tracing::warn!("{w}");
    }

    let settings = Arc::new(Mutex::new(Settings::load()));
    let runner = Arc::new(TaskRunner::new(TASK_WORKERS));

    theme::init(&settings.lock().expect("settings lock").theme);
    let window = MainWindow::new()?;
    theme::apply(&window);
    theme::set_main(&window);
    // Needs an initialised platform, so it comes after the first window; before it is shown.
    if let Err(e) = slint::set_xdg_app_id(APP_ID) {
        tracing::warn!("could not set app id: {e}");
    }
    window.set_version(turtlegit_core::version().into());
    restore_window(&window, &settings.lock().expect("settings lock"));

    let git_status = GitStatusService::new(Arc::clone(&runner));
    let app = AppHandle::with_git_status(
        window.as_weak(),
        Arc::clone(&runner),
        Arc::clone(&settings),
        git_status,
    );
    let mut actions = ActionRegistry::new();
    let mut menus = ContextMenuRegistry::new();
    features::register_all(&app, &mut actions, &mut menus);
    let actions = Arc::new(actions);
    let menus = Arc::new(menus);

    // Panes (restored from settings), F-keys and shortcuts via the action registry.
    // The settings lock is held only while the panes are built (they must not lock it).
    let ui = {
        let mut s = settings.lock().expect("settings lock");
        // one global hidden-files value; older files stored it per pane/tab
        s.show_hidden = s.show_hidden || s.left_view.show_hidden || s.right_view.show_hidden;
        panes::Ui::install(&window, app, Arc::clone(&actions), Arc::clone(&menus), &s)
    };

    window.window().on_close_requested({
        let weak = window.as_weak();
        let settings = Arc::clone(&settings);
        let ui = Rc::clone(&ui);
        move || {
            let mut s = settings.lock().expect("settings lock");
            if let Some(w) = weak.upgrade() {
                capture_window(&w, &mut s);
            }
            ui.save_into(&mut s);
            if let Err(e) = s.save() {
                tracing::warn!("could not save settings: {e}");
            }
            CloseRequestResponse::HideWindow
        }
    });

    window.run()?;
    ui.close_admin_sessions();
    tracing::info!("TurtleGIT exiting");
    Ok(())
}

fn restore_window(window: &MainWindow, s: &Settings) {
    let w = window.window();
    w.set_size(LogicalSize::new(
        s.window.width as f32,
        s.window.height as f32,
    ));
    if s.window.maximized {
        w.set_maximized(true);
    }
}

fn capture_window(window: &MainWindow, s: &mut Settings) {
    let w = window.window();
    s.window.maximized = w.is_maximized();
    // Keep the last normal size when maximized, so un-maximizing restores sensibly.
    if !s.window.maximized {
        let size = w.size().to_logical(w.scale_factor());
        s.window.width = size.width.round() as u32;
        s.window.height = size.height.round() as u32;
    }
}
