//! What the platform knows about a key beyond GPUI's event (spec §5.5, §8.1; Spike I gaps 1, 2,
//! 3, 7): the key by location and base character, modifier sides, AltGr, the lock states, the
//! physical key, and the system caret.
//!
//! **Windows:** the key message GPUI is dispatching comes from the patched `gpui_windows`
//! (`current_key_message()`: virtual key, scan code, extended flag; ADR-110), and the modifier
//! state from `GetKeyState` of the sided virtual keys, which is synchronised with the message
//! being processed. The message's virtual key is sent with the key, and a character key's
//! character with Shift comes from the layout (`ToUnicodeEx` with Shift alone, which leaves
//! dead-key state alone): C-2.2. No message hook is installed.
//!
//! **Elsewhere** (M3, M4): GPUI's modifier booleans (the left bit for each), the key from
//! GPUI's name, no physical key, no virtual key, no shifted character.

use console_domain::input::{Key, Modifiers, NamedKey};
use gpui::{Bounds, Pixels, Window};

use super::capture::PressId;

/// A key event's details, as the live cell sends them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyInfo {
    pub(crate) key: Key,
    pub(crate) modifiers: Modifiers,
    pub(crate) physical: Option<u16>,
    /// Pairs the key's release with its press.
    pub(crate) id: PressId,
    /// For a character key, the character it produces with Shift and no other modifier on the
    /// current layout, locks off (C-2.2); the session host's encoder reports it to programs
    /// that ask the kitty keyboard protocol for alternate keys.
    pub(crate) shifted: Option<char>,
    /// The Windows virtual-key code of the key (C-2.2, 1 to 254): win32-input-mode records.
    pub(crate) windows_vk: Option<u16>,
}

/// The details of a GPUI key-down (`up == false`) or key-up; `None` for a key the protocol has
/// no name for (browser back and forward).
pub(crate) fn key_info(
    gpui_key: &str,
    gpui_modifiers: &gpui::Modifiers,
    up: bool,
) -> Option<KeyInfo> {
    imp::key_info(gpui_key, gpui_modifiers, up)
}

/// The modifiers of a mouse event, with sides where the platform knows them.
pub(crate) fn modifiers(gpui_modifiers: &gpui::Modifiers) -> Modifiers {
    imp::modifiers(gpui_modifiers)
}

/// Keeps a hidden Win32 system caret at `caret` (window coordinates) for the window that has the
/// keyboard focus: the emoji panel and screen magnifiers follow it (Spike I gap 7). GPUI creates
/// none. Nothing elsewhere.
pub(crate) fn place_system_caret(caret: Bounds<Pixels>, window: &Window) {
    imp::place_system_caret(caret, window.scale_factor());
}

/// A key by GPUI's name: named keys, function keys, Space; `None` for a character key.
fn named(gpui_key: &str) -> Option<Key> {
    let named = match gpui_key {
        "enter" => NamedKey::Enter,
        "tab" => NamedKey::Tab,
        "backspace" => NamedKey::Backspace,
        "escape" => NamedKey::Escape,
        "insert" => NamedKey::Insert,
        "delete" => NamedKey::Delete,
        "left" => NamedKey::Left,
        "right" => NamedKey::Right,
        "up" => NamedKey::Up,
        "down" => NamedKey::Down,
        "pageup" => NamedKey::PageUp,
        "pagedown" => NamedKey::PageDown,
        "home" => NamedKey::Home,
        "end" => NamedKey::End,
        "menu" => NamedKey::Menu,
        // Named by the patched `gpui_windows` (Spike I gap 3).
        "pause" | "cancel" => NamedKey::Pause,
        "scrolllock" => NamedKey::ScrollLock,
        "numlock" => NamedKey::NumLock,
        "printscreen" => NamedKey::PrintScreen,
        "clear" => NamedKey::KeypadBegin,
        "space" => return Some(Key::Char(' ')),
        _ => {
            return gpui_key
                .strip_prefix('f')
                .filter(|digits| !digits.is_empty() && digits.len() <= 2)
                .and_then(|digits| digits.parse::<u8>().ok())
                .filter(|number| (1..=35).contains(number))
                .map(Key::Function);
        }
    };
    Some(Key::Named(named))
}

