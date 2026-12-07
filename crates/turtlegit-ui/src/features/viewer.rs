//! F3 View (step 1.5): built-in read-only viewer, text or hex.
//!
//! `file.view` (F3) opens a window for the cursor file. Text mode is backed by
//! `viewer::LineIndex` (built on the task runner, cancellable) and hex mode by
//! `viewer::hex_rows`. The window shows only the visible rows: [`LazyRows`] is a
//! `slint::Model` that fetches rows through a small chunk cache, so memory and
//! latency do not depend on the file size.
//!
//! Keys in the viewer: Up/Down/PageUp/PageDown/Home/End, Space, mouse wheel and
//! scrollbar; Ctrl+F find, F3 / Shift+F3 next / previous match (F3 closes when
//! there is no search yet), Ctrl+G go to line (offset in hex mode), H or Tab
//! toggles hex/text, L toggles line numbers, Esc or Q closes.
//!
//! Long lines: Left/Right (Shift: faster), Shift+wheel or the bottom scrollbar scroll
//! horizontally; the "Wrap" button or W wraps lines instead (text mode). Text is
//! selected with the mouse (Shift+click extends), Ctrl+A selects everything and
//! Ctrl+C copies the selection to the clipboard.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Model, ModelNotify, ModelRc, ModelTracker, Weak};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, ActionResult, Key, KeyBinding,
};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::{TaskHandle, TaskOutcome, TaskRunner};
use turtlegit_core::viewer::{hex_row_count, hex_rows, is_binary_file, HexRow, LineIndex};
use turtlegit_core::viewmodel::{
    col_to_char_index, expand_tabs, format_hex_offset, format_line_number, hex_offset_width,
    line_number_width, order_sel, sel_range_on_row, slice_cols, wrap_rows, ChunkCache, TextPos,
    ViewState,
};

use crate::app::AppHandle;
use crate::{ViewerRow, ViewerWindow};

pub const VIEW: ActionId = ActionId("file.view");

const HEX_WIDTH: usize = 16;
/// Rows per cache chunk and chunks kept: a few screens' worth.
const CHUNK_ROWS: usize = 128;
const MAX_CHUNKS: usize = 8;
/// Longest text one copy may produce.
const MAX_COPY_BYTES: usize = 16 << 20;
/// Width of a hex row in columns (see [`hex_row_text`]) plus the offset gutter.
const HEX_COLS: usize = HEX_WIDTH * 3 + 2 + HEX_WIDTH + 2;
/// Wrap mode is remembered for the next viewer window.
static WRAP_DEFAULT: AtomicBool = AtomicBool::new(false);

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let hub = app.admin.clone();
    let sftp = app.sftp.clone();
    let app = app.clone();
    let action = Action::new(VIEW, "View", move |ctx| view_cursor(&app, ctx))
        .with_shortcut(KeyBinding::plain(Key::F(3)))
        // protected files of an administrator tab cannot be probed from here
        .enabled_when(move |ctx| {
            ((hub.is_admin(ctx.active_pane) || sftp.is_remote(ctx.active_pane))
                && ctx.cursor.is_some())
                || is_viewable(ctx)
        });
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {VIEW}: {e}");
    }
}

/// The cursor is a regular file (symlinks to files count; directories do not).
pub fn is_viewable(ctx: &ActionContext) -> bool {
    ctx.cursor
        .as_deref()
        .is_some_and(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file()))
}

fn view_cursor(app: &AppHandle, ctx: &ActionContext) -> ActionResult {
    let path = ctx
        .cursor
        .clone()
        .ok_or_else(|| ActionError::Failed("no file under the cursor".into()))?;
    if let Some(session) = app.admin.session(ctx.active_pane) {
        crate::features::admin_files::view(app, session, path);
        return Ok(());
    }
    if let Some(session) = app.sftp.session(ctx.active_pane) {
        let label = session.target.display();
        crate::features::sftp_files::view(app, Arc::new(session.client.clone()), label, path);
        return Ok(());
    }
    open_viewer(app, &path).map_err(|e| {
        let msg = format!("Cannot view {}: {e}", path.display());
        app.set_status(msg.clone());
        ActionError::Failed(msg)
    })
}

// ------------------------------------------------------------ pure logic ---

/// First line to search from for next/previous, given the last match.
pub fn find_start(
    forward: bool,
    last: Option<usize>,
    top: u64,
    visible: usize,
    lines: usize,
) -> usize {
    if lines == 0 {
        return 0;
    }
    let on_screen = |m: usize| (m as u64) >= top && (m as u64) < top + visible as u64;
    match (last, forward) {
        (Some(m), true) if on_screen(m) => (m + 1) % lines,
        (Some(m), false) if on_screen(m) => m.checked_sub(1).unwrap_or(lines - 1),
        (_, true) => (top as usize).min(lines - 1),
        (_, false) => (top as usize).checked_sub(1).unwrap_or(lines - 1),
    }
}

