//! One client connection: handshake, request loop, and the bounded outbound queue (spec §6.5,
//! §13.2 "protocol validation with typed errors").
//!
//! A connection is two tasks. The *reader* (this module's [`serve_connection`]) decodes
//! frames and hands requests to the [`Hub`](crate::hub::Hub), which queues replies and stream
//! events. The *writer* drains that queue into the transport. The hub never waits for a
//! writer: when a client's queue is full the hub disconnects that client, and this task tears
//! the connection down.
//!
//! Whatever a peer sends, only its own connection is affected:
//!
//! * no complete `Hello` within [`Limits::hello_timeout`]: closed;
//! * a first frame that is not `Hello`, or a `Hello` that cannot be accepted: a typed error,
//!   then closed;
//! * an oversized or undecodable frame, a request without a known body: a typed error, then
//!   closed;
//! * an incomplete frame held for longer than [`Limits::frame_stall_timeout`]: closed. A
//!   connection that sends nothing at all is idle, not stalled, and stays open.
//!
//! The code is generic over the byte stream, so the tests drive it through an in-memory pipe
//! with a paused clock.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use console_platform::ipc::{FrameWriter, IpcError};
use console_protocol::handshake::{accept_hello, hello_ack};
use console_protocol::version::DAEMON_SUPPORTED;
use console_protocol::{AcceptedHello, FrameCodec, FrameError, RemoteError, capability, pb};
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

use crate::hub::{
    ClientLink, ConnId, Identity, Limits, Next, SharedHub, StopReason, error_frame, lock,
};

/// Capabilities this daemon announces in `HelloAck`.
const CAPABILITIES: &[&str] = &[capability::TOY];

/// Smallest amount of free buffer space offered to one transport read.
const READ_CHUNK: usize = 8 * 1024;
/// A buffer that grew beyond this for one large frame is replaced by a small one afterwards,
/// so a single large frame does not pin its size per connection.
const RETAIN_LIMIT: usize = 64 * 1024;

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

    /// Reads the next frame. `Ok(None)` is a clean end of stream at a frame boundary.
    ///
    /// Waits without limit while no byte of a frame has arrived. Once a frame has started,
    /// the whole frame must arrive within `stall`, however the peer spaces its bytes.
    ///
    /// Cancel safe: everything that arrived stays buffered for the next call.
    pub async fn next(&mut self, stall: Duration) -> Result<Option<pb::ClientFrame>, InboundError> {
        loop {
            let held = self.buf.len();
            if let Some(frame) = self.codec.decode::<pb::ClientFrame>(&mut self.buf)? {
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

/// Whether a read error means "the peer is gone": a closed pipe on Windows, a reset socket on
/// Linux and macOS.
fn is_disconnect(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
    )
}

/// Completes when the daemon is stopping.
async fn stopping(stop: &mut watch::Receiver<Option<StopReason>>) {
    // An error means the hub itself is gone, which also only happens at shutdown. The returned
    // guard must not be kept: it holds the watch's lock.
    drop(stop.wait_for(Option::is_some).await);
}

/// Writes one last frame to a connection that is about to be closed. Best effort, bounded.
async fn write_final<W: AsyncWrite + Unpin>(
    writer: &mut FrameWriter<W>,
    frame: &pb::ServerFrame,
    limit: Duration,
) -> bool {
    matches!(timeout(limit, writer.write(frame)).await, Ok(Ok(())))
}

/// The handshake (spec §6.5): the first frame must be a `Hello`, within the time limit, that
/// names a protocol major this daemon serves. Returns `None` when the connection must be
/// closed; a typed error has then been sent where the protocol defines one.
async fn handshake<R, W>(
    inbound: &mut Inbound<R>,
    writer: &mut FrameWriter<W>,
    identity: &Identity,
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
            tracing::debug!(conn, %error, "closing: the first frame is not valid");
            let refusal = error_frame(0, RemoteError::invalid_request(error.to_string()));
            write_final(writer, &refusal, limits.flush_timeout).await;
            return None;
        }
        Ok(Err(error)) => {
            tracing::debug!(conn, %error, "closing: read failed before the handshake");
            return None;
        }
    };

    let request_id = first.request_id;
    let hello = match first.body {
        Some(Request::Hello(hello)) if request_id != 0 => hello,
        _ => {
            tracing::debug!(conn, "closing: the first frame is not a Hello");
            let error = RemoteError::invalid_request(
                "the first frame must be a Hello with a non-zero request_id",
            );
            write_final(writer, &error_frame(request_id, error), limits.flush_timeout).await;
            return None;
        }
    };
    match accept_hello(&hello, DAEMON_SUPPORTED) {
        Ok(accepted) => {
            let ack = hello_ack(
                &accepted,
                &identity.version,
                CAPABILITIES,
                &identity.channel,
                identity.pid,
            );
            let frame = pb::ServerFrame { request_id, body: Some(Reply::HelloAck(ack)) };
            write_final(writer, &frame, limits.flush_timeout).await.then_some(accepted)
        }
        Err(error) => {
            tracing::debug!(conn, %error, "closing: the Hello was refused");
            let refusal = error_frame(request_id, RemoteError::from(error));
            write_final(writer, &refusal, limits.flush_timeout).await;
            None
        }
    }
}

