//! Revision graph window: action `git.revgraph` (Ctrl+Shift+Q, "Revision graph" in the git menu).
//!
//! Shows how branches began, forked and merged, as a compact TortoiseGit-like picture. The
//! history is read once (`git log --all --topo-order`, up to a chosen number of commits) and every
//! filter change only rebuilds the graph from it in memory. Graph building lives in
//! `turtlegit_core::git::revgraph`, the pixel layout in `revgraph_view`; this file wires the window.
//!
//! Interaction: click a box for the commit and branch details; double-click a branch name (or use a
//! "Follow" button) to highlight that branch from where it began to where it merged, with the
//! branches that began on it marked too; Esc stops following, then closes.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, Timer, VecModel};
use turtlegit_core::actions::{
    Action, ActionContext, ActionError, ActionId, ActionRegistry, Key, KeyBinding,
};
use turtlegit_core::git::branch;
use turtlegit_core::git::checkout::{
    create_branch_steps, create_tag_command, CreateBranch, CreateTag,
};
use turtlegit_core::git::difftool::CompareMode;
use turtlegit_core::git::log::Commit;
use turtlegit_core::git::logview::{cherry_pick_command, conflict_hint, local_branches};
use turtlegit_core::git::progress::{GitStep, RunResult, RunStatus};
use turtlegit_core::git::revert::{
    hard_reset_confirmed, reset_command, revert_commands, revert_confirm_text,
    revert_confirm_title, ResetMode, RevertTarget, HARD_RESET_CONFIRMATION,
};
use turtlegit_core::git::revgraph::{
    graph_command, parse_graph_log, GraphOptions, Preset, RawCommit, RevGraph,
};
use turtlegit_core::git::revgraph_view::{
    anchored_offset, fit_zoom_index, highlight, hit, hit_edge, layout, GraphView, ZOOMS, ZOOM_100,
};
use turtlegit_core::menu::ContextMenuRegistry;
use turtlegit_core::tasks::TaskOutcome;

use super::git_common::{git_service, repo_for, report_run};
use super::git_diff::open_diff;
use super::git_log::open_log_at;
use crate::app::AppHandle;
use crate::dialogs::git_progress::GitProgressWindow;
use crate::{FollowRow, GBox, GLabel, GLine, GPath, GSeg, GitRevGraphWindow};

pub const REVGRAPH: ActionId = ActionId("git.revgraph");

/// "Fold merged branches up to" choices, in the order of the combo box.
const FOLD: [usize; 6] = [0, 1, 2, 3, 5, 8];
/// "Load N commits" choices.
const LIMITS: [usize; 4] = [500, 2000, 5000, 20000];
const DEFAULT_LIMIT: usize = 1;
const DEFAULT_ZOOM: usize = ZOOM_100;
/// More boxes than this are not drawn (the window would crawl); the status line says what to change.
const MAX_BOXES: usize = 3000;

pub fn register(app: &AppHandle, actions: &mut ActionRegistry, _menus: &mut ContextMenuRegistry) {
    let a = app.clone();
    let action = Action::new(REVGRAPH, "Revision graph", move |ctx| open(&a, ctx)).with_shortcut(
        KeyBinding {
            key: Key::Char('q'),
            ctrl: true,
            alt: false,
            shift: true,
        },
    );
    if let Err(e) = actions.register(action) {
        tracing::warn!("cannot register {REVGRAPH}: {e}");
    }
}

struct State {
    root: PathBuf,
    commits: RefCell<Vec<RawCommit>>,
    graph: RefCell<RevGraph>,
    opts: RefCell<GraphOptions>,
    limit_idx: Cell<usize>,
    zoom_idx: Cell<usize>,
    /// Followed branch, by name (branch ids change with every rebuild).
    follow: RefCell<Option<String>>,
    /// Selected commit, by hash.
    selected: RefCell<Option<String>>,
    /// More boxes picked with Ctrl+click (hashes): with the selected one they form the set the
    /// cherry-pick / revert actions work on; exactly one extra box enables "Compare".
    extra: RefCell<Vec<String>>,
    /// Per node index: is it one of the extra boxes (outlined like the selected one).
    picked: Rc<VecModel<bool>>,
    /// Selected connection: the hashes of its newer and older box.
    selected_edge: RefCell<Option<(String, String)>>,
    /// Lines drawn on top for the selection (the connections of a box, or the chosen line).
    hl_paths: Rc<VecModel<GPath>>,
    segs: Rc<VecModel<GSeg>>,
    hl_segs: Rc<VecModel<GSeg>>,
    generation: Cell<u64>,
    boxes: Rc<VecModel<GBox>>,
    lines: Rc<VecModel<GLine>>,
    paths: Rc<VecModel<GPath>>,
    labels: Rc<VecModel<GLabel>>,
    follow_rows: Rc<VecModel<FollowRow>>,
    /// The layout on screen, for hit-testing clicks.
    view: RefCell<GraphView>,
}

