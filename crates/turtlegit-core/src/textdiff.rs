//! Text diffing for the diff view (step 0.4b) and, later, the merge editor.
//!
//! Pure Rust, no UI. Given `old` and `new` text it produces:
//!
//! * [`TextDiff::rows`]: side-by-side aligned rows ([`DiffRow`]) with intra-line
//!   (word-level) changed ranges on [`RowKind::Replace`] rows,
//! * [`TextDiff::unified`]: the same content as one inline list ([`UnifiedRow`]),
//!   git style (a changed block is all deletions followed by all insertions),
//! * [`TextDiff::hunks`] and [`change_blocks`]: change-block boundaries for
//!   next/previous-change navigation,
//! * [`fold_equal_runs`]: collapses long runs of equal rows to `context` lines
//!   plus a fold marker ([`FoldItem::Fold`]); works on both row lists.
//!
//! # Conventions
//! * Lines are split on `\n`; a trailing `\r` is stripped (CRLF), so line-ending
//!   differences alone never show as changes. A missing final newline is reported
//!   through [`TextDiff::old_no_final_newline`] / [`TextDiff::new_no_final_newline`].
//! * Tabs are expanded to [`DiffOptions::tab_width`] columns in cell text, so one
//!   `char` is one monospace column (wide/combining characters are not special-cased).
//!   Changed ranges in [`DiffCell::changes`] are **char (column) ranges** into
//!   [`DiffCell::text`].
//! * Lines longer than [`DiffOptions::max_line_chars`] are truncated with `…`.
//!   Intra-line highlighting is skipped for lines longer than
//!   [`DiffOptions::max_intraline_chars`] (the row background still marks them).
//!
//! # Reuse by the 3-way merge editor (Phase 3)
//! The merge editor can diff `base` against `ours` and `base` against `theirs`
//! with [`diff`]. Both results use the *old* (base) line numbers on the left, and
//! [`TextDiff::ops`] exposes the raw line-level [`LineOp`]s (old range / new range),
//! so a diff3 pass can align the two op lists on base line indices to find
//! non-overlapping changes and conflicts. Cells, intra-line ranges, hunks and
//! folding are reusable unchanged for each of the panes.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::Duration;

use similar::{Algorithm, ChangeTag, DiffOp, TextDiff as Similar};

/// What a row represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowKind {
    Equal,
    Insert,
    Delete,
    Replace,
}

impl RowKind {
    /// True for every kind except [`RowKind::Equal`].
    pub fn is_change(self) -> bool {
        self != RowKind::Equal
    }
}

/// One line of one side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffCell {
    /// 1-based line number in the original text.
    pub line_no: usize,
    /// Display text (tabs expanded, CR stripped, possibly truncated).
    pub text: String,
    /// Changed char (column) ranges inside `text`; empty unless word-level
    /// highlighting applies (Replace rows). Sorted and non-overlapping.
    pub changes: Vec<Range<usize>>,
}

/// One side-by-side row. Equal rows have both cells, Insert only `right`,
/// Delete only `left`, Replace both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRow {
    pub left: Option<DiffCell>,
    pub right: Option<DiffCell>,
    pub kind: RowKind,
}

/// Row of the unified (inline) view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedRow {
    /// Only `Equal`, `Insert` or `Delete`.
    pub kind: RowKind,
    pub old_no: Option<usize>,
    pub new_no: Option<usize>,
    pub text: String,
    pub changes: Vec<Range<usize>>,
}

/// Line-level operation, the raw material for diff3-style merging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineOp {
    pub kind: RowKind,
    /// 0-based line range in the old text (empty for Insert).
    pub old: Range<usize>,
    /// 0-based line range in the new text (empty for Delete).
    pub new: Range<usize>,
}

/// A contiguous block of changed rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// Row indices into [`TextDiff::rows`].
    pub rows: Range<usize>,
    /// 0-based line ranges in old/new text covered by the hunk.
    pub old: Range<usize>,
    pub new: Range<usize>,
}

impl Hunk {
    /// `@@ -a,b +c,d @@` header, git convention (start is 1-based, or the line
    /// before the gap when the range is empty).
    pub fn header(&self) -> String {
        fn part(r: &Range<usize>) -> String {
            let len = r.end - r.start;
            let start = if len == 0 { r.start } else { r.start + 1 };
            format!("{start},{len}")
        }
        format!("@@ -{} +{} @@", part(&self.old), part(&self.new))
    }
}

