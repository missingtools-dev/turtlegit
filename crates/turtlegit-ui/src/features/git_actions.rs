//! The one place that names the git actions. The context-menu skeleton
//! (`git_menu.rs`) refers to these ids; each git dialog registers its handler under the
//! matching id in its own feature module:
//!
//! ```ignore
//! use super::git_actions as ids;
//! actions.register(Action::new(ids::COMMIT, "Commit...", move |ctx| { ... }))?;
//! ```
//!
//! Menu entries whose action is not registered are simply disabled by the UI (the pane
//! context menu checks the `ActionRegistry`), so unfinished dialogs do no harm.
//!
//! Context for handlers: `ActionContext::cwd` is the pane directory, `targets()` the marked
//! files or the cursor item. Use `git_common::repo_for(ctx)` to find the repository.
//!
//! | id | menu entry | shown for |
//! |----|-----------|-----------|
//! | `git.commit` | Commit... | in repo (selection and background) |
//! | `git.diff` | Diff | in repo, selection only |
//! | `git.log` | Show log | in repo |
//! | `git.revert` | Revert... (discard changes / revert commit) | in repo, selection only |
//! | `git.pull` / `git.push` / `git.fetch` | Pull... / Push... / Fetch... | in repo |
//! | `git.switch` | Switch/Checkout... | in repo |
//! | `git.merge` | Merge... | in repo |
//! | `git.branch` | Create branch... | in repo |
//! | `git.settings` | Repository settings... | in repo |
//! | `git.clone` | Git Clone here... | outside a repo, background only |
//! | `git.init` | Git Create repository here... | outside a repo, background only |

#![allow(dead_code)] // each id is consumed by one dialog feature

use turtlegit_core::actions::ActionId;

pub const COMMIT: ActionId = ActionId("git.commit");
pub const DIFF: ActionId = ActionId("git.diff");
pub const LOG: ActionId = ActionId("git.log");
pub const PULL: ActionId = ActionId("git.pull");
pub const PUSH: ActionId = ActionId("git.push");
pub const FETCH: ActionId = ActionId("git.fetch");
pub const SWITCH: ActionId = ActionId("git.switch");
pub const MERGE: ActionId = ActionId("git.merge");
pub const REVERT: ActionId = ActionId("git.revert");
pub const BRANCH: ActionId = ActionId("git.branch");
pub const SETTINGS: ActionId = ActionId("git.settings");
pub const CLONE: ActionId = ActionId("git.clone");
pub const INIT: ActionId = ActionId("git.init");

/// Every id above (handy for tests and "is everything wired?" checks).
pub const ALL: [ActionId; 13] = [
    COMMIT, DIFF, LOG, PULL, PUSH, FETCH, SWITCH, MERGE, REVERT, BRANCH, SETTINGS, CLONE, INIT,
];
