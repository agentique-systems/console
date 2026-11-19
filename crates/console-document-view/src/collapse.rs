//! Head and tail previews for auto-collapsed cells (spec §3.4).

use std::ops::Range;

/// Lines to render for an auto-collapsed cell (spec §3.4: "Large output collapses
/// automatically beyond 2,000 lines, showing the head and tail with a 'show all' control").
///
/// Returns `None` when `total_lines <= limit`: the cell is shown in full. Otherwise returns
/// the `(head, tail)` row ranges to show. The ranges never overlap, never exceed
/// `total_lines`, and are in document order (`head.end <= tail.start`). When `head + tail`
/// covers the whole cell the tail is shortened, so every row appears exactly once.
///
/// The rows hidden between the two previews are `head.end..tail.start`.
#[must_use]
pub fn collapsed_lines(
    total_lines: u64,
    limit: u64,
    head: u64,
    tail: u64,
) -> Option<(Range<u64>, Range<u64>)> {
    if total_lines <= limit {
        return None;
    }
    let head_end = head.min(total_lines);
    let tail_start = total_lines.saturating_sub(tail).max(head_end);
    Some((0..head_end, tail_start..total_lines))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::collapsed_lines;

    #[test]
    fn at_or_below_the_limit_is_not_collapsed() {
        assert_eq!(collapsed_lines(0, 2_000, 100, 100), None);
        assert_eq!(collapsed_lines(1_999, 2_000, 100, 100), None);
        assert_eq!(collapsed_lines(2_000, 2_000, 100, 100), None);
    }

    #[test]
    fn above_the_limit_shows_head_and_tail() {
        assert_eq!(collapsed_lines(2_001, 2_000, 100, 50), Some((0..100, 1_951..2_001)));
        assert_eq!(collapsed_lines(1_000_000, 2_000, 20, 20), Some((0..20, 999_980..1_000_000)));
    }

    #[test]
    fn previews_larger_than_the_cell_do_not_overlap() {
        // head + tail cover more than the cell: every row is shown exactly once.
        assert_eq!(collapsed_lines(15, 10, 20, 20), Some((0..15, 15..15)));
        assert_eq!(collapsed_lines(15, 10, 10, 10), Some((0..10, 10..15)));
        assert_eq!(collapsed_lines(15, 10, 0, 0), Some((0..0, 15..15)));
        assert_eq!(
            collapsed_lines(u64::MAX, 10, u64::MAX, u64::MAX),
            Some((0..u64::MAX, u64::MAX..u64::MAX))
        );
    }

    proptest! {
        #[test]
        fn ranges_never_overlap_and_never_exceed_the_total(
            total in any::<u64>(),
            limit in any::<u64>(),
            head in any::<u64>(),
            tail in any::<u64>(),
        ) {
            match collapsed_lines(total, limit, head, tail) {
                None => prop_assert!(total <= limit),
                Some((h, t)) => {
                    prop_assert!(total > limit);
                    prop_assert_eq!(h.start, 0);
                    prop_assert!(h.start <= h.end);
                    prop_assert!(h.end <= t.start, "head and tail overlap");
                    prop_assert!(t.start <= t.end);
                    prop_assert_eq!(t.end, total);
                    prop_assert!(h.end - h.start <= head);
                    prop_assert!(t.end - t.start <= tail);
                    // Nothing is hidden unless the previews are too small to cover the cell.
                    if head.saturating_add(tail) >= total {
                        prop_assert_eq!(h.end, t.start);
                    } else {
                        prop_assert_eq!(h.end - h.start, head);
                        prop_assert_eq!(t.end - t.start, tail);
                    }
                }
            }
        }
    }
}
