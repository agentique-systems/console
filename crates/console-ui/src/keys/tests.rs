//! The live cell's capture on GPUI's headless test platform: key-downs through GPUI's dispatch,
//! text through the input handler the capture registers, mouse and focus through the window.
//!
//! The headless platform has no key message and no keyboard state, so keys arrive without
//! physical key and without modifiers here; those are covered by the desktop driver
//! (`examples/input_drive`) on a real Windows desktop.

use std::cell::RefCell;
use std::rc::Rc;

use console_domain::input::{KeyEvent, MouseAction, MouseEvent, PastePart};
use gpui::{
    AppContext as _, Context, Entity, FocusHandle, IntoElement, KeyUpEvent, Keystroke, Modifiers,
    Render, TestAppContext, VisualTestContext, Window, div, point, px, size,
};

use super::*;

type Events = Rc<RefCell<Vec<LiveInputEvent>>>;

/// A live cell (the capture around an empty screen) next to another focusable element.
struct Host {
    input: Entity<LiveInput>,
    other: FocusHandle,
}

impl Render for Host {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(div().w(px(800.)).h(px(400.)).child(LiveInput::element(
                &self.input,
                div().size_full(),
                cx,
            )))
            .child(div().id("other").track_focus(&self.other).h(px(20.)))
    }
}

struct Fixture<'a> {
    host: Entity<Host>,
    input: Entity<LiveInput>,
    events: Events,
    cx: &'a mut VisualTestContext,
}

fn open(cx: &mut TestAppContext) -> Fixture<'_> {
    cx.update(init);
    let (host, cx) = cx.add_window_view(|window, cx| Host {
        input: cx.new(|cx| LiveInput::new(window, cx)),
        other: cx.focus_handle(),
    });
    let input = host.read_with(cx, |host, _| host.input.clone());
    let events = Events::default();
    let sink = events.clone();
    cx.update(|window, cx| {
        cx.subscribe(&input, move |_, event: &LiveInputEvent, _| {
            sink.borrow_mut().push(event.clone())
        })
        .detach();
        window.activate_window();
        window.focus(&input.focus_handle(cx), cx);
    });
    let mut fixture = Fixture { host, input, events, cx };
    fixture.draw();
    fixture
}

impl Fixture<'_> {
    fn draw(&mut self) {
        self.cx.update(|window, cx| window.draw(cx).clear(cx));
        self.cx.run_until_parked();
    }

    fn keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.draw();
    }

    fn take(&mut self) -> Vec<LiveInputEvent> {
        self.events.borrow_mut().drain(..).collect()
    }

    /// The key presses sent, as (key, text).
    fn presses(&mut self) -> Vec<(Key, String)> {
        self.take()
            .into_iter()
            .filter_map(|event| match event {
                LiveInputEvent::Input(InputEvent::Key(KeyEvent { key, action, text, .. }))
                    if action != KeyAction::Release =>
                {
                    Some((key, text))
                }
                _ => None,
            })
            .collect()
    }
}

#[gpui::test]
fn focus_is_reported_and_typed_keys_carry_their_text_once(cx: &mut TestAppContext) {
    let mut t = open(cx);
    assert_eq!(t.take(), vec![LiveInputEvent::Input(InputEvent::Focus(true))]);
    t.keys("l s space enter");
    assert_eq!(
        t.presses(),
        vec![
            (Key::Char('l'), "l".to_owned()),
            (Key::Char('s'), "s".to_owned()),
            (Key::Char(' '), " ".to_owned()),
            (Key::Named(NamedKey::Enter), String::new()),
        ]
    );
}

#[gpui::test]
fn a_release_is_sent_only_for_a_sent_press(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.take();
    t.keys("x");
    let release = KeyUpEvent { keystroke: Keystroke::parse("x").expect("a keystroke") };
    t.cx.simulate_event(release.clone());
    t.cx.simulate_event(release);
    t.draw();
    let releases = t
        .take()
        .into_iter()
        .filter(|event| {
            matches!(event, LiveInputEvent::Input(InputEvent::Key(key)) if key.action == KeyAction::Release)
        })
        .count();
    assert_eq!(releases, 1);
}

#[gpui::test]
fn an_input_method_commit_is_one_text_and_the_composition_is_never_sent(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.take();
    t.input.update_in(t.cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "にほ", None, window, cx);
    });
    t.draw();
    assert_eq!(
        t.input.read_with(t.cx, |input, _| input.composition().map(str::to_owned)),
        Some("にほ".into())
    );
    let bounds = t.input.update_in(t.cx, |input, window, cx| {
        input.bounds_for_range(0..2, Default::default(), window, cx)
    });
    assert!(bounds.is_some());
    t.input.update_in(t.cx, |input, window, cx| {
        input.replace_text_in_range(None, "日本", window, cx);
    });
    t.draw();
    assert_eq!(t.take(), vec![LiveInputEvent::Input(InputEvent::Text("日本".into()))]);
    assert_eq!(t.input.read_with(t.cx, |input, _| input.composition().map(str::to_owned)), None);
}

