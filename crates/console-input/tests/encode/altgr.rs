//! Test group 5: AltGr (spec §7.4 "Windows": "AltGr is treated as a character-producing
//! modifier, not as Ctrl+Alt"; spec §14.2 "AltGr layouts (e.g., German, Polish, Swedish)").

use console_input::kitty_flags::{
    DISAMBIGUATE, REPORT_ALL_KEYS, REPORT_ALTERNATE_KEYS, REPORT_EVENT_TYPES, REPORT_TEXT,
};
use console_input::win32_state::{LEFT_CTRL_PRESSED, RIGHT_ALT_PRESSED};
use console_input::{KeyEvent, KeyEventKind, Modifiers, TerminalModes, Win32Key};

use crate::{A, C, NONE, S, ch, check, check_str};

/// An AltGr key press as Windows reports it: Control+Alt held, the layout's text attached.
fn alt_gr(base: char, text: &str, extra: Modifiers) -> KeyEvent {
    let mut event = ch(base, C | A | extra).with_text(text);
    event.alt_gr = true;
    event
}

fn win32_record(event: KeyEvent, vk: u16, sc: u16) -> KeyEvent {
    let unicode_char = event.text.as_deref().and_then(|t| t.encode_utf16().next()).unwrap_or(0);
    event.with_win32(Win32Key {
        virtual_key: vk,
        scan_code: sc,
        unicode_char,
        control_key_state: LEFT_CTRL_PRESSED | RIGHT_ALT_PRESSED,
        repeat_count: 1,
    })
}

