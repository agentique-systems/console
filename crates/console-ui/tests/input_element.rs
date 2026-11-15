//! `TerminalInput` on GPUI's headless test platform (spec §7.4, §5.7, §13.2 "Paste").
//!
//! No OS window, no display, and no input injected into the desktop: every event goes into the
//! test window through GPUI's own entry points.
//!
//! # How each path is driven
//!
//! * **Key presses with their text:** `Window::dispatch_keystroke`, which is what
//!   `simulate_keystrokes` calls. It dispatches the key-down and, only if no listener stopped
//!   it, passes `key_char` to the input handler that the element registered
//!   (`gpui/src/window.rs:5823-5846`), whatever modifiers are held.
//! * **Key events alone** (a dead key, keys during a composition): `simulate_event`.
//! * **Marked text (preedit) and cancellation:** the `InputHandler` methods of
//!   `TerminalInput::input_handler`, called with the test window. **This is the one path that
//!   cannot go through the registered handler:** the handler lives in the platform window,
//!   and `TestAppContext::test_window` (`gpui/src/app/test_context.rs:661`) and
//!   `Window::platform_window` are private to `gpui`. The handler under test shares its state
//!   with the registered one, which `a_commit_through_the_registered_handler_ends_the_composition`
//!   shows by committing through the window.
//! * **Mouse:** `simulate_mouse_down` / `_up` / `_move` and `simulate_event(ScrollEvent)`.
//! * **Focus:** `Window::focus`, `Window::blur`, `activate_window`, `deactivate_window`.
//!
//! # What these tests verify, and what only the model verifies
//!
//! "No double send, no lost key" is verified here **against GPUI's own dispatch and the
//! registered input handler** for exactly these cases, in which the headless platform does
//! what the real backends do (key-down first, text only if it was not stopped): a plain
//! letter, Shift+letter, Space, Enter, Tab, Escape, Backspace, Control+C, a letter that a
//! keyboard mode encodes (kitty report-all-keys), AltGr+Q, and the second stroke of a
//! dead-key sequence.
//!
//! The headless platform is not a backend, so the following are verified only **against the
//! model of the backends** in `input_state.rs` (`HostOs::delivers_text`, read from the pinned
//! GPUI source), and on hardware by the checklist in `docs/progress/spikes/M1-14-input.md`:
//! Alt+letter on Windows (`WM_SYSCHAR` never becomes text); the first stroke of a dead key
//! (`WM_DEADCHAR`: here the event is dispatched alone, which states the expectation instead of
//! testing it); the modifier rules of Linux and macOS for text delivery; keypad digits; and
//! the commit of an input method, which is called on the handler directly.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use console_input::{MouseMode, TerminalModes};
use console_ui::input::{
    DEFAULT_ID, DEFAULT_LABEL, HostOs, InputKind, InputRequest, PasteRisk, TerminalInput,
};
use gpui::{
    App, ClipboardEntry, ClipboardItem, Element, ElementId, FocusHandle, InputHandler, KeyBinding,
    KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton, Pixels, Point, Role, ScrollDelta,
    ScrollEvent, TestAppContext, VisualTestContext, Window, WindowHandle, actions, div, point,
    prelude::*, px, size,
};

actions!(
    input_element_test,
    [
        /// An app-reserved action (spec §7.4 priority 2) that the owner binds to a key.
        ReservedByTheApp
    ]
);

type Log = Rc<RefCell<Vec<InputRequest>>>;

/// The owner of a `TerminalInput`: places it at (100, 50) around an 80 × 24 grid of 10 × 20
/// pixel cells, counts the mouse events that reach its own handlers, and has one app-reserved
/// key binding.
struct Owner {
    input: TerminalInput,
    /// Whether the terminal is part of the rendered tree.
    visible: bool,
    clicks: Rc<Cell<usize>>,
    /// Left-button releases that reached the owner's own handler.
    ups: Rc<Cell<usize>>,
    scrolls: Rc<Cell<usize>>,
    reserved: Rc<Cell<usize>>,
}

impl Owner {
    fn new(input: TerminalInput) -> Self {
        Self {
            input,
            visible: true,
            clicks: Rc::default(),
            ups: Rc::default(),
            scrolls: Rc::default(),
            reserved: Rc::default(),
        }
    }
}

impl Render for Owner {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let (clicks, scrolls, reserved) =
            (self.clicks.clone(), self.scrolls.clone(), self.reserved.clone());
        let ups = self.ups.clone();
        let grid = div()
            .w(px(800.))
            .h(px(480.))
            .on_mouse_down(MouseButton::Left, move |_, _, _| clicks.set(clicks.get() + 1))
            .on_mouse_up(MouseButton::Left, move |_, _, _| ups.set(ups.get() + 1))
            .on_scroll(move |_, _, _| scrolls.set(scrolls.get() + 1));
        div()
            .size_full()
            .pl(px(100.))
            .pt(px(50.))
            .on_action(move |_: &ReservedByTheApp, _, _| reserved.set(reserved.get() + 1))
            .when(self.visible, |root| root.child(self.input.element(grid)))
    }
}

struct Fixture {
    window: WindowHandle<Owner>,
    cx: VisualTestContext,
    log: Log,
    focus: FocusHandle,
}

