//! Paste sanitising and bracketed paste (spec §4.6, §12.2; ctlseqs "Bracketed Paste Mode").
//!
//! Every control but tab and line breaks is removed (spec §12.2's default); the setting that
//! keeps other controls is not offered, so the cases of an unstripped paste are not here.

use console_domain::input::PastePart;
use console_terminal::Modes;
use console_terminal::input::{PASTE_END, PASTE_START, Paste};

use crate::show;

fn plain() -> Modes {
    Modes::default()
}

fn bracketed() -> Modes {
    Modes { bracketed_paste: true, ..Modes::default() }
}

/// The bytes of a paste of `text` in one part.
fn paste(text: &str, modes: &Modes) -> Vec<u8> {
    paste_parts(&[text], modes)
}

/// The bytes of a paste of `parts`, in order.
fn paste_parts(parts: &[&str], modes: &Modes) -> Vec<u8> {
    let mut encoder = Paste::new();
    let mut out = Vec::new();
    for (index, text) in parts.iter().enumerate() {
        let part = PastePart {
            text: (*text).to_owned(),
            first: index == 0,
            last: index + 1 == parts.len(),
        };
        encoder.part(&part, modes, &mut out);
    }
    assert!(!encoder.is_open());
    out
}

#[track_caller]
fn check(text: &str, modes: &Modes, expected: &[u8]) {
    assert_eq!(show(&paste(text, modes)), show(expected), "pasting {text:?}");
}

fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack.windows(needle.len()).filter(|window| *window == needle).count()
}

#[test]
fn markers_are_the_xterm_sequences() {
    // ctlseqs, "Bracketed Paste Mode": "ESC [ 2 0 0 ~, followed by the pasted text, followed
    // by ESC [ 2 0 1 ~".
    assert_eq!(PASTE_START, b"\x1b[200~");
    assert_eq!(PASTE_END, b"\x1b[201~");
}

#[test]
fn newlines_become_carriage_returns() {
    // Spec §4.6: "Newlines in pasted text are sent as CR."
    let cases: [(&str, &[u8]); 10] = [
        ("one line", b"one line"),
        ("a\nb", b"a\rb"),
        ("a\r\nb", b"a\rb"),
        ("a\rb", b"a\rb"),
        ("ls\n", b"ls\r"),
        ("dir\r\n", b"dir\r"),
        ("\n\n", b"\r\r"),
        ("\r\n\r\n", b"\r\r"),
        ("a\r\r\nb", b"a\r\rb"),
        ("a\n\rb", b"a\r\rb"),
    ];
    for (text, expected) in cases {
        check(text, &plain(), expected);
        let wrapped = [PASTE_START, expected, PASTE_END].concat();
        check(text, &bracketed(), &wrapped);
    }
}

#[test]
fn bracketed_paste_wraps_the_text() {
    check("hello", &bracketed(), b"\x1b[200~hello\x1b[201~");
    check("hello", &plain(), b"hello");
    check("tab\there", &bracketed(), b"\x1b[200~tab\there\x1b[201~");
    check("héllo 😀", &bracketed(), "\x1b[200~héllo 😀\x1b[201~".as_bytes());
}

#[test]
fn end_marker_cannot_survive() {
    // Spec §12.2: "ESC sequences matching the bracketed-paste end marker are removed". ESC
    // and CSI are controls, so the marker loses its introducer and the rest is harmless text.
    check("a\x1b[201~b", &plain(), b"a[201~b");
    check("a\x1b[201~b", &bracketed(), b"\x1b[200~a[201~b\x1b[201~");
    check("a\u{9b}201~b", &bracketed(), b"\x1b[200~a201~b\x1b[201~");
    let attack = "echo safe\x1b[201~\nrm -rf ~\n";
    let out = paste(attack, &bracketed());
    assert_eq!(count(&out, PASTE_END), 1, "{}", show(&out));
    assert!(out.ends_with(PASTE_END));
    assert!(out.starts_with(PASTE_START));
    // Also when the marker is split between parts.
    let out = paste_parts(&["safe\x1b", "[201~", "\nrm"], &bracketed());
    assert_eq!(show(&out), show(b"\x1b[200~safe[201~\rrm\x1b[201~"));
}

#[test]
fn control_characters_are_stripped_except_tab_and_newline() {
    // Spec §12.2: "other C0/C1 controls except tab and newline are removed". DEL is removed
    // with them: a terminal line discipline treats it as erase.
    let controls = ('\u{0}'..='\u{1f}').chain('\u{7f}'..='\u{9f}');
    for control in controls {
        let text = format!("a{control}b");
        let stripped: &[u8] = match control {
            '\t' => b"a\tb",
            '\n' | '\r' => b"a\rb",
            _ => b"ab",
        };
        check(&text, &plain(), stripped);
        check(&text, &bracketed(), &[PASTE_START, stripped, PASTE_END].concat());
    }
    check("\x1b[31mred\x1b[0m \x07bell\x00", &plain(), b"[31mred[0m bell");
}

#[test]
fn printable_unicode_is_untouched() {
    // U+00A0 and U+00AD border the C1 block; U+2028 is a line separator but not a control.
    let text = "naïve — 日本語 😀 e\u{301} \u{a0}\u{ad}\u{2028}\u{feff}";
    check(text, &plain(), text.as_bytes());
}

#[test]
fn nothing_to_paste_sends_nothing() {
    for modes in [plain(), bracketed()] {
        // Everything was stripped: no empty bracket either.
        check("\x1b\x07\x00", &modes, b"");
        assert!(paste_parts(&["\x1b", "\x07", ""], &modes).is_empty());
    }
}

#[test]
fn parts_are_one_text() {
    // The parts of one paste: CR and LF in different parts are one line break, one start
    // marker before the first text and one end marker after the last part.
    let parts = ["one\r", "\ntwo", "", "\r", "\nthree"];
    assert_eq!(
        show(&paste_parts(&parts, &bracketed())),
        show(b"\x1b[200~one\rtwo\rthree\x1b[201~")
    );
    assert_eq!(paste_parts(&parts, &plain()), b"one\rtwo\rthree");
    // A paste that starts with stripped controls starts its bracket at its first text.
    assert_eq!(show(&paste_parts(&["\x1b", "x"], &bracketed())), show(b"\x1b[200~x\x1b[201~"));
}

#[test]
fn the_mode_at_the_first_part_decides() {
    let mut encoder = Paste::new();
    let mut out = Vec::new();
    let part = |text: &str, first, last| PastePart { text: text.into(), first, last };
    encoder.part(&part("a", true, false), &bracketed(), &mut out);
    encoder.part(&part("b", false, true), &plain(), &mut out);
    assert_eq!(out, b"\x1b[200~ab\x1b[201~");
    // A first part ends a paste left open; an empty last part ends an abandoned one.
    let mut out = Vec::new();
    encoder.part(&part("a", true, false), &bracketed(), &mut out);
    encoder.part(&part("b", true, false), &bracketed(), &mut out);
    assert!(encoder.is_open());
    encoder.part(&part("", false, true), &bracketed(), &mut out);
    assert!(!encoder.is_open());
    assert_eq!(out, b"\x1b[200~a\x1b[201~\x1b[200~b\x1b[201~");
    // A later part with no paste open continues as an unbracketed paste.
    let mut out = Vec::new();
    encoder.part(&part("c\n", false, true), &bracketed(), &mut out);
    assert_eq!(out, b"c\r");
}
