//! Data types of the document model: what the UI reads and what it must send.

use std::borrow::Cow;
use std::ops::Range;
use std::time::Duration;

use console_domain::{
    BlockId, BlockKind, BlockLifecycle, CommandMeta, EnvPath, IdError, Timestamp, Trust,
};
use console_protocol::pb;

/// Longest block kind id kept, in bytes. A longer id is cut and the block is marked
/// [`Truncated::kind`].
pub const MAX_KIND_ID_BYTES: usize = 128;
/// Longest command text kept, in bytes. A longer one is cut and the block is marked
/// [`Truncated::command`].
pub const MAX_COMMAND_BYTES: usize = 64 * 1024;
/// Longest working-directory path (and WSL distribution name) kept, in bytes. A longer one is
/// dropped, not cut (a cut path names another directory), and the block is marked
/// [`Truncated::cwd`].
pub const MAX_PATH_BYTES: usize = 4096;
/// Longest fallback text kept for a block, in bytes (contract C-1.5: "at most 4,096 bytes").
/// A longer one is cut on a character boundary and the block is marked
/// [`Truncated::fallback_text`].
pub const MAX_FALLBACK_TEXT_BYTES: usize = 4096;
/// Most bytes one row may hold: its text plus 20 bytes per style run. A row with more is
/// refused, in a block and on the alt screen alike.
///
/// The limit covers the worst row a terminal can legitimately produce: 1,000 columns, every
/// cell with a style of its own (1,000 runs × 20 bytes = 20,000 bytes) and 45 bytes of text
/// (a long emoji sequence with combining marks) in every cell (45,000 bytes), together
/// 65,000 bytes.
pub const MAX_ROW_BYTES: usize = 64 * 1024;
/// Most rows an alt screen may have. The grid is allocated in full when the alt screen is
/// entered. With [`MAX_ROW_BYTES`] this bounds the alt screen to about 64 MiB; a screen of
/// 60 × 240 plain cells takes about 20 KiB.
pub const MAX_ALT_SCREEN_ROWS: u32 = 1024;
/// How long the view waits before it asks again for a chunk whose fetch brought nothing,
/// while the block's revision and row count stay the same. Doubles with every further
/// fruitless fetch of the chunk.
pub const FETCH_RETRY_BASE: Duration = Duration::from_millis(500);
/// The longest such wait.
pub const FETCH_RETRY_MAX: Duration = Duration::from_secs(30);
/// The widest layout the view asks for, in columns. The daemon clamps a wider request to
/// this width (contract C-1.4: "widths above 1,000 are clamped to 1,000"), so a view that
/// asked for more would believe its rows were laid out for a width they are not.
/// [`DocumentView::cols`](super::DocumentView::cols) is never above it.
pub const MAX_COLS: u32 = 1_000;
/// How often a daemon may start a snapshot over (page 0 again while pages are pending,
/// contract C-1.4) before the view refuses the response with
/// [`ViewError::SnapshotRestarts`]. Counted per snapshot being collected: from zero again
/// once a snapshot was installed or a replay taken (a resync of a live view starts a count of
/// its own) and after [`DocumentView::connection_reset`](super::DocumentView::connection_reset).
///
/// A daemon starts over when the snapshot cannot be finished (the deltas after it left the
/// delta log, a block it had not sent yet was removed, or its resources for the snapshot
/// were reclaimed), and promises at most three first pages per request from what the
/// document does. This many in a row mean that the snapshot is not converging; the bound
/// is on the work a daemon can ask for, since what the view holds is one snapshot's pages at
/// most whatever the number.
pub const MAX_SNAPSHOT_RESTARTS: u32 = 32;

