//! The kitty keyboard protocol. Section names refer to
//! <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>.
//!
//! Modifier keys and media keys are not keys of the contract (C-2.0), so their key numbers are
//! not tested here (see the work-package report, "Contract change requests").

use console_domain::input::{Key, KeyEvent, Modifiers, NamedKey};
use console_terminal::Modes;
use console_terminal::input::encode_text;
use console_terminal::input::kitty_flags::{
    DISAMBIGUATE, REPORT_ALL_KEYS, REPORT_ALTERNATE_KEYS, REPORT_EVENT_TYPES, REPORT_TEXT,
};

use crate::{
    A, BACKSPACE, C, CAPS, DELETE, END, ENTER, ESCAPE, EventExt, HOME, INSERT, LEFT, M, MENU, NONE,
    NUM, PAGE_DOWN, PAGE_UP, RIGHT, S, SPACE, TAB, UP, ch, check, check_str, f, key, kp_digit,
    layout_key, named, press, release, repeat,
};

fn flags(kitty_keyboard: u8) -> Modes {
    Modes { kitty_keyboard, ..Modes::default() }
}

// ---------------------------------------------------------------------------------------
// Flag 0b1: "Disambiguate escape codes"
// ---------------------------------------------------------------------------------------

#[test]
fn disambiguate_reports_esc_and_modified_text_keys_as_csi_u() {
    let modes = flags(DISAMBIGUATE);
    // "Turning on this flag will cause the terminal to report the Esc, alt+key, ctrl+key,
    // ctrl+alt+key, shift+alt+key keys using CSI u sequences instead of legacy ones."
    check_str(&press(ESCAPE, NONE), &modes, "\x1b[27u");
    check_str(&ch('a', A), &modes, "\x1b[97;3u");
    check_str(&ch('c', C), &modes, "\x1b[99;5u");
    check_str(&ch('a', C | A), &modes, "\x1b[97;7u");
    check_str(&ch('a', S | A), &modes, "\x1b[97;4u");
    check_str(&ch('[', A), &modes, "\x1b[91;3u");
    check_str(&press(SPACE, C), &modes, "\x1b[32;5u");
    check_str(&press(SPACE, A), &modes, "\x1b[32;3u");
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
    check_str(&press(SPACE, NONE), &modes, " ");
    check_str(&press(SPACE, S), &modes, " ");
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
            check(&press(ENTER, locks), &modes, Some(b"\r"));
            check(&press(TAB, locks), &modes, Some(b"\t"));
            check(&press(BACKSPACE, locks), &modes, Some(b"\x7f"));
        }
    }
    // Resolved ambiguity: the exception covers the unmodified keys. With a modifier they are
    // key events that "do not generate text" and take the `CSI number ; modifier u` form.
    let modes = flags(DISAMBIGUATE);
    check_str(&press(ENTER, S), &modes, "\x1b[13;2u");
    check_str(&press(ENTER, C), &modes, "\x1b[13;5u");
    check_str(&press(ENTER, A), &modes, "\x1b[13;3u");
    check_str(&press(TAB, S), &modes, "\x1b[9;2u");
    check_str(&press(TAB, C), &modes, "\x1b[9;5u");
    // "Bugs in fixterms": "ctrl+shift+tab should be CSI 9 ; 6 u not CSI 1 ; 5 Z".
    check_str(&press(TAB, C | S), &modes, "\x1b[9;6u");
    check_str(&press(BACKSPACE, C), &modes, "\x1b[127;5u");
    check_str(&press(BACKSPACE, A), &modes, "\x1b[127;3u");
    // They are not text-producing keys, so locks are reported once a modifier is held.
    check_str(&press(ENTER, S | NUM), &modes, "\x1b[13;130u");
}