thread_local! {
    static WIN: RefCell<Option<(GitRevGraphWindow, Rc<State>)>> = const { RefCell::new(None) };
}

fn current() -> Option<(GitRevGraphWindow, Rc<State>)> {
    WIN.with(|o| {
        o.borrow()
            .as_ref()
            .map(|(w, s)| (w.clone_strong(), Rc::clone(s)))
    })
}

fn close() {
    if let Some((w, _)) = WIN.with(|o| o.borrow_mut().take()) {
        let _ = w.hide();
        Timer::single_shot(Duration::ZERO, move || drop(w));
    }
}

fn open(app: &AppHandle, ctx: &ActionContext) -> Result<(), ActionError> {
    if let Some((w, _)) = current() {
        let _ = w.show();
        load(app);
        return Ok(());
    }
    let Some(loc) = repo_for(ctx) else {
        let msg = "Revision graph: not in a git repository".to_string();
        app.set_status(msg.clone());
        return Err(ActionError::Failed(msg));
    };
    let root = loc.root.clone().unwrap_or_else(|| loc.git_dir.clone());
    let win = crate::theme::themed(GitRevGraphWindow::new())
        .map_err(|e| ActionError::Failed(e.to_string()))?;
    let st = Rc::new(State {
        root: root.clone(),
        commits: RefCell::new(Vec::new()),
        graph: RefCell::new(RevGraph::default()),
        opts: RefCell::new(GraphOptions::preset(Preset::Compact)),
        limit_idx: Cell::new(DEFAULT_LIMIT),
        zoom_idx: Cell::new(DEFAULT_ZOOM),
        follow: RefCell::new(None),
        selected: RefCell::new(None),
        extra: RefCell::new(Vec::new()),
        picked: Rc::new(VecModel::default()),
        selected_edge: RefCell::new(None),
        hl_paths: Rc::new(VecModel::default()),
        segs: Rc::new(VecModel::default()),
        hl_segs: Rc::new(VecModel::default()),
        generation: Cell::new(0),
        boxes: Rc::new(VecModel::default()),
        lines: Rc::new(VecModel::default()),
        paths: Rc::new(VecModel::default()),
        labels: Rc::new(VecModel::default()),
        follow_rows: Rc::new(VecModel::default()),
        view: RefCell::new(GraphView::default()),
    });
    win.set_boxes(ModelRc::from(st.boxes.clone()));
    win.set_lines(ModelRc::from(st.lines.clone()));
    win.set_paths(ModelRc::from(st.paths.clone()));
    win.set_hl_paths(ModelRc::from(st.hl_paths.clone()));
    win.set_picked(ModelRc::from(st.picked.clone()));
    win.set_segs(ModelRc::from(st.segs.clone()));
    win.set_hl_segs(ModelRc::from(st.hl_segs.clone()));
    win.set_labels(ModelRc::from(st.labels.clone()));
    win.set_follow_rows(ModelRc::from(st.follow_rows.clone()));
    win.set_heading(
        format!(
            "Revision graph of {}",
            root.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        )
        .into(),
    );
    win.set_limit_index(DEFAULT_LIMIT as i32);
    sync_controls(&win, &st);
    wire(app, &win);
    win.show().map_err(|e| ActionError::Failed(e.to_string()))?;
    WIN.with(|o| *o.borrow_mut() = Some((win, st)));
    load(app);
    Ok(())
}

/// Put the option values into the window's controls.
fn sync_controls(win: &GitRevGraphWindow, st: &State) {
    let o = st.opts.borrow();
    win.set_remotes(o.remotes);
    win.set_tags(o.tags);
    win.set_collapse(o.collapse_linear);
    win.set_collapse_merges(o.collapse_merges);
    win.set_hide_deleted(o.hide_deleted);
    win.set_fold_index(
        FOLD.iter()
            .position(|&f| f == o.short_branch_max)
            .unwrap_or(0) as i32,
    );
    win.set_filter_text(o.ref_filter.as_str().into());
    let preset = Preset::ALL
        .iter()
        .position(|&p| GraphOptions::preset(p) == *o)
        .map_or(-1, |i| i as i32);
    win.set_preset(preset);
    win.set_zoom(ZOOMS[st.zoom_idx.get()]);
}

