//! Viewport virtualization, scroll anchoring, and follow mode (spec §5.6 "Virtualization",
//! §7.2 "Follow output", §6.5 "Viewport subscriptions").
//!
//! A [`Viewport`] is the per-pane scroll state (spec §3.1 "Pane": scroll anchor and
//! follow-output mode are per placement). It never stores an absolute scroll offset. It
//! stores an **anchor**: the block at the top edge of the viewport and how far into that
//! block the edge is. The absolute offset is derived from the [`HeightIndex`] on demand.
//!
//! That is what makes scrolling stable: when a block above the viewport changes height
//! (an estimate is corrected, a block is pruned, older history is inserted), the anchor does
//! not change, the derived offset shifts by exactly the height difference, and the content
//! at the top of the viewport stays where it is.

use std::ops::Range;

use console_domain::{BlockId, ScrollAnchor};

use crate::height_index::HeightIndex;

/// Per-pane scroll state over one document (spec §3.1 "Pane", §7.2).
///
/// # Position
///
/// - `anchor.block == None`: the viewport is at the **end of the document** (its bottom
///   edge is the document's bottom edge, or its top edge is the document's top when the
///   content is shorter than the viewport).
/// - `anchor.block == Some(b)`: the viewport's top edge is
///   `anchor.row × row_height + sub_row` layout units below the top edge of block `b`.
///   Rows count from the block's top edge in units of the index's row height.
///
/// The position is always clamped so the viewport does not extend past the end of the
/// document. An anchor whose block is no longer in the index resolves to the end.
///
/// # Follow output (spec §7.2)
///
/// While `follow_output` is true, [`on_content_changed`](Self::on_content_changed) keeps the
/// viewport at the end. Any deliberate scroll up turns it off; scrolling to the bottom or
/// [`scroll_to_end`](Self::scroll_to_end) (the End key) turns it on again. While it is off,
/// new content never moves the viewport.
///
/// # Persistence
///
/// `anchor` and `follow_output` are the values stored on the pane
/// (`console_domain::layout::Pane`). `sub_row` is the sub-row remainder that smooth
/// scrolling needs; it is not persisted and restores as 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    /// Block and row at the top edge of the viewport; `block == None` means the end.
    pub anchor: ScrollAnchor,
    /// Layout units between the top of the anchor row and the viewport's top edge.
    pub sub_row: u64,
    /// Height of the viewport in layout units.
    pub height: u64,
    /// Whether the pane follows new output (spec §7.2).
    pub follow_output: bool,
}

/// One block intersecting the viewport ([`Viewport::visible`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleBlock {
    /// Position of the block in the document.
    pub index: usize,
    /// The block.
    pub id: BlockId,
    /// The block revision the height index holds; pass it back to
    /// [`HeightIndex::set_measured`] after laying the block out.
    pub revision: u64,
    /// Offset of the block's top edge from the top of the document. The block is painted at
    /// `top - VisibleRange::top_offset` relative to the viewport (possibly negative).
    pub top: u64,
    /// Current height of the block.
    pub height: u64,
    /// False when `height` is an estimate: the block still needs to be laid out.
    pub measured: bool,
    /// The part of the block inside the window, in layout units from the block's top edge.
    pub span: Range<u64>,
    /// The rows covering `span`, counted from the block's top edge in units of the row
    /// height: `span.start / row_height .. ceil(span.end / row_height)`. Only these rows of
    /// a tall block need to be laid out (spec §5.6 "only visible rows inside large blocks").
    pub rows: Range<u64>,
}

/// The blocks, and the rows inside them, that intersect a viewport plus its overdraw
/// ([`Viewport::visible`]; spec §5.6 "Virtualization").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleRange {
    /// Offset of the viewport's top edge from the top of the document.
    pub top_offset: u64,
    /// The window that was queried: the viewport extended by the overdraw on both sides and
    /// clamped to the document, as absolute offsets.
    pub window: Range<u64>,
    /// Document positions of the blocks in `blocks` (half-open). Empty when nothing is
    /// visible.
    pub indices: Range<usize>,
    /// The visible blocks in document order, one per position in `indices`.
    pub blocks: Vec<VisibleBlock>,
}

impl VisibleRange {
    /// Position of the first visible block.
    #[must_use]
    pub fn first(&self) -> Option<usize> {
        (!self.indices.is_empty()).then_some(self.indices.start)
    }

