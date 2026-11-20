//! Property tests over arbitrary events, modes, and pasted text.

use console_domain::input::{
    Key, KeyAction, KeyEvent, Modifiers, MouseAction, MouseButton, MouseEvent, NamedKey, PastePart,
};
use console_terminal::input::kitty_flags::{
    DISAMBIGUATE, REPORT_ALL_KEYS, REPORT_EVENT_TYPES, REPORT_TEXT,
};
use console_terminal::input::{
    PASTE_END, PASTE_START, Paste, encode_focus, encode_key, encode_mouse, encode_text,
};
use console_terminal::{Modes, MouseEncoding, MouseTracking};
use proptest::prelude::*;

use crate::show;

// ---------------------------------------------------------------------------------------
// Strategies
// ---------------------------------------------------------------------------------------

/// Any modifier bits the contract defines.
fn modifiers() -> impl Strategy<Value = Modifiers> {
    (0u16..(1 << 11)).prop_map(|bits| Modifiers::from_bits(bits).unwrap_or_default())
}

/// Characters with the interesting ones made likely: ASCII, controls, the marker pieces.
fn any_char() -> impl Strategy<Value = char> {
    prop_oneof![
        4 => any::<char>(),
        4 => (0x20u8..0x7f).prop_map(char::from),
        1 => (0u8..0x20).prop_map(char::from),
        1 => (0x7fu32..0xa0).prop_map(|c| char::from_u32(c).unwrap()),
    ]
}

const NAMED: [NamedKey; 49] = [
    NamedKey::Escape,
    NamedKey::Enter,
    NamedKey::Tab,
    NamedKey::Backspace,
    NamedKey::Insert,
    NamedKey::Delete,
    NamedKey::Left,
    NamedKey::Right,
    NamedKey::Up,
    NamedKey::Down,
    NamedKey::PageUp,
    NamedKey::PageDown,
    NamedKey::Home,
    NamedKey::End,
    NamedKey::CapsLock,
    NamedKey::ScrollLock,
    NamedKey::NumLock,
    NamedKey::PrintScreen,
    NamedKey::Pause,
    NamedKey::Menu,
    NamedKey::Keypad0,
    NamedKey::Keypad1,
    NamedKey::Keypad2,
    NamedKey::Keypad3,
    NamedKey::Keypad4,
    NamedKey::Keypad5,
    NamedKey::Keypad6,
    NamedKey::Keypad7,
    NamedKey::Keypad8,
    NamedKey::Keypad9,
    NamedKey::KeypadDecimal,
    NamedKey::KeypadDivide,
    NamedKey::KeypadMultiply,
    NamedKey::KeypadSubtract,
    NamedKey::KeypadAdd,
    NamedKey::KeypadEnter,
    NamedKey::KeypadEqual,
    NamedKey::KeypadSeparator,
    NamedKey::KeypadLeft,
    NamedKey::KeypadRight,
    NamedKey::KeypadUp,
    NamedKey::KeypadDown,
    NamedKey::KeypadPageUp,
    NamedKey::KeypadPageDown,
    NamedKey::KeypadHome,
    NamedKey::KeypadEnd,
    NamedKey::KeypadInsert,
    NamedKey::KeypadDelete,
    NamedKey::KeypadBegin,
];

fn any_key() -> impl Strategy<Value = Key> {
    prop_oneof![
        4 => any_char().prop_map(Key::Char),
        2 => any::<u8>().prop_map(Key::Function),
        3 => prop::sample::select(NAMED.to_vec()).prop_map(Key::Named),
    ]
}

fn action() -> impl Strategy<Value = KeyAction> {
    prop::sample::select(vec![KeyAction::Press, KeyAction::Repeat, KeyAction::Release])
}

