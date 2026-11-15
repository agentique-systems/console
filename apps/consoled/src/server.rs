//! The serving loop: accept, idle exit, and shutdown (spec §6.7 "Start and discovery").
//!
//! One task waits for whichever comes first: a connection, the idle deadline, a stop request,
//! or a console control event. Nothing in it polls. The idle exit is a single sleep until the
//! deadline that the hub publishes, re-armed whenever the hub changes it, so an idle daemon
//! has one timer and wakes once (spec §2.4 M-07: daemon timer wakeups ≤ 1 Hz).

use std::sync::Arc;
use std::time::Duration;

use console_platform::ipc::Listener;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};

use crate::conn::{ConnSlot, refuse_connection, serve_connection};
use crate::control::ControlEvents;
use crate::hub::{HubSignals, SharedHub, StopReason, lock};
use crate::logging::sanitized;

/// Pause after a failed accept, so a persistent failure cannot spin the loop.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Sleeps until `deadline`; forever when there is none.
async fn sleep_until_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Starts the pump: the session states that the session workers report reach the hub
/// through it, on the runtime thread; no worker ever takes the hub's lock. It sleeps until a
/// worker reports something (spec §2.4 M-07: nothing polls).
pub fn spawn_pump(hub: &SharedHub) -> tokio::task::JoinHandle<()> {
    let events = lock(hub).sessions().events();
    let hub = Arc::clone(hub);
    tokio::spawn(async move {
        loop {
            events.wait().await;
            lock(&hub).session_events();
        }
    })
}

