//! Where every frame from the daemon goes (spec §6.5; ADR-010 "Request/reply").
//!
//! The [`Router`] is the connection's bookkeeping as a state machine without I/O and without
//! a clock of its own: which requests are unanswered, who gets their replies, and the queues
//! the replies and the stream frames are put into. The connection's reader thread calls
//! [`Router::dispatch`] for every frame, in the order the frames arrive; the threads that
//! send requests register them first; the watchdog thread calls [`Router::expire`].
//!
//! Nothing here waits: every delivery is a `try_send` or a push into a bounded queue, so the
//! reader thread always returns to the transport (see the crate documentation, "Blocking and
//! backpressure").
//!
//! # The ordering rule
//!
//! Everything that goes to the ordered stream is pushed into one queue by [`Router::dispatch`]
//! at the moment its frame is dispatched. Frames are dispatched in wire order by one thread.
//! Therefore two items of the stream are always in the order of their frames on the wire. No
//! frame is held back to wait for another, so there is no place where two could be swapped.
//!
//! # A daemon that sends nonsense
//!
//! No frame makes the router panic or keep more than its bounds. A reply for a request id
//! nobody waits for, a reply of the wrong kind, a list beyond its limit, and a session
//! description with a broken id are dropped and counted in [`ClientStats`]; where a request
//! was waiting for the frame, the request fails instead of waiting for ever.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use console_domain::{DocumentId, ResourceId};
use console_protocol::pb;
use pb::server_frame::Body as Reply;
use prost::Message as _;

use crate::client::{ClientEvent, DisconnectReason};
use crate::error::ClientError;
use crate::queue::PushError;
use crate::session::{ListError, OperationId, SessionInfo, sessions_from_wire};
use crate::stream::{
    Failure, InputReply, InputShared, MAX_DELTA_OPS, MAX_OUTSTANDING_INPUTS, MAX_PAGE_BLOCKS,
    MAX_STREAM_REQUESTS, STREAM_QUEUE_BYTES, STREAM_QUEUE_ITEMS, StreamEnd, StreamItem,
    StreamQueue,
};

/// What a stream item costs beside its frame: the item itself and the copy of its request.
const ITEM_OVERHEAD: usize = 256;

/// Counters of what a connection dropped or gave up (spec §13.2 "protocol validation"). They
/// only grow. For diagnostics: none of them is an error of a call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClientStats {
    /// Frames with a request id that no open request has: an id that was never used, a
    /// request that timed out or was voided with its stream, a page after the last page of a
    /// subscribe reply.
    pub unmatched_replies: u64,
    /// Replies of another kind than their request asks for, where the request did not wait
    /// in a blocking call (those return [`ClientError::UnexpectedReply`]).
    pub mismatched_replies: u64,
    /// Messages dropped because a list in them exceeds its limit.
    pub oversized_messages: u64,
    /// Session events and session lists dropped because a description in them is missing or
    /// has an id that is not an id.
    pub malformed_messages: u64,
    /// Session events and document deltas that arrived while no ordered stream was open.
    pub unrouted_frames: u64,
    /// Requests of the ordered stream, and inputs, that got no answer within the request
    /// timeout.
    pub timed_out_requests: u64,
    /// Ordered streams that ended because their consumer fell behind.
    pub lagged_streams: u64,
    /// Subscribe requests that were given up unanswered or half-answered because the caller
    /// sent a newer one for the same document, or an unsubscribe.
    pub superseded_requests: u64,
}

/// A reply on its way to the thread that waits for it. `None`: a reply frame without a body
/// this build knows.
pub(crate) type Waiter = SyncSender<Option<Reply>>;

/// A request whose answer goes to the ordered stream, as it was sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StreamRequest {
    Sessions,
    Subscribe(pb::DocumentSubscribeRequest),
    Rows(pb::BlockRowsRequest),
    Window(pb::DocumentSetWindowRequest),
    Unsubscribe(DocumentId),
}

impl StreamRequest {
    /// The item that settles this request without an answer.
    fn failed(self, failure: Failure) -> StreamItem {
        match self {
            Self::Sessions => StreamItem::SessionsFailed(failure),
            Self::Subscribe(request) => StreamItem::SubscribeFailed { request, failure },
            Self::Rows(request) => StreamItem::RowsFailed { request, failure },
            Self::Window(request) => StreamItem::WindowFailed { request, failure },
            Self::Unsubscribe(document) => StreamItem::UnsubscribeFailed { document, failure },
        }
    }