/// Tunable bounds of one [`DocumentView`](super::DocumentView) (spec §5.6 "Budgets").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewLimits {
    /// Most bytes of row data kept in memory (spec §5.6: "the GUI never needs a whole history
    /// in memory"). Rows wanted by the current frame are never evicted; everything else is
    /// evicted until the cache is within this bound. Only when the rows on screen alone are
    /// larger does the cache exceed it (see [`MemoryReport::row_cache_pinned_bytes`]).
    pub row_cache_bytes: usize,
    /// Rows per cache chunk, and the most rows one `BlockRowsRequest` asks for. Fetches are
    /// aligned to chunks of this size. Zero is raised to 1; values above 65,536 are lowered.
    pub fetch_chunk_rows: u32,
    /// Blocks subscribed on each side of the visible range (spec §6.5 "the block ID range
    /// plus a margin"). Half of it is the hysteresis band of the window.
    pub margin_blocks: usize,
    /// Most `BlockRowsRequest`s awaiting their response at any time.
    pub max_inflight_fetches: usize,
    /// A closed block with more rows than this is shown collapsed to a head and a tail
    /// preview (spec §4.6: 5,000, tunable) unless the user chose otherwise with
    /// [`DocumentView::set_collapsed`](super::DocumentView::set_collapsed).
    pub collapse_limit_rows: u64,
    /// Rows of the head preview of a collapsed block.
    pub collapse_head_rows: u64,
    /// Rows of the tail preview of a collapsed block.
    pub collapse_tail_rows: u64,
    /// Most blocks a document may have. A snapshot announcing more, and a delta opening
    /// more, is refused. Block metadata is kept for every block: 355 bytes each as measured
    /// (index entry included), so about 89 MiB at the default of 262,144 blocks.
    pub max_blocks: usize,
    /// Most bytes all blocks together may hold in strings (kind ids, command text, working
    /// directories, fallback texts) and command metadata. A block that would take the total
    /// past this keeps its identity and counts but loses its command text, working
    /// directory, and fallback text, and is marked [`Truncated`]. Kind ids (at most
    /// [`MAX_KIND_ID_BYTES`] each) are always kept.
    pub block_string_bytes: usize,
}

impl Default for ViewLimits {
    fn default() -> Self {
        Self {
            row_cache_bytes: 8 * 1024 * 1024,
            fetch_chunk_rows: 256,
            margin_blocks: 32,
            max_inflight_fetches: 4,
            collapse_limit_rows: 5_000,
            collapse_head_rows: 50,
            collapse_tail_rows: 50,
            max_blocks: 262_144,
            block_string_bytes: 32 * 1024 * 1024,
        }
    }
}

/// A cell colour (wire `Color`). `Default` is the theme's default colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ColorData {
    /// The theme default (the wire colour is absent).
    #[default]
    Default,
    /// A palette index.
    Indexed(u8),
    /// 24-bit red, green, blue.
    Rgb(u8, u8, u8),
}

/// A run of grid cells sharing one style (wire `StyleRun`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RunData {
    /// Width in grid columns. A wire value above `u16::MAX` is clamped.
    pub cells: u16,
    /// Foreground colour.
    pub fg: ColorData,
    /// Background colour.
    pub bg: ColorData,
    /// Attribute bits as on the wire: 1 bold, 2 italic, 4 underline, 8 strikethrough,
    /// 16 inverse, 32 dim, 64 hidden. Unknown bits are kept.
    pub attrs: u32,
    /// 0 = none; otherwise an id into the block's hyperlink table (OSC 8).
    pub hyperlink: u32,
}

/// One row of a terminal region (wire `Row`), independent of GPUI. The UI converts it to its
/// grid row type.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RowData {
    /// Grapheme clusters in column order; a wide cluster occupies two columns.
    pub text: String,
    /// Style runs in column order.
    pub runs: Vec<RunData>,
    /// True when the row continues on the next row without a line break.
    pub soft_wrapped: bool,
}

impl RowData {
    /// Heap bytes this row holds, as counted against [`ViewLimits::row_cache_bytes`].
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.text.capacity() + self.runs.capacity() * size_of::<RunData>()
    }
}

/// Shape of the terminal cursor (wire `CursorShape`). Unknown wire values read as `Block`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CursorShapeData {
    /// A full cell.
    #[default]
    Block,
    /// A vertical bar at the cell's leading edge.
    Bar,
    /// A line under the cell.
    Underline,
}

