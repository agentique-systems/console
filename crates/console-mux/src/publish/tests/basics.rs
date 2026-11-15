//! Widths, windows, the debounce, the cursor, the alt screen, scrolling, removal
//! (required tests 2, 6, 7, 8 of WP M1-18).

use std::time::Duration;

use console_domain::{BlockKind, Timestamp};
use console_protocol::pb;
use console_protocol::pb::document_op::Op;

use super::client::Client;
use super::{PublisherLimits, Rig, Stage, deltas_for, o, op_names, ops};

fn texts(client: &Client, block: console_domain::BlockId, rows: u64) -> Vec<String> {
    (0..rows)
        .map(|row| client.view.row(block, row).map_or("<none>".to_owned(), |row| row.text.clone()))
        .collect()
}

// ---- 2. widths -----------------------------------------------------------------------

#[test]
fn two_subscribers_see_closed_blocks_at_their_widths_and_the_active_block_at_pty_width() {
    let mut rig = Rig::new(30, 8, PublisherLimits::default());
    let mut narrow = Client::new(1, rig.document(), 20);
    let mut wide = Client::new(2, rig.document(), 40);
    let line = "0123456789".repeat(6);
    rig.feed([o("A"), "$ ".into(), o("B"), "one\r\n".into(), o("C")].concat());
    rig.feed(format!("{line}\r\n"));
    rig.feed([o("D;0"), o("A"), "$ ".into(), o("B"), "two\r\n".into(), o("C")].concat());
    rig.feed(&line);
    rig.settle(&mut [&mut narrow, &mut wide]);
    rig.assert_converged(&mut narrow);
    rig.assert_converged(&mut wide);

    let blocks: Vec<_> =
        rig.engine.document().blocks().map(|entry| entry.envelope.clone()).collect();
    let closed = blocks.iter().find(|b| b.kind == BlockKind::TerminalOutput).expect("an output");
    let active = blocks.iter().rev().find(|b| b.kind == BlockKind::TerminalOutput).expect("one");
    assert!(closed.lifecycle.is_closed() && !active.lifecycle.is_closed());
    // The same 60 cells: three rows of 20, two of 40 (the second one 20 cells long).
    assert_eq!(narrow.view.block(closed.id).map(|b| b.row_count), Some(3));
    assert_eq!(wide.view.block(closed.id).map(|b| b.row_count), Some(2));
    // The active block is at the PTY's 30 columns for both.
    assert_eq!(narrow.view.block(active.id).map(|b| b.row_count), Some(2));
    assert_eq!(wide.view.block(active.id).map(|b| b.row_count), Some(2));
    assert_eq!(texts(&narrow, active.id, 2), [&line[..30], &line[30..]]);
    assert_eq!(texts(&wide, active.id, 2), [&line[..30], &line[30..]]);

    // The PTY gets wider: the active block is laid out anew for both, closed blocks stay.
    rig.resize(60, 8);
    rig.settle(&mut [&mut narrow, &mut wide]);
    rig.assert_converged(&mut narrow);
    rig.assert_converged(&mut wide);
    assert_eq!(narrow.view.block(active.id).map(|b| b.row_count), Some(1));
    assert_eq!(texts(&wide, active.id, 1), [line.as_str()]);
    assert_eq!(narrow.view.block(closed.id).map(|b| b.row_count), Some(3));
    assert_eq!(wide.view.block(closed.id).map(|b| b.row_count), Some(2));

    // The command ends: now the block is laid out for each subscriber's own width.
    rig.feed(["\r\n".into(), o("D;0")].concat());
    rig.settle(&mut [&mut narrow, &mut wide]);
    rig.assert_converged(&mut narrow);
    rig.assert_converged(&mut wide);
    assert_eq!(narrow.view.block(active.id).map(|b| b.row_count), Some(3));
    assert_eq!(wide.view.block(active.id).map(|b| b.row_count), Some(2));
}

#[test]
fn a_width_above_the_widest_screen_is_served_at_the_widest_and_zero_is_refused() {
    let mut stage = Stage::new(30, 8, PublisherLimits::default());
    let line = "x".repeat(2_500);
    stage.source.seed(BlockKind::GenericOutput, &[&line], true);
    let mut client = Client::new(1, stage.document(), 5_000);
    stage.run(&mut [&mut client]);
    stage.assert_converged(&mut client);
    let block = stage.source.ids()[0];
    assert_eq!(client.view.block(block).map(|b| b.row_count), Some(3), "1,000 columns");

    let request = stage.subscribe_request(0, 0, 4);
    let refused = stage.publisher.subscribe(
        &mut stage.source,
        super::SubscriberId(9),
        1,
        &request,
        stage.now,
        &mut stage.out,
    );
    assert_eq!(refused, Err(super::super::PublishError::InvalidCols));
    assert!(stage.out.is_empty());
}

// ---- 6. windows ------------------------------------------------------------------------

