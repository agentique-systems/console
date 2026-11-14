//! One connection to the daemon: handshake, request/reply correlation, and stream events
//! (spec §6.5; ADR-010 "Request/reply").
//!
//! A connection has two helper threads. The *reader* blocks in the transport, hands every
//! reply to the thread that waits for it (matched by `request_id`), and copies every stream
//! frame (`request_id == 0`) to the event receivers. The *watchdog* sleeps; its only job is
//! to end a connection whose daemon has stopped taking requests (see [`Tunables`]). Requests
//! are written by the calling thread under a short lock, so any number of threads can share
//! one [`Client`].
//!
//! # No call blocks forever
//!
//! * Waiting for a reply is bounded by the request timeout ([`ClientError::Timeout`]).
//! * Writing a request blocks only while the daemon does not read. A healthy daemon reads
//!   whenever this client's replies are not backed up, and they cannot back up here: the
//!   reader thread never waits for anybody. So a write that does not finish means the daemon
//!   is hung. The watchdog notices a write that has been in progress for the write limit
//!   (30 s, detected within 40 s), ends the connection, and the call returns
//!   [`ClientError::Disconnected`].

use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use console_domain::ResourceId;
use console_platform::ipc::IpcError;
use console_platform::ipc::blocking::{FrameReader, FrameWriter, Stream};
use console_platform::spawn::Spawned;
use console_protocol::handshake::{check_ack, hello};
use console_protocol::version::CLIENT_SUPPORTED;
use console_protocol::{Channel, FrameCodec, ProtocolVersion, capability, pb};
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;

use crate::error::ClientError;
use crate::options::ClientOptions;

/// Shortest wait for the daemon's `HelloAck`, even when the connect timeout is almost used up
/// by starting the daemon.
const MIN_HANDSHAKE_WAIT: Duration = Duration::from_millis(250);

/// Events buffered per receiver returned by [`Client::events`] *(tunable)*. A receiver that
/// falls this far behind is closed; see [`Client::events`].
pub const EVENT_QUEUE_CAPACITY: usize = 4096;

/// Capabilities this client announces in its `Hello`.
const CAPABILITIES: &[&str] = &[capability::TOY];

/// The time limits of one connection. All *(tunable)*; the tests shorten them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tunables {
    /// How long [`Client::request`] waits for a reply. The daemon answers every request at
    /// once; a longer silence means it hangs.
    pub request_timeout: Duration,
    /// How long one request may take to be written before the connection counts as dead.
    pub write_stall_limit: Duration,
    /// How often the watchdog looks while requests are being written. A stalled write is
    /// noticed at most this much after `write_stall_limit`.
    pub watch_period: Duration,
}

impl Default for Tunables {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(30),
            write_stall_limit: Duration::from_secs(30),
            watch_period: Duration::from_secs(10),
        }
    }
}

/// The daemon at the other end, as it described itself in `HelloAck` (spec §6.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonInfo {
    /// The daemon's version string.
    pub version: String,
    /// The release channel it serves.
    pub channel: Channel,
    /// Its process ID.
    pub pid: u32,
    /// The capabilities it announced; see `console_protocol::capability`.
    pub capabilities: Vec<String>,
}

/// Why a connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectReason {
    /// The last [`Client`] clone was dropped.
    Local,
    /// The daemon closed the connection: it stopped, or it disconnected this client because
    /// the client did not keep up with its stream.
    Remote,
    /// The transport or the framing failed, or the daemon stopped taking requests; the text
    /// says which.
    Error(String),
}

/// What a receiver from [`Client::events`] yields.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    /// A stream frame: a daemon-to-client message that answers no request, such as
    /// `ToyEvent`.
    ///
    /// Boxed because the message types are large and a receiver buffers thousands of events.
    Stream(Box<Reply>),
    /// The connection ended. Nothing follows.
    Disconnected(DisconnectReason),
}

/// A reply on its way to the thread that waits for it. `None`: a reply frame without a body
/// this build knows.
type Waiter = SyncSender<Option<Reply>>;

#[derive(Debug, Default)]
struct State {
    /// Requests that were sent and not answered yet.
    pending: HashMap<u64, Waiter>,
    /// The receivers handed out by [`Client::events`] that still exist, by registration.
    subscribers: Vec<(u64, SyncSender<ClientEvent>)>,
    next_subscriber: u64,
    /// Set once, when the connection has ended.
    closed: Option<DisconnectReason>,
}

