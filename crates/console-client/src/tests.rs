//! A client against the scripted daemon of [`crate::fake`], over the real endpoint (spec
//! §7.2, §7.5).

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use console_platform::ipc::Listener;
use console_protocol::client::{
    ACCEPTED_KINDS, CLIENT_SUPPORTED, CURRENT, OperationKey, Reply, SequencedId, V2_0, V2_1, V2_2,
    pb,
};
use console_protocol::common::handshake::{
    DaemonInstanceId, HandshakeError, accept_hello, hello_ack,
};
use console_protocol::common::{ErrorCode, RemoteError, pb as common_pb};
use console_protocol::{Channel, ProtocolVersion};

use crate::client::{Answer, Request, Tunables};
use crate::fake::{
    Act, FakeDaemon, STEP, Script, ack, after_handshake, after_handshake_of, connect_with, error,
    frame, options, status, unique_channel,
};
use crate::{
    Client, ClientError, ClientEvent, DisconnectReason, EVENT_QUEUE_CAPACITY, Operation,
    OperationStream,
};

/// A stream message (request ID 0); `seq` tells them apart.
fn stream_message(seq: u64) -> pb::ServerMessage {
    let delta = pb::DocumentDelta { document: Vec::new(), seq, changes: Vec::new() };
    frame(0, Answer::Delta(delta))
}

fn seq_of(event: &ClientEvent) -> u64 {
    match event {
        ClientEvent::Stream(body) => match &**body {
            Answer::Delta(delta) => delta.seq,
            other => panic!("expected a stream message, got {other:?}"),
        },
        other => panic!("expected a stream message, got {other:?}"),
    }
}

/// A daemon that answers status requests after the handshake.
fn status_daemon(channel: &Channel) -> (FakeDaemon, DaemonInstanceId) {
    let instance = DaemonInstanceId::new();
    let daemon = FakeDaemon::start(
        channel,
        after_handshake_of(channel, instance, move |request| match &request.body {
            Some(Request::DaemonStatus(_)) => status(request, instance),
            _ => Act::Close,
        }),
    );
    (daemon, instance)
}

#[test]
fn a_client_is_send_sync_and_clone() {
    fn check<T: Send + Sync + Clone>() {}
    check::<Client>();
}

#[test]
fn the_handshake_yields_the_daemons_description() {
    let channel = unique_channel("hs");
    let (_daemon, instance) = status_daemon(&channel);
    let client = Client::connect(&options(&channel)).unwrap();
    assert_eq!(client.negotiated(), CURRENT);
    let daemon = client.daemon();
    assert_eq!(daemon.version, "7.7.7");
    assert_eq!(daemon.channel, channel);
    assert_eq!(daemon.instance, instance);
    assert_eq!(daemon.capabilities, ["cap.v1"]);
    assert_eq!(client.spawned(), None);
    assert_eq!(client.daemon_status().unwrap().instance_id, instance.to_bytes());
    // A clone shares the connection, and the same daemon is the same daemon.
    let clone = client.clone();
    assert!(clone.same_daemon(&client));
    assert!(clone.daemon_status().is_ok());
    // A second connection to the same process says so; one to another process does not.
    let second = Client::connect(&options(&channel)).unwrap();
    assert!(second.same_daemon(&client));
    let other_channel = unique_channel("hs2");
    let (_other, _) = status_daemon(&other_channel);
    let other = Client::connect(&options(&other_channel)).unwrap();
    assert!(!other.same_daemon(&client));
}

#[test]
fn a_dropped_event_receiver_is_forgotten_at_once() {
    let channel = unique_channel("prune");
    let _daemon = status_daemon(&channel);
    let client = Client::connect(&options(&channel)).unwrap();
    assert_eq!(client.receiver_count(), 0);

    // No stream message ever arrives on this connection, so nothing but the drop itself can
    // tell the connection that a receiver is gone.
    let kept = client.events();
    for _ in 0..200 {
        drop(client.events());
    }
    assert_eq!(client.receiver_count(), 1);
    drop(kept);
    assert_eq!(client.receiver_count(), 0);
    assert!(client.daemon_status().is_ok());
}

/// A daemon that completes the handshake and then stops reading (hung, or suspended in a
/// debugger) must not block its callers forever: the request that cannot be written ends the
/// connection.
#[test]
fn a_daemon_that_stops_taking_requests_ends_the_connection_instead_of_blocking_callers() {
    let channel = unique_channel("hung");
    let _daemon = FakeDaemon::start(&channel, after_handshake(&channel, |_| Act::Silence));
    let tunables = Tunables {
        request_timeout: Duration::from_millis(100),
        write_stall_limit: Duration::from_millis(400),
        watch_period: Duration::from_millis(100),
    };
    let client = connect_with(&channel, tunables);
    let events = client.events();
    // Long enough for the watchdog to go to sleep on an idle connection.
    std::thread::sleep(Duration::from_millis(350));

    // Each request carries 48 KiB. The pipe takes one or two of them; nobody reads.
    let big = || {
        Request::CreateWorkspace(pb::CreateWorkspace {
            name: "w".repeat(48 * 1024),
            roots: Vec::new(),
        })
    };
    let begun = Instant::now();
    let mut unanswered = 0;
    let outcome = loop {
        match client.request(big()) {
            Err(ClientError::Timeout(_)) => {
                unanswered += 1;
                assert!(unanswered < 64, "the transport took 3 MiB that nobody read");
            }
            other => break other,
        }
    };
    assert!(matches!(outcome, Err(ClientError::Disconnected)), "{outcome:?}");
    assert!(begun.elapsed() < STEP, "the caller was blocked for {:?}", begun.elapsed());

    match events.recv_timeout(STEP).unwrap() {
        ClientEvent::Disconnected(DisconnectReason::Error(text)) => {
            assert!(text.contains("did not accept a request"), "{text}");
        }
        other => panic!("expected the connection to end with an error, got {other:?}"),
    }
    assert!(matches!(client.daemon_status(), Err(ClientError::Disconnected)));
}

