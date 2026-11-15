//! The session engine: PTY output bytes in, block document changes out (spec §5.3, §5.5,
//! §5.6, §5.7, §6.4, §13.2).
//!
//! [`SessionEngine`] joins the parts of the pipeline in spec §5.3:
//!
//! ```text
//! PTY bytes ─▶ MarkerScanner ─┬─ markers ─▶ Segmenter ─▶ Document ─▶ EngineEvent (ordered)
//!                             └─ VT bytes ─▶ VtScreen ─┬─ scrolled rows ─▶ RowStore per block
//!                                                      └─ query replies ─▶ back to the PTY
//! ```
//!
//! It is sans-I/O and single-threaded: no clock, no thread, no file, no socket. The daemon's
//! session worker owns one engine per session and drives it. A [`VtScreen`] is not `Send`, so
//! neither is the engine (ADR-011 decision 6).
//!
//! # How the worker drives it
//!
//! * PTY bytes arrived: call [`feed`](SessionEngine::feed) in a loop until it has consumed
//!   them all, giving other sessions a turn between calls (spec §6.4). Write `replies` to
//!   the PTY at once: ConPTY waits for the answer to `CSI 6n` after a resize.
//! * The client changed size: resize the PTY, then call [`resize`](SessionEngine::resize).
//!   When the PTY *width* changed, tell every subscriber to lay closed blocks out again:
//!   closed blocks get no `RowsChanged`, because their content did not change, only the
//!   width they are read at.
//! * `resize`, `tick`, and `session_ended` have no reply buffer. If one of them makes the
//!   screen answer, the bytes come out of the next `feed` call; `feed(&[], ..)` does nothing
//!   but hand them over, so call it after `resize` when no output is at hand.
//! * Sleep until [`next_deadline`](SessionEngine::next_deadline) or until bytes arrive,
//!   never poll; when the deadline passes call [`tick`](SessionEngine::tick).
//! * The child exited or the PTY was lost: after the last byte call
//!   [`session_ended`](SessionEngine::session_ended).
//! * To hold a memory budget (spec §5.6): [`memory`](SessionEngine::memory) and
//!   [`evict`](SessionEngine::evict).
//! * On [`EventKind::VerificationLost`] with a reason that
//!   [withdraws labels](VerificationLoss::withdraws_labels), publish one document-wide
//!   change (protocol `DocumentOp.verification_lost`): no block gets an event or a new
//!   revision for it. With the reason `Revoked` no label changed, so publish no relabel.
//!
//! ```
//! use console_blocks::engine::{EngineConfig, RejectAll, SessionEngine};
//! use console_blocks::SimpleRowStore;
//! use console_domain::{BlockId, DocumentId, ResourceId, Timestamp};
//! use console_terminal::DefaultScreen;
//!
//! let mut engine: SessionEngine<DefaultScreen, SimpleRowStore> = SessionEngine::new(
//!     ResourceId::new(),
//!     DocumentId::new(),
//!     EngineConfig::default(),
//!     Box::new(RejectAll),
//!     BlockId::new,
//! )?;
//! let (mut events, mut replies) = (Vec::new(), Vec::new());
//! let mut bytes: &[u8] = b"\x1b]133;A\x07$ \x1b]133;C\x07hello\r\n\x1b]133;D;0\x07";
//! while !bytes.is_empty() {
//!     let used = engine.feed(bytes, Timestamp(0), &mut events, &mut replies);
//!     bytes = &bytes[used..];
//! }
//! let output = engine.document().blocks().last().expect("an output block").envelope.id;
//! let rows = engine.rows(output, 80, 0, 10).expect("the block exists");
//! assert_eq!(rows[0].text, "hello");
//! # Ok::<(), console_blocks::engine::EngineError>(())
//! ```
//!
//! # One screen, one owner (spec §5.5 item 1)
//!
//! A session has **one** VT screen for its whole life. Its primary grid shows the region
//! that receives output right now, the *owner*; its alternate grid is the session's
//! alt-screen context (spec §5.7). When another region takes over (a *hand-over*):
//!
//! 1. the rows on the grid go to the old owner's [`RowStore`] (rows that scrolled off before
//!    went there as they left), and
//! 2. the grid is **cleaned**.
//!
//! So every region starts on a fresh screen and no cursor movement can reach an earlier
//! block (spec §5.5 item 2), and a closed block's store is never written again (spec §5.3).
//!
//! ## What a region boundary resets, and what persists
//!
//! The cleaning is done with eight standard sequences fed to the screen between two program
//! sequences: `DECSC`, `SGR 0`, `DECSTBM` (full), `ED 2`, `DECRC`, `DECRST 6`, `CUP`,
//! `DECSC`. The pen is set aside around the erase so that the erase does not paint the pen's
//! background into the new region.
//!
//! **Reset** at every boundary:
//!
//! * the grid: blank, in the default background;
//! * the cursor position: row 0, column 0, no pending wrap;
//! * the scroll region (full) and origin mode (off): they describe the old region's grid;
//! * the program's **saved-cursor slot** (`ESC 7`, `CSI s`, `CSI ? 1048 h`): it now holds
//!   row 0, column 0 and the pen and character sets in force at the boundary. `ESC 8` in the
//!   next region, before that region saved anything itself, therefore moves the cursor to
//!   the region's top-left corner and re-applies that pen; it cannot jump to a position of
//!   the old region.
//!
//! **Persists**, because the screen is the same one (nothing is replayed, so nothing can be
//! forgotten): bracketed paste; mouse tracking and encoding; focus reporting; application
//! cursor keys and keypad; the kitty keyboard flags *and their stack*; the pen (SGR colours
//! and attributes) and an open OSC 8 hyperlink; the character sets G0–G3 and the active one
//! (SO/SI); tab stops; insert mode (IRM); new-line mode (LNM); auto-wrap (DECAWM); cursor
//! visibility (DECTCEM) and style (DECSCUSR); the title and the title stack; a synchronized
//! update that is open; the parser's position inside a sequence.
//!
//! **Known difference: REP.** `CSI b` repeats the last printed character, and the VT
//! library keeps that character across everything, a full reset included; no sequence
//! clears it. A REP that is the first thing in a region repeats the last character of the
//! region before, as it would on a terminal with one screen.
//!
//! ## Which rows a block keeps
//!
//! While a block owns the grid its rows are its history plus the grid down to the cursor's
//! row. At a hand-over, blank rows from the cursor's row down are trimmed; blank rows above
//! the cursor stay, since the program wrote those lines. Rows reach the store with the
//! soft-wrap flags the screen reported. A soft-wrapped last row leaves its logical line open
//! in the store, which is right while the rest of the line is still on the screen; when it
//! is not, the engine calls [`RowStore::seal`]: at every hand-over, when a block closes, and
//! when a clear erases the screen under a block that stays open.
//!
//! ## When a region opens
//!
//! Bytes are classified by effect (`watch.rs`): *drawing* bytes can write a character cell
//! (a printable character, REP, DECALN); *touching* bytes change the grid or the cursor
//! (drawing bytes, BS, HT, LF, VT, FF, CR, cursor movement, erasing, scrolling, restoring
//! the cursor, origin and column mode, unknown sequences); the rest is *silent* (other
//! modes, SGR, queries, titles and other strings, `BEL`).
//!
//! A `Prompt` or `GenericOutput` region **opens with the first byte that leaves a cell
//! non-blank**. That is a drawing byte, unless what it draws is blank (a space in the
//! default colours), or a touching byte that paints the pen's background colour: an erase,
//! an insert, or a scroll while the pen has one (a coloured bar without a single character
//! is output). The watcher names the candidates and the screen decides: while no region is
//! open, the engine looks at the screen after every drawing byte and, while the pen may
//! have a background colour, after every touching byte. Bytes before the opening byte are applied to the screen at
//! once and are counted with it, so a cursor movement before the first character is in
//! effect for the region; rows that scroll off before it are blank and are dropped. If a
//! marker or an alt-screen switch comes first, those bytes belong to no block: nothing is
//! opened that would hold nothing, and if they touched the grid it is cleaned before a
//! region gets it. Shells set bracketed paste and move the cursor before every prompt, and
//! a pseudoconsole sets modes at start-up; none of that creates a block (spec §5.3 "ConPTY
//! caveat" item 3). A command's output region opens with the command and counts every byte.
//!
//! **Nested shells.** When segmentation starts or ends a shell context (spec §5.4 rule 3),
//! the owner hands the grid over although its block stays open: its rows are stored, and if
//! it receives output again later it continues on a clean grid.
//!
//! **Idle split.** Without integration a block is split after the idle period (spec §5.4).
//! If the stream stopped inside an escape sequence or a UTF-8 character, the split waits
//! for its last byte, so that no character is torn between two blocks.
//!
//! # Verification lost (ADR-008 Amendment B, ADR-021 amendment)
//!
//! Every OSC 7711 payload goes to the [`MarkerVerifier`], which answers
//! [`Verification::Verified`], `Rejected` (ignored with one diagnostic that carries nothing
//! of the payload), or `Poisoned` with a [`VerificationLoss`]. On `Poisoned` the engine
//!
//! * for the reasons `ConflictingHello` and `InvalidHello`
//!   ([`VerificationLoss::withdraws_labels`]) **withdraws the label from the whole document
//!   at once** ([`Document::revoke_verification`], O(blocks), once per session): every
//!   block that was `Verified` is `Unverified` from this revision on, closed blocks and
//!   the open ones included, and so is every command line, working directory, and exit
//!   code. Content, text, exit codes, lifecycles, and the blocks' own revisions stay as
//!   they are. Nothing the engine reports or holds afterwards is labelled `Verified`.
//!   For the reason `Revoked` the labels given so far stay: the session was trusted until
//!   verification ended;
//! * emits [`EventKind::VerificationLost`] with the reason, once: the first reason is the
//!   only one;
//! * never asks the verifier again: every later OSC 7711 is rejected;
//! * ends every shell context the way it ends when its shell is gone: a running command
//!   and its output close `Interrupted` with exit unknown, a prompt closes `Finished`.
//!   Open-channel contexts end too, since they sit above the verified shell. This step,
//!   and only this one, waits while the alt screen is shown, until it is left;
//! * goes on as a session without integration: output goes to `GenericOutput` blocks until
//!   OSC 133 markers start an unverified context (a shell that could not make a nonce
//!   announces itself with an invalid hello and reports this way from then on).
//!
//! # Clear (spec §5.5 item 4, ADR-021 §3)
//!
//! ED 2, ED 3, and RIS are found at their final byte and reported to segmentation *before*
//! that byte reaches the screen. RIS counts as ED 2. One case needs care: a RIS that also
//! ends the alt screen after the PTY shrank. Rows of the primary grid that no longer fit the
//! screen had left it for the VT library's scrollback, and the reset wipes that. They were
//! never erased as far as the user could see, so the engine keeps them from its own copy of
//! the primary grid: every row above the last screenful stays in the block.
//!
//! * The block closes (no integration, or between commands): its rows are stored first, so
//!   earlier content stays reachable.
//! * The block stays (during a command, or at the prompt): **ED 2 drops the visible rows it
//!   erases and keeps the block's history**, whatever the VT library does with erased rows;
//!   **ED 3 during a command also clears that block's history** and leaves its screen.
//! * [`EventKind::ScrollBlockToTop`] names the block the view should start at: the open
//!   prompt, or the next region that opens.
//!
//! The `draws` hint for "`clear` typed as a command" is taken from the screen: while a
//! clear is pending, the engine stops after every drawing byte and looks at the cursor's
//! row. `cursor_at_line_start` is the screen's cursor column.
//!
//! # Alt screen (spec §5.7)
//!
//! DECSET/DECRST 47, 1047, and 1049 are found at their final byte. The screen switches
//! grids itself; the engine remembers the primary grid's rows for the owner (so the block
//! can be read, and can close, while a full-screen program runs), tells segmentation, and
//! from then on routes bytes to the alt-screen context. No row of the alternate grid ever
//! reaches a store. Rows that leave the hidden primary grid when the PTY shrinks come out
//! when the alternate screen ends and go to the owner's history.
//!
//! # Events
//!
//! Every call appends [`EngineEvent`]s in the order things happened. Structural events
//! (blocks, alt screen, scroll, title, cwd, notifications, diagnostics) depend on the byte
//! stream only. The *change hints* [`EventKind::RowsChanged`],
//! [`EventKind::AltScreenRowsChanged`], [`EventKind::ModesChanged`], and
//! [`EventKind::Bell`] are coalesced: at most one per block per call, so their number
//! depends on how the stream is cut into calls.
//!
//! **A call that appends no event changed nothing [`document`](SessionEngine::document),
//! [`rows`](SessionEngine::rows), [`row_count`](SessionEngine::row_count),
//! [`cursor`](SessionEngine::cursor) or [`alt_screen_rows`](SessionEngine::alt_screen_rows)
//! show, except inside a synchronized update; a cursor move or visibility change comes with a
//! row hint** (STATUS F-62). "A call" is any of `feed`, `resize`, `tick` and `session_ended`;
//! diagnostics count as events. "Inside a synchronized update" means that the update was open
//! when the call began or is still open when it returns: its row hints wait (see below), the
//! other events do not. A row hint is `RowsChanged` for the block that owns the primary grid
//! and `AltScreenRowsChanged` while the alt screen is shown. So a subscriber may skip reading
//! the engine after a call that returned no event, and the session runtime does; the property
//! test `a_call_without_events_changes_nothing_a_client_can_read` checks it on arbitrary input.
//!
//! **What `RowsChanged` guarantees.** Its range is in rows at the PTY width. A client that
//! holds the rows of a block at the PTY width and, at every
//! `RowsChanged { block, first_row, row_count }`, replaces its rows from `first_row` on with
//! `rows(block, pty_cols, first_row, row_count)` holds exactly what a full read returns
//! after every call. The hint starts at the first row of the history's open logical line,
//! not at the first live row: that line's rows can still change (its last row's soft-wrap
//! flag when it is sealed, all of it after a resize). After [`SessionEngine::resize`] every
//! open block gets a hint from row 0; closed blocks get none, because their content is
//! final and a client lays it out at whatever width it shows.
//!
//! Read `RowsChanged { block, first_row, .. }` as: *discard what you hold of `block` from
//! `first_row` on, and read again from there to the end*. `row_count` is the length of that
//! tail when the event was made; a later event of the same call may supersede it.
//!
//! A subscriber that shows a block at **another width** than the PTY's cannot use
//! `first_row` as it is: rows are numbered at the PTY width. It needs the logical line the
//! row belongs to, which the engine does not report yet. It could do so cheaply, since it
//! already knows where the history's open line starts: the index of that logical line
//! (`RowStore::line_count` of the closed lines) next to `first_row`. Until then such a
//! subscriber re-reads the active block on every hint.
//!
//! During a synchronized update (DEC 2026) the two row hints wait until the update ends or
//! [`EngineConfig::sync_timeout`] passes, which `tick` and the start of every `feed` check
//! (spec §5.5 item 7); a block that closes meanwhile reports its rows first. Only the hints
//! wait: [`SessionEngine::rows`] always shows the screen as it is, in the middle of the
//! update too, so a subscriber that must not show half-drawn frames reads on hints only.
//!
//! # Bounds (spec §5.6, §6.4)
//!
//! **Work per `feed` call** is counted in units, charged when the work happens:
//!
//! * 1 per input byte;
//! * `cols / 16 + 1` per row that scrolls off, per sequence that edits one row, and per tab
//!   (a tab walks to the next stop, across the row once the stops are cleared);
//! * `cols × rows / 16 + 64` per hand-over step (reading the grid, cleaning it), per clear
//!   or reset, per alt-screen switch, per sequence that erases or moves the whole grid
//!   (ED, IL, DL, SU, SD, DECALN, column mode), and per look at the grid for cells that
//!   show (see "When a region opens");
//! * 1 per character a REP repeats.
//!
//! Input is taken one escape sequence at a time: a piece ends before the next `ESC` that
//! does not start an SGR sequence (those cost no more than their bytes), after
//! [`FEED_SLICE`] bytes, and early enough that its bytes cannot scroll the call over its
//! budget. A call returns when [`EngineConfig::max_bytes_per_step`] units are used and gives
//! the unconsumed rest back to the caller. It can exceed the budget only by what the one
//! sequence of its last piece costs: at most seven grid units (a marker that closes one
//! region and opens another, on top of a pending clean and a look at the grid), 65,535
//! repeated characters, and the rows one sequence can scroll off. [`SessionEngine::last_feed_work`] reports the
//! units of the last call.
//!
//! **Memory.** [`SessionEngine::memory`] reports three parts:
//!
//! * *transient*: the engine's own buffers. The scanner's pending sequence (payload limit
//!   plus 16 bytes), one OSC string prefix and the title stack ([`MAX_TITLE_BYTES`] bytes,
//!   17 titles of at most 1,024 characters), one copy of the primary grid while the
//!   alternate grid is shown, and the rows one escape sequence can scroll off. None of it
//!   grows with the stream;
//! * *document*: one entry per block, plus the command line and working directory of each
//!   command (each within [`SegLimits::max_payload_bytes`]). A block needs at least three
//!   input bytes (`x`, `ESC c`);
//! * *stores*: what scrolled off and what regions left behind. One input byte can put up to
//!   `max(1, rows / 7)` rows into a store (`CSI 9999 S` is seven bytes and scrolls a screen
//!   of blank rows; REP reaches `8,192 / cols` rows per byte), each of at most `cols` cells.
//!
//! The last two grow with the session, so the daemon holds the session budget with
//! [`SessionEngine::evict`], and a store must be compact for blank rows.
//!
//! **No panic** on any byte sequence; no reply but those of the VT adapter's policy
//! (spec §13.2).
//!
//! # Requested from `console-terminal`
//!
//! [`VtScreen`] applies bytes but does not say where in the stream things happen, so the
//! engine runs a second, small parser over the same bytes (`watch.rs`) and cleans the grid
//! with escape sequences. The screen's own parser already knows all of it; reporting it as
//! effects, after the fact, needs no look-ahead:
//!
//! ```text
//! /// Something the consumed bytes did, stamped with the offset (within the bytes of this
//! /// `feed` call) of the last byte of the sequence that did it.
//! enum ScreenNote {
//!     /// DECSET/DECRST 47, 1047, 1049 changed the grid. While the alternate grid is shown,
//!     /// `primary_row` and `primary_cursor` still read the hidden primary grid.
//!     AltScreen { entered: bool },
//!     /// ED 2 or ED 3 on the primary grid. `erased` holds the visible rows ED 2 removed,
//!     /// top first, trimmed like harvested rows; they are not put into scrolled rows.
//!     Cleared { scrollback: bool, erased: Vec<Row>, cursor: CursorState },
//!     /// RIS. `erased` as above; `was_alt` if it also ended the alternate screen.
//!     Reset { erased: Vec<Row>, cursor: CursorState, was_alt: bool },
//!     Title(Option<String>),      // OSC 0/2 and the title stack, already sanitised
//!     Bell,
//! }
//! /// `feed` returns right after a sequence that raised `AltScreen`, `Cleared`, or `Reset`
//! /// (as it does at `MAX_PENDING_ROWS`), so the caller can act before the next byte.
//! fn feed(&mut self, bytes: &[u8]) -> Fed;
//! struct Fed { consumed: usize, touched: bool, drew: bool }   // by effect, as in watch.rs
//! fn take_notes(&mut self) -> Vec<(usize, ScreenNote)>;
//! fn primary_row(&self, row: u16) -> Row;
//! fn primary_cursor(&self) -> CursorState;
//! /// Between sequences only (`at_sequence_boundary`). Primary grid blank in the default
//! /// background, cursor at row 0 column 0, full scroll region, origin mode off, and the
//! /// REP character forgotten. The saved-cursor slot keeps its pen and character sets and
//! /// gets row 0, column 0. Everything else is untouched.
//! fn clean_primary(&mut self);
//! fn at_sequence_boundary(&self) -> bool;
//! ```

