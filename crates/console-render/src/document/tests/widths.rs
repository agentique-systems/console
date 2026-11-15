//! Rows carry the width they are laid out for (contract C-1.4, `RowsDelta.cols`), a patch
//! may stand alone (`base_revision == revision`), and the view says which width the row
//! counts it kept are for (`layout_cols`).

use console_domain::BlockKind;

use super::*;

/// A live view of a closed block (1, four rows) and the active block (2, two rows), at 80
/// columns, with every row in memory.
fn two_blocks() -> DocumentView {
    let mut view = subscribed(0, vec![info(1, 4), active(2, 2)]);
    view.scroll_to_offset(0);
    load_all(&mut view, &[(1, 4), (2, 2)]);
    assert!(view.row(bid(1), 3).is_some() && view.row(bid(2), 1).is_some());
    view
}

/// The texts of rows `rows` of block `n` that are in memory; `-` for a row that is not.
fn texts(view: &DocumentView, n: u64, rows: std::ops::Range<u64>) -> Vec<String> {
    rows.map(|row| view.row(bid(n), row).map_or("-".to_owned(), |row| row.text.clone())).collect()
}

fn apply(view: &mut DocumentView, ops: Vec<pb::DocumentOp>) {
    let seq = view.last_seq() + 1;
    assert_eq!(view.apply_delta(&delta(seq, ops)), Ok(DeltaOutcome::Applied));
    view.validate().unwrap();
}

// ---- `RowsDelta.cols` (required test 1) ------------------------------------------------

#[test]
fn rows_of_a_closed_block_at_the_views_width_are_stored() {
    let mut view = two_blocks();
    // The closed block is laid out anew (revision 2) and its rows come with the change,
    // for 80 columns: the view's width.
    let announced = changed(pb::BlockInfo { revision: 2, ..info(1, 4) });
    let pushed = at_cols(COLS, rows_from(1, 2, 2, 0, rows_of(9, 0..4), 4));
    apply(&mut view, vec![announced, pushed]);
    assert_eq!(texts(&view, 1, 0..4), ["b9r0", "b9r1", "b9r2", "b9r3"]);
    assert_eq!(view.stats().discarded_row_deltas, 0);
    // Nothing is missing: the frame that follows asks for nothing, and shows the rows.
    let plan = view.frame(T0, 0);
    assert_eq!(plan.visible[0].loaded.len(), 4);
    assert!(plan.requests.is_empty(), "{:?}", plan.requests);
}

#[test]
fn rows_of_a_closed_block_at_another_width_are_discarded_and_fetched() {
    let mut view = two_blocks();
    // The same change, laid out for 60 columns: six rows there.
    let pushed = at_cols(60, rows_from(1, 2, 2, 0, rows_of(9, 0..6), 6));
    apply(&mut view, vec![pushed]);
    // No error and no snapshot: the view stays in step, counts the op, and knows the block's
    // new revision.
    assert_eq!(view.sync_state(), SyncState::Live);
    assert_eq!(view.stats().discarded_row_deltas, 1);
    assert_eq!(view.stats().rejected_messages, 0);
    assert_eq!(view.block(bid(1)).unwrap().revision, 2);
    // None of the rows is kept, and the rows of revision 1 are gone with their revision.
    assert_eq!(texts(&view, 1, 0..6), ["-"; 6]);
    // The usual path asks for them, at the view's width, and gets the count of that width.
    let asked = fetches(&view.frame(T0, 0).requests);
    assert_eq!(asked.len(), 1);
    assert_eq!((asked[0].block_id.as_slice(), asked[0].first_row), (&bid(1).to_bytes()[..], 0));
    assert_eq!(asked[0].cols, COLS);
    view.apply_rows(T0, &asked[0], &answer(1, 2, 4, &asked[0])).unwrap();
    assert_eq!(view.block(bid(1)).unwrap().row_count, 4);
    assert_eq!(texts(&view, 1, 0..4), ["b1r0", "b1r1", "b1r2", "b1r3"]);
    assert!(view.frame(T0, 0).requests.is_empty());
    view.validate().unwrap();
}