/// The terminal cursor of a block or of the alt screen (wire `Cursor`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CursorData {
    /// Column.
    pub col: u32,
    /// Row, in the same row space as the block's rows.
    pub row: u64,
    /// Shape.
    pub shape: CursorShapeData,
    /// False while the program hides the cursor.
    pub visible: bool,
    /// The row, in the same row space as `row`, at which the program's live screen begins
    /// in this block (contract C-1.6, spec §5.7, §7.4): rows from here on are the
    /// terminal's grid, rows before it the block's history. `None` when the daemon did not
    /// say (an older daemon) or said something past `row`, which the view drops and counts
    /// ([`ViewStats::dropped_screen_first_rows`]); the cursor is kept either way. Never
    /// greater than `row`.
    pub screen_first_row: Option<u64>,
}

/// Why the session lost its verified channel (wire `VerificationLostReason`, contract C-1.3;
/// ADR-008 Amendment B). Read it with
/// [`DocumentView::verification_lost`](super::DocumentView::verification_lost) to say why the
/// "verified" labels are gone (spec §5.2 "Provenance is visible").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VerificationLostReason {
    /// The daemon gave no reason, or one this build does not know (a newer daemon's).
    #[default]
    Unspecified,
    /// A second shell announcement arrived under the bootstrap token: two senders hold it and
    /// the daemon cannot tell which of them is the shell.
    ConflictingHello,
    /// The announcement under the bootstrap token was malformed or from an outdated script.
    InvalidHello,
}

/// What the view knows about one block: the daemon's `BlockInfo`, validated (spec §5.2
/// "Block envelope"). Command metadata is exactly what the daemon sent: nothing is inferred
/// (spec §5.4 rule 6) and provenance stays visible (spec §13.1). Trust is what the daemon
/// sent or less, never more: see [`BlockView::trust`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockView {
    /// Stable identity.
    pub id: BlockId,
    /// Parent block, for example the `Command` of a `TerminalOutput`.
    pub parent: Option<BlockId>,
    /// The kind, or `None` when this build does not know `kind_id`: the UI then shows an
    /// Error block with the fallback text (spec §5.2, §8.2).
    pub kind: Option<BlockKind>,
    /// The kind's stable id as received, for example `console.table`; at most
    /// [`MAX_KIND_ID_BYTES`].
    pub kind_id: Cow<'static, str>,
    /// Version of the payload schema for this kind.
    pub schema_version: u32,
    /// The label to show (spec §5.2, §5.4 rule 2). `Verified` only when the daemon said so
    /// and has not withdrawn it: an unknown wire value is `Unverified`, and once the session
    /// lost its verified channel
    /// ([`DocumentView::verification_lost`](super::DocumentView::verification_lost)) every
    /// block is `Unverified` whatever the daemon sends for it. The label can change while
    /// the revision stands: see
    /// [`DocumentView::trust_epoch`](super::DocumentView::trust_epoch). It is an attestation
    /// that can be withdrawn, never a permanent property (ADR-021): whatever acts on
    /// `Verified` reads it at the time it acts.
    pub trust: Trust,
    /// Lifecycle state.
    pub lifecycle: BlockLifecycle,
    /// When the block was opened.
    pub created_at: Timestamp,
    /// When the block last changed.
    pub updated_at: Timestamp,
    /// The block revision (spec §7.2 "revision keys").
    pub revision: u64,
    /// Number of logical lines.
    pub line_count: u64,
    /// Number of rows: at the PTY's width for the active block, at this view's width for a
    /// closed one. After a width change a closed block's count is the old width's until the
    /// daemon has sent the new one or the block's rows were fetched
    /// ([`DocumentView::layout_cols`](super::DocumentView::layout_cols)).
    pub row_count: u64,
    /// Execution metadata; only command blocks have it. The command text is at most
    /// [`MAX_COMMAND_BYTES`], the working directory at most [`MAX_PATH_BYTES`].
    pub command: Option<Box<CommandMeta>>,
    /// The cursor, on the block that holds it (the active region).
    pub cursor: Option<CursorData>,
    /// Which strings of this block are not what the daemon sent.
    pub truncated: Truncated,
    /// True when a field held a value this build cannot read: a lifecycle a newer daemon
    /// introduced, or command metadata that contradicts itself. The block is kept (with
    /// `kind == None`, lifecycle `Interrupted`, and the unreadable part left out) and the UI
    /// shows it as an Error block (spec §8.2): one block degrades, not the document.
    pub unreadable: bool,
}