impl Fixture {
    /// Opens an active test window with an unfocused terminal input for `host`.
    fn open(cx: &mut TestAppContext, host: HostOs, modes: TerminalModes) -> Self {
        let log = Log::default();
        let window = cx.add_window({
            let log = log.clone();
            move |_window, cx| {
                let mut input = TerminalInput::for_host(cx, host, move |request, _, _| {
                    log.borrow_mut().push(request);
                });
                input.set_modes(modes);
                input.set_grid(size(px(10.), px(20.)), 80, 24);
                Owner::new(input)
            }
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        // The user's window is the active one. (The test platform activates asynchronously.)
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let focus = window.update(&mut cx, |owner, _, _| owner.input.focus_handle()).unwrap();
        let mut fixture = Self { window, cx, log, focus };
        fixture.draw();
        fixture
    }

    /// Opens the window and gives the terminal the keyboard focus.
    fn focused(cx: &mut TestAppContext, host: HostOs, modes: TerminalModes) -> Self {
        let mut fixture = Self::open(cx, host, modes);
        fixture.focus();
        fixture.log.borrow_mut().clear();
        fixture
    }

    /// Draws a frame, as the platform does after anything changed. Focus changes are
    /// dispatched at the end of a draw, and the input handler is registered by it.
    fn draw(&mut self) {
        self.cx.update(|window, cx| window.draw(cx).clear(cx));
        self.cx.run_until_parked();
    }

    fn focus(&mut self) {
        let focus = self.focus.clone();
        self.cx.update(|window, cx| window.focus(&focus, cx));
        self.draw();
    }

    fn owner<R>(&mut self, f: impl FnOnce(&mut Owner, &mut Window, &mut App) -> R) -> R {
        let result = self.window.update(&mut self.cx, |owner, window, cx| f(owner, window, cx));
        self.draw();
        result.unwrap()
    }

    fn set_modes(&mut self, modes: TerminalModes) {
        self.owner(|owner, _, _| owner.input.set_modes(modes));
    }

    /// A key press as a backend delivers it: the key-down, then its text unless a listener
    /// stopped the key-down.
    fn press(&mut self, keystroke: Keystroke) {
        self.cx.update(|window, cx| window.dispatch_keystroke(keystroke, cx));
        self.cx.run_until_parked();
    }

    /// A key-down event alone: the platform delivers no text for it.
    fn key_down_only(&mut self, keystroke: Keystroke, prefer_character_input: bool) {
        self.cx.simulate_event(KeyDownEvent { keystroke, is_held: false, prefer_character_input });
    }

    /// Calls the terminal's input handler as the platform's text input does.
    fn ime<R>(&mut self, f: impl FnOnce(&mut dyn InputHandler, &mut Window, &mut App) -> R) -> R {
        let mut handler =
            self.window.update(&mut self.cx, |owner, _, _| owner.input.input_handler()).unwrap();
        let result = self.cx.update(|window, cx| f(&mut handler, window, cx));
        self.cx.run_until_parked();
        result
    }

    fn preedit(&mut self) -> Option<String> {
        let composition =
            self.window.update(&mut self.cx, |owner, _, _| owner.input.composition()).unwrap();
        composition.map(|composition| composition.text)
    }

    /// Everything requested since the last call.
    fn take(&mut self) -> Vec<InputRequest> {
        std::mem::take(&mut *self.log.borrow_mut())
    }

    /// The bytes sent since the last call; panics if anything else was requested.
    fn sent(&mut self) -> String {
        let mut bytes = Vec::new();
        for request in self.take() {
            match request {
                InputRequest::Send { bytes: chunk, .. } => {
                    assert!(!chunk.is_empty(), "an empty send");
                    bytes.extend(chunk);
                }
                other => panic!("unexpected request {other:?}"),
            }
        }
        String::from_utf8(bytes).expect("these tests send UTF-8 only")
    }
}

/// The request that sends `bytes` of `kind`.
fn send(kind: InputKind, bytes: impl AsRef<[u8]>) -> InputRequest {
    InputRequest::Send { kind, bytes: bytes.as_ref().to_vec() }
}

fn keystroke(key: &str, key_char: Option<&str>) -> Keystroke {
    Keystroke {
        modifiers: Modifiers::default(),
        key: key.to_owned(),
        key_char: key_char.map(str::to_owned),
    }
}

fn kitty(flags: u8) -> TerminalModes {
    TerminalModes { kitty_flags: flags, ..TerminalModes::default() }
}

/// The middle of cell `(column, row)` in window coordinates.
fn cell(column: u16, row: u16) -> Point<Pixels> {
    point(px(105. + 10. * f32::from(column)), px(60. + 20. * f32::from(row)))
}

const WIN: HostOs = HostOs::Windows;
const NO_BUTTON: Option<MouseButton> = None;

// ---- keys and text -----------------------------------------------------------------------------

#[gpui::test]
fn a_plain_character_is_sent_exactly_once(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, WIN, TerminalModes::default());
    t.press(keystroke("a", Some("a")));
    assert_eq!(t.take(), [send(InputKind::Text, b"a")], "one request, one byte");

    // The whole pipeline of the test platform: `simulate_keystrokes` fills in the text.
    t.cx.simulate_keystrokes("l s space - l shift-a enter");
    assert_eq!(t.sent(), "ls -lA\r");
    t.cx.simulate_keystrokes("ctrl-c up tab escape backspace");
    assert_eq!(t.sent(), "\x03\x1b[A\t\x1b\x7f");
}

#[gpui::test]
fn a_key_that_the_keyboard_mode_encodes_is_sent_exactly_once(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, WIN, kitty(15));
    t.press(keystroke("a", Some("a")));
    assert_eq!(
        t.take(),
        [send(InputKind::Key, b"\x1b[97u")],
        "the key-down was stopped, so its text never reached the input handler"
    );
    t.cx.simulate_event(KeyUpEvent { keystroke: keystroke("a", None) });
    assert_eq!(t.sent(), "\x1b[97;1:3u");

    // The modes follow the session: back to legacy, the same key is plain text again.
    t.set_modes(TerminalModes::default());
    t.press(keystroke("a", Some("a")));
    assert_eq!(t.take(), [send(InputKind::Text, b"a")]);
    t.set_modes(TerminalModes { app_cursor: true, ..TerminalModes::default() });
    t.cx.simulate_keystrokes("up");
    assert_eq!(t.sent(), "\x1bOA");
}

#[gpui::test]
fn an_unfocused_terminal_receives_no_keys(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, TerminalModes::default());
    t.cx.simulate_keystrokes("a enter up");
    assert_eq!(t.take(), []);
    t.focus();
    t.cx.simulate_keystrokes("a");
    assert_eq!(t.sent(), "a");
    // Focus moves away again.
    t.cx.update(|window, cx| window.blur(cx));
    t.draw();
    t.cx.simulate_keystrokes("b");
    assert_eq!(t.take(), []);
}

#[gpui::test]
fn altgr_types_its_character_once(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, WIN, TerminalModes::default());
    let mut alt_gr_q = keystroke("q", Some("@"));
    alt_gr_q.modifiers.control = true;
    alt_gr_q.modifiers.alt = true;
    t.press(alt_gr_q.clone());
    assert_eq!(t.take(), [send(InputKind::Text, b"@")]);
    // STATUS F-14: also when the application asked for every key as an escape sequence
    // without asking for the text.
    t.set_modes(kitty(8));
    t.press(alt_gr_q.clone());
    assert_eq!(t.take(), [send(InputKind::Text, b"@")]);
    t.set_modes(kitty(8 | 16));
    t.press(alt_gr_q);
    assert_eq!(t.take(), [send(InputKind::Key, b"\x1b[113;;64u")]);
    // Control+Alt+Q on a layout without AltGr is a chord.
    let mut chord = keystroke("q", None);
    chord.modifiers.control = true;
    chord.modifiers.alt = true;
    t.set_modes(TerminalModes::default());
    t.press(chord);
    assert_eq!(t.take(), [send(InputKind::Key, b"\x1b\x11")]);
}

