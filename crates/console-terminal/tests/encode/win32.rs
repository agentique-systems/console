//! ConPTY win32-input-mode records (ADR-105).
//!
//! The example sequences are the ones in the win32-input-mode specification, section
//! "`win32-input-mode` sequences", subsection "Example" (`^[[17;29;0;1;8;1_` …); the expected
//! records of the E1 `input-keys` table are those the fidelity suite sent as a terminal would
//! (`crates/console-pty/tests/fidelity/input.rs`). Control-key state flags: Microsoft Learn,
//! "KEY_EVENT_RECORD structure" (right Alt 0x1, left Alt 0x2, right Control 0x4, left Control
//! 0x8, Shift 0x10, Num Lock 0x20, Caps Lock 0x80, enhanced key 0x100).

use console_domain::input::{KeyEvent, Modifiers, NamedKey};
use console_terminal::Modes;
use console_terminal::input::kitty_flags::{DISAMBIGUATE, REPORT_ALL_KEYS, REPORT_EVENT_TYPES};

use crate::{
    A, ALTGR, BACKSPACE, C, CAPS, DELETE, ENTER, ESCAPE, EventExt, M, NONE, NUM, S, SPACE, TAB, UP,
    ch, check, check_str, f, kp_digit, named, press, release, repeat,
};

fn win32_mode() -> Modes {
    Modes { win32_input: true, ..Modes::default() }
}

#[test]
fn spec_example_ctrl_f1() {
    // "When the user presses Ctrl+F1 in the console, the console actually send 4 input
    // records": Ctrl down, F1 down, F1 up, Ctrl up. Modifier keys are not keys of the
    // contract; the F1 records carry Control in their state.
    let modes = win32_mode();
    check_str(&press(f(1), C), &modes, "\x1b[112;59;0;1;8;1_");
    check_str(&release(press(f(1), C)), &modes, "\x1b[112;59;0;0;8;1_");
}

#[test]
fn spec_example_ctrl_alt_a() {
    // "Similarly, for a keypress like Ctrl+Alt+A, which is 6 key events": the A records.
    let modes = win32_mode();
    check_str(&ch('a', C | A), &modes, "\x1b[65;30;0;1;10;1_");
    check_str(&release(ch('a', C | A)), &modes, "\x1b[65;30;0;0;10;1_");
}

#[test]
fn spec_example_shift_a() {
    // "Or, for something simple like A (which is 4 key events)": A down with character 65,
    // and, Shift released first, A up with character 97.
    let modes = win32_mode();
    check_str(&ch('a', S).with_text("A"), &modes, "\x1b[65;30;65;1;16;1_");
    check_str(&release(ch('a', NONE)), &modes, "\x1b[65;30;97;0;0;1_");
    // "Or even easier, just a": `^[[65;30;97;1_` and `^[[65;30;97_` with the defaults written.
    check_str(&ch('a', NONE).with_text("a"), &modes, "\x1b[65;30;97;1;0;1_");
    check_str(&release(ch('a', NONE).with_text("a")), &modes, "\x1b[65;30;97;0;0;1_");
}

#[test]
fn ctrl_c_and_ctrl_break_records() {
    let modes = win32_mode();
    // Ctrl+C: virtual key 'C' (0x43), scan code 0x2e, character 0x03. ConPTY raises
    // CTRL_C_EVENT from this record in processed-input mode.
    check_str(&ch('c', C), &modes, "\x1b[67;46;3;1;8;1_");
    check_str(&release(ch('c', C)), &modes, "\x1b[67;46;3;0;8;1_");
    // Ctrl+Break: VK_CANCEL (0x03), scan code 0x46, an enhanced key. Plain VT input cannot
    // express it; the record can.
    let pause = named(NamedKey::Pause);
    check_str(&press(pause, C), &modes, "\x1b[3;70;0;1;264;1_");
    check_str(&release(press(pause, C)), &modes, "\x1b[3;70;0;0;264;1_");
    check_str(&press(pause, NONE), &modes, "\x1b[19;69;0;1;0;1_");
}

