//! Contract tests for the per-user local endpoint (spec §6.5, §13.2 "IPC", §14.1 "Platform
//! adapters"): the same test code runs against the named-pipe implementation on Windows and
//! the Unix-socket implementation on Linux and macOS.
//!
//! Tests that need platform internals (reading the pipe DACL back, directory modes, a
//! synthetic foreign identity) are unit tests next to the implementations in `src/ipc/`.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use console_platform::ipc::{
    self, Connection, FrameReader, FrameWriter, IpcError, Listener, blocking,
};
use console_protocol::{Channel, FrameCodec, FrameError, pb};
use tokio::io::{AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Upper bound for any single step of a test. Generous: the machine may be busy building.
const STEP: Duration = Duration::from_secs(20);

/// A channel no other test or process uses, so parallel tests never share an endpoint.
fn unique_channel(tag: &str) -> Channel {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Channel::new(format!("t-{tag}-{}-{n}", std::process::id())).expect("valid channel name")
}

fn ping(request_id: u64, nonce: u64) -> pb::ClientFrame {
    pb::ClientFrame {
        request_id,
        operation_id: Vec::new(),
        body: Some(pb::client_frame::Body::Ping(pb::PingRequest { nonce })),
    }
}

fn pong(request_id: u64, nonce: u64) -> pb::ServerFrame {
    pb::ServerFrame {
        request_id,
        body: Some(pb::server_frame::Body::Ping(pb::PingResponse { nonce })),
    }
}

/// The daemon's reply to `request`: a ping is answered with its nonce.
fn reply_to(request: &pb::ClientFrame) -> pb::ServerFrame {
    match &request.body {
        Some(pb::client_frame::Body::Ping(p)) => pong(request.request_id, p.nonce),
        other => panic!("unexpected request body {other:?}"),
    }
}

type Reader = FrameReader<ReadHalf<Connection>>;
type Writer = FrameWriter<WriteHalf<Connection>>;

fn framed(connection: Connection) -> (Reader, Writer) {
    let (r, w) = tokio::io::split(connection);
    (FrameReader::new(r, FrameCodec::new()), FrameWriter::new(w, FrameCodec::new()))
}

/// Answers every request on `connection` until the client closes it. Returns how many
/// requests were served.
async fn serve_echo(connection: Connection) -> u64 {
    let (mut reader, mut writer) = framed(connection);
    let mut served = 0;
    while let Some(request) = reader.read::<pb::ClientFrame>().await.expect("server read") {
        writer.write(&reply_to(&request)).await.expect("server write");
        served += 1;
    }
    served
}

/// Accepts connections forever and serves each on its own task.
fn spawn_echo_server(mut listener: Listener) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let connection = listener.accept().await.expect("accept");
            tokio::spawn(serve_echo(connection));
        }
    })
}

/// Runs blocking client code on a thread while the test's runtime keeps serving.
async fn on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    timeout(STEP * 3, tokio::task::spawn_blocking(f))
        .await
        .expect("blocking client timed out")
        .expect("blocking client panicked")
}

// --- 1. Round trips ----------------------------------------------------------------------

