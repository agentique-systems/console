//! Compact block history with per-client reflow (spec §5.5 item 6, §5.6, §6.3).
//!
//! [`BlockHistory`] stores the immutable content of one block as **logical lines** and
//! serves it back as rows at any width. It implements [`RowStore`], the contract the session
//! engine appends to.
//!
//! ```
//! use console_blocks::history::BlockHistory;
//! use console_blocks::rows::{Row, RowStore, Style, StyleRun};
//!
//! let row = |text: &str, wrapped| {
//!     let cells = text.len() as u16;
//!     let run =
//!         StyleRun { start: 0, len: cells.into(), cells, wide: false, style: Style::default() };
//!     Row { text: text.to_owned(), runs: vec![run], wrapped }
//! };
//! let mut history = BlockHistory::default();
//! // A screen 8 columns wide wrapped one logical line into two rows.
//! history.append(8, vec![row("the quic", true), row("k fox", false)]);
//! assert_eq!(history.line_count(), 1);
//! assert_eq!(history.line_widths(0, 1), [13]);
//!
//! // A client 5 columns wide sees three rows; a client 80 columns wide sees one.
//! let texts = |rows: Vec<Row>| rows.into_iter().map(|row| row.text).collect::<Vec<_>>();
//! assert_eq!(texts(history.rows(5, 0, 10)), ["the q", "uick ", "fox"]);
//! assert_eq!(texts(history.rows(80, 0, 10)), ["the quick fox"]);
//! assert_eq!(history.row_count(5), 3);
//! ```
//!
//! # Logical lines
//!
//! The engine appends rows as the VT screen produced them. Consecutive rows with
//! `wrapped == true` join with the row after them into one logical line; a line may stay
//! open at the end of an append and continue in the next one. [`RowStore::seal`] closes an
//! open line where it is: the engine calls it when the block closes or the screen the rows
//! came from is discarded, and the next append then starts a new line. The width the rows
//! were produced at is not needed and not stored.
//!
//! Rows are expected to follow the contract of [`StyleRun`](console_terminal::StyleRun):
//! runs cover the text in order, and a run is either a sequence of one-`char` clusters or
//! one multi-`char` cluster of at most [`MAX_CLUSTER_BYTES`]. A row that breaks it is
//! *repaired* instead of rejected: its text is kept and every `char` becomes one unstyled
//! cell ([`HistoryOps::rows_repaired`] counts them). Nothing panics on any input.
//!
//! # Reflow
//!
//! [`RowStore::rows`] wraps each line at the requested width, cell-accurately:
//!
//! - every row covers at most `cols` cells; a double-width cluster that does not fit in the
//!   last column starts the next row, which leaves that row one cell short;
//! - `wrapped` is set on every row of a line but the last. The last row has it set too when
//!   the content continues without a line break: the line is still open (it continues in the
//!   next append or on the live screen), or it was cut at [`HistoryLimits::max_line_bytes`].
//!   Joining rows by `wrapped` therefore always gives back the original logical text;
//! - style runs are split at row boundaries with byte offsets relative to the row, and come
//!   back in canonical form: adjacent one-`char`-cluster runs of equal style and width are
//!   one run, a multi-`char` cluster stays a run of its own;
//! - a width below [`MIN_WRAP_COLS`] is raised to it.
//!
//! Reflowing to the width the rows were produced at reproduces them, given that they were
//! canonical and followed the terminal's wrap rule (a soft-wrapped row is full, or one cell
//! short before a double-width cluster). One difference remains: a soft-wrapped row followed
//! by a final row that was trimmed to nothing comes back without the empty row.
//!
//! While a line is open, its last row at a given width can still grow; every other row of
//! the content is final. Sealing an open line changes one thing: its last row is no longer
//! `wrapped`, as if the last appended row had not been soft-wrapped.
//!
//! # Storage (spec §5.6 "Historical storage")
//!
//! Text is kept in append-only chunks: a chunk takes lines until it holds
//! [`CHUNK_TARGET_BYTES`] of text or [`CHUNK_MAX_LINES`] lines, or until a
//! [seal](RowStore::seal) finds it holding 4 KiB, and a line never spans two chunks. Beside its text a chunk holds the line index, one `u32` per line (end offset,
//! soft-break flag, has-runs flag), and the style runs of the lines that need them, 12 bytes
//! per run with interned styles and 12 bytes per such line. A line of unstyled one-cell
//! ASCII stores no run at all: it costs its text plus **4 bytes**. Sealed chunks are shrunk
//! to fit and never touched again, which is what a later eviction to disk needs.
//!
//! # Cost
//!
//! For each of the [`HistoryLimits::wrap_cache_widths`] most recently used widths there is a
//! row index: rows-before-line prefix sums, kept every [`INDEX_STRIDE`] lines (16 bytes per
//! stride). It is built once in O(lines), extended on the next query after an append in
//! O(appended lines), and dropped when the width falls out of the cache.
//!
//! A fetch is one binary search over the checkpoints, a walk over at most one stride of
//! lines, a seek to the first row inside its line, and O(1) work per run piece returned:
//! **O(log lines + rows returned)** for lines of ordinary length. The seek is O(1) in an
//! ASCII run; in general it costs the runs of that line before the row plus one scan inside
//! a non-ASCII run, which [`HistoryLimits::max_line_bytes`] bounds. Each width remembers the
//! row starts of its last fetch, so paging forward through a very long line is linear
//! overall. [`HistoryOps`] counts this work.
//!
//! # Bounded input (spec §5.6)
//!
//! A logical line longer than [`HistoryLimits::max_line_bytes`] is cut at a cluster boundary
//! into several lines; the cut is a soft break (see above). Memory is the text plus a
//! constant factor of the appended rows; no buffer grows with a single untrusted value.
//!
//! # What callers must bound themselves
//!
//! - **Chunk size.** A line never spans two chunks, so a chunk can reach
//!   [`CHUNK_TARGET_BYTES`] plus [`HistoryLimits::max_line_bytes`] (64 KiB + 1 MiB by
//!   default), not 64 KiB.
//! - **Bytes per fetch.** A cell can hold a cluster of up to [`MAX_CLUSTER_BYTES`], so one
//!   returned row can hold `cols` × 4,096 bytes of text. [`RowStore::rows`] limits rows, not
//!   bytes: a caller that fills a size-limited message caps a fetch by bytes as well.
//! - **Width changes.** With more than [`HistoryLimits::wrap_cache_widths`] widths in
//!   rotation, or a new width on every step of a drag-resize, each fetch builds a row index
//!   first: O(closed lines), about 17 ms for 1,000,000 lines on the development machine.
//!   The layer that serves clients must debounce width changes.
//! - **Eviction.** There is no way yet to drop or page out part of a history; a block is
//!   kept whole or cleared. Partial eviction to disk comes with the store (M2).