/// A key-down without a character, as GPUI delivers keys on Linux.
#[cfg(target_os = "linux")]
fn bare_key_down(key: &str) -> gpui::KeyDownEvent {
    gpui::KeyDownEvent {
        keystroke: Keystroke { key: key.into(), key_char: None, ..Keystroke::default() },
        is_held: false,
        prefer_character_input: false,
    }
}

/// Linux: a dead key as GPUI's compose delivers it: the accent is marked first, then the key
/// comes without a character. Nothing is sent for it, and *Send the next key to the program* is
/// still waiting for its key; the composed character comes as text.
#[cfg(target_os = "linux")]
#[gpui::test]
fn a_dead_key_composed_as_marked_text_sends_nothing(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.take();
    t.input.update(t.cx, |input, cx| input.send_next_key(cx));
    t.input.update_in(t.cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "^", None, window, cx);
    });
    t.cx.simulate_event(bare_key_down("`"));
    t.cx.simulate_event(KeyUpEvent { keystroke: bare_key_down("`").keystroke });
    t.draw();
    assert_eq!(t.take(), vec![], "neither press nor release of the dead key");
    assert!(
        t.input.read_with(t.cx, |input, _| input.pass_next),
        "the next key is still waited for"
    );
    t.input.update_in(t.cx, |input, window, cx| {
        input.replace_text_in_range(None, "ê", window, cx);
    });
    t.draw();
    assert_eq!(t.take(), vec![LiveInputEvent::Input(InputEvent::Text("ê".into()))]);
}

/// Linux: a Compose key sequence (Compose, `'`, `e`): GPUI marks an empty composition for the
/// Compose key and for each key inside the sequence, and dispatches those keys without a
/// character; only the composed character reaches the program.
#[cfg(target_os = "linux")]
#[gpui::test]
fn a_compose_sequence_sends_only_its_character(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.take();
    for key in ["multi_key", "'"] {
        t.input.update_in(t.cx, |input, window, cx| {
            input.replace_and_mark_text_in_range(None, "", None, window, cx);
        });
        t.cx.simulate_event(bare_key_down(key));
        t.cx.simulate_event(KeyUpEvent { keystroke: bare_key_down(key).keystroke });
    }
    t.draw();
    assert_eq!(t.take(), vec![], "nothing for the keys inside the sequence");
    t.input.update_in(t.cx, |input, window, cx| {
        input.replace_text_in_range(None, "é", window, cx);
    });
    t.draw();
    assert_eq!(t.take(), vec![LiveInputEvent::Input(InputEvent::Text("é".into()))]);
    // The sequence is over: a key without a character is a key again.
    t.cx.simulate_event(bare_key_down("'"));
    t.draw();
    assert_eq!(t.presses(), vec![(Key::Char('\''), String::new())]);
}

/// Linux: Enter, Tab, Backspace and the arrows during a compose end it (the accent drawn at the
/// cursor goes) and reach the program, as in a terminal.
#[cfg(target_os = "linux")]
#[gpui::test]
fn keys_that_end_a_compose_reach_the_program(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.take();
    for (name, key) in [
        ("enter", NamedKey::Enter),
        ("tab", NamedKey::Tab),
        ("backspace", NamedKey::Backspace),
        ("left", NamedKey::Left),
        ("up", NamedKey::Up),
    ] {
        t.input.update_in(t.cx, |input, window, cx| {
            input.replace_and_mark_text_in_range(None, "^", None, window, cx);
        });
        t.cx.simulate_event(bare_key_down(name));
        t.draw();
        assert_eq!(t.presses(), vec![(Key::Named(key), String::new())], "{name}");
        assert_eq!(
            t.input.read_with(t.cx, |input, _| input.composition().map(str::to_owned)),
            None
        );
    }
}

#[gpui::test]
fn escape_returns_to_the_editor_and_a_double_escape_reaches_the_program(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.take();
    t.keys("escape");
    assert_eq!(t.take(), vec![]);
    t.cx.executor().advance_clock(ESCAPE_DOUBLE_PRESS);
    t.draw();
    assert_eq!(t.take(), vec![LiveInputEvent::ReturnToEditor]);

    t.keys("escape escape");
    assert_eq!(t.presses(), vec![(Key::Named(NamedKey::Escape), String::new())]);
    t.cx.executor().advance_clock(ESCAPE_DOUBLE_PRESS * 2);
    t.draw();
    assert_eq!(t.take(), vec![], "no return after a double Escape");

    // A key right after Escape was meant for the editor.
    t.keys("escape q");
    assert_eq!(t.take(), vec![LiveInputEvent::ReturnToEditor]);
    t.cx.executor().advance_clock(ESCAPE_DOUBLE_PRESS * 2);
    t.draw();
    assert_eq!(t.take(), vec![]);

    // Passthrough: Escape is the program's.
    t.input.update(t.cx, |input, cx| input.set_passthrough(true, cx));
    t.draw();
    t.keys("escape");
    assert_eq!(t.presses(), vec![(Key::Named(NamedKey::Escape), String::new())]);
    t.input.update(t.cx, |input, cx| {
        input.set_passthrough(false, cx);
        input.send_next_key(cx);
    });
    t.draw();
    t.keys("escape");
    assert_eq!(t.presses(), vec![(Key::Named(NamedKey::Escape), String::new())]);
}

