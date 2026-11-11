//! "Git Clone" (`git.clone`, step 2.5).
//!
//! URL field (filled from the clipboard when it holds a git URL), destination directory
//! (default: the directory the action was started in), folder name derived live from
//! the URL, optional branch / depth / remote name, recurse submodules, bare, no checkout.
//! Runs `git clone --progress` prepared with the askpass environment through the progress
//! window; on success the new repository can be opened in the active pane.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use slint::ComponentHandle;
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionRegistry, Key, KeyBinding, PaneSide,
};
use turtlegit_core::git::clone_init::{
    clone_command, folder_name_from_url, looks_like_git_url, parse_depth, validate_target,
    validate_url, CloneOptions,
};
use turtlegit_core::git::progress::GitStep;
use turtlegit_core::menu::ContextMenuRegistry;

use super::git_actions as ids;
use super::git_common::{network_command, report_run};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::GitCloneDialog;

thread_local! {
    static OPEN: RefCell<Option<GitCloneDialog>> = const { RefCell::new(None) };
}

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ids::CLONE, "Git Clone here...", move |ctx| {
        open(&app, ctx).map_err(|e| ActionError::Failed(e.to_string()))
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('c'),
        ctrl: true,
        alt: false,
        shift: true,
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::CLONE);
    }
}

/// The folder under the cursor (a direct child of the pane folder), else the active pane folder:
/// the same rule as "Create repository here".
pub fn default_parent(ctx: &ActionContext) -> PathBuf {
    super::git_init::default_dir(ctx)
}

/// Raw dialog fields, so validation is testable without a window.
#[derive(Debug, Clone, Default)]
pub struct Fields {
    pub url: String,
    pub parent: String,
    pub name: String,
    pub branch: String,
    pub depth: String,
    pub remote: String,
    pub recurse: bool,
    pub bare: bool,
    pub no_checkout: bool,
}

/// Validate the form: the options to clone with, or the message to show.
pub fn build_options(f: &Fields) -> Result<CloneOptions, String> {
    validate_url(&f.url)?;
    let depth = parse_depth(&f.depth)?;
    let remote = f.remote.trim();
    if remote.contains(char::is_whitespace) || remote.starts_with('-') {
        return Err("Invalid remote name".into());
    }
    let branch = f.branch.trim();
    if branch.starts_with('-') || branch.contains(char::is_whitespace) {
        return Err("Invalid branch name".into());
    }
    let parent = PathBuf::from(f.parent.trim());
    let name = f.name.trim().to_string();
    validate_target(&parent, &name)?;
    Ok(CloneOptions {
        url: f.url.trim().to_string(),
        parent,
        name,
        branch: branch.to_string(),
        depth,
        recurse_submodules: f.recurse,
        bare: f.bare,
        no_checkout: f.no_checkout && !f.bare,
        remote_name: if remote == "origin" {
            String::new()
        } else {
            remote.to_string()
        },
    })
}

/// The single progress step, with credentials prepared.
pub fn clone_steps(o: &CloneOptions) -> Vec<GitStep> {
    vec![GitStep::new(network_command(clone_command(o))).label(format!("Clone {}", o.url))]
}

fn fields(d: &GitCloneDialog) -> Fields {
    Fields {
        url: d.get_url().to_string(),
        parent: d.get_parent_dir().to_string(),
        name: d.get_name().to_string(),
        branch: d.get_branch().to_string(),
        depth: d.get_depth().to_string(),
        remote: d.get_remote().to_string(),
        recurse: d.get_recurse(),
        bare: d.get_bare(),
        no_checkout: d.get_no_checkout(),
    }
}

fn revalidate(d: &GitCloneDialog) {
    let f = fields(d);
    let target = PathBuf::from(f.parent.trim()).join(f.name.trim());
    d.set_target_text(if f.name.trim().is_empty() {
        "".into()
    } else {
        target.to_string_lossy().as_ref().into()
    });
    // Do not nag about an empty URL before the user typed anything.
    match build_options(&f) {
        Ok(_) => {
            d.set_error("".into());
            d.set_can_clone(true);
        }
        Err(e) => {
            d.set_error(if f.url.trim().is_empty() {
                "".into()
            } else {
                e.into()
            });
            d.set_can_clone(false);
        }
    }
}

fn close(weak: &slint::Weak<GitCloneDialog>) {
    if let Some(d) = weak.upgrade() {
        let _ = d.hide();
    }
    let _ = slint::invoke_from_event_loop(|| OPEN.with(|o| *o.borrow_mut() = None));
}

