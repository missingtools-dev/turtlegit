//! Context menus inside dialog windows (search results, compare list). The menu itself is the
//! same overlay the panes use (`ui/widgets/ctxmenu.slint`); entries for a file come from the
//! `ContextMenuRegistry`, through the host the main window registers here, so a file in such a
//! list has the same menu as in a pane.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use slint::{ModelRc, VecModel};
use turtlegit_core::actions::{ActionContext, ActionId};

use crate::menuview::{FlatMenu, ItemKind, MenuItem};
use crate::MenuItemData;

/// What the main window offers dialogs.
pub trait Host {
    /// The menu for `path` as if it were right-clicked in a pane, and the context its actions
    /// must run with.
    fn menu_for(&self, path: &Path) -> Option<(FlatMenu, ActionContext)>;
    fn invoke(&self, id: ActionId, ctx: &ActionContext);
}

thread_local! {
    static HOST: RefCell<Option<Rc<dyn Host>>> = const { RefCell::new(None) };
}

pub fn install(host: Rc<dyn Host>) {
    HOST.with(|h| *h.borrow_mut() = Some(host));
}

fn host() -> Option<Rc<dyn Host>> {
    HOST.with(|h| h.borrow().clone())
}

pub fn menu_for(path: &Path) -> Option<(FlatMenu, ActionContext)> {
    host()?.menu_for(path)
}

pub fn invoke(id: ActionId, ctx: &ActionContext) {
    if let Some(h) = host() {
        h.invoke(id, ctx);
    }
}

/// The overlay's items for a flat list.
pub fn to_model(items: &[MenuItem]) -> ModelRc<MenuItemData> {
    ModelRc::new(VecModel::from(
        items
            .iter()
            .map(|i| MenuItemData {
                label: i.label.as_str().into(),
                shortcut: i.shortcut.as_str().into(),
                enabled: i.enabled,
                kind: match i.kind {
                    ItemKind::Entry => 0,
                    ItemKind::Separator => 1,
                    ItemKind::Submenu => 2,
                },
                index: i.index,
            })
            .collect::<Vec<_>>(),
    ))
}

/// A menu of plain entries `(label, enabled)`; the slot of an entry is its position.
pub fn simple_items(entries: &[(String, bool)]) -> Vec<MenuItem> {
    entries
        .iter()
        .enumerate()
        .map(|(i, (label, enabled))| MenuItem {
            label: label.clone(),
            shortcut: String::new(),
            enabled: *enabled,
            kind: ItemKind::Entry,
            index: i as i32,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_entries_get_their_position_as_slot() {
        let items = simple_items(&[("A".into(), true), ("B".into(), false)]);
        assert_eq!(items.iter().map(|i| i.index).collect::<Vec<_>>(), [0, 1]);
        assert!(items[0].enabled && !items[1].enabled);
        assert!(items.iter().all(|i| i.kind == ItemKind::Entry));
    }
}