#[test]
fn rows_for_another_width_at_the_revision_the_view_holds_change_nothing() {
    let mut view = two_blocks();
    let before = view.block(bid(1)).unwrap().clone();
    // The same content (revision 1) laid out for 60 columns: no news for a view at 80.
    apply(&mut view, vec![at_cols(60, rows_from(1, 1, 1, 0, rows_of(9, 0..6), 6))]);
    assert_eq!(view.stats().discarded_row_deltas, 1);
    assert_eq!(view.block(bid(1)), Some(&before));
    assert_eq!(texts(&view, 1, 0..4), ["b1r0", "b1r1", "b1r2", "b1r3"]);
    assert!(view.frame(T0, 0).requests.is_empty());
}

#[test]
fn the_active_blocks_rows_are_the_ptys() {
    let mut view = two_blocks();
    // `cols == 0` is the PTY's width: where the active block is laid out.
    apply(&mut view, vec![rows_op(2, 2, 2, rows_of(7, 2..3), 3)]);
    assert_eq!(texts(&view, 2, 0..3), ["b2r0", "b2r1", "b7r2"]);
    assert_eq!(view.stats().discarded_row_deltas, 0);

    // Rows stamped with a width are not the active block's, even with the view's width;
    // and PTY-width rows are not a closed block's.
    apply(&mut view, vec![at_cols(COLS, rows_op(2, 3, 3, rows_of(8, 3..4), 4))]);
    assert_eq!(texts(&view, 2, 0..4), ["-"; 4]);
    apply(&mut view, vec![rows_op(1, 2, 0, rows_of(8, 0..4), 4)]);
    assert_eq!(texts(&view, 1, 0..4), ["-"; 4]);
    assert_eq!(view.stats().discarded_row_deltas, 2);
    assert_eq!(view.sync_state(), SyncState::Live);
}

/// The lifecycle a delta leaves a block with is the one its last `block_changed` states,
/// unless that op is skipped as outdated. Rows that were stored for a lifecycle the block
/// did not end up with are not kept.
#[test]
fn rows_stored_for_a_lifecycle_the_block_does_not_end_up_with_are_dropped() {
    let mut view = two_blocks();
    apply(&mut view, vec![rows_from(2, 5, 5, 0, rows_of(2, 0..3), 3)]);
    assert_eq!(texts(&view, 2, 0..3), ["b2r0", "b2r1", "b2r2"]);
    // An outdated `block_changed` (revision 3) says "finished"; rows for the view's width
    // follow, as they would for a block that closes. The block stays active, at revision 6.
    let outdated = changed(pb::BlockInfo { revision: 3, ..info(2, 3) });
    let pushed = at_cols(COLS, rows_from(2, 6, 6, 0, rows_of(7, 0..3), 3));
    apply(&mut view, vec![outdated, pushed]);
    let block = view.block(bid(2)).unwrap();
    assert_eq!((block.lifecycle.is_closed(), block.revision), (false, 6));
    assert_eq!(view.stats().stale_ops, 1);
    assert_eq!(texts(&view, 2, 0..3), ["-"; 3], "not the active block's width");
    assert_eq!(view.stats().discarded_row_deltas, 1);
    assert_eq!(fetch_list(&view.frame(T0, 0).requests), vec![(bid(2), 0, 3)]);

    // The other way round: a closed block, an outdated "active", PTY-width rows.
    let outdated = changed(pb::BlockInfo { revision: 0, ..active(1, 4) });
    apply(&mut view, vec![outdated, rows_from(1, 2, 2, 0, rows_of(7, 0..4), 4)]);
    assert!(view.block(bid(1)).unwrap().lifecycle.is_closed());
    assert_eq!(texts(&view, 1, 0..4), ["-"; 4]);
    assert_eq!(view.stats().discarded_row_deltas, 2);
}

#[test]
fn a_block_that_closes_without_rows_for_the_views_width_is_fetched_again() {
    let mut view = two_blocks();
    // Finished at the same revision with the same row count: nothing says the PTY was 80
    // columns wide, so the rows held are not known to be the closed block's.
    apply(&mut view, vec![changed(info(2, 2))]);
    assert_eq!(texts(&view, 2, 0..2), ["-", "-"]);
    assert_eq!(fetch_list(&view.frame(T0, 0).requests), vec![(bid(2), 0, 2)]);

    // A snapshot that closes it does the same.
    let mut view = two_blocks();
    view.apply_subscribe(&snapshot(3, vec![info(1, 4), info(2, 2)])).unwrap();
    assert_eq!(texts(&view, 1, 0..4), ["b1r0", "b1r1", "b1r2", "b1r3"], "unchanged: kept");
    assert_eq!(texts(&view, 2, 0..2), ["-", "-"]);
    view.validate().unwrap();
}

