//! Git context-menu skeleton (step 2.3): the `TurtleGIT` submenu inside repositories, and
//! `Git Clone here...` / `Git Create repository here...` outside of them.
//!
//! Provider name `git`, priority 50. It only *references* the action ids from
//! `git_actions.rs`; the dialogs register the handlers. An entry whose action is not
//! registered is disabled by the UI, so this skeleton can ship before the dialogs exist.
//!
//! Inside a repository the first level has Git Pull, Git Push, Git Commit -> "<branch>" and Git
//! Switch/Checkout, followed by the `TurtleGIT` submenu with everything.
//!
//! Which entries (see the table in `git_actions.rs`):
//! * inside a repository, both targets: Commit, Log, Pull, Push, Fetch, Switch/Checkout,
//!   Merge, Create branch, Repository settings; Selection additionally: Diff, Revert.
//! * outside a repository: Clone here, Create repository here; on the background, or with the
//!   cursor on a folder and nothing marked (they then act on that folder).
//!
//! Speed: the provider is asked on every right click, so it never spawns git. The repository
//! is found by walking up looking for `.git` (`repo::find_root_fs`) and the answer is cached
//! per directory for a short time ([`CACHE_TTL`]); bare repositories are not detected here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use turtlegit_core::actions::{ActionContext, ActionRegistry};
use turtlegit_core::git::repo;
use turtlegit_core::menu::{
    ContextMenuProvider, ContextMenuRegistry, MenuContext, MenuEntry, MenuTarget,
};

use super::git_actions as ids;
use super::git_common::context_dir;
use crate::app::AppHandle;

pub const PRIORITY: i32 = 50;
/// How long a "is this directory in a repository" answer is reused.
pub const CACHE_TTL: Duration = Duration::from_secs(2);
const CACHE_MAX: usize = 64;

pub fn register(app: &AppHandle, _actions: &mut ActionRegistry, menus: &mut ContextMenuRegistry) {
    // The current branch comes from the cached status snapshot, so the menu never runs git.
    let status = app.git_status().clone();
    menus.add(Box::new(GitMenuProvider::new().with_branch_source(
        move |dir| {
            use turtlegit_core::git::status::StatusProvider;
            status.branch_of(dir)
        },
    )));
}

/// Looks up the current branch name of the repository containing a directory.
type BranchSource = Box<dyn Fn(&Path) -> Option<String> + Send + Sync>;

pub struct GitMenuProvider {
    ttl: Duration,
    branch: Option<BranchSource>,
    cache: Mutex<HashMap<PathBuf, (Instant, Option<PathBuf>)>>,
}

impl Default for GitMenuProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl GitMenuProvider {
    pub fn new() -> Self {
        Self::with_ttl(CACHE_TTL)
    }

    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            branch: None,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Use `f` to put the current branch name into the Commit entry's label.
    pub fn with_branch_source(
        mut self,
        f: impl Fn(&Path) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.branch = Some(Box::new(f));
        self
    }

    /// Working-tree root containing `dir` (cached, stat-only).
    pub fn root_of(&self, dir: &Path) -> Option<PathBuf> {
        let now = Instant::now();
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, root)) = cache.get(dir) {
            if now.duration_since(*at) < self.ttl {
                return root.clone();
            }
        }
        let root = repo::find_root_fs(dir);
        if cache.len() >= CACHE_MAX {
            cache.retain(|_, (at, _)| now.duration_since(*at) < self.ttl);
            if cache.len() >= CACHE_MAX {
                cache.clear();
            }
        }
        cache.insert(dir.to_path_buf(), (now, root.clone()));
        root
    }
}

impl ContextMenuProvider for GitMenuProvider {
    fn name(&self) -> &str {
        "git"
    }

    fn priority(&self) -> i32 {
        PRIORITY
    }

    fn entries(&self, ctx: &MenuContext) -> Vec<MenuEntry> {
        let dir = context_dir(&ctx.action);
        let selection = ctx.target == MenuTarget::Selection;
        if self.root_of(&dir).is_some() {
            let branch = self.branch.as_ref().and_then(|f| f(&dir));
            repo_menu(selection, branch.as_deref())
        } else if !selection || selected_folder(&ctx.action) {
            vec![
                MenuEntry::item("Git Clone here...", ids::CLONE),
                MenuEntry::item("Git Create repository here...", ids::INIT),
            ]
        } else {
            Vec::new()
        }
    }
}

/// True when the only selection is the cursor on a folder directly inside the pane folder (nothing
/// marked): outside a repository the Clone / Create repository entries then act on that folder,
/// as if it had been entered.
fn selected_folder(ctx: &ActionContext) -> bool {
    ctx.marked.is_empty()
        && ctx
            .cursor
            .as_ref()
            .is_some_and(|c| c.is_dir() && c.parent() == Some(ctx.cwd.as_path()))
}

