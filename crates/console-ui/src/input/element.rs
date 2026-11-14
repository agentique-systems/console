//! The focusable element that feeds GPUI events to an [`InputState`] and hands the resulting
//! bytes to its owner (spec §7.4 routing steps 3 and 4).

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use console_input::TerminalModes;
use gpui::{
    App, Bounds, ClipboardEntry, ClipboardItem, DispatchPhase, Div, FocusHandle, Hitbox,
    HitboxBehavior, InputHandler, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Role, ScrollEvent, SharedString, Size, Stateful,
    Subscription, UTF16Selection, Window, canvas, div, point, prelude::*, px, size,
};

use super::host::HostOs;
use super::keys::InputOptions;
use super::mouse::{GridGeometry, PointerAt};
use super::state::{Composition, Disposition, InputState, PasteOutcome, PasteRisk};

/// The key context of the element, for the owner's key bindings (spec §7.4 priority 2).
pub const KEY_CONTEXT: &str = "TerminalInput";
/// Added to the key context while passthrough is on: `TerminalInput && !passthrough` is the
/// predicate of an app-reserved binding that yields to passthrough.
pub const PASSTHROUGH_CONTEXT: &str = "passthrough";
/// Element id, accessibility id, and debug selector of a [`TerminalInput`] that was not given
/// its own with [`TerminalInput::set_identity`].
pub const DEFAULT_ID: &str = "console.terminal-input";
/// Accessible name of a [`TerminalInput`] that was not given its own (spec §7.5).
pub const DEFAULT_LABEL: &str = "Terminal input";

/// What the element asks its owner to do (spec §7.4). The owner sends bytes to the daemon; the
/// element never talks to a session itself (spec §7.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputRequest {
    /// Write these bytes to the session's input. Mouse reports without SGR coordinates are not
    /// UTF-8; send the bytes unchanged.
    Send(Vec<u8>),
    /// Ask the user before pasting `text`; then call [`TerminalInput::paste`] with this very
    /// `text` and `confirmed`. Nothing has been sent, and nothing is remembered: the element
    /// cannot check that a confirmed paste is the one it asked about, so the owner must pass
    /// back the text of the request and not read the clipboard again.
    ConfirmPaste {
        /// The text of the paste, unchanged.
        text: String,
        /// Why it needs confirmation.
        reason: PasteRisk,
    },
    /// Copy the selection to the clipboard: the keyboard's Copy key was pressed.
    CopySelection,
    /// Tell the user that input was dropped: a paste of which sanitisation left nothing.
    Bell,
}

type RequestFn = dyn Fn(InputRequest, &mut Window, &mut App);

/// Output up to this many bytes is copied out of the reused buffer; anything larger (a paste)
/// is handed over as it is, so that it is not held twice.
const KEEP_SCRATCH_UP_TO: usize = 4096;

/// State shared by the element's listeners, the input handler, and the owner's handle.
struct Shared {
    state: RefCell<InputState>,
    /// The buffer the encoders write to, reused for every event (spec §2.4): an event that
    /// sends nothing allocates nothing, and an event that sends allocates only the `Vec` the
    /// owner receives.
    scratch: RefCell<Vec<u8>>,
    /// The cell grid. The owner sets cell size and counts; paint sets the origin.
    grid: Cell<GridGeometry>,
    /// The cell the input method's candidate window is placed at.
    cursor_cell: Cell<Option<(u16, u16)>>,
    on_request: Box<RequestFn>,
    /// Focus-in and focus-out listeners of the window the element is painted in.
    focus_subscriptions: RefCell<Option<[Subscription; 2]>>,
    /// The warning about a focused descendant was logged for this element.
    warned_about_focused_descendant: Cell<bool>,
}

