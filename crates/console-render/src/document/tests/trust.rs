//! `verification_lost` (contract C-1.3; ADR-008 Amendment B, ADR-021): the labels are
//! withdrawn in place, the document stays unverified whatever the daemon sends afterwards,
//! and the UI is told exactly when a label changed (WP M1-19 brief tests 1 to 4 and 7).

use console_domain::{BlockKind, Trust};

use super::*;

const CONFLICTING: i32 = pb::VerificationLostReason::ConflictingHello as i32;
const INVALID: i32 = pb::VerificationLostReason::InvalidHello as i32;

/// `info` at another revision.
fn at_revision(revision: u64, info: pb::BlockInfo) -> pb::BlockInfo {
    pb::BlockInfo { revision, ..info }
}

/// The labels of blocks `1..`, in document order, as a string of `V` and `U`.
fn label_string(view: &DocumentView) -> String {
    labels(view)
        .iter()
        .map(|(_, trust)| if *trust == Trust::Verified { 'V' } else { 'U' })
        .collect()
}

/// Applies `ops` as the next delta, which must be accepted.
fn apply(view: &mut DocumentView, ops: Vec<pb::DocumentOp>) {
    let seq = view.last_seq() + 1;
    assert_eq!(view.apply_delta(&delta(seq, ops)), Ok(DeltaOutcome::Applied));
    view.validate().unwrap();
}

/// Applies `ops` as the next delta and returns by how much the trust epoch moved.
fn epoch_step(view: &mut DocumentView, ops: Vec<pb::DocumentOp>) -> u64 {
    let before = view.trust_epoch();
    apply(view, ops);
    view.trust_epoch() - before
}

/// A view of one verified block that has lost verification on its connection.
fn lost_view() -> DocumentView {
    let mut view = subscribed(1, vec![info(1, 2)]);
    apply(&mut view, vec![lost(CONFLICTING)]);
    assert_eq!(label_string(&view), "U");
    view
}

// ---- the op, in place (test 1) ------------------------------------------------------------

