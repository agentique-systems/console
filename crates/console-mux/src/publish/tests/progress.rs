//! The follow-up round of WP M1-18: a snapshot that makes progress whatever the document
//! does, removal in time linear in the blocks removed, windows whose ends are gone, and the
//! shapes of the delta that closes a block.

use console_domain::{BlockId, BlockKind, Timestamp};
use console_protocol::pb;

use super::client::Client;
use super::{
    Op, Outbound, PublisherLimits, Rig, Stage, SubscriberId, deltas_for, o, ops, pages_for,
};
use crate::publish::sub::{LAZY_SNAPSHOTS, Phase};

/// Runs the publisher until nothing is due, for subscribers whose connections drain at once.
/// What it sends stays in `stage.out`.
fn run(stage: &mut Stage, subscribers: &[SubscriberId]) {
    for round in 0.. {
        assert!(round < 10_000, "the publisher does not come to rest");
        for id in subscribers {
            stage.publisher.set_backlog(*id, 0);
        }
        let Some(due) = stage.publisher.next_deadline() else { break };
        stage.now = Timestamp(stage.now.0.max(due.0));
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    }
}

fn subscribe(stage: &mut Stage, id: SubscriberId, cols: u32, tail: u32) {
    let request = stage.subscribe_request(0, cols, tail);
    stage
        .publisher
        .subscribe(&mut stage.source, id, 1, &request, stage.now, &mut stage.out)
        .unwrap();
}

fn remove(stage: &mut Stage, blocks: &[BlockId]) {
    stage.source.remove_many(blocks);
    stage.publisher.on_blocks_removed(&mut stage.source, blocks, stage.now, &mut stage.out);
}

// ---- a snapshot makes progress --------------------------------------------------------------

#[test]
fn a_slow_subscriber_finishes_its_snapshot_while_the_document_changes_on_every_tick() {
    const BLOCKS: usize = 10_000;
    const PAGE: usize = 512;
    let limits = PublisherLimits {
        // The log reaches back four numbers, and every tick assigns two.
        delta_log_len: 4,
        snapshot_page_blocks: PAGE as u32,
        // One page fills the subscriber's queue: it is slow until that has drained.
        max_pending_bytes_per_subscriber: 16 * 1024,
        ..PublisherLimits::default()
    };
    let mut stage = Stage::new(40, 8, limits);
    for n in 0..BLOCKS {
        stage.source.seed(BlockKind::GenericOutput, &[&format!("block {n}")], true);
    }
    let active = stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    let mut client = Client::new(1, stage.document(), 40);
    client.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);

    // The guarantee: a subscription's snapshot starts over at most `LAZY_SNAPSHOTS` times
    // for what the document does; the next one is held and is paged to its end, at least
    // one page for every tick in which the subscriber is not slow. This subscriber drains
    // its queue every third tick, and each snapshot is `pages` pages at most; a few more
    // ticks bring it from the snapshot's sequence number to the current one.
    let pages = (BLOCKS + 1).div_ceil(PAGE);
    let bound = 3 * ((LAZY_SNAPSHOTS as usize + 1) * pages + 4);
    let mut ticks = 0;
    let mut peak = 0;
    loop {
        ticks += 1;
        assert!(ticks <= bound, "no snapshot was finished within {bound} ticks");
        // The document changes with every tick: output, and the oldest block is removed.
        stage.source.print(active, &[&format!("tick {ticks}")]);
        stage.publish();
        let oldest = stage.source.ids()[0];
        remove(&mut stage, &[oldest]);
        stage.now = Timestamp(stage.now.0 + 20);
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        client.take(&mut stage.publisher, &mut stage.out);
        peak = peak.max(stage.publisher.memory().largest_subscriber_bytes);
        if ticks % 3 == 0 {
            client.deliver(&mut stage.publisher, usize::MAX);
            if client.view.is_live() && client.view.last_seq() == stage.publisher.seq() {
                break;
            }
        }
    }
    println!("live after {ticks} ticks (bound {bound}); {peak} bytes held at most");
    let stats = stage.publisher.stats();
    // Two snapshots were given up because the log had lost the deltas after them; the third
    // was held, and the deltas the log had lost by its end came from the document.
    assert_eq!((stats.snapshot_restarts, stats.held_snapshots), (u64::from(LAZY_SNAPSHOTS), 1));
    assert!(stats.diffs >= 1, "{stats:?}");
    // What the client saw: three first pages, far below the 32 restarts it accepts.
    assert_eq!(client.snapshots, LAZY_SNAPSHOTS + 1);
    // The memory of a held snapshot: the metadata of the blocks not sent yet, measured as
    // `BlockInfo`s in memory (about 530 bytes for a block without a command), and 16 bytes
    // per block for their ids; nothing once the subscriber is up to date.
    assert!(peak > BLOCKS * 16 && peak < BLOCKS * 600, "{peak} bytes for {BLOCKS} blocks");
    assert!(stage.publisher.memory().largest_subscriber_bytes < 4 * 1024);
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
    assert_eq!(client.snapshots, LAZY_SNAPSHOTS + 1, "no further snapshot");
}