/// What the helper threads and the requesting threads share.
#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    /// Set before this side shuts the connection down, so the reader can tell why it ended.
    closing: AtomicBool,
    /// The request ID of the write that is in progress; 0 when none is.
    writing: AtomicU64,
    /// Whether the watchdog sleeps until somebody wakes it.
    watchdog_asleep: AtomicBool,
}

/// A panic in a thread that holds one of this module's locks leaves the data consistent:
/// every critical section only inserts into or removes from a collection.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// Routes one frame from the daemon.
    fn dispatch(&self, frame: pb::ServerFrame) {
        let mut state = lock(&self.state);
        if frame.request_id != 0 {
            match state.pending.remove(&frame.request_id) {
                // The waiter's channel holds one message and gets exactly one: never blocks.
                Some(waiter) => drop(waiter.try_send(frame.body)),
                None => tracing::debug!(
                    request_id = frame.request_id,
                    "dropping a reply nobody waits for (the request timed out)"
                ),
            }
            return;
        }
        // A stream message added by a newer protocol minor decodes without a body.
        let Some(body) = frame.body else { return };
        let body = Box::new(body);
        state.subscribers.retain(|(_, subscriber)| {
            let delivered = subscriber.try_send(ClientEvent::Stream(body.clone())).is_ok();
            if !delivered {
                tracing::debug!("closing an event receiver that fell behind");
            }
            delivered
        });
    }

    /// Ends the connection for everybody who waits on it. The first reason stays.
    fn close(&self, reason: DisconnectReason) {
        let mut state = lock(&self.state);
        if state.closed.is_some() {
            return;
        }
        // Dropping the waiters wakes every pending request with `Disconnected`.
        state.pending.clear();
        for (_, subscriber) in state.subscribers.drain(..) {
            let _ = subscriber.try_send(ClientEvent::Disconnected(reason.clone()));
        }
        state.closed = Some(reason);
    }
}

/// The reader thread: runs until the connection ends.
fn read_loop(mut reader: FrameReader<Stream>, shared: &Shared) {
    let reason = loop {
        match reader.read::<pb::ServerFrame>() {
            Ok(Some(frame)) => shared.dispatch(frame),
            Ok(None) if shared.closing.load(Ordering::SeqCst) => break DisconnectReason::Local,
            Ok(None) => break DisconnectReason::Remote,
            Err(_) if shared.closing.load(Ordering::SeqCst) => break DisconnectReason::Local,
            Err(error) => {
                // Every read error is fatal for the connection (ADR-010): make writes fail too.
                let _ = reader.get_ref().shutdown();
                break DisconnectReason::Error(error.to_string());
            }
        }
    };
    shared.close(reason);
}

/// The watchdog thread: ends the connection when one request has been in the transport's
/// hands for longer than the write limit, which only a hung daemon causes.
///
/// It costs nothing while the connection is idle: after one period without a write it sleeps
/// until the next writer wakes it. While requests flow it looks once per period.
fn watch_writes(shared: &Shared, control: &Stream, tunables: Tunables) {
    // The write that was in progress at an earlier look, and since when it has been seen.
    let mut stalled: Option<(u64, Instant)> = None;
    let mut quiet_looks = 0u32;
    loop {
        if shared.closing.load(Ordering::SeqCst) {
            return;
        }
        let writing = shared.writing.load(Ordering::SeqCst);
        if writing == 0 {
            stalled = None;
            if quiet_looks == 0 {
                quiet_looks = 1;
                std::thread::park_timeout(tunables.watch_period);
                continue;
            }
            // Nothing was written for a whole period. Announce the sleep first and look
            // again, so a writer that starts right now either is seen here or sees the
            // announcement and wakes this thread.
            quiet_looks = 0;
            shared.watchdog_asleep.store(true, Ordering::SeqCst);
            let idle = shared.writing.load(Ordering::SeqCst) == 0;
            if idle && !shared.closing.load(Ordering::SeqCst) {
                std::thread::park();
            }
            shared.watchdog_asleep.store(false, Ordering::SeqCst);
            continue;
        }
        quiet_looks = 0;
        match stalled {
            Some((request, since)) if request == writing => {
                if since.elapsed() >= tunables.write_stall_limit {
                    let limit = tunables.write_stall_limit;
                    tracing::warn!(
                        ?limit,
                        "the daemon does not take requests; closing the connection"
                    );
                    shared.close(DisconnectReason::Error(format!(
                        "the daemon did not accept a request within {limit:?}"
                    )));
                    // Makes the blocked write, and the reader, return.
                    let _ = control.shutdown();
                    return;
                }
            }
            _ => stalled = Some((writing, Instant::now())),
        }
        std::thread::park_timeout(tunables.watch_period);
    }
}

