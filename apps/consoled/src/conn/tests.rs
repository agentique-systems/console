//! Connection tests over an in-memory pipe with a paused clock: every timeout is exact and no
//! test waits in real time.

use std::sync::Mutex;

use bytes::BytesMut;
use console_platform::ipc::FrameReader;
use console_protocol::handshake::{check_ack, hello};
use console_protocol::version::{CLIENT_SUPPORTED, CURRENT};
use console_protocol::{Channel, ProtocolVersion};
use tokio::io::{AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};

use super::*;
use crate::hub::{Hub, HubSignals};

/// A daemon without a transport: the hub and what the serving loop would watch.
pub(super) struct Rig {
    pub(super) hub: SharedHub,
    pub(super) signals: HubSignals,
}

/// The identity of the test daemons.
pub(super) const INSTANCE: [u8; 16] = [0x5a; 16];

impl Rig {
    pub(super) fn new(limits: Limits) -> Rig {
        Rig::with_sessions(limits, crate::sessions::test_sessions())
    }

    pub(super) fn with_sessions(limits: Limits, sessions: crate::sessions::Sessions) -> Rig {
        let identity = Identity {
            version: "1.2.3".into(),
            channel: Channel::dev(),
            pid: 777,
            instance_id: INSTANCE,
        };
        let (hub, signals) = Hub::new(identity, limits, None, sessions);
        Rig { hub: Arc::new(Mutex::new(hub)), signals }
    }

    /// Accepts one in-memory connection whose pipe holds `pipe_len` bytes per direction.
    pub(super) fn accept(&self, pipe_len: usize) -> (Wire, JoinHandle<()>) {
        let (client, server) = tokio::io::duplex(pipe_len);
        let slot = ConnSlot::open(&self.hub).expect("below the connection limit");
        let task =
            tokio::spawn(serve_connection(server, slot, None, None, self.signals.stop.clone()));
        (Wire::new(client), task)
    }

    /// Accepts a connection and completes the handshake on it.
    pub(super) async fn client(&self) -> (Wire, JoinHandle<()>) {
        let (mut wire, task) = self.accept(64 * 1024);
        wire.hello().await;
        (wire, task)
    }

    fn clients(&self) -> usize {
        lock(&self.hub).client_count()
    }

    fn resources(&self) -> usize {
        lock(&self.hub).resource_count()
    }
}

/// The client's end of an in-memory connection.
pub(super) struct Wire {
    pub(super) reader: FrameReader<ReadHalf<DuplexStream>>,
    pub(super) writer: WriteHalf<DuplexStream>,
    pub(super) next_request: u64,
}

impl Wire {
    pub(super) fn new(stream: DuplexStream) -> Wire {
        let (read_half, writer) = tokio::io::split(stream);
        Wire { reader: FrameReader::new(read_half, FrameCodec::new()), writer, next_request: 1 }
    }

