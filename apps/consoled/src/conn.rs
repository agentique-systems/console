//! One client connection: handshake, request loop, and the bounded outbound queue (spec §6.4,
//! §6.5, §7.2, §12.2 "IPC").
//!
//! A connection is two tasks. The *reader* (this module's [`serve_connection`]) decodes
//! frames and hands requests to the [`Hub`](crate::hub::Hub), which queues the answers. The
//! *writer* drains that queue into the transport, several frames per write when several are
//! waiting. The hub never waits for a writer.
//!
//! **Backpressure, in both directions (spec §6.5):**
//!
//! * *Replies.* While a client's queue holds [`Limits::reply_pause_mark`] frames or more, or
//!   [`Limits::reply_pause_bytes`], or the bytes reserved for its replies still being built
//!   reach [`Limits::reply_reserve_bytes`] (`crate::outlet::Outlet::reserved_bytes`), the
//!   reader stops reading requests, and starts again once the writer has brought the queue
//!   down to [`Limits::reply_resume_mark`] and the reservations below their threshold. The
//!   requests wait in the transport, which is what slows the client down. A client is never
//!   disconnected for sending requests quickly, and a client that sends requests without
//!   reading the answers only stalls itself.
//! * *Stream frames.* The serving layer queues a client's stream messages only while its queue
//!   has room, and again when the writer made room (`crate::hub::Hub::pump`), so a slow client
//!   gets coalesced screens or `unsubscribed` instead of a full queue. A client whose queue is
//!   full when another stream frame is due anyway does not keep up; the outlet disconnects it
//!   and this task tears the connection down.
//!
//! Whatever a peer sends, only its own connection is affected (spec §12.2 "IPC: ... typed
//! validation of every message"):
//!
//! * no complete `Hello` within [`Limits::hello_timeout`]: closed;
//! * a first frame that is not `Hello`, or a `Hello` that cannot be accepted: a typed error,
//!   then closed (`INCOMPATIBLE_VERSION` with what this daemon speaks when no protocol major
//!   is shared, spec §7.2; `PERMISSION_DENIED` for a client kind this endpoint does not
//!   serve);
//! * an oversized or undecodable frame, a request without a known body: `UNSUPPORTED`, then
//!   closed;
//! * an incomplete frame held for longer than [`Limits::frame_stall_timeout`]: closed. A
//!   connection that sends nothing at all is idle, not stalled, and stays open. Time during
//!   which the daemon itself was not reading (see above) does not count.
//!
//! Text that comes from a peer never reaches the log as it is: see
//! [`sanitized`](crate::logging::sanitized).
//!
//! The code is generic over the byte stream, so the tests drive it through an in-memory pipe
//! with a paused clock.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use console_platform::ipc::{AbortHandle, Elevation};
use console_protocol::FrameCodec;
use console_protocol::FrameError;
use console_protocol::client::{self, pb};
use console_protocol::common::handshake::{
    AcceptedHello, ClientKind, DaemonBuild, accept_hello, hello_ack, refusal, set_build,
};
use console_protocol::common::{ErrorCode, RemoteError, codec};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

use crate::hub::{
    ClientLink, ConnId, Identity, Limits, Next, SharedHub, StopReason, error_frame, lock,
};
use crate::logging::sanitized;
use crate::outlet::{Outlet, Queued};

/// Capabilities this daemon announces in `HelloAck`: none yet.
pub const CAPABILITIES: &[&str] = &[];

/// Smallest amount of free buffer space offered to one transport read.
const READ_CHUNK: usize = 8 * 1024;
/// A buffer that grew beyond this for one large frame is replaced by a small one afterwards,
/// so a single large frame does not pin its size per connection.
const RETAIN_LIMIT: usize = 64 * 1024;
/// The writer stops adding queued frames to one transport write at this many bytes
/// *(tunable)*: half the endpoint's own buffer, so a batch never needs two round trips.
const WRITE_BATCH_BYTES: usize = 32 * 1024;

