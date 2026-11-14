//! Integration tests for `console-input` (work package M1-02), one module per test group of
//! the brief. Every table names the protocol document section it was taken from.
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

#![allow(missing_docs)]

mod altgr;
mod kitty;
mod legacy;
mod mok;
mod mouse;
mod option;
mod paste;
mod props;
mod win32;

use console_input::{Key, KeyEvent, Modifiers, TerminalModes, encode_key};

pub const NONE: Modifiers = Modifiers::NONE;
pub const S: Modifiers = Modifiers::SHIFT;
pub const C: Modifiers = Modifiers::CTRL;
pub const A: Modifiers = Modifiers::ALT;
pub const M: Modifiers = Modifiers::META;

/// The eight Shift/Alt/Control combinations in the order of the modified-keys tables:
/// `----`, `s---`, `-a--`, `sa--`, `--c-`, `s-c-`, `-ac-`, `sac-`. Entry `i` has the xterm
/// modifier parameter `i + 1`.
pub fn sac_combinations() -> [Modifiers; 8] {
    std::array::from_fn(|i| Modifiers {
        shift: i & 1 != 0,
        alt: i & 2 != 0,
        ctrl: i & 4 != 0,
        ..Modifiers::NONE
    })
}

/// Encodes one key event. `None` when the encoder reports that the event produces nothing; in
/// that case it must not have written anything.
pub fn key(event: &KeyEvent, modes: &TerminalModes) -> Option<Vec<u8>> {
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
    KeyEvent::new(Key::Char(c)).with_modifiers(mods)
}

/// A press of `key` with `mods`.
pub fn press(key: Key, mods: Modifiers) -> KeyEvent {
    KeyEvent::new(key).with_modifiers(mods)
}

/// A character key as a layout reports it: `base` without Shift, `shifted` with Shift, and the
/// produced text attached when neither Control nor Alt is held.
pub fn layout_key(base: char, shifted: char, mods: Modifiers) -> KeyEvent {
    let mut event = ch(base, mods);
    event.shifted_key = Some(shifted);
    if !mods.ctrl && !mods.alt && !mods.meta {
        event.text = Some(if mods.shift { shifted } else { base }.to_string());
    }
    event
}

/// Renders bytes for assertion messages: printable ASCII as is, the rest as `\xNN`.
pub fn show(bytes: &[u8]) -> String {
    bytes.iter().flat_map(|b| std::ascii::escape_default(*b)).map(char::from).collect()
}

/// Asserts that `event` encodes to `expected` (`None`: nothing) under `modes`.
#[track_caller]
pub fn check(event: &KeyEvent, modes: &TerminalModes, expected: Option<&[u8]>) {
    let actual = key(event, modes);
    assert_eq!(actual.as_deref().map(show), expected.map(show), "event {event:?}\nmodes {modes:?}");
}

/// Asserts that `event` encodes to the bytes of `expected`.
#[track_caller]
pub fn check_str(event: &KeyEvent, modes: &TerminalModes, expected: &str) {
    check(event, modes, Some(expected.as_bytes()));
}
