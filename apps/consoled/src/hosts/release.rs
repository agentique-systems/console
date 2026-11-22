//! The session host of a kernel session that the store records as ended (spec §6.8, §10.4;
//! `docs/protocols/host.md` "End of a session").
//!
//! A host exits once the end of its session is acknowledged. A daemon that stored the host's
//! last reliable message (`kernel_exited`, `spawn_failed`) and died before its acknowledgement
//! reached the host leaves the host waiting, registered, for a daemon that never comes: the next
//! one reconnects only to the sessions its store records as live. [`release`] lets such a host
//! go, and never ends a kernel to do so:
//!
//! * It connects and acknowledges what the store holds. A host whose end the store holds
//!   exits then.
//! * A host that still holds reliable messages the store lacks resends them. They are
//!   acknowledged only once the end of the session is among them; that acknowledgement covers
//!   the messages before it, which the session, final in the store, can no longer take. The
//!   host exits then.
//! * A host that never launched its kernel gets `terminate`, which ends its session.
//! * Any other host is left alone ([`Released::StillRunning`]): its kernel runs, for a session
//!   the daemon recorded as lost on its own judgement. Nothing beyond the store is
//!   acknowledged, so it keeps its output. So is a host whose status contradicts the store
//!   ([`Released::Contradicts`]).

use std::time::Duration;

use console_domain::ids::KernelSessionId;
use console_platform::ipc::IpcError;
use console_protocol::host::{HostCommand, HostEvent};
use tokio::time::{Instant, timeout_at};

use super::connection::{ConnectionError, connect_when_listening};
use super::link::{DaemonIdentity, FromHost};
use super::supervisor::RECONNECT_WINDOW;

/// How long a host has to resend the end of its session, or to exit after `terminate`, before
/// it is left alone *(tunable)*.
pub const RELEASE_GRACE: Duration = Duration::from_secs(2);

/// Logged at `info` when a host was let go, with the kernel session (`kernel_session=`) and how
/// (`how=`, [`Released::as_str`]).
pub const RELEASED: &str = "released the host of an ended kernel session";

/// Logged at `warn` when a host was left alone, with the kernel session (`kernel_session=`) and
/// why (`how=`, [`Released::as_str`]).
pub const LEFT_ALONE: &str = "the host of an ended kernel session is left alone";

/// What [`release`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Released {
    /// The session had ended: the host exited once its end was acknowledged.
    Exited,
    /// The kernel was never launched: the host ended its session on `terminate` and exited.
    NeverLaunched,
    /// No end of the session came within [`RELEASE_GRACE`]: its kernel runs. Left alone.
    StillRunning,
    /// The host has sent fewer messages than the store holds of it. Left alone.
    Contradicts,
}

impl Released {
    /// How it is logged: `exited`, `never-launched`, `still-running`, `contradicts-the-store`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Released::Exited => "exited",
            Released::NeverLaunched => "never-launched",
            Released::StillRunning => "still-running",
            Released::Contradicts => "contradicts-the-store",
        }
    }

    /// Whether the host was let go (rather than left alone).
    #[must_use]
    pub fn let_go(self) -> bool {
        matches!(self, Released::Exited | Released::NeverLaunched)
    }
}

/// Lets the host of `kernel` exit if it can do so without ending a kernel (see the module
/// documentation); `stored` is the last of its reliable messages the store holds.
pub async fn release(
    kernel: KernelSessionId,
    identity: &DaemonIdentity,
    stored: u64,
) -> Result<Released, ConnectionError> {
    release_within(kernel, identity, stored, RELEASE_GRACE).await
}

/// [`release`] with the grace given.
async fn release_within(
    kernel: KernelSessionId,
    identity: &DaemonIdentity,
    stored: u64,
    grace: Duration,
) -> Result<Released, ConnectionError> {
    let mut conn = connect_when_listening(kernel, identity, RECONNECT_WINDOW).await?;
    let status = *conn.status();
    if stored >= status.next_seq {
        return Ok(Released::Contradicts);
    }
    conn.resume(stored).await?;
    if !status.launched {
        conn.send(&HostCommand::Terminate).await?;
    }
    let deadline = Instant::now() + grace;
    loop {
        match timeout_at(deadline, conn.next()).await {
            Ok(Ok(Some(FromHost::Event { seq, event, credit }))) => {
                // Credit returns at once; the host keeps every message until it is acknowledged.
                conn.consumed(credit).await?;
                if matches!(event, HostEvent::KernelExited { .. } | HostEvent::SpawnFailed(_)) {
                    conn.ack(seq).await?;
                }
            }
            // Credit returns at once; the host keeps CROP messages until a daemon acknowledges
            // them (host.md "Rich output (1.3)").
            Ok(Ok(Some(FromHost::Crop { credit, .. }))) => conn.consumed(credit).await?,
            Ok(Ok(Some(_))) => {}
            // The host exited; a frame cut off by its exit is no error here.
            Ok(Ok(None) | Err(ConnectionError::Ipc(IpcError::Closed))) => {
                return Ok(if status.launched {
                    Released::Exited
                } else {
                    Released::NeverLaunched
                });
            }
            Ok(Err(error)) => return Err(error),
            // Dropping the connection acknowledges nothing more: the host keeps its kernel.
            Err(_) => return Ok(Released::StillRunning),
        }
    }
}

