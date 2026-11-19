//! Viewport virtualization, scroll anchoring, and follow mode (spec §8.2 "Virtualization",
//! §8.2 "Follow mode", §7.4).
//!
//! A [`Viewport`] is the per-pane scroll state (spec §3.1 "Pane": scroll anchor and
//! follow-output mode are per placement). It never stores an absolute scroll offset. It
//! stores an **anchor**: the cell at the top edge of the viewport and how far into that
//! cell the edge is. The absolute offset is derived from the [`HeightIndex`] on demand.
//!
//! That is what makes scrolling stable: when a cell above the viewport changes height
//! (an estimate is corrected, a cell is pruned, older history is inserted), the anchor does
//! not change, the derived offset shifts by exactly the height difference, and the content
//! at the top of the viewport stays where it is.

use std::ops::Range;

use console_domain::ids::CellId;

use crate::height_index::HeightIndex;

/// Where a viewport's top edge is: a cell and a row inside it (spec §3.1 "Pane": the pane's scroll
/// anchor). Persisted per pane by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ScrollAnchor {
    /// Cell at the top of the viewport; `None` means the end of the document.
    pub cell: Option<CellId>,
    /// Row offset inside that cell.
    pub row: u32,
}

/// Per-pane scroll state over one document (spec §3.1 "Pane", §8.2).
///
/// # Position
///
/// - `anchor.cell == None`: the viewport is at the **end of the document** (its bottom
///   edge is the document's bottom edge, or its top edge is the document's top when the
///   content is shorter than the viewport).
/// - `anchor.cell == Some(b)`: the viewport's top edge is
///   `anchor.row × row_height + sub_row` layout units below the top edge of cell `b`.
///   Rows count from the cell's top edge in units of the index's row height.
///
/// The position is always clamped so the viewport does not extend past the end of the
/// document. An anchor whose cell is not in the index resolves to the end.
///
/// # The top floor (spec §8.2)
///
/// `clear` at the prompt scrolls earlier cells out of view without deleting them: the new
/// prompt is at the top edge although less than a viewport of content follows it.
/// [`scroll_cell_to_top`](Self::scroll_cell_to_top) therefore sets a **floor**: while the
/// floor cell is in the index, the end of the scrollable range is the floor cell's top edge
/// when that lies below the usual end, and the space under the document's last cell is
/// blank. A following viewport sits at that position; a scroll up leaves it and a scroll down
/// returns to it. The floor ends by itself once the content from the floor cell on fills the
/// viewport (ordinary following takes over), or when the floor cell is removed.
///
/// # Follow output (spec §8.2)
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
/// names the cell that really is at the top edge (the row offset lies inside the cell) and
/// the position is not being clamped. Only a normalized anchor keeps the content at the top
/// edge still, so call `on_content_changed` after every batch of changes to the index.
///
/// # Persistence
///
/// `anchor` and `follow_output` are the values stored on the pane
/// (the pane record). `sub_row` is the sub-row remainder that smooth
/// scrolling needs; it is not persisted and restores as 0. Create or restore a viewport
/// once the document's cell list is loaded: an anchor cell that is unknown when
/// `on_content_changed` first runs on a non-empty index is treated as gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    /// Cell and row at the top edge of the viewport; `cell == None` means the end.
    pub anchor: ScrollAnchor,
    /// Layout units between the top of the anchor row and the viewport's top edge.
    pub sub_row: u64,
    /// Height of the viewport in layout units.
    pub height: u64,
    /// Whether the pane follows new output (spec §8.2).
    pub follow_output: bool,
    /// Document position of the anchor cell when the anchor was last normalized. Used only
    /// to find the nearest surviving cell when the anchor cell disappears from the index.
    /// `None` until the anchor has been resolved against an index, and while following.
    anchor_index: Option<usize>,
    /// The cell that [`scroll_cell_to_top`](Self::scroll_cell_to_top) put at the top edge
    /// while less than a viewport of content follows it. Not persisted.
    floor: Option<CellId>,
}

/// One cell intersecting the viewport ([`Viewport::visible`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleCell {
    /// Position of the cell in the document.
    pub index: usize,
    /// The cell.
    pub id: CellId,
    /// The cell revision the height index holds; pass it back to
    /// [`HeightIndex::set_measured`] after laying the cell out.
    pub revision: u64,
    /// Offset of the cell's top edge from the top of the document. The cell is painted at
    /// `top - VisibleRange::top_offset` relative to the viewport (possibly negative).
    pub top: u64,
    /// Current height of the cell.
    pub height: u64,
    /// False when `height` is an estimate: the cell still needs to be laid out.
    pub measured: bool,
    /// The part of the cell inside the window, in layout units from the cell's top edge.
    pub span: Range<u64>,
    /// The rows covering `span`, counted from the cell's top edge in units of the row
    /// height: `span.start / row_height .. ceil(span.end / row_height)`. Only these rows of
    /// a tall cell need to be laid out (spec §8.2 "only visible rows inside large cells").
    pub rows: Range<u64>,
}

