//! Per-frame cost of the document model on a large document (WP M1-10 brief test 9; spec
//! §5.6 "the GUI never needs a whole history in memory", §14.3 Spike B "no full-history
//! pass per frame").
//!
//! A frame over a 100,000-block document must visit O(log n) height-index nodes plus the
//! visible blocks, and must allocate nothing proportional to the document. Both are measured,
//! not assumed: node visits with the index's own counter, allocations with a counting global
//! allocator, each compared with the same frame over a 1,000-block document.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Duration;

use console_domain::{BlockKind, DocumentId};
use console_protocol::pb;
use console_render::LayoutKey;
use console_render::document::{DocumentView, Request, ViewLimits};

thread_local! {
    /// Bytes requested from the allocator by this thread.
    static BYTES: Cell<usize> = const { Cell::new(0) };
    /// Allocation calls made by this thread.
    static CALLS: Cell<usize> = const { Cell::new(0) };
    /// Bytes this thread holds: requested minus returned.
    static HELD: Cell<isize> = const { Cell::new(0) };
}

/// The system allocator, counting what each thread asks for.
struct Counting;

fn count(bytes: usize) {
    // `try_with`: the allocator also runs while a thread is being torn down.
    let _ = BYTES.try_with(|total| total.set(total.get() + bytes));
    let _ = CALLS.try_with(|calls| calls.set(calls.get() + 1));
}

fn hold(bytes: isize) {
    let _ = HELD.try_with(|held| held.set(held.get() + bytes));
}

// SAFETY: every method forwards to `System` with the arguments it was given, so `System`'s
// guarantees are this allocator's. The counters are thread-local cells with constant
// initializers and no destructor: touching them neither allocates nor unwinds.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        hold(layout.size() as isize);
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        hold(-(layout.size() as isize));
        // SAFETY: `ptr` was returned by `System` for `layout` (see `alloc` and `realloc`).
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size.saturating_sub(layout.size()));
        hold(new_size as isize - layout.size() as isize);
        // SAFETY: `ptr` was returned by `System` for `layout`; the caller upholds the rest
        // of `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The cost of a frame does not depend on the time.
const T0: Duration = Duration::ZERO;
const ROW: u64 = 20;
const COLS: u32 = 120;
const ROWS_PER_BLOCK: u64 = 3;

fn id_bytes(n: u64) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    bytes[6] = 0x70; // UUID version 7
    bytes[8..].copy_from_slice(&n.to_be_bytes());
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    bytes
}

fn info(n: u64) -> pb::BlockInfo {
    pb::BlockInfo {
        block_id: id_bytes(n).to_vec(),
        parent_id: Vec::new(),
        kind: BlockKind::TerminalOutput.id().to_owned(),
        schema_version: 1,
        trust: pb::Trust::Verified as i32,
        lifecycle: pb::BlockLifecycle::Finished as i32,
        created_ms: n,
        updated_ms: n,
        revision: 1,
        line_count: ROWS_PER_BLOCK,
        row_count: ROWS_PER_BLOCK,
        command: None,
        cursor: None,
        fallback_text: None,
    }
}

/// A view of a document of `blocks` blocks, scrolled to its middle, with every visible row
/// loaded and every request answered: the state between two frames of a quiet session.
fn settled_view(blocks: u64) -> DocumentView {
    let document = DocumentId::from_bytes(&id_bytes(u64::MAX)).expect("a well-formed UUIDv7");
    let key = LayoutKey { width_cols: COLS, metrics: 1 };
    let mut view = DocumentView::new(document, COLS, ROW, key, ViewLimits::default());
    view.set_viewport_height(30 * ROW);

    // The snapshot arrives in pages, as it would over frames of bounded size.
    let numbers: Vec<u64> = (0..blocks).collect();
    let mut pages = numbers.chunks(8_192).enumerate().peekable();
    while let Some((number, page)) = pages.next() {
        let response = pb::DocumentSubscribeResponse {
            snapshot: true,
            resume_seq: 1,
            blocks: page.iter().map(|n| info(*n)).collect(),
            more: pages.peek().is_some(),
            alt_screen: None,
            page: number as u32,
            total_blocks: blocks,
        };
        view.apply_subscribe(&response).expect("a valid snapshot page");
    }
    assert_eq!(view.block_count() as u64, blocks);

    view.scroll_to_offset(blocks / 2 * ROWS_PER_BLOCK * ROW + ROW);
    for _ in 0..64 {
        let requests = view.frame(T0, 15 * ROW).requests;
        if requests.is_empty() {
            return view;
        }
        for request in requests {
            let Request::FetchRows(fetch) = request else { continue };
            let rows = (fetch.first_row..ROWS_PER_BLOCK)
                .map(|row| pb::Row {
                    text: format!("row {row}"),
                    runs: Vec::new(),
                    soft_wrapped: false,
                })
                .collect();
            let response = pb::BlockRowsResponse {
                revision: 1,
                row_count: ROWS_PER_BLOCK,
                first_row: fetch.first_row,
                rows,
            };
            view.apply_rows(T0, &fetch, &response).expect("a valid row response");
        }
    }
    panic!("the view never stopped asking");
}