/// Serves `listener` until the daemon stops, and returns why it stopped.
///
/// On the way out the endpoint is closed first, so no new client can arrive; then every
/// connection gets [`Limits::flush_timeout`](crate::hub::Limits::flush_timeout) to receive
/// what is already queued for it, such as the reply to `DaemonStop`.
///
/// `control` is only asked for its stop requests here. Telling it that the shutdown has
/// finished ([`ControlEvents::shutdown_finished`]) is the caller's job, after it has released
/// everything else the daemon holds.
pub async fn serve(
    mut listener: Listener,
    hub: SharedHub,
    signals: HubSignals,
    control: &mut dyn ControlEvents,
) -> StopReason {
    let HubSignals { mut idle_deadline, mut stop } = signals;
    let limits = lock(&hub).limits().clone();
    let mut connections = JoinSet::new();
    let pump = spawn_pump(&hub);
    // Created once and kept across iterations: a request that arrives while another branch
    // is being handled must not be lost.
    let mut control = control.stop_requested();
    let mut control_armed = true;

    let reason = loop {
        if let Some(reason) = *stop.borrow_and_update() {
            break reason;
        }
        let deadline = *idle_deadline.borrow_and_update();
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(connection) => {
                    let peer_pid = connection.peer_pid();
                    // Registered before the task first runs, so the idle exit sees it.
                    match ConnSlot::open(&hub) {
                        Some(slot) => {
                            // Without it a kicked peer that never reads keeps its handle
                            // until it reads or closes (F-46); the connection still works.
                            let abort = match connection.abort_handle() {
                                Ok(abort) => Some(abort),
                                Err(error) => {
                                    tracing::warn!(error = %sanitized(&error), "no abort handle for a connection");
                                    None
                                }
                            };
                            connections.spawn(serve_connection(connection, slot, peer_pid, abort, stop.clone()));
                        }
                        None => {
                            tracing::warn!(peer_pid, "{}", crate::log_message::CONNECTION_REFUSED);
                            connections.spawn(refuse_connection(connection, limits.clone()));
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %sanitized(&error), "accepting a connection failed");
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                }
            },
            // Reap finished connection tasks. A task that panicked took only itself down.
            Some(ended) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = ended
                    && error.is_panic()
                {
                    // The panic message can quote what the peer sent.
                    tracing::error!(error = %sanitized(&error), "a connection task panicked");
                }
            }
            // The deadline changed: go around and sleep on the new one.
            Ok(()) = idle_deadline.changed() => {}
            () = sleep_until_deadline(deadline) => {
                if lock(&hub).try_idle_exit() {
                    tracing::info!("no client and no live resource: exiting idle");
                }
            }
            Ok(()) = stop.changed() => {}
            requested = &mut control, if control_armed => {
                control_armed = false;
                match requested {
                    Ok(()) => {
                        tracing::info!("console control event: stopping");
                        lock(&hub).request_stop(StopReason::ControlEvent);
                    }
                    Err(error) => tracing::warn!(
                        error = %sanitized(&error),
                        "console control events are unavailable"
                    ),
                }
            }
        }
    };

    drop(listener);
    // The connection tasks watch the stop signal: each flushes its queue and ends.
    let all_ended = async { while connections.join_next().await.is_some() {} };
    if timeout(limits.flush_timeout + Duration::from_millis(500), all_ended).await.is_err() {
        tracing::warn!("some connections did not close in time; dropping them");
    }
    connections.shutdown().await;
    pump.abort();
    let _ = pump.await;
    reason
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    use console_platform::ipc::{self, Connection, FrameReader, FrameWriter};
    use console_protocol::handshake::hello;
    use console_protocol::version::CLIENT_SUPPORTED;
    use console_protocol::{Channel, FrameCodec, pb};
    use pb::client_frame::Body as Request;
    use pb::server_frame::Body as Reply;
    use tokio::io::{ReadHalf, WriteHalf};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::control::{NoControlEvents, StopRequested};
    use crate::hub::{Hub, Identity, Limits};

    /// Generous: the machine may be busy building.
    const STEP: Duration = Duration::from_secs(20);

    fn unique_channel(tag: &str) -> Channel {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Channel::new(format!("t-srv-{tag}-{}-{n}", std::process::id())).expect("valid channel")
    }

    /// A control-event source the test fires by hand.
    struct Manual(Option<oneshot::Receiver<()>>);

    impl Manual {
        fn new(fired: oneshot::Receiver<()>) -> Box<Manual> {
            Box::new(Manual(Some(fired)))
        }
    }

    impl ControlEvents for Manual {
        fn stop_requested(&mut self) -> StopRequested {
            let fired = self.0.take().expect("the daemon asks once");
            Box::pin(async move {
                fired.await.map_err(|_| std::io::Error::other("the test dropped the trigger"))
            })
        }
    }

    fn start(
        channel: &Channel,
        idle_exit: Option<Duration>,
        control: Box<dyn ControlEvents>,
    ) -> (SharedHub, JoinHandle<StopReason>) {
        start_with(channel, Limits::default(), idle_exit, control)
    }

    fn start_with(
        channel: &Channel,
        limits: Limits,
        idle_exit: Option<Duration>,
        mut control: Box<dyn ControlEvents>,
    ) -> (SharedHub, JoinHandle<StopReason>) {
        let identity = Identity {
            version: "0.0.0".into(),
            channel: channel.clone(),
            pid: std::process::id(),
            instance_id: [1; 16],
        };
        let (hub, signals) =
            Hub::new(identity, limits, idle_exit, crate::sessions::test_sessions());
        let hub = Arc::new(Mutex::new(hub));
        let listener = Listener::bind(channel).expect("bind");
        let serving = Arc::clone(&hub);
        let task =
            tokio::spawn(async move { serve(listener, serving, signals, control.as_mut()).await });
        (hub, task)
    }

    /// Polls `condition` until it holds; panics after [`STEP`].
    async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + STEP;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    struct Peer {
        reader: FrameReader<ReadHalf<Connection>>,
        writer: FrameWriter<WriteHalf<Connection>>,
        next_request: u64,
    }

    impl Peer {
        async fn connect(channel: &Channel) -> Peer {
            let connection = timeout(STEP, ipc::connect(channel)).await.unwrap().expect("connect");
            let (read_half, write_half) = tokio::io::split(connection);
            let mut peer = Peer {
                reader: FrameReader::new(read_half, FrameCodec::new()),
                writer: FrameWriter::new(write_half, FrameCodec::new()),
                next_request: 1,
            };
            let hello = hello(pb::ClientKind::Cli, "0.0.1", CLIENT_SUPPORTED, &[]);
            let ack = peer.call(Request::Hello(hello)).await;
            assert!(matches!(ack, Reply::HelloAck(_)), "unexpected handshake reply {ack:?}");
            peer
        }

        async fn call(&mut self, body: Request) -> Reply {
            let request_id = self.next_request;
            self.next_request += 1;
            let frame = pb::ClientFrame { request_id, operation_id: Vec::new(), body: Some(body) };
            self.writer.write(&frame).await.expect("write");
            let reply = timeout(STEP, self.reader.read::<pb::ServerFrame>())
                .await
                .expect("reply in time")
                .expect("read")
                .expect("a reply, not the end of the stream");
            assert_eq!(reply.request_id, request_id);
            reply.body.expect("a reply has a body")
        }

        /// Waits for the daemon to close the connection.
        async fn closed(&mut self) {
            let end =
                timeout(STEP, self.reader.read::<pb::ServerFrame>()).await.expect("closed in time");
            assert!(matches!(end, Ok(None)), "expected the end of the stream, got {end:?}");
        }
    }

    #[tokio::test]
    async fn a_control_event_stops_the_daemon_and_closes_its_connections() {
        let channel = unique_channel("ctl");
        let (trigger, fired) = oneshot::channel();
        let (hub, task) = start(&channel, None, Manual::new(fired));

        let mut peer = Peer::connect(&channel).await;
        // A live resource does not hold a control event back: it is a forced stop.
        let created =
            peer.call(Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms: 0 })).await;
        assert!(matches!(created, Reply::ToyCreate(_)));
        assert_eq!(lock(&hub).resource_count(), 1);

        trigger.send(()).unwrap();
        peer.closed().await;
        assert_eq!(timeout(STEP, task).await.unwrap().unwrap(), StopReason::ControlEvent);
    }

    #[tokio::test]
    async fn an_unavailable_control_source_does_not_stop_the_daemon() {
        let channel = unique_channel("noctl");
        let (trigger, fired) = oneshot::channel::<()>();
        let (_hub, task) = start(&channel, None, Manual::new(fired));
        // The source fails.
        drop(trigger);

        let mut peer = Peer::connect(&channel).await;
        let pong = peer.call(Request::Ping(pb::PingRequest { nonce: 3 })).await;
        assert_eq!(pong, Reply::Ping(pb::PingResponse { nonce: 3 }));
        assert!(!task.is_finished());

        let stopped = peer.call(Request::DaemonStop(pb::DaemonStopRequest { force: false })).await;
        assert_eq!(stopped, Reply::DaemonStop(pb::DaemonStopResponse {}));
        peer.closed().await;
        assert_eq!(timeout(STEP, task).await.unwrap().unwrap(), StopReason::Requested);
    }

    #[tokio::test]
    async fn the_daemon_exits_idle_only_when_nothing_is_attached() {
        let channel = unique_channel("idle");
        let idle = Duration::from_millis(500);
        let (hub, task) = start(&channel, Some(idle), Box::new(NoControlEvents));

        // A connected client keeps it alive well past the idle time.
        let mut peer = Peer::connect(&channel).await;
        tokio::time::sleep(idle * 4).await;
        assert!(!task.is_finished(), "exited with a client connected");

        // So does a resource without any client.
        let created =
            peer.call(Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms: 0 })).await;
        let Reply::ToyCreate(created) = created else { panic!("unexpected reply {created:?}") };
        drop(peer);
        tokio::time::sleep(idle * 4).await;
        assert!(!task.is_finished(), "exited with a live resource");
        // One lock at a time: the mutex is not reentrant.
        let clients = lock(&hub).client_count();
        let resources = lock(&hub).resource_count();
        assert_eq!((clients, resources), (0, 1));

        // Without both, it exits by itself.
        let mut peer = Peer::connect(&channel).await;
        let destroyed = peer
            .call(Request::ToyDestroy(pb::ToyDestroyRequest { resource_id: created.resource_id }))
            .await;
        assert!(matches!(destroyed, Reply::ToyDestroy(_)));
        drop(peer);
        assert_eq!(timeout(STEP, task).await.unwrap().unwrap(), StopReason::Idle);

        // The endpoint is gone with it.
        assert!(matches!(ipc::connect(&channel).await, Err(ipc::IpcError::NotRunning)));
    }

    /// The connection limit as a peer meets it at the real endpoint: a typed refusal and a
    /// close for the connection beyond the limit, nothing at all for the others.
    #[tokio::test]
    async fn a_connection_beyond_the_limit_is_refused_and_the_others_keep_working() {
        let channel = unique_channel("limit");
        let limits = Limits { max_connections: 2, ..Limits::default() };
        let (hub, task) = start_with(&channel, limits, None, Box::new(NoControlEvents));
        let mut first = Peer::connect(&channel).await;
        let mut second = Peer::connect(&channel).await;

        for _ in 0..3 {
            let connection = timeout(STEP, ipc::connect(&channel)).await.unwrap().expect("connect");
            let mut reader = FrameReader::new(connection, FrameCodec::new());
            let refusal = timeout(STEP, reader.read::<pb::ServerFrame>())
                .await
                .expect("refused in time")
                .expect("read")
                .expect("a typed refusal before the close");
            assert_eq!(refusal.request_id, 0);
            assert!(
                matches!(&refusal.body, Some(Reply::Error(e)) if e.code == pb::ErrorCode::QuotaExceeded as i32),
                "{refusal:?}"
            );
            let end =
                timeout(STEP, reader.read::<pb::ServerFrame>()).await.expect("closed in time");
            assert!(matches!(end, Ok(None)), "expected the end of the stream, got {end:?}");
        }

        let pong = |nonce| Reply::Ping(pb::PingResponse { nonce });
        assert_eq!(first.call(Request::Ping(pb::PingRequest { nonce: 1 })).await, pong(1));
        assert_eq!(second.call(Request::Ping(pb::PingRequest { nonce: 2 })).await, pong(2));
        assert_eq!(lock(&hub).client_count(), 2);
        assert!(!task.is_finished());

        // A place that becomes free is given to the next connection.
        drop(second);
        eventually("the daemon has forgotten the closed connection", || {
            lock(&hub).client_count() == 1
        })
        .await;
        let mut third = Peer::connect(&channel).await;
        assert_eq!(third.call(Request::Ping(pb::PingRequest { nonce: 3 })).await, pong(3));

        let stop = Request::DaemonStop(pb::DaemonStopRequest { force: false });
        assert_eq!(first.call(stop).await, Reply::DaemonStop(pb::DaemonStopResponse {}));
        assert_eq!(timeout(STEP, task).await.unwrap().unwrap(), StopReason::Requested);
    }

    /// The seam for OS callbacks that the process does not survive (console close, logoff):
    /// the callback's thread asks the daemon to stop and stays blocked until the daemon says
    /// that it has finished, which is after `serve` has returned.
    #[tokio::test]
    async fn a_blocking_stop_callback_is_released_only_when_the_shutdown_has_finished() {
        let channel = unique_channel("bridge");
        let identity = Identity {
            version: "0.0.0".into(),
            channel: channel.clone(),
            pid: std::process::id(),
            instance_id: [1; 16],
        };
        let (hub, signals) =
            Hub::new(identity, Limits::default(), None, crate::sessions::test_sessions());
        let hub = Arc::new(Mutex::new(hub));
        let listener = Listener::bind(&channel).expect("bind");
        let (sink, mut events) = crate::control::bridge();
        let task = tokio::spawn(async move {
            let reason = serve(listener, hub, signals, &mut events).await;
            (reason, events)
        });
        let mut peer = Peer::connect(&channel).await;

        // What the OS would do: call the handler on a thread of its own.
        let callback = std::thread::spawn(move || sink.request_stop_and_wait(STEP));

        peer.closed().await;
        let (reason, mut events) = timeout(STEP, task).await.unwrap().unwrap();
        assert_eq!(reason, StopReason::ControlEvent);
        // The daemon has stopped serving but has not said so: the callback still waits.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!callback.is_finished(), "the callback returned before the shutdown finished");

        events.shutdown_finished();
        let finished = tokio::task::spawn_blocking(move || callback.join().unwrap()).await.unwrap();
        assert!(finished, "the callback must be told that the shutdown finished");
    }
}