#[tokio::test]
async fn async_client_and_server_exchange_frames_both_ways() {
    let channel = unique_channel("rt-async");
    let mut listener = Listener::bind(&channel).unwrap();

    let (client, server) = tokio::join!(ipc::connect(&channel), listener.accept());
    let (client, server) = (client.unwrap(), server.unwrap());
    // Both ends live in this process and both passed the identity check (spec §13.2).
    assert_eq!(client.peer_pid(), Some(std::process::id()));
    assert_eq!(server.peer_pid(), Some(std::process::id()));

    let (mut client_rx, mut client_tx) = framed(client);
    let (mut server_rx, mut server_tx) = framed(server);

    // Client to daemon.
    client_tx.write(&ping(1, 41)).await.unwrap();
    let request = server_rx.read::<pb::ClientFrame>().await.unwrap().unwrap();
    assert_eq!(request, ping(1, 41));
    // Daemon to client.
    server_tx.write(&reply_to(&request)).await.unwrap();
    assert_eq!(client_rx.read::<pb::ServerFrame>().await.unwrap(), Some(pong(1, 41)));

    // Both directions at once, in order: 200 requests one way while 200 unsolicited stream
    // events (request_id 0) flow the other way.
    let requests = tokio::spawn(async move {
        for i in 1..=200u64 {
            client_tx.write(&ping(i, i * 2)).await.unwrap();
        }
        client_tx
    });
    let events = tokio::spawn(async move {
        for i in 1..=200u64 {
            server_tx.write(&pong(0, i)).await.unwrap();
        }
        server_tx
    });
    for i in 1..=200u64 {
        assert_eq!(server_rx.read::<pb::ClientFrame>().await.unwrap(), Some(ping(i, i * 2)));
        assert_eq!(client_rx.read::<pb::ServerFrame>().await.unwrap(), Some(pong(0, i)));
    }
    let client_tx = requests.await.unwrap();
    let server_tx = events.await.unwrap();

    // Closing the client is a clean end of stream for the daemon.
    drop((client_rx, client_tx));
    assert_eq!(timeout(STEP, server_rx.read::<pb::ClientFrame>()).await.unwrap().unwrap(), None);
    drop(server_tx);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocking_client_and_async_server_exchange_frames_both_ways() {
    let channel = unique_channel("rt-block");
    let mut listener = Listener::bind(&channel).unwrap();
    let server = tokio::spawn(async move {
        let connection = listener.accept().await.unwrap();
        assert_eq!(connection.peer_pid(), Some(std::process::id()));
        let (mut reader, mut writer) = framed(connection);
        // The daemon speaks first, then answers requests.
        writer.write(&pong(0, 7)).await.unwrap();
        let mut served = 0u64;
        while let Some(request) = reader.read::<pb::ClientFrame>().await.unwrap() {
            writer.write(&reply_to(&request)).await.unwrap();
            served += 1;
        }
        served
    });

    on_thread(move || {
        let stream = blocking::connect(&channel).unwrap();
        let mut reader = blocking::FrameReader::new(stream.try_clone().unwrap(), FrameCodec::new());
        let mut writer = blocking::FrameWriter::new(stream, FrameCodec::new());
        assert_eq!(reader.read::<pb::ServerFrame>().unwrap(), Some(pong(0, 7)));
        for i in 1..=50u64 {
            writer.write(&ping(i, i + 1000)).unwrap();
            assert_eq!(reader.read::<pb::ServerFrame>().unwrap(), Some(pong(i, i + 1000)));
        }
    })
    .await;

    assert_eq!(timeout(STEP, server).await.unwrap().unwrap(), 50);
}

/// A frame far larger than the transport's buffers (64 KiB for the pipe) crosses intact in
/// both directions, with the async and the blocking client.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_one_mebibyte_frame_crosses_the_transport_intact() {
    let channel = unique_channel("big");
    let listener = Listener::bind(&channel).unwrap();
    let server = tokio::spawn(async move {
        let mut listener = listener;
        for _ in 0..2 {
            let connection = listener.accept().await.unwrap();
            let (mut reader, mut writer) = framed(connection);
            let request = reader.read::<pb::ClientFrame>().await.unwrap().unwrap();
            // Echo the payload back inside an error message.
            let text = String::from_utf8(request.operation_id).unwrap();
            let reply = pb::ServerFrame {
                request_id: request.request_id,
                body: Some(pb::server_frame::Body::Error(pb::Error {
                    code: 0,
                    message: text,
                    ..Default::default()
                })),
            };
            writer.write(&reply).await.unwrap();
            assert_eq!(reader.read::<pb::ClientFrame>().await.unwrap(), None);
        }
    });

    let payload: Vec<u8> = (0..1024 * 1024).map(|i| b'a' + (i % 23) as u8).collect();
    let request = pb::ClientFrame { request_id: 9, operation_id: payload.clone(), body: None };
    let expected = pb::ServerFrame {
        request_id: 9,
        body: Some(pb::server_frame::Body::Error(pb::Error {
            code: 0,
            message: String::from_utf8(payload).unwrap(),
            ..Default::default()
        })),
    };

    let (mut reader, mut writer) = framed(ipc::connect(&channel).await.unwrap());
    writer.write(&request).await.unwrap();
    let reply = timeout(STEP, reader.read::<pb::ServerFrame>()).await.unwrap().unwrap();
    assert_eq!(reply.as_ref(), Some(&expected));
    drop((reader, writer));

    on_thread(move || {
        let stream = blocking::connect(&channel).unwrap();
        let mut reader = blocking::FrameReader::new(stream.try_clone().unwrap(), FrameCodec::new());
        let mut writer = blocking::FrameWriter::new(stream, FrameCodec::new());
        writer.write(&request).unwrap();
        assert_eq!(reader.read::<pb::ServerFrame>().unwrap(), Some(expected));
    })
    .await;

    timeout(STEP, server).await.unwrap().unwrap();
}

