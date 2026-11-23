//! The daemon's sync service: sans-I/O publishers that turn document changes, live screens, and
//! kernel session status into per-client stream messages (spec §6.4, §6.5, §7.4).
//!
//! Synchronization has three kinds of data, each with its own mechanism (spec §7.4, ADR-106):
//!
//! 1. **Document metadata** ([`SyncService::subscribe_document`], [`SyncService::publish`]): a
//!    snapshot in pages, then ordered deltas with per-document sequence numbers; a client that
//!    subscribes again `resume_after` its last sequence number receives only the deltas since,
//!    while they are kept (the resume buffer, [`SyncLimits::resume_bytes`]), otherwise a new
//!    snapshot.
//! 2. **Output lines** ([`fetch`]): fetched by range, never pushed.
//! 3. **Live screens** ([`SyncService::subscribe_screen`], [`SyncService::screen_update`]): the
//!    latest state per run; each watching client receives the rows that changed since its last
//!    update, so a slow client gets coalesced updates (spec §6.5).
//!
//! Kernel session status ([`SyncService::subscribe_kernel_sessions`]) is latest-wins per kernel
//! session, like a screen.
//!
//! # Pull, not push
//!
//! Nothing is queued for a client ahead of time. The daemon asks [`SyncService::next`] for a
//! client's next stream message whenever that client's outbound queue has room, and stops when
//! it has none or `next` returns `None`. A client that reads slowly therefore never makes the
//! daemon hold more than its bounded queue plus what this service holds for it: where it stands
//! in each document (a sequence number and possibly the pages of one shared snapshot), the
//! changed row indexes of each screen it watches with the parts of one update, and the IDs of
//! the kernel sessions it has still to receive (spec §6.5 "every queue ... is bounded";
//! "nothing unbounded"). A client that falls behind what a document keeps receives
//! `unsubscribed` (`OVERRUN`) and subscribes again (client.md).
//!
//! The functions that change what clients receive return the clients that may now have
//! something new; the daemon then pulls for them. Messages for one client come round-robin
//! from its subscriptions, so a large snapshot does not hold back a live screen.
//!
//! Each client's messages are `ServerMessage` bodies with request ID 0 (stream messages,
//! client.md). The client key `C` is the daemon's connection ID: a reconnecting client is a new
//! client.

pub mod fetch;

mod document;
mod kernels;
mod screen;

use std::collections::{BTreeMap, VecDeque};

use console_domain::document::{Delta, Document};
use console_domain::ids::{DocumentId, KernelSessionId, RunId};
use console_domain::kernel::KernelSessionInfo;
use console_domain::screen::{Screen, ScreenError, ScreenUpdate};
use console_protocol::client::pb;
use console_protocol::common::{ConvertError, STREAM_TARGET_LEN, WireId};

use document::{DocumentPublisher, Overrun};
use kernels::KernelSessions;
use screen::LiveScreen;

/// A stream message for one client: the body of a `ServerMessage` with request ID 0.
pub type StreamBody = pb::server_message::Body;

/// The service's bounds. Everything here is *(tunable)*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncLimits {
    /// Encoded bytes of recent deltas each document keeps for subscribers that resume or lag
    /// (spec §7.4 "the deltas since then, or a new snapshot if they are no longer kept"). The
    /// newest delta is always kept, whatever its size.
    pub resume_bytes: usize,
    /// Documents kept without a subscriber, so that a client that reconnects can resume; beyond
    /// this many, the one without a subscriber for the longest is forgotten and its next
    /// subscriber gets a snapshot.
    pub idle_documents: usize,
    /// Target size of one stream message (spec §7.2): snapshot pages and screen update parts.
    pub message_target: usize,
}

impl Default for SyncLimits {
    fn default() -> Self {
        Self { resume_bytes: 256 * 1024, idle_documents: 16, message_target: STREAM_TARGET_LEN }
    }
}

/// What [`SyncService::publish`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published<C> {
    /// The clients that may now have something new: pull for them.
    pub clients: Vec<C>,
    /// The delta could not be published: the document's publisher was dropped, and its
    /// subscribers were told to subscribe again (`OVERRUN`).
    pub dropped: Option<SyncError>,
}