/// Tuning knobs; `Default` is what the UI uses.
#[derive(Debug, Clone)]
pub struct DiffOptions {
    /// Columns per tab in cell text; 0 keeps tabs untouched.
    pub tab_width: usize,
    /// Compute word-level highlights for Replace rows.
    pub intraline: bool,
    /// Skip word highlighting for lines longer than this many chars.
    pub max_intraline_chars: usize,
    /// Truncate cell text beyond this many chars (adds `…`).
    pub max_line_chars: usize,
    /// Give up exact minimality after this long (result stays a valid diff).
    pub timeout: Duration,
    /// Treat lines that differ only in whitespace as equal (like `git diff -w`). The cells
    /// keep each side's real text.
    pub ignore_whitespace: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        DiffOptions {
            tab_width: 4,
            intraline: true,
            max_intraline_chars: 2_000,
            max_line_chars: 20_000,
            timeout: Duration::from_secs(2),
            ignore_whitespace: false,
        }
    }
}

/// Full result of [`diff`].
#[derive(Debug, Clone, Default)]
pub struct TextDiff {
    pub rows: Vec<DiffRow>,
    pub ops: Vec<LineOp>,
    pub old_line_count: usize,
    pub new_line_count: usize,
    pub old_no_final_newline: bool,
    pub new_no_final_newline: bool,
}

/// Item of a folded row list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldItem {
    /// Show the row with this index.
    Row(usize),
    /// `len` equal rows starting at row `start` are hidden. `start` identifies the
    /// fold; the start of the whole equal run is the key for the `expanded` set
    /// of [`fold_equal_runs`] (see [`FoldItem::run_start`]).
    Fold {
        start: usize,
        len: usize,
        run_start: usize,
    },
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    body.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

fn display_text(line: &str, o: &DiffOptions) -> String {
    let mut out = String::with_capacity(line.len());
    let mut col = 0usize;
    for ch in line.chars() {
        if col >= o.max_line_chars {
            out.push('…');
            break;
        }
        if ch == '\t' && o.tab_width > 0 {
            let n = o.tab_width - col % o.tab_width;
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push(ch);
            col += 1;
        }
    }
    out
}

fn cell(line_no: usize, line: &str, o: &DiffOptions) -> DiffCell {
    DiffCell {
        line_no,
        text: display_text(line, o),
        changes: Vec::new(),
    }
}

/// Word-level changed ranges (char units) for a pair of display strings.
fn intraline(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let d = Similar::configure()
        .algorithm(Algorithm::Myers)
        .diff_unicode_words(old, new);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let (mut ia, mut ib) = (0usize, 0usize);
    let push = |v: &mut Vec<Range<usize>>, s: usize, e: usize| match v.last_mut() {
        Some(last) if last.end == s => last.end = e,
        _ => v.push(s..e),
    };
    for ch in d.iter_all_changes() {
        let n = ch.value().chars().count();
        match ch.tag() {
            ChangeTag::Equal => {
                ia += n;
                ib += n;
            }
            ChangeTag::Delete => {
                push(&mut a, ia, ia + n);
                ia += n;
            }
            ChangeTag::Insert => {
                push(&mut b, ib, ib + n);
                ib += n;
            }
        }
    }
    (a, b)
}

/// Above this many (trimmed) lines the line diff splits at unique-line anchors first.
const LARGE_INPUT_LINES: usize = 20_000;

/// Unique-line anchors (pairs of equal lines that occur exactly once on both
/// sides), reduced to the longest increasing chain: the Patience idea.
fn unique_anchors(a: &[u32], b: &[u32]) -> Vec<(usize, usize)> {
    let n = a.iter().chain(b).max().map_or(0, |m| *m as usize + 1);
    // (count in a, pos in a, count in b, pos in b)
    let mut info = vec![(0u32, 0usize, 0u32, 0usize); n];
    for (i, &id) in a.iter().enumerate() {
        let e = &mut info[id as usize];
        e.0 += 1;
        e.1 = i;
    }
    for (j, &id) in b.iter().enumerate() {
        let e = &mut info[id as usize];
        e.2 += 1;
        e.3 = j;
    }
    let pairs: Vec<(usize, usize)> = a
        .iter()
        .filter_map(|&id| {
            let e = info[id as usize];
            (e.0 == 1 && e.2 == 1).then_some((e.1, e.3))
        })
        .collect();
    // longest increasing subsequence on the b positions
    let mut tails: Vec<usize> = Vec::new(); // index into pairs
    let mut prev = vec![usize::MAX; pairs.len()];
    for (k, &(_, pb)) in pairs.iter().enumerate() {
        let pos = tails.partition_point(|&t| pairs[t].1 < pb);
        if pos > 0 {
            prev[k] = tails[pos - 1];
        }
        if pos == tails.len() {
            tails.push(k);
        } else {
            tails[pos] = k;
        }
    }
    let mut out = Vec::with_capacity(tails.len());
    let mut k = tails.last().copied();
    while let Some(i) = k {
        out.push(pairs[i]);
        k = (prev[i] != usize::MAX).then_some(prev[i]);
    }
    out.reverse();
    out
}

