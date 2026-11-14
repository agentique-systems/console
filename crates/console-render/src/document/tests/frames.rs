//! The subscription window, layout changes, auto-collapse, and scroll restore (brief tests
//! 7 and 8; spec §6.5 "Viewport subscriptions", §5.5 item 6, §4.6).

use console_domain::{BlockId, ScrollAnchor};

use super::*;
use crate::LayoutKey;

/// 100 blocks of 5 rows under a viewport of 10 rows, with a margin of 4 blocks.
fn hundred_blocks() -> DocumentView {
    let mut view = view_with(ViewLimits { margin_blocks: 4, ..limits() });
    view.apply_subscribe(&snapshot(0, (0..100).map(|n| info(n, 5)).collect())).unwrap();
    view
}

/// The `(first, last)` block numbers of a fixed window.
fn range_of(window: &pb::ViewportWindow) -> (BlockId, BlockId) {
    assert!(!window.follow_tail);
    (
        BlockId::from_bytes(&window.first_block).unwrap(),
        BlockId::from_bytes(&window.last_block).unwrap(),
    )
}

// ---- window (test 7) --------------------------------------------------------------------

#[test]
fn scrolling_within_the_margin_keeps_the_window_and_leaving_it_moves_it_once() {
    let mut view = hundred_blocks();
    // Following: the tail window of the subscribe request is still right.
    assert!(windows(&view.frame(T0, 0).requests).is_empty());

    // Scroll into the history: blocks 50 and 51 are visible; the window is those plus four
    // blocks on each side.
    view.scroll_to_offset(50 * 5 * ROW);
    let sent = windows(&view.frame(T0, 0).requests);
    assert_eq!(sent.len(), 1);
    assert_eq!(range_of(&sent[0]), (bid(46), bid(55)));
    assert!(windows(&view.frame(T0, 0).requests).is_empty(), "sent once, not every frame");

    // Row by row: the visible blocks stay within half the margin (2 blocks) of the window's
    // edges for ten rows, and no frame moves the window.
    let mut moved = Vec::new();
    for step in 1..=10 {
        view.scroll_by(ROW as i64);
        let plan = view.frame(T0, 0);
        assert!(windows(&plan.requests).is_empty(), "window moved after {step} rows");
        moved.push(plan.top_offset);
    }
    assert_eq!(moved.last(), Some(&(260 * ROW)));

    // The eleventh row brings block 54 into view: 54 + 2 is past the window's last block.
    view.scroll_by(ROW as i64);
    let sent = windows(&view.frame(T0, 0).requests);
    assert_eq!(sent.len(), 1);
    assert_eq!(range_of(&sent[0]), (bid(48), bid(58)));
    // And back up by a row: still inside the new window.
    view.scroll_by(-(ROW as i64));
    assert!(windows(&view.frame(T0, 0).requests).is_empty());
}

#[test]
fn the_window_follows_the_tail_while_the_viewport_follows_output() {
    let mut view = hundred_blocks();
    view.scroll_to_offset(50 * 5 * ROW);
    assert!(!windows(&view.frame(T0, 0).requests)[0].follow_tail);

    // End: one request for the tail, sized to the visible blocks plus the margin.
    view.scroll_to_end();
    let sent = windows(&view.frame(T0, 0).requests);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].follow_tail);
    assert_eq!(sent[0].tail_blocks, 2 + 4);
    assert!(sent[0].first_block.is_empty() && sent[0].last_block.is_empty());

    // New blocks at the end: the daemon's tail window moves by itself; nothing is sent.
    for n in 100..140 {
        view.apply_delta(&delta(n - 99, vec![opened(active(n, 5), Some(n - 1))])).unwrap();
        assert!(windows(&view.frame(T0, 0).requests).is_empty(), "block {n}");
    }

    // A much taller viewport sees more blocks than the tail covers: one request.
    view.set_viewport_height(60 * ROW);
    let sent = windows(&view.frame(T0, 0).requests);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].tail_blocks, 12 + 4);
}

