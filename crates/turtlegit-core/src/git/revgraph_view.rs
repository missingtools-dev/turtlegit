//! Pixel layout of a `RevGraph` for the revision graph window (no toolkit types).
//!
//! The window draws what this returns: one box per node (with one text line per ref, plus lines for
//! branches that start there and short branches folded into a merge), edges as SVG-style path
//! strings grouped per colour, and a small label on edges that stand for collapsed commits.
//! Everything scales with `zoom`.

use super::revgraph::{Follow, GraphRefKind, RevGraph};

/// Line classes, matching the ref badge colours of the log window where they overlap.
pub mod kind {
    /// The checked-out branch / detached HEAD.
    pub const HEAD: i32 = 0;
    pub const LOCAL: i32 = 1;
    pub const REMOTE: i32 = 2;
    pub const TAG: i32 = 3;
    /// Plain short hash.
    pub const HASH: i32 = 4;
    /// "starts: a, b" (branches that begin at this commit).
    pub const FORKS: i32 = 5;
    /// "merged: x (2)" (short branches folded into this merge).
    pub const FOLDED: i32 = 6;
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Colour slot of the owning branch.
    pub color: i32,
    pub dim: bool,
    pub selected: bool,
    /// Index of the node in `RevGraph::nodes`.
    pub node: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextLine {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub text: String,
    pub kind: i32,
    /// Branch a click on this line follows (-1 = none).
    pub branch: i32,
    pub dim: bool,
    pub node: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PathGroup {
    pub commands: String,
    pub color: i32,
    pub dim: bool,
}

/// A straight vertical connection. Drawn as a thin rectangle: a path made only of vertical lines
/// has a zero-width bounding box and the renderer draws it as broken stubs.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    /// Centre line.
    pub x: f32,
    pub y: f32,
    pub h: f32,
    pub color: i32,
    pub dim: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EdgeLabel {
    pub x: f32,
    pub y: f32,
    pub text: String,
    pub dim: bool,
}

/// One edge as drawn: its end nodes and curve (a cubic Bezier; straight edges repeat their end
/// points as control points), kept for hit-testing and highlighting.
#[derive(Debug, Clone, PartialEq)]
pub struct EdgeShape {
    /// Node indices (`RevGraph::edges[i].from` / `.to`).
    pub from: usize,
    pub to: usize,
    pub color: i32,
    pub dim: bool,
    pub points: [(f32, f32); 4],
    /// The drawn route as a polyline (hit-testing, tuning).
    pub poly: Vec<(f32, f32)>,
    pub path: String,
    pub straight: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GraphView {
    /// Same order as `RevGraph::edges`.
    pub edges: Vec<EdgeShape>,
    pub width: f32,
    pub height: f32,
    pub boxes: Vec<NodeBox>,
    pub lines: Vec<TextLine>,
    /// Curved connections, grouped per colour.
    pub paths: Vec<PathGroup>,
    /// Straight vertical connections.
    pub segments: Vec<Segment>,
    pub labels: Vec<EdgeLabel>,
}

pub const ZOOMS: [f32; 11] = [0.1, 0.15, 0.2, 0.3, 0.4, 0.5, 0.6, 0.8, 1.0, 1.25, 1.5];
/// Index of 100 % in [`ZOOMS`].
pub const ZOOM_100: usize = 8;

/// Zoom step for "fit to window": the largest zoom up to 100 % at which a canvas of
/// `width` x `height` pixels (measured at zoom `current`) fits `avail_w` x `avail_h`; the smallest
/// step when even that is too big. The layout scales linearly with the zoom.
pub fn fit_zoom_index(width: f32, height: f32, current: f32, avail_w: f32, avail_h: f32) -> usize {
    if current <= 0.0 || width <= 0.0 || height <= 0.0 {
        return ZOOM_100;
    }
    (0..=ZOOM_100)
        .rev()
        .find(|&i| {
            let r = ZOOMS[i] / current;
            width * r <= avail_w && height * r <= avail_h
        })
        .unwrap_or(0)
}

pub fn layout(
    g: &RevGraph,
    follow: Option<&Follow>,
    selected: Option<usize>,
    zoom: f32,
) -> GraphView {
    let z = zoom.clamp(0.3, 3.0);
    let col_w = 210.0 * z;
    let gutter = 40.0 * z;
    let line_h = 20.0 * z;
    let pad = 4.0 * z;
    let row_gap = 38.0 * z;
    let margin = 20.0 * z;

    struct Raw {
        text: String,
        kind: i32,
        branch: i32,
    }
    let node_lines: Vec<Vec<Raw>> = g
        .nodes
        .iter()
        .map(|n| {
            let mut v: Vec<Raw> = n
                .refs
                .iter()
                .map(|r| Raw {
                    text: r.name.clone(),
                    kind: match r.kind {
                        GraphRefKind::Head => kind::HEAD,
                        GraphRefKind::Local if r.current => kind::HEAD,
                        GraphRefKind::Local => kind::LOCAL,
                        GraphRefKind::Remote => kind::REMOTE,
                        GraphRefKind::Tag => kind::TAG,
                    },
                    branch: r.branch.map_or(-1, |b| b as i32),
                })
                .collect();
            if v.is_empty() {
                let text = if n.is_merge {
                    format!("merge {}", n.short())
                } else {
                    n.short().to_string()
                };
                v.push(Raw {
                    text,
                    kind: kind::HASH,
                    branch: -1,
                });
            }
            if !n.forks.is_empty() {
                let names: Vec<String> = n.forks.iter().map(|&b| g.branches[b].label()).collect();
                v.push(Raw {
                    text: format!("\u{21b3} starts: {}", names.join(", ")),
                    kind: kind::FORKS,
                    branch: n.forks[0] as i32,
                });
            }
            for a in &n.absorbed {
                let name = a.name.clone().unwrap_or_else(|| "(deleted branch)".into());
                v.push(Raw {
                    text: format!(
                        "\u{2937} merged: {name} ({} commit{})",
                        a.commits,
                        if a.commits == 1 { "" } else { "s" }
                    ),
                    kind: kind::FOLDED,
                    branch: -1,
                });
            }
            v
        })
        .collect();

    // row heights: the tallest box of the row
    let box_h = |i: usize| node_lines[i].len() as f32 * line_h + 2.0 * pad;
    let mut row_h = vec![line_h + 2.0 * pad; g.rows.max(1)];
    for (i, n) in g.nodes.iter().enumerate() {
        row_h[n.row] = row_h[n.row].max(box_h(i));
    }
    let mut row_y = Vec::with_capacity(row_h.len());
    let mut y = margin;
    for h in &row_h {
        row_y.push(y);
        y += h + row_gap;
    }
    let height = (y - row_gap + margin).max(2.0 * margin);
    let width = g.lanes.max(1) as f32 * (col_w + gutter) - gutter + 2.0 * margin;

    let mut view = GraphView {
        width,
        height,
        ..Default::default()
    };
    let lit = |i: usize| follow.is_none_or(|f| f.lit(i));
    let mut geo: Vec<(f32, f32, f32, f32)> = Vec::with_capacity(g.nodes.len());
    for (i, n) in g.nodes.iter().enumerate() {
        let x = margin + n.lane as f32 * (col_w + gutter);
        let y = row_y[n.row];
        let h = box_h(i);
        geo.push((x, y, col_w, h));
        let dim = !lit(i);
        view.boxes.push(NodeBox {
            x,
            y,
            w: col_w,
            h,
            color: g.branches[n.branch].color as i32,
            dim,
            selected: selected == Some(i),
            node: i as i32,
        });
        for (k, l) in node_lines[i].iter().enumerate() {
            view.lines.push(TextLine {
                x: x + pad,
                y: y + pad + k as f32 * line_h,
                w: col_w - 2.0 * pad,
                h: line_h,
                text: l.text.clone(),
                kind: l.kind,
                branch: l.branch,
                dim,
                node: i as i32,
            });
        }
    }

    // edges, grouped per (colour, dim); a merge edge takes the colour of the branch it brings in
    let mut groups: Vec<PathGroup> = Vec::new();
    for e in &g.edges {
        let (fx, fy, fw, fh) = geo[e.from];
        let (tx, ty, tw, _) = geo[e.to];
        let (x1, y1) = (fx + fw / 2.0, fy + fh);
        let (x2, y2) = (tx + tw / 2.0, ty);
        let color = if e.merge {
            g.branches[g.nodes[e.to].branch].color
        } else {
            g.branches[g.nodes[e.from].branch].color
        } as i32;
        let dim = follow.is_some_and(|f| !f.edge_lit(e));
        // The lane change happens in the gap below the row of the upper node, not right under its
        // (possibly shorter) box: the other boxes of that row may be taller and would be crossed.
        let yb = (row_y[g.nodes[e.from].row] + row_h[g.nodes[e.from].row]).max(y1);
        let ym = (y1 + y2) / 2.0;
        let straight = (x1 - x2).abs() < 0.5;
        // A connection between lanes runs straight down one of the two lanes and changes lane in the
        // gap next to the other end, so it does not sweep diagonally across the boxes of the lanes in
        // between. Which lane it follows is chosen per connection: the one with fewer boxes in the way
        // (a side branch that goes on after being merged has boxes in its own lane); the side
        // branch's lane wins a tie.
        let swing = (row_gap * 0.9).min(y2 - yb);
        let pts_top = || {
            // change lane right under the upper node's row, then down the lower node's lane
            let (yc, ya) = (yb + swing, yb + swing / 2.0);
            let mut poly = vec![(x1, y1)];
            poly.extend(sample(&[(x1, yb), (x1, ya), (x2, ya), (x2, yc)]));
            poly.push((x2, y2));
            (
                format!(
                    "M {x1:.1} {y1:.1} L {x1:.1} {yb:.1} C {x1:.1} {ya:.1} {x2:.1} {ya:.1} {x2:.1} {yc:.1} L {x2:.1} {y2:.1} "
                ),
                poly,
                (x2, (yc + y2) / 2.0),
            )
        };
        let pts_bottom = || {
            // down the upper node's lane, change lane right above the lower node
            let (yc, ya) = (y2 - swing, y2 - swing / 2.0);
            let mut poly = vec![(x1, y1)];
            poly.extend(sample(&[(x1, yc), (x1, ya), (x2, ya), (x2, y2)]));
            (
                format!(
                    "M {x1:.1} {y1:.1} L {x1:.1} {yc:.1} C {x1:.1} {ya:.1} {x2:.1} {ya:.1} {x2:.1} {y2:.1} "
                ),
                poly,
                (x1, (y1 + yc) / 2.0),
            )
        };
        let (cmd, poly, label_at) = if straight {
            (
                format!("M {x1:.1} {y1:.1} L {x2:.1} {y2:.1} "),
                vec![(x1, y1), (x2, y2)],
                (x1, ym),
            )
        } else if y2 - yb <= row_gap * 1.5 {
            let ym = (yb + y2) / 2.0;
            let mut poly = vec![(x1, y1)];
            poly.extend(sample(&[(x1, yb), (x1, ym), (x2, ym), (x2, y2)]));
            (
                format!(
                    "M {x1:.1} {y1:.1} L {x1:.1} {yb:.1} C {x1:.1} {ym:.1} {x2:.1} {ym:.1} {x2:.1} {y2:.1} "
                ),
                poly,
                ((x1 + x2) / 2.0, ym),
            )
        } else {
            let (top, bottom) = (pts_top(), pts_bottom());
            let (first, second) = if e.merge {
                (top, bottom)
            } else {
                (bottom, top)
            };
            let behind = |poly: &[(f32, f32)]| {
                let (xa, xb) = (x1.min(x2), x1.max(x2));
                let (ya, yb2) = (y1.min(y2), y1.max(y2));
                (0..view.boxes.len())
                    .filter(|&k| {
                        let bx = &view.boxes[k];
                        k != e.from
                            && k != e.to
                            && bx.x + bx.w > xa
                            && bx.x < xb
                            && bx.y + bx.h > ya
                            && bx.y < yb2
                            && polyline_crosses(poly, bx.x, bx.y, bx.w, bx.h)
                    })
                    .count()
            };
            if behind(&second.1) < behind(&first.1) {
                second
            } else {
                first
            }
        };
        view.edges.push(EdgeShape {
            from: e.from,
            to: e.to,
            color,
            dim,
            points: if straight {
                [(x1, y1), (x1, y1), (x2, y2), (x2, y2)]
            } else {
                [(x1, y1), (x1, ym), (x2, ym), (x2, y2)]
            },
            poly,
            path: cmd.clone(),
            straight,
        });
        if straight {
            view.segments.push(Segment {
                x: x1,
                y: y1,
                h: y2 - y1,
                color,
                dim,
            });
        } else {
            match groups.iter_mut().find(|p| p.color == color && p.dim == dim) {
                Some(p) => p.commands.push_str(&cmd),
                None => groups.push(PathGroup {
                    commands: cmd,
                    color,
                    dim,
                }),
            }
        }
        if e.skipped > 0 {
            view.labels.push(EdgeLabel {
                x: label_at.0,
                y: label_at.1,
                text: format!(
                    "{} commit{}",
                    e.skipped,
                    if e.skipped == 1 { "" } else { "s" }
                ),
                dim,
            });
        }
    }
    view.paths = groups;
    view
}

/// What a click at canvas position (`x`, `y`) hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub node: usize,
    /// Branch of the clicked text line (-1 when the click was on the box or a plain line).
    pub branch: i32,
}

/// The node under a point: a text line (carries its branch) wins over the box around it.
pub fn hit(view: &GraphView, x: f32, y: f32) -> Option<Hit> {
    let inside =
        |bx: f32, by: f32, bw: f32, bh: f32| x >= bx && x <= bx + bw && y >= by && y <= by + bh;
    if let Some(l) = view.lines.iter().find(|l| inside(l.x, l.y, l.w, l.h)) {
        return Some(Hit {
            node: l.node as usize,
            branch: l.branch,
        });
    }
    view.boxes
        .iter()
        .find(|b| inside(b.x, b.y, b.w, b.h))
        .map(|b| Hit {
            node: b.node as usize,
            branch: -1,
        })
}

/// Whether a polyline passes through the inside of a box (with a 1 px margin).
fn polyline_crosses(poly: &[(f32, f32)], x: f32, y: f32, w: f32, h: f32) -> bool {
    poly.windows(2).any(|s| {
        (0..=4).any(|k| {
            let t = k as f32 / 4.0;
            let p = (
                s[0].0 + (s[1].0 - s[0].0) * t,
                s[0].1 + (s[1].1 - s[0].1) * t,
            );
            p.0 > x + 1.0 && p.0 < x + w - 1.0 && p.1 > y + 1.0 && p.1 < y + h - 1.0
        })
    })
}

/// A cubic as a polyline.
fn sample(p: &[(f32, f32); 4]) -> Vec<(f32, f32)> {
    (0..=12).map(|k| bezier(p, k as f32 / 12.0)).collect()
}

fn bezier(p: &[(f32, f32); 4], t: f32) -> (f32, f32) {
    let u = 1.0 - t;
    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
    (
        a * p[0].0 + b * p[1].0 + c * p[2].0 + d * p[3].0,
        a * p[0].1 + b * p[1].1 + c * p[2].1 + d * p[3].1,
    )
}

fn dist_to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
    };
    let (qx, qy) = (a.0 + t * dx, a.1 + t * dy);
    ((p.0 - qx).powi(2) + (p.1 - qy).powi(2)).sqrt()
}