#[test]
fn a_view_without_a_width_stores_no_rows_of_closed_blocks() {
    let mut view = DocumentView::new(doc(), 0, ROW, KEY, limits());
    view.apply_subscribe(&snapshot(0, vec![info(1, 2), active(2, 2)])).unwrap();
    apply(
        &mut view,
        vec![rows_op(1, 2, 0, rows_of(1, 0..2), 2), rows_op(2, 2, 0, rows_of(2, 0..2), 2)],
    );
    assert_eq!(texts(&view, 1, 0..2), ["-", "-"]);
    assert_eq!(texts(&view, 2, 0..2), ["b2r0", "b2r1"]);
    assert_eq!(view.layout_cols(), 0);
}

/// The stale-layout case: the pane was resized and the daemon has not been told yet. What
/// the daemon pushes meanwhile is laid out for the old width; none of it is ever shown, and
/// the view ends up with the daemon's rows and row counts at its own width.
#[test]
fn rows_pushed_for_the_width_before_a_resize_are_never_shown() {
    let output = BlockKind::TerminalOutput.id();
    let mut daemon = Daemon::default();
    daemon.open(0, 3, output, false, true);
    daemon.open(1, 3, output, true, true);
    daemon.flush();
    let (mut view, mut sent) = (view(), 0);
    view.scroll_to_offset(0);
    converse(&mut view, &mut daemon, &mut sent);
    assert_matches(&view, &daemon, true);
    let active = BlockId::from_bytes(&daemon.blocks[1].info.block_id).unwrap();
    assert!(view.row(active, 2).is_some());

    // The pane becomes 40 columns wide; below 60 the daemon lays a closed block out with
    // two rows per line. No frame has run: the daemon still lays out for 80.
    view.set_layout(40, ROW, key_for(40, ROW));
    // The command finishes. The daemon pushes its rows as 80 columns lay them out.
    daemon.finish_pushing(1, 3, false);
    daemon.flush();
    let pushed = daemon.delta(daemon.seq);
    assert!(
        pushed.ops.iter().any(|op| matches!(&op.op, Some(Wire::Rows(rows)) if rows.cols == 80))
    );
    deliver(&mut view, &daemon, &mut sent);
    // Not an error, not stored: the block has no rows until those for 40 columns arrive.
    assert_eq!(view.sync_state(), SyncState::Live);
    assert_eq!(view.stats().discarded_row_deltas, 1);
    assert_eq!(view.row(active, 0), None);
    assert_matches(&view, &daemon, false);

    // The next frame tells the daemon the width and asks for the rows; every closed block
    // is announced again. Nothing the view shows on the way differs from the daemon's rows
    // at 40 columns.
    converse(&mut view, &mut daemon, &mut sent);
    assert_matches(&view, &daemon, true);
    assert_eq!(view.block(active).unwrap().row_count, 6);
    let shown: Vec<&str> = (0..6).map(|row| view.row(active, row).unwrap().text.as_str()).collect();
    assert!(shown.iter().step_by(2).all(|text| text.ends_with("/a")), "{shown:?}");
    assert_eq!(view.layout_cols(), 40);
    assert_eq!(view.stats().rejected_messages, 0);
}

// ---- a patch that stands alone (required test 4) ---------------------------------------

/// Answers the row requests of frames for block 1 at `revision` with `row_count` canonical
/// rows until a frame asks for nothing.
fn load_block_1(view: &mut DocumentView, revision: u64, row_count: u64) {
    for _ in 0..8 {
        let requests = fetches(&view.frame(T0, 0).requests);
        if requests.is_empty() {
            return;
        }
        for request in requests {
            view.apply_rows(T0, &request, &answer(1, revision, row_count, &request)).unwrap();
        }
    }
    panic!("the view never stopped asking for rows");
}