#[test]
fn blocks_outside_the_window_get_metadata_only_and_the_tail_follows_new_blocks() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let outer = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(outer, &["outer"]);
    stage.publish();
    // A window of the newest block only.
    let id = super::SubscriberId(1);
    let request = stage.subscribe_request(0, 40, 1);
    stage
        .publisher
        .subscribe(&mut stage.source, id, 1, &request, stage.now, &mut stage.out)
        .unwrap();
    stage.out.clear();

    // The only block is the newest: its changes come as rows.
    stage.source.print(outer, &["more"]);
    stage.publish();
    let sent: Vec<_> = deltas_for(&stage.out, id).into_iter().cloned().collect();
    assert_eq!(op_names(&sent), ["rows"]);
    stage.out.clear();

    // A newer block opens: it is in the window (with its rows), the older one no longer is.
    let inner = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(inner, &["inner"]);
    stage.source.print(outer, &["again"]);
    stage.publish();
    let sent: Vec<_> = deltas_for(&stage.out, id).into_iter().cloned().collect();
    assert_eq!(op_names(&sent), ["opened", "rows", "changed"]);
    let Op::Rows(rows) = ops(&sent[0])[1] else { panic!() };
    assert_eq!(rows.block_id, inner.to_bytes());
    assert_eq!(rows.rows.len(), 1);
    let Op::BlockChanged(info) = ops(&sent[0])[2] else { panic!() };
    assert_eq!((info.block_id.as_slice(), info.row_count), (&outer.to_bytes()[..], 3));
    stage.out.clear();

    // The window moves to a fixed range that holds the older block: nothing is sent for the
    // move, and from then on the older block gets rows and the newer one metadata.
    let window = pb::ViewportWindow {
        first_block: outer.to_bytes().to_vec(),
        last_block: outer.to_bytes().to_vec(),
        ..Default::default()
    };
    let request = pb::DocumentSetWindowRequest {
        document_id: stage.document().to_bytes().to_vec(),
        window: Some(window),
        cols: 40,
    };
    stage
        .publisher
        .set_window(&mut stage.source, id, 2, &request, stage.now, &mut stage.out)
        .unwrap();
    assert_eq!(stage.out.len(), 1, "the reply and nothing else");
    assert!(deltas_for(&stage.out, id).is_empty());
    stage.out.clear();
    stage.source.print(outer, &["outer 4"]);
    stage.source.print(inner, &["inner 2"]);
    stage.publish();
    let sent: Vec<_> = deltas_for(&stage.out, id).into_iter().cloned().collect();
    assert_eq!(op_names(&sent), ["rows", "changed"]);
    let Op::Rows(rows) = ops(&sent[0])[0] else { panic!() };
    assert_eq!(
        (rows.block_id.as_slice(), rows.first_row, rows.row_count),
        (&outer.to_bytes()[..], 3, 4)
    );
}

#[test]
fn a_window_larger_than_the_limit_is_clamped_to_its_last_blocks() {
    let limits = PublisherLimits { max_window_blocks: 2, ..PublisherLimits::default() };
    let mut stage = Stage::new(40, 8, limits);
    let blocks: Vec<_> =
        (0..4).map(|_| stage.source.open(BlockKind::GenericOutput, None)).collect();
    stage.publish();
    let id = super::SubscriberId(1);
    // The tail is clamped to two blocks, although ten were asked for.
    let request = stage.subscribe_request(0, 40, 10);
    stage
        .publisher
        .subscribe(&mut stage.source, id, 1, &request, stage.now, &mut stage.out)
        .unwrap();
    stage.out.clear();
    for block in &blocks {
        stage.source.print(*block, &["x"]);
    }
    stage.publish();
    let sent: Vec<_> = deltas_for(&stage.out, id).into_iter().cloned().collect();
    assert_eq!(op_names(&sent), ["changed", "changed", "rows", "rows"]);
    stage.out.clear();

    // A range over all four blocks keeps its last two; a reversed range selects nothing. An
    // end the document does not hold is resolved: the range keeps its other end and reaches
    // two blocks from it, and with neither end it is the newest two blocks.
    let mut window = |first: console_domain::BlockId, last: console_domain::BlockId| {
        let request = pb::DocumentSetWindowRequest {
            document_id: stage.document().to_bytes().to_vec(),
            window: Some(pb::ViewportWindow {
                first_block: first.to_bytes().to_vec(),
                last_block: last.to_bytes().to_vec(),
                ..Default::default()
            }),
            cols: 40,
        };
        stage
            .publisher
            .set_window(&mut stage.source, id, 2, &request, stage.now, &mut stage.out)
            .unwrap();
        stage.out.clear();
        for block in &blocks {
            stage.source.print(*block, &["y"]);
        }
        stage.publish();
        let sent: Vec<_> = deltas_for(&stage.out, id).into_iter().cloned().collect();
        stage.out.clear();
        op_names(&sent)
    };
    assert_eq!(window(blocks[0], blocks[3]), ["changed", "changed", "rows", "rows"]);
    assert_eq!(window(blocks[0], blocks[1]), ["rows", "rows", "changed", "changed"]);
    assert_eq!(window(blocks[3], blocks[0]), ["changed"; 4]);
    let unknown = console_domain::BlockId::new;
    assert_eq!(window(blocks[0], unknown()), ["rows", "rows", "changed", "changed"]);
    assert_eq!(window(blocks[1], unknown()), ["changed", "rows", "rows", "changed"]);
    assert_eq!(window(unknown(), blocks[2]), ["changed", "rows", "rows", "changed"]);
    assert_eq!(window(unknown(), blocks[0]), ["rows", "changed", "changed", "changed"]);
    assert_eq!(window(unknown(), unknown()), ["changed", "changed", "rows", "rows"]);
}

#[test]
fn a_view_that_scrolls_back_moves_its_window_and_still_converges() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let mut client = Client::new(1, stage.document(), 40);
    let mut last = None;
    for n in 0..60 {
        let block = stage.source.open(BlockKind::GenericOutput, None);
        stage.source.print(block, &[&format!("block {n}"), "second line"]);
        if let Some(previous) = last.replace(block) {
            stage.source.close(previous);
        }
        stage.run(&mut [&mut client]);
    }
    stage.assert_converged(&mut client);
    // Up to the first blocks: the window becomes a fixed range there.
    client.view.scroll_to_offset(0);
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
    let first = stage.source.ids()[0];
    assert_eq!(texts(&client, first, 2), ["block 0", "second line"]);
    // Output goes on at the end, outside the window.
    let active = last.expect("a block");
    stage.source.print(active, &["tail output"]);
    stage.publish();
    let sent: Vec<_> = deltas_for(&stage.out, client.id).into_iter().cloned().collect();
    assert_eq!(op_names(&sent), ["changed"]);
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
}

// ---- 7. the width debounce -------------------------------------------------------------