#[gpui::test]
fn a_windows_dead_key_sequence_sends_the_composed_character_once(cx: &mut TestAppContext) {
    for modes in [TerminalModes::default(), kitty(15)] {
        let mut t = Fixture::focused(cx, WIN, modes);
        // The dead key: Windows posts `WM_DEADCHAR`, which never becomes text.
        t.key_down_only(keystroke("´", Some("´")), true);
        t.cx.simulate_event(KeyUpEvent { keystroke: keystroke("´", None) });
        assert_eq!(t.take(), [], "the dead key alone sends nothing");
        // The base letter: `key_char` is already the composed character.
        t.press(keystroke("e", Some("é")));
        assert_eq!(t.take(), [send(InputKind::Text, "é")]);
        t.cx.simulate_event(KeyUpEvent { keystroke: keystroke("e", None) });
        assert_eq!(t.take(), [], "no release for a key that was text");
    }
}

#[gpui::test]
fn an_ime_composition_sends_only_the_committed_text(cx: &mut TestAppContext) {
    for host in [HostOs::Windows, HostOs::MacOs, HostOs::Linux] {
        for modes in [TerminalModes::default(), kitty(15)] {
            let mut t = Fixture::focused(cx, host, modes);
            assert_eq!(t.ime(|h, window, cx| h.marked_text_range(window, cx)), None);

            t.ime(|h, window, cx| {
                h.replace_and_mark_text_in_range(None, "k", Some(1..1), window, cx)
            });
            assert_eq!(t.preedit().as_deref(), Some("k"));
            t.ime(|h, window, cx| {
                h.replace_and_mark_text_in_range(None, "か", Some(1..1), window, cx)
            });
            t.ime(|h, window, cx| {
                h.replace_and_mark_text_in_range(None, "かん", Some(2..2), window, cx)
            });
            assert_eq!(t.preedit().as_deref(), Some("かん"), "the preedit string is exposed");
            // What the platform asks while composing (macOS needs the marked range to route
            // keys to the input method first).
            assert_eq!(t.ime(|h, window, cx| h.marked_text_range(window, cx)), Some(0..2));
            let selection = t.ime(|h, window, cx| h.selected_text_range(false, window, cx));
            assert_eq!(selection.map(|s| s.range), Some(2..2));
            let text = t.ime(|h, window, cx| h.text_for_range(1..2, &mut None, window, cx));
            assert_eq!(text.as_deref(), Some("ん"));

            // Keys that still reach the key listeners belong to the input method.
            t.key_down_only(keystroke("n", Some("n")), false);
            t.key_down_only(keystroke("enter", None), false);
            t.key_down_only(keystroke("left", None), false);
            t.cx.simulate_event(KeyUpEvent { keystroke: keystroke("n", None) });
            assert_eq!(t.take(), [], "{host:?}: nothing is sent while composing");
            assert_eq!(t.preedit().as_deref(), Some("かん"));

            t.ime(|h, window, cx| h.replace_text_in_range(None, "漢", window, cx));
            assert_eq!(t.take(), [send(InputKind::Text, "漢")], "{host:?}");
            assert_eq!(t.preedit(), None);
            assert_eq!(t.ime(|h, window, cx| h.marked_text_range(window, cx)), None);
            // Keys are keys again.
            t.cx.simulate_keystrokes("left");
            assert_eq!(t.sent(), "\x1b[D");
        }
    }
}

/// The registered handler and `TerminalInput::input_handler` are one state: text committed
/// through the window (here the completing key of a Linux compose sequence, whose key-down
/// carries the composed character) ends a composition started through the handler.
#[gpui::test]
fn a_commit_through_the_registered_handler_ends_the_composition(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, HostOs::Linux, kitty(15));
    t.ime(|h, window, cx| h.replace_and_mark_text_in_range(None, "´", None, window, cx));
    t.key_down_only(keystroke("dead_acute", None), false);
    assert_eq!(t.take(), []);
    assert_eq!(t.preedit().as_deref(), Some("´"));
    t.press(keystroke("eacute", Some("é")));
    assert_eq!(t.take(), [send(InputKind::Text, "é")]);
    assert_eq!(t.preedit(), None);
}

#[gpui::test]
fn a_cancelled_composition_sends_nothing(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, WIN, TerminalModes::default());
    // Escape in the input method: the preedit string is emptied (Windows IMM32, macOS).
    t.ime(|h, window, cx| h.replace_and_mark_text_in_range(None, "にほ", None, window, cx));
    t.ime(|h, window, cx| h.replace_and_mark_text_in_range(None, "", None, window, cx));
    assert_eq!(t.preedit(), None);
    // The marked range is deleted (Linux), or an empty result arrives (Windows).
    t.ime(|h, window, cx| h.replace_and_mark_text_in_range(None, "にほ", None, window, cx));
    let marked = t.ime(|h, window, cx| h.marked_text_range(window, cx));
    t.ime(|h, window, cx| h.replace_text_in_range(marked, "", window, cx));
    assert_eq!(t.preedit(), None);
    // `unmark_text`: the preedit string is discarded.
    t.ime(|h, window, cx| h.replace_and_mark_text_in_range(None, "にほ", None, window, cx));
    t.ime(|h, window, cx| h.unmark_text(window, cx));
    assert_eq!(t.preedit(), None);
    // The terminal loses the focus while composing.
    t.ime(|h, window, cx| h.replace_and_mark_text_in_range(None, "にほ", None, window, cx));
    t.cx.update(|window, cx| window.blur(cx));
    t.draw();
    assert_eq!(t.preedit(), None);

    assert_eq!(t.take(), [], "nothing was sent at any point");
    t.focus();
    t.cx.simulate_keystrokes("a");
    assert_eq!(t.sent(), "a", "and typing works afterwards");
}

/// `unmark_text` is host-dependent: macOS accepts the marked text as inserted (AppKit's
/// contract), the other hosts discard it (`a_cancelled_composition_sends_nothing`).
#[gpui::test]
fn unmarking_commits_the_preedit_on_macos(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, HostOs::MacOs, TerminalModes::default());
    t.ime(|h, window, cx| h.replace_and_mark_text_in_range(None, "にほん", None, window, cx));
    t.ime(|h, window, cx| h.unmark_text(window, cx));
    assert_eq!(t.take(), [send(InputKind::Text, "にほん")]);
    assert_eq!(t.preedit(), None);
    t.ime(|h, window, cx| h.unmark_text(window, cx));
    assert_eq!(t.take(), [], "nothing marked, nothing sent");
}

