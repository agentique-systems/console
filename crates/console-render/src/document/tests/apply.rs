//! Subscribe responses and each delta op (brief tests 1, 2, 10), and malformed messages.

use console_domain::{
    BlockKind, BlockLifecycle, CommandMeta, ExitInfo, IdError, ScrollAnchor, Timestamp, Trust,
};

use super::*;

// ---- subscribe (test 1) -----------------------------------------------------------------

#[test]
fn a_new_view_asks_to_subscribe_from_nothing_following_the_tail() {
    let mut view = view();
    assert!(!view.is_live());
    let plan = view.frame(T0, 0);
    assert!(plan.visible.is_empty());
    let [Request::Subscribe(request)] = plan.requests.as_slice() else {
        panic!("expected one subscribe request, got {:?}", plan.requests);
    };
    let request = request.clone();
    assert_eq!(request.document_id, doc().to_bytes());
    assert_eq!(request.last_seq, 0);
    assert_eq!(request.cols, COLS);
    let window = request.window.clone().unwrap();
    assert!(window.follow_tail);
    assert_eq!(window.tail_blocks, 2, "the margin");
    assert_eq!(request, view.subscribe_request());
    // Asked once: nothing more until the response arrives.
    assert!(view.frame(T0, 0).requests.is_empty());
}

#[test]
fn a_snapshot_builds_the_block_list_and_the_index() {
    let mut view = view();
    view.frame(T0, 0);
    view.apply_subscribe(&snapshot(7, vec![info(1, 3), info(2, 0), info(3, 40)])).unwrap();
    assert!(view.is_live());
    assert_eq!(view.last_seq(), 7);
    assert_eq!(view.block_count(), 3);
    assert_eq!(order(&view), vec![bid(1), bid(2), bid(3)]);
    assert_eq!(view.index().total_height(), 43 * ROW);
    assert_eq!(view.index().offset_of(bid(3)), Some(3 * ROW));
    assert_eq!(view.block_at(2).map(|b| b.id), Some(bid(3)));
    assert_eq!(view.block(bid(3)).unwrap().row_count, 40);
    view.validate().unwrap();
}

#[test]
fn a_frame_lists_the_visible_blocks_and_requests_exactly_the_missing_rows() {
    let mut view = subscribed(1, vec![info(1, 3), info(2, 0), info(3, 40)]);
    // Following output: the viewport shows the last ten rows, 30..40 of block 3.
    let plan = view.frame(T0, 0);
    assert_eq!(plan.top_offset, 33 * ROW);
    assert_eq!(plan.visible.len(), 1);
    let shown = &plan.visible[0];
    assert_eq!((shown.block.id, shown.index, shown.top), (bid(3), 2, 3 * ROW));
    assert_eq!(shown.rows, 30..40);
    assert_eq!(shown.span, 30 * ROW..40 * ROW);
    assert!(shown.loaded.is_empty());
    assert!(!shown.measured);
    // Chunks of 8 rows: 24..32 and 32..40 hold the visible rows; whole chunks are fetched.
    assert_eq!(fetch_list(&plan.requests), vec![(bid(3), 24, 8), (bid(3), 32, 8)]);
    let requests = fetches(&plan.requests);
    assert!(requests.iter().all(|r| r.cols == COLS && r.document_id == doc().to_bytes()));

    // In flight: not asked again.
    assert!(fetches(&view.frame(T0, 0).requests).is_empty());
    for request in &requests {
        view.apply_rows(T0, request, &answer(3, 1, 40, request)).unwrap();
    }
    let plan = view.frame(T0, 0);
    assert!(plan.requests.is_empty(), "everything visible is loaded");
    let loaded: Vec<(u64, &str)> =
        plan.visible[0].loaded.iter().map(|(n, row)| (*n, row.text.as_str())).collect();
    let expected: Vec<(u64, String)> = (30..40).map(|n| (n, format!("b3r{n}"))).collect();
    assert_eq!(loaded, expected.iter().map(|(n, t)| (*n, t.as_str())).collect::<Vec<_>>());
    // The style runs came through.
    let run = plan.visible[0].loaded[0].1.runs[0];
    assert_eq!(
        (run.cells, run.fg, run.bg, run.attrs),
        (5, ColorData::Indexed(2), ColorData::Default, 1)
    );
}

#[test]
fn a_fetch_is_trimmed_to_the_rows_the_chunk_lacks_and_to_the_block() {
    // 21 rows: the last chunk is 16..21. Rows 18..21 arrive in a delta first.
    let mut view = subscribed(1, vec![active(1, 21)]);
    view.frame(T0, 0);
    let outcome = view.apply_delta(&delta(2, vec![rows_op(1, 2, 18, rows_of(1, 18..21), 21)]));
    assert_eq!(outcome, Ok(DeltaOutcome::Applied));
    // An earlier frame asked for 8..16 and 16..21 at revision 1; those are still in flight.
    assert!(fetches(&view.frame(T0, 0).requests).is_empty());
    view.connection_reset();
    view.frame(T0, 0);
    view.apply_subscribe(&replay(2)).unwrap();
    let plan = view.frame(T0, 0);
    // Chunk 8..16 lacks all its rows; chunk 16..21 lacks 16 and 17.
    assert_eq!(fetch_list(&plan.requests), vec![(bid(1), 8, 8), (bid(1), 16, 2)]);
}

#[test]
fn a_paged_snapshot_becomes_visible_only_when_complete() {
    let mut view = subscribed(3, vec![info(1, 5)]);
    view.apply_subscribe(&page(9, 0, 4, vec![info(2, 1), info(3, 1)], true)).unwrap();
    view.apply_subscribe(&page(9, 1, 4, vec![info(4, 1)], true)).unwrap();
    // Still the old document.
    assert_eq!(order(&view), vec![bid(1)]);
    assert_eq!(view.last_seq(), 3);
    assert_eq!(view.frame(T0, 0).visible[0].block.id, bid(1));
    assert_eq!(view.memory().pending_snapshot_blocks, 3);

    view.apply_subscribe(&page(9, 2, 4, vec![info(5, 1)], false)).unwrap();
    assert_eq!(order(&view), vec![bid(2), bid(3), bid(4), bid(5)]);
    assert_eq!(view.last_seq(), 9);
    assert!(view.block(bid(1)).is_none());
    assert_eq!(view.memory().pending_snapshot_blocks, 0);
    view.validate().unwrap();
}

