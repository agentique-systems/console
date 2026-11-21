//! Connection tests over an in-memory pipe with a paused clock: every timeout is exact and no
//! test waits in real time.

use std::sync::Mutex;

use console_platform::ipc::FrameReader;
use console_protocol::Channel;
use console_protocol::ProtocolVersion;
use console_protocol::client::{CLIENT_SUPPORTED, CURRENT, OperationId};
use console_protocol::common::handshake::{ClientKind, DaemonInstanceId, check_ack, hello};
use console_protocol::common::pb as common_pb;
use tokio::io::{AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};

use super::*;
use crate::hub::{Hub, HubSignals};

type Request = pb::client_message::Body;
type Reply = pb::server_message::Body;

/// A daemon without a transport: the hub and what the serving loop would watch.
struct Rig {
    hub: SharedHub,
    signals: HubSignals,
}

/// The instance ID of the test daemons.
const INSTANCE: [u8; 16] = [0x5a; 16];

impl Rig {
    fn new(limits: Limits) -> Rig {
        let identity = Identity {
            version: "1.2.3".into(),
            channel: Channel::dev(),
            pid: 777,
            instance: DaemonInstanceId::from_bytes(INSTANCE),
        };
        let (hub, signals) = Hub::new(identity, limits, None);
        Rig { hub: Arc::new(Mutex::new(hub)), signals }
    }

    /// Accepts one in-memory connection whose pipe holds `pipe_len` bytes per direction.
    fn accept(&self, pipe_len: usize) -> (Wire, JoinHandle<()>) {
        let (client, server) = tokio::io::duplex(pipe_len);
        let slot = ConnSlot::open(&self.hub).expect("below the connection limit");
        let task =
            tokio::spawn(serve_connection(server, slot, None, None, self.signals.stop.clone()));
        (Wire::new(client), task)
    }

    /// Accepts a connection and completes the handshake on it.
    async fn client(&self) -> (Wire, JoinHandle<()>) {
        let (mut wire, task) = self.accept(64 * 1024);
        wire.hello().await;
        (wire, task)
    }

    fn clients(&self) -> usize {
        lock(&self.hub).client_count()
    }
}

/// The client's end of an in-memory connection.
struct Wire {
    reader: FrameReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_request: u64,
}

impl Wire {
    fn new(stream: DuplexStream) -> Wire {
        let (read_half, writer) = tokio::io::split(stream);
        Wire { reader: FrameReader::new(read_half, codec()), writer, next_request: 1 }
    }

    /// Writes arbitrary bytes.
    async fn raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.expect("write bytes");
    }

    async fn send_frame(&mut self, frame: &pb::ClientMessage) {
        let mut bytes = BytesMut::new();
        codec().encode(frame, &mut bytes).expect("encode");
        self.raw(&bytes).await;
    }

    /// Sends a request with the next request ID, with a fresh operation ID when the request
    /// is a mutating one.
    async fn send(&mut self, body: Request) -> u64 {
        let request_id = self.next_request;
        self.next_request += 1;
        let operation_id = if client::is_mutating(&body) {
            OperationId::new().to_bytes().to_vec()
        } else {
            Vec::new()
        };
        let frame = pb::ClientMessage { request_id, operation_id, body: Some(body) };
        self.send_frame(&frame).await;
        request_id
    }

    /// The next frame; `None` at a clean end of stream.
    async fn recv(&mut self) -> Option<pb::ServerMessage> {
        self.reader.read::<pb::ServerMessage>().await.expect("read frame")
    }

    async fn call(&mut self, body: Request) -> Reply {
        let request_id = self.send(body).await;
        let frame = self.recv().await.expect("a reply, not the end of the stream");
        assert_eq!(frame.request_id, request_id, "the reply carries the request ID");
        frame.body.expect("a reply has a body")
    }

    async fn hello(&mut self) -> common_pb::HelloAck {
        let hello = hello(ClientKind::Cli, "0.0.1", CLIENT_SUPPORTED, &[]);
        match self.call(Request::Hello(hello)).await {
            Reply::HelloAck(ack) => ack,
            other => panic!("expected HelloAck, got {other:?}"),
        }
    }

    async fn status(&mut self) -> pb::DaemonStatusReply {
        match self.call(status_request()).await {
            Reply::DaemonStatus(status) => status,
            other => panic!("expected a status, got {other:?}"),
        }
    }

    /// Expects a typed error that answers `request_id`, followed by the end of the stream.
    async fn expect_error_then_close(&mut self, request_id: u64, code: ErrorCode) {
        let frame = self.recv().await.expect("a typed error before the close");
        assert_eq!(frame.request_id, request_id);
        match frame.body {
            Some(Reply::Error(error)) => assert_eq!(RemoteError::from(error).code, code),
            other => panic!("expected an error, got {other:?}"),
        }
        assert_eq!(self.recv().await, None, "the connection must be closed after the error");
    }
}

