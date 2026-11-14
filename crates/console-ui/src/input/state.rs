//! The input state machine: which path sends a key's text, composition, paste, mouse
//! tracking, and focus reports (spec §7.4, §5.7, §13.2 "Paste").
//!
//! [`InputState`] has no window and performs no I/O: every method takes an event and appends
//! the bytes for the session to a buffer. [`TerminalInput`](super::TerminalInput) feeds it
//! from GPUI; the tests feed it directly, for all three hosts.

use std::ops::Range;

use console_input::{
    KeyEvent, KeyEventKind, MouseEventKind, MouseMode, TerminalModes, encode_focus, encode_key,
    encode_mouse, encode_paste, kitty_flags, paste_needs_confirmation,
};
use gpui::{
    KeyDownEvent, KeyUpEvent, Keystroke, ModifiersChangedEvent, Pixels, Point, ScrollDelta,
};

use super::host::{HostOs, is_control};
use super::keys::{InputOptions, key_event_from_gpui, key_event_reusing, modifier_key_events};
use super::mouse::{GridGeometry, WheelRemainder, button_from_gpui, mouse_event_from_gpui};

/// Text an input method is composing: shown at the cursor, never sent (spec §7.4).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Composition {
    /// The preedit string.
    pub text: String,
    /// The input method's caret or selection inside [`Composition::text`], in UTF-16 code
    /// units, when it reports one.
    pub cursor: Option<Range<usize>>,
}

/// Whether the listener that received a key or mouse event must stop its propagation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// The event belongs to the terminal: stop propagation. For a key press this is also what
    /// keeps the platform from delivering the key's text a second time.
    Handled,
    /// Leave the event alone, so that the platform's text input, the input method, or the
    /// owner's own handlers see it.
    Unhandled,
}

/// Why a paste needs the user's confirmation (spec §7.4, §13.2 "Paste").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PasteRisk {
    /// The text has a line break and the session has not set bracketed paste (mode 2004), so
    /// a shell would run every line as it arrives.
    MultiLine,
}

/// What a paste did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteOutcome {
    /// The bytes were appended.
    Sent,
    /// Nothing was appended: ask the user first, then paste again with `confirmed`.
    NeedsConfirmation(PasteRisk),
    /// The text was empty: nothing to do.
    Empty,
    /// The text was not empty, but sanitisation left nothing to send.
    NothingLeft,
}

/// How many key presses left to the text path are remembered, to drop their releases.
const TEXT_ROUTED_SLOTS: usize = 4;

/// The pure state of one terminal's input path (spec §7.4).
///
/// See the [module documentation](super) for the one-source-of-text rule that
/// [`InputState::key_down`] and [`InputState::commit_text`] implement together.
#[derive(Debug, Clone)]
pub struct InputState {
    host: HostOs,
    options: InputOptions,
    modes: TerminalModes,
    /// Caps Lock, from the last modifier change.
    caps_lock: bool,
    /// The modifier state of the last modifier change.
    held: gpui::Modifiers,
    composition: Option<Composition>,
    /// Windows: a dead key went to the layout and the next character key completes it.
    dead_key_pending: bool,
    /// Key presses that were left to the text path, as hashes of the key name. A release of
    /// such a key is not reported: the application never saw the press.
    text_routed: [Option<u64>; TEXT_ROUTED_SLOTS],
    /// The `String` that the next key event's text is written into, so that a typed key
    /// allocates nothing (spec §2.4).
    text_buffer: String,
    focused: bool,
    /// The button whose press was reported: its drag and release are reported too.
    pressed: Option<console_input::MouseButton>,
    /// The cell of the last mouse report, for one motion report per cell.
    last_cell: Option<(u16, u16)>,
    wheel: WheelRemainder,
}

