//! Test group 8: property tests over arbitrary events, modes, and pasted text.

use console_input::kitty_flags::{REPORT_ALL_KEYS, REPORT_EVENT_TYPES};
use console_input::{
    AltSide, Key, KeyEvent, KeyEventKind, KeypadKey, MediaKey, ModifierKey, Modifiers, MouseButton,
    MouseEvent, MouseEventKind, MouseMode, OptionAsMeta, PASTE_END, PASTE_START, PasteOptions,
    TerminalModes, Win32Key, encode_focus, encode_key, encode_mouse, encode_paste,
    paste_needs_confirmation,
};
use proptest::prelude::*;

use crate::show;

// ---------------------------------------------------------------------------------------
// Strategies
// ---------------------------------------------------------------------------------------

fn modifiers() -> impl Strategy<Value = Modifiers> {
    any::<[bool; 6]>().prop_map(|[shift, ctrl, alt, meta, caps_lock, num_lock]| Modifiers {
        shift,
        ctrl,
        alt,
        meta,
        caps_lock,
        num_lock,
    })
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

fn keypad_key() -> impl Strategy<Value = KeypadKey> {
    prop_oneof![
        any::<u8>().prop_map(KeypadKey::Digit),
        (0u8..10).prop_map(KeypadKey::Digit),
        prop::sample::select(vec![
            KeypadKey::Decimal,
            KeypadKey::Divide,
            KeypadKey::Multiply,
            KeypadKey::Subtract,
            KeypadKey::Add,
            KeypadKey::Enter,
            KeypadKey::Equal,
            KeypadKey::Separator,
            KeypadKey::Left,
            KeypadKey::Right,
            KeypadKey::Up,
            KeypadKey::Down,
            KeypadKey::PageUp,
            KeypadKey::PageDown,
            KeypadKey::Home,
            KeypadKey::End,
            KeypadKey::Insert,
            KeypadKey::Delete,
            KeypadKey::Begin,
        ]),
    ]
}

fn any_key() -> impl Strategy<Value = Key> {
    prop_oneof![
        4 => any_char().prop_map(Key::Char),
        2 => any::<u8>().prop_map(Key::F),
        2 => keypad_key().prop_map(Key::Keypad),
        3 => prop::sample::select(vec![
            Key::Enter,
            Key::Tab,
            Key::Backspace,
            Key::Escape,
            Key::Space,
            Key::Insert,
            Key::Delete,
            Key::Home,
            Key::End,
            Key::PageUp,
            Key::PageDown,
            Key::Up,
            Key::Down,
            Key::Left,
            Key::Right,
            Key::CapsLock,
            Key::ScrollLock,
            Key::NumLock,
            Key::PrintScreen,
            Key::Pause,
            Key::Menu,
        ]),
        1 => prop::sample::select(vec![
            ModifierKey::LeftShift,
            ModifierKey::LeftControl,
            ModifierKey::LeftAlt,
            ModifierKey::LeftSuper,
            ModifierKey::LeftHyper,
            ModifierKey::LeftMeta,
            ModifierKey::RightShift,
            ModifierKey::RightControl,
            ModifierKey::RightAlt,
            ModifierKey::RightSuper,
            ModifierKey::RightHyper,
            ModifierKey::RightMeta,
            ModifierKey::IsoLevel3Shift,
            ModifierKey::IsoLevel5Shift,
        ])
        .prop_map(Key::Modifier),
        1 => prop::sample::select(vec![
            MediaKey::Play,
            MediaKey::Pause,
            MediaKey::PlayPause,
            MediaKey::Reverse,
            MediaKey::Stop,
            MediaKey::FastForward,
            MediaKey::Rewind,
            MediaKey::TrackNext,
            MediaKey::TrackPrevious,
            MediaKey::Record,
            MediaKey::LowerVolume,
            MediaKey::RaiseVolume,
            MediaKey::MuteVolume,
        ])
        .prop_map(Key::Media),
    ]
}

fn win32_key() -> impl Strategy<Value = Win32Key> {
    (any::<u16>(), any::<u16>(), any::<u16>(), any::<u32>(), any::<u16>()).prop_map(
        |(virtual_key, scan_code, unicode_char, control_key_state, repeat_count)| Win32Key {
            virtual_key,
            scan_code,
            unicode_char,
            control_key_state,
            repeat_count,
        },
    )
}

fn key_event() -> impl Strategy<Value = KeyEvent> {
    let kind = prop::sample::select(vec![
        KeyEventKind::Press,
        KeyEventKind::Repeat,
        KeyEventKind::Release,
    ]);
    let side =
        prop::sample::select(vec![AltSide::Unknown, AltSide::Left, AltSide::Right, AltSide::Both]);
    let text = prop::option::of(prop::collection::vec(any_char(), 0..4))
        .prop_map(|chars| chars.map(|chars| chars.into_iter().collect::<String>()));
    (
        any_key(),
        kind,
        modifiers(),
        text,
        any::<bool>(),
        side,
        prop::option::of(any_char()),
        prop::option::of(any_char()),
        prop::option::of(win32_key()),
    )
        .prop_map(
            |(
                key,
                kind,
                modifiers,
                text,
                alt_gr,
                alt_side,
                shifted_key,
                base_layout_key,
                win32,
            )| {
                KeyEvent {
                    key,
                    kind,
                    modifiers,
                    text,
                    alt_gr,
                    alt_side,
                    shifted_key,
                    base_layout_key,
                    win32,
                }
            },
        )
}

fn terminal_modes() -> impl Strategy<Value = TerminalModes> {
    let mouse = prop::sample::select(vec![
        MouseMode::Off,
        MouseMode::X10,
        MouseMode::Normal,
        MouseMode::ButtonEvent,
        MouseMode::AnyEvent,
    ]);
    let option = prop::sample::select(vec![
        OptionAsMeta::None,
        OptionAsMeta::Left,
        OptionAsMeta::Right,
        OptionAsMeta::Both,
    ]);
    let kitty = prop_oneof![Just(0u8), 0u8..32, any::<u8>()];
    (any::<[bool; 6]>(), 0u8..5, kitty, mouse, option).prop_map(
        |(flags, modify_other_keys, kitty_flags, mouse, option_as_meta)| {
            let [app_cursor, app_keypad, win32_input, bracketed_paste, mouse_sgr, focus_events] =
                flags;
            TerminalModes {
                app_cursor,
                app_keypad,
                modify_other_keys,
                kitty_flags,
                win32_input,
                bracketed_paste,
                mouse,
                mouse_sgr,
                focus_events,
                option_as_meta,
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

fn is_control(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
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

// ---------------------------------------------------------------------------------------
// Paste
// ---------------------------------------------------------------------------------------

proptest! {
    /// Brief, test 8: "pasted output never contains `ESC[201~` except as the final
    /// terminator" (spec §13.2 "Paste").
    #[test]
    fn paste_never_contains_the_end_marker_except_as_terminator(
        text in paste_text(),
        bracketed in any::<bool>(),
        strip_controls in any::<bool>(),
        queued in prop::collection::vec(any::<u8>(), 0..8),
    ) {
        let modes = TerminalModes { bracketed_paste: bracketed, ..TerminalModes::default() };
        let mut out = queued.clone();
        encode_paste(&text, &modes, &PasteOptions { strip_controls }, &mut out);
        prop_assert!(out.starts_with(&queued), "earlier bytes changed");
        let out = &out[queued.len()..];

        prop_assert!(std::str::from_utf8(out).is_ok(), "not UTF-8: {}", show(out));
        if bracketed && !out.is_empty() {
            prop_assert!(out.len() > PASTE_START.len() + PASTE_END.len(), "empty bracket");
            prop_assert!(out.starts_with(PASTE_START), "{}", show(out));
            prop_assert!(out.ends_with(PASTE_END), "{}", show(out));
            prop_assert_eq!(count(out, PASTE_END), 1, "{}", show(out));
        } else {
            prop_assert_eq!(count(out, PASTE_END), 0, "{}", show(out));
        }
        let payload = payload(out, bracketed);
        prop_assert_eq!(count(payload, PASTE_END), 0);
        // The 8-bit form of the marker cannot survive either.
        prop_assert_eq!(count(payload, "\u{9b}201~".as_bytes()), 0, "{}", show(payload));
        // Newlines are always CR.
        prop_assert!(!payload.contains(&b'\n'));
    }

    /// Brief, test 8: "with `strip_controls` the payload contains no C0/C1 control other than
    /// TAB and CR". The payload is exactly the text with newlines normalised and controls
    /// removed.
    #[test]
    fn stripped_paste_has_no_controls_but_tab_and_cr(
        text in paste_text(),
        bracketed in any::<bool>(),
    ) {
        let modes = TerminalModes { bracketed_paste: bracketed, ..TerminalModes::default() };
        let mut out = Vec::new();
        encode_paste(&text, &modes, &PasteOptions::default(), &mut out);
        let payload = std::str::from_utf8(payload(&out, bracketed)).unwrap();
        for c in payload.chars() {
            prop_assert!(!is_control(c) || c == '\t' || c == '\r', "control {:?} in payload", c);
        }
        let expected: String = normalise_newlines(&text)
            .chars()
            .filter(|c| !is_control(*c) || *c == '\t' || *c == '\r')
            .collect();
        prop_assert_eq!(payload, expected.as_str());
    }

    /// With stripping off, text without an end marker is changed by the newline rule only,
    /// and sanitising twice changes nothing more.
    #[test]
    fn unstripped_paste_keeps_everything_but_the_marker(text in paste_text()) {
        let keep = PasteOptions { strip_controls: false };
        let modes = TerminalModes::default();
        let mut once = Vec::new();
        encode_paste(&text, &modes, &keep, &mut once);
        let once_text = std::str::from_utf8(&once).unwrap().to_string();
        if !text.contains('\x1b') && !text.contains('\u{9b}') {
            prop_assert_eq!(&once_text, &normalise_newlines(&text));
        }
        // Whatever is removed is removed as whole markers: the lengths differ by a multiple
        // of the marker length (both forms are six bytes long).
        let removed = normalise_newlines(&text).len() - once.len();
        prop_assert_eq!(removed % PASTE_END.len(), 0);
        let mut twice = Vec::new();
        encode_paste(&once_text, &modes, &keep, &mut twice);
        prop_assert_eq!(show(&twice), show(&once));
    }

    /// The warning is due exactly when a CR would reach a session without bracketed paste.
    #[test]
    fn confirmation_matches_the_bytes_sent(
        text in paste_text(),
        bracketed in any::<bool>(),
        strip_controls in any::<bool>(),
    ) {
        let modes = TerminalModes { bracketed_paste: bracketed, ..TerminalModes::default() };
        let mut out = Vec::new();
        encode_paste(&text, &modes, &PasteOptions { strip_controls }, &mut out);
        let sends_cr = payload(&out, bracketed).contains(&b'\r');
        prop_assert_eq!(paste_needs_confirmation(&text, &modes), !bracketed && sends_cr);
    }
}

// ---------------------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------------------

fn encode(event: &KeyEvent, modes: &TerminalModes) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    encode_key(event, modes, &mut out).then_some(out)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Brief, test 8: "`encode_key` never panics", "output is always valid UTF-8", and a false
    /// return leaves the buffer alone.
    #[test]
    fn encode_key_is_total_and_writes_utf8(
        event in key_event(),
        modes in terminal_modes(),
        queued in prop::collection::vec(any::<u8>(), 0..6),
    ) {
        let mut out = queued.clone();
        let wrote = encode_key(&event, &modes, &mut out);
        prop_assert!(out.starts_with(&queued), "earlier bytes changed");
        let appended = &out[queued.len()..];
        prop_assert_eq!(wrote, !appended.is_empty(), "return value and output disagree");
        prop_assert!(std::str::from_utf8(appended).is_ok(), "not UTF-8: {}", show(appended));
        // The encoder is a pure function.
        prop_assert_eq!(encode(&event, &modes).unwrap_or_default(), appended);
    }

    /// Brief, test 8: "never emits bytes for a `Release` unless kitty event-types or win32
    /// mode asks for it".
    #[test]
    fn release_is_silent_unless_a_mode_asks_for_it(event in key_event(), modes in terminal_modes()) {
        let event = KeyEvent { kind: KeyEventKind::Release, ..event };
        let win32 = modes.win32_input && event.win32.is_some();
        let kitty_events = modes.kitty_flags & REPORT_EVENT_TYPES != 0;
        let out = encode(&event, &modes);
        if !win32 && !kitty_events {
            prop_assert_eq!(out.as_deref().map(show), None);
        }
        if let Some(out) = out {
            if win32 {
                // A key-up record: `Kd` is 0.
                let text = String::from_utf8(out).unwrap();
                let fields: Vec<&str> =
                    text.trim_start_matches("\x1b[").trim_end_matches('_').split(';').collect();
                prop_assert_eq!(fields.len(), 6, "{:?}", text);
                prop_assert_eq!(fields[3], "0");
            } else {
                // A kitty release: a CSI sequence whose modifier field ends in `:3`.
                let text = String::from_utf8(out).unwrap();
                prop_assert!(text.starts_with("\x1b["), "{:?}", text);
                prop_assert!(text.contains(":3"), "{:?}", text);
            }
        }
    }

    /// Without kitty event types and without a win32 record, a repeat is encoded as a press.
    #[test]
    fn repeat_equals_press_unless_a_mode_distinguishes_them(
        event in key_event(),
        modes in terminal_modes(),
    ) {
        let modes = TerminalModes {
            win32_input: false,
            kitty_flags: modes.kitty_flags & !REPORT_EVENT_TYPES,
            ..modes
        };
        let press = KeyEvent { kind: KeyEventKind::Press, ..event.clone() };
        let repeat = KeyEvent { kind: KeyEventKind::Repeat, ..event };
        prop_assert_eq!(encode(&press, &modes), encode(&repeat, &modes));
    }

    /// win32-input-mode: an event with a record is exactly one well-formed record carrying
    /// the record's fields, unless AltGr text takes its place.
    #[test]
    fn win32_records_are_well_formed(
        event in key_event(),
        record in win32_key(),
        modes in terminal_modes(),
    ) {
        let modes = TerminalModes { win32_input: true, ..modes };
        let event = KeyEvent { win32: Some(record), ..event };
        let Some(out) = encode(&event, &modes) else {
            // Only the release of an AltGr or composing-Option text event is silent.
            prop_assert_eq!(event.kind, KeyEventKind::Release);
            prop_assert!(event.text.is_some() && (event.alt_gr || event.modifiers.alt));
            return Ok(());
        };
        let text = String::from_utf8(out).unwrap();
        if !text.ends_with('_') || !text.starts_with("\x1b[") {
            // Only text produced through AltGr or a composing Option replaces the record.
            prop_assert_eq!(Some(text.as_str()), event.text.as_deref());
            prop_assert!(event.alt_gr || event.modifiers.alt);
            return Ok(());
        }
        let fields: Vec<u32> = text["\x1b[".len()..text.len() - 1]
            .split(';')
            .map(|field| field.parse().unwrap())
            .collect();
        let key_down = u32::from(event.kind != KeyEventKind::Release);
        prop_assert_eq!(
            fields,
            vec![
                u32::from(record.virtual_key),
                u32::from(record.scan_code),
                u32::from(record.unicode_char),
                key_down,
                record.control_key_state,
                u32::from(record.repeat_count.max(1)),
            ]
        );
    }

    /// Spec §7.4: an AltGr event with text sends exactly the text in every mode except kitty
    /// report-all-keys, and never a Control or Alt modifier.
    #[test]
    fn alt_gr_text_is_never_mangled(
        base in "[a-z0-9]",
        text in "[@€ąłżµ{}\\[\\]|~\\\\]{1,2}",
        shift in any::<bool>(),
        with_record in any::<bool>(),
        modes in terminal_modes(),
        kind in prop::sample::select(vec![KeyEventKind::Press, KeyEventKind::Repeat]),
    ) {
        let mut event = KeyEvent::new(Key::Char(base.chars().next().unwrap()));
        event.modifiers = Modifiers { ctrl: true, alt: true, shift, ..Modifiers::NONE };
        event.text = Some(text.clone());
        event.alt_gr = true;
        event.kind = kind;
        if with_record {
            event.win32 = Some(Win32Key::default());
        }
        let out = String::from_utf8(encode(&event, &modes).unwrap()).unwrap();
        let record_mode = modes.win32_input && with_record;
        if record_mode || modes.kitty_flags & REPORT_ALL_KEYS == 0 {
            prop_assert_eq!(out, text);
        } else {
            // `CSI key[:alternates] [; modifiers[:event]] [; text] u` with at most Shift.
            prop_assert!(out.starts_with("\x1b[") && out.ends_with('u'), "{:?}", out);
            let fields: Vec<&str> = out[2..out.len() - 1].split(';').collect();
            let modifier_field = fields.get(1).copied().unwrap_or("");
            let modifier = modifier_field.split(':').next().unwrap();
            let bits = if modifier.is_empty() { 0 } else { modifier.parse::<u32>().unwrap() - 1 };
            prop_assert_eq!(bits & 0b110, 0, "Control or Alt encoded in {:?}", out);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Mouse and focus
// ---------------------------------------------------------------------------------------

fn mouse_event() -> impl Strategy<Value = MouseEvent> {
    let kind = prop::sample::select(vec![
        MouseEventKind::Press,
        MouseEventKind::Release,
        MouseEventKind::Motion,
    ]);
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
    (kind, button, coordinate.clone(), coordinate, modifiers()).prop_map(
        |(kind, button, column, row, modifiers)| MouseEvent {
            kind,
            button,
            column,
            row,
            modifiers,
        },
    )
}

proptest! {
    /// Mouse reports are either the SGR form (ASCII, exact coordinates) or the six-byte X10
    /// form (raw bytes, each at least 32), and nothing at all when the mode is off.
    #[test]
    fn mouse_reports_are_well_formed(event in mouse_event(), modes in terminal_modes()) {
        let mut out = b"q".to_vec();
        let wrote = encode_mouse(&event, &modes, &mut out);
        prop_assert_eq!(out[0], b'q');
        let out = &out[1..];
        prop_assert_eq!(wrote, !out.is_empty());
        if modes.mouse == MouseMode::Off {
            prop_assert!(!wrote);
        }
        if !wrote {
            return Ok(());
        }
        if modes.mouse_sgr {
            let text = std::str::from_utf8(out).unwrap();
            prop_assert!(text.starts_with("\x1b[<"), "{:?}", text);
            let release = event.kind == MouseEventKind::Release;
            prop_assert!(text.ends_with(if release { 'm' } else { 'M' }), "{:?}", text);
            let fields: Vec<u32> = text[3..text.len() - 1]
                .split(';')
                .map(|field| field.parse().unwrap())
                .collect();
            prop_assert_eq!(fields.len(), 3);
            prop_assert_eq!(fields[1], u32::from(event.column) + 1);
            prop_assert_eq!(fields[2], u32::from(event.row) + 1);
        } else {
            prop_assert_eq!(out.len(), 6, "{}", show(out));
            prop_assert_eq!(&out[..3], b"\x1b[M");
            prop_assert!(out[3..].iter().all(|byte| *byte >= 32), "{}", show(out));
            let expected_column = 32 + (u32::from(event.column) + 1).min(223);
            let expected_row = 32 + (u32::from(event.row) + 1).min(223);
            prop_assert_eq!(u32::from(out[4]), expected_column);
            prop_assert_eq!(u32::from(out[5]), expected_row);
        }
    }

    /// Focus reports exist exactly when mode 1004 is set.
    #[test]
    fn focus_reports_follow_the_mode(gained in any::<bool>(), modes in terminal_modes()) {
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
