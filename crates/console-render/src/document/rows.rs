//! The bounded row cache (spec §5.6 "the GUI never needs a whole history in memory").
//!
//! Rows are kept in **chunks** of a fixed number of rows per block. A chunk is the unit of
//! fetching and of eviction. Every chunk carries the number of the last frame in which one
//! of its rows was wanted or written, and how far it was from the viewport then. When the
//! cache is over its byte budget, chunks go in this order: the one used longest ago first,
//! and among chunks used in the same frame the one farthest from the viewport first.
//!
//! The chunks the current frame shows are **pinned**: they are never evicted, whatever the
//! budget, because a frame that evicted its own rows would ask for them again at once. The
//! budget therefore bounds everything that is not on screen; the cache as a whole exceeds it
//! only when the rows on screen alone do.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use console_domain::BlockId;

use super::types::RowData;

/// Largest chunk size. A chunk's slot table is allocated up to the highest row written in
/// it, so this bounds what a single stray row can make the cache allocate (3.5 MiB).
pub(super) const MAX_CHUNK_ROWS: u32 = 65_536;

/// Bytes charged for a chunk besides its slots and rows: the chunk itself and its entries in
/// the per-block map and the eviction order.
const CHUNK_OVERHEAD: usize = size_of::<Chunk>() + 2 * size_of::<OrderKey>();

/// Position of a chunk in the eviction order: frame of last use, closeness to the viewport
/// (`u64::MAX - distance`, so that the farthest sorts first), block, chunk.
type OrderKey = (u64, u64, BlockId, u64);

/// Rows `[chunk × chunk_rows, (chunk + 1) × chunk_rows)` of one block; slot `i` is row
/// `chunk × chunk_rows + i`. The slot table is only as long as the highest row written.
#[derive(Debug, Default)]
struct Chunk {
    rows: Vec<Option<RowData>>,
    /// Bytes charged for this chunk.
    bytes: usize,
    /// The last frame in which a row of this chunk was wanted or written.
    stamp: u64,
    /// Distance from the viewport at that time; 0 = on screen.
    far: u64,
}

impl Chunk {
    fn cost(&self) -> usize {
        CHUNK_OVERHEAD
            + self.rows.capacity() * size_of::<Option<RowData>>()
            + self.rows.iter().flatten().map(RowData::heap_bytes).sum::<usize>()
    }

    fn is_loaded(&self, slot: usize) -> bool {
        self.rows.get(slot).is_some_and(Option::is_some)
    }

    fn key(&self, block: BlockId, index: u64) -> OrderKey {
        (self.stamp, u64::MAX - self.far, block, index)
    }
}

/// Rows of the blocks near the viewport, within a byte budget.
#[derive(Debug)]
pub(super) struct RowCache {
    chunk_rows: u64,
    budget: usize,
    bytes: usize,
    blocks: HashMap<BlockId, BTreeMap<u64, Chunk>>,
    /// Every chunk; the first element is the next to evict.
    order: BTreeSet<OrderKey>,
    /// The chunks the current frame wants, loaded or not: never evicted.
    pinned: HashSet<(BlockId, u64)>,
    evicted: u64,
}

impl RowCache {
    pub(super) fn new(chunk_rows: u32, budget: usize) -> Self {
        Self {
            chunk_rows: u64::from(chunk_rows.clamp(1, MAX_CHUNK_ROWS)),
            budget,
            bytes: 0,
            blocks: HashMap::new(),
            order: BTreeSet::new(),
            pinned: HashSet::new(),
            evicted: 0,
        }
    }

    /// Rows per chunk.
    pub(super) fn chunk_rows(&self) -> u64 {
        self.chunk_rows
    }

    /// Bytes currently charged.
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Bytes charged for the chunks the current frame wants.
    pub(super) fn pinned_bytes(&self) -> usize {
        self.pinned
            .iter()
            .filter_map(|(block, index)| self.blocks.get(block)?.get(index))
            .map(|chunk| chunk.bytes)
            .sum()
    }

    /// True when the current frame wants rows of `chunk` of `block`.
    pub(super) fn is_pinned(&self, block: BlockId, chunk: u64) -> bool {
        self.pinned.contains(&(block, chunk))
    }

    /// Chunks evicted so far.
    pub(super) fn evicted(&self) -> u64 {
        self.evicted
    }

