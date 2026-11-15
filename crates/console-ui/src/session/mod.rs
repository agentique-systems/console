//! The session view: one pane that shows a session's block document (spec §4.6, §5.5, §5.7,
//! §7.2, §7.4, §7.5).
//!
//! [`SessionView`] assembles four parts behind a small transport seam:
//!
//! | Part | Module | What the view does with it |
//! |---|---|---|
//! | document model | `console_render::document` | applies messages, takes one plan per frame, reports heights |
//! | grid painter | [`crate::terminal`] | paints the rows of each block and the alt screen from row snapshots |
//! | block chrome | [`crate::blocks`] | headers, the collapsed-rows notice, the error block |
//! | input | [`crate::input`] | wraps the rows; its bytes go to the transport unchanged |
//!
//! The view is a projection (spec §7.1): it holds no session, and dropping it sends nothing
//! and ends nothing (spec §4.5).
//!
//! # What the owner does
//!
//! 1. Implement [`SessionTransport`]: a `send` that does not block. Send every
//!    [`SessionRequest`] to the daemon once, in order. The view hands its requests over from
//!    a task, when no update of the view is under way, so `send` may call
//!    [`SessionView::receive`] at once.
//! 2. Create the view with [`SessionView::new`] and give it the pane. It sends nothing until
//!    its size has settled; then one [`SessionRequest::Resize`] and the subscribe request.
//! 3. Hand everything that arrives to [`SessionView::receive`] **in wire order**
//!    ([`SessionMessage`]): subscribe responses, deltas, each row response with its request,
//!    [`SessionMessage::RowsFailed`] for a row request that got an error or no answer, the
//!    session's modes, and [`SessionMessage::ConnectionReset`] first on every new connection.
//!    The answer to a window request (`Request::SetWindow`, contract C-1.4) goes, with its
//!    request and in the same place in that order, to [`SessionView::receive_window`]. The
//!    transport owns every timeout (see `console_render::document`).
//! 7. Subscribe to [`SessionViewEvent`]: on [`SessionViewEvent::ResetConnection`] the
//!    document model has given up; reset the connection after a back-off and hand the view
//!    [`SessionMessage::ConnectionReset`] (spec §6.5 "Reliability").
//! 4. Install [`default_key_bindings`], or bind the actions of this module to other keys;
//!    turn passthrough on and off with [`SessionView::set_passthrough`].
//! 5. Show the question for [`SessionView::pending_paste`] and answer it with
//!    [`SessionView::confirm_paste`].
//! 6. Perform the [`BlockAction`](crate::blocks::BlockAction)s that arrive as
//!    [`SessionRequest::Action`]. The view applies only `ToggleCollapse`, on its model.
//!
//! # What a frame costs
//!
//! One frame is one plan of the document model and work proportional to the blocks and rows
//! of that plan (spec §5.6, §14.3 Spike B). Row snapshots are kept per block revision and
//! row range. Header content is kept for closed blocks while **everything it was derived
//! from** is equal: trust, lifecycle, command metadata, the execution environment; not the
//! revision, because a block's trust changes without it (contract C-1.3). The label itself
//! is compared on every frame, block by block, which is the stricter of the two ways
//! `DocumentView::trust_epoch` allows: the epoch is not part of the key, and nothing else
//! the view keeps is derived from a label. A running block's content is derived on every
//! frame (its running time is content). The caches hold the blocks of the last plan and
//! nothing else. [`SessionViewStats`] has the counters.
//!
//! # Trust (spec §5.2, §13.1; contract C-1.3)
//!
//! Every command header shows the label the model holds for its block at that frame. When
//! the daemon reports that the session lost its verified channel, the model withdraws every
//! "verified" in place; the next frame shows the badge on every header on screen, and a
//! status line says what happened and why ([`verification_lost_text`]) for as long as the
//! model says so (`DocumentView::verification_lost`). That is what this view's conversation
//! with the daemon was told: after a reconnect that is answered with a snapshot the labels
//! arrive already withdrawn and the model no longer has the reason. The lasting fact and
//! its reason are part of the session's info, which the owner of the view has; showing it
//! then is the owner's.
//!
//! # What a header offers (spec §4.6)
//!
//! Only what the view can stand behind: no Copy command and no Rerun for a command whose
//! text the model had to cut (it is not the command that ran; the header's accessible label
//! and a note under the header say so, and such an action is dropped if it arrives all the
//! same), and no collapse toggle for a block collapsing does nothing for
//! (`DocumentView::collapsible`). The toggle is the user's choice on the model
//! (`DocumentView::set_collapsed`), which stays with the block through deltas and snapshots.
//!
//! A block of a kind this build does not render is an error block with the kind id and the
//! producer's fallback text (contract C-1.5, spec §8.2), without bidirectional formatting
//! and other invisible characters (spec §13.2).
//!
//! # Heights
//!
//! Every block that was never laid out is estimated with chrome of its kind
//! (`DocumentView::set_default_chrome`, given once per layout from heights measured on
//! probe elements): a header-only block has a height from the message that brings it, and
//! is planned and measured like any other.
//!
//! # Size (spec §5.5 item 6)
//!
//! The pane's bounds and the cell metrics give `cols × rows`. **A size is settled when two
//! frames in a row compute it**: the frame that sees a new size asks for one more frame, and
//! that frame, if it sees the same size, gives the model the new width and sends one
//! `Resize`. A window that is being dragged therefore sends nothing until it rests. The size
//! is never zero in either direction; a pane that is hidden or smaller than one cell sends
//! nothing at all, not even the subscription.
//!
//! # Scrolling and anchoring (spec §7.2)
//!
//! Scroll position and follow mode are the document model's. The view adds one rule of its
//! own: when a block that was never laid out gets its header height while the viewport is
//! anchored in that block's rows, the scroll position moves by the same amount, so that
//! the rows on screen stay where they are.
//!
//! While the alt screen is shown (spec §5.7) the list is not drawn and does not scroll; it
//! comes back at the position it had.
//!
//! The user's input returns to the newest output: what the user typed or pasted while the
//! pane is scrolled up (input of kind `Key`, `Text` or `Paste`,
//! [`InputKind`](crate::input::InputKind)) jumps to the bottom and follows again. What the
//! terminal sends by itself does not: a focus report (DECSET 1004) when the focus moves to a
//! block header or the window loses the keyboard. Nor do mouse reports: they name a cell of
//! the screen under the pointer, which the jump would move away.
//!
//! # Keyboard and mouse (spec §7.4, §5.7)
//!
//! [`default_key_bindings`] has the key contract. While a block header, an action or a
//! control has the focus:
//!
//! * **a key that types text** (a printable key, alone or with Shift, and the text of AltGr
//!   on Windows or of a composing Option on macOS) and **a paste** move the focus to the
//!   terminal and are delivered there;
//! * **Enter and Space** activate the focused control;
//! * **every other key does nothing**, unless it is bound: a chord with Control, the platform
//!   key, or Alt where Alt is Meta, a modified Enter, Backspace, Delete, the arrows, the
//!   function keys. In particular Control+C on a focused header does not interrupt the shell.
//!
//! The terminal is a tab stop, first in the order: Tab and Shift+Tab walk the terminal, the
//! headers with their actions, and the view's controls, and Shift+Tab from the first header
//! lands on the terminal. In the terminal Tab is the session's key; F6 leaves it.
//!
//! **Mouse modes report into the program's screen, and only there** (spec §5.7). Every frame
//! the view gives the input element the screen's cells. Over those cells, with a mouse mode
//! set and Shift not held, presses, motion and the wheel are the program's. Everywhere else
//! (a closed block, a header, the gap below the screen, a status line or the "jump to
//! bottom" button over the screen) they are the view's: a click is the view's, and **the
//! wheel over a closed block scrolls the list**. A drag that started on the screen stays the
//! program's when it leaves the screen: it is reported at the nearest cell, and its release
//! too. When the screen leaves the plan under a held button, the drag and its release report
//! nothing more.
//!
//! **Today the screen is the alt screen only.** In the block list the program's screen is
//! the last rows of the block that holds the cursor, but how many the view cannot tell: the
//! daemon counts a running block's rows only down to the last non-blank row below the cursor,
//! so blank rows at the bottom of a scrolled screen (after a clear, an erase below the
//! cursor, a completion menu that closed) and the history rows of a block shorter than the
//! screen are indistinguishable from screen rows. Any estimate would hand programs (ssh,
//! nested shells, REPLs, fzf) rows they did not draw; wrong coordinates are worse than none.
//! So outside the alt screen a mouse mode reports nothing, clicks are the view's and the
//! wheel scrolls the list, until the document model carries the screen's first row (STATUS
//! F-63, the hook `screen_first_row` in `frame.rs`); the rest is in place.
//!
//! # Idle (spec §2.4 M-07)
//!
//! A frame is drawn when a message arrived, the user did something, the pane changed, or a
//! frame asked for one more: to confirm a size (exactly one), or to correct a height (a few
//! at most, bounded). [`SessionViewStats::self_requested_frames`] counts them; at rest there
//! are none. Besides that there are three timers, and each exists only while it has
//! something to do:
//!
//! * the document model's `next_wakeup` (a row fetch to repeat), one timer;
//! * the running-time tick of a command header, once per second, only while the header of a
//!   running command is on screen (the chrome's own timer; a header that is scrolled away
//!   is not built);
//! * the cursor's blink, only while the terminal has the keyboard focus, the cursor is on
//!   screen, [`SessionViewOptions::cursor_blink`] is set and motion is not reduced.
//!
//! # Untrusted content (spec §13.1, §13.2)
//!
//! Everything from the model was sent by another process. Command text, working directory
//! and kind ids go through the chrome's bounded text; rows go through the grid painter,
//! clipped to the pane's columns before they are copied (a row wider than the pane is
//! clipped, never wrapped: reflow is the daemon's job); the status line and the preedit
//! text are bounded lines. Nothing is interpreted: no links, no markup.
//!
//! # Accessibility (spec §7.5)
//!
//! The view is a group named [`LIST_LABEL`]. Inside it, in paint and tab order: the terminal
//! (a group named [`TERMINAL_LABEL`]) with one `Terminal` node per block region on screen,
//! named [`ROWS_LABEL`], whose value is the text of the rows **on screen**, at most
//! [`REGION_TEXT_MAX_ROWS`](crate::terminal::REGION_TEXT_MAX_ROWS) rows and
//! [`REGION_TEXT_MAX_BYTES`](crate::terminal::REGION_TEXT_MAX_BYTES) bytes (the same bound
//! holds for the alt screen, named [`ALT_SCREEN_LABEL`]); then each block header with its
//! actions (the chrome's nodes); then the status line (a status, or an alert for a failure)
//! and the "jump to bottom" button.

mod cache;
mod chrome;
mod convert;
mod element;
mod frame;
mod geometry;
mod options;
mod transport;
mod view;

pub use cache::{rows_id, tail_rows_id};
pub use chrome::{
    ALT_SCREEN_LABEL, JUMP_LABEL, LIST_LABEL, ROWS_LABEL, TERMINAL_LABEL, alt_screen_id,
    block_notes, chrome_id, jump_id, notes_id, preedit_id, root_id, status_id, sync_text,
    terminal_id, trust_status_id, verification_lost_text,
};
pub use convert::PLACEHOLDER_MARK;
pub use frame::{FrameBlock, FrameRecord, FrameRows};
pub use options::{SessionViewOptions, SessionViewStats};
pub use transport::{SessionMessage, SessionRequest, SessionTransport};
pub use view::{
    ALT_SCREEN_CONTEXT, FocusBlocks, FocusNext, FocusPrevious, FocusTerminal, KEY_CONTEXT,
    PendingPaste, ScrollPageDown, ScrollPageUp, ScrollToBottom, ScrollToTop, SessionView,
    SessionViewEvent, default_key_bindings,
};
