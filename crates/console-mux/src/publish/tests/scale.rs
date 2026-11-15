//! Work per engine call does not depend on the size of the document and is bounded per
//! subscriber (required test 10 of WP M1-18). Operations are counted, not timed.

use std::cell::Cell;

use console_domain::{BlockId, BlockKind, BlockLifecycle};
use console_protocol::pb;
use console_terminal::{CursorState, Row};

use super::{PublisherLimits, Rig, Stage, SubscriberId, o};
use crate::publish::{AltScreenFacts, BlockFacts, DocumentSource, EngineSource};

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

    // Memory: nothing grows with the document, for the publisher or for a subscriber.
    let (small_memory, large_memory) =
        (small.stage.publisher.memory(), large.stage.publisher.memory());
    assert!(large_memory.open_bytes <= 4 * 1024, "{large_memory:?}");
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

// ---- the real engine --------------------------------------------------------------------

/// Counts the reads of a source.
struct Counting<'a> {
    source: &'a mut dyn DocumentSource,
    calls: &'a Cell<u64>,
    rows: &'a Cell<u64>,
}

impl Counting<'_> {
    fn call(&self) {
        self.calls.set(self.calls.get() + 1);
    }
}

impl DocumentSource for Counting<'_> {
    fn block_count(&self) -> usize {
        self.source.block_count()
    }

    fn block_id_at(&self, position: usize) -> Option<BlockId> {
        self.call();
        self.source.block_id_at(position)
    }

    fn position_of(&self, id: BlockId) -> Option<usize> {
        self.call();
        self.source.position_of(id)
    }

    fn block_lifecycle(&self, id: BlockId) -> Option<BlockLifecycle> {
        self.call();
        self.source.block_lifecycle(id)
    }

    fn block(&self, id: BlockId) -> Option<BlockFacts> {
        self.call();
        self.source.block(id)
    }

    fn rows(&mut self, id: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>> {
        self.call();
        let rows = self.source.rows(id, cols, first, max);
        self.rows.set(self.rows.get() + rows.as_ref().map_or(0, Vec::len) as u64);
        rows
    }

    fn row_count(&mut self, id: BlockId, cols: u16) -> Option<u64> {
        self.call();
        self.source.row_count(id, cols)
    }

    fn cursor(&mut self) -> Option<(BlockId, u64, CursorState)> {
        self.call();
        self.source.cursor()
    }

    fn alt_screen(&self) -> Option<AltScreenFacts> {
        self.call();
        self.source.alt_screen()
    }

    fn pty_size(&self) -> (u16, u16) {
        self.source.pty_size()
    }

    fn synchronized_update(&self) -> bool {
        self.source.synchronized_update()
    }
}

/// A real session of `commands` finished commands and one that runs, with four subscribers
/// that have their snapshots; then the same thirty-odd engine calls, with every read of the
/// engine counted.
fn real_session_cost(commands: usize) -> (u64, u64, u64) {
    let mut rig = Rig::new(60, 10, PublisherLimits::default());
    // The check of event-less calls reads the whole history with every call: not for this.
    rig.check_quiet_calls = false;
    let command = [o("A"), "$ ".into(), o("B"), "make\r\n".into(), o("C")].concat();
    for n in 0..commands {
        rig.feed(&command);
        rig.feed(format!("output of command {n}\r\n"));
        rig.feed(o("D;0"));
    }
    rig.feed(&command);
    let subscribers: Vec<SubscriberId> = (1..=4).map(SubscriberId).collect();
    for (at, id) in subscribers.iter().enumerate() {
        let request = pb::DocumentSubscribeRequest {
            document_id: rig.document().to_bytes().to_vec(),
            window: Some(pb::ViewportWindow {
                follow_tail: true,
                tail_blocks: 2 + at as u32,
                ..Default::default()
            }),
            cols: 30 + 15 * at as u32,
            ..Default::default()
        };
        rig.with(|publisher, source, now, out| {
            publisher.subscribe(source, *id, 1, &request, *now, out)
        })
        .expect("a valid request");
    }
    let drain = |rig: &mut Rig| {
        rig.out.clear();
        for id in &subscribers {
            rig.publisher.set_backlog(*id, 0);
        }
    };
    while let Some(due) = rig.publisher.next_deadline() {
        rig.now = console_domain::Timestamp(rig.now.0.max(due.0));
        rig.with(|publisher, source, now, out| publisher.tick(source, *now, out));
        drain(&mut rig);
    }
    assert_eq!(rig.publisher.stats().snapshot_restarts, 0);

    let (calls, rows) = (Cell::new(0), Cell::new(0));
    let seq = rig.publisher.seq();
    let feed = |rig: &mut Rig, bytes: &str| {
        let mut rest = bytes.as_bytes();
        let (mut events, mut replies) = (Vec::new(), Vec::new());
        while !rest.is_empty() {
            let used = rig.engine.feed(rest, rig.now, &mut events, &mut replies);
            rest = &rest[used..];
            let mut engine = EngineSource::new(&mut rig.engine, &rig.env);
            let mut source = Counting { source: &mut engine, calls: &calls, rows: &rows };
            rig.publisher.on_engine_events(&mut source, &events, rig.now, &mut rig.out);
            events.clear();
        }
        drain(rig);
    };
    for line in 0..20 {
        feed(&mut rig, &format!("   Compiling crate-{line} v0.1.0\r\n"));
    }
    feed(&mut rig, &o("D;0"));
    feed(&mut rig, &command);
    feed(&mut rig, "\x1b[?1049h\x1b[Hfull screen\r\nprogram");
    feed(&mut rig, "\x1b[2;1Hsecond frame");
    feed(&mut rig, "\x1b[?1049l");
    feed(&mut rig, "back\r\n");
    (calls.get(), rows.get(), rig.publisher.seq() - seq)
}

#[test]
fn with_the_real_engine_work_per_call_does_not_depend_on_the_history_either() {
    let small = real_session_cost(50);
    let large = real_session_cost(4_000);
    // Eighty times the blocks (12,000 of them): the same reads, the same rows, the same
    // sequence numbers.
    assert_eq!(small, large);
    let (calls, rows, numbers) = large;
    assert!(numbers >= 26, "{numbers} sequence numbers");
    assert!(calls <= numbers * 40, "{calls} reads for {numbers} engine calls");
    assert!(rows <= 600, "{rows} rows read");
}
