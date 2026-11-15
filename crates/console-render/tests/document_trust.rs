//! What losing verification costs (WP M1-19 brief test 6; contract C-1.3; spec §14.3 Spike B
//! "no full-history pass per frame").
//!
//! `verification_lost` withdraws the "verified" label from every block. The model does that
//! once, when the op is applied, by one pass over its block table; it keeps no flag that a
//! frame would have to consult. So a frame afterwards must cost exactly what it cost before:
//! the same height-index nodes, the same block-table lookups, the same allocations. All
//! three are measured here on one view, before and after the op, through the public API
//! only. (`document_cost.rs` measures the frame against the size of the document.)

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Duration;

use console_domain::{BlockKind, DocumentId, Trust};
use console_protocol::pb;
use console_render::LayoutKey;
use console_render::document::{
    DeltaOutcome, DocumentView, Request, SyncState, VerificationLostReason, ViewLimits,
};

thread_local! {
    /// Bytes requested from the allocator by this thread.
    static BYTES: Cell<usize> = const { Cell::new(0) };
    /// Allocation calls made by this thread.
    static CALLS: Cell<usize> = const { Cell::new(0) };
}

/// The system allocator, counting what each thread asks for.
struct Counting;

fn count(bytes: usize) {
    // `try_with`: the allocator also runs while a thread is being torn down.
    let _ = BYTES.try_with(|total| total.set(total.get() + bytes));
    let _ = CALLS.try_with(|calls| calls.set(calls.get() + 1));
}

// SAFETY: every method forwards to `System` with the arguments it was given, so `System`'s
// guarantees are this allocator's. The counters are thread-local cells with constant
// initializers and no destructor: touching them neither allocates nor unwinds.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` was returned by `System` for `layout` (see `alloc` and `realloc`).
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size.saturating_sub(layout.size()));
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
const BLOCKS: u64 = 50_000;

fn id_bytes(n: u64) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    bytes[6] = 0x70; // UUID version 7
    bytes[8..].copy_from_slice(&n.to_be_bytes());
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    bytes
}

fn document() -> DocumentId {
    DocumentId::from_bytes(&id_bytes(u64::MAX)).expect("a well-formed UUIDv7")
}

/// A finished, verified block.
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

/// A view of a document of `blocks` verified blocks, scrolled to its middle, with every
/// visible row loaded and every request answered.
fn settled_view(blocks: u64) -> DocumentView {
    let key = LayoutKey { width_cols: COLS, metrics: 1 };
    let mut view = DocumentView::new(document(), COLS, ROW, key, ViewLimits::default());
    view.set_viewport_height(30 * ROW);
    let response = pb::DocumentSubscribeResponse {
        snapshot: true,
        resume_seq: 1,
        blocks: (0..blocks).map(info).collect(),
        more: false,
        alt_screen: None,
        page: 0,
        total_blocks: blocks,
    };
    view.apply_subscribe(&response).expect("a valid snapshot");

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

/// What one frame costs, and what it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cost {
    node_visits: u64,
    block_visits: u64,
    allocated_bytes: usize,
    allocations: usize,
    visible_blocks: usize,
    loaded_rows: usize,
    /// Blocks the frame shows as verified.
    verified: usize,
}

/// Measures the cheapest of a few identical frames, after scrolling by one row each time so
/// that the frame is not a repeat of the previous one. A frame of a settled view asks for
/// nothing.
fn frame_cost(view: &mut DocumentView) -> Cost {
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
            verified: plan.visible.iter().filter(|s| s.block.trust == Trust::Verified).count(),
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

fn lost(seq: u64) -> pb::DocumentDelta {
    let reason = pb::VerificationLostReason::ConflictingHello as i32;
    let op = pb::document_op::Op::VerificationLost(pb::VerificationLost { reason });
    pb::DocumentDelta {
        document_id: document().to_bytes().to_vec(),
        seq,
        ops: vec![pb::DocumentOp { op: Some(op) }],
    }
}

#[test]
fn a_frame_costs_the_same_after_verification_is_lost() {
    let mut view = settled_view(BLOCKS);
    let before = frame_cost(&mut view);
    assert!(before.visible_blocks >= 20 && before.verified == before.visible_blocks);
    let anchor = *view.viewport();

    // The op is applied by one pass over the block table, without touching the height index.
    view.index().reset_node_visits();
    view.reset_block_visits();
    assert_eq!(view.apply_delta(&lost(2)), Ok(DeltaOutcome::Applied));
    assert_eq!(view.block_visits(), BLOCKS, "one pass over the blocks");
    assert_eq!(view.index().node_visits(), 0);
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::ConflictingHello));
    assert_eq!(view.trust_epoch(), 1);
    assert_eq!(view.sync_state(), SyncState::Live);
    assert_eq!(*view.viewport(), anchor);
    let verified = (0..BLOCKS as usize)
        .filter(|at| view.block_at(*at).is_none_or(|block| block.trust == Trust::Verified))
        .count();
    assert_eq!(verified, 0, "every label is withdrawn, in the window and far outside it");

    // Said again, it costs nothing that grows with the document.
    view.reset_block_visits();
    assert_eq!(view.apply_delta(&lost(3)), Ok(DeltaOutcome::Applied));
    assert_eq!(view.block_visits(), 0);

    // The frame: the same work as before, now showing no verified block. (`frame_cost`
    // asserts that it asks for nothing.)
    let after = frame_cost(&mut view);
    eprintln!("before: {before:?}");
    eprintln!("after:  {after:?}");
    assert_eq!(after, Cost { verified: 0, ..before });
    assert_eq!(view.stats().trust_clamped, 0);
}
