//! The ordered stream of a connection, and input that does not wait (spec §6.3, §6.4, §6.5).
//!
//! # The ordered stream
//!
//! A document model applies what the daemon sends **in the order the daemon sent it**: a
//! delta that follows a subscribe reply on the wire must not be applied before it, and a row
//! response is valid exactly between the deltas it was sent between (contract C-1.2). So
//! everything a document model consumes goes through **one queue**, filled by the
//! connection's reader thread in the order the frames arrived:
//!
//! * the stream frames `SessionEvent` and `DocumentDelta` (and only here: the receivers of
//!   [`Client::events`] do not get them), and
//! * the replies to the requests made through [`StreamRequests`]: every page of a subscribe
//!   reply, row responses, window responses, each **with its request**.
//!
//! **The ordering rule.** Every item of the stream is queued by the one thread that reads the
//! connection, at the moment its frame is read, so items are in the order of their frames on
//! the wire. Nothing is held back or reordered: a delta that follows a page, a row answer or
//! a window answer on the wire is never delivered before it.
//!
//! [`Client::open_stream`] returns the two halves: [`StreamRequests`] sends, [`OrderedStream`]
//! receives. Requests made any other way ([`Client::request`], the blocking calls) are not
//! part of the stream.
//!
//! ## Replies of several frames
//!
//! The daemon may split a snapshot into pages under one request id and may start it over
//! (page 0 again). The pages are handed on one by one, as [`StreamItem::Subscribed`], and not
//! collected into one reply, for three reasons: the document model checks and installs pages
//! itself and bounds what it holds by its own limits, so a second copy here would double the
//! memory of the largest message there is; a snapshot that is started over costs nothing
//! here; and the deltas that follow the last page are in the same queue behind it, which is
//! the ordering the model needs.
//!
//! A subscribe request stays routable after its last page. The daemon may send a new
//! snapshot to a subscriber that has already gone live (a resync: page 0 under the id of the
//! original subscribe request, contract C-1.4); it arrives as `Subscribed` items like any
//! snapshot. After the last page, pages other than page 0 are dropped and counted. A subscribe
//! request ends when a newer subscribe request or an unsubscribe for the same document has
//! been sent (it gets nothing further), with an error or a timeout while a page is due
//! ([`StreamItem::SubscribeFailed`]), or with the stream.
//!
//! ## Every request is settled once
//!
//! Each other request [`StreamRequests`] accepted gets exactly one final item: its answer, a
//! `…Failed` item (the daemon's error, an answer that could not be used, or no answer within
//! the request timeout of 30 s), or the end of the stream, which settles all of them.
//!
//! ## A consumer that falls behind
//!
//! The reader thread never waits for the consumer (the daemon must always be read, see the
//! crate documentation), so when the next item does not fit, the stream **ends** there with
//! [`StreamEnd::Lagged`]: the consumer receives what was queued, in order, then the end, and
//! never a stream with a hole in it. Its requests fail with [`ClientError::StreamClosed`].
//!
//! The bounds and what the GUI's connection worker must do are in the crate documentation.
//!
//! # Input that does not wait
//!
//! [`Client::send_input`] writes the input and returns; the daemon's answer (the input's
//! sequence number, or an error such as a full queue) arrives on [`Client::input_replies`].
//! Inputs reach the daemon in the order of the calls. At most [`MAX_OUTSTANDING_INPUTS`]
//! inputs may be outstanding (sent, and their reply not yet taken from the receiver); the
//! next call fails with [`ClientError::InputBacklog`] and sends nothing. No input is dropped
//! silently and no queue grows without bound.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use console_domain::{DocumentId, ResourceId};
use console_protocol::{RemoteError, pb};
use pb::client_frame::Body as Request;

use crate::client::{Client, DisconnectReason, Shared, lock};
use crate::error::ClientError;
use crate::queue::Queue;
use crate::route::StreamRequest;
use crate::session::{OperationId, SessionInfo, input_request};

/// Items an [`OrderedStream`] buffers *(tunable)*.
pub const STREAM_QUEUE_ITEMS: usize = 4096;