/// Review finding 2, through the window: a composition that the platform never ends (X11: a
/// dead key, then a Control chord whose letter completes the sequence) is ended by the chord,
/// and Enter works again.
#[gpui::test]
fn a_chord_ends_a_composition_that_the_platform_never_ended(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, HostOs::Linux, TerminalModes::default());
    t.ime(|h, window, cx| h.replace_and_mark_text_in_range(None, "´", None, window, cx));
    t.key_down_only(keystroke("dead_acute", None), false);
    let mut composed_chord = keystroke("cacute", Some("ć"));
    composed_chord.modifiers.control = true;
    t.key_down_only(composed_chord, false);
    assert_eq!(t.take(), []);
    assert_eq!(t.preedit(), None, "the stale composition is gone");
    t.cx.simulate_keystrokes("enter ctrl-c");
    assert_eq!(t.sent(), "\r\x03");
    // Escape during a composition only ends it.
    t.ime(|h, window, cx| h.replace_and_mark_text_in_range(None, "か", None, window, cx));
    t.cx.simulate_keystrokes("escape");
    assert_eq!(t.take(), []);
    assert_eq!(t.preedit(), None);
    t.cx.simulate_keystrokes("escape");
    assert_eq!(t.sent(), "\x1b");
}

#[gpui::test]
fn committed_text_is_never_bracketed_and_never_contains_control_characters(
    cx: &mut TestAppContext,
) {
    let modes = TerminalModes { bracketed_paste: true, ..TerminalModes::default() };
    let mut t = Fixture::focused(cx, WIN, modes);
    t.ime(|h, window, cx| h.replace_text_in_range(None, "日本\x1b[201~\r\n語", window, cx));
    assert_eq!(t.sent(), "日本[201~語");
}

// ---- priority (spec §7.4) ----------------------------------------------------------------------

#[gpui::test]
fn the_owners_key_bindings_intercept_before_the_encoder(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, WIN, TerminalModes::default());
    t.cx.update(|_, cx| {
        cx.bind_keys([KeyBinding::new(
            "ctrl-t",
            ReservedByTheApp,
            Some("TerminalInput && !passthrough"),
        )]);
    });
    t.cx.simulate_keystrokes("ctrl-t");
    assert_eq!(t.take(), [], "the app-reserved binding took the key");
    assert_eq!(t.owner(|owner, _, _| owner.reserved.get()), 1);

    // Passthrough changes nothing in the element; it only stops the binding from matching.
    t.owner(|owner, _, _| owner.input.set_passthrough(true));
    assert!(t.owner(|owner, _, _| owner.input.passthrough()));
    t.cx.simulate_keystrokes("ctrl-t");
    assert_eq!(t.sent(), "\x14", "the same key now reaches the terminal");
    assert_eq!(t.owner(|owner, _, _| owner.reserved.get()), 1);
}

// ---- paste -------------------------------------------------------------------------------------

#[gpui::test]
fn paste_from_the_clipboard(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, WIN, TerminalModes::default());
    // An empty clipboard.
    t.owner(|owner, window, cx| owner.input.paste_clipboard(window, cx));
    assert_eq!(t.take(), []);

    t.cx.write_to_clipboard(ClipboardItem::new_string("ls -la".to_owned()));
    t.owner(|owner, window, cx| owner.input.paste_clipboard(window, cx));
    assert_eq!(t.take(), [send(InputKind::Paste, b"ls -la")]);

    // Bracketed paste follows mode 2004.
    t.set_modes(TerminalModes { bracketed_paste: true, ..TerminalModes::default() });
    t.cx.write_to_clipboard(ClipboardItem::new_string("a\r\nb\n".to_owned()));
    t.owner(|owner, window, cx| owner.input.paste_clipboard(window, cx));
    assert_eq!(t.sent(), "\x1b[200~a\rb\r\x1b[201~");

    // Something that is not text: files, an image, nothing at all.
    t.cx.write_to_clipboard(ClipboardItem { entries: Vec::new() });
    t.owner(|owner, window, cx| owner.input.paste_clipboard(window, cx));
    let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, vec![0x89, b'P', b'N', b'G']);
    t.cx.write_to_clipboard(ClipboardItem { entries: vec![ClipboardEntry::Image(image)] });
    t.owner(|owner, window, cx| owner.input.paste_clipboard(window, cx));
    let files = gpui::ExternalPaths(vec![std::path::PathBuf::from("C:/secret.txt")].into());
    t.cx.write_to_clipboard(ClipboardItem { entries: vec![ClipboardEntry::ExternalPaths(files)] });
    t.owner(|owner, window, cx| owner.input.paste_clipboard(window, cx));
    assert_eq!(t.take(), [], "file paths are not pasted as text");
}

#[gpui::test]
fn a_multi_line_paste_asks_first_and_sends_nothing_until_confirmed(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, WIN, TerminalModes::default());
    let text = "echo one\necho two\n";
    t.cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
    t.owner(|owner, window, cx| owner.input.paste_clipboard(window, cx));
    assert_eq!(
        t.take(),
        [InputRequest::ConfirmPaste { text: text.to_owned(), reason: PasteRisk::MultiLine }],
        "the request carries the text unchanged, and nothing was sent"
    );
    // The user agrees.
    t.owner(|owner, window, cx| owner.input.paste(text, true, window, cx));
    assert_eq!(t.take(), [send(InputKind::Paste, b"echo one\recho two\r")]);
    // The user declines: the owner simply does not call `paste` again. Nothing is pending.
    t.cx.simulate_keystrokes("a");
    assert_eq!(t.sent(), "a");
}

#[gpui::test]
fn a_paste_that_sanitisation_empties_rings_the_bell(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, WIN, TerminalModes::default());
    t.owner(|owner, window, cx| owner.input.paste("\x1b\x07", false, window, cx));
    assert_eq!(t.take(), [InputRequest::Bell]);
    t.owner(|owner, window, cx| owner.input.paste("", false, window, cx));
    assert_eq!(t.take(), []);
    // Control characters inside text are removed without a bell.
    t.owner(|owner, window, cx| owner.input.paste("a\x1b[201~\x07b", false, window, cx));
    assert_eq!(t.sent(), "a[201~b");
}

/// A large paste is handed to the owner whole, and the reused output buffer still works after.
#[gpui::test]
fn a_large_paste_arrives_complete(cx: &mut TestAppContext) {
    let modes = TerminalModes { bracketed_paste: true, ..TerminalModes::default() };
    let mut t = Fixture::focused(cx, WIN, modes);
    let text = "0123456789abcdef\n".repeat(4096);
    t.owner(|owner, window, cx| owner.input.paste(&text, false, window, cx));
    let sent = t.sent();
    assert_eq!(sent.len(), text.len() + 12, "the payload and the two markers");
    assert_eq!(sent, format!("\x1b[200~{}\x1b[201~", text.replace('\n', "\r")));
    t.cx.simulate_keystrokes("a up");
    assert_eq!(t.take(), [send(InputKind::Text, b"a"), send(InputKind::Key, b"\x1b[A")]);
}

