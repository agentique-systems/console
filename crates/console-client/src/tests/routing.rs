//! The router, frame by frame (spec §6.5): ordering, bounds, and frames no daemon should send.

use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use console_domain::{DocumentId, ResourceId};
use console_protocol::{RemoteError, pb};
use pb::server_frame::Body as Reply;
use proptest::prelude::*;
use prost::Message as _;

use crate::client::{ClientEvent, DisconnectReason};
use crate::error::ClientError;
use crate::fake::{
    block, delta, frame, replay, rows_request, rows_response, session_event, snapshot_page,
    subscribe_request, window_request, window_response, wire_session,
};
use crate::route::{Router, StreamRequest};
use crate::session::OperationId;
use crate::stream::{
    Failure, InputReplies, MAX_DELTA_OPS, MAX_OUTSTANDING_INPUTS, MAX_PAGE_BLOCKS,
    MAX_STREAM_REQUESTS, STREAM_QUEUE_BYTES, STREAM_QUEUE_ITEMS, StreamEnd, StreamItem,
    StreamQueue,
};
use crate::{ClientStats, MAX_SESSIONS};

use super::{label, labels};

/// Everything the queue holds now, and its end if it has ended.
fn drain(queue: &StreamQueue) -> (Vec<StreamItem>, Option<StreamEnd>) {
    let mut items = Vec::new();
    loop {
        match queue.try_recv() {
            Ok(Some(item)) => items.push(item),
            Ok(None) => return (items, None),
            Err(end) => return (items, Some(end)),
        }
    }
}

/// A router with an open stream. The tests set `first_row` of a rows request and `cols` of a
/// window or subscribe request to the request id, which is how [`label`] tells them apart.
fn open() -> (Router, u64, Arc<StreamQueue>) {
    let mut router = Router::new();
    let (generation, queue) = router.open_stream();
    (router, generation, queue)
}

fn subscribe(router: &mut Router, generation: u64, id: u64, document: DocumentId) {
    let request = subscribe_request(document, id as u32);
    router
        .register_stream(id, generation, StreamRequest::Subscribe(request), Instant::now())
        .unwrap();
}

fn rows(
    router: &mut Router,
    generation: u64,
    id: u64,
    document: DocumentId,
) -> pb::BlockRowsRequest {
    let request = rows_request(document, id, 8);
    router
        .register_stream(id, generation, StreamRequest::Rows(request.clone()), Instant::now())
        .unwrap();
    request
}

fn window(
    router: &mut Router,
    generation: u64,
    id: u64,
    document: DocumentId,
) -> pb::DocumentSetWindowRequest {
    let request = window_request(document, id as u32);
    router
        .register_stream(id, generation, StreamRequest::Window(request.clone()), Instant::now())
        .unwrap();
    request
}

fn page(id: u64, page: u32, more: bool) -> pb::ServerFrame {
    snapshot_page(id, page, more, 2, 6, 10)
}

fn remote_error(id: u64, code: pb::ErrorCode) -> pb::ServerFrame {
    frame(id, Reply::Error(RemoteError::new(code, "refused").into()))
}

#[test]
fn a_snapshot_of_three_pages_arrives_page_by_page_with_its_request() {
    let document = DocumentId::new();
    let (mut router, generation, queue) = open();
    subscribe(&mut router, generation, 7, document);
    for (number, more) in [(0, true), (1, true), (2, false)] {
        router.dispatch(page(7, number, more), Instant::now());
    }
    let (items, end) = drain(&queue);
    assert_eq!(end, None);
    assert_eq!(labels(&items), ["P0", "P1", "P2"]);
    for item in &items {
        let StreamItem::Subscribed { request, page } = item else { unreachable!() };
        assert_eq!(*request, subscribe_request(document, 7), "each page comes with its request");
        assert_eq!((page.blocks.len(), page.total_blocks, page.resume_seq), (2, 6, 10));
    }
    // The last page made the subscription live: no deadline, still routable, and a page
    // after the last other than page 0 is dropped and counted.
    assert_eq!((router.timed(), router.subscription_count()), (0, 1));
    router.dispatch(page(7, 3, false), Instant::now());
    router.dispatch(page(7, 1, true), Instant::now());
    assert_eq!(drain(&queue).0, []);
    assert_eq!(router.stats().unmatched_replies, 2);
}