/// Memory an [`OrderedStream`] buffers, as an estimate of the decoded items: the size of
/// each frame on the wire plus the arrays of its repeated fields *(tunable)*. See the
/// [crate documentation](crate), "Bounds".
pub const STREAM_QUEUE_BYTES: usize = 64 * 1024 * 1024;

/// Requests of one [`StreamRequests`] that may be unanswered at the same time *(tunable)*.
pub const MAX_STREAM_REQUESTS: usize = 1024;

/// Inputs sent with [`Client::send_input`] that may be outstanding at the same time: sent,
/// and their reply not yet taken from [`InputReplies`] *(tunable)*.
pub const MAX_OUTSTANDING_INPUTS: usize = 1024;

/// Most blocks a client takes in one page of a subscribe reply *(tunable)*. A daemon splits
/// a snapshot into frames of about 64 KiB, a few hundred blocks each.
pub const MAX_PAGE_BLOCKS: usize = 16 * 1024;

/// Most ops a client takes in one `DocumentDelta` *(tunable)*.
pub const MAX_DELTA_OPS: usize = 16 * 1024;

/// Why a request got no usable answer, where the answer is delivered and not returned
/// ([`StreamItem`], [`InputReply`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Failure {
    /// The daemon answered with a typed error (spec §6.5 "Errors").
    #[error("the daemon refused the request: {0}")]
    Remote(RemoteError),
    /// The daemon did not answer within the request timeout. An answer that arrives later is
    /// dropped.
    #[error("no reply from the daemon within {0:?}")]
    Timeout(Duration),
    /// The daemon answered with a reply of another kind than the request asks for, or with
    /// one this build cannot read.
    #[error("the daemon sent an unexpected reply")]
    UnexpectedReply,
    /// The answer holds a longer list than the client takes, or more than was asked for. It
    /// was dropped.
    #[error("the daemon's reply exceeds the client's limits")]
    Oversized,
}

/// One item of an [`OrderedStream`]. Items arrive in the order the daemon sent their frames.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum StreamItem {
    /// The answer to [`StreamRequests::session_subscribe`]: every session the daemon has.
    /// [`StreamItem::Session`] items for later changes follow.
    Sessions(Vec<SessionInfo>),
    /// The session subscription was refused or got no usable answer.
    SessionsFailed(Failure),
    /// A session's state, size, title, working directory or modes changed (the wire's
    /// `SessionEvent`). The description replaces the one the consumer holds for the session.
    Session(Box<SessionInfo>),
    /// A subscribe reply, or one page of it, for
    /// `DocumentView::apply_subscribe`. Pages of one request arrive in the daemon's order;
    /// `page.page == 0` after other pages is the daemon starting the snapshot over, or, after
    /// the last page, a new snapshot for a live subscription (a resync).
    Subscribed {
        /// The request as it was sent.
        request: pb::DocumentSubscribeRequest,
        /// The reply, or one page of it. The last one has `more == false`.
        page: pb::DocumentSubscribeResponse,
    },
    /// A subscribe request was refused, got no usable answer, or got no page within the
    /// request timeout while one was due; no page of it follows. Subscribe again.
    SubscribeFailed {
        /// The request as it was sent.
        request: pb::DocumentSubscribeRequest,
        /// Why.
        failure: Failure,
    },
    /// One frame of the delta stream, for `DocumentView::apply_delta`.
    Delta(pb::DocumentDelta),
    /// The answer to a row request, for `DocumentView::apply_rows`.
    Rows {
        /// The request as it was sent.
        request: pb::BlockRowsRequest,
        /// The daemon's answer; at most `request.max_rows` rows.
        response: pb::BlockRowsResponse,
    },
    /// A row request was refused or got no usable answer, for `DocumentView::fetch_failed`.
    RowsFailed {
        /// The request as it was sent.
        request: pb::BlockRowsRequest,
        /// Why.
        failure: Failure,
    },
    /// The answer to a window request, for `DocumentView::apply_window_response`: the window
    /// and the width in effect from this place in the stream on.
    Window {
        /// The request as it was sent.
        request: pb::DocumentSetWindowRequest,
        /// The values in effect after the daemon applied its limits.
        response: pb::DocumentSetWindowResponse,
    },
    /// A window request was refused or got no usable answer.
    WindowFailed {
        /// The request as it was sent.
        request: pb::DocumentSetWindowRequest,
        /// Why.
        failure: Failure,
    },
    /// The daemon has ended this connection's subscription to a document: no delta of it
    /// follows.
    Unsubscribed {
        /// The document.
        document: DocumentId,
    },
    /// An unsubscribe request was refused or got no usable answer.
    UnsubscribeFailed {
        /// The document.
        document: DocumentId,
        /// Why.
        failure: Failure,
    },
}

