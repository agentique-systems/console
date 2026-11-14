//! [`DocumentView`]: the state machine that turns the daemon's messages into frames.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use console_domain::{BlockId, DocumentId, ScrollAnchor};
use console_protocol::pb;

use super::blocks::{BlockState, BlockTable};
use super::rows::{MAX_CHUNK_ROWS, RowCache};
use super::types::{
    AltScreenView, BlockView, CursorData, DeltaOutcome, FETCH_RETRY_BASE_FRAMES,
    FETCH_RETRY_MAX_FRAMES, FramePlan, MemoryReport, Request, RowData, SyncState, ViewError,
    ViewLimits, ViewStats, VisibleRows,
};
use super::wire::{self, AltPatch};
use crate::collapse::collapsed_rows;
use crate::height_index::{BlockEstimate, HeightIndex, LayoutKey};
use crate::viewport::{Viewport, VisibleRange, subscription_window};

/// Refusals close to each other after which the view gives up.
const MAX_STRIKES: u8 = 2;

/// Deltas the view must apply after a refusal before the next refusal counts as a first one
/// again. Two refusals with fewer applied deltas between them end in `Failed`, so a peer that
/// keeps sending unreadable messages costs at most one snapshot per this many deltas.
const REFUSAL_WINDOW_DELTAS: u32 = 64;

/// Most chunks remembered as "asked for in vain". When the table is full it is emptied: the
/// chunks may then be asked for once more before they are remembered again.
const MAX_DAMPED: usize = 4096;

/// Where the subscription stands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Link {
    /// The next frame asks to subscribe.
    NeedSubscribe,
    /// A subscribe request went out; its response has not been applied in full.
    Awaiting,
    /// Subscribed: deltas arrive, rows can be fetched.
    Live,
    /// Refused twice in a row. Nothing is requested until
    /// [`DocumentView::connection_reset`].
    Failed(ViewError),
}

/// The subscription window as last given to the daemon (spec §6.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Window {
    /// The newest `n` blocks.
    Tail(u32),
    /// A fixed block range, inclusive.
    Range(BlockId, BlockId),
}

/// The pages of a snapshot received so far.
#[derive(Debug)]
struct PendingSnapshot {
    resume_seq: u64,
    total_blocks: u64,
    /// The page that must come next.
    next_page: u32,
    blocks: Vec<BlockView>,
    seen: HashSet<BlockId>,
    /// Bytes of `blocks`.
    bytes: usize,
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

/// A chunk whose fetch brought no row. It is not asked for again before frame `not_before`
/// while the block still has this revision and row count.
#[derive(Debug, Clone, Copy)]
struct Damped {
    revision: u64,
    row_count: u64,
    /// Fruitless fetches in a row.
    failures: u32,
    not_before: u64,
}

/// A validated op of a delta.
#[derive(Debug)]
enum Op {
    Open {
        view: BlockView,
        after: Option<BlockId>,
    },
    Change(BlockView),
    Remove(BlockId),
    Rows {
        block: BlockId,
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
    /// An op with no body this build knows.
    Unknown,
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
    fn of(limits: &ViewLimits, state: &BlockState) -> Self {
        let rows = state.view.row_count;
        if !state.expanded
            && state.view.lifecycle.is_closed()
            && let Some((head, tail)) = collapsed_rows(
                rows,
                limits.collapse_limit_rows,
                limits.collapse_head_rows,
                limits.collapse_tail_rows,
            )
            && head.end < tail.start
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
        chrome: 0,
    }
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
    cols: u32,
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
    pending: Option<PendingSnapshot>,
    window: Window,
    /// `window` or `cols` changed since they were last sent.
    window_dirty: bool,
    alt_screen: Option<AltScreenView>,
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
    stats: ViewStats,
}

impl DocumentView {
    /// A view of `document` at a width of `cols` columns, with nothing loaded and a viewport
    /// of height zero that follows output. `row_height` and `key` are those of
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
            cols,
            limits,
            index: HeightIndex::new(row_height, key),
            viewport: Viewport::new(0),
            blocks: BlockTable::default(),
            cache: RowCache::new(limits.fetch_chunk_rows, limits.row_cache_bytes),
            inflight: HashMap::new(),
            damped: HashMap::new(),
            last_seq: 0,
            link: Link::NeedSubscribe,
            force_snapshot: false,
            strikes: 0,
            applied_since_refusal: 0,
            pending: None,
            window: Window::Tail(tail_blocks(0, limits.margin_blocks)),
            window_dirty: false,
            alt_screen: None,
            scroll_top: None,
            restore: None,
            list_complete: false,
            frame_no: 0,
            focus_blocks: 0..0,
            focus_chunks: Vec::new(),
            stats: ViewStats::default(),
        }
    }

