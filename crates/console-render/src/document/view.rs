//! [`DocumentView`]: the state machine that turns the daemon's messages into frames.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use console_domain::{BlockId, DocumentId, ScrollAnchor};
use console_protocol::pb;

use super::rows::{MAX_CHUNK_ROWS, RowCache};
use super::types::{
    AltScreenView, BlockView, CursorData, DeltaOutcome, FramePlan, Request, RowData, ViewError,
    ViewLimits, ViewStats, VisibleRows,
};
use super::wire;
use crate::collapse::collapsed_rows;
use crate::height_index::{BlockEstimate, HeightIndex, LayoutKey};
use crate::viewport::{Viewport, VisibleRange, subscription_window};

/// Most rows an alt screen may have. The grid is allocated in full when the alt screen is
/// entered, so the bound keeps a faulty peer from making the view allocate without limit.
pub const MAX_ALT_SCREEN_ROWS: u32 = 4096;

/// One block: the daemon's metadata plus what only this view knows.
#[derive(Debug)]
struct BlockState {
    view: BlockView,
    cursor: Option<CursorData>,
    /// The user expanded the block: it is never auto-collapsed (spec §4.6).
    expanded: bool,
}

/// Where the subscription stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    /// The next frame asks to subscribe.
    NeedSubscribe,
    /// A subscribe request went out; its response has not been applied in full.
    Awaiting,
    /// Subscribed: deltas arrive, rows can be fetched.
    Live,
    /// The daemon's subscribe response was refused. Nothing is requested until
    /// [`DocumentView::connection_reset`].
    Failed,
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
    blocks: Vec<BlockView>,
    seen: HashSet<BlockId>,
}

/// A `BlockRowsRequest` awaiting its response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Inflight {
    first_row: u64,
    max_rows: u32,
    cols: u32,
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
        revision: u64,
        first_row: u64,
        row_count: u64,
        rows: Vec<RowData>,
        cursor: Option<CursorData>,
    },
    AltScreen {
        cols: u32,
        rows: u32,
        first_row: u32,
        changed: Vec<RowData>,
        cursor: Option<CursorData>,
    },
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

/// The GUI's view of one content document (spec §5.6, §6.5, §7.2). See the
/// [module documentation](super) for how the UI and the transport drive it.
#[derive(Debug)]
pub struct DocumentView {
    document: DocumentId,
    cols: u32,
    limits: ViewLimits,
    index: HeightIndex,
    viewport: Viewport,
    blocks: HashMap<BlockId, BlockState>,
    cache: RowCache,
    inflight: HashMap<(BlockId, u64), Inflight>,
    last_seq: u64,
    sync: Link,
    /// A delta was refused: the next subscribe asks from sequence number 0, because a replay
    /// from `last_seq` would deliver the same delta again.
    from_scratch: bool,
    /// Sequence number of the delta that was refused last. When the same delta is refused
    /// again (it came back with a replay), the view stops asking instead of looping.
    refused_seq: Option<u64>,
    pending: Option<PendingSnapshot>,
    window: Window,
    /// `window` or `cols` changed since they were last sent.
    window_dirty: bool,
    alt_screen: Option<AltScreenView>,
    /// A `scroll_block_to_top` not yet turned into a scroll position.
    scroll_top: Option<BlockId>,
    /// The block a `scroll_block_to_top` put at the top edge while the document below it is
    /// shorter than the viewport.
    floor: Option<BlockId>,
    /// A scroll position to restore once its block is known.
    restore: Option<(ScrollAnchor, bool)>,
    /// A snapshot has been installed: the block list was complete at least once.
    list_complete: bool,
    frame_no: u64,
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
            blocks: HashMap::new(),
            cache: RowCache::new(limits.fetch_chunk_rows, limits.row_cache_bytes),
            inflight: HashMap::new(),
            last_seq: 0,
            sync: Link::NeedSubscribe,
            from_scratch: false,
            refused_seq: None,
            pending: None,
            window: Window::Tail(tail_blocks(0, limits.margin_blocks)),
            window_dirty: false,
            alt_screen: None,
            scroll_top: None,
            floor: None,
            restore: None,
            list_complete: false,
            frame_no: 0,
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