/// Row to scroll to for a Ctrl+G entry: 1-based line number, or a hex byte
/// offset (optionally `0x`-prefixed) in hex mode.
pub fn parse_goto(input: &str, hex: bool) -> Option<u64> {
    let t = input.trim();
    if hex {
        let t = t.trim_start_matches("0x").trim_start_matches("0X");
        u64::from_str_radix(t, 16)
            .ok()
            .map(|o| o / HEX_WIDTH as u64)
    } else {
        t.parse::<u64>().ok().filter(|n| *n >= 1).map(|n| n - 1)
    }
}

/// `48 65 6c ...  |Hello...|` with the hex part padded to a full row.
pub fn hex_row_text(row: &HexRow) -> String {
    format!(
        "{:<width$}  |{}|",
        row.hex,
        row.ascii,
        width = HEX_WIDTH * 3 - 1
    )
}

fn percent(top: u64, total: u64) -> u64 {
    if total <= 1 {
        100
    } else {
        top.min(total - 1) * 100 / (total - 1)
    }
}

/// Footer position text.
pub fn position_label(hex: bool, indexing: bool, state: &ViewState, file_len: u64) -> String {
    if hex {
        format!(
            "Offset {:x} / {:x}  {}%",
            state.top * HEX_WIDTH as u64,
            file_len,
            percent(state.top, state.total)
        )
    } else if indexing {
        "Indexing…".to_string()
    } else if state.total == 0 {
        "Empty file".to_string()
    } else {
        let last = state.top + state.shown_rows() as u64;
        format!(
            "Lines {}-{} / {}  {}%",
            state.top + 1,
            last,
            state.total,
            percent(state.top, state.total)
        )
    }
}

// ----------------------------------------------------------------- state ---

enum Msg {
    Index(Result<Arc<LineIndex>, String>),
    Found(String, Result<Option<usize>, String>),
}

struct Inner {
    path: PathBuf,
    file_len: u64,
    hex: bool,
    index: Option<Arc<LineIndex>>,
    indexing: bool,
    state: ViewState,
    /// Remembered scroll position per mode (`[text, hex]`).
    tops: [u64; 2],
    text_cache: ChunkCache<ViewerRow>,
    hex_cache: ChunkCache<ViewerRow>,
    needle: String,
    last_match: Option<usize>,
    message: String,
    tasks: Vec<TaskHandle>,
    find_task: Option<TaskHandle>,
    /// Wrap long lines instead of scrolling horizontally (text mode only).
    wrap: bool,
    /// First visible column (no wrap).
    hscroll: usize,
    /// Visible text columns / rows, reported by the window.
    cols: usize,
    vis_rows: usize,
    /// Segment (wrapped row) of line `state.top` shown first, in wrap mode.
    top_seg: usize,
    /// Rows of the window in wrap mode, rebuilt on every refresh.
    wrap_win: Vec<WinRow>,
    /// Width of the widest line in columns (upper bound).
    max_cols: usize,
    /// Selection: anchor and head.
    sel: Option<(TextPos, TextPos)>,
}

/// One screen row in wrap mode.
struct WinRow {
    line: u64,
    col0: usize,
    row: ViewerRow,
}

impl Inner {
    /// Wrapping applies to an indexed text view.
    fn eff_wrap(&self) -> bool {
        self.wrap && !self.hex && self.index.is_some()
    }

    /// `state.visible` is the screen rows, except in wrap mode where `top` is a
    /// line number that may go up to the last line.
    fn sync_visible(&mut self) {
        let v = if self.eff_wrap() { 1 } else { self.vis_rows };
        self.state.set_visible(v);
        self.recalc_max_cols();
        self.set_hscroll(self.hscroll);
    }

    fn recalc_max_cols(&mut self) {
        self.max_cols = if self.hex {
            HEX_COLS
        } else {
            self.index.as_ref().map_or(0, |ix| ix.max_line_len())
        };
    }

    fn set_hscroll(&mut self, v: usize) {
        let max = if self.eff_wrap() {
            0
        } else {
            self.max_cols.saturating_sub(self.cols)
        };
        self.hscroll = v.min(max);
    }

    fn line_segs(&self, line: u64) -> usize {
        let Some(ix) = &self.index else { return 1 };
        let n = ix
            .lines(line as usize, 1)
            .ok()
            .and_then(|v| v.into_iter().next())
            .map_or(0, |t| expand_tabs(&t).chars().count());
        wrap_rows(n, self.cols)
    }

    fn scroll_by(&mut self, delta: i64) {
        if !self.eff_wrap() {
            self.state.scroll_by(delta);
            return;
        }
        let (mut line, mut seg) = (self.state.top, self.top_seg);
        if delta > 0 {
            for _ in 0..delta {
                if seg + 1 < self.line_segs(line) {
                    seg += 1;
                } else if line + 1 < self.state.total {
                    line += 1;
                    seg = 0;
                } else {
                    break;
                }
            }
        } else {
            for _ in 0..delta.unsigned_abs() {
                if seg > 0 {
                    seg -= 1;
                } else if line > 0 {
                    line -= 1;
                    seg = self.line_segs(line) - 1;
                } else {
                    break;
                }
            }
        }
        self.state.top = line;
        self.top_seg = seg;
    }

