//! The kitty keyboard protocol (spec §5.5, P1; §15.2).
//!
//! Written from the protocol specification, <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>:
//! "Key codes", "Modifiers", "Event types", "Text as code points", "Progressive enhancement"
//! (one subsection per flag), "Legacy key event encoding", and "Functional key definitions"
//! (the key numbers below).

use console_domain::input::{KeyAction, Modifiers, NamedKey};

use super::key::{Key, KeypadKey, Mods, Resolved, keypad_char, push_char, push_num};
use super::key::{single_char, upper1};
use super::kitty_flags::{
    DISAMBIGUATE, REPORT_ALL_KEYS, REPORT_ALTERNATE_KEYS, REPORT_EVENT_TYPES, REPORT_TEXT,
};
use super::legacy::{self, ESC, Form, Ss3};
use crate::screen::Modes;

/// How the protocol treats a key once disambiguate or report-all-keys is set.
enum Class {
    /// A key that produces text. `code` is its key number; `fallback` the character it types
    /// when the event carries no text.
    Text { code: u32, fallback: char, alternates: bool },
    /// Enter, Tab, Backspace: legacy bytes when unmodified, unless all keys are reported.
    LegacyC0 { code: u32, legacy: u8 },
    /// A key with a `CSI number ~` or `CSI 1 letter` form.
    Functional(Form),
    /// A key with only a `CSI number u` form.
    Named(u32),
    /// A lock key (Caps Lock, Num Lock) or a modifier key: reported only when all keys are
    /// reported ("Report all keys as escape codes": "events for pressing modifier keys are
    /// reported").
    Lock(u32),
}

/// "Functional key definitions": the first keypad number (`KP_0`).
const KP_0: u32 = 57399;
/// "Functional key definitions": `F13`; F14 to F35 follow consecutively.
const F13: u32 = 57376;

fn classify(key: Key) -> Option<Class> {
    use KeypadKey as Kp;
    let letter = |fin| Class::Functional(Form::Letter(fin, Ss3::Never));
    Some(match key {
        Key::Char(c) => Class::Text { code: u32::from(c), fallback: c, alternates: true },
        Key::Space => Class::Text { code: 32, fallback: ' ', alternates: false },
        Key::Enter => Class::LegacyC0 { code: 13, legacy: b'\r' },
        Key::Tab => Class::LegacyC0 { code: 9, legacy: b'\t' },
        Key::Backspace => Class::LegacyC0 { code: 127, legacy: 0x7f },
        Key::Escape => Class::Named(27),
        Key::Insert => Class::Functional(Form::Tilde(2)),
        Key::Delete => Class::Functional(Form::Tilde(3)),
        Key::PageUp => Class::Functional(Form::Tilde(5)),
        Key::PageDown => Class::Functional(Form::Tilde(6)),
        Key::Up => letter(b'A'),
        Key::Down => letter(b'B'),
        Key::Right => letter(b'C'),
        Key::Left => letter(b'D'),
        Key::Home => letter(b'H'),
        Key::End => letter(b'F'),
        Key::F(1) => letter(b'P'),
        Key::F(2) => letter(b'Q'),
        // "CSI R conflicts with the Cursor Position Report, so it was removed": F3 is `13 ~`.
        Key::F(3) => Class::Functional(Form::Tilde(13)),
        Key::F(4) => letter(b'S'),
        Key::F(n @ 5..=12) => {
            Class::Functional(Form::Tilde([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]))
        }
        Key::F(n @ 13..=35) => Class::Named(F13 + u32::from(n - 13)),
        Key::F(_) => return None,
        Key::Keypad(k) => match k {
            Kp::Digit(n @ 0..=9) => keypad_text(KP_0 + u32::from(n), k)?,
            Kp::Digit(_) => return None,
            Kp::Decimal => keypad_text(57409, k)?,
            Kp::Divide => keypad_text(57410, k)?,
            Kp::Multiply => keypad_text(57411, k)?,
            Kp::Subtract => keypad_text(57412, k)?,
            Kp::Add => keypad_text(57413, k)?,
            Kp::Enter => Class::Named(57414),
            Kp::Equal => keypad_text(57415, k)?,
            Kp::Separator => keypad_text(57416, k)?,
            Kp::Left => Class::Named(57417),
            Kp::Right => Class::Named(57418),
            Kp::Up => Class::Named(57419),
            Kp::Down => Class::Named(57420),
            Kp::PageUp => Class::Named(57421),
            Kp::PageDown => Class::Named(57422),
            Kp::Home => Class::Named(57423),
            Kp::End => Class::Named(57424),
            Kp::Insert => Class::Named(57425),
            Kp::Delete => Class::Named(57426),
            // "KP_BEGIN: 1 E or 57427 ~": the first form, as for the other keys with two.
            Kp::Begin => letter(b'E'),
        },
        Key::CapsLock => Class::Lock(57358),
        Key::ScrollLock => Class::Named(57359),
        Key::NumLock => Class::Lock(57360),
        Key::PrintScreen => Class::Named(57361),
        Key::Pause => Class::Named(57362),
        Key::Menu => Class::Named(57363),
        Key::Modifier(side) => Class::Lock(modifier_code(side)?),
        Key::Media(media) => Class::Named(media_code(media)?),
    })
}

