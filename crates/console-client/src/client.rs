//! One connection to the daemon: handshake, request/reply correlation, and stream events
//! (spec §6.5; ADR-010 "Request/reply").
//!
//! A connection has one reader thread. It blocks in the transport, hands every reply to the
//! thread that waits for it (matched by `request_id`), and copies every stream frame
//! (`request_id == 0`) to the event receivers. Requests are written by the calling thread
//! under a short lock, so any number of threads can share one [`Client`].

use std::collections::HashMap;
use std::fmt;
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

/// How long [`Client::request`] waits for a reply: 30 s *(tunable)*. The daemon answers every
/// request at once; a longer silence means it hangs.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Shortest wait for the daemon's `HelloAck`, even when the connect timeout is almost used up
/// by starting the daemon.
const MIN_HANDSHAKE_WAIT: Duration = Duration::from_millis(250);

/// Events buffered per receiver returned by [`Client::events`] *(tunable)*. A receiver that
/// falls this far behind is closed; see [`Client::events`].
pub const EVENT_QUEUE_CAPACITY: usize = 4096;

/// Capabilities this client announces in its `Hello`.
const CAPABILITIES: &[&str] = &[capability::TOY];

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
    /// The transport or the framing failed; the text says how.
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
    /// The receivers handed out by [`Client::events`].
    subscribers: Vec<SyncSender<ClientEvent>>,
    /// Set once, when the connection has ended.
    closed: Option<DisconnectReason>,
}

/// What the reader thread and the requesting threads share.
#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    /// Set before this side shuts the connection down, so the reader can tell why it ended.
    closing: AtomicBool,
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
        state.subscribers.retain(|subscriber| {
            let delivered = subscriber.try_send(ClientEvent::Stream(body.clone())).is_ok();
            if !delivered {
                tracing::debug!("closing an event receiver that was dropped or fell behind");
            }
            delivered
        });
    }

    /// Ends the connection for everybody who waits on it.
    fn close(&self, reason: DisconnectReason) {
        let mut state = lock(&self.state);
        // Dropping the waiters wakes every pending request with `Disconnected`.
        state.pending.clear();
        for subscriber in state.subscribers.drain(..) {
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

/// The transport side of a client: writer, reader thread, and the request table.
struct Link {
    writer: Mutex<FrameWriter<Stream>>,
    /// A handle that is only used to shut the connection down.
    control: Stream,
    shared: Arc<Shared>,
    next_request: AtomicU64,
    reader: Option<JoinHandle<()>>,
}

impl Link {
    /// Takes over a connected stream and starts its reader thread.
    fn start(stream: Stream) -> Result<Link, ClientError> {
        let io = |error| ClientError::Ipc(IpcError::Io(error));
        let control = stream.try_clone().map_err(io)?;
        let reader = FrameReader::new(stream.try_clone().map_err(io)?, FrameCodec::new());
        let shared = Arc::new(Shared::default());
        let thread_shared = Arc::clone(&shared);
        let reader = std::thread::Builder::new()
            .name("console-client-reader".to_owned())
            .spawn(move || read_loop(reader, &thread_shared))
            .map_err(io)?;
        Ok(Link {
            writer: Mutex::new(FrameWriter::new(stream, FrameCodec::new())),
            control,
            shared,
            // 0 is reserved for stream events (ADR-010).
            next_request: AtomicU64::new(1),
            reader: Some(reader),
        })
    }

    fn forget(&self, request_id: u64) {
        lock(&self.shared.state).pending.remove(&request_id);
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
        let written = lock(&self.writer).write(&frame);
        if let Err(error) = written {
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
        // The shutdown wakes the reader; it then drops its handle to the connection. Waiting
        // for that means the connection is fully closed when the last `Client` is gone
        // (on Windows the daemon sees the end only when every handle is closed).
        if self.control.shutdown().is_ok()
            && let Some(reader) = self.reader.take()
        {
            let _ = reader.join();
        }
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
        let link = Link::start(stream)?;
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
    /// Fails with [`ClientError::Timeout`] when the daemon does not answer within 30 s, and
    /// with [`ClientError::Disconnected`] when the connection ends first.
    pub fn request(&self, body: Request) -> Result<Reply, ClientError> {
        self.inner.link.request(body, REQUEST_TIMEOUT)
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
    /// `Disconnected` at once.
    #[must_use]
    pub fn events(&self) -> mpsc::Receiver<ClientEvent> {
        let (sender, receiver) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
        let mut state = lock(&self.inner.link.shared.state);
        match &state.closed {
            Some(reason) => drop(sender.try_send(ClientEvent::Disconnected(reason.clone()))),
            None => state.subscribers.push(sender),
        }
        receiver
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
    /// milliseconds; with 0 it only advances on [`Client::toy_bump`]. The resource belongs to
    /// the daemon and outlives this connection.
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