    fn page(&mut self, forward: bool) {
        let step = self.vis_rows.saturating_sub(1).max(1) as i64;
        self.scroll_by(if forward { step } else { -step });
    }

    fn home(&mut self) {
        self.state.home();
        self.top_seg = 0;
    }

    fn end(&mut self) {
        if self.eff_wrap() {
            self.state.end();
            self.top_seg = self.line_segs(self.state.top) - 1;
            self.scroll_by(-(self.vis_rows.saturating_sub(1) as i64));
        } else {
            self.state.end();
        }
    }

    fn go_to(&mut self, row: u64) {
        self.state.go_to(row);
        self.top_seg = 0;
    }

    fn set_fraction(&mut self, f: f64) {
        self.state.set_fraction(f);
        self.top_seg = 0;
    }

    /// Thumb position and size for the vertical scrollbar.
    fn vthumb(&self) -> (f32, f32) {
        if self.eff_wrap() {
            let t = self.state.total;
            let pos = if t <= 1 {
                0.0
            } else {
                self.state.top as f64 / (t - 1) as f64
            };
            let ratio = if t == 0 {
                1.0
            } else {
                (self.vis_rows as f64 / t as f64).min(1.0)
            };
            (pos as f32, ratio as f32)
        } else {
            (
                self.state.fraction() as f32,
                self.state.thumb_ratio() as f32,
            )
        }
    }

    /// Thumb position and size for the horizontal scrollbar (ratio 1 = hidden).
    fn hthumb(&self) -> (f32, f32) {
        if self.eff_wrap() || self.max_cols <= self.cols || self.cols == 0 {
            return (0.0, 1.0);
        }
        let max = (self.max_cols - self.cols) as f32;
        (
            self.hscroll as f32 / max,
            self.cols as f32 / self.max_cols as f32,
        )
    }

    /// Full (tab-expanded, unsliced) text of file row `abs`.
    fn full_text(&mut self, abs: usize) -> Option<String> {
        self.full_row(abs).map(|r| r.text.to_string())
    }

    /// Rebuild the window in wrap mode.
    fn rebuild_wrap(&mut self) {
        self.wrap_win.clear();
        if !self.eff_wrap() {
            return;
        }
        let Some(ix) = self.index.clone() else { return };
        let cols = self.cols.max(1);
        let w = line_number_width(ix.len() as u64);
        let first = self.state.top as usize;
        let lines = ix.lines(first, self.vis_rows + 1).unwrap_or_default();
        let mut seg = self.top_seg;
        for (k, raw) in lines.iter().enumerate() {
            let line = (first + k) as u64;
            let text = expand_tabs(raw);
            let n = text.chars().count();
            let nseg = wrap_rows(n, cols);
            if k == 0 {
                seg = seg.min(nseg - 1);
                self.top_seg = seg;
            }
            while seg < nseg && self.wrap_win.len() < self.vis_rows {
                let col0 = seg * cols;
                let (ss, se) = sel_range_on_row(self.sel, line, n, col0, cols)
                    .map_or((-1, -1), |(a, b)| (a as i32, b as i32));
                self.wrap_win.push(WinRow {
                    line,
                    col0,
                    row: ViewerRow {
                        num: if seg == 0 {
                            format_line_number(line, w)
                        } else {
                            " ".repeat(w)
                        }
                        .into(),
                        text: slice_cols(&text, col0, cols).into(),
                        hit: self.last_match == Some(line as usize),
                        sel_start: ss,
                        sel_end: se,
                    },
                });
                seg += 1;
            }
            seg = 0;
            if self.wrap_win.len() >= self.vis_rows {
                break;
            }
        }
    }

    /// Number of rows currently in the window.
    fn window_rows(&self) -> usize {
        if self.eff_wrap() {
            self.wrap_win.len()
        } else {
            self.state.shown_rows()
        }
    }

    /// `(line, first column)` of screen row `i`.
    fn origin(&self, i: usize) -> Option<(u64, usize)> {
        if self.eff_wrap() {
            self.wrap_win.get(i).map(|w| (w.line, w.col0))
        } else {
            (i < self.state.shown_rows()).then_some((self.state.top + i as u64, self.hscroll))
        }
    }

    /// Text position under screen row `row` / column `col` (relative to the
    /// first visible column), clamped to the text.
    fn pos_at(&mut self, row: i32, col: i32) -> Option<TextPos> {
        let n = self.window_rows();
        if n == 0 {
            return None;
        }
        let row = row.clamp(0, n as i32 - 1) as usize;
        let (line, col0) = self.origin(row)?;
        let len = self.full_text(line as usize)?.chars().count();
        let mut col = col0 + col.max(0) as usize;
        if self.eff_wrap() {
            col = col.min(col0 + self.cols); // stay on this wrapped row
        }
        Some(TextPos {
            line,
            col: col.min(len),
        })
    }