fn key_event() -> impl Strategy<Value = KeyEvent> {
    let text = prop::collection::vec(any_char(), 0..4).prop_map(String::from_iter);
    let physical = prop::option::of(prop_oneof![0u16..0x90, any::<u16>()]);
    (any_key(), action(), modifiers(), text, physical).prop_map(
        |(key, action, modifiers, text, physical)| KeyEvent {
            key,
            action,
            modifiers,
            text,
            physical,
            shifted: None,
            windows_vk: None,
        },
    )
}

fn modes() -> impl Strategy<Value = Modes> {
    let tracking = prop::sample::select(vec![
        MouseTracking::Off,
        MouseTracking::X10,
        MouseTracking::Click,
        MouseTracking::Drag,
        MouseTracking::Motion,
    ]);
    let encoding =
        prop::sample::select(vec![MouseEncoding::Legacy, MouseEncoding::Utf8, MouseEncoding::Sgr]);
    let kitty = prop_oneof![Just(0u8), 0u8..32, any::<u8>()];
    (any::<[bool; 8]>(), 0u8..5, kitty, tracking, encoding).prop_map(
        |(flags, modify_other_keys, kitty_keyboard, mouse_tracking, mouse_encoding)| {
            let [
                alt_screen,
                bracketed_paste,
                focus_events,
                alternate_scroll,
                app_cursor,
                app_keypad,
                win32_input,
                synchronized_update,
            ] = flags;
            Modes {
                alt_screen,
                bracketed_paste,
                mouse_tracking,
                mouse_encoding,
                focus_events,
                alternate_scroll,
                app_cursor,
                app_keypad,
                kitty_keyboard,
                modify_other_keys,
                win32_input,
                synchronized_update,
                ..Modes::default()
            }
        },
    )
}

/// Pasted text built from pieces that make end markers, nested markers, and controls likely.
fn paste_text() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        4 => any_char().prop_map(String::from),
        2 => "[ -~]{0,6}",
        3 => prop::sample::select(vec![
            "\x1b", "[", "2", "0", "1", "~", "\x1b[", "\x1b[2", "\x1b[20", "\x1b[201", "01~", "1~",
            "\x1b[201~", "\x1b[200~", "\u{9b}", "\u{9b}201~", "\u{9b}20", "\r", "\n", "\r\n", "\t",
            "\0", "\x7f", "\u{85}",
        ])
        .prop_map(String::from),
    ];
    prop::collection::vec(piece, 0..24).prop_map(|pieces| pieces.concat())
}

fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack.windows(needle.len()).filter(|window| *window == needle).count()
}

/// The payload of a paste: the output without the bracket.
fn payload(out: &[u8], bracketed: bool) -> &[u8] {
    if bracketed && !out.is_empty() {
        &out[PASTE_START.len()..out.len() - PASTE_END.len()]
    } else {
        out
    }
}

/// `\r\n` and `\n` to `\r`: the reference for the newline rule.
fn normalise_newlines(text: &str) -> String {
    text.replace("\r\n", "\r").replace('\n', "\r")
}

/// Pastes `text` cut at the character positions `cuts` (taken modulo its length).
fn paste_in_parts(text: &str, cuts: &[usize], modes: &Modes) -> Vec<u8> {
    let chars: Vec<char> = text.chars().collect();
    let mut at: Vec<usize> = cuts.iter().map(|cut| cut % (chars.len() + 1)).collect();
    at.push(0);
    at.push(chars.len());
    at.sort_unstable();
    at.dedup();
    let pieces: Vec<String> =
        at.windows(2).map(|w| chars[w[0]..w[1]].iter().collect::<String>()).collect();
    let pieces = if pieces.is_empty() { vec![String::new()] } else { pieces };
    let mut encoder = Paste::new();
    let mut out = Vec::new();
    for (index, piece) in pieces.iter().enumerate() {
        let part =
            PastePart { text: piece.clone(), first: index == 0, last: index + 1 == pieces.len() };
        encoder.part(&part, modes, &mut out);
    }
    out
}

