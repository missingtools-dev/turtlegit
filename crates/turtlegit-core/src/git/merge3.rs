//! Pure line-based 3-way merge engine (step 3.1), the algorithmic core of the
//! 3-way merge editor. No I/O, no git process (the tests compare against
//! `git merge-file`, though).
//!
//! # Model
//! [`merge3`] takes `base`, `ours`, `theirs` text and returns a [`Merge3Result`]:
//! an ordered list of [`Hunk`]s that, concatenated, cover the whole merged file:
//!
//! * [`Hunk::Unchanged`]: no side touched these lines,
//! * [`Hunk::ChangedOurs`] / [`Hunk::ChangedTheirs`]: only one side changed them
//!   (auto-resolved to that side),
//! * [`Hunk::ChangedBoth`]: both sides made the *same* change (auto-resolved),
//! * [`Hunk::Conflict`]: overlapping, different changes. Needs a [`Resolution`].
//!
//! Conflicts are numbered in file order (`0..conflict_count()`); resolutions are
//! passed to [`render`] / [`render_with_markers`] as a slice indexed by that
//! ordinal.
//!
//! # Lines
//! Text is split with `split_inclusive('\n')`: **every line keeps its own
//! terminator** (`\n`, `\r\n` or none for an unterminated last line), so rendering
//! unchanged / chosen content is byte-exact. Equality of lines (for diffing and for
//! "same change on both sides") is decided on a *key*: the raw line for
//! [`Whitespace::Exact`], which is what git does (so `a` and `a\n` differ, as do
//! `a\r\n` and `a\n`); the [`Whitespace`] modes normalise the key.
//! Text that is not UTF-8 must be handled by the caller (binary files are not
//! merged line-wise).
//!
//! # Algorithm (and why it agrees with git)
//! Two line diffs `base -> ours` and `base -> theirs` are computed with Myers
//! (the `similar` crate, already used by [`crate::textdiff`]; this module needs
//! raw ranges over *keys*, not display rows, so it calls `similar` directly instead
//! of going through `TextDiff::ops`). The two change lists are then walked
//! exactly like git's `xdl_do_merge` (`xdiff/xmerge.c`):
//!
//! * a change of one side that does not touch (end `<` start) any change of the
//!   other side is taken as is;
//! * changes that overlap *or touch* (including two insertions at the same
//!   position) are grouped into one region, transitively; if both sides produce
//!   identical text for the region it is [`Hunk::ChangedBoth`], otherwise a
//!   [`Hunk::Conflict`] carrying base/ours/theirs lines of the whole region
//!   (git's "eager" level, which is what `git merge-file --diff3` uses).
//!
//! Optional [`Merge3Options::refine`] additionally trims lines common to ours and
//! theirs off the start and end of a conflict (like git's "zealous" level) and
//! reports them as [`Hunk::ChangedBoth`] pieces; those pieces carry an empty `base`
//! and the remaining conflict keeps the whole region's base lines.
//!
//! # Rendering
//! [`render`] needs a resolution for every conflict. [`render_with_markers`] takes
//! `Option<Resolution>` per conflict and writes git conflict markers for the
//! unresolved ones ([`MarkerStyle`]: size, labels, diff3 base section).
//! Markers and [`Resolution::Custom`] text use the file's dominant line ending
//! ([`Merge3Result::eol`]); a piece that lacks a final terminator gets one only
//! when more output follows, so a file without final newline stays that way.

use std::borrow::Cow;
use std::ops::Range;
use std::time::{Duration, Instant};

use similar::{Algorithm, DiffTag};

/// How lines are compared when diffing and when checking "same change on both sides".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Whitespace {
    /// Byte-exact (git's default).
    #[default]
    Exact,
    /// Ignore the line terminator (`\r\n` vs `\n`, missing final newline).
    IgnoreEol,
    /// Also ignore trailing whitespace and treat runs of whitespace as one space.
    IgnoreSpaceChange,
    /// Ignore all whitespace.
    IgnoreAllSpace,
}

