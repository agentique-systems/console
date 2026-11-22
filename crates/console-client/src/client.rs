//! One connection to the daemon: handshake, request/answer correlation, and stream messages
//! (spec §7.2, §7.5).
//!
//! A connection has two helper threads. The *reader* blocks in the transport and hands every
//! frame to the [`Router`], which gives an answer to whoever waits for it (matched by
//! `request_id`) and copies stream messages (`request_id == 0`) to the event receivers. The
//! *watchdog* sleeps; it ends a connection whose daemon has stopped taking requests. Requests
//! are written by the calling thread under the writer's lock, so any number of threads can
//! share one [`Client`].
//!
//! # Locks
//!
//! There are two: the writer's and the router's. A thread that sends takes the writer's lock,
//! registers its request with the router (a short critical section without I/O), writes, and
//! lets go; so requests are on the wire in the order they were registered, and no lock but the
//! writer's own is held while a thread is blocked in the transport. The reader and the
//! watchdog take the router's lock only, never the writer's: a request that is slow to be
//! written or slow to be answered delays neither the delivery of stream messages nor other
//! answers.
//!
//! # No call blocks forever
//!
//! * Waiting for an answer is bounded by the request timeout ([`ClientError::Timeout`]).
//! * Writing a request blocks only while the daemon does not read. A healthy daemon reads
//!   whenever this client's answers are not backed up, and they cannot back up here: the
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

use console_platform::ipc::IpcError;
use console_platform::ipc::blocking::{FrameReader, FrameWriter, Stream};
use console_platform::spawn::Spawned;
use console_protocol::client::{
    self, CLIENT_SUPPORTED, OperationId, OperationKey, Reply as ReplyKind, SequencedId, StreamId,
    expected_reply, pb, reply_kind,
};
use console_protocol::common::handshake::{DaemonBuild, DaemonInstanceId, check_ack, hello};
use console_protocol::common::{ErrorCode, RemoteError, codec};
use console_protocol::{Channel, ProtocolVersion};

use crate::error::ClientError;
use crate::operation::Operation;
use crate::options::ClientOptions;

/// A request: one arm of `ClientMessage.body`.
pub type Request = pb::client_message::Body;
/// An answer or a stream message: one arm of `ServerMessage.body`.
pub type Answer = pb::server_message::Body;

/// Shortest wait for the daemon's `HelloAck`, even when the connect timeout is almost used up
/// by starting the daemon.
const MIN_HANDSHAKE_WAIT: Duration = Duration::from_millis(250);

/// Stream messages buffered per receiver returned by [`Client::events`] *(tunable)*. A
/// receiver that falls this far behind is closed; see [`Client::events`].
pub const EVENT_QUEUE_CAPACITY: usize = 4096;

/// Capabilities this client announces in its `Hello`: none yet.
const CAPABILITIES: &[&str] = &[];

/// The time limits of one connection. All *(tunable)*; the tests shorten them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tunables {
    /// How long a request waits for its answer. The daemon answers every request at once; a
    /// longer silence means it hangs.
    pub request_timeout: Duration,
    /// How long one request may take to be written before the connection counts as dead.
    pub write_stall_limit: Duration,
    /// How often the watchdog looks while a request is being written. A stalled write is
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

/// The daemon at the other end, as it described itself in `HelloAck` (spec §7.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonInfo {
    /// The daemon's version string. Untrusted text.
    pub version: String,
    /// The release channel it serves.
    pub channel: Channel,
    /// The random value the daemon process chose when it started (spec §7.2).
    ///
    /// A client that reconnects and finds another value is talking to another daemon process:
    /// every sequence number it held is void, and a mutating request it could not finish is
    /// not repeated there ([`ClientError::AnotherDaemon`]). The process ID could not say this,
    /// because the system reuses process IDs.
    pub instance: DaemonInstanceId,
    /// The capabilities it announced.
    pub capabilities: Vec<String>,
    /// The build it runs from (client protocol 2.3; spec §6.8): `None` for a daemon that runs
    /// from no build directory, or one of an earlier minor. A GUI whose own build is newer
    /// (installed later) offers *Keep it running* ([`Client::hand_over_daemon`]) or *Restart the
    /// engine*.
    pub build: Option<DaemonBuild>,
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
    /// A stream message: a daemon-to-client message that answers no request (spec §7.4).
    ///
    /// Boxed because the message types are large and a receiver buffers thousands of them.
    Stream(Box<Answer>),
    /// The connection ended. Nothing follows.
    Disconnected(DisconnectReason),
}