mod inner;
mod marker;
#[cfg(test)]
mod origin;
mod watch;

use std::time::Duration;

use console_domain::{
    BlockId, BlockKind, BlockLifecycle, DocumentId, TerminalSessionId, Timestamp, Trust,
};
use console_terminal::{
    Chunk, CursorState, MarkerScanner, MarkerSource, Modes, Row, ScanLimits, ScreenError,
    ScreenOptions, VtScreen,
};

use crate::action::{Labeled, SegDiagnostic, SegState};
use crate::document::{BlockEntry, Document, DocumentError};
use crate::input::SegLimits;
use crate::rows::RowStore;
use crate::segmenter::Segmenter;

use inner::{Cx, Inner};

pub use marker::{
    CommandText, MarkerVerifier, RejectAll, Verification, VerificationLoss, VerifiedEvent,
    VerifiedMarker,
};
pub use watch::MAX_TITLE_BYTES;

/// Largest piece of input [`SessionEngine::feed`] hands on at once.
pub const FEED_SLICE: usize = 1024;

/// OSC numbers the engine asks the scanner for besides the standard ones: OSC 9 (working
/// directory `9;9`, progress `9;4`, notifications) and OSC 777 (notifications).
const EXTRA_OSC: [u32; 2] = [9, 777];

const CAN: u8 = 0x18;
const ESC: u8 = 0x1b;

