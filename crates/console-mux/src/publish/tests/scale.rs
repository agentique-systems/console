//! Work per engine call does not depend on the size of the document and is bounded per
//! subscriber (required test 10 of WP M1-18). Operations are counted, not timed.

use console_domain::{BlockId, BlockKind};
use console_protocol::pb;

use super::{PublisherLimits, Stage, SubscriberId};

/// What the measured part of a session cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cost {
    /// Calls into the source.
    source_calls: u64,
    /// Rows the source handed out.
    rows_read: u64,
    /// Sequence numbers, deltas, ops, and rows the publisher produced.
    seqs: u64,
    deltas: u64,
    ops: u64,
    rows: u64,
    /// Most source calls of one engine call.
    worst_call: u64,
}

struct Session {
    stage: Stage,
    subscribers: Vec<SubscriberId>,
    command: BlockId,
    output: BlockId,
    worst_tick: u64,
}

/// A document of `blocks` closed blocks and a running command, with `subscribers` live
/// subscribers of different widths and windows.
fn session(blocks: usize, subscribers: u64) -> Session {
    let mut stage = Stage::new(80, 24, PublisherLimits::default());
    for n in 0..blocks {
        let kind = if n % 3 == 0 { BlockKind::Command } else { BlockKind::GenericOutput };
        stage.source.seed(kind, &["a line of output that is not long"], true);
    }
    let first = stage.source.ids()[0];
    let command = stage.source.open(BlockKind::Command, None);
    let output = stage.source.open(BlockKind::TerminalOutput, Some(command));
    stage.source.print(output, &["$ cargo build"]);
    stage.source.cursor_at(output, 0, 13);
    stage.publish();
    let ids: Vec<SubscriberId> = (0..subscribers).map(SubscriberId).collect();
    for (at, id) in ids.iter().enumerate() {
        let cols = 20 + 7 * at as u32;
        let request = stage.subscribe_request(0, cols, 1 + at as u32);
        stage
            .publisher
            .subscribe(&mut stage.source, *id, 1, &request, stage.now, &mut stage.out)
            .unwrap();
        if at == 1 {
            // One subscriber looks at the far end of the history.
            let window = pb::DocumentSetWindowRequest {
                document_id: stage.document().to_bytes().to_vec(),
                window: Some(pb::ViewportWindow {
                    first_block: first.to_bytes().to_vec(),
                    last_block: first.to_bytes().to_vec(),
                    ..Default::default()
                }),
                cols,
            };
            stage
                .publisher
                .set_window(&mut stage.source, *id, 2, &window, stage.now, &mut stage.out)
                .unwrap();
        }
    }
    // The snapshots: a bounded piece of work per tick, however large the document is.
    let mut worst_tick = 0;
    while stage.publisher.next_deadline().is_some() {
        let calls = stage.source.calls.get();
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        worst_tick = worst_tick.max(stage.source.calls.get() - calls);
        stage.out.clear();
        for id in &ids {
            stage.publisher.set_backlog(*id, 0);
        }
    }
    Session { stage, subscribers: ids, command, output, worst_tick }
}

/// The same hundred engine calls on any document: output, a cursor move, a command that
/// ends and one that starts, a full-screen program, row requests.
fn measure(session: &mut Session) -> Cost {
    let Session { stage, subscribers, command, output, .. } = session;
    let calls = stage.source.calls.get();
    let rows_read = stage.source.rows_read.get();
    let stats = stage.publisher.stats();
    let mut worst_call = 0;
    let mut publish = |stage: &mut Stage| {
        let before = stage.source.calls.get();
        stage.publish();
        worst_call = worst_call.max(stage.source.calls.get() - before);
        stage.out.clear();
        for id in subscribers.iter() {
            stage.publisher.set_backlog(*id, 0);
        }
    };
    for step in 0..60 {
        stage
            .source
            .print(*output, &[&format!("   Compiling crate-{step} v0.1.0"), "    Finished"]);
        stage.source.cursor_at(*output, 2 * step + 2, 0);
        publish(stage);
    }
    stage.source.close(*output);
    stage.source.close(*command);
    *command = stage.source.open(BlockKind::Command, None);
    *output = stage.source.open(BlockKind::TerminalOutput, Some(*command));
    stage.source.set_command(*command, "htop");
    stage.source.print(*output, &["starting"]);
    publish(stage);
    stage.source.enter_alt(&["  PID USER", "    1 root"]);
    publish(stage);
    for frame in 0..20 {
        stage.source.draw_alt(&["  PID USER", &format!("    1 root {frame}")]);
        publish(stage);
    }
    stage.source.leave_alt();
    stage.source.cursor_at(*output, 1, 0);
    publish(stage);
    for (at, id) in subscribers.iter().enumerate() {
        let request = pb::BlockRowsRequest {
            document_id: stage.document().to_bytes().to_vec(),
            block_id: output.to_bytes().to_vec(),
            first_row: 0,
            max_rows: 20,
            cols: 20 + 7 * at as u32,
        };
        stage
            .publisher
            .fetch_rows(&mut stage.source, *id, 9, &request, stage.now, &mut stage.out)
            .unwrap();
    }
    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    stage.out.clear();
    let after = stage.publisher.stats();
    Cost {
        source_calls: stage.source.calls.get() - calls,
        rows_read: stage.source.rows_read.get() - rows_read,
        seqs: after.seqs - stats.seqs,
        deltas: after.deltas - stats.deltas,
        ops: after.ops - stats.ops,
        rows: after.rows - stats.rows,
        worst_call,
    }
}

