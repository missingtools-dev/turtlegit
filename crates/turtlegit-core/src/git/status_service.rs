//! [`GitStatusService`]: the cached, background-refreshed implementation of the
//! frozen [`StatusProvider`] contract used by the file panes.
//!
//! # How it works
//! * Reads (`status_of`, `branch_of`, `summary`) only touch an in-memory
//!   snapshot behind an `RwLock`; they never run git. The first read below a
//!   not-yet-known directory does a few `stat` calls to find the `.git` entry
//!   (no process is spawned) and schedules the first refresh in the background.
//! * Refreshes run `git status --porcelain=v2 --branch -z` on the shared
//!   [`TaskRunner`], per repository, and replace the snapshot atomically. At most
//!   one refresh per repository runs at a time; requests that arrive while one
//!   is running cause exactly one follow-up run.
//! * [`GitStatusService::request_refresh`] is debounced (default 300 ms: bursts
//!   of file-system events collapse into one run); [`GitStatusService::refresh`]
//!   is the manual, immediate variant. The debounce wait occupies a worker of
//!   the runner, so give the runner at least two workers.
//! * Interested parties register [`GitStatusService::on_refreshed`]; the callback
//!   runs on a worker thread after the snapshot was replaced (forward to the UI
//!   event loop yourself).
//!
//! # Semantics
//! * Directory status is the worst status of anything *below* it:
//!   conflicted > (modified/added/deleted/renamed, reported as `Modified`) >
//!   untracked. `Ignored` does not propagate upwards; a directory is `Ignored`
//!   only when git reports the directory itself as ignored, and everything below
//!   such a directory is `Ignored` too. Paths in a repository without any change
//!   are `Unmodified`; paths outside a repository (and inside `.git`) are `None`.
//! * Nested repositories/submodules are separate snapshots; the innermost known
//!   repository wins. Call [`GitStatusService::ensure`] when a pane navigates
//!   into a directory so nested repositories are discovered.
//!
//! # Limits on huge repositories
//! * `StatusConfig::max_entries` (default 200 000) caps the entries kept per
//!   repository; beyond it the snapshot is flagged `truncated` (see
//!   [`RepoSummary::truncated`]) and later paths simply show as `Unmodified`.
//! * Ignored directories are requested collapsed (`--ignored=matching`), so
//!   `node_modules`/`target` cost one entry each.
//! * If a refresh takes longer than `slow_threshold` (default 3 s) or was
//!   truncated, that repository is switched to `--untracked-files=normal`
//!   (untracked directories collapsed) for subsequent refreshes.
//! * The process output is read fully into memory by [`GitService`]; the cap
//!   bounds the parsed snapshot, not that transient buffer.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use super::parse_status::{
    parse_limited, status_command, BranchHeader, EntryKind, IgnoredMode, StatusOptions,
    UntrackedMode,
};
use super::repo::find_root_fs;
use super::status::{FileStatus, StatusProvider};
use super::{GitCommand, GitService};
use crate::tasks::{TaskContext, TaskRunner};

#[derive(Debug, Clone)]
pub struct StatusConfig {
    /// Quiet period of [`GitStatusService::request_refresh`].
    pub debounce: Duration,
    pub max_entries: usize,
    pub slow_threshold: Duration,
    /// Report ignored files/directories (`--ignored=matching`).
    pub include_ignored: bool,
    /// Extra environment for the git processes (tests use it for hermetic runs).
    pub extra_env: Vec<(OsString, OsString)>,
}

impl Default for StatusConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(300),
            max_entries: 200_000,
            slow_threshold: Duration::from_secs(3),
            include_ignored: true,
            extra_env: Vec::new(),
        }
    }
}

/// Cheap summary of the cached state of one repository.
#[derive(Debug, Clone)]
pub struct RepoSummary {
    pub root: PathBuf,
    pub branch: BranchHeader,
    /// Entries with staged or unstaged changes (excluding conflicts).
    pub changed: usize,
    pub untracked: usize,
    pub conflicted: usize,
    pub truncated: bool,
    pub refreshed_at: Instant,
}