/// Which strings of a block were cut or dropped ([`BlockView::truncated`]). The UI marks
/// such a block and must not offer a cut command for rerun or copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Truncated {
    /// The kind id was longer than [`MAX_KIND_ID_BYTES`] and was cut.
    pub kind: bool,
    /// The command text was longer than [`MAX_COMMAND_BYTES`] and was cut, or was dropped
    /// because the blocks' strings together exceeded [`ViewLimits::block_string_bytes`].
    pub command: bool,
    /// The working directory was longer than [`MAX_PATH_BYTES`], or the strings budget was
    /// exhausted: it was dropped.
    pub cwd: bool,
    /// The fallback text ([`DocumentView::fallback_text`](super::DocumentView::fallback_text))
    /// is not what the daemon sent: it was longer than [`MAX_FALLBACK_TEXT_BYTES`] and was
    /// cut, it held control characters that were taken out, or it was dropped because the
    /// strings budget was exhausted.
    pub fallback_text: bool,
}

impl Truncated {
    /// True when any string was cut or dropped.
    #[must_use]
    pub fn any(self) -> bool {
        self.kind || self.command || self.cwd || self.fallback_text
    }
}

impl BlockView {
    /// Heap bytes this block's metadata holds.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        let kind = match &self.kind_id {
            Cow::Borrowed(_) => 0,
            Cow::Owned(id) => id.capacity(),
        };
        let command = self.command.as_deref().map_or(0, |meta| {
            let cwd = match &meta.cwd {
                Some(EnvPath::Host(path)) => path.capacity(),
                Some(EnvPath::Wsl { distro, path }) => distro.capacity() + path.capacity(),
                None => 0,
            };
            size_of::<CommandMeta>() + meta.command.as_ref().map_or(0, String::capacity) + cwd
        });
        kind + command
    }
}

/// A message the UI must send to the daemon ([`FramePlan::requests`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// Subscribe, or subscribe again after a reconnect, a gap, or a refused message. The
    /// answer goes to [`DocumentView::apply_subscribe`](super::DocumentView::apply_subscribe).
    Subscribe(pb::DocumentSubscribeRequest),
    /// Move the subscription window, or tell the daemon a new width (spec §6.5 "Scrolling
    /// moves the window"). The answer carries the window and the width in effect (contract
    /// C-1.4) and goes to
    /// [`DocumentView::apply_window_response`](super::DocumentView::apply_window_response)
    /// together with this request, in its place among the deltas.
    SetWindow(pb::DocumentSetWindowRequest),
    /// Fetch rows. The answer goes to
    /// [`DocumentView::apply_rows`](super::DocumentView::apply_rows) together with this
    /// request; a failure goes to
    /// [`DocumentView::fetch_failed`](super::DocumentView::fetch_failed).
    FetchRows(pb::BlockRowsRequest),
}

/// One block intersecting the viewport plus overdraw, with the rows to paint
/// ([`FramePlan::visible`]).
#[derive(Debug, Clone, PartialEq)]
pub struct VisibleRows<'a> {
    /// The block's metadata.
    pub block: &'a BlockView,
    /// Position of the block in the document.
    pub index: usize,
    /// Offset of the block's top edge from the top of the document; paint the block at
    /// `top - FramePlan::top_offset` (possibly negative).
    pub top: u64,
    /// Current height of the block.
    pub height: u64,
    /// False when `height` is an estimate: lay the block out and report the height with
    /// [`DocumentView::set_measured`](super::DocumentView::set_measured).
    pub measured: bool,
    /// The part of the block inside the window, in layout units from its top edge.
    pub span: Range<u64>,
    /// The block's rows inside the window, counted from the block's top edge. For a
    /// collapsed block these are rows of the head preview only.
    pub rows: Range<u64>,
    /// Rows of a collapsed block's tail preview inside the window; empty otherwise.
    pub tail_rows: Range<u64>,
    /// `Some` when the block is shown collapsed (spec §4.6): the rows hidden between the
    /// head and the tail preview. They take one row of height.
    pub hidden: Option<Range<u64>>,
    /// True when collapsing does something for this block (spec §4.6): it is closed and has
    /// more rows than the two previews show. Offer the collapse action only then; `hidden`
    /// says which way it goes. The same as
    /// [`DocumentView::collapsible`](super::DocumentView::collapsible).
    pub collapsible: bool,
    /// The block's fallback text (contract C-1.5, spec §8.2), when the daemon sent one: what
    /// to show in the error block of a kind this build does not render. The same as
    /// [`DocumentView::fallback_text`](super::DocumentView::fallback_text).
    pub fallback_text: Option<&'a str>,
    /// The rows of `rows` and `tail_rows` that are in memory, ascending by row number. The
    /// others have been requested and arrive in a later frame.
    pub loaded: Vec<(u64, &'a RowData)>,
}