/// Note: with a whitespace-ignoring mode a whitespace-only edit of one side is not a
/// change at all, so it is dropped unless the other side changes the same lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Merge3Options {
    pub whitespace: Whitespace,
    /// Trim common prefix/suffix of ours and theirs off conflicts (see module docs).
    pub refine: bool,
    /// Give up on the (potentially quadratic) diff after this long and treat the file
    /// as completely changed on that side.
    pub diff_timeout: Duration,
}

impl Default for Merge3Options {
    fn default() -> Self {
        Self {
            whitespace: Whitespace::Exact,
            refine: false,
            diff_timeout: Duration::from_secs(10),
        }
    }
}

/// Overlapping, differing changes. All lines keep their terminators.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConflictHunk {
    pub base: Vec<String>,
    pub ours: Vec<String>,
    pub theirs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hunk {
    Unchanged(Vec<String>),
    ChangedOurs {
        base: Vec<String>,
        ours: Vec<String>,
    },
    ChangedTheirs {
        base: Vec<String>,
        theirs: Vec<String>,
    },
    /// Both sides made the same change (`lines` is ours' version).
    ChangedBoth {
        base: Vec<String>,
        lines: Vec<String>,
    },
    Conflict(ConflictHunk),
}

impl Hunk {
    pub fn is_conflict(&self) -> bool {
        matches!(self, Hunk::Conflict(_))
    }
}

/// How one conflict is resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Ours,
    Theirs,
    /// Ours followed by theirs.
    Both,
    /// Theirs followed by ours.
    BothReversed,
    Base,
    /// Hand-edited lines, taken verbatim (see module docs on terminators).
    Custom(Vec<String>),
}

impl Resolution {
    /// `Custom` from text, keeping the terminators.
    pub fn custom_text(text: &str) -> Self {
        Resolution::Custom(split_lines(text))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merge3Result {
    pub hunks: Vec<Hunk>,
    /// Dominant line ending of the three inputs (`"\r\n"` if CRLF lines are in the
    /// majority, else `"\n"`), used for markers and custom text.
    pub eol: &'static str,
}

/// Returned by [`render`] when conflicts lack a resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0} conflict(s) are unresolved")]
pub struct Unresolved(pub usize);

impl Merge3Result {
    pub fn conflict_count(&self) -> usize {
        self.hunks.iter().filter(|h| h.is_conflict()).count()
    }

    pub fn is_clean(&self) -> bool {
        self.conflict_count() == 0
    }

    /// Conflicts in file order with their ordinal.
    pub fn conflicts(&self) -> impl Iterator<Item = (usize, &ConflictHunk)> {
        self.hunks
            .iter()
            .filter_map(|h| match h {
                Hunk::Conflict(c) => Some(c),
                _ => None,
            })
            .enumerate()
    }

    /// Index into [`hunks`](Self::hunks) of the conflict with the given ordinal.
    pub fn hunk_index_of_conflict(&self, ordinal: usize) -> Option<usize> {
        self.hunks
            .iter()
            .enumerate()
            .filter(|(_, h)| h.is_conflict())
            .nth(ordinal)
            .map(|(i, _)| i)
    }

    /// The merged text when there is nothing to resolve.
    pub fn merged_if_clean(&self) -> Option<String> {
        self.is_clean().then(|| render_inner(self, &[], None))
    }
}

/// Number of conflicts without a resolution (`None` or beyond the slice).
pub fn unresolved_count(result: &Merge3Result, resolutions: &[Option<Resolution>]) -> usize {
    (0..result.conflict_count())
        .filter(|i| resolutions.get(*i).is_none_or(Option::is_none))
        .count()
}

/// Split into lines that keep their terminators.
pub fn split_lines(text: &str) -> Vec<String> {
    text.split_inclusive('\n').map(str::to_string).collect()
}

/// `"\r\n"` if more than half of the terminated lines end in CRLF, else `"\n"`.
pub fn dominant_eol<'a>(texts: impl IntoIterator<Item = &'a str>) -> &'static str {
    let (mut crlf, mut lf) = (0usize, 0usize);
    for t in texts {
        for l in t.split_inclusive('\n') {
            if l.ends_with("\r\n") {
                crlf += 1;
            } else if l.ends_with('\n') {
                lf += 1;
            }
        }
    }
    if crlf > lf {
        "\r\n"
    } else {
        "\n"
    }
}

