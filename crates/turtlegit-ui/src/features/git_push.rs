//! "Git Push" (`git.push`, step 2.8).
//!
//! Local branch (default: current), remote, remote branch (default: the upstream branch, else
//! the same name; type a new name to create it), set upstream (on by default when the branch
//! has none), tags, force-with-lease (plain `--force` only behind an extra confirmation),
//! dry run and "delete remote branch" mode. Ahead/behind of the selection is shown when the
//! remote-tracking branch is known. Rejected pushes are explained (pull first).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use slint::ComponentHandle;
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::network_ops::{
    ahead_behind_command, explain_network_error, parse_push_output, push_command, push_problem,
    ForceMode, PushOptions, PushProblem, PushTags,
};
use turtlegit_core::git::progress::{GitStep, RunResult};
use turtlegit_core::git::repo::parse_left_right_count;
use turtlegit_core::menu::ContextMenuRegistry;

use super::git_actions as ids;
use super::git_common::{git_service, network_command, report_run};
use super::git_net::{branch_info, show_result, string_model, RepoCtx, ResultView};
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::GitPushDialog;

thread_local! {
    static OPEN: RefCell<Option<GitPushDialog>> = const { RefCell::new(None) };
}

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let app = app.clone();
    let action = Action::new(ids::PUSH, "Git Push...", move |ctx| {
        open(&app, ctx).map_err(|e| ActionError::Failed(e.to_string()))
    })
    .with_shortcut(KeyBinding {
        key: Key::Char('p'),
        ctrl: true,
        alt: false,
        shift: true,
    });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {}: {e}", ids::PUSH);
    }
}

/// Raw dialog fields.
#[derive(Debug, Clone, Default)]
pub struct Fields {
    pub local: String,
    pub remote: String,
    pub remote_branch: String,
    pub set_upstream: bool,
    /// 0 none, 1 annotated tags of the pushed history, 2 all tags.
    pub tags_mode: i32,
    pub dry_run: bool,
    pub delete: bool,
    pub with_lease: bool,
    pub plain_force: bool,
    pub force_confirmed: bool,
}

pub fn push_options(cwd: &Path, detached: bool, f: &Fields) -> PushOptions {
    PushOptions {
        cwd: cwd.to_path_buf(),
        local: f.local.trim().to_string(),
        remote: f.remote.trim().to_string(),
        remote_branch: f.remote_branch.trim().to_string(),
        set_upstream: f.set_upstream,
        tags: match f.tags_mode {
            1 => PushTags::Follow,
            2 => PushTags::All,
            _ => PushTags::None,
        },
        force: match (f.with_lease, f.plain_force) {
            (false, _) => ForceMode::None,
            (true, false) => ForceMode::WithLease,
            (true, true) => ForceMode::Force {
                confirmed: f.force_confirmed,
            },
        },
        dry_run: f.dry_run,
        delete: f.delete,
        detached,
    }
}

/// Validate and build the progress steps.
pub fn push_steps(cwd: &Path, detached: bool, f: &Fields) -> Result<Vec<GitStep>, String> {
    let o = push_options(cwd, detached, f);
    if o.delete && o.remote_branch.is_empty() {
        return Err("Enter the name of the remote branch to delete".into());
    }
    let cmd = push_command(&o)?;
    let label = if o.delete {
        format!("Delete {}/{}", o.remote, o.target_branch())
    } else if o.local.is_empty() {
        format!("Push tags to {}", o.remote)
    } else {
        format!(
            "Push {} to {}/{}{}",
            o.local,
            o.remote,
            o.target_branch(),
            if o.dry_run { " (dry run)" } else { "" }
        )
    };
    Ok(vec![GitStep::new(network_command(cmd)).label(label)])
}

