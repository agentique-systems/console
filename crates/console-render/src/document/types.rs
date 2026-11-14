//! Data types of the document model: what the UI reads and what it must send.

use std::borrow::Cow;
use std::ops::Range;

use console_domain::{BlockId, BlockKind, BlockLifecycle, CommandMeta, IdError, Timestamp, Trust};
use console_protocol::pb;

/// Tunable bounds of one [`DocumentView`](super::DocumentView) (spec §5.6 "Budgets").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewLimits {
    /// Most bytes of row data kept in memory (spec §5.6: "the GUI never needs a whole history
    /// in memory"). After every call into the view the cache is at or below this bound.
    pub row_cache_bytes: usize,
    /// Rows per cache chunk, and the most rows one `BlockRowsRequest` asks for. Fetches are
    /// aligned to chunks of this size. Zero is raised to 1.
    pub fetch_chunk_rows: u32,
    /// Blocks subscribed on each side of the visible range (spec §6.5 "the block ID range
    /// plus a margin"). Half of it is the hysteresis band of the window.
    pub margin_blocks: usize,
    /// Most `BlockRowsRequest`s awaiting their response at any time.
    pub max_inflight_fetches: usize,
    /// A closed block with more rows than this is shown collapsed to a head and a tail
    /// preview (spec §4.6: 5,000, tunable) unless it was expanded with
    /// [`DocumentView::set_expanded`](super::DocumentView::set_expanded).
    pub collapse_limit_rows: u64,
    /// Rows of the head preview of a collapsed block.
    pub collapse_head_rows: u64,
    /// Rows of the tail preview of a collapsed block.
    pub collapse_tail_rows: u64,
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
}

/// What the view knows about one block: the daemon's `BlockInfo`, validated (spec §5.2
/// "Block envelope"). Trust and command metadata are exactly what the daemon sent: nothing
/// is inferred (spec §5.4 rule 6) and provenance stays visible (spec §13.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockView {
    /// Stable identity.
    pub id: BlockId,
    /// Parent block, for example the `Command` of a `TerminalOutput`.
    pub parent: Option<BlockId>,
    /// The kind, or `None` when this build does not know `kind_id`: the UI then shows an
    /// Error block with the fallback text (spec §5.2, §8.2).
    pub kind: Option<BlockKind>,
    /// The kind's stable id exactly as received, for example `console.table`.
    pub kind_id: Cow<'static, str>,
    /// Version of the payload schema for this kind.
    pub schema_version: u32,
    /// `Verified` only when the daemon said so; anything else is `Unverified`.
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
    /// Number of rows at this view's width.
    pub row_count: u64,
    /// Execution metadata; only command blocks have it.
    pub command: Option<Box<CommandMeta>>,
}

/// A message the UI must send to the daemon ([`FramePlan::requests`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// Subscribe, or subscribe again after a reconnect, a gap, or a rejected delta. The
    /// answer goes to [`DocumentView::apply_subscribe`](super::DocumentView::apply_subscribe).
    Subscribe(pb::DocumentSubscribeRequest),
    /// Move the subscription window (spec §6.5 "Scrolling moves the window"). The answer
    /// carries nothing.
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
    /// The rows of `rows` and `tail_rows` that are in memory, ascending by row number. The
    /// others have been requested and arrive in a later frame.
    pub loaded: Vec<(u64, &'a RowData)>,
    /// The block's cursor, when it holds one.
    pub cursor: Option<CursorData>,
}

/// The session's alt-screen context (spec §5.7). It is beside the block list: it has no
/// block, is never reflowed, and never enters the height index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltScreenView {
    /// Width in columns.
    pub cols: u32,
    /// Height in rows; `grid.len()`.
    pub rows: u32,
    /// Every row of the screen, top to bottom. Rows the daemon has not sent are empty.
    pub grid: Vec<RowData>,
    /// The cursor, when the daemon reported one.
    pub cursor: Option<CursorData>,
}

/// Everything the UI needs for one frame ([`DocumentView::frame`](super::DocumentView::frame)).
#[derive(Debug, Clone, PartialEq)]
pub struct FramePlan<'a> {
    /// The blocks to paint, in document order. Blocks of height zero are not listed.
    pub visible: Vec<VisibleRows<'a>>,
    /// Offset of the viewport's top edge from the top of the document. After a
    /// `scroll_block_to_top` it can lie past `Viewport::top`: the block is at the top edge
    /// and the space below the document's end is blank.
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
    /// A `BlockInfo` field holds a value this build cannot represent.
    #[error("block field `{0}` has an unknown or inconsistent value")]
    BadBlock(&'static str),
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
    /// An alt screen larger than [`MAX_ALT_SCREEN_ROWS`](super::MAX_ALT_SCREEN_ROWS).
    #[error("alt screen of {0} rows is too large")]
    AltScreenTooLarge(u32),
    /// A snapshot page disagrees with the pages before it.
    #[error("snapshot page disagrees with the earlier pages of the same snapshot")]
    SnapshotPageMismatch,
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
    /// Ops and replies carrying a revision older than the one the view holds.
    pub stale_ops: u64,
    /// Deltas at or below the last applied sequence number.
    pub duplicate_deltas: u64,
    /// Deltas that arrived after a gap.
    pub gaps: u64,
    /// Messages refused with a [`ViewError`].
    pub rejected_messages: u64,
    /// Row replies dropped: not asked for, for another width, or for another revision.
    pub discarded_fetches: u64,
    /// Row chunks evicted to stay within [`ViewLimits::row_cache_bytes`].
    pub evicted_chunks: u64,
}
