//! The row cache and row fetching (brief test 6): eviction order, stale rows, late
//! responses, in-flight de-duplication, and the in-flight cap.

use super::*;

/// Four blocks of 8 rows (one chunk each) under a viewport of 8 rows: scrolling to block
/// `n` shows exactly that block.
fn four_blocks(row_cache_bytes: usize) -> DocumentView {
    let mut view = view_with(ViewLimits { row_cache_bytes, ..limits() });
    view.set_viewport_height(8 * ROW);
    view.apply_subscribe(&snapshot(0, vec![info(1, 8), info(2, 8), info(3, 8), info(4, 8)]))
        .unwrap();
    view
}

/// Scrolls so that block `n` (1-based position) fills the viewport, and loads its rows.
fn show(view: &mut DocumentView, n: u64) {
    view.scroll_to_offset((n - 1) * 8 * ROW);
    load_all(view, &[(1, 8), (2, 8), (3, 8), (4, 8)]);
}

fn held(view: &DocumentView) -> Vec<u64> {
    (1..=4).filter(|n| view.row(bid(*n), 0).is_some()).collect()
}

#[test]
fn the_least_recently_visible_rows_are_evicted_first() {
    // How much one block's rows cost.
    let mut probe = four_blocks(usize::MAX);
    show(&mut probe, 1);
    let one = probe.row_cache_bytes();
    assert!(one > 0);

    // Room for two blocks and a half.
    let mut view = four_blocks(2 * one + one / 2);
    show(&mut view, 1);
    show(&mut view, 2);
    assert_eq!(held(&view), vec![1, 2]);
    show(&mut view, 3);
    assert_eq!(held(&view), vec![2, 3], "block 1 was seen longest ago");
    assert_eq!(view.stats().evicted_chunks, 1);

    // Seeing block 2 again makes block 3 the oldest.
    show(&mut view, 2);
    show(&mut view, 1);
    assert_eq!(held(&view), vec![1, 2]);
    assert!(view.row_cache_bytes() <= 2 * one + one / 2);
    view.validate().unwrap();
}

#[test]
fn rows_far_from_the_viewport_of_one_long_block_are_evicted() {
    // An active block receives 4,000 rows while the viewport follows its end: the block is
    // on screen all the time, and still only the rows near the end stay in memory.
    let budget = 16 * 1024;
    let mut view = view_with(ViewLimits { row_cache_bytes: budget, ..limits() });
    view.apply_subscribe(&snapshot(0, vec![active(1, 0)])).unwrap();
    let mut seq = 0;
    for start in (0..4_000u64).step_by(40) {
        seq += 1;
        let ops = vec![rows_op(1, seq + 1, start, rows_of(1, start..start + 40), start + 40)];
        assert_eq!(view.apply_delta(&delta(seq, ops)), Ok(DeltaOutcome::Applied));
        assert!(view.row_cache_bytes() <= budget);
        let plan = view.frame(T0, 0);
        assert!(plan.requests.is_empty(), "the visible rows came with the delta");
        assert_eq!(plan.visible[0].loaded.len(), 10);
    }
    assert!(view.row(bid(1), 3_999).is_some());
    assert!(view.row(bid(1), 0).is_none());
    assert!(view.stats().evicted_chunks > 0);
    view.validate().unwrap();
}

#[test]
fn a_revision_change_without_rows_drops_the_blocks_rows() {
    let mut view = subscribed(0, vec![active(1, 8), info(2, 2)]);
    view.scroll_to_offset(0);
    load_all(&mut view, &[(1, 8), (2, 2)]);
    assert!(view.row(bid(1), 3).is_some());

    let moved = pb::BlockInfo { revision: 2, ..active(1, 8) };
    view.apply_delta(&delta(1, vec![changed(moved)])).unwrap();
    assert_eq!(view.row(bid(1), 3), None, "rows of revision 1 are stale");
    assert!(view.row(bid(2), 0).is_some(), "other blocks keep theirs");
    // The next frame asks for them again.
    assert_eq!(fetch_list(&view.frame(T0, 0).requests), vec![(bid(1), 0, 8)]);
}

