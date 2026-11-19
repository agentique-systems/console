//! Mouse reports, alternate scroll, and focus events (spec §5.5). Section names refer to
//! ctlseqs, "Mouse Tracking".

use console_domain::input::{Modifiers, MouseAction, MouseButton, MouseEvent};
use console_terminal::input::{encode_focus, encode_mouse};
use console_terminal::{Modes, MouseEncoding, MouseTracking};

use crate::{A, C, CAPS, M, NONE, NUM, S, show};

use MouseAction::{Move, Press, Release};
use MouseButton::{Back, Forward, Left, Middle, Right, WheelDown, WheelLeft, WheelRight, WheelUp};

const TRACKING_MODES: [MouseTracking; 4] =
    [MouseTracking::X10, MouseTracking::Click, MouseTracking::Drag, MouseTracking::Motion];

fn mode(mouse_tracking: MouseTracking, sgr: bool) -> Modes {
    let mouse_encoding = if sgr { MouseEncoding::Sgr } else { MouseEncoding::Legacy };
    Modes { mouse_tracking, mouse_encoding, ..Modes::default() }
}

fn event(action: MouseAction, button: Option<MouseButton>, modifiers: Modifiers) -> MouseEvent {
    MouseEvent { action, button, col: 0, row: 0, modifiers }
}

fn at(action: MouseAction, button: Option<MouseButton>, col: u16, row: u16) -> MouseEvent {
    MouseEvent { action, button, col, row, modifiers: NONE }
}

fn mouse(event: &MouseEvent, modes: &Modes) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if encode_mouse(event, modes, &mut out) {
        assert!(!out.is_empty());
        Some(out)
    } else {
        assert!(out.is_empty(), "encode_mouse returned false but wrote {}", show(&out));
        None
    }
}

#[track_caller]
fn check(event: &MouseEvent, modes: &Modes, expected: Option<&[u8]>) {
    assert_eq!(
        mouse(event, modes).as_deref().map(show),
        expected.map(show),
        "{event:?} in {:?} ({:?})",
        modes.mouse_tracking,
        modes.mouse_encoding
    );
}

/// `CSI M Cb Cx Cy` with the three values before the +32 offset.
fn x10(code: u8, column: u8, row: u8) -> Vec<u8> {
    vec![0x1b, b'[', b'M', 32 + code, 32 + column, 32 + row]
}

#[test]
fn no_report_when_the_mode_is_off() {
    for sgr in [false, true] {
        let modes = mode(MouseTracking::Off, sgr);
        for action in [Press, Release, Move] {
            for button in [None, Some(Left), Some(Right), Some(WheelUp), Some(Back)] {
                check(&event(action, button, NONE), &modes, None);
                check(&event(action, button, S | C), &modes, None);
            }
        }
    }
    assert_eq!(Modes::default().mouse_tracking, MouseTracking::Off);
}

#[test]
fn x10_compatibility_mode() {
    // "X10 compatibility mode sends an escape sequence only on button press, encoding the
    // location and the mouse button pressed … CSI M CbCxCy (6 characters). Cb is button-1,
    // where button is 1, 2 or 3." "! specifies the value 1. The upper left character position
    // on the terminal is denoted as 1,1."
    let modes = mode(MouseTracking::X10, false);
    check(&event(Press, Some(Left), NONE), &modes, Some(b"\x1b[M !!"));
    check(&event(Press, Some(Middle), NONE), &modes, Some(b"\x1b[M!!!"));
    check(&event(Press, Some(Right), NONE), &modes, Some(b"\x1b[M\"!!"));
    check(&at(Press, Some(Left), 9, 4), &modes, Some(&x10(0, 10, 5)));
    // No modifier information (that came with normal tracking).
    check(&event(Press, Some(Left), S | A | C), &modes, Some(b"\x1b[M !!"));
    // Only presses of buttons 1 to 3.
    for button in [Left, Middle, Right] {
        check(&event(Release, Some(button), NONE), &modes, None);
        check(&event(Move, Some(button), NONE), &modes, None);
    }
    for button in [WheelUp, WheelDown, WheelLeft, WheelRight, Back, Forward] {
        check(&event(Press, Some(button), NONE), &modes, None);
    }
    check(&event(Move, None, NONE), &modes, None);
    // With SGR coordinates the same events use the SGR form.
    let sgr = mode(MouseTracking::X10, true);
    check(&at(Press, Some(Right), 9, 4), &sgr, Some(b"\x1b[<2;10;5M"));
    check(&event(Release, Some(Right), NONE), &sgr, None);
}