// --- 2. Squat resistance -----------------------------------------------------------------

#[tokio::test]
async fn a_second_bind_on_a_live_channel_fails_with_addr_in_use() {
    let channel = unique_channel("squat");
    let mut listener = Listener::bind(&channel).unwrap();
    for _ in 0..2 {
        assert!(matches!(Listener::bind(&channel), Err(IpcError::AddrInUse)));
    }

    // The failed attempts did not disturb the live endpoint.
    let (client, server) = tokio::join!(ipc::connect(&channel), listener.accept());
    let (mut client_rx, mut client_tx) = framed(client.unwrap());
    let served = tokio::spawn(serve_echo(server.unwrap()));
    client_tx.write(&ping(1, 5)).await.unwrap();
    assert_eq!(client_rx.read::<pb::ServerFrame>().await.unwrap(), Some(pong(1, 5)));
    drop((client_rx, client_tx));
    assert_eq!(timeout(STEP, served).await.unwrap().unwrap(), 1);

    // Still taken while the listener lives, also after it has accepted a connection.
    assert!(matches!(Listener::bind(&channel), Err(IpcError::AddrInUse)));
}

/// `accept` is cancel safe: a daemon can race it against a shutdown signal without losing
/// the endpoint or a client.
#[tokio::test]
async fn a_cancelled_accept_loses_neither_the_endpoint_nor_a_client() {
    let channel = unique_channel("cancel");
    let mut listener = Listener::bind(&channel).unwrap();
    for round in 1..=3u64 {
        // Nobody connects: the accept future is dropped while it waits.
        assert!(timeout(Duration::from_millis(50), listener.accept()).await.is_err());

        let client = ipc::connect(&channel).await.unwrap();
        let server = timeout(STEP, listener.accept()).await.expect("accept timed out").unwrap();
        let (mut client_rx, mut client_tx) = framed(client);
        let served = tokio::spawn(serve_echo(server));
        client_tx.write(&ping(round, round)).await.unwrap();
        assert_eq!(client_rx.read::<pb::ServerFrame>().await.unwrap(), Some(pong(round, round)));
        drop((client_rx, client_tx));
        assert_eq!(timeout(STEP, served).await.unwrap().unwrap(), 1);
    }
}

/// A pipe that exists but has no free instance (its listener is not accepting) makes
/// `connect` give up with `Busy` after a bounded wait instead of hanging. A Unix socket
/// queues such clients in its backlog, so this state is Windows only.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_to_a_listener_that_never_accepts_is_busy_after_a_bounded_wait() {
    let channel = unique_channel("busy");
    let _listener = Listener::bind(&channel).unwrap();
    // The first client takes the only instance; the listener never creates another.
    let _first = ipc::connect(&channel).await.unwrap();

    let started = Instant::now();
    let blocking_channel = channel.clone();
    let (from_async, from_blocking) = tokio::join!(
        ipc::connect(&channel),
        on_thread(move || blocking::connect(&blocking_channel)),
    );
    assert!(matches!(from_async, Err(IpcError::Busy)), "{:?}", from_async.err());
    assert!(matches!(from_blocking, Err(IpcError::Busy)), "{:?}", from_blocking.err());
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(4) && waited < Duration::from_secs(15), "{waited:?}");
}

// --- 4. Peer check: the same user is accepted ---------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peers_of_the_same_user_are_accepted_async_and_blocking() {
    let channel = unique_channel("peer");
    let mut listener = Listener::bind(&channel).unwrap();
    let accepted = tokio::spawn(async move {
        let first = listener.accept().await.unwrap().peer_pid();
        let second = listener.accept().await.unwrap().peer_pid();
        (first, second)
    });

    let client = ipc::connect(&channel).await.unwrap();
    assert_eq!(client.peer_pid(), Some(std::process::id()));
    let blocking_channel = channel.clone();
    let stream = on_thread(move || blocking::connect(&blocking_channel)).await;
    assert!(stream.is_ok(), "blocking connect failed: {:?}", stream.err());

    let me = Some(std::process::id());
    assert_eq!(timeout(STEP, accepted).await.unwrap().unwrap(), (me, me));
}

