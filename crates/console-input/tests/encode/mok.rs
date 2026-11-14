//! Test group 2: xterm modifyOtherKeys levels 1 and 2.
//!
//! The tables are rows of the modified-keys US PC-105 table
//! (<https://invisible-island.net/xterm/modified-keys-us-pc105.html>), columns "Mode 1" and
//! "Mode 2", in the page's modifier order `----`, `s---`, `-a--`, `sa--`, `--c-`, `s-c-`,
//! `-ac-`, `sac-`. `Esc(code)` stands for `CSI 27 ; m ; code ~` with `m` the column's modifier
//! parameter; `Raw(bytes)` for a cell where the page shows the key's ordinary bytes.
//!
//! Two documented differences from the page's cells:
//! - Where the page shows ordinary bytes together with Alt (only the Backspace row at level 1),
//!   this encoder sends its legacy Alt encoding, an ESC prefix (ctlseqs, "Alt and Meta Keys").
//!   The page's script does not model `metaSendsEscape`.
//! - The page shows `\b` for Backspace because that is xterm's default for the key; this
//!   encoder's Backspace is DEL (0x7f) and Control+Backspace is 0x08 (kitty, "Legacy functional
//!   keys", table "C0 controls"), and the reported code is 127 accordingly.

use console_input::{Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, TerminalModes};

use crate::{A, C, M, NONE, S, ch, check, check_str, key, layout_key, press, sac_combinations};

fn level(n: u8) -> TerminalModes {
    TerminalModes { modify_other_keys: n, ..TerminalModes::default() }
}

