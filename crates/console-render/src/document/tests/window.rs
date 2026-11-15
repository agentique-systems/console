//! Window responses (contract C-1.4: the window and the width in effect) and snapshots that
//! are started over.

use super::*;

/// A live view of a hundred closed blocks of five rows, with a margin of eight blocks.
fn hundred(margin_blocks: usize) -> DocumentView {
    let mut view = view_with(ViewLimits { margin_blocks, ..limits() });
    view.apply_subscribe(&snapshot(0, (0..100).map(|n| info(n, 5)).collect())).unwrap();
    view
}

fn tail(blocks: u32) -> pb::ViewportWindow {
    pb::ViewportWindow { follow_tail: true, tail_blocks: blocks, ..Default::default() }
}

fn range(first: u64, last: u64) -> pb::ViewportWindow {
    pb::ViewportWindow {
        first_block: bid(first).to_bytes().to_vec(),
        last_block: bid(last).to_bytes().to_vec(),
        follow_tail: false,
        tail_blocks: 0,
    }
}

/// The one window request of the next frame.
fn window_of(view: &mut DocumentView) -> pb::DocumentSetWindowRequest {
    let requests = view.frame(T0, 0).requests;
    match window_requests(&requests).as_slice() {
        [request] => request.clone(),
        other => panic!("expected one window request, got {other:?}"),
    }
}

/// Window requests made by `frames` frames in which nothing else happens.
fn idle_windows(view: &mut DocumentView, frames: u64) -> Vec<pb::DocumentSetWindowRequest> {
    window_requests(&idle(view, frames))
}

// ---- the window in effect (required test 4) --------------------------------------------

#[test]
fn a_clamped_tail_window_becomes_the_views_own_and_is_not_asked_for_again() {
    let mut view = hundred(8);
    // Twelve blocks on screen, following the tail: the twelve and a margin of eight.
    view.set_viewport_height(60 * ROW);
    let request = window_of(&mut view);
    assert_eq!(request.window, Some(tail(20)));
    // The daemon gives four.
    let response = pb::DocumentSetWindowResponse { window: Some(tail(4)), cols: COLS };
    view.apply_window_response(&request, &response).unwrap();
    assert_eq!(view.subscribe_request().window, Some(tail(4)), "the window in effect");
    // It does not ask again, however many frames pass and whatever arrives.
    assert_eq!(idle_windows(&mut view, 50), vec![]);
    view.apply_delta(&delta(1, vec![opened(info(200, 5), Some(99))])).unwrap();
    assert_eq!(idle_windows(&mut view, 50), vec![]);
    view.set_viewport_height(10 * ROW);
    assert_eq!(idle_windows(&mut view, 50), vec![]);

    // Scrolled into history it asks for no more blocks than the daemon gives: the two
    // visible ones and a margin that fits.
    view.scroll_to_offset(50 * 5 * ROW);
    let request = window_of(&mut view);
    assert_eq!(request.window, Some(range(49, 52)));
    view.apply_window_response(&request, &granted(&request)).unwrap();
    assert_eq!(idle_windows(&mut view, 50), vec![]);

    // A new connection may have other limits: the view asks for what it wants again.
    view.connection_reset();
    view.scroll_to_end();
    assert_eq!(subscribe_of(&mut view).window, Some(tail(10)));
}

#[test]
fn a_clamped_block_range_becomes_the_views_own() {
    let mut view = hundred(8);
    view.scroll_to_offset(50 * 5 * ROW);
    let request = window_of(&mut view);
    assert_eq!(request.window, Some(range(42, 59)));
    // The daemon cuts the range to its first six blocks.
    let response = pb::DocumentSetWindowResponse { window: Some(range(42, 47)), cols: COLS };
    view.apply_window_response(&request, &response).unwrap();
    assert_eq!(view.subscribe_request().window, Some(range(42, 47)));
    // The window in effect does not cover what is on screen (blocks 50 and 51). The view
    // asks once more, for six blocks at most, and then is quiet.
    let request = window_of(&mut view);
    assert_eq!(request.window, Some(range(48, 53)));
    view.apply_window_response(&request, &granted(&request)).unwrap();
    assert_eq!(idle_windows(&mut view, 50), vec![]);
    // A scroll by a row stays inside it; one by many blocks moves it, within the limit.
    view.scroll_by(ROW as i64);
    assert_eq!(idle_windows(&mut view, 3), vec![]);
    // A range the view moves to is asked for in full: a range can come back smaller for
    // blocks the daemon no longer holds, so a cut range is no proof of the daemon's limit.
    view.scroll_by(20 * 5 * ROW as i64);
    let request = window_of(&mut view);
    assert_eq!(request.window, Some(range(62, 80)));
    // Cut again: the view asks once more, for what fits six blocks, and is quiet then.
    let response = pb::DocumentSetWindowResponse { window: Some(range(62, 67)), cols: COLS };
    view.apply_window_response(&request, &response).unwrap();
    let request = window_of(&mut view);
    assert_eq!(request.window, Some(range(69, 73)));
    view.apply_window_response(&request, &granted(&request)).unwrap();
    assert_eq!(idle_windows(&mut view, 50), vec![]);
}

