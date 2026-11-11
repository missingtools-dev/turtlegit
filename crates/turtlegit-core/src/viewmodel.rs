//! UI-independent state for the F3 viewer: scroll position over a huge
//! virtual list, a small chunk cache so rows are read lazily, and the text
//! formatting of line numbers and hex offsets. The Slint model that wraps
//! these lives in the UI crate.

use std::collections::VecDeque;

/// Cache of fixed-size chunks of rows with least-recently-used eviction.
#[derive(Debug)]
pub struct ChunkCache<T> {
    chunk: usize,
    max_chunks: usize,
    /// Most recently used first: `(chunk number, rows)`.
    chunks: VecDeque<(usize, Vec<T>)>,
}

impl<T: Clone> ChunkCache<T> {
    pub fn new(chunk: usize, max_chunks: usize) -> Self {
        Self {
            chunk: chunk.max(1),
            max_chunks: max_chunks.max(1),
            chunks: VecDeque::new(),
        }
    }

    /// Row `idx`; on a miss `load(first_row, count)` reads the whole chunk.
    pub fn get(&mut self, idx: usize, load: impl FnOnce(usize, usize) -> Vec<T>) -> Option<T> {
        let no = idx / self.chunk;
        if let Some(pos) = self.chunks.iter().position(|(n, _)| *n == no) {
            if pos != 0 {
                let c = self.chunks.remove(pos)?;
                self.chunks.push_front(c);
            }
        } else {
            let rows = load(no * self.chunk, self.chunk);
            self.chunks.push_front((no, rows));
            self.chunks.truncate(self.max_chunks);
        }
        self.chunks.front()?.1.get(idx % self.chunk).cloned()
    }

    /// Number of chunks currently held.
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
    }
}

/// Scroll window over `total` rows showing `visible` rows from `top`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ViewState {
    pub total: u64,
    pub top: u64,
    pub visible: usize,
}

impl ViewState {
    pub fn new(total: u64, visible: usize) -> Self {
        let mut s = Self {
            total,
            top: 0,
            visible,
        };
        s.clamp();
        s
    }

    fn max_top(&self) -> u64 {
        self.total.saturating_sub(self.visible as u64)
    }

    fn clamp(&mut self) {
        self.top = self.top.min(self.max_top());
    }

    pub fn set_total(&mut self, total: u64) {
        self.total = total;
        self.clamp();
    }

    pub fn set_visible(&mut self, visible: usize) {
        self.visible = visible;
        self.clamp();
    }

    /// Rows that actually exist in the window.
    pub fn shown_rows(&self) -> usize {
        (self.total - self.top.min(self.total)).min(self.visible as u64) as usize
    }

    pub fn scroll_by(&mut self, delta: i64) {
        self.top = self.top.saturating_add_signed(delta);
        self.clamp();
    }

    pub fn page(&mut self, forward: bool) {
        let step = self.visible.saturating_sub(1).max(1) as i64;
        self.scroll_by(if forward { step } else { -step });
    }

    pub fn home(&mut self) {
        self.top = 0;
    }

    pub fn end(&mut self) {
        self.top = self.max_top();
    }

    /// Put `row` at the top (clamped).
    pub fn go_to(&mut self, row: u64) {
        self.top = row.min(self.total.saturating_sub(1));
        self.clamp();
    }

    /// Make `row` visible; if it is off-screen, place it a third from the top.
    pub fn reveal(&mut self, row: u64) {
        if row < self.top || row >= self.top + self.visible as u64 {
            self.top = row.saturating_sub(self.visible as u64 / 3);
            self.clamp();
        }
    }

    /// Scroll position as 0..=1 (for the scrollbar thumb).
    pub fn fraction(&self) -> f64 {
        match self.max_top() {
            0 => 0.0,
            m => self.top as f64 / m as f64,
        }
    }

    pub fn set_fraction(&mut self, f: f64) {
        self.top = (f.clamp(0.0, 1.0) * self.max_top() as f64).round() as u64;
        self.clamp();
    }

    /// Visible share of the content, 0..=1 (thumb size).
    pub fn thumb_ratio(&self) -> f64 {
        if self.total == 0 {
            1.0
        } else {
            (self.visible as f64 / self.total as f64).min(1.0)
        }
    }
}

// ---- columns, wrapping and selection (all in display columns of the
// tab-expanded line; the viewer is monospace) ------------------------------

/// Tab stop width of the viewer.
pub const TAB_WIDTH: usize = 8;

/// Replace tabs by spaces up to the next tab stop.
pub fn expand_tabs(s: &str) -> String {
    if !s.contains('\t') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 16);
    let mut col = 0usize;
    for c in s.chars() {
        if c == '\t' {
            let n = TAB_WIDTH - col % TAB_WIDTH;
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push(c);
            col += 1;
        }
    }
    out
}

