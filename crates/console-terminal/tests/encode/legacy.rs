//! Legacy xterm encoding (no keyboard mode set), with application cursor and keypad modes.

use console_domain::input::{Key, KeyAction, Modifiers, NamedKey};
use console_terminal::Modes;

use crate::{
    A, BACKSPACE, C, CAPS, DELETE, END, ENTER, ESCAPE, EventExt, HOME, INSERT, LEFT, M, MENU, NONE,
    NUM, PAGE_DOWN, PAGE_UP, S, SPACE, TAB, UP, ch, check, check_str, f, from_bits, key, kp_digit,
    layout_key, named, press,
};

fn legacy() -> Modes {
    Modes::default()
}

fn app_cursor() -> Modes {
    Modes { app_cursor: true, ..Modes::default() }
}

fn app_keypad() -> Modes {
    Modes { app_keypad: true, ..Modes::default() }
}

/// All fifteen modifier combinations with their parameter (ctlseqs, "PC-Style Function Keys",
/// table "Code / Modifiers": 2 Shift, 3 Alt, 4 Shift+Alt, 5 Control, 6 Shift+Control,
/// 7 Alt+Control, 8 Shift+Alt+Control, 9 Meta, … 16 Meta+Ctrl+Alt+Shift).
fn modifier_parameters() -> Vec<(Modifiers, u32)> {
    (1..16u32).map(|bits| (from_bits(bits), bits + 1)).collect()
}

#[test]
fn modifier_parameter_table() {
    // ctlseqs, "PC-Style Function Keys": the documented codes, spelled out.
    let documented = [
        (S, 2),
        (A, 3),
        (S | A, 4),
        (C, 5),
        (S | C, 6),
        (A | C, 7),
        (S | A | C, 8),
        (M, 9),
        (M | S, 10),
        (M | A, 11),
        (M | A | S, 12),
        (M | C, 13),
        (M | C | S, 14),
        (M | C | A, 15),
        (M | C | A | S, 16),
    ];
    let generated = modifier_parameters();
    for (mods, code) in documented {
        assert!(generated.contains(&(mods, code)), "{mods:?} must have parameter {code}");
        check_str(&press(UP, mods), &legacy(), &format!("\x1b[1;{code}A"));
    }
    // The side of a modifier does not matter to the parameter.
    let right = Modifiers::CTRL_RIGHT | Modifiers::SHIFT_RIGHT;
    check_str(&press(UP, right), &legacy(), "\x1b[1;6A");
}

#[test]
fn printable_text_is_sent_as_utf8() {
    let modes = legacy();
    check_str(&ch('a', NONE).with_text("a"), &modes, "a");
    check_str(&ch('a', S).with_text("A"), &modes, "A");
    check_str(&layout_key('2', '@', S), &modes, "@");
    check_str(&ch('ß', NONE).with_text("ß"), &modes, "ß");
    check_str(&ch('ф', S).with_text("Ф"), &modes, "Ф");
    check_str(&ch('😀', NONE).with_text("😀"), &modes, "😀");
    // Text of several characters (a decomposed letter) is sent whole.
    check_str(&ch('e', NONE).with_text("e\u{301}"), &modes, "e\u{301}");
}

#[test]
fn text_is_derived_from_the_key_when_the_layout_gave_none() {
    let modes = legacy();
    check_str(&ch('a', NONE), &modes, "a");
    check_str(&ch('a', S), &modes, "A");
    check_str(&ch('é', S), &modes, "É");
    // Without text only letters change under Shift.
    check_str(&ch('2', S), &modes, "2");
    // Caps Lock flips the case of letters.
    check_str(&ch('a', CAPS), &modes, "A");
    check_str(&ch('a', S | CAPS), &modes, "a");
    check_str(&ch('1', CAPS), &modes, "1");
    // An upper-case `Char` is the same key as its lower-case form; `Char(' ')` is Space.
    check_str(&ch('A', NONE), &modes, "a");
    check_str(&ch(' ', NONE), &modes, " ");
    check(&ch(' ', C), &modes, Some(b"\0"));
}

