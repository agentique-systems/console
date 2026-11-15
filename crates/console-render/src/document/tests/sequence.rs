//! Sequence discipline (brief test 3; spec §6.5 "Reliability"): duplicates, gaps, and
//! convergence after a resubscribe by replay and by snapshot.

use console_domain::BlockKind;

use super::*;

const OUTPUT: &str = "console.terminal_output";

/// A daemon with a history of ten deltas that uses every op.
fn history() -> Daemon {
    let mut daemon = Daemon::default();
    daemon.open(0, 3, OUTPUT, false, true);
    daemon.flush(); // 1
    daemon.open(1, 0, BlockKind::Command.id(), true, true);
    daemon.flush(); // 2
    daemon.open(2, 4, OUTPUT, true, false);
    daemon.flush(); // 3
    daemon.write(2, 1, 2, 0, true);
    daemon.flush(); // 4
    daemon.write(2, 0, 9, 1, true);
    daemon.alt_screen(3, 0, 2);
    daemon.flush(); // 5
    daemon.open(0, 1, "vendor.widget", false, false);
    daemon.finish(3);
    daemon.flush(); // 6
    daemon.reflow(1, 5);
    daemon.alt_screen(0, 0, 0);
    daemon.flush(); // 7
    daemon.remove(2);
    daemon.open(3, 2, OUTPUT, true, true);
    daemon.flush(); // 8
    daemon.write(3, 2, -1, 2, false);
    daemon.scroll_to_top(3);
    daemon.flush(); // 9
    daemon.write(3, 0, 4, 0, true);
    daemon.unknown_op();
    daemon.flush(); // 10
    assert_eq!(daemon.seq, 10);
    daemon
}

/// A view that has applied deltas `1..=upto` of `daemon`, in order.
fn applied(daemon: &Daemon, upto: u64) -> DocumentView {
    let mut view = view();
    view.frame(T0, 0);
    view.apply_subscribe(&replay(0)).unwrap();
    for seq in 1..=upto {
        assert_eq!(view.apply_delta(&daemon.delta(seq)), Ok(DeltaOutcome::Applied));
    }
    view
}

/// Asserts that two views hold the same document: order, metadata, rows, cursors.
fn assert_same(view: &DocumentView, reference: &DocumentView) {
    assert_eq!(view.last_seq(), reference.last_seq());
    assert_eq!(order(view), order(reference));
    for id in order(reference) {
        let block = reference.block(id).unwrap();
        assert_eq!(view.block(id), Some(block));
        for row in 0..block.row_count + 4 {
            if let Some(loaded) = view.row(id, row) {
                // The view may hold fewer rows than the reference, never different ones.
                assert_eq!(Some(loaded), reference.row(id, row), "row {row} of {id}");
            }
        }
    }
}

#[test]
fn the_full_stream_reproduces_the_daemons_document() {
    let daemon = history();
    let view = applied(&daemon, 10);
    assert_matches(&view, &daemon, true);
    assert_eq!(view.stats().unknown_ops, 1);
    assert_eq!(view.alt_screen(), None);
}

#[test]
fn a_duplicate_delta_is_ignored() {
    let daemon = history();
    let mut view = applied(&daemon, 6);
    let reference = applied(&daemon, 6);
    for seq in [6, 1, 4] {
        assert_eq!(view.apply_delta(&daemon.delta(seq)), Ok(DeltaOutcome::Duplicate));
    }
    // Even a malformed one: it is not looked at.
    let junk = delta(3, vec![op(Wire::BlockRemoved(vec![9]))]);
    assert_eq!(view.apply_delta(&junk), Ok(DeltaOutcome::Duplicate));
    assert_same(&view, &reference);
    assert_eq!(view.alt_screen(), reference.alt_screen());
    assert_eq!(view.stats().duplicate_deltas, 4);
    assert!(view.is_live());
    assert_eq!(view.apply_delta(&daemon.delta(7)), Ok(DeltaOutcome::Applied));
}

#[test]
fn a_gap_is_detected_and_nothing_of_the_delta_is_applied() {
    let daemon = history();
    let mut view = applied(&daemon, 3);
    let reference = applied(&daemon, 3);
    assert_eq!(view.apply_delta(&daemon.delta(5)), Ok(DeltaOutcome::Gap { expected: 4, got: 5 }));
    assert_eq!(view.apply_delta(&daemon.delta(8)), Ok(DeltaOutcome::Gap { expected: 4, got: 8 }));
    assert_same(&view, &reference);
    assert_eq!(view.alt_screen(), None, "delta 5 would have entered the alt screen");
    assert_eq!(view.stats().gaps, 2);
    assert!(!view.is_live());

    // One subscribe request, carrying the last applied sequence number.
    let request = subscribe_of(&mut view);
    assert_eq!(request.last_seq, 3);
    assert_eq!(request, view.subscribe_request());
    // Deltas that still arrive before the response do not ask again.
    assert_eq!(view.apply_delta(&daemon.delta(9)), Ok(DeltaOutcome::Gap { expected: 4, got: 9 }));
    assert!(view.frame(T0, 0).requests.is_empty());
}