// ---------------------------------------------------------------------------------------
// Paste
// ---------------------------------------------------------------------------------------

proptest! {
    /// Pasted output never contains `ESC [ 201 ~` except as the final terminator, has no
    /// control but tab and CR, and is the text with controls removed and newlines normalised,
    /// however the paste is cut into parts (spec §4.6, §12.2).
    #[test]
    fn paste_is_sanitised_as_one_text(
        text in paste_text(),
        bracketed in any::<bool>(),
        cuts in prop::collection::vec(any::<usize>(), 0..6),
    ) {
        let modes = Modes { bracketed_paste: bracketed, ..Modes::default() };
        let out = paste_in_parts(&text, &cuts, &modes);
        prop_assert_eq!(show(&out), show(&paste_in_parts(&text, &[], &modes)), "parts matter");
        prop_assert!(std::str::from_utf8(&out).is_ok(), "not UTF-8: {}", show(&out));
        if bracketed && !out.is_empty() {
            prop_assert!(out.len() > PASTE_START.len() + PASTE_END.len(), "empty bracket");
            prop_assert!(out.starts_with(PASTE_START), "{}", show(&out));
            prop_assert!(out.ends_with(PASTE_END), "{}", show(&out));
            prop_assert_eq!(count(&out, PASTE_END), 1, "{}", show(&out));
        } else {
            prop_assert_eq!(count(&out, PASTE_END), 0, "{}", show(&out));
        }
        let payload = std::str::from_utf8(payload(&out, bracketed)).unwrap();
        prop_assert_eq!(count(payload.as_bytes(), "\u{9b}201~".as_bytes()), 0);
        // Controls are removed first: a removed character does not separate CR from LF.
        let kept: String =
            text.chars().filter(|c| !c.is_control() || matches!(c, '\t' | '\r' | '\n')).collect();
        let expected = normalise_newlines(&kept);
        prop_assert_eq!(payload, expected.as_str());
    }
}

// ---------------------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------------------

fn encode(event: &KeyEvent, modes: &Modes) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    encode_key(event, modes, &mut out).then_some(out)
}

/// The six fields of a win32-input-mode record, if `out` is one.
fn record_fields(out: &[u8]) -> Option<Vec<Vec<u32>>> {
    let text = std::str::from_utf8(out).ok()?;
    let body = text.strip_prefix("\x1b[")?.strip_suffix('_')?;
    body.split("_\x1b[")
        .map(|record| {
            let fields: Vec<u32> =
                record.split(';').map(|field| field.parse().ok()).collect::<Option<_>>()?;
            (fields.len() == 6).then_some(fields)
        })
        .collect()
}

/// Whether `fields` is a record of AltGr's own key events: left Control or right Alt.
fn is_altgr_key(fields: &[u32]) -> bool {
    matches!((fields[0], fields[1], fields[2]), (0x11, 0x1D, 0) | (0x12, 0x38, 0))
}