pub fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), slint::PlatformError> {
    let dlg = crate::theme::themed(GitCloneDialog::new())?;
    dlg.set_parent_dir(default_parent(ctx).to_string_lossy().as_ref().into());
    let name_touched = Rc::new(Cell::new(false));

    dlg.show()?;
    // Pre-fill from the clipboard when it holds something that looks like a git URL.
    dlg.invoke_probe_clipboard();
    let clip = dlg.get_clip_text().trim().to_string();
    if looks_like_git_url(&clip) {
        dlg.set_name(folder_name_from_url(&clip).into());
        dlg.set_url(clip.into());
    }
    revalidate(&dlg);

    let weak = dlg.as_weak();
    dlg.on_url_edited({
        let (weak, touched) = (weak.clone(), Rc::clone(&name_touched));
        move || {
            if let Some(d) = weak.upgrade() {
                // Paste often brings surrounding whitespace.
                let trimmed = d.get_url().trim().to_string();
                if trimmed != d.get_url().as_str() {
                    d.set_url(trimmed.clone().into());
                }
                if !touched.get() {
                    d.set_name(folder_name_from_url(&trimmed).into());
                }
                revalidate(&d);
            }
        }
    });
    dlg.on_name_edited({
        let (weak, touched) = (weak.clone(), Rc::clone(&name_touched));
        move || {
            touched.set(true);
            if let Some(d) = weak.upgrade() {
                revalidate(&d);
            }
        }
    });
    dlg.on_changed({
        let weak = weak.clone();
        move || {
            if let Some(d) = weak.upgrade() {
                revalidate(&d);
            }
        }
    });
    dlg.on_cancel({
        let weak = weak.clone();
        move || close(&weak)
    });
    dlg.window().on_close_requested({
        let weak = weak.clone();
        move || {
            close(&weak);
            slint::CloseRequestResponse::HideWindow
        }
    });
    let side = ctx.active_pane;
    dlg.on_clone({
        let (weak, app) = (weak.clone(), app.clone());
        move || {
            let Some(d) = weak.upgrade() else { return };
            let opts = match build_options(&fields(&d)) {
                Ok(o) => o,
                Err(e) => {
                    d.set_error(e.into());
                    return;
                }
            };
            if let Err(e) = std::fs::create_dir_all(&opts.parent) {
                d.set_error(format!("Cannot create the destination: {e}").into());
                return;
            }
            let open_after = d.get_open_after();
            close(&weak);
            let steps = clone_steps(&opts);
            let app2 = app.clone();
            GitProgressWindow::run(&app, "Git Clone", steps, move |result| {
                report_run(&app2, "Clone", &result);
                app2.refresh_panes();
                if result.success() && open_after {
                    open_in_pane(&app2, side, &opts.target());
                }
            });
        }
    });
    OPEN.with(|o| *o.borrow_mut() = Some(dlg));
    Ok(())
}

/// Navigate `side` to `path` through the main window's path-entry callback.
fn open_in_pane(app: &AppHandle, side: PaneSide, path: &std::path::Path) {
    if let Some(w) = app.window.upgrade() {
        let idx = if side == PaneSide::Left { 0 } else { 1 };
        w.invoke_path_submitted(idx, path.to_string_lossy().as_ref().into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tg-clone-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fields_for(parent: &std::path::Path) -> Fields {
        Fields {
            url: " https://h/u/repo.git ".into(),
            parent: parent.to_string_lossy().into_owned(),
            name: "repo".into(),
            remote: "origin".into(),
            ..Default::default()
        }
    }

    #[test]
    fn options_from_fields() {
        let base = tmp("opts");
        let o = build_options(&fields_for(&base)).unwrap();
        assert_eq!(o.url, "https://h/u/repo.git");
        assert_eq!(o.remote_name, ""); // origin = git default
        assert_eq!(o.target(), base.join("repo"));

        let f = Fields {
            depth: "2".into(),
            remote: "up".into(),
            branch: "dev".into(),
            no_checkout: true,
            bare: true,
            ..fields_for(&base)
        };
        let o = build_options(&f).unwrap();
        assert_eq!(
            (o.depth, o.remote_name.as_str(), o.branch.as_str()),
            (2, "up", "dev")
        );
        assert!(o.bare && !o.no_checkout);

        let bad = |f: Fields| build_options(&f).is_err();
        assert!(bad(Fields {
            url: "".into(),
            ..fields_for(&base)
        }));
        assert!(bad(Fields {
            depth: "0".into(),
            ..fields_for(&base)
        }));
        assert!(bad(Fields {
            remote: "a b".into(),
            ..fields_for(&base)
        }));
        assert!(bad(Fields {
            branch: "-x".into(),
            ..fields_for(&base)
        }));
        std::fs::create_dir_all(base.join("repo/x")).unwrap();
        std::fs::write(base.join("repo/x/f"), "1").unwrap();
        assert!(bad(fields_for(&base))); // exists, not empty
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn default_parent_is_the_folder_under_the_cursor() {
        let base = tmp("parent");
        let sub = base.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let ctx = ActionContext {
            cwd: base.clone(),
            cursor: Some(sub.clone()),
            ..Default::default()
        };
        assert_eq!(default_parent(&ctx), sub);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn default_parent_is_the_active_pane() {
        let ctx = ActionContext {
            cwd: PathBuf::from("/a"),
            other_cwd: PathBuf::from("/b"),
            ..Default::default()
        };
        assert_eq!(default_parent(&ctx), PathBuf::from("/a"));
    }

    #[test]
    fn clone_step_has_credentials_and_progress() {
        let base = tmp("step");
        let o = build_options(&fields_for(&base)).unwrap();
        let steps = clone_steps(&o);
        assert_eq!(steps.len(), 1);
        let c = &steps[0].cmd;
        assert!(c.display_args().starts_with("clone --progress"));
        assert!(c.env.iter().any(|(k, _)| k == "GIT_ASKPASS"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
