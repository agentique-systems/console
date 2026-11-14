//! Per-user local IPC endpoint (spec §6.5 "Transport", §6.7, §13.2 "IPC").
//!
//! One abstract endpoint per release [`Channel`], with a native implementation per OS:
//!
//! | Platform | Endpoint | Access control | Peer check |
//! |---|---|---|---|
//! | Windows | named pipe `\\.\pipe\console-<channel>-<SID hash>`, first-instance creation, remote clients rejected | DACL: the user's SID and SYSTEM only | client PID → process token → user SID |
//! | Linux | Unix socket in `$XDG_RUNTIME_DIR/console/`; without the variable `/run/user/<uid>/console/` if that exists, else `$XDG_STATE_HOME/console/run/` | directory `0700`, owned by the user, parent not writable by others | `SO_PEERCRED` UID |
//! | macOS | Unix socket in `$TMPDIR/console/` (the per-user temporary directory) | directory `0700`, owned by the user, parent not writable by others | `getpeereid` UID |
//!
//! What each implementation enforces (spec §6.5 "user-private, peer-authenticated, ordered,
//! stream-oriented"):
//!
//! * **Listener side.** [`Listener::accept`] hands out a [`Connection`] only for a peer whose
//!   process token SID (Windows) or socket peer UID (Unix) equals the listener's own. The
//!   Windows check starts from the client's process ID as the spec prescribes; the pipe's
//!   DACL, not that check, is what keeps other users from opening the pipe at all.
//! * **Client side.** [`connect`] and [`blocking::connect`] verify the server the same way
//!   (server process SID, or socket peer UID) and fail with [`IpcError::PeerRejected`]
//!   otherwise. On Unix they also refuse a socket directory that is not private.
//! * **Squatting.** A second listener cannot take a live name: first-instance pipe creation
//!   on Windows, an exclusive lock next to the socket on Unix.
//!
//! Not covered: other processes of the same user (and SYSTEM / root) are inside the trust
//! zone (spec §13.1) and can connect, or bind a free name.
//!
//! * [`Listener`], [`Connection`], [`connect`] — the Tokio transport used by the daemon.
//! * [`FrameReader`], [`FrameWriter`] — length-prefixed protobuf frames over any async stream,
//!   driven by `console-protocol`'s sans-I/O [`FrameCodec`](console_protocol::FrameCodec).
//! * [`blocking`] — the same client side without Tokio types, for the GUI and the CLI.

use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use console_protocol::{Channel, FrameError};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub mod blocking;
mod frame;

#[cfg(unix)]
#[path = "unix.rs"]
mod sys;
#[cfg(windows)]
#[path = "windows.rs"]
mod sys;

pub use frame::{FrameReader, FrameWriter};

/// How long `connect` keeps retrying an endpoint that exists but has no free listening slot
/// before it gives up with [`IpcError::Busy`].
///
/// A named pipe has such a window between one client connecting and the listener creating the
/// next pipe instance; a Unix socket has it when the accept backlog is full.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// First delay between two attempts on a busy endpoint. It doubles up to [`BUSY_RETRY_MAX`].
const BUSY_RETRY_MIN: Duration = Duration::from_millis(1);
/// Longest delay between two attempts on a busy endpoint.
const BUSY_RETRY_MAX: Duration = Duration::from_millis(20);

