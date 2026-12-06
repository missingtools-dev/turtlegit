//! Revision graph: a compact, TortoiseGit-like picture of how branches fork and merge.
//!
//! Pipeline (all pure, no UI):
//! 1. `graph_command` / `parse_graph_log`: one light `git log --all --topo-order` record per commit.
//! 2. `RevGraph::build`: works out which branch *owns* each commit, where each branch began (its fork
//!    point) and where it was merged, optionally hides short-lived branches, keeps only the
//!    interesting commits (ref tips, forks, merges, roots) and collapses the runs in between into
//!    edges that remember how many commits they skip.
//! 3. A layered layout: `row` (depth from the newest tips, so side branches sit beside the main line)
//!    and `lane` (a column per branch, reused when branches do not overlap in rows).
//!
//! Branch origin is a heuristic, git does not record it: branches claim commits along their
//! first-parent chain in priority order (default branch first); the commit where a chain meets a
//! commit owned by another branch is its fork point.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::log::{parse_decorations, RefLabel};
use super::GitCommand;

const REC: u8 = 0x1e;

/// The few fields the graph needs of one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawCommit {
    pub hash: String,
    pub parents: Vec<String>,
    pub time: i64,
    pub refs: Vec<RefLabel>,
    pub author: String,
    pub subject: String,
}

/// `git log --all --topo-order` limited to `max_commits`, in the format `parse_graph_log` reads.
pub fn graph_command(cwd: &Path, max_commits: usize) -> GitCommand {
    GitCommand::new([
        "log".to_string(),
        "--format=%x1e%H%x00%P%x00%ct%x00%D%x00%an%x00%s".to_string(),
        "--decorate=full".to_string(),
        "--no-color".to_string(),
        "--topo-order".to_string(),
        format!("--max-count={max_commits}"),
        "--all".to_string(),
        "--end-of-options".to_string(),
    ])
    .cwd(cwd)
}

pub fn parse_graph_log(bytes: &[u8]) -> Vec<RawCommit> {
    bytes
        .split(|&b| b == REC)
        .filter(|r| !r.iter().all(u8::is_ascii_whitespace))
        .filter_map(|rec| {
            let f: Vec<String> = rec
                .splitn(6, |&b| b == 0)
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            if f.len() < 6 {
                return None;
            }
            Some(RawCommit {
                hash: f[0].trim().to_string(),
                parents: f[1].split_whitespace().map(str::to_string).collect(),
                time: f[2].trim().parse().unwrap_or(0),
                refs: parse_decorations(&f[3]),
                author: f[4].clone(),
                subject: f[5].trim_end().to_string(),
            })
        })
        .collect()
}

/// What the view shows. See the presets for the usual combinations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphOptions {
    pub remotes: bool,
    pub tags: bool,
    /// Draw only ref tips, forks, merges and roots; a run of plain commits becomes one edge.
    pub collapse_linear: bool,
    /// A merge with no ref, no branch starting at it and nothing else of interest is not drawn; the
    /// branch it brought in joins at the nearest box above it.
    pub collapse_merges: bool,
    /// Branches whose ref no longer exists (deleted after a merge) are not drawn.
    pub hide_deleted: bool,
    /// Branches that merged back with at most this many commits of their own are folded into the
    /// merge commit (0 = off).
    pub short_branch_max: usize,
    /// Only fork and merge points, roots and the tips of local branches.
    pub points_only: bool,
    /// Case-insensitive text; when not empty only matching branches, their parents, their children
    /// and what they merged into are shown.
    pub ref_filter: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// Everything with a ref, like TortoiseGit.
    Full,
    /// Remote copies of local branches and short side branches are dropped.
    Compact,
    BranchPoints,
}

impl Preset {
    pub const ALL: [Preset; 3] = [Preset::Full, Preset::Compact, Preset::BranchPoints];

    pub fn label(self) -> &'static str {
        match self {
            Preset::Full => "Full (TortoiseGit-like)",
            Preset::Compact => "Compact",
            Preset::BranchPoints => "Branch points only",
        }
    }
}

impl GraphOptions {
    pub fn preset(p: Preset) -> Self {
        let base = GraphOptions {
            remotes: true,
            tags: true,
            collapse_linear: true,
            collapse_merges: false,
            hide_deleted: true,
            short_branch_max: 0,
            points_only: false,
            ref_filter: String::new(),
        };
        match p {
            Preset::Full => base,
            Preset::Compact => GraphOptions {
                collapse_merges: true,
                short_branch_max: 3,
                tags: false,
                ..base
            },
            Preset::BranchPoints => GraphOptions {
                short_branch_max: 3,
                tags: false,
                points_only: true,
                ..base
            },
        }
    }
}

