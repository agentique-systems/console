//! A client against the scripted daemon, over the real endpoint (spec §6.5).

use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use console_domain::{DocumentId, EnvPath, ExecEnv, LaunchSpec, ResourceId};
use console_protocol::error::DaemonVersions;
use console_protocol::{HandshakeError, ProtocolVersion, RemoteError, pb};
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;

use super::{label, labels};
use crate::client::{ClientEvent, DisconnectReason, Tunables};
use crate::error::ClientError;
use crate::fake::{
    Act, FakeDaemon, STEP, ack, after_handshake, connect_with, delta, error, frame, options,
    replay, rows_request, rows_response, session_event, snapshot_page, subscribe_request,
    unique_channel, window_request, window_response, wire_session,
};
use crate::session::{NewSession, OperationId, SessionInfo};
use crate::stream::{Failure, MAX_OUTSTANDING_INPUTS, STREAM_QUEUE_ITEMS, StreamEnd, StreamItem};
use crate::{Client, MAX_DELTA_OPS, MAX_SESSIONS};

/// Every frame after the handshake, as the daemon received it.
type Log = Arc<Mutex<Vec<pb::ClientFrame>>>;

fn new_log() -> Log {
    Arc::new(Mutex::new(Vec::new()))
}

fn logged(log: &Log) -> Vec<pb::ClientFrame> {
    log.lock().unwrap().clone()
}

fn new_session() -> NewSession {
    NewSession {
        launch: LaunchSpec {
            env: ExecEnv::Host,
            program: "pwsh.exe".into(),
            args: vec!["-NoLogo".into()],
            cwd: Some(EnvPath::Host("C:\\src".into())),
            env_overrides: vec![("A".into(), "b".into())],
        },
        cols: 80,
        rows: 24,
        disable_shell_integration: true,
    }
}

/// The next item of a stream, waiting at most [`STEP`].
fn next(stream: &crate::OrderedStream) -> Result<StreamItem, StreamEnd> {
    stream.recv_timeout(STEP).map(|item| item.expect("an item within the step"))
}

