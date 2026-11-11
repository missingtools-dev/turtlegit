//! Translate Slint key text (private-use code points for special keys) into
//! the toolkit-agnostic [`KeyBinding`] used by the action registry.

use turtlegit_core::actions::{Key, KeyBinding};

/// Slint's `Key.Backtab` (Shift+Tab).
pub const BACKTAB: &str = "\u{0019}";

/// Map the text of a Slint key event plus modifiers to a [`KeyBinding`].
/// Returns `None` for keys the registry has no name for (and for empty text,
/// e.g. a bare modifier press).
pub fn binding_from_text(text: &str, ctrl: bool, alt: bool, shift: bool) -> Option<KeyBinding> {
    let mut chars = text.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let key = match c {
        '\u{F704}'..='\u{F70F}' => Key::F((c as u32 - 0xF704) as u8 + 1),
        '\u{F700}' => Key::Up,
        '\u{F701}' => Key::Down,
        '\u{F702}' => Key::Left,
        '\u{F703}' => Key::Right,
        '\u{F727}' => Key::Insert,
        '\u{F729}' => Key::Home,
        '\u{F72B}' => Key::End,
        '\u{F72C}' => Key::PageUp,
        '\u{F72D}' => Key::PageDown,
        '\u{7f}' => Key::Delete,
        '\n' => Key::Enter,
        '\u{1b}' => Key::Escape,
        '\t' => Key::Tab,
        '\u{8}' => Key::Backspace,
        ' ' => Key::Space,
        c if c.is_control() || ('\u{F700}'..='\u{F8FF}').contains(&c) => return None,
        c => Key::Char(c.to_lowercase().next().unwrap_or(c)),
    };
    Some(KeyBinding {
        key,
        ctrl,
        alt,
        shift,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_keys() {
        assert_eq!(
            binding_from_text("\u{F708}", false, false, false),
            Some(KeyBinding::plain(Key::F(5)))
        );
        assert_eq!(
            binding_from_text("\u{F70F}", false, false, true),
            Some(KeyBinding::shift(Key::F(12)))
        );
        assert_eq!(
            binding_from_text("\u{F704}", true, false, false),
            Some(KeyBinding::ctrl(Key::F(1)))
        );
    }

    #[test]
    fn arrows_and_specials() {
        assert_eq!(
            binding_from_text("\u{F702}", false, true, false),
            Some(KeyBinding::alt(Key::Left))
        );
        assert_eq!(
            binding_from_text("\u{7f}", false, false, true),
            Some(KeyBinding::shift(Key::Delete))
        );
        assert_eq!(
            binding_from_text("\n", false, true, false),
            Some(KeyBinding::alt(Key::Enter))
        );
        assert_eq!(
            binding_from_text("\n", true, false, false),
            Some(KeyBinding::ctrl(Key::Enter))
        );
    }

    #[test]
    fn letters_are_lowercased() {
        assert_eq!(
            binding_from_text("L", true, false, true),
            Some(KeyBinding {
                key: Key::Char('l'),
                ctrl: true,
                alt: false,
                shift: true
            })
        );
        assert_eq!(
            binding_from_text("h", true, false, false),
            Some(KeyBinding::ctrl(Key::Char('h')))
        );
    }

    #[test]
    fn unmappable_keys() {
        assert_eq!(binding_from_text("", false, false, false), None);
        assert_eq!(binding_from_text("ab", false, false, false), None);
        assert_eq!(binding_from_text("\u{11}", true, false, false), None); // Control itself
        assert_eq!(binding_from_text("\u{F750}", false, false, false), None);
    }
}
