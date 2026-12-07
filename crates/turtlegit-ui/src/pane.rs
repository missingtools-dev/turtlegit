//! One pane on the UI side: the core [`PaneState`] plus its table adapter.
//! Everything that can be decided without Slint is a plain function here (and
//! unit tested); the Slint-facing orchestration lives in `panes.rs`.

use turtlegit_core::actions::PaneSide;
use turtlegit_core::diskspace::{disk_space, free_text};
use turtlegit_core::fsmodel::SortKey;
use turtlegit_core::git::pane_view::{repo_stamp, statuses_for, RepoBadge, RepoStamp};
use turtlegit_core::git::status_service::GitStatusService;
use turtlegit_core::navigation::{ListStats, PaneState};

use crate::widgets::table::{Align, ColumnConfig, ColumnId, TableModelAdapter};
use crate::{PaneInfo, TableColumn, TableRow};

/// Columns of a pane: sized so all four fit in half of a default-width window
/// (the user can drag the header borders).
pub fn pane_columns() -> Vec<ColumnConfig> {
    vec![
        ColumnConfig {
            id: ColumnId::Name,
            title: "Name",
            width: 192.0,
            align: Align::Left,
        },
        ColumnConfig {
            id: ColumnId::Size,
            title: "Size",
            width: 84.0,
            align: Align::Right,
        },
        ColumnConfig {
            id: ColumnId::Modified,
            title: "Date",
            width: 142.0,
            align: Align::Center,
        },
        ColumnConfig {
            id: ColumnId::Perms,
            title: "Perms",
            width: 84.0,
            align: Align::Left,
        },
    ]
}

/// Sort key behind a column header, if the column is sortable.
pub fn sort_key_for(id: ColumnId) -> Option<SortKey> {
    match id {
        ColumnId::Name => Some(SortKey::Name),
        ColumnId::Ext => Some(SortKey::Extension),
        ColumnId::Size => Some(SortKey::Size),
        ColumnId::Modified => Some(SortKey::Modified),
        ColumnId::Perms => None,
    }
}

/// Index of the column showing the sort arrow (-1 when the key has no column).
pub fn sort_column_index(columns: &[ColumnId], key: SortKey) -> i32 {
    columns
        .iter()
        .position(|c| sort_key_for(*c) == Some(key))
        .map_or(-1, |i| i as i32)
}

/// Size in the footer: `0 b` below 1 KiB, else always one decimal (`57.3 KiB`, `1.4 MiB`),
/// as in Total Commander's status line.
fn footer_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} b");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    // 1023.96 KiB would print as "1024.0 KiB": move up a unit first
    while (v * 10.0).round() / 10.0 >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

/// Footer line, Total Commander style:
/// `24.8 KiB / 57.3 KiB in 1 / 6 file(s), 0 / 2 dir(s)` (marked / total).
pub fn footer_text(st: &ListStats) -> String {
    format!(
        "{} / {} in {} / {} file(s), {} / {} dir(s)",
        footer_size(st.marked_bytes),
        footer_size(st.bytes),
        st.marked_files,
        st.files,
        st.marked_dirs,
        st.dirs
    )
}

/// How long a free-space reading is reused before asking the file system again.
const SPACE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// Parse a `date +%z` style offset (`+0200`, `-0330`) into seconds.
pub fn parse_utc_offset(s: &str) -> Option<i64> {
    let s = s.trim();
    let (sign, digits) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        _ => return None,
    };
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h: i64 = digits[..2].parse().ok()?;
    let m: i64 = digits[2..].parse().ok()?;
    (h < 24 && m < 60).then_some(sign * (h * 3600 + m * 60))
}

/// Local UTC offset in seconds (0 when it cannot be determined). Uses `date`
/// once at start-up, which avoids a time-zone dependency.
pub fn local_utc_offset_secs() -> i64 {
    std::process::Command::new("date")
        .arg("+%z")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| parse_utc_offset(&s))
        .unwrap_or(0)
}

pub struct PaneController {
    pub side: PaneSide,
    pub state: PaneState,
    pub adapter: TableModelAdapter<TableRow, TableColumn>,
    git: Option<GitStatusService>,
    overlays: bool,
    badge: RepoBadge,
    stamp: (Option<std::path::PathBuf>, RepoStamp),
    /// Free-space text for a folder and when it was read.
    space: std::cell::RefCell<Option<(std::path::PathBuf, std::time::Instant, String)>>,
}

impl PaneController {
    pub fn new(side: PaneSide, state: PaneState, utc_offset: i64) -> Self {
        let mut adapter = TableModelAdapter::new(pane_columns());
        adapter.set_utc_offset(utc_offset);
        let mut c = Self {
            side,
            state,
            adapter,
            git: None,
            overlays: true,
            badge: RepoBadge::default(),
            stamp: (None, RepoStamp::default()),
            space: std::cell::RefCell::new(None),
        };
        c.sync();
        c
    }