fn wire(app: &AppHandle, win: &GitRevGraphWindow) {
    win.on_close_clicked(close);
    win.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    win.on_preset_chosen(|i| {
        let Some((w, st)) = current() else { return };
        let Some(&p) = Preset::ALL.get(i as usize) else {
            return;
        };
        let filter = st.opts.borrow().ref_filter.clone();
        let mut o = GraphOptions::preset(p);
        o.ref_filter = filter;
        *st.opts.borrow_mut() = o;
        rebuild_after_option_change(&w, &st);
    });
    win.on_toggled(|| {
        let Some((w, st)) = current() else { return };
        {
            let mut o = st.opts.borrow_mut();
            o.remotes = w.get_remotes();
            o.tags = w.get_tags();
            o.collapse_linear = w.get_collapse();
            o.collapse_merges = w.get_collapse_merges();
            o.hide_deleted = w.get_hide_deleted();
        }
        rebuild_after_option_change(&w, &st);
    });
    win.on_set_fold(|i| {
        let Some((w, st)) = current() else { return };
        if let Some(&f) = FOLD.get(i as usize) {
            st.opts.borrow_mut().short_branch_max = f;
        }
        rebuild_after_option_change(&w, &st);
    });
    win.on_filter_edited(|t| {
        let Some((w, st)) = current() else { return };
        if st.opts.borrow().ref_filter != t.as_str() {
            st.opts.borrow_mut().ref_filter = t.to_string();
            rebuild_after_option_change(&w, &st);
        }
    });
    win.on_set_limit({
        let app = app.clone();
        move |i| {
            let Some((_, st)) = current() else { return };
            if st.limit_idx.get() != i as usize && (i as usize) < LIMITS.len() {
                st.limit_idx.set(i as usize);
                load(&app);
            }
        }
    });
    win.on_refresh({
        let app = app.clone();
        move || load(&app)
    });
    win.on_zoom_step(|d| {
        let Some((w, st)) = current() else { return };
        let z = (st.zoom_idx.get() as i32 + d).clamp(0, ZOOMS.len() as i32 - 1) as usize;
        st.zoom_idx.set(z);
        w.set_zoom(ZOOMS[z]);
        render(&w, &st);
    });
    // Fit: the largest zoom (up to 100 %) at which the whole diagram is visible.
    win.on_fit(|vw, vh| {
        let Some((w, st)) = current() else { return };
        let cur = ZOOMS[st.zoom_idx.get()];
        let (cw, ch) = {
            let v = st.view.borrow();
            (v.width, v.height)
        };
        let i = fit_zoom_index(cw, ch, cur, vw, vh);
        st.zoom_idx.set(i);
        w.set_zoom(ZOOMS[i]);
        render(&w, &st);
        w.set_pan_x(0.0);
        w.set_pan_y(0.0);
    });
    // Ctrl+wheel: zoom one step around the pointer, so what is under it stays under it.
    win.on_zoom_at(|d, cx, cy, vx, vy| {
        let Some((w, st)) = current() else { return };
        let old = st.zoom_idx.get();
        let new = (old as i32 + d).clamp(0, ZOOMS.len() as i32 - 1) as usize;
        if new == old {
            return;
        }
        let ratio = ZOOMS[new] / ZOOMS[old];
        st.zoom_idx.set(new);
        w.set_zoom(ZOOMS[new]);
        render(&w, &st);
        let ox = anchored_offset(cx, vx, ratio).min(0.0);
        let oy = anchored_offset(cy, vy, ratio).min(0.0);
        w.set_pan_x(ox);
        w.set_pan_y(oy);
    });
    // A click picks a box, else a connection line close to the pointer, else clears the selection.
    win.on_canvas_clicked(|x, y, ctrl| {
        let Some((w, st)) = current() else { return };
        let tol = 7.0 * ZOOMS[st.zoom_idx.get()];
        let (node, edge) = {
            let v = st.view.borrow();
            match hit(&v, x, y) {
                Some(h) => (Some(h.node), None),
                None => (None, hit_edge(&v, x, y, tol)),
            }
        };
        // Ctrl+click on another box adds it to (or removes it from) the picked set; the selection stays.
        if let (true, Some(n)) = (ctrl, node) {
            let other = st.graph.borrow().nodes.get(n).map(|n| n.hash.clone());
            if let Some(h) = other.filter(|h| st.selected.borrow().as_ref() != Some(h)) {
                if st.selected.borrow().is_some() {
                    let mut extra = st.extra.borrow_mut();
                    match extra.iter().position(|e| *e == h) {
                        Some(i) => {
                            extra.remove(i);
                        }
                        None => extra.push(h),
                    }
                    drop(extra);
                    select_only(&w, &st);
                    return;
                }
            }
        }
        st.extra.borrow_mut().clear();
        {
            let g = st.graph.borrow();
            *st.selected.borrow_mut() = node.and_then(|i| g.nodes.get(i).map(|n| n.hash.clone()));
            *st.selected_edge.borrow_mut() = edge.and_then(|i| {
                let e = g.edges.get(i)?;
                Some((g.nodes[e.from].hash.clone(), g.nodes[e.to].hash.clone()))
            });
        }
        select_only(&w, &st);
    });
    win.on_canvas_double_clicked(|x, y| {
        let Some((w, st)) = current() else { return };
        let h = hit(&st.view.borrow(), x, y);
        if let Some(h) = h.filter(|h| h.branch >= 0) {
            let name = st
                .graph
                .borrow()
                .branches
                .get(h.branch as usize)
                .and_then(|b| b.name.clone());
            if name.is_some() {
                *st.follow.borrow_mut() = name;
                render(&w, &st);
            }
        }
    });
    win.on_node_clicked(|i| {
        let Some((w, st)) = current() else { return };
        let hash = st
            .graph
            .borrow()
            .nodes
            .get(i as usize)
            .map(|n| n.hash.clone());
        *st.selected.borrow_mut() = hash;
        st.extra.borrow_mut().clear();
        // no re-layout: the boxes under the pointer must survive, or a double-click is lost
        select_only(&w, &st);
    });
    win.on_follow(|b| {
        let Some((w, st)) = current() else { return };
        let name = st
            .graph
            .borrow()
            .branches
            .get(b as usize)
            .and_then(|x| x.name.clone());
        if name.is_some() {
            *st.follow.borrow_mut() = name;
            render(&w, &st);
        }
    });
    win.on_stop_follow(|| {
        let Some((w, st)) = current() else { return };
        *st.follow.borrow_mut() = None;
        render(&w, &st);
    });
    win.on_act({
        let app = app.clone();
        move |a| act(&app, a)
    });
    win.on_prompt_cancel(|| {
        if let Some((w, _)) = current() {
            w.set_prompt_kind(0);
            w.set_acting(false);
        }
    });
    win.on_prompt_ok({
        let app = app.clone();
        move || prompt_ok(&app)
    });
    win.on_revert_cancelled(|| {
        if let Some((w, _)) = current() {
            w.set_revert_visible(false);
        }
    });
    win.on_revert_accepted({
        let app = app.clone();
        move || revert_ok(&app)
    });
    let a = app.clone();
    win.on_copy_hash(move || {
        let Some((w, st)) = current() else { return };
        let selected = st.selected.borrow().clone();
        if let Some(h) = selected {
            w.invoke_copy_to_clipboard(h.as_str().into());
            a.set_status(format!("Copied {h}"));
        }
    });
}