/// "Functional key definitions": `LEFT_SHIFT` to `RIGHT_SUPER`.
fn modifier_code(side: Modifiers) -> Option<u32> {
    Some(match side {
        Modifiers::SHIFT_LEFT => 57441,
        Modifiers::CTRL_LEFT => 57442,
        Modifiers::ALT_LEFT => 57443,
        Modifiers::SUPER_LEFT => 57444,
        Modifiers::SHIFT_RIGHT => 57447,
        Modifiers::CTRL_RIGHT => 57448,
        Modifiers::ALT_RIGHT => 57449,
        Modifiers::SUPER_RIGHT => 57450,
        _ => return None,
    })
}

/// "Functional key definitions": `MEDIA_PLAY` to `MUTE_VOLUME`.
fn media_code(key: NamedKey) -> Option<u32> {
    Some(match key {
        NamedKey::MediaPlay => 57428,
        NamedKey::MediaPause => 57429,
        NamedKey::MediaPlayPause => 57430,
        NamedKey::MediaReverse => 57431,
        NamedKey::MediaStop => 57432,
        NamedKey::MediaFastForward => 57433,
        NamedKey::MediaRewind => 57434,
        NamedKey::MediaTrackNext => 57435,
        NamedKey::MediaTrackPrevious => 57436,
        NamedKey::MediaRecord => 57437,
        NamedKey::VolumeDown => 57438,
        NamedKey::VolumeUp => 57439,
        NamedKey::VolumeMute => 57440,
        _ => return None,
    })
}

fn keypad_text(code: u32, key: KeypadKey) -> Option<Class> {
    Some(Class::Text { code, fallback: keypad_char(key)?, alternates: false })
}

