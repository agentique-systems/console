//! GPUI keystrokes to `console_input` key events (spec §7.4 routing step 4).
//!
//! The key names are the strings the pinned GPUI backends produce
//! (`gpui_windows/src/events.rs:1572-1621`, `gpui_macos/src/events.rs:359-420`,
//! `gpui_linux/src/linux/platform.rs:1470-1562`). How a key is *encoded* is decided by
//! `console-input` alone; nothing here knows an escape sequence.

use console_input::{
    AltSide, Key, KeyEvent, KeyEventKind, KeypadKey, MediaKey, ModifierKey, Modifiers,
    OptionAsMeta, PasteOptions,
};
use gpui::Keystroke;

use super::host::{HostOs, is_control, is_printable};

/// User settings of the input path (spec §7.4, §13.2 "Paste").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InputOptions {
    /// Which Option key acts as Meta on macOS (spec §7.4 "macOS"). It replaces
    /// `TerminalModes::option_as_meta` of the modes the daemon reports. Windows and Linux keep
    /// [`OptionAsMeta::Both`]: Alt is always Meta there.
    pub option_as_meta: OptionAsMeta,
    /// Windows: Control+Alt plus a produced printable character is the AltGr key and types
    /// that character (spec §7.4 "Windows"). When false, the chord keeps Control and Alt.
    pub altgr_is_text: bool,
    /// Paste sanitisation (spec §13.2 "Paste").
    pub paste: PasteOptions,
    /// Ask before a multi-line paste into a session without bracketed paste (spec §7.4).
    pub confirm_multiline_paste: bool,
}

impl Default for InputOptions {
    /// Alt is Meta, AltGr types, pastes are sanitised, and a multi-line paste asks first.
    fn default() -> Self {
        Self {
            option_as_meta: OptionAsMeta::Both,
            altgr_is_text: true,
            paste: PasteOptions::default(),
            confirm_multiline_paste: true,
        }
    }
}

/// Translates a GPUI keystroke into the key event the encoder takes (spec §7.4 routing step 4).
///
/// Returns `None` for a key the terminal has no notion of (browser back and forward, the
/// clipboard keys of some keyboards, an unknown key name).
///
/// * **Key.** Named keys map by name. A one-character name is a character key, folded to lower
///   case. GPUI names a shifted digit or punctuation key by the *shifted* character and clears
///   Shift, so `Shift+2` on a US layout arrives as the key `@` without Shift. On a layout
///   without Latin letters GPUI names the key by its US position (`f`) and puts the typed
///   letter in `key_char` (`а`): then the letter is the key and the US character is the
///   base-layout key, as the kitty keyboard protocol defines them.
/// * **Text.** `key_char`, unless it contains a control character (macOS reports Enter as
///   `"\n"`) or the event is a release.
/// * **AltGr** (Windows, [`InputOptions::altgr_is_text`]): Control+Alt with text above U+0020
///   other than U+007F is the AltGr key. The event is flagged, and Control and Alt are removed.
/// * **Not available from GPUI:** the Alt/Option side ([`AltSide::Unknown`]), the Win32 key
///   record, keypad keys on Windows and macOS, and the lock states. The caller adds Caps Lock.
#[must_use]
pub fn key_event_from_gpui(
    keystroke: &Keystroke,
    kind: KeyEventKind,
    host: HostOs,
    options: &InputOptions,
) -> Option<KeyEvent> {
    key_event_reusing(keystroke, kind, host, options, &mut String::new())
}

/// [`key_event_from_gpui`] without a new allocation for the event's text: the `String` is
/// taken from `text_buffer`. The caller puts it back when the event is spent
/// (`*text_buffer = event.text.take().unwrap_or_default()`), so a typed key allocates nothing
/// once the buffer has grown (spec §2.4).
pub(crate) fn key_event_reusing(
    keystroke: &Keystroke,
    kind: KeyEventKind,
    host: HostOs,
    options: &InputOptions,
    text_buffer: &mut String,
) -> Option<KeyEvent> {
    let mut key = key_from_name(&keystroke.key)?;
    let held = &keystroke.modifiers;
    let mut modifiers = modifiers_from_gpui(held);

    let text = keystroke
        .key_char
        .as_deref()
        .filter(|text| kind != KeyEventKind::Release && is_printable(Some(text)));

    let alt_gr = is_alt_gr(held, text, host, options);
    if alt_gr {
        modifiers.ctrl = false;
        modifiers.alt = false;
    }

    let mut base_layout_key = None;
    if let (Key::Char(named), Some(typed)) = (key, text.and_then(single_char))
        && !held.control
        && !held.alt
        && !held.platform
        && named.is_ascii()
        && !typed.is_ascii()
        && typed.is_alphabetic()
    {
        key = Key::Char(lower1(typed));
        base_layout_key = Some(named);
    }

    let mut event = KeyEvent::new(key).with_kind(kind).with_modifiers(modifiers);
    event.text = text.map(|text| {
        let mut owned = std::mem::take(text_buffer);
        owned.clear();
        owned.push_str(text);
        owned
    });
    event.alt_gr = alt_gr;
    event.alt_side = AltSide::Unknown;
    event.base_layout_key = base_layout_key;
    Some(event)
}