    /// Position of the last visible block (inclusive).
    #[must_use]
    pub fn last(&self) -> Option<usize> {
        (!self.indices.is_empty()).then(|| self.indices.end - 1)
    }

    /// True when no block is visible.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }
}

/// The end-of-document anchor.
const END: ScrollAnchor = ScrollAnchor { block: None, row: 0 };

impl Viewport {
    /// A viewport of the given height at the end of the document, following output. This is
    /// the state of a new pane (`console_domain::layout::Pane::new`).
    #[must_use]
    pub fn new(height: u64) -> Self {
        Self { anchor: END, sub_row: 0, height, follow_output: true }
    }

    /// A viewport restored from a pane's persisted scroll anchor and follow mode.
    #[must_use]
    pub fn restore(anchor: ScrollAnchor, follow_output: bool, height: u64) -> Self {
        Self { anchor, sub_row: 0, height, follow_output }
    }

    /// The largest offset the top edge can have: the document height minus the viewport
    /// height, or 0 when the content is shorter than the viewport.
    #[must_use]
    pub fn max_top(&self, index: &HeightIndex) -> u64 {
        index.total_height().saturating_sub(self.height)
    }

    /// Offset of the viewport's top edge from the top of the document, derived from the
    /// anchor and clamped to [`max_top`](Self::max_top). O(log n).
    #[must_use]
    pub fn top(&self, index: &HeightIndex) -> u64 {
        let max_top = self.max_top(index);
        let anchored = self.anchor.block.and_then(|block| index.offset_of(block)).map(|top| {
            let rows = u64::from(self.anchor.row).saturating_mul(index.row_height());
            top.saturating_add(rows).saturating_add(self.sub_row)
        });
        anchored.map_or(max_top, |top| top.min(max_top))
    }

    /// True when the viewport shows the end of the document.
    #[must_use]
    pub fn is_at_end(&self, index: &HeightIndex) -> bool {
        self.top(index) >= self.max_top(index)
    }

    /// The blocks, and inside tall blocks the rows, that intersect the viewport extended by
    /// `overdraw` layout units above and below (spec §5.6 "Virtualization").
    ///
    /// Costs O(log n) plus the number of blocks returned; it never walks the history
    /// (spec §14.3 Spike B). The range is contiguous: it runs from the block containing the
    /// window's first unit to the block containing its last unit. Blocks of height zero
    /// between those two are included with an empty span; at the edges they are not.
    #[must_use]
    pub fn visible(&self, index: &HeightIndex, overdraw: u64) -> VisibleRange {
        let top = self.top(index);
        let start = top.saturating_sub(overdraw);
        let end = top
            .saturating_add(self.height)
            .saturating_add(overdraw)
            .min(index.total_height())
            .max(start);
        let mut visible =
            VisibleRange { top_offset: top, window: start..end, indices: 0..0, blocks: Vec::new() };
        if start == end {
            return visible;
        }
        let (Some(first), Some(last)) = (index.block_at(start), index.block_at(end - 1)) else {
            return visible;
        };
        let count = last.index.saturating_sub(first.index) + 1;
        let row_height = index.row_height();
        visible.blocks.reserve_exact(count);
        for block in index.iter_from(first.index).take(count) {
            let bottom = block.top.saturating_add(block.height);
            let span = start.max(block.top) - block.top..end.min(bottom).max(block.top) - block.top;
            let rows = span.start / row_height..span.end.div_ceil(row_height);
            visible.blocks.push(VisibleBlock {
                index: block.index,
                id: block.id,
                revision: block.revision,
                top: block.top,
                height: block.height,
                measured: block.measured,
                span,
                rows,
            });
        }
        visible.indices = first.index..first.index + visible.blocks.len();
        visible
    }

    /// A user scroll by `delta` layout units: negative is up (toward older content),
    /// positive is down. O(log n).
    ///
    /// Follow mode (spec §7.2): a scroll that ends at the bottom turns it on; any other
    /// scroll up turns it off. A zero delta does nothing.
    pub fn scroll_by(&mut self, index: &HeightIndex, delta: i64) {
        if delta == 0 {
            return;
        }
        let top = self.top(index);
        let target = if delta < 0 {
            top.saturating_sub(delta.unsigned_abs())
        } else {
            top.saturating_add(delta.unsigned_abs())
        };
        self.move_to(index, target, delta < 0);
    }