// --- 5. Absent endpoint -------------------------------------------------------------------

#[tokio::test]
async fn connect_to_an_absent_endpoint_is_not_running_without_a_hang() {
    let channel = unique_channel("absent");

    let started = Instant::now();
    let result = ipc::connect(&channel).await;
    assert!(matches!(result, Err(IpcError::NotRunning)), "{:?}", result.err());
    assert!(started.elapsed() < Duration::from_secs(1), "took {:?}", started.elapsed());

    let started = Instant::now();
    let result = blocking::connect(&channel);
    assert!(matches!(result, Err(IpcError::NotRunning)), "{:?}", result.err());
    assert!(started.elapsed() < Duration::from_secs(1), "took {:?}", started.elapsed());
}

// --- 6. Dropping the listener releases the name ------------------------------------------

#[tokio::test]
async fn dropping_the_listener_releases_the_name() {
    let channel = unique_channel("release");
    for round in 0..3 {
        let mut listener = Listener::bind(&channel)
            .unwrap_or_else(|e| panic!("bind in round {round} failed: {e}"));
        let (client, server) = tokio::join!(ipc::connect(&channel), listener.accept());
        drop((client.unwrap(), server.unwrap()));
        drop(listener);

        // Nothing listens any more.
        let result = ipc::connect(&channel).await;
        assert!(matches!(result, Err(IpcError::NotRunning)), "round {round}: {:?}", result.err());
    }
}

// --- 7. Unix: a stale socket file ---------------------------------------------------------

/// A socket file left behind by a listener that died is "not running" for clients and is
/// replaced by the next listener. (The live case is `a_second_bind_…` above.)
#[cfg(unix)]
#[tokio::test]
async fn a_stale_socket_file_is_not_running_and_is_replaced_by_bind() {
    let channel = unique_channel("stale");
    // Bind once so the socket directory exists, then leave a dead socket at the same path.
    drop(Listener::bind(&channel).unwrap());
    let path = ipc::endpoint_name(&channel).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    assert!(std::fs::symlink_metadata(&path).is_ok(), "the stale file must exist");

    assert!(matches!(ipc::connect(&channel).await, Err(IpcError::NotRunning)));
    assert!(matches!(blocking::connect(&channel), Err(IpcError::NotRunning)));

    let mut listener = Listener::bind(&channel).unwrap();
    let (client, server) = tokio::join!(ipc::connect(&channel), listener.accept());
    drop((client.unwrap(), server.unwrap()));
}

// --- 8. Blocking stream: read and write from two threads -----------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thread_blocked_in_read_does_not_block_a_write_from_a_clone() {
    let channel = unique_channel("rw");
    let mut listener = Listener::bind(&channel).unwrap();
    // The server sends nothing until it has received the request, so the client's reader
    // stays blocked until the client's write has gone through.
    let server = tokio::spawn(async move { serve_echo(listener.accept().await.unwrap()).await });

    on_thread(move || {
        let stream = blocking::connect(&channel).unwrap();
        let read_half = stream.try_clone().unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut reader = blocking::FrameReader::new(read_half, FrameCodec::new());
            entered_tx.send(()).unwrap();
            reply_tx.send(reader.read::<pb::ServerFrame>()).unwrap();
        });
        entered_rx.recv().unwrap();
        // Give the reader time to block inside the operating system's read.
        thread::sleep(Duration::from_millis(300));
        assert!(reply_rx.try_recv().is_err(), "the reader must still be blocked");

        let (written_tx, written_rx) = mpsc::channel();
        let writer = thread::spawn(move || {
            let mut writer = blocking::FrameWriter::new(stream, FrameCodec::new());
            written_tx.send(writer.write(&ping(1, 99))).unwrap();
            writer
        });
        written_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the write must not wait for the blocked read")
            .unwrap();
        let reply = reply_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the reply must reach the blocked reader");
        assert_eq!(reply.unwrap(), Some(pong(1, 99)));

        reader.join().unwrap();
        drop(writer.join().unwrap());
    })
    .await;

    assert_eq!(timeout(STEP, server).await.unwrap().unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_wakes_a_blocked_reader_and_ends_the_connection() {
    let channel = unique_channel("shut");
    let mut listener = Listener::bind(&channel).unwrap();
    let server = tokio::spawn(async move { serve_echo(listener.accept().await.unwrap()).await });

    on_thread(move || {
        let stream = blocking::connect(&channel).unwrap();
        let read_half = stream.try_clone().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut reader = blocking::FrameReader::new(read_half, FrameCodec::new());
            done_tx.send(reader.read::<pb::ServerFrame>()).unwrap();
        });
        thread::sleep(Duration::from_millis(300));
        assert!(done_rx.try_recv().is_err(), "the reader must still be blocked");

        stream.shutdown().unwrap();
        let end = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("shutdown must wake the blocked reader");
        assert!(matches!(end, Ok(None)), "expected end of stream, got {end:?}");
        reader.join().unwrap();

        // Every clone is finished: later reads are at end of stream and writes fail.
        let mut reader = blocking::FrameReader::new(stream.try_clone().unwrap(), FrameCodec::new());
        assert!(matches!(reader.read::<pb::ServerFrame>(), Ok(None)));
        let mut writer = blocking::FrameWriter::new(stream, FrameCodec::new());
        assert!(matches!(writer.write(&ping(1, 1)), Err(IpcError::Closed)));
    })
    .await;

    // With every clone dropped, the daemon sees a clean end of stream.
    assert_eq!(timeout(STEP, server).await.unwrap().unwrap(), 0);
}

