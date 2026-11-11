//! Rust glue for the `table` widget (ui/widgets/table.slint).
//!
//! `slint::include_modules!()` lives in `main.rs` and only generates the Slint
//! structs that `app.slint` exports, so this module cannot name `TableRow` /
//! `TableColumn` directly. Instead it produces plain-Rust [`RowData`] /
//! [`ColumnData`] and is generic over the generated types through the
//! [`SlintRow`] / [`SlintColumn`] traits. Implement them with one macro call
//! after `slint::include_modules!()` (the app must `export` both structs):
//!
//! ```ignore
//! impl_table_glue!(TableRow, TableColumn, ColumnAlign);
//! let adapter: TableModelAdapter<TableRow, TableColumn> = TableModelAdapter::new(default_columns());
//! table.set_columns(adapter.columns_model());
//! table.set_rows(adapter.rows_model());
//! // on directory (re)load / sort change:
//! adapter.sync(&entries, &mut selection, true);
//! // on cursor/mark change only (cheap, touches only changed rows):
//! adapter.refresh_flags(&selection);
//! ```
#![allow(dead_code)] // consumed by the pane assembly (step 1.1)

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use slint::{Model, ModelRc, VecModel};
use turtlegit_core::fsmodel::{EntryKind, FsEntry};
use turtlegit_core::navigation::DirSize;
use turtlegit_core::selection::Selection;

/// Name shown for the synthetic parent row.
pub const PARENT_NAME: &str = "..";

// icon-kind / status values understood by table.slint
pub const ICON_NONE: i32 = 0;
pub const ICON_FILE: i32 = 1;
pub const ICON_FOLDER: i32 = 2;
pub const ICON_LINK: i32 = 3;
pub const ICON_OTHER: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnId {
    /// File name (without extension when an `Ext` column is also present).
    Name,
    Ext,
    Size,
    Modified,
    Perms,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnConfig {
    pub id: ColumnId,
    pub title: &'static str,
    pub width: f32,
    pub align: Align,
}

/// Name, Size, Date, Perms (no separate extension column).
pub fn default_columns() -> Vec<ColumnConfig> {
    vec![
        ColumnConfig {
            id: ColumnId::Name,
            title: "Name",
            width: 280.0,
            align: Align::Left,
        },
        ColumnConfig {
            id: ColumnId::Size,
            title: "Size",
            width: 80.0,
            align: Align::Right,
        },
        ColumnConfig {
            id: ColumnId::Modified,
            title: "Date",
            width: 130.0,
            align: Align::Center,
        },
        ColumnConfig {
            id: ColumnId::Perms,
            title: "Perms",
            width: 90.0,
            align: Align::Left,
        },
    ]
}

/// Toolkit-independent column description (built from [`ColumnConfig`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnData {
    pub title: String,
    pub width: f32,
    pub align: Align,
}

/// Toolkit-independent row (mirrors the Slint `TableRow` struct).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RowData {
    pub cells: Vec<String>,
    pub cursor: bool,
    pub marked: bool,
    pub selected: bool,
    pub icon_kind: i32,
    /// Image file from the desktop icon theme for this entry's file type.
    pub icon_file: Option<std::path::PathBuf>,
    pub status: i32,
}

/// Implemented (via [`impl_table_glue!`]) for the generated Slint `TableRow`.
pub trait SlintRow: Clone + 'static {
    fn from_data(d: &RowData) -> Self;
    fn flags(&self) -> (bool, bool);
    fn set_flags(&mut self, cursor: bool, marked: bool);
    fn set_status(&mut self, status: i32);
    fn status(&self) -> i32;
}

/// Implemented (via [`impl_table_glue!`]) for the generated Slint `TableColumn`.
pub trait SlintColumn: Clone + 'static {
    fn from_data(d: &ColumnData) -> Self;
}