#[test]
fn a_snapshot_keeps_rows_and_heights_of_unchanged_blocks_only() {
    let mut view = subscribed(1, vec![info(1, 4), info(2, 4)]);
    load_all(&mut view, &[(1, 4), (2, 4)]);
    assert!(view.set_measured(bid(1), 1, 55));
    assert!(view.set_measured(bid(2), 1, 66));

    let moved = pb::BlockInfo { revision: 2, ..info(2, 4) };
    view.apply_subscribe(&snapshot(5, vec![info(1, 4), moved, info(3, 1)])).unwrap();
    assert_eq!(view.row(bid(1), 0).map(|r| r.text.as_str()), Some("b1r0"));
    assert_eq!(view.index().height_of(bid(1)), Some((55, true)));
    assert_eq!(view.row(bid(2), 0), None, "revision moved: rows dropped");
    // An estimate again: its 4 rows plus the 26 units the layout had added to them.
    assert_eq!(view.index().height_of(bid(2)), Some((4 * ROW + 26, false)));
    view.validate().unwrap();
}

#[test]
fn a_bad_snapshot_changes_nothing_and_is_asked_for_once_more() {
    let mut view = subscribed(3, vec![info(1, 5)]);
    let error = view.apply_subscribe(&snapshot(9, vec![info(2, 1), info(2, 1)]));
    assert_eq!(error, Err(ViewError::DuplicateBlock(bid(2))));
    assert_eq!((order(&view), view.last_seq()), (vec![bid(1)], 3));
    // The first refusal: the view asks again, for a snapshot.
    assert_eq!(view.sync_state(), SyncState::AwaitingSnapshot { ignored_replays: 0 });
    let request = subscribe_of(&mut view);
    assert_eq!((request.last_seq, request.force_snapshot), (3, true));

    // The second refusal in a row: the view gives up and says why.
    let error = view.apply_subscribe(&page(10, 1, 4, vec![], false));
    assert_eq!(error, Err(ViewError::SnapshotPageMismatch));
    assert_eq!(view.sync_state(), SyncState::Failed { reason: ViewError::SnapshotPageMismatch });
    assert!(idle(&mut view, 50).is_empty(), "a failed view asks for nothing");
    assert_eq!((order(&view), view.last_seq()), (vec![bid(1)], 3), "and shows what it had");
    assert_eq!(view.stats().rejected_messages, 2);

    // A view that gave up takes no subscribe response, not even a complete snapshot.
    view.apply_subscribe(&snapshot(11, vec![info(1, 5), info(3, 1)])).unwrap();
    assert!(matches!(view.sync_state(), SyncState::Failed { .. }));
    assert_eq!((order(&view), view.stats().ignored_while_failed), (vec![bid(1)], 1));

    // Only the caller can start it again.
    view.connection_reset();
    assert_eq!(view.sync_state(), SyncState::AwaitingSnapshot { ignored_replays: 0 });
    assert!(subscribe_of(&mut view).force_snapshot);
    view.apply_subscribe(&snapshot(11, vec![info(1, 5), info(3, 1)])).unwrap();
    assert_eq!(view.sync_state(), SyncState::Live);
    assert!(!view.subscribe_request().force_snapshot);
}

// ---- delta ops (test 2) -----------------------------------------------------------------

#[test]
fn opened_blocks_land_first_in_the_middle_and_last() {
    let mut view = subscribed(0, vec![]);
    let ops = vec![opened(info(1, 1), None), opened(info(3, 3), Some(1))];
    assert_eq!(view.apply_delta(&delta(1, ops)), Ok(DeltaOutcome::Applied));
    // First, middle, and after a block opened by the same delta.
    let ops =
        vec![opened(info(0, 2), None), opened(info(2, 2), Some(1)), opened(info(4, 4), Some(3))];
    assert_eq!(view.apply_delta(&delta(2, ops)), Ok(DeltaOutcome::Applied));
    assert_eq!(order(&view), vec![bid(0), bid(1), bid(2), bid(3), bid(4)]);
    assert_eq!(view.index().offset_of(bid(3)), Some(5 * ROW));
    assert_eq!(view.last_seq(), 2);
    view.validate().unwrap();
}

#[test]
fn block_changed_updates_metadata_and_the_estimate() {
    let mut view = subscribed(0, vec![active(1, 4), info(2, 4)]);
    assert!(view.set_measured(bid(1), 1, 99));
    let mut update = active(1, 9);
    update.revision = 2;
    update.lifecycle = pb::BlockLifecycle::Interrupted as i32;
    update.updated_ms = 77;
    assert_eq!(view.apply_delta(&delta(1, vec![changed(update)])), Ok(DeltaOutcome::Applied));
    let block = view.block(bid(1)).unwrap();
    assert_eq!(
        (block.revision, block.row_count, block.lifecycle),
        (2, 9, BlockLifecycle::Interrupted)
    );
    assert_eq!(block.updated_at, Timestamp(77));
    // A new revision is an estimate again (spec §5.6): the new rows, plus what the layout
    // had added to the old ones (99 − 4 rows = 59).
    assert_eq!(view.index().height_of(bid(1)), Some((9 * ROW + 59, false)));
    assert_eq!(view.index().offset_of(bid(2)), Some(9 * ROW + 59));

    // An older revision is ignored and counted.
    assert_eq!(view.apply_delta(&delta(2, vec![changed(active(1, 1))])), Ok(DeltaOutcome::Applied));
    assert_eq!(view.block(bid(1)).unwrap().revision, 2);
    assert_eq!(view.stats().stale_ops, 1);
}