/// A failure of the local endpoint or of the framing on top of it (spec §6.5).
#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    /// No endpoint exists for the channel: the daemon is not running (spec §6.7 "Start and
    /// discovery"). Returned immediately; `connect` never waits for a daemon to appear.
    #[error("no daemon is listening on this channel")]
    NotRunning,
    /// A live endpoint already exists for the channel, so the name cannot be taken
    /// (spec §13.2: first-instance creation, no squatting).
    #[error("the endpoint is already in use by a live listener")]
    AddrInUse,
    /// The native endpoint name does not fit the platform limit (256 characters for a pipe
    /// name, `sun_path` for a Unix socket). The name is never truncated.
    #[error("endpoint name is {len} bytes; the platform limit is {max}")]
    NameTooLong {
        /// Length of the derived name in bytes.
        len: usize,
        /// Largest length the platform accepts.
        max: usize,
    },
    /// The other side of the connection does not run as the current user, or its identity
    /// could not be established (spec §13.1: same-UID / same-SID peers only).
    #[error("the peer is not the current user")]
    PeerRejected,
    /// The peer closed the connection in the middle of a frame, or before a frame could be
    /// written.
    #[error("the connection was closed by the peer")]
    Closed,
    /// The endpoint exists but accepted no connection within 5 seconds.
    #[error("the endpoint exists but did not accept a connection in time")]
    Busy,
    /// The named directory cannot hold the Unix socket safely (spec §6.5 "Access control"):
    /// the socket directory is not a real directory owned by the current user with mode
    /// `0700`, or its parent is writable by group or others. Such a directory is refused,
    /// never repaired. Never returned on Windows.
    #[error("directory {} is not private to the current user", .0.display())]
    InsecureDirectory(PathBuf),
    /// The environment names no per-user directory for the Unix socket: `TMPDIR` is unset on
    /// macOS, or none of `XDG_RUNTIME_DIR`, `/run/user/<uid>`, `XDG_STATE_HOME`, and `HOME`
    /// is usable on Linux. Never returned on Windows.
    #[error("no per-user runtime directory is available for the socket")]
    NoRuntimeDir,
    /// A framing error. Fatal for the connection: the caller must drop it.
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// Any other operating-system error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Whether a read error means "the peer is gone" rather than a local failure.
///
/// Windows reports a closed pipe as `ERROR_BROKEN_PIPE`; a Unix socket whose peer closed with
/// unread data reports `ECONNRESET`. Both are an end of stream for the frame layer.
fn is_disconnect(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
    )
}

/// Maps a transport write error: a vanished peer becomes [`IpcError::Closed`].
fn write_error(e: io::Error) -> IpcError {
    if is_disconnect(e.kind()) || e.kind() == io::ErrorKind::WriteZero {
        IpcError::Closed
    } else {
        IpcError::Io(e)
    }
}

/// The native endpoint name for `channel` and the current user, for diagnostics: the pipe
/// name on Windows, the socket path on Linux and macOS (spec §6.5 transport table).
///
/// The name is a pure function of the channel and the user (plus `XDG_RUNTIME_DIR` on Linux):
/// it is the same in every process of one user and differs between channels (spec §6.7:
/// stable and preview use separate endpoints). Nothing is created.
pub fn endpoint_name(channel: &Channel) -> Result<String, IpcError> {
    sys::endpoint_name(channel)
}

/// The listening side of a channel's endpoint (spec §6.5). Owned by the daemon.
///
/// While a `Listener` is alive no other process can take the channel's name. Dropping it
/// releases the name.
///
/// On Windows a named pipe exists as long as any of its instances does, so the name stays
/// taken until every [`Connection`] accepted from the listener is closed as well. Handles
/// with I/O in flight are closed by the runtime's I/O driver once it has processed the
/// cancellation, so within one process the release takes effect only after the runtime has
/// run again; a process that exits releases everything at once.
#[derive(Debug)]
pub struct Listener {
    inner: sys::Listener,
}

impl Listener {
    /// Creates the channel's endpoint for the current user.
    ///
    /// Must be called inside a Tokio runtime with I/O enabled.
    ///
    /// * Windows: creates the first instance of the pipe (`FILE_FLAG_FIRST_PIPE_INSTANCE`,
    ///   `PIPE_REJECT_REMOTE_CLIENTS`) with a DACL that grants access to the user's SID and
    ///   SYSTEM only.
    /// * Unix: creates the socket directory with mode `0700` if it is missing, refuses one
    ///   that is not private to the user ([`IpcError::InsecureDirectory`]), replaces a stale
    ///   socket file, and binds the socket.
    ///
    /// Returns [`IpcError::AddrInUse`] when a live endpoint already exists (spec §13.2).
    pub fn bind(channel: &Channel) -> Result<Listener, IpcError> {
        // The endpoint registers with the runtime's I/O driver. Outside a runtime that would
        // panic; report it instead.
        tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
        let expected = sys::Identity::current()?;
        Ok(Listener { inner: sys::Listener::bind(channel, expected)? })
    }