#[test]
fn many_width_changes_inside_the_debounce_interval_cause_one_relayout() {
    let limits = PublisherLimits {
        width_change_debounce: Duration::from_millis(100),
        ..PublisherLimits::default()
    };
    let mut stage = Stage::new(40, 8, limits);
    let long = "0123456789".repeat(10);
    let wrapped = stage.source.seed(BlockKind::GenericOutput, &[&long], true);
    let short = stage.source.seed(BlockKind::GenericOutput, &["short"], true);
    let mut client = Client::new(1, stage.document(), 50);
    stage.run(&mut [&mut client]);
    stage.assert_converged(&mut client);
    assert_eq!(client.view.block(wrapped).map(|b| b.row_count), Some(2));
    assert_eq!(stage.publisher.next_deadline(), None);
    let before = stage.publisher.stats();

    // A drag: a new width every 10 ms.
    let sent = client.deltas.len();
    for (step, cols) in [48u32, 45, 41, 36, 30, 25].into_iter().enumerate() {
        stage.now = Timestamp(2_000 + 10 * step as u64);
        client.set_cols(cols);
        client.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
        // Each change moves the deadline; nothing is laid out, and the row requests at the
        // new width wait.
        assert_eq!(stage.publisher.next_deadline(), Some(Timestamp(stage.now.0 + 100)));
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        client.take(&mut stage.publisher, &mut stage.out);
        client.deliver(&mut stage.publisher, usize::MAX);
    }
    assert_eq!(client.deltas.len(), sent, "no delta during the drag");
    assert!(
        client.responses.iter().all(|(request, ..)| request.cols == 50),
        "no rows at a passing width"
    );
    assert_eq!(stage.publisher.stats().relayouts, before.relayouts);
    // Just before the deadline nothing happens; at the deadline the last width takes effect.
    stage.publisher.tick(&mut stage.source, Timestamp(2_149), &mut stage.out);
    assert_eq!(stage.publisher.stats().relayouts, before.relayouts);
    stage.out.clear();
    stage.now = Timestamp(2_150);
    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    assert_eq!(stage.publisher.stats().relayouts, before.relayouts + 1);
    stage.settle(&mut [&mut client]);

    // One `block_changed` for the block whose row count changed, none for the other.
    let changed: Vec<_> = client
        .deltas
        .iter()
        .flat_map(|delta| ops(delta))
        .filter_map(|op| match op {
            Op::BlockChanged(info) => Some((info.block_id.clone(), info.row_count)),
            _ => None,
        })
        .collect();
    assert_eq!(changed, [(wrapped.to_bytes().to_vec(), 4)]);
    stage.assert_converged(&mut client);
    assert_eq!(client.view.block(short).map(|b| b.row_count), Some(1));
    assert_eq!(texts(&client, wrapped, 4)[3], &long[75..]);
}

#[test]
fn a_row_request_at_the_new_width_waits_for_the_debounce() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let long = "0123456789".repeat(10);
    let block = stage.source.seed(BlockKind::GenericOutput, &[&long], true);
    let mut client = Client::new(1, stage.document(), 50);
    stage.run(&mut [&mut client]);
    let document = stage.document().to_bytes().to_vec();
    let set_window = pb::DocumentSetWindowRequest {
        document_id: document.clone(),
        window: Some(pb::ViewportWindow {
            follow_tail: true,
            tail_blocks: 8,
            ..Default::default()
        }),
        cols: 20,
    };
    stage
        .publisher
        .set_window(&mut stage.source, client.id, 7, &set_window, stage.now, &mut stage.out)
        .unwrap();
    stage.out.clear();
    let fetch = |cols| pb::BlockRowsRequest {
        document_id: document.clone(),
        block_id: block.to_bytes().to_vec(),
        first_row: 0,
        max_rows: 10,
        cols,
    };
    // The old width is still served at once; the new one waits; any other is refused.
    stage
        .publisher
        .fetch_rows(&mut stage.source, client.id, 8, &fetch(50), stage.now, &mut stage.out)
        .unwrap();
    assert_eq!(stage.out.len(), 1);
    stage.out.clear();
    stage
        .publisher
        .fetch_rows(&mut stage.source, client.id, 9, &fetch(20), stage.now, &mut stage.out)
        .unwrap();
    assert!(stage.out.is_empty(), "no index is built for a width that may not last");
    let other = stage.publisher.fetch_rows(
        &mut stage.source,
        client.id,
        10,
        &fetch(33),
        stage.now,
        &mut stage.out,
    );
    assert_eq!(other, Err(super::super::PublishError::WidthMismatch));

    let due = stage.publisher.next_deadline().expect("the debounce deadline");
    stage.publisher.tick(&mut stage.source, due, &mut stage.out);
    let reply = stage.out.iter().find_map(|message| match message {
        super::Outbound::Reply {
            request_id: 9,
            body: pb::server_frame::Body::BlockRows(rows),
            ..
        } => Some(rows),
        _ => None,
    });
    let reply = reply.expect("the waiting request is answered when the width takes effect");
    assert_eq!((reply.row_count, reply.rows.len()), (5, 5));
    assert_eq!(reply.rows[0].text, &long[..20]);
}

// ---- 8. cursor, alt screen, scrolling, removal ----------------------------------------

