//! Row requests: limits, errors, and where the response stands in the stream (required test
//! 4 of WP M1-18).

use std::collections::HashMap;

use console_domain::{BlockId, BlockKind};
use console_protocol::pb;
use console_protocol::pb::document_op::Op;
use console_protocol::pb::server_frame::Body;
use proptest::prelude::*;

use super::client::expected_row;
use super::fake::wrap;
use super::{DocumentSource, Outbound, PublisherLimits, Stage, SubscriberId};
use crate::publish::PublishError;

const SUB: SubscriberId = SubscriberId(1);

fn request(
    stage: &Stage,
    block: BlockId,
    first_row: u64,
    max_rows: u32,
    cols: u32,
) -> pb::BlockRowsRequest {
    pb::BlockRowsRequest {
        document_id: stage.document().to_bytes().to_vec(),
        block_id: block.to_bytes().to_vec(),
        first_row,
        max_rows,
        cols,
    }
}

/// A stage with one subscriber 20 columns wide, a closed block of 30 rows at that width, and
/// an open block.
fn stage(limits: PublisherLimits) -> (Stage, BlockId, BlockId) {
    let mut stage = Stage::new(40, 8, limits);
    let lines: Vec<String> = (0..30).map(|n| format!("closed line {n}")).collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let closed = stage.source.seed(BlockKind::GenericOutput, &lines, true);
    let open = stage.source.open(BlockKind::GenericOutput, None);
    stage.source.print(open, &["open line 0"]);
    stage.publish();
    let subscribe = stage.subscribe_request(0, 20, 0);
    stage
        .publisher
        .subscribe(&mut stage.source, SUB, 1, &subscribe, stage.now, &mut stage.out)
        .unwrap();
    stage.out.clear();
    (stage, closed, open)
}

fn fetch(
    stage: &mut Stage,
    id: u64,
    request: &pb::BlockRowsRequest,
) -> Result<Option<pb::BlockRowsResponse>, PublishError> {
    stage.out.clear();
    stage.publisher.fetch_rows(&mut stage.source, SUB, id, request, stage.now, &mut stage.out)?;
    Ok(stage.out.iter().find_map(|message| match message {
        Outbound::Reply { request_id, body: Body::BlockRows(rows), .. } if *request_id == id => {
            Some(rows.clone())
        }
        _ => None,
    }))
}

#[test]
fn a_response_echoes_the_first_row_and_respects_every_limit() {
    let limits = PublisherLimits { max_fetch_rows: 12, ..PublisherLimits::default() };
    let (mut stage, closed, _open) = stage(limits);
    let ask = request(&stage, closed, 5, 4, 20);
    let rows = fetch(&mut stage, 2, &ask).unwrap().expect("a response");
    assert_eq!((rows.first_row, rows.row_count, rows.rows.len()), (5, 30, 4));
    assert_eq!(rows.rows[0].text, "closed line 5");
    assert_eq!(rows.revision, 1 << 20);

    // More than the publisher's limit: clamped, whatever the request says.
    let ask = request(&stage, closed, 0, u32::MAX, 20);
    let rows = fetch(&mut stage, 3, &ask).unwrap().expect("a response");
    assert_eq!(rows.rows.len(), 12);
    // Up to the end and not past it.
    let ask = request(&stage, closed, 27, 10, 20);
    let rows = fetch(&mut stage, 4, &ask).unwrap().expect("a response");
    assert_eq!((rows.first_row, rows.rows.len()), (27, 3));
    // Past the end, and asking for nothing: no rows, the right count.
    for (first_row, max_rows) in [(30, 10), (31, 10), (u64::MAX, u32::MAX), (0, 0)] {
        let ask = request(&stage, closed, first_row, max_rows, 20);
        let rows = fetch(&mut stage, 5, &ask).unwrap().expect("a response");
        assert_eq!((rows.first_row, rows.row_count, rows.rows.len()), (first_row, 30, 0));
    }
}

#[test]
fn a_response_stops_at_the_byte_budget_but_carries_at_least_one_row() {
    let limits = PublisherLimits { max_fetch_bytes: 100, ..PublisherLimits::default() };
    let (mut stage, closed, _open) = stage(limits);
    let ask = request(&stage, closed, 0, 30, 20);
    let rows = fetch(&mut stage, 2, &ask).unwrap().expect("a response");
    assert!((1..30).contains(&rows.rows.len()), "{} rows", rows.rows.len());
    let limits = PublisherLimits { max_fetch_bytes: 1, ..PublisherLimits::default() };
    let (mut stage, closed, _open) = self::stage(limits);
    let ask = request(&stage, closed, 3, 30, 20);
    let rows = fetch(&mut stage, 2, &ask).unwrap().expect("a response");
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0].text, "closed line 3");
}