/// Every key of the E1 `input-keys` table (docs/progress/spikes/E1.md §5) whose record the
/// fidelity suite sent: the key down; the up record is the same with `Kd` 0.
#[test]
fn the_e1_input_keys_records() {
    let modes = win32_mode();
    let cases = [
        ("a", ch('a', NONE).with_text("a").with_physical(0x04), "65;30;97;1;0"),
        ("Shift+a", ch('a', S).with_text("A").with_physical(0x04), "65;30;65;1;16"),
        ("Enter", press(ENTER, NONE), "13;28;13;1;0"),
        ("Esc", press(ESCAPE, NONE), "27;1;27;1;0"),
        ("Backspace", press(BACKSPACE, NONE), "8;14;8;1;0"),
        ("Tab", press(TAB, NONE), "9;15;9;1;0"),
        ("Shift+Tab", press(TAB, S), "9;15;9;1;16"),
        ("Up", press(UP, NONE), "38;72;0;1;256"),
        ("Ctrl+Up", press(UP, C), "38;72;0;1;264"),
        ("F1", press(f(1), NONE), "112;59;0;1;0"),
        ("F5", press(f(5), NONE), "116;63;0;1;0"),
        ("Delete", press(DELETE, NONE), "46;83;0;1;256"),
        ("Ctrl+Space", press(SPACE, C), "32;57;32;1;8"),
        ("Alt+a", ch('a', A).with_physical(0x04), "65;30;97;1;2"),
        ("Ctrl+a", ch('a', C).with_physical(0x04), "65;30;1;1;8"),
        ("é (French layout)", ch('é', NONE).with_text("é").with_physical(0x1F), "50;3;233;1;0"),
    ];
    for (name, event, fields) in cases {
        let down = format!("\x1b[{fields};1_");
        let encoded = crate::key(&event, &modes).map(|bytes| String::from_utf8(bytes).unwrap());
        assert_eq!(encoded, Some(down), "{name}");
        // The key-up record: `Kd`, the fourth field, is 0.
        let mut up: Vec<&str> = fields.split(';').collect();
        up[3] = "0";
        check_str(&release(event), &modes, &format!("\x1b[{};1_", up.join(";")));
    }
    // AltGr+q (German @): the six records E1 sent, left Control and right Alt (enhanced)
    // around the key, which carries both in its state.
    let altgr_q = ch('q', ALTGR).with_text("@").with_physical(0x14);
    check_str(&altgr_q, &modes, "\x1b[17;29;0;1;8;1_\x1b[18;56;0;1;265;1_\x1b[81;16;64;1;9;1_");
    check_str(
        &release(altgr_q.clone()),
        &modes,
        "\x1b[81;16;64;0;9;1_\x1b[18;56;0;0;0;1_\x1b[17;29;0;0;0;1_",
    );
    // A repeat is the key alone.
    check_str(&repeat(altgr_q), &modes, "\x1b[81;16;64;1;9;1_");
}

/// C-2.2: a character key's virtual key is the client's layout's own where the client sent it
/// (German `ö` is `VK_OEM_3`, 0xC0, on the key where the US layout has `;`, `VK_OEM_1`); the
/// scan code still comes from the physical key.
#[test]
fn the_events_windows_virtual_key_is_the_records() {
    let modes = win32_mode();
    let o_umlaut = ch('ö', NONE).with_text("ö").with_physical(0x33);
    check_str(&o_umlaut, &modes, "\x1b[186;39;246;1;0;1_");
    let german = KeyEvent { windows_vk: Some(0xC0), ..o_umlaut };
    check_str(&german, &modes, "\x1b[192;39;246;1;0;1_");
    check_str(&release(german), &modes, "\x1b[192;39;246;0;0;1_");
    // A named key keeps its fixed code.
    let enter = KeyEvent { windows_vk: Some(0xC0), ..press(ENTER, NONE) };
    check_str(&enter, &modes, "\x1b[13;28;13;1;0;1_");
}

#[test]
fn virtual_keys_and_scan_codes_follow_the_physical_key() {
    let modes = win32_mode();
    // A letter keeps its own virtual key on any layout (AZERTY: the A key sits where QWERTY
    // has Q, scan code 0x10).
    check_str(&ch('a', NONE).with_text("a").with_physical(0x14), &modes, "\x1b[65;16;97;1;0;1_");
    // Cyrillic: the virtual key of the US key at that position.
    check_str(&ch('ф', NONE).with_text("ф").with_physical(0x04), &modes, "\x1b[65;30;1092;1;0;1_");
    // Punctuation: the US layout's OEM code for the position (German `ü` is on US `[`).
    check_str(&ch('ü', NONE).with_text("ü").with_physical(0x2F), &modes, "\x1b[219;26;252;1;0;1_");
    // Without a physical key, a US character's key; anything else has neither code.
    check_str(&ch(';', NONE).with_text(";"), &modes, "\x1b[186;39;59;1;0;1_");
    check_str(&ch('ñ', NONE).with_text("ñ"), &modes, "\x1b[0;0;241;1;0;1_");
    // Keypad keys: digits with Num Lock, navigation without (not enhanced), and the enhanced
    // keypad Enter and divide.
    check_str(&press(kp_digit(7), NUM).with_text("7"), &modes, "\x1b[103;71;55;1;32;1_");
    check_str(&press(named(NamedKey::KeypadHome), NONE), &modes, "\x1b[36;71;0;1;0;1_");
    check_str(&press(named(NamedKey::KeypadEnter), NONE), &modes, "\x1b[13;28;13;1;256;1_");
    check_str(&press(named(NamedKey::KeypadDivide), NONE), &modes, "\x1b[111;53;47;1;256;1_");
    check_str(&press(named(NamedKey::KeypadBegin), NONE), &modes, "\x1b[12;76;0;1;0;1_");
    // Function keys up to F24 have virtual keys.
    check_str(&press(f(12), NONE), &modes, "\x1b[123;88;0;1;0;1_");
    check_str(&press(f(24), S), &modes, "\x1b[135;118;0;1;16;1_");
}

