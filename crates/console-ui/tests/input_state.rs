//! The input state machine without a window (spec §7.4, §5.7, §13.2 "Paste"): which path
//! sends a key's text, dead keys and input methods, paste, mouse reports, focus reports.
//!
//! `InputState` is pure, so these tests play the part of the platform: [`Sim::press`] does
//! what each GPUI backend does with a key press (the key-down event first; then, if no
//! listener stopped it and the backend delivers text for it, the text through the input
//! handler). The same sequences run against the real element and the headless test platform
//! in `input_element.rs`.

use console_input::{
    MouseMode, OptionAsMeta, PASTE_END, PASTE_START, PasteOptions, TerminalModes, kitty_flags,
};
use console_ui::input::{
    Disposition, GridGeometry, HostOs, InputOptions, InputState, PasteOutcome, PasteRisk,
    PointerAt, cell_at, nearest_cell,
};
use gpui::{
    Capslock, KeyDownEvent, KeyUpEvent, Keystroke, ModifiersChangedEvent, MouseButton,
    NavigationDirection, Pixels, Point, ScrollDelta, point, px, size,
};
use proptest::prelude::*;

const HOSTS: [HostOs; 3] = [HostOs::Windows, HostOs::MacOs, HostOs::Linux];

fn keystroke(key: &str, key_char: Option<&str>) -> Keystroke {
    Keystroke {
        modifiers: gpui::Modifiers::default(),
        key: key.to_owned(),
        key_char: key_char.map(str::to_owned),
    }
}

fn down(keystroke: Keystroke) -> KeyDownEvent {
    KeyDownEvent { keystroke, is_held: false, prefer_character_input: false }
}

/// A character key that types `text`.
fn typed(key: &str, text: &str) -> KeyDownEvent {
    down(keystroke(key, Some(text)))
}

/// A key without text.
fn named(key: &str) -> KeyDownEvent {
    down(keystroke(key, None))
}

fn with(mut event: KeyDownEvent, f: impl FnOnce(&mut gpui::Modifiers)) -> KeyDownEvent {
    f(&mut event.keystroke.modifiers);
    event
}

fn kitty(flags: u8) -> TerminalModes {
    TerminalModes { kitty_flags: flags, ..TerminalModes::default() }
}

/// What one key press sent, and from where.
#[derive(Debug, PartialEq, Eq)]
struct Sent {
    /// Bytes from the key path (`InputState::key_down`).
    key: Vec<u8>,
    /// Bytes from the text path (`InputState::commit_text`).
    text: Vec<u8>,
}

impl Sent {
    fn key(bytes: &[u8]) -> Self {
        Self { key: bytes.to_vec(), text: Vec::new() }
    }
    fn text(text: &str) -> Self {
        Self { key: Vec::new(), text: text.as_bytes().to_vec() }
    }
    fn nothing() -> Self {
        Self { key: Vec::new(), text: Vec::new() }
    }
}

/// A terminal's input state driven the way a GPUI backend drives it.
struct Sim {
    host: HostOs,
    state: InputState,
}

impl Sim {
    fn new(host: HostOs, modes: TerminalModes) -> Self {
        Self::with_options(host, modes, InputOptions::default())
    }

    fn with_options(host: HostOs, modes: TerminalModes, options: InputOptions) -> Self {
        let mut state = InputState::new(host, options);
        state.set_modes(modes);
        Self { host, state }
    }

    /// The backend's handling of a key press. A stopped key-down delivers no text; a dead key
    /// delivers none either (Windows posts `WM_DEADCHAR`, which GPUI ignores).
    fn press(&mut self, event: &KeyDownEvent) -> Sent {
        let mut key = Vec::new();
        let disposition = self.state.key_down(event, &mut key);
        assert_eq!(
            disposition == Disposition::Handled,
            !key.is_empty(),
            "a key-down is stopped exactly when the key path sent it: {event:?}"
        );
        let mut text = Vec::new();
        if disposition == Disposition::Unhandled
            && self.host.delivers_text(&event.keystroke)
            && !self.host.is_dead_key(event)
        {
            let key_char = event.keystroke.key_char.as_deref().expect("delivered text exists");
            self.state.commit_text(key_char, &mut text);
        }
        Sent { key, text }
    }

    /// A key-down that reaches the key listeners and nothing else: the input method or the
    /// layout keeps the key's text.
    fn key_down_only(&mut self, event: &KeyDownEvent) -> Vec<u8> {
        let mut out = Vec::new();
        self.state.key_down(event, &mut out);
        out
    }

    fn release(&mut self, event: &KeyDownEvent) -> Vec<u8> {
        let mut out = Vec::new();
        self.state.key_up(&KeyUpEvent { keystroke: event.keystroke.clone() }, &mut out);
        out
    }

    fn commit(&mut self, text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        self.state.commit_text(text, &mut out);
        out
    }
}

// ---- one source of text: plain characters ----------------------------------------------------

#[test]
fn a_plain_character_is_sent_once_by_the_text_path() {
    for host in HOSTS {
        for modes in [TerminalModes::default(), kitty(1), kitty(3)] {
            let mut sim = Sim::new(host, modes);
            assert_eq!(sim.press(&typed("a", "a")), Sent::text("a"), "{host:?}");
            let shift_a = with(typed("a", "A"), |m| m.shift = true);
            assert_eq!(sim.press(&shift_a), Sent::text("A"), "{host:?}");
            assert_eq!(sim.press(&typed("space", " ")), Sent::text(" "), "{host:?}");
            assert_eq!(sim.press(&typed("ö", "ö")), Sent::text("ö"), "{host:?}");
            assert_eq!(sim.release(&typed("a", "a")), b"", "a text key has no release");
        }
    }
}

#[test]
fn a_character_that_a_keyboard_mode_encodes_is_sent_once_by_the_key_path() {
    for host in HOSTS {
        // Kitty report-all-keys: every key is an escape sequence.
        let mut sim = Sim::new(host, kitty(15));
        assert_eq!(sim.press(&typed("a", "a")), Sent::key(b"\x1b[97u"), "{host:?}");
        assert_eq!(sim.release(&typed("a", "a")), b"\x1b[97;1:3u");
        // modifyOtherKeys 2: Shift+letter is an escape sequence, the plain letter is not.
        let mok = TerminalModes { modify_other_keys: 2, ..TerminalModes::default() };
        let mut sim = Sim::new(host, mok);
        let shift_a = with(typed("a", "A"), |m| m.shift = true);
        assert_eq!(sim.press(&shift_a), Sent::key(b"\x1b[27;2;65~"), "{host:?}");
        assert_eq!(sim.press(&typed("a", "a")), Sent::text("a"), "{host:?}");
    }
}

#[test]
fn keys_without_text_and_chords_are_sent_once_by_the_key_path() {
    for host in HOSTS {
        let mut sim = Sim::new(host, TerminalModes::default());
        assert_eq!(sim.press(&named("enter")), Sent::key(b"\r"), "{host:?}");
        assert_eq!(sim.press(&named("up")), Sent::key(b"\x1b[A"), "{host:?}");
        assert_eq!(sim.press(&named("f5")), Sent::key(b"\x1b[15~"), "{host:?}");
        let ctrl_c = with(named("c"), |m| m.control = true);
        assert_eq!(sim.press(&ctrl_c), Sent::key(b"\x03"), "{host:?}");
        // A key the terminal has no notion of is left alone and sends nothing.
        assert_eq!(sim.press(&named("back")), Sent::nothing(), "{host:?}");
        // Super has no legacy encoding: nothing from either path.
        let super_a = with(named("a"), |m| m.platform = true);
        assert_eq!(sim.press(&super_a), Sent::nothing(), "{host:?}");
    }
    // macOS reports Enter and Tab with a control character as their text: still keys.
    let mut sim = Sim::new(HostOs::MacOs, TerminalModes::default());
    assert_eq!(sim.press(&typed("enter", "\n")), Sent::key(b"\r"));
    assert_eq!(sim.press(&typed("tab", "\t")), Sent::key(b"\t"));
}

/// The lost-key cases: a key whose bytes equal its text, but for which the backend delivers no
/// text, must not be left to the text path.
#[test]
fn a_key_the_platform_delivers_no_text_for_is_never_left_to_the_text_path() {
    // Windows: Alt+a is `WM_SYSKEYDOWN`; its `WM_SYSCHAR` never reaches the input handler.
    let alt_a = with(typed("a", "a"), |m| m.alt = true);
    let mut sim = Sim::new(HostOs::Windows, TerminalModes::default());
    assert_eq!(sim.press(&alt_a), Sent::key(b"\x1ba"));

    // Linux inserts text only when no modifier but Shift is held. With Option-as-Meta off the
    // encoder says Alt+a is the text "a": it must come from the key path.
    let composing = InputOptions { option_as_meta: OptionAsMeta::None, ..InputOptions::default() };
    let mut sim = Sim::with_options(HostOs::Linux, TerminalModes::default(), composing);
    assert_eq!(sim.press(&alt_a), Sent::key(b"a"));

    // macOS does deliver text for Option+key: a composing Option goes to the text path, which
    // is what lets Option+e start its dead-key composition.
    let option_s = with(typed("s", "ß"), |m| m.alt = true);
    let mut sim = Sim::with_options(HostOs::MacOs, TerminalModes::default(), composing);
    assert_eq!(sim.press(&option_s), Sent::text("ß"));
    // Option as Meta: the key path, and no text.
    let mut sim = Sim::new(HostOs::MacOs, TerminalModes::default());
    assert_eq!(sim.press(&option_s), Sent::key(b"\x1bs"));
}

#[test]
fn a_held_key_repeats_on_the_path_its_press_took() {
    let mut sim = Sim::new(HostOs::Windows, kitty(3));
    let mut repeat = typed("a", "a");
    repeat.is_held = true;
    assert_eq!(sim.press(&repeat), Sent::text("a"));
    let mut repeat = named("up");
    repeat.is_held = true;
    assert_eq!(sim.press(&repeat), Sent::key(b"\x1b[1;1:2A"));
}

// ---- AltGr (STATUS F-14) -----------------------------------------------------------------

fn alt_gr(key: &str, produced: &str) -> KeyDownEvent {
    let mut event = with(typed(key, produced), |m| {
        m.control = true;
        m.alt = true;
    });
    // `gpui_windows/src/events.rs:1717`: the character depends on the held modifiers.
    event.prefer_character_input = true;
    event
}

#[test]
fn altgr_text_is_delivered_exactly_once_in_every_keyboard_mode() {
    for (key, produced) in [("q", "@"), ("a", "ą"), ("e", "€")] {
        let event = alt_gr(key, produced);
        for flags in 0..=kitty_flags::ALL {
            for modify_other_keys in [0, 1, 2] {
                let modes = TerminalModes { modify_other_keys, ..kitty(flags) };
                let mut sim = Sim::new(HostOs::Windows, modes);
                let sent = sim.press(&event);
                let all_keys = flags & kitty_flags::REPORT_ALL_KEYS != 0;
                let with_text = flags & kitty_flags::REPORT_TEXT != 0;
                if all_keys && with_text {
                    // The report carries the text: `CSI key ; ; text u`, no Control, no Alt.
                    let report = String::from_utf8(sent.key.clone()).unwrap();
                    let code_point = u32::from(produced.chars().next().unwrap());
                    assert!(report.ends_with(&format!(";;{code_point}u")), "{report:?}");
                    assert_eq!(sent.text, b"");
                } else {
                    // Everywhere else, also under report-all-keys without associated text
                    // (F-14), the character arrives as plain text.
                    assert_eq!(
                        sent,
                        Sent::text(produced),
                        "flags {flags}, mok {modify_other_keys}"
                    );
                }
            }
        }
    }
}

#[test]
fn control_alt_stays_a_chord_without_a_character_or_when_altgr_is_off() {
    let chord = with(named("q"), |m| {
        m.control = true;
        m.alt = true;
    });
    let mut sim = Sim::new(HostOs::Windows, TerminalModes::default());
    assert_eq!(sim.press(&chord), Sent::key(b"\x1b\x11"));

    let options = InputOptions { altgr_is_text: false, ..InputOptions::default() };
    let mut sim = Sim::with_options(HostOs::Windows, TerminalModes::default(), options);
    assert_eq!(sim.press(&alt_gr("q", "@")), Sent::key(b"\x1b\x11"), "sent once, as the chord");
}

