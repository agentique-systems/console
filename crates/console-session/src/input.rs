//! Input events into bytes for the pseudoterminal (spec §4.6, §5.5, §12.2): committed text and
//! pastes.
//!
//! Key encoding with the terminal's current modes (legacy, application cursor and keypad,
//! modifyOtherKeys, the kitty keyboard protocol, win32-input-mode), mouse reports, and focus
//! reports belong to the key encoder of `console-terminal` (spec §5.5, D-05), which the session
//! host uses from M1. Until then a key event writes only the text it produced when no Control,
//! Alt, or Super modifier is held (AltGr produces characters and is allowed), and mouse and
//! focus events write nothing.
//!
//! **Pastes** (spec §4.6, §12.2): the parts of one paste are one text. Control characters other
//! than tab and line breaks are removed (which also removes every `ESC`, so the text can never
//! contain the bracketed-paste end marker), line breaks (`\n`, `\r\n`, `\r`) are sent as one CR
//! each, also when `\r` and `\n` arrive in different parts, and the paste is wrapped in
//! bracketed-paste markers when the program had enabled them (mode 2004) when the first part
//! arrived.

use console_domain::input::{InputEvent, KeyAction, Modifiers, PastePart};

/// Bracketed-paste start (`CSI 200 ~`).
const PASTE_START: &[u8] = b"\x1b[200~";
/// Bracketed-paste end (`CSI 201 ~`).
const PASTE_END: &[u8] = b"\x1b[201~";

/// The state of a paste whose last part has not arrived yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OpenPaste {
    /// The paste is wrapped in bracketed-paste markers.
    bracketed: bool,
    /// The last line-break character written was a CR, so an LF that follows belongs to it.
    after_cr: bool,
}

/// Encodes input events for one kernel session's pseudoterminal. Holds the state of an open
/// paste across its parts.
#[derive(Debug, Clone, Default)]
pub struct InputEncoder {
    paste: Option<OpenPaste>,
}

impl InputEncoder {
    /// A new encoder with no paste open.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The bytes `event` writes to the pseudoterminal; `bracketed_paste` is whether the program
    /// enabled bracketed paste (mode 2004). Empty when the event writes nothing.
    #[must_use]
    pub fn encode(&mut self, event: &InputEvent, bracketed_paste: bool) -> Vec<u8> {
        match event {
            InputEvent::Text(text) => text.as_bytes().to_vec(),
            InputEvent::Key(key) => {
                let reserved = Modifiers::CTRL_LEFT
                    | Modifiers::CTRL_RIGHT
                    | Modifiers::ALT_LEFT
                    | Modifiers::ALT_RIGHT
                    | Modifiers::SUPER_LEFT
                    | Modifiers::SUPER_RIGHT;
                if key.action == KeyAction::Release || key.modifiers.bits() & reserved.bits() != 0 {
                    Vec::new()
                } else {
                    key.text.as_bytes().to_vec()
                }
            }
            InputEvent::Paste(part) => self.paste(part, bracketed_paste),
            InputEvent::Mouse(_) | InputEvent::Focus(_) => Vec::new(),
        }
    }

    fn paste(&mut self, part: &PastePart, bracketed_paste: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(part.text.len() + PASTE_START.len() + PASTE_END.len());
        if part.first {
            // A new paste ends one that was left open (the daemon never does that).
            if let Some(open) = self.paste.take()
                && open.bracketed
            {
                out.extend_from_slice(PASTE_END);
            }
            if bracketed_paste {
                out.extend_from_slice(PASTE_START);
            }
            self.paste = Some(OpenPaste { bracketed: bracketed_paste, after_cr: false });
        }
        // A later part with no paste open continues as an unbracketed paste.
        let open = self.paste.get_or_insert(OpenPaste { bracketed: false, after_cr: false });
        for c in part.text.chars() {
            match c {
                '\r' => {
                    out.push(b'\r');
                    open.after_cr = true;
                }
                '\n' => {
                    if !open.after_cr {
                        out.push(b'\r');
                    }
                    open.after_cr = false;
                }
                '\t' => {
                    out.push(b'\t');
                    open.after_cr = false;
                }
                // Removed (spec §12.2); a removed character does not separate CR from LF.
                c if c.is_control() => {}
                c => {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                    open.after_cr = false;
                }
            }
        }
        if part.last {
            if open.bracketed {
                out.extend_from_slice(PASTE_END);
            }
            self.paste = None;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use console_domain::input::{Key, KeyEvent, NamedKey};

    use super::*;

    fn part(text: &str, first: bool, last: bool) -> InputEvent {
        InputEvent::Paste(PastePart { text: text.into(), first, last })
    }

    fn key(text: &str, modifiers: Modifiers, action: KeyAction) -> InputEvent {
        InputEvent::Key(KeyEvent {
            key: Key::Char('a'),
            action,
            modifiers,
            text: text.into(),
            physical: None,
        })
    }

    #[test]
    fn text_and_plain_keys_write_their_text() {
        let mut encoder = InputEncoder::new();
        assert_eq!(encoder.encode(&InputEvent::Text("日本".into()), false), "日本".as_bytes());
        assert_eq!(encoder.encode(&key("a", Modifiers::empty(), KeyAction::Press), false), b"a");
        assert_eq!(
            encoder.encode(&key("A", Modifiers::SHIFT_LEFT, KeyAction::Repeat), false),
            b"A"
        );
        assert_eq!(encoder.encode(&key("@", Modifiers::ALT_GRAPH, KeyAction::Press), false), b"@");
    }

    #[test]
    fn keys_that_need_the_key_encoder_write_nothing_yet() {
        let mut encoder = InputEncoder::new();
        for modifiers in [Modifiers::CTRL_LEFT, Modifiers::ALT_RIGHT, Modifiers::SUPER_LEFT] {
            assert!(encoder.encode(&key("c", modifiers, KeyAction::Press), false).is_empty());
        }
        assert!(
            encoder.encode(&key("a", Modifiers::empty(), KeyAction::Release), false).is_empty()
        );
        let enter = InputEvent::Key(KeyEvent {
            key: Key::Named(NamedKey::Enter),
            action: KeyAction::Press,
            modifiers: Modifiers::empty(),
            text: String::new(),
            physical: None,
        });
        assert!(encoder.encode(&enter, false).is_empty());
        assert!(encoder.encode(&InputEvent::Focus(true), true).is_empty());
    }

    #[test]
    fn a_paste_is_sanitized_and_bracketed_as_one_text() {
        let mut encoder = InputEncoder::new();
        let mut out = encoder.encode(&part("one\r", true, false), true);
        // CR and LF in different parts are one line break; ESC sequences lose their ESC.
        out.extend(encoder.encode(&part("\ntwo\x1b[201~\x07\tx\n", false, false), false));
        out.extend(encoder.encode(&part("three\r\rfour", false, true), false));
        assert_eq!(out, b"\x1b[200~one\rtwo[201~\tx\rthree\r\rfour\x1b[201~");
        // The mode at the first part decides; nothing is open afterwards.
        assert_eq!(encoder.encode(&part("a\nb", true, true), false), b"a\rb");
    }

    #[test]
    fn a_new_paste_closes_one_left_open_and_an_ending_part_closes_an_abandoned_one() {
        let mut encoder = InputEncoder::new();
        assert_eq!(encoder.encode(&part("a", true, false), true), b"\x1b[200~a");
        assert_eq!(encoder.encode(&part("b", true, false), true), b"\x1b[201~\x1b[200~b");
        assert_eq!(encoder.encode(&part("", false, true), true), b"\x1b[201~");
    }
}