#[test]
fn deltas_the_log_has_lost_are_worked_out_from_the_document_after_a_held_snapshot() {
    let limits = PublisherLimits {
        delta_log_len: 1,
        snapshot_page_blocks: 2,
        max_ops_per_delta: 2,
        ..PublisherLimits::default()
    };
    let mut stage = Stage::new(40, 8, limits);
    // Every snapshot is held, and a call sends one page.
    stage.publisher.lazy_snapshots = 0;
    stage.publisher.pages_per_call = 1;
    let closed: Vec<BlockId> = (0..6)
        .map(|n| stage.source.seed(BlockKind::GenericOutput, &[&format!("block {n}")], true))
        .collect();
    stage.source.verify(closed[1]);
    let first = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(first, &["one"]);
    stage.source.cursor_at(first, 0, 3);
    stage.publish();
    let mut client = Client::new(1, stage.document(), 40);
    client.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    let resume_seq = stage.publisher.seq();

    // While the snapshot is paged, everything that can happen to a document happens, and
    // the log keeps one record.
    remove(&mut stage, &[closed[0]]); // sent already
    remove(&mut stage, &[closed[5]]); // not sent yet
    stage.source.print(first, &["two"]);
    stage.source.close(first);
    stage.publish();
    let second = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(second, &["three", "four"]);
    stage.source.cursor_at(second, 1, 4);
    stage.publish();
    let third = stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    remove(&mut stage, &[third]); // opened and removed in between
    stage.source.lose_verification();
    stage.publish();
    stage.source.enter_alt(&["a full-screen program"]);
    stage.publish();
    let missed = stage.publisher.seq() - resume_seq;
    assert!(missed >= 8, "{missed} sequence numbers");

    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
    let stats = stage.publisher.stats();
    assert_eq!(
        (stats.snapshots, stats.snapshot_restarts, stats.held_snapshots, stats.diffs),
        (1, 0, 1, 1),
        "one snapshot, and the deltas after it from the document"
    );
    assert_eq!(client.snapshots, 1);
    // The snapshot was the document at `resume_seq`, removed blocks and all; every number
    // after it arrived, and the changes were spread over them.
    assert_eq!(client.applied.first().copied(), Some(resume_seq + 1));
    let largest = client.deltas.iter().map(|delta| delta.ops.len()).max().unwrap_or(0);
    assert!(largest <= 4, "a delta of {largest} ops");
    assert_eq!(client.view.block_count(), 6);
    assert!(client.view.block(closed[5]).is_none() && client.view.block(third).is_none());
    // (The full-screen program has the cursor now, and no block does.)
    assert!(client.view.block(second).is_some() && client.view.cursor_block().is_none());
    assert!(client.view.verification_lost().is_some());
    assert!(client.view.alt_screen().is_some());
    // Nothing is held for the subscriber any more.
    assert!(stage.publisher.memory().largest_subscriber_bytes < 4 * 1024);
}

/// One place among the held snapshots, a subscriber that has it and has been sent its
/// first page, and one that waits for it.
fn a_holder_and_a_waiter() -> (Stage, Client, Client) {
    let limits = PublisherLimits {
        max_held_snapshots: 1,
        snapshot_page_blocks: 2,
        ..PublisherLimits::default()
    };
    let mut stage = Stage::new(40, 8, limits);
    stage.publisher.lazy_snapshots = 0;
    stage.publisher.pages_per_call = 1;
    for n in 0..9 {
        stage.source.seed(BlockKind::GenericOutput, &[&format!("block {n}")], true);
    }
    let active = stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    let mut holder = Client::new(1, stage.document(), 40);
    let mut waiter = Client::new(2, stage.document(), 40);
    holder.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    waiter.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    // One copy of the block list at a time: the second subscriber is sent nothing yet.
    assert_eq!((holder.queue.len(), waiter.queue.len()), (1, 0));
    let waiting = |stage: &Stage, id| {
        matches!(stage.publisher.subscriber(id).map(|sub| &sub.phase), Some(Phase::Waiting))
    };
    assert!(waiting(&stage, waiter.id));
    // While the holder's connection does not drain, the wait costs no ticks: nothing is due
    // before the holder's patience runs out, five seconds after it last took a page.
    stage.publisher.set_backlog(holder.id, usize::MAX);
    let patience = Timestamp(stage.now.0 + 5_000);
    assert_eq!(stage.publisher.next_deadline(), Some(patience));
    stage.source.print(active, &["output goes on"]);
    stage.publish();
    stage.now = Timestamp(patience.0 - 1);
    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    waiter.take(&mut stage.publisher, &mut stage.out);
    assert!(waiter.queue.is_empty() && waiting(&stage, waiter.id));
    (stage, holder, waiter)
}

#[test]
fn a_subscriber_waits_for_a_place_among_the_held_snapshots_and_gets_it() {
    let (mut stage, mut holder, mut waiter) = a_holder_and_a_waiter();
    // The holder drains and catches up; the place is free, and the waiter gets its snapshot.
    stage.settle(&mut [&mut holder, &mut waiter]);
    stage.assert_converged(&mut holder);
    stage.assert_converged(&mut waiter);
    let stats = stage.publisher.stats();
    assert_eq!((stats.held_snapshots, stats.snapshot_restarts, stats.places_taken), (2, 0, 0));
    assert_eq!((holder.snapshots, waiter.snapshots), (1, 1));
}