#[test]
fn losing_verification_withdraws_every_label_and_touches_nothing_else() {
    // Twelve blocks of four rows: a finished command, one block that never was verified,
    // and an active block that holds the cursor.
    let mut blocks: Vec<pb::BlockInfo> = (1..=11).map(|n| info(n, 4)).collect();
    blocks[1].kind = BlockKind::Command.id().to_owned();
    blocks[1].command = Some(pb::CommandMeta {
        command: Some("cargo test".to_owned()),
        cwd: Some(pb::EnvPath { wsl_distro: String::new(), path: "C:\\src".to_owned() }),
        started_ms: Some(10),
        ended_ms: Some(25),
        exit_code: Some(101),
        exit_unknown: false,
    });
    blocks[3] = unverified(info(4, 4));
    let cursor = pb::Cursor { col: 1, row: 3, shape: 0, visible: true, screen_first_row: None };
    blocks.push(pb::BlockInfo { cursor: Some(cursor), ..active(12, 4) });
    let sizes: Vec<(u64, u64)> = (1..=12).map(|n| (n, 4)).collect();
    let mut view = subscribed(3, blocks);

    // Scroll into the middle: the window is then a range of blocks around the viewport, and
    // blocks on both sides lie outside it.
    view.scroll_to_offset(20 * ROW);
    let requests = view.frame(T0, 0).requests;
    let window = windows(&requests).pop().expect("the window moved");
    assert!(!window.follow_tail);
    let outside = |edge: &[u8], end: u64| BlockId::from_bytes(edge).unwrap() != bid(end);
    assert!(outside(&window.first_block, 1) && outside(&window.last_block, 12));
    for fetch in fetches(&requests) {
        let n = (1..=12).find(|n| bid(*n).to_bytes()[..] == fetch.block_id[..]).unwrap();
        view.apply_rows(T0, &fetch, &answer(n, 1, 4, &fetch)).unwrap();
    }
    // Rows are loaded and heights measured for what is on screen.
    load_all(&mut view, &sizes);
    measure_visible(&mut view);
    load_all(&mut view, &sizes);

    let ids = order(&view);
    let metadata: Vec<BlockView> = ids.iter().map(|id| view.block(*id).unwrap().clone()).collect();
    let verified = metadata.iter().filter(|block| block.trust == Trust::Verified).count();
    assert_eq!(verified, 11);
    let rows_of_all = |view: &DocumentView| -> Vec<Option<RowData>> {
        ids.iter().flat_map(|id| (0..4).map(|row| view.row(*id, row).cloned())).collect()
    };
    let heights_of_all = |view: &DocumentView| -> Vec<Option<(u64, bool)>> {
        ids.iter().map(|id| view.index().height_of(*id)).collect()
    };
    let shown = |view: &mut DocumentView| -> Vec<(BlockId, u64, bool, usize)> {
        let plan = view.frame(T0, 0);
        assert!(plan.requests.is_empty(), "nothing is asked for: {:?}", plan.requests);
        plan.visible.iter().map(|s| (s.block.id, s.top, s.measured, s.loaded.len())).collect()
    };
    let rows = rows_of_all(&view);
    let heights = heights_of_all(&view);
    let on_screen = shown(&mut view);
    assert!(rows.iter().flatten().count() >= 10, "rows are cached");
    assert!(heights.iter().flatten().filter(|(_, measured)| *measured).count() >= 2);
    let viewport = *view.viewport();
    assert!(!viewport.follow_output && viewport.anchor.block.is_some());
    let (memory, stats, epoch) = (view.memory(), view.stats(), view.trust_epoch());

    assert_eq!(view.apply_delta(&delta(4, vec![lost(CONFLICTING)])), Ok(DeltaOutcome::Applied));

    // Every label is withdrawn, at once: closed and active, inside the window and outside.
    assert_eq!(label_string(&view), "U".repeat(12));
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::ConflictingHello));
    assert_eq!(view.trust_epoch(), epoch + 1);
    // And nothing else: metadata (command, exit status, lifecycle, revision), the cursor,
    // the rows, the measured heights, and the scroll position.
    for (id, before) in ids.iter().zip(&metadata) {
        let expected = BlockView { trust: Trust::Unverified, ..before.clone() };
        assert_eq!(view.block(*id), Some(&expected), "metadata of {id}");
    }
    assert_eq!(view.cursor_block(), Some(bid(12)));
    assert_eq!(rows_of_all(&view), rows);
    assert_eq!(heights_of_all(&view), heights);
    assert_eq!(*view.viewport(), viewport);
    assert_eq!(view.memory(), memory);
    assert_eq!(view.last_seq(), 4);
    // No round trip: the view is as live as it was, the op was neither refused nor counted
    // as unknown, and no frame asks for anything because of it.
    assert_eq!(view.sync_state(), SyncState::Live);
    assert_eq!(view.stats(), stats);
    assert_eq!(shown(&mut view), on_screen);
    assert!(idle(&mut view, 5).is_empty());
    assert_eq!((view.inflight_fetches(), view.next_wakeup()), (0, None));
    assert!(view.frame(T0, 0).visible.iter().all(|s| s.block.trust == Trust::Unverified));
    view.validate().unwrap();
}

// ---- idempotence, order, atomicity (test 2) -----------------------------------------------

#[test]
fn losing_verification_twice_is_losing_it_once() {
    let mut view = subscribed(1, vec![info(1, 2), active(2, 3)]);
    view.reset_block_visits();
    apply(&mut view, vec![lost(CONFLICTING)]);
    let state = |view: &DocumentView| {
        (labels(view), view.trust_epoch(), view.verification_lost(), view.stats(), view.memory())
    };
    let once = state(&view);
    assert_eq!(label_string(&view), "UU");

    // Again, with another reason, and twice in one delta: nothing moves, the reason first
    // given stands, and the block table is not walked a second time.
    view.reset_block_visits();
    assert_eq!(view.apply_delta(&delta(3, vec![lost(INVALID)])), Ok(DeltaOutcome::Applied));
    assert_eq!(view.apply_delta(&delta(4, vec![lost(0), lost(77)])), Ok(DeltaOutcome::Applied));
    assert_eq!(view.block_visits(), 0);
    assert_eq!(state(&view), once);
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::ConflictingHello));

    // Twice in the delta that loses it is once, too.
    let mut twice = subscribed(1, vec![info(1, 2), active(2, 3)]);
    apply(&mut twice, vec![lost(CONFLICTING), lost(INVALID)]);
    assert_eq!(state(&twice), once);
}