/// The daemon resolves a range to the blocks it holds: a range whose end block it removed
/// comes back smaller, and the removal may reach the view after the response. That is not
/// the daemon's limit: the next range the view moves to is asked for in full.
#[test]
fn a_range_cut_by_a_removal_does_not_bound_the_next_window() {
    let mut view = hundred(8);
    view.scroll_to_offset(50 * 5 * ROW);
    let request = window_of(&mut view);
    assert_eq!(request.window, Some(range(42, 59)));
    // Block 59 is gone at the daemon; its removal is still on the way.
    let response = pb::DocumentSetWindowResponse { window: Some(range(42, 58)), cols: COLS };
    view.apply_window_response(&request, &response).unwrap();
    assert_eq!(view.subscribe_request().window, Some(range(42, 58)));
    // It covers what is on screen: nothing is asked again, and the removal changes nothing.
    assert_eq!(idle_windows(&mut view, 20), vec![]);
    view.apply_delta(&delta(1, vec![removed(59)])).unwrap();
    assert_eq!(idle_windows(&mut view, 20), vec![]);

    // Twenty blocks further on, the view asks for the whole window it wants: the visible
    // blocks (71 and 72 now that 59 is gone) and eight on each side, 18 blocks, not 17.
    view.scroll_by(20 * 5 * ROW as i64);
    let request = window_of(&mut view);
    assert_eq!(request.window, Some(range(63, 80)));
    view.apply_window_response(&request, &granted(&request)).unwrap();
    assert_eq!(idle_windows(&mut view, 20), vec![]);

    // So is a window back at the range that was cut, once the view no longer wants that
    // very range: here the one it wants now that block 59 is gone.
    view.scroll_by(-20 * 5 * ROW as i64);
    let request = window_of(&mut view);
    assert_eq!(request.window, Some(range(42, 60)));
    view.validate().unwrap();
}

#[test]
fn a_daemon_that_cuts_every_window_is_asked_a_few_times_not_every_frame() {
    let mut view = hundred(8);
    view.scroll_to_offset(50 * 5 * ROW);
    let mut asked = 0;
    for _ in 0..200 {
        for request in window_requests(&view.frame(T0, 0).requests) {
            asked += 1;
            // Whatever is asked for, the daemon gives the one block 42.
            let response =
                pb::DocumentSetWindowResponse { window: Some(range(42, 42)), cols: COLS };
            view.apply_window_response(&request, &response).unwrap();
        }
    }
    assert!(asked <= 3, "{asked} window requests");
    // The same following the tail.
    view.scroll_to_end();
    let mut asked = 0;
    for _ in 0..200 {
        for request in window_requests(&view.frame(T0, 0).requests) {
            asked += 1;
            let response = pb::DocumentSetWindowResponse { window: Some(tail(1)), cols: COLS };
            view.apply_window_response(&request, &response).unwrap();
        }
    }
    assert!(asked <= 2, "{asked} window requests");
    view.validate().unwrap();
}