#[test]
fn a_holder_that_takes_nothing_loses_its_place_to_one_that_waits() {
    let (mut stage, mut holder, mut waiter) = a_holder_and_a_waiter();
    // The holder's connection has stopped draining. When its patience has run out, the
    // waiter has its place and its snapshot, and the holder waits in turn.
    holder.stalled = true;
    stage.settle(&mut [&mut waiter]);
    assert_eq!(stage.publisher.stats().places_taken, 1);
    stage.assert_converged(&mut waiter);
    assert_eq!(waiter.snapshots, 1);
    let phase = stage.publisher.subscriber(holder.id).map(|sub| &sub.phase);
    assert!(matches!(phase, Some(Phase::Waiting)));
    assert!(stage.publisher.memory().largest_subscriber_bytes < 4 * 1024, "its copy is gone");
    // It drains again: a new snapshot, from its first page, and it converges too.
    holder.stalled = false;
    stage.settle(&mut [&mut holder, &mut waiter]);
    stage.assert_converged(&mut holder);
    assert_eq!(holder.snapshots, 2);
    assert_eq!(stage.publisher.stats().held_snapshots, 3);
}

#[test]
fn a_width_change_does_not_start_a_snapshot_over() {
    let limits = PublisherLimits {
        snapshot_page_blocks: 2,
        width_change_debounce: std::time::Duration::ZERO,
        ..PublisherLimits::default()
    };
    let mut stage = Stage::new(40, 8, limits);
    stage.publisher.pages_per_call = 1;
    // Two rows at 40 columns, three at 20.
    let line = "0123456789".repeat(6);
    for _ in 0..8 {
        stage.source.seed(BlockKind::GenericOutput, &[&line], true);
    }
    stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    let mut client = Client::new(1, stage.document(), 40);
    client.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    assert_eq!(client.queue.len(), 1, "the first of five pages");

    // The client is resized while it is paged; the new width takes effect at the next tick.
    client.set_cols(20);
    let request = pb::DocumentSetWindowRequest {
        document_id: stage.document().to_bytes().to_vec(),
        window: Some(pb::ViewportWindow {
            follow_tail: true,
            tail_blocks: 4,
            ..Default::default()
        }),
        cols: 20,
    };
    stage
        .publisher
        .set_window(&mut stage.source, client.id, 9, &request, stage.now, &mut stage.out)
        .unwrap();
    stage.settle(&mut [&mut client]);
    // The snapshot went on at the width it began with; the blocks were laid out for the new
    // width after its last page, and the client has their counts for 20 columns.
    let stats = stage.publisher.stats();
    assert_eq!((stats.snapshots, stats.snapshot_restarts, stats.relayouts), (1, 0, 1));
    assert_eq!(client.snapshots, 1);
    stage.assert_converged(&mut client);
    let first = stage.source.ids()[0];
    assert_eq!(client.view.block(first).map(|block| block.row_count), Some(3));
}

// ---- removal ----------------------------------------------------------------------------------

