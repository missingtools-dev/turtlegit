//! Rust glue for the `RefPicker` widget (`ui/widgets/refpicker.slint`): an editable combo
//! with grouped, filtered branches / remote branches / tags. Rules live in
//! `turtlegit_core::git::refpicker::RefPickerState` (unit-tested there).
//!
//! Host dialog recipe (`app.slint` exports `RefRow`):
//!
//! ```ignore
//! // feed it from the core parsers (run `branch::list_command` / `tag::list_command` on a worker)
//! let picker = RefPickerController::new(&branches, &tags, /*allow_free*/ true);
//! picker.set_text("main");                       // optional preselection
//! dlg.set_ref_rows(picker.rows());               // widget `rows`
//! dlg.set_ref_text(picker.text().into());        // widget `text` (two-way bound in .slint)
//! dlg.on_ref_edited({ let p = picker.clone(); move |t| p.type_text(&t) });
//! dlg.on_ref_chosen({ let (p, w) = (picker.clone(), dlg.as_weak());
//!                     move |row| if let (Some(t), Some(d)) = (p.choose(row), w.upgrade()) {
//!                         d.set_ref_text(t.into()); } });
//! // reading the result (e.g. when OK is clicked):
//! let rev: Option<String> = picker.value();      // None = empty / not allowed
//! ```
//! Typing updates the controller's text via `edited`; if the host also sets the text from
//! code, call `picker.set_text` too. The `.slint` wiring is at the top of `refpicker.slint`.

#![allow(dead_code)] // consumed by the git dialogs (steps 2.5 - 2.13)

use std::cell::RefCell;
use std::rc::Rc;

use slint::{ModelRc, VecModel};
use turtlegit_core::git::branch::Branch;
use turtlegit_core::git::refpicker::{PickerRow, RefPickerState};
use turtlegit_core::git::tag::Tag;

use crate::RefRow;

fn to_row(r: &PickerRow) -> RefRow {
    RefRow {
        header: r.header,
        text: r.text.clone().into(),
        kind: r.kind.code(),
        current: r.is_current,
        detail: r.detail.clone().into(),
    }
}

struct Inner {
    state: RefCell<RefPickerState>,
    model: Rc<VecModel<RefRow>>,
}

/// Cheap to clone (shared state); UI thread only.
#[derive(Clone)]
pub struct RefPickerController {
    inner: Rc<Inner>,
}

impl RefPickerController {
    pub fn new(branches: &[Branch], tags: &[Tag], allow_free: bool) -> Self {
        Self::from_state(RefPickerState::from_parts(branches, tags, allow_free))
    }

    pub fn from_state(state: RefPickerState) -> Self {
        let c = Self {
            inner: Rc::new(Inner {
                state: RefCell::new(state),
                model: Rc::new(VecModel::default()),
            }),
        };
        c.refresh();
        c
    }

    /// Model for the widget's `rows` property (updated in place).
    pub fn rows(&self) -> ModelRc<RefRow> {
        ModelRc::from(self.inner.model.clone())
    }

    fn refresh(&self) {
        let rows: Vec<RefRow> = self
            .inner
            .state
            .borrow()
            .rows()
            .iter()
            .map(to_row)
            .collect();
        self.inner.model.set_vec(rows);
    }

    /// Current edit-field text.
    pub fn text(&self) -> String {
        self.inner.state.borrow().text().to_string()
    }

    /// Set the text from code (no filtering): shows the full list.
    pub fn set_text(&self, text: &str) {
        self.inner.state.borrow_mut().set_text(text);
        self.refresh();
    }

    /// Preselect the current branch if there is one; returns its name.
    pub fn select_current_branch(&self) -> Option<String> {
        let cur = self
            .inner
            .state
            .borrow()
            .current_branch()
            .map(str::to_string)?;
        self.set_text(&cur);
        Some(cur)
    }

    /// Widget `edited(text)`: filter the rows.
    pub fn type_text(&self, text: &str) {
        self.inner.state.borrow_mut().type_text(text);
        self.refresh();
    }

    /// Widget `chosen(row)`: returns the text to put into the edit field.
    pub fn choose(&self, row: i32) -> Option<String> {
        let r = usize::try_from(row).ok()?;
        let t = self.inner.state.borrow_mut().choose(r);
        self.refresh();
        t
    }

    /// The selected revision, see `RefPickerState::value`.
    pub fn value(&self) -> Option<String> {
        self.inner.state.borrow().value()
    }

    pub fn with_state<R>(&self, f: impl FnOnce(&RefPickerState) -> R) -> R {
        f(&self.inner.state.borrow())
    }
}
