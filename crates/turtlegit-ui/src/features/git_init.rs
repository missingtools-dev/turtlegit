//! "Create repository here" (`git.init`, step 2.5).
//!
//! The dialog asks for the directory (default: the folder under the cursor, else the pane
//! directory), a bare flag, the initial branch (default `init.defaultBranch` or `main`) and an
//! optional initial commit with a generated `.gitignore` / `README.md`. The commands run
//! through the progress window; afterwards the panes are refreshed (which also refreshes the
//! git status overlays).

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use slint::ComponentHandle;
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::clone_init::{
    generated_files, init_command, initial_commit_commands, validate_branch_name, InitOptions,
};
use turtlegit_core::git::config;
use turtlegit_core::git::progress::GitStep;
use turtlegit_core::menu::ContextMenuRegistry;

use super::git_actions as ids;
use super::git_common::{git_service, report_run};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::GitInitDialog;

thread_local! {
    static OPEN: RefCell<Option<GitInitDialog>> = const { RefCell::new(None) };
}

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ids::INIT, "Create repository here...", move |ctx| {
        open(&app, ctx).map_err(|e| ActionError::Failed(e.to_string()))
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('i'),
        ctrl: true,
        alt: false,
        shift: true,
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::INIT);
    }
}

/// Folder under the cursor (a direct child of the pane directory), else the pane directory.
pub fn default_dir(ctx: &ActionContext) -> PathBuf {
    match &ctx.cursor {
        Some(c) if c.is_dir() && c.parent() == Some(ctx.cwd.as_path()) => c.clone(),
        _ => ctx.cwd.clone(),
    }
}

/// `init.defaultBranch` or `main`.
fn default_branch(dir: &Path) -> String {
    let probe = if dir.is_dir() {
        dir.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    git_service()
        .run(&config::get(&probe, "init.defaultBranch"), None)
        .ok()
        .filter(|o| o.success())
        .map(|o| o.stdout_str().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "main".into())
}

/// Problem that prevents creating the repository, if any.
pub fn problem(o: &InitOptions) -> Option<String> {
    if o.dir.as_os_str().is_empty() {
        return Some("Enter a directory".into());
    }
    if o.dir.exists() && !o.dir.is_dir() {
        return Some("The path is not a directory".into());
    }
    if o.dir.join(".git").exists() || (o.bare && o.dir.join("HEAD").exists()) {
        return Some("A repository already exists there".into());
    }
    validate_branch_name(&o.branch).err()
}

/// The progress-window steps for `o`, after the generated files were written.
pub fn steps(o: &InitOptions, written: &[&str]) -> Vec<GitStep> {
    let mut v = vec![GitStep::new(init_command(o)).label("Create repository")];
    for c in initial_commit_commands(o, written) {
        let label = if c.args.first().is_some_and(|a| a == "add") {
            "Stage generated files"
        } else {
            "Initial commit"
        };
        v.push(GitStep::new(c).label(label));
    }
    v
}

/// Create the directory and write the generated files that do not exist yet; returns their names.
fn prepare(o: &InitOptions) -> std::io::Result<Vec<&'static str>> {
    std::fs::create_dir_all(&o.dir)?;
    let mut written = Vec::new();
    for (name, content) in generated_files(o) {
        let p = o.dir.join(name);
        if !p.exists() {
            std::fs::write(&p, content)?;
        }
        written.push(name);
    }
    Ok(written)
}

fn read(d: &GitInitDialog) -> InitOptions {
    let bare = d.get_bare();
    InitOptions {
        dir: PathBuf::from(d.get_dir().trim()),
        bare,
        branch: d.get_branch().trim().to_string(),
        initial_commit: d.get_initial_commit() && !bare,
        gitignore: d.get_gitignore() && !bare,
        readme: d.get_readme() && !bare,
    }
}

fn revalidate(d: &GitInitDialog) {
    let p = problem(&read(d));
    d.set_can_create(p.is_none());
    d.set_error(p.unwrap_or_default().into());
}

fn close(weak: &slint::Weak<GitInitDialog>) {
    if let Some(d) = weak.upgrade() {
        let _ = d.hide();
    }
    let _ = slint::invoke_from_event_loop(|| OPEN.with(|o| *o.borrow_mut() = None));
}

pub fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), slint::PlatformError> {
    let dlg = crate::theme::themed(GitInitDialog::new())?;
    let dir = default_dir(ctx);
    dlg.set_branch(default_branch(&dir).into());
    dlg.set_dir(dir.to_string_lossy().as_ref().into());
    revalidate(&dlg);

    let weak = dlg.as_weak();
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
    dlg.on_create({
        let (weak, app) = (weak.clone(), app.clone());
        move || {
            let Some(d) = weak.upgrade() else { return };
            let opts = read(&d);
            if let Some(p) = problem(&opts) {
                d.set_error(p.into());
                return;
            }
            let written = match prepare(&opts) {
                Ok(w) => w,
                Err(e) => {
                    d.set_error(format!("Cannot prepare the directory: {e}").into());
                    return;
                }
            };
            let st = steps(&opts, &written);
            close(&weak);
            let app2 = app.clone();
            GitProgressWindow::run(&app, "Create repository", st, move |result| {
                report_run(&app2, "Init", &result);
                app2.refresh_panes();
            });
        }
    });
    dlg.show()?;
    OPEN.with(|o| *o.borrow_mut() = Some(dlg));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tg-init-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn default_dir_prefers_child_folder() {
        let base = tmp("dd");
        let sub = base.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(base.join("f"), "x").unwrap();
        let mut ctx = ActionContext {
            cwd: base.clone(),
            cursor: Some(sub.clone()),
            ..Default::default()
        };
        assert_eq!(default_dir(&ctx), sub);
        ctx.cursor = Some(base.join("f"));
        assert_eq!(default_dir(&ctx), base);
        ctx.cursor = None;
        assert_eq!(default_dir(&ctx), base);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn problems() {
        let base = tmp("pr");
        let ok = InitOptions {
            dir: base.join("new"),
            ..Default::default()
        };
        assert_eq!(problem(&ok), None);
        assert!(problem(&InitOptions::default()).is_some());
        assert!(problem(&InitOptions {
            branch: "a b".into(),
            ..ok.clone()
        })
        .is_some());
        std::fs::create_dir_all(base.join("r/.git")).unwrap();
        assert!(problem(&InitOptions {
            dir: base.join("r"),
            ..Default::default()
        })
        .is_some());
        std::fs::write(base.join("file"), "x").unwrap();
        assert!(problem(&InitOptions {
            dir: base.join("file"),
            ..Default::default()
        })
        .is_some());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn step_list_and_prepare() {
        let base = tmp("st");
        let o = InitOptions {
            dir: base.join("p"),
            initial_commit: true,
            gitignore: true,
            readme: true,
            ..Default::default()
        };
        let written = prepare(&o).unwrap();
        assert_eq!(written, [".gitignore", "README.md"]);
        assert!(base.join("p/README.md").exists());
        let s = steps(&o, &written);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].display(), "Create repository");
        assert_eq!(s[1].display(), "Stage generated files");
        assert_eq!(s[2].display(), "Initial commit");
        assert_eq!(steps(&InitOptions::default(), &[]).len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }
}
