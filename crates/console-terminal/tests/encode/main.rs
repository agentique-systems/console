//! Tests of the key encoder (`console_terminal::input`, spec §5.5, ADR-105), one module per
//! protocol. Every table names the protocol document section it was taken from.
//!
//! Document shorthands used in the modules:
//! - *ctlseqs*: xterm control sequences,
//!   <https://invisible-island.net/xterm/ctlseqs/ctlseqs.html>.
//! - *modified-keys*: xterm "modified keys" page and its US PC-105 table,
//!   <https://invisible-island.net/xterm/modified-keys.html>,
//!   <https://invisible-island.net/xterm/modified-keys-us-pc105.html>.
//! - *kitty*: kitty keyboard protocol, <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>.
//! - *win32-input-mode*: microsoft/terminal,
//!   `doc/specs/#4999 - Improved keyboard handling in Conpty.md`.
//!
//! Events are the contract's (`console_domain::input`, C-2.0). It carries no shifted character
//! for a key: a Control or Alt combination with Shift on a key that is not a letter has no
//! character to report but the key's own, and the cases that need one are not here (see the
//! work-package report, "Contract change requests").

#![allow(missing_docs)]

mod altgr;
mod backarrow;
mod kitty;
mod legacy;
mod mok;
mod mouse;
mod paste;
mod props;
mod win32;

use console_domain::input::{Key, KeyAction, KeyEvent, Modifiers, NamedKey};
use console_terminal::Modes;
use console_terminal::input::encode_key;

pub const NONE: Modifiers = Modifiers::empty();
pub const S: Modifiers = Modifiers::SHIFT_LEFT;
pub const C: Modifiers = Modifiers::CTRL_LEFT;
pub const A: Modifiers = Modifiers::ALT_LEFT;
pub const M: Modifiers = Modifiers::SUPER_LEFT;
pub const CAPS: Modifiers = Modifiers::CAPS_LOCK;
pub const NUM: Modifiers = Modifiers::NUM_LOCK;
pub const ALTGR: Modifiers = Modifiers::ALT_GRAPH;

pub const ENTER: Key = Key::Named(NamedKey::Enter);
pub const TAB: Key = Key::Named(NamedKey::Tab);
pub const BACKSPACE: Key = Key::Named(NamedKey::Backspace);
pub const ESCAPE: Key = Key::Named(NamedKey::Escape);
pub const SPACE: Key = Key::Char(' ');
pub const INSERT: Key = Key::Named(NamedKey::Insert);
pub const DELETE: Key = Key::Named(NamedKey::Delete);
pub const HOME: Key = Key::Named(NamedKey::Home);
pub const END: Key = Key::Named(NamedKey::End);
pub const PAGE_UP: Key = Key::Named(NamedKey::PageUp);
pub const PAGE_DOWN: Key = Key::Named(NamedKey::PageDown);
pub const UP: Key = Key::Named(NamedKey::Up);
pub const DOWN: Key = Key::Named(NamedKey::Down);
pub const LEFT: Key = Key::Named(NamedKey::Left);
pub const RIGHT: Key = Key::Named(NamedKey::Right);
pub const MENU: Key = Key::Named(NamedKey::Menu);

/// Function key `n`.
pub fn f(n: u8) -> Key {
    Key::Function(n)
}

/// A named key (keypad keys and the rest).
pub fn named(key: NamedKey) -> Key {
    Key::Named(key)
}

/// Keypad digit `n` (0 to 9).
pub fn kp_digit(n: u8) -> Key {
    const DIGITS: [NamedKey; 10] = [
        NamedKey::Keypad0,
        NamedKey::Keypad1,
        NamedKey::Keypad2,
        NamedKey::Keypad3,
        NamedKey::Keypad4,
        NamedKey::Keypad5,
        NamedKey::Keypad6,
        NamedKey::Keypad7,
        NamedKey::Keypad8,
        NamedKey::Keypad9,
    ];
    Key::Named(DIGITS[usize::from(n)])
}