#[cfg(test)]
mod tests {
    use console_domain::kernel::{KernelExit, TerminalSize};
    use console_domain::output::{LogicalLine, StyledText};
    use console_domain::time::Timestamp;
    use console_platform::ipc::{
        Connection, FrameReader, FrameWriter, HostEndpoint, IpcError, Listener,
    };
    use console_protocol::Channel;
    use console_protocol::common::codec;
    use console_protocol::common::handshake::{ClientKind, hello};
    use console_protocol::host::pb::daemon_message::Body as DaemonBody;
    use console_protocol::host::pb::host_message::Body as HostBody;
    use console_protocol::host::{HOST_SUPPORTED, HostStatus, OutputStream, pb};
    use tokio::io::{ReadHalf, WriteHalf};

    use super::*;

    /// The host end of a connection that [`release`] makes.
    struct TestHost {
        reader: FrameReader<ReadHalf<Connection>>,
        writer: FrameWriter<WriteHalf<Connection>>,
    }

    impl TestHost {
        /// Accepts the daemon, greets it, and sends its status.
        async fn accept(
            listener: &mut Listener,
            kernel: KernelSessionId,
            launched: bool,
            next_seq: u64,
        ) -> Self {
            let (read, write) = tokio::io::split(listener.accept().await.unwrap());
            let mut host = TestHost {
                reader: FrameReader::new(read, codec()),
                writer: FrameWriter::new(write, codec()),
            };
            let greeting = hello(ClientKind::Host, "test-host", HOST_SUPPORTED, &[]);
            host.send(0, HostBody::Hello(greeting)).await;
            assert!(matches!(host.next().await, Some(DaemonBody::HelloAck(_))));
            let status = HostStatus {
                kernel_session: kernel,
                launched,
                next_seq,
                size: TerminalSize::clamped(80, 24),
                run: None,
                last_input_seq: 0,
            };
            host.send(0, HostBody::Status(pb::HostStatus::from(&status))).await;
            host
        }

        async fn send(&mut self, seq: u64, body: HostBody) {
            self.writer.write(&pb::HostMessage { seq, body: Some(body) }).await.unwrap();
        }

        /// The daemon's next message; `None` once it closed the connection.
        async fn next(&mut self) -> Option<DaemonBody> {
            match self.reader.read::<pb::DaemonMessage>().await {
                Ok(message) => message.and_then(|message| message.body),
                Err(_) => None,
            }
        }

        /// The daemon's next `ack`, after any credit.
        async fn ack(&mut self) -> u64 {
            loop {
                match self.next().await {
                    Some(DaemonBody::Ack(ack)) => return ack.through_seq,
                    Some(DaemonBody::Credit(_)) => {}
                    other => panic!("expected an ack, got {other:?}"),
                }
            }
        }

        /// Everything else the daemon sends until it closes the connection.
        async fn rest(&mut self) -> Vec<DaemonBody> {
            let mut rest = Vec::new();
            while let Some(body) = self.next().await {
                rest.push(body);
            }
            rest
        }

        async fn output(&mut self, seq: u64) {
            let text = StyledText::plain("held").unwrap();
            let output = HostEvent::Output {
                stream: OutputStream::Startup,
                first_line: 0,
                lines: vec![LogicalLine::segment(text, 4, false)],
                at: Timestamp(1),
            };
            self.send(seq, HostBody::from(&output)).await;
        }

