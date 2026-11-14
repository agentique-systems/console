//! ConPTY win32-input-mode records (spec §7.4 "Windows").
//!
//! Written from the specification in the microsoft/terminal repository,
//! `doc/specs/#4999 - Improved keyboard handling in Conpty.md`, section "`win32-input-mode`
//! sequences": `CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`.

use crate::event::{KeyEventKind, Win32Key};
use crate::key::push_num;
use crate::legacy::ESC;

/// Writes one key record. All six parameters are written, as in the specification's first
/// examples (`^[[17;29;0;1;8;1_`); the shortened forms it also allows carry the same values.
pub(crate) fn encode(kind: KeyEventKind, key: &Win32Key, out: &mut Vec<u8>) {
    let key_down = u32::from(kind != KeyEventKind::Release);
    let fields = [
        u32::from(key.virtual_key),
        u32::from(key.scan_code),
        u32::from(key.unicode_char),
        key_down,
        key.control_key_state,
        // `wRepeatCount` counts the key event itself, so it is never below 1.
        u32::from(key.repeat_count.max(1)),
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