#[test]
fn a_patch_that_stands_alone_applies_at_a_revision_the_view_never_saw() {
    let mut view = subscribed(0, vec![active(1, 6)]);
    view.scroll_to_offset(0);
    load_block_1(&mut view, 1, 6);

    // Revision 7: the view holds rows of revision 1 and has seen nothing in between. The
    // patch does not build on rows the view holds (`base_revision == revision`).
    apply(&mut view, vec![rows_from(1, 7, 7, 4, rows_of(9, 4..7), 7)]);
    let block = view.block(bid(1)).unwrap();
    assert_eq!((block.revision, block.row_count), (7, 7));
    // From its first row on the rows are the patch's; the rows before it were revision 1's.
    assert_eq!(texts(&view, 1, 0..7), ["-", "-", "-", "-", "b9r4", "b9r5", "b9r6"]);
    assert_eq!(fetch_list(&view.frame(T0, 0).requests), vec![(bid(1), 0, 4)]);
    assert_eq!(view.stats().stale_ops + view.stats().rejected_messages, 0);
}

#[test]
fn a_patch_that_stands_alone_replaces_the_rows_from_its_first_row_to_the_end() {
    let mut view = subscribed(0, vec![active(1, 7)]);
    view.scroll_to_offset(0);
    load_block_1(&mut view, 1, 7);

    // At the revision the view holds: the rows before the patch stay, the rows from its
    // first row on are replaced, also those it does not list.
    apply(&mut view, vec![rows_from(1, 1, 1, 2, rows_of(5, 2..4), 7)]);
    assert_eq!(texts(&view, 1, 0..7), ["b1r0", "b1r1", "b5r2", "b5r3", "-", "-", "-"]);
    assert_eq!(fetch_list(&view.frame(T0, 0).requests), vec![(bid(1), 4, 3)]);

    // A patch of a base revision leaves the rows it does not list as they are.
    let mut view = subscribed(0, vec![active(1, 7)]);
    view.scroll_to_offset(0);
    load_block_1(&mut view, 1, 7);
    apply(&mut view, vec![rows_from(1, 1, 2, 2, rows_of(5, 2..4), 7)]);
    assert_eq!(texts(&view, 1, 0..7), ["b1r0", "b1r1", "b5r2", "b5r3", "b1r4", "b1r5", "b1r6"]);
    // And one of a base revision the view does not hold drops every row first, as before.
    apply(&mut view, vec![rows_from(1, 5, 6, 2, rows_of(6, 2..4), 7)]);
    assert_eq!(texts(&view, 1, 0..7), ["-", "-", "b6r2", "b6r3", "-", "-", "-"]);
}

// ---- `layout_cols` (required test 2) ---------------------------------------------------

/// A daemon with two closed blocks and the active one, and a view that subscribed by a
/// snapshot at 80 columns.
fn counted() -> (Daemon, DocumentView, u64) {
    let output = BlockKind::TerminalOutput.id();
    let mut daemon = Daemon::default();
    daemon.open(0, 3, output, false, true);
    daemon.open(1, 4, output, false, true);
    daemon.open(2, 2, output, true, true);
    daemon.flush();
    // The log does not reach back: the first answer is a snapshot.
    daemon.floor = daemon.seq;
    let (mut view, mut sent) = (view(), 0);
    view.scroll_to_offset(0);
    converse(&mut view, &mut daemon, &mut sent);
    (daemon, view, sent)
}

#[test]
fn a_fresh_view_keeps_no_counts() {
    let view = view();
    assert_eq!(view.layout_cols(), 0);
    assert_eq!(view.subscribe_request().layout_cols, 0);
    // Nor does one that holds no closed block.
    let view = subscribed(0, vec![active(1, 3)]);
    assert_eq!(view.layout_cols(), 0);
}

