//! "Git Fetch" (`git.fetch`, step 2.8).
//!
//! Remote selector (or all remotes), optional branch / refspec, prune, tag mode. Runs
//! `git fetch --progress` (credential-prepared) through the progress window; afterwards a
//! summary of new / updated / pruned refs is parsed from the output and shown when anything
//! changed (or when a known failure deserves an explanation).

use std::cell::RefCell;
use std::path::Path;

use slint::ComponentHandle;
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::network_ops::{
    explain_network_error, fetch_command, parse_fetch_output, FetchOptions, FetchTarget, TagMode,
};
use turtlegit_core::git::progress::GitStep;
use turtlegit_core::menu::ContextMenuRegistry;

use super::git_actions as ids;
use super::git_common::{network_command, report_run};
use super::git_net::{branch_info, show_result, string_model, RepoCtx, ResultView};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::GitFetchDialog;

thread_local! {
    static OPEN: RefCell<Option<GitFetchDialog>> = const { RefCell::new(None) };
}

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ids::FETCH, "Git Fetch...", move |ctx| {
        open(&app, ctx).map_err(|e| ActionError::Failed(e.to_string()))
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('f'),
        ctrl: true,
        alt: false,
        shift: true,
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::FETCH);
    }
}

/// Raw dialog fields.
#[derive(Debug, Clone, Default)]
pub struct Fields {
    pub remote: String,
    pub all: bool,
    pub refspec: String,
    pub prune: bool,
    /// 0 default, 1 all tags, 2 no tags.
    pub tags_mode: i32,
}

pub fn build_options(cwd: &Path, f: &Fields) -> Result<FetchOptions, String> {
    Ok(FetchOptions {
        cwd: cwd.to_path_buf(),
        target: if f.all {
            FetchTarget::All
        } else {
            FetchTarget::Remote(f.remote.trim().to_string())
        },
        prune: f.prune,
        tags: match f.tags_mode {
            1 => TagMode::All,
            2 => TagMode::None,
            _ => TagMode::Default,
        },
        refspec: f.refspec.trim().to_string(),
    })
}

/// The progress steps (validated, credential-prepared).
pub fn fetch_steps(cwd: &Path, f: &Fields) -> Result<Vec<GitStep>, String> {
    let o = build_options(cwd, f)?;
    let label = match &o.target {
        FetchTarget::All => "Fetch all remotes".to_string(),
        FetchTarget::Remote(r) => format!("Fetch {r}"),
    };
    Ok(vec![
        GitStep::new(network_command(fetch_command(&o)?)).label(label)
    ])
}

fn fields(d: &GitFetchDialog) -> Fields {
    Fields {
        remote: d.get_remote().to_string(),
        all: d.get_all_remotes(),
        refspec: d.get_refspec().to_string(),
        prune: d.get_prune(),
        tags_mode: d.get_tags_mode(),
    }
}

fn revalidate(d: &GitFetchDialog, cwd: &Path, has_remotes: bool) {
    if !has_remotes {
        d.set_error("This repository has no remotes. Add one in the repository settings.".into());
        d.set_can_run(false);
        return;
    }
    match fetch_steps(cwd, &fields(d)) {
        Ok(_) => {
            d.set_error("".into());
            d.set_can_run(true);
        }
        Err(e) => {
            d.set_error(e.into());
            d.set_can_run(false);
        }
    }
}

fn close(weak: &slint::Weak<GitFetchDialog>) {
    if let Some(d) = weak.upgrade() {
        let _ = d.hide();
    }
    let _ = slint::invoke_from_event_loop(|| OPEN.with(|o| *o.borrow_mut() = None));
}

pub fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), slint::PlatformError> {
    let Some(repo) = RepoCtx::load(app, ctx, "Fetch") else {
        return Ok(());
    };
    let dlg = crate::theme::themed(GitFetchDialog::new())?;
    dlg.set_remotes(string_model(&repo.remotes));
    let upstream_remote = repo.upstream_parts().map(|(r, _)| r);
    dlg.set_remote(repo.default_remote(upstream_remote.as_deref()).into());
    dlg.set_info(branch_info(&repo.info).into());
    let has_remotes = !repo.remotes.is_empty();
    revalidate(&dlg, &repo.cwd, has_remotes);

    let weak = dlg.as_weak();
    let cwd = repo.cwd.clone();
    dlg.on_changed({
        let (weak, cwd) = (weak.clone(), cwd.clone());
        move || {
            if let Some(d) = weak.upgrade() {
                revalidate(&d, &cwd, has_remotes);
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
    dlg.on_fetch({
        let (weak, app) = (weak.clone(), app.clone());
        move || {
            let Some(d) = weak.upgrade() else { return };
            let steps = match fetch_steps(&cwd, &fields(&d)) {
                Ok(s) => s,
                Err(e) => {
                    d.set_error(e.into());
                    return;
                }
            };
            close(&weak);
            let app2 = app.clone();
            GitProgressWindow::run(&app, "Git Fetch", steps, move |result| {
                app2.refresh_panes();
                if result.success() {
                    let summary = parse_fetch_output(&result.log);
                    app2.set_status(format!("Fetch: {}", summary.headline()));
                    if !summary.is_empty() {
                        show_result(
                            ResultView {
                                heading: format!("Fetch: {}", summary.headline()),
                                details: summary.details(),
                                ..Default::default()
                            },
                            None,
                        );
                    }
                } else {
                    report_run(&app2, "Fetch", &result);
                    if let Some(why) = explain_network_error(&result.log) {
                        show_result(
                            ResultView {
                                heading: "Fetch failed".into(),
                                level: 2,
                                message: why,
                                ..Default::default()
                            },
                            None,
                        );
                    }
                }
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
    use std::path::PathBuf;

    fn f() -> Fields {
        Fields {
            remote: "origin".into(),
            ..Default::default()
        }
    }

    #[test]
    fn steps_carry_progress_and_credentials() {
        let cwd = PathBuf::from("/r");
        let s = fetch_steps(&cwd, &f()).unwrap();
        assert_eq!(s.len(), 1);
        assert!(s[0].cmd.display_args().starts_with("fetch --progress"));
        assert!(s[0].cmd.env.iter().any(|(k, _)| k == "GIT_ASKPASS"));
        assert_eq!(s[0].label.as_deref(), Some("Fetch origin"));
    }

    #[test]
    fn options_from_fields() {
        let cwd = PathBuf::from("/r");
        let all = Fields {
            all: true,
            prune: true,
            tags_mode: 1,
            ..f()
        };
        let a = fetch_steps(&cwd, &all).unwrap()[0].cmd.display_args();
        assert_eq!(a, "fetch --progress --prune --tags --all");
        let bad = Fields {
            all: true,
            refspec: "main".into(),
            ..f()
        };
        assert!(fetch_steps(&cwd, &bad).is_err());
        let none = Fields {
            remote: String::new(),
            ..f()
        };
        assert!(fetch_steps(&cwd, &none).is_err());
        let notags = Fields {
            tags_mode: 2,
            refspec: " dev ".into(),
            ..f()
        };
        assert_eq!(
            fetch_steps(&cwd, &notags).unwrap()[0].cmd.display_args(),
            "fetch --progress --no-tags --end-of-options origin dev"
        );
    }
}