#[test]
fn removing_blocks_takes_work_linear_in_their_number() {
    // Steps of the publisher and calls into the source for removing `blocks` blocks, with two
    // subscribers that are up to date.
    let removal = |blocks: usize| {
        let mut stage = Stage::new(40, 8, PublisherLimits::default());
        let ids: Vec<BlockId> = (0..blocks)
            .map(|_| stage.source.seed(BlockKind::GenericOutput, &["x"], true))
            .collect();
        let active = stage.source.open(BlockKind::GenericOutput, None);
        stage.source.print(active, &["y"]);
        stage.publish();
        let subscribers = [SubscriberId(1), SubscriberId(2)];
        for id in subscribers {
            subscribe(&mut stage, id, 40, 32);
        }
        run(&mut stage, &subscribers);
        // The second one is slow and has a dirty mark, for a block that stays.
        stage.publisher.set_backlog(subscribers[1], usize::MAX);
        stage.source.print(active, &["z"]);
        stage.publish();
        stage.out.clear();

        // Every block is named twice, and so is one that is still there.
        let mut named = ids.clone();
        named.extend(&ids);
        named.extend([active, active]);
        stage.source.remove_many(&ids);
        let before = (stage.publisher.stats(), stage.source.calls.get());
        stage.publisher.on_blocks_removed(&mut stage.source, &named, stage.now, &mut stage.out);
        let stats = stage.publisher.stats();
        let steps = stats.removal_steps - before.0.removal_steps;
        let calls = stage.source.calls.get() - before.1;
        let deltas = stats.deltas - before.0.deltas;

        // One step per id given, one for the mark, one per removed block and subscriber.
        assert_eq!(steps, (named.len() + 1 + 2 * blocks) as u64, "{blocks} blocks");
        // One lookup per id given, and a few reads per delta.
        assert!(calls <= named.len() as u64 + 8 * deltas + 64, "{calls} calls for {blocks}");
        for id in subscribers {
            let sent = deltas_for(&stage.out, id);
            assert_eq!(sent.len(), blocks.div_ceil(256));
            let removed: std::collections::HashSet<&Vec<u8>> = sent
                .iter()
                .flat_map(|delta| ops(delta))
                .map(|op| match op {
                    Op::BlockRemoved(block) => block,
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(removed.len(), blocks, "every block once");
        }
        assert_eq!(stage.source.blocks.len(), 1);
        (steps, calls)
    };
    let (small_steps, small_calls) = removal(1_000);
    let (large_steps, large_calls) = removal(100_000);
    // A hundred times the blocks, a hundred times the work.
    assert_eq!(small_steps, 4 * 1_000 + 3);
    assert_eq!(large_steps, 4 * 100_000 + 3);
    assert!(large_calls <= 101 * small_calls, "{small_calls} and {large_calls} calls");
}

#[test]
fn a_snapshot_goes_on_when_blocks_it_has_sent_are_removed_and_starts_over_for_the_others() {
    let limits = PublisherLimits { snapshot_page_blocks: 2, ..PublisherLimits::default() };
    let mut stage = Stage::new(40, 8, limits);
    stage.publisher.pages_per_call = 1;
    let blocks: Vec<BlockId> = (0..9)
        .map(|n| stage.source.seed(BlockKind::GenericOutput, &[&format!("block {n}")], true))
        .collect();
    stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    let mut client = Client::new(1, stage.document(), 40);
    client.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    // The first page is out. A block of it is removed: the snapshot goes on, and the removal
    // follows its last page as a delta.
    remove(&mut stage, &[blocks[0]]);
    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    assert_eq!(stage.publisher.stats().snapshot_restarts, 0);
    let page = pages_for(&stage.out, client.id).last().map(|page| page.page);
    assert_eq!(page, Some(1), "the second page of the same snapshot");
    // A block that was still to come is removed: the snapshot cannot say what it was, and
    // starts over with the next page.
    remove(&mut stage, &[blocks[7]]);
    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    assert_eq!(stage.publisher.stats().snapshot_restarts, 1);
    let page = pages_for(&stage.out, client.id).last().map(|page| (page.page, page.total_blocks));
    assert_eq!(page, Some((0, 8)));
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
    assert_eq!(client.snapshots, 2);
}

// ---- windows ----------------------------------------------------------------------------------

#[test]
fn a_range_window_keeps_selecting_when_its_ends_are_removed() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let blocks: Vec<BlockId> =
        (0..6).map(|_| stage.source.open(BlockKind::GenericOutput, None)).collect();
    stage.publish();
    let id = SubscriberId(1);
    subscribe(&mut stage, id, 40, 0);
    let request = pb::DocumentSetWindowRequest {
        document_id: stage.document().to_bytes().to_vec(),
        window: Some(pb::ViewportWindow {
            first_block: blocks[2].to_bytes().to_vec(),
            last_block: blocks[3].to_bytes().to_vec(),
            ..Default::default()
        }),
        cols: 40,
    };
    stage
        .publisher
        .set_window(&mut stage.source, id, 2, &request, stage.now, &mut stage.out)
        .unwrap();
    run(&mut stage, &[id]);
    // The blocks that get rows when every block prints a line.
    let with_rows = |stage: &mut Stage| -> Vec<BlockId> {
        stage.out.clear();
        for block in stage.source.ids() {
            stage.source.print(block, &["a line"]);
        }
        stage.publish();
        let sent = deltas_for(&stage.out, id);
        sent.iter()
            .flat_map(|delta| ops(delta))
            .filter_map(|op| match op {
                Op::Rows(rows) if !rows.rows.is_empty() => BlockId::from_bytes(&rows.block_id).ok(),
                _ => None,
            })
            .collect()
    };
    assert_eq!(with_rows(&mut stage), [blocks[2], blocks[3]]);
    // Its first block is removed: it keeps its last one and its size of two blocks.
    remove(&mut stage, &[blocks[2]]);
    assert_eq!(with_rows(&mut stage), [blocks[1], blocks[3]]);
    // Its last block is removed too: with neither end it is the newest two blocks.
    remove(&mut stage, &[blocks[3]]);
    assert_eq!(with_rows(&mut stage), [blocks[4], blocks[5]]);
}

// ---- the delta that closes a block (contract C-1.4, `RowsDelta.cols`) -------------------------

/// What a `rows` op says: whether it stands alone, its width, its first row, the number of
/// rows it carries, and the block's row count.
type RowsShape = (bool, u32, u64, usize, u64);

/// The delta that closes a block of three rows at the PTY's 40 columns (five at 20), for a
/// subscriber `cols` wide whose window holds it. `last` is printed by the call that closes
/// it. Returns the `rows` ops of that delta, and checks the rest: one delta, the block's
/// `block_changed(finished)` in it, and every `rows` op for the subscriber's width, without
/// a cursor, and (unless it stands alone) on the revision published before.
fn closing_delta(limits: PublisherLimits, cols: u32, last: &[&str], slow: bool) -> Vec<RowsShape> {
    let mut stage = Stage::new(40, 8, limits);
    let id = SubscriberId(1);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(block, &["first line", &"0123456789".repeat(7)]);
    stage.source.cursor_at(block, 2, 30);
    stage.publish();
    subscribe(&mut stage, id, cols, 4);
    run(&mut stage, &[id]);
    let before = pages_for(&stage.out, id)[0].blocks[0].revision;
    stage.out.clear();
    if slow {
        stage.publisher.set_backlog(id, usize::MAX);
    }

    if !last.is_empty() {
        stage.source.print(block, last);
    }
    stage.source.close(block);
    stage.publish();
    let sent = deltas_for(&stage.out, id);
    assert_eq!(sent.len(), 1, "the block's rows and its `block_changed` are one delta");
    let mut shapes = Vec::new();
    let mut finished = 0;
    for op in ops(sent[0]) {
        match op {
            Op::Rows(rows) => {
                assert_eq!(rows.block_id, block.to_bytes());
                assert_eq!(rows.cols, cols, "laid out for the subscriber, not for the PTY");
                assert!(rows.cursor.is_none());
                let alone = rows.base_revision == rows.revision;
                assert!(alone || rows.base_revision == before, "a patch on what was published");
                assert!(rows.revision > before);
                shapes.push((alone, rows.cols, rows.first_row, rows.rows.len(), rows.row_count));
            }
            Op::BlockChanged(info) => {
                assert_eq!(info.lifecycle, pb::BlockLifecycle::Finished as i32);
                assert!(info.cursor.is_none() && info.revision > before);
                finished += 1;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(finished, 1);
    shapes
}

#[test]
fn a_block_that_closes_at_the_pty_width_gets_one_patch_on_the_published_revision() {
    // Shape (a): the client keeps the rows it holds and is told they are for its width now.
    let tight =
        PublisherLimits { max_ops_per_delta: 1, max_rows_per_delta: 1, ..Default::default() };
    for limits in [PublisherLimits::default(), tight] {
        // Nothing printed by the closing call: a patch without rows, at the end of the block.
        assert_eq!(closing_delta(limits, 40, &[], false), [(false, 40, 3, 0, 3)]);
        // One more row: a patch from the first changed row.
        assert_eq!(closing_delta(limits, 40, &["last"], false), [(false, 40, 3, 1, 4)]);
    }
    assert_eq!(
        closing_delta(PublisherLimits::default(), 40, &["two", "more"], false),
        [(false, 40, 3, 2, 5)]
    );
    // More changed rows than a delta may carry, still in the delta that closes the block: a
    // patch without rows cuts the block at the first changed row (the client keeps the rows
    // above it), and the last rows that fit follow on the new revision. The client fetches
    // the row between.
    assert_eq!(
        closing_delta(tight, 40, &["two", "more"], false),
        [(false, 40, 3, 0, 3), (true, 40, 4, 1, 5)]
    );
}

#[test]
fn a_block_that_closes_at_another_width_gets_its_rows_for_that_width_to_stand_alone() {
    // Shape (b): five rows at the subscriber's 20 columns, whatever it held for the PTY's.
    let limits = PublisherLimits::default();
    assert_eq!(closing_delta(limits, 20, &[], false), [(true, 20, 0, 5, 5)]);
    assert_eq!(closing_delta(limits, 20, &["last"], false), [(true, 20, 0, 6, 6)]);
    let tight = PublisherLimits { max_ops_per_delta: 1, max_rows_per_delta: 1, ..limits };
    assert_eq!(closing_delta(tight, 20, &[], false), [(true, 20, 4, 1, 5)]);
}

#[test]
fn a_block_that_closes_for_a_slow_subscriber_comes_without_rows() {
    // Shape (c): no `rows` op, so the client keeps no rows; they follow when it has drained
    // (spec §6.4). Only a subscriber that is slow, or whose window does not hold the block,
    // is sent this shape.
    assert_eq!(closing_delta(PublisherLimits::default(), 40, &["last"], true), []);
    assert_eq!(closing_delta(PublisherLimits::default(), 20, &[], true), []);
}

#[test]
fn a_block_without_rows_that_closes_still_gets_its_patch() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let mut client = Client::new(1, stage.document(), 40);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    stage.run(&mut [&mut client]);
    stage.out.clear();
    stage.source.close(block);
    stage.publish();
    let sent = deltas_for(&stage.out, client.id);
    let [Op::Rows(rows), Op::BlockChanged(_)] = ops(sent[0])[..] else { panic!("{sent:?}") };
    assert_eq!((rows.cols, rows.first_row, rows.rows.len(), rows.row_count), (40, 0, 0, 0));
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
}

// ---- widths -----------------------------------------------------------------------------------

#[test]
fn a_block_that_closes_inside_the_debounce_interval_is_announced_again_for_the_new_width() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let id = SubscriberId(1);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    // Two rows at 40 columns, three at 20.
    stage.source.print(block, &[&"0123456789".repeat(6)]);
    stage.publish();
    subscribe(&mut stage, id, 40, 4);
    run(&mut stage, &[id]);
    stage.out.clear();

    // The client asks for 20 columns. The response names them, and they take effect when
    // the width has stood for the debounce interval.
    let request = pb::DocumentSetWindowRequest {
        document_id: stage.document().to_bytes().to_vec(),
        window: Some(pb::ViewportWindow {
            follow_tail: true,
            tail_blocks: 4,
            ..Default::default()
        }),
        cols: 20,
    };
    stage
        .publisher
        .set_window(&mut stage.source, id, 2, &request, stage.now, &mut stage.out)
        .unwrap();
    let response = stage.out.iter().find_map(|message| match message {
        Outbound::Reply { body: super::Body::DocumentSetWindow(response), .. } => {
            Some(response.cols)
        }
        _ => None,
    });
    assert_eq!(response, Some(20));
    // The block closes before that: it is announced with the count for the old width.
    stage.source.close(block);
    stage.publish();
    // The debounce interval passes; the re-layout announces it again, for 20 columns.
    run(&mut stage, &[id]);
    let counts: Vec<(u64, u32)> = deltas_for(&stage.out, id)
        .iter()
        .flat_map(|delta| ops(delta))
        .filter_map(|op| match op {
            Op::BlockChanged(info) => Some((info.row_count, 0)),
            Op::Rows(rows) => Some((rows.row_count, rows.cols)),
            _ => None,
        })
        .collect();
    assert_eq!(counts, [(2, 40), (2, 0), (3, 0)], "(row count, width of a `rows` op)");
}

// ---- review round: plans, places, the byte budget, closing patches ---------------------------

#[test]
fn a_holder_that_loses_its_place_while_it_is_sent_a_plan_gets_a_snapshot() {
    // One message per tick: the subscriber is slow after each.
    let limits = PublisherLimits {
        delta_log_len: 1,
        snapshot_page_blocks: 1,
        max_ops_per_delta: 1,
        max_held_snapshots: 1,
        max_pending_bytes_per_subscriber: 1,
        ..PublisherLimits::default()
    };
    let mut stage = Stage::new(40, 8, limits);
    stage.publisher.lazy_snapshots = 0;
    stage.publisher.pages_per_call = 1;
    for n in 0..3 {
        stage.source.seed(BlockKind::GenericOutput, &[&format!("block {n}")], true);
    }
    stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    let mut holder = Client::new(1, stage.document(), 40);
    holder.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    // While it is paged three blocks open, and the last one prints: four records, of which
    // the log keeps one. Its plan is four changes for four numbers, one per number.
    let mut opened = Vec::new();
    for _ in 0..3 {
        opened.push(stage.source.open(BlockKind::GenericOutput, None));
        stage.publish();
    }
    stage.source.print(opened[2], &["output"]);
    stage.publish();
    // It takes what it is sent until all of its plan but the last delta is out. The log
    // still holds the number after it, whose record is another change than the plan's last.
    for round in 0.. {
        assert!(round < 100, "no plan");
        holder.take(&mut stage.publisher, &mut stage.out);
        holder.deliver(&mut stage.publisher, usize::MAX);
        let sub = stage.publisher.subscriber(holder.id).expect("subscribed");
        if sub.plan.as_ref().is_some_and(|plan| sub.sent_seq + 1 == plan.upto) {
            break;
        }
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    }
    assert!(stage.publisher.stats().diffs == 1);
    // Another subscriber waits for the place; the holder stops draining and runs out of
    // patience. Its plan goes with its place: it waits for a snapshot of its own.
    holder.stalled = true;
    stage.publisher.set_backlog(holder.id, usize::MAX);
    let mut waiter = Client::new(2, stage.document(), 40);
    waiter.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    stage.now = Timestamp(stage.now.0 + 5_001);
    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    assert_eq!(stage.publisher.stats().places_taken, 1);
    let phase = stage.publisher.subscriber(holder.id).map(|sub| &sub.phase);
    assert!(matches!(phase, Some(Phase::Waiting)), "{phase:?}");
    holder.stalled = false;
    stage.settle(&mut [&mut holder, &mut waiter]);
    stage.assert_converged(&mut holder);
    stage.assert_converged(&mut waiter);
    assert_eq!(holder.snapshots, 2);
}

#[test]
fn a_plan_starts_from_the_deltas_the_subscriber_was_sent_after_its_snapshot() {
    // A held snapshot ends; the log still holds the numbers after it, and the subscriber is
    // sent some of them (a block opens, one is removed); then the log loses the rest. The plan
    // starts from what those deltas told it: nothing is announced twice, nothing is missed.
    let limits = PublisherLimits {
        delta_log_len: 3,
        snapshot_page_blocks: 1,
        max_pending_bytes_per_subscriber: 1,
        ..PublisherLimits::default()
    };
    let mut stage = Stage::new(40, 8, limits);
    stage.publisher.lazy_snapshots = 0;
    stage.publisher.pages_per_call = 1;
    let blocks: Vec<BlockId> = (0..2)
        .map(|n| stage.source.seed(BlockKind::GenericOutput, &[&format!("block {n}")], true))
        .collect();
    stage.publish();
    let mut client = Client::new(1, stage.document(), 40);
    client.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    // One message per tick: two pages, then the deltas.
    let step = |stage: &mut Stage, client: &mut Client| {
        client.take(&mut stage.publisher, &mut stage.out);
        client.deliver(&mut stage.publisher, usize::MAX);
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        client.take(&mut stage.publisher, &mut stage.out);
    };
    // While it is paged: a block opens, the first one is removed, and the new one prints
    // (three records, all in the log). After its last page it is sent the first two.
    let new = stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    remove(&mut stage, &[blocks[0]]);
    stage.source.print(new, &["output"]);
    stage.publish();
    for _ in 0..3 {
        step(&mut stage, &mut client);
    }
    let sub = stage.publisher.subscriber(client.id).expect("subscribed");
    assert!(
        sub.listed.is_some() && sub.plan.is_none() && sub.sent_seq < stage.publisher.seq(),
        "it reads the log: sent {} of {}, listed {}, plan {}, {:?}",
        sub.sent_seq,
        stage.publisher.seq(),
        sub.listed.is_some(),
        sub.plan.is_some(),
        sub.phase
    );
    // Now the log loses what follows before the subscriber is sent it.
    client.stalled = true;
    for n in 0..4 {
        stage.source.print(new, &[&format!("line {n}")]);
        stage.publish();
    }
    stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    client.stalled = false;
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
    let stats = stage.publisher.stats();
    assert_eq!((stats.held_snapshots, stats.diffs, client.snapshots), (1, 1, 1));
}

#[test]
fn held_snapshots_stay_within_their_byte_budget_with_metadata_at_its_bounds() {
    use console_domain::{CommandMeta, EnvPath};
    // Command blocks whose command text and working directory are at their bounds: 64 KiB
    // and 4 KiB. 600 of them are about 41 MB, more than the default budget of 32 MiB.
    const BLOCKS: usize = 600;
    let limits = PublisherLimits {
        snapshot_page_blocks: 16,
        snapshot_page_bytes: 4 * 1024 * 1024,
        max_pending_bytes_per_subscriber: 8 * 1024 * 1024,
        ..PublisherLimits::default()
    };
    let budget = limits.max_held_bytes;
    let mut stage = Stage::new(40, 8, limits);
    stage.publisher.lazy_snapshots = 0;
    for n in 0..BLOCKS {
        let id = stage.source.seed(BlockKind::Command, &[&format!("block {n}")], true);
        let at = stage.source.ids().iter().position(|block| *block == id).expect("seeded");
        stage.source.blocks[at].facts.command = Some(CommandMeta {
            command: Some("x".repeat(crate::publish::wire::MAX_COMMAND_BYTES)),
            cwd: Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/".repeat(4096) }),
            ..CommandMeta::default()
        });
    }
    stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    let one = {
        let id = stage.source.ids()[0];
        let facts = stage.source.get(id).facts.clone();
        crate::publish::wire::info_bytes(&crate::publish::wire::block_info(&facts, 0, 1, None))
    };
    assert!(one > 68 * 1024, "{one} bytes for one block's metadata");
    println!("{one} bytes per block at the bounds");

    // Raw subscribers: what they are sent is counted, not applied.
    let (first, second) = (SubscriberId(1), SubscriberId(2));
    subscribe(&mut stage, first, 40, 4);
    stage.publisher.set_backlog(first, usize::MAX);
    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    // The first copy fills the budget (its reading stops past it by one block); the second
    // subscriber waits, although there are places for four.
    let held = |stage: &Stage| stage.publisher.memory().subscriber_bytes;
    assert!(held(&stage) >= budget, "{} bytes held", held(&stage));
    subscribe(&mut stage, second, 40, 4);
    let phase = stage.publisher.subscriber(second).map(|sub| &sub.phase);
    assert!(matches!(phase, Some(Phase::Waiting)), "{phase:?}");
    // Both finish their snapshots; the copies never pass the budget by more than one
    // block and the ids.
    let mut peak = 0;
    let mut received = [0usize; 2];
    let mut last_pages = [false; 2];
    for round in 0.. {
        assert!(round < 10_000, "no rest");
        for (at, id) in [first, second].into_iter().enumerate() {
            for page in pages_for(&stage.out, id) {
                assert!(page.snapshot);
                if page.page == 0 {
                    received[at] = 0;
                }
                received[at] += page.blocks.len();
                last_pages[at] |= !page.more;
            }
            stage.publisher.set_backlog(id, 0);
        }
        stage.out.clear();
        peak = peak.max(held(&stage));
        let Some(due) = stage.publisher.next_deadline() else { break };
        stage.now = Timestamp(stage.now.0.max(due.0));
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    }
    println!("{peak} bytes held at most, budget {budget}");
    assert!(peak <= budget + one + 32 * BLOCKS + 64 * 1024, "{peak} bytes");
    assert_eq!(received, [BLOCKS + 1; 2]);
    assert_eq!(last_pages, [true; 2]);
    let stats = stage.publisher.stats();
    assert_eq!((stats.held_snapshots, stats.snapshot_restarts), (2, 0));
    assert!(held(&stage) < 64 * 1024, "{} bytes held at rest", held(&stage));
}

#[test]
fn a_held_copy_reads_ahead_until_its_measured_bytes_reach_the_budget() {
    use console_domain::CommandMeta;
    // The budget counts the spare slots of the read-ahead (freed by the pages sent) and of the
    // id list as they are. Filling them must not count them a second time: the copy would stop
    // short of the budget, and a second subscriber would get a place in a budget that is full.
    // Whatever the budget, after a call the copy has read everything or holds the budget.
    for budget in [40 * 1024, 300 * 1024 + 17, 700 * 1024 + 4099, 1024 * 1024 - 1] {
        let limits = PublisherLimits {
            snapshot_page_blocks: 3,
            max_pending_bytes_per_subscriber: 32 * 1024,
            max_held_bytes: budget,
            ..PublisherLimits::default()
        };
        let mut stage = Stage::new(40, 8, limits);
        stage.publisher.lazy_snapshots = 0;
        for n in 0..1_000 {
            let id = stage.source.seed(BlockKind::Command, &[&format!("block {n}")], true);
            let at = stage.source.ids().iter().position(|block| *block == id).expect("seeded");
            stage.source.blocks[at].facts.command = Some(CommandMeta {
                command: Some("x".repeat(1_000 + n % 7)),
                ..CommandMeta::default()
            });
        }
        stage.source.open(BlockKind::GenericOutput, None);
        stage.publish();
        let id = SubscriberId(1);
        subscribe(&mut stage, id, 40, 4);
        assert!(!pages_for(&stage.out, id).is_empty(), "pages free slots of the read-ahead");
        stage.publisher.set_backlog(id, usize::MAX);
        for call in 0..3 {
            stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
            let sub = stage.publisher.subscriber(id).expect("subscribed");
            let Phase::Paging(paging) = &sub.phase else { panic!("{:?}", sub.phase) };
            assert!(paging.read < paging.total, "the document is larger than {budget}");
            assert!(
                sub.held_bytes() >= budget,
                "call {call}: {} bytes held, budget {budget}",
                sub.held_bytes()
            );
        }
        // A second subscriber waits for room.
        subscribe(&mut stage, SubscriberId(2), 40, 4);
        let phase = stage.publisher.subscriber(SubscriberId(2)).map(|sub| &sub.phase);
        assert!(matches!(phase, Some(Phase::Waiting)), "{phase:?}");
    }
}

#[test]
fn a_held_snapshot_reads_ahead_a_bounded_number_of_blocks_per_call() {
    const BLOCKS: usize = 20_000;
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    stage.publisher.lazy_snapshots = 0;
    for n in 0..BLOCKS {
        stage.source.seed(BlockKind::GenericOutput, &[&format!("block {n}")], true);
    }
    stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    let id = SubscriberId(1);
    let copy = crate::publish::publisher::COPY_PER_CALL;
    // The subscribe call reads the first blocks ahead, and sends its first pages from them.
    subscribe(&mut stage, id, 40, 4);
    assert_eq!(stage.publisher.stats().blocks_copied, copy as u64);
    // The connection does not drain: no page goes out, and the copy goes on.
    stage.publisher.set_backlog(id, usize::MAX);
    let mut calls = 0;
    loop {
        let before = (stage.source.calls.get(), stage.publisher.stats().blocks_copied);
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        let after = (stage.source.calls.get(), stage.publisher.stats().blocks_copied);
        let copied = after.1 - before.1;
        if copied == 0 {
            break;
        }
        calls += 1;
        assert!(copied <= copy as u64);
        // A few reads per block copied.
        assert!(after.0 - before.0 <= 4 * copied + 64, "{} reads", after.0 - before.0);
    }
    assert_eq!(stage.publisher.stats().blocks_copied, BLOCKS as u64 + 1);
    assert_eq!(calls, (BLOCKS + 1).div_ceil(copy) - 1);
}

#[test]
fn a_command_that_ends_with_thirty_new_rows_is_patched_on_the_published_revision() {
    // The rule: the rows from the first changed row to the end are one patch on the revision
    // the subscriber holds when they fit what the delta may still carry
    // (`max_rows_per_delta`, `max_delta_bytes`); only when they do not, the last rows that
    // fit stand alone. At the default limits a command's last screenful is such a patch.
    let thirty: Vec<String> = (0..30).map(|n| format!("line {n}")).collect();
    let lines: Vec<&str> = thirty.iter().map(String::as_str).collect();
    assert_eq!(
        closing_delta(PublisherLimits::default(), 40, &lines, false),
        [(false, 40, 3, 30, 33)]
    );

    // The same with the real engine: the call that prints thirty lines also ends the
    // command. No `rows` op of the block stands alone, and the client keeps its rows.
    let mut rig = Rig::new(40, 10, PublisherLimits::default());
    let mut client = Client::new(1, rig.document(), 40);
    rig.feed([o("A"), "$ ".into(), o("B"), "make\r\n".into(), o("C")].concat());
    rig.feed("first line\r\n");
    rig.settle(&mut [&mut client]);
    let output: String = (0..30).map(|n| format!("line {n}\r\n")).collect();
    rig.feed(output + &o("D;0"));
    let sent = deltas_for(&rig.out, client.id);
    let mut patches = 0;
    for op in sent.iter().flat_map(|delta| ops(delta)) {
        if let Op::Rows(rows) = op {
            assert_ne!(rows.base_revision, rows.revision, "a patch that stands alone");
            patches += 1;
        }
    }
    assert!(patches > 0);
    let before = client.discarded_rows();
    rig.settle(&mut [&mut client]);
    rig.assert_converged(&mut client);
    assert_eq!(client.discarded_rows(), before);
}
