//! Wrapping one logical line at a width: measuring, seeking to a row, and emitting rows.
//!
//! Everything here works on runs, not on cells: a run of `n` clusters that are all `w` cells
//! wide is laid out with integer arithmetic, so measuring a line costs O(runs) and never
//! depends on its length in cells.

use console_terminal::{Row, StyleRun};

use super::HistoryOps;
use super::store::StyleTable;

/// Bit of [`RunRec::meta`]: every cluster of the run is two cells wide.
pub(super) const META_WIDE: u32 = 1;
/// Bit of [`RunRec::meta`]: the run is exactly one cluster of several `char`s.
pub(super) const META_CLUSTER: u32 = 1 << 1;
/// The style id of a run starts at this bit of [`RunRec::meta`].
pub(super) const META_STYLE_SHIFT: u32 = 2;

/// A stored style run of a logical line: 12 bytes.
///
/// The run is either a sequence of one-`char` clusters or one multi-`char` cluster
/// ([`META_CLUSTER`], `clusters == 1`). Its position in the line is implied by the runs
/// before it, so no offset is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RunRec {
    /// Length in bytes.
    pub len: u32,
    /// Number of clusters.
    pub clusters: u32,
    /// Flags and style id.
    pub meta: u32,
}

impl RunRec {
    /// Cells per cluster: 1 or 2.
    pub(super) fn width(self) -> u32 {
        1 + (self.meta & META_WIDE)
    }

    /// Id of the run's style in the block's style table.
    pub(super) fn style(self) -> u32 {
        self.meta >> META_STYLE_SHIFT
    }

    /// Whether adjacent runs with this metadata may be joined into one.
    pub(super) fn joins(self, meta: u32) -> bool {
        self.meta == meta && meta & META_CLUSTER == 0
    }
}

/// The runs of a line: stored ones, or the single implied run of a plain ASCII line.
#[derive(Debug, Clone, Copy)]
pub(super) enum LineRuns<'a> {
    /// A line of unstyled one-cell ASCII characters stores no runs.
    Plain(Option<RunRec>),
    /// Stored runs.
    Stored(&'a [RunRec]),
}

/// A view of one logical line.
#[derive(Debug, Clone, Copy)]
pub(super) struct LineRef<'a> {
    /// Text of the line.
    pub text: &'a str,
    /// Runs covering `text`.
    pub runs: LineRuns<'a>,
    /// Display width in cells when not wrapped.
    pub cells: u32,
    /// The line holds at least one double-width cluster.
    pub has_wide: bool,
    /// The content continues after this line without a line break: the line is still open,
    /// or it was cut at the line-length limit.
    pub continues: bool,
}

impl<'a> LineRef<'a> {
    /// A view of a plain line: unstyled ASCII, one cell per byte.
    pub(super) fn plain(text: &'a str, continues: bool) -> Self {
        // A line is far shorter than `u32::MAX` bytes (see `Store`).
        let cells = text.len() as u32;
        let run = (cells > 0).then_some(RunRec { len: cells, clusters: cells, meta: 0 });
        Self { text, runs: LineRuns::Plain(run), cells, has_wide: false, continues }
    }

    /// The runs of the line, in order.
    pub(super) fn runs(&self) -> &[RunRec] {
        match &self.runs {
            LineRuns::Plain(None) => &[],
            LineRuns::Plain(Some(run)) => std::slice::from_ref(run),
            LineRuns::Stored(runs) => runs,
        }
    }

    /// What measuring this line costs, in the unit the per-width index spaces its
    /// checkpoints by.
    pub(super) fn measure_cost(&self) -> u32 {
        if self.has_wide { u32::try_from(self.runs().len()).unwrap_or(u32::MAX) } else { 1 }
    }
}

/// Incremental row count of a line that is fed run by run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Measure {
    /// Rows that are complete: a later cluster did not fit.
    pub full_rows: u64,
    /// Cells used in the current row.
    pub col: u32,
}