/// The session's alt-screen context (spec §5.7). It is beside the block list: it has no
/// block, is never reflowed, and never enters the height index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltScreenView {
    /// Width in columns.
    pub cols: u32,
    /// Height in rows; `grid.len()`. At most [`MAX_ALT_SCREEN_ROWS`].
    pub rows: u32,
    /// Every row of the screen, top to bottom. Rows the daemon has not sent are empty. A
    /// row holds at most [`MAX_ROW_BYTES`].
    pub grid: Vec<RowData>,
    /// The cursor, when the daemon reported one.
    pub cursor: Option<CursorData>,
    /// Rises whenever something of the screen that can be seen changes: its size, a row, or
    /// the cursor. It stands while messages change nothing (a row written again with the
    /// same content, a snapshot of the same screen), and it never repeats within one view:
    /// a screen entered later starts above every value an earlier one had. A UI keys what
    /// it derives from the screen by this value.
    pub revision: u64,
}

impl AltScreenView {
    /// Bytes the alt screen holds.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.grid.capacity() * size_of::<RowData>()
            + self.grid.iter().map(RowData::heap_bytes).sum::<usize>()
    }
}

/// Everything the UI needs for one frame ([`DocumentView::frame`](super::DocumentView::frame)).
#[derive(Debug, Clone, PartialEq)]
pub struct FramePlan<'a> {
    /// The blocks to paint, in document order. Blocks of height zero are not listed.
    pub visible: Vec<VisibleRows<'a>>,
    /// Offset of the viewport's top edge from the top of the document: `Viewport::top`.
    /// After a `scroll_block_to_top` it can lie within a viewport of the document's end;
    /// the space below the last block is then blank.
    pub top_offset: u64,
    /// What this frame needs from the daemon, in sending order. Each is returned once.
    pub requests: Vec<Request>,
    /// The alt screen, while one is active. The UI paints it instead of the timeline.
    pub alt_screen: Option<&'a AltScreenView>,
}

/// What [`DocumentView::apply_delta`](super::DocumentView::apply_delta) did (spec §6.5
/// "Reliability").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaOutcome {
    /// `seq` was the next one; every op was applied or counted as ignored.
    Applied,
    /// `seq` was at or below the last applied one; nothing was applied.
    Duplicate,
    /// One or more deltas are missing; nothing was applied. The next
    /// [`frame`](super::DocumentView::frame) asks to subscribe again.
    Gap {
        /// The sequence number the view needed.
        expected: u64,
        /// The sequence number it got.
        got: u64,
    },
}