/// The edge closest to a point, when within `tolerance` pixels of its curve.
pub fn hit_edge(view: &GraphView, x: f32, y: f32, tolerance: f32) -> Option<usize> {
    let mut best: Option<(usize, f32)> = None;
    for (i, e) in view.edges.iter().enumerate() {
        let d = e
            .poly
            .windows(2)
            .map(|w| dist_to_segment((x, y), w[0], w[1]))
            .fold(f32::MAX, f32::min);
        if d <= tolerance && best.is_none_or(|(_, bd)| d < bd) {
            best = Some((i, d));
        }
    }
    best.map(|(i, _)| i)
}

/// What to draw on top of the normal connections for a selection: the connections going into or out
/// of `node`, or the single `edge`; curves as paths (grouped per colour), straight ones as segments.
pub fn highlight(
    view: &GraphView,
    node: Option<usize>,
    edge: Option<usize>,
) -> (Vec<PathGroup>, Vec<Segment>) {
    let mut groups: Vec<PathGroup> = Vec::new();
    let mut segs: Vec<Segment> = Vec::new();
    for (i, e) in view.edges.iter().enumerate() {
        let lit = edge == Some(i) || node.is_some_and(|n| e.from == n || e.to == n);
        if !lit {
            continue;
        }
        if e.straight {
            segs.push(Segment {
                x: e.points[0].0,
                y: e.points[0].1,
                h: e.points[3].1 - e.points[0].1,
                color: e.color,
                dim: false,
            });
            continue;
        }
        match groups.iter_mut().find(|g| g.color == e.color) {
            Some(g) => g.commands.push_str(&e.path),
            None => groups.push(PathGroup {
                commands: e.path.clone(),
                color: e.color,
                dim: false,
            }),
        }
    }
    (groups, segs)
}