    /// Writes arbitrary bytes.
    pub(super) async fn raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.expect("write bytes");
    }

    pub(super) async fn send_frame(&mut self, frame: &pb::ClientFrame) {
        let mut bytes = BytesMut::new();
        FrameCodec::new().encode(frame, &mut bytes).expect("encode");
        self.raw(&bytes).await;
    }

    pub(super) async fn send(&mut self, body: Request) -> u64 {
        let request_id = self.next_request;
        self.next_request += 1;
        let frame = pb::ClientFrame { request_id, operation_id: Vec::new(), body: Some(body) };
        self.send_frame(&frame).await;
        request_id
    }

    /// The next frame; `None` at a clean end of stream.
    pub(super) async fn recv(&mut self) -> Option<pb::ServerFrame> {
        self.reader.read::<pb::ServerFrame>().await.expect("read frame")
    }

    pub(super) async fn call(&mut self, body: Request) -> Reply {
        let request_id = self.send(body).await;
        let frame = self.recv().await.expect("a reply, not the end of the stream");
        assert_eq!(frame.request_id, request_id, "the reply echoes the request ID");
        frame.body.expect("a reply has a body")
    }

    pub(super) async fn hello(&mut self) -> pb::HelloAck {
        let hello = hello(pb::ClientKind::Cli, "0.0.1", CLIENT_SUPPORTED, &[]);
        match self.call(Request::Hello(hello)).await {
            Reply::HelloAck(ack) => ack,
            other => panic!("expected HelloAck, got {other:?}"),
        }
    }

    async fn create_toy(&mut self, tick_interval_ms: u32) -> Vec<u8> {
        let create = Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms });
        match self.call(create).await {
            Reply::ToyCreate(created) => created.resource_id,
            other => panic!("unexpected reply {other:?}"),
        }
    }

    async fn subscribe(&mut self, toy: &[u8], last_seq: u64) -> pb::ToySubscribeResponse {
        let subscribe =
            Request::ToySubscribe(pb::ToySubscribeRequest { resource_id: toy.to_vec(), last_seq });
        match self.call(subscribe).await {
            Reply::ToySubscribe(response) => response,
            other => panic!("unexpected reply {other:?}"),
        }
    }

    /// The next stream event as `(seq, value)`.
    async fn event(&mut self) -> (u64, u64) {
        let frame = self.recv().await.expect("an event, not the end of the stream");
        assert_eq!(frame.request_id, 0, "stream events carry request ID 0");
        match frame.body {
            Some(Reply::ToyEvent(event)) => (event.seq, event.value),
            other => panic!("unexpected stream frame {other:?}"),
        }
    }

    /// Expects a typed error that answers `request_id`, followed by the end of the stream.
    async fn expect_error_then_close(&mut self, request_id: u64, code: pb::ErrorCode) {
        let frame = self.recv().await.expect("a typed error before the close");
        assert_eq!(frame.request_id, request_id);
        match frame.body {
            Some(Reply::Error(error)) => assert_eq!(RemoteError::from(error).code, code),
            other => panic!("expected an error, got {other:?}"),
        }
        assert_eq!(self.recv().await, None, "the connection must be closed after the error");
    }
}

fn ping(nonce: u64) -> Request {
    Request::Ping(pb::PingRequest { nonce })
}

fn pong(nonce: u64) -> Reply {
    Reply::Ping(pb::PingResponse { nonce })
}

/// The virtual time that passed since `start`, which a paused clock makes exact.
fn elapsed(start: Instant) -> Duration {
    Instant::now() - start
}

