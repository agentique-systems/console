//! ConPTY win32-input-mode records (spec §5.5; ADR-105).
//!
//! The record format is the one of the specification in the microsoft/terminal repository,
//! `doc/specs/#4999 - Improved keyboard handling in Conpty.md`, section "`win32-input-mode`
//! sequences": `CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`, the fields of a Win32 `KEY_EVENT_RECORD`
//! (Microsoft Learn, "KEY_EVENT_RECORD structure"). The record is derived from the event (rule
//! 13 of [`crate::input`]).

use console_domain::input::{KeyAction, Modifiers};

use super::key::{Key, KeypadKey, Resolved, keypad_char, push_num};
use super::legacy::ESC;
use super::physical::{self, PcKey};

/// `dwControlKeyState` flags (Microsoft Learn, "KEY_EVENT_RECORD structure").
pub(crate) mod state {
    /// The right Alt key is pressed.
    pub const RIGHT_ALT_PRESSED: u32 = 0x0001;
    /// The left Alt key is pressed.
    pub const LEFT_ALT_PRESSED: u32 = 0x0002;
    /// The right Control key is pressed.
    pub const RIGHT_CTRL_PRESSED: u32 = 0x0004;
    /// The left Control key is pressed.
    pub const LEFT_CTRL_PRESSED: u32 = 0x0008;
    /// A Shift key is pressed.
    pub const SHIFT_PRESSED: u32 = 0x0010;
    /// Num Lock is on.
    pub const NUMLOCK_ON: u32 = 0x0020;
    /// Caps Lock is on.
    pub const CAPSLOCK_ON: u32 = 0x0080;
    /// The key is an enhanced key (the `E0`-prefixed keys of a PC keyboard).
    pub const ENHANCED_KEY: u32 = 0x0100;
}

/// `VK_CANCEL`: what Control turns the Pause key into (Ctrl+Break).
const VK_CANCEL: u16 = 0x03;
/// `VK_CLEAR`: keypad 5 without Num Lock.
const VK_CLEAR: u16 = 0x0C;

/// One `KEY_EVENT_RECORD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Record {
    /// `wVirtualKeyCode`.
    pub vk: u16,
    /// `wVirtualScanCode`.
    pub scan: u16,
    /// `uChar.UnicodeChar`: one UTF-16 code unit, 0 for none.
    pub unicode: u16,
    /// `bKeyDown`.
    pub down: bool,
    /// `dwControlKeyState`.
    pub state: u32,
}

impl Record {
    /// Writes the record with all six parameters, as in the specification's first examples
    /// (`^[[17;29;0;1;8;1_`). The repeat count is 1: every repeat is a record of its own.
    fn write(&self, out: &mut Vec<u8>) {
        let fields = [
            u32::from(self.vk),
            u32::from(self.scan),
            u32::from(self.unicode),
            u32::from(self.down),
            self.state,
            1,
        ];
        out.extend_from_slice(&[ESC, b'[']);
        for (index, field) in fields.into_iter().enumerate() {
            if index != 0 {
                out.push(b';');
            }
            push_num(out, field);
        }
        out.push(b'_');
    }
}

/// `VK_CONTROL` and `VK_MENU` with the scan codes of left Control and (right) Alt.
const LEFT_CTRL_KEY: (u16, u16) = (0x11, 0x1D);
const RIGHT_ALT_KEY: (u16, u16) = (0x12, 0x38);

/// Writes the records of `r` and returns true, or returns false and writes nothing when no
/// record can describe it ([`record`]).
///
/// A key with AltGr is wrapped in the key events of AltGr itself, as Windows delivers them and
/// a terminal in win32-input-mode sends them: left Control and right Alt (enhanced) go down
/// before the key's press, and come up after its release (E1 `input-keys`, the AltGr case).
/// The console host recognizes AltGr only from those events: with Control and Alt in the
/// state alone, it gives a program reading VT input Control plus the character (measured
/// through the pinned ConPTY). A repeat is the key alone. Other modifiers need no records of
/// their own: the console host takes them from the key's state.
pub(crate) fn encode(r: &Resolved<'_>, out: &mut Vec<u8>) -> bool {
    use state::{ENHANCED_KEY, LEFT_CTRL_PRESSED, RIGHT_ALT_PRESSED};
    let Some(key) = record(r) else {
        return false;
    };
    if !r.modifiers.contains(Modifiers::ALT_GRAPH) {
        key.write(out);
        return true;
    }
    // The state of everything held besides AltGr (its own Control and Alt bits removed).
    let altgr_bits =
        Modifiers::ALT_GRAPH.bits() | Modifiers::CTRL_LEFT.bits() | Modifiers::ALT_RIGHT.bits();
    let others = Modifiers::from_bits(r.modifiers.bits() & !altgr_bits).unwrap_or_default();
    let others = control_key_state(others, false);
    let modifier = |(vk, scan): (u16, u16), down: bool, state: u32| Record {
        vk,
        scan,
        unicode: 0,
        down,
        state,
    };
    match r.kind {
        KeyAction::Press => {
            modifier(LEFT_CTRL_KEY, true, others | LEFT_CTRL_PRESSED).write(out);
            let alt_state = others | LEFT_CTRL_PRESSED | RIGHT_ALT_PRESSED | ENHANCED_KEY;
            modifier(RIGHT_ALT_KEY, true, alt_state).write(out);
            key.write(out);
        }
        KeyAction::Repeat => key.write(out),
        KeyAction::Release => {
            key.write(out);
            modifier(RIGHT_ALT_KEY, false, others).write(out);
            modifier(LEFT_CTRL_KEY, false, others).write(out);
        }
    }
    true
}