    /// The blocks that have at least one chunk.
    pub(super) fn block_ids(&self) -> impl Iterator<Item = BlockId> + '_ {
        self.blocks.keys().copied()
    }

    /// The slot of `row` in its chunk.
    fn slot(&self, row: u64) -> usize {
        // Below `chunk_rows`, which is at most `MAX_CHUNK_ROWS`.
        (row % self.chunk_rows) as usize
    }

    /// First row of `chunk`, saturating.
    fn chunk_start(&self, chunk: u64) -> u64 {
        chunk.saturating_mul(self.chunk_rows)
    }

    /// The rows of `chunk`.
    pub(super) fn chunk_range(&self, chunk: u64) -> Range<u64> {
        let start = self.chunk_start(chunk);
        start..start.saturating_add(self.chunk_rows)
    }

    /// One row, when it is in memory.
    pub(super) fn get(&self, block: BlockId, row: u64) -> Option<&RowData> {
        let chunk = self.blocks.get(&block)?.get(&(row / self.chunk_rows))?;
        chunk.rows.get(self.slot(row))?.as_ref()
    }

    /// Appends the rows of `range` that are in memory to `out`, ascending.
    pub(super) fn collect<'a>(
        &'a self,
        block: BlockId,
        range: Range<u64>,
        out: &mut Vec<(u64, &'a RowData)>,
    ) {
        if range.is_empty() {
            return;
        }
        let Some(chunks) = self.blocks.get(&block) else { return };
        let last = (range.end - 1) / self.chunk_rows;
        for (&index, chunk) in chunks.range(range.start / self.chunk_rows..=last) {
            let start = self.chunk_start(index);
            let from = self.slot(range.start.max(start));
            for (slot, row) in chunk.rows.iter().enumerate().skip(from) {
                let number = start.saturating_add(slot as u64);
                if number >= range.end {
                    break;
                }
                if let Some(row) = row {
                    out.push((number, row));
                }
            }
        }
    }

    /// True when a row of `range` is not in memory.
    pub(super) fn has_missing(&self, block: BlockId, range: Range<u64>) -> bool {
        if range.is_empty() {
            return false;
        }
        let Some(chunks) = self.blocks.get(&block) else { return true };
        let last = (range.end - 1) / self.chunk_rows;
        (range.start / self.chunk_rows..=last).any(|index| {
            let Some(chunk) = chunks.get(&index) else { return true };
            let rows = self.chunk_range(index);
            let from = self.slot(range.start.max(rows.start));
            let count = range.end.min(rows.end) - range.start.max(rows.start);
            // `count` is at most the chunk size.
            (from..from + count as usize).any(|slot| !chunk.is_loaded(slot))
        })
    }

    /// The smallest row range covering every row of `chunk` inside `bounds` that is not in
    /// memory; `None` when all of them are.
    pub(super) fn missing_span(
        &self,
        block: BlockId,
        chunk: u64,
        bounds: &Range<u64>,
    ) -> Option<Range<u64>> {
        let rows = self.chunk_range(chunk);
        let (start, end) = (rows.start.max(bounds.start), rows.end.min(bounds.end));
        if start >= end {
            return None;
        }
        let Some(held) = self.blocks.get(&block).and_then(|chunks| chunks.get(&chunk)) else {
            return Some(start..end);
        };
        let missing = |row: &u64| !held.is_loaded(self.slot(*row));
        let first = (start..end).find(missing)?;
        let last = (first..end).rev().find(missing)?;
        Some(first..last + 1)
    }

    /// Stores `rows` as rows `first_row..` of `block`, replacing what was there, and marks
    /// their chunks as used in frame `stamp` at distance `far(chunk)` from the viewport
    /// (pinned chunks are at distance 0). Does not evict: call [`Self::enforce`].
    pub(super) fn insert(
        &mut self,
        block: BlockId,
        first_row: u64,
        rows: Vec<RowData>,
        stamp: u64,
        far: &dyn Fn(u64) -> u64,
    ) {
        if rows.is_empty() {
            return;
        }
        let per_chunk = self.chunk_rows;
        let chunks = self.blocks.entry(block).or_default();
        let mut number = first_row;
        let mut rows = rows.into_iter().peekable();
        while rows.peek().is_some() {
            let index = number / per_chunk;
            // Both below `per_chunk`, which is at most `MAX_CHUNK_ROWS`.
            let slot = (number % per_chunk) as usize;
            let room = per_chunk as usize - slot;
            let chunk = match chunks.entry(index) {
                Entry::Occupied(held) => {
                    let chunk = held.into_mut();
                    self.order.remove(&chunk.key(block, index));
                    self.bytes -= chunk.bytes;
                    chunk
                }
                Entry::Vacant(free) => free.insert(Chunk::default()),
            };
            let mut next = slot;
            for row in rows.by_ref().take(room) {
                if chunk.rows.len() <= next {
                    chunk.rows.reserve_exact(next + 1 - chunk.rows.len());
                    chunk.rows.resize_with(next + 1, || None);
                }
                chunk.rows[next] = Some(row);
                next += 1;
            }
            chunk.stamp = stamp;
            chunk.far = if self.pinned.contains(&(block, index)) { 0 } else { far(index) };
            chunk.bytes = chunk.cost();
            self.bytes += chunk.bytes;
            self.order.insert(chunk.key(block, index));
            number = number.saturating_add((next - slot) as u64);
            if number == u64::MAX {
                break;
            }
        }
    }

    /// A new frame begins: nothing is pinned until the frame says what it wants.
    pub(super) fn begin_frame(&mut self) {
        self.pinned.clear();
    }

    /// The frame `stamp` shows rows `range` of `block`: pins their chunks, loaded or not,
    /// and marks the loaded ones as used now, on screen.
    pub(super) fn want(&mut self, block: BlockId, range: Range<u64>, stamp: u64) {
        if range.is_empty() {
            return;
        }
        let (first, last) = (range.start / self.chunk_rows, (range.end - 1) / self.chunk_rows);
        self.pinned.extend((first..=last).map(|index| (block, index)));
        let Some(chunks) = self.blocks.get_mut(&block) else { return };
        for (&index, chunk) in chunks.range_mut(first..=last) {
            if chunk.stamp != stamp || chunk.far != 0 {
                self.order.remove(&chunk.key(block, index));
                chunk.stamp = stamp;
                chunk.far = 0;
                self.order.insert(chunk.key(block, index));
            }
        }
    }

    /// Drops the rows of `block` at and after `row_count`.
    pub(super) fn truncate(&mut self, block: BlockId, row_count: u64) {
        let Some(chunks) = self.blocks.get_mut(&block) else { return };
        let boundary = row_count / self.chunk_rows;
        let keep = (row_count % self.chunk_rows) as usize;
        // Chunks wholly at or after the new end. A partly kept chunk stays in the map.
        let dead = chunks.split_off(&if keep == 0 { boundary } else { boundary + 1 });
        for (index, chunk) in dead {
            self.order.remove(&chunk.key(block, index));
            self.bytes -= chunk.bytes;
        }
        if keep > 0
            && let Some(chunk) = chunks.get_mut(&boundary)
            && chunk.rows.len() > keep
        {
            chunk.rows.truncate(keep);
            self.bytes -= chunk.bytes;
            chunk.bytes = chunk.cost();
            self.bytes += chunk.bytes;
        }
        if chunks.is_empty() {
            self.blocks.remove(&block);
        }
    }

    /// Drops every row of `block`. Returns true when there was one.
    pub(super) fn drop_block(&mut self, block: BlockId) -> bool {
        let Some(chunks) = self.blocks.remove(&block) else { return false };
        for (index, chunk) in chunks {
            self.order.remove(&chunk.key(block, index));
            self.bytes -= chunk.bytes;
        }
        true
    }

    /// Drops every row. What the frame wants stays pinned.
    pub(super) fn clear(&mut self) {
        self.blocks.clear();
        self.order.clear();
        self.bytes = 0;
    }

    /// Evicts chunks, in eviction order and skipping the pinned ones, until the cache is
    /// within its budget or only pinned chunks are left.
    pub(super) fn enforce(&mut self) {
        if self.bytes <= self.budget {
            return;
        }
        // Pinned chunks met on the way; they go back into the order.
        let mut kept = Vec::new();
        while self.bytes > self.budget {
            let Some(key) = self.order.pop_first() else { break };
            let (_, _, block, index) = key;
            if self.pinned.contains(&(block, index)) {
                kept.push(key);
                continue;
            }
            let Some(chunks) = self.blocks.get_mut(&block) else { continue };
            if let Some(chunk) = chunks.remove(&index) {
                self.bytes -= chunk.bytes;
                self.evicted += 1;
            }
            if chunks.is_empty() {
                self.blocks.remove(&block);
            }
        }
        self.order.extend(kept);
    }

    /// Checks the cache's own bookkeeping and its bound; for tests.
    #[cfg(test)]
    pub(super) fn validate(&self) -> Result<(), String> {
        let mut bytes = 0usize;
        let mut count = 0usize;
        let mut unpinned = 0usize;
        for (block, chunks) in &self.blocks {
            if chunks.is_empty() {
                return Err(format!("block {block} has an empty chunk map"));
            }
            for (index, chunk) in chunks {
                if chunk.bytes != chunk.cost() {
                    return Err(format!("chunk {index} of {block}: stale byte count"));
                }
                if chunk.rows.len() as u64 > self.chunk_rows {
                    return Err(format!("chunk {index} of {block}: too many slots"));
                }
                if !self.order.contains(&chunk.key(*block, *index)) {
                    return Err(format!("chunk {index} of {block}: not in the eviction order"));
                }
                bytes += chunk.bytes;
                count += 1;
                unpinned += usize::from(!self.pinned.contains(&(*block, *index)));
            }
        }
        if bytes != self.bytes {
            return Err(format!("{} bytes charged, {bytes} held", self.bytes));
        }
        if count != self.order.len() {
            return Err(format!("{count} chunks, {} in the eviction order", self.order.len()));
        }
        if self.bytes > self.budget && unpinned > 0 {
            return Err(format!(
                "{} bytes held against a budget of {} with {unpinned} chunks that could go",
                self.bytes, self.budget
            ));
        }
        Ok(())
    }
}
