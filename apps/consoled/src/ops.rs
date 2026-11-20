//! Operation IDs of mutating requests (spec §7.5: "Mutating requests carry an operation ID and
//! are idempotent within 5 minutes, across reconnects").
//!
//! A mutating request carries an [`OperationKey`] chosen by the client
//! (`console_protocol::client::check_request`). The daemon carries such a request out at most
//! once, and a request it does not carry out again is answered all the same. That is what makes
//! "repeat it with the same operation ID" safe for a client that lost its connection before the
//! answer arrived (spec §7.5). The log remembers for [`IDEMPOTENCY_WINDOW`] plus
//! [`IDEMPOTENCY_MARGIN`] (the window below), and a client repeats only while an operation is
//! younger than the window minus the margin, so a repeat delivered late is still recognised.
//! There are two kinds of keys:
//!
//! * **Operation IDs** (16 bytes). The first answer given under an ID (a reply or a typed
//!   error) is remembered for the window, and a request that repeats the ID within
//!   that time is not carried out again but gets the same answer. An ID is bound to the kind of
//!   request it was first used with; the same ID on another kind of request is malformed
//!   (`UNSUPPORTED`).
//! * **Sequenced IDs** (client protocol 2.1, on `input`, `resize`, and `set_pane_state`): a
//!   stream and a counter that grows by one per request of the stream. Per stream the log keeps
//!   only the highest counter carried out, that request's answer and kind, and when it was
//!   carried out, for the window after that. A request with the next counter, or
//!   with any counter on a stream the log does not know, is new. One with the
//!   remembered counter gets the remembered answer and is not carried out (`UNSUPPORTED` if it
//!   is another kind of request). One with a lower counter is not carried out either and is
//!   `UNSUPPORTED`, because its answer is no longer known: a client that repeats requests keeps
//!   at most one of a stream unanswered. One that skips a counter is `UNSUPPORTED` and not
//!   carried out, because a request before it was lost and could never be carried out after
//!   it. The log's memory grows with streams, not requests, so steady typing never fills it.
//!
//! **Bounds.** The log never holds more than [`MAX_OPERATIONS`] operation IDs,
//! [`MAX_STREAMS`] streams, or [`MAX_ANSWER_BYTES`] bytes of remembered answers. An ID or stream
//! younger than the window is never forgotten to make room: a request with a new ID or a new
//! stream that would need more is refused with `QUOTA_EXCEEDED` and carried out nowhere, so
//! the client may try again later. One connection holds at most a quarter of each bound
//! ([`MAX_OPERATIONS_PER_CONNECTION`], [`MAX_STREAMS_PER_CONNECTION`],
//! [`MAX_ANSWER_BYTES_PER_CONNECTION`]), so a single client cannot lock every other client out
//! of mutating requests. The next request of a stream the log holds is never refused for room.
//! A stream counts against the connection that used it last. The log is the daemon's, not a
//! connection's: a client that reconnects finds its IDs and streams (spec §7.5 "across
//! reconnects").
//!
//! The log lives as long as the daemon process and is never persisted. A client that reconnects
//! to another daemon process (another daemon instance ID, spec §7.2) cannot rely on it;
//! `console-client` does not repeat an operation there. For streams this is part of the
//! contract (client protocol 2.1): a stream belongs to one daemon process, whatever becomes of
//! operation IDs.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::mem::Discriminant;
use std::time::Duration;

use console_protocol::client::{
    IDEMPOTENCY_MARGIN, IDEMPOTENCY_WINDOW, OperationId, OperationKey, SequencedId, StreamId, pb,
};
use console_protocol::common::{ErrorCode, RemoteError};
use prost::Message as _;
use tokio::time::Instant;

use crate::hub::ConnId;

/// What a request is: one arm of `ClientMessage.body`.
pub type Request = pb::client_message::Body;
/// What a request is answered with: one arm of `ServerMessage.body`.
pub type Answer = pb::server_message::Body;

/// The most operation IDs the log holds *(tunable)*.
pub const MAX_OPERATIONS: usize = 16 * 1024;
/// The most streams of sequenced IDs the log holds *(tunable)*. A client needs one or a few.
pub const MAX_STREAMS: usize = 4 * 1024;
/// The most bytes of remembered answers the log holds, of IDs and streams together
/// *(tunable)*.
pub const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;
/// The share of [`MAX_OPERATIONS`] one connection may hold.
pub const MAX_OPERATIONS_PER_CONNECTION: usize = MAX_OPERATIONS / 4;
/// The share of [`MAX_STREAMS`] one connection may hold.
pub const MAX_STREAMS_PER_CONNECTION: usize = MAX_STREAMS / 4;
/// The share of [`MAX_ANSWER_BYTES`] one connection may hold.
pub const MAX_ANSWER_BYTES_PER_CONNECTION: usize = MAX_ANSWER_BYTES / 4;

/// Bytes an entry counts beyond the encoded size of its answer: the ID, the bookkeeping.
const ENTRY_OVERHEAD: usize = 64;

