//! Default chrome (WP M1-16 request 1): an estimate for the non-row part of a block the UI
//! has not measured yet, so that a header without rows has a height, is planned, and is
//! measured, and so that a header does not appear one frame after its block.

use console_domain::{BlockKind, ScrollAnchor};

use super::*;

/// A finished command block `bid(n)` with `rows` rows of its own.
fn command(n: u64, rows: u64) -> pb::BlockInfo {
    pb::BlockInfo {
        kind: BlockKind::Command.id().to_owned(),
        command: Some(pb::CommandMeta { command: Some("ls".to_owned()), ..Default::default() }),
        ..info(n, rows)
    }
}

/// A header of 30 units for a command, nothing for other blocks.
fn header(block: &BlockView, _collapsed: bool) -> u64 {
    if block.command.is_some() { 30 } else { 0 }
}

/// `(block, top, height, measured)` of what a frame shows.
fn shown(view: &mut DocumentView) -> Vec<(BlockId, u64, u64, bool)> {
    let plan = view.frame(T0, 0);
    plan.visible.iter().map(|v| (v.block.id, v.top, v.height, v.measured)).collect()
}

#[test]
fn a_block_with_a_header_and_no_rows_is_planned_and_measured() {
    let mut view = subscribed(0, vec![command(1, 0), info(2, 3)]);
    view.scroll_to_offset(0);
    // Without an estimate a block is as tall as its rows: the command has no height, is in
    // no plan, and so is never laid out and never measured.
    assert_eq!(view.index().height_of(bid(1)), Some((0, false)));
    assert_eq!(shown(&mut view), vec![(bid(2), 0, 3 * ROW, false)]);

    view.set_default_chrome(header);
    assert_eq!(view.index().height_of(bid(1)), Some((30, false)));
    assert_eq!(view.index().height_of(bid(2)), Some((3 * ROW, false)));
    // It is in the plan, with `measured == false`: the UI lays it out.
    assert_eq!(shown(&mut view), vec![(bid(1), 0, 30, false), (bid(2), 30, 3 * ROW, false)]);
    // The header turns out to be 34 units tall. The measurement replaces the estimate.
    assert!(view.set_measured(bid(1), 1, 34));
    assert_eq!(shown(&mut view), vec![(bid(1), 0, 34, true), (bid(2), 34, 3 * ROW, false)]);

    // A block that arrives has the estimate from the message that brings it: its header is
    // on screen in the same frame as the block, not one later. By a delta …
    view.apply_delta(&delta(1, vec![opened(command(3, 0), Some(2))])).unwrap();
    assert_eq!(view.index().height_of(bid(3)), Some((30, false)));
    assert_eq!(shown(&mut view).last(), Some(&(bid(3), 34 + 3 * ROW, 30, false)));
    // … and by a snapshot, which keeps what was measured for the blocks that stay.
    view.apply_subscribe(&snapshot(5, vec![command(1, 0), command(4, 2)])).unwrap();
    assert_eq!(view.index().height_of(bid(1)), Some((34, true)));
    assert_eq!(view.index().height_of(bid(4)), Some((2 * ROW + 30, false)));
    view.validate().unwrap();
}

#[test]
fn the_estimate_follows_what_the_block_is() {
    let mut view = subscribed(0, vec![info(1, 3), active(2, 300)]);
    // A header for a command, and more when the block is shown collapsed (a notice).
    view.set_default_chrome(|block, collapsed| {
        header(block, collapsed) + if collapsed { 12 } else { 0 } + u64::from(block.unreadable)
    });
    assert_eq!(view.index().height_of(bid(1)), Some((3 * ROW, false)));

    // The metadata changes: the block turns out to be a command.
    let named = pb::BlockInfo { revision: 2, ..command(1, 3) };
    view.apply_delta(&delta(1, vec![changed(named)])).unwrap();
    assert_eq!(view.index().height_of(bid(1)), Some((3 * ROW + 30, false)));
    // The way the block is shown changes: it finishes with 300 rows, above the limit of
    // 200, and collapses to 5 + 1 + 5 rows.
    let finished = pb::BlockInfo { revision: 2, ..info(2, 300) };
    view.apply_delta(&delta(2, vec![changed(finished)])).unwrap();
    assert_eq!(view.index().height_of(bid(2)), Some((11 * ROW + 12, false)));
    // The user expands it, and lets it collapse again.
    assert!(view.set_collapsed(bid(2), Some(false)));
    assert_eq!(view.index().height_of(bid(2)), Some((300 * ROW, false)));
    assert!(view.set_collapsed(bid(2), None));
    assert_eq!(view.index().height_of(bid(2)), Some((11 * ROW + 12, false)));
    view.validate().unwrap();
}