// ---- dead keys -------------------------------------------------------------------------------

/// A dead key as `gpui_windows` reports it (`events.rs:1668-1675`): the accent as `key_char`
/// and `prefer_character_input`.
fn windows_dead_key(accent: &str) -> KeyDownEvent {
    let mut event = typed(accent, accent);
    event.prefer_character_input = true;
    event
}

#[test]
fn windows_dead_key_sequence_sends_the_composed_character_once() {
    for modes in [TerminalModes::default(), kitty(1), kitty(15), kitty(31)] {
        let mut sim = Sim::new(HostOs::Windows, modes);
        let (accent, e) = (windows_dead_key("´"), typed("e", "é"));
        assert_eq!(sim.press(&accent), Sent::nothing(), "the dead key alone sends nothing");
        assert_eq!(sim.release(&accent), b"");
        // `ToUnicode` already reports the composed character for the second key.
        assert_eq!(sim.press(&e), Sent::text("é"), "kitty flags {}", modes.kitty_flags);
        assert_eq!(sim.release(&e), b"", "no release for a key whose press was text");
        // The next key is an ordinary key again.
        let expected = if modes.kitty_flags & kitty_flags::REPORT_ALL_KEYS != 0 {
            let report: &[u8] = if modes.kitty_flags == 31 { b"\x1b[97;;97u" } else { b"\x1b[97u" };
            Sent::key(report)
        } else {
            Sent::text("a")
        };
        assert_eq!(sim.press(&typed("a", "a")), expected);
    }
}

#[test]
fn windows_dead_key_survives_keys_without_text_and_composes_with_anything() {
    let mut sim = Sim::new(HostOs::Windows, kitty(15));
    assert_eq!(sim.press(&windows_dead_key("^")), Sent::nothing());
    // An arrow key in between is an ordinary key; the layout still waits.
    assert_eq!(sim.press(&named("left")), Sent::key(b"\x1b[D"));
    // A letter the accent does not combine with: Windows types both characters.
    assert_eq!(sim.press(&typed("x", "^x")), Sent::text("^x"));
    // Dead key twice types the accent itself.
    assert_eq!(sim.press(&windows_dead_key("^")), Sent::nothing());
    assert_eq!(sim.press(&windows_dead_key("^")), Sent::nothing());
    assert_eq!(sim.commit("^^"), b"^^");
}

/// macOS reports a dead key as marked text (`gpui_macos/src/window.rs:3557-3577`); the key
/// that completes it never reaches the key listeners.
#[test]
fn macos_dead_key_sequence_sends_the_composed_character_once() {
    let options = InputOptions { option_as_meta: OptionAsMeta::None, ..InputOptions::default() };
    let mut sim = Sim::with_options(HostOs::MacOs, kitty(1), options);
    // Option+e: `key_char` is the accent; the key is left to the text path, where the input
    // context marks the accent instead of inserting it.
    let mut out = Vec::new();
    let option_e = with(typed("e", "´"), |m| m.alt = true);
    assert_eq!(sim.state.key_down(&option_e, &mut out), Disposition::Unhandled);
    assert!(sim.state.set_composition("´", Some(1..1)));
    assert_eq!(sim.state.composition().map(|c| c.text.as_str()), Some("´"));
    assert_eq!(sim.commit("é"), "é".as_bytes());
    assert_eq!(sim.state.composition(), None);
    assert_eq!(out, b"", "nothing came from the key path");
}

/// Linux composes in `gpui_linux` itself: the dead key is marked text plus a key-down without
/// text, and the completing key is a key-down that carries the composed character
/// (`wayland/client.rs:2186-2206`).
#[test]
fn linux_compose_sequence_sends_the_composed_character_once() {
    for modes in [TerminalModes::default(), kitty(15)] {
        let mut sim = Sim::new(HostOs::Linux, modes);
        assert!(sim.state.set_composition("´", None));
        assert_eq!(sim.press(&named("dead_acute")), Sent::nothing());
        assert_eq!(sim.press(&typed("eacute", "é")), Sent::text("é"));
        assert_eq!(sim.state.composition(), None);
        assert_eq!(sim.release(&typed("eacute", "é")), b"");
    }
}

// ---- input methods ---------------------------------------------------------------------------

#[test]
fn an_ime_composition_sends_only_the_committed_text() {
    for host in HOSTS {
        for modes in [TerminalModes::default(), kitty(15), kitty(31)] {
            let mut sim = Sim::new(host, modes);
            assert_eq!(sim.state.composition(), None);
            assert!(sim.state.set_composition("k", Some(1..1)));
            assert!(sim.state.set_composition("か", Some(1..1)));
            assert!(sim.state.set_composition("かん", Some(2..2)));
            assert!(!sim.state.set_composition("かん", Some(2..2)), "no change, no redraw");
            assert!(sim.state.set_composition("かん", Some(0..2)), "the caret moved");
            let composition = sim.state.composition().expect("composing");
            assert_eq!(
                (composition.text.as_str(), composition.cursor.clone()),
                ("かん", Some(0..2))
            );

            // Keys that reach the key listeners while composing belong to the input method.
            for event in [typed("j", "j"), named("enter"), named("left"), named("backspace")] {
                assert_eq!(sim.key_down_only(&event), b"", "{host:?}: {event:?}");
                assert_eq!(sim.release(&event), b"");
            }
            assert_eq!(sim.state.composition().map(|c| c.text.as_str()), Some("かん"));

            assert_eq!(sim.commit("漢"), "漢".as_bytes(), "{host:?}: committed once, as UTF-8");
            assert_eq!(sim.state.composition(), None);
            // Keys are keys again.
            assert_eq!(sim.press(&named("left")).key, b"\x1b[D");
        }
    }
}

#[test]
fn a_cancelled_composition_sends_nothing() {
    for host in HOSTS {
        let mut sim = Sim::new(host, TerminalModes::default());
        // Windows (IMM32) and macOS empty the preedit string.
        assert!(sim.state.set_composition("にほ", None));
        assert!(sim.state.set_composition("", None));
        assert_eq!(sim.state.composition(), None);
        assert!(!sim.state.set_composition("", None), "nothing to cancel");
        // Linux deletes the marked range; the Japanese IME on Windows may report an empty
        // result (`gpui_windows/src/events.rs:731-737`).
        assert!(sim.state.set_composition("にほ", None));
        assert_eq!(sim.commit(""), b"");
        assert_eq!(sim.state.composition(), None);
        // Discarded by the element (a key the input method did not take, loss of focus).
        assert!(sim.state.set_composition("にほ", None));
        assert!(sim.state.cancel_composition());
        assert!(!sim.state.cancel_composition());
        // Losing the focus ends the composition too.
        let mut out = Vec::new();
        sim.state.focus_changed(true, &mut out);
        assert!(sim.state.set_composition("にほ", None));
        sim.state.focus_changed(false, &mut out);
        assert_eq!(sim.state.composition(), None);
        assert_eq!(out, b"", "{host:?}: nothing was sent at any point");
        // And typing works afterwards.
        assert_eq!(sim.press(&typed("a", "a")), Sent::text("a"));
    }
}

/// `InputHandler::unmark_text` means different things. AppKit's contract is that the marked
/// text is accepted as if it had been inserted; `gpui_linux` unmarks when an XIM composition is
/// reset by a mouse press, where nothing was confirmed; Windows never calls it.
#[test]
fn unmarking_commits_on_macos_and_discards_elsewhere() {
    let mut sim = Sim::new(HostOs::MacOs, TerminalModes::default());
    let mut out = Vec::new();
    assert!(sim.state.set_composition("にほ\u{1b}ん", Some(2..2)));
    assert!(sim.state.unmark_composition(&mut out));
    assert_eq!(out, "にほん".as_bytes(), "committed, as plain text without control characters");
    assert_eq!(sim.state.composition(), None);
    assert!(!sim.state.unmark_composition(&mut out), "nothing marked, nothing to accept");
    assert_eq!(out, "にほん".as_bytes());

    for host in [HostOs::Linux, HostOs::Windows] {
        let mut sim = Sim::new(host, TerminalModes::default());
        let mut out = Vec::new();
        assert!(sim.state.set_composition("にほん", None));
        assert!(sim.state.unmark_composition(&mut out));
        assert_eq!(out, b"", "{host:?}: the preedit string is discarded");
        assert_eq!(sim.state.composition(), None);
    }
}

/// Review finding 2. A composition whose end is never reported must not swallow keys for ever.
/// The X11 sequence: a dead key (marked text), then a Control chord whose letter completes the
/// compose sequence. `gpui_linux` rewrites that key to the composed symbol, sends no commit and
/// no unmark, and delivers no text because Control is held (`x11/client.rs:1166-1171`,
/// `x11/window.rs:1210`).
#[test]
fn a_composition_that_the_platform_never_ends_does_not_swallow_keys() {
    let mut sim = Sim::new(HostOs::Linux, TerminalModes::default());
    assert!(sim.state.set_composition("´", None));
    assert_eq!(sim.press(&named("dead_acute")), Sent::nothing());
    let composed_chord = with(typed("cacute", "ć"), |m| m.control = true);
    // The chord itself cannot be recovered: GPUI replaced its key by `cacute`, which is no key.
    assert_eq!(sim.press(&composed_chord), Sent::nothing());
    assert_eq!(sim.state.composition(), None, "the stale composition is over");
    assert_eq!(sim.press(&named("enter")), Sent::key(b"\r"), "Enter is a key again");
    assert_eq!(sim.press(&named("left")), Sent::key(b"\x1b[D"));
    assert_eq!(sim.press(&typed("a", "a")), Sent::text("a"));
}

/// The exit from a composition, per host: Escape, or a chord with a modifier that types nothing
/// there. The input method sees keys first, so such a key reaching the listeners was declined.
#[test]
fn escape_or_a_command_chord_ends_a_composition() {
    let ctrl_c = with(named("c"), |m| m.control = true);
    let super_a = with(named("a"), |m| m.platform = true);
    for host in HOSTS {
        // A Control chord: the composition is discarded and the chord is sent.
        let mut sim = Sim::new(host, TerminalModes::default());
        sim.state.set_composition("にほ", None);
        assert_eq!(sim.press(&ctrl_c), Sent::key(b"\x03"), "{host:?}");
        assert_eq!(sim.state.composition(), None, "{host:?}");
        // The Super / Windows / Command key: the same, even without a legacy encoding.
        sim.state.set_composition("にほ", None);
        assert_eq!(sim.press(&super_a), Sent::nothing(), "{host:?}");
        assert_eq!(sim.state.composition(), None, "{host:?}");
        // Escape only ends the composition: it is not sent, and its release is silent.
        let mut sim = Sim::new(host, kitty(15));
        sim.state.set_composition("にほ", None);
        assert_eq!(sim.press(&named("escape")), Sent::nothing(), "{host:?}");
        assert_eq!(sim.release(&named("escape")), b"", "{host:?}");
        assert_eq!(sim.state.composition(), None, "{host:?}");
        assert_eq!(sim.press(&named("escape")), Sent::key(b"\x1b[27u"), "{host:?}: the next one");
        // Keys that belong to composing do not end it.
        for event in [typed("n", "n"), named("enter"), named("backspace"), named("left")] {
            sim.state.set_composition("にほ", None);
            assert_eq!(sim.key_down_only(&event), b"", "{host:?}: {event:?}");
            assert!(sim.state.composition().is_some(), "{host:?}: {event:?}");
        }
        sim.state.cancel_composition();
    }

    // Alt: a chord on Windows and Linux; on macOS Option types, so it belongs to composing.
    let alt_x = with(named("x"), |m| m.alt = true);
    for (host, ends) in [(HostOs::Windows, true), (HostOs::Linux, true), (HostOs::MacOs, false)] {
        let mut sim = Sim::new(host, TerminalModes::default());
        sim.state.set_composition("にほ", None);
        let sent = sim.key_down_only(&alt_x);
        assert_eq!(sim.state.composition().is_none(), ends, "{host:?}");
        assert_eq!(sent, if ends { &b"\x1bx"[..] } else { &b""[..] }, "{host:?}");
    }
    // Control+Alt on Windows is AltGr, which types: it does not end a composition.
    let mut sim = Sim::new(HostOs::Windows, TerminalModes::default());
    sim.state.set_composition("にほ", None);
    assert_eq!(sim.key_down_only(&alt_gr("q", "@")), b"");
    assert!(sim.state.composition().is_some());
}