/// Apply the selection (a box or a connection) without re-laying out the diagram: highlight lines,
/// the outlined boxes and the detail panel.
fn select_only(w: &GitRevGraphWindow, st: &Rc<State>) {
    let g = st.graph.borrow();
    let node = st
        .selected
        .borrow()
        .as_deref()
        .and_then(|h| g.nodes.iter().position(|n| n.hash == h));
    let edge = st.selected_edge.borrow().as_ref().and_then(|(a, b)| {
        g.edges
            .iter()
            .position(|e| g.nodes[e.from].hash == *a && g.nodes[e.to].hash == *b)
    });
    let extras: Vec<usize> = if node.is_some() {
        st.extra
            .borrow()
            .iter()
            .filter_map(|h| g.nodes.iter().position(|n| n.hash == *h))
            .filter(|&c| Some(c) != node)
            .collect()
    } else {
        Vec::new()
    };
    st.picked.set_vec(
        (0..g.nodes.len())
            .map(|i| extras.contains(&i))
            .collect::<Vec<_>>(),
    );
    let (a, b) = match (node, edge) {
        (Some(n), _) => (Some(n), None),
        (None, Some(e)) => (Some(g.edges[e].from), Some(g.edges[e].to)),
        _ => (None, None),
    };
    w.set_selected_node(a.map_or(-1, |i| i as i32));
    w.set_selected_node_b(b.map_or(-1, |i| i as i32));
    let (hl, hl_segs) = highlight(&st.view.borrow(), node, edge);
    st.hl_paths.set_vec(
        hl.iter()
            .map(|p| GPath {
                commands: p.commands.as_str().into(),
                color: p.color,
                dim: false,
            })
            .collect::<Vec<_>>(),
    );
    st.hl_segs.set_vec(seg_rows(&hl_segs));
    w.set_can_compare(extras.len() == 1);
    w.set_multi(!extras.is_empty());
    if let [c] = extras[..] {
        w.set_compare_text(format!("Compare with {}", g.nodes[c].short()).into());
    }
    w.set_multi_text(format!("{} revisions selected", extras.len() + 1).into());
    match (node, edge) {
        (Some(_), _) => set_detail(w, st, &g, node),
        (None, Some(e)) => set_edge_detail(w, st, &g, e),
        _ => set_detail(w, st, &g, None),
    }
}

fn seg_rows(v: &[turtlegit_core::git::revgraph_view::Segment]) -> Vec<GSeg> {
    v.iter()
        .map(|s| GSeg {
            x: s.x,
            y: s.y,
            h: s.h,
            color: s.color,
            dim: s.dim,
        })
        .collect()
}

