//! The height index (spec §5.6 "Height index (GUI)").
//!
//! A [`HeightIndex`] holds one entry per block of a document, in document order, and answers
//! in O(log n): "where does block X start?", "which block is at offset Y?", and "how tall is
//! everything?". The GUI needs nothing else to turn a scroll position into the handful of
//! blocks it must lay out, so no frame ever walks the whole history (spec §14.3 Spike B).
//!
//! # Structure (answers spec §20 question 3)
//!
//! The index is a **B+-tree-shaped sum tree stored in an arena**:
//!
//! - Entries live only in leaves, in document order. Internal nodes store, per child, a
//!   [`Summary`] of the child's subtree: block count, summed estimate inputs, summed height.
//!   Descending by summed height finds the block at an offset; descending by count finds the
//!   block at a position. The tree has no keys: order is positional.
//! - Nodes live in a `Vec` and refer to each other by index, each with a parent index, so the
//!   code needs no `unsafe`, no `Rc`, and no recursion on the hot paths.
//! - A hash map from [`BlockId`] to the leaf holding the block makes by-ID operations start
//!   at the leaf and walk *up*, summing the siblings to the left at each level.
//! - Nodes hold at most `fanout` items and at least `max(2, fanout / 4)` (the root is exempt).
//!   A node that overflows on an *append* keeps most of its items, so the dominant workload
//!   (blocks arriving at the end) leaves leaves about 78 % full rather than 50 %.
//!
//! # Estimates, measurements, and lazy invalidation
//!
//! Before a block is laid out its height is an estimate: `rows × row_height + chrome`, where
//! `rows` comes from the daemon ([`BlockEstimate`]). Once the GUI lays the block out it
//! records the real height with [`HeightIndex::set_measured`]. A measured height is valid
//! only for the `(block revision, layout key)` it was measured under (spec §5.6
//! "Invalidation is keyed by (block revision, width, font metrics)").
//!
//! Changing the layout key must not walk the tree. The index keeps an **epoch** counter that
//! [`HeightIndex::set_layout`] increments. Every measurement and every cached height sum is
//! stamped with the epoch it was written in; a stamp from an older epoch means "ignore this,
//! use the estimate". Because summaries also carry the summed `rows` and `chrome`, the
//! estimate of a whole subtree is `rows × row_height + chrome` in O(1), even after the row
//! height itself changed.
//!
//! # Saturation
//!
//! All sums saturate at `u64::MAX`. Saturating addition of non-negative numbers is
//! associative, so every sum the index reports equals `min(true sum, u64::MAX)` no matter in
//! which order the tree adds it up. Nothing panics or wraps on absurd inputs.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use console_domain::BlockId;

/// Default maximum number of items per tree node.
///
/// Chosen by measurement (see `benches/height_index.rs` and the M1-03 report): 32 keeps a
/// 1,000,000-block index 5 levels deep with nodes that fit in a few cache lines' worth of
/// sequential reads.
pub const DEFAULT_FANOUT: usize = 32;

/// Smallest fan-out the tree supports; smaller requests are raised to this.
const SMALLEST_FANOUT: usize = 4;

/// Index of a node in the arena.
type NodeId = usize;

/// "No node": the parent of the root.
const NIL: NodeId = usize::MAX;

/// Epoch stamp of an entry that has never been measured. Real epochs start at 1.
const UNMEASURED: u64 = 0;

/// Cache key for measured heights (spec §5.6): a height is valid only for this layout.
///
/// Two layouts with the same key MUST produce the same height for the same block revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayoutKey {
    /// Width of the pane's text area in terminal columns.
    pub width_cols: u32,
    /// Opaque identifier of the font metrics (family, size, scale factor, line height).
    pub metrics: u64,
}

/// What the daemon reports about a block before its content is fetched (spec §5.6, §6.5
/// "metadata deltas (heights, line counts, lifecycle)").
///
/// In the wire protocol (`session.proto`, contract C-1.0) these come from `BlockInfo`:
/// `line_count` is `BlockInfo.line_count`, and `wrapped_rows_hint` is `BlockInfo.row_count`
/// (rows at the subscriber's width). This crate does not depend on the protocol crate; the
/// subscription coordinator does the mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BlockEstimate {
    /// Number of logical lines in the block.
    pub line_count: u64,
    /// Number of rows after soft-wrapping at the pane's width, when the daemon knows it
    /// (it derives this from the per-line display widths, spec §5.6). Takes precedence over
    /// `line_count`.
    pub wrapped_rows_hint: Option<u64>,
    /// Height of everything that is not a text row (header, padding, separators), in layout
    /// units.
    pub chrome: u64,
}

impl BlockEstimate {
    /// The number of rows the estimate is based on: the wrapped-rows hint when present,
    /// otherwise the line count.
    #[must_use]
    pub fn rows(&self) -> u64 {
        self.wrapped_rows_hint.unwrap_or(self.line_count)
    }

    /// The estimated height for a row height: `rows × row_height + chrome`, saturating.
    #[must_use]
    pub fn height(&self, row_height: u64) -> u64 {
        self.rows().saturating_mul(row_height).saturating_add(self.chrome)
    }
}