#[test]
fn a_revision_change_keeps_rows_when_the_delta_carries_the_new_ones() {
    for rows_first in [false, true] {
        let mut view = subscribed(0, vec![active(1, 8)]);
        view.scroll_to_offset(0);
        load_all(&mut view, &[(1, 8)]);

        let moved = changed(pb::BlockInfo { revision: 2, ..active(1, 9) });
        let rows = rows_op(1, 2, 7, vec![row("seven"), row("eight")], 9);
        let ops = if rows_first { vec![rows, moved] } else { vec![moved, rows] };
        view.apply_delta(&delta(1, ops)).unwrap();
        let text = |row| view.row(bid(1), row).map(|r| r.text.as_str());
        assert_eq!(text(0), Some("b1r0"), "untouched rows stay (rows first: {rows_first})");
        assert_eq!(text(7), Some("seven"));
        assert_eq!(text(8), Some("eight"));
        assert_eq!(view.block(bid(1)).unwrap().revision, 2);
    }

    // The announcement and the rows in separate deltas: the rows of revision 1 go with the
    // announcement, and only what the second delta carries is in memory.
    let mut view = subscribed(0, vec![active(1, 8)]);
    view.scroll_to_offset(0);
    load_all(&mut view, &[(1, 8)]);
    view.apply_delta(&delta(1, vec![changed(pb::BlockInfo { revision: 2, ..active(1, 8) })]))
        .unwrap();
    view.apply_delta(&delta(2, vec![rows_from(1, 2, 2, 7, vec![row("seven")], 8)])).unwrap();
    assert_eq!(view.row(bid(1), 0), None);
    assert_eq!(view.row(bid(1), 7).map(|r| r.text.as_str()), Some("seven"));

    // Rows of an older revision followed by a newer announcement in one delta: stale.
    let ops = vec![
        rows_op(1, 3, 0, vec![row("zero")], 8),
        changed(pb::BlockInfo { revision: 4, ..active(1, 8) }),
    ];
    view.apply_delta(&delta(3, ops)).unwrap();
    assert_eq!(view.row(bid(1), 0), None);
    assert_eq!(view.row_cache_bytes(), 0);
}

#[test]
fn a_late_response_for_an_old_revision_is_discarded() {
    let mut view = subscribed(0, vec![active(1, 8)]);
    let request = fetches(&view.frame(T0, 0).requests).remove(0);
    assert_eq!(view.inflight_fetches(), 1);

    // The block moves on before the response arrives.
    view.apply_delta(&delta(1, vec![rows_op(1, 2, 7, vec![row("new")], 8)])).unwrap();
    view.apply_rows(T0, &request, &answer(1, 1, 8, &request)).unwrap();
    assert_eq!(view.row(bid(1), 0), None, "rows of revision 1 are not stored");
    assert_eq!(view.row(bid(1), 7).map(|r| r.text.as_str()), Some("new"));
    assert_eq!(view.stats().discarded_fetches, 1);
    assert_eq!(view.inflight_fetches(), 0, "its slot is free");

    // Asked again, for the rows still missing; the answer at revision 2 is stored.
    let again = fetches(&view.frame(T0, 0).requests);
    assert_eq!(fetch_list(&view.frame(T0, 0).requests), vec![]);
    assert_eq!((again[0].first_row, again[0].max_rows), (0, 7));
    view.apply_rows(T0, &again[0], &answer(1, 2, 8, &again[0])).unwrap();
    assert_eq!(view.row(bid(1), 0).map(|r| r.text.as_str()), Some("b1r0"));
    assert_eq!(view.row(bid(1), 7).map(|r| r.text.as_str()), Some("new"));

    // A response ahead of the delta stream is not stored either: the view cannot tell which
    // of its rows it replaces.
    let grown = pb::BlockInfo { revision: 3, ..active(1, 40) };
    view.apply_delta(&delta(2, vec![changed(grown)])).unwrap();
    let request = fetches(&view.frame(T0, 0).requests).remove(0);
    view.apply_rows(T0, &request, &answer(1, 9, 40, &request)).unwrap();
    assert_eq!(view.stats().discarded_fetches, 2);
}

#[test]
fn a_response_nobody_asked_for_is_discarded() {
    let mut view = subscribed(0, vec![info(1, 8)]);
    let unasked = pb::BlockRowsRequest {
        document_id: doc().to_bytes().to_vec(),
        block_id: bid(1).to_bytes().to_vec(),
        first_row: 0,
        max_rows: 8,
        cols: COLS,
    };
    view.apply_rows(T0, &unasked, &answer(1, 1, 8, &unasked)).unwrap();
    assert_eq!(view.row(bid(1), 0), None);

    // Asked for, but for a block that is gone by the time the response arrives.
    let request = fetches(&view.frame(T0, 0).requests).remove(0);
    view.apply_delta(&delta(1, vec![removed(1)])).unwrap();
    view.apply_rows(T0, &request, &answer(1, 1, 8, &request)).unwrap();
    // A response applied twice counts once as an answer.
    view.apply_rows(T0, &request, &answer(1, 1, 8, &request)).unwrap();
    assert_eq!(view.stats().discarded_fetches, 3);
    assert_eq!(view.row_cache_bytes(), 0);

    // A request that is not even well-formed.
    let mut bad = unasked.clone();
    bad.block_id = vec![1, 2];
    assert!(matches!(
        view.apply_rows(T0, &bad, &answer(1, 1, 8, &bad)),
        Err(ViewError::BadId { .. })
    ));
    bad = unasked;
    bad.document_id = bid(5).to_bytes().to_vec();
    assert_eq!(view.apply_rows(T0, &bad, &answer(1, 1, 8, &bad)), Err(ViewError::WrongDocument));
}

