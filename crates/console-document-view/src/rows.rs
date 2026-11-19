//! Rows of an output stream at the current width: which lines were wrapped, and how many rows
//! each took (spec §8.2 "wrap at pane width").
//!
//! A logical line is the segments joined by `continues` (spec §7.4). Its first segment carries
//! all of its rows and each further segment carries none, so a stream of segments maps to rows
//! the same way a stream of plain lines does. Only lines whose row count differs from 1 are
//! stored; every counted line not in `extras` took exactly one row.

use std::collections::BTreeMap;
use std::ops::Range;

use console_domain::output::{LogicalLine, OutputSource};
use console_text::{Line, row_count};

use crate::cache::LineCache;
use crate::ranges::RangeSet;

/// Counted lines of one stream at one width.
#[derive(Debug, Default)]
pub(crate) struct RowMap {
    /// Segments whose rows are known; always whole logical lines.
    counted: RangeSet,
    /// Segment index to `rows - 1` for the segments that did not take one row (a wrapped
    /// line is positive, a continuation segment is `-1`).
    extras: BTreeMap<u64, i64>,
}

/// Where a row of the output falls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowAt {
    /// The segment that starts the logical line the row belongs to.
    pub line: u64,
    /// The row's number within that logical line.
    pub row_in_line: u64,
}

impl RowMap {
    /// True when the rows of every segment in `lines` are known.
    pub(crate) fn covers(&self, lines: &Range<u64>) -> bool {
        self.counted.covers(lines)
    }

    /// True when nothing was counted.
    pub(crate) fn is_empty(&self) -> bool {
        self.counted.is_empty()
    }

    /// Number of rows the segments `lines` take, if all are counted.
    pub(crate) fn rows(&self, lines: &Range<u64>) -> Option<u64> {
        if !self.covers(lines) {
            return None;
        }
        let extra: i64 = self.extras.range(lines.clone()).map(|(_, e)| *e).sum();
        let total = i64::try_from(lines.end - lines.start).ok()?.checked_add(extra)?;
        u64::try_from(total).ok()
    }

    /// Counts the whole logical lines inside `lines` that are cached, at `cols` columns.
    ///
    /// Counting starts at the first segment of `lines` that begins a logical line (the
    /// stream's first kept segment, or one after a segment without `continues`) and stops at a
    /// segment that is not cached or a logical line that is not complete.
    pub(crate) fn count(
        &mut self,
        cache: &LineCache,
        source: OutputSource,
        first_kept: u64,
        lines: Range<u64>,
        cols: u32,
    ) {
        let mut at = lines.start;
        if at > first_kept {
            // A range that starts inside a logical line starts counting at the next one.
            match cache.peek(source, at - 1) {
                Some(previous) if previous.continues => {
                    while at < lines.end && cache.peek(source, at).is_some_and(|l| l.continues) {
                        at += 1;
                    }
                    at += 1;
                }
                // A window that starts at an uncached segment is taken to start a logical
                // line. That is wrong only when a line longer than one segment (16 KiB) is cut
                // exactly at the window's start.
                Some(_) | None => {}
            }
        }
        while at < lines.end {
            let mut end = at;
            let mut joined: Vec<&LogicalLine> = Vec::new();
            loop {
                let Some(segment) = cache.peek(source, end) else { return };
                joined.push(segment);
                if !segment.continues {
                    break;
                }
                end += 1;
            }
            let rows = match joined.as_slice() {
                [only] => row_count(only.text.text(), cols),
                segments => Line::from_segments(segments.iter().copied()).row_count(cols),
            };
            self.record(at, end + 1, rows);
            at = end + 1;
        }
    }

    fn record(&mut self, first: u64, end: u64, rows: u64) {
        let extra = i64::try_from(rows).unwrap_or(i64::MAX) - 1;
        if extra == 0 {
            self.extras.remove(&first);
        } else {
            self.extras.insert(first, extra);
        }
        for continuation in first + 1..end {
            self.extras.insert(continuation, -1);
        }
        self.counted.insert(first..end);
    }

    /// The row `row` (counted from the first kept segment) lies in. Segments that are not
    /// counted are assumed to take one row each.
    pub(crate) fn at_row(&self, first_kept: u64, row: u64) -> RowAt {
        let row = i64::try_from(row).unwrap_or(i64::MAX);
        let mut shift = 0i64; // rows added by the counted segments passed so far
        for (&line, &extra) in self.extras.range(first_kept..) {
            let start = i64::try_from(line - first_kept).unwrap_or(i64::MAX).saturating_add(shift);
            if row < start {
                break;
            }
            let end = start.saturating_add(1).saturating_add(extra);
            if row < end {
                return RowAt { line, row_in_line: u64::try_from(row - start).unwrap_or(0) };
            }
            shift = shift.saturating_add(extra);
        }
        let line = first_kept.saturating_add(u64::try_from(row - shift).unwrap_or(0));
        RowAt { line, row_in_line: 0 }
    }

