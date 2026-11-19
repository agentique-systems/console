//! The daemon's state: clients, operation IDs, and the idle and stop conditions (spec §6.1,
//! §6.4, §6.8, §7.5).
//!
//! One [`Hub`] exists per daemon, behind a mutex that is never held across an `.await` (spec
//! §6.4). All of its methods are synchronous and do no I/O: a reply is *queued* on the client's
//! bounded [`Outlet`] and written by that client's connection task.
//!
//! What the hub guarantees:
//!
//! * **Every request gets exactly one answer** (spec §7.5): the reply `client.proto` names next
//!   to it, or a typed error. A request this daemon does not serve yet is answered with
//!   `UNSUPPORTED`.
//! * **Mutating requests are carried out at most once per operation ID** within 5 minutes,
//!   across reconnects ([`OperationLog`], spec §7.5).
//! * **State belongs to the daemon, never to a connection** (spec §3.10 invariant, §7.5
//!   "Closing or losing a connection never ends a kernel session"). Removing a client touches
//!   only that client's bookkeeping: its queue.
//! * **A fast client is never disconnected for being fast.** Replies are not dropped: while a
//!   client's queue is above [`Limits::reply_pause_mark`] its connection task stops reading
//!   requests, so the requests wait in the transport (spec §6.5).
//!
//! This daemon holds no kernel sessions yet (they come with the kernel manager): it is idle
//! whenever no connection is open, and a stop ends nothing but itself.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use console_protocol::client::{self, OperationKey, pb};
use console_protocol::common::handshake::DaemonInstanceId;
use console_protocol::common::{ErrorCode, RemoteError};
use console_protocol::{Channel, ProtocolVersion};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::ops::{Answer, Check, OperationLog, Request};
use crate::outlet::{Outlet, OutletLimits, Queued};

/// Identifies one accepted connection for the lifetime of the daemon. Never reused.
pub type ConnId = u64;

/// The hub as the daemon's tasks share it.
pub type SharedHub = Arc<Mutex<Hub>>;

/// Locks the hub. A panic in one task while it held the lock must not take the daemon down
/// with it, so a poisoned lock is used as it is: every method leaves the state consistent
/// before it can panic on anything but a bug.
pub fn lock(hub: &Mutex<Hub>) -> MutexGuard<'_, Hub> {
    hub.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why the daemon stops serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// No client and no kernel session for the configured time (spec §6.1).
    Idle,
    /// A client sent `stop_daemon`.
    Requested,
    /// A console control event or a termination signal arrived (see `control`).
    ControlEvent,
}

/// Limits and timeouts of one daemon. Everything here is *(tunable)*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// How long a new connection may take to deliver its complete `Hello`.
    pub hello_timeout: Duration,
    /// How long a connection may hold an incomplete frame before it is closed, so a slow peer
    /// cannot pin one frame of memory indefinitely (spec §12.2 "IPC").
    pub frame_stall_timeout: Duration,
    /// How long a closing connection gets to write what is already queued for it.
    pub flush_timeout: Duration,
    /// Frames queued per client before a further *stream frame* disconnects it as too slow.
    /// Replies are held back earlier instead; see [`Limits::reply_pause_mark`].
    pub outbound_queue_frames: usize,
    /// Bytes queued per client beyond which a further *stream frame* disconnects it as too
    /// slow (spec §6.5). With [`reply_pause_bytes`](Self::reply_pause_bytes) this bounds what a
    /// client that does not read can make the daemon hold.
    pub outbound_queue_bytes: usize,
    /// Bytes queued for a client at which its connection stops reading requests, until the
    /// queue is down to a quarter of it.
    pub reply_pause_bytes: usize,
    /// Connections served at the same time; further ones are refused with `QUOTA_EXCEEDED`.
    pub max_connections: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            hello_timeout: Duration::from_secs(5),
            frame_stall_timeout: Duration::from_secs(30),
            flush_timeout: Duration::from_secs(2),
            outbound_queue_frames: 2048,
            outbound_queue_bytes: 4 * 1024 * 1024,
            reply_pause_bytes: 2 * 1024 * 1024,
            max_connections: 256,
        }
    }
}

impl Limits {
    /// The sizes at which a frame disconnects a client. The whole queue of a client holds at
    /// most [`max_client_bytes`](Self::max_client_bytes).
    #[must_use]
    pub fn outlet(&self) -> OutletLimits {
        OutletLimits {
            stream_frames: self.outbound_queue_frames,
            stream_bytes: self.outbound_queue_bytes,
            total_bytes: self.max_client_bytes(),
        }
    }

    /// The most bytes queued for one client: the stream's share, plus room for the replies
    /// that are on their way when the connection pauses (spec §6.5). A frame beyond it
    /// disconnects the client.
    #[must_use]
    pub fn max_client_bytes(&self) -> usize {
        self.outbound_queue_bytes.saturating_add(self.reply_pause_bytes)
    }

