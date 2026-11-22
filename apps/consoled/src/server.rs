//! The serving loop: accept, idle exit, and shutdown (spec §6.1, §6.8 "Start and discovery").
//!
//! One task waits for whichever comes first: a connection, the idle deadline, a stop request,
//! or a stop request from the operating system; of several that are ready at once, a stop
//! comes first and a waiting connection before the idle deadline. Nothing in it polls. The
//! idle exit is a single sleep until the deadline that the hub publishes, re-armed whenever the
//! hub changes it, so an idle daemon has one timer and wakes once (spec §1.5 M-09: no timer
//! wakeups above 1 Hz).

use std::time::Duration;

use console_platform::ipc::Listener;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};

use crate::conn::{
    ConnSlot, elevation_refusal, refuse_connection, refuse_elevated, serve_connection,
};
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

/// Serves `listener` until the daemon stops, and returns why it stopped.
///
/// On the way out the endpoint is closed first, so no new client can arrive; then every
/// connection gets [`Limits::flush_timeout`](crate::hub::Limits::flush_timeout) to receive
/// what is already queued for it, such as the reply to `stop_daemon`.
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
    let daemon_elevation = console_platform::ipc::process_elevation();
    let mut connections = JoinSet::new();
    // Created once and kept across iterations: a request that arrives while another branch
    // is being handled must not be lost.
    let mut control = control.stop_requested();
    let mut control_armed = true;

    let reason = loop {
        if let Some(reason) = *stop.borrow_and_update() {
            break reason;
        }
        let deadline = *idle_deadline.borrow_and_update();
        // The order of the branches is the order in which they are looked at (`biased`), and it
        // decides the two races of the idle exit (spec §6.8): once a stop has been requested,
        // no further connection is accepted, so none is taken that would not be served; and a
        // connection that is already waiting at the endpoint is accepted before the idle
        // deadline is looked at, so the daemon never exits idle with a client waiting. (A client
        // that arrives after that last look meets a closing endpoint and looks again.)
        tokio::select! {
            biased;
            Ok(()) = stop.changed() => {}
            requested = &mut control, if control_armed => {
                control_armed = false;
                match requested {
                    Ok(()) => {
                        tracing::info!("stop request from the operating system: stopping");
                        lock(&hub).request_stop(StopReason::ControlEvent);
                    }
                    Err(error) => tracing::warn!(
                        error = %sanitized(&error),
                        "stop requests from the operating system are unavailable"
                    ),
                }
            }
            accepted = listener.accept() => match accepted {
                Ok(connection) => {
                    let peer_pid = connection.peer_pid();
                    if let Some(refusal) =
                        elevation_refusal(daemon_elevation, connection.peer_elevation())
                    {
                        tracing::warn!(peer_pid, "{}", crate::log_message::ELEVATED_PEER_REFUSED);
                        connections.spawn(refuse_elevated(connection, limits.clone(), refusal));
                        continue;
                    }
                    // Registered before the task first runs, so the idle exit sees it.
                    match ConnSlot::open(&hub) {
                        Some(slot) => {
                            // Without it a kicked peer that never reads keeps its handle
                            // until it reads or closes; the connection still works.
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
                    tracing::info!("{}", crate::log_message::IDLE_EXIT);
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
    reason
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    use console_platform::ipc::{self, Connection, FrameReader, FrameWriter};
    use console_protocol::Channel;
    use console_protocol::client::{CLIENT_SUPPORTED, OperationId, pb};
    use console_protocol::common::codec;
    use console_protocol::common::handshake::{ClientKind, DaemonInstanceId, hello};
    use console_protocol::common::pb as common_pb;
    use tokio::io::{ReadHalf, WriteHalf};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::control::{NoControlEvents, StopRequested};
    use crate::hub::{Hub, Identity, Limits};

    type Request = pb::client_message::Body;
    type Reply = pb::server_message::Body;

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

    fn identity(channel: &Channel) -> Identity {
        Identity {
            version: "0.0.0".into(),
            channel: channel.clone(),
            pid: std::process::id(),
            instance: DaemonInstanceId::from_bytes([1; 16]),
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
        let (hub, signals) = Hub::new(identity(channel), limits, idle_exit);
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
                reader: FrameReader::new(read_half, codec()),
                writer: FrameWriter::new(write_half, codec()),
                next_request: 1,
            };
            let hello = hello(ClientKind::Cli, "0.0.1", CLIENT_SUPPORTED, &[]);
            let ack = peer.call(Request::Hello(hello)).await;
            assert!(matches!(ack, Reply::HelloAck(_)), "unexpected handshake reply {ack:?}");
            peer
        }

        async fn call(&mut self, body: Request) -> Reply {
            let request_id = self.next_request;
            self.next_request += 1;
            let operation_id = if console_protocol::client::is_mutating(&body) {
                OperationId::new().to_bytes().to_vec()
            } else {
                Vec::new()
            };
            let frame = pb::ClientMessage { request_id, operation_id, body: Some(body) };
            self.writer.write(&frame).await.expect("write");
            let reply = timeout(STEP, self.reader.read::<pb::ServerMessage>())
                .await
                .expect("reply in time")
                .expect("read")
                .expect("a reply, not the end of the stream");
            assert_eq!(reply.request_id, request_id);
            reply.body.expect("a reply has a body")
        }

        async fn clients(&mut self) -> u32 {
            match self.call(Request::DaemonStatus(pb::DaemonStatus {})).await {
                Reply::DaemonStatus(status) => status.clients,
                other => panic!("unexpected reply {other:?}"),
            }
        }

        async fn stop(&mut self) {
            let reply = self
                .call(Request::StopDaemon(pb::StopDaemon { force: false, hand_over: false }))
                .await;
            assert_eq!(
                reply,
                Reply::DaemonStopping(pb::DaemonStopping { ending_kernels: Vec::new() })
            );
        }

        /// Waits for the daemon to close the connection.
        async fn closed(&mut self) {
            let end = timeout(STEP, self.reader.read::<pb::ServerMessage>())
                .await
                .expect("closed in time");
            assert!(matches!(end, Ok(None)), "expected the end of the stream, got {end:?}");
        }
    }

    #[tokio::test]
    async fn a_control_event_stops_the_daemon_and_closes_its_connections() {
        let channel = unique_channel("ctl");
        let (trigger, fired) = oneshot::channel();
        let (_hub, task) = start(&channel, None, Manual::new(fired));

        let mut peer = Peer::connect(&channel).await;
        assert_eq!(peer.clients().await, 1);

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
        assert_eq!(peer.clients().await, 1);
        assert!(!task.is_finished());

        peer.stop().await;
        peer.closed().await;
        assert_eq!(timeout(STEP, task).await.unwrap().unwrap(), StopReason::Requested);
    }

    #[tokio::test]
    async fn the_daemon_exits_idle_only_when_no_client_is_connected() {
        let channel = unique_channel("idle");
        let idle = Duration::from_millis(500);
        let (hub, task) = start(&channel, Some(idle), Box::new(NoControlEvents));

        // A connected client keeps it alive well past the idle time.
        let mut peer = Peer::connect(&channel).await;
        tokio::time::sleep(idle * 4).await;
        assert!(!task.is_finished(), "exited with a client connected");
        assert_eq!(peer.clients().await, 1);

        // Without one, it exits by itself.
        drop(peer);
        assert_eq!(timeout(STEP, task).await.unwrap().unwrap(), StopReason::Idle);
        assert_eq!(lock(&hub).connection_count(), 0);

        // The endpoint is gone with it.
        assert!(matches!(ipc::connect(&channel).await, Err(ipc::IpcError::NotRunning)));
    }

    /// Spec §6.1, §6.8: a connection that is already waiting at the endpoint when the idle
    /// deadline passes is accepted and served; the daemon does not exit with it unserved
    /// (which resets it). Here the client connects before the daemon serves and the paused
    /// clock is past the deadline when serving starts, so both are ready at the first look,
    /// 16 times.
    #[tokio::test(start_paused = true)]
    async fn a_connection_waiting_at_the_idle_deadline_is_served() {
        for _ in 0..16 {
            let channel = unique_channel("deadline");
            let idle = Duration::from_secs(1);
            let (hub, signals) = Hub::new(identity(&channel), Limits::default(), Some(idle));
            let hub = Arc::new(Mutex::new(hub));
            let listener = Listener::bind(&channel).expect("bind");
            let connecting = tokio::spawn({
                let channel = channel.clone();
                async move { Peer::connect(&channel).await }
            });
            // The connection reaches the endpoint, then the clock passes the deadline.
            tokio::time::sleep(idle * 2).await;
            let serving = Arc::clone(&hub);
            let task = tokio::spawn(async move {
                serve(listener, serving, signals, &mut NoControlEvents).await
            });
            let mut peer = timeout(STEP, connecting)
                .await
                .expect("served in time")
                .expect("the waiting client was served");
            assert_eq!(peer.clients().await, 1);
            peer.stop().await;
            assert_eq!(timeout(STEP, task).await.unwrap().unwrap(), StopReason::Requested);
        }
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
            let mut reader = FrameReader::new(connection, codec());
            let refusal = timeout(STEP, reader.read::<pb::ServerMessage>())
                .await
                .expect("refused in time")
                .expect("read")
                .expect("a typed refusal before the close");
            assert_eq!(refusal.request_id, 0);
            assert!(
                matches!(&refusal.body, Some(Reply::Error(e)) if e.code == common_pb::ErrorCode::QuotaExceeded as i32),
                "{refusal:?}"
            );
            let end =
                timeout(STEP, reader.read::<pb::ServerMessage>()).await.expect("closed in time");
            assert!(matches!(end, Ok(None)), "expected the end of the stream, got {end:?}");
        }

        // The real client reads that refusal as the answer to its connect: it fails at once
        // with the daemon's reason instead of trying again until its timeout.
        let options = console_client::ClientOptions::new(channel.clone(), ClientKind::Cli);
        let refused = tokio::task::spawn_blocking(move || {
            let begun = std::time::Instant::now();
            (console_client::Client::connect(&options).map(drop), begun.elapsed())
        });
        let (result, took) = timeout(STEP, refused).await.expect("in time").expect("joined");
        let error = result.expect_err("beyond the limit");
        let quota = console_protocol::common::ErrorCode::QuotaExceeded;
        assert_eq!(error.code(), Some(quota), "{error:?}");
        assert!(took < Duration::from_secs(5), "the connect took {took:?}");

        assert_eq!(first.clients().await, 2);
        assert_eq!(second.clients().await, 2);
        assert!(!task.is_finished());

        // A place that becomes free is given to the next connection.
        drop(second);
        eventually("the daemon has forgotten the closed connection", || {
            lock(&hub).client_count() == 1
        })
        .await;
        let mut third = Peer::connect(&channel).await;
        assert_eq!(third.clients().await, 2);

        first.stop().await;
        assert_eq!(timeout(STEP, task).await.unwrap().unwrap(), StopReason::Requested);
    }

    /// The seam for OS callbacks that the process does not survive (console close, logoff):
    /// the callback's thread asks the daemon to stop and stays blocked until the daemon says
    /// that it has finished, which is after `serve` has returned.
    #[tokio::test]
    async fn a_blocking_stop_callback_is_released_only_when_the_shutdown_has_finished() {
        let channel = unique_channel("bridge");
        let (hub, signals) = Hub::new(identity(&channel), Limits::default(), None);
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
