//! Coalescing for slow subscribers (spec §6.4; required test 5 of WP M1-18).

use console_domain::BlockKind;
use console_protocol::pb;
use console_protocol::pb::document_op::Op;

use super::client::Client;
use super::{PublisherLimits, Stage, deltas_for, op_names, ops};

/// What a delta holds, without ids: sequence number, op names, and for each `rows` op its
/// first row, number of rows, and row count.
type Shape = (u64, Vec<&'static str>, Vec<(u64, usize, u64)>);

fn shape(delta: &pb::DocumentDelta) -> Shape {
    let rows = ops(delta)
        .into_iter()
        .filter_map(|op| match op {
            Op::Rows(rows) => Some((rows.first_row, rows.rows.len(), rows.row_count)),
            _ => None,
        })
        .collect();
    (delta.seq, ops(delta).into_iter().map(super::op_name).collect(), rows)
}

fn carries_rows(delta: &pb::DocumentDelta) -> bool {
    ops(delta).into_iter().any(|op| match op {
        Op::Rows(rows) => !rows.rows.is_empty(),
        Op::AltScreen(alt) => !alt.changed_rows.is_empty(),
        Op::BlockOpened(_) | Op::BlockChanged(_) | Op::BlockRemoved(_) => false,
        Op::ScrollBlockToTop(_) | Op::VerificationLost(_) => false,
    })
}

/// Runs a session of `steps` bursts of output with a fast subscriber, and with a second one
/// whose queue is full when `with_slow`. Returns the fast subscriber's deltas of the bursts,
/// and the stage with both clients.
fn session(steps: usize, with_slow: bool) -> (Vec<Shape>, Stage, Client, Option<Client>) {
    session_of(steps, with_slow, 50)
}

/// As [`session`], with a new block every `block_every` bursts.
fn session_of(
    steps: usize,
    with_slow: bool,
    block_every: usize,
) -> (Vec<Shape>, Stage, Client, Option<Client>) {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let mut fast = Client::new(1, stage.document(), 40);
    let mut slow = with_slow.then(|| Client::new(2, stage.document(), 30));
    let done = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(done, &["earlier output"]);
    stage.source.close(done);
    let mut active = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(active, &["$ make"]);
    match &mut slow {
        Some(slow) => stage.run(&mut [&mut fast, slow]),
        None => stage.run(&mut [&mut fast]),
    }
    let limit = stage.publisher.limits().max_pending_bytes_per_subscriber;
    let mut shapes = Vec::new();
    for step in 0..steps {
        stage.source.print(active, &[&format!("compiling crate {step}"), "   ok"]);
        if step % block_every == block_every - 1 {
            // A block ends and the next begins.
            stage.source.close(active);
            active = stage.source.open(BlockKind::GenericOutput, None);
        }
        if let Some(slow) = &slow {
            // Its connection does not drain: the transport reports a full queue.
            stage.publisher.set_backlog(slow.id, limit + 1);
        }
        stage.publish();
        shapes.extend(deltas_for(&stage.out, fast.id).into_iter().map(shape));
        fast.take(&mut stage.publisher, &mut stage.out);
        fast.deliver(&mut stage.publisher, usize::MAX);
        if let Some(slow) = &mut slow {
            let id = slow.id;
            let (mine, rest): (Vec<_>, Vec<_>) =
                stage.out.drain(..).partition(|message| message.subscriber() == id);
            slow.queue.extend(mine);
            stage.out = rest;
        }
    }
    (shapes, stage, fast, slow)
}

#[test]
fn a_slow_subscriber_gets_every_sequence_number_and_no_rows_and_converges_after_draining() {
    let (fast_shapes, mut stage, mut fast, slow) = session(300, true);
    let mut slow = slow.expect("the slow client");
    let sent: Vec<pb::DocumentDelta> = slow
        .queue
        .iter()
        .filter_map(|message| match message.body() {
            pb::server_frame::Body::DocumentDelta(delta) => Some(delta.clone()),
            _ => None,
        })
        .collect();
    // Every sequence number the fast subscriber got, in order, none with a row.
    let seqs: Vec<u64> = sent.iter().map(|delta| delta.seq).collect();
    assert_eq!(seqs, fast_shapes.iter().map(|shape| shape.0).collect::<Vec<_>>());
    assert_eq!(seqs.len(), 300);
    assert!(sent.iter().all(|delta| !carries_rows(delta)));
    assert!(op_names(&sent).iter().all(|name| ["changed", "opened"].contains(name)));
    assert_eq!(stage.publisher.stats().coalesced, 300, "one withheld patch per change");

    // Its queue drains. The next delta carries the latest rows of the block it shows, in one
    // `rows` op, and nothing of what happened in between.
    stage.publisher.set_backlog(slow.id, 0);
    assert_eq!(stage.publisher.next_deadline(), Some(stage.now));
    slow.deliver(&mut stage.publisher, usize::MAX);
    let before = slow.deltas.len();
    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    let drained: Vec<pb::DocumentDelta> =
        deltas_for(&stage.out, slow.id).into_iter().cloned().collect();
    // Six blocks got rows while it was slow: one `rows` op each, the newest block first.
    assert_eq!(op_names(&drained), ["rows"; 6]);
    let Op::Rows(newest) = ops(&drained[0])[0] else { panic!() };
    assert_eq!((newest.first_row, newest.rows.len(), newest.row_count), (0, 100, 100));
    assert_eq!(newest.rows[99].text, "   ok");
    assert_eq!(newest.base_revision, newest.revision);
    // The other subscriber gets the same sequence number, empty.
    let other = deltas_for(&stage.out, fast.id);
    assert_eq!((other.len(), other[0].ops.len(), other[0].seq), (1, 0, drained[0].seq));
    stage.settle(&mut [&mut fast, &mut slow]);
    assert!(slow.deltas.len() > before);
    stage.assert_converged(&mut slow);
    stage.assert_converged(&mut fast);
}

#[test]
fn a_slow_subscriber_does_not_change_what_another_one_is_sent() {
    let (alone, ..) = session(300, false);
    let (beside_slow, ..) = session(300, true);
    assert_eq!(alone.len(), 300);
    assert_eq!(alone, beside_slow, "count, order, and content of the fast subscriber's deltas");
    assert!(alone.iter().all(|shape| shape.1.contains(&"rows")));
}

#[test]
fn memory_for_a_slow_subscriber_does_not_grow_with_the_output() {
    let bound = 16 * 1024;
    let mut held = Vec::new();
    for steps in [100, 1_000, 4_000] {
        let (_, stage, _fast, slow) = session_of(steps, true, 5);
        let memory = stage.publisher.memory();
        let slow = slow.expect("the slow client");
        assert!(slow.queue.len() >= steps, "it was sent every sequence number");
        assert!(
            memory.largest_subscriber_bytes <= bound,
            "{} bytes for one subscriber after {steps} bursts",
            memory.largest_subscriber_bytes
        );
        assert!(memory.log_entries <= stage.publisher.limits().delta_log_len);
        assert!(memory.log_bytes <= stage.publisher.limits().delta_log_bytes + 64 * 1024);
        held.push((memory.largest_subscriber_bytes, memory.log_bytes));
    }
    // Four times the output and four times the blocks, and no more memory than the table of
    // dirty marks takes for one window (its capacity varies by a step of the hash table).
    assert!(held[2].0 <= held[1].0 + 1024, "{held:?}");
    assert!(held[2].0 <= 6 * 1024, "{held:?}");
}

#[test]
fn the_delta_log_stays_within_its_bounds() {
    let limits = PublisherLimits {
        delta_log_len: 100,
        delta_log_bytes: 4_000,
        ..PublisherLimits::default()
    };
    let mut stage = Stage::new(40, 8, limits);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    for n in 0..5_000 {
        stage.source.rewrite(block, 0, &["x"]);
        if n % 7 == 0 {
            stage.source.set_command(block, "y");
        }
        stage.publish();
        let memory = stage.publisher.memory();
        assert!(memory.log_entries <= 100);
        assert!(memory.log_bytes <= 4_000 + 4_096, "{} bytes", memory.log_bytes);
    }
    assert_eq!(stage.publisher.seq(), 5_001);
}

#[test]
fn the_dirty_marks_of_a_slow_subscriber_stay_within_its_window() {
    let limits = PublisherLimits { max_window_blocks: 4, ..PublisherLimits::default() };
    let mut stage = Stage::new(40, 8, limits);
    let mut client = Client::new(1, stage.document(), 40);
    stage.run(&mut [&mut client]);
    stage.publisher.set_backlog(client.id, usize::MAX / 2);
    // Thousands of blocks come and go through the window while its queue is full.
    for n in 0..3_000 {
        let block = stage.source.open(BlockKind::GenericOutput, None);
        stage.source.print(block, &[&format!("block {n}")]);
        stage.source.close(block);
        stage.publish();
        stage.out.clear();
    }
    let slow = stage.publisher.subscriber(client.id).expect("subscribed");
    assert!(slow.dirty.len() <= 4, "{} marks", slow.dirty.len());
    assert!(stage.publisher.memory().largest_subscriber_bytes <= 16 * 1024);
}

#[test]
fn a_slow_subscriber_learns_of_the_alt_screen_and_gets_its_rows_when_it_has_drained() {
    let mut stage = Stage::new(20, 4, PublisherLimits::default());
    let mut client = Client::new(1, stage.document(), 20);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(block, &["$ top"]);
    stage.run(&mut [&mut client]);
    stage.publisher.set_backlog(client.id, usize::MAX / 2);
    stage.source.enter_alt(&["load 0.1", "tasks 80"]);
    stage.publish();
    stage.source.draw_alt(&["load 0.7", "tasks 81"]);
    stage.publish();
    let sent: Vec<pb::DocumentDelta> =
        deltas_for(&stage.out, client.id).into_iter().cloned().collect();
    assert_eq!(op_names(&sent), ["alt", "alt"]);
    assert!(sent.iter().all(|delta| !carries_rows(delta)));
    client.queue.extend(stage.out.drain(..));
    client.deliver(&mut stage.publisher, usize::MAX);
    assert_eq!(client.view.alt_screen().map(|alt| alt.grid[0].text.clone()), Some(String::new()));
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
    assert_eq!(
        client.view.alt_screen().map(|alt| alt.grid[0].text.clone()),
        Some("load 0.7".into())
    );
}