/// The block found at a vertical offset ([`HeightIndex::block_at`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    /// Position of the block in the document (0 = first).
    pub index: usize,
    /// The block.
    pub id: BlockId,
    /// Distance from the block's top edge to the queried offset.
    pub offset_in_block: u64,
    /// Offset of the block's top edge from the top of the document.
    pub top: u64,
    /// Current height of the block (measured, or estimated).
    pub height: u64,
}

/// Position and height of one block ([`HeightIndex::get`], [`HeightIndex::info`],
/// [`HeightIndex::iter_from`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockInfo {
    /// Position of the block in the document (0 = first).
    pub index: usize,
    /// The block.
    pub id: BlockId,
    /// The block revision the index currently holds (spec §7.2 "revision keys").
    pub revision: u64,
    /// Offset of the block's top edge from the top of the document.
    pub top: u64,
    /// Current height of the block.
    pub height: u64,
    /// True when `height` was measured for the current revision and layout key; false when
    /// it is an estimate and the block still needs to be laid out.
    pub measured: bool,
}

/// An insert that cannot be applied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HeightIndexError {
    /// The block is already in the index. Use [`HeightIndex::update`] to change it.
    #[error("block {0} is already in the height index")]
    DuplicateBlock(BlockId),
    /// The insert position is past the end of the document.
    #[error("position {at} is past the end of the height index (length {len})")]
    OutOfBounds {
        /// The requested position.
        at: usize,
        /// The number of blocks in the index.
        len: usize,
    },
}

/// A broken structural invariant, reported by [`HeightIndex::validate`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("height index invariant violated: {0}")]
pub struct InvariantViolation(pub String);

/// Aggregate of a subtree, stored next to the child pointer in the parent.
#[derive(Debug, Clone, Copy, Default)]
struct Summary {
    /// Number of blocks.
    count: usize,
    /// Sum of the blocks' estimated rows.
    rows: u64,
    /// Sum of the blocks' chrome.
    chrome: u64,
    /// Sum of the blocks' current heights. Valid only while `epoch` is the index's epoch;
    /// otherwise no block below is measured and the sum is `rows × row_height + chrome`.
    height: u64,
    /// The epoch `height` was computed in.
    epoch: u64,
}

/// One block.
#[derive(Debug, Clone, Copy)]
struct Entry {
    id: BlockId,
    revision: u64,
    /// Rows used for the estimate.
    rows: u64,
    /// Chrome used for the estimate.
    chrome: u64,
    /// Measured height. Valid only while `measured_epoch` is the index's epoch.
    measured: u64,
    /// The epoch the measurement was recorded in, or [`UNMEASURED`].
    measured_epoch: u64,
}

/// A child pointer with the child's summary.
#[derive(Debug, Clone, Copy)]
struct Child {
    node: NodeId,
    sum: Summary,
}

#[derive(Debug)]
enum Body {
    Leaf(Vec<Entry>),
    Internal(Vec<Child>),
}

#[derive(Debug)]
struct Node {
    parent: NodeId,
    body: Body,
}

/// Where a block sits: its position, its offset, and its entry.
struct Located {
    index: usize,
    top: u64,
    entry: Entry,
}

/// A sum tree over the blocks of one document, ordered by document position (spec §5.6).
///
/// See the [module documentation](self) for the structure and the invalidation scheme.
///
/// Complexity, with n blocks: [`insert`](Self::insert), [`push`](Self::push),
/// [`remove`](Self::remove), [`update`](Self::update), [`set_measured`](Self::set_measured),
/// [`offset_of`](Self::offset_of), [`block_at`](Self::block_at), [`get`](Self::get) are
/// O(log n); [`set_layout`](Self::set_layout), [`len`](Self::len),
/// [`total_height`](Self::total_height), [`height_of`](Self::height_of) are O(1).
#[derive(Debug)]
pub struct HeightIndex {
    /// Node arena. Slots listed in `free` are unused.
    nodes: Vec<Node>,
    free: Vec<NodeId>,
    root: NodeId,
    root_sum: Summary,
    /// The leaf holding each block.
    leaf_of: HashMap<BlockId, NodeId>,
    row_height: u64,
    key: LayoutKey,
    /// Incremented when the layout changes; see the module documentation.
    epoch: u64,
    /// Maximum items per node.
    max: usize,
    /// Minimum items per non-root node.
    min: usize,
    /// Diagnostic counter of node accesses; see [`Self::node_visits`].
    visits: AtomicU64,
}

impl HeightIndex {
    /// An empty index.
    ///
    /// `row_height` is the height of one text row in layout units and is used for estimates
    /// (spec §5.6); zero is raised to 1. `key` identifies the layout that measured heights
    /// belong to.
    #[must_use]
    pub fn new(row_height: u64, key: LayoutKey) -> Self {
        Self::with_fanout(row_height, key, DEFAULT_FANOUT)
    }