mod index;
mod store;
mod wrap;

use std::fmt;
use std::mem::size_of;

use console_terminal::Row;

use self::index::WidthIndex;
use self::store::Store;
use crate::rows::RowStore;

/// Smallest width rows are wrapped at; a narrower request is raised to it. A double-width
/// cluster needs two cells, so no narrower layout exists.
pub const MIN_WRAP_COLS: u16 = 2;

/// Text size at which a chunk takes no further line. A chunk can exceed it by its last line.
pub const CHUNK_TARGET_BYTES: usize = 64 * 1024;

/// Number of lines after which a chunk takes no further line.
pub const CHUNK_MAX_LINES: usize = 8192;

/// Longest multi-`char` cluster accepted in a row; a row with a longer one is repaired.
/// The VT adapter produces clusters of at most 33 `char`s.
pub const MAX_CLUSTER_BYTES: usize = 4096;

/// Measuring cost between two checkpoints of a width's row index: a line costs one unit, or
/// one per run if it holds double-width clusters. A fetch walks at most one stride of lines.
pub const INDEX_STRIDE: u32 = 64;

/// Largest accepted [`HistoryLimits::max_line_bytes`].
pub const MAX_LINE_BYTES: usize = 1 << 28;

/// Largest accepted [`HistoryLimits::wrap_cache_widths`].
pub const MAX_CACHED_WIDTHS: usize = 64;

/// Limits of a [`BlockHistory`] (spec §5.6: pathological output must not cause unbounded
/// allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryLimits {
    /// Longest logical line in bytes; a longer one is cut at a cluster boundary. Limited to
    /// `1..=`[`MAX_LINE_BYTES`]. Default: 1 MiB.
    pub max_line_bytes: usize,
    /// Number of widths that keep a row index. Limited to `1..=`[`MAX_CACHED_WIDTHS`].
    /// Default: 4.
    pub wrap_cache_widths: usize,
}