#[test]
fn counts_of_a_snapshot_are_for_the_width_it_was_asked_with() {
    let (daemon, mut view, _) = counted();
    assert_eq!(view.layout_cols(), 80);
    assert_eq!(view.subscribe_request().layout_cols, 80);
    assert_eq!(daemon.announcements, 0);

    // Rows change nothing about that: the active block's, at the PTY's width …
    let n = view.last_seq();
    let active = daemon.blocks[2].info.block_id.clone();
    let grown = op(Wire::Rows(pb::RowsDelta {
        block_id: active,
        revision: 2,
        first_row: 2,
        rows: rows_of(2, 2..3),
        row_count: 3,
        cursor: None,
        base_revision: 1,
        cols: 0,
    }));
    view.apply_delta(&delta(n + 1, vec![grown])).unwrap();
    assert_eq!(view.layout_cols(), 80);
    // … and a closed block's, pushed at the view's width.
    let first = daemon.blocks[0].info.block_id.clone();
    let pushed = |cols: u32, revision: u64, rows: u64| {
        op(Wire::Rows(pb::RowsDelta {
            block_id: first.clone(),
            revision,
            first_row: 0,
            rows: rows_of(0, 0..rows),
            row_count: rows,
            cursor: None,
            base_revision: revision,
            cols,
        }))
    };
    view.apply_delta(&delta(n + 2, vec![pushed(80, 2, 3)])).unwrap();
    assert_eq!(view.layout_cols(), 80);

    // A closed block that changes with rows for another width has that width's count: the
    // counts are no longer all for 80.
    view.apply_delta(&delta(n + 3, vec![pushed(50, 3, 6)])).unwrap();
    assert_eq!(view.layout_cols(), 0);
    // Its rows are fetched at 80, and with them comes its count for 80.
    let asked = fetches(&view.frame(T0, 0).requests);
    assert_eq!(asked.len(), 1);
    let rows =
        pb::BlockRowsResponse { revision: 3, row_count: 3, first_row: 0, rows: rows_of(0, 0..3) };
    view.apply_rows(T0, &asked[0], &rows).unwrap();
    assert_eq!(view.layout_cols(), 80);
    view.validate().unwrap();
}

#[test]
fn fetching_every_closed_blocks_rows_makes_the_counts_valid_too() {
    let (mut daemon, mut view, _) = counted();
    view.set_layout(40, ROW, key_for(40, ROW));
    // The daemon has the new width (a closed block's rows at a width wait until it has),
    // and only the rows are answered: the window response and the announcement are under
    // way.
    daemon.cols = 40;
    let mut asked = 0;
    for _ in 0..8 {
        let requests = fetches(&view.frame(T0, 0).requests);
        asked += requests.len();
        for request in &requests {
            view.apply_rows(T0, request, &daemon.rows(request).unwrap()).unwrap();
        }
        // The first closed block is on screen from the start, the second after its rows.
        if view.layout_cols() == 40 {
            break;
        }
    }
    assert!(asked >= 2);
    assert_eq!(view.layout_cols(), 40);
    let ids = order(&view);
    assert_eq!(
        (view.block(ids[0]).unwrap().row_count, view.block(ids[1]).unwrap().row_count),
        (6, 8)
    );
    assert_matches(&view, &daemon, true);
}

#[test]
fn a_reconnect_keeps_the_counts_and_the_daemon_announces_nothing_again() {
    let (mut daemon, mut view, _) = counted();
    daemon.write(2, 0, 1, 0, false);
    daemon.flush();
    // The connection is replaced before that delta arrives.
    view.connection_reset();
    assert_eq!(view.layout_cols(), 80, "a reset invalidates no count");
    let request = subscribe_of(&mut view);
    assert_eq!((request.cols, request.layout_cols, request.force_snapshot), (80, 80, false));
    let (responses, resume) = daemon.subscribe(&request, 8);
    assert!(!responses[0].snapshot, "the log reaches back: a replay");
    view.apply_subscribe(&responses[0]).unwrap();
    let mut sent = resume;
    converse(&mut view, &mut daemon, &mut sent);
    // Not one closed block was announced again, and every count is right.
    assert_eq!(daemon.announcements, 0);
    assert_matches(&view, &daemon, true);
    assert_eq!(view.layout_cols(), 80);
}

