//! The key encoder: input events into the bytes a program reads, with the terminal's current
//! modes (spec §5.5, §4.6, §12.2; ADR-105).
//!
//! The session host is the only component that knows the modes at the moment input is written,
//! so it encodes: clients send [`console_domain::input`] events with full information and never
//! bytes. Every function here is pure; the modes are the emulator's ([`crate::Emulator::modes`]),
//! never a copy kept elsewhere.
//!
//! - [`encode_key`]: legacy xterm keys, application cursor and keypad modes, xterm
//!   `modifyOtherKeys`, the kitty keyboard protocol, and ConPTY win32-input-mode records.
//! - [`encode_text`]: text committed by an input method: plain UTF-8, or a kitty key event
//!   without a key when the program asked for all keys with their text.
//! - [`encode_mouse`]: X10, normal, button-event, and any-event tracking with X10, UTF-8 (1005),
//!   and SGR (1006) coordinates; the wheel as cursor keys on the alternate screen (1007).
//! - [`encode_focus`]: focus-in and focus-out reports (1004).
//! - [`Paste`]: sanitising and bracketed paste (2004) over the parts of one paste.
//!
//! The encoders are written from the protocol documents, not from other terminals' code: xterm
//! control sequences (<https://invisible-island.net/xterm/ctlseqs/ctlseqs.html>) and the xterm
//! "modified keys" tables (<https://invisible-island.net/xterm/modified-keys.html>), the kitty
//! keyboard protocol (<https://sw.kovidgoyal.net/kitty/keyboard-protocol/>), the ConPTY
//! win32-input-mode specification in the microsoft/terminal repository
//! (`doc/specs/#4999 - Improved keyboard handling in Conpty.md`), and Microsoft Learn
//! ("KEY_EVENT_RECORD structure", "Virtual-Key Codes", "Keyboard Input" scan codes). Each module
//! names the sections it implements.
//!
//! # Mode precedence for keys (ADR-105)
//!
//! 1. **Kitty keyboard protocol**, once the program pushed the disambiguate or report-all-keys
//!    flag: plain bytes in every case, also when the console host asked for win32-input-mode
//!    (the pinned ConPTY passes them through to the program that asked for them).
//! 2. **win32-input-mode** ([`Modes::win32_input`](crate::Modes::win32_input)), when the console
//!    host asked for it: one `CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _` record per press, repeat, and
//!    release, built from the event (see "win32-input-mode records" below).
//! 3. **Kitty event types alone**, for the keys with a CSI form.
//! 4. **modifyOtherKeys** level 1 or 2, for the keys xterm calls "other" keys.
//! 5. **Legacy** xterm PC-style encoding, with application cursor and keypad modes.
//!
//! # Resolved protocol ambiguities
//!
//! Where the documents leave a choice, or disagree, the encoder does the following. The tests
//! in `tests/encode/` pin each point.
//!
//! **Legacy**
//! 1. Backspace is DEL (0x7f) and Control+Backspace is 0x08 (kitty "C0 controls" table);
//!    xterm's own default is BS. With the backarrow key mode set (DECBKM, DECSET 67) the two
//!    swap: Backspace is BS and Control+Backspace is DEL.
//! 2. Control+Shift+letter is the same C0 byte as Control+letter (xterm). kitty's own legacy
//!    mode would send `CSI u`.
//! 3. Super with a character key, Enter, Tab, Backspace, Escape, or Space has no legacy
//!    encoding and sends nothing. Cursor, editing, and function keys carry Super as modifier
//!    parameter 9 and up.
//! 4. F13 to F20 use the VT220 numbers (`CSI 25 ~` … `CSI 34 ~`); F21 to F35 send nothing
//!    outside the kitty protocol. Menu is `CSI 29 ~`.
//! 5. Application keypad uses the VT220 finals (`SS3 p` … `SS3 y`, `SS3 M`, …). Num Lock
//!    engaged overrides application mode, as xterm documents. A keypad key with Shift,
//!    Control, Alt, or Super is encoded as the equivalent main-block key.
//!
//! **modifyOtherKeys**
//! 6. The per-key behaviour follows xterm's published US PC-105 table. Two cells differ:
//!    Shift+Tab at level 1 is `CSI Z` (ctlseqs says level 2 changes it), and Backspace reports
//!    code 127 because this encoder's Backspace is DEL. At level 2 Shift alone is reported only
//!    for keys `@` to `~` (Shift+a is `CSI 27;2;65~`; Shift+2 is a plain `@`), as the table
//!    shows. Super counts like Alt. Level 3 and above are treated as 2.
//!
//! **Kitty keyboard protocol**
//! 7. Enter, Tab, and Backspace keep their legacy byte only when no modifier is held (locks
//!    do not count); with a modifier they are `CSI 13/9/127 ; m u`. They have no release event
//!    unless all keys are reported.
//! 8. Flags without disambiguate or report-all-keys leave the encoding to the other modes.
//!    Report-event-types alone adds `:2` and `:3` only to keys with a CSI form.
//! 9. With disambiguate or report-all-keys, cursor keys and F1 to F4 always use `CSI`, never
//!    `SS3`, F3 is `CSI 13 ~`, keypad Begin is `CSI E`, and application keypad mode is ignored.
//! 10. Lock modifiers are reported for keys that produce no text, and for every key once all
//!     keys are reported. Caps Lock and Num Lock count as modifier keys (reported only when all
//!     keys are); Scroll Lock is an ordinary functional key.
//! 11. Associated text is reported for presses and repeats only, never with Control, Alt, or
//!     Super held. The shifted alternate, when Shift is held, is the event's own shifted
//!     character (C-2.2: the layout's character with Shift, so also with Control held);
//!     without one, the upper case of a letter or the event's single-character text. The
//!     base-layout alternate comes from the physical key, only when it differs from the key.
//!
//! **AltGr**
//! 12. A key event with [`Modifiers::ALT_GRAPH`](console_domain::input::Modifiers::ALT_GRAPH)
//!     and text is that text: Control and Alt are not encoded (spec §8.4: AltGr produces
//!     characters). The text is plain UTF-8 and its release is silent, except under
//!     win32-input-mode, where the key is a record carrying the text (so that console programs
//!     see the key of the user's layout, ADR-105), and kitty report-all-keys together with
//!     report-associated-text: the key is reported without Control and Alt, with the text in
//!     the associated-text field. With report-all-keys alone the text stays plain, although
//!     the protocol asks for key events only: a program without the text field could not learn
//!     the character. Alt is always Meta otherwise; a client whose Option key composes a
//!     character (macOS) reports it as AltGr.
//!
//! **win32-input-mode records**
//! 13. The record is derived from the event (Microsoft Learn, "Virtual-Key Codes", and the
//!     keyboard scan code set 1). The virtual key of a character key is the event's own
//!     Windows virtual key (C-2.2) where the client sent it; otherwise that of a letter or
//!     digit is that character's code, and of another character key the code the US layout
//!     gives the physical key. A named key has its fixed code. The scan code comes from the
//!     physical key (USB HID usage),
//!     or for a character key without one from the US layout. `Uc` is the key's text, or with
//!     Control the control character Windows produces (letters and `[ \ ]`; Space stays a
//!     space). `Cs` carries the modifier sides, AltGr as left Control plus right Alt, the lock
//!     states, and `ENHANCED_KEY` for the keys Windows marks. The console host takes Shift,
//!     Control, and Alt from each key's state, but recognizes AltGr only from its own key
//!     events, so a key with AltGr is wrapped in left-Control and right-Alt records, as
//!     Windows delivers it (and the modifier keys' own events send none, rule 17). A key the
//!     record cannot describe (Super held, no virtual key and no character, or text of more
//!     than one UTF-16 unit) falls through to the next mode.
//!
//! **Paste**
//! 14. Every C0 and C1 control and DEL is removed from pasted text except tab and line breaks;
//!     with ESC and CSI gone, no bracketed-paste end marker can remain (spec §12.2). The
//!     setting that would keep other controls is not offered: no client can choose it. An
//!     empty paste sends no empty bracket.
//!
//! **Mouse**
//! 15. Alt is the protocol's "Meta" (8). Motion with no button reports button value 3. Without
//!     SGR a release reports 3; X10 coordinates are clamped to 223 and UTF-8 ones to 2015, the
//!     limits ctlseqs gives. The caller reports motion once per cell.
//! 16. With mouse tracking off, on the alternate screen, and with alternate scroll (1007) set,
//!     a wheel step up or down is a press and release of the Up or Down key.
//!
//! **Keys of contract C-2.2**
//! 17. Modifier keys pressed and released as keys of their own (left and right Shift,
//!     Control, Alt, Super) are reported only when the program asked the kitty protocol for
//!     all keys, like Caps Lock and Num Lock, as `CSI LEFT_SHIFT … RIGHT_SUPER u`, with "the
//!     modifier state including the effect for the current event": the key's own side is held
//!     on a press or repeat and released on a release, whatever the client reported, so the
//!     modifier stays set while the other side is down. Media keys are `CSI MEDIA_PLAY …
//!     MUTE_VOLUME u` once disambiguate or report-all-keys is set (they generate no text).
//!     Neither has a legacy, modifyOtherKeys, or win32-input-mode encoding: they send nothing
//!     there.
//! 18. A named key of a later contract (`NamedKey::Other`) sends nothing in any mode.