#[gpui::test]
fn the_keyboards_copy_and_paste_keys(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, HostOs::Linux, TerminalModes::default());
    t.cx.write_to_clipboard(ClipboardItem::new_string("pasted".to_owned()));
    t.key_down_only(keystroke("paste", None), false);
    assert_eq!(t.take(), [send(InputKind::Paste, b"pasted")]);
    t.key_down_only(keystroke("copy", None), false);
    assert_eq!(t.take(), [InputRequest::CopySelection]);
    // A platform-initiated paste arrives through the input handler.
    let item = ClipboardItem::new_string("x\ny".to_owned());
    t.ime(|h, window, cx| h.paste(item, window, cx));
    assert_eq!(
        t.take(),
        [InputRequest::ConfirmPaste { text: "x\ny".to_owned(), reason: PasteRisk::MultiLine }]
    );
}

// ---- mouse -------------------------------------------------------------------------------------

fn mouse(mode: MouseMode) -> TerminalModes {
    TerminalModes { mouse: mode, mouse_sgr: true, ..TerminalModes::default() }
}

fn scroll(position: Point<Pixels>, lines: f32, modifiers: Modifiers) -> ScrollEvent {
    ScrollEvent {
        position,
        delta: ScrollDelta::Lines(point(0., lines)),
        modifiers,
        ..ScrollEvent::default()
    }
}

#[gpui::test]
fn mouse_events_are_reported_in_cells_of_the_painted_grid(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, mouse(MouseMode::ButtonEvent));
    let none = Modifiers::none();
    t.cx.simulate_mouse_down(cell(2, 3), MouseButton::Left, none);
    assert_eq!(t.sent(), "\x1b[<0;3;4M", "the grid starts at (100, 50) in the window");
    assert!(t.cx.update(|window, _| t.focus.is_focused(window)), "a click focuses the terminal");
    assert_eq!(t.owner(|owner, _, _| owner.clicks.get()), 0, "the owner never saw the click");

    // A drag: one report per cell.
    t.cx.simulate_mouse_move(cell(2, 3) + point(px(3.), px(3.)), MouseButton::Left, none);
    assert_eq!(t.take(), []);
    t.cx.simulate_mouse_move(cell(3, 3), MouseButton::Left, none);
    t.cx.simulate_mouse_move(cell(3, 3) + point(px(2.), px(-4.)), MouseButton::Left, none);
    assert_eq!(t.sent(), "\x1b[<32;4;4M");
    // Out of the grid, and released there.
    t.cx.simulate_mouse_move(point(px(20.), px(10.)), MouseButton::Left, none);
    assert_eq!(t.sent(), "\x1b[<32;1;1M");
    t.cx.simulate_mouse_up(point(px(20.), px(10.)), MouseButton::Left, none);
    assert_eq!(t.sent(), "\x1b[<0;1;1m");

    // The wheel.
    t.cx.simulate_event(scroll(cell(5, 5), 1., none));
    t.cx.simulate_event(scroll(cell(5, 5), -2., none));
    assert_eq!(t.sent(), "\x1b[<64;6;6M\x1b[<65;6;6M\x1b[<65;6;6M");
    assert_eq!(t.owner(|owner, _, _| owner.scrolls.get()), 0);

    // The last cell, and just outside the grid.
    t.cx.simulate_mouse_down(cell(79, 23), MouseButton::Right, none);
    t.cx.simulate_mouse_up(cell(79, 23), MouseButton::Right, none);
    assert_eq!(t.sent(), "\x1b[<2;80;24M\x1b[<2;80;24m");
    t.cx.simulate_mouse_down(point(px(905.), px(60.)), MouseButton::Left, none);
    t.cx.simulate_mouse_up(point(px(905.), px(60.)), MouseButton::Left, none);
    assert_eq!(t.take(), []);
}

#[gpui::test]
fn shift_or_no_mouse_mode_leaves_the_mouse_to_the_owner(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, mouse(MouseMode::AnyEvent));
    let shift = Modifiers::shift();
    t.cx.simulate_mouse_down(cell(2, 3), MouseButton::Left, shift);
    t.cx.simulate_mouse_move(cell(4, 3), MouseButton::Left, shift);
    t.cx.simulate_mouse_up(cell(4, 3), MouseButton::Left, shift);
    t.cx.simulate_event(scroll(cell(4, 3), 1., shift));
    assert_eq!(t.take(), [], "Shift bypasses mouse reporting");
    assert_eq!(t.owner(|owner, _, _| (owner.clicks.get(), owner.scrolls.get())), (1, 1));
    assert!(!t.owner(|owner, _, _| owner.input.reports_mouse(&shift)));
    assert!(t.owner(|owner, _, _| owner.input.reports_mouse(&Modifiers::none())));
    assert!(t.cx.update(|window, _| t.focus.is_focused(window)), "the click still focuses");

    // Without a mouse mode nothing is reported and everything is the owner's.
    t.set_modes(TerminalModes::default());
    let none = Modifiers::none();
    t.cx.simulate_mouse_down(cell(2, 3), MouseButton::Left, none);
    t.cx.simulate_mouse_move(cell(4, 3), MouseButton::Left, none);
    t.cx.simulate_mouse_up(cell(4, 3), MouseButton::Left, none);
    t.cx.simulate_event(scroll(cell(4, 3), 1., none));
    assert_eq!(t.take(), []);
    assert_eq!(t.owner(|owner, _, _| (owner.clicks.get(), owner.scrolls.get())), (2, 2));
}

/// Review finding 1a, through the window: a press the owner got (Shift held) is the owner's to
/// the end. The application gets no release, and the owner gets its mouse-up.
#[gpui::test]
fn a_press_that_went_to_the_owner_is_released_to_the_owner(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, mouse(MouseMode::AnyEvent));
    let none = Modifiers::none();
    t.cx.simulate_mouse_down(cell(2, 3), MouseButton::Left, Modifiers::shift());
    // Shift goes up while the button is still down.
    t.cx.simulate_mouse_move(cell(4, 3), MouseButton::Left, none);
    t.cx.simulate_mouse_up(cell(4, 3), MouseButton::Left, none);
    assert_eq!(t.take(), [], "no drag and no release without a press");
    assert_eq!(t.owner(|owner, _, _| (owner.clicks.get(), owner.ups.get())), (1, 1));

    // A press the application got: the owner sees neither the press nor the release, also
    // when the button goes up outside the grid.
    t.cx.simulate_mouse_down(cell(2, 3), MouseButton::Left, none);
    t.cx.simulate_mouse_down(cell(2, 3), MouseButton::Right, none);
    t.cx.simulate_mouse_up(point(px(20.), px(10.)), MouseButton::Left, none);
    t.cx.simulate_mouse_up(point(px(20.), px(10.)), MouseButton::Right, none);
    assert_eq!(t.sent(), "\x1b[<0;3;4M\x1b[<2;3;4M\x1b[<0;1;1m\x1b[<2;1;1m");
    assert_eq!(t.owner(|owner, _, _| (owner.clicks.get(), owner.ups.get())), (1, 1));
}