#[derive(Clone, Copy)]
enum Cell {
    Raw(&'static [u8]),
    Esc(u32),
}
use Cell::{Esc, Raw};

fn expect(cell: Cell, mods: Modifiers) -> Vec<u8> {
    match cell {
        Raw(bytes) => bytes.to_vec(),
        Esc(code) => {
            let m = 1 + u32::from(mods.shift) + 2 * u32::from(mods.alt) + 4 * u32::from(mods.ctrl);
            format!("\x1b[27;{m};{code}~").into_bytes()
        }
    }
}

#[track_caller]
fn check_row(make: &dyn Fn(Modifiers) -> KeyEvent, mode1: [Cell; 8], mode2: [Cell; 8]) {
    for (index, mods) in sac_combinations().into_iter().enumerate() {
        let event = make(mods);
        check(&event, &level(1), Some(&expect(mode1[index], mods)));
        check(&event, &level(2), Some(&expect(mode2[index], mods)));
    }
}

#[test]
fn character_keys() {
    // Row XK_a: Mode 1 `--**--**`, Mode 2 `-*******`.
    check_row(
        &|m| layout_key('a', 'A', m),
        [Raw(b"a"), Raw(b"A"), Esc(97), Esc(65), Raw(b"\x01"), Raw(b"\x01"), Esc(97), Esc(65)],
        [Raw(b"a"), Esc(65), Esc(97), Esc(65), Esc(97), Esc(65), Esc(97), Esc(65)],
    );
    // Row XK_i (Control+i is the tab character at level 1).
    check_row(
        &|m| layout_key('i', 'I', m),
        [Raw(b"i"), Raw(b"I"), Esc(105), Esc(73), Raw(b"\t"), Raw(b"\t"), Esc(105), Esc(73)],
        [Raw(b"i"), Esc(73), Esc(105), Esc(73), Esc(105), Esc(73), Esc(105), Esc(73)],
    );
    // Row XK_bracketleft: Mode 1 `--**--**`, Mode 2 `-*******`.
    check_row(
        &|m| layout_key('[', '{', m),
        [Raw(b"["), Raw(b"{"), Esc(91), Esc(123), Raw(b"\x1b"), Raw(b"\x1b"), Esc(91), Esc(123)],
        [Raw(b"["), Esc(123), Esc(91), Esc(123), Esc(91), Esc(123), Esc(91), Esc(123)],
    );
    // Row XK_asciitilde (a key whose unshifted character is `~`).
    check_row(
        &|m| layout_key('~', '~', m),
        [Raw(b"~"), Raw(b"~"), Esc(126), Esc(126), Raw(b"\x1e"), Raw(b"\x1e"), Esc(126), Esc(126)],
        [Raw(b"~"), Esc(126), Esc(126), Esc(126), Esc(126), Esc(126), Esc(126), Esc(126)],
    );
    // Row XK_at (a key whose unshifted character is `@`).
    check_row(
        &|m| layout_key('@', '@', m),
        [Raw(b"@"), Raw(b"@"), Esc(64), Esc(64), Raw(b"\0"), Raw(b"\0"), Esc(64), Esc(64)],
        [Raw(b"@"), Esc(64), Esc(64), Esc(64), Esc(64), Esc(64), Esc(64), Esc(64)],
    );
}

#[test]
fn digit_and_punctuation_keys() {
    // Row XK_1: `--******` at both levels (Control+1 has no C0 mapping).
    let one = [Raw(b"1"), Raw(b"!"), Esc(49), Esc(33), Esc(49), Esc(33), Esc(49), Esc(33)];
    check_row(&|m| layout_key('1', '!', m), one, one);
    // Row XK_2: Mode 1 `--**--**` (Control+2 and Control+@ are NUL), Mode 2 `--******`.
    check_row(
        &|m| layout_key('2', '@', m),
        [Raw(b"2"), Raw(b"@"), Esc(50), Esc(64), Raw(b"\0"), Raw(b"\0"), Esc(50), Esc(64)],
        [Raw(b"2"), Raw(b"@"), Esc(50), Esc(64), Esc(50), Esc(64), Esc(50), Esc(64)],
    );
    // Row XK_3: Mode 1 `--**-***` (Control+3 is ESC, Control+# has no mapping).
    check_row(
        &|m| layout_key('3', '#', m),
        [Raw(b"3"), Raw(b"#"), Esc(51), Esc(35), Raw(b"\x1b"), Esc(35), Esc(51), Esc(35)],
        [Raw(b"3"), Raw(b"#"), Esc(51), Esc(35), Esc(51), Esc(35), Esc(51), Esc(35)],
    );
    // Row XK_8: Mode 1 `--**-***` (Control+8 is DEL).
    check_row(
        &|m| layout_key('8', '*', m),
        [Raw(b"8"), Raw(b"*"), Esc(56), Esc(42), Raw(b"\x7f"), Esc(42), Esc(56), Esc(42)],
        [Raw(b"8"), Raw(b"*"), Esc(56), Esc(42), Esc(56), Esc(42), Esc(56), Esc(42)],
    );
    // Row XK_slash: Mode 1 `--**-***` (Control+/ is 0x1f; Control+? is an escape sequence).
    check_row(
        &|m| layout_key('/', '?', m),
        [Raw(b"/"), Raw(b"?"), Esc(47), Esc(63), Raw(b"\x1f"), Esc(63), Esc(47), Esc(63)],
        [Raw(b"/"), Raw(b"?"), Esc(47), Esc(63), Esc(47), Esc(63), Esc(47), Esc(63)],
    );
    // Row XK_question (a key whose unshifted character is `?`): `--******`.
    let question = [Raw(b"?"), Raw(b"?"), Esc(63), Esc(63), Esc(63), Esc(63), Esc(63), Esc(63)];
    check_row(&|m| layout_key('?', '?', m), question, question);
    // Row XK_brokenbar (U+00A6): `--******`, the code is the Unicode value.
    let bar = "¦".as_bytes();
    let broken_bar: [Cell; 8] = [
        Raw(b"\xc2\xa6"),
        Raw(b"\xc2\xa6"),
        Esc(166),
        Esc(166),
        Esc(166),
        Esc(166),
        Esc(166),
        Esc(166),
    ];
    assert_eq!(bar, b"\xc2\xa6");
    check_row(&|m| layout_key('¦', '¦', m), broken_bar, broken_bar);
}

#[test]
fn space_tab_enter_escape_backspace() {
    // Row XK_space: Mode 1 `--**--**`, Mode 2 `-*******`.
    check_row(
        &|m| press(Key::Space, m),
        [Raw(b" "), Raw(b" "), Esc(32), Esc(32), Raw(b"\0"), Raw(b"\0"), Esc(32), Esc(32)],
        [Raw(b" "), Esc(32), Esc(32), Esc(32), Esc(32), Esc(32), Esc(32), Esc(32)],
    );
    // Row XK_Tab, with the Shift cell of level 1 taken from ctlseqs, "Alt and Meta Keys":
    // level 2 sends "CSI 27;2;9~ rather than CSI Z", so level 1 still sends `CSI Z`.
    check_row(
        &|m| press(Key::Tab, m),
        [Raw(b"\t"), Raw(b"\x1b[Z"), Esc(9), Esc(9), Esc(9), Esc(9), Esc(9), Esc(9)],
        [Raw(b"\t"), Esc(9), Esc(9), Esc(9), Esc(9), Esc(9), Esc(9), Esc(9)],
    );
    // Row XK_Return: `-*******` at both levels.
    let enter = [Raw(b"\r"), Esc(13), Esc(13), Esc(13), Esc(13), Esc(13), Esc(13), Esc(13)];
    check_row(&|m| press(Key::Enter, m), enter, enter);
    // Row XK_Escape: Mode 1 `--**--**`, Mode 2 `-*******`.
    check_row(
        &|m| press(Key::Escape, m),
        [
            Raw(b"\x1b"),
            Raw(b"\x1b"),
            Esc(27),
            Esc(27),
            Raw(b"\x1b"),
            Raw(b"\x1b"),
            Esc(27),
            Esc(27),
        ],
        [Raw(b"\x1b"), Esc(27), Esc(27), Esc(27), Esc(27), Esc(27), Esc(27), Esc(27)],
    );
    // Row XK_BackSpace: Mode 1 all ordinary bytes, Mode 2 `-***-***` (see the module comment
    // for the bytes and the code).
    check_row(
        &|m| press(Key::Backspace, m),
        [
            Raw(b"\x7f"),
            Raw(b"\x7f"),
            Raw(b"\x1b\x7f"),
            Raw(b"\x1b\x7f"),
            Raw(b"\x08"),
            Raw(b"\x08"),
            Raw(b"\x1b\x08"),
            Raw(b"\x1b\x08"),
        ],
        [Raw(b"\x7f"), Esc(127), Esc(127), Esc(127), Raw(b"\x08"), Esc(127), Esc(127), Esc(127)],
    );
}

#[test]
fn documented_examples() {
    // ctlseqs, "Alt and Meta Keys".
    // "When modifyOtherKeys is set to 1 … alt-Tab sends CSI 2 7 ; 3 ; 9 ~".
    check_str(&press(Key::Tab, A), &level(1), "\x1b[27;3;9~");
    // "When modifyOtherKeys is set to 2 … shift-Tab sends CSI 2 7 ; 2 ; 9 ~ rather than CSI Z".
    check_str(&press(Key::Tab, S), &level(2), "\x1b[27;2;9~");
    check_str(&press(Key::Tab, S), &level(1), "\x1b[Z");
}

#[test]
fn super_is_reported_like_alt() {
    // ctlseqs: at level 1 "other modifiers (such as alt- and meta-modifiers) cause ordinary
    // keys to be encoded as if they were function-keys"; parameter 9 is Meta ("PC-Style
    // Function Keys").
    check_str(&ch('v', M), &level(1), "\x1b[27;9;118~");
    check_str(&ch('v', M | S), &level(2), "\x1b[27;10;86~");
    check_str(&press(Key::Enter, M), &level(1), "\x1b[27;9;13~");
}

#[test]
fn keys_that_stay_legacy() {
    // The table marks these rows "cursor", "edit-key", "func-key", and "keypad" at every
    // level: they are not "other" keys.
    let keys = [
        Key::Up,
        Key::Left,
        Key::Home,
        Key::End,
        Key::Insert,
        Key::Delete,
        Key::PageUp,
        Key::PageDown,
        Key::F(1),
        Key::F(5),
        Key::F(12),
        Key::Keypad(KeypadKey::Digit(5)),
        Key::Keypad(KeypadKey::Enter),
        Key::Keypad(KeypadKey::Home),
        Key::Keypad(KeypadKey::Add),
    ];
    let legacy = TerminalModes::default();
    for key_code in keys {
        for mods in sac_combinations() {
            let event = press(key_code, mods);
            let expected = key(&event, &legacy);
            for n in [1, 2] {
                check(&event, &level(n), expected.as_deref());
            }
        }
    }
    // Unmodified "other" keys, and keys with only a lock engaged, are legacy too.
    for n in [1, 2] {
        check_str(&ch('a', NONE).with_text("a"), &level(n), "a");
        check_str(&ch('a', Modifiers::CAPS_LOCK).with_text("A"), &level(n), "A");
        check_str(&press(Key::Enter, Modifiers::NUM_LOCK), &level(n), "\r");
        check_str(&press(Key::Tab, NONE), &level(n), "\t");
        check_str(&press(Key::Escape, NONE), &level(n), "\x1b");
        check_str(&press(Key::Backspace, NONE), &level(n), "\x7f");
    }
    // Shift on a key outside `@`..`~` is consumed at level 2 (rows `--******`), also for
    // letters outside ASCII.
    check_str(&ch('é', S).with_text("É"), &level(2), "É");
    check_str(&ch('ф', S).with_text("Ф"), &level(2), "Ф");
}

#[test]
fn levels_above_two_behave_like_two() {
    for n in [3, 4, 255] {
        check_str(&ch('a', C), &level(n), "\x1b[27;5;97~");
        check_str(&ch('a', NONE), &level(n), "a");
    }
}

#[test]
fn release_is_silent_and_repeat_is_a_press() {
    for n in [1, 2] {
        let event = ch('a', C | A);
        check_str(&event.clone().with_kind(KeyEventKind::Repeat), &level(n), "\x1b[27;7;97~");
        check(&event.with_kind(KeyEventKind::Release), &level(n), None);
    }
}

#[test]
fn application_modes_do_not_change_other_keys() {
    let modes = TerminalModes { app_cursor: true, app_keypad: true, ..level(2) };
    check_str(&ch('x', C), &modes, "\x1b[27;5;120~");
    check_str(&press(Key::Up, NONE), &modes, "\x1bOA");
    check_str(&press(Key::Keypad(KeypadKey::Digit(1)), NONE), &modes, "\x1bOq");
}
