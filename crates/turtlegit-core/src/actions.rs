//! Action registry: every user-visible command (F-keys, menu entries, git
//! dialogs) is an [`Action`] registered here under a stable [`ActionId`].
//!
//! CONTRACT (step 0.3, frozen once parallel work starts): feature modules
//! register their actions; the UI looks actions up by key binding or id and
//! never hard-codes behaviour. Toolkit-agnostic: no UI types in here.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// Stable identifier such as `"file.copy"` or `"git.commit"`. Use lowercase,
/// dot-separated names: `<area>.<verb>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ActionId(pub &'static str);

impl fmt::Display for ActionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PaneSide {
    #[default]
    Left,
    Right,
}

impl PaneSide {
    pub fn other(self) -> PaneSide {
        match self {
            PaneSide::Left => PaneSide::Right,
            PaneSide::Right => PaneSide::Left,
        }
    }
}

/// What an action operates on. Built by the UI at the moment of invocation.
#[derive(Debug, Clone, Default)]
pub struct ActionContext {
    pub active_pane: PaneSide,
    /// Directory shown in the active pane.
    pub cwd: PathBuf,
    /// Directory shown in the other pane (copy/move target).
    pub other_cwd: PathBuf,
    /// Item under the cursor, if any.
    pub cursor: Option<PathBuf>,
    /// Marked items. When nothing is marked this is empty; use
    /// [`ActionContext::targets`] to get "marked, else cursor".
    pub marked: Vec<PathBuf>,
}