/// The transport side of a client: writer, helper threads, and the request table.
struct Link {
    writer: Mutex<FrameWriter<Stream>>,
    /// A handle that is only used to shut the connection down.
    control: Stream,
    shared: Arc<Shared>,
    tunables: Tunables,
    next_request: AtomicU64,
    reader: Option<JoinHandle<()>>,
    watchdog: Option<JoinHandle<()>>,
}

impl Link {
    /// Takes over a connected stream and starts its helper threads.
    fn start(stream: Stream, tunables: Tunables) -> Result<Link, ClientError> {
        let io = |error| ClientError::Ipc(IpcError::Io(error));
        let control = stream.try_clone().map_err(io)?;
        let watch_control = stream.try_clone().map_err(io)?;
        let reader = FrameReader::new(stream.try_clone().map_err(io)?, FrameCodec::new());
        let shared = Arc::new(Shared::default());

        let reader_shared = Arc::clone(&shared);
        let reader = std::thread::Builder::new()
            .name("console-client-reader".to_owned())
            .spawn(move || read_loop(reader, &reader_shared))
            .map_err(io)?;
        let mut link = Link {
            writer: Mutex::new(FrameWriter::new(stream, FrameCodec::new())),
            control,
            shared: Arc::clone(&shared),
            tunables,
            // 0 is reserved for stream events (ADR-010).
            next_request: AtomicU64::new(1),
            reader: Some(reader),
            watchdog: None,
        };
        // If this fails, dropping `link` shuts the connection down and ends the reader.
        let watchdog = std::thread::Builder::new()
            .name("console-client-watchdog".to_owned())
            .spawn(move || watch_writes(&shared, &watch_control, tunables))
            .map_err(io)?;
        link.watchdog = Some(watchdog);
        Ok(link)
    }

    fn forget(&self, request_id: u64) {
        lock(&self.shared.state).pending.remove(&request_id);
    }

    /// Writes one frame, watched: see [`watch_writes`].
    fn write(&self, frame: &pb::ClientFrame) -> Result<(), IpcError> {
        let mut writer = lock(&self.writer);
        self.shared.writing.store(frame.request_id, Ordering::SeqCst);
        if self.shared.watchdog_asleep.swap(false, Ordering::SeqCst)
            && let Some(watchdog) = &self.watchdog
        {
            watchdog.thread().unpark();
        }
        let written = writer.write(frame);
        self.shared.writing.store(0, Ordering::SeqCst);
        written
    }