#[test]
fn removing_a_block_keeps_a_viewport_anchored_next_to_it() {
    let blocks = (0..10).map(|n| info(n, 10)).collect();
    let mut view = subscribed(0, blocks);
    view.scroll_to_offset(42 * ROW); // row 2 of block 4
    view.frame(T0, 0);
    assert_eq!(view.viewport().anchor, ScrollAnchor { block: Some(bid(4)), row: 2 });

    // A block above the viewport goes: the content at the top edge does not move.
    assert_eq!(view.apply_delta(&delta(1, vec![removed(1)])), Ok(DeltaOutcome::Applied));
    let plan = view.frame(T0, 0);
    assert_eq!(plan.top_offset, 32 * ROW);
    assert_eq!((plan.visible[0].block.id, plan.visible[0].rows.clone()), (bid(4), 2..10));

    // The anchor block itself goes: the viewport moves to the top of the block after it.
    assert_eq!(view.apply_delta(&delta(2, vec![removed(4)])), Ok(DeltaOutcome::Applied));
    let plan = view.frame(T0, 0);
    assert_eq!(plan.visible[0].block.id, bid(5));
    assert_eq!(plan.top_offset, 30 * ROW);
    assert_eq!(view.viewport().anchor, ScrollAnchor { block: Some(bid(5)), row: 0 });
    assert_eq!(view.block_count(), 8);
    assert!(!view.viewport().follow_output);

    // Removing a block twice is counted, not an error.
    assert_eq!(view.apply_delta(&delta(3, vec![removed(4)])), Ok(DeltaOutcome::Applied));
    assert_eq!(view.stats().unknown_block_ops, 1);
    view.validate().unwrap();
}

#[test]
fn rows_replace_grow_and_shrink() {
    let mut view = subscribed(0, vec![active(1, 4)]);
    let text = |view: &DocumentView, row| view.row(bid(1), row).map(|r| r.text.clone());

    // Replace rows 1..3.
    let ops = vec![rows_op(1, 2, 1, vec![row("one"), row("two")], 4)];
    assert_eq!(view.apply_delta(&delta(1, ops)), Ok(DeltaOutcome::Applied));
    assert_eq!(text(&view, 0), None);
    assert_eq!(text(&view, 1).as_deref(), Some("one"));
    assert_eq!(view.block(bid(1)).unwrap().revision, 2);

    // Grow to 12 rows, across a chunk boundary (chunks of 8).
    let ops = vec![rows_op(1, 3, 2, rows_of(1, 2..12), 12)];
    assert_eq!(view.apply_delta(&delta(2, ops)), Ok(DeltaOutcome::Applied));
    assert_eq!(text(&view, 1).as_deref(), Some("one"), "rows outside the range stay");
    assert_eq!(text(&view, 2).as_deref(), Some("b1r2"));
    assert_eq!(text(&view, 11).as_deref(), Some("b1r11"));
    assert_eq!(view.block(bid(1)).unwrap().row_count, 12);
    assert_eq!(view.index().total_height(), 12 * ROW);

    // Shrink to 3 rows: rows past the end are gone.
    let ops = vec![rows_op(1, 4, 2, vec![row("last")], 3)];
    assert_eq!(view.apply_delta(&delta(3, ops)), Ok(DeltaOutcome::Applied));
    assert_eq!(text(&view, 2).as_deref(), Some("last"));
    assert_eq!(text(&view, 3), None);
    assert_eq!(text(&view, 9), None);
    assert_eq!(view.index().total_height(), 3 * ROW);

    // Shrink to nothing.
    assert_eq!(
        view.apply_delta(&delta(4, vec![rows_op(1, 5, 0, vec![], 0)])),
        Ok(DeltaOutcome::Applied)
    );
    assert_eq!(text(&view, 0), None);
    assert_eq!(view.row_cache_bytes(), 0);
    view.validate().unwrap();
}

#[test]
fn the_cursor_comes_with_rows_and_with_block_metadata() {
    // A snapshot names the block that holds the cursor (contract C-1.2).
    let at = |col, row| pb::Cursor {
        col,
        row,
        shape: pb::CursorShape::Underline as i32,
        visible: true,
        screen_first_row: None,
    };
    let data = |col, row| CursorData {
        col,
        row,
        shape: CursorShapeData::Underline,
        visible: true,
        screen_first_row: None,
    };
    let mut view = subscribed(0, vec![pb::BlockInfo { cursor: Some(at(0, 0)), ..active(1, 2) }]);
    assert_eq!(view.cursor(bid(1)), Some(data(0, 0)));

    let with_cursor = op(Wire::Rows(pb::RowsDelta {
        block_id: bid(1).to_bytes().to_vec(),
        revision: 2,
        first_row: 1,
        rows: vec![row("$ ls")],
        row_count: 2,
        cursor: Some(at(3, 1)),
        base_revision: 1,
        cols: 0,
    }));
    view.apply_delta(&delta(1, vec![with_cursor])).unwrap();
    assert_eq!(view.cursor(bid(1)), Some(data(3, 1)));
    assert_eq!(view.frame(T0, 0).visible[0].block.cursor, Some(data(3, 1)));

    // `block_changed` carries it too; a block that no longer holds the cursor says so.
    let moved = pb::BlockInfo { revision: 3, cursor: Some(at(5, 1)), ..active(1, 2) };
    view.apply_delta(&delta(2, vec![changed(moved)])).unwrap();
    assert_eq!(view.cursor(bid(1)), Some(data(5, 1)));
    let finished = pb::BlockInfo { revision: 4, ..info(1, 2) };
    view.apply_delta(&delta(3, vec![changed(finished)])).unwrap();
    assert_eq!(view.cursor(bid(1)), None);
    assert_eq!(view.stats().dropped_screen_first_rows, 0);
}

