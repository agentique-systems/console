//! Test group 3: the kitty keyboard protocol. Section names refer to
//! <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>.

use console_input::kitty_flags::{
    DISAMBIGUATE, REPORT_ALL_KEYS, REPORT_ALTERNATE_KEYS, REPORT_EVENT_TYPES, REPORT_TEXT,
};
use console_input::{
    Key, KeyEvent, KeyEventKind, KeypadKey, MediaKey, ModifierKey, Modifiers, TerminalModes,
};

use crate::{A, C, M, NONE, S, ch, check, check_str, key, layout_key, press};

const CAPS: Modifiers = Modifiers::CAPS_LOCK;
const NUM: Modifiers = Modifiers::NUM_LOCK;

fn flags(kitty_flags: u8) -> TerminalModes {
    TerminalModes { kitty_flags, ..TerminalModes::default() }
}

fn repeat(event: KeyEvent) -> KeyEvent {
    event.with_kind(KeyEventKind::Repeat)
}

fn release(event: KeyEvent) -> KeyEvent {
    event.with_kind(KeyEventKind::Release)
}

// ---------------------------------------------------------------------------------------
// Flag 0b1: "Disambiguate escape codes"
// ---------------------------------------------------------------------------------------

#[test]
fn disambiguate_reports_esc_and_modified_text_keys_as_csi_u() {
    let modes = flags(DISAMBIGUATE);
    // "Turning on this flag will cause the terminal to report the Esc, alt+key, ctrl+key,
    // ctrl+alt+key, shift+alt+key keys using CSI u sequences instead of legacy ones."
    check_str(&press(Key::Escape, NONE), &modes, "\x1b[27u");
    check_str(&ch('a', A), &modes, "\x1b[97;3u");
    check_str(&ch('c', C), &modes, "\x1b[99;5u");
    check_str(&ch('a', C | A), &modes, "\x1b[97;7u");
    check_str(&ch('a', S | A), &modes, "\x1b[97;4u");
    check_str(&ch('[', A), &modes, "\x1b[91;3u");
    check_str(&press(Key::Space, C), &modes, "\x1b[32;5u");
    check_str(&press(Key::Space, A), &modes, "\x1b[32;3u");
    // "Key codes": "if the user presses ctrl+shift+a the escape code would be
    // CSI 97;modifiers u. It must not be CSI 65; modifiers u."
    check_str(&ch('a', C | S), &modes, "\x1b[97;6u");
    check_str(&ch('A', C | S), &modes, "\x1b[97;6u");
    // "Legacy text keys": "Any other combination of modifiers with these keys is output as
    // the appropriate CSI u escape code": super is modifier bit 8.
    check_str(&ch('a', M), &modes, "\x1b[97;9u");
    check_str(&ch('a', M | S | C), &modes, "\x1b[97;14u");
    // The key code is the layout's unshifted character, also outside ASCII.
    check_str(&ch('с', C), &modes, "\x1b[1089;5u");
}

#[test]
fn disambiguate_keeps_text_as_text() {
    let modes = flags(DISAMBIGUATE);
    // "An overview": "When a key event produces text, the text is sent directly as UTF-8
    // encoded bytes."
    check_str(&ch('a', NONE).with_text("a"), &modes, "a");
    check_str(&ch('a', S).with_text("A"), &modes, "A");
    check_str(&layout_key('2', '@', S), &modes, "@");
    check_str(&ch('ä', NONE).with_text("ä"), &modes, "ä");
    check_str(&press(Key::Space, NONE), &modes, " ");
    check_str(&press(Key::Space, S), &modes, " ");
    // Without text from the layout the character is derived from the key.
    check_str(&ch('a', S), &modes, "A");
    // "Note that the Lock modifiers are not reported for text producing keys, to keep them
    // usable in legacy programs."
    check_str(&ch('a', CAPS).with_text("A"), &modes, "A");
    check_str(&ch('1', NUM).with_text("1"), &modes, "1");
    check_str(&ch('a', C | NUM | CAPS), &modes, "\x1b[97;5u");
}

