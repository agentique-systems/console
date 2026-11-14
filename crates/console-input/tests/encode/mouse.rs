//! Test groups 9 and 10: mouse reports and focus events (spec §5.7). Section names refer to
//! ctlseqs, "Mouse Tracking".

use console_input::{
    Modifiers, MouseButton, MouseEvent, MouseEventKind, MouseMode, TerminalModes, encode_focus,
    encode_mouse,
};

use crate::{A, C, M, NONE, S, show};

use MouseButton::{Back, Forward, Left, Middle, Right, WheelDown, WheelLeft, WheelRight, WheelUp};
use MouseEventKind::{Motion, Press, Release};

const TRACKING_MODES: [MouseMode; 4] =
    [MouseMode::X10, MouseMode::Normal, MouseMode::ButtonEvent, MouseMode::AnyEvent];

fn mode(mouse: MouseMode, mouse_sgr: bool) -> TerminalModes {
    TerminalModes { mouse, mouse_sgr, ..TerminalModes::default() }
}

fn event(kind: MouseEventKind, button: Option<MouseButton>, mods: Modifiers) -> MouseEvent {
    MouseEvent { kind, button, column: 0, row: 0, modifiers: mods }
}

fn at(kind: MouseEventKind, button: Option<MouseButton>, column: u16, row: u16) -> MouseEvent {
    MouseEvent { kind, button, column, row, modifiers: NONE }
}

fn mouse(event: &MouseEvent, modes: &TerminalModes) -> Option<Vec<u8>> {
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
fn check(event: &MouseEvent, modes: &TerminalModes, expected: Option<&[u8]>) {
    assert_eq!(
        mouse(event, modes).as_deref().map(show),
        expected.map(show),
        "{event:?} in {:?} (sgr: {})",
        modes.mouse,
        modes.mouse_sgr
    );
}

/// `CSI M Cb Cx Cy` with the three values before the +32 offset.
fn x10(code: u8, column: u8, row: u8) -> Vec<u8> {
    vec![0x1b, b'[', b'M', 32 + code, 32 + column, 32 + row]
}

#[test]
fn no_report_when_the_mode_is_off() {
    for sgr in [false, true] {
        let modes = mode(MouseMode::Off, sgr);
        for kind in [Press, Release, Motion] {
            for button in [None, Some(Left), Some(Right), Some(WheelUp), Some(Back)] {
                check(&event(kind, button, NONE), &modes, None);
                check(&event(kind, button, S | C), &modes, None);
            }
        }
    }
    assert_eq!(TerminalModes::default().mouse, MouseMode::Off);
}

#[test]
fn x10_compatibility_mode() {
    // "X10 compatibility mode sends an escape sequence only on button press, encoding the
    // location and the mouse button pressed … CSI M CbCxCy (6 characters). Cb is button-1,
    // where button is 1, 2 or 3." "! specifies the value 1. The upper left character position
    // on the terminal is denoted as 1,1."
    let modes = mode(MouseMode::X10, false);
    check(&event(Press, Some(Left), NONE), &modes, Some(b"\x1b[M !!"));
    check(&event(Press, Some(Middle), NONE), &modes, Some(b"\x1b[M!!!"));
    check(&event(Press, Some(Right), NONE), &modes, Some(b"\x1b[M\"!!"));
    check(&at(Press, Some(Left), 9, 4), &modes, Some(&x10(0, 10, 5)));
    // No modifier information (that came with normal tracking).
    check(&event(Press, Some(Left), S | A | C), &modes, Some(b"\x1b[M !!"));
    // Only presses of buttons 1 to 3.
    for button in [Left, Middle, Right] {
        check(&event(Release, Some(button), NONE), &modes, None);
        check(&event(Motion, Some(button), NONE), &modes, None);
    }
    for button in [WheelUp, WheelDown, WheelLeft, WheelRight, Back, Forward] {
        check(&event(Press, Some(button), NONE), &modes, None);
    }
    check(&event(Motion, None, NONE), &modes, None);
    // With SGR coordinates the same events use the SGR form.
    let sgr = mode(MouseMode::X10, true);
    check(&at(Press, Some(Right), 9, 4), &sgr, Some(b"\x1b[<2;10;5M"));
    check(&event(Release, Some(Right), NONE), &sgr, None);
}

#[test]
fn normal_tracking_mode() {
    // "Normal tracking mode sends an escape sequence on both button press and release.
    // Modifier key (shift, ctrl, meta) information is also sent … The low two bits of Cb
    // encode button information: 0=MB1 pressed, 1=MB2 pressed, 2=MB3 pressed, and 3=release."
    let modes = mode(MouseMode::Normal, false);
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
    // Super and the locks are not part of the protocol.
    let ignored = M | Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK;
    check(&event(Press, Some(Left), ignored), &modes, Some(&x10(0, 1, 1)));
    // No motion reports in this mode.
    check(&event(Motion, Some(Left), NONE), &modes, None);
    check(&event(Motion, None, NONE), &modes, None);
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
    for tracking in [MouseMode::Normal, MouseMode::ButtonEvent, MouseMode::AnyEvent] {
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
            check(&event(Motion, Some(wheel), NONE), &modes, None);
            check(&event(Motion, Some(wheel), NONE), &sgr, None);
        }
        check(&event(Release, Some(Back), NONE), &sgr, Some(b"\x1b[<128;1;1m"));
    }
    check(&event(Press, Some(WheelUp), NONE), &mode(MouseMode::Normal, false), Some(b"\x1b[M`!!"));
}

