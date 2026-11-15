//! One session's document publisher and the sink that drives it (spec §5.6, §6.3–§6.5).
//!
//! The [`Publisher`] of a session lives in a [`DocCore`] that only the session's worker thread
//! ever touches: the session runtime calls the [`DocSink`] there, and every document request
//! of a client reaches it as an engine call ([`DocPort`] → `SessionHandle::with_engine`),
//! which the worker runs between parse turns. The mutex around the core is therefore never
//! contended; it exists because the sink and the engine calls are two owners on one thread.
//!
//! What the core sends goes straight to the clients' [`Outlet`]s, in the order the publisher
//! appended it (contract C-1.2). It never takes the hub's lock and never waits.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use console_blocks::engine::EngineEvent;
use console_domain::{BlockId, BlockLifecycle, DocumentId, ExecEnv, TerminalSessionId, Timestamp};
use console_mux::publish::{AccessSource, Outbound, Publisher, PublisherLimits, SubscriberId};
use console_mux::session::{EngineAccess, SessionHandle, SessionInfo, SessionSink};
use console_protocol::{RemoteError, pb};

use super::events::EventQueue;
use crate::hub::error_frame;
use crate::outlet::Outlet;

/// The wall clock in milliseconds, as the session runtime uses it.
pub(crate) fn now() -> Timestamp {
    let since_epoch =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    Timestamp(u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX))
}

/// What one session's publisher needs, on the session's worker thread only.
pub struct DocCore {
    document: DocumentId,
    env: ExecEnv,
    limits: PublisherLimits,
    publisher: Publisher,
    /// Where each subscriber's messages go: subscriber `n` is connection `n`.
    routes: BTreeMap<SubscriberId, Arc<Outlet>>,
    out: Vec<Outbound>,
    /// Blocks evicted at the memory ceiling, for diagnostics (spec §5.6).
    evicted: u64,
    /// Added to every sequence number the publisher assigns: the last number of every
    /// publisher this one replaced. A replaced publisher counts from 1 again, and a client
    /// must never meet a number twice (spec §6.5 "Reliability"): with the offset the numbers
    /// of a document only ever grow, and a client that resumes from before the replacement
    /// gets a snapshot.
    base: u64,
}

impl std::fmt::Debug for DocCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocCore")
            .field("document", &self.document)
            .field("subscribers", &self.routes.len())
            .field("evicted", &self.evicted)
            .finish_non_exhaustive()
    }
}

impl DocCore {
    /// A publisher for `document` with no subscriber.
    pub fn new(document: DocumentId, env: ExecEnv, limits: PublisherLimits) -> DocCore {
        DocCore {
            document,
            env,
            limits,
            publisher: Publisher::new(document, limits),
            routes: BTreeMap::new(),
            out: Vec::new(),
            evicted: 0,
            base: 0,
        }
    }

    /// The last sequence number this document has assigned, offset included.
    pub fn seq(&self) -> u64 {
        self.base + self.publisher.seq()
    }

    /// Blocks evicted at the memory ceiling so far.
    pub fn evicted(&self) -> u64 {
        self.evicted
    }

    /// Number of subscribers.
    pub fn subscribers(&self) -> usize {
        self.routes.len()
    }

    /// Runs one publisher call. A panic inside it must not end the session or the daemon
    /// (spec §4.5): the publisher is replaced by a new one, and every subscriber is
    /// disconnected so that its client subscribes again and gets a snapshot.
    fn run(
        &mut self,
        engine: &mut dyn EngineAccess,
        call: impl FnOnce(&mut Self, &mut dyn EngineAccess),
    ) {
        self.refresh();
        let outcome = catch_unwind(AssertUnwindSafe(|| call(self, engine)));
        if outcome.is_err() {
            tracing::error!(document = %self.document, "the document publisher failed; subscribers are reset");
            self.reset("the document publisher failed");
            return;
        }
        self.deliver();
    }

    /// A new, empty publisher; every subscriber is disconnected and gets a snapshot when it
    /// subscribes again. Sequence numbers go on from where the old publisher stopped.
    fn reset(&mut self, why: &'static str) {
        for outlet in std::mem::take(&mut self.routes).into_values() {
            outlet.kick(why);
        }
        self.out.clear();
        self.base += self.publisher.seq();
        self.publisher = Publisher::new(self.document, self.limits);
    }

