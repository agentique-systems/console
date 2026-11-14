//! Test group 6: macOS Option-as-Meta, per side (spec §7.4 "macOS": "Option-as-Meta is
//! configurable per side (left/right Option)").

use console_input::kitty_flags::{DISAMBIGUATE, REPORT_ALL_KEYS, REPORT_TEXT};
use console_input::{AltSide, Key, KeyEvent, KeyEventKind, Modifiers, OptionAsMeta};
use console_input::{KeypadKey, TerminalModes};

use crate::{A, C, M, S, ch, check, check_str, press};

fn setting(option_as_meta: OptionAsMeta) -> TerminalModes {
    TerminalModes { option_as_meta, ..TerminalModes::default() }
}

/// Option+`base` on macOS: the layout composes `text` whatever the setting is.
fn option(base: char, text: &str, side: AltSide, extra: Modifiers) -> KeyEvent {
    let mut event = ch(base, A | extra).with_text(text);
    event.alt_side = side;
    event
}

const SIDES: [AltSide; 4] = [AltSide::Unknown, AltSide::Left, AltSide::Right, AltSide::Both];

#[test]
fn per_side_setting_decides_between_esc_prefix_and_composed_character() {
    // (setting, side) -> is the held Option key Meta?
    let table = [
        (OptionAsMeta::Both, AltSide::Left, true),
        (OptionAsMeta::Both, AltSide::Right, true),
        (OptionAsMeta::Both, AltSide::Both, true),
        (OptionAsMeta::Both, AltSide::Unknown, true),
        (OptionAsMeta::None, AltSide::Left, false),
        (OptionAsMeta::None, AltSide::Right, false),
        (OptionAsMeta::None, AltSide::Both, false),
        (OptionAsMeta::None, AltSide::Unknown, false),
        (OptionAsMeta::Left, AltSide::Left, true),
        (OptionAsMeta::Left, AltSide::Right, false),
        // A Meta key is held, whatever the other Option key does.
        (OptionAsMeta::Left, AltSide::Both, true),
        // The platform could not tell the side: the user asked for Meta on one of them.
        (OptionAsMeta::Left, AltSide::Unknown, true),
        (OptionAsMeta::Right, AltSide::Right, true),
        (OptionAsMeta::Right, AltSide::Left, false),
        (OptionAsMeta::Right, AltSide::Both, true),
        (OptionAsMeta::Right, AltSide::Unknown, true),
    ];
    for (option_as_meta, side, meta) in table {
        let modes = setting(option_as_meta);
        // US layout: Option+a composes `å`, Option+Shift+a composes `Å`.
        let expected = if meta { "\x1ba" } else { "å" };
        check_str(&option('a', "å", side, Modifiers::NONE), &modes, expected);
        let expected = if meta { "\x1bA" } else { "Å" };
        check_str(&option('a', "Å", side, S), &modes, expected);
        // German layout: Option+L composes `@`, which is why the setting is per side.
        let expected = if meta { "\x1bl" } else { "@" };
        check_str(&option('l', "@", side, Modifiers::NONE), &modes, expected);
    }
}

#[test]
fn composed_text_in_the_other_keyboard_modes() {
    let composing = setting(OptionAsMeta::None);
    let event = option('a', "å", AltSide::Left, Modifiers::NONE);
    for modes in [
        TerminalModes { modify_other_keys: 1, ..composing },
        TerminalModes { modify_other_keys: 2, ..composing },
        TerminalModes { kitty_flags: DISAMBIGUATE, ..composing },
        TerminalModes { kitty_flags: 0b111, ..composing },
    ] {
        check_str(&event, &modes, "å");
        check(&event.clone().with_kind(KeyEventKind::Release), &modes, None);
    }
    // kitty, "Text as code points": "alt+a -> CSI 0 ; ; 229 u … the alt modifier is consumed
    // by the OS itself to produce the text å and not sent to the terminal emulator … thus the
    // event gets encoded with no modifiers." Here the key is known, so its number is sent
    // instead of 0.
    let all_keys = TerminalModes { kitty_flags: REPORT_ALL_KEYS | REPORT_TEXT, ..composing };
    check_str(&event, &all_keys, "\x1b[97;;229u");
    check_str(&event, &TerminalModes { kitty_flags: REPORT_ALL_KEYS, ..composing }, "\x1b[97u");
}