#[derive(Debug, Clone)]
struct Entry {
    /// The connection whose request created the ID.
    owner: ConnId,
    kind: Discriminant<Request>,
    answer: Answer,
    /// What the entry counts against the byte bounds.
    bytes: usize,
}

/// What the log keeps of one stream of sequenced IDs.
#[derive(Debug, Clone)]
struct Stream {
    /// The connection that used the stream last.
    owner: ConnId,
    /// The highest counter carried out.
    counter: u64,
    /// The kind of that request.
    kind: Discriminant<Request>,
    /// Its answer.
    answer: Answer,
    /// What the stream counts against the byte bounds.
    bytes: usize,
    /// When the request of `counter` was carried out: the stream's last use.
    used: Instant,
}

/// What [`OperationLog::check`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum Check {
    /// A new ID or the next request of a stream: carry the request out, then
    /// [`OperationLog::remember`] its answer.
    New,
    /// The request was answered before: send this answer again and do nothing else.
    Repeat(Box<Answer>),
}

/// What one connection holds of the log.
#[derive(Debug, Clone, Copy, Default)]
struct Held {
    operations: usize,
    streams: usize,
    bytes: usize,
}

/// The remembered operations of one daemon process, across all its connections.
#[derive(Debug)]
pub struct OperationLog {
    window: Duration,
    entries: HashMap<OperationId, Entry>,
    /// IDs in the order they were remembered, with the time.
    order: VecDeque<(OperationId, Instant)>,
    streams: HashMap<StreamId, Stream>,
    /// Streams by their last use, oldest first.
    by_use: BTreeSet<(Instant, StreamId)>,
    held: HashMap<ConnId, Held>,
    bytes: usize,
}

impl Default for OperationLog {
    fn default() -> Self {
        Self::with_window(IDEMPOTENCY_WINDOW + IDEMPOTENCY_MARGIN)
    }
}

fn unsupported(why: &str) -> RemoteError {
    RemoteError::new(ErrorCode::Unsupported, why)
}

fn quota(why: &str) -> RemoteError {
    RemoteError::new(ErrorCode::QuotaExceeded, why)
}

impl OperationLog {
    /// A log that remembers every ID, and every stream after its last request carried out, for
    /// `window`.
    #[must_use]
    pub fn with_window(window: Duration) -> Self {
        Self {
            window,
            entries: HashMap::new(),
            order: VecDeque::new(),
            streams: HashMap::new(),
            by_use: BTreeSet::new(),
            held: HashMap::new(),
            bytes: 0,
        }
    }