#[test]
fn button_event_tracking() {
    // "Button-event tracking is essentially the same as normal tracking, but xterm also
    // reports button-motion events … On button-motion events, xterm adds 32 to the event code
    // … motion into cell x,y with button 1 down is reported as CSI M @ CxCy … Similarly,
    // motion with button 3 down is reported as CSI M B CxCy."
    let modes = mode(MouseMode::ButtonEvent, false);
    check(&event(Motion, Some(Left), NONE), &modes, Some(b"\x1b[M@!!"));
    check(&event(Motion, Some(Right), NONE), &modes, Some(b"\x1b[MB!!"));
    check(&at(Motion, Some(Middle), 2, 3), &modes, Some(&x10(33, 3, 4)));
    check(&event(Motion, Some(Left), S | C), &modes, Some(&x10(32 + 20, 1, 1)));
    // Presses and releases as in normal tracking.
    check(&event(Press, Some(Left), NONE), &modes, Some(&x10(0, 1, 1)));
    check(&event(Release, Some(Left), NONE), &modes, Some(&x10(3, 1, 1)));
    // Motion without a button belongs to any-event tracking.
    check(&event(Motion, None, NONE), &modes, None);
    let sgr = mode(MouseMode::ButtonEvent, true);
    check(&at(Motion, Some(Left), 2, 3), &sgr, Some(b"\x1b[<32;3;4M"));
    check(&event(Motion, None, NONE), &sgr, None);
}

#[test]
fn any_event_tracking() {
    // "Any-event mode is the same as button-event mode, except that all motion events are
    // reported, even if no mouse button is down." Resolved ambiguity: with no button down the
    // button value is 3, the value normal tracking uses for "no button" (release).
    let modes = mode(MouseMode::AnyEvent, false);
    check(&event(Motion, None, NONE), &modes, Some(b"\x1b[MC!!"));
    check(&event(Motion, None, A), &modes, Some(&x10(3 + 32 + 8, 1, 1)));
    check(&event(Motion, Some(Left), NONE), &modes, Some(b"\x1b[M@!!"));
    check(&event(Press, Some(Left), NONE), &modes, Some(&x10(0, 1, 1)));
    check(&event(Release, Some(Left), NONE), &modes, Some(&x10(3, 1, 1)));
    let sgr = mode(MouseMode::AnyEvent, true);
    check(&at(Motion, None, 79, 23), &sgr, Some(b"\x1b[<35;80;24M"));
    check(&at(Motion, Some(Right), 79, 23), &sgr, Some(b"\x1b[<34;80;24M"));
}

#[test]
fn sgr_coordinates() {
    // "Extended coordinates", SGR (1006): "CSI < followed by semicolon-separated encoded
    // button value, Px and Py ordinates and a final character which is M for button press and
    // m for button release. The encoded button value in this case does not add 32 … The
    // modifiers are encoded in the same way. A different final character is used for button
    // release to resolve the X10 ambiguity regarding which button was released."
    let modes = mode(MouseMode::Normal, true);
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
fn focus_events() {
    // "FocusIn/FocusOut": "it causes xterm to send CSI I when the terminal gains focus, and
    // CSI O when it loses focus."
    let on = TerminalModes { focus_events: true, ..TerminalModes::default() };
    let mut out = Vec::new();
    assert!(encode_focus(true, &on, &mut out));
    assert_eq!(out, b"\x1b[I");
    assert!(encode_focus(false, &on, &mut out));
    assert_eq!(out, b"\x1b[I\x1b[O");

    // Only when mode 1004 is set, whatever the other modes are.
    let mut out = b"kept".to_vec();
    for modes in [
        TerminalModes::default(),
        mode(MouseMode::AnyEvent, true),
        TerminalModes { bracketed_paste: true, kitty_flags: 0b1_1111, ..TerminalModes::default() },
    ] {
        assert!(!encode_focus(true, &modes, &mut out));
        assert!(!encode_focus(false, &modes, &mut out));
    }
    assert_eq!(out, b"kept");
    // Focus reporting does not depend on a mouse mode.
    let with_mouse = TerminalModes { focus_events: true, ..mode(MouseMode::Off, false) };
    assert!(encode_focus(true, &with_mouse, &mut out));
    assert_eq!(out, b"kept\x1b[I");
}