/// A one-character name as a character key, lower case; never a control character.
fn single_char(gpui_key: &str) -> Option<Key> {
    let mut chars = gpui_key.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return None;
    };
    let mut lower = c.to_lowercase();
    let c = match (lower.next(), lower.next()) {
        (Some(lower), None) => lower,
        _ => c,
    };
    (!c.is_control()).then_some(Key::Char(c))
}

/// A press id from the key alone, for platforms without a physical key.
fn hashed(key: Key) -> PressId {
    let name = format!("{key:?}");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
    }
    hash | (1 << 63)
}

#[cfg(windows)]
mod imp {
    use std::cell::Cell;

    use console_domain::input::{Key, Modifiers};
    use gpui::{Bounds, Pixels};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetFocus, GetKeyState, GetKeyboardLayout, MAPVK_VK_TO_CHAR, MapVirtualKeyExW, ToUnicodeEx,
        VIRTUAL_KEY, VK_CAPITAL, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU,
        VK_NUMLOCK, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{CreateCaret, SetCaretPos};

    use super::super::hid;
    use super::{KeyInfo, hashed, named, single_char};

    thread_local! {
        /// The keyboard layout last examined by `layout_has_altgr`, and the answer.
        static ALTGR: Cell<Option<(isize, bool)>> = const { Cell::new(None) };
        /// The window and height the thread's system caret was created for.
        static CARET: Cell<Option<(isize, i32)>> = const { Cell::new(None) };
    }

    /// The key message being dispatched (patched `gpui_windows`).
    struct Message {
        vk: u16,
        scan: u16,
        extended: bool,
    }

    fn message(up: bool) -> Option<Message> {
        gpui_windows::current_key_message().filter(|message| message.key_up == up).map(|message| {
            Message { vk: message.virtual_key, scan: message.scan_code, extended: message.extended }
        })
    }

    pub(super) fn key_info(gpui_key: &str, _: &gpui::Modifiers, up: bool) -> Option<KeyInfo> {
        let message = message(up);
        let key = key(gpui_key, message.as_ref())?;
        let (physical, id) = match &message {
            Some(message) => (
                hid::usage(message.scan, message.extended, message.vk),
                u64::from(message.scan) | (u64::from(message.extended) << 8),
            ),
            None => (None, hashed(key)),
        };
        let windows_vk =
            message.as_ref().map(|message| message.vk).filter(|vk| (1..=0xFE).contains(vk));
        let shifted = match (key, &message) {
            (Key::Char(_), Some(message)) => shifted_char(message.vk, message.scan),
            _ => None,
        };
        Some(KeyInfo { key, modifiers: modifiers_now(), physical, id, shifted, windows_vk })
    }

    /// The character a key produces with Shift and no other modifier on the thread's layout,
    /// locks off; `None` for a dead key, a key that produces no single character, or a control
    /// character.
    fn shifted_char(vk: u16, scan: u16) -> Option<char> {
        let mut state = [0u8; 256];
        for shift in [VK_SHIFT, VK_LSHIFT] {
            state[usize::from(shift.0)] = 0x80;
        }
        let mut buffer = [0u16; 8];
        // SAFETY: valid state and output buffers; flag 0x4 leaves the keyboard state (dead
        // keys) untouched, so the key's own text that follows is not changed.
        let produced = unsafe {
            ToUnicodeEx(
                u32::from(vk),
                u32::from(scan),
                &state,
                &mut buffer,
                0x4,
                Some(GetKeyboardLayout(0)),
            )
        };
        // A dead key gives a negative count, nothing gives 0.
        let count = usize::try_from(produced).ok().filter(|count| *count > 0)?;
        let mut chars = char::decode_utf16(buffer[..count.min(buffer.len())].iter().copied());
        match (chars.next(), chars.next()) {
            (Some(Ok(c)), None) if !c.is_control() => Some(c),
            _ => None,
        }
    }

