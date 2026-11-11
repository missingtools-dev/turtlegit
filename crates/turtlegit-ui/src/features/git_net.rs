//! Shared plumbing of the fetch / pull / push dialogs (steps 2.8): repository context loading
//! and the small result box for outcomes that need explaining ([`show_result`]).
//!
//! The command builders and output parsers live in `turtlegit_core::git::network_ops`.

use std::cell::RefCell;
use std::path::PathBuf;

use slint::ComponentHandle;
use turtlegit_core::actions::ActionContext;
use turtlegit_core::git::branch::{self, Branch};
use turtlegit_core::git::network_ops;
use turtlegit_core::git::remote;
use turtlegit_core::git::repo::{self, Operation, RepoInfo};

use super::git_common::{git_service, repo_for};
use crate::app::AppHandle;
use crate::GitNetResultDialog;

/// Everything the three dialogs need to know about the repository, read when they open.
pub struct RepoCtx {
    /// Working tree (git dir for bare repositories): where commands run.
    pub cwd: PathBuf,
    pub git_dir: PathBuf,
    pub info: RepoInfo,
    pub remotes: Vec<String>,
    pub local_branches: Vec<Branch>,
}

impl RepoCtx {
    /// Locate and read the repository of `ctx`; reports to the status bar when it fails.
    pub fn load(app: &AppHandle, ctx: &ActionContext, what: &str) -> Option<RepoCtx> {
        let Some(loc) = repo_for(ctx) else {
            app.set_status(format!("{what}: not inside a git repository"));
            return None;
        };
        let svc = git_service();
        let info = match repo::read_info(&svc, &loc, None) {
            Ok(i) => i,
            Err(e) => {
                app.set_status(format!("{what} failed: {e}"));
                return None;
            }
        };
        let cwd = loc.root.clone().unwrap_or_else(|| loc.git_dir.clone());
        Some(Self::from_parts(cwd, loc.git_dir, info))
    }

    fn from_parts(cwd: PathBuf, git_dir: PathBuf, info: RepoInfo) -> Self {
        let svc = git_service();
        let remotes = svc
            .run(&remote::list_command(&cwd), None)
            .map(|o| remote::parse_list(&o.stdout_str()))
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.name)
            .collect();
        let local_branches = svc
            .run(&branch::list_command(&cwd), None)
            .map(|o| branch::parse_list(&o.stdout))
            .unwrap_or_default()
            .into_iter()
            .filter(|b| !b.is_remote)
            .collect();
        Self {
            cwd,
            git_dir,
            info,
            remotes,
            local_branches,
        }
    }

    /// `branch.<b>.remote` and the short name of `branch.<b>.merge`.
    pub fn upstream_parts(&self) -> Option<(String, String)> {
        let b = self.info.branch.as_deref()?;
        let cfg = |key| {
            let out = git_service()
                .run(
                    &network_ops::upstream_config_command(&self.cwd, b, key),
                    None,
                )
                .ok()?;
            let s = out.stdout_str().trim().to_string();
            (out.success() && !s.is_empty()).then_some(s)
        };
        let remote = cfg("remote")?;
        let merge = cfg("merge")?;
        let short = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
        Some((remote, short.to_string()))
    }

    /// The remote to preselect: `preferred` if it exists, else `origin`, else the first.
    pub fn default_remote(&self, preferred: Option<&str>) -> String {
        pick_remote(&self.remotes, preferred)
    }
}

pub fn pick_remote(remotes: &[String], preferred: Option<&str>) -> String {
    preferred
        .filter(|p| remotes.iter().any(|r| r == p))
        .or_else(|| remotes.iter().find(|r| *r == "origin").map(String::as_str))
        .or_else(|| remotes.first().map(String::as_str))
        .unwrap_or("")
        .to_string()
}