#[test]
fn a_reconnect_with_stale_counts_says_so_and_gets_them_announced() {
    let (mut daemon, mut view, _) = counted();
    view.set_layout(40, ROW, key_for(40, ROW));
    view.connection_reset();
    let request = subscribe_of(&mut view);
    assert_eq!((request.cols, request.layout_cols), (40, 0));
    let (responses, resume) = daemon.subscribe(&request, 8);
    assert!(!responses[0].snapshot);
    view.apply_subscribe(&responses[0]).unwrap();
    let mut sent = resume;
    converse(&mut view, &mut daemon, &mut sent);
    assert_eq!(daemon.announcements, 1);
    assert_matches(&view, &daemon, true);
    assert_eq!(view.layout_cols(), 40);

    // A snapshot after a reset brings the counts of the width it was asked with.
    daemon.floor = daemon.seq + 1;
    view.set_layout(100, ROW, key_for(100, ROW));
    view.connection_reset();
    converse(&mut view, &mut daemon, &mut sent);
    assert_eq!(view.layout_cols(), 100);
    assert_matches(&view, &daemon, true);
}

#[test]
fn a_block_closed_at_the_daemons_old_width_is_counted_for_that_width() {
    let (mut daemon, mut view, mut sent) = counted();
    view.set_layout(40, ROW, key_for(40, ROW));
    view.set_layout(80, ROW, key_for(80, ROW));
    assert_eq!(view.layout_cols(), 80);
    // The view is at 100 columns now and the daemon, not told yet, finishes the active
    // block: its count is 80 columns' count.
    view.set_layout(100, ROW, key_for(100, ROW));
    daemon.finish(2);
    daemon.flush();
    deliver(&mut view, &daemon, &mut sent);
    assert_eq!(view.layout_cols(), 0);
    view.set_layout(80, ROW, key_for(80, ROW));
    assert_eq!(view.layout_cols(), 80, "every count, the new block's too, is for 80");
}

/// After a width change the counts are the old width's. The daemon confirms the new width
/// at once and applies it later (it debounces), and nothing on the wire says when: so what
/// it announces afterwards is not taken for the new width's count. Only rows are (a count
/// that comes with rows is for their width), and a new subscription.
#[test]
fn after_a_width_change_announced_counts_are_not_taken_for_the_new_width() {
    let (mut daemon, mut view, mut sent) = counted();
    view.set_layout(40, ROW, key_for(40, ROW));
    assert_eq!(view.layout_cols(), 0, "the counts are 80 columns' counts");
    assert_eq!(view.subscribe_request().layout_cols, 0);
    // Back to 80 before a frame told the daemon anything: they are valid again.
    view.set_layout(80, ROW, key_for(80, ROW));
    assert_eq!(view.layout_cols(), 80);

    // To 40 for good. The frame tells the daemon, which confirms the width.
    view.set_layout(40, ROW, key_for(40, ROW));
    let requests = view.frame(T0, 0).requests;
    let windows = window_requests(&requests);
    let [window] = windows.as_slice() else { panic!("expected one window request") };
    assert_eq!(window.cols, 40);
    let response = daemon.set_window(window);
    assert_eq!(response.cols, 40);
    view.apply_window_response(window, &response).unwrap();
    assert_eq!(view.layout_cols(), 0);

    // Before the daemon applies the width, the active block finishes: it is announced
    // with the count of 80 columns (2 rows), after the response that said 40.
    daemon.finish(2);
    daemon.flush();
    deliver(&mut view, &daemon, &mut sent);
    let closed = order(&view)[2];
    assert_eq!(view.block(closed).unwrap().row_count, 2);
    // A view that took the response's word would now say that every count is for 40
    // columns once the other two blocks have been announced again. It says nothing of
    // the kind, and a reconnect in this state asks for every count.
    assert_eq!(view.layout_cols(), 0);
    daemon.settle();
    assert_eq!(daemon.announcements, 1);
    deliver(&mut view, &daemon, &mut sent);
    assert_eq!(view.block(closed).unwrap().row_count, 4, "the count of 40 columns");
    assert_eq!(view.layout_cols(), 0, "right now, but not known to be");
    view.connection_reset();
    let request = subscribe_of(&mut view);
    assert_eq!((request.cols, request.layout_cols), (40, 0));

    // The daemon announces every closed block for the subscription's width, which holds
    // from its first answer on: now the counts are known to be for 40 columns.
    let (responses, resume) = daemon.subscribe(&request, 8);
    assert!(!responses[0].snapshot);
    view.apply_subscribe(&responses[0]).unwrap();
    sent = resume;
    assert_eq!(daemon.announcements, 2);
    deliver(&mut view, &daemon, &mut sent);
    assert_eq!(view.layout_cols(), 40);
    converse(&mut view, &mut daemon, &mut sent);
    assert_matches(&view, &daemon, true);
    assert_eq!(view.layout_cols(), 40);
}