/// A change the service cannot publish. Each one is a fault of the caller, not of a client.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SyncError {
    /// A delta is not the next one of its document: the caller skipped or repeated one.
    #[error("delta {got} of document {document} is not the next one ({expected})")]
    OutOfSequence {
        /// The document.
        document: DocumentId,
        /// The sequence number that was next.
        expected: u64,
        /// The one published.
        got: u64,
    },
    /// The document given for a subscription is not at the sequence number of the last delta
    /// published for it.
    #[error("document {document} is at {given}, its last published delta is {published}")]
    OutOfStep {
        /// The document.
        document: DocumentId,
        /// The sequence number of the last delta published.
        published: u64,
        /// The document's sequence number.
        given: u64,
    },
    /// A record cannot be encoded (a host path that is not UTF-8).
    #[error(transparent)]
    Convert(#[from] ConvertError),
    /// A screen update from the session host does not apply. The run's screen is unknown until
    /// the host sends a reset: the daemon asks for one with `watch_screen` (host.md).
    #[error("screen update of run {run} does not apply: {error}")]
    Screen {
        /// The run.
        run: RunId,
        /// Why.
        error: ScreenError,
    },
}

/// One subscription of a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subscription {
    Document(DocumentId),
    Screen(RunId),
    KernelSessions,
}

/// What the service holds for one client.
#[derive(Debug, Default)]
struct ClientState {
    subscriptions: Vec<Subscription>,
    /// Subscriptions the daemon ended (`unsubscribed`), to be sent before anything else; at
    /// most one per subscription that existed.
    notices: VecDeque<pb::Unsubscribed>,
    /// Where the round-robin over `subscriptions` continues.
    turn: usize,
}

impl ClientState {
    fn add(&mut self, subscription: Subscription) {
        if !self.subscriptions.contains(&subscription) {
            self.subscriptions.push(subscription);
        }
    }

    fn remove(&mut self, subscription: Subscription) -> bool {
        let before = self.subscriptions.len();
        self.subscriptions.retain(|s| *s != subscription);
        before != self.subscriptions.len()
    }
}

fn unsubscribed(
    target: pb::unsubscribed::Target,
    reason: pb::UnsubscribedReason,
) -> pb::Unsubscribed {
    pb::Unsubscribed { target: Some(target), reason: reason.into() }
}

/// The sync service of one daemon instance. See the crate documentation.
#[derive(Debug)]
pub struct SyncService<C> {
    limits: SyncLimits,
    documents: BTreeMap<DocumentId, DocumentPublisher<C>>,
    /// Documents without a subscriber, the longest without one first.
    idle: VecDeque<DocumentId>,
    screens: BTreeMap<RunId, LiveScreen<C>>,
    kernels: KernelSessions<C>,
    clients: BTreeMap<C, ClientState>,
}

impl<C: Copy + Ord> SyncService<C> {
    /// A service with no subscription.
    #[must_use]
    pub fn new(limits: SyncLimits) -> Self {
        Self {
            limits,
            documents: BTreeMap::new(),
            idle: VecDeque::new(),
            screens: BTreeMap::new(),
            kernels: KernelSessions::default(),
            clients: BTreeMap::new(),
        }
    }

    /// The bounds the service runs with.
    #[must_use]
    pub fn limits(&self) -> &SyncLimits {
        &self.limits
    }

    // --- documents (spec §7.4 kind 1) ----------------------------------------------------------

    /// Subscribes `client` to `document`, which must be the daemon's document as of the last
    /// delta published for it (the first subscription to a document starts its publisher at
    /// the document's sequence number). Returns the `document_subscribed` reply: without
    /// `snapshot` when the deltas after `resume_after` are kept, with it otherwise. The
    /// snapshot pages or deltas follow through [`SyncService::next`]. Subscribing again replaces
    /// the client's earlier subscription to the document.
    pub fn subscribe_document(
        &mut self,
        client: C,
        document: &Document,
        resume_after: Option<u64>,
    ) -> Result<pb::DocumentSubscribed, SyncError> {
        let (resume_bytes, target) = (self.limits.resume_bytes, self.limits.message_target);
        let publisher = self.documents.entry(document.id()).or_insert_with(|| {
            DocumentPublisher::new(document.id(), document.seq(), resume_bytes, target)
        });
        let reply = match publisher.subscribe(client, document, resume_after) {
            Ok(reply) => reply,
            Err(error) => {
                self.note_idle(document.id());
                return Err(error);
            }
        };
        self.idle.retain(|id| *id != document.id());
        self.clients.entry(client).or_default().add(Subscription::Document(document.id()));
        Ok(reply)
    }