#[test]
fn normal_tracking_mode() {
    // "Normal tracking mode sends an escape sequence on both button press and release.
    // Modifier key (shift, ctrl, meta) information is also sent … The low two bits of Cb
    // encode button information: 0=MB1 pressed, 1=MB2 pressed, 2=MB3 pressed, and 3=release."
    let modes = mode(MouseTracking::Click, false);
    check(&event(Press, Some(Left), NONE), &modes, Some(&x10(0, 1, 1)));
    check(&event(Press, Some(Middle), NONE), &modes, Some(&x10(1, 1, 1)));
    check(&event(Press, Some(Right), NONE), &modes, Some(&x10(2, 1, 1)));
    for button in [Left, Middle, Right, Back, Forward] {
        check(&event(Release, Some(button), NONE), &modes, Some(&x10(3, 1, 1)));
    }
    check(&event(Release, Some(Left), NONE), &modes, Some(b"\x1b[M#!!"));
    // "The next three bits encode the modifiers which were down when the button was pressed
    // and are added together: 4=Shift, 8=Meta, and 16=Control." Meta is the Alt key.
    let modifiers =
        [(S, 4), (A, 8), (C, 16), (S | A, 12), (S | C, 20), (A | C, 24), (S | A | C, 28)];
    for (mods, bits) in modifiers {
        check(&event(Press, Some(Left), mods), &modes, Some(&x10(bits, 1, 1)));
        check(&event(Press, Some(Right), mods), &modes, Some(&x10(2 + bits, 1, 1)));
        check(&event(Release, Some(Left), mods), &modes, Some(&x10(3 + bits, 1, 1)));
    }
    // Either side of a modifier counts.
    let right = Modifiers::CTRL_RIGHT | Modifiers::ALT_RIGHT | Modifiers::SHIFT_RIGHT;
    check(&event(Press, Some(Left), right), &modes, Some(&x10(28, 1, 1)));
    // Super and the locks are not part of the protocol.
    check(&event(Press, Some(Left), M | CAPS | NUM), &modes, Some(&x10(0, 1, 1)));
    // No motion reports in this mode.
    check(&event(Move, Some(Left), NONE), &modes, None);
    check(&event(Move, None, NONE), &modes, None);
    // A press or release must name its button.
    check(&event(Press, None, NONE), &modes, None);
    check(&event(Release, None, NONE), &modes, None);
}

#[test]
fn wheel_and_other_buttons() {
    // "Wheel mice may return buttons 4 and 5. Those buttons are represented by the same event
    // codes as buttons 1 and 2 respectively, except that 64 is added to the event code.
    // Release events for the wheel buttons are not reported."
    // "Other buttons": "by adding 64 (for buttons 6 and 7), or by adding 128 (for buttons 8
    // through 11)".
    let buttons = [
        (WheelUp, 64),
        (WheelDown, 65),
        (WheelLeft, 66),
        (WheelRight, 67),
        (Back, 128),
        (Forward, 129),
    ];
    for tracking in [MouseTracking::Click, MouseTracking::Drag, MouseTracking::Motion] {
        let modes = mode(tracking, false);
        let sgr = mode(tracking, true);
        for (button, code) in buttons {
            check(&event(Press, Some(button), NONE), &modes, Some(&x10(code, 1, 1)));
            check(&event(Press, Some(button), C), &modes, Some(&x10(code + 16, 1, 1)));
            let expected = format!("\x1b[<{code};1;1M");
            check(&event(Press, Some(button), NONE), &sgr, Some(expected.as_bytes()));
        }
        for wheel in [WheelUp, WheelDown, WheelLeft, WheelRight] {
            check(&event(Release, Some(wheel), NONE), &modes, None);
            check(&event(Release, Some(wheel), NONE), &sgr, None);
            check(&event(Move, Some(wheel), NONE), &modes, None);
            check(&event(Move, Some(wheel), NONE), &sgr, None);
        }
        check(&event(Release, Some(Back), NONE), &sgr, Some(b"\x1b[<128;1;1m"));
    }
    check(
        &event(Press, Some(WheelUp), NONE),
        &mode(MouseTracking::Click, false),
        Some(b"\x1b[M`!!"),
    );
}

#[test]
fn button_event_tracking() {
    // "Button-event tracking is essentially the same as normal tracking, but xterm also
    // reports button-motion events … On button-motion events, xterm adds 32 to the event code
    // … motion into cell x,y with button 1 down is reported as CSI M @ CxCy … Similarly,
    // motion with button 3 down is reported as CSI M B CxCy."
    let modes = mode(MouseTracking::Drag, false);
    check(&event(Move, Some(Left), NONE), &modes, Some(b"\x1b[M@!!"));
    check(&event(Move, Some(Right), NONE), &modes, Some(b"\x1b[MB!!"));
    check(&at(Move, Some(Middle), 2, 3), &modes, Some(&x10(33, 3, 4)));
    check(&event(Move, Some(Left), S | C), &modes, Some(&x10(32 + 20, 1, 1)));
    // Presses and releases as in normal tracking.
    check(&event(Press, Some(Left), NONE), &modes, Some(&x10(0, 1, 1)));
    check(&event(Release, Some(Left), NONE), &modes, Some(&x10(3, 1, 1)));
    // Motion without a button belongs to any-event tracking.
    check(&event(Move, None, NONE), &modes, None);
    let sgr = mode(MouseTracking::Drag, true);
    check(&at(Move, Some(Left), 2, 3), &sgr, Some(b"\x1b[<32;3;4M"));
    check(&event(Move, None, NONE), &sgr, None);
}

