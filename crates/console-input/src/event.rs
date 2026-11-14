//! Platform-neutral input events (spec §7.4).
//!
//! Every platform difference is data in these types: the GUI maps its native key, mouse, and
//! focus events to them, and the encoder never asks which operating system it runs on.

use std::ops::BitOr;

/// Modifier and lock state at the time of an input event (spec §7.4).
///
/// `meta` is the Super / Windows / Command key. It is encoded as bit 8 of the modifier
/// parameter, which xterm calls "Meta" and the kitty keyboard protocol calls "super".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Modifiers {
    /// Either Shift key is held.
    pub shift: bool,
    /// Either Control key is held.
    pub ctrl: bool,
    /// Either Alt key (Option on macOS) is held.
    pub alt: bool,
    /// The Super / Windows / Command key is held.
    pub meta: bool,
    /// Caps Lock is engaged (reported only by the kitty keyboard protocol).
    pub caps_lock: bool,
    /// Num Lock is engaged (kitty keyboard protocol; also overrides application keypad mode).
    pub num_lock: bool,
}

impl Modifiers {
    /// No modifier held and no lock engaged.
    pub const NONE: Self = Self {
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
        caps_lock: false,
        num_lock: false,
    };
    /// Shift only.
    pub const SHIFT: Self = Self { shift: true, ..Self::NONE };
    /// Control only.
    pub const CTRL: Self = Self { ctrl: true, ..Self::NONE };
    /// Alt only.
    pub const ALT: Self = Self { alt: true, ..Self::NONE };
    /// Super / Windows / Command only.
    pub const META: Self = Self { meta: true, ..Self::NONE };
    /// Caps Lock engaged, nothing held.
    pub const CAPS_LOCK: Self = Self { caps_lock: true, ..Self::NONE };
    /// Num Lock engaged, nothing held.
    pub const NUM_LOCK: Self = Self { num_lock: true, ..Self::NONE };

    /// True when Shift, Control, Alt, or Super is held (locks do not count).
    pub const fn any_held(self) -> bool {
        self.shift || self.ctrl || self.alt || self.meta
    }

    /// The xterm modifier parameter: 1 + Shift(1) + Alt(2) + Control(4) + Meta(8)
    /// (xterm ctlseqs, "PC-Style Function Keys"). Locks are not encoded.
    pub(crate) const fn xterm_param(self) -> u32 {
        1 + self.held_bits()
    }

    /// Shift(1) | Alt(2) | Control(4) | Super(8): the bits shared by xterm and kitty.
    pub(crate) const fn held_bits(self) -> u32 {
        (self.shift as u32)
            | ((self.alt as u32) << 1)
            | ((self.ctrl as u32) << 2)
            | ((self.meta as u32) << 3)
    }

    /// Caps Lock(64) | Num Lock(128) (kitty keyboard protocol, "Modifiers").
    pub(crate) const fn lock_bits(self) -> u32 {
        ((self.caps_lock as u32) << 6) | ((self.num_lock as u32) << 7)
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self {
            shift: self.shift || rhs.shift,
            ctrl: self.ctrl || rhs.ctrl,
            alt: self.alt || rhs.alt,
            meta: self.meta || rhs.meta,
            caps_lock: self.caps_lock || rhs.caps_lock,
            num_lock: self.num_lock || rhs.num_lock,
        }
    }
}