/// `["a", "b"]` as a Slint string model.
pub fn string_model(items: &[String]) -> slint::ModelRc<slint::SharedString> {
    let v: Vec<slint::SharedString> = items.iter().map(|s| s.as_str().into()).collect();
    slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::from(v)))
}

/// Short description of the current branch for a dialog heading.
pub fn branch_info(info: &RepoInfo) -> String {
    match (&info.branch, &info.head_short) {
        (Some(b), _) => match (&info.upstream, info.upstream_gone) {
            (Some(u), false) => {
                format!(
                    "Branch {b}  (upstream {u}, {} ahead / {} behind)",
                    info.ahead, info.behind
                )
            }
            (Some(u), true) => format!("Branch {b}  (upstream {u} no longer exists)"),
            (None, _) => format!("Branch {b}  (no upstream)"),
        },
        (None, Some(h)) => format!("HEAD is detached at {h}"),
        (None, None) => "No commits yet".into(),
    }
}

// ------------------------------------------------------------- results ---

/// What the result box shows.
#[derive(Debug, Clone, Default)]
pub struct ResultView {
    pub heading: String,
    /// 0 information, 1 attention, 2 failure.
    pub level: i32,
    pub message: String,
    pub details: String,
    /// Empty: no abort button.
    pub abort_text: String,
}

thread_local! {
    static OPEN: RefCell<Vec<GitNetResultDialog>> = const { RefCell::new(Vec::new()) };
}

/// Show the result box (from any thread). `on_abort` runs on the UI thread when the abort
/// button is pressed; the box closes first.
pub fn show_result(view: ResultView, on_abort: Option<Box<dyn FnOnce() + Send>>) {
    let _ = slint::invoke_from_event_loop(move || {
        let dlg = match crate::theme::themed(GitNetResultDialog::new()) {
            Ok(d) => d,
            Err(e) => {
                tracing::error!("cannot open result dialog: {e}");
                return;
            }
        };
        dlg.set_heading(view.heading.as_str().into());
        dlg.set_level(view.level);
        dlg.set_message(view.message.as_str().into());
        dlg.set_details(view.details.as_str().into());
        dlg.set_abort_text(view.abort_text.as_str().into());
        dlg.on_dismiss({
            let weak = dlg.as_weak();
            move || close(&weak)
        });
        let abort = std::cell::Cell::new(on_abort);
        dlg.on_abort({
            let weak = dlg.as_weak();
            move || {
                close(&weak);
                if let Some(f) = abort.take() {
                    f();
                }
            }
        });
        dlg.window().on_close_requested(|| {
            let _ = slint::invoke_from_event_loop(prune_closed);
            slint::CloseRequestResponse::HideWindow
        });
        if dlg.show().is_ok() {
            OPEN.with(|o| o.borrow_mut().push(dlg));
        }
    });
}

fn close(weak: &slint::Weak<GitNetResultDialog>) {
    if let Some(d) = weak.upgrade() {
        let _ = d.hide();
    }
    let _ = slint::invoke_from_event_loop(prune_closed);
}

fn prune_closed() {
    OPEN.with(|o| o.borrow_mut().retain(|d| d.window().is_visible()));
}

// ---------------------------------------------------------------- abort ---

/// "Abort merge/rebase" from a result box or the menu: asks for confirmation first (the
/// shared card of the conflict list), then runs the abort through the progress window.
pub fn run_abort(app: &AppHandle, cwd: &std::path::Path, op: Operation) {
    if let Err(e) = super::git_conflicts::confirm_abort(app, cwd, op) {
        app.set_status(format!("Abort: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_preselection() {
        let r = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(pick_remote(&r(&["up", "origin"]), None), "origin");
        assert_eq!(pick_remote(&r(&["up", "fork"]), None), "up");
        assert_eq!(pick_remote(&r(&["up", "origin"]), Some("up")), "up");
        assert_eq!(pick_remote(&r(&["origin"]), Some("gone")), "origin");
        assert_eq!(pick_remote(&[], Some("x")), "");
    }
}