    /// Sends one request and waits up to `wait` for its reply.
    fn request(&self, body: Request, wait: Duration) -> Result<Reply, ClientError> {
        let request_id = self.next_request.fetch_add(1, Ordering::Relaxed);
        let (waiter, reply) = mpsc::sync_channel(1);
        {
            let mut state = lock(&self.shared.state);
            if state.closed.is_some() {
                return Err(ClientError::Disconnected);
            }
            state.pending.insert(request_id, waiter);
        }

        let frame = pb::ClientFrame { request_id, operation_id: Vec::new(), body: Some(body) };
        if let Err(error) = self.write(&frame) {
            self.forget(request_id);
            return Err(match error {
                IpcError::Closed => ClientError::Disconnected,
                // The message was refused before a byte was written: the connection is intact.
                IpcError::Frame(_) => ClientError::Ipc(error),
                other => {
                    // A torn frame may be on the wire; the connection cannot be used again.
                    let _ = self.control.shutdown();
                    ClientError::Ipc(other)
                }
            });
        }

        match reply.recv_timeout(wait) {
            Ok(Some(Reply::Error(error))) => Err(ClientError::Remote(error.into())),
            Ok(Some(body)) => Ok(body),
            Ok(None) => Err(ClientError::UnexpectedReply { request: "a request" }),
            Err(RecvTimeoutError::Timeout) => {
                self.forget(request_id);
                Err(ClientError::Timeout(wait))
            }
            Err(RecvTimeoutError::Disconnected) => Err(ClientError::Disconnected),
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.shared.closing.store(true, Ordering::SeqCst);
        if let Some(watchdog) = self.watchdog.take() {
            watchdog.thread().unpark();
            let _ = watchdog.join();
        }
        // The shutdown wakes the reader; it then drops its handle to the connection. Waiting
        // for that means the connection is fully closed when the last `Client` is gone
        // (on Windows the daemon sees the end only when every handle is closed).
        match self.control.shutdown() {
            Ok(()) => {
                if let Some(reader) = self.reader.take() {
                    let _ = reader.join();
                }
            }
            // The reader cannot be woken, so it cannot be waited for either. It ends when
            // the daemon closes the connection or this process exits; say so instead of
            // leaving a thread behind without a trace.
            Err(error) => tracing::warn!(
                %error,
                "the connection could not be shut down; its reader thread stays until the \
                 daemon closes the connection"
            ),
        }
    }
}

/// Takes a receiver's place in the connection's books away when the receiver is dropped.
#[derive(Debug)]
struct Registration {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&self.shared.state).subscribers.retain(|(id, _)| *id != self.id);
    }
}

/// The receiving end of a connection's event stream; see [`Client::events`].
///
/// It dereferences to [`std::sync::mpsc::Receiver<ClientEvent>`], so `recv`, `recv_timeout`,
/// `try_recv`, and `iter` are called on it directly and it can be passed where a
/// `&Receiver<ClientEvent>` is expected. Dropping it frees its buffer at once; the standard
/// receiver alone could only be noticed missing when the next event failed to be delivered.
#[derive(Debug)]
pub struct EventReceiver {
    receiver: mpsc::Receiver<ClientEvent>,
    _registration: Registration,
}

impl Deref for EventReceiver {
    type Target = mpsc::Receiver<ClientEvent>;

    fn deref(&self) -> &Self::Target {
        &self.receiver
    }
}

impl<'a> IntoIterator for &'a EventReceiver {
    type Item = ClientEvent;
    type IntoIter = mpsc::Iter<'a, ClientEvent>;

    fn into_iter(self) -> Self::IntoIter {
        self.receiver.iter()
    }
}

struct Inner {
    link: Link,
    negotiated: ProtocolVersion,
    daemon: DaemonInfo,
    spawned: Option<Spawned>,
}

/// A connection to the daemon that has completed the handshake (spec §6.5).
///
/// `Send + Sync` and cheap to clone: clones share the connection, and any number of threads
/// may send requests at the same time. The connection closes when the last clone is dropped.
/// That never ends anything in the daemon: resources belong to the daemon, not to a client
/// (spec §4.5 invariant).
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("negotiated", &self.inner.negotiated)
            .field("daemon", &self.inner.daemon)
            .finish_non_exhaustive()
    }
}

/// Unwraps the reply variant a request asks for.
macro_rules! expect_reply {
    ($reply:expr, $request:literal, $variant:path) => {
        match $reply {
            $variant(reply) => Ok(reply),
            _ => Err(ClientError::UnexpectedReply { request: $request }),
        }
    };
}

impl Client {
    /// Performs the handshake on a connected stream. `deadline` bounds the wait for the
    /// daemon's acknowledgement.
    pub(crate) fn establish(
        stream: Stream,
        options: &ClientOptions,
        deadline: Instant,
        spawned: Option<Spawned>,
    ) -> Result<Client, ClientError> {
        Self::establish_with(stream, options, deadline, spawned, Tunables::default())
    }

