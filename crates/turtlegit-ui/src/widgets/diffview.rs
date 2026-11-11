//! Rust glue for the `DiffView` Slint widget (`ui/widgets/diffview.slint`, step 0.4b).
//!
//! (Items are unused until the diff dialog, step 2.9, embeds the widget.)
//!
//! [`DiffViewModel`] turns `turtlegit_core::textdiff` output into the rows the widget
//! shows (folding state included) and answers its callbacks. It deliberately knows no
//! generated Slint types, because those only exist for components that the main
//! `.slint` file reaches. The embedding dialog (step 2.9) therefore does three things:
//!
//! 1. in its `.slint` file: `export { DiffLine, DiffRange } from "widgets/diffview.slint";`
//!    (or just use `DiffView` in an exported component) and place a `DiffView`;
//! 2. in Rust, once: `diffview_slint_types!();` (macro below) to get the conversions
//!    from [`DiffLineData`] to the generated `DiffLine`;
//! 3. wire a model to the view:
//!
//! ```ignore
//! let vm = DiffViewModel::new(old, new, ("HEAD:a.rs".into(), "Working tree".into()));
//! let apply = {
//!     let (vm, view) = (vm.clone(), view.as_weak());
//!     move || if let Some(v) = view.upgrade() {
//!         v.set_unified(vm.unified());
//!         v.set_change_starts(ModelRc::from(Rc::new(VecModel::from(vm.change_starts()))));
//!         v.set_gutter_chars(vm.gutter_chars());
//!         v.set_max_chars_left(vm.max_chars(0));
//!         v.set_max_chars_right(vm.max_chars(1));
//!     }
//! };
//! view.set_lines(ModelRc::from(vm.rows::<DiffLine>())); // lazy, shares state with `vm`
//! view.on_fold_clicked({ let (vm, apply) = (vm.clone(), apply.clone());
//!                        move |row| { vm.expand_fold(row as usize); apply(); } });
//! view.on_selection_text({ let vm = vm.clone();
//!                          move |a, b, side| vm.selection_text(a as usize, b as usize, side).into() });
//! apply();
//! // toggling modes: vm.set_unified(true); apply(); view.invoke_clear_selection();
//! ```
//!
//! Rows are produced lazily (`row_data` converts one core row on demand), so 100k-row
//! diffs cost nothing until scrolled to.

#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::HashSet;
use std::marker::PhantomData;
use std::rc::Rc;

use slint::{Model, ModelNotify, ModelTracker};
use turtlegit_core::textdiff::{
    self, change_blocks, fold_equal_runs, FoldItem, RowKind, TextDiff, UnifiedRow,
};

/// Default number of context lines kept around changes when folding.
pub const DEFAULT_CONTEXT: usize = 3;

/// One changed char (column) range, mirrors the Slint `DiffRange`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRangeData {
    pub start: i32,
    pub len: i32,
}

/// Plain-Rust mirror of the Slint `DiffLine` struct (see diffview.slint for semantics).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffLineData {
    pub kind: i32,
    pub left_no: String,
    pub left_text: String,
    pub left_hl: Vec<DiffRangeData>,
    pub right_no: String,
    pub right_text: String,
    pub right_hl: Vec<DiffRangeData>,
}

fn kind_code(k: RowKind) -> i32 {
    match k {
        RowKind::Equal => 0,
        RowKind::Insert => 1,
        RowKind::Delete => 2,
        RowKind::Replace => 3,
    }
}

fn ranges(r: &[std::ops::Range<usize>]) -> Vec<DiffRangeData> {
    r.iter()
        .map(|r| DiffRangeData {
            start: r.start as i32,
            len: (r.end - r.start) as i32,
        })
        .collect()
}

struct Inner {
    diff: TextDiff,
    unified_rows: Vec<UnifiedRow>,
    unified: bool,
    /// `None` shows everything.
    context: Option<usize>,
    expanded: [HashSet<usize>; 2],
    items: Vec<FoldItem>,
    labels: (String, String),
}

impl Inner {
    fn kinds(&self) -> Vec<RowKind> {
        if self.unified {
            self.unified_rows.iter().map(|r| r.kind).collect()
        } else {
            self.diff.row_kinds()
        }
    }