#[test]
fn a_replay_after_a_gap_converges_to_the_full_stream() {
    let mut daemon = history();
    for lost in 1..=9u64 {
        let mut view = applied(&daemon, lost - 1);
        // Delta `lost` never arrives; the one after it reveals the gap.
        let outcome = view.apply_delta(&daemon.delta(lost + 1));
        assert_eq!(outcome, Ok(DeltaOutcome::Gap { expected: lost, got: lost + 1 }));
        let request = subscribe_of(&mut view);
        // The view says which width its counts are for: its own when it holds a closed
        // block, none when it holds none. Only then does the daemon announce the closed
        // blocks again after the replay, in one more delta (contract C-1.4).
        let closed = order(&view).iter().any(|id| view.block(*id).unwrap().lifecycle.is_closed());
        assert_eq!(request.layout_cols, if closed { COLS } else { 0 });
        let (seq_before, announced_before) = (daemon.seq, daemon.announcements);
        let (responses, resume) = daemon.subscribe(&request, 2);
        assert_eq!((responses.len(), responses[0].snapshot, resume), (1, false, lost - 1));
        assert_eq!(daemon.announcements - announced_before, u32::from(!closed));
        assert_eq!(daemon.seq - seq_before, u64::from(!closed));
        view.apply_subscribe(&responses[0]).unwrap();
        assert!(view.is_live());
        for seq in resume + 1..=daemon.seq {
            assert_eq!(view.apply_delta(&daemon.delta(seq)), Ok(DeltaOutcome::Applied));
        }
        let full = applied(&daemon, daemon.seq);
        assert_same(&view, &full);
        assert_matches(&view, &daemon, true);
        assert_eq!(view.alt_screen(), full.alt_screen());
    }
}

#[test]
fn a_snapshot_after_a_gap_converges_to_the_full_stream() {
    let mut daemon = history();
    let full = applied(&daemon, 10);
    daemon.floor = 8; // the log no longer reaches back
    for lost in 1..=8u64 {
        let mut view = applied(&daemon, lost - 1);
        assert!(matches!(view.apply_delta(&daemon.delta(lost + 1)), Ok(DeltaOutcome::Gap { .. })));
        let request = subscribe_of(&mut view);
        let (pages, resume) = daemon.subscribe(&request, 2);
        assert!(pages.len() > 1 && pages.iter().all(|page| page.snapshot));
        for page in &pages {
            assert_eq!(view.last_seq(), lost - 1, "the old document stays until the last page");
            view.apply_subscribe(page).unwrap();
        }
        assert_eq!((view.last_seq(), resume), (10, 10));
        assert_same(&view, &full);
        assert_matches(&view, &daemon, true);

        // Frames of the old stream that are still in the pipe are duplicates now.
        assert_eq!(view.apply_delta(&daemon.delta(10)), Ok(DeltaOutcome::Duplicate));
        assert_matches(&view, &daemon, true);
    }
}

#[test]
fn a_snapshot_then_the_live_stream_stays_in_step() {
    let mut daemon = history();
    daemon.floor = 10;
    let mut view = view();
    let request = subscribe_of(&mut view);
    for page in daemon.subscribe(&request, 3).0 {
        view.apply_subscribe(&page).unwrap();
    }
    assert_matches(&view, &daemon, true);
    daemon.write(3, 1, 2, 1, true);
    daemon.open(0, 2, OUTPUT, false, true);
    daemon.flush();
    assert_eq!(view.apply_delta(&daemon.delta(11)), Ok(DeltaOutcome::Applied));
    assert_matches(&view, &daemon, true);
}

#[test]
fn a_replay_that_starts_earlier_is_harmless_and_one_that_starts_later_is_refused() {
    let daemon = history();
    let mut view = applied(&daemon, 6);
    // The daemon resumes from 4: deltas 5 and 6 come again and are duplicates.
    view.connection_reset();
    assert_eq!(subscribe_of(&mut view).last_seq, 6);
    view.apply_subscribe(&replay(4)).unwrap();
    assert_eq!(view.apply_delta(&daemon.delta(5)), Ok(DeltaOutcome::Duplicate));
    assert_eq!(view.apply_delta(&daemon.delta(6)), Ok(DeltaOutcome::Duplicate));
    assert_eq!(view.apply_delta(&daemon.delta(7)), Ok(DeltaOutcome::Applied));
    assert_same(&view, &applied(&daemon, 7));

    // Resuming after what the view has would skip deltas for good.
    let error = view.apply_subscribe(&replay(9));
    assert_eq!(error, Err(ViewError::ResumeAhead { asked: 7, got: 9 }));
    assert_eq!(view.sync_state(), SyncState::AwaitingSnapshot { ignored_replays: 0 });
    assert!(subscribe_of(&mut view).force_snapshot, "the view asks for a snapshot instead");
    assert_same(&view, &applied(&daemon, 7));
}

#[test]
fn a_reconnect_forgets_a_half_received_snapshot_and_fetches_in_flight() {
    let mut view = subscribed(2, vec![info(1, 30)]);
    assert_eq!(fetches(&view.frame(T0, 0).requests).len(), 2);
    assert_eq!(view.inflight_fetches(), 2);
    let page = page(9, 0, 2, vec![info(5, 1)], true);
    view.apply_subscribe(&page).unwrap();

    view.connection_reset();
    assert_eq!(view.inflight_fetches(), 0);
    assert_eq!(subscribe_of(&mut view).last_seq, 2);
    // The new connection's snapshot starts from nothing: block 5 is not in it.
    view.apply_subscribe(&snapshot(11, vec![info(1, 30), info(2, 1)])).unwrap();
    assert_eq!(order(&view), vec![bid(1), bid(2)]);
    assert_eq!(view.last_seq(), 11);
    // The rows are asked for again on the new connection.
    assert!(!fetches(&view.frame(T0, 0).requests).is_empty());
}