#[test]
fn disambiguate_enter_tab_backspace_stay_legacy_when_unmodified() {
    // "The only exceptions are the Enter, Tab and Backspace keys which still generate the same
    // bytes as in legacy mode this is to allow the user to type and execute commands in the
    // shell such as reset after a program that sets this mode crashes without clearing it."
    // "Quickstart": "0x0d - for the Enter key, 0x7f or 0x08 - for Backspace, 0x09 - for Tab".
    for kitty_flags in [
        DISAMBIGUATE,
        DISAMBIGUATE | REPORT_EVENT_TYPES,
        DISAMBIGUATE | REPORT_ALTERNATE_KEYS,
        DISAMBIGUATE | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS,
        REPORT_EVENT_TYPES,
        REPORT_ALTERNATE_KEYS,
        REPORT_TEXT,
    ] {
        let modes = flags(kitty_flags);
        for locks in [NONE, CAPS, NUM, CAPS | NUM] {
            check(&press(Key::Enter, locks), &modes, Some(b"\r"));
            check(&press(Key::Tab, locks), &modes, Some(b"\t"));
            check(&press(Key::Backspace, locks), &modes, Some(b"\x7f"));
        }
    }
    // Resolved ambiguity: the exception covers the unmodified keys. With a modifier they are
    // key events that "do not generate text" and take the `CSI number ; modifier u` form.
    let modes = flags(DISAMBIGUATE);
    check_str(&press(Key::Enter, S), &modes, "\x1b[13;2u");
    check_str(&press(Key::Enter, C), &modes, "\x1b[13;5u");
    check_str(&press(Key::Enter, A), &modes, "\x1b[13;3u");
    check_str(&press(Key::Tab, S), &modes, "\x1b[9;2u");
    check_str(&press(Key::Tab, C), &modes, "\x1b[9;5u");
    // "Bugs in fixterms": "ctrl+shift+tab should be CSI 9 ; 6 u not CSI 1 ; 5 Z".
    check_str(&press(Key::Tab, C | S), &modes, "\x1b[9;6u");
    check_str(&press(Key::Backspace, C), &modes, "\x1b[127;5u");
    check_str(&press(Key::Backspace, A), &modes, "\x1b[127;3u");
    // They are not text-producing keys, so locks are reported once a modifier is held.
    check_str(&press(Key::Enter, S | NUM), &modes, "\x1b[13;130u");
}

#[test]
fn disambiguate_functional_keys_use_csi_forms_only() {
    // "With this flag turned on, all key events that do not generate text are represented in
    // one of the following two forms: CSI number; modifier u / CSI 1; modifier [~ABCDEFHPQS]".
    // Numbers and finals: "Functional key definitions".
    let keys: [(Key, &str, &str); 22] = [
        (Key::Up, "\x1b[A", "\x1b[1;5A"),
        (Key::Down, "\x1b[B", "\x1b[1;5B"),
        (Key::Right, "\x1b[C", "\x1b[1;5C"),
        (Key::Left, "\x1b[D", "\x1b[1;5D"),
        (Key::Home, "\x1b[H", "\x1b[1;5H"),
        (Key::End, "\x1b[F", "\x1b[1;5F"),
        (Key::Insert, "\x1b[2~", "\x1b[2;5~"),
        (Key::Delete, "\x1b[3~", "\x1b[3;5~"),
        (Key::PageUp, "\x1b[5~", "\x1b[5;5~"),
        (Key::PageDown, "\x1b[6~", "\x1b[6;5~"),
        (Key::F(1), "\x1b[P", "\x1b[1;5P"),
        (Key::F(2), "\x1b[Q", "\x1b[1;5Q"),
        // "CSI R conflicts with the Cursor Position Report, so it was removed."
        (Key::F(3), "\x1b[13~", "\x1b[13;5~"),
        (Key::F(4), "\x1b[S", "\x1b[1;5S"),
        (Key::F(5), "\x1b[15~", "\x1b[15;5~"),
        (Key::F(6), "\x1b[17~", "\x1b[17;5~"),
        (Key::F(7), "\x1b[18~", "\x1b[18;5~"),
        (Key::F(8), "\x1b[19~", "\x1b[19;5~"),
        (Key::F(9), "\x1b[20~", "\x1b[20;5~"),
        (Key::F(10), "\x1b[21~", "\x1b[21;5~"),
        (Key::F(11), "\x1b[23~", "\x1b[23;5~"),
        (Key::F(12), "\x1b[24~", "\x1b[24;5~"),
    ];
    let app = TerminalModes { app_cursor: true, app_keypad: true, ..flags(DISAMBIGUATE) };
    for (key_code, plain, with_ctrl) in keys {
        for modes in [flags(DISAMBIGUATE), flags(REPORT_ALL_KEYS), app] {
            check_str(&press(key_code, NONE), &modes, plain);
            check_str(&press(key_code, C), &modes, with_ctrl);
        }
    }
    // Lock modifiers are reported for keys that produce no text ("Modifiers": caps_lock 64,
    // num_lock 128).
    let modes = flags(DISAMBIGUATE);
    check_str(&press(Key::Up, NUM), &modes, "\x1b[1;129A");
    check_str(&press(Key::Up, CAPS | S), &modes, "\x1b[1;66A");
    check_str(&press(Key::Delete, NUM | CAPS), &modes, "\x1b[3;193~");
    check_str(&press(Key::Escape, CAPS), &modes, "\x1b[27;65u");
}