#[test]
fn work_per_engine_call_does_not_depend_on_the_number_of_closed_blocks() {
    let mut small = session(1_000, 8);
    let mut large = session(100_000, 8);
    // Paging: at most four pages of 512 blocks per subscriber and tick, a few reads each.
    assert!(large.worst_tick <= 8 * 4 * 512 * 6, "{} source calls in one tick", large.worst_tick);
    assert!(small.worst_tick <= 8 * 4 * 512 * 6);
    let stats = large.stage.publisher.stats();
    assert_eq!((stats.snapshots, stats.snapshot_restarts, stats.resyncs), (8, 0, 0));

    let (small_cost, large_cost) = (measure(&mut small), measure(&mut large));
    // A hundred times the blocks: exactly the same work.
    assert_eq!(small_cost, large_cost);
    assert_eq!(large_cost.seqs, 83, "one sequence number per engine call");
    assert_eq!(large_cost.deltas, 83 * 8);
    // Per engine call: the changed blocks and the cursor once, plus a row count per width
    // when a block closes; per subscriber a window lookup.
    assert!(large_cost.worst_call <= 20 + 6 * 8, "{large_cost:?}");
    assert!(large_cost.source_calls <= 84 * (10 + 2 * 8) + 8 * 8, "{large_cost:?}");
    // Rows are read once per changed block and call, not once per subscriber: the two rows
    // of a burst, a screen of the alt screen, and, when the block closes, its last rows at
    // each subscriber's width.
    assert!(large_cost.rows_read <= 60 * 2 + 21 * 24 + 8 * 512 + 8 * 20 + 64, "{large_cost:?}");
    assert!(large_cost.ops <= 84 * 8 * 4, "{large_cost:?}");

    // Memory: an index entry per block; nothing per subscriber grows with the document.
    let (small_memory, large_memory) =
        (small.stage.publisher.memory(), large.stage.publisher.memory());
    assert!(large_memory.index_bytes <= 100_002 * 80, "{large_memory:?}");
    assert_eq!(small_memory.largest_subscriber_bytes, large_memory.largest_subscriber_bytes);
    assert!(large_memory.largest_subscriber_bytes <= 4 * 1024, "{large_memory:?}");
    assert!(large_memory.log_bytes <= 64 * 1024, "{large_memory:?}");
}

#[test]
fn work_per_engine_call_is_bounded_per_subscriber() {
    let one = measure(&mut session(2_000, 1));
    let eight = measure(&mut session(2_000, 8));
    assert_eq!(one.seqs, eight.seqs);
    assert_eq!(eight.deltas, 8 * one.deltas);
    // Reading the source is shared: seven more subscribers add a window lookup each per
    // call and a row count each when a block closes, nothing else.
    let extra = eight.source_calls - one.source_calls;
    assert!(extra <= 7 * (84 + 16), "{one:?} {eight:?}");
    // Rows are read again only where the layout differs: the block that closed, at each of
    // the seven other widths, and the row request of each.
    assert!(eight.rows_read <= one.rows_read + 7 * (512 + 20), "{one:?} {eight:?}");
    assert!(eight.ops <= 8 * one.ops + 64, "{one:?} {eight:?}");
}

#[test]
fn a_request_far_back_in_a_large_document_costs_a_logarithm() {
    let mut session = session(100_000, 2);
    let stage = &mut session.stage;
    let ids = stage.source.ids();
    let (first, last) = (ids[40_000], ids[40_050]);
    let window = pb::DocumentSetWindowRequest {
        document_id: stage.document().to_bytes().to_vec(),
        window: Some(pb::ViewportWindow {
            first_block: first.to_bytes().to_vec(),
            last_block: last.to_bytes().to_vec(),
            ..Default::default()
        }),
        cols: 20,
    };
    let calls = stage.source.calls.get();
    stage
        .publisher
        .set_window(&mut stage.source, SubscriberId(0), 5, &window, stage.now, &mut stage.out)
        .unwrap();
    let request = pb::BlockRowsRequest {
        document_id: stage.document().to_bytes().to_vec(),
        block_id: first.to_bytes().to_vec(),
        first_row: 0,
        max_rows: 50,
        cols: 20,
    };
    stage
        .publisher
        .fetch_rows(&mut stage.source, SubscriberId(0), 6, &request, stage.now, &mut stage.out)
        .unwrap();
    let cost = stage.source.calls.get() - calls;
    assert!(cost <= 120, "{cost} source calls for a window and a fetch");
    assert_eq!(stage.out.len(), 2);
}
