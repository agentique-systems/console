//! The daemon's state: clients, terminal sessions, toy resources, and the idle and stop
//! conditions (spec §6.1–§6.5, §6.7).
//!
//! One [`Hub`] exists per daemon, behind a mutex that is never held across an `.await`. All of
//! its methods are synchronous and do no I/O: a reply or stream event is *queued* on the
//! client's bounded [`Outlet`] and written by that client's connection task. Sessions are
//! [`Sessions`]: the hub only ever queues work for a session's own threads; no engine or
//! publisher call is made under the hub's lock, and no session thread ever takes it.
//!
//! What the hub guarantees:
//!
//! * **Resources belong to the daemon, never to a connection** (spec §4.5 invariant: "losing a
//!   client connection MUST NOT terminate a resource"). Removing a client touches only that
//!   client's bookkeeping: its queue and its subscriptions.
//! * **A slow client never delays anyone else.** Queues are bounded and filled with `try_send`.
//!   A client that does not keep up with its *event stream* is disconnected; it reconnects
//!   and resumes by sequence number (spec §6.5 "Reliability").
//! * **A fast client is never disconnected for being fast.** Replies are not dropped and do
//!   not disconnect: while a client's queue is above [`Limits::reply_pause_mark`] its
//!   connection task stops reading requests, so the requests wait in the transport (spec §6.4
//!   "bounded input and output queues").
//! * **Replay and live events never overlap or leave a gap.** A subscription's reply, its
//!   replay, and every later event are queued under the same lock, in order. An event that a
//!   request causes is queued before the reply to that request; see [`Hub::handle`].
//! * **A resource's self-tick timer ends with the resource**, at once, and with the daemon.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use console_domain::ResourceId;
use console_protocol::{Channel, RemoteError, pb};
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::outlet::{Outlet, OutletLimits, Queued};
use crate::sessions::{DocRequest, Sessions};
use crate::toy::{Event, EventLog, Resume};

/// Identifies one accepted connection for the lifetime of the daemon. Never reused.
pub type ConnId = u64;

/// The hub as the daemon's tasks share it.
pub type SharedHub = Arc<Mutex<Hub>>;

/// Locks the hub. A panic in one task while it held the lock must not take the daemon down
/// with it (brief: "never panic the daemon"), so a poisoned lock is used as it is: every
/// method leaves the state consistent before it can panic on anything but a bug.
pub fn lock(hub: &Mutex<Hub>) -> MutexGuard<'_, Hub> {
    hub.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why the daemon stops serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// No client and no live resource for the configured time (spec §6.7).
    Idle,
    /// A client sent `DaemonStop`.
    Requested,
    /// A console control event or signal arrived in `--foreground` mode.
    ControlEvent,
}

/// Limits and timeouts of one daemon. Everything here is *(tunable)*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// How long a new connection may take to deliver its complete `Hello`.
    pub hello_timeout: Duration,
    /// How long a connection may hold an incomplete frame before it is closed, so a slow peer
    /// cannot pin one frame of memory indefinitely (spec §13.2 "protocol validation").
    pub frame_stall_timeout: Duration,
    /// How long a closing connection gets to write what is already queued for it.
    pub flush_timeout: Duration,
    /// Frames queued per client before a further *stream event* disconnects it as too slow.
    /// Replies are held back earlier instead; see [`Limits::reply_pause_mark`].
    pub outbound_queue_frames: usize,
    /// Bytes queued per client beyond which a further *stream event* disconnects it as too
    /// slow (spec §6.4). With [`reply_pause_bytes`](Self::reply_pause_bytes) and
    /// [`max_pending_calls`](Self::max_pending_calls) this bounds what a client that does not
    /// read can make the daemon hold.
    pub outbound_queue_bytes: usize,
    /// Bytes queued for a client at which its connection stops reading requests, until the
    /// queue is down to a quarter of it.
    pub reply_pause_bytes: usize,
    /// Requests of one client that may wait on session workers for their replies (document
    /// requests); the connection reads no further request until one is answered.
    pub max_pending_calls: usize,
    /// Connections served at the same time; further ones are refused with `QUOTA_EXCEEDED`.
    pub max_connections: usize,
    /// Events each toy resource retains for replay.
    pub toy_log_capacity: usize,
    /// Toy resources that may exist at the same time.
    pub max_toys: usize,
    /// Shortest self-tick period a toy resource may ask for.
    pub min_tick_interval: Duration,
    /// Longest self-tick period a toy resource may ask for.
    pub max_tick_interval: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            hello_timeout: Duration::from_secs(5),
            frame_stall_timeout: Duration::from_secs(30),
            flush_timeout: Duration::from_secs(2),
            // Larger than `toy_log_capacity`, so a full replay plus its reply always fits
            // into an empty queue.
            outbound_queue_frames: 2048,
            outbound_queue_bytes: 4 * 1024 * 1024,
            reply_pause_bytes: 2 * 1024 * 1024,
            max_pending_calls: 32,
            max_connections: 256,
            toy_log_capacity: 1024,
            max_toys: 64,
            min_tick_interval: Duration::from_millis(10),
            max_tick_interval: Duration::from_secs(3600),
        }
    }
}

impl Limits {
    /// The sizes at which a frame disconnects a client. The whole queue of a client, replies
    /// and every document's frames together, holds at most
    /// [`max_client_bytes`](Self::max_client_bytes).
    #[must_use]
    pub fn outlet(&self) -> OutletLimits {
        OutletLimits {
            stream_frames: self.outbound_queue_frames,
            stream_bytes: self.outbound_queue_bytes,
            total_bytes: self.max_client_bytes(),
        }
    }

    /// The most bytes queued for one client, whatever it subscribes to: the stream's share,
    /// plus room for the replies that are on their way when the connection pauses (spec
    /// §6.4). A frame beyond it disconnects the client.
    #[must_use]
    pub fn max_client_bytes(&self) -> usize {
        self.outbound_queue_bytes.saturating_add(self.reply_pause_bytes)
    }

    /// Whether a connection whose queue holds `frames` frames and `bytes` bytes, with
    /// `calls` requests waiting on session workers, stops reading requests (spec §6.4).
    #[must_use]
    pub fn should_pause(&self, frames: usize, bytes: usize, calls: usize) -> bool {
        frames >= self.reply_pause_mark()
            || bytes >= self.reply_pause_bytes
            || calls >= self.max_pending_calls
    }

    /// Whether a paused connection reads requests again.
    #[must_use]
    pub fn may_resume(&self, frames: usize, bytes: usize, calls: usize) -> bool {
        frames <= self.reply_resume_mark()
            && bytes <= self.reply_pause_bytes / 4
            && calls < self.max_pending_calls
    }

    /// Queue length at which a connection stops reading further requests (spec §6.4
    /// "bounded input and output queues"): half the queue. The client is not disconnected;
    /// its requests simply wait in the transport until it has read some replies.
    #[must_use]
    pub fn reply_pause_mark(&self) -> usize {
        (self.outbound_queue_frames / 2).max(1)
    }

    /// Queue length at or below which a paused connection reads requests again.
    #[must_use]
    pub fn reply_resume_mark(&self) -> usize {
        self.reply_pause_mark() / 4
    }
}

/// Who this daemon is, as reported in `HelloAck` and `DaemonStatus`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The daemon's version string.
    pub version: String,
    /// The release channel it serves (spec §6.7).
    pub channel: Channel,
    /// Its process ID.
    pub pid: u32,
    /// 16 random bytes chosen when the process started (`HelloAck.daemon_instance_id`,
    /// contract C-1.5): a client that finds another value is talking to another process.
    pub instance_id: [u8; 16],
}