#[test]
fn modifier_encoding() {
    // "Modifiers": shift 1, alt 2, ctrl 4, super 8, caps_lock 64, num_lock 128; "the modifier
    // value is encoded as a decimal number which is 1 + actual modifiers".
    let modes = flags(DISAMBIGUATE);
    let cases = [
        (S, 2),
        (A, 3),
        (C, 5),
        (M, 9),
        (S | C, 6),
        (S | A | C | M, 16),
        (CAPS, 65),
        (NUM, 129),
        (S | A | C | M | CAPS | NUM, 208),
    ];
    for (mods, value) in cases {
        check_str(&press(Key::F(5), mods), &modes, &format!("\x1b[15;{value}~"));
        check_str(&press(Key::Escape, mods), &modes, &format!("\x1b[27;{value}u"));
    }
}

#[test]
fn functional_key_codes() {
    // "Functional key definitions": every `number u` entry this encoder can produce.
    let modes = flags(DISAMBIGUATE);
    let named: [(Key, u32); 25] = [
        (Key::Escape, 27),
        (Key::ScrollLock, 57359),
        (Key::PrintScreen, 57361),
        (Key::Pause, 57362),
        (Key::Menu, 57363),
        (Key::Keypad(KeypadKey::Enter), 57414),
        (Key::Keypad(KeypadKey::Left), 57417),
        (Key::Keypad(KeypadKey::Right), 57418),
        (Key::Keypad(KeypadKey::Up), 57419),
        (Key::Keypad(KeypadKey::Down), 57420),
        (Key::Keypad(KeypadKey::PageUp), 57421),
        (Key::Keypad(KeypadKey::PageDown), 57422),
        (Key::Keypad(KeypadKey::Home), 57423),
        (Key::Keypad(KeypadKey::End), 57424),
        (Key::Keypad(KeypadKey::Insert), 57425),
        (Key::Keypad(KeypadKey::Delete), 57426),
        (Key::Media(MediaKey::Play), 57428),
        (Key::Media(MediaKey::Pause), 57429),
        (Key::Media(MediaKey::PlayPause), 57430),
        (Key::Media(MediaKey::Reverse), 57431),
        (Key::Media(MediaKey::Stop), 57432),
        (Key::Media(MediaKey::FastForward), 57433),
        (Key::Media(MediaKey::Rewind), 57434),
        (Key::Media(MediaKey::TrackNext), 57435),
        (Key::Media(MediaKey::TrackPrevious), 57436),
    ];
    for (key_code, number) in named {
        check_str(&press(key_code, NONE), &modes, &format!("\x1b[{number}u"));
        check_str(&press(key_code, S), &modes, &format!("\x1b[{number};2u"));
    }
    let more_media = [
        (MediaKey::Record, 57437),
        (MediaKey::LowerVolume, 57438),
        (MediaKey::RaiseVolume, 57439),
        (MediaKey::MuteVolume, 57440),
    ];
    for (media, number) in more_media {
        check_str(&press(Key::Media(media), NONE), &modes, &format!("\x1b[{number}u"));
    }
    // F13 is 57376 and F35 is 57398, consecutive.
    for n in 13..=35u8 {
        let number = 57376 + u32::from(n - 13);
        check_str(&press(Key::F(n), NONE), &modes, &format!("\x1b[{number}u"));
    }
    check_str(&press(Key::F(13), NONE), &modes, "\x1b[57376u");
    check_str(&press(Key::F(35), NONE), &modes, "\x1b[57398u");
    check(&press(Key::F(0), NONE), &modes, None);
    check(&press(Key::F(36), NONE), &modes, None);
    // "KP_BEGIN: 1 E or 57427 ~": the first form.
    check_str(&press(Key::Keypad(KeypadKey::Begin), NONE), &modes, "\x1b[E");
    check_str(&press(Key::Keypad(KeypadKey::Begin), S), &modes, "\x1b[1;2E");
}