impl Shared {
    /// Runs `f` on the state, then sends whatever it appended. No borrow is held while the
    /// owner's callback runs, so the callback may call back into [`TerminalInput`].
    fn run<R>(
        &self,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&mut InputState, &mut Vec<u8>) -> R,
    ) -> R {
        let (result, bytes) = {
            let mut state = self.state.borrow_mut();
            let mut scratch = self.scratch.borrow_mut();
            scratch.clear();
            let result = f(&mut state, &mut scratch);
            let bytes = match scratch.len() {
                0 => None,
                // A key, a mouse report: the owner gets a copy and the buffer stays.
                len if len <= KEEP_SCRATCH_UP_TO => Some(scratch.to_vec()),
                // A large paste: the owner gets the buffer itself, without a second copy.
                _ => Some(std::mem::take(&mut *scratch)),
            };
            (result, bytes)
        };
        if let Some(bytes) = bytes {
            // Length only: input is never logged (spec §13.2 "Logs").
            tracing::trace!(bytes = bytes.len(), "terminal input");
            (self.on_request)(InputRequest::Send(bytes), window, cx);
        }
        result
    }

    fn key_down(&self, event: &KeyDownEvent, window: &mut Window, cx: &mut App) {
        // The Copy and Paste keys of some keyboards (`gpui_linux/src/linux/platform.rs:1480`).
        if !event.keystroke.modifiers.modified() && !event.is_held {
            match event.keystroke.key.as_str() {
                "copy" => {
                    (self.on_request)(InputRequest::CopySelection, window, cx);
                    cx.stop_propagation();
                    return;
                }
                "paste" => {
                    self.paste_clipboard(window, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        let (disposition, composition_ended) = self.run(window, cx, |state, out| {
            let was_composing = state.composition().is_some();
            let disposition = state.key_down(event, out);
            (disposition, was_composing && state.composition().is_none())
        });
        if composition_ended {
            window.refresh();
        }
        if disposition == Disposition::Handled {
            cx.stop_propagation();
        }
    }

    /// A key reached the listeners while a descendant has the focus: the owner broke the
    /// contract of [`TerminalInput::element`]. Logged once per element in every build (no key
    /// content), and a failed assertion in debug builds.
    fn report_focused_descendant(&self) {
        if !self.warned_about_focused_descendant.replace(true) {
            tracing::warn!(
                "a descendant of TerminalInput::element has the keyboard focus: typed text and \
                 input methods do not reach the terminal"
            );
        }
        debug_assert!(
            false,
            "a descendant of `TerminalInput::element` has the focus: its child must not be \
             focusable, or typed text is lost"
        );
    }

    fn key_up(&self, event: &KeyUpEvent, window: &mut Window, cx: &mut App) {
        if self.run(window, cx, |state, out| state.key_up(event, out)) == Disposition::Handled {
            cx.stop_propagation();
        }
    }

    fn paste(&self, text: &str, confirmed: bool, window: &mut Window, cx: &mut App) {
        match self.run(window, cx, |state, out| state.paste(text, confirmed, out)) {
            PasteOutcome::NeedsConfirmation(reason) => {
                let request = InputRequest::ConfirmPaste { text: text.to_owned(), reason };
                (self.on_request)(request, window, cx);
            }
            PasteOutcome::NothingLeft => (self.on_request)(InputRequest::Bell, window, cx),
            PasteOutcome::Sent | PasteOutcome::Empty => {}
        }
    }

    fn paste_clipboard(&self, window: &mut Window, cx: &mut App) {
        if let Some(text) = cx.read_from_clipboard().as_ref().and_then(clipboard_text) {
            self.paste(&text, false, window, cx);
        }
    }

    fn commit_text(&self, text: &str, window: &mut Window, cx: &mut App) {
        let was_composing = self.run(window, cx, |state, out| {
            let was_composing = state.composition().is_some();
            state.commit_text(text, out);
            was_composing
        });
        if was_composing {
            window.refresh();
        }
    }

    fn focus_changed(&self, focused: bool, window: &mut Window, cx: &mut App) {
        let (modifiers, caps_lock) = (window.modifiers(), window.capslock().on);
        let redraw = self.run(window, cx, |state, out| {
            let was_composing = state.composition().is_some();
            if focused && !state.is_focused() {
                // Keys pressed and locks toggled while another element had the focus.
                state.set_modifier_state(modifiers, caps_lock);
            }
            state.focus_changed(focused, out);
            was_composing && state.composition().is_none()
        });
        if redraw {
            window.refresh();
        }
    }

    /// Subscribes to focus changes of `focus` in `window`, once. GPUI's focus events already
    /// follow the window's activation (`gpui/src/window.rs:3772-3783`): a deactivated window
    /// counts as "nothing focused".
    fn watch_focus(self: &Rc<Self>, focus: &FocusHandle, window: &mut Window, cx: &mut App) {
        if self.focus_subscriptions.borrow().is_some() {
            return;
        }
        let focus_in = window.on_focus_in(focus, cx, {
            let shared = Rc::downgrade(self);
            move |window, cx| {
                if let Some(shared) = shared.upgrade() {
                    shared.focus_changed(true, window, cx);
                }
            }
        });
        let focus_out = window.on_focus_out(focus, cx, {
            let shared = Rc::downgrade(self);
            move |_event, window, cx| {
                if let Some(shared) = shared.upgrade() {
                    shared.focus_changed(false, window, cx);
                }
            }
        });
        *self.focus_subscriptions.borrow_mut() = Some([focus_in, focus_out]);

        // The listeners start after this frame, so the focus this frame was painted with is
        // read once, after the draw. `focus_changed` reports each state once.
        let shared = Rc::downgrade(self);
        let focus = focus.clone();
        window.defer(cx, move |window, cx| {
            if let Some(shared) = shared.upgrade() {
                let focused = focus.contains_focused(window, cx) && window.is_window_active();
                shared.focus_changed(focused, window, cx);
            }
        });
    }

    /// Paint-phase work of the overlay: records where the grid is and registers the input
    /// handler and the mouse listeners for this frame.
    fn paint(
        self: &Rc<Self>,
        bounds: Bounds<Pixels>,
        hitbox: &Hitbox,
        focus: &FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut grid = self.grid.get();
        grid.origin = bounds.origin;
        self.grid.set(grid);

        self.watch_focus(focus, window, cx);
        window.handle_input(focus, TerminalInputHandler { shared: Rc::clone(self) }, cx);

        // Registered after the child's listeners, so in the bubble phase these run first: an
        // event that is the application's never reaches the owner's selection handling.
        window.on_mouse_event({
            let (shared, hitbox, focus) = (Rc::clone(self), hitbox.clone(), focus.clone());
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let at = shared.pointer_at(event.position, event.modifiers, &hitbox, window);
                let disposition =
                    shared.run(window, cx, |state, out| state.mouse_down(event.button, &at, out));
                if disposition == Disposition::Handled {
                    // The element's own click-to-focus listener is behind this one.
                    window.focus(&focus, cx);
                    cx.stop_propagation();
                }
            }
        });
        window.on_mouse_event({
            let (shared, hitbox) = (Rc::clone(self), hitbox.clone());
            move |event: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let at = shared.pointer_at(event.position, event.modifiers, &hitbox, window);
                let disposition =
                    shared.run(window, cx, |state, out| state.mouse_up(event.button, &at, out));
                if disposition == Disposition::Handled {
                    cx.stop_propagation();
                }
            }
        });
        window.on_mouse_event({
            let (shared, hitbox) = (Rc::clone(self), hitbox.clone());
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let at = shared.pointer_at(event.position, event.modifiers, &hitbox, window);
                let disposition = shared
                    .run(window, cx, |state, out| state.mouse_move(event.pressed_button, &at, out));
                if disposition == Disposition::Handled {
                    cx.stop_propagation();
                }
            }
        });
        window.on_mouse_event({
            let (shared, hitbox) = (Rc::clone(self), hitbox.clone());
            move |event: &ScrollEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let at = shared.pointer_at(event.position, event.modifiers, &hitbox, window);
                let disposition =
                    shared.run(window, cx, |state, out| state.scroll(event.delta, &at, out));
                if disposition == Disposition::Handled {
                    cx.stop_propagation();
                }
            }
        });
    }

    /// The pointer of a mouse event: where it is, and whether it is over this element with
    /// nothing on top.
    fn pointer_at(
        &self,
        position: Point<Pixels>,
        modifiers: gpui::Modifiers,
        hitbox: &Hitbox,
        window: &Window,
    ) -> PointerAt {
        PointerAt {
            position,
            modifiers,
            hovered: hitbox.is_hovered_at(position, window),
            grid: self.grid.get(),
        }
    }

    /// Window bounds of the cell the input method's candidate window belongs to.
    fn cursor_bounds(&self) -> Bounds<Pixels> {
        let grid = self.grid.get();
        let (column, row) = self.cursor_cell.get().unwrap_or((0, 0));
        let origin = point(
            grid.origin.x + grid.cell.width * f32::from(column),
            grid.origin.y + grid.cell.height * f32::from(row),
        );
        Bounds::new(origin, grid.cell)
    }
}