/// Counters of what a connection dropped (spec §12.2 "IPC: typed validation of every
/// message"). They only grow. For diagnostics: none of them is an error of a call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClientStats {
    /// Answers with a request ID that no waiting request has: an ID that was never used, or
    /// a request that timed out.
    pub unmatched_answers: u64,
    /// Stream messages without a body this build knows (a newer protocol minor's message).
    pub unknown_stream_messages: u64,
}

/// An answer on its way to the thread that waits for it. `None`: an answer frame without a
/// body this build knows.
type Waiter = SyncSender<Option<Answer>>;

/// Who gets which frame (spec §7.5 "Every request gets exactly one answer"). No I/O, no clock.
#[derive(Debug, Default)]
struct Router {
    /// Requests that wait for one answer each.
    waiters: HashMap<u64, Waiter>,
    /// The receivers handed out by [`Client::events`] that still exist, by registration.
    subscribers: Vec<(u64, SyncSender<ClientEvent>)>,
    next_subscriber: u64,
    /// Set once, when the connection has ended.
    closed: Option<DisconnectReason>,
    /// The request ID of the `Hello` while it waits for its answer.
    hello: Option<u64>,
    /// Set when the `Hello` has been answered. Until then, an error with request ID 0 is the
    /// daemon's refusal of the connection; see [`Router::dispatch`].
    handshake_done: bool,
    /// A refusal that arrived before the `Hello` was registered: the daemon may refuse a
    /// connection (for example `QUOTA_EXCEEDED` at its connection limit) without reading.
    refusal: Option<Answer>,
    stats: ClientStats,
}

impl Router {
    /// A request is about to be sent as request `id` and will wait for one answer. `hello`:
    /// the request is the handshake's `Hello`.
    ///
    /// A refusal of the connection that arrived before the `Hello` answers it at once, even
    /// when the daemon has closed the connection since: that is what a refusing daemon does.
    fn register(&mut self, id: u64, waiter: Waiter, hello: bool) -> Result<(), ClientError> {
        if hello && !self.handshake_done {
            if let Some(refusal) = self.refusal.take() {
                self.handshake_done = true;
                // An empty channel of capacity one: never blocks.
                drop(waiter.try_send(Some(refusal)));
                return Ok(());
            }
            self.hello = Some(id);
        }
        if self.closed.is_some() {
            return Err(ClientError::Disconnected);
        }
        self.waiters.insert(id, waiter);
        Ok(())
    }

    /// Request `id` was not sent after all, or its caller stopped waiting.
    fn forget(&mut self, id: u64) {
        self.waiters.remove(&id);
    }