impl Default for GraphOptions {
    fn default() -> Self {
        Self::preset(Preset::Compact)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphRefKind {
    /// Detached HEAD.
    Head,
    Local,
    Remote,
    Tag,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphRef {
    pub name: String,
    pub kind: GraphRefKind,
    /// The checked-out branch.
    pub current: bool,
    pub branch: Option<usize>,
}

/// A short branch folded into a merge commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Absorbed {
    pub name: Option<String>,
    pub commits: usize,
}

#[derive(Debug, Clone)]
pub struct Node {
    /// Index into the commit list the graph was built from.
    pub commit: usize,
    pub hash: String,
    pub subject: String,
    pub author: String,
    pub time: i64,
    pub refs: Vec<GraphRef>,
    /// Owning branch.
    pub branch: usize,
    pub row: usize,
    pub lane: usize,
    pub is_merge: bool,
    /// Branches that start from this commit.
    pub forks: Vec<usize>,
    pub absorbed: Vec<Absorbed>,
    /// A parent is not in the loaded history.
    pub truncated: bool,
}

impl Node {
    pub fn short(&self) -> &str {
        &self.hash[..self.hash.len().min(8)]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    /// Newer node.
    pub from: usize,
    /// Older node (a parent).
    pub to: usize,
    /// Not the first parent of `from`.
    pub merge: bool,
    /// Plain commits this edge stands for.
    pub skipped: usize,
}

#[derive(Debug, Clone)]
pub struct Branch {
    pub id: usize,
    /// `None` for a branch that no longer exists (deleted after a merge).
    pub name: Option<String>,
    pub current: bool,
    pub default: bool,
    pub has_local: bool,
    pub has_remote: bool,
    /// Commit indices of the ref tips (a local and a remote branch of one name share a branch).
    pub tips: Vec<usize>,
    /// Commits owned by this branch, newest first.
    pub commits: Vec<usize>,
    /// Where the branch began: the commit of the parent branch it grew from.
    pub fork_commit: Option<usize>,
    pub parent: Option<usize>,
    /// Merge commits that merged this branch into another.
    pub merges: Vec<usize>,
    /// Branches that began on this one.
    pub children: Vec<usize>,
    /// Not drawn (short branch folded away, deleted branch hidden, or filtered out).
    pub hidden: bool,
    /// Hidden because it is short and was merged back (the merge box notes it).
    pub folded: bool,
    pub lane: Option<usize>,
    /// Stable colour slot.
    pub color: usize,
}

impl Branch {
    pub fn label(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| "(deleted branch)".into())
    }
}

#[derive(Debug, Clone, Default)]
pub struct RevGraph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub branches: Vec<Branch>,
    pub rows: usize,
    pub lanes: usize,
    pub total_commits: usize,
    /// Commits folded away or filtered out (not drawn at all).
    pub hidden_commits: usize,
}

/// Nodes and edges highlighted by "follow this branch".
#[derive(Debug, Clone, Default)]
pub struct Follow {
    pub branch: usize,
    /// Per node: on the followed branch, its fork point, or a merge that took it in.
    pub primary: Vec<bool>,
    /// Per node: on a branch that began on the followed one.
    pub related: Vec<bool>,
}

impl Follow {
    pub fn lit(&self, node: usize) -> bool {
        self.primary.get(node).copied().unwrap_or(false)
            || self.related.get(node).copied().unwrap_or(false)
    }
    pub fn edge_lit(&self, e: &Edge) -> bool {
        self.lit(e.from) && self.lit(e.to)
    }
}

const DEFAULT_NAMES: [&str; 3] = ["main", "master", "trunk"];
const DEVELOP_NAMES: [&str; 3] = ["develop", "dev", "development"];
/// Lane choice: cost of one box crossed by a connector, and of one lane away from the parent.
const LANE_CROSS_COST: usize = 3;
const LANE_DIST_COST: usize = 2;
/// Opening a new lane (a column of width for the whole diagram).
const LANE_NEW_COST: usize = 8;

const PALETTE: usize = 8;

fn remote_branch_key(name: &str) -> Option<&str> {
    // "origin/feature/x" -> "feature/x"; "origin/HEAD" is a pointer, not a branch.
    let (_, rest) = name.split_once('/')?;
    if rest == "HEAD" {
        return None;
    }
    Some(rest)
}

impl RevGraph {
    pub fn build(commits: &[RawCommit], opts: &GraphOptions) -> RevGraph {
        let n = commits.len();
        let idx: HashMap<&str, usize> = commits
            .iter()
            .enumerate()
            .map(|(i, c)| (c.hash.as_str(), i))
            .collect();
        let mut parents: Vec<Vec<usize>> = Vec::with_capacity(n);
        let mut truncated = vec![false; n];
        for (i, c) in commits.iter().enumerate() {
            let mut p = Vec::new();
            for h in &c.parents {
                match idx.get(h.as_str()) {
                    Some(&j) => p.push(j),
                    None => truncated[i] = true,
                }
            }
            parents.push(p);
        }

        // ---- branches from refs ----
        let mut branches: Vec<Branch> = Vec::new();
        let mut by_key: HashMap<String, usize> = HashMap::new();
        let mut head_commit: Option<usize> = None;
        let mut current_key: Option<String> = None;
        let new_branch = |branches: &mut Vec<Branch>, name: Option<String>| -> usize {
            let id = branches.len();
            branches.push(Branch {
                id,
                name,
                current: false,
                default: false,
                has_local: false,
                has_remote: false,
                tips: Vec::new(),
                commits: Vec::new(),
                fork_commit: None,
                parent: None,
                merges: Vec::new(),
                children: Vec::new(),
                hidden: false,
                folded: false,
                lane: None,
                color: 0,
            });
            id
        };
        for (i, c) in commits.iter().enumerate() {
            let mut prev_head = false;
            for r in &c.refs {
                match r {
                    RefLabel::Head => {
                        head_commit = Some(i);
                        prev_head = true;
                        continue;
                    }
                    RefLabel::LocalBranch(name) => {
                        let id = *by_key
                            .entry(name.clone())
                            .or_insert_with(|| new_branch(&mut branches, Some(name.clone())));
                        branches[id].has_local = true;
                        branches[id].tips.push(i);
                        if prev_head {
                            branches[id].current = true;
                            current_key = Some(name.clone());
                        }
                    }
                    RefLabel::RemoteBranch(name) if opts.remotes => {
                        if let Some(key) = remote_branch_key(name) {
                            let id = *by_key.entry(key.to_string()).or_insert_with(|| {
                                new_branch(&mut branches, Some(key.to_string()))
                            });
                            branches[id].has_remote = true;
                            branches[id].tips.push(i);
                        }
                    }
                    _ => {}
                }
                prev_head = false;
            }
        }
        // Priority: default branch, develop, then older tips first (stable parents claim first).
        let default_key = DEFAULT_NAMES
            .iter()
            .find(|k| by_key.contains_key(**k))
            .map(|k| k.to_string())
            .or(current_key);
        let develop_key = DEVELOP_NAMES
            .iter()
            .find(|k| by_key.contains_key(**k))
            .map(|k| k.to_string());
        let tip_time = |b: &Branch| b.tips.iter().map(|&t| commits[t].time).max().unwrap_or(0);
        let mut order: Vec<usize> = (0..branches.len()).collect();
        order.sort_by(|&a, &b| {
            let rank = |id: usize| {
                let name = branches[id].name.as_deref();
                if name == default_key.as_deref() {
                    0
                } else if name == develop_key.as_deref() {
                    1
                } else {
                    2
                }
            };
            rank(a)
                .cmp(&rank(b))
                .then(tip_time(&branches[a]).cmp(&tip_time(&branches[b])))
                .then(branches[a].name.cmp(&branches[b].name))
        });
        for &id in &order {
            let nm = branches[id].name.as_deref();
            branches[id].default = nm.is_some() && nm == default_key.as_deref();
        }

        // ---- ownership along first-parent chains ----
        let mut owner: Vec<Option<usize>> = vec![None; n];
        let walk =
            |branches: &mut Vec<Branch>, owner: &mut Vec<Option<usize>>, id: usize, tip: usize| {
                let mut cur = tip;
                loop {
                    match owner[cur] {
                        None => {
                            owner[cur] = Some(id);
                            branches[id].commits.push(cur);
                        }
                        Some(o) if o == id => break,
                        Some(o) => {
                            if branches[id].fork_commit.is_none() {
                                branches[id].fork_commit = Some(cur);
                                branches[id].parent = Some(o);
                            }
                            break;
                        }
                    }
                    match parents[cur].first() {
                        Some(&p) => cur = p,
                        None => break,
                    }
                }
            };
        for &id in &order {
            let mut tips = branches[id].tips.clone();
            tips.sort_unstable();
            tips.dedup();
            for t in tips {
                walk(&mut branches, &mut owner, id, t);
            }
            branches[id].commits.sort_unstable();
        }
        // Commits reachable only through merge parents: branches that no longer exist.
        for i in 0..n {
            if owner[i].is_none() {
                let id = new_branch(&mut branches, None);
                branches[id].tips.push(i);
                walk(&mut branches, &mut owner, id, i);
                branches[id].commits.sort_unstable();
                order.push(id);
            }
        }
        let owner: Vec<usize> = owner
            .into_iter()
            .map(|o| o.expect("every commit is owned"))
            .collect();

        // ---- merges and children ----
        for m in 0..n {
            for &p in parents[m].iter().skip(1) {
                let (bo, mo) = (owner[p], owner[m]);
                if bo != mo && !branches[bo].merges.contains(&m) {
                    branches[bo].merges.push(m);
                }
            }
        }
        for id in 0..branches.len() {
            if let Some(p) = branches[id].parent {
                branches[p].children.push(id);
            }
        }
        let head_branch = head_commit.map(|h| owner[h]);

        // ---- hidden branches ----
        if opts.short_branch_max > 0 {
            for b in branches.iter_mut() {
                let short = b.commits.len() <= opts.short_branch_max
                    && b.fork_commit.is_some()
                    && !b.merges.is_empty()
                    && b.children.is_empty()
                    && !b.current
                    && !b.default
                    && head_branch != Some(b.id);
                if short {
                    b.hidden = true;
                    b.folded = true;
                }
            }
        }
        if opts.hide_deleted {
            // Kept: one that other branches began on (they would lose their parent), the one
            // HEAD is on (detached HEAD) and one that carries a tag that is shown.
            for b in branches.iter_mut() {
                let marked = b.commits.iter().any(|&c| {
                    commits[c].refs.iter().any(|r| match r {
                        RefLabel::Head => true,
                        RefLabel::Tag(_) => opts.tags,
                        _ => false,
                    })
                });
                if b.name.is_none() && b.children.is_empty() && !marked {
                    b.hidden = true;
                }
            }
        }
        let needle = opts.ref_filter.trim().to_lowercase();
        if !needle.is_empty() {
            let mut keep: HashSet<usize> = HashSet::new();
            for b in &branches {
                let hit = b
                    .name
                    .as_deref()
                    .is_some_and(|nm| nm.to_lowercase().contains(&needle));
                if !hit {
                    continue;
                }
                keep.insert(b.id);
                let mut p = b.parent;
                while let Some(pid) = p {
                    if !keep.insert(pid) {
                        break;
                    }
                    p = branches[pid].parent;
                }
                keep.extend(b.children.iter().copied());
                keep.extend(b.merges.iter().map(|&m| owner[m]));
            }
            for b in &mut branches {
                if !keep.contains(&b.id) {
                    b.hidden = true;
                }
            }
        }
        let visible: Vec<bool> = (0..n).map(|c| !branches[owner[c]].hidden).collect();

        // ---- which commits become nodes ----
        let mut child_count = vec![0usize; n];
        for c in 0..n {
            if visible[c] {
                for &p in &parents[c] {
                    if visible[p] {
                        child_count[p] += 1;
                    }
                }
            }
        }
        // Refs shown on each commit.
        let mut shown: Vec<Vec<GraphRef>> = vec![Vec::new(); n];
        for (i, c) in commits.iter().enumerate() {
            if !visible[i] {
                continue;
            }
            let mut prev_head = false;
            let mut any_branch = false;
            for r in &c.refs {
                let g = match r {
                    RefLabel::Head => {
                        prev_head = true;
                        continue;
                    }
                    RefLabel::LocalBranch(nm) => Some(GraphRef {
                        name: nm.clone(),
                        kind: GraphRefKind::Local,
                        current: prev_head,
                        branch: by_key.get(nm).copied(),
                    }),
                    RefLabel::RemoteBranch(nm) if opts.remotes => {
                        remote_branch_key(nm).map(|key| GraphRef {
                            name: nm.clone(),
                            kind: GraphRefKind::Remote,
                            current: false,
                            branch: by_key.get(key).copied(),
                        })
                    }
                    RefLabel::Tag(nm) if opts.tags => Some(GraphRef {
                        name: nm.clone(),
                        kind: GraphRefKind::Tag,
                        current: false,
                        branch: None,
                    }),
                    _ => None,
                };
                prev_head = false;
                if let Some(g) = g {
                    any_branch |= g.kind != GraphRefKind::Tag;
                    shown[i].push(g);
                }
            }
            if head_commit == Some(i) && !shown[i].iter().any(|g| g.current) && !any_branch {
                shown[i].insert(
                    0,
                    GraphRef {
                        name: "HEAD".into(),
                        kind: GraphRefKind::Head,
                        current: true,
                        branch: None,
                    },
                );
            }
        }
        let is_node = |c: usize| -> bool {
            if !visible[c] {
                return false;
            }
            if !opts.collapse_linear {
                return true;
            }
            let root = parents[c].is_empty();
            // a merge whose other parents were folded away is a plain commit again
            let merge =
                !opts.collapse_merges && parents[c].iter().filter(|&&p| visible[p]).count() > 1;
            let fork = child_count[c] > 1;
            if opts.points_only {
                let local_tip = shown[c]
                    .iter()
                    .any(|g| matches!(g.kind, GraphRefKind::Local | GraphRefKind::Head));
                return root || merge || fork || local_tip;
            }
            let has_ref = !shown[c].is_empty();
            let tip = owner_tip(&branches, owner[c], c);
            root || merge || fork || has_ref || tip
        };
        let node_of: Vec<Option<usize>> = {
            let mut next = 0;
            (0..n)
                .map(|c| {
                    if is_node(c) {
                        next += 1;
                        Some(next - 1)
                    } else {
                        None
                    }
                })
                .collect()
        };
        let node_commits: Vec<usize> = (0..n).filter(|&c| node_of[c].is_some()).collect();

        // ---- edges: follow each parent link down to the next node ----
        // Walks first parents from `start` to the next node; a collapsed merge on the way hands
        // its other (visible) parents to `extra`, so the branch it brought in stays connected.
        let walk = |start: usize, extra: &mut Vec<usize>| -> Option<(usize, usize)> {
            let mut cur = start;
            let mut skipped = 0;
            loop {
                if !visible[cur] {
                    return None;
                }
                if let Some(t) = node_of[cur] {
                    return Some((t, skipped));
                }
                extra.extend(parents[cur].iter().skip(1).copied().filter(|&p| visible[p]));
                let next = *parents[cur].first()?;
                skipped += 1;
                cur = next;
            }
        };
        let mut edges: Vec<Edge> = Vec::new();
        let mut node_truncated = vec![false; node_commits.len()];
        for (ni, &c) in node_commits.iter().enumerate() {
            node_truncated[ni] = truncated[c];
            let first_edge = edges.len();
            let mut work: Vec<(usize, bool)> = parents[c]
                .iter()
                .enumerate()
                .map(|(k, &p)| (p, k > 0))
                .collect();
            work.reverse();
            while let Some((p, merge)) = work.pop() {
                let mut extra = Vec::new();
                if let Some((t, skipped)) = walk(p, &mut extra) {
                    if t != ni && !edges[first_edge..].iter().any(|e| e.to == t) {
                        edges.push(Edge {
                            from: ni,
                            to: t,
                            merge,
                            skipped,
                        });
                    }
                }
                work.extend(extra.into_iter().rev().map(|p| (p, true)));
            }
        }

        // ---- rows: depth below the newest tips; tips sink next to the branch they grew from ----
        let nn = node_commits.len();
        let mut rows = vec![0usize; nn];
        let mut indeg = vec![0usize; nn];
        let mut out: Vec<Vec<usize>> = vec![Vec::new(); nn];
        for e in &edges {
            indeg[e.to] += 1;
            out[e.from].push(e.to);
        }
        let mut queue: Vec<usize> = (0..nn).filter(|&i| indeg[i] == 0).collect();
        let mut qi = 0;
        let tips: Vec<usize> = queue.clone();
        while qi < queue.len() {
            let u = queue[qi];
            qi += 1;
            for &v in &out[u] {
                rows[v] = rows[v].max(rows[u] + 1);
                indeg[v] -= 1;
                if indeg[v] == 0 {
                    queue.push(v);
                }
            }
        }
        for &t in &tips {
            if let Some(low) = out[t].iter().map(|&p| rows[p]).min() {
                rows[t] = low.saturating_sub(1);
            }
        }
        let row_count = rows.iter().max().map_or(0, |m| m + 1);

        // ---- lanes: one per branch, reused once a branch's rows are over ----
        let mut span: HashMap<usize, (usize, usize)> = HashMap::new();
        for (ni, &c) in node_commits.iter().enumerate() {
            let e = span.entry(owner[c]).or_insert((rows[ni], rows[ni]));
            e.0 = e.0.min(rows[ni]);
            e.1 = e.1.max(rows[ni]);
        }
        let mut node_rows_of: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut node_of_commit: HashMap<usize, usize> = HashMap::new();
        for (ni, &c) in node_commits.iter().enumerate() {
            node_rows_of.entry(owner[c]).or_default().push(rows[ni]);
            node_of_commit.insert(c, ni);
        }
        let mut lanes: Vec<Vec<(usize, usize)>> = Vec::new();
        // (lane, row) cells taken by the boxes of the branches placed so far
        let mut taken: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();
        let mut next_color = 0;
        for &id in &order {
            let Some(&(lo, hi)) = span.get(&id) else {
                continue;
            };
            let pref = branches[id]
                .parent
                .and_then(|p| branches[p].lane)
                .unwrap_or(0);
            // Connectors of this branch, as (lane of the other end, row of the other end, row of
            // this end): where it began (below its oldest box) and where it was merged (above
            // its newest box). Their cost is the number of taken cells they would cross.
            let mut links: Vec<(usize, usize, usize)> = Vec::new();
            if let (Some(pl), Some(fc)) = (
                branches[id].parent.and_then(|p| branches[p].lane),
                branches[id].fork_commit,
            ) {
                if let Some(&f) = node_of_commit.get(&fc) {
                    links.push((pl, rows[f], hi));
                }
            }
            for &m in &branches[id].merges {
                if let Some(&mn) = node_of_commit.get(&m) {
                    if let Some(ml) = branches[owner[m]].lane {
                        links.push((ml, rows[mn], lo));
                    }
                }
            }
            // The connectors run down this branch's own lane (see `revgraph_view`), so the lane is
            // reserved from the merge above to the fork point below, not only for its boxes.
            let (mut rlo, mut rhi) = (lo, hi);
            for &(_, orow, mine) in &links {
                if orow < mine {
                    rlo = rlo.min(orow);
                } else {
                    rhi = rhi.max(orow);
                }
            }
            let free = |lane: &Vec<(usize, usize)>| lane.iter().all(|&(a, b)| lo > b || hi < a);
            let cost = |lane: usize| -> usize {
                // the reserved corridor of this branch against boxes and corridors already there
                let mut c = (rlo..=rhi)
                    .filter(|r| !(lo..=hi).contains(r) && taken.contains(&(lane, *r)))
                    .count();
                for &(ol, orow, mine) in &links {
                    let (r1, r2) = (mine.min(orow), mine.max(orow));
                    let mid = (r1 + r2) / 2;
                    // down the own lane to the middle row, across, down the other lane
                    c += (r1 + 1..=mid)
                        .filter(|r| *r != mine && taken.contains(&(lane, *r)))
                        .count();
                    let (l1, l2) = (lane.min(ol), lane.max(ol));
                    c += (l1..=l2)
                        .filter(|&l| l != lane && l != ol && taken.contains(&(l, mid)))
                        .count();
                }
                c
            };
            let mut chosen: Option<(usize, usize)> = None; // (score, lane)
            for cand in 0..=lanes.len() {
                if cand < lanes.len() && !free(&lanes[cand]) {
                    continue;
                }
                let dist = cand.abs_diff(pref);
                let score = cost(cand) * LANE_CROSS_COST
                    + dist * LANE_DIST_COST
                    + if cand >= lanes.len() {
                        LANE_NEW_COST
                    } else {
                        0
                    };
                if chosen.is_none_or(|(s, _)| score < s) {
                    chosen = Some((score, cand));
                }
            }
            let lane = chosen.map_or(lanes.len(), |(_, l)| l);
            while lanes.len() <= lane {
                lanes.push(Vec::new());
            }
            lanes[lane].push((lo, hi));
            if let Some(rs) = node_rows_of.get(&id) {
                taken.extend(rs.iter().map(|&r| (lane, r)));
            }
            taken.extend((rlo..=rhi).map(|r| (lane, r)));
            branches[id].lane = Some(lane);
            branches[id].color = next_color % PALETTE;
            next_color += 1;
        }

        // ---- assemble nodes ----
        let mut nodes: Vec<Node> = Vec::with_capacity(nn);
        for (ni, &c) in node_commits.iter().enumerate() {
            let b = owner[c];
            let mut forks: Vec<usize> = branches
                .iter()
                .filter(|x| !x.hidden && x.fork_commit == Some(c))
                .map(|x| x.id)
                .collect();
            forks.sort_unstable();
            let mut absorbed = Vec::new();
            for x in branches
                .iter()
                .filter(|x| x.folded && x.merges.contains(&c))
            {
                absorbed.push(Absorbed {
                    name: x.name.clone(),
                    commits: x.commits.len(),
                });
            }
            nodes.push(Node {
                commit: c,
                hash: commits[c].hash.clone(),
                subject: commits[c].subject.clone(),
                author: commits[c].author.clone(),
                time: commits[c].time,
                refs: std::mem::take(&mut shown[c]),
                branch: b,
                row: rows[ni],
                lane: branches[b].lane.unwrap_or(0),
                is_merge: parents[c].len() > 1,
                forks,
                absorbed,
                truncated: node_truncated[ni],
            });
        }
        let hidden_commits = (0..n).filter(|&c| !visible[c]).count();
        RevGraph {
            nodes,
            edges,
            branches,
            rows: row_count,
            lanes: lanes.len(),
            total_commits: n,
            hidden_commits,
        }
    }