#[test]
fn the_screen_first_row_is_kept_up_to_the_cursors_row_and_dropped_past_it() {
    // Contract C-1.6: where the live screen begins, never past the cursor's row. A value past
    // it is dropped and counted; the cursor stays. Absent (an older daemon) is absent.
    let at = |row, first| pb::Cursor {
        col: 2,
        row,
        shape: pb::CursorShape::Block as i32,
        visible: true,
        screen_first_row: first,
    };
    let first_row = |view: &DocumentView| view.cursor(bid(1)).map(|c| (c.row, c.screen_first_row));
    let dropped = |view: &DocumentView| view.stats().dropped_screen_first_rows;

    // In a snapshot page.
    let view = subscribed(0, vec![pb::BlockInfo { cursor: Some(at(5, Some(3))), ..active(1, 8) }]);
    assert_eq!((first_row(&view), dropped(&view)), (Some((5, Some(3))), 0));
    let mut view =
        subscribed(0, vec![pb::BlockInfo { cursor: Some(at(5, Some(6))), ..active(1, 8) }]);
    assert_eq!((first_row(&view), dropped(&view)), (Some((5, None)), 1));
    assert!(view.is_live(), "nothing is refused for it");

    // In a `rows` op: equal to the row is kept (a screen whose cursor is on its top row).
    let rows = |revision, cursor| {
        op(Wire::Rows(pb::RowsDelta {
            block_id: bid(1).to_bytes().to_vec(),
            revision,
            first_row: 7,
            rows: vec![row("$ ls")],
            row_count: 8,
            cursor: Some(cursor),
            base_revision: revision - 1,
            cols: 0,
        }))
    };
    view.apply_delta(&delta(1, vec![rows(2, at(7, Some(7)))])).unwrap();
    assert_eq!((first_row(&view), dropped(&view)), (Some((7, Some(7))), 1));
    view.apply_delta(&delta(2, vec![rows(3, at(7, Some(u64::MAX)))])).unwrap();
    assert_eq!((first_row(&view), dropped(&view)), (Some((7, None)), 2));
    view.apply_delta(&delta(3, vec![rows(4, at(7, None))])).unwrap();
    assert_eq!((first_row(&view), dropped(&view)), (Some((7, None)), 2));
    view.apply_delta(&delta(4, vec![rows(5, at(7, Some(0)))])).unwrap();
    assert_eq!((first_row(&view), dropped(&view)), (Some((7, Some(0))), 2));

    // In `block_changed` and `block_opened`.
    let moved = pb::BlockInfo { revision: 6, cursor: Some(at(6, Some(9))), ..active(1, 8) };
    view.apply_delta(&delta(5, vec![changed(moved)])).unwrap();
    assert_eq!((first_row(&view), dropped(&view)), (Some((6, None)), 3));
    let opened = op(Wire::BlockOpened(pb::BlockOpened {
        block: Some(pb::BlockInfo { cursor: Some(at(1, Some(2))), ..active(2, 3) }),
        after_block: bid(1).to_bytes().to_vec(),
    }));
    view.apply_delta(&delta(6, vec![opened])).unwrap();
    let cursor = view.cursor(bid(2)).map(|c| (c.row, c.screen_first_row));
    assert_eq!((cursor, dropped(&view)), (Some((1, None)), 4));
    assert!(view.is_live());
    view.validate().unwrap();
}

#[test]
fn the_alt_screen_is_beside_the_block_list() {
    let mut view = subscribed(0, vec![info(1, 3)]);
    let alt = |active, rows, first_row, changed: Vec<pb::Row>| {
        op(Wire::AltScreen(pb::AltScreenDelta {
            active,
            cols: 100,
            rows,
            first_row,
            changed_rows: changed,
            cursor: Some(pb::Cursor {
                col: 1,
                row: 2,
                shape: 0,
                visible: false,
                screen_first_row: None,
            }),
        }))
    };
    let height = view.index().total_height();
    view.apply_delta(&delta(1, vec![alt(true, 4, 1, vec![row("top"), row("htop")])])).unwrap();
    {
        let screen = view.alt_screen().unwrap();
        assert_eq!((screen.cols, screen.rows, screen.grid.len()), (100, 4, 4));
        let texts: Vec<&str> = screen.grid.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["", "top", "htop", ""]);
        assert_eq!(screen.cursor.map(|c| (c.col, c.row, c.visible)), Some((1, 2, false)));
    }
    // Never in the height index, never a block (spec §5.7).
    assert_eq!(
        (view.block_count(), view.index().len(), view.index().total_height()),
        (1, 1, height)
    );
    assert!(view.frame(T0, 0).alt_screen.is_some());

    // A later delta patches the same screen; a resize starts an empty one.
    view.apply_delta(&delta(2, vec![alt(true, 4, 3, vec![row("status")])])).unwrap();
    assert_eq!(view.alt_screen().unwrap().grid[1].text, "top");
    assert_eq!(view.alt_screen().unwrap().grid[3].text, "status");
    view.apply_delta(&delta(3, vec![alt(true, 2, 0, vec![])])).unwrap();
    assert!(view.alt_screen().unwrap().grid.iter().all(|r| r.text.is_empty()));

    // Off: the timeline returns.
    view.apply_delta(&delta(4, vec![alt(false, 0, 0, vec![])])).unwrap();
    assert!(view.alt_screen().is_none());
    assert!(view.frame(T0, 0).alt_screen.is_none());
    assert_eq!(view.block_count(), 1);
}