impl InputState {
    /// A state for `host` with `options`, no modes set, not focused.
    #[must_use]
    pub fn new(host: HostOs, options: InputOptions) -> Self {
        let mut state = Self {
            host,
            options,
            modes: TerminalModes::default(),
            caps_lock: false,
            held: gpui::Modifiers::default(),
            composition: None,
            dead_key_pending: false,
            text_routed: [None; TEXT_ROUTED_SLOTS],
            text_buffer: String::new(),
            focused: false,
            pressed: None,
            last_cell: None,
            wheel: WheelRemainder::default(),
        };
        state.set_modes(TerminalModes::default());
        state
    }

    /// The host whose rules apply.
    #[must_use]
    pub fn host(&self) -> HostOs {
        self.host
    }

    /// The user settings.
    #[must_use]
    pub fn options(&self) -> &InputOptions {
        &self.options
    }

    /// Replaces the user settings.
    pub fn set_options(&mut self, options: InputOptions) {
        self.options = options;
        self.modes.option_as_meta = options.option_as_meta;
    }

    /// The modes the encoders are given: the session's modes with the user's Option-as-Meta
    /// setting.
    #[must_use]
    pub fn modes(&self) -> &TerminalModes {
        &self.modes
    }

    /// Sets the session's current terminal modes (spec §5.7). `option_as_meta` is a user
    /// setting, not a terminal mode, and is taken from [`InputOptions`] instead.
    pub fn set_modes(&mut self, modes: TerminalModes) {
        self.modes = TerminalModes { option_as_meta: self.options.option_as_meta, ..modes };
        if modes.mouse == MouseMode::Off {
            self.reset_mouse();
        }
    }

    /// The text being composed, for the owner to draw at the cursor. It is never sent.
    #[must_use]
    pub fn composition(&self) -> Option<&Composition> {
        self.composition.as_ref()
    }

    /// True while the terminal has the keyboard focus, as last reported.
    #[must_use]
    pub fn is_focused(&self) -> bool {
        self.focused
    }

    // ---- keys ------------------------------------------------------------------------------

    /// A key went down or repeats (spec §7.4 routing step 4).
    ///
    /// Appends the key's bytes and returns [`Disposition::Handled`], or appends nothing and
    /// returns [`Disposition::Unhandled`]. The decision is the one-source-of-text rule:
    ///
    /// 1. While a composition is active the key belongs to the input method.
    /// 2. A dead key (Windows) and the key that completes it go to the layout.
    /// 3. A key whose bytes would be exactly the text the platform is about to deliver is left
    ///    to the text path, so that dead keys and input methods see every plain character.
    /// 4. AltGr text that the keyboard protocol cannot carry (kitty report-all-keys without
    ///    associated text) is left to the text path as well.
    /// 5. Everything else is encoded here.
    pub fn key_down(&mut self, event: &KeyDownEvent, out: &mut Vec<u8>) -> Disposition {
        let keystroke = &event.keystroke;
        if self.composition.is_some() {
            self.remember_text_routed(keystroke);
            return Disposition::Unhandled;
        }
        let delivers = self.host.delivers_text(keystroke);
        if self.host.is_dead_key(event) {
            self.dead_key_pending = true;
            self.remember_text_routed(keystroke);
            return Disposition::Unhandled;
        }
        if self.dead_key_pending && delivers {
            self.dead_key_pending = false;
            self.remember_text_routed(keystroke);
            return Disposition::Unhandled;
        }

        let kind = if event.is_held { KeyEventKind::Repeat } else { KeyEventKind::Press };
        let translated =
            key_event_reusing(keystroke, kind, self.host, &self.options, &mut self.text_buffer);
        let Some(mut key) = translated else {
            return Disposition::Unhandled;
        };
        key.modifiers.caps_lock = self.caps_lock;
        let disposition = self.encode_or_leave_to_text(&key, keystroke, delivers, out);
        // The event's text goes back to the buffer it was taken from.
        if let Some(text) = key.text.take() {
            self.text_buffer = text;
        }
        disposition
    }