    /// Index of the first node that belongs to `branch` (the newest one).
    pub fn branch_tip_node(&self, branch: usize) -> Option<usize> {
        self.nodes.iter().position(|n| n.branch == branch)
    }

    /// Highlight the path of `branch`: its nodes, the commit it began at, the merges that took it
    /// in, and (as related) the branches that began on it.
    pub fn follow(&self, branch: usize) -> Follow {
        let mut f = Follow {
            branch,
            primary: vec![false; self.nodes.len()],
            related: vec![false; self.nodes.len()],
        };
        let Some(b) = self.branches.get(branch) else {
            return f;
        };
        for (i, n) in self.nodes.iter().enumerate() {
            if n.branch == branch {
                f.primary[i] = true;
            } else if self.branches[n.branch].parent == Some(branch) {
                f.related[i] = true;
            } else if let Some(fc) = b.fork_commit {
                if n.commit == fc {
                    f.primary[i] = true;
                }
            }
            if b.merges.contains(&n.commit) {
                f.primary[i] = true;
            }
        }
        f
    }

    /// Branches whose newest node is visible, for a picker.
    pub fn named_branches(&self) -> Vec<&Branch> {
        self.branches
            .iter()
            .filter(|b| b.name.is_some() && b.lane.is_some())
            .collect()
    }
}

fn owner_tip(branches: &[Branch], owner: usize, c: usize) -> bool {
    // The newest commit a branch owns (its owned list is sorted newest first by index).
    branches[owner].commits.first() == Some(&c)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `c("id", "parent parent", "refs")`; refs use the `%D --decorate=full` spelling.
    fn c(id: &str, parents: &str, refs: &str, time: i64) -> RawCommit {
        RawCommit {
            hash: id.into(),
            parents: parents.split_whitespace().map(str::to_string).collect(),
            time,
            refs: parse_decorations(refs),
            author: "a".into(),
            subject: format!("commit {id}"),
        }
    }

    fn compact_off() -> GraphOptions {
        GraphOptions::preset(Preset::Full)
    }

    /// main: a1 - a2 - a3 - m(merge a3,f2);  feature forks at a1: f1 - f2
    fn merged_feature() -> Vec<RawCommit> {
        vec![
            c("m", "a3 f2", "HEAD -> refs/heads/main", 60),
            c("f2", "f1", "refs/heads/feature", 50),
            c("a3", "a2", "", 40),
            c("f1", "a1", "", 30),
            c("a2", "a1", "", 20),
            c("a1", "", "", 10),
        ]
    }

    #[test]
    fn ownership_and_fork_point() {
        let g = RevGraph::build(&merged_feature(), &compact_off());
        let feat = g
            .branches
            .iter()
            .find(|b| b.name.as_deref() == Some("feature"))
            .unwrap();
        let main = g
            .branches
            .iter()
            .find(|b| b.name.as_deref() == Some("main"))
            .unwrap();
        assert!(main.default && main.current);
        assert_eq!(feat.commits.len(), 2);
        assert_eq!(feat.parent, Some(main.id));
        // fork commit is a1 (index 5)
        assert_eq!(feat.fork_commit, Some(5));
        assert_eq!(feat.merges, vec![0]);
        assert_eq!(main.children, vec![feat.id]);
    }

    #[test]
    fn linear_runs_collapse_into_counted_edges() {
        let g = RevGraph::build(&merged_feature(), &compact_off());
        // nodes: m, f2 (tip), a1 (fork + root); a3/a2/f1 are plain
        let hashes: Vec<&str> = g.nodes.iter().map(|n| n.hash.as_str()).collect();
        assert_eq!(hashes, vec!["m", "f2", "a1"]);
        let e = |from: &str, to: &str| {
            g.edges
                .iter()
                .find(|e| g.nodes[e.from].hash == from && g.nodes[e.to].hash == to)
        };
        assert_eq!(e("m", "a1").unwrap().skipped, 2); // a3, a2
        assert!(!e("m", "a1").unwrap().merge);
        assert!(e("m", "f2").unwrap().merge);
        assert_eq!(e("f2", "a1").unwrap().skipped, 1); // f1
    }

    #[test]
    fn without_collapse_every_commit_is_a_node() {
        let mut o = compact_off();
        o.collapse_linear = false;
        let g = RevGraph::build(&merged_feature(), &o);
        assert_eq!(g.nodes.len(), 6);
        assert!(g.edges.iter().all(|e| e.skipped == 0));
    }

    #[test]
    fn side_branch_gets_its_own_lane_next_to_its_parent() {
        let g = RevGraph::build(&merged_feature(), &compact_off());
        let lane = |h: &str| g.nodes.iter().find(|n| n.hash == h).unwrap().lane;
        assert_eq!(lane("m"), 0);
        assert_eq!(lane("a1"), 0);
        assert_eq!(lane("f2"), 1);
        assert_eq!(g.lanes, 2);
    }

    #[test]
    fn short_merged_branch_is_folded_into_the_merge() {
        let o = GraphOptions::preset(Preset::Compact);
        let g = RevGraph::build(&merged_feature(), &o);
        let feat = g
            .branches
            .iter()
            .find(|b| b.name.as_deref() == Some("feature"))
            .unwrap();
        assert!(feat.hidden);
        let hashes: Vec<&str> = g.nodes.iter().map(|n| n.hash.as_str()).collect();
        // the fork point is no longer a fork; only the root remains below the merge
        assert_eq!(hashes, vec!["m", "a1"]);
        assert_eq!(
            g.nodes[0].absorbed,
            vec![Absorbed {
                name: Some("feature".into()),
                commits: 2
            }]
        );
        assert_eq!(g.edges.len(), 1);
        assert_eq!(g.hidden_commits, 2);
        assert_eq!(g.lanes, 1);
    }

    #[test]
    fn long_branch_is_not_folded() {
        let mut o = GraphOptions::preset(Preset::Compact);
        o.short_branch_max = 1;
        let g = RevGraph::build(&merged_feature(), &o);
        assert!(
            !g.branches
                .iter()
                .find(|b| b.name.as_deref() == Some("feature"))
                .unwrap()
                .hidden
        );
    }

    #[test]
    fn unmerged_short_branch_stays_visible() {
        let cs = vec![
            c("a2", "a1", "HEAD -> refs/heads/main", 20),
            c("f1", "a1", "refs/heads/wip", 15),
            c("a1", "", "", 10),
        ];
        let g = RevGraph::build(&cs, &GraphOptions::preset(Preset::Compact));
        assert!(g.nodes.iter().any(|n| n.hash == "f1"));
    }

    #[test]
    fn deleted_branch_merged_in_becomes_an_anonymous_branch() {
        let cs = vec![
            c("m", "a2 x1", "HEAD -> refs/heads/main", 40),
            c("x1", "a1", "", 30),
            c("a2", "a1", "", 20),
            c("a1", "", "", 10),
        ];
        let mut keep = compact_off();
        keep.hide_deleted = false;
        let g = RevGraph::build(&cs, &keep);
        let anon = g.branches.iter().find(|b| b.name.is_none()).unwrap();
        assert_eq!(anon.commits, vec![1]);
        assert_eq!(anon.fork_commit, Some(3));
        assert_eq!(anon.merges, vec![0]);
        // its tip is a node even without a ref
        assert!(g.nodes.iter().any(|n| n.hash == "x1"));
        let mut fold = GraphOptions::preset(Preset::Compact);
        fold.hide_deleted = false;
        let folded = RevGraph::build(&cs, &fold);
        assert_eq!(
            folded
                .nodes
                .iter()
                .map(|n| n.hash.as_str())
                .collect::<Vec<_>>(),
            vec!["m", "a1"]
        );
        assert_eq!(folded.nodes[0].absorbed[0].name, None);

        // hidden by default: no box, no note
        let hidden = RevGraph::build(&cs, &compact_off());
        assert!(hidden
            .nodes
            .iter()
            .all(|n| n.hash != "x1" && n.absorbed.is_empty()));
        assert!(
            hidden
                .branches
                .iter()
                .find(|b| b.name.is_none())
                .unwrap()
                .hidden
        );
    }

    #[test]
    fn remote_branch_shares_the_branch_of_its_local_name() {
        let cs = vec![
            c(
                "a2",
                "a1",
                "refs/remotes/origin/main, refs/remotes/origin/HEAD",
                20,
            ),
            c("a1", "", "HEAD -> refs/heads/main", 10),
        ];
        let g = RevGraph::build(&cs, &compact_off());
        assert_eq!(g.branches.len(), 1);
        assert!(g.branches[0].has_local && g.branches[0].has_remote);
        assert_eq!(g.nodes[0].refs.len(), 1); // origin/HEAD is not shown
        assert_eq!(g.nodes[0].refs[0].kind, GraphRefKind::Remote);
        let mut o = compact_off();
        o.remotes = false;
        let g2 = RevGraph::build(&cs, &o);
        assert!(g2
            .nodes
            .iter()
            .all(|n| n.refs.iter().all(|r| r.kind != GraphRefKind::Remote)));
    }

    #[test]
    fn tags_can_be_hidden() {
        let cs = vec![
            c("a2", "a1", "HEAD -> refs/heads/main", 20),
            c("a1", "", "tag: refs/tags/v1", 10),
        ];
        let with = RevGraph::build(&cs, &compact_off());
        assert!(with
            .nodes
            .iter()
            .any(|n| n.refs.iter().any(|r| r.kind == GraphRefKind::Tag)));
        let mut o = compact_off();
        o.tags = false;
        let without = RevGraph::build(&cs, &o);
        assert!(without
            .nodes
            .iter()
            .all(|n| n.refs.is_empty() || n.refs.iter().all(|r| r.kind != GraphRefKind::Tag)));
    }

    #[test]
    fn detached_head_gets_a_head_label() {
        let cs = vec![
            c("a2", "a1", "HEAD", 20),
            c("a1", "", "refs/heads/main", 10),
        ];
        let g = RevGraph::build(&cs, &compact_off());
        assert_eq!(g.nodes[0].refs[0].kind, GraphRefKind::Head);
    }

    #[test]
    fn follow_marks_branch_fork_and_merge_and_children() {
        // main: a1 a2 m(a2,f2) ; feature: f1 f2 from a1 ; sub forks from f1
        let cs = vec![
            c("m", "a2 f2", "HEAD -> refs/heads/main", 70),
            c("s1", "f1", "refs/heads/sub", 65),
            c("f2", "f1", "refs/heads/feature", 60),
            c("f1", "a1", "", 40),
            c("a2", "a1", "", 30),
            c("a1", "", "", 10),
        ];
        let g = RevGraph::build(&cs, &compact_off());
        let feature = g
            .branches
            .iter()
            .find(|b| b.name.as_deref() == Some("feature"))
            .unwrap()
            .id;
        let sub = g
            .branches
            .iter()
            .find(|b| b.name.as_deref() == Some("sub"))
            .unwrap();
        assert_eq!(sub.parent, Some(feature));
        let f = g.follow(feature);
        let pos = |h: &str| g.nodes.iter().position(|n| n.hash == h).unwrap();
        assert!(f.primary[pos("f2")]);
        assert!(f.primary[pos("f1")]); // fork point of sub is owned by feature, a node
        assert!(f.primary[pos("a1")]); // where feature began
        assert!(f.primary[pos("m")]); // where it merged
        assert!(f.related[pos("s1")]); // sub began on it
        assert!(g.nodes.iter().all(|n| n.hash != "a2")); // plain commit, collapsed
    }

    #[test]
    fn ref_filter_keeps_matching_branches_with_their_surroundings() {
        let cs = vec![
            c("m", "a2 f2", "HEAD -> refs/heads/main", 70),
            c("o1", "a1", "refs/heads/other", 65),
            c("f2", "f1", "refs/heads/feature/x", 60),
            c("f1", "a1", "", 40),
            c("a2", "a1", "", 30),
            c("a1", "", "", 10),
        ];
        let mut o = compact_off();
        o.ref_filter = "FEATURE".into();
        let g = RevGraph::build(&cs, &o);
        assert!(g.nodes.iter().any(|n| n.hash == "f2"));
        assert!(g.nodes.iter().any(|n| n.hash == "m")); // parent and merge target
        assert!(g.nodes.iter().all(|n| n.hash != "o1"));
    }

    #[test]
    fn truncated_history_is_flagged_not_fatal() {
        let cs = vec![c("a2", "gone", "HEAD -> refs/heads/main", 20)];
        let g = RevGraph::build(&cs, &compact_off());
        assert_eq!(g.nodes.len(), 1);
        assert!(g.nodes[0].truncated);
    }

    #[test]
    fn branch_points_preset_drops_tag_only_commits() {
        let cs = vec![
            c("a3", "a2", "HEAD -> refs/heads/main", 30),
            c("a2", "a1", "tag: refs/tags/v1", 20),
            c("a1", "", "", 10),
        ];
        let g = RevGraph::build(&cs, &GraphOptions::preset(Preset::BranchPoints));
        let hashes: Vec<&str> = g.nodes.iter().map(|n| n.hash.as_str()).collect();
        assert_eq!(hashes, vec!["a3", "a1"]);
    }

    #[test]
    fn lanes_are_reused_when_branches_do_not_overlap() {
        // two sequential feature branches off main, both merged, long enough not to fold
        let cs = vec![
            c("m2", "m1 g2", "HEAD -> refs/heads/main", 100),
            c("g2", "g1", "refs/heads/g", 95),
            c("g1", "m1x", "", 90),
            c("m1", "m0 f2", "", 80),
            c("f2", "f1", "refs/heads/f", 70),
            c("f1", "m0", "", 60),
            c("m1x", "m0", "", 55),
            c("m0", "", "", 10),
        ];
        let mut o = compact_off();
        o.collapse_linear = true;
        let g = RevGraph::build(&cs, &o);
        assert!(g.lanes <= 3, "lanes: {}", g.lanes);
    }

    #[test]
    fn parser_reads_records() {
        let mut raw = Vec::new();
        raw.push(0x1e);
        raw.extend_from_slice(
            b"h1\x00p1 p2\x00123\x00HEAD -> refs/heads/main, tag: refs/tags/v1\x00Ann\x00Subject here\n",
        );
        raw.push(0x1e);
        raw.extend_from_slice(b"p1\x00\x00100\x00\x00Bob\x00Root");
        let v = parse_graph_log(&raw);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].parents, vec!["p1", "p2"]);
        assert_eq!(v[0].time, 123);
        assert_eq!(v[0].subject, "Subject here");
        assert_eq!(v[0].refs.len(), 3);
        assert!(v[1].parents.is_empty());
    }

    #[test]
    fn no_panic_on_empty_history() {
        let g = RevGraph::build(&[], &compact_off());
        assert!(g.nodes.is_empty() && g.rows == 0 && g.lanes == 0);
    }

    #[test]
    fn real_repository_end_to_end() {
        use crate::git::testutil::TestRepo;
        use crate::git::GitService;
        let r = TestRepo::new();
        r.write("a.txt", "1");
        r.commit_all("one");
        r.git(&["checkout", "-q", "-b", "feature"]);
        for i in 0..4 {
            r.write("f.txt", &format!("{i}"));
            r.commit_all(&format!("feature {i}"));
        }
        r.git(&["checkout", "-q", "main"]);
        r.write("b.txt", "2");
        r.commit_all("two");
        r.git(&["merge", "-q", "--no-ff", "-m", "merge feature", "feature"]);
        r.git(&["tag", "v1"]);
        let out = GitService::new()
            .run_checked(&graph_command(r.path(), 100), None)
            .unwrap();
        let commits = parse_graph_log(&out.stdout);
        assert_eq!(commits.len(), 7);
        let g = RevGraph::build(&commits, &GraphOptions::preset(Preset::Full));
        let feat = g
            .branches
            .iter()
            .find(|b| b.name.as_deref() == Some("feature"))
            .unwrap();
        assert_eq!(feat.commits.len(), 4);
        assert_eq!(feat.merges.len(), 1);
        assert!(g.nodes[0]
            .refs
            .iter()
            .any(|x| x.current && x.name == "main"));
        assert!(g.nodes[0].refs.iter().any(|x| x.kind == GraphRefKind::Tag));
        // main tip (merge), feature tip, fork point = root commit
        assert_eq!(g.nodes.len(), 3);
        assert_eq!(g.lanes, 2);
    }

    #[test]
    fn twenty_thousand_commits_build_quickly() {
        // 200 branches forking off a long main line, each merged back after a few commits
        let mut cs: Vec<RawCommit> = Vec::new();
        let mut main_tip = "m0".to_string();
        let mut t = 1_000_000i64;
        let mut all: Vec<RawCommit> = vec![c("m0", "", "", 1)];
        for b in 0..200 {
            let fork = main_tip.clone();
            let mut prev = fork.clone();
            for k in 0..50 {
                let id = format!("b{b}_{k}");
                t += 1;
                all.push(c(&id, &prev, "", t));
                prev = id;
            }
            t += 1;
            let m = format!("m{}", b + 1);
            all.push(c(&m, &format!("{main_tip} {prev}"), "", t));
            main_tip = m;
            let _ = fork;
        }
        // newest first, as git prints it
        all.reverse();
        if let Some(first) = all.first_mut() {
            first.refs = parse_decorations("HEAD -> refs/heads/main");
        }
        cs.extend(all);
        assert!(cs.len() > 10_000);
        let started = std::time::Instant::now();
        for p in [Preset::Full, Preset::Compact, Preset::BranchPoints] {
            let g = RevGraph::build(&cs, &GraphOptions::preset(p));
            assert!(!g.nodes.is_empty());
        }
        let mut every = GraphOptions::preset(Preset::Full);
        every.collapse_linear = false;
        every.hide_deleted = false;
        let g = RevGraph::build(&cs, &every);
        assert_eq!(g.nodes.len(), cs.len());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn merge_of_a_folded_branch_collapses_into_the_edge() {
        // main: a1 - a2 - m1(merge x) - m2(HEAD); x1 forks at a1 and is folded (1 commit)
        let cs = vec![
            c("m2", "m1", "HEAD -> refs/heads/main", 50),
            c("m1", "a2 x1", "", 40),
            c("x1", "a1", "", 30),
            c("a2", "a1", "", 20),
            c("a1", "", "", 10),
        ];
        let g = RevGraph::build(&cs, &GraphOptions::preset(Preset::Compact));
        let hashes: Vec<&str> = g.nodes.iter().map(|n| n.hash.as_str()).collect();
        assert_eq!(hashes, vec!["m2", "a1"]);
        assert_eq!(g.edges[0].skipped, 2); // m1, a2
                                           // unfolded, the merge stays a box
        let mut keep = GraphOptions::preset(Preset::Full);
        keep.hide_deleted = false;
        let full = RevGraph::build(&cs, &keep);
        assert!(full.nodes.iter().any(|n| n.hash == "m1"));
    }

    #[test]
    fn collapsed_merge_keeps_its_branch_connected_to_the_box_above() {
        // main: a1 a2 m1(merge a2,f2) m2(HEAD); feature has a ref and three commits (never folded)
        let cs = vec![
            c("m2", "m1", "HEAD -> refs/heads/main", 90),
            c("m1", "a2 f3", "", 80),
            c("f3", "f2", "refs/heads/feature", 70),
            c("f2", "f1", "", 60),
            c("f1", "a1", "", 50),
            c("a2", "a1", "", 40),
            c("a1", "", "", 10),
        ];
        let mut o = GraphOptions::preset(Preset::Compact);
        o.short_branch_max = 0;
        let g = RevGraph::build(&cs, &o);
        let hashes: Vec<&str> = g.nodes.iter().map(|n| n.hash.as_str()).collect();
        assert_eq!(hashes, vec!["m2", "f3", "a1"]); // m1 is gone
        let e = |from: &str, to: &str| {
            g.edges
                .iter()
                .find(|e| g.nodes[e.from].hash == from && g.nodes[e.to].hash == to)
        };
        assert!(e("m2", "f3").unwrap().merge);
        assert_eq!(e("m2", "a1").unwrap().skipped, 2);
        // switched off: the merge is a box again
        o.collapse_merges = false;
        let g2 = RevGraph::build(&cs, &o);
        assert!(g2.nodes.iter().any(|n| n.hash == "m1" && n.is_merge));
        // a merge that carries a ref is never collapsed
        let mut tagged = cs.clone();
        tagged[1].refs = parse_decorations("tag: refs/tags/v2");
        o.collapse_merges = true;
        o.tags = true;
        let g3 = RevGraph::build(&tagged, &o);
        assert!(g3.nodes.iter().any(|n| n.hash == "m1"));
    }

    #[test]
    fn detached_head_history_is_not_hidden_as_deleted() {
        let cs = vec![c("a2", "a1", "HEAD", 20), c("a1", "", "", 10)];
        let g = RevGraph::build(&cs, &GraphOptions::preset(Preset::Compact));
        assert!(!g.nodes.is_empty());
    }

    #[test]
    fn tagged_deleted_branch_stays_when_tags_are_shown() {
        let cs = vec![
            c("m", "a2 x1", "HEAD -> refs/heads/main", 40),
            c("x1", "a1", "tag: refs/tags/rc1", 30),
            c("a2", "a1", "", 20),
            c("a1", "", "", 10),
        ];
        let mut o = GraphOptions::preset(Preset::Full);
        o.short_branch_max = 0;
        let g = RevGraph::build(&cs, &o);
        assert!(g.nodes.iter().any(|n| n.hash == "x1"));
        o.tags = false;
        let g2 = RevGraph::build(&cs, &o);
        assert!(g2.nodes.iter().all(|n| n.hash != "x1"));
    }
}
