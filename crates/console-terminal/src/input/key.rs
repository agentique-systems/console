//! `encode_key`: the event as the encoders see it, and the mode precedence (spec §5.5;
//! ADR-105).

use console_domain::input::{self as domain, KeyAction, KeyEvent, NamedKey};

use super::kitty_flags::{DISAMBIGUATE, REPORT_ALL_KEYS, REPORT_TEXT};
use super::{kitty, legacy, mok, physical, win32};
use crate::screen::Modes;

/// Appends the bytes for `event` to `out` and returns true, or returns false and leaves `out`
/// untouched when the event produces nothing in the current modes (spec §5.5, §4.6). The
/// precedence of the modes and the resolved ambiguities are listed in the module documentation
/// of [`crate::input`].
///
/// The appended bytes are always valid UTF-8: ASCII control sequences and the event's text.
pub fn encode_key(event: &KeyEvent, modes: &Modes, out: &mut Vec<u8>) -> bool {
    let Some(resolved) = Resolved::new(event) else {
        return false;
    };
    let flags = modes.kitty_keyboard;
    let kitty_claims = flags & (DISAMBIGUATE | REPORT_ALL_KEYS) != 0;
    if modes.win32_input && !kitty_claims && win32::encode(&resolved, out) {
        return true;
    }
    // AltGr text is plain text unless the program asked for all keys with their text: without
    // the text field it could not learn the character.
    let text_field = REPORT_ALL_KEYS | REPORT_TEXT;
    if let Some(text) = resolved.composed_text
        && flags & text_field != text_field
    {
        if resolved.kind == KeyAction::Release {
            return false;
        }
        out.extend_from_slice(text.as_bytes());
        return true;
    }
    if let Some(done) = kitty::encode(&resolved, flags, modes, out) {
        return done;
    }
    if resolved.kind == KeyAction::Release {
        return false;
    }
    if modes.modify_other_keys >= 1 && mok::encode(&resolved, modes.modify_other_keys, out) {
        return true;
    }
    legacy::encode(&resolved, modes, out)
}

/// A key, as the encoders tell keys apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Key {
    /// A character key, by the character it produces without modifiers, lower case. Never a
    /// control character and never a space.
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Space,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    /// F1 to F35; other numbers encode to nothing.
    F(u8),
    Keypad(KeypadKey),
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    /// A modifier key pressed or released as a key of its own (C-2.2), by the modifier bit of
    /// its side.
    Modifier(domain::Modifiers),
    /// A media key (C-2.2): [`NamedKey::MediaPlay`] to [`NamedKey::VolumeMute`].
    Media(NamedKey),
}

/// Keys of the numeric keypad: the character keys when Num Lock makes them type, the
/// navigation keys otherwise (the client reports the variant that matches).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeypadKey {
    /// Keypad 0 to 9.
    Digit(u8),
    Decimal,
    Divide,
    Multiply,
    Subtract,
    Add,
    Enter,
    Equal,
    Separator,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Insert,
    Delete,
    Begin,
}