#[test]
fn keypad_keys_under_disambiguate() {
    // "Additionally, all non text keypad keys will be reported as separate keys with CSI u
    // encoding, using dedicated numbers from the table below." The keys that type a character
    // remain text until a modifier makes them escape codes. Application keypad mode has no
    // form in this protocol.
    let numbers = [
        (KeypadKey::Digit(0), 57399, "0"),
        (KeypadKey::Digit(1), 57400, "1"),
        (KeypadKey::Digit(2), 57401, "2"),
        (KeypadKey::Digit(3), 57402, "3"),
        (KeypadKey::Digit(4), 57403, "4"),
        (KeypadKey::Digit(5), 57404, "5"),
        (KeypadKey::Digit(6), 57405, "6"),
        (KeypadKey::Digit(7), 57406, "7"),
        (KeypadKey::Digit(8), 57407, "8"),
        (KeypadKey::Digit(9), 57408, "9"),
        (KeypadKey::Decimal, 57409, "."),
        (KeypadKey::Divide, 57410, "/"),
        (KeypadKey::Multiply, 57411, "*"),
        (KeypadKey::Subtract, 57412, "-"),
        (KeypadKey::Add, 57413, "+"),
        (KeypadKey::Equal, 57415, "="),
        (KeypadKey::Separator, 57416, ","),
    ];
    let app_keypad = TerminalModes { app_keypad: true, ..flags(DISAMBIGUATE) };
    for (keypad, number, text) in numbers {
        let key_code = Key::Keypad(keypad);
        for modes in [flags(DISAMBIGUATE), app_keypad] {
            check_str(&press(key_code, NUM).with_text(text), &modes, text);
            check_str(&press(key_code, NONE), &modes, text);
            check_str(&press(key_code, C), &modes, &format!("\x1b[{number};5u"));
        }
        // With report-all-keys every keypad key is an escape code, with its text if asked.
        check_str(&press(key_code, NONE), &flags(REPORT_ALL_KEYS), &format!("\x1b[{number}u"));
        let code_point = u32::from(text.chars().next().unwrap());
        check_str(
            &press(key_code, NONE).with_text(text),
            &flags(REPORT_ALL_KEYS | REPORT_TEXT),
            &format!("\x1b[{number};;{code_point}u"),
        );
    }
    check(&press(Key::Keypad(KeypadKey::Digit(10)), NONE), &flags(DISAMBIGUATE), None);
}