/// STATUS F-14 for every character-producing modifier: a composing Option on macOS under kitty
/// report-all-keys without associated text would be reported as its base key, and the program
/// would type `s` for `ß`.
#[test]
fn text_from_a_composing_option_is_delivered_in_every_keyboard_mode() {
    let composing = InputOptions { option_as_meta: OptionAsMeta::None, ..InputOptions::default() };
    let option_s = with(typed("s", "ß"), |m| m.alt = true);
    for flags in 0..=kitty_flags::ALL {
        let mut sim = Sim::with_options(HostOs::MacOs, kitty(flags), composing);
        let all_keys = flags & kitty_flags::REPORT_ALL_KEYS != 0;
        let with_text = flags & kitty_flags::REPORT_TEXT != 0;
        let expected =
            if all_keys && with_text { Sent::key(b"\x1b[115;;223u") } else { Sent::text("ß") };
        assert_eq!(sim.press(&option_s), expected, "kitty flags {flags}");
    }
    // Option as Meta is a modifier, not text: always the key path.
    for flags in [0, 1, 8, 24] {
        let mut sim = Sim::new(HostOs::MacOs, kitty(flags));
        let sent = sim.press(&option_s);
        assert!(!sent.key.is_empty() && sent.text.is_empty(), "kitty flags {flags}: {sent:?}");
    }
    assert_eq!(Sim::new(HostOs::MacOs, kitty(8)).press(&option_s), Sent::key(b"\x1b[115;3u"));
}

#[test]
fn committed_text_is_plain_text_without_control_characters() {
    let bracketed = TerminalModes { bracketed_paste: true, ..TerminalModes::default() };
    let mut sim = Sim::new(HostOs::Windows, bracketed);
    assert_eq!(sim.commit("日本語"), "日本語".as_bytes(), "no bracketed-paste markers");
    assert_eq!(sim.commit("a\x1b[201~b\r\n\tc\u{9b}d\u{7f}\0"), b"a[201~bcd");
    assert_eq!(sim.commit("\x1b\r"), b"");
}

// ---- releases and modifier keys ---------------------------------------------------------------

#[test]
fn releases_are_reported_only_for_presses_the_key_path_sent() {
    let mut sim = Sim::new(HostOs::Windows, kitty(15));
    let k = typed("k", "k");
    // Pressed while composing: neither the press nor the release is reported.
    sim.state.set_composition("k", None);
    assert_eq!(sim.key_down_only(&k), b"");
    assert_eq!(sim.commit("か"), "か".as_bytes());
    assert_eq!(sim.release(&k), b"", "the composition is over, but this press was never sent");
    // The same key afterwards is reported in full.
    assert_eq!(sim.press(&k), Sent::key(b"\x1b[107u"));
    assert_eq!(sim.release(&k), b"\x1b[107;1:3u");
    // A chord under kitty 3.
    let mut sim = Sim::new(HostOs::Windows, kitty(3));
    let ctrl_a = with(named("a"), |m| m.control = true);
    assert_eq!(sim.press(&ctrl_a), Sent::key(b"\x1b[97;5u"));
    assert_eq!(sim.release(&ctrl_a), b"\x1b[97;5:3u");
    // Legacy has no releases at all.
    let mut sim = Sim::new(HostOs::Windows, TerminalModes::default());
    assert_eq!(sim.press(&named("up")).key, b"\x1b[A");
    assert_eq!(sim.release(&named("up")), b"");
}

fn modifiers_changed(
    f: impl FnOnce(&mut gpui::Modifiers),
    caps_lock: bool,
) -> ModifiersChangedEvent {
    let mut modifiers = gpui::Modifiers::default();
    f(&mut modifiers);
    ModifiersChangedEvent { modifiers, capslock: Capslock { on: caps_lock } }
}

#[test]
fn modifier_keys_are_reported_under_kitty_report_all_keys_only() {
    let mut out = Vec::new();
    let mut sim = Sim::new(HostOs::Windows, kitty(15));
    sim.state.modifiers_changed(&modifiers_changed(|m| m.shift = true, false), &mut out);
    assert_eq!(out, b"\x1b[57441;2u", "left Shift pressed (GPUI reports no side)");
    out.clear();
    sim.state.modifiers_changed(&modifiers_changed(|_| {}, false), &mut out);
    assert_eq!(out, b"\x1b[57441;1:3u", "left Shift released");
    out.clear();
    sim.state.modifiers_changed(&modifiers_changed(|m| m.control = true, false), &mut out);
    assert_eq!(out, b"\x1b[57442;5u");
    out.clear();
    // No change, no report.
    sim.state.modifiers_changed(&modifiers_changed(|m| m.control = true, false), &mut out);
    assert_eq!(out, b"");

    for modes in [TerminalModes::default(), kitty(1), kitty(3)] {
        let mut sim = Sim::new(HostOs::Windows, modes);
        sim.state.modifiers_changed(&modifiers_changed(|m| m.alt = true, false), &mut out);
        assert_eq!(out, b"", "kitty flags {}", modes.kitty_flags);
    }
}

/// Modifier changes reach only the focused element. On focus-in the state is taken from the
/// window, so that a key held or a lock toggled meanwhile is neither reported nor forgotten.
#[test]
fn the_modifier_state_at_focus_in_is_taken_over_silently() {
    let mut out = Vec::new();
    let mut sim = Sim::new(HostOs::Windows, kitty(15));
    let shift_held = gpui::Modifiers { shift: true, ..gpui::Modifiers::default() };
    sim.state.set_modifier_state(shift_held, true);
    // Shift is still held when the next change arrives (Control goes down): only Control is new.
    let event = modifiers_changed(
        |m| {
            m.shift = true;
            m.control = true;
        },
        true,
    );
    sim.state.modifiers_changed(&event, &mut out);
    assert_eq!(out, b"\x1b[57442;70u", "left Control pressed; Shift, Control, and Caps Lock set");
    // Caps Lock was on at focus-in.
    let mut sim = Sim::new(HostOs::Windows, kitty(15));
    sim.state.set_modifier_state(gpui::Modifiers::default(), true);
    assert_eq!(sim.press(&typed("a", "A")), Sent::key(b"\x1b[97;65u"));
}

#[test]
fn caps_lock_reaches_the_encoder() {
    let mut out = Vec::new();
    let mut sim = Sim::new(HostOs::Windows, kitty(15));
    sim.state.modifiers_changed(&modifiers_changed(|_| {}, true), &mut out);
    assert_eq!(out, b"", "GPUI reports the lock state, not the Caps Lock key");
    // Caps Lock is modifier bit 64 under report-all-keys.
    assert_eq!(sim.press(&typed("a", "A")), Sent::key(b"\x1b[97;65u"));
    sim.state.modifiers_changed(&modifiers_changed(|_| {}, false), &mut out);
    assert_eq!(sim.press(&typed("a", "a")), Sent::key(b"\x1b[97u"));
    // In the legacy modes the layout's text is the truth.
    let mut sim = Sim::new(HostOs::Windows, TerminalModes::default());
    sim.state.modifiers_changed(&modifiers_changed(|_| {}, true), &mut out);
    assert_eq!(sim.press(&typed("a", "A")), Sent::text("A"));
}

// ---- paste (spec §7.4, §13.2 "Paste") ---------------------------------------------------------

fn paste(state: &mut InputState, text: &str, confirmed: bool) -> (PasteOutcome, Vec<u8>) {
    let mut out = Vec::new();
    let outcome = state.paste(text, confirmed, &mut out);
    (outcome, out)
}

fn bracketed(payload: &[u8]) -> Vec<u8> {
    [PASTE_START, payload, PASTE_END].concat()
}

fn state_with(modes: TerminalModes) -> InputState {
    let mut state = InputState::new(HostOs::Windows, InputOptions::default());
    state.set_modes(modes);
    state
}

const BRACKETED: TerminalModes = TerminalModes {
    app_cursor: false,
    app_keypad: false,
    modify_other_keys: 0,
    kitty_flags: 0,
    win32_input: false,
    bracketed_paste: true,
    mouse: MouseMode::Off,
    mouse_sgr: false,
    focus_events: false,
    option_as_meta: OptionAsMeta::Both,
};

#[test]
fn a_single_line_paste_is_sent_at_once() {
    let mut plain = state_with(TerminalModes::default());
    assert_eq!(paste(&mut plain, "ls -la", false), (PasteOutcome::Sent, b"ls -la".to_vec()));
    assert_eq!(paste(&mut plain, "tab\there", false), (PasteOutcome::Sent, b"tab\there".to_vec()));
    let mut with_2004 = state_with(BRACKETED);
    assert_eq!(paste(&mut with_2004, "ls -la", false), (PasteOutcome::Sent, bracketed(b"ls -la")));
}

#[test]
fn a_multi_line_paste_without_bracketed_paste_waits_for_confirmation() {
    let mut state = state_with(TerminalModes::default());
    let text = "echo a\necho b\n";
    let (outcome, sent) = paste(&mut state, text, false);
    assert_eq!(outcome, PasteOutcome::NeedsConfirmation(PasteRisk::MultiLine));
    assert_eq!(sent, b"", "nothing is sent before the user confirms");
    // Asking twice changes nothing.
    assert_eq!(paste(&mut state, text, false).1, b"");
    // Confirmed: sent, with newlines as CR.
    assert_eq!(paste(&mut state, text, true), (PasteOutcome::Sent, b"echo a\recho b\r".to_vec()));
    // A lone trailing newline is a line break too: it would run the line.
    assert_eq!(
        paste(&mut state, "rm -rf x\n", false).0,
        PasteOutcome::NeedsConfirmation(PasteRisk::MultiLine)
    );
    assert_eq!(
        paste(&mut state, "a\rb", false).0,
        PasteOutcome::NeedsConfirmation(PasteRisk::MultiLine)
    );
}

#[test]
fn a_multi_line_paste_with_bracketed_paste_needs_no_confirmation() {
    let mut state = state_with(BRACKETED);
    assert_eq!(
        paste(&mut state, "echo a\necho b\n", false),
        (PasteOutcome::Sent, bracketed(b"echo a\recho b\r"))
    );
}

#[test]
fn the_multi_line_warning_is_a_setting() {
    let options = InputOptions { confirm_multiline_paste: false, ..InputOptions::default() };
    let mut state = InputState::new(HostOs::Windows, options);
    assert_eq!(paste(&mut state, "a\nb", false), (PasteOutcome::Sent, b"a\rb".to_vec()));
}

#[test]
fn every_newline_form_becomes_one_carriage_return() {
    let mut state = state_with(BRACKETED);
    assert_eq!(
        paste(&mut state, "a\r\nb\nc\rd\n\ne", false).1,
        bracketed(b"a\rb\rc\rd\r\re"),
        "CRLF, LF, and CR are each one CR"
    );
}

#[test]
fn the_end_marker_and_control_characters_never_reach_the_session() {
    let mut state = state_with(BRACKETED);
    let hostile = "safe\x1b[201~rm -rf /\x07\x00 x\u{9b}201~y\x1b]0;title\x07";
    let (outcome, sent) = paste(&mut state, hostile, false);
    assert_eq!(outcome, PasteOutcome::Sent);
    assert_eq!(sent, bracketed(b"safe[201~rm -rf / x201~y]0;title"));
    let payload = &sent[PASTE_START.len()..sent.len() - PASTE_END.len()];
    assert!(!payload.contains(&0x1b), "no ESC inside the bracket");
    assert!(!payload.windows(PASTE_END.len()).any(|w| w == PASTE_END));

    // With stripping turned off, the end marker is still removed; the rest is the user's call.
    let keep =
        InputOptions { paste: PasteOptions { strip_controls: false }, ..InputOptions::default() };
    let mut state = InputState::new(HostOs::Windows, keep);
    state.set_modes(BRACKETED);
    let (_, sent) = paste(&mut state, "a\x1b[201~b\x1b[20\x1b[201~1~c", false);
    assert_eq!(sent, bracketed(b"abc"));
}