    /// An empty index whose tree nodes hold at most `fanout` items (at least 4).
    ///
    /// Behaviour does not depend on the fan-out. It exists so that tests can build deep
    /// trees from few blocks and so that the benchmark can compare node sizes.
    #[must_use]
    pub fn with_fanout(row_height: u64, key: LayoutKey, fanout: usize) -> Self {
        let max = fanout.max(SMALLEST_FANOUT);
        Self {
            nodes: vec![Node { parent: NIL, body: Body::Leaf(Vec::new()) }],
            free: Vec::new(),
            root: 0,
            root_sum: Summary::default(),
            leaf_of: HashMap::new(),
            row_height: row_height.max(1),
            key,
            epoch: 1,
            max,
            min: (max / 4).max(2),
            visits: AtomicU64::new(0),
        }
    }

    /// Number of blocks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.root_sum.count
    }

    /// True when the index holds no block.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Height of the whole document: the sum of every block's current height.
    #[must_use]
    pub fn total_height(&self) -> u64 {
        self.sum_height(&self.root_sum)
    }

    /// The height of one text row used for estimates.
    #[must_use]
    pub fn row_height(&self) -> u64 {
        self.row_height
    }

    /// The layout that measured heights currently belong to.
    #[must_use]
    pub fn layout_key(&self) -> LayoutKey {
        self.key
    }

    /// True when the block is in the index.
    #[must_use]
    pub fn contains(&self, id: BlockId) -> bool {
        self.leaf_of.contains_key(&id)
    }

    /// Inserts a block at document position `at` (0 = first, `len()` = last). O(log n).
    ///
    /// The block starts unmeasured: its height is the estimate until
    /// [`set_measured`](Self::set_measured) is called for this revision.
    pub fn insert(
        &mut self,
        at: usize,
        id: BlockId,
        revision: u64,
        estimate: BlockEstimate,
    ) -> Result<(), HeightIndexError> {
        let len = self.len();
        if at > len {
            return Err(HeightIndexError::OutOfBounds { at, len });
        }
        if self.contains(id) {
            return Err(HeightIndexError::DuplicateBlock(id));
        }
        let append = at == len;

        // Descend by block count to the leaf and the position inside it. A position on the
        // boundary between two leaves goes to the end of the earlier one.
        let mut node = self.root;
        let mut pos = at;
        while let Body::Internal(children) = &self.node(node).body {
            let Some(last) = children.len().checked_sub(1) else { break };
            let mut next = node;
            for (i, child) in children.iter().enumerate() {
                if pos <= child.sum.count || i == last {
                    next = child.node;
                    pos = pos.min(child.sum.count);
                    break;
                }
                pos -= child.sum.count;
            }
            node = next;
        }

        let capacity = self.max + 1;
        let entry = Entry {
            id,
            revision,
            rows: estimate.rows(),
            chrome: estimate.chrome,
            measured: 0,
            measured_epoch: UNMEASURED,
        };
        if let Body::Leaf(entries) = &mut self.node_mut(node).body {
            if entries.capacity() < capacity {
                entries.reserve_exact(capacity - entries.len());
            }
            entries.insert(pos.min(entries.len()), entry);
        }
        self.leaf_of.insert(id, node);

        // Split overflowing nodes on the way up, then refresh the summaries above.
        while self.fanout_of(node) > self.max {
            let right = self.split(node, append);
            self.store_sum(node);
            self.store_sum(right);
            node = self.node(node).parent;
        }
        self.refresh_up(node);
        Ok(())
    }

    /// Appends a block at the end of the document. O(log n).
    pub fn push(
        &mut self,
        id: BlockId,
        revision: u64,
        estimate: BlockEstimate,
    ) -> Result<(), HeightIndexError> {
        self.insert(self.len(), id, revision, estimate)
    }

    /// Removes a block. Returns false when the block is not in the index. O(log n).
    pub fn remove(&mut self, id: BlockId) -> bool {
        let Some(leaf) = self.leaf_of.remove(&id) else { return false };
        if let Body::Leaf(entries) = &mut self.node_mut(leaf).body
            && let Some(pos) = entries.iter().position(|e| e.id == id)
        {
            entries.remove(pos);
        }
        self.rebalance(leaf);
        true
    }

    /// Records a new revision or a new estimate for a block, for example because the active
    /// block grew or the daemon re-wrapped it for a new width. O(log n).
    ///
    /// A new revision discards the block's measured height (spec §5.6): the block is an
    /// estimate again until it is laid out. The same revision with a new estimate keeps a
    /// valid measurement. Returns false, and changes nothing, when the block is unknown or
    /// `revision` is older than the one the index holds.
    pub fn update(&mut self, id: BlockId, revision: u64, estimate: BlockEstimate) -> bool {
        let Some(&leaf) = self.leaf_of.get(&id) else { return false };
        let Body::Leaf(entries) = &mut self.node_mut(leaf).body else { return false };
        let Some(entry) = entries.iter_mut().find(|e| e.id == id) else { return false };
        if revision < entry.revision {
            return false;
        }
        let (rows, chrome) = (estimate.rows(), estimate.chrome);
        if revision == entry.revision && rows == entry.rows && chrome == entry.chrome {
            return true;
        }
        if revision != entry.revision {
            entry.revision = revision;
            entry.measured_epoch = UNMEASURED;
        }
        entry.rows = rows;
        entry.chrome = chrome;
        self.refresh_up(leaf);
        true
    }

    /// Records the height a block had when it was laid out. O(log n).
    ///
    /// The measurement is accepted only when `revision` is the block's current revision and
    /// `key` is the index's current layout key (spec §5.6 invalidation key). A stale
    /// measurement, or one for an unknown block, is ignored and false is returned.
    pub fn set_measured(
        &mut self,
        id: BlockId,
        revision: u64,
        key: LayoutKey,
        height: u64,
    ) -> bool {
        if key != self.key {
            return false;
        }
        let epoch = self.epoch;
        let Some(&leaf) = self.leaf_of.get(&id) else { return false };
        let Body::Leaf(entries) = &mut self.node_mut(leaf).body else { return false };
        let Some(entry) = entries.iter_mut().find(|e| e.id == id) else { return false };
        if entry.revision != revision {
            return false;
        }
        if entry.measured_epoch == epoch && entry.measured == height {
            return true;
        }
        entry.measured = height;
        entry.measured_epoch = epoch;
        self.refresh_up(leaf);
        true
    }

    /// Width or font changed: every measured height becomes an estimate again. O(1).
    ///
    /// Nothing is walked at call time; stale measurements are skipped lazily (see the module
    /// documentation). Setting the current key again changes nothing.
    pub fn set_layout_key(&mut self, key: LayoutKey) {
        self.set_layout(self.row_height, key);
    }

    /// Like [`set_layout_key`](Self::set_layout_key), and also changes the row height used
    /// for estimates (a font-size or scale-factor change, spec §7.2 "DPI"). O(1).
    ///
    /// Every estimate follows the new row height immediately. Zero is raised to 1.
    pub fn set_layout(&mut self, row_height: u64, key: LayoutKey) {
        let row_height = row_height.max(1);
        if row_height == self.row_height && key == self.key {
            return;
        }
        self.row_height = row_height;
        self.key = key;
        // Cannot overflow: 2^64 layout changes are out of reach.
        self.epoch += 1;
    }

    /// Offset of the block's top edge from the top of the document. O(log n).
    #[must_use]
    pub fn offset_of(&self, id: BlockId) -> Option<u64> {
        self.locate(id).map(|located| located.top)
    }

    /// Document position of the block (0 = first). O(log n).
    #[must_use]
    pub fn index_of(&self, id: BlockId) -> Option<usize> {
        self.locate(id).map(|located| located.index)
    }

    /// Position, revision, offset, and height of a block, by ID. O(log n).
    #[must_use]
    pub fn info(&self, id: BlockId) -> Option<BlockInfo> {
        let located = self.locate(id)?;
        Some(self.block_info(&located.entry, located.index, located.top))
    }

    /// The block's current height and whether it is measured (true) or estimated (false).
    #[must_use]
    pub fn height_of(&self, id: BlockId) -> Option<(u64, bool)> {
        let &leaf = self.leaf_of.get(&id)?;
        let Body::Leaf(entries) = &self.node(leaf).body else { return None };
        entries.iter().find(|e| e.id == id).map(|e| self.entry_height(e))
    }

    /// The block whose vertical extent contains offset `y`, that is
    /// `top <= y < top + height`. O(log n).
    ///
    /// Returns `None` when `y >= total_height()`. Blocks of height zero are never hit.
    #[must_use]
    pub fn block_at(&self, y: u64) -> Option<Hit> {
        if y >= self.total_height() {
            return None;
        }
        let mut node = self.root;
        let mut rest = y;
        let mut index = 0usize;
        loop {
            match &self.node(node).body {
                Body::Internal(children) => {
                    let mut next = None;
                    for child in children {
                        let height = self.sum_height(&child.sum);
                        if rest < height {
                            next = Some(child.node);
                            break;
                        }
                        rest -= height;
                        index += child.sum.count;
                    }
                    // Not found only when sums saturated at `u64::MAX`.
                    node = next?;
                }
                Body::Leaf(entries) => {
                    for entry in entries {
                        let (height, _) = self.entry_height(entry);
                        if rest < height {
                            return Some(Hit {
                                index,
                                id: entry.id,
                                offset_in_block: rest,
                                top: y - rest,
                                height,
                            });
                        }
                        rest -= height;
                        index += 1;
                    }
                    return None;
                }
            }
        }
    }

    /// The block at document position `index`. O(log n).
    #[must_use]
    pub fn get(&self, index: usize) -> Option<BlockInfo> {
        let (leaf, pos, top) = self.seek(index)?;
        let Body::Leaf(entries) = &self.node(leaf).body else { return None };
        entries.get(pos).map(|entry| self.block_info(entry, index, top))
    }

    /// Iterates over the blocks from document position `index` to the end, in order.
    ///
    /// Positioning costs O(log n); each step is O(1) amortized. Take only as many blocks as
    /// are visible: iterating to the end is a full-history pass.
    #[must_use]
    pub fn iter_from(&self, index: usize) -> Blocks<'_> {
        match self.seek(index) {
            Some((leaf, pos, top)) => Blocks { tree: self, leaf, pos, index, top },
            None => Blocks { tree: self, leaf: NIL, pos: 0, index, top: 0 },
        }
    }

    /// Number of tree-node accesses since the index was created or the counter was reset.
    ///
    /// A diagnostic for the "no full-history pass per frame" rule (spec §14.3 Spike B):
    /// reset it, run a frame's worth of operations, and compare the count with
    /// `log(len())`. The count is exact when the index is used from one thread; concurrent
    /// readers may lose increments.
    #[must_use]
    pub fn node_visits(&self) -> u64 {
        self.visits.load(Ordering::Relaxed)
    }

    /// Sets the [`node_visits`](Self::node_visits) counter to zero.
    pub fn reset_node_visits(&self) {
        self.visits.store(0, Ordering::Relaxed);
    }

    /// Number of levels in the tree (1 for a single leaf).
    #[must_use]
    pub fn depth(&self) -> usize {
        let mut depth = 1;
        let mut node = self.root;
        while let Body::Internal(children) = &self.nodes[node].body {
            let Some(first) = children.first() else { break };
            node = first.node;
            depth += 1;
        }
        depth
    }

    /// Approximate heap memory held by the index, in bytes. O(n): a diagnostic, not for
    /// per-frame use.
    ///
    /// Node storage is counted exactly from capacities. The hash map is estimated from its
    /// capacity as one `(BlockId, usize)` bucket plus one control byte per slot.
    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        let arena = self.nodes.capacity() * size_of::<Node>();
        let free = self.free.capacity() * size_of::<NodeId>();
        let bodies: usize = self
            .nodes
            .iter()
            .map(|node| match &node.body {
                Body::Leaf(entries) => entries.capacity() * size_of::<Entry>(),
                Body::Internal(children) => children.capacity() * size_of::<Child>(),
            })
            .sum();
        // hashbrown keeps a power-of-two number of buckets at a load factor of 7/8.
        let capacity = self.leaf_of.capacity();
        let buckets =
            if capacity == 0 { 0 } else { (capacity * 8).div_ceil(7).next_power_of_two() };
        let map = buckets * (size_of::<(BlockId, NodeId)>() + 1);
        size_of::<Self>() + arena + free + bodies + map
    }

    /// Checks every structural invariant of the tree. O(n); for tests and debugging.
    ///
    /// 1. All leaves are at the same depth.
    /// 2. Every node holds at most `fanout` items; every node except the root holds at least
    ///    `max(2, fanout / 4)`; an internal root has at least two children.
    /// 3. Parent links match child links, and no arena slot is both free and in use.
    /// 4. Every stored summary equals the summary recomputed from the subtree.
    /// 5. The ID map points every block at the leaf that holds it and has no other entry.
    pub fn validate(&self) -> Result<(), InvariantViolation> {
        let mut leaf_depth = None;
        let mut reachable = 0usize;
        let actual = self.check_node(self.root, NIL, 1, &mut leaf_depth, &mut reachable)?;
        self.check_sum("root", &self.root_sum, &actual)?;
        if self.leaf_of.len() != actual.count {
            return Err(violation(format!(
                "id map has {} entries for {} blocks",
                self.leaf_of.len(),
                actual.count
            )));
        }
        if reachable + self.free.len() != self.nodes.len() {
            return Err(violation(format!(
                "{reachable} reachable + {} free nodes != {} arena slots",
                self.free.len(),
                self.nodes.len()
            )));
        }
        Ok(())
    }

    fn check_node(
        &self,
        id: NodeId,
        parent: NodeId,
        depth: usize,
        leaf_depth: &mut Option<usize>,
        reachable: &mut usize,
    ) -> Result<Summary, InvariantViolation> {
        let node =
            self.nodes.get(id).ok_or_else(|| violation(format!("node {id} is out of range")))?;
        if self.free.contains(&id) {
            return Err(violation(format!("node {id} is in use and on the free list")));
        }
        *reachable += 1;
        if node.parent != parent {
            return Err(violation(format!("node {id} has parent {}, not {parent}", node.parent)));
        }
        let is_root = parent == NIL;
        let len = match &node.body {
            Body::Leaf(entries) => entries.len(),
            Body::Internal(children) => children.len(),
        };
        let floor = match (&node.body, is_root) {
            (Body::Leaf(_), true) => 0,
            (Body::Internal(_), true) => 2,
            (_, false) => self.min,
        };
        if len < floor || len > self.max {
            return Err(violation(format!(
                "node {id} holds {len} items, outside {floor}..={}",
                self.max
            )));
        }
        let mut sum = Summary { epoch: self.epoch, ..Summary::default() };
        match &node.body {
            Body::Leaf(entries) => {
                if *leaf_depth.get_or_insert(depth) != depth {
                    return Err(violation(format!("leaf {id} is at depth {depth}")));
                }
                for entry in entries {
                    if self.leaf_of.get(&entry.id) != Some(&id) {
                        return Err(violation(format!(
                            "block {} is in leaf {id} but the id map disagrees",
                            entry.id
                        )));
                    }
                    self.add_entry(&mut sum, entry);
                }
            }
            Body::Internal(children) => {
                for child in children {
                    let actual =
                        self.check_node(child.node, id, depth + 1, leaf_depth, reachable)?;
                    self.check_sum(&format!("node {}", child.node), &child.sum, &actual)?;
                    self.add_child(&mut sum, &actual);
                }
            }
        }
        Ok(sum)
    }

    fn check_sum(
        &self,
        what: &str,
        stored: &Summary,
        actual: &Summary,
    ) -> Result<(), InvariantViolation> {
        let same = stored.count == actual.count
            && stored.rows == actual.rows
            && stored.chrome == actual.chrome
            && self.sum_height(stored) == self.sum_height(actual);
        if same {
            Ok(())
        } else {
            Err(violation(format!("summary of {what} is {stored:?}, recomputed {actual:?}")))
        }
    }

    // ---- node access -----------------------------------------------------------------

    fn node(&self, id: NodeId) -> &Node {
        // A plain load and store rather than `fetch_add`: the counter is a diagnostic, and
        // this keeps the hot paths free of locked instructions.
        self.visits.store(self.visits.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
        &self.nodes[id]
    }

    fn node_mut(&mut self, id: NodeId) -> &mut Node {
        *self.visits.get_mut() += 1;
        &mut self.nodes[id]
    }

    fn fanout_of(&self, id: NodeId) -> usize {
        match &self.node(id).body {
            Body::Leaf(entries) => entries.len(),
            Body::Internal(children) => children.len(),
        }
    }

    fn alloc(&mut self, node: Node) -> NodeId {
        match self.free.pop() {
            Some(id) => {
                *self.node_mut(id) = node;
                id
            }
            None => {
                self.nodes.push(node);
                self.nodes.len() - 1
            }
        }
    }

    /// Frees a node's storage and makes its slot reusable.
    fn release(&mut self, id: NodeId) {
        *self.node_mut(id) = Node { parent: NIL, body: Body::Leaf(Vec::new()) };
        self.free.push(id);
    }

    // ---- heights and summaries -------------------------------------------------------

    fn estimate(&self, rows: u64, chrome: u64) -> u64 {
        rows.saturating_mul(self.row_height).saturating_add(chrome)
    }

    /// An entry's current height and whether it is measured.
    fn entry_height(&self, entry: &Entry) -> (u64, bool) {
        if entry.measured_epoch == self.epoch {
            (entry.measured, true)
        } else {
            (self.estimate(entry.rows, entry.chrome), false)
        }
    }

    /// A subtree's current height.
    fn sum_height(&self, sum: &Summary) -> u64 {
        if sum.epoch == self.epoch { sum.height } else { self.estimate(sum.rows, sum.chrome) }
    }

    fn add_entry(&self, sum: &mut Summary, entry: &Entry) {
        sum.count += 1;
        sum.rows = sum.rows.saturating_add(entry.rows);
        sum.chrome = sum.chrome.saturating_add(entry.chrome);
        sum.height = sum.height.saturating_add(self.entry_height(entry).0);
    }

    fn add_child(&self, sum: &mut Summary, child: &Summary) {
        sum.count += child.count;
        sum.rows = sum.rows.saturating_add(child.rows);
        sum.chrome = sum.chrome.saturating_add(child.chrome);
        sum.height = sum.height.saturating_add(self.sum_height(child));
    }

    /// Recomputes a node's summary from its items, stamped with the current epoch.
    fn summarize(&self, id: NodeId) -> Summary {
        let mut sum = Summary { epoch: self.epoch, ..Summary::default() };
        match &self.node(id).body {
            Body::Leaf(entries) => entries.iter().for_each(|e| self.add_entry(&mut sum, e)),
            Body::Internal(children) => {
                children.iter().for_each(|c| self.add_child(&mut sum, &c.sum));
            }
        }
        sum
    }

    /// Recomputes a node's summary and stores it in its parent (or as the root summary).
    fn store_sum(&mut self, id: NodeId) {
        let sum = self.summarize(id);
        let parent = self.node(id).parent;
        if parent == NIL {
            self.root_sum = sum;
        } else if let Body::Internal(children) = &mut self.node_mut(parent).body
            && let Some(slot) = children.iter_mut().find(|c| c.node == id)
        {
            slot.sum = sum;
        }
    }

    /// Refreshes the summaries of a node and all its ancestors.
    fn refresh_up(&mut self, mut id: NodeId) {
        while id != NIL {
            self.store_sum(id);
            id = self.node(id).parent;
        }
    }

    // ---- lookup ----------------------------------------------------------------------

    fn block_info(&self, entry: &Entry, index: usize, top: u64) -> BlockInfo {
        let (height, measured) = self.entry_height(entry);
        BlockInfo { index, id: entry.id, revision: entry.revision, top, height, measured }
    }

    /// Finds a block by ID: starts at its leaf and walks up, adding what lies to the left.
    fn locate(&self, id: BlockId) -> Option<Located> {
        let &leaf = self.leaf_of.get(&id)?;
        let Body::Leaf(entries) = &self.node(leaf).body else { return None };
        let mut index = 0usize;
        let mut top = 0u64;
        let mut found = None;
        for entry in entries {
            if entry.id == id {
                found = Some(*entry);
                break;
            }
            index += 1;
            top = top.saturating_add(self.entry_height(entry).0);
        }
        let entry = found?;

        let mut node = leaf;
        loop {
            let parent = self.node(node).parent;
            if parent == NIL {
                break;
            }
            if let Body::Internal(children) = &self.node(parent).body {
                for child in children.iter().take_while(|c| c.node != node) {
                    index += child.sum.count;
                    top = top.saturating_add(self.sum_height(&child.sum));
                }
            }
            node = parent;
        }
        Some(Located { index, top, entry })
    }

    /// Finds a block by position: `(leaf, position in leaf, offset of the block's top)`.
    fn seek(&self, index: usize) -> Option<(NodeId, usize, u64)> {
        if index >= self.len() {
            return None;
        }
        let mut node = self.root;
        let mut rest = index;
        let mut top = 0u64;
        loop {
            match &self.node(node).body {
                Body::Internal(children) => {
                    let mut next = None;
                    for child in children {
                        if rest < child.sum.count {
                            next = Some(child.node);
                            break;
                        }
                        rest -= child.sum.count;
                        top = top.saturating_add(self.sum_height(&child.sum));
                    }
                    node = next?;
                }
                Body::Leaf(entries) => {
                    for entry in entries.get(..rest)? {
                        top = top.saturating_add(self.entry_height(entry).0);
                    }
                    return (rest < entries.len()).then_some((node, rest, top));
                }
            }
        }
    }

    /// The leaf after `leaf` in document order.
    fn next_leaf(&self, leaf: NodeId) -> Option<NodeId> {
        // Climb until there is a sibling to the right, then descend to its first leaf.
        let mut node = leaf;
        let mut down = loop {
            let parent = self.node(node).parent;
            if parent == NIL {
                return None;
            }
            let Body::Internal(children) = &self.node(parent).body else { return None };
            let pos = children.iter().position(|c| c.node == node)?;
            if let Some(next) = children.get(pos + 1) {
                break next.node;
            }
            node = parent;
        };
        loop {
            match &self.node(down).body {
                Body::Leaf(_) => return Some(down),
                Body::Internal(children) => down = children.first()?.node,
            }
        }
    }

    // ---- restructuring ---------------------------------------------------------------

    /// Points the items `range` of `node` back at `node`: the ID map for entries, the parent
    /// link for children. Called for items that just moved into the node.
    fn adopt(&mut self, node: NodeId, range: Range<usize>) {
        for i in range {
            match &self.node(node).body {
                Body::Leaf(entries) => {
                    let Some(entry) = entries.get(i) else { return };
                    let id = entry.id;
                    self.leaf_of.insert(id, node);
                }
                Body::Internal(children) => {
                    let Some(child) = children.get(i) else { return };
                    let child = child.node;
                    self.node_mut(child).parent = node;
                }
            }
        }
    }

    /// Splits an overflowing node in two and links the new right sibling into the parent,
    /// growing a new root when the node was the root. Returns the new sibling.
    ///
    /// Summaries of the two halves are left for the caller to store.
    fn split(&mut self, node: NodeId, append: bool) -> NodeId {
        let len = self.fanout_of(node);
        // Appending: keep the left node as full as the minimum for the right one allows, so
        // sequential growth leaves nodes mostly full. Otherwise split evenly.
        let keep = if append { len.saturating_sub(self.min) } else { len.div_ceil(2) };
        let capacity = self.max + 1;
        let parent = self.node(node).parent;

        let right_body = match &mut self.node_mut(node).body {
            Body::Leaf(entries) => {
                let mut moved = Vec::with_capacity(capacity);
                moved.extend(entries.drain(keep..));
                Body::Leaf(moved)
            }
            Body::Internal(children) => {
                let mut moved = Vec::with_capacity(capacity);
                moved.extend(children.drain(keep..));
                Body::Internal(moved)
            }
        };
        let right = self.alloc(Node { parent, body: right_body });
        self.adopt(right, 0..len - keep);

        if parent == NIL {
            let mut children = Vec::with_capacity(capacity);
            children.push(Child { node, sum: Summary::default() });
            children.push(Child { node: right, sum: Summary::default() });
            let root = self.alloc(Node { parent: NIL, body: Body::Internal(children) });
            self.node_mut(node).parent = root;
            self.node_mut(right).parent = root;
            self.root = root;
        } else if let Body::Internal(children) = &mut self.node_mut(parent).body {
            let after =
                children.iter().position(|c| c.node == node).map_or(children.len(), |p| p + 1);
            children.insert(after, Child { node: right, sum: Summary::default() });
        }
        right
    }

    /// Restores the minimum-fill invariant after an item was removed from `node`, merging
    /// or redistributing with a sibling and repeating upward as needed, then refreshes the
    /// summaries above.
    fn rebalance(&mut self, mut node: NodeId) {
        loop {
            let parent = self.node(node).parent;
            if parent == NIL {
                // An internal root with a single child is replaced by that child.
                let only_child = match &self.node(node).body {
                    Body::Internal(children) if children.len() == 1 => Some(children[0].node),
                    _ => None,
                };
                if let Some(child) = only_child {
                    self.node_mut(child).parent = NIL;
                    self.release(node);
                    self.root = child;
                    node = child;
                    continue;
                }
                self.root_sum = self.summarize(node);
                return;
            }
            if self.fanout_of(node) >= self.min {
                self.refresh_up(node);
                return;
            }

            // Underfull: pair the node with a sibling (the left one when it exists). The
            // parent still has at least two children here, because it has not been touched
            // at this level yet.
            let pair = match &self.node(parent).body {
                Body::Internal(children) => match children.iter().position(|c| c.node == node) {
                    Some(0) => children.get(1).map(|next| (node, next.node)),
                    Some(pos) => Some((children[pos - 1].node, node)),
                    None => None,
                },
                Body::Leaf(_) => None,
            };
            let Some((left, right)) = pair else {
                self.refresh_up(node);
                return;
            };

            let left_len = self.fanout_of(left);
            let right_len = self.fanout_of(right);
            if left_len + right_len <= self.max {
                self.merge(parent, left, right);
                self.store_sum(left);
                node = parent;
            } else {
                self.redistribute(left, right);
                self.store_sum(left);
                self.store_sum(right);
                self.refresh_up(parent);
                return;
            }
        }
    }

    fn take_body(&mut self, id: NodeId) -> Body {
        std::mem::replace(&mut self.node_mut(id).body, Body::Leaf(Vec::new()))
    }

    /// Moves everything in `right` to the end of `left` and frees `right`.
    fn merge(&mut self, parent: NodeId, left: NodeId, right: NodeId) {
        let left_len = self.fanout_of(left);
        let right_body = self.take_body(right);
        // Siblings are always the same kind, because all leaves are at the same depth.
        match (&mut self.node_mut(left).body, right_body) {
            (Body::Leaf(into), Body::Leaf(from)) => into.extend(from),
            (Body::Internal(into), Body::Internal(from)) => into.extend(from),
            _ => {}
        }
        let merged_len = self.fanout_of(left);
        self.adopt(left, left_len..merged_len);
        if let Body::Internal(children) = &mut self.node_mut(parent).body {
            children.retain(|c| c.node != right);
        }
        self.release(right);
    }

    /// Evens out two adjacent siblings whose items do not fit in one node.
    fn redistribute(&mut self, left: NodeId, right: NodeId) {
        let left_len = self.fanout_of(left);
        let right_len = self.fanout_of(right);
        let want_left = (left_len + right_len).div_ceil(2);
        let mut left_body = self.take_body(left);
        let mut right_body = self.take_body(right);
        match (&mut left_body, &mut right_body) {
            (Body::Leaf(l), Body::Leaf(r)) => shift(l, r, want_left),
            (Body::Internal(l), Body::Internal(r)) => shift(l, r, want_left),
            _ => {}
        }
        self.node_mut(left).body = left_body;
        self.node_mut(right).body = right_body;
        if want_left > left_len {
            self.adopt(left, left_len..want_left);
        } else {
            self.adopt(right, 0..left_len - want_left);
        }
    }
}