/// Line-level diff on interned lines. Trims the common prefix/suffix, splits big
/// inputs at unique-line anchors (so Myers only runs on small gaps, keeping files
/// with many scattered changes near-linear) and returns coalesced ops.
fn line_diff(
    a: &[u32],
    b: &[u32],
    deadline: std::time::Instant,
    anchor_threshold: usize,
) -> Vec<DiffOp> {
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let max_suf = a.len().min(b.len()) - pre;
    let suf = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(max_suf)
        .take_while(|(x, y)| x == y)
        .count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let anchors = if am.len() + bm.len() > anchor_threshold {
        unique_anchors(am, bm)
    } else {
        Vec::new()
    };
    // changed regions (old range, new range), absolute indices
    let mut regions: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    let mut push = |old: Range<usize>, new: Range<usize>| match regions.last_mut() {
        Some((lo, ln)) if lo.end == old.start && ln.end == new.start => {
            lo.end = old.end;
            ln.end = new.end;
        }
        _ => regions.push((old, new)),
    };
    let mut gap = |i0: usize, i1: usize, j0: usize, j1: usize| {
        if i0 == i1 && j0 == j1 {
            return;
        }
        let ops = similar::capture_diff_slices_deadline(
            Algorithm::Myers,
            &am[i0..i1],
            &bm[j0..j1],
            Some(deadline),
        );
        // Walk the ops with our own cursors: only the lengths are trusted, the index
        // fields of similar's raw Myers output are not always consistent.
        let (mut oi, mut ni) = (pre + i0, pre + j0);
        for op in ops {
            let (dl, il) = match op {
                DiffOp::Equal { len, .. } => {
                    oi += len;
                    ni += len;
                    continue;
                }
                DiffOp::Delete { old_len, .. } => (old_len, 0),
                DiffOp::Insert { new_len, .. } => (0, new_len),
                DiffOp::Replace {
                    old_len, new_len, ..
                } => (old_len, new_len),
            };
            push(oi..oi + dl, ni..ni + il);
            oi += dl;
            ni += il;
        }
    };
    let (mut ci, mut cj) = (0, 0);
    for &(ai, bj) in &anchors {
        gap(ci, ai, cj, bj);
        ci = ai + 1;
        cj = bj + 1;
    }
    gap(ci, am.len(), cj, bm.len());

    let mut out = Vec::with_capacity(regions.len() * 2 + 1);
    let (mut oi, mut ni) = (0usize, 0usize);
    for (o, n) in regions {
        if o.start > oi {
            out.push(DiffOp::Equal {
                old_index: oi,
                new_index: ni,
                len: o.start - oi,
            });
        }
        out.push(match (o.is_empty(), n.is_empty()) {
            (false, true) => DiffOp::Delete {
                old_index: o.start,
                old_len: o.len(),
                new_index: n.start,
            },
            (true, false) => DiffOp::Insert {
                old_index: o.start,
                new_index: n.start,
                new_len: n.len(),
            },
            _ => DiffOp::Replace {
                old_index: o.start,
                old_len: o.len(),
                new_index: n.start,
                new_len: n.len(),
            },
        });
        oi = o.end;
        ni = n.end;
    }
    if oi < a.len() {
        out.push(DiffOp::Equal {
            old_index: oi,
            new_index: ni,
            len: a.len() - oi,
        });
    }
    out
}

/// Diff with default options.
pub fn diff(old: &str, new: &str) -> TextDiff {
    diff_with(old, new, &DiffOptions::default())
}