#[test]
fn a_window_whose_edge_block_is_removed_is_sent_again() {
    let mut view = hundred_blocks();
    view.scroll_to_offset(50 * 5 * ROW);
    assert_eq!(range_of(&windows(&view.frame(T0, 0).requests)[0]), (bid(46), bid(55)));
    view.apply_delta(&delta(1, vec![removed(46)])).unwrap();
    let sent = windows(&view.frame(T0, 0).requests);
    assert_eq!(sent.len(), 1);
    assert_eq!(range_of(&sent[0]), (bid(45), bid(55)));
}

#[test]
fn the_subscribe_request_carries_the_window_in_effect() {
    let mut view = hundred_blocks();
    view.scroll_to_offset(50 * 5 * ROW);
    view.frame(T0, 0);
    view.connection_reset();
    let plan = view.frame(T0, 0);
    let [Request::Subscribe(request)] = plan.requests.as_slice() else {
        panic!("expected only a subscribe request, got {:?}", plan.requests);
    };
    assert_eq!(range_of(request.window.as_ref().unwrap()), (bid(46), bid(55)));
}

// ---- layout (test 8) --------------------------------------------------------------------

#[test]
fn a_width_change_keeps_the_anchor_and_asks_for_rows_at_the_new_width() {
    let mut view = hundred_blocks();
    view.scroll_to_offset(50 * 5 * ROW + 3 * ROW); // row 3 of block 50
    let blocks: Vec<(u64, u64)> = (0..100).map(|n| (n, 5)).collect();
    load_all(&mut view, &blocks);
    assert!(view.row(bid(51), 0).is_some());
    assert!(view.set_measured(bid(50), 1, 5 * ROW + 7));
    let pending = fetches(&{
        // Bring an unloaded block into view so that a request is in flight.
        view.scroll_by(5 * ROW as i64);
        view.frame(T0, 0).requests
    });
    assert!(!pending.is_empty());
    view.scroll_by(-(5 * ROW as i64));
    view.frame(T0, 0);
    let anchor = ScrollAnchor { block: Some(bid(50)), row: 3 };
    assert_eq!(view.viewport().anchor, anchor);

    // 80 → 120 columns, a taller font.
    let new_key = LayoutKey { width_cols: 120, metrics: 2 };
    view.set_layout(120, 12, new_key);
    assert_eq!(view.cols(), 120);
    assert_eq!(view.row_cache_bytes(), 0, "rows are laid out for a width");
    // Measured heights are void: the block is 5 rows at the new row height, plus the 7 units
    // the layout had added.
    assert_eq!(view.index().height_of(bid(50)), Some((5 * 12 + 7, false)));

    let plan = view.frame(T0, 0);
    assert_eq!(plan.top_offset, 50 * 5 * 12 + 3 * 12, "the same row of the same block is on top");
    assert_eq!((plan.visible[0].block.id, plan.visible[0].rows.clone()), (bid(50), 3..5));
    let requests = plan.requests;
    assert_eq!(view.viewport().anchor, anchor);
    assert!(!view.viewport().follow_output);

    // The window is sent again with the new width, then the visible rows are asked for.
    let Request::SetWindow(window) = &requests[0] else { panic!("expected the window first") };
    assert_eq!(window.cols, 120);
    let asked = fetches(&requests);
    assert_eq!(asked.len(), 3);
    assert!(asked.iter().all(|request| request.cols == 120));
    assert_eq!(asked[0].block_id, bid(50).to_bytes());

    // A response for the old width is not stored.
    let before = view.stats().discarded_fetches;
    view.apply_rows(T0, &pending[0], &answer(53, 1, 5, &pending[0])).unwrap();
    assert_eq!(view.stats().discarded_fetches, before + 1);
    assert_eq!(view.row_cache_bytes(), 0);

    // The responses for the new width are, with the row counts of that width.
    for request in &asked {
        let n = (50..53).find(|n| bid(*n).to_bytes() == request.block_id[..]).unwrap();
        let reflowed = pb::BlockRowsResponse {
            revision: 1,
            row_count: 4,
            first_row: 0,
            rows: rows_of(n, 0..4),
        };
        view.apply_rows(T0, request, &reflowed).unwrap();
    }
    assert_eq!(view.block(bid(50)).unwrap().row_count, 4);
    assert!(view.row(bid(50), 3).is_some());
    view.validate().unwrap();
}