/// WP M1-16 request 2: the UI keys what it derives from the alt screen by this revision
/// instead of counting messages.
#[test]
fn the_alt_screen_revision_moves_exactly_when_something_visible_changes() {
    let mut view = subscribed(0, vec![active(1, 3)]);
    // A screen of `rows` rows of `cols` columns with the cursor in column `cursor`.
    let alt = |cols: u32, rows: u32, first_row: u32, changed: Vec<pb::Row>, cursor: u32| {
        pb::AltScreenDelta {
            active: true,
            cols,
            rows,
            first_row,
            changed_rows: changed,
            cursor: Some(pb::Cursor {
                col: cursor,
                row: 0,
                shape: 0,
                visible: true,
                screen_first_row: None,
            }),
        }
    };
    // Applies a delta of `ops`; returns the revision of the alt screen, if there is one.
    let step = |view: &mut DocumentView, ops: Vec<pb::DocumentOp>| {
        let seq = view.last_seq() + 1;
        view.apply_delta(&delta(seq, ops)).unwrap();
        view.alt_screen().map(|alt| alt.revision)
    };
    let patch = |alt: pb::AltScreenDelta| vec![op(Wire::AltScreen(alt))];

    let entered = step(&mut view, patch(alt(100, 4, 1, vec![row("top")], 0))).unwrap();
    // A row changes.
    let drawn = step(&mut view, patch(alt(100, 4, 2, vec![row("htop")], 0))).unwrap();
    assert!(drawn > entered);
    // The same row is written again with the same content: nothing to see.
    assert_eq!(step(&mut view, patch(alt(100, 4, 2, vec![row("htop")], 0))), Some(drawn));
    assert_eq!(step(&mut view, patch(alt(100, 4, 0, vec![], 0))), Some(drawn));
    // A delta that does not touch the alt screen, and messages that are not applied.
    assert_eq!(step(&mut view, vec![rows_op(1, 2, 3, rows_of(1, 3..4), 4)]), Some(drawn));
    assert_eq!(
        step(&mut view, vec![op(Wire::BlockRemoved(bid(9).to_bytes().to_vec()))]),
        Some(drawn)
    );
    let duplicate = delta(1, patch(alt(100, 4, 0, vec![row("old")], 9)));
    assert_eq!(view.apply_delta(&duplicate), Ok(DeltaOutcome::Duplicate));
    assert_eq!(view.alt_screen().unwrap().revision, drawn);
    // The cursor moves.
    let moved = step(&mut view, patch(alt(100, 4, 0, vec![], 5))).unwrap();
    assert!(moved > drawn);
    // The cursor is hidden: the screen without a cursor is another screen.
    let hidden = pb::AltScreenDelta { cursor: None, ..alt(100, 4, 0, vec![], 5) };
    let uncursored = step(&mut view, patch(hidden)).unwrap();
    assert!(uncursored > moved);
    // The size changes: more rows, then more columns.
    let taller = step(&mut view, patch(alt(100, 6, 0, vec![], 5))).unwrap();
    let wider = step(&mut view, patch(alt(120, 6, 0, vec![], 5))).unwrap();
    assert!(taller > uncursored && wider > taller);
    // Two changes in one delta are one new state.
    let both = [alt(120, 6, 0, vec![row("a")], 5), alt(120, 6, 1, vec![row("b")], 5)];
    let twice = step(&mut view, both.into_iter().map(|alt| op(Wire::AltScreen(alt))).collect());
    assert!(twice.unwrap() > wider);

    // A snapshot of the screen the view has keeps the revision …
    let mut full = alt(120, 6, 0, vec![row("a"), row("b")], 5);
    full.changed_rows.resize(6, pb::Row::default());
    let with_screen = |seq: u64, alt: &pb::AltScreenDelta| pb::DocumentSubscribeResponse {
        alt_screen: Some(alt.clone()),
        ..snapshot(seq, vec![active(1, 4)])
    };
    let seq = view.last_seq();
    view.apply_subscribe(&with_screen(seq, &full)).unwrap();
    assert_eq!(view.alt_screen().map(|alt| alt.revision), twice);
    // … and one of another screen does not.
    full.changed_rows[3] = row("c");
    view.apply_subscribe(&with_screen(seq, &full)).unwrap();
    let replaced = view.alt_screen().unwrap().revision;
    assert!(replaced > twice.unwrap());

    // Left and entered again, even as the very same screen: a revision above every one
    // before, so nothing kept for the screen that was left is taken for this one.
    assert_eq!(step(&mut view, patch(pb::AltScreenDelta::default())), None);
    let again = step(&mut view, patch(full)).unwrap();
    assert!(again > replaced);
    view.validate().unwrap();
}

#[test]
fn scroll_to_top_anchors_a_block_that_has_a_viewport_of_content_below() {
    let blocks = (0..10).map(|n| info(n, 10)).collect();
    let mut view = subscribed(0, blocks);
    assert!(view.viewport().follow_output);
    view.apply_delta(&delta(1, vec![scroll_top(3)])).unwrap();
    let plan = view.frame(T0, 0);
    assert_eq!(plan.top_offset, 30 * ROW);
    assert_eq!(plan.visible[0].block.id, bid(3));
    assert_eq!(view.viewport().anchor, ScrollAnchor { block: Some(bid(3)), row: 0 });
    assert!(!view.viewport().follow_output, "follow-output is off");

    // New output below does not move the viewport.
    view.apply_delta(&delta(2, vec![opened(info(10, 50), Some(9))])).unwrap();
    assert_eq!(view.frame(T0, 0).top_offset, 30 * ROW);
}

#[test]
fn scroll_to_top_of_the_new_prompt_shows_it_at_the_top_and_keeps_following() {
    // `clear` at the prompt (spec §5.5 item 4): history stays, the prompt is at the top.
    let blocks = (0..5).map(|n| info(n, 10)).collect();
    let mut view = subscribed(0, blocks);
    let ops = vec![opened(active(5, 1), Some(4)), scroll_top(5)];
    view.apply_delta(&delta(1, ops)).unwrap();
    {
        let plan = view.frame(T0, 0);
        assert_eq!(plan.top_offset, 50 * ROW, "the prompt's top edge");
        let shown: Vec<_> =
            plan.visible.iter().map(|v| (v.block.id, v.top - plan.top_offset)).collect();
        assert_eq!(shown, vec![(bid(5), 0)]);
    }
    assert_eq!(view.viewport().top(view.index()), 50 * ROW);
    assert!(view.viewport().follow_output, "output is still followed");
    // The window is the tail, not a block range.
    assert!(view.subscribe_request().window.unwrap().follow_tail);

    // Output grows below the prompt: the prompt stays at the top until the viewport is full.
    view.apply_delta(&delta(2, vec![opened(active(6, 6), Some(5))])).unwrap();
    assert_eq!(view.frame(T0, 0).top_offset, 50 * ROW);
    // More than a viewport: ordinary following again.
    view.apply_delta(&delta(3, vec![rows_op(6, 2, 6, rows_of(6, 6..30), 30)])).unwrap();
    let plan = view.frame(T0, 0);
    assert_eq!(plan.top_offset, 71 * ROW);
    assert_eq!(plan.visible[0].rows, 20..30);
    assert!(view.viewport().follow_output);

    // History is one scroll away.
    view.scroll_by(-(5 * ROW as i64));
    let plan = view.frame(T0, 0);
    assert_eq!(plan.top_offset, 66 * ROW);
    assert!(!view.viewport().follow_output);
}

#[test]
fn a_scroll_up_from_the_cleared_screen_is_continuous() {
    let blocks = (0..5).map(|n| info(n, 10)).collect();
    let mut view = subscribed(0, blocks);
    view.apply_delta(&delta(1, vec![opened(active(5, 1), Some(4)), scroll_top(5)])).unwrap();
    assert_eq!(view.frame(T0, 0).top_offset, 50 * ROW);
    assert_eq!(view.viewport().top(view.index()), 50 * ROW, "the viewport agrees with the plan");
    // Two rows up from the prompt's top edge: two rows of history above the prompt.
    view.scroll_by(-(2 * ROW as i64));
    let plan = view.frame(T0, 0);
    assert_eq!(plan.top_offset, 48 * ROW);
    let shown: Vec<_> = plan.visible.iter().map(|v| (v.block.id, v.rows.clone())).collect();
    assert_eq!(shown, vec![(bid(4), 8..10), (bid(5), 0..1)]);
    assert!(!view.viewport().follow_output);
    // And back down to the cleared screen.
    view.scroll_by(5 * ROW as i64);
    assert_eq!(view.frame(T0, 0).top_offset, 50 * ROW);
    assert!(view.viewport().follow_output);
}

