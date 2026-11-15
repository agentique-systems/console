//! [`DocumentView`]: the state machine that turns the daemon's messages into frames.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::time::Duration;

use console_domain::{BlockId, DocumentId, ScrollAnchor, Trust};
use console_protocol::pb;

use super::blocks::{self, BlockState, BlockTable};
use super::rows::{MAX_CHUNK_ROWS, RowCache};
use super::types::{
    AltScreenView, BlockView, CursorData, DeltaOutcome, FETCH_RETRY_BASE, FETCH_RETRY_MAX,
    FramePlan, MAX_COLS, MAX_SNAPSHOT_RESTARTS, MemoryReport, Request, RowData, SyncState,
    VerificationLostReason, ViewError, ViewLimits, ViewStats, VisibleRows,
};
use super::wire::{self, AltPatch, Window};
use crate::collapse::collapsed_rows;
use crate::height_index::{BlockEstimate, HeightIndex, LayoutKey};
use crate::viewport::{Viewport, VisibleRange, subscription_window};

/// Refusals close to each other after which the view gives up.
const MAX_STRIKES: u8 = 2;

/// Deltas the view must apply after a refusal before the next refusal counts as a first one
/// again. Two refusals with fewer applied deltas between them end in `Failed`, so a peer that
/// keeps sending unreadable messages costs at most one snapshot per this many deltas.
const REFUSAL_WINDOW_DELTAS: u32 = 64;

/// Most window requests remembered while their responses are under way. When more are
/// unanswered the oldest is forgotten, and its response, should it still come, is ignored.
const MAX_WINDOWS_IN_FLIGHT: usize = 16;

/// Where the subscription stands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Link {
    /// The next frame asks to subscribe.
    NeedSubscribe,
    /// A subscribe request went out; its response has not been applied in full.
    Awaiting,
    /// Subscribed: deltas arrive, rows can be fetched.
    Live,
    /// Refused twice. Nothing is requested, and no subscribe response is taken, until
    /// [`DocumentView::connection_reset`].
    Failed(ViewError),
}

/// An estimate of a block's chrome from its metadata and whether it is shown collapsed.
type ChromeEstimate = dyn Fn(&BlockView, bool) -> u64 + Send + Sync;

/// The estimate of [`DocumentView::set_default_chrome`].
struct DefaultChrome(Box<ChromeEstimate>);

impl std::fmt::Debug for DefaultChrome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DefaultChrome")
    }
}

/// The pages of a snapshot received so far.
#[derive(Debug)]
struct PendingSnapshot {
    resume_seq: u64,
    total_blocks: u64,
    /// The page that must come next.
    next_page: u32,
    blocks: Vec<BlockView>,
    /// The fallback text of each block of `blocks`, in the same order.
    fallbacks: Vec<Option<Box<str>>>,
    seen: HashSet<BlockId>,
    /// Bytes of `blocks`.
    bytes: usize,
    /// The part of `bytes` that is strings and command metadata.
    strings: usize,
}

/// One chunk of one block's rows: the block and the chunk's index.
type ChunkKey = (BlockId, u64);

/// A `BlockRowsRequest` awaiting its response, and the block as it was when it was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Inflight {
    first_row: u64,
    max_rows: u32,
    cols: u32,
    revision: u64,
    row_count: u64,
}

/// A chunk on screen whose fetch brought no row. It is not asked for again before `due`
/// while the block still has this revision and row count.
#[derive(Debug, Clone)]
struct Damped {
    revision: u64,
    row_count: u64,
    /// Fruitless fetches in a row.
    failures: u32,
    /// The time from which the chunk may be asked for again.
    due: Duration,
    /// The rows of the chunk the viewport wants.
    wanted: Range<u64>,
}

/// A validated op of a delta.
#[derive(Debug)]
enum Op {
    Open {
        view: BlockView,
        fallback: Option<Box<str>>,
        after: Option<BlockId>,
    },
    Change(BlockView, Option<Box<str>>),
    Remove(BlockId),
    Rows {
        block: BlockId,
        /// The width the rows are laid out for; 0 is the PTY's.
        cols: u32,
        base_revision: u64,
        revision: u64,
        first_row: u64,
        row_count: u64,
        rows: Vec<RowData>,
        cursor: Option<CursorData>,
    },
    AltScreen(AltPatch),
    AltScreenOff,
    ScrollToTop(BlockId),
    VerificationLost(VerificationLostReason),
    /// An op with no body this build knows.
    Unknown,
}

/// The session lost its verified channel (contract C-1.3): the document is sticky-unverified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Lost {
    /// Why, as the daemon first gave it.
    reason: VerificationLostReason,
    /// `connection_reset` was called and the daemon has said nothing about the document
    /// since (no replay, no `verification_lost`): a snapshot that comes now is the first
    /// word of a new conversation, and its labels are taken as sent.
    armed: bool,
}

/// What applying one delta carries from op to op.
#[derive(Debug, Default)]
struct Pass {
    /// The revision the cached rows of each touched block are of.
    held: HashMap<BlockId, u64>,
    /// The label, before this delta, of each block an op of it opened, replaced, or removed;
    /// `None` when the view did not hold the block then.
    labels: HashMap<BlockId, Option<Trust>>,
    /// A `verification_lost` op made the document sticky-unverified in this delta.
    lost: bool,
    /// What the delta's last `block_opened` or `block_changed` for a block says of its
    /// lifecycle: true for closed. This is the lifecycle the block has when the delta has
    /// been applied, and the one its `rows` ops are judged against (contract C-1.4).
    closes: HashMap<BlockId, bool>,
    /// The blocks a `rows` op of this delta was applied to, with the op's width: the width
    /// the rows the view holds for the block are laid out for, as the op left them. The
    /// width of a patch speaks for the whole block, also for the rows it does not list.
    stored: HashMap<BlockId, u32>,
    /// Whether each block a `block_changed` of this delta was applied to was closed before
    /// the delta.
    was_closed: HashMap<BlockId, bool>,
    /// The blocks a `block_changed` of this delta gave another row count at the revision
    /// they had: the same content laid out anew.
    reflowed: HashSet<BlockId>,
}

/// The width a block is laid out at (contract C-1.4): the view's for a closed block, the
/// PTY's, which the wire calls 0, for the active one. `None` when the view has no width yet
/// (`cols == 0`): a closed block then has no layout that rows could be for.
fn layout_cols(closed: bool, cols: u32) -> Option<u32> {
    match (closed, cols) {
        (false, _) => Some(0),
        (true, 0) => None,
        (true, cols) => Some(cols),
    }
}

/// The head and tail preview of a collapsed block of `rows` rows (spec §4.6); `None` when
/// the previews would show every row, so that collapsing hides nothing.
fn previews(limits: &ViewLimits, rows: u64) -> Option<(Range<u64>, Range<u64>)> {
    collapsed_rows(rows, 0, limits.collapse_head_rows, limits.collapse_tail_rows)
        .filter(|(head, tail)| head.end < tail.start)
}

/// True when collapsing does something for the block: it is closed and the previews hide
/// rows.
fn collapsible(limits: &ViewLimits, view: &BlockView) -> bool {
    view.lifecycle.is_closed() && previews(limits, view.row_count).is_some()
}

/// Lowers a `Verified` label to `Unverified` while the document is sticky-unverified, and
/// counts it. The one gate every `BlockInfo` passes on its way into the block table.
fn clamp_trust(lost: Option<Lost>, stats: &mut ViewStats, view: &mut BlockView) {
    if lost.is_some() && view.trust == Trust::Verified {
        view.trust = Trust::Unverified;
        stats.trust_clamped += 1;
    }
}

/// How a block's rows are shown.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Shown {
    /// All `n` rows.
    Full(u64),
    /// A head preview, one row standing for the hidden rows, and a tail preview (spec §4.6).
    Collapsed { head: Range<u64>, tail: Range<u64> },
}

impl Shown {
    /// The user's choice decides, and the row limit when the user made none. Only a closed
    /// block is ever collapsed, and only when the previews hide rows.
    fn of(limits: &ViewLimits, state: &BlockState) -> Self {
        let rows = state.view.row_count;
        let wanted = state.collapse.unwrap_or(rows > limits.collapse_limit_rows);
        if wanted
            && state.view.lifecycle.is_closed()
            && let Some((head, tail)) = previews(limits, rows)
        {
            Shown::Collapsed { head, tail }
        } else {
            Shown::Full(rows)
        }
    }

    fn is_collapsed(&self) -> bool {
        matches!(self, Shown::Collapsed { .. })
    }

    /// Rows of height the block takes.
    fn display_rows(&self) -> u64 {
        match self {
            Shown::Full(rows) => *rows,
            Shown::Collapsed { head, tail } => {
                (head.end - head.start).saturating_add(1).saturating_add(tail.end - tail.start)
            }
        }
    }

    /// Maps display rows (counted from the block's top edge) to the block's own rows:
    /// `(rows, tail rows, hidden rows)`.
    fn rows_for(&self, display: &Range<u64>) -> (Range<u64>, Range<u64>, Option<Range<u64>>) {
        match self {
            Shown::Full(rows) => (display.start.min(*rows)..display.end.min(*rows), 0..0, None),
            Shown::Collapsed { head, tail } => {
                let head_len = head.end - head.start;
                let tail_len = tail.end - tail.start;
                // Display row `head_len` stands for the hidden rows.
                let into_tail =
                    |row: u64| row.saturating_sub(head_len.saturating_add(1)).min(tail_len);
                (
                    display.start.min(head_len)..display.end.min(head_len),
                    tail.start + into_tail(display.start)..tail.start + into_tail(display.end),
                    Some(head.end..tail.start),
                )
            }
        }
    }

    /// The rows a fetch for `rows` or `tail rows` may cover.
    fn bounds(&self) -> (Range<u64>, Range<u64>) {
        match self {
            Shown::Full(rows) => (0..*rows, 0..0),
            Shown::Collapsed { head, tail } => (head.clone(), tail.clone()),
        }
    }
}

fn estimate(limits: &ViewLimits, state: &BlockState) -> BlockEstimate {
    BlockEstimate {
        line_count: state.view.line_count,
        wrapped_rows_hint: Some(Shown::of(limits, state).display_rows()),
        // What the UI's layout added to the rows the last time it measured this block, or
        // the default for a block it never measured.
        chrome: state.chrome,
    }
}

/// Gives a block whose chrome was never measured the default estimate for what the block is
/// now. Call it whenever something the estimate may depend on has changed: the metadata, or
/// whether the block is shown collapsed.
fn refresh_chrome(default: Option<&DefaultChrome>, limits: &ViewLimits, state: &mut BlockState) {
    if !state.chrome_measured {
        let collapsed = Shown::of(limits, state).is_collapsed();
        state.chrome = default.map_or(0, |default| (default.0)(&state.view, collapsed));
    }
}

/// The width the view asks for when the UI wants `asked` columns: within the contract's
/// limit and within what the daemon was seen to give.
fn effective_cols(asked: u32, cap: Option<u32>) -> u32 {
    asked.min(MAX_COLS).min(cap.unwrap_or(MAX_COLS))
}

/// `need + extra` blocks as a wire tail count: at least 1, saturating.
fn tail_blocks(need: usize, extra: usize) -> u32 {
    u32::try_from(need.saturating_add(extra)).unwrap_or(u32::MAX).max(1)
}

/// How far a block's chunks are from what the last frame showed.
struct Far {
    /// Blocks between the block and the visible blocks; 0 for a visible block.
    blocks: u64,
    /// The chunks of the block the last frame wanted, when it is visible.
    wanted: Option<Range<u64>>,
}

impl Far {
    /// Distance of `chunk`: block distance first, then chunks from the wanted rows.
    fn of(&self, chunk: u64) -> u64 {
        let chunks = match &self.wanted {
            Some(wanted) if chunk < wanted.start => wanted.start - chunk,
            Some(wanted) if chunk >= wanted.end => chunk - wanted.end + 1,
            _ => 0,
        };
        (self.blocks.min(u64::from(u32::MAX)) << 32) | chunks.min(u64::from(u32::MAX))
    }
}

