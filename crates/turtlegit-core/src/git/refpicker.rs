//! Pure grouping/filter logic of the ref picker combo (UI: `widgets/refpicker.rs` +
//! `ui/widgets/refpicker.slint`).
//!
//! ```ignore
//! let mut p = RefPickerState::from_parts(&branches, &tags, /*allow_free*/ true);
//! p.type_text("fea");              // user typed: filter rows
//! let rows = p.rows();             // headers + refs (+ a "use as typed" row)
//! let text = p.choose(2).unwrap(); // user clicked row 2: text becomes the ref name
//! let value = p.value();           // Some("feature/x") / typed commit id / None if invalid
//! ```
//!
//! Group order: Local branches, Remote branches, Tags. Within a group the order given is
//! kept, except that the current branch comes first. `<remote>/HEAD` pseudo branches are
//! dropped. Filtering is a case-insensitive substring match on the ref name.

use super::branch::Branch;
use super::tag::Tag;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    LocalBranch,
    RemoteBranch,
    Tag,
    /// The synthetic "use what I typed" row (free-typed revision / commit id).
    Typed,
}

impl RefKind {
    /// Integer used by the Slint `RefRow.kind`.
    pub fn code(self) -> i32 {
        match self {
            RefKind::LocalBranch => 1,
            RefKind::RemoteBranch => 2,
            RefKind::Tag => 3,
            RefKind::Typed => 4,
        }
    }
    fn title(self) -> &'static str {
        match self {
            RefKind::LocalBranch => "Local branches",
            RefKind::RemoteBranch => "Remote branches",
            RefKind::Tag => "Tags",
            RefKind::Typed => "Revision",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefEntry {
    pub name: String,
    pub kind: RefKind,
    pub is_current: bool,
    /// Short extra text (abbreviated commit, tag subject).
    pub detail: String,
}

/// One displayed row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerRow {
    pub header: bool,
    /// Header title, ref name, or the typed text.
    pub text: String,
    pub kind: RefKind,
    pub is_current: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct RefPickerState {
    entries: Vec<RefEntry>,
    allow_free: bool,
    text: String,
    filter: String,
}

impl RefPickerState {
    pub fn new(entries: Vec<RefEntry>, allow_free: bool) -> Self {
        Self {
            entries,
            allow_free,
            ..Self::default()
        }
    }

    /// Feed from `git::branch::parse_list` and `git::tag::parse_list` results.
    pub fn from_parts(branches: &[Branch], tags: &[Tag], allow_free: bool) -> Self {
        let mut entries = Vec::new();
        for b in branches {
            if b.is_remote && b.name.ends_with("/HEAD") || b.name == "HEAD" {
                continue;
            }
            entries.push(RefEntry {
                name: b.name.clone(),
                kind: if b.is_remote {
                    RefKind::RemoteBranch
                } else {
                    RefKind::LocalBranch
                },
                is_current: b.is_current,
                detail: b.commit.chars().take(7).collect(),
            });
        }
        for t in tags {
            entries.push(RefEntry {
                name: t.name.clone(),
                kind: RefKind::Tag,
                is_current: false,
                detail: t.subject.clone(),
            });
        }
        Self::new(entries, allow_free)
    }

    pub fn allow_free(&self) -> bool {
        self.allow_free
    }

    /// Current text of the edit field.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Set the text programmatically (e.g. preselect the current branch); no filtering.
    pub fn set_text(&mut self, text: &str) {
        self.text = text.to_string();
        self.filter.clear();
    }

    /// The user typed: remember the text and filter the list by it.
    pub fn type_text(&mut self, text: &str) {
        self.text = text.to_string();
        self.filter = text.trim().to_string();
    }

    /// The current branch's name, if the list has one.
    pub fn current_branch(&self) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.is_current && e.kind == RefKind::LocalBranch)
            .map(|e| e.name.as_str())
    }

    /// Rows to display for the current filter.
    pub fn rows(&self) -> Vec<PickerRow> {
        let f = self.filter.to_lowercase();
        let mut rows = Vec::new();
        for kind in [RefKind::LocalBranch, RefKind::RemoteBranch, RefKind::Tag] {
            let mut group: Vec<&RefEntry> = self
                .entries
                .iter()
                .filter(|e| e.kind == kind && (f.is_empty() || e.name.to_lowercase().contains(&f)))
                .collect();
            if group.is_empty() {
                continue;
            }
            group.sort_by_key(|e| !e.is_current); // stable: current first
            rows.push(PickerRow {
                header: true,
                text: kind.title().to_string(),
                kind,
                is_current: false,
                detail: String::new(),
            });
            rows.extend(group.into_iter().map(|e| PickerRow {
                header: false,
                text: e.name.clone(),
                kind,
                is_current: e.is_current,
                detail: e.detail.clone(),
            }));
        }
        let typed = self.filter.trim();
        if self.allow_free && !typed.is_empty() && !self.entries.iter().any(|e| e.name == typed) {
            rows.push(PickerRow {
                header: true,
                text: RefKind::Typed.title().to_string(),
                kind: RefKind::Typed,
                is_current: false,
                detail: String::new(),
            });
            rows.push(PickerRow {
                header: false,
                text: typed.to_string(),
                kind: RefKind::Typed,
                is_current: false,
                detail: "use as typed".to_string(),
            });
        }
        rows
    }