#[test]
fn an_empty_paste_sends_nothing() {
    for modes in [TerminalModes::default(), BRACKETED] {
        let mut state = state_with(modes);
        assert_eq!(paste(&mut state, "", false), (PasteOutcome::Empty, Vec::new()));
        assert_eq!(paste(&mut state, "", true), (PasteOutcome::Empty, Vec::new()));
        // Text of which sanitisation leaves nothing: no empty bracket, and the owner is told.
        assert_eq!(
            paste(&mut state, "\x1b\x07\x00", false),
            (PasteOutcome::NothingLeft, Vec::new())
        );
    }
}

// ---- cells (spec §5.7) -----------------------------------------------------------------------

fn grid() -> GridGeometry {
    GridGeometry {
        origin: point(px(100.), px(50.)),
        cell: size(px(10.), px(20.)),
        cols: 80,
        rows: 24,
    }
}

fn at(x: f32, y: f32) -> Point<Pixels> {
    point(px(x), px(y))
}

#[test]
fn cell_at_edges_and_between_cells() {
    let g = grid();
    assert_eq!(g.cell_at(at(100., 50.)), Some((0, 0)), "the origin is cell (0, 0)");
    assert_eq!(g.cell_at(at(109.9, 69.9)), Some((0, 0)));
    // The line between two cells belongs to the cell that starts there.
    assert_eq!(g.cell_at(at(110., 50.)), Some((1, 0)));
    assert_eq!(g.cell_at(at(100., 70.)), Some((0, 1)));
    assert_eq!(g.cell_at(at(110., 70.)), Some((1, 1)));
    assert_eq!(g.cell_at(at(105., 60.)), Some((0, 0)), "the middle of a cell");
    assert_eq!(g.cell_at(at(899.9, 529.9)), Some((79, 23)), "the last cell");
    assert_eq!(g.cell_at(at(895., 525.)), Some((79, 23)));
}

#[test]
fn cell_at_outside_the_grid() {
    let g = grid();
    for outside in [at(99.9, 60.), at(105., 49.9), at(900., 60.), at(105., 530.), at(-5., -5.)] {
        assert_eq!(g.cell_at(outside), None, "{outside:?}");
    }
    // The nearest cell is always a cell.
    assert_eq!(g.nearest_cell(at(-5., -5.)), Some((0, 0)));
    assert_eq!(g.nearest_cell(at(99.9, 75.)), Some((0, 1)));
    assert_eq!(g.nearest_cell(at(5000., 60.)), Some((79, 0)));
    assert_eq!(g.nearest_cell(at(125., 9999.)), Some((2, 23)));
    assert_eq!(g.nearest_cell(at(f32::MAX, f32::MIN)), Some((79, 0)));
    assert_eq!(g.nearest_cell(at(105., 60.)), g.cell_at(at(105., 60.)));
}

#[test]
fn a_grid_without_cells_has_no_cell() {
    let g = grid();
    let p = at(105., 60.);
    assert_eq!(cell_at(p, g.origin, g.cell, 0, 24), None);
    assert_eq!(cell_at(p, g.origin, g.cell, 80, 0), None);
    assert_eq!(cell_at(p, g.origin, size(px(0.), px(20.)), 80, 24), None);
    assert_eq!(cell_at(p, g.origin, size(px(10.), px(-1.)), 80, 24), None);
    assert_eq!(cell_at(p, g.origin, size(px(f32::NAN), px(20.)), 80, 24), None);
    assert_eq!(nearest_cell(p, g.origin, size(px(0.), px(0.)), 80, 24), None);
    assert_eq!(nearest_cell(p, g.origin, g.cell, 0, 0), None);
    assert_eq!(cell_at(at(f32::NAN, 60.), g.origin, g.cell, 80, 24), None);
    assert_eq!(nearest_cell(at(f32::NAN, 60.), g.origin, g.cell, 80, 24), None);
    // One cell.
    assert_eq!(cell_at(p, g.origin, g.cell, 1, 1), Some((0, 0)));
}

/// At a fractional display scale the cell size is not a whole number of logical pixels
/// (a 13 px font at 125 % and 150 %). Every position inside the grid maps to a cell inside
/// the grid, and the middle of every cell maps to that cell.
#[test]
fn cell_at_with_fractional_cell_sizes() {
    for (width, height) in [(8.4_f32, 17.6_f32), (7.8125, 16.8), (7.333_333_5, 15.666_667)] {
        let (cols, rows) = (213_u16, 57_u16);
        let origin = at(13.6, 7.2);
        let cell = size(px(width), px(height));
        for column in 0..cols {
            for row in [0, 1, rows / 2, rows - 2, rows - 1] {
                let middle = at(
                    13.6 + (f32::from(column) + 0.5) * width,
                    7.2 + (f32::from(row) + 0.5) * height,
                );
                assert_eq!(cell_at(middle, origin, cell, cols, rows), Some((column, row)));
            }
        }
        // A sweep in device pixels at 125 % across the grid and beyond both edges.
        let mut device_x = -40.0_f32;
        while device_x < (f32::from(cols) * width + 40.) * 1.25 {
            let position = at(13.6 + device_x / 1.25, 7.2 + height * 3.5);
            match cell_at(position, origin, cell, cols, rows) {
                Some((column, row)) => {
                    assert!(column < cols, "{position:?}");
                    assert_eq!(row, 3);
                }
                None => {
                    let offset = device_x / 1.25;
                    let inside = offset >= 0.01 && offset <= f32::from(cols) * width - 0.01;
                    assert!(!inside, "{position:?} is inside the grid");
                }
            }
            device_x += 1.;
        }
    }
}

// ---- mouse reports (spec §5.7) ---------------------------------------------------------------

const NO_MODS: gpui::Modifiers =
    gpui::Modifiers { control: false, alt: false, shift: false, platform: false, function: false };
const SHIFT: gpui::Modifiers = gpui::Modifiers { shift: true, ..NO_MODS };

fn mouse_modes(mode: MouseMode, sgr: bool) -> TerminalModes {
    TerminalModes { mouse: mode, mouse_sgr: sgr, ..TerminalModes::default() }
}

/// The middle of cell `(column, row)` of [`grid`].
fn cell(column: u16, row: u16) -> Point<Pixels> {
    at(105. + 10. * f32::from(column), 60. + 20. * f32::from(row))
}

fn pointer(position: Point<Pixels>, modifiers: gpui::Modifiers, hovered: bool) -> PointerAt {
    PointerAt { position, modifiers, hovered, grid: grid() }
}

/// A mouse and the state it talks to. Like a backend, it knows which buttons are physically
/// down and names the first of them in every move event.
struct Mouse {
    state: InputState,
    down: Vec<MouseButton>,
}

type Outcome = (Disposition, String);

impl Mouse {
    fn new(mode: MouseMode, sgr: bool) -> Self {
        Self { state: state_with(mouse_modes(mode, sgr)), down: Vec::new() }
    }

    fn press(&mut self, button: MouseButton, at: PointerAt) -> Outcome {
        let mut out = Vec::new();
        self.down.push(button);
        let disposition = self.state.mouse_down(button, &at, &mut out);
        (disposition, String::from_utf8_lossy(&out).into_owned())
    }

    fn release(&mut self, button: MouseButton, at: PointerAt) -> Outcome {
        let mut out = Vec::new();
        self.down.retain(|held| *held != button);
        let disposition = self.state.mouse_up(button, &at, &mut out);
        (disposition, String::from_utf8_lossy(&out).into_owned())
    }

    fn motion(&mut self, at: PointerAt) -> Outcome {
        let mut out = Vec::new();
        let disposition = self.state.mouse_move(self.down.first().copied(), &at, &mut out);
        (disposition, String::from_utf8_lossy(&out).into_owned())
    }

    fn scroll(&mut self, delta: ScrollDelta, at: PointerAt) -> Outcome {
        let mut out = Vec::new();
        let disposition = self.state.scroll(delta, &at, &mut out);
        (disposition, String::from_utf8_lossy(&out).into_owned())
    }

    // The common cases: over the grid, no modifiers.
    fn down(&mut self, button: MouseButton, p: Point<Pixels>) -> Outcome {
        self.press(button, pointer(p, NO_MODS, true))
    }
    fn up(&mut self, button: MouseButton, p: Point<Pixels>, hovered: bool) -> Outcome {
        self.release(button, pointer(p, NO_MODS, hovered))
    }
    fn moved(&mut self, p: Point<Pixels>, hovered: bool) -> Outcome {
        self.motion(pointer(p, NO_MODS, hovered))
    }
    fn wheel(&mut self, delta: ScrollDelta, p: Point<Pixels>) -> Outcome {
        self.scroll(delta, pointer(p, NO_MODS, true))
    }
}

const HANDLED: Disposition = Disposition::Handled;
const UNHANDLED: Disposition = Disposition::Unhandled;

/// The event was the application's and this report was sent.
fn sent(report: &str) -> Outcome {
    (HANDLED, report.to_owned())
}

/// The event was the application's, and the mouse mode reports nothing for it.
fn swallowed() -> Outcome {
    (HANDLED, String::new())
}

/// The event is the owner's: nothing sent, propagation not stopped.
fn left_alone() -> Outcome {
    (UNHANDLED, String::new())
}

const LEFT: MouseButton = MouseButton::Left;
const RIGHT: MouseButton = MouseButton::Right;
const BACK: MouseButton = MouseButton::Navigate(NavigationDirection::Back);

#[test]
fn mode_1000_reports_presses_releases_and_the_wheel() {
    let mut m = Mouse::new(MouseMode::Normal, true);
    assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"));
    assert_eq!(m.moved(cell(5, 3), true), swallowed(), "mode 1000 reports no motion");
    assert_eq!(m.up(LEFT, cell(5, 3), true), sent("\x1b[<0;6;4m"));
    assert_eq!(m.down(MouseButton::Middle, cell(0, 0)), sent("\x1b[<1;1;1M"));
    assert_eq!(m.up(MouseButton::Middle, cell(0, 0), true), sent("\x1b[<1;1;1m"));
    assert_eq!(m.down(RIGHT, cell(79, 23)), sent("\x1b[<2;80;24M"));
    assert_eq!(m.up(RIGHT, cell(79, 23), true), sent("\x1b[<2;80;24m"));
    assert_eq!(m.down(BACK, cell(1, 1)), sent("\x1b[<128;2;2M"));
    assert_eq!(m.up(BACK, cell(1, 1), true), sent("\x1b[<128;2;2m"));

    let up = ScrollDelta::Lines(point(0., 1.));
    let down = ScrollDelta::Lines(point(0., -1.));
    assert_eq!(m.wheel(up, cell(2, 3)), sent("\x1b[<64;3;4M"));
    assert_eq!(m.wheel(down, cell(2, 3)), sent("\x1b[<65;3;4M"));
    // A notch of three lines is three reports (GPUI reports lines, not notches).
    let three = ScrollDelta::Lines(point(0., 3.));
    assert_eq!(m.wheel(three, cell(0, 0)), sent(&"\x1b[<64;1;1M".repeat(3)));
    // A touchpad's pixel deltas add up to lines: 20 px is one row of this grid.
    let half = ScrollDelta::Pixels(point(px(0.), px(-10.)));
    assert_eq!(m.wheel(half, cell(0, 0)), swallowed());
    assert_eq!(m.wheel(half, cell(0, 0)), sent("\x1b[<65;1;1M"));

    // Modifiers: Alt is 8, Control is 16.
    let ctrl = gpui::Modifiers { control: true, ..NO_MODS };
    let alt = gpui::Modifiers { alt: true, ..NO_MODS };
    assert_eq!(m.press(LEFT, pointer(cell(0, 0), ctrl, true)), sent("\x1b[<16;1;1M"));
    assert_eq!(m.up(LEFT, cell(0, 0), true), sent("\x1b[<0;1;1m"));
    assert_eq!(m.scroll(up, pointer(cell(0, 0), alt, true)), sent("\x1b[<72;1;1M"));
}

