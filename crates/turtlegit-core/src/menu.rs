//! Context-menu framework. Feature modules (core file operations, git, ...)
//! each contribute entries through a [`ContextMenuProvider`]; the UI asks the
//! [`ContextMenuRegistry`] for the finished menu tree and renders it.
//!
//! CONTRACT (step 0.3, frozen once parallel work starts). Entries refer to
//! actions by [`ActionId`]; the UI invokes them via the `ActionRegistry`.

use crate::actions::{ActionContext, ActionId};

/// Where the user right-clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuTarget {
    /// On one or more files/directories (the context's marked set or cursor item).
    Selection,
    /// On the empty area of a pane (the context's `cwd`).
    Background,
}

#[derive(Debug, Clone)]
pub struct MenuContext {
    pub action: ActionContext,
    pub target: MenuTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuEntry {
    Item {
        label: String,
        action: ActionId,
        enabled: bool,
    },
    Submenu {
        label: String,
        entries: Vec<MenuEntry>,
    },
    Separator,
}

impl MenuEntry {
    pub fn item(label: impl Into<String>, action: ActionId) -> Self {
        MenuEntry::Item {
            label: label.into(),
            action,
            enabled: true,
        }
    }
    pub fn submenu(label: impl Into<String>, entries: Vec<MenuEntry>) -> Self {
        MenuEntry::Submenu {
            label: label.into(),
            entries,
        }
    }
}

/// A source of context-menu entries.
pub trait ContextMenuProvider: Send + Sync {
    /// Short name for logging/diagnostics.
    fn name(&self) -> &str;

    /// Providers are shown in ascending order of this value (ties: registration order).
    fn priority(&self) -> i32 {
        0
    }

    /// Entries to show for `ctx`; return an empty vec to contribute nothing
    /// (e.g. the git provider outside a repository).
    fn entries(&self, ctx: &MenuContext) -> Vec<MenuEntry>;
}

#[derive(Default)]
pub struct ContextMenuRegistry {
    providers: Vec<Box<dyn ContextMenuProvider>>,
}

impl ContextMenuRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, provider: Box<dyn ContextMenuProvider>) {
        self.providers.push(provider);
    }

    /// Build the final menu: providers ordered by priority, each non-empty group
    /// separated by a single separator, with no leading/trailing/double separators.
    pub fn build(&self, ctx: &MenuContext) -> Vec<MenuEntry> {
        let mut order: Vec<&dyn ContextMenuProvider> =
            self.providers.iter().map(|p| p.as_ref()).collect();
        order.sort_by_key(|p| p.priority()); // stable: keeps registration order on ties

        let mut out: Vec<MenuEntry> = Vec::new();
        for p in order {
            let group = tidy(p.entries(ctx));
            if group.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push(MenuEntry::Separator);
            }
            out.extend(group);
        }
        out
    }
}

/// Drop leading/trailing/consecutive separators, recursively, and submenus left empty.
fn tidy(entries: Vec<MenuEntry>) -> Vec<MenuEntry> {
    let mut out: Vec<MenuEntry> = Vec::new();
    for e in entries {
        match e {
            MenuEntry::Separator => {
                if !matches!(out.last(), None | Some(MenuEntry::Separator)) {
                    out.push(MenuEntry::Separator);
                }
            }
            MenuEntry::Submenu { label, entries } => {
                let entries = tidy(entries);
                if !entries.is_empty() {
                    out.push(MenuEntry::Submenu { label, entries });
                }
            }
            item => out.push(item),
        }
    }
    while matches!(out.last(), Some(MenuEntry::Separator)) {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct P {
        name: &'static str,
        prio: i32,
        entries: Vec<MenuEntry>,
    }
    impl ContextMenuProvider for P {
        fn name(&self) -> &str {
            self.name
        }
        fn priority(&self) -> i32 {
            self.prio
        }
        fn entries(&self, _ctx: &MenuContext) -> Vec<MenuEntry> {
            self.entries.clone()
        }
    }

    fn ctx() -> MenuContext {
        MenuContext {
            action: ActionContext::default(),
            target: MenuTarget::Selection,
        }
    }
    fn item(l: &str) -> MenuEntry {
        MenuEntry::item(l, ActionId("t.x"))
    }
    fn provider(name: &'static str, prio: i32, entries: Vec<MenuEntry>) -> Box<P> {
        Box::new(P {
            name,
            prio,
            entries,
        })
    }

    #[test]
    fn orders_by_priority_and_separates_groups() {
        let mut r = ContextMenuRegistry::new();
        r.add(provider("git", 20, vec![item("Commit")]));
        r.add(provider("file", 10, vec![item("Copy"), item("Move")]));
        let m = r.build(&ctx());
        assert_eq!(
            m,
            vec![
                item("Copy"),
                item("Move"),
                MenuEntry::Separator,
                item("Commit")
            ]
        );
    }

    #[test]
    fn empty_providers_and_stray_separators_are_removed() {
        let mut r = ContextMenuRegistry::new();
        r.add(provider(
            "a",
            0,
            vec![MenuEntry::Separator, item("A"), MenuEntry::Separator],
        ));
        r.add(provider("empty", 1, vec![]));
        r.add(provider("only-sep", 2, vec![MenuEntry::Separator]));
        r.add(provider(
            "b",
            3,
            vec![
                item("B1"),
                MenuEntry::Separator,
                MenuEntry::Separator,
                item("B2"),
            ],
        ));
        let m = r.build(&ctx());
        assert_eq!(
            m,
            vec![
                item("A"),
                MenuEntry::Separator,
                item("B1"),
                MenuEntry::Separator,
                item("B2")
            ]
        );
    }

    #[test]
    fn empty_submenus_are_dropped_and_nested_ones_kept() {
        let mut r = ContextMenuRegistry::new();
        r.add(provider(
            "g",
            0,
            vec![
                MenuEntry::submenu("Empty", vec![MenuEntry::Separator]),
                MenuEntry::submenu("TurtleGIT", vec![item("Commit"), MenuEntry::Separator]),
            ],
        ));
        let m = r.build(&ctx());
        assert_eq!(
            m,
            vec![MenuEntry::submenu("TurtleGIT", vec![item("Commit")])]
        );
    }

    #[test]
    fn ties_keep_registration_order() {
        let mut r = ContextMenuRegistry::new();
        r.add(provider("first", 5, vec![item("1")]));
        r.add(provider("second", 5, vec![item("2")]));
        let m = r.build(&ctx());
        assert_eq!(m, vec![item("1"), MenuEntry::Separator, item("2")]);
    }

    #[test]
    fn providers_see_the_context() {
        struct OnlyBackground;
        impl ContextMenuProvider for OnlyBackground {
            fn name(&self) -> &str {
                "bg"
            }
            fn entries(&self, ctx: &MenuContext) -> Vec<MenuEntry> {
                if ctx.target == MenuTarget::Background {
                    vec![MenuEntry::item("New folder", ActionId("file.mkdir"))]
                } else {
                    vec![]
                }
            }
        }
        let mut r = ContextMenuRegistry::new();
        r.add(Box::new(OnlyBackground));
        assert!(r.build(&ctx()).is_empty());
        let bg = MenuContext {
            target: MenuTarget::Background,
            ..ctx()
        };
        assert_eq!(r.build(&bg).len(), 1);
    }
}