impl Measure {
    /// Lays out `clusters` more clusters of `width` cells each. `cols >= 2`.
    pub(super) fn feed(&mut self, cols: u32, width: u32, clusters: u32) {
        let fit = (cols - self.col) / width;
        if clusters <= fit {
            self.col += clusters * width;
            return;
        }
        let per_row = cols / width;
        let rest = clusters - fit;
        // `rest` clusters start `starts` new rows; the last of them holds what is left.
        let starts = (rest - 1) / per_row + 1;
        self.full_rows += u64::from(starts);
        self.col = (rest - (starts - 1) * per_row) * width;
    }

    /// Rows the line occupies so far. An empty line occupies one row.
    pub(super) fn rows(&self) -> u64 {
        self.full_rows + 1
    }
}

/// Number of rows `line` occupies at `cols` columns (`cols >= 2`).
///
/// O(1) for a line without double-width clusters, O(runs) otherwise.
pub(super) fn line_rows(line: &LineRef<'_>, cols: u32, ops: &mut HistoryOps) -> u64 {
    if !line.has_wide {
        return u64::from(line.cells.div_ceil(cols).max(1));
    }
    let mut measure = Measure::default();
    for run in line.runs() {
        measure.feed(cols, run.width(), run.clusters);
    }
    ops.run_steps += line.runs().len() as u64;
    measure.rows()
}

/// A position between two clusters of a line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Pos {
    /// Index of the run the next cluster is in; the number of runs at the end of the line.
    pub run: usize,
    /// Clusters of that run before the position.
    pub cluster: u32,
    /// Byte offset of that run in the line.
    pub run_byte: u32,
    /// Byte offset of the position in the line.
    pub byte: u32,
}

impl Pos {
    fn next_run(&mut self, run: RunRec) {
        self.run += 1;
        self.cluster = 0;
        self.run_byte += run.len;
        self.byte = self.run_byte;
    }
}

/// Byte length of the next `count` clusters of `run` after `pos` (`count` does not pass the
/// end of the run).
///
/// O(1) when the clusters reach the end of the run or the run is ASCII; otherwise the text
/// is scanned and the scanned bytes are counted in [`HistoryOps::bytes_scanned`].
fn span_bytes(text: &str, run: RunRec, pos: &Pos, count: u32, ops: &mut HistoryOps) -> u32 {
    let run_end = pos.run_byte + run.len;
    if pos.cluster + count == run.clusters {
        return run_end - pos.byte;
    }
    if run.len == run.clusters {
        return count;
    }
    // Only a run of one-`char` clusters gets here: a multi-`char` cluster is a whole run.
    // Positions are cluster boundaries, which are `char` boundaries.
    let rest = &text[pos.byte as usize..run_end as usize];
    let len = rest.char_indices().nth(count as usize).map_or(rest.len(), |(at, _)| at);
    ops.bytes_scanned += len as u64;
    len as u32
}

/// The position at which row `target` of `line` starts, given that row `from_row` starts at
/// `from` (`from_row <= target`). Returns the end of the line if it has fewer rows.
///
/// O(runs between the two rows), plus one scan inside a non-ASCII run.
pub(super) fn seek(
    line: &LineRef<'_>,
    cols: u32,
    from_row: u64,
    from: Pos,
    target: u64,
    ops: &mut HistoryOps,
) -> Pos {
    let runs = line.runs();
    let mut pos = from;
    let mut row = from_row;
    let mut col = 0u32;
    while row < target && pos.run < runs.len() {
        let run = runs[pos.run];
        ops.run_steps += 1;
        let width = run.width();
        let avail = run.clusters - pos.cluster;
        let fit = (cols - col) / width;
        if avail <= fit {
            col += avail * width;
            pos.next_run(run);
            continue;
        }
        // Rows start inside this run at cluster `first_start` and every `per_row` after it.
        let per_row = cols / width;
        let first_start = pos.cluster + fit;
        let starts = (run.clusters - first_start - 1) / per_row + 1;
        let need = target - row;
        if need > u64::from(starts) {
            let last_start = first_start + (starts - 1) * per_row;
            row += u64::from(starts);
            col = (run.clusters - last_start) * width;
            pos.next_run(run);
        } else {
            // `need <= starts`, so it fits `u32`.
            let at = first_start + (need as u32 - 1) * per_row;
            let bytes = span_bytes(line.text, run, &pos, at - pos.cluster, ops);
            pos.cluster = at;
            pos.byte += bytes;
            row = target;
        }
    }
    pos
}