#[test]
fn the_first_op_walks_the_block_table_once() {
    let mut view = subscribed(1, (1..=40).map(|n| info(n, 1)).collect());
    view.reset_block_visits();
    assert_eq!(view.apply_delta(&delta(2, vec![lost(CONFLICTING)])), Ok(DeltaOutcome::Applied));
    assert_eq!(view.block_visits(), 40, "one pass, and no more");
    // Nothing of it is left for a frame to do: a frame looks at the blocks it shows.
    view.reset_block_visits();
    let shown = view.frame(T0, 0).visible.len() as u64;
    assert!(shown >= 1 && view.block_visits() <= 2 * shown, "{} visits", view.block_visits());
}

#[test]
fn the_op_takes_effect_at_its_place_among_the_ops_of_its_delta() {
    let mut view = subscribed(1, vec![info(1, 2), info(2, 2)]);
    let ops = vec![
        // Before the op: taken as sent, then withdrawn with the rest.
        opened(info(3, 1), Some(2)),
        changed(at_revision(2, info(1, 2))),
        lost(INVALID),
        // After it: claims that are clamped.
        opened(info(4, 1), Some(3)),
        changed(at_revision(2, info(2, 3))),
        scroll_top(3),
    ];
    assert_eq!(epoch_step(&mut view, ops), 1);

    // Every op was applied, in order.
    assert_eq!(order(&view), vec![bid(1), bid(2), bid(3), bid(4)]);
    assert_eq!(view.block(bid(1)).unwrap().revision, 2);
    let second = view.block(bid(2)).unwrap();
    assert_eq!((second.revision, second.row_count), (2, 3));
    assert_eq!(view.frame(T0, 0).visible.first().map(|shown| shown.block.id), Some(bid(3)));
    // And no block is verified, whichever side of the op it came on.
    assert_eq!(label_string(&view), "UUUU");
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::InvalidHello));
    let stats = view.stats();
    assert_eq!(stats.trust_clamped, 2, "the two claims after the op");
    assert_eq!((stats.unknown_ops, stats.rejected_messages), (0, 0));
}

#[test]
fn a_delta_refused_after_the_op_applies_nothing_of_it() {
    let mut view = subscribed(4, vec![info(1, 5), info(2, 5)]);
    let bad = op(Wire::BlockRemoved(vec![1, 2, 3]));
    let ops = vec![lost(CONFLICTING), opened(info(3, 1), Some(2)), bad];
    let refused = view.apply_delta(&delta(5, ops));
    assert!(matches!(refused, Err(ViewError::BadId { field: "block_removed", .. })), "{refused:?}");

    // Nothing of the delta was applied: the op is as if it had never been sent.
    assert_eq!(label_string(&view), "VV");
    assert_eq!(view.verification_lost(), None);
    assert_eq!((view.trust_epoch(), view.last_seq(), view.stats().trust_clamped), (0, 4, 0));
    view.validate().unwrap();

    // So the snapshot the view now asks for is taken as sent.
    assert!(subscribe_of(&mut view).force_snapshot);
    view.apply_subscribe(&snapshot(4, vec![info(1, 5), info(2, 5)])).unwrap();
    assert_eq!((label_string(&view), view.trust_epoch()), ("VV".to_owned(), 0));
    // And the op in a delta the view can read is applied.
    apply(&mut view, vec![lost(CONFLICTING), opened(info(3, 1), Some(2))]);
    assert_eq!((label_string(&view), view.trust_epoch()), ("UUU".to_owned(), 1));
}

// ---- sticky-unverified (test 3) -----------------------------------------------------------