    /// Drops the subscribers whose client is gone, and reports every other subscriber's
    /// queue to the publisher (spec §6.4).
    fn refresh(&mut self) {
        let gone: Vec<SubscriberId> = self
            .routes
            .iter()
            .filter(|(_, outlet)| outlet.is_closed())
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            self.routes.remove(&id);
            // Answers for a connection that is gone are dropped.
            let mut discarded = Vec::new();
            self.publisher.unsubscribe(id, &mut discarded);
        }
        for (id, outlet) in &self.routes {
            self.publisher.set_backlog(*id, outlet.queued_bytes());
        }
    }

    /// Moves what the publisher appended to the clients' queues, in order, and tells the
    /// publisher how full each queue is now.
    fn deliver(&mut self) {
        let mut touched = BTreeSet::new();
        let base = self.base;
        for message in self.out.drain(..) {
            let subscriber = message.subscriber();
            let Some(outlet) = self.routes.get(&subscriber) else { continue };
            match message {
                Outbound::Reply { request_id, mut body, .. } => {
                    if let pb::server_frame::Body::DocumentSubscribe(page) = &mut body {
                        page.resume_seq += base;
                    }
                    outlet.reply(pb::ServerFrame { request_id, body: Some(body) });
                }
                Outbound::Stream { mut body, .. } => {
                    if let pb::server_frame::Body::DocumentDelta(delta) = &mut body {
                        delta.seq += base;
                    }
                    outlet.stream(pb::ServerFrame { request_id: 0, body: Some(body) });
                }
            }
            touched.insert(subscriber);
        }
        let slow = self.limits.max_pending_bytes_per_subscriber;
        let mut closed = false;
        for id in touched {
            let Some(outlet) = self.routes.get(&id) else { continue };
            closed |= outlet.is_closed();
            let queued = outlet.queued_bytes();
            self.publisher.set_backlog(id, queued);
            if queued >= slow {
                outlet.watch_drain();
            }
        }
        if closed {
            self.refresh();
        }
    }

    fn engine_events(
        &mut self,
        engine: &mut dyn EngineAccess,
        events: &[EngineEvent],
        at: Timestamp,
    ) {
        self.run(engine, |core, engine| {
            let mut source = AccessSource::new(engine, &core.env);
            core.publisher.on_engine_events(&mut source, events, at, &mut core.out);
        });
    }

    fn tick(&mut self, engine: &mut dyn EngineAccess, at: Timestamp) {
        self.run(engine, |core, engine| {
            let mut source = AccessSource::new(engine, &core.env);
            core.publisher.tick(&mut source, at, &mut core.out);
        });
    }

    /// Evicts closed top-level blocks, oldest first, until the document is below seven
    /// eighths of `budget`, and tells the publisher (spec §5.6, STATUS F-61). Open blocks are
    /// never evicted.
    fn evict(&mut self, engine: &mut dyn EngineAccess, used: usize, budget: usize) {
        let target = budget - budget / 8;
        let mut excess = used.saturating_sub(target);
        let memory = engine.memory();
        let sizes: BTreeMap<BlockId, usize> = memory.block_store_bytes.into_iter().collect();
        let candidates: Vec<BlockId> = engine
            .document()
            .blocks()
            .filter(|entry| {
                entry.envelope.parent.is_none()
                    && entry.envelope.lifecycle != BlockLifecycle::Active
            })
            .map(|entry| entry.envelope.id)
            .collect();
        let mut removed: Vec<BlockId> = Vec::new();
        for id in candidates {
            if excess == 0 {
                break;
            }
            let Ok(entries) = engine.evict(id) else { continue };
            for entry in entries {
                let freed = sizes.get(&entry.envelope.id).copied().unwrap_or(0);
                excess = excess.saturating_sub(freed.max(1));
                removed.push(entry.envelope.id);
            }
        }
        if removed.is_empty() {
            return;
        }
        self.evicted += removed.len() as u64;
        tracing::info!(document = %self.document, blocks = removed.len(), used, budget, "evicted closed blocks at the memory ceiling");
        let at = now();
        self.run(engine, |core, engine| {
            let mut source = AccessSource::new(engine, &core.env);
            core.publisher.on_blocks_removed(&mut source, &removed, at, &mut core.out);
        });
    }
}

fn lock(core: &Mutex<DocCore>) -> MutexGuard<'_, DocCore> {
    // A panic inside the core is caught where it can happen; the state stays consistent.
    core.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The sink of one session: drives its publisher and reports its state to the hub.
