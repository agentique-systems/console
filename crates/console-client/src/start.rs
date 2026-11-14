//! Connecting, and starting the daemon on demand (spec §6.7 "Start and discovery").
//!
//! "Exactly one daemon runs per user per release channel. The GUI or CLI starts it on demand
//! when the socket is absent, using a lock file to avoid races."
//!
//! The lock is the daemon's own instance lock, not one the clients take: every client that
//! finds no endpoint starts a daemon, and of those daemons exactly one acquires the lock and
//! serves. The others exit at once (exit code 3, no error). The clients simply keep trying to
//! connect, with a short backoff, until the winner's endpoint is there.

use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

use console_platform::dirs::Dirs;
use console_platform::ipc::{IpcError, blocking};
use console_platform::spawn::{DetachedCommand, SpawnMethod, Spawned, spawn_detached};
use console_protocol::Channel;

use crate::client::Client;
use crate::error::ClientError;
use crate::options::{Autostart, ClientOptions};

/// The daemon executable's file name without the platform's suffix.
pub const DAEMON_PROGRAM_NAME: &str = "consoled";

/// File in the channel's log directory that receives the standard output and standard error
/// of a daemon started by a client (spec §6.7: "standard I/O redirected to its log"). The
/// daemon's own log is `consoled.log` next to it.
pub const DAEMON_STDIO_LOG: &str = "consoled.stdio.log";

/// First delay between two connection attempts while the daemon is starting. It doubles up to
/// [`RETRY_MAX`].
const RETRY_MIN: Duration = Duration::from_millis(5);
/// Longest delay between two connection attempts.
const RETRY_MAX: Duration = Duration::from_millis(100);
/// When the endpoint is still absent this long after a daemon was started, another one is
/// started. That covers the daemon that was just exiting (idle or stopped) and still held
/// the instance lock when ours looked at it.
const RESTART_AFTER: Duration = Duration::from_secs(3);

/// Starts the daemon for `channel`, detached from this process (spec §6.7).
fn start_daemon(
    channel: &Channel,
    daemon_program: &Path,
    data_dir: Option<&Path>,
    daemon_args: &[OsString],
) -> Result<Spawned, ClientError> {
    let io = |error| ClientError::Ipc(IpcError::Io(error));
    let mut args: Vec<OsString> = vec!["--channel".into(), channel.as_str().into()];
    let dirs = match data_dir {
        Some(root) => {
            // The daemon does not share this process's working directory.
            let root = std::path::absolute(root).map_err(io)?;
            args.push("--data-dir".into());
            args.push(root.clone().into_os_string());
            Dirs::under_root(&root, channel)
        }
        None => Dirs::for_channel(channel)?,
    };
    args.extend(daemon_args.iter().cloned());
    // The log directory must exist before the daemon's standard I/O can be redirected there.
    dirs.create_all()?;

    let command = DetachedCommand {
        program: daemon_program.to_path_buf(),
        args,
        env: Vec::new(),
        cwd: None,
        log_file: dirs.logs.join(DAEMON_STDIO_LOG),
    };
    let spawned = spawn_detached(&command)?;
    if spawned.method == SpawnMethod::InsideJob {
        tracing::warn!(
            pid = spawned.pid,
            "the daemon could not leave this process's job object and will end with it"
        );
    } else {
        tracing::info!(pid = spawned.pid, method = %spawned.method, %channel, "started the daemon");
    }
    Ok(spawned)
}

/// The instant `timeout` from now. A timeout too long to be represented as an instant
/// (`Duration::MAX`) means "no limit in practice", not a panic.
fn deadline_after(timeout: Duration) -> Instant {
    const FAR: Duration = Duration::from_secs(10 * 365 * 24 * 3600);
    let now = Instant::now();
    now.checked_add(timeout).unwrap_or(now + FAR)
}