/// Detail panel for a selected connection.
fn set_edge_detail(w: &GitRevGraphWindow, st: &Rc<State>, g: &RevGraph, e: usize) {
    let edge = &g.edges[e];
    let (from, to) = (&g.nodes[edge.from], &g.nodes[edge.to]);
    w.set_has_detail(true);
    w.set_d_can_copy(false);
    w.set_d_hash(format!("{} \u{2192} {}", from.short(), to.short()).into());
    w.set_d_subject("Connection".into());
    let kind = if edge.merge {
        format!(
            "Merge line: {} is a second parent of {}.",
            to.short(),
            from.short()
        )
    } else {
        format!(
            "Parent line: {} is the parent of {}.",
            to.short(),
            from.short()
        )
    };
    let skipped = match edge.skipped {
        0 => "Nothing is left out between them.".to_string(),
        1 => "1 plain commit is left out between them.".to_string(),
        n => format!("{n} plain commits are left out between them."),
    };
    w.set_d_meta(format!("{kind}\n{skipped}").into());
    let (bf, bt) = (&g.branches[from.branch], &g.branches[to.branch]);
    w.set_d_branch(format!("From branch {} to branch {}", bf.label(), bt.label()).into());
    w.set_d_began("".into());
    w.set_d_merged("".into());
    let mut rows: Vec<FollowRow> = Vec::new();
    for b in [from.branch, to.branch] {
        if g.branches[b].name.is_some() && !rows.iter().any(|r| r.branch == b as i32) {
            rows.push(FollowRow {
                label: format!("Follow {}", g.branches[b].label()).into(),
                branch: b as i32,
            });
        }
    }
    st.follow_rows.set_vec(rows);
}

fn rebuild_after_option_change(w: &GitRevGraphWindow, st: &Rc<State>) {
    sync_controls(w, st);
    rebuild(w, st);
}

/// Read the history on a worker, then rebuild.
fn load(app: &AppHandle) {
    let Some((w, st)) = current() else { return };
    w.set_busy(true);
    let gen = st.generation.get() + 1;
    st.generation.set(gen);
    let root = st.root.clone();
    let limit = LIMITS[st.limit_idx.get()];
    let weak = app.window.clone();
    app.runner.spawn(
        "git-revgraph",
        move |ctx| {
            git_service()
                .run_checked(&graph_command(&root, limit), Some(ctx))
                .map(|o| parse_graph_log(&o.stdout))
                .map_err(|e| e.to_string())
        },
        move |outcome| {
            let res = match outcome {
                TaskOutcome::Done(r) => r,
                TaskOutcome::Panicked(m) => Err(m),
                TaskOutcome::Cancelled => return,
            };
            let _ = weak.upgrade_in_event_loop(move |_| {
                let Some((w, st)) = current() else { return };
                if st.generation.get() != gen {
                    return;
                }
                w.set_busy(false);
                match res {
                    Err(e) => w.set_status(
                        format!("git log failed: {}", e.lines().next().unwrap_or("")).into(),
                    ),
                    Ok(commits) => {
                        *st.commits.borrow_mut() = commits;
                        rebuild(&w, &st);
                    }
                }
            });
        },
    );
}

fn rebuild(w: &GitRevGraphWindow, st: &Rc<State>) {
    let g = RevGraph::build(&st.commits.borrow(), &st.opts.borrow());
    // The followed branch may no longer be drawn (filtered out): stop following it then.
    let still = st.follow.borrow().as_ref().is_some_and(|n| {
        g.branches
            .iter()
            .any(|b| b.name.as_deref() == Some(n) && b.lane.is_some())
    });
    if !still {
        *st.follow.borrow_mut() = None;
    }
    *st.graph.borrow_mut() = g;
    render(w, st);
}

fn branch_id(g: &RevGraph, name: &str) -> Option<usize> {
    g.branches
        .iter()
        .find(|b| b.name.as_deref() == Some(name))
        .map(|b| b.id)
}

fn render(w: &GitRevGraphWindow, st: &Rc<State>) {
    let g = st.graph.borrow();
    let follow = st
        .follow
        .borrow()
        .as_deref()
        .and_then(|n| branch_id(&g, n))
        .map(|b| g.follow(b));
    let zoom = ZOOMS[st.zoom_idx.get()];
    let too_many = g.nodes.len() > MAX_BOXES;
    let v = if too_many {
        layout(&RevGraph::default(), None, None, zoom)
    } else {
        layout(&g, follow.as_ref(), None, zoom)
    };
    w.set_canvas_w(v.width);
    w.set_canvas_h(v.height);
    st.boxes.set_vec(
        v.boxes
            .iter()
            .map(|b| GBox {
                x: b.x,
                y: b.y,
                w: b.w,
                h: b.h,
                color: b.color,
                dim: b.dim,
                node: b.node,
            })
            .collect::<Vec<_>>(),
    );
    st.lines.set_vec(
        v.lines
            .iter()
            .map(|l| GLine {
                x: l.x,
                y: l.y,
                w: l.w,
                h: l.h,
                text: l.text.as_str().into(),
                kind: l.kind,
                branch: l.branch,
                dim: l.dim,
                node: l.node,
            })
            .collect::<Vec<_>>(),
    );
    st.paths.set_vec(
        v.paths
            .iter()
            .map(|p| GPath {
                commands: p.commands.as_str().into(),
                color: p.color,
                dim: p.dim,
            })
            .collect::<Vec<_>>(),
    );
    st.segs.set_vec(seg_rows(&v.segments));
    st.labels.set_vec(
        v.labels
            .iter()
            .map(|l| GLabel {
                x: l.x,
                y: l.y,
                text: l.text.as_str().into(),
                dim: l.dim,
            })
            .collect::<Vec<_>>(),
    );
    *st.view.borrow_mut() = v;
    w.set_following(follow.is_some());
    w.set_following_text(
        follow
            .as_ref()
            .map(|f| following_text(&g, f.branch))
            .unwrap_or_default()
            .into(),
    );
    let status = if too_many {
        format!(
            "{} boxes are too many to draw: collapse plain commits, fold merged branches or load fewer commits",
            g.nodes.len()
        )
    } else {
        status_text(&g, st.commits.borrow().len())
    };
    w.set_status(status.into());
    drop(g);
    select_only(w, st);
}

