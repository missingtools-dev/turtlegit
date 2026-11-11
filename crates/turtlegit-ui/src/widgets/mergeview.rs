//! View-model of the 3-way merge editor (step 3.2). Plain Rust, no Slint types, so the
//! logic is unit-tested without a window. The window glue lives in
//! `features/git_merge_editor.rs`, the widget in `ui/widgets/mergeview.slint`.
//!
//! # What it models
//! A [`MergeModel`] owns the [`Merge3Result`] of `turtlegit_core::git::merge3` plus the
//! user's decisions:
//!
//! * **Aligned rows** for the three read-only panes THEIRS | BASE | OURS. Every hunk
//!   becomes `max(len)` rows over the three sides, so all panes scroll as one list
//!   ([`MergeModel::row`]). A side that did not change a hunk shows the base lines
//!   there; shorter sides are padded with absent cells. Rows are produced lazily (binary
//!   search over per-hunk offsets), so a 100k line file costs nothing until scrolled to.
//! * **Resolutions**, one `Option<Resolution>` per conflict ordinal, with undo/redo
//!   ([`MergeModel::resolve`], [`resolve_all_unresolved`](MergeModel::resolve_all_unresolved),
//!   [`undo`](MergeModel::undo), [`redo`](MergeModel::redo)).
//! * The **result** pane in *hunk mode*: auto-merged hunks, the chosen lines of resolved
//!   conflicts and git conflict markers for unresolved ones ([`MergeModel::result_row`]).
//!
//! # Manual mode (well defined and simple)
//! The result can be edited by hand as free text. The model is then in one of two modes:
//!
//! 1. **Hunk mode** (initial): result = `render_with_markers(hunks, resolutions)`; the
//!    hunk buttons work; the result pane is read-only.
//! 2. **Manual mode**: entered with [`MergeModel::start_manual`] (the text starts as the
//!    current hunk-mode result) and kept up to date with [`MergeModel::edit_manual`]. The
//!    hunk buttons are disabled ([`MergeModel::can_resolve`] is `false`, `resolve*` do
//!    nothing). The only way back is [`MergeModel::reset_to_hunks`]: it drops the manual
//!    text and shows the hunk-mode result again (resolutions made before are kept).
//!
//! Entering manual mode and resetting are history steps: [`undo`](MergeModel::undo) in
//! manual mode returns to the exact hunk-mode state from before, and `redo` brings the
//! manual text back. Individual keystrokes are not history steps (the text edit widget
//! has its own undo).
//!
//! # Output
//! [`MergeModel::output_text`] is what gets written: the hunk-mode render, or the manual
//! text with line endings converted to the file's dominant ending
//! ([`Merge3Result::eol`], so a CRLF file stays CRLF; an unterminated last line stays
//! unterminated). In hunk mode every unresolved conflict is written as git markers, so
//! "save, resolve later" never loses information. [`MergeModel::mark_check`] says whether
//! the result may be marked resolved without warning.
//!
//! # Dirty tracking
//! Every state change bumps a version; [`MergeModel::dirty`] compares it with the version
//! at the last [`MergeModel::mark_saved`]. (Undoing everything still counts as dirty:
//! cheap and conservative, no 100k line comparison.)

#![allow(dead_code)] // part of the model API (conflict_at_row, merge, ...)

use std::ops::Range;

use turtlegit_core::git::conflict::has_conflict_markers_sized;
use turtlegit_core::git::merge3::{
    render_with_markers, Hunk, MarkerStyle, Merge3Result, Resolution,
};

/// Pane indices in a [`PaneRow`] (display order).
pub const THEIRS: usize = 0;
pub const BASE: usize = 1;
pub const OURS: usize = 2;

/// Undo history depth.
const HISTORY: usize = 200;

/// Kind of a row (and its hunk). The numbers are what the Slint side sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Unchanged = 0,
    ChangedOurs = 1,
    ChangedTheirs = 2,
    ChangedBoth = 3,
    Conflict = 4,
}

/// One cell of a pane row. `no == 0` means "no line here" (padding).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Cell {
    /// 1-based line number in that side's own file.
    pub no: usize,
    /// Line text without its terminator.
    pub text: String,
}

/// One aligned row over the three panes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRow {
    pub kind: RowKind,
    /// Index into the hunk list.
    pub hunk: usize,
    /// Conflict ordinal when the row belongs to a conflict.
    pub conflict: Option<usize>,
    /// First row of its hunk.
    pub first: bool,
    /// The row's conflict has a resolution.
    pub resolved: bool,
    /// The row's conflict is the current one.
    pub current: bool,
    /// Decision of the row's conflict: 0 none, 1 ours, 2 theirs, 3 both (ours, theirs),
    /// 4 both (theirs, ours), 5 base, 6 custom.
    pub choice: i32,
    /// `[THEIRS, BASE, OURS]`.
    pub cells: [Cell; 3],
}

