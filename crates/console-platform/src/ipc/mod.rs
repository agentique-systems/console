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
//! * **Elevation.** The listener also reports whether an accepted peer is elevated
//!   ([`Connection::peer_elevation`]); the daemon refuses such a peer unless it is elevated
//!   itself (spec §12.4). On Unix a root peer is let through to be told so, though it is not
//!   the listener's user; on Windows so is a peer of the same user whose token is closed to a
//!   non-elevated listener.
//!
//! Not covered: other processes of the same user (and SYSTEM / root) are inside the trust
//! zone (spec §13.1) and can connect, or bind a free name.
//!
//! * [`Listener`], [`Connection`], [`connect`] — the Tokio transport used by the daemon.
//! * [`AbortHandle`] — ends a connection from outside the tasks that serve it, without
//!   waiting for a peer that neither reads nor closes.
//! * [`FrameReader`], [`FrameWriter`] — length-prefixed protobuf frames over any async stream,
//!   driven by `console-protocol`'s sans-I/O [`FrameCodec`](console_protocol::FrameCodec).
//! * [`blocking`] — the same client side without Tokio types, for the GUI and the CLI.
//! * [`HostEndpoint`], [`Listener::bind_host`], [`connect_host`] — the private endpoint of a
//!   session host (spec §6.3), with the same access control and peer check.
//! * [`CropEndpoint`], [`Listener::bind_crop`], [`blocking::connect_crop`] — a kernel session's
//!   CROP endpoint (spec §9.1, ADR-115): served by its session host under a fresh random name,
//!   with the same access control and peer check; producers connect by the native name the
//!   session's environment gives them.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use console_domain::ids::KernelSessionId;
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

/// The threads a server of these endpoints (the daemon) runs its connections on *(tunable, per
/// platform; ADR-118)*. Windows: two workers, so that one connection's messages are decoded
/// beside another's requests instead of before them (the daemon's live cell during a flood
/// within 1.3-1.8 times idle, M-08 57.7 MB/s; more workers measured slower, every hand-off
/// between threads costs there).
#[cfg(windows)]
pub const SERVER_THREADS: usize = 2;

/// The threads a server of these endpoints (the daemon) runs its connections on *(tunable, per
/// platform; ADR-118)*. Linux and the others: one, everything on it. Two workers cost the
/// daemon's flood on Linux 5-10 % (M-08 median 49.8 against 54.9 MB/s) and left the live cell at
/// 3.9-4.5 times idle.
#[cfg(not(windows))]
pub const SERVER_THREADS: usize = 1;

/// Whether a process runs with administrator rights (spec §12.4: "elevated processes never
/// attach to a non-elevated daemon").
///
/// * Windows: the token's `TokenIsElevated`; a process whose token the listener may not read
///   although it runs as the same user is one of higher integrity, which is an elevated one.
/// * Unix: the effective UID is 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Elevation {
    /// An ordinary process of the user.
    Standard,
    /// A process with administrator rights.
    Elevated,
}

/// The elevation of this process; [`Elevation::Standard`] when the system will not say, which is
/// the safe answer for a daemon that must refuse elevated peers.
#[must_use]
pub fn process_elevation() -> Elevation {
    sys::process_elevation()
}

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

/// The name of one endpoint in the user's namespace: a release channel's (the daemon, spec
/// §7.1) or a session host's ([`HostEndpoint`], spec §6.3). Both are made of `a-z`, `0-9`, and
/// `-` only, so the name is safe inside a pipe name and a file name, and the two kinds never
/// share a name: a channel name has at most 32 characters, a host's has 37.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Label<'a>(&'a str);

impl fmt::Display for Label<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl<'a> From<&'a Channel> for Label<'a> {
    fn from(channel: &'a Channel) -> Self {
        Label(channel.as_str())
    }
}

impl<'a> From<&'a HostEndpoint> for Label<'a> {
    fn from(endpoint: &'a HostEndpoint) -> Self {
        Label(&endpoint.label)
    }
}