#[test]
fn the_estimate_can_be_set_again_and_never_replaces_a_measurement() {
    let mut view = subscribed(0, vec![command(1, 2), command(2, 2), active(3, 2)]);
    view.set_default_chrome(header);
    // The UI lays out block 1: its header is 25 tall.
    assert!(view.set_measured(bid(1), 1, 2 * ROW + 25));

    // Another font: every header is taller now.
    view.set_default_chrome(|block, _| if block.command.is_some() { 44 } else { 3 });
    assert_eq!(view.index().height_of(bid(1)), Some((2 * ROW + 25, true)), "measured: kept");
    assert_eq!(view.index().height_of(bid(2)), Some((2 * ROW + 44, false)));
    assert_eq!(view.index().height_of(bid(3)), Some((2 * ROW + 3, false)));

    // What was measured stays with the block through new revisions, as before, whatever the
    // estimate says; a block measured without chrome has none.
    let touched = pb::BlockInfo { revision: 2, ..command(1, 4) };
    view.apply_delta(&delta(1, vec![changed(touched)])).unwrap();
    assert_eq!(view.index().height_of(bid(1)), Some((4 * ROW + 25, false)));
    assert!(view.set_measured(bid(3), 1, 2 * ROW));
    view.apply_delta(&delta(2, vec![rows_op(3, 2, 2, rows_of(3, 2..3), 3)])).unwrap();
    assert_eq!(view.index().height_of(bid(3)), Some((3 * ROW, false)));
    // A new layout voids the measured heights, not what was learned of the chrome.
    view.set_layout(COLS, 12, key_for(COLS, 12));
    view.set_default_chrome(|_, _| 50);
    assert_eq!(view.index().height_of(bid(1)), Some((4 * 12 + 25, false)));
    assert_eq!(view.index().height_of(bid(2)), Some((2 * 12 + 50, false)));
    view.validate().unwrap();
}

/// The anchor rules stay: whatever height replaces an estimate, what is at the top edge of
/// the viewport, and everything above it, stays where it is on screen.
#[test]
fn a_measurement_that_replaces_the_estimate_moves_nothing_at_or_above_the_anchor() {
    // Twenty commands of four rows; every one is estimated at 4 × 10 + 30 = 70 units.
    let mut view = subscribed(0, (0..20).map(|n| command(n, 4)).collect());
    view.set_default_chrome(header);
    assert_eq!(view.index().total_height(), 20 * 70);
    // The user reads block 10 from one row down.
    view.scroll_to_offset(10 * 70 + ROW);
    // Where block `n` is on screen: its top edge relative to the viewport's.
    let on_screen = |view: &mut DocumentView, n: u64| {
        let plan = view.frame(T0, 0);
        let block = plan.visible.iter().find(|shown| shown.block.id == bid(n)).unwrap();
        block.top as i64 - plan.top_offset as i64
    };
    assert_eq!(view.frame(T0, 0).top_offset, 710);
    let anchor = view.viewport().anchor;
    assert_eq!(anchor, ScrollAnchor { block: Some(bid(10)), row: 1 });
    let (at_top, below) = (on_screen(&mut view, 10), on_screen(&mut view, 11));
    assert_eq!((at_top, below), (-(ROW as i64), 60));

    // Above the anchor: one header measures taller than estimated, one shorter. The
    // document's offsets shift by the difference; nothing on screen moves.
    assert!(view.set_measured(bid(3), 1, 4 * ROW + 44));
    assert!(view.set_measured(bid(5), 1, 4 * ROW + 10));
    assert_eq!(view.frame(T0, 0).top_offset, 710 + 14 - 20);
    assert_eq!((on_screen(&mut view, 10), on_screen(&mut view, 11)), (at_top, below));
    assert_eq!(view.viewport().anchor, anchor);

    // Below the anchor: nothing at or above it moves, on screen or in the document.
    assert!(view.set_measured(bid(11), 1, 4 * ROW + 50));
    assert!(view.set_measured(bid(15), 1, 4 * ROW));
    assert_eq!(view.frame(T0, 0).top_offset, 704);
    assert_eq!((on_screen(&mut view, 10), on_screen(&mut view, 11)), (at_top, below));
    assert_eq!(view.viewport().anchor, anchor);

    // A new estimate for all the blocks that were never measured, above and below alike.
    view.set_default_chrome(|_, _| 36);
    assert_eq!((on_screen(&mut view, 10), on_screen(&mut view, 11)), (at_top, below + 6));
    assert_eq!(view.viewport().anchor, anchor);
    assert!(!view.viewport().follow_output);
    view.validate().unwrap();
}

#[test]
fn a_viewport_that_follows_output_stays_at_the_end_when_estimates_are_replaced() {
    let mut view = subscribed(0, (0..20).map(|n| command(n, 4)).collect());
    view.set_default_chrome(header);
    let bottom = |view: &mut DocumentView| view.frame(T0, 0).top_offset + 10 * ROW;
    assert_eq!(bottom(&mut view), 20 * 70);
    assert!(view.set_measured(bid(19), 1, 4 * ROW + 41));
    assert!(view.set_measured(bid(2), 1, 4 * ROW + 7));
    assert_eq!(bottom(&mut view), view.index().total_height());
    assert!(view.viewport().follow_output);
}

/// Setting the estimate is a pass over the block table; a frame costs what it cost before
/// (`tests/document_cost.rs` measures the frame on 100,000 blocks, unchanged).
#[test]
fn setting_the_estimate_is_one_pass_and_a_frame_makes_none() {
    let mut view = subscribed(0, (0..1_000).map(|n| command(n, 3)).collect());
    view.frame(T0, 0);
    view.reset_block_visits();
    view.set_default_chrome(header);
    assert_eq!(view.block_visits(), 1_000);
    assert_eq!(view.index().total_height(), 1_000 * (3 * ROW + 30));

    // The same estimate again: a pass, and not one index entry is touched.
    view.index().reset_node_visits();
    view.set_default_chrome(header);
    assert_eq!(view.index().node_visits(), 0);

    view.frame(T0, 0);
    view.reset_block_visits();
    let visible = view.frame(T0, 0).visible.len() as u64;
    assert!(visible <= 4 && view.block_visits() <= 2 * visible, "{} visits", view.block_visits());
}