    /// Raw (unexpanded) text of `count` lines from `first`.
    fn raw_lines(&self, first: usize, count: usize) -> Vec<String> {
        if self.hex {
            hex_rows(&self.path, first as u64, count, HEX_WIDTH)
                .unwrap_or_default()
                .iter()
                .map(hex_row_text)
                .collect()
        } else {
            self.index
                .as_ref()
                .and_then(|ix| ix.lines(first, count).ok())
                .unwrap_or_default()
        }
    }

    /// The selected text, or `None` when nothing is selected. `Err` when too large.
    fn selected_text(&self) -> Option<Result<String, usize>> {
        let (s, e) = order_sel(self.sel?.0, self.sel?.1);
        if s == e {
            return None;
        }
        let mut out = String::new();
        let mut line = s.line;
        while line <= e.line {
            let n = ((e.line - line + 1) as usize).min(512);
            let raws = self.raw_lines(line as usize, n);
            if raws.is_empty() {
                break;
            }
            for raw in raws {
                let len = raw.chars().count();
                let a = if line == s.line {
                    col_to_char_index(&raw, s.col)
                } else {
                    0
                };
                let b = if line == e.line {
                    col_to_char_index(&raw, e.col)
                } else {
                    len
                };
                out.extend(raw.chars().skip(a).take(b.saturating_sub(a)));
                if line != e.line {
                    out.push('\n');
                }
                if out.len() > MAX_COPY_BYTES {
                    return Some(Err(MAX_COPY_BYTES >> 20));
                }
                line += 1;
            }
        }
        Some(Ok(out))
    }

    fn row(&mut self, i: usize) -> Option<ViewerRow> {
        if self.eff_wrap() {
            return self.wrap_win.get(i).map(|w| w.row.clone());
        }
        let abs = (self.state.top + i as u64) as usize;
        let mut row = self.full_row(abs)?;
        let len = row.text.chars().count();
        let (ss, se) = sel_range_on_row(self.sel, abs as u64, len, self.hscroll, self.cols + 1)
            .map_or((-1, -1), |(a, b)| (a as i32, b as i32));
        row.sel_start = ss;
        row.sel_end = se;
        if self.hscroll > 0 {
            row.text = slice_cols(&row.text, self.hscroll, self.cols + 1).into();
        }
        Some(row)
    }

    fn full_row(&mut self, abs: usize) -> Option<ViewerRow> {
        let mut row = if self.hex {
            let path = &self.path;
            let off_w = hex_offset_width(self.file_len);
            self.hex_cache.get(abs, |first, n| {
                hex_rows(path, first as u64, n, HEX_WIDTH)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| ViewerRow {
                        num: format_hex_offset(r.offset, off_w).into(),
                        text: hex_row_text(&r).into(),
                        hit: false,
                        sel_start: -1,
                        sel_end: -1,
                    })
                    .collect()
            })?
        } else {
            let ix = self.index.clone()?;
            let w = line_number_width(ix.len() as u64);
            self.text_cache.get(abs, |first, n| {
                ix.lines(first, n)
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .map(|(k, t)| ViewerRow {
                        num: format_line_number((first + k) as u64, w).into(),
                        text: expand_tabs(&t).into(),
                        hit: false,
                        sel_start: -1,
                        sel_end: -1,
                    })
                    .collect()
            })?
        };
        row.hit = !self.hex && self.last_match == Some(abs);
        Some(row)
    }

    fn cancel_tasks(&mut self) {
        for t in self.tasks.drain(..).chain(self.find_task.take()) {
            t.cancel();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.cancel_tasks();
    }
}

/// Lazily populated model: row `i` is file row `top + i`.
struct LazyRows {
    inner: Rc<RefCell<Inner>>,
    notify: ModelNotify,
    last_shown: Cell<usize>,
}

impl LazyRows {
    /// Tell the view the window content changed (scroll, mode, new index).
    fn refresh(&self) {
        let n = self.inner.borrow().window_rows();
        if n == self.last_shown.get() {
            for i in 0..n {
                self.notify.row_changed(i);
            }
        } else {
            self.last_shown.set(n);
            self.notify.reset();
        }
    }
}

impl Model for LazyRows {
    type Data = ViewerRow;

    fn row_count(&self) -> usize {
        self.inner.borrow().window_rows()
    }