    /// Operation IDs remembered right now.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no operation ID and no stream is remembered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.streams.is_empty()
    }

    /// Streams of sequenced IDs remembered right now.
    #[must_use]
    pub fn stream_count(&self) -> usize {
        self.streams.len()
    }

    /// Bytes of answers remembered right now, of IDs and streams together.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Takes what an ID or a stream counted off the log and its owner's share.
    fn release(&mut self, owner: ConnId, held: Held) {
        self.bytes -= held.bytes;
        if let Some(share) = self.held.get_mut(&owner) {
            share.operations -= held.operations;
            share.streams -= held.streams;
            share.bytes -= held.bytes;
            if share.operations == 0 && share.streams == 0 {
                self.held.remove(&owner);
            }
        }
    }

    /// Adds what an ID or a stream counts to the log and to its owner's share.
    fn take(&mut self, owner: ConnId, held: Held) {
        self.bytes += held.bytes;
        let share = self.held.entry(owner).or_default();
        share.operations += held.operations;
        share.streams += held.streams;
        share.bytes += held.bytes;
    }

    /// Forgets the IDs that are at least the window old and the streams unused for as long.
    fn prune(&mut self, now: Instant) {
        while let Some((id, at)) = self.order.front().copied() {
            if now.saturating_duration_since(at) < self.window {
                break;
            }
            self.order.pop_front();
            if let Some(entry) = self.entries.remove(&id) {
                self.release(entry.owner, Held { operations: 1, streams: 0, bytes: entry.bytes });
            }
        }
        while let Some((used, id)) = self.by_use.first().copied() {
            if now.saturating_duration_since(used) < self.window {
                break;
            }
            self.by_use.pop_first();
            if let Some(stream) = self.streams.remove(&id) {
                self.release(stream.owner, Held { operations: 0, streams: 1, bytes: stream.bytes });
            }
        }
    }

    /// Looks the operation key of a request of connection `conn` up.
    ///
    /// # Errors
    ///
    /// `UNSUPPORTED` for an ID that was used with another kind of request, and for a sequenced
    /// ID that is neither the next of its stream nor its last (see the module documentation).
    /// `QUOTA_EXCEEDED` for a new ID or a new stream when the log, or `conn`'s share of it, is
    /// full of IDs and streams that must still be remembered. Nothing is carried out then.
    pub fn check(
        &mut self,
        conn: ConnId,
        key: OperationKey,
        request: &Request,
    ) -> Result<Check, RemoteError> {
        self.prune(Instant::now());
        match key {
            OperationKey::Unique(id) => self.check_unique(conn, id, request),
            OperationKey::Sequenced(id) => self.check_sequenced(conn, id, request),
        }
    }

    /// What [`OperationLog::check`] would say about `key` now, without forgetting expired
    /// entries first (so an entry the check would forget may still answer `Repeat` here).
    pub fn peek(&self, key: OperationKey, request: &Request) -> Result<Check, RemoteError> {
        match key {
            OperationKey::Unique(id) => self.check_unique(ConnId::MAX, id, request),
            OperationKey::Sequenced(id) => self.check_sequenced(ConnId::MAX, id, request),
        }
    }

    fn check_unique(
        &self,
        conn: ConnId,
        id: OperationId,
        request: &Request,
    ) -> Result<Check, RemoteError> {
        if let Some(entry) = self.entries.get(&id) {
            return if entry.kind == std::mem::discriminant(request) {
                Ok(Check::Repeat(Box::new(entry.answer.clone())))
            } else {
                Err(unsupported("the operation id was already used for another kind of request"))
            };
        }
        let held = self.held.get(&conn).copied().unwrap_or_default();
        if self.entries.len() >= MAX_OPERATIONS || self.bytes >= MAX_ANSWER_BYTES {
            return Err(quota("too many operations in the last minutes; retry later"));
        }
        if held.operations >= MAX_OPERATIONS_PER_CONNECTION
            || held.bytes >= MAX_ANSWER_BYTES_PER_CONNECTION
        {
            return Err(quota(
                "this connection made too many operations in the last minutes; retry later",
            ));
        }
        Ok(Check::New)
    }

    fn check_sequenced(
        &self,
        conn: ConnId,
        id: SequencedId,
        request: &Request,
    ) -> Result<Check, RemoteError> {
        let Some(stream) = self.streams.get(&id.stream) else {
            // A new stream, or one unused for the whole window: any counter starts it.
            let held = self.held.get(&conn).copied().unwrap_or_default();
            if self.streams.len() >= MAX_STREAMS || self.bytes >= MAX_ANSWER_BYTES {
                return Err(quota("too many operation streams in the last minutes; retry later"));
            }
            if held.streams >= MAX_STREAMS_PER_CONNECTION
                || held.bytes >= MAX_ANSWER_BYTES_PER_CONNECTION
            {
                return Err(quota(
                    "this connection opened too many operation streams in the last minutes",
                ));
            }
            return Ok(Check::New);
        };
        match id.counter.cmp(&stream.counter) {
            Ordering::Greater if stream.counter.checked_add(1) == Some(id.counter) => {
                Ok(Check::New)
            }
            Ordering::Greater => Err(unsupported("a sequenced id skipped a counter of its stream")),
            Ordering::Equal if stream.kind == std::mem::discriminant(request) => {
                Ok(Check::Repeat(Box::new(stream.answer.clone())))
            }
            Ordering::Equal => {
                Err(unsupported("the sequenced id was already used for another kind of request"))
            }
            Ordering::Less => Err(unsupported(
                "a repeat of a request before the last one of its stream; at most one request \
                 of a stream may wait for its answer",
            )),
        }
    }

    /// Remembers the answer of a request that was carried out under a new key. An ID that is
    /// remembered already keeps its first answer, and a stream keeps its highest counter.
    pub fn remember(
        &mut self,
        conn: ConnId,
        key: OperationKey,
        request: &Request,
        answer: &Answer,
    ) {
        let encoded = pb::ServerMessage { request_id: 0, body: Some(answer.clone()) }.encoded_len();
        let bytes = encoded + ENTRY_OVERHEAD;
        let kind = std::mem::discriminant(request);
        let now = Instant::now();
        match key {
            OperationKey::Unique(id) => {
                if self.entries.contains_key(&id) {
                    return;
                }
                let entry = Entry { owner: conn, kind, answer: answer.clone(), bytes };
                self.entries.insert(id, entry);
                self.order.push_back((id, now));
                self.take(conn, Held { operations: 1, streams: 0, bytes });
            }
            OperationKey::Sequenced(SequencedId { stream: id, counter }) => {
                if self.streams.get(&id).is_some_and(|stream| stream.counter >= counter) {
                    return;
                }
                if let Some(old) = self.streams.remove(&id) {
                    self.by_use.remove(&(old.used, id));
                    self.release(old.owner, Held { operations: 0, streams: 1, bytes: old.bytes });
                }
                let stream =
                    Stream { owner: conn, counter, kind, answer: answer.clone(), bytes, used: now };
                self.streams.insert(id, stream);
                self.by_use.insert((now, id));
                self.take(conn, Held { operations: 0, streams: 1, bytes });
            }
        }
    }
}

#[cfg(test)]
#[path = "ops_tests.rs"]
mod tests;