    pub(super) fn modifiers(_: &gpui::Modifiers) -> Modifiers {
        modifiers_now()
    }

    /// The key (spec §5.5 "key"): a keypad key by its location, a named or function key by
    /// GPUI's name, and a character key as the character it produces without modifiers on the
    /// current layout (so Shift+2 is `2` with Shift, salvage G9).
    fn key(gpui_key: &str, message: Option<&Message>) -> Option<Key> {
        if let Some(keypad) =
            message.and_then(|message| hid::keypad_key(message.scan, message.extended, message.vk))
        {
            return Some(Key::Named(keypad));
        }
        if let Some(key) = named(gpui_key) {
            return Some(key);
        }
        if let Some(c) = message.and_then(|message| base_char(message.vk)) {
            return Some(Key::Char(c));
        }
        single_char(gpui_key)
    }

    fn down(vk: VIRTUAL_KEY) -> bool {
        // SAFETY: reads this thread's key state; no pointers.
        unsafe { GetKeyState(i32::from(vk.0)) < 0 }
    }

    fn toggled(vk: VIRTUAL_KEY) -> bool {
        // SAFETY: as above.
        unsafe { GetKeyState(i32::from(vk.0)) & 1 == 1 }
    }

    /// The modifiers held for the message being processed, with side, AltGr, and lock states.
    fn modifiers_now() -> Modifiers {
        let mut modifiers = Modifiers::empty();
        let mut add = |set: bool, bit: Modifiers| {
            if set {
                modifiers = modifiers | bit;
            }
        };
        let left_control = down(VK_LCONTROL);
        let right_alt = down(VK_RMENU);
        // AltGr: Windows sends right Alt plus an injected left Control on layouts with AltGr. A
        // real left Control held with right Alt on such a layout looks the same.
        let alt_gr = right_alt && left_control && layout_has_altgr();
        add(down(VK_LSHIFT), Modifiers::SHIFT_LEFT);
        add(down(VK_RSHIFT), Modifiers::SHIFT_RIGHT);
        add(left_control && !alt_gr, Modifiers::CTRL_LEFT);
        add(down(VK_RCONTROL), Modifiers::CTRL_RIGHT);
        add(down(VK_LMENU), Modifiers::ALT_LEFT);
        add(right_alt && !alt_gr, Modifiers::ALT_RIGHT);
        add(down(VK_LWIN), Modifiers::SUPER_LEFT);
        add(down(VK_RWIN), Modifiers::SUPER_RIGHT);
        add(alt_gr, Modifiers::ALT_GRAPH);
        add(toggled(VK_CAPITAL), Modifiers::CAPS_LOCK);
        add(toggled(VK_NUMLOCK), Modifiers::NUM_LOCK);
        modifiers
    }

    /// Whether the thread's keyboard layout produces characters with Control+Alt (has AltGr).
    fn layout_has_altgr() -> bool {
        // SAFETY: reads the calling thread's layout handle.
        let layout = unsafe { GetKeyboardLayout(0) };
        let id = layout.0 as isize;
        if let Some((cached, answer)) = ALTGR.with(Cell::get)
            && cached == id
        {
            return answer;
        }
        let mut state = [0u8; 256];
        for vk in [VK_CONTROL, VK_LCONTROL, VK_MENU, VK_RMENU] {
            state[usize::from(vk.0)] = 0x80;
        }
        let candidates = (0x30u32..=0x5A).chain(0xBA..=0xC0).chain(0xDB..=0xDF).chain([0xE2]);
        let mut answer = false;
        for vk in candidates {
            let mut buffer = [0u16; 8];
            // SAFETY: valid state and output buffers; flag 0x4 leaves the keyboard state (dead
            // keys) untouched.
            let n = unsafe { ToUnicodeEx(vk, 0, &state, &mut buffer, 0x4, Some(layout)) };
            if n > 0 && char::from_u32(u32::from(buffer[0])).is_some_and(|c| !c.is_control()) {
                answer = true;
                break;
            }
        }
        ALTGR.with(|cell| cell.set(Some((id, answer))));
        answer
    }