/// After an internal inconsistency the daemon sends a new snapshot, page 0 under the id of
/// the original subscribe request, to a subscriber that has gone live (contract C-1.4).
#[test]
fn a_resync_snapshot_of_a_live_subscription_is_delivered() {
    let document = DocumentId::new();
    let (mut router, generation, queue) = open();
    subscribe(&mut router, generation, 4, document);
    router.dispatch(page(4, 0, false), Instant::now());
    router.dispatch(delta(document, 11), Instant::now());
    // The resync: three pages, a delta between them, a stray page after the last.
    router.dispatch(page(4, 0, true), Instant::now());
    assert_eq!(router.timed(), 1, "a page is due again");
    router.dispatch(delta(document, 12), Instant::now());
    router.dispatch(page(4, 1, true), Instant::now());
    router.dispatch(page(4, 2, false), Instant::now());
    router.dispatch(page(4, 3, false), Instant::now());
    // And another resync, in one page.
    router.dispatch(page(4, 0, false), Instant::now());
    let (items, end) = drain(&queue);
    assert_eq!(end, None);
    assert_eq!(labels(&items), ["P0", "D11", "P0", "D12", "P1", "P2", "P0"]);
    for item in &items {
        if let StreamItem::Subscribed { request, .. } = item {
            assert_eq!(*request, subscribe_request(document, 4), "with the original request");
        }
    }
    assert_eq!(router.stats().unmatched_replies, 1);
    assert_eq!((router.timed(), router.subscription_count()), (0, 1));
}

/// A live subscription never times out and does not count against the bound on unanswered
/// requests; a resync whose next page does not come times out like any request.
#[test]
fn a_live_subscription_has_no_deadline_and_takes_no_place_among_unanswered_requests() {
    let document = DocumentId::new();
    let timeout = Duration::from_secs(30);
    let start = Instant::now();
    let (mut router, generation, queue) = open();
    subscribe(&mut router, generation, 1, document);
    router.dispatch(page(1, 0, false), start);
    router.expire(start + Duration::from_secs(3_600), timeout);
    assert_eq!(drain(&queue).0.len(), 1, "only the page: no timeout");
    for id in 2..2 + MAX_STREAM_REQUESTS as u64 {
        rows(&mut router, generation, id, document);
    }
    let over = router.register_stream(0, generation, StreamRequest::Sessions, start);
    assert!(matches!(over, Err(ClientError::TooManyRequests { .. })), "{over:?}");
    let (generation, queue) = router.open_stream();
    subscribe(&mut router, generation, 9_000, document);
    router.dispatch(page(9_000, 0, false), start);
    let resync = start + Duration::from_secs(100);
    router.dispatch(page(9_000, 0, true), resync);
    router.expire(resync + timeout - Duration::from_secs(1), timeout);
    router.expire(resync + timeout, timeout);
    let (items, _) = drain(&queue);
    assert_eq!(labels(&items), ["P0", "P0", "F9000"]);
    assert!(matches!(&items[2], StreamItem::SubscribeFailed { failure: Failure::Timeout(_), .. }));
    assert_eq!(router.subscription_count(), 0);
}

#[test]
fn a_restarted_snapshot_is_handed_on_as_it_arrives() {
    let (mut router, generation, queue) = open();
    subscribe(&mut router, generation, 3, DocumentId::new());
    let wire = [(0, true), (1, true), (0, true), (1, true), (2, false)];
    for (number, more) in wire {
        router.dispatch(page(3, number, more), Instant::now());
    }
    assert_eq!(labels(&drain(&queue).0), ["P0", "P1", "P0", "P1", "P2"]);
    assert_eq!(router.stats(), ClientStats::default(), "nothing was dropped");
}

/// Every way three pages, two deltas and a session event can be interleaved on the wire is
/// delivered exactly in wire order.
#[test]
fn deltas_interleaved_with_pages_keep_wire_order_in_every_order() {
    let document = DocumentId::new();
    let session = ResourceId::new();
    let pages = [page(1, 0, true), page(1, 1, true), page(1, 2, false)];
    let pages_labels = ["P0", "P1", "P2"];
    let others = [delta(document, 11), session_event(session, 80), delta(document, 12)];
    let others_labels = ["D11", "E80", "D12"];
    let mut orders = 0;
    // Bit n of `mask` set: slot n of six is the next page.
    for mask in 0u32..64 {
        if mask.count_ones() != 3 {
            continue;
        }
        orders += 1;
        let (mut router, generation, queue) = open();
        subscribe(&mut router, generation, 1, document);
        let (mut p, mut o) = (0, 0);
        let mut expected = Vec::new();
        for slot in 0..6 {
            if mask & (1 << slot) != 0 {
                router.dispatch(pages[p].clone(), Instant::now());
                expected.push(pages_labels[p]);
                p += 1;
            } else {
                router.dispatch(others[o].clone(), Instant::now());
                expected.push(others_labels[o]);
                o += 1;
            }
        }
        assert_eq!(labels(&drain(&queue).0), expected, "mask {mask:06b}");
    }
    assert_eq!(orders, 20);
}

#[test]
fn rows_and_window_answers_sit_between_the_deltas_they_were_sent_between() {
    let document = DocumentId::new();
    let (mut router, generation, queue) = open();
    let asked = rows(&mut router, generation, 5, document);
    let moved = window(&mut router, generation, 6, document);
    router.dispatch(delta(document, 1), Instant::now());
    router.dispatch(rows_response(5, &asked, 3, 9), Instant::now());
    router.dispatch(delta(document, 2), Instant::now());
    // An empty window is a valid answer (contract C-1.4, clarified).
    let mut empty = window_response(6, &moved, 1000);
    if let Some(Reply::DocumentSetWindow(response)) = &mut empty.body {
        response.window = None;
    }
    router.dispatch(empty, Instant::now());
    router.dispatch(delta(document, 3), Instant::now());
    let (items, _) = drain(&queue);
    assert_eq!(labels(&items), ["D1", "R5", "D2", "W6", "D3"]);
    let StreamItem::Rows { request, response } = &items[1] else { unreachable!() };
    assert_eq!((request, response.rows.len(), response.revision), (&asked, 3, 9));
    let StreamItem::Window { request, response } = &items[3] else { unreachable!() };
    assert_eq!((request, response.window.as_ref(), response.cols), (&moved, None, 1000));
}