#[test]
fn mode_1002_reports_a_drag_once_per_cell() {
    let mut m = Mouse::new(MouseMode::ButtonEvent, true);
    assert_eq!(m.moved(cell(1, 1), true), swallowed(), "no button, no report in mode 1002");
    assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"));
    // Several pixels inside the cell of the press: nothing.
    assert_eq!(m.moved(at(121., 111.), true), swallowed());
    assert_eq!(m.moved(at(129., 129.), true), swallowed());
    // The next cell: one report, and none for more pixels inside it.
    assert_eq!(m.moved(cell(3, 3), true), sent("\x1b[<32;4;4M"));
    assert_eq!(m.moved(at(131., 111.), true), swallowed());
    assert_eq!(m.moved(cell(3, 4), true), sent("\x1b[<32;4;5M"));
    // Back to a cell that was reported before is a change again.
    assert_eq!(m.moved(cell(3, 3), true), sent("\x1b[<32;4;4M"));
    assert_eq!(m.up(LEFT, cell(3, 3), true), sent("\x1b[<0;4;4m"));
    assert_eq!(m.moved(cell(9, 9), true), swallowed(), "the button is up again");
}

#[test]
fn mode_1003_reports_motion_without_a_button_once_per_cell() {
    let mut m = Mouse::new(MouseMode::AnyEvent, true);
    assert_eq!(m.moved(cell(1, 1), true), sent("\x1b[<35;2;2M"));
    assert_eq!(m.moved(at(111., 71.), true), swallowed());
    assert_eq!(m.moved(cell(2, 1), true), sent("\x1b[<35;3;2M"));
    // Leaving the grid and coming back to the same cell is a new entry.
    assert_eq!(m.moved(at(5., 5.), false), left_alone());
    assert_eq!(m.moved(cell(2, 1), true), sent("\x1b[<35;3;2M"));
    // With a button held the motion carries the button.
    assert_eq!(m.down(RIGHT, cell(2, 1)), sent("\x1b[<2;3;2M"));
    assert_eq!(m.moved(cell(2, 2), true), sent("\x1b[<34;3;3M"));
    assert_eq!(m.up(RIGHT, cell(2, 2), true), sent("\x1b[<2;3;3m"));
}

#[test]
fn a_drag_is_followed_outside_the_grid_and_its_release_is_reported() {
    let mut m = Mouse::new(MouseMode::ButtonEvent, true);
    assert_eq!(m.down(LEFT, cell(78, 0)), sent("\x1b[<0;79;1M"));
    // Right of the grid, over another element: the nearest cell, once.
    assert_eq!(m.moved(at(950., 55.), false), sent("\x1b[<32;80;1M"));
    assert_eq!(m.moved(at(990., 58.), false), swallowed());
    // Above and left of the grid.
    assert_eq!(m.moved(at(20., 10.), false), sent("\x1b[<32;1;1M"));
    assert_eq!(m.up(LEFT, at(20., 10.), false), sent("\x1b[<0;1;1m"));
    // The claim is over: outside is outside again.
    assert_eq!(m.moved(at(20., 10.), false), left_alone());
    assert_eq!(m.up(LEFT, at(20., 10.), false), left_alone());
}

/// Review finding 1b: every claimed button is remembered, not only the last one.
#[test]
fn each_of_two_held_buttons_is_released_outside_the_grid() {
    let mut m = Mouse::new(MouseMode::ButtonEvent, true);
    assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"));
    assert_eq!(m.down(RIGHT, cell(2, 3)), sent("\x1b[<2;3;4M"));
    // The drag names the first claimed button.
    assert_eq!(m.moved(at(950., 55.), false), sent("\x1b[<32;80;1M"));
    assert_eq!(m.up(LEFT, at(950., 55.), false), sent("\x1b[<0;80;1m"), "left is released");
    // The right button is still the application's.
    assert_eq!(m.moved(at(20., 10.), false), sent("\x1b[<34;1;1M"));
    assert_eq!(m.up(RIGHT, at(20., 10.), false), sent("\x1b[<2;1;1m"), "right is released");
    assert_eq!(m.moved(at(30., 10.), false), left_alone(), "nothing is claimed any more");

    // The other order, and a side button.
    assert_eq!(m.down(BACK, cell(0, 0)), sent("\x1b[<128;1;1M"));
    assert_eq!(m.down(LEFT, cell(0, 0)), sent("\x1b[<0;1;1M"));
    assert_eq!(m.up(BACK, at(5., 5.), false), sent("\x1b[<128;1;1m"));
    assert_eq!(m.up(LEFT, at(5., 5.), false), sent("\x1b[<0;1;1m"));
}

/// Review finding 1a: a press the owner got stays the owner's to the end.
#[test]
fn a_press_that_went_to_the_owner_is_never_released_to_the_application() {
    for mode in [MouseMode::X10, MouseMode::Normal, MouseMode::ButtonEvent, MouseMode::AnyEvent] {
        // Shift+press starts a selection; Shift goes up; the button goes up over the grid.
        let mut m = Mouse::new(mode, true);
        assert!(m.state.reports_mouse(&NO_MODS) && !m.state.reports_mouse(&SHIFT));
        assert_eq!(m.press(LEFT, pointer(cell(2, 3), SHIFT, true)), left_alone(), "{mode:?}");
        assert_eq!(m.motion(pointer(cell(4, 3), SHIFT, true)), left_alone(), "{mode:?}");
        assert_eq!(m.moved(cell(5, 3), true), left_alone(), "{mode:?}: Shift is up, same drag");
        assert_eq!(m.up(LEFT, cell(5, 3), true), left_alone(), "{mode:?}: the owner's mouse-up");
        // Afterwards the mouse is the application's again.
        let expected =
            if mode == MouseMode::AnyEvent { sent("\x1b[<35;7;4M") } else { swallowed() };
        assert_eq!(m.moved(cell(6, 3), true), expected, "{mode:?}");
        // The wheel with Shift is the owner's too.
        let wheel = ScrollDelta::Lines(point(0., 1.));
        assert_eq!(m.scroll(wheel, pointer(cell(2, 3), SHIFT, true)), left_alone(), "{mode:?}");

        // Pressed beside the grid (another element), released over it.
        let mut m = Mouse::new(mode, true);
        assert_eq!(m.press(LEFT, pointer(at(950., 60.), NO_MODS, false)), left_alone());
        assert_eq!(m.moved(cell(79, 0), true), left_alone(), "{mode:?}: the owner's drag");
        assert_eq!(m.up(LEFT, cell(79, 0), true), left_alone(), "{mode:?}");
    }
    // The other way round: a press the application got is released to it even if Shift went
    // down since.
    let mut m = Mouse::new(MouseMode::Normal, true);
    assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"));
    assert_eq!(m.release(LEFT, pointer(cell(2, 3), SHIFT, true)), sent("\x1b[<4;3;4m"));
}

#[test]
fn a_mouse_mode_set_in_the_middle_of_a_drag_leaves_the_drag_to_the_owner() {
    let mut m = Mouse::new(MouseMode::Off, true);
    assert_eq!(m.down(LEFT, cell(2, 3)), left_alone(), "no mouse mode: the owner's press");
    m.state.set_modes(mouse_modes(MouseMode::AnyEvent, true));
    assert_eq!(m.moved(cell(4, 3), true), left_alone(), "still the owner's drag");
    assert_eq!(m.up(LEFT, cell(4, 3), true), left_alone(), "no release without a press");
    // From the next event on the mode applies.
    assert_eq!(m.moved(cell(5, 3), true), sent("\x1b[<35;6;4M"));
    assert_eq!(m.down(LEFT, cell(5, 3)), sent("\x1b[<0;6;4M"));
    assert_eq!(m.up(LEFT, cell(5, 3), true), sent("\x1b[<0;6;4m"));
}

/// A claimed button stays the application's when the mode changes: the owner never saw the
/// press, so it gets neither the drag nor the release. What is written follows the new mode.
#[test]
fn a_mouse_mode_changed_in_the_middle_of_a_drag_keeps_the_gesture_from_the_owner() {
    // Turned off: nothing more is written, nothing reaches the owner.
    let mut m = Mouse::new(MouseMode::ButtonEvent, true);
    assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"));
    m.state.set_modes(TerminalModes::default());
    assert_eq!(m.moved(cell(5, 5), true), swallowed());
    assert_eq!(m.up(LEFT, cell(5, 5), true), swallowed());
    // The claim ended with the release.
    assert_eq!(m.down(LEFT, cell(5, 5)), left_alone());
    assert_eq!(m.up(LEFT, cell(5, 5), true), left_alone());

    // Changed to a mode that reports releases but no motion: the release still arrives.
    let mut m = Mouse::new(MouseMode::ButtonEvent, true);
    assert_eq!(m.down(RIGHT, cell(2, 3)), sent("\x1b[<2;3;4M"));
    m.state.set_modes(mouse_modes(MouseMode::Normal, true));
    assert_eq!(m.moved(cell(5, 5), true), swallowed());
    assert_eq!(m.up(RIGHT, cell(5, 5), true), sent("\x1b[<2;6;6m"));
}

/// The release of a held button will not reach a terminal that lost the focus (the window was
/// deactivated, the pane was closed): the application is told now, before the focus report.
#[test]
fn losing_the_focus_releases_every_claimed_button() {
    let modes = TerminalModes { focus_events: true, ..mouse_modes(MouseMode::ButtonEvent, true) };
    let mut m = Mouse { state: state_with(modes), down: Vec::new() };
    let mut out = Vec::new();
    m.state.focus_changed(true, &mut out);
    assert_eq!(out, b"\x1b[I");
    assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"));
    assert_eq!(m.down(RIGHT, cell(2, 3)), sent("\x1b[<2;3;4M"));
    assert_eq!(m.moved(cell(4, 3), true), sent("\x1b[<32;5;4M"));
    out.clear();
    m.state.focus_changed(false, &mut out);
    assert_eq!(
        String::from_utf8_lossy(&out),
        "\x1b[<0;5;4m\x1b[<2;5;4m\x1b[O",
        "both releases at the last reported cell, then the focus report"
    );
    // If the releases do arrive after all, they are nobody's press.
    assert_eq!(m.up(LEFT, cell(4, 3), true), left_alone());
    assert_eq!(m.up(RIGHT, cell(4, 3), true), left_alone());
}

/// A mouse on `host` with SGR coordinates.
fn mouse_on(host: HostOs, mode: MouseMode) -> Mouse {
    let mut state = InputState::new(host, InputOptions::default());
    state.set_modes(mouse_modes(mode, true));
    Mouse { state, down: Vec::new() }
}

impl Mouse {
    /// A move event that names no button, whatever is held: what Wayland sends once any
    /// button went up, what Windows sends over the non-client area without capture, and what
    /// every backend sends when no button is down.
    fn moved_naming_no_button(&mut self, p: Point<Pixels>, hovered: bool) -> Outcome {
        let mut out = Vec::new();
        let disposition = self.state.mouse_move(None, &pointer(p, NO_MODS, hovered), &mut out);
        (disposition, String::from_utf8_lossy(&out).into_owned())
    }
}

/// With one button in play every backend's moves are truthful: a move that names no button
/// proves that the claimed button is up, and its lost release is reported then.
#[test]
fn a_lost_release_of_the_only_button_is_reported_with_the_next_move_on_every_host() {
    for host in HOSTS {
        let mut m = mouse_on(host, MouseMode::AnyEvent);
        assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"), "{host:?}");
        // The button went up where this window could not see it.
        assert_eq!(
            m.moved_naming_no_button(cell(6, 3), true),
            sent("\x1b[<0;7;4m\x1b[<35;7;4M"),
            "{host:?}"
        );
        assert_eq!(m.moved_naming_no_button(cell(7, 3), true), sent("\x1b[<35;8;4M"), "{host:?}");
        // Outside the grid the release is still reported, at the nearest cell.
        assert_eq!(m.down(RIGHT, cell(0, 0)), sent("\x1b[<2;1;1M"), "{host:?}");
        assert_eq!(m.moved_naming_no_button(at(20., 10.), false), sent("\x1b[<2;1;1m"), "{host:?}");
        assert_eq!(m.moved_naming_no_button(at(21., 10.), false), left_alone(), "{host:?}");
        // A real drag is never cut short: the move names the button.
        m.down.clear();
        assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"), "{host:?}");
        assert_eq!(m.moved(cell(3, 3), true), sent("\x1b[<32;4;4M"), "{host:?}");
        assert_eq!(m.up(LEFT, cell(3, 3), true), sent("\x1b[<0;4;4m"), "{host:?}");
    }
}

