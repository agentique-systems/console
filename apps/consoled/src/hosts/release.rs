//! The session host of a kernel session that the store records as ended (spec §6.8, §10.4;
//! `docs/protocols/host.md` "End of a session").
//!
//! A host exits once the end of its session is acknowledged. A daemon that stored the host's
//! last reliable message (`kernel_exited`, `spawn_failed`) and died before its acknowledgement
//! reached the host leaves the host waiting, registered, for a daemon that never comes: the next
//! one reconnects only to the sessions its store records as live. [`release`] lets such a host
//! go. It connects, acknowledges what the store holds, and then acknowledges every reliable
//! message the host still sends without applying it: the session is final in the store. A
//! host whose session does not end by itself within [`RELEASE_GRACE`] (its kernel still runs,
//! for a session the store records as lost) gets `kill` (`terminate` before a launch), and its
//! last messages are acknowledged the same way, so that it exits.

use std::time::Duration;

use console_domain::ids::KernelSessionId;
use console_platform::ipc::IpcError;
use console_protocol::host::HostCommand;
use tokio::time::{Instant, timeout_at};

use super::connection::{ConnectionError, connect_when_listening};
use super::link::{DaemonIdentity, FromHost};
use super::supervisor::RECONNECT_WINDOW;

/// How long a released host may take to end its session by itself before it gets `kill`
/// *(tunable)*.
pub const RELEASE_GRACE: Duration = Duration::from_secs(2);

/// How long a released host may take to exit after `kill` *(tunable)*: the two steps of spec
/// §6.7 and a margin.
pub const RELEASE_LIMIT: Duration = Duration::from_secs(15);

/// Logged at `info` when a host was released, with the kernel session (`kernel_session=`) and
/// how (`how=ended`: its session had ended; `how=killed`: its kernel still ran).
pub const RELEASED: &str = "released the host of an ended kernel session";

/// How a released host's session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Released {
    /// It had ended: the host exited once everything was acknowledged.
    Ended,
    /// Its kernel still ran and was killed.
    Killed,
}

impl Released {
    /// `ended` or `killed`, as logged.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Released::Ended => "ended",
            Released::Killed => "killed",
        }
    }
}

/// Lets the host of `kernel` exit (see the module documentation); `stored` is the last of its
/// reliable messages the store holds.
pub async fn release(
    kernel: KernelSessionId,
    identity: &DaemonIdentity,
    stored: u64,
) -> Result<Released, ConnectionError> {
    release_within(kernel, identity, stored, RELEASE_GRACE, RELEASE_LIMIT).await
}

/// [`release`] with the grace and the limit given.
async fn release_within(
    kernel: KernelSessionId,
    identity: &DaemonIdentity,
    stored: u64,
    grace: Duration,
    limit: Duration,
) -> Result<Released, ConnectionError> {
    let mut conn = connect_when_listening(kernel, identity, RECONNECT_WINDOW).await?;
    let status = *conn.status();
    // Nothing beyond what the host sent can be acknowledged.
    conn.resume(stored.min(status.next_seq - 1)).await?;
    let mut ended = Released::Ended;
    let mut deadline = Instant::now() + grace;
    loop {
        match timeout_at(deadline, conn.next()).await {
            Ok(Ok(Some(FromHost::Event { seq, credit, .. }))) => {
                conn.ack(seq).await?;
                conn.consumed(credit).await?;
            }
            Ok(Ok(Some(_))) => {}
            // The host exited; a frame cut off by its exit is no error here.
            Ok(Ok(None) | Err(ConnectionError::Ipc(IpcError::Closed))) => return Ok(ended),
            Ok(Err(error)) => return Err(error),
            Err(_) if ended == Released::Ended => {
                let end = if status.launched { HostCommand::Kill } else { HostCommand::Terminate };
                conn.send(&end).await?;
                ended = Released::Killed;
                deadline = Instant::now() + limit;
            }
            Err(_) => return Err(ConnectionError::Timeout(limit)),
        }
    }
}

#[cfg(test)]
mod tests {
    use console_domain::kernel::{KernelExit, TerminalSize};
    use console_domain::time::Timestamp;
    use console_platform::ipc::{
        Connection, FrameReader, FrameWriter, HostEndpoint, IpcError, Listener,
    };
    use console_protocol::Channel;
    use console_protocol::common::codec;
    use console_protocol::common::handshake::{ClientKind, hello};
    use console_protocol::host::pb::daemon_message::Body as DaemonBody;
    use console_protocol::host::pb::host_message::Body as HostBody;
    use console_protocol::host::{HOST_SUPPORTED, HostEvent, HostStatus, pb};
    use tokio::io::{ReadHalf, WriteHalf};