/// Dialog texts for a finished push; `None` when nothing needs explaining.
pub fn describe_result(result: &RunResult, dry_run: bool) -> Option<ResultView> {
    let summary = parse_push_output(&result.log);
    if !result.success() {
        if let Some(p) = push_problem(&result.log) {
            let rejected = summary
                .rejected()
                .iter()
                .map(|u| format!("{} -> {} ({})", u.from, u.to, u.note))
                .collect::<Vec<_>>()
                .join("\n");
            return Some(ResultView {
                heading: match p {
                    PushProblem::NonFastForward => "Push rejected: pull first".into(),
                    PushProblem::StaleLease => "Force-with-lease refused".into(),
                    PushProblem::RemoteRejected(_) => "Push refused by the remote".into(),
                },
                level: 1,
                message: p.explanation(),
                details: rejected,
                ..Default::default()
            });
        }
        return explain_network_error(&result.log).map(|why| ResultView {
            heading: "Push failed".into(),
            level: 2,
            message: why,
            ..Default::default()
        });
    }
    if dry_run {
        return Some(ResultView {
            heading: format!("Dry run: {}", summary.headline()),
            message: "Nothing was pushed.".into(),
            details: summary.details(),
            ..Default::default()
        });
    }
    None
}

fn fields(d: &GitPushDialog) -> Fields {
    Fields {
        local: d.get_local_branch().to_string(),
        remote: d.get_remote().to_string(),
        remote_branch: d.get_remote_branch().to_string(),
        set_upstream: d.get_set_upstream(),
        tags_mode: d.get_tags_mode(),
        dry_run: d.get_dry_run(),
        delete: d.get_delete_mode(),
        with_lease: d.get_with_lease(),
        plain_force: d.get_plain_force(),
        force_confirmed: d.get_force_confirmed(),
    }
}

/// "2 ahead, 1 behind origin/main" for the selection, or why it is unknown.
fn tracking_text(cwd: &Path, f: &Fields) -> String {
    let (l, r, b) = (f.local.trim(), f.remote.trim(), f.remote_branch.trim());
    let b = if b.is_empty() { l } else { b };
    if f.delete || l.is_empty() || r.is_empty() || b.is_empty() {
        return String::new();
    }
    let out = git_service().run(&ahead_behind_command(cwd, l, r, b), None);
    match out
        .ok()
        .filter(|o| o.success())
        .and_then(|o| parse_left_right_count(&o.stdout_str()))
    {
        Some((a, 0)) => format!("{a} commit(s) ahead of {r}/{b}"),
        Some((a, behind)) => {
            format!("{a} ahead, {behind} behind {r}/{b}: pull first or the push will be rejected")
        }
        None => format!("{r}/{b} is not known locally (new branch on the remote, or fetch first)"),
    }
}

struct State {
    cwd: PathBuf,
    detached: bool,
    remotes: usize,
    /// (remote, branch) of each local branch's upstream, for defaults.
    upstreams: Vec<(String, (String, String))>,
    /// The remote-branch text we filled in ourselves (so we know it was not typed).
    auto_rb: RefCell<String>,
}

fn revalidate(d: &GitPushDialog, st: &State) {
    // Follow the local branch with the remote branch name until the user types one.
    let f = fields(d);
    if !f.delete && f.remote_branch == *st.auto_rb.borrow() {
        let auto = default_remote_branch(&st.upstreams, &f.local, &f.remote);
        d.set_remote_branch(auto.as_str().into());
        *st.auto_rb.borrow_mut() = auto;
    }
    let f = fields(d);
    d.set_action_text(
        if f.delete {
            "Delete remote branch"
        } else if f.dry_run {
            "Dry run"
        } else {
            "Push"
        }
        .into(),
    );
    d.set_tracking(tracking_text(&st.cwd, &f).into());
    let verdict = if st.remotes == 0 {
        Err("This repository has no remotes. Add one in the repository settings.".to_string())
    } else {
        push_steps(&st.cwd, st.detached, &f).map(|_| ())
    };
    match verdict {
        Ok(()) => {
            d.set_error("".into());
            d.set_can_run(true);
        }
        Err(e) => {
            d.set_error(e.into());
            d.set_can_run(false);
        }
    }
}

