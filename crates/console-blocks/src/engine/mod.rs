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
//! * Sleep until [`next_deadline`](SessionEngine::next_deadline) or until bytes arrive,
//!   never poll; when the deadline passes call [`tick`](SessionEngine::tick).
//! * The child exited or the PTY was lost: after the last byte call
//!   [`session_ended`](SessionEngine::session_ended).
//! * To hold a memory budget (spec §5.6): [`memory`](SessionEngine::memory) and
//!   [`evict`](SessionEngine::evict).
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
//! alt-screen context (spec §5.7). When another region takes over:
//!
//! 1. the rows on the grid go to the old owner's [`RowStore`] (rows that scrolled off before
//!    went there as they left), and
//! 2. the grid is **cleaned**: blank, cursor at row 0, column 0, full scroll region, origin
//!    mode off.
//!
//! So every region starts on a fresh screen and no cursor movement can reach an earlier
//! block (spec §5.5 item 2), and a closed block's store is never written again (spec §5.3).
//!
//! **Carry-over.** Because the screen is the same one, everything a real terminal keeps
//! across a prompt is kept here too, with no list to maintain: bracketed paste, mouse modes
//! and encodings, focus reporting, the kitty keyboard flags *and their stack*, application
//! cursor and keypad modes, the pen (SGR state), character sets, tab stops, auto-wrap,
//! insert mode, cursor shape and visibility, the parser's position inside a sequence. The
//! alternative, a new screen per block with a replay of [`VtScreen::modes`], would lose
//! what that struct does not carry (pen, kitty stack, character sets, cursor style).
//!
//! The cleaning is done with seven standard sequences fed to the screen between two
//! program sequences: `DECSC`, `SGR 0`, `DECSTBM` (full), `ED 2`, `DECRC`, `DECRST 6`,
//! `CUP`. The pen is set aside around the erase so that the erase does not paint the pen's
//! background into the new region. Two things are deliberately not carried: the scroll
//! region and origin mode (they describe the old region's grid), and the program's saved
//! cursor (`DECSC` slot), which pointed into the old region.
//!
//! **Which rows a block keeps.** While a block owns the grid its rows are its history plus
//! the grid down to the cursor's row. When it gives the grid up, blank rows from the cursor's
//! row down are trimmed; blank rows above the cursor stay, since the program wrote those
//! lines. Rows reach the store with the soft-wrap flags the screen reported. A soft-wrapped
//! last row leaves its logical line open in the store, which is right while the rest of the
//! line is still on the screen; when it is not, the engine calls [`RowStore::seal`]: at
//! every hand-over, when a block closes, and when a clear erases the screen under a block
//! that stays open. Row numbers in events and of the cursor are always the store's
//! `row_count` at the PTY width plus the grid, never a count of appended rows.
//!
//! **A region opens with its first loud byte.** Bytes that can neither change a cell nor
//! move the cursor (mode switches, SGR, queries, titles and other string sequences, `BEL`)
//! are applied to the screen at once but do not open a `Prompt` or `GenericOutput` block
//! when none is open: they are counted with the next loud byte, or with no block if a
//! marker or an alt-screen switch comes first. Shells set bracketed paste before every
//! prompt, and a pseudoconsole sets modes at start-up; neither creates an empty block
//! (spec §5.3 "ConPTY caveat" item 3). The rule depends on the byte stream only.
//!
//! **Nested shells.** When segmentation starts or ends a shell context (spec §5.4 rule 3),
//! the owner hands the grid over although its block stays open: its rows are stored, and if
//! it receives output again later it continues on a clean grid.
//!
//! **Idle split.** Without integration a block is split after the idle period (spec §5.4).
//! If the stream stopped inside an escape sequence or a UTF-8 character, the split waits
//! for its last byte, so that no character is torn between two blocks.
//!
//! # Clear (spec §5.5 item 4, ADR-021 §3)
//!
//! ED 2, ED 3, and RIS are found at their final byte and reported to segmentation *before*
//! that byte reaches the screen:
//!
//! * the block closes (no integration, or between commands): its rows are stored first, so
//!   earlier content stays reachable;
//! * during a command, or at the prompt: the block stays and its screen is erased. Rows the
//!   erase itself pushes out are dropped, whatever the VT library does with them. ED 3
//!   during a command also clears that block's store;
//! * [`EventKind::ScrollBlockToTop`] names the block the view should start at: the open
//!   prompt, or the next region that opens.
//!
//! The `draws` hint for "`clear` typed as a command" is taken from the screen: while a
//! clear is pending, the engine stops after every byte that can write a cell and looks at
//! the cursor's row. `cursor_at_line_start` is the screen's cursor column.
//!
//! # Alt screen (spec §5.7)
//!
//! DECSET/DECRST 47, 1047, and 1049 are found at their final byte. The screen switches
//! grids itself; the engine remembers the primary grid's rows for the owner (so the block
//! can be read, and can close, while a full-screen program runs), tells segmentation, and
//! from then on routes bytes to the alt-screen context. No row of the alternate grid ever
//! reaches a store.
//!
//! # Events
//!
//! Every call appends [`EngineEvent`]s in the order things happened. Structural events
//! (blocks, alt screen, scroll, title, cwd, notifications, diagnostics) depend on the byte
//! stream only. The *change hints* [`EventKind::RowsChanged`],
//! [`EventKind::AltScreenRowsChanged`], [`EventKind::ModesChanged`], and
//! [`EventKind::Bell`] are coalesced: at most one per block per call, so their number
//! depends on how the stream is cut into calls. During a synchronized update (DEC 2026) the
//! two row hints wait until the update ends or [`EngineConfig::sync_timeout`] passes
//! (spec §5.5 item 7); a block that closes meanwhile reports its rows first.
//!
//! # Bounds (spec §5.6, §6.4)
//!
//! * **Work per `feed` call.** Input is taken in slices of [`FEED_SLICE`] bytes until
//!   [`EngineConfig::max_bytes_per_step`] work units are used: one unit per byte, plus
//!   `cols × rows / 16 + 64` for every hand-over of the grid. A call therefore overshoots
//!   by less than one slice.
//! * **Memory.** Besides the document and the stores the engine holds: the scanner's
//!   pending sequence (payload limit plus 16 bytes), one OSC string prefix and the title
//!   stack ([`MAX_TITLE_BYTES`] bytes, 17 titles of at most 1,024 characters), one copy of
//!   the primary grid while the alternate grid is shown, and the rows one escape sequence
//!   can scroll off. None of it grows with the stream. The document grows by one entry per
//!   block and a block needs at least three input bytes; the stores hold what scrolled off.
//!   One `CSI 9999 S` pushes a whole screen of blank rows into history, so a store must be
//!   compact for blank rows and the daemon must hold the session budget with
//!   [`SessionEngine::evict`].
//! * **No panic** on any byte sequence; no reply but those of the VT adapter's policy
//!   (spec §13.2).
//!
//! # Requested from `console-terminal`
//!
//! [`VtScreen`] applies bytes but does not say where in the stream things happen, so the
//! engine runs a second, small parser over the same bytes (`watch.rs`) and cleans the grid
//! with escape sequences. These additions to the trait would replace both:
//!
//! ```text
//! /// What `feed` stopped in front of. The sequence's final byte is the next byte.
//! enum ScreenStop { AltScreen { enter: bool }, Clear { scrollback: bool }, Reset }
//! /// Things that happened inside the consumed bytes, in order.
//! enum ScreenNote { Title(Option<String>), TitlePushed, TitlePopped, Bell }
//! struct Fed { consumed: usize, stop: Option<ScreenStop>,
//!              moved_or_wrote: bool,   // not only modes, pen, queries, strings ("loud")
//!              wrote_cell: bool }      // a visible character cell was written ("draws")
//!
//! fn feed(&mut self, bytes: &[u8]) -> Fed;       // also returns before such a final byte
//! fn feed_final(&mut self, byte: u8);            // lets the stopped sequence happen
//! fn take_notes(&mut self) -> Vec<ScreenNote>;
//! /// Primary grid blank, cursor home, full scroll region, origin mode off. Modes, pen,
//! /// character sets, tab stops, and the saved cursor are untouched. Not during a sequence.
//! fn clean_primary(&mut self);
//! fn at_sequence_boundary(&self) -> bool;        // between sequences and characters
//! ```