#[test]
fn session_requests_succeed_and_only_mutating_ones_carry_a_key() {
    let channel = unique_channel("sreq");
    let log = new_log();
    let seen = Arc::clone(&log);
    let created = wire_session();
    let answer = created.clone();
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| {
            seen.lock().unwrap().push(request.clone());
            let body = match &request.body {
                Some(Request::SessionCreate(_)) => {
                    Reply::SessionCreate(pb::SessionCreateResponse {
                        session: Some(answer.clone()),
                    })
                }
                Some(Request::SessionList(_)) => Reply::SessionList(pb::SessionListResponse {
                    sessions: vec![answer.clone(), wire_session()],
                }),
                Some(Request::SessionInput(_)) => {
                    Reply::SessionInput(pb::SessionInputResponse { input_seq: 17 })
                }
                // The daemon clamps the width.
                Some(Request::SessionResize(resize)) => {
                    Reply::SessionResize(pb::SessionResizeResponse {
                        cols: resize.cols.min(500),
                        rows: resize.rows,
                    })
                }
                Some(Request::SessionTerminate(_)) => {
                    Reply::SessionTerminate(pb::SessionTerminateResponse {})
                }
                _ => return Act::Close,
            };
            Act::Send(vec![frame(request.request_id, body)])
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let (create, input, terminate) =
        (OperationId::fresh(), OperationId::fresh(), OperationId::fresh());
    let info = client.session_create(create, &new_session()).unwrap();
    assert_eq!(info, SessionInfo::try_from(created.clone()).unwrap());
    let session = info.session;
    let list = client.session_list().unwrap();
    assert_eq!((list.len(), &list[0]), (2, &info));
    assert_eq!(client.session_input(input, session, b"ls\r").unwrap(), 17);
    let size = client.session_resize(session, 900, 50).unwrap();
    assert_eq!((size.cols, size.rows), (500, 50));
    client.session_terminate(terminate, session, true).unwrap();

    let frames = logged(&log);
    assert_eq!(frames.len(), 5);
    let keys: Vec<Vec<u8>> = frames.iter().map(|f| f.operation_id.clone()).collect();
    let key = |key: OperationId| key.to_bytes().to_vec();
    assert_eq!(keys, [key(create), Vec::new(), key(input), Vec::new(), key(terminate)]);
    let Some(Request::SessionCreate(sent)) = &frames[0].body else { panic!("{frames:?}") };
    assert_eq!((sent.cols, sent.rows, sent.disable_shell_integration), (80, 24, true));
    assert_eq!(sent.launch, Some(pb::LaunchSpec::try_from(&new_session().launch).unwrap()));
    let Some(Request::SessionInput(sent)) = &frames[2].body else { panic!("{frames:?}") };
    assert_eq!(
        (sent.session_id.as_slice(), sent.data.as_slice()),
        (&session.to_bytes()[..], &b"ls\r"[..])
    );
    let Some(Request::SessionTerminate(sent)) = &frames[4].body else { panic!("{frames:?}") };
    assert!(sent.force);
}

/// Every error code, for every request: a blocking call returns it, a request of the ordered
/// stream gets it as its failure, an input gets it as its reply.
#[test]
fn every_error_code_of_every_request_reaches_the_caller() {
    let channel = unique_channel("codes");
    let code = Arc::new(AtomicI32::new(0));
    let current = Arc::clone(&code);
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| {
            let code = pb::ErrorCode::try_from(current.load(Ordering::SeqCst)).unwrap();
            error(request.request_id, RemoteError::new(code, "refused"))
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let replies = client.input_replies();
    let (requests, stream) = client.open_stream();
    let session = ResourceId::new();
    let document = DocumentId::new();
    for raw in 0..=8 {
        let expected = pb::ErrorCode::try_from(raw).unwrap();
        code.store(raw, Ordering::SeqCst);
        let refused = RemoteError::new(expected, "refused");
        let remote = |result: Result<(), ClientError>, what: &str| match result {
            Err(ClientError::Remote(error)) => assert_eq!(error, refused, "{what}"),
            other => panic!("{what}: {other:?}"),
        };
        let key = OperationId::fresh();
        remote(client.session_create(key, &new_session()).map(drop), "create");
        remote(client.session_list().map(drop), "list");
        remote(client.session_input(key, session, b"x").map(drop), "input");
        remote(client.session_resize(session, 80, 24).map(drop), "resize");
        remote(client.session_terminate(key, session, false), "terminate");

        client.send_input(key, session, b"y").unwrap();
        let reply = replies.recv_timeout(STEP).unwrap().unwrap();
        assert_eq!((reply.key, reply.result), (key, Err(Failure::Remote(refused.clone()))));

        requests.session_subscribe().unwrap();
        requests.document_subscribe(subscribe_request(document, 1)).unwrap();
        requests.block_rows(rows_request(document, 2, 8)).unwrap();
        requests.document_set_window(window_request(document, 3)).unwrap();
        // Another document: an unsubscribe supersedes a subscribe request for its own
        // document that is still unanswered (see `routing`).
        requests.document_unsubscribe(DocumentId::new()).unwrap();
        let items: Vec<StreamItem> = (0..5).map(|_| next(&stream).unwrap()).collect();
        assert_eq!(labels(&items), ["LF", "F1", "F2", "F3", "UF"], "{expected:?}");
        for item in items {
            let failure = match item {
                StreamItem::SessionsFailed(failure)
                | StreamItem::SubscribeFailed { failure, .. }
                | StreamItem::RowsFailed { failure, .. }
                | StreamItem::WindowFailed { failure, .. }
                | StreamItem::UnsubscribeFailed { failure, .. } => failure,
                other => panic!("{other:?}"),
            };
            assert_eq!(failure, Failure::Remote(refused.clone()));
        }
    }
}

/// After a lost connection the caller repeats a create or an input with the same key, and
/// the same key goes on the wire (contract C-1.5).
#[test]
fn a_retried_create_or_input_sends_the_same_key() {
    let channel = unique_channel("retry");
    let log = new_log();
    let seen = Arc::clone(&log);
    let calls = Arc::new(AtomicU32::new(0));
    let session = ResourceId::new();
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| {
            seen.lock().unwrap().push(request.clone());
            // Every first attempt is lost with the connection; the repeat is answered.
            if calls.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                return Act::Close;
            }
            let body = match &request.body {
                Some(Request::SessionCreate(_)) => {
                    Reply::SessionCreate(pb::SessionCreateResponse {
                        session: Some(crate::fake::running_session(session, 80)),
                    })
                }
                Some(Request::SessionInput(_)) => {
                    Reply::SessionInput(pb::SessionInputResponse { input_seq: 4 })
                }
                _ => return Act::Close,
            };
            Act::Send(vec![frame(request.request_id, body)])
        }),
    );
    let connect = || Client::connect(&options(&channel)).unwrap();

    let create = OperationId::fresh();
    let lost = connect().session_create(create, &new_session());
    assert!(matches!(lost, Err(ClientError::Disconnected)), "{lost:?}");
    assert_eq!(connect().session_create(create, &new_session()).unwrap().session, session);

    let input = OperationId::fresh();
    let lost = connect().session_input(input, session, b"echo 1\r");
    assert!(matches!(lost, Err(ClientError::Disconnected)), "{lost:?}");
    assert_eq!(connect().session_input(input, session, b"echo 1\r").unwrap(), 4);

    // An input sent without waiting: its reply is the end of the connection; the caller
    // sends it again with the same key.
    let typed = OperationId::fresh();
    let client = connect();
    let replies = client.input_replies();
    client.send_input(typed, session, b"q").unwrap();
    assert_eq!(replies.recv_timeout(STEP), Err(DisconnectReason::Remote));
    let client = connect();
    let replies = client.input_replies();
    client.send_input(typed, session, b"q").unwrap();
    let reply = replies.recv_timeout(STEP).unwrap().unwrap();
    assert_eq!((reply.key, reply.result), (typed, Ok(4)));

    let keys: Vec<Vec<u8>> = logged(&log).into_iter().map(|f| f.operation_id).collect();
    let expected: Vec<Vec<u8>> = [create, create, input, input, typed, typed]
        .iter()
        .map(|key| key.to_bytes().to_vec())
        .collect();
    assert_eq!(keys, expected);
}