    /// Routes one frame from the daemon. Never blocks.
    ///
    /// A frame with request ID 0 is a stream message, except before the handshake is done: an
    /// error then answers no request of this client and can only be the daemon's refusal of
    /// the connection (spec §7.2). It is the answer to the `Hello`, so the connect fails with
    /// the daemon's reason instead of waiting for an answer that never comes.
    fn dispatch(&mut self, frame: pb::ServerMessage) {
        let pb::ServerMessage { request_id, body } = frame;
        let refusal =
            request_id == 0 && !self.handshake_done && matches!(body, Some(Answer::Error(_)));
        let id = match (request_id, refusal, self.hello) {
            (0, true, Some(hello)) => hello,
            (0, true, None) => {
                // The first refusal is the one that counts.
                self.refusal = self.refusal.take().or(body);
                return;
            }
            (0, false, _) => {
                match body {
                    Some(body) => self.fan_out(Box::new(body)),
                    // A stream message added by a newer protocol minor decodes without a body.
                    None => self.stats.unknown_stream_messages += 1,
                }
                return;
            }
            (id, _, _) => id,
        };
        if self.hello == Some(id) {
            self.hello = None;
            self.handshake_done = true;
        }
        match self.waiters.remove(&id) {
            // The waiter's channel holds one message and gets exactly one: never blocks.
            Some(waiter) => drop(waiter.try_send(body)),
            None => {
                self.stats.unmatched_answers += 1;
                tracing::debug!(request_id = id, "dropping an answer that no request waits for");
            }
        }
    }

    /// Copies a stream message to every receiver; one that is full is closed.
    fn fan_out(&mut self, body: Box<Answer>) {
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

    /// Ends the connection for everybody who waits on it. The first reason stays.
    fn close(&mut self, reason: DisconnectReason) {
        if self.closed.is_some() {
            return;
        }
        // Dropping the waiters wakes every waiting call with `Disconnected`.
        self.waiters.clear();
        for (_, subscriber) in self.subscribers.drain(..) {
            let _ = subscriber.try_send(ClientEvent::Disconnected(reason.clone()));
        }
        self.closed = Some(reason);
    }

    /// Registers a receiver of [`Client::events`]; on an ended connection it gets the end.
    fn subscribe(&mut self, sender: SyncSender<ClientEvent>) -> u64 {
        let id = self.next_subscriber;
        self.next_subscriber += 1;
        match &self.closed {
            Some(reason) => drop(sender.try_send(ClientEvent::Disconnected(reason.clone()))),
            None => self.subscribers.push((id, sender)),
        }
        id
    }

    /// A receiver of [`Client::events`] was dropped.
    fn unsubscribe(&mut self, id: u64) {
        self.subscribers.retain(|(subscriber, _)| *subscriber != id);
    }
}

/// What the helper threads and the requesting threads share.
#[derive(Debug, Default)]
struct Shared {
    router: Mutex<Router>,
    /// Set before this side shuts the connection down, so the reader can tell why it ended.
    closing: AtomicBool,
    /// The request ID of the write that is in progress; 0 when none is.
    writing: AtomicU64,
}

/// A panic in a thread that holds one of this crate's locks leaves the data consistent:
/// every critical section only inserts into or removes from a collection.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// Ends the connection for everybody who waits on it. The first reason stays.
    fn close(&self, reason: DisconnectReason) {
        lock(&self.router).close(reason);
    }
}

/// The reader thread: runs until the connection ends.
fn read_loop(mut reader: FrameReader<Stream>, shared: &Shared) {
    let reason = loop {
        match reader.read::<pb::ServerMessage>() {
            Ok(Some(frame)) => lock(&shared.router).dispatch(frame),
            Ok(None) if shared.closing.load(Ordering::SeqCst) => break DisconnectReason::Local,
            Ok(None) => break DisconnectReason::Remote,
            Err(_) if shared.closing.load(Ordering::SeqCst) => break DisconnectReason::Local,
            Err(error) => {
                // Every read error is fatal for the connection: make writes fail too.
                let _ = reader.get_ref().shutdown();
                break DisconnectReason::Error(error.to_string());
            }
        }
    };
    shared.close(reason);
}

