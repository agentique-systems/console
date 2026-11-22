//! Key capture for live cells (spec §3.5, §4.6, §5.5, §8.3, §8.4).
//!
//! While a run is live, its cell has the keyboard focus and everything the user does there goes
//! to the program as C-2.0 [`InputEvent`]s: keys with full information (key, action, modifiers
//! with side, AltGr, lock states, the text produced, the physical key), committed text, paste
//! parts, mouse reports in screen cells, and focus changes. **Clients never encode bytes**
//! (§5.5): the session host encodes every event with the terminal's modes of the moment.
//!
//! [`LiveInput`] is a GPUI entity. Its owner (the notebook's live cell) wraps the screen it
//! draws with [`LiveInput::element`], tells it the screen's geometry, cursor, and modes, and
//! forwards every [`LiveInputEvent::Input`] to the daemon in order.
//!
//! # Rules (Spike I)
//!
//! * One source of text: a key that types goes through the platform's text path and is sent
//!   with the text it produced (dead keys and AltGr applied); every other key is sent at once
//!   and its key-down is stopped. A dead key sends nothing: the character it composes comes
//!   with the next key. An input method's commit is one [`InputEvent::Text`]; its composition
//!   is drawn at the cursor and never sent.
//! * No release without a press; on losing the focus every held key and mouse button is
//!   released.
//! * Modifier sides, AltGr, and the physical key come from the platform (on Windows the
//!   patched `gpui_windows` key message and `GetKeyState`; no message hook).
//!
//! # Routing (§8.3)
//!
//! The capture listens in GPUI's bubble phase, after key bindings: the owner's app-reserved
//! bindings take their keys first. A binding that must yield to passthrough uses the context
//! predicate `LiveInput && !passthrough` ([`KEY_CONTEXT`], [`PASSTHROUGH_CONTEXT`]).
//!
//! * **Escape** is reserved for "return to the input editor": an Escape alone is held for
//!   [`ESCAPE_DOUBLE_PRESS`]; a second Escape within that time sends one Escape to the program,
//!   otherwise [`LiveInputEvent::ReturnToEditor`] is emitted. A key typed during the wait was
//!   meant for the editor: it ends the wait with `ReturnToEditor` and is not sent to the
//!   program. [`LiveInput::send_escape`] and [`LiveInput::send_next_key`] are the palette's
//!   "send Escape to program" and "send next key to program"; with
//!   [`LiveInput::set_passthrough`] Escape is the program's.
//! * Alt+F4 and Alt+Space stay the window's (close, window menu).
//! * Paste (Ctrl+Shift+V, Shift+Insert: the command *Paste into the program*, [`Paste`]) sends
//!   [`PastePart`]s of at most [`PASTE_PART_MAX_BYTES`]; text with a line break while the
//!   program has not turned on bracketed paste is first offered to the owner for confirmation
//!   (§12.2), going by the screen's `ScreenModes` ([`LiveInput::set_modes`]).
//! * The mouse goes to the program while it asked for reports and Shift is up; the wheel also
//!   on the alternate screen ([`LiveInput::set_alternate_screen`]), where the session host
//!   applies alternate scroll.
//!
//! [`PastePart`]: console_domain::input::PastePart

mod capture;
#[cfg(any(windows, target_os = "linux", test))]
mod hid;
mod mouse;
mod native;
mod paste;
#[cfg(test)]
mod tests;

use std::ops::Range;
use std::time::Duration;

use console_domain::input::{
    InputEvent, Key, KeyAction, KeyEvent, Modifiers, MouseButton, NamedKey,
};
use console_domain::screen::{MouseTracking, ScreenModes};
use gpui::{
    App, Bounds, Context, DispatchPhase, Div, Element, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, Hsla,
    InspectorElementId, IntoElement, KeyBinding, KeyDownEvent, KeyUpEvent, LayoutId,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection, Pixels, Point, ScrollDelta,
    ScrollEvent, ShapedLine, Stateful, Style, Subscription, Task, TextAlign, TextRun,
    UTF16Selection, UnderlineStyle, Window, actions, div, fill, point, prelude::*, px, relative,
    rgb, size,
};

pub use mouse::GridGeometry;
pub use paste::{PASTE_PART_MAX_BYTES, needs_confirmation, paste_parts};

pub(crate) use native::place_system_caret;

use capture::{KeyCapture, KeyDown, Route};
use mouse::MouseState;