/// Display class of a result line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultKind {
    /// Untouched by either side.
    Plain = 0,
    /// Auto-merged change (one side, or both identically).
    Auto = 1,
    /// Line chosen for a resolved conflict.
    Resolved = 2,
    /// `<<<<<<<` / `=======` / `>>>>>>>` line of an unresolved conflict.
    Marker = 3,
    /// Content line inside an unresolved conflict.
    Unresolved = 4,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultRow {
    pub kind: ResultKind,
    /// Conflict ordinal for conflict lines.
    pub conflict: Option<usize>,
    pub first: bool,
    pub current: bool,
    /// 1-based line number in the result.
    pub no: usize,
    pub text: String,
}

/// Outcome of [`MergeModel::mark_check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkCheck {
    /// No unresolved conflicts, no conflict markers in the text.
    Ready,
    /// The user should confirm: `unresolved` conflicts without a decision and/or
    /// leftover conflict markers in the text.
    Warn { unresolved: usize, markers: bool },
}

impl MarkCheck {
    /// Message for the confirmation card.
    pub fn message(&self) -> Option<String> {
        match *self {
            MarkCheck::Ready => None,
            MarkCheck::Warn {
                unresolved,
                markers,
            } => {
                let mut s = String::new();
                if unresolved > 0 {
                    s.push_str(&format!("{unresolved} conflict(s) are still unresolved. "));
                }
                if markers {
                    s.push_str("The result still contains conflict markers. ");
                }
                s.push_str("Mark the file as resolved anyway?");
                Some(s)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Snap {
    res: Vec<Option<Resolution>>,
    manual: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct HunkLayout {
    row_start: usize,
    rows: usize,
    /// 1-based first line number per pane.
    no_start: [usize; 3],
    conflict: Option<usize>,
}

/// `[theirs, base, ours]` lines of a hunk (what each pane shows).
fn sides(h: &Hunk) -> [&[String]; 3] {
    match h {
        Hunk::Unchanged(l) => [l, l, l],
        Hunk::ChangedOurs { base, ours } => [base, base, ours],
        Hunk::ChangedTheirs { base, theirs } => [theirs, base, base],
        Hunk::ChangedBoth { base, lines } => [lines, base, lines],
        Hunk::Conflict(c) => [&c.theirs, &c.base, &c.ours],
    }
}

fn kind_of(h: &Hunk) -> RowKind {
    match h {
        Hunk::Unchanged(_) => RowKind::Unchanged,
        Hunk::ChangedOurs { .. } => RowKind::ChangedOurs,
        Hunk::ChangedTheirs { .. } => RowKind::ChangedTheirs,
        Hunk::ChangedBoth { .. } => RowKind::ChangedBoth,
        Hunk::Conflict(_) => RowKind::Conflict,
    }
}

/// Line without its terminator, tabs expanded for display.
fn display(line: &str) -> String {
    let t = line.trim_end_matches(['\n', '\r']);
    if t.contains('\t') {
        t.replace('\t', "    ")
    } else {
        t.to_string()
    }
}

/// A piece of the hunk-mode result of one hunk.
enum Seg<'a> {
    Marker(String),
    Lines(&'a [String], ResultKind),
}

fn seg_len(s: &Seg) -> usize {
    match s {
        Seg::Marker(_) => 1,
        Seg::Lines(l, _) => l.len(),
    }
}

/// Convert `\n` to the file's ending (no-op for LF files).
pub fn apply_eol(text: &str, eol: &str) -> String {
    if eol == "\r\n" {
        text.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

#[derive(Debug, Clone)]
pub struct MergeModel {
    merge: Merge3Result,
    style: MarkerStyle,
    res: Vec<Option<Resolution>>,
    manual: Option<String>,
    undo: Vec<Snap>,
    redo: Vec<Snap>,
    current: Option<usize>,
    version: u64,
    saved_version: u64,
    layout: Vec<HunkLayout>,
    total_rows: usize,
    conflict_hunk: Vec<usize>,
    result_starts: Vec<usize>,
    result_total: usize,
    max_chars: [usize; 3],
    max_digits: usize,
}

impl Default for MergeModel {
    fn default() -> Self {
        Self::new(
            Merge3Result {
                hunks: Vec::new(),
                eol: "\n",
            },
            MarkerStyle::default(),
        )
    }
}

impl MergeModel {
    /// Fresh model: nothing resolved, hunk mode, first conflict current.
    pub fn new(merge: Merge3Result, style: MarkerStyle) -> Self {
        let n = merge.conflict_count();
        let mut m = Self {
            res: vec![None; n],
            style,
            manual: None,
            undo: Vec::new(),
            redo: Vec::new(),
            current: (n > 0).then_some(0),
            version: 0,
            saved_version: 0,
            layout: Vec::new(),
            total_rows: 0,
            conflict_hunk: Vec::new(),
            result_starts: Vec::new(),
            result_total: 0,
            max_chars: [0; 3],
            max_digits: 1,
            merge,
        };
        m.build_layout();
        m.build_result_layout();
        m
    }

    fn build_layout(&mut self) {
        let mut layout = Vec::with_capacity(self.merge.hunks.len());
        let mut row_start = 0;
        let mut no = [1usize; 3];
        let mut conflict_hunk = Vec::new();
        let mut max_chars = [0usize; 3];
        for (i, h) in self.merge.hunks.iter().enumerate() {
            let s = sides(h);
            let rows = s.iter().map(|l| l.len()).max().unwrap_or(0);
            let conflict = h.is_conflict().then(|| {
                conflict_hunk.push(i);
                conflict_hunk.len() - 1
            });
            layout.push(HunkLayout {
                row_start,
                rows,
                no_start: no,
                conflict,
            });
            // Unchanged hunks are one slice shared by the three panes: measure once.
            let panes: &[usize] = if matches!(h, Hunk::Unchanged(_)) {
                &[0]
            } else {
                &[0, 1, 2]
            };
            for &p in panes {
                let m = s[p]
                    .iter()
                    .map(|l| display(l).chars().count())
                    .max()
                    .unwrap_or(0);
                if panes.len() == 1 {
                    max_chars = max_chars.map(|c| c.max(m));
                } else {
                    max_chars[p] = max_chars[p].max(m);
                }
            }
            for p in 0..3 {
                no[p] += s[p].len();
            }
            row_start += rows;
        }
        self.max_digits = no.iter().max().copied().unwrap_or(1).to_string().len();
        self.layout = layout;
        self.total_rows = row_start;
        self.conflict_hunk = conflict_hunk;
        self.max_chars = max_chars;
    }

    // ---------------------------------------------------------------- queries ---

    pub fn merge(&self) -> &Merge3Result {
        &self.merge
    }

    pub fn eol(&self) -> &'static str {
        self.merge.eol
    }

    pub fn conflict_count(&self) -> usize {
        self.conflict_hunk.len()
    }

    pub fn resolutions(&self) -> &[Option<Resolution>] {
        &self.res
    }

    pub fn resolution(&self, ordinal: usize) -> Option<&Resolution> {
        self.res.get(ordinal).and_then(Option::as_ref)
    }

    pub fn unresolved(&self) -> usize {
        self.res.iter().filter(|r| r.is_none()).count()
    }

    pub fn is_manual(&self) -> bool {
        self.manual.is_some()
    }

    pub fn current(&self) -> Option<usize> {
        self.current
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Hunk buttons are usable: hunk mode and a current conflict.
    pub fn can_resolve(&self) -> bool {
        self.manual.is_none() && self.current.is_some()
    }

    pub fn dirty(&self) -> bool {
        self.version != self.saved_version
    }

    pub fn mark_saved(&mut self) {
        self.saved_version = self.version;
    }

    /// Rows over the three panes.
    pub fn row_count(&self) -> usize {
        self.total_rows
    }

    /// Longest line (chars) of pane `THEIRS`, `BASE` or `OURS`.
    pub fn max_chars(&self, pane: usize) -> usize {
        self.max_chars[pane]
    }

    /// Longest line of the result pane (an upper bound: longest of any side).
    pub fn result_max_chars(&self) -> usize {
        self.max_chars
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
            .max(self.style.ours_label.chars().count() + 10)
    }

    /// Digits needed for the largest line number.
    pub fn gutter_chars(&self) -> usize {
        self.max_digits.max(self.result_total.to_string().len())
    }

    /// Row range of the conflict with this ordinal in the pane rows.
    pub fn conflict_rows(&self, ordinal: usize) -> Option<Range<usize>> {
        let l = &self.layout[*self.conflict_hunk.get(ordinal)?];
        Some(l.row_start..l.row_start + l.rows)
    }

    /// Conflict ordinal of a pane row (for clicks).
    pub fn conflict_at_row(&self, row: usize) -> Option<usize> {
        self.hunk_at_row(row).and_then(|h| self.layout[h].conflict)
    }

    fn hunk_at_row(&self, row: usize) -> Option<usize> {
        if row >= self.total_rows {
            return None;
        }
        Some(self.layout.partition_point(|l| l.row_start + l.rows <= row))
    }

    /// Aligned row `i` of the three panes.
    pub fn row(&self, i: usize) -> Option<PaneRow> {
        let hi = self.hunk_at_row(i)?;
        let l = &self.layout[hi];
        let h = &self.merge.hunks[hi];
        let off = i - l.row_start;
        let s = sides(h);
        let cell = |p: usize| match s[p].get(off) {
            Some(t) => Cell {
                no: l.no_start[p] + off,
                text: display(t),
            },
            None => Cell::default(),
        };
        Some(PaneRow {
            kind: kind_of(h),
            hunk: hi,
            conflict: l.conflict,
            first: off == 0,
            resolved: l.conflict.is_some_and(|c| self.res[c].is_some()),
            current: l.conflict.is_some() && l.conflict == self.current,
            choice: l.conflict.map_or(0, |c| match &self.res[c] {
                None => 0,
                Some(Resolution::Ours) => 1,
                Some(Resolution::Theirs) => 2,
                Some(Resolution::Both) => 3,
                Some(Resolution::BothReversed) => 4,
                Some(Resolution::Base) => 5,
                Some(Resolution::Custom(_)) => 6,
            }),
            cells: [cell(THEIRS), cell(BASE), cell(OURS)],
        })
    }

    // ------------------------------------------------------------ result rows ---

    fn segs(&self, hunk: usize) -> Vec<Seg<'_>> {
        match &self.merge.hunks[hunk] {
            Hunk::Unchanged(l) => vec![Seg::Lines(l, ResultKind::Plain)],
            Hunk::ChangedOurs { ours, .. } => vec![Seg::Lines(ours, ResultKind::Auto)],
            Hunk::ChangedTheirs { theirs, .. } => vec![Seg::Lines(theirs, ResultKind::Auto)],
            Hunk::ChangedBoth { lines, .. } => vec![Seg::Lines(lines, ResultKind::Auto)],
            Hunk::Conflict(c) => {
                let ord = self.layout[hunk].conflict.unwrap_or(0);
                let k = ResultKind::Resolved;
                match self.res.get(ord).and_then(Option::as_ref) {
                    Some(Resolution::Ours) => vec![Seg::Lines(&c.ours, k)],
                    Some(Resolution::Theirs) => vec![Seg::Lines(&c.theirs, k)],
                    Some(Resolution::Both) => {
                        vec![Seg::Lines(&c.ours, k), Seg::Lines(&c.theirs, k)]
                    }
                    Some(Resolution::BothReversed) => {
                        vec![Seg::Lines(&c.theirs, k), Seg::Lines(&c.ours, k)]
                    }
                    Some(Resolution::Base) => vec![Seg::Lines(&c.base, k)],
                    Some(Resolution::Custom(l)) => vec![Seg::Lines(l, k)],
                    None => {
                        let u = ResultKind::Unresolved;
                        let m = |ch: char, label: &str| {
                            let mut s: String = std::iter::repeat_n(ch, self.style.size).collect();
                            if !label.is_empty() {
                                s.push(' ');
                                s.push_str(label);
                            }
                            Seg::Marker(s)
                        };
                        let mut v = vec![m('<', &self.style.ours_label), Seg::Lines(&c.ours, u)];
                        if let Some(b) = &self.style.base_label {
                            v.push(m('|', b));
                            v.push(Seg::Lines(&c.base, u));
                        }
                        v.push(m('=', ""));
                        v.push(Seg::Lines(&c.theirs, u));
                        v.push(m('>', &self.style.theirs_label));
                        v
                    }
                }
            }
        }
    }

    fn build_result_layout(&mut self) {
        let mut starts = Vec::with_capacity(self.merge.hunks.len() + 1);
        let mut total = 0;
        for i in 0..self.merge.hunks.len() {
            starts.push(total);
            total += self.segs(i).iter().map(seg_len).sum::<usize>();
        }
        starts.push(total);
        self.result_starts = starts;
        self.result_total = total;
    }

    /// Lines of the hunk-mode result (including marker lines).
    pub fn result_row_count(&self) -> usize {
        self.result_total
    }

    /// First result row of a conflict (to scroll to).
    pub fn conflict_result_row(&self, ordinal: usize) -> Option<usize> {
        self.conflict_hunk
            .get(ordinal)
            .map(|h| self.result_starts[*h])
    }

    /// Row `i` of the hunk-mode result.
    pub fn result_row(&self, i: usize) -> Option<ResultRow> {
        if i >= self.result_total {
            return None;
        }
        // `result_starts` has one extra entry (the total), so the last start <= i is a
        // hunk that really contains row i (empty hunks share their start with the next).
        let hi = self.result_starts.partition_point(|s| *s <= i) - 1;
        let off = i - self.result_starts[hi];
        let conflict = self.layout[hi].conflict;
        self.result_row_in(hi, i, off, conflict)
    }

    fn result_row_in(
        &self,
        hi: usize,
        i: usize,
        mut off: usize,
        conflict: Option<usize>,
    ) -> Option<ResultRow> {
        let first = off == 0;
        for s in self.segs(hi) {
            let n = seg_len(&s);
            if off < n {
                let (kind, text) = match s {
                    Seg::Marker(t) => (ResultKind::Marker, t),
                    Seg::Lines(l, k) => (k, display(&l[off])),
                };
                return Some(ResultRow {
                    kind,
                    conflict,
                    first,
                    current: conflict.is_some() && conflict == self.current,
                    no: i + 1,
                    text,
                });
            }
            off -= n;
        }
        None
    }

    // ------------------------------------------------------------- navigation ---

    /// Make conflict `ordinal` current. `false` when out of range.
    pub fn goto(&mut self, ordinal: usize) -> bool {
        if ordinal < self.conflict_count() {
            self.current = Some(ordinal);
            true
        } else {
            false
        }
    }

    /// Next conflict after the current one (no wrap). Returns the new current.
    pub fn next_conflict(&mut self) -> Option<usize> {
        let n = self.conflict_count();
        let next = match self.current {
            Some(c) if c + 1 < n => c + 1,
            Some(_) => return None,
            None if n > 0 => 0,
            None => return None,
        };
        self.current = Some(next);
        Some(next)
    }

    /// Previous conflict (no wrap).
    pub fn prev_conflict(&mut self) -> Option<usize> {
        let prev = match self.current {
            Some(c) if c > 0 => c - 1,
            Some(_) => return None,
            None if self.conflict_count() > 0 => 0,
            None => return None,
        };
        self.current = Some(prev);
        Some(prev)
    }

    /// Ordinal of the next unresolved conflict after `from` (wrapping around), if any.
    pub fn next_unresolved_after(&self, from: usize) -> Option<usize> {
        let n = self.conflict_count();
        (1..=n)
            .map(|d| (from + d) % n.max(1))
            .find(|c| self.res[*c].is_none())
    }

    // ---------------------------------------------------------------- changes ---

    fn snap(&self) -> Snap {
        Snap {
            res: self.res.clone(),
            manual: self.manual.clone(),
        }
    }

    fn push_undo(&mut self) {
        let s = self.snap();
        self.undo.push(s);
        if self.undo.len() > HISTORY {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    fn changed(&mut self) {
        self.version += 1;
        self.build_result_layout();
    }

    fn restore(&mut self, s: Snap) {
        self.res = s.res;
        self.manual = s.manual;
        self.changed();
    }

    /// Set (or clear with `None`) the resolution of one conflict. No-op (returns `false`)
    /// in manual mode, for an unknown ordinal or when nothing changes.
    pub fn resolve(&mut self, ordinal: usize, r: Option<Resolution>) -> bool {
        if self.manual.is_some() || ordinal >= self.res.len() || self.res[ordinal] == r {
            return false;
        }
        self.push_undo();
        self.res[ordinal] = r;
        self.changed();
        true
    }

    /// Resolve the current conflict.
    pub fn resolve_current(&mut self, r: Option<Resolution>) -> bool {
        match self.current {
            Some(c) => self.resolve(c, r),
            None => false,
        }
    }

    /// Give every conflict that has no resolution `r` (one history step). Returns how many.
    pub fn resolve_all_unresolved(&mut self, r: Resolution) -> usize {
        let n = self.unresolved();
        if self.manual.is_some() || n == 0 {
            return 0;
        }
        self.push_undo();
        for x in self.res.iter_mut().filter(|x| x.is_none()) {
            *x = Some(r.clone());
        }
        self.changed();
        n
    }

    /// Enter manual mode; returns the starting text (`\n` line endings, see
    /// [`output_text`](Self::output_text)), or `None` if already manual.
    pub fn start_manual(&mut self) -> Option<String> {
        if self.manual.is_some() {
            return None;
        }
        let text = self.hunk_text().replace("\r\n", "\n");
        self.push_undo();
        self.manual = Some(text.clone());
        self.changed();
        Some(text)
    }

    /// New text of the manual editor (enters manual mode first if needed).
    pub fn edit_manual(&mut self, text: String) {
        match &self.manual {
            Some(t) if *t == text => {}
            Some(_) => {
                self.manual = Some(text);
                self.version += 1;
            }
            None => {
                self.push_undo();
                self.manual = Some(text);
                self.changed();
            }
        }
    }

    /// Leave manual mode, back to the hunk result (resolutions are kept). Returns whether
    /// anything changed.
    pub fn reset_to_hunks(&mut self) -> bool {
        if self.manual.is_none() {
            return false;
        }
        self.push_undo();
        self.manual = None;
        self.changed();
        true
    }

    pub fn undo(&mut self) -> bool {
        match self.undo.pop() {
            Some(s) => {
                let cur = self.snap();
                self.redo.push(cur);
                self.restore(s);
                true
            }
            None => false,
        }
    }

    pub fn redo(&mut self) -> bool {
        match self.redo.pop() {
            Some(s) => {
                let cur = self.snap();
                self.undo.push(cur);
                self.restore(s);
                true
            }
            None => false,
        }
    }

    // ----------------------------------------------------------------- output ---

    fn hunk_text(&self) -> String {
        render_with_markers(&self.merge, &self.res, &self.style)
    }

    /// The text to write to the file.
    pub fn output_text(&self) -> String {
        match &self.manual {
            Some(t) => apply_eol(t, self.merge.eol),
            None => self.hunk_text(),
        }
    }

    /// Text for the manual editor widget (`\n` endings): the manual text, or the hunk result.
    pub fn editor_text(&self) -> String {
        match &self.manual {
            Some(t) => t.clone(),
            None => self.hunk_text().replace("\r\n", "\n"),
        }
    }

    /// May the file be marked resolved without asking?
    pub fn mark_check(&self, marker_size: usize) -> MarkCheck {
        let unresolved = if self.manual.is_some() {
            0
        } else {
            self.unresolved()
        };
        let markers =
            unresolved > 0 || has_conflict_markers_sized(&self.output_text(), marker_size.max(1));
        if unresolved == 0 && !markers {
            MarkCheck::Ready
        } else {
            MarkCheck::Warn {
                unresolved,
                markers,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use turtlegit_core::git::merge3::{merge3, Merge3Options};

    fn model(base: &str, ours: &str, theirs: &str) -> MergeModel {
        MergeModel::new(
            merge3(base, ours, theirs, &Merge3Options::default()),
            MarkerStyle {
                ours_label: "main".into(),
                theirs_label: "topic".into(),
                ..Default::default()
            },
        )
    }

    /// Two separate conflicts (lines 2 and 5), one change only by ours (line 8).
    fn three_hunks() -> MergeModel {
        model(
            "a\nb\nc\nd\ne\nf\ng\nh\ni\n",
            "a\nB1\nc\nd\nE1\nf\ng\nH1\ni\n",
            "a\nB2\nc\nd\nE2\nf\ng\nh\ni\n",
        )
    }

    fn all_rows(m: &MergeModel) -> Vec<PaneRow> {
        (0..m.row_count()).map(|i| m.row(i).unwrap()).collect()
    }

    fn all_result(m: &MergeModel) -> Vec<String> {
        (0..m.result_row_count())
            .map(|i| m.result_row(i).unwrap().text)
            .collect()
    }

    #[test]
    fn rows_align_three_panes() {
        let m = three_hunks();
        assert_eq!(m.conflict_count(), 2);
        assert_eq!(m.unresolved(), 2);
        let rows = all_rows(&m);
        // 9 base lines, both sides as long: one row per line
        assert_eq!(rows.len(), 9);
        let c = &rows[1];
        assert_eq!(c.kind, RowKind::Conflict);
        assert_eq!(c.cells[THEIRS].text, "B2");
        assert_eq!(c.cells[BASE].text, "b");
        assert_eq!(c.cells[OURS].text, "B1");
        assert!(c.first && c.current && !c.resolved);
        assert_eq!(c.choice, 0);
        assert_eq!(c.conflict, Some(0));
        // line numbers are per file
        assert_eq!(rows[8].cells[OURS].no, 9);
        // changed by ours only: theirs shows base
        let r = &rows[7];
        assert_eq!(r.kind, RowKind::ChangedOurs);
        assert_eq!(r.cells[OURS].text, "H1");
        assert_eq!(r.cells[THEIRS].text, "h");
        assert_eq!(r.cells[BASE].text, "h");
        assert!(!rows[0].current && rows[0].conflict.is_none());
    }

    #[test]
    fn rows_pad_shorter_sides_and_number_lines_per_side() {
        // ours replaces one line by three, theirs by two; base has 1
        let m = model("a\nX\nz\n", "a\nO1\nO2\nO3\nz\n", "a\nT1\nT2\nz\n");
        let rows = all_rows(&m);
        assert_eq!(rows.len(), 1 + 3 + 1);
        assert_eq!(rows[1].cells[BASE].text, "X");
        assert_eq!(rows[2].cells[BASE], Cell::default());
        assert_eq!(rows[3].cells[THEIRS], Cell::default());
        assert_eq!(rows[3].cells[OURS].text, "O3");
        assert!(rows[1].first && !rows[2].first && !rows[3].first);
        // after the conflict each pane continues with its own numbering
        let last = &rows[4];
        assert_eq!(
            [
                last.cells[THEIRS].no,
                last.cells[BASE].no,
                last.cells[OURS].no
            ],
            [4, 3, 5]
        );
        assert_eq!(m.conflict_rows(0), Some(1..4));
        assert_eq!(m.conflict_at_row(3), Some(0));
        assert_eq!(m.conflict_at_row(4), None);
        assert_eq!(m.conflict_at_row(99), None);
    }

    #[test]
    fn add_add_without_base_and_pure_insertions() {
        let m = model("", "one\ntwo\n", "uno\n");
        assert_eq!(m.conflict_count(), 1);
        let rows = all_rows(&m);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].cells[BASE], Cell::default());
        assert_eq!(rows[1].cells[THEIRS], Cell::default());
        assert_eq!(rows[0].cells[OURS].no, 1);
    }

    #[test]
    fn result_rows_show_markers_until_resolved() {
        let mut m = three_hunks();
        let text = all_result(&m);
        assert_eq!(text[0], "a");
        assert_eq!(text[1], "<<<<<<< main");
        assert_eq!(text[2], "B1");
        assert_eq!(text[3], "=======");
        assert_eq!(text[4], "B2");
        assert_eq!(text[5], ">>>>>>> topic");
        let r1 = m.result_row(1).unwrap();
        assert_eq!(
            (r1.kind, r1.first, r1.current),
            (ResultKind::Marker, true, true)
        );
        assert_eq!(m.result_row(2).unwrap().kind, ResultKind::Unresolved);
        assert_eq!(m.conflict_result_row(0), Some(1));
        assert_eq!(m.conflict_result_row(1), Some(1 + 5 + 2));

        assert!(m.resolve(0, Some(Resolution::Theirs)));
        let text = all_result(&m);
        assert_eq!(&text[..3], ["a", "B2", "c"]);
        assert_eq!(m.result_row(1).unwrap().kind, ResultKind::Resolved);
        assert_eq!(m.conflict_result_row(1), Some(4));
        // result rows reproduce render_with_markers line for line
        let joined: String = all_result(&m).iter().map(|l| format!("{l}\n")).collect();
        assert_eq!(joined, m.output_text());
    }

    #[test]
    fn result_rows_match_render_for_every_resolution() {
        for r in [
            Resolution::Ours,
            Resolution::Theirs,
            Resolution::Both,
            Resolution::BothReversed,
            Resolution::Base,
        ] {
            let mut m = three_hunks();
            m.resolve_all_unresolved(r);
            let joined: String = all_result(&m).iter().map(|l| format!("{l}\n")).collect();
            assert_eq!(joined, m.output_text());
            assert_eq!(m.mark_check(7), MarkCheck::Ready);
        }
    }

    #[test]
    fn navigation() {
        let mut m = three_hunks();
        assert_eq!(m.current(), Some(0));
        assert_eq!(m.prev_conflict(), None);
        assert_eq!(m.next_conflict(), Some(1));
        assert_eq!(m.next_conflict(), None);
        assert_eq!(m.current(), Some(1));
        assert_eq!(m.prev_conflict(), Some(0));
        assert!(m.goto(1) && !m.goto(2));
        assert_eq!(m.next_unresolved_after(1), Some(0));
        m.resolve(0, Some(Resolution::Ours));
        assert_eq!(m.next_unresolved_after(1), Some(1));
        m.resolve(1, Some(Resolution::Ours));
        assert_eq!(m.next_unresolved_after(1), None);
        let none = model("a\n", "a\n", "a\n");
        assert_eq!((none.current(), none.conflict_count()), (None, 0));
        assert!(!none.can_resolve());
    }

    #[test]
    fn resolution_state_machine_undo_redo() {
        let mut m = three_hunks();
        assert!(!m.dirty() && !m.can_undo());
        assert!(m.resolve_current(Some(Resolution::Ours)));
        assert!(
            !m.resolve_current(Some(Resolution::Ours)),
            "same choice is a no-op"
        );
        assert!(m.resolve(1, Some(Resolution::Both)));
        assert_eq!(m.unresolved(), 0);
        assert!(m.dirty());
        assert!(m.undo());
        assert_eq!(m.resolution(1), None);
        assert_eq!(m.resolution(0), Some(&Resolution::Ours));
        assert!(m.can_redo());
        // a new action clears redo
        assert!(m.resolve(1, Some(Resolution::Base)));
        assert!(!m.can_redo());
        assert!(m.undo() && m.undo());
        assert!(!m.undo());
        assert_eq!(m.unresolved(), 2);
        assert!(m.redo());
        assert_eq!(m.resolution(0), Some(&Resolution::Ours));
        // reset hunk = resolve to None
        assert!(m.resolve(0, None));
        assert_eq!(m.unresolved(), 2);
        assert!(!m.resolve(5, Some(Resolution::Ours)));
    }

    #[test]
    fn take_all_is_one_undo_step_and_only_touches_unresolved() {
        let mut m = three_hunks();
        m.resolve(0, Some(Resolution::Theirs));
        assert_eq!(m.resolve_all_unresolved(Resolution::Ours), 1);
        assert_eq!(m.resolution(0), Some(&Resolution::Theirs));
        assert_eq!(m.resolution(1), Some(&Resolution::Ours));
        assert_eq!(m.resolve_all_unresolved(Resolution::Ours), 0);
        assert!(m.undo());
        assert_eq!(m.resolution(1), None);
        assert_eq!(m.resolution(0), Some(&Resolution::Theirs));
    }

    #[test]
    fn manual_mode_transitions() {
        let mut m = three_hunks();
        m.resolve(0, Some(Resolution::Ours));
        let start = m.start_manual().unwrap();
        assert!(start.contains("B1") && start.contains("<<<<<<< main"));
        assert!(m.is_manual() && !m.can_resolve());
        assert_eq!(m.start_manual(), None, "already manual");
        // hunk buttons do nothing in manual mode
        assert!(!m.resolve(1, Some(Resolution::Ours)));
        assert_eq!(m.resolve_all_unresolved(Resolution::Ours), 0);
        m.edit_manual("hand written\n".into());
        assert_eq!(m.output_text(), "hand written\n");
        assert_eq!(m.editor_text(), "hand written\n");
        // keystrokes are not history steps
        m.edit_manual("hand written!\n".into());
        assert!(m.reset_to_hunks());
        assert!(!m.is_manual() && m.can_resolve());
        assert_eq!(
            m.resolution(0),
            Some(&Resolution::Ours),
            "resolutions survive"
        );
        assert!(!m.reset_to_hunks());
        // undo goes back to manual (before reset), then to hunk mode (before manual)
        assert!(m.undo());
        assert_eq!(m.output_text(), "hand written!\n");
        assert!(m.undo());
        assert!(!m.is_manual());
        assert!(m.undo());
        assert_eq!(m.resolution(0), None);
        assert!(m.redo() && m.redo());
        assert!(m.is_manual());
    }

    #[test]
    fn first_edit_enters_manual_mode_implicitly() {
        let mut m = three_hunks();
        m.edit_manual("x\n".into());
        assert!(m.is_manual());
        assert!(m.undo());
        assert!(!m.is_manual());
    }

    #[test]
    fn manual_output_keeps_crlf_and_missing_final_newline() {
        let mut m = model("a\r\nb\r\n", "a\r\nB1\r\n", "a\r\nB2\r\n");
        assert_eq!(m.eol(), "\r\n");
        m.start_manual();
        m.edit_manual("a\nB3\nlast".into());
        assert_eq!(m.output_text(), "a\r\nB3\r\nlast");
        assert_eq!(apply_eol("x\r\ny\n", "\r\n"), "x\r\ny\r\n");
        assert_eq!(apply_eol("x\r\ny\n", "\n"), "x\r\ny\n");
        // hunk mode: CRLF preserved by the engine, rows display without terminators
        let mut m = model("a\r\nb\r\n", "a\r\nB1\r\n", "a\r\nB2\r\n");
        m.resolve_all_unresolved(Resolution::Theirs);
        assert_eq!(m.output_text(), "a\r\nB2\r\n");
        assert_eq!(m.row(0).unwrap().cells[OURS].text, "a");
        assert_eq!(m.editor_text(), "a\nB2\n");
    }

    #[test]
    fn mark_check_decisions() {
        let mut m = three_hunks();
        assert_eq!(
            m.mark_check(7),
            MarkCheck::Warn {
                unresolved: 2,
                markers: true
            }
        );
        assert!(m.mark_check(7).message().unwrap().contains("2 conflict(s)"));
        m.resolve_all_unresolved(Resolution::Ours);
        assert_eq!(m.mark_check(7), MarkCheck::Ready);
        assert_eq!(m.mark_check(7).message(), None);
        // manual text with leftover markers warns, clean manual text does not
        m.start_manual();
        m.edit_manual("a\n<<<<<<< x\nb\n".into());
        assert_eq!(
            m.mark_check(7),
            MarkCheck::Warn {
                unresolved: 0,
                markers: true
            }
        );
        m.edit_manual("a\nb\n".into());
        assert_eq!(m.mark_check(7), MarkCheck::Ready);
        // a conflict-free merge is ready at once
        assert_eq!(
            model("a\n", "a\nb\n", "a\n").mark_check(7),
            MarkCheck::Ready
        );
    }

    #[test]
    fn dirty_tracking() {
        let mut m = three_hunks();
        assert!(!m.dirty());
        m.resolve(0, Some(Resolution::Ours));
        assert!(m.dirty());
        m.mark_saved();
        assert!(!m.dirty());
        m.undo();
        assert!(m.dirty());
        m.mark_saved();
        m.start_manual();
        m.mark_saved();
        m.edit_manual("changed".into());
        assert!(m.dirty());
    }

    #[test]
    fn metrics() {
        let m = model("a\n", "a\nlong long line\n", "a\n");
        assert_eq!(m.max_chars(OURS), 14);
        assert_eq!(m.max_chars(THEIRS), 1);
        assert_eq!(m.gutter_chars(), 1);
        let m = model("\tx\n", "\tx\n", "\tx\n");
        assert_eq!(m.row(0).unwrap().cells[BASE].text, "    x");
    }

    #[test]
    fn empty_and_unchanged_inputs() {
        let m = MergeModel::default();
        assert_eq!((m.row_count(), m.result_row_count()), (0, 0));
        assert!(m.row(0).is_none() && m.result_row(0).is_none());
        let m = model("", "", "");
        assert_eq!(m.output_text(), "");
    }

    #[test]
    fn hundred_thousand_lines_stay_cheap() {
        let base: String = (0..100_000).map(|i| format!("line {i}\n")).collect();
        let ours = base.replace("line 50000\n", "ours\n");
        let theirs = base.replace("line 50000\n", "theirs\n");
        let t = std::time::Instant::now();
        let mut m = model(&base, &ours, &theirs);
        assert_eq!(m.row_count(), 100_000);
        assert_eq!(m.conflict_rows(0), Some(50_000..50_001));
        assert_eq!(m.row(99_999).unwrap().cells[OURS].no, 100_000);
        assert_eq!(m.result_row(99_999 + 4).unwrap().no, 100_004);
        m.resolve(0, Some(Resolution::Both));
        assert_eq!(m.result_row_count(), 100_001);
        for i in (0..100_001).step_by(997) {
            assert!(m.result_row(i).is_some());
        }
        assert!(t.elapsed() < std::time::Duration::from_secs(20));
    }
}