/// The watchdog must not mistake a busy connection for a stalled one: many short writes over
/// a time longer than the limit are not one long write.
#[test]
fn a_busy_connection_is_not_ended_by_the_write_limit() {
    let channel = unique_channel("busy");
    let _daemon = status_daemon(&channel);
    let tunables = Tunables {
        request_timeout: STEP,
        write_stall_limit: Duration::from_millis(200),
        watch_period: Duration::from_millis(40),
    };
    let client = connect_with(&channel, tunables);
    let begun = Instant::now();
    while begun.elapsed() < Duration::from_millis(800) {
        client.daemon_status().unwrap();
    }
    // And after a pause in which the watchdog went to sleep.
    std::thread::sleep(Duration::from_millis(300));
    client.daemon_status().unwrap();
}

#[test]
fn error_answers_become_remote_errors_and_wrong_answers_are_reported() {
    let channel = unique_channel("err");
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, |request| match &request.body {
            Some(Request::DaemonStatus(_)) => {
                error(request.request_id, RemoteError::new(ErrorCode::NotFound, "nothing here"))
            }
            // The wrong kind of reply.
            Some(Request::ListWorkspaces(_)) => {
                Act::Send(vec![frame(request.request_id, Answer::Done(pb::Done {}))])
            }
            // A reply without a body, as a newer daemon's unknown message would decode.
            Some(Request::ListViews(_)) => {
                Act::Send(vec![pb::ServerMessage { request_id: request.request_id, body: None }])
            }
            _ => Act::Close,
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();

    match client.daemon_status() {
        Err(error @ ClientError::Remote(_)) => {
            assert_eq!(error.code(), Some(ErrorCode::NotFound));
            let ClientError::Remote(remote) = error else { unreachable!() };
            assert_eq!(remote.message, "nothing here");
        }
        other => panic!("expected a remote error, got {other:?}"),
    }
    let wrong = client.request(Request::ListWorkspaces(pb::ListWorkspaces::default()));
    assert!(
        matches!(wrong, Err(ClientError::UnexpectedReply { expected: Reply::Workspaces })),
        "{wrong:?}"
    );
    let empty = client.request(Request::ListViews(pb::ListViews::default()));
    assert!(
        matches!(empty, Err(ClientError::UnexpectedReply { expected: Reply::Views })),
        "{empty:?}"
    );
    // None of that hurt the connection.
    assert!(matches!(client.daemon_status(), Err(ClientError::Remote(_))));
}

/// Every error code of spec §7.3 reaches the caller as it was sent.
#[test]
fn every_error_code_reaches_the_caller() {
    let codes = [
        ErrorCode::StaleRevision,
        ErrorCode::NotFound,
        ErrorCode::PermissionDenied,
        ErrorCode::QuotaExceeded,
        ErrorCode::Unsupported,
        ErrorCode::IncompatibleVersion,
        ErrorCode::Busy,
        ErrorCode::Internal,
    ];
    let channel = unique_channel("codes");
    let next = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&next);
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| {
            let code = codes[counter.fetch_add(1, Ordering::SeqCst) as usize % codes.len()];
            error(request.request_id, RemoteError::new(code, "refused"))
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    for expected in codes {
        let answer = client.stop_daemon(false);
        assert_eq!(answer.as_ref().err().and_then(ClientError::code), Some(expected), "{answer:?}");
    }
}

#[test]
fn a_refused_handshake_is_a_remote_error_with_the_daemons_versions_and_is_not_retried() {
    let channel = unique_channel("refuse");
    let hellos = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&hellos);
    let _daemon = FakeDaemon::start(
        &channel,
        Arc::new(move |request| {
            seen.fetch_add(1, Ordering::SeqCst);
            let refusal = RemoteError::incompatible_version(
                "no common major",
                &[ProtocolVersion::new(9, 3)],
                "9.3.0",
            );
            error(request.request_id, refusal)
        }),
    );
    let error = Client::connect(&options(&channel)).expect_err("refused");
    assert_eq!(error.code(), Some(ErrorCode::IncompatibleVersion));
    let versions = error.daemon_versions().expect("the refusal says what the daemon speaks");
    assert_eq!(versions.supported, [ProtocolVersion::new(9, 3)]);
    assert_eq!(versions.version, "9.3.0");
    assert!(
        versions
            .supported
            .iter()
            .all(|theirs| CLIENT_SUPPORTED.iter().all(|ours| ours.major < theirs.major))
    );
    assert_eq!(hellos.load(Ordering::SeqCst), 1);
}

#[test]
fn an_acknowledgement_for_a_version_that_was_not_offered_is_rejected() {
    let channel = unique_channel("unoffered");
    let acked = channel.clone();
    let _daemon = FakeDaemon::start(
        &channel,
        Arc::new(move |request| {
            let mut reply = ack(request, &acked, DaemonInstanceId::new());
            if let Some(Answer::HelloAck(ack)) = &mut reply.body {
                ack.negotiated = Some(ProtocolVersion::new(CURRENT.major + 1, 0).into());
            }
            Act::Send(vec![reply])
        }),
    );
    let result = Client::connect(&options(&channel));
    assert!(
        matches!(result, Err(ClientError::Handshake(HandshakeError::UnofferedVersion(_)))),
        "{result:?}"
    );
}