#[gpui::test]
fn motion_is_reported_once_per_cell(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, mouse(MouseMode::AnyEvent));
    let none = Modifiers::none();
    for offset in [0., 1., 2., 3., 4.] {
        t.cx.simulate_mouse_move(cell(7, 2) + point(px(offset), px(-offset)), NO_BUTTON, none);
    }
    assert_eq!(t.sent(), "\x1b[<35;8;3M", "five events in one cell, one report");
    t.cx.simulate_mouse_move(cell(8, 2), NO_BUTTON, none);
    t.cx.simulate_mouse_move(cell(8, 2), NO_BUTTON, none);
    assert_eq!(t.sent(), "\x1b[<35;9;3M");
}

// ---- the grid's origin (WP M1-22) --------------------------------------------------------------

/// The middle of cell `(column, row)` of a grid of 10 × 20 cells whose cell (0, 0) is at
/// `origin` inside the element at (100, 50).
fn cell_from(origin: Point<Pixels>, column: u16, row: u16) -> Point<Pixels> {
    point(
        px(105.) + origin.x + px(10. * f32::from(column)),
        px(60.) + origin.y + px(20. * f32::from(row)),
    )
}

impl Fixture {
    /// A click with the left button at `position`.
    fn click(&mut self, position: Point<Pixels>, modifiers: Modifiers) {
        self.cx.simulate_mouse_down(position, MouseButton::Left, modifiers);
        self.cx.simulate_mouse_up(position, MouseButton::Left, modifiers);
    }

    /// Gives the terminal a grid of 20 × 5 cells of 10 × 20 pixels at `origin`.
    fn small_grid_at(&mut self, origin: Option<Point<Pixels>>) {
        self.owner(|owner, _, _| {
            owner.input.set_grid(size(px(10.), px(20.)), 20, 5);
            owner.input.set_grid_origin(origin);
        });
    }
}

#[gpui::test]
fn mouse_cells_count_from_the_grid_origin(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, mouse(MouseMode::AnyEvent));
    let none = Modifiers::none();
    // At the element's corner, inside it, and at a fraction of a pixel near its far corner
    // (the grid ends 3 pixels above the element's bottom edge).
    for origin in [point(px(0.), px(0.)), point(px(30.), px(100.)), point(px(555.5), px(377.))] {
        t.small_grid_at(Some(origin));
        t.click(cell_from(origin, 0, 0), none);
        t.click(cell_from(origin, 19, 4), none);
        t.click(cell_from(origin, 7, 2), none);
        assert_eq!(
            t.sent(),
            "\x1b[<0;1;1M\x1b[<0;1;1m\x1b[<0;20;5M\x1b[<0;20;5m\x1b[<0;8;3M\x1b[<0;8;3m",
            "origin {origin:?}"
        );
        // The grid's edges: the last fraction of a pixel inside is a cell; the first
        // outside, though still in the element, is not, and the owner gets it.
        let inside = [
            cell_from(origin, 19, 0) + point(px(4.9), px(0.)),
            cell_from(origin, 0, 4) + point(px(0.), px(9.9)),
            cell_from(origin, 0, 0) - point(px(5.), px(10.)),
        ];
        for position in inside {
            t.click(position, none);
        }
        assert_eq!(
            t.sent(),
            "\x1b[<0;20;1M\x1b[<0;20;1m\x1b[<0;1;5M\x1b[<0;1;5m\x1b[<0;1;1M\x1b[<0;1;1m",
            "origin {origin:?}"
        );
        let clicks = t.owner(|owner, _, _| owner.clicks.get());
        let outside = [
            cell_from(origin, 19, 0) + point(px(5.1), px(0.)),
            cell_from(origin, 0, 4) + point(px(0.), px(10.1)),
            cell_from(origin, 0, 0) - point(px(0.), px(10.1)),
            cell_from(origin, 0, 0) - point(px(5.1), px(0.)),
        ];
        let in_element = |p: Point<Pixels>| {
            p.x >= px(100.) && p.x < px(900.) && p.y >= px(50.) && p.y < px(530.)
        };
        let owners = outside.iter().filter(|p| in_element(**p)).count();
        for position in outside {
            t.click(position, none);
            t.cx.simulate_mouse_move(position, NO_BUTTON, none);
            t.cx.simulate_event(scroll(position, 1., none));
        }
        assert_eq!(t.take(), [], "no report outside the grid, origin {origin:?}");
        assert_eq!(t.owner(|owner, _, _| owner.clicks.get()), clicks + owners);
    }
}

/// A grid whose first rows are above the element (a screen partly scrolled out of a list):
/// the rows in the element name their own cells; the rows above it are not the element's.
#[gpui::test]
fn a_grid_that_starts_above_the_element_keeps_its_rows(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, mouse(MouseMode::ButtonEvent));
    let none = Modifiers::none();
    // Three and a half rows above the element's top edge.
    let origin = point(px(0.), px(-70.));
    t.small_grid_at(Some(origin));
    t.click(cell_from(origin, 2, 4), none);
    assert_eq!(t.sent(), "\x1b[<0;3;5M\x1b[<0;3;5m");
    // Row 3 is half in the element: its lower half is.
    t.click(cell_from(origin, 2, 3) + point(px(0.), px(5.)), none);
    assert_eq!(t.sent(), "\x1b[<0;3;4M\x1b[<0;3;4m");
    // Rows 0 to 2, and the upper half of row 3, are outside the element.
    for position in [cell_from(origin, 2, 1), cell_from(origin, 2, 3) - point(px(0.), px(5.))] {
        t.click(position, none);
    }
    assert_eq!(t.take(), []);
}

/// No grid in the element (`None`): nothing is reported in any mode, and the owner gets
/// every event.
#[gpui::test]
fn without_a_grid_the_mouse_is_the_owners(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, mouse(MouseMode::AnyEvent));
    let none = Modifiers::none();
    t.owner(|owner, _, _| owner.input.set_grid_origin(None));
    t.click(cell(2, 3), none);
    t.cx.simulate_mouse_move(cell(4, 4), NO_BUTTON, none);
    t.cx.simulate_event(scroll(cell(4, 4), 1., none));
    assert_eq!(t.take(), []);
    assert_eq!(t.owner(|owner, _, _| (owner.clicks.get(), owner.scrolls.get())), (1, 1));
    // Back in the element at its corner: reported again.
    t.owner(|owner, _, _| owner.input.set_grid_origin(Some(Point::default())));
    t.click(cell(2, 3), none);
    assert_eq!(t.sent(), "\x1b[<0;3;4M\x1b[<0;3;4m");
}