#[test]
fn exactly_one_block_holds_the_cursor_and_the_one_that_loses_it_is_told() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let mut inside = Client::new(1, stage.document(), 40);
    // A second view whose window holds nothing.
    let mut outside = Client::new(2, stage.document(), 40);
    let first = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(first, &["one"]);
    stage.source.cursor_at(first, 0, 3);
    stage.run(&mut [&mut inside, &mut outside]);
    let empty = pb::DocumentSetWindowRequest {
        document_id: stage.document().to_bytes().to_vec(),
        window: Some(pb::ViewportWindow::default()),
        cols: 40,
    };
    stage
        .publisher
        .set_window(&mut stage.source, outside.id, 5, &empty, stage.now, &mut stage.out)
        .unwrap();
    stage.settle(&mut [&mut inside, &mut outside]);
    for client in [&mut inside, &mut outside] {
        stage.assert_converged(client);
        assert_eq!(client.view.cursor_block(), Some(first));
    }

    // The cursor moves within the block without any event.
    stage.source.cursor_at(first, 0, 1);
    stage.run(&mut [&mut inside, &mut outside]);
    assert_eq!(inside.view.cursor(first).map(|c| c.col), Some(1));
    assert_eq!(outside.view.cursor(first).map(|c| c.col), Some(1));
    assert_eq!(op_names(&outside.deltas[outside.deltas.len() - 1..]), ["changed"]);

    // A second block takes it: the first gets an op without a cursor.
    let second = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(second, &["two"]);
    stage.source.cursor_at(second, 0, 3);
    stage.publish();
    for client in [&inside, &outside] {
        let sent = deltas_for(&stage.out, client.id);
        let cursors: Vec<(Vec<u8>, bool)> = sent
            .iter()
            .flat_map(|delta| ops(delta))
            .filter_map(|op| match op {
                Op::BlockOpened(opened) => {
                    opened.block.as_ref().map(|b| (b.block_id.clone(), b.cursor.is_some()))
                }
                Op::BlockChanged(info) => Some((info.block_id.clone(), info.cursor.is_some())),
                Op::Rows(rows) => Some((rows.block_id.clone(), rows.cursor.is_some())),
                _ => None,
            })
            .collect();
        assert!(cursors.contains(&(first.to_bytes().to_vec(), false)), "{cursors:?}");
        assert!(cursors.iter().filter(|(_, holds)| *holds).all(|(id, _)| *id == second.to_bytes()));
    }
    stage.settle(&mut [&mut inside, &mut outside]);
    for client in [&mut inside, &mut outside] {
        stage.assert_converged(client);
        assert_eq!(client.view.cursor(first), None);
    }

    // The block that holds it closes: nobody holds it.
    stage.source.close(second);
    stage.run(&mut [&mut inside, &mut outside]);
    for client in [&mut inside, &mut outside] {
        stage.assert_converged(client);
        assert_eq!(client.view.cursor_block(), None);
    }
}

#[test]
fn the_alt_screen_is_sent_on_enter_change_and_leave_and_to_a_subscriber_that_joins() {
    let mut stage = Stage::new(20, 4, PublisherLimits::default());
    let mut early = Client::new(1, stage.document(), 20);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(block, &["$ vim"]);
    stage.run(&mut [&mut early]);

    stage.source.enter_alt(&["~ file", "~"]);
    stage.publish();
    let sent = deltas_for(&stage.out, early.id);
    let Op::AltScreen(alt) = ops(sent[0])[0] else { panic!("{:?}", ops(sent[0])) };
    assert!(alt.active);
    assert_eq!((alt.cols, alt.rows, alt.first_row, alt.changed_rows.len()), (20, 4, 0, 4));
    stage.settle(&mut [&mut early]);
    stage.assert_converged(&mut early);

    // Someone joins while it is shown: the last page of the snapshot carries it in full.
    let mut late = Client::new(2, stage.document(), 20);
    stage.settle(&mut [&mut early, &mut late]);
    assert_eq!(late.deltas.len(), 0, "the snapshot alone brought it");
    stage.assert_converged(&mut late);
    assert_eq!(late.view.alt_screen().map(|alt| alt.grid[0].text.clone()), Some("~ file".into()));

    stage.source.draw_alt(&["~ file", "~", "", "-- INSERT --"]);
    stage.run(&mut [&mut early, &mut late]);
    stage.assert_converged(&mut early);
    stage.assert_converged(&mut late);

    // Someone resumes from before the alt screen: the replay conveys it.
    let mut resumed = Client::new(3, stage.document(), 20);
    let request = stage.subscribe_request(1, 20, 4);
    stage
        .publisher
        .subscribe(&mut stage.source, resumed.id, 1, &request, stage.now, &mut stage.out)
        .unwrap();
    let replayed: Vec<_> = deltas_for(&stage.out, resumed.id).into_iter().cloned().collect();
    resumed.take(&mut stage.publisher, &mut stage.out);
    assert!(op_names(&replayed).contains(&"alt"), "{:?}", op_names(&replayed));
    let full = replayed.iter().flat_map(|delta| ops(delta)).find_map(|op| match op {
        Op::AltScreen(alt) => Some(alt.changed_rows.len()),
        _ => None,
    });
    assert_eq!(full, Some(4));

    stage.source.leave_alt();
    stage.source.cursor_at(block, 0, 5);
    stage.publish();
    let sent = deltas_for(&stage.out, early.id);
    assert!(ops(sent[0]).iter().any(|op| matches!(op, Op::AltScreen(alt) if !alt.active)));
    stage.settle(&mut [&mut early, &mut late]);
    for client in [&mut early, &mut late] {
        stage.assert_converged(client);
        assert!(client.view.alt_screen().is_none());
        assert_eq!(client.view.cursor_block(), Some(block));
    }
}

#[test]
fn an_alt_screen_larger_than_a_delta_is_sent_in_parts() {
    let limits = PublisherLimits { max_rows_per_delta: 3, ..PublisherLimits::default() };
    let mut stage = Stage::new(20, 10, limits);
    let mut client = Client::new(1, stage.document(), 20);
    stage.run(&mut [&mut client]);
    let lines: Vec<String> = (0..10).map(|row| format!("row {row}")).collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    stage.source.enter_alt(&lines);
    stage.run(&mut [&mut client]);
    let parts: Vec<(u32, usize)> = client
        .deltas
        .iter()
        .flat_map(|delta| ops(delta))
        .filter_map(|op| match op {
            Op::AltScreen(alt) => Some((alt.first_row, alt.changed_rows.len())),
            _ => None,
        })
        .collect();
    assert_eq!(parts, [(0, 3), (3, 3), (6, 3), (9, 1)]);
    stage.assert_converged(&mut client);
}

