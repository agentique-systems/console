//! The follow-up round of WP M1-18: a snapshot that makes progress whatever the document
//! does, removal in time linear in the blocks removed, windows whose ends are gone, and the
//! shapes of the delta that closes a block.

use console_domain::{BlockId, BlockKind, Timestamp};
use console_protocol::pb;

use super::client::Client;
use super::{Op, Outbound, PublisherLimits, Stage, SubscriberId, deltas_for, ops, pages_for};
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
    // The memory of a held snapshot: the metadata of the blocks not sent yet and 16 bytes
    // per block for their ids, and nothing once the subscriber is up to date.
    assert!(peak > BLOCKS * 16 && peak < BLOCKS * 400, "{peak} bytes for {BLOCKS} blocks");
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
    // More changed rows than a delta may carry: the last ones that fit stand alone, still in
    // the delta that closes the block. The client drops the others and fetches them.
    assert_eq!(closing_delta(tight, 40, &["two", "more"], false), [(true, 40, 4, 1, 5)]);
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
