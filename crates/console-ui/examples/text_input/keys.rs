//! Key events for the live cell (spec §5.5, C-2.0 `KeyEvent`), built from GPUI's key events plus
//! what Windows knows about the key message GPUI is dispatching.
//!
//! GPUI's `KeyDownEvent` carries a key *name*, five modifier booleans without side, and the text
//! `ToUnicode` produced. It does not carry the scan code, the extended-key flag, the modifier
//! sides, AltGr as a state, or Num Lock (salvage G1, G2, G6, G7). This module recovers them
//! outside GPUI, on the window's own thread:
//!
//! * a `WH_GETMESSAGE` hook **for this thread only** records the key message (virtual key,
//!   scan code, extended flag) that `GetMessage`/`PeekMessage` just returned; GPUI handles a
//!   key-down synchronously right after retrieving it, so the record is that event's;
//! * `GetKeyState` of the sided virtual keys, which is synchronised with the message being
//!   processed, gives the modifier sides, AltGr (right Alt plus the left Control Windows injects
//!   on layouts that have AltGr), Caps Lock, and Num Lock.

use std::cell::Cell;

use console_domain::input::{Key, KeyAction, KeyEvent, Modifiers, NamedKey};
use serde_json::{Value, json};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, GetKeyboardLayout, GetKeyboardLayoutNameW, MAPVK_VK_TO_CHAR, MapVirtualKeyExW,
    ToUnicodeEx, VIRTUAL_KEY, VK_CAPITAL, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN,
    VK_MENU, VK_NUMLOCK, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, MSG, PM_REMOVE, SetWindowsHookExW, WH_GETMESSAGE, WM_KEYDOWN, WM_KEYUP,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// A key message as Windows delivered it to the window's thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NativeKey {
    /// Virtual-key code (`wParam`).
    pub(crate) vk: u16,
    /// Scan code (`lParam` bits 16–23).
    pub(crate) scan: u16,
    /// Extended-key flag (`lParam` bit 24): the right-hand Control and Alt, the keypad Enter and
    /// `/`, the navigation block, the Windows keys.
    pub(crate) extended: bool,
    /// A key-up message.
    pub(crate) up: bool,
    /// `MSG::time`, milliseconds.
    pub(crate) time: u32,
}

impl NativeKey {
    pub(crate) fn json(&self) -> Value {
        json!({
            "vk": format!("0x{:02X}", self.vk),
            "scan": format!("0x{:02X}", self.scan),
            "ext": self.extended,
            "up": self.up,
            "msg_time": self.time,
        })
    }

    /// The USB HID usage (Keyboard/Keypad page) of the key, from its set-1 scan code.
    pub(crate) fn physical(&self) -> Option<u16> {
        hid_usage(self.scan, self.extended, self.vk)
    }
}

thread_local! {
    /// The last key message this thread retrieved.
    static LAST: Cell<Option<NativeKey>> = const { Cell::new(None) };
    /// The keyboard layout last examined by [`layout_has_altgr`], and the answer.
    static ALTGR: Cell<Option<(isize, bool)>> = const { Cell::new(None) };
}

/// Installs the message hook for the calling thread (the GPUI main thread). It sees only this
/// thread's own messages, never another application's keys.
pub(crate) fn install_hook() -> Result<(), String> {
    // SAFETY: a hook for the calling thread only (no module handle, this thread's id); the
    // procedure is a plain function that lives as long as the program.
    let hook = unsafe {
        SetWindowsHookExW(WH_GETMESSAGE, Some(get_message_hook), None, GetCurrentThreadId())
    };
    hook.map(|_| ()).map_err(|error| error.to_string())
}

