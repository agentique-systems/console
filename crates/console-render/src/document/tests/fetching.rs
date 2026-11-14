//! Fetch damping and pinning (review finding 2; spec §13.1, M-07): a view with nothing new
//! to show asks for nothing, whatever went wrong with its last request, and never evicts
//! the rows it is showing.

use super::*;

/// A view of one block of 8 rows (one chunk), and its request for them.
fn asked() -> (DocumentView, pb::BlockRowsRequest) {
    let mut view = subscribed(0, vec![info(1, 8)]);
    let request = fetches(&view.frame(0).requests).remove(0);
    assert_eq!((request.first_row, request.max_rows), (0, 8));
    (view, request)
}

/// Frames a view stays quiet after a fruitless fetch: one less than the first wait.
const QUIET: u64 = FETCH_RETRY_BASE_FRAMES - 1;

// ---- quiescence: one test per way a fetch can bring nothing -------------------------------

#[test]
fn a_failed_fetch_is_not_repeated_every_frame() {
    let (mut view, request) = asked();
    view.fetch_failed(&request);
    assert_eq!(view.inflight_fetches(), 0, "the slot is free");
    assert!(idle(&mut view, QUIET).is_empty());
    assert_eq!(view.stats().fruitless_fetches, 1);
}

#[test]
fn an_empty_response_is_not_followed_by_the_same_request_every_frame() {
    let (mut view, request) = asked();
    let nothing = pb::BlockRowsResponse { revision: 1, row_count: 8, first_row: 0, rows: vec![] };
    view.apply_rows(&request, &nothing).unwrap();
    assert!(idle(&mut view, QUIET).is_empty());
    assert_eq!(view.stats().fruitless_fetches, 1);
}

#[test]
fn a_response_with_other_rows_is_refused_and_not_asked_for_again_every_frame() {
    let (mut view, request) = asked();
    let mut elsewhere = answer(1, 1, 8, &request);
    elsewhere.first_row = 3;
    elsewhere.rows.truncate(5);
    let error = view.apply_rows(&request, &elsewhere);
    assert_eq!(error, Err(ViewError::UnrequestedRows { asked: 0, got: 3 }));
    assert_eq!(view.row_cache_bytes(), 0, "rows that were not asked for are not stored");
    assert!(idle(&mut view, QUIET).is_empty());

    // More rows than asked for, and rows past the stated count, likewise.
    let (mut view, request) = asked();
    let mut too_many = answer(1, 1, 9, &request);
    too_many.rows.push(row("extra"));
    assert!(view.apply_rows(&request, &too_many).is_err());
    assert!(idle(&mut view, QUIET).is_empty());
}

#[test]
fn a_response_of_another_revision_is_not_asked_for_again_every_frame() {
    // The block did not change; the daemon just answers for a revision the view never saw.
    let (mut view, request) = asked();
    view.apply_rows(&request, &answer(1, 7, 8, &request)).unwrap();
    assert_eq!(view.row_cache_bytes(), 0);
    assert_eq!(view.stats().discarded_fetches, 1);
    assert!(idle(&mut view, QUIET).is_empty());
}

#[test]
fn visible_rows_larger_than_the_cache_stay_loaded_and_are_not_asked_for_again() {
    // A budget of 100 bytes: less than a single chunk.
    let mut view = view_with(ViewLimits { row_cache_bytes: 100, ..limits() });
    view.apply_subscribe(&snapshot(0, vec![info(1, 30), info(2, 30)])).unwrap();
    view.scroll_to_offset(0);
    assert_eq!(load_all(&mut view, &[(1, 30), (2, 30)]), 2, "two chunks hold rows 0..10");
    assert_eq!(view.frame(0).visible[0].loaded.len(), 10, "everything on screen is in memory");
    assert!(idle(&mut view, 100).is_empty(), "and nothing is asked for again");

    // The diagnostic says so: the cache is over its budget by exactly what is on screen.
    let memory = view.memory();
    assert!(memory.row_cache_bytes > 100);
    assert_eq!(memory.row_cache_bytes, memory.row_cache_pinned_bytes);
    assert!(view.stats().frames_over_budget > 100);
    assert_eq!(view.stats().evicted_chunks, 0);
    view.validate().unwrap();

    // The budget still applies to everything else: scrolling on drops what left the screen.
    view.scroll_to_offset(35 * ROW);
    load_all(&mut view, &[(1, 30), (2, 30)]);
    assert_eq!(view.row(bid(1), 0), None);
    assert_eq!(view.frame(0).visible[0].loaded.len(), 10);
    let memory = view.memory();
    assert_eq!(memory.row_cache_bytes, memory.row_cache_pinned_bytes);
    assert!(view.stats().evicted_chunks >= 2);
    view.validate().unwrap();
}