///
/// A sink that panics is dropped by the session runtime, and the session runs on without
/// one (`console_mux::session`, "Nothing else ends a session"). This sink notices that in its
/// destructor (it is dropped in the middle of a call) and tells the hub, which attaches a new
/// one (`Sessions::apply_events`): the hub keeps hearing the session's state, and the
/// publisher is rebuilt ([`SessionSink::on_attach`]).
pub struct DocSink {
    session: TerminalSessionId,
    core: Arc<Mutex<DocCore>>,
    events: Arc<EventQueue>,
    /// Set while a call runs; still set when the sink is dropped by a panic of the call.
    busy: bool,
    /// Test seam: the next `on_engine` panics while this is set.
    #[cfg(test)]
    pub(crate) fault: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Test seam: `on_attach` panics while this is set.
    #[cfg(test)]
    pub(crate) attach_fault: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl DocSink {
    /// The sink of `session`, whose document `core` publishes; its state goes to `events`.
    pub fn new(
        session: TerminalSessionId,
        core: Arc<Mutex<DocCore>>,
        events: Arc<EventQueue>,
    ) -> DocSink {
        DocSink {
            session,
            core,
            events,
            busy: false,
            #[cfg(test)]
            fault: None,
            #[cfg(test)]
            attach_fault: None,
        }
    }

    /// Runs one call with the panic marker set.
    fn call<R>(&mut self, call: impl FnOnce(&mut Self) -> R) -> R {
        self.busy = true;
        let value = call(self);
        self.busy = false;
        value
    }
}

impl Drop for DocSink {
    fn drop(&mut self) {
        if self.busy {
            // Dropped while a call ran: the call panicked and the runtime retired this sink.
            self.events.sink_lost(self.session);
        }
    }
}

impl SessionSink for DocSink {
    fn on_engine(&mut self, engine: &mut dyn EngineAccess, events: &[EngineEvent], at: Timestamp) {
        self.call(|sink| {
            #[cfg(test)]
            if sink.fault.as_ref().is_some_and(|fault| fault.swap(false, Ordering::SeqCst)) {
                panic!("test fault in the sink");
            }
            lock(&sink.core).engine_events(engine, events, at);
        });
    }

    fn on_state(&mut self, info: &SessionInfo) {
        self.call(|sink| sink.events.push(info));
    }

    fn next_deadline(&self) -> Option<Timestamp> {
        lock(&self.core).publisher.next_deadline()
    }

    fn on_deadline(&mut self, engine: &mut dyn EngineAccess, at: Timestamp) {
        self.call(|sink| lock(&sink.core).tick(engine, at));
    }

    fn on_attach(&mut self, engine: &mut dyn EngineAccess, info: &SessionInfo, at: Timestamp) {
        self.call(|sink| {
            #[cfg(test)]
            if sink.attach_fault.as_ref().is_some_and(|fault| fault.load(Ordering::SeqCst)) {
                panic!("test fault in on_attach");
            }
            let mut core = lock(&sink.core);
            // What the subscribers were told before is unknown: they start again.
            core.reset("the session's document was resynchronised");
            core.engine_events(engine, &[], at);
            drop(core);
            sink.events.push(info);
        });
    }

    fn on_memory_pressure(&mut self, engine: &mut dyn EngineAccess, used: usize, budget: usize) {
        self.call(|sink| lock(&sink.core).evict(engine, used, budget));
    }
}

/// The sink of a session whose document was given up: it only passes the session's state on,
/// which cannot fail, so that the hub keeps hearing the session (its end, the live count).
pub struct StateSink {
    events: Arc<EventQueue>,
}

impl StateSink {
    /// A sink that reports state to `events`, and nothing else.
    pub fn new(events: Arc<EventQueue>) -> StateSink {
        StateSink { events }
    }
}

impl SessionSink for StateSink {
    fn on_engine(&mut self, _: &mut dyn EngineAccess, _: &[EngineEvent], _: Timestamp) {}

    fn on_state(&mut self, info: &SessionInfo) {
        self.events.push(info);
    }
}

/// A document request of one client.
#[derive(Debug)]
pub enum DocRequest {
    /// `DocumentSubscribe`.
    Subscribe(pb::DocumentSubscribeRequest),
    /// `DocumentSetWindow`.
    SetWindow(pb::DocumentSetWindowRequest),
    /// `BlockRows`.
    Rows(pb::BlockRowsRequest),
    /// `DocumentUnsubscribe`.
    Unsubscribe,
}

/// Who answers a document request that travels to a session's worker as an engine call:
/// every request gets exactly one answer, whatever the worker does with the call and when.
///
/// * The call runs: it answers ([`CallState::run`]).
/// * The call is dropped without having run (the session was removed, its worker failed,
///   the runtime shut down) after the hub armed it: the call's destructor answers
///   `NOT_FOUND` ([`CallState::dropped`]).
/// * It is dropped before the hub armed it (refused by `with_engine`, or dropped by the
///   worker between being queued and being armed): the hub answers ([`CallState::arm`]).
///
/// One atomic decides which side answers; there is no window in between.
#[derive(Debug, Default)]
pub struct CallState(AtomicU8);

const PENDING: u8 = 0;
const ARMED: u8 = 1;
const RAN: u8 = 2;
const DROPPED: u8 = 3;

/// What the hub learns when it arms a queued call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Armed {
    /// The call is queued and will answer, whether it runs or is dropped.
    Yes,
    /// The call has run already and has answered.
    Ran,
    /// The call was dropped before it was armed: the hub answers.
    Dropped,
}