/// A connection's place in the hub's books. Dropping it is what "the connection is gone"
/// means to the daemon, on every path: a clean close, an error, a cancelled or panicked task.
#[derive(Debug)]
pub struct ConnSlot {
    hub: SharedHub,
    id: ConnId,
}

impl ConnSlot {
    /// Registers a connection that was just accepted. `None` when the daemon is at its
    /// connection limit.
    pub fn open(hub: &SharedHub) -> Option<ConnSlot> {
        let id = lock(hub).connection_opened()?;
        Some(ConnSlot { hub: Arc::clone(hub), id })
    }

    /// The connection's ID.
    #[must_use]
    pub fn id(&self) -> ConnId {
        self.id
    }
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        lock(&self.hub).connection_closed(self.id);
    }
}

/// Why no further frame can be read from a connection.
#[derive(Debug, thiserror::Error)]
pub enum InboundError {
    /// The frame is larger than the limit or is not a valid message.
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// The peer started a frame and did not finish it in time.
    #[error("an incomplete frame was held for too long")]
    Stalled,
    /// The peer closed the connection inside a frame.
    #[error("the connection was closed inside a frame")]
    Closed,
    /// Any other transport error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Reads client frames and knows whether the peer is in the middle of one.
///
/// This is `console_platform::ipc::FrameReader` plus the one thing that type cannot tell its
/// caller: whether bytes of an unfinished frame are buffered, and since when. The wire format
/// itself stays in `console-protocol`'s [`FrameCodec`].
#[derive(Debug)]
pub struct Inbound<R> {
    inner: R,
    codec: FrameCodec,
    buf: BytesMut,
    /// When the oldest buffered byte of the current incomplete frame arrived.
    partial_since: Option<Instant>,
}

impl<R: AsyncRead + Unpin> Inbound<R> {
    /// Wraps the read side of a connection.
    pub fn new(inner: R, codec: FrameCodec) -> Self {
        Self { inner, codec, buf: BytesMut::new(), partial_since: None }
    }

    /// Starts the time limit of a buffered incomplete frame afresh. Called when the daemon
    /// resumes reading after it paused by its own choice: the peer is not to blame for a
    /// frame the daemon did not finish reading.
    pub fn restart_stall_clock(&mut self) {
        if self.partial_since.is_some() {
            self.partial_since = Some(Instant::now());
        }
    }

    /// Reads the next frame. `Ok(None)` is a clean end of stream at a frame boundary.
    ///
    /// Waits without limit while no byte of a frame has arrived. Once a frame has started,
    /// the whole frame must arrive within `stall`, however the peer spaces its bytes.
    ///
    /// Cancel safe: everything that arrived stays buffered for the next call.
    pub async fn next(
        &mut self,
        stall: Duration,
    ) -> Result<Option<pb::ClientMessage>, InboundError> {
        loop {
            let held = self.buf.len();
            if let Some(frame) = self.codec.decode::<pb::ClientMessage>(&mut self.buf)? {
                // Bytes that are left belong to the next frame; its time starts now.
                self.partial_since = (!self.buf.is_empty()).then(Instant::now);
                if held > RETAIN_LIMIT && self.buf.len() <= RETAIN_LIMIT {
                    self.buf = BytesMut::from(&self.buf[..]);
                }
                return Ok(Some(frame));
            }
            if self.buf.is_empty() {
                self.partial_since = None;
            } else if self.partial_since.is_none() {
                self.partial_since = Some(Instant::now());
            }
            // The codec has reserved room for the rest of a frame whose header is known.
            if self.buf.capacity() - self.buf.len() < READ_CHUNK {
                self.buf.reserve(READ_CHUNK);
            }
            let read = self.inner.read_buf(&mut self.buf);
            let read = match self.partial_since {
                Some(since) => {
                    timeout_at(since + stall, read).await.map_err(|_| InboundError::Stalled)?
                }
                None => read.await,
            };
            let n = match read {
                Ok(n) => n,
                // A vanished peer is an end of stream, not a failure of this daemon.
                Err(error) if is_disconnect(error.kind()) => 0,
                Err(error) => return Err(InboundError::Io(error)),
            };
            if n == 0 {
                return if self.buf.is_empty() { Ok(None) } else { Err(InboundError::Closed) };
            }
        }
    }
}

/// Whether an I/O error means "the peer is gone": a closed pipe on Windows, a reset socket on
/// Linux and macOS.
fn is_disconnect(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::WriteZero
    )
}

