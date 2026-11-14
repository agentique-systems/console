//! GPUI keystrokes to terminal bytes (spec §7.4 routing step 4, §14.2 "application
//! keypad/cursor, modifyOtherKeys, kitty keyboard protocol"; F-034).
//!
//! Every row is a keystroke exactly as a pinned GPUI backend reports it, the
//! `console_input::KeyEvent` it must become, and the bytes `encode_key` gives for that event
//! in six keyboard modes. The translation is pure and takes the host as a parameter, so the
//! Windows, macOS, and Linux rules all run here. No window is opened.

use console_input::{
    AltSide, Key, KeyEvent, KeyEventKind, KeypadKey, MediaKey, Modifiers, OptionAsMeta,
    TerminalModes, encode_key, kitty_flags,
};
use console_ui::input::{HostOs, InputOptions, key_event_from_gpui};
use gpui::Keystroke;

/// A keystroke under construction.
#[derive(Clone)]
struct K(Keystroke);

/// The key named `name`, as GPUI names keys, with no text.
fn key(name: &str) -> K {
    K(Keystroke { modifiers: gpui::Modifiers::default(), key: name.to_owned(), key_char: None })
}

/// A character key that types itself.
fn typed(name: &str) -> K {
    key(name).text(name)
}

impl K {
    fn text(mut self, text: &str) -> Self {
        self.0.key_char = Some(text.to_owned());
        self
    }
    fn shift(mut self) -> Self {
        self.0.modifiers.shift = true;
        self
    }
    fn ctrl(mut self) -> Self {
        self.0.modifiers.control = true;
        self
    }
    fn alt(mut self) -> Self {
        self.0.modifiers.alt = true;
        self
    }
    fn platform(mut self) -> Self {
        self.0.modifiers.platform = true;
        self
    }
}

const SHIFT: Modifiers = Modifiers::SHIFT;
const CTRL: Modifiers = Modifiers::CTRL;
const ALT: Modifiers = Modifiers::ALT;
const NONE: Modifiers = Modifiers::NONE;

fn kitty(flags: u8) -> TerminalModes {
    TerminalModes { kitty_flags: flags, ..TerminalModes::default() }
}