/// Length of the SGR sequence (`ESC [ parameters m`) that `bytes` starts with, if it starts
/// with a complete one. Only used to cut the input into pieces: what a sequence does is
/// decided by the parsers, not here.
fn sgr_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 3 || bytes[0] != ESC || bytes[1] != b'[' {
        return None;
    }
    // A plain loop: this runs for every sequence of coloured output.
    let mut at = 2;
    while at < bytes.len() {
        match bytes[at] {
            b'0'..=b'9' | b';' | b':' => at += 1,
            b'm' => return Some(at + 1),
            _ => return None,
        }
    }
    None
}

/// Settings of a [`SessionEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    /// PTY width in cells.
    pub cols: u16,
    /// PTY height in rows.
    pub rows: u16,
    /// Limits of the marker scanner (spec §5.4 rule 5).
    pub scan: ScanLimits,
    /// Limits of segmentation (spec §5.4 rule 5).
    pub seg: SegLimits,
    /// Options of the VT screen.
    pub screen: ScreenOptions,
    /// Longest time row changes are held back during a synchronized update. Default 150 ms
    /// (spec §5.5 item 7, tunable).
    pub sync_timeout: Duration,
    /// Idle time after which output without shell integration starts a new block. Default
    /// 30 min (spec §5.4, tunable).
    pub idle_timeout: Duration,
    /// Work one [`SessionEngine::feed`] call does at most, in units of one plain byte; see
    /// "Bounds" in the module documentation. Default 64 KiB.
    pub max_bytes_per_step: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            scan: ScanLimits::default(),
            seg: SegLimits::default(),
            screen: ScreenOptions::default(),
            sync_timeout: Duration::from_millis(150),
            idle_timeout: Duration::from_secs(30 * 60),
            max_bytes_per_step: 64 * 1024,
        }
    }
}

