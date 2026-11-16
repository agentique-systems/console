//! One client's outbound queue (spec §6.5 "Every queue between pseudoterminal and client is
//! bounded, in bytes").
//!
//! An [`Outlet`] is the only way anything reaches a client. The hub queues replies on it; the
//! client's connection task drains it into the transport. Nothing that queues ever waits: a
//! frame is queued with `try_send`, or the client is disconnected ("kicked").
//!
//! * A **stream frame** (a message with request ID 0 that answers no request) that finds the
//!   queue holding [`OutletLimits::stream_frames`] frames, or that would take it past
//!   [`OutletLimits::stream_bytes`], disconnects the client: it does not keep up with its
//!   stream. It reconnects and resubscribes (spec §6.5, §7.4).
//! * A **reply** is never refused for being late or large: the queue keeps [`REPLY_HEADROOM`]
//!   slots that stream frames may not use, and the connection stops reading requests while its
//!   queue is long (`conn`). A reply that finds no room at all (only possible if that rule was
//!   broken) disconnects the client too.
//!
//! Kicking never touches the hub: the outlet is closed and the connection task is woken; that
//! task tears the connection down (with the transport's abort handle) and removes the client's
//! bookkeeping.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use console_protocol::client::pb;
use prost::Message;
use tokio::sync::{Notify, mpsc};

use crate::hub::ConnId;

/// Queue slots kept free for replies beyond [`OutletLimits::stream_frames`]: the requests a
/// connection read before it paused.
pub const REPLY_HEADROOM: usize = 256;

/// The log message of a client that is disconnected because it does not keep up with its
/// stream.
pub const SLOW_CLIENT: &str = "it does not keep up with its event stream";

/// One frame in a client's queue, with its encoded size.
#[derive(Debug)]
pub struct Queued {
    /// The frame.
    pub frame: pb::ServerMessage,
    /// Its encoded length (the frame header not included).
    pub bytes: usize,
}

/// The sizes at which a frame disconnects a client (spec §6.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutletLimits {
    /// Frames a stream frame may find queued.
    pub stream_frames: usize,
    /// Bytes the queue may hold together with a new stream frame.
    pub stream_bytes: usize,
    /// Bytes the queue may hold with any frame, a reply included: one budget per client. A
    /// reply that would pass it means that the client does not read; it is disconnected.
    pub total_bytes: usize,
}

