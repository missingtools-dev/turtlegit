//! Selection model of one pane: cursor, marked set, anchor. Pure data, no UI.
//!
//! Entries are identified by a stable key (the file name, unique within one
//! directory), so marks survive re-sorting and reloading. The UI keeps the
//! current (sorted) key list in sync with [`Selection::set_entries`] and maps
//! indices to table rows one to one.
//!
//! Semantics follow Total Commander: a plain click only moves the cursor and
//! keeps marks; `targets()` is "marked, else cursor" exactly like
//! [`crate::actions::ActionContext::targets`].

use std::collections::{HashMap, HashSet};

/// Modifier state of a mouse click.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClickMods {
    pub ctrl: bool,
    pub shift: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Selection {
    keys: Vec<String>,
    index: HashMap<String, usize>,
    cursor: usize,
    /// Fixed end of a Shift range.
    anchor: usize,
    marked: HashSet<String>,
    /// Leading rows (e.g. the ".." row) that can be neither marked nor targeted.
    unmarkable: usize,
}

impl Selection {
    pub fn new() -> Self {
        Self::default()
    }

    // ---- entry list ------------------------------------------------------

    /// Replace the entry list (after sorting, reloading, filtering). The first
    /// `unmarkable` rows (such as a ".." row) are never marked or targeted.
    /// The cursor and anchor stay on the same key when it still exists, else
    /// keep their index (clamped); marks of vanished entries are dropped.
    pub fn set_entries<I, S>(&mut self, keys: I, unmarkable: usize)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let old_cursor = self.cursor_key().map(str::to_owned);
        let old_anchor = self.keys.get(self.anchor).cloned();
        self.keys = keys.into_iter().map(Into::into).collect();
        self.index = self
            .keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), i))
            .collect();
        self.unmarkable = unmarkable.min(self.keys.len());
        let last = self.keys.len().saturating_sub(1);
        self.cursor = old_cursor
            .and_then(|k| self.index.get(&k).copied())
            .unwrap_or(self.cursor)
            .min(last);
        self.anchor = old_anchor
            .and_then(|k| self.index.get(&k).copied())
            .unwrap_or(self.anchor)
            .min(last);
        let unmarkable = self.unmarkable;
        let index = &self.index;
        self.marked
            .retain(|k| index.get(k).is_some_and(|&i| i >= unmarkable));
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    // ---- queries ---------------------------------------------------------

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn anchor(&self) -> usize {
        self.anchor
    }

    pub fn cursor_key(&self) -> Option<&str> {
        self.keys.get(self.cursor).map(String::as_str)
    }

    pub fn is_marked(&self, i: usize) -> bool {
        self.keys.get(i).is_some_and(|k| self.marked.contains(k))
    }

    pub fn marked_count(&self) -> usize {
        self.marked.len()
    }

    /// Marked keys in list order.
    pub fn marked_keys(&self) -> Vec<&str> {
        self.keys
            .iter()
            .filter(|k| self.marked.contains(*k))
            .map(String::as_str)
            .collect()
    }

    /// Keys an action operates on: the marked set (list order), else the
    /// cursor entry (unless it is an unmarkable row such as "..").
    pub fn targets(&self) -> Vec<&str> {
        if !self.marked.is_empty() {
            return self.marked_keys();
        }
        if self.cursor >= self.unmarkable {
            self.cursor_key().into_iter().collect()
        } else {
            Vec::new()
        }
    }

    // ---- cursor movement -------------------------------------------------

    /// Move the cursor to `i` (clamped). With `extend` (Shift+arrows) the
    /// marks become the range anchor..=cursor, otherwise the anchor follows.
    pub fn set_cursor(&mut self, i: usize, extend: bool) {
        if self.keys.is_empty() {
            return;
        }
        self.cursor = i.min(self.keys.len() - 1);
        if extend {
            self.select_range(self.anchor, self.cursor, false);
        } else {
            self.anchor = self.cursor;
        }
    }

    /// Move by `delta` rows with clamping.
    pub fn move_by(&mut self, delta: isize, extend: bool) {
        let target = self.cursor.saturating_add_signed(delta);
        self.set_cursor(target, extend);
    }

    pub fn up(&mut self, extend: bool) {
        self.move_by(-1, extend);
    }

    pub fn down(&mut self, extend: bool) {
        self.move_by(1, extend);
    }

    pub fn page_up(&mut self, page: usize, extend: bool) {
        self.move_by(-(page.max(1) as isize), extend);
    }

    pub fn page_down(&mut self, page: usize, extend: bool) {
        self.move_by(page.max(1) as isize, extend);
    }

    pub fn home(&mut self, extend: bool) {
        self.set_cursor(0, extend);
    }

    pub fn end(&mut self, extend: bool) {
        self.set_cursor(usize::MAX, extend);
    }

    // ---- marking ---------------------------------------------------------

    fn toggle_index(&mut self, i: usize) {
        if i < self.unmarkable {
            return;
        }
        if let Some(k) = self.keys.get(i) {
            if !self.marked.remove(k) {
                self.marked.insert(k.clone());
            }
        }
    }

    /// Space / Insert: toggle the mark on the cursor entry, optionally moving
    /// down afterwards (Total Commander's Insert).
    pub fn toggle_mark(&mut self, advance: bool) {
        self.toggle_index(self.cursor);
        if advance {
            self.down(false);
        }
    }

    /// Mark `from..=to` (either order, clamped, skipping unmarkable rows).
    /// `additive == false` first clears all other marks.
    pub fn select_range(&mut self, from: usize, to: usize, additive: bool) {
        if self.keys.is_empty() {
            return;
        }
        if !additive {
            self.marked.clear();
        }
        let last = self.keys.len() - 1;
        let (a, b) = (from.min(to).min(last), from.max(to).min(last));
        for i in a.max(self.unmarkable)..=b {
            self.marked.insert(self.keys[i].clone());
        }
    }

    /// Unmark `from..=to` (either order, clamped); other marks stay.
    pub fn unmark_range(&mut self, from: usize, to: usize) {
        if self.keys.is_empty() {
            return;
        }
        let last = self.keys.len() - 1;
        let (a, b) = (from.min(to).min(last), from.max(to).min(last));
        for i in a..=b {
            self.marked.remove(&self.keys[i]);
        }
    }

    /// Mouse click on row `i`.
    /// plain: cursor only; ctrl: cursor + toggle mark; shift: range from the
    /// anchor (ctrl+shift adds to the existing marks).
    pub fn click(&mut self, i: usize, mods: ClickMods) {
        if self.keys.is_empty() {
            return;
        }
        let i = i.min(self.keys.len() - 1);
        match (mods.ctrl, mods.shift) {
            (_, true) => {
                self.cursor = i;
                self.select_range(self.anchor, i, mods.ctrl);
            }
            (true, false) => {
                self.cursor = i;
                self.anchor = i;
                self.toggle_index(i);
            }
            (false, false) => self.set_cursor(i, false),
        }
    }

    pub fn select_all(&mut self) {
        self.marked = self.keys[self.unmarkable..].iter().cloned().collect();
    }

    pub fn invert(&mut self) {
        let inverted: HashSet<String> = self.keys[self.unmarkable..]
            .iter()
            .filter(|k| !self.marked.contains(*k))
            .cloned()
            .collect();
        self.marked = inverted;
    }

    pub fn clear(&mut self) {
        self.marked.clear();
    }

    /// `+` / `-` keys: mark (or unmark) every entry matching `pattern`.
    /// Patterns use `*` and `?`, match case-insensitively against the whole
    /// name, and may be several, separated by `;`. Returns how many entries
    /// matched.
    pub fn select_pattern(&mut self, pattern: &str, select: bool) -> usize {
        let pats: Vec<Vec<char>> = pattern
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| p.to_lowercase().chars().collect())
            .collect();
        let mut n = 0;
        for k in &self.keys[self.unmarkable..] {
            let name: Vec<char> = k.to_lowercase().chars().collect();
            if pats.iter().any(|p| glob_match(p, &name)) {
                n += 1;
                if select {
                    self.marked.insert(k.clone());
                } else {
                    self.marked.remove(k);
                }
            }
        }
        n
    }
}