#[test]
fn control_key_state_has_the_sides_and_the_locks() {
    let modes = win32_mode();
    let cases = [
        (Modifiers::CTRL_LEFT, 0x08),
        (Modifiers::CTRL_RIGHT, 0x04),
        (Modifiers::ALT_LEFT, 0x02),
        (Modifiers::ALT_RIGHT, 0x01),
        (Modifiers::SHIFT_LEFT, 0x10),
        (Modifiers::SHIFT_RIGHT, 0x10),
        (Modifiers::SHIFT_LEFT | Modifiers::SHIFT_RIGHT, 0x10),
        (NUM, 0x20),
        (CAPS, 0x80),
        (Modifiers::CTRL_RIGHT | Modifiers::ALT_LEFT | NUM | CAPS, 0xA6),
    ];
    for (mods, state) in cases {
        let enhanced = state | 0x100;
        check_str(&press(DELETE, mods), &modes, &format!("\x1b[46;83;0;1;{enhanced};1_"));
        check_str(&press(f(5), mods), &modes, &format!("\x1b[116;63;0;1;{state};1_"));
    }
    // "If I had the NumLock key instead pressed, all the KeyState parameters would have bits
    // 0x20 set. To get these keys with a NumLock, add 32 to the value."
    check_str(&press(f(1), C | NUM), &modes, "\x1b[112;59;0;1;40;1_");
}

#[test]
fn control_characters_follow_windows() {
    let modes = win32_mode();
    // Control turns letters and `[ \ ]` into C0 controls; Space stays a space; Enter is LF and
    // Backspace DEL; other keys have no character.
    for (event, unit) in [
        (ch('z', C), 26),
        (ch('z', C | S), 26),
        (ch('[', C), 27),
        (ch('\\', C), 28),
        (ch(']', C), 29),
        (ch('2', C), 0),
        (ch(';', C), 0),
        (press(ENTER, C), 10),
        (press(BACKSPACE, C), 127),
        (press(TAB, C), 0),
    ] {
        let text = String::from_utf8(crate::key(&event, &modes).unwrap()).unwrap();
        let fields: Vec<&str> = text[2..text.len() - 1].split(';').collect();
        assert_eq!(fields[2], unit.to_string(), "{event:?}");
    }
}

#[test]
fn repeats_are_key_downs() {
    let modes = win32_mode();
    // Every auto-repeat is a record of its own with a repeat count of 1.
    check_str(&repeat(ch('a', NONE).with_text("a")), &modes, "\x1b[65;30;97;1;0;1_");
    check_str(&repeat(press(UP, S)), &modes, "\x1b[38;72;0;1;272;1_");
}

#[test]
fn records_win_over_the_other_keyboard_modes_but_not_over_pushed_kitty_flags() {
    let expected = "\x1b[65;30;1;1;8;1_";
    for modes in [
        Modes { modify_other_keys: 2, ..win32_mode() },
        Modes { app_cursor: true, app_keypad: true, ..win32_mode() },
        Modes { kitty_keyboard: REPORT_EVENT_TYPES, ..win32_mode() },
    ] {
        check_str(&ch('a', C), &modes, expected);
    }
    // Cursor keys are records too, whatever DECCKM says: the console host encodes them for
    // the program's mode.
    let app_cursor = Modes { app_cursor: true, ..win32_mode() };
    check_str(&press(UP, NONE), &app_cursor, "\x1b[38;72;0;1;256;1_");
    // ADR-105: once a program pushed kitty flags, kitty-encoded keys are plain bytes.
    check_str(&ch('a', C), &Modes { kitty_keyboard: DISAMBIGUATE, ..win32_mode() }, "\x1b[97;5u");
    check_str(
        &ch('a', C),
        &Modes { kitty_keyboard: REPORT_ALL_KEYS, ..win32_mode() },
        "\x1b[97;5u",
    );
    check_str(
        &ch('a', NONE).with_text("a"),
        &Modes { kitty_keyboard: DISAMBIGUATE, ..win32_mode() },
        "a",
    );
}

#[test]
fn keys_a_record_cannot_describe_fall_through() {
    let modes = win32_mode();
    // Super has no flag in `dwControlKeyState`: the legacy encoding decides.
    check(&ch('v', M), &modes, None);
    check_str(&press(UP, M), &modes, "\x1b[1;9A");
    // No virtual key: F25 to F35 (nothing outside kitty), and keys of no known position
    // without a character are the same.
    check(&press(f(25), NONE), &modes, None);
    // Text of several UTF-16 units is sent as text, and its release is silent.
    check_str(&ch('😀', NONE).with_text("😀"), &modes, "😀");
    check(&release(ch('😀', NONE).with_text("😀")), &modes, None);
    check_str(&ch('e', NONE).with_text("e\u{301}"), &modes, "e\u{301}");
}

#[test]
fn records_are_ignored_when_the_mode_is_off() {
    check(&ch('c', C), &Modes::default(), Some(b"\x03"));
    check(&release(ch('c', C)), &Modes::default(), None);
    check_str(&press(UP, NONE), &Modes::default(), "\x1b[A");
}