    /// Steps 3 to 5 of [`InputState::key_down`].
    fn encode_or_leave_to_text(
        &mut self,
        key: &KeyEvent,
        keystroke: &Keystroke,
        delivers: bool,
        out: &mut Vec<u8>,
    ) -> Disposition {
        let flags = self.modes.kitty_flags;
        let text_cannot_travel =
            flags & kitty_flags::REPORT_ALL_KEYS != 0 && flags & kitty_flags::REPORT_TEXT == 0;
        if delivers && key.alt_gr && text_cannot_travel {
            self.remember_text_routed(keystroke);
            return Disposition::Unhandled;
        }

        let start = out.len();
        if !encode_key(key, &self.modes, out) {
            return Disposition::Unhandled;
        }
        let same_as_text =
            keystroke.key_char.as_deref().is_some_and(|text| out[start..] == *text.as_bytes());
        if delivers && same_as_text {
            out.truncate(start);
            self.remember_text_routed(keystroke);
            return Disposition::Unhandled;
        }
        self.forget_text_routed(keystroke);
        Disposition::Handled
    }

    /// A key went up. Reported only where the keyboard mode reports releases, and never for a
    /// key whose press was left to the text path or to the input method.
    pub fn key_up(&mut self, event: &KeyUpEvent, out: &mut Vec<u8>) -> Disposition {
        let keystroke = &event.keystroke;
        if self.forget_text_routed(keystroke) || self.composition.is_some() {
            return Disposition::Unhandled;
        }
        let Some(mut key) =
            key_event_from_gpui(keystroke, KeyEventKind::Release, self.host, &self.options)
        else {
            return Disposition::Unhandled;
        };
        key.modifiers.caps_lock = self.caps_lock;
        if encode_key(&key, &self.modes, out) {
            Disposition::Handled
        } else {
            Disposition::Unhandled
        }
    }

    /// The modifier or Caps Lock state changed. Appends the modifier-key reports of the kitty
    /// protocol's report-all-keys mode, if any. The event is never claimed: owners may watch
    /// modifiers too.
    pub fn modifiers_changed(&mut self, event: &ModifiersChangedEvent, out: &mut Vec<u8>) {
        let before = std::mem::replace(&mut self.held, event.modifiers);
        self.caps_lock = event.capslock.on;
        if self.composition.is_some() {
            return;
        }
        for mut key in modifier_key_events(&before, &event.modifiers) {
            key.modifiers.caps_lock = self.caps_lock;
            encode_key(&key, &self.modes, out);
        }
    }

    /// Takes over the modifier and Caps Lock state without reporting anything: modifier
    /// changes are only delivered to the focused element, so the state is read from the window
    /// when the terminal gains the focus.
    pub fn set_modifier_state(&mut self, modifiers: gpui::Modifiers, caps_lock: bool) {
        self.held = modifiers;
        self.caps_lock = caps_lock;
    }

    // ---- text and composition --------------------------------------------------------------

    /// The platform committed `text`: a typed character, the result of a dead-key sequence, or
    /// an input method's commit (`InputHandler::replace_text_in_range`).
    ///
    /// Ends the composition and appends the text as UTF-8 with every control character
    /// removed. It is not a paste: there are no bracketed-paste markers and no confirmation.
    /// An empty `text` is how Windows and Linux report a deleted composition: nothing is sent.
    pub fn commit_text(&mut self, text: &str, out: &mut Vec<u8>) {
        self.composition = None;
        let mut utf8 = [0u8; 4];
        for c in text.chars().filter(|c| !is_control(*c)) {
            out.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
        }
    }

    /// The input method shows `text` as its preedit string
    /// (`InputHandler::replace_and_mark_text_in_range`). An empty `text` ends the composition.
    /// Returns true when the composition changed and the owner must redraw. Nothing is sent.
    pub fn set_composition(&mut self, text: &str, cursor: Option<Range<usize>>) -> bool {
        if text.is_empty() {
            return self.cancel_composition();
        }
        match &mut self.composition {
            Some(current) if current.text == text && current.cursor == cursor => false,
            Some(current) => {
                current.text.clear();
                current.text.push_str(text);
                current.cursor = cursor;
                true
            }
            None => {
                self.composition = Some(Composition { text: text.to_owned(), cursor });
                true
            }
        }
    }