/// The watchdog thread. It ends the connection when one request has been in the transport's
/// hands for longer than the write limit, which only a hung daemon causes. It sleeps until a
/// sender wakes it, so an idle connection costs nothing (spec §1.5 M-09).
fn watch_writes(shared: &Shared, control: &Stream, tunables: Tunables) {
    // The write that was in progress at an earlier look, and since when it has been seen.
    let mut stalled: Option<(u64, Instant)> = None;
    loop {
        if shared.closing.load(Ordering::SeqCst) {
            return;
        }
        let writing = shared.writing.load(Ordering::SeqCst);
        if writing == 0 {
            stalled = None;
            // A sender stores its request ID before it unparks this thread, so a write that
            // starts now is either seen above or wakes the park at once.
            std::thread::park();
            continue;
        }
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

/// The idempotency key a request goes out with (spec §7.5).
#[derive(Debug, Clone, Copy)]
enum Key {
    /// None: the request changes nothing.
    None,
    /// This key.
    Given(OperationKey),
    /// The next counter of the connection's own stream of sequenced IDs (client protocol 2.1),
    /// assigned in the order the requests go on the wire.
    NextOnConnection,
}

/// The transport side of a client: writer, helper threads, and the request table.
struct Link {
    writer: Mutex<FrameWriter<Stream>>,
    /// A handle that is only used to shut the connection down.
    control: Stream,
    shared: Arc<Shared>,
    tunables: Tunables,
    next_request: AtomicU64,
    /// The next sequenced ID of the connection's own stream, for requests that are not
    /// repeated. Taken and advanced under the writer's lock, so that counters are on the wire in
    /// order, with no gap (the daemon refuses a skipped counter). Replaced by a new stream when
    /// the daemon refuses one of its requests (see [`Link::request`]).
    sequence: Mutex<SequencedId>,
    reader: Option<JoinHandle<()>>,
    watchdog: Option<JoinHandle<()>>,
}

impl Link {
    /// Takes over a connected stream and starts its helper threads.
    fn start(stream: Stream, tunables: Tunables) -> Result<Link, ClientError> {
        let io = |error| ClientError::Ipc(IpcError::Io(error));
        let control = stream.try_clone().map_err(io)?;
        let watch_control = stream.try_clone().map_err(io)?;
        let reader = FrameReader::new(stream.try_clone().map_err(io)?, codec());
        let shared = Arc::new(Shared::default());

        let reader_shared = Arc::clone(&shared);
        let reader = std::thread::Builder::new()
            .name("console-client-reader".to_owned())
            .spawn(move || read_loop(reader, &reader_shared))
            .map_err(io)?;
        let mut link = Link {
            writer: Mutex::new(FrameWriter::new(stream, codec())),
            control,
            shared: Arc::clone(&shared),
            tunables,
            // 0 is reserved for stream messages (spec §7.5).
            next_request: AtomicU64::new(1),
            sequence: Mutex::new(SequencedId { stream: StreamId::new(), counter: 1 }),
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

    /// Sends one request with its idempotency key and waits up to `wait` for its answer.
    ///
    /// The request gets its ID (and, with [`Key::NextOnConnection`], its counter), is entered in
    /// the router's books and is written, all under the writer's lock: requests are on the wire
    /// in the order they were registered, and for one thread that is the order of its calls.
    ///
    /// When the daemon answers a request of the connection's stream with `UNSUPPORTED`, the
    /// stream may be stuck: a refusal for a skipped or repeated counter is not remembered, so
    /// every later counter would skip too, for the 5 minutes the daemon remembers the stream.
    /// The connection then continues on a new stream, which the daemon takes from any counter
    /// (client.md "Operation IDs"). A request the daemon carried out and answered `UNSUPPORTED`
    /// (a paste part out of order, say) leaves the old stream intact; replacing it then costs
    /// only the daemon's memory of one more stream.
    fn request(&self, body: Request, key: Key, wait: Duration) -> Result<Answer, ClientError> {
        let expected = expected_reply(&body);
        let hello = matches!(body, Request::Hello(_));
        let (waiter, answer) = mpsc::sync_channel(1);
        let mut writer = lock(&self.writer);
        let request_id = self.next_request.fetch_add(1, Ordering::Relaxed);
        lock(&self.shared.router).register(request_id, waiter, hello)?;

        let sequenced = *lock(&self.sequence);
        let operation_id = match key {
            Key::None => Vec::new(),
            Key::Given(key) => key.to_wire(),
            Key::NextOnConnection => OperationKey::Sequenced(sequenced).to_wire(),
        };
        let frame = pb::ClientMessage { request_id, operation_id, body: Some(body) };
        self.shared.writing.store(request_id, Ordering::SeqCst);
        if let Some(watchdog) = &self.watchdog {
            watchdog.thread().unpark();
        }
        let written = writer.write(&frame);
        // A counter is used once its frame may have reached the daemon: unless the frame was
        // refused before a byte was written, the next request takes the next counter.
        if matches!(key, Key::NextOnConnection) && !matches!(written, Err(IpcError::Frame(_))) {
            let mut sequence = lock(&self.sequence);
            if sequence.stream == sequenced.stream {
                sequence.counter = sequenced.counter + 1;
            }
        }
        self.shared.writing.store(0, Ordering::SeqCst);
        drop(writer);
        // The daemon closed the connection. What it wrote before is still read and routed: an
        // answer that is on its way (a refusal of the connection, for one) is the result, and
        // otherwise the end of the connection wakes this wait with `Disconnected`.
        let peer_closed = matches!(written, Err(IpcError::Closed));
        if let Err(error) = written
            && !peer_closed
        {
            lock(&self.shared.router).forget(request_id);
            return Err(match error {
                // The message was refused before a byte was written: the connection is intact.
                IpcError::Frame(_) => ClientError::Ipc(error),
                other => {
                    // A torn frame may be on the wire; the connection cannot be used again.
                    let _ = self.control.shutdown();
                    ClientError::Ipc(other)
                }
            });
        }

        match answer.recv_timeout(wait) {
            Ok(Some(Answer::Error(error))) => {
                let error = RemoteError::from(error);
                if matches!(key, Key::NextOnConnection) && error.code == ErrorCode::Unsupported {
                    let mut sequence = lock(&self.sequence);
                    if sequence.stream == sequenced.stream {
                        *sequence = SequencedId { stream: StreamId::new(), counter: 1 };
                    }
                }
                Err(ClientError::Remote(error))
            }
            Ok(Some(answer)) => match (expected, reply_kind(&answer)) {
                (Some(expected), Some(kind)) if kind == expected => Ok(answer),
                // The handshake's answer has no reply kind.
                (None, None) => Ok(answer),
                (expected, _) => Err(ClientError::UnexpectedReply {
                    expected: expected.unwrap_or(ReplyKind::Done),
                }),
            },
            // A body this build does not know.
            Ok(None) => {
                Err(ClientError::UnexpectedReply { expected: expected.unwrap_or(ReplyKind::Done) })
            }
            Err(RecvTimeoutError::Timeout) => {
                lock(&self.shared.router).forget(request_id);
                if peer_closed {
                    // The request never reached the daemon.
                    let _ = self.control.shutdown();
                    return Err(ClientError::Disconnected);
                }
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
        lock(&self.shared.router).unsubscribe(self.id);
    }
}

/// The receiving end of a connection's stream messages; see [`Client::events`].
///
/// It dereferences to [`std::sync::mpsc::Receiver<ClientEvent>`], so `recv`, `recv_timeout`,
/// `try_recv`, and `iter` are called on it directly. Dropping it frees its buffer at once.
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

/// A connection to the daemon that has completed the handshake (spec §7.2).
///
/// `Send + Sync` and cheap to clone: clones share the connection, and any number of threads
/// may send requests at the same time. The connection closes when the last clone is dropped.
/// That never ends anything in the daemon (spec §3.10 invariant, §7.5 "Closing or losing a
/// connection never ends a kernel session").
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
        let answer = match link.request(Request::Hello(hello), Key::None, wait) {
            Err(ClientError::Timeout(_)) => {
                return Err(ClientError::ConnectTimeout(options.connect_timeout));
            }
            other => other?,
        };
        let Answer::HelloAck(ack) = answer else {
            return Err(ClientError::UnexpectedReply { expected: ReplyKind::Done });
        };
        let accepted = check_ack(&ack, CLIENT_SUPPORTED)?;
        if accepted.channel != options.channel {
            return Err(ClientError::WrongChannel {
                expected: options.channel.clone(),
                actual: accepted.channel,
            });
        }
        let daemon = DaemonInfo {
            version: accepted.daemon_version,
            channel: accepted.channel,
            instance: accepted.instance,
            capabilities: accepted.capabilities,
            build: accepted.build,
        };
        tracing::debug!(
            channel = %daemon.channel,
            protocol = %accepted.negotiated,
            "connected to the daemon"
        );
        let negotiated = accepted.negotiated;
        Ok(Client { inner: Arc::new(Inner { link, negotiated, daemon, spawned }) })
    }

    /// The protocol version both sides speak on this connection (spec §7.2).
    #[must_use]
    pub fn negotiated(&self) -> ProtocolVersion {
        self.inner.negotiated
    }

    /// The daemon's version, channel, instance ID, and capabilities, from its `HelloAck`.
    #[must_use]
    pub fn daemon(&self) -> &DaemonInfo {
        &self.inner.daemon
    }

    /// Whether `other` is connected to the same daemon process as this client (the same
    /// daemon instance ID, spec §7.2).
    #[must_use]
    pub fn same_daemon(&self, other: &Client) -> bool {
        self.inner.daemon.instance == other.inner.daemon.instance
    }

    /// The daemon process this connect call started, if it started one (spec §6.8).
    ///
    /// When several clients start the daemon at the same moment, all but one of the started
    /// processes exit at once; the process described here may be one of those. A daemon that
    /// could not be detached is never started: the connect fails with [`ClientError::Spawn`]
    /// instead.
    #[must_use]
    pub fn spawned(&self) -> Option<Spawned> {
        self.inner.spawned
    }

    /// Sends one request and waits for its answer (spec §7.5 "Every request gets exactly one
    /// answer"). An answer of type `error` becomes [`ClientError::Remote`]; an answer of
    /// another kind than the request asks for is [`ClientError::UnexpectedReply`].
    ///
    /// A mutating request is sent with a fresh operation ID; on a connection of client protocol
    /// 2.1 the high-rate ones (`input`, `resize`, `set_pane_state`) take the next sequenced ID
    /// of the connection's own stream instead, so that the daemon remembers one stream rather
    /// than every keystroke. Every connection has a stream of its own, so nothing numbered on it
    /// ever reaches another daemon process; after an `UNSUPPORTED` answer the connection goes on
    /// with a new stream (a refused counter would otherwise block the stream). A caller that
    /// wants to repeat a request after a lost connection uses [`Client::perform`] with an
    /// [`Operation`] instead.
    ///
    /// Never blocks forever: [`ClientError::Timeout`] when the daemon does not answer within
    /// 30 s, and [`ClientError::Disconnected`] when the connection ends first, including when
    /// the daemon does not even take the request for 30 s. A request the negotiated protocol
    /// version does not have is refused without being sent (`UNSUPPORTED`): a daemon of an
    /// earlier minor would end the connection.
    pub fn request(&self, body: Request) -> Result<Answer, ClientError> {
        self.check_version(&body)?;
        let key = if !client::is_mutating(&body) {
            Key::None
        } else if client::uses_sequence(&body) && self.inner.negotiated >= client::V2_1 {
            Key::NextOnConnection
        } else {
            Key::Given(OperationKey::Unique(OperationId::new()))
        };
        self.inner.link.request(body, key, self.inner.link.tunables.request_timeout)
    }

    /// Carries out a mutating request at most once (spec §7.5): sends `operation` with its
    /// operation key. After [`ClientError::Disconnected`] or [`ClientError::Timeout`] the
    /// caller connects again and calls this again with the same `operation`; the daemon then
    /// answers with the outcome of the first attempt, if there was one, instead of carrying
    /// the request out again. A sequenced operation goes to a daemon of client protocol 2.0
    /// with the plain operation ID derived from it ([`SequencedId::as_operation_id`]).
    ///
    /// Refused without sending anything when the operation is older than the daemon remembers
    /// operation IDs ([`ClientError::OperationExpired`]), or when it was sent to another daemon
    /// process before ([`ClientError::AnotherDaemon`]): in both cases a repeat could carry it
    /// out twice.
    ///
    /// A sequenced operation answered `UNSUPPORTED` may have been refused for its counter (a
    /// skipped or stale one), which the daemon does not remember: the stream cannot continue,
    /// so the caller performs its later operations on a new [`crate::OperationStream`]. So does
    /// a caller that finds another daemon process (another instance ID).
    pub fn perform(&self, operation: &Operation) -> Result<Answer, ClientError> {
        self.check_version(operation.body())?;
        operation.claim(self.inner.daemon.instance)?;
        let key = match operation.key() {
            OperationKey::Sequenced(id) if self.inner.negotiated < client::V2_1 => {
                OperationKey::Unique(id.as_operation_id())
            }
            key => key,
        };
        self.inner.link.request(
            operation.body().clone(),
            Key::Given(key),
            self.inner.link.tunables.request_timeout,
        )
    }

    /// Refuses a request that the negotiated protocol version does not have.
    fn check_version(&self, body: &Request) -> Result<(), ClientError> {
        let introduced = client::introduced_in(body);
        if self.inner.negotiated < introduced {
            let why = format!(
                "the daemon speaks client protocol {}; the request needs {introduced}",
                self.inner.negotiated
            );
            return Err(ClientError::Remote(RemoteError::new(ErrorCode::Unsupported, why)));
        }
        Ok(())
    }

    /// What this connection has dropped so far; see [`ClientStats`].
    #[must_use]
    pub fn stats(&self) -> ClientStats {
        lock(&self.inner.link.shared.router).stats
    }

    /// A new receiver for stream messages (`request_id == 0`) and the final
    /// [`ClientEvent::Disconnected`].
    ///
    /// Every receiver gets every stream message that arrives after this call, in order. Call
    /// it *before* subscribing to anything, otherwise the first messages can be missed.
    ///
    /// A receiver buffers up to [`EVENT_QUEUE_CAPACITY`] messages. One that falls further
    /// behind is closed without a `Disconnected` event (its `recv` fails once the buffer is
    /// drained), while the connection and all other receivers carry on. On a connection that
    /// has already ended, the receiver yields `Disconnected` at once.
    #[must_use]
    pub fn events(&self) -> EventReceiver {
        let shared = &self.inner.link.shared;
        let (sender, receiver) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
        let id = lock(&shared.router).subscribe(sender);
        EventReceiver { receiver, _registration: Registration { shared: Arc::clone(shared), id } }
    }

    /// How many event receivers the connection currently delivers to.
    #[cfg(test)]
    pub(crate) fn receiver_count(&self) -> usize {
        lock(&self.inner.link.shared.router).subscribers.len()
    }

    /// The daemon's version, channel, instance ID, uptime, connected clients, and live kernel
    /// sessions (spec §6.1 `console daemon status`).
    pub fn daemon_status(&self) -> Result<pb::DaemonStatusReply, ClientError> {
        match self.request(Request::DaemonStatus(pb::DaemonStatus {}))? {
            Answer::DaemonStatus(status) => Ok(status),
            _ => Err(ClientError::UnexpectedReply { expected: ReplyKind::DaemonStatus }),
        }
    }

    /// Asks the daemon to stop (spec §6.1 `console daemon stop`). While kernel sessions are
    /// live the daemon refuses with `BUSY` unless `force` is set; with `force` the answer lists
    /// the kernel sessions that end with it (spec §3.10: never without an explicit choice).
    /// On success the connection ends shortly afterwards.
    pub fn stop_daemon(&self, force: bool) -> Result<pb::DaemonStopping, ClientError> {
        let request = pb::StopDaemon { force, hand_over: false };
        match self.request(Request::StopDaemon(request))? {
            Answer::DaemonStopping(stopping) => Ok(stopping),
            _ => Err(ClientError::UnexpectedReply { expected: ReplyKind::DaemonStopping }),
        }
    }

    /// Asks the daemon to hand its kernel sessions over and exit (client protocol 2.3; spec §6.8
    /// *Keep it running*): it ends no kernel, makes what it acknowledged durable, and exits; its
    /// session hosts keep their kernels and wait for the next daemon, which the caller starts
    /// (the newer build) and which reconnects to them. Never `BUSY` for live kernels.
    /// `UNSUPPORTED` without sending on a connection of 2.2 or earlier (a daemon of 2.2 would read
    /// it as a plain stop).
    pub fn hand_over_daemon(&self) -> Result<pb::DaemonStopping, ClientError> {
        let request = client::stop_daemon_request(false, true).map_err(ClientError::Malformed)?;
        match self.request(Request::StopDaemon(request))? {
            Answer::DaemonStopping(stopping) => Ok(stopping),
            _ => Err(ClientError::UnexpectedReply { expected: ReplyKind::DaemonStopping }),
        }
    }
}

#[cfg(test)]
mod router_tests {
    //! The refusal rule of [`Router::dispatch`], for both orders of arrival.

    use console_protocol::common::{ErrorCode, RemoteError, pb as common_pb};

    use super::*;

    fn refusal() -> pb::ServerMessage {
        let error = RemoteError::new(ErrorCode::QuotaExceeded, "full");
        pb::ServerMessage { request_id: 0, body: Some(Answer::Error(error.into())) }
    }

    fn is_refusal(answer: Result<Option<Answer>, mpsc::TryRecvError>) -> bool {
        matches!(answer, Ok(Some(Answer::Error(_))))
    }

    #[test]
    fn a_refusal_that_arrives_after_the_hello_answers_it() {
        let mut router = Router::default();
        let (waiter, answer) = mpsc::sync_channel(1);
        router.register(1, waiter, true).unwrap();
        router.dispatch(refusal());
        assert!(is_refusal(answer.try_recv()));
        assert!(router.handshake_done);
        assert_eq!(router.stats, ClientStats::default());
    }

    #[test]
    fn a_refusal_that_arrives_before_the_hello_answers_it_even_after_the_close() {
        let mut router = Router::default();
        router.dispatch(refusal());
        router.dispatch(refusal());
        router.close(DisconnectReason::Remote);
        let (waiter, answer) = mpsc::sync_channel(1);
        router.register(1, waiter, true).unwrap();
        assert!(is_refusal(answer.try_recv()));
        // Any other request on the closed connection is refused as before.
        let (waiter, _answer) = mpsc::sync_channel(1);
        assert!(matches!(router.register(2, waiter, false), Err(ClientError::Disconnected)));
    }

    #[test]
    fn after_the_handshake_an_error_without_a_request_is_a_stream_message() {
        let mut router = Router::default();
        let (waiter, _answer) = mpsc::sync_channel(1);
        router.register(1, waiter, true).unwrap();
        let ack = Answer::HelloAck(common_pb::HelloAck::default());
        router.dispatch(pb::ServerMessage { request_id: 1, body: Some(ack) });
        let (sender, events) = mpsc::sync_channel(4);
        router.subscribe(sender);
        router.dispatch(refusal());
        let event = events.try_recv();
        assert!(
            matches!(&event, Ok(ClientEvent::Stream(body)) if matches!(**body, Answer::Error(_))),
            "{event:?}"
        );
        assert!(router.refusal.is_none());
    }
}