#[test]
fn an_acknowledgement_without_a_well_formed_instance_id_is_rejected() {
    let channel = unique_channel("noinst");
    let acked = channel.clone();
    let _daemon = FakeDaemon::start(
        &channel,
        Arc::new(move |request| {
            let mut reply = ack(request, &acked, DaemonInstanceId::new());
            if let Some(Answer::HelloAck(ack)) = &mut reply.body {
                ack.daemon_instance_id.truncate(15);
            }
            Act::Send(vec![reply])
        }),
    );
    let result = Client::connect(&options(&channel));
    assert!(
        matches!(result, Err(ClientError::Handshake(HandshakeError::BadInstanceId(15)))),
        "{result:?}"
    );
}

#[test]
fn a_daemon_for_another_channel_is_rejected() {
    let channel = unique_channel("wrongch");
    let _daemon = FakeDaemon::start(
        &channel,
        Arc::new(|request| Act::Send(vec![ack(request, &Channel::dev(), DaemonInstanceId::new())])),
    );
    match Client::connect(&options(&channel)) {
        Err(ClientError::WrongChannel { expected, actual }) => {
            assert_eq!((expected, actual), (channel, Channel::dev()));
        }
        other => panic!("expected a channel mismatch, got {other:?}"),
    }
}

#[test]
fn a_daemon_that_never_acknowledges_ends_in_a_connect_timeout() {
    let channel = unique_channel("mute");
    let _daemon = FakeDaemon::start(&channel, Arc::new(|_| Act::Silence));
    let mut options = options(&channel);
    options.connect_timeout = Duration::from_millis(400);
    let begun = Instant::now();
    let result = Client::connect(&options);
    assert!(matches!(result, Err(ClientError::ConnectTimeout(_))), "{result:?}");
    assert!(begun.elapsed() >= Duration::from_millis(400));
    assert!(begun.elapsed() < STEP);
}

fn connection_limit() -> RemoteError {
    RemoteError::new(ErrorCode::QuotaExceeded, "the daemon already serves 512 connections")
}

/// A daemon at its connection limit writes its refusal (request ID 0) and closes without
/// reading the `Hello`. The connect fails at once with the daemon's reason; it neither waits
/// for its timeout nor tries again.
#[test]
fn a_refusal_of_the_connection_before_the_hello_fails_the_connect_at_once() {
    let channel = unique_channel("full");
    let _daemon =
        FakeDaemon::refusing(&channel, &frame(0, Answer::Error(connection_limit().into())));
    let mut options = options(&channel);
    options.connect_timeout = Duration::from_secs(10);
    for _ in 0..20 {
        let begun = Instant::now();
        let error = Client::connect(&options).expect_err("refused");
        assert_eq!(error.code(), Some(ErrorCode::QuotaExceeded), "{error:?}");
        assert!(error.to_string().contains("512 connections"), "{error}");
        assert!(begun.elapsed() < Duration::from_secs(5), "waited {:?}", begun.elapsed());
    }
}

/// The same refusal after the daemon has read the `Hello`: it is the `Hello`'s answer.
#[test]
fn a_refusal_of_the_connection_after_the_hello_fails_the_connect_at_once() {
    let channel = unique_channel("full-late");
    let hellos = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&hellos);
    let _daemon = FakeDaemon::start(
        &channel,
        Arc::new(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            error(0, connection_limit())
        }),
    );
    let mut options = options(&channel);
    options.connect_timeout = Duration::from_secs(10);
    let begun = Instant::now();
    let error = Client::connect(&options).expect_err("refused");
    assert_eq!(error.code(), Some(ErrorCode::QuotaExceeded), "{error:?}");
    assert!(begun.elapsed() < Duration::from_secs(5), "waited {:?}", begun.elapsed());
    assert_eq!(hellos.load(Ordering::SeqCst), 1, "a refused connection is not tried again");
}

/// Once the handshake is done, an error with request ID 0 answers no request: it is a stream
/// message like any other, and the connection goes on.
#[test]
fn after_the_handshake_an_error_with_request_id_zero_is_a_stream_message() {
    let channel = unique_channel("late-error");
    let instance = DaemonInstanceId::new();
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake_of(&channel, instance, move |request| {
            let Act::Send(mut frames) = status(request, instance) else { unreachable!() };
            frames.insert(0, frame(0, Answer::Error(connection_limit().into())));
            Act::Send(frames)
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let events = client.events();
    client.daemon_status().unwrap();
    let event = events.recv_timeout(STEP).expect("the stream message");
    let ClientEvent::Stream(body) = &event else { panic!("expected a stream message: {event:?}") };
    let Answer::Error(error) = &**body else { panic!("expected an error: {body:?}") };
    assert_eq!(RemoteError::from(error.clone()).code, ErrorCode::QuotaExceeded);
    client.daemon_status().unwrap();
}

#[test]
fn a_daemon_that_closes_during_the_handshake_is_retried_until_the_timeout() {
    let channel = unique_channel("closing");
    let attempts = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&attempts);
    let _daemon = FakeDaemon::start(
        &channel,
        Arc::new(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            Act::Close
        }),
    );
    let mut options = options(&channel);
    options.connect_timeout = Duration::from_millis(600);
    let result = Client::connect(&options);
    assert!(matches!(result, Err(ClientError::ConnectTimeout(_))), "{result:?}");
    assert!(attempts.load(Ordering::SeqCst) >= 2, "the connection was not tried again");
}