/// Whether a program pushed kitty flags that change key encoding.
fn kitty_claims(modes: &Modes) -> bool {
    modes.kitty_keyboard & (DISAMBIGUATE | REPORT_ALL_KEYS) != 0
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// `encode_key` never panics, its output is always valid UTF-8, it is a pure function,
    /// and a false return leaves the buffer alone.
    #[test]
    fn encode_key_is_total_and_writes_utf8(
        event in key_event(),
        modes in modes(),
        queued in prop::collection::vec(any::<u8>(), 0..6),
    ) {
        let mut out = queued.clone();
        let wrote = encode_key(&event, &modes, &mut out);
        prop_assert!(out.starts_with(&queued), "earlier bytes changed");
        let appended = &out[queued.len()..];
        prop_assert_eq!(wrote, !appended.is_empty(), "return value and output disagree");
        prop_assert!(std::str::from_utf8(appended).is_ok(), "not UTF-8: {}", show(appended));
        prop_assert_eq!(encode(&event, &modes).unwrap_or_default(), appended);
    }

    /// A release is silent unless kitty event types or win32-input-mode ask for it; then it
    /// is a key-up record or a kitty release.
    #[test]
    fn release_is_silent_unless_a_mode_asks_for_it(event in key_event(), modes in modes()) {
        let event = KeyEvent { action: KeyAction::Release, ..event };
        let win32 = modes.win32_input && !kitty_claims(&modes);
        let kitty_events = modes.kitty_keyboard & REPORT_EVENT_TYPES != 0;
        let out = encode(&event, &modes);
        if !win32 && !kitty_events {
            prop_assert_eq!(out.as_deref().map(show), None);
        }
        if let Some(out) = out {
            match record_fields(&out) {
                Some(records) if win32 => {
                    for fields in records {
                        prop_assert_eq!(fields[3], 0, "{}", show(&out));
                    }
                }
                _ => {
                    let text = String::from_utf8(out).unwrap();
                    prop_assert!(kitty_events, "{:?}", text);
                    prop_assert!(text.starts_with("\x1b["), "{:?}", text);
                    prop_assert!(text.contains(":3"), "{:?}", text);
                }
            }
        }
    }

    /// Without kitty event types and without win32-input-mode, a repeat is encoded as a press.
    #[test]
    fn repeat_equals_press_unless_a_mode_distinguishes_them(event in key_event(), modes in modes()) {
        let modes = Modes {
            win32_input: false,
            kitty_keyboard: modes.kitty_keyboard & !REPORT_EVENT_TYPES,
            ..modes
        };
        let press = KeyEvent { action: KeyAction::Press, ..event.clone() };
        let repeat = KeyEvent { action: KeyAction::Repeat, ..event };
        prop_assert_eq!(encode(&press, &modes), encode(&repeat, &modes));
    }

    /// Under win32-input-mode (and no kitty flags pushed) a key is one well-formed record, or
    /// with AltGr three on a press or release (AltGr's own key events around the key): `Kd`
    /// from the action, a repeat count of 1, only defined state bits; or, when no record can
    /// describe it, the encoding without the mode.
    #[test]
    fn win32_records_are_well_formed(event in key_event(), modes in modes()) {
        let modes = Modes { win32_input: true, kitty_keyboard: 0, ..modes };
        let Some(out) = encode(&event, &modes) else {
            let without = Modes { win32_input: false, ..modes };
            prop_assert!(event.action == KeyAction::Release || encode(&event, &without).is_none());
            return Ok(());
        };
        match record_fields(&out) {
            Some(records) => {
                let altgr = event.modifiers.contains(Modifiers::ALT_GRAPH);
                let expected = if altgr && event.action != KeyAction::Repeat { 3 } else { 1 };
                prop_assert_eq!(records.len(), expected, "{}", show(&out));
                for fields in &records {
                    prop_assert_eq!(fields[3], u32::from(event.action != KeyAction::Release));
                    prop_assert_eq!(fields[5], 1);
                    prop_assert_eq!(fields[4] & !0x1BF, 0, "undefined state bits in {}", show(&out));
                    prop_assert!(fields[0] <= 0xFF && fields[2] <= 0xFFFF && fields[1] <= 0x7F);
                }
                let key_records = records.iter().filter(|fields| !is_altgr_key(fields)).count();
                prop_assert_eq!(key_records, 1, "{}", show(&out));
                prop_assert!(!event.modifiers.contains(Modifiers::SUPER_LEFT));
                prop_assert!(!event.modifiers.contains(Modifiers::SUPER_RIGHT));
            }
            None => {
                let without = Modes { win32_input: false, ..modes };
                prop_assert_eq!(show(&out), show(&encode(&event, &without).unwrap_or_default()));
            }
        }
    }

    /// An AltGr event with text sends exactly the text in every mode except kitty
    /// report-all-keys with its text and win32-input-mode, and never a Control or Alt modifier
    /// (§8.4).
    #[test]
    fn alt_gr_text_is_never_mangled(
        base in "[a-z0-9]",
        text in "[@€ąłżµ{}\\[\\]|~\\\\]{1,2}",
        shift in any::<bool>(),
        ctrl_alt in any::<bool>(),
        modes in modes(),
        action in prop::sample::select(vec![KeyAction::Press, KeyAction::Repeat]),
    ) {
        let mut modifiers = Modifiers::ALT_GRAPH;
        if shift {
            modifiers = modifiers | Modifiers::SHIFT_LEFT;
        }
        if ctrl_alt {
            modifiers = modifiers | Modifiers::CTRL_LEFT | Modifiers::ALT_RIGHT;
        }
        let event = KeyEvent {
            key: Key::Char(base.chars().next().unwrap()),
            action,
            modifiers,
            text: text.clone(),
            physical: None,
            shifted: None,
            windows_vk: None,
        };
        let out = String::from_utf8(encode(&event, &modes).unwrap()).unwrap();
        let single_unit = text.encode_utf16().count() == 1;
        let text_field = REPORT_ALL_KEYS | REPORT_TEXT;
        if modes.kitty_keyboard & text_field == text_field {
            // `CSI key[:alternates] [; modifiers[:event]] [; text] u` with at most Shift.
            prop_assert!(out.starts_with("\x1b[") && out.ends_with('u'), "{:?}", out);
            let fields: Vec<&str> = out[2..out.len() - 1].split(';').collect();
            let modifier_field = fields.get(1).copied().unwrap_or("");
            let modifier = modifier_field.split(':').next().unwrap();
            let bits = if modifier.is_empty() { 0 } else { modifier.parse::<u32>().unwrap() - 1 };
            prop_assert_eq!(bits & 0b110, 0, "Control or Alt encoded in {:?}", out);
        } else if modes.win32_input && !kitty_claims(&modes) && single_unit {
            // A record carrying the text and AltGr as left Control plus right Alt, after the
            // records of AltGr's own keys on a press.
            let records = record_fields(out.as_bytes()).unwrap();
            let fields = records.last().unwrap();
            prop_assert_eq!(records.len(), if action == KeyAction::Press { 3 } else { 1 });
            prop_assert_eq!(fields[2], u32::from(text.encode_utf16().next().unwrap()));
            prop_assert_eq!(fields[4] & 0x0F, 0x09);
        } else {
            prop_assert_eq!(out, text);
        }
    }

    /// Committed text is the text, controls dropped, in every mode but kitty report-all-keys
    /// with its text, where it is the code points of a key event without a key.
    #[test]
    fn committed_text_is_plain_or_code_points(
        text in prop::collection::vec(any_char(), 0..8),
        modes in modes(),
    ) {
        let text: String = text.into_iter().collect();
        let mut out = Vec::new();
        let wrote = encode_text(&text, &modes, &mut out);
        let kept: Vec<char> = text.chars().filter(|c| !c.is_control()).collect();
        prop_assert_eq!(wrote, !kept.is_empty());
        let text_field = REPORT_ALL_KEYS | REPORT_TEXT;
        let expected = if kept.is_empty() {
            String::new()
        } else if modes.kitty_keyboard & text_field == text_field {
            let points: Vec<String> = kept.iter().map(|c| u32::from(*c).to_string()).collect();
            format!("\x1b[0;;{}u", points.join(":"))
        } else {
            kept.into_iter().collect()
        };
        prop_assert_eq!(String::from_utf8(out).unwrap(), expected);
    }
}