/// Where the view's subscription stands ([`DocumentView::sync_state`](super::DocumentView::sync_state)).
/// The UI shows `Subscribing` as "loading" or "reconnecting" and `Failed` as an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncState {
    /// A subscribe request is due or under way, or a snapshot is being received: the
    /// document on screen may be behind the daemon's. The view recovers by itself.
    Subscribing,
    /// A message was refused and the view has asked for a snapshot (`force_snapshot`); only
    /// a snapshot ends this state. Replays are ignored meanwhile, because the deltas they
    /// announce include the refused one. The view has no clock for this wait: the transport
    /// owns the timeout and calls
    /// [`connection_reset`](super::DocumentView::connection_reset) when no snapshot comes.
    AwaitingSnapshot {
        /// Replays ignored since the snapshot was asked for. Above zero, the daemon has
        /// answered, and not with what was asked: a reason to reset sooner.
        ignored_replays: u64,
    },
    /// Subscribed and in step: deltas are applied as they arrive.
    Live,
    /// The daemon's messages were refused twice with fewer than 64 deltas applied in
    /// between: the view has stopped asking and shows what it had. Subscribe responses are
    /// ignored in this state (deltas that are next in sequence are still applied). It ends
    /// only with [`connection_reset`](super::DocumentView::connection_reset).
    Failed {
        /// The refusal that made the view give up.
        reason: ViewError,
    },
}

/// A message the view refused. Nothing of a refused message is applied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ViewError {
    /// The message names another document.
    #[error("message is for another document")]
    WrongDocument,
    /// An identifier is not a 16-byte UUIDv7.
    #[error("field `{field}` is not a valid identifier: {source}")]
    BadId {
        /// The wire field.
        field: &'static str,
        /// What is wrong with it.
        source: IdError,
    },
    /// A required field is absent.
    #[error("field `{0}` is missing")]
    Missing(&'static str),
    /// A block was opened, or listed in a snapshot, twice.
    #[error("block {0} already exists")]
    DuplicateBlock(BlockId),
    /// A block is to be opened after a block the view does not have.
    #[error("block {block} is to follow {after}, which is not in the document")]
    UnknownPredecessor {
        /// The block being opened.
        block: BlockId,
        /// The block it should follow.
        after: BlockId,
    },
    /// The document would have more blocks than [`ViewLimits::max_blocks`].
    #[error("more than {limit} blocks")]
    TooManyBlocks {
        /// The limit.
        limit: usize,
    },
    /// Rows lie outside the row count the same message states, or exceed what was asked for.
    #[error("{rows} rows from row {first_row} do not fit in {limit} rows")]
    RowsOutOfRange {
        /// First row of the range.
        first_row: u64,
        /// Number of rows sent.
        rows: usize,
        /// The row count, or the requested maximum, they must fit in.
        limit: u64,
    },
    /// A row response starts at another row than its request.
    #[error("rows from row {got} answer a request for rows from row {asked}")]
    UnrequestedRows {
        /// The request's first row.
        asked: u64,
        /// The response's first row.
        got: u64,
    },
    /// An alt screen with more rows than [`MAX_ALT_SCREEN_ROWS`].
    #[error("alt screen of {0} rows is too large")]
    AltScreenTooLarge(u32),
    /// A row, of a block or of the alt screen, larger than [`MAX_ROW_BYTES`].
    #[error("row of {0} bytes is too large")]
    RowTooLarge(usize),
    /// A snapshot page is out of order, repeated, disagrees with the pages before it, or the
    /// pages do not add up to the announced number of blocks.
    #[error("snapshot pages are out of order, inconsistent, or incomplete")]
    SnapshotPageMismatch,
    /// The daemon started a snapshot over more than [`MAX_SNAPSHOT_RESTARTS`] times for one
    /// subscribe request (contract C-1.4 allows a restart, not an endless one).
    #[error("the snapshot was started over more than {limit} times")]
    SnapshotRestarts {
        /// The limit.
        limit: u32,
    },
    /// A replay would start after the last delta the view applied.
    #[error("replay resumes at {got}, after the requested {asked}")]
    ResumeAhead {
        /// The sequence number the view asked to resume from.
        asked: u64,
        /// The sequence number the daemon resumes from.
        got: u64,
    },
}