        async fn exited(&mut self, seq: u64) {
            let exited = HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(1) };
            self.send(seq, HostBody::from(&exited)).await;
        }
    }

    fn identity() -> DaemonIdentity {
        DaemonIdentity::new("test", Channel::dev())
    }

    /// Nothing but credit: no acknowledgement, no `kill`, no `terminate`.
    fn only_credit(rest: &[DaemonBody]) -> bool {
        rest.iter().all(|body| matches!(body, DaemonBody::Credit(_)))
    }

    /// The store holds the host's `kernel_exited` (seq 2): acknowledging it lets the host exit.
    #[tokio::test]
    async fn a_host_whose_end_is_stored_exits_once_it_is_acknowledged() {
        let kernel = KernelSessionId::new();
        let mut listener = Listener::bind_host(&HostEndpoint::new(kernel)).unwrap();
        let host = tokio::spawn(async move {
            let mut host = TestHost::accept(&mut listener, kernel, true, 3).await;
            assert_eq!(host.ack().await, 2);
            // Everything is acknowledged: the host exits.
        });
        let released = release_within(kernel, &identity(), 2, STEP).await.unwrap();
        assert_eq!(released, Released::Exited);
        host.await.unwrap();
    }

    /// The store lacks the host's last output and its `kernel_exited`: they are resent, and
    /// one acknowledgement through the end lets the host exit.
    #[tokio::test]
    async fn an_end_the_store_lacks_is_acknowledged_with_what_came_before() {
        let kernel = KernelSessionId::new();
        let mut listener = Listener::bind_host(&HostEndpoint::new(kernel)).unwrap();
        let host = tokio::spawn(async move {
            let mut host = TestHost::accept(&mut listener, kernel, true, 4).await;
            assert_eq!(host.ack().await, 1);
            host.output(2).await;
            host.exited(3).await;
            assert_eq!(host.ack().await, 3, "no acknowledgement before the end");
        });
        let released = release_within(kernel, &identity(), 1, STEP).await.unwrap();
        assert_eq!(released, Released::Exited);
        host.await.unwrap();
    }

    /// A host whose kernel still runs (its output comes, its end does not) is left alone: no
    /// `kill`, no `terminate`, and nothing beyond the store is acknowledged.
    #[tokio::test]
    async fn a_host_whose_kernel_still_runs_is_left_alone() {
        let kernel = KernelSessionId::new();
        let mut listener = Listener::bind_host(&HostEndpoint::new(kernel)).unwrap();
        let host = tokio::spawn(async move {
            let mut host = TestHost::accept(&mut listener, kernel, true, 3).await;
            assert_eq!(host.ack().await, 1);
            host.output(2).await;
            let rest = host.rest().await;
            assert!(only_credit(&rest), "{rest:?}");
        });
        let grace = Duration::from_millis(300);
        let released = release_within(kernel, &identity(), 1, grace).await.unwrap();
        assert_eq!(released, Released::StillRunning);
        assert!(!released.let_go());
        host.await.unwrap();
    }

    /// A host that never launched its kernel gets `terminate` and exits.
    #[tokio::test]
    async fn a_host_that_never_launched_is_terminated() {
        let kernel = KernelSessionId::new();
        let mut listener = Listener::bind_host(&HostEndpoint::new(kernel)).unwrap();
        let host = tokio::spawn(async move {
            let mut host = TestHost::accept(&mut listener, kernel, false, 1).await;
            assert_eq!(host.ack().await, 0);
            loop {
                match host.next().await {
                    Some(DaemonBody::Terminate(_)) => break,
                    Some(DaemonBody::Credit(_)) => {}
                    other => panic!("expected terminate, got {other:?}"),
                }
            }
        });
        let released = release_within(kernel, &identity(), 0, STEP).await.unwrap();
        assert_eq!(released, Released::NeverLaunched);
        host.await.unwrap();
    }

    /// A host that has sent less than the store holds is left alone: nothing is acknowledged.
    #[tokio::test]
    async fn a_host_that_contradicts_the_store_is_left_alone() {
        let kernel = KernelSessionId::new();
        let mut listener = Listener::bind_host(&HostEndpoint::new(kernel)).unwrap();
        let host = tokio::spawn(async move {
            let mut host = TestHost::accept(&mut listener, kernel, true, 2).await;
            let rest = host.rest().await;
            assert!(rest.is_empty(), "{rest:?}");
        });
        let released = release_within(kernel, &identity(), 5, STEP).await.unwrap();
        assert_eq!(released, Released::Contradicts);
        host.await.unwrap();
    }

    #[tokio::test]
    async fn no_host_is_an_error() {
        let released = release(KernelSessionId::new(), &identity(), 1).await;
        assert!(
            matches!(
                released,
                Err(ConnectionError::Timeout(_) | ConnectionError::Ipc(IpcError::NotRunning))
            ),
            "{released:?}"
        );
    }

    /// Generous: the machine may be busy.
    const STEP: Duration = Duration::from_secs(20);
}
