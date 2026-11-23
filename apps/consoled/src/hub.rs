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
//! * **A change is durable before it is answered.** With a [`Core`] the hub serves the
//!   notebook (`crate::notebook`): a request that changes something is answered after its
//!   change is committed by the store thread (`crate::storage`), in order with everything
//!   before it. Queries are answered at once.
//!
//! The daemon is idle when no connection is open, no kernel session is live, and no host task
//! runs. A stop requested by a client with `force` ends the live kernel sessions first (spec
//! §6.7) and stops once their hosts have exited.

pub mod clipboard;
pub(crate) mod durable;
mod items;
mod kernels;
mod search;
mod serving;
mod workbench;
mod wsl_paths;

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use console_domain::ids::{KernelSessionId, PaneId, ViewId};
use console_protocol::client::{self, OperationKey, pb};
use console_protocol::common::convert::id;
use console_protocol::common::handshake::{DaemonBuild, DaemonInstanceId};
use console_protocol::common::{ErrorCode, RemoteError, WireId, pb as common_pb};
use console_protocol::{Channel, ProtocolVersion};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::Instant;

use crate::hosts::{HostContext, Start};
use crate::notebook::{Effect, HostRequest, Notebook, Now, Plan};
use crate::ops::{Answer, Check, OperationLog, Request};
use crate::outlet::{Outlet, OutletLimits, Queued};
use crate::serving::Serving;
use crate::storage::{Permit, Step, StoreHandle};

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
    /// The store failed: the daemon reports it and exits (`docs/protocols/host.md` "Store
    /// failure").
    StoreFailed,
    /// A client sent `stop_daemon` with `hand_over` (client 2.3, spec §6.8 *Keep it running*):
    /// the daemon exits without ending any kernel session; its session hosts wait for the next
    /// daemon.
    HandOver,
}

/// What the executor task carries out for a detection of profiles (client 2.3
/// `detect_profiles`): the detection off the runtime thread, then [`Hub::profiles_detected`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detecting {
    /// The client that asked.
    pub conn: ConnId,
    /// Its request.
    pub request_id: u64,
}

/// How long `stop_daemon { force }` waits for the kernels it ends before the daemon stops
/// anyway *(tunable)*: the two steps of spec §6.7 and a margin for the hosts to exit.
pub const FORCED_STOP_LIMIT: Duration = Duration::from_secs(15);

/// What the hub asks of the daemon's executor task (`crate::executor`), which holds what the
/// hub cannot: the shared hub itself, and the runtime.
#[derive(Debug)]
pub enum Order {
    /// Start the host task of a kernel session (`crate::hosts::supervisor`).
    Host {
        /// The kernel session.
        kernel: KernelSessionId,
        /// Start a new host, or reconnect to a running one.
        start: Start,
        /// The notebook's requests for the host, in order.
        requests: mpsc::UnboundedReceiver<HostRequest>,
    },
    /// Stop the daemon at this instant if it has not stopped by then (a forced stop whose
    /// kernels do not end, [`FORCED_STOP_LIMIT`]).
    StopAt(Instant),
    /// Call [`Hub::serving_tick`] at this instant (the earliest one asked for counts).
    Wake(Instant),
    /// Detect the machine's profiles off the runtime thread (they read files and the registry),
    /// then call [`Hub::profiles_detected`] with a place in the store's queue.
    DetectProfiles(Detecting),
}

/// Host (re)connections a subscriber of [`Core::connected`] may fall behind by before it misses
/// some *(tunable)*.
const CONNECTED_CAPACITY: usize = 256;

