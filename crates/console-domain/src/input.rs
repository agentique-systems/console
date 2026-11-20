//! Input events for a live run (spec §4.6, §5.5).
//!
//! Clients send events with full information and never encode bytes: the session host is the
//! only component that knows the terminal's current modes when input is written, so it encodes
//! keys (legacy, application cursor and keypad, modifyOtherKeys, kitty keyboard protocol,
//! win32-input-mode), mouse reports, focus reports, and bracketed paste (spec §5.5, D-05).

use crate::ids::RunId;
use crate::limits::{MAX_TERMINAL_COLS, MAX_TERMINAL_ROWS, has_control_chars};
use crate::time::Timestamp;

/// Longest text a single key event may produce, in bytes *(tunable)*: a key produces a few
/// characters at most (a dead key and a base character, a ligature key).
pub const MAX_KEY_TEXT_BYTES: usize = 32;

/// The wire values of the named keys this build knows: 1 to this number
/// (`console.common.v1.NamedKey`). [`NamedKey::Other`] never holds one of them, nor 0.
pub const KNOWN_NAMED_KEY_VALUES: i32 = 70;

/// A key that produces no character of its own (spec §5.5 "key").
///
/// Since contract C-2.2 the modifier keys are keys of their own too ([`NamedKey::ShiftLeft`] to
/// [`NamedKey::SuperRight`]): a client may report pressing and releasing them. Their event's
/// [`KeyEvent::modifiers`] holds the other modifiers held and may or may not hold the key's own;
/// an encoder applies the event's effect itself (spec §5.5). The media keys follow
/// ([`NamedKey::MediaPlay`] to [`NamedKey::VolumeMute`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)] // The names are the keys.
pub enum NamedKey {
    Escape,
    Enter,
    Tab,
    Backspace,
    Insert,
    Delete,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    Keypad0,
    Keypad1,
    Keypad2,
    Keypad3,
    Keypad4,
    Keypad5,
    Keypad6,
    Keypad7,
    Keypad8,
    Keypad9,
    KeypadDecimal,
    KeypadDivide,
    KeypadMultiply,
    KeypadSubtract,
    KeypadAdd,
    KeypadEnter,
    KeypadEqual,
    KeypadSeparator,
    KeypadLeft,
    KeypadRight,
    KeypadUp,
    KeypadDown,
    KeypadPageUp,
    KeypadPageDown,
    KeypadHome,
    KeypadEnd,
    KeypadInsert,
    KeypadDelete,
    KeypadBegin,
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    SuperLeft,
    SuperRight,
    MediaPlay,
    MediaPause,
    MediaPlayPause,
    MediaReverse,
    MediaStop,
    MediaFastForward,
    MediaRewind,
    MediaTrackNext,
    MediaTrackPrevious,
    MediaRecord,
    VolumeDown,
    VolumeUp,
    VolumeMute,
    /// A key of a later protocol minor, kept by its wire value so that whoever passes the event
    /// on passes the same key on: never 0 and never the value of a key this build knows
    /// ([`KNOWN_NAMED_KEY_VALUES`]). An unknown key never makes an event invalid; encoders that
    /// do not know it produce nothing for it.
    Other(i32),
}

/// The key of a key event (spec §5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// A key that produces a character: the character it produces without modifiers on the
    /// current layout (for example `a` for the A key, also with Shift). Never a control
    /// character.
    Char(char),
    /// A key without a character of its own.
    Named(NamedKey),
    /// Function key F1 to F35.
    Function(u8),
}

/// Whether a key went down, repeated, or went up (spec §5.5 "repeat"; releases serve the kitty
/// keyboard protocol).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyAction {
    /// Pressed.
    Press,
    /// Auto-repeated while held.
    Repeat,
    /// Released.
    Release,
}

/// Modifier keys held during an event, with side, plus lock states (spec §5.5 "modifiers with
/// side, AltGr state"). When a platform does not report the side, the left bit is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Modifiers(u16);

