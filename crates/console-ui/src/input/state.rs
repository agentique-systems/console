//! The input state machine: which path sends a key's text, composition, paste, mouse
//! tracking, and focus reports (spec §7.4, §5.7, §13.2 "Paste").
//!
//! [`InputState`] has no window and performs no I/O: every method takes an event and appends
//! the bytes for the session to a buffer. [`TerminalInput`](super::TerminalInput) feeds it
//! from GPUI; the tests feed it directly, for all three hosts.

use std::ops::Range;

use console_input::{
    KeyEvent, KeyEventKind, MouseEventKind, MouseMode, OptionAsMeta, TerminalModes, encode_focus,
    encode_key, encode_mouse, encode_paste, kitty_flags, paste_needs_confirmation,
};
use gpui::{KeyDownEvent, KeyUpEvent, Keystroke, ModifiersChangedEvent, ScrollDelta};

use super::host::{HostOs, is_control, is_printable};
use super::keys::{
    InputOptions, is_alt_gr, key_event_from_gpui, key_event_reusing, modifier_key_events,
};
use super::mouse::{
    ClaimedButtons, PointerAt, WheelRemainder, button_from_gpui, mouse_event_from_gpui,
};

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
    /// The buttons whose press was given to the application: their drag and release are too.
    claimed: ClaimedButtons,
    /// Another button went down or up while a button was claimed. Until no claim is left, a
    /// move that names no button proves nothing on Windows and Linux.
    buttons_overlapped: bool,
    /// The buttons pressed while a button was claimed: their release completes a click
    /// during the claim.
    pressed_during_claim: ClaimedButtons,
    /// The cell of the last mouse report, for one motion report per cell.
    last_cell: Option<(u16, u16)>,
    /// The size of the grid now, in cells, when the owner said ([`Self::set_grid_cells`]):
    /// a report at [`Self::last_cell`] is clamped to it. `(0, 0)`: no grid.
    grid_cells: Option<(u16, u16)>,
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
            claimed: ClaimedButtons::default(),
            buttons_overlapped: false,
            pressed_during_claim: ClaimedButtons::default(),
            last_cell: None,
            grid_cells: None,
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
    ///
    /// A mouse button that is claimed stays claimed when the mouse mode changes: its drag and
    /// release are encoded with the new modes (nothing is written when the mode is off) and
    /// still kept from the owner, who never saw the press.
    pub fn set_modes(&mut self, modes: TerminalModes) {
        self.modes = TerminalModes { option_as_meta: self.options.option_as_meta, ..modes };
        if modes.mouse == MouseMode::Off {
            self.wheel.reset();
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
    /// 1. While a composition is active the key belongs to the input method. The exception is
    ///    a key the input method evidently did not take ([`HostOs::ends_composition`]: Escape,
    ///    or a chord with a modifier that types nothing): it discards the composition, which
    ///    would otherwise swallow every key until the next commit. Escape does nothing more;
    ///    a chord is then handled as below.
    /// 2. A dead key (Windows) and the key that completes it go to the layout.
    /// 3. A key whose bytes would be exactly the text the platform is about to deliver is left
    ///    to the text path, so that dead keys and input methods see every plain character.
    /// 4. Text made by a character-producing modifier (AltGr, a composing Option) that the
    ///    keyboard protocol cannot carry (kitty report-all-keys without associated text) is
    ///    left to the text path as well: the report would name the base key only.
    /// 5. Everything else is encoded here.
    pub fn key_down(&mut self, event: &KeyDownEvent, out: &mut Vec<u8>) -> Disposition {
        let keystroke = &event.keystroke;
        if self.composition.is_some() {
            let stale = self.host.ends_composition(keystroke);
            if stale {
                // The input method did not take this key, so it is not composing any more.
                self.composition = None;
            }
            if !stale || keystroke.key == "escape" {
                self.remember_text_routed(keystroke);
                return Disposition::Unhandled;
            }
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
        let composing_option = key.modifiers.alt && self.option_composes();
        let text_from_a_modifier = key.text.is_some() && (key.alt_gr || composing_option);
        if delivers && text_from_a_modifier && text_cannot_travel {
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

    /// True when Alt (Option) held with a character key composes a character instead of
    /// acting as Meta: the user's Option-as-Meta setting names no Option key. GPUI does not
    /// report which Option key is held, so a setting that names one side makes both Meta, as
    /// in the encoder.
    fn option_composes(&self) -> bool {
        self.modes.option_as_meta == OptionAsMeta::None
    }

    /// True when a press of `keystroke` **types text**: the platform reports printable text
    /// for it, and what is held with it is at most Shift or a character-producing modifier
    /// (spec §7.4). False for a chord and for a key that types nothing.
    ///
    /// * AltGr on Windows (Control and Alt with a produced character, unless
    ///   [`InputOptions::altgr_is_text`] is off) types: `AltGr+Q` is `@` on a German layout.
    /// * Alt or Option types when the Option-as-Meta setting names no Option key
    ///   (`Option+B` is `∫` on macOS); otherwise it is Meta, and the key is a chord.
    /// * Control, the platform key (Windows, Command, Super) and Fn make a chord, whatever
    ///   text the platform reports for it.
    ///
    /// It asks about the user's intent, not about the encoding: under a keyboard mode that
    /// reports every key as an escape sequence, `a` still types text. An owner uses it to
    /// tell typing from commands for keys that arrive outside the terminal (a key pressed
    /// on a block header). Space, Enter and Tab are the owner's to judge: Space is text
    /// here, Enter and Tab are not (their text is a control character).
    #[must_use]
    pub fn types_text(&self, keystroke: &Keystroke) -> bool {
        let text = keystroke.key_char.as_deref();
        let held = &keystroke.modifiers;
        if !is_printable(text) || held.platform || held.function {
            return false;
        }
        if is_alt_gr(held, text, self.host, &self.options) {
            return true;
        }
        !held.control && (!held.alt || self.option_composes())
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
        push_text(text, out);
    }

    /// The platform unmarked the text (`InputHandler::unmark_text`). Returns true when there
    /// was a composition.
    ///
    /// * macOS: AppKit's contract for `unmarkText` is that the marked text is accepted as if
    ///   it had been inserted. The preedit string is committed and sent.
    /// * Linux: `gpui_linux` unmarks when an XIM composition is reset by a mouse press
    ///   (`x11/client.rs:1243-1247`). Nothing was confirmed: the preedit string is discarded.
    /// * Windows never calls it (`gpui/src/platform.rs:2137`); it is discarded there too.
    pub fn unmark_composition(&mut self, out: &mut Vec<u8>) -> bool {
        let Some(composition) = self.composition.take() else {
            return false;
        };
        if self.host == HostOs::MacOs {
            push_text(&composition.text, out);
        }
        true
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

    /// The composition ended without a commit (an emptied preedit, loss of focus, a key the
    /// input method did not take). The preedit string is discarded.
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
    /// the last call: one report per change. Losing the focus discards the composition and the
    /// pending dead key, and releases every claimed mouse button: the application is sent the
    /// release (at the cell of its last mouse report, if the mouse mode reports releases)
    /// before the focus report. xterm sends no such release; here the release would otherwise
    /// never be sent, because the button goes up where this terminal no longer listens, and
    /// the application would keep a button pressed. Returns true when the state changed.
    pub fn focus_changed(&mut self, focused: bool, out: &mut Vec<u8>) -> bool {
        if self.focused == focused {
            return false;
        }
        self.focused = focused;
        if !focused {
            self.composition = None;
            self.dead_key_pending = false;
            self.text_routed = [None; TEXT_ROUTED_SLOTS];
            // The release of a held button will not arrive here: the application gets it now.
            let (cell, modifiers) = (self.last_cell_in_grid(), self.held);
            for button in self.claimed.iter() {
                self.release_claimed(button, cell, &modifiers, out);
            }
            self.forget_overlap_without_claims();
            self.last_cell = None;
            self.wheel.reset();
        }
        encode_focus(focused, &self.modes, out);
        true
    }

    // ---- mouse -----------------------------------------------------------------------------
    //
    // A press and its release belong to the same side. The application is given a press when
    // a mouse mode is set, Shift is not held, and the pointer is over a cell; that *claims*
    // the button. A claimed button's drag and release go to the application, wherever the
    // pointer is and whatever Shift or the mouse mode do meanwhile (the encoder decides, with
    // the modes then in effect, whether anything is written), and the owner sees none of it.
    // A button that is not claimed is the owner's from press to release: nothing of it is
    // reported, also when a mouse mode is set or Shift is released in the middle of the drag.
    //
    // A claim ends with the button's release, or with the loss of focus, which reports the
    // release to the application first. Two rules end a claim whose release never reached
    // this window, so that a claimed button is not left pressed:
    //
    // 1. A pointer move that names no button releases the claimed buttons the host names in
    //    moves (`HostOs::names_in_moves`). It applies while the claimed button was the only
    //    button in play since its press, and on hosts whose moves stay truthful after several
    //    buttons were held together (`HostOs::tracks_buttons_held_together`: macOS). After
    //    another button went down or up during the claim, Windows and Linux moves can name no
    //    button although one is still held; believing them would release it early and give
    //    its real release to the owner.
    // 2. A claimed button the host never names in moves (Linux: the side buttons) is released
    //    when another button is pressed and released during its claim. Nothing else could end
    //    such a claim, and every move would stay the application's drag. The price: clicking
    //    another button while really holding a side button ends the side button's claim early.

    /// True when a mouse press over the grid is given to the application instead of the owner
    /// (selection, scrollback): a mouse mode is set and Shift is not held (spec §5.7).
    #[must_use]
    pub fn reports_mouse(&self, modifiers: &gpui::Modifiers) -> bool {
        self.modes.mouse != MouseMode::Off && !modifiers.shift
    }

    /// A mouse button went down. Over a cell, with a mouse mode set and without Shift, the
    /// press is the application's and the button is claimed; otherwise it is the owner's.
    pub fn mouse_down(
        &mut self,
        button: gpui::MouseButton,
        at: &PointerAt,
        out: &mut Vec<u8>,
    ) -> Disposition {
        if !self.claimed.is_empty() {
            // A second button during a claim, whoever gets it.
            self.buttons_overlapped = true;
            self.pressed_during_claim.insert(button_from_gpui(button));
        }
        if !at.hovered || !self.reports_mouse(&at.modifiers) {
            return Disposition::Unhandled;
        }
        let Some(cell) = at.grid.cell_at(at.position) else {
            return Disposition::Unhandled;
        };
        let event = mouse_event_from_gpui(MouseEventKind::Press, Some(button), cell, &at.modifiers);
        encode_mouse(&event, &self.modes, out);
        // Claimed also when this mode does not report the button (X10 and a side button): its
        // release must not reach the owner as half a click.
        self.claimed.insert(button_from_gpui(button));
        self.last_cell = Some(cell);
        Disposition::Handled
    }

    /// A mouse button went up. The release of a claimed button is the application's, with the
    /// cell nearest to the pointer; the release of any other button is the owner's and is
    /// never reported.
    ///
    /// A grid without cells has no nearest cell. The release is then reported at the cell of
    /// the last report, clamped to the grid the owner last described
    /// ([`Self::set_grid_cells`]); when that grid has no cells either (the owner took it out
    /// of the element: the screen went away under a held button), nothing is reported.
    ///
    /// When this release completes a click that began during a claim, the claimed buttons this
    /// host never names in move events are released to the application as well (rule 2 above).
    /// Those bytes can accompany an event that is otherwise the owner's.
    pub fn mouse_up(
        &mut self,
        button: gpui::MouseButton,
        at: &PointerAt,
        out: &mut Vec<u8>,
    ) -> Disposition {
        let button_id = button_from_gpui(button);
        let cell = at.grid.nearest_cell(at.position).or_else(|| self.last_cell_in_grid());
        let was_claimed = self.claimed.remove(button_id);
        let clicked_during_claim = self.pressed_during_claim.remove(button_id);
        if was_claimed && let Some(cell) = cell {
            let event =
                mouse_event_from_gpui(MouseEventKind::Release, Some(button), cell, &at.modifiers);
            encode_mouse(&event, &self.modes, out);
            self.last_cell = Some(cell);
        }
        if !self.claimed.is_empty() {
            // A button went up while a claimed one is held.
            self.buttons_overlapped = true;
            if clicked_during_claim {
                let host = self.host;
                for unseen in self.claimed.iter().filter(|b| !host.names_in_moves(*b)) {
                    self.release_claimed(unseen, cell, &at.modifiers, out);
                }
            }
        }
        self.forget_overlap_without_claims();
        if was_claimed { Disposition::Handled } else { Disposition::Unhandled }
    }

    /// The pointer moved; `pressed_button` is `MouseMoveEvent::pressed_button`.
    ///
    /// * A claimed button is held: the application's drag. One report per cell entered, with
    ///   the first claimed button, followed outside the grid at its nearest cell.
    /// * Another button is held: the owner's drag. Nothing is reported, in any mouse mode.
    /// * No button is held: motion over the grid is the application's when a mouse mode is
    ///   set and Shift is not held, once per cell.
    ///
    /// A move that names no button first releases the claimed buttons whose release was lost,
    /// where the host's moves can be believed (rule 1 above).
    pub fn mouse_move(
        &mut self,
        pressed_button: Option<gpui::MouseButton>,
        at: &PointerAt,
        out: &mut Vec<u8>,
    ) -> Disposition {
        let mut concluded_a_claim = false;
        let host = self.host;
        let believable = host.tracks_buttons_held_together() || !self.buttons_overlapped;
        if pressed_button.is_none() && believable {
            let cell = at.grid.nearest_cell(at.position).or_else(|| self.last_cell_in_grid());
            for button in self.claimed.iter().filter(|b| host.names_in_moves(*b)) {
                self.release_claimed(button, cell, &at.modifiers, out);
                concluded_a_claim = true;
            }
            self.forget_overlap_without_claims();
        }

        let dragging = !self.claimed.is_empty();
        let ours = dragging
            || (pressed_button.is_none() && at.hovered && self.reports_mouse(&at.modifiers));
        let cell = match (ours, dragging) {
            (false, _) => None,
            (true, true) => at.grid.nearest_cell(at.position),
            (true, false) => at.grid.cell_at(at.position),
        };
        let Some(cell) = cell else {
            // A drag over a grid that has lost its cells keeps the cell of its last report,
            // for its release (see `mouse_up`).
            if !dragging {
                self.last_cell = None;
            }
            let claimed = dragging || concluded_a_claim;
            return if claimed { Disposition::Handled } else { Disposition::Unhandled };
        };
        if self.last_cell != Some(cell) {
            self.last_cell = Some(cell);
            let mut event =
                mouse_event_from_gpui(MouseEventKind::Motion, None, cell, &at.modifiers);
            event.button = self.claimed.iter().next();
            encode_mouse(&event, &self.modes, out);
        }
        Disposition::Handled
    }

    /// Tells the state the size of the grid now, in cells (spec §5.7); `0` in either
    /// direction: there is no grid. A report that has no pointer position of its own (a
    /// release after the grid lost its cells, the releases on a focus loss) is made at the
    /// cell of the last report, clamped to this size, and not at all without a grid. Until
    /// this is called the cell of the last report is used as it is.
    pub fn set_grid_cells(&mut self, cols: u16, rows: u16) {
        self.grid_cells = Some((cols, rows));
    }

    /// The cell of the last report inside the grid the owner last described: clamped to it,
    /// or `None` when that grid has no cells.
    fn last_cell_in_grid(&self) -> Option<(u16, u16)> {
        let (col, row) = self.last_cell?;
        match self.grid_cells {
            None => Some((col, row)),
            Some((0, _) | (_, 0)) => None,
            Some((cols, rows)) => Some((col.min(cols - 1), row.min(rows - 1))),
        }
    }

    /// With no claim left, what happened during the last one no longer matters.
    fn forget_overlap_without_claims(&mut self) {
        if self.claimed.is_empty() {
            self.buttons_overlapped = false;
            self.pressed_during_claim = ClaimedButtons::default();
        }
    }

    /// The wheel turned or a touchpad scrolled. One wheel report per whole line.
    ///
    /// Unless Shift is held, every wheel step over the grid is offered to the encoder, also
    /// when no mouse mode is set: what the wheel does then (nothing today, cursor keys once the
    /// encoder knows alternate scroll) is the encoder's decision. The event is claimed when a
    /// mouse mode is set or the encoder wrote something; otherwise scrolling is the owner's.
    pub fn scroll(&mut self, delta: ScrollDelta, at: &PointerAt, out: &mut Vec<u8>) -> Disposition {
        let cell = at.grid.cell_at(at.position).filter(|_| at.hovered && !at.modifiers.shift);
        let Some(cell) = cell else {
            self.wheel.reset();
            return Disposition::Unhandled;
        };
        let mut wrote = false;
        for (button, count) in self.wheel.add(delta, at.grid.cell) {
            let mut event = mouse_event_from_gpui(MouseEventKind::Press, None, cell, &at.modifiers);
            event.button = Some(button);
            for _ in 0..count {
                wrote |= encode_mouse(&event, &self.modes, out);
            }
        }
        if wrote || self.reports_mouse(&at.modifiers) {
            Disposition::Handled
        } else {
            Disposition::Unhandled
        }
    }

    /// Ends the claim on `button` and gives the application its release at `cell`, if the
    /// mouse mode in effect reports releases.
    fn release_claimed(
        &mut self,
        button: console_input::MouseButton,
        cell: Option<(u16, u16)>,
        modifiers: &gpui::Modifiers,
        out: &mut Vec<u8>,
    ) {
        self.claimed.remove(button);
        if let Some(cell) = cell {
            let mut event = mouse_event_from_gpui(MouseEventKind::Release, None, cell, modifiers);
            event.button = Some(button);
            encode_mouse(&event, &self.modes, out);
        }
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

/// Appends `text` as UTF-8 without its control characters.
fn push_text(text: &str, out: &mut Vec<u8>) {
    let mut utf8 = [0u8; 4];
    for c in text.chars().filter(|c| !is_control(*c)) {
        out.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
    }
}

/// FNV-1a of the key name: identifies a key between its press and its release without keeping
/// the string.
fn key_hash(keystroke: &Keystroke) -> u64 {
    keystroke.key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    })
}