/// The text of a clipboard item: its string entries only. An image or a list of files is not
/// text and pastes nothing (`ClipboardItem::text` would turn file paths into text).
fn clipboard_text(item: &ClipboardItem) -> Option<String> {
    let mut text = String::new();
    for entry in item.entries() {
        if let ClipboardEntry::String(string) = entry {
            text.push_str(string.text());
        }
    }
    (!text.is_empty()).then_some(text)
}

/// The keyboard, text, mouse, and focus input of one terminal (spec §7.4).
///
/// The owner (the view that shows a session) keeps one `TerminalInput` per terminal and, in
/// its `render`, wraps the grid with [`TerminalInput::element`]. See the
/// [module documentation](super) for the contract.
///
/// It is a projection like every GUI object (spec §7.1): dropping it sends nothing and ends
/// nothing (spec §4.5).
pub struct TerminalInput {
    shared: Rc<Shared>,
    focus: FocusHandle,
    id: SharedString,
    label: SharedString,
    passthrough: bool,
}

impl TerminalInput {
    /// Creates the input of one terminal for the host this binary runs on. `on_request`
    /// receives everything the element wants done; it is called outside of painting.
    pub fn new(
        cx: &mut App,
        on_request: impl Fn(InputRequest, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self::for_host(cx, HostOs::current(), on_request)
    }

    /// Like [`TerminalInput::new`], with the rules of `host`. Tests use it to run the rules of
    /// another platform on the headless test platform.
    pub fn for_host(
        cx: &mut App,
        host: HostOs,
        on_request: impl Fn(InputRequest, &mut Window, &mut App) + 'static,
    ) -> Self {
        let grid =
            GridGeometry { origin: Point::default(), cell: size(px(0.), px(0.)), cols: 0, rows: 0 };
        Self {
            shared: Rc::new(Shared {
                state: RefCell::new(InputState::new(host, InputOptions::default())),
                scratch: RefCell::new(Vec::new()),
                grid: Cell::new(grid),
                cursor_cell: Cell::new(None),
                on_request: Box::new(on_request),
                focus_subscriptions: RefCell::new(None),
                warned_about_focused_descendant: Cell::new(false),
            }),
            focus: cx.focus_handle(),
            id: DEFAULT_ID.into(),
            label: DEFAULT_LABEL.into(),
            passthrough: false,
        }
    }

    /// Sets the element id (also its external accessibility id and debug selector) and its
    /// accessible name (spec §7.5). The id must be unique among the element's siblings: give
    /// each pane its own.
    pub fn set_identity(&mut self, id: impl Into<SharedString>, label: impl Into<SharedString>) {
        self.id = id.into();
        self.label = label.into();
    }

    /// The user settings in effect.
    #[must_use]
    pub fn options(&self) -> InputOptions {
        *self.shared.state.borrow().options()
    }

    /// Replaces the user settings (spec §7.4, §13.2 "Paste").
    pub fn set_options(&mut self, options: InputOptions) {
        self.shared.state.borrow_mut().set_options(options);
    }

    /// Sets the session's current terminal modes (spec §5.7). Call it whenever the daemon
    /// reports a change; every later event is encoded with these modes.
    pub fn set_modes(&mut self, modes: TerminalModes) {
        self.shared.state.borrow_mut().set_modes(modes);
    }

    /// Sets the cell size and the size of the grid in cells, for mouse reports (spec §5.7).
    /// Cell (0, 0) is at the top-left corner of the child passed to
    /// [`TerminalInput::element`]. Until this is called no mouse event is reported.
    pub fn set_grid(&mut self, cell: Size<Pixels>, cols: u16, rows: u16) {
        let origin = self.shared.grid.get().origin;
        self.shared.grid.set(GridGeometry { origin, cell, cols, rows });
    }

    /// Sets the cell of the text cursor, where the input method places its candidate window.
    pub fn set_cursor_cell(&mut self, cell: Option<(u16, u16)>) {
        self.shared.cursor_cell.set(cell);
    }

    /// Records whether passthrough is active for this pane (spec §7.4 priority 2).
    ///
    /// **It bypasses nothing here.** App-reserved bindings are the owner's key bindings, and
    /// GPUI dispatches bound actions before it calls this element's key listeners
    /// (`gpui/src/window.rs:6435-6459`), so the owner always intercepts first. The setter only
    /// adds [`PASSTHROUGH_CONTEXT`] to the element's key context, so that the owner's bindings
    /// can be written as `TerminalInput && !passthrough` and then stop matching. The key context
    /// is part of the element, so the change takes effect with the next render.
    pub fn set_passthrough(&mut self, passthrough: bool) {
        self.passthrough = passthrough;
    }

    /// Whether passthrough was set.
    #[must_use]
    pub fn passthrough(&self) -> bool {
        self.passthrough
    }

    /// The focus handle of the element. Focus it to give the terminal the keyboard.
    #[must_use]
    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// The preedit text of the input method and its caret, for the grid to draw at the cursor
    /// (spec §7.4). The window is refreshed whenever it changes. It is never sent.
    #[must_use]
    pub fn composition(&self) -> Option<Composition> {
        self.shared.state.borrow().composition().cloned()
    }

    /// True when a mouse event with these modifiers over the grid goes to the application
    /// (spec §5.7): the owner's own handlers below the element then never see it. With Shift
    /// held or no mouse mode set, the element leaves every mouse event to the owner.
    #[must_use]
    pub fn reports_mouse(&self, modifiers: &gpui::Modifiers) -> bool {
        self.shared.state.borrow().reports_mouse(modifiers)
    }

    /// Pastes `text` (spec §7.4, §13.2 "Paste").
    ///
    /// A paste that needs confirmation raises [`InputRequest::ConfirmPaste`] and sends nothing;
    /// call again with `confirmed` once the user agreed. A paste of which sanitisation leaves
    /// nothing raises [`InputRequest::Bell`]. An empty `text` does nothing.
    ///
    /// `confirmed` is taken on trust: it skips the check for whatever `text` it comes with.
    /// Pass it only together with the `text` of the [`InputRequest::ConfirmPaste`] that the
    /// user answered.
    pub fn paste(&mut self, text: &str, confirmed: bool, window: &mut Window, cx: &mut App) {
        self.shared.paste(text, confirmed, window, cx);
    }

    /// Pastes the text of the platform clipboard. An empty clipboard, an image, or a list of
    /// files pastes nothing.
    pub fn paste_clipboard(&mut self, window: &mut Window, cx: &mut App) {
        self.shared.paste_clipboard(window, cx);
    }

    /// The handler the platform's text input and input methods talk to. The element registers
    /// one every frame while it has the focus; an owner with its own element can register it
    /// with `Window::handle_input`.
    #[must_use]
    pub fn input_handler(&self) -> TerminalInputHandler {
        TerminalInputHandler { shared: Rc::clone(&self.shared) }
    }

    /// Wraps `child` (the grid) with key, text, mouse, and focus handling.
    ///
    /// The result is as large as `child`, whose top-left corner is cell (0, 0). It is a
    /// focusable accessibility node with the `Group` role and the name given to
    /// [`TerminalInput::set_identity`]; the grid inside keeps its own `Terminal` node.
    ///
    /// **`child` must not contain a focusable element.** GPUI registers the input handler only
    /// while this element's own focus handle is focused (`gpui/src/window.rs:5649`). With the
    /// focus on a descendant, key events would still reach the listeners here, but typed text
    /// and input methods would not: every character left to the text path would be lost. Debug
    /// builds assert it; every build logs one warning per element.
    ///
    /// **Every key that no key binding takes is the terminal's.** That includes keys the
    /// platform would otherwise act on, such as Alt+F4, Alt+Space, and F10 on Windows: they
    /// are encoded and stopped. The owner binds the ones it wants to keep (spec §7.4
    /// priority 2).
    pub fn element(&self, child: impl IntoElement) -> Stateful<Div> {
        let selector = self.id.clone();
        let key_context = if self.passthrough {
            format!("{KEY_CONTEXT} {PASSTHROUGH_CONTEXT}")
        } else {
            KEY_CONTEXT.to_owned()
        };
        let overlay =
            canvas(|bounds, window, _cx| window.insert_hitbox(bounds, HitboxBehavior::Normal), {
                let (shared, focus) = (Rc::clone(&self.shared), self.focus.clone());
                move |bounds, hitbox, window, cx| shared.paint(bounds, &hitbox, &focus, window, cx)
            })
            .absolute()
            .top_0()
            .left_0()
            .size_full();

        div()
            .id(self.id.clone())
            .accessibility_id(self.id.clone())
            .debug_selector(move || selector.to_string())
            .role(Role::Group)
            .aria_label(self.label.clone())
            .relative()
            .track_focus(&self.focus)
            .key_context(key_context.as_str())
            .on_key_down({
                let (shared, focus) = (Rc::clone(&self.shared), self.focus.clone());
                move |event, window, cx| {
                    if !focus.is_focused(window) {
                        shared.report_focused_descendant();
                    }
                    shared.key_down(event, window, cx);
                }
            })
            .on_key_up({
                let shared = Rc::clone(&self.shared);
                move |event, window, cx| shared.key_up(event, window, cx)
            })
            .on_modifiers_changed({
                let shared = Rc::clone(&self.shared);
                move |event: &ModifiersChangedEvent, window, cx| {
                    shared.run(window, cx, |state, out| state.modifiers_changed(event, out));
                }
            })
            .child(child)
            .child(overlay)
    }
}

/// The text-input side of a [`TerminalInput`]: what the platform calls for typed characters,
/// dead keys, and input methods (spec §7.4).
///
/// A terminal has no document, so every range the platform passes is ignored: committed text
/// is sent, marked text is the preedit string, and nothing can be read back except that
/// string.
pub struct TerminalInputHandler {
    shared: Rc<Shared>,
}

impl InputHandler for TerminalInputHandler {
    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<UTF16Selection> {
        let state = self.shared.state.borrow();
        let range = match state.composition() {
            Some(Composition { cursor: Some(cursor), .. }) => cursor.clone(),
            Some(Composition { text, cursor: None }) => {
                let end = text.encode_utf16().count();
                end..end
            }
            None => 0..0,
        };
        Some(UTF16Selection { range, reversed: false })
    }