/// Called (on a worker thread) with the repository root after each refresh.
pub type RefreshCallback = Arc<dyn Fn(&Path) + Send + Sync>;

struct Snapshot {
    summary: RepoSummary,
    files: HashMap<PathBuf, FileStatus>,
    /// Aggregated "worst status below" per directory (relative path, `""` = root).
    dirs: HashMap<PathBuf, FileStatus>,
    /// Collapsed `dir/` entries reported by git (untracked or ignored directories).
    marked_dirs: HashMap<PathBuf, FileStatus>,
}

fn rank(s: FileStatus) -> u8 {
    match s {
        FileStatus::Conflicted => 3,
        FileStatus::Modified | FileStatus::Added | FileStatus::Deleted | FileStatus::Renamed => 2,
        FileStatus::Untracked => 1,
        FileStatus::Ignored | FileStatus::Unmodified => 0,
    }
}

fn bubble(s: FileStatus) -> Option<FileStatus> {
    match rank(s) {
        3 => Some(FileStatus::Conflicted),
        2 => Some(FileStatus::Modified),
        1 => Some(FileStatus::Untracked),
        _ => None,
    }
}

/// Build the lookup tables from parsed porcelain output.
fn build_snapshot(root: &Path, parsed: super::parse_status::ParsedStatus) -> Snapshot {
    let mut files = HashMap::new();
    let mut dirs: HashMap<PathBuf, FileStatus> = HashMap::new();
    let mut marked = HashMap::new();
    let (mut changed, mut untracked, mut conflicted) = (0, 0, 0);
    for e in &parsed.entries {
        let status = e.file_status();
        match e.kind {
            EntryKind::Unmerged => conflicted += 1,
            EntryKind::Untracked => untracked += 1,
            EntryKind::Changed => changed += 1,
            EntryKind::Ignored => {}
        }
        let path = e.clean_path().to_path_buf();
        if e.is_dir_marker() {
            marked.insert(path.clone(), status);
        } else {
            files.insert(path.clone(), status);
        }
        if let Some(b) = bubble(status) {
            for anc in path.ancestors().skip(1) {
                let slot = dirs.entry(anc.to_path_buf()).or_insert(b);
                if rank(b) > rank(*slot) {
                    *slot = b;
                }
            }
        }
    }
    Snapshot {
        summary: RepoSummary {
            root: root.to_path_buf(),
            branch: parsed.branch,
            changed,
            untracked,
            conflicted,
            truncated: parsed.truncated,
            refreshed_at: Instant::now(),
        },
        files,
        dirs,
        marked_dirs: marked,
    }
}

impl Snapshot {
    fn status_of(&self, rel: &Path) -> Option<FileStatus> {
        if rel
            .components()
            .next()
            .is_some_and(|c| c.as_os_str() == ".git")
        {
            return None;
        }
        if rel.as_os_str().is_empty() {
            return Some(
                self.dirs
                    .get(rel)
                    .copied()
                    .unwrap_or(FileStatus::Unmodified),
            );
        }
        // Inside (or exactly at) an untracked/ignored directory reported collapsed.
        if !self.marked_dirs.is_empty() {
            for anc in rel.ancestors().filter(|a| !a.as_os_str().is_empty()) {
                if let Some(s) = self.marked_dirs.get(anc) {
                    return Some(*s);
                }
            }
        }
        Some(
            self.files
                .get(rel)
                .or_else(|| self.dirs.get(rel))
                .copied()
                .unwrap_or(FileStatus::Unmodified),
        )
    }
}

struct Pending {
    gen: u64,
    dirty: bool,
    immediate: bool,
}

struct Inner {
    git: GitService,
    runner: Arc<TaskRunner>,
    cfg: StatusConfig,
    snapshots: RwLock<HashMap<PathBuf, Arc<Snapshot>>>,
    /// Directory -> repository root found by the file-system search (negative results too).
    scanned: Mutex<HashMap<PathBuf, Option<PathBuf>>>,
    pending: Mutex<HashMap<PathBuf, Pending>>,
    degraded: Mutex<HashSet<PathBuf>>,
    listeners: Mutex<Vec<RefreshCallback>>,
    next_gen: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// See the [module docs](self). Cheap to clone (shared state).
#[derive(Clone)]
pub struct GitStatusService {
    inner: Arc<Inner>,
}

impl GitStatusService {
    pub fn new(runner: Arc<TaskRunner>) -> Self {
        Self::with_config(runner, GitService::new(), StatusConfig::default())
    }