#[test]
fn a_font_change_at_the_same_width_keeps_the_rows() {
    let mut view = hundred_blocks();
    view.scroll_to_offset(50 * 5 * ROW);
    load_all(&mut view, &(0..100).map(|n| (n, 5)).collect::<Vec<_>>());
    let bytes = view.row_cache_bytes();
    view.set_layout(COLS, 14, LayoutKey { width_cols: COLS, metrics: 9 });
    assert_eq!(view.row_cache_bytes(), bytes);
    let plan = view.frame(T0, 0);
    assert_eq!(plan.top_offset, 50 * 5 * 14);
    assert!(plan.requests.iter().all(|r| !matches!(r, Request::SetWindow(_))));
}

// ---- measured heights -------------------------------------------------------------------

#[test]
fn measured_heights_position_the_blocks_and_stale_ones_are_ignored() {
    let mut view = subscribed(0, vec![info(1, 2), info(2, 2), active(3, 2)]);
    view.scroll_to_offset(0);
    assert!(!view.frame(T0, 0).visible[0].measured);
    assert!(view.set_measured(bid(1), 1, 2 * ROW + 6));
    assert!(!view.set_measured(bid(2), 7, 999), "not the block's revision");
    assert!(!view.set_measured(bid(9), 1, 999), "not a block");
    let plan = view.frame(T0, 0);
    let tops: Vec<(u64, u64, bool)> =
        plan.visible.iter().map(|v| (v.top, v.height, v.measured)).collect();
    assert_eq!(tops, vec![(0, 26, true), (26, 20, false), (46, 20, false)]);
}

// ---- auto-collapse (spec §4.6) ----------------------------------------------------------

#[test]
fn a_long_closed_block_shows_a_head_and_a_tail() {
    // The limit is 200 rows, with previews of 5 rows.
    let mut view = subscribed(0, vec![info(1, 1_000), info(2, 1)]);
    assert_eq!(view.hidden_rows(bid(1)), Some(5..995));
    assert_eq!(view.hidden_rows(bid(2)), None);
    // 5 head rows, one row for the hidden ones, 5 tail rows.
    assert_eq!(view.index().height_of(bid(1)), Some((11 * ROW, false)));

    view.scroll_to_offset(0);
    let plan = view.frame(T0, 0);
    let shown = &plan.visible[0];
    assert_eq!((shown.rows.clone(), shown.tail_rows.clone()), (0..5, 995..999));
    assert_eq!(shown.hidden, Some(5..995));
    // Only the previews are fetched, never the hidden rows.
    assert_eq!(fetch_list(&plan.requests), vec![(bid(1), 0, 5), (bid(1), 995, 5)]);
    let tail = fetches(&plan.requests).remove(1);

    assert!(fetches(&view.frame(T0, 0).requests).is_empty());
    view.apply_rows(T0, &tail, &answer(1, 1, 1_000, &tail)).unwrap();
    let plan = view.frame(T0, 0);
    let loaded: Vec<u64> = plan.visible[0].loaded.iter().map(|(n, _)| *n).collect();
    assert_eq!(loaded, vec![995, 996, 997, 998]);
}

#[test]
fn expanding_shows_every_row_and_an_active_block_is_never_collapsed() {
    let mut view = subscribed(0, vec![info(1, 1_000), active(2, 1_000)]);
    assert_eq!(view.index().height_of(bid(2)), Some((1_000 * ROW, false)));
    assert_eq!(view.hidden_rows(bid(2)), None);

    assert!(view.set_measured(bid(1), 1, 123));
    assert!(view.set_expanded(bid(1), true));
    assert_eq!(view.hidden_rows(bid(1)), None);
    // The old height is void. The estimate keeps what the layout added to the rows (13).
    assert_eq!(view.index().height_of(bid(1)), Some((1_000 * ROW + 13, false)));
    assert!(view.set_expanded(bid(1), false));
    assert_eq!(view.index().height_of(bid(1)), Some((11 * ROW + 13, false)));
    assert!(!view.set_expanded(bid(9), true));

    // The active block collapses when it finishes.
    let finished = pb::BlockInfo { revision: 2, ..info(2, 1_000) };
    view.apply_delta(&delta(1, vec![changed(finished)])).unwrap();
    assert_eq!(view.hidden_rows(bid(2)), Some(5..995));
    assert_eq!(view.index().total_height(), 22 * ROW + 13);
    view.validate().unwrap();
}

