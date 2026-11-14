//! Mouse reports and focus events (spec §5.7: "Mouse modes (X10, 1000/1002/1003, SGR 1006),
//! focus events (1004)").
//!
//! Written from xterm ctlseqs "Mouse Tracking": "X10 compatibility mode", "Normal tracking
//! mode", "Wheel mice", "Other buttons", "Button-event tracking", "Any-event tracking",
//! "FocusIn/FocusOut", and "Extended coordinates" (SGR 1006).

use crate::event::{MouseEvent, MouseEventKind};
use crate::key::push_num;
use crate::legacy::ESC;
use crate::modes::{MouseMode, TerminalModes};

/// "The original X10 mouse protocol limits the Cx and Cy ordinates to 223 (=255 - 32)."
const X10_COORDINATE_LIMIT: u32 = 223;
/// Added to the event code for motion ("Button-event tracking").
const MOTION: u32 = 32;
/// The button value of a release, and of motion with no button held.
const NO_BUTTON: u32 = 3;

/// Appends the report for `event` and returns true, or returns false and leaves `out` untouched
/// when the current mouse mode does not report it (spec §5.7).
///
/// - Under [`MouseMode::Off`], nothing.
/// - Under [`MouseMode::X10`], presses of the left, middle, and right button, without modifiers.
/// - Under [`MouseMode::Normal`], presses and releases with modifiers (Shift 4, Alt as "Meta" 8,
///   Control 16), and wheel steps as presses ("Release events for the wheel buttons are not
///   reported").
/// - Under [`MouseMode::ButtonEvent`], also motion while a button is held (event code + 32).
/// - Under [`MouseMode::AnyEvent`], also motion with no button held (button value 3, + 32).
///
/// With [`TerminalModes::mouse_sgr`] the report is `CSI < code ; column ; row M`, ending in `m`
/// for a release, with one-based decimal coordinates. Without it the report is `CSI M` followed
/// by three raw bytes `32 + code`, `32 + column`, `32 + row`. A release then reports button
/// value 3, and coordinates beyond 223 are clamped to 223, the protocol's limit. **These bytes
/// are not UTF-8**: values above 95 give bytes above 0x7f, which the PTY must receive
/// unchanged.
///
/// Motion is reported for every `Motion` event: the caller sends one only when the pointer
/// enters another cell.
pub fn encode_mouse(event: &MouseEvent, modes: &TerminalModes, out: &mut Vec<u8>) -> bool {
    let mode = modes.mouse;
    let reported = match (event.kind, event.button) {
        (_, _) if mode == MouseMode::Off => false,
        (MouseEventKind::Press, Some(button)) => match mode {
            MouseMode::X10 => button.code() <= 2,
            _ => true,
        },
        (MouseEventKind::Release, Some(button)) => mode != MouseMode::X10 && !button.is_wheel(),
        (MouseEventKind::Motion, Some(button)) => {
            matches!(mode, MouseMode::ButtonEvent | MouseMode::AnyEvent) && !button.is_wheel()
        }
        (MouseEventKind::Motion, None) => mode == MouseMode::AnyEvent,
        (MouseEventKind::Press | MouseEventKind::Release, None) => false,
    };
    if !reported {
        return false;
    }

    let release = event.kind == MouseEventKind::Release;
    let mut code = match event.button {
        // Only the SGR form can say which button was released.
        Some(button) if !release || modes.mouse_sgr => button.code(),
        _ => NO_BUTTON,
    };
    if event.kind == MouseEventKind::Motion {
        code += MOTION;
    }
    if mode != MouseMode::X10 {
        let m = event.modifiers;
        code += (u32::from(m.shift) << 2) | (u32::from(m.alt) << 3) | (u32::from(m.ctrl) << 4);
    }
    let column = u32::from(event.column) + 1;
    let row = u32::from(event.row) + 1;

    if modes.mouse_sgr {
        out.extend_from_slice(&[ESC, b'[', b'<']);
        push_num(out, code);
        out.push(b';');
        push_num(out, column);
        out.push(b';');
        push_num(out, row);
        out.push(if release { b'm' } else { b'M' });
    } else {
        // The largest code is 129 (button 9) + 32 (motion) + 28 (modifiers) = 189, and the
        // coordinates are clamped to 223, so each sum is at most 255 and the casts are exact.
        let byte = |value: u32| (32 + value.min(X10_COORDINATE_LIMIT)) as u8;
        out.extend_from_slice(&[ESC, b'[', b'M', byte(code), byte(column), byte(row)]);
    }
    true
}

/// Appends `CSI I` (focus gained) or `CSI O` (focus lost) and returns true when focus events
/// (DECSET 1004) are set; otherwise returns false and appends nothing (spec §5.7; xterm
/// ctlseqs "FocusIn/FocusOut").
pub fn encode_focus(gained: bool, modes: &TerminalModes, out: &mut Vec<u8>) -> bool {
    if !modes.focus_events {
        return false;
    }
    out.extend_from_slice(&[ESC, b'[', if gained { b'I' } else { b'O' }]);
    true
}