/// Label of the quick Commit entry: `Git Commit -> "main"` (plain when the branch is unknown).
fn commit_label(branch: Option<&str>) -> String {
    match branch.filter(|b| !b.is_empty()) {
        Some(b) => format!("Git Commit -> \"{b}\""),
        None => "Git Commit...".to_string(),
    }
}

fn repo_menu(selection: bool, branch: Option<&str>) -> Vec<MenuEntry> {
    let mut e = vec![MenuEntry::item("Commit...", ids::COMMIT)];
    if selection {
        e.push(MenuEntry::item("Diff", ids::DIFF));
    }
    e.push(MenuEntry::item("Show log", ids::LOG));
    e.push(MenuEntry::item(
        "Revision graph",
        super::git_revgraph::REVGRAPH,
    ));
    if selection {
        e.push(MenuEntry::item("Revert...", ids::REVERT));
    }
    e.extend([
        MenuEntry::Separator,
        MenuEntry::item("Pull...", ids::PULL),
        MenuEntry::item("Push...", ids::PUSH),
        MenuEntry::item("Fetch...", ids::FETCH),
        MenuEntry::Separator,
        MenuEntry::item("Switch/Checkout...", ids::SWITCH),
        MenuEntry::item("Merge...", ids::MERGE),
        MenuEntry::item("Create branch...", ids::BRANCH),
        MenuEntry::Separator,
        MenuEntry::item("Stash changes...", super::git_stash::STASH),
        MenuEntry::item("Stash list...", super::git_stash::STASH_LIST),
        MenuEntry::Separator,
        MenuEntry::item("Apply patch(es)...", super::git_am::AM),
        MenuEntry::Separator,
        // conflicts and the operation in progress (git_conflicts.rs)
        MenuEntry::item("Resolve conflicts...", super::git_conflicts::CONFLICTS),
        MenuEntry::item("Continue operation", super::git_conflicts::CONTINUE),
        MenuEntry::item("Abort operation...", super::git_conflicts::ABORT),
        MenuEntry::Separator,
        MenuEntry::item("Repository settings...", ids::SETTINGS),
    ]);
    // The most common commands sit on the first level; everything else is in the submenu.
    vec![
        MenuEntry::item("Git Pull...", ids::PULL),
        MenuEntry::item("Git Push...", ids::PUSH),
        MenuEntry::item(commit_label(branch), ids::COMMIT),
        MenuEntry::item("Git Switch/Checkout...", ids::SWITCH),
        MenuEntry::submenu("TurtleGIT", e),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use turtlegit_core::actions::{ActionContext, ActionId};

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("tg-gitmenu-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Tmp(p.canonicalize().unwrap())
        }
        fn repo(&self) -> PathBuf {
            let r = self.0.join("repo");
            std::fs::create_dir_all(r.join("sub")).unwrap();
            let ok = Command::new("git")
                .args(["init", "-q"])
                .arg(&r)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap()
                .success();
            assert!(ok);
            r
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ctx(cwd: &Path, cursor: Option<PathBuf>, target: MenuTarget) -> MenuContext {
        MenuContext {
            action: ActionContext {
                cwd: cwd.to_path_buf(),
                cursor,
                ..Default::default()
            },
            target,
        }
    }

    fn submenu_ids(entries: &[MenuEntry]) -> Vec<ActionId> {
        let Some(MenuEntry::Submenu { label, entries }) = entries.last() else {
            panic!("expected the submenu last, got {entries:?}");
        };
        assert_eq!(label, "TurtleGIT");
        entries
            .iter()
            .filter_map(|e| match e {
                MenuEntry::Item {
                    action, enabled, ..
                } => {
                    assert!(enabled);
                    Some(*action)
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn quick_entries_come_first_with_the_branch_name() {
        let t = Tmp::new("quick");
        let repo = t.repo();
        let p = GitMenuProvider::new().with_branch_source(|_| Some("main".into()));
        let got = p.entries(&ctx(&repo, None, MenuTarget::Background));
        let labels: Vec<_> = got
            .iter()
            .map(|e| match e {
                MenuEntry::Item { label, action, .. } => (label.clone(), Some(*action)),
                MenuEntry::Submenu { label, .. } => (label.clone(), None),
                _ => ("-".into(), None),
            })
            .collect();
        assert_eq!(
            labels,
            [
                ("Git Pull...".to_string(), Some(ids::PULL)),
                ("Git Push...".to_string(), Some(ids::PUSH)),
                ("Git Commit -> \"main\"".to_string(), Some(ids::COMMIT)),
                ("Git Switch/Checkout...".to_string(), Some(ids::SWITCH)),
                ("TurtleGIT".to_string(), None),
            ]
        );
        assert_eq!(commit_label(None), "Git Commit...");
    }

    #[test]
    fn metadata() {
        let p = GitMenuProvider::new();
        assert_eq!((p.name(), p.priority()), ("git", 50));
    }

    #[test]
    fn selection_in_repo_has_diff_and_revert() {
        let t = Tmp::new("sel");
        let repo = t.repo();
        let p = GitMenuProvider::new();
        let got =
            submenu_ids(&p.entries(&ctx(&repo, Some(repo.join("a.txt")), MenuTarget::Selection)));
        assert_eq!(
            got,
            [
                ids::COMMIT,
                ids::DIFF,
                ids::LOG,
                super::super::git_revgraph::REVGRAPH,
                ids::REVERT,
                ids::PULL,
                ids::PUSH,
                ids::FETCH,
                ids::SWITCH,
                ids::MERGE,
                ids::BRANCH,
                super::super::git_stash::STASH,
                super::super::git_stash::STASH_LIST,
                super::super::git_am::AM,
                super::super::git_conflicts::CONFLICTS,
                super::super::git_conflicts::CONTINUE,
                super::super::git_conflicts::ABORT,
                ids::SETTINGS
            ]
        );
    }

    #[test]
    fn background_in_repo_subdir_has_no_diff_or_revert() {
        let t = Tmp::new("bg");
        let repo = t.repo();
        let p = GitMenuProvider::new();
        let got = submenu_ids(&p.entries(&ctx(&repo.join("sub"), None, MenuTarget::Background)));
        assert!(got.contains(&ids::COMMIT) && got.contains(&ids::PULL));
        assert!(!got.contains(&ids::DIFF) && !got.contains(&ids::REVERT));
    }

    #[test]
    fn outside_repo_offers_clone_and_init_on_background_only() {
        let t = Tmp::new("out");
        let p = GitMenuProvider::new();
        let got = p.entries(&ctx(&t.0, None, MenuTarget::Background));
        assert_eq!(
            got,
            [
                MenuEntry::item("Git Clone here...", ids::CLONE),
                MenuEntry::item("Git Create repository here...", ids::INIT)
            ]
        );
        assert!(p
            .entries(&ctx(&t.0, Some(t.0.join("x")), MenuTarget::Selection))
            .is_empty());
    }

    #[test]
    fn outside_repo_cursor_on_a_folder_offers_clone_and_init() {
        let t = Tmp::new("outdir");
        let dir = t.0.join("plain");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(t.0.join("file.txt"), "x").unwrap();
        let p = GitMenuProvider::new();
        let want = [
            MenuEntry::item("Git Clone here...", ids::CLONE),
            MenuEntry::item("Git Create repository here...", ids::INIT),
        ];
        let on_dir = ctx(&t.0, Some(dir.clone()), MenuTarget::Selection);
        assert_eq!(p.entries(&on_dir), want);
        // a file, or a marked group, still gets nothing
        let on_file = ctx(&t.0, Some(t.0.join("file.txt")), MenuTarget::Selection);
        assert!(p.entries(&on_file).is_empty());
        let mut marked = ctx(&t.0, Some(dir.clone()), MenuTarget::Selection);
        marked.action.marked = vec![dir];
        assert!(p.entries(&marked).is_empty());
    }

    #[test]
    fn cursor_on_nested_repo_dir_uses_that_repo() {
        let t = Tmp::new("nested");
        let repo = t.repo();
        let p = GitMenuProvider::new();
        // pane is outside any repo, cursor is a repository directory
        let got = submenu_ids(&p.entries(&ctx(&t.0, Some(repo), MenuTarget::Selection)));
        assert!(got.contains(&ids::COMMIT));
    }

    #[test]
    fn lookup_is_cached_then_refreshed() {
        let t = Tmp::new("cache");
        let p = GitMenuProvider::with_ttl(Duration::from_millis(150));
        let dir = t.0.join("later");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(p.root_of(&dir), None);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        assert_eq!(p.root_of(&dir), None, "still cached");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(p.root_of(&dir), Some(dir.clone()));
    }

    #[test]
    fn entries_reference_known_ids_only() {
        let all: Vec<_> = ids::ALL.to_vec();
        let mut used = submenu_ids(&repo_menu(true, None));
        // the stash entries have their ids in git_stash.rs, not in the shared table
        used.retain(|u| {
            *u != super::super::git_stash::STASH
                && *u != super::super::git_stash::STASH_LIST
                && *u != super::super::git_am::AM
                && *u != super::super::git_revgraph::REVGRAPH
                && *u != super::super::git_conflicts::CONFLICTS
                && *u != super::super::git_conflicts::CONTINUE
                && *u != super::super::git_conflicts::ABORT
        });
        used.extend([ids::CLONE, ids::INIT]);
        assert!(used.iter().all(|u| all.contains(u)));
        assert_eq!(used.len(), all.len());
    }
}
