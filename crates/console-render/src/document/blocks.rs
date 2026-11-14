//! The block table: metadata of every block of the document, by id.
//!
//! It is the one structure of the view (besides the height index) whose size is the number
//! of blocks, so every access goes through this type and is counted: a per-frame pass over
//! the history shows up in [`BlockTable::visits`] whether or not it allocates (spec §14.3
//! Spike B "no full-history pass per frame").

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use console_domain::BlockId;

use super::types::BlockView;

/// One block: the daemon's metadata plus what only this view knows.
#[derive(Debug)]
pub(super) struct BlockState {
    pub view: BlockView,
    /// The user expanded the block: it is never auto-collapsed (spec §4.6).
    pub expanded: bool,
}

/// Every block of the document, by id. Document order lives in the height index.
#[derive(Debug, Default)]
pub(super) struct BlockTable {
    map: HashMap<BlockId, BlockState>,
    /// Sum of `BlockView::heap_bytes` over the table.
    heap_bytes: usize,
    /// Number of blocks looked at; see [`Self::visits`].
    visits: AtomicU64,
}

impl BlockTable {
    fn visit(&self) {
        // A plain load and store: the counter is a diagnostic used from one thread.
        self.visits.store(self.visits.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    /// Number of blocks.
    pub(super) fn len(&self) -> usize {
        self.map.len()
    }

    /// Number of blocks looked at since the table was created or the counter was reset. An
    /// iteration counts every block it yields.
    pub(super) fn visits(&self) -> u64 {
        self.visits.load(Ordering::Relaxed)
    }

    pub(super) fn reset_visits(&self) {
        self.visits.store(0, Ordering::Relaxed);
    }

    /// Bytes the table holds: a fixed part per block plus the blocks' strings.
    pub(super) fn bytes(&self) -> usize {
        self.map.len() * size_of::<(BlockId, BlockState)>() + self.heap_bytes
    }

    pub(super) fn contains(&self, id: BlockId) -> bool {
        self.visit();
        self.map.contains_key(&id)
    }

    pub(super) fn get(&self, id: BlockId) -> Option<&BlockState> {
        self.visit();
        self.map.get(&id)
    }

    /// Mutable access for changes that leave the block's strings alone (revision, counts,
    /// cursor, expansion). Metadata is replaced with [`Self::set_view`].
    pub(super) fn get_mut(&mut self, id: BlockId) -> Option<&mut BlockState> {
        self.visit();
        self.map.get_mut(&id)
    }

    /// Replaces a block's metadata. Returns false when the block is not in the table.
    pub(super) fn set_view(&mut self, view: BlockView) -> bool {
        self.visit();
        let Some(state) = self.map.get_mut(&view.id) else { return false };
        self.heap_bytes = self.heap_bytes - state.view.heap_bytes() + view.heap_bytes();
        state.view = view;
        true
    }

    /// Adds a block. An existing block of the same id is replaced.
    pub(super) fn insert(&mut self, state: BlockState) {
        self.visit();
        self.heap_bytes += state.view.heap_bytes();
        if let Some(old) = self.map.insert(state.view.id, state) {
            self.heap_bytes -= old.view.heap_bytes();
        }
    }

    pub(super) fn remove(&mut self, id: BlockId) -> Option<BlockState> {
        self.visit();
        let state = self.map.remove(&id)?;
        self.heap_bytes -= state.view.heap_bytes();
        Some(state)
    }

    /// Empties the table and returns what it held, for a snapshot to pick over.
    pub(super) fn take(&mut self) -> HashMap<BlockId, BlockState> {
        self.heap_bytes = 0;
        std::mem::take(&mut self.map)
    }

    pub(super) fn reserve(&mut self, additional: usize) {
        self.map.reserve(additional);
    }

    /// Every block, in no particular order. Counts each one as a visit.
    #[cfg(test)]
    pub(super) fn iter(&self) -> impl Iterator<Item = &BlockState> {
        self.map.values().inspect(|_| self.visit())
    }

    /// The byte count recomputed from the blocks; for tests.
    #[cfg(test)]
    pub(super) fn recount(&self) -> usize {
        self.map.values().map(|state| state.view.heap_bytes()).sum()
    }

    /// The byte count the table maintains; for tests.
    #[cfg(test)]
    pub(super) fn heap_bytes(&self) -> usize {
        self.heap_bytes
    }
}