/// A key, independent of platform key codes (spec §7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// A character key, named by the character it produces **without Shift** in the active
    /// layout (`a`, `2`, `ß`, `ф`), as the kitty keyboard protocol defines key codes. Upper-case
    /// letters are folded to lower case. Control characters are not keys: such an event encodes
    /// to nothing. `Char(' ')` is the same key as [`Key::Space`].
    Char(char),
    /// Enter / Return on the main block.
    Enter,
    /// Tab.
    Tab,
    /// Backspace.
    Backspace,
    /// Escape.
    Escape,
    /// The space bar.
    Space,
    /// Insert.
    Insert,
    /// Delete (forward delete).
    Delete,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Cursor up.
    Up,
    /// Cursor down.
    Down,
    /// Cursor left.
    Left,
    /// Cursor right.
    Right,
    /// Function key F1 to F35. Other numbers encode to nothing.
    F(u8),
    /// A key on the numeric keypad.
    Keypad(KeypadKey),
    /// Caps Lock (reported only by the kitty protocol's report-all-keys mode).
    CapsLock,
    /// Scroll Lock.
    ScrollLock,
    /// Num Lock (reported only by the kitty protocol's report-all-keys mode).
    NumLock,
    /// Print Screen.
    PrintScreen,
    /// Pause / Break.
    Pause,
    /// The Menu (application) key.
    Menu,
    /// A modifier key pressed or released on its own.
    Modifier(ModifierKey),
    /// A media key.
    Media(MediaKey),
}

/// Keys of the numeric keypad.
///
/// The GUI reports the variant that matches the Num Lock state: `Digit` and `Decimal` when the
/// key produces a character, the navigation variants (`Home`, `Left`, `Begin`, …) when it does
/// not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeypadKey {
    /// Keypad 0 to 9. Other numbers encode to nothing.
    Digit(u8),
    /// Keypad decimal point (`.` or `,` depending on layout; the layout's text wins).
    Decimal,
    /// Keypad `/`.
    Divide,
    /// Keypad `*`.
    Multiply,
    /// Keypad `-`.
    Subtract,
    /// Keypad `+`.
    Add,
    /// Keypad Enter.
    Enter,
    /// Keypad `=`.
    Equal,
    /// Keypad separator (`,` on keyboards that have it).
    Separator,
    /// Keypad cursor left (4 without Num Lock).
    Left,
    /// Keypad cursor right (6 without Num Lock).
    Right,
    /// Keypad cursor up (8 without Num Lock).
    Up,
    /// Keypad cursor down (2 without Num Lock).
    Down,
    /// Keypad Page Up (9 without Num Lock).
    PageUp,
    /// Keypad Page Down (3 without Num Lock).
    PageDown,
    /// Keypad Home (7 without Num Lock).
    Home,
    /// Keypad End (1 without Num Lock).
    End,
    /// Keypad Insert (0 without Num Lock).
    Insert,
    /// Keypad Delete (decimal key without Num Lock).
    Delete,
    /// Keypad Begin (5 without Num Lock).
    Begin,
}

/// Modifier keys as keys in their own right (kitty keyboard protocol, "Functional key
/// definitions").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModifierKey {
    /// Left Shift.
    LeftShift,
    /// Left Control.
    LeftControl,
    /// Left Alt (left Option on macOS).
    LeftAlt,
    /// Left Super / Windows / Command.
    LeftSuper,
    /// Left Hyper (X11/Wayland only).
    LeftHyper,
    /// Left Meta (X11/Wayland only; not the Super key).
    LeftMeta,
    /// Right Shift.
    RightShift,
    /// Right Control.
    RightControl,
    /// Right Alt (right Option on macOS; AltGr on layouts that use it).
    RightAlt,
    /// Right Super / Windows / Command.
    RightSuper,
    /// Right Hyper (X11/Wayland only).
    RightHyper,
    /// Right Meta (X11/Wayland only; not the Super key).
    RightMeta,
    /// ISO Level 3 Shift (AltGr on X11/Wayland).
    IsoLevel3Shift,
    /// ISO Level 5 Shift.
    IsoLevel5Shift,
}

/// Media keys (kitty keyboard protocol, "Functional key definitions").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKey {
    /// Play.
    Play,
    /// Pause.
    Pause,
    /// Play/Pause toggle.
    PlayPause,
    /// Reverse.
    Reverse,
    /// Stop.
    Stop,
    /// Fast forward.
    FastForward,
    /// Rewind.
    Rewind,
    /// Next track.
    TrackNext,
    /// Previous track.
    TrackPrevious,
    /// Record.
    Record,
    /// Volume down.
    LowerVolume,
    /// Volume up.
    RaiseVolume,
    /// Mute.
    MuteVolume,
}