    pub fn with_config(runner: Arc<TaskRunner>, git: GitService, cfg: StatusConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                git,
                runner,
                cfg,
                snapshots: RwLock::new(HashMap::new()),
                scanned: Mutex::new(HashMap::new()),
                pending: Mutex::new(HashMap::new()),
                degraded: Mutex::new(HashSet::new()),
                listeners: Mutex::new(Vec::new()),
                next_gen: AtomicU64::new(1),
            }),
        }
    }

    /// Register a callback invoked after every completed refresh.
    pub fn on_refreshed(&self, cb: impl Fn(&Path) + Send + Sync + 'static) {
        lock(&self.inner.listeners).push(Arc::new(cb));
    }

    /// Make sure the repository containing directory `dir` is known and has been
    /// (or is being) loaded. Call when a pane navigates. Returns the repository
    /// root if `dir` is inside one. Does not run git on the calling thread.
    pub fn ensure(&self, dir: &Path) -> Option<PathBuf> {
        let root = self.discover(dir)?;
        if !self.has_snapshot(&root) {
            Inner::schedule(&self.inner, root.clone(), Duration::ZERO);
        }
        Some(root)
    }

    /// Manual refresh: re-read the status of the repository containing `dir` as
    /// soon as possible. Returns false if `dir` is not inside a repository.
    /// Also forgets cached "not a repository" answers, so a fresh `git init` is noticed.
    pub fn refresh(&self, dir: &Path) -> bool {
        lock(&self.inner.scanned).clear();
        match self.discover(dir) {
            Some(root) => {
                Inner::schedule(&self.inner, root, Duration::ZERO);
                true
            }
            None => false,
        }
    }

    /// Debounced refresh for file-system change notifications.
    pub fn request_refresh(&self, dir: &Path) -> bool {
        match self.discover(dir) {
            Some(root) => {
                Inner::schedule(&self.inner, root, self.inner.cfg.debounce);
                true
            }
            None => false,
        }
    }

    /// Drop the cached state of the repository containing `dir`.
    pub fn forget(&self, dir: &Path) {
        if let Some(root) = self.discover(dir) {
            self.inner
                .snapshots
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&root);
        }
    }

    /// Cached summary (branch, change counts) of the repository containing `dir`.
    pub fn summary(&self, dir: &Path) -> Option<RepoSummary> {
        self.snapshot_for(dir).map(|(s, _)| s.summary.clone())
    }

    /// Root of the (known) repository containing `path`.
    pub fn root_of(&self, path: &Path) -> Option<PathBuf> {
        self.snapshot_for(path).map(|(s, _)| s.summary.root.clone())
    }

    fn has_snapshot(&self, root: &Path) -> bool {
        self.inner
            .snapshots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(root)
    }

    /// File-system search for the repository root of `path` (cached per directory).
    fn discover(&self, path: &Path) -> Option<PathBuf> {
        let dir = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent()?.to_path_buf()
        };
        if let Some(r) = lock(&self.inner.scanned).get(&dir) {
            return r.clone();
        }
        let root = find_root_fs(&dir);
        lock(&self.inner.scanned).insert(dir, root.clone());
        root
    }

    /// Innermost cached snapshot containing `path`; otherwise discover + schedule.
    fn snapshot_for(&self, path: &Path) -> Option<(Arc<Snapshot>, PathBuf)> {
        {
            let snaps = self
                .inner
                .snapshots
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if !snaps.is_empty() {
                for anc in path.ancestors() {
                    if let Some(s) = snaps.get(anc) {
                        return Some((Arc::clone(s), anc.to_path_buf()));
                    }
                }
            }
        }
        let root = self.discover(path)?;
        Inner::schedule(&self.inner, root, Duration::ZERO);
        None
    }
}