    /// Whether a connection whose queue holds `frames` frames and `bytes` bytes stops reading
    /// requests (spec §6.5).
    #[must_use]
    pub fn should_pause(&self, frames: usize, bytes: usize) -> bool {
        frames >= self.reply_pause_mark() || bytes >= self.reply_pause_bytes
    }

    /// Whether a paused connection reads requests again.
    #[must_use]
    pub fn may_resume(&self, frames: usize, bytes: usize) -> bool {
        frames <= self.reply_resume_mark() && bytes <= self.reply_pause_bytes / 4
    }

    /// Queue length at which a connection stops reading further requests: half the queue.
    /// The client is not disconnected; its requests simply wait in the transport until it has
    /// read some replies.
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

/// Who this daemon is, as reported in `HelloAck` and `daemon_status` (spec §7.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The daemon's version string.
    pub version: String,
    /// The release channel it serves (spec §6.8).
    pub channel: Channel,
    /// Its process ID, for the log only: the protocol carries the instance ID instead.
    pub pid: u32,
    /// Chosen once per daemon process (spec §7.2): a client that finds another value on
    /// reconnect is talking to another process.
    pub instance: DaemonInstanceId,
}

impl Identity {
    /// The identity of this process, with a fresh instance ID.
    #[must_use]
    pub fn of_this_process(version: String, channel: Channel) -> Identity {
        Identity { version, channel, pid: std::process::id(), instance: DaemonInstanceId::new() }
    }
}

/// What the connection task does after the hub handled a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Keep serving the connection.
    Continue,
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
    /// The protocol version each client negotiated (spec §7.2).
    versions: HashMap<ConnId, ProtocolVersion>,
    operations: OperationLog,
    /// The instant the daemon exits unless something connects before it.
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

fn message(request_id: u64, body: Answer) -> pb::ServerMessage {
    pb::ServerMessage { request_id, body: Some(body) }
}

/// An error frame; `request_id` 0 when it answers no particular request.
#[must_use]
pub fn error_frame(request_id: u64, error: RemoteError) -> pb::ServerMessage {
    message(request_id, Answer::Error(error.into()))
}