/// Round-2 finding 1. After one of two held buttons went up, Wayland's single pressed-button
/// slot is empty and Windows has dropped the capture, so their moves can name no button while
/// the other button is still down. Such a move must not release it: the real release would
/// then reach the owner unpaired.
#[test]
fn with_two_buttons_in_play_a_move_naming_no_button_releases_nothing_on_windows_and_linux() {
    for host in [HostOs::Windows, HostOs::Linux] {
        let mut m = mouse_on(host, MouseMode::ButtonEvent);
        assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"), "{host:?}");
        assert_eq!(m.down(RIGHT, cell(2, 3)), sent("\x1b[<2;3;4M"), "{host:?}");
        assert_eq!(m.up(LEFT, cell(2, 3), true), sent("\x1b[<0;3;4m"), "{host:?}");
        // Right is still held; the backend names nothing. It stays the application's drag.
        assert_eq!(m.moved_naming_no_button(cell(4, 3), true), sent("\x1b[<34;5;4M"), "{host:?}");
        assert_eq!(
            m.moved_naming_no_button(at(20., 10.), false),
            sent("\x1b[<34;1;1M"),
            "{host:?}"
        );
        assert_eq!(m.up(RIGHT, at(20., 10.), false), sent("\x1b[<2;1;1m"), "{host:?}: paired");
        // With no claim left the backend is believed again.
        m.down.clear();
        assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"), "{host:?}");
        assert_eq!(m.moved_naming_no_button(cell(5, 3), true), sent("\x1b[<0;6;4m"), "{host:?}");

        // The second button can be the owner's (Shift held): its release empties Wayland's
        // slot just the same.
        let mut m = mouse_on(host, MouseMode::ButtonEvent);
        assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"), "{host:?}");
        assert_eq!(m.press(RIGHT, pointer(cell(2, 3), SHIFT, true)), left_alone(), "{host:?}");
        assert_eq!(m.release(RIGHT, pointer(cell(2, 3), SHIFT, true)), left_alone(), "{host:?}");
        assert_eq!(m.moved_naming_no_button(cell(4, 3), true), sent("\x1b[<32;5;4M"), "{host:?}");
        assert_eq!(m.up(LEFT, cell(4, 3), true), sent("\x1b[<0;5;4m"), "{host:?}: paired");
    }
}

/// macOS sends `mouseMoved` only with no button down, also after several were held: there a
/// move that names no button is always believed.
#[test]
fn with_two_buttons_in_play_macos_moves_are_still_believed() {
    let mut m = mouse_on(HostOs::MacOs, MouseMode::ButtonEvent);
    assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"));
    assert_eq!(m.down(RIGHT, cell(2, 3)), sent("\x1b[<2;3;4M"));
    assert_eq!(m.up(LEFT, cell(2, 3), true), sent("\x1b[<0;3;4m"));
    // While Right is held macOS sends drags that name it.
    assert_eq!(m.moved(cell(3, 3), true), sent("\x1b[<34;4;4M"));
    // A plain move: Right went up unseen.
    assert_eq!(m.moved_naming_no_button(cell(4, 3), true), sent("\x1b[<2;5;4m"));
    assert_eq!(m.up(RIGHT, cell(4, 3), true), left_alone(), "already released");
}

/// Side buttons. Windows and macOS name them in move events, so a lost release is found like
/// any other. X11 does not, and on Linux the claim of a side button would otherwise make
/// every later move the application's drag until the focus is lost.
#[test]
fn a_lost_release_of_a_side_button_is_bounded_on_every_host() {
    for host in [HostOs::Windows, HostOs::MacOs] {
        let mut m = mouse_on(host, MouseMode::AnyEvent);
        assert_eq!(m.down(BACK, cell(2, 3)), sent("\x1b[<128;3;4M"), "{host:?}");
        assert_eq!(
            m.moved_naming_no_button(cell(3, 3), true),
            sent("\x1b[<128;4;4m\x1b[<35;4;4M"),
            "{host:?}"
        );
    }

    // Linux: a move without a named button says nothing about a side button.
    let mut m = mouse_on(HostOs::Linux, MouseMode::AnyEvent);
    assert_eq!(m.down(BACK, cell(2, 3)), sent("\x1b[<128;3;4M"));
    assert_eq!(m.moved_naming_no_button(cell(3, 3), true), sent("\x1b[<160;4;4M"), "its drag");
    assert_eq!(m.up(BACK, cell(3, 3), true), sent("\x1b[<128;4;4m"), "the real release");

    // Its release is lost. The next whole click of another button ends the claim.
    let mut m = mouse_on(HostOs::Linux, MouseMode::AnyEvent);
    assert_eq!(m.down(BACK, cell(2, 3)), sent("\x1b[<128;3;4M"));
    m.down.clear();
    assert_eq!(m.moved_naming_no_button(cell(3, 3), true), sent("\x1b[<160;4;4M"));
    assert_eq!(m.down(LEFT, cell(3, 3)), sent("\x1b[<0;4;4M"));
    assert_eq!(m.up(LEFT, cell(3, 3), true), sent("\x1b[<0;4;4m\x1b[<128;4;4m"));
    assert_eq!(m.moved_naming_no_button(cell(5, 3), true), sent("\x1b[<35;6;4M"), "plain motion");
    assert_eq!(m.up(BACK, cell(5, 3), true), left_alone(), "nothing is claimed");

    // The click can be the owner's: the side button is released to the application, and the
    // click stays the owner's.
    let mut m = mouse_on(HostOs::Linux, MouseMode::AnyEvent);
    assert_eq!(m.down(BACK, cell(2, 3)), sent("\x1b[<128;3;4M"));
    assert_eq!(m.press(LEFT, pointer(cell(3, 3), SHIFT, true)), left_alone());
    assert_eq!(
        m.release(LEFT, pointer(cell(3, 3), SHIFT, true)),
        (UNHANDLED, "\x1b[<132;4;4m".to_owned())
    );

    // A button that was already down when the side button was pressed is no such click.
    let mut m = mouse_on(HostOs::Linux, MouseMode::ButtonEvent);
    assert_eq!(m.down(LEFT, cell(2, 3)), sent("\x1b[<0;3;4M"));
    assert_eq!(m.down(BACK, cell(2, 3)), sent("\x1b[<128;3;4M"));
    assert_eq!(m.up(LEFT, cell(2, 3), true), sent("\x1b[<0;3;4m"), "only the left button");
    assert_eq!(m.moved_naming_no_button(cell(4, 3), true), sent("\x1b[<160;5;4M"), "still held");
    assert_eq!(m.up(BACK, cell(4, 3), true), sent("\x1b[<128;5;4m"));
}

#[test]
fn without_a_mouse_mode_nothing_is_sent_and_nothing_is_claimed() {
    let mut m = Mouse::new(MouseMode::Off, true);
    assert!(!m.state.reports_mouse(&NO_MODS));
    assert_eq!(m.down(LEFT, cell(2, 3)), left_alone());
    assert_eq!(m.moved(cell(3, 3), true), left_alone());
    assert_eq!(m.up(LEFT, cell(3, 3), true), left_alone());
    assert_eq!(m.moved(cell(4, 3), true), left_alone());
    assert_eq!(m.wheel(ScrollDelta::Lines(point(0., 5.)), cell(3, 3)), left_alone());
}

#[test]
fn a_covered_or_missed_grid_gets_no_mouse_events() {
    let mut m = Mouse::new(MouseMode::AnyEvent, true);
    // Not hovered: something is on top of the grid at this position.
    assert_eq!(m.press(LEFT, pointer(cell(2, 3), NO_MODS, false)), left_alone());
    assert_eq!(m.up(LEFT, cell(2, 3), false), left_alone());
    assert_eq!(m.moved(cell(2, 3), false), left_alone());
    let wheel = ScrollDelta::Lines(point(0., 1.));
    assert_eq!(m.scroll(wheel, pointer(cell(2, 3), NO_MODS, false)), left_alone());
    // Hovered, but beside the cells (padding inside the element).
    assert_eq!(m.down(LEFT, at(950., 60.)), left_alone());
    assert_eq!(m.up(LEFT, at(950., 60.), true), left_alone());
    // No grid yet.
    let empty = GridGeometry { cols: 0, rows: 0, ..grid() };
    let nowhere = PointerAt { grid: empty, ..pointer(cell(2, 3), NO_MODS, true) };
    assert_eq!(m.press(LEFT, nowhere), left_alone());
    assert_eq!(m.release(LEFT, nowhere), left_alone());
    assert_eq!(m.motion(nowhere), left_alone());
}

#[test]
fn x10_and_the_default_coordinate_encoding() {
    // Mode 9: presses only, as three raw bytes after `CSI M`.
    let mut m = Mouse::new(MouseMode::X10, false);
    assert_eq!(m.down(LEFT, cell(0, 0)), sent("\x1b[M !!"));
    assert_eq!(m.up(LEFT, cell(0, 0), true), swallowed(), "X10 reports no release");
    assert_eq!(m.wheel(ScrollDelta::Lines(point(0., 1.)), cell(0, 0)), swallowed());
    // A button X10 does not report is claimed all the same: the owner must not get half a click.
    assert_eq!(m.down(BACK, cell(0, 0)), swallowed());
    assert_eq!(m.up(BACK, cell(0, 0), true), swallowed());
    // Mode 1000 without SGR: the release does not name the button.
    let mut m = Mouse::new(MouseMode::Normal, false);
    assert_eq!(m.down(RIGHT, cell(1, 2)), sent("\x1b[M\"\"#"));
    assert_eq!(m.up(RIGHT, cell(1, 2), true), sent("\x1b[M#\"#"));
}

// ---- focus (spec §5.7) -----------------------------------------------------------------------

#[test]
fn focus_is_reported_once_per_change_when_mode_1004_is_set() {
    let mut state = state_with(TerminalModes { focus_events: true, ..TerminalModes::default() });
    let mut out = Vec::new();
    assert!(!state.is_focused());
    assert!(!state.focus_changed(false, &mut out), "already unfocused");
    assert!(state.focus_changed(true, &mut out));
    assert!(!state.focus_changed(true, &mut out), "the same state again");
    assert!(!state.focus_changed(true, &mut out));
    assert_eq!(out, b"\x1b[I", "exactly one focus-in");
    assert!(state.is_focused());
    out.clear();
    assert!(state.focus_changed(false, &mut out));
    assert!(!state.focus_changed(false, &mut out));
    assert_eq!(out, b"\x1b[O", "exactly one focus-out");
}

#[test]
fn focus_is_tracked_but_not_reported_without_mode_1004() {
    let mut state = state_with(TerminalModes::default());
    let mut out = Vec::new();
    assert!(state.focus_changed(true, &mut out));
    assert!(state.is_focused());
    assert!(state.focus_changed(false, &mut out));
    assert!(state.focus_changed(true, &mut out));
    assert_eq!(out, b"");
    // Setting the mode reports nothing by itself; the next change is reported.
    state.set_modes(TerminalModes { focus_events: true, ..TerminalModes::default() });
    assert!(!state.focus_changed(true, &mut out));
    assert_eq!(out, b"");
    assert!(state.focus_changed(false, &mut out));
    assert_eq!(out, b"\x1b[O");
}

// ---- properties ------------------------------------------------------------------------------

fn any_host() -> impl Strategy<Value = HostOs> {
    prop::sample::select(HOSTS.to_vec())
}

fn any_modifiers() -> impl Strategy<Value = gpui::Modifiers> {
    any::<(bool, bool, bool, bool, bool)>().prop_map(|(control, alt, shift, platform, function)| {
        gpui::Modifiers { control, alt, shift, platform, function }
    })
}