unsafe extern "system" fn get_message_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && wparam.0 == PM_REMOVE.0 as usize && lparam.0 != 0 {
        // SAFETY: for `WH_GETMESSAGE`, `lparam` points to the `MSG` being retrieved, valid for
        // the duration of the call; it is only read.
        let msg = unsafe { &*(lparam.0 as *const MSG) };
        let up = match msg.message {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(false),
            WM_KEYUP | WM_SYSKEYUP => Some(true),
            _ => None,
        };
        if let Some(up) = up {
            let bits = msg.lParam.0 as u32;
            let key = NativeKey {
                vk: msg.wParam.0 as u16,
                scan: ((bits >> 16) & 0xFF) as u16,
                extended: (bits >> 24) & 1 == 1,
                up,
                time: msg.time,
            };
            LAST.with(|last| last.set(Some(key)));
            crate::journal::write("native_key", key.json());
        }
    }
    // SAFETY: every hook procedure passes the call on, with the arguments it received.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// The key message GPUI is dispatching, if it is a key-down (`up == false`) or key-up: as the
/// patched `gpui_windows` records it, else as this module's hook recorded it.
pub(crate) fn current_native(up: bool) -> Option<NativeKey> {
    patched_native(up).or_else(|| hooked_native(up))
}

/// The key message as this module's `WH_GETMESSAGE` hook recorded it.
pub(crate) fn hooked_native(up: bool) -> Option<NativeKey> {
    LAST.with(Cell::get).filter(|key| key.up == up)
}

/// The key message as the patched `gpui_windows` recorded it before dispatching it
/// (`vendor/patches/gpui_windows.diff`).
pub(crate) fn patched_native(up: bool) -> Option<NativeKey> {
    gpui_windows::current_key_message().filter(|message| message.key_up == up).map(|message| {
        NativeKey {
            vk: message.virtual_key,
            scan: message.scan_code,
            extended: message.extended,
            up: message.key_up,
            time: message.time,
        }
    })
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    // SAFETY: `GetKeyState` reads this thread's key state; no pointers.
    unsafe { GetKeyState(i32::from(vk.0)) < 0 }
}

fn key_toggled(vk: VIRTUAL_KEY) -> bool {
    // SAFETY: as above.
    unsafe { GetKeyState(i32::from(vk.0)) & 1 == 1 }
}

/// The modifiers held for the message being processed, with side, AltGr, and lock states.
pub(crate) fn modifiers() -> Modifiers {
    let mut modifiers = Modifiers::empty();
    let mut add = |set: bool, bit: Modifiers| {
        if set {
            modifiers = modifiers | bit;
        }
    };
    let left_control = key_down(VK_LCONTROL);
    let right_alt = key_down(VK_RMENU);
    // AltGr: Windows sends right Alt plus an injected left Control on layouts that have AltGr.
    // A real left Control held with right Alt on such a layout looks the same (no timing used).
    let alt_gr = right_alt && left_control && layout_has_altgr();
    add(key_down(VK_LSHIFT), Modifiers::SHIFT_LEFT);
    add(key_down(VK_RSHIFT), Modifiers::SHIFT_RIGHT);
    add(left_control && !alt_gr, Modifiers::CTRL_LEFT);
    add(key_down(VK_RCONTROL), Modifiers::CTRL_RIGHT);
    add(key_down(VK_LMENU), Modifiers::ALT_LEFT);
    add(right_alt && !alt_gr, Modifiers::ALT_RIGHT);
    add(key_down(VK_LWIN), Modifiers::SUPER_LEFT);
    add(key_down(VK_RWIN), Modifiers::SUPER_RIGHT);
    add(alt_gr, Modifiers::ALT_GRAPH);
    add(key_toggled(VK_CAPITAL), Modifiers::CAPS_LOCK);
    add(key_toggled(VK_NUMLOCK), Modifiers::NUM_LOCK);
    modifiers
}

/// Whether the thread's current layout produces characters with Control+Alt (it has AltGr).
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

thread_local! {
    /// The window and height the thread's Win32 caret was created for.
    static CARET: Cell<Option<(isize, i32)>> = const { Cell::new(None) };
}