    /// Moves the top edge to an absolute offset, clamped to the document (scrollbar drag).
    /// O(log n).
    ///
    /// Follow mode: ending at the bottom turns it on; otherwise moving up turns it off.
    pub fn scroll_to_offset(&mut self, index: &HeightIndex, top: u64) {
        let upward = top < self.top(index);
        self.move_to(index, top, upward);
    }

    /// Jumps to the end of the document and turns follow mode on (the End key, spec §7.2).
    pub fn scroll_to_end(&mut self, _index: &HeightIndex) {
        self.anchor = END;
        self.sub_row = 0;
        self.follow_output = true;
    }

    /// Call once after a batch of changes to the index (spec §7.2 "Output updates are
    /// batched per frame"). O(1), or O(log n) when the anchor has to be repaired.
    ///
    /// - Follow mode on: the viewport stays at the end.
    /// - Follow mode off: the anchor is kept, so the content at the top edge stays put while
    ///   heights above it change and new output arrives below.
    ///
    /// With follow mode off, an anchor that names no block in the index (the end-of-document
    /// anchor, or a block removed without [`before_remove`](Self::before_remove)) is
    /// replaced by the concrete position the end resolves to now, so that later output does
    /// not drag the viewport along.
    pub fn on_content_changed(&mut self, index: &HeightIndex) {
        if self.follow_output {
            self.anchor = END;
            self.sub_row = 0;
            return;
        }
        let anchored = self.anchor.block.is_some_and(|block| index.contains(block));
        if !anchored {
            self.anchor_at(index, self.max_top(index));
        }
    }

    /// Call before removing block `id` from the index. If the viewport is anchored to that
    /// block, the anchor moves to the top of the block after it (or to the end of the
    /// document when it is the last block), so the viewport stays next to the removed
    /// content rather than jumping. O(log n) when the anchor block is `id`, O(1) otherwise.
    pub fn before_remove(&mut self, index: &HeightIndex, id: BlockId) {
        if self.anchor.block != Some(id) {
            return;
        }
        let next = index.index_of(id).and_then(|position| index.get(position + 1));
        self.anchor = next.map_or(END, |block| ScrollAnchor { block: Some(block.id), row: 0 });
        self.sub_row = 0;
    }

    /// Applies the follow-mode rules for a move to `target` and re-anchors there.
    fn move_to(&mut self, index: &HeightIndex, target: u64, upward: bool) {
        let max_top = self.max_top(index);
        if target >= max_top {
            self.anchor = END;
            self.sub_row = 0;
            self.follow_output = true;
            return;
        }
        if upward {
            self.follow_output = false;
        }
        self.anchor_at(index, target);
    }

    /// Anchors the top edge at absolute offset `top`.
    fn anchor_at(&mut self, index: &HeightIndex, top: u64) {
        match index.block_at(top) {
            Some(hit) => {
                let row_height = index.row_height();
                let row = u32::try_from(hit.offset_in_block / row_height).unwrap_or(u32::MAX);
                self.anchor = ScrollAnchor { block: Some(hit.id), row };
                // Whatever does not fit in `row` (the sub-row remainder, and the excess of a
                // block taller than `u32::MAX` rows) stays in `sub_row`, so no offset is lost.
                self.sub_row = hit.offset_in_block - u64::from(row) * row_height;
            }
            None => {
                self.anchor = END;
                self.sub_row = 0;
            }
        }
    }
}

/// The window to subscribe to: the visible blocks plus `margin_blocks` blocks on each side,
/// clamped to the document, as `(first, last)` block IDs, inclusive (spec §6.5 "Viewport
/// subscriptions": "the block ID range plus a margin"). O(log n).
///
/// Returns `None` when nothing is visible. The client receives full deltas inside the
/// window and metadata deltas outside it; recompute the window whenever the visible range
/// changes ("Scrolling moves the window").
#[must_use]
pub fn subscription_window(
    index: &HeightIndex,
    visible: &VisibleRange,
    margin_blocks: usize,
) -> Option<(BlockId, BlockId)> {
    let last_index = index.len().checked_sub(1)?;
    let first = visible.first()?.saturating_sub(margin_blocks).min(last_index);
    let last = visible.last()?.saturating_add(margin_blocks).min(last_index);
    Some((index.get(first)?.id, index.get(last)?.id))
}

#[cfg(test)]
#[path = "viewport_tests.rs"]
mod tests;