/// Writes server frames, any number of them per transport write.
///
/// Frames are encoded into one buffer with `console-protocol`'s [`FrameCodec`] and handed to
/// the transport together, so a burst of replies costs one write, not one per frame.
#[derive(Debug)]
struct Outbound<W> {
    inner: W,
    codec: FrameCodec,
    buf: BytesMut,
}

impl<W: AsyncWrite + Unpin> Outbound<W> {
    fn new(inner: W, codec: FrameCodec) -> Self {
        Self { inner, codec, buf: BytesMut::new() }
    }

    /// Bytes that are encoded and not yet written.
    fn pending(&self) -> usize {
        self.buf.len()
    }

    /// Encodes one frame behind the ones already pending.
    fn push(&mut self, frame: &pb::ServerMessage) -> Result<(), FrameError> {
        self.codec.encode(frame, &mut self.buf)
    }

    /// Writes everything that is pending. If the future is dropped half way, the unwritten
    /// rest stays pending, so the stream never carries a torn frame followed by a new one.
    async fn flush(&mut self) -> io::Result<()> {
        let held = self.buf.len();
        self.inner.write_all_buf(&mut self.buf).await?;
        if held > RETAIN_LIMIT {
            self.buf = BytesMut::new();
        }
        self.inner.flush().await
    }

    /// Writes one last frame to a connection that is about to be closed, or the handshake's
    /// answer. Best effort, bounded by `limit`.
    async fn write_within(&mut self, frame: &pb::ServerMessage, limit: Duration) -> bool {
        self.push(frame).is_ok() && matches!(timeout(limit, self.flush()).await, Ok(Ok(())))
    }
}

/// Completes when the daemon is stopping.
async fn stopping(stop: &mut watch::Receiver<Option<StopReason>>) {
    // An error means the hub itself is gone, which also only happens at shutdown. The returned
    // guard must not be kept: it holds the watch's lock.
    drop(stop.wait_for(Option::is_some).await);
}