/// The upstream branch name when `local` tracks a branch on `remote`, else `local`.
pub fn default_remote_branch(
    upstreams: &[(String, (String, String))],
    local: &str,
    remote: &str,
) -> String {
    upstreams
        .iter()
        .find(|(l, (r, _))| l == local && r == remote)
        .map(|(_, (_, b))| b.clone())
        .unwrap_or_else(|| local.to_string())
}

fn close(weak: &slint::Weak<GitPushDialog>) {
    if let Some(d) = weak.upgrade() {
        let _ = d.hide();
    }
    let _ = slint::invoke_from_event_loop(|| OPEN.with(|o| *o.borrow_mut() = None));
}

pub fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), slint::PlatformError> {
    let Some(repo) = RepoCtx::load(app, ctx, "Push") else {
        return Ok(());
    };
    let upstream = repo.upstream_parts();
    let upstreams: Vec<(String, (String, String))> = match (&repo.info.branch, &upstream) {
        (Some(b), Some(u)) => vec![(b.clone(), u.clone())],
        _ => vec![],
    };
    let detached = repo.info.detached;
    let dlg = crate::theme::themed(GitPushDialog::new())?;
    let names: Vec<String> = repo.local_branches.iter().map(|b| b.name.clone()).collect();
    dlg.set_branches(string_model(&names));
    dlg.set_remotes(string_model(&repo.remotes));
    dlg.set_info(branch_info(&repo.info).into());
    let local = repo.info.branch.clone().unwrap_or_default();
    dlg.set_local_branch(local.as_str().into());
    let remote = repo.default_remote(upstream.as_ref().map(|(r, _)| r.as_str()));
    dlg.set_remote(remote.as_str().into());
    let rb = default_remote_branch(&upstreams, &local, &remote);
    dlg.set_remote_branch(rb.as_str().into());
    dlg.set_set_upstream(upstream.is_none() && !local.is_empty());
    let st = Rc::new(State {
        cwd: repo.cwd.clone(),
        detached,
        remotes: repo.remotes.len(),
        upstreams,
        auto_rb: RefCell::new(rb),
    });
    revalidate(&dlg, &st);

    let weak = dlg.as_weak();
    dlg.on_changed({
        let (weak, st) = (weak.clone(), Rc::clone(&st));
        move || {
            if let Some(d) = weak.upgrade() {
                revalidate(&d, &st);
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
    dlg.on_push({
        let (weak, app) = (weak.clone(), app.clone());
        move || {
            let Some(d) = weak.upgrade() else { return };
            let f = fields(&d);
            let steps = match push_steps(&st.cwd, st.detached, &f) {
                Ok(s) => s,
                Err(e) => {
                    d.set_error(e.into());
                    return;
                }
            };
            close(&weak);
            let (app2, dry) = (app.clone(), f.dry_run);
            GitProgressWindow::run(&app, "Git Push", steps, move |result| {
                if result.success() {
                    let s = parse_push_output(&result.log);
                    app2.set_status(format!(
                        "Push{}: {}",
                        if dry { " (dry run)" } else { "" },
                        s.headline()
                    ));
                } else {
                    report_run(&app2, "Push", &result);
                }
                if !dry {
                    app2.refresh_panes();
                }
                if let Some(v) = describe_result(&result, dry) {
                    show_result(v, None);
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
    use turtlegit_core::git::progress::RunStatus;

    fn f() -> Fields {
        Fields {
            local: "main".into(),
            remote: "origin".into(),
            remote_branch: "main".into(),
            ..Default::default()
        }
    }

    fn cwd() -> PathBuf {
        PathBuf::from("/r")
    }

    fn run(log: &str, ok: bool) -> RunResult {
        RunResult {
            status: if ok {
                RunStatus::Succeeded
            } else {
                RunStatus::Failed {
                    step: 0,
                    exit_code: Some(1),
                }
            },
            steps: vec![],
            log: log.into(),
        }
    }

    #[test]
    fn plain_and_upstream() {
        let s = push_steps(&cwd(), false, &f()).unwrap();
        let c = &s[0].cmd;
        assert_eq!(
            c.display_args(),
            "push --progress --end-of-options origin refs/heads/main:refs/heads/main"
        );
        assert!(c.env.iter().any(|(k, _)| k == "GIT_ASKPASS"));
        let u = Fields {
            set_upstream: true,
            remote_branch: "new/name".into(),
            ..f()
        };
        let a = push_steps(&cwd(), false, &u).unwrap()[0].cmd.display_args();
        assert!(a.contains("--set-upstream") && a.ends_with("refs/heads/main:refs/heads/new/name"));
    }

    #[test]
    fn force_modes() {
        let lease = Fields {
            with_lease: true,
            ..f()
        };
        assert!(push_steps(&cwd(), false, &lease).unwrap()[0]
            .cmd
            .display_args()
            .contains("--force-with-lease"));
        let plain = Fields {
            plain_force: true,
            ..lease.clone()
        };
        assert!(push_steps(&cwd(), false, &plain).is_err());
        let confirmed = Fields {
            force_confirmed: true,
            ..plain
        };
        let a = push_steps(&cwd(), false, &confirmed).unwrap()[0]
            .cmd
            .display_args();
        assert!(a.contains(" --force ") && !a.contains("with-lease"));
        // plain_force alone (lease unticked) does nothing
        let stray = Fields {
            plain_force: true,
            ..f()
        };
        assert!(!push_steps(&cwd(), false, &stray).unwrap()[0]
            .cmd
            .display_args()
            .contains("force"));
    }

    #[test]
    fn delete_dry_run_detached() {
        let del = Fields {
            delete: true,
            ..f()
        };
        assert_eq!(
            push_steps(&cwd(), false, &del).unwrap()[0]
                .cmd
                .display_args(),
            "push --progress --delete --end-of-options origin refs/heads/main"
        );
        let empty = Fields {
            delete: true,
            remote_branch: String::new(),
            ..f()
        };
        assert!(push_steps(&cwd(), false, &empty).is_err());
        let dry = Fields {
            dry_run: true,
            ..f()
        };
        assert!(push_steps(&cwd(), false, &dry).unwrap()[0]
            .cmd
            .display_args()
            .contains("--dry-run"));
        let det = Fields {
            local: String::new(),
            remote_branch: String::new(),
            ..f()
        };
        assert!(push_steps(&cwd(), true, &det)
            .unwrap_err()
            .contains("detached"));
        let tags_only = Fields {
            tags_mode: 2,
            ..det
        };
        assert!(push_steps(&cwd(), true, &tags_only).is_ok());
    }

    #[test]
    fn remote_branch_default() {
        let ups = vec![(
            "feat".to_string(),
            ("origin".to_string(), "feat-up".to_string()),
        )];
        assert_eq!(default_remote_branch(&ups, "feat", "origin"), "feat-up");
        assert_eq!(default_remote_branch(&ups, "feat", "fork"), "feat");
        assert_eq!(default_remote_branch(&ups, "other", "origin"), "other");
    }

    #[test]
    fn results_are_explained() {
        let rej = " ! [rejected]        main -> main (non-fast-forward)\nerror: failed\n";
        let v = describe_result(&run(rej, false), false).unwrap();
        assert!(v.heading.contains("pull first"));
        assert!(v.message.contains("Pull"));
        assert!(v.details.contains("main -> main (non-fast-forward)"));
        let v = describe_result(
            &run(" ! [rejected]        main -> main (stale info)\n", false),
            false,
        )
        .unwrap();
        assert!(v.heading.contains("lease"));
        let v =
            describe_result(&run("fatal: Authentication failed for 'x'\n", false), false).unwrap();
        assert_eq!(v.level, 2);
        assert!(describe_result(&run("fatal: weird\n", false), false).is_none());
        assert!(describe_result(&run(" * [new branch] a -> a\n", true), false).is_none());
        let v = describe_result(&run(" * [new branch] a -> a\n", true), true).unwrap();
        assert!(v.heading.starts_with("Dry run") && v.message.contains("Nothing was pushed"));
    }
}