/// Session lists, session events, every page of a restarted snapshot, deltas, rows and
/// window answers arrive on one stream in exactly the order the daemon wrote them.
#[test]
fn the_ordered_stream_follows_the_wire_through_a_restarted_snapshot() {
    let channel = unique_channel("order");
    let document = DocumentId::new();
    let other = DocumentId::new();
    let session = ResourceId::new();
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| {
            let id = request.request_id;
            let page = |page, more| snapshot_page(id, page, more, 2, 6, 10);
            let frames = match &request.body {
                Some(Request::SessionSubscribe(_)) => vec![
                    frame(
                        id,
                        Reply::SessionSubscribe(pb::SessionSubscribeResponse {
                            sessions: vec![crate::fake::running_session(session, 80)],
                        }),
                    ),
                    session_event(session, 81),
                ],
                Some(Request::DocumentSubscribe(_)) => vec![
                    delta(other, 1),
                    page(0, true),
                    delta(document, 11),
                    page(1, true),
                    session_event(session, 82),
                    // The daemon starts the snapshot over.
                    page(0, true),
                    page(1, true),
                    page(2, false),
                    delta(document, 12),
                ],
                Some(Request::BlockRows(rows)) => {
                    vec![delta(document, 13), rows_response(id, rows, 2, 13), delta(document, 14)]
                }
                Some(Request::DocumentSetWindow(window)) => {
                    vec![window_response(id, window, 1000), delta(document, 15)]
                }
                Some(Request::DocumentUnsubscribe(_)) => {
                    vec![frame(id, Reply::DocumentUnsubscribe(Default::default()))]
                }
                _ => return Act::Close,
            };
            Act::Send(frames)
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let events = client.events();
    let (requests, stream) = client.open_stream();
    let subscribe = subscribe_request(document, 120);
    let rows = rows_request(document, 7, 8);
    let window = window_request(document, 2000);
    requests.session_subscribe().unwrap();
    requests.document_subscribe(subscribe.clone()).unwrap();
    requests.block_rows(rows.clone()).unwrap();
    requests.document_set_window(window.clone()).unwrap();
    let mut items: Vec<StreamItem> = (0..16).map(|_| next(&stream).unwrap()).collect();
    // After the last page: an unsubscribe on the wire drops the pages still due.
    requests.document_unsubscribe(document).unwrap();
    items.push(next(&stream).unwrap());
    assert_eq!(
        labels(&items),
        [
            "L1", "E81", "D1", "P0", "D11", "P1", "E82", "P0", "P1", "P2", "D12", "D13", "R7",
            "D14", "W2000", "D15", "U"
        ]
    );
    for item in &items {
        match item {
            StreamItem::Subscribed { request, .. } => assert_eq!(*request, subscribe),
            StreamItem::Rows { request, response } => {
                assert_eq!((request, response.rows.len()), (&rows, 2));
            }
            StreamItem::Window { request, response } => {
                assert_eq!((request, response.cols), (&window, 1000), "the clamped width");
            }
            _ => {}
        }
    }
    assert_eq!(stream.try_recv(), Ok(None));
    assert_eq!(client.stats(), Default::default(), "nothing was dropped");
    // Session events and deltas went to the ordered stream only.
    assert_eq!(events.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
}

/// The daemon resyncs a live subscriber: page 0 again under the original subscribe id. A
/// subscribe request that could not be sent leaves the live one in place.
#[test]
fn a_resync_reaches_a_live_subscription_and_a_failed_subscribe_supersedes_nothing() {
    let channel = unique_channel("resync");
    let document = DocumentId::new();
    let subscribed = Arc::new(AtomicU64::new(0));
    let original = Arc::clone(&subscribed);
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| {
            let id = request.request_id;
            let frames = match &request.body {
                Some(Request::DocumentSubscribe(_)) => {
                    original.store(id, Ordering::SeqCst);
                    vec![snapshot_page(id, 0, false, 1, 1, 10), delta(document, 11)]
                }
                // The trigger: a resync of the original subscription, a stray page after it.
                Some(Request::Ping(ping)) => {
                    let id = original.load(Ordering::SeqCst);
                    vec![
                        delta(document, 12),
                        snapshot_page(id, 0, true, 1, 2, 20),
                        snapshot_page(id, 1, false, 1, 2, 20),
                        snapshot_page(id, 2, false, 1, 2, 20),
                        delta(document, 21),
                        frame(
                            request.request_id,
                            Reply::Ping(pb::PingResponse { nonce: ping.nonce }),
                        ),
                    ]
                }
                _ => return Act::Close,
            };
            Act::Send(frames)
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let (requests, stream) = client.open_stream();
    let subscribe = subscribe_request(document, 80);
    requests.document_subscribe(subscribe.clone()).unwrap();
    assert_eq!(labels(&[next(&stream).unwrap(), next(&stream).unwrap()]), ["P0", "D11"]);

    // A newer subscribe request that does not fit into a frame is not sent, and supersedes
    // nothing.
    let mut oversized = subscribe_request(document, 81);
    if let Some(window) = &mut oversized.window {
        window.first_block = vec![1; 5 * 1024 * 1024];
    }
    let refused = requests.document_subscribe(oversized);
    assert!(matches!(refused, Err(ClientError::Ipc(_))), "{refused:?}");

    assert_eq!(client.ping(1).unwrap(), 1);
    let items: Vec<StreamItem> = (0..4).map(|_| next(&stream).unwrap()).collect();
    assert_eq!(labels(&items), ["D12", "P0", "P1", "D21"]);
    let StreamItem::Subscribed { request, page } = &items[1] else { unreachable!() };
    assert_eq!((request, page.resume_seq), (&subscribe, 20), "the original request");
    assert_eq!(stream.try_recv(), Ok(None));
    assert_eq!(client.stats().unmatched_replies, 1, "the page after the last");
}

/// A resync that arrives while the connection is idle (its watchdog asleep) and whose next
/// page never comes still times out: the reader wakes the watchdog.
#[test]
fn a_resync_whose_next_page_never_comes_times_out_on_an_idle_connection() {
    let channel = unique_channel("stuck");
    let document = DocumentId::new();
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| match &request.body {
            Some(Request::DocumentSubscribe(_)) => {
                let id = request.request_id;
                Act::Paced(vec![
                    (Duration::ZERO, snapshot_page(id, 0, false, 1, 1, 10)),
                    // Long after the watchdog went to sleep: a resync, and then nothing.
                    (Duration::from_millis(800), snapshot_page(id, 0, true, 1, 2, 20)),
                ])
            }
            _ => Act::Close,
        }),
    );
    let timeout = Duration::from_millis(300);
    let tunables = Tunables {
        request_timeout: timeout,
        write_stall_limit: STEP,
        watch_period: Duration::from_millis(50),
    };
    let client = connect_with(&channel, tunables);
    let (requests, stream) = client.open_stream();
    requests.document_subscribe(subscribe_request(document, 80)).unwrap();
    assert_eq!(labels(&[next(&stream).unwrap(), next(&stream).unwrap()]), ["P0", "P0"]);
    match next(&stream).unwrap() {
        StreamItem::SubscribeFailed { failure, .. } => {
            assert_eq!(failure, Failure::Timeout(timeout))
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(client.stats().timed_out_requests, 1);
}

/// A frame of empty entries counts at its decoded size: a delta of 1.3 million empty rows
/// (2.6 MB on the wire, more than 64 MiB decoded) is dropped and counted, and the stream and
/// the connection go on.
#[test]
fn a_frame_of_empty_entries_is_measured_decoded() {
    const ROWS: usize = 1_300_000;
    let channel = unique_channel("empties");
    let document = DocumentId::new();
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| match &request.body {
            Some(Request::DocumentSubscribe(_)) => {
                let mut flood = delta(document, 1);
                if let Some(Reply::DocumentDelta(delta)) = &mut flood.body {
                    let rows = pb::RowsDelta {
                        rows: vec![pb::Row::default(); ROWS],
                        ..Default::default()
                    };
                    delta.ops = vec![pb::DocumentOp { op: Some(pb::document_op::Op::Rows(rows)) }];
                }
                Act::Send(vec![replay(request.request_id, 0), flood, delta(document, 2)])
            }
            _ => Act::Close,
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let (requests, stream) = client.open_stream();
    requests.document_subscribe(subscribe_request(document, 80)).unwrap();
    assert_eq!(labels(&[next(&stream).unwrap(), next(&stream).unwrap()]), ["P0", "D2"]);
    assert_eq!(client.stats().oversized_messages, 1);
}

#[test]
fn ten_thousand_inputs_sent_without_waiting_arrive_in_order_and_each_gets_its_reply() {
    const INPUTS: usize = 10_000;
    let channel = unique_channel("inputs");
    let received = Arc::new(Mutex::new(Vec::with_capacity(INPUTS)));
    let log = Arc::clone(&received);
    let next_seq = AtomicU64::new(0);
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| match &request.body {
            Some(Request::SessionInput(input)) => {
                let n = u32::from_le_bytes(input.data.as_slice().try_into().unwrap());
                log.lock().unwrap().push(n);
                let input_seq = next_seq.fetch_add(1, Ordering::SeqCst) + 1;
                let reply = Reply::SessionInput(pb::SessionInputResponse { input_seq });
                Act::Send(vec![frame(request.request_id, reply)])
            }
            _ => Act::Close,
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let session = ResourceId::new();
    let replies = client.input_replies();
    let consumer = std::thread::spawn(move || {
        (0..INPUTS)
            .map(|_| replies.recv_timeout(STEP).unwrap().expect("a reply within the step"))
            .collect::<Vec<_>>()
    });

    let keys: Vec<OperationId> = (0..INPUTS).map(|_| OperationId::fresh()).collect();
    let begun = Instant::now();
    for (n, key) in keys.iter().enumerate() {
        let data = u32::try_from(n).unwrap().to_le_bytes();
        loop {
            match client.send_input(*key, session, &data) {
                Ok(()) => break,
                // The consumer frees places as it takes replies.
                Err(ClientError::InputBacklog { limit }) => {
                    assert_eq!(limit, MAX_OUTSTANDING_INPUTS);
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(other) => panic!("input {n}: {other:?}"),
            }
        }
        assert!(begun.elapsed() < 6 * STEP, "stuck at input {n}");
    }
    let replies = consumer.join().unwrap();
    let order: Vec<u32> = (0..INPUTS as u32).collect();
    assert_eq!(*received.lock().unwrap(), order, "the daemon got them in the order of the calls");
    assert_eq!(replies.len(), INPUTS);
    for (n, reply) in replies.iter().enumerate() {
        assert_eq!((reply.key, reply.session), (keys[n], session), "reply {n}");
        assert_eq!(reply.result, Ok(n as u64 + 1), "reply {n}");
    }
    assert_eq!(client.input_replies().outstanding(), 0);
}

#[test]
fn the_bound_on_unanswered_inputs_is_an_error_and_nothing_is_dropped() {
    let channel = unique_channel("backlog");
    let inputs = Arc::new(AtomicU32::new(0));
    let counted = Arc::clone(&inputs);
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| match &request.body {
            // Taken, never answered.
            Some(Request::SessionInput(_)) => {
                counted.fetch_add(1, Ordering::SeqCst);
                Act::Send(Vec::new())
            }
            Some(Request::Ping(ping)) => Act::Send(vec![frame(
                request.request_id,
                Reply::Ping(pb::PingResponse { nonce: ping.nonce }),
            )]),
            _ => Act::Close,
        }),
    );
    let timeout = Duration::from_millis(500);
    let tunables = Tunables {
        request_timeout: timeout,
        write_stall_limit: STEP,
        watch_period: Duration::from_millis(100),
    };
    let client = connect_with(&channel, tunables);
    let session = ResourceId::new();
    let replies = client.input_replies();
    let keys: Vec<OperationId> =
        (0..MAX_OUTSTANDING_INPUTS).map(|_| OperationId::fresh()).collect();
    for key in &keys {
        client.send_input(*key, session, b"a").unwrap();
    }
    let over = client.send_input(OperationId::fresh(), session, b"a");
    assert!(
        matches!(over, Err(ClientError::InputBacklog { limit: MAX_OUTSTANDING_INPUTS })),
        "{over:?}"
    );
    assert_eq!(client.ping(1).unwrap(), 1);
    let sent = MAX_OUTSTANDING_INPUTS as u32;
    assert_eq!(inputs.load(Ordering::SeqCst), sent, "the refused input was not sent");

    // Unanswered, every input gets its failure in its place, in order.
    for (n, key) in keys.iter().enumerate() {
        let reply = replies.recv_timeout(STEP).unwrap().expect("a reply within the step");
        assert_eq!((reply.key, reply.result), (*key, Err(Failure::Timeout(timeout))), "{n}");
    }
    assert_eq!(replies.outstanding(), 0);
    assert_eq!(client.stats().timed_out_requests, MAX_OUTSTANDING_INPUTS as u64);
    client.send_input(OperationId::fresh(), session, b"a").unwrap();
    assert_eq!(client.ping(2).unwrap(), 2);
    assert_eq!(inputs.load(Ordering::SeqCst), sent + 1);
}

#[test]
fn a_lagging_stream_consumer_gets_what_fitted_then_lagged_and_resubscribes() {
    const EXTRA: u64 = 10;
    let channel = unique_channel("lag");
    let document = DocumentId::new();
    let subscribes = AtomicU32::new(0);
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| match &request.body {
            Some(Request::DocumentSubscribe(_)) => {
                let mut frames = vec![replay(request.request_id, 0)];
                if subscribes.fetch_add(1, Ordering::SeqCst) == 0 {
                    let last = STREAM_QUEUE_ITEMS as u64 + EXTRA;
                    frames.extend((1..=last).map(|seq| delta(document, seq)));
                }
                Act::Send(frames)
            }
            Some(Request::Ping(ping)) => Act::Send(vec![frame(
                request.request_id,
                Reply::Ping(pb::PingResponse { nonce: ping.nonce }),
            )]),
            _ => Act::Close,
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let (requests, stream) = client.open_stream();
    requests.document_subscribe(subscribe_request(document, 80)).unwrap();
    // The answer to the ping follows the burst: by now all of it has been dispatched.
    assert_eq!(client.ping(5).unwrap(), 5);

    assert_eq!(label(&next(&stream).unwrap()), "P0");
    for seq in 1..STREAM_QUEUE_ITEMS as u64 {
        assert_eq!(label(&next(&stream).unwrap()), format!("D{seq}"), "without a hole");
    }
    assert_eq!(next(&stream), Err(StreamEnd::Lagged));
    assert_eq!(stream.try_recv(), Err(StreamEnd::Lagged), "the end stays");
    let stats = client.stats();
    // The delta that did not fit ended the stream; the ten after it had no stream to go to.
    assert_eq!((stats.lagged_streams, stats.unrouted_frames), (1, EXTRA));
    let closed = requests.block_rows(rows_request(document, 0, 8));
    assert!(matches!(closed, Err(ClientError::StreamClosed)), "{closed:?}");

    // The caller answers with a new stream and a new subscription.
    let (requests, stream) = client.open_stream();
    requests.document_subscribe(subscribe_request(document, 80)).unwrap();
    assert_eq!(label(&next(&stream).unwrap()), "P0");
}

#[test]
fn a_daemon_that_vanishes_mid_snapshot_fails_every_waiter_promptly() {
    let channel = unique_channel("vanish");
    let document = DocumentId::new();
    let (listed, list_seen) = mpsc::channel();
    let listed = Mutex::new(listed);
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| match &request.body {
            Some(Request::SessionList(_)) => {
                listed.lock().unwrap().send(()).unwrap();
                Act::Send(Vec::new())
            }
            Some(Request::SessionInput(_)) => Act::Send(Vec::new()),
            Some(Request::DocumentSubscribe(_)) => {
                Act::SendThenClose(vec![snapshot_page(request.request_id, 0, true, 3, 9, 4)])
            }
            _ => Act::Close,
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let events = client.events();
    let replies = client.input_replies();
    let waiting = client.clone();
    let lister = std::thread::spawn(move || waiting.session_list());
    list_seen.recv_timeout(STEP).expect("the list request reached the daemon");
    client.send_input(OperationId::fresh(), ResourceId::new(), b"a").unwrap();
    let (requests, stream) = client.open_stream();
    let begun = Instant::now();
    requests.document_subscribe(subscribe_request(document, 80)).unwrap();

    assert_eq!(label(&next(&stream).unwrap()), "P0", "what arrived is delivered");
    let gone = DisconnectReason::Remote;
    assert_eq!(next(&stream), Err(StreamEnd::Disconnected(gone.clone())));
    let list = lister.join().unwrap();
    assert!(matches!(list, Err(ClientError::Disconnected)), "{list:?}");
    assert_eq!(replies.recv_timeout(STEP), Err(gone.clone()));
    assert_eq!(events.recv_timeout(STEP).unwrap(), ClientEvent::Disconnected(gone));
    assert!(begun.elapsed() < STEP, "took {:?}", begun.elapsed());
    // Later calls fail at once.
    let late = requests.block_rows(rows_request(document, 0, 1));
    assert!(matches!(late, Err(ClientError::Disconnected)), "{late:?}");
    let late = client.send_input(OperationId::fresh(), ResourceId::new(), b"b");
    assert!(matches!(late, Err(ClientError::Disconnected)), "{late:?}");
    assert_eq!(replies.outstanding(), 0);
}

#[test]
fn hostile_frames_are_dropped_and_counted_and_the_connection_goes_on() {
    let channel = unique_channel("hostile");
    let document = DocumentId::new();
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| {
            let id = request.request_id;
            let frames = match &request.body {
                Some(Request::DocumentSubscribe(_)) => {
                    let mut flood = delta(document, 2);
                    if let Some(Reply::DocumentDelta(delta)) = &mut flood.body {
                        delta.ops = vec![pb::DocumentOp::default(); MAX_DELTA_OPS + 1];
                    }
                    let mut broken = wire_session();
                    broken.session_id = vec![0; 16];
                    vec![
                        snapshot_page(id, 0, false, 1, 1, 1),
                        // A page for a request that is finished.
                        snapshot_page(id, 1, false, 1, 1, 1),
                        // A reply for a request id that was never used.
                        frame(424_242, Reply::SessionInput(pb::SessionInputResponse::default())),
                        flood,
                        frame(0, Reply::SessionEvent(pb::SessionEvent { session: Some(broken) })),
                        pb::ServerFrame { request_id: 0, body: None },
                        delta(document, 3),
                    ]
                }
                // Five rows where two were asked for.
                Some(Request::BlockRows(rows)) => vec![rows_response(id, rows, 5, 1)],
                Some(Request::SessionList(_)) => vec![frame(
                    id,
                    Reply::SessionList(pb::SessionListResponse {
                        sessions: vec![pb::SessionInfo::default(); MAX_SESSIONS + 1],
                    }),
                )],
                Some(Request::Ping(ping)) => {
                    vec![frame(id, Reply::Ping(pb::PingResponse { nonce: ping.nonce }))]
                }
                _ => return Act::Close,
            };
            Act::Send(frames)
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let (requests, stream) = client.open_stream();
    requests.document_subscribe(subscribe_request(document, 80)).unwrap();
    requests.block_rows(rows_request(document, 7, 2)).unwrap();
    let list = client.session_list();
    assert!(
        matches!(
            list,
            Err(ClientError::OversizedReply { request: "SessionList", limit: MAX_SESSIONS })
        ),
        "{list:?}"
    );
    assert_eq!(client.ping(3).unwrap(), 3, "the connection goes on");

    let items: Vec<StreamItem> = (0..3).map(|_| next(&stream).unwrap()).collect();
    assert_eq!(labels(&items), ["P0", "D3", "F7"]);
    assert!(matches!(&items[2], StreamItem::RowsFailed { failure: Failure::Oversized, .. }));
    let stats = client.stats();
    assert_eq!(stats.unmatched_replies, 2);
    assert_eq!(stats.oversized_messages, 3);
    assert_eq!(stats.malformed_messages, 1);
}

#[test]
fn the_handshake_exposes_the_daemon_instance_and_the_versions_of_a_refusal() {
    // A daemon that names its instance, one that does not, and one with a malformed id.
    for (tag, id, expected) in [
        ("inst", vec![7u8; 16], Ok(Some([7u8; 16]))),
        ("noinst", Vec::new(), Ok(None)),
        ("badinst", vec![1u8; 5], Err(5)),
    ] {
        let channel = unique_channel(tag);
        let acked = channel.clone();
        let _daemon = FakeDaemon::start(
            &channel,
            Arc::new(move |request| {
                let mut reply = ack(request, &acked);
                if let Some(Reply::HelloAck(ack)) = &mut reply.body {
                    ack.daemon_instance_id = id.clone();
                }
                Act::Send(vec![reply])
            }),
        );
        match (Client::connect(&options(&channel)), expected) {
            (Ok(client), Ok(instance)) => assert_eq!(client.daemon().instance_id, instance),
            (Err(ClientError::Handshake(HandshakeError::BadInstanceId(len))), Err(expected)) => {
                assert_eq!(len, expected);
            }
            (other, expected) => panic!("{tag}: {other:?}, expected {expected:?}"),
        }
    }

    // A refusal for want of a common major says what the daemon speaks.
    let newer = [ProtocolVersion::new(9, 2)];
    for (tag, refusal, expected) in [
        (
            "skew",
            RemoteError::incompatible_version("no common major", &newer, "9.9.9"),
            Some(DaemonVersions { supported: newer.to_vec(), version: "9.9.9".into() }),
        ),
        // A daemon older than contract C-1.5 says it in the message only.
        ("oldskew", RemoteError::new(pb::ErrorCode::IncompatibleVersion, "no common major"), None),
    ] {
        let channel = unique_channel(tag);
        let _daemon = FakeDaemon::start(
            &channel,
            Arc::new(move |request| error(request.request_id, refusal.clone())),
        );
        let refused = Client::connect(&options(&channel)).unwrap_err();
        assert!(matches!(refused, ClientError::Remote(_)), "{tag}: {refused:?}");
        assert_eq!(refused.daemon_versions(), expected.as_ref(), "{tag}");
    }
    // Other errors have no versions.
    assert_eq!(ClientError::Disconnected.daemon_versions(), None);
    let other = ClientError::Remote(RemoteError::internal("x"));
    assert_eq!(other.daemon_versions(), None);
}

/// A request the daemon does not answer blocks neither inputs, nor the ordered stream, nor
/// other requests, and many threads may send at once.
#[test]
fn a_slow_request_blocks_nothing_else_and_threads_share_a_client() {
    let channel = unique_channel("conc");
    let document = DocumentId::new();
    let (listed, list_seen) = mpsc::channel();
    let listed = Mutex::new(listed);
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| {
            let id = request.request_id;
            let frames = match &request.body {
                Some(Request::SessionList(_)) => {
                    listed.lock().unwrap().send(()).unwrap();
                    Vec::new()
                }
                Some(Request::Ping(ping)) => {
                    vec![frame(id, Reply::Ping(pb::PingResponse { nonce: ping.nonce }))]
                }
                Some(Request::SessionResize(resize)) => vec![frame(
                    id,
                    Reply::SessionResize(pb::SessionResizeResponse {
                        cols: resize.cols,
                        rows: resize.rows,
                    }),
                )],
                Some(Request::SessionInput(input)) => vec![frame(
                    id,
                    Reply::SessionInput(pb::SessionInputResponse {
                        input_seq: u64::from(input.data[0]),
                    }),
                )],
                Some(Request::DocumentSubscribe(_)) => vec![replay(id, 0), delta(document, 1)],
                Some(Request::DaemonStop(_)) => {
                    return Act::SendThenClose(vec![frame(
                        id,
                        Reply::DaemonStop(pb::DaemonStopResponse {}),
                    )]);
                }
                _ => return Act::Close,
            };
            Act::Send(frames)
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let waiting = client.clone();
    let lister = std::thread::spawn(move || {
        let begun = Instant::now();
        (waiting.session_list(), begun.elapsed())
    });
    list_seen.recv_timeout(STEP).expect("the list request reached the daemon");

    let workers: Vec<_> = (0..8u16)
        .map(|worker| {
            let client = client.clone();
            std::thread::spawn(move || {
                for n in 0..100u16 {
                    let nonce = (u64::from(worker) << 32) | u64::from(n);
                    assert_eq!(client.ping(nonce).unwrap(), nonce);
                    let size = client.session_resize(ResourceId::new(), 80 + n, worker).unwrap();
                    assert_eq!((size.cols, size.rows), (u32::from(80 + n), u32::from(worker)));
                }
            })
        })
        .collect();
    let replies = client.input_replies();
    let (requests, stream) = client.open_stream();
    requests.document_subscribe(subscribe_request(document, 80)).unwrap();
    for n in 0..200u8 {
        client.send_input(OperationId::fresh(), ResourceId::new(), &[n]).unwrap();
        let reply = replies.recv_timeout(STEP).unwrap().expect("a reply within the step");
        assert_eq!(reply.result, Ok(u64::from(n)));
    }
    assert_eq!(labels(&[next(&stream).unwrap(), next(&stream).unwrap()]), ["P0", "D1"]);
    for worker in workers {
        worker.join().unwrap();
    }
    assert!(!lister.is_finished(), "the list request is still unanswered");

    // The daemon stops: the slow request ends with the connection, long before its timeout.
    client.daemon_stop(false).unwrap();
    let (list, waited) = lister.join().unwrap();
    assert!(matches!(list, Err(ClientError::Disconnected)), "{list:?}");
    assert!(waited < Duration::from_secs(30), "{waited:?}");
}