#[test]
fn errors_settle_each_kind_of_request_in_its_place() {
    let document = DocumentId::new();
    let (mut router, generation, queue) = open();
    subscribe(&mut router, generation, 1, document);
    rows(&mut router, generation, 2, document);
    window(&mut router, generation, 3, document);
    let now = Instant::now();
    // Registered but not (yet) on the wire: it supersedes nothing (see `supersede`).
    router.register_stream(4, generation, StreamRequest::Unsubscribe(document), now).unwrap();
    router.register_stream(5, generation, StreamRequest::Sessions, now).unwrap();
    for id in [1, 2, 3, 4, 5] {
        router.dispatch(remote_error(id, pb::ErrorCode::NotFound), Instant::now());
    }
    let (items, _) = drain(&queue);
    let refused = Failure::Remote(RemoteError::new(pb::ErrorCode::NotFound, "refused"));
    assert_eq!(labels(&items), ["F1", "F2", "F3", "UF", "LF"]);
    for item in &items {
        let failure = match item {
            StreamItem::SubscribeFailed { failure, .. }
            | StreamItem::RowsFailed { failure, .. }
            | StreamItem::WindowFailed { failure, .. }
            | StreamItem::UnsubscribeFailed { failure, .. }
            | StreamItem::SessionsFailed(failure) => failure,
            other => panic!("{other:?}"),
        };
        assert_eq!(*failure, refused);
    }
    assert_eq!(router.stats(), ClientStats::default());
    assert_eq!(router.timed(), 0, "every request is settled once");
    assert_eq!(router.subscription_count(), 0, "a refused subscribe request is gone");
}

#[test]
fn a_newer_subscribe_or_an_unsubscribe_on_the_wire_supersedes_the_older_ones() {
    let document = DocumentId::new();
    let bytes = document.to_bytes().to_vec();
    let (mut router, generation, queue) = open();
    subscribe(&mut router, generation, 1, document);
    router.dispatch(page(1, 0, true), Instant::now());
    // Another document's request is not touched.
    subscribe(&mut router, generation, 9, DocumentId::new());
    subscribe(&mut router, generation, 2, document);
    // Registered, not yet written: the older request still takes its pages.
    router.dispatch(page(1, 1, true), Instant::now());
    router.supersede(generation, 2, &bytes);
    assert_eq!(router.stats().superseded_requests, 1, "request 1 was half-answered");
    router.dispatch(page(1, 2, false), Instant::now());
    router.dispatch(page(2, 0, false), Instant::now());
    router.dispatch(page(9, 0, true), Instant::now());

    let now = Instant::now();
    router.register_stream(3, generation, StreamRequest::Unsubscribe(document), now).unwrap();
    router.supersede(generation, 3, &bytes);
    assert_eq!(router.stats().superseded_requests, 1, "request 2 was live: not given up");
    // A resync of the live request 2 is no longer taken.
    router.dispatch(page(2, 0, false), now);
    router.dispatch(frame(3, Reply::DocumentUnsubscribe(Default::default())), now);
    let (items, _) = drain(&queue);
    assert_eq!(labels(&items), ["P0", "P1", "P0", "P0", "U"]);
    let StreamItem::Unsubscribed { document: gone } = &items[4] else { unreachable!() };
    assert_eq!(*gone, document);
    assert_eq!(router.stats().unmatched_replies, 2);
    assert_eq!(router.subscription_count(), 1, "request 9 of the other document");
}