/// Diff with explicit options.
pub fn diff_with<'a>(old: &'a str, new: &'a str, o: &DiffOptions) -> TextDiff {
    let a = split_lines(old);
    let b = split_lines(new);
    let mut res = TextDiff {
        old_line_count: a.len(),
        new_line_count: b.len(),
        old_no_final_newline: !old.is_empty() && !old.ends_with('\n'),
        new_no_final_newline: !new.is_empty() && !new.ends_with('\n'),
        ..Default::default()
    };
    let sim_ops = if a.is_empty() && b.is_empty() {
        Vec::new()
    } else {
        // Intern lines to integers: comparing u32 is far cheaper than strings, which
        // matters for Myers on large inputs with many changes.
        fn intern<'x>(ids: &mut HashMap<&'x str, u32>, lines: &[&'x str]) -> Vec<u32> {
            lines
                .iter()
                .map(|l| {
                    let next = ids.len() as u32;
                    *ids.entry(*l).or_insert(next)
                })
                .collect()
        }
        let squash = |lines: &[&str]| -> Vec<String> {
            lines
                .iter()
                .map(|l| l.chars().filter(|c| !c.is_whitespace()).collect())
                .collect()
        };
        let (na, nb) = if o.ignore_whitespace {
            (squash(&a), squash(&b))
        } else {
            (Vec::new(), Vec::new())
        };
        let (ka, kb): (Vec<&str>, Vec<&str>) = if o.ignore_whitespace {
            (
                na.iter().map(String::as_str).collect(),
                nb.iter().map(String::as_str).collect(),
            )
        } else {
            (a.clone(), b.clone())
        };
        let mut ids: HashMap<&str, u32> = HashMap::with_capacity(a.len() + b.len());
        let ia = intern(&mut ids, &ka);
        let ib = intern(&mut ids, &kb);
        line_diff(
            &ia,
            &ib,
            std::time::Instant::now() + o.timeout,
            LARGE_INPUT_LINES,
        )
    };
    res.rows.reserve(a.len().max(b.len()));
    for op in sim_ops {
        match op {
            DiffOp::Equal {
                old_index,
                new_index,
                len,
            } => {
                res.ops.push(LineOp {
                    kind: RowKind::Equal,
                    old: old_index..old_index + len,
                    new: new_index..new_index + len,
                });
                for i in 0..len {
                    res.rows.push(DiffRow {
                        left: Some(cell(old_index + i + 1, a[old_index + i], o)),
                        right: Some(cell(new_index + i + 1, b[new_index + i], o)),
                        kind: RowKind::Equal,
                    });
                }
            }
            DiffOp::Delete {
                old_index,
                old_len,
                new_index,
            } => {
                res.ops.push(LineOp {
                    kind: RowKind::Delete,
                    old: old_index..old_index + old_len,
                    new: new_index..new_index,
                });
                for i in 0..old_len {
                    res.rows.push(DiffRow {
                        left: Some(cell(old_index + i + 1, a[old_index + i], o)),
                        right: None,
                        kind: RowKind::Delete,
                    });
                }
            }
            DiffOp::Insert {
                old_index,
                new_index,
                new_len,
            } => {
                res.ops.push(LineOp {
                    kind: RowKind::Insert,
                    old: old_index..old_index,
                    new: new_index..new_index + new_len,
                });
                for i in 0..new_len {
                    res.rows.push(DiffRow {
                        left: None,
                        right: Some(cell(new_index + i + 1, b[new_index + i], o)),
                        kind: RowKind::Insert,
                    });
                }
            }
            DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => {
                res.ops.push(LineOp {
                    kind: RowKind::Replace,
                    old: old_index..old_index + old_len,
                    new: new_index..new_index + new_len,
                });
                for i in 0..old_len.max(new_len) {
                    let mut left =
                        (i < old_len).then(|| cell(old_index + i + 1, a[old_index + i], o));
                    let mut right =
                        (i < new_len).then(|| cell(new_index + i + 1, b[new_index + i], o));
                    let kind = match (&left, &right) {
                        (Some(_), Some(_)) => RowKind::Replace,
                        (Some(_), None) => RowKind::Delete,
                        _ => RowKind::Insert,
                    };
                    if let (true, Some(l), Some(r)) = (o.intraline, left.as_mut(), right.as_mut()) {
                        if l.text.chars().count() <= o.max_intraline_chars
                            && r.text.chars().count() <= o.max_intraline_chars
                        {
                            (l.changes, r.changes) = intraline(&l.text, &r.text);
                        }
                    }
                    res.rows.push(DiffRow { left, right, kind });
                }
            }
        }
    }
    res
}

impl TextDiff {
    /// True when the two texts have identical lines.
    pub fn is_identical(&self) -> bool {
        self.rows.iter().all(|r| r.kind == RowKind::Equal)
    }

    /// Number of changed rows (non-Equal) in the side-by-side list.
    pub fn changed_rows(&self) -> usize {
        self.rows.iter().filter(|r| r.kind.is_change()).count()
    }