#[test]
fn later_claims_on_the_same_connection_are_stored_unverified_and_counted() {
    let mut view = subscribed(1, vec![info(1, 2), active(2, 2), unverified(info(3, 1))]);
    apply(&mut view, vec![lost(CONFLICTING)]);
    let epoch = view.trust_epoch();
    let clamped = |view: &DocumentView| view.stats().trust_clamped;
    assert_eq!(clamped(&view), 0);

    // A block opened as verified.
    apply(&mut view, vec![opened(info(4, 1), Some(3))]);
    assert_eq!((label_string(&view), clamped(&view)), ("UUUU".to_owned(), 1));
    // A block changed to verified: with a new revision, and at the revision it has.
    apply(&mut view, vec![changed(at_revision(2, info(1, 2)))]);
    assert_eq!((label_string(&view), clamped(&view)), ("UUUU".to_owned(), 2));
    apply(&mut view, vec![changed(at_revision(2, info(1, 2)))]);
    assert_eq!((label_string(&view), clamped(&view)), ("UUUU".to_owned(), 3));
    // The rest of such a message is applied as ever.
    assert_eq!(view.block(bid(1)).unwrap().revision, 2);
    // Claims that are not stored are not counted here: an outdated one, one for no block.
    apply(&mut view, vec![changed(info(1, 2)), changed(info(9, 1))]);
    assert_eq!(clamped(&view), 3);
    assert_eq!((view.stats().stale_ops, view.stats().unknown_block_ops), (1, 1));
    // Nor is a block that claims nothing.
    apply(&mut view, vec![opened(unverified(info(5, 1)), Some(4))]);
    assert_eq!((label_string(&view), clamped(&view)), ("UUUUU".to_owned(), 3));
    // No claim moved the trust epoch: every label on record is what it was.
    assert_eq!(view.trust_epoch(), epoch);

    // A snapshot on the same connection, in pages: every claim in it is clamped.
    view.apply_subscribe(&page(20, 0, 3, vec![info(1, 2), info(6, 1)], true)).unwrap();
    view.apply_subscribe(&page(20, 1, 3, vec![unverified(info(7, 1))], false)).unwrap();
    assert_eq!(order(&view), vec![bid(1), bid(6), bid(7)]);
    assert_eq!((label_string(&view), clamped(&view)), ("UUU".to_owned(), 5));

    // So is the snapshot the view asks for itself after it refused a message.
    assert!(view.apply_delta(&delta(21, vec![op(Wire::BlockRemoved(vec![1]))])).is_err());
    assert!(subscribe_of(&mut view).force_snapshot);
    view.apply_subscribe(&snapshot(21, vec![info(1, 2), info(8, 1)])).unwrap();
    assert_eq!((label_string(&view), clamped(&view)), ("UU".to_owned(), 7));

    // All along the document said why.
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::ConflictingHello));
    view.validate().unwrap();
}

#[test]
fn a_snapshot_under_way_when_verification_is_lost_is_clamped() {
    let mut view = subscribed(3, vec![info(1, 2)]);
    view.apply_subscribe(&page(9, 0, 2, vec![info(1, 2)], true)).unwrap();
    apply(&mut view, vec![lost(CONFLICTING)]);
    assert_eq!(label_string(&view), "U");
    view.apply_subscribe(&page(9, 1, 2, vec![info(2, 1)], false)).unwrap();
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("UU".to_owned(), 2));
    view.validate().unwrap();
}

#[test]
fn a_replay_after_a_reconnect_keeps_the_document_unverified() {
    let mut view = lost_view();
    view.connection_reset();
    // The reset by itself changes no label and forgets nothing about the loss.
    assert_eq!(label_string(&view), "U");
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::ConflictingHello));

    let request = subscribe_of(&mut view);
    assert_eq!((request.last_seq, request.force_snapshot), (2, false));
    view.apply_subscribe(&replay(2)).unwrap();
    // The op lies before `last_seq` and is not sent again: the view still knows.
    apply(&mut view, vec![opened(info(2, 1), Some(1)), changed(info(1, 2))]);
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("UU".to_owned(), 2));
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::ConflictingHello));
}