    /// Make the pane git-aware: rows get status overlays from the cached `git` state.
    pub fn set_git(&mut self, git: GitStatusService, overlays: bool) {
        self.git = Some(git);
        self.overlays = overlays;
        self.apply_git();
    }

    pub fn set_overlays(&mut self, on: bool) {
        self.overlays = on;
        self.apply_git();
    }

    pub fn overlays(&self) -> bool {
        self.overlays
    }

    /// Repository root of the shown directory, as far as the service knows it.
    pub fn git_root(&self) -> Option<&std::path::Path> {
        self.stamp.0.as_deref()
    }

    /// True when the repository state files changed since the last call (commit, checkout,
    /// staging by another program). Cheap: three `stat` calls.
    pub fn repo_changed_outside(&mut self) -> bool {
        let Some(root) = self.stamp.0.clone() else {
            return false;
        };
        let now = repo_stamp(&root);
        let changed = now != self.stamp.1;
        self.stamp.1 = now;
        changed
    }

    /// Rebuild all table rows from the state (after listing/sorting).
    pub fn sync(&mut self) {
        let with_parent = self.state.has_parent();
        // a folder size is shown only while its folder is marked
        let marked: std::collections::HashSet<String> = self
            .state
            .selection
            .marked_keys()
            .into_iter()
            .map(String::from)
            .collect();
        self.state.dir_sizes.retain(|n, _| marked.contains(n));
        self.adapter.sync(
            &self.state.entries,
            &mut self.state.selection,
            with_parent,
            &self.state.dir_sizes,
        );
        self.apply_git();
    }

    /// Re-read the cached git status into the row overlays and the header badge.
    /// Never runs git: the service answers from its cache (first call per repository
    /// schedules a background refresh).
    pub fn apply_git(&mut self) {
        // The helper of an administrator tab does not run git: no badge, no overlays.
        if self.state.is_admin() || self.state.is_archive() {
            self.badge = RepoBadge::default();
            self.stamp = (None, RepoStamp::default());
            self.adapter.set_statuses(&[]);
            return;
        }
        let Some(git) = &self.git else { return };
        let root = git.ensure(&self.state.dir);
        let summary = root.as_ref().and_then(|_| git.summary(&self.state.dir));
        self.badge = summary
            .as_ref()
            .map(RepoBadge::from_summary)
            .unwrap_or_default();
        if self.stamp.0 != root {
            self.stamp = (
                root.clone(),
                root.as_deref().map(repo_stamp).unwrap_or_default(),
            );
        }
        let statuses = if self.overlays {
            statuses_for(
                git,
                &self.state.entries,
                self.state.has_parent(),
                summary.is_some(),
            )
        } else {
            Vec::new()
        };
        self.adapter.set_statuses(&statuses);
    }

    /// Push only cursor/mark changes to the table.
    pub fn sync_flags(&self) {
        self.adapter.refresh_flags(&self.state.selection);
    }

    /// `7.7 GB of 47 GB free` for the file system of the current folder (cached briefly;
    /// empty when it cannot be read).
    fn free_space_text(&self) -> String {
        let dir = &self.state.dir;
        let mut cache = self.space.borrow_mut();
        if let Some((d, at, text)) = cache.as_ref() {
            if d == dir && at.elapsed() < SPACE_TTL {
                return text.clone();
            }
        }
        let text = match self.state.source.session() {
            // a server's free space is not asked for here (the UI thread must never wait on
            // the network)
            _ if self.state.is_remote() || self.state.is_archive() => String::new(),
            Some(s) if s.is_alive() => s
                .disk_space(dir)
                .map(|(free, total)| {
                    free_text(turtlegit_core::diskspace::DiskSpace { free, total })
                })
                .unwrap_or_default(),
            Some(_) => String::new(),
            None => disk_space(dir).map(free_text).unwrap_or_default(),
        };
        *cache = Some((dir.clone(), std::time::Instant::now(), text.clone()));
        text
    }