    /// Forgets the rows of segments below `first_line` (retention).
    pub(crate) fn remove_below(&mut self, first_line: u64) {
        self.counted.remove(&(0..first_line));
        self.extras = self.extras.split_off(&first_line);
    }

    /// Number of stored extras, for memory accounting.
    pub(crate) fn extras_len(&self) -> usize {
        self.extras.len()
    }
}

#[cfg(test)]
mod tests {
    use console_domain::ids::RunId;
    use console_domain::output::StyledText;

    use super::*;

    fn seg(text: &str, continues: bool) -> LogicalLine {
        LogicalLine { text: StyledText::plain(text).unwrap(), cells: 0, continues }
    }

    fn filled(lines: Vec<LogicalLine>) -> (LineCache, OutputSource) {
        let mut cache = LineCache::new(1 << 20);
        let source = OutputSource::Run(RunId::new());
        cache.insert_range(source, 0, lines);
        (cache, source)
    }

    #[test]
    fn short_lines_take_one_row_and_long_ones_more() {
        let (cache, source) =
            filled(vec![seg("abc", false), seg("abcdefghij", false), seg("", false)]);
        let mut map = RowMap::default();
        map.count(&cache, source, 0, 0..3, 4);
        assert_eq!(map.rows(&(0..3)), Some(1 + 3 + 1));
        assert_eq!(map.at_row(0, 0), RowAt { line: 0, row_in_line: 0 });
        assert_eq!(map.at_row(0, 1), RowAt { line: 1, row_in_line: 0 });
        assert_eq!(map.at_row(0, 3), RowAt { line: 1, row_in_line: 2 });
        assert_eq!(map.at_row(0, 4), RowAt { line: 2, row_in_line: 0 });
        // Past the counted lines every line takes one row.
        assert_eq!(map.at_row(0, 10), RowAt { line: 8, row_in_line: 0 });
    }

    #[test]
    fn continuation_segments_belong_to_the_first_segment_of_their_line() {
        let (cache, source) =
            filled(vec![seg("aaaa", true), seg("bbbb", true), seg("cc", false), seg("dd", false)]);
        let mut map = RowMap::default();
        map.count(&cache, source, 0, 0..4, 4);
        // One logical line of 10 cells at 4 columns: 3 rows, then one row for "dd".
        assert_eq!(map.rows(&(0..4)), Some(3 + 1));
        assert_eq!(map.at_row(0, 2), RowAt { line: 0, row_in_line: 2 });
        assert_eq!(map.at_row(0, 3), RowAt { line: 3, row_in_line: 0 });
    }

    #[test]
    fn an_incomplete_logical_line_is_not_counted() {
        let (cache, source) =
            filled(vec![seg("abcd", false), seg("aaaa", true), seg("bbbb", true)]);
        let mut map = RowMap::default();
        map.count(&cache, source, 0, 0..3, 4);
        assert_eq!(map.rows(&(0..1)), Some(1));
        assert_eq!(map.rows(&(0..3)), None);
    }

    #[test]
    fn a_range_that_starts_inside_a_line_starts_counting_at_the_next_line() {
        let (cache, source) = filled(vec![seg("aaaa", true), seg("bbbb", false), seg("cc", false)]);
        let mut map = RowMap::default();
        map.count(&cache, source, 0, 1..3, 4);
        assert_eq!(map.rows(&(1..2)), None);
        assert_eq!(map.rows(&(2..3)), Some(1));
    }

    #[test]
    fn a_window_whose_previous_segment_is_not_cached_counts_from_its_start() {
        let mut cache = LineCache::new(1 << 20);
        let source = OutputSource::Run(RunId::new());
        cache.insert(source, 1, seg("xy", false));
        let mut map = RowMap::default();
        map.count(&cache, source, 0, 1..2, 4);
        assert_eq!(map.rows(&(1..2)), Some(1));
    }

    #[test]
    fn removing_below_forgets_old_lines() {
        let (cache, source) = filled(vec![seg("abcdefgh", false), seg("xy", false)]);
        let mut map = RowMap::default();
        map.count(&cache, source, 0, 0..2, 4);
        map.remove_below(1);
        assert_eq!(map.rows(&(0..2)), None);
        assert_eq!(map.rows(&(1..2)), Some(1));
        assert_eq!(map.extras_len(), 0);
    }
}