#[test]
fn a_clamped_width_becomes_the_views_own() {
    let mut view = hundred(2);
    view.scroll_to_offset(50 * 5 * ROW);
    load_all(&mut view, &(0..100).map(|n| (n, 5)).collect::<Vec<_>>());
    assert!(view.row(bid(50), 0).is_some());
    idle(&mut view, 2);

    view.set_layout(120, ROW, key_for(120, ROW));
    let requests = view.frame(T0, 0).requests;
    let request = window_requests(&requests).remove(0);
    assert_eq!(request.cols, 120);
    let stale = fetches(&requests);
    assert!(!stale.is_empty() && stale.iter().all(|fetch| fetch.cols == 120));
    // The daemon lays out at 100 columns at most.
    let response = pb::DocumentSetWindowResponse { window: request.window.clone(), cols: 100 };
    view.apply_window_response(&request, &response).unwrap();
    assert_eq!(view.cols(), 100);
    // Rows are asked for at the width in effect; the daemon is not told what it said.
    let requests = view.frame(T0, 0).requests;
    assert_eq!(window_requests(&requests), vec![]);
    let asked = fetches(&requests);
    assert!(!asked.is_empty() && asked.iter().all(|fetch| fetch.cols == 100));
    let rows_for = |fetch: &pb::BlockRowsRequest| {
        let n = (0..100).find(|n| bid(*n).to_bytes() == fetch.block_id[..]).unwrap();
        answer(n, 1, 5, fetch)
    };
    // The responses to the requests at 120 columns are for a width the view has left.
    let before = view.stats().discarded_fetches;
    for fetch in &stale {
        view.apply_rows(T0, fetch, &rows_for(fetch)).unwrap();
    }
    assert_eq!(view.stats().discarded_fetches, before + stale.len() as u64);
    assert_eq!(view.row(bid(50), 0), None);
    for fetch in &asked {
        view.apply_rows(T0, fetch, &rows_for(fetch)).unwrap();
    }
    assert!(view.row(bid(50), 0).is_some());

    // The UI goes on setting its own width: nothing happens, and a wider one is not asked
    // for either. A narrower one is.
    view.set_layout(120, ROW, key_for(120, ROW));
    view.set_layout(150, ROW, key_for(150, ROW));
    assert_eq!(view.cols(), 100);
    assert_eq!(idle_windows(&mut view, 5), vec![]);
    view.set_layout(90, ROW, key_for(90, ROW));
    assert_eq!(view.cols(), 90);
    assert_eq!(window_of(&mut view).cols, 90);

    // On a new connection the view asks for the UI's width again.
    view.set_layout(150, ROW, key_for(150, ROW));
    assert_eq!(view.cols(), 100);
    view.connection_reset();
    assert_eq!(view.cols(), 150);
    assert_eq!(subscribe_of(&mut view).cols, 150);
    view.validate().unwrap();
}

#[test]
fn a_response_to_a_width_the_view_has_left_is_not_adopted() {
    let mut view = hundred(2);
    view.set_layout(120, ROW, key_for(120, ROW));
    let first = window_of(&mut view);
    view.set_layout(70, ROW, key_for(70, ROW));
    let second = window_of(&mut view);
    assert_eq!((first.cols, second.cols), (120, 70));
    // The answer to the first request says 100 columns: the limit for a width the view no
    // longer asks for.
    let response = pb::DocumentSetWindowResponse { window: first.window.clone(), cols: 100 };
    view.apply_window_response(&first, &response).unwrap();
    assert_eq!(view.cols(), 70);
    view.apply_window_response(&second, &granted(&second)).unwrap();
    assert_eq!(view.cols(), 70);
    assert_eq!(idle_windows(&mut view, 5), vec![]);
}