    fn row_data(&self, row: usize) -> Option<ViewerRow> {
        self.inner.borrow_mut().row(row)
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

struct Ctl {
    inner: Rc<RefCell<Inner>>,
    model: Rc<LazyRows>,
    ui: Weak<ViewerWindow>,
    mailbox: Arc<Mutex<Vec<Msg>>>,
    runner: Arc<TaskRunner>,
    /// The local copy of a file read through the administrator helper; removed with the window.
    temp: RefCell<Option<turtlegit_core::adminmode::TempCopy>>,
}

impl Ctl {
    /// Push window-level properties and the row model.
    fn refresh(&self) {
        self.inner.borrow_mut().rebuild_wrap();
        {
            let i = self.inner.borrow();
            if let Some(ui) = self.ui.upgrade() {
                ui.set_hex_mode(i.hex);
                ui.set_wrap(i.eff_wrap());
                ui.set_indexing(i.indexing && !i.hex);
                let mut shown = i.state;
                if i.eff_wrap() {
                    let mut lines: Vec<u64> = i.wrap_win.iter().map(|w| w.line).collect();
                    lines.dedup();
                    shown.visible = lines.len();
                }
                ui.set_position(position_label(i.hex, i.indexing, &shown, i.file_len).into());
                ui.set_message(i.message.clone().into());
                let (pos, ratio) = i.vthumb();
                ui.set_thumb_pos(pos);
                ui.set_thumb_ratio(ratio);
                let (hpos, hratio) = i.hthumb();
                ui.set_hthumb_pos(hpos);
                ui.set_hthumb_ratio(hratio);
                let gutter = if i.hex {
                    hex_offset_width(i.file_len)
                } else {
                    line_number_width(i.state.total)
                };
                ui.set_gutter_chars(gutter as i32);
            }
        }
        self.model.refresh();
    }

    fn update(&self, f: impl FnOnce(&mut Inner)) {
        f(&mut self.inner.borrow_mut());
        self.refresh();
    }

    fn start_index(&self) {
        {
            let mut i = self.inner.borrow_mut();
            if i.index.is_some() || i.indexing {
                return;
            }
            i.indexing = true;
        }
        let path = self.inner.borrow().path.clone();
        let (mailbox, ui) = (Arc::clone(&self.mailbox), self.ui.clone());
        let handle = self.runner.spawn(
            "viewer-index",
            move |ctx| LineIndex::build(&path, &|| ctx.is_cancelled()),
            move |outcome| {
                let msg = match outcome {
                    TaskOutcome::Done(Ok(Some(ix))) => Ok(Arc::new(ix)),
                    TaskOutcome::Done(Ok(None)) | TaskOutcome::Cancelled => return,
                    TaskOutcome::Done(Err(e)) => Err(e.to_string()),
                    TaskOutcome::Panicked(m) => Err(m),
                };
                post(&mailbox, &ui, Msg::Index(msg));
            },
        );
        self.inner.borrow_mut().tasks.push(handle);
        self.refresh();
    }

    fn poll(&self) {
        let msgs: Vec<Msg> =
            std::mem::take(&mut *self.mailbox.lock().unwrap_or_else(|e| e.into_inner()));
        for m in msgs {
            self.update(|i| match m {
                Msg::Index(Ok(ix)) => {
                    i.indexing = false;
                    if !i.hex {
                        i.state.set_total(ix.len() as u64);
                        let top = i.tops[0];
                        i.go_to(top);
                    }
                    i.index = Some(ix);
                    i.sync_visible();
                }
                Msg::Index(Err(e)) => {
                    i.indexing = false;
                    i.message = format!("Cannot index file: {e}");
                }
                Msg::Found(needle, _) if needle != i.needle => {} // superseded search
                Msg::Found(needle, Ok(Some(line))) => {
                    i.last_match = Some(line);
                    i.state.reveal(line as u64);
                    i.top_seg = 0;
                    i.message = format!("\"{needle}\" found at line {}", line + 1);
                }
                Msg::Found(needle, Ok(None)) => {
                    i.last_match = None;
                    i.message = format!("\"{needle}\" not found");
                }
                Msg::Found(_, Err(e)) => i.message = format!("Search failed: {e}"),
            });
        }
    }

    fn toggle_hex(&self) {
        let need_index = {
            let mut i = self.inner.borrow_mut();
            let cur = usize::from(i.hex);
            i.tops[cur] = i.state.top;
            i.hex = !i.hex;
            let total = if i.hex {
                hex_row_count(i.file_len, HEX_WIDTH)
            } else {
                i.index.as_ref().map_or(0, |x| x.len() as u64)
            };
            i.state.set_total(total);
            let top = i.tops[usize::from(i.hex)];
            i.go_to(top);
            i.sel = None;
            i.hscroll = 0;
            i.sync_visible();
            i.message.clear();
            !i.hex && i.index.is_none()
        };
        if need_index {
            self.start_index();
        }
        self.refresh();
    }

    fn toggle_wrap(&self) {
        self.update(|i| {
            i.wrap = !i.wrap;
            WRAP_DEFAULT.store(i.wrap, Ordering::Relaxed);
            i.top_seg = 0;
            i.hscroll = 0;
            i.sel = None;
            i.sync_visible();
            i.message = if i.hex {
                "Wrap applies to text mode".into()
            } else {
                String::new()
            };
        });
    }

    fn sel_press(&self, row: i32, col: i32, shift: bool) {
        self.update(|i| {
            let p = i.pos_at(row, col);
            i.sel = match (p, shift, i.sel) {
                (Some(p), true, Some((a, _))) => Some((a, p)),
                (Some(p), _, _) => Some((p, p)),
                (None, _, s) => s,
            };
        });
    }

    fn sel_drag(&self, row: i32, col: i32) {
        self.update(|i| {
            let n = i.window_rows() as i32;
            if row < 0 {
                i.scroll_by(-1);
            } else if row >= n {
                i.scroll_by(1);
            }
            // Dragging past the left/right edge scrolls sideways, faster the
            // further out the pointer is (not in wrap mode: nothing to scroll).
            let mut col = col;
            if !i.eff_wrap() {
                let cols = i.cols as i32;
                if col < 0 {
                    let step = (-col).clamp(1, 12) as usize;
                    i.set_hscroll(i.hscroll.saturating_sub(step));
                    col = 0;
                } else if col >= cols {
                    let step = (col - cols + 1).clamp(1, 12) as usize;
                    i.set_hscroll(i.hscroll + step);
                    col = cols;
                }
            }
            i.rebuild_wrap();
            if let (Some(p), Some((a, _))) = (i.pos_at(row, col), i.sel) {
                i.sel = Some((a, p));
            }
        });
    }

    fn select_all(&self) {
        self.update(|i| {
            if i.state.total == 0 {
                return;
            }
            let last = i.state.total - 1;
            i.sel = Some((
                TextPos { line: 0, col: 0 },
                TextPos {
                    line: last,
                    col: usize::MAX / 2,
                },
            ));
            i.message = "Selected everything (Ctrl+C copies)".into();
        });
    }

    fn copy_selection(&self) {
        let text = self.inner.borrow().selected_text();
        let msg = match text {
            None => "Nothing selected (drag with the mouse, Ctrl+A selects all)".to_string(),
            Some(Err(mb)) => format!("Selection is larger than {mb} MB; select less"),
            Some(Ok(t)) => {
                let n = t.chars().count();
                if let Some(ui) = self.ui.upgrade() {
                    ui.invoke_copy_to_clipboard(t.into());
                }
                format!("Copied {n} characters to the clipboard")
            }
        };
        self.update(|i| i.message = msg);
    }

    fn request_bar(&self, mode: i32) {
        let (hex, needle) = {
            let i = self.inner.borrow();
            (i.hex, i.needle.clone())
        };
        if mode == 1 && hex {
            self.update(|i| i.message = "Find works in text mode (press H)".into());
            return;
        }
        let label = match (mode, hex) {
            (1, _) => "Find:",
            (_, true) => "Go to offset (hex):",
            _ => "Go to line:",
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_bar_label(label.into());
            ui.invoke_open_bar(mode, if mode == 1 { needle } else { String::new() }.into());
        }
    }

    fn close_bar(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.invoke_close_bar();
        }
    }

    fn goto(&self, text: &str) {
        self.close_bar();
        let hex = self.inner.borrow().hex;
        match parse_goto(text, hex) {
            Some(row) => self.update(|i| {
                i.go_to(row);
                i.message.clear();
            }),
            None => self.update(|i| i.message = format!("Invalid position \"{}\"", text.trim())),
        }
    }

    fn find_submit(&self, text: &str) {
        self.close_bar();
        if text.is_empty() {
            return;
        }
        self.inner.borrow_mut().needle = text.to_string();
        self.run_find(true);
    }

    fn find_step(&self, forward: bool) {
        if self.inner.borrow().needle.is_empty() {
            self.request_bar(1);
        } else {
            self.run_find(forward);
        }
    }

    fn f3(&self, shift: bool) {
        if self.inner.borrow().needle.is_empty() && !shift {
            self.close();
        } else {
            self.find_step(!shift);
        }
    }

    fn run_find(&self, forward: bool) {
        let job = {
            let mut i = self.inner.borrow_mut();
            if i.hex {
                i.message = "Find works in text mode (press H)".into();
                None
            } else if let Some(ix) = i.index.clone() {
                let from = find_start(
                    forward,
                    i.last_match,
                    i.state.top,
                    i.state.visible,
                    ix.len(),
                );
                i.message = format!("Searching for \"{}\"…", i.needle);
                if let Some(t) = i.find_task.take() {
                    t.cancel();
                }
                Some((ix, i.needle.clone(), from))
            } else {
                i.message = "Still indexing, try again in a moment".into();
                None
            }
        };
        if let Some((ix, needle, from)) = job {
            let (mailbox, ui) = (Arc::clone(&self.mailbox), self.ui.clone());
            let n2 = needle.clone();
            let handle = self.runner.spawn(
                "viewer-find",
                move |_| {
                    if forward {
                        ix.find(&n2, from)
                    } else {
                        ix.find_prev(&n2, from)
                    }
                },
                move |outcome| {
                    let res = match outcome {
                        TaskOutcome::Done(r) => r.map_err(|e| e.to_string()),
                        TaskOutcome::Cancelled => return,
                        TaskOutcome::Panicked(m) => Err(m),
                    };
                    post(&mailbox, &ui, Msg::Found(needle, res));
                },
            );
            self.inner.borrow_mut().find_task = Some(handle);
        }
        self.refresh();
    }

    fn close(&self) {
        self.inner.borrow_mut().cancel_tasks();
        self.temp.borrow_mut().take();
        if let Some(ui) = self.ui.upgrade() {
            let _ = ui.hide();
        }
    }
}

fn post(mailbox: &Mutex<Vec<Msg>>, ui: &Weak<ViewerWindow>, msg: Msg) {
    mailbox.lock().unwrap_or_else(|e| e.into_inner()).push(msg);
    let _ = ui.upgrade_in_event_loop(|w| w.invoke_poll());
}

// ---------------------------------------------------------------- window ---

/// Open a viewer window for `path` (must be called on the UI thread).
pub fn open_viewer(app: &AppHandle, path: &Path) -> Result<(), String> {
    open_viewer_titled(app, path, None, None)
}

/// [`open_viewer`] for a temporary copy: `title` replaces the file name in the window title
/// and `temp` is deleted when the window goes away.
pub fn open_viewer_titled(
    app: &AppHandle,
    path: &Path,
    title: Option<String>,
    temp: Option<turtlegit_core::adminmode::TempCopy>,
) -> Result<(), String> {
    let md = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !md.is_file() {
        return Err("not a regular file".into());
    }
    let hex = is_binary_file(path).map_err(|e| e.to_string())?;
    let file_len = md.len();
    let total = if hex {
        hex_row_count(file_len, HEX_WIDTH)
    } else {
        0
    };
    let inner = Rc::new(RefCell::new(Inner {
        path: path.to_path_buf(),
        file_len,
        hex,
        index: None,
        indexing: false,
        state: ViewState::new(total, 30),
        tops: [0; 2],
        text_cache: ChunkCache::new(CHUNK_ROWS, MAX_CHUNKS),
        hex_cache: ChunkCache::new(CHUNK_ROWS, MAX_CHUNKS),
        needle: String::new(),
        last_match: None,
        message: String::new(),
        tasks: Vec::new(),
        find_task: None,
        wrap: WRAP_DEFAULT.load(Ordering::Relaxed),
        hscroll: 0,
        cols: 80,
        vis_rows: 30,
        top_seg: 0,
        wrap_win: Vec::new(),
        max_cols: if hex { HEX_COLS } else { 0 },
        sel: None,
    }));
    let model = Rc::new(LazyRows {
        inner: Rc::clone(&inner),
        notify: ModelNotify::default(),
        last_shown: Cell::new(0),
    });
    let ui = crate::theme::themed(ViewerWindow::new()).map_err(|e| e.to_string())?;
    let ctl = Rc::new(Ctl {
        inner,
        model: Rc::clone(&model),
        ui: ui.as_weak(),
        mailbox: Arc::default(),
        runner: Arc::clone(&app.runner),
        temp: RefCell::new(temp),
    });
    ui.set_file_title(
        title
            .unwrap_or_else(|| {
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into(),
                )
            })
            .into(),
    );
    ui.set_rows(ModelRc::from(model as Rc<dyn Model<Data = ViewerRow>>));