/// An engine could not be created.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// The VT backend could not create the session's screen.
    #[error(transparent)]
    Screen(#[from] ScreenError),
}

/// One change, in order (spec §5.3 "emits versioned document deltas").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineEvent {
    /// The engine revision this event produced. Every event but a diagnostic adds one, so
    /// revisions are strictly increasing; see [`SessionEngine::revision`].
    pub revision: u64,
    /// What changed.
    pub kind: EventKind,
}

/// What an [`EngineEvent`] reports. Read the new state from the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// A block was added at the end of the document.
    BlockOpened {
        /// The new block.
        id: BlockId,
        /// Its kind.
        kind: BlockKind,
        /// The command it belongs to, if any.
        parent: Option<BlockId>,
        /// Trust of the boundary that opened it (spec §5.4 rule 2).
        trust: Trust,
    },
    /// Command metadata of this block changed (command line, cwd, exit).
    BlockMetaChanged {
        /// The command block.
        id: BlockId,
    },
    /// The block closed. Its rows and metadata never change again (spec §5.3).
    BlockClosed {
        /// The block.
        id: BlockId,
        /// `Finished` or `Interrupted`.
        lifecycle: BlockLifecycle,
    },
    /// Change hint: at the PTY width, every row of `block` from `first_row` on may have
    /// changed, and the block now has `first_row + row_count` rows.
    RowsChanged {
        /// The block.
        block: BlockId,
        /// First row that may have changed.
        first_row: u64,
        /// Number of rows from there to the end of the block.
        row_count: u64,
    },
    /// The alt-screen context started or ended (spec §5.7).
    AltScreen {
        /// `true` while it is shown.
        active: bool,
    },
    /// Change hint: rows of the alt screen changed.
    AltScreenRowsChanged {
        /// First row that may have changed.
        first_row: u16,
        /// Number of rows.
        count: u16,
    },
    /// The view should jump so that this block starts at the top; earlier blocks stay
    /// (spec §5.5 item 4, Scenario M).
    ScrollBlockToTop {
        /// The block.
        id: BlockId,
    },
    /// Change hint: [`SessionEngine::modes`] changed.
    ModesChanged,
    /// [`SessionEngine::title`] changed (spec §8.1).
    TitleChanged,
    /// [`SessionEngine::cwd`] changed.
    CwdChanged,
    /// Change hint: the program rang the bell (spec §4.8).
    Bell,
    /// The program asked for a notification with OSC 9 or OSC 777 (spec §4.8, §8.1). The
    /// texts are free of control characters and within the scanner's payload limit.
    Notification {
        /// Title, for OSC 777.
        title: Option<String>,
        /// Text.
        body: String,
    },
    /// Progress report (OSC 9;4): `state` is 0 (none), 1 (normal), 2 (error),
    /// 3 (indeterminate), or 4 (paused).
    Progress {
        /// The state.
        state: u8,
        /// Percentage, at most 100.
        percent: Option<u8>,
    },
    /// The verifier gave up on the session (ADR-008 Amendment B): nothing more is verified.
    /// If the reason [withdraws labels](VerificationLoss::withdraws_labels), every block of
    /// the document, closed ones included, every command field, and the working directory
    /// have lost their `Verified` label with this event (ADR-021, amendment); block
    /// revisions do not change with it, so drop cached labels on this event. With the
    /// reason `Revoked` every label stays as it is. Emitted once; see "Verification lost"
    /// in the module documentation.
    VerificationLost {
        /// Why, as the verifier said.
        reason: VerificationLoss,
    },
    /// Console's shell integration announced itself on the verified channel (ADR-008 `H`).
    ShellHello {
        /// Shell name.
        shell: String,
        /// Version of the integration script.
        version: String,
    },
    /// Something was ignored or adjusted. For debug-level logging; carries no terminal text.
    Diagnostic(EngineDiagnostic),
}

