//! Latency recording with exact percentiles (spec §2.4: the targets are p95 values).
//!
//! Percentiles use the **nearest-rank** definition: the p-th percentile of `n` samples is the
//! sample at 1-based rank `ceil(p * n / 100)` in ascending order. The result is always a value
//! that was actually observed; nothing is interpolated or approximated by buckets.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Distribution summary of one measurement run, in the unit named by the owning
/// [`BenchResult`](crate::BenchResult) (spec §2.4).
///
/// An empty run has `count == 0` and every statistic `0.0`; [`compare`](crate::compare())
/// refuses such a summary instead of treating it as a perfect result.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    /// Number of samples summarised.
    pub count: u64,
    /// Smallest sample.
    pub min: f64,
    /// 50th percentile (nearest rank).
    pub p50: f64,
    /// 95th percentile (nearest rank).
    pub p95: f64,
    /// 99th percentile (nearest rank).
    pub p99: f64,
    /// Largest sample.
    pub max: f64,
    /// Arithmetic mean.
    pub mean: f64,
}

impl Summary {
    /// The summary of no samples.
    pub const EMPTY: Summary =
        Summary { count: 0, min: 0.0, p50: 0.0, p95: 0.0, p99: 0.0, max: 0.0, mean: 0.0 };

    /// Summarises arbitrary values (for example MB/s samples for the spec §2.4 throughput
    /// metrics). Values must be finite; `compare` rejects a summary that is not.
    #[must_use]
    pub fn from_values(values: &[f64]) -> Summary {
        if values.is_empty() {
            return Summary::EMPTY;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let sum: f64 = sorted.iter().sum();
        Summary {
            count: sorted.len() as u64,
            min: sorted[0],
            p50: sorted[nearest_rank_index(sorted.len(), 50)],
            p95: sorted[nearest_rank_index(sorted.len(), 95)],
            p99: sorted[nearest_rank_index(sorted.len(), 99)],
            max: sorted[sorted.len() - 1],
            mean: sum / sorted.len() as f64,
        }
    }

    /// Every statistic multiplied by `factor`; `count` is unchanged.
    ///
    /// Used to turn the summary of batch totals into a per-message summary (`1 / batch`).
    /// Order statistics commute with multiplication by a positive constant, so the scaled
    /// percentiles are exactly the percentiles of the scaled samples.
    #[must_use]
    pub fn scaled(self, factor: f64) -> Summary {
        Summary {
            count: self.count,
            min: self.min * factor,
            p50: self.p50 * factor,
            p95: self.p95 * factor,
            p99: self.p99 * factor,
            max: self.max * factor,
            mean: self.mean * factor,
        }
    }
}

/// Zero-based index of the nearest-rank `pct`-th percentile among `len` sorted samples.
///
/// `len` must be non-zero and `pct` in `1..=100`.
fn nearest_rank_index(len: usize, pct: u32) -> usize {
    // rank = ceil(pct * len / 100), computed in integers so that it is exact. u128 cannot
    // overflow for any `usize` length.
    let rank = (len as u128 * u128::from(pct)).div_ceil(100);
    // `1 <= rank <= len` for `1 <= pct <= 100` and `len >= 1`, so this fits and is in range.
    (rank as usize).saturating_sub(1).min(len - 1)
}

/// Records latency samples into storage allocated up front (spec §2.4 measurements).
///
/// * **No allocation while recording.** [`with_capacity`](Self::with_capacity) allocates
///   once; [`record`](Self::record) only writes into that storage, so the recorder does not
///   disturb the code it measures.
/// * **Overflow.** A sample recorded after the capacity is reached is *not stored*. It is
///   counted in [`dropped`](Self::dropped) and the summary keeps describing the first
///   `capacity` samples. A harness must treat `dropped() > 0` as a failed run: the tail it
///   wanted to measure may be in the samples that were lost.
/// * **Resolution.** Samples are stored as whole nanoseconds (`u64`, saturating at about
///   584 years). `f64` represents every such integer below 2^53 ns (about 104 days) exactly,
///   so the summary is exact for any realistic latency.
#[derive(Debug, Clone)]
pub struct LatencyRecorder {
    /// Nanosecond samples in arrival order. Never grows beyond `capacity`.
    samples: Vec<u64>,
    /// The fixed capacity requested at construction (`Vec` may over-allocate).
    capacity: usize,
    /// Samples offered after the recorder was full.
    dropped: u64,
}

impl LatencyRecorder {
    /// A recorder that stores at most `capacity` samples.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self { samples: Vec::with_capacity(capacity), capacity, dropped: 0 }
    }