#[test]
fn a_malformed_row_response_is_refused_and_frees_its_slot() {
    // Each case: a response to the request for rows 0..8 of a block of 8 rows.
    let refused = |change: &dyn Fn(&mut pb::BlockRowsResponse)| {
        let mut view = subscribed(0, vec![info(1, 8)]);
        let request = fetches(&view.frame(T0, 0).requests).remove(0);
        assert_eq!((request.first_row, request.max_rows), (0, 8));
        let mut response = answer(1, 1, 8, &request);
        change(&mut response);
        let error = view.apply_rows(T0, &request, &response).unwrap_err();
        assert_eq!((view.row(bid(1), 0), view.inflight_fetches()), (None, 0));
        assert_eq!(view.row_cache_bytes(), 0);
        assert_eq!(view.stats().rejected_messages, 1);
        assert!(view.is_live(), "a bad row response does not put the document in doubt");
        error
    };
    // More rows than were asked for.
    let too_many = refused(&|response| {
        response.rows.push(row("extra"));
        response.row_count = 9;
    });
    assert_eq!(too_many, ViewError::RowsOutOfRange { first_row: 0, rows: 9, limit: 8 });
    // Rows past the response's own row count.
    let beyond = refused(&|response| response.row_count = 5);
    assert_eq!(beyond, ViewError::RowsOutOfRange { first_row: 0, rows: 8, limit: 5 });
    // Other rows than were asked for (contract C-1.2: `first_row` equals the request's).
    let elsewhere = refused(&|response| response.first_row = 4);
    assert_eq!(elsewhere, ViewError::UnrequestedRows { asked: 0, got: 4 });
    let far_away = refused(&|response| response.first_row = u64::MAX);
    assert_eq!(far_away, ViewError::UnrequestedRows { asked: 0, got: u64::MAX });
}

#[test]
fn fetches_in_flight_are_not_repeated_and_are_capped() {
    // 80 rows on screen: ten chunks of 8.
    let mut view = view();
    view.set_viewport_height(80 * ROW);
    view.apply_subscribe(&snapshot(0, vec![info(1, 80)])).unwrap();

    let first = fetches(&view.frame(T0, 0).requests);
    let starts = |requests: &[pb::BlockRowsRequest]| {
        requests.iter().map(|r| r.first_row).collect::<Vec<_>>()
    };
    assert_eq!(starts(&first), vec![0, 8, 16, 24], "no more than the cap of four");
    assert_eq!(view.inflight_fetches(), 4);
    // In flight: nothing is asked twice, and the cap leaves no room for more.
    assert!(idle(&mut view, 100).is_empty());

    // One answer frees one slot, which goes to the next missing chunk.
    view.apply_rows(T0, &first[1], &answer(1, 1, 80, &first[1])).unwrap();
    let second = fetches(&view.frame(T0, 0).requests);
    assert_eq!(starts(&second), vec![32]);
    // An answer applied twice, or a failure reported for a request that is settled, changes
    // nothing.
    view.apply_rows(T0, &first[1], &answer(1, 1, 80, &first[1])).unwrap();
    view.fetch_failed(T0, &first[1]);
    assert_eq!(view.inflight_fetches(), 4);

    // Answering everything loads the block, never above the cap.
    let pending = vec![first[0].clone(), first[2].clone(), first[3].clone(), second[0].clone()];
    let answered = load_all_with_pending(&mut view, pending);
    assert_eq!(answered, 9);
    assert_eq!(view.frame(T0, 0).visible[0].loaded.len(), 80);
    assert!(idle(&mut view, 100).is_empty(), "a loaded view asks for nothing");
}