    // ---- reading ---------------------------------------------------------------------

    /// The document this view shows.
    #[must_use]
    pub fn document(&self) -> DocumentId {
        self.document
    }

    /// The width in columns that rows are requested for.
    #[must_use]
    pub fn cols(&self) -> u32 {
        self.cols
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

    /// Where the subscription stands: in step, catching up, or given up. After an `Err` from
    /// [`apply_delta`](Self::apply_delta) or [`apply_subscribe`](Self::apply_subscribe) this
    /// tells a first refusal (`Subscribing`: the view asks for a snapshot) from the final
    /// one (`Failed`).
    #[must_use]
    pub fn sync_state(&self) -> SyncState {
        match &self.link {
            Link::Live => SyncState::Live,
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

    /// The cursor of a block, when it holds one.
    #[must_use]
    pub fn cursor(&self, block: BlockId) -> Option<CursorData> {
        self.blocks.get(block)?.view.cursor
    }

    /// The rows hidden by auto-collapse (spec §4.6), when the block is shown collapsed.
    #[must_use]
    pub fn hidden_rows(&self, block: BlockId) -> Option<Range<u64>> {
        match Shown::of(&self.limits, self.blocks.get(block)?) {
            Shown::Collapsed { head, tail } => Some(head.end..tail.start),
            Shown::Full(_) => None,
        }
    }

    /// The alt screen, while one is active (spec §5.7).
    #[must_use]
    pub fn alt_screen(&self) -> Option<&AltScreenView> {
        self.alt_screen.as_ref()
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
    /// the window, the width, and `force_snapshot` after a refused message.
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
            window: Some(self.window_message()),
            cols: self.cols,
            force_snapshot: self.force_snapshot,
        }
    }

    /// The connection was lost or replaced, or the caller wants the view to try again after
    /// it gave up: forgets the row requests in flight, what was asked for in vain, and a
    /// half-received snapshot, and subscribes again from [`last_seq`](Self::last_seq) on the
    /// next [`frame`](Self::frame).
    pub fn connection_reset(&mut self) {
        self.inflight.clear();
        self.damped.clear();
        self.pending = None;
        self.strikes = 0;
        self.link = Link::NeedSubscribe;
    }

    /// Applies a subscribe response, or one page of it (spec §6.5 "Reliability").
    ///
    /// - A **replay** (`snapshot == false`) changes nothing: the deltas after `resume_seq`
    ///   follow. It is refused when it resumes after [`last_seq`](Self::last_seq). While the
    ///   view is asking for a snapshot (after a refused message) a replay is ignored and
    ///   counted: it answers an older request, and the deltas it announces include the one
    ///   that was refused.
    /// - A **snapshot** replaces the block list and the alt screen, and `last_seq` becomes
    ///   `resume_seq`. Its pages must arrive in order (`page` 0, 1, 2, …), agree on
    ///   `resume_seq` and `total_blocks`, and add up to exactly `total_blocks` distinct
    ///   blocks; `page == 0` starts over. The document changes only when the last page has
    ///   arrived; anything else is refused whole. So no mix of pages, from this or another
    ///   response, can install a wrong block list. Rows and measured heights of blocks whose
    ///   revision and row count did not change are kept.
    ///
    /// On an error nothing is applied and collected pages are dropped. The first refusal
    /// makes the view ask for a snapshot on the next frame; a second one before 64 further
    /// deltas were applied makes it give up ([`SyncState::Failed`]).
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
        if !response.snapshot {
            if self.force_snapshot {
                self.stats.ignored_replays += 1;
                return Ok(());
            }
            if response.resume_seq > self.last_seq {
                return Err(ViewError::ResumeAhead {
                    asked: self.last_seq,
                    got: response.resume_seq,
                });
            }
            self.pending = None;
            self.link = Link::Live;
            return Ok(());
        }

        let limit = self.limits.max_blocks;
        if response.total_blocks > limit as u64 {
            return Err(ViewError::TooManyBlocks { limit });
        }
        let mut pending = if response.page == 0 {
            // The first page of a response supersedes whatever was being collected.
            PendingSnapshot {
                resume_seq: response.resume_seq,
                total_blocks: response.total_blocks,
                next_page: 0,
                blocks: Vec::new(),
                seen: HashSet::new(),
                bytes: 0,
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
            let view = wire::block_view(info)?;
            if !pending.seen.insert(view.id) {
                return Err(ViewError::DuplicateBlock(view.id));
            }
            pending.bytes += size_of::<BlockView>() + view.heap_bytes();
            pending.blocks.push(view);
        }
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

        for view in snapshot.blocks {
            let id = view.id;
            let old = old_blocks.get(&id);
            // Same revision and size: the rows and the height the view has are still right.
            let unchanged = old.is_some_and(|old| {
                old.view.revision == view.revision && old.view.row_count == view.row_count
            });
            let was_collapsed = old.map(|old| Shown::of(&self.limits, old).is_collapsed());
            let state = BlockState { expanded: old.is_some_and(|old| old.expanded), view };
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
        }

        let gone: Vec<BlockId> =
            self.cache.block_ids().filter(|id| !self.blocks.contains(*id)).collect();
        for id in gone {
            self.cache.drop_block(id);
        }
        self.alt_screen = None;
        if let Some(patch) = alt_screen {
            self.patch_alt_screen(patch);
        }
        self.last_seq = snapshot.resume_seq;
        self.force_snapshot = false;
        self.list_complete = true;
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
    /// [`ViewLimits::max_blocks`], an oversized alt screen, a block field this build cannot
    /// read). The view then asks for a **snapshot** on the next frame (`force_snapshot`), so
    /// that the same delta is not replayed to it. If another message is refused before the
    /// view has applied 64 further deltas, the view gives up ([`SyncState::Failed`]) until
    /// [`connection_reset`](Self::connection_reset): a peer whose messages it cannot read
    /// costs one snapshot, not one per message.
    ///
    /// An op this build does not know, an op for a block the view does not have, and an op
    /// with an outdated revision are skipped and counted in [`stats`](Self::stats).
    ///
    /// Rows and revisions: a `rows` op patches the rows the view holds only when they are of
    /// the op's `base_revision`; rows of another revision are dropped first. When a delta
    /// leaves a block at a revision its rows were not brought to (a `block_changed` without
    /// `rows`), the block's rows are dropped and fetched again.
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

        // The revision the cached rows of each touched block are of.
        let mut held: HashMap<BlockId, u64> = HashMap::new();
        for op in ops {
            self.apply_op(op, &mut held);
        }
        // Rows that this delta did not bring to the block's new revision are stale.
        for (id, rows_revision) in held {
            if self.blocks.get(id).is_some_and(|state| state.view.revision != rows_revision) {
                self.cache.drop_block(id);
            }
        }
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
                    let view = wire::block_view(info)?;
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
                    Op::Open { view, after }
                }
                Some(Wire::BlockChanged(info)) => Op::Change(wire::block_view(info)?),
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
                        base_revision: rows.base_revision,
                        revision: rows.revision,
                        first_row: rows.first_row,
                        row_count: rows.row_count,
                        rows: rows.rows.iter().map(wire::row).collect(),
                        cursor: rows.cursor.as_ref().map(wire::cursor),
                    }
                }
                Some(Wire::AltScreen(alt)) => match wire::alt_screen(alt)? {
                    Some(patch) => Op::AltScreen(patch),
                    None => Op::AltScreenOff,
                },
                Some(Wire::ScrollBlockToTop(id)) => {
                    Op::ScrollToTop(wire::block_id("scroll_block_to_top", id)?)
                }
            });
        }
        Ok(ops)
    }

    fn apply_op(&mut self, op: Op, held: &mut HashMap<BlockId, u64>) {
        match op {
            Op::Unknown => self.stats.unknown_ops += 1,
            Op::Open { view, after } => {
                let id = view.id;
                // `plan` checked that `after` exists and that `id` does not.
                let at = after.and_then(|after| self.index.index_of(after)).map_or(0, |at| at + 1);
                let state = BlockState { view, expanded: false };
                let estimate = estimate(&self.limits, &state);
                if self.index.insert(at, id, state.view.revision, estimate).is_ok() {
                    self.blocks.insert(state);
                } else {
                    self.stats.unknown_block_ops += 1;
                }
            }
            Op::Change(view) => {
                let id = view.id;
                let Some(state) = self.blocks.get(id) else {
                    self.stats.unknown_block_ops += 1;
                    return;
                };
                if view.revision < state.view.revision {
                    self.stats.stale_ops += 1;
                    return;
                }
                held.entry(id).or_insert(state.view.revision);
                let was_collapsed = Shown::of(&self.limits, state).is_collapsed();
                let same_revision = view.revision == state.view.revision;
                let reflowed = same_revision && view.row_count != state.view.row_count;
                if reflowed {
                    // The same content laid out anew (another width): every row moved.
                    self.cache.drop_block(id);
                }
                self.cache.truncate(id, view.row_count);
                self.blocks.set_view(view);
                let Some(state) = self.blocks.get(id) else { return };
                let recollapsed = was_collapsed != Shown::of(&self.limits, state).is_collapsed();
                let unmeasure = same_revision && (reflowed || recollapsed);
                Self::reindex(&mut self.index, &self.limits, state, unmeasure);
            }
            Op::Remove(id) => {
                if self.blocks.remove(id).is_none() {
                    self.stats.unknown_block_ops += 1;
                    return;
                }
                self.viewport.before_remove(&self.index, id);
                self.index.remove(id);
                self.cache.drop_block(id);
                held.remove(&id);
            }
            Op::Rows { block, base_revision, revision, first_row, row_count, rows, cursor } => {
                let far = self.far(block, row_count);
                let Some(state) = self.blocks.get_mut(block) else {
                    self.stats.unknown_block_ops += 1;
                    return;
                };
                if revision < state.view.revision {
                    self.stats.stale_ops += 1;
                    return;
                }
                // The patch applies to rows of `base_revision` only (contract C-1.2).
                let rows_revision = *held.entry(block).or_insert(state.view.revision);
                if rows_revision != base_revision {
                    self.cache.drop_block(block);
                }
                let was_collapsed = Shown::of(&self.limits, state).is_collapsed();
                let same_revision = revision == state.view.revision;
                let resized = row_count != state.view.row_count;
                self.cache.truncate(block, row_count);
                self.cache.insert(block, first_row, rows, self.frame_no, &|chunk| far.of(chunk));
                state.view.revision = revision;
                state.view.row_count = row_count;
                state.view.cursor = cursor;
                held.insert(block, revision);
                let recollapsed = was_collapsed != Shown::of(&self.limits, state).is_collapsed();
                let unmeasure = same_revision && (resized || recollapsed);
                Self::reindex(&mut self.index, &self.limits, state, unmeasure);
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

    fn patch_alt_screen(&mut self, patch: AltPatch) {
        let AltPatch { cols, rows, first_row, changed, cursor } = patch;
        let alt = match &mut self.alt_screen {
            Some(alt) if alt.cols == cols && alt.rows == rows => alt,
            // Entered, or resized: the alt screen is never reflowed (spec §5.5 item 6); the
            // program redraws it.
            slot => slot.insert(AltScreenView {
                cols,
                rows,
                // At most `MAX_ALT_SCREEN_ROWS` (checked by `wire::alt_screen`).
                grid: vec![RowData::default(); rows as usize],
                cursor: None,
            }),
        };
        for (slot, row) in alt.grid.iter_mut().skip(first_row as usize).zip(changed) {
            *slot = row;
        }
        alt.cursor = cursor;
    }

    /// Brings the index entry of a block in line with its state. `unmeasure` discards the
    /// measured height although the revision did not change: the height was measured for
    /// another row count or another way of showing the block (spec §5.6 invalidation).
    fn reindex(index: &mut HeightIndex, limits: &ViewLimits, state: &BlockState, unmeasure: bool) {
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
    /// dropped with it.
    ///
    /// The response is **refused** with an error, and nothing is stored, when it does not
    /// start at the request's first row, carries more rows than were asked for, or carries
    /// rows past its own row count. (No rows at all is not an error: the block may have
    /// fewer rows at this width than the view asked for.)
    ///
    /// A response that brings no row (discarded for its revision, refused, or empty) makes
    /// the view wait before it asks for the chunk again; see
    /// [`FETCH_RETRY_BASE_FRAMES`](super::FETCH_RETRY_BASE_FRAMES).
    pub fn apply_rows(
        &mut self,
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
            self.damp(key, sent);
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
        if let Some(error) = refusal {
            self.stats.rejected_messages += 1;
            self.damp(key, sent);
            return Err(error);
        }
        if response.row_count != state.view.row_count {
            // The same revision laid out for this width: other rows, another height.
            self.cache.drop_block(block);
            state.view.row_count = response.row_count;
            Self::reindex(&mut self.index, &self.limits, state, true);
        }
        if count == 0 {
            self.damp(key, sent);
            return Ok(());
        }
        let rows = response.rows.iter().map(wire::row).collect();
        self.cache.insert(block, response.first_row, rows, self.frame_no, &|chunk| far.of(chunk));
        self.cache.enforce();
        self.damped.remove(&key);
        Ok(())
    }

    /// A [`Request::FetchRows`] got no response (an error reply, a timeout): frees its slot.
    /// The rows are asked for again after a wait, or as soon as the block changes.
    pub fn fetch_failed(&mut self, request: &pb::BlockRowsRequest) {
        // A malformed request was never one of this view's.
        if let Ok(Some((key, sent))) = self.settle(request) {
            self.damp(key, sent);
        }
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
    /// for again at once: not before a number of frames that doubles with every fruitless
    /// fetch in a row, up to `FETCH_RETRY_MAX_FRAMES`. The wait is void as soon as the block
    /// has another revision or row count than when the fetch was `sent`.
    fn damp(&mut self, key: ChunkKey, sent: Inflight) {
        self.stats.fruitless_fetches += 1;
        let failures = match self.damped.get(&key) {
            Some(d) if d.revision == sent.revision && d.row_count == sent.row_count => {
                d.failures.saturating_add(1)
            }
            _ => 1,
        };
        // The shift is capped so that the product cannot overflow before it is clamped.
        let wait = (FETCH_RETRY_BASE_FRAMES << (failures - 1).min(16)).min(FETCH_RETRY_MAX_FRAMES);
        if self.damped.len() >= MAX_DAMPED {
            self.damped.clear();
        }
        let not_before = self.frame_no.saturating_add(wait);
        self.damped.insert(
            key,
            Damped { revision: sent.revision, row_count: sent.row_count, failures, not_before },
        );
    }

    // ---- layout and scrolling --------------------------------------------------------

    /// The pane's width or font changed (spec §5.5 item 6, §7.2 "DPI"). O(1) in the number
    /// of blocks.
    ///
    /// Every measured height becomes an estimate again. When `cols` changes, every cached
    /// row is dropped (rows are laid out for a width) and the next frame sends the new width
    /// with the window and asks for the visible rows again. The viewport keeps its anchor.
    pub fn set_layout(&mut self, cols: u32, row_height: u64, key: LayoutKey) {
        let same_layout =
            row_height.max(1) == self.index.row_height() && key == self.index.layout_key();
        self.index.set_layout(row_height, key);
        if cols != self.cols {
            self.cols = cols;
            self.cache.clear();
            // Their responses are for the old width and will be dropped.
            self.inflight.clear();
            self.damped.clear();
            self.window_dirty = true;
            if same_layout {
                // The index voids measurements only when its key or row height changes. A
                // new width voids them too, whatever key the caller uses: switch to another
                // key and back.
                let other = LayoutKey { metrics: key.metrics.wrapping_add(1), ..key };
                self.index.set_layout(row_height, other);
                self.index.set_layout(row_height, key);
            }
        }
    }

    /// Records the height a block had when the UI laid it out. Ignored, returning false,
    /// when `revision` is not the block's current revision (spec §5.6 invalidation key). A
    /// recorded height is dropped again when the block's revision, its row count, the way it
    /// is shown (collapsed or not), the width, or the layout key changes.
    pub fn set_measured(&mut self, block: BlockId, revision: u64, height: u64) -> bool {
        self.index.set_measured(block, revision, self.index.layout_key(), height)
    }

    /// Expands a block that would be auto-collapsed (spec §4.6), or lets it collapse again.
    /// The choice stays with the block whatever the daemon sends for it. Returns false when
    /// the block is unknown.
    pub fn set_expanded(&mut self, block: BlockId, expanded: bool) -> bool {
        let Some(state) = self.blocks.get_mut(block) else { return false };
        let was_collapsed = Shown::of(&self.limits, state).is_collapsed();
        state.expanded = expanded;
        let unmeasure = was_collapsed != Shown::of(&self.limits, state).is_collapsed();
        Self::reindex(&mut self.index, &self.limits, state, unmeasure);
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
    /// A frame with nothing new to show asks for nothing: every request is made once, a
    /// chunk in flight is not asked for again, and a chunk whose fetch brought no row is
    /// asked for again only after a wait or when its block changed.
    ///
    /// The plan borrows the view: take what is needed from it (the requests are owned)
    /// before calling the view again.
    pub fn frame(&mut self, overdraw: u64) -> FramePlan<'_> {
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
                self.window_dirty = false;
            }
            Link::Live if self.window_dirty => {
                requests.push(Request::SetWindow(pb::DocumentSetWindowRequest {
                    document_id: self.document.to_bytes().to_vec(),
                    window: Some(self.window_message()),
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
                    self.plan_fetches(
                        block.id,
                        (revision, row_count),
                        wanted,
                        bounds,
                        &mut requests,
                    );
                }
            }
            if let Some(chunks) = chunks {
                self.focus_chunks.push((block.id, chunks));
            }
            segments.push(Some((rows, tail_rows, hidden)));
        }
        // What the previous frame showed and this one does not is no longer protected.
        self.cache.enforce();
        if self.cache.bytes() > self.limits.row_cache_bytes {
            self.stats.frames_over_budget += 1;
        }

        let this = &*self;
        let mut shown_blocks = Vec::with_capacity(visible.blocks.len());
        for (block, segment) in visible.blocks.into_iter().zip(segments) {
            let (Some(state), Some((rows, tail_rows, hidden))) =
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
    fn update_window(&mut self, visible: &VisibleRange) {
        let margin = self.limits.margin_blocks;
        let half = margin / 2;
        let len = self.index.len();
        let wanted = match (visible.first(), visible.last()) {
            (Some(first), Some(last)) if !self.viewport.follow_output => {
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
                    subscription_window(&self.index, visible, margin)
                        .map(|(from, to)| Window::Range(from, to))
                }
            }
            (first, _) => {
                let need = first.map_or(0, |first| len.saturating_sub(first));
                match self.window {
                    Window::Tail(sent)
                        if sent >= tail_blocks(need, half)
                            && sent <= tail_blocks(need, margin.saturating_mul(2)) =>
                    {
                        None
                    }
                    _ => Some(Window::Tail(tail_blocks(need, margin))),
                }
            }
        };
        if let Some(window) = wanted
            && window != self.window
        {
            self.window = window;
            self.window_dirty = true;
        }
    }

    fn window_message(&self) -> pb::ViewportWindow {
        match self.window {
            Window::Tail(blocks) => pb::ViewportWindow {
                first_block: Vec::new(),
                last_block: Vec::new(),
                follow_tail: true,
                tail_blocks: blocks,
            },
            Window::Range(first, last) => pb::ViewportWindow {
                first_block: first.to_bytes().to_vec(),
                last_block: last.to_bytes().to_vec(),
                follow_tail: false,
                tail_blocks: 0,
            },
        }
    }

    /// Asks for the rows of `wanted` that are not in memory, one request per chunk. Skipped:
    /// chunks in flight, and chunks whose last fetch brought no row while the block is as it
    /// was then (`shape` is its revision and row count) and the wait is not over. Stops at
    /// the in-flight limit. A request covers every missing row of its chunk inside `bounds`.
    fn plan_fetches(
        &mut self,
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
            if !self.cache.has_missing(block, part) {
                continue;
            }
            match self.damped.get(&key) {
                Some(d) if d.revision == revision && d.row_count == row_count => {
                    if self.frame_no < d.not_before {
                        continue;
                    }
                }
                // The block changed since the fruitless fetch: ask at once.
                Some(_) => {
                    self.damped.remove(&key);
                }
                None => {}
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
        if self.blocks.heap_bytes() != self.blocks.recount() {
            return Err("block metadata byte count is stale".to_owned());
        }
        for state in self.blocks.iter() {
            let id = state.view.id;
            let info = self.index.info(id).ok_or(format!("block {id} is not indexed"))?;
            if info.revision != state.view.revision {
                return Err(format!("block {id}: index revision {}", info.revision));
            }
            if !info.measured {
                let rows = Shown::of(&self.limits, state).display_rows();
                let height = rows.saturating_mul(self.index.row_height());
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
        if self.damped.len() > MAX_DAMPED {
            return Err(format!("{} chunks remembered as fruitless", self.damped.len()));
        }
        if let Some(alt) = &self.alt_screen
            && alt.grid.len() != alt.rows as usize
        {
            return Err("alt screen grid does not match its row count".to_owned());
        }
        if let Some(pending) = &self.pending
            && pending.blocks.len() as u64 > pending.total_blocks.min(self.limits.max_blocks as u64)
        {
            return Err(format!("{} blocks of a snapshot pending", pending.blocks.len()));
        }
        Ok(())
    }
}