/// `impl_table_glue!(TableRow, TableColumn, ColumnAlign)`: implement
/// the glue traits for the types generated from table.slint.
#[macro_export]
macro_rules! impl_table_glue {
    ($row:ident, $col:ident, $align:ident) => {
        impl $crate::widgets::table::SlintRow for $row {
            fn from_data(d: &$crate::widgets::table::RowData) -> Self {
                let (icon, has_icon) = $crate::widgets::table::load_icon(d.icon_file.as_deref());
                $row {
                    cells: slint::ModelRc::new(slint::VecModel::from(
                        d.cells
                            .iter()
                            .map(|c| slint::SharedString::from(c.as_str()))
                            .collect::<Vec<_>>(),
                    )),
                    cursor: d.cursor,
                    marked: d.marked,
                    selected: d.selected,
                    icon_kind: d.icon_kind,
                    icon,
                    has_icon,
                    status: d.status,
                }
            }
            fn flags(&self) -> (bool, bool) {
                (self.cursor, self.marked)
            }
            fn set_flags(&mut self, cursor: bool, marked: bool) {
                self.cursor = cursor;
                self.marked = marked;
            }
            fn set_status(&mut self, status: i32) {
                self.status = status;
            }
            fn status(&self) -> i32 {
                self.status
            }
        }
        impl $crate::widgets::table::SlintColumn for $col {
            fn from_data(d: &$crate::widgets::table::ColumnData) -> Self {
                $col {
                    title: d.title.as_str().into(),
                    width: d.width,
                    align: match d.align {
                        $crate::widgets::table::Align::Left => $align::Left,
                        $crate::widgets::table::Align::Center => $align::Center,
                        $crate::widgets::table::Align::Right => $align::Right,
                    },
                    sortable: true,
                }
            }
        }
    };
}

// ---- formatting helpers ---------------------------------------------------

/// Compact binary size: `512 B`, `1.5 KiB`, `12 MiB`, `3.2 GiB`.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    // Rounding must not show "1024 KiB"; 9.95 rounds up to 10 -> no decimals.
    if v < 9.95 {
        format!("{v:.1} {}", UNITS[unit])
    } else if v < 1023.5 || unit == UNITS.len() - 1 {
        format!("{v:.0} {}", UNITS[unit])
    } else {
        format!("1.0 {}", UNITS[unit + 1])
    }
}

/// `YYYY-MM-DD HH:MM` for a timestamp, shifted by `utc_offset_secs`.
/// Pure (no time-zone database): the caller supplies the offset.
pub fn format_date(t: SystemTime, utc_offset_secs: i64) -> String {
    let secs = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    } + utc_offset_secs;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// Days since 1970-01-01 to (year, month, day); proleptic Gregorian