/// Places a Win32 system caret (never shown) at the text caret, in client pixels, for the
/// focused window: what tools that follow the system caret (the emoji panel, magnifiers) read.
/// GPUI creates none.
pub(crate) fn place_system_caret(x: f32, y: f32, height: f32) {
    // SAFETY: returns this thread's focused window, if any.
    let window = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() };
    if window.is_invalid() {
        return;
    }
    let height = height.round() as i32;
    let key = (window.0 as isize, height);
    if CARET.with(Cell::get) != Some(key) {
        // SAFETY: creates the calling thread's caret for its own focused window; a caret that
        // is never shown is valid.
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::CreateCaret(window, None, 1, height)
        };
        CARET.with(|caret| caret.set(Some(key)));
    }
    // SAFETY: moves the calling thread's caret.
    let _ = unsafe {
        windows::Win32::UI::WindowsAndMessaging::SetCaretPos(x.round() as i32, y.round() as i32)
    };
}

/// The thread's layout as a KLID string (`00000407` for German).
pub(crate) fn layout_id() -> String {
    let mut name = [0u16; 9];
    // SAFETY: the buffer has the documented size (KL_NAMELENGTH).
    match unsafe { GetKeyboardLayoutNameW(&mut name) } {
        Ok(()) => String::from_utf16_lossy(&name[..8]),
        Err(error) => format!("error: {error}"),
    }
}

/// The character the key produces without modifiers on the current layout (lower case).
fn base_char(vk: u16) -> Option<char> {
    // SAFETY: plain value call on the thread's layout.
    let value =
        unsafe { MapVirtualKeyExW(u32::from(vk), MAPVK_VK_TO_CHAR, Some(GetKeyboardLayout(0))) };
    let c = char::from_u32(value & 0xFFFF).filter(|c| *c != '\0' && !c.is_control())?;
    c.to_lowercase().next()
}

/// The key of a GPUI key event (spec §5.5 "key"): a keypad key by its location, a named or
/// function key by GPUI's name, and a character key as the character it produces without
/// modifiers on the current layout (so Shift+2 is `2` with Shift, salvage G9).
pub(crate) fn key(gpui_key: &str, native: Option<&NativeKey>) -> Option<Key> {
    if let Some(named) = native.and_then(keypad_key) {
        return Some(Key::Named(named));
    }
    let named = match gpui_key {
        "enter" => Some(NamedKey::Enter),
        "tab" => Some(NamedKey::Tab),
        "backspace" => Some(NamedKey::Backspace),
        "escape" => Some(NamedKey::Escape),
        "insert" => Some(NamedKey::Insert),
        "delete" => Some(NamedKey::Delete),
        "left" => Some(NamedKey::Left),
        "right" => Some(NamedKey::Right),
        "up" => Some(NamedKey::Up),
        "down" => Some(NamedKey::Down),
        "pageup" => Some(NamedKey::PageUp),
        "pagedown" => Some(NamedKey::PageDown),
        "home" => Some(NamedKey::Home),
        "end" => Some(NamedKey::End),
        "menu" => Some(NamedKey::Menu),
        _ => None,
    };
    if let Some(named) = named {
        return Some(Key::Named(named));
    }
    if let Some(number) = gpui_key
        .strip_prefix('f')
        .and_then(|digits| digits.parse::<u8>().ok())
        .filter(|number| (1..=35).contains(number))
    {
        return Some(Key::Function(number));
    }
    if gpui_key == "space" {
        return Some(Key::Char(' '));
    }
    if let Some(c) = native.and_then(|native| base_char(native.vk)) {
        return Some(Key::Char(c));
    }
    let mut chars = gpui_key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(Key::Char(c)),
        _ => None,
    }
}

