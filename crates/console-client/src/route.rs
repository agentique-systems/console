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
//! # Subscriptions
//!
//! A subscribe request stays routable after its last page: the daemon may send a new
//! snapshot, page 0 under the id of the original subscribe request, to a subscriber that has
//! already gone live (contract C-1.4, "a resync"). So the router keeps every subscribe
//! request of the open stream until a newer subscribe request or an unsubscribe for the same
//! document has been sent, or the stream ends. While a snapshot is being paged (the first
//! one, a restart, or a resync), the request waits for its next page and times out like any
//! request; while it is live it does neither. Only a subscribe request that has never been
//! answered completely counts against [`MAX_STREAM_REQUESTS`]. A page of a live subscription
//! other than page 0 is dropped and counted.
//!
//! # A daemon that sends nonsense
//!
//! No frame makes the router panic or keep more than its bounds. A reply for a request id
//! nobody waits for, a reply of the wrong kind, a list beyond its limit, a message whose
//! decoded size exceeds the whole stream's byte bound, and a session description with a
//! broken id are dropped and counted in [`ClientStats`]; where a request was waiting for the
//! frame, the request fails instead of waiting for ever.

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
use crate::cost;
use crate::error::ClientError;
use crate::queue::PushError;
use crate::session::{ListError, OperationId, SessionInfo, sessions_from_wire};
use crate::stream::{
    Failure, InputReply, InputShared, MAX_DELTA_OPS, MAX_OUTSTANDING_INPUTS, MAX_PAGE_BLOCKS,
    MAX_STREAM_REQUESTS, STREAM_QUEUE_BYTES, STREAM_QUEUE_ITEMS, StreamEnd, StreamItem,
    StreamQueue,
};

/// Counters of what a connection dropped or gave up (spec §13.2 "protocol validation"). They
/// only grow. For diagnostics: none of them is an error of a call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClientStats {
    /// Frames with a request id that no open request has: an id that was never used, a
    /// request that timed out or was voided with its stream, a page other than page 0 after
    /// the last page of a subscribe reply.
    pub unmatched_replies: u64,
    /// Replies of another kind than their request asks for, where the request did not wait
    /// in a blocking call (those return [`ClientError::UnexpectedReply`]).
    pub mismatched_replies: u64,
    /// Messages dropped because a list in them exceeds its limit, or because their decoded
    /// size exceeds [`STREAM_QUEUE_BYTES`].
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

    /// The document whose older subscribe requests this request supersedes once it is sent.
    pub(crate) fn supersedes(&self) -> Option<Vec<u8>> {
        match self {
            Self::Subscribe(request) => Some(request.document_id.clone()),
            Self::Unsubscribe(document) => Some(document.to_bytes().to_vec()),
            _ => None,
        }
    }
}

/// A request of the stream other than a subscribe request, not answered yet.
#[derive(Debug)]
struct OpenRequest {
    request: StreamRequest,
    since: Instant,
}

/// Where a subscribe request stands; see the module documentation, "Subscriptions".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Paging {
    /// A page is due: none arrived since `since`, the time the request was sent or the last
    /// page with `more` arrived. `answered`: a snapshot of this request has been completed
    /// before (this is a restart after a resync).
    Due { since: Instant, answered: bool },
    /// The last page arrived; the subscription is live.
    Live,
}

#[derive(Debug)]
struct Subscription {
    request: pb::DocumentSubscribeRequest,
    paging: Paging,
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
    /// Requests of the open stream other than subscribe requests, not answered yet. Empty
    /// while no stream is open: a stream takes its requests with it when it ends.
    open_requests: HashMap<u64, OpenRequest>,
    /// The subscribe requests of the open stream, by request id, from the moment they are
    /// sent until they are superseded or the stream ends.
    subscriptions: HashMap<u64, Subscription>,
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
            subscriptions: HashMap::new(),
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

    /// The requests that count against [`MAX_STREAM_REQUESTS`]: every request of the stream
    /// that has not been answered, a subscribe request until its first snapshot is complete.
    fn unanswered(&self) -> usize {
        let paging = self.subscriptions.values().filter(|subscription| {
            matches!(subscription.paging, Paging::Due { answered: false, .. })
        });
        self.open_requests.len() + paging.count()
    }