#[test]
fn the_first_snapshot_after_a_reconnect_is_taken_as_sent() {
    let mut view = subscribed(1, vec![info(1, 2), info(2, 2), unverified(info(3, 2))]);
    apply(&mut view, vec![lost(CONFLICTING)]);
    assert_eq!((label_string(&view), view.trust_epoch()), ("UUU".to_owned(), 1));

    view.connection_reset();
    subscribe_of(&mut view);
    let blocks = vec![info(1, 2), unverified(info(2, 2)), info(3, 2), info(4, 1)];
    view.apply_subscribe(&snapshot(7, blocks)).unwrap();
    assert_eq!(label_string(&view), "VUVV");
    assert_eq!(view.verification_lost(), None);
    assert_eq!(view.stats().trust_clamped, 0);
    assert_eq!(view.trust_epoch(), 2, "the loss is over, two blocks are verified: one step");

    // The new conversation's later messages are taken as sent, too.
    apply(&mut view, vec![opened(info(5, 1), Some(4)), changed(at_revision(2, info(2, 2)))]);
    assert_eq!((label_string(&view), view.trust_epoch()), ("VVVVV".to_owned(), 3));
    view.apply_subscribe(&snapshot(9, vec![info(1, 2), info(6, 1)])).unwrap();
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("VV".to_owned(), 0));
    // Until it loses verification itself.
    apply(&mut view, vec![lost(INVALID)]);
    assert_eq!(label_string(&view), "UU");
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::InvalidHello));
}

/// What the daemon answers first after a reset decides. A replay: the conversation goes on
/// with the labels the view has, and with their loss, to its end.
#[test]
fn a_replay_as_the_first_answer_binds_the_whole_conversation() {
    let mut view = lost_view();
    view.connection_reset();
    subscribe_of(&mut view);
    view.apply_subscribe(&replay(2)).unwrap();
    apply(&mut view, vec![opened(info(2, 1), Some(1))]);
    assert_eq!(label_string(&view), "UU");

    // A gap, and this time the daemon answers with a snapshot. It is a snapshot of the
    // conversation that took the loss over, not the first word of a new one: clamped.
    let gap = view.apply_delta(&delta(9, vec![]));
    assert_eq!(gap, Ok(DeltaOutcome::Gap { expected: 4, got: 9 }));
    subscribe_of(&mut view);
    view.apply_subscribe(&snapshot(9, vec![info(1, 2), info(2, 1)])).unwrap();
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("UU".to_owned(), 3));
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::ConflictingHello));

    // So is the snapshot the view asks for after it refused a message, however much later.
    assert!(view.apply_delta(&delta(10, vec![op(Wire::BlockRemoved(vec![1]))])).is_err());
    assert!(subscribe_of(&mut view).force_snapshot);
    view.apply_subscribe(&snapshot(10, vec![info(1, 2)])).unwrap();
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("U".to_owned(), 4));

    // Only another reset that is answered with a snapshot ends it.
    view.connection_reset();
    subscribe_of(&mut view);
    view.apply_subscribe(&snapshot(11, vec![info(1, 2)])).unwrap();
    assert_eq!((label_string(&view), view.verification_lost()), ("V".to_owned(), None));
}

/// The other order. A snapshot first: the conversation's labels are the daemon's, and a
/// replay later in it has nothing to keep.
#[test]
fn a_snapshot_as_the_first_answer_frees_the_whole_conversation() {
    let mut view = lost_view();
    view.connection_reset();
    subscribe_of(&mut view);
    view.apply_subscribe(&snapshot(5, vec![info(1, 2)])).unwrap();
    assert_eq!((label_string(&view), view.verification_lost()), ("V".to_owned(), None));

    let gap = view.apply_delta(&delta(9, vec![]));
    assert_eq!(gap, Ok(DeltaOutcome::Gap { expected: 6, got: 9 }));
    subscribe_of(&mut view);
    view.apply_subscribe(&replay(5)).unwrap();
    apply(&mut view, vec![opened(info(2, 1), Some(1))]);
    view.apply_subscribe(&snapshot(8, vec![info(1, 2), info(3, 1)])).unwrap();
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("VV".to_owned(), 0));
    assert_eq!(view.verification_lost(), None);
}

#[test]
fn a_replay_that_is_ignored_or_refused_binds_the_conversation_too() {
    // Ignored: the view had refused a message and waits for the snapshot it asked for.
    let mut view = lost_view();
    assert!(view.apply_delta(&delta(3, vec![op(Wire::BlockRemoved(vec![1]))])).is_err());
    view.connection_reset();
    assert!(subscribe_of(&mut view).force_snapshot);
    view.apply_subscribe(&replay(2)).unwrap();
    assert_eq!(view.sync_state(), SyncState::AwaitingSnapshot { ignored_replays: 1 });
    view.apply_subscribe(&snapshot(3, vec![info(1, 2)])).unwrap();
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("U".to_owned(), 1));

    // Refused: it resumes after what the view has.
    let mut view = lost_view();
    view.connection_reset();
    subscribe_of(&mut view);
    assert!(matches!(view.apply_subscribe(&replay(7)), Err(ViewError::ResumeAhead { .. })));
    assert!(subscribe_of(&mut view).force_snapshot);
    view.apply_subscribe(&snapshot(7, vec![info(1, 2)])).unwrap();
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("U".to_owned(), 1));
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::ConflictingHello));
}

