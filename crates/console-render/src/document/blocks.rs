//! The block table: metadata of every block of the document, by id.
//!
//! It is the one structure of the view (besides the height index) whose size is the number
//! of blocks, so every access goes through this type and is counted: a per-frame pass over
//! the history shows up in [`BlockTable::visits`] whether or not it allocates (spec §14.3
//! Spike B "no full-history pass per frame").
//!
//! The table also keeps the blocks' strings within a budget
//! ([`ViewLimits::block_string_bytes`](super::ViewLimits::block_string_bytes)): a block that
//! would take the total past it is stored without its command text and working directory.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use console_domain::{BlockId, Trust};

use super::types::BlockView;

/// One block: the daemon's metadata plus what only this view knows.
#[derive(Debug)]
pub(super) struct BlockState {
    pub view: BlockView,
    /// The user expanded the block: it is never auto-collapsed (spec §4.6).
    pub expanded: bool,
    /// What the UI's layout of this block added to its rows when it was last measured
    /// (header, padding): `measured height − rows × row height`. Estimates of later
    /// revisions include it, so a block that grows does not jump when it is laid out again.
    pub chrome: u64,
}

/// Makes `view` fit a strings budget of which `used` bytes are taken: when it does not fit,
/// its command text and working directory are dropped and flagged. Returns the bytes the
/// view holds afterwards.
pub(super) fn fit(view: &mut BlockView, used: usize, budget: usize) -> usize {
    let bytes = view.heap_bytes();
    if used.saturating_add(bytes) <= budget {
        return bytes;
    }
    if let Some(meta) = view.command.as_deref_mut() {
        view.truncated.command |= meta.command.take().is_some();
        view.truncated.cwd |= meta.cwd.take().is_some();
    }
    view.heap_bytes()
}

/// Every block of the document, by id. Document order lives in the height index.
#[derive(Debug)]
pub(super) struct BlockTable {
    map: HashMap<BlockId, BlockState>,
    /// Sum of `BlockView::heap_bytes` over the table.
    heap_bytes: usize,
    /// The strings budget.
    budget: usize,
    /// Number of blocks looked at; see [`Self::visits`].
    visits: AtomicU64,
}

impl BlockTable {
    pub(super) fn new(string_budget: usize) -> Self {
        Self {
            map: HashMap::new(),
            heap_bytes: 0,
            budget: string_budget,
            visits: AtomicU64::new(0),
        }
    }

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

    /// Bytes the blocks' strings and command metadata hold.
    pub(super) fn string_bytes(&self) -> usize {
        self.heap_bytes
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
    /// cursor, expansion, chrome). Metadata is replaced with [`Self::set_view`].
    pub(super) fn get_mut(&mut self, id: BlockId) -> Option<&mut BlockState> {
        self.visit();
        self.map.get_mut(&id)
    }

    /// Replaces a block's metadata, within the strings budget. Returns false when the block
    /// is not in the table.
    pub(super) fn set_view(&mut self, mut view: BlockView) -> bool {
        self.visit();
        let Some(state) = self.map.get_mut(&view.id) else { return false };
        let others = self.heap_bytes - state.view.heap_bytes();
        self.heap_bytes = others + fit(&mut view, others, self.budget);
        state.view = view;
        true
    }

    /// Adds a block, within the strings budget. An existing block of the same id is
    /// replaced.
    pub(super) fn insert(&mut self, mut state: BlockState) {
        self.visit();
        if let Some(old) = self.map.remove(&state.view.id) {
            self.heap_bytes -= old.view.heap_bytes();
        }
        self.heap_bytes += fit(&mut state.view, self.heap_bytes, self.budget);
        self.map.insert(state.view.id, state);
    }

    pub(super) fn remove(&mut self, id: BlockId) -> Option<BlockState> {
        self.visit();
        let state = self.map.remove(&id)?;
        self.heap_bytes -= state.view.heap_bytes();
        Some(state)
    }

    /// Labels every `Verified` block `Unverified` (contract C-1.3) and tells `withdrawn` each
    /// block whose label that changed. The one pass over the whole table outside tests: it
    /// counts every block as a visit, so it can never hide in a frame. Trust takes no heap,
    /// so the byte count stands.
    pub(super) fn withdraw_verified(&mut self, mut withdrawn: impl FnMut(BlockId)) {
        let visited = self.map.len() as u64;
        self.visits.store(self.visits.load(Ordering::Relaxed) + visited, Ordering::Relaxed);
        for state in self.map.values_mut() {
            if state.view.trust == Trust::Verified {
                state.view.trust = Trust::Unverified;
                withdrawn(state.view.id);
            }
        }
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
}
