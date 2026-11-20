//! Rows of an output stream at the current width: which lines were wrapped, and how many rows
//! each took (spec §8.2 "wrap at pane width").
//!
//! A logical line is the segments joined by `continues` (spec §7.4). Its first segment carries
//! all of its rows and each further segment carries none, so a stream of segments maps to rows
//! the same way a stream of plain lines does. Only lines whose row count differs from 1 are
//! stored; every counted line not in `extras` took exactly one row.
//!
//! A "cleared here" marker ([`LineKind::Cleared`](console_domain::output::LineKind::Cleared),
//! spec §5.3) is a logical line of one row, and it ends the logical line in progress even when
//! the segment before it has `continues` ([`join`]).

use std::collections::BTreeMap;
use std::ops::{Deref, Range};

use console_domain::output::{LogicalLine, OutputSource};
use console_text::{Line, row_count};

use crate::cache::LineCache;
use crate::ranges::RangeSet;

/// One logical line of a stream, read from its first segment ([`join`]).
#[derive(Debug)]
pub(crate) enum Joined<T> {
    /// A segment it needs is not cached.
    Incomplete,
    /// A "cleared here" marker: one row of its own.
    Marker,
    /// Text: `segments`, which end before segment `end`.
    Text {
        /// The segments, in order.
        segments: Vec<T>,
        /// The segment after the line.
        end: u64,
    },
}

/// Reads the logical line that starts at segment `start`, with `segment_at` returning a
/// cached segment. Segments with `continues` are joined; a marker is a line of its own and
/// ends a line in progress, so it is never joined into one (spec §5.3, §7.4).
pub(crate) fn join<T: Deref<Target = LogicalLine>>(
    start: u64,
    mut segment_at: impl FnMut(u64) -> Option<T>,
) -> Joined<T> {
    let mut segments = Vec::new();
    let mut at = start;
    loop {
        let Some(segment) = segment_at(at) else { return Joined::Incomplete };
        if segment.is_marker() {
            return if segments.is_empty() {
                Joined::Marker
            } else {
                Joined::Text { segments, end: at }
            };
        }
        let continues = segment.continues;
        segments.push(segment);
        at += 1;
        if !continues {
            return Joined::Text { segments, end: at };
        }
    }
}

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
            // A range that starts inside a logical line starts counting at the next one. A
            // marker ends the line in progress, so it starts a line itself.
            match cache.peek(source, at - 1) {
                Some(previous) if previous.continues => {
                    while at < lines.end {
                        match cache.peek(source, at) {
                            Some(segment) if segment.is_marker() => break,
                            Some(segment) if segment.continues => at += 1,
                            Some(_) | None => {
                                at += 1;
                                break;
                            }
                        }
                    }
                }
                // A window that starts at an uncached segment is taken to start a logical
                // line. That is wrong only when a line longer than one segment (16 KiB) is cut
                // exactly at the window's start.
                Some(_) | None => {}
            }
        }
        while at < lines.end {
            let (end, rows) = match join(at, |index| cache.peek(source, index).map(|l| &**l)) {
                Joined::Incomplete => return,
                Joined::Marker => (at + 1, 1),
                Joined::Text { segments, end } => {
                    let rows = match segments.as_slice() {
                        [only] => row_count(only.text.text(), cols),
                        segments => Line::from_segments(segments.iter().copied()).row_count(cols),
                    };
                    (end, rows)
                }
            };
            self.record(at, end, rows);
            at = end;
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

    /// Rows the segments `lines` take: the counted ones as counted (a wrapped line its rows, a
    /// continuation segment none of its own), the others one row each.
    pub(crate) fn rows_or_one_each(&self, lines: &Range<u64>) -> u64 {
        let extra: i64 = self.extras.range(lines.clone()).map(|(_, e)| *e).sum();
        let total = i64::try_from(lines.end.saturating_sub(lines.start))
            .unwrap_or(i64::MAX)
            .saturating_add(extra);
        u64::try_from(total).unwrap_or(0)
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
}

#[cfg(test)]
mod tests {
    use console_domain::ids::RunId;
    use console_domain::output::StyledText;

    use super::*;

    fn seg(text: &str, continues: bool) -> LogicalLine {
        LogicalLine::segment(StyledText::plain(text).unwrap(), 0, continues)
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
    fn a_cleared_marker_is_never_joined_into_a_continued_line() {
        let marker = LogicalLine::cleared;
        let (cache, source) =
            filled(vec![seg("aaaa", true), marker(), seg("bbbbbb", true), marker(), marker()]);
        let mut map = RowMap::default();
        map.count(&cache, source, 0, 0..5, 4);
        // "aaaa" (1 row), the marker, "bbbbbb" (2 rows), two markers.
        assert_eq!(map.rows(&(0..5)), Some(1 + 1 + 2 + 1 + 1));
        assert_eq!(map.at_row(0, 1), RowAt { line: 1, row_in_line: 0 });
        assert_eq!(map.at_row(0, 3), RowAt { line: 2, row_in_line: 1 });
        assert_eq!(map.at_row(0, 4), RowAt { line: 3, row_in_line: 0 });
        assert!(matches!(join(1, |i| cache.peek(source, i).map(|l| &**l)), Joined::Marker));
        let Joined::Text { segments, end } = join(0, |i| cache.peek(source, i).map(|l| &**l))
        else {
            panic!("expected text");
        };
        assert_eq!((segments.len(), end), (1, 1));
    }

    #[test]
    fn a_window_that_starts_at_a_marker_after_a_continued_segment_counts_it() {
        let (cache, source) =
            filled(vec![seg("aaaa", true), LogicalLine::cleared(), seg("c", false)]);
        let mut map = RowMap::default();
        map.count(&cache, source, 0, 1..3, 4);
        assert_eq!(map.rows(&(1..3)), Some(2));
    }

    #[test]
    fn removing_below_forgets_old_lines() {
        let (cache, source) = filled(vec![seg("abcdefgh", false), seg("xy", false)]);
        let mut map = RowMap::default();
        map.count(&cache, source, 0, 0..2, 4);
        map.remove_below(1);
        assert_eq!(map.rows(&(0..2)), None);
        assert_eq!(map.rows(&(1..2)), Some(1));
        assert!(map.extras.is_empty());
    }
}