    /// [`Client::establish`] with other time limits.
    pub(crate) fn establish_with(
        stream: Stream,
        options: &ClientOptions,
        deadline: Instant,
        spawned: Option<Spawned>,
        tunables: Tunables,
    ) -> Result<Client, ClientError> {
        let link = Link::start(stream, tunables)?;
        let hello =
            hello(options.client_kind, &options.client_version, CLIENT_SUPPORTED, CAPABILITIES);
        let wait = deadline.saturating_duration_since(Instant::now()).max(MIN_HANDSHAKE_WAIT);
        let reply = match link.request(Request::Hello(hello), wait) {
            Err(ClientError::Timeout(_)) => {
                return Err(ClientError::ConnectTimeout(options.connect_timeout));
            }
            other => other?,
        };
        let ack = expect_reply!(reply, "Hello", Reply::HelloAck)?;
        let negotiated = check_ack(&ack, CLIENT_SUPPORTED)?;
        if ack.channel != options.channel.as_str() {
            return Err(ClientError::WrongChannel {
                expected: options.channel.clone(),
                actual: ack.channel,
            });
        }
        let daemon = DaemonInfo {
            version: ack.daemon_version,
            channel: options.channel.clone(),
            pid: ack.daemon_pid,
            capabilities: ack.capabilities,
        };
        tracing::debug!(
            channel = %daemon.channel,
            daemon_pid = daemon.pid,
            protocol = %negotiated,
            "connected to the daemon"
        );
        Ok(Client { inner: Arc::new(Inner { link, negotiated, daemon, spawned }) })
    }

    /// The protocol version both sides speak on this connection (spec §6.5 "Handshake").
    #[must_use]
    pub fn negotiated(&self) -> ProtocolVersion {
        self.inner.negotiated
    }

    /// The daemon's version, channel, process ID, and capabilities, from its `HelloAck`.
    #[must_use]
    pub fn daemon(&self) -> &DaemonInfo {
        &self.inner.daemon
    }

    /// The daemon process this connect call started, if it started one (spec §6.7).
    ///
    /// When several clients start the daemon at the same moment, all but one of the started
    /// processes exit at once; the process described here may be one of those. Which process
    /// serves is [`Client::daemon`]. A [`SpawnMethod::InsideJob`] result means the daemon
    /// could not be detached from this process's job object and will die with it: the caller
    /// should warn the user.
    ///
    /// [`SpawnMethod::InsideJob`]: console_platform::spawn::SpawnMethod::InsideJob
    #[must_use]
    pub fn spawned(&self) -> Option<Spawned> {
        self.inner.spawned
    }

    /// Sends one request and waits for its reply. A reply of type `Error` becomes
    /// [`ClientError::Remote`].
    ///
    /// Never blocks forever: [`ClientError::Timeout`] when the daemon does not answer within
    /// 30 s, and
    /// [`ClientError::Disconnected`] when the connection ends first, including when the
    /// daemon does not even take the request for 30 s.
    ///
    /// **Ordering.** If the request causes a stream event for this connection (for example
    /// `ToyBump` on a resource this connection is subscribed to), the daemon sends the event
    /// before the reply. When this call returns, the event is already in every receiver from
    /// [`Client::events`] that existed when it arrived.
    pub fn request(&self, body: Request) -> Result<Reply, ClientError> {
        self.inner.link.request(body, self.inner.link.tunables.request_timeout)
    }

    /// A new receiver for stream frames (`request_id == 0`) and the final
    /// [`ClientEvent::Disconnected`].
    ///
    /// Every receiver gets every frame that arrives after this call, in order. Call it
    /// *before* subscribing to a resource, otherwise the first events can be missed.
    ///
    /// A receiver buffers up to [`EVENT_QUEUE_CAPACITY`] events. One that falls further behind
    /// is closed without a `Disconnected` event (its `recv` fails once the buffer is drained),
    /// while the connection and all other receivers carry on. Its owner then asks for a new
    /// receiver and subscribes again with the last sequence number it applied (spec §6.5
    /// "Reliability"). On a connection that has already ended, the receiver yields
    /// `Disconnected` at once. Dropping a receiver releases its buffer immediately.
    #[must_use]
    pub fn events(&self) -> EventReceiver {
        let shared = &self.inner.link.shared;
        let (sender, receiver) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
        let mut state = lock(&shared.state);
        let id = state.next_subscriber;
        state.next_subscriber += 1;
        match &state.closed {
            Some(reason) => drop(sender.try_send(ClientEvent::Disconnected(reason.clone()))),
            None => state.subscribers.push((id, sender)),
        }
        EventReceiver { receiver, _registration: Registration { shared: Arc::clone(shared), id } }
    }

    /// How many event receivers the connection currently delivers to.
    #[cfg(test)]
    pub(crate) fn receiver_count(&self) -> usize {
        lock(&self.inner.link.shared.state).subscribers.len()
    }