/// The key context of a live cell's capture.
pub const KEY_CONTEXT: &str = "LiveInput";
/// Added to the key context while passthrough is on, or for the next key after "send next key
/// to program".
pub const PASSTHROUGH_CONTEXT: &str = "passthrough";
/// How long an Escape waits for a second one *(tunable)*.
pub const ESCAPE_DOUBLE_PRESS: Duration = Duration::from_millis(300);

actions!(
    live_input,
    [
        /// Pastes the clipboard's text into the program.
        Paste,
    ]
);

/// The default keys of [`Paste`] on Windows and Linux.
pub const PASTE_KEYS: &[&str] = &["ctrl-shift-v", "shift-insert"];

/// Binds the capture's keys ([`PASTE_KEYS`]) for an application of its own. The window binds
/// them as a command instead ([`crate::commands`]), where the keymap file can change them.
pub fn init(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    cx.bind_keys(PASTE_KEYS.iter().map(|keys| KeyBinding::new(keys, Paste, context)));
}

/// What a live cell's capture tells its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveInputEvent {
    /// Send this to the running program, in this order (C-2.0 `input`).
    Input(InputEvent),
    /// Escape: move the focus to the input editor (spec §3.5).
    ReturnToEditor,
    /// Ask the user before pasting this text; then call [`LiveInput::paste_confirmed`] with it
    /// (spec §12.2). Nothing was sent.
    ConfirmPaste(String),
}

/// A live cell's key, text, mouse, paste, and focus capture. See the module documentation.
pub struct LiveInput {
    focus: FocusHandle,
    keys: KeyCapture,
    mouse: MouseState,
    /// The input method's composition, drawn at the cursor.
    marked: Option<String>,
    /// A composition is open, also one with nothing to draw (Linux: the Compose key's sequence
    /// shows no text until it ends).
    composing: bool,
    modes: ScreenModes,
    /// The program shows the alternate screen.
    alternate: bool,
    grid: GridGeometry,
    cursor: Option<(u16, u16)>,
    passthrough: bool,
    pass_next: bool,
    /// An Escape waiting for a second one.
    escape: Option<Task<()>>,
    confirm_multiline_paste: bool,
    /// The focus state last reported to the program.
    reported_focus: bool,
    /// The element's bounds in the last frame, in window coordinates.
    bounds: Option<Bounds<Pixels>>,
    /// The shaped composition of the last frame.
    composition_line: Option<ShapedLine>,
    composition_colors: (Hsla, Hsla),
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<LiveInputEvent> for LiveInput {}

impl Focusable for LiveInput {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl LiveInput {
    /// A capture for a live cell in `window`.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        let subscriptions = vec![
            cx.on_focus_in(&focus, window, |this, window, cx| this.update_focus(window, cx)),
            cx.on_focus_out(&focus, window, |this, _, window, cx| this.update_focus(window, cx)),
            cx.observe_window_activation(window, |this, window, cx| this.update_focus(window, cx)),
        ];
        Self {
            focus,
            keys: KeyCapture::default(),
            mouse: MouseState::default(),
            marked: None,
            composing: false,
            modes: ScreenModes::default(),
            alternate: false,
            grid: GridGeometry::default(),
            cursor: None,
            passthrough: false,
            pass_next: false,
            escape: None,
            confirm_multiline_paste: true,
            reported_focus: false,
            bounds: None,
            composition_line: None,
            composition_colors: (rgb(0xcdd6f4).into(), rgb(0x313244).into()),
            _subscriptions: subscriptions,
        }
    }

    /// The program's modes that decide routing: mouse reporting, and bracketed paste for the
    /// paste warning. Pass the live screen's own `ScreenModes` from each screen update (C-2.0);
    /// the capture keeps no mode state of its own.
    pub fn set_modes(&mut self, modes: ScreenModes, cx: &mut Context<Self>) {
        if self.modes.mouse != modes.mouse && modes.mouse == MouseTracking::Off {
            // The program stopped listening: whatever it held is the owner's again.
            let mut out = Vec::new();
            self.mouse.focus_lost(MouseTracking::Off, &mut out);
        }
        self.modes = modes;
        cx.notify();
    }

