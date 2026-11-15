//! What one subscriber's own work costs the others (spec §6.4 "one noisy session cannot
//! starve the rest", applied to subscribers; WP M1-18 review). A sequence number assigned
//! for one subscriber's re-layout or late rows is an empty delta for every other subscriber
//! and a record in the delta log: at most one per `private_work_interval`.

use std::time::Duration;

use console_domain::{BlockKind, Timestamp};
use console_protocol::pb;
use console_protocol::pb::document_op::Op;

use super::{PublisherLimits, Stage, SubscriberId, deltas_for, ops};

const QUIET: SubscriberId = SubscriberId(1);
const NOISY: SubscriberId = SubscriberId(2);
const BLOCKS: usize = 3_000;

/// A document of closed blocks whose row count depends on the width, and two subscribers that
/// have their snapshots.
fn stage(limits: PublisherLimits) -> Stage {
    let mut stage = Stage::new(40, 8, limits);
    for n in 0..BLOCKS {
        let line = "wrapping ".repeat(10 + n % 5);
        stage.source.seed(BlockKind::GenericOutput, &[&line], true);
    }
    stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    for id in [QUIET, NOISY] {
        let request = stage.subscribe_request(0, 40, 4);
        stage
            .publisher
            .subscribe(&mut stage.source, id, 1, &request, stage.now, &mut stage.out)
            .unwrap();
    }
    run_until_idle(&mut stage);
    stage
}

/// Ticks at every deadline until none is left; the transport drains at once. Returns the
/// deltas sent to each of the two subscribers.
fn run_until_idle(stage: &mut Stage) -> (Vec<pb::DocumentDelta>, Vec<pb::DocumentDelta>) {
    let (mut quiet, mut noisy) = (Vec::new(), Vec::new());
    for round in 0.. {
        assert!(round < 100_000, "the publisher never comes to rest");
        quiet.extend(deltas_for(&stage.out, QUIET).into_iter().cloned());
        noisy.extend(deltas_for(&stage.out, NOISY).into_iter().cloned());
        stage.out.clear();
        for id in [QUIET, NOISY] {
            stage.publisher.set_backlog(id, 0);
        }
        let Some(due) = stage.publisher.next_deadline() else { break };
        stage.now = Timestamp(stage.now.0.max(due.0));
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    }
    (quiet, noisy)
}

fn set_cols(stage: &mut Stage, id: SubscriberId, cols: u32) {
    let request = pb::DocumentSetWindowRequest {
        document_id: stage.document().to_bytes().to_vec(),
        window: Some(pb::ViewportWindow {
            follow_tail: true,
            tail_blocks: 4,
            ..Default::default()
        }),
        cols,
    };
    stage
        .publisher
        .set_window(&mut stage.source, id, 2, &request, stage.now, &mut stage.out)
        .unwrap();
}

#[test]
fn a_relayout_takes_as_few_sequence_numbers_as_its_announcements_need() {
    let limits = PublisherLimits::default();
    let mut stage = stage(limits);
    let before = (stage.publisher.stats(), stage.publisher.seq(), stage.now);

    // Every closed block has another row count at 25 columns.
    set_cols(&mut stage, NOISY, 25);
    let (quiet, noisy) = run_until_idle(&mut stage);
    let stats = stage.publisher.stats();
    assert_eq!(stats.relayouts, before.0.relayouts + 1);

    // 3,000 announcements, 512 to a delta: six sequence numbers, each full but the last.
    let announced: Vec<usize> = noisy
        .iter()
        .map(|delta| ops(delta).iter().filter(|op| matches!(op, Op::BlockChanged(_))).count())
        .collect();
    assert_eq!(announced, [512, 512, 512, 512, 512, 440]);
    assert_eq!(stats.idle_seqs - before.0.idle_seqs, 6);
    assert_eq!(stage.publisher.seq() - before.1, 6);
    // The other subscriber gets those six numbers and nothing with them.
    assert_eq!(quiet.len(), 6);
    assert!(quiet.iter().all(|delta| delta.ops.is_empty()));
    // They are spread out: the debounce, then one per interval.
    let elapsed = stage.now.0 - before.2.0;
    let (debounce, interval) = (limits.width_change_debounce, limits.private_work_interval);
    assert_eq!(u128::from(elapsed), debounce.as_millis() + 5 * interval.as_millis());

    // A width whose row counts are the same costs nobody anything: 1,000 columns and 999.
    set_cols(&mut stage, NOISY, 1_000);
    run_until_idle(&mut stage);
    let before = stage.publisher.seq();
    set_cols(&mut stage, NOISY, 999);
    let (quiet, noisy) = run_until_idle(&mut stage);
    assert_eq!((quiet.len(), noisy.len(), stage.publisher.seq()), (0, 0, before));
}

#[test]
fn a_misbehaving_subscriber_costs_the_others_one_empty_delta_per_interval_at_most() {
    let limits = PublisherLimits {
        // The worst case: every new width takes effect at once.
        width_change_debounce: Duration::ZERO,
        private_work_interval: Duration::from_millis(20),
        ..PublisherLimits::default()
    };
    let mut stage = stage(limits);
    let start = (stage.publisher.stats(), stage.publisher.seq(), stage.now.0);
    let log_before = stage.publisher.memory().log_entries;

    // Two seconds, a call every millisecond: a new width every 3 ms, and every 50 ms a new
    // subscription that resumes with row counts for another width.
    let (mut quiet, mut noisy) = (Vec::new(), Vec::new());
    for ms in 1..=2_000u64 {
        stage.now = Timestamp(start.2 + ms);
        let cols = 20 + (ms % 41) as u32;
        if ms % 50 == 0 {
            let request = pb::DocumentSubscribeRequest {
                layout_cols: cols + 1,
                ..stage.subscribe_request(stage.publisher.seq(), cols, 4)
            };
            stage
                .publisher
                .subscribe(&mut stage.source, NOISY, 1, &request, stage.now, &mut stage.out)
                .unwrap();
        } else if ms % 3 == 0 {
            set_cols(&mut stage, NOISY, cols);
        }
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        quiet.extend(deltas_for(&stage.out, QUIET).into_iter().cloned());
        noisy.extend(deltas_for(&stage.out, NOISY).into_iter().cloned());
        stage.out.clear();
        for id in [QUIET, NOISY] {
            stage.publisher.set_backlog(id, 0);
        }
    }

    let stats = stage.publisher.stats();
    let numbers = stage.publisher.seq() - start.1;
    // One sequence number per 20 ms at most, whatever the subscriber does: 100 in 2 s.
    assert!(numbers <= 2_000 / 20, "{numbers} sequence numbers in two seconds");
    assert_eq!(stats.idle_seqs - start.0.idle_seqs, numbers);
    // It does get served: the bound is a pace, not a refusal.
    assert!(numbers >= 50, "{numbers}");
    assert!(stats.relayouts - start.0.relayouts > 500);
    // The other subscriber: those numbers, each an empty delta, and nothing else.
    assert_eq!(quiet.len() as u64, numbers);
    assert!(quiet.iter().all(|delta| delta.ops.is_empty()));
    // The delta log: one empty record each, so the others' replay window shrinks by at most
    // 50 sequence numbers per second.
    assert_eq!((stage.publisher.memory().log_entries - log_before) as u64, numbers);
    // No delta announces more than one page of blocks.
    assert!(noisy.iter().all(|delta| delta.ops.len() <= 512), "a delta larger than a page");
}