impl<'a> From<&'a CropEndpoint> for Label<'a> {
    fn from(endpoint: &'a CropEndpoint) -> Self {
        Label(&endpoint.label)
    }
}

/// The private endpoint of the session host that serves one kernel session (spec §6.3: "one
/// private local endpoint for its daemon"): a named pipe with a user-only DACL and first-instance
/// creation on Windows, a socket in the user's `0700` runtime directory elsewhere, with the peer
/// check of spec §7.1, exactly as for the daemon's endpoint.
///
/// The name is `host-<32 hex digits of the kernel session ID>`: a function of the kernel
/// session alone, so a daemon that knows a kernel session can find its host, and, since kernel
/// session IDs are never reused (spec §2.4), never the name of another host.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostEndpoint {
    kernel_session: KernelSessionId,
    label: String,
}

impl HostEndpoint {
    /// The endpoint of the host of `kernel_session`.
    #[must_use]
    pub fn new(kernel_session: KernelSessionId) -> Self {
        let mut label = String::with_capacity(37);
        label.push_str("host-");
        for byte in kernel_session.to_bytes() {
            // Writing to a `String` cannot fail.
            let _ = fmt::Write::write_fmt(&mut label, format_args!("{byte:02x}"));
        }
        Self { kernel_session, label }
    }

    /// The kernel session whose host serves this endpoint.
    #[must_use]
    pub fn kernel_session(&self) -> KernelSessionId {
        self.kernel_session
    }

    /// The name, `host-<hex>`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.label
    }
}

impl fmt::Display for HostEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

/// A kernel session's CROP endpoint (spec §9.1; ADR-115): served by its session host, with the
/// access control, first-instance creation, and peer check of every Console endpoint (spec
/// §7.1). Its name is `crop-<32 hex digits>` of 16 random bytes the caller draws fresh for each
/// session. The name is not a secret (any process can list `\\.\pipe\`, and the user's own
/// processes the `0700` directory); the session's token is the guard.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CropEndpoint {
    label: String,
}

impl CropEndpoint {
    /// The endpoint named after `random`, 16 bytes from the operating system's cryptographic
    /// random source.
    #[must_use]
    pub fn from_random(random: [u8; 16]) -> Self {
        let mut label = String::with_capacity(37);
        label.push_str("crop-");
        for byte in random {
            // Writing to a `String` cannot fail.
            let _ = fmt::Write::write_fmt(&mut label, format_args!("{byte:02x}"));
        }
        Self { label }
    }

    /// The name, `crop-<hex>`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.label
    }
}

impl fmt::Display for CropEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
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

/// The native name of a session host's endpoint, for diagnostics (see [`endpoint_name`]).
pub fn host_endpoint_name(endpoint: &HostEndpoint) -> Result<String, IpcError> {
    sys::endpoint_name(endpoint)
}