    /// A request of the stream with this `generation` is about to be sent as request `id`.
    ///
    /// Nothing is superseded here: a request that is refused, or whose write fails, leaves
    /// the older ones as they are. [`Router::supersede`] follows once it is on the wire.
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
        if self.unanswered() >= MAX_STREAM_REQUESTS {
            return Err(ClientError::TooManyRequests { limit: MAX_STREAM_REQUESTS });
        }
        match request {
            StreamRequest::Subscribe(request) => {
                let paging = Paging::Due { since: now, answered: false };
                self.subscriptions.insert(id, Subscription { request, paging });
            }
            request => {
                self.open_requests.insert(id, OpenRequest { request, since: now });
            }
        }
        Ok(())
    }

    /// Request `id` of stream `generation`, a subscribe or unsubscribe request for
    /// `document_id`, is on the wire: the subscribe requests for that document sent before it
    /// get nothing further. The document model wants the pages of its latest subscribe
    /// request only, and none after it unsubscribed.
    ///
    /// Request ids grow in the order requests are written, so `id` tells the older requests
    /// from a newer one that another thread may have sent in the meantime.
    pub(crate) fn supersede(&mut self, generation: u64, id: u64, document_id: &[u8]) {
        if self.stream.as_ref().is_none_or(|slot| slot.generation != generation) {
            return;
        }
        let mut given_up = 0;
        self.subscriptions.retain(|older, subscription| {
            let superseded = *older < id && subscription.request.document_id == document_id;
            if superseded && matches!(subscription.paging, Paging::Due { .. }) {
                given_up += 1;
            }
            !superseded
        });
        self.stats.superseded_requests += given_up;
    }

    /// Request `id` was not sent after all, or its blocking caller stopped waiting: nothing
    /// is delivered for it any more.
    pub(crate) fn forget(&mut self, id: u64) {
        self.waiters.remove(&id);
        self.open_requests.remove(&id);
        self.subscriptions.remove(&id);
        if self.open_inputs.remove(&id).is_some() {
            self.inputs.outstanding.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// How many unanswered requests have a deadline that [`Router::expire`] enforces.
    pub(crate) fn timed(&self) -> usize {
        let paging = self
            .subscriptions
            .values()
            .filter(|subscription| matches!(subscription.paging, Paging::Due { .. }));
        self.open_inputs.len() + self.open_requests.len() + paging.count()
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

    /// Ends the open stream, if one is open, and voids its requests and subscriptions.
    fn end_stream(&mut self, end: StreamEnd) {
        if let Some(slot) = self.stream.take() {
            slot.queue.end(end);
            self.open_requests.clear();
            self.subscriptions.clear();
        }
    }

    /// Puts an item that cost `cost` bytes (see [`cost`]) into the ordered stream. A stream
    /// that cannot take it ends there.
    fn push(&mut self, item: StreamItem, cost: usize) {
        let Some(slot) = &self.stream else {
            self.stats.unrouted_frames += 1;
            return;
        };
        match slot.queue.push(item, cost) {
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

    /// Puts an item decoded from a frame of `wire` bytes into the ordered stream. One whose
    /// decoded size alone exceeds the stream's byte bound is dropped and counted; the answer
    /// to a request becomes its `Oversized` failure.
    fn deliver(&mut self, item: StreamItem, wire: usize) {
        let cost = cost::item(&item, wire);
        if cost <= STREAM_QUEUE_BYTES {
            return self.push(item, cost);
        }
        self.stats.oversized_messages += 1;
        let failed = match item {
            StreamItem::Sessions(_) => StreamItem::SessionsFailed(Failure::Oversized),
            StreamItem::Rows { request, .. } => {
                StreamItem::RowsFailed { request, failure: Failure::Oversized }
            }
            StreamItem::Window { request, .. } => {
                StreamItem::WindowFailed { request, failure: Failure::Oversized }
            }
            // A dropped delta is a gap in the sequence numbers that the model notices at the
            // next delta and answers by subscribing again; a session description is replaced
            // by the next one. (Pages do not come through here.)
            _ => return,
        };
        let cost = cost::item(&failed, 0);
        self.push(failed, cost);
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
            // Before the body is taken apart: the frame's size, for the stream's byte bound.
            let wire = frame.encoded_len();
            self.stream_reply(open.request, frame.body, wire);
        } else if self.subscriptions.contains_key(&id) {
            let wire = frame.encoded_len();
            self.subscription_reply(id, frame.body, wire, now);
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

    /// The answer to a request of the ordered stream other than a subscribe request. The
    /// request has been taken out of the table.
    fn stream_reply(&mut self, request: StreamRequest, body: Option<Reply>, wire: usize) {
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
        self.deliver(item, wire);
    }

    /// A frame under the id of a subscribe request: a page of a snapshot, the first one, a
    /// restart, or a resync of a live subscription.
    fn subscription_reply(&mut self, id: u64, body: Option<Reply>, wire: usize, now: Instant) {
        let Some(subscription) = self.subscriptions.get(&id) else { return };
        let paging = subscription.paging;
        let page = match body {
            Some(Reply::DocumentSubscribe(page)) => page,
            Some(Reply::Error(error)) => {
                return self.fail_subscription(id, Failure::Remote(error.into()));
            }
            _ => {
                self.stats.mismatched_replies += 1;
                if paging != Paging::Live {
                    self.fail_subscription(id, Failure::UnexpectedReply);
                }
                return;
            }
        };
        if paging == Paging::Live && page.page != 0 {
            self.stats.unmatched_replies += 1;
            tracing::debug!(request_id = id, "dropping a page after the last page");
            return;
        }
        let request = subscription.request.clone();
        let more = page.more;
        let item = StreamItem::Subscribed { request, page };
        let cost = cost::item(&item, wire);
        let StreamItem::Subscribed { page, .. } = &item else { return };
        if page.blocks.len() > MAX_PAGE_BLOCKS || cost > STREAM_QUEUE_BYTES {
            // Dropping the page alone would leave the model waiting for it.
            self.stats.oversized_messages += 1;
            return self.fail_subscription(id, Failure::Oversized);
        }
        let answered = matches!(paging, Paging::Live | Paging::Due { answered: true, .. });
        if let Some(subscription) = self.subscriptions.get_mut(&id) {
            subscription.paging =
                if more { Paging::Due { since: now, answered } } else { Paging::Live };
        }
        self.push(item, cost);
    }

    /// Ends a subscribe request with its failure: no page of it is taken any more.
    fn fail_subscription(&mut self, id: u64, failure: Failure) {
        if let Some(subscription) = self.subscriptions.remove(&id) {
            let item = StreamItem::SubscribeFailed { request: subscription.request, failure };
            self.deliver(item, 0);
        }
    }

    /// A frame that answers no request. Session events and document deltas go to the ordered
    /// stream only; everything else to the receivers of `Client::events`.
    fn stream_frame(&mut self, frame: pb::ServerFrame) {
        let wire = frame.encoded_len();
        match frame.body {
            Some(Reply::SessionEvent(event)) => match event.session.map(SessionInfo::try_from) {
                Some(Ok(info)) => self.deliver(StreamItem::Session(Box::new(info)), wire),
                Some(Err(_)) | None => self.stats.malformed_messages += 1,
            },
            Some(Reply::DocumentDelta(delta)) => {
                if delta.ops.len() > MAX_DELTA_OPS {
                    // The model sees the gap in the sequence numbers at the next delta and
                    // subscribes again.
                    self.stats.oversized_messages += 1;
                } else {
                    self.deliver(StreamItem::Delta(delta), wire);
                }
            }
            Some(body) => self.fan_out(Box::new(body)),
            // A stream message added by a newer protocol minor decodes without a body.
            None => {}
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
    /// `timeout`: each gets its failure, in the place of the answer that did not come. A
    /// subscribe request is unanswered while a page of it is due.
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
        requests.extend(self.subscriptions.iter().filter_map(|(id, subscription)| {
            matches!(subscription.paging, Paging::Due { since, .. } if late(since)).then_some(*id)
        }));
        requests.sort_unstable();
        for id in requests {
            // A failure that does not fit ends the stream, and the rest with it.
            if let Some(open) = self.open_requests.remove(&id) {
                self.stats.timed_out_requests += 1;
                self.deliver(open.request.failed(Failure::Timeout(timeout)), 0);
            } else if self.subscriptions.contains_key(&id) {
                self.stats.timed_out_requests += 1;
                self.fail_subscription(id, Failure::Timeout(timeout));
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

    /// How many subscribe requests the router keeps routable (tests only).
    #[cfg(test)]
    pub(crate) fn subscription_count(&self) -> usize {
        self.subscriptions.len()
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
