//! Legacy xterm key encoding, with application cursor and keypad modes (spec §5.5).
//!
//! Sources: xterm ctlseqs "PC-Style Function Keys" (cursor, editing, keypad, and function keys
//! and the modifier parameter), "VT220-Style Function Keys" (application keypad finals and
//! F13 to F20), "Alt and Meta Keys" (ESC prefix); xterm "modified-keys" tables, column "Mode 0"
//! (Control combinations); kitty keyboard protocol "Legacy key event encoding" (the C0 table for
//! Enter, Escape, Backspace, Tab, and Space, and the Control mapping of the digit keys).

use super::key::{Key, KeypadKey, Mods, Resolved, keypad_char, push_char, push_num};
use crate::screen::Modes;

/// ESC.
pub(crate) const ESC: u8 = 0x1b;

/// When a letter-final key uses the `SS3` introducer instead of `CSI`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ss3 {
    /// Never (kitty protocol forms).
    Never,
    /// Unmodified, in application cursor mode (cursor keys, Home, End, keypad Begin).
    AppCursor,
    /// Unmodified, always (F1 to F4).
    Always,
}

/// The CSI form of a cursor, editing, or function key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// `CSI number ~`, with modifiers `CSI number ; modifier ~`.
    Tilde(u32),
    /// `CSI final` or `SS3 final`, with modifiers `CSI 1 ; modifier final`.
    Letter(u8, Ss3),
}

/// `CSI number ~` numbers of F5 to F20 (xterm ctlseqs, "PC-Style Function Keys" for F5 to F12
/// and "VT220-Style Function Keys" for F13 to F20).
const F5_TO_F20: [u32; 16] = [15, 17, 18, 19, 20, 21, 23, 24, 25, 26, 28, 29, 31, 32, 33, 34];

/// The legacy form of `key`, or `None` when the key is not a cursor, editing, or function key.
/// Keypad navigation keys are "reported as their equivalent non-keypad keys" (kitty keyboard
/// protocol, "Legacy functional keys"; xterm ctlseqs keypad table).
pub(crate) fn functional_form(key: Key) -> Option<Form> {
    use KeypadKey as Kp;
    Some(match key {
        Key::Up | Key::Keypad(Kp::Up) => Form::Letter(b'A', Ss3::AppCursor),
        Key::Down | Key::Keypad(Kp::Down) => Form::Letter(b'B', Ss3::AppCursor),
        Key::Right | Key::Keypad(Kp::Right) => Form::Letter(b'C', Ss3::AppCursor),
        Key::Left | Key::Keypad(Kp::Left) => Form::Letter(b'D', Ss3::AppCursor),
        Key::Home | Key::Keypad(Kp::Home) => Form::Letter(b'H', Ss3::AppCursor),
        Key::End | Key::Keypad(Kp::End) => Form::Letter(b'F', Ss3::AppCursor),
        Key::Keypad(Kp::Begin) => Form::Letter(b'E', Ss3::AppCursor),
        Key::Insert | Key::Keypad(Kp::Insert) => Form::Tilde(2),
        Key::Delete | Key::Keypad(Kp::Delete) => Form::Tilde(3),
        Key::PageUp | Key::Keypad(Kp::PageUp) => Form::Tilde(5),
        Key::PageDown | Key::Keypad(Kp::PageDown) => Form::Tilde(6),
        Key::F(1) => Form::Letter(b'P', Ss3::Always),
        Key::F(2) => Form::Letter(b'Q', Ss3::Always),
        Key::F(3) => Form::Letter(b'R', Ss3::Always),
        Key::F(4) => Form::Letter(b'S', Ss3::Always),
        Key::F(n @ 5..=20) => Form::Tilde(F5_TO_F20[usize::from(n - 5)]),
        // kitty keyboard protocol, "Legacy functional keys": MENU is `CSI 29 ~` (terminfo kf16).
        Key::Menu => Form::Tilde(29),
        _ => return None,
    })
}

/// Writes a cursor, editing, or function key. `modifier` is the modifier parameter (1 means
/// none) and `event_type` the kitty event type (1 press, 2 repeat, 3 release); both are omitted
/// when 1.
pub(crate) fn write_functional(
    form: Form,
    modifier: u32,
    event_type: u32,
    app_cursor: bool,
    out: &mut Vec<u8>,
) {
    let plain = modifier == 1 && event_type == 1;
    match form {
        Form::Tilde(number) => {
            out.extend_from_slice(&[ESC, b'[']);
            push_num(out, number);
            if !plain {
                out.push(b';');
                push_modifier(out, modifier, event_type);
            }
            out.push(b'~');
        }
        Form::Letter(fin, ss3) => {
            if plain {
                let use_ss3 = match ss3 {
                    Ss3::Never => false,
                    Ss3::AppCursor => app_cursor,
                    Ss3::Always => true,
                };
                out.extend_from_slice(&[ESC, if use_ss3 { b'O' } else { b'[' }, fin]);
            } else {
                out.extend_from_slice(&[ESC, b'[', b'1', b';']);
                push_modifier(out, modifier, event_type);
                out.push(fin);
            }
        }
    }
}

/// Writes `modifier` or `modifier:event_type`.
pub(crate) fn push_modifier(out: &mut Vec<u8>, modifier: u32, event_type: u32) {
    push_num(out, modifier);
    if event_type != 1 {
        out.push(b':');
        push_num(out, event_type);
    }
}