/// A key on the numeric keypad, by scan code; which key it is depends on Num Lock (the virtual
/// key already reflects it).
fn keypad_key(native: &NativeKey) -> Option<NamedKey> {
    let on_keypad = matches!(
        (native.scan, native.extended),
        (0x47..=0x53, false) | (0x37, false) | (0x35, true) | (0x1C, true) | (0x59, false)
    );
    if !on_keypad {
        return None;
    }
    Some(match native.vk {
        0x60 => NamedKey::Keypad0,
        0x61 => NamedKey::Keypad1,
        0x62 => NamedKey::Keypad2,
        0x63 => NamedKey::Keypad3,
        0x64 => NamedKey::Keypad4,
        0x65 => NamedKey::Keypad5,
        0x66 => NamedKey::Keypad6,
        0x67 => NamedKey::Keypad7,
        0x68 => NamedKey::Keypad8,
        0x69 => NamedKey::Keypad9,
        0x6A => NamedKey::KeypadMultiply,
        0x6B => NamedKey::KeypadAdd,
        0x6C => NamedKey::KeypadSeparator,
        0x6D => NamedKey::KeypadSubtract,
        0x6E => NamedKey::KeypadDecimal,
        0x6F => NamedKey::KeypadDivide,
        0x0D => NamedKey::KeypadEnter,
        0x0C => NamedKey::KeypadBegin,
        0x21 => NamedKey::KeypadPageUp,
        0x22 => NamedKey::KeypadPageDown,
        0x23 => NamedKey::KeypadEnd,
        0x24 => NamedKey::KeypadHome,
        0x25 => NamedKey::KeypadLeft,
        0x26 => NamedKey::KeypadUp,
        0x27 => NamedKey::KeypadRight,
        0x28 => NamedKey::KeypadDown,
        0x2D => NamedKey::KeypadInsert,
        0x2E => NamedKey::KeypadDelete,
        0x92 => NamedKey::KeypadEqual,
        _ => return None,
    })
}

/// USB HID usage (page 0x07) of a set-1 scan code.
fn hid_usage(scan: u16, extended: bool, vk: u16) -> Option<u16> {
    // Pause arrives as scan 0x45 like Num Lock; the virtual key tells them apart.
    match vk {
        0x13 => return Some(0x48),
        0x90 => return Some(0x53),
        _ => {}
    }
    let usage = if extended {
        match scan {
            0x1C => 0x58,
            0x1D => 0xE4,
            0x35 => 0x54,
            0x37 => 0x46,
            0x38 => 0xE6,
            0x46 => 0x48,
            0x47 => 0x4A,
            0x48 => 0x52,
            0x49 => 0x4B,
            0x4B => 0x50,
            0x4D => 0x4F,
            0x4F => 0x4D,
            0x50 => 0x51,
            0x51 => 0x4E,
            0x52 => 0x49,
            0x53 => 0x4C,
            0x5B => 0xE3,
            0x5C => 0xE7,
            0x5D => 0x65,
            _ => return None,
        }
    } else {
        match scan {
            0x01 => 0x29,
            0x02..=0x0A => 0x1E + (scan - 0x02),
            0x0B => 0x27,
            0x0C => 0x2D,
            0x0D => 0x2E,
            0x0E => 0x2A,
            0x0F => 0x2B,
            0x10 => 0x14,
            0x11 => 0x1A,
            0x12 => 0x08,
            0x13 => 0x15,
            0x14 => 0x17,
            0x15 => 0x1C,
            0x16 => 0x18,
            0x17 => 0x0C,
            0x18 => 0x12,
            0x19 => 0x13,
            0x1A => 0x2F,
            0x1B => 0x30,
            0x1C => 0x28,
            0x1D => 0xE0,
            0x1E => 0x04,
            0x1F => 0x16,
            0x20 => 0x07,
            0x21 => 0x09,
            0x22 => 0x0A,
            0x23 => 0x0B,
            0x24 => 0x0D,
            0x25 => 0x0E,
            0x26 => 0x0F,
            0x27 => 0x33,
            0x28 => 0x34,
            0x29 => 0x35,
            0x2A => 0xE1,
            0x2B => 0x31,
            0x2C => 0x1D,
            0x2D => 0x1B,
            0x2E => 0x06,
            0x2F => 0x19,
            0x30 => 0x05,
            0x31 => 0x11,
            0x32 => 0x10,
            0x33 => 0x36,
            0x34 => 0x37,
            0x35 => 0x38,
            0x36 => 0xE5,
            0x37 => 0x55,
            0x38 => 0xE2,
            0x39 => 0x2C,
            0x3A => 0x39,
            0x3B..=0x44 => 0x3A + (scan - 0x3B),
            0x46 => 0x47,
            0x47 => 0x5F,
            0x48 => 0x60,
            0x49 => 0x61,
            0x4A => 0x56,
            0x4B => 0x5C,
            0x4C => 0x5D,
            0x4D => 0x5E,
            0x4E => 0x57,
            0x4F => 0x59,
            0x50 => 0x5A,
            0x51 => 0x5B,
            0x52 => 0x62,
            0x53 => 0x63,
            0x56 => 0x64,
            0x57 => 0x44,
            0x58 => 0x45,
            0x59 => 0x67,
            0x64..=0x6E => 0x68 + (scan - 0x64),
            0x70 => 0x88,
            0x73 => 0x87,
            0x76 => 0x73,
            0x79 => 0x8A,
            0x7B => 0x8B,
            0x7D => 0x89,
            _ => return None,
        }
    };
    Some(usage)
}

