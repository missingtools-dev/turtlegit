//! Context menu tree (from `ContextMenuRegistry::build`) -> flat lists for the
//! Slint overlay. No Slint types here, so it is unit tested on its own.
//!
//! The overlay shows the top level plus one open submenu. Entries and submenus
//! carry an `index`: into [`FlatMenu::actions`] for entries, into
//! [`FlatMenu::subs`] for submenus. Submenus nested deeper than one level are
//! flattened into their parent submenu with a `Label: ` prefix.

use turtlegit_core::actions::{ActionId, Key, KeyBinding};
use turtlegit_core::menu::MenuEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Entry,
    Separator,
    Submenu,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub label: String,
    pub shortcut: String,
    pub enabled: bool,
    pub kind: ItemKind,
    pub index: i32,
}

impl MenuItem {
    fn separator() -> Self {
        Self {
            label: String::new(),
            shortcut: String::new(),
            enabled: false,
            kind: ItemKind::Separator,
            index: -1,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct FlatMenu {
    pub top: Vec<MenuItem>,
    pub subs: Vec<Vec<MenuItem>>,
    pub actions: Vec<ActionId>,
}

/// What the registry knows about an action in the current context:
/// `(enabled, shortcut)`; unknown actions are `(false, None)`.
pub type Lookup<'a> = &'a dyn Fn(ActionId) -> (bool, Option<KeyBinding>);

pub fn flatten(entries: &[MenuEntry], lookup: Lookup<'_>) -> FlatMenu {
    let mut m = FlatMenu::default();
    let mut top = Vec::new();
    for e in entries {
        match e {
            MenuEntry::Separator => top.push(MenuItem::separator()),
            MenuEntry::Item {
                label,
                action,
                enabled,
            } => top.push(entry(&mut m.actions, label, *action, *enabled, lookup)),
            MenuEntry::Submenu { label, entries } => {
                let mut sub = Vec::new();
                fill_sub(&mut m.actions, &mut sub, "", entries, lookup);
                let index = m.subs.len() as i32;
                m.subs.push(sub);
                top.push(MenuItem {
                    label: label.clone(),
                    shortcut: String::new(),
                    enabled: true,
                    kind: ItemKind::Submenu,
                    index,
                });
            }
        }
    }
    m.top = top;
    m
}

fn entry(
    actions: &mut Vec<ActionId>,
    label: &str,
    action: ActionId,
    provider_enabled: bool,
    lookup: Lookup<'_>,
) -> MenuItem {
    let (enabled, shortcut) = lookup(action);
    let index = actions.len() as i32;
    actions.push(action);
    MenuItem {
        label: label.to_owned(),
        shortcut: shortcut.map(|s| format_shortcut(&s)).unwrap_or_default(),
        enabled: enabled && provider_enabled,
        kind: ItemKind::Entry,
        index,
    }
}

fn fill_sub(
    actions: &mut Vec<ActionId>,
    out: &mut Vec<MenuItem>,
    prefix: &str,
    entries: &[MenuEntry],
    lookup: Lookup<'_>,
) {
    for e in entries {
        match e {
            MenuEntry::Separator => {
                if prefix.is_empty() {
                    out.push(MenuItem::separator());
                }
            }
            MenuEntry::Item {
                label,
                action,
                enabled,
            } => out.push(entry(
                actions,
                &format!("{prefix}{label}"),
                *action,
                *enabled,
                lookup,
            )),
            MenuEntry::Submenu { label, entries } => {
                fill_sub(actions, out, &format!("{prefix}{label}: "), entries, lookup)
            }
        }
    }
}

/// `F5`, `Ctrl+L`, `Shift+Delete`, `Alt+Left`.
pub fn format_shortcut(b: &KeyBinding) -> String {
    let key = match b.key {
        Key::F(n) => format!("F{n}"),
        Key::Char(c) => c.to_uppercase().collect(),
        Key::Enter => "Enter".into(),
        Key::Escape => "Esc".into(),
        Key::Tab => "Tab".into(),
        Key::Space => "Space".into(),
        Key::Backspace => "Backspace".into(),
        Key::Delete => "Del".into(),
        Key::Insert => "Ins".into(),
        Key::Home => "Home".into(),
        Key::End => "End".into(),
        Key::PageUp => "PgUp".into(),
        Key::PageDown => "PgDn".into(),
        Key::Up => "Up".into(),
        Key::Down => "Down".into(),
        Key::Left => "Left".into(),
        Key::Right => "Right".into(),
    };
    let mut s = String::new();
    if b.ctrl {
        s.push_str("Ctrl+");
    }
    if b.alt {
        s.push_str("Alt+");
    }
    if b.shift {
        s.push_str("Shift+");
    }
    s + &key
}

#[cfg(test)]
mod tests {
    use super::*;

    const COPY: ActionId = ActionId("file.copy");
    const OPEN: ActionId = ActionId("file.open");
    const GIT: ActionId = ActionId("git.commit");

    fn lookup(id: ActionId) -> (bool, Option<KeyBinding>) {
        match id.0 {
            "file.copy" => (true, Some(KeyBinding::plain(Key::F(5)))),
            "git.commit" => (false, None),
            _ => (false, None), // file.open: not registered
        }
    }

    #[test]
    fn shortcuts_are_readable() {
        assert_eq!(format_shortcut(&KeyBinding::plain(Key::F(5))), "F5");
        assert_eq!(format_shortcut(&KeyBinding::ctrl(Key::Char('l'))), "Ctrl+L");
        assert_eq!(
            format_shortcut(&KeyBinding::shift(Key::Delete)),
            "Shift+Del"
        );
        assert_eq!(format_shortcut(&KeyBinding::alt(Key::Left)), "Alt+Left");
    }

    #[test]
    fn flat_top_level_with_enabled_state_and_shortcuts() {
        let tree = vec![
            MenuEntry::item("Open", OPEN),
            MenuEntry::Separator,
            MenuEntry::item("Copy", COPY),
            MenuEntry::Item {
                label: "Off".into(),
                action: COPY,
                enabled: false,
            },
        ];
        let m = flatten(&tree, &lookup);
        assert_eq!(m.actions, vec![OPEN, COPY, COPY]);
        assert_eq!(m.top.len(), 4);
        assert!(!m.top[0].enabled, "unknown action is disabled");
        assert_eq!(m.top[1].kind, ItemKind::Separator);
        assert!(m.top[2].enabled);
        assert_eq!(m.top[2].shortcut, "F5");
        assert_eq!(m.top[2].index, 1);
        assert!(!m.top[3].enabled, "provider-disabled stays disabled");
        assert_eq!(m.top[3].index, 2);
        assert!(m.subs.is_empty());
    }

    #[test]
    fn submenus_and_deeper_nesting() {
        let tree = vec![
            MenuEntry::item("Copy", COPY),
            MenuEntry::submenu(
                "Git",
                vec![
                    MenuEntry::item("Commit", GIT),
                    MenuEntry::Separator,
                    MenuEntry::submenu("More", vec![MenuEntry::item("Deep", COPY)]),
                ],
            ),
        ];
        let m = flatten(&tree, &lookup);
        assert_eq!(m.top[1].kind, ItemKind::Submenu);
        assert_eq!(m.top[1].index, 0);
        assert_eq!(m.subs.len(), 1);
        let sub = &m.subs[0];
        assert_eq!(sub.len(), 3);
        assert_eq!(sub[0].label, "Commit");
        assert_eq!(sub[1].kind, ItemKind::Separator);
        assert_eq!(sub[2].label, "More: Deep");
        // action slots are shared across the whole menu
        assert_eq!(m.actions, vec![COPY, GIT, COPY]);
        assert_eq!(sub[0].index, 1);
        assert_eq!(sub[2].index, 2);
    }

    #[test]
    fn empty_tree() {
        assert_eq!(flatten(&[], &lookup), FlatMenu::default());
    }
}