impl Key {
    /// The key, or `None` for a key no encoder knows: a control character, or a named key of a
    /// later contract ([`NamedKey::Other`]).
    fn from_domain(key: domain::Key) -> Option<Key> {
        use KeypadKey as Kp;
        use domain::Modifiers as M;
        Some(match key {
            domain::Key::Char(' ') => Key::Space,
            domain::Key::Char(c) if c.is_control() => return None,
            domain::Key::Char(c) => Key::Char(lower1(c)),
            domain::Key::Function(n) => Key::F(n),
            domain::Key::Named(named) => match named {
                NamedKey::Escape => Key::Escape,
                NamedKey::Enter => Key::Enter,
                NamedKey::Tab => Key::Tab,
                NamedKey::Backspace => Key::Backspace,
                NamedKey::Insert => Key::Insert,
                NamedKey::Delete => Key::Delete,
                NamedKey::Left => Key::Left,
                NamedKey::Right => Key::Right,
                NamedKey::Up => Key::Up,
                NamedKey::Down => Key::Down,
                NamedKey::PageUp => Key::PageUp,
                NamedKey::PageDown => Key::PageDown,
                NamedKey::Home => Key::Home,
                NamedKey::End => Key::End,
                NamedKey::CapsLock => Key::CapsLock,
                NamedKey::ScrollLock => Key::ScrollLock,
                NamedKey::NumLock => Key::NumLock,
                NamedKey::PrintScreen => Key::PrintScreen,
                NamedKey::Pause => Key::Pause,
                NamedKey::Menu => Key::Menu,
                NamedKey::Keypad0 => Key::Keypad(Kp::Digit(0)),
                NamedKey::Keypad1 => Key::Keypad(Kp::Digit(1)),
                NamedKey::Keypad2 => Key::Keypad(Kp::Digit(2)),
                NamedKey::Keypad3 => Key::Keypad(Kp::Digit(3)),
                NamedKey::Keypad4 => Key::Keypad(Kp::Digit(4)),
                NamedKey::Keypad5 => Key::Keypad(Kp::Digit(5)),
                NamedKey::Keypad6 => Key::Keypad(Kp::Digit(6)),
                NamedKey::Keypad7 => Key::Keypad(Kp::Digit(7)),
                NamedKey::Keypad8 => Key::Keypad(Kp::Digit(8)),
                NamedKey::Keypad9 => Key::Keypad(Kp::Digit(9)),
                NamedKey::KeypadDecimal => Key::Keypad(Kp::Decimal),
                NamedKey::KeypadDivide => Key::Keypad(Kp::Divide),
                NamedKey::KeypadMultiply => Key::Keypad(Kp::Multiply),
                NamedKey::KeypadSubtract => Key::Keypad(Kp::Subtract),
                NamedKey::KeypadAdd => Key::Keypad(Kp::Add),
                NamedKey::KeypadEnter => Key::Keypad(Kp::Enter),
                NamedKey::KeypadEqual => Key::Keypad(Kp::Equal),
                NamedKey::KeypadSeparator => Key::Keypad(Kp::Separator),
                NamedKey::KeypadLeft => Key::Keypad(Kp::Left),
                NamedKey::KeypadRight => Key::Keypad(Kp::Right),
                NamedKey::KeypadUp => Key::Keypad(Kp::Up),
                NamedKey::KeypadDown => Key::Keypad(Kp::Down),
                NamedKey::KeypadPageUp => Key::Keypad(Kp::PageUp),
                NamedKey::KeypadPageDown => Key::Keypad(Kp::PageDown),
                NamedKey::KeypadHome => Key::Keypad(Kp::Home),
                NamedKey::KeypadEnd => Key::Keypad(Kp::End),
                NamedKey::KeypadInsert => Key::Keypad(Kp::Insert),
                NamedKey::KeypadDelete => Key::Keypad(Kp::Delete),
                NamedKey::KeypadBegin => Key::Keypad(Kp::Begin),
                NamedKey::ShiftLeft => Key::Modifier(M::SHIFT_LEFT),
                NamedKey::ShiftRight => Key::Modifier(M::SHIFT_RIGHT),
                NamedKey::ControlLeft => Key::Modifier(M::CTRL_LEFT),
                NamedKey::ControlRight => Key::Modifier(M::CTRL_RIGHT),
                NamedKey::AltLeft => Key::Modifier(M::ALT_LEFT),
                NamedKey::AltRight => Key::Modifier(M::ALT_RIGHT),
                NamedKey::SuperLeft => Key::Modifier(M::SUPER_LEFT),
                NamedKey::SuperRight => Key::Modifier(M::SUPER_RIGHT),
                NamedKey::MediaPlay
                | NamedKey::MediaPause
                | NamedKey::MediaPlayPause
                | NamedKey::MediaReverse
                | NamedKey::MediaStop
                | NamedKey::MediaFastForward
                | NamedKey::MediaRewind
                | NamedKey::MediaTrackNext
                | NamedKey::MediaTrackPrevious
                | NamedKey::MediaRecord
                | NamedKey::VolumeDown
                | NamedKey::VolumeUp
                | NamedKey::VolumeMute => Key::Media(named),
                NamedKey::Other(_) => return None,
            },
        })
    }
}