/// A subscribe request that is refused, or whose write fails, leaves the older one intact; and
/// an older request id never supersedes a newer one.
#[test]
fn only_a_subscribe_request_on_the_wire_supersedes_and_only_older_ones() {
    let document = DocumentId::new();
    let bytes = document.to_bytes().to_vec();
    let (mut router, generation, queue) = open();
    subscribe(&mut router, generation, 1, document);
    router.dispatch(page(1, 0, false), Instant::now());
    for id in 2..2 + MAX_STREAM_REQUESTS as u64 {
        rows(&mut router, generation, id, document);
    }
    let request = StreamRequest::Subscribe(subscribe_request(document, 5_000));
    let refused = router.register_stream(5_000, generation, request.clone(), Instant::now());
    assert!(matches!(refused, Err(ClientError::TooManyRequests { .. })), "{refused:?}");
    // The write of a registered request fails: the request is forgotten, nothing superseded.
    router.forget(2);
    router.register_stream(5_001, generation, request, Instant::now()).unwrap();
    router.forget(5_001);
    router.dispatch(page(1, 0, false), Instant::now());
    // Request 7_000 was written after request 6_000; their supersede steps run in the
    // other order.
    router.forget(3);
    router.forget(4);
    subscribe(&mut router, generation, 6_000, document);
    subscribe(&mut router, generation, 7_000, document);
    router.supersede(generation, 7_000, &bytes);
    router.supersede(generation, 6_000, &bytes);
    router.dispatch(page(7_000, 0, false), Instant::now());
    router.dispatch(page(6_000, 0, false), Instant::now());
    // A supersede step of another stream does nothing.
    router.supersede(generation + 1, 8_000, &bytes);
    router.dispatch(page(7_000, 0, false), Instant::now());
    let (items, _) = drain(&queue);
    assert_eq!(labels(&items), ["P0", "P0", "P0", "P0"]);
    let cols = |item: &StreamItem| match item {
        StreamItem::Subscribed { request, .. } => request.cols,
        other => panic!("{other:?}"),
    };
    assert_eq!(items.iter().map(cols).collect::<Vec<_>>(), [1, 1, 7_000, 7_000]);
    assert_eq!(router.stats().unmatched_replies, 1, "the page of request 6_000");
}

#[test]
fn session_and_document_traffic_goes_to_the_ordered_stream_only() {
    let document = DocumentId::new();
    let (mut router, _generation, queue) = open();
    let (sender, events) = mpsc::sync_channel(16);
    router.subscribe(sender);
    let toy = pb::ToyEvent { resource_id: Vec::new(), seq: 1, value: 2 };
    router.dispatch(delta(document, 1), Instant::now());
    router.dispatch(session_event(ResourceId::new(), 5), Instant::now());
    router.dispatch(frame(0, Reply::ToyEvent(toy.clone())), Instant::now());
    assert_eq!(labels(&drain(&queue).0), ["D1", "E5"]);
    assert_eq!(events.try_recv(), Ok(ClientEvent::Stream(Box::new(Reply::ToyEvent(toy)))));
    assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Empty));
}

/// The stream's byte bound counts what items decode to: a frame of empty entries is counted
/// at its decoded size, and one larger than the whole bound is dropped and counted.
#[test]
fn the_byte_bound_counts_decoded_memory_not_wire_bytes() {
    let document = DocumentId::new();
    let empty_rows = |seq, rows: usize| {
        let mut frame = delta(document, seq);
        if let Some(Reply::DocumentDelta(delta)) = &mut frame.body {
            let rows = pb::RowsDelta { rows: vec![pb::Row::default(); rows], ..Default::default() };
            delta.ops = vec![pb::DocumentOp { op: Some(pb::document_op::Op::Rows(rows)) }];
        }
        frame
    };
    let row = size_of::<pb::Row>();
    // One delta whose rows alone exceed the bound: dropped, a gap the model notices.
    let (mut router, generation, queue) = open();
    router.dispatch(empty_rows(1, STREAM_QUEUE_BYTES / row + 1), Instant::now());
    // A row answer of that size fails its request.
    let mut asked = rows_request(document, 1, 1);
    asked.max_rows = 1;
    router
        .register_stream(1, generation, StreamRequest::Rows(asked.clone()), Instant::now())
        .unwrap();
    let mut huge = rows_response(1, &asked, 0, 1);
    if let Some(Reply::BlockRows(response)) = &mut huge.body {
        let runs =
            vec![pb::StyleRun::default(); STREAM_QUEUE_BYTES / size_of::<pb::StyleRun>() + 1];
        response.rows = vec![pb::Row { runs, ..Default::default() }];
    }
    router.dispatch(huge, Instant::now());
    router.dispatch(delta(document, 2), Instant::now());
    let (items, end) = drain(&queue);
    assert_eq!(end, None);
    assert_eq!(labels(&items), ["F1", "D2"]);
    assert!(matches!(&items[0], StreamItem::RowsFailed { failure: Failure::Oversized, .. }));
    assert_eq!(router.stats().oversized_messages, 2);

    // Three deltas of a third of the bound each: two fit, the third ends the stream, long
    // before their wire size (two bytes a row) would have.
    let third = STREAM_QUEUE_BYTES / 3 / row;
    for seq in 3..=5 {
        let frame = empty_rows(seq, third);
        assert!(frame.encoded_len() < STREAM_QUEUE_BYTES / 20);
        router.dispatch(frame, Instant::now());
    }
    let (items, end) = drain(&queue);
    assert_eq!(labels(&items), ["D3", "D4"]);
    assert_eq!(end, Some(StreamEnd::Lagged));
}

