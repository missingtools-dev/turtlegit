//! Small file diff preview, reusable by the full Diff feature (step 2.9):
//!
//! ```ignore
//! // index vs HEAD (`staged = true`) or working copy vs index (`staged = false`)
//! git_diff_preview::show_file_diff(&app, &repo_root, Path::new("src/a.rs"), false);
//! // any pair of sources, e.g. what a commit would contain: HEAD vs working copy
//! git_diff_preview::show_file_diff_between(&app, &root, path, DiffSource::Head, DiffSource::Worktree);
//! ```
//!
//! `path` is relative to the repository root. File contents are read on a worker thread (via
//! `git show` for HEAD/index, directly from disk for the working copy); the window opens on the
//! UI thread. Missing sides (new or deleted files) are shown as empty. Binary or very large
//! files show a note instead of a diff.

#![allow(dead_code)] // `show_file_diff` is consumed by the later Diff feature

use std::path::{Path, PathBuf};
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};
use turtlegit_core::git::diff::file_at_revision;
use turtlegit_core::git::GitService;

use super::git_keepalive;
use crate::app::AppHandle;
use crate::widgets::diffview::DiffViewModel;
use crate::{DiffLine, DiffRange, GitDiffPreviewWindow};

crate::diffview_slint_types!();

/// Larger files are not diffed in the preview.
pub const MAX_BYTES: usize = 4 * 1024 * 1024;

/// Where one side of the comparison comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffSource {
    Head,
    Index,
    Worktree,
}

impl DiffSource {
    pub fn label(self) -> &'static str {
        match self {
            DiffSource::Head => "HEAD",
            DiffSource::Index => "Index (staged)",
            DiffSource::Worktree => "Working copy",
        }
    }
}

/// What the window shows.
#[derive(Debug, PartialEq, Eq)]
pub enum Prepared {
    Text { old: String, new: String },
    Note(String),
}