#[test]
fn c0_keys_table() {
    // kitty, "Legacy functional keys", table "C0 controls". Columns: no modifiers, Ctrl, Alt,
    // Shift, Ctrl+Shift, Alt+Shift, Ctrl+Alt.
    let columns = [NONE, C, A, S, C | S, A | S, C | A];
    let rows: [(Key, [&[u8]; 7]); 5] = [
        (ENTER, [b"\r", b"\r", b"\x1b\r", b"\r", b"\r", b"\x1b\r", b"\x1b\r"]),
        (ESCAPE, [b"\x1b", b"\x1b", b"\x1b\x1b", b"\x1b", b"\x1b", b"\x1b\x1b", b"\x1b\x1b"]),
        (BACKSPACE, [b"\x7f", b"\x08", b"\x1b\x7f", b"\x7f", b"\x08", b"\x1b\x7f", b"\x1b\x08"]),
        (TAB, [b"\t", b"\t", b"\x1b\t", b"\x1b[Z", b"\x1b[Z", b"\x1b\x1b[Z", b"\x1b\t"]),
        (SPACE, [b" ", b"\0", b"\x1b ", b" ", b"\0", b"\x1b ", b"\x1b\0"]),
    ];
    for (key, expected) in rows {
        for (mods, bytes) in columns.into_iter().zip(expected) {
            check(&press(key, mods), &legacy(), Some(bytes));
        }
    }
}

#[test]
fn ctrl_letters_are_c0_controls() {
    // kitty, "Legacy ctrl mapping of ASCII keys": a is 1 … z is 26; modified-keys table, column
    // "Mode 0", rows XK_a … XK_z (`--c-` and `s-c-` give the same byte).
    for (index, letter) in ('a'..='z').enumerate() {
        let byte = [u8::try_from(index + 1).unwrap()];
        check(&ch(letter, C), &legacy(), Some(&byte));
        check(&ch(letter, C | S), &legacy(), Some(&byte));
    }
}

#[test]
fn ctrl_symbols() {
    let modes = legacy();
    // `@ [ \ ] ^` typed as on a US layout (modified-keys table, column "Mode 0", rows XK_2,
    // XK_bracketleft, XK_backslash, XK_bracketright, XK_6, with `s-c-` where the symbol needs
    // Shift; the digit keys map to the same bytes).
    check(&layout_key('2', '@', C | S), &modes, Some(b"\x00"));
    check(&ch('[', C), &modes, Some(b"\x1b"));
    check(&ch('\\', C), &modes, Some(b"\x1c"));
    check(&ch(']', C), &modes, Some(b"\x1d"));
    check(&layout_key('6', '^', C | S), &modes, Some(b"\x1e"));
    // The same symbols on layouts where they need no Shift.
    check(&ch('@', C), &modes, Some(b"\x00"));
    check(&ch('^', C), &modes, Some(b"\x1e"));
    check(&ch('_', C), &modes, Some(b"\x1f"));
    check(&ch('?', C), &modes, Some(b"\x7f"));

    // kitty, "Legacy ctrl mapping of ASCII keys", the non-letter entries: SPC 0, / 31, 0 48,
    // 1 49, 2 0, 3 27, 4 28, 5 29, 6 30, 7 31, 8 127, 9 57, ? 127, @ 0, [ 27, \ 28, ] 29,
    // ^ 30, _ 31, ~ 30.
    let table: [(char, u8); 19] = [
        ('/', 31),
        ('0', 48),
        ('1', 49),
        ('2', 0),
        ('3', 27),
        ('4', 28),
        ('5', 29),
        ('6', 30),
        ('7', 31),
        ('8', 127),
        ('9', 57),
        ('?', 127),
        ('@', 0),
        ('[', 27),
        ('\\', 28),
        (']', 29),
        ('^', 30),
        ('_', 31),
        ('~', 30),
    ];
    for (symbol, byte) in table {
        check(&ch(symbol, C), &modes, Some(&[byte]));
    }
    check(&press(SPACE, C), &modes, Some(&[0]));
    // "Any ASCII keys not in the table must be left untouched by ctrl"; kitty "Legacy text
    // keys" example row `;`: ctrl gives `;`.
    check_str(&ch(';', C), &modes, ";");
    check_str(&ch('=', C), &modes, "=");
    check_str(&ch(',', C), &modes, ",");
    // Text that is itself a control character is ignored, the mapping decides.
    check(&ch('c', C).with_text("\x03"), &modes, Some(b"\x03"));
}