/// Legacy, application cursor, modifyOtherKeys 2, kitty flags 1, 3, and 15.
fn six_modes() -> [(&'static str, TerminalModes); 6] {
    [
        ("legacy", TerminalModes::default()),
        ("application cursor", TerminalModes { app_cursor: true, ..TerminalModes::default() }),
        ("modifyOtherKeys 2", TerminalModes { modify_other_keys: 2, ..TerminalModes::default() }),
        ("kitty 1", kitty(1)),
        ("kitty 3", kitty(3)),
        ("kitty 15", kitty(15)),
    ]
}

fn translate(k: &K, kind: KeyEventKind, host: HostOs) -> Option<KeyEvent> {
    key_event_from_gpui(&k.0, kind, host, &InputOptions::default())
}

fn encode(event: &KeyEvent, modes: &TerminalModes) -> Vec<u8> {
    let mut out = Vec::new();
    let wrote = encode_key(event, modes, &mut out);
    assert_eq!(wrote, !out.is_empty(), "encode_key reports whether it wrote");
    out
}

/// Asserts the translated press of `k` and its bytes in the six modes.
#[track_caller]
fn row(host: HostOs, k: K, expected: (Key, Modifiers, Option<&str>), bytes: [&[u8]; 6]) {
    let event = translate(&k, KeyEventKind::Press, host)
        .unwrap_or_else(|| panic!("{:?} has no terminal key", k.0));
    assert_eq!(
        (event.key, event.modifiers, event.text.as_deref()),
        expected,
        "translation of {:?}",
        k.0
    );
    assert_eq!(event.kind, KeyEventKind::Press);
    assert_eq!(event.alt_side, AltSide::Unknown, "GPUI reports no Alt side");
    assert_eq!(event.win32, None, "GPUI reports no Win32 key record");
    for ((name, modes), expected) in six_modes().iter().zip(bytes) {
        assert_eq!(
            String::from_utf8_lossy(&encode(&event, modes)).escape_debug().to_string(),
            String::from_utf8_lossy(expected).escape_debug().to_string(),
            "{:?} in {name}",
            k.0
        );
    }
}

/// A row whose bytes are the same in every mode.
#[track_caller]
fn row_all(host: HostOs, k: K, expected: (Key, Modifiers, Option<&str>), bytes: &[u8]) {
    row(host, k, expected, [bytes; 6]);
}

const WIN: HostOs = HostOs::Windows;

#[test]
fn letters_digits_and_punctuation() {
    let c = Key::Char;
    row(WIN, typed("a"), (c('a'), NONE, Some("a")), [b"a", b"a", b"a", b"a", b"a", b"\x1b[97u"]);
    // Shift+a: GPUI keeps Shift for letters and reports the typed "A".
    row(
        WIN,
        key("a").shift().text("A"),
        (c('a'), SHIFT, Some("A")),
        [b"A", b"A", b"\x1b[27;2;65~", b"A", b"A", b"\x1b[97:65;2u"],
    );
    row(WIN, typed("1"), (c('1'), NONE, Some("1")), [b"1", b"1", b"1", b"1", b"1", b"\x1b[49u"]);
    // Shift+1: GPUI names the key by the shifted character and clears Shift
    // (`gpui_windows/src/keyboard.rs:153-156`).
    row(WIN, typed("!"), (c('!'), NONE, Some("!")), [b"!", b"!", b"!", b"!", b"!", b"\x1b[33u"]);
    row(WIN, typed("-"), (c('-'), NONE, Some("-")), [b"-", b"-", b"-", b"-", b"-", b"\x1b[45u"]);
    row(WIN, typed("_"), (c('_'), NONE, Some("_")), [b"_", b"_", b"_", b"_", b"_", b"\x1b[95u"]);
    // A key name is folded to lower case; the layout's own letters are keys too.
    row(
        WIN,
        key("Ö").text("ö"),
        (c('ö'), NONE, Some("ö")),
        [
            "ö".as_bytes(),
            "ö".as_bytes(),
            "ö".as_bytes(),
            "ö".as_bytes(),
            "ö".as_bytes(),
            b"\x1b[246u",
        ],
    );
    row(
        WIN,
        key("space").text(" "),
        (Key::Space, NONE, Some(" ")),
        [b" ", b" ", b" ", b" ", b" ", b"\x1b[32u"],
    );
}

#[test]
fn control_and_alt_chords() {
    let c = Key::Char;
    let ctrl_shift = Modifiers { shift: true, ctrl: true, ..NONE };
    row(
        WIN,
        key("a").ctrl(),
        (c('a'), CTRL, None),
        [b"\x01", b"\x01", b"\x1b[27;5;97~", b"\x1b[97;5u", b"\x1b[97;5u", b"\x1b[97;5u"],
    );
    row(
        WIN,
        key("a").ctrl().shift(),
        (c('a'), ctrl_shift, None),
        [b"\x01", b"\x01", b"\x1b[27;6;65~", b"\x1b[97;6u", b"\x1b[97;6u", b"\x1b[97:65;6u"],
    );
    row(
        WIN,
        key("[").ctrl(),
        (c('['), CTRL, None),
        [b"\x1b", b"\x1b", b"\x1b[27;5;91~", b"\x1b[91;5u", b"\x1b[91;5u", b"\x1b[91;5u"],
    );
    row(
        WIN,
        key("/").ctrl(),
        (c('/'), CTRL, None),
        [b"\x1f", b"\x1f", b"\x1b[27;5;47~", b"\x1b[47;5u", b"\x1b[47;5u", b"\x1b[47;5u"],
    );
    // Control+Shift+2 on a US layout: GPUI reports the key `@` with Control only. The C0 byte
    // is right; the kitty key code is that of `@`, not of `2` (a recorded GPUI limitation).
    row(
        WIN,
        key("@").ctrl(),
        (c('@'), CTRL, None),
        [b"\x00", b"\x00", b"\x1b[27;5;64~", b"\x1b[64;5u", b"\x1b[64;5u", b"\x1b[64;5u"],
    );
    row(
        WIN,
        key("space").ctrl(),
        (Key::Space, CTRL, None),
        [b"\x00", b"\x00", b"\x1b[27;5;32~", b"\x1b[32;5u", b"\x1b[32;5u", b"\x1b[32;5u"],
    );
    // Alt+a on Windows still carries the typed "a" (`ToUnicode` ignores Alt); the encoder
    // drops text when Alt acts as Meta.
    row(
        WIN,
        key("a").alt().text("a"),
        (c('a'), ALT, Some("a")),
        [b"\x1ba", b"\x1ba", b"\x1b[27;3;97~", b"\x1b[97;3u", b"\x1b[97;3u", b"\x1b[97;3u"],
    );
    // Super has no legacy encoding; the kitty protocol reports it as modifier 9.
    row(
        WIN,
        key("a").platform(),
        (c('a'), Modifiers::META, None),
        [b"", b"", b"\x1b[27;9;97~", b"\x1b[97;9u", b"\x1b[97;9u", b"\x1b[97;9u"],
    );
}

#[test]
fn function_keys() {
    row(
        WIN,
        key("f1"),
        (Key::F(1), NONE, None),
        [b"\x1bOP", b"\x1bOP", b"\x1bOP", b"\x1b[P", b"\x1b[P", b"\x1b[P"],
    );
    row(
        WIN,
        key("f3"),
        (Key::F(3), NONE, None),
        [b"\x1bOR", b"\x1bOR", b"\x1bOR", b"\x1b[13~", b"\x1b[13~", b"\x1b[13~"],
    );
    row_all(WIN, key("f5"), (Key::F(5), NONE, None), b"\x1b[15~");
    row_all(WIN, key("f5").shift(), (Key::F(5), SHIFT, None), b"\x1b[15;2~");
    row_all(WIN, key("f12"), (Key::F(12), NONE, None), b"\x1b[24~");
    row_all(WIN, key("f12").ctrl().alt(), (Key::F(12), CTRL | ALT, None), b"\x1b[24;7~");
    // F13 to F20 have VT220 numbers; the kitty protocol has its own key numbers.
    row(
        WIN,
        key("f13"),
        (Key::F(13), NONE, None),
        [b"\x1b[25~", b"\x1b[25~", b"\x1b[25~", b"\x1b[57376u", b"\x1b[57376u", b"\x1b[57376u"],
    );
    row(
        WIN,
        key("menu"),
        (Key::Menu, NONE, None),
        [b"\x1b[29~", b"\x1b[29~", b"\x1b[29~", b"\x1b[57363u", b"\x1b[57363u", b"\x1b[57363u"],
    );
}

#[test]
fn navigation_and_editing_keys() {
    let cursor = |name: &str, k: Key, fin: u8| {
        let csi = [0x1b, b'[', fin];
        let ss3 = [0x1b, b'O', fin];
        row(WIN, key(name), (k, NONE, None), [&csi, &ss3, &csi, &csi, &csi, &csi]);
        let modified = [0x1b, b'[', b'1', b';', b'5', fin];
        row_all(WIN, key(name).ctrl(), (k, CTRL, None), &modified);
        let modified = [0x1b, b'[', b'1', b';', b'4', fin];
        row_all(WIN, key(name).shift().alt(), (k, SHIFT | ALT, None), &modified);
    };
    cursor("up", Key::Up, b'A');
    cursor("down", Key::Down, b'B');
    cursor("right", Key::Right, b'C');
    cursor("left", Key::Left, b'D');
    cursor("home", Key::Home, b'H');
    cursor("end", Key::End, b'F');

    let tilde = |name: &str, k: Key, number: u8| {
        let plain = [0x1b, b'[', b'0' + number, b'~'];
        row_all(WIN, key(name), (k, NONE, None), &plain);
        let modified = [0x1b, b'[', b'0' + number, b';', b'2', b'~'];
        row_all(WIN, key(name).shift(), (k, SHIFT, None), &modified);
    };
    tilde("insert", Key::Insert, 2);
    tilde("delete", Key::Delete, 3);
    tilde("pageup", Key::PageUp, 5);
    tilde("pagedown", Key::PageDown, 6);
}

#[test]
fn enter_tab_backspace_escape_with_each_modifier() {
    // Enter
    let k = Key::Enter;
    row(WIN, key("enter"), (k, NONE, None), [b"\r", b"\r", b"\r", b"\r", b"\r", b"\x1b[13u"]);
    row(
        WIN,
        key("enter").shift(),
        (k, SHIFT, None),
        [b"\r", b"\r", b"\x1b[27;2;13~", b"\x1b[13;2u", b"\x1b[13;2u", b"\x1b[13;2u"],
    );
    row(
        WIN,
        key("enter").ctrl(),
        (k, CTRL, None),
        [b"\r", b"\r", b"\x1b[27;5;13~", b"\x1b[13;5u", b"\x1b[13;5u", b"\x1b[13;5u"],
    );
    row(
        WIN,
        key("enter").alt(),
        (k, ALT, None),
        [b"\x1b\r", b"\x1b\r", b"\x1b[27;3;13~", b"\x1b[13;3u", b"\x1b[13;3u", b"\x1b[13;3u"],
    );
    // Tab
    let k = Key::Tab;
    row(WIN, key("tab"), (k, NONE, None), [b"\t", b"\t", b"\t", b"\t", b"\t", b"\x1b[9u"]);
    row(
        WIN,
        key("tab").shift(),
        (k, SHIFT, None),
        [b"\x1b[Z", b"\x1b[Z", b"\x1b[27;2;9~", b"\x1b[9;2u", b"\x1b[9;2u", b"\x1b[9;2u"],
    );
    row(
        WIN,
        key("tab").ctrl(),
        (k, CTRL, None),
        [b"\t", b"\t", b"\x1b[27;5;9~", b"\x1b[9;5u", b"\x1b[9;5u", b"\x1b[9;5u"],
    );
    row(
        WIN,
        key("tab").alt(),
        (k, ALT, None),
        [b"\x1b\t", b"\x1b\t", b"\x1b[27;3;9~", b"\x1b[9;3u", b"\x1b[9;3u", b"\x1b[9;3u"],
    );
    // Backspace
    let k = Key::Backspace;
    row(
        WIN,
        key("backspace"),
        (k, NONE, None),
        [b"\x7f", b"\x7f", b"\x7f", b"\x7f", b"\x7f", b"\x1b[127u"],
    );
    row(
        WIN,
        key("backspace").shift(),
        (k, SHIFT, None),
        [b"\x7f", b"\x7f", b"\x1b[27;2;127~", b"\x1b[127;2u", b"\x1b[127;2u", b"\x1b[127;2u"],
    );
    row(
        WIN,
        key("backspace").ctrl(),
        (k, CTRL, None),
        [b"\x08", b"\x08", b"\x08", b"\x1b[127;5u", b"\x1b[127;5u", b"\x1b[127;5u"],
    );
    row(
        WIN,
        key("backspace").alt(),
        (k, ALT, None),
        [
            b"\x1b\x7f",
            b"\x1b\x7f",
            b"\x1b[27;3;127~",
            b"\x1b[127;3u",
            b"\x1b[127;3u",
            b"\x1b[127;3u",
        ],
    );
    // Escape
    let k = Key::Escape;
    row(
        WIN,
        key("escape"),
        (k, NONE, None),
        [b"\x1b", b"\x1b", b"\x1b", b"\x1b[27u", b"\x1b[27u", b"\x1b[27u"],
    );
    row(
        WIN,
        key("escape").shift(),
        (k, SHIFT, None),
        [b"\x1b", b"\x1b", b"\x1b[27;2;27~", b"\x1b[27;2u", b"\x1b[27;2u", b"\x1b[27;2u"],
    );
    row(
        WIN,
        key("escape").ctrl(),
        (k, CTRL, None),
        [b"\x1b", b"\x1b", b"\x1b[27;5;27~", b"\x1b[27;5u", b"\x1b[27;5u", b"\x1b[27;5u"],
    );
    row(
        WIN,
        key("escape").alt(),
        (k, ALT, None),
        [b"\x1b\x1b", b"\x1b\x1b", b"\x1b[27;3;27~", b"\x1b[27;3u", b"\x1b[27;3u", b"\x1b[27;3u"],
    );
}

/// macOS reports Enter and Tab with a control character as `key_char`
/// (`gpui_macos/src/events.rs:364-371`). They are keys, not text.
#[test]
fn macos_enter_and_tab_carry_no_text() {
    let mac = HostOs::MacOs;
    row(
        mac,
        key("enter").text("\n"),
        (Key::Enter, NONE, None),
        [b"\r", b"\r", b"\r", b"\r", b"\r", b"\x1b[13u"],
    );
    row(
        mac,
        key("tab").text("\t"),
        (Key::Tab, NONE, None),
        [b"\t", b"\t", b"\t", b"\t", b"\t", b"\x1b[9u"],
    );
}

/// Only `gpui_linux` names keypad keys, and only those whose keysym name is not also a
/// main-block key (`platform.rs:1536-1538` strips `KP_`). Digits and the keypad's cursor keys
/// are indistinguishable from the main block on every platform.
#[test]
fn keypad_keys_as_far_as_gpui_names_them() {
    let linux = HostOs::Linux;
    let app_keypad = TerminalModes { app_keypad: true, ..TerminalModes::default() };
    let rows: [(&str, &str, KeypadKey, &[u8], u32); 7] = [
        ("add", "+", KeypadKey::Add, b"\x1bOk", 57413),
        ("subtract", "-", KeypadKey::Subtract, b"\x1bOm", 57412),
        ("multiply", "*", KeypadKey::Multiply, b"\x1bOj", 57411),
        ("divide", "/", KeypadKey::Divide, b"\x1bOo", 57410),
        ("decimal", ".", KeypadKey::Decimal, b"\x1bOn", 57409),
        ("separator", ",", KeypadKey::Separator, b"\x1bOl", 57416),
        ("equal", "=", KeypadKey::Equal, b"\x1bOX", 57415),
    ];
    for (name, text, keypad, application, kitty_code) in rows {
        let event = translate(&key(name).text(text), KeyEventKind::Press, linux).unwrap();
        assert_eq!(event.key, Key::Keypad(keypad), "{name}");
        assert_eq!(encode(&event, &TerminalModes::default()), text.as_bytes(), "{name} numeric");
        assert_eq!(encode(&event, &app_keypad), application, "{name} application");
        assert_eq!(encode(&event, &kitty(1)), text.as_bytes(), "{name} kitty 1");
        assert_eq!(
            encode(&event, &kitty(15)),
            format!("\x1b[{kitty_code}u").as_bytes(),
            "{name} kitty 15"
        );
    }
    // Keypad 5 without Num Lock.
    row(
        linux,
        key("begin"),
        (Key::Keypad(KeypadKey::Begin), NONE, None),
        [b"\x1b[E", b"\x1bOE", b"\x1b[E", b"\x1b[E", b"\x1b[E", b"\x1b[E"],
    );
    // A keypad digit arrives as the digit: application keypad mode cannot apply to it.
    let event = translate(&typed("5"), KeyEventKind::Press, linux).unwrap();
    assert_eq!(event.key, Key::Char('5'));
    assert_eq!(encode(&event, &app_keypad), b"5");
}

#[test]
fn linux_keysym_names() {
    let linux = HostOs::Linux;
    let named = |name: &str| translate(&key(name), KeyEventKind::Press, linux).map(|e| e.key);
    assert_eq!(named("print"), Some(Key::PrintScreen));
    assert_eq!(named("pause"), Some(Key::Pause));
    assert_eq!(named("scroll_lock"), Some(Key::ScrollLock));
    assert_eq!(named("xf86audiomute"), Some(Key::Media(MediaKey::MuteVolume)));
    assert_eq!(named("xf86audioplay"), Some(Key::Media(MediaKey::PlayPause)));
    assert_eq!(named("xf86audionext"), Some(Key::Media(MediaKey::TrackNext)));
    // Media keys exist only in the kitty protocol.
    let mute = translate(&key("xf86audiomute"), KeyEventKind::Press, linux).unwrap();
    assert_eq!(encode(&mute, &TerminalModes::default()), b"");
    assert_eq!(encode(&mute, &kitty(1)), b"\x1b[57440u");
}

#[test]
fn keys_without_a_terminal_meaning_translate_to_nothing() {
    for name in ["back", "forward", "copy", "paste", "cut", "", "shift", "control", "xyz", "\u{7f}"]
    {
        for host in [HostOs::Windows, HostOs::MacOs, HostOs::Linux] {
            assert_eq!(translate(&key(name), KeyEventKind::Press, host), None, "{name:?}");
        }
    }
    // The macOS Fn modifier has no encoding and is dropped, not reported as something else.
    let mut k = key("f5");
    k.0.modifiers.function = true;
    assert_eq!(translate(&k, KeyEventKind::Press, HostOs::MacOs).unwrap().modifiers, NONE);
}

#[test]
fn repeats_and_releases_follow_the_kitty_event_type_flag() {
    let press = |k: &K| translate(k, KeyEventKind::Press, WIN).unwrap();
    let repeat = |k: &K| translate(k, KeyEventKind::Repeat, WIN).unwrap();
    let release = |k: &K| translate(k, KeyEventKind::Release, WIN).unwrap();

    let a = typed("a");
    assert_eq!(release(&a).text, None, "a release types nothing");
    assert_eq!(repeat(&a).text.as_deref(), Some("a"));
    // Legacy: a repeat is another press, a release is nothing.
    assert_eq!(encode(&repeat(&a), &TerminalModes::default()), b"a");
    assert_eq!(encode(&release(&a), &TerminalModes::default()), b"");
    // Kitty 3: text keys have no release; chords and functional keys do.
    assert_eq!(encode(&release(&a), &kitty(3)), b"");
    let ctrl_a = key("a").ctrl();
    assert_eq!(encode(&press(&ctrl_a), &kitty(3)), b"\x1b[97;5u");
    assert_eq!(encode(&repeat(&ctrl_a), &kitty(3)), b"\x1b[97;5:2u");
    assert_eq!(encode(&release(&ctrl_a), &kitty(3)), b"\x1b[97;5:3u");
    let up = key("up");
    assert_eq!(encode(&repeat(&up), &kitty(3)), b"\x1b[1;1:2A");
    assert_eq!(encode(&release(&up), &kitty(3)), b"\x1b[1;1:3A");
    assert_eq!(encode(&release(&key("enter")), &kitty(3)), b"");
    assert_eq!(encode(&release(&key("escape")), &kitty(3)), b"\x1b[27;1:3u");
    // Kitty 15: every key has a release.
    assert_eq!(encode(&release(&a), &kitty(15)), b"\x1b[97;1:3u");
    assert_eq!(encode(&release(&key("enter")), &kitty(15)), b"\x1b[13;1:3u");
}

// ---- AltGr (spec §7.4 "Windows"; §14.2 "AltGr layouts") --------------------------------------

/// AltGr as Windows reports it: Control+Alt, with the character the layout produced.
fn alt_gr(name: &str, produced: &str) -> K {
    key(name).ctrl().alt().text(produced)
}

#[test]
fn altgr_characters_are_text_without_control_or_alt() {
    for (name, produced) in [("q", "@"), ("a", "ą"), ("e", "€"), ("7", "{"), ("ß", "\\")] {
        let event = translate(&alt_gr(name, produced), KeyEventKind::Press, WIN).unwrap();
        assert!(event.alt_gr, "AltGr+{name}");
        assert_eq!(event.modifiers, NONE, "AltGr+{name}: no Control, no Alt for the encoder");
        assert_eq!(event.text.as_deref(), Some(produced));
        assert_eq!(event.key, Key::Char(name.chars().next().unwrap()), "the key stays the key");
        for (mode, modes) in &six_modes()[..5] {
            assert_eq!(encode(&event, modes), produced.as_bytes(), "AltGr+{name} in {mode}");
        }
    }
    // Shift+AltGr keeps Shift (it selects the character) and still types.
    let event = translate(&alt_gr("a", "Ą").shift(), KeyEventKind::Press, WIN).unwrap();
    assert!(event.alt_gr);
    assert_eq!(event.modifiers, SHIFT);
    assert_eq!(encode(&event, &TerminalModes::default()), "Ą".as_bytes());
}

/// STATUS F-14. With kitty report-all-keys the encoder may not write plain text. With the
/// associated-text flag the text travels in the report; without it the report has the key
/// alone, which is why `InputState` leaves such a key to the text path (`input_state.rs`).
#[test]
fn altgr_under_kitty_report_all_keys() {
    let event = translate(&alt_gr("q", "@"), KeyEventKind::Press, WIN).unwrap();
    let with_text = kitty(kitty_flags::REPORT_ALL_KEYS | kitty_flags::REPORT_TEXT);
    assert_eq!(encode(&event, &with_text), b"\x1b[113;;64u");
    assert_eq!(encode(&event, &kitty(kitty_flags::REPORT_ALL_KEYS)), b"\x1b[113u");
}

#[test]
fn control_alt_without_a_character_stays_a_chord() {
    let chord = Modifiers { ctrl: true, alt: true, ..NONE };
    // No character produced (a US layout has no AltGr layer).
    let event = translate(&key("q").ctrl().alt(), KeyEventKind::Press, WIN).unwrap();
    assert!(!event.alt_gr);
    assert_eq!((event.modifiers, event.text.as_deref()), (chord, None));
    assert_eq!(encode(&event, &TerminalModes::default()), b"\x1b\x11");
    assert_eq!(encode(&event, &kitty(1)), b"\x1b[113;7u");
    // Space is not above U+0020: Control+Alt+Space is a chord.
    let event = translate(&key("space").ctrl().alt().text(" "), KeyEventKind::Press, WIN).unwrap();
    assert!(!event.alt_gr);
    assert_eq!(event.modifiers, chord);
    assert_eq!(encode(&event, &TerminalModes::default()), b"\x1b\x00");
    // Function keys produce no character.
    let event = translate(&key("f4").ctrl().alt(), KeyEventKind::Press, WIN).unwrap();
    assert_eq!(event.modifiers, chord);
    assert_eq!(encode(&event, &TerminalModes::default()), b"\x1b[1;7S");
}

#[test]
fn altgr_is_text_can_be_turned_off() {
    let options = InputOptions { altgr_is_text: false, ..InputOptions::default() };
    let event =
        key_event_from_gpui(&alt_gr("q", "@").0, KeyEventKind::Press, WIN, &options).unwrap();
    assert!(!event.alt_gr);
    assert_eq!(event.modifiers, Modifiers { ctrl: true, alt: true, ..NONE });
    assert_eq!(encode(&event, &TerminalModes::default()), b"\x1b\x11", "Control+Alt+Q");
}

/// macOS and Linux have no AltGr-as-Control+Alt: Linux reports the level-3 character with no
/// modifier at all (`gpui_linux/src/linux/platform.rs:1645-1657` reads Shift, Alt, Control and
/// Logo only), and a Mac's Control+Option is a real chord.
#[test]
fn only_windows_reads_control_alt_as_altgr() {
    for host in [HostOs::MacOs, HostOs::Linux] {
        let event = translate(&alt_gr("q", "@"), KeyEventKind::Press, host).unwrap();
        assert!(!event.alt_gr, "{host:?}");
        assert!(event.modifiers.ctrl && event.modifiers.alt, "{host:?}");
    }
    let event = translate(&typed("@"), KeyEventKind::Press, HostOs::Linux).unwrap();
    assert_eq!((event.key, event.modifiers), (Key::Char('@'), NONE));
    assert_eq!(encode(&event, &TerminalModes::default()), b"@");
}

// ---- macOS Option (spec §7.4 "macOS") --------------------------------------------------------

/// GPUI reads `NSEventModifierFlags::Option` only (`gpui_macos/src/events.rs:97`), so the side
/// is unknown. The encoder's documented fallback: an unknown side matches a per-side setting,
/// so `Left` and `Right` both behave like `Both`. Recorded as a GPUI gap.
#[test]
fn option_as_meta_falls_back_to_both_sides_because_gpui_reports_no_side() {
    let mac = HostOs::MacOs;
    // Option+s types "ß" on a US layout.
    let event = translate(&key("s").alt().text("ß"), KeyEventKind::Press, mac).unwrap();
    assert_eq!(event.alt_side, AltSide::Unknown);
    assert_eq!((event.modifiers, event.text.as_deref()), (ALT, Some("ß")));

    let with = |setting| TerminalModes { option_as_meta: setting, ..TerminalModes::default() };
    assert_eq!(encode(&event, &with(OptionAsMeta::None)), "ß".as_bytes(), "Option composes");
    assert_eq!(encode(&event, &with(OptionAsMeta::Both)), b"\x1bs", "Option is Meta");
    assert_eq!(encode(&event, &with(OptionAsMeta::Left)), b"\x1bs", "unknown side: Meta");
    assert_eq!(encode(&event, &with(OptionAsMeta::Right)), b"\x1bs", "unknown side: Meta");

    // Under the kitty protocol a Meta Option is the Alt modifier; a composing one is text.
    let kitty_meta = TerminalModes { kitty_flags: 1, ..with(OptionAsMeta::Both) };
    assert_eq!(encode(&event, &kitty_meta), b"\x1b[115;3u");
    let kitty_compose = TerminalModes { kitty_flags: 1, ..with(OptionAsMeta::None) };
    assert_eq!(encode(&event, &kitty_compose), "ß".as_bytes());

    // Option+Up has no text: Option stays a modifier under every setting.
    let event = translate(&key("up").alt(), KeyEventKind::Press, mac).unwrap();
    assert_eq!(encode(&event, &with(OptionAsMeta::None)), b"\x1b[1;3A");
    // Command is Super: app-reserved by default, and without a legacy encoding.
    let event = translate(&key("c").platform(), KeyEventKind::Press, mac).unwrap();
    assert_eq!(event.modifiers, Modifiers::META);
    assert_eq!(encode(&event, &TerminalModes::default()), b"");
}

// ---- layouts without Latin letters -----------------------------------------------------------

/// On such a layout GPUI names the key by its US position and reports the typed letter in
/// `key_char` (`gpui/src/platform/keystroke.rs:22-27`). The letter is the key; the US
/// character is the kitty protocol's base-layout key.
#[test]
fn a_non_latin_letter_is_the_key_and_the_us_key_is_the_base_layout_key() {
    for host in [HostOs::Windows, HostOs::MacOs, HostOs::Linux] {
        let event = translate(&key("f").text("а"), KeyEventKind::Press, host).unwrap();
        assert_eq!(event.key, Key::Char('а'), "{host:?}");
        assert_eq!(event.base_layout_key, Some('f'));
        assert_eq!(encode(&event, &TerminalModes::default()), "а".as_bytes());
        assert_eq!(encode(&event, &kitty(15)), b"\x1b[1072::102u");

        let shifted = translate(&key("f").shift().text("А"), KeyEventKind::Press, host).unwrap();
        assert_eq!(shifted.key, Key::Char('а'), "the key is the unshifted letter");
        assert_eq!(encode(&shifted, &kitty(15)), b"\x1b[1072:1040:102;2u");

        // With Control there is no typed letter: the US key is the key, so Control+C works.
        let event = translate(&key("c").ctrl(), KeyEventKind::Press, host).unwrap();
        assert_eq!((event.key, event.base_layout_key), (Key::Char('c'), None));
        assert_eq!(encode(&event, &TerminalModes::default()), b"\x03");
    }
    // Caps Lock on a Latin layout types "A" on the key `a`: same letter, no base-layout key.
    let event = translate(&key("a").text("A"), KeyEventKind::Press, WIN).unwrap();
    assert_eq!((event.key, event.base_layout_key), (Key::Char('a'), None));
    // The result of a dead-key sequence follows the same rule: `é` typed on the key `e` is the
    // key `é` with `e` as the base-layout key.
    let event = translate(&key("e").text("é"), KeyEventKind::Press, WIN).unwrap();
    assert_eq!((event.key, event.base_layout_key), (Key::Char('é'), Some('e')));
}