    /// Choose a displayed row (headers are ignored): the text becomes the ref name and the
    /// filter is cleared. Returns the new text.
    pub fn choose(&mut self, row: usize) -> Option<String> {
        let r = self.rows().into_iter().nth(row)?;
        if r.header {
            return None;
        }
        self.set_text(&r.text);
        Some(r.text)
    }

    /// The selected revision: a known ref when the text matches one exactly, otherwise the
    /// trimmed text if free input is allowed. `None` when empty or not allowed.
    pub fn value(&self) -> Option<String> {
        let t = self.text.trim();
        if t.is_empty() {
            return None;
        }
        if self.entries.iter().any(|e| e.name == t) || self.allow_free {
            Some(t.to_string())
        } else {
            None
        }
    }

    /// The matching entry for the current text, to show its kind (e.g. "tag").
    pub fn selected_entry(&self) -> Option<&RefEntry> {
        let t = self.text.trim();
        self.entries.iter().find(|e| e.name == t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, kind: RefKind, cur: bool) -> RefEntry {
        RefEntry {
            name: name.into(),
            kind,
            is_current: cur,
            detail: String::new(),
        }
    }

    fn sample(free: bool) -> RefPickerState {
        RefPickerState::new(
            vec![
                e("alpha", RefKind::LocalBranch, false),
                e("main", RefKind::LocalBranch, true),
                e("origin/main", RefKind::RemoteBranch, false),
                e("origin/feature", RefKind::RemoteBranch, false),
                e("v1.0", RefKind::Tag, false),
            ],
            free,
        )
    }

    fn texts(p: &RefPickerState) -> Vec<String> {
        p.rows().into_iter().map(|r| r.text).collect()
    }

    #[test]
    fn groups_in_order_with_current_first() {
        let p = sample(false);
        assert_eq!(
            texts(&p),
            [
                "Local branches",
                "main",
                "alpha",
                "Remote branches",
                "origin/main",
                "origin/feature",
                "Tags",
                "v1.0"
            ]
        );
        assert!(p.rows()[1].is_current);
        assert_eq!(p.current_branch(), Some("main"));
    }

    #[test]
    fn filter_hides_empty_groups_case_insensitively() {
        let mut p = sample(false);
        p.type_text("MAIN");
        assert_eq!(
            texts(&p),
            ["Local branches", "main", "Remote branches", "origin/main"]
        );
        p.type_text("v1");
        assert_eq!(texts(&p), ["Tags", "v1.0"]);
        p.type_text("zzz");
        assert!(p.rows().is_empty());
    }

    #[test]
    fn free_typed_revision() {
        let mut p = sample(true);
        p.type_text("a1b2c3d");
        let rows = p.rows();
        assert_eq!(rows.last().unwrap().kind, RefKind::Typed);
        assert_eq!(rows.last().unwrap().text, "a1b2c3d");
        assert_eq!(p.value().as_deref(), Some("a1b2c3d"));
        // exact match of a known ref: no "typed" row
        p.type_text("main");
        assert!(p.rows().iter().all(|r| r.kind != RefKind::Typed));

        let mut strict = sample(false);
        strict.type_text("a1b2c3d");
        assert_eq!(strict.value(), None);
        strict.type_text("alpha");
        assert_eq!(strict.value().as_deref(), Some("alpha"));
    }

    #[test]
    fn choose_sets_text_and_clears_filter() {
        let mut p = sample(false);
        p.type_text("orig");
        assert_eq!(p.choose(0), None); // header
        assert_eq!(p.choose(1).as_deref(), Some("origin/main"));
        assert_eq!(p.text(), "origin/main");
        assert_eq!(p.rows().len(), 8); // full list again
        assert_eq!(p.selected_entry().unwrap().kind, RefKind::RemoteBranch);
        assert_eq!(p.choose(99), None);
    }

    #[test]
    fn empty_text_has_no_value() {
        let mut p = sample(true);
        p.type_text("  ");
        assert_eq!(p.value(), None);
    }

    #[test]
    fn from_parts_drops_remote_head_and_marks_current() {
        use crate::git::branch::parse_list;
        let raw = b"refs/heads/main\0aaaaaaaaaaaa\0*\0\0\0\x31\x30\x30\0s\0\n\
                    refs/remotes/origin/HEAD\0aaaaaaaaaaaa\0 \0\0\0\x31\x30\x30\0s\0refs/remotes/origin/main\n\
                    refs/remotes/origin/main\0aaaaaaaaaaaa\0 \0\0\0\x31\x30\x30\0s\0\n";
        let branches = parse_list(raw);
        let p = RefPickerState::from_parts(&branches, &[], false);
        assert_eq!(
            texts(&p),
            ["Local branches", "main", "Remote branches", "origin/main"]
        );
        assert_eq!(p.current_branch(), Some("main"));
    }
}
