//! The local IPC endpoint under measurement (spec §6.5 "Transport", §7.1; the transport's
//! share of M-04, and the connect part of M-07).
//!
//! One process plays both sides: a stand-in daemon (a Tokio listener on a channel of its own,
//! on its own threads) and a client on the calling thread, exchanging real frames through the
//! product transport (`console_platform::ipc`: a named pipe on Windows, a Unix domain socket
//! elsewhere) with the product's `FrameCodec`:
//!
//! * `M-04.ipc.ping.blocking` and `M-04.ipc.ping.async`: one `PingRequest` → `PingResponse`
//!   round trip, with the blocking client the GUI and the CLI build and with a Tokio client;
//! * `M-07.ipc.connect`: connect plus `Hello` → `HelloAck` on a new connection (the
//!   transport's part of "IPC connect → first complete frame").
//!
//! Included: encoding and decoding, the system calls of both sides, the peer's wake-up, and for
//! connect the identity checks of both sides. Not included: a PTY, VT parsing, rendering, a
//! second process, the hand-off to the UI thread, and whatever a real daemon does between
//! reading a request and writing the reply.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use console_platform::ipc::{self, Connection, Listener, blocking};
use console_protocol::handshake;
use console_protocol::version::{CLIENT_SUPPORTED, DAEMON_SUPPORTED};
use console_protocol::{Channel, FrameCodec, RemoteError, capability, pb};
use tokio::sync::oneshot;

use crate::latency::{LatencyRecorder, Summary};
use crate::result::{BenchResult, Direction, Statistic};
use crate::suite::{Ctx, Group, slowdown, spin};

/// Worker threads of the stand-in daemon's runtime.
const SERVER_WORKERS: usize = 2;
/// Round trips per repeat, untimed warm-up round trips, connections per repeat, untimed
/// warm-up connections, and repeats: fixed, never calibrated.
const ROUND_TRIPS: usize = 20_000;
const WARMUP_ROUND_TRIPS: usize = 2_000;
const CONNECTIONS: usize = 300;
const WARMUP_CONNECTIONS: usize = 30;
const REPEATS: usize = 3;
const START_TIMEOUT: Duration = Duration::from_secs(20);

/// The endpoint benchmark of `cargo xtask bench`.
pub const GROUP: Group = Group { name: "endpoint", metrics, run };

fn metrics() -> Vec<&'static str> {
    vec!["M-04.ipc.ping.blocking", "M-04.ipc.ping.async", "M-07.ipc.connect"]
}

/// A channel name no other benchmark, test, or process uses.
fn unique_channel(tag: &str) -> Result<Channel, String> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Channel::new(format!("b-{tag}-{}-{n}", std::process::id())).map_err(|e| e.to_string())
}