/// A debug-level note (spec §5.4 rule 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineDiagnostic {
    /// From segmentation.
    Segmentation(SegDiagnostic),
    /// An OSC 7711 sequence without this session's nonce, or malformed. It was ignored and
    /// created nothing (ADR-008 §4).
    PrivateMarkerRejected,
    /// An intercepted sequence that means nothing to the engine: an OSC 133 kind it does not
    /// use, a malformed OSC 7, an unsupported OSC 9 or OSC 777 sub-command, an APC string.
    MarkerIgnored {
        /// What it was.
        source: MarkerSource,
    },
    /// An intercepted sequence over the payload limit was dropped (spec §5.4 rule 5).
    MarkerOversized {
        /// What it was.
        source: MarkerSource,
        /// Bytes dropped.
        dropped: usize,
    },
    /// The engine and the VT screen disagreed. The engine recovered; this is a defect to
    /// report.
    Desync(Desync),
}

/// What an [`EngineDiagnostic::Desync`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Desync {
    /// The screen changed between its grids at a sequence the engine did not see.
    AltScreen,
    /// The screen cleared its history at a sequence the engine did not see.
    HistoryCleared,
    /// Output was routed to a region that did not own the grid.
    Route,
    /// The document refused a segmentation action.
    Document,
    /// The screen did not consume input, or was not clean after cleaning.
    Screen,
}