    fn marked_text_range(&mut self, _window: &mut Window, _cx: &mut App) -> Option<Range<usize>> {
        let state = self.shared.state.borrow();
        state.composition().map(|composition| 0..composition.text.encode_utf16().count())
    }

    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<String> {
        let state = self.shared.state.borrow();
        let units: Vec<u16> = state.composition()?.text.encode_utf16().collect();
        String::from_utf16(units.get(range_utf16)?).ok()
    }

    fn replace_text_in_range(
        &mut self,
        _replacement_range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.shared.commit_text(text, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        _cx: &mut App,
    ) {
        if self.shared.state.borrow_mut().set_composition(new_text, new_selected_range) {
            window.refresh();
        }
    }

    /// macOS commits the preedit string, as AppKit's `unmarkText` contract says; the other
    /// hosts discard it. See [`InputState::unmark_composition`].
    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        if self.shared.run(window, cx, |state, out| state.unmark_composition(out)) {
            window.refresh();
        }
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut App) {
        if let Some(text) = clipboard_text(&item) {
            self.shared.paste(&text, false, window, cx);
        }
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        Some(self.shared.cursor_bounds())
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<usize> {
        None
    }

    /// A held key repeats, as in every terminal; macOS would otherwise show its accent menu
    /// (`gpui_macos/src/window.rs:2812-2825`).
    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }

    /// With an input method as the active input source, macOS offers printable keys to it
    /// before key handling (`gpui_macos/src/window.rs:2759-2772`). Without this, a keyboard
    /// mode that encodes every key would keep the input method from ever starting.
    fn prefers_ime_for_printable_keys(&mut self, _window: &mut Window, _cx: &mut App) -> bool {
        true
    }
}