#[test]
fn scroll_to_top_and_removal_reach_every_subscriber() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let mut client = Client::new(1, stage.document(), 40);
    let first = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(first, &["old output"]);
    stage.source.close(first);
    let second = stage.source.open(BlockKind::Prompt, None);
    stage.source.print(second, &["$ "]);
    stage.run(&mut [&mut client]);

    // `clear` at the prompt.
    stage.source.events.push(console_blocks::engine::EngineEvent {
        revision: 0,
        kind: console_blocks::engine::EventKind::ScrollBlockToTop { id: second },
    });
    stage.publish();
    let sent = deltas_for(&stage.out, client.id);
    assert_eq!(sent.len(), 1);
    assert_eq!(ops(sent[0]), [&Op::ScrollBlockToTop(second.to_bytes().to_vec())]);
    stage.settle(&mut [&mut client]);

    // A retention policy removes the first block.
    stage.source.remove(first);
    stage.publisher.on_blocks_removed(&mut stage.source, &[first], stage.now, &mut stage.out);
    let sent = deltas_for(&stage.out, client.id);
    assert_eq!(sent.len(), 1);
    assert_eq!(ops(sent[0]), [&Op::BlockRemoved(first.to_bytes().to_vec())]);
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
    assert_eq!(client.view.block_count(), 1);
    assert_eq!(stage.publisher.stats().resyncs, 0);

    // Someone who resumes from before the removal is told too.
    let resumed = Client::new(2, stage.document(), 40);
    let request = stage.subscribe_request(1, 40, 4);
    stage
        .publisher
        .subscribe(&mut stage.source, resumed.id, 1, &request, stage.now, &mut stage.out)
        .unwrap();
    let replayed: Vec<_> = deltas_for(&stage.out, resumed.id).into_iter().cloned().collect();
    assert!(op_names(&replayed).contains(&"removed"));
    assert!(op_names(&replayed).contains(&"scroll"));
}

#[test]
fn a_removal_that_was_not_reported_ends_in_a_snapshot_for_everyone() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let mut client = Client::new(1, stage.document(), 40);
    let first = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(first, &["old"]);
    stage.source.close(first);
    let second = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(second, &["new"]);
    stage.run(&mut [&mut client]);
    let pages = client.pages;
    stage.source.remove(first);
    stage.source.print(second, &["more"]);
    stage.run(&mut [&mut client]);
    assert_eq!(stage.publisher.stats().resyncs, 1);
    assert!(client.pages > pages, "a new snapshot under the subscribe request");
    stage.assert_converged(&mut client);
    assert_eq!(client.view.block_count(), 1);
}

// ---- row patches -----------------------------------------------------------------------

#[test]
fn a_small_change_patches_and_a_large_one_keeps_the_held_rows_and_sends_the_last_ones() {
    let limits = PublisherLimits { max_rows_per_delta: 4, ..PublisherLimits::default() };
    let mut stage = Stage::new(40, 8, limits);
    let mut client = Client::new(1, stage.document(), 40);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(block, &["one", "two", "three"]);
    stage.run(&mut [&mut client]);
    stage.assert_converged(&mut client);
    let revision = client.view.block(block).map(|b| b.revision).expect("the block");

    // One more line: a patch on the revision the client holds, from the first changed row.
    stage.source.print(block, &["four"]);
    stage.publish();
    let sent = deltas_for(&stage.out, client.id);
    let Op::Rows(rows) = ops(sent[0])[0] else { panic!() };
    assert_eq!(rows.base_revision, revision);
    assert!(rows.revision > revision);
    assert_eq!((rows.first_row, rows.rows.len(), rows.row_count), (3, 1, 4));
    let revision = rows.revision;
    stage.settle(&mut [&mut client]);
    assert_eq!(texts(&client, block, 4), ["one", "two", "three", "four"], "nothing was dropped");

    // Ten more: more than a delta carries. A patch without rows cuts the block at the
    // first changed row (the client keeps the four rows above it), and the last four rows
    // follow on the new revision; the client fetches the rows between.
    let lines: Vec<String> = (5..15).map(|n| format!("line {n}")).collect();
    stage.source.print(block, &lines.iter().map(String::as_str).collect::<Vec<_>>());
    stage.publish();
    let sent = deltas_for(&stage.out, client.id);
    assert_eq!(sent.len(), 1, "rows are never split over several deltas");
    let [Op::Rows(cut), Op::Rows(rows)] = ops(sent[0])[..] else { panic!("{sent:?}") };
    assert_eq!(
        (cut.base_revision, cut.first_row, cut.rows.len(), cut.row_count),
        (revision, 4, 0, 4)
    );
    assert!(rows.revision > revision && cut.revision == rows.revision);
    assert_eq!(rows.base_revision, rows.revision);
    assert_eq!((rows.first_row, rows.rows.len(), rows.row_count), (10, 4, 14));
    client.take(&mut stage.publisher, &mut stage.out);
    client.deliver(&mut stage.publisher, usize::MAX);
    assert_eq!(texts(&client, block, 4), ["one", "two", "three", "four"], "the held rows stay");
    assert_eq!(texts(&client, block, 14)[13], "line 14");
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
}

#[test]
fn rows_that_change_more_often_than_the_revision_can_count_are_still_dropped() {
    let limits = PublisherLimits { max_rows_per_delta: 2, ..PublisherLimits::default() };
    let mut stage = Stage::new(30, 8, limits);
    // One resize can be counted between two changes of the block itself; the next cannot.
    stage.publisher.local_max = 1;
    let mut inside = Client::new(1, stage.document(), 40);
    let mut outside = Client::new(2, stage.document(), 40);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    let line = "0123456789".repeat(9);
    stage.source.print(block, &[&line, &line, "end"]);
    stage.run(&mut [&mut inside, &mut outside]);
    let empty = pb::DocumentSetWindowRequest {
        document_id: stage.document().to_bytes().to_vec(),
        window: Some(pb::ViewportWindow::default()),
        cols: 40,
    };
    stage
        .publisher
        .set_window(&mut stage.source, outside.id, 5, &empty, stage.now, &mut stage.out)
        .unwrap();
    stage.settle(&mut [&mut inside, &mut outside]);

    let before = inside.view.block(block).map(|b| b.revision).expect("the block");
    let mut revisions = Vec::new();
    for cols in [45u16, 18, 90, 30, 45] {
        // The PTY is resized: every row of the open block moves, and the block itself is
        // untouched.
        stage.source.resize(cols, 8);
        stage.run(&mut [&mut inside, &mut outside]);
        for client in [&mut inside, &mut outside] {
            stage.assert_converged(client);
        }
        revisions.push(inside.view.block(block).map(|b| b.revision).expect("the block"));
    }
    assert!(before < revisions[0], "the first resize is counted: {revisions:?}");
    assert_eq!(revisions, [revisions[0]; 5], "the counter is at its end: {revisions:?}");
    // Output raises the revision again.
    stage.source.print(block, &["more"]);
    stage.run(&mut [&mut inside, &mut outside]);
    assert!(inside.view.block(block).map(|b| b.revision) > Some(revisions[4]));
    for client in [&mut inside, &mut outside] {
        stage.assert_converged(client);
    }
}