/// The cells, and the rows inside them, that intersect a viewport plus its overdraw
/// ([`Viewport::visible`]; spec §8.2 "Virtualization").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleRange {
    /// Offset of the viewport's top edge from the top of the document.
    pub top_offset: u64,
    /// The window that was queried: the viewport extended by the overdraw on both sides and
    /// clamped to the document, as absolute offsets.
    pub window: Range<u64>,
    /// Document positions from the first to the last visible cell (half-open). Empty when
    /// nothing is visible. Cells of height zero inside this range are part of it but are
    /// not listed in `cells`.
    pub indices: Range<usize>,
    /// The visible cells in document order. Every one has a height above zero and a
    /// non-empty `span`; the spans tile `window` exactly.
    pub cells: Vec<VisibleCell>,
}

impl VisibleRange {
    /// Position of the first visible cell.
    #[must_use]
    pub fn first(&self) -> Option<usize> {
        (!self.indices.is_empty()).then_some(self.indices.start)
    }

    /// Position of the last visible cell (inclusive).
    #[must_use]
    pub fn last(&self) -> Option<usize> {
        (!self.indices.is_empty()).then(|| self.indices.end - 1)
    }

    /// True when no cell is visible.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }
}

/// The end-of-document anchor.
const END: ScrollAnchor = ScrollAnchor { cell: None, row: 0 };

impl Viewport {
    /// A viewport of the given height at the end of the document, following output. This is
    /// the state of a new pane.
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
    /// [floor](Self::floor) cell when that lies further down. O(1) without a floor,
    /// O(log n) with one.
    #[must_use]
    pub fn max_top(&self, index: &HeightIndex) -> u64 {
        let end = index.total_height().saturating_sub(self.height);
        let floor = self.floor.and_then(|cell| index.offset_of(cell)).unwrap_or(0);
        end.max(floor)
    }

    /// The cell a [`scroll_cell_to_top`](Self::scroll_cell_to_top) keeps at the end of
    /// the scrollable range, while it does.
    #[must_use]
    pub fn floor(&self) -> Option<CellId> {
        self.floor
    }