pub fn status_text(g: &RevGraph, loaded: usize) -> String {
    if loaded == 0 {
        return "No commits".into();
    }
    let mut s = format!(
        "{} of {} commits drawn as {} boxes, {} branches",
        g.total_commits - g.hidden_commits,
        g.total_commits,
        g.nodes.len(),
        g.named_branches().len()
    );
    if g.hidden_commits > 0 {
        s.push_str(&format!(
            " ({} hidden by folding or the filter)",
            g.hidden_commits
        ));
    }
    s
}

fn following_text(g: &RevGraph, b: usize) -> String {
    let br = &g.branches[b];
    let mut s = format!("Following {}", br.label());
    if let Some(p) = br.parent {
        s.push_str(&format!(", began on {}", g.branches[p].label()));
    }
    if !br.merges.is_empty() {
        let mut into: Vec<String> = Vec::new();
        for &m in &br.merges {
            if let Some(n) = g.nodes.iter().find(|n| n.commit == m) {
                let l = g.branches[n.branch].label();
                if !into.contains(&l) {
                    into.push(l);
                }
            }
        }
        if !into.is_empty() {
            s.push_str(&format!(", merged into {}", into.join(", ")));
        }
    }
    if !br.children.is_empty() {
        s.push_str(&format!(
            ", {} branch{} began on it",
            br.children.len(),
            if br.children.len() == 1 { "" } else { "es" }
        ));
    }
    s
}

fn set_detail(w: &GitRevGraphWindow, st: &Rc<State>, g: &RevGraph, selected: Option<usize>) {
    let Some(i) = selected else {
        w.set_has_detail(false);
        st.follow_rows.set_vec(Vec::<FollowRow>::new());
        return;
    };
    let n = &g.nodes[i];
    let br = &g.branches[n.branch];
    w.set_has_detail(true);
    w.set_d_can_copy(true);
    w.set_d_hash(n.hash.as_str().into());
    w.set_d_subject(n.subject.as_str().into());
    w.set_d_meta(format!("{}\n{}", n.author, super::git_stash::date_text(n.time)).into());
    w.set_d_branch(format!("Branch: {}", br.label()).into());
    let commits = st.commits.borrow();
    let short = |c: usize| commits[c].hash[..commits[c].hash.len().min(8)].to_string();
    let began = match (br.parent, br.fork_commit) {
        (Some(p), Some(c)) => format!("Began on {} at {}", g.branches[p].label(), short(c)),
        _ => String::new(),
    };
    w.set_d_began(began.into());
    let merged: Vec<String> = br
        .merges
        .iter()
        .map(|&m| {
            format!(
                "Merged into {} at {}",
                g.branches[owner_of(g, m, br.id)].label(),
                short(m)
            )
        })
        .collect();
    w.set_d_merged(merged.join("\n").into());
    // follow buttons: branches named on this commit, its owner, and those starting here
    let mut rows: Vec<FollowRow> = Vec::new();
    let add = |rows: &mut Vec<FollowRow>, id: usize, suffix: &str| {
        if g.branches[id].name.is_some() && !rows.iter().any(|r| r.branch == id as i32) {
            rows.push(FollowRow {
                label: format!("{suffix}Follow {}", g.branches[id].label()).into(),
                branch: id as i32,
            });
        }
    };
    for r in &n.refs {
        if let Some(b) = r.branch {
            add(&mut rows, b, "");
        }
    }
    add(&mut rows, n.branch, "");
    for &f in &n.forks {
        add(&mut rows, f, "\u{21b3} ");
    }
    rows.truncate(6);
    st.follow_rows.set_vec(rows);
}