impl Inner {
    fn schedule(this: &Arc<Self>, root: PathBuf, delay: Duration) {
        let gen = this.next_gen.fetch_add(1, Ordering::Relaxed);
        {
            let mut p = lock(&this.pending);
            if let Some(e) = p.get_mut(&root) {
                // A run is queued or running: fold this request into it.
                e.dirty = true;
                e.immediate |= delay.is_zero();
                return;
            }
            p.insert(
                root.clone(),
                Pending {
                    gen,
                    dirty: false,
                    immediate: delay.is_zero(),
                },
            );
        }
        let job_inner = Arc::clone(this);
        let done_inner = Arc::clone(this);
        let (job_root, done_root) = (root.clone(), root);
        this.runner.spawn(
            "git-status",
            move |ctx| job_inner.refresh_loop(&job_root, delay, ctx),
            move |_| {
                // Also covers panics and cancellation before start: never leave a stale entry.
                let mut p = lock(&done_inner.pending);
                if p.get(&done_root).is_some_and(|e| e.gen == gen) {
                    p.remove(&done_root);
                }
            },
        );
    }

    fn refresh_loop(&self, root: &Path, delay: Duration, ctx: &TaskContext) {
        let deadline = Instant::now() + delay;
        while !ctx.is_cancelled() && Instant::now() < deadline {
            if lock(&self.pending).get(root).is_none_or(|p| p.immediate) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        loop {
            if let Some(p) = lock(&self.pending).get_mut(root) {
                p.dirty = false;
                p.immediate = false;
            }
            self.refresh_once(root, ctx);
            let mut p = lock(&self.pending);
            match p.get(root) {
                Some(e) if e.dirty && !ctx.is_cancelled() => continue,
                _ => {
                    p.remove(root);
                    return;
                }
            }
        }
    }

    fn refresh_once(&self, root: &Path, ctx: &TaskContext) {
        let degraded = lock(&self.degraded).contains(root);
        let opts = StatusOptions {
            untracked: if degraded {
                UntrackedMode::Normal
            } else {
                UntrackedMode::All
            },
            ignored: if self.cfg.include_ignored {
                IgnoredMode::Matching
            } else {
                IgnoredMode::No
            },
        };
        let mut cmd = status_command(root, &opts);
        cmd.env.extend(self.cfg.extra_env.iter().cloned());
        let started = Instant::now();
        match self.git.run(&cmd, Some(ctx)) {
            Ok(out) if out.success() => match parse_limited(&out.stdout, self.cfg.max_entries) {
                Ok(mut parsed) => {
                    if parsed.branch.detached {
                        let mut d =
                            GitCommand::new(["describe", "--tags", "--exact-match", "HEAD"])
                                .cwd(root);
                        d.env.extend(self.cfg.extra_env.iter().cloned());
                        parsed.branch.tag = self
                            .git
                            .run(&d, Some(ctx))
                            .ok()
                            .filter(|o| o.success())
                            .and_then(|o| {
                                o.stdout_str().lines().next().map(|l| l.trim().to_string())
                            })
                            .filter(|t| !t.is_empty());
                    }
                    if parsed.truncated || started.elapsed() > self.cfg.slow_threshold {
                        lock(&self.degraded).insert(root.to_path_buf());
                    }
                    let snap = Arc::new(build_snapshot(root, parsed));
                    self.snapshots
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(root.to_path_buf(), snap);
                }
                Err(e) => {
                    tracing::warn!(root = %root.display(), error = %e, "unparsable git status");
                    return;
                }
            },
            Ok(out) => {
                tracing::warn!(root = %root.display(), stderr = %out.stderr_str().trim(), "git status failed");
                if !root.join(".git").exists() {
                    // Repository vanished: drop the stale state.
                    self.snapshots
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(root);
                    lock(&self.scanned).clear();
                } else {
                    return;
                }
            }
            Err(e) => {
                tracing::debug!(root = %root.display(), error = %e, "git status not completed");
                return;
            }
        }
        let cbs: Vec<RefreshCallback> = lock(&self.listeners).clone();
        for cb in cbs {
            cb(root);
        }
    }
}

impl StatusProvider for GitStatusService {
    fn status_of(&self, path: &Path) -> Option<FileStatus> {
        let (snap, root) = self.snapshot_for(path)?;
        snap.status_of(path.strip_prefix(&root).ok()?)
    }