#[test]
fn a_response_to_a_request_the_view_does_not_await_is_ignored() {
    let mut view = hundred(2);
    view.set_layout(120, ROW, key_for(120, ROW));
    let request = window_of(&mut view);
    let clamped = pb::DocumentSetWindowResponse { window: Some(tail(1)), cols: 100 };

    // The connection is replaced: what the old one's daemon answered says nothing about
    // the new one's width or limits.
    view.connection_reset();
    subscribe_of(&mut view);
    view.apply_subscribe(&replay(0)).unwrap();
    assert_eq!(view.apply_window_response(&request, &clamped), Ok(()));
    assert_eq!(view.stats().ignored_window_responses, 1);
    assert_eq!((view.cols(), view.subscribe_request().window), (120, request.window.clone()));

    // A request the view never made, and a second answer to one that was answered.
    let made_up = pb::DocumentSetWindowRequest { cols: 77, ..request.clone() };
    assert_eq!(view.apply_window_response(&made_up, &clamped), Ok(()));
    view.scroll_to_offset(50 * 5 * ROW);
    let request = window_of(&mut view);
    view.apply_window_response(&request, &granted(&request)).unwrap();
    assert_eq!(view.apply_window_response(&request, &clamped), Ok(()));
    assert_eq!(view.stats().ignored_window_responses, 3);
    assert_eq!((view.cols(), view.subscribe_request().window), (120, request.window));
    assert_eq!(view.stats().rejected_messages, 0);

    // Responses come in the order of their requests: the answer to a later request settles
    // the earlier ones, whose answers were lost.
    view.scroll_to_offset(20 * 5 * ROW);
    let lost = window_of(&mut view);
    view.scroll_to_offset(70 * 5 * ROW);
    let later = window_of(&mut view);
    view.apply_window_response(&later, &granted(&later)).unwrap();
    assert_eq!(view.apply_window_response(&lost, &clamped), Ok(()));
    assert_eq!(view.stats().ignored_window_responses, 4);
    assert_eq!(view.cols(), 120);
    view.validate().unwrap();
}

#[test]
fn the_view_asks_for_no_more_columns_than_the_contract_allows() {
    let mut view = DocumentView::new(doc(), 5_000, ROW, KEY, limits());
    assert_eq!(view.cols(), MAX_COLS);
    assert_eq!(subscribe_of(&mut view).cols, 1_000);
    view.apply_subscribe(&snapshot(0, vec![info(1, 5)])).unwrap();
    idle(&mut view, 2);
    // Another width above the limit is the same width: nothing to tell, nothing to drop.
    view.set_layout(2_000, ROW, key_for(2_000, ROW));
    assert_eq!(view.cols(), 1_000);
    assert_eq!(idle_windows(&mut view, 3), vec![]);
    view.set_layout(999, ROW, key_for(999, ROW));
    assert_eq!(window_of(&mut view).cols, 999);
}

#[test]
fn a_window_response_that_cannot_be_read_changes_nothing() {
    let mut view = hundred(8);
    view.set_viewport_height(60 * ROW);
    let request = window_of(&mut view);
    let window_before = view.subscribe_request().window;

    // An id that is not an id.
    let bad = pb::ViewportWindow { first_block: vec![1, 2, 3], ..range(1, 2) };
    let response = pb::DocumentSetWindowResponse { window: Some(bad), cols: 60 };
    let refused = view.apply_window_response(&request, &response);
    assert!(matches!(refused, Err(ViewError::BadId { field: "window.first_block", .. })));
    // A request for another document.
    let other =
        pb::DocumentSetWindowRequest { document_id: bid(7).to_bytes().to_vec(), ..request.clone() };
    let response = pb::DocumentSetWindowResponse { window: Some(tail(1)), cols: 60 };
    assert_eq!(view.apply_window_response(&other, &response), Err(ViewError::WrongDocument));
    // Counted, and nothing else: the view is in step, at its width, with its window.
    assert_eq!(view.stats().rejected_messages, 2);
    assert_eq!(view.sync_state(), SyncState::Live);
    assert_eq!((view.cols(), view.subscribe_request().window), (COLS, window_before.clone()));

    // An older daemon's response says nothing: nothing is adopted.
    let empty = pb::DocumentSetWindowResponse::default();
    view.apply_window_response(&request, &empty).unwrap();
    assert_eq!((view.cols(), view.subscribe_request().window), (COLS, window_before));
    assert_eq!(idle_windows(&mut view, 5), vec![]);
    view.validate().unwrap();
}

// ---- no window in effect (contract C-1.4, clarified) -----------------------------------