#[test]
fn a_consumer_that_falls_behind_gets_what_fitted_then_lagged_never_a_gap() {
    let document = DocumentId::new();
    let (mut router, generation, queue) = open();
    rows(&mut router, generation, 1, document);
    let mut events = Vec::new();
    let (sender, receiver) = mpsc::sync_channel(STREAM_QUEUE_ITEMS * 2);
    router.subscribe(sender);
    for seq in 1..=STREAM_QUEUE_ITEMS as u64 + 5 {
        router.dispatch(delta(document, seq), Instant::now());
    }
    let (items, end) = drain(&queue);
    assert_eq!(end, Some(StreamEnd::Lagged));
    assert_eq!(items.len(), STREAM_QUEUE_ITEMS);
    for (n, item) in items.iter().enumerate() {
        assert_eq!(label(item), format!("D{}", n + 1), "in order, without a hole");
    }
    let stats = router.stats();
    assert_eq!((stats.lagged_streams, stats.unrouted_frames), (1, 4));
    // The stream's requests are void, and it takes no new ones.
    assert_eq!(router.timed(), 0);
    let refused = router.register_stream(2, generation, StreamRequest::Sessions, Instant::now());
    assert!(matches!(refused, Err(ClientError::StreamClosed)), "{refused:?}");
    // The receivers of `Client::events` get none of it: deltas go to the ordered stream only.
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    assert_eq!(events, []);
    // A new stream works.
    let (generation, queue) = router.open_stream();
    subscribe(&mut router, generation, 3, document);
    router.dispatch(replay(3, 9), Instant::now());
    assert_eq!(labels(&drain(&queue).0), ["P0"]);
}

#[test]
fn opening_or_dropping_a_stream_ends_the_old_one_and_voids_its_requests() {
    let document = DocumentId::new();
    let (mut router, first, old) = open();
    rows(&mut router, first, 1, document);
    let (second, new) = router.open_stream();
    assert_eq!(drain(&old), (Vec::new(), Some(StreamEnd::Replaced)));
    assert_eq!(router.timed(), 0);
    let stale = router.register_stream(2, first, StreamRequest::Sessions, Instant::now());
    assert!(matches!(stale, Err(ClientError::StreamClosed)));
    rows(&mut router, second, 3, document);
    router.drop_stream(first);
    assert_eq!(router.timed(), 1, "dropping an old generation does nothing");
    router.drop_stream(second);
    assert_eq!(router.timed(), 0);
    assert_eq!(drain(&new).1, Some(StreamEnd::Replaced));
    router.dispatch(delta(document, 1), Instant::now());
    assert_eq!(router.stats().unrouted_frames, 1);
}

#[test]
fn unanswered_requests_and_inputs_time_out_in_their_place() {
    let document = DocumentId::new();
    let timeout = Duration::from_secs(30);
    let start = Instant::now();
    let (mut router, generation, queue) = open();
    let asked = rows_request(document, 1, 8);
    router.register_stream(1, generation, StreamRequest::Rows(asked.clone()), start).unwrap();
    let later = start + Duration::from_secs(10);
    let request = subscribe_request(document, 2);
    router.register_stream(2, generation, StreamRequest::Subscribe(request), later).unwrap();
    let key = OperationId::fresh();
    let session = ResourceId::new();
    router.register_input(3, key, session, start).unwrap();

    router.expire(start + Duration::from_secs(29), timeout);
    assert_eq!(drain(&queue).0, []);
    router.dispatch(delta(document, 1), start + Duration::from_secs(29));
    router.expire(start + timeout, timeout);
    // A page refreshes the subscribe request's deadline.
    router.dispatch(page(2, 0, true), start + Duration::from_secs(35));
    router.expire(start + Duration::from_secs(64), timeout);
    assert_eq!(router.timed(), 1);
    router.expire(start + Duration::from_secs(65), timeout);
    let (items, _) = drain(&queue);
    assert_eq!(labels(&items), ["D1", "F1", "P0", "F2"]);
    assert!(
        matches!(&items[1], StreamItem::RowsFailed { failure: Failure::Timeout(t), .. } if *t == timeout)
    );
    let replies = InputReplies::new(router.inputs());
    let reply = replies.try_recv().unwrap().unwrap();
    assert_eq!(
        (reply.key, reply.session, reply.result),
        (key, session, Err(Failure::Timeout(timeout)))
    );
    assert_eq!(router.stats().timed_out_requests, 3);
    // A late answer is a stray.
    router.dispatch(rows_response(1, &asked, 1, 1), Instant::now());
    assert_eq!(router.stats().unmatched_replies, 1);
}