// ---- found by the oracle property -------------------------------------------------------

#[test]
fn rows_laid_out_for_the_old_width_never_stay_with_a_client_that_resized() {
    let mut stage = Stage::new(31, 8, PublisherLimits::default());
    let mut client = Client::new(1, stage.document(), 31);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(block, &["$ build"]);
    stage.run(&mut [&mut client]);
    stage.assert_converged(&mut client);

    // The pane is resized; its request is still on its way. Meanwhile the block gets a line
    // of 62 cells and closes: two rows at 31 columns, and two (55 + 7) at 55.
    client.set_cols(55);
    let line = "0123456789".repeat(6) + "ab";
    stage.source.rewrite(block, 0, &[&line]);
    stage.source.close(block);
    stage.publish();
    let sent: Vec<_> = deltas_for(&stage.out, client.id).into_iter().cloned().collect();
    // Its rows are sent, laid out for the width the publisher knows, and they say so
    // (contract C-1.4). The block's metadata is in the same delta.
    assert_eq!(op_names(&sent), ["rows", "changed"]);
    let Op::Rows(rows) = ops(&sent[0])[0] else { panic!() };
    assert_eq!((rows.cols, rows.rows.len(), rows.row_count), (31, 2, 2));
    assert_eq!(rows.rows[0].text, &line[..31]);
    // The client is 55 columns wide by now. It discards rows laid out for 31 and fetches at
    // its own width. Nothing else would tell it: the row count is the same at both widths,
    // so a client that kept them would show the block wrapped at 31 for good.
    client.take(&mut stage.publisher, &mut stage.out);
    client.deliver(&mut stage.publisher, usize::MAX);
    assert_eq!(client.discarded_rows(), 1);
    assert_eq!(texts(&client, block, 2), ["<none>", "<none>"]);
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
    assert_eq!(texts(&client, block, 2), [&line[..55], &line[55..]]);

    // Once its width has taken effect, a block that closes arrives with its rows, wrapped
    // lines included, and the client keeps them: a finished command is never blank.
    let next = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(next, &[&line]);
    stage.source.close(next);
    stage.publish();
    let sent: Vec<_> = deltas_for(&stage.out, client.id).into_iter().cloned().collect();
    assert_eq!(op_names(&sent), ["opened", "rows"]);
    let Op::Rows(rows) = ops(&sent[0])[1] else { panic!() };
    assert_eq!((rows.cols, rows.rows.len()), (55, 2));
    client.take(&mut stage.publisher, &mut stage.out);
    client.deliver(&mut stage.publisher, usize::MAX);
    assert_eq!(client.discarded_rows(), 1);
    assert_eq!(texts(&client, next, 2), [&line[..55], &line[55..]]);
    assert!(client.fetches.is_empty(), "no row request was needed");
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
}

#[test]
fn a_client_that_resumes_in_the_middle_of_an_alt_screen_gets_all_of_it_again() {
    let limits = PublisherLimits { max_rows_per_delta: 1, ..PublisherLimits::default() };
    let mut stage = Stage::new(20, 4, limits);
    let mut client = Client::new(1, stage.document(), 20);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(block, &["$ vim"]);
    stage.run(&mut [&mut client]);
    stage.source.enter_alt(&["one", "two", "three", "four"]);
    stage.run(&mut [&mut client]);
    stage.assert_converged(&mut client);

    // The screen changes; one row per delta. The client applies the first and loses its
    // connection: it holds one new row and three old ones.
    stage.source.draw_alt(&["ONE", "TWO", "THREE", "FOUR"]);
    stage.publish();
    client.take(&mut stage.publisher, &mut stage.out);
    assert_eq!(client.deliver(&mut stage.publisher, 1), 1);
    let held: Vec<String> =
        client.view.alt_screen().expect("shown").grid.iter().map(|row| row.text.clone()).collect();
    assert_eq!(held, ["ONE", "two", "three", "four"]);
    client.reconnect(&mut stage.publisher, 2);
    stage.settle(&mut [&mut client]);
    assert_eq!(stage.publisher.stats().replays, 1);
    stage.assert_converged(&mut client);
}

// ---- contract C-1.4: what is in effect ----------------------------------------------------