    /// Whether this is a subscribe request for the document with these id bytes.
    fn subscribes_to(&self, document_id: &[u8]) -> bool {
        matches!(self, Self::Subscribe(request) if request.document_id == document_id)
    }
}

#[derive(Debug)]
struct OpenRequest {
    request: StreamRequest,
    /// When the request was sent or, for a subscribe request, when its last page arrived.
    since: Instant,
}

#[derive(Debug)]
struct OpenInput {
    key: OperationId,
    session: ResourceId,
    since: Instant,
}

#[derive(Debug)]
struct StreamSlot {
    generation: u64,
    queue: Arc<StreamQueue>,
}

/// The bookkeeping of one connection. See the [module documentation](self).
#[derive(Debug)]
pub(crate) struct Router {
    /// Blocking calls that wait for one reply each.
    waiters: HashMap<u64, Waiter>,
    /// Inputs sent without waiting, not answered yet.
    open_inputs: HashMap<u64, OpenInput>,
    /// Requests of the open stream, not (completely) answered yet. Empty while no stream is
    /// open: a stream takes its requests with it when it ends.
    open_requests: HashMap<u64, OpenRequest>,
    /// The ordered stream that is open, if one is.
    stream: Option<StreamSlot>,
    last_generation: u64,
    inputs: Arc<InputShared>,
    /// The receivers handed out by `Client::events` that still exist, by registration.
    subscribers: Vec<(u64, SyncSender<ClientEvent>)>,
    next_subscriber: u64,
    /// Set once, when the connection has ended.
    closed: Option<DisconnectReason>,
    stats: ClientStats,
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

impl Router {
    pub(crate) fn new() -> Self {
        Self {
            waiters: HashMap::new(),
            open_inputs: HashMap::new(),
            open_requests: HashMap::new(),
            stream: None,
            last_generation: 0,
            inputs: Arc::new(InputShared::new()),
            subscribers: Vec::new(),
            next_subscriber: 0,
            closed: None,
            stats: ClientStats::default(),
        }
    }

    // --- registering requests -------------------------------------------------------------

    /// A blocking call is about to send request `id` and will wait for one reply.
    pub(crate) fn register_waiter(&mut self, id: u64, waiter: Waiter) -> Result<(), ClientError> {
        if self.closed.is_some() {
            return Err(ClientError::Disconnected);
        }
        self.waiters.insert(id, waiter);
        Ok(())
    }

    /// An input is about to be sent as request `id`; its reply goes to the input replies.
    pub(crate) fn register_input(
        &mut self,
        id: u64,
        key: OperationId,
        session: ResourceId,
        now: Instant,
    ) -> Result<(), ClientError> {
        if self.closed.is_some() {
            return Err(ClientError::Disconnected);
        }
        // Only this method adds, and it runs under the router's lock; a consumer that takes a
        // reply at the same moment only makes room.
        if self.inputs.outstanding.load(Ordering::SeqCst) >= MAX_OUTSTANDING_INPUTS {
            return Err(ClientError::InputBacklog { limit: MAX_OUTSTANDING_INPUTS });
        }
        self.inputs.outstanding.fetch_add(1, Ordering::SeqCst);
        self.open_inputs.insert(id, OpenInput { key, session, since: now });
        Ok(())
    }

    /// A request of the stream with this `generation` is about to be sent as request `id`.
    pub(crate) fn register_stream(
        &mut self,
        id: u64,
        generation: u64,
        request: StreamRequest,
        now: Instant,
    ) -> Result<(), ClientError> {
        if self.closed.is_some() {
            return Err(ClientError::Disconnected);
        }
        if self.stream.as_ref().is_none_or(|slot| slot.generation != generation) {
            return Err(ClientError::StreamClosed);
        }
        // What the new request replaces: the document model wants the pages of its latest
        // subscribe request only, and none after it unsubscribed.
        let replaced = match &request {
            StreamRequest::Subscribe(new) => Some(new.document_id.clone()),
            StreamRequest::Unsubscribe(document) => Some(document.to_bytes().to_vec()),
            _ => None,
        };
        if let Some(document_id) = replaced {
            let before = self.open_requests.len();
            self.open_requests.retain(|_, open| !open.request.subscribes_to(&document_id));
            self.stats.superseded_requests += (before - self.open_requests.len()) as u64;
        }
        if self.open_requests.len() >= MAX_STREAM_REQUESTS {
            return Err(ClientError::TooManyRequests { limit: MAX_STREAM_REQUESTS });
        }
        self.open_requests.insert(id, OpenRequest { request, since: now });
        Ok(())
    }