#[test]
fn modifier_and_lock_keys_need_report_all_keys() {
    // "Report all keys as escape codes": "Additionally, with this mode, events for pressing
    // modifier keys are reported."
    let modifier_keys = [
        Key::Modifier(ModifierKey::LeftShift),
        Key::Modifier(ModifierKey::RightControl),
        Key::Modifier(ModifierKey::IsoLevel3Shift),
        Key::CapsLock,
        Key::NumLock,
    ];
    for kitty_flags in [
        DISAMBIGUATE,
        DISAMBIGUATE | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS,
        REPORT_EVENT_TYPES,
    ] {
        for key_code in modifier_keys {
            check(&press(key_code, NONE), &flags(kitty_flags), None);
            check(&release(press(key_code, NONE)), &flags(kitty_flags), None);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Flag 0b10: "Report event types"
// ---------------------------------------------------------------------------------------

#[test]
fn event_types_with_disambiguate() {
    let modes = flags(DISAMBIGUATE | REPORT_EVENT_TYPES);
    // "Event types": `CSI key-code;modifier:2` is a repeat, `:3` a release; a press has no
    // sub-field.
    check_str(&ch('a', C), &modes, "\x1b[97;5u");
    check_str(&repeat(ch('a', C)), &modes, "\x1b[97;5:2u");
    check_str(&release(ch('a', C)), &modes, "\x1b[97;5:3u");
    // "If no modifiers are present, the modifiers field must have the value 1 and the event
    // type sub-field the type of event."
    check_str(&release(press(Key::Escape, NONE)), &modes, "\x1b[27;1:3u");
    check_str(&repeat(press(Key::Escape, NONE)), &modes, "\x1b[27;1:2u");
    check_str(&release(press(Key::Up, NONE)), &modes, "\x1b[1;1:3A");
    check_str(&repeat(press(Key::Up, S)), &modes, "\x1b[1;2:2A");
    check_str(&release(press(Key::F(5), NONE)), &modes, "\x1b[15;1:3~");
    check_str(&release(press(Key::F(3), C)), &modes, "\x1b[13;5:3~");
    check_str(&release(press(Key::Keypad(KeypadKey::Enter), NONE)), &modes, "\x1b[57414;1:3u");
    // "Key events that result in text are reported as plain UTF-8 text, so events are not
    // supported for them, unless the application requests key report mode."
    check_str(&repeat(ch('a', NONE).with_text("a")), &modes, "a");
    check(&release(ch('a', NONE).with_text("a")), &modes, None);
    check(&release(ch('a', S).with_text("A")), &modes, None);
    check(&release(press(Key::Space, NONE)), &modes, None);
    // "The Enter, Tab and Backspace keys will not have release events unless Report all keys
    // is also set."
    for key_code in [Key::Enter, Key::Tab, Key::Backspace] {
        check(&release(press(key_code, NONE)), &modes, None);
        check(&release(press(key_code, S)), &modes, None);
        let pressed = key(&press(key_code, NONE), &modes).unwrap();
        check(&repeat(press(key_code, NONE)), &modes, Some(&pressed));
    }
    check_str(&repeat(press(Key::Enter, S)), &modes, "\x1b[13;2:2u");
}

#[test]
fn without_the_event_type_flag_repeat_is_a_press_and_release_is_silent() {
    // "Report event types": "Normally only key press events are reported and key repeat events
    // are treated as key press events."
    for kitty_flags in [
        DISAMBIGUATE,
        REPORT_ALTERNATE_KEYS,
        REPORT_ALL_KEYS,
        REPORT_ALL_KEYS | REPORT_TEXT,
        DISAMBIGUATE | REPORT_ALTERNATE_KEYS | REPORT_ALL_KEYS | REPORT_TEXT,
    ] {
        let modes = flags(kitty_flags);
        for event in [
            ch('a', NONE).with_text("a"),
            ch('a', C),
            press(Key::Up, NONE),
            press(Key::Escape, NONE),
            press(Key::Enter, NONE),
            press(Key::F(13), S),
            press(Key::Modifier(ModifierKey::LeftShift), S),
        ] {
            let pressed = key(&event, &modes);
            check(&repeat(event.clone()), &modes, pressed.as_deref());
            check(&release(event), &modes, None);
        }
    }
}

#[test]
fn event_types_alone_extend_only_keys_with_a_csi_form() {
    // Resolved ambiguity: with only this flag there is no disambiguation, so keys keep their
    // legacy encoding; repeat and release can be expressed only by the CSI forms of "Legacy
    // functional keys".
    let modes = flags(REPORT_EVENT_TYPES);
    let app_cursor = TerminalModes { app_cursor: true, ..modes };
    check_str(&press(Key::Up, NONE), &modes, "\x1b[A");
    check_str(&press(Key::Up, NONE), &app_cursor, "\x1bOA");
    check_str(&repeat(press(Key::Up, NONE)), &modes, "\x1b[1;1:2A");
    check_str(&release(press(Key::Up, NONE)), &app_cursor, "\x1b[1;1:3A");
    check_str(&release(press(Key::Up, S)), &modes, "\x1b[1;2:3A");
    check_str(&press(Key::F(1), NONE), &modes, "\x1bOP");
    check_str(&release(press(Key::F(1), NONE)), &modes, "\x1b[1;1:3P");
    check_str(&release(press(Key::F(5), C)), &modes, "\x1b[15;5:3~");
    check_str(&release(press(Key::Delete, NONE)), &modes, "\x1b[3;1:3~");
    // Legacy modifiers have no lock bits.
    check_str(&release(press(Key::Up, Modifiers::NUM_LOCK)), &modes, "\x1b[1;1:3A");
    // Keys whose legacy form is plain bytes: press and repeat as before, no release.
    check(&ch('c', C), &modes, Some(b"\x03"));
    check(&repeat(ch('c', C)), &modes, Some(b"\x03"));
    check(&release(ch('c', C)), &modes, None);
    check(&press(Key::Escape, NONE), &modes, Some(b"\x1b"));
    check(&release(press(Key::Escape, NONE)), &modes, None);
    check(&release(press(Key::Enter, NONE)), &modes, None);
    check(&release(ch('a', NONE).with_text("a")), &modes, None);
    check(&release(press(Key::F(30), NONE)), &modes, None);
}

// ---------------------------------------------------------------------------------------
// Flag 0b100: "Report alternate keys"
// ---------------------------------------------------------------------------------------

#[test]
fn alternate_keys() {
    let modes = flags(DISAMBIGUATE | REPORT_ALTERNATE_KEYS);
    // "Key codes": "the terminal can send two additional Unicode codepoints, the shifted key
    // and base layout key, separated by colons"; "the shifted key must be present only if
    // shift is also present in the modifiers".
    check_str(&ch('a', C | S), &modes, "\x1b[97:65;6u");
    check_str(&ch('a', C), &modes, "\x1b[97;5u");
    // The spec's motivating shortcut, ctrl+shift+equal against ctrl+plus.
    check_str(&layout_key('=', '+', C | S), &modes, "\x1b[61:43;6u");
    // Without knowledge of the layout a non-letter has no shifted alternate.
    check_str(&ch('=', C | S), &modes, "\x1b[61;6u");
    // "If the terminal wants to send only a base layout key but no shifted key, it must use an
    // empty sub-field for the shifted key, like this: CSI unicode-key-code::base-layout-key".
    // The example: Cyrillic `с` is `c` (99) in the standard layout.
    let mut cyrillic = ch('с', C);
    cyrillic.base_layout_key = Some('c');
    check_str(&cyrillic, &modes, "\x1b[1089::99;5u");
    cyrillic.modifiers = C | S;
    check_str(&cyrillic, &modes, "\x1b[1089:1057:99;6u");
    // A base-layout key equal to the key adds nothing.
    let mut latin = ch('c', C);
    latin.base_layout_key = Some('c');
    check_str(&latin, &modes, "\x1b[99;5u");
    // Functional keys have no alternates.
    check_str(&press(Key::Escape, S), &modes, "\x1b[27;2u");
    check_str(&press(Key::Up, S), &modes, "\x1b[1;2A");
}

#[test]
fn alternate_keys_affect_only_events_that_are_already_escape_codes() {
    // "Report alternate keys": "only key events represented as escape codes due to the other
    // enhancements in effect will be affected by this enhancement."
    let alone = flags(REPORT_ALTERNATE_KEYS);
    check_str(&ch('a', S).with_text("A"), &alone, "A");
    check(&ch('a', C | S), &alone, Some(b"\x01"));
    check_str(&press(Key::Up, S), &alone, "\x1b[1;2A");
    check(&press(Key::Escape, NONE), &alone, Some(b"\x1b"));
    let with_disambiguate = flags(DISAMBIGUATE | REPORT_ALTERNATE_KEYS);
    check_str(&ch('a', S).with_text("A"), &with_disambiguate, "A");
    // With report-all-keys the shifted text key is an escape code and gets its alternate.
    let all = flags(REPORT_ALL_KEYS | REPORT_ALTERNATE_KEYS);
    check_str(&ch('a', S).with_text("A"), &all, "\x1b[97:65;2u");
    check_str(&layout_key('2', '@', S), &all, "\x1b[50:64;2u");
    check_str(&ch('a', NONE).with_text("a"), &all, "\x1b[97u");
}

// ---------------------------------------------------------------------------------------
// Flag 0b1000: "Report all keys as escape codes"
// ---------------------------------------------------------------------------------------

#[test]
fn all_keys_are_escape_codes() {
    let modes = flags(REPORT_ALL_KEYS);
    // "This progressive enhancement turns on key reporting even for key events that generate
    // text. When it is enabled, text will not be sent, instead only key events are sent."
    check_str(&ch('a', NONE).with_text("a"), &modes, "\x1b[97u");
    check_str(&ch('a', S).with_text("A"), &modes, "\x1b[97;2u");
    check_str(&ch('ä', NONE).with_text("ä"), &modes, "\x1b[228u");
    check_str(&press(Key::Space, NONE), &modes, "\x1b[32u");
    check_str(&ch('a', C), &modes, "\x1b[97;5u");
    // "Note that all keys are reported as escape codes, including Enter, Tab, Backspace etc."
    check_str(&press(Key::Enter, NONE), &modes, "\x1b[13u");
    check_str(&press(Key::Tab, NONE), &modes, "\x1b[9u");
    check_str(&press(Key::Backspace, NONE), &modes, "\x1b[127u");
    check_str(&press(Key::Escape, NONE), &modes, "\x1b[27u");
    check_str(&press(Key::Tab, S), &modes, "\x1b[9;2u");
    // "To get lock modifiers for all keys use the Report all keys enhancement."
    check_str(&ch('a', CAPS).with_text("A"), &modes, "\x1b[97;65u");
    check_str(&press(Key::Enter, NUM), &modes, "\x1b[13;129u");
    check_str(&ch('a', S | CAPS | NUM), &modes, "\x1b[97;194u");
}

#[test]
fn all_keys_report_modifier_keys() {
    let modes = flags(REPORT_ALL_KEYS | REPORT_EVENT_TYPES);
    // "Functional key definitions": LEFT_SHIFT 57441 … ISO_LEVEL5_SHIFT 57454, CAPS_LOCK 57358,
    // NUM_LOCK 57360. "Modifiers": "when pressing the LEFT_CONTROL key, the ctrl bit must be
    // set and when releasing it, it must be reset."
    let keys = [
        (ModifierKey::LeftShift, 57441, 2),
        (ModifierKey::LeftControl, 57442, 5),
        (ModifierKey::LeftAlt, 57443, 3),
        (ModifierKey::LeftSuper, 57444, 9),
        (ModifierKey::LeftHyper, 57445, 1),
        (ModifierKey::LeftMeta, 57446, 1),
        (ModifierKey::RightShift, 57447, 2),
        (ModifierKey::RightControl, 57448, 5),
        (ModifierKey::RightAlt, 57449, 3),
        (ModifierKey::RightSuper, 57450, 9),
        (ModifierKey::RightHyper, 57451, 1),
        (ModifierKey::RightMeta, 57452, 1),
        (ModifierKey::IsoLevel3Shift, 57453, 1),
        (ModifierKey::IsoLevel5Shift, 57454, 1),
    ];
    for (modifier, number, own) in keys {
        let key_code = Key::Modifier(modifier);
        // The press carries the key's own bit even when the caller's state predates it.
        let pressed =
            if own == 1 { format!("\x1b[{number}u") } else { format!("\x1b[{number};{own}u") };
        check_str(&press(key_code, NONE), &modes, &pressed);
        // The release reports the state as given: reset when the key was the only one down.
        check_str(&release(press(key_code, NONE)), &modes, &format!("\x1b[{number};1:3u"));
    }
    // "When both left and right control keys are pressed and one is released, the release
    // event must have the ctrl bit set."
    let left_control = Key::Modifier(ModifierKey::LeftControl);
    check_str(&release(press(left_control, C)), &modes, "\x1b[57442;5:3u");
    check_str(&press(left_control, S), &modes, "\x1b[57442;6u");
    check_str(&repeat(press(left_control, C)), &modes, "\x1b[57442;5:2u");
    // Lock keys report the lock state the caller supplies.
    check_str(&press(Key::CapsLock, CAPS), &modes, "\x1b[57358;65u");
    check_str(&press(Key::CapsLock, NONE), &modes, "\x1b[57358u");
    check_str(&press(Key::NumLock, NUM), &modes, "\x1b[57360;129u");
    check_str(&release(press(Key::NumLock, NUM)), &modes, "\x1b[57360;129:3u");
}

#[test]
fn all_keys_with_event_types() {
    let modes = flags(REPORT_ALL_KEYS | REPORT_EVENT_TYPES);
    check_str(&ch('a', NONE).with_text("a"), &modes, "\x1b[97u");
    check_str(&repeat(ch('a', NONE).with_text("a")), &modes, "\x1b[97;1:2u");
    check_str(&release(ch('a', NONE).with_text("a")), &modes, "\x1b[97;1:3u");
    check_str(&release(ch('w', S)), &modes, "\x1b[119;2:3u");
    // Enter, Tab, and Backspace have release events once all keys are reported.
    check_str(&release(press(Key::Enter, NONE)), &modes, "\x1b[13;1:3u");
    check_str(&release(press(Key::Tab, NONE)), &modes, "\x1b[9;1:3u");
    check_str(&release(press(Key::Backspace, NONE)), &modes, "\x1b[127;1:3u");
    check_str(&release(press(Key::Space, NONE)), &modes, "\x1b[32;1:3u");
}

// ---------------------------------------------------------------------------------------
// Flag 0b10000: "Report associated text"
// ---------------------------------------------------------------------------------------

#[test]
fn associated_text() {
    let modes = flags(REPORT_ALL_KEYS | REPORT_TEXT);
    // "Text as code points": "shift+a -> CSI 97 ; 2 ; 65 u  # The text 'A' is reported as 65".
    check_str(&ch('a', S).with_text("A"), &modes, "\x1b[97;2;65u");
    // No modifiers: the field is empty, as in the example `CSI 0 ; ; 229 u`.
    check_str(&ch('a', NONE).with_text("a"), &modes, "\x1b[97;;97u");
    check_str(&ch('ä', NONE).with_text("ä"), &modes, "\x1b[228;;228u");
    check_str(&press(Key::Space, NONE), &modes, "\x1b[32;;32u");
    // "If multiple code points are present, they must be separated by colons."
    check_str(&ch('e', NONE).with_text("e\u{301}"), &modes, "\x1b[101;;101:769u");
    // Without text from the layout, the text is derived from the key.
    check_str(&ch('a', S), &modes, "\x1b[97;2;65u");
    // No text when Control or Alt is held, and "the associated text must not contain control
    // codes": Enter, Tab, Backspace, and Escape have none.
    check_str(&ch('a', C), &modes, "\x1b[97;5u");
    check_str(&ch('a', A), &modes, "\x1b[97;3u");
    check_str(&ch('c', C).with_text("\x03"), &modes, "\x1b[99;5u");
    check_str(&press(Key::Enter, NONE), &modes, "\x1b[13u");
    check_str(&press(Key::Tab, NONE), &modes, "\x1b[9u");
    check_str(&press(Key::Escape, NONE), &modes, "\x1b[27u");
    check_str(&press(Key::Up, NONE), &modes, "\x1b[A");
}

#[test]
fn associated_text_with_event_types_and_alternates() {
    let modes = flags(REPORT_ALL_KEYS | REPORT_TEXT | REPORT_EVENT_TYPES);
    check_str(&repeat(ch('a', NONE).with_text("a")), &modes, "\x1b[97;1:2;97u");
    // A release produces no text.
    check_str(&release(ch('a', NONE).with_text("a")), &modes, "\x1b[97;1:3u");
    // Every flag together: `CSI key:shifted ; modifiers ; text u`.
    let all = flags(
        DISAMBIGUATE | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS | REPORT_ALL_KEYS | REPORT_TEXT,
    );
    check_str(&ch('a', S).with_text("A"), &all, "\x1b[97:65;2;65u");
    check_str(&repeat(ch('a', S).with_text("A")), &all, "\x1b[97:65;2:2;65u");
    check_str(&release(ch('a', S).with_text("A")), &all, "\x1b[97:65;2:3u");
    let mut cyrillic = ch('с', S).with_text("С");
    cyrillic.base_layout_key = Some('c');
    check_str(&cyrillic, &all, "\x1b[1089:1057:99;2;1057u");
}

#[test]
fn associated_text_is_undefined_without_report_all_keys() {
    // "Note that this flag is an enhancement to Report all keys and is undefined if used
    // without it": it then changes nothing.
    for (with_text, without) in [(REPORT_TEXT, 0), (DISAMBIGUATE | REPORT_TEXT, DISAMBIGUATE)] {
        for event in [
            ch('a', NONE).with_text("a"),
            ch('a', S).with_text("A"),
            ch('a', C),
            press(Key::Enter, NONE),
            press(Key::Up, C),
            press(Key::Escape, NONE),
        ] {
            let expected = key(&event, &flags(without));
            check(&event, &flags(with_text), expected.as_deref());
        }
    }
}

// ---------------------------------------------------------------------------------------
// Flags that leave keys in legacy encoding, unknown bits, and precedence
// ---------------------------------------------------------------------------------------

#[test]
fn flags_without_disambiguate_or_all_keys_keep_the_legacy_encoding() {
    let legacy = TerminalModes { app_cursor: true, app_keypad: true, ..TerminalModes::default() };
    for kitty_flags in [
        REPORT_ALTERNATE_KEYS,
        REPORT_TEXT,
        REPORT_ALTERNATE_KEYS | REPORT_TEXT,
        REPORT_EVENT_TYPES,
        0b0010_0000,
        0b1100_0000,
    ] {
        let modes = TerminalModes { kitty_flags, ..legacy };
        for event in [
            ch('a', NONE).with_text("a"),
            ch('a', C),
            ch('a', A),
            ch('a', C | S),
            press(Key::Escape, NONE),
            press(Key::Up, NONE),
            press(Key::Up, C),
            press(Key::F(1), NONE),
            press(Key::F(3), S),
            press(Key::Tab, S),
            press(Key::Backspace, C),
            press(Key::Keypad(KeypadKey::Digit(4)), NONE),
            press(Key::Keypad(KeypadKey::Enter), NONE),
        ] {
            let expected = key(&event, &legacy);
            check(&event, &modes, expected.as_deref());
        }
    }
}

#[test]
fn kitty_takes_precedence_over_modify_other_keys() {
    let both = TerminalModes { modify_other_keys: 2, ..flags(DISAMBIGUATE) };
    check_str(&ch('a', C), &both, "\x1b[97;5u");
    check_str(&press(Key::Tab, S), &both, "\x1b[9;2u");
    // Flags that do not change key encoding leave modifyOtherKeys in charge.
    let events_only = TerminalModes { modify_other_keys: 2, ..flags(REPORT_EVENT_TYPES) };
    check_str(&ch('a', C), &events_only, "\x1b[27;5;97~");
    check_str(&release(press(Key::Up, NONE)), &events_only, "\x1b[1;1:3A");
    check(&release(ch('a', C)), &events_only, None);
}

#[test]
fn super_combinations_in_all_keys_mode() {
    let modes = flags(REPORT_ALL_KEYS | REPORT_TEXT);
    // Super held: the layout produced no text for the terminal, so none is reported.
    check_str(&ch('v', M).with_text("v"), &modes, "\x1b[118;9u");
    check_str(&press(Key::Enter, M), &modes, "\x1b[13;9u");
}