impl CallState {
    /// The call runs (it answers itself).
    pub fn run(&self) {
        self.0.store(RAN, Ordering::SeqCst);
    }

    /// The call is dropped without having run. `true` when the dropping side must answer.
    ///
    /// Every step is one compare-exchange, so the hub's [`arm`](Self::arm) can only happen
    /// entirely before or entirely after it: before, the state is `ARMED` and the destructor
    /// answers; after, the state is `DROPPED` and the hub learns [`Armed::Dropped`].
    pub fn dropped(&self) -> bool {
        match self.0.compare_exchange(PENDING, DROPPED, Ordering::SeqCst, Ordering::SeqCst) {
            // Not armed yet: the hub will find `DROPPED` and answer.
            Ok(_) => false,
            // Armed: only this side changes an armed state, so this exchange succeeds.
            Err(ARMED) => {
                self.0.compare_exchange(ARMED, DROPPED, Ordering::SeqCst, Ordering::SeqCst).is_ok()
            }
            // It ran (and answered), or was dropped already.
            Err(_) => false,
        }
    }

    /// The hub has queued the call.
    pub fn arm(&self) -> Armed {
        match self.0.compare_exchange(PENDING, ARMED, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => Armed::Yes,
            Err(RAN) => Armed::Ran,
            Err(_) => Armed::Dropped,
        }
    }
}

/// Carried by the engine call of one document request; see [`CallState`].
struct Ticket {
    outlet: Arc<Outlet>,
    request_id: u64,
    state: Arc<CallState>,
    ran: bool,
    /// The call ran to its end, and so has answered.
    answered: bool,
}

impl Ticket {
    /// The call ran to its end and answered.
    fn answered(&mut self) {
        self.answered = true;
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if !self.ran {
            if self.state.dropped() {
                let error = RemoteError::not_found("the session was removed");
                self.outlet.reply(error_frame(self.request_id, error));
            }
        } else if !self.answered {
            // The call panicked on the worker (the runtime catches it; the session carries
            // on): the request still gets its one answer.
            let error = RemoteError::internal("the request failed in the daemon");
            self.outlet.reply(error_frame(self.request_id, error));
        }
        self.outlet.call_done();
    }
}

/// How the hub reaches one session's document: the session's handle and its core. Cheap to
/// clone.
#[derive(Clone)]
pub struct DocPort {
    handle: SessionHandle,
    core: Arc<Mutex<DocCore>>,
    /// Set when the session's document is given up (its sink failed again and again): its
    /// requests are refused from then on.
    failed: Arc<std::sync::atomic::AtomicBool>,
}

impl std::fmt::Debug for DocPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocPort").field("session", &self.handle.id()).finish_non_exhaustive()
    }
}

impl DocPort {
    /// The port of the session behind `handle`, whose document `core` publishes.
    pub fn new(handle: SessionHandle, core: Arc<Mutex<DocCore>>) -> DocPort {
        DocPort { handle, core, failed: Arc::default() }
    }

    /// Hands a client's document request to the session's worker. The reply, and what the
    /// request causes, reach `outlet` from there, in the publisher's order. `Err` when the
    /// call could not be queued; nothing was sent then, and the caller answers.
    pub fn request(
        &self,
        outlet: &Arc<Outlet>,
        request_id: u64,
        request: DocRequest,
    ) -> Result<(), RemoteError> {
        if self.failed.load(Ordering::SeqCst) {
            return Err(RemoteError::internal("the document of this session is unavailable"));
        }
        outlet.call_started();
        let state = Arc::new(CallState::default());
        let mut ticket = Ticket {
            outlet: Arc::clone(outlet),
            request_id,
            state: Arc::clone(&state),
            ran: false,
            answered: false,
        };
        let core = Arc::clone(&self.core);
        let queued = self.handle.with_engine(Box::new(move |engine| {
            ticket.ran = true;
            ticket.state.run();
            lock(&core).serve(engine, &ticket.outlet, request_id, request);
            ticket.answered();
        }));
        match queued {
            Ok(()) => match state.arm() {
                Armed::Yes | Armed::Ran => Ok(()),
                // The worker dropped the call before it was armed (it failed, or the
                // session was removed meanwhile): nobody else answers.
                Armed::Dropped => Err(RemoteError::not_found("the session was removed")),
            },
            Err(error) => Err(super::session_error(&error)),
        }
    }