// ---- when a fruitless fetch is tried again ------------------------------------------------

#[test]
fn a_fruitless_fetch_is_retried_after_a_wait_that_doubles_up_to_a_cap() {
    let (mut view, request) = asked();
    view.fetch_failed(&request);
    let mut waits = Vec::new();
    for _ in 0..9 {
        let mut waited = 0;
        let retry = loop {
            waited += 1;
            let mut requests = fetches(&view.frame(0).requests);
            if let Some(retry) = requests.pop() {
                break retry;
            }
            assert!(waited <= FETCH_RETRY_MAX_FRAMES, "never asked again");
        };
        assert_eq!(retry, request, "the same rows");
        waits.push(waited);
        view.fetch_failed(&retry);
    }
    assert_eq!(waits, vec![32, 64, 128, 256, 512, 1024, 2048, 2048, 2048]);
    assert_eq!((waits[0], waits[8]), (FETCH_RETRY_BASE_FRAMES, FETCH_RETRY_MAX_FRAMES));

    // A fetch that brings rows ends the waiting.
    let mut waited = 0;
    let retry = loop {
        waited += 1;
        if let Some(retry) = fetches(&view.frame(0).requests).pop() {
            break retry;
        }
        assert!(waited <= FETCH_RETRY_MAX_FRAMES);
    };
    let half =
        pb::BlockRowsResponse { revision: 1, row_count: 8, first_row: 0, rows: rows_of(1, 0..4) };
    view.apply_rows(&retry, &half).unwrap();
    assert_eq!(fetch_list(&view.frame(0).requests), vec![(bid(1), 4, 4)], "the rest, at once");
}

#[test]
fn a_fruitless_fetch_is_retried_at_once_when_the_block_changed() {
    // A new revision.
    let (mut view, request) = asked();
    view.fetch_failed(&request);
    let moved = pb::BlockInfo { revision: 2, ..info(1, 8) };
    view.apply_delta(&delta(1, vec![changed(moved)])).unwrap();
    assert_eq!(fetch_list(&view.frame(0).requests), vec![(bid(1), 0, 8)]);

    // A new row count at the same revision.
    let (mut view, request) = asked();
    view.fetch_failed(&request);
    view.apply_delta(&delta(1, vec![changed(info(1, 6))])).unwrap();
    assert_eq!(fetch_list(&view.frame(0).requests), vec![(bid(1), 0, 6)]);

    // The response was late: the block moved on while the request was under way.
    let (mut view, request) = asked();
    let moved = pb::BlockInfo { revision: 2, ..info(1, 8) };
    view.apply_delta(&delta(1, vec![changed(moved)])).unwrap();
    view.apply_rows(&request, &answer(1, 1, 8, &request)).unwrap();
    assert_eq!(view.stats().discarded_fetches, 1);
    assert_eq!(fetch_list(&view.frame(0).requests), vec![(bid(1), 0, 8)]);
}

#[test]
fn a_fruitless_fetch_is_retried_at_once_on_a_new_width_or_connection() {
    let (mut view, request) = asked();
    view.fetch_failed(&request);
    view.set_layout(100, ROW, key_for(100, ROW));
    let retry = fetches(&view.frame(0).requests);
    assert_eq!((retry.len(), retry[0].first_row, retry[0].cols), (1, 0, 100));

    let (mut view, request) = asked();
    view.fetch_failed(&request);
    view.connection_reset();
    assert_eq!(subscribe_of(&mut view).last_seq, 0);
    view.apply_subscribe(&replay(0)).unwrap();
    assert_eq!(fetch_list(&view.frame(0).requests), vec![(bid(1), 0, 8)]);
}

#[test]
fn waiting_for_one_chunk_does_not_hold_up_the_others() {
    // Three chunks on screen; the middle one fails.
    let mut view = view();
    view.set_viewport_height(24 * ROW);
    view.apply_subscribe(&snapshot(0, vec![info(1, 24)])).unwrap();
    let requests = fetches(&view.frame(0).requests);
    assert_eq!(requests.len(), 3);
    view.fetch_failed(&requests[1]);
    view.apply_rows(&requests[0], &answer(1, 1, 24, &requests[0])).unwrap();
    view.apply_rows(&requests[2], &answer(1, 1, 24, &requests[2])).unwrap();
    assert!(idle(&mut view, QUIET - 1).is_empty());
    assert_eq!(view.frame(0).visible[0].loaded.len(), 16);
    assert_eq!(view.memory().fetch_records, 1, "one chunk is remembered as fruitless");
}