#[test]
fn an_empty_window_in_effect_is_a_valid_answer() {
    // What the publisher answers a range whose blocks are gone, or whose ends are reversed.
    for empty in [Some(pb::ViewportWindow::default()), None] {
        let mut view = hundred(8);
        view.scroll_to_offset(50 * 5 * ROW);
        view.set_layout(120, ROW, key_for(120, ROW));
        let request = window_of(&mut view);
        assert_eq!((request.window.clone(), request.cols), (Some(range(42, 59)), 120));
        // No window, and the width cut to 100 columns.
        let response = pb::DocumentSetWindowResponse { window: empty, cols: 100 };
        assert_eq!(view.apply_window_response(&request, &response), Ok(()));
        assert_eq!(view.stats().rejected_messages, 0);
        // The width is taken, the request is settled, and the view goes on: it keeps the
        // window it wants, fetches the rows it shows, and does not ask again.
        assert_eq!(view.cols(), 100);
        assert_eq!(view.subscribe_request().window, Some(range(42, 59)));
        let requests = view.frame(T0, 0).requests;
        assert_eq!(window_requests(&requests), vec![]);
        assert!(fetches(&requests).iter().all(|fetch| fetch.cols == 100));
        assert!(!fetches(&requests).is_empty());
        assert_eq!(idle_windows(&mut view, 20), vec![]);
        // A second answer to the request finds none awaiting one.
        assert_eq!(view.apply_window_response(&request, &response), Ok(()));
        assert_eq!(view.stats().ignored_window_responses, 1);

        // The removal that emptied the window reaches the view: its window names a block
        // that is gone, and it asks for the one it wants now: the visible blocks (50 and
        // 51) and eight on each side, which reaches back to block 41 now that 42 is gone.
        view.apply_delta(&delta(1, vec![removed(42)])).unwrap();
        let request = window_of(&mut view);
        assert_eq!(request.window, Some(range(41, 59)));
        view.apply_window_response(&request, &granted(&request)).unwrap();
        assert_eq!(idle_windows(&mut view, 20), vec![]);
        view.validate().unwrap();
    }
}

#[test]
fn a_window_that_names_half_a_range_is_still_refused() {
    let mut view = hundred(8);
    view.scroll_to_offset(50 * 5 * ROW);
    let request = window_of(&mut view);
    let half = pb::ViewportWindow { last_block: Vec::new(), ..range(42, 59) };
    let response = pb::DocumentSetWindowResponse { window: Some(half), cols: COLS };
    let refused = view.apply_window_response(&request, &response);
    assert!(matches!(refused, Err(ViewError::BadId { field: "window.last_block", .. })));
    // The request still awaits its answer.
    view.apply_window_response(&request, &granted(&request)).unwrap();
    assert_eq!(view.stats().ignored_window_responses, 0);
}

// ---- snapshots that are started over (required test 3) ---------------------------------

/// A view that holds block 1 and has asked to subscribe again on a new connection.
fn resubscribing() -> DocumentView {
    let mut view = subscribed(3, vec![info(1, 1)]);
    view.connection_reset();
    subscribe_of(&mut view);
    view
}

#[test]
fn a_snapshot_that_is_started_over_is_collected_again_from_its_first_page() {
    let mut view = resubscribing();
    // Two pages of a snapshot of four blocks arrive.
    view.apply_subscribe(&page(10, 0, 4, vec![info(10, 1)], true)).unwrap();
    view.apply_subscribe(&page(10, 1, 4, vec![info(11, 1)], true)).unwrap();
    assert_eq!(view.memory().pending_snapshot_blocks, 2);
    // The document changed too much while paging: the daemon starts over, page 0 again,
    // with another block list at another sequence number.
    view.apply_subscribe(&page(12, 0, 3, vec![info(20, 1)], true)).unwrap();
    assert_eq!(view.stats().snapshot_restarts, 1);
    assert_eq!(view.memory().pending_snapshot_blocks, 1, "the pages held were dropped");
    // Nothing shows before the last page.
    assert_eq!((order(&view), view.last_seq(), view.is_live()), (vec![bid(1)], 3, false));

    view.apply_subscribe(&page(12, 1, 3, vec![info(21, 1), info(22, 1)], false)).unwrap();
    // The second snapshot, whole, and nothing of the first.
    assert_eq!(order(&view), vec![bid(20), bid(21), bid(22)]);
    assert_eq!((view.last_seq(), view.sync_state()), (12, SyncState::Live));
    assert_eq!(view.memory().pending_snapshot_blocks, 0);
    assert_eq!(view.stats().rejected_messages, 0);
    view.validate().unwrap();
}