/// The handshake (spec §7.2): the first frame must be a `Hello` with a non-zero request ID,
/// within the time limit, of a client kind this endpoint serves and naming a protocol major
/// this daemon serves. Returns `None` when the connection must be closed; a typed error has
/// then been sent where the protocol defines one.
async fn handshake<R, W>(
    inbound: &mut Inbound<R>,
    outbound: &mut Outbound<W>,
    identity: &Identity,
    build: Option<&DaemonBuild>,
    limits: &Limits,
    conn: ConnId,
) -> Option<AcceptedHello>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let hello_timeout = limits.hello_timeout;
    let first = match timeout(hello_timeout, inbound.next(hello_timeout)).await {
        Ok(Ok(Some(frame))) => frame,
        Ok(Ok(None)) => return None,
        Err(_) | Ok(Err(InboundError::Stalled)) => {
            tracing::debug!(conn, "closing: no Hello within the time limit");
            return None;
        }
        Ok(Err(InboundError::Frame(error))) => {
            tracing::debug!(conn, error = %sanitized(&error), "closing: the first frame is not valid");
            let refusal =
                error_frame(0, RemoteError::new(ErrorCode::Unsupported, error.to_string()));
            outbound.write_within(&refusal, limits.flush_timeout).await;
            return None;
        }
        Ok(Err(error)) => {
            tracing::debug!(conn, error = %sanitized(&error), "closing: read failed before the handshake");
            return None;
        }
    };

    let request_id = first.request_id;
    let hello = match first.body {
        Some(pb::client_message::Body::Hello(hello)) if request_id != 0 => hello,
        _ => {
            tracing::debug!(conn, "closing: the first frame is not a Hello");
            let error = RemoteError::new(
                ErrorCode::Unsupported,
                "the first frame must be a Hello with a non-zero request_id",
            );
            outbound.write_within(&error_frame(request_id, error), limits.flush_timeout).await;
            return None;
        }
    };
    match accept_hello(&hello, client::DAEMON_SUPPORTED, client::ACCEPTED_KINDS) {
        Ok(accepted) => {
            let mut ack = hello_ack(
                &accepted,
                &identity.version,
                CAPABILITIES,
                &identity.channel,
                identity.instance,
            );
            // The build the daemon runs from (client 2.3; an earlier minor ignores it).
            set_build(&mut ack, build);
            let body = pb::server_message::Body::HelloAck(ack);
            let frame = pb::ServerMessage { request_id, body: Some(body) };
            outbound.write_within(&frame, limits.flush_timeout).await.then_some(accepted)
        }
        Err(error) => {
            tracing::debug!(conn, error = %sanitized(&error), "closing: the Hello was refused");
            let answer = refusal(&error, client::DAEMON_SUPPORTED, &identity.version);
            outbound.write_within(&error_frame(request_id, answer), limits.flush_timeout).await;
            None
        }
    }
}

/// Drains a client's outbound queue into the transport: everything that is queued when the
/// writer gets its turn goes out in one write (up to [`WRITE_BATCH_BYTES`]). After each write
/// it tells the reader, which may be waiting for the queue to shrink. Ends when the hub closes
/// the queue or a write fails.
async fn write_frames<W: AsyncWrite + Unpin>(
    mut outbound: Outbound<W>,
    mut frames: mpsc::Receiver<Queued>,
    outlet: Arc<Outlet>,
    conn: ConnId,
) {
    while let Some(first) = frames.recv().await {
        let mut next = Some(first);
        while let Some(queued) = next {
            outlet.taken(&queued);
            if let Err(error) = outbound.push(&queued.frame) {
                // Only a message larger than the frame limit; the daemon builds none.
                tracing::error!(conn, error = %sanitized(&error), "closing: a frame cannot be encoded");
                return;
            }
            next =
                if outbound.pending() < WRITE_BATCH_BYTES { frames.try_recv().ok() } else { None };
        }
        let written = outbound.flush().await;
        outlet.written();
        match written {
            Ok(()) => {}
            Err(error) if is_disconnect(error.kind()) => return,
            Err(error) => {
                tracing::debug!(conn, error = %sanitized(&error), "closing: write failed");
                return;
            }
        }
    }
}

/// Aborts the writer task when the reader task ends in any way, including cancellation.
struct WriterTask(JoinHandle<()>);