impl Default for HistoryLimits {
    fn default() -> Self {
        Self { max_line_bytes: 1024 * 1024, wrap_cache_widths: 4 }
    }
}

/// Heap bytes held by a [`BlockHistory`], by purpose (spec §5.6 budgets). Capacities, not
/// lengths.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryMemory {
    /// Text chunks.
    pub text_bytes: usize,
    /// Style runs, per-line run entries, and the style table.
    pub style_bytes: usize,
    /// The line index, chunk headers, and the per-width row indexes.
    pub index_bytes: usize,
}

impl HistoryMemory {
    /// Sum of all parts.
    #[must_use]
    pub fn total(&self) -> usize {
        self.text_bytes + self.style_bytes + self.index_bytes
    }

    fn add(&mut self, other: HistoryMemory) {
        self.text_bytes += other.text_bytes;
        self.style_bytes += other.style_bytes;
        self.index_bytes += other.index_bytes;
    }
}

/// Work counters of a [`BlockHistory`] since it was created. They are not reset by
/// [`RowStore::clear`]. Tests use them to check costs without measuring time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryOps {
    /// Rows appended.
    pub rows_appended: u64,
    /// Appended rows that broke the run contract and were stored as unstyled one-cell `char`s.
    pub rows_repaired: u64,
    /// Run pieces written by appends: one per run, plus one per cut at the line-length limit.
    pub pieces_appended: u64,
    /// Lines cut at [`HistoryLimits::max_line_bytes`].
    pub forced_breaks: u64,
    /// Row indexes created: the first query at a width, and each query at a width that had
    /// been evicted.
    pub index_builds: u64,
    /// Lines measured to build or extend a row index.
    pub lines_indexed: u64,
    /// Lines measured to find the first row of a fetch, between two checkpoints.
    pub lines_scanned: u64,
    /// Runs visited to measure a line with double-width clusters or to seek inside a line.
    pub run_steps: u64,
    /// Text bytes scanned to find a cluster boundary inside a non-ASCII run.
    pub bytes_scanned: u64,
    /// Rows returned by fetches.
    pub rows_emitted: u64,
}

/// Compact, immutable-once-appended content of one block (spec §5.5 item 6, §5.6).
///
/// See the [module documentation](self) for the layout rules, the storage format, and costs.
pub struct BlockHistory {
    limits: HistoryLimits,
    store: Store,
    /// Row indexes of the most recently used widths.
    widths: Vec<WidthIndex>,
    tick: u64,
    ops: HistoryOps,
}

impl BlockHistory {
    /// An empty history. Allocates nothing until rows are appended.
    #[must_use]
    pub fn new(limits: HistoryLimits) -> Self {
        let limits = HistoryLimits {
            max_line_bytes: limits.max_line_bytes.clamp(1, MAX_LINE_BYTES),
            wrap_cache_widths: limits.wrap_cache_widths.clamp(1, MAX_CACHED_WIDTHS),
        };
        Self {
            limits,
            store: Store::new(limits.max_line_bytes),
            widths: Vec::new(),
            tick: 0,
            ops: HistoryOps::default(),
        }
    }

    /// The limits in effect, after clamping.
    #[must_use]
    pub fn limits(&self) -> HistoryLimits {
        self.limits
    }

    /// Per-line display width in cells for lines `[first_line, first_line + max)`, for the
    /// daemon's height estimates (spec §5.6 "Height index"). The open line counts with the
    /// cells it has so far. Returns fewer values at the end and none past it.
    #[must_use]
    pub fn line_widths(&self, first_line: u64, max: u32) -> Vec<u32> {
        let total = self.line_count();
        if first_line >= total {
            return Vec::new();
        }
        let want = usize::try_from((total - first_line).min(u64::from(max))).unwrap_or(usize::MAX);
        let mut widths = Vec::with_capacity(want.min(CHUNK_MAX_LINES));
        let mut cursor = self.store.cursor(first_line);
        while widths.len() < want {
            match cursor.line() {
                Some(line) => widths.push(line.cells),
                None => {
                    widths.extend(self.store.open_line().map(|line| line.cells));
                    break;
                }
            }
            cursor.advance();
        }
        widths
    }

    /// Heap bytes held, by purpose (spec §5.6 budgets).
    #[must_use]
    pub fn memory(&self) -> HistoryMemory {
        let mut memory = self.store.memory();
        memory.index_bytes += self.widths.capacity() * size_of::<WidthIndex>()
            + self.widths.iter().map(WidthIndex::bytes).sum::<usize>();
        memory
    }

