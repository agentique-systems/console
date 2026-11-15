//! Subscribing: replay against snapshot, paged snapshots (required test 3 of WP M1-18).

use console_domain::BlockKind;
use console_protocol::pb;
use prost::Message;

use super::client::Client;
use super::{PublisherLimits, Stage, SubscriberId, deltas_for, op_names, pages_for};

/// A stage whose log reaches back 8 sequence numbers, after 20 changes of one open block:
/// the sequence number is 21 and the log holds 14..=21.
fn stage_with_history() -> (Stage, console_domain::BlockId, Vec<Client>) {
    let limits = PublisherLimits { delta_log_len: 8, ..PublisherLimits::default() };
    let mut stage = Stage::new(40, 8, limits);
    let block = stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    assert_eq!(stage.publisher.seq(), 1);
    // One client per sequence number it will have stopped at.
    let mut clients: Vec<Client> =
        (0..5).map(|n| Client::new(n + 1, stage.document(), 40)).collect();
    for client in &mut clients {
        client.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
        client.deliver(&mut stage.publisher, usize::MAX);
        assert_eq!(client.view.last_seq(), 1);
    }
    for n in 0..20 {
        stage.source.print(block, &[&format!("line {n}")]);
        stage.publish();
        for client in &mut clients {
            client.take(&mut stage.publisher, &mut stage.out);
        }
    }
    assert_eq!(stage.publisher.seq(), 21);
    (stage, block, clients)
}

/// Lets `client` apply deltas up to `last_seq`, then replaces its connection and subscribes
/// again. Returns the subscribe response frames and the deltas that answer.
fn resume(
    stage: &mut Stage,
    client: &mut Client,
    last_seq: u64,
    new_id: u64,
) -> (Vec<pb::DocumentSubscribeResponse>, Vec<pb::DocumentDelta>) {
    while client.view.last_seq() < last_seq {
        assert_eq!(client.deliver(&mut stage.publisher, 1), 1);
    }
    client.reconnect(&mut stage.publisher, new_id);
    stage.out.clear();
    client.view.frame(std::time::Duration::from_secs(1), 0);
    let request = client.view.subscribe_request();
    assert_eq!(request.last_seq, last_seq);
    stage
        .publisher
        .subscribe(&mut stage.source, client.id, 77, &request, stage.now, &mut stage.out)
        .unwrap();
    let pages = pages_for(&stage.out, client.id).into_iter().cloned().collect();
    let deltas = deltas_for(&stage.out, client.id).into_iter().cloned().collect();
    client.take(&mut stage.publisher, &mut stage.out);
    (pages, deltas)
}

#[test]
fn a_client_inside_the_log_gets_a_replay_and_one_outside_a_snapshot() {
    let (mut stage, block, mut clients) = stage_with_history();
    let replays = stage.publisher.stats().replays;

    // 13 is the oldest state the log continues from: deltas 14..=21 follow.
    let mut client = clients.remove(0);
    let (pages, deltas) = resume(&mut stage, &mut client, 13, 101);
    assert_eq!(pages.len(), 1);
    assert!(!pages[0].snapshot && pages[0].blocks.is_empty());
    assert_eq!((pages[0].resume_seq, pages[0].total_blocks, pages[0].page), (13, 0, 0));
    assert_eq!(
        deltas.iter().map(|delta| delta.seq).collect::<Vec<_>>(),
        (14..=21).collect::<Vec<_>>()
    );
    // The block is announced once, as it is now, by the record of its current revision; its
    // rows follow, since it is in the window.
    assert_eq!(op_names(&deltas), ["changed", "rows"]);
    assert_eq!(deltas[7].ops.len(), 2);
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
    assert_eq!(client.view.block(block).map(|b| b.row_count), Some(20));
    assert_eq!(stage.publisher.stats().replays, replays + 1);

    // One further back: the log does not reach, a snapshot.
    let mut client = clients.remove(0);
    let (pages, deltas) = resume(&mut stage, &mut client, 12, 102);
    assert!(pages[0].snapshot);
    assert_eq!((pages[0].resume_seq, pages[0].total_blocks, pages[0].blocks.len()), (21, 1, 1));
    assert!(deltas.is_empty());
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);

    // Up to date: a replay of nothing.
    let mut client = clients.remove(0);
    let (pages, deltas) = resume(&mut stage, &mut client, 21, 103);
    assert!(!pages[0].snapshot);
    assert_eq!(pages[0].resume_seq, 21);
    assert!(deltas.is_empty());
    stage.settle(&mut [&mut client]);
    stage.assert_converged(&mut client);
    assert_eq!(stage.publisher.stats().replays, replays + 2);
}