#[test]
fn the_op_before_any_answer_after_a_reconnect_binds_the_new_connection() {
    let mut view = lost_view();
    view.connection_reset();
    // The stream goes on before the subscribe response, and the new conversation says it
    // itself (with another reason; the first one stands).
    apply(&mut view, vec![lost(INVALID)]);
    subscribe_of(&mut view);
    view.apply_subscribe(&snapshot(5, vec![info(1, 2)])).unwrap();
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("U".to_owned(), 1));
    assert_eq!(view.verification_lost(), Some(VerificationLostReason::ConflictingHello));

    // Only another reset opens the way for a snapshot again.
    view.connection_reset();
    subscribe_of(&mut view);
    view.apply_subscribe(&snapshot(6, vec![info(1, 2)])).unwrap();
    assert_eq!((label_string(&view), view.verification_lost()), ("V".to_owned(), None));
}

#[test]
fn a_reset_before_the_loss_does_not_count() {
    let mut view = view();
    view.connection_reset();
    subscribe_of(&mut view);
    view.apply_subscribe(&snapshot(1, vec![info(1, 2)])).unwrap();
    apply(&mut view, vec![lost(CONFLICTING)]);
    // Same connection as the op: clamped.
    view.apply_subscribe(&snapshot(3, vec![info(1, 2)])).unwrap();
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("U".to_owned(), 1));
}

// ---- the reason (test 4) ------------------------------------------------------------------

#[test]
fn the_reason_is_exposed_and_an_unknown_one_is_unspecified() {
    use VerificationLostReason::{ConflictingHello, InvalidHello, Unspecified};
    let cases = [
        (pb::VerificationLostReason::Unspecified as i32, Unspecified),
        (CONFLICTING, ConflictingHello),
        (INVALID, InvalidHello),
        // Values a newer daemon might send, and nonsense.
        (3, Unspecified),
        (-1, Unspecified),
        (i32::MAX, Unspecified),
        (i32::MIN, Unspecified),
    ];
    for (wire, expected) in cases {
        let mut view = subscribed(1, vec![info(1, 2)]);
        assert_eq!(view.verification_lost(), None);
        assert_eq!(view.apply_delta(&delta(2, vec![lost(wire)])), Ok(DeltaOutcome::Applied));
        // Whatever the reason says, the labels are withdrawn and nothing is refused.
        assert_eq!(view.verification_lost(), Some(expected), "wire value {wire}");
        assert_eq!(label_string(&view), "U");
        let stats = view.stats();
        assert_eq!((stats.unknown_ops, stats.rejected_messages), (0, 0));
        assert_eq!(view.sync_state(), SyncState::Live);
    }
}

// ---- the trust epoch (test 7) -------------------------------------------------------------