/// Moves items across the boundary between two adjacent vectors until the left one holds
/// `want_left` items.
fn shift<T>(left: &mut Vec<T>, right: &mut Vec<T>, want_left: usize) {
    if left.len() > want_left {
        drop(right.splice(0..0, left.drain(want_left..)));
    } else {
        let count = (want_left - left.len()).min(right.len());
        left.extend(right.drain(..count));
    }
}

fn violation(message: String) -> InvariantViolation {
    InvariantViolation(message)
}

/// Iterator over consecutive blocks in document order ([`HeightIndex::iter_from`]).
#[derive(Debug)]
pub struct Blocks<'a> {
    tree: &'a HeightIndex,
    /// Current leaf, or `NIL` when exhausted.
    leaf: NodeId,
    /// Position of the next entry in `leaf`.
    pos: usize,
    /// Document position of the next entry.
    index: usize,
    /// Offset of the next entry's top edge.
    top: u64,
}

impl Iterator for Blocks<'_> {
    type Item = BlockInfo;

    fn next(&mut self) -> Option<BlockInfo> {
        let tree = self.tree;
        while self.leaf != NIL {
            let Body::Leaf(entries) = &tree.node(self.leaf).body else { break };
            if let Some(entry) = entries.get(self.pos) {
                let info = tree.block_info(entry, self.index, self.top);
                self.pos += 1;
                self.index += 1;
                self.top = self.top.saturating_add(info.height);
                return Some(info);
            }
            self.leaf = tree.next_leaf(self.leaf).unwrap_or(NIL);
            self.pos = 0;
        }
        self.leaf = NIL;
        None
    }
}

#[cfg(test)]
#[path = "height_index_tests.rs"]
mod tests;