/// Encodes `r` under the kitty keyboard protocol with progressive-enhancement `flags`.
///
/// Returns `None` when the flags leave this event to the other modes, `Some(false)` when the
/// protocol says the event produces nothing (`out` is untouched), and `Some(true)` after
/// writing it.
pub(crate) fn encode(
    r: &Resolved<'_>,
    flags: u8,
    modes: &Modes,
    out: &mut Vec<u8>,
) -> Option<bool> {
    let disambiguate = flags & DISAMBIGUATE != 0;
    let report_events = flags & REPORT_EVENT_TYPES != 0;
    let report_alternates = flags & REPORT_ALTERNATE_KEYS != 0;
    let all_keys = flags & REPORT_ALL_KEYS != 0;
    // "This flag is an enhancement to Report all keys and is undefined if used without it."
    let report_text = all_keys && flags & REPORT_TEXT != 0;

    // "Normally only key press events are reported and key repeat events are treated as key
    // press events."
    let event_type: u32 = match (r.kind, report_events) {
        (KeyAction::Press, _) | (KeyAction::Repeat, false) => 1,
        (KeyAction::Repeat, true) => 2,
        (KeyAction::Release, true) => 3,
        (KeyAction::Release, false) => return (disambiguate || all_keys).then_some(false),
    };
    let release = event_type == 3;

    if !disambiguate && !all_keys {
        // Report event types alone: keys keep their legacy encoding, and only those with a CSI
        // form can carry an event type. ("Key events that result in text are reported as plain
        // UTF-8 text, so events are not supported for them.")
        if !report_events {
            return None;
        }
        return match legacy::functional_form(r.key) {
            Some(form) if event_type != 1 => {
                legacy::write_functional(form, r.mods.xterm_param(), event_type, false, out);
                Some(true)
            }
            _ if release => Some(false),
            _ => None,
        };
    }

    let held = r.mods.held_bits();
    let with_locks = held | r.mods.lock_bits();
    let Some(class) = classify(r.key) else {
        return Some(false);
    };
    match class {
        Class::Functional(form) => {
            legacy::write_functional(form, 1 + with_locks, event_type, false, out);
        }
        Class::Named(code) => write_csi_u(out, code, None, None, with_locks, event_type, None),
        Class::Lock(code) => {
            if !all_keys {
                return Some(false);
            }
            write_csi_u(out, code, None, None, with_locks, event_type, None);
        }
        Class::LegacyC0 { code, legacy } => {
            if all_keys {
                write_csi_u(out, code, None, None, with_locks, event_type, None);
            } else if release {
                // "The Enter, Tab and Backspace keys will not have release events unless
                // Report all keys is also set."
                return Some(false);
            } else if held == 0 {
                // "Enter, Tab and Backspace still generate the same bytes as in legacy mode."
                // Backspace follows the backarrow key mode like the legacy encoding.
                out.push(if code == 127 { legacy::backspace_byte(modes, false) } else { legacy });
            } else {
                write_csi_u(out, code, None, None, with_locks, event_type, None);
            }
        }
        Class::Text { code, fallback, alternates } => {
            let text_modifiers_only = held & !Mods::SHIFT.held_bits() == 0;
            if !all_keys && text_modifiers_only {
                // The key produces text: it is sent as text, and has no release event.
                if release {
                    return Some(false);
                }
                match r.text {
                    Some(text) => out.extend_from_slice(text.as_bytes()),
                    None => push_char(out, r.produced(fallback)),
                }
                return Some(true);
            }
            let (shifted, base) = if report_alternates && alternates {
                (shifted_key(r, fallback), r.base_layout_key.filter(|b| u32::from(*b) != code))
            } else {
                (None, None)
            };
            // "The Lock modifiers are not reported for text producing keys ... To get lock
            // modifiers for all keys use the Report all keys enhancement."
            let bits = if all_keys { with_locks } else { held };
            let fallback_text = [r.produced(fallback)];
            let text: Option<TextField<'_>> = if report_text && !release && text_modifiers_only {
                Some(match r.text {
                    Some(text) => TextField::Str(text),
                    None => TextField::Chars(&fallback_text),
                })
            } else {
                None
            };
            write_csi_u(out, code, shifted, base, bits, event_type, text);
        }
    }
    Some(true)
}

/// The shifted alternate of a character key: present "only if shift is also present in the
/// modifiers", and only when it differs from the key itself. It is the character the client's
/// layout gives the key with Shift (the event's own, C-2.2), so a key that is no letter has one
/// also with Control held; without it, the upper case of a letter, or the single character the
/// layout produced with Shift.
fn shifted_key(r: &Resolved<'_>, c: char) -> Option<char> {
    if !r.mods.shift {
        return None;
    }
    let guessed = || {
        let upper = upper1(c);
        (upper != c).then_some(upper).or(r.raw_text.and_then(single_char))
    };
    r.shifted.or_else(guessed).filter(|s| *s != c)
}

/// The associated text of a key event.
enum TextField<'a> {
    Str(&'a str),
    Chars(&'a [char]),
}

/// Writes `CSI code[:shifted[:base]] [; modifiers[:event-type]] [; text] u`. `bits` is the
/// modifier bit field without the +1; fields at their default are left out.
fn write_csi_u(
    out: &mut Vec<u8>,
    code: u32,
    shifted: Option<char>,
    base: Option<char>,
    bits: u32,
    event_type: u32,
    text: Option<TextField<'_>>,
) {
    out.extend_from_slice(&[ESC, b'[']);
    push_num(out, code);
    if shifted.is_some() || base.is_some() {
        out.push(b':');
        if let Some(shifted) = shifted {
            push_num(out, u32::from(shifted));
        }
        if let Some(base) = base {
            out.push(b':');
            push_num(out, u32::from(base));
        }
    }
    let has_modifiers = bits != 0 || event_type != 1;
    if has_modifiers || text.is_some() {
        out.push(b';');
    }
    if has_modifiers {
        legacy::push_modifier(out, 1 + bits, event_type);
    }
    if let Some(text) = text {
        out.push(b';');
        let mut first = true;
        let mut push_code_point = |c: char| {
            if !first {
                out.push(b':');
            }
            first = false;
            push_num(out, u32::from(c));
        };
        match text {
            TextField::Str(s) => s.chars().for_each(&mut push_code_point),
            TextField::Chars(chars) => chars.iter().copied().for_each(&mut push_code_point),
        }
    }
    out.push(b'u');
}