#[test]
fn disambiguate_functional_keys_use_csi_forms_only() {
    // "With this flag turned on, all key events that do not generate text are represented in
    // one of the following two forms: CSI number; modifier u / CSI 1; modifier [~ABCDEFHPQS]".
    // Numbers and finals: "Functional key definitions".
    let keys: [(Key, &str, &str); 22] = [
        (UP, "\x1b[A", "\x1b[1;5A"),
        (crate::DOWN, "\x1b[B", "\x1b[1;5B"),
        (RIGHT, "\x1b[C", "\x1b[1;5C"),
        (LEFT, "\x1b[D", "\x1b[1;5D"),
        (HOME, "\x1b[H", "\x1b[1;5H"),
        (END, "\x1b[F", "\x1b[1;5F"),
        (INSERT, "\x1b[2~", "\x1b[2;5~"),
        (DELETE, "\x1b[3~", "\x1b[3;5~"),
        (PAGE_UP, "\x1b[5~", "\x1b[5;5~"),
        (PAGE_DOWN, "\x1b[6~", "\x1b[6;5~"),
        (f(1), "\x1b[P", "\x1b[1;5P"),
        (f(2), "\x1b[Q", "\x1b[1;5Q"),
        // "CSI R conflicts with the Cursor Position Report, so it was removed."
        (f(3), "\x1b[13~", "\x1b[13;5~"),
        (f(4), "\x1b[S", "\x1b[1;5S"),
        (f(5), "\x1b[15~", "\x1b[15;5~"),
        (f(6), "\x1b[17~", "\x1b[17;5~"),
        (f(7), "\x1b[18~", "\x1b[18;5~"),
        (f(8), "\x1b[19~", "\x1b[19;5~"),
        (f(9), "\x1b[20~", "\x1b[20;5~"),
        (f(10), "\x1b[21~", "\x1b[21;5~"),
        (f(11), "\x1b[23~", "\x1b[23;5~"),
        (f(12), "\x1b[24~", "\x1b[24;5~"),
    ];
    let app = Modes { app_cursor: true, app_keypad: true, ..flags(DISAMBIGUATE) };
    for (key_code, plain, with_ctrl) in keys {
        for modes in [flags(DISAMBIGUATE), flags(REPORT_ALL_KEYS), app] {
            check_str(&press(key_code, NONE), &modes, plain);
            check_str(&press(key_code, C), &modes, with_ctrl);
        }
    }
    // Lock modifiers are reported for keys that produce no text ("Modifiers": caps_lock 64,
    // num_lock 128).
    let modes = flags(DISAMBIGUATE);
    check_str(&press(UP, NUM), &modes, "\x1b[1;129A");
    check_str(&press(UP, CAPS | S), &modes, "\x1b[1;66A");
    check_str(&press(DELETE, NUM | CAPS), &modes, "\x1b[3;193~");
    check_str(&press(ESCAPE, CAPS), &modes, "\x1b[27;65u");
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
        // Either side of a modifier is the modifier.
        (Modifiers::CTRL_RIGHT | Modifiers::ALT_RIGHT | Modifiers::SUPER_RIGHT, 15),
    ];
    for (mods, value) in cases {
        check_str(&press(f(5), mods), &modes, &format!("\x1b[15;{value}~"));
        check_str(&press(ESCAPE, mods), &modes, &format!("\x1b[27;{value}u"));
    }
}

#[test]
fn functional_key_codes() {
    // "Functional key definitions": every `number u` entry the contract's keys can produce.
    let modes = flags(DISAMBIGUATE);
    let numbers: [(Key, u32); 16] = [
        (ESCAPE, 27),
        (named(NamedKey::ScrollLock), 57359),
        (named(NamedKey::PrintScreen), 57361),
        (named(NamedKey::Pause), 57362),
        (MENU, 57363),
        (named(NamedKey::KeypadEnter), 57414),
        (named(NamedKey::KeypadLeft), 57417),
        (named(NamedKey::KeypadRight), 57418),
        (named(NamedKey::KeypadUp), 57419),
        (named(NamedKey::KeypadDown), 57420),
        (named(NamedKey::KeypadPageUp), 57421),
        (named(NamedKey::KeypadPageDown), 57422),
        (named(NamedKey::KeypadHome), 57423),
        (named(NamedKey::KeypadEnd), 57424),
        (named(NamedKey::KeypadInsert), 57425),
        (named(NamedKey::KeypadDelete), 57426),
    ];
    for (key_code, number) in numbers {
        check_str(&press(key_code, NONE), &modes, &format!("\x1b[{number}u"));
        check_str(&press(key_code, S), &modes, &format!("\x1b[{number};2u"));
    }
    // F13 is 57376 and F35 is 57398, consecutive.
    for n in 13..=35u8 {
        let number = 57376 + u32::from(n - 13);
        check_str(&press(f(n), NONE), &modes, &format!("\x1b[{number}u"));
    }
    check_str(&press(f(13), NONE), &modes, "\x1b[57376u");
    check_str(&press(f(35), NONE), &modes, "\x1b[57398u");
    check(&press(f(0), NONE), &modes, None);
    check(&press(f(36), NONE), &modes, None);
    // "KP_BEGIN: 1 E or 57427 ~": the first form.
    check_str(&press(named(NamedKey::KeypadBegin), NONE), &modes, "\x1b[E");
    check_str(&press(named(NamedKey::KeypadBegin), S), &modes, "\x1b[1;2E");
}