    macro_rules! wire {
        ($on:ident, |$c:ident $(, $a:ident)*| $body:expr) => {{
            let $c = Rc::clone(&ctl);
            ui.$on(move |$($a),*| $body);
        }};
    }
    wire!(on_viewport_rows, |c, n| c.update(|i| {
        i.vis_rows = n.max(1) as usize;
        i.sync_visible();
    }));
    wire!(on_viewport_cols, |c, n| c.update(|i| {
        i.cols = n.max(1) as usize;
        i.sync_visible();
    }));
    wire!(on_scroll_by, |c, d| c.update(|i| i.scroll_by(d as i64)));
    wire!(on_wheel, |c, d| {
        let mut lines = (-d / 20.0).round() as i64;
        if lines == 0 && d != 0.0 {
            lines = if d < 0.0 { 1 } else { -1 };
        }
        c.update(|i| i.scroll_by(lines.clamp(-30, 30)));
    });
    wire!(on_hscroll_by, |c, d| c.update(|i| {
        let v = i.hscroll as i64 + i64::from(d);
        i.set_hscroll(v.max(0) as usize);
    }));
    wire!(on_hwheel, |c, d| c.update(|i| {
        let mut cols = (-d / 8.0).round() as i64;
        if cols == 0 && d != 0.0 {
            cols = if d < 0.0 { 1 } else { -1 };
        }
        let v = i.hscroll as i64 + cols.clamp(-60, 60);
        i.set_hscroll(v.max(0) as usize);
    }));
    wire!(on_hseek, |c, f| c.update(|i| {
        let max = i.max_cols.saturating_sub(i.cols);
        i.set_hscroll((f64::from(f).clamp(0.0, 1.0) * max as f64).round() as usize);
    }));
    wire!(on_page, |c, fwd| c.update(|i| i.page(fwd)));
    wire!(on_home, |c| c.update(|i| i.home()));
    wire!(on_end, |c| c.update(|i| i.end()));
    wire!(on_seek, |c, f| c.update(|i| i.set_fraction(f64::from(f))));
    wire!(on_toggle_wrap, |c| c.toggle_wrap());
    wire!(on_sel_press, |c, r, col, shift| c.sel_press(r, col, shift));
    wire!(on_sel_drag, |c, r, col| c.sel_drag(r, col));
    wire!(on_select_all, |c| c.select_all());
    wire!(on_copy_selection, |c| c.copy_selection());
    wire!(on_toggle_hex, |c| c.toggle_hex());
    wire!(on_toggle_numbers, |c| {
        if let Some(ui) = c.ui.upgrade() {
            ui.set_show_numbers(!ui.get_show_numbers());
        }
    });
    wire!(on_find_submit, |c, t| c.find_submit(&t));
    wire!(on_goto_submit, |c, t| c.goto(&t));
    wire!(on_find_step, |c, fwd| c.find_step(fwd));
    wire!(on_f3, |c, shift| c.f3(shift));
    wire!(on_request_bar, |c, m| c.request_bar(m));
    wire!(on_dismiss, |c| c.close());
    wire!(on_poll, |c| c.poll());
    ui.window().on_close_requested({
        let c = Rc::clone(&ctl);
        move || {
            c.inner.borrow_mut().cancel_tasks();
            c.temp.borrow_mut().take();
            slint::CloseRequestResponse::HideWindow
        }
    });