// ---- metadata (test 10) -----------------------------------------------------------------

#[test]
fn unknown_kind_unverified_trust_and_command_metadata_reach_the_block_view_unchanged() {
    let mut unknown = info(1, 2);
    unknown.kind = "vendor.chart".to_owned();
    unknown.trust = pb::Trust::Unverified as i32;
    unknown.schema_version = 7;
    unknown.parent_id = bid(2).to_bytes().to_vec();

    let mut command = info(2, 0);
    command.kind = BlockKind::Command.id().to_owned();
    command.trust = 99; // a value this build does not know: never verified
    command.command = Some(pb::CommandMeta {
        command: Some("cargo test".to_owned()),
        cwd: Some(pb::EnvPath { wsl_distro: "Ubuntu".to_owned(), path: "/srv/app".to_owned() }),
        started_ms: Some(10),
        ended_ms: Some(25),
        exit_code: Some(101),
        exit_unknown: false,
    });
    let mut unknown_exit = info(3, 0);
    unknown_exit.kind = BlockKind::Command.id().to_owned();
    unknown_exit.command = Some(pb::CommandMeta { exit_unknown: true, ..Default::default() });

    let mut view = subscribed(0, vec![command.clone()]);
    let ops = vec![opened(unknown, Some(2)), opened(unknown_exit, Some(1))];
    view.apply_delta(&delta(1, ops)).unwrap();

    let block = view.block(bid(1)).unwrap();
    assert_eq!(block.kind, None, "the UI shows an Error block with the fallback text");
    assert_eq!(block.kind_id, "vendor.chart");
    assert_eq!(block.trust, Trust::Unverified);
    assert_eq!((block.schema_version, block.parent), (7, Some(bid(2))));
    assert_eq!(block.command, None);

    let block = view.block(bid(2)).unwrap();
    assert_eq!((block.kind, block.kind_id.as_ref()), (Some(BlockKind::Command), "console.command"));
    assert_eq!(block.trust, Trust::Unverified);
    assert_eq!(
        block.command.as_deref(),
        Some(&CommandMeta {
            command: Some("cargo test".to_owned()),
            cwd: Some(console_domain::EnvPath::Wsl {
                distro: "Ubuntu".into(),
                path: "/srv/app".into()
            }),
            started_at: Some(Timestamp(10)),
            ended_at: Some(Timestamp(25)),
            exit: Some(ExitInfo::Code(101)),
        })
    );
    // Nothing is inferred (spec §5.4 rule 6): no command text, exit unknown.
    let meta = view.block(bid(3)).unwrap().command.as_deref().unwrap();
    assert_eq!((meta.command.as_deref(), meta.exit), (None, Some(ExitInfo::Unknown)));
    assert_eq!(view.block(bid(3)).unwrap().trust, Trust::Verified);
}

// ---- malformed messages -----------------------------------------------------------------

/// Every malformed delta is refused whole: the document and `last_seq` do not change, and
/// the next subscribe request asks for everything.
#[test]
fn a_malformed_delta_is_refused_whole() {
    let short_id = op(Wire::BlockRemoved(vec![1, 2, 3]));
    let not_v7 = op(Wire::ScrollBlockToTop(vec![0; 16]));
    let no_block = op(Wire::BlockOpened(pb::BlockOpened { block: None, after_block: vec![] }));
    let long_row = rows_op(1, 2, 0, vec![row(&"x".repeat(MAX_ROW_BYTES + 1))], 5);
    let beyond = rows_op(1, 2, 3, rows_of(1, 3..6), 5);
    let overflow = rows_op(1, 2, u64::MAX, rows_of(1, 0..2), u64::MAX);
    let huge_alt = op(Wire::AltScreen(pb::AltScreenDelta {
        active: true,
        cols: u32::MAX,
        rows: u32::MAX,
        ..Default::default()
    }));
    let long_alt_row = op(Wire::AltScreen(pb::AltScreenDelta {
        active: true,
        cols: 80,
        rows: 2,
        first_row: 0,
        // One style run plus text one byte over the limit.
        changed_rows: vec![row(&"x".repeat(MAX_ROW_BYTES + 1))],
        cursor: None,
    }));
    let alt_beyond = op(Wire::AltScreen(pb::AltScreenDelta {
        active: true,
        cols: 80,
        rows: 2,
        first_row: 1,
        changed_rows: vec![row("a"), row("b")],
        cursor: None,
    }));
    let cases: Vec<(pb::DocumentOp, ViewError)> = vec![
        (short_id, ViewError::BadId { field: "block_removed", source: IdError::WrongLength(3) }),
        (not_v7, ViewError::BadId { field: "scroll_block_to_top", source: IdError::NotV7(0) }),
        (no_block, ViewError::Missing("block_opened.block")),
        (long_row, ViewError::RowTooLarge(MAX_ROW_BYTES + 1 + size_of::<RunData>())),
        (opened(info(1, 1), None), ViewError::DuplicateBlock(bid(1))),
        (
            opened(info(8, 1), Some(9)),
            ViewError::UnknownPredecessor { block: bid(8), after: bid(9) },
        ),
        (
            opened(info(8, 1), Some(8)),
            ViewError::UnknownPredecessor { block: bid(8), after: bid(8) },
        ),
        (beyond, ViewError::RowsOutOfRange { first_row: 3, rows: 3, limit: 5 }),
        (overflow, ViewError::RowsOutOfRange { first_row: u64::MAX, rows: 2, limit: u64::MAX }),
        (huge_alt, ViewError::AltScreenTooLarge(u32::MAX)),
        (long_alt_row, ViewError::RowTooLarge(MAX_ROW_BYTES + 1 + size_of::<RunData>())),
        (alt_beyond, ViewError::RowsOutOfRange { first_row: 1, rows: 2, limit: 2 }),
    ];
    for (bad, expected) in cases {
        let mut view = subscribed(4, vec![info(1, 5), info(2, 5)]);
        // Valid ops before and after the bad one: none of them is applied.
        let ops = vec![removed(2), opened(info(7, 1), Some(1)), bad, removed(1)];
        assert_eq!(view.apply_delta(&delta(5, ops)), Err(expected.clone()), "{expected}");
        assert_eq!((order(&view), view.last_seq()), (vec![bid(1), bid(2)], 4));
        assert!(view.alt_screen().is_none());
        assert!(!view.is_live());
        assert_eq!(view.stats().rejected_messages, 1);
        assert_eq!(view.sync_state(), SyncState::AwaitingSnapshot { ignored_replays: 0 });
        // A replay would deliver the same delta again: ask for a snapshot.
        let request = subscribe_of(&mut view);
        assert_eq!((request.last_seq, request.force_snapshot), (4, true));
        // The snapshot heals the view.
        view.apply_subscribe(&snapshot(6, vec![info(1, 5)])).unwrap();
        assert_eq!((order(&view), view.last_seq(), view.is_live()), (vec![bid(1)], 6, true));
        assert_eq!(view.subscribe_request().last_seq, 6);
        assert!(!view.subscribe_request().force_snapshot);
    }
}