#[test]
fn force_snapshot_a_future_sequence_number_and_zero_get_a_snapshot() {
    let (mut stage, _block, _clients) = stage_with_history();
    let mut subscribe = |last_seq: u64, force_snapshot: bool| {
        let request = pb::DocumentSubscribeRequest {
            force_snapshot,
            ..stage.subscribe_request(last_seq, 40, 4)
        };
        stage.out.clear();
        let id = SubscriberId(500 + last_seq % 100);
        stage
            .publisher
            .subscribe(&mut stage.source, id, 9, &request, stage.now, &mut stage.out)
            .unwrap();
        let page = pages_for(&stage.out, id)[0].clone();
        (page.snapshot, page.resume_seq)
    };
    assert_eq!(subscribe(20, false), (false, 20), "inside the log: a replay");
    assert_eq!(subscribe(20, true), (true, 21), "the client asked for a snapshot");
    assert_eq!(subscribe(22, false), (true, 21), "a sequence number from the future");
    assert_eq!(subscribe(u64::MAX, false), (true, 21));
    assert_eq!(subscribe(0, false), (true, 21), "a client that applied nothing");
}

#[test]
fn an_empty_document_is_one_empty_page() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let request = stage.subscribe_request(0, 40, 4);
    let id = SubscriberId(1);
    stage
        .publisher
        .subscribe(&mut stage.source, id, 9, &request, stage.now, &mut stage.out)
        .unwrap();
    let pages = pages_for(&stage.out, id);
    assert_eq!(pages.len(), 1);
    let page = pages[0];
    assert!(page.snapshot && !page.more && page.blocks.is_empty() && page.alt_screen.is_none());
    assert_eq!((page.resume_seq, page.page, page.total_blocks), (0, 0, 0));
    assert_eq!(stage.publisher.next_deadline(), None);
}

#[test]
fn a_replay_after_the_client_changed_its_width_lays_closed_blocks_out_again() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let long = "0123456789".repeat(10);
    let closed = stage.source.seed(BlockKind::GenericOutput, &[&long], true);
    let open = stage.source.open(BlockKind::GenericOutput, None);
    let mut client = Client::new(1, stage.document(), 50);
    stage.run(&mut [&mut client]);
    assert_eq!(client.view.block(closed).map(|b| b.row_count), Some(2));
    stage.source.print(open, &["while it was away"]);
    stage.publish();
    // The connection is lost, and the pane is resized before it is back.
    client.reconnect(&mut stage.publisher, 2);
    client.set_cols(25);
    stage.settle(&mut [&mut client]);
    assert_eq!(stage.publisher.stats().replays, 1);
    stage.assert_converged(&mut client);
    assert_eq!(client.view.block(closed).map(|b| b.row_count), Some(4));
}