/// The modifiers the VT encodings know: Shift, Control, Alt, Super, and the two locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    /// Super (Windows key, Command): xterm's "Meta" (8) and kitty's "super".
    pub meta: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
}

impl Mods {
    pub const SHIFT: Mods = Mods {
        shift: true,
        ctrl: false,
        alt: false,
        meta: false,
        caps_lock: false,
        num_lock: false,
    };

    fn from_domain(modifiers: domain::Modifiers) -> Mods {
        use domain::Modifiers as M;
        Mods {
            shift: modifiers.shift(),
            ctrl: modifiers.ctrl(),
            alt: modifiers.alt(),
            meta: modifiers.contains(M::SUPER_LEFT) || modifiers.contains(M::SUPER_RIGHT),
            caps_lock: modifiers.contains(M::CAPS_LOCK),
            num_lock: modifiers.contains(M::NUM_LOCK),
        }
    }

    /// True when Shift, Control, Alt, or Super is held (locks do not count).
    pub const fn any_held(self) -> bool {
        self.shift || self.ctrl || self.alt || self.meta
    }

    /// The xterm modifier parameter: 1 + Shift(1) + Alt(2) + Control(4) + Meta(8)
    /// (xterm ctlseqs, "PC-Style Function Keys"). Locks are not encoded.
    pub const fn xterm_param(self) -> u32 {
        1 + self.held_bits()
    }

    /// Shift(1) | Alt(2) | Control(4) | Super(8): the bits shared by xterm and kitty.
    pub const fn held_bits(self) -> u32 {
        (self.shift as u32)
            | ((self.alt as u32) << 1)
            | ((self.ctrl as u32) << 2)
            | ((self.meta as u32) << 3)
    }

    /// Caps Lock(64) | Num Lock(128) (kitty keyboard protocol, "Modifiers").
    pub const fn lock_bits(self) -> u32 {
        ((self.caps_lock as u32) << 6) | ((self.num_lock as u32) << 7)
    }
}

/// A key event after the platform rules: key normalised, AltGr removed from the modifiers,
/// and text kept only where it can be trusted.
pub(crate) struct Resolved<'a> {
    /// The key.
    pub key: Key,
    /// Press, repeat, or release.
    pub kind: KeyAction,
    /// The modifiers to encode.
    pub mods: Mods,
    /// The modifiers as the client sent them, with side and AltGr (win32-input-mode); for a
    /// modifier key's own event, with its effect applied.
    pub modifiers: domain::Modifiers,
    /// The layout's text. `Some` only when it has no control character and neither Control,
    /// Alt, nor Super remains in `mods`.
    pub text: Option<&'a str>,
    /// `text`, when AltGr produced it: the event is that text and nothing else.
    pub composed_text: Option<&'a str>,
    /// The key's text as the client sent it, when it has no control character, whatever the
    /// modifiers (win32-input-mode reports it with Alt held).
    pub raw_text: Option<&'a str>,
    /// The key's character in the PC-101 US layout, from the physical key.
    pub base_layout_key: Option<char>,
    /// The physical key as a USB HID usage on the Keyboard/Keypad page.
    pub physical: Option<u16>,
    /// The character the key produces with Shift on the client's layout (C-2.2), where the
    /// client sent it: never a control character.
    pub shifted: Option<char>,
    /// The key's Windows virtual-key code (C-2.2), where the client sent it: 1 to 254.
    pub windows_vk: Option<u16>,
}