#[test]
fn pages_of_the_snapshot_that_was_given_up_are_never_installed() {
    // A page of the first attempt after the restart: it does not continue the new one.
    for stale in [
        page(10, 1, 4, vec![info(11, 1)], true),
        page(10, 2, 4, vec![info(12, 1), info(13, 1)], false),
        // Even one that claims the new snapshot's sequence number and size.
        page(12, 2, 3, vec![info(12, 1)], false),
    ] {
        let mut view = resubscribing();
        view.apply_subscribe(&page(10, 0, 4, vec![info(10, 1)], true)).unwrap();
        view.apply_subscribe(&page(12, 0, 3, vec![info(20, 1)], true)).unwrap();
        assert_eq!(view.apply_subscribe(&stale), Err(ViewError::SnapshotPageMismatch));
        // Refused whole: the document is what it was, and the view asks for a snapshot.
        assert_eq!((order(&view), view.last_seq()), (vec![bid(1)], 3));
        assert_eq!(view.memory().pending_snapshot_blocks, 0);
        assert!(subscribe_of(&mut view).force_snapshot);
        // The last page of the new snapshot, arriving now, finds nothing to complete.
        let last = page(12, 1, 3, vec![info(21, 1), info(22, 1)], false);
        assert_eq!(view.apply_subscribe(&last), Err(ViewError::SnapshotPageMismatch));
        assert_eq!(order(&view), vec![bid(1)]);
    }
}

#[test]
fn a_daemon_that_starts_over_for_ever_is_given_up_on() {
    let mut view = resubscribing();
    let first_page = |n: u64| page(5 + n, 0, 2, vec![info(100 + n, 1)], true);
    for round in 0..2 {
        // The first page, and as many restarts as are allowed.
        for n in 0..=u64::from(MAX_SNAPSHOT_RESTARTS) {
            assert_eq!(view.apply_subscribe(&first_page(n)), Ok(()), "round {round}, page {n}");
            // Never more than the one page that came last.
            assert_eq!(view.memory().pending_snapshot_blocks, 1);
        }
        // One more is refused like any response that does not make a snapshot.
        let refused = view.apply_subscribe(&first_page(99));
        assert_eq!(refused, Err(ViewError::SnapshotRestarts { limit: MAX_SNAPSHOT_RESTARTS }));
        assert_eq!(view.memory().pending_snapshot_blocks, 0);
        assert_eq!((order(&view), view.last_seq()), (vec![bid(1)], 3));
        if round == 0 {
            // The view asks once more; the count starts again with the request.
            assert_eq!(view.sync_state(), SyncState::AwaitingSnapshot { ignored_replays: 0 });
            assert!(subscribe_of(&mut view).force_snapshot);
        }
    }
    let reason = ViewError::SnapshotRestarts { limit: MAX_SNAPSHOT_RESTARTS };
    assert_eq!(view.failure(), Some(&reason));
    assert_eq!(view.sync_state(), SyncState::Failed { reason });
    // It has stopped: no request, and no further page is looked at.
    assert_eq!(idle(&mut view, 5), vec![]);
    let restarts = view.stats().snapshot_restarts;
    assert_eq!(restarts, 2 * (u64::from(MAX_SNAPSHOT_RESTARTS) + 1));
    assert_eq!(view.apply_subscribe(&first_page(0)), Ok(()));
    assert_eq!(view.stats().snapshot_restarts, restarts);
    assert_eq!(view.memory().pending_snapshot_blocks, 0);
    view.validate().unwrap();

    // What the transport does about it: `failure()` says that the view has given up;
    // `connection_reset` makes it subscribe again, on the same connection or a new one.
    view.connection_reset();
    assert_eq!(view.failure(), None);
    let request = subscribe_of(&mut view);
    assert_eq!(request.last_seq, 3);
    view.apply_subscribe(&snapshot(40, vec![info(7, 1)])).unwrap();
    assert_eq!((view.sync_state(), order(&view)), (SyncState::Live, vec![bid(7)]));
}