    if !hex {
        ctl.start_index();
    }
    ctl.refresh();
    ui.show().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use turtlegit_core::viewer::hex_rows;

    #[test]
    fn viewable_only_for_regular_files() {
        let dir = std::env::temp_dir().join(format!("tg-view-feat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.txt");
        std::fs::write(&f, "x").unwrap();
        let ctx = |p: Option<PathBuf>| ActionContext {
            cursor: p,
            ..Default::default()
        };
        assert!(is_viewable(&ctx(Some(f))));
        assert!(!is_viewable(&ctx(Some(dir.clone()))));
        assert!(!is_viewable(&ctx(Some(dir.join("missing")))));
        assert!(!is_viewable(&ctx(None)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn goto_parsing() {
        assert_eq!(parse_goto("1", false), Some(0));
        assert_eq!(parse_goto(" 250 ", false), Some(249));
        assert_eq!(parse_goto("0", false), None);
        assert_eq!(parse_goto("x", false), None);
        assert_eq!(parse_goto("0x100", true), Some(16));
        assert_eq!(parse_goto("ff", true), Some(15));
        assert_eq!(parse_goto("zz", true), None);
    }

    #[test]
    fn find_start_rules() {
        // no previous match: from the top of the screen / just above it
        assert_eq!(find_start(true, None, 10, 5, 100), 10);
        assert_eq!(find_start(false, None, 10, 5, 100), 9);
        assert_eq!(find_start(false, None, 0, 5, 100), 99);
        // visible previous match: continue from it, wrapping at the ends
        assert_eq!(find_start(true, Some(12), 10, 5, 100), 13);
        assert_eq!(find_start(true, Some(99), 95, 5, 100), 0);
        assert_eq!(find_start(false, Some(0), 0, 5, 100), 99);
        // off-screen previous match is ignored
        assert_eq!(find_start(true, Some(50), 10, 5, 100), 10);
        assert_eq!(find_start(true, None, 0, 5, 0), 0);
    }

    #[test]
    fn hex_text_is_aligned() {
        let p = std::env::temp_dir().join(format!("tg-view-hex-{}", std::process::id()));
        std::fs::write(&p, b"Hello, world!\x00\x01\xff abc").unwrap();
        let rows = hex_rows(&p, 0, 2, 16).unwrap();
        let (a, b) = (hex_row_text(&rows[0]), hex_row_text(&rows[1]));
        assert_eq!(a.find('|'), b.find('|'));
        assert!(a.ends_with("|Hello, world!...|"));
        assert!(b.starts_with("20 61 62 63 "));
        assert!(b.ends_with("| abc|"));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn position_labels() {
        let mut s = ViewState::new(1000, 50);
        s.go_to(100);
        assert_eq!(
            position_label(false, false, &s, 0),
            "Lines 101-150 / 1000  10%"
        );
        assert_eq!(position_label(false, true, &s, 0), "Indexing…");
        assert_eq!(
            position_label(false, false, &ViewState::new(0, 5), 0),
            "Empty file"
        );
        let mut h = ViewState::new(hex_row_count(4096, 16), 10);
        h.go_to(16);
        assert_eq!(
            position_label(true, false, &h, 4096),
            "Offset 100 / 1000  6%"
        );
    }
}