    /// Ends the subscription of `client` to `document`; false when it had none. Messages
    /// already queued for the client may still arrive.
    pub fn unsubscribe_document(&mut self, client: C, document: DocumentId) -> bool {
        let removed = self
            .clients
            .get_mut(&client)
            .is_some_and(|state| state.remove(Subscription::Document(document)));
        if let Some(publisher) = self.documents.get_mut(&document) {
            publisher.unsubscribe(client);
        }
        self.note_idle(document);
        removed
    }

    /// Publishes the next delta of a document (sequence numbers +1, no gaps). Documents that no
    /// client subscribed to in this daemon instance keep nothing. Returns the subscribers to
    /// pull for.
    ///
    /// A delta that cannot be published (out of sequence, or not encodable) would leave the
    /// document's subscribers waiting for it forever: the document's publisher is dropped, its
    /// subscribers receive `unsubscribed` (`OVERRUN`) and subscribe again (from a snapshot),
    /// and the error is returned in [`Published::dropped`].
    pub fn publish(&mut self, delta: &Delta) -> Published<C> {
        let Some(publisher) = self.documents.get_mut(&delta.document) else {
            return Published { clients: Vec::new(), dropped: None };
        };
        match publisher.publish(delta) {
            Ok(()) => Published { clients: publisher.subscribers().collect(), dropped: None },
            Err(error) => {
                let clients = self.drop_document(delta.document, pb::UnsubscribedReason::Overrun);
                Published { clients, dropped: Some(error) }
            }
        }
    }

    /// Forgets a document's publisher; its subscribers receive `unsubscribed` for `reason`.
    /// Returns them.
    fn drop_document(&mut self, document: DocumentId, reason: pb::UnsubscribedReason) -> Vec<C> {
        self.idle.retain(|id| *id != document);
        let Some(publisher) = self.documents.remove(&document) else {
            return Vec::new();
        };
        let clients: Vec<C> = publisher.subscribers().collect();
        let notice = unsubscribed(pb::unsubscribed::Target::Document(document.to_wire()), reason);
        for client in &clients {
            if let Some(state) = self.clients.get_mut(client) {
                state.remove(Subscription::Document(document));
                state.notices.push_back(notice.clone());
            }
        }
        clients
    }

    /// The document was deleted: its subscribers receive `unsubscribed` (`DELETED`) and it keeps
    /// nothing. Returns the subscribers.
    pub fn document_deleted(&mut self, document: DocumentId) -> Vec<C> {
        self.drop_document(document, pb::UnsubscribedReason::Deleted)
    }

    /// Encoded bytes of the deltas `document` keeps for resuming subscribers (for tests and
    /// diagnostics).
    #[must_use]
    pub fn kept_delta_bytes(&self, document: DocumentId) -> usize {
        self.documents.get(&document).map_or(0, DocumentPublisher::kept_bytes)
    }

    /// The sequence number of the last delta published for `document`, while it keeps its
    /// publisher.
    #[must_use]
    pub fn published_seq(&self, document: DocumentId) -> Option<u64> {
        self.documents.get(&document).map(DocumentPublisher::seq)
    }

    /// The clients subscribed to `document` now, in client order.
    #[must_use]
    pub fn document_subscribers(&self, document: DocumentId) -> Vec<C> {
        self.documents
            .get(&document)
            .map(|publisher| publisher.subscribers().collect())
            .unwrap_or_default()
    }

    /// Remembers that `document` has no subscriber, and forgets the documents without one
    /// beyond [`SyncLimits::idle_documents`].
    fn note_idle(&mut self, document: DocumentId) {
        if !self.documents.get(&document).is_some_and(DocumentPublisher::is_idle) {
            return;
        }
        if !self.idle.contains(&document) {
            self.idle.push_back(document);
        }
        while self.idle.len() > self.limits.idle_documents {
            if let Some(oldest) = self.idle.pop_front() {
                self.documents.remove(&oldest);
            }
        }
    }