/// The queue of one client. See the module documentation.
#[derive(Debug)]
pub struct Outlet {
    conn: ConnId,
    limits: OutletLimits,
    /// `None` once the client left or was kicked: nothing more is queued, and the writer
    /// ends when it has written what is queued.
    sender: Mutex<Option<mpsc::Sender<Queued>>>,
    /// Encoded bytes queued and not yet taken by the writer.
    queued_bytes: AtomicUsize,
    /// The most bytes that were ever queued at once (for tests and diagnostics).
    peak_bytes: AtomicUsize,
    /// Set when the client is disconnected for not keeping up.
    kicked_flag: AtomicBool,
    /// Wakes the connection task when the client is kicked.
    kicked: Notify,
    /// Wakes the connection task when the queue got shorter.
    drained: Notify,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every critical section below leaves the value consistent.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Outlet {
    /// A new outlet for `conn` that holds at most `limits.stream_frames + REPLY_HEADROOM`
    /// frames, and the receiver its writer drains.
    #[must_use]
    pub fn new(conn: ConnId, limits: OutletLimits) -> (Outlet, mpsc::Receiver<Queued>) {
        let (sender, frames) = mpsc::channel(limits.stream_frames.saturating_add(REPLY_HEADROOM));
        let outlet = Outlet {
            conn,
            limits,
            sender: Mutex::new(Some(sender)),
            queued_bytes: AtomicUsize::new(0),
            peak_bytes: AtomicUsize::new(0),
            kicked_flag: AtomicBool::new(false),
            kicked: Notify::new(),
            drained: Notify::new(),
        };
        (outlet, frames)
    }

    /// The connection this outlet serves.
    #[must_use]
    pub fn conn(&self) -> ConnId {
        self.conn
    }

    /// Frames queued and not yet taken by the writer. `None` once the outlet is closed.
    #[must_use]
    pub fn backlog(&self) -> Option<usize> {
        let sender = locked(&self.sender);
        let sender = sender.as_ref()?;
        Some(sender.max_capacity() - sender.capacity())
    }

    /// Encoded bytes queued and not yet taken by the writer.
    #[must_use]
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::SeqCst)
    }

    /// The most bytes that were queued at any one time.
    #[must_use]
    pub fn peak_bytes(&self) -> usize {
        self.peak_bytes.load(Ordering::SeqCst)
    }

    /// Whether nothing more can be queued: the client left or was kicked.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        locked(&self.sender).is_none()
    }

    /// Whether the client was disconnected for not keeping up.
    #[must_use]
    pub fn was_kicked(&self) -> bool {
        self.kicked_flag.load(Ordering::SeqCst)
    }

    /// Completes when the client is kicked, also when that happened before.
    pub async fn kicked(&self) {
        let notified = self.kicked.notified();
        if self.was_kicked() {
            return;
        }
        notified.await;
    }

    /// Completes when the queue got shorter.
    pub async fn drained(&self) {
        self.drained.notified().await;
    }

    fn queue(&self, frame: pb::ServerMessage, stream: bool) -> bool {
        let bytes = frame.encoded_len();
        let guard = locked(&self.sender);
        let Some(sender) = guard.as_ref() else { return false };
        let queued = self.queued_bytes();
        let over_stream = stream
            && (sender.max_capacity() - sender.capacity() >= self.limits.stream_frames
                || queued.saturating_add(bytes) > self.limits.stream_bytes);
        if over_stream || queued.saturating_add(bytes) > self.limits.total_bytes {
            // `kick` takes the lock itself.
            drop(guard);
            self.kick(SLOW_CLIENT);
            return false;
        }
        // Counted before the writer can take the frame, so the count never goes below zero.
        let now = self.queued_bytes.fetch_add(bytes, Ordering::SeqCst) + bytes;
        self.peak_bytes.fetch_max(now, Ordering::SeqCst);
        let sent = sender.try_send(Queued { frame, bytes });
        // `close` and `kick` take the lock themselves.
        drop(guard);
        match sent {
            Ok(()) => true,
            Err(error) => {
                self.queued_bytes.fetch_sub(bytes, Ordering::SeqCst);
                match error {
                    // The writer has ended: the connection is going away.
                    mpsc::error::TrySendError::Closed(_) => self.close(),
                    mpsc::error::TrySendError::Full(_) => {
                        self.kick("no room for a reply: requests were not held back");
                    }
                }
                false
            }
        }
    }

    /// Queues the reply to a request. `false` when it was not queued: the outlet is closed,
    /// and nobody is there to read it.
    pub fn reply(&self, frame: pb::ServerMessage) -> bool {
        self.queue(frame, false)
    }

    /// Queues a stream frame, or kicks the client when it does not keep up (see the module
    /// documentation). `false` when nothing was queued.
    pub fn stream(&self, frame: pb::ServerMessage) -> bool {
        self.queue(frame, true)
    }

    /// The writer took a frame of `bytes` bytes from the queue.
    pub fn taken(&self, bytes: usize) {
        self.queued_bytes.fetch_sub(bytes, Ordering::SeqCst);
    }

    /// The writer wrote what it took: wakes the connection task, which may be waiting for the
    /// queue to shrink.
    pub fn written(&self) {
        self.drained.notify_one();
    }

    /// Closes the queue: what is queued can still be written, nothing new is added.
    pub fn close(&self) {
        locked(&self.sender).take();
    }

    /// Disconnects the client for not keeping up: closes the queue and wakes the connection
    /// task, which tears the connection down and removes the client's bookkeeping.
    pub fn kick(&self, why: &'static str) {
        let was_open = locked(&self.sender).take().is_some();
        if !self.kicked_flag.swap(true, Ordering::SeqCst) && was_open {
            tracing::warn!(conn = self.conn, why, "client disconnected");
        }
        self.kicked.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use console_protocol::common::{ErrorCode, RemoteError};

    use super::*;

    fn reply(request_id: u64) -> pb::ServerMessage {
        let body = pb::server_message::Body::Done(pb::Done {});
        pb::ServerMessage { request_id, body: Some(body) }
    }

    /// A frame whose size grows with `len`.
    fn sized(request_id: u64, len: usize) -> pb::ServerMessage {
        let error = RemoteError::new(ErrorCode::Internal, "x".repeat(len));
        pb::ServerMessage { request_id, body: Some(pb::server_message::Body::Error(error.into())) }
    }

    fn drain(outlet: &Outlet, receiver: &mut mpsc::Receiver<Queued>) -> Vec<u64> {
        let mut ids = Vec::new();
        while let Ok(queued) = receiver.try_recv() {
            outlet.taken(queued.bytes);
            ids.push(queued.frame.request_id);
        }
        ids
    }

    #[test]
    fn stream_frames_kick_at_the_frame_limit_and_replies_still_fit() {
        let (outlet, mut receiver) = Outlet::new(
            1,
            OutletLimits { stream_frames: 3, stream_bytes: usize::MAX, total_bytes: usize::MAX },
        );
        for _ in 0..3 {
            assert!(outlet.stream(sized(0, 4)));
        }
        assert_eq!(outlet.backlog(), Some(3));
        assert!(outlet.reply(reply(9)), "a reply uses the headroom");
        assert!(!outlet.was_kicked());
        assert!(!outlet.stream(sized(0, 4)), "one stream frame too many");
        assert!(outlet.was_kicked());
        assert!(outlet.is_closed());
        assert!(!outlet.reply(reply(10)), "nothing is queued after a kick");
        assert_eq!(drain(&outlet, &mut receiver), [0, 0, 0, 9], "what was queued stays, in order");
        assert_eq!(outlet.queued_bytes(), 0);
    }

    #[test]
    fn stream_frames_kick_at_the_byte_limit() {
        let one = sized(0, 1000).encoded_len();
        let (outlet, mut receiver) = Outlet::new(
            1,
            OutletLimits { stream_frames: 100, stream_bytes: 3 * one, total_bytes: usize::MAX },
        );
        for _ in 0..3 {
            assert!(outlet.stream(sized(0, 1000)));
        }
        assert_eq!(outlet.queued_bytes(), 3 * one);
        assert!(!outlet.stream(sized(0, 1)), "the bytes would pass the limit");
        assert!(outlet.was_kicked());
        drain(&outlet, &mut receiver);
        assert_eq!(outlet.queued_bytes(), 0);
        assert_eq!(outlet.peak_bytes(), 3 * one);
    }

    #[test]
    fn a_reply_without_room_kicks_and_a_closed_writer_is_not_a_slow_client() {
        let (outlet, _receiver) = Outlet::new(
            1,
            OutletLimits { stream_frames: 0, stream_bytes: 0, total_bytes: usize::MAX },
        );
        for n in 0..REPLY_HEADROOM as u64 {
            assert!(outlet.reply(reply(n + 1)));
        }
        assert!(!outlet.reply(reply(999)));
        assert!(outlet.was_kicked());

        let (outlet, receiver) =
            Outlet::new(2, OutletLimits { stream_frames: 9, stream_bytes: 99, total_bytes: 999 });
        drop(receiver);
        assert!(!outlet.reply(reply(1)), "the writer is gone");
        assert!(outlet.is_closed());
        assert!(!outlet.was_kicked());
    }

    #[tokio::test]
    async fn a_kick_wakes_the_connection_task_also_when_it_came_first() {
        let (outlet, _receiver) =
            Outlet::new(1, OutletLimits { stream_frames: 1, stream_bytes: 9, total_bytes: 99 });
        outlet.kick("test");
        tokio::time::timeout(std::time::Duration::from_secs(5), outlet.kicked())
            .await
            .expect("woken");
    }

    /// Replies count against the client's one byte budget too.
    #[test]
    fn replies_that_pass_the_byte_budget_kick() {
        let one = sized(5, 1000).encoded_len();
        let (outlet, _receiver) = Outlet::new(
            1,
            OutletLimits { stream_frames: 100, stream_bytes: one, total_bytes: 3 * one },
        );
        for _ in 0..3 {
            assert!(outlet.reply(sized(5, 1000)));
        }
        assert!(!outlet.was_kicked());
        assert!(!outlet.reply(sized(5, 1)), "past the budget");
        assert!(outlet.was_kicked());
        assert_eq!(outlet.peak_bytes(), 3 * one);
    }
}
