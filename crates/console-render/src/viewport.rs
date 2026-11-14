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
/// document. An anchor whose block is not in the index resolves to the end.
///
/// # The top floor (spec §5.5 item 4)
///
/// `clear` at the prompt scrolls earlier blocks out of view without deleting them: the new
/// prompt is at the top edge although less than a viewport of content follows it.
/// [`scroll_block_to_top`](Self::scroll_block_to_top) therefore sets a **floor**: while the
/// floor block is in the index, the end of the scrollable range is the floor block's top edge
/// when that lies below the usual end, and the space under the document's last block is
/// blank. A following viewport sits at that position; a scroll up leaves it and a scroll down
/// returns to it. The floor ends by itself once the content from the floor block on fills the
/// viewport (ordinary following takes over), or when the floor block is removed.
///
/// # Follow output (spec §7.2)
///
/// While `follow_output` is true, [`on_content_changed`](Self::on_content_changed) keeps the
/// viewport at the end. Any deliberate scroll up turns it off; scrolling to the bottom or
/// [`scroll_to_end`](Self::scroll_to_end) (the End key) turns it on again. While it is off,
/// new content never moves the viewport.
///
/// # Normalized anchors
///
/// With follow mode off, every scroll and every
/// [`on_content_changed`](Self::on_content_changed) leaves the anchor **normalized**: it
/// names the block that really is at the top edge (the row offset lies inside the block) and
/// the position is not being clamped. Only a normalized anchor keeps the content at the top
/// edge still, so call `on_content_changed` after every batch of changes to the index.
///
/// # Persistence
///
/// `anchor` and `follow_output` are the values stored on the pane
/// (`console_domain::layout::Pane`). `sub_row` is the sub-row remainder that smooth
/// scrolling needs; it is not persisted and restores as 0. Create or restore a viewport
/// once the document's block list is loaded: an anchor block that is unknown when
/// `on_content_changed` first runs on a non-empty index is treated as gone.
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
    /// Document position of the anchor block when the anchor was last normalized. Used only
    /// to find the nearest surviving block when the anchor block disappears from the index.
    /// `None` until the anchor has been resolved against an index, and while following.
    anchor_index: Option<usize>,
    /// The block that [`scroll_block_to_top`](Self::scroll_block_to_top) put at the top edge
    /// while less than a viewport of content follows it. Not persisted.
    floor: Option<BlockId>,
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
    /// Document positions from the first to the last visible block (half-open). Empty when
    /// nothing is visible. Blocks of height zero inside this range are part of it but are
    /// not listed in `blocks`.
    pub indices: Range<usize>,
    /// The visible blocks in document order. Every one has a height above zero and a
    /// non-empty `span`; the spans tile `window` exactly.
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
        Self {
            anchor: END,
            sub_row: 0,
            height,
            follow_output: true,
            anchor_index: None,
            floor: None,
        }
    }

    /// A viewport restored from a pane's persisted scroll anchor and follow mode.
    ///
    /// The anchor is taken as it is. The first
    /// [`on_content_changed`](Self::on_content_changed) on a non-empty index normalizes it.
    #[must_use]
    pub fn restore(anchor: ScrollAnchor, follow_output: bool, height: u64) -> Self {
        Self { anchor, sub_row: 0, height, follow_output, anchor_index: None, floor: None }
    }

    /// The largest offset the top edge can have: the document height minus the viewport
    /// height (0 when the content is shorter than the viewport), or the top edge of the
    /// [floor](Self::floor) block when that lies further down. O(1) without a floor,
    /// O(log n) with one.
    #[must_use]
    pub fn max_top(&self, index: &HeightIndex) -> u64 {
        let end = index.total_height().saturating_sub(self.height);
        let floor = self.floor.and_then(|block| index.offset_of(block)).unwrap_or(0);
        end.max(floor)
    }

    /// The block a [`scroll_block_to_top`](Self::scroll_block_to_top) keeps at the end of
    /// the scrollable range, while it does.
    #[must_use]
    pub fn floor(&self) -> Option<BlockId> {
        self.floor
    }

    /// Scrolls so that `block` is at the top edge (spec §5.5 item 4: `clear` at the prompt
    /// scrolls earlier blocks out of view; history stays reachable by scrolling up). Returns
    /// false, and changes nothing, when the block is not in the index. O(log n).
    ///
    /// - More than a viewport of content from the block's top edge on: the viewport is
    ///   anchored at the block and follow mode is turned off, as for any jump into history.
    /// - Otherwise (the usual case: the block is the new prompt at the end of the document)
    ///   the block becomes the [floor](Self::floor): the viewport stays at the end of the
    ///   scrollable range, which now is the block's top edge, and keeps following. New
    ///   output grows downward under the block; when it fills the viewport the floor ends
    ///   and the viewport follows the document's end as usual.
    pub fn scroll_block_to_top(&mut self, index: &HeightIndex, block: BlockId) -> bool {
        let Some(top) = index.offset_of(block) else { return false };
        if top.saturating_add(self.height) < index.total_height() {
            self.floor = None;
            self.follow_output = false;
            self.pin(index, top);
        } else {
            self.floor = Some(block);
            self.follow_end();
            self.follow_output = true;
        }
        true
    }

    /// Offset of the viewport's top edge from the top of the document, derived from the
    /// anchor and clamped to [`max_top`](Self::max_top). O(log n).
    #[must_use]
    pub fn top(&self, index: &HeightIndex) -> u64 {
        let max_top = self.max_top(index);
        let anchored = self
            .anchor
            .block
            .and_then(|block| index.offset_of(block))
            .map(|block_top| block_top.saturating_add(self.anchor_offset(index)));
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
    /// With a [floor](Self::floor) the viewport can reach past the document's last block;
    /// the window then ends at the document's end and the rest of the viewport is blank.
    ///
    /// Costs O(log n) per block returned at worst, and O(log n) plus the number of blocks
    /// returned when no block has height zero; it never walks the history (spec §14.3
    /// Spike B). The result runs from the block containing the window's first unit to the
    /// block containing its last unit. Blocks of height zero have nothing to show and are
    /// not returned; a run of them is skipped in O(log n) however long it is.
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
        let row_height = index.row_height();
        let mut blocks = index.iter_from(first.index);
        while let Some(block) = blocks.next() {
            if block.index > last.index {
                break;
            }
            if block.height == 0 {
                // Skip the whole run of empty blocks: the next block with any height is the
                // one that contains this offset.
                match index.block_at(block.top) {
                    Some(hit) if hit.index <= last.index => blocks = index.iter_from(hit.index),
                    _ => break,
                }
                continue;
            }
            let bottom = block.top.saturating_add(block.height);
            let span = start.max(block.top) - block.top..end.min(bottom) - block.top;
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
        visible.indices = first.index..last.index + 1;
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
        self.follow_end();
        self.follow_output = true;
    }

    /// Call once after a batch of changes to the index (spec §7.2 "Output updates are
    /// batched per frame"). O(log n).
    ///
    /// **Follow mode on:** the viewport stays at the end.
    ///
    /// **Follow mode off:** the content at the top edge stays where it is, whatever arrives
    /// below it and however heights above it change. A valid anchor is left alone. An anchor
    /// that no longer describes the top edge is replaced by one that does, without moving
    /// the viewport:
    ///
    /// - The anchor row lies past the end of its block (the block shrank, for example a
    ///   re-wrap at a wider width, or a measurement smaller than the estimate): the anchor
    ///   moves to the block that is at the top edge now.
    /// - The document became too short for the anchor (the position is being clamped): the
    ///   anchor moves to the clamped position, so the viewport stays there when the
    ///   document grows again.
    /// - The anchor block is gone (removed without [`before_remove`](Self::before_remove)):
    ///   the anchor moves to the top of the block that took its document position, the
    ///   nearest surviving neighbour, or to the end when nothing follows. This is exact when
    ///   the batch removed no other block above it and inserted none; `before_remove` is
    ///   exact always.
    /// - The anchor was never resolved (a restored viewport whose block is unknown, or the
    ///   end-of-document anchor): it is pinned to the position the end resolves to now. On
    ///   an empty index it is left untouched until content arrives.
    ///
    /// One case cannot keep the content still: a document shorter than the viewport is
    /// always shown from its top, so content inserted or growing above the anchor pushes
    /// everything down until the document fills the viewport.
    pub fn on_content_changed(&mut self, index: &HeightIndex) {
        // A floor that no longer lies below the document's usual end has done its work; one
        // whose block is gone has nothing to hold.
        if let Some(block) = self.floor {
            let end = index.total_height().saturating_sub(self.height);
            if index.offset_of(block).is_none_or(|top| top <= end) {
                self.floor = None;
            }
        }
        if self.follow_output {
            self.follow_end();
            return;
        }
        let max_top = self.max_top(index);
        if let Some(block) = self.anchor.block.and_then(|block| index.info(block)) {
            let offset = self.anchor_offset(index);
            let top = block.top.saturating_add(offset);
            if offset >= block.height || top > max_top {
                self.pin(index, top.min(max_top));
            } else {
                self.anchor_index = Some(block.index);
            }
            return;
        }
        match self.anchor_index {
            Some(position) => match index.get(position) {
                Some(next) => self.pin(index, next.top.min(max_top)),
                None => self.pin(index, max_top),
            },
            None if index.is_empty() => {}
            None => self.pin(index, max_top),
        }
    }

    /// Call before removing block `id` from the index. If the viewport is anchored to that
    /// block, the anchor moves to the top of the block after it (or to the end of the
    /// document when it is the last block), so the viewport stays next to the removed
    /// content rather than jumping. O(log n) when the anchor block is `id`, O(1) otherwise.
    ///
    /// Optional but exact: without it, [`on_content_changed`](Self::on_content_changed)
    /// recovers from the anchor block's last known document position, which is off by the
    /// number of other blocks removed or inserted above it in the same batch.
    pub fn before_remove(&mut self, index: &HeightIndex, id: BlockId) {
        if self.floor == Some(id) {
            self.floor = None;
        }
        if self.anchor.block != Some(id) {
            return;
        }
        let position = index.index_of(id);
        let next = position.and_then(|position| index.get(position + 1));
        self.anchor = next.map_or(END, |block| ScrollAnchor { block: Some(block.id), row: 0 });
        self.sub_row = 0;
        // After the removal the next block sits at the removed block's position.
        self.anchor_index = position;
    }

    /// Distance from the anchor block's top edge to the viewport's top edge.
    fn anchor_offset(&self, index: &HeightIndex) -> u64 {
        u64::from(self.anchor.row).saturating_mul(index.row_height()).saturating_add(self.sub_row)
    }

    /// Anchors to the end of the document.
    fn follow_end(&mut self) {
        self.anchor = END;
        self.sub_row = 0;
        self.anchor_index = None;
    }

    /// Applies the follow-mode rules for a move to `target` and re-anchors there.
    fn move_to(&mut self, index: &HeightIndex, target: u64, upward: bool) {
        if target >= self.max_top(index) {
            self.follow_end();
            self.follow_output = true;
            return;
        }
        if upward {
            self.follow_output = false;
        }
        self.pin(index, target);
    }

    /// Anchors the top edge at absolute offset `top`: the anchor names the block that
    /// contains `top`, which makes it normalized.
    fn pin(&mut self, index: &HeightIndex, top: u64) {
        match index.block_at(top) {
            Some(hit) => {
                let row_height = index.row_height();
                let row = u32::try_from(hit.offset_in_block / row_height).unwrap_or(u32::MAX);
                self.anchor = ScrollAnchor { block: Some(hit.id), row };
                // Whatever does not fit in `row` (the sub-row remainder, and the excess of a
                // block taller than `u32::MAX` rows) stays in `sub_row`, so no offset is lost.
                self.sub_row = hit.offset_in_block - u64::from(row) * row_height;
                self.anchor_index = Some(hit.index);
            }
            None => {
                // Nothing at `top`: the document has no content there (it is empty, or
                // `top` is its very end). Remember the position so that the first block to
                // appear there becomes the anchor and the viewport stays at this offset.
                self.anchor = END;
                self.sub_row = 0;
                self.anchor_index = Some(index.len());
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