// --- handshake (spec §6.5) -------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn handshake_acknowledges_version_channel_and_pid() {
    let rig = Rig::new(Limits::default());
    let (mut wire, _task) = rig.accept(4096);
    assert_eq!(rig.clients(), 0, "not a client before the handshake");
    let ack = wire.hello().await;
    assert_eq!(check_ack(&ack, CLIENT_SUPPORTED), Ok(CURRENT));
    assert_eq!(ack.channel, "dev");
    assert_eq!(ack.daemon_pid, 777);
    assert_eq!(ack.daemon_version, "1.2.3");
    assert_eq!(ack.capabilities, [capability::TOY, capability::SESSIONS]);
    assert_eq!(ack.daemon_instance_id, INSTANCE);
    assert_eq!(wire.call(ping(5)).await, pong(5));
    assert_eq!(rig.clients(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_hello_with_only_an_unknown_major_is_refused_and_closed() {
    let rig = Rig::new(Limits::default());
    let (mut wire, task) = rig.accept(4096);
    let offer = [ProtocolVersion::new(9, 0)];
    let request_id =
        wire.send(Request::Hello(hello(pb::ClientKind::Gui, "9.0.0", &offer, &[]))).await;
    wire.expect_error_then_close(request_id, pb::ErrorCode::IncompatibleVersion).await;
    task.await.unwrap();
    assert_eq!(rig.clients(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_first_frame_that_is_not_hello_is_refused_and_closed() {
    let rig = Rig::new(Limits::default());
    let (mut wire, task) = rig.accept(4096);
    let request_id = wire.send(ping(1)).await;
    wire.expect_error_then_close(request_id, pb::ErrorCode::InvalidRequest).await;
    task.await.unwrap();

    // A Hello without a request ID cannot be answered either.
    let (mut wire, _task) = rig.accept(4096);
    let hello = hello(pb::ClientKind::Cli, "0.0.1", CLIENT_SUPPORTED, &[]);
    let frame = pb::ClientFrame {
        request_id: 0,
        operation_id: Vec::new(),
        body: Some(Request::Hello(hello)),
    };
    wire.send_frame(&frame).await;
    wire.expect_error_then_close(0, pb::ErrorCode::InvalidRequest).await;
}

#[tokio::test(start_paused = true)]
async fn a_hello_without_a_client_kind_is_refused_and_closed() {
    let rig = Rig::new(Limits::default());
    let (mut wire, _task) = rig.accept(4096);
    let hello = hello(pb::ClientKind::Unspecified, "0.0.1", CLIENT_SUPPORTED, &[]);
    let request_id = wire.send(Request::Hello(hello)).await;
    wire.expect_error_then_close(request_id, pb::ErrorCode::InvalidRequest).await;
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
        let end = reader.read::<pb::ServerFrame>().await;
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
    wire.expect_error_then_close(0, pb::ErrorCode::InvalidRequest).await;

    // A header that announces 4 GiB.
    let (mut wire, _task) = rig.accept(4096);
    wire.raw(&[0xFF; 4]).await;
    wire.expect_error_then_close(0, pb::ErrorCode::InvalidRequest).await;
}

// --- protocol validation after the handshake (spec §13.2) ------------------------------------

#[tokio::test(start_paused = true)]
async fn a_malformed_frame_closes_only_its_own_connection() {
    let rig = Rig::new(Limits::default());
    let (mut good, _good_task) = rig.client().await;
    good.create_toy(0).await;

    let (mut bad, bad_task) = rig.client().await;
    bad.raw(&[0, 0, 0, 2, 0x12, 0x7F]).await;
    bad.expect_error_then_close(0, pb::ErrorCode::InvalidRequest).await;
    bad_task.await.unwrap();

    let (mut huge, huge_task) = rig.client().await;
    huge.raw(&u32::MAX.to_be_bytes()).await;
    huge.expect_error_then_close(0, pb::ErrorCode::InvalidRequest).await;
    huge_task.await.unwrap();

    // A frame that decodes but carries no body this daemon knows.
    let (mut empty, empty_task) = rig.client().await;
    let frame = pb::ClientFrame { request_id: 4, operation_id: Vec::new(), body: None };
    empty.send_frame(&frame).await;
    empty.expect_error_then_close(4, pb::ErrorCode::InvalidRequest).await;
    empty_task.await.unwrap();

    assert_eq!(good.call(ping(9)).await, pong(9));
    assert_eq!((rig.clients(), rig.resources()), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn an_idle_connection_stays_open_but_an_unfinished_frame_is_closed_after_the_limit() {
    let rig = Rig::new(Limits::default());
    let (mut wire, task) = rig.client().await;

    // Idle is not stalled: nothing is buffered, so nothing is pinned.
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(wire.call(ping(1)).await, pong(1));

    // A header that announces 10 bytes and 2 of them, then silence.
    let start = Instant::now();
    wire.raw(&[0, 0, 0, 10, 1, 2]).await;
    wire.expect_error_then_close(0, pb::ErrorCode::InvalidRequest).await;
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
        let error = reader.read::<pb::ServerFrame>().await;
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
    let frame = pb::ClientFrame { request_id: 3, operation_id: Vec::new(), body: Some(ping(8)) };
    let mut bytes = BytesMut::new();
    FrameCodec::new().encode(&frame, &mut bytes).unwrap();
    for byte in bytes.iter() {
        wire.raw(&[*byte]).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let reply = wire.recv().await.unwrap();
    assert_eq!((reply.request_id, reply.body), (3, Some(pong(8))));
}

// --- backpressure for replies (spec §6.4) -----------------------------------------------------

/// The wire form of `count` pings with request IDs `first_id..`, each with its ID as nonce.
fn pipelined_pings(first_id: u64, count: u64) -> BytesMut {
    let mut bytes = BytesMut::new();
    for request_id in first_id..first_id + count {
        let frame =
            pb::ClientFrame { request_id, operation_id: Vec::new(), body: Some(ping(request_id)) };
        FrameCodec::new().encode(&frame, &mut bytes).expect("encode");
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
        let bytes = pipelined_pings(2, REQUESTS);
        let Wire { reader, writer, .. } = &mut wire;
        let send = async { writer.write_all(&bytes).await.expect("write the requests") };
        let receive = async {
            for request_id in 2..2 + REQUESTS {
                let frame =
                    reader.read::<pb::ServerFrame>().await.expect("read").unwrap_or_else(|| {
                        panic!("disconnected before reply {request_id} (queue {queue})")
                    });
                assert_eq!((frame.request_id, frame.body), (request_id, Some(pong(request_id))));
            }
        };
        tokio::join!(send, receive);
        assert_eq!(elapsed(start), Duration::ZERO, "nothing waited for a timer (queue {queue})");
        assert_eq!(rig.clients(), 1);
        assert!(!task.is_finished());
        wire.next_request = 2 + REQUESTS;
        assert_eq!(wire.call(ping(3)).await, pong(3));
    }
}

/// The same with requests that each cause a stream event for their own sender: the event
/// comes before the reply, every time, and the stream has no gap.
#[tokio::test(start_paused = true)]
async fn pipelined_requests_that_cause_events_keep_event_before_reply_order() {
    const BUMPS: u64 = 5_000;
    let rig = Rig::new(Limits { outbound_queue_frames: 64, ..Limits::default() });
    let (mut wire, _task) = rig.client().await;
    let toy = wire.create_toy(0).await;
    wire.subscribe(&toy, 0).await;

    let mut bytes = BytesMut::new();
    for i in 0..BUMPS {
        let bump = Request::ToyBump(pb::ToyBumpRequest { resource_id: toy.clone() });
        let frame =
            pb::ClientFrame { request_id: 100 + i, operation_id: Vec::new(), body: Some(bump) };
        FrameCodec::new().encode(&frame, &mut bytes).unwrap();
    }
    let Wire { reader, writer, .. } = &mut wire;
    let send = async { writer.write_all(&bytes).await.expect("write the requests") };
    let receive = async {
        for i in 0..BUMPS {
            let seq = i + 1;
            let event = reader.read::<pb::ServerFrame>().await.unwrap().expect("an event");
            assert_eq!(event.request_id, 0, "the event comes before the reply (bump {seq})");
            assert!(
                matches!(event.body, Some(Reply::ToyEvent(e)) if e.seq == seq && e.value == seq)
            );
            let reply = reader.read::<pb::ServerFrame>().await.unwrap().expect("a reply");
            assert_eq!(reply.request_id, 100 + i);
            assert_eq!(reply.body, Some(Reply::ToyBump(pb::ToyBumpResponse { seq })));
        }
    };
    tokio::join!(send, receive);
    assert_eq!(rig.clients(), 1);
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
    let bytes = pipelined_pings(2, REQUESTS);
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
    assert_eq!(other.call(ping(9)).await, pong(9));
    assert_eq!(elapsed(start), Duration::ZERO);

    // When the client finally reads, every request is answered, in order.
    for request_id in 2..2 + REQUESTS {
        let frame = reader.read::<pb::ServerFrame>().await.unwrap().expect("a reply");
        assert_eq!((frame.request_id, frame.body), (request_id, Some(pong(request_id))));
    }
    sending.await.unwrap();
    assert_eq!(rig.clients(), 2);
}

/// Flood, never read, then leave: a client pipelines far more requests than the queue holds,
/// reads nothing, and closes. The daemon forgets it at once, with nothing left behind: no
/// connection slot, no queue, no task, no timer.
#[tokio::test(start_paused = true)]
async fn a_flooding_client_that_closes_without_reading_is_forgotten_at_once() {
    const REQUESTS: u64 = 30_000;
    let rig = Rig::new(Limits::default());
    let (mut other, _other_task) = rig.client().await;
    settle().await;
    let tasks = || tokio::runtime::Handle::current().metrics().num_alive_tasks();
    let connections = || lock(&rig.hub).connection_count();
    let baseline = (tasks(), connections(), rig.clients(), lock(&rig.hub).ticker_count());
    assert_eq!((baseline.1, baseline.2, baseline.3), (1, 1, 0));

    let (wire, task) = rig.client().await;
    let Wire { reader, mut writer, .. } = wire;
    let bytes = pipelined_pings(2, REQUESTS);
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
    let after = (tasks(), connections(), rig.clients(), lock(&rig.hub).ticker_count());
    assert_eq!(after, baseline, "(tasks, connections, clients, timers) are back to the baseline");
    assert_eq!(other.call(ping(4)).await, pong(4));
}

/// The limit for an unfinished frame measures the peer, not the daemon: when the daemon
/// resumes reading after holding requests back, the frame's time starts afresh. From then on
/// the limit holds as before.
#[tokio::test(start_paused = true)]
async fn time_the_daemon_spent_not_reading_does_not_count_against_an_unfinished_frame() {
    let stall = Duration::from_secs(30);
    let frame = pb::ClientFrame { request_id: 7, operation_id: Vec::new(), body: Some(ping(7)) };
    let mut bytes = BytesMut::new();
    FrameCodec::new().encode(&frame, &mut bytes).unwrap();
    let (head, tail) = bytes.split_at(5);

    let (mut client, server) = tokio::io::duplex(1024);
    let mut inbound = Inbound::new(server, FrameCodec::new());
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

// --- self-tick timers -------------------------------------------------------------------------

/// Lets tasks that were told to end be dropped by the runtime.
async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// Destroying a resource ends its timer task at once, whatever the period: creating and
/// destroying resources any number of times leaves no task behind. Counted, not timed.
#[tokio::test(start_paused = true)]
async fn timers_of_destroyed_resources_do_not_accumulate() {
    let rig = Rig::new(Limits::default());
    let (mut wire, task) = rig.client().await;
    let longest = u32::try_from(Limits::default().max_tick_interval.as_millis()).unwrap();
    let tickers = || lock(&rig.hub).ticker_count();
    assert_eq!(tickers(), 0);

    let start = Instant::now();
    for _ in 0..1_000 {
        let toy = wire.create_toy(longest).await;
        let destroy = Request::ToyDestroy(pb::ToyDestroyRequest { resource_id: toy });
        assert_eq!(wire.call(destroy).await, Reply::ToyDestroy(pb::ToyDestroyResponse {}));
    }
    settle().await;
    assert_eq!(tickers(), 0, "timer tasks of destroyed resources are still alive");
    assert_eq!(elapsed(start), Duration::ZERO, "no timer had to fire for that");

    // A live resource has exactly one, and keeps it when its creator is gone.
    let kept = wire.create_toy(longest).await;
    wire.create_toy(0).await;
    settle().await;
    assert_eq!(tickers(), 1);
    drop(wire);
    task.await.unwrap();
    settle().await;
    assert_eq!((tickers(), rig.resources()), (1, 2));

    // A period above the documented maximum is refused and starts nothing.
    let (mut wire, _task) = rig.client().await;
    let too_long = Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms: longest + 1 });
    let reply = wire.call(too_long).await;
    assert!(matches!(reply, Reply::Error(e) if e.code == pb::ErrorCode::InvalidRequest as i32));
    settle().await;
    assert_eq!(tickers(), 1);

    // Stopping the daemon ends the last one.
    let destroy = Request::ToyDestroy(pb::ToyDestroyRequest { resource_id: kept });
    wire.call(destroy).await;
    wire.create_toy(longest).await;
    settle().await;
    assert_eq!(tickers(), 1);
    lock(&rig.hub).request_stop(StopReason::Requested);
    settle().await;
    assert_eq!(tickers(), 0);
}

// --- lifecycle (spec §4.5 invariant, §6.7) ----------------------------------------------------

#[tokio::test(start_paused = true)]
async fn closing_a_client_leaves_its_resource_running_and_ticking() {
    let rig = Rig::new(Limits::default());
    let (mut owner, owner_task) = rig.client().await;
    let toy = owner.create_toy(20).await;
    owner.subscribe(&toy, 0).await;
    let start = Instant::now();
    assert_eq!(
        [owner.event().await, owner.event().await, owner.event().await],
        [(1, 1), (2, 2), (3, 3)]
    );
    assert_eq!(elapsed(start), Duration::from_millis(60), "one event per tick period");

    // The creating client goes away without a word.
    drop(owner);
    owner_task.await.unwrap();
    assert_eq!((rig.clients(), rig.resources()), (0, 1));
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Another client finds the resource further along and resumes without a gap. Ten ticks
    // fell into the 200 ms; the one at the very end may or may not have run yet.
    let (mut other, _other_task) = rig.client().await;
    let Reply::ToyList(list) = other.call(Request::ToyList(pb::ToyListRequest {})).await else {
        panic!("expected the resource list");
    };
    assert_eq!(list.resources.len(), 1);
    assert!(list.resources[0].last_seq >= 12, "the resource stopped at {:?}", list.resources[0]);
    let response = other.subscribe(&toy, 3).await;
    assert_eq!((response.snapshot, response.resume_seq), (false, 3));
    let first = other.event().await;
    assert_eq!(first, (4, 4), "the replay continues right after the last seen event");
    let mut last = first.0;
    for _ in 0..12 {
        let (seq, value) = other.event().await;
        assert_eq!((seq, value), (last + 1, last + 1));
        last = seq;
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_that_never_reads_is_disconnected_and_does_not_delay_others() {
    let limits = Limits { outbound_queue_frames: 4, ..Limits::default() };
    let rig = Rig::new(limits);
    let (mut fast, _fast_task) = rig.client().await;
    let toy = fast.create_toy(0).await;
    fast.subscribe(&toy, 0).await;

    // A pipe of 64 bytes holds two events; four more wait in the queue.
    let (mut slow, slow_task) = rig.accept(64);
    slow.hello().await;
    slow.subscribe(&toy, 0).await;
    assert_eq!(rig.clients(), 2);

    let start = Instant::now();
    for expected in 1..=50u64 {
        let bump = Request::ToyBump(pb::ToyBumpRequest { resource_id: toy.clone() });
        fast.send(bump).await;
        // The event is queued before the reply to the request that caused it.
        assert_eq!(fast.event().await, (expected, expected));
        let reply = fast.recv().await.unwrap();
        assert_eq!(reply.body, Some(Reply::ToyBump(pb::ToyBumpResponse { seq: expected })));
    }
    assert_eq!(elapsed(start), Duration::ZERO, "the fast client never waited for the slow one");

    // The slow client's connection task ends by itself. (Bounded, so that a daemon which
    // fails to disconnect it fails this test instead of hanging it.)
    timeout(Duration::from_secs(60), slow_task)
        .await
        .expect("the slow client was never disconnected")
        .unwrap();
    assert_eq!((rig.clients(), rig.resources()), (1, 1));
    // The slow client finds what was written before it was cut off, then the end.
    let mut seen = 0;
    while let Ok(Some(frame)) = slow.reader.read::<pb::ServerFrame>().await {
        assert!(matches!(frame.body, Some(Reply::ToyEvent(event)) if event.seq == seen + 1));
        seen += 1;
    }
    assert!((1..50).contains(&seen), "saw {seen} events");
}

#[tokio::test(start_paused = true)]
async fn stop_answers_the_requester_and_closes_every_connection() {
    let rig = Rig::new(Limits::default());
    let (mut requester, requester_task) = rig.client().await;
    let (mut bystander, bystander_task) = rig.client().await;

    let stop = Request::DaemonStop(pb::DaemonStopRequest { force: false });
    assert_eq!(requester.call(stop).await, Reply::DaemonStop(pb::DaemonStopResponse {}));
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
async fn a_refused_stop_keeps_the_connection_and_the_daemon() {
    let rig = Rig::new(Limits::default());
    let (mut wire, _task) = rig.client().await;
    wire.create_toy(0).await;
    let stop = Request::DaemonStop(pb::DaemonStopRequest { force: false });
    let reply = wire.call(stop).await;
    assert!(matches!(reply, Reply::Error(e) if e.code == pb::ErrorCode::PermissionDenied as i32));
    assert_eq!(wire.call(ping(2)).await, pong(2));
    assert_eq!(*rig.signals.stop.borrow(), None);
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
    refused.expect_error_then_close(0, pb::ErrorCode::QuotaExceeded).await;

    assert_eq!(first.call(ping(1)).await, pong(1));
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_connection_task_still_leaves_the_books_clean() {
    let rig = Rig::new(Limits::default());
    let (mut wire, task) = rig.client().await;
    wire.create_toy(0).await;
    assert_eq!(rig.clients(), 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!((rig.clients(), rig.resources()), (0, 1));
}