#[test]
fn the_trust_epoch_moves_when_a_label_changes_a_block_leaves_or_verification_is_lost() {
    let mut view = view();
    assert_eq!(view.trust_epoch(), 0);
    let first = vec![info(1, 2), info(2, 2), unverified(info(3, 2))];
    view.apply_subscribe(&snapshot(1, first)).unwrap();
    assert_eq!(view.trust_epoch(), 0, "the view held nothing before its first snapshot");

    // Messages after which every block is still there with the label it had.
    assert_eq!(epoch_step(&mut view, vec![opened(info(4, 1), Some(3))]), 0);
    assert_eq!(epoch_step(&mut view, vec![changed(at_revision(2, info(1, 3)))]), 0);
    assert_eq!(epoch_step(&mut view, vec![rows_op(2, 2, 0, rows_of(2, 0..1), 2)]), 0);
    assert_eq!(epoch_step(&mut view, vec![pb::DocumentOp { op: None }, scroll_top(1)]), 0);
    assert_eq!(label_string(&view), "VVUV");

    // A label changes: at the revision the block has, and with a new one.
    let relabel = changed(unverified(at_revision(2, info(1, 3))));
    assert_eq!(epoch_step(&mut view, vec![relabel]), 1);
    assert_eq!(epoch_step(&mut view, vec![changed(at_revision(3, info(1, 3)))]), 1);
    assert_eq!(label_string(&view), "VVUV");
    // One step for a message, however many labels it changes.
    let both = vec![
        changed(unverified(at_revision(3, info(1, 3)))),
        changed(unverified(at_revision(2, info(2, 2)))),
    ];
    assert_eq!(epoch_step(&mut view, both), 1);
    assert_eq!(label_string(&view), "UUUV");
    // There and back within one delta is no change.
    let there_and_back =
        vec![changed(at_revision(3, info(1, 3))), changed(unverified(at_revision(3, info(1, 3))))];
    assert_eq!(epoch_step(&mut view, there_and_back), 0);

    // A block leaves: what was kept for it must not outlive it.
    assert_eq!(epoch_step(&mut view, vec![removed(4)]), 1);
    assert_eq!(epoch_step(&mut view, vec![changed(info(3, 2)), removed(3)]), 1);
    assert_eq!(label_string(&view), "UU");
    // Removed and opened again within one delta, the block never left: a step only when it
    // comes back with another label.
    let same = vec![removed(2), opened(unverified(info(2, 2)), Some(1))];
    assert_eq!(epoch_step(&mut view, same), 0);
    assert_eq!(epoch_step(&mut view, vec![removed(2), opened(info(2, 2), Some(1))]), 1);
    assert_eq!(label_string(&view), "UV");
    // A block the delta itself opened had no label before, whatever the delta does with it.
    let opened_and_changed = vec![opened(info(5, 1), Some(2)), changed(unverified(info(5, 1)))];
    assert_eq!(epoch_step(&mut view, opened_and_changed), 0);
    assert_eq!(epoch_step(&mut view, vec![opened(info(6, 1), Some(5)), removed(6)]), 0);
    assert_eq!(label_string(&view), "UVU");

    // Losing verification: one step; none when said again; none for claims that are clamped.
    assert_eq!(epoch_step(&mut view, vec![lost(CONFLICTING)]), 1);
    assert_eq!(epoch_step(&mut view, vec![lost(CONFLICTING)]), 0);
    let claims = vec![opened(info(6, 1), Some(5)), changed(at_revision(4, info(1, 3)))];
    assert_eq!(epoch_step(&mut view, claims), 0);
    assert_eq!((label_string(&view), view.stats().trust_clamped), ("UUUU".to_owned(), 2));

    // Snapshots. The same blocks with their claims clamped: nothing on record changed.
    let epoch = view.trust_epoch();
    let same = vec![info(1, 3), info(2, 2), info(5, 1), info(6, 1)];
    view.apply_subscribe(&snapshot(40, same)).unwrap();
    assert_eq!(view.trust_epoch(), epoch);
    // Blocks left.
    view.apply_subscribe(&snapshot(41, vec![info(1, 3), info(2, 2), info(7, 1)])).unwrap();
    assert_eq!(view.trust_epoch(), epoch + 1);
    view.connection_reset();
    assert_eq!(view.trust_epoch(), epoch + 1, "a reset changes nothing");
    // The first answer after a reset: the loss is over and labels are as sent. One step.
    let kept = vec![info(1, 3), unverified(info(2, 2)), info(8, 1)];
    view.apply_subscribe(&snapshot(42, kept.clone())).unwrap();
    assert_eq!((label_string(&view), view.trust_epoch()), ("VUV".to_owned(), epoch + 2));
    view.apply_subscribe(&snapshot(43, kept.clone())).unwrap();
    assert_eq!(view.trust_epoch(), epoch + 2, "the same blocks with the same labels");
    let more: Vec<pb::BlockInfo> = kept.into_iter().chain([info(9, 1)]).collect();
    view.apply_subscribe(&snapshot(44, more.clone())).unwrap();
    assert_eq!(view.trust_epoch(), epoch + 2, "a new block only");
    let relabelled: Vec<pb::BlockInfo> = more.into_iter().map(unverified).collect();
    view.apply_subscribe(&snapshot(45, relabelled)).unwrap();
    assert_eq!((label_string(&view), view.trust_epoch()), ("UUUU".to_owned(), epoch + 3));
    view.validate().unwrap();
}

