//! Test group 7: paste sanitisation and bracketed paste (spec §13.2 "Paste", spec §7.4;
//! ctlseqs "Bracketed Paste Mode").

use console_input::{
    PASTE_END, PASTE_START, PasteOptions, TerminalModes, encode_paste, paste_needs_confirmation,
};

use crate::show;

const STRIP: PasteOptions = PasteOptions { strip_controls: true };
const KEEP: PasteOptions = PasteOptions { strip_controls: false };

fn plain() -> TerminalModes {
    TerminalModes::default()
}

fn bracketed() -> TerminalModes {
    TerminalModes { bracketed_paste: true, ..TerminalModes::default() }
}

fn paste(text: &str, modes: &TerminalModes, opts: &PasteOptions) -> Vec<u8> {
    let mut out = Vec::new();
    encode_paste(text, modes, opts, &mut out);
    out
}

#[track_caller]
fn check(text: &str, modes: &TerminalModes, opts: &PasteOptions, expected: &[u8]) {
    assert_eq!(show(&paste(text, modes, opts)), show(expected), "pasting {text:?}");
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
fn stripping_controls_is_the_default() {
    // Spec §13.2: the stripping is a setting; it defaults to on.
    assert_eq!(PasteOptions::default(), STRIP);
}

#[test]
fn newlines_become_carriage_returns() {
    // Spec §7.4: "Newlines in pasted text are sent as CR on every platform, as a keyboard
    // would".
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
        for opts in [STRIP, KEEP] {
            check(text, &plain(), &opts, expected);
            let wrapped = [PASTE_START, expected, PASTE_END].concat();
            check(text, &bracketed(), &opts, &wrapped);
        }
    }
}

#[test]
fn bracketed_paste_wraps_the_text() {
    check("hello", &bracketed(), &STRIP, b"\x1b[200~hello\x1b[201~");
    check("hello", &plain(), &STRIP, b"hello");
    check("tab\there", &bracketed(), &STRIP, b"\x1b[200~tab\there\x1b[201~");
    check("héllo 😀", &bracketed(), &KEEP, "\x1b[200~héllo 😀\x1b[201~".as_bytes());
}

#[test]
fn embedded_end_marker_is_removed() {
    // Spec §13.2: "strip ESC sequences matching the bracketed-paste end marker from pasted
    // text". With control stripping off, everything else is kept.
    let cases: [(&str, &[u8]); 9] = [
        ("a\x1b[201~b", b"ab"),
        ("\x1b[201~", b""),
        ("safe\x1b[201~\nrm -rf ~\n", b"safe\rrm -rf ~\r"),
        ("\x1b[201~\x1b[201~x\x1b[201~", b"x"),
        // Removing one marker must not assemble another from the text around it.
        ("\x1b[20\x1b[201~1~evil", b"evil"),
        ("\x1b\x1b[201~[201~evil", b"evil"),
        ("\x1b[2\x1b[20\x1b[201~1~01~evil", b"evil"),
        // The 8-bit CSI (U+009B) form of the marker, alone and nested with the 7-bit form.
        ("a\u{9b}201~b", b"ab"),
        ("\x1b[2\u{9b}201~01~evil", b"evil"),
    ];
    for (text, expected) in cases {
        check(text, &plain(), &KEEP, expected);
        let wrapped: Vec<u8> = if expected.is_empty() {
            Vec::new()
        } else {
            [PASTE_START, expected, PASTE_END].concat()
        };
        check(text, &bracketed(), &KEEP, &wrapped);
    }
    // Other escape sequences survive when stripping is off, including the start marker and
    // near misses of the end marker.
    for text in ["\x1b[200~x", "\x1b[31mred\x1b[0m", "\x1b[201x", "\x1b[202~", "[201~", "\x1b201~"]
    {
        check(text, &plain(), &KEEP, text.as_bytes());
    }
}