/// How tidy a layout is (for tests and tuning; not used when drawing).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Quality {
    /// Edges that run through a box other than their own two ends.
    pub through_boxes: usize,
    /// Sum of the straight distances between the ends of all edges.
    pub total_span: f32,
    pub width: f32,
    pub height: f32,
}

/// Measure a layout: how many connections pass behind foreign boxes, and how long they are.
pub fn quality(v: &GraphView) -> Quality {
    const SAMPLES: usize = 4;
    let mut q = Quality {
        width: v.width,
        height: v.height,
        ..Quality::default()
    };
    for e in &v.edges {
        let (a, b) = (e.points[0], e.points[3]);
        q.total_span += ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt();
        let pts: Vec<(f32, f32)> = e
            .poly
            .windows(2)
            .flat_map(|w| {
                (1..SAMPLES).map(move |k| {
                    let t = k as f32 / SAMPLES as f32;
                    (
                        w[0].0 + (w[1].0 - w[0].0) * t,
                        w[0].1 + (w[1].1 - w[0].1) * t,
                    )
                })
            })
            .collect();
        let hit_box = v.boxes.iter().any(|bx| {
            bx.node != e.from as i32
                && bx.node != e.to as i32
                && pts.iter().any(|p| {
                    p.0 > bx.x + 1.0
                        && p.0 < bx.x + bx.w - 1.0
                        && p.1 > bx.y + 1.0
                        && p.1 < bx.y + bx.h - 1.0
                })
        });
        if hit_box {
            q.through_boxes += 1;
        }
    }
    q
}