/// Memory an engine holds, for the per-session budget (spec §5.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineMemory {
    /// Number of blocks in the document.
    pub blocks: usize,
    /// Bytes the document holds: its entries, its index, and the command lines and working
    /// directories of its commands.
    pub document_bytes: usize,
    /// Heap bytes all row stores report together.
    pub store_bytes: usize,
    /// Heap bytes of each block that has history, in document order, so that a retention
    /// policy can pick what to [`SessionEngine::evict`].
    pub block_store_bytes: Vec<(BlockId, usize)>,
    /// Heap bytes of the engine's own buffers; bounded, see "Bounds" in the module
    /// documentation. The VT screen's grid is not included.
    pub transient_bytes: usize,
}

/// The session engine; see the module documentation.
///
/// `V` is the VT backend, `S` the history of one block.
pub struct SessionEngine<V: VtScreen, S: RowStore + Default> {
    scanner: MarkerScanner,
    inner: Inner<V, S>,
    /// Work units of the last `feed` call.
    last_feed_work: usize,
}

impl<V: VtScreen, S: RowStore + Default> std::fmt::Debug for SessionEngine<V, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionEngine")
            .field("revision", &self.inner.revision())
            .field("blocks", &self.inner.document().len())
            .finish_non_exhaustive()
    }
}