impl Identity {
    /// The identity of this process: `instance_id` from the system's random source.
    ///
    /// # Errors
    ///
    /// The system has no random source.
    pub fn of_this_process(
        version: String,
        channel: Channel,
    ) -> Result<Identity, getrandom::Error> {
        let mut instance_id = [0; 16];
        getrandom::fill(&mut instance_id)?;
        Ok(Identity { version, channel, pid: std::process::id(), instance_id })
    }
}

/// What the connection task does after the hub handled a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Keep serving the connection.
    Continue,
    /// Keep serving, and start the self-tick timer of a toy resource that was just created.
    StartTicker {
        /// The resource to tick.
        toy: ResourceId,
        /// The tick period.
        period: Duration,
    },
    /// Write what is queued, then close the connection.
    Close,
}

/// The connection task's side of one client's outbound queue.
#[derive(Debug)]
pub struct ClientLink {
    /// Frames to write to the client, in order.
    pub frames: mpsc::Receiver<Queued>,
    /// The queue itself: its backlog, its wake-ups, and whether the client was kicked.
    pub outlet: Arc<Outlet>,
}

/// A daemon-owned counter with its event log and the clients that follow it.
#[derive(Debug)]
struct Toy {
    log: EventLog,
    subscribers: BTreeSet<ConnId>,
    /// The self-tick timer task, if the counter ticks by itself.
    ticker: Option<AbortHandle>,
}

impl Toy {
    /// Ends the self-tick timer now, whatever its period is.
    fn stop_ticker(&mut self) {
        if let Some(ticker) = self.ticker.take() {
            ticker.abort();
        }
    }
}

impl Drop for Toy {
    fn drop(&mut self) {
        // A destroyed resource must not leave its timer behind until the next tick.
        self.stop_ticker();
    }
}

/// Counts one live self-tick timer task for as long as it exists. The task owns it, so the
/// count goes down when the task ends in any way: finished, aborted, or dropped with the
/// runtime.
#[derive(Debug)]
pub struct TickerGuard(Arc<AtomicUsize>);

impl Drop for TickerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The daemon's state. See the module documentation.
#[derive(Debug)]
pub struct Hub {
    identity: Identity,
    limits: Limits,
    /// `None`: the daemon never exits because it is idle.
    idle_exit: Option<Duration>,
    started: Instant,
    next_conn: ConnId,
    /// Connections that were accepted and are not closed yet, with or without a handshake. A
    /// connection that is still shaking hands keeps the daemon from exiting idle.
    connections: BTreeSet<ConnId>,
    clients: HashMap<ConnId, Arc<Outlet>>,
    sessions: Sessions,
    /// When the stop was requested, for the shutdown's grace (spec §4.5, §6.6).
    stop_requested_at: Option<std::time::Instant>,
    toys: BTreeMap<ResourceId, Toy>,
    /// How many self-tick timer tasks exist right now.
    live_tickers: Arc<AtomicUsize>,
    /// The instant the daemon exits unless something connects or is created before it.
    idle_deadline: watch::Sender<Option<Instant>>,
    stop: watch::Sender<Option<StopReason>>,
}

/// The two conditions the serving loop waits for.
#[derive(Debug)]
pub struct HubSignals {
    /// The current idle deadline; `None` while the daemon is not idle.
    pub idle_deadline: watch::Receiver<Option<Instant>>,
    /// Set once, when the daemon stops serving.
    pub stop: watch::Receiver<Option<StopReason>>,
}

fn reply(request_id: u64, body: Reply) -> pb::ServerFrame {
    pb::ServerFrame { request_id, body: Some(body) }
}

/// An error frame; `request_id` 0 when it answers no particular request.
pub fn error_frame(request_id: u64, error: RemoteError) -> pb::ServerFrame {
    reply(request_id, Reply::Error(error.into()))
}

fn toy_event(toy: ResourceId, event: Event) -> pb::ServerFrame {
    reply(
        0,
        Reply::ToyEvent(pb::ToyEvent {
            resource_id: toy.to_bytes().to_vec(),
            seq: event.seq,
            value: event.value,
        }),
    )
}

impl Hub {
    /// A hub with no clients and no resources, serving `sessions`. The idle deadline starts
    /// running at once.
    pub fn new(
        identity: Identity,
        limits: Limits,
        idle_exit: Option<Duration>,
        sessions: Sessions,
    ) -> (Hub, HubSignals) {
        let (idle_deadline, idle_rx) = watch::channel(None);
        let (stop, stop_rx) = watch::channel(None);
        let mut hub = Hub {
            identity,
            limits,
            idle_exit,
            started: Instant::now(),
            next_conn: 1,
            connections: BTreeSet::new(),
            clients: HashMap::new(),
            sessions,
            stop_requested_at: None,
            toys: BTreeMap::new(),
            live_tickers: Arc::new(AtomicUsize::new(0)),
            idle_deadline,
            stop,
        };
        hub.update_idle();
        (hub, HubSignals { idle_deadline: idle_rx, stop: stop_rx })
    }

    /// Who this daemon is.
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The limits this daemon runs with.
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Why the daemon is stopping, once it is.
    pub fn stop_reason(&self) -> Option<StopReason> {
        *self.stop.borrow()
    }

    /// Connections that completed the handshake and are still served.
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Connections that were accepted and are not closed yet, with or without a handshake.
    /// This is what [`Limits::max_connections`] bounds.
    pub fn connection_count(&self) -> usize {
        self.connections.len()
    }

    /// Live resources: sessions that may still have a process, and toy resources.
    pub fn resource_count(&self) -> usize {
        self.toys.len() + self.sessions.live_count()
    }

    /// The daemon's sessions.
    pub fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    /// When the stop was requested, once it was.
    pub fn stop_requested_at(&self) -> Option<std::time::Instant> {
        self.stop_requested_at
    }

    /// The outbound queue of a client, while it is one.
    pub fn outlet(&self, conn: ConnId) -> Option<Arc<Outlet>> {
        self.clients.get(&conn).cloned()
    }

    /// Passes on the session states the workers reported (the pump task calls it when the
    /// queue has entries): `SessionEvent`s to the watchers, the idle condition, retention.
    pub fn session_events(&mut self) {
        let mut frames = Vec::new();
        self.sessions.apply_events(|conn, frame| frames.push((conn, frame)));
        for (conn, frame) in frames {
            self.send_stream(conn, frame);
        }
        self.update_idle();
    }

    // --- connections ---------------------------------------------------------------------

    /// Registers an accepted connection. `None` when the daemon already serves
    /// [`Limits::max_connections`]; the caller refuses the connection.
    pub fn connection_opened(&mut self) -> Option<ConnId> {
        if self.connections.len() >= self.limits.max_connections {
            return None;
        }
        let conn = self.next_conn;
        self.next_conn += 1;
        self.connections.insert(conn);
        self.update_idle();
        Some(conn)
    }

    /// The connection completed the handshake: it is a client from now on and gets an
    /// outbound queue.
    pub fn client_joined(&mut self, conn: ConnId) -> ClientLink {
        let (outlet, frames) = Outlet::new(conn, self.limits.outlet());
        let outlet = Arc::new(outlet);
        self.clients.insert(conn, Arc::clone(&outlet));
        ClientLink { frames, outlet }
    }