#[test]
fn input_replies_carry_the_key_and_the_bound_on_outstanding_inputs_holds() {
    let session = ResourceId::new();
    let mut router = Router::new();
    let replies = InputReplies::new(router.inputs());
    let keys: Vec<OperationId> =
        (0..MAX_OUTSTANDING_INPUTS).map(|_| OperationId::fresh()).collect();
    for (n, key) in keys.iter().enumerate() {
        router.register_input(n as u64 + 1, *key, session, Instant::now()).unwrap();
    }
    let over = router.register_input(9_999, OperationId::fresh(), session, Instant::now());
    assert!(
        matches!(over, Err(ClientError::InputBacklog { limit: MAX_OUTSTANDING_INPUTS })),
        "{over:?}"
    );
    // An answer alone does not make room: its reply is still owed to the consumer.
    let answer = |seq| Reply::SessionInput(pb::SessionInputResponse { input_seq: seq });
    router.dispatch(frame(1, answer(41)), Instant::now());
    router.dispatch(remote_error(2, pb::ErrorCode::QuotaExceeded), Instant::now());
    router.dispatch(frame(3, Reply::Ping(pb::PingResponse { nonce: 0 })), Instant::now());
    assert_eq!(replies.outstanding(), MAX_OUTSTANDING_INPUTS);
    assert!(router.register_input(9_999, OperationId::fresh(), session, Instant::now()).is_err());

    let first = replies.try_recv().unwrap().unwrap();
    assert_eq!((first.key, first.session, first.result), (keys[0], session, Ok(41)));
    let quota = RemoteError::new(pb::ErrorCode::QuotaExceeded, "refused");
    assert_eq!(replies.try_recv().unwrap().unwrap().result, Err(Failure::Remote(quota)));
    assert_eq!(replies.try_recv().unwrap().unwrap().result, Err(Failure::UnexpectedReply));
    assert_eq!(router.stats().mismatched_replies, 1);
    assert_eq!(replies.outstanding(), MAX_OUTSTANDING_INPUTS - 3);
    assert_eq!(replies.try_recv(), Ok(None));
    router.register_input(9_999, OperationId::fresh(), session, Instant::now()).unwrap();

    // When the connection ends, the unanswered inputs are no longer outstanding.
    router.close(DisconnectReason::Remote);
    assert_eq!(replies.outstanding(), 0);
    assert_eq!(replies.try_recv(), Err(DisconnectReason::Remote));
}

#[test]
fn the_stream_takes_a_bounded_number_of_unanswered_requests() {
    let document = DocumentId::new();
    let (mut router, generation, _queue) = open();
    for id in 1..=MAX_STREAM_REQUESTS as u64 {
        rows(&mut router, generation, id, document);
    }
    let over = router.register_stream(0, generation, StreamRequest::Sessions, Instant::now());
    assert!(
        matches!(over, Err(ClientError::TooManyRequests { limit: MAX_STREAM_REQUESTS })),
        "{over:?}"
    );
}