/// Decide between a text diff and a note; `None` = the side does not exist.
pub fn prepare(old: Option<Vec<u8>>, new: Option<Vec<u8>>) -> Prepared {
    let too_big = |b: &Option<Vec<u8>>| b.as_ref().is_some_and(|b| b.len() > MAX_BYTES);
    let binary = |b: &Option<Vec<u8>>| {
        b.as_ref()
            .is_some_and(|b| b.iter().take(8000).any(|&c| c == 0))
    };
    if binary(&old) || binary(&new) {
        return Prepared::Note("Binary file: no text diff available.".into());
    }
    if too_big(&old) || too_big(&new) {
        return Prepared::Note("File is too large to preview.".into());
    }
    let text = |b: Option<Vec<u8>>| {
        b.map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    Prepared::Text {
        old: text(old),
        new: text(new),
    }
}

/// Content of `path` on one side; `Ok(None)` when it does not exist there.
pub fn load_side(
    svc: &GitService,
    root: &Path,
    path: &Path,
    src: DiffSource,
) -> Result<Option<Vec<u8>>, String> {
    match src {
        DiffSource::Worktree => match std::fs::read(root.join(path)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        },
        DiffSource::Head | DiffSource::Index => {
            let rev = if src == DiffSource::Head { "HEAD" } else { "" };
            let out = svc
                .run(&file_at_revision(root, rev, path), None)
                .map_err(|e| e.to_string())?;
            // a failing `git show` means "not present in that tree"
            Ok(out.success().then_some(out.stdout))
        }
    }
}

/// Index vs HEAD (`staged`) or working copy vs index.
pub fn show_file_diff(app: &AppHandle, repo: &Path, path: &Path, staged: bool) {
    let (old, new) = if staged {
        (DiffSource::Head, DiffSource::Index)
    } else {
        (DiffSource::Index, DiffSource::Worktree)
    };
    show_file_diff_between(app, repo, path, old, new);
}

/// Open the preview window comparing `old` with `new` for `path` (repo-relative).
pub fn show_file_diff_between(
    app: &AppHandle,
    repo: &Path,
    path: &Path,
    old: DiffSource,
    new: DiffSource,
) {
    let (root, rel) = (repo.to_path_buf(), path.to_path_buf());
    let heading = format!("Diff - {}", rel.display());
    let labels = (
        format!("{}: {}", old.label(), rel.display()),
        format!("{}: {}", new.label(), rel.display()),
    );
    let weak = app.window.clone();
    let app2 = app.clone();
    app.set_status(format!("Loading diff of {}...", rel.display()));
    app.runner.spawn(
        "diff-preview",
        move |_| {
            let svc = GitService::new();
            let o = load_side(&svc, &root, &rel, old)?;
            let n = load_side(&svc, &root, &rel, new)?;
            Ok::<_, String>(prepare(o, n))
        },
        move |outcome| {
            let result = match outcome {
                turtlegit_core::tasks::TaskOutcome::Done(r) => r,
                turtlegit_core::tasks::TaskOutcome::Cancelled => return,
                turtlegit_core::tasks::TaskOutcome::Panicked(m) => Err(m),
            };
            let _ = weak.upgrade_in_event_loop(move |_| {
                app2.set_status("Ready");
                match result {
                    Ok(p) => open_window(&heading, labels, p),
                    Err(e) => app2.set_status(format!("Diff failed: {e}")),
                }
            });
        },
    );
}

pub fn open_window(heading: &str, labels: (String, String), prepared: Prepared) {
    let win = match crate::theme::themed(GitDiffPreviewWindow::new()) {
        Ok(w) => w,
        Err(e) => {
            tracing::error!("cannot open diff window: {e}");
            return;
        }
    };
    win.set_heading(heading.into());
    match prepared {
        Prepared::Note(n) => win.set_note(n.into()),
        Prepared::Text { old, new } => {
            let vm = DiffViewModel::new(&old, &new, labels.clone());
            win.set_left_label(labels.0.into());
            win.set_right_label(labels.1.into());
            win.set_lines(ModelRc::from(vm.rows::<DiffLine>()));
            let apply = {
                let (vm, w) = (vm.clone(), win.as_weak());
                Rc::new(move || {
                    if let Some(w) = w.upgrade() {
                        w.set_change_starts(ModelRc::from(Rc::new(VecModel::from(
                            vm.change_starts(),
                        ))));
                        w.set_gutter_chars(vm.gutter_chars());
                        w.set_max_chars_left(vm.max_chars(0));
                        w.set_max_chars_right(vm.max_chars(1));
                        w.set_summary(
                            if vm.is_identical() {
                                "No differences".to_string()
                            } else {
                                format!("{} change(s)", vm.change_count())
                            }
                            .into(),
                        );
                    }
                })
            };
            win.on_fold_clicked({
                let (vm, apply) = (vm.clone(), Rc::clone(&apply));
                move |row| {
                    vm.expand_fold(row as usize);
                    apply();
                }
            });
            win.on_selection_text({
                let vm = vm.clone();
                move |a, b, side| vm.selection_text(a as usize, b as usize, side).into()
            });
            win.on_mode_changed({
                let (vm, apply) = (vm, apply.clone());
                move |unified| {
                    vm.set_unified(unified);
                    apply();
                }
            });
            apply();
        }
    }
    let id = git_keepalive::keep(win.clone_strong());
    win.on_close_clicked({
        let w = win.as_weak();
        move || {
            if let Some(w) = w.upgrade() {
                let _ = w.hide();
            }
            git_keepalive::release(id);
        }
    });
    win.window().on_close_requested(move || {
        git_keepalive::release(id);
        slint::CloseRequestResponse::HideWindow
    });
    if let Err(e) = win.show() {
        tracing::error!("cannot show diff window: {e}");
    }
}

/// Convenience for callers that only have an absolute path inside a repository.
pub fn relative_to(root: &Path, p: &Path) -> PathBuf {
    p.strip_prefix(root).unwrap_or(p).to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_text_missing_binary_large() {
        assert_eq!(
            prepare(None, Some(b"new\n".to_vec())),
            Prepared::Text {
                old: String::new(),
                new: "new\n".into()
            }
        );
        assert!(matches!(
            prepare(Some(b"a\0b".to_vec()), Some(b"x".to_vec())),
            Prepared::Note(n) if n.contains("Binary")
        ));
        assert!(matches!(
            prepare(Some(vec![b'a'; MAX_BYTES + 1]), None),
            Prepared::Note(n) if n.contains("large")
        ));
        // invalid UTF-8 is shown lossily, not rejected
        assert!(matches!(
            prepare(Some(vec![0xff, b'a']), None),
            Prepared::Text { old, .. } if old.ends_with('a')
        ));
    }

    #[test]
    fn relative_path() {
        assert_eq!(
            relative_to(Path::new("/r"), Path::new("/r/a/b")),
            PathBuf::from("a/b")
        );
    }
}
