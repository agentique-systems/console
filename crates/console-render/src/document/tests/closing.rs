//! The delta that closes a block (contract C-1.4, the comment on `RowsDelta.cols` as
//! clarified 2026-11-15), in the shapes the publisher sends (`console_mux::publish`):
//!
//! - the subscriber's width is the PTY's: `block_changed` and one patch **on the revision
//!   the client holds**, stamped with the subscriber's width, from the first changed row on
//!   (often no row at all). The width of a patch speaks for the whole block as the patch
//!   leaves it: the rows the view held for the active block are the closed block's rows;
//! - the widths differ: `block_changed` and a patch that stands alone at the subscriber's
//!   width;
//! - the block is outside the window: `block_changed` alone, and nothing is kept.
//!
//! The publisher sends the `rows` op first; both orders are tested throughout.

use super::*;

/// A live view at 80 columns of a closed block (1, four rows) and the active block (2, six
/// rows at revision 4), every row in memory.
fn running() -> DocumentView {
    let running = pb::BlockInfo { revision: 4, ..active(2, 6) };
    let mut view = subscribed(0, vec![info(1, 4), running]);
    view.scroll_to_offset(0);
    for _ in 0..4 {
        for request in fetches(&view.frame(T0, 0).requests) {
            let n = if request.block_id == bid(1).to_bytes() { 1 } else { 2 };
            let (revision, rows) = if n == 1 { (1, 4) } else { (4, 6) };
            view.apply_rows(T0, &request, &answer(n, revision, rows, &request)).unwrap();
        }
    }
    assert_eq!(texts(&view, 0..6), ["b2r0", "b2r1", "b2r2", "b2r3", "b2r4", "b2r5"]);
    view
}

/// The texts of rows `rows` of block 2 that are in memory; `-` for a row that is not.
fn texts(view: &DocumentView, rows: std::ops::Range<u64>) -> Vec<String> {
    rows.map(|row| view.row(bid(2), row).map_or("-".to_owned(), |row| row.text.clone())).collect()
}

/// Block 2 finished at `revision` with `rows` rows.
fn finished(revision: u64, rows: u64) -> pb::DocumentOp {
    changed(pb::BlockInfo { revision, ..info(2, rows) })
}

/// Applies the closing delta `[rows.., block_changed]` in the publisher's order, or with the
/// `block_changed` first.
fn close(
    view: &mut DocumentView,
    rows: Vec<pb::DocumentOp>,
    announcement: pb::DocumentOp,
    rows_first: bool,
) {
    let mut ops = rows;
    if rows_first {
        ops.push(announcement);
    } else {
        ops.insert(0, announcement);
    }
    let seq = view.last_seq() + 1;
    assert_eq!(view.apply_delta(&delta(seq, ops)), Ok(DeltaOutcome::Applied));
    assert!(view.block(bid(2)).unwrap().lifecycle.is_closed());
    view.validate().unwrap();
}

/// The frame after the delta: how many rows of block 2 it shows from memory, and what it
/// asks for.
fn next_frame(view: &mut DocumentView) -> (usize, Vec<(BlockId, u64, u32)>) {
    let plan = view.frame(T0, 0);
    let shown = plan.visible.iter().find(|shown| shown.block.id == bid(2)).unwrap();
    (shown.loaded.len(), fetch_list(&plan.requests))
}

#[test]
fn closing_with_a_patch_of_no_rows_on_the_held_revision_keeps_every_row() {
    for rows_first in [true, false] {
        let mut view = running();
        // Nothing but the lifecycle changed: the patch lists no row (`first_row ==
        // row_count`) and says that the block, as it is, is laid out for 80 columns.
        let patch = at_cols(COLS, rows_from(2, 4, 5, 6, vec![], 6));
        close(&mut view, vec![patch], finished(5, 6), rows_first);
        assert_eq!(texts(&view, 0..6), ["b2r0", "b2r1", "b2r2", "b2r3", "b2r4", "b2r5"]);
        // The finished command is on screen in the next frame, whole, and nothing is asked.
        assert_eq!(next_frame(&mut view), (6, vec![]), "rows first: {rows_first}");
        assert_eq!(view.stats().discarded_row_deltas, 0);
        assert_eq!(view.block(bid(2)).unwrap().revision, 5);
        // The count came with a patch for the view's width: it is that width's count, and
        // so is block 1's once its rows were fetched at that width.
        assert_eq!(view.layout_cols(), COLS);
    }
}

#[test]
fn closing_with_a_tail_patch_on_the_held_revision_keeps_the_rows_below_it() {
    for rows_first in [true, false] {
        let mut view = running();
        // The last output and the closing in one delta: rows 4.. are new, the block has
        // seven rows now.
        let patch = at_cols(COLS, rows_from(2, 4, 5, 4, rows_of(7, 4..7), 7));
        close(&mut view, vec![patch], finished(5, 7), rows_first);
        assert_eq!(texts(&view, 0..7), ["b2r0", "b2r1", "b2r2", "b2r3", "b7r4", "b7r5", "b7r6"]);
        assert_eq!(next_frame(&mut view), (7, vec![]), "rows first: {rows_first}");
        assert_eq!(view.stats().discarded_row_deltas, 0);
    }
}

