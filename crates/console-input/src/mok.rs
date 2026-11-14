//! xterm `modifyOtherKeys` levels 1 and 2 (spec §5.7, §14.2; F-034).
//!
//! Sources: xterm ctlseqs "Alt and Meta Keys" (the `CSI 27 ; modifier ; code ~` format and the
//! level descriptions) and the xterm "modified-keys" page with its US PC-105 table
//! (`modified-keys-us-pc105.html`), columns "Mode 1" and "Mode 2", which list for every key
//! and modifier combination whether xterm sends the legacy bytes or an escape sequence.
//!
//! Only the keys xterm calls "other" keys are affected: character keys, Space, Tab, Enter,
//! Backspace, and Escape. Cursor, editing, function, and keypad keys keep their legacy
//! encoding (the table marks them "cursor", "edit-key", "func-key", "keypad").

use crate::event::Key;
use crate::key::{Resolved, push_num, single_char};
use crate::legacy::{ESC, ctrl_c0};

/// Writes `CSI 27 ; modifier ; code ~` and returns true when modifyOtherKeys `level` turns this
/// press into an escape sequence. Returns false, writing nothing, when the key keeps its
/// legacy encoding.
pub(crate) fn encode(r: &Resolved<'_>, level: u8, out: &mut Vec<u8>) -> bool {
    let m = r.mods;
    if !m.any_held() {
        return false;
    }
    let alt_like = m.alt || m.meta;
    let shift_only = m.shift && !m.ctrl && !alt_like;
    let ctrl_only = m.ctrl && !m.shift && !alt_like;
    let level_one = level == 1;

    let (code, escape) = match r.key {
        Key::Char(c) => {
            if shift_only && r.text.is_some_and(|t| single_char(t).is_none()) {
                // Shift produced more than one character: there is no single code to report.
                return false;
            }
            let produced = r.produced(c);
            let code = u32::from(produced);
            let escape = if level_one {
                // "The usual shift- and control-modifiers work as expected": Control keeps its
                // C0 mapping where one exists; other modifiers make the key an escape sequence.
                alt_like || (m.ctrl && ctrl_c0(produced, false).is_none())
            } else {
                // Table, "Mode 2": Shift alone is reported for the keys `@` to `~` (rows with
                // pattern `-*******`: Shift+a is `CSI 27;2;65~`, Shift+[ is `CSI 27;2;123~`)
                // and consumed for every other key (rows `--******`: Shift+2 is a plain `@`).
                // The row is the key without Shift; the code is the character with Shift.
                alt_like || m.ctrl || ('@'..='~').contains(&c)
            };
            (code, escape)
        }
        // Table rows XK_space: Mode 1 `--**--**`, Mode 2 `-*******`.
        Key::Space => (0x20, !level_one || alt_like),
        // ctlseqs: at level 1 "alt-Tab sends CSI 27;3;9~"; at level 2 "shift-Tab sends
        // CSI 27;2;9~ rather than CSI Z". Table row XK_Tab: every other combination escapes.
        Key::Tab => (0x09, !(level_one && shift_only)),
        // Table row XK_Return: `-*******` at both levels.
        Key::Enter => (0x0d, true),
        // Table row XK_Escape: Mode 1 `--**--**`, Mode 2 `-*******`.
        Key::Escape => (0x1b, !level_one || alt_like),
        // Table row XK_BackSpace: legacy at level 1; Mode 2 `-***-***` (Control alone stays
        // legacy). The code is the byte the unmodified key sends, DEL here.
        Key::Backspace => (0x7f, !level_one && !ctrl_only),
        _ => return false,
    };
    if !escape {
        return false;
    }
    out.extend_from_slice(&[ESC, b'[', b'2', b'7', b';']);
    push_num(out, m.xterm_param());
    out.push(b';');
    push_num(out, code);
    out.push(b'~');
    true
}