/// The comment on `DocumentSubscribeResponse` (clarified 2026-11-15): after an internal
/// inconsistency the daemon may send a subscriber that has gone live a new snapshot, page 0
/// under the id of the original subscribe request. The view takes it as any snapshot on the
/// same connection, and it is not a restart of the snapshot the view installed before.
#[test]
fn a_live_view_takes_a_resync_snapshot_like_any_snapshot() {
    let verified =
        |n: u64, rows: u64| pb::BlockInfo { trust: pb::Trust::Verified as i32, ..info(n, rows) };
    let mut view = subscribed(3, vec![verified(1, 20), info(2, 1)]);
    view.apply_delta(&delta(4, vec![opened(info(3, 2), Some(2))])).unwrap();
    assert!(view.set_collapsed(bid(1), Some(true)));
    view.apply_delta(&delta(5, vec![lost(1)])).unwrap();
    assert_eq!(view.sync_state(), SyncState::Live);
    let (restarts, epoch) = (view.stats().snapshot_restarts, view.trust_epoch());

    // Page 0 of the new snapshot. Nothing shows before its last page, and the view stays
    // live meanwhile (the daemon sends no delta between the pages).
    view.apply_subscribe(&page(9, 0, 3, vec![verified(1, 20)], true)).unwrap();
    assert_eq!(view.stats().snapshot_restarts, restarts, "not a restart of the first one");
    assert_eq!((order(&view), view.last_seq()), (vec![bid(1), bid(2), bid(3)], 5));
    assert_eq!(view.sync_state(), SyncState::Live);
    assert_eq!(idle(&mut view, 3).iter().filter(|r| matches!(r, Request::Subscribe(_))).count(), 0);
    // Started over while paging: that is a restart, of this snapshot.
    view.apply_subscribe(&page(9, 0, 3, vec![verified(1, 20)], true)).unwrap();
    assert_eq!(view.stats().snapshot_restarts, restarts + 1);
    view.apply_subscribe(&page(9, 1, 3, vec![info(3, 2), verified(4, 1)], false)).unwrap();

    // It replaces the state, as any snapshot does.
    assert_eq!(order(&view), vec![bid(1), bid(3), bid(4)]);
    assert_eq!((view.last_seq(), view.sync_state()), (9, SyncState::Live));
    assert_eq!(view.stats().rejected_messages, 0);
    // On the same connection that lost verification: clamped, and still lost. (`info`
    // claims `Verified` too: all three blocks of the snapshot are clamped.)
    assert!(view.verification_lost().is_some());
    for n in [1, 3, 4] {
        assert_eq!(view.block(bid(n)).unwrap().trust, Trust::Unverified, "block {n}");
    }
    assert_eq!(view.stats().trust_clamped, 3);
    // Block 2 left: the trust epoch moves.
    assert_ne!(view.trust_epoch(), epoch);
    // The user's choice stays with the block.
    assert_eq!(view.collapse_choice(bid(1)), Some(true));
    assert!(view.hidden_rows(bid(1)).is_some());
    // The stream goes on after it.
    assert_eq!(view.apply_delta(&delta(10, vec![removed(4)])), Ok(DeltaOutcome::Applied));
    view.validate().unwrap();

    // Each resync has the bound of a snapshot of its own: the count starts from zero.
    for n in 0..=u64::from(MAX_SNAPSHOT_RESTARTS) {
        view.apply_subscribe(&page(20, 0, 2, vec![info(n, 1)], true)).unwrap();
    }
    view.apply_subscribe(&page(20, 1, 2, vec![info(50, 1)], false)).unwrap();
    assert_eq!((view.last_seq(), view.sync_state()), (20, SyncState::Live));
    let refused = (0..=u64::from(MAX_SNAPSHOT_RESTARTS) + 1)
        .map(|n| view.apply_subscribe(&page(30, 0, 2, vec![info(n, 1)], true)))
        .find(Result::is_err);
    assert_eq!(refused, Some(Err(ViewError::SnapshotRestarts { limit: MAX_SNAPSHOT_RESTARTS })));
}

#[test]
fn restarts_are_counted_per_subscribe_request() {
    let mut view = resubscribing();
    for round in 0..4u64 {
        for n in 0..=u64::from(MAX_SNAPSHOT_RESTARTS) {
            view.apply_subscribe(&page(20 + round, 0, 2, vec![info(n, 1)], true)).unwrap();
        }
        // The snapshot completes after the last restart: the view is in step.
        view.apply_subscribe(&page(20 + round, 1, 2, vec![info(50, 1)], false)).unwrap();
        assert_eq!(view.sync_state(), SyncState::Live);
        assert_eq!(order(&view), vec![bid(u64::from(MAX_SNAPSHOT_RESTARTS)), bid(50)]);
        view.connection_reset();
        subscribe_of(&mut view);
    }
    assert_eq!(view.stats().rejected_messages, 0);
}