/// New scroll offset that keeps the canvas point under the pointer fixed when the zoom changes by
/// `ratio` (new zoom / old zoom). `canvas` is the pointer in canvas coordinates before the change,
/// `viewport` its position inside the visible area. Returns the (negative) content offset.
pub fn anchored_offset(canvas: f32, viewport: f32, ratio: f32) -> f32 {
    viewport - canvas * ratio
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_picks_the_largest_zoom_that_fits() {
        assert_eq!(ZOOMS[ZOOM_100], 1.0);
        // small canvas: stays at 100 % (never enlarges)
        assert_eq!(fit_zoom_index(500.0, 300.0, 1.0, 900.0, 700.0), ZOOM_100);
        // twice too wide at 100 %: 0.5 fits exactly
        assert_eq!(ZOOMS[fit_zoom_index(1800.0, 300.0, 1.0, 900.0, 700.0)], 0.5);
        // measured at another zoom: 1250 px at 1.25 is 1000 px at 100 %
        assert_eq!(
            ZOOMS[fit_zoom_index(1250.0, 100.0, 1.25, 900.0, 700.0)],
            0.8
        );
        // huge: the smallest step
        assert_eq!(fit_zoom_index(99999.0, 99999.0, 1.0, 900.0, 700.0), 0);
        assert_eq!(fit_zoom_index(0.0, 0.0, 1.0, 900.0, 700.0), ZOOM_100);
    }
    use crate::git::log::parse_decorations;
    use crate::git::revgraph::{GraphOptions, Preset, RawCommit};

    fn c(id: &str, parents: &str, refs: &str, time: i64) -> RawCommit {
        RawCommit {
            hash: id.into(),
            parents: parents.split_whitespace().map(str::to_string).collect(),
            time,
            refs: parse_decorations(refs),
            author: "a".into(),
            subject: id.into(),
        }
    }

    fn graph() -> RevGraph {
        let cs = vec![
            c("m", "a3 f2", "HEAD -> refs/heads/main", 60),
            c(
                "f2",
                "f1",
                "refs/heads/feature, refs/remotes/origin/feature",
                50,
            ),
            c("a3", "a2", "", 40),
            c("f1", "a1", "", 30),
            c("a2", "a1", "", 20),
            c("a1", "", "", 10),
        ];
        RevGraph::build(&cs, &GraphOptions::preset(Preset::Full))
    }

    #[test]
    fn boxes_lines_and_edges_are_produced() {
        let g = graph();
        let v = layout(&g, None, Some(0), 1.0);
        assert_eq!(v.boxes.len(), g.nodes.len());
        assert!(v.boxes[0].selected && !v.boxes[1].selected);
        // main tip: one HEAD line; feature tip: local + remote lines; fork point: hash + starts
        let of = |node: i32| {
            v.lines
                .iter()
                .filter(|l| l.node == node)
                .collect::<Vec<_>>()
        };
        assert_eq!(of(0).len(), 1);
        assert_eq!(of(0)[0].kind, kind::HEAD);
        assert_eq!(of(1).len(), 2);
        assert_eq!(of(1)[1].kind, kind::REMOTE);
        let fork = of(2);
        assert_eq!(fork[0].kind, kind::HASH);
        assert!(fork[1].text.contains("starts: feature"));
        assert_eq!(fork[1].branch, g.nodes[2].forks[0] as i32);
        // collapsed runs are labelled
        assert!(v.labels.iter().any(|l| l.text == "2 commits"));
        assert!(!v.paths.is_empty());
        assert!(v.paths.iter().all(|p| p.commands.starts_with("M ")));
        assert!(v.width > 0.0 && v.height > 0.0);
    }

    #[test]
    fn side_branch_sits_in_a_second_column_and_rows_do_not_overlap() {
        let g = graph();
        let v = layout(&g, None, None, 1.0);
        assert!(v.boxes[1].x > v.boxes[0].x);
        let mut by_row: std::collections::BTreeMap<usize, Vec<&NodeBox>> = Default::default();
        for (i, b) in v.boxes.iter().enumerate() {
            by_row.entry(g.nodes[i].row).or_default().push(b);
        }
        let ys: Vec<f32> = by_row.values().map(|b| b[0].y).collect();
        assert!(ys.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn following_dims_the_rest_and_zoom_scales() {
        let g = graph();
        let feat = g
            .branches
            .iter()
            .find(|b| b.name.as_deref() == Some("feature"))
            .unwrap()
            .id;
        let f = g.follow(feat);
        let v = layout(&g, Some(&f), None, 1.0);
        assert!(!v.boxes[1].dim); // feature tip
        let big = layout(&g, None, None, 1.5);
        let small = layout(&g, None, None, 0.6);
        assert!(big.width > small.width && big.height > small.height);
    }

    #[test]
    fn empty_graph_has_a_size() {
        let v = layout(&RevGraph::default(), None, None, 1.0);
        assert!(v.boxes.is_empty() && v.width > 0.0 && v.height > 0.0);
    }

    #[test]
    fn hit_finds_lines_before_boxes_and_nothing_on_empty_canvas() {
        let g = graph();
        let v = layout(&g, None, None, 1.0);
        let l = &v.lines[1]; // a ref line of the second node
        let h = hit(&v, l.x + 3.0, l.y + 3.0).unwrap();
        assert_eq!(h.node as i32, l.node);
        assert_eq!(h.branch, l.branch);
        let b = &v.boxes[0];
        // the box padding, outside any text line
        let h2 = hit(&v, b.x + b.w - 1.0, b.y + b.h - 1.0).unwrap();
        assert_eq!(
            h2,
            Hit {
                node: 0,
                branch: -1
            }
        );
        assert_eq!(hit(&v, -50.0, -50.0), None);
    }

    #[test]
    fn zoom_anchor_keeps_the_pointer_point_in_place() {
        // pointer at canvas x=400, 100 px into the viewport; zoom doubles
        let off = anchored_offset(400.0, 100.0, 2.0);
        // the point is now at canvas x=800; offset + 800 == 100 (still under the pointer)
        assert_eq!(off + 800.0, 100.0);
    }

    #[test]
    fn edges_are_clickable_and_highlightable() {
        let g = graph();
        let v = layout(&g, None, None, 1.0);
        assert_eq!(v.edges.len(), g.edges.len());
        // a point on the middle of the first edge hits it; far away hits nothing
        let e = &v.edges[0];
        let mid = e.poly[e.poly.len() / 2];
        assert_eq!(hit_edge(&v, mid.0, mid.1, 6.0), Some(0));
        assert!(hit_edge(&v, mid.0 + 5.0, mid.1, 6.0).is_some());
        assert_eq!(hit_edge(&v, -100.0, -100.0, 6.0), None);
        // node 0 (the merge tip) has two edges, both highlighted; an edge on its own is one
        let count = |(p, s): (Vec<PathGroup>, Vec<Segment>)| {
            p.iter()
                .map(|p| p.commands.matches('M').count())
                .sum::<usize>()
                + s.len()
        };
        assert_eq!(
            count(highlight(&v, Some(0), None)),
            g.edges.iter().filter(|e| e.from == 0 || e.to == 0).count()
        );
        assert_eq!(count(highlight(&v, None, Some(1))), 1);
        assert_eq!(count(highlight(&v, None, None)), 0);
    }

    #[test]
    fn straight_connections_are_segments_not_paths() {
        // a plain linear history: every connection is vertical
        let cs: Vec<RawCommit> = (0..30)
            .rev()
            .map(|i| {
                let refs = if i == 29 {
                    "HEAD -> refs/heads/main"
                } else {
                    ""
                };
                c(
                    &format!("c{i}"),
                    &if i == 0 {
                        String::new()
                    } else {
                        format!("c{}", i - 1)
                    },
                    refs,
                    i,
                )
            })
            .collect();
        let mut o = GraphOptions::preset(Preset::Full);
        o.collapse_linear = false;
        let g = RevGraph::build(&cs, &o);
        let v = layout(&g, None, None, 1.0);
        assert!(v.paths.is_empty(), "no zero-width path groups");
        assert_eq!(v.segments.len(), 29);
        assert!(v.segments.iter().all(|s| s.h > 0.0));
        // the segment runs from the bottom of one box to the top of the next
        let seg = &v.segments[0];
        let from = &v.boxes[0];
        assert_eq!(seg.y, from.y + from.h);
    }

    /// Scale: a thousand named branches (with a remote copy each) off a long main line. Building
    /// and laying out must stay fast and the connections must not run behind boxes.
    #[test]
    fn a_thousand_branches_lay_out_quickly() {
        let mut all: Vec<RawCommit> = vec![c("m0", "", "", 1)];
        let mut main_tip = "m0".to_string();
        let mut t = 1_000i64;
        for b in 0..1000 {
            let mut prev = main_tip.clone();
            for k in 0..3 {
                let id = format!("b{b}_{k}");
                t += 1;
                let refs = if k == 2 {
                    format!("refs/heads/feature{b}, refs/remotes/origin/feature{b}")
                } else {
                    String::new()
                };
                all.push(c(&id, &prev, &refs, t));
                prev = id;
            }
            t += 1;
            let m = format!("m{}", b + 1);
            all.push(c(&m, &format!("{main_tip} {prev}"), "", t));
            main_tip = m;
        }
        all.reverse();
        all[0].refs = parse_decorations("HEAD -> refs/heads/main");
        let started = std::time::Instant::now();
        for preset in Preset::ALL {
            let mut o = GraphOptions::preset(preset);
            o.collapse_merges = false;
            o.short_branch_max = 0; // keep every branch as its own box column
            let g = RevGraph::build(&all, &o);
            let v = layout(&g, None, None, 1.0);
            assert!(v.width > 0.0 && v.boxes.len() == g.nodes.len());
            // lanes are shared once branches end: far fewer lanes than branches
            assert!(g.lanes < 40, "{preset:?}: {} lanes", g.lanes);
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_branch_that_goes_on_after_a_merge_keeps_its_connections_clear_of_boxes() {
        // feature is merged into main twice and keeps going: the second merge line must not run down
        // feature's own lane through its newer boxes
        let cs = vec![
            c("f3", "f2", "refs/heads/feature", 100),
            c("m2", "a3 f2", "HEAD -> refs/heads/main", 90),
            c("a3", "m1", "", 70),
            c("f2", "f1", "", 60),
            c("m1", "a2 f1", "", 50),
            c("a2", "a1", "", 40),
            c("f1", "a1", "", 30),
            c("a1", "", "", 10),
        ];
        let g = RevGraph::build(&cs, &GraphOptions::preset(Preset::Full));
        let q = quality(&layout(&g, None, None, 1.0));
        assert_eq!(q.through_boxes, 0, "{q:?}");
    }

    #[test]
    fn side_branch_connections_do_not_run_behind_boxes() {
        let g = graph();
        let q = quality(&layout(&g, None, None, 1.0));
        assert_eq!(q.through_boxes, 0, "{q:?}");
    }

    /// Prints the edges that run behind boxes: (kind, rows spanned, lanes apart).
    fn diagnose(g: &RevGraph, v: &GraphView) {
        let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
        for e in &v.edges {
            let pts: Vec<(f32, f32)> = e
                .poly
                .windows(2)
                .flat_map(|w| {
                    (1..4).map(move |k| {
                        let t = k as f32 / 4.0;
                        (
                            w[0].0 + (w[1].0 - w[0].0) * t,
                            w[0].1 + (w[1].1 - w[0].1) * t,
                        )
                    })
                })
                .collect();
            let hit = v.boxes.iter().any(|bx| {
                bx.node != e.from as i32
                    && bx.node != e.to as i32
                    && pts.iter().any(|p| {
                        p.0 > bx.x + 1.0
                            && p.0 < bx.x + bx.w - 1.0
                            && p.1 > bx.y + 1.0
                            && p.1 < bx.y + bx.h - 1.0
                    })
            });
            if !hit {
                continue;
            }
            let (a, b) = (&g.nodes[e.from], &g.nodes[e.to]);
            let kind = if a.lane == b.lane {
                "same-lane".to_string()
            } else if g
                .edges
                .iter()
                .any(|x| x.from == e.from && x.to == e.to && x.merge)
            {
                format!(
                    "merge rows{} lanes{}",
                    b.row - a.row,
                    a.lane.abs_diff(b.lane)
                )
            } else {
                format!(
                    "fork/parent rows{} lanes{}",
                    b.row - a.row,
                    a.lane.abs_diff(b.lane)
                )
            };
            *kinds.entry(kind).or_default() += 1;
        }
        for (k, n) in kinds {
            println!("   {n:3} x {k}");
        }
    }

    /// `./dev.sh test -p turtlegit-core real_log_quality -- --ignored --nocapture`: reads every
    /// `target/rg/*.log` (the output of `graph_command` run on a real repository, see
    /// `docs/dev/revgraph_metrics.sh`) and prints layout quality numbers to compare layouts.
    #[test]
    #[ignore]
    fn real_log_quality() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/rg");
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "log"))
        {
            println!("== {}", entry.path().display());
            let commits =
                crate::git::revgraph::parse_graph_log(&std::fs::read(entry.path()).unwrap());
            for preset in Preset::ALL {
                let g = RevGraph::build(&commits, &GraphOptions::preset(preset));
                let v = layout(&g, None, None, 1.0);
                let q = quality(&v);
                println!("{preset:?} edges behind boxes:");
                diagnose(&g, &v);
                println!(
                "{preset:?}: boxes {} lanes {} size {:.0}x{:.0} through-boxes {} total-span {:.0}",
                g.nodes.len(),
                g.lanes,
                q.width,
                q.height,
                q.through_boxes,
                q.total_span
            );
            }
        }
    }
}