/// A daemon that goes away as clients arrive, the way one does whose idle deadline (or stop)
/// meets them: it accepts the first connection, then closes its endpoint and that connection
/// without a word. Connections that were still waiting at the endpoint are reset by the system.
fn daemon_that_vanishes_at_the_first_connection(channel: &Channel) -> std::thread::JoinHandle<()> {
    let (ready, bound) = std::sync::mpsc::channel();
    let channel = channel.clone();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async move {
            let mut listener = Listener::bind(&channel).expect("bind");
            ready.send(()).unwrap();
            let first = tokio::time::timeout(STEP, listener.accept()).await;
            drop(listener);
            drop(first);
        });
    });
    bound.recv_timeout(STEP).expect("the daemon did not bind");
    thread
}

/// Spec §6.8, §7.5: a client whose connection meets a daemon on its way out, at any point
/// (waiting at the endpoint, connected, or during the handshake), looks again instead of
/// failing: it finds no daemon (and, when allowed, starts one). Here 16 clients at once meet a
/// daemon that vanishes at the first of them, 20 times; without autostart every connect ends
/// with `NotRunning`, never with the transport's error for a connection reset before it was
/// accepted.
#[test]
fn clients_that_meet_a_daemon_closing_its_endpoint_look_again() {
    const ROUNDS: usize = 20;
    const CLIENTS: usize = 16;
    let mut failures = Vec::new();
    for _ in 0..ROUNDS {
        let channel = unique_channel("vanish");
        let daemon = daemon_that_vanishes_at_the_first_connection(&channel);
        let start = Arc::new(std::sync::Barrier::new(CLIENTS));
        let clients: Vec<_> = (0..CLIENTS)
            .map(|_| {
                let (start, options) = (Arc::clone(&start), options(&channel));
                std::thread::spawn(move || {
                    start.wait();
                    Client::connect(&options).map(drop)
                })
            })
            .collect();
        for client in clients {
            match client.join().expect("a client thread panicked") {
                Err(ClientError::NotRunning) => {}
                other => failures.push(format!("{other:?}")),
            }
        }
        daemon.join().expect("the daemon thread panicked");
    }
    assert!(
        failures.is_empty(),
        "{} of {} connects did not end with NotRunning: {failures:?}",
        failures.len(),
        ROUNDS * CLIENTS
    );
}