    // --- live screens (spec §7.4 kind 3) ------------------------------------------------------

    /// `client` watches the live screen of `run` (again): its next update is the whole screen.
    /// The daemon checks first that the run is running (`NOT_FOUND` otherwise). Returns true
    /// when `run` had no watcher before: the daemon then sends the host `watch_screen` for it,
    /// and the host starts with a reset (host.md).
    pub fn subscribe_screen(&mut self, client: C, run: RunId) -> bool {
        let target = self.limits.message_target;
        let screen = self.screens.entry(run).or_insert_with(|| LiveScreen::new(run, target));
        let first = screen.is_unwatched();
        screen.watch(client);
        self.clients.entry(client).or_default().add(Subscription::Screen(run));
        first
    }

    /// `client` stops watching `run`. Returns true when nobody watches it any more: the daemon
    /// then sends the host `watch_screen` to stop, and the relay forgets the screen.
    pub fn unsubscribe_screen(&mut self, client: C, run: RunId) -> bool {
        if let Some(state) = self.clients.get_mut(&client) {
            state.remove(Subscription::Screen(run));
        }
        let Some(screen) = self.screens.get_mut(&run) else { return false };
        if !screen.unwatch(client) || !screen.is_unwatched() {
            return false;
        }
        self.screens.remove(&run);
        true
    }

    /// Applies one part of a session host's screen update. Updates of a run nobody watches are
    /// ignored. Returns the watchers when the update is complete.
    pub fn screen_update(&mut self, update: &ScreenUpdate) -> Result<Vec<C>, SyncError> {
        let Some(screen) = self.screens.get_mut(&update.run) else {
            return Ok(Vec::new());
        };
        match screen.apply(update) {
            Ok(true) => Ok(screen.watchers().collect()),
            Ok(false) => Ok(Vec::new()),
            Err(error) => Err(SyncError::Screen { run: update.run, error }),
        }
    }

    /// The run is no longer live: its watchers receive `unsubscribed` (`FINISHED`; its output
    /// is now lines to fetch) and the relay forgets it. Returns the watchers.
    pub fn run_ended(&mut self, run: RunId) -> Vec<C> {
        let Some(screen) = self.screens.remove(&run) else { return Vec::new() };
        let clients: Vec<C> = screen.watchers().collect();
        let notice = unsubscribed(
            pb::unsubscribed::Target::ScreenRun(run.to_wire()),
            pb::UnsubscribedReason::Finished,
        );
        for client in &clients {
            if let Some(state) = self.clients.get_mut(client) {
                state.remove(Subscription::Screen(run));
                state.notices.push_back(notice.clone());
            }
        }
        clients
    }

