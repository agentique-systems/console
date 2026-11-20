//! The keys of contract C-2.2 in every mode: modifier and media keys, and named keys of a later
//! contract (rules 17 and 18 of the module documentation). Expected bytes come from the kitty
//! keyboard protocol, <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>, sections
//! "Functional key definitions", "Modifiers", "Event types", "Disambiguate escape codes", and
//! "Report all keys as escape codes".

use console_domain::input::{Key, KeyAction, KeyEvent, Modifiers, NamedKey};

use super::encode_key;
use super::kitty_flags::{DISAMBIGUATE, REPORT_ALL_KEYS, REPORT_EVENT_TYPES};
use crate::Modes;

fn event(key: NamedKey, action: KeyAction, modifiers: Modifiers) -> KeyEvent {
    KeyEvent {
        key: Key::Named(key),
        action,
        modifiers,
        text: String::new(),
        physical: None,
        shifted: None,
        windows_vk: None,
    }
}

fn press(key: NamedKey) -> KeyEvent {
    event(key, KeyAction::Press, Modifiers::empty())
}

fn encoded(event: &KeyEvent, modes: &Modes) -> Option<String> {
    let mut out = Vec::new();
    let wrote = encode_key(event, modes, &mut out);
    assert_eq!(wrote, !out.is_empty(), "{event:?}");
    wrote.then(|| String::from_utf8(out).expect("ASCII"))
}

fn kitty(flags: u8) -> Modes {
    Modes { kitty_keyboard: flags, ..Modes::default() }
}

const MODIFIER_KEYS: [(NamedKey, u32); 8] = [
    (NamedKey::ShiftLeft, 57441),
    (NamedKey::ControlLeft, 57442),
    (NamedKey::AltLeft, 57443),
    (NamedKey::SuperLeft, 57444),
    (NamedKey::ShiftRight, 57447),
    (NamedKey::ControlRight, 57448),
    (NamedKey::AltRight, 57449),
    (NamedKey::SuperRight, 57450),
];

const MEDIA_KEYS: [(NamedKey, u32); 13] = [
    (NamedKey::MediaPlay, 57428),
    (NamedKey::MediaPause, 57429),
    (NamedKey::MediaPlayPause, 57430),
    (NamedKey::MediaReverse, 57431),
    (NamedKey::MediaStop, 57432),
    (NamedKey::MediaFastForward, 57433),
    (NamedKey::MediaRewind, 57434),
    (NamedKey::MediaTrackNext, 57435),
    (NamedKey::MediaTrackPrevious, 57436),
    (NamedKey::MediaRecord, 57437),
    (NamedKey::VolumeDown, 57438),
    (NamedKey::VolumeUp, 57439),
    (NamedKey::VolumeMute, 57440),
];

/// Every mode but the kitty protocol's: legacy, application cursor and keypad, modifyOtherKeys,
/// win32-input-mode, and kitty event types alone.
fn other_modes() -> Vec<Modes> {
    let base = Modes::default();
    vec![
        base,
        Modes { app_cursor: true, app_keypad: true, ..base },
        Modes { modify_other_keys: 1, ..base },
        Modes { modify_other_keys: 2, ..base },
        Modes { win32_input: true, ..base },
        kitty(REPORT_EVENT_TYPES),
    ]
}

#[test]
fn new_keys_send_nothing_outside_the_kitty_protocol() {
    let keys = MODIFIER_KEYS.iter().chain(&MEDIA_KEYS).map(|(key, _)| *key);
    for key in keys.chain([NamedKey::Other(500)]) {
        for modes in other_modes() {
            for action in [KeyAction::Press, KeyAction::Repeat, KeyAction::Release] {
                let held = Modifiers::CTRL_LEFT | Modifiers::NUM_LOCK;
                for modifiers in [Modifiers::empty(), held] {
                    let event = event(key, action, modifiers);
                    assert_eq!(encoded(&event, &modes), None, "{event:?} {modes:?}");
                }
            }
        }
    }
}