// ---- restore ----------------------------------------------------------------------------

#[test]
fn a_restored_scroll_position_takes_effect_when_the_block_list_arrives() {
    let mut view = view();
    view.restore_viewport(ScrollAnchor { block: Some(bid(50)), row: 2 }, false);
    view.frame(T0, 0);
    assert!(view.viewport().follow_output, "nothing to restore against yet");
    view.apply_subscribe(&snapshot(0, (0..100).map(|n| info(n, 5)).collect())).unwrap();
    let plan = view.frame(T0, 0);
    assert_eq!(plan.top_offset, 50 * 5 * ROW + 2 * ROW);
    assert_eq!(view.viewport().anchor, ScrollAnchor { block: Some(bid(50)), row: 2 });
    assert!(!view.viewport().follow_output);

    // A block that the snapshot does not contain is gone: the viewport ends up at the end.
    let mut view = view_with(limits());
    view.restore_viewport(ScrollAnchor { block: Some(bid(500)), row: 0 }, false);
    view.apply_subscribe(&snapshot(0, (0..100).map(|n| info(n, 5)).collect())).unwrap();
    assert_eq!(view.frame(T0, 0).top_offset, 490 * ROW);

    // A scroll before the list arrives cancels the restore.
    let mut view = view_with(limits());
    view.restore_viewport(ScrollAnchor { block: Some(bid(50)), row: 2 }, false);
    view.scroll_to_end();
    view.apply_subscribe(&snapshot(0, (0..100).map(|n| info(n, 5)).collect())).unwrap();
    assert_eq!(view.frame(T0, 0).top_offset, 490 * ROW);
    assert!(view.viewport().follow_output);
}

// ---- measured heights and what voids them (review finding 1) ---------------------------

#[test]
fn a_height_measured_before_the_new_row_count_arrives_is_dropped() {
    // `set_layout` → `frame` → `set_measured` → `apply_rows`.
    let mut view = subscribed(0, vec![info(1, 8), info(2, 8)]);
    view.scroll_to_offset(0);
    load_all(&mut view, &[(1, 8), (2, 8)]);
    measure_visible(&mut view);
    assert_eq!(view.index().height_of(bid(1)), Some((8 * ROW + CHROME, true)));

    // A narrower pane with the same font. The caller's key does not even change: the new
    // width alone voids every measured height.
    view.set_layout(40, ROW, KEY);
    assert_eq!(view.index().height_of(bid(1)), Some((8 * ROW + CHROME, false)));
    let requests = fetches(&view.frame(T0, 0).requests);
    assert_eq!((requests[0].block_id.as_slice(), requests[0].cols), (&bid(1).to_bytes()[..], 40));

    // The UI lays the blocks out with what it has: the row counts of the old width.
    measure_visible(&mut view);
    assert_eq!(view.index().height_of(bid(1)), Some((8 * ROW + CHROME, true)));

    // The rows for the new width arrive: 16 of them, at the same revision. The height that
    // was measured for 8 rows must not survive.
    let reflowed =
        pb::BlockRowsResponse { revision: 1, row_count: 16, first_row: 0, rows: rows_of(1, 0..8) };
    view.apply_rows(T0, &requests[0], &reflowed).unwrap();
    assert_eq!(view.block(bid(1)).unwrap().row_count, 16);
    assert_eq!(view.index().height_of(bid(1)), Some((16 * ROW + CHROME, false)));
    assert!(!view.frame(T0, 0).visible[0].measured, "the UI is told to lay the block out again");
    assert_heights_fresh(&view);
    view.validate().unwrap();
}