    fn rebuild(&mut self) {
        let kinds = self.kinds();
        self.items = match self.context {
            Some(c) => fold_equal_runs(&kinds, c, &self.expanded[self.unified as usize]),
            None => (0..kinds.len()).map(FoldItem::Row).collect(),
        };
    }

    fn line(&self, i: usize) -> DiffLineData {
        match self.items[i] {
            FoldItem::Fold { len, .. } => DiffLineData {
                kind: 4,
                left_text: if len == 1 {
                    "1 unchanged line".into()
                } else {
                    format!("{len} unchanged lines")
                },
                ..Default::default()
            },
            FoldItem::Row(r) if self.unified => {
                let u = &self.unified_rows[r];
                DiffLineData {
                    kind: kind_code(u.kind),
                    left_no: u.old_no.map(|n| n.to_string()).unwrap_or_default(),
                    right_no: u.new_no.map(|n| n.to_string()).unwrap_or_default(),
                    left_text: u.text.clone(),
                    left_hl: ranges(&u.changes),
                    ..Default::default()
                }
            }
            FoldItem::Row(r) => {
                let row = &self.diff.rows[r];
                let mut d = DiffLineData {
                    kind: kind_code(row.kind),
                    ..Default::default()
                };
                if let Some(l) = &row.left {
                    d.left_no = l.line_no.to_string();
                    d.left_text = l.text.clone();
                    d.left_hl = ranges(&l.changes);
                }
                if let Some(c) = &row.right {
                    d.right_no = c.line_no.to_string();
                    d.right_text = c.text.clone();
                    d.right_hl = ranges(&c.changes);
                }
                d
            }
        }
    }
}

/// State behind one `DiffView`. Cheap to clone (shared); all clones see the same
/// folding/mode state.
#[derive(Clone)]
pub struct DiffViewModel {
    inner: Rc<RefCell<Inner>>,
    notify: Rc<ModelNotify>,
}

impl DiffViewModel {
    /// Diff `old` against `new`; `labels` are the captions of the two sides.
    /// Starts side-by-side with [`DEFAULT_CONTEXT`] lines of context folding.
    pub fn new(old: &str, new: &str, labels: (String, String)) -> Self {
        Self::with_options(old, new, labels, &textdiff::DiffOptions::default())
    }

    /// Like [`new`](Self::new) with explicit diff options (e.g. `ignore_whitespace`).
    pub fn with_options(
        old: &str,
        new: &str,
        labels: (String, String),
        options: &textdiff::DiffOptions,
    ) -> Self {
        let diff = textdiff::diff_with(old, new, options);
        let unified_rows = diff.unified();
        let mut inner = Inner {
            diff,
            unified_rows,
            unified: false,
            context: Some(DEFAULT_CONTEXT),
            expanded: Default::default(),
            items: Vec::new(),
            labels,
        };
        inner.rebuild();
        DiffViewModel {
            inner: Rc::new(RefCell::new(inner)),
            notify: Rc::new(ModelNotify::default()),
        }
    }