/// The modifiers of the xterm modifier parameter `bits + 1`: Shift 1, Alt 2, Control 4, Super
/// 8.
pub fn from_bits(bits: u32) -> Modifiers {
    [(1, S), (2, A), (4, C), (8, M)]
        .into_iter()
        .filter(|(bit, _)| bits & bit != 0)
        .fold(NONE, |mods, (_, modifier)| mods | modifier)
}

/// The eight Shift/Alt/Control combinations in the order of the modified-keys tables:
/// `----`, `s---`, `-a--`, `sa--`, `--c-`, `s-c-`, `-ac-`, `sac-`. Entry `i` has the xterm
/// modifier parameter `i + 1`.
pub fn sac_combinations() -> [Modifiers; 8] {
    std::array::from_fn(|i| from_bits(i as u32))
}

/// Builders for test events.
pub trait EventExt {
    /// Sets the text the layout produced.
    fn with_text(self, text: &str) -> Self;
    /// Sets press, repeat, or release.
    fn with_kind(self, kind: KeyAction) -> Self;
    /// Sets the physical key (USB HID usage).
    fn with_physical(self, usage: u16) -> Self;
    /// Replaces the modifiers.
    fn with_modifiers(self, modifiers: Modifiers) -> Self;
}

impl EventExt for KeyEvent {
    fn with_text(self, text: &str) -> Self {
        KeyEvent { text: text.into(), ..self }
    }

    fn with_kind(self, kind: KeyAction) -> Self {
        KeyEvent { action: kind, ..self }
    }

    fn with_physical(self, usage: u16) -> Self {
        KeyEvent { physical: Some(usage), ..self }
    }

    fn with_modifiers(self, modifiers: Modifiers) -> Self {
        KeyEvent { modifiers, ..self }
    }
}

/// Encodes one key event. `None` when the encoder reports that the event produces nothing; in
/// that case it must not have written anything.
pub fn key(event: &KeyEvent, modes: &Modes) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if encode_key(event, modes, &mut out) {
        assert!(!out.is_empty(), "encode_key returned true without output for {event:?}");
        Some(out)
    } else {
        assert!(out.is_empty(), "encode_key returned false but wrote {:?}", show(&out));
        None
    }
}

/// A press of the character key `c` with `mods`.
pub fn ch(c: char, mods: Modifiers) -> KeyEvent {
    press(Key::Char(c), mods)
}

/// A press of `key` with `mods`, no text, no physical key.
pub fn press(key: Key, mods: Modifiers) -> KeyEvent {
    KeyEvent {
        key,
        action: KeyAction::Press,
        modifiers: mods,
        text: String::new(),
        physical: None,
        shifted: None,
        windows_vk: None,
    }
}

/// A character key as a layout reports it: `base` without Shift, and the produced text (`base`,
/// or `shifted` with Shift) when neither Control, Alt, nor Super is held.
pub fn layout_key(base: char, shifted: char, mods: Modifiers) -> KeyEvent {
    let event = ch(base, mods);
    let held_other = mods.ctrl() || mods.alt() || mods.contains(M);
    if held_other {
        event
    } else {
        event.with_text(&if mods.shift() { shifted } else { base }.to_string())
    }
}

/// A repeat of `event`.
pub fn repeat(event: KeyEvent) -> KeyEvent {
    event.with_kind(KeyAction::Repeat)
}

/// A release of `event`.
pub fn release(event: KeyEvent) -> KeyEvent {
    event.with_kind(KeyAction::Release)
}

/// Renders bytes for assertion messages: printable ASCII as is, the rest as `\xNN`.
pub fn show(bytes: &[u8]) -> String {
    bytes.iter().flat_map(|b| std::ascii::escape_default(*b)).map(char::from).collect()
}

/// Asserts that `event` encodes to `expected` (`None`: nothing) under `modes`.
#[track_caller]
pub fn check(event: &KeyEvent, modes: &Modes, expected: Option<&[u8]>) {
    let actual = key(event, modes);
    assert_eq!(actual.as_deref().map(show), expected.map(show), "event {event:?}\nmodes {modes:?}");
}

/// Asserts that `event` encodes to the bytes of `expected`.
#[track_caller]
pub fn check_str(event: &KeyEvent, modes: &Modes, expected: &str) {
    check(event, modes, Some(expected.as_bytes()));
}
