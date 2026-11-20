//! Mouse reports, alternate scroll, and focus events (spec §5.5: "mouse encodings (X10,
//! 1000/1002/1003, SGR 1006), focus events (1004)"; §4.6).
//!
//! Written from xterm ctlseqs "Mouse Tracking": "X10 compatibility mode", "Normal tracking
//! mode", "Wheel mice", "Other buttons", "Button-event tracking", "Any-event tracking",
//! "FocusIn/FocusOut", "Extended coordinates" (UTF-8 1005 and SGR 1006), and the
//! `alternateScroll` resource (DECSET 1007).

use console_domain::input::{
    Key, KeyAction, KeyEvent, Modifiers, MouseAction, MouseButton, MouseEvent, NamedKey,
};

use super::key::{encode_key, push_char, push_num};
use super::legacy::ESC;
use crate::screen::{Modes, MouseEncoding, MouseTracking};

/// "The original X10 mouse protocol limits the Cx and Cy ordinates to 223 (=255 - 32)."
const X10_COORDINATE_LIMIT: u32 = 223;
/// UTF-8 coordinates (1005) "can be extended to 2015": 2047 - 32.
const UTF8_COORDINATE_LIMIT: u32 = 2015;
/// Added to the event code for motion ("Button-event tracking").
const MOTION: u32 = 32;
/// The button value of a release, and of motion with no button held.
const NO_BUTTON: u32 = 3;

/// The button code before modifiers and the motion flag ("Normal tracking mode", "Wheel mice",
/// "Other buttons").
fn button_code(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
        MouseButton::WheelLeft => 66,
        MouseButton::WheelRight => 67,
        MouseButton::Back => 128,
        MouseButton::Forward => 129,
    }
}

/// The four wheel directions, which have no release and no drag.
fn is_wheel(button: MouseButton) -> bool {
    matches!(
        button,
        MouseButton::WheelUp
            | MouseButton::WheelDown
            | MouseButton::WheelLeft
            | MouseButton::WheelRight
    )
}

