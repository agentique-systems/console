//! What a [`SessionView`](super::SessionView) keeps between frames for the blocks on screen
//! (spec §7.2: "stable block IDs and revision keys prevent rebuilding unchanged subtrees").
//!
//! One [`BlockCache`] exists per block of the last frame's plan and is dropped when the
//! block leaves it, so the caches are bounded by what is on screen, never by the document
//! (spec §5.6).

use std::ops::Range;
use std::sync::Arc;

use console_domain::BlockId;
use console_render::document::{CursorData, RowData};
use gpui::SharedString;

use super::convert::{CursorLook, grid_cursor, grid_row, placeholder_row};
use crate::blocks::{ErrorContent, HeaderContent};
use crate::terminal::{GridCache, GridRow, GridSnapshot};

/// The most rows one grid snapshot holds. A pane shows far fewer; the bound keeps a
/// nonsensical viewport from allocating without limit.
pub(super) const MAX_SNAPSHOT_ROWS: u64 = 4096;

/// The debug selector and accessibility id of the rows of `block` (its head preview, when
/// the block is collapsed).
#[must_use]
pub fn rows_id(block: BlockId) -> String {
    format!("console.block.{block}.rows")
}

/// The debug selector and accessibility id of the tail preview of a collapsed `block`.
#[must_use]
pub fn tail_rows_id(block: BlockId) -> String {
    format!("console.block.{block}.rows.tail")
}

/// What a snapshot was built from. Rows of one block revision never change, so two equal
/// keys mean equal rows.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SnapshotKey {
    /// The block revision, or the alt screen's change counter.
    revision: u64,
    /// Counts layout changes: a new width has other rows under the same revision.
    epoch: u64,
    /// The rows the snapshot covers.
    rows: Range<u64>,
    /// How many of them were in memory, and a checksum of which.
    loaded: (usize, u64),
    cols: u16,
}

/// A checksum of the row numbers in `loaded`, so that "the same number of rows" is not
/// mistaken for "the same rows".
fn loaded_signature<T>(loaded: &[(u64, T)]) -> (usize, u64) {
    let sum = loaded.iter().fold(0u64, |sum, (row, _)| {
        sum.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(row.wrapping_add(1))
    });
    (loaded.len(), sum)
}

/// What a snapshot is built from ([`GridSlot::update`]).
#[derive(Debug, Clone)]
pub(super) struct Region<'a> {
    /// The block revision, or the alt screen's change counter.
    pub revision: u64,
    /// The view's count of layout changes.
    pub epoch: u64,
    /// The rows to show, in the row space of `loaded` and `cursor`.
    pub rows: Range<u64>,
    /// The rows of `rows` that are in memory, ascending by row number.
    pub loaded: &'a [(u64, &'a RowData)],
    /// The cursor of the block or screen, if it holds one.
    pub cursor: Option<CursorData>,
    /// How the cursor is drawn.
    pub look: CursorLook,
    /// Width of the grid in columns.
    pub cols: u16,
}

/// What a [`GridSlot::update`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refresh {
    /// The snapshot of the last frame was handed out again.
    Reused,
    /// Only the cursor changed: the rows were copied, none was converted.
    CursorOnly,
    /// The snapshot was built; this many rows were converted or filled with placeholders.
    Built(usize),
}

/// One terminal region on screen: its snapshot and the painter's shaping cache.
pub(super) struct GridSlot {
    /// Element id, accessibility id and debug selector of the region.
    pub id: SharedString,
    key: Option<SnapshotKey>,
    snapshot: Option<Arc<GridSnapshot>>,
    /// The shaping cache of the region (one per region, as the painter asks).
    pub cache: GridCache,
    /// Rows of the snapshot that are placeholders.
    pub missing: usize,
    /// Bytes the snapshot holds.
    pub bytes: usize,
}

