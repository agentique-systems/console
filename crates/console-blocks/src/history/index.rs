//! The per-width row index: rows-before-line prefix sums, kept as sparse checkpoints.

use std::mem::size_of;

use console_terminal::Row;

use super::store::{LineCursor, Store};
use super::wrap::{Measure, Pos, at_end, emit_row, line_rows, seek};
use super::{HistoryOps, INDEX_STRIDE};

/// A fetch reserves room for at most this many rows up front; the result grows beyond it.
const PREALLOC_ROWS: usize = 1024;

/// A prefix sum: `rows` rows lie before line `line`.
#[derive(Debug, Clone, Copy)]
struct Checkpoint {
    line: u64,
    rows: u64,
}

/// Row count of the open line, continued from where the last call stopped.
#[derive(Debug, Clone, Copy, Default)]
struct OpenMeasure {
    /// Number of the line this state belongs to.
    line: u64,
    /// Index of the last run that was fed.
    run: usize,
    /// Clusters of that run that were fed.
    clusters: u32,
    measure: Measure,
}

/// A known row start inside a line, so that a later fetch need not seek from the line start.
#[derive(Debug, Clone, Copy)]
struct Resume {
    line: u64,
    row: u64,
    pos: Pos,
}

/// The row index of one width.
///
/// It covers the closed lines. A checkpoint is written whenever the lines since the previous
/// one cost [`INDEX_STRIDE`] units to measure (a line costs one unit, or one per run if it
/// holds double-width clusters), so finding a row means one binary search and a walk over at
/// most one stride.
#[derive(Debug)]
pub(super) struct WidthIndex {
    /// The width, at least 2.
    cols: u16,
    /// Tick of the last use, for eviction.
    pub(super) used: u64,
    /// Closed lines covered.
    lines: u64,
    /// Rows of those lines.
    rows: u64,
    /// Measuring cost of the lines since the last checkpoint.
    cost: u32,
    checkpoints: Vec<Checkpoint>,
    open: OpenMeasure,
    /// Row starts left by the last fetch: its first row and the row after its last.
    resume: [Option<Resume>; 2],
}

impl WidthIndex {
    pub(super) fn new(cols: u16) -> Self {
        Self {
            cols,
            used: 0,
            lines: 0,
            rows: 0,
            cost: 0,
            checkpoints: Vec::new(),
            open: OpenMeasure::default(),
            resume: [None, None],
        }
    }

    pub(super) fn cols(&self) -> u16 {
        self.cols
    }

    /// Heap bytes held.
    pub(super) fn bytes(&self) -> usize {
        self.checkpoints.capacity() * size_of::<Checkpoint>()
    }

    pub(super) fn shrink(&mut self) {
        self.checkpoints.shrink_to_fit();
    }

    /// Measures the closed lines that were appended since the last call.
    fn extend(&mut self, store: &Store, ops: &mut HistoryOps) {
        if self.lines == store.closed_lines() {
            return;
        }
        let cols = u32::from(self.cols);
        let mut cursor = store.cursor(self.lines);
        while let Some(line) = cursor.line() {
            if self.cost >= INDEX_STRIDE {
                self.checkpoints.push(Checkpoint { line: self.lines, rows: self.rows });
                self.cost = 0;
            }
            self.rows += line_rows(&line, cols, ops);
            self.cost = self.cost.saturating_add(line.measure_cost());
            self.lines += 1;
            ops.lines_indexed += 1;
            cursor.advance();
        }
    }

    /// Rows of the open line; 0 if no line is open. Work is proportional to the runs added
    /// since the last call.
    fn open_rows(&mut self, store: &Store, ops: &mut HistoryOps) -> u64 {
        let Some(line) = store.open_line() else {
            return 0;
        };
        let number = store.closed_lines();
        if self.open.line != number {
            self.open = OpenMeasure { line: number, ..OpenMeasure::default() };
        }
        let cols = u32::from(self.cols);
        let runs = line.runs();
        while let Some(run) = runs.get(self.open.run) {
            ops.run_steps += 1;
            // Runs only grow at the end, so this run has at least the clusters fed before.
            let fresh = run.clusters.saturating_sub(self.open.clusters);
            self.open.measure.feed(cols, run.width(), fresh);
            self.open.clusters = run.clusters;
            if self.open.run + 1 == runs.len() {
                break;
            }
            self.open.run += 1;
            self.open.clusters = 0;
        }
        self.open.measure.rows()
    }

    /// Number of rows of the whole content at this width.
    pub(super) fn total_rows(&mut self, store: &Store, ops: &mut HistoryOps) -> u64 {
        self.extend(store, ops);
        self.rows + self.open_rows(store, ops)
    }

    /// The closed line holding row `first`: its number, the row's index in it, and a cursor
    /// at it. For a row past the closed lines the cursor is at the end.
    fn locate<'a>(
        &self,
        store: &'a Store,
        first: u64,
        ops: &mut HistoryOps,
    ) -> (u64, u64, LineCursor<'a>) {
        if first >= self.rows {
            return (self.lines, first - self.rows, store.cursor(self.lines));
        }
        let cols = u32::from(self.cols);
        let after = self.checkpoints.partition_point(|checkpoint| checkpoint.rows <= first);
        let (mut line, mut rows) = match after.checked_sub(1) {
            Some(at) => (self.checkpoints[at].line, self.checkpoints[at].rows),
            None => (0, 0),
        };
        let mut cursor = store.cursor(line);
        while let Some(found) = cursor.line() {
            ops.lines_scanned += 1;
            let count = line_rows(&found, cols, ops);
            if rows + count > first {
                break;
            }
            rows += count;
            line += 1;
            cursor.advance();
        }
        (line, first - rows, cursor)
    }

    /// The best known row start of line `line` at or before row `row`.
    fn resume_for(&self, line: u64, row: u64) -> (u64, Pos) {
        self.resume
            .iter()
            .flatten()
            .filter(|resume| resume.line == line && resume.row <= row)
            .max_by_key(|resume| resume.row)
            .map_or((0, Pos::default()), |resume| (resume.row, resume.pos))
    }

    /// Rows `[first, first + max)` of the content at this width.
    pub(super) fn fetch(
        &mut self,
        store: &Store,
        first: u64,
        max: u32,
        ops: &mut HistoryOps,
    ) -> Vec<Row> {
        let total = self.total_rows(store, ops);
        if max == 0 || first >= total {
            return Vec::new();
        }
        let cols = u32::from(self.cols);
        let want = usize::try_from((total - first).min(u64::from(max))).unwrap_or(usize::MAX);
        let mut out = Vec::with_capacity(want.min(PREALLOC_ROWS));
        let (mut number, mut skip, mut cursor) = self.locate(store, first, ops);
        let mut open = store.open_line();
        while out.len() < want {
            let Some(line) = cursor.line().or_else(|| open.take()) else {
                break;
            };
            let mut pos = Pos::default();
            if skip > 0 {
                let (from_row, from) = self.resume_for(number, skip);
                pos = seek(&line, cols, from_row, from, skip, ops);
                if at_end(&line, &pos) {
                    // The line has no such row; cannot happen for a row the index located.
                    break;
                }
                self.resume[0] = Some(Resume { line: number, row: skip, pos });
            }
            let mut row = skip;
            loop {
                out.push(emit_row(&line, cols, &mut pos, store.styles(), ops));
                row += 1;
                if at_end(&line, &pos) {
                    break;
                }
                if out.len() == want {
                    self.resume[1] = Some(Resume { line: number, row, pos });
                    break;
                }
            }
            skip = 0;
            number += 1;
            cursor.advance();
        }
        out
    }
}