#[test]
fn a_new_row_count_at_the_same_revision_voids_the_measured_height() {
    let mut view = subscribed(0, vec![info(1, 8), active(2, 4)]);
    // Heights without chrome, so that the estimates below are the rows alone.
    assert!(view.set_measured(bid(1), 1, 8 * ROW));
    assert!(view.set_measured(bid(2), 1, 4 * ROW));

    // `block_changed` with the same revision and the same count: the height stands.
    let touched = pb::BlockInfo { updated_ms: 5, ..info(1, 8) };
    view.apply_delta(&delta(1, vec![changed(touched)])).unwrap();
    assert_eq!(view.index().height_of(bid(1)), Some((8 * ROW, true)));
    // The same revision laid out with another count: void.
    view.apply_delta(&delta(2, vec![changed(info(1, 12))])).unwrap();
    assert_eq!(view.index().height_of(bid(1)), Some((12 * ROW, false)));

    // A `rows` op that changes the count without a new revision: void as well.
    let grown = rows_from(2, 1, 1, 4, rows_of(2, 4..6), 6);
    view.apply_delta(&delta(3, vec![grown])).unwrap();
    assert_eq!(view.index().height_of(bid(2)), Some((6 * ROW, false)));
    // One that changes neither: the height stands.
    assert!(view.set_measured(bid(2), 1, 6 * ROW));
    let rewritten = rows_from(2, 1, 1, 0, rows_of(2, 0..1), 6);
    view.apply_delta(&delta(4, vec![rewritten])).unwrap();
    assert_eq!(view.index().height_of(bid(2)), Some((6 * ROW, true)));
    view.validate().unwrap();
}

// ---- expansion is the user's (review finding 8) -----------------------------------------

#[test]
fn an_expanded_block_stays_expanded_whatever_the_daemon_sends() {
    let mut view = subscribed(0, vec![info(1, 1_000), active(2, 1)]);
    assert!(view.set_expanded(bid(1), true));
    assert!(view.set_expanded(bid(2), true));

    // A delta with new metadata and a new revision.
    let moved = pb::BlockInfo { revision: 2, updated_ms: 9, ..info(1, 1_000) };
    view.apply_delta(&delta(1, vec![changed(moved)])).unwrap();
    assert_eq!(view.hidden_rows(bid(1)), None);
    // A reflow at the same revision.
    let reflowed = pb::BlockInfo { revision: 2, ..info(1, 2_000) };
    view.apply_delta(&delta(2, vec![changed(reflowed)])).unwrap();
    assert_eq!(view.hidden_rows(bid(1)), None);
    assert_eq!(view.index().height_of(bid(1)), Some((2_000 * ROW, false)));

    // An active block the user expanded grows past the limit and finishes: not collapsed.
    let burst = rows_op(2, 2, 1, rows_of(2, 1..300), 300);
    let finished = pb::BlockInfo { revision: 3, ..info(2, 300) };
    view.apply_delta(&delta(3, vec![burst, changed(finished)])).unwrap();
    assert_eq!(view.hidden_rows(bid(2)), None);

    // A snapshot keeps the choice for the blocks that are still there.
    let again = pb::BlockInfo { revision: 7, ..info(1, 3_000) };
    view.apply_subscribe(&snapshot(9, vec![again, info(3, 1_000)])).unwrap();
    assert_eq!(view.hidden_rows(bid(1)), None);
    assert_eq!(view.hidden_rows(bid(3)), Some(5..995), "a block the user did not expand");

    // Collapsing again is the user's choice too.
    assert!(view.set_expanded(bid(1), false));
    assert_eq!(view.hidden_rows(bid(1)), Some(5..2_995));
    view.validate().unwrap();
}

// ---- chrome in estimates (review round 2, finding 2) ---------------------------------------

/// What the test UI would measure for every block of the document together.
fn laid_out_total(view: &DocumentView) -> u64 {
    order(view).into_iter().map(|id| ui_height(view, id)).sum()
}

#[test]
fn an_active_block_that_grows_row_by_row_does_not_shift_a_following_viewport() {
    // History, then the active block. The UI lays every block out with 7 units of chrome
    // on top of its rows.
    let mut view = subscribed(0, vec![info(1, 30), active(2, 1)]);
    measure_visible(&mut view);
    assert_eq!(view.index().total_height(), laid_out_total(&view));

    for n in 1..=20u64 {
        // One more row, one more revision: the block's measured height is void.
        let ops = vec![rows_op(2, n + 1, n, rows_of(2, n..n + 1), n + 1)];
        view.apply_delta(&delta(n, ops)).unwrap();
        // The frame right after the delta, before the UI has laid the block out again. The
        // estimate already includes the chrome the UI added last time, so the viewport's
        // bottom edge is where the UI's content ends.
        let before = view.frame(T0, 0).top_offset;
        assert!(!view.index().height_of(bid(2)).unwrap().1, "an estimate");
        assert_eq!(before + 10 * ROW, laid_out_total(&view), "row {n}");
        // The UI lays the block out and reports the height: nothing moves.
        measure_visible(&mut view);
        assert!(view.index().height_of(bid(2)).unwrap().1, "measured");
        assert_eq!(view.frame(T0, 0).top_offset, before, "row {n}: the layout moved the view");
    }
    assert!(view.viewport().follow_output);
    view.validate().unwrap();
}