    /// The core this port reaches, for a sink that is attached anew.
    pub fn core(&self) -> Arc<Mutex<DocCore>> {
        Arc::clone(&self.core)
    }

    /// Gives the document up: its requests are refused from now on.
    pub fn fail(&self) {
        self.failed.store(true, Ordering::SeqCst);
    }

    /// Ends the subscription of `conn` without an answer (its connection is gone).
    pub fn unsubscribe_gone(&self, conn: u64) {
        let core = Arc::clone(&self.core);
        // A session that was removed has no subscription left to end.
        let _ = self.handle.with_engine(Box::new(move |_engine| {
            let mut core = lock(&core);
            core.routes.remove(&SubscriberId(conn));
            let mut discarded = Vec::new();
            core.publisher.unsubscribe(SubscriberId(conn), &mut discarded);
        }));
    }

    /// Tells the publisher how full its subscribers' queues are now: a queue has drained
    /// (spec §6.4). The worker then runs the publisher's work that waited for it.
    pub fn refresh_backlog(&self) {
        let core = Arc::clone(&self.core);
        // A session that was removed has nothing to refresh.
        let _ = self.handle.with_engine(Box::new(move |_engine| lock(&core).refresh()));
    }
}

impl DocCore {
    /// Serves one document request on the worker thread.
    fn serve(
        &mut self,
        engine: &mut dyn EngineAccess,
        outlet: &Arc<Outlet>,
        request_id: u64,
        request: DocRequest,
    ) {
        if outlet.is_closed() {
            return;
        }
        let subscriber = SubscriberId(outlet.conn());
        let at = now();
        let mut refused: Option<console_mux::publish::PublishError> = None;
        match request {
            DocRequest::Subscribe(mut request) => {
                // Numbers from before a publisher was replaced cannot be replayed.
                request.last_seq = request.last_seq.saturating_sub(self.base);
                let new = !self.routes.contains_key(&subscriber);
                self.routes.insert(subscriber, Arc::clone(outlet));
                self.run(engine, |core, engine| {
                    let mut source = AccessSource::new(engine, &core.env);
                    if let Err(error) = core.publisher.subscribe(
                        &mut source,
                        subscriber,
                        request_id,
                        &request,
                        at,
                        &mut core.out,
                    ) {
                        refused = Some(error);
                    }
                });
                if refused.is_some() && new {
                    self.routes.remove(&subscriber);
                }
            }
            DocRequest::SetWindow(request) => self.run(engine, |core, engine| {
                let mut source = AccessSource::new(engine, &core.env);
                if let Err(error) = core.publisher.set_window(
                    &mut source,
                    subscriber,
                    request_id,
                    &request,
                    at,
                    &mut core.out,
                ) {
                    refused = Some(error);
                }
            }),
            DocRequest::Rows(request) => self.run(engine, |core, engine| {
                let mut source = AccessSource::new(engine, &core.env);
                if let Err(error) = core.publisher.fetch_rows(
                    &mut source,
                    subscriber,
                    request_id,
                    &request,
                    at,
                    &mut core.out,
                ) {
                    refused = Some(error);
                }
            }),
            DocRequest::Unsubscribe => {
                self.run(engine, |core, _engine| {
                    core.publisher.unsubscribe(subscriber, &mut core.out);
                });
                self.routes.remove(&subscriber);
                let body =
                    pb::server_frame::Body::DocumentUnsubscribe(pb::DocumentUnsubscribeResponse {});
                outlet.reply(pb::ServerFrame { request_id, body: Some(body) });
            }
        }
        if let Some(error) = refused {
            outlet.reply(error_frame(request_id, error.to_remote()));
        }
    }
}

#[cfg(test)]
mod tests {
    use console_blocks::engine::RejectAll;
    use console_blocks::{BlockHistory, EngineConfig, SessionEngine};
    use console_domain::BlockKind;
    use console_terminal::DefaultScreen;

    use super::*;
    use crate::outlet::OutletLimits;

    type Engine = SessionEngine<DefaultScreen, BlockHistory>;

    fn engine(document: DocumentId) -> Engine {
        let config = EngineConfig { cols: 40, rows: 5, ..EngineConfig::default() };
        Engine::new(TerminalSessionId::new(), document, config, Box::new(RejectAll), BlockId::new)
            .expect("an engine")
    }

    fn feed(engine: &mut Engine, bytes: &[u8]) -> Vec<EngineEvent> {
        let (mut events, mut replies) = (Vec::new(), Vec::new());
        let mut fed = 0;
        while fed < bytes.len() {
            fed += engine.feed(&bytes[fed..], Timestamp(1), &mut events, &mut replies);
        }
        events
    }