/// A drag that leaves the grid is followed at its nearest cell; a grid that changes size
/// under the held button (a resize) is followed in its new cells; a grid that goes away
/// (the screen scrolled out of the list) reports nothing more, and the release is reported
/// at the last cell reported.
#[gpui::test]
fn a_drag_follows_the_grid_through_a_resize_and_its_loss(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, mouse(MouseMode::ButtonEvent));
    let none = Modifiers::none();
    let origin = point(px(30.), px(100.));
    t.small_grid_at(Some(origin));
    t.cx.simulate_mouse_down(cell_from(origin, 2, 2), MouseButton::Left, none);
    assert_eq!(t.sent(), "\x1b[<0;3;3M");
    // Out of the grid to the right, and above the element.
    t.cx.simulate_mouse_move(point(px(850.), cell_from(origin, 0, 2).y), MouseButton::Left, none);
    t.cx.simulate_mouse_move(point(px(140.), px(20.)), MouseButton::Left, none);
    assert_eq!(t.sent(), "\x1b[<32;20;3M\x1b[<32;2;1M");
    // A resize under the held button: 10 × 3 cells.
    t.owner(|owner, _, _| owner.input.set_grid(size(px(10.), px(20.)), 10, 3));
    t.cx.simulate_mouse_move(point(px(850.), cell_from(origin, 0, 4).y), MouseButton::Left, none);
    assert_eq!(t.sent(), "\x1b[<32;10;3M", "the nearest cell of the new grid");
    // The grid goes away: the drag and its release report nothing more, and the release is
    // still not the owner's (it never saw the press).
    t.owner(|owner, _, _| owner.input.set_grid_origin(None));
    t.cx.simulate_mouse_move(cell(1, 1), MouseButton::Left, none);
    assert_eq!(t.take(), []);
    t.cx.simulate_mouse_up(cell(1, 1), MouseButton::Left, none);
    assert_eq!(t.take(), [], "no cell to name: no report");
    assert_eq!(t.owner(|owner, _, _| (owner.clicks.get(), owner.ups.get())), (0, 0));
}

/// A release the program is owed without a position of its own (the terminal loses the
/// focus under a held button) is clamped to the grid as it is now, after a shrink.
#[gpui::test]
fn a_release_after_a_shrink_names_a_cell_of_the_new_grid(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, WIN, mouse(MouseMode::ButtonEvent));
    let none = Modifiers::none();
    let origin = point(px(30.), px(100.));
    t.small_grid_at(Some(origin));
    t.cx.simulate_mouse_down(cell_from(origin, 19, 4), MouseButton::Left, none);
    assert_eq!(t.sent(), "\x1b[<0;20;5M");
    // The screen shrinks to 10 × 3 under the held button; then the focus goes.
    t.owner(|owner, _, _| owner.input.set_grid(size(px(10.), px(20.)), 10, 3));
    t.cx.update(|window, cx| window.blur(cx));
    t.draw();
    assert_eq!(t.take(), [send(InputKind::Focus, b"\x1b[<0;10;3m")], "clamped to the new grid");

    // Without a grid at all, the same release names no cell and is not sent.
    t.focus();
    t.take();
    t.cx.simulate_mouse_down(cell_from(origin, 4, 1), MouseButton::Left, none);
    assert_eq!(t.sent(), "\x1b[<0;5;2M");
    t.owner(|owner, _, _| owner.input.set_grid_origin(None));
    t.cx.update(|window, cx| window.blur(cx));
    t.draw();
    assert_eq!(t.take(), []);
}

// ---- input kinds (WP M1-22) ----------------------------------------------------------------------

/// Every send says what made it: a key, committed text, a paste, the mouse, or the
/// terminal's own report of a focus change. The bytes are as before.
#[gpui::test]
fn every_send_says_what_made_it(cx: &mut TestAppContext) {
    let modes = TerminalModes {
        focus_events: true,
        mouse: MouseMode::ButtonEvent,
        mouse_sgr: true,
        ..TerminalModes::default()
    };
    let mut t = Fixture::open(cx, WIN, modes);
    t.focus();
    assert_eq!(t.take(), [send(InputKind::Focus, b"\x1b[I")]);
    t.cx.simulate_keystrokes("up ctrl-c");
    assert_eq!(t.take(), [send(InputKind::Key, b"\x1b[A"), send(InputKind::Key, b"\x03")]);
    t.press(keystroke("a", Some("a")));
    assert_eq!(t.take(), [send(InputKind::Text, b"a")], "a typed character is text");
    t.ime(|h, window, cx| h.replace_text_in_range(None, "漢字", window, cx));
    assert_eq!(t.take(), [send(InputKind::Text, "漢字")], "an input method's commit");
    t.owner(|owner, window, cx| owner.input.paste("ls", false, window, cx));
    assert_eq!(t.take(), [send(InputKind::Paste, b"ls")]);
    t.cx.simulate_mouse_down(cell(1, 1), MouseButton::Left, Modifiers::none());
    t.cx.simulate_mouse_move(cell(2, 1), MouseButton::Left, Modifiers::none());
    assert_eq!(
        t.take(),
        [send(InputKind::Mouse, b"\x1b[<0;2;2M"), send(InputKind::Mouse, b"\x1b[<32;3;2M")]
    );
    t.cx.simulate_event(scroll(cell(2, 1), 1., Modifiers::none()));
    assert_eq!(t.take(), [send(InputKind::Mouse, b"\x1b[<64;3;2M")]);
    // The focus goes while the button is held: the release the terminal owes the program
    // and the focus report are one send of the focus change.
    t.cx.update(|window, cx| window.blur(cx));
    t.draw();
    let requests = t.take();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let InputRequest::Send { kind, bytes } = &requests[0] else { panic!("{requests:?}") };
    assert_eq!(*kind, InputKind::Focus);
    assert!(bytes.ends_with(b"\x1b[O") && bytes.starts_with(b"\x1b[<0;3;2m"), "{bytes:?}");
}

// ---- tab stop (WP M1-22) -------------------------------------------------------------------------

/// A terminal followed by two controls of the owner that are tab stops.
struct Stops {
    input: TerminalInput,
    controls: [FocusHandle; 2],
}

impl Render for Stops {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.input.element(div().w(px(100.)).h(px(40.)))).children(
            self.controls.iter().enumerate().map(|(index, focus)| {
                div().id(("control", index)).track_focus(focus).w(px(40.)).h(px(20.))
            }),
        )
    }
}