#[test]
fn a_replay_is_ignored_while_the_view_needs_a_snapshot() {
    let mut view = subscribed(4, vec![info(1, 5), info(2, 5)]);
    assert!(view.apply_delta(&delta(5, vec![removed(1), op(Wire::BlockRemoved(vec![]))])).is_err());
    assert!(subscribe_of(&mut view).force_snapshot);
    // A replay answers an older request; the deltas it announces include the refused one.
    view.apply_subscribe(&replay(4)).unwrap();
    // The state says that the daemon answered, and not with what was asked for. The view
    // has no clock: the transport decides how long to wait before it resets the connection.
    assert_eq!(view.sync_state(), SyncState::AwaitingSnapshot { ignored_replays: 1 });
    view.apply_subscribe(&replay(4)).unwrap();
    assert_eq!(view.sync_state(), SyncState::AwaitingSnapshot { ignored_replays: 2 });
    assert_eq!(view.stats().ignored_replays, 2);
    assert!(idle(&mut view, 50).is_empty(), "it does not ask again by itself");
    assert_eq!(order(&view), vec![bid(1), bid(2)]);
    // The snapshot that was asked for is taken.
    view.apply_subscribe(&snapshot(5, vec![info(2, 5)])).unwrap();
    assert_eq!(
        (view.sync_state(), order(&view), view.last_seq()),
        (SyncState::Live, vec![bid(2)], 5)
    );
    view.validate().unwrap();
}

#[test]
fn a_peer_that_keeps_sending_unreadable_deltas_costs_one_snapshot() {
    let bad = |seq| delta(seq, vec![op(Wire::BlockRemoved(vec![7; 3]))]);
    let mut view = subscribed(4, vec![info(1, 5)]);
    let error = view.apply_delta(&bad(5)).unwrap_err();
    assert_eq!(
        view.sync_state(),
        SyncState::AwaitingSnapshot { ignored_replays: 0 },
        "the first refusal is recoverable"
    );
    assert!(subscribe_of(&mut view).force_snapshot);
    view.apply_subscribe(&snapshot(5, vec![info(1, 5)])).unwrap();
    assert_eq!(view.sync_state(), SyncState::Live);

    // A few good deltas, then another unreadable one: the view gives up instead of asking
    // for a snapshot per bad delta.
    for seq in 6..10 {
        assert_eq!(view.apply_delta(&delta(seq, vec![])), Ok(DeltaOutcome::Applied));
    }
    assert_eq!(view.apply_delta(&bad(10)), Err(error.clone()));
    assert_eq!(view.sync_state(), SyncState::Failed { reason: error });
    assert!(idle(&mut view, 50).is_empty());
    assert_eq!(
        view.apply_delta(&delta(11, vec![])),
        Ok(DeltaOutcome::Gap { expected: 10, got: 11 })
    );
    assert!(idle(&mut view, 50).is_empty());

    // Only the caller can start it again, for example on a new connection.
    view.connection_reset();
    let request = subscribe_of(&mut view);
    assert_eq!((request.last_seq, request.force_snapshot), (9, true));
    view.apply_subscribe(&snapshot(11, vec![info(1, 5)])).unwrap();
    assert!(view.is_live());
}

#[test]
fn refusals_far_apart_are_each_recovered_from() {
    let bad = |seq| delta(seq, vec![op(Wire::BlockRemoved(vec![7; 3]))]);
    let mut view = subscribed(0, vec![info(1, 5)]);
    let mut seq = 0;
    for _ in 0..3 {
        // 64 applied deltas between two refusals: each is a first refusal.
        for _ in 0..64 {
            seq += 1;
            assert_eq!(view.apply_delta(&delta(seq, vec![])), Ok(DeltaOutcome::Applied));
        }
        seq += 1;
        assert!(view.apply_delta(&bad(seq)).is_err());
        assert_eq!(view.sync_state(), SyncState::AwaitingSnapshot { ignored_replays: 0 });
        assert!(subscribe_of(&mut view).force_snapshot);
        view.apply_subscribe(&snapshot(seq, vec![info(1, 5)])).unwrap();
        assert_eq!(view.sync_state(), SyncState::Live);
    }
    assert_eq!(view.stats().rejected_messages, 3);
}

#[test]
fn a_delta_for_another_document_is_refused_without_losing_sync() {
    let mut view = subscribed(4, vec![info(1, 5)]);
    let mut other = delta(5, vec![removed(1)]);
    other.document_id = bid(77).to_bytes().to_vec();
    assert_eq!(view.apply_delta(&other), Err(ViewError::WrongDocument));
    other.document_id = vec![1; 4];
    let error = view.apply_delta(&other).unwrap_err();
    assert_eq!(error, ViewError::BadId { field: "document_id", source: IdError::WrongLength(4) });
    assert!(view.is_live());
    assert_eq!(view.apply_delta(&delta(5, vec![removed(1)])), Ok(DeltaOutcome::Applied));
}