#[test]
fn when_the_daemon_closes_requests_fail_and_receivers_are_told() {
    let channel = unique_channel("gone");
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, |request| match &request.body {
            // Never answered; two stream messages arrive instead.
            Some(Request::ListWorkspaces(_)) => {
                Act::Send(vec![stream_message(1), stream_message(2)])
            }
            _ => Act::Close,
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let events = client.events();

    // The list is never answered; the two messages arrive, then the daemon hangs up on the
    // next request, which fails both.
    let waiting = client.clone();
    let lister = std::thread::spawn(move || {
        waiting.request(Request::ListWorkspaces(pb::ListWorkspaces::default()))
    });
    assert_eq!(seq_of(&events.recv_timeout(STEP).unwrap()), 1);
    assert_eq!(seq_of(&events.recv_timeout(STEP).unwrap()), 2);

    let status = client.daemon_status();
    assert!(matches!(status, Err(ClientError::Disconnected)), "{status:?}");
    let pending = lister.join().unwrap();
    assert!(matches!(pending, Err(ClientError::Disconnected)), "{pending:?}");

    assert_eq!(
        events.recv_timeout(STEP).unwrap(),
        ClientEvent::Disconnected(DisconnectReason::Remote)
    );
    assert_eq!(events.recv_timeout(STEP), Err(RecvTimeoutError::Disconnected));
    // Later callers learn it at once, and so do later receivers.
    assert!(matches!(client.daemon_status(), Err(ClientError::Disconnected)));
    assert_eq!(
        client.events().recv_timeout(STEP).unwrap(),
        ClientEvent::Disconnected(DisconnectReason::Remote)
    );
}

#[test]
fn bytes_that_are_not_a_frame_end_the_connection_with_an_error() {
    for (tag, garbage) in [
        // A valid length, then bytes that are not a message.
        ("decode", vec![0, 0, 0, 2, 0x12, 0x7F]),
        // A header that announces 4 GiB, and one just past the 1 MiB limit (spec §7.2).
        ("huge", u32::MAX.to_be_bytes().to_vec()),
        ("limit", (1u32 << 20 | 1).to_be_bytes().to_vec()),
    ] {
        let channel = unique_channel(tag);
        let _daemon = FakeDaemon::start(
            &channel,
            after_handshake(&channel, move |_| Act::Raw(garbage.clone())),
        );
        let client = Client::connect(&options(&channel)).unwrap();
        let events = client.events();
        let status = client.daemon_status();
        assert!(matches!(status, Err(ClientError::Disconnected)), "{tag}: {status:?}");
        let end = events.recv_timeout(STEP).unwrap();
        assert!(
            matches!(end, ClientEvent::Disconnected(DisconnectReason::Error(_))),
            "{tag}: {end:?}"
        );
        // The connection is unusable from then on, for writes as well.
        assert!(matches!(client.daemon_status(), Err(ClientError::Disconnected)));
    }
}

/// Answers nobody waits for and stream messages of a newer minor are dropped and counted; the
/// connection goes on.
#[test]
fn hostile_frames_are_dropped_and_counted_and_the_connection_goes_on() {
    let channel = unique_channel("hostile");
    let instance = DaemonInstanceId::new();
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake_of(&channel, instance, move |request| {
            let Act::Send(mut frames) = status(request, instance) else { unreachable!() };
            // An answer to a request that was never sent, and a body-less stream message,
            // ahead of the real answer.
            frames.insert(0, frame(999_999, Answer::Done(pb::Done {})));
            frames.insert(1, pb::ServerMessage { request_id: 0, body: None });
            Act::Send(frames)
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    for _ in 0..3 {
        client.daemon_status().unwrap();
    }
    let stats = client.stats();
    assert_eq!((stats.unmatched_answers, stats.unknown_stream_messages), (3, 3));
}

#[test]
fn every_receiver_gets_every_stream_message_and_a_lagging_one_is_closed_alone() {
    // Two bursts. Each fits into a receiver's buffer; both together do not.
    const BURST: u64 = EVENT_QUEUE_CAPACITY as u64 * 3 / 4;
    let channel = unique_channel("fanout");
    let sent = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&sent);
    let instance = DaemonInstanceId::new();
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake_of(&channel, instance, move |request| {
            // A burst of stream messages, then the answer.
            let first = counter.fetch_add(BURST, Ordering::SeqCst) + 1;
            let mut frames: Vec<_> = (first..first + BURST).map(stream_message).collect();
            let Act::Send(answer) = status(request, instance) else { unreachable!() };
            frames.extend(answer);
            Act::Send(frames)
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    let lagging = client.events();
    let draining = client.events();

    let mut drained = Vec::new();
    for _ in 1..=2 {
        // The answer is written after the burst, so every message is buffered by now.
        client.daemon_status().unwrap();
        for _ in 0..BURST {
            drained.push(seq_of(&draining.recv_timeout(STEP).unwrap()));
        }
    }
    assert_eq!(drained, (1..=2 * BURST).collect::<Vec<_>>(), "in order, without a gap");

    // The receiver that never drained got what fitted, and then its end without a
    // `Disconnected` event: the connection itself is fine, as the second answer showed.
    let mut buffered = 0u64;
    loop {
        match lagging.recv_timeout(STEP) {
            Ok(event) => {
                buffered += 1;
                assert_eq!(seq_of(&event), buffered);
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => panic!("the lagging receiver was not closed"),
        }
    }
    assert_eq!(buffered, EVENT_QUEUE_CAPACITY as u64);
    assert_eq!(draining.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
}

#[test]
fn dropping_the_last_clone_closes_the_connection() {
    let channel = unique_channel("drop");
    let (closed, was_closed) = std::sync::mpsc::channel();
    let acked = channel.clone();
    // This daemon reports when a connection that completed the handshake has ended.
    let script: Script =
        Arc::new(move |request| Act::Send(vec![ack(request, &acked, DaemonInstanceId::new())]));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (ready, bound) = std::sync::mpsc::channel();
    let server_channel = channel.clone();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async move {
            let mut listener = Listener::bind(&server_channel).expect("bind");
            ready.send(()).unwrap();
            let connection = listener.accept().await.expect("accept");
            crate::fake::follow(connection, script).await;
            closed.send(()).unwrap();
            let _ = stopped.await;
        });
    });
    bound.recv_timeout(STEP).unwrap();

    let client = Client::connect(&options(&channel)).unwrap();
    let clone = client.clone();
    let events = client.events();
    drop(client);
    assert_eq!(
        was_closed.recv_timeout(Duration::from_millis(300)),
        Err(RecvTimeoutError::Timeout),
        "a clone still holds the connection"
    );
    drop(clone);
    was_closed.recv_timeout(STEP).expect("the daemon did not see the connection close");
    assert_eq!(
        events.recv_timeout(STEP).unwrap(),
        ClientEvent::Disconnected(DisconnectReason::Local)
    );
    drop(stop);
    thread.join().unwrap();
}

// --- operations (spec §7.5) ------------------------------------------------------------------

/// The operation IDs a scripted daemon received with stop requests, in order.
type Seen = Arc<Mutex<Vec<Vec<u8>>>>;

/// A daemon of instance `instance` that records the operation ID of every stop request and
/// answers it, unless `hang_up_first` is set: then it closes the connection instead, once.
fn operation_daemon(
    channel: &Channel,
    instance: DaemonInstanceId,
    seen: &Seen,
    hang_up_first: bool,
) -> FakeDaemon {
    let seen = Arc::clone(seen);
    let hung_up = Arc::new(AtomicU32::new(u32::from(!hang_up_first)));
    FakeDaemon::start(
        channel,
        after_handshake_of(channel, instance, move |request| match &request.body {
            Some(Request::StopDaemon(_)) => {
                seen.lock().unwrap().push(request.operation_id.clone());
                if hung_up.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Act::Close;
                }
                let stopping = pb::DaemonStopping { ending_kernels: Vec::new() };
                Act::Send(vec![frame(request.request_id, Answer::DaemonStopping(stopping))])
            }
            _ => Act::Close,
        }),
    )
}

/// After a lost connection the operation is repeated on a new connection to the same daemon
/// process, with the same operation ID.
#[test]
fn a_repeated_operation_carries_the_same_operation_id_to_the_same_daemon() {
    let channel = unique_channel("op");
    let seen: Seen = Arc::default();
    let instance = DaemonInstanceId::new();
    let _daemon = operation_daemon(&channel, instance, &seen, true);
    let operation =
        Operation::new(Request::StopDaemon(pb::StopDaemon { force: false, hand_over: false }))
            .unwrap();

    let first = Client::connect(&options(&channel)).unwrap();
    let lost = first.perform(&operation);
    assert!(matches!(lost, Err(ClientError::Disconnected)), "{lost:?}");
    assert_eq!(operation.sent_to(), Some(instance));

    let again = Client::connect(&options(&channel)).unwrap();
    let answer = again.perform(&operation).expect("the repeat is answered");
    assert!(matches!(answer, Answer::DaemonStopping(_)), "{answer:?}");
    let id = operation.id().to_bytes().to_vec();
    assert_eq!(*seen.lock().unwrap(), [id.clone(), id]);

    // A plain request gets a fresh operation ID every time.
    again.stop_daemon(false).unwrap();
    again.stop_daemon(false).unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert!(seen[2].len() == 16 && seen[3].len() == 16 && seen[2] != seen[3]);
    assert!(seen[2] != seen[0] && seen[3] != seen[0]);
}

/// Spec §7.2: another instance ID is another daemon process, which never heard of the
/// operation. It is not sent there.
#[test]
fn an_operation_is_never_repeated_to_another_daemon_process() {
    let channel = unique_channel("opnew");
    let seen: Seen = Arc::default();
    let first_daemon = operation_daemon(&channel, DaemonInstanceId::new(), &seen, true);
    let operation =
        Operation::new(Request::StopDaemon(pb::StopDaemon { force: true, hand_over: false }))
            .unwrap();
    let first = Client::connect(&options(&channel)).unwrap();
    assert!(matches!(first.perform(&operation), Err(ClientError::Disconnected)));
    drop(first);
    drop(first_daemon);

    // A new daemon process serves the channel.
    let _second_daemon = operation_daemon(&channel, DaemonInstanceId::new(), &seen, false);
    let again = Client::connect(&options(&channel)).unwrap();
    assert_ne!(Some(again.daemon().instance), operation.sent_to());
    let refused = again.perform(&operation);
    assert!(matches!(refused, Err(ClientError::AnotherDaemon)), "{refused:?}");
    assert_eq!(seen.lock().unwrap().len(), 1, "nothing was sent to the new daemon");
}

// --- sequenced operation IDs (client protocol 2.1) --------------------------------------------

/// The operation ID and the request of every request a recording daemon received, in order.
type Recorded = Arc<Mutex<Vec<(Vec<u8>, Request)>>>;

/// A daemon of client protocol `version` and instance `instance` that records the operation ID
/// and the kind of every request after the handshake and answers it; with `hang_up_first` it
/// closes the connection instead of answering the first input, once.
fn recording_daemon(
    channel: &Channel,
    version: ProtocolVersion,
    instance: DaemonInstanceId,
    seen: &Recorded,
    hang_up_first: bool,
) -> FakeDaemon {
    let (seen, channel_for_ack) = (Arc::clone(seen), channel.clone());
    let hung_up = Arc::new(AtomicU32::new(u32::from(!hang_up_first)));
    FakeDaemon::start(
        channel,
        Arc::new(move |request: &pb::ClientMessage| {
            let Some(body) = request.body.clone() else { return Act::Close };
            let reply = |answer| Act::Send(vec![frame(request.request_id, answer)]);
            match body {
                Request::Hello(hello) => {
                    let accepted =
                        accept_hello(&hello, &[version], ACCEPTED_KINDS).expect("acceptable");
                    let ack = hello_ack(&accepted, "7.7.7", &[], &channel_for_ack, instance);
                    reply(Answer::HelloAck(ack))
                }
                body => {
                    seen.lock().unwrap().push((request.operation_id.clone(), body.clone()));
                    match body {
                        Request::Input(_) if hung_up.fetch_add(1, Ordering::SeqCst) == 0 => {
                            Act::Close
                        }
                        Request::Input(_) => {
                            reply(Answer::InputAccepted(pb::InputAccepted { seq: 1 }))
                        }
                        Request::Resize(_) => {
                            let size = common_pb::TerminalSize { cols: 80, rows: 24 };
                            reply(Answer::Size(size))
                        }
                        Request::StopDaemon(_) => {
                            reply(Answer::DaemonStopping(pb::DaemonStopping::default()))
                        }
                        _ => reply(Answer::Done(pb::Done {})),
                    }
                }
            }
        }),
    )
}

fn input() -> Request {
    Request::Input(pb::Input::default())
}

/// Plan decision 1: on a 2.1 connection the high-rate requests are numbered on the connection's
/// own stream, in order and without a gap; other mutating requests keep operation IDs.
#[test]
fn high_rate_requests_are_numbered_on_the_connections_stream() {
    let channel = unique_channel("seq");
    let seen = Arc::default();
    let _daemon = recording_daemon(&channel, CURRENT, DaemonInstanceId::new(), &seen, false);
    let client = Client::connect(&options(&channel)).unwrap();
    assert_eq!(client.negotiated(), CURRENT);
    client.request(input()).unwrap();
    client.request(Request::Resize(pb::Resize::default())).unwrap();
    client.request(input()).unwrap();
    client.request(Request::SetPaneState(pb::SetPaneState::default())).unwrap();
    client.stop_daemon(false).unwrap();
    let other = Client::connect(&options(&channel)).unwrap();
    other.request(input()).unwrap();

    let seen = seen.lock().unwrap();
    let keys: Vec<Option<OperationKey>> =
        seen.iter().map(|(id, _)| OperationKey::from_wire(id).unwrap()).collect();
    let Some(OperationKey::Sequenced(first)) = keys[0] else { panic!("{keys:?}") };
    for (counter, key) in (1..=4).zip(&keys[..4]) {
        assert_eq!(*key, Some(OperationKey::Sequenced(SequencedId { counter, ..first })));
    }
    assert!(matches!(keys[4], Some(OperationKey::Unique(_))), "a stop has an ID of its own");
    let Some(OperationKey::Sequenced(second)) = keys[5] else { panic!("{keys:?}") };
    assert_ne!(second.stream, first.stream, "every connection has its own stream");
    assert_eq!(second.counter, 1);
}

/// Spec §7.2: a 2.1 client keeps working with a 2.0 daemon. It sends plain operation IDs, also
/// for a sequenced operation, and never a request of 2.1, which such a daemon would end the
/// connection for.
#[test]
fn a_daemon_of_2_0_gets_plain_ids_and_no_request_of_2_1() {
    let channel = unique_channel("old");
    let seen = Arc::default();
    let _daemon = recording_daemon(&channel, V2_0, DaemonInstanceId::new(), &seen, false);
    let client = Client::connect(&options(&channel)).unwrap();
    assert_eq!(client.negotiated(), V2_0);
    client.request(input()).unwrap();
    let complete = client.request(Request::Complete(pb::Complete::default()));
    assert!(
        matches!(&complete, Err(ClientError::Remote(e)) if e.code == ErrorCode::Unsupported),
        "{complete:?}"
    );
    let history = client.request(Request::QueryHistory(pb::QueryHistory::default()));
    assert!(matches!(history, Err(ClientError::Remote(_))));
    let stream = OperationStream::new();
    let operation = stream.operation(input()).unwrap();
    client.perform(&operation).unwrap();

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "nothing of 2.1 was sent");
    assert_eq!(seen[0].0.len(), 16);
    assert_eq!(seen[1].0, operation.id().to_bytes(), "the plain ID derived from the sequence");
}

/// Spec §7.2: a 2.2 client keeps working with a 2.1 daemon, which knows neither `search`, nor
/// `decide_clipboard`, nor the modifier and media keys: none of them is sent there.
#[test]
fn a_daemon_of_2_1_gets_no_request_and_no_key_of_2_2() {
    use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers, NamedKey};
    let channel = unique_channel("old21");
    let seen = Arc::default();
    let _daemon = recording_daemon(&channel, V2_1, DaemonInstanceId::new(), &seen, false);
    let client = Client::connect(&options(&channel)).unwrap();
    assert_eq!(client.negotiated(), V2_1);
    let search = client.request(Request::Search(pb::Search::default()));
    assert!(
        matches!(&search, Err(ClientError::Remote(e)) if e.code == ErrorCode::Unsupported),
        "{search:?}"
    );
    let decide = client.request(Request::DecideClipboard(pb::DecideClipboard::default()));
    assert!(
        matches!(&decide, Err(ClientError::Remote(e)) if e.code == ErrorCode::Unsupported),
        "{decide:?}"
    );
    let key = |key: Key| {
        let event = InputEvent::Key(KeyEvent {
            key,
            action: KeyAction::Press,
            modifiers: Modifiers::empty(),
            text: String::new(),
            physical: None,
            shifted: None,
            windows_vk: None,
        });
        Request::Input(pb::Input { run: Vec::new(), event: Some((&event).into()) })
    };
    let shift = client.request(key(Key::Named(NamedKey::ShiftLeft)));
    assert!(
        matches!(&shift, Err(ClientError::Remote(e)) if e.code == ErrorCode::Unsupported),
        "{shift:?}"
    );
    client.request(key(Key::Named(NamedKey::Escape))).unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "only the key of 2.0 was sent");
}