/// Names of the set modifier bits, for the log.
pub(crate) fn modifier_names(modifiers: Modifiers) -> Vec<&'static str> {
    [
        (Modifiers::SHIFT_LEFT, "ShiftLeft"),
        (Modifiers::SHIFT_RIGHT, "ShiftRight"),
        (Modifiers::CTRL_LEFT, "CtrlLeft"),
        (Modifiers::CTRL_RIGHT, "CtrlRight"),
        (Modifiers::ALT_LEFT, "AltLeft"),
        (Modifiers::ALT_RIGHT, "AltRight"),
        (Modifiers::SUPER_LEFT, "SuperLeft"),
        (Modifiers::SUPER_RIGHT, "SuperRight"),
        (Modifiers::ALT_GRAPH, "AltGr"),
        (Modifiers::CAPS_LOCK, "CapsLock"),
        (Modifiers::NUM_LOCK, "NumLock"),
    ]
    .into_iter()
    .filter(|(bit, _)| modifiers.contains(*bit))
    .map(|(_, name)| name)
    .collect()
}

/// A short name of a key for the log and the display: `Char(q)`, `Named(KeypadEnter)`, `F13`.
pub(crate) fn key_name(key: Key) -> String {
    match key {
        Key::Char(c) => format!("Char({c})"),
        Key::Named(named) => format!("Named({named:?})"),
        Key::Function(number) => format!("F{number}"),
    }
}

/// The C-2.0 `KeyEvent` as JSON (field names as in `common.proto`).
pub(crate) fn key_event_json(event: &KeyEvent) -> Value {
    json!({
        "key": key_name(event.key),
        "action": match event.action {
            KeyAction::Press => "PRESS",
            KeyAction::Repeat => "REPEAT",
            KeyAction::Release => "RELEASE",
        },
        "modifiers": event.modifiers.bits(),
        "modifier_names": modifier_names(event.modifiers),
        "text": event.text,
        "physical": event.physical.map(|usage| format!("0x{usage:02X}")),
    })
}

/// GPUI's own modifier booleans, for comparison in the log.
pub(crate) fn gpui_modifiers_json(modifiers: &gpui::Modifiers) -> Value {
    json!({
        "control": modifiers.control,
        "alt": modifiers.alt,
        "shift": modifiers.shift,
        "platform": modifiers.platform,
    })
}