/// What one frame costs.
#[derive(Debug, Clone, Copy)]
struct Cost {
    node_visits: u64,
    block_visits: u64,
    allocated_bytes: usize,
    allocations: usize,
    visible_blocks: usize,
    loaded_rows: usize,
    depth: usize,
}

/// Measures the cheapest of a few identical frames, after scrolling by one row each time so
/// that the frame is not a repeat of the previous one.
fn frame_cost(view: &mut DocumentView) -> Cost {
    let depth = view.index().depth();
    let mut best: Option<Cost> = None;
    for step in 0..4 {
        view.scroll_by(if step % 2 == 0 { ROW as i64 } else { -(ROW as i64) });
        view.index().reset_node_visits();
        view.reset_block_visits();
        let (bytes, calls) = (BYTES.get(), CALLS.get());
        let plan = view.frame(T0, 15 * ROW);
        let cost = Cost {
            node_visits: 0,
            block_visits: 0,
            allocated_bytes: BYTES.get() - bytes,
            allocations: CALLS.get() - calls,
            visible_blocks: plan.visible.len(),
            loaded_rows: plan.visible.iter().map(|shown| shown.loaded.len()).sum(),
            depth,
        };
        assert!(plan.requests.is_empty(), "a settled view asks for nothing: {:?}", plan.requests);
        drop(plan);
        let cost = Cost {
            node_visits: view.index().node_visits(),
            block_visits: view.block_visits(),
            ..cost
        };
        if best.is_none_or(|best| cost.allocated_bytes < best.allocated_bytes) {
            best = Some(cost);
        }
    }
    best.expect("four frames were measured")
}

#[test]
fn a_frame_costs_the_visible_blocks_plus_log_n() {
    let mut small_view = settled_view(1_000);
    let mut large_view = settled_view(100_000);
    let (small, large) = (frame_cost(&mut small_view), frame_cost(&mut large_view));
    eprintln!("1,000 blocks:   {small:?}");
    eprintln!("100,000 blocks: {large:?}");

    // The same frame in both documents: 30 rows of viewport plus 15 of overdraw on each
    // side, in blocks of 3 rows.
    assert_eq!(large.visible_blocks, small.visible_blocks);
    assert!((20..=22).contains(&large.visible_blocks), "{} blocks", large.visible_blocks);
    assert_eq!(large.loaded_rows, small.loaded_rows);
    assert!(large.loaded_rows >= 60);

    // Height-index nodes: a fixed number of root-to-leaf walks plus the visible blocks. A
    // pass over the history would visit thousands of nodes (the index of 100,000 blocks has
    // over 3,000 leaves).
    assert!(large.depth > small.depth);
    let walks = 8;
    let bound = (walks * 2 * large.depth + 2 * large.visible_blocks) as u64;
    assert!(large.node_visits <= bound, "{} node visits, bound {bound}", large.node_visits);
    let extra_levels = (large.depth - small.depth) as u64;
    assert!(
        large.node_visits <= small.node_visits + walks as u64 * 2 * extra_levels,
        "{} visits for 100,000 blocks against {} for 1,000",
        large.node_visits,
        small.node_visits
    );

    // Block metadata: the block table is the other structure as large as the document. Every
    // access to it is counted, an iteration once per block it yields, so a pass over the
    // history shows here even if it allocates nothing. A frame looks each visible block up a
    // fixed number of times and no other block at all.
    assert_eq!(large.block_visits, small.block_visits);
    assert!(
        large.block_visits <= 2 * large.visible_blocks as u64,
        "{} block-table visits for {} visible blocks",
        large.block_visits,
        large.visible_blocks
    );

    // Allocations: the frame's own lists (visible blocks, their rows). Nothing in them
    // depends on the size of the document, so 100 times the blocks cost the same.
    assert_eq!(large.allocations, small.allocations);
    assert!(
        large.allocated_bytes <= small.allocated_bytes + 64,
        "{} bytes for 100,000 blocks against {} for 1,000",
        large.allocated_bytes,
        small.allocated_bytes
    );
    assert!(large.allocated_bytes < 32 * 1024, "{} bytes per frame", large.allocated_bytes);
    // And the rows in memory are those near the viewport, not the document's (spec §5.6).
    assert_eq!(large_view.row_cache_bytes(), small_view.row_cache_bytes());
    assert!(large_view.row_cache_bytes() < 64 * 1024);
}

/// What the view holds for a block it has never shown: metadata and its height-index entry,
/// no rows. Measured so that the cost of a long history is a known number (spec §5.6).
#[test]
fn a_block_that_is_not_on_screen_costs_metadata_only() {
    let blocks = 100_000;
    let before = HELD.get();
    let view = settled_view(blocks);
    let held = (HELD.get() - before) as u64;
    let per_block = held / blocks;
    eprintln!(
        "{blocks} blocks: {held} bytes held, {per_block} bytes per block, {} bytes of rows",
        view.row_cache_bytes()
    );
    assert!(per_block < 512, "{per_block} bytes per block");
    assert!(view.row_cache_bytes() < 64 * 1024);
}