#[test]
fn the_window_response_says_what_is_in_effect_after_clamping() {
    let limits = PublisherLimits { max_window_blocks: 3, ..PublisherLimits::default() };
    let mut stage = Stage::new(40, 8, limits);
    let blocks: Vec<_> =
        (0..6).map(|_| stage.source.seed(BlockKind::GenericOutput, &["x"], true)).collect();
    stage.publish();
    let id = super::SubscriberId(1);
    let request = stage.subscribe_request(0, 40, 2);
    stage
        .publisher
        .subscribe(&mut stage.source, id, 1, &request, stage.now, &mut stage.out)
        .unwrap();
    let mut ask = |window: Option<pb::ViewportWindow>, cols: u32| {
        let request = pb::DocumentSetWindowRequest {
            document_id: stage.document().to_bytes().to_vec(),
            window,
            cols,
        };
        stage.out.clear();
        stage.publisher.set_window(
            &mut stage.source,
            id,
            2,
            &request,
            stage.now,
            &mut stage.out,
        )?;
        let reply = stage.out.iter().find_map(|message| match message {
            super::Outbound::Reply {
                request_id: 2,
                body: pb::server_frame::Body::DocumentSetWindow(response),
                ..
            } => Some(response.clone()),
            _ => None,
        });
        let reply = reply.expect("the response");
        Ok((reply.window.expect("the window in effect"), reply.cols))
    };
    let range =
        |first: console_domain::BlockId, last: console_domain::BlockId| pb::ViewportWindow {
            first_block: first.to_bytes().to_vec(),
            last_block: last.to_bytes().to_vec(),
            ..Default::default()
        };
    let tail = |blocks: u32| pb::ViewportWindow {
        follow_tail: true,
        tail_blocks: blocks,
        ..Default::default()
    };

    // A tail within the limit, and one beyond it.
    assert_eq!(ask(Some(tail(2)), 40), Ok((tail(2), 40)));
    assert_eq!(ask(Some(tail(u32::MAX)), 40), Ok((tail(3), 40)));
    // A range within the limit; one beyond it keeps its last three blocks.
    assert_eq!(ask(Some(range(blocks[1], blocks[2])), 40), Ok((range(blocks[1], blocks[2]), 40)));
    assert_eq!(ask(Some(range(blocks[0], blocks[5])), 40), Ok((range(blocks[3], blocks[5]), 40)));
    // Ranges that select nothing: reversed, absent.
    let nothing = pb::ViewportWindow::default();
    assert_eq!(ask(Some(range(blocks[4], blocks[1])), 40), Ok((nothing.clone(), 40)));
    assert_eq!(ask(None, 40), Ok((nothing, 40)));
    // An end the document does not hold (it was removed) is resolved, and the response says
    // to what: the range keeps its other end and reaches three blocks from it; with neither
    // end it is the newest three blocks.
    let unknown = console_domain::BlockId::new;
    assert_eq!(ask(Some(range(blocks[0], unknown())), 40), Ok((range(blocks[0], blocks[2]), 40)));
    assert_eq!(ask(Some(range(blocks[4], unknown())), 40), Ok((range(blocks[4], blocks[5]), 40)));
    assert_eq!(ask(Some(range(unknown(), blocks[4])), 40), Ok((range(blocks[2], blocks[4]), 40)));
    assert_eq!(ask(Some(range(unknown(), blocks[1])), 40), Ok((range(blocks[0], blocks[1]), 40)));
    assert_eq!(ask(Some(range(unknown(), unknown())), 40), Ok((range(blocks[3], blocks[5]), 40)));
    // The width: above 1,000 it is clamped, and 0 is refused.
    assert_eq!(ask(Some(tail(1)), 5_000), Ok((tail(1), 1_000)));
    assert_eq!(ask(Some(tail(1)), 1), Ok((tail(1), 1)));
    let refused = ask(Some(tail(1)), 0);
    assert_eq!(refused, Err(super::super::PublishError::InvalidCols));
    let wire = super::super::PublishError::InvalidCols.to_remote();
    assert_eq!(wire.code, pb::ErrorCode::InvalidRequest);
}

#[test]
fn the_cursor_is_taken_from_one_block_before_it_is_given_to_another_delta_by_delta() {
    // One op per delta: the changes of one engine call are split over several sequence
    // numbers. After each of them at most one block has been told it holds the cursor.
    let limits = PublisherLimits { max_ops_per_delta: 1, ..PublisherLimits::default() };
    let mut stage = Stage::new(40, 8, limits);
    let id = super::SubscriberId(1);
    let first = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(first, &["one"]);
    stage.source.cursor_at(first, 0, 3);
    stage.publish();
    let request = stage.subscribe_request(0, 40, 8);
    stage
        .publisher
        .subscribe(&mut stage.source, id, 1, &request, stage.now, &mut stage.out)
        .unwrap();
    stage.out.clear();

    // In one call: two new blocks get output, the cursor goes to the second of them, and
    // the block that had it is named last.
    let second = stage.source.open(BlockKind::GenericOutput, None);
    let third = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(second, &["two"]);
    stage.source.print(third, &["three"]);
    stage.source.print(first, &["one more"]);
    stage.source.cursor_at(third, 0, 5);
    stage.publish();
    let sent = deltas_for(&stage.out, id);
    assert!(sent.len() >= 3, "{} deltas", sent.len());
    // What the subscriber has been told so far: the snapshot gave the cursor to the first.
    let mut holders: Vec<Vec<u8>> = vec![first.to_bytes().to_vec()];
    for delta in sent {
        for op in ops(delta) {
            let (block, holds) = match op {
                Op::BlockOpened(opened) => {
                    let info = opened.block.as_ref().expect("the block");
                    (info.block_id.clone(), info.cursor.is_some())
                }
                Op::BlockChanged(info) => (info.block_id.clone(), info.cursor.is_some()),
                Op::Rows(rows) => (rows.block_id.clone(), rows.cursor.is_some()),
                _ => continue,
            };
            holders.retain(|holder| *holder != block);
            if holds {
                holders.push(block);
            }
        }
        assert!(holders.len() <= 1, "two blocks hold the cursor after delta {}", delta.seq);
        if delta.seq == stage.publisher.seq() {
            assert_eq!(holders, [third.to_bytes().to_vec()]);
        }
    }
    // The first op of the call is the one that takes the cursor from the first block.
    let Op::Rows(rows) = ops(deltas_for(&stage.out, id)[0])[0] else { panic!("rows first") };
    assert_eq!((rows.block_id.as_slice(), rows.cursor.is_some()), (&first.to_bytes()[..], false));
}