#[test]
fn modifier_keys_are_reported_only_with_all_keys() {
    // "Report all keys as escape codes": "Additionally, with this mode, events for pressing
    // modifier keys are reported." Disambiguate alone reports none.
    for (key, _) in MODIFIER_KEYS {
        assert_eq!(encoded(&press(key), &kitty(DISAMBIGUATE)), None, "{key:?}");
    }
    // "when pressing the LEFT_CONTROL key, the ctrl bit must be set": modifier 1 + 4.
    let all = kitty(REPORT_ALL_KEYS);
    for (key, code) in MODIFIER_KEYS {
        let bit = match key {
            NamedKey::ShiftLeft | NamedKey::ShiftRight => 1,
            NamedKey::AltLeft | NamedKey::AltRight => 2,
            NamedKey::ControlLeft | NamedKey::ControlRight => 4,
            _ => 8,
        };
        let expected = format!("\x1b[{code};{}u", 1 + bit);
        assert_eq!(encoded(&press(key), &all).as_deref(), Some(expected.as_str()), "{key:?}");
        // The client may report the key's own modifier already held: the same bytes.
        let own = match key {
            NamedKey::ShiftLeft => Modifiers::SHIFT_LEFT,
            NamedKey::ShiftRight => Modifiers::SHIFT_RIGHT,
            NamedKey::ControlLeft => Modifiers::CTRL_LEFT,
            NamedKey::ControlRight => Modifiers::CTRL_RIGHT,
            NamedKey::AltLeft => Modifiers::ALT_LEFT,
            NamedKey::AltRight => Modifiers::ALT_RIGHT,
            NamedKey::SuperLeft => Modifiers::SUPER_LEFT,
            _ => Modifiers::SUPER_RIGHT,
        };
        let reported = event(key, KeyAction::Press, own);
        assert_eq!(encoded(&reported, &all).as_deref(), Some(expected.as_str()), "{key:?}");
    }
    // Releases need event types: "when releasing it, it must be reset".
    let events = kitty(REPORT_ALL_KEYS | REPORT_EVENT_TYPES);
    let up = event(NamedKey::ControlLeft, KeyAction::Release, Modifiers::CTRL_LEFT);
    assert_eq!(encoded(&up, &all), None, "no release without event types");
    assert_eq!(encoded(&up, &events).as_deref(), Some("\x1b[57442;1:3u"));
    // "When both left and right control keys are pressed and one is released, the release
    // event must have the ctrl bit set."
    let both = Modifiers::CTRL_LEFT | Modifiers::CTRL_RIGHT;
    let one_up = event(NamedKey::ControlRight, KeyAction::Release, both);
    assert_eq!(encoded(&one_up, &events).as_deref(), Some("\x1b[57448;5:3u"));
    // Other modifiers held, a repeat, and the locks, which all-keys mode reports.
    let repeat = event(NamedKey::ShiftRight, KeyAction::Repeat, Modifiers::ALT_LEFT);
    assert_eq!(encoded(&repeat, &events).as_deref(), Some("\x1b[57447;4:2u"));
    let with_lock = event(NamedKey::SuperLeft, KeyAction::Press, Modifiers::CAPS_LOCK);
    assert_eq!(encoded(&with_lock, &all).as_deref(), Some("\x1b[57444;73u"));
}

#[test]
fn media_keys_are_csi_u_once_disambiguated() {
    // "Disambiguate escape codes": "all key events that do not generate text are represented"
    // as escape codes.
    for flags in [DISAMBIGUATE, REPORT_ALL_KEYS, DISAMBIGUATE | REPORT_ALL_KEYS] {
        for (key, code) in MEDIA_KEYS {
            let expected = format!("\x1b[{code}u");
            assert_eq!(encoded(&press(key), &kitty(flags)).as_deref(), Some(expected.as_str()));
        }
    }
    let muted = event(NamedKey::VolumeMute, KeyAction::Press, Modifiers::SHIFT_RIGHT);
    assert_eq!(encoded(&muted, &kitty(DISAMBIGUATE)).as_deref(), Some("\x1b[57440;2u"));
    // Releases only with event types.
    let up = event(NamedKey::MediaPlayPause, KeyAction::Release, Modifiers::empty());
    assert_eq!(encoded(&up, &kitty(DISAMBIGUATE)), None);
    let events = kitty(DISAMBIGUATE | REPORT_EVENT_TYPES);
    assert_eq!(encoded(&up, &events).as_deref(), Some("\x1b[57430;1:3u"));
}

#[test]
fn keys_of_a_later_contract_send_nothing_in_any_mode() {
    let later = press(NamedKey::Other(4_000));
    let every_kitty = (0u8..32).map(kitty);
    for modes in other_modes().into_iter().chain(every_kitty) {
        assert_eq!(encoded(&later, &modes), None, "{modes:?}");
    }
}
