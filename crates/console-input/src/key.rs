//! `encode_key`: mode precedence and the platform rules shared by every keyboard mode
//! (spec §7.4 routing step 4 and "Platform-specific input requirements").

use crate::event::{AltSide, Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers};
use crate::modes::{OptionAsMeta, TerminalModes, kitty_flags};
use crate::{kitty, legacy, mok, win32};

/// Appends the bytes for `event` to `out` and returns true, or returns false and leaves `out`
/// untouched when the event produces nothing in the current modes (spec §7.4 routing step 4).
///
/// # Mode precedence
///
/// 1. **win32-input-mode** ([`TerminalModes::win32_input`]), only when the event carries
///    [`KeyEvent::win32`] data: every press, repeat, and release is one
///    `CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _` record built from that data alone. An event without
///    `win32` data falls through.
/// 2. **Kitty keyboard protocol**, when [`TerminalModes::kitty_flags`] has the disambiguate or
///    report-all-keys flag. With only the other flags set, keys keep the encoding of step 3 or
///    4, and the event-type flag adds repeat and release reports to the keys that have a CSI
///    form (cursor, editing, and function keys).
/// 3. **modifyOtherKeys** level 1 or 2, for the keys xterm calls "other" keys.
/// 4. **Legacy** xterm PC-style encoding.
///
/// # AltGr and Option (spec §7.4)
///
/// An event flagged [`KeyEvent::alt_gr`] that carries text sends that text and never encodes
/// Control or Alt. In every mode except kitty report-all-keys the text is written as plain
/// UTF-8 (also under win32-input-mode: no record is written, and the release writes nothing).
/// Report-all-keys forbids plain text, so there the key is reported without the Control and Alt
/// bits and the text travels in the associated-text field when that flag is set. A real
/// Control+Alt combination (`alt_gr == false`) keeps its modifiers.
///
/// On macOS an Option key that [`OptionAsMeta`] does not make Meta composes: its text is sent
/// the same way and Alt is not encoded. If such a key press produced no text and neither
/// Control nor Super is held (a dead key waiting for its base letter), nothing is sent.
///
/// # Output
///
/// The appended bytes are always valid UTF-8: ASCII control sequences and the event's text.
pub fn encode_key(event: &KeyEvent, modes: &TerminalModes, out: &mut Vec<u8>) -> bool {
    let resolved = Resolved::new(event, modes);
    let all_keys = modes.kitty_flags & kitty_flags::REPORT_ALL_KEYS != 0;
    let win32_record = if modes.win32_input { event.win32.as_ref() } else { None };

    if let Some(text) = resolved.as_ref().and_then(|r| r.composed_text)
        && (win32_record.is_some() || !all_keys)
    {
        if event.kind == KeyEventKind::Release {
            return false;
        }
        out.extend_from_slice(text.as_bytes());
        return true;
    }
    if let Some(record) = win32_record {
        // The record describes the key completely; `key` and `modifiers` are not consulted.
        win32::encode(event.kind, record, out);
        return true;
    }
    let Some(resolved) = resolved else {
        return false;
    };
    if let Some(done) = kitty::encode(&resolved, modes, out) {
        return done;
    }
    if resolved.kind == KeyEventKind::Release {
        return false;
    }
    if modes.modify_other_keys >= 1 && mok::encode(&resolved, modes.modify_other_keys, out) {
        return true;
    }
    legacy::encode(&resolved, modes, out)
}

/// A key event after the platform rules: key normalised, AltGr and composing Option removed
/// from the modifiers, and text kept only where it can be trusted.
pub(crate) struct Resolved<'a> {
    /// The key: never `Char(' ')`, never an upper-case or control `Char`.
    pub key: Key,
    /// Press, repeat, or release.
    pub kind: KeyEventKind,
    /// The modifiers to encode.
    pub mods: Modifiers,
    /// The layout's text. `Some` only when it has no control character and neither Control,
    /// Alt, nor Super remains in `mods`.
    pub text: Option<&'a str>,
    /// `text`, when AltGr or a composing Option key produced it: the event is that text and
    /// nothing else.
    pub composed_text: Option<&'a str>,
    /// The key's character with Shift, if the caller knows it.
    pub shifted_key: Option<char>,
    /// The key's character in the PC-101 US layout, if the caller knows it.
    pub base_layout_key: Option<char>,
}