    /// How many frames are queued for a client and not yet taken by its writer. `None` when
    /// the connection is not a client (any more).
    pub fn backlog(&self, conn: ConnId) -> Option<usize> {
        self.clients.get(&conn)?.backlog()
    }

    /// Closes the client's outbound queue: what is queued can still be written, nothing new is
    /// added, and its subscriptions end (documents, session events, toys; waiting row
    /// requests are dropped). Resources are not touched (spec §4.5 invariant).
    pub fn client_left(&mut self, conn: ConnId) {
        if let Some(outlet) = self.clients.remove(&conn) {
            outlet.close();
            self.sessions.client_left(&outlet);
        }
        for toy in self.toys.values_mut() {
            toy.subscribers.remove(&conn);
        }
    }

    /// The connection is gone. This is the whole effect of a client closing, crashing, or
    /// being killed: its bookkeeping is removed (spec §4.5 invariant).
    pub fn connection_closed(&mut self, conn: ConnId) {
        self.client_left(conn);
        self.connections.remove(&conn);
        self.update_idle();
    }

    /// Queues the reply to a request. Never blocks and never disconnects a client for sending
    /// requests quickly: the connection task stops reading requests at
    /// [`Limits::reply_pause_mark`], and replies may use the slots that stream events may not,
    /// so there is room for the replies to the requests that were already read.
    fn send_reply(&mut self, conn: ConnId, frame: pb::ServerFrame) {
        let Some(outlet) = self.clients.get(&conn) else { return };
        if !outlet.reply(frame) && outlet.is_closed() {
            self.client_left(conn);
        }
    }

    /// Queues a stream event. Never blocks: a client whose queue already holds
    /// [`Limits::outbound_queue_frames`] frames or [`Limits::outbound_queue_bytes`] bytes is
    /// not keeping up and is disconnected ([`Outlet::stream`]). It reconnects and resumes by
    /// sequence number (spec §6.5 "Reliability"); nobody else waits.
    fn send_stream(&mut self, conn: ConnId, frame: pb::ServerFrame) {
        let Some(outlet) = self.clients.get(&conn) else { return };
        if !outlet.stream(frame) && outlet.is_closed() {
            self.client_left(conn);
        }
    }

    /// Queues an error that answers no request, for example for a frame that could not be
    /// decoded (spec §13.2 "protocol validation with typed errors").
    pub fn protocol_error(&mut self, conn: ConnId, error: RemoteError) {
        self.send_reply(conn, error_frame(0, error));
    }

    // --- idle and stop -------------------------------------------------------------------

    fn is_idle(&self) -> bool {
        self.connections.is_empty() && self.toys.is_empty() && self.sessions.live_count() == 0
    }

    /// Arms the idle deadline when the daemon becomes idle and disarms it on activity
    /// (spec §6.7). The deadline is one value that the serving loop sleeps on; nothing polls
    /// (spec §2.4 M-07).
    fn update_idle(&mut self) {
        let idle = self.is_idle();
        let idle_exit = self.idle_exit;
        self.idle_deadline.send_if_modified(|deadline| match (idle, *deadline, idle_exit) {
            (true, None, Some(after)) => {
                // An idle time too long to be represented as an instant means "never".
                *deadline = Instant::now().checked_add(after);
                deadline.is_some()
            }
            (false, Some(_), _) => {
                *deadline = None;
                true
            }
            _ => false,
        });
    }

    /// Called when the idle timer fires. Returns `true`, and stops the daemon, if it is still
    /// idle and the deadline has really passed.
    pub fn try_idle_exit(&mut self) -> bool {
        let due = self.idle_deadline.borrow().is_some_and(|deadline| Instant::now() >= deadline);
        if due && self.is_idle() {
            self.request_stop(StopReason::Idle);
            true
        } else {
            false
        }
    }

