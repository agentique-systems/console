//! Test group 4: ConPTY win32-input-mode records.
//!
//! The example sequences are the ones in the win32-input-mode specification, section
//! "`win32-input-mode` sequences", subsection "Example" (`^[[17;29;0;1;8;1_` …). The control-key
//! state values in the encoded examples are the ones the specification's sequences carry.

use console_input::kitty_flags::{DISAMBIGUATE, REPORT_ALL_KEYS};
use console_input::win32_state::{
    CAPSLOCK_ON, ENHANCED_KEY, LEFT_ALT_PRESSED, LEFT_CTRL_PRESSED, NUMLOCK_ON, RIGHT_ALT_PRESSED,
    RIGHT_CTRL_PRESSED, SCROLLLOCK_ON, SHIFT_PRESSED,
};
use console_input::{Key, KeyEvent, KeyEventKind, ModifierKey, TerminalModes, Win32Key};

use crate::{A, C, NONE, S, ch, check, check_str, press};

fn win32_mode() -> TerminalModes {
    TerminalModes { win32_input: true, ..TerminalModes::default() }
}

fn record(vk: u16, sc: u16, uc: u16, cs: u32) -> Win32Key {
    Win32Key {
        virtual_key: vk,
        scan_code: sc,
        unicode_char: uc,
        control_key_state: cs,
        repeat_count: 1,
    }
}

fn down(event: KeyEvent, win32: Win32Key) -> KeyEvent {
    event.with_win32(win32)
}

fn up(event: KeyEvent, win32: Win32Key) -> KeyEvent {
    event.with_win32(win32).with_kind(KeyEventKind::Release)
}

#[test]
fn control_key_state_flags() {
    // Microsoft Learn, "KEY_EVENT_RECORD structure", member dwControlKeyState.
    assert_eq!(RIGHT_ALT_PRESSED, 0x0001);
    assert_eq!(LEFT_ALT_PRESSED, 0x0002);
    assert_eq!(RIGHT_CTRL_PRESSED, 0x0004);
    assert_eq!(LEFT_CTRL_PRESSED, 0x0008);
    assert_eq!(SHIFT_PRESSED, 0x0010);
    assert_eq!(NUMLOCK_ON, 0x0020);
    assert_eq!(SCROLLLOCK_ON, 0x0040);
    assert_eq!(CAPSLOCK_ON, 0x0080);
    assert_eq!(ENHANCED_KEY, 0x0100);
}

#[test]
fn spec_example_ctrl_f1() {
    // "When the user presses Ctrl+F1 in the console, the console actually send 4 input
    // records": Ctrl down, F1 down, F1 up, Ctrl up.
    let modes = win32_mode();
    let ctrl_key = Key::Modifier(ModifierKey::LeftControl);
    check_str(
        &down(press(ctrl_key, C), record(0x11, 0x1d, 0, LEFT_CTRL_PRESSED)),
        &modes,
        "\x1b[17;29;0;1;8;1_",
    );
    check_str(
        &down(press(Key::F(1), C), record(0x70, 0x3b, 0, LEFT_CTRL_PRESSED)),
        &modes,
        "\x1b[112;59;0;1;8;1_",
    );
    check_str(
        &up(press(Key::F(1), C), record(0x70, 0x3b, 0, LEFT_CTRL_PRESSED)),
        &modes,
        "\x1b[112;59;0;0;8;1_",
    );
    check_str(&up(press(ctrl_key, NONE), record(0x11, 0x1d, 0, 0)), &modes, "\x1b[17;29;0;0;0;1_");
}

#[test]
fn spec_example_ctrl_alt_a() {
    // "Similarly, for a keypress like Ctrl+Alt+A, which is 6 key events".
    let modes = win32_mode();
    let ctrl_alt = LEFT_CTRL_PRESSED | LEFT_ALT_PRESSED;
    assert_eq!(ctrl_alt, 10);
    let alt_key = Key::Modifier(ModifierKey::LeftAlt);
    check_str(
        &down(press(alt_key, C | A), record(0x12, 0x38, 0, ctrl_alt)),
        &modes,
        "\x1b[18;56;0;1;10;1_",
    );
    // A real Control+Alt combination is a record with both modifiers, not text.
    check_str(
        &down(ch('a', C | A), record(0x41, 0x1e, 0, ctrl_alt)),
        &modes,
        "\x1b[65;30;0;1;10;1_",
    );
    check_str(&up(ch('a', C | A), record(0x41, 0x1e, 0, ctrl_alt)), &modes, "\x1b[65;30;0;0;10;1_");
    check_str(
        &up(press(alt_key, C), record(0x12, 0x38, 0, LEFT_CTRL_PRESSED)),
        &modes,
        "\x1b[18;56;0;0;8;1_",
    );
}

#[test]
fn spec_example_shift_a() {
    // "Or, for something simple like A (which is 4 key events)": Shift down, A down with
    // character 65, Shift up, A up with character 97.
    let modes = win32_mode();
    let shift_key = Key::Modifier(ModifierKey::LeftShift);
    check_str(
        &down(press(shift_key, S), record(0x10, 0x2a, 0, SHIFT_PRESSED)),
        &modes,
        "\x1b[16;42;0;1;16;1_",
    );
    check_str(
        &down(ch('a', S).with_text("A"), record(0x41, 0x1e, 65, SHIFT_PRESSED)),
        &modes,
        "\x1b[65;30;65;1;16;1_",
    );
    check_str(&up(press(shift_key, NONE), record(0x10, 0x2a, 0, 0)), &modes, "\x1b[16;42;0;0;0;1_");
    check_str(&up(ch('a', NONE), record(0x41, 0x1e, 97, 0)), &modes, "\x1b[65;30;97;0;0;1_");
    // "Or even easier, just a": `^[[65;30;97;1_` and `^[[65;30;97_` with the defaults written.
    check_str(
        &down(ch('a', NONE).with_text("a"), record(0x41, 0x1e, 97, 0)),
        &modes,
        "\x1b[65;30;97;1;0;1_",
    );
}