    /// Whether the program shows the alternate screen (the screen update's `alternate`, spec
    /// §5.4). There the mouse wheel goes to the program even without mouse reporting: the
    /// session host turns it into cursor keys when the program set alternate scroll (1007).
    pub fn set_alternate_screen(&mut self, alternate: bool, cx: &mut Context<Self>) {
        self.alternate = alternate;
        cx.notify();
    }

    /// Where the program's screen is inside the element, and its size in cells.
    pub fn set_grid(&mut self, grid: GridGeometry, cx: &mut Context<Self>) {
        self.grid = grid;
        cx.notify();
    }

    /// The program's cursor cell: the composition and the input method's candidate window go
    /// there.
    pub fn set_cursor(&mut self, cursor: Option<(u16, u16)>, cx: &mut Context<Self>) {
        if self.cursor != cursor {
            self.cursor = cursor;
            cx.notify();
        }
    }

    /// The colours of the composition (text, background).
    pub fn set_composition_colors(&mut self, text: Hsla, background: Hsla, cx: &mut Context<Self>) {
        self.composition_colors = (text, background);
        cx.notify();
    }

    /// Passthrough (spec §8.3): reserved keys, Escape included, go to the program.
    pub fn set_passthrough(&mut self, on: bool, cx: &mut Context<Self>) {
        self.passthrough = on;
        cx.notify();
    }

    /// True while passthrough is on.
    #[must_use]
    pub fn passthrough(&self) -> bool {
        self.passthrough
    }

    /// "Send next key to program" (spec §8.3): the next key goes to the program even if it is
    /// reserved.
    pub fn send_next_key(&mut self, cx: &mut Context<Self>) {
        self.pass_next = true;
        cx.notify();
    }

    /// "Send Escape to program" (spec §8.3).
    pub fn send_escape(&mut self, cx: &mut Context<Self>) {
        self.escape = None;
        self.keys.flush();
        let mut out = Vec::new();
        for action in [KeyAction::Press, KeyAction::Release] {
            out.push(InputEvent::Key(KeyEvent {
                key: Key::Named(NamedKey::Escape),
                action,
                modifiers: Modifiers::empty(),
                text: String::new(),
                // The Escape key's HID usage.
                physical: Some(0x29),
                shifted: None,
                windows_vk: None,
            }));
        }
        self.emit_all(out, cx);
    }

    /// Whether text with a line break needs confirmation without bracketed paste (spec §12.2,
    /// a setting; on by default).
    pub fn set_confirm_multiline_paste(&mut self, on: bool) {
        self.confirm_multiline_paste = on;
    }

    /// Pastes `text` into the program, or asks the owner to confirm it first
    /// ([`LiveInputEvent::ConfirmPaste`]).
    pub fn paste(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        if self.confirm_multiline_paste && needs_confirmation(text, self.modes.bracketed_paste) {
            cx.emit(LiveInputEvent::ConfirmPaste(text.to_owned()));
            return;
        }
        self.paste_confirmed(text, cx);
    }

    /// Pastes `text` without asking (the user confirmed it).
    pub fn paste_confirmed(&mut self, text: &str, cx: &mut Context<Self>) {
        self.escape = None;
        self.keys.flush();
        let out = paste_parts(text).into_iter().map(InputEvent::Paste).collect();
        self.emit_all(out, cx);
    }

    /// The input method's composition, while one is active.
    #[must_use]
    pub fn composition(&self) -> Option<&str> {
        self.marked.as_deref()
    }