    /// Work done so far.
    #[must_use]
    pub fn ops(&self) -> HistoryOps {
        self.ops
    }

    /// Gives back the spare capacity of the buffers that are still growing (spec §5.6:
    /// "Compaction runs off the hot path after a block finishes"). Content and answers do
    /// not change, an open line stays open, and appending afterwards still works.
    ///
    /// This is the thorough form, O(size of those buffers), for a caller that knows the
    /// block is finished. The session engine only knows the trait and uses
    /// [`RowStore::seal`], which closes the open line and compacts at constant cost.
    pub fn compact(&mut self) {
        self.store.compact();
        for index in &mut self.widths {
            index.shrink();
        }
        self.widths.shrink_to_fit();
    }

    /// Position in `widths` of the index for `cols` (already raised to the minimum),
    /// creating it and evicting the least recently used one if needed.
    fn index_for(&mut self, cols: u16) -> usize {
        self.tick += 1;
        let at = match self.widths.iter().position(|index| index.cols() == cols) {
            Some(at) => at,
            None => {
                if self.widths.len() >= self.limits.wrap_cache_widths {
                    let oldest = self
                        .widths
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, index)| index.used)
                        .map_or(0, |(at, _)| at);
                    self.widths.swap_remove(oldest);
                }
                self.ops.index_builds += 1;
                // Most blocks are small and shown at one width: no spare capacity.
                self.widths.reserve_exact(1);
                self.widths.push(WidthIndex::new(cols));
                self.widths.len() - 1
            }
        };
        self.widths[at].used = self.tick;
        at
    }
}

impl Default for BlockHistory {
    fn default() -> Self {
        Self::new(HistoryLimits::default())
    }
}

impl fmt::Debug for BlockHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the content: it is terminal output.
        f.debug_struct("BlockHistory")
            .field("limits", &self.limits)
            .field("lines", &self.line_count())
            .field("memory", &self.memory())
            .field("cached_widths", &self.widths.iter().map(WidthIndex::cols).collect::<Vec<_>>())
            .finish()
    }
}

impl RowStore for BlockHistory {
    /// Appends rows. `cols` is not needed: a logical line is the same at every width.
    fn append(&mut self, _cols: u16, rows: Vec<Row>) {
        for row in &rows {
            self.store.append_row(row, &mut self.ops);
        }
    }

    /// Closes the open line and gives back spare capacity.
    ///
    /// The sealed line ends where its content ends: at every width its last row has
    /// `wrapped == false`, exactly as if the last appended row had not been soft-wrapped,
    /// and the next append starts a new line. Row counts do not change, and cached widths
    /// take the line into their index on the next query. Sealing twice, or sealing an empty
    /// history, changes nothing.
    ///
    /// A program can make the engine seal after every row (a clear in a loop), so the call
    /// is cheap however large the history is: the chunk that is still growing is shrunk to
    /// fit and, from 4 KiB of text or 512 lines or runs on, takes no further line, so no
    /// buffer is shrunk and grown again and again. What stays is slack that only
    /// [`BlockHistory::compact`] removes: at most 16 bytes per 64 lines and cached width,
    /// about 100 bytes per chunk, and 10 bytes per style of a table of more than 256 styles.
    fn seal(&mut self) {
        self.store.seal();
    }

    fn clear(&mut self) {
        self.store = Store::new(self.limits.max_line_bytes);
        self.widths = Vec::new();
    }

    /// Lines stored: closed lines, including the parts of a line cut at the length limit,
    /// plus the open line.
    fn line_count(&self) -> u64 {
        self.store.closed_lines() + u64::from(self.store.has_open_line())
    }

    fn row_count(&mut self, cols: u16) -> u64 {
        if self.line_count() == 0 {
            return 0;
        }
        let at = self.index_for(cols.max(MIN_WRAP_COLS));
        self.widths[at].total_rows(&self.store, &mut self.ops)
    }

    fn rows(&mut self, cols: u16, first: u64, max: u32) -> Vec<Row> {
        if max == 0 || self.line_count() == 0 {
            return Vec::new();
        }
        let at = self.index_for(cols.max(MIN_WRAP_COLS));
        self.widths[at].fetch(&self.store, first, max, &mut self.ops)
    }

    fn bytes(&self) -> usize {
        self.memory().total()
    }
}