/// The GUI's view of one content document (spec §5.6, §6.5, §7.2). See the
/// [module documentation](super) for how the UI and the transport drive it.
#[derive(Debug)]
pub struct DocumentView {
    document: DocumentId,
    /// The width closed blocks are laid out at and rows are asked for: `asked_cols` within
    /// [`MAX_COLS`] and within what the daemon was seen to give.
    cols: u32,
    /// The width the UI last set.
    asked_cols: u32,
    /// The width a window response gave in place of a wider one that was asked for. A wider
    /// width is not asked for again on this connection.
    cols_cap: Option<u32>,
    /// The width the daemon lays closed blocks out at for this subscriber, when the view
    /// knows it; 0 when it does not. It is the width of the subscribe request the daemon
    /// answered, from the first answer on and for as long as the view has asked for no
    /// other width on this connection. A window request with another width makes it
    /// unknown until the next subscribe request is answered: the daemon applies a new width
    /// some time after it has confirmed it (it debounces), and nothing on the wire says
    /// when. The row counts of closed blocks that arrive are for this width.
    daemon_cols: u32,
    /// The width of the subscribe request that has no answer yet.
    subscribe_cols: Option<u32>,
    limits: ViewLimits,
    index: HeightIndex,
    viewport: Viewport,
    blocks: BlockTable,
    cache: RowCache,
    inflight: HashMap<ChunkKey, Inflight>,
    damped: HashMap<ChunkKey, Damped>,
    last_seq: u64,
    link: Link,
    /// A message was refused: the next subscribe asks for a snapshot, so that the delta
    /// that could not be applied is not replayed.
    force_snapshot: bool,
    /// Refusals with fewer than `REFUSAL_WINDOW_DELTAS` applied deltas between them.
    strikes: u8,
    /// Deltas applied since the last refusal.
    applied_since_refusal: u32,
    /// Replays ignored since the view began to ask for a snapshot.
    ignored_replays: u64,
    pending: Option<PendingSnapshot>,
    /// Snapshots started over since the subscribe request went out.
    restarts: u32,
    window: Window,
    /// `window` or `cols` changed since they were last sent.
    window_dirty: bool,
    /// The window requests made on this connection that have no response yet, oldest first,
    /// each with its width: at most `MAX_WINDOWS_IN_FLIGHT`.
    windows_in_flight: VecDeque<(Window, u32)>,
    /// The most blocks the daemon gives a window on this connection, as a tail it cut shows
    /// (a tail is cut for the daemon's limit only). Every window asked for is sized by it.
    window_cap: Option<u32>,
    /// The last block range the view asked for in full that the daemon cut, and how many
    /// blocks it gave. A range is not cut for the daemon's limit only: the daemon resolves
    /// a range to the blocks it holds, and a block that is gone there may not be gone here
    /// yet. So this does not bound the windows the view moves to: it sizes only the windows
    /// asked for while the view still wants that range, and how near the edge of the window
    /// in effect the visible blocks may come before it moves. A grant of more blocks drops
    /// it.
    range_cut: Option<(Window, u32)>,
    /// The window last asked for sized by `range_cut`, not in full.
    capped_ask: Option<Window>,
    /// The window the view asked for last that the daemon answered with another one. It is
    /// not asked for again on this connection.
    cut_window: Option<Window>,
    alt_screen: Option<AltScreenView>,
    /// The highest revision an alt screen of this view had.
    alt_revision: u64,
    /// The estimate for the chrome of blocks that were never measured.
    default_chrome: Option<DefaultChrome>,
    /// The block that holds the cursor. At most one does: the newest claim wins.
    cursor_block: Option<BlockId>,
    /// A `scroll_block_to_top` not yet turned into a scroll position.
    scroll_top: Option<BlockId>,
    /// A scroll position to restore once its block is known.
    restore: Option<(ScrollAnchor, bool)>,
    /// A snapshot has been installed: the block list was complete at least once.
    list_complete: bool,
    frame_no: u64,
    /// Document positions of the blocks the last frame showed.
    focus_blocks: Range<usize>,
    /// The chunks of each of those blocks the last frame wanted.
    focus_chunks: Vec<(BlockId, Range<u64>)>,
    /// `Some` while the document is sticky-unverified: no block is stored as `Verified`.
    lost: Option<Lost>,
    /// Counts the messages that changed the label of a block the view kept.
    trust_epoch: u64,
    stats: ViewStats,
}

impl DocumentView {
    /// A view of `document` at a width of `cols` columns (at most
    /// [`MAX_COLS`](super::MAX_COLS) are asked for), with nothing loaded and a viewport of
    /// height zero that follows output. `row_height` and `key` are those of
    /// [`HeightIndex::new`]. Set the viewport height with
    /// [`set_viewport_height`](Self::set_viewport_height).
    #[must_use]
    pub fn new(
        document: DocumentId,
        cols: u32,
        row_height: u64,
        key: LayoutKey,
        limits: ViewLimits,
    ) -> Self {
        let limits = ViewLimits {
            fetch_chunk_rows: limits.fetch_chunk_rows.clamp(1, MAX_CHUNK_ROWS),
            ..limits
        };
        Self {
            document,
            cols: effective_cols(cols, None),
            asked_cols: cols,
            cols_cap: None,
            daemon_cols: 0,
            subscribe_cols: None,
            limits,
            index: HeightIndex::new(row_height, key),
            viewport: Viewport::new(0),
            blocks: BlockTable::new(limits.block_string_bytes),
            cache: RowCache::new(limits.fetch_chunk_rows, limits.row_cache_bytes),
            inflight: HashMap::new(),
            damped: HashMap::new(),
            last_seq: 0,
            link: Link::NeedSubscribe,
            force_snapshot: false,
            strikes: 0,
            applied_since_refusal: 0,
            ignored_replays: 0,
            pending: None,
            restarts: 0,
            window: Window::Tail(tail_blocks(0, limits.margin_blocks)),
            window_dirty: false,
            windows_in_flight: VecDeque::new(),
            window_cap: None,
            range_cut: None,
            capped_ask: None,
            cut_window: None,
            alt_screen: None,
            alt_revision: 0,
            default_chrome: None,
            cursor_block: None,
            scroll_top: None,
            restore: None,
            list_complete: false,
            frame_no: 0,
            focus_blocks: 0..0,
            focus_chunks: Vec::new(),
            lost: None,
            trust_epoch: 0,
            stats: ViewStats::default(),
        }
    }

    // ---- reading ---------------------------------------------------------------------

    /// The document this view shows.
    #[must_use]
    pub fn document(&self) -> DocumentId {
        self.document
    }

    /// The width in columns that closed blocks are laid out at, and that requests carry:
    /// the width last given to [`set_layout`](Self::set_layout), but at most
    /// [`MAX_COLS`](super::MAX_COLS), and whatever the daemon gave in its place
    /// ([`apply_window_response`](Self::apply_window_response)).
    #[must_use]
    pub fn cols(&self) -> u32 {
        self.cols
    }

    /// What a subscribe request says in `layout_cols` (contract C-1.4): the width the row
    /// counts of the closed blocks the view holds are for. It is [`cols`](Self::cols) when
    /// the view holds closed blocks and the count of **every** one of them is for that
    /// width, and 0 otherwise. O(1).
    ///
    /// The claim is conservative: it is never made for counts the view cannot know to be for
    /// its width. The count of a closed block is for a width when
    ///
    /// - it arrived (in a snapshot, a `block_opened`, a `block_changed`) while the view
    ///   **knew** the width the daemon lays this subscriber's closed blocks out at. That is
    ///   the width of a subscribe request, from the daemon's first answer to it (a replay or
    ///   the first page of a snapshot: the daemon takes a subscription's width at once) until
    ///   the view sends a window request with another width. The daemon confirms such a
    ///   width at once but applies it after a debounce (about 100 ms), and nothing on the
    ///   wire says when: a block that closes in between is announced with the old width's
    ///   count. So from that request on, counts that arrive are for no width the view knows,
    ///   until the next subscribe request is answered. A window response changes nothing
    ///   here, and neither does a width set with [`set_layout`](Self::set_layout) and
    ///   changed back before a frame sent it;
    /// - or it came with rows for that width: a `rows` op with that `cols`, or a row
    ///   response to a request of this view at that width.
    ///
    /// So after a width change this is 0 until every closed block's rows were fetched at
    /// the new width, or the view subscribed again at it and the daemon announced every
    /// closed block (it does when the request's `layout_cols` is 0). Going back to the
    /// earlier width before a frame sent the new one makes the counts valid again.
    /// [`connection_reset`](Self::connection_reset) changes no count: the counts are kept
    /// across a reconnect, which is what lets the daemon answer with a replay that
    /// announces no closed block again. A view without a width (`cols == 0`) says 0.
    #[must_use]
    pub fn layout_cols(&self) -> u32 {
        if self.cols != 0 && self.blocks.counted_for(self.cols) { self.cols } else { 0 }
    }

    /// The limits in effect (`fetch_chunk_rows` after clamping).
    #[must_use]
    pub fn limits(&self) -> &ViewLimits {
        &self.limits
    }

    /// Sequence number of the last delta applied (spec §6.5 "Reliability"); 0 = none.
    #[must_use]
    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// Where the subscription stands: in step, catching up, waiting for a snapshot it asked
    /// for, or given up. After an `Err` from [`apply_delta`](Self::apply_delta) or
    /// [`apply_subscribe`](Self::apply_subscribe) this tells a first refusal
    /// (`AwaitingSnapshot`) from the final one (`Failed`).
    #[must_use]
    pub fn sync_state(&self) -> SyncState {
        match &self.link {
            Link::Live => SyncState::Live,
            Link::NeedSubscribe | Link::Awaiting if self.force_snapshot => {
                SyncState::AwaitingSnapshot { ignored_replays: self.ignored_replays }
            }
            Link::NeedSubscribe | Link::Awaiting => SyncState::Subscribing,
            Link::Failed(reason) => SyncState::Failed { reason: reason.clone() },
        }
    }