    /// Kinds of the side-by-side rows (input for [`fold_equal_runs`]).
    pub fn row_kinds(&self) -> Vec<RowKind> {
        self.rows.iter().map(|r| r.kind).collect()
    }

    /// Change blocks of the side-by-side rows, with their line ranges.
    pub fn hunks(&self) -> Vec<Hunk> {
        change_blocks(&self.row_kinds())
            .into_iter()
            .map(|rows| {
                let range_of = |side: fn(&DiffRow) -> &Option<DiffCell>| {
                    let mut it = self.rows[rows.clone()]
                        .iter()
                        .filter_map(|r| side(r).as_ref().map(|c| c.line_no));
                    let first = it.next()?;
                    let last = it.next_back().unwrap_or(first);
                    Some(first - 1..last)
                };
                let before = |side: fn(&DiffRow) -> &Option<DiffCell>| {
                    self.rows[..rows.start]
                        .iter()
                        .rev()
                        .find_map(|r| side(r).as_ref().map(|c| c.line_no))
                        .unwrap_or(0)
                };
                let old = range_of(|r| &r.left).unwrap_or_else(|| {
                    let p = before(|r| &r.left);
                    p..p
                });
                let new = range_of(|r| &r.right).unwrap_or_else(|| {
                    let p = before(|r| &r.right);
                    p..p
                });
                Hunk { rows, old, new }
            })
            .collect()
    }

    /// Inline representation: Equal rows once, each change block as all
    /// deletions followed by all insertions.
    pub fn unified(&self) -> Vec<UnifiedRow> {
        let mut out = Vec::with_capacity(self.rows.len() + self.changed_rows());
        let mut i = 0;
        while i < self.rows.len() {
            let r = &self.rows[i];
            if let (RowKind::Equal, Some(l), Some(rt)) = (r.kind, &r.left, &r.right) {
                out.push(UnifiedRow {
                    kind: RowKind::Equal,
                    old_no: Some(l.line_no),
                    new_no: Some(rt.line_no),
                    text: rt.text.clone(),
                    changes: Vec::new(),
                });
                i += 1;
                continue;
            }
            let mut j = i;
            while j < self.rows.len() && self.rows[j].kind.is_change() {
                j += 1;
            }
            for r in &self.rows[i..j] {
                if let Some(l) = &r.left {
                    out.push(UnifiedRow {
                        kind: RowKind::Delete,
                        old_no: Some(l.line_no),
                        new_no: None,
                        text: l.text.clone(),
                        changes: l.changes.clone(),
                    });
                }
            }
            for r in &self.rows[i..j] {
                if let Some(c) = &r.right {
                    out.push(UnifiedRow {
                        kind: RowKind::Insert,
                        old_no: None,
                        new_no: Some(c.line_no),
                        text: c.text.clone(),
                        changes: c.changes.clone(),
                    });
                }
            }
            i = j;
        }
        out
    }
}

/// Contiguous runs of non-Equal kinds, as index ranges. Works on any row list
/// (side-by-side or unified); the start of each range is the target for
/// next/previous-change navigation.
pub fn change_blocks(kinds: &[RowKind]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, k) in kinds.iter().enumerate() {
        match (k.is_change(), start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                out.push(s..i);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        out.push(s..kinds.len());
    }
    out
}