    /// Commands with unverified OSC 133 marks: each closes a command block.
    fn commands(n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..n {
            out.extend_from_slice(b"\x1b]133;A\x07$ \x1b]133;B\x07");
            out.extend_from_slice(format!("cmd {i}\r\n\x1b]133;C\x07").as_bytes());
            for line in 0..20 {
                out.extend_from_slice(format!("output {i} line {line}\r\n").as_bytes());
            }
            out.extend_from_slice(b"\x1b]133;D;0\x07");
        }
        out.extend_from_slice(b"\x1b]133;A\x07$ ");
        out
    }

    fn outlet(conn: u64) -> (Arc<Outlet>, tokio::sync::mpsc::Receiver<crate::outlet::Queued>) {
        let (outlet, receiver) = Outlet::new(
            conn,
            OutletLimits { stream_frames: 4096, stream_bytes: 64 << 20, total_bytes: 64 << 20 },
        );
        (Arc::new(outlet), receiver)
    }

    fn frames(
        receiver: &mut tokio::sync::mpsc::Receiver<crate::outlet::Queued>,
    ) -> Vec<pb::ServerFrame> {
        let mut frames = Vec::new();
        while let Ok(queued) = receiver.try_recv() {
            frames.push(queued.frame);
        }
        frames
    }

    fn subscribe(document: DocumentId) -> DocRequest {
        DocRequest::Subscribe(pb::DocumentSubscribeRequest {
            document_id: document.to_bytes().to_vec(),
            last_seq: 0,
            window: Some(pb::ViewportWindow {
                follow_tail: true,
                tail_blocks: 8,
                ..Default::default()
            }),
            cols: 40,
            force_snapshot: false,
            layout_cols: 0,
        })
    }

    /// Spec §5.6, STATUS F-61: at the memory ceiling the oldest closed blocks go first, open
    /// blocks stay, and every subscriber is told with `block_removed`.
    #[test]
    fn memory_pressure_evicts_the_oldest_closed_blocks_and_tells_the_subscribers() {
        let document = DocumentId::new();
        let mut engine = engine(document);
        let events = feed(&mut engine, &commands(12));
        let core =
            Arc::new(Mutex::new(DocCore::new(document, ExecEnv::Host, PublisherLimits::default())));
        let mut sink = DocSink::new(
            TerminalSessionId::new(),
            Arc::clone(&core),
            Arc::new(EventQueue::default()),
        );
        sink.on_engine(&mut engine, &events, Timestamp(2));
        let (client, mut receiver) = outlet(5);
        lock(&core).serve(&mut engine, &client, 1, subscribe(document));
        assert!(!frames(&mut receiver).is_empty(), "the snapshot");

        let before: Vec<(BlockId, BlockKind, BlockLifecycle)> = engine
            .document()
            .blocks()
            .filter(|entry| entry.envelope.parent.is_none())
            .map(|entry| (entry.envelope.id, entry.envelope.kind, entry.envelope.lifecycle))
            .collect();
        let memory = engine.memory();
        let used = memory.document_bytes + memory.store_bytes + memory.transient_bytes;
        // A budget a little below what is used: some blocks must go, not all.
        let budget = used - used / 10;
        sink.on_memory_pressure(&mut engine, used, budget);

        let after: Vec<BlockId> = engine
            .document()
            .blocks()
            .filter(|entry| entry.envelope.parent.is_none())
            .map(|entry| entry.envelope.id)
            .collect();
        let gone: Vec<BlockId> =
            before.iter().map(|b| b.0).filter(|id| !after.contains(id)).collect();
        assert!(!gone.is_empty(), "something was evicted");
        assert!(after.len() > 1, "not everything was evicted");
        // Oldest first: what is gone is a prefix of the document.
        let prefix: Vec<BlockId> = before.iter().take(gone.len()).map(|b| b.0).collect();
        assert_eq!(gone, prefix);
        // Open blocks stay.
        for (id, _, lifecycle) in &before {
            if *lifecycle == BlockLifecycle::Active {
                assert!(after.contains(id));
            }
        }
        assert!(lock(&core).evicted() >= gone.len() as u64);

        // The subscriber was told about every top-level block that went.
        let removed: Vec<Vec<u8>> = frames(&mut receiver)
            .into_iter()
            .filter_map(|frame| match frame.body {
                Some(pb::server_frame::Body::DocumentDelta(delta)) => Some(delta.ops),
                _ => None,
            })
            .flatten()
            .filter_map(|op| match op.op {
                Some(pb::document_op::Op::BlockRemoved(id)) => Some(id),
                _ => None,
            })
            .collect();
        for id in &gone {
            assert!(removed.contains(&id.to_bytes().to_vec()), "no block_removed for {id}");
        }
    }

