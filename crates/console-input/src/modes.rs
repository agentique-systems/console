//! The session's terminal modes that affect input encoding (spec §5.7).

/// Kitty keyboard protocol progressive-enhancement flags (kitty keyboard protocol,
/// "Progressive enhancement").
pub mod kitty_flags {
    /// `0b1`: disambiguate escape codes.
    pub const DISAMBIGUATE: u8 = 0b1;
    /// `0b10`: report event types (repeat and release).
    pub const REPORT_EVENT_TYPES: u8 = 0b10;
    /// `0b100`: report alternate keys (shifted key and base-layout key).
    pub const REPORT_ALTERNATE_KEYS: u8 = 0b100;
    /// `0b1000`: report all keys as escape codes.
    pub const REPORT_ALL_KEYS: u8 = 0b1000;
    /// `0b10000`: report associated text. Defined only together with [`REPORT_ALL_KEYS`].
    pub const REPORT_TEXT: u8 = 0b1_0000;
    /// Every flag the protocol defines.
    pub const ALL: u8 = 0b1_1111;
}

/// Which mouse events the application asked for (xterm ctlseqs, "Mouse Tracking").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MouseMode {
    /// No mouse reporting.
    #[default]
    Off,
    /// DECSET 9, X10 compatibility: button presses only, no modifiers.
    X10,
    /// DECSET 1000, normal tracking: presses, releases, and the wheel.
    Normal,
    /// DECSET 1002, button-event tracking: also motion while a button is held.
    ButtonEvent,
    /// DECSET 1003, any-event tracking: also motion with no button held.
    AnyEvent,
}

/// The macOS setting that decides which Option key acts as Meta (spec §7.4 "macOS").
///
/// An Alt/Option key that acts as Meta sends an ESC prefix (or is reported as the Alt modifier);
/// one that does not lets the layout compose a character, and that character is sent instead.
/// Windows and Linux leave this at [`OptionAsMeta::Both`]: Alt is always Meta there, and AltGr
/// is handled by [`KeyEvent::alt_gr`](crate::KeyEvent::alt_gr).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OptionAsMeta {
    /// Neither Option key is Meta: both compose characters.
    None,
    /// Only the left Option key is Meta.
    Left,
    /// Only the right Option key is Meta.
    Right,
    /// Both keys are Meta. The value for Windows and Linux.
    #[default]
    Both,
}

/// The modes of one session that the input encoder follows (spec §5.7, §7.4).
///
/// The VT layer tracks these from the application's output; the caller passes the current
/// values with every event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TerminalModes {
    /// DECCKM (DECSET 1): application cursor keys.
    pub app_cursor: bool,
    /// DECKPAM: application keypad.
    pub app_keypad: bool,
    /// xterm `modifyOtherKeys` level: 0 is off, 1 and 2 as xterm defines them. Level 3 and
    /// above are treated as 2.
    pub modify_other_keys: u8,
    /// Kitty keyboard protocol flags, a combination of [`kitty_flags`]. Unknown bits are
    /// ignored.
    pub kitty_flags: u8,
    /// DECSET 9001: win32-input-mode, which ConPTY requests.
    pub win32_input: bool,
    /// DECSET 2004: bracketed paste.
    pub bracketed_paste: bool,
    /// The mouse tracking mode.
    pub mouse: MouseMode,
    /// DECSET 1006: SGR mouse coordinates.
    pub mouse_sgr: bool,
    /// DECSET 1004: focus events.
    pub focus_events: bool,
    /// Which Option key acts as Meta (a user setting, not a terminal mode; carried here so the
    /// encoder stays a pure function of the event and this struct).
    pub option_as_meta: OptionAsMeta,
}
