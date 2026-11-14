//! The local IPC endpoint under measurement (spec §6.5 "Transport", "Framing and encoding";
//! metrics M-03 and M-05 of §2.4).
//!
//! The codec benchmarks ([`crate::codec`]) leave the endpoint out. This module measures it:
//! a named pipe on Windows, a Unix domain socket elsewhere, through the product's own
//! transport (`console_platform::ipc`) and frame helpers.
//!
//! One process plays both sides. [`EchoServer`] is a stand-in daemon: a Tokio listener on a
//! channel of its own, on its own threads, which answers four requests the way the daemon
//! will have to (handshake first, then requests):
//!
//! | Request | Reply |
//! |---|---|
//! | `Hello` | `HelloAck` after version negotiation |
//! | `PingRequest` | `PingResponse` with the same nonce |
//! | `SessionInputRequest` | one one-row `DocumentDelta` stream frame, numbered in order |
//! | `DocumentSubscribeRequest` | the configured number of `DocumentDelta` stream frames |
//!
//! The client runs on the calling thread, as a blocking client (what the GUI and the CLI
//! use) or as a Tokio client.
//!
//! **Included** in every number: encoding and decoding with `FrameCodec`, the system calls
//! of both sides, the peer's wake-up through the pipe or socket, and, for the connect
//! metric, the identity checks of both sides and the creation of the next pipe instance.
//!
//! **Not included:** a PTY, VT parsing, the block model, rendering, a second process (both
//! ends share one address space, though not a thread), the hand-off from a reader thread to
//! the UI thread, and whatever a real daemon does between reading a request and writing the
//! reply. The numbers are therefore the transport's share of M-03 and M-05, not M-03 or
//! M-05 themselves.

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use console_platform::ipc::{self, Connection, IpcError, Listener, blocking};
use console_protocol::handshake::{self, HandshakeError};
use console_protocol::version::{CLIENT_SUPPORTED, DAEMON_SUPPORTED, ProtocolVersion};
use console_protocol::{Channel, ChannelError, FrameCodec, RemoteError, capability, pb};
use prost::Message;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use crate::codec::{M03_BUDGET_NS, MIB, TimerFacts, UNIT_MB_PER_S};
use crate::delta::{self, DATASET, DATASET_SEED, STREAM_SEQ_BASE};
use crate::latency::{LatencyRecorder, Summary};
use crate::machine::MachineInfo;
use crate::result::{BenchResult, Direction, Statistic};

/// The M-05 budget of spec §2.4: reconnect to a running local session p95 < 300 ms, in
/// nanoseconds.
pub const M05_BUDGET_NS: f64 = 300_000_000.0;

/// Unit of the request/reply metrics.
pub const UNIT_NS_PER_ROUND_TRIP: &str = "ns/roundtrip";
/// Unit of the connect + handshake metric.
pub const UNIT_NS_PER_CONNECT: &str = "ns/connect";
/// Unit of the per-frame stream metric.
pub const UNIT_NS_PER_FRAME: &str = "ns/frame";

/// Worker threads of the stand-in daemon's Tokio runtime.
pub const SERVER_WORKERS: usize = 2;

/// How long [`EchoServer::start`] waits for the listener to exist.
const START_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a stopping server waits for connections whose client is gone to finish.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
/// How long a stopping server waits for its runtime's threads.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// How long [`EchoServer::stop`] waits for the endpoint name to disappear.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Why an IPC measurement could not be completed. Every variant fails the run: a benchmark
/// that measured something else than intended must not produce a number.
#[derive(Debug, thiserror::Error)]
pub enum IpcBenchError {
    /// The transport or the framing failed.
    #[error(transparent)]
    Ipc(#[from] IpcError),
    /// The generated channel name was refused.
    #[error("invalid channel name: {0}")]
    Channel(#[from] ChannelError),
    /// The handshake was refused by this side.
    #[error("handshake refused: {0}")]
    Handshake(#[from] HandshakeError),
    /// The server answered with an error frame.
    #[error("the server answered with an error: {0}")]
    Remote(RemoteError),
    /// The connection ended where a frame was expected.
    #[error("the connection ended before the expected frame arrived")]
    ServerClosed,
    /// A frame arrived that is not the answer to the request, or is out of order.
    #[error("unexpected frame: {0}")]
    Unexpected(String),
    /// The recorder was too small for the run (see `LatencyRecorder` overflow rules).
    #[error("latency recorder dropped {0} sample(s)")]
    DroppedSamples(u64),
    /// A throughput sample took no measurable time, so no rate can be derived from it.
    #[error("a sample of {0} lasted less than one timer step")]
    TimerTooCoarse(String),
    /// The run did not finish inside its time box (CLAUDE.md: benchmarks are time-boxed).
    #[error("time box of {0:?} exceeded")]
    TimeBoxExceeded(Duration),
    /// The stand-in daemon failed, did not see the traffic the client sent, or did not
    /// release its endpoint.
    #[error("the benchmark server failed: {0}")]
    Server(String),
    /// Any other operating-system error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// A channel name no other benchmark, test, or process uses: tag, process ID, and a
/// per-process counter (COMMON.md: every test and benchmark has its own channel).
pub fn unique_channel(tag: &str) -> Result<Channel, ChannelError> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Channel::new(format!("b-{tag}-{}-{n}", std::process::id()))
}

// ---------------------------------------------------------------------------------------
// The stand-in daemon
// ---------------------------------------------------------------------------------------

/// A document the server streams when a client subscribes to it.
#[derive(Debug, Clone)]
pub struct StreamSpec {
    /// The document ID a `DocumentSubscribeRequest` names.
    pub document_id: Vec<u8>,
    /// The `DocumentDelta` stream frame to send; its sequence number is replaced per frame.
    pub frame: pb::ServerFrame,
    /// How many frames one subscription receives, numbered `STREAM_SEQ_BASE + 1 ..`.
    pub frames: u64,
}

/// What the server saw. A benchmark compares it with what the client sent, so that a run in
/// which the two sides disagree fails.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerStats {
    /// Connections accepted.
    pub connections: u64,
    /// Request frames read.
    pub requests: u64,
    /// Stream frames written for subscriptions.
    pub stream_frames: u64,
}

/// State shared by the accept loop and every connection.
#[derive(Debug)]
struct Shared {
    channel: Channel,
    /// The one-row delta sent for every `SessionInputRequest`.
    echo: pb::ServerFrame,
    streams: Vec<StreamSpec>,
    connections: AtomicU64,
    requests: AtomicU64,
    stream_frames: AtomicU64,
    /// The first server-side failure.
    failure: Mutex<Option<String>>,
}

impl Shared {
    fn fail(&self, what: String) {
        let mut failure = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
        failure.get_or_insert(what);
    }

    fn stats(&self) -> ServerStats {
        ServerStats {
            connections: self.connections.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            stream_frames: self.stream_frames.load(Ordering::Relaxed),
        }
    }
}

/// The stand-in daemon: a Tokio listener on a unique channel, served by its own runtime
/// ([`SERVER_WORKERS`] worker threads) on its own threads.
///
/// [`stop`](Self::stop) (or dropping the server) ends the accept loop, closes every
/// connection, shuts the runtime down, and joins the thread; `stop` also proves that the
/// endpoint name is free again.
#[derive(Debug)]
pub struct EchoServer {
    shared: Arc<Shared>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl EchoServer {
    /// Binds a new endpoint and starts serving it. `tag` (lowercase letters, digits, `-`;
    /// at most 8 characters) becomes part of the channel name.
    pub fn start(tag: &str, streams: Vec<StreamSpec>) -> Result<EchoServer, IpcBenchError> {
        let shared = Arc::new(Shared {
            channel: unique_channel(tag)?,
            echo: delta::delta_frame(1, DATASET_SEED),
            streams,
            connections: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            stream_frames: AtomicU64::new(0),
            failure: Mutex::new(None),
        });
        let (stop_tx, stop_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), IpcBenchError>>();
        let served = Arc::clone(&shared);
        let thread =
            std::thread::Builder::new().name("bench-ipc-server".to_owned()).spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(SERVER_WORKERS)
                    .thread_name("bench-ipc-worker")
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => {
                        runtime.block_on(serve_endpoint(served, stop_rx, ready_tx));
                        runtime.shutdown_timeout(SHUTDOWN_GRACE);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.into()));
                    }
                }
            })?;
        let mut server = EchoServer { shared, stop: Some(stop_tx), thread: Some(thread) };
        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(server),
            Ok(Err(e)) => {
                server.shut_down();
                Err(e)
            }
            Err(_) => {
                // Not joined: a thread that never reported may never return either.
                drop(server.stop.take());
                drop(server.thread.take());
                Err(IpcBenchError::Server("the listener did not start in time".to_owned()))
            }
        }
    }

    /// The channel the server listens on.
    #[must_use]
    pub fn channel(&self) -> &Channel {
        &self.shared.channel
    }

    /// What the server has seen so far.
    #[must_use]
    pub fn stats(&self) -> ServerStats {
        self.shared.stats()
    }

    /// Signals the accept loop and joins the server thread. Idempotent.
    fn shut_down(&mut self) -> bool {
        if let Some(stop) = self.stop.take() {
            // The receiver is gone only if the thread already ended.
            let _ = stop.send(());
        }
        match self.thread.take() {
            Some(thread) => thread.join().is_ok(),
            None => true,
        }
    }

    /// Stops the server and returns what it saw.
    ///
    /// Close every client connection first. Fails when a connection task failed, the server
    /// thread panicked, or the endpoint name still exists afterwards: a benchmark must not
    /// leave a listener behind.
    pub fn stop(mut self) -> Result<ServerStats, IpcBenchError> {
        if !self.shut_down() {
            return Err(IpcBenchError::Server("the server thread panicked".to_owned()));
        }
        let failure = self.shared.failure.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(failure) = failure {
            return Err(IpcBenchError::Server(failure));
        }
        let deadline = Instant::now() + RELEASE_TIMEOUT;
        loop {
            match blocking::connect(&self.shared.channel) {
                Err(IpcError::NotRunning) => return Ok(self.shared.stats()),
                still_there if Instant::now() >= deadline => {
                    let state = match still_there {
                        Ok(_) => "accepts connections".to_owned(),
                        Err(e) => format!("answers with: {e}"),
                    };
                    return Err(IpcBenchError::Server(format!(
                        "the endpoint of channel {} still exists after the server stopped ({state})",
                        self.shared.channel
                    )));
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }
}

impl Drop for EchoServer {
    fn drop(&mut self) {
        self.shut_down();
    }
}

/// The accept loop. Reports through `ready` whether the endpoint could be bound.
async fn serve_endpoint(
    shared: Arc<Shared>,
    mut stop: oneshot::Receiver<()>,
    ready: mpsc::Sender<Result<(), IpcBenchError>>,
) {
    let mut listener = match Listener::bind(&shared.channel) {
        Ok(listener) => listener,
        Err(e) => {
            let _ = ready.send(Err(e.into()));
            return;
        }
    };
    let _ = ready.send(Ok(()));

    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            // Resolves on the stop signal and when the `EchoServer` is dropped.
            _ = &mut stop => break,
            accepted = listener.accept() => match accepted {
                Ok(connection) => {
                    shared.connections.fetch_add(1, Ordering::Relaxed);
                    connections.spawn(serve_connection(connection, Arc::clone(&shared)));
                }
                Err(e) => {
                    shared.fail(format!("accept failed: {e}"));
                    break;
                }
            },
            Some(finished) = connections.join_next() => {
                if let Err(e) = finished && e.is_panic() {
                    shared.fail("a connection task panicked".to_owned());
                }
            }
        }
    }
    drop(listener);
    // Connections whose client is gone end by themselves at end-of-stream; the rest is
    // aborted, which closes their pipe instances or sockets.
    let drained = tokio::time::timeout(DRAIN_GRACE, async {
        while let Some(finished) = connections.join_next().await {
            if let Err(e) = finished
                && e.is_panic()
            {
                shared.fail("a connection task panicked".to_owned());
            }
        }
    })
    .await;
    if drained.is_err() {
        connections.shutdown().await;
    }
}