/// Case-sensitive `*`/`?` glob match over char slices (callers lowercase).
pub fn glob_match(pat: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pat.len() && (pat[p] == '?' || (pat[p] != '*' && pat[p] == text[t])) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pat[p..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    #[test]
    fn unmarking_a_range_leaves_the_other_marks() {
        let mut s = sel(&["a", "b", "c", "d", "e"]);
        s.select_range(0, 4, false);
        s.unmark_range(3, 1);
        assert_eq!(s.marked_keys(), ["a", "e"]);
        s.unmark_range(0, 99);
        assert_eq!(s.marked_count(), 0);
        // marking more keeps what was marked
        s.select_range(1, 1, true);
        s.select_range(3, 4, true);
        assert_eq!(s.marked_keys(), ["b", "d", "e"]);
    }

    use super::*;

    const CTRL: ClickMods = ClickMods {
        ctrl: true,
        shift: false,
    };
    const SHIFT: ClickMods = ClickMods {
        ctrl: false,
        shift: true,
    };
    const BOTH: ClickMods = ClickMods {
        ctrl: true,
        shift: true,
    };

    fn sel(names: &[&str]) -> Selection {
        let mut s = Selection::new();
        s.set_entries(names.iter().copied(), 0);
        s
    }

    fn glob(p: &str, t: &str) -> bool {
        let p: Vec<char> = p.chars().collect();
        let t: Vec<char> = t.chars().collect();
        glob_match(&p, &t)
    }

    #[test]
    fn glob_basics() {
        assert!(glob("*", ""));
        assert!(glob("*.rs", "main.rs"));
        assert!(!glob("*.rs", "main.rs.bak"));
        assert!(glob("a?c", "abc"));
        assert!(!glob("a?c", "ac"));
        assert!(glob("*a*b*", "xxaxxbxx"));
        assert!(!glob("*a*b*", "xxbxxaxx"));
        assert!(glob("a**", "a"));
        assert!(!glob("", "a"));
    }

    #[test]
    fn movement_clamps() {
        let mut s = sel(&["a", "b", "c", "d", "e"]);
        s.up(false);
        assert_eq!(s.cursor(), 0);
        s.down(false);
        s.page_down(10, false);
        assert_eq!(s.cursor(), 4);
        s.down(false);
        assert_eq!(s.cursor(), 4);
        s.page_up(2, false);
        assert_eq!(s.cursor(), 2);
        s.home(false);
        assert_eq!(s.cursor(), 0);
        s.end(false);
        assert_eq!(s.cursor(), 4);
        s.page_up(0, false);
        assert_eq!(s.cursor(), 3);
    }

    #[test]
    fn empty_list_is_safe() {
        let mut s = sel(&[]);
        s.down(false);
        s.end(true);
        s.click(3, ClickMods::default());
        s.toggle_mark(true);
        s.select_all();
        s.invert();
        assert!(s.targets().is_empty());
        assert_eq!(s.cursor_key(), None);
    }

    #[test]
    fn toggle_and_targets() {
        let mut s = sel(&["a", "b", "c"]);
        assert_eq!(s.targets(), vec!["a"]);
        s.toggle_mark(true);
        assert_eq!(s.cursor(), 1);
        s.down(false);
        s.toggle_mark(false);
        assert_eq!(s.cursor(), 2);
        assert_eq!(s.targets(), vec!["a", "c"]);
        assert!(s.is_marked(0) && !s.is_marked(1) && s.is_marked(2));
        s.toggle_mark(false);
        s.up(false);
        s.up(false);
        s.toggle_mark(false);
        assert_eq!(s.marked_count(), 0);
        assert_eq!(s.targets(), vec!["a"]);
    }

    #[test]
    fn shift_arrows_extend_from_anchor() {
        let mut s = sel(&["a", "b", "c", "d", "e"]);
        s.set_cursor(1, false);
        s.down(true);
        s.down(true);
        assert_eq!(s.marked_keys(), vec!["b", "c", "d"]);
        s.up(true);
        assert_eq!(s.marked_keys(), vec!["b", "c"]);
        s.set_cursor(0, true);
        assert_eq!(s.marked_keys(), vec!["a", "b"]);
        assert_eq!(s.anchor(), 1);
    }

    #[test]
    fn clicks() {
        let mut s = sel(&["a", "b", "c", "d", "e"]);
        s.click(1, ClickMods::default());
        assert_eq!((s.cursor(), s.marked_count()), (1, 0));
        s.click(3, CTRL);
        s.click(0, CTRL);
        assert_eq!(s.marked_keys(), vec!["a", "d"]);
        s.click(0, CTRL);
        assert_eq!(s.marked_keys(), vec!["d"]);
        // plain click keeps marks
        s.click(2, ClickMods::default());
        assert_eq!(s.marked_keys(), vec!["d"]);
        // shift replaces marks with the range anchor..click
        s.click(4, SHIFT);
        assert_eq!(s.marked_keys(), vec!["c", "d", "e"]);
        s.click(0, SHIFT);
        assert_eq!(s.marked_keys(), vec!["a", "b", "c"]);
        // ctrl+shift adds
        s.click(4, BOTH);
        assert_eq!(s.marked_keys(), vec!["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn all_invert_clear() {
        let mut s = sel(&["a", "b", "c"]);
        s.select_all();
        assert_eq!(s.marked_count(), 3);
        s.toggle_mark(false);
        s.invert();
        assert_eq!(s.marked_keys(), vec!["a"]);
        s.clear();
        assert_eq!(s.marked_count(), 0);
    }

    #[test]
    fn patterns() {
        let mut s = sel(&["Main.RS", "lib.rs", "notes.txt", "a.rs.bak"]);
        assert_eq!(s.select_pattern("*.rs", true), 2);
        assert_eq!(s.marked_keys(), vec!["Main.RS", "lib.rs"]);
        assert_eq!(s.select_pattern("LIB.*", false), 1);
        assert_eq!(s.marked_keys(), vec!["Main.RS"]);
        assert_eq!(s.select_pattern("*.txt; a.*", true), 2);
        assert_eq!(s.marked_count(), 3);
        assert_eq!(s.select_pattern("", true), 0);
        assert_eq!(s.select_pattern("zzz", true), 0);
    }

    #[test]
    fn unmarkable_prefix() {
        let mut s = Selection::new();
        s.set_entries(["..", "a", "b"], 1);
        assert!(s.targets().is_empty());
        s.toggle_mark(false);
        assert_eq!(s.marked_count(), 0);
        s.select_all();
        assert_eq!(s.marked_keys(), vec!["a", "b"]);
        s.invert();
        assert_eq!(s.marked_count(), 0);
        s.select_range(0, 2, false);
        assert_eq!(s.marked_keys(), vec!["a", "b"]);
        s.clear();
        s.select_pattern("*", true);
        assert_eq!(s.marked_keys(), vec!["a", "b"]);
    }

    #[test]
    fn reanchor_keeps_cursor_on_name_and_prunes_marks() {
        let mut s = sel(&["a", "b", "c", "d"]);
        s.set_cursor(2, false);
        s.select_range(1, 3, false);
        // re-sorted + one entry removed + one added
        s.set_entries(["d", "c", "x", "b"], 0);
        assert_eq!(s.cursor_key(), Some("c"));
        assert_eq!(s.cursor(), 1);
        assert_eq!(s.marked_keys(), vec!["d", "c", "b"]);
        // cursor entry deleted: index kept, clamped
        s.set_entries(["d", "x"], 0);
        assert_eq!(s.cursor(), 1);
        assert_eq!(s.marked_keys(), vec!["d"]);
        s.set_entries(["d"], 0);
        assert_eq!(s.cursor(), 0);
        s.set_entries(Vec::<String>::new(), 0);
        assert_eq!(s.cursor(), 0);
        assert_eq!(s.marked_count(), 0);
    }
}
