use std::cell::{Cell, RefCell};

use xkbcommon::xkb::Keysym;

/// The key event a window of this thread is dispatching, as the display server delivered it:
/// what [`gpui::Keystroke`] leaves out. Read it from a key-down or key-up handler with
/// [`current_key_message`].
///
/// `held` is what this thread saw of the modifier keys' own events since the window got the
/// keyboard; reconcile it with the event's [`gpui::Modifiers`], which come from the display
/// server's state and are always right about *whether* a modifier is down (a key pressed
/// before the window got the keyboard is not in `held` on X11).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyMessage {
    /// The XKB key code minus 8: the evdev code of the physical key on every Wayland
    /// compositor and on X servers with evdev key codes (the XKB `evdev` rules, the default of
    /// X.Org with libinput or evdev and of Xvfb).
    pub evdev: u32,
    /// Whether the event is the key's release.
    pub key_up: bool,
    /// The modifier keys held, by side ([`HELD_SHIFT_LEFT`] …).
    pub held: u16,
}

/// Left Shift is held.
pub const HELD_SHIFT_LEFT: u16 = 1 << 0;
/// Right Shift is held.
pub const HELD_SHIFT_RIGHT: u16 = 1 << 1;
/// Left Control is held.
pub const HELD_CONTROL_LEFT: u16 = 1 << 2;
/// Right Control is held.
pub const HELD_CONTROL_RIGHT: u16 = 1 << 3;
/// Left Alt (or Meta) is held.
pub const HELD_ALT_LEFT: u16 = 1 << 4;
/// Right Alt (or Meta) is held.
pub const HELD_ALT_RIGHT: u16 = 1 << 5;
/// Left Super is held.
pub const HELD_SUPER_LEFT: u16 = 1 << 6;
/// Right Super is held.
pub const HELD_SUPER_RIGHT: u16 = 1 << 7;
/// AltGr (`ISO_Level3_Shift`, or `Mode_switch`) is held.
pub const HELD_ALT_GRAPH: u16 = 1 << 8;

thread_local! {
    static CURRENT: Cell<Option<KeyMessage>> = const { Cell::new(None) };
    /// The modifier keys down, by key code, with the bit each set when it went down: a release
    /// clears what its press set, whatever the key's symbol is by then (with Shift and AltGr
    /// down, `ISO_Level3_Shift` can read as `Multi_key`).
    static HELD: RefCell<Vec<(u32, u16)>> = const { RefCell::new(Vec::new()) };
}

/// The key event being dispatched on this thread: `Some` only while a window handles a
/// key-down or key-up delivered by the display server. A keystroke GPUI replays later (the
/// pending part of a multi-key binding that timed out) is dispatched without one; one it
/// replays while dispatching a later key (the pending part that key did not complete) sees
/// the later key's message. Trust it for a binding's last key only.
pub fn current_key_message() -> Option<KeyMessage> {
    CURRENT.with(Cell::get)
}

fn held_bit(keysym: Keysym) -> u16 {
    match keysym {
        Keysym::Shift_L => HELD_SHIFT_LEFT,
        Keysym::Shift_R => HELD_SHIFT_RIGHT,
        Keysym::Control_L => HELD_CONTROL_LEFT,
        Keysym::Control_R => HELD_CONTROL_RIGHT,
        Keysym::Alt_L | Keysym::Meta_L => HELD_ALT_LEFT,
        Keysym::Alt_R | Keysym::Meta_R => HELD_ALT_RIGHT,
        Keysym::Super_L => HELD_SUPER_LEFT,
        Keysym::Super_R => HELD_SUPER_RIGHT,
        Keysym::ISO_Level3_Shift | Keysym::Mode_switch => HELD_ALT_GRAPH,
        _ => 0,
    }
}

fn held() -> u16 {
    HELD.with(|held| held.borrow().iter().fold(0, |bits, (_, bit)| bits | bit))
}

/// A modifier key with XKB key code `keycode` went down, with the symbol `keysym`.
pub(crate) fn modifier_pressed(keycode: u32, keysym: Keysym) {
    HELD.with(|held| {
        let mut held = held.borrow_mut();
        held.retain(|(code, _)| *code != keycode);
        let bit = held_bit(keysym);
        if bit != 0 {
            held.push((keycode, bit));
        }
    });
}

/// Any key with XKB key code `keycode` went up: what its press set is cleared, whatever its
/// symbol is now (released with Shift down, AltGr's key can read as `Multi_key`, which is no
/// modifier).
pub(crate) fn key_released(keycode: u32) {
    HELD.with(|held| held.borrow_mut().retain(|(code, _)| *code != keycode));
}

/// A window got the keyboard: what was held for another window is not held for it. `keys`
/// are the keys down as the display server reports them (Wayland's `enter`), with their
/// symbols; X11 reports none.
pub(crate) fn keyboard_entered(keys: impl IntoIterator<Item = (u32, Keysym)>) {
    keyboard_left();
    for (keycode, keysym) in keys {
        modifier_pressed(keycode, keysym);
    }
}

/// The window lost the keyboard: no modifier key is held for it any more.
pub(crate) fn keyboard_left() {
    HELD.with(|held| held.borrow_mut().clear());
}

/// Runs `dispatch` with the key event of XKB key code `keycode` as the current one.
pub(crate) fn with_key_message<R>(keycode: u32, key_up: bool, dispatch: impl FnOnce() -> R) -> R {
    let message = KeyMessage {
        evdev: keycode.saturating_sub(8),
        key_up,
        held: held(),
    };
    let previous = CURRENT.with(|current| current.replace(Some(message)));
    let result = dispatch();
    CURRENT.with(|current| current.set(previous));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const RALT: u32 = 108;
    const LEFT_SHIFT: u32 = 50;
    const RIGHT_CTRL: u32 = 105;

    fn message(keycode: u32) -> KeyMessage {
        with_key_message(keycode, false, || current_key_message()).unwrap()
    }

    #[test]
    fn a_release_clears_its_key_whatever_its_symbol_is_by_then() {
        keyboard_left();
        // `lv3:ralt_switch_multikey`: AltGr, then Shift; AltGr's key goes up as `Multi_key`.
        modifier_pressed(RALT, Keysym::ISO_Level3_Shift);
        modifier_pressed(LEFT_SHIFT, Keysym::Shift_L);
        assert_eq!(message(38).held, HELD_ALT_GRAPH | HELD_SHIFT_LEFT);
        key_released(RALT);
        assert_eq!(message(38).held, HELD_SHIFT_LEFT);
        key_released(LEFT_SHIFT);
        assert_eq!(message(38).held, 0);
        // A key that is no modifier sets nothing, and its release clears nothing else.
        modifier_pressed(RIGHT_CTRL, Keysym::Control_R);
        modifier_pressed(24, Keysym::q);
        key_released(24);
        assert_eq!(message(24), KeyMessage { evdev: 16, key_up: false, held: HELD_CONTROL_RIGHT });
        key_released(RIGHT_CTRL);
    }

    #[test]
    fn the_keyboard_moving_resets_what_is_held() {
        modifier_pressed(RIGHT_CTRL, Keysym::Control_R);
        keyboard_left();
        assert_eq!(message(38).held, 0);
        keyboard_entered([(RALT, Keysym::Mode_switch), (LEFT_SHIFT, Keysym::Shift_L)]);
        assert_eq!(message(38).held, HELD_ALT_GRAPH | HELD_SHIFT_LEFT);
        keyboard_entered(std::iter::empty());
        assert_eq!(message(38).held, 0);
        assert_eq!(current_key_message(), None, "only while a key is dispatched");
    }
}