fn key(line: &str, ws: Whitespace) -> Cow<'_, str> {
    match ws {
        Whitespace::Exact => Cow::Borrowed(line),
        Whitespace::IgnoreEol => Cow::Borrowed(line.trim_end_matches(['\n', '\r'])),
        Whitespace::IgnoreSpaceChange => {
            let t = line.trim_end();
            let mut out = String::with_capacity(t.len());
            let mut in_ws = false;
            for c in t.chars() {
                if c.is_whitespace() {
                    if !in_ws {
                        out.push(' ');
                    }
                    in_ws = true;
                } else {
                    out.push(c);
                    in_ws = false;
                }
            }
            Cow::Owned(out)
        }
        Whitespace::IgnoreAllSpace => {
            Cow::Owned(line.chars().filter(|c| !c.is_whitespace()).collect())
        }
    }
}

/// One side's change: base range replaced by new range.
#[derive(Debug, Clone)]
struct Chg {
    b: Range<usize>,
    n: Range<usize>,
}

fn changes(base: &[Cow<str>], side: &[Cow<str>], deadline: Instant) -> Vec<Chg> {
    let ops = similar::capture_diff_slices_deadline(Algorithm::Myers, base, side, Some(deadline));
    let mut out: Vec<Chg> = Vec::new();
    for op in ops {
        let (tag, b, n) = op.as_tag_tuple();
        if tag == DiffTag::Equal {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.b.end == b.start && last.n.end == n.start => {
                last.b.end = b.end;
                last.n.end = n.end;
            }
            _ => out.push(Chg { b, n }),
        }
    }
    out
}

fn owned(lines: &[String]) -> Vec<String> {
    lines.to_vec()
}

/// Merge `ours` and `theirs` relative to `base`. See the module docs.
pub fn merge3(base: &str, ours: &str, theirs: &str, options: &Merge3Options) -> Merge3Result {
    let bl = split_lines(base);
    let ol = split_lines(ours);
    let tl = split_lines(theirs);
    let ws = options.whitespace;
    let bk: Vec<Cow<str>> = bl.iter().map(|l| key(l, ws)).collect();
    let ok: Vec<Cow<str>> = ol.iter().map(|l| key(l, ws)).collect();
    let tk: Vec<Cow<str>> = tl.iter().map(|l| key(l, ws)).collect();
    let deadline = Instant::now() + options.diff_timeout;
    let c1 = changes(&bk, &ok, deadline);
    let c2 = changes(&bk, &tk, deadline);

    let mut hunks: Vec<Hunk> = Vec::new();
    let (mut i1, mut i2) = (0usize, 0usize);
    // Offsets: side index = base index + delta, valid outside of changes.
    let (mut d1, mut d2) = (0isize, 0isize);
    let mut pos = 0usize;

    let shift = |p: usize, d: isize| (p as isize + d) as usize;
    let delta = |c: &Chg| c.n.len() as isize - c.b.len() as isize;

    loop {
        enum Step {
            Ours,
            Theirs,
            Overlap,
        }
        let step = match (c1.get(i1), c2.get(i2)) {
            (None, None) => break,
            (Some(_), None) => Step::Ours,
            (None, Some(_)) => Step::Theirs,
            (Some(a), Some(b)) => {
                if a.b.end < b.b.start {
                    Step::Ours
                } else if b.b.end < a.b.start {
                    Step::Theirs
                } else {
                    Step::Overlap
                }
            }
        };
        let start = match step {
            Step::Ours => c1[i1].b.start,
            Step::Theirs => c2[i2].b.start,
            Step::Overlap => c1[i1].b.start.min(c2[i2].b.start),
        };
        if start > pos {
            hunks.push(Hunk::Unchanged(owned(
                &ol[shift(pos, d1)..shift(start, d1)],
            )));
        }
        match step {
            Step::Ours => {
                let c = &c1[i1];
                hunks.push(Hunk::ChangedOurs {
                    base: owned(&bl[c.b.clone()]),
                    ours: owned(&ol[c.n.clone()]),
                });
                d1 += delta(c);
                pos = c.b.end;
                i1 += 1;
            }
            Step::Theirs => {
                let c = &c2[i2];
                hunks.push(Hunk::ChangedTheirs {
                    base: owned(&bl[c.b.clone()]),
                    theirs: owned(&tl[c.n.clone()]),
                });
                d2 += delta(c);
                pos = c.b.end;
                i2 += 1;
            }
            Step::Overlap => {
                let mut end = c1[i1].b.end.max(c2[i2].b.end);
                let (s1, s2) = (i1, i2);
                i1 += 1;
                i2 += 1;
                loop {
                    let mut grew = false;
                    while let Some(c) = c1.get(i1).filter(|c| c.b.start <= end) {
                        end = end.max(c.b.end);
                        i1 += 1;
                        grew = true;
                    }
                    while let Some(c) = c2.get(i2).filter(|c| c.b.start <= end) {
                        end = end.max(c.b.end);
                        i2 += 1;
                        grew = true;
                    }
                    if !grew {
                        break;
                    }
                }
                let n1: isize = c1[s1..i1].iter().map(delta).sum();
                let n2: isize = c2[s2..i2].iter().map(delta).sum();
                let ours_r = shift(start, d1)..shift(end, d1 + n1);
                let theirs_r = shift(start, d2)..shift(end, d2 + n2);
                d1 += n1;
                d2 += n2;
                pos = end;
                let same = ok[ours_r.clone()] == tk[theirs_r.clone()];
                if same {
                    hunks.push(Hunk::ChangedBoth {
                        base: owned(&bl[start..end]),
                        lines: owned(&ol[ours_r]),
                    });
                } else {
                    push_conflict(
                        &mut hunks,
                        ConflictHunk {
                            base: owned(&bl[start..end]),
                            ours: owned(&ol[ours_r.clone()]),
                            theirs: owned(&tl[theirs_r.clone()]),
                        },
                        &ok[ours_r],
                        &tk[theirs_r],
                        options.refine,
                    );
                }
            }
        }
    }
    if pos < bl.len() {
        hunks.push(Hunk::Unchanged(owned(&ol[shift(pos, d1)..])));
    }
    Merge3Result {
        hunks,
        eol: dominant_eol([base, ours, theirs]),
    }
}

