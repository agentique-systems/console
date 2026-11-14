//! Terminal input encoding (spec §7.4, §5.7, §13.2 "Paste").
//!
//! Pure functions from platform-neutral input events and the session's current modes to the
//! bytes written to the PTY. No GPUI, no I/O, no `cfg(target_os)` logic: platform differences
//! are data in [`KeyEvent`] and [`TerminalModes`].
//!
//! - [`encode_key`]: legacy xterm keys, xterm `modifyOtherKeys`, the kitty keyboard protocol,
//!   and ConPTY win32-input-mode records, with AltGr and Option-as-Meta handling.
//! - [`encode_paste`] and [`paste_needs_confirmation`]: paste sanitisation and bracketed paste.
//! - [`encode_mouse`]: X10, normal, button-event, and any-event tracking, with and without SGR
//!   coordinates.
//! - [`encode_focus`]: focus-in and focus-out reports.
//!
//! The encoders are written from the protocol documents, not from other terminals' code: xterm
//! control sequences (<https://invisible-island.net/xterm/ctlseqs/ctlseqs.html>) and the xterm
//! "modified keys" tables (<https://invisible-island.net/xterm/modified-keys.html>), the kitty
//! keyboard protocol (<https://sw.kovidgoyal.net/kitty/keyboard-protocol/>), and the ConPTY
//! win32-input-mode specification in the microsoft/terminal repository. Each module names the
//! sections it implements.
//!
//! # Resolved protocol ambiguities
//!
//! Where the documents leave a choice, or disagree, this crate does the following. The tests
//! in `tests/encode/` pin each point.
//!
//! **Legacy**
//! 1. Backspace is DEL (0x7f) and Control+Backspace is 0x08 (kitty "C0 controls" table);
//!    xterm's own default is BS.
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
//!    code 127 because this crate's Backspace is DEL. At level 2 Shift alone is reported only
//!    for keys `@` to `~` (Shift+a is `CSI 27;2;65~`; Shift+2 is a plain `@`), as the table
//!    shows. Super counts like Alt. Level 3 and above are treated as 2.
//!
//! **Kitty keyboard protocol**
//! 7. Enter, Tab, and Backspace keep their legacy byte only when no modifier is held (locks
//!    do not count); with a modifier they are `CSI 13/9/127 ; m u`. They have no release event
//!    unless all keys are reported.
//! 8. Flags without disambiguate or report-all-keys leave the encoding to modifyOtherKeys or
//!    legacy. Report-event-types alone adds `:2` and `:3` only to keys with a CSI form.
//! 9. With disambiguate or report-all-keys, cursor keys and F1 to F4 always use `CSI`, never
//!    `SS3`, F3 is `CSI 13 ~`, keypad Begin is `CSI E`, and application keypad mode is ignored.
//! 10. Lock modifiers are reported for keys that produce no text, and for every key once all
//!     keys are reported. Caps Lock and Num Lock count as modifier keys (reported only when all
//!     keys are); Scroll Lock is an ordinary functional key.
//! 11. Associated text is reported for presses and repeats only, never with Control, Alt, or
//!     Super held. The shifted alternate appears only with Shift; the base-layout alternate
//!     only when it differs from the key.
//! 12. A modifier key's press always carries its own bit; its release reports the caller's
//!     state.
//!
//! **AltGr, Option, win32-input-mode**
//! 13. AltGr text is plain UTF-8 in every mode, also under win32-input-mode (no record), and
//!     its release is silent. The one exception is kitty report-all-keys, which forbids plain
//!     text: the key is reported without Control and Alt, with the text in the associated-text
//!     field when that flag is set.
//! 14. A composing Option key without text sends nothing (dead key), or drops Alt when Control
//!     or Super is held. Keys that produce no text always keep Alt. An unknown Option side
//!     matches a per-side setting.
//! 15. win32 records always have all six fields; `Kd` comes from [`KeyEvent::kind`]; a repeat
//!     count of 0 is sent as 1; the record is built from [`Win32Key`] alone.
//!
//! **Paste**
//! 16. DEL is stripped together with the C0 and C1 controls. The end marker is removed in its
//!     7-bit and 8-bit forms, repeatedly, whether or not bracketed paste is set; the start
//!     marker is not treated specially. An empty payload sends nothing. Any line break, also a
//!     trailing one, makes [`paste_needs_confirmation`] true.
//!
//! **Mouse**
//! 17. Alt is the protocol's "Meta" (8). Motion with no button reports button value 3. Without
//!     SGR a release reports 3 and coordinates are clamped to 223, the limit ctlseqs gives;
//!     those reports are raw bytes, not UTF-8. The caller reports motion once per cell.

mod event;
mod key;
mod kitty;
mod legacy;
mod modes;
mod mok;
mod mouse;
mod paste;
mod win32;

pub use event::{
    AltSide, Key, KeyEvent, KeyEventKind, KeypadKey, MediaKey, ModifierKey, Modifiers, MouseButton,
    MouseEvent, MouseEventKind, Win32Key, win32_state,
};
pub use key::encode_key;
pub use modes::{MouseMode, OptionAsMeta, TerminalModes, kitty_flags};
pub use mouse::{encode_focus, encode_mouse};
pub use paste::{PASTE_END, PASTE_START, PasteOptions, encode_paste, paste_needs_confirmation};
