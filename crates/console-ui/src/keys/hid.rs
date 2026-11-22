//! Physical keys (spec §5.5 "physical key where the platform provides it"): set-1 scan codes as
//! Windows reports them and Linux evdev key codes, to USB HID usages (page 0x07), and keypad
//! keys by location. Pure tables, used by the Windows and Linux key paths (Spike I).

use console_domain::input::NamedKey;

/// USB HID usage (Keyboard/Keypad page) of a set-1 scan code with its extended flag; `vk`
/// tells apart the keys that share a scan code (Pause and Num Lock).
#[must_use]
pub(crate) fn usage(scan: u16, extended: bool, vk: u16) -> Option<u16> {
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

/// USB HID usage (Keyboard/Keypad page) of a Linux evdev key code (`KEY_*` of
/// `linux/input-event-codes.h`): the codes 1 to 88 are the set-1 scan codes of the same keys
/// (Num Lock aside); the others are listed.
#[must_use]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn evdev_usage(code: u32) -> Option<u16> {
    let code = u16::try_from(code).ok()?;
    let usage = match code {
        69 => 0x53, // KEY_NUMLOCK
        1..=88 => return usage(code, false, 0),
        89 => 0x87,                       // KEY_RO
        92 => 0x8A,                       // KEY_HENKAN
        93 => 0x88,                       // KEY_KATAKANAHIRAGANA
        94 => 0x8B,                       // KEY_MUHENKAN
        96 => 0x58,                       // KEY_KPENTER
        97 => 0xE4,                       // KEY_RIGHTCTRL
        98 => 0x54,                       // KEY_KPSLASH
        99 => 0x46,                       // KEY_SYSRQ (Print Screen)
        100 => 0xE6,                      // KEY_RIGHTALT
        102 => 0x4A,                      // KEY_HOME
        103 => 0x52,                      // KEY_UP
        104 => 0x4B,                      // KEY_PAGEUP
        105 => 0x50,                      // KEY_LEFT
        106 => 0x4F,                      // KEY_RIGHT
        107 => 0x4D,                      // KEY_END
        108 => 0x51,                      // KEY_DOWN
        109 => 0x4E,                      // KEY_PAGEDOWN
        110 => 0x49,                      // KEY_INSERT
        111 => 0x4C,                      // KEY_DELETE
        117 => 0x67,                      // KEY_KPEQUAL
        119 => 0x48,                      // KEY_PAUSE
        121 => 0x85,                      // KEY_KPCOMMA
        122 => 0x90,                      // KEY_HANGEUL
        123 => 0x91,                      // KEY_HANJA
        124 => 0x89,                      // KEY_YEN
        125 => 0xE3,                      // KEY_LEFTMETA
        126 => 0xE7,                      // KEY_RIGHTMETA
        127 => 0x65,                      // KEY_COMPOSE
        183..=194 => 0x68 + (code - 183), // KEY_F13 to KEY_F24
        _ => return None,
    };
    Some(usage)
}

/// The keypad key at a scan code, as the virtual key says it is now (the virtual key already
/// reflects Num Lock: keypad 1 is `VK_NUMPAD1` with Num Lock on and `VK_END` with it off).
#[must_use]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn keypad_key(scan: u16, extended: bool, vk: u16) -> Option<NamedKey> {
    let on_keypad = matches!(
        (scan, extended),
        (0x47..=0x53, false) | (0x37, false) | (0x35, true) | (0x1C, true) | (0x59, false)
    );
    if !on_keypad {
        return None;
    }
    Some(match vk {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_codes_map_to_hid_usages() {
        assert_eq!(usage(0x1E, false, 0x41), Some(0x04)); // A
        assert_eq!(usage(0x1C, false, 0x0D), Some(0x28)); // Enter
        assert_eq!(usage(0x1C, true, 0x0D), Some(0x58)); // keypad Enter
        assert_eq!(usage(0x1D, true, 0xA3), Some(0xE4)); // right Control
        assert_eq!(usage(0x45, false, 0x13), Some(0x48)); // Pause
        assert_eq!(usage(0x45, false, 0x90), Some(0x53)); // Num Lock
        assert_eq!(usage(0x64, false, 0x7C), Some(0x68)); // F13
        assert_eq!(usage(0x3B, false, 0x70), Some(0x3A)); // F1
        assert_eq!(usage(0x7F, true, 0), None);
    }

    #[test]
    fn evdev_codes_map_to_hid_usages() {
        assert_eq!(evdev_usage(30), Some(0x04)); // KEY_A
        assert_eq!(evdev_usage(16), Some(0x14)); // KEY_Q
        assert_eq!(evdev_usage(28), Some(0x28)); // KEY_ENTER
        assert_eq!(evdev_usage(96), Some(0x58)); // KEY_KPENTER
        assert_eq!(evdev_usage(29), Some(0xE0)); // KEY_LEFTCTRL
        assert_eq!(evdev_usage(97), Some(0xE4)); // KEY_RIGHTCTRL
        assert_eq!(evdev_usage(100), Some(0xE6)); // KEY_RIGHTALT (AltGr)
        assert_eq!(evdev_usage(69), Some(0x53)); // KEY_NUMLOCK
        assert_eq!(evdev_usage(119), Some(0x48)); // KEY_PAUSE
        assert_eq!(evdev_usage(79), Some(0x59)); // KEY_KP1
        assert_eq!(evdev_usage(86), Some(0x64)); // KEY_102ND
        assert_eq!(evdev_usage(88), Some(0x45)); // KEY_F12
        assert_eq!(evdev_usage(183), Some(0x68)); // KEY_F13
        assert_eq!(evdev_usage(194), Some(0x73)); // KEY_F24
        assert_eq!(evdev_usage(0), None);
        assert_eq!(evdev_usage(84), None);
        assert_eq!(evdev_usage(1 << 20), None);
    }

    #[test]
    fn keypad_keys_follow_num_lock() {
        assert_eq!(keypad_key(0x4F, false, 0x61), Some(NamedKey::Keypad1));
        assert_eq!(keypad_key(0x4F, false, 0x23), Some(NamedKey::KeypadEnd));
        assert_eq!(keypad_key(0x1C, true, 0x0D), Some(NamedKey::KeypadEnter));
        assert_eq!(keypad_key(0x1C, false, 0x0D), None);
        // The navigation block's End is extended: not the keypad.
        assert_eq!(keypad_key(0x4F, true, 0x23), None);
    }
}