#[test]
fn the_end_of_the_connection_reaches_every_waiter() {
    let document = DocumentId::new();
    let (mut router, generation, queue) = open();
    subscribe(&mut router, generation, 1, document);
    router.dispatch(page(1, 0, true), Instant::now());
    let (waiter, reply) = mpsc::sync_channel(1);
    router.register_waiter(2, waiter).unwrap();
    let (sender, events) = mpsc::sync_channel(4);
    router.subscribe(sender);
    router.close(DisconnectReason::Remote);
    router.close(DisconnectReason::Local);

    let gone = StreamEnd::Disconnected(DisconnectReason::Remote);
    let (items, end) = drain(&queue);
    assert_eq!((labels(&items), end), (vec!["P0".to_owned()], Some(gone.clone())));
    assert_eq!(drain(&queue), (Vec::new(), Some(gone.clone())), "the end stays");
    assert_eq!(reply.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert_eq!(events.try_recv(), Ok(ClientEvent::Disconnected(DisconnectReason::Remote)));
    // Everything later learns it at once.
    let (waiter, _reply) = mpsc::sync_channel(1);
    assert!(matches!(router.register_waiter(3, waiter), Err(ClientError::Disconnected)));
    let input = router.register_input(4, OperationId::fresh(), ResourceId::new(), Instant::now());
    assert!(matches!(input, Err(ClientError::Disconnected)));
    let (_, born_ended) = router.open_stream();
    assert_eq!(drain(&born_ended), (Vec::new(), Some(gone)));
}

#[test]
fn queued_pages_are_delivered_before_the_end_of_the_connection() {
    let (mut router, generation, queue) = open();
    subscribe(&mut router, generation, 1, DocumentId::new());
    router.dispatch(page(1, 0, true), Instant::now());
    router.close(DisconnectReason::Remote);
    let (items, end) = drain(&queue);
    assert_eq!(labels(&items), ["P0"]);
    assert_eq!(end, Some(StreamEnd::Disconnected(DisconnectReason::Remote)));
}

#[test]
fn session_lists_and_events_are_taken_whole_or_dropped_and_counted() {
    let (mut router, generation, queue) = open();
    let now = Instant::now();
    let list = |id, sessions| {
        frame(id, Reply::SessionSubscribe(pb::SessionSubscribeResponse { sessions }))
    };
    for id in 1..=3 {
        router.register_stream(id, generation, StreamRequest::Sessions, now).unwrap();
    }
    router.dispatch(list(1, vec![wire_session(), wire_session()]), now);
    router.dispatch(list(2, vec![pb::SessionInfo::default(); MAX_SESSIONS + 1]), now);
    let mut broken = wire_session();
    broken.session_id = vec![1, 2];
    router.dispatch(list(3, vec![wire_session(), broken.clone()]), now);
    // Session events: a good one, one with a broken id, one without a description.
    let session = ResourceId::new();
    router.dispatch(session_event(session, 77), now);
    router.dispatch(frame(0, Reply::SessionEvent(pb::SessionEvent { session: Some(broken) })), now);
    router.dispatch(frame(0, Reply::SessionEvent(pb::SessionEvent { session: None })), now);
    let (items, _) = drain(&queue);
    assert_eq!(labels(&items), ["L2", "LF", "LF", "E77"]);
    assert_eq!(items[1], StreamItem::SessionsFailed(Failure::Oversized));
    assert_eq!(items[2], StreamItem::SessionsFailed(Failure::UnexpectedReply));
    let StreamItem::Session(info) = &items[3] else { unreachable!() };
    assert_eq!(info.session, session);
    let stats = router.stats();
    assert_eq!((stats.oversized_messages, stats.malformed_messages), (1, 3));
}

#[test]
fn hostile_frames_are_dropped_and_counted_never_a_panic() {
    let document = DocumentId::new();
    let (mut router, generation, queue) = open();
    let now = Instant::now();
    subscribe(&mut router, generation, 1, document);
    let asked = rows(&mut router, generation, 2, document);
    window(&mut router, generation, 3, document);
    // A reply for an id that was never used.
    router.dispatch(frame(424_242, Reply::Ping(pb::PingResponse { nonce: 1 })), now);
    // An oversized page fails its request instead of leaving the model waiting.
    let mut huge = page(1, 0, true);
    if let Some(Reply::DocumentSubscribe(response)) = &mut huge.body {
        response.blocks = vec![pb::BlockInfo::default(); MAX_PAGE_BLOCKS + 1];
    }
    router.dispatch(huge, now);
    // A later page of that request is a stray.
    router.dispatch(page(1, 1, false), now);
    // More rows than were asked for.
    router.dispatch(rows_response(2, &asked, 9, 1), now);
    // The wrong kind of reply.
    router.dispatch(frame(3, Reply::Ping(pb::PingResponse { nonce: 1 })), now);
    // A delta with more ops than a client takes is dropped; the model sees the gap.
    let mut flood = delta(document, 5);
    if let Some(Reply::DocumentDelta(delta)) = &mut flood.body {
        delta.ops = vec![pb::DocumentOp::default(); MAX_DELTA_OPS + 1];
    }
    router.dispatch(flood, now);
    // Stream frames without a body (a newer minor's message) are ignored.
    router.dispatch(pb::ServerFrame { request_id: 0, body: None }, now);
    router.dispatch(delta(document, 6), now);

    let (items, end) = drain(&queue);
    assert_eq!(end, None);
    assert_eq!(labels(&items), ["F1", "F2", "F3", "D6"]);
    assert!(matches!(&items[0], StreamItem::SubscribeFailed { failure: Failure::Oversized, .. }));
    assert!(matches!(&items[1], StreamItem::RowsFailed { failure: Failure::Oversized, .. }));
    assert!(matches!(
        &items[2],
        StreamItem::WindowFailed { failure: Failure::UnexpectedReply, .. }
    ));
    let stats = router.stats();
    assert_eq!(stats.unmatched_replies, 2);
    assert_eq!(stats.oversized_messages, 3);
    assert_eq!(stats.mismatched_replies, 1);
}

/// What one frame of the property test is.
#[derive(Debug, Clone, Copy)]
enum Op {
    Delta,
    Event,
    Rows(usize),
    Window(usize),
    Page { more: bool, restart: bool },
    Error(usize),
    Stray(u64),
    Unknown,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => Just(Op::Delta),
        1 => Just(Op::Event),
        2 => (0usize..8).prop_map(Op::Rows),
        1 => (0usize..4).prop_map(Op::Window),
        3 => (any::<bool>(), prop::bool::weighted(0.2))
            .prop_map(|(more, restart)| Op::Page { more, restart }),
        1 => (0usize..13).prop_map(Op::Error),
        1 => (0u64..1_000).prop_map(Op::Stray),
        1 => Just(Op::Unknown),
    ]
}

const ROWS: u64 = 100;
const WINDOWS: u64 = 200;
const SUBSCRIBE: u64 = 300;