#[test]
fn option_as_meta_in_the_other_keyboard_modes() {
    let meta = setting(OptionAsMeta::Both);
    let event = option('a', "å", AltSide::Left, Modifiers::NONE);
    check_str(&event, &TerminalModes { modify_other_keys: 1, ..meta }, "\x1b[27;3;97~");
    check_str(&event, &TerminalModes { kitty_flags: DISAMBIGUATE, ..meta }, "\x1b[97;3u");
    // The composed text is not reported: Option acted as a modifier.
    let all_keys = TerminalModes { kitty_flags: REPORT_ALL_KEYS | REPORT_TEXT, ..meta };
    check_str(&event, &all_keys, "\x1b[97;3u");
}

#[test]
fn composing_option_without_text_is_a_pending_composition() {
    // Option+e on a US layout is the dead acute accent: no text yet, and nothing is sent.
    for option_as_meta in [OptionAsMeta::None, OptionAsMeta::Right] {
        for kitty_flags in [0, DISAMBIGUATE, REPORT_ALL_KEYS | REPORT_TEXT] {
            let modes = TerminalModes { kitty_flags, ..setting(option_as_meta) };
            let mut dead_key = ch('e', A);
            dead_key.alt_side = AltSide::Left;
            check(&dead_key, &modes, None);
            check(&dead_key.clone().with_kind(KeyEventKind::Release), &modes, None);
            // The same holds for Space and the keypad's character keys.
            let mut space = press(Key::Space, A);
            space.alt_side = AltSide::Left;
            check(&space, &modes, None);
            let mut keypad = press(Key::Keypad(KeypadKey::Digit(1)), A | S);
            keypad.alt_side = AltSide::Left;
            check(&keypad, &modes, None);
        }
    }
    // The composed character arrives with a later event and is sent then.
    let composed = option('e', "é", AltSide::Left, Modifiers::NONE);
    check_str(&composed, &setting(OptionAsMeta::None), "é");
}

#[test]
fn composing_option_with_control_or_super_drops_alt() {
    let composing = setting(OptionAsMeta::None);
    // Control+Option+c produces no text; Option is not Meta, so this is Control+c.
    check(&ch('c', C | A), &composing, Some(b"\x03"));
    let kitty = TerminalModes { kitty_flags: DISAMBIGUATE, ..composing };
    check_str(&ch('c', C | A), &kitty, "\x1b[99;5u");
    check_str(&ch('c', M | A), &kitty, "\x1b[99;9u");
    // With Option as Meta the same keys keep Alt.
    check(&ch('c', C | A), &setting(OptionAsMeta::Both), Some(b"\x1b\x03"));
}

#[test]
fn option_stays_a_modifier_for_keys_that_produce_no_text() {
    for option_as_meta in
        [OptionAsMeta::None, OptionAsMeta::Left, OptionAsMeta::Right, OptionAsMeta::Both]
    {
        let modes = setting(option_as_meta);
        for side in SIDES {
            let with_side = |key: Key| {
                let mut event = press(key, A);
                event.alt_side = side;
                event
            };
            check_str(&with_side(Key::Left), &modes, "\x1b[1;3D");
            check_str(&with_side(Key::Delete), &modes, "\x1b[3;3~");
            check_str(&with_side(Key::F(1)), &modes, "\x1b[1;3P");
            check_str(&with_side(Key::Enter), &modes, "\x1b\r");
            check_str(&with_side(Key::Backspace), &modes, "\x1b\x7f");
            check_str(&with_side(Key::Keypad(KeypadKey::Up)), &modes, "\x1b[1;3A");
        }
    }
}