/// Why an [`OrderedStream`] ended. Every request made through its [`StreamRequests`] that had
/// no answer yet is void: no item for it arrives anywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEnd {
    /// The consumer fell behind the daemon by more than the stream buffers. Open a new stream
    /// and subscribe again from the last sequence number that was applied.
    Lagged,
    /// [`Client::open_stream`] was called again; the new stream took over.
    Replaced,
    /// The connection ended.
    Disconnected(DisconnectReason),
}

pub(crate) type StreamQueue = Queue<StreamItem, StreamEnd>;

/// The receiving half of a connection's ordered stream; see the [crate documentation](crate).
///
/// It does not keep the connection open: when the last [`Client`] and [`StreamRequests`] are
/// gone, the connection closes and the stream ends with [`StreamEnd::Disconnected`]. Dropping
/// the stream ends it for its [`StreamRequests`]; the daemon's subscriptions stay until they
/// are unsubscribed or the connection closes, and what they send is dropped and counted.
#[derive(Debug)]
pub struct OrderedStream {
    queue: Arc<StreamQueue>,
    shared: Arc<Shared>,
    generation: u64,
}

impl OrderedStream {
    pub(crate) fn new(queue: Arc<StreamQueue>, shared: Arc<Shared>, generation: u64) -> Self {
        Self { queue, shared, generation }
    }

    /// The next item, waiting for it. After the stream has ended and its buffer is empty,
    /// every call returns the end.
    pub fn recv(&self) -> Result<StreamItem, StreamEnd> {
        self.queue.recv()
    }

    /// The next item if one arrives within `wait`; `Ok(None)` when none did.
    pub fn recv_timeout(&self, wait: Duration) -> Result<Option<StreamItem>, StreamEnd> {
        self.queue.recv_timeout(wait)
    }

    /// The next item if one is buffered; `Ok(None)` when none is. Never waits.
    pub fn try_recv(&self) -> Result<Option<StreamItem>, StreamEnd> {
        self.queue.try_recv()
    }

    /// How many items are buffered.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.queue.len()
    }
}

impl Drop for OrderedStream {
    fn drop(&mut self) {
        lock(&self.shared.router).drop_stream(self.generation);
    }
}

/// The sending half of a connection's ordered stream: requests whose answers arrive on the
/// [`OrderedStream`] it was opened with, in their place among the deltas; see the
/// [crate documentation](crate).
///
/// No call waits for an answer. A call returns when the request has been handed to the
/// transport, which takes it at once unless the daemon has stopped reading (then the
/// connection ends within the write limit, as for every request).
///
/// # Errors of every call
///
/// * [`ClientError::StreamClosed`] — the stream has ended (it lagged, was replaced or was
///   dropped). Nothing was sent.
/// * [`ClientError::TooManyRequests`] — [`MAX_STREAM_REQUESTS`] requests are unanswered.
///   Nothing was sent.
/// * [`ClientError::Disconnected`] — the connection has ended.
#[derive(Debug, Clone)]
pub struct StreamRequests {
    client: Client,
    generation: u64,
}

impl StreamRequests {
    fn send(&self, body: Request, request: StreamRequest) -> Result<(), ClientError> {
        self.client.submit_stream(self.generation, body, request)
    }