#[gpui::test]
fn the_terminal_is_a_tab_stop_when_the_owner_says_so(cx: &mut TestAppContext) {
    for tab_stop in [false, true] {
        let window = cx.add_window(|_, cx| {
            let mut input = TerminalInput::for_host(cx, WIN, |_, _, _| {});
            input.set_tab_stop(tab_stop);
            Stops { input, controls: [(); 2].map(|()| cx.focus_handle().tab_stop(true)) }
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        // The tab order is the order of the last frame.
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        let (terminal, controls) = window
            .read_with(&cx, |stops, _| (stops.input.focus_handle(), stops.controls.clone()))
            .unwrap();
        let step = |cx: &mut VisualTestContext, from: &FocusHandle, forward: bool| {
            cx.update(|window, cx| {
                window.focus(from, cx);
                if forward {
                    window.focus_next(cx)
                } else {
                    window.focus_prev(cx)
                }
                window.focused(cx)
            })
        };
        let before_first = step(&mut cx, &controls[0], false);
        let after_last = step(&mut cx, &controls[1], true);
        if tab_stop {
            assert_eq!(before_first, Some(terminal.clone()), "Shift+Tab lands on the terminal");
            assert_eq!(after_last, Some(terminal.clone()), "Tab from the last control");
            assert_eq!(step(&mut cx, &terminal, true), Some(controls[0].clone()));
        } else {
            assert_eq!(before_first, Some(controls[1].clone()), "it wraps past the terminal");
            assert_eq!(after_last, Some(controls[0].clone()));
        }
    }
}

// ---- focus -------------------------------------------------------------------------------------

fn focus_events() -> TerminalModes {
    TerminalModes { focus_events: true, ..TerminalModes::default() }
}

#[gpui::test]
fn focus_is_reported_exactly_once_per_change(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, focus_events());
    t.draw();
    assert_eq!(t.take(), [], "an active window with the focus elsewhere");

    t.focus();
    assert_eq!(t.take(), [send(InputKind::Focus, b"\x1b[I")], "one focus-in");
    // More frames, more keys: no more reports.
    t.draw();
    t.draw();
    t.cx.simulate_keystrokes("a");
    assert_eq!(t.sent(), "a");

    t.cx.update(|window, cx| window.blur(cx));
    t.draw();
    t.draw();
    assert_eq!(t.take(), [send(InputKind::Focus, b"\x1b[O")], "one focus-out");

    // The window is deactivated and activated again while the terminal has the focus.
    t.focus();
    assert_eq!(t.sent(), "\x1b[I");
    t.cx.deactivate_window();
    t.draw();
    assert_eq!(t.take(), [send(InputKind::Focus, b"\x1b[O")], "the window lost the focus");
    t.cx.update(|window, _| window.activate_window());
    t.draw();
    t.draw();
    assert_eq!(t.take(), [send(InputKind::Focus, b"\x1b[I")]);
}

#[gpui::test]
fn focus_is_not_reported_without_mode_1004(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, TerminalModes::default());
    t.focus();
    t.cx.update(|window, cx| window.blur(cx));
    t.draw();
    t.focus();
    assert_eq!(t.take(), []);
    // The application sets the mode while the terminal is focused: no report until a change.
    t.set_modes(focus_events());
    t.draw();
    assert_eq!(t.take(), []);
    t.cx.update(|window, cx| window.blur(cx));
    t.draw();
    assert_eq!(t.sent(), "\x1b[O");
}

/// The focus listeners start with the first frame the element is painted in, and GPUI
/// dispatches that frame's focus change before they are active. A terminal that is shown and
/// focused in one step (a new pane) is still reported, once.
#[gpui::test]
fn a_terminal_that_appears_focused_reports_focus_once(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, WIN, focus_events());
    // A second terminal in the same window, not rendered yet.
    let log = Log::default();
    let second = t.owner({
        let log = log.clone();
        move |owner, _, cx| {
            let mut input = TerminalInput::for_host(cx, WIN, move |request, _, _| {
                log.borrow_mut().push(request);
            });
            input.set_modes(focus_events());
            input.set_identity("second", "Second terminal");
            owner.visible = false;
            std::mem::replace(&mut owner.input, input)
        }
    });
    drop(second);
    t.draw();
    assert_eq!(*log.borrow(), [], "not rendered, not focused");

    // Shown and focused in the same update.
    t.window
        .update(&mut t.cx, |owner, window, cx| {
            owner.visible = true;
            window.focus(&owner.input.focus_handle(), cx);
            cx.notify();
        })
        .unwrap();
    for _ in 0..3 {
        t.draw();
    }
    assert_eq!(*log.borrow(), [send(InputKind::Focus, b"\x1b[I")]);
    // And the change after that is reported as usual.
    t.cx.update(|window, cx| window.blur(cx));
    t.draw();
    assert_eq!(log.borrow().last(), Some(&send(InputKind::Focus, b"\x1b[O")));
    assert_eq!(log.borrow().len(), 2);
}

// ---- the element -------------------------------------------------------------------------------

/// Spec §7.5: the focusable element is an accessibility node with a role and a name. The test
/// platform builds no accessibility tree (see `root_view.rs`), so the element is asked for
/// exactly what GPUI builds its node from.
#[gpui::test]
fn the_element_is_a_named_focusable_group(cx: &mut TestAppContext) {
    let cx = cx.add_empty_window();
    cx.update(|_, cx| {
        let mut input = TerminalInput::for_host(cx, WIN, |_, _, _| {});
        let node_of = |input: &TerminalInput| {
            let element = input.element(div());
            let mut node = gpui::accesskit::Node::new(element.a11y_role().expect("a role"));
            element.write_a11y_info(&mut node);
            (Element::id(&element).expect("an id"), node)
        };
        let (id, node) = node_of(&input);
        assert_eq!(id, ElementId::from(DEFAULT_ID));
        assert_eq!(node.role(), Role::Group);
        assert_eq!(node.label(), Some(DEFAULT_LABEL));
        assert_eq!(node.author_id(), Some(DEFAULT_ID));

        input.set_identity("pane-2.input", "Terminal input, pane 2");
        let (id, node) = node_of(&input);
        assert_eq!(id, ElementId::from("pane-2.input"));
        assert_eq!(node.label(), Some("Terminal input, pane 2"));
        assert_eq!(node.author_id(), Some("pane-2.input"));
    });
}

/// Spec §4.5: the element is a projection. Dropping it, or closing its window, sends nothing.
#[gpui::test]
fn dropping_the_input_sends_nothing(cx: &mut TestAppContext) {
    let mut t = Fixture::focused(cx, WIN, focus_events());
    t.take();
    let Fixture { window, mut cx, log, focus } = t;
    drop(focus);
    window.update(&mut cx, |_, window, _| window.remove_window()).unwrap();
    cx.run_until_parked();
    assert_eq!(*log.borrow(), [], "no bytes, no focus-out: the session is not told anything");
}