/// The native name of a CROP endpoint: what a kernel session's `CONSOLE_CROP_ENDPOINT` holds
/// (spec §9.1), for [`blocking::connect_crop`].
pub fn crop_endpoint_name(endpoint: &CropEndpoint) -> Result<String, IpcError> {
    sys::endpoint_name(endpoint)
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

    /// Creates a session host's endpoint (spec §6.3), with the same access control,
    /// first-instance creation, and peer check as [`Listener::bind`]. Returns
    /// [`IpcError::AddrInUse`] when a host already serves it.
    ///
    /// Must be called inside a Tokio runtime with I/O enabled.
    pub fn bind_host(endpoint: &HostEndpoint) -> Result<Listener, IpcError> {
        tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
        let expected = sys::Identity::current()?;
        Ok(Listener { inner: sys::Listener::bind(endpoint, expected)? })
    }

    /// Creates a kernel session's CROP endpoint (spec §9.1, ADR-115), with the same access
    /// control, first-instance creation, and peer check as [`Listener::bind`]. Returns
    /// [`IpcError::AddrInUse`] when the name is taken.
    ///
    /// Must be called inside a Tokio runtime with I/O enabled.
    pub fn bind_crop(endpoint: &CropEndpoint) -> Result<Listener, IpcError> {
        tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
        let expected = sys::Identity::current()?;
        Ok(Listener { inner: sys::Listener::bind(endpoint, expected)? })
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
        let (inner, peer_pid, peer_elevation) = self.inner.accept().await?;
        Ok(Connection { inner, peer_pid, peer_elevation: Some(peer_elevation) })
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
    /// Known for connections a [`Listener`] accepted.
    peer_elevation: Option<Elevation>,
}

impl Connection {
    /// Whether the other side runs elevated (spec §12.4), for a connection a [`Listener`]
    /// accepted; `None` for one made by [`connect`], where the server's elevation is not
    /// looked at. A non-elevated daemon refuses [`Elevation::Elevated`] peers.
    #[must_use]
    pub fn peer_elevation(&self) -> Option<Elevation> {
        self.peer_elevation
    }

    /// Process ID of the other side, when the platform reports it. For diagnostics only: the
    /// identity check has already been made, and a PID may be reused after the peer exits.
    #[must_use]
    pub fn peer_pid(&self) -> Option<u32> {
        self.peer_pid
    }

    /// A handle with which the connection can be ended from elsewhere: see [`AbortHandle`].
    ///
    /// # Errors
    ///
    /// The operating system could not give the handle a reference of its own to the
    /// connection (out of handles or descriptors).
    pub fn abort_handle(&self) -> io::Result<AbortHandle> {
        Ok(AbortHandle { inner: sys::AbortHandle::of(&self.inner)? })
    }
}

/// Ends a [`Connection`] without waiting for its peer (spec §6.4: a client that does not
/// read must not hold anything of the daemon's).
///
/// Dropping a `Connection` is a *graceful* close: bytes that were already handed to the
/// transport are still delivered. On Windows that means the pipe handle stays open for as
/// long as a write is in flight, which is until the peer reads or closes; a peer that does
/// neither keeps the handle (and the write's buffer) for good. [`abort`](Self::abort) is the
/// way out: it cancels every read and write in flight on the connection, so that nothing
/// keeps it open, and what was not delivered yet is given up. Use it for a peer that is
/// being disconnected because it does not keep up, never for a normal close.
///
/// The handle owns a reference of its own to the connection (a duplicated handle on Windows,
/// a duplicated descriptor on Linux and macOS): it can never act on anything else, also after
/// the `Connection` is gone and the system has reused its handle value. For the same reason
/// **the connection stays open while an unused handle exists**: the peer reads the end of
/// the stream only when the `Connection` *and* its `AbortHandle`s are dropped (or one was
/// used). Drop the handle with the connection.
#[derive(Debug)]
pub struct AbortHandle {
    inner: sys::AbortHandle,
}

impl AbortHandle {
    /// Cancels the reads and writes in flight on the connection and releases this handle's
    /// reference to it. Reads and writes on the [`Connection`] fail from here on (a read may
    /// also report the end of the stream). Calling it again does nothing. It never blocks.
    ///
    /// Call it when the tasks that use the connection have stopped, or are about to: a
    /// write that is started afterwards is not covered. On Windows the handle of the
    /// `Connection` itself is closed by the runtime's I/O driver when it has processed the
    /// cancellation, so the runtime must run once more.
    pub fn abort(&self) {
        self.inner.abort();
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
    Ok(Connection { inner, peer_pid, peer_elevation: None })
}

/// Connects to a session host's endpoint (spec §6.3), with the same checks and errors as
/// [`connect`]: [`IpcError::NotRunning`] at once when no host serves it.
pub async fn connect_host(endpoint: &HostEndpoint) -> Result<Connection, IpcError> {
    let (inner, peer_pid) = sys::connect(endpoint).await?;
    Ok(Connection { inner, peer_pid, peer_elevation: None })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use console_protocol::{Channel, FrameCodec, pb};
    use prost::Message as _;
    use tokio::time::timeout;

    use super::*;

    /// A channel name no other test or process uses.
    pub(super) fn unique_channel(tag: &str) -> Channel {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Channel::new(format!("u-{tag}-{}-{n}", std::process::id())).expect("valid channel name")
    }

    /// Spec §6.3: a session host's endpoint is named after its kernel session, and never like a
    /// release channel's.
    #[test]
    fn host_endpoints_are_named_after_their_kernel_session() {
        let id = KernelSessionId::new();
        let endpoint = HostEndpoint::new(id);
        assert_eq!(endpoint.kernel_session(), id);
        assert_eq!(endpoint.as_str().len(), 37);
        let hex = endpoint.as_str().strip_prefix("host-").expect("the host- prefix");
        assert!(hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{hex}");
        assert_eq!(HostEndpoint::new(id), endpoint, "a function of the kernel session");
        assert_ne!(HostEndpoint::new(KernelSessionId::new()), endpoint);
        assert!(Channel::new(endpoint.as_str()).is_err(), "longer than any channel name");
        assert!(host_endpoint_name(&endpoint).unwrap().contains(endpoint.as_str()));
    }

    /// Spec §6.3, §7.1: the endpoint of a host has the first-instance creation and peer check
    /// of every endpoint, and a client reaches it by the kernel session alone.
    #[tokio::test]
    async fn a_host_endpoint_is_first_instance_and_reachable() {
        let endpoint = HostEndpoint::new(KernelSessionId::new());
        assert!(matches!(connect_host(&endpoint).await, Err(IpcError::NotRunning)));
        let mut listener = Listener::bind_host(&endpoint).unwrap();
        assert!(matches!(Listener::bind_host(&endpoint), Err(IpcError::AddrInUse)));
        let client = connect_host(&endpoint).await.unwrap();
        let mut server =
            timeout(Duration::from_secs(20), listener.accept()).await.unwrap().unwrap();
        let ping = pb::ServerFrame {
            request_id: 1,
            body: Some(pb::server_frame::Body::Ping(pb::PingResponse { nonce: 2 })),
        };
        FrameWriter::new(&mut server, FrameCodec::new()).write(&ping).await.unwrap();
        let mut reader = FrameReader::new(client, FrameCodec::new());
        let got = timeout(Duration::from_secs(20), reader.read_counted::<pb::ServerFrame>())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, Some((ping.clone(), ping.encoded_len() as u64)));
    }

    #[tokio::test]
    async fn a_crop_endpoint_is_random_first_instance_and_reachable_by_its_name() {
        use std::io::{Read as _, Write as _};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let endpoint = CropEndpoint::from_random([0xab; 16]);
        assert_eq!(endpoint.as_str(), format!("crop-{}", "ab".repeat(16)));
        let endpoint = CropEndpoint::from_random(KernelSessionId::new().to_bytes());
        let name = crop_endpoint_name(&endpoint).unwrap();
        assert!(name.contains(endpoint.as_str()));
        assert!(matches!(blocking::connect_crop(&name), Err(IpcError::NotRunning)));
        let mut listener = Listener::bind_crop(&endpoint).unwrap();
        assert!(matches!(Listener::bind_crop(&endpoint), Err(IpcError::AddrInUse)));
        let client = std::thread::spawn(move || {
            let mut stream = blocking::connect_crop(&name).unwrap();
            stream.write_all(b"ping").unwrap();
            let mut answer = [0u8; 4];
            stream.read_exact(&mut answer).unwrap();
            answer
        });
        let mut server =
            timeout(Duration::from_secs(20), listener.accept()).await.unwrap().unwrap();
        assert_eq!(server.peer_pid(), Some(std::process::id()));
        let mut ping = [0u8; 4];
        server.read_exact(&mut ping).await.unwrap();
        server.write_all(b"pong").await.unwrap();
        assert_eq!(&ping, b"ping");
        let answer = tokio::task::spawn_blocking(move || client.join().unwrap()).await.unwrap();
        assert_eq!(&answer, b"pong");
    }

    #[test]
    fn a_crop_name_that_is_no_local_endpoint_is_refused() {
        for name in ["", "relative/socket", r"\\server\pipe\x", "//server/pipe/x"] {
            assert!(blocking::connect_crop(name).is_err(), "{name:?}");
        }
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

    /// STATUS F-46: a connection whose peer neither reads nor closes is released by its
    /// abort handle. Without it the transport keeps the connection open for as long as a
    /// write is in flight (on Windows: for good), although the `Connection` was dropped.
    #[tokio::test]
    async fn an_aborted_connection_is_released_although_its_peer_never_reads() {
        use std::io::Write as _;
        use tokio::io::AsyncWriteExt as _;

        let step = Duration::from_secs(20);
        let channel = unique_channel("abort");
        let mut listener = Listener::bind(&channel).unwrap();
        // The peer: connected, and it never reads.
        let mut peer = blocking::connect(&channel).unwrap();
        let mut server = timeout(step, listener.accept()).await.unwrap().unwrap();
        let abort = server.abort_handle().unwrap();

        // Write until the transport takes no more: its buffers are full, and on Windows a
        // write is in flight that can only complete when the peer reads.
        let chunk = vec![0x5a_u8; 64 * 1024];
        let mut taken = 0_usize;
        while let Ok(written) = timeout(Duration::from_millis(500), server.write(&chunk)).await {
            taken += written.expect("the peer is connected");
            assert!(taken < 256 << 20, "the transport took {taken} bytes without a reader");
        }
        assert!(taken > 0);

        // Dropping the connection is a graceful close: what was taken is still owed to the
        // peer, so the connection is still open from the peer's side.
        drop(server);
        tokio::time::sleep(Duration::from_millis(100)).await;
        peer.write_all(&[1]).expect("before the abort the connection is still open");

        abort.abort();
        abort.abort(); // A second call does nothing.

        // The peer meets the end of the connection without having read a byte. (The
        // runtime has to run once to see the cancellation, hence the sleeps.)
        let deadline = tokio::time::Instant::now() + step;
        while peer.write_all(&[2]).is_ok() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the connection is still open {step:?} after the abort"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// An abort handle that is never used does not disturb the connection, and the peer
    /// reads the end of the stream once the connection and the handle are both gone.
    #[tokio::test]
    async fn an_unused_abort_handle_leaves_the_connection_alone() {
        use tokio::io::AsyncWriteExt as _;

        let step = Duration::from_secs(20);
        let channel = unique_channel("noabort");
        let mut listener = Listener::bind(&channel).unwrap();
        let client = connect(&channel).await.unwrap();
        let mut server = timeout(step, listener.accept()).await.unwrap().unwrap();
        let abort = server.abort_handle().unwrap();

        let ping = pb::ServerFrame {
            request_id: 7,
            body: Some(pb::server_frame::Body::Ping(pb::PingResponse { nonce: 9 })),
        };
        let mut writer = FrameWriter::new(&mut server, FrameCodec::new());
        writer.write(&ping).await.unwrap();
        server.flush().await.unwrap();
        let mut reader = FrameReader::new(client, FrameCodec::new());
        let got = timeout(step, reader.read::<pb::ServerFrame>()).await.unwrap().unwrap();
        assert_eq!(got, Some(ping));

        drop(server);
        drop(abort);
        let end = timeout(step, reader.read::<pb::ServerFrame>()).await.unwrap();
        assert!(matches!(end, Ok(None)), "expected the end of the stream, got {end:?}");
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