    /// Lazy Slint model of the visible rows; `T` is the generated `DiffLine`.
    pub fn rows<T: From<DiffLineData> + 'static>(&self) -> Rc<DiffRows<T>> {
        Rc::new(DiffRows {
            vm: self.clone(),
            _marker: PhantomData,
        })
    }

    pub fn labels(&self) -> (String, String) {
        self.inner.borrow().labels.clone()
    }

    pub fn unified(&self) -> bool {
        self.inner.borrow().unified
    }

    /// Switch between side-by-side (`false`) and unified (`true`). The caller should
    /// set the Slint `unified` property, refresh the other properties and clear the
    /// selection.
    pub fn set_unified(&self, unified: bool) {
        {
            let mut i = self.inner.borrow_mut();
            if i.unified == unified {
                return;
            }
            i.unified = unified;
            i.rebuild();
        }
        self.notify.reset();
    }

    /// Context lines kept around changes (`None` = no folding, show whole files).
    pub fn set_context(&self, context: Option<usize>) {
        {
            let mut i = self.inner.borrow_mut();
            i.context = context;
            i.expanded = Default::default();
            i.rebuild();
        }
        self.notify.reset();
    }

    /// Expand the fold marker shown at visible row `row` (no-op for other rows).
    pub fn expand_fold(&self, row: usize) {
        {
            let mut i = self.inner.borrow_mut();
            let Some(FoldItem::Fold { run_start, .. }) = i.items.get(row).copied() else {
                return;
            };
            let mode = i.unified as usize;
            i.expanded[mode].insert(run_start);
            i.rebuild();
        }
        self.notify.reset();
    }

    /// Number of visible rows.
    pub fn row_count(&self) -> usize {
        self.inner.borrow().items.len()
    }

    /// Visible-row index of the start of each change block (Slint `change-starts`).
    pub fn change_starts(&self) -> Vec<i32> {
        let i = self.inner.borrow();
        let kinds = i.kinds();
        let visible: Vec<RowKind> = i
            .items
            .iter()
            .map(|it| match it {
                FoldItem::Row(r) => kinds[*r],
                FoldItem::Fold { .. } => RowKind::Equal,
            })
            .collect();
        change_blocks(&visible)
            .into_iter()
            .map(|r| r.start as i32)
            .collect()
    }

    /// Digits needed for the widest line number (Slint `gutter-chars`).
    pub fn gutter_chars(&self) -> i32 {
        let i = self.inner.borrow();
        let n = i.diff.old_line_count.max(i.diff.new_line_count).max(1);
        n.to_string().len() as i32
    }

    /// Longest line in chars for side 0 (left/old, also used by unified) or 1 (right/new).
    pub fn max_chars(&self, side: i32) -> i32 {
        let i = self.inner.borrow();
        let m = if i.unified {
            i.unified_rows.iter().map(|r| r.text.chars().count()).max()
        } else {
            i.diff
                .rows
                .iter()
                .filter_map(|r| if side == 0 { &r.left } else { &r.right }.as_ref())
                .map(|c| c.text.chars().count())
                .max()
        };
        m.unwrap_or(0) as i32
    }

    /// Whether the two texts have identical lines.
    pub fn is_identical(&self) -> bool {
        self.inner.borrow().diff.is_identical()
    }

    /// Number of change blocks (hunks).
    pub fn change_count(&self) -> usize {
        self.change_starts().len()
    }

    /// Text of the visible rows `from..=to` (either order), joined by `\n`. In
    /// side-by-side mode `side` (0 left, 1 right) picks the column; rows lacking
    /// that cell and fold rows are skipped. This is the Slint `selection-text` handler.
    pub fn selection_text(&self, from: usize, to: usize, side: i32) -> String {
        let i = self.inner.borrow();
        let (lo, hi) = (from.min(to), from.max(to));
        let mut out = Vec::new();
        for it in i.items.iter().take(hi + 1).skip(lo) {
            let FoldItem::Row(r) = it else { continue };
            if i.unified {
                out.push(i.unified_rows[*r].text.as_str());
            } else {
                let row = &i.diff.rows[*r];
                let cell = if side == 0 { &row.left } else { &row.right };
                if let Some(c) = cell {
                    out.push(c.text.as_str());
                }
            }
        }
        out.join("\n")
    }

    /// The side-by-side core diff, for callers wanting hunks or headers.
    pub fn with_diff<R>(&self, f: impl FnOnce(&TextDiff) -> R) -> R {
        f(&self.inner.borrow().diff)
    }
}

/// Lazy `slint::Model` over a [`DiffViewModel`].
pub struct DiffRows<T> {
    vm: DiffViewModel,
    _marker: PhantomData<T>,
}

impl<T: From<DiffLineData> + 'static> Model for DiffRows<T> {
    type Data = T;

    fn row_count(&self) -> usize {
        self.vm.row_count()
    }

    fn row_data(&self, row: usize) -> Option<T> {
        let i = self.vm.inner.borrow();
        (row < i.items.len()).then(|| T::from(i.line(row)))
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &*self.vm.notify
    }
}