#[test]
fn alt_sends_an_esc_prefix() {
    let modes = legacy();
    // kitty, "Legacy text keys", table "Example encodings": columns plain, shift, alt, ctrl,
    // shift+alt, alt+ctrl. (Its last column, ctrl+shift, is a `CSI u` code in kitty's own
    // legacy mode; here it follows xterm and equals the ctrl column.) Shift+Alt on the
    // non-letter rows needs the key's shifted character, which the contract does not carry.
    let columns = [NONE, S, A, C, S | A, A | C];
    /// A key without and with Shift, and the bytes of each column (`None`: not tested).
    type Row = (char, char, [Option<&'static [u8]>; 6]);
    let rows: [Row; 3] = [
        (
            'i',
            'I',
            [Some(b"i"), Some(b"I"), Some(b"\x1bi"), Some(b"\t"), Some(b"\x1bI"), Some(b"\x1b\t")],
        ),
        (
            '3',
            '#',
            [Some(b"3"), Some(b"#"), Some(b"\x1b3"), Some(b"\x1b"), None, Some(b"\x1b\x1b")],
        ),
        (';', ':', [Some(b";"), Some(b":"), Some(b"\x1b;"), Some(b";"), None, Some(b"\x1b;")]),
    ];
    for (base, shifted, expected) in rows {
        for (mods, bytes) in columns.into_iter().zip(expected) {
            if let Some(bytes) = bytes {
                check(&layout_key(base, shifted, mods), &modes, Some(bytes));
            }
        }
    }
    // ctlseqs, "Alt and Meta Keys": "prefix a key with the ESC character".
    check_str(&ch('a', A), &modes, "\x1ba");
    check_str(&ch('[', A), &modes, "\x1b[");
    check_str(&ch('ö', A), &modes, "\x1bö");
    // Alt is Meta: its text is never used (a client whose Option key composes reports AltGr).
    check_str(&ch('a', A).with_text("å"), &modes, "\x1ba");
    check_str(&ch('b', Modifiers::ALT_RIGHT), &modes, "\x1bb");
}

#[test]
fn cursor_keys_normal_and_application_mode() {
    // ctlseqs, "PC-Style Function Keys": cursor key and Home/End tables (Normal `CSI x`,
    // Application `SS3 x`).
    let keys =
        [(UP, 'A'), (crate::DOWN, 'B'), (crate::RIGHT, 'C'), (LEFT, 'D'), (HOME, 'H'), (END, 'F')];
    for (key, fin) in keys {
        check_str(&press(key, NONE), &legacy(), &format!("\x1b[{fin}"));
        check_str(&press(key, NONE), &app_cursor(), &format!("\x1bO{fin}"));
        // With a modifier the form is `CSI 1 ; m x` in both modes.
        for (mods, code) in modifier_parameters() {
            let expected = format!("\x1b[1;{code}{fin}");
            check_str(&press(key, mods), &legacy(), &expected);
            check_str(&press(key, mods), &app_cursor(), &expected);
        }
    }
}

#[test]
fn editing_keys() {
    // ctlseqs, "VT220-Style Function Keys", 6-key editing keypad (Insert 2, Delete 3,
    // PageUp 5, PageDown 6; "not affected by DECCKM"), with the PC-style modifier parameter.
    let keys = [(INSERT, 2), (DELETE, 3), (PAGE_UP, 5), (PAGE_DOWN, 6)];
    for (key, number) in keys {
        check_str(&press(key, NONE), &legacy(), &format!("\x1b[{number}~"));
        check_str(&press(key, NONE), &app_cursor(), &format!("\x1b[{number}~"));
        for (mods, code) in modifier_parameters() {
            check_str(&press(key, mods), &legacy(), &format!("\x1b[{number};{code}~"));
        }
    }
}

#[test]
fn function_keys() {
    let modes = legacy();
    // ctlseqs, "PC-Style Function Keys": F1 to F4 are `SS3 P/Q/R/S`; "the SS3 sent before F1
    // through F4 is altered to CSI when sending a function key modifier as a parameter".
    for (n, fin) in [(1, 'P'), (2, 'Q'), (3, 'R'), (4, 'S')] {
        check_str(&press(f(n), NONE), &modes, &format!("\x1bO{fin}"));
        check_str(&press(f(n), NONE), &app_cursor(), &format!("\x1bO{fin}"));
        for (mods, code) in modifier_parameters() {
            check_str(&press(f(n), mods), &modes, &format!("\x1b[1;{code}{fin}"));
        }
    }
    // F5 to F12 (same section) and F13 to F20 (ctlseqs, "VT220-Style Function Keys").
    let tilde = [
        (5, 15),
        (6, 17),
        (7, 18),
        (8, 19),
        (9, 20),
        (10, 21),
        (11, 23),
        (12, 24),
        (13, 25),
        (14, 26),
        (15, 28),
        (16, 29),
        (17, 31),
        (18, 32),
        (19, 33),
        (20, 34),
    ];
    for (n, number) in tilde {
        check_str(&press(f(n), NONE), &modes, &format!("\x1b[{number}~"));
        for (mods, code) in modifier_parameters() {
            check_str(&press(f(n), mods), &modes, &format!("\x1b[{number};{code}~"));
        }
    }
    // ctlseqs: "For example, shift-F5 would be sent as CSI 1 5 ; 2 ~".
    check_str(&press(f(5), S), &modes, "\x1b[15;2~");
    // xterm defines nothing beyond F20; out-of-range numbers are not keys.
    for n in (21..=35).chain([0, 36, 255]) {
        check(&press(f(n), NONE), &modes, None);
        check(&press(f(n), C), &modes, None);
    }
    // kitty, "Legacy functional keys": MENU is `CSI 29 ~`.
    check_str(&press(MENU, NONE), &modes, "\x1b[29~");
}

#[test]
fn keypad_numeric_mode() {
    let modes = legacy();
    // ctlseqs, "PC-Style Function Keys", keypad table, column "Numeric".
    for n in 0..=9u8 {
        check_str(&press(kp_digit(n), NONE), &modes, &n.to_string());
    }
    let chars = [
        (NamedKey::KeypadDecimal, "."),
        (NamedKey::KeypadDivide, "/"),
        (NamedKey::KeypadMultiply, "*"),
        (NamedKey::KeypadSubtract, "-"),
        (NamedKey::KeypadAdd, "+"),
        (NamedKey::KeypadEqual, "="),
        (NamedKey::KeypadSeparator, ","),
        (NamedKey::KeypadEnter, "\r"),
    ];
    for (keypad, expected) in chars {
        check_str(&press(named(keypad), NONE), &modes, expected);
    }
    // The layout's text wins (a decimal key that types a comma).
    check_str(&press(named(NamedKey::KeypadDecimal), NONE).with_text(","), &modes, ",");
}

#[test]
fn keypad_navigation_keys_equal_the_main_block_keys() {
    // kitty, "Legacy functional keys": "All keypad keys are reported as their equivalent
    // non-keypad keys"; ctlseqs keypad table (`5 (Begin)` is `CSI E`).
    let pairs = [
        (NamedKey::KeypadLeft, LEFT),
        (NamedKey::KeypadRight, crate::RIGHT),
        (NamedKey::KeypadUp, UP),
        (NamedKey::KeypadDown, crate::DOWN),
        (NamedKey::KeypadHome, HOME),
        (NamedKey::KeypadEnd, END),
        (NamedKey::KeypadPageUp, PAGE_UP),
        (NamedKey::KeypadPageDown, PAGE_DOWN),
        (NamedKey::KeypadInsert, INSERT),
        (NamedKey::KeypadDelete, DELETE),
    ];
    for modes in [legacy(), app_cursor(), app_keypad()] {
        for (keypad, main) in pairs {
            for mods in [NONE, S, C, A | C] {
                let expected = key(&press(main, mods), &modes).unwrap();
                check(&press(named(keypad), mods), &modes, Some(&expected));
            }
        }
    }
    let begin = named(NamedKey::KeypadBegin);
    check_str(&press(begin, NONE), &legacy(), "\x1b[E");
    check_str(&press(begin, NONE), &app_cursor(), "\x1bOE");
    check_str(&press(begin, S), &legacy(), "\x1b[1;2E");
}

#[test]
fn keypad_application_mode() {
    let modes = app_keypad();
    // ctlseqs, "VT220-Style Function Keys", application keypad table, column "Application".
    for n in 0..=9u8 {
        let fin = char::from(b'p' + n);
        check_str(&press(kp_digit(n), NONE), &modes, &format!("\x1bO{fin}"));
    }
    let finals = [
        (NamedKey::KeypadMultiply, 'j'),
        (NamedKey::KeypadAdd, 'k'),
        (NamedKey::KeypadSeparator, 'l'),
        (NamedKey::KeypadSubtract, 'm'),
        (NamedKey::KeypadDecimal, 'n'),
        (NamedKey::KeypadDivide, 'o'),
        (NamedKey::KeypadEnter, 'M'),
        (NamedKey::KeypadEqual, 'X'),
    ];
    for (keypad, fin) in finals {
        check_str(&press(named(keypad), NONE), &modes, &format!("\x1bO{fin}"));
    }
    // ctlseqs, "PC-Style Function Keys": "Use the NumLock key to override the application
    // mode."
    check_str(&press(kp_digit(7), NUM), &modes, "7");
    check_str(&press(named(NamedKey::KeypadAdd), NUM), &modes, "+");
    check_str(&press(named(NamedKey::KeypadEnter), NUM), &modes, "\r");
    // A modified keypad key is the equivalent main-block key.
    check_str(&press(named(NamedKey::KeypadAdd), A), &modes, "\x1b+");
    check_str(&press(named(NamedKey::KeypadEnter), A), &modes, "\x1b\r");
    // The main-block keys are not affected by DECKPAM.
    check_str(&ch('7', NONE), &modes, "7");
    check_str(&press(ENTER, NONE), &modes, "\r");
}

#[test]
fn super_has_no_legacy_encoding_for_text_keys() {
    let modes = legacy();
    for event in [
        ch('v', M),
        ch('v', M | S),
        ch('v', M | C),
        press(SPACE, M),
        press(ENTER, M),
        press(TAB, M),
        press(BACKSPACE, M),
        press(ESCAPE, M),
        press(kp_digit(1), M),
    ] {
        check(&event, &modes, None);
    }
    // Cursor, editing, and function keys carry it in the modifier parameter (9 = Meta).
    check_str(&press(LEFT, M), &modes, "\x1b[1;9D");
    check_str(&press(DELETE, Modifiers::SUPER_RIGHT), &modes, "\x1b[3;9~");
}

#[test]
fn keys_without_a_legacy_encoding_send_nothing() {
    let modes = legacy();
    for key in [
        named(NamedKey::CapsLock),
        named(NamedKey::ScrollLock),
        named(NamedKey::NumLock),
        named(NamedKey::PrintScreen),
        named(NamedKey::Pause),
        Key::Char('\u{3}'),
        Key::Char('\u{9b}'),
    ] {
        check(&press(key, NONE), &modes, None);
        check(&press(key, C), &modes, None);
    }
}

#[test]
fn repeat_is_a_press_and_release_is_silent() {
    for modes in [legacy(), app_cursor(), app_keypad()] {
        for event in [
            ch('a', NONE).with_text("a"),
            ch('c', C),
            press(UP, S),
            press(f(5), NONE),
            press(ENTER, NONE),
            press(kp_digit(3), NONE),
        ] {
            let pressed = key(&event, &modes).unwrap();
            check(&event.clone().with_kind(KeyAction::Repeat), &modes, Some(&pressed));
            check(&event.clone().with_kind(KeyAction::Release), &modes, None);
        }
    }
}

#[test]
fn output_is_appended_to_existing_bytes() {
    let mut out = b"abc".to_vec();
    assert!(console_terminal::input::encode_key(&press(UP, NONE), &legacy(), &mut out));
    assert_eq!(out, b"abc\x1b[A");
    let caps = press(named(NamedKey::CapsLock), NONE);
    assert!(!console_terminal::input::encode_key(&caps, &legacy(), &mut out));
    assert_eq!(out, b"abc\x1b[A");
}

#[test]
fn alt_named_keys_keep_alt() {
    // Keys that produce no text keep Alt whatever the side (the v1 Option tests, without the
    // per-side setting, which belongs to the client).
    let modes = legacy();
    for alt in [A, Modifiers::ALT_RIGHT, A | Modifiers::ALT_RIGHT] {
        check_str(&press(LEFT, alt), &modes, "\x1b[1;3D");
        check_str(&press(DELETE, alt), &modes, "\x1b[3;3~");
        check_str(&press(f(1), alt), &modes, "\x1b[1;3P");
        check_str(&press(ENTER, alt), &modes, "\x1b\r");
        check_str(&press(BACKSPACE, alt), &modes, "\x1b\x7f");
        check_str(&press(named(NamedKey::KeypadUp), alt), &modes, "\x1b[1;3A");
    }
}