impl Modifiers {
    /// Left Shift.
    pub const SHIFT_LEFT: Modifiers = Modifiers(1);
    /// Right Shift.
    pub const SHIFT_RIGHT: Modifiers = Modifiers(1 << 1);
    /// Left Control.
    pub const CTRL_LEFT: Modifiers = Modifiers(1 << 2);
    /// Right Control.
    pub const CTRL_RIGHT: Modifiers = Modifiers(1 << 3);
    /// Left Alt (Option on macOS).
    pub const ALT_LEFT: Modifiers = Modifiers(1 << 4);
    /// Right Alt (Option on macOS), when it is not AltGr.
    pub const ALT_RIGHT: Modifiers = Modifiers(1 << 5);
    /// Left Super (Windows key, Command on macOS).
    pub const SUPER_LEFT: Modifiers = Modifiers(1 << 6);
    /// Right Super.
    pub const SUPER_RIGHT: Modifiers = Modifiers(1 << 7);
    /// AltGr (ISO Level 3 Shift) is held as a character-producing modifier (spec §8.4).
    pub const ALT_GRAPH: Modifiers = Modifiers(1 << 8);
    /// Caps Lock is on.
    pub const CAPS_LOCK: Modifiers = Modifiers(1 << 9);
    /// Num Lock is on.
    pub const NUM_LOCK: Modifiers = Modifiers(1 << 10);

    const ALL: u16 = (1 << 11) - 1;

    /// No modifier.
    #[must_use]
    pub const fn empty() -> Self {
        Modifiers(0)
    }

    /// The modifiers from their bits; `None` when an undefined bit is set.
    #[must_use]
    pub const fn from_bits(bits: u16) -> Option<Self> {
        if bits & !Self::ALL == 0 { Some(Modifiers(bits)) } else { None }
    }

    /// The bits.
    #[must_use]
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// True when every modifier of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Modifiers) -> bool {
        self.0 & other.0 == other.0
    }

    /// Either Shift.
    #[must_use]
    pub const fn shift(self) -> bool {
        self.0 & (Self::SHIFT_LEFT.0 | Self::SHIFT_RIGHT.0) != 0
    }

    /// Either Control.
    #[must_use]
    pub const fn ctrl(self) -> bool {
        self.0 & (Self::CTRL_LEFT.0 | Self::CTRL_RIGHT.0) != 0
    }

    /// Either Alt.
    #[must_use]
    pub const fn alt(self) -> bool {
        self.0 & (Self::ALT_LEFT.0 | Self::ALT_RIGHT.0) != 0
    }

    /// These modifiers without those of `other`.
    #[must_use]
    pub const fn without(self, other: Modifiers) -> Modifiers {
        Modifiers(self.0 & !other.0)
    }
}

impl std::ops::BitOr for Modifiers {
    type Output = Modifiers;

    fn bitor(self, rhs: Modifiers) -> Modifiers {
        Modifiers(self.0 | rhs.0)
    }
}

/// A key event with full information (spec §5.5).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyEvent {
    /// The key.
    pub key: Key,
    /// Press, repeat, or release.
    pub action: KeyAction,
    /// Modifiers held.
    pub modifiers: Modifiers,
    /// The text the event produced on the current layout with these modifiers (after dead
    /// keys and AltGr); empty when it produced none. Never contains control characters.
    pub text: String,
    /// The physical key, as a USB HID usage ID on the Keyboard/Keypad page (0x07), where the
    /// platform provides it.
    pub physical: Option<u16>,
    /// For a character key, the character it produces with Shift and no other modifier on the
    /// current layout, locks off (for example `A` for the A key, `@` for the 2 key of a US
    /// layout), where the platform provides it (since C-2.2). Never a control character; only
    /// a [`Key::Char`] has one.
    pub shifted: Option<char>,
    /// The Windows virtual-key code of the key (`VK_*`, 1 to 254), where the platform provides
    /// it (since C-2.2).
    pub windows_vk: Option<u16>,
}

/// The largest Windows virtual-key code (Microsoft Learn, "Virtual-Key Codes": `VK_OEM_CLEAR`).
pub const MAX_WINDOWS_VK: u16 = 0xFE;

