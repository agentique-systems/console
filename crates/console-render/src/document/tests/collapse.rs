//! The user's collapse choice (WP M1-16 request 3; spec §4.6 "collapse/expand"): any closed
//! block with more rows than the previews show can be collapsed, a block above the limit can
//! be expanded, and `None` is the automatic rule. The limit in these tests is 200 rows, with
//! previews of 5 rows.

use super::*;

#[test]
fn the_user_collapses_a_block_below_the_limit() {
    let mut view = subscribed(0, vec![info(1, 30), info(2, 8), active(3, 30)]);
    view.scroll_to_offset(0);
    // Thirty rows are far below the limit: shown whole by the automatic rule.
    assert_eq!(view.hidden_rows(bid(1)), None);
    // Collapsing does something for a closed block with more rows than 5 + 5.
    assert!(view.collapsible(bid(1)));
    assert!(!view.collapsible(bid(2)), "the previews show all of its eight rows");
    assert!(!view.collapsible(bid(3)), "the active block");
    assert!(!view.collapsible(bid(9)), "not a block");

    assert!(view.set_collapsed(bid(1), Some(true)));
    assert_eq!(view.hidden_rows(bid(1)), Some(5..25));
    assert_eq!(view.collapse_choice(bid(1)), Some(true));
    // 5 head rows, one row for the hidden ones, 5 tail rows.
    assert_eq!(view.index().height_of(bid(1)), Some((11 * ROW, false)));

    // The frame shows the previews, says so, and asks for their rows only.
    let plan = view.frame(T0, 0);
    let shown = &plan.visible[0];
    assert_eq!(
        (shown.block.id, shown.rows.clone(), shown.tail_rows.clone()),
        (bid(1), 0..5, 25..29)
    );
    assert_eq!((shown.hidden.clone(), shown.collapsible), (Some(5..25), true));
    assert_eq!(fetch_list(&plan.requests), vec![(bid(1), 0, 5), (bid(1), 25, 5)]);
    let requests = fetches(&plan.requests);
    for request in &requests {
        view.apply_rows(T0, request, &answer(1, 1, 30, request)).unwrap();
    }
    // The hidden rows are never asked for, however many frames pass.
    assert_eq!(fetches(&idle(&mut view, 5)), vec![]);
    assert_eq!(view.row(bid(1), 10), None);

    // Expanding asks for what is shown then.
    assert!(view.set_collapsed(bid(1), Some(false)));
    assert_eq!(view.hidden_rows(bid(1)), None);
    assert_eq!(view.index().height_of(bid(1)), Some((30 * ROW, false)));
    let plan = view.frame(T0, 0);
    assert_eq!((plan.visible[0].hidden.clone(), plan.visible[0].collapsible), (None, true));
    assert!(!fetches(&plan.requests).is_empty());
    view.validate().unwrap();
}

#[test]
fn a_choice_for_a_block_that_cannot_be_collapsed_waits() {
    let mut view = subscribed(0, vec![info(2, 8), active(3, 30)]);
    // Too short, and active: the choice is taken and changes nothing yet.
    assert!(view.set_collapsed(bid(2), Some(true)));
    assert!(view.set_collapsed(bid(3), Some(true)));
    assert_eq!((view.hidden_rows(bid(2)), view.hidden_rows(bid(3))), (None, None));
    assert_eq!(view.index().total_height(), 38 * ROW);
    assert!(!view.set_collapsed(bid(9), Some(true)), "not a block");

    // The active block finishes: it is collapsed, as the user said.
    let finished = pb::BlockInfo { revision: 2, ..info(3, 30) };
    view.apply_delta(&delta(1, vec![changed(finished)])).unwrap();
    assert_eq!(view.hidden_rows(bid(3)), Some(5..25));
    assert!(view.collapsible(bid(3)));
    // The short block is laid out anew with more rows (a narrower pane): collapsed too.
    view.apply_delta(&delta(2, vec![changed(info(2, 16))])).unwrap();
    assert_eq!(view.hidden_rows(bid(2)), Some(5..11));
    view.validate().unwrap();
}

#[test]
fn above_the_limit_the_user_expands_and_none_restores_the_automatic_rule() {
    let mut view = subscribed(0, vec![info(1, 1_000), info(2, 30)]);
    // The automatic rule collapses the long block and leaves the short one.
    assert_eq!((view.hidden_rows(bid(1)), view.hidden_rows(bid(2))), (Some(5..995), None));
    assert_eq!(view.collapse_choice(bid(1)), None);
    assert!(view.collapsible(bid(1)));

    assert!(view.set_collapsed(bid(1), Some(false)));
    assert_eq!(view.hidden_rows(bid(1)), None);
    assert!(view.set_collapsed(bid(1), Some(true)));
    assert_eq!(view.hidden_rows(bid(1)), Some(5..995));
    // `None`: the rule again, for both.
    assert!(view.set_collapsed(bid(2), Some(true)));
    assert_eq!(view.hidden_rows(bid(2)), Some(5..25));
    assert!(view.set_collapsed(bid(1), None) && view.set_collapsed(bid(2), None));
    assert_eq!((view.hidden_rows(bid(1)), view.hidden_rows(bid(2))), (Some(5..995), None));
    assert_eq!((view.collapse_choice(bid(1)), view.collapse_choice(bid(2))), (None, None));

    // `set_expanded` is two of the three choices.
    assert!(view.set_expanded(bid(1), true));
    assert_eq!(view.collapse_choice(bid(1)), Some(false));
    assert!(view.set_expanded(bid(1), false));
    assert_eq!(view.collapse_choice(bid(1)), None);
    assert_eq!(view.hidden_rows(bid(1)), Some(5..995));
}