impl Drop for WriterTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Serves one accepted connection until it ends. Never panics on anything a peer sends, and
/// never affects another connection or the daemon's state (spec §3.10 invariant, §7.5).
///
/// `abort` ends the transport at once when the client is disconnected for not keeping up, or
/// when what is queued for it cannot be written within the flush timeout: a peer that neither
/// reads nor closes then keeps nothing of the daemon's.
pub async fn serve_connection<S>(
    stream: S,
    slot: ConnSlot,
    peer_pid: Option<u32>,
    abort: Option<AbortHandle>,
    mut stop: watch::Receiver<Option<StopReason>>,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let conn = slot.id();
    let hub = Arc::clone(&slot.hub);
    let (limits, identity, build) = {
        let hub = lock(&hub);
        (hub.limits().clone(), hub.identity().clone(), hub.daemon_build().cloned())
    };
    let (read_half, write_half) = tokio::io::split(stream);
    let mut inbound = Inbound::new(read_half, codec());
    let mut outbound = Outbound::new(write_half, codec());

    let accepted = tokio::select! {
        accepted = handshake(&mut inbound, &mut outbound, &identity, build.as_ref(), &limits, conn) => accepted,
        () = stopping(&mut stop) => None,
    };
    let Some(accepted) = accepted else { return };
    tracing::info!(
        conn,
        peer_pid,
        kind = ?accepted.client_kind,
        client_version = %sanitized(&accepted.client_version),
        protocol = %accepted.negotiated,
        "client connected"
    );

    let ClientLink { frames, outlet } = lock(&hub).client_joined(conn, accepted.negotiated);
    let mut writer_task =
        WriterTask(tokio::spawn(write_frames(outbound, frames, Arc::clone(&outlet), conn)));
    if accepted.client_kind == ClientKind::Gui {
        tokio::select! {
            () = first_run(&hub) => {}
            () = stopping(&mut stop) => {}
        }
    }

    /// How the request loop ended.
    enum End {
        /// Write what is queued, then close.
        Flush,
        /// Close at once; the writer is still running.
        Abort,
        /// The writer ended by itself.
        WriterDone,
    }

    // Whether requests are being held back until the writer has caught up.
    let mut paused = false;
    let end = loop {
        let Some(frames) = outlet.backlog() else {
            // No longer a client: the hub or the outlet disconnected it.
            break End::Abort;
        };
        let (bytes, reserved) = (outlet.queued_bytes(), outlet.reserved_bytes());
        if paused {
            if limits.may_resume(frames, bytes, reserved) {
                paused = false;
                inbound.restart_stall_clock();
            }
        } else {
            paused = limits.should_pause(frames, bytes, reserved);
        }
        tokio::select! {
            () = outlet.kicked() => break End::Abort,
            () = stopping(&mut stop) => break End::Flush,
            _ = &mut writer_task.0 => break End::WriterDone,
            // The writer made room: the client's next stream messages follow (the serving
            // layer pulls them only while its queue has room, `crate::hub::Hub::pump`), and a
            // held-back connection may read requests again.
            () = outlet.drained() => lock(&hub).pump(conn),
            next = inbound.next(limits.frame_stall_timeout), if !paused => match next {
                Ok(Some(frame)) => {
                    // A request that plans no store work (a keystroke, `Hub::needs_store_slot`)
                    // is handled at once, in the same hold of the lock as the check, so it
                    // never waits behind store jobs.
                    let frame = {
                        let mut held = lock(&hub);
                        if held.needs_store_slot(&frame) {
                            frame
                        } else {
                            match held.handle(conn, frame, None) {
                                Next::Continue => continue,
                                Next::Close => break End::Flush,
                            }
                        }
                    };
                    // A place in the store's queue first, outside the lock: a change is
                    // planned only once it can be queued (`crate::storage`).
                    let store = lock(&hub).store();
                    let permit = match store {
                        Some(store) => tokio::select! {
                            permit = store.reserve() => match permit {
                                Ok(permit) => Some(permit),
                                Err(_) => break End::Flush,
                            },
                            () = outlet.kicked() => break End::Abort,
                            () = stopping(&mut stop) => break End::Flush,
                        },
                        None => None,
                    };
                    let next = lock(&hub).handle(conn, frame, permit);
                    match next {
                        Next::Continue => {}
                        Next::Close => break End::Flush,
                    }
                }
                Ok(None) => break End::Abort,
                Err(error @ (InboundError::Frame(_) | InboundError::Stalled)) => {
                    tracing::debug!(conn, error = %sanitized(&error), "closing: protocol violation");
                    let error = RemoteError::new(ErrorCode::Unsupported, error.to_string());
                    lock(&hub).protocol_error(conn, error);
                    break End::Flush;
                }
                Err(error) => {
                    tracing::debug!(conn, error = %sanitized(&error), "closing: read failed");
                    break End::Abort;
                }
            }
        }
    };

    // Ends the transport without waiting for the peer: its writes in flight are cancelled.
    let abort_transport = || {
        if let Some(abort) = &abort {
            abort.abort();
        }
    };
    match end {
        End::WriterDone => {}
        End::Flush => {
            // Closing the queue lets the writer finish what is queued and end by itself.
            lock(&hub).client_left(conn);
            if timeout(limits.flush_timeout, &mut writer_task.0).await.is_err() {
                writer_task.0.abort();
                let _ = (&mut writer_task.0).await;
                abort_transport();
            }
        }
        End::Abort => {
            writer_task.0.abort();
            // Wait for the cancellation, so the transport is closed before the books say so.
            let _ = (&mut writer_task.0).await;
            if outlet.was_kicked() {
                abort_transport();
            }
        }
    }
    tracing::info!(conn, "client disconnected");
    drop(slot);
    drop(abort);
}