/// A mouse button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)] // The names are the buttons.
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
    Back,
    Forward,
}

/// What a mouse event reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseAction {
    /// A button went down (wheel steps are presses of the wheel buttons).
    Press,
    /// A button went up.
    Release,
    /// The pointer moved, with `button` held if any.
    Move,
}

/// A mouse event over a live screen, in screen cells (spec §4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MouseEvent {
    /// What happened.
    pub action: MouseAction,
    /// The button; `None` only for a move with no button held.
    pub button: Option<MouseButton>,
    /// Column, from 0.
    pub col: u16,
    /// Row, from 0.
    pub row: u16,
    /// Modifiers held.
    pub modifiers: Modifiers,
}

/// An input event for a live run (spec §4.6: "keys, text, paste, mouse, and focus events").
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum InputEvent {
    /// A key.
    Key(KeyEvent),
    /// Text committed by an input method (spec §8.4).
    Text(String),
    /// One part of a paste (spec §4.6, §12.2).
    Paste(PastePart),
    /// A mouse event.
    Mouse(MouseEvent),
    /// The client's focus on the live cell was gained (`true`) or lost.
    Focus(bool),
}

/// One part of a paste. A paste larger than a frame is sent in several parts; one that fits is
/// one part with both `first` and `last` set.
///
/// The parts of a paste are consecutive in the kernel session's input order: nothing else is
/// written between the first and the last part. The session host treats the parts as one text:
/// it sanitizes the whole paste (a sequence split between two parts is still removed, spec
/// §12.2) and writes one bracketed-paste start before the first part and one end after the last
/// when the program enabled bracketed paste (spec §4.6). A paste whose sender went away is ended
/// by an empty part with only `last` set.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PastePart {
    /// The text of this part. Newlines and controls are the session host's to sanitize.
    pub text: String,
    /// This part starts the paste.
    pub first: bool,
    /// This part ends the paste.
    pub last: bool,
}

/// Why an input event was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    /// A character key is a control character, a function key is outside F1–F35, an unknown
    /// named key holds 0 or a known key's value, a shifted character is a control character or
    /// belongs to a key that is no character key, or a Windows virtual key is outside 1–254.
    #[error("invalid key")]
    BadKey,
    /// Key or input-method text is too long or contains control characters.
    #[error("invalid text")]
    BadText,
    /// Committed text, or a paste part other than an ending one, is empty.
    #[error("empty text")]
    Empty,
    /// A press or release without a button, or a position outside the largest screen.
    #[error("invalid mouse event")]
    BadMouse,
}

impl InputEvent {
    /// Checks the event: character keys are not controls, function keys are F1–F35, an unknown
    /// named key holds neither 0 nor a known key's value, a shifted character belongs to a
    /// character key and is no control, a Windows virtual key is 1–254, key text is at most
    /// [`MAX_KEY_TEXT_BYTES`] and input-method text is non-empty, both without control
    /// characters; a paste part is non-empty unless it only ends a paste (its controls are the
    /// session host's to sanitize, spec §12.2); mouse presses and releases name a button and
    /// positions fit the largest terminal.
    pub fn validate(&self) -> Result<(), InputError> {
        match self {
            InputEvent::Key(key) => {
                match key.key {
                    Key::Char(c) if c.is_control() => return Err(InputError::BadKey),
                    Key::Function(n) if !(1..=35).contains(&n) => return Err(InputError::BadKey),
                    Key::Named(NamedKey::Other(value))
                        if (0..=KNOWN_NAMED_KEY_VALUES).contains(&value) =>
                    {
                        return Err(InputError::BadKey);
                    }
                    _ => {}
                }
                let shifted_ok = match key.shifted {
                    None => true,
                    Some(shifted) => matches!(key.key, Key::Char(_)) && !shifted.is_control(),
                };
                let vk_ok = key.windows_vk.is_none_or(|vk| (1..=MAX_WINDOWS_VK).contains(&vk));
                if !shifted_ok || !vk_ok {
                    return Err(InputError::BadKey);
                }
                if key.text.len() > MAX_KEY_TEXT_BYTES || has_control_chars(&key.text) {
                    return Err(InputError::BadText);
                }
            }
            InputEvent::Text(text) => {
                if text.is_empty() {
                    return Err(InputError::Empty);
                }
                if has_control_chars(text) {
                    return Err(InputError::BadText);
                }
            }
            InputEvent::Paste(part) => {
                let only_ends = part.last && !part.first;
                if part.text.is_empty() && !only_ends {
                    return Err(InputError::Empty);
                }
            }
            InputEvent::Mouse(mouse) => {
                let needs_button = mouse.action != MouseAction::Move;
                if (needs_button && mouse.button.is_none())
                    || mouse.col >= MAX_TERMINAL_COLS
                    || mouse.row >= MAX_TERMINAL_ROWS
                {
                    return Err(InputError::BadMouse);
                }
            }
            InputEvent::Focus(_) => {}
        }
        Ok(())
    }
}