    /// The runs somebody watches: after a session host reconnects, the daemon sends it
    /// `watch_screen` for its run if it is one of these.
    pub fn watched_runs(&self) -> impl Iterator<Item = RunId> + '_ {
        self.screens.keys().copied()
    }

    /// Whether somebody watches `run`.
    #[must_use]
    pub fn is_watched(&self, run: RunId) -> bool {
        self.screens.contains_key(&run)
    }

    /// The latest complete screen of a watched run, once the host has sent one.
    #[must_use]
    pub fn screen(&self, run: RunId) -> Option<&Screen> {
        self.screens.get(&run).and_then(LiveScreen::screen)
    }

    // --- kernel session status (spec §7.3) ------------------------------------------------------

    /// Subscribes `client` (again) to kernel session status: it receives every session of
    /// `sessions` (every kernel session the daemon holds), one per message, then the changes.
    pub fn subscribe_kernel_sessions<'a>(
        &mut self,
        client: C,
        sessions: impl IntoIterator<Item = &'a KernelSessionInfo>,
    ) -> Result<(), SyncError> {
        self.kernels.subscribe(client, sessions)?;
        self.clients.entry(client).or_default().add(Subscription::KernelSessions);
        Ok(())
    }

    /// Ends the kernel session subscription of `client`; false when it had none.
    pub fn unsubscribe_kernel_sessions(&mut self, client: C) -> bool {
        if let Some(state) = self.clients.get_mut(&client) {
            state.remove(Subscription::KernelSessions);
        }
        self.kernels.unsubscribe(client)
    }

    /// A kernel session was added or changed. Returns the subscribers.
    pub fn kernel_session_changed(
        &mut self,
        info: &KernelSessionInfo,
    ) -> Result<Vec<C>, SyncError> {
        self.kernels.changed(info)
    }

    /// `client` typed into the live kernel session `kernel` at `at_ms` (milliseconds since the
    /// Unix epoch; spec §4.6, client.md "Typing indicator"). Every kernel session status sent
    /// from now on carries it. Returns whether the subscribers are to learn it now, through
    /// [`Self::kernel_input_changed`] with the session's status: when the client that typed
    /// changed, or input was last reported two seconds ago or longer, so that steady typing
    /// never floods them.
    pub fn kernel_input(&mut self, kernel: KernelSessionId, client: C, at_ms: u64) -> bool {
        self.kernels.input(kernel, client, at_ms)
    }

    /// The last input of the kernel session `info` changed, its status did not: it is sent,
    /// unchanged, to the subscribers that `reads` the last input (client protocol 2.3) only,
    /// for whom it is news. Returns them.
    pub fn kernel_input_changed(
        &mut self,
        info: &KernelSessionInfo,
        reads: impl Fn(&C) -> bool,
    ) -> Result<Vec<C>, SyncError> {
        self.kernels.changed_for(info, reads)
    }

    // --- clients ------------------------------------------------------------------------------

    /// The client's connection is gone: all its subscriptions end. Returns the runs nobody
    /// watches any more, for which the daemon sends the host `watch_screen` to stop. Nothing
    /// else changes (spec §7.5: closing a connection never ends a kernel session).
    pub fn client_left(&mut self, client: C) -> Vec<RunId> {
        let Some(state) = self.clients.remove(&client) else { return Vec::new() };
        let mut unwatched = Vec::new();
        for subscription in state.subscriptions {
            match subscription {
                Subscription::Document(document) => {
                    if let Some(publisher) = self.documents.get_mut(&document) {
                        publisher.unsubscribe(client);
                    }
                    self.note_idle(document);
                }
                Subscription::Screen(run) => {
                    let unwatched_now = self.screens.get_mut(&run).is_some_and(|screen| {
                        screen.unwatch(client);
                        screen.is_unwatched()
                    });
                    if unwatched_now {
                        self.screens.remove(&run);
                        unwatched.push(run);
                    }
                }
                Subscription::KernelSessions => {
                    self.kernels.unsubscribe(client);
                }
            }
        }
        unwatched
    }

    /// The next stream message for `client`, if it has one: first the `unsubscribed` notices,
    /// then, round-robin over its subscriptions, a snapshot page or delta, a screen update part,
    /// or a kernel session status. The daemon calls it while the client's outbound queue has
    /// room, and again for the clients that the other functions return.
    pub fn next(&mut self, client: C) -> Option<StreamBody> {
        let Self { documents, screens, kernels, clients, .. } = &mut *self;
        let state = clients.get_mut(&client)?;
        if let Some(notice) = state.notices.pop_front() {
            return Some(StreamBody::Unsubscribed(notice));
        }
        let count = state.subscriptions.len();
        for step in 0..count {
            let index = (state.turn + step) % count;
            let subscription = state.subscriptions[index];
            let pulled = match subscription {
                Subscription::Document(document) => {
                    documents.get_mut(&document).and_then(|publisher| publisher.pull(client))
                }
                Subscription::Screen(run) => screens
                    .get_mut(&run)
                    .and_then(|screen| screen.pull(client))
                    .map(|part| Ok(StreamBody::Screen(part))),
                Subscription::KernelSessions => kernels.pull(client).map(Ok),
            };
            match pulled {
                None => {}
                Some(Ok(body)) => {
                    state.turn = index + 1;
                    return Some(body);
                }
                Some(Err(Overrun)) => {
                    state.subscriptions.remove(index);
                    state.turn = index;
                    let Subscription::Document(document) = subscription else { return None };
                    self.note_idle(document);
                    return Some(StreamBody::Unsubscribed(unsubscribed(
                        pb::unsubscribed::Target::Document(document.to_wire()),
                        pb::UnsubscribedReason::Overrun,
                    )));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