mod inner;
mod marker;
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

pub use marker::{CommandText, MarkerVerifier, RejectAll, VerifiedEvent, VerifiedMarker};
pub use watch::MAX_TITLE_BYTES;

/// Size of the slices [`SessionEngine::feed`] takes its input in.
pub const FEED_SLICE: usize = 1024;

/// OSC numbers the engine asks the scanner for besides the standard ones: OSC 9 (working
/// directory `9;9`, progress `9;4`, notifications) and OSC 777 (notifications).
const EXTRA_OSC: [u32; 2] = [9, 777];

const CAN: u8 = 0x18;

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
    /// Work one [`SessionEngine::feed`] call does at most, in bytes; see "Bounds" in the
    /// module documentation. Default 64 KiB.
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
        Ok(Self { scanner, inner })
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
        let Self { scanner, inner } = self;
        replies.append(&mut inner.late_replies);
        if bytes.is_empty() {
            return 0;
        }
        inner.note_output(now);
        let mut cx = Cx { now, events, replies };
        let budget = inner.step_budget();
        let mut used = 0;
        let mut work = 0;
        while used < bytes.len() && work < budget {
            let len = (bytes.len() - used).min(FEED_SLICE).min(budget - work);
            inner.extra_work = 0;
            let mut chunks = scanner.feed(&bytes[used..used + len]).peekable();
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
            work = work.saturating_add(len).saturating_add(inner.extra_work);
        }
        inner.finish_call(&mut cx);
        used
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
    /// verified channel), with its trust label.
    pub fn cwd(&self) -> Option<Labeled<&str>> {
        self.inner.segmenter().cwd()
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