/// Why the daemon refuses an input event because of paste ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PasteRefusal {
    /// A paste is open on this kernel session: other input waits until it ends (`BUSY`).
    #[error("a paste is in progress on this kernel session")]
    PasteOpen,
    /// A paste part that does not continue the open paste: from another client or run, `first`
    /// while a paste is open, or a later part while none is (`UNSUPPORTED`).
    #[error("this paste part does not continue the open paste")]
    OutOfOrder,
}

/// How long an open paste may go without a part before the daemon ends it, in milliseconds
/// *(tunable)*: a client that stalls mid-paste cannot hold a kernel session's input forever.
pub const PASTE_TIMEOUT_MS: u64 = 5_000;

/// The daemon's paste order for one kernel session (spec §4.6, §12.2): the parts of a paste
/// stay consecutive in the input order.
///
/// At most one paste is open. While it is open, any other input to the session is refused with
/// [`PasteRefusal::PasteOpen`]; a part that does not continue it is refused with
/// [`PasteRefusal::OutOfOrder`]. The daemon sends the ending part itself when the pasting client
/// goes away ([`PasteOrder::client_gone`]), when the run ends ([`PasteOrder::run_ended`]), and
/// when the paste has seen no part for [`PASTE_TIMEOUT_MS`] ([`PasteOrder::expire`], called
/// before [`PasteOrder::admit`] and on a timer), so the session host always writes the
/// bracketed-paste end. `C` identifies a client connection; the caller supplies the time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteOrder<C> {
    open: Option<(C, RunId, Timestamp)>,
}

impl<C> Default for PasteOrder<C> {
    fn default() -> Self {
        Self { open: None }
    }
}

impl<C: Copy + Eq> PasteOrder<C> {
    /// No paste open.
    #[must_use]
    pub const fn new() -> Self {
        Self { open: None }
    }

    /// The open paste: its client and run.
    #[must_use]
    pub fn open(&self) -> Option<(C, RunId)> {
        self.open.map(|(client, run, _)| (client, run))
    }

    /// Decides on an input event from `client` for `run` at `now`: forward it (`Ok`) or refuse
    /// it.
    pub fn admit(
        &mut self,
        client: C,
        run: RunId,
        event: &InputEvent,
        now: Timestamp,
    ) -> Result<(), PasteRefusal> {
        let part = match event {
            InputEvent::Paste(part) => part,
            _ if self.open.is_some() => return Err(PasteRefusal::PasteOpen),
            _ => return Ok(()),
        };
        match self.open {
            None if part.first => {
                if !part.last {
                    self.open = Some((client, run, now));
                }
                Ok(())
            }
            Some((owner, open, _)) if (owner, open) == (client, run) && !part.first => {
                self.open = (!part.last).then_some((client, run, now));
                Ok(())
            }
            _ => Err(PasteRefusal::OutOfOrder),
        }
    }