fn push_conflict(
    hunks: &mut Vec<Hunk>,
    c: ConflictHunk,
    ok: &[Cow<str>],
    tk: &[Cow<str>],
    refine: bool,
) {
    if !refine {
        hunks.push(Hunk::Conflict(c));
        return;
    }
    let max = ok.len().min(tk.len());
    let prefix = (0..max).take_while(|&i| ok[i] == tk[i]).count();
    let suffix = (0..max - prefix)
        .take_while(|&i| ok[ok.len() - 1 - i] == tk[tk.len() - 1 - i])
        .count();
    if prefix > 0 {
        hunks.push(Hunk::ChangedBoth {
            base: Vec::new(),
            lines: c.ours[..prefix].to_vec(),
        });
    }
    hunks.push(Hunk::Conflict(ConflictHunk {
        base: c.base.clone(),
        ours: c.ours[prefix..c.ours.len() - suffix].to_vec(),
        theirs: c.theirs[prefix..c.theirs.len() - suffix].to_vec(),
    }));
    if suffix > 0 {
        hunks.push(Hunk::ChangedBoth {
            base: Vec::new(),
            lines: c.ours[c.ours.len() - suffix..].to_vec(),
        });
    }
}

/// Conflict-marker layout for [`render_with_markers`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerStyle {
    /// Number of `<`, `=`, `>` characters (git's `conflict-marker-size`, 7).
    pub size: usize,
    pub ours_label: String,
    pub theirs_label: String,
    /// `Some(label)` writes a diff3 style `|||||||` base section.
    pub base_label: Option<String>,
}

impl Default for MarkerStyle {
    fn default() -> Self {
        Self {
            size: 7,
            ours_label: "ours".into(),
            theirs_label: "theirs".into(),
            base_label: None,
        }
    }
}