    use super::*;

    /// The host end of a connection that [`release`] makes.
    struct TestHost {
        reader: FrameReader<ReadHalf<Connection>>,
        writer: FrameWriter<WriteHalf<Connection>>,
    }

    impl TestHost {
        /// Accepts the daemon, greets it, and sends its status.
        async fn accept(listener: &mut Listener, kernel: KernelSessionId, next_seq: u64) -> Self {
            let (read, write) = tokio::io::split(listener.accept().await.unwrap());
            let mut host = TestHost {
                reader: FrameReader::new(read, codec()),
                writer: FrameWriter::new(write, codec()),
            };
            let greeting = hello(ClientKind::Host, "test-host", HOST_SUPPORTED, &[]);
            host.send(0, HostBody::Hello(greeting)).await;
            assert!(matches!(host.next().await, DaemonBody::HelloAck(_)));
            let status = HostStatus {
                kernel_session: kernel,
                launched: true,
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

        async fn next(&mut self) -> DaemonBody {
            let message = self.reader.read::<pb::DaemonMessage>().await.unwrap();
            message.and_then(|message| message.body).expect("a message from the daemon")
        }

        /// The daemon's next `ack`, after any credit.
        async fn ack(&mut self) -> u64 {
            loop {
                match self.next().await {
                    DaemonBody::Ack(ack) => return ack.through_seq,
                    DaemonBody::Credit(_) => {}
                    other => panic!("expected an ack, got {other:?}"),
                }
            }
        }

        async fn exited(&mut self, seq: u64) {
            let exited = HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(1) };
            self.send(seq, HostBody::from(&exited)).await;
        }
    }

    fn identity() -> DaemonIdentity {
        DaemonIdentity::new("test", Channel::dev())
    }

    /// The store holds the host's `kernel_exited` (seq 2): acknowledging it lets the host exit.
    #[tokio::test]
    async fn a_host_whose_end_is_stored_exits_once_it_is_acknowledged() {
        let kernel = KernelSessionId::new();
        let mut listener = Listener::bind_host(&HostEndpoint::new(kernel)).unwrap();
        let host = tokio::spawn(async move {
            let mut host = TestHost::accept(&mut listener, kernel, 3).await;
            assert_eq!(host.ack().await, 2);
            // Everything is acknowledged: the host exits.
        });
        let released = release_within(kernel, &identity(), 2, STEP, STEP).await.unwrap();
        assert_eq!(released, Released::Ended);
        host.await.unwrap();
    }

    /// The store holds less than the host sent: what follows is resent and acknowledged, not
    /// applied, and the host exits after its `kernel_exited`.
    #[tokio::test]
    async fn what_the_store_lacks_is_acknowledged_until_the_host_exits() {
        let kernel = KernelSessionId::new();
        let mut listener = Listener::bind_host(&HostEndpoint::new(kernel)).unwrap();
        let host = tokio::spawn(async move {
            let mut host = TestHost::accept(&mut listener, kernel, 3).await;
            assert_eq!(host.ack().await, 1);
            host.exited(2).await;
            assert_eq!(host.ack().await, 2);
        });
        let released = release_within(kernel, &identity(), 1, STEP, STEP).await.unwrap();
        assert_eq!(released, Released::Ended);
        host.await.unwrap();
    }

    /// A host whose kernel still runs gets `kill` after the grace; its `kernel_exited` is
    /// acknowledged and it exits.
    #[tokio::test]
    async fn a_host_whose_kernel_still_runs_is_killed() {
        let kernel = KernelSessionId::new();
        let mut listener = Listener::bind_host(&HostEndpoint::new(kernel)).unwrap();
        let host = tokio::spawn(async move {
            let mut host = TestHost::accept(&mut listener, kernel, 2).await;
            assert_eq!(host.ack().await, 1);
            loop {
                match host.next().await {
                    DaemonBody::Kill(_) => break,
                    DaemonBody::Credit(_) => {}
                    other => panic!("expected kill, got {other:?}"),
                }
            }
            host.exited(2).await;
            assert_eq!(host.ack().await, 2);
        });
        let grace = Duration::from_millis(100);
        let released = release_within(kernel, &identity(), 1, grace, STEP).await.unwrap();
        assert_eq!(released, Released::Killed);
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