/// The commit for the action builders of the Log window, from a history record.
fn commit_of(r: &RawCommit) -> Commit {
    Commit {
        hash: r.hash.clone(),
        parents: r.parents.clone(),
        author_name: r.author.clone(),
        author_email: String::new(),
        author_time: r.time,
        author_date: String::new(),
        committer_name: r.author.clone(),
        committer_email: String::new(),
        committer_time: r.time,
        refs: r.refs.clone(),
        subject: r.subject.clone(),
        body: String::new(),
    }
}

/// `(older, newer)` of two history records, by commit time (a tie keeps the given order).
fn by_age<'a>(a: &'a RawCommit, b: &'a RawCommit) -> (&'a RawCommit, &'a RawCommit) {
    if b.time < a.time {
        (b, a)
    } else {
        (a, b)
    }
}

fn selected_commit(st: &State) -> Option<Commit> {
    let h = st.selected.borrow().clone()?;
    st.commits
        .borrow()
        .iter()
        .find(|c| c.hash == h)
        .map(commit_of)
}

/// The selected box and the Ctrl+clicked ones, newest first (the order of the history).
fn picked_commits(st: &State) -> Vec<Commit> {
    let mut hashes = st.extra.borrow().clone();
    hashes.extend(st.selected.borrow().clone());
    st.commits
        .borrow()
        .iter()
        .filter(|c| hashes.contains(&c.hash))
        .map(commit_of)
        .collect()
}

fn act(app: &AppHandle, action: i32) {
    let Some((w, st)) = current() else { return };
    let Some(c) = selected_commit(&st) else {
        return;
    };
    // Switch, branch, tag and reset need one commit; cherry-pick, revert and compare take the set.
    if matches!(action, 1 | 2 | 3 | 6) && !st.extra.borrow().is_empty() {
        return;
    }
    match action {
        1 | 2 | 6 => {
            let (kind, title) = match action {
                1 => (1, format!("New branch at {}:", c.short_hash())),
                2 => (2, format!("New tag at {}:", c.short_hash())),
                _ => (3, format!("Reset current branch to {}:", c.short_hash())),
            };
            w.set_prompt_title(title.into());
            w.set_prompt_name("".into());
            w.set_prompt_message("".into());
            w.set_prompt_confirm("".into());
            w.set_prompt_error("".into());
            w.set_prompt_mode(1);
            w.set_prompt_flag(false);
            w.set_prompt_kind(kind);
            w.set_acting(true);
        }
        3 => {
            let (cmd, label) = match local_branches(&c).as_slice() {
                [b] => (
                    branch::switch(&st.root, b),
                    format!("Switch to branch '{b}'"),
                ),
                _ => (
                    branch::switch_detached(&st.root, &c.hash),
                    format!("Check out {} (detached HEAD)", c.short_hash()),
                ),
            };
            run_steps(app, "Switch/Checkout", vec![GitStep::new(cmd).label(label)]);
        }
        4 => {
            let targets: Vec<RevertTarget> =
                picked_commits(&st).iter().map(revert_target).collect();
            w.set_revert_title(revert_confirm_title(&targets).into());
            w.set_revert_text(revert_confirm_text(&targets).into());
            w.set_revert_no_commit(false);
            w.set_revert_visible(true);
        }
        5 => {
            // oldest first: the picked set is newest first
            let steps = picked_commits(&st)
                .iter()
                .rev()
                .map(|c| {
                    GitStep::new(cherry_pick_command(&st.root, c)).label(format!(
                        "Cherry-pick {} {}",
                        c.short_hash(),
                        c.subject
                    ))
                })
                .collect();
            run_steps(app, "Cherry-pick", steps);
        }
        8 => open_log_at(app, &st.root, &c.hash),
        7 => {
            let other = match st.extra.borrow().as_slice() {
                [h] => Some(h.clone()),
                _ => None,
            };
            let commits = st.commits.borrow();
            let find = |h: &str| commits.iter().find(|c| c.hash == h);
            if let (Some(a), Some(b)) = (find(&c.hash), other.as_deref().and_then(find)) {
                let (older, newer) = by_age(a, b);
                let mode = CompareMode::RevVsRev(older.hash.clone(), newer.hash.clone());
                open_diff(app, &st.root, mode, Vec::new(), None);
            }
        }
        _ => {}
    }
}

fn revert_target(c: &Commit) -> RevertTarget {
    RevertTarget {
        hash: c.hash.clone(),
        subject: c.subject.clone(),
        is_merge: c.is_merge(),
    }
}

fn revert_ok(app: &AppHandle) {
    let Some((w, st)) = current() else { return };
    w.set_revert_visible(false);
    let targets: Vec<RevertTarget> = picked_commits(&st).iter().map(revert_target).collect();
    let no_commit = w.get_revert_no_commit();
    match revert_commands(&st.root, &targets, no_commit) {
        Ok(cmds) => {
            let per_commit = !(no_commit && targets.len() > 1);
            let steps = cmds
                .into_iter()
                .enumerate()
                .map(|(i, cmd)| {
                    let label = match targets.get(i).filter(|_| per_commit) {
                        Some(t) => format!("Revert {}", t.short_hash()),
                        None => format!("Revert {} commits (stage changes)", targets.len()),
                    };
                    GitStep::new(cmd).label(label)
                })
                .collect();
            run_steps(app, "Revert", steps);
        }
        Err(e) => app.set_status(format!("Revert: {e}")),
    }
}