impl GridSlot {
    pub(super) fn new(id: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            key: None,
            snapshot: None,
            cache: GridCache::new(),
            missing: 0,
            bytes: 0,
        }
    }

    /// The snapshot of `region`: its loaded rows converted, the others as placeholders of
    /// the same height. Reuses the last snapshot when nothing it was built from changed.
    ///
    /// `next_revision` is the view's counter of built snapshots: a snapshot's `revision`
    /// changes exactly when its rows do, which is what the painter caches the accessibility
    /// text by.
    pub(super) fn update(
        &mut self,
        region: &Region<'_>,
        next_revision: &mut u64,
    ) -> (Arc<GridSnapshot>, Refresh) {
        let Region { revision, epoch, loaded, cols, .. } = *region;
        let end = region.rows.end.min(region.rows.start.saturating_add(MAX_SNAPSHOT_ROWS));
        let rows = region.rows.start..end.max(region.rows.start);
        // In range: at most `MAX_SNAPSHOT_ROWS`.
        let len = (rows.end - rows.start) as usize;
        let cursor =
            region.cursor.and_then(|cursor| grid_cursor(cursor, rows.start, len, region.look));
        let key = SnapshotKey {
            revision,
            epoch,
            rows: rows.clone(),
            loaded: loaded_signature(loaded),
            cols,
        };

        if let (Some(snapshot), true) = (&self.snapshot, self.key.as_ref() == Some(&key)) {
            if snapshot.cursor == cursor {
                return (Arc::clone(snapshot), Refresh::Reused);
            }
            // The same rows under another cursor (it moved, blinked, or the focus changed):
            // the revision stands, so the accessibility text is not built again.
            let snapshot = Arc::new(GridSnapshot { cursor, ..GridSnapshot::clone(snapshot) });
            self.snapshot = Some(Arc::clone(&snapshot));
            return (snapshot, Refresh::CursorOnly);
        }

        let mut grid_rows: Vec<GridRow> = Vec::with_capacity(len);
        let mut bytes = len * size_of::<GridRow>();
        let mut missing = 0;
        let mut loaded = loaded.iter().peekable();
        for row in rows.clone() {
            // The caller hands over rows of this range; anything before `row` is skipped.
            while loaded.next_if(|(number, _)| *number < row).is_some() {}
            match loaded.next_if(|(number, _)| *number == row) {
                Some((_, data)) => {
                    let (grid_row, row_bytes) = grid_row(data, cols);
                    bytes += row_bytes;
                    grid_rows.push(grid_row);
                }
                None => {
                    missing += 1;
                    grid_rows.push(placeholder_row());
                }
            }
        }
        *next_revision = next_revision.wrapping_add(1);
        let snapshot =
            Arc::new(GridSnapshot { cols, rows: grid_rows, cursor, revision: *next_revision });
        self.key = Some(key);
        self.snapshot = Some(Arc::clone(&snapshot));
        self.missing = missing;
        self.bytes = bytes;
        (snapshot, Refresh::Built(len))
    }
}

/// The content of a block's chrome, derived from its metadata.
#[derive(Debug, Clone)]
pub(super) enum ChromeContent {
    /// A command header.
    Command {
        /// What the header draws and announces.
        content: Arc<HeaderContent>,
        /// Whether the content was derived for collapsed output.
        collapsed: bool,
        /// The row count it was derived for.
        total_rows: u64,
    },
    /// An error block.
    Error(Arc<ErrorContent>),
}

/// Everything kept for one block on screen.
pub(super) struct BlockCache {
    /// The block revision the contents below belong to.
    pub revision: u64,
    /// The layout epoch they belong to.
    pub epoch: u64,
    /// Header or error content; `None` until it is derived, and after the block changed.
    pub content: Option<ChromeContent>,
    /// The header height measured by the last layout of the header, in layout units.
    pub header: Option<u64>,
    /// The rows, or the head preview of a collapsed block.
    pub head: GridSlot,
    /// The tail preview of a collapsed block.
    pub tail: GridSlot,
    /// The frame that last used this entry.
    pub seen: u64,
}

impl BlockCache {
    pub(super) fn new(block: BlockId) -> Self {
        Self {
            revision: 0,
            epoch: 0,
            content: None,
            header: None,
            head: GridSlot::new(rows_id(block)),
            tail: GridSlot::new(tail_rows_id(block)),
            seen: 0,
        }
    }

    /// Brings the entry to `revision` and `epoch`: what was derived for another revision or
    /// measured for another layout is dropped.
    pub(super) fn bring_to(&mut self, revision: u64, epoch: u64) {
        if self.revision != revision {
            self.content = None;
        }
        if self.revision != revision || self.epoch != epoch {
            self.header = None;
            self.revision = revision;
            self.epoch = epoch;
        }
    }

    /// Bytes the entry's snapshots hold.
    pub(super) fn bytes(&self) -> usize {
        self.head.bytes + self.tail.bytes
    }
}

#[cfg(test)]
mod tests {
    use console_render::document::CursorShapeData;

    use super::*;
    use crate::terminal::CursorShape;

    const LOOK: CursorLook = CursorLook { focused: true, blink_on: true };

    fn row(text: &str) -> RowData {
        RowData { text: text.to_owned(), runs: Vec::new(), soft_wrapped: false }
    }