/// What a hub with a notebook has: the notebook, the store thread's queue, and the host tasks.
#[derive(Debug)]
pub struct Core {
    notebook: Notebook,
    store: StoreHandle,
    /// The request channel of every host task that runs or is about to.
    hosts: HashMap<KernelSessionId, mpsc::UnboundedSender<HostRequest>>,
    /// Where host tasks to start go (the daemon's executor task starts them).
    orders: mpsc::UnboundedSender<Order>,
    context: Arc<HostContext>,
    /// What serves clients besides the notebook: subscriptions, input, sizes
    /// (`crate::serving`).
    serving: Serving,
    /// `stop_daemon { force }` was accepted: the daemon stops once no kernel session is live
    /// and no host task runs.
    stop_when_ended: bool,
    /// The operations the daemon before this one answered (`durable`, ADR-112).
    durable: durable::DurableOperations,
    /// Every host (re)connection, once its status is handled (`crate::seam`).
    connected: broadcast::Sender<KernelSessionId>,
    /// Per kernel session, the ordered host requests (commands and input) in plans queued on
    /// the store thread and not carried out yet ([`Hub::submit`]). Input to a session with
    /// none goes to its host at once instead of behind the store's whole queue, so that
    /// output another session floods the store with does not hold typing back (spec §6.5
    /// "other sessions are unaffected", §1.5 M-08).
    host_order: HashMap<KernelSessionId, usize>,
    /// OSC 52 writes: each kernel session's verdict, question, and setting applied, and each
    /// client's clipboard messages (module `clipboard`).
    clipboards: clipboard::Clipboards,
    /// The workbench stream (client 2.3, module `workbench`).
    workbench: workbench::WorkbenchStream,
    /// A detection of profiles runs (client 2.3 `detect_profiles`): another one is `BUSY`.
    detecting: bool,
    /// The clients subscribed to kernel session status, and per client of 2.3 the kernel
    /// sessions it is to be told are removed (`kernel_session_removed`), after everything the
    /// sync service has for it.
    kernel_subscribers: BTreeSet<ConnId>,
    removed_kernels: HashMap<ConnId, std::collections::VecDeque<KernelSessionId>>,
}

impl Core {
    /// A core over `notebook` and the store thread behind `store`. What only the executor task
    /// can do is sent to `orders`.
    #[must_use]
    pub fn new(
        notebook: Notebook,
        store: StoreHandle,
        context: HostContext,
        orders: mpsc::UnboundedSender<Order>,
    ) -> Self {
        Self {
            notebook,
            store,
            hosts: HashMap::new(),
            orders,
            context: Arc::new(context),
            serving: Serving::default(),
            stop_when_ended: false,
            durable: durable::DurableOperations::default(),
            connected: broadcast::channel(CONNECTED_CAPACITY).0,
            host_order: HashMap::new(),
            clipboards: clipboard::Clipboards::default(),
            workbench: workbench::WorkbenchStream::default(),
            detecting: false,
            kernel_subscribers: BTreeSet::new(),
            removed_kernels: HashMap::new(),
        }
    }

    /// The core with `policy` as the clipboard setting of every workspace whose settings are
    /// the defaults (spec §12.2; client 2.3 "Workspace settings"): the daemon's `--clipboard`,
    /// Ask or Deny; [`ClipboardPolicy::Ask`] unless set. Only tests set Allow.
    ///
    /// [`ClipboardPolicy::Ask`]: console_domain::clipboard::ClipboardPolicy::Ask
    #[must_use]
    pub fn with_clipboard_policy(
        mut self,
        policy: console_domain::clipboard::ClipboardPolicy,
    ) -> Self {
        self.notebook.clipboard_default = policy;
        self
    }

    /// The notebook.
    #[must_use]
    pub fn notebook(&self) -> &Notebook {
        &self.notebook
    }

    /// Every host (re)connection, once its status is handled. The serving layer sends its
    /// screen watches again in the same plan (`crate::seam`).
    #[must_use]
    pub fn connected(&self) -> &broadcast::Sender<KernelSessionId> {
        &self.connected
    }

    /// What the host tasks share.
    #[must_use]
    pub fn context(&self) -> Arc<HostContext> {
        Arc::clone(&self.context)
    }

    /// What the serving layer keeps (`crate::serving`).
    #[must_use]
    pub fn serving(&self) -> &Serving {
        &self.serving
    }

    /// A client left: its workbench and kernel session subscriptions end.
    fn workbench_left(&mut self, conn: ConnId) {
        self.workbench.unsubscribe(conn);
        self.kernel_subscribers.remove(&conn);
        self.removed_kernels.remove(&conn);
    }