/// Whether a key went down, auto-repeated, or went up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum KeyEventKind {
    /// The key went down.
    #[default]
    Press,
    /// The key is held and auto-repeats.
    Repeat,
    /// The key went up. Encoded only by win32-input-mode and the kitty protocol's event-type
    /// reporting.
    Release,
}

/// Which Alt (Option) key is held, for the macOS per-side Option-as-Meta setting (spec §7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AltSide {
    /// The platform did not say. Matches every per-side setting (`Left`, `Right`, and `Both`).
    #[default]
    Unknown,
    /// Only the left Alt/Option key is held.
    Left,
    /// Only the right Alt/Option key is held.
    Right,
    /// Both Alt/Option keys are held.
    Both,
}

/// The Win32 `KEY_EVENT_RECORD` fields of a key event (spec §7.4 "Windows"; ConPTY
/// win32-input-mode specification, "`win32-input-mode` sequences"). Only the Windows GUI can
/// supply it. `bKeyDown` is not stored here: it comes from [`KeyEvent::kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Win32Key {
    /// `wVirtualKeyCode`.
    pub virtual_key: u16,
    /// `wVirtualScanCode`.
    pub scan_code: u16,
    /// `uChar.UnicodeChar`: one UTF-16 code unit, 0 when the key produces no character. A
    /// character outside the Basic Multilingual Plane is two events, one per surrogate, as
    /// Windows itself delivers it.
    pub unicode_char: u16,
    /// `dwControlKeyState`: a combination of the [`win32_state`](crate::win32_state) flags.
    pub control_key_state: u32,
    /// `wRepeatCount`. 0 is sent as 1.
    pub repeat_count: u16,
}

impl Default for Win32Key {
    fn default() -> Self {
        Self {
            virtual_key: 0,
            scan_code: 0,
            unicode_char: 0,
            control_key_state: 0,
            repeat_count: 1,
        }
    }
}

/// `dwControlKeyState` flags of a Win32 `KEY_EVENT_RECORD` (Microsoft Learn,
/// "KEY_EVENT_RECORD structure").
pub mod win32_state {
    /// The right Alt key is pressed.
    pub const RIGHT_ALT_PRESSED: u32 = 0x0001;
    /// The left Alt key is pressed.
    pub const LEFT_ALT_PRESSED: u32 = 0x0002;
    /// The right Control key is pressed.
    pub const RIGHT_CTRL_PRESSED: u32 = 0x0004;
    /// The left Control key is pressed.
    pub const LEFT_CTRL_PRESSED: u32 = 0x0008;
    /// A Shift key is pressed.
    pub const SHIFT_PRESSED: u32 = 0x0010;
    /// Num Lock is on.
    pub const NUMLOCK_ON: u32 = 0x0020;
    /// Scroll Lock is on.
    pub const SCROLLLOCK_ON: u32 = 0x0040;
    /// Caps Lock is on.
    pub const CAPSLOCK_ON: u32 = 0x0080;
    /// The key is an enhanced key (cursor cluster, keypad `/` and Enter, right-hand modifiers).
    pub const ENHANCED_KEY: u32 = 0x0100;
}

/// One key event (spec §7.4 routing step 4).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyEvent {
    /// The key.
    pub key: Key,
    /// Press, repeat, or release.
    pub kind: KeyEventKind,
    /// Modifier and lock state. For a press of a modifier key the encoder sets that modifier's
    /// bit itself; for a release it reports the state as given, so supply the state after the
    /// event (kitty keyboard protocol, "Modifiers").
    pub modifiers: Modifiers,
    /// The text the keyboard layout produced for this event, if any. Text containing a C0 or
    /// C1 control character or DEL is treated as absent. The text is used only when neither
    /// Control, nor Alt acting as Meta, nor Super is held: macOS composes text with Option even
    /// when Option is configured as Meta, so in those cases the encoder derives the character
    /// from `key` and `shifted_key` instead.
    pub text: Option<String>,
    /// True when Control+Alt in `modifiers` is an artefact of the AltGr key (Windows) or the
    /// event came through a level-3 shift (Linux). With `text` present the text is sent and
    /// Control and Alt are not encoded (spec §7.4). Without text the flag has no effect.
    pub alt_gr: bool,
    /// Which Alt/Option key is held, for [`OptionAsMeta`](crate::OptionAsMeta).
    pub alt_side: AltSide,
    /// The character this key produces with Shift in the active layout (`@` for `2` on a US
    /// layout). Used for Control and Alt combinations, modifyOtherKeys codes, and the kitty
    /// protocol's alternate keys. When absent, letters are upper-cased and other keys are left
    /// unchanged.
    pub shifted_key: Option<char>,
    /// The character of the same physical key in the standard PC-101 US layout (kitty keyboard
    /// protocol, "Key codes": the base layout key). Reported only when alternate keys are
    /// requested.
    pub base_layout_key: Option<char>,
    /// The Win32 key record, when the event comes from the Windows GUI.
    pub win32: Option<Win32Key>,
}