#[test]
fn a_snapshot_of_ten_thousand_blocks_is_paged_and_of_one_moment_while_output_goes_on() {
    let limits = PublisherLimits::default();
    let mut stage = Stage::new(40, 8, limits);
    for n in 0..10_000 {
        let kind = if n % 3 == 0 { BlockKind::Command } else { BlockKind::GenericOutput };
        let block = stage.source.seed(kind, &[&format!("output of block {n}")], true);
        if kind == BlockKind::Command {
            stage.source.set_command(block, &format!("cargo test --package number-{n}"));
        }
    }
    let command = stage.source.open(BlockKind::Command, None);
    let active = stage.source.open(BlockKind::TerminalOutput, Some(command));
    stage.source.print(active, &["first", "second"]);
    stage.source.cursor_at(active, 1, 6);
    stage.publish();
    stage.source.take();
    let at_subscribe: Vec<_> = stage.source.ids();
    let seq = stage.publisher.seq();

    let mut client = Client::new(1, stage.document(), 40);
    let calls = stage.source.calls.get();
    client.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    let first_call = stage.source.calls.get() - calls;
    assert!(client.queue.len() <= 4, "{} pages from one call", client.queue.len());
    assert!(first_call < 20_000, "subscribing read the source {first_call} times");
    assert_eq!(client.view.last_seq(), 0);

    // Output goes on while the pages are sent: rows, new blocks, a block that closes.
    let page_of = |message: &super::Outbound| match message.body() {
        pb::server_frame::Body::DocumentSubscribe(page) => Some(page.clone()),
        _ => None,
    };
    let mut pages: Vec<_> = client.queue.iter().filter_map(page_of).collect();
    let mut step = 0;
    let mut target = active;
    let mut opened = Vec::new();
    while client.view.last_seq() == 0 {
        step += 1;
        assert!(step < 1_000, "the snapshot does not end");
        stage.source.print(target, &[&format!("line {step}")]);
        if step == 3 {
            stage.source.close(active);
            stage.source.close(command);
        }
        if step == 3 || step % 4 == 0 {
            target = stage.source.open(BlockKind::GenericOutput, None);
            opened.push(target);
        }
        stage.publish();
        let calls = stage.source.calls.get();
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        let per_tick = stage.source.calls.get() - calls;
        assert!(per_tick < 20_000, "one tick read the source {per_tick} times");
        pages.extend(
            stage
                .out
                .iter()
                .filter(|message| message.subscriber() == client.id)
                .filter_map(page_of),
        );
        client.take(&mut stage.publisher, &mut stage.out);
        client.deliver(&mut stage.publisher, usize::MAX);
    }

    // Pages: in order, within the limits, all of the same moment.
    assert!(pages.len() >= 10_002 / 512, "{} pages", pages.len());
    let mut listed = Vec::new();
    for (number, page) in pages.iter().enumerate() {
        assert!(page.snapshot);
        assert_eq!(page.page as usize, number);
        assert_eq!((page.resume_seq, page.total_blocks), (seq, 10_002));
        assert_eq!(page.more, number + 1 < pages.len());
        assert!(page.blocks.len() <= 512);
        let largest = page.blocks.iter().map(Message::encoded_len).max().unwrap_or(0);
        assert!(
            page.encoded_len() <= limits.snapshot_page_bytes + largest + 64,
            "page {number} has {} bytes",
            page.encoded_len()
        );
        listed.extend(page.blocks.iter().map(|info| info.block_id.clone()));
    }
    let expected: Vec<Vec<u8>> = at_subscribe.iter().map(|id| id.to_bytes().to_vec()).collect();
    assert_eq!(listed, expected, "the block list of the moment of the subscribe request");
    // The two blocks that were open are shown as they were then, although they changed and
    // closed while the pages before theirs were sent.
    let last = pages.last().expect("a page");
    let shown = &last.blocks[last.blocks.len() - 2..];
    assert_eq!(shown[0].lifecycle, pb::BlockLifecycle::Active as i32);
    assert_eq!(shown[1].lifecycle, pb::BlockLifecycle::Active as i32);
    assert_eq!(shown[1].row_count, 2);
    assert_eq!(shown[1].cursor.as_ref().map(|cursor| (cursor.row, cursor.col)), Some((1, 6)));
    assert_eq!(stage.publisher.stats().snapshot_restarts, 0);

    // Then the deltas since that moment follow, and the view arrives at the present.
    stage.settle(&mut [&mut client]);
    assert_eq!(client.applied.first().copied(), Some(seq + 1));
    stage.assert_converged(&mut client);
    assert_eq!(client.view.block_count(), 10_002 + opened.len());
}

#[test]
fn a_subscriber_that_falls_behind_the_log_while_paging_starts_over() {
    let limits =
        PublisherLimits { delta_log_len: 4, snapshot_page_blocks: 2, ..PublisherLimits::default() };
    let mut stage = Stage::new(40, 8, limits);
    for n in 0..40 {
        stage.source.seed(BlockKind::GenericOutput, &[&format!("block {n}")], true);
    }
    let active = stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    stage.source.take();
    let mut client = Client::new(1, stage.document(), 40);
    client.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
    // More output than the log holds before the next pages are asked for.
    for n in 0..10 {
        stage.source.print(active, &[&format!("line {n}")]);
        stage.publish();
    }
    stage.settle(&mut [&mut client]);
    assert!(stage.publisher.stats().snapshot_restarts >= 1);
    stage.assert_converged(&mut client);
    assert_eq!(client.view.block(active).map(|b| b.row_count), Some(10));
}