/// Spec §7.2: a 2.3 client keeps working with a 2.2 daemon, which knows no request of 2.3: none
/// is sent there, each is refused `UNSUPPORTED` on this side, and the daemon names no build.
#[test]
fn a_daemon_of_2_2_gets_no_request_of_2_3() {
    use console_domain::document::NewCell;
    use console_domain::env::{EnvPath, ExecEnv};
    use console_domain::ids::{AssetId, CellId, DocumentId, ItemId, KernelSessionId, ProfileId};
    use console_domain::ids::{RunId, WorkspaceId};
    use console_domain::run::RunMarks;
    let channel = unique_channel("old22");
    let seen = Arc::default();
    let _daemon = recording_daemon(&channel, V2_2, DaemonInstanceId::new(), &seen, false);
    let client = Client::connect(&options(&channel)).unwrap();
    assert_eq!(client.negotiated(), V2_2);
    assert_eq!(client.daemon().build, None);
    let unsupported = |result: Result<(), ClientError>| {
        assert!(
            matches!(&result, Err(ClientError::Remote(e)) if e.code == ErrorCode::Unsupported),
            "{result:?}"
        );
    };
    let (document, cell, run) = (DocumentId::new(), CellId::new(), RunId::new());
    unsupported(client.set_run_marks(document, run, RunMarks::default()).map(drop));
    unsupported(client.run_cells(document, &[(cell, 1)], false).map(drop));
    unsupported(
        client.import_runbook("R", ProfileId::new(), vec![NewCell::Command("ls".into())]).map(drop),
    );
    unsupported(client.fetch_item(ItemId::new()).map(drop));
    unsupported(client.fetch_asset(AssetId::new(), 0, 0).map(drop));
    unsupported(client.get_workspace_settings(WorkspaceId::new()).map(drop));
    let ask = console_domain::clipboard::ClipboardPolicy::Ask;
    unsupported(client.set_workspace_settings(WorkspaceId::new(), 0, ask).map(drop));
    let item_search = console_domain::search::SearchRequest {
        scope: console_domain::search::SearchScope::Item(ItemId::new()),
        query: console_domain::search::SearchQuery { text: "x".into(), ignore_case: false },
        after: None,
        limit: 0,
    };
    unsupported(client.search(&item_search).map(drop));
    unsupported(client.subscribe_workbench(None).map(drop));
    unsupported(client.unsubscribe_workbench());
    unsupported(client.detect_profiles().map(drop));
    unsupported(client.set_default_profile(ProfileId::new()));
    let path = EnvPath::Host(std::env::temp_dir());
    unsupported(client.translate_path(&path, &ExecEnv::Host).map(drop));
    unsupported(client.resolve_link(KernelSessionId::new(), "file:///tmp/x").map(drop));
    unsupported(client.hand_over_daemon().map(drop));
    // What 2.0 had still goes.
    client.stop_daemon(false).unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "only the plain stop was sent: {seen:?}");
}