#[test]
fn any_event_tracking() {
    // "Any-event mode is the same as button-event mode, except that all motion events are
    // reported, even if no mouse button is down." Resolved ambiguity: with no button down the
    // button value is 3, the value normal tracking uses for "no button" (release).
    let modes = mode(MouseTracking::Motion, false);
    check(&event(Move, None, NONE), &modes, Some(b"\x1b[MC!!"));
    check(&event(Move, None, A), &modes, Some(&x10(3 + 32 + 8, 1, 1)));
    check(&event(Move, Some(Left), NONE), &modes, Some(b"\x1b[M@!!"));
    check(&event(Press, Some(Left), NONE), &modes, Some(&x10(0, 1, 1)));
    check(&event(Release, Some(Left), NONE), &modes, Some(&x10(3, 1, 1)));
    let sgr = mode(MouseTracking::Motion, true);
    check(&at(Move, None, 79, 23), &sgr, Some(b"\x1b[<35;80;24M"));
    check(&at(Move, Some(Right), 79, 23), &sgr, Some(b"\x1b[<34;80;24M"));
}

#[test]
fn sgr_coordinates() {
    // "Extended coordinates", SGR (1006): "CSI < followed by semicolon-separated encoded
    // button value, Px and Py ordinates and a final character which is M for button press and
    // m for button release. The encoded button value in this case does not add 32 … The
    // modifiers are encoded in the same way. A different final character is used for button
    // release to resolve the X10 ambiguity regarding which button was released."
    let modes = mode(MouseTracking::Click, true);
    check(&event(Press, Some(Left), NONE), &modes, Some(b"\x1b[<0;1;1M"));
    check(&event(Release, Some(Left), NONE), &modes, Some(b"\x1b[<0;1;1m"));
    check(&event(Press, Some(Middle), NONE), &modes, Some(b"\x1b[<1;1;1M"));
    check(&event(Release, Some(Middle), NONE), &modes, Some(b"\x1b[<1;1;1m"));
    check(&event(Release, Some(Right), NONE), &modes, Some(b"\x1b[<2;1;1m"));
    check(&event(Press, Some(Left), S), &modes, Some(b"\x1b[<4;1;1M"));
    check(&event(Press, Some(Left), A), &modes, Some(b"\x1b[<8;1;1M"));
    check(&event(Press, Some(Left), C), &modes, Some(b"\x1b[<16;1;1M"));
    check(&event(Release, Some(Right), S | A | C), &modes, Some(b"\x1b[<30;1;1m"));
    check(&event(Press, Some(WheelDown), S), &modes, Some(b"\x1b[<69;1;1M"));
    // No limit on the coordinates.
    check(&at(Press, Some(Left), 299, 99), &modes, Some(b"\x1b[<0;300;100M"));
    check(&at(Press, Some(Left), 223, 223), &modes, Some(b"\x1b[<0;224;224M"));
    check(&at(Press, Some(Left), u16::MAX, u16::MAX), &modes, Some(b"\x1b[<0;65536;65536M"));
}

#[test]
fn coordinates_beyond_223_are_clamped_without_sgr() {
    // "Extended coordinates": "The original X10 mouse protocol limits the Cx and Cy ordinates
    // to 223 (=255 - 32)."
    for tracking in TRACKING_MODES {
        let modes = mode(tracking, false);
        // Column and row are zero-based; the protocol's ordinate is one more.
        check(&at(Press, Some(Left), 94, 0), &modes, Some(b"\x1b[M \x7f!"));
        check(&at(Press, Some(Left), 95, 0), &modes, Some(b"\x1b[M \x80!"));
        check(&at(Press, Some(Left), 221, 221), &modes, Some(b"\x1b[M \xfe\xfe"));
        check(&at(Press, Some(Left), 222, 222), &modes, Some(b"\x1b[M \xff\xff"));
        check(&at(Press, Some(Left), 223, 223), &modes, Some(b"\x1b[M \xff\xff"));
        check(&at(Press, Some(Left), 1000, 5), &modes, Some(b"\x1b[M \xff&"));
        check(&at(Press, Some(Left), 5, 1000), &modes, Some(b"\x1b[M &\xff"));
        check(&at(Press, Some(Left), u16::MAX, u16::MAX), &modes, Some(b"\x1b[M \xff\xff"));
    }
}