impl<'a> Resolved<'a> {
    fn new(event: &'a KeyEvent, modes: &TerminalModes) -> Option<Self> {
        let key = match event.key {
            Key::Char(' ') => Key::Space,
            Key::Char(c) if is_control(c) => return None,
            Key::Char(c) => Key::Char(lower1(c)),
            other => other,
        };
        let mut text =
            event.text.as_deref().filter(|t| !t.is_empty() && !t.chars().any(is_control));
        let mut mods = event.modifiers;
        let mut composed = false;

        if event.alt_gr && text.is_some() {
            mods.ctrl = false;
            mods.alt = false;
            composed = true;
        } else if mods.alt && is_text_key(key) && !alt_is_meta(event.alt_side, modes.option_as_meta)
        {
            mods.alt = false;
            if text.is_some() {
                composed = true;
            } else if !mods.ctrl && !mods.meta {
                // A composing Option press without text is a dead key or a pending
                // composition: the composed character arrives with a later event.
                return None;
            }
        }
        if mods.ctrl || mods.alt || mods.meta {
            text = None;
        }
        Some(Self {
            key,
            kind: event.kind,
            mods,
            text,
            composed_text: if composed { text } else { None },
            shifted_key: event.shifted_key.filter(|c| !is_control(*c)),
            base_layout_key: event.base_layout_key.filter(|c| !is_control(*c)),
        })
    }

    /// The character the character key `c` produces under the effective Shift and Caps Lock
    /// state: the layout's text when it is a single character, otherwise derived from
    /// `shifted_key` and case mapping.
    pub fn produced(&self, c: char) -> char {
        if let Some(ch) = self.text.and_then(single_char) {
            return ch;
        }
        let base = if self.mods.shift { self.shifted_key.unwrap_or_else(|| upper1(c)) } else { c };
        if self.mods.caps_lock && base.is_alphabetic() {
            if self.mods.shift { lower1(base) } else { upper1(base) }
        } else {
            base
        }
    }
}

/// True when the held Alt/Option key acts as Meta under the per-side setting.
fn alt_is_meta(side: AltSide, setting: OptionAsMeta) -> bool {
    match setting {
        OptionAsMeta::Both => true,
        OptionAsMeta::None => false,
        OptionAsMeta::Left => !matches!(side, AltSide::Right),
        OptionAsMeta::Right => !matches!(side, AltSide::Left),
    }
}

/// Keys that produce text on their own: character keys, Space, and the keypad's character
/// keys.
pub(crate) fn is_text_key(key: Key) -> bool {
    match key {
        Key::Char(_) | Key::Space => true,
        Key::Keypad(k) => keypad_char(k).is_some(),
        _ => false,
    }
}

/// The character a keypad key types in numeric mode, or `None` for its navigation keys and
/// Enter (xterm ctlseqs, "PC-Style Function Keys", keypad table, column "Numeric").
pub(crate) fn keypad_char(key: KeypadKey) -> Option<char> {
    Some(match key {
        KeypadKey::Digit(n @ 0..=9) => char::from(b'0' + n),
        KeypadKey::Decimal => '.',
        KeypadKey::Divide => '/',
        KeypadKey::Multiply => '*',
        KeypadKey::Subtract => '-',
        KeypadKey::Add => '+',
        KeypadKey::Equal => '=',
        KeypadKey::Separator => ',',
        _ => return None,
    })
}

/// C0 controls, DEL, and C1 controls.
pub(crate) fn is_control(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// The only character of `s`, if it has exactly one.
pub(crate) fn single_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// Lower-case form of `c` when it is a single character, otherwise `c`.
pub(crate) fn lower1(c: char) -> char {
    let mut mapped = c.to_lowercase();
    match (mapped.next(), mapped.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// Upper-case form of `c` when it is a single character, otherwise `c`.
pub(crate) fn upper1(c: char) -> char {
    let mut mapped = c.to_uppercase();
    match (mapped.next(), mapped.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

/// Appends `c` as UTF-8.
pub(crate) fn push_char(out: &mut Vec<u8>, c: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

/// Appends `n` in decimal.
pub(crate) fn push_num(out: &mut Vec<u8>, n: u32) {
    let mut digits = [0u8; 10];
    let mut i = digits.len();
    let mut rest = n;
    loop {
        i -= 1;
        // `rest % 10` is below 10, so the cast cannot truncate.
        digits[i] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[i..]);
}