/// The first run (spec Scenario A): when a GUI connects to a daemon whose store holds no
/// workspace, the profiles of this machine are detected (off the runtime thread: detection
/// reads files and the registry) and the default workspace is created
/// (`crate::notebook::first_run`).
async fn first_run(hub: &SharedHub) {
    if !lock(hub).needs_first_run() {
        return;
    }
    let Ok(detection) = tokio::task::spawn_blocking(console_platform::profiles::detect).await
    else {
        return;
    };
    let Some(store) = lock(hub).store() else { return };
    let Ok(permit) = store.reserve().await else { return };
    let mut hub = lock(hub);
    // Another GUI may have been first meanwhile; the notebook checks again.
    if hub.needs_first_run() {
        tracing::info!(
            profiles = detection.profiles.len(),
            "first run: creating the default workspace"
        );
        hub.first_run(&detection, permit);
    }
}

/// Refuses a connection that arrived while the daemon is at its connection limit: one
/// `QUOTA_EXCEEDED` error, then the close.
pub async fn refuse_connection<S>(stream: S, limits: Limits)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (_read_half, write_half) = tokio::io::split(stream);
    let mut outbound = Outbound::new(write_half, codec());
    let error = RemoteError::new(
        ErrorCode::QuotaExceeded,
        format!("the daemon already serves {} connections", limits.max_connections),
    );
    outbound.write_within(&error_frame(0, error), limits.flush_timeout).await;
}

/// The refusal of a peer that runs elevated while this daemon does not (spec §12.4: "elevated
/// processes never attach to a non-elevated daemon"); `None` when the peer may be served. A
/// peer whose elevation is not known (a connection not made by an accepted peer) is not
/// refused here.
#[must_use]
pub fn elevation_refusal(daemon: Elevation, peer: Option<Elevation>) -> Option<RemoteError> {
    (daemon == Elevation::Standard && peer == Some(Elevation::Elevated)).then(|| {
        RemoteError::new(
            ErrorCode::PermissionDenied,
            "Console's daemon runs without administrator rights, so an elevated program              cannot attach to it. Start Console again from a terminal that is not elevated.",
        )
    })
}

/// Refuses an elevated peer ([`elevation_refusal`]): its `Hello` is answered with `error`
/// (so the client shows it as the answer to its handshake), then the connection is closed.
/// Nothing else the peer sends is read.
pub async fn refuse_elevated<S>(stream: S, limits: Limits, error: RemoteError)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read_half, write_half) = tokio::io::split(stream);
    let mut inbound = Inbound::new(read_half, codec());
    let mut outbound = Outbound::new(write_half, codec());
    let wait = limits.hello_timeout;
    let request_id = match timeout(wait, inbound.next(wait)).await {
        Ok(Ok(Some(first))) => first.request_id,
        _ => 0,
    };
    outbound.write_within(&error_frame(request_id, error), limits.flush_timeout).await;
}

#[cfg(test)]
mod tests;