#[test]
fn utf8_coordinates() {
    // "Extended coordinates", UTF-8 (1005): "The UTF-8 encoding is used for each value … The
    // mouse protocol value is limited to 2047 - 32 = 2015." Values below 96 are single bytes,
    // as in X10; a release still reports button value 3.
    let modes = Modes { mouse_encoding: MouseEncoding::Utf8, ..mode(MouseTracking::Click, false) };
    check(&at(Press, Some(Left), 9, 4), &modes, Some(&x10(0, 10, 5)));
    check(&event(Release, Some(Right), NONE), &modes, Some(&x10(3, 1, 1)));
    // Column 300 is the character U+014D (300 + 1 + 32); row 3000 is clamped to 2015, U+07FF.
    let mut expected = b"\x1b[M ".to_vec();
    expected.extend_from_slice("\u{14d}\u{7ff}".as_bytes());
    check(&at(Press, Some(Left), 300, 3000), &modes, Some(&expected));
    let text =
        String::from_utf8(mouse(&at(Press, Some(Left), 300, 3000), &modes).unwrap()).unwrap();
    assert_eq!(text.chars().count(), 6, "UTF-8, one character per value");
}

#[test]
fn alternate_scroll_sends_cursor_keys() {
    // xterm's `alternateScroll` (DECSET 1007): with mouse tracking off, on the alternate
    // screen, the wheel sends the cursor keys, as the cursor key mode has them.
    let alternate = Modes { alt_screen: true, alternate_scroll: true, ..Modes::default() };
    check(&event(Press, Some(WheelUp), NONE), &alternate, Some(b"\x1b[A"));
    check(&event(Press, Some(WheelDown), NONE), &alternate, Some(b"\x1b[B"));
    let app_cursor = Modes { app_cursor: true, ..alternate };
    check(&event(Press, Some(WheelUp), NONE), &app_cursor, Some(b"\x1bOA"));
    // Nothing for other buttons, releases, the primary screen, or with the mode off.
    for other in [Some(WheelLeft), Some(Left), None] {
        check(&event(Press, other, NONE), &alternate, None);
    }
    check(&event(Release, Some(WheelUp), NONE), &alternate, None);
    check(&event(Press, Some(WheelUp), NONE), &Modes { alt_screen: false, ..alternate }, None);
    let off = Modes { alternate_scroll: false, ..alternate };
    check(&event(Press, Some(WheelUp), NONE), &off, None);
    // With tracking on, the wheel is a mouse report.
    let tracking = Modes { mouse_tracking: MouseTracking::Click, ..alternate };
    check(&event(Press, Some(WheelUp), NONE), &tracking, Some(&x10(64, 1, 1)));
    // Under win32-input-mode the keys are records, a press and a release each.
    let win32 = Modes { win32_input: true, ..alternate };
    check(
        &event(Press, Some(WheelDown), NONE),
        &win32,
        Some(b"\x1b[40;80;0;1;256;1_\x1b[40;80;0;0;256;1_"),
    );
    // Kitty event types report the release too.
    let kitty = Modes { kitty_keyboard: 0b11, ..alternate };
    check(&event(Press, Some(WheelUp), NONE), &kitty, Some(b"\x1b[A\x1b[1;1:3A"));
}

#[test]
fn focus_events() {
    // "FocusIn/FocusOut": "it causes xterm to send CSI I when the terminal gains focus, and
    // CSI O when it loses focus."
    let on = Modes { focus_events: true, ..Modes::default() };
    let mut out = Vec::new();
    assert!(encode_focus(true, &on, &mut out));
    assert_eq!(out, b"\x1b[I");
    assert!(encode_focus(false, &on, &mut out));
    assert_eq!(out, b"\x1b[I\x1b[O");

    // Only when mode 1004 is set, whatever the other modes are.
    let mut out = b"kept".to_vec();
    for modes in [
        Modes::default(),
        mode(MouseTracking::Motion, true),
        Modes { bracketed_paste: true, kitty_keyboard: 0b1_1111, ..Modes::default() },
    ] {
        assert!(!encode_focus(true, &modes, &mut out));
        assert!(!encode_focus(false, &modes, &mut out));
    }
    assert_eq!(out, b"kept");
    // Focus reporting does not depend on a mouse mode, nor on win32-input-mode.
    let with_win32 = Modes { focus_events: true, win32_input: true, ..Modes::default() };
    assert!(encode_focus(true, &with_win32, &mut out));
    assert_eq!(out, b"kept\x1b[I");
}