/// The record for `r`, or `None` when a record cannot describe the event: Super is held (a
/// `KEY_EVENT_RECORD` has no flag for it), the key has neither a virtual key nor a character,
/// or its text is more than one UTF-16 unit.
fn record(r: &Resolved<'_>) -> Option<Record> {
    if r.mods.meta {
        return None;
    }
    let (vk, scan, enhanced) = codes(r)?;
    let unicode = unicode_char(r)?;
    if vk == 0 && unicode == 0 {
        return None;
    }
    Some(Record {
        vk,
        scan,
        unicode,
        down: r.kind != KeyAction::Release,
        state: control_key_state(r.modifiers, enhanced),
    })
}

/// Virtual key, scan code, and whether the key is enhanced.
fn codes(r: &Resolved<'_>) -> Option<(u16, u16, bool)> {
    use KeypadKey as Kp;
    let from_usage = |usage: u16| physical::pc_key(usage).map(|pc| (pc.vk, pc.scan, pc.extended));
    // The keypad's navigation keys: the keypad key's scan code, the navigation key's virtual
    // key, and not enhanced (that is how Windows tells them from the cursor block).
    let keypad_nav = |vk: u16, usage: u16| physical::pc_key(usage).map(|pc| (vk, pc.scan, false));
    match r.key {
        Key::Char(c) => {
            let pc: Option<PcKey> = r
                .physical
                .and_then(physical::pc_key)
                .or_else(|| physical::us_usage(c).and_then(physical::pc_key));
            let vk = match r.windows_vk {
                // The client's layout's own code (C-2.2).
                Some(vk) => vk,
                // Letters and digits keep their own code on every layout.
                None if c.is_ascii_alphanumeric() => u16::from(c.to_ascii_uppercase() as u8),
                None => pc.map_or(0, |pc| pc.vk),
            };
            Some((vk, pc.map_or(0, |pc| pc.scan), false))
        }
        Key::Space => from_usage(0x2C),
        Key::Enter => from_usage(0x28),
        Key::Escape => from_usage(0x29),
        Key::Backspace => from_usage(0x2A),
        Key::Tab => from_usage(0x2B),
        Key::CapsLock => from_usage(0x39),
        Key::F(n @ 1..=12) => from_usage(0x3A + u16::from(n - 1)),
        Key::F(n @ 13..=24) => from_usage(0x68 + u16::from(n - 13)),
        Key::F(_) => None,
        Key::PrintScreen => from_usage(0x46),
        Key::ScrollLock => from_usage(0x47),
        Key::Pause if r.mods.ctrl => Some((VK_CANCEL, 0x46, true)),
        Key::Pause => from_usage(0x48),
        Key::Insert => from_usage(0x49),
        Key::Home => from_usage(0x4A),
        Key::PageUp => from_usage(0x4B),
        Key::Delete => from_usage(0x4C),
        Key::End => from_usage(0x4D),
        Key::PageDown => from_usage(0x4E),
        Key::Right => from_usage(0x4F),
        Key::Left => from_usage(0x50),
        Key::Down => from_usage(0x51),
        Key::Up => from_usage(0x52),
        Key::NumLock => from_usage(0x53),
        Key::Menu => from_usage(0x65),
        // Rule 17 of `crate::input`: no record. The console host takes the modifiers from each
        // key's state, and a key with AltGr brings AltGr's own records (`encode`).
        Key::Modifier(_) | Key::Media(_) => None,
        Key::Keypad(k) => match k {
            Kp::Divide => from_usage(0x54),
            Kp::Multiply => from_usage(0x55),
            Kp::Subtract => from_usage(0x56),
            Kp::Add => from_usage(0x57),
            Kp::Enter => from_usage(0x58),
            Kp::Digit(0) => from_usage(0x62),
            Kp::Digit(n @ 1..=9) => from_usage(0x59 + u16::from(n - 1)),
            Kp::Digit(_) => None,
            Kp::Decimal => from_usage(0x63),
            Kp::Equal => from_usage(0x67),
            Kp::Separator => from_usage(0x85),
            Kp::End => keypad_nav(0x23, 0x59),
            Kp::Down => keypad_nav(0x28, 0x5A),
            Kp::PageDown => keypad_nav(0x22, 0x5B),
            Kp::Left => keypad_nav(0x25, 0x5C),
            Kp::Begin => keypad_nav(VK_CLEAR, 0x5D),
            Kp::Right => keypad_nav(0x27, 0x5E),
            Kp::Home => keypad_nav(0x24, 0x5F),
            Kp::Up => keypad_nav(0x26, 0x60),
            Kp::PageUp => keypad_nav(0x21, 0x61),
            Kp::Insert => keypad_nav(0x2D, 0x62),
            Kp::Delete => keypad_nav(0x2E, 0x63),
        },
    }
}