    /// Stores one sample, or counts it as dropped when the recorder is full. Never allocates.
    #[inline]
    pub fn record(&mut self, d: Duration) {
        if self.samples.len() < self.capacity {
            // In range: `len < capacity <= Vec::capacity()`, so `push` does not reallocate.
            self.samples.push(u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    /// The maximum number of samples this recorder stores.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of samples stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// True when no sample is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Number of samples that arrived after the recorder was full and were not stored.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The stored samples in nanoseconds, in arrival order.
    #[must_use]
    pub fn samples(&self) -> &[u64] {
        &self.samples
    }

    /// Forgets all samples and the dropped count; keeps the storage.
    pub fn clear(&mut self) {
        self.samples.clear();
        self.dropped = 0;
    }

    /// Exact summary of the stored samples in **nanoseconds**. Allocates a sorted copy, so
    /// call it after the measurement, not inside it.
    #[must_use]
    pub fn summary(&self) -> Summary {
        if self.samples.is_empty() {
            return Summary::EMPTY;
        }
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let len = sorted.len();
        let sum: u128 = sorted.iter().map(|&ns| u128::from(ns)).sum();
        Summary {
            count: len as u64,
            min: sorted[0] as f64,
            p50: sorted[nearest_rank_index(len, 50)] as f64,
            p95: sorted[nearest_rank_index(len, 95)] as f64,
            p99: sorted[nearest_rank_index(len, 99)] as f64,
            max: sorted[len - 1] as f64,
            mean: sum as f64 / len as f64,
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn recorder_with(ns: &[u64]) -> LatencyRecorder {
        let mut rec = LatencyRecorder::with_capacity(ns.len());
        for &n in ns {
            rec.record(Duration::from_nanos(n));
        }
        rec
    }

    #[test]
    fn percentiles_are_exact_for_one_to_one_hundred() {
        // Shuffled on purpose: the recorder must not depend on arrival order.
        let mut values: Vec<u64> = (1..=100).collect();
        values.reverse();
        values.swap(3, 77);
        let s = recorder_with(&values).summary();
        assert_eq!(
            s,
            Summary {
                count: 100,
                min: 1.0,
                p50: 50.0,
                p95: 95.0,
                p99: 99.0,
                max: 100.0,
                mean: 50.5
            }
        );
    }

    #[test]
    fn nearest_rank_rounds_the_rank_up() {
        // n = 10: ranks ceil(5.0) = 5, ceil(9.5) = 10, ceil(9.9) = 10.
        let s = recorder_with(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 100]).summary();
        assert_eq!((s.p50, s.p95, s.p99), (50.0, 100.0, 100.0));
        // n = 20: ranks 10, 19, ceil(19.8) = 20.
        let values: Vec<u64> = (1..=20).collect();
        let s = recorder_with(&values).summary();
        assert_eq!((s.p50, s.p95, s.p99), (10.0, 19.0, 20.0));
        // n = 3: ranks ceil(1.5) = 2, ceil(2.85) = 3, ceil(2.97) = 3.
        let s = recorder_with(&[7, 8, 9]).summary();
        assert_eq!((s.p50, s.p95, s.p99), (8.0, 9.0, 9.0));
    }

    #[test]
    fn one_sample_is_every_statistic() {
        let s = recorder_with(&[1234]).summary();
        assert_eq!(
            s,
            Summary {
                count: 1,
                min: 1234.0,
                p50: 1234.0,
                p95: 1234.0,
                p99: 1234.0,
                max: 1234.0,
                mean: 1234.0
            }
        );
    }

    #[test]
    fn ties_report_the_tied_value() {
        // 96 samples of 5 ns and 4 of 9 ns: p50 and p95 fall in the run of fives (ranks 50
        // and 95), p99 (rank 99) in the nines.
        let mut values = vec![5u64; 96];
        values.extend([9u64; 4]);
        let s = recorder_with(&values).summary();
        assert_eq!((s.min, s.p50, s.p95, s.p99, s.max), (5.0, 5.0, 5.0, 9.0, 9.0));
        assert_eq!(s.mean, (96.0 * 5.0 + 4.0 * 9.0) / 100.0);

        let s = recorder_with(&[42; 1000]).summary();
        assert_eq!(
            (s.min, s.p50, s.p95, s.p99, s.max, s.mean),
            (42.0, 42.0, 42.0, 42.0, 42.0, 42.0)
        );
    }

    #[test]
    fn an_empty_recorder_has_the_empty_summary() {
        let rec = LatencyRecorder::with_capacity(8);
        assert!(rec.is_empty());
        assert_eq!(rec.summary(), Summary::EMPTY);
        assert_eq!(LatencyRecorder::with_capacity(0).summary().count, 0);
    }

    #[test]
    fn overflow_drops_later_samples_and_counts_them() {
        let mut rec = LatencyRecorder::with_capacity(3);
        for ns in [10, 20, 30, 1_000_000, 2_000_000] {
            rec.record(Duration::from_nanos(ns));
        }
        assert_eq!(rec.capacity(), 3);
        assert_eq!(rec.len(), 3);
        assert_eq!(rec.dropped(), 2);
        assert_eq!(rec.samples(), [10, 20, 30]);
        // The summary describes the stored samples only; the dropped ones are visible
        // through `dropped()`, never silently folded in.
        let s = rec.summary();
        assert_eq!((s.count, s.min, s.max), (3, 10.0, 30.0));

        rec.clear();
        assert_eq!((rec.len(), rec.dropped(), rec.capacity()), (0, 0, 3));
        rec.record(Duration::from_nanos(5));
        assert_eq!(rec.samples(), [5]);
    }

    #[test]
    fn a_zero_capacity_recorder_drops_everything() {
        let mut rec = LatencyRecorder::with_capacity(0);
        rec.record(Duration::from_nanos(1));
        assert_eq!((rec.len(), rec.dropped()), (0, 1));
    }

    #[test]
    fn recording_never_moves_or_grows_the_storage() {
        let mut rec = LatencyRecorder::with_capacity(1000);
        let ptr = rec.samples.as_ptr();
        let cap = rec.samples.capacity();
        for i in 0..1500u64 {
            rec.record(Duration::from_nanos(i));
        }
        assert_eq!(rec.samples.as_ptr(), ptr);
        assert_eq!(rec.samples.capacity(), cap);
        assert_eq!((rec.len(), rec.dropped()), (1000, 500));
    }

    #[test]
    fn durations_beyond_u64_nanoseconds_saturate() {
        let mut rec = LatencyRecorder::with_capacity(1);
        rec.record(Duration::MAX);
        assert_eq!(rec.samples(), [u64::MAX]);
    }

    #[test]
    fn sub_nanosecond_parts_are_truncated_not_rounded() {
        // Duration has nanosecond resolution, so this documents the unit, not a loss.
        let mut rec = LatencyRecorder::with_capacity(1);
        rec.record(Duration::new(1, 999_999_999));
        assert_eq!(rec.samples(), [1_999_999_999]);
    }

    #[test]
    fn from_values_matches_the_recorder_and_scaling_commutes() {
        let ns = [300u64, 100, 200, 500, 400];
        let from_recorder = recorder_with(&ns).summary();
        let as_f64: Vec<f64> = ns.iter().map(|&n| n as f64).collect();
        assert_eq!(Summary::from_values(&as_f64), from_recorder);

        let halved: Vec<f64> = as_f64.iter().map(|v| v * 0.5).collect();
        assert_eq!(Summary::from_values(&halved), from_recorder.scaled(0.5));
        assert_eq!(Summary::from_values(&[]), Summary::EMPTY);
    }

    /// The textbook nearest-rank definition, written independently of the implementation:
    /// the smallest sample such that at least `pct` percent of all samples are `<=` it.
    fn reference_percentile(samples: &[u64], pct: u64) -> u64 {
        let n = samples.len() as u64;
        let mut candidates: Vec<u64> = samples.to_vec();
        candidates.sort_unstable();
        for &candidate in &candidates {
            let at_or_below = samples.iter().filter(|&&s| s <= candidate).count() as u64;
            if at_or_below * 100 >= pct * n {
                return candidate;
            }
        }
        unreachable!("the maximum always satisfies the condition");
    }

    proptest! {
        #[test]
        fn summary_matches_the_reference_definition(
            samples in proptest::collection::vec(0u64..5_000, 1..300),
        ) {
            let s = recorder_with(&samples).summary();
            prop_assert_eq!(s.count, samples.len() as u64);
            prop_assert_eq!(s.min, *samples.iter().min().unwrap() as f64);
            prop_assert_eq!(s.max, *samples.iter().max().unwrap() as f64);
            prop_assert_eq!(s.p50, reference_percentile(&samples, 50) as f64);
            prop_assert_eq!(s.p95, reference_percentile(&samples, 95) as f64);
            prop_assert_eq!(s.p99, reference_percentile(&samples, 99) as f64);
            prop_assert!(s.min <= s.p50 && s.p50 <= s.p95 && s.p95 <= s.p99 && s.p99 <= s.max);
            prop_assert!(s.min <= s.mean && s.mean <= s.max);
            let exact_mean = samples.iter().sum::<u64>() as f64 / samples.len() as f64;
            prop_assert_eq!(s.mean, exact_mean);
        }

        #[test]
        fn summary_does_not_depend_on_arrival_order(
            samples in proptest::collection::vec(0u64..1_000, 1..100),
        ) {
            let mut reversed = samples.clone();
            reversed.reverse();
            prop_assert_eq!(recorder_with(&samples).summary(), recorder_with(&reversed).summary());
        }
    }
}
