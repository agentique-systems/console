//! Row requests: limits, errors, and where the response stands in the stream (required test
//! 4 of WP M1-18).

use std::collections::HashMap;

use console_domain::{BlockId, BlockKind, Timestamp};
use console_protocol::pb;
use console_protocol::pb::document_op::Op;
use console_protocol::pb::server_frame::Body;
use proptest::prelude::*;

use super::client::expected_row;

use super::{Bed, Outbound, PublisherLimits, Rig, Stage, SubscriberId, o};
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

#[test]
fn unsubscribing_answers_the_requests_that_were_waiting() {
    let (mut stage, closed, _open) = stage(PublisherLimits::default());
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
    assert_eq!(fetch(&mut stage, 4, &ask), Ok(None));
    stage.out.clear();
    stage.publisher.unsubscribe(SUB, &mut stage.out);
    let answered: Vec<(u64, i32)> = stage
        .out
        .iter()
        .filter_map(|message| match message {
            Outbound::Reply { request_id, body: Body::Error(error), .. } => {
                Some((*request_id, error.code))
            }
            _ => None,
        })
        .collect();
    let code = pb::ErrorCode::InvalidRequest as i32;
    assert_eq!(answered, [(3, code), (4, code)], "no request is left without an answer");
    assert_eq!(stage.publisher.subscriber_count(), 0);
}

/// What one step of the interleaving property does.
#[derive(Debug, Clone)]
enum Step {
    /// Output to the open block.
    Print(u8),
    /// A row request for the newest block or the oldest one.
    Fetch {
        newest: bool,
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
        5 => (1u8..4).prop_map(Step::Print),
        5 => (any::<bool>(), 0u8..12, 0u8..8)
            .prop_map(|(newest, first_row, max_rows)| Step::Fetch { newest, first_row, max_rows }),
        2 => any::<bool>().prop_map(Step::Sync),
        1 => Just(Step::Next),
        1 => (10u8..60).prop_map(Step::Resize),
        1 => any::<bool>().prop_map(Step::Backlog),
        2 => Just(Step::Tick),
    ]
}