    pub fn info(&self) -> PaneInfo {
        let s = &self.state;
        PaneInfo {
            path: s.dir.to_string_lossy().as_ref().into(),
            footer: footer_text(&s.stats()).into(),
            space: self.free_space_text().into(),
            sort_column: sort_column_index(&self.adapter.column_ids(), s.options.sort),
            sort_ascending: s.options.ascending,
            git_branch: self.badge.branch.as_str().into(),
            git_detached: self.badge.detached,
            git_sync: self.badge.sync.as_str().into(),
            git_operation: self.badge.operation.as_str().into(),
            git_conflicts: self.badge.conflicts.as_str().into(),
            git_limited: self.badge.limited,
            location: -1,
            banner: "".into(),
            banner_kind: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_variants() {
        let st = ListStats {
            files: 6,
            dirs: 2,
            bytes: 58_675, // 57.3 KiB
            ..Default::default()
        };
        assert_eq!(
            footer_text(&st),
            "0 b / 57.3 KiB in 0 / 6 file(s), 0 / 2 dir(s)"
        );
        let marked = ListStats {
            marked_files: 1,
            marked_bytes: 25_395, // 24.8 KiB
            ..st
        };
        assert_eq!(
            footer_text(&marked),
            "24.8 KiB / 57.3 KiB in 1 / 6 file(s), 0 / 2 dir(s)"
        );
        assert_eq!(
            footer_text(&ListStats::default()),
            "0 b / 0 b in 0 / 0 file(s), 0 / 0 dir(s)"
        );
        assert_eq!(footer_size(1023), "1023 b");
        assert_eq!(footer_size(1024), "1.0 KiB");
        assert_eq!(footer_size(1_468_006), "1.4 MiB");
        assert_eq!(footer_size(1024 * 1024 - 1), "1.0 MiB"); // not "1024.0 KiB"
        assert_eq!(footer_size(150 * 1024), "150.0 KiB");
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn pane_rows_get_git_statuses_after_refresh() {
        use slint::Model;
        use std::sync::mpsc::channel;
        use std::sync::{Arc, Mutex};
        use turtlegit_core::actions::PaneSide;
        use turtlegit_core::fsmodel::ListOptions;
        use turtlegit_core::tasks::TaskRunner;

        let base = std::env::temp_dir().join(format!("tg-pane-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let w = base.join("work");
        std::fs::create_dir_all(w.join("sub")).unwrap();
        git(&w, &["init", "-q", "-b", "main"]);
        std::fs::write(w.join("a.txt"), "1").unwrap();
        std::fs::write(w.join("sub/b.txt"), "1").unwrap();
        git(&w, &["add", "-A"]);
        git(&w, &["commit", "-q", "-m", "init"]);
        std::fs::write(w.join("sub/b.txt"), "2").unwrap();
        std::fs::write(w.join("new.txt"), "n").unwrap();

        let svc = GitStatusService::new(Arc::new(TaskRunner::new(2)));
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        svc.on_refreshed(move |_| {
            let _ = tx.lock().unwrap().send(());
        });
        let state = PaneState::open(&w, ListOptions::default()).unwrap();
        let mut pane = PaneController::new(PaneSide::Left, state, 0);
        pane.set_git(svc.clone(), true);
        // before the first background refresh nothing is shown
        assert!(!pane.info().git_detached);
        assert!(svc.refresh(&w));
        rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
        pane.apply_git();

        let rows = pane.adapter.rows_model();
        let by_name = |n: &str| {
            (0..rows.row_count())
                .filter_map(|i| rows.row_data(i))
                .find(|r| r.cells.row_data(0).is_some_and(|c| c.as_str() == n))
                .map(|r| r.status)
        };
        assert_eq!(by_name("[..]"), Some(0));
        assert_eq!(by_name("a.txt"), Some(0));
        assert_eq!(by_name("new.txt"), Some(5));
        assert_eq!(by_name("[sub]"), Some(1));
        assert_eq!(pane.info().git_branch.as_str(), "main");

        pane.set_overlays(false);
        assert_eq!(by_name("new.txt"), Some(0));
        assert_eq!(by_name("[sub]"), Some(0));
        assert_eq!(pane.info().git_branch.as_str(), "main", "badge stays");
        pane.set_overlays(true);
        assert_eq!(by_name("new.txt"), Some(5));

        // outside a repository nothing is shown
        let outside = base.join("plain");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("f"), "x").unwrap();
        pane.state.navigate(&outside, None, true).unwrap();
        pane.sync();
        assert_eq!(pane.info().git_branch.as_str(), "");
        assert_eq!(by_name("f"), Some(0));
        assert!(pane.git_root().is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn utc_offset_parsing() {
        assert_eq!(parse_utc_offset("+0200\n"), Some(7200));
        assert_eq!(parse_utc_offset("-0330"), Some(-12600));
        assert_eq!(parse_utc_offset("+0000"), Some(0));
        assert_eq!(parse_utc_offset("0200"), None);
        assert_eq!(parse_utc_offset("+2500"), None);
        assert_eq!(parse_utc_offset("+02"), None);
        assert_eq!(parse_utc_offset(""), None);
    }

    #[test]
    fn sort_columns() {
        let ids: Vec<ColumnId> = pane_columns().iter().map(|c| c.id).collect();
        assert_eq!(sort_column_index(&ids, SortKey::Name), 0);
        assert_eq!(sort_column_index(&ids, SortKey::Size), 1);
        assert_eq!(sort_column_index(&ids, SortKey::Modified), 2);
        assert_eq!(sort_column_index(&ids, SortKey::Extension), -1);
        assert_eq!(sort_key_for(ColumnId::Perms), None);
        assert_eq!(sort_key_for(ColumnId::Size), Some(SortKey::Size));
    }
}