/// Generates `From<DiffLineData>` for the Slint-generated `DiffLine`. Invoke once in a
/// module where `DiffLine` and `DiffRange` are in scope (they are generated in the
/// crate root by `slint::include_modules!()`).
#[macro_export]
macro_rules! diffview_slint_types {
    () => {
        impl From<$crate::widgets::diffview::DiffLineData> for DiffLine {
            fn from(d: $crate::widgets::diffview::DiffLineData) -> Self {
                fn hl(
                    v: Vec<$crate::widgets::diffview::DiffRangeData>,
                ) -> slint::ModelRc<DiffRange> {
                    let v: Vec<DiffRange> = v
                        .into_iter()
                        .map(|r| DiffRange {
                            start: r.start,
                            len: r.len,
                        })
                        .collect();
                    slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::from(v)))
                }
                DiffLine {
                    kind: d.kind,
                    left_no: d.left_no.into(),
                    left_text: d.left_text.into(),
                    left_hl: hl(d.left_hl),
                    right_no: d.right_no.into(),
                    right_text: d.right_text.into(),
                    right_hl: hl(d.right_hl),
                }
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(n: usize) -> String {
        (0..n).map(|i| format!("line {i}\n")).collect()
    }

    fn vm(old: &str, new: &str) -> DiffViewModel {
        DiffViewModel::new(old, new, ("a".into(), "b".into()))
    }

    #[test]
    fn folds_and_expands() {
        let old = lines(100);
        let new = old.replace("line 50\n", "changed\n");
        let m = vm(&old, &new);
        // 3 + change + 3 + two folds
        assert_eq!(m.row_count(), 1 + 3 + 1 + 3 + 1);
        assert_eq!(m.change_starts(), vec![4]);
        let before = m.inner.borrow().line(0);
        assert_eq!(before.kind, 4);
        assert_eq!(before.left_text, "47 unchanged lines");
        m.expand_fold(0);
        assert_eq!(m.row_count(), 47 + 3 + 1 + 3 + 1);
        assert_eq!(m.change_starts(), vec![50]);
        m.set_context(None);
        assert_eq!(m.row_count(), 100);
    }

    #[test]
    fn unified_mode_and_selection_text() {
        let m = vm("a\nb\nc\n", "a\nX\nc\n");
        m.set_context(None);
        assert_eq!(m.row_count(), 3);
        assert_eq!(m.selection_text(0, 2, 0), "a\nb\nc");
        assert_eq!(m.selection_text(2, 0, 1), "a\nX\nc");
        m.set_unified(true);
        assert_eq!(m.row_count(), 4);
        assert_eq!(m.selection_text(1, 2, 0), "b\nX");
        let l = m.inner.borrow().line(1);
        assert_eq!(
            (l.kind, l.left_no.as_str(), l.right_no.as_str()),
            (2, "2", "")
        );
    }

    #[test]
    fn selection_skips_absent_cells_and_folds() {
        let m = vm("a\nb\n", "a\n");
        m.set_context(None);
        assert_eq!(m.selection_text(0, 1, 1), "a");
        assert_eq!(m.selection_text(0, 1, 0), "a\nb");
        assert_eq!(m.selection_text(0, 99, 0), "a\nb");
    }

    #[test]
    fn metrics() {
        let m = vm("short\n", "a much longer line\n");
        assert_eq!(m.max_chars(0), 5);
        assert_eq!(m.max_chars(1), 18);
        assert_eq!(m.gutter_chars(), 1);
        assert_eq!(vm(&lines(1000), "").gutter_chars(), 4);
        assert!(vm("x\n", "x\n").is_identical());
    }

    #[test]
    fn hundred_thousand_rows_is_cheap() {
        let old = lines(100_000);
        let new = old.replace("line 70000\n", "x\n");
        let t = std::time::Instant::now();
        let m = vm(&old, &new);
        m.set_context(None);
        assert_eq!(m.row_count(), 100_000);
        let _ = m.inner.borrow().line(70_000);
        assert_eq!(m.change_starts(), vec![70_000]);
        assert!(t.elapsed() < std::time::Duration::from_secs(15));
    }
}
