//! `read_json` holds a large input of many small values in a bounded multiple of its size, and
//! holds no table of keys per small object (spec §9.2, §12.2: what `console show` reads is
//! untrusted).
//!
//! It has its own test binary, with one test, because it installs a global allocator that counts
//! what the whole process allocates.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use console_crop::table::{MAX_JSON_VALUES, ReadError, read_json};

/// Bytes allocated now, the most there were since the last reset, and calls to `alloc`.
static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct CountingAllocator;

impl CountingAllocator {
    fn grew(bytes: usize) {
        let now = CURRENT.fetch_add(bytes, Ordering::Relaxed) + bytes;
        PEAK.fetch_max(now, Ordering::Relaxed);
    }
}

// SAFETY: every method forwards its arguments unchanged to `System`, which upholds the
// `GlobalAlloc` contract; the counters neither allocate nor unwind.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        Self::grew(layout.size());
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        Self::grew(layout.size());
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract for `layout`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // The old block and the new one may both be held while the contents move.
        Self::grew(new_size);
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller guarantees `ptr` was allocated by this allocator (that is, by
        // `System`) with `layout`, and that `new_size` is valid for it.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller guarantees `ptr` was allocated by this allocator (that is, by
        // `System`) with `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// The size of the inputs: the most `console show` reads.
const INPUT: usize = 16 * 1024 * 1024;

/// What the peak of memory may be, as a multiple of the input.
const MULTIPLE: usize = 16;

/// `read_json` of `text`: its result, the most memory it held at once beyond what was held
/// before, and the allocations it made.
fn measured(text: &str) -> (Result<console_crop::table::Table, ReadError>, usize, usize) {
    let before = CURRENT.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let calls = ALLOCATIONS.load(Ordering::Relaxed);
    let result = read_json(text);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    (result, peak, ALLOCATIONS.load(Ordering::Relaxed) - calls)
}

/// `[` the `item`, repeated with commas until the text is `INPUT` bytes long, `]`.
fn array_of(item: &str) -> String {
    let mut text = String::with_capacity(INPUT + item.len() + 2);
    text.push('[');
    while text.len() + item.len() + 2 < INPUT {
        text.push_str(item);
        text.push(',');
    }
    text.push_str(item);
    text.push(']');
    text
}

#[test]
fn a_large_input_of_small_values_stays_within_a_small_multiple_of_its_size() {
    // Millions of one-key objects: more values than a reader takes, so it stops at the cap.
    let objects = array_of(r#"{"a":1}"#);
    let (result, peak, allocations) = measured(&objects);
    assert_eq!(result, Err(ReadError::TooManyValues));
    assert!(peak <= MULTIPLE * INPUT, "objects: {peak} bytes for {INPUT}");
    // Each object is its list of entries and its key, and no table of keys: with one, there
    // would be two more allocations for each.
    let held = MAX_JSON_VALUES / 2;
    assert!(allocations <= 3 * held, "objects: {allocations} allocations for {held} objects");

    // Millions of empty arrays.
    let arrays = array_of("[]");
    let (result, peak, _) = measured(&arrays);
    assert_eq!(result, Err(ReadError::TooManyValues));
    assert!(peak <= MULTIPLE * INPUT, "arrays: {peak} bytes for {INPUT}");

    // Small strings in an array: values within the cap.
    let strings = array_of(r#""abcdefgh""#);
    let (result, peak, _) = measured(&strings);
    assert_eq!(result, Err(ReadError::TooManyRows));
    assert!(peak <= MULTIPLE * INPUT, "strings: {peak} bytes for {INPUT}");

    // Objects of a few keys and longer values, within the cap and the rows a table has: the
    // table made of them too.
    let rows = array_of(
        r#"{"name":"abcdefghijklmnopqrst","size":12345,"kind":"file","note":"abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz"}"#,
    );
    let (result, peak, _) = measured(&rows);
    let table = result.expect("a table of objects");
    assert_eq!(table.columns.len(), 4);
    assert!(peak <= MULTIPLE * INPUT, "rows: {peak} bytes for {INPUT}");
}
