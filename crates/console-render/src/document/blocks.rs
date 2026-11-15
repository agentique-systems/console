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
//!
//! And it knows, in O(1), whether the row count of every closed block is for one width
//! ([`BlockTable::counted_for`]): what a subscribe request says in `layout_cols` (contract
//! C-1.4).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use console_domain::{BlockId, Trust};

use super::types::BlockView;

/// One block: the daemon's metadata plus what only this view knows.
#[derive(Debug)]
pub(super) struct BlockState {
    pub view: BlockView,
    /// The block's fallback text (contract C-1.5, spec §8.2), bounded and sanitised by
    /// `wire::fallback_text`. It is part of the blocks' strings budget: replace it with
    /// [`BlockTable::set_view`] only.
    pub fallback: Option<Box<str>>,
    /// The user's choice of how the block is shown (spec §4.6): `Some(true)` collapsed,
    /// `Some(false)` expanded, `None` the automatic rule.
    pub collapse: Option<bool>,
    /// The height of everything of this block that is not a row (header, padding). While
    /// `chrome_measured` it is what the UI's layout added to the rows when it last measured
    /// the block: `measured height − rows × row height`. Estimates of later revisions
    /// include it, so a block that grows does not jump when it is laid out again. Before
    /// the first measurement it is the view's default chrome for the block.
    pub chrome: u64,
    /// `chrome` comes from a measurement, not from the default estimate.
    pub chrome_measured: bool,
    /// The width in columns `view.row_count` is for; 0 when it is unknown or the PTY's. Only
    /// the table changes it: it keeps count of the closed blocks per width.
    counted: u32,
}

impl BlockState {
    /// A block the user has not touched and the UI has not measured, whose row count is for
    /// a width of `counted` columns (0: unknown, or the PTY's).
    pub(super) fn new(view: BlockView, counted: u32) -> Self {
        Self { view, fallback: None, collapse: None, chrome: 0, chrome_measured: false, counted }
    }

    /// The width in columns the block's row count is for; 0 when unknown or the PTY's.
    pub(super) fn counted(&self) -> u32 {
        self.counted
    }

    /// Heap bytes the block's strings hold: its metadata's and its fallback text.
    pub(super) fn heap_bytes(&self) -> usize {
        self.view.heap_bytes() + self.fallback.as_deref().map_or(0, str::len)
    }
}

/// Makes `view` and its fallback text fit a strings budget of which `used` bytes are taken:
/// when they do not fit, the command text, the working directory, and the fallback text are
/// dropped and flagged. Returns the bytes the two hold afterwards.
pub(super) fn fit(
    view: &mut BlockView,
    fallback: &mut Option<Box<str>>,
    used: usize,
    budget: usize,
) -> usize {
    let bytes = view.heap_bytes() + fallback.as_deref().map_or(0, str::len);
    if used.saturating_add(bytes) <= budget {
        return bytes;
    }
    if let Some(meta) = view.command.as_deref_mut() {
        view.truncated.command |= meta.command.take().is_some();
        view.truncated.cwd |= meta.cwd.take().is_some();
    }
    view.truncated.fallback_text |= fallback.take().is_some();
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
    /// Number of closed blocks.
    closed: usize,
    /// Number of closed blocks per width their row count is for (`BlockState::counted`).
    /// No entry is zero, so there are at most as many entries as closed blocks; one or two
    /// unless the daemon is half-way through telling the view the counts for a new width.
    widths: HashMap<u32, usize>,
    /// Number of blocks looked at; see [`Self::visits`].
    visits: AtomicU64,
}

impl BlockTable {
    pub(super) fn new(string_budget: usize) -> Self {
        Self {
            map: HashMap::new(),
            heap_bytes: 0,
            budget: string_budget,
            closed: 0,
            widths: HashMap::new(),
            visits: AtomicU64::new(0),
        }
    }