// ---- eviction order -----------------------------------------------------------------------

/// The cost of one full chunk of canonical rows in a view with the test limits.
fn chunk_cost() -> usize {
    let mut probe = subscribed(0, vec![info(1, 8)]);
    load_all(&mut probe, &[(1, 8)]);
    probe.row_cache_bytes()
}

#[test]
fn of_rows_written_in_the_same_frame_those_farthest_from_the_viewport_go_first() {
    // Ten active blocks of 8 rows; the viewport shows block 2 (and two rows of block 3).
    // Room for the visible chunks and one more.
    let budget = 3 * chunk_cost() + chunk_cost() / 2;
    let mut view = view_with(ViewLimits { row_cache_bytes: budget, ..limits() });
    view.apply_subscribe(&snapshot(0, (0..10).map(|n| active(n, 8)).collect())).unwrap();
    view.scroll_to_offset(2 * 8 * ROW);
    let blocks: Vec<(u64, u64)> = (0..10).map(|n| (n, 8)).collect();
    load_all(&mut view, &blocks);
    assert!(view.row(bid(2), 0).is_some() && view.row(bid(3), 0).is_some());

    // One delta rewrites all rows of block 9 (far below) and of block 4 (next to the
    // viewport), in that order. Only one of the two chunks fits.
    let ops = vec![rows_op(9, 2, 0, rows_of(9, 0..8), 8), rows_op(4, 2, 0, rows_of(4, 0..8), 8)];
    view.apply_delta(&delta(1, ops)).unwrap();
    assert!(view.row(bid(4), 0).is_some(), "the near block's rows stay");
    assert_eq!(view.row(bid(9), 0), None, "the far block's rows go");
    // A frame later, the other way round in the message: the same outcome. (Block 4's rows
    // are from an earlier frame now and go before anything written in this one.)
    view.frame(0);
    let ops = vec![rows_op(1, 2, 0, rows_of(1, 0..8), 8), rows_op(8, 2, 0, rows_of(8, 0..8), 8)];
    view.apply_delta(&delta(2, ops)).unwrap();
    assert!(view.row(bid(1), 0).is_some() && view.row(bid(8), 0).is_none());
    assert!(view.row(bid(2), 0).is_some(), "what is on screen is never evicted");
    view.validate().unwrap();
}

#[test]
fn of_one_blocks_rows_those_farthest_from_the_rows_on_screen_go_first() {
    // The viewport is at the top of a long active block: rows 0..10 are on screen.
    let budget = 3 * chunk_cost() + chunk_cost() / 2;
    let mut view = view_with(ViewLimits { row_cache_bytes: budget, ..limits() });
    view.apply_subscribe(&snapshot(0, vec![active(1, 1_000)])).unwrap();
    view.scroll_to_offset(0);
    load_all(&mut view, &[(1, 1_000)]);

    // One delta rewrites rows 800..808 and rows 16..24. Only one of the two chunks fits.
    let ops = vec![
        rows_op(1, 2, 800, rows_of(1, 800..808), 1_000),
        rows_op(1, 3, 16, rows_of(1, 16..24), 1_000),
    ];
    view.apply_delta(&delta(1, ops)).unwrap();
    assert!(view.row(bid(1), 16).is_some(), "the chunk next to the visible rows stays");
    assert_eq!(view.row(bid(1), 800), None);
    assert!(view.row(bid(1), 0).is_some() && view.row(bid(1), 9).is_some());
}

#[test]
fn a_burst_larger_than_the_cache_keeps_its_newest_rows_while_following() {
    // Following output, a single delta brings 400 rows: fifty chunks into a cache of five.
    let budget = 5 * chunk_cost();
    let mut view = view_with(ViewLimits { row_cache_bytes: budget, ..limits() });
    view.apply_subscribe(&snapshot(0, vec![active(1, 0)])).unwrap();
    view.frame(0);
    let burst = rows_op(1, 2, 0, rows_of(1, 0..400), 400);
    view.apply_delta(&delta(1, vec![burst])).unwrap();
    assert!(view.row_cache_bytes() <= budget);
    assert!(view.row(bid(1), 399).is_some() && view.row(bid(1), 0).is_none());
    // The next frame shows the end and has its rows: nothing to fetch.
    let plan = view.frame(0);
    assert!(plan.requests.is_empty());
    assert_eq!((plan.visible[0].rows.clone(), plan.visible[0].loaded.len()), (390..400, 10));
}