/// Characters `start .. start + count` of `s` (columns of an expanded line).
pub fn slice_cols(s: &str, start: usize, count: usize) -> String {
    s.chars().skip(start).take(count).collect()
}

/// Number of screen rows a line of `line_cols` columns takes when wrapped at `cols`.
pub fn wrap_rows(line_cols: usize, cols: usize) -> usize {
    line_cols.div_ceil(cols.max(1)).max(1)
}

/// Index of the character of the *raw* (tab-containing) line that sits at display
/// column `col`; columns past the end give the character count.
pub fn col_to_char_index(raw: &str, col: usize) -> usize {
    let mut c = 0usize;
    for (i, ch) in raw.chars().enumerate() {
        if c >= col {
            return i;
        }
        c += if ch == '\t' {
            TAB_WIDTH - c % TAB_WIDTH
        } else {
            1
        };
    }
    raw.chars().count()
}

/// A position in the text: line and display column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPos {
    pub line: u64,
    pub col: usize,
}

/// `(start, end)` ordered.
pub fn order_sel(a: TextPos, b: TextPos) -> (TextPos, TextPos) {
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}

/// Highlighted columns on one screen row: `line` shown from column `col0` for
/// `width` columns, with the selection `sel` (ordered or not). The end of a line
/// is a selectable cell too (the newline). Returns row-relative `(start, end)`.
pub fn sel_range_on_row(
    sel: Option<(TextPos, TextPos)>,
    line: u64,
    line_cols: usize,
    col0: usize,
    width: usize,
) -> Option<(usize, usize)> {
    let (s, e) = order_sel(sel?.0, sel?.1);
    if line < s.line || line > e.line {
        return None;
    }
    let a = if line == s.line { s.col } else { 0 };
    let b = if line == e.line { e.col } else { line_cols + 1 };
    let (lo, hi) = (a.max(col0), b.min(col0 + width));
    (lo < hi).then(|| (lo - col0, hi - col0))
}

/// Digits needed to print line numbers up to `total`.
pub fn line_number_width(total: u64) -> usize {
    total.max(1).to_string().len()
}

/// 1-based line number, right-aligned.
pub fn format_line_number(row: u64, width: usize) -> String {
    format!("{:>width$}", row + 1)
}

/// Hex digits for offsets in a file of `len` bytes (at least 8).
pub fn hex_offset_width(len: u64) -> usize {
    format!("{:x}", len.max(1)).len().max(8)
}

pub fn format_hex_offset(offset: u64, width: usize) -> String {
    format!("{offset:0width$x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_loads_once_per_chunk_and_evicts_lru() {
        let mut c: ChunkCache<usize> = ChunkCache::new(4, 2);
        let mut loads = Vec::new();
        let get = |c: &mut ChunkCache<usize>, i: usize, loads: &mut Vec<usize>| {
            c.get(i, |first, n| {
                loads.push(first);
                (first..first + n).collect()
            })
        };
        assert_eq!(get(&mut c, 5, &mut loads), Some(5));
        assert_eq!(get(&mut c, 6, &mut loads), Some(6));
        assert_eq!(loads, [4]);
        assert_eq!(get(&mut c, 0, &mut loads), Some(0));
        assert_eq!(get(&mut c, 9, &mut loads), Some(9)); // evicts chunk 1 (4..8)
        assert_eq!(c.len(), 2);
        assert_eq!(get(&mut c, 1, &mut loads), Some(1)); // chunk 0 still cached
        assert_eq!(loads, [4, 0, 8]);
        assert_eq!(get(&mut c, 4, &mut loads), Some(4)); // reload
        assert_eq!(loads, [4, 0, 8, 4]);
    }

    #[test]
    fn cache_short_last_chunk_returns_none_past_end() {
        let mut c: ChunkCache<u8> = ChunkCache::new(4, 2);
        assert_eq!(c.get(5, |_, _| vec![1, 2]), Some(2));
        assert_eq!(c.get(6, |_, _| unreachable!()), None);
        c.clear();
        assert!(c.is_empty());
    }

    #[test]
    fn scrolling_is_clamped() {
        let mut s = ViewState::new(100, 10);
        s.scroll_by(-5);
        assert_eq!(s.top, 0);
        s.scroll_by(1000);
        assert_eq!(s.top, 90);
        s.home();
        s.page(true);
        assert_eq!(s.top, 9);
        s.page(false);
        assert_eq!(s.top, 0);
        s.end();
        assert_eq!(s.top, 90);
        s.set_visible(20);
        assert_eq!(s.top, 80);
        s.go_to(500);
        assert_eq!(s.top, 80);
    }

    #[test]
    fn short_content_never_scrolls() {
        let mut s = ViewState::new(3, 10);
        s.scroll_by(5);
        s.end();
        assert_eq!(s.top, 0);
        assert_eq!(s.shown_rows(), 3);
        assert_eq!(s.fraction(), 0.0);
        assert_eq!(s.thumb_ratio(), 1.0);
        assert_eq!(ViewState::new(0, 10).shown_rows(), 0);
    }

    #[test]
    fn shown_rows_at_end_and_reveal() {
        let mut s = ViewState::new(25, 10);
        s.go_to(20);
        assert_eq!((s.top, s.shown_rows()), (15, 10));
        s.home();
        s.reveal(5);
        assert_eq!(s.top, 0); // already visible
        s.reveal(20);
        assert_eq!(s.top, 15); // 20 - 3 = 17, clamped to 15
        s.reveal(17);
        assert_eq!(s.top, 15); // visible, unchanged
        s.reveal(12);
        assert_eq!(s.top, 9);
        s.reveal(2);
        assert_eq!(s.top, 0);
    }

    #[test]
    fn fraction_roundtrip() {
        let mut s = ViewState::new(1_000_000, 50);
        s.set_fraction(0.5);
        assert_eq!(s.top, 499_975);
        assert!((s.fraction() - 0.5).abs() < 1e-6);
        s.set_fraction(2.0);
        assert_eq!(s.top, 999_950);
        assert!((s.thumb_ratio() - 5e-5).abs() < 1e-9);
    }

    #[test]
    fn number_formatting() {
        assert_eq!(line_number_width(0), 1);
        assert_eq!(line_number_width(1_000_000), 7);
        assert_eq!(format_line_number(0, 4), "   1");
        assert_eq!(format_line_number(999, 4), "1000");
        assert_eq!(hex_offset_width(100), 8);
        assert_eq!(hex_offset_width(1 << 40), 11);
        assert_eq!(format_hex_offset(255, 8), "000000ff");
    }
}