    fn visit(&self) {
        // A plain load and store: the counter is a diagnostic used from one thread.
        self.visits.store(self.visits.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    /// Takes a block's share out of the per-width counts.
    fn uncount(&mut self, closed: bool, counted: u32) {
        if !closed {
            return;
        }
        self.closed = self.closed.saturating_sub(1);
        if let Some(blocks) = self.widths.get_mut(&counted) {
            *blocks = blocks.saturating_sub(1);
            if *blocks == 0 {
                self.widths.remove(&counted);
            }
        }
    }

    /// Adds a block's share to the per-width counts.
    fn count(&mut self, closed: bool, counted: u32) {
        if closed {
            self.closed += 1;
            *self.widths.entry(counted).or_insert(0) += 1;
        }
    }

    /// True when the table holds closed blocks and the row count of every one of them is
    /// for a width of `cols` columns. O(1).
    pub(super) fn counted_for(&self, cols: u32) -> bool {
        self.closed > 0 && self.widths.get(&cols) == Some(&self.closed)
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

    /// Mutable access for changes that leave the block's strings (its fallback text
    /// included) and its lifecycle alone (revision, counts, cursor, the user's collapse
    /// choice, chrome). Metadata is replaced
    /// with [`Self::set_view`]: the lifecycle is part of the per-width counts.
    pub(super) fn get_mut(&mut self, id: BlockId) -> Option<&mut BlockState> {
        self.visit();
        self.map.get_mut(&id)
    }

    /// Replaces a block's metadata and fallback text, within the strings budget; its row
    /// count is for a width of `counted` columns. Returns false when the block is not in the
    /// table.
    pub(super) fn set_view(
        &mut self,
        mut view: BlockView,
        mut fallback: Option<Box<str>>,
        counted: u32,
    ) -> bool {
        self.visit();
        let Some(state) = self.map.get_mut(&view.id) else { return false };
        let others = self.heap_bytes - state.heap_bytes();
        self.heap_bytes = others + fit(&mut view, &mut fallback, others, self.budget);
        let before = (state.view.lifecycle.is_closed(), state.counted);
        let after = (view.lifecycle.is_closed(), counted);
        state.view = view;
        state.fallback = fallback;
        state.counted = counted;
        self.uncount(before.0, before.1);
        self.count(after.0, after.1);
        true
    }

    /// Records that a block's row count is for a width of `counted` columns.
    pub(super) fn set_counted(&mut self, id: BlockId, counted: u32) {
        self.visit();
        let Some(state) = self.map.get_mut(&id) else { return };
        let (closed, before) = (state.view.lifecycle.is_closed(), state.counted);
        if before != counted {
            state.counted = counted;
            self.uncount(closed, before);
            self.count(closed, counted);
        }
    }

    /// Adds a block, within the strings budget. An existing block of the same id is
    /// replaced.
    pub(super) fn insert(&mut self, mut state: BlockState) {
        self.visit();
        if let Some(old) = self.map.remove(&state.view.id) {
            self.heap_bytes -= old.heap_bytes();
            self.uncount(old.view.lifecycle.is_closed(), old.counted);
        }
        self.heap_bytes += fit(&mut state.view, &mut state.fallback, self.heap_bytes, self.budget);
        self.count(state.view.lifecycle.is_closed(), state.counted);
        self.map.insert(state.view.id, state);
    }

    pub(super) fn remove(&mut self, id: BlockId) -> Option<BlockState> {
        self.visit();
        let state = self.map.remove(&id)?;
        self.heap_bytes -= state.heap_bytes();
        self.uncount(state.view.lifecycle.is_closed(), state.counted);
        Some(state)
    }

    /// Labels every `Verified` block `Unverified` (contract C-1.3). A pass over the whole
    /// table: it counts every block as a visit, so it can never hide in a frame. Trust takes
    /// no heap, so the byte count stands.
    pub(super) fn withdraw_verified(&mut self) {
        self.for_each_mut(|state| {
            if state.view.trust == Trust::Verified {
                state.view.trust = Trust::Unverified;
            }
        });
    }

    /// Calls `each` for every block, in no particular order. A pass over the whole table:
    /// it counts every block as a visit, so it can never hide in a frame. `each` must leave
    /// the block's strings and lifecycle alone.
    pub(super) fn for_each_mut(&mut self, mut each: impl FnMut(&mut BlockState)) {
        let visited = self.map.len() as u64;
        self.visits.store(self.visits.load(Ordering::Relaxed) + visited, Ordering::Relaxed);
        for state in self.map.values_mut() {
            each(state);
        }
    }

    /// Empties the table and returns what it held, for a snapshot to pick over.
    pub(super) fn take(&mut self) -> HashMap<BlockId, BlockState> {
        self.heap_bytes = 0;
        self.closed = 0;
        self.widths.clear();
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
        self.map.values().map(BlockState::heap_bytes).sum()
    }

    /// Checks the per-width counts against the blocks; for tests.
    #[cfg(test)]
    pub(super) fn validate_widths(&self) -> Result<(), String> {
        let mut widths: HashMap<u32, usize> = HashMap::new();
        for state in self.map.values().filter(|state| state.view.lifecycle.is_closed()) {
            *widths.entry(state.counted).or_insert(0) += 1;
        }
        let closed: usize = widths.values().sum();
        if closed != self.closed || widths != self.widths {
            return Err(format!(
                "{closed} closed blocks counted as {widths:?}, held as {} in {:?}",
                self.closed, self.widths
            ));
        }
        Ok(())
    }
}