#[test]
fn closing_at_the_revision_the_view_holds_keeps_the_rows_too() {
    for rows_first in [true, false] {
        let mut view = running();
        // The revision did not move (`base_revision == revision`, both the held one): a
        // patch that stands alone from its first row on, and the rows below it stay.
        let patch = at_cols(COLS, rows_from(2, 4, 4, 6, vec![], 6));
        close(&mut view, vec![patch], finished(4, 6), rows_first);
        assert_eq!(texts(&view, 0..6), ["b2r0", "b2r1", "b2r2", "b2r3", "b2r4", "b2r5"]);
        assert_eq!(next_frame(&mut view), (6, vec![]));

        // When the rows from the first changed one on do not fit a delta, the publisher
        // says so in two such patches: the block shrinks to the first changed row, and the
        // last rows that fit follow. The rows below stay, the gap is fetched.
        let mut view = running();
        let shrink = at_cols(COLS, rows_from(2, 4, 4, 2, vec![], 2));
        let tail = at_cols(COLS, rows_from(2, 4, 4, 5, rows_of(7, 5..7), 7));
        close(&mut view, vec![shrink, tail], finished(4, 7), rows_first);
        assert_eq!(texts(&view, 0..7), ["b2r0", "b2r1", "-", "-", "-", "b7r5", "b7r6"]);
        assert_eq!(next_frame(&mut view).1, vec![(bid(2), 2, 3)], "rows first: {rows_first}");
    }
}

#[test]
fn closing_with_a_patch_on_a_revision_the_view_does_not_hold_drops_and_fetches() {
    for rows_first in [true, false] {
        let mut view = running();
        // A patch on revision 3; the view's rows are revision 4's.
        let patch = at_cols(COLS, rows_from(2, 3, 5, 4, rows_of(7, 4..6), 6));
        close(&mut view, vec![patch], finished(5, 6), rows_first);
        assert_eq!(texts(&view, 0..6), ["-", "-", "-", "-", "b7r4", "b7r5"]);
        assert_eq!(next_frame(&mut view), (2, vec![(bid(2), 0, 4)]), "rows first: {rows_first}");
    }
}

#[test]
fn closing_with_a_patch_that_stands_alone_at_the_views_width_replaces_the_rows() {
    for rows_first in [true, false] {
        let mut view = running();
        // The PTY is not 80 columns wide: the closed block is laid out anew, nine rows, and
        // the patch does not build on what the view holds.
        let patch = at_cols(COLS, rows_from(2, 5, 5, 0, rows_of(7, 0..9), 9));
        close(&mut view, vec![patch], finished(5, 9), rows_first);
        assert_eq!(texts(&view, 0..2), ["b7r0", "b7r1"]);
        assert_eq!(next_frame(&mut view), (9, vec![]), "rows first: {rows_first}");

        // Only its last rows fit the delta: the others are fetched, none is the old layout's.
        let mut view = running();
        let patch = at_cols(COLS, rows_from(2, 5, 5, 6, rows_of(7, 6..9), 9));
        close(&mut view, vec![patch], finished(5, 9), rows_first);
        assert_eq!(texts(&view, 4..9), ["-", "-", "b7r6", "b7r7", "b7r8"]);
        assert_eq!(next_frame(&mut view).1, vec![(bid(2), 0, 6)]);
    }
}

#[test]
fn closing_at_another_width_than_the_views_discards_and_fetches() {
    for rows_first in [true, false] {
        // On the held revision, as when the daemon believes the view is as wide as the PTY.
        let mut view = running();
        let patch = at_cols(100, rows_from(2, 4, 5, 6, vec![], 6));
        close(&mut view, vec![patch], finished(5, 6), rows_first);
        assert_eq!(texts(&view, 0..6), ["-"; 6], "rows first: {rows_first}");
        assert_eq!(view.stats().discarded_row_deltas, 1);
        assert_eq!(view.sync_state(), SyncState::Live);
        let (shown, asked) = next_frame(&mut view);
        assert_eq!((shown, asked), (0, vec![(bid(2), 0, 6)]));

        // Standing alone.
        let mut view = running();
        let patch = at_cols(100, rows_from(2, 5, 5, 0, rows_of(7, 0..5), 5));
        close(&mut view, vec![patch], finished(5, 5), rows_first);
        assert_eq!(texts(&view, 0..5), ["-"; 5]);
        assert_eq!(view.stats().discarded_row_deltas, 1);

        // At the PTY's width (`cols` 0): the publisher never sends that for a block it
        // closes, and the rule is the same.
        let mut view = running();
        let patch = rows_from(2, 4, 5, 6, vec![], 6);
        close(&mut view, vec![patch], finished(5, 6), rows_first);
        assert_eq!(texts(&view, 0..6), ["-"; 6]);
        assert_eq!(view.stats().discarded_row_deltas, 1);
    }
}