/// Drains a client's outbound queue into the transport. Ends when the hub closes the queue or
/// a write fails.
async fn write_frames<W: AsyncWrite + Unpin>(
    mut writer: FrameWriter<W>,
    mut frames: mpsc::Receiver<pb::ServerFrame>,
    conn: ConnId,
) {
    while let Some(frame) = frames.recv().await {
        match writer.write(&frame).await {
            Ok(()) => {}
            Err(IpcError::Closed) => break,
            Err(error) => {
                tracing::debug!(conn, %error, "closing: write failed");
                break;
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

/// Starts the self-tick timer of a toy resource. The timer belongs to the resource, not to
/// the connection that created it: it runs until the resource is destroyed or the daemon
/// stops (spec §4.5 invariant).
fn start_ticker(hub: &SharedHub, toy: console_domain::ResourceId, period: Duration) {
    let hub = Arc::clone(hub);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval_at(Instant::now() + period, period);
        // A daemon that was suspended or starved must not fire a burst of catch-up ticks.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if !lock(&hub).tick(toy) {
                break;
            }
        }
    });
}

/// Serves one accepted connection until it ends. Never panics on anything a peer sends, and
/// never affects another connection or a resource (spec §4.5 invariant).
pub async fn serve_connection<S>(
    stream: S,
    slot: ConnSlot,
    peer_pid: Option<u32>,
    mut stop: watch::Receiver<Option<StopReason>>,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let conn = slot.id();
    let hub = Arc::clone(&slot.hub);
    let (limits, identity) = {
        let hub = lock(&hub);
        (hub.limits().clone(), hub.identity().clone())
    };
    let (read_half, write_half) = tokio::io::split(stream);
    let mut inbound = Inbound::new(read_half, FrameCodec::new());
    let mut writer = FrameWriter::new(write_half, FrameCodec::new());

    let accepted = tokio::select! {
        accepted = handshake(&mut inbound, &mut writer, &identity, &limits, conn) => accepted,
        () = stopping(&mut stop) => None,
    };
    let Some(accepted) = accepted else { return };
    tracing::info!(
        conn,
        peer_pid,
        kind = ?accepted.client_kind,
        client_version = %accepted.client_version,
        protocol = %accepted.negotiated,
        "client connected"
    );

    let ClientLink { frames, kicked } = lock(&hub).client_joined(conn);
    let mut writer_task = WriterTask(tokio::spawn(write_frames(writer, frames, conn)));

    /// How the request loop ended.
    enum End {
        /// Write what is queued, then close.
        Flush,
        /// Close at once; the writer is still running.
        Abort,
        /// The writer ended by itself.
        WriterDone,
    }

    let end = loop {
        tokio::select! {
            () = kicked.notified() => break End::Abort,
            () = stopping(&mut stop) => break End::Flush,
            _ = &mut writer_task.0 => break End::WriterDone,
            next = inbound.next(limits.frame_stall_timeout) => match next {
                Ok(Some(frame)) => {
                    let next = lock(&hub).handle(conn, frame);
                    match next {
                        Next::Continue => {}
                        Next::StartTicker { toy, period } => start_ticker(&hub, toy, period),
                        Next::Close => break End::Flush,
                    }
                }
                Ok(None) => break End::Abort,
                Err(error @ (InboundError::Frame(_) | InboundError::Stalled)) => {
                    tracing::debug!(conn, %error, "closing: protocol violation");
                    let error = RemoteError::invalid_request(error.to_string());
                    lock(&hub).protocol_error(conn, error);
                    break End::Flush;
                }
                Err(error) => {
                    tracing::debug!(conn, %error, "closing: read failed");
                    break End::Abort;
                }
            }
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
            }
        }
        End::Abort => {
            writer_task.0.abort();
            // Wait for the cancellation, so the transport is closed before the books say so.
            let _ = (&mut writer_task.0).await;
        }
    }
    tracing::info!(conn, "client disconnected");
    drop(slot);
}

/// Refuses a connection that arrived while the daemon is at its connection limit.
pub async fn refuse_connection<S>(stream: S, limits: Limits)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (_read_half, write_half) = tokio::io::split(stream);
    let mut writer = FrameWriter::new(write_half, FrameCodec::new());
    let error = RemoteError::new(
        pb::ErrorCode::QuotaExceeded,
        format!("the daemon already serves {} connections", limits.max_connections),
    );
    write_final(&mut writer, &error_frame(0, error), limits.flush_timeout).await;
}

#[cfg(test)]
mod tests;