/// Like [`load_all`], but first answers `pending`, and checks the cap after every frame.
fn load_all_with_pending(view: &mut DocumentView, mut pending: Vec<pb::BlockRowsRequest>) -> usize {
    let mut answered = 0;
    loop {
        let requests = fetches(&view.frame(T0, 0).requests);
        assert!(view.inflight_fetches() <= 4);
        pending.extend(requests);
        if pending.is_empty() {
            return answered;
        }
        for request in pending.drain(..) {
            view.apply_rows(T0, &request, &answer(1, 1, 80, &request)).unwrap();
            answered += 1;
        }
    }
}

#[test]
fn a_response_sets_the_row_count_the_daemon_laid_out() {
    // The daemon reports 8 rows in the block list and 12 once it lays the block out for
    // this width: the response's count wins, at the same revision.
    let mut view = subscribed(0, vec![info(1, 8)]);
    view.scroll_to_offset(0);
    let request = fetches(&view.frame(T0, 0).requests).remove(0);
    let response =
        pb::BlockRowsResponse { revision: 1, row_count: 12, first_row: 0, rows: rows_of(1, 0..8) };
    view.apply_rows(T0, &request, &response).unwrap();
    assert_eq!(view.block(bid(1)).unwrap().row_count, 12);
    assert_eq!(view.index().total_height(), 12 * ROW);
    assert_eq!(view.row(bid(1), 7).map(|r| r.text.as_str()), Some("b1r7"));
    assert_eq!(fetch_list(&view.frame(T0, 0).requests), vec![(bid(1), 8, 4)]);
    view.validate().unwrap();
}

#[test]
fn a_short_response_is_followed_by_a_request_for_the_rest() {
    let mut view = subscribed(0, vec![info(1, 8)]);
    let request = fetches(&view.frame(T0, 0).requests).remove(0);
    let response =
        pb::BlockRowsResponse { revision: 1, row_count: 8, first_row: 0, rows: rows_of(1, 0..3) };
    view.apply_rows(T0, &request, &response).unwrap();
    assert_eq!(fetch_list(&view.frame(T0, 0).requests), vec![(bid(1), 3, 5)]);
}

#[test]
fn rows_of_another_revision_are_dropped_not_patched() {
    // The view holds rows of revision 1. A patch for revision 5 → 6 does not apply to them
    // (contract C-1.2 `base_revision`): they go, and only the patch's rows are in memory.
    let mut view = subscribed(0, vec![active(1, 8)]);
    view.scroll_to_offset(0);
    load_all(&mut view, &[(1, 8)]);
    assert!(view.row(bid(1), 0).is_some());
    let patch = rows_from(1, 5, 6, 7, vec![row("seven")], 8);
    assert_eq!(view.apply_delta(&delta(1, vec![patch])), Ok(DeltaOutcome::Applied));
    assert_eq!(view.row(bid(1), 0), None);
    assert_eq!(view.row(bid(1), 7).map(|r| r.text.as_str()), Some("seven"));
    assert_eq!(view.block(bid(1)).unwrap().revision, 6);
    // The rest is fetched again, at revision 6.
    let request = fetches(&view.frame(T0, 0).requests).remove(0);
    assert_eq!((request.first_row, request.max_rows), (0, 7));
    view.apply_rows(T0, &request, &answer(1, 6, 8, &request)).unwrap();

    // A patch for the revision the view holds is applied on top: 6 → 9 in one step.
    let patch = rows_from(1, 6, 9, 0, vec![row("zero")], 8);
    assert_eq!(view.apply_delta(&delta(2, vec![patch])), Ok(DeltaOutcome::Applied));
    let text = |row| view.row(bid(1), row).map(|r| r.text.as_str());
    assert_eq!((text(0), text(1), text(7)), (Some("zero"), Some("b1r1"), Some("seven")));

    // Two patches in one delta chain: 9 → 10 → 11. A patch that skips a revision does not.
    let chain = vec![
        rows_from(1, 9, 10, 1, vec![row("one")], 8),
        rows_from(1, 10, 11, 2, vec![row("two")], 8),
    ];
    assert_eq!(view.apply_delta(&delta(3, chain)), Ok(DeltaOutcome::Applied));
    let text = |row| view.row(bid(1), row).map(|r| r.text.as_str());
    assert_eq!((text(0), text(1), text(2)), (Some("zero"), Some("one"), Some("two")));
    let skipping = rows_from(1, 12, 13, 3, vec![row("three")], 8);
    assert_eq!(view.apply_delta(&delta(4, vec![skipping])), Ok(DeltaOutcome::Applied));
    let text = |row| view.row(bid(1), row).map(|r| r.text.as_str());
    assert_eq!((text(0), text(2), text(3)), (None, None, Some("three")));
    view.validate().unwrap();
}