/// (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// `rwxr-xr-x` from the low 9 permission bits, honouring setuid/setgid/sticky
/// (`s`/`S`, `t`/`T`).
pub fn format_perms(mode: u32) -> String {
    let bit = |m: u32, c: char| if mode & m != 0 { c } else { '-' };
    let exec =
        |x: u32, special: u32, on: char, off: char| match (mode & x != 0, mode & special != 0) {
            (true, true) => on,
            (false, true) => off,
            (true, false) => 'x',
            (false, false) => '-',
        };
    [
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        exec(0o100, 0o4000, 's', 'S'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        exec(0o010, 0o2000, 's', 'S'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        exec(0o001, 0o1000, 't', 'T'),
    ]
    .iter()
    .collect()
}

/// Split a file name into (stem, extension) consistently with
/// [`FsEntry::extension`]; directories are never split.
pub fn split_name(e: &FsEntry) -> (&str, &str) {
    if e.is_dir_like() {
        return (&e.name, "");
    }
    let ext = e.extension();
    if ext.is_empty() {
        (&e.name, "")
    } else {
        (&e.name[..e.name.len() - ext.len() - 1], ext)
    }
}

/// Load (and cache per path) an icon image; `(image, true)` when there is one.
pub fn load_icon(path: Option<&std::path::Path>) -> (slint::Image, bool) {
    use std::cell::RefCell;
    use std::collections::HashMap;
    thread_local! {
        static CACHE: RefCell<HashMap<std::path::PathBuf, Option<slint::Image>>> =
            RefCell::new(HashMap::new());
    }
    let Some(path) = path else {
        return (slint::Image::default(), false);
    };
    let img = CACHE.with(|c| {
        c.borrow_mut()
            .entry(path.to_path_buf())
            .or_insert_with(|| slint::Image::load_from_path(path).ok())
            .clone()
    });
    match img {
        Some(i) => (i, true),
        None => (slint::Image::default(), false),
    }
}

/// Theme icon for a regular file (or a symlink to one), by its name.
fn icon_file_for(e: &FsEntry) -> Option<std::path::PathBuf> {
    let file_like = match e.kind {
        EntryKind::File => true,
        EntryKind::Symlink => !e.link_target_is_dir && !e.link_broken,
        _ => false,
    };
    if !file_like {
        return None;
    }
    turtlegit_core::icons::IconResolver::system().file_icon(&e.name, e.mode & 0o111 != 0)
}

fn icon_for(e: &FsEntry) -> i32 {
    match e.kind {
        EntryKind::Dir => ICON_FOLDER,
        EntryKind::File => ICON_FILE,
        EntryKind::Symlink => ICON_LINK,
        EntryKind::Other => ICON_OTHER,
    }
}

/// Cells for one entry, in column order.
pub fn entry_cells(e: &FsEntry, columns: &[ColumnId], utc_offset_secs: i64) -> Vec<String> {
    entry_cells_sized(e, columns, utc_offset_secs, None)
}

/// [`entry_cells`] with the measured size of a folder marked with Space (`?` while pending).
pub fn entry_cells_sized(
    e: &FsEntry,
    columns: &[ColumnId],
    utc_offset_secs: i64,
    dir_size: Option<DirSize>,
) -> Vec<String> {
    let has_ext_col = columns.contains(&ColumnId::Ext);
    columns
        .iter()
        .map(|c| match c {
            ColumnId::Name => {
                let name = if has_ext_col {
                    split_name(e).0.to_owned()
                } else {
                    e.name.clone()
                };
                // folders (and symlinks to folders) are shown in square brackets
                if e.is_dir_like() {
                    format!("[{name}]")
                } else {
                    name
                }
            }
            ColumnId::Ext => split_name(e).1.to_owned(),
            ColumnId::Size => {
                if e.link_broken {
                    "<broken>".into()
                } else if e.is_dir_like() {
                    match dir_size {
                        Some(DirSize::Pending) => "?".into(),
                        Some(DirSize::Done(b)) => human_size(b),
                        None => "<DIR>".into(),
                    }
                } else {
                    human_size(e.size)
                }
            }
            ColumnId::Modified => e
                .modified
                .map(|t| format_date(t, utc_offset_secs))
                .unwrap_or_default(),
            ColumnId::Perms => format_perms(e.mode),
        })
        .collect()
}

/// Selection keys for a pane listing: the parent row (if any) followed by the
/// entry names. Pass the result to [`Selection::set_entries`] with
/// `unmarkable = with_parent as usize` ([`TableModelAdapter::sync`] does this).
pub fn pane_keys(entries: &[FsEntry], with_parent: bool) -> Vec<String> {
    with_parent
        .then(|| PARENT_NAME.to_owned())
        .into_iter()
        .chain(entries.iter().map(|e| e.name.clone()))
        .collect()
}

// ---- model adapter --------------------------------------------------------

/// Feeds a Slint `Table` from `FsEntry`s and a [`Selection`].
pub struct TableModelAdapter<R: SlintRow, C: SlintColumn> {
    columns: Vec<ColumnConfig>,
    column_model: Rc<VecModel<C>>,
    rows: Rc<VecModel<R>>,
    /// Shadow of the (cursor, marked) flags currently in the model, so
    /// `refresh_flags` only touches rows that changed.
    shadow: RefCell<Vec<(bool, bool)>>,
    utc_offset_secs: i64,
}

impl<R: SlintRow, C: SlintColumn> TableModelAdapter<R, C> {
    pub fn new(columns: Vec<ColumnConfig>) -> Self {
        let column_model = Rc::new(VecModel::from(
            columns
                .iter()
                .map(|c| {
                    C::from_data(&ColumnData {
                        title: c.title.to_owned(),
                        width: c.width,
                        align: c.align,
                    })
                })
                .collect::<Vec<_>>(),
        ));
        Self {
            columns,
            column_model,
            rows: Rc::new(VecModel::default()),
            shadow: RefCell::new(Vec::new()),
            utc_offset_secs: 0,
        }
    }

    /// Offset applied to dates (default 0 = UTC).
    pub fn set_utc_offset(&mut self, secs: i64) {
        self.utc_offset_secs = secs;
    }

    pub fn columns_model(&self) -> ModelRc<C> {
        ModelRc::from(self.column_model.clone())
    }

    pub fn rows_model(&self) -> ModelRc<R> {
        ModelRc::from(self.rows.clone())
    }

    pub fn column_ids(&self) -> Vec<ColumnId> {
        self.columns.iter().map(|c| c.id).collect()
    }

    /// Rebuild all rows from `entries` (already sorted) and re-anchor
    /// `selection` to the new list. Row 0 is a ".." row when `with_parent`.
    pub fn sync(
        &self,
        entries: &[FsEntry],
        selection: &mut Selection,
        with_parent: bool,
        dir_sizes: &HashMap<String, DirSize>,
    ) {
        selection.set_entries(pane_keys(entries, with_parent), usize::from(with_parent));
        let ids = self.column_ids();
        let mut shadow = self.shadow.borrow_mut();
        shadow.clear();
        let mut rows = Vec::with_capacity(entries.len() + 1);
        let mut push = |data: RowData| {
            shadow.push((data.cursor, data.marked));
            rows.push(R::from_data(&data));
        };
        if with_parent {
            let mut cells = vec![String::new(); ids.len()];
            if let Some(first) = cells.first_mut() {
                // shown like the folders; the selection key stays `PARENT_NAME`
                *first = format!("[{PARENT_NAME}]");
            }
            push(RowData {
                cells,
                cursor: selection.cursor() == 0,
                icon_kind: ICON_FOLDER,
                ..Default::default()
            });
        }
        let base = usize::from(with_parent);
        for (i, e) in entries.iter().enumerate() {
            let idx = i + base;
            push(RowData {
                cells: entry_cells_sized(
                    e,
                    &ids,
                    self.utc_offset_secs,
                    dir_sizes.get(&e.name).copied(),
                ),
                cursor: selection.cursor() == idx,
                marked: selection.is_marked(idx),
                selected: false,
                icon_kind: icon_for(e),
                icon_file: icon_file_for(e),
                status: 0,
            });
        }
        drop(shadow);
        self.rows.set_vec(rows);
    }

    /// Update only the cursor/marked flags of rows that changed.
    pub fn refresh_flags(&self, selection: &Selection) {
        let mut shadow = self.shadow.borrow_mut();
        for (i, old) in shadow.iter_mut().enumerate() {
            let new = (selection.cursor() == i, selection.is_marked(i));
            if *old != new {
                *old = new;
                if let Some(mut row) = self.rows.row_data(i) {
                    row.set_flags(new.0, new.1);
                    self.rows.set_row_data(i, row);
                }
            }
        }
    }

    /// Set the git overlay status of all rows (`statuses[i]` for row `i`; missing = 0).
    /// Only rows whose status differs are touched.
    pub fn set_statuses(&self, statuses: &[i32]) {
        for i in 0..self.rows.row_count() {
            let want = statuses.get(i).copied().unwrap_or(0);
            if let Some(r) = self.rows.row_data(i) {
                if r.status() != want {
                    self.set_status(i, want);
                }
            }
        }
    }

    /// Set the git overlay status of one row (see table.slint for values).
    pub fn set_status(&self, row: usize, status: i32) {
        if let Some(mut r) = self.rows.row_data(row) {
            r.set_status(status);
            self.rows.set_row_data(row, r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    #[derive(Clone, Debug, PartialEq)]
    struct TestRow(RowData);
    impl SlintRow for TestRow {
        fn from_data(d: &RowData) -> Self {
            TestRow(d.clone())
        }
        fn flags(&self) -> (bool, bool) {
            (self.0.cursor, self.0.marked)
        }
        fn set_flags(&mut self, cursor: bool, marked: bool) {
            self.0.cursor = cursor;
            self.0.marked = marked;
        }
        fn set_status(&mut self, status: i32) {
            self.0.status = status;
        }
        fn status(&self) -> i32 {
            self.0.status
        }
    }
    #[derive(Clone)]
    struct TestCol(ColumnData);
    impl SlintColumn for TestCol {
        fn from_data(d: &ColumnData) -> Self {
            TestCol(d.clone())
        }
    }

    fn entry(name: &str, kind: EntryKind, size: u64) -> FsEntry {
        FsEntry {
            name: name.into(),
            path: PathBuf::from(name),
            kind,
            link_target_is_dir: false,
            link_broken: false,
            symlink_target: None,
            size,
            modified: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            mode: 0o644,
            hidden: name.starts_with('.'),
        }
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KiB");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(10 * 1024), "10 KiB");
        assert_eq!(human_size(1024 * 1024 - 1), "1.0 MiB");
        assert_eq!(human_size(5 * 1024 * 1024 * 1024), "5.0 GiB");
        assert_eq!(human_size(u64::MAX), "16384 PiB");
    }

    #[test]
    fn dates() {
        assert_eq!(format_date(UNIX_EPOCH, 0), "1970-01-01 00:00");
        let t = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(format_date(t, 0), "2023-11-14 22:13");
        assert_eq!(format_date(t, 3600 + 1800), "2023-11-14 23:43");
        assert_eq!(format_date(t, 2 * 3600), "2023-11-15 00:13");
        // leap day
        let leap = UNIX_EPOCH + Duration::from_secs(1_709_164_800 + 3600 * 12);
        assert_eq!(format_date(leap, 0), "2024-02-29 12:00");
        // before the epoch
        assert_eq!(
            format_date(UNIX_EPOCH - Duration::from_secs(60), 0),
            "1969-12-31 23:59"
        );
    }

    #[test]
    fn perms() {
        assert_eq!(format_perms(0o755), "rwxr-xr-x");
        assert_eq!(format_perms(0o644), "rw-r--r--");
        assert_eq!(format_perms(0o4755), "rwsr-xr-x");
        assert_eq!(format_perms(0o4644), "rwSr--r--");
        assert_eq!(format_perms(0o1777), "rwxrwxrwt");
        assert_eq!(format_perms(0o2750), "rwxr-s---");
        assert_eq!(format_perms(0), "---------");
    }

    #[test]
    fn name_splitting_and_cells() {
        let f = entry("archive.tar.gz", EntryKind::File, 2048);
        assert_eq!(split_name(&f), ("archive.tar", "gz"));
        let d = entry("v1.2", EntryKind::Dir, 0);
        assert_eq!(split_name(&d), ("v1.2", ""));
        let dot = entry(".bashrc", EntryKind::File, 1);
        assert_eq!(split_name(&dot), (".bashrc", ""));

        let cols = [ColumnId::Name, ColumnId::Size, ColumnId::Perms];
        assert_eq!(
            entry_cells(&f, &cols, 0),
            vec!["archive.tar.gz", "2.0 KiB", "rw-r--r--"]
        );
        assert_eq!(entry_cells(&d, &cols, 0)[1], "<DIR>");
        // a folder marked with Space: `?` while measuring, then its size
        let sized = |s| entry_cells_sized(&d, &cols, 0, Some(s))[1].clone();
        assert_eq!(sized(DirSize::Pending), "?");
        assert_eq!(sized(DirSize::Done(3 * 1024 * 1024)), "3.0 MiB");
        // folders are shown in square brackets, also with a separate extension column
        assert_eq!(entry_cells(&d, &cols, 0)[0], "[v1.2]");
        assert_eq!(
            entry_cells(&d, &[ColumnId::Name, ColumnId::Ext], 0),
            vec!["[v1.2]", ""]
        );
        let mut dir_link = entry("lnk", EntryKind::Symlink, 0);
        dir_link.link_target_is_dir = true;
        assert_eq!(entry_cells(&dir_link, &[ColumnId::Name], 0)[0], "[lnk]");
        assert_eq!(entry_cells(&f, &[ColumnId::Name], 0)[0], "archive.tar.gz");
        let cols = [ColumnId::Name, ColumnId::Ext];
        assert_eq!(entry_cells(&f, &cols, 0), vec!["archive.tar", "gz"]);
        let mut broken = entry("l", EntryKind::Symlink, 0);
        broken.link_broken = true;
        assert_eq!(entry_cells(&broken, &[ColumnId::Size], 0)[0], "<broken>");
    }

    #[test]
    fn adapter_sync_and_flags() {
        let adapter: TableModelAdapter<TestRow, TestCol> =
            TableModelAdapter::new(default_columns());
        let entries = vec![
            entry("a", EntryKind::Dir, 0),
            entry("b.txt", EntryKind::File, 10),
            entry("c.txt", EntryKind::File, 10),
        ];
        let mut sel = Selection::new();
        adapter.sync(&entries, &mut sel, true, &HashMap::new());
        let rows = adapter.rows_model();
        assert_eq!(rows.row_count(), 4);
        assert_eq!(rows.row_data(0).unwrap().0.cells[0], "[..]");
        assert!(rows.row_data(0).unwrap().0.cursor);
        assert_eq!(rows.row_data(1).unwrap().0.icon_kind, ICON_FOLDER);

        sel.down(false);
        sel.toggle_mark(true);
        adapter.refresh_flags(&sel);
        let r = |i| rows.row_data(i).unwrap().0;
        assert!(!r(0).cursor);
        assert!(r(1).marked && !r(1).cursor);
        assert!(r(2).cursor);
        assert_eq!(sel.targets(), vec!["a"]);

        // reload keeps cursor on the same name and marks
        adapter.sync(&entries[1..], &mut sel, true, &HashMap::new());
        assert_eq!(rows.row_count(), 3);
        assert_eq!(sel.cursor_key(), Some("b.txt"));
        assert_eq!(sel.marked_count(), 0);
        assert!(rows.row_data(1).unwrap().0.cursor);
    }
}