/// The ordering rule of contract C-1.2, checked on the order of `out`: a client that applies
/// the stream in order finds each block at exactly the revision of every row response when
/// the response arrives, and the rows are those of that revision.
fn ordered<B: Bed>(bed: &mut B, steps: Vec<Step>, tail_blocks: u32) -> Result<(), TestCaseError> {
    const COLS: u16 = 20;
    let document = bed.document().to_bytes().to_vec();
    // The revision of each block as the stream has told it so far.
    let mut told: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut asked: HashMap<u64, pb::BlockRowsRequest> = HashMap::new();
    let mut next_id = 10;
    let mut last_seq = 0;
    let mut subscribed = false;

    let subscribe = pb::DocumentSubscribeRequest {
        document_id: document.clone(),
        window: Some(pb::ViewportWindow { follow_tail: true, tail_blocks, ..Default::default() }),
        cols: u32::from(COLS),
        ..Default::default()
    };
    bed.with(|publisher, source, now, out| {
        publisher.subscribe(source, SUB, 1, &subscribe, *now, out)
    })
    .expect("a valid request");

    for step in steps.into_iter().map(Some).chain([None]) {
        let blocks = bed.blocks();
        match step {
            Some(Step::Print(lines)) => bed.output(usize::from(lines)),
            Some(Step::Fetch { newest, first_row, max_rows }) => {
                next_id += 1;
                let block = if newest { blocks.last() } else { blocks.first() };
                let ask = pb::BlockRowsRequest {
                    document_id: document.clone(),
                    block_id: block.map(|block| block.to_bytes().to_vec()).unwrap_or_default(),
                    first_row: u64::from(first_row),
                    max_rows: u32::from(max_rows),
                    cols: u32::from(COLS),
                };
                let accepted = bed.with(|publisher, source, now, out| {
                    publisher.fetch_rows(source, SUB, next_id, &ask, *now, out).is_ok()
                });
                if accepted {
                    asked.insert(next_id, ask);
                }
            }
            Some(Step::Sync(on)) => bed.synchronize(on),
            Some(Step::Next) => bed.next_block(),
            Some(Step::Resize(cols)) => bed.resize_pty(u16::from(cols)),
            Some(Step::Backlog(slow)) => bed.with(|publisher, _, _, _| {
                publisher.set_backlog(SUB, if slow { usize::MAX / 2 } else { 0 });
            }),
            Some(Step::Tick) => {
                bed.with(|publisher, source, now, out| publisher.tick(source, *now, out))
            }
            // At the end: whatever still waits is answered once the update has ended.
            None => {
                bed.synchronize(false);
                bed.with(|publisher, source, now, out| {
                    publisher.set_backlog(SUB, 0);
                    *now = Timestamp(now.0 + 10_000);
                    publisher.tick(source, *now, out);
                });
            }
        }

        let result: Result<(), TestCaseError> = bed.with(|_, source, _, out| {
            for message in out.drain(..) {
                match message {
                    Outbound::Reply { body: Body::DocumentSubscribe(page), .. } => {
                        prop_assert!(page.snapshot && !page.more, "one page");
                        last_seq = page.resume_seq;
                        subscribed = true;
                        for info in &page.blocks {
                            told.insert(info.block_id.clone(), info.revision);
                        }
                    }
                    Outbound::Stream { body: Body::DocumentDelta(delta), .. } => {
                        prop_assert!(subscribed);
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
                        let closed = source.block_lifecycle(id).unwrap().is_closed();
                        // Rows of an open block are not shown during a synchronized update.
                        prop_assert!(closed || !source.synchronized_update());
                        let cols = if closed { COLS } else { source.pty_size().0 };
                        prop_assert_eq!(Some(rows.row_count), source.row_count(id, cols));
                        let expected: Vec<String> = source
                            .rows(id, cols, ask.first_row, ask.max_rows)
                            .unwrap()
                            .iter()
                            .map(|row| expected_row(row).text)
                            .collect();
                        let got: Vec<String> =
                            rows.rows.iter().map(|row| row.text.clone()).collect();
                        prop_assert_eq!(got, expected);
                    }
                    Outbound::Reply { request_id, body: Body::Error(_), .. } => {
                        asked.remove(&request_id);
                    }
                    _ => {}
                }
            }
            Ok(())
        });
        result?;
    }
    prop_assert!(asked.is_empty(), "{} requests were never answered", asked.len());
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: super::cases(400), ..ProptestConfig::default() })]

    #[test]
    fn every_row_response_stands_between_the_deltas_of_its_revision(
        steps in proptest::collection::vec(step(), 1..60),
        in_window in any::<bool>(),
    ) {
        let mut stage = Stage::new(40, 8, PublisherLimits::default());
        let lines: Vec<String> = (0..30).map(|n| format!("closed line {n}")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        stage.source.seed(BlockKind::GenericOutput, &lines, true);
        let open = stage.source.open(BlockKind::GenericOutput, None);
        stage.source.print(open, &["open line 0"]);
        stage.publish();
        ordered(&mut stage, steps, if in_window { 4 } else { 0 })?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: super::cases(150), ..ProptestConfig::default() })]

    /// The same against the real engine, whose synchronized updates hold back its own hints.
    #[test]
    fn every_row_response_of_the_real_engine_stands_between_the_deltas_of_its_revision(
        steps in proptest::collection::vec(step(), 1..60),
        in_window in any::<bool>(),
    ) {
        let mut rig = Rig::new(40, 6, PublisherLimits::default());
        rig.feed([o("A"), "$ ".into(), o("B"), "first\r\n".into(), o("C")].concat());
        rig.feed("a line that is longer than twenty columns\r\n".repeat(9));
        rig.feed([o("D;0"), o("A"), "$ ".into(), o("B"), "second\r\n".into(), o("C")].concat());
        ordered(&mut rig, steps, if in_window { 4 } else { 0 })?;
    }
}