#[test]
fn unknown_and_removed_blocks_and_malformed_requests_are_refused() {
    let (mut stage, closed, _open) = stage(PublisherLimits::default());
    let ask = request(&stage, BlockId::new(), 0, 10, 20);
    assert_eq!(fetch(&mut stage, 2, &ask), Err(PublishError::UnknownBlock));
    stage.source.remove(closed);
    stage.publisher.on_blocks_removed(&mut stage.source, &[closed], stage.now, &mut stage.out);
    let ask = request(&stage, closed, 0, 10, 20);
    assert_eq!(fetch(&mut stage, 3, &ask), Err(PublishError::UnknownBlock));
    assert_eq!(PublishError::UnknownBlock.to_remote().code, pb::ErrorCode::NotFound);

    let (mut stage, closed, _open) = self::stage(PublisherLimits::default());
    let mut ask = request(&stage, closed, 0, 10, 20);
    ask.block_id = vec![1, 2, 3];
    assert_eq!(fetch(&mut stage, 2, &ask), Err(PublishError::InvalidBlockId { field: "block_id" }));
    let mut ask = request(&stage, closed, 0, 10, 20);
    ask.document_id = BlockId::new().to_bytes().to_vec();
    assert_eq!(fetch(&mut stage, 2, &ask), Err(PublishError::WrongDocument));
    let ask = request(&stage, closed, 0, 10, 0);
    assert_eq!(fetch(&mut stage, 2, &ask), Err(PublishError::InvalidCols));
    let ask = request(&stage, closed, 0, 10, 21);
    assert_eq!(fetch(&mut stage, 2, &ask), Err(PublishError::WidthMismatch));
    let ask = request(&stage, closed, 0, 10, 20);
    stage.out.clear();
    let stranger = stage.publisher.fetch_rows(
        &mut stage.source,
        SubscriberId(9),
        2,
        &ask,
        stage.now,
        &mut stage.out,
    );
    assert_eq!(stranger, Err(PublishError::NotSubscribed));
    assert!(stage.out.is_empty());
}