    /// The next `kernel_session_removed` for `conn` (client 2.3), once the sync service has
    /// nothing more for it, so that it follows the session's last change.
    fn next_removed(&mut self, conn: ConnId) -> Option<pb::server_message::Body> {
        let queue = self.removed_kernels.get_mut(&conn)?;
        let kernel = queue.pop_front()?;
        if queue.is_empty() {
            self.removed_kernels.remove(&conn);
        }
        Some(pb::server_message::Body::KernelSessionRemoved(pb::KernelSessionRemoved {
            kernel_session: kernel.to_wire(),
        }))
    }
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
    /// Bytes reserved for a client's replies that are still being built off the hub (reads on
    /// the store thread, completions: `crate::outlet::Outlet::reserve`) at which its connection
    /// stops reading requests, until they are below it again. A threshold of its own, above a
    /// few such replies, so that two completions or two fetches on their way never hold back
    /// the keystrokes that follow them.
    pub reply_reserve_bytes: usize,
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
            reply_reserve_bytes: 4 * 1024 * 1024,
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
    /// that are on their way when the connection pauses, and for the replies reserved then
    /// (spec §6.5). A frame beyond it disconnects the client.
    #[must_use]
    pub fn max_client_bytes(&self) -> usize {
        self.outbound_queue_bytes
            .saturating_add(self.reply_pause_bytes)
            .saturating_add(self.reply_reserve_bytes)
    }

    /// Whether a connection whose queue holds `frames` frames and `bytes` bytes, with
    /// `reserved` bytes reserved for replies still being built, stops reading requests (spec
    /// §6.5).
    #[must_use]
    pub fn should_pause(&self, frames: usize, bytes: usize, reserved: usize) -> bool {
        frames >= self.reply_pause_mark()
            || bytes >= self.reply_pause_bytes
            || reserved >= self.reply_reserve_bytes
    }