impl<V: VtScreen, S: RowStore + Default> SessionEngine<V, S> {
    /// Creates the engine of one terminal session: an empty document, no integration, a
    /// blank screen of the configured size.
    ///
    /// `verifier` checks OSC 7711 payloads (ADR-008). `ids` supplies the id of every block,
    /// in order (ADR-021 §6): pass `BlockId::new`, or a recorded sequence for replay.
    pub fn new(
        session: TerminalSessionId,
        document: DocumentId,
        config: EngineConfig,
        verifier: Box<dyn MarkerVerifier>,
        ids: impl FnMut() -> BlockId + Send + 'static,
    ) -> Result<Self, EngineError> {
        let scanner = MarkerScanner::new(config.scan).with_extra_osc(&EXTRA_OSC);
        let segmenter = Segmenter::new(config.seg, ids);
        let inner = Inner::new(Document::new(document, session), segmenter, config, verifier)?;
        Ok(Self { scanner, inner, last_feed_work: 0 })
    }

    /// Processes the next PTY output bytes, in order (spec §5.3), and returns how many were
    /// consumed. Call again with the rest; one call does bounded work (spec §6.4, "Bounds"
    /// in the module documentation).
    ///
    /// Events are appended to `events` in order. `replies` receives the bytes to write to
    /// the PTY: answers of the VT adapter to queries, nothing else (spec §13.2).
    pub fn feed(
        &mut self,
        bytes: &[u8],
        now: Timestamp,
        events: &mut Vec<EngineEvent>,
        replies: &mut Vec<u8>,
    ) -> usize {
        let Self { scanner, inner, last_feed_work } = self;
        replies.append(&mut inner.late_replies);
        if bytes.is_empty() {
            return 0;
        }
        let mut cx = Cx { now, events, replies };
        inner.begin_feed(&mut cx);
        let budget = inner.step_budget();
        // What one byte can cost at most besides itself: a line feed that scrolls a row off
        // and whose new row is looked at, or a tab.
        let per_byte = 1 + 2 * inner.row_cost();
        let mut used: usize = 0;
        loop {
            let work = used.saturating_add(inner.work);
            if used == bytes.len() || work >= budget {
                break;
            }
            let rest = &bytes[used..];
            // A piece holds at most one escape sequence that can cost more than its bytes,
            // and its other bytes cannot use more than what is left of the budget. SGR
            // sequences cost nothing more, and coloured output is full of them, so a piece
            // runs on over those.
            let most = ((budget - work) / per_byte).clamp(1, FEED_SLICE).min(rest.len());
            let mut len = most;
            let mut from = 1;
            while let Some(next) = memchr::memchr(ESC, &rest[from..most]) {
                let at = from + next;
                match sgr_len(&rest[at..most]) {
                    Some(sgr) => from = at + sgr,
                    None => {
                        len = at;
                        break;
                    }
                }
            }
            let mut chunks = scanner.feed(&rest[..len]).peekable();
            while let Some(chunk) = chunks.next() {
                match chunk {
                    Chunk::Vt(vt) => {
                        // The scanner's stand-in for a removed sequence is not a byte of
                        // the stream. It goes to the screen that was active before the
                        // marker, which is the screen as it is now.
                        let stand_in =
                            vt == [CAN] && matches!(chunks.peek(), Some(Chunk::Marker(_)));
                        inner.on_vt(vt, !stand_in, &mut cx);
                    }
                    Chunk::Marker(marker) => inner.on_marker(marker, &mut cx),
                }
            }
            used += len;
        }
        inner.finish_call(&mut cx);
        *last_feed_work = used.saturating_add(inner.work);
        used
    }

    /// Work units the last [`feed`](Self::feed) call used; see "Bounds" in the module
    /// documentation. For fairness accounting and tests.
    pub fn last_feed_work(&self) -> usize {
        self.last_feed_work
    }

    /// The PTY was resized. The active region's screen reflows by the VT library's rules,
    /// the alt screen is not reflowed, and closed blocks are untouched: their stores lay
    /// rows out at any width on demand (spec §5.5 item 6).
    pub fn resize(&mut self, cols: u16, rows: u16, now: Timestamp, events: &mut Vec<EngineEvent>) {
        let mut replies = Vec::new();
        self.inner.resize(cols, rows, &mut Cx { now, events, replies: &mut replies });
        self.inner.keep_late_replies(replies);
    }

    /// Time-driven work: ends a synchronized update that lasted longer than
    /// [`EngineConfig::sync_timeout`], and splits output without integration after
    /// [`EngineConfig::idle_timeout`]. Calling it early or late is harmless.
    pub fn tick(&mut self, now: Timestamp, events: &mut Vec<EngineEvent>) {
        let mut replies = Vec::new();
        self.inner.tick(&mut Cx { now, events, replies: &mut replies });
        self.inner.keep_late_replies(replies);
    }

    /// When [`tick`](Self::tick) has something to do next, if ever. It changes only in
    /// `feed`, `tick`, and `session_ended`, so the caller can sleep until then (M-07).
    pub fn next_deadline(&self) -> Option<Timestamp> {
        self.inner.next_deadline()
    }