/// Collapse long runs of Equal rows. Each run keeps `context` rows next to a
/// change (none on the outer side of the first/last run) and, if at least two
/// rows would be hidden, the rest becomes one [`FoldItem::Fold`]. Runs whose
/// start index is in `expanded` stay open. A list without any change is returned
/// unfolded.
pub fn fold_equal_runs(
    kinds: &[RowKind],
    context: usize,
    expanded: &HashSet<usize>,
) -> Vec<FoldItem> {
    let n = kinds.len();
    let mut out = Vec::with_capacity(n.min(4096));
    if !kinds.iter().any(|k| k.is_change()) {
        out.extend((0..n).map(FoldItem::Row));
        return out;
    }
    let mut i = 0;
    while i < n {
        if kinds[i].is_change() {
            out.push(FoldItem::Row(i));
            i += 1;
            continue;
        }
        let s = i;
        while i < n && !kinds[i].is_change() {
            i += 1;
        }
        let e = i;
        let head = if s == 0 { 0 } else { context };
        let tail = if e == n { 0 } else { context };
        let hidden = (e - s).saturating_sub(head + tail);
        if hidden < 2 || expanded.contains(&s) {
            out.extend((s..e).map(FoldItem::Row));
        } else {
            out.extend((s..s + head).map(FoldItem::Row));
            out.push(FoldItem::Fold {
                start: s + head,
                len: hidden,
                run_start: s,
            });
            out.extend((e - tail..e).map(FoldItem::Row));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(d: &TextDiff) -> Vec<RowKind> {
        d.row_kinds()
    }

    #[test]
    fn empty_inputs() {
        let d = diff("", "");
        assert!(d.rows.is_empty() && d.is_identical() && d.hunks().is_empty());
        let d = diff("", "a\nb\n");
        assert_eq!(kinds(&d), vec![RowKind::Insert; 2]);
        assert!(d.rows[0].left.is_none());
        let d = diff("a\n", "");
        assert_eq!(kinds(&d), vec![RowKind::Delete]);
        assert_eq!(d.new_line_count, 0);
    }

    #[test]
    fn equal_and_numbers() {
        let d = diff("a\nb\nc\n", "a\nb\nc\n");
        assert!(d.is_identical());
        assert_eq!(d.rows[2].left.as_ref().unwrap().line_no, 3);
        assert_eq!(d.rows[2].right.as_ref().unwrap().text, "c");
    }

    #[test]
    fn insert_delete_replace() {
        let d = diff("a\nb\nc\n", "a\nX\nc\nd\n");
        assert_eq!(
            kinds(&d),
            vec![
                RowKind::Equal,
                RowKind::Replace,
                RowKind::Equal,
                RowKind::Insert
            ]
        );
        let d = diff("a\nb\nc\n", "a\nc\n");
        assert_eq!(
            kinds(&d),
            vec![RowKind::Equal, RowKind::Delete, RowKind::Equal]
        );
        assert_eq!(d.rows[1].left.as_ref().unwrap().line_no, 2);
    }

    #[test]
    fn replace_unequal_blocks_pad_with_insert_or_delete() {
        let d = diff("a\nb\n", "x\ny\nz\n");
        assert_eq!(
            kinds(&d),
            vec![RowKind::Replace, RowKind::Replace, RowKind::Insert]
        );
        let d = diff("x\ny\nz\n", "a\nb\n");
        assert_eq!(
            kinds(&d),
            vec![RowKind::Replace, RowKind::Replace, RowKind::Delete]
        );
    }

    #[test]
    fn word_level_ranges() {
        let d = diff("let foo = 1;\n", "let bar = 1;\n");
        let r = &d.rows[0];
        assert_eq!(r.kind, RowKind::Replace);
        assert_eq!(r.left.as_ref().unwrap().changes, vec![4..7]);
        assert_eq!(r.right.as_ref().unwrap().changes, vec![4..7]);
        let d = diff("a b\n", "a x b\n");
        let r = &d.rows[0];
        assert!(r.left.as_ref().unwrap().changes.is_empty());
        assert!(!r.right.as_ref().unwrap().changes.is_empty());
    }

    #[test]
    fn word_ranges_are_char_not_byte_units() {
        let d = diff("héllo wörld\n", "héllo wxrld\n");
        let l = d.rows[0].left.as_ref().unwrap();
        let text: Vec<char> = l.text.chars().collect();
        let r = &l.changes[0];
        assert_eq!(text[r.clone()].iter().collect::<String>(), "wörld");
    }

    #[test]
    fn crlf_is_ignored_and_stripped() {
        let d = diff("a\r\nb\r\n", "a\nb\n");
        assert!(d.is_identical());
        assert_eq!(d.rows[0].left.as_ref().unwrap().text, "a");
    }

    #[test]
    fn no_trailing_newline() {
        let d = diff("a\nb", "a\nb\n");
        assert!(d.is_identical());
        assert!(d.old_no_final_newline && !d.new_no_final_newline);
        let d = diff("a\nb", "a\nc");
        assert_eq!(d.rows[1].kind, RowKind::Replace);
    }

    #[test]
    fn blank_lines_are_lines() {
        let d = diff("a\n\nb\n", "a\nb\n");
        assert_eq!(
            kinds(&d),
            vec![RowKind::Equal, RowKind::Delete, RowKind::Equal]
        );
        assert_eq!(d.rows[1].left.as_ref().unwrap().text, "");
        assert_eq!(diff("\n", "").rows.len(), 1);
    }

    #[test]
    fn tabs_expand_to_columns() {
        let d = diff("\tx\n", "\ty\n");
        assert_eq!(d.rows[0].left.as_ref().unwrap().text, "    x");
        assert_eq!(d.rows[0].left.as_ref().unwrap().changes, vec![4..5]);
        let o = DiffOptions {
            tab_width: 0,
            ..Default::default()
        };
        assert_eq!(
            diff_with("\tx\n", "\tx\n", &o).rows[0]
                .left
                .as_ref()
                .unwrap()
                .text,
            "\tx"
        );
        assert_eq!(display_text("a\tb", &DiffOptions::default()), "a   b");
    }

    #[test]
    fn very_long_lines_are_truncated_and_skip_word_diff() {
        let long_a = "a ".repeat(50_000);
        let long_b = "b ".repeat(50_000);
        let d = diff(&format!("{long_a}\n"), &format!("{long_b}\n"));
        let l = d.rows[0].left.as_ref().unwrap();
        assert_eq!(l.text.chars().count(), 20_001);
        assert!(l.text.ends_with('…'));
        assert!(l.changes.is_empty());
        assert_eq!(d.rows[0].kind, RowKind::Replace);
    }

    #[test]
    fn hunks_and_headers() {
        let d = diff("a\nb\nc\nd\ne\n", "a\nB\nc\nd\ne\nf\n");
        let h = d.hunks();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].rows, 1..2);
        assert_eq!(h[0].header(), "@@ -2,1 +2,1 @@");
        assert_eq!(h[1].rows, 5..6);
        assert_eq!(h[1].header(), "@@ -5,0 +6,1 @@");
        let d = diff("a\nb\n", "a\n");
        assert_eq!(d.hunks()[0].header(), "@@ -2,1 +1,0 @@");
    }

    #[test]
    fn change_blocks_edges() {
        use RowKind::*;
        assert_eq!(change_blocks(&[]), Vec::<Range<usize>>::new());
        assert_eq!(
            change_blocks(&[Insert, Delete, Equal, Replace]),
            vec![0..2, 3..4]
        );
        assert_eq!(change_blocks(&[Equal, Equal]), Vec::<Range<usize>>::new());
    }

    #[test]
    fn unified_groups_deletes_before_inserts() {
        let d = diff("a\nb\nc\nz\n", "a\nB\nC\nz\n");
        let u = d.unified();
        let ks: Vec<_> = u.iter().map(|r| r.kind).collect();
        assert_eq!(
            ks,
            vec![
                RowKind::Equal,
                RowKind::Delete,
                RowKind::Delete,
                RowKind::Insert,
                RowKind::Insert,
                RowKind::Equal
            ]
        );
        assert_eq!(u[1].text, "b");
        assert_eq!((u[1].old_no, u[1].new_no), (Some(2), None));
        assert_eq!((u[3].old_no, u[3].new_no), (None, Some(2)));
        assert_eq!((u[5].old_no, u[5].new_no), (Some(4), Some(4)));
    }

    #[test]
    fn fold_basic() {
        use RowKind::*;
        let mut k = vec![Equal; 20];
        k[10] = Replace;
        let none = HashSet::new();
        let f = fold_equal_runs(&k, 3, &none);
        assert_eq!(
            f[0],
            FoldItem::Fold {
                start: 0,
                len: 7,
                run_start: 0
            }
        );
        assert_eq!(f[1], FoldItem::Row(7));
        assert!(f.contains(&FoldItem::Fold {
            start: 14,
            len: 6,
            run_start: 11
        }));
        assert_eq!(f.len(), 1 + 3 + 1 + 3 + 1);
        let open: HashSet<usize> = [0].into();
        let f = fold_equal_runs(&k, 3, &open);
        assert_eq!(f[0], FoldItem::Row(0));
        assert!(matches!(
            f.last(),
            Some(FoldItem::Fold { run_start: 11, .. })
        ));
    }

    #[test]
    fn fold_small_runs_and_no_changes() {
        use RowKind::*;
        let none = HashSet::new();
        let k = [
            Insert, Equal, Equal, Equal, Equal, Equal, Equal, Equal, Insert,
        ];
        assert_eq!(fold_equal_runs(&k, 3, &none).len(), 9);
        let k = [Equal; 50];
        assert_eq!(fold_equal_runs(&k, 3, &none).len(), 50);
        assert!(fold_equal_runs(&[], 3, &none).is_empty());
    }

    #[test]
    fn fold_covers_every_row_exactly_once() {
        use RowKind::*;
        let mut k = vec![Equal; 100];
        k[0] = Insert;
        k[50] = Delete;
        k[99] = Replace;
        let f = fold_equal_runs(&k, 2, &HashSet::new());
        let mut covered = 0;
        for it in &f {
            covered += match it {
                FoldItem::Row(_) => 1,
                FoldItem::Fold { len, .. } => *len,
            };
        }
        assert_eq!(covered, 100);
    }

    #[test]
    fn ops_expose_line_ranges() {
        let d = diff("a\nb\nc\n", "a\nX\nY\nc\n");
        assert_eq!(
            d.ops[1],
            LineOp {
                kind: RowKind::Replace,
                old: 1..2,
                new: 1..3
            }
        );
    }

    #[test]
    fn large_file_is_fast() {
        let old: String = (0..100_000).map(|i| format!("line {i}\n")).collect();
        let mut new = String::with_capacity(old.len());
        for (i, l) in old.lines().enumerate() {
            match i % 5_000 {
                1 => new.push_str(&format!("{l} changed\n")),
                2 => {}
                _ => {
                    new.push_str(l);
                    new.push('\n');
                }
            }
        }
        let t = std::time::Instant::now();
        let d = diff(&old, &new);
        let u = d.unified();
        let f = fold_equal_runs(&d.row_kinds(), 3, &HashSet::new());
        let el = t.elapsed();
        assert!(d.rows.len() >= 100_000);
        assert_eq!(d.hunks().len(), 20);
        assert!(u.len() >= 100_000);
        assert!(f.len() < 2_000);
        // generous bound: debug builds are slow, this only catches quadratic behaviour
        assert!(el < Duration::from_secs(15), "took {el:?}");
    }

    #[test]
    fn line_diff_is_consistent_with_and_without_anchors() {
        let mut seed = 12345u64;
        let mut rnd = |m: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % m
        };
        for _ in 0..400 {
            let alpha = 2 + rnd(30);
            let la = rnd(40) as usize;
            let lb = rnd(40) as usize;
            let a: Vec<u32> = (0..la).map(|_| rnd(alpha) as u32).collect();
            let b: Vec<u32> = (0..lb).map(|_| rnd(alpha) as u32).collect();
            for threshold in [usize::MAX, 0] {
                let dl = std::time::Instant::now() + Duration::from_secs(5);
                let ops = line_diff(&a, &b, dl, threshold);
                let (mut oi, mut ni) = (0, 0);
                for op in &ops {
                    let (o, n) = (op.old_range(), op.new_range());
                    assert_eq!(
                        (o.start, n.start),
                        (oi, ni),
                        "ops must be contiguous: {a:?} {b:?} {ops:?} thr={threshold}"
                    );
                    if matches!(op, DiffOp::Equal { .. }) {
                        assert_eq!(a[o.clone()], b[n.clone()]);
                    } else {
                        assert!(!(o.is_empty() && n.is_empty()));
                    }
                    oi = o.end;
                    ni = n.end;
                }
                assert_eq!((oi, ni), (a.len(), b.len()));
            }
        }
    }

    #[test]
    fn many_changes_in_large_file_stay_exact() {
        // every 40th line changes: ~7.5k changed lines in 100k
        let mut old = String::new();
        let mut new = String::new();
        for i in 0..100_000 {
            let l = format!("fn item_{i}(x: i32) -> i32 {{ x + {i} }}\n");
            old.push_str(&l);
            match i % 40 {
                5 => new.push_str(&l.replace("x + ", "x * ")),
                6 => {}
                7 => {
                    new.push_str(&l);
                    new.push_str("inserted\n");
                }
                _ => new.push_str(&l),
            }
        }
        let t = std::time::Instant::now();
        let d = diff(&old, &new);
        let el = t.elapsed();
        assert!(el < Duration::from_secs(10), "took {el:?}");
        let equal = d.rows.iter().filter(|r| r.kind == RowKind::Equal).count();
        // an exact diff keeps all untouched lines equal (a timed-out one degrades to replace-all)
        assert_eq!(equal, 100_000 - 2_500 * 3 + 2_500);
        assert_eq!(d.hunks().len(), 5_000);
    }

    #[test]
    fn completely_different_large_input_terminates() {
        let a: String = (0..20_000).map(|i| format!("a{i}\n")).collect();
        let b: String = (0..20_000).map(|i| format!("b{i}\n")).collect();
        let t = std::time::Instant::now();
        let d = diff(&a, &b);
        assert_eq!(d.rows.len(), 20_000);
        assert!(t.elapsed() < Duration::from_secs(15));
    }
}