    /// Scrolls so that `cell` is at the top edge (spec §8.2: `clear` at the prompt
    /// scrolls earlier cells out of view; history stays reachable by scrolling up). Returns
    /// false, and changes nothing, when the cell is not in the index. O(log n).
    ///
    /// - More than a viewport of content from the cell's top edge on: the viewport is
    ///   anchored at the cell and follow mode is turned off, as for any jump into history.
    /// - Otherwise (the usual case: the cell is the new prompt at the end of the document)
    ///   the cell becomes the [floor](Self::floor): the viewport stays at the end of the
    ///   scrollable range, which now is the cell's top edge, and keeps following. New
    ///   output grows downward under the cell; when it fills the viewport the floor ends
    ///   and the viewport follows the document's end as usual.
    pub fn scroll_cell_to_top(&mut self, index: &HeightIndex, cell: CellId) -> bool {
        let Some(top) = index.offset_of(cell) else { return false };
        if top.saturating_add(self.height) < index.total_height() {
            self.floor = None;
            self.follow_output = false;
            self.pin(index, top);
        } else {
            self.floor = Some(cell);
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
            .cell
            .and_then(|cell| index.offset_of(cell))
            .map(|cell_top| cell_top.saturating_add(self.anchor_offset(index)));
        anchored.map_or(max_top, |top| top.min(max_top))
    }

    /// True when the viewport shows the end of the document.
    #[must_use]
    pub fn is_at_end(&self, index: &HeightIndex) -> bool {
        self.top(index) >= self.max_top(index)
    }

    /// The cells, and inside tall cells the rows, that intersect the viewport extended by
    /// `overdraw` layout units above and below (spec §8.2 "Virtualization").
    ///
    /// With a [floor](Self::floor) the viewport can reach past the document's last cell;
    /// the window then ends at the document's end and the rest of the viewport is blank.
    ///
    /// Costs O(log n) per cell returned at worst, and O(log n) plus the number of cells
    /// returned when no cell has height zero; it never walks the history (spec §8.2).
    /// Spike B). The result runs from the cell containing the window's first unit to the
    /// cell containing its last unit. Cells of height zero have nothing to show and are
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
            VisibleRange { top_offset: top, window: start..end, indices: 0..0, cells: Vec::new() };
        if start == end {
            return visible;
        }
        let (Some(first), Some(last)) = (index.cell_at(start), index.cell_at(end - 1)) else {
            return visible;
        };
        let row_height = index.row_height();
        let mut cells = index.iter_from(first.index);
        while let Some(cell) = cells.next() {
            if cell.index > last.index {
                break;
            }
            if cell.height == 0 {
                // Skip the whole run of empty cells: the next cell with any height is the
                // one that contains this offset.
                match index.cell_at(cell.top) {
                    Some(hit) if hit.index <= last.index => cells = index.iter_from(hit.index),
                    _ => break,
                }
                continue;
            }
            let bottom = cell.top.saturating_add(cell.height);
            let span = start.max(cell.top) - cell.top..end.min(bottom) - cell.top;
            let rows = span.start / row_height..span.end.div_ceil(row_height);
            visible.cells.push(VisibleCell {
                index: cell.index,
                id: cell.id,
                revision: cell.revision,
                top: cell.top,
                height: cell.height,
                measured: cell.measured,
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
    /// Follow mode (spec §8.2): a scroll that ends at the bottom turns it on; any other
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

    /// Jumps to the end of the document and turns follow mode on (the End key, spec §8.2).
    pub fn scroll_to_end(&mut self, _index: &HeightIndex) {
        self.follow_end();
        self.follow_output = true;
    }

    /// Call once after a batch of changes to the index (spec §8.2 "Output updates are
    /// batched per frame"). O(log n).
    ///
    /// **Follow mode on:** the viewport stays at the end.
    ///
    /// **Follow mode off:** the content at the top edge stays where it is, whatever arrives
    /// below it and however heights above it change. A valid anchor is left alone. An anchor
    /// that no longer describes the top edge is replaced by one that does, without moving
    /// the viewport:
    ///
    /// - The anchor row lies past the end of its cell (the cell shrank, for example a
    ///   re-wrap at a wider width, or a measurement smaller than the estimate): the anchor
    ///   moves to the cell that is at the top edge now.
    /// - The document became too short for the anchor (the position is being clamped): the
    ///   anchor moves to the clamped position, so the viewport stays there when the
    ///   document grows again.
    /// - The anchor cell is gone (removed without [`before_remove`](Self::before_remove)):
    ///   the anchor moves to the top of the cell that took its document position, the
    ///   nearest surviving neighbour, or to the end when nothing follows. This is exact when
    ///   the batch removed no other cell above it and inserted none; `before_remove` is
    ///   exact always.
    /// - The anchor was never resolved (a restored viewport whose cell is unknown, or the
    ///   end-of-document anchor): it is pinned to the position the end resolves to now. On
    ///   an empty index it is left untouched until content arrives.
    ///
    /// One case cannot keep the content still: a document shorter than the viewport is
    /// always shown from its top, so content inserted or growing above the anchor pushes
    /// everything down until the document fills the viewport.
    pub fn on_content_changed(&mut self, index: &HeightIndex) {
        // A floor that no longer lies below the document's usual end has done its work; one
        // whose cell is gone has nothing to hold.
        if let Some(cell) = self.floor {
            let end = index.total_height().saturating_sub(self.height);
            if index.offset_of(cell).is_none_or(|top| top <= end) {
                self.floor = None;
            }
        }
        if self.follow_output {
            self.follow_end();
            return;
        }
        let max_top = self.max_top(index);
        if let Some(cell) = self.anchor.cell.and_then(|cell| index.info(cell)) {
            let offset = self.anchor_offset(index);
            let top = cell.top.saturating_add(offset);
            if offset >= cell.height || top > max_top {
                self.pin(index, top.min(max_top));
            } else {
                self.anchor_index = Some(cell.index);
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

    /// Call before removing cell `id` from the index. If the viewport is anchored to that
    /// cell, the anchor moves to the top of the cell after it (or to the end of the
    /// document when it is the last cell), so the viewport stays next to the removed
    /// content rather than jumping. O(log n) when the anchor cell is `id`, O(1) otherwise.
    ///
    /// Optional but exact: without it, [`on_content_changed`](Self::on_content_changed)
    /// recovers from the anchor cell's last known document position, which is off by the
    /// number of other cells removed or inserted above it in the same batch.
    pub fn before_remove(&mut self, index: &HeightIndex, id: CellId) {
        if self.floor == Some(id) {
            self.floor = None;
        }
        if self.anchor.cell != Some(id) {
            return;
        }
        let position = index.index_of(id);
        let next = position.and_then(|position| index.get(position + 1));
        self.anchor = next.map_or(END, |cell| ScrollAnchor { cell: Some(cell.id), row: 0 });
        self.sub_row = 0;
        // After the removal the next cell sits at the removed cell's position.
        self.anchor_index = position;
    }

    /// Distance from the anchor cell's top edge to the viewport's top edge.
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

    /// Anchors the top edge at absolute offset `top`: the anchor names the cell that
    /// contains `top`, which makes it normalized.
    fn pin(&mut self, index: &HeightIndex, top: u64) {
        match index.cell_at(top) {
            Some(hit) => {
                let row_height = index.row_height();
                let row = u32::try_from(hit.offset_in_cell / row_height).unwrap_or(u32::MAX);
                self.anchor = ScrollAnchor { cell: Some(hit.id), row };
                // Whatever does not fit in `row` (the sub-row remainder, and the excess of a
                // cell taller than `u32::MAX` rows) stays in `sub_row`, so no offset is lost.
                self.sub_row = hit.offset_in_cell - u64::from(row) * row_height;
                self.anchor_index = Some(hit.index);
            }
            None => {
                // Nothing at `top`: the document has no content there (it is empty, or
                // `top` is its very end). Remember the position so that the first cell to
                // appear there becomes the anchor and the viewport stays at this offset.
                self.anchor = END;
                self.sub_row = 0;
                self.anchor_index = Some(index.len());
            }
        }
    }
}

#[cfg(test)]
#[path = "viewport_tests.rs"]
mod tests;