#[test]
fn keypad_keys_under_disambiguate() {
    // "Additionally, all non text keypad keys will be reported as separate keys with CSI u
    // encoding, using dedicated numbers from the table below." The keys that type a character
    // remain text until a modifier makes them escape codes. Application keypad mode has no
    // form in this protocol.
    let numbers = [
        (kp_digit(0), 57399, "0"),
        (kp_digit(1), 57400, "1"),
        (kp_digit(2), 57401, "2"),
        (kp_digit(3), 57402, "3"),
        (kp_digit(4), 57403, "4"),
        (kp_digit(5), 57404, "5"),
        (kp_digit(6), 57405, "6"),
        (kp_digit(7), 57406, "7"),
        (kp_digit(8), 57407, "8"),
        (kp_digit(9), 57408, "9"),
        (named(NamedKey::KeypadDecimal), 57409, "."),
        (named(NamedKey::KeypadDivide), 57410, "/"),
        (named(NamedKey::KeypadMultiply), 57411, "*"),
        (named(NamedKey::KeypadSubtract), 57412, "-"),
        (named(NamedKey::KeypadAdd), 57413, "+"),
        (named(NamedKey::KeypadEqual), 57415, "="),
        (named(NamedKey::KeypadSeparator), 57416, ","),
    ];
    let app_keypad = Modes { app_keypad: true, ..flags(DISAMBIGUATE) };
    for (key_code, number, text) in numbers {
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
}

#[test]
fn lock_keys_need_report_all_keys() {
    // "Report all keys as escape codes": "Additionally, with this mode, events for pressing
    // modifier keys are reported."
    let lock_keys = [named(NamedKey::CapsLock), named(NamedKey::NumLock)];
    for kitty_flags in [
        DISAMBIGUATE,
        DISAMBIGUATE | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS,
        REPORT_EVENT_TYPES,
    ] {
        for key_code in lock_keys {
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
    check_str(&release(press(ESCAPE, NONE)), &modes, "\x1b[27;1:3u");
    check_str(&repeat(press(ESCAPE, NONE)), &modes, "\x1b[27;1:2u");
    check_str(&release(press(UP, NONE)), &modes, "\x1b[1;1:3A");
    check_str(&repeat(press(UP, S)), &modes, "\x1b[1;2:2A");
    check_str(&release(press(f(5), NONE)), &modes, "\x1b[15;1:3~");
    check_str(&release(press(f(3), C)), &modes, "\x1b[13;5:3~");
    check_str(&release(press(named(NamedKey::KeypadEnter), NONE)), &modes, "\x1b[57414;1:3u");
    // "Key events that result in text are reported as plain UTF-8 text, so events are not
    // supported for them, unless the application requests key report mode."
    check_str(&repeat(ch('a', NONE).with_text("a")), &modes, "a");
    check(&release(ch('a', NONE).with_text("a")), &modes, None);
    check(&release(ch('a', S).with_text("A")), &modes, None);
    check(&release(press(SPACE, NONE)), &modes, None);
    // "The Enter, Tab and Backspace keys will not have release events unless Report all keys
    // is also set."
    for key_code in [ENTER, TAB, BACKSPACE] {
        check(&release(press(key_code, NONE)), &modes, None);
        check(&release(press(key_code, S)), &modes, None);
        let pressed = key(&press(key_code, NONE), &modes).unwrap();
        check(&repeat(press(key_code, NONE)), &modes, Some(&pressed));
    }
    check_str(&repeat(press(ENTER, S)), &modes, "\x1b[13;2:2u");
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
            press(UP, NONE),
            press(ESCAPE, NONE),
            press(ENTER, NONE),
            press(f(13), S),
            press(named(NamedKey::CapsLock), CAPS),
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
    let app_cursor = Modes { app_cursor: true, ..modes };
    check_str(&press(UP, NONE), &modes, "\x1b[A");
    check_str(&press(UP, NONE), &app_cursor, "\x1bOA");
    check_str(&repeat(press(UP, NONE)), &modes, "\x1b[1;1:2A");
    check_str(&release(press(UP, NONE)), &app_cursor, "\x1b[1;1:3A");
    check_str(&release(press(UP, S)), &modes, "\x1b[1;2:3A");
    check_str(&press(f(1), NONE), &modes, "\x1bOP");
    check_str(&release(press(f(1), NONE)), &modes, "\x1b[1;1:3P");
    check_str(&release(press(f(5), C)), &modes, "\x1b[15;5:3~");
    check_str(&release(press(DELETE, NONE)), &modes, "\x1b[3;1:3~");
    // Legacy modifiers have no lock bits.
    check_str(&release(press(UP, NUM)), &modes, "\x1b[1;1:3A");
    // Keys whose legacy form is plain bytes: press and repeat as before, no release.
    check(&ch('c', C), &modes, Some(b"\x03"));
    check(&repeat(ch('c', C)), &modes, Some(b"\x03"));
    check(&release(ch('c', C)), &modes, None);
    check(&press(ESCAPE, NONE), &modes, Some(b"\x1b"));
    check(&release(press(ESCAPE, NONE)), &modes, None);
    check(&release(press(ENTER, NONE)), &modes, None);
    check(&release(ch('a', NONE).with_text("a")), &modes, None);
    check(&release(press(f(30), NONE)), &modes, None);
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
    // Without the layout's shifted character a non-letter has no shifted alternate (the
    // contract carries none for Control combinations).
    check_str(&ch('=', C | S), &modes, "\x1b[61;6u");
    // "If the terminal wants to send only a base layout key but no shifted key, it must use an
    // empty sub-field for the shifted key, like this: CSI unicode-key-code::base-layout-key".
    // The example: Cyrillic `с` is `c` (99) in the standard layout. The base-layout key comes
    // from the physical key (USB HID usage 0x06 is the C key).
    let cyrillic = ch('с', C).with_physical(0x06);
    check_str(&cyrillic, &modes, "\x1b[1089::99;5u");
    check_str(&cyrillic.with_modifiers(C | S), &modes, "\x1b[1089:1057:99;6u");
    // A base-layout key equal to the key adds nothing.
    check_str(&ch('c', C).with_physical(0x06), &modes, "\x1b[99;5u");
    // Functional keys have no alternates.
    check_str(&press(ESCAPE, S), &modes, "\x1b[27;2u");
    check_str(&press(UP, S), &modes, "\x1b[1;2A");
}

/// C-2.2: the shifted alternate is the layout's own character with Shift where the client sent
/// it: also for a key that is no letter with Control held (which produces no text), and on a
/// layout where it is not the upper case (Turkish `i` gives `İ`).
#[test]
fn the_events_shifted_character_is_the_shifted_alternate() {
    let modes = flags(DISAMBIGUATE | REPORT_ALTERNATE_KEYS);
    let with_shifted =
        |event: KeyEvent, shifted: char| KeyEvent { shifted: Some(shifted), ..event };
    check_str(&with_shifted(ch('=', C | S), '+'), &modes, "\x1b[61:43;6u");
    check_str(&with_shifted(ch('2', C | S), '@'), &modes, "\x1b[50:64;6u");
    check_str(&with_shifted(ch('i', C | S), 'İ'), &modes, "\x1b[105:304;6u");
    // Only with Shift held, and only when it differs from the key.
    check_str(&with_shifted(ch('=', C), '+'), &modes, "\x1b[61;5u");
    check_str(&with_shifted(ch('=', C | S), '='), &modes, "\x1b[61;6u");
    // With the base-layout key: `CSI code:shifted:base`.
    let cyrillic = with_shifted(ch('с', C | S).with_physical(0x06), 'С');
    check_str(&cyrillic, &modes, "\x1b[1089:1057:99;6u");
    // Report-all-keys: a shifted text key gets the same alternate as from its text.
    let all = flags(REPORT_ALL_KEYS | REPORT_ALTERNATE_KEYS);
    check_str(&with_shifted(layout_key('2', '@', S), '@'), &all, "\x1b[50:64;2u");
    // The legacy encoding does not use it.
    let legacy = key(&ch('2', C | S), &flags(0));
    check(&with_shifted(ch('2', C | S), '@'), &flags(0), legacy.as_deref());
}

#[test]
fn alternate_keys_affect_only_events_that_are_already_escape_codes() {
    // "Report alternate keys": "only key events represented as escape codes due to the other
    // enhancements in effect will be affected by this enhancement."
    let alone = flags(REPORT_ALTERNATE_KEYS);
    check_str(&ch('a', S).with_text("A"), &alone, "A");
    check(&ch('a', C | S), &alone, Some(b"\x01"));
    check_str(&press(UP, S), &alone, "\x1b[1;2A");
    check(&press(ESCAPE, NONE), &alone, Some(b"\x1b"));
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
    check_str(&press(SPACE, NONE), &modes, "\x1b[32u");
    check_str(&ch('a', C), &modes, "\x1b[97;5u");
    // "Note that all keys are reported as escape codes, including Enter, Tab, Backspace etc."
    check_str(&press(ENTER, NONE), &modes, "\x1b[13u");
    check_str(&press(TAB, NONE), &modes, "\x1b[9u");
    check_str(&press(BACKSPACE, NONE), &modes, "\x1b[127u");
    check_str(&press(ESCAPE, NONE), &modes, "\x1b[27u");
    check_str(&press(TAB, S), &modes, "\x1b[9;2u");
    // "To get lock modifiers for all keys use the Report all keys enhancement."
    check_str(&ch('a', CAPS).with_text("A"), &modes, "\x1b[97;65u");
    check_str(&press(ENTER, NUM), &modes, "\x1b[13;129u");
    check_str(&ch('a', S | CAPS | NUM), &modes, "\x1b[97;194u");
}

#[test]
fn all_keys_report_lock_keys() {
    let modes = flags(REPORT_ALL_KEYS | REPORT_EVENT_TYPES);
    // "Functional key definitions": CAPS_LOCK 57358, NUM_LOCK 57360. Lock keys report the lock
    // state the caller supplies.
    check_str(&press(named(NamedKey::CapsLock), CAPS), &modes, "\x1b[57358;65u");
    check_str(&press(named(NamedKey::CapsLock), NONE), &modes, "\x1b[57358u");
    check_str(&press(named(NamedKey::NumLock), NUM), &modes, "\x1b[57360;129u");
    check_str(&release(press(named(NamedKey::NumLock), NUM)), &modes, "\x1b[57360;129:3u");
    check_str(&repeat(press(named(NamedKey::CapsLock), C)), &modes, "\x1b[57358;5:2u");
}

#[test]
fn all_keys_with_event_types() {
    let modes = flags(REPORT_ALL_KEYS | REPORT_EVENT_TYPES);
    check_str(&ch('a', NONE).with_text("a"), &modes, "\x1b[97u");
    check_str(&repeat(ch('a', NONE).with_text("a")), &modes, "\x1b[97;1:2u");
    check_str(&release(ch('a', NONE).with_text("a")), &modes, "\x1b[97;1:3u");
    check_str(&release(ch('w', S)), &modes, "\x1b[119;2:3u");
    // Enter, Tab, and Backspace have release events once all keys are reported.
    check_str(&release(press(ENTER, NONE)), &modes, "\x1b[13;1:3u");
    check_str(&release(press(TAB, NONE)), &modes, "\x1b[9;1:3u");
    check_str(&release(press(BACKSPACE, NONE)), &modes, "\x1b[127;1:3u");
    check_str(&release(press(SPACE, NONE)), &modes, "\x1b[32;1:3u");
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
    check_str(&press(SPACE, NONE), &modes, "\x1b[32;;32u");
    // "If multiple code points are present, they must be separated by colons."
    check_str(&ch('e', NONE).with_text("e\u{301}"), &modes, "\x1b[101;;101:769u");
    // Without text from the layout, the text is derived from the key.
    check_str(&ch('a', S), &modes, "\x1b[97;2;65u");
    // No text when Control or Alt is held, and "the associated text must not contain control
    // codes": Enter, Tab, Backspace, and Escape have none.
    check_str(&ch('a', C), &modes, "\x1b[97;5u");
    check_str(&ch('a', A), &modes, "\x1b[97;3u");
    check_str(&ch('c', C).with_text("\x03"), &modes, "\x1b[99;5u");
    check_str(&press(ENTER, NONE), &modes, "\x1b[13u");
    check_str(&press(TAB, NONE), &modes, "\x1b[9u");
    check_str(&press(ESCAPE, NONE), &modes, "\x1b[27u");
    check_str(&press(UP, NONE), &modes, "\x1b[A");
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
    let cyrillic = ch('с', S).with_text("С").with_physical(0x06);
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
            press(ENTER, NONE),
            press(UP, C),
            press(ESCAPE, NONE),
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
    let legacy = Modes { app_cursor: true, app_keypad: true, ..Modes::default() };
    for kitty_keyboard in [
        REPORT_ALTERNATE_KEYS,
        REPORT_TEXT,
        REPORT_ALTERNATE_KEYS | REPORT_TEXT,
        REPORT_EVENT_TYPES,
        0b0010_0000,
        0b1100_0000,
    ] {
        let modes = Modes { kitty_keyboard, ..legacy };
        for event in [
            ch('a', NONE).with_text("a"),
            ch('a', C),
            ch('a', A),
            ch('a', C | S),
            press(ESCAPE, NONE),
            press(UP, NONE),
            press(UP, C),
            press(f(1), NONE),
            press(f(3), S),
            press(TAB, S),
            press(BACKSPACE, C),
            press(kp_digit(4), NONE),
            press(named(NamedKey::KeypadEnter), NONE),
        ] {
            let expected = key(&event, &legacy);
            check(&event, &modes, expected.as_deref());
        }
    }
}

#[test]
fn kitty_takes_precedence_over_modify_other_keys() {
    let both = Modes { modify_other_keys: 2, ..flags(DISAMBIGUATE) };
    check_str(&ch('a', C), &both, "\x1b[97;5u");
    check_str(&press(TAB, S), &both, "\x1b[9;2u");
    // Flags that do not change key encoding leave modifyOtherKeys in charge.
    let events_only = Modes { modify_other_keys: 2, ..flags(REPORT_EVENT_TYPES) };
    check_str(&ch('a', C), &events_only, "\x1b[27;5;97~");
    check_str(&release(press(UP, NONE)), &events_only, "\x1b[1;1:3A");
    check(&release(ch('a', C)), &events_only, None);
}

#[test]
fn committed_text_is_a_key_event_without_a_key_when_all_keys_report_their_text() {
    // "Text as code points": "alt+a -> CSI 0 ; ; 229 u # The key is 0 as it is not a key".
    // Text an input method committed has no key.
    let mut out = Vec::new();
    assert!(encode_text("日本", &flags(REPORT_ALL_KEYS | REPORT_TEXT), &mut out));
    assert_eq!(out, b"\x1b[0;;26085:26412u");
    let mut out = Vec::new();
    assert!(encode_text("é", &flags(0b1_1111), &mut out));
    assert_eq!(out, b"\x1b[0;;233u");
    // Every other combination of flags leaves it plain text.
    for kitty_flags in [0, DISAMBIGUATE, REPORT_ALL_KEYS, DISAMBIGUATE | REPORT_TEXT, 0b0111] {
        let mut out = Vec::new();
        assert!(encode_text("é", &flags(kitty_flags), &mut out));
        assert_eq!(out, "é".as_bytes(), "flags {kitty_flags:#b}");
    }
    // Nothing is left of text that is only controls.
    let mut out = Vec::new();
    assert!(!encode_text("\u{7}", &flags(REPORT_ALL_KEYS | REPORT_TEXT), &mut out));
    assert!(out.is_empty());
}

#[test]
fn super_combinations_in_all_keys_mode() {
    let modes = flags(REPORT_ALL_KEYS | REPORT_TEXT);
    // Super held: the layout produced no text for the terminal, so none is reported.
    check_str(&ch('v', M).with_text("v"), &modes, "\x1b[118;9u");
    check_str(&press(ENTER, M), &modes, "\x1b[13;9u");
}
