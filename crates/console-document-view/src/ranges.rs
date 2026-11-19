//! A set of `u64` ranges kept sorted and merged: which lines were counted, which are being
//! fetched.

use std::ops::Range;

/// Sorted, non-overlapping, non-adjacent ranges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RangeSet {
    ranges: Vec<Range<u64>>,
}

impl RangeSet {
    /// Adds `range`, merging whatever it touches.
    pub(crate) fn insert(&mut self, range: Range<u64>) {
        if range.is_empty() {
            return;
        }
        let first = self.ranges.partition_point(|r| r.end < range.start);
        let last = self.ranges.partition_point(|r| r.start <= range.end);
        let mut merged = range;
        if first < last {
            merged.start = merged.start.min(self.ranges[first].start);
            merged.end = merged.end.max(self.ranges[last - 1].end);
        }
        self.ranges.splice(first..last, [merged]);
    }

    /// Removes `range` from the set.
    pub(crate) fn remove(&mut self, range: &Range<u64>) {
        if range.is_empty() {
            return;
        }
        let mut kept = Vec::with_capacity(self.ranges.len() + 1);
        for r in &self.ranges {
            if r.end <= range.start || r.start >= range.end {
                kept.push(r.clone());
                continue;
            }
            if r.start < range.start {
                kept.push(r.start..range.start);
            }
            if r.end > range.end {
                kept.push(range.end..r.end);
            }
        }
        self.ranges = kept;
    }

    /// True when every value of `range` is in the set (an empty range always is).
    pub(crate) fn covers(&self, range: &Range<u64>) -> bool {
        if range.is_empty() {
            return true;
        }
        let at = self.ranges.partition_point(|r| r.end <= range.start);
        self.ranges.get(at).is_some_and(|r| r.start <= range.start && r.end >= range.end)
    }

    /// The parts of `range` that are not in the set, in order.
    pub(crate) fn gaps(&self, range: &Range<u64>) -> Vec<Range<u64>> {
        let mut gaps = Vec::new();
        let mut next = range.start;
        let from = self.ranges.partition_point(|r| r.end <= range.start);
        for r in &self.ranges[from..] {
            if r.start >= range.end {
                break;
            }
            if r.start > next {
                gaps.push(next..r.start);
            }
            next = next.max(r.end);
        }
        if next < range.end {
            gaps.push(next..range.end);
        }
        gaps
    }

    /// True when the set holds nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::RangeSet;

    #[test]
    fn insert_merges_overlapping_and_adjacent_ranges() {
        let mut set = RangeSet::default();
        set.insert(10..20);
        set.insert(30..40);
        set.insert(20..30);
        assert_eq!(set.ranges, vec![10..40]);
        set.insert(0..5);
        set.insert(2..12);
        assert_eq!(set.ranges, vec![0..40]);
    }

    #[test]
    fn gaps_are_the_parts_not_covered() {
        let mut set = RangeSet::default();
        set.insert(10..20);
        set.insert(30..40);
        assert_eq!(set.gaps(&(0..50)), vec![0..10, 20..30, 40..50]);
        assert_eq!(set.gaps(&(12..18)), Vec::<std::ops::Range<u64>>::new());
        assert_eq!(set.gaps(&(15..35)), vec![20..30]);
        assert!(set.covers(&(12..18)));
        assert!(!set.covers(&(15..35)));
        assert!(set.covers(&(7..7)));
    }

    #[test]
    fn remove_splits_ranges() {
        let mut set = RangeSet::default();
        set.insert(0..100);
        set.remove(&(40..60));
        assert_eq!(set.ranges, vec![0..40, 60..100]);
        set.remove(&(0..40));
        set.remove(&(90..200));
        assert_eq!(set.ranges, vec![60..90]);
    }

    proptest! {
        #[test]
        fn matches_a_bitmap(ops in prop::collection::vec((any::<bool>(), 0u64..60, 0u64..20), 0..40)) {
            let mut set = RangeSet::default();
            let mut bits = [false; 100];
            for (add, start, len) in ops {
                let range = start..start + len;
                if add { set.insert(range.clone()); } else { set.remove(&range); }
                for i in range { bits[i as usize] = add; }
            }
            for window in [0u64..100, 10..30, 55..56, 70..70] {
                let missing: Vec<u64> = window.clone().filter(|&i| !bits[i as usize]).collect();
                let from_gaps: Vec<u64> = set.gaps(&window).into_iter().flatten().collect();
                prop_assert_eq!(&missing, &from_gaps);
                prop_assert_eq!(set.covers(&window), missing.is_empty());
            }
            // Invariant: sorted, non-empty, and separated.
            for pair in set.ranges.windows(2) {
                prop_assert!(pair[0].end < pair[1].start);
            }
        }
    }
}