// --- 9. Concurrency -----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_concurrent_async_clients_each_complete_100_round_trips() {
    let channel = unique_channel("many-a");
    let server = spawn_echo_server(Listener::bind(&channel).unwrap());

    let clients: Vec<_> = (0..16u64)
        .map(|client| {
            let channel = channel.clone();
            tokio::spawn(async move {
                let (mut reader, mut writer) = framed(ipc::connect(&channel).await.unwrap());
                for i in 1..=100u64 {
                    let nonce = client * 1_000 + i;
                    writer.write(&ping(i, nonce)).await.unwrap();
                    let reply = reader.read::<pb::ServerFrame>().await.unwrap();
                    assert_eq!(reply, Some(pong(i, nonce)), "client {client}");
                }
            })
        })
        .collect();
    for client in clients {
        timeout(STEP * 3, client).await.expect("client timed out").expect("client failed");
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_concurrent_blocking_clients_each_complete_100_round_trips() {
    let channel = unique_channel("many-b");
    let server = spawn_echo_server(Listener::bind(&channel).unwrap());

    on_thread(move || {
        let clients: Vec<_> = (0..16u64)
            .map(|client| {
                let channel = channel.clone();
                thread::spawn(move || {
                    let stream = blocking::connect(&channel).unwrap();
                    let mut reader =
                        blocking::FrameReader::new(stream.try_clone().unwrap(), FrameCodec::new());
                    let mut writer = blocking::FrameWriter::new(stream, FrameCodec::new());
                    for i in 1..=100u64 {
                        let nonce = client * 1_000 + i;
                        writer.write(&ping(i, nonce)).unwrap();
                        let reply = reader.read::<pb::ServerFrame>().unwrap();
                        assert_eq!(reply, Some(pong(i, nonce)), "client {client}");
                    }
                })
            })
            .collect();
        for client in clients {
            client.join().expect("client failed");
        }
    })
    .await;
    server.abort();
}

// --- 10. Framing over the transport -------------------------------------------------------

#[tokio::test]
async fn a_frame_over_the_codec_limit_is_a_frame_error() {
    let channel = unique_channel("limit");
    let mut listener = Listener::bind(&channel).unwrap();
    let (client, server) = tokio::join!(ipc::connect(&channel), listener.accept());

    // The sender allows what the receiver does not.
    let mut writer = FrameWriter::new(client.unwrap(), FrameCodec::new());
    let mut reader = FrameReader::new(server.unwrap(), FrameCodec::with_max_frame_len(1024));
    let big = pb::ClientFrame { request_id: 1, operation_id: vec![0xAB; 4096], body: None };
    writer.write(&big).await.unwrap();

    let result = timeout(STEP, reader.read::<pb::ClientFrame>()).await.unwrap();
    match result {
        Err(IpcError::Frame(FrameError::TooLarge { len, max })) => {
            assert!(len > 4096, "declared length {len}");
            assert_eq!(max, 1024);
        }
        other => panic!("expected a frame error, got {other:?}"),
    }

    // The sending side refuses an oversized message before it touches the transport: the
    // connection stays usable and the next frame is the first thing the receiver sees.
    let (client, server) = tokio::join!(ipc::connect(&channel), listener.accept());
    let mut writer = FrameWriter::new(client.unwrap(), FrameCodec::with_max_frame_len(1024));
    let mut reader = FrameReader::new(server.unwrap(), FrameCodec::new());
    assert!(matches!(writer.write(&big).await, Err(IpcError::Frame(FrameError::TooLarge { .. }))));
    writer.write(&ping(2, 2)).await.unwrap();
    assert_eq!(
        timeout(STEP, reader.read::<pb::ClientFrame>()).await.unwrap().unwrap(),
        Some(ping(2, 2))
    );
}

#[tokio::test]
async fn eof_inside_a_frame_is_an_error_and_eof_at_a_boundary_is_none() {
    let channel = unique_channel("eof");
    let mut listener = Listener::bind(&channel).unwrap();

    // One complete frame, then the client goes away: frame, then a clean end.
    let (client, server) = tokio::join!(ipc::connect(&channel), listener.accept());
    let mut writer = FrameWriter::new(client.unwrap(), FrameCodec::new());
    let mut reader = FrameReader::new(server.unwrap(), FrameCodec::new());
    writer.write(&ping(1, 2)).await.unwrap();
    drop(writer);
    assert_eq!(
        timeout(STEP, reader.read::<pb::ClientFrame>()).await.unwrap().unwrap(),
        Some(ping(1, 2))
    );
    assert_eq!(timeout(STEP, reader.read::<pb::ClientFrame>()).await.unwrap().unwrap(), None);

    // A header that announces 10 bytes, 3 of them, then the client goes away.
    let (client, server) = tokio::join!(ipc::connect(&channel), listener.accept());
    let mut client = client.unwrap();
    let mut reader = FrameReader::new(server.unwrap(), FrameCodec::new());
    client.write_all(&[0, 0, 0, 10, 1, 2, 3]).await.unwrap();
    client.flush().await.unwrap();
    drop(client);
    let result = timeout(STEP, reader.read::<pb::ClientFrame>()).await.unwrap();
    assert!(matches!(result, Err(IpcError::Closed)), "got {result:?}");

    // The same from a blocking client, cut inside the header.
    let accept = tokio::spawn(async move { listener.accept().await });
    let stream = tokio::task::spawn_blocking(move || blocking::connect(&channel)).await.unwrap();
    let mut stream = stream.unwrap();
    std::io::Write::write_all(&mut stream, &[0, 0]).unwrap();
    drop(stream);
    let server = timeout(STEP, accept).await.unwrap().unwrap().unwrap();
    let mut reader = FrameReader::new(server, FrameCodec::new());
    let result = timeout(STEP, reader.read::<pb::ClientFrame>()).await.unwrap();
    assert!(matches!(result, Err(IpcError::Closed)), "got {result:?}");
}

// --- 11. Endpoint names -------------------------------------------------------------------

#[test]
fn endpoint_names_are_stable_per_user_and_differ_between_channels() {
    let stable = ipc::endpoint_name(&Channel::stable()).unwrap();
    let preview = ipc::endpoint_name(&Channel::preview()).unwrap();
    // Spec §6.7: stable and preview use separate endpoints.
    assert_ne!(stable, preview);
    assert!(stable.contains("stable") && preview.contains("preview"));
    // The name is a pure function of user and channel: every call, on every thread, agrees.
    assert_eq!(stable, ipc::endpoint_name(&Channel::stable()).unwrap());
    let from_thread = thread::spawn(|| ipc::endpoint_name(&Channel::stable()).unwrap());
    assert_eq!(stable, from_thread.join().unwrap());

    let a = unique_channel("name");
    let b = unique_channel("name");
    assert_ne!(ipc::endpoint_name(&a).unwrap(), ipc::endpoint_name(&b).unwrap());
}

#[test]
fn bind_outside_a_runtime_is_an_error_not_a_panic() {
    let channel = unique_channel("no-rt");
    assert!(matches!(Listener::bind(&channel), Err(IpcError::Io(_))));
}