/// Merged text with every conflict resolved. Errors if `resolutions` does not cover
/// all conflicts.
pub fn render(result: &Merge3Result, resolutions: &[Resolution]) -> Result<String, Unresolved> {
    let n = result.conflict_count();
    if resolutions.len() < n {
        return Err(Unresolved(n - resolutions.len()));
    }
    let opt: Vec<Option<Resolution>> = resolutions.iter().cloned().map(Some).collect();
    Ok(render_inner(result, &opt, None))
}

/// Merged text; conflicts whose resolution is `None` (or missing) are written with
/// conflict markers.
pub fn render_with_markers(
    result: &Merge3Result,
    resolutions: &[Option<Resolution>],
    style: &MarkerStyle,
) -> String {
    render_inner(result, resolutions, Some(style))
}

fn ensure_eol(out: &mut String, eol: &str) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(eol);
    }
}

fn push_all(out: &mut String, lines: &[String], eol: &str) {
    for l in lines {
        ensure_eol(out, eol);
        out.push_str(l);
    }
}

fn render_inner(
    result: &Merge3Result,
    resolutions: &[Option<Resolution>],
    style: Option<&MarkerStyle>,
) -> String {
    let eol = result.eol;
    let default_style = MarkerStyle::default();
    let style = style.unwrap_or(&default_style);
    let mut out = String::new();
    let mut ordinal = 0;
    for h in &result.hunks {
        match h {
            Hunk::Unchanged(l) => push_all(&mut out, l, eol),
            Hunk::ChangedOurs { ours, .. } => push_all(&mut out, ours, eol),
            Hunk::ChangedTheirs { theirs, .. } => push_all(&mut out, theirs, eol),
            Hunk::ChangedBoth { lines, .. } => push_all(&mut out, lines, eol),
            Hunk::Conflict(c) => {
                let res = resolutions.get(ordinal).and_then(Option::as_ref);
                ordinal += 1;
                match res {
                    Some(Resolution::Ours) => push_all(&mut out, &c.ours, eol),
                    Some(Resolution::Theirs) => push_all(&mut out, &c.theirs, eol),
                    Some(Resolution::Both) => {
                        push_all(&mut out, &c.ours, eol);
                        push_all(&mut out, &c.theirs, eol);
                    }
                    Some(Resolution::BothReversed) => {
                        push_all(&mut out, &c.theirs, eol);
                        push_all(&mut out, &c.ours, eol);
                    }
                    Some(Resolution::Base) => push_all(&mut out, &c.base, eol),
                    Some(Resolution::Custom(l)) => push_all(&mut out, l, eol),
                    None => {
                        let m = |ch: char, label: &str| {
                            let mut s: String = std::iter::repeat_n(ch, style.size).collect();
                            if !label.is_empty() {
                                s.push(' ');
                                s.push_str(label);
                            }
                            s.push_str(eol);
                            s
                        };
                        ensure_eol(&mut out, eol);
                        out.push_str(&m('<', &style.ours_label));
                        push_all(&mut out, &c.ours, eol);
                        if let Some(bl) = &style.base_label {
                            ensure_eol(&mut out, eol);
                            out.push_str(&m('|', bl));
                            push_all(&mut out, &c.base, eol);
                        }
                        ensure_eol(&mut out, eol);
                        out.push_str(&m('=', ""));
                        push_all(&mut out, &c.theirs, eol);
                        ensure_eol(&mut out, eol);
                        out.push_str(&m('>', &style.theirs_label));
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::{hermetic_env, unique_dir};
    use std::process::Command;

    fn m(b: &str, o: &str, t: &str) -> Merge3Result {
        merge3(b, o, t, &Merge3Options::default())
    }

    fn lines(s: &[&str]) -> Vec<String> {
        s.iter().map(|l| format!("{l}\n")).collect()
    }

    #[test]
    fn identical_inputs_are_one_unchanged_hunk() {
        let r = m("a\nb\n", "a\nb\n", "a\nb\n");
        assert_eq!(r.hunks, vec![Hunk::Unchanged(lines(&["a", "b"]))]);
        assert!(r.is_clean());
        assert_eq!(r.merged_if_clean().unwrap(), "a\nb\n");
    }

    #[test]
    fn empty_inputs() {
        let r = m("", "", "");
        assert!(r.hunks.is_empty());
        assert_eq!(r.merged_if_clean().unwrap(), "");
        let r = m("", "x\n", "");
        assert_eq!(r.merged_if_clean().unwrap(), "x\n");
    }

    #[test]
    fn non_overlapping_changes_merge() {
        let r = m("1\n2\n3\n4\n5\n", "1\nTWO\n3\n4\n5\n", "1\n2\n3\n4\nFIVE\n");
        assert!(r.is_clean());
        assert_eq!(r.merged_if_clean().unwrap(), "1\nTWO\n3\n4\nFIVE\n");
        assert!(matches!(r.hunks[1], Hunk::ChangedOurs { .. }));
        assert!(matches!(r.hunks[3], Hunk::ChangedTheirs { .. }));
    }

    #[test]
    fn identical_changes_are_changed_both() {
        let r = m("1\n2\n3\n", "1\nX\n3\n", "1\nX\n3\n");
        assert!(r.is_clean());
        assert!(matches!(&r.hunks[1], Hunk::ChangedBoth { lines, .. } if lines == &lines_(&["X"])));
    }

    fn lines_(s: &[&str]) -> Vec<String> {
        lines(s)
    }

    #[test]
    fn overlapping_changes_conflict() {
        let r = m("1\n2\n3\n", "1\nA\n3\n", "1\nB\n3\n");
        assert_eq!(r.conflict_count(), 1);
        let (ord, c) = r.conflicts().next().unwrap();
        assert_eq!(ord, 0);
        assert_eq!(c.base, lines(&["2"]));
        assert_eq!(c.ours, lines(&["A"]));
        assert_eq!(c.theirs, lines(&["B"]));
        assert_eq!(r.hunk_index_of_conflict(0), Some(1));
        assert_eq!(r.hunk_index_of_conflict(1), None);
    }

    #[test]
    fn adjacent_changes_conflict_like_git() {
        let r = m("1\n2\n3\n4\n", "1\nA\n3\n4\n", "1\n2\nB\n4\n");
        assert_eq!(r.conflict_count(), 1);
        let (_, c) = r.conflicts().next().unwrap();
        assert_eq!(c.base, lines(&["2", "3"]));
    }

    #[test]
    fn delete_vs_modify_conflicts() {
        let r = m("1\n2\n3\n", "1\n3\n", "1\nB\n3\n");
        let (_, c) = r.conflicts().next().unwrap();
        assert!(c.ours.is_empty());
        assert_eq!(c.theirs, lines(&["B"]));
    }

    #[test]
    fn resolutions_render() {
        let r = m("1\n2\n3\n", "1\nA\n3\n", "1\nB\n3\n");
        let t = |res| render(&r, &[res]).unwrap();
        assert_eq!(t(Resolution::Ours), "1\nA\n3\n");
        assert_eq!(t(Resolution::Theirs), "1\nB\n3\n");
        assert_eq!(t(Resolution::Both), "1\nA\nB\n3\n");
        assert_eq!(t(Resolution::BothReversed), "1\nB\nA\n3\n");
        assert_eq!(t(Resolution::Base), "1\n2\n3\n");
        assert_eq!(t(Resolution::custom_text("X\nY\n")), "1\nX\nY\n3\n");
        assert_eq!(render(&r, &[]), Err(Unresolved(1)));
    }

    #[test]
    fn markers_and_unresolved_count() {
        let r = m("1\n2\n3\n4\n5\n", "1\nA\n3\nC\n5\n", "1\nB\n3\nD\n5\n");
        assert_eq!(r.conflict_count(), 2);
        assert_eq!(unresolved_count(&r, &[]), 2);
        assert_eq!(unresolved_count(&r, &[Some(Resolution::Ours)]), 1);
        assert_eq!(
            unresolved_count(&r, &[Some(Resolution::Ours), Some(Resolution::Base)]),
            0
        );
        let s = render_with_markers(
            &r,
            &[None, Some(Resolution::Theirs)],
            &MarkerStyle::default(),
        );
        assert_eq!(
            s,
            "1\n<<<<<<< ours\nA\n=======\nB\n>>>>>>> theirs\n3\nD\n5\n"
        );
        let style = MarkerStyle {
            size: 9,
            base_label: Some("base".into()),
            ..Default::default()
        };
        let s = render_with_markers(&r, &[None, Some(Resolution::Base)], &style);
        assert!(
            s.contains("<<<<<<<<< ours\nA\n||||||||| base\n2\n=========\nB\n>>>>>>>>> theirs\n")
        );
    }

    #[test]
    fn crlf_is_preserved_and_used_for_markers() {
        let r = m("1\r\n2\r\n3\r\n", "1\r\nA\r\n3\r\n", "1\r\nB\r\n3\r\n");
        assert_eq!(r.eol, "\r\n");
        assert_eq!(
            render(&r, &[Resolution::Both]).unwrap(),
            "1\r\nA\r\nB\r\n3\r\n"
        );
        let s = render_with_markers(&r, &[None], &MarkerStyle::default());
        assert_eq!(
            s,
            "1\r\n<<<<<<< ours\r\nA\r\n=======\r\nB\r\n>>>>>>> theirs\r\n3\r\n"
        );
        // Custom text without terminators gets the dominant ending when more follows.
        let s = render(&r, &[Resolution::Custom(vec!["X".into()])]).unwrap();
        assert_eq!(s, "1\r\nX\r\n3\r\n");
    }

    #[test]
    fn missing_final_newline_stays_missing() {
        let r = m("1\n2", "1\n2", "1\n2");
        assert_eq!(r.merged_if_clean().unwrap(), "1\n2");
        let r = m("1\n2", "1\nA", "1\nB");
        assert_eq!(r.conflict_count(), 1);
        assert_eq!(render(&r, &[Resolution::Both]).unwrap(), "1\nA\nB");
        assert_eq!(
            render_with_markers(&r, &[None], &MarkerStyle::default()),
            "1\n<<<<<<< ours\nA\n=======\nB\n>>>>>>> theirs\n"
        );
    }

    #[test]
    fn whitespace_options() {
        // Ours reindents, theirs changes a different line.
        let (b, o, t) = ("a\n b\nc\nd\n", "a\n    b\nc\nd\n", "a\n b\nc\nD\n");
        assert!(m(b, o, t).is_clean());
        // Both touch the same line; exact: conflict, ignoring space change: theirs wins.
        let (b, o, t) = ("a\nb\nc\n", "a\nb  \nc\n", "a\nB\nc\n");
        assert_eq!(m(b, o, t).conflict_count(), 1);
        let opts = Merge3Options {
            whitespace: Whitespace::IgnoreSpaceChange,
            ..Default::default()
        };
        let r = merge3(b, o, t, &opts);
        assert!(r.is_clean());
        assert_eq!(r.merged_if_clean().unwrap(), "a\nB\nc\n");
        // CRLF vs LF only
        let (b, o, t) = ("a\nb\n", "a\r\nb\r\n", "a\nB\n");
        assert_eq!(m(b, o, t).conflict_count(), 1);
        let opts = Merge3Options {
            whitespace: Whitespace::IgnoreEol,
            ..Default::default()
        };
        assert!(merge3(b, o, t, &opts).is_clean());
        // Same change with different whitespace on both sides is not a conflict.
        let opts = Merge3Options {
            whitespace: Whitespace::IgnoreAllSpace,
            ..Default::default()
        };
        let r = merge3("x\n", "a b\n", "ab\n", &opts);
        assert!(r.is_clean());
    }

    #[test]
    fn refine_trims_common_prefix_and_suffix() {
        let (b, o, t) = (
            "start\nold\nend\n",
            "start\nX\nA\nY\nend\n",
            "start\nX\nB\nY\nend\n",
        );
        let r = m(b, o, t);
        let (_, c) = r.conflicts().next().unwrap();
        assert_eq!(c.ours.len(), 3);
        let opts = Merge3Options {
            refine: true,
            ..Default::default()
        };
        let r = merge3(b, o, t, &opts);
        assert_eq!(r.conflict_count(), 1);
        let (_, c) = r.conflicts().next().unwrap();
        assert_eq!(c.ours, lines(&["A"]));
        assert_eq!(c.theirs, lines(&["B"]));
        assert_eq!(
            render(&r, &[Resolution::Theirs]).unwrap(),
            "start\nX\nB\nY\nend\n"
        );
    }

    // ---- agreement with `git merge-file` -------------------------------------------------

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn mutate(rng: &mut Rng, base: &[String], shared: &[String], tag: &str) -> Vec<String> {
        let mut v = base.to_vec();
        for k in 0..rng.below(4) {
            if v.is_empty() {
                v.push(format!("{tag}-new{k}\n"));
                continue;
            }
            let at = rng.below(v.len());
            let len = 1 + rng.below(3.min(v.len() - at));
            let new: Vec<String> = match rng.below(4) {
                0 => Vec::new(),
                1 => vec![shared[rng.below(shared.len())].clone()],
                _ => (0..1 + rng.below(3))
                    .map(|j| format!("{tag}-{}-{j}\n", rng.below(1000)))
                    .collect(),
            };
            match rng.below(3) {
                0 => {
                    v.splice(at..at + len, new);
                }
                1 => {
                    v.splice(at..at, new);
                }
                _ => {
                    v.splice(at..at + 1, new);
                }
            }
        }
        v
    }

    fn git_merge_file(dir: &std::path::Path, o: &str, b: &str, t: &str) -> (String, i32) {
        for (n, c) in [("o", o), ("b", b), ("t", t)] {
            std::fs::write(dir.join(n), c).unwrap();
        }
        let mut p = Command::new("git");
        p.args([
            "merge-file",
            "-p",
            "--diff3",
            "-L",
            "ours",
            "-L",
            "base",
            "-L",
            "theirs",
        ])
        .args(["o", "b", "t"])
        .current_dir(dir)
        .env_clear();
        if let Some(v) = std::env::var_os("PATH") {
            p.env("PATH", v);
        }
        for (k, v) in hermetic_env(dir) {
            p.env(k, v);
        }
        let out = p.output().expect("git runs");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            out.status.code().unwrap_or(-1),
        )
    }

    fn diff3_style() -> MarkerStyle {
        MarkerStyle {
            base_label: Some("base".into()),
            ..Default::default()
        }
    }

    #[test]
    fn agrees_with_git_merge_file_on_generated_triples() {
        let dir = unique_dir("merge3");
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let shared: Vec<String> = ["\n", "}\n", "shared-x\n", "shared-y\n"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (mut clean, mut conflicted, mut mismatches) = (0, 0, Vec::new());
        for case in 0..600 {
            let n = rng.below(25);
            let base: Vec<String> = (0..n)
                .map(|i| {
                    if rng.below(8) == 0 {
                        shared[rng.below(shared.len())].clone()
                    } else {
                        format!("line {i}\n")
                    }
                })
                .collect();
            let mut ours = mutate(&mut rng, &base, &shared, "o");
            let mut theirs = mutate(&mut rng, &base, &shared, "t");
            if case % 10 == 0 {
                // exercise a missing final newline on one side
                if let Some(l) = ours.last_mut() {
                    *l = l.trim_end().to_string();
                }
            }
            if case % 17 == 0 {
                if let Some(l) = theirs.last_mut() {
                    *l = l.trim_end().to_string();
                }
            }
            let (b, o, t) = (base.concat(), ours.concat(), theirs.concat());
            let (git_out, git_status) = git_merge_file(&dir, &o, &b, &t);
            assert!(git_status >= 0, "git merge-file failed");
            let mine = m(&b, &o, &t);
            let mine_out =
                render_with_markers(&mine, &vec![None; mine.conflict_count()], &diff3_style());
            if git_status == 0 {
                clean += 1;
            } else {
                conflicted += 1;
            }
            if mine_out != git_out || mine.conflict_count() as i32 != git_status {
                mismatches.push((case, b, o, t, git_out, mine_out));
            }
        }
        assert!(
            clean > 100 && conflicted > 100,
            "{clean} clean, {conflicted} conflicted"
        );
        if !mismatches.is_empty() {
            let (case, b, o, t, g, mi) = &mismatches[0];
            panic!(
                "{} of 600 differ from git (clean {clean}, conflicted {conflicted}); first = case {case}\nbase={b:?}\nours={o:?}\ntheirs={t:?}\ngit ={g:?}\nmine={mi:?}",
                mismatches.len()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