#[test]
fn ctrl_c_and_ctrl_break_records() {
    let modes = win32_mode();
    // Ctrl+C: virtual key 'C' (0x43), scan code 0x2e, character 0x03. ConPTY raises
    // CTRL_C_EVENT from this record in processed-input mode (research note R4).
    let ctrl_c = record(0x43, 0x2e, 0x03, LEFT_CTRL_PRESSED);
    check_str(&down(ch('c', C), ctrl_c), &modes, "\x1b[67;46;3;1;8;1_");
    check_str(&up(ch('c', C), ctrl_c), &modes, "\x1b[67;46;3;0;8;1_");
    // Ctrl+Break: VK_CANCEL (0x03), scan code 0x46, an enhanced key. Plain VT input cannot
    // express it; the record can.
    let ctrl_break = record(0x03, 0x46, 0, LEFT_CTRL_PRESSED | ENHANCED_KEY);
    check_str(&down(press(Key::Pause, C), ctrl_break), &modes, "\x1b[3;70;0;1;264;1_");
    check_str(&up(press(Key::Pause, C), ctrl_break), &modes, "\x1b[3;70;0;0;264;1_");
}

#[test]
fn repeat_count_and_state_are_passed_through() {
    let modes = win32_mode();
    // "Rc: the value of wRepeatCount - any number."
    let mut held = record(0x41, 0x1e, 97, 0);
    held.repeat_count = 5;
    let event = down(ch('a', NONE), held).with_kind(KeyEventKind::Repeat);
    check_str(&event, &modes, "\x1b[65;30;97;1;0;5_");
    // A repeat count of 0 is not a valid record; it is sent as 1.
    held.repeat_count = 0;
    check_str(&down(ch('a', NONE), held), &modes, "\x1b[65;30;97;1;0;1_");
    // "If I had the NumLock key instead pressed, all the KeyState parameters would have bits
    // 0x20 set. To get these keys with a NumLock, add 32 to the value."
    let with_num_lock = record(0x70, 0x3b, 0, LEFT_CTRL_PRESSED | NUMLOCK_ON);
    check_str(&down(press(Key::F(1), C), with_num_lock), &modes, "\x1b[112;59;0;1;40;1_");
    // Every state bit and the full 16-bit range of each field survive.
    let all = RIGHT_ALT_PRESSED
        | LEFT_ALT_PRESSED
        | RIGHT_CTRL_PRESSED
        | LEFT_CTRL_PRESSED
        | SHIFT_PRESSED
        | NUMLOCK_ON
        | SCROLLLOCK_ON
        | CAPSLOCK_ON
        | ENHANCED_KEY;
    let extreme = Win32Key {
        virtual_key: u16::MAX,
        scan_code: u16::MAX,
        unicode_char: 0xd83d,
        control_key_state: all,
        repeat_count: u16::MAX,
    };
    check_str(&down(press(Key::Up, NONE), extreme), &modes, "\x1b[65535;65535;55357;1;511;65535_");
    // The default record has a repeat count of 1.
    assert_eq!(Win32Key::default().repeat_count, 1);
}

#[test]
fn the_record_wins_over_every_other_keyboard_mode() {
    let record_a = record(0x41, 0x1e, 0x01, LEFT_CTRL_PRESSED);
    let expected = "\x1b[65;30;1;1;8;1_";
    for modes in [
        TerminalModes { kitty_flags: DISAMBIGUATE, ..win32_mode() },
        TerminalModes { kitty_flags: REPORT_ALL_KEYS, ..win32_mode() },
        TerminalModes { modify_other_keys: 2, ..win32_mode() },
        TerminalModes { app_cursor: true, app_keypad: true, ..win32_mode() },
    ] {
        check_str(&down(ch('a', C), record_a), &modes, expected);
    }
    // Cursor keys are records too, whatever DECCKM says.
    let up_arrow = record(0x26, 0x48, 0, ENHANCED_KEY);
    let app_cursor = TerminalModes { app_cursor: true, ..win32_mode() };
    check_str(&down(press(Key::Up, NONE), up_arrow), &app_cursor, "\x1b[38;72;0;1;256;1_");
}

#[test]
fn an_event_without_win32_data_falls_through_to_the_next_mode() {
    // Legacy.
    check(&ch('c', C), &win32_mode(), Some(b"\x03"));
    check_str(&press(Key::Up, NONE), &win32_mode(), "\x1b[A");
    check(&ch('c', C).with_kind(KeyEventKind::Release), &win32_mode(), None);
    // Kitty.
    let kitty = TerminalModes { kitty_flags: DISAMBIGUATE, ..win32_mode() };
    check_str(&ch('c', C), &kitty, "\x1b[99;5u");
    // modifyOtherKeys.
    let mok = TerminalModes { modify_other_keys: 2, ..win32_mode() };
    check_str(&ch('c', C), &mok, "\x1b[27;5;99~");
}

#[test]
fn win32_data_is_ignored_when_the_mode_is_off() {
    let record_c = record(0x43, 0x2e, 0x03, LEFT_CTRL_PRESSED);
    check(&down(ch('c', C), record_c), &TerminalModes::default(), Some(b"\x03"));
    check(&up(ch('c', C), record_c), &TerminalModes::default(), None);
}
