//! Head and tail previews for auto-collapsed blocks (spec §4.6).

use std::ops::Range;

/// Rows to render for an auto-collapsed block (spec §4.6: "Very large outputs collapse
/// automatically beyond 5,000 rows, showing a head and tail preview").
///
/// Returns `None` when `total_rows <= limit`: the block is shown in full. Otherwise returns
/// the `(head, tail)` row ranges to show. The ranges never overlap, never exceed
/// `total_rows`, and are in document order (`head.end <= tail.start`). When `head + tail`
/// covers the whole block the tail is shortened, so every row appears exactly once.
///
/// The rows hidden between the two previews are `head.end..tail.start`.
#[must_use]
pub fn collapsed_rows(
    total_rows: u64,
    limit: u64,
    head: u64,
    tail: u64,
) -> Option<(Range<u64>, Range<u64>)> {
    if total_rows <= limit {
        return None;
    }
    let head_end = head.min(total_rows);
    let tail_start = total_rows.saturating_sub(tail).max(head_end);
    Some((0..head_end, tail_start..total_rows))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::collapsed_rows;

    #[test]
    fn at_or_below_the_limit_is_not_collapsed() {
        assert_eq!(collapsed_rows(0, 5_000, 100, 100), None);
        assert_eq!(collapsed_rows(4_999, 5_000, 100, 100), None);
        assert_eq!(collapsed_rows(5_000, 5_000, 100, 100), None);
    }

    #[test]
    fn above_the_limit_shows_head_and_tail() {
        assert_eq!(collapsed_rows(5_001, 5_000, 100, 50), Some((0..100, 4_951..5_001)));
        assert_eq!(collapsed_rows(1_000_000, 5_000, 20, 20), Some((0..20, 999_980..1_000_000)));
    }

    #[test]
    fn previews_larger_than_the_block_do_not_overlap() {
        // head + tail cover more than the block: every row is shown exactly once.
        assert_eq!(collapsed_rows(15, 10, 20, 20), Some((0..15, 15..15)));
        assert_eq!(collapsed_rows(15, 10, 10, 10), Some((0..10, 10..15)));
        assert_eq!(collapsed_rows(15, 10, 0, 0), Some((0..0, 15..15)));
        assert_eq!(
            collapsed_rows(u64::MAX, 10, u64::MAX, u64::MAX),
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
            match collapsed_rows(total, limit, head, tail) {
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
                    // Nothing is hidden unless the previews are too small to cover the block.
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
