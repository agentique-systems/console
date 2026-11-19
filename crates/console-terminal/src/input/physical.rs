//! Physical keys: USB HID usages of the Keyboard/Keypad page (0x07), as the contract carries
//! them (`KeyEvent::physical`), with what a PC keyboard and the US layout make of them.
//!
//! Sources: "HID Usage Tables", chapter 10 "Keyboard/Keypad Page (0x07)"; Microsoft, "Keyboard
//! Scan Code Specification" (scan code set 1, its table of HID usages); Microsoft Learn,
//! "Virtual-Key Codes".

/// What one physical key is on a PC keyboard with the US layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PcKey {
    /// Scan code set 1 make code, without the `E0` prefix.
    pub scan: u16,
    /// The make code has the `E0` prefix: Windows marks the key `ENHANCED_KEY`.
    pub extended: bool,
    /// The Windows virtual-key code the US layout gives the key.
    pub vk: u16,
    /// The character the key types on the US layout without modifiers, for character keys.
    pub base: Option<char>,
}

const fn key(scan: u16, vk: u16, base: char) -> PcKey {
    PcKey { scan, extended: false, vk, base: Some(base) }
}

const fn named(scan: u16, vk: u16) -> PcKey {
    PcKey { scan, extended: false, vk, base: None }
}

const fn extended(scan: u16, vk: u16) -> PcKey {
    PcKey { scan, extended: true, vk, base: None }
}

/// The PC key of HID usage `usage`, or `None` for usages without one here.
pub(crate) fn pc_key(usage: u16) -> Option<PcKey> {
    Some(match usage {
        // Letters a..z: usages 0x04..0x1D.
        0x04..=0x1D => {
            const SCANS: [u16; 26] = [
                0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31,
                0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
            ];
            let index = usage - 0x04;
            // `index` is below 26, so the casts cannot truncate.
            let letter = char::from(b'a' + index as u8);
            key(SCANS[usize::from(index)], u16::from(b'A') + index, letter)
        }
        // Digits 1..9, 0: usages 0x1E..0x27, scan codes 0x02..0x0B.
        0x1E..=0x27 => {
            let index = usage - 0x1E;
            let digit = if index == 9 { '0' } else { char::from(b'1' + index as u8) };
            key(0x02 + index, u16::from(digit as u8), digit)
        }
        0x28 => named(0x1C, 0x0D),     // Enter, VK_RETURN
        0x29 => named(0x01, 0x1B),     // Escape, VK_ESCAPE
        0x2A => named(0x0E, 0x08),     // Backspace, VK_BACK
        0x2B => named(0x0F, 0x09),     // Tab, VK_TAB
        0x2C => key(0x39, 0x20, ' '),  // Space, VK_SPACE
        0x2D => key(0x0C, 0xBD, '-'),  // VK_OEM_MINUS
        0x2E => key(0x0D, 0xBB, '='),  // VK_OEM_PLUS
        0x2F => key(0x1A, 0xDB, '['),  // VK_OEM_4
        0x30 => key(0x1B, 0xDD, ']'),  // VK_OEM_6
        0x31 => key(0x2B, 0xDC, '\\'), // VK_OEM_5
        // Non-US `#` (the ISO key left of Enter) shares the scan code of US `\`.
        0x32 => key(0x2B, 0xDC, '\\'),
        0x33 => key(0x27, 0xBA, ';'),  // VK_OEM_1
        0x34 => key(0x28, 0xDE, '\''), // VK_OEM_7
        0x35 => key(0x29, 0xC0, '`'),  // VK_OEM_3
        0x36 => key(0x33, 0xBC, ','),  // VK_OEM_COMMA
        0x37 => key(0x34, 0xBE, '.'),  // VK_OEM_PERIOD
        0x38 => key(0x35, 0xBF, '/'),  // VK_OEM_2
        0x39 => named(0x3A, 0x14),     // Caps Lock, VK_CAPITAL
        // F1..F12: VK_F1..VK_F12; scan codes 0x3B..0x44, then 0x57, 0x58.
        0x3A..=0x45 => {
            let index = usage - 0x3A;
            let scan = match index {
                0..=9 => 0x3B + index,
                10 => 0x57,
                _ => 0x58,
            };
            named(scan, 0x70 + index)
        }
        0x46 => extended(0x37, 0x2C), // Print Screen, VK_SNAPSHOT
        0x47 => named(0x46, 0x91),    // Scroll Lock, VK_SCROLL
        0x48 => named(0x45, 0x13),    // Pause, VK_PAUSE
        0x49 => extended(0x52, 0x2D), // Insert
        0x4A => extended(0x47, 0x24), // Home
        0x4B => extended(0x49, 0x21), // Page Up, VK_PRIOR
        0x4C => extended(0x53, 0x2E), // Delete
        0x4D => extended(0x4F, 0x23), // End
        0x4E => extended(0x51, 0x22), // Page Down, VK_NEXT
        0x4F => extended(0x4D, 0x27), // Right
        0x50 => extended(0x4B, 0x25), // Left
        0x51 => extended(0x50, 0x28), // Down
        0x52 => extended(0x48, 0x26), // Up
        // Num Lock: scan code 0x45 without a prefix, but Windows reports it as an enhanced key.
        0x53 => PcKey { scan: 0x45, extended: true, vk: 0x90, base: None },
        0x54 => extended(0x35, 0x6F), // Keypad /, VK_DIVIDE
        0x55 => named(0x37, 0x6A),    // Keypad *, VK_MULTIPLY
        0x56 => named(0x4A, 0x6D),    // Keypad -, VK_SUBTRACT
        0x57 => named(0x4E, 0x6B),    // Keypad +, VK_ADD
        0x58 => extended(0x1C, 0x0D), // Keypad Enter, VK_RETURN
        // Keypad 1..9, 0, and `.` with Num Lock on: VK_NUMPAD1..VK_NUMPAD9, VK_NUMPAD0,
        // VK_DECIMAL.
        0x59..=0x61 => {
            const SCANS: [u16; 9] = [0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49];
            let index = usage - 0x59;
            named(SCANS[usize::from(index)], 0x61 + index)
        }
        0x62 => named(0x52, 0x60),
        0x63 => named(0x53, 0x6E),
        // The ISO key between left Shift and Z: VK_OEM_102; the US layout types `\` there.
        0x64 => key(0x56, 0xE2, '\\'),
        0x65 => extended(0x5D, 0x5D), // Application (Menu), VK_APPS
        0x67 => named(0x59, 0x92),    // Keypad =, VK_OEM_NEC_EQUAL
        // F13..F24: VK_F13..VK_F24.
        0x68..=0x73 => {
            const SCANS: [u16; 12] =
                [0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x76];
            let index = usage - 0x68;
            named(SCANS[usize::from(index)], 0x7C + index)
        }
        0x85 => named(0x7E, 0x6C), // Keypad comma (Brazil), VK_SEPARATOR
        0x87 => named(0x73, 0xC1), // International1 (Ro, Japan), VK_ABNT_C1
        0x88 => named(0x70, 0x15), // International2 (Katakana/Hiragana), VK_KANA
        0x89 => named(0x7D, 0xDC), // International3 (Yen)
        0x8A => named(0x79, 0x1C), // International4 (Henkan), VK_CONVERT
        0x8B => named(0x7B, 0x1D), // International5 (Muhenkan), VK_NONCONVERT
        _ => return None,
    })
}