    /// The composition ended without a commit (`InputHandler::unmark_text`, an emptied preedit,
    /// loss of focus). The preedit string is discarded: only committed text is ever sent.
    /// Returns true when there was a composition.
    pub fn cancel_composition(&mut self) -> bool {
        self.composition.take().is_some()
    }

    // ---- paste -----------------------------------------------------------------------------

    /// Pastes `text` (spec §7.4, §13.2 "Paste"): sanitised, newlines as CR, wrapped in
    /// bracketed-paste markers when mode 2004 is set.
    ///
    /// Unless `confirmed`, a paste that [`paste_needs_confirmation`] flags appends nothing and
    /// asks for confirmation, when [`InputOptions::confirm_multiline_paste`] is on.
    pub fn paste(&mut self, text: &str, confirmed: bool, out: &mut Vec<u8>) -> PasteOutcome {
        if text.is_empty() {
            return PasteOutcome::Empty;
        }
        if !confirmed
            && self.options.confirm_multiline_paste
            && paste_needs_confirmation(text, &self.modes)
        {
            return PasteOutcome::NeedsConfirmation(PasteRisk::MultiLine);
        }
        let start = out.len();
        encode_paste(text, &self.modes, &self.options.paste, out);
        if out.len() == start { PasteOutcome::NothingLeft } else { PasteOutcome::Sent }
    }

    // ---- focus -----------------------------------------------------------------------------

    /// The terminal gained or lost the keyboard focus (spec §5.7 focus events).
    ///
    /// Appends `CSI I` or `CSI O` when mode 1004 is set, and only when `focused` differs from
    /// the last call: one report per change. Losing the focus discards the composition, the
    /// pending dead key, and the mouse capture. Returns true when the state changed.
    pub fn focus_changed(&mut self, focused: bool, out: &mut Vec<u8>) -> bool {
        if self.focused == focused {
            return false;
        }
        self.focused = focused;
        if !focused {
            self.composition = None;
            self.dead_key_pending = false;
            self.text_routed = [None; TEXT_ROUTED_SLOTS];
            self.reset_mouse();
        }
        encode_focus(focused, &self.modes, out);
        true
    }

    // ---- mouse -----------------------------------------------------------------------------

    /// True when mouse events over the grid go to the application instead of the owner
    /// (selection, scrollback): a mouse mode is set and Shift is not held (spec §5.7).
    #[must_use]
    pub fn reports_mouse(&self, modifiers: &gpui::Modifiers) -> bool {
        self.modes.mouse != MouseMode::Off && !modifiers.shift
    }

    /// A mouse button went down. `hovered` says whether the pointer is over the grid element
    /// and nothing covers it.
    pub fn mouse_down(
        &mut self,
        button: gpui::MouseButton,
        position: Point<Pixels>,
        modifiers: &gpui::Modifiers,
        hovered: bool,
        grid: &GridGeometry,
        out: &mut Vec<u8>,
    ) -> Disposition {
        if !hovered || !self.reports_mouse(modifiers) {
            return Disposition::Unhandled;
        }
        let Some(cell) = grid.cell_at(position) else {
            return Disposition::Unhandled;
        };
        let event = mouse_event_from_gpui(MouseEventKind::Press, Some(button), cell, modifiers);
        if encode_mouse(&event, &self.modes, out) {
            self.pressed = event.button;
        }
        self.last_cell = Some(cell);
        Disposition::Handled
    }

    /// A mouse button went up. The release of a reported press is reported wherever the
    /// pointer is, with the nearest cell, and whatever Shift does now.
    pub fn mouse_up(
        &mut self,
        button: gpui::MouseButton,
        position: Point<Pixels>,
        modifiers: &gpui::Modifiers,
        hovered: bool,
        grid: &GridGeometry,
        out: &mut Vec<u8>,
    ) -> Disposition {
        let captured = self.pressed == Some(button_from_gpui(button));
        if captured {
            self.pressed = None;
        } else if !hovered || !self.reports_mouse(modifiers) {
            return Disposition::Unhandled;
        }
        let cell = if captured { grid.nearest_cell(position) } else { grid.cell_at(position) };
        let Some(cell) = cell else {
            return if captured { Disposition::Handled } else { Disposition::Unhandled };
        };
        let event = mouse_event_from_gpui(MouseEventKind::Release, Some(button), cell, modifiers);
        encode_mouse(&event, &self.modes, out);
        self.last_cell = Some(cell);
        Disposition::Handled
    }