    /// Round trip to the daemon; returns the nonce it echoed.
    pub fn ping(&self, nonce: u64) -> Result<u64, ClientError> {
        let reply = self.request(Request::Ping(pb::PingRequest { nonce }))?;
        Ok(expect_reply!(reply, "Ping", Reply::Ping)?.nonce)
    }

    /// The daemon's version, channel, process ID, uptime, client count, and live resource
    /// count.
    pub fn daemon_status(&self) -> Result<pb::DaemonStatusResponse, ClientError> {
        let reply = self.request(Request::DaemonStatus(pb::DaemonStatusRequest {}))?;
        expect_reply!(reply, "DaemonStatus", Reply::DaemonStatus)
    }

    /// Asks the daemon to exit. While live resources exist it refuses with
    /// `PERMISSION_DENIED` unless `force` is set, because stopping the daemon ends them
    /// (spec §4.5, §6.7). On success the connection ends shortly afterwards.
    pub fn daemon_stop(&self, force: bool) -> Result<(), ClientError> {
        let reply = self.request(Request::DaemonStop(pb::DaemonStopRequest { force }))?;
        expect_reply!(reply, "DaemonStop", Reply::DaemonStop).map(|_| ())
    }

    /// Creates a toy counter in the daemon. It ticks by itself every `tick_interval_ms`
    /// milliseconds (10 ms to 1 hour; `INVALID_REQUEST` outside that range); with 0 it only
    /// advances on [`Client::toy_bump`]. The resource belongs to the daemon and outlives this
    /// connection.
    pub fn toy_create(&self, tick_interval_ms: u32) -> Result<ResourceId, ClientError> {
        let reply = self.request(Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms }))?;
        let created = expect_reply!(reply, "ToyCreate", Reply::ToyCreate)?;
        ResourceId::from_bytes(&created.resource_id)
            .map_err(|_| ClientError::UnexpectedReply { request: "ToyCreate" })
    }

    /// Every toy resource with its last sequence number and value.
    pub fn toy_list(&self) -> Result<Vec<pb::ToyInfo>, ClientError> {
        let reply = self.request(Request::ToyList(pb::ToyListRequest {}))?;
        Ok(expect_reply!(reply, "ToyList", Reply::ToyList)?.resources)
    }

    /// Advances a toy counter by one; returns the sequence number of the resulting event.
    ///
    /// If this connection is subscribed to the resource, the event with that sequence number
    /// has been delivered to its event receivers before this call returns: the daemon sends
    /// an event that a request causes ahead of the reply to that request.
    pub fn toy_bump(&self, resource: ResourceId) -> Result<u64, ClientError> {
        let resource_id = resource.to_bytes().to_vec();
        let reply = self.request(Request::ToyBump(pb::ToyBumpRequest { resource_id }))?;
        Ok(expect_reply!(reply, "ToyBump", Reply::ToyBump)?.seq)
    }

    /// Subscribes this connection to a toy resource. `last_seq` is the sequence number of the
    /// last event the caller has applied (0 = none).
    ///
    /// With `snapshot == false` in the reply, the events after `last_seq` follow on
    /// [`Client::events`] without a gap or a duplicate, then the live ones. With
    /// `snapshot == true` the daemon's log no longer reaches back: the caller replaces its
    /// state with `snapshot_value` at `resume_seq`, and the events after `resume_seq` follow.
    /// The reply is sent before the first of those events.
    pub fn toy_subscribe(
        &self,
        resource: ResourceId,
        last_seq: u64,
    ) -> Result<pb::ToySubscribeResponse, ClientError> {
        let resource_id = resource.to_bytes().to_vec();
        let subscribe = pb::ToySubscribeRequest { resource_id, last_seq };
        let reply = self.request(Request::ToySubscribe(subscribe))?;
        expect_reply!(reply, "ToySubscribe", Reply::ToySubscribe)
    }

    /// Destroys a toy resource. Its subscribers receive no further events.
    pub fn toy_destroy(&self, resource: ResourceId) -> Result<(), ClientError> {
        let resource_id = resource.to_bytes().to_vec();
        let reply = self.request(Request::ToyDestroy(pb::ToyDestroyRequest { resource_id }))?;
        expect_reply!(reply, "ToyDestroy", Reply::ToyDestroy).map(|_| ())
    }
}