#[test]
fn ops_this_build_cannot_place_are_skipped_and_counted() {
    let mut view = subscribed(0, vec![info(1, 5)]);
    let ops = vec![
        pb::DocumentOp { op: None }, // a newer daemon's op
        rows_op(9, 1, 0, rows_of(9, 0..2), 2),
        changed(info(9, 1)),
        removed(9),
        scroll_top(9),
        opened(info(2, 1), Some(1)),
    ];
    assert_eq!(view.apply_delta(&delta(1, ops)), Ok(DeltaOutcome::Applied));
    let stats = view.stats();
    assert_eq!((stats.unknown_ops, stats.unknown_block_ops), (1, 4));
    assert_eq!(order(&view), vec![bid(1), bid(2)], "the ops around them were applied");
    assert_eq!(view.row_cache_bytes(), 0, "rows of an unknown block are not kept");
    assert!(view.is_live());
}

#[test]
fn absurd_counts_cost_nothing() {
    // A block claiming 2^64 - 1 rows, and a row far beyond anything loaded.
    let mut view = subscribed(0, vec![active(1, u64::MAX), info(2, u64::MAX)]);
    assert_eq!(view.index().total_height(), u64::MAX);
    let far = u64::MAX - 1;
    let ops = vec![rows_op(1, 2, far, vec![row("end")], u64::MAX)];
    assert_eq!(view.apply_delta(&delta(1, ops)), Ok(DeltaOutcome::Applied));
    assert_eq!(view.row(bid(1), far).map(|r| r.text.as_str()), Some("end"));
    assert!(view.row_cache_bytes() < 4096, "one chunk, not a table of 2^64 slots");
    let plan = view.frame(T0, 5 * ROW);
    assert!(plan.visible.len() <= 2);
    assert!(view.inflight_fetches() <= 4);
    view.validate().unwrap();
}

// ---- one block degrades, not the document (spec §8.2) ------------------------------------

#[test]
fn a_block_this_build_cannot_read_is_kept_as_an_error_block() {
    // A lifecycle a newer daemon introduced, and command metadata that contradicts itself.
    let newer = pb::BlockInfo { lifecycle: 42, ..info(2, 3) };
    let mut contradictory = info(3, 0);
    contradictory.kind = BlockKind::Command.id().to_owned();
    contradictory.command = Some(pb::CommandMeta {
        command: Some("make".to_owned()),
        exit_code: Some(0),
        exit_unknown: true,
        ..Default::default()
    });

    // In a snapshot, in `block_opened`, and in `block_changed`: the message is applied.
    let mut view = subscribed(0, vec![info(1, 5), newer.clone()]);
    assert_eq!(view.sync_state(), SyncState::Live);
    let ops = vec![
        opened(contradictory, Some(2)),
        changed(pb::BlockInfo { lifecycle: 99, ..info(1, 5) }),
    ];
    assert_eq!(view.apply_delta(&delta(1, ops)), Ok(DeltaOutcome::Applied));
    assert_eq!(order(&view), vec![bid(1), bid(2), bid(3)]);
    assert_eq!(view.stats().rejected_messages, 0);

    for n in [1, 2] {
        let block = view.block(bid(n)).unwrap();
        assert!(block.unreadable, "block {n}");
        assert_eq!(block.kind, None, "shown as an Error block");
        assert_eq!(block.kind_id, "console.terminal_output", "the id it came with is kept");
        assert_eq!(block.lifecycle, BlockLifecycle::Interrupted);
    }
    // The rest of such a block is what the daemon sent: its rows can be shown.
    assert_eq!(view.block(bid(2)).unwrap().row_count, 3);
    let block = view.block(bid(3)).unwrap();
    assert!(block.unreadable);
    assert_eq!(block.kind, None);
    let meta = block.command.as_deref().unwrap();
    assert_eq!((meta.command.as_deref(), meta.exit), (Some("make"), None), "nothing is inferred");

    // A later, readable version of the block clears the mark.
    view.apply_delta(&delta(2, vec![changed(pb::BlockInfo { revision: 2, ..info(2, 3) })]))
        .unwrap();
    let block = view.block(bid(2)).unwrap();
    assert!(!block.unreadable);
    assert_eq!(block.kind, Some(BlockKind::TerminalOutput));
    view.validate().unwrap();
}

// ---- the cursor is in one place ------------------------------------------------------------

#[test]
fn a_block_that_gains_the_cursor_takes_it_from_the_others() {
    let at = |col| pb::Cursor { col, row: 0, shape: 0, visible: true, screen_first_row: None };
    let with_cursor = |n, col| pb::BlockInfo { cursor: Some(at(col)), ..active(n, 2) };
    // A snapshot that names two blocks: the later claim wins.
    let mut view = subscribed(0, vec![with_cursor(1, 1), active(2, 2), with_cursor(3, 3)]);
    assert_eq!(view.cursor_block(), Some(bid(3)));
    assert_eq!((view.cursor(bid(1)), view.cursor(bid(3)).map(|c| c.col)), (None, Some(3)));

    // `rows` for another block carry the cursor: it leaves block 3 without a word about it.
    let rows = op(Wire::Rows(pb::RowsDelta {
        block_id: bid(2).to_bytes().to_vec(),
        revision: 2,
        first_row: 0,
        rows: vec![row("$")],
        row_count: 2,
        cursor: Some(at(5)),
        base_revision: 1,
        cols: 0,
    }));
    view.apply_delta(&delta(1, vec![rows])).unwrap();
    assert_eq!(view.cursor_block(), Some(bid(2)));
    assert_eq!((view.cursor(bid(3)), view.cursor(bid(2)).map(|c| c.col)), (None, Some(5)));

    // `block_changed` and `block_opened` claim it the same way.
    view.apply_delta(&delta(2, vec![changed(pb::BlockInfo { revision: 2, ..with_cursor(1, 7) })]))
        .unwrap();
    assert_eq!((view.cursor_block(), view.cursor(bid(2))), (Some(bid(1)), None));
    view.apply_delta(&delta(3, vec![opened(with_cursor(4, 9), Some(3))])).unwrap();
    assert_eq!((view.cursor_block(), view.cursor(bid(1))), (Some(bid(4)), None));

    // A block that says it no longer holds the cursor, or goes away, leaves none.
    view.apply_delta(&delta(4, vec![changed(pb::BlockInfo { revision: 2, ..active(4, 2) })]))
        .unwrap();
    assert_eq!(view.cursor_block(), None);
    view.apply_delta(&delta(
        5,
        vec![changed(pb::BlockInfo { revision: 3, ..with_cursor(2, 1) }), removed(2)],
    ))
    .unwrap();
    assert_eq!(view.cursor_block(), None);
    view.validate().unwrap();
}