/// Encodes a press or repeat in legacy mode. Returns false, writing nothing, for keys without
/// a legacy encoding and for character keys combined with Super.
pub(crate) fn encode(r: &Resolved<'_>, modes: &Modes, out: &mut Vec<u8>) -> bool {
    let m = r.mods;
    if let Some(form) = functional_form(r.key) {
        write_functional(form, m.xterm_param(), 1, modes.app_cursor, out);
        return true;
    }
    match r.key {
        Key::Char(c) => text_key(r, c, out),
        Key::Space => match r.text {
            Some(text) => c0_key(m, text.as_bytes(), out),
            None => c0_key(m, if m.ctrl { b"\0" } else { b" " }, out),
        },
        Key::Enter => c0_key(m, b"\r", out),
        Key::Escape => c0_key(m, &[ESC], out),
        Key::Backspace => c0_key(m, &[backspace_byte(modes, m.ctrl)], out),
        Key::Tab => c0_key(m, if m.shift { b"\x1b[Z" } else { b"\t" }, out),
        Key::Keypad(k) => keypad(r, k, modes, out),
        _ => false,
    }
}

/// The byte of Backspace in legacy encoding: DEL, or BS when the program set the backarrow key
/// mode (DECBKM, DECSET 67); Control swaps the two (xterm "Backarrow key", ctlseqs DECBKM).
pub(crate) fn backspace_byte(modes: &Modes, ctrl: bool) -> u8 {
    if modes.backarrow_sends_bs != ctrl { 0x08 } else { 0x7f }
}

/// Enter, Escape, Backspace, Tab, Space: the bytes of the kitty protocol's legacy "C0 controls"
/// table, with an ESC prefix for Alt. Nothing with Super, which has no legacy encoding.
fn c0_key(m: Mods, bytes: &[u8], out: &mut Vec<u8>) -> bool {
    if m.meta {
        return false;
    }
    if m.alt {
        out.push(ESC);
    }
    out.extend_from_slice(bytes);
    true
}

/// A character key: the layout's text; with Control the C0 mapping; with Alt an ESC prefix.
fn text_key(r: &Resolved<'_>, c: char, out: &mut Vec<u8>) -> bool {
    let m = r.mods;
    if m.meta {
        return false;
    }
    if let Some(text) = r.text {
        // `Resolved` keeps text only when neither Control nor Alt is held.
        out.extend_from_slice(text.as_bytes());
        return true;
    }
    let produced = r.produced(c);
    if m.alt {
        out.push(ESC);
    }
    match ctrl_c0(produced, true) {
        Some(byte) if m.ctrl => out.push(byte),
        _ => push_char(out, produced),
    }
    true
}

/// The byte Control turns `c` into, or `None` when Control leaves the key unchanged.
///
/// The mapping is the one the X11 library applies and xterm's "modified-keys" tables show in
/// column "Mode 0": Space and `@` to `~` are masked with 0x1f, `2` is NUL, `3` to `7` are 0x1b
/// to 0x1f, `8` is DEL, and `/` is 0x1f. The kitty protocol's "Legacy ctrl mapping of ASCII
/// keys" lists the same values. `?` to DEL is xterm's own addition; it applies in legacy mode
/// (`with_question`) but not under modifyOtherKeys, where the table shows an escape sequence.
pub(crate) fn ctrl_c0(c: char, with_question: bool) -> Option<u8> {
    Some(match c {
        ' ' | '2' => 0x00,
        // The pattern limits `c` to ASCII, so the cast cannot truncate.
        '@'..='~' => (c as u8) & 0x1f,
        '3'..='7' => 0x1b + (c as u8 - b'3'),
        '8' => 0x7f,
        '/' => 0x1f,
        '?' if with_question => 0x7f,
        _ => return None,
    })
}

/// Keypad keys other than the navigation keys, which [`functional_form`] covers.
///
/// Application mode (DECKPAM) uses the finals of xterm ctlseqs "VT220-Style Function Keys".
/// "Use the NumLock key to override the application mode" ("PC-Style Function Keys"): with Num
/// Lock engaged the keys stay numeric. A keypad key with Shift, Control, Alt, or Super is
/// encoded as the equivalent main-block key.
fn keypad(r: &Resolved<'_>, key: KeypadKey, modes: &Modes, out: &mut Vec<u8>) -> bool {
    let m = r.mods;
    if modes.app_keypad && !m.num_lock && !m.any_held() {
        let fin = match key {
            KeypadKey::Digit(n @ 0..=9) => Some(b'p' + n),
            KeypadKey::Decimal => Some(b'n'),
            KeypadKey::Divide => Some(b'o'),
            KeypadKey::Multiply => Some(b'j'),
            KeypadKey::Subtract => Some(b'm'),
            KeypadKey::Add => Some(b'k'),
            KeypadKey::Enter => Some(b'M'),
            KeypadKey::Equal => Some(b'X'),
            KeypadKey::Separator => Some(b'l'),
            _ => None,
        };
        if let Some(fin) = fin {
            out.extend_from_slice(&[ESC, b'O', fin]);
            return true;
        }
    }
    match (key, keypad_char(key)) {
        (KeypadKey::Enter, _) => c0_key(m, b"\r", out),
        (_, Some(c)) => text_key(r, c, out),
        _ => false,
    }
}