    /// Request `id` was not sent after all, or its blocking caller stopped waiting: nothing
    /// is delivered for it any more.
    pub(crate) fn forget(&mut self, id: u64) {
        self.waiters.remove(&id);
        self.open_requests.remove(&id);
        if self.open_inputs.remove(&id).is_some() {
            self.inputs.outstanding.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// How many unanswered requests have a deadline that [`Router::expire`] enforces.
    pub(crate) fn timed(&self) -> usize {
        self.open_inputs.len() + self.open_requests.len()
    }

    // --- the ordered stream ---------------------------------------------------------------

    /// Opens a new ordered stream; the one that was open ends with `Replaced`.
    pub(crate) fn open_stream(&mut self) -> (u64, Arc<StreamQueue>) {
        self.end_stream(StreamEnd::Replaced);
        self.last_generation += 1;
        let generation = self.last_generation;
        let queue = Arc::new(StreamQueue::new(STREAM_QUEUE_ITEMS, STREAM_QUEUE_BYTES));
        match &self.closed {
            Some(reason) => queue.end(StreamEnd::Disconnected(reason.clone())),
            None => self.stream = Some(StreamSlot { generation, queue: Arc::clone(&queue) }),
        }
        (generation, queue)
    }

    /// The receiving half of stream `generation` was dropped.
    pub(crate) fn drop_stream(&mut self, generation: u64) {
        if self.stream.as_ref().is_some_and(|slot| slot.generation == generation) {
            // Nobody reads the reason.
            self.end_stream(StreamEnd::Replaced);
        }
    }

    /// Ends the open stream, if one is open, and voids its requests.
    fn end_stream(&mut self, end: StreamEnd) {
        if let Some(slot) = self.stream.take() {
            slot.queue.end(end);
            self.open_requests.clear();
        }
    }

    /// Puts an item into the ordered stream. A stream that cannot take it ends there.
    fn deliver(&mut self, item: StreamItem, frame_len: usize) {
        let Some(slot) = &self.stream else {
            self.stats.unrouted_frames += 1;
            return;
        };
        match slot.queue.push(item, frame_len.saturating_add(ITEM_OVERHEAD)) {
            Ok(()) => {}
            Err(PushError::Full) => {
                tracing::debug!("the ordered stream's consumer fell behind; ending the stream");
                self.stats.lagged_streams += 1;
                self.end_stream(StreamEnd::Lagged);
            }
            // Only this router ends the queue, and it forgets the slot when it does.
            Err(PushError::Ended) => self.end_stream(StreamEnd::Replaced),
        }
    }

    // --- frames from the daemon -----------------------------------------------------------

    /// Routes one frame from the daemon. `now` is the time it arrived.
    pub(crate) fn dispatch(&mut self, frame: pb::ServerFrame, now: Instant) {
        let id = frame.request_id;
        if id == 0 {
            return self.stream_frame(frame);
        }
        if let Some(waiter) = self.waiters.remove(&id) {
            // The waiter's channel holds one message and gets exactly one: never blocks.
            drop(waiter.try_send(frame.body));
        } else if let Some(input) = self.open_inputs.remove(&id) {
            self.input_reply(input, frame.body);
        } else if let Some(open) = self.open_requests.remove(&id) {
            // Before the body is taken apart: how much of the stream's byte bound it uses.
            let frame_len = frame.encoded_len();
            self.stream_reply(id, open.request, frame.body, frame_len, now);
        } else {
            self.stats.unmatched_replies += 1;
            tracing::debug!(request_id = id, "dropping a reply that no open request waits for");
        }
    }

    /// The answer to an input that was sent without waiting.
    fn input_reply(&mut self, input: OpenInput, body: Option<Reply>) {
        let result = match body {
            Some(Reply::SessionInput(taken)) => Ok(taken.input_seq),
            Some(Reply::Error(error)) => Err(Failure::Remote(error.into())),
            _ => {
                self.stats.mismatched_replies += 1;
                Err(Failure::UnexpectedReply)
            }
        };
        self.push_input_reply(InputReply { key: input.key, session: input.session, result });
    }

    fn push_input_reply(&mut self, reply: InputReply) {
        // The queue has a place for every outstanding input, so it takes the reply unless the
        // connection has ended, and then nobody is owed one.
        if self.inputs.queue.push(reply, 0).is_err() {
            self.inputs.outstanding.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// The answer, or one frame of it, to a request of the ordered stream. The request has
    /// been taken out of the table; a subscribe reply that goes on puts it back.
    fn stream_reply(
        &mut self,
        id: u64,
        request: StreamRequest,
        body: Option<Reply>,
        frame_len: usize,
        now: Instant,
    ) {
        let item = match (request, body) {
            (request, Some(Reply::Error(error))) => request.failed(Failure::Remote(error.into())),
            (StreamRequest::Sessions, Some(Reply::SessionSubscribe(reply))) => {
                match sessions_from_wire(reply.sessions) {
                    Ok(sessions) => StreamItem::Sessions(sessions),
                    Err(ListError::Oversized) => {
                        self.stats.oversized_messages += 1;
                        StreamItem::SessionsFailed(Failure::Oversized)
                    }
                    Err(ListError::Malformed) => {
                        self.stats.malformed_messages += 1;
                        StreamItem::SessionsFailed(Failure::UnexpectedReply)
                    }
                }
            }
            (StreamRequest::Subscribe(request), Some(Reply::DocumentSubscribe(page))) => {
                if page.blocks.len() > MAX_PAGE_BLOCKS {
                    // Dropping the page alone would leave the model waiting for it.
                    self.stats.oversized_messages += 1;
                    StreamItem::SubscribeFailed { request, failure: Failure::Oversized }
                } else {
                    if page.more {
                        // The reply goes on under the same id: a further page, or page 0
                        // again when the daemon starts the snapshot over.
                        let open = OpenRequest {
                            request: StreamRequest::Subscribe(request.clone()),
                            since: now,
                        };
                        self.open_requests.insert(id, open);
                    }
                    StreamItem::Subscribed { request, page }
                }
            }
            (StreamRequest::Rows(request), Some(Reply::BlockRows(response))) => {
                // "`rows` holds at most `max_rows` rows" (contract C-1.2).
                if response.rows.len() > request.max_rows as usize {
                    self.stats.oversized_messages += 1;
                    StreamItem::RowsFailed { request, failure: Failure::Oversized }
                } else {
                    StreamItem::Rows { request, response }
                }
            }
            (StreamRequest::Window(request), Some(Reply::DocumentSetWindow(response))) => {
                StreamItem::Window { request, response }
            }
            (StreamRequest::Unsubscribe(document), Some(Reply::DocumentUnsubscribe(_))) => {
                StreamItem::Unsubscribed { document }
            }
            // Another kind of reply, or one without a body this build knows.
            (request, _) => {
                self.stats.mismatched_replies += 1;
                request.failed(Failure::UnexpectedReply)
            }
        };
        self.deliver(item, frame_len);
    }

    /// A frame that answers no request.
    fn stream_frame(&mut self, frame: pb::ServerFrame) {
        // A stream message added by a newer protocol minor decodes without a body.
        let Some(body) = &frame.body else { return };
        if !matches!(body, Reply::SessionEvent(_) | Reply::DocumentDelta(_)) {
            let Some(body) = frame.body else { return };
            return self.fan_out(Box::new(body));
        }
        let frame_len = frame.encoded_len();
        // The receivers of `Client::events` see every stream frame, as they always did.
        if !self.subscribers.is_empty()
            && let Some(body) = &frame.body
        {
            self.fan_out(Box::new(body.clone()));
        }
        match frame.body {
            Some(Reply::SessionEvent(event)) => match event.session.map(SessionInfo::try_from) {
                Some(Ok(info)) => self.deliver(StreamItem::Session(Box::new(info)), frame_len),
                Some(Err(_)) | None => self.stats.malformed_messages += 1,
            },
            Some(Reply::DocumentDelta(delta)) => {
                if delta.ops.len() > MAX_DELTA_OPS {
                    // The model sees the gap in the sequence numbers at the next delta and
                    // subscribes again.
                    self.stats.oversized_messages += 1;
                } else {
                    self.deliver(StreamItem::Delta(delta), frame_len);
                }
            }
            _ => {}
        }
    }

    /// Copies a stream frame to every receiver of `Client::events`; one that is full is
    /// closed.
    fn fan_out(&mut self, body: Box<Reply>) {
        let last = self.subscribers.len().saturating_sub(1);
        let mut body = Some(body);
        let mut index = 0;
        self.subscribers.retain(|(_, subscriber)| {
            // The last receiver gets the message itself, the others a copy.
            let event = if index == last { body.take() } else { body.clone() };
            index += 1;
            let delivered =
                event.is_some_and(|body| subscriber.try_send(ClientEvent::Stream(body)).is_ok());
            if !delivered {
                tracing::debug!("closing an event receiver that fell behind");
            }
            delivered
        });
    }

    // --- time and the end -----------------------------------------------------------------

    /// Gives up every input and every request of the stream that has been unanswered for
    /// `timeout`: each gets its failure, in the place of the answer that did not come.
    pub(crate) fn expire(&mut self, now: Instant, timeout: Duration) {
        let late = |since: Instant| now.saturating_duration_since(since) >= timeout;

        let mut inputs: Vec<u64> = self
            .open_inputs
            .iter()
            .filter(|(_, open)| late(open.since))
            .map(|(id, _)| *id)
            .collect();
        // Request ids grow with time: the oldest first.
        inputs.sort_unstable();
        for id in inputs {
            if let Some(input) = self.open_inputs.remove(&id) {
                self.stats.timed_out_requests += 1;
                let result = Err(Failure::Timeout(timeout));
                self.push_input_reply(InputReply {
                    key: input.key,
                    session: input.session,
                    result,
                });
            }
        }

        let mut requests: Vec<u64> = self
            .open_requests
            .iter()
            .filter(|(_, open)| late(open.since))
            .map(|(id, _)| *id)
            .collect();
        requests.sort_unstable();
        for id in requests {
            // A failure that does not fit ends the stream, and the rest with it.
            if let Some(open) = self.open_requests.remove(&id) {
                self.stats.timed_out_requests += 1;
                self.deliver(open.request.failed(Failure::Timeout(timeout)), 0);
            }
        }
    }

    /// Ends the connection for everybody who waits on it. The first reason stays.
    pub(crate) fn close(&mut self, reason: DisconnectReason) {
        if self.closed.is_some() {
            return;
        }
        // Dropping the waiters wakes every blocking call with `Disconnected`.
        self.waiters.clear();
        // The inputs without an answer are owed nothing any more: they are the caller's to
        // repeat on a new connection, and no longer count as outstanding.
        let unanswered = self.open_inputs.len();
        self.open_inputs.clear();
        self.inputs.outstanding.fetch_sub(unanswered, Ordering::SeqCst);
        self.inputs.queue.end(reason.clone());
        self.end_stream(StreamEnd::Disconnected(reason.clone()));
        for (_, subscriber) in self.subscribers.drain(..) {
            let _ = subscriber.try_send(ClientEvent::Disconnected(reason.clone()));
        }
        self.closed = Some(reason);
    }

    // --- the rest of the books ------------------------------------------------------------

    /// Registers a receiver of `Client::events`; on an ended connection it gets the end.
    pub(crate) fn subscribe(&mut self, sender: SyncSender<ClientEvent>) -> u64 {
        let id = self.next_subscriber;
        self.next_subscriber += 1;
        match &self.closed {
            Some(reason) => drop(sender.try_send(ClientEvent::Disconnected(reason.clone()))),
            None => self.subscribers.push((id, sender)),
        }
        id
    }

    /// A receiver of `Client::events` was dropped.
    pub(crate) fn unsubscribe(&mut self, id: u64) {
        self.subscribers.retain(|(subscriber, _)| *subscriber != id);
    }

    #[cfg(test)]
    pub(crate) fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }

    pub(crate) fn inputs(&self) -> Arc<InputShared> {
        Arc::clone(&self.inputs)
    }

    pub(crate) fn stats(&self) -> ClientStats {
        self.stats
    }

    /// A blocking call found a list beyond its limit in its reply.
    pub(crate) fn count_oversized(&mut self) {
        self.stats.oversized_messages += 1;
    }
}