    /// The character a key produces without modifiers on the current layout, lower case.
    fn base_char(vk: u16) -> Option<char> {
        // SAFETY: a plain value call on the thread's layout.
        let value = unsafe {
            MapVirtualKeyExW(u32::from(vk), MAPVK_VK_TO_CHAR, Some(GetKeyboardLayout(0)))
        };
        let c = char::from_u32(value & 0xFFFF).filter(|c| *c != '\0' && !c.is_control())?;
        c.to_lowercase().next()
    }

    pub(super) fn place_system_caret(caret: Bounds<Pixels>, scale: f32) {
        // SAFETY: returns this thread's focused window, if any.
        let window = unsafe { GetFocus() };
        if window.is_invalid() {
            return;
        }
        let height = (caret.size.height.as_f32() * scale).round() as i32;
        let key = (window.0 as isize, height);
        if CARET.with(Cell::get) != Some(key) {
            // SAFETY: creates the calling thread's caret for its own focused window; a caret
            // that is never shown is valid.
            let _ = unsafe { CreateCaret(window, None, 1, height) };
            CARET.with(|cell| cell.set(Some(key)));
        }
        let x = (caret.origin.x.as_f32() * scale).round() as i32;
        let y = (caret.origin.y.as_f32() * scale).round() as i32;
        // SAFETY: moves the calling thread's caret.
        let _ = unsafe { SetCaretPos(x, y) };
    }
}

#[cfg(not(windows))]
mod imp {
    use console_domain::input::Modifiers;
    use gpui::{Bounds, Pixels};

    use super::{KeyInfo, hashed, named, single_char};

    pub(super) fn key_info(
        gpui_key: &str,
        gpui_modifiers: &gpui::Modifiers,
        _up: bool,
    ) -> Option<KeyInfo> {
        let key = named(gpui_key).or_else(|| single_char(gpui_key))?;
        Some(KeyInfo {
            key,
            modifiers: modifiers(gpui_modifiers),
            physical: None,
            id: hashed(key),
            shifted: None,
            windows_vk: None,
        })
    }

    pub(super) fn modifiers(gpui_modifiers: &gpui::Modifiers) -> Modifiers {
        let mut modifiers = Modifiers::empty();
        for (set, bit) in [
            (gpui_modifiers.shift, Modifiers::SHIFT_LEFT),
            (gpui_modifiers.control, Modifiers::CTRL_LEFT),
            (gpui_modifiers.alt, Modifiers::ALT_LEFT),
            (gpui_modifiers.platform, Modifiers::SUPER_LEFT),
        ] {
            if set {
                modifiers = modifiers | bit;
            }
        }
        modifiers
    }

    pub(super) fn place_system_caret(_caret: Bounds<Pixels>, _scale: f32) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpui_names_map_to_keys() {
        assert_eq!(named("enter"), Some(Key::Named(NamedKey::Enter)));
        assert_eq!(named("space"), Some(Key::Char(' ')));
        assert_eq!(named("f1"), Some(Key::Function(1)));
        assert_eq!(named("f24"), Some(Key::Function(24)));
        assert_eq!(named("f36"), None);
        assert_eq!(named("f"), None);
        assert_eq!(named("pause"), Some(Key::Named(NamedKey::Pause)));
        assert_eq!(named("scrolllock"), Some(Key::Named(NamedKey::ScrollLock)));
        assert_eq!(named("a"), None);
        assert_eq!(single_char("A"), Some(Key::Char('a')));
        assert_eq!(single_char("ö"), Some(Key::Char('ö')));
        assert_eq!(single_char("ab"), None);
        assert_eq!(single_char("\u{1b}"), None);
    }

    #[test]
    fn hashed_ids_differ_per_key_and_never_collide_with_scan_codes() {
        let a = hashed(Key::Char('a'));
        assert_ne!(a, hashed(Key::Char('b')));
        assert!(a >= 1 << 63);
    }
}
