//! Terminal input: GPUI events to the bytes a session reads (spec §7.4, §5.7, §13.2 "Paste").
//!
//! GPUI reports key presses and releases, committed and composing text, mouse events, and
//! focus changes. This module turns them into `console_input` events, encodes them with the
//! session's current terminal modes, and hands the bytes to the owner. It knows no escape
//! sequence: every encoding lives in `console-input`.
//!
//! ```text
//! KeyDownEvent / KeyUpEvent ──▶ key_event_from_gpui ─┐
//! InputHandler (text, IME) ──────────────────────────┤
//! MouseDown/Up/Move, Scroll ──▶ cell_at ─────────────┼─▶ InputState ─▶ InputRequest::Send
//! focus in / focus out ──────────────────────────────┘      (pure)     { kind, bytes } to the owner
//! ```
//!
//! Every send says what made its bytes ([`InputKind`]): a key, committed text, a paste, the
//! mouse, or the terminal's own report of a focus change. The bytes are the session's
//! whatever the kind; the kind is for the owner's rules.
//!
//! * [`key_event_from_gpui`], [`mouse_event_from_gpui`], [`cell_at`]: pure translation,
//!   parameterised by [`HostOs`] so the rules of Windows, macOS, and Linux are all tested on
//!   any one of them.
//! * [`InputState`]: the pure state machine (which path sends a key's text, composition,
//!   paste, mouse tracking, focus).
//! * [`TerminalInput`]: the focusable element that wires both to a window.
//!
//! # One source of text
//!
//! A key that types a character reaches a GPUI application twice: as a key-down event with
//! the character in `Keystroke::key_char`, and, if no listener stops that event, as text
//! through the window's input handler. Sending from both doubles every character; sending
//! from neither loses it. The rule, implemented by [`InputState::key_down`] and
//! [`InputState::commit_text`]:
//!
//! > **A key-down is encoded on the key path exactly when its propagation is stopped. Text
//! > that arrives through the input handler is always sent.**
//!
//! Stopping the key-down is what keeps the platform from delivering its text: Windows skips
//! `TranslateMessage` (`gpui_windows/src/platform.rs:1205-1212`), macOS does not pass the
//! event to the input context (`gpui_macos/src/window.rs:2807-2810`), Linux and the test
//! platform return early (`gpui_linux/src/linux/x11/window.rs:1204-1206`,
//! `gpui/src/window.rs:5833-5835`). So for every key-down there is one decision:
//!
//! | Key-down | Path |
//! |---|---|
//! | a composition is active | text path: the key belongs to the input method. Escape, or a chord the input method did not take ([`HostOs::ends_composition`]), discards the composition first; the chord then follows the rows below |
//! | a dead key, or the key after one (Windows) | text path: the layout composes |
//! | the key's bytes would equal the text the platform is about to deliver | text path |
//! | text made by AltGr or a composing Option, under kitty report-all-keys without associated text | text path |
//! | everything else (keys without text, Control and Alt chords, keys that a keyboard mode encodes as an escape sequence) | key path |
//!
//! The third row is the common case: in the legacy modes a plain character goes to the text
//! path, which is what lets dead keys and input methods see it. [`HostOs::delivers_text`]
//! says when the platform delivers; a key it does not deliver for is never left to the text
//! path.
//!
//! Committed text is sent as plain UTF-8 with control characters removed. It is not a paste:
//! no bracketed-paste markers, no confirmation. The preedit string is exposed through
//! [`TerminalInput::composition`]; a cancelled composition sends nothing. The one case in
//! which a preedit string is sent without a commit is `unmark_text` on macOS, where AppKit's
//! contract is that the marked text is accepted ([`InputState::unmark_composition`]).
//!
//! # What the owner does
//!
//! 1. Keep one [`TerminalInput`] per terminal; its callback receives every [`InputRequest`].
//!    Forward the bytes of [`InputRequest::Send`] to the daemon unchanged, whatever their
//!    [`InputKind`].
//! 2. Whenever the daemon reports them, pass the session's modes to
//!    [`TerminalInput::set_modes`]; whenever they change, pass cell size and grid size to
//!    [`TerminalInput::set_grid`] and the cursor cell to [`TerminalInput::set_cursor_cell`].
//!    When the program's screen does not start at the element's top-left corner, or is not
//!    in the element at all, say so with [`TerminalInput::set_grid_origin`], whenever it
//!    moves.
//! 3. In `render`, wrap the grid: `input.element(terminal_grid(..))`. Draw
//!    [`TerminalInput::composition`] at the cursor.
//! 4. On the paste action call [`TerminalInput::paste_clipboard`]; on
//!    [`InputRequest::ConfirmPaste`] ask the user and call [`TerminalInput::paste`] with
//!    the text of that request and `confirmed`.
//! 5. Put nothing focusable inside the wrapped child, and bind the keys the application or
//!    the platform must keep (Alt+F4, Alt+Space, F10 on Windows): every key that no binding
//!    takes is encoded and stopped.
//! 6. If the owner's other controls are tab stops, make the terminal one too
//!    ([`TerminalInput::set_tab_stop`]). A control of the owner that is painted over the
//!    grid blocks the mouse for what is behind it (`block_mouse_except_scroll`), or its
//!    clicks are the application's as well.
//!
//! # Priority (spec §7.4)
//!
//! The element's key listeners run in the bubble phase, after GPUI has dispatched the key
//! bindings that match (`gpui/src/window.rs:6435-6459`). Modal dialogs, app-reserved bindings,
//! and the surface's own bindings therefore intercept first; a key that no binding handles
//! reaches the encoder. [`TerminalInput::set_passthrough`] bypasses nothing: it only adds
//! [`PASSTHROUGH_CONTEXT`] to the key context so that the owner's bindings can exclude it,
//! from the next render on.
//!
//! Mouse events are different: the element's mouse listeners run before the owner's. A press
//! over a cell while a mouse mode is set and Shift is not held is the application's, and so
//! are that button's drag and release, wherever the pointer goes and whatever Shift and the
//! mode do meanwhile. Every other press is the owner's, with its drag and its release:
//! selection and scrolling never lose half a gesture, and the application never gets a
//! release without a press. Losing the focus releases the application's buttons to it.
//!
//! "Over a cell" is decided by the grid the owner describes ([`TerminalInput::set_grid`],
//! [`TerminalInput::set_grid_origin`]): the element may be larger than the program's screen,
//! and whatever of the element is not a cell of that screen is the owner's, in every mouse
//! mode. A drag that leaves the grid is followed at its nearest cell.
//!
//! # Cost per key (spec §2.4, M-02)
//!
//! An event that sends allocates once: the `Vec` that [`InputRequest::Send`] hands to the
//! owner, who moves it into the message for the daemon. Nothing else is allocated per event:
//! the `String` that `console_input::KeyEvent` owns for the key's text is recycled, and events
//! that send nothing (mouse motion inside a cell, a release in a legacy mode) allocate
//! nothing. Key and paste content is never logged; the trace line has the length only.

mod element;
mod host;
mod keys;
mod mouse;
mod state;

pub use element::{
    DEFAULT_ID, DEFAULT_LABEL, InputKind, InputRequest, KEY_CONTEXT, PASSTHROUGH_CONTEXT,
    TerminalInput, TerminalInputHandler,
};
pub use host::HostOs;
pub use keys::{InputOptions, key_event_from_gpui, modifiers_from_gpui};
pub use mouse::{
    GridGeometry, PointerAt, button_from_gpui, cell_at, mouse_event_from_gpui, nearest_cell,
};
pub use state::{Composition, Disposition, InputState, PasteOutcome, PasteRisk};