#[gpui::test]
fn a_multiline_paste_without_bracketed_paste_asks_first(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.take();
    t.input.update(t.cx, |input, cx| input.paste("ls\nrm x", cx));
    assert_eq!(t.take(), vec![LiveInputEvent::ConfirmPaste("ls\nrm x".into())]);
    t.input.update(t.cx, |input, cx| input.paste_confirmed("ls\nrm x", cx));
    let part = PastePart { text: "ls\nrm x".into(), first: true, last: true };
    assert_eq!(t.take(), vec![LiveInputEvent::Input(InputEvent::Paste(part.clone()))]);
    t.input.update(t.cx, |input, cx| {
        input.set_modes(ScreenModes { bracketed_paste: true, ..ScreenModes::default() }, cx);
        input.paste("ls\nrm x", cx);
    });
    assert_eq!(t.take(), vec![LiveInputEvent::Input(InputEvent::Paste(part))]);
    // Through the clipboard and the key binding.
    t.cx.write_to_clipboard(gpui::ClipboardItem::new_string("pwd".into()));
    t.keys("ctrl-shift-v");
    let part = PastePart { text: "pwd".into(), first: true, last: true };
    assert_eq!(t.take(), vec![LiveInputEvent::Input(InputEvent::Paste(part))]);
}

#[gpui::test]
fn the_mouse_goes_to_the_program_only_when_it_asked(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.take();
    let grid = GridGeometry {
        origin: point(px(0.), px(0.)),
        cell: size(px(10.), px(20.)),
        cols: 80,
        rows: 20,
    };
    t.input.update(t.cx, |input, cx| input.set_grid(grid, cx));
    t.draw();
    let at = point(px(35.), px(45.));
    t.cx.simulate_mouse_down(at, gpui::MouseButton::Left, Modifiers::default());
    t.cx.simulate_mouse_up(at, gpui::MouseButton::Left, Modifiers::default());
    t.draw();
    assert_eq!(t.take(), vec![], "no mouse mode: the owner's");
    t.input.update(t.cx, |input, cx| {
        input.set_modes(
            ScreenModes { mouse: MouseTracking::PressRelease, ..ScreenModes::default() },
            cx,
        );
    });
    t.draw();
    t.cx.simulate_mouse_down(at, gpui::MouseButton::Left, Modifiers::default());
    t.cx.simulate_mouse_up(at, gpui::MouseButton::Left, Modifiers::default());
    t.draw();
    let mouse: Vec<(MouseAction, u16, u16)> = t
        .take()
        .into_iter()
        .filter_map(|event| match event {
            LiveInputEvent::Input(InputEvent::Mouse(MouseEvent { action, col, row, .. })) => {
                Some((action, col, row))
            }
            _ => None,
        })
        .collect();
    assert_eq!(mouse, vec![(MouseAction::Press, 3, 2), (MouseAction::Release, 3, 2)]);
}

#[gpui::test]
fn the_wheel_goes_to_the_program_on_the_alternate_screen(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.take();
    let grid = GridGeometry {
        origin: point(px(0.), px(0.)),
        cell: size(px(10.), px(20.)),
        cols: 80,
        rows: 20,
    };
    t.input.update(t.cx, |input, cx| input.set_grid(grid, cx));
    t.draw();
    let wheel = ScrollEvent {
        position: point(px(35.), px(45.)),
        delta: ScrollDelta::Lines(point(0., 2.)),
        ..ScrollEvent::default()
    };
    t.cx.simulate_event(wheel.clone());
    t.draw();
    assert_eq!(t.take(), vec![], "primary screen without mouse reports: the owner scrolls");
    t.input.update(t.cx, |input, cx| input.set_alternate_screen(true, cx));
    t.draw();
    t.cx.simulate_event(wheel);
    t.draw();
    let wheel: Vec<(MouseAction, Option<MouseButton>, u16, u16)> = t
        .take()
        .into_iter()
        .filter_map(|event| match event {
            LiveInputEvent::Input(InputEvent::Mouse(MouseEvent {
                action,
                button,
                col,
                row,
                ..
            })) => Some((action, button, col, row)),
            _ => None,
        })
        .collect();
    assert_eq!(wheel, vec![(MouseAction::Press, Some(MouseButton::WheelUp), 3, 2); 2]);
}

#[gpui::test]
fn losing_the_focus_releases_held_keys_and_reports_it(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.take();
    t.keys("enter");
    t.take();
    let other = t.host.read_with(t.cx, |host, _| host.other.clone());
    t.cx.update(|window, cx| window.focus(&other, cx));
    t.draw();
    let events = t.take();
    assert!(events.iter().any(|event| matches!(
        event,
        LiveInputEvent::Input(InputEvent::Key(KeyEvent {
            key: Key::Named(NamedKey::Enter),
            action: KeyAction::Release,
            ..
        }))
    )));
    assert_eq!(events.last(), Some(&LiveInputEvent::Input(InputEvent::Focus(false))));
}