    /// Stops the daemon. The first reason wins. The self-tick timers end at once, and every
    /// session is asked to end gracefully (spec §4.5, §6.6); what has not ended when the
    /// daemon has stopped serving is ended by force ([`Sessions::finish`]).
    pub fn request_stop(&mut self, reason: StopReason) {
        let first = self.stop.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(reason);
                true
            } else {
                false
            }
        });
        if first {
            self.stop_requested_at = Some(std::time::Instant::now());
            self.sessions.terminate_all();
        }
        for toy in self.toys.values_mut() {
            toy.stop_ticker();
        }
    }

    // --- toy resources -------------------------------------------------------------------

    /// Advances a toy counter by one and queues the event for its subscribers. `None` when the
    /// resource does not exist.
    fn advance(&mut self, id: ResourceId) -> Option<Event> {
        let toy = self.toys.get_mut(&id)?;
        let event = toy.log.append(toy.log.value().wrapping_add(1));
        let subscribers: Vec<ConnId> = toy.subscribers.iter().copied().collect();
        let frame = toy_event(id, event);
        for conn in subscribers {
            self.send_stream(conn, frame.clone());
        }
        Some(event)
    }

    /// One self-tick of a toy resource. Returns `false` when the timer should end: the
    /// resource is gone or the daemon is stopping.
    pub fn tick(&mut self, id: ResourceId) -> bool {
        self.stop_reason().is_none() && self.advance(id).is_some()
    }

    /// A token for a self-tick timer task that is about to be started; the task keeps it for
    /// as long as it exists. See [`Hub::ticker_count`].
    pub fn ticker_guard(&self) -> TickerGuard {
        self.live_tickers.fetch_add(1, Ordering::SeqCst);
        TickerGuard(Arc::clone(&self.live_tickers))
    }

    /// Hands the hub the means to end a resource's self-tick timer. The hub ends it when the
    /// resource is destroyed or the daemon stops, and at once if either has already happened.
    pub fn ticker_started(&mut self, id: ResourceId, ticker: AbortHandle) {
        match self.toys.get_mut(&id) {
            Some(toy) if self.stop.borrow().is_none() => {
                toy.stop_ticker();
                toy.ticker = Some(ticker);
            }
            _ => ticker.abort(),
        }
    }

    /// How many self-tick timer tasks exist: at most one per live self-ticking resource, plus
    /// tasks that were just told to end and have not been dropped by the runtime yet.
    pub fn ticker_count(&self) -> usize {
        self.live_tickers.load(Ordering::SeqCst)
    }

    fn toy_create(&mut self, request: &pb::ToyCreateRequest) -> Result<(Reply, Next), RemoteError> {
        let period = Duration::from_millis(u64::from(request.tick_interval_ms));
        let (shortest, longest) = (self.limits.min_tick_interval, self.limits.max_tick_interval);
        if request.tick_interval_ms != 0 && !(shortest..=longest).contains(&period) {
            return Err(RemoteError::invalid_request(format!(
                "tick_interval_ms must be 0 or between {} and {}",
                shortest.as_millis(),
                longest.as_millis()
            )));
        }
        if self.toys.len() >= self.limits.max_toys {
            return Err(RemoteError::new(
                pb::ErrorCode::QuotaExceeded,
                format!("at most {} toy resources may exist", self.limits.max_toys),
            ));
        }
        let id = ResourceId::new();
        let log = EventLog::new(self.limits.toy_log_capacity);
        self.toys.insert(id, Toy { log, subscribers: BTreeSet::new(), ticker: None });
        self.update_idle();
        tracing::info!(resource = %id, tick_ms = request.tick_interval_ms, "toy resource created");
        let body = Reply::ToyCreate(pb::ToyCreateResponse { resource_id: id.to_bytes().to_vec() });
        let next = if request.tick_interval_ms == 0 {
            Next::Continue
        } else {
            Next::StartTicker { toy: id, period }
        };
        Ok((body, next))
    }

    fn toy_list(&self) -> Reply {
        let resources = self
            .toys
            .iter()
            .map(|(id, toy)| pb::ToyInfo {
                resource_id: id.to_bytes().to_vec(),
                last_seq: toy.log.last_seq(),
                value: toy.log.value(),
            })
            .collect();
        Reply::ToyList(pb::ToyListResponse { resources })
    }

    /// Looks a resource ID from the wire up.
    fn toy_id(&self, bytes: &[u8]) -> Result<ResourceId, RemoteError> {
        let id = ResourceId::from_bytes(bytes)?;
        if self.toys.contains_key(&id) {
            Ok(id)
        } else {
            Err(RemoteError::not_found(format!("no toy resource {id}")))
        }
    }

    /// Subscribes `conn` and queues the reply followed by the replay, so that nothing can get
    /// between them (spec §6.5 "Reliability").
    fn toy_subscribe(
        &mut self,
        conn: ConnId,
        request_id: u64,
        request: &pb::ToySubscribeRequest,
    ) -> Result<(), RemoteError> {
        let id = self.toy_id(&request.resource_id)?;
        let backlog = self.backlog(conn);
        let (Some(toy), Some(backlog)) = (self.toys.get_mut(&id), backlog) else {
            // `toy_id` just found the resource, and only clients send requests.
            return Err(RemoteError::internal("subscription state is inconsistent"));
        };
        // A replay must fit into the part of the client's queue that stream events may use,
        // behind its reply; otherwise the subscription itself would overflow the queue and
        // disconnect the client, forever. A snapshot is always one frame.
        let free = self.limits.outbound_queue_frames.saturating_sub(backlog);
        let (response, replay) = match toy.log.resume(request.last_seq) {
            Resume::Replay(events) if events.len() < free => {
                let response = pb::ToySubscribeResponse {
                    snapshot: false,
                    resume_seq: request.last_seq,
                    snapshot_value: 0,
                };
                (response, events)
            }
            _ => {
                let response = pb::ToySubscribeResponse {
                    snapshot: true,
                    resume_seq: toy.log.last_seq(),
                    snapshot_value: toy.log.value(),
                };
                (response, Vec::new())
            }
        };
        toy.subscribers.insert(conn);
        self.send_reply(conn, reply(request_id, Reply::ToySubscribe(response)));
        for event in replay {
            self.send_stream(conn, toy_event(id, event));
        }
        Ok(())
    }

    // --- requests ------------------------------------------------------------------------

    /// Handles one request of a client and queues its reply, which always echoes the
    /// request's ID (spec §6.5, ADR-010).
    ///
    /// **Ordering guarantee.** Everything a request causes is queued for a client in the
    /// order it happened, under one lock:
    ///
    /// * a stream event that a request causes is queued for every subscriber *before* the
    ///   reply to that request. So a client that both subscribes to a resource and changes
    ///   it (`ToyBump`) receives the event first and the reply second, and by the time it has
    ///   the reply it has already been sent every event up to the sequence number in it;
    /// * the reply to `ToySubscribe` is queued before the replay, and the replay before any
    ///   later live event, so the stream has no gap and no duplicate.
    ///
    /// The caller must not hand over further requests of a connection while
    /// [`Hub::backlog`] is at or above [`Limits::reply_pause_mark`]: that is what keeps room
    /// for replies (the connection task waits for its writer instead).
    pub fn handle(&mut self, conn: ConnId, frame: pb::ClientFrame) -> Next {
        let request_id = frame.request_id;
        if request_id == 0 {
            // ID 0 marks stream events, so a reply could not be told from one.
            let error = RemoteError::invalid_request("request_id must not be 0");
            self.send_reply(conn, error_frame(0, error));
            return Next::Close;
        }
        let Some(body) = frame.body else {
            // An arm this daemon's schema does not know, or no body at all.
            let error = RemoteError::invalid_request("the request has no known body");
            self.send_reply(conn, error_frame(request_id, error));
            return Next::Close;
        };

        let outcome: Result<(Reply, Next), RemoteError> = match body {
            Request::Hello(_) => {
                Err(RemoteError::invalid_request("the handshake is already complete"))
            }
            Request::Ping(ping) => {
                Ok((Reply::Ping(pb::PingResponse { nonce: ping.nonce }), Next::Continue))
            }
            Request::DaemonStatus(_) => Ok((self.status(), Next::Continue)),
            Request::DaemonStop(stop) => self.daemon_stop(&stop),
            Request::ToyCreate(create) => self.toy_create(&create),
            Request::ToyList(_) => Ok((self.toy_list(), Next::Continue)),
            Request::ToyBump(bump) => self.toy_id(&bump.resource_id).and_then(|id| {
                let event = self
                    .advance(id)
                    .ok_or_else(|| RemoteError::not_found(format!("no toy resource {id}")))?;
                Ok((Reply::ToyBump(pb::ToyBumpResponse { seq: event.seq }), Next::Continue))
            }),
            Request::ToySubscribe(subscribe) => {
                match self.toy_subscribe(conn, request_id, &subscribe) {
                    // The reply and the replay are already queued, in order.
                    Ok(()) => return Next::Continue,
                    Err(error) => Err(error),
                }
            }
            Request::ToyDestroy(destroy) => self.toy_id(&destroy.resource_id).map(|id| {
                self.toys.remove(&id);
                self.update_idle();
                tracing::info!(resource = %id, "toy resource destroyed");
                (Reply::ToyDestroy(pb::ToyDestroyResponse {}), Next::Continue)
            }),
            Request::SessionCreate(create) => {
                let created = self.sessions.create(conn, &frame.operation_id, &create);
                self.update_idle();
                created.map(|session| {
                    let body =
                        Reply::SessionCreate(pb::SessionCreateResponse { session: Some(session) });
                    (body, Next::Continue)
                })
            }
            Request::SessionList(_) => {
                let sessions = self.sessions.list();
                Ok((Reply::SessionList(pb::SessionListResponse { sessions }), Next::Continue))
            }
            Request::SessionInput(input) => {
                self.sessions.input(conn, &frame.operation_id, &input).map(|input_seq| {
                    (Reply::SessionInput(pb::SessionInputResponse { input_seq }), Next::Continue)
                })
            }
            Request::SessionResize(resize) => {
                self.sessions.resize(conn, &resize).map(|(cols, rows)| {
                    (Reply::SessionResize(pb::SessionResizeResponse { cols, rows }), Next::Continue)
                })
            }
            Request::SessionTerminate(terminate) => {
                self.sessions.terminate(conn, &frame.operation_id, &terminate).map(|()| {
                    (Reply::SessionTerminate(pb::SessionTerminateResponse {}), Next::Continue)
                })
            }
            Request::SessionSubscribe(_) => {
                let sessions = self.sessions.watch(conn);
                Ok((
                    Reply::SessionSubscribe(pb::SessionSubscribeResponse { sessions }),
                    Next::Continue,
                ))
            }
            Request::DocumentSubscribe(request) => {
                let document = request.document_id.clone();
                return self.document(conn, request_id, &document, DocRequest::Subscribe(request));
            }
            Request::DocumentSetWindow(request) => {
                let document = request.document_id.clone();
                return self.document(conn, request_id, &document, DocRequest::SetWindow(request));
            }
            Request::BlockRows(request) => {
                let document = request.document_id.clone();
                return self.document(conn, request_id, &document, DocRequest::Rows(request));
            }
            Request::DocumentUnsubscribe(request) => {
                return self.document(
                    conn,
                    request_id,
                    &request.document_id,
                    DocRequest::Unsubscribe,
                );
            }
        };

        match outcome {
            Ok((body, next)) => {
                self.send_reply(conn, reply(request_id, body));
                next
            }
            Err(error) => {
                self.send_reply(conn, error_frame(request_id, error));
                Next::Continue
            }
        }
    }

    /// A document request: handed to the session's worker, which answers it (in the
    /// publisher's order, contract C-1.2). Only a request that cannot be handed over is
    /// answered here.
    fn document(
        &mut self,
        conn: ConnId,
        request_id: u64,
        document: &[u8],
        request: DocRequest,
    ) -> Next {
        let Some(outlet) = self.outlet(conn) else { return Next::Continue };
        if let Err(error) = self.sessions.document(&outlet, request_id, document, request) {
            self.send_reply(conn, error_frame(request_id, error));
        }
        Next::Continue
    }

    fn status(&self) -> Reply {
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Reply::DaemonStatus(pb::DaemonStatusResponse {
            daemon_version: self.identity.version.clone(),
            channel: self.identity.channel.as_str().to_owned(),
            pid: self.identity.pid,
            uptime_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            client_count: count(self.client_count()),
            live_resource_count: count(self.resource_count()),
        })
    }

    /// `DaemonStop`: refused while live resources (running sessions, toys) exist unless
    /// forced, because stopping the daemon ends them (spec §4.5, §6.7).
    fn daemon_stop(&mut self, stop: &pb::DaemonStopRequest) -> Result<(Reply, Next), RemoteError> {
        let live = self.resource_count();
        if live > 0 && !stop.force {
            return Err(RemoteError::permission_denied(format!(
                "{live} live resource(s) would end with the daemon; repeat with force to stop anyway"
            )));
        }
        tracing::info!(live_resources = live, force = stop.force, "stop requested by a client");
        self.request_stop(StopReason::Requested);
        Ok((Reply::DaemonStop(pb::DaemonStopResponse {}), Next::Close))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        Identity {
            version: "9.9.9".into(),
            channel: Channel::dev(),
            pid: 4242,
            instance_id: [7; 16],
        }
    }

    fn hub_with(limits: Limits, idle_exit: Option<Duration>) -> (Hub, HubSignals) {
        Hub::new(identity(), limits, idle_exit, crate::sessions::test_sessions())
    }

    fn hub() -> (Hub, HubSignals) {
        hub_with(Limits::default(), Some(Duration::from_secs(600)))
    }

    /// A connected client and the frames queued for it.
    struct Peer {
        conn: ConnId,
        link: ClientLink,
        next_request: u64,
        /// Stream events that were queued ahead of a reply, as `(seq, value)`.
        seen: Vec<(u64, u64)>,
    }

    fn stream_event(frame: pb::ServerFrame) -> (u64, u64) {
        assert_eq!(frame.request_id, 0, "stream events carry request ID 0");
        match frame.body {
            Some(Reply::ToyEvent(event)) => (event.seq, event.value),
            other => panic!("unexpected stream frame {other:?}"),
        }
    }

    impl Peer {
        fn join(hub: &mut Hub) -> Peer {
            let conn = hub.connection_opened().expect("below the connection limit");
            Peer::on(hub, conn)
        }

        fn on(hub: &mut Hub, conn: ConnId) -> Peer {
            Peer { conn, link: hub.client_joined(conn), next_request: 1, seen: Vec::new() }
        }

        /// Sends a request and returns what the hub decided plus the reply body. A request can
        /// cause an event for its own sender, which is queued ahead of the reply.
        fn call(&mut self, hub: &mut Hub, body: Request) -> (Next, Reply) {
            let request_id = self.next_request;
            self.next_request += 1;
            let frame = pb::ClientFrame { request_id, operation_id: Vec::new(), body: Some(body) };
            let next = hub.handle(self.conn, frame);
            loop {
                let frame = self.link.frames.try_recv().expect("a reply is queued").frame;
                if frame.request_id == 0 {
                    self.seen.push(stream_event(frame));
                    continue;
                }
                assert_eq!(frame.request_id, request_id, "the reply echoes the request ID");
                return (next, frame.body.expect("a reply has a body"));
            }
        }

        fn ok(&mut self, hub: &mut Hub, body: Request) -> Reply {
            let (next, reply) = self.call(hub, body);
            assert!(!matches!(reply, Reply::Error(_)), "unexpected error: {reply:?}");
            assert_ne!(next, Next::Close);
            reply
        }

        fn err(&mut self, hub: &mut Hub, body: Request) -> pb::ErrorCode {
            match self.call(hub, body).1 {
                Reply::Error(error) => RemoteError::from(error).code,
                other => panic!("expected an error, got {other:?}"),
            }
        }

        fn create(&mut self, hub: &mut Hub) -> Vec<u8> {
            let create = Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms: 0 });
            match self.ok(hub, create) {
                Reply::ToyCreate(created) => created.resource_id,
                other => panic!("unexpected reply {other:?}"),
            }
        }

        fn bump(&mut self, hub: &mut Hub, toy: &[u8]) -> u64 {
            let bump = Request::ToyBump(pb::ToyBumpRequest { resource_id: toy.to_vec() });
            match self.ok(hub, bump) {
                Reply::ToyBump(bumped) => bumped.seq,
                other => panic!("unexpected reply {other:?}"),
            }
        }

        fn subscribe(
            &mut self,
            hub: &mut Hub,
            toy: &[u8],
            last_seq: u64,
        ) -> pb::ToySubscribeResponse {
            let subscribe = Request::ToySubscribe(pb::ToySubscribeRequest {
                resource_id: toy.to_vec(),
                last_seq,
            });
            match self.ok(hub, subscribe) {
                Reply::ToySubscribe(response) => response,
                other => panic!("unexpected reply {other:?}"),
            }
        }

        /// Every stream event queued so far, as `(seq, value)`.
        fn events(&mut self) -> Vec<(u64, u64)> {
            let mut events = std::mem::take(&mut self.seen);
            while let Ok(queued) = self.link.frames.try_recv() {
                events.push(stream_event(queued.frame));
            }
            events
        }

        fn status(&mut self, hub: &mut Hub) -> pb::DaemonStatusResponse {
            match self.ok(hub, Request::DaemonStatus(pb::DaemonStatusRequest {})) {
                Reply::DaemonStatus(status) => status,
                other => panic!("unexpected reply {other:?}"),
            }
        }
    }

    #[test]
    fn ping_echoes_the_nonce() {
        let (mut hub, _signals) = hub();
        let mut peer = Peer::join(&mut hub);
        let reply = peer.ok(&mut hub, Request::Ping(pb::PingRequest { nonce: 77 }));
        assert_eq!(reply, Reply::Ping(pb::PingResponse { nonce: 77 }));
    }

    #[test]
    fn status_reports_identity_clients_and_resources() {
        let (mut hub, _signals) = hub();
        let mut a = Peer::join(&mut hub);
        let _b = Peer::join(&mut hub);
        // A connection that has not completed the handshake is not a client.
        let _handshaking = hub.connection_opened().unwrap();
        a.create(&mut hub);

        let status = a.status(&mut hub);
        assert_eq!(status.daemon_version, "9.9.9");
        assert_eq!(status.channel, "dev");
        assert_eq!(status.pid, 4242);
        assert_eq!(status.client_count, 2);
        assert_eq!(status.live_resource_count, 1);
    }

    #[test]
    fn events_are_numbered_from_one_without_gaps() {
        let (mut hub, _signals) = hub();
        let mut peer = Peer::join(&mut hub);
        let toy = peer.create(&mut hub);
        let response = peer.subscribe(&mut hub, &toy, 0);
        assert_eq!((response.snapshot, response.resume_seq), (false, 0));
        for expected in 1..=5 {
            assert_eq!(peer.bump(&mut hub, &toy), expected);
        }
        assert_eq!(peer.events(), [(1, 1), (2, 2), (3, 3), (4, 4), (5, 5)]);
    }

    /// The fields of a snapshot must not be confused with each other: the counter is given a
    /// value that differs from its sequence number.
    #[test]
    fn replay_and_snapshot_carry_the_right_fields() {
        let limits = Limits { toy_log_capacity: 3, ..Limits::default() };
        let (mut hub, _signals) = hub_with(limits, None);
        let mut peer = Peer::join(&mut hub);
        let toy = peer.create(&mut hub);
        let id = ResourceId::from_bytes(&toy).unwrap();
        hub.toys.get_mut(&id).unwrap().log = EventLog::with_value(3, 500);
        for _ in 0..5 {
            peer.bump(&mut hub, &toy);
        }

        // Events 3, 4, 5 are retained: a subscriber at 3 gets a replay of 4 and 5.
        let response = peer.subscribe(&mut hub, &toy, 3);
        assert_eq!((response.snapshot, response.resume_seq), (false, 3));
        assert_eq!(peer.events(), [(4, 504), (5, 505)]);

        // A subscriber at 1 needs event 2, which is gone: snapshot at 5 with value 505.
        let response = peer.subscribe(&mut hub, &toy, 1);
        assert!(response.snapshot);
        assert_eq!((response.resume_seq, response.snapshot_value), (5, 505));
        assert!(peer.events().is_empty(), "a snapshot is not followed by a replay");

        // The stream continues right after the snapshot, once per subscriber.
        peer.bump(&mut hub, &toy);
        assert_eq!(peer.events(), [(6, 506)]);
    }

    #[test]
    fn several_subscribers_see_the_same_events() {
        let (mut hub, _signals) = hub();
        let mut a = Peer::join(&mut hub);
        let mut b = Peer::join(&mut hub);
        let toy = a.create(&mut hub);
        a.subscribe(&mut hub, &toy, 0);
        a.bump(&mut hub, &toy);
        a.bump(&mut hub, &toy);
        // `b` arrives late and catches up through the replay.
        b.subscribe(&mut hub, &toy, 0);
        a.bump(&mut hub, &toy);
        assert_eq!(a.events(), [(1, 1), (2, 2), (3, 3)]);
        assert_eq!(b.events(), [(1, 1), (2, 2), (3, 3)]);
    }

    /// Spec §4.5 invariant: losing a client connection must not terminate a resource.
    #[test]
    fn a_closed_connection_removes_only_its_own_bookkeeping() {
        let (mut hub, _signals) = hub();
        let mut a = Peer::join(&mut hub);
        let mut b = Peer::join(&mut hub);
        let toy = a.create(&mut hub);
        a.subscribe(&mut hub, &toy, 0);
        b.subscribe(&mut hub, &toy, 0);

        hub.connection_closed(a.conn);

        let status = b.status(&mut hub);
        assert_eq!((status.client_count, status.live_resource_count), (1, 1));
        assert_eq!(b.bump(&mut hub, &toy), 1);
        assert_eq!(b.events(), [(1, 1)]);
        let id = ResourceId::from_bytes(&toy).unwrap();
        assert_eq!(hub.toys[&id].subscribers.iter().copied().collect::<Vec<_>>(), [b.conn]);
    }

    #[test]
    fn a_client_that_does_not_drain_its_queue_is_disconnected_and_others_are_not_delayed() {
        let limits = Limits { outbound_queue_frames: 8, ..Limits::default() };
        let (mut hub, _signals) = hub_with(limits, None);
        let mut slow = Peer::join(&mut hub);
        let mut fast = Peer::join(&mut hub);
        let toy = fast.create(&mut hub);
        slow.subscribe(&mut hub, &toy, 0);
        fast.subscribe(&mut hub, &toy, 0);

        let mut seen = Vec::new();
        for _ in 0..20 {
            fast.bump(&mut hub, &toy);
            seen.extend(fast.events());
        }
        assert_eq!(seen.iter().map(|e| e.0).collect::<Vec<_>>(), (1..=20).collect::<Vec<_>>());

        // The slow client got what fitted, was told to go, and is no longer a client.
        assert_eq!(slow.events().len(), 8);
        assert!(!hub.clients.contains_key(&slow.conn));
        assert_eq!(fast.status(&mut hub).client_count, 1);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let notified = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), slow.link.outlet.kicked()).await
        });
        assert!(notified.is_ok(), "the connection task of a disconnected client must be notified");
    }

    #[test]
    fn a_replay_that_does_not_fit_into_the_queue_becomes_a_snapshot() {
        let limits = Limits { outbound_queue_frames: 4, toy_log_capacity: 16, ..Limits::default() };
        let (mut hub, _signals) = hub_with(limits, None);
        let mut peer = Peer::join(&mut hub);
        let toy = peer.create(&mut hub);
        for _ in 0..10 {
            peer.bump(&mut hub, &toy);
        }
        // Ten events plus the reply do not fit into a queue of four.
        let response = peer.subscribe(&mut hub, &toy, 0);
        assert!(response.snapshot);
        assert_eq!((response.resume_seq, response.snapshot_value), (10, 10));
        assert!(hub.clients.contains_key(&peer.conn), "the subscription must not disconnect");
        // Three events plus the reply do fit.
        let response = peer.subscribe(&mut hub, &toy, 7);
        assert!(!response.snapshot);
        assert_eq!(peer.events(), [(8, 8), (9, 9), (10, 10)]);
    }

    #[test]
    fn unknown_and_malformed_resource_ids_are_typed_errors() {
        let (mut hub, _signals) = hub();
        let mut peer = Peer::join(&mut hub);
        let missing = ResourceId::new().to_bytes().to_vec();
        let bump = |id: &[u8]| Request::ToyBump(pb::ToyBumpRequest { resource_id: id.to_vec() });
        assert_eq!(peer.err(&mut hub, bump(&missing)), pb::ErrorCode::NotFound);
        assert_eq!(peer.err(&mut hub, bump(&[1, 2, 3])), pb::ErrorCode::InvalidRequest);
        let subscribe = Request::ToySubscribe(pb::ToySubscribeRequest {
            resource_id: missing.clone(),
            last_seq: 0,
        });
        assert_eq!(peer.err(&mut hub, subscribe), pb::ErrorCode::NotFound);
        let destroy = Request::ToyDestroy(pb::ToyDestroyRequest { resource_id: missing });
        assert_eq!(peer.err(&mut hub, destroy), pb::ErrorCode::NotFound);
    }

    #[test]
    fn toy_limits_are_enforced_with_typed_errors() {
        let limits = Limits { max_toys: 2, ..Limits::default() };
        let (mut hub, _signals) = hub_with(limits, None);
        let mut peer = Peer::join(&mut hub);
        peer.create(&mut hub);
        peer.create(&mut hub);
        let create =
            |tick_interval_ms| Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms });
        assert_eq!(peer.err(&mut hub, create(0)), pb::ErrorCode::QuotaExceeded);
        // Faster than the shortest allowed tick.
        assert_eq!(peer.err(&mut hub, create(1)), pb::ErrorCode::InvalidRequest);
    }

    #[test]
    fn a_ticking_resource_asks_for_its_timer_and_ticks_until_destroyed() {
        let (mut hub, _signals) = hub();
        let mut peer = Peer::join(&mut hub);
        let create = Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms: 20 });
        let (next, reply) = peer.call(&mut hub, create);
        let Reply::ToyCreate(created) = reply else { panic!("unexpected reply {reply:?}") };
        let id = ResourceId::from_bytes(&created.resource_id).unwrap();
        assert_eq!(next, Next::StartTicker { toy: id, period: Duration::from_millis(20) });

        peer.subscribe(&mut hub, &created.resource_id, 0);
        assert!(hub.tick(id));
        assert!(hub.tick(id));
        assert_eq!(peer.events(), [(1, 1), (2, 2)]);

        let destroy =
            Request::ToyDestroy(pb::ToyDestroyRequest { resource_id: created.resource_id });
        peer.ok(&mut hub, destroy);
        assert!(!hub.tick(id), "the timer of a destroyed resource ends");
    }

    #[test]
    fn stop_is_refused_with_live_resources_unless_forced() {
        let (mut hub, signals) = hub();
        let mut peer = Peer::join(&mut hub);
        let toy = peer.create(&mut hub);
        let stop = |force| Request::DaemonStop(pb::DaemonStopRequest { force });

        assert_eq!(peer.err(&mut hub, stop(false)), pb::ErrorCode::PermissionDenied);
        assert_eq!(*signals.stop.borrow(), None);

        // Without the resource a plain stop works.
        peer.ok(&mut hub, Request::ToyDestroy(pb::ToyDestroyRequest { resource_id: toy }));
        let (next, reply) = peer.call(&mut hub, stop(false));
        assert_eq!(reply, Reply::DaemonStop(pb::DaemonStopResponse {}));
        assert_eq!(next, Next::Close);
        assert_eq!(*signals.stop.borrow(), Some(StopReason::Requested));
    }

    #[test]
    fn a_forced_stop_works_with_live_resources() {
        let (mut hub, signals) = hub();
        let mut peer = Peer::join(&mut hub);
        peer.create(&mut hub);
        let (next, reply) =
            peer.call(&mut hub, Request::DaemonStop(pb::DaemonStopRequest { force: true }));
        assert_eq!(reply, Reply::DaemonStop(pb::DaemonStopResponse {}));
        assert_eq!(next, Next::Close);
        assert_eq!(*signals.stop.borrow(), Some(StopReason::Requested));
    }

    #[test]
    fn requests_without_a_usable_id_or_body_close_the_connection() {
        let (mut hub, _signals) = hub();
        let mut peer = Peer::join(&mut hub);

        let ping = Some(Request::Ping(pb::PingRequest { nonce: 1 }));
        let zero = pb::ClientFrame { request_id: 0, operation_id: Vec::new(), body: ping };
        assert_eq!(hub.handle(peer.conn, zero), Next::Close);
        let reply = peer.link.frames.try_recv().unwrap().frame;
        assert!(
            matches!(reply.body, Some(Reply::Error(e)) if e.code == pb::ErrorCode::InvalidRequest as i32)
        );

        let empty = pb::ClientFrame { request_id: 9, operation_id: Vec::new(), body: None };
        assert_eq!(hub.handle(peer.conn, empty), Next::Close);
        let reply = peer.link.frames.try_recv().unwrap().frame;
        assert_eq!(reply.request_id, 9);
        assert!(
            matches!(reply.body, Some(Reply::Error(e)) if e.code == pb::ErrorCode::InvalidRequest as i32)
        );
    }

    #[test]
    fn a_second_hello_is_an_error_that_keeps_the_connection() {
        let (mut hub, _signals) = hub();
        let mut peer = Peer::join(&mut hub);
        let (next, reply) = peer.call(&mut hub, Request::Hello(pb::Hello::default()));
        assert_eq!(next, Next::Continue);
        assert!(matches!(reply, Reply::Error(e) if e.code == pb::ErrorCode::InvalidRequest as i32));

        let (next, reply) =
            peer.call(&mut hub, Request::SessionList(pb::SessionListRequest::default()));
        assert_eq!(next, Next::Continue);
        assert_eq!(reply, Reply::SessionList(pb::SessionListResponse { sessions: Vec::new() }));
    }

    #[test]
    fn the_connection_limit_refuses_further_connections() {
        let limits = Limits { max_connections: 2, ..Limits::default() };
        let (mut hub, _signals) = hub_with(limits, None);
        let first = hub.connection_opened().unwrap();
        let _second = hub.connection_opened().unwrap();
        assert_eq!(hub.connection_opened(), None);
        hub.connection_closed(first);
        assert!(hub.connection_opened().is_some());
    }

    // --- replies and backpressure (spec §6.4) ----------------------------------------------

    #[test]
    fn the_pause_and_resume_marks_leave_room_for_replies() {
        let limits = Limits::default();
        assert_eq!((limits.reply_pause_mark(), limits.reply_resume_mark()), (1024, 256));
        assert!(limits.reply_pause_mark() < limits.outbound_queue_frames);
        let tiny = Limits { outbound_queue_frames: 1, ..Limits::default() };
        assert_eq!((tiny.reply_pause_mark(), tiny.reply_resume_mark()), (1, 0));
    }

    /// A client is disconnected for not keeping up with stream events, never for a reply:
    /// replies have room that stream events may not use.
    #[test]
    fn a_reply_finds_room_in_a_queue_that_stream_events_have_filled() {
        let limits = Limits { outbound_queue_frames: 8, ..Limits::default() };
        let (mut hub, _signals) = hub_with(limits, None);
        let mut slow = Peer::join(&mut hub);
        let mut driver = Peer::join(&mut hub);
        let toy = driver.create(&mut hub);
        slow.subscribe(&mut hub, &toy, 0);
        assert_eq!(hub.backlog(slow.conn), Some(0));
        for _ in 0..8 {
            driver.bump(&mut hub, &toy);
        }
        // As many stream events as the queue may hold.
        assert_eq!(hub.backlog(slow.conn), Some(8));

        let ping = Some(Request::Ping(pb::PingRequest { nonce: 5 }));
        let request = pb::ClientFrame { request_id: 77, operation_id: Vec::new(), body: ping };
        assert_eq!(hub.handle(slow.conn, request), Next::Continue);
        assert_eq!(hub.backlog(slow.conn), Some(9), "the reply was queued");
        assert_eq!(hub.client_count(), 2, "nobody was disconnected for a reply");

        // One more stream event is one too many: that is the client not keeping up.
        driver.bump(&mut hub, &toy);
        assert_eq!(hub.backlog(slow.conn), None);
        assert_eq!(hub.client_count(), 1);

        // What was queued stays in order for its writer: the events, then the reply.
        let mut queued = Vec::new();
        while let Ok(item) = slow.link.frames.try_recv() {
            queued.push(item.frame.request_id);
        }
        assert_eq!(queued, [0, 0, 0, 0, 0, 0, 0, 0, 77]);
    }

    /// Requests that arrive faster than their replies are taken produce a backlog that the
    /// connection task can see and wait on; the hub itself never refuses or drops a reply
    /// below the pause mark.
    #[test]
    fn the_backlog_counts_queued_frames_and_shrinks_as_the_writer_takes_them() {
        let (mut hub, _signals) = hub();
        let conn = hub.connection_opened().unwrap();
        assert_eq!(hub.backlog(conn), None, "not a client before the handshake");
        let mut link = hub.client_joined(conn);
        let pause = hub.limits().reply_pause_mark();
        for request_id in 1..=pause as u64 {
            let ping = Some(Request::Ping(pb::PingRequest { nonce: request_id }));
            let request = pb::ClientFrame { request_id, operation_id: Vec::new(), body: ping };
            assert_eq!(hub.handle(conn, request), Next::Continue);
        }
        assert_eq!(hub.backlog(conn), Some(pause));
        for expected in 1..=pause as u64 {
            assert_eq!(link.frames.try_recv().unwrap().frame.request_id, expected, "in order");
        }
        assert_eq!(hub.backlog(conn), Some(0));
        hub.connection_closed(conn);
        assert_eq!(hub.backlog(conn), None);
    }

    // --- self-tick timers ------------------------------------------------------------------

    /// A stand-in for a resource's timer task: counted like one, and it would run forever.
    fn spawn_timer(hub: &Hub) -> tokio::task::JoinHandle<()> {
        let guard = hub.ticker_guard();
        tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        })
    }

    fn create_ticking(peer: &mut Peer, hub: &mut Hub) -> ResourceId {
        let create = Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms: 3_600_000 });
        match peer.ok(hub, create) {
            Reply::ToyCreate(created) => ResourceId::from_bytes(&created.resource_id).unwrap(),
            other => panic!("unexpected reply {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_timer_ends_with_its_resource_and_with_the_daemon_whatever_its_period() {
        let (mut hub, _signals) = hub();
        let mut peer = Peer::join(&mut hub);

        // Destroying the resource ends its timer, an hour before its first tick.
        let toy = create_ticking(&mut peer, &mut hub);
        let timer = spawn_timer(&hub);
        hub.ticker_started(toy, timer.abort_handle());
        assert_eq!(hub.ticker_count(), 1);
        let destroy =
            Request::ToyDestroy(pb::ToyDestroyRequest { resource_id: toy.to_bytes().to_vec() });
        peer.ok(&mut hub, destroy);
        assert!(timer.await.unwrap_err().is_cancelled());
        assert_eq!(hub.ticker_count(), 0);

        // A timer that is handed over for a resource that is already gone ends at once.
        let late = spawn_timer(&hub);
        hub.ticker_started(toy, late.abort_handle());
        assert!(late.await.unwrap_err().is_cancelled());
        assert_eq!(hub.ticker_count(), 0);

        // Stopping the daemon ends the timers of the resources that are left.
        let kept = create_ticking(&mut peer, &mut hub);
        let timer = spawn_timer(&hub);
        hub.ticker_started(kept, timer.abort_handle());
        assert_eq!(hub.ticker_count(), 1);
        hub.request_stop(StopReason::Requested);
        assert!(timer.await.unwrap_err().is_cancelled());
        assert_eq!(hub.ticker_count(), 0);

        // And one that arrives after the stop is not kept either.
        let after_stop = spawn_timer(&hub);
        hub.ticker_started(kept, after_stop.abort_handle());
        assert!(after_stop.await.unwrap_err().is_cancelled());
        assert_eq!(hub.ticker_count(), 0);
    }

    #[test]
    fn tick_periods_outside_the_documented_range_are_invalid_requests() {
        let (mut hub, _signals) = hub();
        let mut peer = Peer::join(&mut hub);
        let create =
            |tick_interval_ms| Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms });
        for too_short in [1, 9] {
            assert_eq!(peer.err(&mut hub, create(too_short)), pb::ErrorCode::InvalidRequest);
        }
        // Above one hour, up to the 49.7 days a u32 of milliseconds can express.
        for too_long in [3_600_001, u32::MAX] {
            assert_eq!(peer.err(&mut hub, create(too_long)), pb::ErrorCode::InvalidRequest);
        }
        assert_eq!(hub.resource_count(), 0, "a refused request creates nothing");
        for allowed in [0, 10, 3_600_000] {
            peer.call(&mut hub, create(allowed));
        }
        assert_eq!(hub.resource_count(), 3);
    }

    // --- idle exit (spec §6.7) -------------------------------------------------------------

    /// `--idle-exit-secs 18446744073709551615` must mean "practically never", not a panic.
    #[test]
    fn an_idle_time_too_long_to_represent_means_never() {
        for idle in [Duration::from_secs(u64::MAX), Duration::MAX] {
            let (mut hub, signals) = hub_with(Limits::default(), Some(idle));
            assert_eq!(*signals.idle_deadline.borrow(), None, "{idle:?}");
            let conn = hub.connection_opened().unwrap();
            hub.connection_closed(conn);
            assert_eq!(*signals.idle_deadline.borrow(), None, "{idle:?}");
            assert!(!hub.try_idle_exit());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_idle_deadline_is_armed_only_while_nothing_is_attached() {
        let idle = Duration::from_secs(600);
        let (mut hub, signals) = hub_with(Limits::default(), Some(idle));
        let armed_at_start = signals.idle_deadline.borrow().expect("armed from the start");
        assert_eq!(armed_at_start, Instant::now() + idle);

        // A connection disarms it, even before its handshake.
        let conn = hub.connection_opened().unwrap();
        assert_eq!(*signals.idle_deadline.borrow(), None);
        let mut peer = Peer::on(&mut hub, conn);
        let toy = peer.create(&mut hub);

        // The client leaves, the resource stays: still not idle.
        hub.connection_closed(conn);
        assert_eq!(*signals.idle_deadline.borrow(), None);
        tokio::time::advance(idle * 3).await;
        assert!(!hub.try_idle_exit());

        // The resource goes: the deadline is armed afresh, a full period from now.
        let mut other = Peer::join(&mut hub);
        other.ok(&mut hub, Request::ToyDestroy(pb::ToyDestroyRequest { resource_id: toy }));
        hub.connection_closed(other.conn);
        assert_eq!(*signals.idle_deadline.borrow(), Some(Instant::now() + idle));

        tokio::time::advance(idle - Duration::from_millis(1)).await;
        assert!(!hub.try_idle_exit(), "not before the deadline");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(hub.try_idle_exit());
        assert_eq!(*signals.stop.borrow(), Some(StopReason::Idle));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_exit_can_be_disabled() {
        let (mut hub, signals) = hub_with(Limits::default(), None);
        assert_eq!(*signals.idle_deadline.borrow(), None);
        tokio::time::advance(Duration::from_secs(86_400)).await;
        assert!(!hub.try_idle_exit());
    }

    #[test]
    fn the_first_stop_reason_wins() {
        let (mut hub, signals) = hub();
        hub.request_stop(StopReason::ControlEvent);
        hub.request_stop(StopReason::Idle);
        assert_eq!(*signals.stop.borrow(), Some(StopReason::ControlEvent));
        assert_eq!(hub.stop_reason(), Some(StopReason::ControlEvent));
    }
}
