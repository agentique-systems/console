//! Paste sanitisation and bracketed paste (spec §7.4, §13.2 "Paste").
//!
//! Sources: spec §13.2 ("strip ESC sequences matching the bracketed-paste end marker from
//! pasted text, and strip other C0/C1 controls except tab/newline"), spec §7.4 ("Newlines in
//! pasted text are sent as CR on every platform"), and xterm ctlseqs "Bracketed Paste Mode"
//! (`ESC [ 2 0 0 ~` before and `ESC [ 2 0 1 ~` after the pasted text).

use crate::key::{is_control, push_char};
use crate::modes::TerminalModes;

/// Sent before pasted text when bracketed paste (DECSET 2004) is set.
pub const PASTE_START: &[u8] = b"\x1b[200~";
/// Sent after pasted text when bracketed paste (DECSET 2004) is set.
pub const PASTE_END: &[u8] = b"\x1b[201~";
/// The end marker introduced by the 8-bit CSI (U+009B) instead of `ESC [`, as UTF-8.
const PASTE_END_C1: &[u8] = b"\xc2\x9b201~";

/// User settings for pasting (spec §13.2 "Paste").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PasteOptions {
    /// Remove ESC and every other C0 and C1 control character, and DEL, from pasted text,
    /// keeping only tab and newline. On by default.
    pub strip_controls: bool,
}

impl Default for PasteOptions {
    fn default() -> Self {
        Self { strip_controls: true }
    }
}

/// Appends the bytes that paste `text` into the session (spec §7.4, §13.2 "Paste").
///
/// 1. `\r\n` and `\n` become CR, "as a keyboard would" send them.
/// 2. With [`PasteOptions::strip_controls`], every C0 and C1 control character and DEL is
///    removed, except tab and the CR of step 1.
/// 3. The bracketed-paste end marker `ESC [ 2 0 1 ~` is removed in every case, also in its
///    8-bit form (U+009B `201~`) and when removing one occurrence joins the pieces of another,
///    so the payload can never end the bracket early.
/// 4. With [`TerminalModes::bracketed_paste`], the payload is wrapped in [`PASTE_START`] and
///    [`PASTE_END`].
///
/// When nothing is left to paste, nothing is appended (no empty bracket). The appended bytes
/// are valid UTF-8.
pub fn encode_paste(text: &str, modes: &TerminalModes, opts: &PasteOptions, out: &mut Vec<u8>) {
    let start = out.len();
    if modes.bracketed_paste {
        out.extend_from_slice(PASTE_START);
    }
    let payload = out.len();

    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let c = match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                '\r'
            }
            '\n' => '\r',
            '\t' => '\t',
            c if opts.strip_controls && is_control(c) => continue,
            c => c,
        };
        push_char(out, c);
        // Removing a marker can complete another one from the text around it, so the check
        // runs after every character and always looks at the payload written so far. Every
        // marker byte is ASCII or a whole character, so truncating keeps the payload UTF-8.
        for marker in [PASTE_END, PASTE_END_C1] {
            if out[payload..].ends_with(marker) {
                out.truncate(out.len() - marker.len());
            }
        }
    }

    if out.len() == payload {
        out.truncate(start);
    } else if modes.bracketed_paste {
        out.extend_from_slice(PASTE_END);
    }
}

/// True when pasting `text` deserves the multi-line warning: the session has not set bracketed
/// paste and the text contains a line break, which [`encode_paste`] sends as CR and a shell
/// treats as "run this line" (spec §7.4: "Console warns before pasting multi-line text into a
/// shell prompt without bracketed paste"). Whether the session is at a shell prompt and whether
/// the warning is enabled are the caller's decisions.
pub fn paste_needs_confirmation(text: &str, modes: &TerminalModes) -> bool {
    !modes.bracketed_paste && text.contains(['\n', '\r'])
}