impl Hub {
    /// A hub with no clients. The idle deadline starts running at once.
    #[must_use]
    pub fn new(
        identity: Identity,
        limits: Limits,
        idle_exit: Option<Duration>,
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
            versions: HashMap::new(),
            operations: OperationLog::default(),
            idle_deadline,
            stop,
        };
        hub.update_idle();
        (hub, HubSignals { idle_deadline: idle_rx, stop: stop_rx })
    }

    /// Who this daemon is.
    #[must_use]
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The limits this daemon runs with.
    #[must_use]
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Why the daemon is stopping, once it is.
    #[must_use]
    pub fn stop_reason(&self) -> Option<StopReason> {
        *self.stop.borrow()
    }

    /// Connections that completed the handshake and are still served.
    #[must_use]
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Connections that were accepted and are not closed yet, with or without a handshake.
    /// This is what [`Limits::max_connections`] bounds.
    #[must_use]
    pub fn connection_count(&self) -> usize {
        self.connections.len()
    }

    /// The outbound queue of a client, while it is one.
    #[must_use]
    pub fn outlet(&self, conn: ConnId) -> Option<Arc<Outlet>> {
        self.clients.get(&conn).cloned()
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

    /// The connection completed the handshake at protocol version `negotiated`: it is a client
    /// from now on and gets an outbound queue.
    pub fn client_joined(&mut self, conn: ConnId, negotiated: ProtocolVersion) -> ClientLink {
        let (outlet, frames) = Outlet::new(conn, self.limits.outlet());
        let outlet = Arc::new(outlet);
        self.clients.insert(conn, Arc::clone(&outlet));
        self.versions.insert(conn, negotiated);
        ClientLink { frames, outlet }
    }

    /// How many frames are queued for a client and not yet taken by its writer. `None` when
    /// the connection is not a client (any more).
    #[must_use]
    pub fn backlog(&self, conn: ConnId) -> Option<usize> {
        self.clients.get(&conn)?.backlog()
    }

    /// Closes the client's outbound queue: what is queued can still be written, nothing new is
    /// added. Nothing of the daemon's state is touched (spec §3.10 invariant).
    pub fn client_left(&mut self, conn: ConnId) {
        if let Some(outlet) = self.clients.remove(&conn) {
            outlet.close();
        }
        self.versions.remove(&conn);
    }

    /// The connection is gone. This is the whole effect of a client closing, crashing, or
    /// being killed: its bookkeeping is removed (spec §3.10 invariant, §7.5).
    pub fn connection_closed(&mut self, conn: ConnId) {
        self.client_left(conn);
        self.connections.remove(&conn);
        self.update_idle();
    }

    /// Queues the reply to a request. Never blocks and never disconnects a client for sending
    /// requests quickly: the connection task stops reading requests at
    /// [`Limits::reply_pause_mark`], and replies may use slots that stream frames may not.
    fn send_reply(&mut self, conn: ConnId, frame: pb::ServerMessage) {
        let Some(outlet) = self.clients.get(&conn) else { return };
        if !outlet.reply(frame) && outlet.is_closed() {
            self.client_left(conn);
        }
    }

    /// Queues an error that answers no request, for example for a frame that could not be
    /// decoded (spec §12.2 "IPC: typed validation of every message").
    pub fn protocol_error(&mut self, conn: ConnId, error: RemoteError) {
        self.send_reply(conn, error_frame(0, error));
    }

    // --- idle and stop -------------------------------------------------------------------

    /// Idle: no connection, and no kernel session (this daemon holds none yet).
    fn is_idle(&self) -> bool {
        self.connections.is_empty()
    }

    /// Arms the idle deadline when the daemon becomes idle and disarms it on activity (spec
    /// §6.1). The deadline is one value that the serving loop sleeps on; nothing polls (spec
    /// §1.5 M-09).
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

    /// Stops the daemon. The first reason wins.
    pub fn request_stop(&mut self, reason: StopReason) {
        self.stop.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(reason);
                true
            } else {
                false
            }
        });
    }

    // --- requests ------------------------------------------------------------------------

    /// Handles one request of a client and queues its answer, which always carries the
    /// request's ID (spec §7.5).
    ///
    /// A frame without a usable request ID or without a body this daemon knows is answered with
    /// `UNSUPPORTED` and closes the connection: the client and the daemon disagree about the
    /// protocol. Any other malformed request (a second `hello`, an operation ID where none
    /// belongs or none where one does) is answered with `UNSUPPORTED` and the connection goes
    /// on.
    ///
    /// The caller must not hand over further requests of a connection while [`Hub::backlog`]
    /// is at or above [`Limits::reply_pause_mark`]: that is what keeps room for replies.
    pub fn handle(&mut self, conn: ConnId, frame: pb::ClientMessage) -> Next {
        let request_id = frame.request_id;
        if request_id == 0 || frame.body.is_none() {
            // ID 0 marks stream messages, so a reply could not be told from one; a body this
            // build does not know decodes as none.
            let why =
                if request_id == 0 { "request id 0" } else { "a request without a known body" };
            self.send_reply(conn, error_frame(request_id, unsupported(why)));
            return Next::Close;
        }
        // Only a client sends requests; its version was recorded when it joined.
        let version = self.versions.get(&conn).copied().unwrap_or(client::V2_0);
        let operation = match client::check_request(&frame, version) {
            Ok(operation) => operation,
            Err(error) => {
                self.send_reply(conn, error_frame(request_id, error));
                return Next::Continue;
            }
        };
        let Some(request) = frame.body else { return Next::Close };
        let (answer, next) = match operation {
            None => self.answer(&request),
            Some(key) => self.answer_once(conn, key, &request),
        };
        self.send_reply(conn, message(request_id, answer));
        next
    }

    /// Carries out a mutating request at most once per operation key (spec §7.5).
    fn answer_once(
        &mut self,
        conn: ConnId,
        key: OperationKey,
        request: &Request,
    ) -> (Answer, Next) {
        match self.operations.check(conn, key, request) {
            Ok(Check::Repeat(answer)) => (*answer, Next::Continue),
            Ok(Check::New) => {
                let (answer, next) = self.answer(request);
                self.operations.remember(conn, key, request, &answer);
                (answer, next)
            }
            Err(error) => (Answer::Error(error.into()), Next::Continue),
        }
    }

    /// The answer to one well-formed request.
    fn answer(&mut self, request: &Request) -> (Answer, Next) {
        match request {
            Request::DaemonStatus(_) => (self.status(), Next::Continue),
            Request::StopDaemon(stop) => self.stop_daemon(stop),
            // `check_request` refuses a `hello` after the handshake; everything else is not
            // served by this daemon yet.
            _ => {
                let error = unsupported("this daemon does not serve the request yet");
                (Answer::Error(error.into()), Next::Continue)
            }
        }
    }

    fn status(&self) -> Answer {
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Answer::DaemonStatus(pb::DaemonStatusReply {
            daemon_version: self.identity.version.clone(),
            channel: self.identity.channel.as_str().to_owned(),
            instance_id: self.identity.instance.to_bytes().to_vec(),
            uptime_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            clients: count(self.client_count()),
            kernel_sessions: 0,
        })
    }

    /// `stop_daemon` (spec §6.1 `console daemon stop`): with no kernel session live, the stop
    /// needs no `force` and ends no kernel; the reply lists none, and the requester's
    /// connection is closed after it.
    fn stop_daemon(&mut self, stop: &pb::StopDaemon) -> (Answer, Next) {
        tracing::info!(force = stop.force, "stop requested by a client");
        self.request_stop(StopReason::Requested);
        (Answer::DaemonStopping(pb::DaemonStopping { ending_kernels: Vec::new() }), Next::Close)
    }
}

fn unsupported(why: &str) -> RemoteError {
    RemoteError::new(ErrorCode::Unsupported, why)
}

#[cfg(test)]
mod tests;