/// Whether `pos` is the end of `line`.
pub(super) fn at_end(line: &LineRef<'_>, pos: &Pos) -> bool {
    pos.run >= line.runs().len()
}

/// Builds the row of `line` that starts at `pos` and moves `pos` to the start of the next row.
///
/// A double-width cluster that does not fit in the last column starts the next row; the row
/// then ends one cell early. `cols >= 2`, so every cluster fits an empty row.
pub(super) fn emit_row(
    line: &LineRef<'_>,
    cols: u32,
    pos: &mut Pos,
    styles: &StyleTable,
    ops: &mut HistoryOps,
) -> Row {
    let runs = line.runs();
    let start = pos.byte;
    let mut out = Vec::new();
    let mut col = 0u32;
    while let Some(&run) = runs.get(pos.run) {
        let width = run.width();
        let avail = run.clusters - pos.cluster;
        let take = avail.min((cols - col) / width);
        if take == 0 {
            if avail == 0 {
                pos.next_run(run);
                continue;
            }
            break;
        }
        let len = span_bytes(line.text, run, pos, take, ops);
        out.push(StyleRun {
            start: pos.byte - start,
            len,
            // At most `cols` cells, and `cols` came from a `u16`.
            cells: (take * width) as u16,
            wide: width == 2,
            style: styles.get(run.style()),
        });
        col += take * width;
        pos.cluster += take;
        pos.byte += len;
        if pos.cluster < run.clusters {
            break;
        }
        pos.next_run(run);
    }
    ops.rows_emitted += 1;
    Row {
        text: line.text[start as usize..pos.byte as usize].to_owned(),
        runs: out,
        wrapped: line.continues || !at_end(line, pos),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lays out clusters one at a time.
    fn brute_rows(cols: u32, runs: &[(u32, u32)]) -> u64 {
        let mut rows = 1u64;
        let mut col = 0;
        for &(width, clusters) in runs {
            for _ in 0..clusters {
                if col + width > cols {
                    rows += 1;
                    col = 0;
                }
                col += width;
            }
        }
        rows
    }

    #[test]
    fn measure_agrees_with_cluster_by_cluster_layout() {
        let shapes: [&[(u32, u32)]; 7] = [
            &[],
            &[(1, 1)],
            &[(2, 1)],
            &[(1, 7), (2, 5), (1, 1), (2, 1), (1, 30)],
            &[(2, 9)],
            &[(1, 3), (2, 3), (1, 3), (2, 3)],
            &[(1, 199), (2, 1), (2, 100), (1, 1)],
        ];
        for runs in shapes {
            for cols in 2..=40 {
                let mut measure = Measure::default();
                for &(width, clusters) in runs {
                    measure.feed(cols, width, clusters);
                }
                assert_eq!(measure.rows(), brute_rows(cols, runs), "cols {cols} runs {runs:?}");
            }
        }
    }

    #[test]
    fn feeding_a_run_in_pieces_gives_the_same_measure() {
        for cols in 2..=17 {
            for width in 1..=2 {
                let mut whole = Measure::default();
                whole.feed(cols, width, 50);
                let mut pieces = Measure::default();
                for part in [1, 0, 7, 13, 29] {
                    pieces.feed(cols, width, part);
                }
                assert_eq!(whole, pieces, "cols {cols} width {width}");
            }
        }
    }
}