    /// Ends an open paste that has seen no part for [`PASTE_TIMEOUT_MS`] at `now`: the ending
    /// part to send for it.
    pub fn expire(&mut self, now: Timestamp) -> Option<(RunId, InputEvent)> {
        match self.open {
            Some((_, run, last)) if now.0.saturating_sub(last.0) >= PASTE_TIMEOUT_MS => {
                self.open = None;
                Some((run, Self::ending()))
            }
            _ => None,
        }
    }

    /// The client went away: if it had a paste open, the ending part to send for it.
    pub fn client_gone(&mut self, client: C) -> Option<(RunId, InputEvent)> {
        match self.open {
            Some((owner, run, _)) if owner == client => {
                self.open = None;
                Some((run, Self::ending()))
            }
            _ => None,
        }
    }

    /// The run ended: if a paste was open for it, the ending part to send for it.
    pub fn run_ended(&mut self, run: RunId) -> Option<(RunId, InputEvent)> {
        match self.open {
            Some((_, open, _)) if open == run => {
                self.open = None;
                Some((run, Self::ending()))
            }
            _ => None,
        }
    }

    fn ending() -> InputEvent {
        InputEvent::Paste(PastePart { text: String::new(), first: false, last: true })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_event(key: Key, text: &str) -> KeyEvent {
        KeyEvent {
            key,
            action: KeyAction::Press,
            modifiers: Modifiers::empty(),
            text: text.into(),
            physical: Some(0x04),
            shifted: None,
            windows_vk: None,
        }
    }

    fn key(key: Key, text: &str) -> InputEvent {
        InputEvent::Key(key_event(key, text))
    }

    #[test]
    fn key_events_carry_full_information() {
        // AltGr+Q on a German layout produces "@" (spec §5.5, §8.4).
        let altgr = InputEvent::Key(KeyEvent {
            key: Key::Char('q'),
            action: KeyAction::Press,
            modifiers: Modifiers::ALT_GRAPH,
            text: "@".into(),
            physical: Some(0x14),
            shifted: Some('Q'),
            windows_vk: Some(0x51),
        });
        assert_eq!(altgr.validate(), Ok(()));
        assert_eq!(key(Key::Named(NamedKey::KeypadEnter), "").validate(), Ok(()));
        assert_eq!(key(Key::Function(35), "").validate(), Ok(()));
        assert_eq!(key(Key::Function(0), "").validate(), Err(InputError::BadKey));
        assert_eq!(key(Key::Function(36), "").validate(), Err(InputError::BadKey));
        assert_eq!(key(Key::Char('\u{3}'), "").validate(), Err(InputError::BadKey));
        // A client never sends bytes: Ctrl+C is the C key with Control, no control text.
        assert_eq!(key(Key::Char('c'), "\u{3}").validate(), Err(InputError::BadText));
        assert_eq!(
            key(Key::Char('a'), &"a".repeat(MAX_KEY_TEXT_BYTES + 1)).validate(),
            Err(InputError::BadText)
        );
    }

    #[test]
    fn shifted_characters_virtual_keys_and_later_keys_are_checked() {
        // C-2.2: the layout's shifted character of a character key, and the Windows virtual key.
        let two = KeyEvent {
            shifted: Some('@'),
            windows_vk: Some(0x32),
            ..key_event(Key::Char('2'), "")
        };
        assert_eq!(InputEvent::Key(two.clone()).validate(), Ok(()));
        let space = KeyEvent { shifted: Some(' '), ..key_event(Key::Char(' '), " ") };
        assert_eq!(InputEvent::Key(space).validate(), Ok(()));
        for bad in [
            KeyEvent { shifted: Some('\u{1b}'), ..two.clone() },
            KeyEvent { shifted: Some('A'), ..key_event(Key::Named(NamedKey::Enter), "") },
            KeyEvent { shifted: Some('A'), ..key_event(Key::Function(1), "") },
            KeyEvent { windows_vk: Some(0), ..two.clone() },
            KeyEvent { windows_vk: Some(MAX_WINDOWS_VK + 1), ..two.clone() },
        ] {
            assert_eq!(InputEvent::Key(bad.clone()).validate(), Err(InputError::BadKey), "{bad:?}");
        }
        let vk = KeyEvent { windows_vk: Some(MAX_WINDOWS_VK), ..two };
        assert_eq!(InputEvent::Key(vk).validate(), Ok(()));
        // Modifier and media keys are keys of their own.
        for named in [NamedKey::ShiftRight, NamedKey::SuperLeft, NamedKey::VolumeMute] {
            assert_eq!(key(Key::Named(named), "").validate(), Ok(()));
        }
        // A key of a later minor is valid; it never aliases a known key or "unspecified".
        assert_eq!(
            key(Key::Named(NamedKey::Other(KNOWN_NAMED_KEY_VALUES + 1)), "").validate(),
            Ok(())
        );
        assert_eq!(key(Key::Named(NamedKey::Other(-3)), "").validate(), Ok(()));
        for known in [0, 1, KNOWN_NAMED_KEY_VALUES] {
            assert_eq!(
                key(Key::Named(NamedKey::Other(known)), "").validate(),
                Err(InputError::BadKey),
                "{known}"
            );
        }
    }

    #[test]
    fn modifiers_keep_their_side() {
        let m = Modifiers::CTRL_RIGHT | Modifiers::SHIFT_LEFT;
        assert!(m.ctrl() && m.shift() && !m.alt());
        assert!(m.contains(Modifiers::CTRL_RIGHT) && !m.contains(Modifiers::CTRL_LEFT));
        assert_eq!(Modifiers::from_bits(m.bits()), Some(m));
        assert_eq!(Modifiers::from_bits(1 << 11), None);
        assert_eq!(m.without(Modifiers::CTRL_RIGHT), Modifiers::SHIFT_LEFT);
        assert_eq!(m.without(Modifiers::CTRL_LEFT), m, "the other side stays");
    }

    #[test]
    fn text_paste_mouse_and_focus_are_checked() {
        assert_eq!(InputEvent::Text("日本".into()).validate(), Ok(()));
        assert_eq!(InputEvent::Text(String::new()).validate(), Err(InputError::Empty));
        assert_eq!(InputEvent::Text("a\nb".into()).validate(), Err(InputError::BadText));
        // Paste may hold newlines and controls; the session host sanitizes it (spec §12.2).
        let whole = |text: &str| {
            InputEvent::Paste(PastePart { text: text.into(), first: true, last: true })
        };
        assert_eq!(whole("line 1\nline 2\u{1b}[201~").validate(), Ok(()));
        assert_eq!(whole("").validate(), Err(InputError::Empty));
        // A paste larger than a frame comes in parts; an empty last part ends an abandoned one.
        let part = |text: &str, first, last| {
            InputEvent::Paste(PastePart { text: text.into(), first, last })
        };
        assert_eq!(part("a", true, false).validate(), Ok(()));
        assert_eq!(part("b", false, false).validate(), Ok(()));
        assert_eq!(part("", false, true).validate(), Ok(()));
        assert_eq!(part("", false, false).validate(), Err(InputError::Empty));
        assert_eq!(part("", true, false).validate(), Err(InputError::Empty));
        let click = MouseEvent {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            col: 3,
            row: 4,
            modifiers: Modifiers::empty(),
        };
        assert_eq!(InputEvent::Mouse(click).validate(), Ok(()));
        let hover = MouseEvent { action: MouseAction::Move, button: None, ..click };
        assert_eq!(InputEvent::Mouse(hover).validate(), Ok(()));
        let buttonless = MouseEvent { action: MouseAction::Release, button: None, ..click };
        assert_eq!(InputEvent::Mouse(buttonless).validate(), Err(InputError::BadMouse));
        let far = MouseEvent { col: MAX_TERMINAL_COLS, ..click };
        assert_eq!(InputEvent::Mouse(far).validate(), Err(InputError::BadMouse));
        assert_eq!(InputEvent::Focus(true).validate(), Ok(()));
    }

    const T: Timestamp = Timestamp(1_000);

    fn paste(text: &str, first: bool, last: bool) -> InputEvent {
        InputEvent::Paste(PastePart { text: text.into(), first, last })
    }

    #[test]
    fn a_paste_in_parts_stays_together() {
        let run = RunId::new();
        let mut order = PasteOrder::<u32>::new();
        let key = InputEvent::Focus(true);
        assert_eq!(order.admit(1, run, &key, T), Ok(()), "no paste open");
        assert_eq!(order.admit(1, run, &paste("a", true, false), T), Ok(()));
        assert_eq!(order.open(), Some((1, run)));
        // Other input waits, from any client.
        assert_eq!(order.admit(2, run, &key, T), Err(PasteRefusal::PasteOpen));
        assert_eq!(order.admit(1, run, &key, T), Err(PasteRefusal::PasteOpen));
        // Parts that do not continue the open paste.
        assert_eq!(
            order.admit(2, run, &paste("x", false, false), T),
            Err(PasteRefusal::OutOfOrder)
        );
        assert_eq!(order.admit(1, run, &paste("x", true, false), T), Err(PasteRefusal::OutOfOrder));
        assert_eq!(
            order.admit(1, RunId::new(), &paste("x", false, false), T),
            Err(PasteRefusal::OutOfOrder)
        );
        assert_eq!(order.admit(1, run, &paste("b", false, false), T), Ok(()));
        assert_eq!(order.admit(1, run, &paste("c", false, true), T), Ok(()));
        assert_eq!(order.open(), None);
        assert_eq!(order.admit(2, run, &key, T), Ok(()));
        // A later part with no paste open, and a whole paste in one part.
        assert_eq!(order.admit(1, run, &paste("x", false, true), T), Err(PasteRefusal::OutOfOrder));
        assert_eq!(order.admit(1, run, &paste("whole", true, true), T), Ok(()));
        assert_eq!(order.open(), None);
    }

    #[test]
    fn the_daemon_ends_an_abandoned_paste() {
        let run = RunId::new();
        let mut order = PasteOrder::<u32>::new();
        order.admit(1, run, &paste("a", true, false), T).unwrap();
        assert_eq!(order.client_gone(2), None, "another client");
        let (to, ending) = order.client_gone(1).unwrap();
        assert_eq!(to, run);
        assert_eq!(ending, paste("", false, true));
        assert_eq!(ending.validate(), Ok(()));
        assert_eq!(order.open(), None);

        order.admit(3, run, &paste("a", true, false), T).unwrap();
        assert_eq!(order.run_ended(RunId::new()), None, "another run");
        assert_eq!(order.run_ended(run), Some((run, paste("", false, true))));
        assert_eq!(order.admit(4, run, &InputEvent::Focus(false), T), Ok(()));
    }

    #[test]
    fn a_stalled_paste_expires() {
        let run = RunId::new();
        let mut order = PasteOrder::<u32>::new();
        let at = |ms: u64| Timestamp(ms);
        order.admit(1, run, &paste("a", true, false), at(10_000)).unwrap();
        assert_eq!(order.expire(at(10_000 + PASTE_TIMEOUT_MS - 1)), None, "not yet");
        // A part keeps the paste alive.
        order.admit(1, run, &paste("b", false, false), at(14_000)).unwrap();
        assert_eq!(order.expire(at(10_000 + PASTE_TIMEOUT_MS)), None);
        assert_eq!(
            order.admit(2, run, &InputEvent::Focus(true), at(15_000)),
            Err(PasteRefusal::PasteOpen)
        );
        // No part for the timeout: the daemon ends it, and other input flows again.
        assert_eq!(
            order.expire(at(14_000 + PASTE_TIMEOUT_MS)),
            Some((run, paste("", false, true)))
        );
        assert_eq!(order.open(), None);
        assert_eq!(order.admit(2, run, &InputEvent::Focus(true), at(20_000)), Ok(()));
        assert_eq!(order.expire(at(u64::MAX)), None, "nothing open");
        // The late part of the expired paste no longer continues anything.
        assert_eq!(
            order.admit(1, run, &paste("c", false, true), at(20_001)),
            Err(PasteRefusal::OutOfOrder)
        );
    }
}
