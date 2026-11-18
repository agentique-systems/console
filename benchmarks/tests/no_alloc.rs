//! `LatencyRecorder::record` must not allocate (WP M0-08 brief: "fixed capacity, no
//! allocation while recording"): an allocation inside a measured loop would add its own
//! latency to the samples the spec §1.5 gates are judged on.
//!
//! The check counts allocator calls made by the test thread. It has its own test binary
//! because it installs a global allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Duration;

use console_benchmarks::LatencyRecorder;

thread_local! {
    /// Allocator calls (alloc, zeroed alloc, realloc) made by the current thread.
    /// `const` initialisation: accessing it never allocates.
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

struct CountingAllocator;

impl CountingAllocator {
    fn count() {
        // `try_with`: the counter may already be gone while a thread is shutting down.
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
    }
}

// SAFETY: every method forwards its arguments unchanged to `System`, which upholds the
// `GlobalAlloc` contract; the counter update neither allocates nor unwinds.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        Self::count();
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        Self::count();
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract for `layout`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        Self::count();
        // SAFETY: the caller guarantees `ptr` was allocated by this allocator (that is, by
        // `System`) with `layout`, and that `new_size` is valid for it.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller guarantees `ptr` was allocated by this allocator (that is, by
        // `System`) with `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

#[test]
fn the_counter_sees_allocations() {
    // Guards the test below against a counter that never counts.
    let before = allocations();
    let v: Vec<u64> = Vec::with_capacity(std::hint::black_box(64));
    assert!(allocations() > before);
    drop(v);
}

#[test]
fn record_does_not_allocate_before_or_after_the_recorder_is_full() {
    let mut recorder = LatencyRecorder::with_capacity(10_000);

    let before = allocations();
    // Fill it, then overflow it by half.
    for i in 0..15_000u64 {
        recorder.record(Duration::from_nanos(i));
    }
    let during = allocations() - before;

    assert_eq!(during, 0, "record() allocated {during} time(s)");
    assert_eq!(recorder.len(), 10_000);
    assert_eq!(recorder.dropped(), 5_000);

    // The summary is allowed to allocate (it sorts a copy); it must still be right.
    let summary = recorder.summary();
    assert!(allocations() > before);
    assert_eq!((summary.count, summary.min, summary.max), (10_000, 0.0, 9_999.0));
    assert_eq!((summary.p50, summary.p95, summary.p99), (4_999.0, 9_499.0, 9_899.0));
}