#[test]
fn requests_wait_during_a_synchronized_update_and_only_so_many() {
    let limits = PublisherLimits { max_deferred_fetches: 2, ..PublisherLimits::default() };
    let (mut stage, closed, open) = stage(limits);
    stage.source.sync = true;
    stage.source.print(open, &["half-drawn"]);
    let held = stage.source.take();
    stage.publisher.on_engine_events(&mut stage.source, &[], stage.now, &mut stage.out);
    // A closed block is answered at once; the open one is in the middle of a change.
    let ask = request(&stage, closed, 0, 2, 20);
    assert!(fetch(&mut stage, 2, &ask).unwrap().is_some());
    let ask = request(&stage, open, 0, 10, 20);
    assert_eq!(fetch(&mut stage, 3, &ask), Ok(None));
    assert_eq!(fetch(&mut stage, 4, &ask), Ok(None));
    assert_eq!(fetch(&mut stage, 5, &ask), Err(PublishError::TooManyFetches { limit: 2 }));
    assert_eq!(stage.publisher.next_deadline(), None, "nothing to do until the update ends");

    // The update ends: first the delta, then the answers, with the revision it brought.
    stage.source.sync = false;
    stage.out.clear();
    stage.publisher.on_engine_events(&mut stage.source, &held, stage.now, &mut stage.out);
    let kinds: Vec<&str> = stage
        .out
        .iter()
        .map(|message| match message.body() {
            Body::DocumentDelta(_) => "delta",
            Body::BlockRows(_) => "rows",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["delta", "rows", "rows"]);
    let Body::DocumentDelta(delta) = stage.out[0].body() else { panic!() };
    let Some(Op::BlockChanged(info)) = &delta.ops[0].op else { panic!("{delta:?}") };
    let Body::BlockRows(rows) = stage.out[1].body() else { panic!() };
    assert_eq!(rows.revision, info.revision);
    assert_eq!((rows.row_count, rows.rows.len()), (2, 2));
    assert_eq!(rows.rows[1].text, "half-drawn");
}

#[test]
fn a_waiting_request_for_a_block_that_goes_away_gets_an_error_frame() {
    let (mut stage, closed, _open) = stage(PublisherLimits::default());
    // Waiting for a width that has not taken effect.
    let window = pb::DocumentSetWindowRequest {
        document_id: stage.document().to_bytes().to_vec(),
        window: None,
        cols: 33,
    };
    stage
        .publisher
        .set_window(&mut stage.source, SUB, 2, &window, stage.now, &mut stage.out)
        .unwrap();
    let ask = request(&stage, closed, 0, 10, 33);
    assert_eq!(fetch(&mut stage, 3, &ask), Ok(None));
    stage.source.remove(closed);
    stage.out.clear();
    stage.publisher.on_blocks_removed(&mut stage.source, &[closed], stage.now, &mut stage.out);
    let error = stage.out.iter().find_map(|message| match message {
        Outbound::Reply { request_id: 3, body: Body::Error(error), .. } => Some(error.code),
        _ => None,
    });
    assert_eq!(error, Some(pb::ErrorCode::NotFound as i32));
}

/// What one step of the interleaving property does.
#[derive(Debug, Clone)]
enum Step {
    /// Output to the open block.
    Print(u8),
    /// The open block is redrawn from one of its lines on.
    Rewrite(u8),
    /// A row request for the open block or the closed one.
    Fetch {
        open: bool,
        first_row: u8,
        max_rows: u8,
    },
    /// A synchronized update starts or ends.
    Sync(bool),
    /// The open block closes and another opens.
    Next,
    /// The PTY is resized.
    Resize(u8),
    /// The subscriber is slow, or no longer.
    Backlog(bool),
    Tick,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (1u8..4).prop_map(Step::Print),
        1 => (0u8..6).prop_map(Step::Rewrite),
        5 => (any::<bool>(), 0u8..12, 0u8..8)
            .prop_map(|(open, first_row, max_rows)| Step::Fetch { open, first_row, max_rows }),
        2 => any::<bool>().prop_map(Step::Sync),
        1 => Just(Step::Next),
        1 => (10u8..60).prop_map(Step::Resize),
        1 => any::<bool>().prop_map(Step::Backlog),
        2 => Just(Step::Tick),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: super::cases(400), ..ProptestConfig::default() })]

    /// The ordering rule of contract C-1.2, checked on the order of `out`: a client that
    /// applies the stream in order finds each block at exactly the revision of every row
    /// response when the response arrives, and the rows are those of that revision.
    #[test]
    fn every_row_response_stands_between_the_deltas_of_its_revision(
        steps in proptest::collection::vec(step(), 1..60),
        in_window in any::<bool>(),
    ) {
        let (mut stage, closed, mut open) = stage(PublisherLimits::default());
        if in_window {
            let window = pb::DocumentSetWindowRequest {
                document_id: stage.document().to_bytes().to_vec(),
                window: Some(pb::ViewportWindow { follow_tail: true, tail_blocks: 4, ..Default::default() }),
                cols: 20,
            };
            stage.publisher.set_window(&mut stage.source, SUB, 2, &window, stage.now, &mut stage.out).unwrap();
        }
        // The revision of each block as the stream has told it so far.
        let mut told: HashMap<Vec<u8>, u64> = HashMap::new();
        for id in [closed, open] {
            let facts = stage.source.block(id).unwrap();
            told.insert(id.to_bytes().to_vec(), facts.revision << 20);
        }
        let mut asked: HashMap<u64, pb::BlockRowsRequest> = HashMap::new();
        let mut held = Vec::new();
        let mut next_id = 10;
        let mut last_seq = stage.publisher.seq();
        stage.out.clear();
        for step in steps {
            match step {
                Step::Print(lines) => {
                    let lines: Vec<String> = (0..lines).map(|n| format!("printed {next_id} {n}")).collect();
                    stage.source.print(open, &lines.iter().map(String::as_str).collect::<Vec<_>>());
                }
                Step::Rewrite(from) => {
                    let from = usize::from(from).min(stage.source.get(open).lines.len());
                    stage.source.rewrite(open, from, &["rewritten", "tail"]);
                }
                Step::Fetch { open: of_open, first_row, max_rows } => {
                    next_id += 1;
                    let block = if of_open { open } else { closed };
                    let ask = request(&stage, block, u64::from(first_row), u32::from(max_rows), 20);
                    if stage.publisher.fetch_rows(&mut stage.source, SUB, next_id, &ask, stage.now, &mut stage.out).is_ok() {
                        asked.insert(next_id, ask);
                    }
                }
                Step::Sync(on) => stage.source.sync = on,
                Step::Next => {
                    // A block that closes during a synchronized update reports its rows
                    // first.
                    held.extend(stage.source.take());
                    let events = std::mem::take(&mut held);
                    stage.publisher.on_engine_events(&mut stage.source, &events, stage.now, &mut stage.out);
                    stage.source.close(open);
                    open = stage.source.open(BlockKind::GenericOutput, None);
                }
                Step::Resize(cols) => stage.source.resize(u16::from(cols), 8),
                Step::Backlog(slow) => {
                    stage.publisher.set_backlog(SUB, if slow { usize::MAX / 2 } else { 0 });
                }
                Step::Tick => stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out),
            }
            // The engine holds its row hints back during a synchronized update.
            let events = stage.source.take();
            if stage.source.sync {
                let (rows, other): (Vec<_>, Vec<_>) = events.into_iter().partition(|event| {
                    matches!(event.kind, console_blocks::engine::EventKind::RowsChanged { .. })
                });
                held.extend(rows);
                stage.publisher.on_engine_events(&mut stage.source, &other, stage.now, &mut stage.out);
            } else {
                held.extend(events);
                let events = std::mem::take(&mut held);
                stage.publisher.on_engine_events(&mut stage.source, &events, stage.now, &mut stage.out);
            }

            for message in stage.out.drain(..) {
                match message {
                    Outbound::Stream { body: Body::DocumentDelta(delta), .. } => {
                        prop_assert_eq!(delta.seq, last_seq + 1);
                        last_seq = delta.seq;
                        for op in delta.ops.iter().filter_map(|op| op.op.as_ref()) {
                            let (id, revision) = match op {
                                Op::BlockOpened(opened) => {
                                    let info = opened.block.as_ref().unwrap();
                                    (info.block_id.clone(), info.revision)
                                }
                                Op::BlockChanged(info) => (info.block_id.clone(), info.revision),
                                Op::Rows(rows) => (rows.block_id.clone(), rows.revision),
                                _ => continue,
                            };
                            let before = told.insert(id, revision);
                            prop_assert!(before.is_none_or(|before| before <= revision));
                        }
                    }
                    Outbound::Reply { request_id, body: Body::BlockRows(rows), .. } => {
                        let ask = asked.remove(&request_id).expect("an answer to a request");
                        prop_assert_eq!(told.get(&ask.block_id).copied(), Some(rows.revision));
                        prop_assert_eq!(rows.first_row, ask.first_row);
                        prop_assert!(rows.rows.len() as u64 <= u64::from(ask.max_rows));
                        // The rows of that revision: the source has not changed since the
                        // call that answered.
                        let id = BlockId::from_bytes(&ask.block_id).unwrap();
                        let block = stage.source.get(id);
                        // Rows of an open block are not shown during a synchronized update.
                        prop_assert!(!stage.source.sync || block.facts.lifecycle.is_closed());
                        let cols = if block.facts.lifecycle.is_closed() { 20 } else { stage.source.pty.0 };
                        let all = wrap(&block.lines, cols);
                        prop_assert_eq!(rows.row_count, all.len() as u64);
                        let expected: Vec<_> = all
                            .iter()
                            .skip(ask.first_row as usize)
                            .take(ask.max_rows as usize)
                            .map(expected_row)
                            .collect();
                        let got: Vec<_> = rows.rows.iter().map(|row| row.text.clone()).collect();
                        let want: Vec<_> = expected.iter().map(|row| row.text.clone()).collect();
                        prop_assert_eq!(got, want);
                    }
                    Outbound::Reply { request_id, body: Body::Error(_), .. } => {
                        asked.remove(&request_id);
                    }
                    _ => {}
                }
            }
        }
        // Whatever still waits is answered once the update has ended.
        stage.source.sync = false;
        stage.publisher.set_backlog(SUB, 0);
        let events = std::mem::take(&mut held);
        stage.publisher.on_engine_events(&mut stage.source, &events, stage.now, &mut stage.out);
        stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
        let late = stage.out.iter().filter(|m| matches!(m.body(), Body::BlockRows(_) | Body::Error(_))).count();
        prop_assert_eq!(late, asked.len(), "every request is answered exactly once");
    }
}