    /// Whether a paused connection reads requests again.
    #[must_use]
    pub fn may_resume(&self, frames: usize, bytes: usize, reserved: usize) -> bool {
        frames <= self.reply_resume_mark()
            && bytes <= self.reply_pause_bytes / 4
            && reserved < self.reply_reserve_bytes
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
    /// The notebook and what serves it; `None` for a hub that only answers the daemon's own
    /// requests (its unit tests).
    core: Option<Core>,
    /// The searches with pages on the store thread (`search`).
    searches: search::Searches,
    /// The build the daemon runs from (client 2.3); `None` outside a build directory.
    build: Option<DaemonBuild>,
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

/// What a request comes to.
enum Outcome {
    /// Answer now; then the connection goes on or closes.
    Now(Answer, Next),
    /// Answer once the plan's store steps are done; its effects follow the answer.
    Planned(Answer, Plan),
    /// A read that sends the answer itself.
    Read(Plan),
    /// Answer now and close the connection; then carry out the plan (a forced stop).
    Stopping(Answer, Plan),
}

impl Hub {
    /// A hub with no clients that serves only the daemon's own requests. The idle deadline
    /// starts running at once.
    #[must_use]
    pub fn new(
        identity: Identity,
        limits: Limits,
        idle_exit: Option<Duration>,
    ) -> (Hub, HubSignals) {
        Self::build(identity, limits, idle_exit, None)
    }

    /// A hub that serves the notebook of `core`.
    #[must_use]
    pub fn with_core(
        identity: Identity,
        limits: Limits,
        idle_exit: Option<Duration>,
        core: Core,
    ) -> (Hub, HubSignals) {
        Self::build(identity, limits, idle_exit, Some(core))
    }

    fn build(
        identity: Identity,
        limits: Limits,
        idle_exit: Option<Duration>,
        core: Option<Core>,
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
            core,
            searches: search::Searches::default(),
            build: None,
        };
        hub.update_idle();
        // Views closed long enough ago are deleted at the first tick (spec §3.10).
        hub.arm_workbench();
        (hub, HubSignals { idle_deadline: idle_rx, stop: stop_rx })
    }

    /// The core, when the hub serves a notebook.
    #[must_use]
    pub fn core(&self) -> Option<&Core> {
        self.core.as_ref()
    }

    /// The store thread's queue, to reserve a place in before handing the hub a request or a
    /// host event (`crate::storage`). `None` without a notebook.
    #[must_use]
    pub fn store(&self) -> Option<StoreHandle> {
        self.core.as_ref().map(|core| core.store.clone())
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

    /// The queue of client `conn`, for tests that hold replies back.
    #[cfg(test)]
    pub(crate) fn outlet_of(&self, conn: ConnId) -> Option<Arc<Outlet>> {
        self.clients.get(&conn).cloned()
    }

    /// Closes the client's outbound queue: what is queued can still be written, nothing new is
    /// added. Nothing of the daemon's state is touched (spec §3.10 invariant).
    pub fn client_left(&mut self, conn: ConnId) {
        if let Some(outlet) = self.clients.remove(&conn) {
            outlet.close();
        }
        self.searches.client_left(conn);
        if self.versions.remove(&conn).is_some() {
            self.serving_client_left(conn);
        }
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

    /// Idle: no connection, no live kernel session, and no host task (spec §6.1).
    fn is_idle(&self) -> bool {
        self.connections.is_empty()
            && self
                .core
                .as_ref()
                .is_none_or(|core| core.notebook.live_kernels() == 0 && core.hosts.is_empty())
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
    ///
    /// `permit` is the place in the store's queue the caller reserved for the request
    /// ([`Hub::store`]); a hub with a notebook needs one for every request that changes
    /// something.
    pub fn handle(
        &mut self,
        conn: ConnId,
        frame: pb::ClientMessage,
        permit: Option<Permit>,
    ) -> Next {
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
        let outcome = match operation {
            None => self.answer(conn, request_id, &request),
            Some(key) => self.answer_once(conn, request_id, key, &request),
        };
        let next = match outcome {
            Outcome::Now(answer, next) => {
                self.send_reply(conn, message(request_id, answer));
                // What a subscription starts follows its answer.
                self.pump(conn);
                next
            }
            Outcome::Planned(answer, mut plan) => {
                if let Some(outlet) = self.clients.get(&conn).cloned() {
                    plan.effect(Effect::Reply {
                        outlet,
                        frame: Box::new(message(request_id, answer)),
                    });
                }
                self.submit(plan, permit);
                Next::Continue
            }
            Outcome::Read(plan) => {
                self.submit(plan, permit);
                Next::Continue
            }
            Outcome::Stopping(answer, plan) => {
                self.send_reply(conn, message(request_id, answer));
                self.submit(plan, permit);
                Next::Close
            }
        };
        self.after_kernel_change();
        next
    }

    /// Carries out a mutating request at most once per operation key (spec §7.5). A repeated
    /// one is answered after everything queued before it is durable, so the repeat never
    /// overtakes the change it reports.
    fn answer_once(
        &mut self,
        conn: ConnId,
        request_id: u64,
        key: OperationKey,
        request: &Request,
    ) -> Outcome {
        // An ID the daemon before this one answered (ADR-112), unless this one knows it.
        if let OperationKey::Unique(id) = key
            && let Some(core) = self.core.as_mut()
            && let Some(repeat) = core.durable.repeat(id, request, Instant::now())
        {
            return match repeat {
                Ok(answer) => Outcome::Planned(answer, Plan::after_queued_work()),
                Err(error) => Outcome::Now(Answer::Error(error.into()), Next::Continue),
            };
        }
        match self.operations.check(conn, key, request) {
            Ok(Check::Repeat(answer)) if self.core.is_some() => {
                Outcome::Planned(*answer, Plan::after_queued_work())
            }
            Ok(Check::Repeat(answer)) => Outcome::Now(*answer, Next::Continue),
            Ok(Check::New) => {
                let mut outcome = self.answer(conn, request_id, request);
                // A `BUSY` answer under a plain operation ID is not remembered, so a repeat is
                // carried out once the state allows it. A sequenced ID is remembered whatever
                // its answer: its stream's counter moves on only so (`crate::ops`).
                if let Outcome::Now(answer, _)
                | Outcome::Planned(answer, _)
                | Outcome::Stopping(answer, _) = &outcome
                    && !(is_temporary(answer) && matches!(key, OperationKey::Unique(_)))
                {
                    self.operations.remember(conn, key, request, answer);
                }
                // A change is recorded with its operation ID, durable together (ADR-112).
                if let (OperationKey::Unique(id), Outcome::Planned(answer, plan)) =
                    (key, &mut outcome)
                {
                    let write = durable::record(id, request, answer, Now::current().wall);
                    plan.write_with_last_commit(write);
                }
                outcome
            }
            Err(error) => Outcome::Now(Answer::Error(error.into()), Next::Continue),
        }
    }

    /// The answer to one well-formed request.
    fn answer(&mut self, conn: ConnId, request_id: u64, request: &Request) -> Outcome {
        match request {
            Request::DaemonStatus(_) => return Outcome::Now(self.status(), Next::Continue),
            Request::StopDaemon(stop) if stop.hand_over => return self.hand_over(stop),
            Request::DetectProfiles(_) => return self.detect_profiles(conn, request_id),
            Request::SubscribeWorkbench(subscribe) => {
                return match self.subscribe_workbench(conn, subscribe) {
                    Some(answer) => Outcome::Now(answer, Next::Continue),
                    None => Outcome::Now(
                        Answer::Error(unsupported("this daemon serves no workbench").into()),
                        Next::Continue,
                    ),
                };
            }
            Request::UnsubscribeWorkbench(_) => {
                self.unsubscribe_workbench(conn);
                return Outcome::Now(Answer::Done(pb::Done {}), Next::Continue);
            }
            Request::StopDaemon(stop) => {
                let (answer, next, plan) = self.stop_daemon(stop);
                return if plan.is_empty() {
                    Outcome::Now(answer, next)
                } else {
                    Outcome::Stopping(answer, plan)
                };
            }
            Request::GetPaneDraft(get) => return self.pane_draft(conn, request_id, get),
            Request::Search(search) => return self.search(conn, request_id, search),
            Request::FetchItem(fetch) => return self.fetch_item(conn, request_id, fetch),
            Request::FetchAsset(fetch) => return self.fetch_asset(conn, request_id, fetch),
            _ => {}
        }
        if let Some(outcome) = self.serve_clients(conn, request_id, request) {
            return outcome;
        }
        let served =
            self.core.as_mut().and_then(|core| core.notebook.serve(request, Now::current()));
        if matches!(request, Request::CloseView(_)) {
            // A newly archived view is deleted after its archive time (spec §3.10).
            self.arm_workbench();
        }
        match served {
            Some(Ok((answer, plan))) if plan.is_empty() => Outcome::Now(answer, Next::Continue),
            Some(Ok((answer, plan))) => Outcome::Planned(answer, plan),
            Some(Err(error)) => Outcome::Now(Answer::Error(error.into()), Next::Continue),
            // `check_request` refuses a `hello` after the handshake; everything else is not
            // served by this daemon (yet).
            None => {
                let error = unsupported("this daemon does not serve the request yet");
                Outcome::Now(Answer::Error(error.into()), Next::Continue)
            }
        }
    }

    /// `get_pane_draft` (spec §3.3): a read of the store, answered by the read itself.
    fn pane_draft(&self, conn: ConnId, request_id: u64, get: &pb::GetPaneDraft) -> Outcome {
        let refuse = |error: RemoteError| Outcome::Now(Answer::Error(error.into()), Next::Continue);
        let Some(core) = &self.core else {
            return refuse(unsupported("this daemon does not serve the request yet"));
        };
        let (view, pane) = match (id::<ViewId>("view", &get.view), id::<PaneId>("pane", &get.pane))
        {
            (Ok(view), Ok(pane)) => (view, pane),
            (Err(error), _) | (_, Err(error)) => return refuse(unsupported(&error.to_string())),
        };
        let held = core.notebook.view(view).is_some_and(|view| {
            view.layout.as_ref().is_some_and(|layout| layout.pane(pane).is_some())
        });
        if !held {
            return refuse(RemoteError::new(ErrorCode::NotFound, "no such pane"));
        }
        // Built off the hub: its bytes are reserved now (`crate::outlet::Outlet::reserve`).
        let Some(reply) = self.reply_slot(conn, crate::serving::FETCH_REPLY_BYTES) else {
            return Outcome::Read(Plan::default());
        };
        let mut plan = Plan::default();
        plan.step(Step::Read(Box::new(move |store| {
            let body = match store.pane_draft(pane) {
                Ok(draft) => Answer::PaneDraft(pb::PaneDraft { draft: draft.unwrap_or_default() }),
                Err(error) => {
                    Answer::Error(RemoteError::new(ErrorCode::Internal, error.to_string()).into())
                }
            };
            let _ = reply.reply(message(request_id, body));
        })));
        Outcome::Read(plan)
    }

    /// Whether handling `frame` may plan work on the store thread, so that its connection must
    /// take a place in the store's queue first. Answered under the same lock as the
    /// [`Hub::handle`] that follows when it is `false`, so nothing changes in between.
    ///
    /// Only input is ever handled without a place (spec §1.5 M-08: a keystroke never waits for
    /// a store job): input with a plain operation ID is recorded durably, a repeated one is
    /// answered behind the queued work, and input to a session with commands or input still
    /// queued on the store thread waits behind them (`Core::host_order`); other input plans
    /// only effects for the host and the reply.
    #[must_use]
    pub fn needs_store_slot(&self, frame: &pb::ClientMessage) -> bool {
        let Some(Request::Input(input)) = &frame.body else { return true };
        let Some(core) = self.core.as_ref() else { return false };
        let key = match OperationKey::from_wire(&frame.operation_id) {
            Ok(Some(key @ OperationKey::Sequenced(_))) => key,
            // A unique ID is recorded with the change; anything else is refused at once.
            Ok(Some(OperationKey::Unique(_))) => return true,
            Ok(None) | Err(_) => return false,
        };
        let request = Request::Input(input.clone());
        if matches!(self.operations.peek(key, &request), Ok(Check::Repeat(_))) {
            return true;
        }
        let Ok(run) = id::<console_domain::ids::RunId>("run", &input.run) else { return false };
        core.notebook.executing(run).is_some_and(|kernel| core.host_order.contains_key(&kernel))
    }

    /// Queues a plan on the store thread with `permit`, or carries out its effects at once when
    /// it needs no store. The ordered host requests of a queued plan are counted until they
    /// are carried out (`Core::host_order`).
    pub(crate) fn submit(&mut self, mut plan: Plan, permit: Option<Permit>) {
        // The workbench events of its commits follow them (module `workbench`).
        self.announce_workbench(&mut plan);
        if plan.needs_store() {
            match permit {
                Some(permit) => {
                    let ordered = plan.ordered_host_requests();
                    if !ordered.is_empty()
                        && let Some(core) = self.core.as_mut()
                    {
                        for kernel in &ordered {
                            *core.host_order.entry(*kernel).or_default() += 1;
                        }
                        plan.effect(Effect::HostOrderDone(ordered));
                    }
                    permit.send(plan.into_job());
                }
                None => {
                    tracing::error!("a change without a place in the store's queue was dropped")
                }
            }
        } else {
            self.execute(plan.into_effects());
        }
    }

    /// Carries out effects (`crate::notebook::Effect`) whose preconditions are durable.
    pub fn execute(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Reply { outlet, frame } => {
                    // A client that left gets nothing; its queue is closed.
                    let _ = outlet.reply(*frame);
                }
                Effect::Host { kernel, request } => {
                    if matches!(request, HostRequest::Durable { .. })
                        && let Some(core) = self.core.as_mut()
                    {
                        // The commit before it is durable: a flush that waited for it is due.
                        core.notebook.durable_carried_out(kernel);
                    }
                    let sent = self
                        .core
                        .as_ref()
                        .and_then(|core| core.hosts.get(&kernel))
                        .is_some_and(|host| host.send(request).is_ok());
                    if !sent {
                        tracing::debug!(kernel_session = %kernel, "a request for a host that has no task");
                    }
                }
                Effect::StartHost(kernel) => self.start_host(kernel, Start::Spawn),
                Effect::Notify(done) => {
                    let _ = done.send(());
                }
                Effect::HostOrderDone(kernels) => {
                    let Some(core) = self.core.as_mut() else { continue };
                    for kernel in kernels {
                        if let Some(queued) = core.host_order.get_mut(&kernel) {
                            *queued = queued.saturating_sub(1);
                            if *queued == 0 {
                                core.host_order.remove(&kernel);
                            }
                        }
                    }
                }
                Effect::Workbench(changes) => self.workbench_committed(changes),
            }
        }
        self.after_kernel_change();
    }

    /// Starts the host task of `kernel`: its request channel exists from now on, so requests
    /// planned before the task runs wait for it.
    pub(crate) fn start_host(&mut self, kernel: KernelSessionId, start: Start) {
        let Some(core) = self.core.as_mut() else { return };
        let (sender, requests) = mpsc::unbounded_channel();
        core.hosts.insert(kernel, sender);
        if core.orders.send(Order::Host { kernel, start, requests }).is_err() {
            core.hosts.remove(&kernel);
        }
    }

    /// Publishes the notebook's changes: every document delta and kernel session record it
    /// applied since the last call, in order. Called at the end of every operation on the
    /// notebook, under the hub's lock, so a document seen through the notebook is always at the
    /// sequence number of the last delta published. This is the one place where the serving
    /// layer takes the changes (`crate::seam`): its subscribers get them
    /// ([`Hub::publish_to_clients`]).
    fn publish_changes(&mut self) {
        let Some(core) = self.core.as_mut() else { return };
        let changes = core.notebook.take_changes();
        if !changes.is_empty() {
            self.publish_to_clients(&changes);
        }
    }

    /// Publishes the notebook's changes, re-arms the idle deadline, and finishes a forced stop
    /// once its kernels have ended.
    fn after_kernel_change(&mut self) {
        self.publish_changes();
        self.update_idle();
        let done = self.core.as_ref().is_some_and(|core| {
            core.stop_when_ended && core.notebook.served_kernels() == 0 && core.hosts.is_empty()
        });
        if done {
            tracing::info!("the kernels of a forced stop have ended");
            self.request_stop(StopReason::Requested);
        }
    }

    /// The store failed: the daemon stops (`docs/protocols/host.md` "Store failure").
    pub fn store_failed(&mut self, why: &str) {
        tracing::error!(why, "the store failed; stopping");
        self.request_stop(StopReason::StoreFailed);
    }

    fn status(&self) -> Answer {
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        let kernels = self.core.as_ref().map_or(0, |core| core.notebook.live_kernels());
        Answer::DaemonStatus(pb::DaemonStatusReply {
            daemon_version: self.identity.version.clone(),
            channel: self.identity.channel.as_str().to_owned(),
            instance_id: self.identity.instance.to_bytes().to_vec(),
            uptime_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            clients: count(self.client_count()),
            kernel_sessions: count(kernels),
            // Client 2.3: empty and 0 without a build directory.
            build: self.build.as_ref().map(|build| build.name.clone()).unwrap_or_default(),
            build_installed_ms: self.build.as_ref().map_or(0, |build| build.installed.0),
        })
    }

    /// `stop_daemon` with `hand_over` (client 2.3; spec §6.8 *Keep it running*): the daemon
    /// exits without ending any kernel session, never `BUSY`. Everything it acknowledged is
    /// durable already (an acknowledgement follows its commit), and the store thread finishes
    /// the jobs queued before it exits; the reply names no kernel, the connections are flushed
    /// and closed, and the session hosts keep their kernels and wait for the next daemon, which
    /// reconnects to them (host.md "Connection"). `UNSUPPORTED` with `force`.
    fn hand_over(&mut self, stop: &pb::StopDaemon) -> Outcome {
        if stop.force {
            let error = unsupported("hand_over and force exclude each other");
            return Outcome::Now(Answer::Error(error.into()), Next::Continue);
        }
        let live = self.core.as_ref().map_or(0, |core| core.notebook.live_kernels());
        tracing::info!(live_kernel_sessions = live, "hand-over requested by a client: exiting");
        self.request_stop(StopReason::HandOver);
        let stopping = Answer::DaemonStopping(pb::DaemonStopping { ending_kernels: Vec::new() });
        Outcome::Now(stopping, Next::Close)
    }

    /// `detect_profiles` (client 2.3; spec §10.6 "on demand", F-040): the executor detects off
    /// the runtime thread and hands the result to [`Hub::profiles_detected`], which answers once
    /// the profiles are stored. `BUSY` while another detection runs.
    fn detect_profiles(&mut self, conn: ConnId, request_id: u64) -> Outcome {
        let Some(core) = self.core.as_mut() else {
            let error = unsupported("this daemon does not serve the request yet");
            return Outcome::Now(Answer::Error(error.into()), Next::Continue);
        };
        if core.detecting {
            let error = RemoteError::new(ErrorCode::Busy, "another detection of profiles runs");
            return Outcome::Now(Answer::Error(error.into()), Next::Continue);
        }
        let detecting = Detecting { conn, request_id };
        if core.orders.send(Order::DetectProfiles(detecting)).is_err() {
            let error = RemoteError::new(ErrorCode::Internal, "the daemon is stopping");
            return Outcome::Now(Answer::Error(error.into()), Next::Continue);
        }
        core.detecting = true;
        Outcome::Read(Plan::default())
    }

    /// A detection of profiles asked for by `detecting` ended (`None`: it failed): the profiles
    /// it found are stored ([`Notebook::profiles_detected`]) and the client is answered once
    /// they are durable, with a place in the store's queue (`permit`; `None` when the store is
    /// gone).
    pub fn profiles_detected(
        &mut self,
        detecting: Detecting,
        detection: Option<&console_platform::profiles::Detection>,
        permit: Option<Permit>,
    ) {
        let Some(core) = self.core.as_mut() else { return };
        core.detecting = false;
        let (answer, mut plan) = match detection {
            Some(detection) => {
                let (detected, plan) = core.notebook.profiles_detected(detection);
                (Answer::ProfilesDetected((&detected).into()), plan)
            }
            None => {
                let error = RemoteError::new(ErrorCode::Internal, "the detection failed");
                (Answer::Error(error.into()), Plan::default())
            }
        };
        if let Some(outlet) = self.clients.get(&detecting.conn).cloned() {
            plan.effect(Effect::Reply {
                outlet,
                frame: Box::new(message(detecting.request_id, answer)),
            });
        }
        self.submit(plan, permit);
        self.after_kernel_change();
    }

    /// The build this daemon runs from, for `HelloAck` and `daemon_status` (client 2.3).
    #[must_use]
    pub fn daemon_build(&self) -> Option<&DaemonBuild> {
        self.build.as_ref()
    }

    /// Names the build this daemon runs from (`None`: no build directory).
    pub fn set_daemon_build(&mut self, build: Option<DaemonBuild>) {
        self.build = build;
    }

    /// `stop_daemon` (spec §6.1 `console daemon stop`, §3.10): refused with `BUSY` while kernel
    /// sessions are live unless `force` is set. With `force` the reply lists the kernel
    /// sessions that end; the daemon ends them (spec §6.7, the returned plan) and stops once
    /// their hosts have exited, or after [`FORCED_STOP_LIMIT`]. The requester's connection is
    /// closed after the reply.
    fn stop_daemon(&mut self, stop: &pb::StopDaemon) -> (Answer, Next, Plan) {
        tracing::info!(force = stop.force, "stop requested by a client");
        let live =
            self.core.as_ref().map(|core| core.notebook.live_kernel_ids()).unwrap_or_default();
        if live.is_empty() {
            let stopping =
                Answer::DaemonStopping(pb::DaemonStopping { ending_kernels: Vec::new() });
            match self.core.as_mut().filter(|core| !core.hosts.is_empty()) {
                // Hosts whose sessions have ended still wait for their last acknowledgement:
                // the daemon stops once they have exited (else they would wait for the next
                // daemon).
                Some(core) => {
                    core.stop_when_ended = true;
                    let at = tokio::time::Instant::now() + FORCED_STOP_LIMIT;
                    let _ = core.orders.send(Order::StopAt(at));
                    self.after_kernel_change();
                }
                None => self.request_stop(StopReason::Requested),
            }
            return (stopping, Next::Close, Plan::default());
        }
        if !stop.force {
            let error = RemoteError::new(
                ErrorCode::Busy,
                format!("{} kernel sessions are live; stop with force to end them", live.len()),
            );
            return (Answer::Error(error.into()), Next::Continue, Plan::default());
        }
        let (plan, ending) = self.end_for_stop(&live);
        let ending_kernels = ending.iter().map(|id| id.to_wire()).collect();
        (Answer::DaemonStopping(pb::DaemonStopping { ending_kernels }), Next::Close, plan)
    }

    /// Ends `kernels` for a forced stop, and orders the stop after [`FORCED_STOP_LIMIT`] in
    /// case they do not end. Returns the kernels being ended: a session whose host was not
    /// reconnected since the daemon's start cannot be (its host keeps running, and the next
    /// daemon finds it).
    fn end_for_stop(&mut self, kernels: &[KernelSessionId]) -> (Plan, Vec<KernelSessionId>) {
        let mut plan = Plan::default();
        let mut ending = Vec::new();
        let Some(core) = self.core.as_mut() else { return (plan, ending) };
        core.stop_when_ended = true;
        let now = Now::current();
        for kernel in kernels {
            match core.notebook.end_kernel(*kernel, now) {
                Ok(ended) => {
                    plan.extend(ended);
                    ending.push(*kernel);
                }
                Err(error) => {
                    tracing::warn!(kernel_session = %kernel, %error, "a kernel could not be ended");
                }
            }
        }
        let _ = core.orders.send(Order::StopAt(now.mono + FORCED_STOP_LIMIT));
        (plan, ending)
    }
}

fn unsupported(why: &str) -> RemoteError {
    RemoteError::new(ErrorCode::Unsupported, why)
}

/// Whether an answer says only that the target's state does not allow the request now
/// (`BUSY`): under a plain operation ID it is not remembered, so that a repeat with the same ID
/// is carried out once the state allows it (spec §7.5).
fn is_temporary(answer: &Answer) -> bool {
    matches!(answer, Answer::Error(error) if error.code == common_pb::ErrorCode::Busy as i32)
}

#[cfg(test)]
mod clipboard_tests;
#[cfg(test)]
mod order_tests;
#[cfg(test)]
mod search_tests;
#[cfg(test)]
mod tests;