    fn branch_of(&self, dir: &Path) -> Option<String> {
        self.snapshot_for(dir)
            .and_then(|(s, _)| s.summary.branch.display_name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::{hermetic_env, TestRepo};
    use std::sync::mpsc::{channel, Receiver};

    const WAIT: Duration = Duration::from_secs(20);

    fn service(
        r: &TestRepo,
        cfg: impl FnOnce(&mut StatusConfig),
    ) -> (GitStatusService, Receiver<PathBuf>) {
        let mut c = StatusConfig {
            debounce: Duration::from_millis(80),
            extra_env: hermetic_env(&r.home()),
            ..Default::default()
        };
        cfg(&mut c);
        let svc = GitStatusService::with_config(Arc::new(TaskRunner::new(2)), GitService::new(), c);
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        svc.on_refreshed(move |p| {
            let _ = lock(&tx).send(p.to_path_buf());
        });
        (svc, rx)
    }

    /// Refresh and wait until the snapshot reflecting the current disk state exists.
    fn refresh_wait(svc: &GitStatusService, rx: &Receiver<PathBuf>, dir: &Path) {
        while rx.try_recv().is_ok() {}
        assert!(svc.refresh(dir));
        rx.recv_timeout(WAIT).expect("refresh callback");
    }

    #[test]
    fn dir_status_and_overlay_rules() {
        let r = TestRepo::new();
        r.write("clean.txt", "c\n");
        r.write("mod/a.txt", "a\n");
        r.write("mod/deep/b.txt", "b\n");
        r.write("del.txt", "d\n");
        r.write("conf.txt", "base\n");
        r.write(".gitignore", "*.o\nout/\n");
        r.commit_all("init");
        r.git(&["checkout", "-q", "-b", "side"]);
        r.write("conf.txt", "side\n");
        r.commit_all("side");
        r.git(&["checkout", "-q", "main"]);
        r.write("conf.txt", "main\n");
        r.commit_all("main");
        assert!(!r.git_ok(&["merge", "side"]));

        r.write("mod/deep/b.txt", "changed\n");
        std::fs::remove_file(r.path().join("del.txt")).unwrap();
        r.write("untracked dir/new file.txt", "u\n");
        r.write("junk.o", "");
        r.write("out/gen/x.bin", "");
        r.write("ünï\ncode.txt", "u\n");

        let (svc, rx) = service(&r, |_| {});
        // Before any refresh: lookup triggers background discovery and returns None.
        assert_eq!(svc.status_of(&r.path().join("clean.txt")), None);
        rx.recv_timeout(WAIT).unwrap();

        let p = |s: &str| r.path().join(s);
        assert_eq!(svc.status_of(&p("clean.txt")), Some(FileStatus::Unmodified));
        assert_eq!(svc.status_of(&p("mod/a.txt")), Some(FileStatus::Unmodified));
        assert_eq!(
            svc.status_of(&p("mod/deep/b.txt")),
            Some(FileStatus::Modified)
        );
        assert_eq!(svc.status_of(&p("mod/deep")), Some(FileStatus::Modified));
        assert_eq!(svc.status_of(&p("mod")), Some(FileStatus::Modified));
        assert_eq!(svc.status_of(&p("del.txt")), Some(FileStatus::Deleted));
        assert_eq!(svc.status_of(&p("conf.txt")), Some(FileStatus::Conflicted));
        assert_eq!(
            svc.status_of(&p("untracked dir")),
            Some(FileStatus::Untracked)
        );
        assert_eq!(
            svc.status_of(&p("untracked dir/new file.txt")),
            Some(FileStatus::Untracked)
        );
        assert_eq!(
            svc.status_of(&p("ünï\ncode.txt")),
            Some(FileStatus::Untracked)
        );
        assert_eq!(svc.status_of(&p("junk.o")), Some(FileStatus::Ignored));
        assert_eq!(svc.status_of(&p("out")), Some(FileStatus::Ignored));
        assert_eq!(svc.status_of(&p("out/gen")), Some(FileStatus::Ignored));
        assert_eq!(
            svc.status_of(&p("out/gen/x.bin")),
            Some(FileStatus::Ignored)
        );
        // Root: conflicted outranks everything below.
        assert_eq!(svc.status_of(r.path()), Some(FileStatus::Conflicted));
        assert_eq!(svc.status_of(&p(".git")), None);
        assert_eq!(svc.status_of(&p(".git/HEAD")), None);
        assert_eq!(svc.branch_of(r.path()).as_deref(), Some("main"));
        assert_eq!(svc.branch_of(&p("mod/deep")).as_deref(), Some("main"));
        assert_eq!(svc.root_of(&p("mod/a.txt")).as_deref(), Some(r.path()));

        let s = svc.summary(r.path()).unwrap();
        assert_eq!(s.conflicted, 1);
        assert!(s.changed >= 2);
        assert!(s.untracked >= 2);
        assert!(!s.truncated);

        // Outside any repository.
        let outside = crate::git::testutil::unique_dir("outside");
        assert_eq!(svc.status_of(&outside), None);
        assert_eq!(svc.branch_of(&outside), None);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn manual_refresh_picks_up_changes_and_branch() {
        let r = TestRepo::new();
        r.write("f.txt", "1\n");
        let c1 = r.commit_all("one");
        let (svc, rx) = service(&r, |_| {});
        refresh_wait(&svc, &rx, r.path());
        let f = r.path().join("f.txt");
        assert_eq!(svc.status_of(&f), Some(FileStatus::Unmodified));

        r.write("f.txt", "2\n");
        // Cached: not yet visible.
        assert_eq!(svc.status_of(&f), Some(FileStatus::Unmodified));
        refresh_wait(&svc, &rx, r.path());
        assert_eq!(svc.status_of(&f), Some(FileStatus::Modified));
        assert_eq!(svc.status_of(r.path()), Some(FileStatus::Modified));

        r.git(&["add", "f.txt"]);
        r.git(&["checkout", "-q", "--detach", &c1]);
        refresh_wait(&svc, &rx, r.path());
        assert_eq!(svc.branch_of(r.path()).as_deref(), Some(&c1[..7]));
        assert_eq!(svc.status_of(&f), Some(FileStatus::Modified));
    }

    #[test]
    fn new_untracked_directory_and_renames() {
        let r = TestRepo::new();
        r.write(
            "old.txt",
            "some content that is long enough\nfor rename detection\nok\n",
        );
        r.commit_all("one");
        r.git(&["mv", "old.txt", "new.txt"]);
        let (svc, rx) = service(&r, |_| {});
        refresh_wait(&svc, &rx, r.path());
        assert_eq!(
            svc.status_of(&r.path().join("new.txt")),
            Some(FileStatus::Renamed)
        );
    }

    #[test]
    fn debounced_requests_coalesce() {
        let r = TestRepo::new();
        r.write("f.txt", "1\n");
        r.commit_all("one");
        // Wide debounce window: on a loaded machine 30 spaced requests can take a while,
        // and each gap longer than the window would legitimately start a new run.
        let (svc, rx) = service(&r, |c| c.debounce = Duration::from_millis(1500));
        refresh_wait(&svc, &rx, r.path());
        while rx.try_recv().is_ok() {}
        for _ in 0..30 {
            assert!(svc.request_refresh(r.path()));
            std::thread::sleep(Duration::from_millis(5));
        }
        rx.recv_timeout(WAIT).unwrap();
        // 30 requests collapse into a few runs: one debounced run, plus at most one follow-up
        // for a request that was folded into a still-finishing earlier run.
        std::thread::sleep(Duration::from_millis(2200));
        let mut extra = 0;
        while rx.try_recv().is_ok() {
            extra += 1;
        }
        assert!(extra <= 2, "{extra} extra refreshes");
    }

    #[test]
    fn manual_refresh_cuts_the_debounce_short() {
        let r = TestRepo::new();
        r.write("f.txt", "1\n");
        r.commit_all("one");
        let (svc, rx) = service(&r, |c| c.debounce = Duration::from_secs(30));
        refresh_wait(&svc, &rx, r.path());
        while rx.try_recv().is_ok() {}
        svc.request_refresh(r.path());
        std::thread::sleep(Duration::from_millis(50));
        let t = Instant::now();
        svc.refresh(r.path());
        rx.recv_timeout(WAIT).unwrap();
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn limits_truncate_and_degrade() {
        let r = TestRepo::new();
        r.write("tracked", "t\n");
        r.commit_all("one");
        for i in 0..10 {
            r.write(&format!("many/f{i}.txt"), "x");
        }
        let (svc, rx) = service(&r, |c| c.max_entries = 3);
        refresh_wait(&svc, &rx, r.path());
        let s = svc.summary(r.path()).unwrap();
        assert!(s.truncated);
        assert!(s.untracked <= 3);
        // The degraded (collapsed untracked) mode keeps the directory visible on the next refresh.
        refresh_wait(&svc, &rx, r.path());
        let s = svc.summary(r.path()).unwrap();
        assert!(!s.truncated);
        assert_eq!(
            svc.status_of(&r.path().join("many")),
            Some(FileStatus::Untracked)
        );
        assert_eq!(
            svc.status_of(&r.path().join("many/f9.txt")),
            Some(FileStatus::Untracked)
        );
    }

    #[test]
    fn nested_repositories_use_their_own_snapshot() {
        let outer = TestRepo::new();
        outer.write("o.txt", "o\n");
        outer.commit_all("outer");
        let inner = outer.path().join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        outer.git_in(&inner, &["init", "-q", "-b", "innerbranch"]);
        std::fs::write(inner.join("i.txt"), "i").unwrap();

        let (svc, rx) = service(&outer, |_| {});
        refresh_wait(&svc, &rx, outer.path());
        // Outer sees the nested repo as untracked.
        assert_eq!(
            svc.status_of(&inner.join("i.txt")),
            Some(FileStatus::Untracked)
        );
        svc.ensure(&inner).unwrap();
        rx.recv_timeout(WAIT).unwrap();
        assert_eq!(
            svc.status_of(&inner.join("i.txt")),
            Some(FileStatus::Untracked)
        );
        assert_eq!(svc.branch_of(&inner).as_deref(), Some("innerbranch"));
        assert_eq!(svc.branch_of(outer.path()).as_deref(), Some("main"));
    }

    #[test]
    fn refresh_of_non_repo_returns_false() {
        let r = TestRepo::new();
        let (svc, _rx) = service(&r, |_| {});
        let d = crate::git::testutil::unique_dir("plain");
        assert!(!svc.refresh(&d));
        assert!(!svc.request_refresh(&d.join("nofile")));
        assert!(svc.ensure(&d).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn snapshot_unit_rules() {
        use crate::git::parse_status::parse;
        let oid = "1".repeat(40);
        let s = format!(
            "# branch.head main\0? a/b/c.txt\0! gen/\0! x.o\0u UU N... 100644 100644 100644 100644 {oid} {oid} {oid} a/conf\0"
        );
        let snap = build_snapshot(Path::new("/r"), parse(s.as_bytes()).unwrap());
        assert_eq!(
            snap.status_of(Path::new("a/b")),
            Some(FileStatus::Untracked)
        );
        assert_eq!(snap.status_of(Path::new("a")), Some(FileStatus::Conflicted));
        assert_eq!(snap.status_of(Path::new("")), Some(FileStatus::Conflicted));
        assert_eq!(
            snap.status_of(Path::new("gen/deep/file")),
            Some(FileStatus::Ignored)
        );
        assert_eq!(snap.status_of(Path::new("x.o")), Some(FileStatus::Ignored));
        // Ignored things do not colour their parents.
        assert_eq!(
            snap.status_of(Path::new("other")),
            Some(FileStatus::Unmodified)
        );
        assert_eq!(snap.status_of(Path::new(".git/config")), None);
    }
}
