//! The serving loop: accept, idle exit, and shutdown (spec §6.7 "Start and discovery").
//!
//! One task waits for whichever comes first: a connection, the idle deadline, a stop request,
//! or a console control event. Nothing in it polls. The idle exit is a single sleep until the
//! deadline that the hub publishes, re-armed whenever the hub changes it, so an idle daemon
//! has one timer and wakes once (spec §2.4 M-07: daemon timer wakeups ≤ 1 Hz).

use std::time::Duration;

use console_platform::ipc::Listener;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};

use crate::conn::{ConnSlot, refuse_connection, serve_connection};
use crate::control::ControlEvents;
use crate::hub::{HubSignals, SharedHub, StopReason, lock};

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
/// what is already queued for it, such as the reply to `DaemonStop`.
pub async fn serve(
    mut listener: Listener,
    hub: SharedHub,
    signals: HubSignals,
    control: Box<dyn ControlEvents>,
) -> StopReason {
    let HubSignals { mut idle_deadline, mut stop } = signals;
    let limits = lock(&hub).limits().clone();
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
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(connection) => {
                    let peer_pid = connection.peer_pid();
                    // Registered before the task first runs, so the idle exit sees it.
                    match ConnSlot::open(&hub) {
                        Some(slot) => {
                            connections.spawn(serve_connection(connection, slot, peer_pid, stop.clone()));
                        }
                        None => {
                            tracing::warn!(peer_pid, "connection refused: the limit is reached");
                            connections.spawn(refuse_connection(connection, limits.clone()));
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "accepting a connection failed");
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                }
            },
            // Reap finished connection tasks. A task that panicked took only itself down.
            Some(ended) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = ended
                    && error.is_panic()
                {
                    tracing::error!(%error, "a connection task panicked");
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
                    Err(error) => tracing::warn!(%error, "console control events are unavailable"),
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
    struct Manual(oneshot::Receiver<()>);

    impl ControlEvents for Manual {
        fn stop_requested(self: Box<Self>) -> StopRequested {
            Box::pin(async move {
                self.0.await.map_err(|_| std::io::Error::other("the test dropped the trigger"))
            })
        }
    }

    fn start(
        channel: &Channel,
        idle_exit: Option<Duration>,
        control: Box<dyn ControlEvents>,
    ) -> (SharedHub, JoinHandle<StopReason>) {
        let identity =
            Identity { version: "0.0.0".into(), channel: channel.clone(), pid: std::process::id() };
        let (hub, signals) = Hub::new(identity, Limits::default(), idle_exit);
        let hub = Arc::new(Mutex::new(hub));
        let listener = Listener::bind(channel).expect("bind");
        let task = tokio::spawn(serve(listener, Arc::clone(&hub), signals, control));
        (hub, task)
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
        let (hub, task) = start(&channel, None, Box::new(Manual(fired)));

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
        let (_hub, task) = start(&channel, None, Box::new(Manual(fired)));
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
}