/// True when `held` with the printable `text` the platform reports for the key is the AltGr key
/// (spec §7.4 "Windows"): Control and Alt together, on Windows, with a character above U+0020,
/// unless the user turned [`InputOptions::altgr_is_text`] off. GPUI reports no AltGr state, so
/// the produced character is the evidence.
pub(crate) fn is_alt_gr(
    held: &gpui::Modifiers,
    text: Option<&str>,
    host: HostOs,
    options: &InputOptions,
) -> bool {
    host == HostOs::Windows
        && options.altgr_is_text
        && held.control
        && held.alt
        && text.and_then(|t| t.chars().next()).is_some_and(|c| c > ' ')
}

/// The modifier state of a GPUI event as the encoder takes it. GPUI's `function` (the macOS
/// Fn key) has no terminal encoding and is dropped; the lock states are not part of a GPUI
/// keystroke.
#[must_use]
pub fn modifiers_from_gpui(modifiers: &gpui::Modifiers) -> Modifiers {
    Modifiers {
        shift: modifiers.shift,
        ctrl: modifiers.control,
        alt: modifiers.alt,
        meta: modifiers.platform,
        ..Modifiers::NONE
    }
}

/// The modifier keys that went down or up between two modifier states, as key events for the
/// kitty keyboard protocol's report-all-keys mode.
///
/// GPUI reports a change of the modifier state, not the key that caused it, so the side is
/// unknown and the left-hand key is reported. `after` is the state the encoder is given: for a
/// press it adds the key's own bit itself, for a release it wants the state after the event.
pub(crate) fn modifier_key_events(
    before: &gpui::Modifiers,
    after: &gpui::Modifiers,
) -> impl Iterator<Item = KeyEvent> {
    let state = modifiers_from_gpui(after);
    [
        (before.shift, after.shift, ModifierKey::LeftShift),
        (before.control, after.control, ModifierKey::LeftControl),
        (before.alt, after.alt, ModifierKey::LeftAlt),
        (before.platform, after.platform, ModifierKey::LeftSuper),
    ]
    .into_iter()
    .filter(|(was, is, _)| was != is)
    .map(move |(_, is, key)| {
        let kind = if is { KeyEventKind::Press } else { KeyEventKind::Release };
        KeyEvent::new(Key::Modifier(key)).with_kind(kind).with_modifiers(state)
    })
}

fn key_from_name(name: &str) -> Option<Key> {
    use KeypadKey as Kp;
    Some(match name {
        "enter" => Key::Enter,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "escape" => Key::Escape,
        "space" => Key::Space,
        "insert" => Key::Insert,
        "delete" => Key::Delete,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "menu" => Key::Menu,
        // The rest are X keysym names, lower-cased by `gpui_linux` with the `KP_` prefix
        // removed (`platform.rs:1536-1538`). Windows and macOS never produce them.
        "print" => Key::PrintScreen,
        "pause" => Key::Pause,
        "scroll_lock" => Key::ScrollLock,
        "begin" => Key::Keypad(Kp::Begin),
        "add" => Key::Keypad(Kp::Add),
        "subtract" => Key::Keypad(Kp::Subtract),
        "multiply" => Key::Keypad(Kp::Multiply),
        "divide" => Key::Keypad(Kp::Divide),
        "decimal" => Key::Keypad(Kp::Decimal),
        "separator" => Key::Keypad(Kp::Separator),
        "equal" => Key::Keypad(Kp::Equal),
        "xf86audioplay" => Key::Media(MediaKey::PlayPause),
        "xf86audiopause" => Key::Media(MediaKey::Pause),
        "xf86audiostop" => Key::Media(MediaKey::Stop),
        "xf86audionext" => Key::Media(MediaKey::TrackNext),
        "xf86audioprev" => Key::Media(MediaKey::TrackPrevious),
        "xf86audiorecord" => Key::Media(MediaKey::Record),
        "xf86audiorewind" => Key::Media(MediaKey::Rewind),
        "xf86audioforward" => Key::Media(MediaKey::FastForward),
        "xf86audiomute" => Key::Media(MediaKey::MuteVolume),
        "xf86audiolowervolume" => Key::Media(MediaKey::LowerVolume),
        "xf86audioraisevolume" => Key::Media(MediaKey::RaiseVolume),
        other => match function_key(other) {
            Some(number) => Key::F(number),
            None => Key::Char(lower1(single_char(other).filter(|c| !is_control(*c))?)),
        },
    })
}

/// `f1` to `f35`.
fn function_key(name: &str) -> Option<u8> {
    let digits = name.strip_prefix('f')?;
    if digits.is_empty() || digits.len() > 2 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|number| (1..=35).contains(number))
}

/// The only character of `s`, if it has exactly one.
fn single_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// Lower-case form of `c` when it is a single character, otherwise `c`.
fn lower1(c: char) -> char {
    let mut mapped = c.to_lowercase();
    match (mapped.next(), mapped.next()) {
        (Some(lower), None) => lower,
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_keys_are_f1_to_f35() {
        assert_eq!(function_key("f1"), Some(1));
        assert_eq!(function_key("f35"), Some(35));
        for not_a_function_key in ["f", "f0", "f36", "f100", "f1a", "fa", "f+1", "g1"] {
            assert_eq!(function_key(not_a_function_key), None, "{not_a_function_key}");
        }
    }

    #[test]
    fn a_one_character_name_is_a_character_key_in_lower_case() {
        assert_eq!(key_from_name("a"), Some(Key::Char('a')));
        assert_eq!(key_from_name("Ö"), Some(Key::Char('ö')));
        assert_eq!(key_from_name("f"), Some(Key::Char('f')));
        assert_eq!(key_from_name("\u{1b}"), None);
        assert_eq!(key_from_name(""), None);
        assert_eq!(key_from_name("back"), None);
    }
}