/// The same when the window responses never reach the view: it never depended on them.
#[test]
fn counts_are_not_claimed_for_a_new_width_without_a_window_response_either() {
    let (mut daemon, mut view, mut sent) = counted();
    view.set_layout(40, ROW, key_for(40, ROW));
    let requests = view.frame(T0, 0).requests;
    let window = window_requests(&requests).remove(0);
    daemon.set_window(&window);
    daemon.finish(2);
    daemon.flush();
    daemon.settle();
    deliver(&mut view, &daemon, &mut sent);
    assert_eq!(view.layout_cols(), 0);
    assert_eq!(view.subscribe_request().layout_cols, 0);
}

/// Found by the convergence property. The daemon says a count once per width change it
/// sees: a count that arrives for a width the view has left for a moment is taken, value
/// and all, and is right when the view is back, though the view does not claim so.
#[test]
fn counts_announced_for_a_width_the_view_left_for_a_moment_are_kept() {
    let (mut daemon, mut view, mut sent) = counted();
    let first = order(&view)[0];
    view.set_layout(40, ROW, key_for(40, ROW));
    let requests = view.frame(T0, 0).requests;
    let window = window_requests(&requests).remove(0);
    let response = daemon.set_window(&window);
    view.apply_window_response(&window, &response).unwrap();
    daemon.settle();
    // The pane is 80 columns wide again before the announcement arrives, and no frame
    // runs: the daemon is not told.
    view.set_layout(80, ROW, key_for(80, ROW));
    deliver(&mut view, &daemon, &mut sent);
    assert_eq!(view.block(first).unwrap().row_count, 6, "the count of 40 columns");
    assert_eq!(view.layout_cols(), 0, "not the counts of the 80 columns the view has now");
    // Back at 40. The daemon never saw the view leave: it announces nothing again.
    view.set_layout(40, ROW, key_for(40, ROW));
    converse(&mut view, &mut daemon, &mut sent);
    assert_eq!(daemon.announcements, 1);
    assert_matches(&view, &daemon, true);
}

/// The daemon may answer a subscribe request and later start a snapshot under the same
/// request (contract C-1.4: the subscriber fell behind the delta log, or its width changed
/// while paging). Its counts are for the subscription's width as long as the view has asked
/// for no other; after that the view cannot know which width the snapshot was made for.
#[test]
fn a_snapshot_the_daemon_starts_later_is_counted_for_the_width_the_view_knows() {
    let (daemon, mut view, _) = counted();
    let blocks = |cols: u32| -> Vec<pb::BlockInfo> {
        daemon.blocks.iter().map(|block| at_width(&block.info, cols)).collect()
    };
    // No width change since the subscription: a snapshot in two pages, started over once.
    let first = page(daemon.seq, 0, 3, blocks(80)[..1].to_vec(), true);
    view.apply_subscribe(&first).unwrap();
    view.apply_subscribe(&first).unwrap();
    view.apply_subscribe(&page(daemon.seq, 1, 3, blocks(80)[1..].to_vec(), false)).unwrap();
    assert_eq!(view.layout_cols(), 80);

    // The view asks for 40 columns; then such a snapshot arrives. It may be the document
    // at 80 columns or at 40.
    view.set_layout(40, ROW, key_for(40, ROW));
    assert_eq!(window_requests(&view.frame(T0, 0).requests).len(), 1);
    view.apply_subscribe(&snapshot(daemon.seq, blocks(40))).unwrap();
    assert_eq!(view.layout_cols(), 0);
    view.set_layout(80, ROW, key_for(80, ROW));
    assert_eq!(view.layout_cols(), 0);
    view.validate().unwrap();
}

/// A snapshot the view did not ask for at all says nothing about a width.
#[test]
fn a_response_the_view_did_not_ask_for_is_counted_for_no_width() {
    let view = subscribed(0, vec![info(1, 4)]);
    assert_eq!(view.layout_cols(), 0);
}