#[test]
fn end_marker_cannot_survive_control_stripping_either() {
    // ESC is a C0 control, so with stripping on the marker loses its introducer and the rest
    // is harmless text.
    check("a\x1b[201~b", &plain(), &STRIP, b"a[201~b");
    check("a\x1b[201~b", &bracketed(), &STRIP, b"\x1b[200~a[201~b\x1b[201~");
    check("a\u{9b}201~b", &bracketed(), &STRIP, b"\x1b[200~a201~b\x1b[201~");
    let attack = "echo safe\x1b[201~\nrm -rf ~\n";
    for opts in [STRIP, KEEP] {
        let out = paste(attack, &bracketed(), &opts);
        assert_eq!(count(&out, PASTE_END), 1, "{}", show(&out));
        assert!(out.ends_with(PASTE_END));
        assert!(out.starts_with(PASTE_START));
    }
}

#[test]
fn control_characters_are_stripped_except_tab_and_newline() {
    // Spec §13.2: "strip other C0/C1 controls except tab/newline (setting)". DEL is stripped
    // with them: a terminal line discipline treats it as erase.
    let controls = ('\u{0}'..='\u{1f}').chain('\u{7f}'..='\u{9f}');
    for control in controls {
        let text = format!("a{control}b");
        let stripped: &[u8] = match control {
            '\t' => b"a\tb",
            '\n' | '\r' => b"a\rb",
            _ => b"ab",
        };
        check(&text, &plain(), &STRIP, stripped);
        check(&text, &bracketed(), &STRIP, &[PASTE_START, stripped, PASTE_END].concat());
        // Setting off: kept as is, apart from the newline rule.
        let kept = match control {
            '\n' => "a\rb".to_string(),
            _ => text.clone(),
        };
        check(&text, &plain(), &KEEP, kept.as_bytes());
        check(&text, &bracketed(), &KEEP, &[PASTE_START, kept.as_bytes(), PASTE_END].concat());
    }
    check("\x1b[31mred\x1b[0m \x07bell\x00", &plain(), &STRIP, b"[31mred[0m bell");
}

#[test]
fn printable_unicode_is_untouched() {
    // U+00A0 and U+00AD border the C1 block; U+2028 is a line separator but not a control.
    let text = "naïve — 日本語 😀 e\u{301} \u{a0}\u{ad}\u{2028}\u{feff}";
    for opts in [STRIP, KEEP] {
        check(text, &plain(), &opts, text.as_bytes());
    }
}

#[test]
fn nothing_to_paste_sends_nothing() {
    for modes in [plain(), bracketed()] {
        for opts in [STRIP, KEEP] {
            check("", &modes, &opts, b"");
        }
        // Everything was stripped: no empty bracket either.
        check("\x1b\x07\x00", &modes, &STRIP, b"");
        check("\x1b[201~", &modes, &KEEP, b"");
    }
}

#[test]
fn output_is_appended_and_earlier_bytes_are_never_changed() {
    let mut out = b"abc".to_vec();
    encode_paste("x\ny", &bracketed(), &STRIP, &mut out);
    assert_eq!(out, b"abc\x1b[200~x\ry\x1b[201~");

    // Only this paste's payload is examined: bytes already queued stay as they are.
    let mut out = b"\x1b[201".to_vec();
    encode_paste("~", &bracketed(), &KEEP, &mut out);
    assert_eq!(out, b"\x1b[201\x1b[200~~\x1b[201~");

    let mut out = b"queued".to_vec();
    encode_paste("\x1b[201~", &bracketed(), &KEEP, &mut out);
    assert_eq!(out, b"queued");
}

#[test]
fn confirmation_is_needed_for_multi_line_text_without_bracketed_paste() {
    // Spec §7.4: "Console warns before pasting multi-line text into a shell prompt without
    // bracketed paste".
    let multi_line = ["a\nb", "a\r\nb", "a\rb", "ls\n", "\n", "one\ntwo\nthree"];
    let single_line = ["", "ls -la", "tab\tseparated", "esc\x1b[201~"];
    for text in multi_line {
        assert!(paste_needs_confirmation(text, &plain()), "{text:?}");
        assert!(!paste_needs_confirmation(text, &bracketed()), "{text:?}");
    }
    for text in single_line {
        assert!(!paste_needs_confirmation(text, &plain()), "{text:?}");
        assert!(!paste_needs_confirmation(text, &bracketed()), "{text:?}");
    }
}