mod key;
mod kitty;
mod legacy;
mod mok;
mod mouse;
mod paste;
mod physical;
#[cfg(test)]
mod tests;
mod win32;

pub use key::encode_key;
pub use mouse::{encode_focus, encode_mouse};
pub use paste::{PASTE_END, PASTE_START, Paste};

/// Kitty keyboard protocol progressive-enhancement flags (kitty keyboard protocol,
/// "Progressive enhancement"), as [`Modes::kitty_keyboard`](crate::Modes::kitty_keyboard)
/// holds them.
pub mod kitty_flags {
    /// `0b1`: disambiguate escape codes.
    pub const DISAMBIGUATE: u8 = 0b1;
    /// `0b10`: report event types (repeat and release).
    pub const REPORT_EVENT_TYPES: u8 = 0b10;
    /// `0b100`: report alternate keys (shifted key and base-layout key).
    pub const REPORT_ALTERNATE_KEYS: u8 = 0b100;
    /// `0b1000`: report all keys as escape codes.
    pub const REPORT_ALL_KEYS: u8 = 0b1000;
    /// `0b10000`: report associated text. Defined only together with [`REPORT_ALL_KEYS`].
    pub const REPORT_TEXT: u8 = 0b1_0000;
}

/// Appends text committed by an input method (spec §8.4) and returns true, or returns false
/// when nothing is left of it. Control characters, which committed text never contains
/// (`InputEvent::validate`), are dropped.
///
/// The text is plain UTF-8, also under win32-input-mode (the console host turns it into key
/// records itself, ADR-105), except when the program asked the kitty keyboard protocol for all
/// keys with their text ([`kitty_flags::REPORT_ALL_KEYS`] and [`kitty_flags::REPORT_TEXT`]):
/// then it is one key event without a key, `CSI 0 ; ; cp:cp:… u` (kitty, "Text as code
/// points": "The key is 0 as it is not a key").
pub fn encode_text(text: &str, modes: &crate::Modes, out: &mut Vec<u8>) -> bool {
    let mut chars = text.chars().filter(|c| !c.is_control()).peekable();
    if chars.peek().is_none() {
        return false;
    }
    let text_field = kitty_flags::REPORT_ALL_KEYS | kitty_flags::REPORT_TEXT;
    if modes.kitty_keyboard & text_field == text_field {
        out.extend_from_slice(b"\x1b[0;;");
        for (index, c) in chars.enumerate() {
            if index != 0 {
                out.push(b':');
            }
            key::push_num(out, u32::from(c));
        }
        out.push(b'u');
    } else {
        chars.for_each(|c| key::push_char(out, c));
    }
    true
}