/// German `@` (AltGr+Q), Polish `ą` (AltGr+A), and `€` (AltGr+E), with virtual key and scan
/// code for the win32 cases.
fn samples() -> [(char, &'static str, u16, u16); 3] {
    [('q', "@", 0x51, 0x10), ('a', "ą", 0x41, 0x1e), ('e', "€", 0x45, 0x12)]
}

/// Every keyboard mode in which text is written as plain UTF-8.
fn plain_text_modes() -> Vec<TerminalModes> {
    let base = TerminalModes::default();
    let mut modes = vec![
        base,
        TerminalModes { app_cursor: true, app_keypad: true, ..base },
        TerminalModes { modify_other_keys: 1, ..base },
        TerminalModes { modify_other_keys: 2, ..base },
        TerminalModes { win32_input: true, ..base },
        TerminalModes { win32_input: true, modify_other_keys: 2, ..base },
    ];
    for kitty_flags in [
        DISAMBIGUATE,
        REPORT_EVENT_TYPES,
        REPORT_ALTERNATE_KEYS,
        REPORT_TEXT,
        DISAMBIGUATE | REPORT_EVENT_TYPES,
        DISAMBIGUATE | REPORT_ALTERNATE_KEYS,
        DISAMBIGUATE | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS | REPORT_TEXT,
    ] {
        modes.push(TerminalModes { kitty_flags, ..base });
        modes.push(TerminalModes { kitty_flags, win32_input: true, ..base });
        modes.push(TerminalModes { kitty_flags, modify_other_keys: 2, ..base });
    }
    modes
}

#[test]
fn alt_gr_text_is_sent_as_text_only() {
    for modes in plain_text_modes() {
        for (base, text, vk, sc) in samples() {
            let event = alt_gr(base, text, NONE);
            check_str(&event, &modes, text);
            check_str(&event.clone().with_kind(KeyEventKind::Repeat), &modes, text);
            check(&event.clone().with_kind(KeyEventKind::Release), &modes, None);
            // The same event carrying a Win32 record: still the text, never a record with
            // Control+Alt, also when win32-input-mode is on.
            let with_record = win32_record(event, vk, sc);
            check_str(&with_record, &modes, text);
            check(&with_record.with_kind(KeyEventKind::Release), &modes, None);
        }
        // AltGr+Shift (Polish `Ą`).
        check_str(&alt_gr('a', "Ą", S), &modes, "Ą");
    }
}

#[test]
fn alt_gr_under_win32_input_mode_wins_over_report_all_keys() {
    // win32-input-mode has precedence over the kitty protocol, and conhost accepts plain text
    // next to records, so the text goes out as text.
    let modes = TerminalModes {
        win32_input: true,
        kitty_flags: REPORT_ALL_KEYS | REPORT_TEXT,
        ..TerminalModes::default()
    };
    for (base, text, vk, sc) in samples() {
        check_str(&win32_record(alt_gr(base, text, NONE), vk, sc), &modes, text);
    }
}

#[test]
fn alt_gr_in_kitty_report_all_keys_mode() {
    // kitty, "Report all keys as escape codes": "text will not be sent, instead only key
    // events are sent". The key is reported without the Control and Alt bits; the text is in
    // the associated-text field when that flag is set ("Text as code points").
    let all_keys = TerminalModes { kitty_flags: REPORT_ALL_KEYS, ..TerminalModes::default() };
    let with_text =
        TerminalModes { kitty_flags: REPORT_ALL_KEYS | REPORT_TEXT, ..TerminalModes::default() };
    let everything = TerminalModes { kitty_flags: 0b1_1111, ..TerminalModes::default() };
    let expected = [
        ('q', "@", "\x1b[113u", "\x1b[113;;64u"),
        ('a', "ą", "\x1b[97u", "\x1b[97;;261u"),
        ('e', "€", "\x1b[101u", "\x1b[101;;8364u"),
    ];
    for (base, text, key_only, key_and_text) in expected {
        let event = alt_gr(base, text, NONE);
        check_str(&event, &all_keys, key_only);
        check_str(&event, &with_text, key_and_text);
        check_str(&event, &everything, key_and_text);
        // No Control (4) or Alt (2) bit anywhere: the modifier field is absent or 1.
        let release = event.with_kind(KeyEventKind::Release);
        check_str(&release, &everything, &format!("{};1:3u", key_only.trim_end_matches('u')));
    }
    // AltGr+Shift keeps Shift, the one modifier that is really held.
    check_str(&alt_gr('a', "Ą", S), &with_text, "\x1b[97;2;260u");
    check_str(&alt_gr('a', "Ą", S), &everything, "\x1b[97:65;2;260u");
}

#[test]
fn real_ctrl_alt_still_encodes_modifiers() {
    let base = TerminalModes::default();
    // Not flagged as AltGr: Control+Alt+Q is a key combination in every mode.
    let event = ch('q', C | A);
    check(&event, &base, Some(b"\x1b\x11"));
    check_str(&event, &TerminalModes { modify_other_keys: 1, ..base }, "\x1b[27;7;113~");
    check_str(&event, &TerminalModes { modify_other_keys: 2, ..base }, "\x1b[27;7;113~");
    check_str(&event, &TerminalModes { kitty_flags: DISAMBIGUATE, ..base }, "\x1b[113;7u");
    check_str(&event, &TerminalModes { kitty_flags: REPORT_ALL_KEYS, ..base }, "\x1b[113;7u");
    let record = Win32Key {
        virtual_key: 0x51,
        scan_code: 0x10,
        unicode_char: 0,
        control_key_state: LEFT_CTRL_PRESSED | 0x0002,
        repeat_count: 1,
    };
    check_str(
        &event.clone().with_win32(record),
        &TerminalModes { win32_input: true, ..base },
        "\x1b[81;16;0;1;10;1_",
    );
    // Text attached to a Control+Alt event that is not AltGr does not turn it into text.
    check(&event.with_text("@"), &base, Some(b"\x1b\x11"));
}

#[test]
fn alt_gr_without_text_has_no_effect() {
    // AltGr held with a key that has no third-level character: Windows reports Control+Alt,
    // and that is what is encoded.
    let mut event = ch('q', C | A);
    event.alt_gr = true;
    check(&event, &TerminalModes::default(), Some(b"\x1b\x11"));
    // Text that is a control character is not text.
    event.text = Some("\u{11}".to_string());
    check(&event, &TerminalModes::default(), Some(b"\x1b\x11"));
    event.text = Some(String::new());
    check(&event, &TerminalModes::default(), Some(b"\x1b\x11"));
}

#[test]
fn alt_gr_as_a_level_three_shift() {
    // Linux reports AltGr as a level-3 shift without Control or Alt; the flag is harmless.
    for modes in plain_text_modes() {
        let mut event = ch('q', NONE).with_text("@");
        event.alt_gr = true;
        check_str(&event, &modes, "@");
    }
}