    /// Subscribes this connection to the session events of all sessions. The answer is
    /// [`StreamItem::Sessions`], the list as it is at that place in the stream, or
    /// [`StreamItem::SessionsFailed`].
    pub fn session_subscribe(&self) -> Result<(), ClientError> {
        let body = Request::SessionSubscribe(pb::SessionSubscribeRequest {});
        self.send(body, StreamRequest::Sessions)
    }

    /// Subscribes to a document, or subscribes again (spec §6.5 "Viewport subscriptions",
    /// "Reliability"): `DocumentView` makes the request. The answer is one or more
    /// [`StreamItem::Subscribed`], or [`StreamItem::SubscribeFailed`]; the deltas after its
    /// `resume_seq` follow as [`StreamItem::Delta`].
    ///
    /// Once this request is on the wire it replaces the older subscribe requests for the same
    /// document, answered or not: their pages are dropped from then on. A call that fails
    /// leaves them as they are.
    pub fn document_subscribe(
        &self,
        request: pb::DocumentSubscribeRequest,
    ) -> Result<(), ClientError> {
        let body = Request::DocumentSubscribe(request.clone());
        self.send(body, StreamRequest::Subscribe(request))
    }

    /// Fetches rows of one block (spec §5.6). The answer is [`StreamItem::Rows`] or
    /// [`StreamItem::RowsFailed`], in its place among the deltas (contract C-1.2).
    pub fn block_rows(&self, request: pb::BlockRowsRequest) -> Result<(), ClientError> {
        let body = Request::BlockRows(request.clone());
        self.send(body, StreamRequest::Rows(request))
    }

    /// Moves the subscription window or changes the width (spec §6.5 "Scrolling moves the
    /// window"). The answer is [`StreamItem::Window`] or [`StreamItem::WindowFailed`].
    pub fn document_set_window(
        &self,
        request: pb::DocumentSetWindowRequest,
    ) -> Result<(), ClientError> {
        let body = Request::DocumentSetWindow(request.clone());
        self.send(body, StreamRequest::Window(request))
    }

    /// Ends this connection's subscription to a document. The answer is
    /// [`StreamItem::Unsubscribed`] or [`StreamItem::UnsubscribeFailed`]. Once the request is
    /// on the wire, pages under the subscribe requests for the document are dropped. This
    /// ends nothing in the daemon but the subscription (spec §4.5).
    pub fn document_unsubscribe(&self, document: DocumentId) -> Result<(), ClientError> {
        let body = Request::DocumentUnsubscribe(pb::DocumentUnsubscribeRequest {
            document_id: document.to_bytes().to_vec(),
        });
        self.send(body, StreamRequest::Unsubscribe(document))
    }
}

/// The daemon's answer to one input sent with [`Client::send_input`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputReply {
    /// The key the input was sent with. It identifies the input.
    pub key: OperationId,
    /// The session the input was for.
    pub session: ResourceId,
    /// The sequence number the daemon gave the input in the session's one input order
    /// (spec §6.3), or why there is none. After a [`Failure::Timeout`] nobody knows whether
    /// the input was typed: repeat it with the same key.
    pub result: Result<u64, Failure>,
}

/// The replies to the inputs of one connection, and how many inputs are outstanding.
#[derive(Debug)]
pub(crate) struct InputShared {
    pub(crate) queue: Queue<InputReply, DisconnectReason>,
    /// Inputs that were sent and whose reply has not been taken from the queue.
    pub(crate) outstanding: AtomicUsize,
}

impl InputShared {
    pub(crate) fn new() -> Self {
        Self {
            // By the accounting in `outstanding` the queue never holds more replies than this.
            queue: Queue::new(MAX_OUTSTANDING_INPUTS, usize::MAX),
            outstanding: AtomicUsize::new(0),
        }
    }
}

/// The replies to the inputs sent with [`Client::send_input`], in the order the daemon sent
/// them; see the [crate documentation](crate).
///
/// A connection has one queue of replies. Every handle from [`Client::input_replies`] reads
/// from it, and each reply is handed out once: use one consumer. The handle does not keep the
/// connection open. When the connection ends, the replies that arrived are still handed out,
/// then every call returns the reason; the inputs that were not answered by then are the
/// caller's to repeat, with their keys, on a new connection.
#[derive(Debug, Clone)]
pub struct InputReplies {
    inputs: Arc<InputShared>,
}