impl KeyEvent {
    /// A press of `key` with no modifiers, no text, and no platform data.
    pub fn new(key: Key) -> Self {
        Self {
            key,
            kind: KeyEventKind::Press,
            modifiers: Modifiers::NONE,
            text: None,
            alt_gr: false,
            alt_side: AltSide::Unknown,
            shifted_key: None,
            base_layout_key: None,
            win32: None,
        }
    }

    /// Replaces the modifier state.
    #[must_use]
    pub fn with_modifiers(mut self, modifiers: Modifiers) -> Self {
        self.modifiers = modifiers;
        self
    }

    /// Sets the text the layout produced.
    #[must_use]
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }

    /// Sets press, repeat, or release.
    #[must_use]
    pub fn with_kind(mut self, kind: KeyEventKind) -> Self {
        self.kind = kind;
        self
    }

    /// Attaches the Win32 key record.
    #[must_use]
    pub fn with_win32(mut self, win32: Win32Key) -> Self {
        self.win32 = Some(win32);
        self
    }
}

/// A mouse button (xterm ctlseqs, "Mouse Tracking": "Normal tracking mode", "Wheel mice",
/// "Other buttons").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    /// Button 1.
    Left,
    /// Button 2.
    Middle,
    /// Button 3.
    Right,
    /// Wheel away from the user (button 4).
    WheelUp,
    /// Wheel towards the user (button 5).
    WheelDown,
    /// Wheel tilted left (button 6).
    WheelLeft,
    /// Wheel tilted right (button 7).
    WheelRight,
    /// The "back" side button (button 8).
    Back,
    /// The "forward" side button (button 9).
    Forward,
}

impl MouseButton {
    /// The button code before modifiers and the motion flag.
    pub(crate) const fn code(self) -> u32 {
        match self {
            Self::Left => 0,
            Self::Middle => 1,
            Self::Right => 2,
            Self::WheelUp => 64,
            Self::WheelDown => 65,
            Self::WheelLeft => 66,
            Self::WheelRight => 67,
            Self::Back => 128,
            Self::Forward => 129,
        }
    }

    /// True for the four wheel directions, which have no release and no drag.
    pub(crate) const fn is_wheel(self) -> bool {
        matches!(self, Self::WheelUp | Self::WheelDown | Self::WheelLeft | Self::WheelRight)
    }
}

/// What the mouse did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseEventKind {
    /// A button went down, or the wheel moved one step.
    Press,
    /// A button went up.
    Release,
    /// The pointer entered another cell. The caller reports motion once per cell change; the
    /// encoder keeps no state.
    Motion,
}

/// One mouse event in cell coordinates (spec §5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MouseEvent {
    /// Press, release, or motion.
    pub kind: MouseEventKind,
    /// The button pressed or released, or the button held during motion. `None` is motion with
    /// no button held; a press or release without a button encodes to nothing.
    pub button: Option<MouseButton>,
    /// Zero-based column of the cell under the pointer.
    pub column: u16,
    /// Zero-based row of the cell under the pointer.
    pub row: u16,
    /// Modifiers held. Shift, Alt, and Control are reported; Super and locks are not.
    pub modifiers: Modifiers,
}