// ---------------------------------------------------------------------------------------
// Mouse and focus
// ---------------------------------------------------------------------------------------

fn mouse_event() -> impl Strategy<Value = MouseEvent> {
    let action =
        prop::sample::select(vec![MouseAction::Press, MouseAction::Release, MouseAction::Move]);
    let button = prop::option::of(prop::sample::select(vec![
        MouseButton::Left,
        MouseButton::Middle,
        MouseButton::Right,
        MouseButton::WheelUp,
        MouseButton::WheelDown,
        MouseButton::WheelLeft,
        MouseButton::WheelRight,
        MouseButton::Back,
        MouseButton::Forward,
    ]));
    let coordinate = prop_oneof![0u16..300, any::<u16>()];
    (action, button, coordinate.clone(), coordinate, modifiers()).prop_map(
        |(action, button, col, row, modifiers)| MouseEvent { action, button, col, row, modifiers },
    )
}

proptest! {
    /// Mouse reports are the SGR form (ASCII, exact coordinates), the six-byte X10 form (raw
    /// bytes, each at least 32), or the UTF-8 form; with tracking off only alternate scroll
    /// writes, and only cursor keys.
    #[test]
    fn mouse_reports_are_well_formed(event in mouse_event(), modes in modes()) {
        let mut out = b"q".to_vec();
        let wrote = encode_mouse(&event, &modes, &mut out);
        prop_assert_eq!(out[0], b'q');
        let out = &out[1..];
        prop_assert_eq!(wrote, !out.is_empty());
        if !wrote {
            return Ok(());
        }
        if modes.mouse_tracking == MouseTracking::Off {
            prop_assert!(modes.alt_screen && modes.alternate_scroll);
            prop_assert!(matches!(event.button, Some(MouseButton::WheelUp | MouseButton::WheelDown)));
            prop_assert!(std::str::from_utf8(out).is_ok());
            return Ok(());
        }
        match modes.mouse_encoding {
            MouseEncoding::Sgr => {
                let text = std::str::from_utf8(out).unwrap();
                prop_assert!(text.starts_with("\x1b[<"), "{:?}", text);
                let release = event.action == MouseAction::Release;
                prop_assert!(text.ends_with(if release { 'm' } else { 'M' }), "{:?}", text);
                let fields: Vec<u32> = text[3..text.len() - 1]
                    .split(';')
                    .map(|field| field.parse().unwrap())
                    .collect();
                prop_assert_eq!(fields.len(), 3);
                prop_assert_eq!(fields[1], u32::from(event.col) + 1);
                prop_assert_eq!(fields[2], u32::from(event.row) + 1);
            }
            MouseEncoding::Legacy => {
                prop_assert_eq!(out.len(), 6, "{}", show(out));
                prop_assert_eq!(&out[..3], b"\x1b[M");
                prop_assert!(out[3..].iter().all(|byte| *byte >= 32), "{}", show(out));
                let expected_column = 32 + (u32::from(event.col) + 1).min(223);
                let expected_row = 32 + (u32::from(event.row) + 1).min(223);
                prop_assert_eq!(u32::from(out[4]), expected_column);
                prop_assert_eq!(u32::from(out[5]), expected_row);
            }
            MouseEncoding::Utf8 => {
                let text = std::str::from_utf8(out).unwrap();
                let values: Vec<u32> = text.chars().skip(3).map(u32::from).collect();
                prop_assert_eq!(values.len(), 3, "{:?}", text);
                prop_assert_eq!(values[1], 32 + (u32::from(event.col) + 1).min(2015));
                prop_assert_eq!(values[2], 32 + (u32::from(event.row) + 1).min(2015));
            }
        }
    }

    /// Focus reports exist exactly when mode 1004 is set.
    #[test]
    fn focus_reports_follow_the_mode(gained in any::<bool>(), modes in modes()) {
        let mut out = Vec::new();
        let wrote = encode_focus(gained, &modes, &mut out);
        prop_assert_eq!(wrote, modes.focus_events);
        let expected: &[u8] = match (modes.focus_events, gained) {
            (false, _) => b"",
            (true, true) => b"\x1b[I",
            (true, false) => b"\x1b[O",
        };
        prop_assert_eq!(out, expected);
    }
}