#[test]
fn a_block_that_grows_above_or_below_an_anchored_viewport_does_not_shift_it() {
    // An active block (say, a background job's output) above a long block the user reads.
    let mut view = subscribed(0, vec![active(1, 1), info(2, 30), active(3, 1)]);
    view.scroll_to_offset(0);
    measure_visible(&mut view);
    // The user reads block 2 from its sixth row.
    view.scroll_to_offset(ui_height(&view, bid(1)) + 5 * ROW);
    measure_visible(&mut view);
    let anchor = view.viewport().anchor;
    assert_eq!(anchor, ScrollAnchor { block: Some(bid(2)), row: 5 });

    for n in 1..=20u64 {
        // Both active blocks grow by a row: the one above the viewport and the one below.
        let ops = vec![
            rows_op(1, n + 1, n, rows_of(1, n..n + 1), n + 1),
            rows_op(3, n + 1, n, rows_of(3, n..n + 1), n + 1),
        ];
        view.apply_delta(&delta(n, ops)).unwrap();
        // Before the UI lays anything out again, block 2 already is where the UI will put
        // it: right under block 1 as the UI measures it.
        let plan = view.frame(T0, 0);
        let (shown, on_screen) =
            (plan.visible[0].block.id, plan.visible[0].top as i64 - plan.top_offset as i64);
        assert_eq!((shown, on_screen), (bid(2), -(5 * ROW as i64)), "row {n}");
        let top = plan.top_offset;
        assert_eq!(view.index().offset_of(bid(2)), Some(ui_height(&view, bid(1))), "row {n}");
        // Laying out what is on screen changes nothing, on screen or in the scroll bar.
        measure_visible(&mut view);
        assert_eq!(view.frame(T0, 0).top_offset, top);
        assert_eq!(view.viewport().anchor, anchor);
    }
    // (Block 3 was never on screen, so nothing is known about its chrome yet.)
    let above = ui_height(&view, bid(1)) + ui_height(&view, bid(2));
    assert_eq!(view.index().offset_of(bid(3)), Some(above));
    view.validate().unwrap();
}

#[test]
fn chrome_is_what_the_layout_added_to_the_rows() {
    let mut view = subscribed(0, vec![active(1, 4), info(2, 1_000)]);
    // 4 rows of 10 units and a header of 25.
    assert!(view.set_measured(bid(1), 1, 65));
    view.apply_delta(&delta(1, vec![rows_op(1, 2, 4, rows_of(1, 4..6), 6)])).unwrap();
    assert_eq!(view.index().height_of(bid(1)), Some((6 * ROW + 25, false)));
    // A height below the rows' own: no chrome, not a negative one.
    assert!(view.set_measured(bid(1), 2, 10));
    view.apply_delta(&delta(2, vec![rows_op(1, 3, 6, rows_of(1, 6..7), 7)])).unwrap();
    assert_eq!(view.index().height_of(bid(1)), Some((7 * ROW, false)));
    // A collapsed block: the chrome is counted over the rows it shows (5 + 1 + 5).
    assert!(view.set_measured(bid(2), 1, 11 * ROW + 9));
    let touched = pb::BlockInfo { revision: 2, ..info(2, 1_000) };
    view.apply_delta(&delta(3, vec![changed(touched)])).unwrap();
    assert_eq!(view.index().height_of(bid(2)), Some((11 * ROW + 9, false)));
    // A snapshot keeps it for the blocks that stay.
    assert!(view.set_measured(bid(1), 3, 7 * ROW + 4));
    let again = pb::BlockInfo { revision: 9, ..active(1, 3) };
    view.apply_subscribe(&snapshot(5, vec![again])).unwrap();
    assert_eq!(view.index().height_of(bid(1)), Some((3 * ROW + 4, false)));
    view.validate().unwrap();
}