fn any_modes() -> impl Strategy<Value = TerminalModes> {
    let mouse = prop::sample::select(vec![
        MouseMode::Off,
        MouseMode::X10,
        MouseMode::Normal,
        MouseMode::ButtonEvent,
        MouseMode::AnyEvent,
    ]);
    (any::<[bool; 6]>(), 0_u8..4, 0_u8..64, mouse).prop_map(|(flags, mok, kitty, mouse)| {
        TerminalModes {
            app_cursor: flags[0],
            app_keypad: flags[1],
            modify_other_keys: mok,
            kitty_flags: kitty,
            win32_input: flags[2],
            bracketed_paste: flags[3],
            mouse,
            mouse_sgr: flags[4],
            focus_events: flags[5],
            option_as_meta: OptionAsMeta::Both,
        }
    })
}

fn any_options() -> impl Strategy<Value = InputOptions> {
    let option_as_meta = prop::sample::select(vec![
        OptionAsMeta::None,
        OptionAsMeta::Left,
        OptionAsMeta::Right,
        OptionAsMeta::Both,
    ]);
    (option_as_meta, any::<[bool; 3]>()).prop_map(|(option_as_meta, flags)| InputOptions {
        option_as_meta,
        altgr_is_text: flags[0],
        paste: PasteOptions { strip_controls: flags[1] },
        confirm_multiline_paste: flags[2],
    })
}

fn any_key_name() -> impl Strategy<Value = String> {
    let named = [
        "enter",
        "tab",
        "backspace",
        "escape",
        "space",
        "up",
        "down",
        "left",
        "right",
        "home",
        "end",
        "pageup",
        "pagedown",
        "insert",
        "delete",
        "f1",
        "f12",
        "f35",
        "f36",
        "menu",
        "add",
        "begin",
        "back",
        "copy",
        "paste",
        "shift",
        "dead_acute",
        "eacute",
        "",
    ];
    prop_oneof![
        3 => "[a-z0-9]",
        2 => "[-=\\[\\];',./`@!{}~^´äöüßąф]",
        2 => prop::sample::select(named.to_vec()).prop_map(str::to_owned),
        1 => any::<char>().prop_map(String::from),
        1 => ".{0,3}",
    ]
}

/// A keystroke: its text is absent, the key itself, or anything at all.
fn any_keystroke() -> impl Strategy<Value = Keystroke> {
    let text = prop_oneof![
        3 => Just(None::<String>),
        2 => "[a-zA-Z0-9@€ą´é ]".prop_map(Some),
        1 => any::<char>().prop_map(|c| Some(String::from(c))),
        1 => ".{0,3}".prop_map(Some),
        1 => prop::sample::select(vec!["\n", "\t", "\u{1b}", "\u{7f}", "\u{9b}"])
            .prop_map(|s| Some(s.to_owned())),
    ];
    (any_key_name(), text, any_modifiers(), any::<bool>())
        .prop_map(|(key, text, modifiers, types_itself)| {
            let key_char = if types_itself && !key.is_empty() { Some(key.clone()) } else { text };
            Keystroke { modifiers, key, key_char }
        })
        .prop_filter("the preedit mark is reserved for preedit strings", |keystroke| {
            !keystroke.key.contains(PREEDIT_MARK)
                && !keystroke.key_char.as_deref().is_some_and(|text| text.contains(PREEDIT_MARK))
        })
}

fn any_key_down() -> impl Strategy<Value = KeyDownEvent> {
    (any_keystroke(), any::<bool>(), any::<bool>()).prop_map(
        |(keystroke, is_held, prefer_character_input)| KeyDownEvent {
            keystroke,
            is_held,
            prefer_character_input,
        },
    )
}

/// Everything that can happen to an `InputState`.
#[derive(Debug, Clone)]
enum Action {
    Press(KeyDownEvent),
    Release(Keystroke),
    Modifiers(gpui::Modifiers, bool),
    Compose(String),
    Commit(String),
    Cancel,
    Unmark,
    Focus(bool),
    Paste(String, bool),
    Modes(TerminalModes),
    MouseDown(u8, (f32, f32), gpui::Modifiers, bool),
    MouseUp(u8, (f32, f32), gpui::Modifiers, bool),
    MouseMove(Option<u8>, (f32, f32), gpui::Modifiers, bool),
    Scroll((f32, f32), bool, (f32, f32), gpui::Modifiers, bool),
}

/// The character every preedit string of the property test starts with. No key, no committed
/// text, and no paste of the test contains it.
const PREEDIT_MARK: char = '\u{2603}';

fn any_coordinate() -> impl Strategy<Value = f32> {
    prop_oneof![
        6 => -50.0_f32..1000.0,
        1 => any::<f32>(),
        1 => prop::sample::select(vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX]),
    ]
}

fn any_action() -> impl Strategy<Value = Action> {
    let position = || (any_coordinate(), any_coordinate());
    let plain_text = "[a-z0-9 \\n\\r\\t\u{1b}\u{9b}~\\[]{0,12}";
    prop_oneof![
        6 => any_key_down().prop_map(Action::Press),
        2 => any_keystroke().prop_map(Action::Release),
        1 => (any_modifiers(), any::<bool>()).prop_map(|(m, caps)| Action::Modifiers(m, caps)),
        2 => "[a-zかん]{0,4}".prop_map(|s| Action::Compose(format!("{PREEDIT_MARK}{s}"))),
        1 => Just(Action::Compose(String::new())),
        2 => plain_text.prop_map(Action::Commit),
        1 => Just(Action::Cancel),
        1 => Just(Action::Unmark),
        1 => any::<bool>().prop_map(Action::Focus),
        1 => (plain_text, any::<bool>()).prop_map(|(text, confirmed)| Action::Paste(text, confirmed)),
        1 => any_modes().prop_map(Action::Modes),
        2 => (0_u8..5, position(), any_modifiers(), any::<bool>())
            .prop_map(|(b, p, m, h)| Action::MouseDown(b, p, m, h)),
        2 => (0_u8..5, position(), any_modifiers(), any::<bool>())
            .prop_map(|(b, p, m, h)| Action::MouseUp(b, p, m, h)),
        3 => (prop::option::of(0_u8..5), position(), any_modifiers(), any::<bool>())
            .prop_map(|(b, p, m, h)| Action::MouseMove(b, p, m, h)),
        1 => (position(), any::<bool>(), position(), any_modifiers(), any::<bool>())
            .prop_map(|(d, pixels, p, m, h)| Action::Scroll(d, pixels, p, m, h)),
    ]
}

fn button(index: u8) -> MouseButton {
    match index {
        0 => MouseButton::Left,
        1 => MouseButton::Middle,
        2 => MouseButton::Right,
        3 => MouseButton::Navigate(NavigationDirection::Back),
        _ => MouseButton::Navigate(NavigationDirection::Forward),
    }
}

fn contains_mark(bytes: &[u8]) -> bool {
    let mut mark = [0u8; 4];
    let mark = PREEDIT_MARK.encode_utf8(&mut mark).as_bytes();
    bytes.windows(mark.len()).any(|window| window == mark)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Required test 8: for arbitrary keystrokes and modes, translation never panics and a key
    /// press yields bytes from at most one of the two paths; when the platform delivers text
    /// for the key, from exactly one.
    #[test]
    fn a_key_press_sends_from_at_most_one_path(
        host in any_host(),
        options in any_options(),
        modes in any_modes(),
        event in any_key_down(),
    ) {
        let mut state = InputState::new(host, options);
        state.set_modes(modes);

        let mut key_bytes = Vec::new();
        let disposition = state.key_down(&event, &mut key_bytes);
        prop_assert_eq!(disposition == Disposition::Handled, !key_bytes.is_empty());

        // The backend: text only for a key-down nobody stopped, and never for a dead key.
        let delivers = host.delivers_text(&event.keystroke) && !host.is_dead_key(&event);
        let mut text_bytes = Vec::new();
        if disposition == Disposition::Unhandled && delivers {
            let key_char = event.keystroke.key_char.as_deref().unwrap_or_default();
            state.commit_text(key_char, &mut text_bytes);
        }

        prop_assert!(key_bytes.is_empty() || text_bytes.is_empty(), "sent twice");
        if delivers {
            prop_assert!(!key_bytes.is_empty() || !text_bytes.is_empty(), "lost");
            if !text_bytes.is_empty() {
                let key_char = event.keystroke.key_char.clone().unwrap_or_default();
                prop_assert_eq!(text_bytes, key_char.into_bytes(), "the text path sends the text");
            }
        }

        // The release never panics either, and a release of a text-path press is silent.
        let mut release = Vec::new();
        state.key_up(&KeyUpEvent { keystroke: event.keystroke.clone() }, &mut release);
        if disposition == Disposition::Unhandled {
            prop_assert!(release.is_empty() || !delivers);
        }
    }

    /// Arbitrary event sequences: nothing panics; a preedit string is sent only by a macOS
    /// unmark; a key is sent during a composition only if it ends it; a paste that needs
    /// confirmation sends nothing; a mouse release or drag is the application's exactly when
    /// the press was.
    #[test]
    fn arbitrary_event_sequences_keep_the_invariants(
        host in any_host(),
        options in any_options(),
        actions in prop::collection::vec(any_action(), 0..60),
    ) {
        let mut state = InputState::new(host, options);
        // The buttons whose press the application was given and whose release it has not
        // seen yet. (A lost release found by a move is not followed: a superset is enough.)
        let mut claimed = std::collections::BTreeSet::new();
        for action in actions {
            let mut out = Vec::new();
            let mut preedit_may_be_sent = false;
            match action {
                Action::Press(event) => {
                    let composing = state.composition().is_some();
                    let disposition = state.key_down(&event, &mut out);
                    prop_assert_eq!(disposition == Disposition::Handled, !out.is_empty());
                    // Only a key the input method did not take is sent during a composition,
                    // and it ends the composition.
                    let declined = host.ends_composition(&event.keystroke);
                    prop_assert!(!composing || out.is_empty() || declined);
                    prop_assert!(!(composing && declined) || state.composition().is_none());
                }
                Action::Release(keystroke) => {
                    let composing = state.composition().is_some();
                    state.key_up(&KeyUpEvent { keystroke }, &mut out);
                    prop_assert!(!composing || out.is_empty());
                }
                Action::Modifiers(modifiers, caps) => {
                    let event = ModifiersChangedEvent { modifiers, capslock: Capslock { on: caps } };
                    state.modifiers_changed(&event, &mut out);
                }
                Action::Compose(text) => {
                    state.set_composition(&text, None);
                    prop_assert_eq!(state.composition().is_some(), !text.is_empty());
                    prop_assert!(out.is_empty());
                }
                Action::Commit(text) => {
                    state.commit_text(&text, &mut out);
                    prop_assert!(state.composition().is_none());
                    prop_assert!(!out.iter().any(|b| *b < 0x20 || *b == 0x7f), "a control byte");
                }
                Action::Cancel => {
                    state.cancel_composition();
                    prop_assert!(state.composition().is_none());
                }
                Action::Unmark => {
                    state.unmark_composition(&mut out);
                    prop_assert!(state.composition().is_none());
                    // Only macOS accepts unmarked text as inserted.
                    prop_assert!(host == HostOs::MacOs || out.is_empty());
                    preedit_may_be_sent = true;
                }
                Action::Focus(focused) => {
                    let was = state.is_focused();
                    let changed = state.focus_changed(focused, &mut out);
                    prop_assert_eq!(changed, was != focused);
                    prop_assert!(changed || out.is_empty(), "a report without a change");
                    prop_assert!(!changed || focused || state.composition().is_none());
                    if changed && !focused {
                        claimed.clear();
                    }
                }
                Action::Paste(text, confirmed) => {
                    let outcome = state.paste(&text, confirmed, &mut out);
                    prop_assert_eq!(outcome == PasteOutcome::Sent, !out.is_empty());
                    if !confirmed && state.options().confirm_multiline_paste
                        && !state.modes().bracketed_paste && text.contains(['\n', '\r'])
                    {
                        prop_assert_eq!(outcome, PasteOutcome::NeedsConfirmation(PasteRisk::MultiLine));
                    }
                    prop_assert!(!out.contains(&b'\n'), "newlines are sent as CR");
                }
                Action::Modes(modes) => state.set_modes(modes),
                Action::MouseDown(b, (x, y), modifiers, hovered) => {
                    let d = state.mouse_down(button(b), &pointer(at(x, y), modifiers, hovered), &mut out);
                    prop_assert!(d == Disposition::Handled || out.is_empty());
                    prop_assert!(!modifiers.shift || out.is_empty(), "Shift bypasses reporting");
                    if d == Disposition::Handled {
                        claimed.insert(b);
                    }
                }
                Action::MouseUp(b, (x, y), modifiers, hovered) => {
                    let d = state.mouse_up(button(b), &pointer(at(x, y), modifiers, hovered), &mut out);
                    // A release is the application's only if the press was.
                    let pressed_for_the_application = claimed.remove(&b);
                    prop_assert!(d == Disposition::Unhandled || pressed_for_the_application);
                    // The owner's release sends nothing, except that on Linux it can end the
                    // claim of a side button whose own release was lost.
                    prop_assert!(
                        d == Disposition::Handled || out.is_empty() || host == HostOs::Linux
                    );
                }
                Action::MouseMove(pressed, (x, y), modifiers, hovered) => {
                    let pointer = pointer(at(x, y), modifiers, hovered);
                    let pressed = pressed.map(button);
                    let d = state.mouse_move(pressed, &pointer, &mut out);
                    prop_assert!(d == Disposition::Handled || out.is_empty());
                    if pressed.is_some() && claimed.is_empty() {
                        prop_assert!(out.is_empty(), "the owner's drag was reported");
                        prop_assert_eq!(d, Disposition::Unhandled);
                    }
                    // The same position again never reports again.
                    let mut again = Vec::new();
                    state.mouse_move(pressed, &pointer, &mut again);
                    prop_assert!(again.is_empty(), "motion inside one cell reported twice");
                }
                Action::Scroll((dx, dy), pixels, (x, y), modifiers, hovered) => {
                    let delta = if pixels {
                        ScrollDelta::Pixels(point(px(dx), px(dy)))
                    } else {
                        ScrollDelta::Lines(point(dx, dy))
                    };
                    let d = state.scroll(delta, &pointer(at(x, y), modifiers, hovered), &mut out);
                    prop_assert!(d == Disposition::Handled || out.is_empty());
                    prop_assert!(!modifiers.shift || out.is_empty());
                }
            }
            prop_assert!(preedit_may_be_sent || !contains_mark(&out), "a preedit string was sent");
            if state.modes().mouse == MouseMode::Off {
                prop_assert!(!state.reports_mouse(&NO_MODS));
            }
        }
    }

    /// `cell_at` and `nearest_cell` never leave the grid, for any numbers.
    #[test]
    fn cells_are_always_inside_the_grid(
        position in (any_coordinate(), any_coordinate()),
        origin in (any_coordinate(), any_coordinate()),
        cell in (prop_oneof![0.5_f32..40.0, any::<f32>()], prop_oneof![0.5_f32..40.0, any::<f32>()]),
        cols in 0_u16..400,
        rows in 0_u16..200,
    ) {
        let (position, origin) = (at(position.0, position.1), at(origin.0, origin.1));
        let cell = size(px(cell.0), px(cell.1));
        let exact = cell_at(position, origin, cell, cols, rows);
        let nearest = nearest_cell(position, origin, cell, cols, rows);
        for (column, row) in exact.into_iter().chain(nearest) {
            prop_assert!(column < cols && row < rows);
        }
        if let Some(found) = exact {
            prop_assert_eq!(Some(found), nearest, "inside the grid both agree");
        }
    }
}