    /// Wraps the owner's drawing of the program's screen: the result takes the keyboard focus,
    /// captures keys, text, mouse, and focus, and draws the composition at the cursor. It fills
    /// the space its parent gives it, which is where mouse events are taken. The child must
    /// contain nothing focusable.
    pub fn element(this: &Entity<Self>, child: impl IntoElement, cx: &App) -> Stateful<Div> {
        let input = this.read(cx);
        let context = if input.passthrough || input.pass_next {
            format!("{KEY_CONTEXT} {PASSTHROUGH_CONTEXT}")
        } else {
            KEY_CONTEXT.to_owned()
        };
        let focus = input.focus.clone();
        let on_key_down = this.clone();
        let on_key_up = this.clone();
        let on_paste = this.clone();
        let on_mouse_down = this.clone();
        let on_scroll = this.clone();
        div()
            .id(("console.live-input", this.entity_id()))
            .key_context(context.as_str())
            .track_focus(&focus)
            .relative()
            .size_full()
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                on_key_down.update(cx, |this, cx| this.key_down(event, window, cx));
            })
            .on_key_up(move |event: &KeyUpEvent, window, cx| {
                on_key_up.update(cx, |this, cx| this.key_up(event, window, cx));
            })
            .on_action(move |_: &Paste, _window, cx| {
                on_paste.update(cx, |this, cx| {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        this.paste(&text, cx);
                    }
                });
            })
            .on_any_mouse_down(move |event: &MouseDownEvent, window, cx| {
                on_mouse_down.update(cx, |this, cx| this.mouse_down(event, window, cx));
            })
            .on_scroll(move |event: &ScrollEvent, window, cx| {
                on_scroll.update(cx, |this, cx| this.scroll(event, window, cx));
            })
            .child(child)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .child(Overlay { input: this.clone() }),
            )
    }

    // -----------------------------------------------------------------------------------------
    // Internals

    fn emit_all(&mut self, events: Vec<InputEvent>, cx: &mut Context<Self>) {
        for event in events {
            match event.validate() {
                Ok(()) => cx.emit(LiveInputEvent::Input(event)),
                // Never content: only the kind of event (spec §13.2 "Logs").
                Err(error) => tracing::debug!(%error, "live input event dropped"),
            }
        }
    }

    fn update_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.focus.is_focused(window) && window.is_window_active();
        if focused == self.reported_focus {
            return;
        }
        self.reported_focus = focused;
        let mut out = Vec::new();
        if !focused {
            self.escape = None;
            self.marked = None;
            self.composing = false;
            self.keys.focus_lost(&mut out);
            self.mouse.focus_lost(self.modes.mouse, &mut out);
        }
        out.push(InputEvent::Focus(focused));
        self.emit_all(out, cx);
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let Some(info) = native::key_info(&keystroke.key, &keystroke.modifiers, false) else {
            return;
        };
        let modifiers = info.modifiers;
        let chord = modifiers.ctrl() || modifiers.alt();
        // The window's own: close and the window menu.
        if modifiers.alt()
            && !modifiers.ctrl()
            && matches!(info.key, Key::Function(4) | Key::Char(' '))
        {
            return;
        }
        if self.dead_key(keystroke.key_char.as_deref(), &info) {
            return;
        }
        if self.composing && cfg!(target_os = "linux") {
            // Any other key ends the compose: GPUI has committed or cancelled it already; the
            // accent drawn at the cursor goes, and the key reaches the program as always.
            self.marked = None;
            self.composing = false;
            cx.notify();
        }
        let pass_next = std::mem::take(&mut self.pass_next);
        if pass_next {
            // The passthrough key context of the next key is over.
            cx.notify();
        }
        let reserved = !self.passthrough && !pass_next;
        let mut out = Vec::new();
        if reserved && info.key == Key::Named(NamedKey::Escape) && !chord {
            cx.stop_propagation();
            if event.is_held {
                return;
            }
            if self.escape.take().is_some() {
                // The second Escape: the program gets one.
                self.keys.key_down(key_down(info, false, None), &mut out);
            } else {
                self.escape = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(ESCAPE_DOUBLE_PRESS).await;
                    let _ = this.update(cx, |this, cx| {
                        this.escape = None;
                        cx.emit(LiveInputEvent::ReturnToEditor);
                    });
                }));
            }
            self.emit_all(out, cx);
            return;
        }
        if self.escape.take().is_some() {
            // Typed right after Escape: meant for the editor, not for the program.
            cx.emit(LiveInputEvent::ReturnToEditor);
            cx.stop_propagation();
            return;
        }
        let down = key_down(info, event.is_held, keystroke.key_char.clone());
        if self.keys.key_down(down, &mut out) == Route::Key {
            cx.stop_propagation();
        }
        self.emit_all(out, cx);
    }

    /// Linux: whether a key-down is a dead key, or a key inside a Compose sequence, as GPUI's
    /// XKB compose delivers it: the composition is marked first (the accent, or nothing after
    /// the Compose key), then the key comes as a character key without its character, and
    /// without Control, Alt or Super. The character it composes comes at the end; the keys
    /// before it are not the program's (rule 2 of `capture`), and they do not use up *Send the
    /// next key to the program*. Elsewhere a dead key arrives with its character and is told by
    /// its text never arriving.
    fn dead_key(&self, key_char: Option<&str>, info: &native::KeyInfo) -> bool {
        let modifiers = info.modifiers;
        let command = modifiers.ctrl()
            || modifiers.alt()
            || modifiers.contains(Modifiers::SUPER_LEFT)
            || modifiers.contains(Modifiers::SUPER_RIGHT);
        cfg!(target_os = "linux")
            && self.composing
            && key_char.is_none()
            && !command
            && matches!(info.key, Key::Char(_))
    }

    fn key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let Some(info) = native::key_info(&keystroke.key, &keystroke.modifiers, true) else {
            return;
        };
        let mut out = Vec::new();
        if self.keys.key_up(info.id, info.modifiers, &mut out) {
            cx.stop_propagation();
        }
        self.emit_all(out, cx);
    }

    /// The element-relative position of a window position.
    fn local(&self, position: Point<Pixels>) -> Option<Point<Pixels>> {
        self.bounds.map(|bounds| position - bounds.origin)
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Clicking a live cell moves the focus there (spec §3.5).
        window.focus(&self.focus, cx);
        let Some(button) = button(event.button) else {
            return;
        };
        let cell = self.local(event.position).and_then(|p| self.grid.cell_at(p));
        let modifiers = native::modifiers(&event.modifiers);
        let mut out = Vec::new();
        let reported = self.mouse.press(
            self.modes.mouse,
            event.modifiers.shift,
            button,
            cell,
            modifiers,
            &mut out,
        );
        if reported {
            cx.stop_propagation();
        }
        self.emit_all(out, cx);
        if !reported && event.button == gpui::MouseButton::Middle {
            self.paste_primary(cx);
        }
    }

    /// Linux: a middle click the program does not take pastes PRIMARY into it, as a paste
    /// (spec §8.4: "middle-click paste from PRIMARY on by default on Linux"). Elsewhere nothing.
    fn paste_primary(&mut self, cx: &mut Context<Self>) {
        #[cfg(target_os = "linux")]
        {
            if let Some(text) = cx.read_from_primary().and_then(|item| item.text()) {
                self.paste(&text, cx);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = cx;
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        let Some(button) = button(event.button) else {
            return;
        };
        let cell = self.local(event.position).and_then(|p| self.grid.nearest_cell(p));
        let modifiers = native::modifiers(&event.modifiers);
        let mut out = Vec::new();
        if self.mouse.release(self.modes.mouse, button, cell, modifiers, &mut out) {
            cx.stop_propagation();
        }
        self.emit_all(out, cx);
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if !matches!(self.modes.mouse, MouseTracking::Drag | MouseTracking::Motion) {
            return;
        }
        let Some(local) = self.local(event.position) else {
            return;
        };
        let held = event.pressed_button.and_then(button).is_some();
        let cell = if held { self.grid.nearest_cell(local) } else { self.grid.cell_at(local) };
        let modifiers = native::modifiers(&event.modifiers);
        let mut out = Vec::new();
        self.mouse.moved(self.modes.mouse, cell, modifiers, &mut out);
        self.emit_all(out, cx);
    }

    fn scroll(&mut self, event: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let lines = match event.delta {
            ScrollDelta::Lines(delta) => delta.y,
            ScrollDelta::Pixels(delta) => delta.y / self.grid.cell.height.max(px(1.)),
        };
        let cell = self.local(event.position).and_then(|p| self.grid.cell_at(p));
        let modifiers = native::modifiers(&event.modifiers);
        // Mouse reports, or the alternate screen (the host's alternate scroll, DECSET 1007);
        // Shift keeps the wheel the owner's.
        let to_program =
            !event.modifiers.shift && (self.modes.mouse != MouseTracking::Off || self.alternate);
        let mut out = Vec::new();
        if self.mouse.wheel(to_program, lines, cell, modifiers, &mut out) {
            cx.stop_propagation();
        }
        self.emit_all(out, cx);
    }

    /// The cursor cell's top-left corner, in window coordinates.
    fn cursor_origin(&self) -> Option<Point<Pixels>> {
        let bounds = self.bounds?;
        Some(bounds.origin + self.grid.cell_origin(self.cursor.unwrap_or((0, 0))))
    }
}

/// A key-down for the capture.
fn key_down(info: native::KeyInfo, repeat: bool, key_char: Option<String>) -> KeyDown {
    KeyDown {
        key: info.key,
        id: info.id,
        repeat,
        modifiers: info.modifiers,
        key_char,
        physical: info.physical,
        shifted: info.shifted,
        windows_vk: info.windows_vk,
    }
}

/// The protocol's button for a GPUI button.
fn button(button: gpui::MouseButton) -> Option<MouseButton> {
    Some(match button {
        gpui::MouseButton::Left => MouseButton::Left,
        gpui::MouseButton::Middle => MouseButton::Middle,
        gpui::MouseButton::Right => MouseButton::Right,
        gpui::MouseButton::Navigate(NavigationDirection::Back) => MouseButton::Back,
        gpui::MouseButton::Navigate(NavigationDirection::Forward) => MouseButton::Forward,
    })
}

impl EntityInputHandler for LiveInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let marked = self.marked.clone().unwrap_or_default();
        let range = utf16_range(&marked, &range_utf16);
        let utf16 = |offset: usize| marked[..offset].encode_utf16().count();
        adjusted_range.replace(utf16(range.start)..utf16(range.end));
        Some(marked[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.marked.as_deref().map_or(0, |marked| marked.encode_utf16().count());
        Some(UTF16Selection { range: end..end, reversed: false })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked.as_deref().map(|marked| 0..marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        self.composing = false;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = None;
        self.composing = false;
        let mut out = Vec::new();
        self.keys.text(text, &mut out);
        self.emit_all(out, cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = (!new_text.is_empty()).then(|| new_text.to_owned());
        self.composing = true;
        window.invalidate_character_coordinates();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let origin = self.cursor_origin()?;
        let marked = self.marked.as_deref().unwrap_or("");
        let range = utf16_range(marked, &range_utf16);
        let (start, end) = match &self.composition_line {
            Some(line) => (line.x_for_index(range.start), line.x_for_index(range.end)),
            None => (Pixels::ZERO, Pixels::ZERO),
        };
        Some(Bounds::from_corners(
            origin + point(start, Pixels::ZERO),
            origin + point(end.max(start + px(2.)), self.grid.cell.height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

/// A UTF-16 range of `text` as a UTF-8 range.
fn utf16_range(text: &str, range: &Range<usize>) -> Range<usize> {
    let to_utf8 = |offset: usize| {
        let mut utf16 = 0;
        for (index, c) in text.char_indices() {
            if utf16 >= offset {
                return index;
            }
            utf16 += c.len_utf16();
        }
        text.len()
    };
    let (start, end) = (to_utf8(range.start), to_utf8(range.end));
    start.min(end)..end.max(start)
}

/// Covers the live cell: registers the input handler, follows the mouse outside the element
/// while the program holds a button, and draws the composition at the cursor.
struct Overlay {
    input: Entity<LiveInput>,
}

impl IntoElement for Overlay {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Overlay {
    type RequestLayoutState = ();
    type PrepaintState = Option<ShapedLine>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let marked = input.marked.clone()?;
        let (color, _) = input.composition_colors;
        let style = window.text_style();
        let run = TextRun {
            len: marked.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: Some(UnderlineStyle { color: Some(color), thickness: px(2.), wavy: false }),
            strikethrough: None,
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        Some(window.text_system().shape_line(marked.into(), font_size, &[run], None))
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        composition: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (focus, grid, cursor, background) = {
            let input = self.input.read(cx);
            (input.focus.clone(), input.grid, input.cursor, input.composition_colors.1)
        };
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.input.clone()), cx);
        let cell = bounds.origin + grid.cell_origin(cursor.unwrap_or((0, 0)));
        let mut caret_x = Pixels::ZERO;
        if let Some(line) = composition.as_ref() {
            caret_x = line.width();
            window.paint_quad(fill(
                Bounds::new(cell, size(line.width(), grid.cell.height)),
                background,
            ));
            let _ = line.paint(cell, grid.cell.height, TextAlign::Left, None, window, cx);
        }
        if focus.is_focused(window) {
            place_system_caret(
                Bounds::new(cell + point(caret_x, Pixels::ZERO), size(px(1.), grid.cell.height)),
                window,
            );
        }
        let on_move = self.input.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble {
                on_move.update(cx, |this, cx| this.mouse_move(event, cx));
            }
        });
        let on_up = self.input.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble {
                on_up.update(cx, |this, cx| this.mouse_up(event, cx));
            }
        });
        let composition_line = composition.take();
        self.input.update(cx, |input, _| {
            input.bounds = Some(bounds);
            input.composition_line = composition_line;
        });
    }
}