/// Counters of what the view ignored or dropped. Diagnostics: a non-zero count other than
/// `evicted_chunks` and `duplicate_deltas` points at a version-skewed or faulty peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ViewStats {
    /// Ops with no body this build knows (a newer daemon's op).
    pub unknown_ops: u64,
    /// Ops naming a block the view does not have.
    pub unknown_block_ops: u64,
    /// Ops carrying a revision older than the one the view holds.
    pub stale_ops: u64,
    /// Deltas at or below the last applied sequence number.
    pub duplicate_deltas: u64,
    /// Deltas that arrived after a gap.
    pub gaps: u64,
    /// Messages refused with a [`ViewError`]: deltas, subscribe responses, row responses,
    /// and window responses.
    pub rejected_messages: u64,
    /// Row responses dropped: not asked for, for another width, or for another revision.
    pub discarded_fetches: u64,
    /// Row fetches that brought no row: failed, refused, for another revision, or empty. The
    /// chunk is asked for again only after a wait or a change (see [`FETCH_RETRY_BASE`]).
    pub fruitless_fetches: u64,
    /// `rows` ops whose rows were not stored because they were laid out for another width
    /// than the view lays the block out at (contract C-1.4, `RowsDelta.cols`). The rows are
    /// fetched instead. Expected now and then: while the daemon has not yet been told a new
    /// width, and for the PTY-width rows of a block in the delta that closes it.
    pub discarded_row_deltas: u64,
    /// Snapshots the daemon started over while pages were pending (contract C-1.4).
    pub snapshot_restarts: u64,
    /// Window responses ignored because their request was not one the view was awaiting an
    /// answer to on this connection.
    pub ignored_window_responses: u64,
    /// Replay responses ignored because the view had asked for a snapshot.
    pub ignored_replays: u64,
    /// Subscribe responses ignored because the view had given up ([`SyncState::Failed`]).
    pub ignored_while_failed: u64,
    /// `Verified` labels stored as `Unverified` because the session had lost its verified
    /// channel ([`DocumentView::verification_lost`](super::DocumentView::verification_lost)):
    /// one per block of a `block_opened`, a `block_changed`, or an installed snapshot that
    /// claimed it. A correct daemon never causes one (contract C-1.3).
    pub trust_clamped: u64,
    /// `Cursor.screen_first_row` values dropped because they were past the cursor's row
    /// (contract C-1.6): the cursor was kept without them. A correct daemon never causes one.
    pub dropped_screen_first_rows: u64,
    /// Row chunks evicted to stay within [`ViewLimits::row_cache_bytes`].
    pub evicted_chunks: u64,
    /// Frames whose visible rows alone were larger than [`ViewLimits::row_cache_bytes`]:
    /// they were kept, and the cache was over its budget for that frame.
    pub frames_over_budget: u64,
}

/// What the view holds in memory ([`DocumentView::memory`](super::DocumentView::memory)).
/// Every part is bounded: by the document's block count, by a limit of [`ViewLimits`], or by
/// one of the `MAX_*` constants of this module. The height index is not included; ask it
/// (`index().memory_bytes()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryReport {
    /// Blocks in the document; at most [`ViewLimits::max_blocks`].
    pub blocks: usize,
    /// Bytes of block metadata: a fixed part per block plus `block_string_bytes`.
    pub block_metadata_bytes: usize,
    /// Bytes of the blocks' strings (fallback texts included) and command metadata. At most
    /// [`ViewLimits::block_string_bytes`] plus, per block, a kind id and the fixed part of
    /// its command metadata, which are kept past the budget.
    pub block_string_bytes: usize,
    /// Bytes of row data in the cache.
    pub row_cache_bytes: usize,
    /// The part of `row_cache_bytes` that the current frame shows and that is therefore
    /// never evicted. The cache exceeds [`ViewLimits::row_cache_bytes`] only when this does.
    pub row_cache_pinned_bytes: usize,
    /// Bytes of the alt screen; at most [`MAX_ALT_SCREEN_ROWS`] rows of [`MAX_ROW_BYTES`].
    pub alt_screen_bytes: usize,
    /// Blocks of a snapshot received so far and not yet installed; at most the snapshot's
    /// announced total and [`ViewLimits::max_blocks`].
    pub pending_snapshot_blocks: usize,
    /// Bytes of their metadata.
    pub pending_snapshot_bytes: usize,
    /// Row fetches in flight plus chunks waiting to be asked for again; at most
    /// [`ViewLimits::max_inflight_fetches`] plus the chunks on screen.
    pub fetch_records: usize,
}