/// Spec §7.5 with a sequenced operation: after a lost connection the same stream and counter go
/// to the same daemon process again.
#[test]
fn a_sequenced_operation_is_repeated_with_its_stream_and_counter() {
    let channel = unique_channel("seqop");
    let seen = Arc::default();
    let instance = DaemonInstanceId::new();
    let _daemon = recording_daemon(&channel, CURRENT, instance, &seen, true);
    let stream = OperationStream::new();
    let operation = stream.operation(input()).unwrap();

    let first = Client::connect(&options(&channel)).unwrap();
    assert!(matches!(first.perform(&operation), Err(ClientError::Disconnected)));
    let again = Client::connect(&options(&channel)).unwrap();
    let answer = again.perform(&operation).expect("the repeat is answered");
    assert!(matches!(answer, Answer::InputAccepted(_)), "{answer:?}");
    let next = stream.operation(input()).unwrap();
    again.perform(&next).unwrap();

    let seen = seen.lock().unwrap();
    let key = operation.key().to_wire();
    assert_eq!(key.len(), SequencedId::WIRE_LEN);
    assert_eq!([&seen[0].0, &seen[1].0], [&key, &key]);
    assert_eq!(
        OperationKey::from_wire(&seen[2].0).unwrap(),
        Some(OperationKey::Sequenced(SequencedId { stream: stream.id(), counter: 2 }))
    );
}