#[test]
fn closing_without_a_rows_op_keeps_nothing() {
    // The block is outside the daemon's window for this subscriber: `block_changed` alone.
    let mut view = running();
    close(&mut view, vec![], finished(5, 6), true);
    assert_eq!(texts(&view, 0..6), ["-"; 6]);
    // At the revision the view holds as well: nothing says the PTY was 80 columns wide.
    let mut view = running();
    close(&mut view, vec![], finished(4, 6), true);
    assert_eq!(texts(&view, 0..6), ["-"; 6]);
    assert_eq!(next_frame(&mut view), (0, vec![(bid(2), 0, 6)]));
    // And a patch for the block in a later delta does not bring them back.
    let seq = view.last_seq() + 1;
    let late = at_cols(COLS, rows_from(2, 4, 5, 6, vec![], 6));
    view.apply_delta(&delta(seq, vec![late])).unwrap();
    assert_eq!(texts(&view, 0..6), ["-"; 6]);
}

#[test]
fn a_patch_for_the_views_width_does_not_make_a_closed_block_of_an_active_one() {
    // Without the `block_changed` the block stays active: laid out at the PTY's width,
    // whatever the patch says. Its rows go, as rows for another width than the block's.
    let mut view = running();
    let seq = view.last_seq() + 1;
    let patch = at_cols(COLS, rows_from(2, 4, 5, 6, vec![], 6));
    view.apply_delta(&delta(seq, vec![patch])).unwrap();
    assert!(!view.block(bid(2)).unwrap().lifecycle.is_closed());
    assert_eq!(texts(&view, 0..6), ["-"; 6]);
    assert_eq!(view.stats().discarded_row_deltas, 1);
}

// ---- the cursor of a `rows` op that is discarded for its width ---------------------------

/// The cursor of a `rows` op is taken whether or not its rows are kept: at the revision
/// the view holds, and at a new one.
#[test]
fn the_cursor_of_a_rows_op_is_taken_whether_or_not_its_rows_are_kept() {
    let cursor = |col: u32| {
        Some(pb::Cursor { col, row: 5, shape: 0, visible: true, screen_first_row: None })
    };
    let with_cursor = |mut op: pb::DocumentOp, col: Option<u32>| {
        if let Some(Wire::Rows(rows)) = &mut op.op {
            rows.cursor = col.and_then(cursor);
        }
        op
    };
    let col = |view: &DocumentView, n: u64| view.cursor(bid(n)).map(|cursor| cursor.col);
    let mut view = running();
    let apply = |view: &mut DocumentView, op: pb::DocumentOp| {
        let seq = view.last_seq() + 1;
        view.apply_delta(&delta(seq, vec![op])).unwrap();
        view.validate().unwrap();
    };

    // Kept rows, as before: the active block's, at the PTY's width.
    apply(&mut view, with_cursor(rows_from(2, 4, 4, 6, vec![], 6), Some(3)));
    assert_eq!((col(&view, 2), view.cursor_block()), (Some(3), Some(bid(2))));

    // Rows for another width at the revision the view holds: nothing about the rows is
    // taken, the cursor is.
    apply(
        &mut view,
        with_cursor(at_cols(100, rows_from(2, 4, 4, 0, rows_of(9, 0..8), 8)), Some(7)),
    );
    assert_eq!(view.stats().discarded_row_deltas, 1);
    assert_eq!(view.block(bid(2)).unwrap().row_count, 6);
    assert_eq!(texts(&view, 0..2), ["b2r0", "b2r1"]);
    assert_eq!((col(&view, 2), view.cursor_block()), (Some(7), Some(bid(2))));
    // The same op without a cursor: the cursor left the block.
    apply(&mut view, with_cursor(at_cols(100, rows_from(2, 4, 4, 0, rows_of(9, 0..8), 8)), None));
    assert_eq!((col(&view, 2), view.cursor_block()), (None, None));

    // Rows for another width at a new revision: the rows go, the cursor is taken.
    apply(
        &mut view,
        with_cursor(at_cols(100, rows_from(2, 4, 5, 0, rows_of(9, 0..8), 8)), Some(9)),
    );
    assert_eq!(view.stats().discarded_row_deltas, 3);
    assert_eq!(texts(&view, 0..2), ["-", "-"]);
    assert_eq!((col(&view, 2), view.cursor_block()), (Some(9), Some(bid(2))));
    apply(&mut view, with_cursor(at_cols(100, rows_from(2, 5, 6, 0, rows_of(9, 0..8), 8)), None));
    assert_eq!((col(&view, 2), view.cursor_block()), (None, None));

    // A discarded op on another block takes the cursor from the block that had it.
    apply(&mut view, with_cursor(rows_from(2, 6, 6, 8, vec![], 8), Some(1)));
    assert_eq!(view.cursor_block(), Some(bid(2)));
    apply(&mut view, with_cursor(rows_from(1, 1, 1, 0, rows_of(9, 0..4), 4), Some(2)));
    assert_eq!(view.stats().discarded_row_deltas, 5);
    assert_eq!((col(&view, 1), col(&view, 2), view.cursor_block()), (Some(2), None, Some(bid(1))));
}