#[test]
fn the_trust_epoch_moves_whenever_verification_is_lost_and_once_for_its_delta() {
    // Nothing was verified: every label stays, but what the document says of itself changed.
    let mut plain = subscribed(1, vec![unverified(info(1, 2))]);
    assert_eq!(epoch_step(&mut plain, vec![lost(CONFLICTING)]), 1);
    assert!(plain.verification_lost().is_some());

    // Whatever else the delta does, it is one step.
    let mut fresh = subscribed(1, vec![unverified(info(1, 2))]);
    assert_eq!(epoch_step(&mut fresh, vec![opened(info(2, 1), Some(1)), lost(CONFLICTING)]), 1);
    assert_eq!((label_string(&fresh), fresh.stats().trust_clamped), ("UU".to_owned(), 0));
    let mut gone = subscribed(1, vec![info(1, 2), unverified(info(2, 2))]);
    assert_eq!(epoch_step(&mut gone, vec![lost(CONFLICTING), removed(1)]), 1);
    assert_eq!(label_string(&gone), "U");
    let mut mixed = subscribed(1, vec![unverified(info(1, 2)), info(2, 2)]);
    assert_eq!(epoch_step(&mut mixed, vec![changed(info(1, 2)), lost(CONFLICTING)]), 1);
    assert_eq!(label_string(&mixed), "UU");
}

/// A block id that leaves and comes back between two frames, at the same revision and with
/// another label (review of WP M1-19). A UI that keeps a block's header by
/// `(block, revision, trust_epoch)` must not find the old one.
#[test]
fn a_block_that_leaves_and_returns_relabelled_is_of_another_epoch() {
    const X: u64 = 7;
    let key = |view: &DocumentView| {
        let block = view.block(bid(X)).expect("block X");
        (block.id, block.revision, view.trust_epoch())
    };

    // The last verified block leaves, verification is lost with nothing verified on record,
    // and the block returns: clamped, at its revision.
    let mut view = subscribed(1, vec![unverified(info(1, 2)), info(X, 2)]);
    assert_eq!(view.block(bid(X)).unwrap().trust, Trust::Verified);
    let kept = key(&view);
    apply(&mut view, vec![removed(X)]);
    apply(&mut view, vec![lost(CONFLICTING)]);
    apply(&mut view, vec![opened(info(X, 2), Some(1))]);
    assert_eq!(view.block(bid(X)).unwrap().trust, Trust::Unverified);
    let now = key(&view);
    assert_eq!((now.0, now.1), (kept.0, kept.1), "the same block at the same revision");
    assert_ne!(now.2, kept.2, "what was kept for it as verified is of an older epoch");

    // Each half alone moves the epoch: the block leaving and returning relabelled...
    let mut view = subscribed(1, vec![info(X, 2)]);
    let kept = key(&view);
    apply(&mut view, vec![removed(X)]);
    apply(&mut view, vec![opened(unverified(info(X, 2)), None)]);
    assert_ne!(key(&view).2, kept.2);
    // ...also by way of snapshots...
    let mut view = subscribed(1, vec![info(1, 1), info(X, 2)]);
    let kept = key(&view);
    view.apply_subscribe(&snapshot(2, vec![info(1, 1)])).unwrap();
    view.apply_subscribe(&snapshot(3, vec![info(1, 1), unverified(info(X, 2))])).unwrap();
    assert_ne!(key(&view).2, kept.2);
    // ...and the loss while the block is away.
    let mut view = subscribed(1, vec![info(X, 2)]);
    let kept = key(&view);
    view.apply_subscribe(&snapshot(2, vec![])).unwrap();
    let after_leaving = view.trust_epoch();
    apply(&mut view, vec![lost(CONFLICTING)]);
    assert_ne!(view.trust_epoch(), after_leaving);
    apply(&mut view, vec![opened(info(X, 2), None)]);
    assert_ne!(key(&view).2, kept.2);
}