    /// True while [`sync_state`](Self::sync_state) is `Live`. Rows are fetched and the
    /// window is moved only then.
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.link == Link::Live
    }

    /// The height index: block order, offsets, and heights (spec §5.6).
    #[must_use]
    pub fn index(&self) -> &HeightIndex {
        &self.index
    }

    /// The pane's scroll state.
    #[must_use]
    pub fn viewport(&self) -> &Viewport {
        &self.viewport
    }

    /// The pane's scroll state, for changes the methods of this type do not cover. Scroll
    /// with [`scroll_by`](Self::scroll_by) and its siblings: they pass the index along.
    pub fn viewport_mut(&mut self) -> &mut Viewport {
        &mut self.viewport
    }

    /// Metadata of a block.
    #[must_use]
    pub fn block(&self, id: BlockId) -> Option<&BlockView> {
        self.blocks.get(id).map(|state| &state.view)
    }

    /// Metadata of the block at document position `index`. O(log n).
    #[must_use]
    pub fn block_at(&self, index: usize) -> Option<&BlockView> {
        self.block(self.index.get(index)?.id)
    }

    /// Number of blocks in the document.
    #[must_use]
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// One row of a block, when it is in memory.
    #[must_use]
    pub fn row(&self, block: BlockId, row: u64) -> Option<&RowData> {
        self.cache.get(block, row)
    }

    /// The fallback text of a block (contract C-1.5, spec §8.2): plain text for a client
    /// that does not know the block's kind or schema version, to show in the error block.
    /// `None` when the daemon sent none (the kinds whose content is their rows), and for an
    /// unknown block.
    ///
    /// It is the daemon's text within the contract's bounds whatever the daemon sent: at
    /// most [`MAX_FALLBACK_TEXT_BYTES`](super::MAX_FALLBACK_TEXT_BYTES) bytes, cut on a
    /// character boundary, and without control characters other than newline and tab;
    /// [`Truncated::fallback_text`](super::Truncated::fallback_text) says when that changed
    /// it, or when the strings budget left no room for it. It follows the wire: every
    /// `block_changed` and every snapshot replaces it, and one without the field takes it
    /// away. It lives beside [`BlockView`], not in it, because `console-ui` builds
    /// `BlockView` values field by field; [`VisibleRows::fallback_text`] carries it for
    /// the blocks of a frame. It changes with the block's revision or without, like the
    /// rest of the metadata: a UI that keeps content derived from it compares the text.
    #[must_use]
    pub fn fallback_text(&self, block: BlockId) -> Option<&str> {
        self.blocks.get(block)?.fallback.as_deref()
    }

    /// `Some` while the view has given up ([`SyncState::Failed`]), with the refusal that
    /// made it: it asks for nothing and takes no subscribe response. The transport ends
    /// this with [`connection_reset`](Self::connection_reset), on the connection it has or
    /// on a new one; the next [`frame`](Self::frame) then subscribes again. Unlike
    /// [`sync_state`](Self::sync_state) this copies nothing. O(1).
    #[must_use]
    pub fn failure(&self) -> Option<&ViewError> {
        match &self.link {
            Link::Failed(reason) => Some(reason),
            Link::NeedSubscribe | Link::Awaiting | Link::Live => None,
        }
    }

    /// The cursor of a block, when it holds one. At most one block does: when the daemon
    /// reports the cursor on a block, the view takes it off every other block (the newest
    /// claim wins), so a missed or late "cursor left" never shows two cursors.
    #[must_use]
    pub fn cursor(&self, block: BlockId) -> Option<CursorData> {
        self.blocks.get(block)?.view.cursor
    }

    /// The block that holds the cursor, if any.
    #[must_use]
    pub fn cursor_block(&self) -> Option<BlockId> {
        self.cursor_block
    }

    /// The rows hidden between the two previews (spec §4.6), when the block is shown
    /// collapsed: by the automatic rule or by the user
    /// ([`set_collapsed`](Self::set_collapsed)).
    #[must_use]
    pub fn hidden_rows(&self, block: BlockId) -> Option<Range<u64>> {
        match Shown::of(&self.limits, self.blocks.get(block)?) {
            Shown::Collapsed { head, tail } => Some(head.end..tail.start),
            Shown::Full(_) => None,
        }
    }

    /// True when collapsing does something for the block (spec §4.6): it is closed and has
    /// more rows than the head and the tail preview show
    /// ([`ViewLimits::collapse_head_rows`] plus [`ViewLimits::collapse_tail_rows`]). A UI
    /// offers the collapse action only then. False for the active block, for a block the
    /// previews show whole, and for an unknown block. [`VisibleRows::collapsible`] carries
    /// the same answer for the blocks of a frame.
    #[must_use]
    pub fn collapsible(&self, block: BlockId) -> bool {
        self.blocks.get(block).is_some_and(|state| collapsible(&self.limits, &state.view))
    }

    /// The user's choice for the block as last given to
    /// [`set_collapsed`](Self::set_collapsed); `None` for the automatic rule and for an
    /// unknown block.
    #[must_use]
    pub fn collapse_choice(&self, block: BlockId) -> Option<bool> {
        self.blocks.get(block)?.collapse
    }

    /// The alt screen, while one is active (spec §5.7).
    #[must_use]
    pub fn alt_screen(&self) -> Option<&AltScreenView> {
        self.alt_screen.as_ref()
    }

    /// `Some` while the document is **sticky-unverified**: the daemon reported that the
    /// session's verified channel can no longer be trusted (`verification_lost`, contract
    /// C-1.3; ADR-008 Amendment B, ADR-021), with the reason it first gave. O(1).
    ///
    /// While this is `Some`, no block of the document is `Verified`, whatever the daemon
    /// sends: the labels the view held were withdrawn when the op was applied, and a
    /// `Verified` in a later `block_opened`, `block_changed`, or snapshot is stored as
    /// `Unverified` and counted in [`ViewStats::trust_clamped`]. (A row response carries no
    /// label.)
    ///
    /// It ends only when a snapshot is the daemon's first answer after
    /// [`connection_reset`](Self::connection_reset): installed before any replay response
    /// and before the op arrived again. That snapshot's labels are taken as sent. A replay
    /// keeps it, and so does every snapshot later in a conversation that began with a
    /// replay or that carried the op. The [module documentation](super#trust-labels) says
    /// why.
    ///
    /// **`None` does not mean that the session is trusted.** After a reset and a snapshot
    /// the reason is gone although the session may be as unverified as before: the daemon
    /// does not send the op again, it sends the labels already withdrawn. Whether a session
    /// has lost its verified channel, and why, is part of the session's info; this method
    /// only says what this view was told on its conversation. The per-block labels are in
    /// [`BlockView::trust`], and they are current only while
    /// [`sync_state`](Self::sync_state) is `Live`.
    #[must_use]
    pub fn verification_lost(&self) -> Option<VerificationLostReason> {
        self.lost.map(|lost| lost.reason)
    }

    /// A counter for everything a UI may have kept about trust. It goes up by one with every
    /// applied delta and every installed snapshot after which any of this holds:
    ///
    /// 1. a block the view held before and holds still has another [`BlockView::trust`];
    /// 2. a block the view held before is gone;
    /// 3. [`verification_lost`](Self::verification_lost) changed between `None` and `Some`.
    ///
    /// So while this value stands, every block the view held when it was read is still held
    /// and still has the label it had then. O(1).
    ///
    /// A block's label can change while its revision stands: `verification_lost` relabels
    /// every block and changes no revision, and so may a snapshot. A UI that keeps anything
    /// derived from a block's label **per block revision** (`console_ui::blocks`: header
    /// content, error content, accessible labels) must therefore key it by
    /// `(block, revision, trust_epoch)`, or drop all of it when this value differs from the
    /// one it saw at its last frame; otherwise a withdrawn "verified" stays on screen.
    ///
    /// Rule 2 is what makes that key sound without the view remembering blocks it no longer
    /// has: a block that leaves and comes back under the same id and revision (only a faulty
    /// or hostile daemon sends that) may come back with another label, and whatever was kept
    /// for it is from an older epoch. Blocks leave rarely: by a clear-history action and by
    /// a snapshot.
    ///
    /// It does not move for a block that is opened, or for a claim that was clamped (the
    /// label on record stays `Unverified`). Heights are not touched: a UI whose header
    /// changes height with the label reports the new height with
    /// [`set_measured`](Self::set_measured).
    #[must_use]
    pub fn trust_epoch(&self) -> u64 {
        self.trust_epoch
    }

    /// Bytes of row data in memory. Within [`ViewLimits::row_cache_bytes`] unless the rows
    /// the current frame shows are larger than that by themselves.
    #[must_use]
    pub fn row_cache_bytes(&self) -> usize {
        self.cache.bytes()
    }

    /// Number of row requests awaiting their response; never above
    /// [`ViewLimits::max_inflight_fetches`].
    #[must_use]
    pub fn inflight_fetches(&self) -> usize {
        self.inflight.len()
    }

    /// What the view holds in memory, part by part. O(visible rows + alt-screen rows).
    #[must_use]
    pub fn memory(&self) -> MemoryReport {
        MemoryReport {
            blocks: self.blocks.len(),
            block_metadata_bytes: self.blocks.bytes(),
            block_string_bytes: self.blocks.string_bytes(),
            row_cache_bytes: self.cache.bytes(),
            row_cache_pinned_bytes: self.cache.pinned_bytes(),
            alt_screen_bytes: self.alt_screen.as_ref().map_or(0, AltScreenView::bytes),
            pending_snapshot_blocks: self.pending.as_ref().map_or(0, |p| p.blocks.len()),
            pending_snapshot_bytes: self.pending.as_ref().map_or(0, |p| p.bytes),
            fetch_records: self.inflight.len() + self.damped.len(),
        }
    }

    /// Counters of what was ignored or dropped.
    #[must_use]
    pub fn stats(&self) -> ViewStats {
        ViewStats { evicted_chunks: self.cache.evicted(), ..self.stats }
    }

    /// Number of block-table entries looked at since the view was created or the counter
    /// was reset. With [`HeightIndex::node_visits`] it shows that a frame does not walk the
    /// history (spec §14.3 Spike B): the block table and the height index are the only
    /// parts of the view whose size is the number of blocks.
    #[must_use]
    pub fn block_visits(&self) -> u64 {
        self.blocks.visits()
    }

    /// Sets the [`block_visits`](Self::block_visits) counter to zero.
    pub fn reset_block_visits(&self) {
        self.blocks.reset_visits();
    }

    // ---- subscription ----------------------------------------------------------------

    /// The subscribe request for the view's current state: the last applied sequence number,
    /// the window, the width, `force_snapshot` after a refused message, and
    /// [`layout_cols`](Self::layout_cols), the width the row counts the view kept are for.
    ///
    /// [`frame`](Self::frame) returns this as [`Request::Subscribe`] whenever the view needs
    /// to subscribe: at the start, after a gap, after a refused message, and after
    /// [`connection_reset`](Self::connection_reset). The transport sends that one; this
    /// method is for inspection.
    #[must_use]
    pub fn subscribe_request(&self) -> pb::DocumentSubscribeRequest {
        pb::DocumentSubscribeRequest {
            document_id: self.document.to_bytes().to_vec(),
            last_seq: self.last_seq,
            window: Some(wire::window_message(self.window)),
            cols: self.cols,
            force_snapshot: self.force_snapshot,
            layout_cols: self.layout_cols(),
        }
    }

    /// The connection was lost or replaced, or the caller wants the view to try again after
    /// it gave up: forgets the row requests in flight, what was asked for in vain, and a
    /// half-received snapshot, and subscribes again from [`last_seq`](Self::last_seq) on the
    /// next [`frame`](Self::frame).
    ///
    /// No label changes here. A document that is sticky-unverified
    /// ([`verification_lost`](Self::verification_lost)) stays so through the reset. What the
    /// daemon answers first decides: a snapshot ends it, a replay keeps it for the whole
    /// conversation.
    ///
    /// What the old connection's window responses taught the view about the daemon's limits
    /// is forgotten ([`apply_window_response`](Self::apply_window_response)): the view asks
    /// for the width the UI set and for the window it wants again. The blocks, their row
    /// counts, and [`layout_cols`](Self::layout_cols) stay.
    pub fn connection_reset(&mut self) {
        self.inflight.clear();
        self.damped.clear();
        self.pending = None;
        self.restarts = 0;
        self.strikes = 0;
        self.ignored_replays = 0;
        self.link = Link::NeedSubscribe;
        self.daemon_cols = 0;
        self.subscribe_cols = None;
        self.windows_in_flight.clear();
        self.window_cap = None;
        self.range_cut = None;
        self.capped_ask = None;
        self.cut_window = None;
        self.cols_cap = None;
        self.adopt_cols(effective_cols(self.asked_cols, None));
        if let Some(lost) = &mut self.lost {
            lost.armed = true;
        }
    }

    /// Applies a subscribe response, or one page of it (spec §6.5 "Reliability").
    ///
    /// - A **replay** (`snapshot == false`) changes nothing: the deltas after `resume_seq`
    ///   follow. It is refused when it resumes after [`last_seq`](Self::last_seq). While the
    ///   view is asking for a snapshot (after a refused message) a replay is ignored and
    ///   counted in [`SyncState::AwaitingSnapshot`]: it answers an older request, and the
    ///   deltas it announces include the one that was refused. If the daemon never sends the
    ///   snapshot the view stays in that state: the transport owns the timeout and calls
    ///   [`connection_reset`](Self::connection_reset).
    /// - A **snapshot** replaces the block list and the alt screen, and `last_seq` becomes
    ///   `resume_seq`. Its pages must arrive in order (`page` 0, 1, 2, …), agree on
    ///   `resume_seq` and `total_blocks`, and add up to exactly `total_blocks` distinct
    ///   blocks. The document changes only when the last page has arrived; anything else is
    ///   refused whole. So no mix of pages, from this or another response, can install a
    ///   wrong block list.
    ///
    ///   **A restart** (contract C-1.4): `page == 0` while pages are pending means the
    ///   daemon started the snapshot over. The pages held are dropped and collecting begins
    ///   again with this page; the pages that follow must fit the new first page. Nothing of
    ///   the snapshot that was given up is ever installed, and a restart never adds to what
    ///   the view holds. After [`MAX_SNAPSHOT_RESTARTS`](super::MAX_SNAPSHOT_RESTARTS)
    ///   restarts for one subscribe request the next one is refused with
    ///   [`ViewError::SnapshotRestarts`] like any malformed response, so a daemon that
    ///   restarts for ever ends in [`SyncState::Failed`] after two rounds.
    ///
    ///   **A resync** (contract C-1.4, the comment on `DocumentSubscribeResponse` clarified
    ///   2026-11-15): after an internal inconsistency the daemon may send a view that is
    ///   live a new snapshot, page 0 under the id of the original subscribe request. It is
    ///   taken as any snapshot on the same connection: the view stays live and shows what it
    ///   has until the last page, which replaces the state (labels clamped while the
    ///   document is sticky-unverified, the user's collapse choices kept). It is not a
    ///   restart: the count of restarts is per snapshot being collected, and starts from
    ///   zero whenever a snapshot is installed or a replay taken, so a resync's own
    ///   restarts have the bound above to themselves.
    ///
    ///   Rows and measured heights of blocks whose revision, row count, and kind of layout
    ///   (active or closed) did not change are kept, and so are the user's collapse choices
    ///   and the measured chrome of every block that stays. The row counts are taken to be
    ///   for the width of the subscribe request the snapshot answers, unless the view has
    ///   sent another width since; then, and for a snapshot the view did not ask for, for no
    ///   known width ([`layout_cols`](Self::layout_cols)). While the document is
    ///   sticky-unverified ([`verification_lost`](Self::verification_lost)) the snapshot's
    ///   `Verified` labels are stored as `Unverified`, unless it is the daemon's first answer
    ///   after a [`connection_reset`](Self::connection_reset): that one is taken as sent. A
    ///   replay response, also one that is ignored or refused, ends that exception for the
    ///   conversation.
    ///
    /// On an error nothing is applied and collected pages are dropped. The first refusal
    /// makes the view ask for a snapshot on the next frame; a second one before 64 further
    /// deltas were applied makes it give up ([`SyncState::Failed`]). A view that has given
    /// up ignores every subscribe response, complete snapshots included, until
    /// [`connection_reset`](Self::connection_reset).
    pub fn apply_subscribe(
        &mut self,
        response: &pb::DocumentSubscribeResponse,
    ) -> Result<(), ViewError> {
        self.try_subscribe(response).map_err(|error| {
            self.pending = None;
            self.refuse(error)
        })
    }

    fn try_subscribe(&mut self, response: &pb::DocumentSubscribeResponse) -> Result<(), ViewError> {
        if matches!(self.link, Link::Failed(_)) {
            self.stats.ignored_while_failed += 1;
            return Ok(());
        }
        // The first answer to a subscribe request: the daemon has taken the request, and
        // from here on in the stream it lays this subscriber's closed blocks out at the
        // request's width, until the view asks for another one. Further pages, and a
        // snapshot the daemon starts (over) later under the same request, change nothing
        // about that. A response the view did not ask for says nothing about a width.
        if let Some(cols) = self.subscribe_cols.take() {
            self.daemon_cols = cols;
        }
        if !response.snapshot {
            // A replay continues the conversation the view was in: its labels stand, and so
            // does their loss. Only a snapshot that answers first after a reset may lift it;
            // a snapshot later in this conversation is clamped like any other.
            if let Some(lost) = &mut self.lost {
                lost.armed = false;
            }
            if self.force_snapshot {
                self.stats.ignored_replays += 1;
                self.ignored_replays += 1;
                return Ok(());
            }
            if response.resume_seq > self.last_seq {
                return Err(ViewError::ResumeAhead {
                    asked: self.last_seq,
                    got: response.resume_seq,
                });
            }
            self.pending = None;
            self.restarts = 0;
            self.link = Link::Live;
            return Ok(());
        }

        let limit = self.limits.max_blocks;
        if response.total_blocks > limit as u64 {
            return Err(ViewError::TooManyBlocks { limit });
        }
        let mut pending = if response.page == 0 {
            // The first page supersedes whatever was being collected: the daemon started
            // the snapshot over (contract C-1.4). The pages held are dropped here, so a
            // restart never adds to what the view holds; the count bounds the work.
            if self.pending.take().is_some() {
                self.stats.snapshot_restarts += 1;
                self.restarts = self.restarts.saturating_add(1);
                if self.restarts > MAX_SNAPSHOT_RESTARTS {
                    return Err(ViewError::SnapshotRestarts { limit: MAX_SNAPSHOT_RESTARTS });
                }
            }
            PendingSnapshot {
                resume_seq: response.resume_seq,
                total_blocks: response.total_blocks,
                next_page: 0,
                blocks: Vec::new(),
                fallbacks: Vec::new(),
                seen: HashSet::new(),
                bytes: 0,
                strings: 0,
            }
        } else {
            match self.pending.take() {
                Some(pending)
                    if pending.next_page == response.page
                        && pending.resume_seq == response.resume_seq
                        && pending.total_blocks == response.total_blocks =>
                {
                    pending
                }
                _ => return Err(ViewError::SnapshotPageMismatch),
            }
        };
        let received = pending.blocks.len() as u64 + response.blocks.len() as u64;
        if received > pending.total_blocks || (!response.more && received != pending.total_blocks) {
            return Err(ViewError::SnapshotPageMismatch);
        }
        pending.blocks.reserve(response.blocks.len());
        for info in &response.blocks {
            let (mut view, mut fallback) = wire::block(info)?;
            if !pending.seen.insert(view.id) {
                return Err(ViewError::DuplicateBlock(view.id));
            }
            // The same strings budget as the block table's: what is cut here is what the
            // table would cut when the snapshot is installed.
            let budget = self.limits.block_string_bytes;
            let strings = blocks::fit(&mut view, &mut fallback, pending.strings, budget);
            pending.strings += strings;
            pending.bytes += size_of::<BlockView>() + size_of::<Option<Box<str>>>() + strings;
            pending.blocks.push(view);
            pending.fallbacks.push(fallback);
        }
        // The alt screen comes with the last page only.
        let alt = response.alt_screen.as_ref().filter(|_| !response.more);
        self.stats.dropped_screen_first_rows += wire::dropped_in_page(&response.blocks, alt);
        if response.more {
            pending.next_page =
                pending.next_page.checked_add(1).ok_or(ViewError::SnapshotPageMismatch)?;
            self.pending = Some(pending);
            return Ok(());
        }
        // The alt screen comes in full with the last page; absent means there is none.
        let alt_screen = match &response.alt_screen {
            Some(alt) => wire::alt_screen(alt)?,
            None => None,
        };
        self.install_snapshot(pending, alt_screen);
        self.link = Link::Live;
        Ok(())
    }

    /// Records a refused message and decides how to go on: ask for a snapshot, or give up
    /// after [`MAX_STRIKES`] refusals with fewer than [`REFUSAL_WINDOW_DELTAS`] applied
    /// deltas between them.
    fn refuse(&mut self, error: ViewError) -> ViewError {
        self.stats.rejected_messages += 1;
        if matches!(self.link, Link::Failed(_)) {
            return error;
        }
        self.force_snapshot = true;
        if self.applied_since_refusal >= REFUSAL_WINDOW_DELTAS {
            self.strikes = 0;
        }
        self.applied_since_refusal = 0;
        self.strikes = self.strikes.saturating_add(1);
        self.link = if self.strikes >= MAX_STRIKES {
            Link::Failed(error.clone())
        } else {
            Link::NeedSubscribe
        };
        error
    }

    fn install_snapshot(&mut self, snapshot: PendingSnapshot, alt_screen: Option<AltPatch>) {
        let key = self.index.layout_key();
        let fresh = HeightIndex::new(self.index.row_height(), key);
        let old_index = std::mem::replace(&mut self.index, fresh);
        let old_blocks = self.blocks.take();
        self.blocks.reserve(snapshot.blocks.len());
        self.cursor_block = None;
        // A snapshot that is the first answer after a reset is the daemon's whole word on
        // what may be another state of the session: its labels are taken as sent. Any other
        // snapshot belongs to a conversation that said, or continued from, "verification is
        // lost", and is clamped.
        let lifted = self.lost.is_some_and(|lost| lost.armed);
        if lifted {
            self.lost = None;
        }
        // The trust epoch moves when `verification_lost` changed, when a block the view
        // keeps has another label, and when a block left.
        let mut relabelled = lifted;
        let mut kept = 0;

        for (mut view, fallback) in snapshot.blocks.into_iter().zip(snapshot.fallbacks) {
            clamp_trust(self.lost, &mut self.stats, &mut view);
            let id = view.id;
            let old = old_blocks.get(&id);
            kept += usize::from(old.is_some());
            relabelled |= old.is_some_and(|old| old.view.trust != view.trust);
            // Same revision, size, and kind of layout (the PTY's width for the active block,
            // the view's for a closed one): the rows and the height the view has are still
            // right.
            let closed = view.lifecycle.is_closed();
            let unchanged = old.is_some_and(|old| {
                old.view.revision == view.revision
                    && old.view.row_count == view.row_count
                    && old.view.lifecycle.is_closed() == closed
            });
            let was_collapsed = old.map(|old| Shown::of(&self.limits, old).is_collapsed());
            let holds_cursor = view.cursor.is_some();
            // The snapshot's counts are for the width of the request it answers.
            let mut state = BlockState::new(view, if closed { self.daemon_cols } else { 0 });
            state.fallback = fallback;
            if let Some(old) = old {
                state.collapse = old.collapse;
                state.chrome = old.chrome;
                state.chrome_measured = old.chrome_measured;
            }
            refresh_chrome(self.default_chrome.as_ref(), &self.limits, &mut state);
            if !unchanged {
                self.cache.drop_block(id);
            }
            let revision = state.view.revision;
            // Cannot fail: the snapshot's ids were checked to be distinct.
            if self.index.push(id, revision, estimate(&self.limits, &state)).is_err() {
                continue;
            }
            if unchanged
                && was_collapsed == Some(Shown::of(&self.limits, &state).is_collapsed())
                && let Some((height, true)) = old_index.height_of(id)
            {
                self.index.set_measured(id, revision, key, height);
            }
            self.blocks.insert(state);
            if holds_cursor {
                self.cursor_claimed(id, true);
            }
        }

        let gone: Vec<BlockId> =
            self.cache.block_ids().filter(|id| !self.blocks.contains(*id)).collect();
        for id in gone {
            self.cache.drop_block(id);
        }
        self.replace_alt_screen(alt_screen);
        self.last_seq = snapshot.resume_seq;
        self.force_snapshot = false;
        self.ignored_replays = 0;
        self.restarts = 0;
        self.list_complete = true;
        // The snapshot's ids are distinct, so `kept` counts each old block at most once.
        if relabelled || kept < old_blocks.len() {
            self.trust_epoch = self.trust_epoch.wrapping_add(1);
        }
    }

    // ---- deltas ----------------------------------------------------------------------

    /// Applies one frame of the delta stream (spec §6.5 "Reliability", §7.2).
    ///
    /// A delta is applied only when `seq == last_seq + 1`. An older one is a
    /// [`Duplicate`](DeltaOutcome::Duplicate). A later one is a [`Gap`](DeltaOutcome::Gap):
    /// nothing of it is applied and the next [`frame`](Self::frame) subscribes again.
    ///
    /// A delta is applied as a whole or not at all. It is refused with an error when it is
    /// malformed (an id of the wrong length, rows outside the stated row count, an opened
    /// block that exists or whose predecessor does not, more blocks than
    /// [`ViewLimits::max_blocks`], an oversized alt screen, a row of more than
    /// [`MAX_ROW_BYTES`](super::MAX_ROW_BYTES)). A block whose lifecycle or command metadata
    /// this build cannot read does not make the delta malformed: that block alone is marked
    /// [`BlockView::unreadable`]. The view then asks for a **snapshot** on the next frame (`force_snapshot`), so
    /// that the same delta is not replayed to it. If another message is refused before the
    /// view has applied 64 further deltas, the view gives up ([`SyncState::Failed`]) until
    /// [`connection_reset`](Self::connection_reset): a peer whose messages it cannot read
    /// costs one snapshot, not one per message.
    ///
    /// An op this build does not know, an op for a block the view does not have, and an op
    /// with an outdated revision are skipped and counted in [`stats`](Self::stats).
    ///
    /// Rows and revisions: a `rows` op patches the rows the view holds only when they are of
    /// the op's `base_revision`; rows of another revision are dropped first. An op that
    /// stands alone (`base_revision == revision`, contract C-1.4) applies whatever revision
    /// the view holds, and replaces the block's rows from its `first_row` to the end. When a
    /// delta leaves a block at a revision its rows were not brought to (a `block_changed`
    /// without `rows`), the block's rows are dropped and fetched again.
    ///
    /// Rows and widths (contract C-1.4, `RowsDelta.cols`): the rows of an op are stored
    /// only when they are laid out for the width the block is laid out at: the view's
    /// [`cols`](Self::cols) for a closed block, the PTY's (`cols == 0` on the wire) for the
    /// active one. **The block's lifecycle is the one it has when the whole delta has been
    /// applied**: in the delta that closes a block, every `rows` op for it, before or after
    /// the `block_changed`, is judged as a closed block's. Rows for another width are
    /// discarded and counted in [`ViewStats::discarded_row_deltas`]; that is not an error
    /// and asks for no snapshot. The op still brings the block to its revision (with its
    /// row count, the other width's, until the rows are fetched), the block's rows are
    /// dropped, and the next frame asks for them at the view's width. Such an op at the
    /// revision the view already holds changes nothing but the cursor, which is taken from
    /// every `rows` op whether or not its rows are kept.
    ///
    /// **The width of a patch speaks for the whole block as the patch leaves it** (the
    /// comment on `RowsDelta.cols`, clarified 2026-11-15): a patch on the revision the view
    /// holds (`base_revision` is that revision) keeps the rows below its `first_row`, and
    /// they are from then on rows at the patch's width. So a block that closes while the
    /// view's width is the PTY's keeps its rows: the delta that closes it carries
    /// `block_changed` and one such patch at the view's width, often with no row at all. A
    /// block that changes between active and closed keeps the rows the view holds only when
    /// a `rows` op of the same delta was stored for it; with no `rows` op, or only ones for
    /// another width, it keeps nothing.
    ///
    /// `verification_lost` (contract C-1.3) is applied in place, with the rest of its delta
    /// or not at all: every block the view holds is `Unverified` when this returns, and the
    /// document is sticky-unverified from the op's place in the delta on (see
    /// [`verification_lost`](Self::verification_lost)). Nothing else of a block changes: not
    /// its revision, its rows, its measured height, or the scroll position, and nothing is
    /// requested. It is never refused and never counted as unknown, whatever its reason
    /// says. The first one walks the block table once, O(blocks); every further one is O(1).
    pub fn apply_delta(&mut self, delta: &pb::DocumentDelta) -> Result<DeltaOutcome, ViewError> {
        if wire::document_id(&delta.document_id)? != self.document {
            return Err(ViewError::WrongDocument);
        }
        if delta.seq <= self.last_seq {
            self.stats.duplicate_deltas += 1;
            return Ok(DeltaOutcome::Duplicate);
        }
        // `last_seq < seq <= u64::MAX`, so the addition cannot overflow.
        let expected = self.last_seq + 1;
        if delta.seq != expected {
            self.stats.gaps += 1;
            if self.link == Link::Live {
                self.link = Link::NeedSubscribe;
            }
            return Ok(DeltaOutcome::Gap { expected, got: delta.seq });
        }
        let ops = self.plan(delta).map_err(|error| self.refuse(error))?;
        self.stats.dropped_screen_first_rows += wire::dropped_first_rows(delta);

        let mut pass = Pass::default();
        // The lifecycle each block has when the delta has been applied: its `rows` ops are
        // judged against that one, wherever in the delta they stand.
        for op in &ops {
            match op {
                Op::Open { view, .. } | Op::Change(view, _) => {
                    pass.closes.insert(view.id, view.lifecycle.is_closed());
                }
                Op::Remove(id) => {
                    pass.closes.remove(id);
                }
                _ => {}
            }
        }
        for op in ops {
            self.apply_op(op, &mut pass);
        }
        // Rows that this delta did not bring to the block's new revision are stale.
        for (&id, &rows_revision) in &pass.held {
            if self.blocks.get(id).is_some_and(|state| state.view.revision != rows_revision) {
                self.cache.drop_block(id);
            }
        }
        // A block that changed between active and closed is laid out at another width
        // (the PTY's, the view's). The rows the view holds stay only when a `rows` op of
        // this delta said that they are for the new one (contract C-1.4: a patch's width
        // speaks for the whole block as the patch leaves it); without one nothing is kept.
        // The same holds for a block that a `block_changed` gave another row count at the
        // revision it had.
        for (&id, &was_closed) in &pass.was_closed {
            if !pass.stored.contains_key(&id)
                && (pass.reflowed.contains(&id)
                    || self
                        .blocks
                        .get(id)
                        .is_some_and(|state| state.view.lifecycle.is_closed() != was_closed))
            {
                self.cache.drop_block(id);
            }
        }
        // Rows stored for a lifecycle the block did not end up with (its last
        // `block_changed` was skipped as outdated) are for a width it is not laid out at.
        for (&id, &cols) in &pass.stored {
            if self.blocks.get(id).is_some_and(|state| {
                layout_cols(state.view.lifecycle.is_closed(), self.cols) != Some(cols)
            }) {
                self.cache.drop_block(id);
                self.stats.discarded_row_deltas += 1;
            }
        }
        self.settle_labels(&pass);
        self.last_seq = delta.seq;
        self.applied_since_refusal = self.applied_since_refusal.saturating_add(1);
        self.cache.enforce();
        Ok(DeltaOutcome::Applied)
    }

    /// Validates every op of a delta against the wire rules and against the block list as it
    /// will be when the op is reached, without changing anything.
    fn plan(&self, delta: &pb::DocumentDelta) -> Result<Vec<Op>, ViewError> {
        use pb::document_op::Op as Wire;

        // Blocks opened (true) and removed (false) by earlier ops of this delta.
        let mut overlay: HashMap<BlockId, bool> = HashMap::new();
        let exists = |overlay: &HashMap<BlockId, bool>, id: BlockId| {
            overlay.get(&id).copied().unwrap_or_else(|| self.blocks.contains(id))
        };
        let mut count = self.blocks.len();
        let mut ops = Vec::with_capacity(delta.ops.len());
        for op in &delta.ops {
            ops.push(match &op.op {
                None => Op::Unknown,
                Some(Wire::BlockOpened(opened)) => {
                    let info =
                        opened.block.as_ref().ok_or(ViewError::Missing("block_opened.block"))?;
                    let (view, fallback) = wire::block(info)?;
                    let after = wire::opt_block_id("after_block", &opened.after_block)?;
                    if exists(&overlay, view.id) {
                        return Err(ViewError::DuplicateBlock(view.id));
                    }
                    if let Some(after) = after
                        && !exists(&overlay, after)
                    {
                        return Err(ViewError::UnknownPredecessor { block: view.id, after });
                    }
                    count += 1;
                    if count > self.limits.max_blocks {
                        return Err(ViewError::TooManyBlocks { limit: self.limits.max_blocks });
                    }
                    overlay.insert(view.id, true);
                    Op::Open { view, fallback, after }
                }
                Some(Wire::BlockChanged(info)) => {
                    let (view, fallback) = wire::block(info)?;
                    Op::Change(view, fallback)
                }
                Some(Wire::BlockRemoved(id)) => {
                    let id = wire::block_id("block_removed", id)?;
                    if exists(&overlay, id) {
                        overlay.insert(id, false);
                        count -= 1;
                    }
                    Op::Remove(id)
                }
                Some(Wire::Rows(rows)) => {
                    let block = wire::block_id("rows.block_id", &rows.block_id)?;
                    let fits = rows
                        .first_row
                        .checked_add(rows.rows.len() as u64)
                        .is_some_and(|end| end <= rows.row_count);
                    if !fits {
                        return Err(ViewError::RowsOutOfRange {
                            first_row: rows.first_row,
                            rows: rows.rows.len(),
                            limit: rows.row_count,
                        });
                    }
                    Op::Rows {
                        block,
                        cols: rows.cols,
                        base_revision: rows.base_revision,
                        revision: rows.revision,
                        first_row: rows.first_row,
                        row_count: rows.row_count,
                        rows: wire::rows(&rows.rows)?,
                        cursor: rows.cursor.as_ref().map(wire::cursor),
                    }
                }
                Some(Wire::AltScreen(alt)) => match wire::alt_screen(alt)? {
                    Some(patch) => Op::AltScreen(patch),
                    None => Op::AltScreenOff,
                },
                // Contract C-1.3. Nothing in it can be malformed: a reason this build does not
                // know still withdraws the labels.
                Some(Wire::VerificationLost(lost)) => {
                    Op::VerificationLost(wire::lost_reason(lost.reason))
                }
                Some(Wire::ScrollBlockToTop(id)) => {
                    Op::ScrollToTop(wire::block_id("scroll_block_to_top", id)?)
                }
            });
        }
        Ok(ops)
    }

    fn apply_op(&mut self, op: Op, pass: &mut Pass) {
        let held = &mut pass.held;
        match op {
            Op::Unknown => self.stats.unknown_ops += 1,
            Op::VerificationLost(reason) => match &mut self.lost {
                // Said again: no block is stored as verified, so nothing is left to withdraw.
                // This conversation has now said it itself: its snapshots are clamped too.
                Some(lost) => lost.armed = false,
                None => {
                    self.lost = Some(Lost { reason, armed: false });
                    self.blocks.withdraw_verified();
                    pass.lost = true;
                }
            },
            Op::Open { mut view, fallback, after } => {
                clamp_trust(self.lost, &mut self.stats, &mut view);
                let id = view.id;
                // `plan` checked that `after` exists and that `id` does not.
                let at = after.and_then(|after| self.index.index_of(after)).map_or(0, |at| at + 1);
                let holds_cursor = view.cursor.is_some();
                let counted = if view.lifecycle.is_closed() { self.daemon_cols } else { 0 };
                let mut state = BlockState::new(view, counted);
                state.fallback = fallback;
                refresh_chrome(self.default_chrome.as_ref(), &self.limits, &mut state);
                let estimate = estimate(&self.limits, &state);
                if self.index.insert(at, id, state.view.revision, estimate).is_ok() {
                    // Not held before this delta, unless an earlier op of it removed it.
                    pass.labels.entry(id).or_insert(None);
                    self.blocks.insert(state);
                    self.cursor_claimed(id, holds_cursor);
                } else {
                    self.stats.unknown_block_ops += 1;
                }
            }
            Op::Change(mut view, fallback) => {
                let id = view.id;
                let Some(state) = self.blocks.get(id) else {
                    self.stats.unknown_block_ops += 1;
                    return;
                };
                if view.revision < state.view.revision {
                    self.stats.stale_ops += 1;
                    return;
                }
                clamp_trust(self.lost, &mut self.stats, &mut view);
                pass.labels.entry(id).or_insert(Some(state.view.trust));
                held.entry(id).or_insert(state.view.revision);
                let was_collapsed = Shown::of(&self.limits, state).is_collapsed();
                let same_revision = view.revision == state.view.revision;
                let closed = view.lifecycle.is_closed();
                // Between the active block and a closed one the layout width changes: what
                // that means for the rows the view holds is decided when the whole delta
                // has been applied.
                pass.was_closed.entry(id).or_insert(state.view.lifecycle.is_closed());
                let reflowed = same_revision && view.row_count != state.view.row_count;
                // The count is for the width the daemon lays this subscriber's closed
                // blocks out at, when the view knows it (0: it does not), whether or not
                // that is the view's width now: the daemon has said it, and will not say
                // it again when the view comes back to that width without the daemon
                // having seen it leave. A count that is the one the view holds for its own
                // width at this revision (it came with rows for that width) is that
                // width's count still.
                let own = self.cols != 0 && state.counted() == self.cols;
                let counted = match closed {
                    false => 0,
                    true if same_revision && !reflowed && own => self.cols,
                    true => self.daemon_cols,
                };
                if reflowed {
                    // The same content laid out anew (another width): every row moved,
                    // unless a `rows` op of this delta says what the block's rows are.
                    pass.reflowed.insert(id);
                }
                self.cache.truncate(id, view.row_count);
                // The fallback text is the op's: absent means the block has none.
                self.blocks.set_view(view, fallback, counted);
                let Some(state) = self.blocks.get_mut(id) else { return };
                let recollapsed = was_collapsed != Shown::of(&self.limits, state).is_collapsed();
                let unmeasure = same_revision && (reflowed || recollapsed);
                let holds_cursor = state.view.cursor.is_some();
                let default = self.default_chrome.as_ref();
                Self::reindex(&mut self.index, &self.limits, default, state, unmeasure);
                self.cursor_claimed(id, holds_cursor);
            }
            Op::Remove(id) => {
                let Some(removed) = self.blocks.remove(id) else {
                    self.stats.unknown_block_ops += 1;
                    return;
                };
                pass.labels.entry(id).or_insert(Some(removed.view.trust));
                self.viewport.before_remove(&self.index, id);
                self.index.remove(id);
                self.cache.drop_block(id);
                held.remove(&id);
                pass.stored.remove(&id);
                pass.was_closed.remove(&id);
                pass.reflowed.remove(&id);
                self.cursor_claimed(id, false);
            }
            Op::Rows {
                block,
                cols,
                base_revision,
                revision,
                first_row,
                row_count,
                rows,
                cursor,
            } => {
                let far = self.far(block, row_count);
                let Some(state) = self.blocks.get_mut(block) else {
                    self.stats.unknown_block_ops += 1;
                    return;
                };
                if revision < state.view.revision {
                    self.stats.stale_ops += 1;
                    return;
                }
                let same_revision = revision == state.view.revision;
                // The width the block is laid out at when this delta has been applied
                // (contract C-1.4): the rows are stored only when they are for that width.
                let closed_now = state.view.lifecycle.is_closed();
                let closed = pass.closes.get(&block).copied().unwrap_or(closed_now);
                let fits = layout_cols(closed, self.cols) == Some(cols);
                if !fits {
                    self.stats.discarded_row_deltas += 1;
                    if same_revision {
                        // The same content, laid out for a width the view does not use:
                        // nothing in it is news about the rows. What the view holds for
                        // its own width stands, rows and row count. The cursor is not a
                        // matter of rows: it is taken as from any `rows` op.
                        state.view.cursor = cursor;
                        self.cursor_claimed(block, cursor.is_some());
                        return;
                    }
                    // A new revision, known only through this op. The rows are not kept, and
                    // those the view holds are of the old revision: all are fetched again.
                    // The row count is the other width's; it is the best there is until
                    // the rows arrive.
                    self.cache.drop_block(block);
                    pass.stored.remove(&block);
                } else {
                    // The rows the view holds are of the revision `held` has. A patch on
                    // that revision keeps the rows it does not replace, and its width
                    // speaks for them too (contract C-1.4): rows the view held for the
                    // active block, at the PTY's width, are the closed block's rows at
                    // the view's width when the patch that comes with the closing says
                    // so. Rows of another revision are dropped first (contract C-1.2).
                    let rows_revision = *held.entry(block).or_insert(state.view.revision);
                    if rows_revision != base_revision {
                        self.cache.drop_block(block);
                    }
                    // A patch that stands alone (`base_revision == revision`) replaces the
                    // block's rows from `first_row` to the end; any other leaves the rows
                    // it does not list as they are.
                    let keep = if base_revision == revision { first_row } else { row_count };
                    self.cache.truncate(block, keep.min(row_count));
                    self.cache
                        .insert(block, first_row, rows, self.frame_no, &|chunk| far.of(chunk));
                    pass.stored.insert(block, cols);
                }
                let was_collapsed = Shown::of(&self.limits, state).is_collapsed();
                let resized = row_count != state.view.row_count;
                state.view.revision = revision;
                state.view.row_count = row_count;
                state.view.cursor = cursor;
                held.insert(block, revision);
                let recollapsed = was_collapsed != Shown::of(&self.limits, state).is_collapsed();
                let unmeasure = same_revision && (resized || recollapsed);
                let holds_cursor = state.view.cursor.is_some();
                let default = self.default_chrome.as_ref();
                Self::reindex(&mut self.index, &self.limits, default, state, unmeasure);
                // The count is for the width of the rows it came with.
                self.blocks.set_counted(block, cols);
                self.cursor_claimed(block, holds_cursor);
            }
            Op::AltScreenOff => self.alt_screen = None,
            Op::AltScreen(patch) => self.patch_alt_screen(patch),
            Op::ScrollToTop(id) => {
                if self.blocks.contains(id) {
                    self.scroll_top = Some(id);
                } else {
                    self.stats.unknown_block_ops += 1;
                }
            }
        }
    }

    /// Ends a delta's work on trust labels: moves the trust epoch, by one, when the delta
    /// made the document sticky-unverified, or when a block the view held before the delta
    /// has another label now or is gone. `pass.labels` has the labels before the delta of
    /// the blocks its ops opened, replaced, or removed; a block no op named kept its label
    /// unless the document lost verification, which moves the epoch by itself.
    fn settle_labels(&mut self, pass: &Pass) {
        let changed = pass.lost
            || pass.labels.iter().any(|(id, before)| {
                before.is_some_and(|before| {
                    self.blocks.get(*id).is_none_or(|state| state.view.trust != before)
                })
            });
        if changed {
            self.trust_epoch = self.trust_epoch.wrapping_add(1);
        }
    }

    /// Keeps the cursor on one block: `id` holds it now (`holds`), or does not. A block that
    /// gains the cursor takes it from the block that had it.
    fn cursor_claimed(&mut self, id: BlockId, holds: bool) {
        if holds {
            if let Some(old) = self.cursor_block.filter(|old| *old != id)
                && let Some(state) = self.blocks.get_mut(old)
            {
                state.view.cursor = None;
            }
            self.cursor_block = Some(id);
        } else if self.cursor_block == Some(id) {
            self.cursor_block = None;
        }
    }

    /// Applies a change to the alt screen. Its revision rises, by one, when the patch
    /// changes something that can be seen: the screen is entered or has another size, a row
    /// has other content, or the cursor differs. A patch that repeats what is there leaves
    /// it alone.
    fn patch_alt_screen(&mut self, patch: AltPatch) {
        let AltPatch { cols, rows, first_row, changed, cursor } = patch;
        let mut seen = false;
        let alt = match &mut self.alt_screen {
            Some(alt) if alt.cols == cols && alt.rows == rows => alt,
            // Entered, or resized: the alt screen is never reflowed (spec §5.5 item 6); the
            // program redraws it.
            slot => {
                seen = true;
                slot.insert(AltScreenView {
                    cols,
                    rows,
                    // At most `MAX_ALT_SCREEN_ROWS` (checked by `wire::alt_screen`).
                    grid: vec![RowData::default(); rows as usize],
                    cursor: None,
                    revision: self.alt_revision,
                })
            }
        };
        for (slot, row) in alt.grid.iter_mut().skip(first_row as usize).zip(changed) {
            seen |= *slot != row;
            *slot = row;
        }
        seen |= alt.cursor != cursor;
        alt.cursor = cursor;
        if seen {
            // Above every revision an alt screen of this view had, also one that was left.
            self.alt_revision = self.alt_revision.wrapping_add(1);
            alt.revision = self.alt_revision;
        }
    }

    /// Replaces the alt screen with the one a snapshot carries in full; `None` when it
    /// carries none. A screen that is the one the view has keeps its revision.
    fn replace_alt_screen(&mut self, patch: Option<AltPatch>) {
        let before = self.alt_screen.take();
        if let Some(patch) = patch {
            self.patch_alt_screen(patch);
        }
        if let (Some(before), Some(alt)) = (before, &mut self.alt_screen)
            && (before.cols, before.rows, before.cursor) == (alt.cols, alt.rows, alt.cursor)
            && before.grid == alt.grid
        {
            alt.revision = before.revision;
        }
    }

    /// Brings the index entry of a block in line with its state, after giving a block that
    /// was never measured the default chrome for what it is now. `unmeasure` discards the
    /// measured height although the revision did not change: the height was measured for
    /// another row count or another way of showing the block (spec §5.6 invalidation).
    fn reindex(
        index: &mut HeightIndex,
        limits: &ViewLimits,
        default: Option<&DefaultChrome>,
        state: &mut BlockState,
        unmeasure: bool,
    ) {
        refresh_chrome(default, limits, state);
        let (id, revision) = (state.view.id, state.view.revision);
        let estimate = estimate(limits, state);
        if !unmeasure {
            index.update(id, revision, estimate);
        } else if let Some(at) = index.index_of(id) {
            // The index keeps a measurement for as long as the revision stands; taking the
            // block out and putting it back at the same position is how to drop it. A
            // viewport anchored to the block finds it again by id.
            index.remove(id);
            // Cannot fail: `at` was the block's position and the id was just removed.
            if index.insert(at, id, revision, estimate).is_err() {
                debug_assert!(false, "re-inserting a block at its own position failed");
            }
        }
    }

    /// How far the chunks of `block`, which has `row_count` rows, are from the viewport.
    /// O(log n).
    ///
    /// A viewport that follows output is at the end of the document and stays there: near is
    /// what is near the end, whatever the last frame showed. (A burst of output larger than
    /// the cache then keeps its newest rows, which the next frame shows.) Otherwise near is
    /// what is near the blocks and rows of the last frame.
    fn far(&self, block: BlockId, row_count: u64) -> Far {
        let at = self.index.index_of(block);
        if self.viewport.follow_output {
            let last_block = self.index.len().saturating_sub(1);
            let blocks = at.map_or(0, |at| last_block.saturating_sub(at));
            let last_chunk = row_count.saturating_sub(1) / self.cache.chunk_rows();
            return Far {
                blocks: blocks as u64,
                wanted: Some(last_chunk..last_chunk.saturating_add(1)),
            };
        }
        let visible = &self.focus_blocks;
        let blocks = match at {
            Some(at) if at < visible.start => visible.start - at,
            Some(at) if at >= visible.end && !visible.is_empty() => at - visible.end + 1,
            _ => 0,
        };
        let wanted =
            self.focus_chunks.iter().find(|(id, _)| *id == block).map(|(_, chunks)| chunks.clone());
        Far { blocks: blocks as u64, wanted }
    }

    // ---- rows ------------------------------------------------------------------------

    /// Applies the response to a [`Request::FetchRows`], together with that request.
    ///
    /// The daemon sends a row response after every delta that brought the block to the
    /// response's `revision` and before any delta that changes the block further (contract
    /// C-1.2). Applied in arrival order, a response therefore finds the block at exactly its
    /// revision. The rows are **stored** when all of this holds:
    ///
    /// 1. the request is one this view has in flight on this connection;
    /// 2. it was made for the current width;
    /// 3. the block still exists;
    /// 4. the response's `revision` is the block's revision now.
    ///
    /// Otherwise the response is **discarded** and counted: its rows may not be what the
    /// block holds. A row count that differs at the same revision is adopted (the daemon
    /// laid the block out for this view's width); the block's rows and measured height are
    /// dropped with it. Either way a closed block's count is for the view's width from
    /// then on ([`layout_cols`](Self::layout_cols)). The rows of the active block are the
    /// PTY's, whatever width the request named.
    ///
    /// The response is **refused** with an error, and nothing is stored, when it does not
    /// start at the request's first row, carries more rows than were asked for, carries rows
    /// past its own row count, or carries a row of more than
    /// [`MAX_ROW_BYTES`](super::MAX_ROW_BYTES). (No rows at all is not an error: the block
    /// may have fewer rows at this width than the view asked for.)
    ///
    /// A response that brings no row (discarded for its revision, refused, or empty) makes
    /// the view wait before it asks for the chunk again: [`FETCH_RETRY_BASE`](super::FETCH_RETRY_BASE)
    /// from `now`, doubling with every further fruitless fetch up to
    /// [`FETCH_RETRY_MAX`](super::FETCH_RETRY_MAX). See [`next_wakeup`](Self::next_wakeup).
    ///
    /// `now` is the caller's monotonic clock, as for [`frame`](Self::frame).
    pub fn apply_rows(
        &mut self,
        now: Duration,
        request: &pb::BlockRowsRequest,
        response: &pb::BlockRowsResponse,
    ) -> Result<(), ViewError> {
        let Some((key, sent)) = self.settle(request)? else {
            self.stats.discarded_fetches += 1;
            return Ok(());
        };
        let block = key.0;
        let far = self.far(block, response.row_count);
        let Some(state) = self.blocks.get_mut(block) else {
            self.stats.discarded_fetches += 1;
            return Ok(());
        };
        if request.cols != self.cols {
            self.stats.discarded_fetches += 1;
            return Ok(());
        }
        if response.revision != state.view.revision {
            self.stats.discarded_fetches += 1;
            self.damp(key, sent, now);
            return Ok(());
        }
        let count = response.rows.len();
        let refusal = if response.first_row != request.first_row {
            Some(ViewError::UnrequestedRows { asked: request.first_row, got: response.first_row })
        } else if count as u64 > u64::from(request.max_rows) {
            Some(ViewError::RowsOutOfRange {
                first_row: response.first_row,
                rows: count,
                limit: u64::from(request.max_rows),
            })
        } else if count > 0
            && response
                .first_row
                .checked_add(count as u64)
                .is_none_or(|end| end > response.row_count)
        {
            Some(ViewError::RowsOutOfRange {
                first_row: response.first_row,
                rows: count,
                limit: response.row_count,
            })
        } else {
            None
        };
        let rows = match (refusal, wire::rows(&response.rows)) {
            (Some(error), _) | (None, Err(error)) => {
                self.stats.rejected_messages += 1;
                self.damp(key, sent, now);
                return Err(error);
            }
            (None, Ok(rows)) => rows,
        };
        let closed = state.view.lifecycle.is_closed();
        if response.row_count != state.view.row_count {
            // The same revision laid out for this width: other rows, another height.
            self.cache.drop_block(block);
            state.view.row_count = response.row_count;
            let default = self.default_chrome.as_ref();
            Self::reindex(&mut self.index, &self.limits, default, state, true);
        }
        if closed {
            // The daemon laid the block out for the request's width, which is the view's:
            // the count is for it, whatever the count was for before.
            self.blocks.set_counted(block, self.cols);
        }
        if count == 0 {
            self.damp(key, sent, now);
            return Ok(());
        }
        self.cache.insert(block, response.first_row, rows, self.frame_no, &|chunk| far.of(chunk));
        self.cache.enforce();
        self.damped.remove(&key);
        Ok(())
    }

    /// A [`Request::FetchRows`] got no response (an error reply, a timeout): frees its slot.
    /// The rows are asked for again after a wait counted from `now`, or as soon as the block
    /// changes.
    pub fn fetch_failed(&mut self, now: Duration, request: &pb::BlockRowsRequest) {
        // A malformed request was never one of this view's.
        if let Ok(Some((key, sent))) = self.settle(request) {
            self.damp(key, sent, now);
        }
    }

    /// The time at which the UI should draw a frame although nothing arrived and the user
    /// did nothing: the earliest moment a chunk that is on screen, still lacks rows, and was
    /// fetched in vain may be asked for again. `None` when there is no such chunk, or when
    /// the wait is for something that wakes the UI anyway (a response to a request in
    /// flight, a subscribe response).
    ///
    /// The UI arms **one** timer for this time after every frame (and re-arms it when the
    /// value changes); when it fires, it draws a frame with the current time, which makes
    /// the request. A time that is not in the future means "draw a frame now". Chunks that
    /// left the screen never cause a wake-up: the view forgets them with the next frame.
    #[must_use]
    pub fn next_wakeup(&self) -> Option<Duration> {
        if self.link != Link::Live || self.inflight.len() >= self.limits.max_inflight_fetches {
            return None;
        }
        self.damped
            .iter()
            .filter(|(key, damped)| {
                !self.inflight.contains_key(key)
                    && self.blocks.get(key.0).is_some_and(|state| {
                        state.view.revision == damped.revision
                            && state.view.row_count == damped.row_count
                    })
                    && self.cache.has_missing(key.0, damped.wanted.clone())
            })
            .map(|(_, damped)| damped.due)
            .min()
    }

    /// Takes `request` out of the in-flight table. `None` when it is not there.
    fn settle(
        &mut self,
        request: &pb::BlockRowsRequest,
    ) -> Result<Option<(ChunkKey, Inflight)>, ViewError> {
        if wire::document_id(&request.document_id)? != self.document {
            return Err(ViewError::WrongDocument);
        }
        let block = wire::block_id("block_id", &request.block_id)?;
        let key = (block, request.first_row / self.cache.chunk_rows());
        match self.inflight.get(&key) {
            Some(sent)
                if sent.first_row == request.first_row
                    && sent.max_rows == request.max_rows
                    && sent.cols == request.cols =>
            {
                Ok(self.inflight.remove(&key).map(|sent| (key, sent)))
            }
            _ => Ok(None),
        }
    }

    /// Remembers that a fetch of chunk `key` brought no row, so that the chunk is not asked
    /// for again at once: not before a wait from `now` that doubles with every fruitless
    /// fetch in a row, from `FETCH_RETRY_BASE` up to `FETCH_RETRY_MAX`. The wait is void as
    /// soon as the block has another revision or row count than when the fetch was `sent`.
    ///
    /// Only chunks the current frame shows are remembered: a chunk that left the screen has
    /// nothing to wait for, and is asked for afresh if it comes into view again.
    fn damp(&mut self, key: ChunkKey, sent: Inflight, now: Duration) {
        self.stats.fruitless_fetches += 1;
        if !self.cache.is_pinned(key.0, key.1) {
            self.damped.remove(&key);
            return;
        }
        let failures = match self.damped.get(&key) {
            Some(d) if d.revision == sent.revision && d.row_count == sent.row_count => {
                d.failures.saturating_add(1)
            }
            _ => 1,
        };
        // The shift is capped so that the product cannot overflow before it is clamped.
        let wait =
            FETCH_RETRY_BASE.saturating_mul(1 << (failures - 1).min(16)).min(FETCH_RETRY_MAX);
        let wanted = sent.first_row..sent.first_row.saturating_add(u64::from(sent.max_rows));
        self.damped.insert(
            key,
            Damped {
                revision: sent.revision,
                row_count: sent.row_count,
                failures,
                due: now.saturating_add(wait),
                wanted,
            },
        );
    }

    // ---- layout and scrolling --------------------------------------------------------

    /// The pane's width or font changed (spec §5.5 item 6, §7.2 "DPI"). O(1) in the number
    /// of blocks.
    ///
    /// Every measured height becomes an estimate again. When the width changes, every
    /// cached row is dropped (rows are laid out for a width) and the next frame sends the
    /// new width with the window and asks for the visible rows again. The viewport keeps
    /// its anchor. The row counts of closed blocks are the old width's until the daemon
    /// sends the new ones or the rows are fetched: see [`layout_cols`](Self::layout_cols).
    ///
    /// The view asks for at most [`MAX_COLS`](super::MAX_COLS) columns, and for no more
    /// than a window response on this connection gave in place of a wider request:
    /// [`cols`](Self::cols) is the width in effect. Setting the width that is already set
    /// changes nothing, also when the width in effect is a narrower one.
    pub fn set_layout(&mut self, cols: u32, row_height: u64, key: LayoutKey) {
        self.index.set_layout(row_height, key);
        if cols != self.asked_cols {
            self.asked_cols = cols;
            if self.adopt_cols(effective_cols(cols, self.cols_cap)) {
                self.window_dirty = true;
            }
        }
    }

    /// Makes `cols` the width closed blocks are laid out at. Returns false when it already
    /// is. Otherwise every cached row and every measured height is void, and the row
    /// requests in flight are forgotten: their responses are for the old width and will be
    /// dropped.
    fn adopt_cols(&mut self, cols: u32) -> bool {
        if cols == self.cols {
            return false;
        }
        self.cols = cols;
        self.cache.clear();
        self.inflight.clear();
        self.damped.clear();
        // The index voids measurements only when its key or row height changes. A new width
        // voids them too, whatever key the caller uses: switch to another key and back.
        let (row_height, key) = (self.index.row_height(), self.index.layout_key());
        let other = LayoutKey { metrics: key.metrics.wrapping_add(1), ..key };
        self.index.set_layout(row_height, other);
        self.index.set_layout(row_height, key);
        true
    }

    /// Applies the response to a [`Request::SetWindow`], together with that request
    /// (contract C-1.4: the response carries the window and the width **in effect** after
    /// the daemon applied its limits). Hand it over in its place among the deltas, as it
    /// arrived.
    ///
    /// - **The daemon's width.** The response's `cols` is the width the daemon *will* lay
    ///   closed blocks out for: it debounces a width change, and the reply comes first. So
    ///   the response says nothing about the row counts that follow it, and
    ///   [`layout_cols`](Self::layout_cols) does not depend on it.
    /// - **A clamped width** (`cols` differs from the request's, and the view still asks for
    ///   the request's): the width in effect becomes the view's own, [`cols`](Self::cols).
    ///   Rows are requested and laid out for it, cached rows and measured heights are void
    ///   as after a [`set_layout`](Self::set_layout), and no request is made to say so: the
    ///   daemon is there already. A width that was lowered is remembered: a wider one is
    ///   not asked for again on this connection, whatever `set_layout` is given.
    /// - **A clamped window** (the window differs from the request's): when the view still
    ///   has the window it asked for, the one in effect becomes its own (it is what
    ///   [`subscribe_request`](Self::subscribe_request) names from then on). The view does
    ///   not ask for the refused window again. Fewer tail blocks than asked for are the
    ///   daemon's limit: the view asks for no more than that from then on, with a smaller
    ///   margin. A shorter block range is not proof of a limit (the daemon resolves a range
    ///   to the blocks it holds, and a removal may reach the view after the response): the
    ///   view asks for what fits that many blocks only while it still wants the range that
    ///   was cut, and asks for a range it moves to in full; a grant of more blocks forgets
    ///   the cut. So a daemon that clamps is asked once or twice per window, not once per
    ///   frame.
    ///
    /// - **No window** (absent, or the empty one): a valid answer. The request named no
    ///   block the daemon holds (a block was removed meanwhile, or the range was reversed),
    ///   and no block's rows are pushed until the next request. The width is taken as
    ///   above; the view keeps the window it wants, shows what it fetches, and asks again
    ///   when it wants a window of other blocks, which it does as soon as the removal has
    ///   reached it. A `cols` of 0 (an older daemon's response) changes no width.
    ///
    /// What was learned is forgotten with [`connection_reset`](Self::connection_reset).
    ///
    /// **Ignored**, and counted in [`ViewStats::ignored_window_responses`], when the request
    /// is not one this view made on this connection and still awaits the answer to: a
    /// response that arrives after [`connection_reset`](Self::connection_reset), a second
    /// answer, an answer to a request older than one already answered (responses come in
    /// the order of their requests), or to one of more than 16 left unanswered.
    ///
    /// Refused with an error, and nothing is adopted, when the request is for another
    /// document or a window holds an id that is not an id. A refusal is counted and has no
    /// other consequence: the view stays in step.
    pub fn apply_window_response(
        &mut self,
        request: &pb::DocumentSetWindowRequest,
        response: &pb::DocumentSetWindowResponse,
    ) -> Result<(), ViewError> {
        self.try_window_response(request, response).inspect_err(|_| {
            self.stats.rejected_messages += 1;
        })
    }

    fn try_window_response(
        &mut self,
        request: &pb::DocumentSetWindowRequest,
        response: &pb::DocumentSetWindowResponse,
    ) -> Result<(), ViewError> {
        if wire::document_id(&request.document_id)? != self.document {
            return Err(ViewError::WrongDocument);
        }
        let asked = request.window.as_ref().map(wire::window).transpose()?.flatten();
        // An absent or empty window in effect is a valid answer (contract C-1.4): the request
        // named no block the daemon holds, and no block's rows are pushed until the next
        // request.
        let given = response.window.as_ref().map(wire::window).transpose()?.flatten();
        // The request must be one the view made on this connection and has no answer to.
        let awaited = asked.and_then(|asked| {
            self.windows_in_flight.iter().position(|sent| *sent == (asked, request.cols))
        });
        let (Some(asked), Some(awaited)) = (asked, awaited) else {
            self.stats.ignored_window_responses += 1;
            return Ok(());
        };
        // Responses come in the order of their requests: what was asked before this one has
        // been answered or will not be.
        self.windows_in_flight.drain(..=awaited);

        if response.cols != 0 && response.cols != request.cols && request.cols == self.cols {
            if response.cols < request.cols {
                self.cols_cap = Some(response.cols);
            }
            self.adopt_cols(response.cols.min(MAX_COLS));
        }

        let Some(given) = given else {
            // No window is in effect. The view keeps the one it wants (it is what a new
            // subscription asks for) and does not ask for it again: the rows it shows are
            // fetched, and a window that names other blocks is asked for when it wants one.
            self.cut_window = Some(asked);
            return Ok(());
        };
        let blocks = |window: Window| match window {
            Window::Tail(blocks) => Some(blocks),
            Window::Range(first, last) => {
                let (first, last) = (self.index.index_of(first)?, self.index.index_of(last)?);
                u32::try_from(last.checked_sub(first)?.saturating_add(1)).ok()
            }
        };
        if given == asked {
            if self.cut_window == Some(asked) {
                // The daemon gives it now.
                self.cut_window = None;
            }
            // More blocks than a range that was cut had: whatever made that one smaller
            // (the daemon's limit, or blocks it no longer held), it bounds nothing now.
            if let (Some((_, cut)), Some(got)) = (self.range_cut, blocks(given))
                && got > cut
            {
                self.range_cut = None;
            }
            return Ok(());
        }
        self.cut_window = Some(asked);
        if let (Some(wanted), Some(got)) = (blocks(asked), blocks(given))
            && got < wanted
        {
            let got = got.max(1);
            match asked {
                // A tail is cut for the daemon's limit only.
                Window::Tail(_) => self.window_cap = Some(got),
                // A range that was itself sized by the cut of another: that cut stands, with
                // the smaller count.
                Window::Range(..) if self.capped_ask == Some(asked) => {
                    if let Some((_, cut)) = &mut self.range_cut {
                        *cut = got;
                    }
                }
                // A range asked for in full (see `range_cut`).
                Window::Range(..) => self.range_cut = Some((asked, got)),
            }
        }
        if self.window == asked {
            self.window = given;
        }
        Ok(())
    }

    /// Records the height a block had when the UI laid it out. Ignored, returning false,
    /// when `revision` is not the block's current revision (spec §5.6 invalidation key). A
    /// recorded height is dropped again when the block's revision, its row count, the way it
    /// is shown (collapsed or not), the width, or the layout key changes.
    ///
    /// The view remembers what the layout added to the block's rows (its **chrome**: header,
    /// padding; `height − rows × row height`) and includes it in the block's estimates from
    /// then on. A block that changes with every delta, like the active one, therefore keeps
    /// the height the UI gives it between the delta and the next layout, and a viewport that
    /// follows it does not shift back and forth.
    ///
    /// The first measurement of a block replaces its default chrome
    /// ([`set_default_chrome`](Self::set_default_chrome)) for good. Like every change of a
    /// height it leaves the viewport's anchor alone: what is at the top edge, and everything
    /// above it, stays where it is on screen, whether the block is above or below.
    pub fn set_measured(&mut self, block: BlockId, revision: u64, height: u64) -> bool {
        let key = self.index.layout_key();
        if !self.index.set_measured(block, revision, key, height) {
            return false;
        }
        if let Some(state) = self.blocks.get_mut(block) {
            let rows = Shown::of(&self.limits, state).display_rows();
            let chrome = height.saturating_sub(rows.saturating_mul(self.index.row_height()));
            state.chrome_measured = true;
            if state.chrome != chrome {
                state.chrome = chrome;
                // The revision stands, so the measurement does; the estimate under it
                // changes.
                Self::reindex(&mut self.index, &self.limits, None, state, false);
            }
        }
        true
    }

    /// Sets the estimate for the **chrome** of every block the UI has not measured yet: the
    /// height of what is not a row (a command header, an error box, padding), in layout
    /// units. `estimate` is given the block's metadata (kind, command metadata, lifecycle,
    /// `unreadable`, …) and whether the block is shown collapsed, and may depend on nothing
    /// else: it is called again whenever one of the two changes, and for every block that
    /// arrives.
    ///
    /// Without it a block that was never laid out is as tall as its rows. A block with a
    /// header and no rows then has no height, is in no [`FramePlan`], and is never measured;
    /// and every header appears one frame after its block. With it such a block has the
    /// estimate's height from the message that brings it, is planned with
    /// `measured == false`, and is measured: [`set_measured`](Self::set_measured) then
    /// replaces the estimate for that block for good.
    ///
    /// Call it again when the estimate changes (another font, another theme): the blocks
    /// never measured get the new value; measured chrome is not touched. The call is one
    /// pass over the block table, plus an index update, O(log blocks), for each block whose
    /// estimate differs from the value it had. [`frame`](Self::frame) costs what it cost
    /// before. Do not call it per frame.
    pub fn set_default_chrome(
        &mut self,
        estimate: impl Fn(&BlockView, bool) -> u64 + Send + Sync + 'static,
    ) {
        self.default_chrome = Some(DefaultChrome(Box::new(estimate)));
        let (index, limits) = (&mut self.index, &self.limits);
        let default = self.default_chrome.as_ref();
        self.blocks.for_each_mut(|state| {
            let before = state.chrome;
            refresh_chrome(default, limits, state);
            if state.chrome != before {
                Self::reindex(index, limits, default, state, false);
            }
        });
    }

    /// Expands a block (`true`), or returns it to the automatic rule (`false`): the same as
    /// [`set_collapsed`](Self::set_collapsed) with `Some(false)` and with `None`. Returns
    /// false when the block is unknown.
    pub fn set_expanded(&mut self, block: BlockId, expanded: bool) -> bool {
        self.set_collapsed(block, if expanded { Some(false) } else { None })
    }

    /// The user's choice of how a block is shown (spec §4.6 "collapse/expand"):
    ///
    /// - `Some(true)`: collapsed to the head and the tail preview with one row for the rows
    ///   between them, whatever the block's size. It takes effect when
    ///   [`collapsible`](Self::collapsible) is true: the block is closed and has more rows
    ///   than the previews show. Until then (the block is still active, or too short) the
    ///   block is shown whole and the choice waits.
    /// - `Some(false)`: expanded, every row, also above
    ///   [`ViewLimits::collapse_limit_rows`].
    /// - `None`: the automatic rule again: collapsed when it is closed and has more rows
    ///   than the limit.
    ///
    /// The choice stays with the block whatever the daemon sends for it: through deltas
    /// (new revisions, reflows, the block finishing) and through snapshots, for as long as
    /// the view holds the block. A block that is removed takes its choice with it. Rows are
    /// requested for what is shown: the previews only while the block is collapsed. A
    /// measured height is void when the way the block is shown changed. Returns false when
    /// the block is unknown.
    pub fn set_collapsed(&mut self, block: BlockId, collapsed: Option<bool>) -> bool {
        let Some(state) = self.blocks.get_mut(block) else { return false };
        let was_collapsed = Shown::of(&self.limits, state).is_collapsed();
        state.collapse = collapsed;
        let unmeasure = was_collapsed != Shown::of(&self.limits, state).is_collapsed();
        let default = self.default_chrome.as_ref();
        Self::reindex(&mut self.index, &self.limits, default, state, unmeasure);
        true
    }

    /// Sets the height of the viewport in layout units.
    pub fn set_viewport_height(&mut self, height: u64) {
        self.viewport.height = height;
    }

    /// Restores a pane's persisted scroll position (spec §3.1 "Pane"). It takes effect in
    /// the first [`frame`](Self::frame) in which the anchor's block is known, or once a
    /// snapshot has delivered the complete block list; a scroll before that cancels it.
    pub fn restore_viewport(&mut self, anchor: ScrollAnchor, follow_output: bool) {
        self.restore = Some((anchor, follow_output));
    }

    /// A user scroll by `delta` layout units; negative is up ([`Viewport::scroll_by`]).
    pub fn scroll_by(&mut self, delta: i64) {
        if delta == 0 {
            return;
        }
        self.restore = None;
        self.viewport.scroll_by(&self.index, delta);
    }

    /// Moves the top edge to an absolute offset ([`Viewport::scroll_to_offset`]).
    pub fn scroll_to_offset(&mut self, top: u64) {
        self.restore = None;
        self.viewport.scroll_to_offset(&self.index, top);
    }

    /// Jumps to the end and follows output again ([`Viewport::scroll_to_end`]).
    pub fn scroll_to_end(&mut self) {
        self.restore = None;
        self.viewport.scroll_to_end(&self.index);
    }

    // ---- the frame -------------------------------------------------------------------

    /// Everything needed for the next frame, and the requests it implies. Call it once per
    /// frame, after the frame's deltas and responses have been applied.
    ///
    /// `overdraw` extends the viewport on both sides, in layout units. Rows are counted from
    /// a block's top edge: a UI that draws a header above the rows passes at least the
    /// header's height, so the rows under the header are loaded too.
    ///
    /// Costs O(visible blocks and rows + log n): no step walks the block list, and nothing
    /// allocated is proportional to the document (spec §14.3 Spike B).
    ///
    /// `now` is the caller's monotonic clock: the time since any fixed origin, never going
    /// back. The view has no clock of its own; it uses `now` only to space out repeated
    /// fetches (see [`next_wakeup`](Self::next_wakeup)).
    ///
    /// A frame with nothing new to show asks for nothing: every request is made once, a
    /// chunk in flight is not asked for again, and a chunk whose fetch brought no row is
    /// asked for again only after a wait or when its block changed.
    ///
    /// The plan borrows the view: take what is needed from it (the requests are owned)
    /// before calling the view again.
    pub fn frame(&mut self, now: Duration, overdraw: u64) -> FramePlan<'_> {
        self.frame_no += 1;
        self.apply_restore();
        if let Some(block) = self.scroll_top.take()
            && self.viewport.scroll_block_to_top(&self.index, block)
        {
            self.restore = None;
        }
        self.viewport.on_content_changed(&self.index);
        let visible = self.viewport.visible(&self.index, overdraw);

        let mut requests = Vec::new();
        self.update_window(&visible);
        match self.link {
            Link::NeedSubscribe => {
                // The subscribe request carries the window and the width.
                requests.push(Request::Subscribe(self.subscribe_request()));
                self.link = Link::Awaiting;
                self.pending = None;
                self.restarts = 0;
                self.subscribe_cols = Some(self.cols);
                self.window_dirty = false;
            }
            Link::Live if self.window_dirty => {
                if self.windows_in_flight.len() >= MAX_WINDOWS_IN_FLIGHT {
                    self.windows_in_flight.pop_front();
                }
                if self.cols != self.daemon_cols {
                    // The daemon will lay closed blocks out for another width, from a
                    // moment the view cannot know: the counts that arrive from now on are
                    // for a width it does not know.
                    self.daemon_cols = 0;
                }
                self.windows_in_flight.push_back((self.window, self.cols));
                requests.push(Request::SetWindow(pb::DocumentSetWindowRequest {
                    document_id: self.document.to_bytes().to_vec(),
                    window: Some(wire::window_message(self.window)),
                    cols: self.cols,
                }));
                self.window_dirty = false;
            }
            Link::Live | Link::Awaiting | Link::Failed(_) => {}
        }

        // Pin what is on screen, and ask for what is missing.
        self.cache.begin_frame();
        self.focus_blocks = visible.indices.clone();
        self.focus_chunks.clear();
        let live = self.link == Link::Live;
        let per_chunk = self.cache.chunk_rows();
        let mut segments = Vec::with_capacity(visible.blocks.len());
        for block in &visible.blocks {
            let Some(state) = self.blocks.get(block.id) else {
                segments.push(None);
                continue;
            };
            let (revision, row_count) = (state.view.revision, state.view.row_count);
            let shown = Shown::of(&self.limits, state);
            let can_collapse = collapsible(&self.limits, &state.view);
            let (rows, tail_rows, hidden) = shown.rows_for(&block.rows);
            let (bounds, tail_bounds) = shown.bounds();
            let mut chunks: Option<Range<u64>> = None;
            for (wanted, bounds) in [(&rows, &bounds), (&tail_rows, &tail_bounds)] {
                if wanted.is_empty() {
                    continue;
                }
                self.cache.want(block.id, wanted.clone(), self.frame_no);
                let (first, end) = (wanted.start / per_chunk, (wanted.end - 1) / per_chunk + 1);
                chunks = Some(chunks.map_or(first..end, |c| c.start.min(first)..c.end.max(end)));
                if live {
                    let shape = (revision, row_count);
                    self.plan_fetches(now, block.id, shape, wanted, bounds, &mut requests);
                }
            }
            if let Some(chunks) = chunks {
                self.focus_chunks.push((block.id, chunks));
            }
            segments.push(Some((rows, tail_rows, hidden, can_collapse)));
        }
        // What the previous frame showed and this one does not is no longer protected, and
        // no longer waited for.
        self.damped.retain(|key, _| self.cache.is_pinned(key.0, key.1));
        self.cache.enforce();
        if self.cache.bytes() > self.limits.row_cache_bytes {
            self.stats.frames_over_budget += 1;
        }

        let this = &*self;
        let mut shown_blocks = Vec::with_capacity(visible.blocks.len());
        for (block, segment) in visible.blocks.into_iter().zip(segments) {
            let (Some(state), Some((rows, tail_rows, hidden, collapsible))) =
                (this.blocks.get(block.id), segment)
            else {
                continue;
            };
            let mut loaded = Vec::new();
            this.cache.collect(block.id, rows.clone(), &mut loaded);
            this.cache.collect(block.id, tail_rows.clone(), &mut loaded);
            shown_blocks.push(VisibleRows {
                block: &state.view,
                index: block.index,
                top: block.top,
                height: block.height,
                measured: block.measured,
                span: block.span,
                rows,
                tail_rows,
                hidden,
                collapsible,
                fallback_text: state.fallback.as_deref(),
                loaded,
            });
        }
        FramePlan {
            visible: shown_blocks,
            top_offset: visible.top_offset,
            requests,
            alt_screen: this.alt_screen.as_ref(),
        }
    }

    fn apply_restore(&mut self) {
        if let Some((anchor, follow_output)) = self.restore
            && (self.list_complete || anchor.block.is_none_or(|block| self.index.contains(block)))
        {
            self.restore = None;
            self.viewport = Viewport::restore(anchor, follow_output, self.viewport.height);
        }
    }

    /// Recomputes the subscription window (spec §6.5 "Viewport subscriptions").
    ///
    /// Following output, the window is the newest blocks from the first visible one on, plus
    /// the margin. Otherwise it is the visible blocks plus the margin on each side. A window
    /// that still covers the visible blocks plus half the margin is kept, so a scroll by a
    /// row does not move it.
    ///
    /// What the daemon was seen to give bounds what is asked for
    /// ([`apply_window_response`](Self::apply_window_response)): no more blocks than a tail
    /// it cut had (the margin shrinks to fit), never again the window the daemon last
    /// answered with another one, and, while the view still wants a range the daemon cut,
    /// no more blocks than it gave for that range. A range the view moves to is asked for in
    /// full.
    fn update_window(&mut self, visible: &VisibleRange) {
        let len = self.index.len();
        let wanted = match (visible.first(), visible.last()) {
            (Some(first), Some(last)) if !self.viewport.follow_output => {
                // The margin that fits `cap` blocks around the visible ones.
                let fits = |cap: Option<u32>| {
                    let room = cap.map_or(usize::MAX, |cap| {
                        (cap as usize).saturating_sub(last - first + 1) / 2
                    });
                    self.limits.margin_blocks.min(room)
                };
                // In full: within the limit a tail showed. Tight: within a range cut too.
                let full = fits(self.window_cap);
                let cut = self.range_cut.map(|(_, blocks)| blocks);
                let tight = fits(match (self.window_cap, cut) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                });
                let half = tight / 2;
                let covered = match self.window {
                    Window::Range(from, to) => {
                        match (self.index.index_of(from), self.index.index_of(to)) {
                            (Some(from), Some(to)) => {
                                first.saturating_sub(half) >= from
                                    && last.saturating_add(half).min(len.saturating_sub(1)) <= to
                            }
                            _ => false,
                        }
                    }
                    Window::Tail(_) => false,
                };
                if covered {
                    None
                } else {
                    // A window the view moves to is asked for in full. While the view still
                    // wants the range the daemon cut, it asks for what fits the blocks the
                    // daemon gave instead.
                    let range = |margin| {
                        subscription_window(&self.index, visible, margin)
                            .map(|(from, to)| Window::Range(from, to))
                    };
                    let wanted = range(full);
                    match self.range_cut {
                        Some((cut, _)) if wanted == Some(cut) => {
                            let capped = range(tight);
                            self.capped_ask = capped;
                            capped
                        }
                        _ => wanted,
                    }
                }
            }
            (first, _) => {
                let margin = self.limits.margin_blocks;
                let need = first.map_or(0, |first| len.saturating_sub(first));
                let capped = |blocks: u32| blocks.min(self.window_cap.unwrap_or(u32::MAX));
                match self.window {
                    Window::Tail(sent)
                        if sent >= capped(tail_blocks(need, margin / 2))
                            && sent <= tail_blocks(need, margin.saturating_mul(2)) =>
                    {
                        None
                    }
                    _ => Some(Window::Tail(capped(tail_blocks(need, margin)))),
                }
            }
        };
        if let Some(window) = wanted
            && window != self.window
            && Some(window) != self.cut_window
        {
            self.window = window;
            self.window_dirty = true;
        }
    }

    /// Asks for the rows of `wanted` that are not in memory, one request per chunk. Skipped:
    /// chunks in flight, and chunks whose last fetch brought no row while the block is as it
    /// was then (`shape` is its revision and row count) and the wait is not over. Stops at
    /// the in-flight limit. A request covers every missing row of its chunk inside `bounds`.
    fn plan_fetches(
        &mut self,
        now: Duration,
        block: BlockId,
        shape: (u64, u64),
        wanted: &Range<u64>,
        bounds: &Range<u64>,
        requests: &mut Vec<Request>,
    ) {
        if wanted.is_empty() {
            return;
        }
        let (revision, row_count) = shape;
        let per_chunk = self.cache.chunk_rows();
        for chunk in wanted.start / per_chunk..=(wanted.end - 1) / per_chunk {
            if self.inflight.len() >= self.limits.max_inflight_fetches {
                return;
            }
            let key = (block, chunk);
            if self.inflight.contains_key(&key) {
                continue;
            }
            let rows = self.cache.chunk_range(chunk);
            let part = wanted.start.max(rows.start)..wanted.end.min(rows.end);
            if !self.cache.has_missing(block, part.clone()) {
                // Nothing of this chunk is wanted and missing: nothing to wait for either.
                self.damped.remove(&key);
                continue;
            }
            let outdated = match self.damped.get_mut(&key) {
                Some(d) if d.revision == revision && d.row_count == row_count => {
                    d.wanted = part;
                    if now < d.due {
                        continue;
                    }
                    false
                }
                // The block changed since the fruitless fetch: ask at once.
                Some(_) => true,
                None => false,
            };
            if outdated {
                self.damped.remove(&key);
            }
            let Some(span) = self.cache.missing_span(block, chunk, bounds) else { continue };
            // A span lies inside one chunk, which has at most `MAX_CHUNK_ROWS` rows.
            let max_rows = u32::try_from(span.end - span.start).unwrap_or(u32::MAX);
            let sent =
                Inflight { first_row: span.start, max_rows, cols: self.cols, revision, row_count };
            self.inflight.insert(key, sent);
            requests.push(Request::FetchRows(pb::BlockRowsRequest {
                document_id: self.document.to_bytes().to_vec(),
                block_id: block.to_bytes().to_vec(),
                first_row: span.start,
                max_rows,
                cols: self.cols,
            }));
        }
    }

    /// Checks the invariants that tie the parts of the view together; for tests.
    #[cfg(test)]
    pub(super) fn validate(&self) -> Result<(), String> {
        self.index.validate().map_err(|violation| violation.to_string())?;
        self.cache.validate()?;
        if self.index.len() != self.blocks.len() {
            return Err(format!("{} indexed, {} known", self.index.len(), self.blocks.len()));
        }
        if self.blocks.len() > self.limits.max_blocks {
            return Err(format!("{} blocks", self.blocks.len()));
        }
        if self.blocks.string_bytes() != self.blocks.recount() {
            return Err("block metadata byte count is stale".to_owned());
        }
        let cursors: Vec<BlockId> = self
            .blocks
            .iter()
            .filter(|state| state.view.cursor.is_some())
            .map(|state| state.view.id)
            .collect();
        if cursors.len() > 1 || cursors.first().copied() != self.cursor_block {
            return Err(format!("cursor on {cursors:?}, recorded on {:?}", self.cursor_block));
        }
        for state in self.blocks.iter() {
            let id = state.view.id;
            if self.lost.is_some() && state.view.trust == Trust::Verified {
                return Err(format!("block {id} is verified in a document that lost verification"));
            }
            let info = self.index.info(id).ok_or(format!("block {id} is not indexed"))?;
            if info.revision != state.view.revision {
                return Err(format!("block {id}: index revision {}", info.revision));
            }
            if !state.chrome_measured {
                let collapsed = Shown::of(&self.limits, state).is_collapsed();
                let default =
                    self.default_chrome.as_ref().map_or(0, |d| (d.0)(&state.view, collapsed));
                if state.chrome != default {
                    return Err(format!(
                        "block {id}: chrome {} is not the default {default}",
                        state.chrome
                    ));
                }
            }
            if !info.measured {
                let rows = Shown::of(&self.limits, state).display_rows();
                let height =
                    rows.saturating_mul(self.index.row_height()).saturating_add(state.chrome);
                if info.height != height {
                    return Err(format!("block {id}: estimate {} != {height}", info.height));
                }
            }
        }
        if let Some(block) = self.cache.block_ids().find(|id| !self.blocks.contains(*id)) {
            return Err(format!("rows cached for unknown block {block}"));
        }
        if self.inflight.len() > self.limits.max_inflight_fetches {
            return Err(format!("{} fetches in flight", self.inflight.len()));
        }
        if let Some((block, chunk)) =
            self.damped.keys().find(|key| !self.cache.is_pinned(key.0, key.1))
        {
            return Err(format!("chunk {chunk} of {block} is waited for but not on screen"));
        }
        if let Some(alt) = &self.alt_screen
            && alt.grid.len() != alt.rows as usize
        {
            return Err("alt screen grid does not match its row count".to_owned());
        }
        if let Some(alt) = &self.alt_screen
            && alt.revision > self.alt_revision
        {
            return Err(format!("alt screen revision {} was never given out", alt.revision));
        }
        self.blocks.validate_widths()?;
        if self.windows_in_flight.len() > MAX_WINDOWS_IN_FLIGHT {
            return Err(format!("{} window requests in flight", self.windows_in_flight.len()));
        }
        if self.cols > MAX_COLS {
            return Err(format!("{} columns in effect, {} asked for", self.cols, self.asked_cols));
        }
        if ![0, self.cols].contains(&self.layout_cols()) {
            return Err(format!("layout_cols {} at a width of {}", self.layout_cols(), self.cols));
        }
        if let Some(pending) = &self.pending
            && pending.blocks.len() as u64 > pending.total_blocks.min(self.limits.max_blocks as u64)
        {
            return Err(format!("{} blocks of a snapshot pending", pending.blocks.len()));
        }
        Ok(())
    }
}