fn status_request() -> Request {
    Request::DaemonStatus(pb::DaemonStatus {})
}

/// Whether `reply` is the status of a test daemon.
fn is_status(reply: Option<&Reply>) -> bool {
    matches!(reply, Some(Reply::DaemonStatus(status)) if status.instance_id == INSTANCE)
}

/// The virtual time that passed since `start`, which a paused clock makes exact.
fn elapsed(start: Instant) -> Duration {
    Instant::now() - start
}

// --- handshake (spec §7.2) -------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn handshake_acknowledges_version_channel_and_instance() {
    let rig = Rig::new(Limits::default());
    let (mut wire, _task) = rig.accept(4096);
    assert_eq!(rig.clients(), 0, "not a client before the handshake");
    let ack = wire.hello().await;
    let accepted = check_ack(&ack, CLIENT_SUPPORTED).expect("an acknowledgement the client takes");
    assert_eq!(accepted.negotiated, CURRENT);
    assert_eq!(accepted.channel, Channel::dev());
    assert_eq!(accepted.daemon_version, "1.2.3");
    assert_eq!(accepted.instance, DaemonInstanceId::from_bytes(INSTANCE));
    assert!(accepted.capabilities.is_empty());
    assert_eq!(wire.status().await.clients, 1);
    assert_eq!(rig.clients(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_hello_with_only_an_unknown_major_is_refused_with_what_the_daemon_speaks() {
    let rig = Rig::new(Limits::default());
    let (mut wire, task) = rig.accept(4096);
    let offer = [ProtocolVersion::new(9, 0)];
    let request_id = wire.send(Request::Hello(hello(ClientKind::Gui, "9.0.0", &offer, &[]))).await;
    let frame = wire.recv().await.expect("a refusal");
    assert_eq!(frame.request_id, request_id);
    let Some(Reply::Error(error)) = frame.body else { panic!("expected an error") };
    let error = RemoteError::from(error);
    assert_eq!(error.code, ErrorCode::IncompatibleVersion);
    let daemon = error.daemon.expect("the refusal says what the daemon speaks");
    assert_eq!(daemon.supported, client::DAEMON_SUPPORTED);
    assert_eq!(daemon.version, "1.2.3");
    assert_eq!(wire.recv().await, None);
    task.await.unwrap();
    assert_eq!(rig.clients(), 0);

    // The first protocol (major 1) is a mismatch too.
    let (mut wire, _task) = rig.accept(4096);
    let old = [ProtocolVersion::new(1, 0)];
    let request_id = wire.send(Request::Hello(hello(ClientKind::Cli, "0.1.0", &old, &[]))).await;
    wire.expect_error_then_close(request_id, ErrorCode::IncompatibleVersion).await;
}

#[tokio::test(start_paused = true)]
async fn a_first_frame_that_is_not_hello_is_refused_and_closed() {
    let rig = Rig::new(Limits::default());
    let (mut wire, task) = rig.accept(4096);
    let request_id = wire.send(status_request()).await;
    wire.expect_error_then_close(request_id, ErrorCode::Unsupported).await;
    task.await.unwrap();

    // A Hello without a request ID cannot be answered either.
    let (mut wire, _task) = rig.accept(4096);
    let hello = hello(ClientKind::Cli, "0.0.1", CLIENT_SUPPORTED, &[]);
    let frame = pb::ClientMessage {
        request_id: 0,
        operation_id: Vec::new(),
        body: Some(Request::Hello(hello)),
    };
    wire.send_frame(&frame).await;
    wire.expect_error_then_close(0, ErrorCode::Unsupported).await;
}

/// The client endpoint serves the GUI, the CLI and CROP producers (spec §7.2); a session host
/// or a hello without a kind is refused.
#[tokio::test(start_paused = true)]
async fn a_client_kind_this_endpoint_does_not_serve_is_refused_and_closed() {
    let rig = Rig::new(Limits::default());
    let (mut wire, _task) = rig.accept(4096);
    let host = hello(ClientKind::Host, "0.0.1", CLIENT_SUPPORTED, &[]);
    let request_id = wire.send(Request::Hello(host)).await;
    wire.expect_error_then_close(request_id, ErrorCode::PermissionDenied).await;
    let (mut wire, _task) = rig.accept(4096);
    let mut nameless = hello(ClientKind::Cli, "0.0.1", CLIENT_SUPPORTED, &[]);
    nameless.client_kind = common_pb::ClientKind::Unspecified as i32;
    let request_id = wire.send(Request::Hello(nameless)).await;
    wire.expect_error_then_close(request_id, ErrorCode::PermissionDenied).await;
    assert_eq!(rig.clients(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_sends_no_hello_is_closed_at_the_time_limit() {
    let rig = Rig::new(Limits::default());
    let start = Instant::now();
    let (mut wire, task) = rig.accept(4096);
    assert_eq!(wire.recv().await, None);
    assert_eq!(elapsed(start), Duration::from_secs(5));
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_hello_that_trickles_in_too_slowly_is_closed_at_the_time_limit() {
    let rig = Rig::new(Limits::default());
    let start = Instant::now();
    let (mut wire, _task) = rig.accept(4096);
    // A header that announces 20 bytes, then one byte every 2 seconds.
    wire.raw(&[0, 0, 0, 20]).await;
    let Wire { reader, writer, .. } = &mut wire;
    let closed = async {
        let end = reader.read::<pb::ServerMessage>().await;
        assert!(matches!(end, Ok(None)), "expected a close, got {end:?}");
        elapsed(start)
    };
    let drip = async {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            // The daemon may be gone already; that is the point.
            let _ = writer.write_all(&[1]).await;
        }
    };
    let (closed_after, ()) = tokio::join!(closed, drip);
    assert_eq!(closed_after, Duration::from_secs(5));
}

#[tokio::test(start_paused = true)]
async fn garbage_before_the_handshake_closes_the_connection() {
    let rig = Rig::new(Limits::default());
    // A valid length, then bytes that are not a message.
    let (mut wire, _task) = rig.accept(4096);
    wire.raw(&[0, 0, 0, 2, 0x12, 0x7F]).await;
    wire.expect_error_then_close(0, ErrorCode::Unsupported).await;

    // A header that announces 4 GiB, and one just past the 1 MiB frame limit (spec §7.2).
    for header in [[0xFF; 4], (1u32 << 20 | 1).to_be_bytes()] {
        let (mut wire, _task) = rig.accept(4096);
        wire.raw(&header).await;
        wire.expect_error_then_close(0, ErrorCode::Unsupported).await;
    }
}

// --- protocol validation after the handshake (spec §12.2) ------------------------------------

#[tokio::test(start_paused = true)]
async fn a_malformed_frame_closes_only_its_own_connection() {
    let rig = Rig::new(Limits::default());
    let (mut good, _good_task) = rig.client().await;

    let (mut bad, bad_task) = rig.client().await;
    bad.raw(&[0, 0, 0, 2, 0x12, 0x7F]).await;
    bad.expect_error_then_close(0, ErrorCode::Unsupported).await;
    bad_task.await.unwrap();

    let (mut huge, huge_task) = rig.client().await;
    huge.raw(&u32::MAX.to_be_bytes()).await;
    huge.expect_error_then_close(0, ErrorCode::Unsupported).await;
    huge_task.await.unwrap();

    // A frame that decodes but carries no body this daemon knows.
    let (mut empty, empty_task) = rig.client().await;
    let frame = pb::ClientMessage { request_id: 4, operation_id: Vec::new(), body: None };
    empty.send_frame(&frame).await;
    empty.expect_error_then_close(4, ErrorCode::Unsupported).await;
    empty_task.await.unwrap();

    assert_eq!(good.status().await.clients, 1);
    assert_eq!(rig.clients(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_request_the_daemon_does_not_serve_keeps_the_connection() {
    let rig = Rig::new(Limits::default());
    let (mut wire, task) = rig.client().await;
    let reply = wire.call(Request::ListSurfaces(pb::ListSurfaces::default())).await;
    assert!(
        matches!(&reply, Reply::Error(e) if e.code == common_pb::ErrorCode::Unsupported as i32),
        "{reply:?}"
    );
    assert_eq!(wire.status().await.clients, 1);
    assert!(!task.is_finished());
}

#[tokio::test(start_paused = true)]
async fn an_idle_connection_stays_open_but_an_unfinished_frame_is_closed_after_the_limit() {
    let rig = Rig::new(Limits::default());
    let (mut wire, task) = rig.client().await;

    // Idle is not stalled: nothing is buffered, so nothing is pinned.
    tokio::time::sleep(Duration::from_secs(3600)).await;
    wire.status().await;

    // A header that announces 10 bytes and 2 of them, then silence.
    let start = Instant::now();
    wire.raw(&[0, 0, 0, 10, 1, 2]).await;
    wire.expect_error_then_close(0, ErrorCode::Unsupported).await;
    assert_eq!(elapsed(start), Duration::from_secs(30));
    task.await.unwrap();
    assert_eq!(rig.clients(), 0);
}

#[tokio::test(start_paused = true)]
async fn dripping_bytes_does_not_extend_the_time_an_unfinished_frame_may_be_held() {
    let rig = Rig::new(Limits::default());
    let (mut wire, _task) = rig.client().await;
    let start = Instant::now();
    wire.raw(&[0, 0, 0, 100]).await;
    let Wire { reader, writer, .. } = &mut wire;
    let closed = async {
        let error = reader.read::<pb::ServerMessage>().await;
        assert!(matches!(error, Ok(Some(_))), "expected a typed error, got {error:?}");
        elapsed(start)
    };
    let drip = async {
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_secs(20)).await;
            let _ = writer.write_all(&[7]).await;
        }
    };
    let (closed_after, ()) = tokio::join!(closed, drip);
    // Thirty seconds after the frame started, not after its latest byte.
    assert_eq!(closed_after, Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn a_frame_that_arrives_in_pieces_within_the_limit_is_served() {
    let rig = Rig::new(Limits::default());
    let (mut wire, _task) = rig.client().await;
    let frame =
        pb::ClientMessage { request_id: 3, operation_id: Vec::new(), body: Some(status_request()) };
    let mut bytes = BytesMut::new();
    codec().encode(&frame, &mut bytes).unwrap();
    for byte in bytes.iter() {
        wire.raw(&[*byte]).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let reply = wire.recv().await.unwrap();
    assert_eq!(reply.request_id, 3);
    assert!(is_status(reply.body.as_ref()));
}

// --- backpressure for replies (spec §6.5) -----------------------------------------------------

/// The wire form of `count` status requests with request IDs `first_id..`.
fn pipelined_requests(first_id: u64, count: u64) -> BytesMut {
    let mut bytes = BytesMut::new();
    for request_id in first_id..first_id + count {
        let frame = pb::ClientMessage {
            request_id,
            operation_id: Vec::new(),
            body: Some(status_request()),
        };
        codec().encode(&frame, &mut bytes).expect("encode");
    }
    bytes
}

/// A client may send requests as fast as it likes: far more than the outbound queue holds, in
/// one write, while it reads. Every one is answered, in order, and nobody is disconnected.
#[tokio::test(start_paused = true)]
async fn more_pipelined_requests_than_the_queue_holds_are_all_answered_in_order() {
    const REQUESTS: u64 = 20_000;
    for queue in [Limits::default().outbound_queue_frames, 16, 1] {
        assert!(REQUESTS as usize > 4 * queue);
        let rig = Rig::new(Limits { outbound_queue_frames: queue, ..Limits::default() });
        let (mut wire, task) = rig.client().await;
        let start = Instant::now();
        // The handshake used request ID 1.
        let bytes = pipelined_requests(2, REQUESTS);
        let Wire { reader, writer, .. } = &mut wire;
        let send = async { writer.write_all(&bytes).await.expect("write the requests") };
        let receive = async {
            for request_id in 2..2 + REQUESTS {
                let frame =
                    reader.read::<pb::ServerMessage>().await.expect("read").unwrap_or_else(|| {
                        panic!("disconnected before reply {request_id} (queue {queue})")
                    });
                assert_eq!(frame.request_id, request_id);
                assert!(is_status(frame.body.as_ref()));
            }
        };
        tokio::join!(send, receive);
        assert_eq!(elapsed(start), Duration::ZERO, "nothing waited for a timer (queue {queue})");
        assert_eq!(rig.clients(), 1);
        assert!(!task.is_finished());
        wire.next_request = 2 + REQUESTS;
        wire.status().await;
    }
}

/// A few replies still being built off the hub (two completions and two fetches) never hold
/// back the requests that follow them, keystrokes say; only reservations beyond their threshold
/// do, until the replies are queued or dropped.
#[tokio::test(start_paused = true)]
async fn replies_still_being_built_hold_back_requests_only_beyond_their_threshold() {
    use crate::serving::{COMPLETION_REPLY_BYTES, FETCH_REPLY_BYTES};
    let rig = Rig::new(Limits::default());
    let (mut wire, _task) = rig.client().await;
    let outlet = lock(&rig.hub).outlet_of(1).expect("the first client");
    let outstanding: Vec<_> =
        [COMPLETION_REPLY_BYTES, COMPLETION_REPLY_BYTES, FETCH_REPLY_BYTES, FETCH_REPLY_BYTES]
            .into_iter()
            .map(|bytes| outlet.reserve(bytes))
            .collect();
    let start = Instant::now();
    wire.status().await;
    assert_eq!(elapsed(start), Duration::ZERO, "answered at once");

    // Reserved while the connection reads its next request, as handling a request does; the
    // connection looks at its queue again before it reads more.
    let more: Vec<_> = (0..4).map(|_| outlet.reserve(FETCH_REPLY_BYTES)).collect();
    outlet.written();
    settle().await;
    let request_id = wire.send(status_request()).await;
    let held = tokio::time::timeout(Duration::from_secs(5), wire.recv()).await;
    assert!(held.is_err(), "held back while the reservations are past their threshold");
    drop(more);
    let frame = wire.recv().await.expect("answered once replies are released");
    assert_eq!(frame.request_id, request_id);
    drop(outstanding);
    assert_eq!(outlet.reserved_bytes(), 0);
}

/// A client that sends requests and does not read the replies stalls itself and nobody else.
/// It is not disconnected, however long it takes, and the time the daemon spent not reading
/// its requests is not held against it.
#[tokio::test(start_paused = true)]
async fn a_client_that_does_not_read_its_replies_only_stalls_itself() {
    // Far more than the pipes and the queue hold together, so the client's write must block.
    const REQUESTS: u64 = 30_000;
    let rig = Rig::new(Limits::default());
    let (mut other, _other_task) = rig.client().await;
    let (wire, task) = rig.client().await;
    let Wire { mut reader, mut writer, .. } = wire;

    // The write cannot finish: the daemon stops reading once the replies back up.
    let bytes = pipelined_requests(2, REQUESTS);
    let sending = tokio::spawn(async move {
        writer.write_all(&bytes).await.expect("write the requests");
        writer
    });
    // Four times the limit for an unfinished frame, with part of a request in the daemon's
    // buffer and the rest still in the pipe.
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(!sending.is_finished(), "the daemon read requests it had no room to answer");
    assert!(!task.is_finished());
    assert_eq!(rig.clients(), 2, "a client must not be disconnected for not reading replies");
    let backlog = lock(&rig.hub).backlog(2).expect("still a client");
    assert!(backlog <= Limits::default().reply_pause_mark() + 1, "backlog {backlog}");

    // Everybody else is served as if nothing had happened.
    let start = Instant::now();
    other.status().await;
    assert_eq!(elapsed(start), Duration::ZERO);

    // When the client finally reads, every request is answered, in order.
    for request_id in 2..2 + REQUESTS {
        let frame = reader.read::<pb::ServerMessage>().await.unwrap().expect("a reply");
        assert_eq!(frame.request_id, request_id);
        assert!(is_status(frame.body.as_ref()));
    }
    sending.await.unwrap();
    assert_eq!(rig.clients(), 2);
}

/// Lets tasks that were told to end be dropped by the runtime.
async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// Flood, never read, then leave: a client pipelines far more requests than the queue holds,
/// reads nothing, and closes. The daemon forgets it at once, with nothing left behind: no
/// connection slot, no queue, no task.
#[tokio::test(start_paused = true)]
async fn a_flooding_client_that_closes_without_reading_is_forgotten_at_once() {
    const REQUESTS: u64 = 30_000;
    let rig = Rig::new(Limits::default());
    let (mut other, _other_task) = rig.client().await;
    settle().await;
    let tasks = || tokio::runtime::Handle::current().metrics().num_alive_tasks();
    let connections = || lock(&rig.hub).connection_count();
    let baseline = (tasks(), connections(), rig.clients());
    assert_eq!((baseline.1, baseline.2), (1, 1));

    let (wire, task) = rig.client().await;
    let Wire { reader, mut writer, .. } = wire;
    let bytes = pipelined_requests(2, REQUESTS);
    let sending = tokio::spawn(async move { writer.write_all(&bytes).await });
    // The flood backs up: the daemon holds the requests back and the client's write blocks.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!sending.is_finished() && !task.is_finished());
    assert_eq!((connections(), rig.clients()), (2, 2));
    assert!(tasks() > baseline.0);

    // The client goes away without having read a single reply.
    let start = Instant::now();
    sending.abort();
    assert!(sending.await.unwrap_err().is_cancelled());
    drop(reader);
    timeout(Duration::from_secs(60), task)
        .await
        .expect("the daemon kept the connection of a client that is gone")
        .unwrap();
    assert_eq!(elapsed(start), Duration::ZERO, "forgotten at once, not after a timeout");
    settle().await;

    assert_eq!(lock(&rig.hub).backlog(2), None, "its queue is gone");
    let after = (tasks(), connections(), rig.clients());
    assert_eq!(after, baseline, "(tasks, connections, clients) are back to the baseline");
    other.status().await;
}

/// The limit for an unfinished frame measures the peer, not the daemon: when the daemon
/// resumes reading after holding requests back, the frame's time starts afresh. From then on
/// the limit holds as before.
#[tokio::test(start_paused = true)]
async fn time_the_daemon_spent_not_reading_does_not_count_against_an_unfinished_frame() {
    let stall = Duration::from_secs(30);
    let frame =
        pb::ClientMessage { request_id: 7, operation_id: Vec::new(), body: Some(status_request()) };
    let mut bytes = BytesMut::new();
    codec().encode(&frame, &mut bytes).unwrap();
    let (head, tail) = bytes.split_at(5);

    let (mut client, server) = tokio::io::duplex(1024);
    let mut inbound = Inbound::new(server, codec());
    client.write_all(head).await.unwrap();
    // The daemon takes in the first part of the frame, then stops reading for a minute.
    assert!(timeout(Duration::from_secs(1), inbound.next(stall)).await.is_err());
    tokio::time::sleep(Duration::from_secs(60)).await;

    inbound.restart_stall_clock();
    let start = Instant::now();
    let rest = async {
        tokio::time::sleep(Duration::from_secs(20)).await;
        client.write_all(tail).await.unwrap();
    };
    let (next, ()) = tokio::join!(inbound.next(stall), rest);
    assert_eq!(next.unwrap(), Some(frame));
    assert_eq!(elapsed(start), Duration::from_secs(20));

    // Without a restart, the same wait is the peer's own: the frame is overdue at once.
    client.write_all(head).await.unwrap();
    assert!(timeout(Duration::from_secs(1), inbound.next(stall)).await.is_err());
    tokio::time::sleep(Duration::from_secs(60)).await;
    let start = Instant::now();
    assert!(matches!(inbound.next(stall).await, Err(InboundError::Stalled)));
    assert_eq!(elapsed(start), Duration::ZERO);
}

// --- lifecycle (spec §3.10 invariant, §6.8) ----------------------------------------------------

#[tokio::test(start_paused = true)]
async fn stop_answers_the_requester_and_closes_every_connection() {
    let rig = Rig::new(Limits::default());
    let (mut requester, requester_task) = rig.client().await;
    let (mut bystander, bystander_task) = rig.client().await;

    let stop = Request::StopDaemon(pb::StopDaemon { force: false, hand_over: false });
    let reply = requester.call(stop).await;
    assert_eq!(reply, Reply::DaemonStopping(pb::DaemonStopping { ending_kernels: Vec::new() }));
    assert_eq!(requester.recv().await, None);
    assert_eq!(bystander.recv().await, None);
    requester_task.await.unwrap();
    bystander_task.await.unwrap();
    assert_eq!(*rig.signals.stop.borrow(), Some(StopReason::Requested));

    // A connection that arrives during the shutdown is closed without a handshake.
    let (mut late, late_task) = rig.accept(4096);
    assert_eq!(late.recv().await, None);
    late_task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_connection_beyond_the_limit_is_refused_with_a_typed_error() {
    let limits = Limits { max_connections: 1, ..Limits::default() };
    let rig = Rig::new(limits.clone());
    let (mut first, _task) = rig.client().await;

    assert!(ConnSlot::open(&rig.hub).is_none());
    let (client, server) = tokio::io::duplex(4096);
    tokio::spawn(refuse_connection(server, limits));
    let mut refused = Wire::new(client);
    refused.expect_error_then_close(0, ErrorCode::QuotaExceeded).await;

    first.status().await;
}

#[test]
fn only_an_elevated_peer_of_a_non_elevated_daemon_is_refused() {
    use Elevation::{Elevated, Standard};
    let refused = elevation_refusal(Standard, Some(Elevated)).expect("refused");
    assert_eq!(refused.code, ErrorCode::PermissionDenied);
    assert!(refused.message.contains("not elevated"), "{}", refused.message);
    assert_eq!(elevation_refusal(Standard, Some(Standard)), None);
    assert_eq!(elevation_refusal(Standard, None), None);
    assert_eq!(elevation_refusal(Elevated, Some(Elevated)), None);
    assert_eq!(elevation_refusal(Elevated, Some(Standard)), None);
}

/// An elevated peer's `Hello` is answered with the typed refusal under its own request ID, and
/// the connection is closed (spec §12.4).
#[tokio::test(start_paused = true)]
async fn an_elevated_peer_is_answered_with_a_typed_refusal_and_closed() {
    let limits = Limits::default();
    let refusal = elevation_refusal(Elevation::Standard, Some(Elevation::Elevated)).unwrap();
    let (client, server) = tokio::io::duplex(4096);
    tokio::spawn(refuse_elevated(server, limits, refusal));
    let mut wire = Wire::new(client);
    let hello = hello(ClientKind::Gui, "0.0.1", CLIENT_SUPPORTED, &[]);
    let request_id = wire.send(Request::Hello(hello)).await;
    wire.expect_error_then_close(request_id, ErrorCode::PermissionDenied).await;
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_connection_task_still_leaves_the_books_clean() {
    let rig = Rig::new(Limits::default());
    let (_wire, task) = rig.client().await;
    assert_eq!(rig.clients(), 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(rig.clients(), 0);
    assert_eq!(lock(&rig.hub).connection_count(), 0);
}