impl<'a> Resolved<'a> {
    pub(crate) fn new(event: &'a KeyEvent) -> Option<Self> {
        let key = Key::from_domain(event.key)?;
        let raw_text = Some(event.text.as_str()).filter(|t| !t.is_empty() && !has_control(t));
        let mut text = raw_text;
        // A modifier key's own event carries "the modifier state including the effect for the
        // current event" (kitty keyboard protocol, "Modifiers"): its side is held on a press or
        // repeat and released on a release, whatever the client reported; the other side keeps
        // the modifier held when it is down.
        let modifiers = match (key, event.action) {
            (Key::Modifier(side), KeyAction::Release) => event.modifiers.without(side),
            (Key::Modifier(side), _) => event.modifiers | side,
            _ => event.modifiers,
        };
        let mut mods = Mods::from_domain(modifiers);
        let mut composed = false;
        if modifiers.contains(domain::Modifiers::ALT_GRAPH) && text.is_some() {
            mods.ctrl = false;
            mods.alt = false;
            composed = true;
        }
        if mods.ctrl || mods.alt || mods.meta {
            text = None;
        }
        Some(Self {
            key,
            kind: event.action,
            mods,
            modifiers,
            text,
            composed_text: if composed { text } else { None },
            raw_text,
            base_layout_key: event.physical.and_then(physical::base_char),
            physical: event.physical,
            // `InputEvent::validate` holds them to this already; an event that was not
            // validated cannot widen what the encoder writes.
            shifted: event.shifted.filter(|c| !c.is_control()),
            windows_vk: event.windows_vk.filter(|vk| (1..=domain::MAX_WINDOWS_VK).contains(vk)),
        })
    }

    /// The character the character key `c` produces under the effective Shift and Caps Lock
    /// state: the layout's text when it is a single character, otherwise `c` with letters
    /// upper-cased by Shift and flipped by Caps Lock.
    pub fn produced(&self, c: char) -> char {
        if let Some(ch) = self.text.and_then(single_char) {
            return ch;
        }
        let base = if self.mods.shift { upper1(c) } else { c };
        if self.mods.caps_lock && base.is_alphabetic() {
            if self.mods.shift { lower1(base) } else { upper1(base) }
        } else {
            base
        }
    }
}

/// The character a keypad key types in numeric mode, or `None` for its navigation keys and
/// Enter (xterm ctlseqs, "PC-Style Function Keys", keypad table, column "Numeric").
pub(crate) fn keypad_char(key: KeypadKey) -> Option<char> {
    Some(match key {
        KeypadKey::Digit(n @ 0..=9) => char::from(b'0' + n),
        KeypadKey::Decimal => '.',
        KeypadKey::Divide => '/',
        KeypadKey::Multiply => '*',
        KeypadKey::Subtract => '-',
        KeypadKey::Add => '+',
        KeypadKey::Equal => '=',
        KeypadKey::Separator => ',',
        _ => return None,
    })
}

/// Whether `text` holds a C0 control, DEL, or a C1 control.
fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// The only character of `s`, if it has exactly one.
pub(crate) fn single_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// Lower-case form of `c` when it is a single character, otherwise `c`.
pub(crate) fn lower1(c: char) -> char {
    let mut mapped = c.to_lowercase();
    match (mapped.next(), mapped.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// Upper-case form of `c` when it is a single character, otherwise `c`.
pub(crate) fn upper1(c: char) -> char {
    let mut mapped = c.to_uppercase();
    match (mapped.next(), mapped.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

/// Appends `c` as UTF-8.
pub(crate) fn push_char(out: &mut Vec<u8>, c: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

/// Appends `n` in decimal.
pub(crate) fn push_num(out: &mut Vec<u8>, n: u32) {
    let mut digits = [0u8; 10];
    let mut i = digits.len();
    let mut rest = n;
    loop {
        i -= 1;
        // `rest % 10` is below 10, so the cast cannot truncate.
        digits[i] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[i..]);
}