/// `uChar.UnicodeChar`, or `None` when the key's text is more than one UTF-16 unit.
fn unicode_char(r: &Resolved<'_>) -> Option<u16> {
    if let Some(text) = r.composed_text {
        return single_unit(text);
    }
    let m = r.mods;
    if m.ctrl {
        return Some(match r.key {
            // Control+Alt without AltGr produces no character on Windows.
            Key::Char(_) if m.alt => 0,
            Key::Char(c) => match c {
                'a'..='z' => c as u16 - u16::from(b'a') + 1,
                '[' => 0x1B,
                '\\' => 0x1C,
                ']' => 0x1D,
                '^' => 0x1E,
                '_' => 0x1F,
                _ => 0,
            },
            Key::Space => 0x20,
            Key::Enter | Key::Keypad(KeypadKey::Enter) => 0x0A,
            Key::Backspace => 0x7F,
            Key::Escape => 0x1B,
            _ => 0,
        });
    }
    if let Some(text) = r.raw_text {
        return single_unit(text);
    }
    Some(match r.key {
        Key::Char(c) => {
            let mut units = [0u16; 2];
            match r.produced(c).encode_utf16(&mut units) {
                [unit] => *unit,
                _ => return None,
            }
        }
        Key::Space => 0x20,
        Key::Enter | Key::Keypad(KeypadKey::Enter) => 0x0D,
        Key::Tab => 0x09,
        Key::Backspace => 0x08,
        Key::Escape => 0x1B,
        // `keypad_char` gives ASCII only, so the cast cannot truncate.
        Key::Keypad(k) => keypad_char(k).map_or(0, |c| c as u16),
        _ => 0,
    })
}

/// The only UTF-16 unit of `text`, if it has exactly one.
fn single_unit(text: &str) -> Option<u16> {
    let mut units = text.encode_utf16();
    match (units.next(), units.next()) {
        (Some(unit), None) => Some(unit),
        _ => None,
    }
}

/// `dwControlKeyState` of the modifiers with their sides; AltGr is left Control plus right
/// Alt, as Windows reports it.
fn control_key_state(modifiers: Modifiers, enhanced: bool) -> u32 {
    use state::*;
    let flags = [
        (Modifiers::SHIFT_LEFT, SHIFT_PRESSED),
        (Modifiers::SHIFT_RIGHT, SHIFT_PRESSED),
        (Modifiers::CTRL_LEFT, LEFT_CTRL_PRESSED),
        (Modifiers::CTRL_RIGHT, RIGHT_CTRL_PRESSED),
        (Modifiers::ALT_LEFT, LEFT_ALT_PRESSED),
        (Modifiers::ALT_RIGHT, RIGHT_ALT_PRESSED),
        (Modifiers::ALT_GRAPH, LEFT_CTRL_PRESSED | RIGHT_ALT_PRESSED),
        (Modifiers::NUM_LOCK, NUMLOCK_ON),
        (Modifiers::CAPS_LOCK, CAPSLOCK_ON),
    ];
    let held = flags
        .into_iter()
        .filter(|(modifier, _)| modifiers.contains(*modifier))
        .fold(0, |held, (_, flag)| held | flag);
    if enhanced { held | ENHANCED_KEY } else { held }
}