// ---- cost (spec §2.4) ------------------------------------------------------------------------

/// Prints the cost of the input path per key press (run with `--no-capture` to see it). The
/// number is a measurement for the report, not a gate: the only assertions are on the bytes.
#[test]
fn cost_of_a_key_press() {
    const PRESSES: usize = 300_000;
    let plain = typed("a", "a");
    let arrow = named("up");
    let chord = with(named("c"), |m| m.control = true);
    for (name, modes) in [("legacy", TerminalModes::default()), ("kitty 15", kitty(15))] {
        let mut sim = Sim::new(HostOs::Windows, modes);
        let mut out = Vec::with_capacity(64);
        let mut total = 0_usize;
        let started = std::time::Instant::now();
        for index in 0..PRESSES {
            out.clear();
            let event = [&plain, &arrow, &chord][index % 3];
            if sim.state.key_down(event, &mut out) == Disposition::Unhandled {
                sim.state.commit_text("a", &mut out);
            }
            total += out.len();
        }
        let per_key = started.elapsed().as_nanos() / PRESSES as u128;
        println!("input path, {name}: {per_key} ns per key press ({PRESSES} presses)");
        // "a", `CSI A`, 0x03 in legacy; `CSI 97 u`, `CSI A`, `CSI 99;5 u` under kitty 15.
        let bytes_per_round = if name == "legacy" { 1 + 3 + 1 } else { 5 + 3 + 7 };
        assert_eq!(total, PRESSES / 3 * bytes_per_round);
    }
}

// ---- WP M1-22: typing versus chords, and a grid anywhere ----------------------------------------

/// `InputState::types_text`: the user's intent, by host and settings, whatever the keyboard
/// mode encodes.
#[test]
fn types_text_tells_typing_from_chords() {
    let with = |keys: &'static str, text: Option<&str>| {
        let mut keystroke = Keystroke::parse(keys).expect("a keystroke");
        keystroke.key_char = text.map(str::to_owned);
        keystroke
    };
    let windows = InputState::new(HostOs::Windows, InputOptions::default());
    assert!(windows.types_text(&with("a", Some("a"))));
    assert!(windows.types_text(&with("shift-a", Some("A"))));
    assert!(windows.types_text(&with("space", Some(" "))), "Space is text; the owner judges it");
    assert!(windows.types_text(&with("ctrl-alt-q", Some("@"))), "AltGr");
    assert!(!windows.types_text(&with("ctrl-alt-q", None)), "a chord without text");
    assert!(!windows.types_text(&with("ctrl-c", Some("c"))));
    assert!(!windows.types_text(&with("alt-b", Some("b"))), "Alt is Meta");
    assert!(!windows.types_text(&with("win-e", Some("e"))));
    assert!(!windows.types_text(&with("enter", Some("\r"))), "a control character");
    assert!(!windows.types_text(&with("f5", None)));
    // Under a mode that encodes every key, `a` is still typing.
    let mut kitty = InputState::new(HostOs::Windows, InputOptions::default());
    kitty.set_modes(TerminalModes { kitty_flags: 15, ..TerminalModes::default() });
    assert!(kitty.types_text(&with("a", Some("a"))));
    let no_altgr = InputOptions { altgr_is_text: false, ..InputOptions::default() };
    assert!(!InputState::new(HostOs::Windows, no_altgr).types_text(&with("ctrl-alt-q", Some("@"))));
    for host in [HostOs::MacOs, HostOs::Linux] {
        let state = InputState::new(host, InputOptions::default());
        assert!(!state.types_text(&with("ctrl-alt-q", Some("@"))), "{host:?}: no AltGr rule");
        assert!(!state.types_text(&with("alt-b", Some("∫"))), "{host:?}: Option is Meta");
    }
    let composing = InputOptions { option_as_meta: OptionAsMeta::None, ..InputOptions::default() };
    let mac = InputState::new(HostOs::MacOs, composing);
    assert!(mac.types_text(&with("alt-b", Some("∫"))), "a composing Option types");
    assert!(!mac.types_text(&with("cmd-b", Some("b"))));
    assert!(!mac.types_text(&with("fn-b", Some("b"))));
}

/// The cell coordinates of every SGR report in `out`.
fn reported_cells(out: &str) -> Vec<(u32, u32)> {
    out.split("\x1b[<")
        .filter(|report| !report.is_empty())
        .map(|report| {
            let body = report.trim_end_matches(['M', 'm']);
            let numbers: Vec<u32> = body.split(';').map(|n| n.parse().expect("a number")).collect();
            assert_eq!(numbers.len(), 3, "{report:?}");
            (numbers[1], numbers[2])
        })
        .collect()
}

/// True when the 1-based `cell` is a cell of `grid`.
fn names_a_cell_of(grid: &GridGeometry, (col, row): (u32, u32)) -> bool {
    (1..=u32::from(grid.cols)).contains(&col) && (1..=u32::from(grid.rows)).contains(&row)
}

/// A grid anywhere relative to the element: its origin left of or above it, cells of any
/// size, and sometimes no cells at all (a screen that is not in the element).
fn any_grid() -> impl Strategy<Value = GridGeometry> {
    (-2000f32..2000., -2000f32..2000., 1f32..40., 1f32..40., 0u16..300, 0u16..200).prop_map(
        |(x, y, width, height, cols, rows)| GridGeometry {
            origin: point(px(x), px(y)),
            cell: size(px(width), px(height)),
            cols,
            rows,
        },
    )
}

fn any_position() -> impl Strategy<Value = Point<Pixels>> {
    (-3000f32..3000., -3000f32..3000.).prop_map(|(x, y)| point(px(x), px(y)))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// WP M1-22: for an arbitrary origin, cell size and pointer, the reported cell is inside
    /// the grid or nothing is reported; also when the grid moves or changes size during a
    /// drag (a list that scrolls, a resize), or loses its cells (the release is then not
    /// reported at all). A release on a focus loss is clamped to the grid as it is then.
    #[test]
    fn a_report_names_a_cell_of_the_grid_or_nothing_is_reported(
        first in any_grid(),
        second in any_grid(),
        press in any_position(),
        moves in prop::collection::vec(any_position(), 0..6),
        release in any_position(),
        wheel in any_position(),
    ) {
        let mut m = Mouse::new(MouseMode::AnyEvent, true);
        let at = |grid: GridGeometry, position| PointerAt {
            position,
            modifiers: NO_MODS,
            hovered: true,
            grid,
        };
        let (_, out) = m.press(LEFT, at(first, press));
        let over = first.cell_at(press);
        prop_assert_eq!(!out.is_empty(), over.is_some(), "{:?}", out);
        for cell in reported_cells(&out) {
            prop_assert!(names_a_cell_of(&first, cell), "{:?} of {:?}", cell, first);
            prop_assert_eq!(over.map(|(c, r)| (u32::from(c) + 1, u32::from(r) + 1)), Some(cell));
        }
        // The owner describes the grid it moves to, as the element does.
        m.state.set_grid_cells(second.cols, second.rows);
        for position in moves {
            let (_, out) = m.motion(at(second, position));
            for cell in reported_cells(&out) {
                prop_assert!(names_a_cell_of(&second, cell), "{:?} of {:?}", cell, second);
            }
        }
        let (_, out) = m.release(LEFT, at(second, release));
        for cell in reported_cells(&out) {
            prop_assert!(names_a_cell_of(&second, cell), "{:?}: {:?} then {:?}", cell, first, second);
        }
        // A press that was reported is released, unless no grid is left to name a cell of.
        let second_has_cells = second.cols > 0 && second.rows > 0;
        if over.is_some() {
            prop_assert_eq!(!out.is_empty(), second_has_cells, "{:?}", out);
        }
        // The release on a focus loss after another press: clamped to the grid as well.
        let (_, out) = m.press(LEFT, at(second, release));
        m.state.set_grid_cells(first.cols, first.rows);
        let mut lost = Vec::new();
        m.state.focus_changed(true, &mut lost);
        m.state.focus_changed(false, &mut lost);
        let lost = String::from_utf8_lossy(&lost).into_owned();
        for cell in reported_cells(&lost) {
            prop_assert!(names_a_cell_of(&first, cell), "{:?} after {:?}", cell, out);
        }
        let mut out = Vec::new();
        m.state.scroll(ScrollDelta::Lines(point(0., 1.)), &at(second, wheel), &mut out);
        let out = String::from_utf8_lossy(&out).into_owned();
        prop_assert_eq!(!out.is_empty(), second.cell_at(wheel).is_some(), "{:?}", out);
        for cell in reported_cells(&out) {
            prop_assert!(names_a_cell_of(&second, cell), "{:?} of {:?}", cell, second);
        }
    }
}