    /// A subscriber whose client is gone is dropped at the next call, and requests of a
    /// closed connection are not served.
    #[test]
    fn a_gone_client_is_unsubscribed() {
        let document = DocumentId::new();
        let mut engine = engine(document);
        let events = feed(&mut engine, &commands(2));
        let core =
            Arc::new(Mutex::new(DocCore::new(document, ExecEnv::Host, PublisherLimits::default())));
        let mut sink = DocSink::new(
            TerminalSessionId::new(),
            Arc::clone(&core),
            Arc::new(EventQueue::default()),
        );
        sink.on_engine(&mut engine, &events, Timestamp(2));
        let (client, _receiver) = outlet(5);
        lock(&core).serve(&mut engine, &client, 1, subscribe(document));
        assert_eq!(lock(&core).subscribers(), 1);
        client.kick("test");
        let events = feed(&mut engine, b"more\r\n");
        sink.on_engine(&mut engine, &events, Timestamp(3));
        assert_eq!(lock(&core).subscribers(), 0);
        assert_eq!(lock(&core).publisher.subscriber_count(), 0);
        lock(&core).serve(&mut engine, &client, 2, subscribe(document));
        assert_eq!(lock(&core).subscribers(), 0);
    }

    /// A refused request is answered with the publisher's typed error.
    #[test]
    fn a_refused_request_is_answered_with_a_typed_error() {
        let document = DocumentId::new();
        let mut engine = engine(document);
        let core =
            Arc::new(Mutex::new(DocCore::new(document, ExecEnv::Host, PublisherLimits::default())));
        let (client, mut receiver) = outlet(5);
        let set_window = DocRequest::SetWindow(pb::DocumentSetWindowRequest {
            document_id: document.to_bytes().to_vec(),
            window: None,
            cols: 40,
        });
        lock(&core).serve(&mut engine, &client, 7, set_window);
        let mut zero = subscribe(document);
        if let DocRequest::Subscribe(request) = &mut zero {
            request.cols = 0;
        }
        lock(&core).serve(&mut engine, &client, 8, zero);
        let codes: Vec<(u64, i32)> = frames(&mut receiver)
            .into_iter()
            .map(|frame| match frame.body {
                Some(pb::server_frame::Body::Error(error)) => (frame.request_id, error.code),
                other => panic!("expected an error, got {other:?}"),
            })
            .collect();
        let invalid = pb::ErrorCode::InvalidRequest as i32;
        assert_eq!(codes, [(7, invalid), (8, invalid)]);
        assert_eq!(lock(&core).subscribers(), 0, "a refused subscription leaves no route");
    }

    /// Every interleaving of "the hub arms the call" with "the worker runs it" or "the worker
    /// drops it" leaves exactly one side to answer (review finding 1: a worker that drops the
    /// call between queueing and arming).
    #[test]
    fn exactly_one_side_answers_a_document_request() {
        // Armed, then run: the call answers.
        let state = CallState::default();
        assert_eq!(state.arm(), Armed::Yes);
        state.run();
        assert!(!state.dropped());
        // Armed, then dropped: the destructor answers.
        let state = CallState::default();
        assert_eq!(state.arm(), Armed::Yes);
        assert!(state.dropped());
        // Dropped before it was armed: the hub answers, the destructor does not.
        let state = CallState::default();
        assert!(!state.dropped());
        assert_eq!(state.arm(), Armed::Dropped);
        // Run before it was armed: the call answered.
        let state = CallState::default();
        state.run();
        assert_eq!(state.arm(), Armed::Ran);
    }

    /// The same through the real types: a ticket whose call is dropped before the hub arms
    /// it sends nothing; the hub's answer is the only one.
    #[test]
    fn a_call_dropped_before_it_is_armed_is_answered_once() {
        let (client, mut receiver) = outlet(5);
        client.call_started();
        let state = Arc::new(CallState::default());
        let ticket = Ticket {
            outlet: Arc::clone(&client),
            request_id: 9,
            state: Arc::clone(&state),
            ran: false,
            answered: false,
        };
        drop(ticket);
        assert!(frames(&mut receiver).is_empty(), "the dropped call did not answer");
        assert_eq!(state.arm(), Armed::Dropped, "so the hub answers");
        assert_eq!(client.pending_calls(), 0);

        client.call_started();
        let state = Arc::new(CallState::default());
        let ticket = Ticket {
            outlet: Arc::clone(&client),
            request_id: 10,
            state: Arc::clone(&state),
            ran: false,
            answered: false,
        };
        assert_eq!(state.arm(), Armed::Yes);
        drop(ticket);
        let answered: Vec<u64> =
            frames(&mut receiver).iter().map(|frame| frame.request_id).collect();
        assert_eq!(answered, [10], "an armed call that is dropped answers itself");
    }