    /// The pointer moved. One report per cell entered; the encoder decides whether the mode
    /// reports motion at all. While a reported button is held the pointer is followed outside
    /// the grid, clamped to its edge.
    pub fn mouse_move(
        &mut self,
        position: Point<Pixels>,
        modifiers: &gpui::Modifiers,
        hovered: bool,
        grid: &GridGeometry,
        out: &mut Vec<u8>,
    ) -> Disposition {
        let captured = self.pressed.is_some();
        if !captured && (!hovered || !self.reports_mouse(modifiers)) {
            self.last_cell = None;
            return Disposition::Unhandled;
        }
        let cell = if captured { grid.nearest_cell(position) } else { grid.cell_at(position) };
        let Some(cell) = cell else {
            self.last_cell = None;
            return if captured { Disposition::Handled } else { Disposition::Unhandled };
        };
        if self.last_cell != Some(cell) {
            self.last_cell = Some(cell);
            let mut event = mouse_event_from_gpui(MouseEventKind::Motion, None, cell, modifiers);
            event.button = self.pressed;
            encode_mouse(&event, &self.modes, out);
        }
        Disposition::Handled
    }

    /// The wheel turned or a touchpad scrolled. One wheel report per whole line.
    ///
    /// Unless Shift is held, every wheel step over the grid is offered to the encoder, also
    /// when no mouse mode is set: what the wheel does then (nothing today, cursor keys once the
    /// encoder knows alternate scroll) is the encoder's decision. The event is claimed when a
    /// mouse mode is set or the encoder wrote something; otherwise scrolling is the owner's.
    pub fn scroll(
        &mut self,
        delta: ScrollDelta,
        position: Point<Pixels>,
        modifiers: &gpui::Modifiers,
        hovered: bool,
        grid: &GridGeometry,
        out: &mut Vec<u8>,
    ) -> Disposition {
        let cell = grid.cell_at(position).filter(|_| hovered && !modifiers.shift);
        let Some(cell) = cell else {
            self.wheel.reset();
            return Disposition::Unhandled;
        };
        let mut wrote = false;
        for (button, count) in self.wheel.add(delta, grid.cell) {
            let mut event = mouse_event_from_gpui(MouseEventKind::Press, None, cell, modifiers);
            event.button = Some(button);
            for _ in 0..count {
                wrote |= encode_mouse(&event, &self.modes, out);
            }
        }
        if wrote || self.reports_mouse(modifiers) {
            Disposition::Handled
        } else {
            Disposition::Unhandled
        }
    }

    fn reset_mouse(&mut self) {
        self.pressed = None;
        self.last_cell = None;
        self.wheel.reset();
    }

    // ---- releases of keys the text path took -----------------------------------------------

    fn remember_text_routed(&mut self, keystroke: &Keystroke) {
        let hash = key_hash(keystroke);
        if self.text_routed.contains(&Some(hash)) {
            return;
        }
        // The oldest entry makes room: a release that never arrived must not pin a slot.
        self.text_routed.rotate_right(1);
        self.text_routed[0] = Some(hash);
    }

    /// Forgets `keystroke`; true when it was remembered.
    fn forget_text_routed(&mut self, keystroke: &Keystroke) -> bool {
        let hash = Some(key_hash(keystroke));
        match self.text_routed.iter_mut().find(|slot| **slot == hash) {
            Some(slot) => {
                *slot = None;
                true
            }
            None => false,
        }
    }
}

/// FNV-1a of the key name: identifies a key between its press and its release without keeping
/// the string.
fn key_hash(keystroke: &Keystroke) -> u64 {
    keystroke.key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    })
}
