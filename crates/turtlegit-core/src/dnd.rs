//! Mouse drag and drop between the panes and from other applications: the pure decisions
//! (what is dragged, copy or move, which pane, which paths are acceptable) and the X11 pointer
//! query used for drops that arrive as plain file names without a position.
//!
//! The UI crate owns the Slint wiring; everything testable lives here.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, KeyButMask};
use x11rb::rust_connection::RustConnection;

use crate::actions::PaneSide;
use crate::opsupport::OpKind;

/// What a drag carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DragSet {
    /// The items dragged.
    pub paths: Vec<PathBuf>,
    /// The whole marked group is dragged (the dragged row was marked), so a started transfer
    /// clears those marks; a single unmarked row leaves the marks as they are.
    pub whole_marked: bool,
}

/// The items for a drag that started on the row `dragged`: the whole marked group when that row
/// is part of it, else only that row.
pub fn drag_sources(dragged: &Path, marked: &[PathBuf]) -> DragSet {
    if marked.iter().any(|p| p == dragged) {
        DragSet {
            paths: marked.to_vec(),
            whole_marked: true,
        }
    } else {
        DragSet {
            paths: vec![dragged.to_path_buf()],
            whole_marked: false,
        }
    }
}

/// Copy (F5) by default, move (F6) while SHIFT is held at the drop.
pub fn op_for_shift(shift: bool) -> OpKind {
    if shift {
        OpKind::Move
    } else {
        OpKind::Copy
    }
}

/// The pane under the horizontal position `x` (the right pane starts at `right_pane_x`).
pub fn side_at(x: f64, right_pane_x: f64) -> PaneSide {
    if x >= right_pane_x {
        PaneSide::Right
    } else {
        PaneSide::Left
    }
}

/// A drag from `source` may be dropped on `target` only when it is the other pane.
pub fn is_other_pane(source: PaneSide, target: PaneSide) -> bool {
    source != target
}

/// Paths received from another application, reduced to what makes sense to copy or move into
/// `dest`: absolute, existing, once each, not already in `dest`, and not `dest` itself or one of
/// its parents. The order is kept.
pub fn filter_dropped(paths: Vec<PathBuf>, dest: &Path) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    paths
        .into_iter()
        .filter(|p| p.is_absolute())
        .filter(|p| std::fs::symlink_metadata(p).is_ok())
        .filter(|p| p.parent() != Some(dest))
        .filter(|p| !dest.starts_with(p))
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

/// Pointer position (root window coordinates, pixels) and SHIFT state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pointer {
    pub x: i32,
    pub y: i32,
    pub shift: bool,
    /// The left mouse button is held.
    pub button1: bool,
}

/// Ask the X server (also Xwayland) where the pointer is. `None` without an X11 display.
pub fn x11_pointer() -> Option<Pointer> {
    let (conn, screen) = RustConnection::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let r = conn.query_pointer(root).ok()?.reply().ok()?;
    Some(Pointer {
        x: i32::from(r.root_x),
        y: i32::from(r.root_y),
        shift: r.mask.contains(KeyButMask::SHIFT),
        button1: r.mask.contains(KeyButMask::BUTTON1),
    })
}

/// A kept connection for asking the pointer position repeatedly (during a drag).
pub struct PointerProbe {
    conn: RustConnection,
    root: u32,
}

impl PointerProbe {
    /// `None` without an X11 display.
    pub fn new() -> Option<PointerProbe> {
        let (conn, screen) = RustConnection::connect(None).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        Some(PointerProbe { conn, root })
    }

    pub fn query(&self) -> Option<Pointer> {
        let r = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        Some(Pointer {
            x: i32::from(r.root_x),
            y: i32::from(r.root_y),
            shift: r.mask.contains(KeyButMask::SHIFT),
            button1: r.mask.contains(KeyButMask::BUTTON1),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn dragging_a_marked_row_takes_the_whole_marked_group() {
        let marked = vec![p("/a/x"), p("/a/y"), p("/a/z")];
        let set = drag_sources(&p("/a/y"), &marked);
        assert_eq!(set.paths, marked);
        assert!(set.whole_marked);
    }

    #[test]
    fn dragging_an_unmarked_row_takes_only_that_row() {
        let marked = vec![p("/a/x"), p("/a/y")];
        let set = drag_sources(&p("/a/other"), &marked);
        assert_eq!(set.paths, vec![p("/a/other")]);
        assert!(!set.whole_marked, "marks must stay untouched");
        let none = drag_sources(&p("/a/other"), &[]);
        assert_eq!(none.paths, vec![p("/a/other")]);
        assert!(!none.whole_marked);
    }

    #[test]
    fn shift_chooses_move() {
        assert_eq!(op_for_shift(false), OpKind::Copy);
        assert_eq!(op_for_shift(true), OpKind::Move);
    }

    #[test]
    fn pane_under_the_pointer_and_target_rules() {
        assert_eq!(side_at(10.0, 500.0), PaneSide::Left);
        assert_eq!(side_at(499.9, 500.0), PaneSide::Left);
        assert_eq!(side_at(500.0, 500.0), PaneSide::Right);
        assert!(is_other_pane(PaneSide::Left, PaneSide::Right));
        assert!(!is_other_pane(PaneSide::Left, PaneSide::Left));
    }

    #[test]
    fn dropped_paths_are_filtered() {
        let base = std::env::temp_dir().join(format!("tg-dnd-{}", std::process::id()));
        let src = base.join("src");
        let dest = base.join("dest");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        let a = src.join("a.txt");
        std::fs::write(&a, "x").unwrap();
        let already = dest.join("b.txt");
        std::fs::write(&already, "x").unwrap();
        let got = filter_dropped(
            vec![
                a.clone(),
                a.clone(),
                already,
                src.join("missing"),
                PathBuf::from("rel/x"),
                base.clone(),
                dest.clone(),
            ],
            &dest,
        );
        assert_eq!(got, vec![a]);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
