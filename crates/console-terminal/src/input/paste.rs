//! Paste sanitising and bracketed paste (spec §4.6, §12.2; xterm ctlseqs "Bracketed Paste
//! Mode").
//!
//! Sources: spec §12.2 ("ESC sequences matching the bracketed-paste end marker are removed from
//! pasted text; other C0/C1 controls except tab and newline are removed"), spec §4.6 ("wrapped
//! in bracketed-paste markers when the program enabled them. Newlines in pasted text are sent
//! as CR"), and ctlseqs ("ESC [ 2 0 0 ~, followed by the pasted text, followed by
//! ESC [ 2 0 1 ~").

use console_domain::input::PastePart;

use super::key::push_char;
use crate::screen::Modes;

/// Sent before pasted text when bracketed paste (DECSET 2004) is set.
pub const PASTE_START: &[u8] = b"\x1b[200~";
/// Sent after pasted text when bracketed paste (DECSET 2004) is set.
pub const PASTE_END: &[u8] = b"\x1b[201~";

/// The state of a paste whose last part has not arrived yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Open {
    /// The paste is wrapped in bracketed-paste markers.
    bracketed: bool,
    /// The start marker is not written yet: nothing of the paste was sent so far.
    start_pending: bool,
    /// The last line break written was a CR, so an LF that follows belongs to it.
    after_cr: bool,
}

/// One paste of one kernel session, over its parts (spec §4.6, §12.2;
/// [`PastePart`]).
///
/// The parts of a paste are one text:
///
/// 1. Every C0 and C1 control character and DEL is removed, except tab and line breaks. ESC
///    and the 8-bit CSI are among them, so no bracketed-paste end marker, in its 7-bit or its
///    8-bit form, can remain in the text, also not across parts.
/// 2. Line breaks (`\r\n`, `\n`, `\r`) are sent as one CR each, also when `\r` and `\n` arrive
///    in different parts.
/// 3. When the program had set bracketed paste (mode 2004) as the first part arrived, the
///    paste is wrapped in [`PASTE_START`] and [`PASTE_END`]: one start before the first byte
///    of text and one end after the last part. A paste that leaves no text sends nothing, no
///    empty bracket.
///
/// The appended bytes are valid UTF-8.
#[derive(Debug, Clone, Default)]
pub struct Paste {
    open: Option<Open>,
}

impl Paste {
    /// No paste open.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a paste is open: its first part arrived and its last has not.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Appends the bytes of `part`. A first part starts a new paste and ends one left open
    /// (the daemon never leaves one open, `PasteOrder`); a later part with no paste open
    /// continues as an unbracketed paste.
    pub fn part(&mut self, part: &PastePart, modes: &Modes, out: &mut Vec<u8>) {
        if part.first {
            self.close(out);
            self.open = Some(Open {
                bracketed: modes.bracketed_paste,
                start_pending: true,
                after_cr: false,
            });
        }
        let open = self.open.get_or_insert(Open {
            bracketed: false,
            start_pending: false,
            after_cr: false,
        });
        for c in part.text.chars() {
            let byte = match c {
                '\r' => {
                    open.after_cr = true;
                    '\r'
                }
                '\n' if open.after_cr => {
                    open.after_cr = false;
                    continue;
                }
                '\n' => '\r',
                '\t' => {
                    open.after_cr = false;
                    '\t'
                }
                // Removed (spec §12.2); a removed character does not separate CR from LF.
                c if c.is_control() => continue,
                c => {
                    open.after_cr = false;
                    c
                }
            };
            if open.start_pending {
                open.start_pending = false;
                if open.bracketed {
                    out.extend_from_slice(PASTE_START);
                }
            }
            push_char(out, byte);
        }
        if part.last {
            self.close(out);
        }
    }

    /// Ends the open paste, if any: its end marker when it is bracketed and sent text.
    fn close(&mut self, out: &mut Vec<u8>) {
        if let Some(open) = self.open.take()
            && open.bracketed
            && !open.start_pending
        {
            out.extend_from_slice(PASTE_END);
        }
    }
}
