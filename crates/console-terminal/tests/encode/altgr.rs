//! AltGr (spec §8.4: "Dead keys and AltGr as character-producing modifiers on layouts that use
//! them"; §15.2 "AltGr layouts (German, Polish, Swedish)").

use console_domain::input::{KeyAction, KeyEvent, Modifiers};
use console_terminal::Modes;
use console_terminal::input::kitty_flags::{
    DISAMBIGUATE, REPORT_ALL_KEYS, REPORT_ALTERNATE_KEYS, REPORT_EVENT_TYPES, REPORT_TEXT,
};

use crate::{A, ALTGR, C, EventExt, NONE, S, ch, check, check_str};

/// An AltGr key press with the layout's text. Windows reports AltGr as Control+Alt as well;
/// a client may pass those bits on or not (`with_ctrl_alt`).
fn alt_gr(base: char, text: &str, extra: Modifiers, with_ctrl_alt: bool) -> KeyEvent {
    let mods = if with_ctrl_alt { ALTGR | C | Modifiers::ALT_RIGHT } else { ALTGR };
    ch(base, mods | extra).with_text(text)
}

/// German `@` (AltGr+Q), Polish `ą` (AltGr+A), and `€` (AltGr+E), with the USB HID usage of
/// the key and the virtual key and scan code Windows reports for it.
fn samples() -> [(char, &'static str, u16, u16, u16); 3] {
    [('q', "@", 0x14, 0x51, 0x10), ('a', "ą", 0x04, 0x41, 0x1e), ('e', "€", 0x08, 0x45, 0x12)]
}

/// Every keyboard mode in which AltGr text is written as plain UTF-8: all but win32-input-mode
/// and kitty report-all-keys with report-associated-text.
fn plain_text_modes() -> Vec<Modes> {
    let base = Modes::default();
    let mut modes = vec![
        base,
        Modes { app_cursor: true, app_keypad: true, ..base },
        Modes { modify_other_keys: 1, ..base },
        Modes { modify_other_keys: 2, ..base },
    ];
    for kitty_keyboard in [
        DISAMBIGUATE,
        REPORT_EVENT_TYPES,
        REPORT_ALTERNATE_KEYS,
        REPORT_TEXT,
        DISAMBIGUATE | REPORT_EVENT_TYPES,
        DISAMBIGUATE | REPORT_ALTERNATE_KEYS,
        DISAMBIGUATE | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS | REPORT_TEXT,
        REPORT_ALL_KEYS,
        REPORT_ALL_KEYS | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS,
    ] {
        modes.push(Modes { kitty_keyboard, ..base });
        modes.push(Modes { kitty_keyboard, modify_other_keys: 2, ..base });
    }
    // A program that pushed kitty flags gets kitty's rules under win32-input-mode too.
    modes.push(Modes { kitty_keyboard: DISAMBIGUATE, win32_input: true, ..base });
    modes
}

#[test]
fn alt_gr_text_is_sent_as_text_only() {
    for modes in plain_text_modes() {
        for with_ctrl_alt in [false, true] {
            for (base, text, _, _, _) in samples() {
                let event = alt_gr(base, text, NONE, with_ctrl_alt);
                check_str(&event, &modes, text);
                check_str(&event.clone().with_kind(KeyAction::Repeat), &modes, text);
                check(&event.clone().with_kind(KeyAction::Release), &modes, None);
            }
            // AltGr+Shift (Polish `Ą`).
            check_str(&alt_gr('a', "Ą", S, with_ctrl_alt), &modes, "Ą");
        }
    }
}

#[test]
fn alt_gr_under_win32_input_mode_is_a_record_of_the_users_key() {
    // ADR-105: plain text reaches console programs as the key of the console host's layout;
    // the record carries the user's key, the text, and AltGr as left Control plus right Alt
    // (`KEY_EVENT_RECORD`, `dwControlKeyState` 0x0008 | 0x0001), between the key events of
    // AltGr itself: left Control (VK 0x11, scan code 0x1d) and right Alt (VK 0x12, scan code
    // 0x38, enhanced).
    let modes = Modes { win32_input: true, ..Modes::default() };
    let ctrl_down = "\x1b[17;29;0;1;8;1_";
    let alt_down = "\x1b[18;56;0;1;265;1_";
    let alt_up = "\x1b[18;56;0;0;0;1_";
    let ctrl_up = "\x1b[17;29;0;0;0;1_";
    for with_ctrl_alt in [false, true] {
        for (base, text, usage, vk, sc) in samples() {
            let unit = text.encode_utf16().next().unwrap();
            let event = alt_gr(base, text, NONE, with_ctrl_alt).with_physical(usage);
            let key_down = format!("\x1b[{vk};{sc};{unit};1;9;1_");
            check_str(&event, &modes, &format!("{ctrl_down}{alt_down}{key_down}"));
            let repeat = event.clone().with_kind(KeyAction::Repeat);
            check_str(&repeat, &modes, &key_down);
            let up = event.with_kind(KeyAction::Release);
            let key_up = format!("\x1b[{vk};{sc};{unit};0;9;1_");
            check_str(&up, &modes, &format!("{key_up}{alt_up}{ctrl_up}"));
        }
        // AltGr+Shift adds Shift to every record.
        let shifted = alt_gr('a', "Ą", S, with_ctrl_alt).with_physical(0x04);
        let expected = "\x1b[17;29;0;1;24;1_\x1b[18;56;0;1;281;1_\x1b[65;30;260;1;25;1_".to_owned();
        check_str(&shifted, &modes, &expected);
        let up = shifted.with_kind(KeyAction::Release);
        check_str(&up, &modes, "\x1b[65;30;260;0;25;1_\x1b[18;56;0;0;16;1_\x1b[17;29;0;0;16;1_");
    }
    // Text beyond one UTF-16 unit cannot be a record: it is sent as text.
    check_str(&alt_gr('e', "𝄞", NONE, false), &modes, "𝄞");
    check(&alt_gr('e', "𝄞", NONE, false).with_kind(KeyAction::Release), &modes, None);
}

#[test]
fn alt_gr_in_kitty_report_all_keys_mode() {
    // kitty, "Report all keys as escape codes": "text will not be sent, instead only key
    // events are sent". With the text field ("Text as code points") the key is reported
    // without the Control and Alt bits and the text is in the associated-text field. Without
    // it the program could not learn the character, so the text stays plain.
    let all_keys = Modes { kitty_keyboard: REPORT_ALL_KEYS, ..Modes::default() };
    let with_text = Modes { kitty_keyboard: REPORT_ALL_KEYS | REPORT_TEXT, ..Modes::default() };
    let everything = Modes { kitty_keyboard: 0b1_1111, ..Modes::default() };
    let expected = [
        ('q', "@", "\x1b[113u", "\x1b[113;;64u"),
        ('a', "ą", "\x1b[97u", "\x1b[97;;261u"),
        ('e', "€", "\x1b[101u", "\x1b[101;;8364u"),
    ];
    for with_ctrl_alt in [false, true] {
        for (base, text, key_only, key_and_text) in expected {
            let event = alt_gr(base, text, NONE, with_ctrl_alt);
            check_str(&event, &all_keys, text);
            check(&event.clone().with_kind(KeyAction::Release), &all_keys, None);
            check_str(&event, &with_text, key_and_text);
            check_str(&event, &everything, key_and_text);
            // Also under win32-input-mode: the program pushed the flags.
            let win32 = Modes { win32_input: true, ..with_text };
            check_str(&event, &win32, key_and_text);
            // No Control (4) or Alt (2) bit anywhere: the modifier field is absent or 1.
            let release = event.with_kind(KeyAction::Release);
            check_str(&release, &everything, &format!("{};1:3u", key_only.trim_end_matches('u')));
        }
        // AltGr+Shift keeps Shift, the one modifier that is really held.
        check_str(&alt_gr('a', "Ą", S, with_ctrl_alt), &with_text, "\x1b[97;2;260u");
        check_str(&alt_gr('a', "Ą", S, with_ctrl_alt), &everything, "\x1b[97:65;2;260u");
    }
}

#[test]
fn real_ctrl_alt_still_encodes_modifiers() {
    let base = Modes::default();
    // Not AltGr: Control+Alt+Q is a key combination in every mode.
    let event = ch('q', C | A);
    check(&event, &base, Some(b"\x1b\x11"));
    check_str(&event, &Modes { modify_other_keys: 1, ..base }, "\x1b[27;7;113~");
    check_str(&event, &Modes { modify_other_keys: 2, ..base }, "\x1b[27;7;113~");
    check_str(&event, &Modes { kitty_keyboard: DISAMBIGUATE, ..base }, "\x1b[113;7u");
    check_str(&event, &Modes { kitty_keyboard: REPORT_ALL_KEYS, ..base }, "\x1b[113;7u");
    // A record with both modifiers and no character, as Windows has it (win32-input-mode
    // specification, the Ctrl+Alt+A example).
    check_str(&event, &Modes { win32_input: true, ..base }, "\x1b[81;16;0;1;10;1_");
    // Text attached to a Control+Alt event that is not AltGr does not turn it into text.
    check(&event.with_text("@"), &base, Some(b"\x1b\x11"));
}

#[test]
fn alt_gr_without_text_has_no_effect() {
    // AltGr held with a key that has no third-level character: what else is held is encoded.
    let event = ch('q', ALTGR | C | A);
    check(&event, &Modes::default(), Some(b"\x1b\x11"));
    // Text that is a control character is not text.
    check(&event.clone().with_text("\u{11}"), &Modes::default(), Some(b"\x1b\x11"));
    check(&ch('q', ALTGR), &Modes::default(), Some(b"q"));
}

#[test]
fn alt_gr_as_a_level_three_shift() {
    // Linux reports AltGr as a level-3 shift without Control or Alt.
    for modes in plain_text_modes() {
        check_str(&ch('q', ALTGR).with_text("@"), &modes, "@");
    }
}

#[test]
fn a_composing_option_key_is_alt_gr() {
    // macOS: an Option key that composes characters (Option-as-Meta off for that side, §8.4)
    // is reported as AltGr; one that acts as Meta as Alt.
    let composing = ch('a', ALTGR).with_text("å");
    for modes in plain_text_modes() {
        check_str(&composing, &modes, "å");
    }
    // kitty, "Text as code points": "alt+a -> CSI 0 ; ; 229 u … the alt modifier is consumed
    // by the OS itself to produce the text å and not sent to the terminal emulator … thus the
    // event gets encoded with no modifiers." Here the key is known, so its number is sent
    // instead of 0.
    let all_keys = Modes { kitty_keyboard: REPORT_ALL_KEYS | REPORT_TEXT, ..Modes::default() };
    check_str(&composing, &all_keys, "\x1b[97;;229u");
    // Option as Meta: Alt, whatever text the layout made of it.
    let meta = ch('a', A).with_text("å");
    check_str(&meta, &Modes::default(), "\x1ba");
    check_str(&meta, &Modes { modify_other_keys: 1, ..Modes::default() }, "\x1b[27;3;97~");
    check_str(&meta, &Modes { kitty_keyboard: DISAMBIGUATE, ..Modes::default() }, "\x1b[97;3u");
    check_str(&meta, &all_keys, "\x1b[97;3u");
}