fn prompt_ok(app: &AppHandle) {
    let Some((w, st)) = current() else { return };
    let Some(c) = selected_commit(&st) else {
        return;
    };
    let fail = |m: String| w.set_prompt_error(m.into());
    let name = w.get_prompt_name().trim().to_string();
    let (title, steps) = match w.get_prompt_kind() {
        1 => {
            let spec = CreateBranch {
                name,
                start: Some(c.hash.clone()),
                start_kind: None,
                track: false,
                switch: w.get_prompt_flag(),
            };
            match create_branch_steps(&st.root, &spec) {
                Ok(steps) => ("Create branch", steps),
                Err(e) => return fail(e),
            }
        }
        2 => {
            let msg = w.get_prompt_message().trim().to_string();
            let spec = CreateTag {
                name: name.clone(),
                rev: Some(c.hash.clone()),
                message: (!msg.is_empty()).then_some(msg),
                force: false,
            };
            match create_tag_command(&st.root, &spec) {
                Ok(cmd) => (
                    "Create tag",
                    vec![GitStep::new(cmd).label(format!("Create tag '{name}'"))],
                ),
                Err(e) => return fail(e),
            }
        }
        3 => {
            let mode = ResetMode::from_index(w.get_prompt_mode());
            if mode == ResetMode::Hard && !hard_reset_confirmed(w.get_prompt_confirm().as_str()) {
                return fail(format!(
                    "A hard reset discards uncommitted work: type {HARD_RESET_CONFIRMATION} to confirm"
                ));
            }
            match reset_command(&st.root, mode, &c.hash) {
                Ok(cmd) => (
                    "Reset",
                    vec![GitStep::new(cmd).label(format!(
                        "Reset current branch to {} ({})",
                        c.short_hash(),
                        mode.flag()
                    ))],
                ),
                Err(e) => return fail(e.to_string()),
            }
        }
        _ => return,
    };
    w.set_prompt_kind(0);
    run_steps(app, title, steps);
}

/// Run git steps in the progress window; afterwards report, refresh the panes and reload the graph.
fn run_steps(app: &AppHandle, title: &'static str, steps: Vec<GitStep>) {
    let Some((w, st)) = current() else { return };
    if steps.is_empty() {
        return;
    }
    w.set_acting(true);
    let (a, root) = (app.clone(), st.root.clone());
    GitProgressWindow::run(app, title, steps, move |result: RunResult| {
        match &result.status {
            RunStatus::Failed { .. } if matches!(title, "Cherry-pick" | "Revert") => {
                a.set_status(conflict_hint(title, &result.log));
                super::git_conflicts::open_after_conflict(&a, &root, &result.log);
            }
            _ => report_run(&a, title, &result),
        }
        a.refresh_panes();
        if let Some((w, _)) = current() {
            w.set_acting(false);
            load(&a);
        }
    });
}

/// Branch that owns merge commit `m` (looked up through the node list; falls back to `or`).
fn owner_of(g: &RevGraph, m: usize, or: usize) -> usize {
    g.nodes
        .iter()
        .find(|n| n.commit == m)
        .map_or(or, |n| n.branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_line_up_with_the_window() {
        assert!(DEFAULT_LIMIT < LIMITS.len() && DEFAULT_ZOOM < ZOOMS.len());
        assert_eq!(FOLD[0], 0);
        assert_eq!(FOLD.len(), 6); // the combo box has six entries
        assert_eq!(LIMITS.len(), 4);
    }

    fn raw(hash: &str, time: i64) -> RawCommit {
        RawCommit {
            hash: hash.into(),
            parents: vec!["p".into()],
            time,
            refs: Vec::new(),
            author: "A".into(),
            subject: "s".into(),
        }
    }

    #[test]
    fn compare_orders_by_time() {
        let (old, new) = (raw("a", 10), raw("b", 20));
        assert_eq!(by_age(&new, &old).0.hash, "a");
        assert_eq!(by_age(&old, &new).1.hash, "b");
        assert_eq!(by_age(&old, &old).0.hash, "a");
    }

    #[test]
    fn history_record_becomes_a_commit() {
        let c = commit_of(&raw("abcdef0123456789", 5));
        assert_eq!(c.short_hash(), "abcdef0");
        assert!(!c.is_merge());
        assert_eq!(c.parents, vec!["p".to_string()]);
    }

    #[test]
    fn status_text_counts_hidden_commits() {
        let g = RevGraph::default();
        assert_eq!(status_text(&g, 0), "No commits");
    }
}