#[test]
fn a_changed_choice_voids_the_measured_height_only_when_the_block_looks_different() {
    let mut view = subscribed(0, vec![info(1, 30)]);
    assert!(view.set_measured(bid(1), 1, 30 * ROW + 7));
    // From the rule to "expanded": shown whole either way.
    assert!(view.set_collapsed(bid(1), Some(false)));
    assert_eq!(view.index().height_of(bid(1)), Some((30 * ROW + 7, true)));
    // Collapsed: another layout. The chrome the UI measured stays in the estimate.
    assert!(view.set_collapsed(bid(1), Some(true)));
    assert_eq!(view.index().height_of(bid(1)), Some((11 * ROW + 7, false)));
    assert!(view.set_measured(bid(1), 1, 11 * ROW + 9));
    assert!(view.set_collapsed(bid(1), None));
    assert_eq!(view.index().height_of(bid(1)), Some((30 * ROW + 9, false)));
}

#[test]
fn the_users_choice_stays_with_the_block_through_deltas_and_snapshots() {
    let mut view = subscribed(0, vec![info(1, 30), active(2, 30), info(3, 1_000)]);
    assert!(view.set_collapsed(bid(1), Some(true)));
    assert!(view.set_collapsed(bid(2), Some(true)));
    assert!(view.set_collapsed(bid(3), Some(false)));
    let hidden = |view: &DocumentView| [1, 2, 3].map(|n| view.hidden_rows(bid(n)));
    assert_eq!(hidden(&view), [Some(5..25), None, None]);

    // New metadata and a new revision; a reflow at the same revision.
    let moved = pb::BlockInfo { revision: 2, updated_ms: 9, ..info(1, 30) };
    view.apply_delta(&delta(1, vec![changed(moved)])).unwrap();
    assert_eq!(hidden(&view), [Some(5..25), None, None]);
    let reflowed = pb::BlockInfo { revision: 2, ..info(1, 60) };
    let longer = pb::BlockInfo { revision: 2, ..info(3, 2_000) };
    view.apply_delta(&delta(2, vec![changed(reflowed), changed(longer)])).unwrap();
    assert_eq!(hidden(&view), [Some(5..55), None, None]);
    // Too few rows to hide any, then enough again: the choice waited.
    let short = pb::BlockInfo { revision: 3, ..info(1, 9) };
    view.apply_delta(&delta(3, vec![changed(short)])).unwrap();
    assert_eq!(hidden(&view), [None, None, None]);
    let long = pb::BlockInfo { revision: 4, ..info(1, 40) };
    view.apply_delta(&delta(4, vec![changed(long)])).unwrap();
    assert_eq!(hidden(&view), [Some(5..35), None, None]);
    // The active block gets rows and finishes.
    let burst = rows_op(2, 2, 30, rows_of(2, 30..34), 34);
    let finished = pb::BlockInfo { revision: 3, ..info(2, 34) };
    view.apply_delta(&delta(5, vec![burst, changed(finished)])).unwrap();
    assert_eq!(hidden(&view), [Some(5..35), Some(5..29), None]);

    // A snapshot keeps the choices of the blocks that stay; new blocks follow the rule.
    let blocks = vec![
        pb::BlockInfo { revision: 7, ..info(1, 50) },
        pb::BlockInfo { revision: 9, ..info(3, 3_000) },
        info(4, 1_000),
        info(5, 30),
    ];
    view.apply_subscribe(&snapshot(9, blocks)).unwrap();
    assert_eq!(view.hidden_rows(bid(1)), Some(5..45));
    assert_eq!(view.hidden_rows(bid(3)), None, "the user expanded it");
    assert_eq!(view.hidden_rows(bid(4)), Some(5..995), "a block the user did not touch");
    assert_eq!(view.hidden_rows(bid(5)), None);
    assert_eq!(view.collapse_choice(bid(1)), Some(true));

    // A reconnect answered by a replay changes nothing either.
    view.connection_reset();
    subscribe_of(&mut view);
    view.apply_subscribe(&replay(9)).unwrap();
    assert_eq!((view.hidden_rows(bid(1)), view.hidden_rows(bid(3))), (Some(5..45), None));

    // A block that is removed takes its choice with it.
    let again = opened(info(1, 50), None);
    view.apply_delta(&delta(10, vec![removed(1), again])).unwrap();
    assert_eq!((view.collapse_choice(bid(1)), view.hidden_rows(bid(1))), (None, None));
    view.validate().unwrap();
}