async fn serve_connection(connection: Connection, shared: Arc<Shared>) {
    match connection_loop(connection, &shared).await {
        // The client went away in the middle of an answer: its problem, reported there.
        Ok(()) | Err(IpcBenchError::Ipc(IpcError::Closed)) => {}
        Err(e) => shared.fail(format!("a connection failed: {e}")),
    }
}

fn reply(request_id: u64, body: pb::server_frame::Body) -> pb::ServerFrame {
    pb::ServerFrame { request_id, body: Some(body) }
}

fn error_reply(request_id: u64, error: RemoteError) -> pb::ServerFrame {
    reply(request_id, pb::server_frame::Body::Error(error.into()))
}

/// Serves one connection until the client closes it (spec §6.5 "Handshake": no request is
/// valid before `Hello`).
async fn connection_loop(connection: Connection, shared: &Shared) -> Result<(), IpcBenchError> {
    use pb::client_frame::Body;

    let (read_half, write_half) = tokio::io::split(connection);
    let mut reader = ipc::FrameReader::new(read_half, FrameCodec::new());
    let mut writer = ipc::FrameWriter::new(write_half, FrameCodec::new());
    let mut echo = shared.echo.clone();
    let mut echo_seq = STREAM_SEQ_BASE;
    let mut greeted = false;

    while let Some(frame) = reader.read::<pb::ClientFrame>().await? {
        shared.requests.fetch_add(1, Ordering::Relaxed);
        let request_id = frame.request_id;
        match frame.body {
            Some(Body::Hello(hello)) if !greeted => {
                match handshake::accept_hello(&hello, DAEMON_SUPPORTED) {
                    Ok(accepted) => {
                        let ack = handshake::hello_ack(
                            &accepted,
                            env!("CARGO_PKG_VERSION"),
                            &[capability::SESSIONS],
                            &shared.channel,
                            std::process::id(),
                        );
                        let ack = reply(request_id, pb::server_frame::Body::HelloAck(ack));
                        writer.write(&ack).await?;
                        greeted = true;
                    }
                    Err(refused) => {
                        writer.write(&error_reply(request_id, refused.into())).await?;
                        return Ok(());
                    }
                }
            }
            _ if !greeted => {
                let error = RemoteError::invalid_request("the first frame must be Hello");
                writer.write(&error_reply(request_id, error)).await?;
                return Ok(());
            }
            Some(Body::Ping(ping)) => {
                let pong = pb::PingResponse { nonce: ping.nonce };
                writer.write(&reply(request_id, pb::server_frame::Body::Ping(pong))).await?;
            }
            Some(Body::SessionInput(_)) => {
                // The daemon would hand the bytes to the PTY here; the echo comes back as a
                // stream frame, not as a reply.
                echo_seq += 1;
                delta::set_seq(&mut echo, echo_seq);
                writer.write(&echo).await?;
            }
            Some(Body::DocumentSubscribe(subscribe)) => {
                let Some(spec) =
                    shared.streams.iter().find(|s| s.document_id == subscribe.document_id)
                else {
                    let error = RemoteError::not_found("no such document");
                    writer.write(&error_reply(request_id, error)).await?;
                    continue;
                };
                let mut frame = spec.frame.clone();
                for i in 1..=spec.frames {
                    delta::set_seq(&mut frame, STREAM_SEQ_BASE + i);
                    writer.write(&frame).await?;
                    shared.stream_frames.fetch_add(1, Ordering::Relaxed);
                }
            }
            _ => {
                let error = RemoteError::unsupported("not served by the benchmark server");
                writer.write(&error_reply(request_id, error)).await?;
                return Ok(());
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Requests and replies, shared by both clients
// ---------------------------------------------------------------------------------------

fn hello_frame(request_id: u64) -> pb::ClientFrame {
    let hello = handshake::hello(
        pb::ClientKind::Gui,
        env!("CARGO_PKG_VERSION"),
        CLIENT_SUPPORTED,
        &[capability::SESSIONS],
    );
    pb::ClientFrame {
        request_id,
        operation_id: Vec::new(),
        body: Some(pb::client_frame::Body::Hello(hello)),
    }
}

/// Does not allocate: the operation ID is an empty vector.
fn ping_frame(request_id: u64, nonce: u64) -> pb::ClientFrame {
    pb::ClientFrame {
        request_id,
        operation_id: Vec::new(),
        body: Some(pb::client_frame::Body::Ping(pb::PingRequest { nonce })),
    }
}

fn subscribe_frame(request_id: u64, document_id: &[u8]) -> pb::ClientFrame {
    let subscribe = pb::DocumentSubscribeRequest {
        document_id: document_id.to_vec(),
        ..pb::DocumentSubscribeRequest::default()
    };
    pb::ClientFrame {
        request_id,
        operation_id: Vec::new(),
        body: Some(pb::client_frame::Body::DocumentSubscribe(subscribe)),
    }
}

/// A short description of a frame for error messages: never its content.
fn describe(frame: &pb::ServerFrame) -> String {
    use pb::server_frame::Body;
    let body = match &frame.body {
        None => "no body",
        Some(Body::Error(_)) => "Error",
        Some(Body::HelloAck(_)) => "HelloAck",
        Some(Body::Ping(_)) => "PingResponse",
        Some(Body::DocumentDelta(_)) => "DocumentDelta",
        Some(_) => "another message",
    };
    format!("{body} with request_id {}", frame.request_id)
}

fn received(frame: Option<pb::ServerFrame>) -> Result<pb::ServerFrame, IpcBenchError> {
    match frame {
        Some(pb::ServerFrame { body: Some(pb::server_frame::Body::Error(error)), .. }) => {
            Err(IpcBenchError::Remote(error.into()))
        }
        Some(frame) => Ok(frame),
        None => Err(IpcBenchError::ServerClosed),
    }
}

fn expect_ack(frame: pb::ServerFrame, request_id: u64) -> Result<ProtocolVersion, IpcBenchError> {
    match &frame.body {
        Some(pb::server_frame::Body::HelloAck(ack)) if frame.request_id == request_id => {
            Ok(handshake::check_ack(ack, CLIENT_SUPPORTED)?)
        }
        _ => Err(IpcBenchError::Unexpected(format!("{} instead of HelloAck", describe(&frame)))),
    }
}

fn expect_pong(frame: &pb::ServerFrame, request_id: u64, nonce: u64) -> Result<(), IpcBenchError> {
    match &frame.body {
        Some(pb::server_frame::Body::Ping(pong))
            if frame.request_id == request_id && pong.nonce == nonce =>
        {
            Ok(())
        }
        _ => Err(IpcBenchError::Unexpected(format!(
            "{} instead of the PingResponse for request {request_id}",
            describe(frame)
        ))),
    }
}

/// The sequence number of a stream frame, which must be exactly `expected`: frames arrive
/// once and in order (spec §6.5: "ordered, stream-oriented").
fn expect_delta(frame: &pb::ServerFrame, expected: u64) -> Result<(), IpcBenchError> {
    match delta::seq_of(frame) {
        Some(seq) if frame.request_id == 0 && seq == expected => Ok(()),
        Some(seq) => Err(IpcBenchError::Unexpected(format!(
            "DocumentDelta with seq {seq} where seq {expected} was due"
        ))),
        None => Err(IpcBenchError::Unexpected(format!(
            "{} instead of a DocumentDelta",
            describe(frame)
        ))),
    }
}

// ---------------------------------------------------------------------------------------
// The blocking client
// ---------------------------------------------------------------------------------------

/// A blocking client as the GUI and the CLI build it: one connection, cloned once so that
/// reading and writing use separate handles (`console_platform::ipc::blocking`).
#[derive(Debug)]
pub struct BlockingClient {
    reader: blocking::FrameReader<blocking::Stream>,
    writer: blocking::FrameWriter<blocking::Stream>,
    next_request_id: u64,
    /// The sequence number of the last echo delta received.
    echo_seq: u64,
}

impl BlockingClient {
    /// Connects to the server's endpoint. No frame is exchanged yet.
    pub fn connect(channel: &Channel) -> Result<BlockingClient, IpcBenchError> {
        let stream = blocking::connect(channel)?;
        let write_half = stream.try_clone()?;
        Ok(BlockingClient {
            reader: blocking::FrameReader::new(stream, FrameCodec::new()),
            writer: blocking::FrameWriter::new(write_half, FrameCodec::new()),
            next_request_id: 1,
            echo_seq: STREAM_SEQ_BASE,
        })
    }

    fn request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    fn read(&mut self) -> Result<pb::ServerFrame, IpcBenchError> {
        received(self.reader.read::<pb::ServerFrame>()?)
    }

    /// `Hello` → `HelloAck`; returns the negotiated protocol version.
    pub fn handshake(&mut self) -> Result<ProtocolVersion, IpcBenchError> {
        let request_id = self.request_id();
        self.writer.write(&hello_frame(request_id))?;
        expect_ack(self.read()?, request_id)
    }

    /// One `PingRequest` → `PingResponse` round trip; returns the time from just before the
    /// request is encoded to just after the reply is decoded.
    pub fn ping(&mut self, nonce: u64) -> Result<Duration, IpcBenchError> {
        let request = ping_frame(self.request_id(), nonce);
        let start = Instant::now();
        self.writer.write(&request)?;
        let reply = self.reader.read::<pb::ServerFrame>()?;
        let elapsed = start.elapsed();
        expect_pong(&received(reply)?, request.request_id, nonce)?;
        Ok(elapsed)
    }

    /// The keypress-echo shape: sends `input` (a `SessionInputRequest`) and waits for the
    /// next stream delta, which must carry the next sequence number. Returns the time from
    /// just before the request is encoded to just after the delta is decoded.
    pub fn keypress(&mut self, input: &mut pb::ClientFrame) -> Result<Duration, IpcBenchError> {
        input.request_id = self.request_id();
        let start = Instant::now();
        self.writer.write(&*input)?;
        let echo = self.reader.read::<pb::ServerFrame>()?;
        let elapsed = start.elapsed();
        self.echo_seq += 1;
        expect_delta(&received(echo)?, self.echo_seq)?;
        Ok(elapsed)
    }

    /// Subscribes to a document and records the arrival interval of each of its `frames`
    /// stream frames: the first sample starts just before the request is encoded, every
    /// later one when the previous frame had been decoded.
    pub fn stream(
        &mut self,
        document_id: &[u8],
        frames: u64,
        recorder: &mut LatencyRecorder,
    ) -> Result<(), IpcBenchError> {
        let request = subscribe_frame(self.request_id(), document_id);
        let mut last = Instant::now();
        self.writer.write(&request)?;
        for i in 1..=frames {
            let frame = self.reader.read::<pb::ServerFrame>()?;
            let now = Instant::now();
            recorder.record(now.duration_since(last));
            last = now;
            expect_delta(&received(frame)?, STREAM_SEQ_BASE + i)?;
        }
        Ok(())
    }

    /// A second handle to the connection, for a watchdog.
    fn try_clone_stream(&self) -> io::Result<blocking::Stream> {
        self.reader.get_ref().try_clone()
    }
}

/// Connects and completes the handshake, as a reconnecting client does first (M-05, spec
/// §2.4: "IPC connect → first usable frame"; this is the part up to `HelloAck`). Returns
/// the client and the time spent in the two timed parts: `connect` and the handshake.
/// `between` runs between them, untimed.
fn connect_and_greet(
    channel: &Channel,
    between: impl FnOnce(&BlockingClient) -> io::Result<()>,
) -> Result<(BlockingClient, Duration), IpcBenchError> {
    let start = Instant::now();
    let mut client = BlockingClient::connect(channel)?;
    let connected = start.elapsed();
    between(&client)?;
    let start = Instant::now();
    client.handshake()?;
    Ok((client, connected + start.elapsed()))
}

/// Ends a blocking read that would otherwise outlive the time box: at the deadline it shuts
/// the watched connection down, and the reader sees end-of-stream.
#[derive(Debug)]
struct Watchdog {
    state: Arc<WatchState>,
    disarm: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct WatchState {
    fired: AtomicBool,
    watched: Mutex<Option<blocking::Stream>>,
}

impl Watchdog {
    fn arm(deadline: Instant) -> io::Result<Watchdog> {
        let state =
            Arc::new(WatchState { fired: AtomicBool::new(false), watched: Mutex::new(None) });
        let (disarm, disarmed) = mpsc::channel::<()>();
        let shared = Arc::clone(&state);
        let thread =
            std::thread::Builder::new().name("bench-ipc-watchdog".to_owned()).spawn(move || {
                let wait = deadline.saturating_duration_since(Instant::now());
                if let Err(mpsc::RecvTimeoutError::Timeout) = disarmed.recv_timeout(wait) {
                    let mut watched = shared.watched.lock().unwrap_or_else(PoisonError::into_inner);
                    shared.fired.store(true, Ordering::SeqCst);
                    if let Some(stream) = watched.take() {
                        let _ = stream.shutdown();
                    }
                }
            })?;
        Ok(Watchdog { state, disarm: Some(disarm), thread: Some(thread) })
    }

    /// Watches `client` instead of the connection watched before.
    fn watch(&self, client: &BlockingClient) -> io::Result<()> {
        let stream = client.try_clone_stream()?;
        let mut watched = self.state.watched.lock().unwrap_or_else(PoisonError::into_inner);
        if self.state.fired.load(Ordering::SeqCst) {
            stream.shutdown()
        } else {
            *watched = Some(stream);
            Ok(())
        }
    }

    fn fired(&self) -> bool {
        self.state.fired.load(Ordering::SeqCst)
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.disarm.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ---------------------------------------------------------------------------------------
// The Tokio client
// ---------------------------------------------------------------------------------------

/// A Tokio client: the async transport and frame helpers the daemon side uses, on a
/// current-thread runtime of the calling thread.
struct AsyncClient {
    reader: ipc::FrameReader<ReadHalf<Connection>>,
    writer: ipc::FrameWriter<WriteHalf<Connection>>,
    next_request_id: u64,
}

impl AsyncClient {
    async fn connect(channel: &Channel) -> Result<AsyncClient, IpcBenchError> {
        let (read_half, write_half) = tokio::io::split(ipc::connect(channel).await?);
        Ok(AsyncClient {
            reader: ipc::FrameReader::new(read_half, FrameCodec::new()),
            writer: ipc::FrameWriter::new(write_half, FrameCodec::new()),
            next_request_id: 1,
        })
    }

    fn request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    async fn handshake(&mut self) -> Result<ProtocolVersion, IpcBenchError> {
        let request_id = self.request_id();
        self.writer.write(&hello_frame(request_id)).await?;
        expect_ack(received(self.reader.read::<pb::ServerFrame>().await?)?, request_id)
    }

    async fn ping(&mut self, nonce: u64) -> Result<Duration, IpcBenchError> {
        let request = ping_frame(self.request_id(), nonce);
        let start = Instant::now();
        self.writer.write(&request).await?;
        let reply = self.reader.read::<pb::ServerFrame>().await?;
        let elapsed = start.elapsed();
        expect_pong(&received(reply)?, request.request_id, nonce)?;
        Ok(elapsed)
    }

    async fn stream(
        &mut self,
        document_id: &[u8],
        frames: u64,
        recorder: &mut LatencyRecorder,
    ) -> Result<(), IpcBenchError> {
        let request = subscribe_frame(self.request_id(), document_id);
        let mut last = Instant::now();
        self.writer.write(&request).await?;
        for i in 1..=frames {
            let frame = self.reader.read::<pb::ServerFrame>().await?;
            let now = Instant::now();
            recorder.record(now.duration_since(last));
            last = now;
            expect_delta(&received(frame)?, STREAM_SEQ_BASE + i)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// The suite
// ---------------------------------------------------------------------------------------

/// One frame size of the stream measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamPlan {
    /// Name in the metric, e.g. `64kib`.
    pub name: &'static str,
    /// Largest payload of one frame in bytes (see [`delta::sized_frame`]).
    pub max_payload: usize,
    /// Frames per repeat.
    pub frames: u64,
    /// Frames per throughput sample: the fixed batch of the throughput metric. Every plan
    /// uses one mebibyte of frames per sample.
    pub window: u64,
    /// Whether the Tokio client receives this stream as well.
    pub async_client: bool,
}

/// The stream sizes of the full run: 256 MiB per repeat, 256 throughput samples of 1 MiB
/// each. 64 KiB is `console_protocol::STREAM_FRAME_TARGET_LEN`; the others are the sweep
/// that tests that choice.
pub const STREAM_PLANS: &[StreamPlan] = &[
    StreamPlan {
        name: "16kib",
        max_payload: 16 * 1024,
        frames: 16_384,
        window: 64,
        async_client: false,
    },
    StreamPlan {
        name: "64kib",
        max_payload: 64 * 1024,
        frames: 4_096,
        window: 16,
        async_client: true,
    },
    StreamPlan {
        name: "256kib",
        max_payload: 256 * 1024,
        frames: 1_024,
        window: 4,
        async_client: false,
    },
    StreamPlan { name: "1mib", max_payload: MIB, frames: 256, window: 1, async_client: false },
];

/// How much work the IPC suite does.
#[derive(Debug, Clone)]
pub struct IpcSuiteConfig {
    /// Round trips per repeat of each request/reply metric.
    pub round_trips: usize,
    /// Untimed round trips before each request/reply measurement.
    pub warmup_round_trips: usize,
    /// Connections per repeat of the connect + handshake metric.
    pub connections: usize,
    /// Untimed connections before the connect measurement.
    pub warmup_connections: usize,
    /// The stream sizes to measure.
    pub streams: Vec<StreamPlan>,
    /// How often every measurement is repeated. All repeats are stored in the result.
    pub repeats: usize,
    /// The whole suite fails when it runs longer than this.
    pub time_box: Duration,
    /// Extra conditions recorded in every result, e.g. what else the machine was doing.
    pub extra_conditions: BTreeMap<String, String>,
}

impl IpcSuiteConfig {
    /// The measurement the WP M0-12 brief asks for: 100,000 round trips and 1,000
    /// connections per repeat, three repeats, 300 s time box.
    #[must_use]
    pub fn full() -> IpcSuiteConfig {
        IpcSuiteConfig {
            round_trips: 100_000,
            warmup_round_trips: 10_000,
            connections: 1_000,
            warmup_connections: 100,
            streams: STREAM_PLANS.to_vec(),
            repeats: 3,
            time_box: Duration::from_secs(300),
            extra_conditions: BTreeMap::new(),
        }
    }

    /// A few hundred round trips of everything: checks that the suite works, measures
    /// nothing useful.
    #[must_use]
    pub fn smoke() -> IpcSuiteConfig {
        IpcSuiteConfig {
            round_trips: 300,
            warmup_round_trips: 30,
            connections: 20,
            warmup_connections: 2,
            // Eight throughput samples per repeat at every size.
            streams: STREAM_PLANS
                .iter()
                .map(|plan| StreamPlan { frames: plan.window * 8, ..*plan })
                .collect(),
            repeats: 2,
            time_box: Duration::from_secs(120),
            extra_conditions: BTreeMap::new(),
        }
    }
}

/// State shared by every measurement of one suite run.
struct Run<'a> {
    config: &'a IpcSuiteConfig,
    machine: &'a MachineInfo,
    timer: TimerFacts,
    deadline: Instant,
}

/// The wire length (header included) of `message` as one frame.
fn wire_len<M: Message>(message: &M) -> usize {
    console_protocol::frame::HEADER_LEN + message.encoded_len()
}

impl Run<'_> {
    fn check_time_box(&self) -> Result<(), IpcBenchError> {
        if Instant::now() > self.deadline {
            return Err(IpcBenchError::TimeBoxExceeded(self.config.time_box));
        }
        Ok(())
    }

    /// Reports an exceeded time box as such, whatever error the cut-off connection caused.
    fn timed_out<T>(
        &self,
        watchdog: &Watchdog,
        outcome: Result<T, IpcBenchError>,
    ) -> Result<T, IpcBenchError> {
        match outcome {
            Err(_) if watchdog.fired() => Err(IpcBenchError::TimeBoxExceeded(self.config.time_box)),
            other => other,
        }
    }

    /// `warmup` discarded samples, then `samples` recorded samples per repeat. `sample` is
    /// called with a running index, starting at 0.
    fn record_repeats(
        &self,
        samples: usize,
        warmup: usize,
        mut sample: impl FnMut(u64) -> Result<Duration, IpcBenchError>,
    ) -> Result<Vec<LatencyRecorder>, IpcBenchError> {
        let mut index = 0u64;
        for i in 0..warmup {
            sample(index)?;
            index += 1;
            if i % 256 == 0 {
                self.check_time_box()?;
            }
        }
        let mut repeats = Vec::with_capacity(self.config.repeats);
        for _ in 0..self.config.repeats {
            let mut recorder = LatencyRecorder::with_capacity(samples);
            for i in 0..samples {
                recorder.record(sample(index)?);
                index += 1;
                // Between samples, never inside one.
                if i % 256 == 0 {
                    self.check_time_box()?;
                }
            }
            if recorder.dropped() > 0 {
                return Err(IpcBenchError::DroppedSamples(recorder.dropped()));
            }
            repeats.push(recorder);
        }
        self.check_time_box()?;
        Ok(repeats)
    }

    /// Conditions common to every result of this run.
    fn conditions(
        &self,
        operation: &str,
        includes: &str,
        excludes: &str,
    ) -> BTreeMap<String, String> {
        let mut c = self.config.extra_conditions.clone();
        let mut put = |k: &str, v: String| {
            c.insert(k.to_owned(), v);
        };
        put("operation", operation.to_owned());
        put(
            "transport",
            "console_platform::ipc (named pipe on Windows, Unix domain socket elsewhere), \
             FrameCodec (prost), 4-byte length prefix"
                .to_owned(),
        );
        put(
            "topology",
            format!(
                "one process: client on the calling thread, stand-in daemon on a Tokio \
                 multi-thread runtime with {SERVER_WORKERS} workers"
            ),
        );
        put("includes", includes.to_owned());
        put("excludes", excludes.to_owned());
        put("repeats", self.config.repeats.to_string());
        put("timer", "std::time::Instant".to_owned());
        // Every latency sample here is one operation, so the step bounds what a sample can
        // resolve: a 12 us round trip is 120 steps of 100 ns. The timer's call overhead is
        // not stored: it varies from run to run and would show up as a changed condition
        // in every comparison.
        put("timer_step_ns", self.timer.step_ns.to_string());
        c
    }

    /// Builds a single-sample latency result (batch 1, gate p95).
    fn latency(
        &self,
        metric: &str,
        unit: &str,
        repeats: &[LatencyRecorder],
        conditions: BTreeMap<String, String>,
    ) -> BenchResult {
        BenchResult::from_repeats(
            metric,
            unit,
            Direction::LowerIsBetter,
            Statistic::P95,
            1,
            repeats.iter().map(LatencyRecorder::summary).collect(),
            conditions,
            self.machine,
        )
    }

    /// Fails unless the server saw exactly the traffic the client sent.
    fn check_stats(
        what: &str,
        seen: ServerStats,
        expected: ServerStats,
    ) -> Result<(), IpcBenchError> {
        if seen == expected {
            Ok(())
        } else {
            Err(IpcBenchError::Server(format!(
                "{what}: the server saw {seen:?}, the client sent {expected:?}"
            )))
        }
    }

    /// Request/reply and keypress-echo round trips (the transport's share of M-03).
    fn round_trips(&self, out: &mut Vec<BenchResult>) -> Result<(), IpcBenchError> {
        const EXCLUDES: &str = "PTY, VT parsing, block model, rendering, a second process, the \
                                hand-off from a reader thread to the UI thread, daemon work \
                                between request and reply";
        let samples = self.config.round_trips;
        let warmup = self.config.warmup_round_trips;
        let per_client = (warmup + samples * self.config.repeats) as u64;
        let budget = "M-03: daemon hop p95 <= 1 ms (spec 2.4); this is the transport's share";

        // --- ping, blocking client ----------------------------------------------------
        let server = EchoServer::start("ping", Vec::new())?;
        let repeats = {
            let watchdog = Watchdog::arm(self.deadline)?;
            let mut client = BlockingClient::connect(server.channel())?;
            watchdog.watch(&client)?;
            client.handshake()?;
            let recorded = self.record_repeats(samples, warmup, |i| client.ping(i));
            self.timed_out(&watchdog, recorded)?
        };
        let request = ping_frame(1, 1);
        let pong = reply(1, pb::server_frame::Body::Ping(pb::PingResponse { nonce: 1 }));
        let mut ping_conditions = self.conditions(
            "PingRequest -> PingResponse round trip",
            "client: encode, write, read, decode; server: wake-up through the I/O driver, \
             read, decode, encode, write",
            EXCLUDES,
        );
        ping_conditions.insert("samples".to_owned(), samples.to_string());
        ping_conditions.insert("warmup_round_trips".to_owned(), warmup.to_string());
        ping_conditions.insert("batch".to_owned(), "1 round trip per sample".to_owned());
        ping_conditions.insert("request_bytes".to_owned(), wire_len(&request).to_string());
        ping_conditions.insert("reply_bytes".to_owned(), wire_len(&pong).to_string());
        ping_conditions.insert("budget".to_owned(), budget.to_owned());
        let mut conditions = ping_conditions.clone();
        conditions.insert("client".to_owned(), "blocking (overlapped I/O on Windows)".to_owned());
        out.push(self.latency(
            "M-03.ipc.ping.blocking",
            UNIT_NS_PER_ROUND_TRIP,
            &repeats,
            conditions,
        ));

        // --- ping, Tokio client, same server --------------------------------------------
        let repeats = self.async_pings(server.channel(), samples, warmup)?;
        let mut conditions = ping_conditions;
        conditions.insert("client".to_owned(), "Tokio, current-thread runtime".to_owned());
        out.push(self.latency("M-03.ipc.ping.async", UNIT_NS_PER_ROUND_TRIP, &repeats, conditions));
        Self::check_stats(
            "ping",
            server.stop()?,
            ServerStats { connections: 2, requests: 2 * (1 + per_client), stream_frames: 0 },
        )?;

        // --- keypress echo, blocking client -----------------------------------------------
        let server = EchoServer::start("echo", Vec::new())?;
        let mut input = delta::input_frame();
        let repeats = {
            let watchdog = Watchdog::arm(self.deadline)?;
            let mut client = BlockingClient::connect(server.channel())?;
            watchdog.watch(&client)?;
            client.handshake()?;
            let recorded = self.record_repeats(samples, warmup, |_| client.keypress(&mut input));
            self.timed_out(&watchdog, recorded)?
        };
        let mut conditions = self.conditions(
            "SessionInputRequest (1 byte of input) -> one-row DocumentDelta stream frame",
            "client: encode, write, read, decode of the delta; server: wake-up through the \
             I/O driver, read, decode, encode of the delta, write",
            EXCLUDES,
        );
        conditions.insert("samples".to_owned(), samples.to_string());
        conditions.insert("warmup_round_trips".to_owned(), warmup.to_string());
        conditions.insert("batch".to_owned(), "1 round trip per sample".to_owned());
        conditions.insert("request_bytes".to_owned(), wire_len(&input).to_string());
        conditions.insert(
            "reply_bytes".to_owned(),
            wire_len(&delta::delta_frame(1, DATASET_SEED)).to_string(),
        );
        conditions.insert(
            "dataset".to_owned(),
            format!("{DATASET} seed {DATASET_SEED:#x}: one RowsDelta op with 1 row"),
        );
        conditions.insert("client".to_owned(), "blocking (overlapped I/O on Windows)".to_owned());
        conditions.insert("budget".to_owned(), budget.to_owned());
        out.push(self.latency(
            "M-03.ipc.echo.blocking",
            UNIT_NS_PER_ROUND_TRIP,
            &repeats,
            conditions,
        ));
        Self::check_stats(
            "echo",
            server.stop()?,
            ServerStats { connections: 1, requests: 1 + per_client, stream_frames: 0 },
        )
    }

    /// The ping measurement with the Tokio client. The time box is enforced by a timeout
    /// around the whole measurement.
    fn async_pings(
        &self,
        channel: &Channel,
        samples: usize,
        warmup: usize,
    ) -> Result<Vec<LatencyRecorder>, IpcBenchError> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let measurement = async {
            let mut client = AsyncClient::connect(channel).await?;
            client.handshake().await?;
            let mut nonce = 0u64;
            for _ in 0..warmup {
                client.ping(nonce).await?;
                nonce += 1;
            }
            let mut repeats = Vec::with_capacity(self.config.repeats);
            for _ in 0..self.config.repeats {
                let mut recorder = LatencyRecorder::with_capacity(samples);
                for _ in 0..samples {
                    recorder.record(client.ping(nonce).await?);
                    nonce += 1;
                }
                if recorder.dropped() > 0 {
                    return Err(IpcBenchError::DroppedSamples(recorder.dropped()));
                }
                repeats.push(recorder);
            }
            Ok(repeats)
        };
        self.block_on_until_deadline(&runtime, measurement)
    }

    /// Runs `future` on `runtime`, failing with the time-box error at the deadline.
    fn block_on_until_deadline<T>(
        &self,
        runtime: &tokio::runtime::Runtime,
        future: impl Future<Output = Result<T, IpcBenchError>>,
    ) -> Result<T, IpcBenchError> {
        let deadline = tokio::time::Instant::from_std(self.deadline);
        runtime
            .block_on(async { tokio::time::timeout_at(deadline, future).await })
            .unwrap_or(Err(IpcBenchError::TimeBoxExceeded(self.config.time_box)))
    }

    /// Connect + handshake on a fresh connection each time (the IPC part of M-05).
    fn connects(&self, out: &mut Vec<BenchResult>) -> Result<(), IpcBenchError> {
        let samples = self.config.connections;
        let warmup = self.config.warmup_connections;
        let server = EchoServer::start("connect", Vec::new())?;
        let repeats = {
            let watchdog = Watchdog::arm(self.deadline)?;
            let recorded = self.record_repeats(samples, warmup, |_| {
                let (client, elapsed) =
                    connect_and_greet(server.channel(), |client| watchdog.watch(client))?;
                // Closing the connection is not part of the sample.
                drop(client);
                Ok(elapsed)
            });
            self.timed_out(&watchdog, recorded)?
        };
        let mut conditions = self.conditions(
            "connect + Hello -> HelloAck on a new connection",
            "client: open the endpoint, verify the server's identity, clone the handle for \
             the writer, encode + write Hello, read + decode HelloAck, check the negotiated \
             version; server: accept, verify the client's identity, create the next pipe \
             instance, spawn the connection task, negotiate, reply",
            "PTY, VT parsing, rendering; starting a daemon, subscribing, the first snapshot or \
             delta (M-05 ends at the first usable frame), rebuilding client state, closing the \
             connection, a second process",
        );
        conditions.insert("samples".to_owned(), samples.to_string());
        conditions.insert("warmup_connections".to_owned(), warmup.to_string());
        conditions.insert("batch".to_owned(), "1 connection per sample".to_owned());
        conditions.insert("client".to_owned(), "blocking (overlapped I/O on Windows)".to_owned());
        conditions.insert(
            "budget".to_owned(),
            "M-05: reconnect p95 < 300 ms (spec 2.4); this is connect + handshake only".to_owned(),
        );
        out.push(self.latency(
            "M-05.ipc.connect.blocking",
            UNIT_NS_PER_CONNECT,
            &repeats,
            conditions,
        ));
        let total = (warmup + samples * self.config.repeats) as u64;
        Self::check_stats(
            "connect",
            server.stop()?,
            ServerStats { connections: total, requests: total, stream_frames: 0 },
        )
    }

    /// A stream of `DocumentDelta` frames, server → client, for every planned frame size.
    fn streams(&self, out: &mut Vec<BenchResult>) -> Result<(), IpcBenchError> {
        for plan in &self.config.streams {
            let frame = delta::sized_frame(plan.max_payload, DATASET_SEED);
            let frame_bytes = wire_len(&frame);
            // One short untimed stream first, then the measured document.
            let warmup_frames = plan.window.max(plan.frames / 16);
            let specs = vec![
                StreamSpec {
                    document_id: b"warm-up".to_vec(),
                    frame: frame.clone(),
                    frames: warmup_frames,
                },
                StreamSpec { document_id: b"measured".to_vec(), frame, frames: plan.frames },
            ];
            let per_client = warmup_frames + plan.frames * self.config.repeats as u64;
            let server = EchoServer::start(plan.name, specs)?;

            let repeats = {
                let watchdog = Watchdog::arm(self.deadline)?;
                let mut client = BlockingClient::connect(server.channel())?;
                watchdog.watch(&client)?;
                let recorded = self.blocking_stream(&mut client, plan, warmup_frames);
                self.timed_out(&watchdog, recorded)?
            };
            self.stream_results(
                plan,
                "",
                "blocking (overlapped I/O on Windows)",
                frame_bytes,
                &repeats,
                out,
            )?;
            let mut expected = ServerStats {
                connections: 1,
                requests: 2 + self.config.repeats as u64,
                stream_frames: per_client,
            };

            if plan.async_client {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
                let measurement = async {
                    let mut client = AsyncClient::connect(server.channel()).await?;
                    client.handshake().await?;
                    let mut discard = LatencyRecorder::with_capacity(warmup_frames as usize);
                    client.stream(b"warm-up", warmup_frames, &mut discard).await?;
                    let mut repeats = Vec::with_capacity(self.config.repeats);
                    for _ in 0..self.config.repeats {
                        let mut recorder = LatencyRecorder::with_capacity(plan.frames as usize);
                        client.stream(b"measured", plan.frames, &mut recorder).await?;
                        repeats.push(recorder);
                    }
                    Ok(repeats)
                };
                let repeats = self.block_on_until_deadline(&runtime, measurement)?;
                self.stream_results(
                    plan,
                    ".async",
                    "Tokio, current-thread runtime",
                    frame_bytes,
                    &repeats,
                    out,
                )?;
                expected = ServerStats {
                    connections: 2,
                    requests: expected.requests * 2,
                    stream_frames: per_client * 2,
                };
            }
            Self::check_stats(plan.name, server.stop()?, expected)?;
            self.check_time_box()?;
        }
        Ok(())
    }

    fn blocking_stream(
        &self,
        client: &mut BlockingClient,
        plan: &StreamPlan,
        warmup_frames: u64,
    ) -> Result<Vec<LatencyRecorder>, IpcBenchError> {
        client.handshake()?;
        let mut discard = LatencyRecorder::with_capacity(warmup_frames as usize);
        client.stream(b"warm-up", warmup_frames, &mut discard)?;
        let mut repeats = Vec::with_capacity(self.config.repeats);
        for _ in 0..self.config.repeats {
            let mut recorder = LatencyRecorder::with_capacity(plan.frames as usize);
            client.stream(b"measured", plan.frames, &mut recorder)?;
            self.check_time_box()?;
            repeats.push(recorder);
        }
        Ok(repeats)
    }

    /// The two results of one stream measurement: arrival interval per frame, and
    /// throughput per window of `plan.window` frames.
    fn stream_results(
        &self,
        plan: &StreamPlan,
        suffix: &str,
        client: &str,
        frame_bytes: usize,
        repeats: &[LatencyRecorder],
        out: &mut Vec<BenchResult>,
    ) -> Result<(), IpcBenchError> {
        for recorder in repeats {
            if recorder.dropped() > 0 || recorder.len() as u64 != plan.frames {
                return Err(IpcBenchError::DroppedSamples(
                    recorder.dropped().max(plan.frames.saturating_sub(recorder.len() as u64)),
                ));
            }
        }
        let mut conditions = self.conditions(
            "DocumentSubscribeRequest -> a stream of DocumentDelta frames, server to client",
            "server: encode + write of every frame; client: read + decode + drop of every \
             frame, and the order check; the first interval also holds the request",
            "PTY, VT parsing, producing the deltas (one prepared frame is renumbered and \
             re-encoded), applying them, rendering, a second process",
        );
        conditions.insert("frames".to_owned(), plan.frames.to_string());
        conditions.insert("frame_bytes".to_owned(), frame_bytes.to_string());
        conditions.insert("max_payload_bytes".to_owned(), plan.max_payload.to_string());
        conditions.insert(
            "dataset".to_owned(),
            format!(
                "{DATASET} seed {DATASET_SEED:#x}: one DocumentDelta frame of {}-row RowsDelta \
                 ops, the largest payload of whole rows not above {} B, sent {} times",
                delta::BATCH_DELTA_ROWS,
                plan.max_payload,
                plan.frames
            ),
        );
        conditions.insert("client".to_owned(), client.to_owned());

        let metric = format!("ipc.stream.{}{suffix}.frame", plan.name);
        let mut frame_conditions = conditions.clone();
        frame_conditions.insert("samples".to_owned(), plan.frames.to_string());
        frame_conditions.insert(
            "batch".to_owned(),
            "1 frame per sample: the interval between two decoded frames".to_owned(),
        );
        frame_conditions.insert(
            "budget".to_owned(),
            "M-03: daemon hop p95 <= 1 ms (spec 2.4), defined on daemon-side timestamps; \
             the interval between two decoded frames at the client in a saturated stream is \
             a yardstick for it, not a measurement of it"
                .to_owned(),
        );
        out.push(self.latency(&metric, UNIT_NS_PER_FRAME, repeats, frame_conditions));

        let metric = format!("ipc.stream.{}{suffix}.throughput", plan.name);
        let window_bytes = frame_bytes as f64 * plan.window as f64;
        let mut summaries = Vec::with_capacity(repeats.len());
        for recorder in repeats {
            let mut rates = Vec::with_capacity((plan.frames / plan.window) as usize);
            for window in recorder.samples().chunks_exact(plan.window as usize) {
                let ns: u64 = window.iter().sum();
                if ns == 0 {
                    return Err(IpcBenchError::TimerTooCoarse(metric));
                }
                // bytes / ns = GB/s; times 1000 = MB/s.
                rates.push(window_bytes / ns as f64 * 1e3);
            }
            summaries.push(Summary::from_values(&rates));
        }
        conditions.insert("samples".to_owned(), (plan.frames / plan.window).to_string());
        conditions.insert(
            "batch".to_owned(),
            format!(
                "{} frame(s) per sample, fixed in code; MB = 10^6 bytes of frames",
                plan.window
            ),
        );
        out.push(BenchResult::from_repeats(
            metric,
            UNIT_MB_PER_S,
            Direction::HigherIsBetter,
            Statistic::P50,
            plan.window,
            summaries,
            conditions,
            self.machine,
        ));
        Ok(())
    }
}

/// Runs every IPC measurement and returns one [`BenchResult`] per metric:
///
/// * `M-03.ipc.ping.blocking`, `M-03.ipc.ping.async` — small request/reply round trip;
/// * `M-03.ipc.echo.blocking` — the keypress-echo shape;
/// * `M-05.ipc.connect.blocking` — connect + handshake on a new connection;
/// * `ipc.stream.<size>.frame` and `ipc.stream.<size>.throughput` for every
///   [`StreamPlan`], plus `ipc.stream.<size>.async.*` where the plan asks for the Tokio
///   client.
///
/// Latency metrics gate on p95 of single samples; throughput metrics on p50, higher is
/// better. Every server uses a channel of its own and is stopped, with its endpoint proven
/// gone, before the next measurement starts. `machine` is attached to every result (spec
/// §2.4).
pub fn run_suite(
    config: &IpcSuiteConfig,
    machine: &MachineInfo,
) -> Result<Vec<BenchResult>, IpcBenchError> {
    let run = Run {
        config,
        machine,
        timer: TimerFacts::measure(),
        deadline: Instant::now() + config.time_box,
    };
    let mut results = Vec::new();
    run.check_time_box()?;
    run.round_trips(&mut results)?;
    run.connects(&mut results)?;
    run.streams(&mut results)?;
    Ok(results)
}

/// The budget a latency metric of this module is reported against: `(name, nanoseconds)`.
/// `None` for throughput metrics.
#[must_use]
pub fn budget_of(metric: &str) -> Option<(&'static str, f64)> {
    if metric.ends_with(".throughput") {
        None
    } else if metric.starts_with("M-05.") {
        Some(("M-05 (reconnect p95 < 300 ms)", M05_BUDGET_NS))
    } else {
        Some(("M-03 (daemon hop p95 <= 1 ms)", M03_BUDGET_NS))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::testing::machine;

    /// Runs `body` on its own thread and fails the test when it does not finish in time, so
    /// a hung pipe cannot hang the test run (WP M0-12 required test 3).
    fn within<T: Send + 'static>(limit: Duration, body: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, finished) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = done.send(body());
        });
        match finished.recv_timeout(limit) {
            Ok(value) => {
                worker.join().unwrap();
                value
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => match worker.join() {
                Err(panic) => std::panic::resume_unwind(panic),
                Ok(()) => panic!("the test body ended without a result"),
            },
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("not finished within {limit:?}"),
        }
    }

    const LIMIT: Duration = Duration::from_secs(60);

    /// WP M0-12 required test 3: a few hundred round trips through the real endpoint, with
    /// ordering and counts asserted on both sides, and the endpoint closed afterwards.
    #[test]
    fn smoke_round_trips_arrive_in_order_and_are_counted_on_both_sides() {
        within(LIMIT, || {
            let frame = delta::sized_frame(16 * 1024, DATASET_SEED);
            let stream = StreamSpec { document_id: b"doc".to_vec(), frame, frames: 40 };
            let server = EchoServer::start("smoke", vec![stream]).unwrap();
            let channel = server.channel().clone();
            assert!(channel.as_str().starts_with("b-smoke-"), "{channel}");

            let mut client = BlockingClient::connect(&channel).unwrap();
            assert_eq!(client.handshake().unwrap(), console_protocol::version::CURRENT);

            // 300 pings: every reply carries the nonce and the request ID of its request,
            // which `ping` checks; a reply out of order would fail the call.
            let mut recorder = LatencyRecorder::with_capacity(300);
            for nonce in 0..300 {
                recorder.record(client.ping(nonce).unwrap());
            }
            assert_eq!((recorder.len(), recorder.dropped()), (300, 0));
            assert!(recorder.summary().min > 0.0);

            // 200 keypress echoes: one delta per keypress, numbered without a gap.
            let mut input = delta::input_frame();
            for _ in 0..200 {
                assert!(client.keypress(&mut input).unwrap() > Duration::ZERO);
            }
            assert_eq!(client.echo_seq, STREAM_SEQ_BASE + 200);

            // A stream: exactly 40 frames, in order, one sample each.
            let mut arrivals = LatencyRecorder::with_capacity(40);
            client.stream(b"doc", 40, &mut arrivals).unwrap();
            assert_eq!((arrivals.len(), arrivals.dropped()), (40, 0));

            // Requests and replies still pair up after the stream.
            client.ping(7).unwrap();
            assert_eq!(client.next_request_id, 1 + 1 + 300 + 200 + 1 + 1);

            assert_eq!(
                server.stats(),
                ServerStats { connections: 1, requests: 1 + 300 + 200 + 1 + 1, stream_frames: 40 }
            );
            drop(client);
            let stats = server.stop().unwrap();
            assert_eq!(stats.requests, 503);
            // `stop` has already proven it; the endpoint is gone for a new client too.
            assert!(matches!(blocking::connect(&channel), Err(IpcError::NotRunning)));
        });
    }

    #[test]
    fn the_tokio_client_round_trips_and_receives_a_stream_in_order() {
        within(LIMIT, || {
            let frame = delta::sized_frame(64 * 1024, DATASET_SEED);
            let stream = StreamSpec { document_id: b"doc".to_vec(), frame, frames: 24 };
            let server = EchoServer::start("tokio", vec![stream]).unwrap();
            let channel = server.channel().clone();
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let mut client = AsyncClient::connect(&channel).await.unwrap();
                client.handshake().await.unwrap();
                for nonce in 0..200 {
                    client.ping(nonce).await.unwrap();
                }
                let mut arrivals = LatencyRecorder::with_capacity(24);
                client.stream(b"doc", 24, &mut arrivals).await.unwrap();
                assert_eq!(arrivals.len(), 24);
                client.ping(9).await.unwrap();
            });
            drop(runtime);
            assert_eq!(
                server.stop().unwrap(),
                ServerStats { connections: 1, requests: 1 + 200 + 1 + 1, stream_frames: 24 }
            );
        });
    }

    #[test]
    fn every_connection_must_start_with_hello() {
        within(LIMIT, || {
            let server = EchoServer::start("hello", Vec::new()).unwrap();
            let mut client = BlockingClient::connect(server.channel()).unwrap();
            // A ping before the handshake is answered with an error, then the connection
            // is closed (spec §6.5 "Handshake").
            let err = client.ping(1).unwrap_err();
            assert!(
                matches!(&err, IpcBenchError::Remote(e) if e.code == pb::ErrorCode::InvalidRequest),
                "{err}"
            );
            // Closed: seen by the write when the server's end is already gone, by the read
            // otherwise.
            let closed = client.ping(2).unwrap_err();
            assert!(
                matches!(
                    closed,
                    IpcBenchError::ServerClosed | IpcBenchError::Ipc(IpcError::Closed)
                ),
                "{closed}"
            );
            drop(client);

            // A second Hello, an unknown document, and an unsupported request.
            let mut client = BlockingClient::connect(server.channel()).unwrap();
            client.handshake().unwrap();
            let mut none = LatencyRecorder::with_capacity(1);
            let err = client.stream(b"missing", 1, &mut none).unwrap_err();
            assert!(
                matches!(&err, IpcBenchError::Remote(e) if e.code == pb::ErrorCode::NotFound),
                "{err}"
            );
            // The connection survives a NotFound.
            client.ping(3).unwrap();
            let err = client.handshake().unwrap_err();
            assert!(
                matches!(&err, IpcBenchError::Remote(e) if e.code == pb::ErrorCode::Unsupported),
                "{err}"
            );
            drop(client);

            let stats = server.stop().unwrap();
            assert_eq!(stats.connections, 2);
            assert_eq!(stats.stream_frames, 0);
        });
    }

    #[test]
    fn connect_and_handshake_work_on_many_fresh_connections() {
        within(LIMIT, || {
            let server = EchoServer::start("many", Vec::new()).unwrap();
            for _ in 0..25 {
                let (mut client, elapsed) =
                    connect_and_greet(server.channel(), |_| Ok(())).unwrap();
                assert!(elapsed > Duration::ZERO);
                client.ping(1).unwrap();
            }
            assert_eq!(
                server.stop().unwrap(),
                ServerStats { connections: 25, requests: 50, stream_frames: 0 }
            );
        });
    }

    #[test]
    fn every_server_gets_a_channel_of_its_own_and_dropping_one_releases_it() {
        within(LIMIT, || {
            let first = EchoServer::start("own", Vec::new()).unwrap();
            let second = EchoServer::start("own", Vec::new()).unwrap();
            assert_ne!(first.channel(), second.channel());
            let channel = first.channel().clone();
            BlockingClient::connect(&channel).unwrap().handshake().unwrap();
            // Dropped without `stop`: the thread is joined and the endpoint disappears.
            drop(first);
            let deadline = Instant::now() + RELEASE_TIMEOUT;
            while !matches!(blocking::connect(&channel), Err(IpcError::NotRunning)) {
                assert!(Instant::now() < deadline, "the endpoint of a dropped server lives on");
                std::thread::sleep(Duration::from_millis(10));
            }
            // The other server is unaffected.
            BlockingClient::connect(second.channel()).unwrap().handshake().unwrap();
            second.stop().unwrap();
        });
    }

    #[test]
    fn the_watchdog_ends_a_blocked_read_at_the_deadline() {
        within(LIMIT, || {
            let server = EchoServer::start("watch", Vec::new()).unwrap();
            let mut client = BlockingClient::connect(server.channel()).unwrap();
            client.handshake().unwrap();
            let watchdog = Watchdog::arm(Instant::now() + Duration::from_millis(200)).unwrap();
            watchdog.watch(&client).unwrap();
            // Nothing is on its way: without the watchdog this read would block forever.
            let started = Instant::now();
            let end = client.read();
            assert!(matches!(end, Err(IpcBenchError::ServerClosed)), "{end:?}");
            assert!(watchdog.fired());
            assert!(started.elapsed() >= Duration::from_millis(150), "{:?}", started.elapsed());
            // A connection registered after the deadline is cut off at once.
            let mut late = BlockingClient::connect(server.channel()).unwrap();
            watchdog.watch(&late).unwrap();
            assert!(late.handshake().is_err());
            drop((client, late, watchdog));
            server.stop().unwrap();

            // A watchdog that is dropped in time does nothing.
            let quiet = Watchdog::arm(Instant::now() + Duration::from_secs(3600)).unwrap();
            assert!(!quiet.fired());
        });
    }

    #[test]
    fn smoke_suite_produces_every_metric_with_complete_results() {
        let results = within(Duration::from_secs(110), || {
            let mut config = IpcSuiteConfig::smoke();
            config.extra_conditions.insert("load".into(), "unit test".into());
            (run_suite(&config, &machine()).unwrap(), config)
        });
        let (results, config) = results;
        let names: Vec<&str> = results.iter().map(|r| r.metric.as_str()).collect();
        assert_eq!(
            names,
            [
                "M-03.ipc.ping.blocking",
                "M-03.ipc.ping.async",
                "M-03.ipc.echo.blocking",
                "M-05.ipc.connect.blocking",
                "ipc.stream.16kib.frame",
                "ipc.stream.16kib.throughput",
                "ipc.stream.64kib.frame",
                "ipc.stream.64kib.throughput",
                "ipc.stream.64kib.async.frame",
                "ipc.stream.64kib.async.throughput",
                "ipc.stream.256kib.frame",
                "ipc.stream.256kib.throughput",
                "ipc.stream.1mib.frame",
                "ipc.stream.1mib.throughput",
            ]
        );
        for r in &results {
            assert_eq!(r.repeats.len(), config.repeats, "{}", r.metric);
            assert!(r.repeats.contains(&r.summary), "{}", r.metric);
            assert_eq!(r.machine_conditions, None, "{}", r.metric);
            assert_eq!(r.machine, machine());
            for s in &r.repeats {
                assert!(s.min > 0.0 && s.min <= s.p50 && s.p50 <= s.p95, "{}: {s:?}", r.metric);
                assert!(s.p95 <= s.p99 && s.p99 <= s.max && s.max.is_finite(), "{}", r.metric);
            }
            for key in [
                "operation",
                "transport",
                "topology",
                "includes",
                "excludes",
                "batch",
                "samples",
                "client",
                "selection",
                "timer_step_ns",
                "load",
            ] {
                assert!(r.conditions.contains_key(key), "{} lacks condition {key}", r.metric);
            }
            assert!(r.conditions["excludes"].contains("PTY"), "{}", r.metric);
            assert_eq!(r.conditions["samples"], r.summary.count.to_string(), "{}", r.metric);

            if r.metric.ends_with(".throughput") {
                assert_eq!(
                    (r.unit.as_str(), r.direction, r.gate),
                    (UNIT_MB_PER_S, Direction::HigherIsBetter, Statistic::P50)
                );
                assert_eq!(budget_of(&r.metric), None);
                assert_eq!(r.summary.count, 8, "{}", r.metric);
            } else {
                assert_eq!(
                    (r.direction, r.gate, r.batch),
                    (Direction::LowerIsBetter, Statistic::P95, 1)
                );
                assert!(r.conditions.contains_key("budget"), "{}", r.metric);
                let (_, budget) = budget_of(&r.metric).unwrap();
                let expected = if r.metric.starts_with("M-05.") { 3e8 } else { 1e6 };
                assert_eq!(budget, expected, "{}", r.metric);
            }
        }
        let by_name = |name: &str| results.iter().find(|r| r.metric == name).unwrap();
        assert_eq!(by_name("M-03.ipc.ping.blocking").summary.count, 300);
        assert_eq!(by_name("M-03.ipc.echo.blocking").summary.count, 300);
        assert_eq!(by_name("M-05.ipc.connect.blocking").summary.count, 20);
        assert_eq!(by_name("M-03.ipc.echo.blocking").conditions["request_bytes"], "31");
        // Throughput batches are the fixed windows: one mebibyte of frames per sample.
        for plan in STREAM_PLANS {
            let throughput = by_name(&format!("ipc.stream.{}.throughput", plan.name));
            assert_eq!(throughput.batch, plan.window);
            let frame_bytes: u64 = throughput.conditions["frame_bytes"].parse().unwrap();
            assert!(frame_bytes <= plan.max_payload as u64 + 4);
            let window_bytes = frame_bytes * plan.window;
            assert!((1_030_000..=1_048_576 + 4 * 64).contains(&window_bytes), "{window_bytes}");
            let frames = by_name(&format!("ipc.stream.{}.frame", plan.name));
            assert_eq!(frames.summary.count, plan.window * 8);
        }
    }

    /// WP M0-12 required test 2 for this suite: the batch of every metric is a constant.
    #[test]
    fn the_full_configuration_is_the_one_the_brief_requires_with_fixed_batches() {
        let full = IpcSuiteConfig::full();
        assert_eq!(full.round_trips, 100_000);
        assert_eq!(full.connections, 1_000);
        assert_eq!(full.repeats, 3);
        assert_eq!(full.time_box, Duration::from_secs(300));
        assert_eq!(full.streams, STREAM_PLANS);
        assert_eq!(M05_BUDGET_NS, 3e8);
        let sixty_four = STREAM_PLANS.iter().find(|p| p.name == "64kib").unwrap();
        assert_eq!(sixty_four.max_payload, console_protocol::STREAM_FRAME_TARGET_LEN);
        for plan in STREAM_PLANS {
            // Whole windows only, of one mebibyte each, 256 MiB per repeat.
            assert_eq!(plan.frames % plan.window, 0, "{}", plan.name);
            assert_eq!(plan.window as usize * plan.max_payload, MIB, "{}", plan.name);
            assert_eq!(plan.frames as usize * plan.max_payload, 256 * MIB, "{}", plan.name);
        }
        // The smoke configuration changes sample counts only, never a batch.
        for (smoke, full) in IpcSuiteConfig::smoke().streams.iter().zip(STREAM_PLANS) {
            assert_eq!((smoke.name, smoke.window), (full.name, full.window));
        }
    }

    #[test]
    fn an_exhausted_time_box_fails_the_run_instead_of_truncating_it() {
        within(LIMIT, || {
            let mut config = IpcSuiteConfig::smoke();
            config.time_box = Duration::ZERO;
            let err = run_suite(&config, &machine()).unwrap_err();
            assert!(matches!(err, IpcBenchError::TimeBoxExceeded(_)), "{err}");
        });
    }

    #[test]
    fn channel_names_are_unique_and_valid() {
        let a = unique_channel("x").unwrap();
        let b = unique_channel("x").unwrap();
        assert_ne!(a, b);
        assert!(a.as_str().contains(&std::process::id().to_string()));
        // The longest tag the suite uses still fits the 32-character limit.
        unique_channel("connect").unwrap();
        assert!(unique_channel("Not Valid").is_err());
    }
}