#[test]
fn subscribers_are_limited_and_a_second_subscribe_replaces_the_first() {
    let limits = PublisherLimits { max_subscribers: 2, ..PublisherLimits::default() };
    let mut stage = Stage::new(40, 8, limits);
    let request = stage.subscribe_request(0, 40, 4);
    for id in [1, 2, 1, 2] {
        stage
            .publisher
            .subscribe(&mut stage.source, SubscriberId(id), 1, &request, stage.now, &mut stage.out)
            .unwrap();
    }
    assert_eq!(stage.publisher.subscriber_count(), 2);
    let third = stage.publisher.subscribe(
        &mut stage.source,
        SubscriberId(3),
        1,
        &request,
        stage.now,
        &mut stage.out,
    );
    assert_eq!(third, Err(super::super::PublishError::TooManySubscribers { limit: 2 }));
    stage.publisher.unsubscribe(SubscriberId(1), &mut stage.out);
    stage
        .publisher
        .subscribe(&mut stage.source, SubscriberId(3), 1, &request, stage.now, &mut stage.out)
        .unwrap();
    assert_eq!(stage.publisher.subscriber_count(), 2);
}

#[test]
fn a_replay_announces_closed_blocks_again_only_when_the_row_counts_are_for_another_width() {
    let mut stage = Stage::new(40, 8, PublisherLimits::default());
    let long = "0123456789".repeat(10);
    let wrapped = stage.source.seed(BlockKind::GenericOutput, &[&long], true);
    let _short = stage.source.seed(BlockKind::GenericOutput, &["short"], true);
    let open = stage.source.open(BlockKind::GenericOutput, None);
    stage.publish();
    stage.source.print(open, &["output"]);
    stage.publish();
    let last_seq = stage.publisher.seq();
    stage.source.print(open, &["more output"]);
    stage.publish();

    // Resumes at 25 columns; what `layout_cols` says decides what follows the replay.
    let mut resume = |id: u64, layout_cols: u32| {
        let id = SubscriberId(id);
        let request = pb::DocumentSubscribeRequest {
            layout_cols,
            ..stage.subscribe_request(last_seq, 25, 0)
        };
        stage.out.clear();
        stage
            .publisher
            .subscribe(&mut stage.source, id, 1, &request, stage.now, &mut stage.out)
            .unwrap();
        let mut announced = Vec::new();
        for round in 0.. {
            assert!(round < 1_000);
            for delta in deltas_for(&stage.out, id) {
                for op in delta.ops.iter().filter_map(|op| op.op.as_ref()) {
                    if let pb::document_op::Op::BlockChanged(info) = op {
                        announced.push((info.block_id.clone(), info.row_count));
                    }
                }
            }
            stage.out.clear();
            stage.publisher.set_backlog(id, 0);
            let Some(due) = stage.publisher.next_deadline() else { break };
            stage.now = console_domain::Timestamp(stage.now.0.max(due.0));
            stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        }
        stage.publisher.unsubscribe(id, &mut stage.out);
        announced
    };
    let (open, wrapped) = (open.to_bytes().to_vec(), wrapped.to_bytes().to_vec());
    // Its row counts are for this width: the replay tells it what changed, and no more.
    assert_eq!(resume(1, 25), [(open.clone(), 2)]);
    // They are for 50 columns: the block whose count differs at 25 is announced, the block
    // that has one row at both widths is not.
    assert_eq!(resume(2, 50), [(open.clone(), 2), (wrapped.clone(), 4)]);
    // It retains none (0): every closed block with rows is announced, the newest first.
    let all = resume(3, 0);
    assert_eq!(all.len(), 3);
    assert_eq!(all[0], (open, 2));
    assert_eq!(all[2], (wrapped, 4));
}