impl InputReplies {
    pub(crate) fn new(inputs: Arc<InputShared>) -> Self {
        Self { inputs }
    }

    /// Taking a reply frees its place among the outstanding inputs.
    fn taken<T>(&self, taken: T, is_reply: bool) -> T {
        if is_reply {
            self.inputs.outstanding.fetch_sub(1, Ordering::SeqCst);
        }
        taken
    }

    /// The next reply, waiting for it.
    pub fn recv(&self) -> Result<InputReply, DisconnectReason> {
        let next = self.inputs.queue.recv();
        let is_reply = next.is_ok();
        self.taken(next, is_reply)
    }

    /// The next reply if one arrives within `wait`; `Ok(None)` when none did.
    pub fn recv_timeout(&self, wait: Duration) -> Result<Option<InputReply>, DisconnectReason> {
        let next = self.inputs.queue.recv_timeout(wait);
        let is_reply = matches!(next, Ok(Some(_)));
        self.taken(next, is_reply)
    }

    /// The next reply if one has arrived; `Ok(None)` when none has. Never waits.
    pub fn try_recv(&self) -> Result<Option<InputReply>, DisconnectReason> {
        let next = self.inputs.queue.try_recv();
        let is_reply = matches!(next, Ok(Some(_)));
        self.taken(next, is_reply)
    }

    /// How many inputs are outstanding: sent, and their reply not yet taken.
    #[must_use]
    pub fn outstanding(&self) -> usize {
        self.inputs.outstanding.load(Ordering::SeqCst)
    }
}

impl Client {
    /// Opens the connection's ordered stream: everything a document model and a session list
    /// consume, in the order the daemon sent it. See the [crate documentation](crate).
    ///
    /// A connection has one ordered stream at a time. Opening another ends the previous one
    /// with [`StreamEnd::Replaced`] and voids its unanswered requests. Open the stream before
    /// subscribing to anything; on a connection that has already ended the stream is born
    /// ended.
    #[must_use]
    pub fn open_stream(&self) -> (StreamRequests, OrderedStream) {
        let shared = self.shared();
        let (generation, queue) = lock(&shared.router).open_stream();
        (
            StreamRequests { client: self.clone(), generation },
            OrderedStream::new(queue, Arc::clone(shared), generation),
        )
    }

    /// Sends input bytes to a session **without waiting for the daemon's answer** (spec §6.3:
    /// input keeps each client's order). The answer arrives on [`Client::input_replies`].
    ///
    /// The bytes are already encoded for the session's current modes (spec §7.4) and go to
    /// the daemon unchanged. Inputs reach the daemon in the order of the calls: the call
    /// returns when the input has been handed to the transport. That is at once unless the
    /// daemon has stopped reading; then the connection ends within the write limit.
    ///
    /// `key` identifies the input in its [`InputReply`] and makes it idempotent (contract
    /// C-1.5): keep the key and the bytes until the reply has arrived, and after a lost
    /// connection send them again, in order, with the same keys. An input the daemon had
    /// already taken is then not typed twice.
    ///
    /// # Errors
    ///
    /// * [`ClientError::InputBacklog`] — [`MAX_OUTSTANDING_INPUTS`] inputs are outstanding.
    ///   Nothing was sent: take replies from [`Client::input_replies`] and call again.
    /// * [`ClientError::Disconnected`] — the connection has ended.
    /// * [`ClientError::Ipc`] with a frame error — the input does not fit into one frame
    ///   (4 MiB); nothing was sent and the connection stays usable. Send a large paste in
    ///   parts.
    pub fn send_input(
        &self,
        key: OperationId,
        session: ResourceId,
        data: &[u8],
    ) -> Result<(), ClientError> {
        self.submit_input(key, session, input_request(session, data))
    }

    /// The replies to the inputs sent with [`Client::send_input`]; see [`InputReplies`].
    #[must_use]
    pub fn input_replies(&self) -> InputReplies {
        InputReplies::new(lock(&self.shared().router).inputs())
    }
}