#[cfg(test)]
mod text_tests {
    use super::*;

    #[test]
    fn tabs_expand_to_stops() {
        assert_eq!(expand_tabs("a\tb"), "a       b");
        assert_eq!(expand_tabs("\tx"), "        x");
        assert_eq!(expand_tabs("plain"), "plain");
    }

    #[test]
    fn slicing_and_wrapping() {
        assert_eq!(slice_cols("héllo world", 2, 3), "llo");
        assert_eq!(slice_cols("abc", 5, 3), "");
        assert_eq!(wrap_rows(0, 10), 1);
        assert_eq!(wrap_rows(10, 10), 1);
        assert_eq!(wrap_rows(11, 10), 2);
        assert_eq!(wrap_rows(5, 0), 5);
    }

    #[test]
    fn columns_map_back_to_raw_characters() {
        // "a\tb": a at col 0, tab spans cols 1..8, b at col 8
        assert_eq!(col_to_char_index("a\tb", 0), 0);
        assert_eq!(col_to_char_index("a\tb", 1), 1);
        assert_eq!(col_to_char_index("a\tb", 8), 2);
        assert_eq!(col_to_char_index("a\tb", 9), 3);
        assert_eq!(col_to_char_index("a\tb", 500), 3);
    }

    #[test]
    fn selection_ranges_per_row() {
        let p = |line, col| TextPos { line, col };
        let sel = Some((p(2, 5), p(4, 3)));
        // first line: from col 5 to the end of line (incl. newline cell)
        assert_eq!(sel_range_on_row(sel, 2, 10, 0, 80), Some((5, 11)));
        // middle line: whole line
        assert_eq!(sel_range_on_row(sel, 3, 4, 0, 80), Some((0, 5)));
        // last line: up to col 3
        assert_eq!(sel_range_on_row(sel, 4, 10, 0, 80), Some((0, 3)));
        assert_eq!(sel_range_on_row(sel, 1, 10, 0, 80), None);
        assert_eq!(sel_range_on_row(sel, 5, 10, 0, 80), None);
        // reversed anchor/head is the same selection
        assert_eq!(
            sel_range_on_row(Some((p(4, 3), p(2, 5))), 2, 10, 0, 80),
            Some((5, 11))
        );
        // scrolled / wrapped row showing columns 20..30 of the line
        assert_eq!(
            sel_range_on_row(Some((p(0, 22), p(0, 26))), 0, 100, 20, 10),
            Some((2, 6))
        );
        assert_eq!(
            sel_range_on_row(Some((p(0, 22), p(0, 26))), 0, 100, 30, 10),
            None
        );
        // empty selection highlights nothing
        assert_eq!(
            sel_range_on_row(Some((p(1, 2), p(1, 2))), 1, 10, 0, 80),
            None
        );
        assert_eq!(sel_range_on_row(None, 1, 10, 0, 80), None);
    }
}