    /// The child exited or the PTY was lost. Call it after the last byte: an unterminated
    /// marker sequence becomes plain output (spec §5.3: no byte is dropped), every block
    /// closes, and the alt-screen context ends.
    pub fn session_ended(&mut self, now: Timestamp, events: &mut Vec<EngineEvent>) {
        let mut replies = Vec::new();
        let mut cx = Cx { now, events, replies: &mut replies };
        let tail = self.scanner.finish();
        self.inner.on_vt(&tail.vt, true, &mut cx);
        if let Some(marker) = tail.oversized {
            self.inner.on_marker(marker, &mut cx);
        }
        self.inner.end(&mut cx);
        self.inner.keep_late_replies(replies);
    }

    /// The session's block document.
    pub fn document(&self) -> &Document {
        self.inner.document()
    }

    /// The revision of the last event; it grows by one with every event but a diagnostic,
    /// and with every eviction.
    pub fn revision(&self) -> u64 {
        self.inner.revision()
    }

    /// Rows `[first, first + max)` of a block: its history laid out `cols` wide by its
    /// store, then, while the block owns the screen, the screen's rows at the PTY width.
    /// `None` if the block is not in the document. A `Command` block has no rows.
    pub fn rows(&mut self, block: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>> {
        self.inner.block_rows(block, cols, first, max)
    }

    /// Number of rows [`rows`](Self::rows) can return for `block` at `cols`.
    pub fn row_count(&mut self, block: BlockId, cols: u16) -> Option<u64> {
        self.inner.row_count(block, cols)
    }

    /// The cursor of the region that owns the screen: the block, the cursor's row within
    /// that block at the PTY width, and its state. `None` while the alt screen is shown and
    /// while no region owns the screen.
    pub fn cursor(&mut self) -> Option<(BlockId, u64, CursorState)> {
        self.inner.cursor()
    }

    /// The row of the cursor's block, at the PTY width, at which the live screen begins
    /// (spec §5.7, §7.4; contract C-1.6 `Cursor.screen_first_row`): the region's origin
    /// (ADR-022). The block's rows are its history followed by the screen's rows from the
    /// top, so screen row `k` is this row plus `k`, and the cursor's row in
    /// [`cursor`](Self::cursor) is this row plus the screen cursor's row: never less than
    /// this row. It counts the history only, so blank rows at the bottom of the screen, a
    /// clear (ED 2 keeps the history, ED 3 empties it), a resize (the history is laid out at
    /// the new width), and a block shorter than the screen all give the exact row. `None`
    /// exactly when [`cursor`](Self::cursor) is.
    pub fn screen_first_row(&mut self) -> Option<u64> {
        self.inner.screen_first_row()
    }

    /// The rows of the alt screen while it is active (spec §5.7).
    pub fn alt_screen_rows(&self) -> Option<Vec<Row>> {
        self.inner.alt_rows()
    }

    /// The cursor of the alt screen while it is active.
    pub fn alt_screen_cursor(&self) -> Option<CursorState> {
        self.inner.alt_cursor()
    }

    /// The terminal modes input encoding needs (spec §5.7). They belong to the session and
    /// outlive blocks.
    pub fn modes(&self) -> Modes {
        self.inner.modes()
    }

    /// The session title set with OSC 0 or OSC 2: no control characters, at most 1,024
    /// characters (spec §8.1).
    pub fn title(&self) -> Option<&str> {
        self.inner.title()
    }

    /// The innermost shell's working directory as it reported it (OSC 7, OSC 9;9, or the
    /// verified channel), with its trust label, which is `Unverified` once verification is
    /// lost.
    pub fn cwd(&self) -> Option<Labeled<&str>> {
        self.inner.cwd()
    }

    /// The segmentation state (spec §5.4).
    pub fn segmentation(&self) -> SegState {
        self.inner.segmenter().state()
    }

    /// Current PTY size as `(cols, rows)`, after the VT backend's limits.
    pub fn size(&self) -> (u16, u16) {
        self.inner.size()
    }

    /// The history of a block, if it has any rows.
    pub fn store(&self, block: BlockId) -> Option<&S> {
        self.inner.store(block)
    }

    /// Memory held, for the session budget (spec §5.6).
    pub fn memory(&self) -> EngineMemory {
        let block_store_bytes = self.inner.store_bytes();
        EngineMemory {
            blocks: self.inner.document().len(),
            document_bytes: self.inner.document_bytes(),
            store_bytes: block_store_bytes.iter().map(|(_, bytes)| bytes).sum(),
            block_store_bytes,
            transient_bytes: self.inner.transient_bytes() + self.scanner.buffered(),
        }
    }

    /// Removes a closed block, its descendants, and their histories, for retention policies
    /// (spec §5.6 budgets, ADR-021 §5). Returns the removed entries in document order.
    pub fn evict(&mut self, block: BlockId) -> Result<Vec<BlockEntry>, DocumentError> {
        self.inner.evict(block)
    }
}
