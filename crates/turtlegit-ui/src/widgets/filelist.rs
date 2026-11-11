//! Rust glue for the `FileList` widget (`ui/widgets/filelist.slint`): a virtualized,
//! checkable list of changed files. State and rules live in
//! `turtlegit_core::git::filelist::FileListState` (unit-tested there); this file only turns it
//! into a lazy Slint model and answers the widget's callbacks.
//!
//! Host dialog recipe (the dialog's `.slint` must be reachable from `app.slint`, which also
//! exports `FileRow`):
//!
//! ```ignore
//! let files = FileListController::new();
//! files.set_status(&parsed_status.entries);          // or set_state(FileListState::from_items(..))
//! dlg.set_files(files.rows());
//! let sync = {                                       // pushes the derived properties
//!     let (files, w) = (files.clone(), dlg.as_weak());
//!     move || if let Some(d) = w.upgrade() {
//!         d.set_file_counts(files.counts_text().into());
//!         d.set_file_cursor(files.cursor());
//!     }
//! };
//! files.on_change(sync.clone());
//! sync();
//! dlg.on_file_toggled({ let f = files.clone(); move |r| f.toggled(r) });
//! dlg.on_file_preset({ let f = files.clone(); move |p| f.preset(p) });
//! dlg.on_file_filter({ let f = files.clone(); move |t| f.filter_edited(&t) });
//! dlg.on_file_click({ let f = files.clone(); move |r| f.row_clicked(r) });
//! dlg.on_file_move({ let f = files.clone(); move |d| f.move_cursor(d) });
//! dlg.on_file_open({ let f = files.clone(); move |r| { /* f.path_at(r) -> open diff */ } });
//! // when committing:
//! let selected: Vec<PathBuf> = files.checked_paths();
//! ```
//! The matching `.slint` wiring is shown at the top of `ui/widgets/filelist.slint`.

#![allow(dead_code)] // consumed by the git dialogs (steps 2.5 - 2.13)

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use slint::{Model, ModelNotify, ModelRc, ModelTracker};
use turtlegit_core::git::filelist::{
    status_code, status_letter, FileItem, FileListState, SelectPreset,
};
use turtlegit_core::git::parse_status::StatusEntry;

use crate::FileRow;

fn to_row(it: &FileItem) -> FileRow {
    let (dir, name) = it.split_path();
    FileRow {
        checked: it.checked,
        status: status_code(it.status),
        letter: status_letter(it.status).to_string().into(),
        dir: dir.into(),
        name: name.into(),
        staged: it.staged,
    }
}

struct Inner {
    state: RefCell<FileListState>,
    notify: ModelNotify,
    on_change: RefCell<Option<Rc<dyn Fn()>>>,
}

/// Cheap to clone (shared state); UI thread only.
#[derive(Clone)]
pub struct FileListController {
    inner: Rc<Inner>,
}

impl Default for FileListController {
    fn default() -> Self {
        Self::new()
    }
}

impl FileListController {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(Inner {
                state: RefCell::default(),
                notify: ModelNotify::default(),
                on_change: RefCell::default(),
            }),
        }
    }

    /// Model for the widget's `rows` property.
    pub fn rows(&self) -> ModelRc<FileRow> {
        ModelRc::from(Rc::new(FileRows(self.inner.clone())))
    }

    /// Called after every change that affects `counts_text()` / `cursor()`.
    pub fn on_change(&self, f: impl Fn() + 'static) {
        *self.inner.on_change.borrow_mut() = Some(Rc::new(f));
    }

    fn changed(&self) {
        let cb = self.inner.on_change.borrow().clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    fn reset(&self) {
        self.inner.notify.reset();
        self.changed();
    }

    /// Replace the content from `git status` entries (ignored ones are dropped).
    pub fn set_status(&self, entries: &[StatusEntry]) {
        self.set_state(FileListState::from_status(entries));
    }

    /// Replace the content; keeps the current filter text.
    pub fn set_state(&self, mut state: FileListState) {
        let filter = self.inner.state.borrow().filter().to_string();
        state.set_filter(&filter);
        *self.inner.state.borrow_mut() = state;
        self.reset();
    }

    /// Read access for the host (e.g. statuses of the checked files).
    pub fn with_state<R>(&self, f: impl FnOnce(&FileListState) -> R) -> R {
        f(&self.inner.state.borrow())
    }

    pub fn counts_text(&self) -> String {
        self.inner.state.borrow().counts_text()
    }

    /// Keyboard cursor row for the widget's `cursor` property (-1 = none).
    pub fn cursor(&self) -> i32 {
        self.inner.state.borrow().cursor().map_or(-1, |c| c as i32)
    }

    /// Repo-relative paths of all checked items (also those hidden by the filter).
    pub fn checked_paths(&self) -> Vec<PathBuf> {
        self.inner.state.borrow().checked_paths()
    }

    pub fn checked_count(&self) -> usize {
        self.inner.state.borrow().checked_count()
    }

    /// Path of a visible row (for double-click / context menu handlers).
    pub fn path_at(&self, row: i32) -> Option<PathBuf> {
        let s = self.inner.state.borrow();
        usize::try_from(row)
            .ok()
            .and_then(|r| s.item(r))
            .map(|i| i.path.clone())
    }

    // ---- widget callbacks -------------------------------------------------

    /// `toggled(row)`; a negative row (Space with no cursor) is ignored.
    pub fn toggled(&self, row: i32) {
        let Ok(r) = usize::try_from(row) else { return };
        if self.inner.state.borrow_mut().toggle(r) {
            self.inner.notify.row_changed(r);
            self.changed();
        }
    }

    /// `preset(p)`: 0 all, 1 none, 2 invert, 3 changed, 4 untracked.
    pub fn preset(&self, p: i32) {
        let preset = match p {
            0 => SelectPreset::All,
            1 => SelectPreset::None,
            2 => SelectPreset::Invert,
            3 => SelectPreset::Changed,
            4 => SelectPreset::Untracked,
            _ => return,
        };
        if self.inner.state.borrow_mut().select(preset) {
            // visible rows only, but a full reset keeps this trivially correct
            self.reset();
        }
    }

    pub fn filter_edited(&self, text: &str) {
        self.inner.state.borrow_mut().set_filter(text);
        self.reset();
    }

    pub fn row_clicked(&self, row: i32) {
        if let Ok(r) = usize::try_from(row) {
            self.inner.state.borrow_mut().set_cursor(r);
            self.changed();
        }
    }

    pub fn move_cursor(&self, delta: i32) {
        self.inner.state.borrow_mut().move_cursor(delta as isize);
        self.changed();
    }
}

struct FileRows(Rc<Inner>);

impl Model for FileRows {
    type Data = FileRow;

    fn row_count(&self) -> usize {
        self.0.state.borrow().visible_len()
    }

    fn row_data(&self, row: usize) -> Option<FileRow> {
        self.0.state.borrow().item(row).map(to_row)
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.0.notify
    }
}