impl ActionContext {
    /// Items an action should operate on: the marked set, or else the cursor item.
    pub fn targets(&self) -> Vec<PathBuf> {
        if self.marked.is_empty() {
            self.cursor.iter().cloned().collect()
        } else {
            self.marked.clone()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// Function key, 1..=12.
    F(u8),
    /// A printable key, lowercase (e.g. `'l'` for Ctrl+L).
    Char(char),
    Enter,
    Escape,
    Tab,
    Space,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyBinding {
    pub key: Key,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl KeyBinding {
    pub const fn plain(key: Key) -> Self {
        Self {
            key,
            ctrl: false,
            alt: false,
            shift: false,
        }
    }
    pub const fn ctrl(key: Key) -> Self {
        Self {
            key,
            ctrl: true,
            alt: false,
            shift: false,
        }
    }
    pub const fn alt(key: Key) -> Self {
        Self {
            key,
            ctrl: false,
            alt: true,
            shift: false,
        }
    }
    pub const fn shift(key: Key) -> Self {
        Self {
            key,
            ctrl: false,
            alt: false,
            shift: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    /// The user backed out; not an error worth reporting.
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

pub type ActionResult = Result<(), ActionError>;
pub type Handler = Arc<dyn Fn(&ActionContext) -> ActionResult + Send + Sync>;
pub type Predicate = Arc<dyn Fn(&ActionContext) -> bool + Send + Sync>;

/// One registered command.
#[derive(Clone)]
pub struct Action {
    pub id: ActionId,
    /// Menu / button text.
    pub label: String,
    pub shortcut: Option<KeyBinding>,
    enabled: Predicate,
    handler: Handler,
}

impl Action {
    /// New action that is always enabled and has no shortcut.
    pub fn new(
        id: ActionId,
        label: impl Into<String>,
        handler: impl Fn(&ActionContext) -> ActionResult + Send + Sync + 'static,
    ) -> Self {
        Self {
            id,
            label: label.into(),
            shortcut: None,
            enabled: Arc::new(|_| true),
            handler: Arc::new(handler),
        }
    }

    pub fn with_shortcut(mut self, shortcut: KeyBinding) -> Self {
        self.shortcut = Some(shortcut);
        self
    }

    pub fn enabled_when(
        mut self,
        pred: impl Fn(&ActionContext) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.enabled = Arc::new(pred);
        self
    }

    pub fn is_enabled(&self, ctx: &ActionContext) -> bool {
        (self.enabled)(ctx)
    }
}

impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Action")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("shortcut", &self.shortcut)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RegistryError {
    #[error("action id `{0}` is already registered")]
    DuplicateId(ActionId),
    #[error("shortcut {shortcut:?} is already bound to `{existing}`")]
    DuplicateShortcut {
        shortcut: KeyBinding,
        existing: ActionId,
    },
    #[error("unknown action `{0}`")]
    Unknown(ActionId),
    #[error("action `{0}` is disabled in this context")]
    Disabled(ActionId),
}

/// Holds all actions, in registration order.
#[derive(Default)]
pub struct ActionRegistry {
    actions: Vec<Action>,
    by_id: HashMap<ActionId, usize>,
    by_key: HashMap<KeyBinding, usize>,
}

impl ActionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fails on a duplicate id or a shortcut already in use; nothing is added then.
    pub fn register(&mut self, action: Action) -> Result<(), RegistryError> {
        if self.by_id.contains_key(&action.id) {
            return Err(RegistryError::DuplicateId(action.id));
        }
        if let Some(sc) = action.shortcut {
            if let Some(&i) = self.by_key.get(&sc) {
                return Err(RegistryError::DuplicateShortcut {
                    shortcut: sc,
                    existing: self.actions[i].id,
                });
            }
        }
        let idx = self.actions.len();
        self.by_id.insert(action.id, idx);
        if let Some(sc) = action.shortcut {
            self.by_key.insert(sc, idx);
        }
        self.actions.push(action);
        Ok(())
    }

    pub fn get(&self, id: ActionId) -> Option<&Action> {
        self.by_id.get(&id).map(|&i| &self.actions[i])
    }

    pub fn find_by_key(&self, key: &KeyBinding) -> Option<&Action> {
        self.by_key.get(key).map(|&i| &self.actions[i])
    }

    /// All actions in registration order.
    pub fn iter(&self) -> impl Iterator<Item = &Action> {
        self.actions.iter()
    }

    /// `false` for unknown ids.
    pub fn is_enabled(&self, id: ActionId, ctx: &ActionContext) -> bool {
        self.get(id).is_some_and(|a| a.is_enabled(ctx))
    }

    /// Run an action's handler if it exists and is enabled in `ctx`.
    pub fn invoke(&self, id: ActionId, ctx: &ActionContext) -> Result<ActionResult, RegistryError> {
        let action = self.get(id).ok_or(RegistryError::Unknown(id))?;
        if !action.is_enabled(ctx) {
            return Err(RegistryError::Disabled(id));
        }
        Ok((action.handler)(ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const A: ActionId = ActionId("test.a");
    const B: ActionId = ActionId("test.b");

    fn ok_action(id: ActionId) -> Action {
        Action::new(id, "x", |_| Ok(()))
    }

    #[test]
    fn register_and_lookup() {
        let mut r = ActionRegistry::new();
        r.register(ok_action(A).with_shortcut(KeyBinding::plain(Key::F(5))))
            .unwrap();
        assert_eq!(r.get(A).unwrap().id, A);
        assert_eq!(r.find_by_key(&KeyBinding::plain(Key::F(5))).unwrap().id, A);
        assert!(r.find_by_key(&KeyBinding::ctrl(Key::F(5))).is_none());
        assert!(r.get(B).is_none());
    }

    #[test]
    fn duplicate_id_and_shortcut_rejected_without_side_effects() {
        let mut r = ActionRegistry::new();
        let f5 = KeyBinding::plain(Key::F(5));
        r.register(ok_action(A).with_shortcut(f5)).unwrap();
        assert_eq!(r.register(ok_action(A)), Err(RegistryError::DuplicateId(A)));
        assert_eq!(
            r.register(ok_action(B).with_shortcut(f5)),
            Err(RegistryError::DuplicateShortcut {
                shortcut: f5,
                existing: A
            })
        );
        assert!(r.get(B).is_none());
        assert_eq!(r.iter().count(), 1);
    }

    #[test]
    fn invoke_respects_enabled_predicate_and_runs_handler() {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = Arc::clone(&hits);
        let mut r = ActionRegistry::new();
        r.register(
            Action::new(A, "copy", move |_| {
                h.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .enabled_when(|c| c.cursor.is_some()),
        )
        .unwrap();

        let none = ActionContext::default();
        assert!(!r.is_enabled(A, &none));
        assert_eq!(r.invoke(A, &none).unwrap_err(), RegistryError::Disabled(A));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let some = ActionContext {
            cursor: Some("/tmp/x".into()),
            ..Default::default()
        };
        assert!(r.invoke(A, &some).unwrap().is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(r.invoke(B, &some).unwrap_err(), RegistryError::Unknown(B));
    }

    #[test]
    fn handler_error_is_returned_not_swallowed() {
        let mut r = ActionRegistry::new();
        r.register(Action::new(A, "x", |_| {
            Err(ActionError::Failed("boom".into()))
        }))
        .unwrap();
        let res = r.invoke(A, &ActionContext::default()).unwrap();
        assert!(matches!(res, Err(ActionError::Failed(m)) if m == "boom"));
    }

    #[test]
    fn iteration_is_in_registration_order() {
        let mut r = ActionRegistry::new();
        r.register(ok_action(B)).unwrap();
        r.register(ok_action(A)).unwrap();
        let ids: Vec<_> = r.iter().map(|a| a.id).collect();
        assert_eq!(ids, vec![B, A]);
    }

    #[test]
    fn targets_prefers_marked_then_cursor() {
        let mut c = ActionContext {
            cursor: Some("/a".into()),
            ..Default::default()
        };
        assert_eq!(c.targets(), vec![PathBuf::from("/a")]);
        c.marked = vec!["/b".into(), "/c".into()];
        assert_eq!(c.targets(), vec![PathBuf::from("/b"), PathBuf::from("/c")]);
        assert!(ActionContext::default().targets().is_empty());
    }

    #[test]
    fn pane_side_other() {
        assert_eq!(PaneSide::Left.other(), PaneSide::Right);
        assert_eq!(PaneSide::Right.other(), PaneSide::Left);
    }
}