    /// Waits for the next authenticated peer (spec §13.2 "peer identity check").
    ///
    /// Returns only peers that run as the listener's user. A peer that fails the check gets
    /// no [`Connection`]: its connection is closed, nothing it sent reaches a
    /// [`FrameReader`] or any other caller code, and the rejection is logged at `warn`
    /// without payload. `accept` then keeps waiting.
    ///
    /// Cancel safe: dropping the future loses no connection.
    pub async fn accept(&mut self) -> Result<Connection, IpcError> {
        let (inner, peer_pid) = self.inner.accept().await?;
        Ok(Connection { inner, peer_pid })
    }
}

/// One authenticated, ordered byte stream between a client and the daemon (spec §6.5).
///
/// Implements [`AsyncRead`] and [`AsyncWrite`]; use `tokio::io::split` to read and write from
/// two tasks. Dropping it closes the connection; the peer then reads end-of-stream after the
/// bytes already written.
#[derive(Debug)]
pub struct Connection {
    inner: sys::Stream,
    peer_pid: Option<u32>,
}

impl Connection {
    /// Process ID of the other side, when the platform reports it. For diagnostics only: the
    /// identity check has already been made, and a PID may be reused after the peer exits.
    #[must_use]
    pub fn peer_pid(&self) -> Option<u32> {
        self.peer_pid
    }
}

impl AsyncRead for Connection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Connects to the channel's endpoint of the current user (spec §6.5).
///
/// Must be awaited on a Tokio runtime with I/O and time enabled.
///
/// * [`IpcError::NotRunning`] — no endpoint exists. Returned at once.
/// * [`IpcError::PeerRejected`] — the endpoint is not served by the current user (a squatted
///   pipe name, spec §13.2).
/// * [`IpcError::Busy`] — the endpoint exists but accepted nothing for 5 seconds.
pub async fn connect(channel: &Channel) -> Result<Connection, IpcError> {
    let (inner, peer_pid) = sys::connect(channel).await?;
    Ok(Connection { inner, peer_pid })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use console_protocol::{Channel, FrameCodec, pb};
    use tokio::time::timeout;

    use super::*;

    /// A channel name no other test or process uses.
    pub(super) fn unique_channel(tag: &str) -> Channel {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Channel::new(format!("u-{tag}-{}-{n}", std::process::id())).expect("valid channel name")
    }

    #[test]
    fn the_identity_comparison_rejects_another_user() {
        // Spec §13.1: same-UID / same-SID peers only.
        let me = sys::Identity::current().unwrap();
        let again = sys::Identity::current().unwrap();
        let other = sys::Identity::other_for_tests();
        assert!(me.same_user(&again));
        assert!(!me.same_user(&other));
        assert!(!other.same_user(&me));
    }

    /// Spec §13.2 "peer identity check": a peer that fails it is closed without a
    /// `Connection` ever existing for it, and `accept` keeps waiting. A second OS account is
    /// not available to the tests,
    /// so the listener is told to expect another identity; everything else is the real path.
    #[tokio::test]
    async fn a_rejected_peer_is_closed_and_accept_keeps_waiting() {
        let channel = unique_channel("reject");
        let expected = sys::Identity::other_for_tests();
        let mut listener = Listener { inner: sys::Listener::bind(&channel, expected).unwrap() };
        let accept = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

        for _ in 0..3 {
            let client = connect(&channel).await.unwrap();
            let mut reader = FrameReader::new(client, FrameCodec::new());
            let end = timeout(Duration::from_secs(5), reader.read::<pb::ServerFrame>())
                .await
                .expect("a rejected peer must be closed, not left hanging");
            assert!(matches!(end, Ok(None)), "expected end of stream, got {end:?}");
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!accept.is_finished(), "accept must not return a rejected peer");
        accept.abort();
    }
}