    fn region<'a>(revision: u64, rows: Range<u64>, loaded: &'a [(u64, &'a RowData)]) -> Region<'a> {
        Region { revision, epoch: 0, rows, loaded, cursor: None, look: LOOK, cols: 80 }
    }

    fn texts(snapshot: &GridSnapshot) -> Vec<&str> {
        snapshot.rows.iter().map(|row| row.text.as_str()).collect()
    }

    #[test]
    fn rows_that_are_not_loaded_are_placeholders_of_the_same_count() {
        let (a, c) = (row("a"), row("c"));
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        let (snapshot, refresh) =
            slot.update(&region(1, 10..14, &[(10, &a), (12, &c)]), &mut revision);
        assert_eq!(refresh, Refresh::Built(4));
        assert_eq!(texts(&snapshot), ["a", "⋯", "c", "⋯"]);
        assert_eq!((slot.missing, snapshot.cols, snapshot.revision), (2, 80, 1));
        assert!(slot.bytes > 0);
    }

    #[test]
    fn an_unchanged_region_reuses_its_snapshot() {
        let a = row("a");
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        let (first, _) = slot.update(&region(1, 0..2, &[(0, &a)]), &mut revision);
        let (second, refresh) = slot.update(&region(1, 0..2, &[(0, &a)]), &mut revision);
        assert_eq!(refresh, Refresh::Reused);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(revision, 1, "no new snapshot revision");
    }

    #[test]
    fn every_input_of_a_snapshot_invalidates_it() {
        let (a, b) = (row("a"), row("b"));
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        slot.update(&region(1, 0..2, &[(0, &a)]), &mut revision);
        let mut built = |slot: &mut GridSlot, region: Region<'_>| {
            let before = revision;
            let (_, refresh) = slot.update(&region, &mut revision);
            assert!(matches!(refresh, Refresh::Built(_)), "{refresh:?} for {region:?}");
            assert_eq!(revision, before + 1, "a new snapshot has a new revision");
        };
        // A row arrived.
        built(&mut slot, region(1, 0..2, &[(0, &a), (1, &b)]));
        // The same number of rows, but other rows.
        built(&mut slot, region(1, 0..2, &[(0, &a)]));
        built(&mut slot, region(1, 0..2, &[(1, &b)]));
        // Another block revision, layout, range, width.
        built(&mut slot, region(2, 0..2, &[(1, &b)]));
        built(&mut slot, Region { epoch: 1, ..region(2, 0..2, &[(1, &b)]) });
        built(&mut slot, Region { epoch: 1, ..region(2, 1..3, &[(1, &b)]) });
        built(&mut slot, Region { epoch: 1, cols: 40, ..region(2, 1..3, &[(1, &b)]) });
    }

    #[test]
    fn a_cursor_change_copies_the_rows_and_keeps_the_revision() {
        let a = row("a");
        let cursor = CursorData { col: 0, row: 0, shape: CursorShapeData::Block, visible: true };
        let loaded = [(0, &a)];
        let with = |look| Region { cursor: Some(cursor), look, ..region(1, 0..1, &loaded) };
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        let (on, _) = slot.update(&with(LOOK), &mut revision);
        assert_eq!(on.cursor.map(|c| (c.shape, c.visible)), Some((CursorShape::Block, true)));

        let off = CursorLook { focused: true, blink_on: false };
        let (blinked, refresh) = slot.update(&with(off), &mut revision);
        assert_eq!(refresh, Refresh::CursorOnly);
        assert_eq!(blinked.cursor.map(|c| c.visible), Some(false));
        assert_eq!((blinked.revision, &blinked.rows), (on.revision, &on.rows));
        assert_eq!(revision, 1);

        // And the next frame with the same cursor reuses that copy.
        let (again, refresh) = slot.update(&with(off), &mut revision);
        assert_eq!(refresh, Refresh::Reused);
        assert!(Arc::ptr_eq(&again, &blinked));
    }

    #[test]
    fn a_snapshot_never_holds_more_rows_than_the_bound() {
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        let (snapshot, refresh) = slot.update(&region(1, 5..u64::MAX, &[]), &mut revision);
        assert_eq!(refresh, Refresh::Built(MAX_SNAPSHOT_ROWS as usize));
        assert_eq!(snapshot.rows.len() as u64, MAX_SNAPSHOT_ROWS);
        assert_eq!(slot.missing as u64, MAX_SNAPSHOT_ROWS);
        // A range that runs backwards is empty.
        let backwards = Range { start: 9, end: 3 };
        let (snapshot, _) = slot.update(&region(1, backwards, &[]), &mut revision);
        assert!(snapshot.rows.is_empty());
    }

    #[test]
    fn rows_outside_the_range_are_ignored() {
        // The caller hands over rows of the range only; a row before or after it must not
        // shift the others.
        let (a, b, c) = (row("a"), row("b"), row("c"));
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        let loaded = [(3, &a), (5, &b), (9, &c)];
        let (snapshot, _) = slot.update(&region(1, 5..7, &loaded), &mut revision);
        assert_eq!(texts(&snapshot), ["b", "⋯"]);
    }

    #[test]
    fn a_new_revision_drops_content_and_a_new_layout_drops_the_measurement() {
        let mut cache = BlockCache::new(BlockId::new());
        cache.bring_to(3, 1);
        cache.header = Some(40);
        cache.content = Some(ChromeContent::Error(Arc::new(crate::blocks::error_content("k", ""))));

        cache.bring_to(3, 1);
        assert!(cache.header.is_some() && cache.content.is_some(), "nothing changed");

        cache.bring_to(3, 2);
        assert!(cache.header.is_none(), "measured for another width");
        assert!(cache.content.is_some(), "the content does not depend on the width");

        cache.header = Some(40);
        cache.bring_to(4, 2);
        assert!(cache.header.is_none() && cache.content.is_none());
    }
}