/// Appends the report for `event` and returns true, or returns false and leaves `out`
/// untouched when the current modes report nothing for it (spec §5.5).
///
/// - Under [`MouseTracking::Off`], nothing, except alternate scroll: on the alternate screen
///   with [`Modes::alternate_scroll`] set, a wheel step up or down is a press and release of
///   the Up or Down key, encoded like any key ([`encode_key`]).
/// - Under [`MouseTracking::X10`], presses of the left, middle, and right button, without
///   modifiers.
/// - Under [`MouseTracking::Click`], presses and releases with modifiers (Shift 4, Alt as
///   "Meta" 8, Control 16), and wheel steps as presses ("Release events for the wheel buttons
///   are not reported").
/// - Under [`MouseTracking::Drag`], also motion while a button is held (event code + 32).
/// - Under [`MouseTracking::Motion`], also motion with no button held (button value 3, + 32).
///
/// With [`MouseEncoding::Sgr`] the report is `CSI < code ; column ; row M`, ending in `m` for
/// a release, with one-based decimal coordinates. Otherwise the report is `CSI M` followed by
/// `32 + code`, `32 + column`, `32 + row`, and a release reports button value 3: as raw bytes
/// with coordinates clamped to 223 ([`MouseEncoding::Legacy`]; **these bytes are not UTF-8**,
/// values above 95 give bytes above 0x7f, which the pseudoterminal must receive unchanged), or
/// as UTF-8 characters with coordinates clamped to 2015 ([`MouseEncoding::Utf8`]).
///
/// Motion is reported for every `Move` event: the caller sends one only when the pointer
/// enters another cell.
pub fn encode_mouse(event: &MouseEvent, modes: &Modes, out: &mut Vec<u8>) -> bool {
    let mode = modes.mouse_tracking;
    if mode == MouseTracking::Off {
        return alternate_scroll(event, modes, out);
    }
    let reported = match (event.action, event.button) {
        (MouseAction::Press, Some(button)) => match mode {
            MouseTracking::X10 => button_code(button) <= 2,
            _ => true,
        },
        (MouseAction::Release, Some(button)) => mode != MouseTracking::X10 && !is_wheel(button),
        (MouseAction::Move, Some(button)) => {
            matches!(mode, MouseTracking::Drag | MouseTracking::Motion) && !is_wheel(button)
        }
        (MouseAction::Move, None) => mode == MouseTracking::Motion,
        (MouseAction::Press | MouseAction::Release, None) => false,
    };
    if !reported {
        return false;
    }

    let sgr = modes.mouse_encoding == MouseEncoding::Sgr;
    let release = event.action == MouseAction::Release;
    let mut code = match event.button {
        // Only the SGR form can say which button was released.
        Some(button) if !release || sgr => button_code(button),
        _ => NO_BUTTON,
    };
    if event.action == MouseAction::Move {
        code += MOTION;
    }
    if mode != MouseTracking::X10 {
        let m = event.modifiers;
        code +=
            (u32::from(m.shift()) << 2) | (u32::from(m.alt()) << 3) | (u32::from(m.ctrl()) << 4);
    }
    let column = u32::from(event.col) + 1;
    let row = u32::from(event.row) + 1;

    match modes.mouse_encoding {
        MouseEncoding::Sgr => {
            out.extend_from_slice(&[ESC, b'[', b'<']);
            push_num(out, code);
            out.push(b';');
            push_num(out, column);
            out.push(b';');
            push_num(out, row);
            out.push(if release { b'm' } else { b'M' });
        }
        MouseEncoding::Utf8 => {
            out.extend_from_slice(&[ESC, b'[', b'M']);
            for value in [code, column.min(UTF8_COORDINATE_LIMIT), row.min(UTF8_COORDINATE_LIMIT)] {
                // At most 2015 + 32 = 2047, a valid scalar value.
                push_char(out, char::from_u32(32 + value).unwrap_or(' '));
            }
        }
        MouseEncoding::Legacy => {
            // The largest code is 129 (button 9) + 32 (motion) + 28 (modifiers) = 189, and the
            // coordinates are clamped to 223, so each sum is at most 255 and the casts are
            // exact.
            let byte = |value: u32| (32 + value.min(X10_COORDINATE_LIMIT)) as u8;
            out.extend_from_slice(&[ESC, b'[', b'M', byte(code), byte(column), byte(row)]);
        }
    }
    true
}

/// Alternate scroll (DECSET 1007; xterm's `alternateScroll`): with mouse tracking off, a wheel
/// step on the alternate screen is a press and release of Up or Down, in the current key
/// modes.
fn alternate_scroll(event: &MouseEvent, modes: &Modes, out: &mut Vec<u8>) -> bool {
    if !modes.alt_screen || !modes.alternate_scroll || event.action != MouseAction::Press {
        return false;
    }
    let named = match event.button {
        Some(MouseButton::WheelUp) => NamedKey::Up,
        Some(MouseButton::WheelDown) => NamedKey::Down,
        _ => return false,
    };
    let lock_states =
        event.modifiers.bits() & (Modifiers::CAPS_LOCK.bits() | Modifiers::NUM_LOCK.bits());
    let press = KeyEvent {
        key: Key::Named(named),
        action: KeyAction::Press,
        modifiers: Modifiers::from_bits(lock_states).unwrap_or_default(),
        text: String::new(),
        physical: None,
        shifted: None,
        windows_vk: None,
    };
    let release = KeyEvent { action: KeyAction::Release, ..press.clone() };
    let pressed = encode_key(&press, modes, out);
    let released = encode_key(&release, modes, out);
    pressed || released
}

/// Appends `CSI I` (focus gained) or `CSI O` (focus lost) and returns true when focus events
/// (DECSET 1004) are set; otherwise returns false and appends nothing (spec §5.5; xterm
/// ctlseqs "FocusIn/FocusOut"). The pinned console host asks for them when it starts (ADR-105).
pub fn encode_focus(gained: bool, modes: &Modes, out: &mut Vec<u8>) -> bool {
    if !modes.focus_events {
        return false;
    }
    out.extend_from_slice(&[ESC, b'[', if gained { b'I' } else { b'O' }]);
    true
}