/// The character the physical key types on the US layout without modifiers: the kitty
/// protocol's base-layout key ("Key codes": "the PC-101 US keyboard layout").
pub(crate) fn base_char(usage: u16) -> Option<char> {
    pc_key(usage)?.base
}

/// The HID usage of the key that types `c` without modifiers on the US layout, for character
/// keys whose event carries no physical key.
pub(crate) fn us_usage(c: char) -> Option<u16> {
    Some(match c {
        'a'..='z' => 0x04 + (c as u16 - u16::from(b'a')),
        '1'..='9' => 0x1E + (c as u16 - u16::from(b'1')),
        '0' => 0x27,
        ' ' => 0x2C,
        '-' => 0x2D,
        '=' => 0x2E,
        '[' => 0x2F,
        ']' => 0x30,
        '\\' => 0x31,
        ';' => 0x33,
        '\'' => 0x34,
        '`' => 0x35,
        ',' => 0x36,
        '.' => 0x37,
        '/' => 0x38,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_digits_and_punctuation_round_trip_through_the_us_layout() {
        for c in ('a'..='z').chain('0'..='9').chain("-=[]\\;'`,./ ".chars()) {
            let usage = us_usage(c).unwrap_or_else(|| panic!("{c:?} has a US key"));
            assert_eq!(base_char(usage), Some(c), "{c:?}");
        }
    }

    #[test]
    fn the_table_matches_the_scan_code_specification_samples() {
        // Microsoft, "Keyboard Scan Code Specification", annex "USB HID to PS/2 Scan Code
        // Translation Table", scan code set 1 column.
        for (usage, scan, extended, vk) in [
            (0x04, 0x1E, false, 0x41), // a
            (0x14, 0x10, false, 0x51), // q
            (0x1F, 0x03, false, 0x32), // 2
            (0x27, 0x0B, false, 0x30), // 0
            (0x28, 0x1C, false, 0x0D), // Enter
            (0x3A, 0x3B, false, 0x70), // F1
            (0x3E, 0x3F, false, 0x74), // F5
            (0x44, 0x57, false, 0x7A), // F11
            (0x4C, 0x53, true, 0x2E),  // Delete
            (0x52, 0x48, true, 0x26),  // Up
            (0x58, 0x1C, true, 0x0D),  // Keypad Enter
            (0x62, 0x52, false, 0x60), // Keypad 0
            (0x73, 0x76, false, 0x87), // F24
        ] {
            let pc = pc_key(usage).unwrap();
            assert_eq!((pc.scan, pc.extended, pc.vk), (scan, extended, vk), "usage {usage:#x}");
        }
        assert_eq!(pc_key(0x00), None);
        assert_eq!(pc_key(0xFFFF), None);
    }
}