proptest! {
    /// The ordering rule (crate::route): whatever the daemon sends, the stream holds exactly
    /// the frames that answer an open request, the pages of a subscription (a snapshot, a
    /// restart, a resync), and the stream frames, in wire order; every other frame is counted.
    #[test]
    fn the_stream_is_the_wire_order_of_what_it_takes(ops in prop::collection::vec(op(), 0..80)) {
        let document = DocumentId::new();
        let session = ResourceId::new();
        let (mut router, generation, queue) = open();
        let mut requests = Vec::new();
        for n in 0..8 {
            requests.push((ROWS + n, rows(&mut router, generation, ROWS + n, document)));
        }
        let windows: Vec<_> =
            (0..4).map(|n| (WINDOWS + n, window(&mut router, generation, WINDOWS + n, document))).collect();
        subscribe(&mut router, generation, SUBSCRIBE, document);
        let mut ids: Vec<u64> = (0..8).map(|n| ROWS + n).collect();
        ids.extend((0..4).map(|n| WINDOWS + n));
        ids.push(SUBSCRIBE);
        // The requests other than the subscribe request that are open.
        let mut open_ids: std::collections::HashSet<u64> =
            ids.iter().copied().filter(|id| *id != SUBSCRIBE).collect();
        // The subscribe request: `Some(true)` while a page is due, `Some(false)` while live,
        // `None` once it failed.
        let mut due: Option<bool> = Some(true);

        let (mut seq, mut cols, mut next_page, mut strays) = (0u64, 0u32, 0u32, 0u64);
        let mut expected = Vec::new();
        for op in ops {
            let (frame_out, (id, label)) = match op {
                Op::Delta => {
                    seq += 1;
                    expected.push(format!("D{seq}"));
                    router.dispatch(delta(document, seq), Instant::now());
                    continue;
                }
                Op::Event => {
                    cols += 1;
                    expected.push(format!("E{cols}"));
                    router.dispatch(session_event(session, cols), Instant::now());
                    continue;
                }
                Op::Unknown => {
                    router.dispatch(pb::ServerFrame { request_id: 0, body: None }, Instant::now());
                    continue;
                }
                Op::Page { more, restart } => {
                    let number = if restart { 0 } else { next_page };
                    let frame = page(SUBSCRIBE, number, more);
                    // Due: every page is taken. Live: only page 0. Failed: none.
                    let taken = match due {
                        Some(true) => true,
                        Some(false) => number == 0,
                        None => false,
                    };
                    if taken {
                        expected.push(format!("P{number}"));
                        next_page = number + 1;
                        due = Some(more);
                    } else {
                        strays += 1;
                    }
                    router.dispatch(frame, Instant::now());
                    continue;
                }
                Op::Rows(n) => {
                    let (id, request) = &requests[n];
                    (rows_response(*id, request, 2, 1), (*id, format!("R{id}")))
                }
                Op::Window(n) => {
                    let (id, request) = &windows[n];
                    (window_response(*id, request, 90), (*id, format!("W{id}")))
                }
                Op::Error(n) => {
                    let id = ids[n];
                    (remote_error(id, pb::ErrorCode::Internal), (id, format!("F{id}")))
                }
                Op::Stray(n) => {
                    let id = 1_000 + n;
                    (frame(id, Reply::Ping(pb::PingResponse { nonce: n })), (id, String::new()))
                }
            };
            if id == SUBSCRIBE {
                // Only errors are sent under the subscribe id here: they end it.
                if due.take().is_some() {
                    expected.push(label);
                } else {
                    strays += 1;
                }
            } else if open_ids.remove(&id) {
                expected.push(label);
            } else {
                strays += 1;
            }
            router.dispatch(frame_out, Instant::now());
        }
        let (items, end) = drain(&queue);
        prop_assert_eq!(end, None);
        prop_assert_eq!(labels(&items), expected);
        prop_assert_eq!(router.stats().unmatched_replies, strays);
        prop_assert_eq!(router.timed(), open_ids.len() + usize::from(due == Some(true)));
        prop_assert_eq!(router.subscription_count(), usize::from(due.is_some()));
    }

    /// No frame a daemon can send makes the router panic or exceed its bounds.
    #[test]
    fn arbitrary_frames_never_panic(
        frames in prop::collection::vec((0u64..6, prop::collection::vec(any::<u8>(), 0..64)), 0..40)
    ) {
        let document = DocumentId::new();
        let (mut router, generation, queue) = open();
        subscribe(&mut router, generation, 1, document);
        rows(&mut router, generation, 2, document);
        window(&mut router, generation, 3, document);
        router.register_stream(4, generation, StreamRequest::Sessions, Instant::now()).unwrap();
        router.register_input(5, OperationId::fresh(), ResourceId::new(), Instant::now()).unwrap();
        let (waiter, _reply) = mpsc::sync_channel(1);
        router.register_waiter(6, waiter).unwrap();
        let mut dispatched = 0usize;
        for (request_id, bytes) in frames {
            if let Ok(mut frame) = pb::ServerFrame::decode(bytes.as_slice()) {
                frame.request_id = request_id;
                router.dispatch(frame, Instant::now());
                dispatched += 1;
            }
        }
        prop_assert!(queue.len() <= dispatched);
        prop_assert!(router.timed() <= 5);
    }
}

#[test]
fn blocks_in_a_snapshot_page_are_handed_on_unchanged() {
    // The helper's blocks are what a daemon sends; the page is not rebuilt on the way.
    let (mut router, generation, queue) = open();
    subscribe(&mut router, generation, 1, DocumentId::new());
    let mut sent = page(1, 0, false);
    if let Some(Reply::DocumentSubscribe(response)) = &mut sent.body {
        response.blocks = vec![block(), block(), block()];
    }
    let Some(Reply::DocumentSubscribe(expected)) = sent.body.clone() else { unreachable!() };
    router.dispatch(sent, Instant::now());
    let (items, _) = drain(&queue);
    let StreamItem::Subscribed { page, .. } = &items[0] else { unreachable!() };
    assert_eq!(*page, expected);
}