/// The stand-in daemon: answers `Hello` (version negotiation) and `PingRequest`.
struct Server {
    channel: Channel,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn start(tag: &str) -> Result<Server, String> {
        let channel = unique_channel(tag)?;
        let (stop_tx, stop_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let served = channel.clone();
        let thread = std::thread::Builder::new()
            .name("bench-ipc-server".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(SERVER_WORKERS)
                    .thread_name("bench-ipc-worker")
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => runtime.block_on(serve(served, stop_rx, ready_tx)),
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let mut server = Server { channel, stop: Some(stop_tx), thread: Some(thread) };
        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(server),
            Ok(Err(e)) => Err(e),
            Err(_) => {
                // Not joined: a thread that never reported may never return either.
                drop(server.stop.take());
                drop(server.thread.take());
                Err("the listener did not start in time".to_owned())
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn serve(
    channel: Channel,
    mut stop: oneshot::Receiver<()>,
    ready: mpsc::Sender<Result<(), String>>,
) {
    let mut listener = match Listener::bind(&channel) {
        Ok(listener) => listener,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => match accepted {
                Ok(connection) => { connections.spawn(serve_connection(connection, channel.clone())); }
                Err(_) => break,
            },
            Some(_) = connections.join_next() => {}
        }
    }
    drop(listener);
    // Connections whose client is gone end by themselves; the rest is aborted.
    connections.shutdown().await;
}

/// Serves one connection until the client closes it (spec §6.5 "Handshake": no request is
/// valid before `Hello`).
async fn serve_connection(connection: Connection, channel: Channel) {
    use pb::client_frame::Body;
    let (read_half, write_half) = tokio::io::split(connection);
    let mut reader = ipc::FrameReader::new(read_half, FrameCodec::new());
    let mut writer = ipc::FrameWriter::new(write_half, FrameCodec::new());
    let mut greeted = false;
    while let Ok(Some(frame)) = reader.read::<pb::ClientFrame>().await {
        let request_id = frame.request_id;
        let answer = match frame.body {
            Some(Body::Hello(hello)) if !greeted => {
                match handshake::accept_hello(&hello, DAEMON_SUPPORTED) {
                    Ok(accepted) => {
                        greeted = true;
                        let ack = handshake::hello_ack(
                            &accepted,
                            env!("CARGO_PKG_VERSION"),
                            &[capability::SESSIONS],
                            &channel,
                            std::process::id(),
                        );
                        reply(request_id, pb::server_frame::Body::HelloAck(ack))
                    }
                    Err(refused) => {
                        let _ = writer.write(&error_reply(request_id, refused.into())).await;
                        return;
                    }
                }
            }
            Some(Body::Ping(ping)) if greeted => reply(
                request_id,
                pb::server_frame::Body::Ping(pb::PingResponse { nonce: ping.nonce }),
            ),
            _ => {
                let error = RemoteError::unsupported("not served by the benchmark server");
                let _ = writer.write(&error_reply(request_id, error)).await;
                return;
            }
        };
        if writer.write(&answer).await.is_err() {
            return;
        }
    }
}

fn reply(request_id: u64, body: pb::server_frame::Body) -> pb::ServerFrame {
    pb::ServerFrame { request_id, body: Some(body) }
}

fn error_reply(request_id: u64, error: RemoteError) -> pb::ServerFrame {
    reply(request_id, pb::server_frame::Body::Error(error.into()))
}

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

/// The reply, which must be the answer to `request_id`.
fn received(
    frame: Option<pb::ServerFrame>,
    request_id: u64,
) -> Result<pb::server_frame::Body, String> {
    match frame {
        Some(pb::ServerFrame { body: Some(pb::server_frame::Body::Error(error)), .. }) => {
            Err(format!("the server answered with an error: {}", RemoteError::from(error)))
        }
        Some(pb::ServerFrame { request_id: id, body: Some(body) }) if id == request_id => Ok(body),
        Some(other) => Err(format!("unexpected frame for request {}", other.request_id)),
        None => Err("the connection ended before the reply arrived".to_owned()),
    }
}

fn expect_pong(body: pb::server_frame::Body, nonce: u64) -> Result<(), String> {
    match body {
        pb::server_frame::Body::Ping(pong) if pong.nonce == nonce => Ok(()),
        _ => Err("a reply that is not the PingResponse".to_owned()),
    }
}

fn expect_ack(body: pb::server_frame::Body) -> Result<(), String> {
    match body {
        pb::server_frame::Body::HelloAck(ack) => {
            handshake::check_ack(&ack, CLIENT_SUPPORTED).map(|_| ()).map_err(|e| e.to_string())
        }
        _ => Err("a reply that is not the HelloAck".to_owned()),
    }
}

fn io_err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// A blocking client as the GUI and the CLI build it: one connection, cloned once so that
/// reading and writing use separate handles.
struct BlockingClient {
    reader: blocking::FrameReader<blocking::Stream>,
    writer: blocking::FrameWriter<blocking::Stream>,
    next_request_id: u64,
}

impl BlockingClient {
    fn connect(channel: &Channel) -> Result<BlockingClient, String> {
        let stream = blocking::connect(channel).map_err(io_err)?;
        let write_half = stream.try_clone().map_err(io_err)?;
        Ok(BlockingClient {
            reader: blocking::FrameReader::new(stream, FrameCodec::new()),
            writer: blocking::FrameWriter::new(write_half, FrameCodec::new()),
            next_request_id: 1,
        })
    }

    fn request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    fn handshake(&mut self) -> Result<(), String> {
        let id = self.request_id();
        self.writer.write(&hello_frame(id)).map_err(io_err)?;
        expect_ack(received(self.reader.read::<pb::ServerFrame>().map_err(io_err)?, id)?)
    }

    fn ping(&mut self, nonce: u64) -> Result<Duration, String> {
        let request = ping_frame(self.request_id(), nonce);
        let start = Instant::now();
        self.writer.write(&request).map_err(io_err)?;
        let reply = self.reader.read::<pb::ServerFrame>().map_err(io_err)?;
        let elapsed = start.elapsed();
        expect_pong(received(reply, request.request_id)?, nonce)?;
        Ok(elapsed)
    }
}

/// A Tokio client: the async transport and frame helpers the daemon side uses.
struct AsyncClient {
    reader: ipc::FrameReader<tokio::io::ReadHalf<Connection>>,
    writer: ipc::FrameWriter<tokio::io::WriteHalf<Connection>>,
    next_request_id: u64,
}

impl AsyncClient {
    async fn connect(channel: &Channel) -> Result<AsyncClient, String> {
        let (read_half, write_half) =
            tokio::io::split(ipc::connect(channel).await.map_err(io_err)?);
        Ok(AsyncClient {
            reader: ipc::FrameReader::new(read_half, FrameCodec::new()),
            writer: ipc::FrameWriter::new(write_half, FrameCodec::new()),
            next_request_id: 1,
        })
    }

    async fn ping(&mut self, nonce: u64) -> Result<Duration, String> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let request = ping_frame(request_id, nonce);
        let start = Instant::now();
        self.writer.write(&request).await.map_err(io_err)?;
        let reply = self.reader.read::<pb::ServerFrame>().await.map_err(io_err)?;
        let elapsed = start.elapsed();
        expect_pong(received(reply, request_id)?, nonce)?;
        Ok(elapsed)
    }

    async fn handshake(&mut self) -> Result<(), String> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        self.writer.write(&hello_frame(request_id)).await.map_err(io_err)?;
        let reply = self.reader.read::<pb::ServerFrame>().await.map_err(io_err)?;
        expect_ack(received(reply, request_id)?)
    }
}

/// `warmup` discarded samples, then `repeats` recorders of `samples` samples each.
fn record_repeats(
    samples: usize,
    warmup: usize,
    mut sample: impl FnMut(u64) -> Result<Duration, String>,
) -> Result<Vec<Summary>, String> {
    let mut index = 0u64;
    for _ in 0..warmup {
        sample(index)?;
        index += 1;
    }
    let mut summaries = Vec::with_capacity(REPEATS);
    for _ in 0..REPEATS {
        let mut recorder = LatencyRecorder::with_capacity(samples);
        for _ in 0..samples {
            recorder.record(sample(index)?);
            index += 1;
        }
        if recorder.dropped() > 0 {
            return Err(format!("the recorder dropped {} sample(s)", recorder.dropped()));
        }
        summaries.push(recorder.summary());
    }
    Ok(summaries)
}

fn conditions(
    operation: &str,
    client: &str,
    samples: usize,
    warmup: usize,
) -> BTreeMap<String, String> {
    let mut c = BTreeMap::new();
    let mut put = |k: &str, v: String| {
        c.insert(k.to_owned(), v);
    };
    put("operation", operation.to_owned());
    put("client", client.to_owned());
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
    put(
        "excludes",
        "PTY, VT parsing, rendering, a second process, the hand-off to the UI thread, daemon \
         work between request and reply"
            .to_owned(),
    );
    put("samples", format!("{samples} per repeat, 1 operation per sample"));
    put("warmup", warmup.to_string());
    put("repeats", REPEATS.to_string());
    put("timer", "std::time::Instant".to_owned());
    c
}

fn run(ctx: &Ctx<'_>) -> Result<Vec<BenchResult>, String> {
    let mut results = Vec::new();
    let latency = |metric: &str, unit: &str, repeats: Vec<Summary>, c| {
        ctx.result(metric, unit, Direction::LowerIsBetter, Statistic::P95, 1, repeats, c)
    };

    // Ping, blocking client.
    let server = Server::start("ping")?;
    let slow = slowdown("M-04.ipc.ping.blocking");
    let mut client = BlockingClient::connect(&server.channel)?;
    client.handshake()?;
    let repeats = record_repeats(ROUND_TRIPS, WARMUP_ROUND_TRIPS, |i| {
        let elapsed = client.ping(i)?;
        Ok(match slow {
            Some(ns) => {
                spin(ns);
                elapsed + Duration::from_nanos(ns)
            }
            None => elapsed,
        })
    })?;
    results.push(latency(
        "M-04.ipc.ping.blocking",
        "ns/roundtrip",
        repeats,
        conditions(
            "PingRequest -> PingResponse round trip",
            "blocking (overlapped I/O on Windows)",
            ROUND_TRIPS,
            WARMUP_ROUND_TRIPS,
        ),
    ));
    drop(client);

    // Ping, Tokio client, same server.
    let slow = slowdown("M-04.ipc.ping.async");
    let runtime =
        tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(io_err)?;
    let repeats = runtime.block_on(async {
        let mut client = AsyncClient::connect(&server.channel).await?;
        client.handshake().await?;
        let mut nonce = 0u64;
        for _ in 0..WARMUP_ROUND_TRIPS {
            client.ping(nonce).await?;
            nonce += 1;
        }
        let mut summaries = Vec::with_capacity(REPEATS);
        for _ in 0..REPEATS {
            let mut recorder = LatencyRecorder::with_capacity(ROUND_TRIPS);
            for _ in 0..ROUND_TRIPS {
                let mut elapsed = client.ping(nonce).await?;
                if let Some(ns) = slow {
                    spin(ns);
                    elapsed += Duration::from_nanos(ns);
                }
                recorder.record(elapsed);
                nonce += 1;
            }
            summaries.push(recorder.summary());
        }
        Ok::<_, String>(summaries)
    })?;
    results.push(latency(
        "M-04.ipc.ping.async",
        "ns/roundtrip",
        repeats,
        conditions(
            "PingRequest -> PingResponse round trip",
            "Tokio, current-thread runtime",
            ROUND_TRIPS,
            WARMUP_ROUND_TRIPS,
        ),
    ));
    drop(server);

    // Connect + handshake on a fresh connection each time.
    let server = Server::start("connect")?;
    let slow = slowdown("M-07.ipc.connect");
    let repeats = record_repeats(CONNECTIONS, WARMUP_CONNECTIONS, |_| {
        let start = Instant::now();
        let mut client = BlockingClient::connect(&server.channel)?;
        client.handshake()?;
        let mut elapsed = start.elapsed();
        if let Some(ns) = slow {
            spin(ns);
            elapsed += Duration::from_nanos(ns);
        }
        // Closing the connection is not part of the sample.
        drop(client);
        Ok(elapsed)
    })?;
    results.push(latency(
        "M-07.ipc.connect",
        "ns/connect",
        repeats,
        conditions(
            "connect + Hello -> HelloAck on a new connection",
            "blocking (overlapped I/O on Windows)",
            CONNECTIONS,
            WARMUP_CONNECTIONS,
        ),
    ));
    drop(server);
    Ok(results)
}