/// Every cursor in what was sent to `subscriber`, in order: its block, row, and first row of
/// the live screen. Snapshot pages and deltas.
fn cursors_sent(
    out: &[super::Outbound],
    subscriber: super::SubscriberId,
) -> Vec<(Vec<u8>, u64, Option<u64>)> {
    let of = |block: &[u8], cursor: Option<&pb::Cursor>| {
        cursor.map(|cursor| (block.to_vec(), cursor.row, cursor.screen_first_row))
    };
    let mut cursors = Vec::new();
    for page in super::pages_for(out, subscriber) {
        cursors
            .extend(page.blocks.iter().filter_map(|info| of(&info.block_id, info.cursor.as_ref())));
    }
    for delta in deltas_for(out, subscriber) {
        for op in ops(delta) {
            cursors.extend(match op {
                Op::BlockOpened(opened) => {
                    opened.block.as_ref().and_then(|info| of(&info.block_id, info.cursor.as_ref()))
                }
                Op::BlockChanged(info) => of(&info.block_id, info.cursor.as_ref()),
                Op::Rows(rows) => of(&rows.block_id, rows.cursor.as_ref()),
                _ => None,
            });
        }
    }
    cursors
}

#[test]
fn every_cursor_sent_says_where_the_live_screen_begins() {
    // Contract C-1.6: snapshot pages, `rows` ops, and block metadata carry the row at which
    // the cursor's block's live screen begins, at the PTY width like the row, and never past
    // the row. A source that says something past it, or nothing, sends nothing.
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let mut client = Client::new(1, stage.document(), 20);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    let lines: Vec<String> = (0..12).map(|n| format!("line {n}")).collect();
    stage.source.print(block, &lines.iter().map(String::as_str).collect::<Vec<_>>());
    // The cursor on the last row of a full screen of 8: it begins at row 4.
    stage.source.cursor_at(block, 11, 0);
    stage.publish();
    let bytes = block.to_bytes().to_vec();

    // The snapshot page.
    let id = super::SubscriberId(2);
    let request = stage.subscribe_request(0, 20, 8);
    stage
        .publisher
        .subscribe(&mut stage.source, id, 1, &request, stage.now, &mut stage.out)
        .unwrap();
    assert_eq!(cursors_sent(&stage.out, id), [(bytes.clone(), 11, Some(4))]);
    stage.run(&mut [&mut client]);
    stage.assert_converged(&mut client);
    let view = client.view.cursor(block).map(|cursor| (cursor.row, cursor.screen_first_row));
    assert_eq!(view, Some((11, Some(4))), "a client at another width gets PTY-width rows");

    // A `rows` op: output scrolls the screen down by two rows.
    stage.source.print(block, &["line 12", "line 13"]);
    stage.source.cursor_at(block, 13, 2);
    stage.publish();
    assert_eq!(cursors_sent(&stage.out, id), [(bytes.clone(), 13, Some(6))]);
    stage.run(&mut [&mut client]);

    // Only the first row moves (a clear erased the screen under the cursor and kept the
    // history): announced, as the cursor is.
    let set_first = |stage: &mut Stage, first: Option<u64>| {
        stage.source.cursor.as_mut().expect("a cursor").screen_first_row = first;
    };
    set_first(&mut stage, Some(13));
    stage.publish();
    assert_eq!(cursors_sent(&stage.out, id), [(bytes.clone(), 13, Some(13))]);
    stage.run(&mut [&mut client]);
    stage.assert_converged(&mut client);

    // Block metadata: a new block opens with the cursor.
    let next = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(next, &["$ "]);
    stage.source.cursor_at(next, 0, 2);
    stage.publish();
    let sent = cursors_sent(&stage.out, id);
    let next_bytes = next.to_bytes().to_vec();
    assert!(sent.contains(&(next_bytes.clone(), 0, Some(0))), "{sent:?}");
    assert!(sent.iter().all(|(_, row, first)| first.is_some_and(|first| first <= *row)));
    stage.run(&mut [&mut client]);
    stage.assert_converged(&mut client);

    // A first row past the cursor's row is never sent; nor is one the source cannot give.
    set_first(&mut stage, Some(1));
    stage.publish();
    assert_eq!(cursors_sent(&stage.out, id), [(next_bytes.clone(), 0, None)]);
    stage.run(&mut [&mut client]);
    set_first(&mut stage, None);
    stage.publish();
    assert_eq!(cursors_sent(&stage.out, id), [], "nothing changed for the subscriber");
    stage.run(&mut [&mut client]);
    stage.assert_converged(&mut client);
    assert_eq!(client.view.cursor(next).map(|cursor| cursor.screen_first_row), Some(None));
}

#[test]
fn a_closed_block_is_never_published_with_the_cursor() {
    // A synchronized update is open, so the announced cursor stands; the block that holds
    // it closes. Its own ops say that it lost the cursor, and nothing sent later (the
    // result of a re-layout that was waiting) claims it again.
    let limits = PublisherLimits {
        width_change_debounce: std::time::Duration::ZERO,
        ..PublisherLimits::default()
    };
    let mut stage = Stage::new(40, 8, limits);
    let mut client = Client::new(1, stage.document(), 20);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(block, &[&"0123456789".repeat(6)]);
    stage.source.cursor_at(block, 1, 20);
    stage.run(&mut [&mut client]);
    assert_eq!(client.view.cursor_block(), Some(block));

    stage.source.sync = true;
    stage.source.close(block);
    // The fake drops its cursor when the block closes; the engine's can stay where it was
    // until the update ends. Either way the publisher does not read it now.
    stage.source.cursor_at(block, 1, 20);
    client.set_cols(31);
    client.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    stage.publish();
    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
    for delta in deltas_for(&stage.out, client.id) {
        for op in ops(delta) {
            if let Op::BlockChanged(info) = op {
                assert!(info.cursor.is_none(), "a closed block with the cursor: {info:?}");
            }
        }
    }
    stage.source.sync = false;
    stage.source.cursor = None;
    stage.run(&mut [&mut client]);
    stage.assert_converged(&mut client);
    assert_eq!(client.view.cursor_block(), None);
}