    /// A replaced publisher's numbers continue the old ones: a client never meets a number
    /// twice, and one that resumes from before the replacement gets a snapshot.
    #[test]
    fn sequence_numbers_keep_growing_across_a_reset() {
        let document = DocumentId::new();
        let mut engine = engine(document);
        let events = feed(&mut engine, &commands(3));
        let core =
            Arc::new(Mutex::new(DocCore::new(document, ExecEnv::Host, PublisherLimits::default())));
        let mut sink = DocSink::new(
            TerminalSessionId::new(),
            Arc::clone(&core),
            Arc::new(EventQueue::default()),
        );
        sink.on_engine(&mut engine, &events, Timestamp(2));
        let events = feed(&mut engine, b"more\r\n");
        sink.on_engine(&mut engine, &events, Timestamp(3));
        let before = lock(&core).seq();
        assert!(before > 0);
        let (old, _old_receiver) = outlet(4);
        lock(&core).serve(&mut engine, &old, 1, subscribe(document));
        lock(&core).reset("test");
        assert!(old.was_kicked(), "subscribers of the old publisher start again");

        let (client, mut receiver) = outlet(5);
        let mut resume = subscribe(document);
        if let DocRequest::Subscribe(request) = &mut resume {
            request.last_seq = before;
        }
        lock(&core).serve(&mut engine, &client, 2, resume);
        let events = feed(&mut engine, b"after\r\n");
        sink.on_engine(&mut engine, &events, Timestamp(4));
        let mut snapshot = None;
        let mut seqs = Vec::new();
        for frame in frames(&mut receiver) {
            match frame.body {
                Some(pb::server_frame::Body::DocumentSubscribe(page)) => {
                    snapshot = Some((page.snapshot, page.resume_seq));
                }
                Some(pb::server_frame::Body::DocumentDelta(delta)) => seqs.push(delta.seq),
                _ => {}
            }
        }
        let (is_snapshot, resume_seq) = snapshot.expect("a subscribe reply");
        assert!(is_snapshot, "numbers from before the reset cannot be replayed");
        assert!(resume_seq >= before);
        assert!(seqs.iter().all(|seq| *seq > before), "{seqs:?} after {before}");
    }

    /// Review round 2, finding 1: the hub arming and the worker dropping the call at the
    /// same moment. Each side is one compare-exchange, so only the two orders exist; both
    /// leave exactly one side to answer. A barrier releases both threads together, many
    /// times, so that both orders (and the closest overlaps) occur.
    #[test]
    fn arming_and_dropping_at_the_same_moment_leave_exactly_one_answer() {
        use std::sync::Barrier;
        let rounds = 20_000;
        let (mut hub_answered, mut drop_answered) = (0, 0);
        for _ in 0..rounds {
            let state = Arc::new(CallState::default());
            let barrier = Arc::new(Barrier::new(2));
            let worker = {
                let (state, barrier) = (Arc::clone(&state), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    state.dropped()
                })
            };
            barrier.wait();
            let armed = state.arm();
            let destructor_answers = worker.join().expect("no panic");
            let hub_answers = armed == Armed::Dropped;
            assert_ne!(armed, Armed::Ran, "the call never ran");
            assert!(
                hub_answers != destructor_answers,
                "exactly one answer: hub {hub_answers}, destructor {destructor_answers}"
            );
            hub_answered += usize::from(hub_answers);
            drop_answered += usize::from(destructor_answers);
        }
        eprintln!(
            "of {rounds} races the hub answered {hub_answered}, the destructor {drop_answered}"
        );
    }

    /// Review round 2, finding 3: a call that panics on the worker still answers.
    #[test]
    fn a_call_that_panics_answers_internal() {
        let (client, mut receiver) = outlet(5);
        client.call_started();
        let state = Arc::new(CallState::default());
        let mut ticket = Ticket {
            outlet: Arc::clone(&client),
            request_id: 11,
            state: Arc::clone(&state),
            ran: false,
            answered: false,
        };
        assert_eq!(state.arm(), Armed::Yes);
        let call = move || {
            ticket.ran = true;
            ticket.state.run();
            panic!("a defect while serving");
        };
        assert!(catch_unwind(AssertUnwindSafe(call)).is_err());
        let answers: Vec<(u64, i32)> = frames(&mut receiver)
            .into_iter()
            .map(|frame| match frame.body {
                Some(pb::server_frame::Body::Error(error)) => (frame.request_id, error.code),
                other => panic!("expected an error, got {other:?}"),
            })
            .collect();
        assert_eq!(answers, [(11, pb::ErrorCode::Internal as i32)]);
        assert_eq!(client.pending_calls(), 0);
    }
}