/// M1-01 review finding 3: the daemon does not remember a request it refused for its counter,
/// so a stream with a refused counter would stay blocked for 5 minutes. After an
/// `UNSUPPORTED` answer the connection numbers its next request on a new stream, from 1.
#[test]
fn after_an_unsupported_answer_the_connection_continues_on_a_new_stream() {
    let channel = unique_channel("rot");
    let seen: Recorded = Arc::default();
    let recorded = Arc::clone(&seen);
    let refusals = Arc::new(AtomicU32::new(0));
    let _daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| {
            let Some(body) = request.body.clone() else { return Act::Close };
            recorded.lock().unwrap().push((request.operation_id.clone(), body));
            // The second request is refused, as the daemon refuses a skipped counter.
            if refusals.fetch_add(1, Ordering::SeqCst) == 1 {
                let refusal = RemoteError::new(ErrorCode::Unsupported, "skipped a counter");
                return error(request.request_id, refusal);
            }
            Act::Send(vec![frame(
                request.request_id,
                Answer::InputAccepted(pb::InputAccepted { seq: 1 }),
            )])
        }),
    );
    let client = Client::connect(&options(&channel)).unwrap();
    client.request(input()).unwrap();
    let refused = client.request(input());
    assert!(matches!(&refused, Err(e) if e.code() == Some(ErrorCode::Unsupported)), "{refused:?}");
    client.request(input()).unwrap();
    client.request(input()).unwrap();

    let seen = seen.lock().unwrap();
    let ids: Vec<SequencedId> = seen
        .iter()
        .map(|(id, _)| match OperationKey::from_wire(id).unwrap() {
            Some(OperationKey::Sequenced(id)) => id,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!((ids[0].counter, ids[1].counter), (1, 2));
    assert_eq!(ids[1].stream, ids[0].stream);
    assert_ne!(ids[2].stream, ids[0].stream, "a new stream after the refusal");
    assert_eq!((ids[2].counter, ids[3].counter), (1, 2));
    assert_eq!(ids[3].stream, ids[2].stream);
}

/// M1-01 review finding 1: after another daemon instance, nothing numbered for the first one is
/// repeated, and numbering starts again on a new stream.
#[test]
fn another_daemon_process_gets_a_new_stream_and_no_repeat() {
    let channel = unique_channel("inst");
    let seen = Arc::default();
    let first = recording_daemon(&channel, CURRENT, DaemonInstanceId::new(), &seen, true);
    let stream = OperationStream::new();
    let lost = stream.operation(input()).unwrap();
    let client = Client::connect(&options(&channel)).unwrap();
    assert!(matches!(client.perform(&lost), Err(ClientError::Disconnected)));
    drop(client);
    drop(first);

    let _second = recording_daemon(&channel, CURRENT, DaemonInstanceId::new(), &seen, false);
    let client = Client::connect(&options(&channel)).unwrap();
    let refused = client.perform(&lost);
    assert!(matches!(refused, Err(ClientError::AnotherDaemon)), "{refused:?}");
    client.request(input()).unwrap();

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "the unanswered input was not repeated: {seen:?}");
    let Some(OperationKey::Sequenced(first_id)) = OperationKey::from_wire(&seen[0].0).unwrap()
    else {
        panic!("sequenced")
    };
    let Some(OperationKey::Sequenced(next)) = OperationKey::from_wire(&seen[1].0).unwrap() else {
        panic!("sequenced")
    };
    assert_ne!(next.stream, first_id.stream);
    assert_eq!(next.counter, 1);
}