impl Client {
    /// Connects to the channel's daemon, starting it first if that is allowed and no daemon
    /// is there, then performs the handshake (spec §6.5, §6.7).
    ///
    /// * [`ClientError::NotRunning`] — no daemon, and [`Autostart::Never`]. Returned at once.
    /// * [`ClientError::ConnectTimeout`] — the daemon did not become reachable in
    ///   [`ClientOptions::connect_timeout`].
    /// * [`ClientError::Remote`] — the daemon refused the handshake, for example with
    ///   `INCOMPATIBLE_VERSION`.
    ///
    /// Any number of processes and threads may call this at the same moment: exactly one
    /// daemon ends up serving the channel, and every caller is connected to it.
    pub fn connect(options: &ClientOptions) -> Result<Client, ClientError> {
        let deadline = deadline_after(options.connect_timeout);
        let mut started: Option<(Spawned, Instant)> = None;
        let mut delay = RETRY_MIN;
        loop {
            match blocking::connect(&options.channel) {
                Ok(stream) => {
                    let spawned = started.map(|(spawned, _)| spawned);
                    match Client::establish(stream, options, deadline, spawned) {
                        // The daemon closed the connection without an answer: it was on its
                        // way out (idle exit or stop). Look again; its endpoint disappears.
                        Err(ClientError::Disconnected) => {}
                        result => return result,
                    }
                }
                Err(IpcError::NotRunning) => match &options.autostart {
                    Autostart::Never => return Err(ClientError::NotRunning),
                    Autostart::IfAbsent { daemon_program, data_dir, daemon_args } => {
                        let due = started.is_none_or(|(_, at)| at.elapsed() >= RESTART_AFTER);
                        if due {
                            let spawned = start_daemon(
                                &options.channel,
                                daemon_program,
                                data_dir.as_deref(),
                                daemon_args,
                            )?;
                            started = Some((spawned, Instant::now()));
                        }
                    }
                },
                Err(error) => return Err(error.into()),
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(ClientError::ConnectTimeout(options.connect_timeout));
            }
            std::thread::sleep(delay.min(deadline - now));
            delay = (delay * 2).min(RETRY_MAX);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc::RecvTimeoutError;

    use console_platform::ipc::{Connection, FrameReader, Listener};
    use console_protocol::handshake::{accept_hello, hello_ack};
    use console_protocol::version::DAEMON_SUPPORTED;
    use console_protocol::{FrameCodec, HandshakeError, ProtocolVersion, RemoteError, pb};
    use pb::client_frame::Body as Request;
    use pb::server_frame::Body as Reply;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::client::Tunables;
    use crate::{ClientEvent, DisconnectReason, EVENT_QUEUE_CAPACITY};

    /// Generous: the machine may be busy building.
    const STEP: Duration = Duration::from_secs(20);

    fn unique_channel(tag: &str) -> Channel {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Channel::new(format!("t-cl-{tag}-{}-{n}", std::process::id())).expect("valid channel")
    }

    fn options(channel: &Channel) -> ClientOptions {
        ClientOptions::new(channel.clone(), pb::ClientKind::Cli)
    }

    /// What the scripted daemon does with one request.
    enum Act {
        /// Write these frames, in order.
        Send(Vec<pb::ServerFrame>),
        /// Write these bytes as they are.
        Raw(Vec<u8>),
        /// Close the connection.
        Close,
        /// Keep the connection open and never answer.
        Silence,
    }

    type Script = Arc<dyn Fn(&pb::ClientFrame) -> Act + Send + Sync>;

    /// An in-process stand-in for the daemon that follows a script. It lives on its own
    /// thread, because the client under test blocks the test's thread.
    struct FakeDaemon {
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeDaemon {
        fn start(channel: &Channel, script: Script) -> FakeDaemon {
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let (ready, bound) = std::sync::mpsc::channel();
            let channel = channel.clone();
            let thread = std::thread::spawn(move || {
                let runtime =
                    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async move {
                    let mut listener = Listener::bind(&channel).expect("bind");
                    ready.send(()).unwrap();
                    tokio::spawn(async move {
                        while let Ok(connection) = listener.accept().await {
                            tokio::spawn(follow(connection, Arc::clone(&script)));
                        }
                    });
                    let _ = stopped.await;
                });
            });
            bound.recv_timeout(STEP).expect("the fake daemon did not bind");
            FakeDaemon { stop: Some(stop), thread: Some(thread) }
        }
    }

    impl Drop for FakeDaemon {
        fn drop(&mut self) {
            drop(self.stop.take());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// The wire form of one frame.
    fn encode(frame: &pb::ServerFrame) -> Vec<u8> {
        let mut writer = blocking::FrameWriter::new(Vec::new(), FrameCodec::new());
        writer.write(frame).expect("encode");
        writer.get_ref().clone()
    }

    async fn follow(connection: Connection, script: Script) {
        let (read_half, mut write_half) = tokio::io::split(connection);
        let mut reader = FrameReader::new(read_half, FrameCodec::new());
        while let Ok(Some(frame)) = reader.read::<pb::ClientFrame>().await {
            let bytes = match script(&frame) {
                Act::Send(frames) => frames.iter().flat_map(encode).collect(),
                Act::Raw(bytes) => bytes,
                Act::Close => return,
                Act::Silence => std::future::pending().await,
            };
            if write_half.write_all(&bytes).await.is_err() {
                return;
            }
        }
    }

    fn frame(request_id: u64, body: Reply) -> pb::ServerFrame {
        pb::ServerFrame { request_id, body: Some(body) }
    }

    fn error(request_id: u64, error: RemoteError) -> Act {
        Act::Send(vec![frame(request_id, Reply::Error(error.into()))])
    }

    /// The acknowledgement a real daemon for `channel` would send.
    fn ack(request: &pb::ClientFrame, channel: &Channel) -> pb::ServerFrame {
        let Some(Request::Hello(hello)) = &request.body else { panic!("expected a Hello") };
        let accepted = accept_hello(hello, DAEMON_SUPPORTED).expect("an acceptable Hello");
        let ack = hello_ack(&accepted, "7.7.7", &["toy.v1"], channel, 4321);
        frame(request.request_id, Reply::HelloAck(ack))
    }

    /// A script that shakes hands like a daemon for `channel` and leaves the rest to `rest`.
    fn after_handshake(
        channel: &Channel,
        rest: impl Fn(&pb::ClientFrame) -> Act + Send + Sync + 'static,
    ) -> Script {
        let channel = channel.clone();
        Arc::new(move |request| match &request.body {
            Some(Request::Hello(_)) => Act::Send(vec![ack(request, &channel)]),
            _ => rest(request),
        })
    }

    fn toy_event(seq: u64) -> pb::ServerFrame {
        frame(0, Reply::ToyEvent(pb::ToyEvent { resource_id: Vec::new(), seq, value: seq * 10 }))
    }

    fn seq_of(event: &ClientEvent) -> u64 {
        match event {
            ClientEvent::Stream(body) => match &**body {
                Reply::ToyEvent(event) => event.seq,
                other => panic!("expected a toy event, got {other:?}"),
            },
            other => panic!("expected a toy event, got {other:?}"),
        }
    }

    #[test]
    fn a_client_is_send_sync_and_clone() {
        fn check<T: Send + Sync + Clone>() {}
        check::<Client>();
    }

    #[test]
    fn a_connect_timeout_too_long_to_represent_is_not_a_panic() {
        let mut options = options(&unique_channel("forever"));
        options.connect_timeout = Duration::MAX;
        let result = Client::connect(&options);
        assert!(matches!(result, Err(ClientError::NotRunning)), "{result:?}");
        assert!(deadline_after(Duration::MAX) > Instant::now() + Duration::from_secs(3600));
        assert!(deadline_after(Duration::ZERO) <= Instant::now());
    }

    /// A daemon that answers pings after the handshake.
    fn ping_daemon(channel: &Channel) -> FakeDaemon {
        FakeDaemon::start(
            channel,
            after_handshake(channel, |request| match &request.body {
                Some(Request::Ping(ping)) => Act::Send(vec![frame(
                    request.request_id,
                    Reply::Ping(pb::PingResponse { nonce: ping.nonce }),
                )]),
                _ => Act::Close,
            }),
        )
    }

    /// Connects with short time limits, so the tests of the limits do not take minutes.
    fn connect_with(channel: &Channel, tunables: Tunables) -> Client {
        let stream = blocking::connect(channel).expect("connect");
        Client::establish_with(stream, &options(channel), Instant::now() + STEP, None, tunables)
            .expect("handshake")
    }

    #[test]
    fn a_dropped_event_receiver_is_forgotten_at_once() {
        let channel = unique_channel("prune");
        let _daemon = ping_daemon(&channel);
        let client = Client::connect(&options(&channel)).unwrap();
        assert_eq!(client.receiver_count(), 0);

        // No stream frame ever arrives on this connection, so nothing but the drop itself
        // can tell the connection that a receiver is gone.
        let kept = client.events();
        for _ in 0..200 {
            drop(client.events());
        }
        assert_eq!(client.receiver_count(), 1);
        drop(kept);
        assert_eq!(client.receiver_count(), 0);
        assert_eq!(client.ping(1).unwrap(), 1);
    }

    /// A daemon that completes the handshake and then stops reading (hung, or suspended in a
    /// debugger) must not block its callers forever: the request that cannot be written ends
    /// the connection.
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
        let big = || Request::ToyBump(pb::ToyBumpRequest { resource_id: vec![0; 48 * 1024] });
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
        assert!(matches!(client.ping(1), Err(ClientError::Disconnected)));
    }

    /// The watchdog must not mistake a busy connection for a stalled one: many short writes
    /// over a time longer than the limit are not one long write.
    #[test]
    fn a_busy_connection_is_not_ended_by_the_write_limit() {
        let channel = unique_channel("busy");
        let _daemon = ping_daemon(&channel);
        let tunables = Tunables {
            request_timeout: STEP,
            write_stall_limit: Duration::from_millis(200),
            watch_period: Duration::from_millis(40),
        };
        let client = connect_with(&channel, tunables);
        let begun = Instant::now();
        let mut nonce = 0;
        while begun.elapsed() < Duration::from_millis(800) {
            nonce += 1;
            assert_eq!(client.ping(nonce).unwrap(), nonce);
        }
        // And after a pause in which the watchdog went to sleep.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(client.ping(0).unwrap(), 0);
    }

    #[test]
    fn without_a_daemon_and_without_autostart_connect_fails_at_once() {
        let begun = Instant::now();
        let result = Client::connect(&options(&unique_channel("absent")));
        assert!(matches!(result, Err(ClientError::NotRunning)), "{result:?}");
        assert!(begun.elapsed() < Duration::from_secs(5), "it must not wait for a daemon");
    }

    /// A daemon program that cannot be started is reported at once, not after the connect
    /// timeout. (Starting a real daemon is tested with the `consoled` binary, in its package.)
    #[test]
    fn a_daemon_program_that_cannot_be_started_is_a_spawn_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-daemon-program");
        for program in [std::path::PathBuf::from("relative-consoled"), missing] {
            let mut options = options(&unique_channel("nospawn"));
            options.autostart = Autostart::IfAbsent {
                daemon_program: program.clone(),
                data_dir: Some(dir.path().to_path_buf()),
                daemon_args: Vec::new(),
            };
            let begun = Instant::now();
            let result = Client::connect(&options);
            assert!(matches!(result, Err(ClientError::Spawn(_))), "{program:?}: {result:?}");
            assert!(begun.elapsed() < options.connect_timeout, "{program:?}");
        }
    }

    #[test]
    fn the_handshake_yields_the_daemons_description() {
        let channel = unique_channel("hs");
        let _daemon = FakeDaemon::start(
            &channel,
            after_handshake(&channel, |request| match &request.body {
                Some(Request::Ping(ping)) => Act::Send(vec![frame(
                    request.request_id,
                    Reply::Ping(pb::PingResponse { nonce: ping.nonce }),
                )]),
                _ => Act::Close,
            }),
        );
        let client = Client::connect(&options(&channel)).unwrap();
        assert_eq!(client.negotiated(), console_protocol::version::CURRENT);
        let daemon = client.daemon();
        assert_eq!((daemon.version.as_str(), daemon.pid), ("7.7.7", 4321));
        assert_eq!(daemon.channel, channel);
        assert_eq!(daemon.capabilities, ["toy.v1"]);
        assert_eq!(client.spawned(), None);
        assert_eq!(client.ping(99).unwrap(), 99);
        // A clone shares the connection.
        assert_eq!(client.clone().ping(100).unwrap(), 100);
    }

    #[test]
    fn error_replies_become_remote_errors_and_wrong_replies_are_reported() {
        let channel = unique_channel("err");
        let _daemon = FakeDaemon::start(
            &channel,
            after_handshake(&channel, |request| match &request.body {
                Some(Request::DaemonStatus(_)) => {
                    error(request.request_id, RemoteError::not_found("nothing here"))
                }
                // The wrong kind of reply.
                Some(Request::ToyList(_)) => Act::Send(vec![frame(
                    request.request_id,
                    Reply::Ping(pb::PingResponse { nonce: 1 }),
                )]),
                // A reply without a body, as a newer daemon's unknown message would decode.
                Some(Request::Ping(_)) => {
                    Act::Send(vec![pb::ServerFrame { request_id: request.request_id, body: None }])
                }
                // A resource ID that is not one.
                Some(Request::ToyCreate(_)) => Act::Send(vec![frame(
                    request.request_id,
                    Reply::ToyCreate(pb::ToyCreateResponse { resource_id: vec![1, 2, 3] }),
                )]),
                _ => Act::Close,
            }),
        );
        let client = Client::connect(&options(&channel)).unwrap();

        match client.daemon_status() {
            Err(ClientError::Remote(remote)) => {
                assert_eq!(remote.code, pb::ErrorCode::NotFound);
                assert_eq!(remote.message, "nothing here");
            }
            other => panic!("expected a remote error, got {other:?}"),
        }
        let wrong = client.toy_list();
        assert!(
            matches!(wrong, Err(ClientError::UnexpectedReply { request: "ToyList" })),
            "{wrong:?}"
        );
        let empty = client.ping(1);
        assert!(matches!(empty, Err(ClientError::UnexpectedReply { .. })), "{empty:?}");
        let bad_id = client.toy_create(0);
        assert!(
            matches!(bad_id, Err(ClientError::UnexpectedReply { request: "ToyCreate" })),
            "{bad_id:?}"
        );
        // None of that hurt the connection.
        assert!(matches!(client.daemon_status(), Err(ClientError::Remote(_))));
    }

    #[test]
    fn a_refused_handshake_is_a_remote_error_and_is_not_retried() {
        let channel = unique_channel("refuse");
        let hellos = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&hellos);
        let _daemon = FakeDaemon::start(
            &channel,
            Arc::new(move |request| {
                seen.fetch_add(1, Ordering::SeqCst);
                let refusal =
                    RemoteError::new(pb::ErrorCode::IncompatibleVersion, "no common major");
                error(request.request_id, refusal)
            }),
        );
        match Client::connect(&options(&channel)) {
            Err(ClientError::Remote(remote)) => {
                assert_eq!(remote.code, pb::ErrorCode::IncompatibleVersion);
            }
            other => panic!("expected a remote error, got {other:?}"),
        }
        assert_eq!(hellos.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_acknowledgement_for_a_version_that_was_not_offered_is_rejected() {
        let channel = unique_channel("unoffered");
        let acked = channel.clone();
        let _daemon = FakeDaemon::start(
            &channel,
            Arc::new(move |request| {
                let mut reply = ack(request, &acked);
                if let Some(Reply::HelloAck(ack)) = &mut reply.body {
                    ack.negotiated = Some(ProtocolVersion::new(2, 0).into());
                }
                Act::Send(vec![reply])
            }),
        );
        let result = Client::connect(&options(&channel));
        assert!(
            matches!(result, Err(ClientError::Handshake(HandshakeError::UnofferedVersion { .. }))),
            "{result:?}"
        );
    }

    #[test]
    fn a_daemon_for_another_channel_is_rejected() {
        let channel = unique_channel("wrongch");
        let _daemon = FakeDaemon::start(
            &channel,
            Arc::new(|request| Act::Send(vec![ack(request, &Channel::dev())])),
        );
        match Client::connect(&options(&channel)) {
            Err(ClientError::WrongChannel { expected, actual }) => {
                assert_eq!((expected, actual.as_str()), (channel, "dev"));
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

    #[test]
    fn when_the_daemon_closes_requests_fail_and_receivers_are_told() {
        let channel = unique_channel("gone");
        let _daemon = FakeDaemon::start(
            &channel,
            after_handshake(&channel, |request| match &request.body {
                Some(Request::ToySubscribe(_)) => Act::Send(vec![toy_event(1), toy_event(2)]),
                _ => Act::Close,
            }),
        );
        let client = Client::connect(&options(&channel)).unwrap();
        let events = client.events();

        // The subscribe is never answered; the two events arrive, then the daemon hangs up
        // on the next request, which fails both.
        let waiting = client.clone();
        let subscriber =
            std::thread::spawn(move || waiting.toy_subscribe(console_domain::ResourceId::new(), 0));
        assert_eq!(seq_of(&events.recv_timeout(STEP).unwrap()), 1);
        assert_eq!(seq_of(&events.recv_timeout(STEP).unwrap()), 2);

        let ping = client.ping(1);
        assert!(matches!(ping, Err(ClientError::Disconnected)), "{ping:?}");
        let pending = subscriber.join().unwrap();
        assert!(matches!(pending, Err(ClientError::Disconnected)), "{pending:?}");

        assert_eq!(
            events.recv_timeout(STEP).unwrap(),
            ClientEvent::Disconnected(DisconnectReason::Remote)
        );
        assert_eq!(events.recv_timeout(STEP), Err(RecvTimeoutError::Disconnected));
        // Later callers learn it at once, and so do later receivers.
        assert!(matches!(client.ping(2), Err(ClientError::Disconnected)));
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
            // A header that announces 4 GiB.
            ("huge", u32::MAX.to_be_bytes().to_vec()),
        ] {
            let channel = unique_channel(tag);
            let _daemon = FakeDaemon::start(
                &channel,
                after_handshake(&channel, move |_| Act::Raw(garbage.clone())),
            );
            let client = Client::connect(&options(&channel)).unwrap();
            let events = client.events();
            let ping = client.ping(1);
            assert!(matches!(ping, Err(ClientError::Disconnected)), "{tag}: {ping:?}");
            let end = events.recv_timeout(STEP).unwrap();
            assert!(
                matches!(end, ClientEvent::Disconnected(DisconnectReason::Error(_))),
                "{tag}: {end:?}"
            );
            // The connection is unusable from then on, for writes as well.
            assert!(matches!(client.ping(2), Err(ClientError::Disconnected)));
        }
    }

    #[test]
    fn every_receiver_gets_every_event_and_a_lagging_one_is_closed_alone() {
        // Two bursts. Each fits into a receiver's buffer; both together do not.
        const BURST: u64 = EVENT_QUEUE_CAPACITY as u64 * 3 / 4;
        let channel = unique_channel("fanout");
        let sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter = Arc::clone(&sent);
        let _daemon = FakeDaemon::start(
            &channel,
            after_handshake(&channel, move |request| match &request.body {
                // A burst of events, then the reply.
                Some(Request::ToyBump(_)) => {
                    let first = counter.fetch_add(BURST, Ordering::SeqCst) + 1;
                    let last = first + BURST - 1;
                    let mut frames: Vec<_> = (first..=last).map(toy_event).collect();
                    let reply = Reply::ToyBump(pb::ToyBumpResponse { seq: last });
                    frames.push(frame(request.request_id, reply));
                    Act::Send(frames)
                }
                _ => Act::Close,
            }),
        );
        let client = Client::connect(&options(&channel)).unwrap();
        let lagging = client.events();
        let draining = client.events();
        let toy = console_domain::ResourceId::new();

        let mut drained = Vec::new();
        for burst in 1..=2 {
            // The reply is written after the burst, so every event is buffered by now.
            assert_eq!(client.toy_bump(toy).unwrap(), burst * BURST);
            for _ in 0..BURST {
                drained.push(seq_of(&draining.recv_timeout(STEP).unwrap()));
            }
        }
        assert_eq!(drained, (1..=2 * BURST).collect::<Vec<_>>(), "in order, without a gap");

        // The receiver that never drained got what fitted, and then its end without a
        // `Disconnected` event: the connection itself is fine, as the second reply showed.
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
        let script: Script = Arc::new(move |request| Act::Send(vec![ack(request, &acked)]));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (ready, bound) = std::sync::mpsc::channel();
        let server_channel = channel.clone();
        let thread = std::thread::spawn(move || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                let mut listener = Listener::bind(&server_channel).expect("bind");
                ready.send(()).unwrap();
                let connection = listener.accept().await.expect("accept");
                follow(connection, script).await;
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
}