    /// True once a subscribe response has been applied in full and no gap has been seen
    /// since. Rows are fetched and the window is moved only while this is true.
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.sync == Link::Live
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
        self.blocks.get(&id).map(|state| &state.view)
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
        self.blocks.get(&block)?.cursor
    }

    /// The rows hidden by auto-collapse (spec §4.6), when the block is shown collapsed.
    #[must_use]
    pub fn hidden_rows(&self, block: BlockId) -> Option<Range<u64>> {
        match Shown::of(&self.limits, self.blocks.get(&block)?) {
            Shown::Collapsed { head, tail } => Some(head.end..tail.start),
            Shown::Full(_) => None,
        }
    }

    /// The alt screen, while one is active (spec §5.7).
    #[must_use]
    pub fn alt_screen(&self) -> Option<&AltScreenView> {
        self.alt_screen.as_ref()
    }

    /// Bytes of row data in memory; never above [`ViewLimits::row_cache_bytes`].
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

    /// Counters of what was ignored or dropped.
    #[must_use]
    pub fn stats(&self) -> ViewStats {
        ViewStats { evicted_chunks: self.cache.evicted(), ..self.stats }
    }

    // ---- subscription ----------------------------------------------------------------

    /// The subscribe request for the view's current state: the last applied sequence number
    /// (0 after a refused delta, which asks for everything), the window, and the width.
    ///
    /// [`frame`](Self::frame) returns this as [`Request::Subscribe`] whenever the view needs
    /// to subscribe: at the start, after a gap, after a refused delta, and after
    /// [`connection_reset`](Self::connection_reset). A transport that sends it on its own
    /// account may do so; a second subscription only costs a second response.
    #[must_use]
    pub fn subscribe_request(&self) -> pb::DocumentSubscribeRequest {
        pb::DocumentSubscribeRequest {
            document_id: self.document.to_bytes().to_vec(),
            last_seq: self.asked_seq(),
            window: Some(self.window_message()),
            cols: self.cols,
        }
    }

    /// The connection was lost or replaced, or the caller wants to retry after a refused
    /// subscribe response: forgets the row requests in flight and a half-received snapshot,
    /// and subscribes again from [`last_seq`](Self::last_seq) on the next
    /// [`frame`](Self::frame).
    pub fn connection_reset(&mut self) {
        self.inflight.clear();
        self.pending = None;
        self.sync = Link::NeedSubscribe;
    }

    /// Applies a subscribe response, or one page of it (spec §6.5 "Reliability").
    ///
    /// - A replay (`snapshot == false`) changes nothing: the deltas after `resume_seq`
    ///   follow. It is an error when it resumes after the sequence number asked for.
    /// - A snapshot replaces the block list, and `last_seq` becomes `resume_seq`. Pages with
    ///   `more == true` are collected; the document changes only when the last page arrives.
    ///   Rows and measured heights of blocks whose revision did not change are kept. The alt
    ///   screen is dropped: a snapshot does not say whether one is active.
    ///
    /// On an error nothing is applied, collected pages are dropped, and the view stops
    /// asking until [`connection_reset`](Self::connection_reset).
    pub fn apply_subscribe(
        &mut self,
        response: &pb::DocumentSubscribeResponse,
    ) -> Result<(), ViewError> {
        let result = self.try_subscribe(response);
        if result.is_err() {
            self.pending = None;
            self.sync = Link::Failed;
            self.stats.rejected_messages += 1;
        }
        result
    }

    fn try_subscribe(&mut self, response: &pb::DocumentSubscribeResponse) -> Result<(), ViewError> {
        if !response.snapshot {
            self.pending = None;
            let asked = self.asked_seq();
            if response.resume_seq > asked {
                return Err(ViewError::ResumeAhead { asked, got: response.resume_seq });
            }
            if self.from_scratch {
                // The whole history follows from sequence number 1.
                self.clear_document();
                self.from_scratch = false;
            }
            self.sync = Link::Live;
            return Ok(());
        }

        let mut pending = match self.pending.take() {
            Some(pending) if pending.resume_seq == response.resume_seq => pending,
            Some(_) => return Err(ViewError::SnapshotPageMismatch),
            None => PendingSnapshot {
                resume_seq: response.resume_seq,
                blocks: Vec::new(),
                seen: HashSet::new(),
            },
        };
        pending.blocks.reserve(response.blocks.len());
        for info in &response.blocks {
            let view = wire::block_view(info)?;
            if !pending.seen.insert(view.id) {
                return Err(ViewError::DuplicateBlock(view.id));
            }
            pending.blocks.push(view);
        }
        if response.more {
            self.pending = Some(pending);
        } else {
            self.install_snapshot(pending);
            self.sync = Link::Live;
        }
        Ok(())
    }

    /// The sequence number a subscribe request asks to resume from.
    fn asked_seq(&self) -> u64 {
        if self.from_scratch { 0 } else { self.last_seq }
    }

    fn clear_document(&mut self) {
        self.blocks.clear();
        self.index = HeightIndex::new(self.index.row_height(), self.index.layout_key());
        self.cache.clear();
        self.alt_screen = None;
        self.last_seq = 0;
    }

    fn install_snapshot(&mut self, snapshot: PendingSnapshot) {
        let key = self.index.layout_key();
        let fresh = HeightIndex::new(self.index.row_height(), key);
        let old_index = std::mem::replace(&mut self.index, fresh);
        let old_blocks = std::mem::take(&mut self.blocks);
        self.blocks.reserve(snapshot.blocks.len());

        for view in snapshot.blocks {
            let id = view.id;
            let old = old_blocks.get(&id);
            // Same revision and size: the rows and the height the view has are still right.
            let unchanged = old.is_some_and(|old| {
                old.view.revision == view.revision && old.view.row_count == view.row_count
            });
            let was_collapsed = old.map(|old| Shown::of(&self.limits, old).is_collapsed());
            let state = BlockState {
                cursor: old.filter(|_| unchanged).and_then(|old| old.cursor),
                expanded: old.is_some_and(|old| old.expanded),
                view,
            };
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
            self.blocks.insert(id, state);
        }

        let gone: Vec<BlockId> =
            self.cache.block_ids().filter(|id| !self.blocks.contains_key(id)).collect();
        for id in gone {
            self.cache.drop_block(id);
        }
        self.alt_screen = None;
        self.last_seq = snapshot.resume_seq;
        self.from_scratch = false;
        self.refused_seq = None;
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
    /// block that exists or whose predecessor does not, an oversized alt screen, a block
    /// field this build cannot read). The view then asks for the whole document on the next
    /// frame (`last_seq` 0), because a replay from `last_seq` would deliver the same delta
    /// again. If the daemon answers that with a replay and the delta is refused a second
    /// time, the view stops asking until [`connection_reset`](Self::connection_reset).
    ///
    /// An op this build does not know, an op for a block the view does not have, and an op
    /// with an outdated revision are skipped and counted in [`stats`](Self::stats).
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
            self.resubscribe();
            return Ok(DeltaOutcome::Gap { expected, got: delta.seq });
        }
        let ops = match self.plan(delta) {
            Ok(ops) => ops,
            Err(error) => {
                self.stats.rejected_messages += 1;
                self.from_scratch = true;
                if self.refused_seq == Some(delta.seq) {
                    // The daemon answered with a replay that contains the same delta:
                    // asking again would fetch the whole history again, for ever.
                    self.sync = Link::Failed;
                } else {
                    self.refused_seq = Some(delta.seq);
                    self.resubscribe();
                }
                return Err(error);
            }
        };

        // Blocks whose revision a `block_changed` raised, and the revision of the rows each
        // block received, in this delta.
        let mut raised: Vec<BlockId> = Vec::new();
        let mut carried: HashMap<BlockId, u64> = HashMap::new();
        for op in ops {
            self.apply_op(op, &mut raised, &mut carried);
        }
        // Rows cached at an older revision are stale unless this delta carried the rows of
        // the new one.
        for id in raised {
            let Some(state) = self.blocks.get_mut(&id) else { continue };
            if carried.get(&id).is_none_or(|revision| *revision < state.view.revision) {
                self.cache.drop_block(id);
                state.cursor = None;
            }
        }
        self.last_seq = delta.seq;
        self.cache.enforce();
        Ok(DeltaOutcome::Applied)
    }

    /// After a gap or a refused delta: subscribe again, unless a subscribe is under way or
    /// was refused.
    fn resubscribe(&mut self) {
        if self.sync == Link::Live {
            self.sync = Link::NeedSubscribe;
        }
    }

    /// Validates every op of a delta against the wire rules and against the block list as it
    /// will be when the op is reached, without changing anything.
    fn plan(&self, delta: &pb::DocumentDelta) -> Result<Vec<Op>, ViewError> {
        use pb::document_op::Op as Wire;

        // Blocks opened (true) and removed (false) by earlier ops of this delta.
        let mut overlay: HashMap<BlockId, bool> = HashMap::new();
        let exists = |overlay: &HashMap<BlockId, bool>, id: BlockId| {
            overlay.get(&id).copied().unwrap_or_else(|| self.blocks.contains_key(&id))
        };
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
                    overlay.insert(view.id, true);
                    Op::Open { view, after }
                }
                Some(Wire::BlockChanged(info)) => Op::Change(wire::block_view(info)?),
                Some(Wire::BlockRemoved(id)) => {
                    let id = wire::block_id("block_removed", id)?;
                    if exists(&overlay, id) {
                        overlay.insert(id, false);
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
                        revision: rows.revision,
                        first_row: rows.first_row,
                        row_count: rows.row_count,
                        rows: rows.rows.iter().map(wire::row).collect(),
                        cursor: rows.cursor.as_ref().map(wire::cursor),
                    }
                }
                Some(Wire::AltScreen(alt)) if !alt.active => Op::AltScreenOff,
                Some(Wire::AltScreen(alt)) => {
                    if alt.rows > MAX_ALT_SCREEN_ROWS {
                        return Err(ViewError::AltScreenTooLarge(alt.rows));
                    }
                    let end = u64::from(alt.first_row) + alt.changed_rows.len() as u64;
                    if end > u64::from(alt.rows) {
                        return Err(ViewError::RowsOutOfRange {
                            first_row: u64::from(alt.first_row),
                            rows: alt.changed_rows.len(),
                            limit: u64::from(alt.rows),
                        });
                    }
                    Op::AltScreen {
                        cols: alt.cols,
                        rows: alt.rows,
                        first_row: alt.first_row,
                        changed: alt.changed_rows.iter().map(wire::row).collect(),
                        cursor: alt.cursor.as_ref().map(wire::cursor),
                    }
                }
                Some(Wire::ScrollBlockToTop(id)) => {
                    Op::ScrollToTop(wire::block_id("scroll_block_to_top", id)?)
                }
            });
        }
        Ok(ops)
    }

    fn apply_op(&mut self, op: Op, raised: &mut Vec<BlockId>, carried: &mut HashMap<BlockId, u64>) {
        match op {
            Op::Unknown => self.stats.unknown_ops += 1,
            Op::Open { view, after } => {
                let id = view.id;
                // `plan` checked that `after` exists and that `id` does not.
                let at = after.and_then(|after| self.index.index_of(after)).map_or(0, |at| at + 1);
                let state = BlockState { view, cursor: None, expanded: false };
                let estimate = estimate(&self.limits, &state);
                if self.index.insert(at, id, state.view.revision, estimate).is_ok() {
                    self.blocks.insert(id, state);
                } else {
                    self.stats.unknown_block_ops += 1;
                }
            }
            Op::Change(view) => {
                let id = view.id;
                let Some(state) = self.blocks.get_mut(&id) else {
                    self.stats.unknown_block_ops += 1;
                    return;
                };
                if view.revision < state.view.revision {
                    self.stats.stale_ops += 1;
                    return;
                }
                let was_collapsed = Shown::of(&self.limits, state).is_collapsed();
                let same_revision = view.revision == state.view.revision;
                if !same_revision {
                    raised.push(id);
                } else if view.row_count != state.view.row_count {
                    // The same content laid out anew (another width): every row moved.
                    self.cache.drop_block(id);
                }
                self.cache.truncate(id, view.row_count);
                if view.lifecycle.is_closed() {
                    state.cursor = None;
                }
                state.view = view;
                let unmeasure =
                    same_revision && was_collapsed != Shown::of(&self.limits, state).is_collapsed();
                Self::reindex(&mut self.index, &self.limits, state, unmeasure);
            }
            Op::Remove(id) => {
                if self.blocks.remove(&id).is_none() {
                    self.stats.unknown_block_ops += 1;
                    return;
                }
                self.viewport.before_remove(&self.index, id);
                self.index.remove(id);
                self.cache.drop_block(id);
            }
            Op::Rows { block, revision, first_row, row_count, rows, cursor } => {
                let Some(state) = self.blocks.get_mut(&block) else {
                    self.stats.unknown_block_ops += 1;
                    return;
                };
                if revision < state.view.revision {
                    self.stats.stale_ops += 1;
                    return;
                }
                self.cache.truncate(block, row_count);
                self.cache.insert(block, first_row, rows, self.frame_no);
                state.view.revision = revision;
                state.view.row_count = row_count;
                state.cursor = cursor;
                carried.insert(block, revision);
                Self::reindex(&mut self.index, &self.limits, state, false);
            }
            Op::AltScreenOff => self.alt_screen = None,
            Op::AltScreen { cols, rows, first_row, changed, cursor } => {
                let alt = match &mut self.alt_screen {
                    Some(alt) if alt.cols == cols && alt.rows == rows => alt,
                    // Entered, or resized: the alt screen is never reflowed (spec §5.5
                    // item 6); the program redraws it.
                    slot => slot.insert(AltScreenView {
                        cols,
                        rows,
                        // At most `MAX_ALT_SCREEN_ROWS` (checked by `plan`).
                        grid: vec![RowData::default(); rows as usize],
                        cursor: None,
                    }),
                };
                let slots = alt.grid.iter_mut().skip(first_row as usize);
                for (slot, row) in slots.zip(changed) {
                    *slot = row;
                }
                alt.cursor = cursor;
            }
            Op::ScrollToTop(id) => {
                if self.blocks.contains_key(&id) {
                    self.scroll_top = Some(id);
                } else {
                    self.stats.unknown_block_ops += 1;
                }
            }
        }
    }

    /// Brings the index entry of a block in line with its state. `unmeasure` discards the
    /// measured height although the revision did not change.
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

    // ---- rows ------------------------------------------------------------------------

    /// Applies the response to a [`Request::FetchRows`], together with that request.
    ///
    /// The rows are stored when the request is one this view has in flight, was made for the
    /// current width, and the response's revision is the block's current revision. Any other
    /// response is dropped and counted: its rows may no longer be what the block holds. A
    /// row count that differs at the same revision is adopted (the daemon laid the block out
    /// for this view's width).
    ///
    /// It is an error when the response carries more rows than were asked for or rows
    /// outside its own row count; nothing is stored then.
    pub fn apply_rows(
        &mut self,
        request: &pb::BlockRowsRequest,
        response: &pb::BlockRowsResponse,
    ) -> Result<(), ViewError> {
        let Some(block) = self.settle(request)? else {
            self.stats.discarded_fetches += 1;
            return Ok(());
        };
        let Some(state) = self.blocks.get_mut(&block) else {
            self.stats.discarded_fetches += 1;
            return Ok(());
        };
        if request.cols != self.cols || response.revision != state.view.revision {
            self.stats.discarded_fetches += 1;
            return Ok(());
        }
        let count = response.rows.len();
        let fits = response
            .first_row
            .checked_add(count as u64)
            .is_some_and(|end| end <= response.row_count);
        if !fits || count as u64 > u64::from(request.max_rows) {
            self.stats.rejected_messages += 1;
            return Err(ViewError::RowsOutOfRange {
                first_row: response.first_row,
                rows: count,
                limit: if fits { u64::from(request.max_rows) } else { response.row_count },
            });
        }
        if response.row_count != state.view.row_count {
            self.cache.drop_block(block);
            state.view.row_count = response.row_count;
            Self::reindex(&mut self.index, &self.limits, state, false);
        }
        let rows = response.rows.iter().map(wire::row).collect();
        self.cache.insert(block, response.first_row, rows, self.frame_no);
        self.cache.enforce();
        Ok(())
    }

    /// A [`Request::FetchRows`] got no response (an error reply, a timeout): frees its slot
    /// so the rows can be asked for again.
    pub fn fetch_failed(&mut self, request: &pb::BlockRowsRequest) {
        // A malformed request was never one of this view's.
        let _ = self.settle(request);
    }

    /// Takes `request` out of the in-flight table. `None` when it is not there.
    fn settle(&mut self, request: &pb::BlockRowsRequest) -> Result<Option<BlockId>, ViewError> {
        if wire::document_id(&request.document_id)? != self.document {
            return Err(ViewError::WrongDocument);
        }
        let block = wire::block_id("block_id", &request.block_id)?;
        let key = (block, request.first_row / self.cache.chunk_rows());
        let sent = Inflight {
            first_row: request.first_row,
            max_rows: request.max_rows,
            cols: request.cols,
        };
        if self.inflight.get(&key) != Some(&sent) {
            return Ok(None);
        }
        self.inflight.remove(&key);
        Ok(Some(block))
    }

    // ---- layout and scrolling --------------------------------------------------------

    /// The pane's width or font changed (spec §5.5 item 6, §7.2 "DPI"). O(1) in the number
    /// of blocks.
    ///
    /// Every measured height becomes an estimate again. When `cols` changes, every cached
    /// row is dropped (rows are laid out for a width) and the next frame sends the new width
    /// with the window and asks for the visible rows again. The viewport keeps its anchor.
    pub fn set_layout(&mut self, cols: u32, row_height: u64, key: LayoutKey) {
        self.index.set_layout(row_height, key);
        if cols != self.cols {
            self.cols = cols;
            self.cache.clear();
            // Their responses are for the old width and will be dropped.
            self.inflight.clear();
            self.window_dirty = true;
        }
    }

    /// Records the height a block had when the UI laid it out. Ignored, returning false,
    /// when `revision` is not the block's current revision (spec §5.6 invalidation key).
    pub fn set_measured(&mut self, block: BlockId, revision: u64, height: u64) -> bool {
        self.index.set_measured(block, revision, self.index.layout_key(), height)
    }

    /// Expands a block that would be auto-collapsed (spec §4.6), or lets it collapse again.
    /// Returns false when the block is unknown.
    pub fn set_expanded(&mut self, block: BlockId, expanded: bool) -> bool {
        let Some(state) = self.blocks.get_mut(&block) else { return false };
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
        if delta < 0 {
            self.floor = None;
        }
        self.viewport.scroll_by(&self.index, delta);
    }

    /// Moves the top edge to an absolute offset ([`Viewport::scroll_to_offset`]).
    pub fn scroll_to_offset(&mut self, top: u64) {
        self.restore = None;
        self.floor = None;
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
    /// The plan borrows the view: take what is needed from it (the requests are owned)
    /// before calling the view again.
    pub fn frame(&mut self, overdraw: u64) -> FramePlan<'_> {
        self.frame_no += 1;
        self.apply_restore();
        self.viewport.on_content_changed(&self.index);
        self.apply_scroll_to_top();
        let viewport = self.floor_viewport().unwrap_or(self.viewport);
        let visible = viewport.visible(&self.index, overdraw);

        let mut requests = Vec::new();
        self.update_window(&visible);
        match self.sync {
            Link::NeedSubscribe => {
                // The subscribe request carries the window and the width.
                requests.push(Request::Subscribe(self.subscribe_request()));
                self.sync = Link::Awaiting;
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
            Link::Live | Link::Awaiting | Link::Failed => {}
        }

        // Mark what is on screen as used, and ask for what is missing.
        let mut segments = Vec::with_capacity(visible.blocks.len());
        for block in &visible.blocks {
            let Some(state) = self.blocks.get(&block.id) else {
                segments.push(None);
                continue;
            };
            let shown = Shown::of(&self.limits, state);
            let (rows, tail_rows, hidden) = shown.rows_for(&block.rows);
            let (bounds, tail_bounds) = shown.bounds();
            for (wanted, bounds) in [(&rows, &bounds), (&tail_rows, &tail_bounds)] {
                self.cache.touch(block.id, wanted.clone(), self.frame_no);
                if self.sync == Link::Live {
                    self.plan_fetches(block.id, wanted, bounds, &mut requests);
                }
            }
            segments.push(Some((rows, tail_rows, hidden)));
        }

        let this = &*self;
        let mut shown_blocks = Vec::with_capacity(visible.blocks.len());
        for (block, segment) in visible.blocks.into_iter().zip(segments) {
            let (Some(state), Some((rows, tail_rows, hidden))) =
                (this.blocks.get(&block.id), segment)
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
                cursor: state.cursor,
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

    /// Turns a pending `scroll_block_to_top` into a scroll position (spec §5.5 item 4).
    fn apply_scroll_to_top(&mut self) {
        let Some(block) = self.scroll_top.take() else { return };
        let Some(top) = self.index.offset_of(block) else { return };
        self.restore = None;
        if top.saturating_add(self.viewport.height) < self.index.total_height() {
            // More than a viewport of content from the block on: anchor it at the top edge.
            self.viewport.anchor = ScrollAnchor { block: Some(block), row: 0 };
            self.viewport.sub_row = 0;
            self.viewport.follow_output = false;
            self.viewport.on_content_changed(&self.index);
            self.floor = None;
        } else {
            // The viewport cannot scroll past the document's end, so the anchor cannot put
            // the block at the top edge. Stay at the end, following, and show the block at
            // the top with blank space below until the content fills the viewport.
            self.viewport.scroll_to_end(&self.index);
            self.floor = Some(block);
        }
    }

    /// While a `scroll_block_to_top` floor is in effect: a viewport whose top edge is the
    /// floor block's top edge and whose height is what the document holds below it.
    fn floor_viewport(&mut self) -> Option<Viewport> {
        let block = self.floor?;
        let top = if self.viewport.follow_output { self.index.offset_of(block) } else { None };
        match top {
            Some(top) if top > self.viewport.max_top(&self.index) => {
                let below = self.index.total_height().saturating_sub(top);
                Some(Viewport::restore(ScrollAnchor { block: Some(block), row: 0 }, false, below))
            }
            // The user scrolled away, the block is gone, or the content below it fills the
            // viewport: ordinary following takes over.
            _ => {
                self.floor = None;
                None
            }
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

    /// Asks for the rows of `wanted` that are not in memory, one request per chunk, skipping
    /// chunks already asked for and stopping at the in-flight limit. A request covers every
    /// missing row of its chunk inside `bounds`.
    fn plan_fetches(
        &mut self,
        block: BlockId,
        wanted: &Range<u64>,
        bounds: &Range<u64>,
        requests: &mut Vec<Request>,
    ) {
        if wanted.is_empty() {
            return;
        }
        let per_chunk = self.cache.chunk_rows();
        for chunk in wanted.start / per_chunk..=(wanted.end - 1) / per_chunk {
            if self.inflight.len() >= self.limits.max_inflight_fetches {
                return;
            }
            if self.inflight.contains_key(&(block, chunk)) {
                continue;
            }
            let rows = self.cache.chunk_range(chunk);
            let part = wanted.start.max(rows.start)..wanted.end.min(rows.end);
            if !self.cache.has_missing(block, part) {
                continue;
            }
            let Some(span) = self.cache.missing_span(block, chunk, bounds) else { continue };
            // A span lies inside one chunk, which has at most `MAX_CHUNK_ROWS` rows.
            let max_rows = u32::try_from(span.end - span.start).unwrap_or(u32::MAX);
            self.inflight.insert(
                (block, chunk),
                Inflight { first_row: span.start, max_rows, cols: self.cols },
            );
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
        for (id, state) in &self.blocks {
            let info = self.index.info(*id).ok_or(format!("block {id} is not indexed"))?;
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
        if let Some(block) = self.cache.block_ids().find(|id| !self.blocks.contains_key(id)) {
            return Err(format!("rows cached for unknown block {block}"));
        }
        if self.cache.bytes() > self.limits.row_cache_bytes {
            return Err(format!("row cache holds {} bytes", self.cache.bytes()));
        }
        if self.inflight.len() > self.limits.max_inflight_fetches {
            return Err(format!("{} fetches in flight", self.inflight.len()));
        }
        if let Some(alt) = &self.alt_screen
            && alt.grid.len() != alt.rows as usize
        {
            return Err("alt screen grid does not match its row count".to_owned());
        }
        Ok(())
    }
}
