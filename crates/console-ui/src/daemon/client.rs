//! The real [`Connector`]: the daemon reached through `console-client` (spec §6.5, §6.7).
//!
//! `console-client` is blocking: `Client::connect` returns when the handshake is done (after
//! starting the daemon, if it had to), a request returns with its reply, and events are read
//! from a standard channel. This module turns each of those into a future without blocking
//! the thread that polls it and without polling:
//!
//! * a **connect** and every **request** run on a short-lived helper thread
//!   ([`run_blocking`]); the future completes when the thread hands its result over. A window
//!   makes a few requests per connection, so a thread per call costs nothing that matters.
//! * the **events** of a connection are read by three threads per connection, each blocking
//!   in one receiver of the client and forwarding into one bounded queue: the toy events
//!   ([`pump`]), the ordered stream ([`stream_pump`]) and the input replies ([`input_pump`]).
//!   The ordered stream has one reader, so its items keep the order of the wire.
//! * **stream requests and input** (`StreamRequests`, `Client::send_input`) do not wait for
//!   an answer: they return when the request is written, which the transport does at once
//!   unless the daemon has stopped reading (then the connection ends within the client's
//!   write limit). They are called on the worker's task.
//!
//! When the worker drops a connection, its `Client` is dropped: the connection closes, the
//! client's receivers end, and the pump threads end. Nothing here ever stops the daemon or ends
//! one of its sessions or resources (spec §4.5).
//!
//! Starting the daemon is rationed ([`AutostartBudget`]) and never done for a window that is
//! gone; see [`ClientConnector`].

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Instant;

use console_client::{
    Autostart, Client, ClientError, ClientEvent, ClientOptions, DisconnectReason, InputReplies,
    NewSession, OperationId, OrderedStream, SessionInfo, SpawnMethod, StreamEnd, StreamRequests,
    default_daemon_program,
};
use console_domain::{DocumentId, LaunchSpec, ResourceId};
use console_protocol::version::CLIENT_SUPPORTED;
use console_protocol::{Channel, HandshakeError, ProtocolVersion, pb};
use console_render::document::Request;
use pb::server_frame::Body as Reply;

use super::autostart::{AutostartBudget, START_WAIT};
use super::link::{
    ConnectError, Connected, Connector, DaemonIdentity, Link, LinkError, LinkEvent, LinkEvents,
    LinkFuture,
};
use super::toy::{ToyEvent, ToyState};

/// Events of one connection that may wait for the worker. When the queue is full the pump
/// threads wait, the client's own buffers (4,096 items each) fill, and the client ends the
/// receiver: the worker then reconnects and resumes by sequence number or snapshot (spec §6.5
/// "Reliability") instead of holding an unbounded backlog.
const EVENT_QUEUE: usize = 256;

/// The shell a [`ClientConnector`] made with [`ClientConnector::new`] starts sessions with;
/// see [`set_default_shell`].
static DEFAULT_SHELL: Mutex<Option<LaunchSpec>> = Mutex::new(None);

/// Sets the shell every [`ClientConnector`] made afterwards with [`ClientConnector::new`]
/// starts its terminal session with: the user's default profile's shell, with an absolute
/// path (spec §4.1, §10.5). `apps/console` calls it before `console_ui::run`, from the
/// profile detection of `console-platform`, which this crate does not depend on.
///
/// Interim: `AppOptions` has no field for it yet (contract change request of WP M1-26).
pub fn set_default_shell(shell: Option<LaunchSpec>) {
    *DEFAULT_SHELL.lock().unwrap_or_else(PoisonError::into_inner) = shell;
}

/// The shell set with [`set_default_shell`], if any.
#[must_use]
pub fn default_shell() -> Option<LaunchSpec> {
    DEFAULT_SHELL.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Whether a [`ClientConnector`] may start the daemon (spec §6.7 "Start and discovery").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonStart {
    /// Only connect to a daemon that is already running.
    Never,
    /// Start the daemon that is installed next to this executable when none serves the
    /// channel. The executable must begin `main` with the broker hook of `console-client`'s
    /// `Autostart::IfAbsent`; `apps/console` does.
    IfAbsent {
        /// Passed to the daemon as `--data-dir`. `None`: the per-user locations of the
        /// channel (spec §10.1). Tests always set it.
        data_dir: Option<PathBuf>,
    },
}

/// Connects to the daemon of one release channel over the local IPC endpoint.
///
/// # Starting the daemon
///
/// With [`DaemonStart::IfAbsent`] an attempt first connects to a daemon that is there; only
/// when none serves the channel does it start one, and only as often as the
/// [`AutostartBudget`] allows: a daemon that cannot run is not started for ever. When the
/// budget says no, the attempt fails with a text that says so and when the next start is due;
/// connecting goes on at every step of the backoff schedule.
///
/// Dropping the future of [`Connector::connect`] (the window closed) abandons the attempt:
/// the helper thread checks a flag before the step that starts the daemon and does not start
/// one for a window that is gone. A start that is already under way is not undone, and a
/// daemon that was started stays (spec §4.5, §6.7).
#[derive(Debug)]
pub struct ClientConnector {
    channel: Channel,
    start: DaemonStart,
    budget: AutostartBudget,
    /// The process ID of a daemon this connector started and could not detach from the
    /// launcher's job. Remembered so that the warning survives a reconnect to that daemon.
    inside_job_pid: Option<u32>,
    /// The shell of the window's terminal session; see [`Connector::shell`].
    shell: Option<LaunchSpec>,
}

impl ClientConnector {
    /// A connector for the daemon of `channel`. Its window starts a terminal session with the
    /// shell set by [`set_default_shell`], if one was set.
    #[must_use]
    pub fn new(channel: Channel, start: DaemonStart) -> Self {
        Self {
            channel,
            start,
            budget: AutostartBudget::default(),
            inside_job_pid: None,
            shell: default_shell(),
        }
    }

    /// The same connector with `shell` as the program of its window's terminal session
    /// (`None`: no session, the toy resource only).
    #[must_use]
    pub fn with_shell(mut self, shell: Option<LaunchSpec>) -> Self {
        self.shell = shell;
        self
    }

    /// Whether this connector may start the daemon; see [`DaemonStart`].
    #[must_use]
    pub fn start(&self) -> &DaemonStart {
        &self.start
    }

    /// The options for connecting to a daemon that is already running.
    fn options(&self) -> ClientOptions {
        let mut options = ClientOptions::new(self.channel.clone(), pb::ClientKind::Gui);
        options.client_version = env!("CARGO_PKG_VERSION").to_owned();
        options
    }

    /// The options for the step that starts the daemon. One such connect call makes one
    /// start: it gives up before `console-client` would make a second one ([`START_WAIT`]).
    fn start_options(&self, data_dir: Option<&PathBuf>) -> Result<ClientOptions, ConnectError> {
        let daemon_program = default_daemon_program().map_err(|error| {
            ConnectError::Failed(format!("cannot locate the daemon program: {error}"))
        })?;
        let mut options = self.options();
        options.connect_timeout = START_WAIT;
        options.autostart = Autostart::IfAbsent {
            daemon_program,
            data_dir: data_dir.cloned(),
            daemon_args: Vec::new(),
        };
        Ok(options)
    }
}

impl Connector for ClientConnector {
    fn shell(&self) -> Option<LaunchSpec> {
        self.shell.clone()
    }

    fn connect(&mut self) -> LinkFuture<'_, Result<Connected, ConnectError>> {
        Box::pin(async move {
            let now = Instant::now();
            let existing = self.options();
            // The options for starting the daemon if this attempt may start it; otherwise why
            // it may not (never, for a connector that only connects).
            let (start, refused) = match &self.start {
                DaemonStart::Never => (None, None),
                DaemonStart::IfAbsent { data_dir } => match self.budget.allow(now) {
                    Ok(()) => (Some(self.start_options(data_dir.as_ref())?), None),
                    Err(why) => (None, Some(why)),
                },
            };

            // Set when this future is dropped, which is how the worker abandons an attempt.
            let abandoned = Arc::new(AtomicBool::new(false));
            let _abandon = SetOnDrop(Arc::clone(&abandoned));
            let opened = run_blocking("console-ui-connect", move || {
                ClientLink::open(&existing, start.as_ref(), &abandoned)
            })
            .await
            .map_err(ConnectError::Failed)?;

            if opened.start_attempted {
                let error = opened.result.as_ref().err().map(ToString::to_string);
                self.budget.started(now, error);
            }
            match opened.result {
                Ok((mut link, events, started_inside_job)) => {
                    self.budget.connected();
                    if started_inside_job {
                        self.inside_job_pid = Some(link.daemon.pid);
                    }
                    link.daemon.dies_with_launcher = self.inside_job_pid == Some(link.daemon.pid);
                    Ok(Connected { link: Box::new(link), events: Box::new(events) })
                }
                Err(OpenError::Client(ClientError::NotRunning)) if refused.is_some() => {
                    let why = refused.unwrap_or_default();
                    Err(ConnectError::Failed(format!("{}; {why}", ClientError::NotRunning)))
                }
                Err(OpenError::Client(error)) => Err(connect_error(error)),
                Err(OpenError::Other(error)) => Err(ConnectError::Failed(error)),
            }
        })
    }
}

/// Sets its flag when it is dropped.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Why [`ClientLink::open`] produced no link.
#[derive(Debug)]
enum OpenError {
    /// The client library said why.
    Client(ClientError),
    /// Something else failed, or the attempt was abandoned.
    Other(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Client(error) => error.fmt(f),
            Self::Other(error) => f.write_str(error),
        }
    }
}

/// What one run of [`ClientLink::open`] did.
struct Opened {
    /// The two halves of the connection, and whether this call started the serving daemon
    /// inside the launcher's job.
    result: Result<(ClientLink, ClientEvents, bool), OpenError>,
    /// Whether the step that starts the daemon ran. It counts against the budget whether or
    /// not it led to a connection.
    start_attempted: bool,
}

/// The two steps of a connection attempt: connect to a daemon that is there, and only if
/// none is, start one. Returns the result and whether the starting step ran.
///
/// `start` is `None` when this attempt may not start the daemon. `abandoned` is looked at
/// immediately before the starting step: an attempt nobody waits for any more (its window was
/// closed) starts nothing.
fn connect_in_steps<C>(
    abandoned: &AtomicBool,
    existing: impl FnOnce() -> Result<C, ClientError>,
    start: Option<impl FnOnce() -> Result<C, ClientError>>,
) -> (Result<C, ClientError>, bool) {
    match (existing(), start) {
        (Err(ClientError::NotRunning), Some(start)) => {
            if abandoned.load(Ordering::SeqCst) {
                return (Err(ClientError::NotRunning), false);
            }
            (start(), true)
        }
        (result, _) => (result, false),
    }
}

/// The request half of one connection made by [`ClientConnector`].
struct ClientLink {
    client: Client,
    daemon: DaemonIdentity,
    /// The sending half of the connection's ordered stream, opened before anything else.
    stream: StreamRequests,
}

/// The event half of one connection made by [`ClientConnector`].
struct ClientEvents {
    events: async_channel::Receiver<LinkEvent>,
}

impl ClientLink {
    /// Connects (starting the daemon with the `start` options if none is running and `start`
    /// is given), completes the handshake and starts the event pump. Blocking: runs on a
    /// helper thread.
    fn open(
        existing: &ClientOptions,
        start: Option<&ClientOptions>,
        abandoned: &AtomicBool,
    ) -> Opened {
        let (connected, start_attempted) = connect_in_steps(
            abandoned,
            || Client::connect(existing),
            start.map(|start| move || Client::connect(start)),
        );
        let result = match connected {
            // Nobody waits for this connection: close it instead of starting its threads.
            Ok(_) if abandoned.load(Ordering::SeqCst) => {
                Err(OpenError::Other("the connection attempt was abandoned".to_owned()))
            }
            Ok(client) => Self::attach(client),
            Err(error) => Err(OpenError::Client(error)),
        };
        Opened { result, start_attempted }
    }

    /// Wraps a connected client, opens its ordered stream and starts the event pumps. The
    /// last value says whether the connect call started the serving daemon inside the
    /// launcher's job.
    fn attach(client: Client) -> Result<(Self, ClientEvents, bool), OpenError> {
        let info = client.daemon();
        // Several clients may start the daemon at once; all but one of the started processes
        // exit. The warning is about the process that serves.
        let started_inside_job = client.spawned().is_some_and(|spawned| {
            spawned.method == SpawnMethod::InsideJob && spawned.pid == info.pid
        });
        let daemon = DaemonIdentity {
            version: info.version.clone(),
            pid: info.pid,
            dies_with_launcher: false,
            instance: info.instance_id,
        };

        // The receivers exist before any subscription, so nothing can be missed.
        let source = client.events();
        let (stream, ordered) = client.open_stream();
        let replies = client.input_replies();
        let (sender, events) = async_channel::bounded(EVENT_QUEUE);
        let spawn = |name: &str, work: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new().name(name.to_owned()).spawn(work).map(drop).map_err(
                |error| OpenError::Other(format!("cannot start the thread {name}: {error}")),
            )
        };
        let toy_sink = sender.clone();
        spawn("console-ui-events", Box::new(move || pump(&source, &toy_sink)))?;
        let stream_sink = sender.clone();
        spawn("console-ui-stream", Box::new(move || stream_pump(&ordered, &stream_sink)))?;
        spawn("console-ui-input", Box::new(move || input_pump(&replies, &sender)))?;
        Ok((Self { client, daemon, stream }, ClientEvents { events }, started_inside_job))
    }

    /// Runs one request of the client on a helper thread; `error` sorts its failure.
    fn request<T, F>(
        &self,
        error: fn(ClientError) -> LinkError,
        work: F,
    ) -> impl Future<Output = Result<T, LinkError>> + Send + use<T, F>
    where
        T: Send + 'static,
        F: FnOnce(&Client) -> Result<T, ClientError> + Send + 'static,
    {
        let client = self.client.clone();
        let reply = run_blocking("console-ui-request", move || work(&client).map_err(error));
        async move { reply.await.map_err(LinkError::Failed)? }
    }
}

impl Link for ClientLink {
    fn daemon(&self) -> DaemonIdentity {
        self.daemon.clone()
    }

    fn toy_list(&self) -> LinkFuture<'_, Result<Vec<ToyState>, LinkError>> {
        let listed = self.request(link_error, |client| client.toy_list());
        Box::pin(async move { listed.await?.iter().map(listed_toy).collect::<Result<Vec<_>, _>>() })
    }

    fn toy_create(&self, tick_interval_ms: u32) -> LinkFuture<'_, Result<ResourceId, LinkError>> {
        Box::pin(self.request(link_error, move |client| client.toy_create(tick_interval_ms)))
    }

    fn toy_subscribe(
        &self,
        resource: ResourceId,
        last_seq: u64,
    ) -> LinkFuture<'_, Result<ToyEvent, LinkError>> {
        let answer =
            self.request(link_error, move |client| client.toy_subscribe(resource, last_seq));
        Box::pin(async move { Ok(subscription_answer(&answer.await?)) })
    }

    fn session_create(
        &self,
        key: OperationId,
        request: NewSession,
    ) -> LinkFuture<'static, Result<SessionInfo, LinkError>> {
        Box::pin(self.request(session_error, move |client| client.session_create(key, &request)))
    }

    fn session_resize(
        &self,
        session: ResourceId,
        cols: u16,
        rows: u16,
    ) -> LinkFuture<'static, Result<(), LinkError>> {
        let resized = self.request(session_error, move |client| {
            client.session_resize(session, cols, rows).map(drop)
        });
        Box::pin(resized)
    }

    fn session_subscribe(&self) -> Result<(), LinkError> {
        self.stream.session_subscribe().map_err(session_error)
    }

    fn document(&self, request: &Request) -> Result<(), LinkError> {
        let sent = match request {
            Request::Subscribe(request) => self.stream.document_subscribe(request.clone()),
            Request::SetWindow(request) => self.stream.document_set_window(request.clone()),
            Request::FetchRows(request) => self.stream.block_rows(request.clone()),
        };
        sent.map_err(session_error)
    }

    fn document_unsubscribe(&self, document: DocumentId) -> Result<(), LinkError> {
        self.stream.document_unsubscribe(document).map_err(session_error)
    }

    fn send_input(
        &self,
        key: OperationId,
        session: ResourceId,
        bytes: &[u8],
    ) -> Result<(), LinkError> {
        self.client.send_input(key, session, bytes).map_err(|error| match error {
            ClientError::InputBacklog { .. } => LinkError::Backlog,
            other => session_error(other),
        })
    }
}

impl LinkEvents for ClientEvents {
    fn next_event(&mut self) -> LinkFuture<'_, LinkEvent> {
        Box::pin(async move {
            match self.events.recv().await {
                Ok(event) => event,
                // The pumps send `Closed` before they end; this is the pumps themselves gone.
                Err(_) => LinkEvent::Closed("the event threads ended".to_owned()),
            }
        })
    }
}

/// Reads the connection's ordered stream until it ends and forwards every item, in order.
/// Blocks in the receiver: no polling. The end of the stream (it lagged, or the connection
/// ended) is forwarded as [`LinkEvent::Closed`]: the worker connects again and resubscribes
/// (spec §6.5 "Reliability").
fn stream_pump(source: &OrderedStream, sink: &async_channel::Sender<LinkEvent>) {
    loop {
        let (event, last) = match source.recv() {
            Ok(item) => (LinkEvent::Stream(item), false),
            Err(end) => (LinkEvent::Closed(stream_end_text(&end)), true),
        };
        // Waits while the worker's queue is full; fails once the worker is gone.
        if sink.send_blocking(event).is_err() || last {
            return;
        }
    }
}

/// Why an ordered stream ended, as the status line says it.
fn stream_end_text(end: &StreamEnd) -> String {
    match end {
        StreamEnd::Lagged => "the session stream fell behind and was closed".to_owned(),
        StreamEnd::Replaced => "the session stream was replaced".to_owned(),
        StreamEnd::Disconnected(DisconnectReason::Remote) => {
            "the daemon closed the connection".to_owned()
        }
        StreamEnd::Disconnected(DisconnectReason::Local) => "the connection was closed".to_owned(),
        StreamEnd::Disconnected(DisconnectReason::Error(error)) => error.clone(),
    }
}

/// Reads the replies to the inputs of one connection and forwards them. Ends with the
/// connection; the other pumps say why it ended.
fn input_pump(source: &InputReplies, sink: &async_channel::Sender<LinkEvent>) {
    while let Ok(reply) = source.recv() {
        if sink.send_blocking(LinkEvent::Input(reply)).is_err() {
            return;
        }
    }
}

/// The daemon's answer to a subscription, as the reducer takes it.
fn subscription_answer(answer: &pb::ToySubscribeResponse) -> ToyEvent {
    if answer.snapshot {
        ToyEvent::Snapshot { resume_seq: answer.resume_seq, value: answer.snapshot_value }
    } else {
        ToyEvent::Replay { resume_seq: answer.resume_seq }
    }
}

/// One entry of the daemon's list of toy resources.
fn listed_toy(info: &pb::ToyInfo) -> Result<ToyState, LinkError> {
    let resource = ResourceId::from_bytes(&info.resource_id)
        .map_err(|_| LinkError::Failed("the daemon listed a malformed resource ID".to_owned()))?;
    Ok(ToyState { resource, value: info.value, seq: info.last_seq })
}

/// Reads the events of one connection until it ends and forwards what the worker needs.
/// Blocks in the receiver: no polling (spec §2.4 M-07). Ends when the connection ends or the
/// worker has dropped its link.
fn pump(source: &mpsc::Receiver<ClientEvent>, sink: &async_channel::Sender<LinkEvent>) {
    loop {
        let event = match source.recv() {
            Ok(ClientEvent::Stream(body)) => match *body {
                Reply::ToyEvent(event) => match ResourceId::from_bytes(&event.resource_id) {
                    Ok(resource) => LinkEvent::Toy { resource, seq: event.seq, value: event.value },
                    Err(_) => {
                        // Not applied; if it belonged to the followed resource, the next event
                        // shows up as a gap and the worker resumes.
                        tracing::debug!("ignoring a toy event with a malformed resource ID");
                        continue;
                    }
                },
                // Streams this window does not use yet.
                _ => continue,
            },
            Ok(ClientEvent::Disconnected(reason)) => LinkEvent::Closed(match reason {
                DisconnectReason::Remote => "the daemon closed the connection".to_owned(),
                DisconnectReason::Local => "the connection was closed".to_owned(),
                DisconnectReason::Error(error) => error,
            }),
            // The client closed this receiver because it fell too far behind.
            Err(mpsc::RecvError) => {
                LinkEvent::Closed("the event stream fell behind and was closed".to_owned())
            }
        };
        let last = matches!(event, LinkEvent::Closed(_));
        // Waits while the worker's queue is full; fails once the worker is gone.
        if sink.send_blocking(event).is_err() || last {
            return;
        }
    }
}

/// Runs blocking `work` on a new thread named `name` and completes with its result. The
/// calling thread never waits. If the future is dropped first, the thread finishes its call
/// and its result is dropped with it (a connection that is no longer wanted is closed).
///
/// # Errors
///
/// A text when the thread could not be started or ended without a result (it panicked).
fn run_blocking<T, F>(
    name: &'static str,
    work: F,
) -> impl Future<Output = Result<T, String>> + Send + use<T, F>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (sender, receiver) = async_channel::bounded(1);
    let started = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
        // Fails only when nobody waits for the result any more.
        let _ = sender.try_send(work());
    });
    async move {
        if let Err(error) = started {
            return Err(format!("cannot start a helper thread: {error}"));
        }
        receiver.recv().await.map_err(|_| format!("the {name} thread ended without a result"))
    }
}

/// Why a connection attempt failed, as the worker sorts it: worth retrying soon, or not.
fn connect_error(error: ClientError) -> ConnectError {
    match &error {
        // The daemon refused the handshake: it speaks none of the offered majors.
        ClientError::Remote(remote) if remote.code == pb::ErrorCode::IncompatibleVersion => {
            let daemon_majors = daemon_majors_in(&remote.message);
            ConnectError::Incompatible {
                detail: incompatible_detail(
                    CLIENT_SUPPORTED,
                    daemon_majors.as_deref(),
                    &remote.message,
                ),
            }
        }
        // The daemon acknowledged a major this window does not speak.
        ClientError::Handshake(HandshakeError::UnofferedVersion { acknowledged })
            if !CLIENT_SUPPORTED.iter().any(|ours| ours.major == acknowledged.major) =>
        {
            ConnectError::Incompatible {
                detail: incompatible_detail(
                    CLIENT_SUPPORTED,
                    Some(&[acknowledged.major]),
                    &error.to_string(),
                ),
            }
        }
        ClientError::Handshake(HandshakeError::Incompatible(negotiation)) => {
            ConnectError::Incompatible {
                detail: incompatible_detail(
                    CLIENT_SUPPORTED,
                    Some(&negotiation.theirs),
                    &error.to_string(),
                ),
            }
        }
        _ => ConnectError::Failed(error.to_string()),
    }
}

/// Why a request failed.
fn link_error(error: ClientError) -> LinkError {
    match &error {
        ClientError::Remote(remote) if remote.code == pb::ErrorCode::NotFound => {
            LinkError::NotFound
        }
        _ => LinkError::Failed(error.to_string()),
    }
}

/// Why a session or stream request failed: a typed refusal of the daemon (the connection is
/// fine, and the same request would be refused again) or anything else (the connection is
/// of no further use; the worker connects again and repeats keyed requests with their keys).
fn session_error(error: ClientError) -> LinkError {
    match &error {
        ClientError::Remote(_) | ClientError::InvalidArgument(_) => {
            LinkError::Refused(error.to_string())
        }
        _ => LinkError::Failed(error.to_string()),
    }
}

/// The protocol majors the daemon speaks, read from the message of its
/// `INCOMPATIBLE_VERSION` error.
///
/// The wire has no field for them (contract change request in the M0-10 report), so this reads
/// the text `console_protocol::NegotiationError` produces on the daemon's side, where "ours"
/// is the daemon: `no protocol major in common (ours: [1], theirs: [2])`. A test pins that
/// format. When the text does not parse, the answer is `None` and the window says that it
/// does not know which side is older, rather than guessing.
fn daemon_majors_in(message: &str) -> Option<Vec<u32>> {
    let list = message.split_once("ours: [")?.1.split_once(']')?.0;
    let majors: Vec<u32> =
        list.split(',').map(|major| major.trim().parse()).collect::<Result<_, _>>().ok()?;
    (!majors.is_empty() && majors.len() <= 64).then_some(majors)
}

/// Explains an incompatible daemon to the user: which side is older, and the protocol majors
/// involved (spec §6.7 "Version skew"). `message` is what the daemon or the handshake said;
/// it is quoted only when the majors are not known.
fn incompatible_detail(
    ours: &[ProtocolVersion],
    daemon_majors: Option<&[u32]>,
    message: &str,
) -> String {
    let list = |majors: &[u32]| {
        let mut majors = majors.to_vec();
        majors.sort_unstable();
        majors.dedup();
        majors.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")
    };
    let our_majors: Vec<u32> = ours.iter().map(|version| version.major).collect();
    let window = list(&our_majors);
    let (Some(theirs), Some(our_min), Some(our_max)) =
        (daemon_majors, our_majors.iter().min(), our_majors.iter().max())
    else {
        return format!(
            "This window and the daemon share no protocol version; which side is older is not \
             known. This window speaks protocol major {window}. Details: {message}"
        );
    };
    let daemon = list(theirs);
    if theirs.iter().all(|major| major < our_min) {
        format!(
            "The running daemon is older than this window: it speaks protocol major {daemon}, \
             this window speaks {window}."
        )
    } else if theirs.iter().all(|major| major > our_max) {
        format!(
            "This window is older than the running daemon: it speaks protocol major {window}, \
             the daemon speaks {daemon}."
        )
    } else {
        format!(
            "This window and the running daemon share no protocol major: this window speaks \
             {window}, the daemon speaks {daemon}."
        )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::pin::pin;
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Duration;

    use console_protocol::{NegotiationError, RemoteError};

    use super::*;
    use crate::daemon::autostart::MAX_STARTS;

    /// Runs a future to completion on this thread, parking it between polls.
    fn block_on<F: Future>(future: F) -> F::Output {
        struct Unpark(std::thread::Thread);
        impl Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    fn resource(n: u8) -> ResourceId {
        let mut bytes = [0u8; 16];
        bytes[6] = 0x70; // UUID version 7
        bytes[8] = 0x80; // RFC 4122 variant
        bytes[15] = n;
        ResourceId::from_bytes(&bytes).expect("a well-formed UUIDv7")
    }

    fn toy_event(resource_id: Vec<u8>, seq: u64, value: u64) -> ClientEvent {
        ClientEvent::Stream(Box::new(Reply::ToyEvent(pb::ToyEvent { resource_id, seq, value })))
    }

    // --- blocking work never blocks the caller (required test 7) -------------------------------

    #[test]
    fn blocking_work_runs_on_another_thread_and_the_caller_does_not_wait() {
        let (release, released) = mpsc::channel::<()>();
        let caller = std::thread::current().id();
        let work = run_blocking("console-ui-test", move || {
            // Blocks until the test lets go, as a connect to a starting daemon would.
            released.recv().expect("the test releases the work");
            std::thread::current().id()
        });
        // The call returned although the work has not finished, and polling does not wait.
        let mut work = pin!(work);
        let mut context = Context::from_waker(Waker::noop());
        assert!(work.as_mut().poll(&mut context).is_pending());
        assert!(work.as_mut().poll(&mut context).is_pending());

        release.send(()).expect("the worker thread waits");
        let ran_on = block_on(work).expect("the work finishes");
        assert_ne!(ran_on, caller);
    }

    #[test]
    fn abandoned_work_finishes_and_its_result_is_dropped() {
        struct Dropped(mpsc::Sender<&'static str>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let _ = self.0.send("dropped");
            }
        }
        let (release, released) = mpsc::channel::<()>();
        let (report, reports) = mpsc::channel();
        let work = run_blocking("console-ui-test", move || {
            released.recv().expect("the test releases the work");
            Dropped(report)
        });
        // The window closes while the connect is still in progress.
        drop(work);
        release.send(()).expect("the worker thread waits");
        // The result (a connection, in the real case) is dropped by the helper thread.
        assert_eq!(reports.recv_timeout(Duration::from_secs(10)), Ok("dropped"));
    }

    #[test]
    fn work_that_panics_is_an_error_not_a_hang() {
        let work = run_blocking("console-ui-test", || -> u32 { panic!("deliberate test panic") });
        let error = block_on(work).expect_err("the thread has no result");
        assert_eq!(error, "the console-ui-test thread ended without a result");
    }

    // --- the event pump -------------------------------------------------------------------------

    #[test]
    fn the_pump_forwards_toy_events_in_order_and_ends_with_the_connection() {
        let (source_tx, source) = mpsc::sync_channel(16);
        let (sink, events) = async_channel::bounded(16);
        let a = resource(1);
        source_tx.send(toy_event(a.to_bytes().to_vec(), 1, 10)).unwrap();
        // A stream this window does not use, and an event with a broken ID: both skipped.
        source_tx
            .send(ClientEvent::Stream(Box::new(Reply::Ping(pb::PingResponse { nonce: 1 }))))
            .unwrap();
        source_tx.send(toy_event(vec![1, 2, 3], 2, 20)).unwrap();
        source_tx.send(toy_event(a.to_bytes().to_vec(), 3, 30)).unwrap();
        source_tx.send(ClientEvent::Disconnected(DisconnectReason::Remote)).unwrap();
        // Never read: the pump ends at `Disconnected`.
        source_tx.send(toy_event(a.to_bytes().to_vec(), 4, 40)).unwrap();

        pump(&source, &sink);
        drop(sink);
        let mut forwarded = Vec::new();
        while let Ok(event) = events.try_recv() {
            forwarded.push(event);
        }
        assert_eq!(
            forwarded,
            [
                LinkEvent::Toy { resource: a, seq: 1, value: 10 },
                LinkEvent::Toy { resource: a, seq: 3, value: 30 },
                LinkEvent::Closed("the daemon closed the connection".to_owned()),
            ]
        );
    }

    #[test]
    fn the_pump_reports_every_way_a_stream_ends() {
        let closed = |last: Option<ClientEvent>| {
            let (source_tx, source) = mpsc::sync_channel(4);
            if let Some(event) = last {
                source_tx.send(event).unwrap();
            }
            drop(source_tx);
            let (sink, events) = async_channel::bounded(4);
            pump(&source, &sink);
            events.try_recv().expect("the pump says why it ended")
        };
        assert_eq!(
            closed(Some(ClientEvent::Disconnected(DisconnectReason::Local))),
            LinkEvent::Closed("the connection was closed".to_owned())
        );
        assert_eq!(
            closed(Some(ClientEvent::Disconnected(DisconnectReason::Error("pipe broke".into())))),
            LinkEvent::Closed("pipe broke".to_owned())
        );
        // A receiver the client closed because it fell 4,096 events behind: no `Disconnected`.
        assert_eq!(
            closed(None),
            LinkEvent::Closed("the event stream fell behind and was closed".to_owned())
        );
    }

    #[test]
    fn the_pump_ends_when_the_worker_is_gone() {
        let (source_tx, source) = mpsc::sync_channel(4);
        let (sink, events) = async_channel::bounded(4);
        drop(events);
        source_tx.send(toy_event(resource(1).to_bytes().to_vec(), 1, 1)).unwrap();
        // Returns although the source is still open: nobody takes the events any more.
        pump(&source, &sink);
        assert!(source_tx.send(toy_event(Vec::new(), 2, 2)).is_ok());
    }

    #[test]
    fn a_full_queue_makes_the_pump_wait_instead_of_dropping_events() {
        let (source_tx, source) = mpsc::sync_channel(64);
        let (sink, events) = async_channel::bounded(2);
        let a = resource(1);
        for seq in 1..=20 {
            source_tx.send(toy_event(a.to_bytes().to_vec(), seq, seq)).unwrap();
        }
        source_tx.send(ClientEvent::Disconnected(DisconnectReason::Remote)).unwrap();
        let pump_thread = std::thread::spawn(move || pump(&source, &sink));
        let mut seqs = Vec::new();
        while let Ok(event) = block_on(events.recv()) {
            match event {
                LinkEvent::Toy { seq, .. } => seqs.push(seq),
                LinkEvent::Closed(_) => break,
                other => panic!("the toy pump forwards no {other:?}"),
            }
        }
        pump_thread.join().expect("the pump does not panic");
        assert_eq!(seqs, (1..=20).collect::<Vec<u64>>());
    }

    // --- the session side ----------------------------------------------------------------------

    #[test]
    fn stream_ends_are_said_in_words() {
        assert_eq!(
            stream_end_text(&StreamEnd::Lagged),
            "the session stream fell behind and was closed"
        );
        assert_eq!(stream_end_text(&StreamEnd::Replaced), "the session stream was replaced");
        assert_eq!(
            stream_end_text(&StreamEnd::Disconnected(DisconnectReason::Remote)),
            "the daemon closed the connection"
        );
        assert_eq!(
            stream_end_text(&StreamEnd::Disconnected(DisconnectReason::Error("x".into()))),
            "x"
        );
    }

    #[test]
    fn a_typed_refusal_is_told_apart_from_a_lost_connection() {
        let refused = ClientError::Remote(RemoteError::internal("at the session limit"));
        assert!(
            matches!(session_error(refused), LinkError::Refused(text) if text.contains("limit"))
        );
        assert!(matches!(session_error(ClientError::Disconnected), LinkError::Failed(_)));
        assert!(matches!(session_error(ClientError::StreamClosed), LinkError::Failed(_)));
        let timeout = ClientError::Timeout(Duration::from_secs(30));
        assert!(matches!(session_error(timeout), LinkError::Failed(_)), "repeated with its key");
    }

    #[test]
    fn the_shell_of_a_connector_is_the_default_unless_given() {
        let connector = ClientConnector::new(unused_channel(), DaemonStart::Never);
        assert_eq!(connector.shell(), default_shell());
        let shell = LaunchSpec {
            env: console_domain::ExecEnv::Host,
            program: "C:\\Windows\\System32\\cmd.exe".to_owned(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
        };
        let connector = connector.with_shell(Some(shell.clone()));
        assert_eq!(connector.shell(), Some(shell));
        assert_eq!(connector.with_shell(None).shell(), None);
    }

    // --- answers and errors ---------------------------------------------------------------------

    #[test]
    fn a_subscription_answer_is_a_replay_or_a_snapshot() {
        let replay = pb::ToySubscribeResponse { snapshot: false, resume_seq: 7, snapshot_value: 0 };
        assert_eq!(subscription_answer(&replay), ToyEvent::Replay { resume_seq: 7 });
        let snapshot =
            pb::ToySubscribeResponse { snapshot: true, resume_seq: 90, snapshot_value: 1234 };
        assert_eq!(
            subscription_answer(&snapshot),
            ToyEvent::Snapshot { resume_seq: 90, value: 1234 }
        );
    }

    #[test]
    fn a_listed_resource_carries_its_value_and_sequence_number() {
        let id = resource(9);
        let info = pb::ToyInfo { resource_id: id.to_bytes().to_vec(), last_seq: 5, value: 50 };
        assert_eq!(listed_toy(&info), Ok(ToyState { resource: id, value: 50, seq: 5 }));
        let broken = pb::ToyInfo { resource_id: vec![1], last_seq: 5, value: 50 };
        assert!(matches!(listed_toy(&broken), Err(LinkError::Failed(_))));
    }

    #[test]
    fn a_missing_resource_is_told_apart_from_other_failures() {
        let missing = ClientError::Remote(RemoteError::not_found("no toy resource"));
        assert_eq!(link_error(missing), LinkError::NotFound);
        assert_eq!(
            link_error(ClientError::Disconnected),
            LinkError::Failed("the connection to the daemon is closed".to_owned())
        );
        let internal = ClientError::Remote(RemoteError::internal("boom"));
        assert!(matches!(link_error(internal), LinkError::Failed(text) if text.contains("boom")));
    }

    #[test]
    fn ordinary_connect_failures_are_worth_another_attempt() {
        assert_eq!(
            connect_error(ClientError::NotRunning),
            ConnectError::Failed("no daemon is running on this channel".to_owned())
        );
        let timeout = connect_error(ClientError::ConnectTimeout(Duration::from_secs(10)));
        assert!(matches!(timeout, ConnectError::Failed(_)));
        // A typed error that is not about versions.
        let refused = ClientError::Remote(RemoteError::invalid_request("bad hello"));
        assert!(matches!(connect_error(refused), ConnectError::Failed(_)));
        // The same major with a minor that was not offered is a broken daemon, not an old one.
        let current = CLIENT_SUPPORTED[0];
        let unoffered = ClientError::Handshake(HandshakeError::UnofferedVersion {
            acknowledged: ProtocolVersion::new(current.major, current.minor + 1),
        });
        assert!(matches!(connect_error(unoffered), ConnectError::Failed(_)));
    }

    /// The daemon's refusal as `consoled` really words it: `accept_hello` fails with a
    /// `NegotiationError` in which "ours" is the daemon, and the handshake error becomes the
    /// message of the `INCOMPATIBLE_VERSION` reply. If that wording changes, this test fails
    /// and `daemon_majors_in` must follow.
    fn refusal(daemon: &[u32], client: &[u32]) -> ClientError {
        let negotiation = NegotiationError { ours: daemon.to_vec(), theirs: client.to_vec() };
        let remote = RemoteError::from(HandshakeError::Incompatible(negotiation));
        assert_eq!(remote.code, pb::ErrorCode::IncompatibleVersion);
        ClientError::Remote(remote)
    }

    #[test]
    fn an_incompatible_daemon_is_explained_with_the_older_side() {
        let ours = CLIENT_SUPPORTED[0].major;

        let older = connect_error(refusal(&[ours - 1], &[ours]));
        let ConnectError::Incompatible { detail } = older else { panic!("{older:?}") };
        assert_eq!(
            detail,
            format!(
                "The running daemon is older than this window: it speaks protocol major {}, \
                 this window speaks {ours}.",
                ours - 1
            )
        );

        let newer = connect_error(refusal(&[ours + 1, ours + 2], &[ours]));
        let ConnectError::Incompatible { detail } = newer else { panic!("{newer:?}") };
        assert_eq!(
            detail,
            format!(
                "This window is older than the running daemon: it speaks protocol major {ours}, \
                 the daemon speaks {}, {}.",
                ours + 1,
                ours + 2
            )
        );

        // The daemon acknowledged a major this window never offered.
        let unoffered = ClientError::Handshake(HandshakeError::UnofferedVersion {
            acknowledged: ProtocolVersion::new(ours + 5, 0),
        });
        let ConnectError::Incompatible { detail } = connect_error(unoffered) else {
            panic!("an unoffered major is an incompatible daemon")
        };
        assert!(detail.starts_with("This window is older than the running daemon"), "{detail}");
    }

    #[test]
    fn an_unreadable_refusal_does_not_guess_the_older_side() {
        let remote = RemoteError::new(pb::ErrorCode::IncompatibleVersion, "nein\u{1b}[2J");
        let ConnectError::Incompatible { detail } = connect_error(ClientError::Remote(remote))
        else {
            panic!("the error code alone says that the daemon is incompatible")
        };
        assert!(detail.contains("which side is older is not known"), "{detail}");
        // The daemon's words are quoted; the status line makes them harmless when it shows them.
        assert!(detail.ends_with("Details: nein\u{1b}[2J"), "{detail:?}");
        let shown = crate::daemon::DaemonStatus::incompatible(&detail).label();
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
    }

    #[test]
    fn daemon_majors_are_read_only_from_a_well_formed_list() {
        assert_eq!(daemon_majors_in("x (ours: [1], theirs: [2])"), Some(vec![1]));
        assert_eq!(daemon_majors_in("x (ours: [3, 4], theirs: [])"), Some(vec![3, 4]));
        for odd in ["", "ours: []", "ours: [a]", "ours: [1", "theirs: [1]", "ours: [1, -2]"] {
            assert_eq!(daemon_majors_in(odd), None, "{odd:?}");
        }
        let many = format!("ours: [{}]", vec!["1"; 65].join(", "));
        assert_eq!(daemon_majors_in(&many), None, "an absurd list is not believed");
    }

    #[test]
    fn interleaved_majors_name_neither_side_as_older() {
        let ours = [ProtocolVersion::new(2, 0), ProtocolVersion::new(4, 1)];
        assert_eq!(
            incompatible_detail(&ours, Some(&[5, 3, 3]), "unused"),
            "This window and the running daemon share no protocol major: this window speaks \
             2, 4, the daemon speaks 3, 5."
        );
    }

    // --- the real endpoint, without a daemon ------------------------------------------------------

    /// A channel nobody serves: unique per process and call.
    fn unused_channel() -> Channel {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("t-ui-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        Channel::new(name).expect("a valid channel name")
    }

    #[test]
    fn connecting_without_a_daemon_fails_and_starts_nothing() {
        let mut connector = ClientConnector::new(unused_channel(), DaemonStart::Never);
        assert_eq!(connector.start(), &DaemonStart::Never);
        let options = connector.options();
        assert_eq!(options.autostart, Autostart::Never);
        assert_eq!(options.client_kind, pb::ClientKind::Gui);

        let error = block_on(connector.connect()).err().expect("nothing serves this channel");
        assert_eq!(error, ConnectError::Failed("no daemon is running on this channel".to_owned()));
        // A second attempt on the same connector behaves the same: it holds no stale state.
        assert!(block_on(connector.connect()).is_err());
        assert_eq!(connector.budget.counted(), 0);
    }

    #[test]
    fn the_starting_step_names_the_daemon_next_to_this_executable_and_gives_up_early() {
        let data_dir = PathBuf::from("some-data-dir");
        let connector = ClientConnector::new(
            unused_channel(),
            DaemonStart::IfAbsent { data_dir: Some(data_dir.clone()) },
        );
        // The first step of every attempt only connects.
        assert_eq!(connector.options().autostart, Autostart::Never);

        let options =
            connector.start_options(Some(&data_dir)).expect("this executable has a directory");
        let Autostart::IfAbsent { daemon_program, data_dir: passed_on, daemon_args } =
            options.autostart
        else {
            panic!("the starting step may start the daemon")
        };
        assert_eq!(daemon_program, default_daemon_program().unwrap());
        assert_eq!(passed_on, Some(data_dir));
        assert!(daemon_args.is_empty());
        // One connect call, one start: it ends before the client library would start another.
        assert_eq!(options.connect_timeout, START_WAIT);
    }

    // --- starting the daemon: only when needed, rationed, never for a closed window -------------

    #[test]
    fn a_daemon_is_started_only_when_none_is_running() {
        let waited_for = AtomicBool::new(false);
        let starts = Cell::new(0u32);
        let start = || {
            starts.set(starts.get() + 1);
            Ok::<_, ClientError>("started")
        };

        // A daemon answers: nothing is started.
        let (result, started) = connect_in_steps(&waited_for, || Ok("existing"), Some(start));
        assert!(matches!(result, Ok("existing")));
        assert!(!started);

        // A daemon is there but the attempt fails for another reason: nothing is started.
        let (result, started) =
            connect_in_steps(&waited_for, || Err(ClientError::Disconnected), Some(start));
        assert!(matches!(result, Err(ClientError::Disconnected)));
        assert!(!started);
        assert_eq!(starts.get(), 0);

        // No daemon, and this attempt may not start one.
        let no_start: Option<fn() -> Result<&'static str, ClientError>> = None;
        let (result, started) =
            connect_in_steps(&waited_for, || Err(ClientError::NotRunning), no_start);
        assert!(matches!(result, Err(ClientError::NotRunning)));
        assert!(!started);

        // No daemon: exactly one start.
        let (result, started) =
            connect_in_steps(&waited_for, || Err(ClientError::NotRunning), Some(start));
        assert!(matches!(result, Ok("started")));
        assert!(started);
        assert_eq!(starts.get(), 1);
    }

    #[test]
    fn an_abandoned_attempt_starts_nothing() {
        let abandoned = AtomicBool::new(false);
        // The window is closed while the first step is still looking for a daemon.
        let existing = || {
            abandoned.store(true, Ordering::SeqCst);
            Err(ClientError::NotRunning)
        };
        let start = || -> Result<&'static str, ClientError> {
            panic!("a daemon was started for a window that is gone")
        };
        let (result, started) = connect_in_steps(&abandoned, existing, Some(start));
        assert!(matches!(result, Err(ClientError::NotRunning)));
        assert!(!started);
    }

    #[test]
    fn dropping_the_attempt_sets_the_flag_the_starting_step_looks_at() {
        let flag = Arc::new(AtomicBool::new(false));
        let guard = SetOnDrop(Arc::clone(&flag));
        assert!(!flag.load(Ordering::SeqCst));
        drop(guard);
        assert!(flag.load(Ordering::SeqCst));
    }

    /// When the budget is used up, an attempt still connects, starts nothing, and says why.
    /// (The budget is filled by hand: this test must not start a process.)
    #[test]
    fn an_exhausted_budget_connects_without_starting_and_says_so() {
        let mut connector = ClientConnector::new(
            unused_channel(),
            DaemonStart::IfAbsent { data_dir: Some(PathBuf::from("never-created")) },
        );
        let now = Instant::now();
        for _ in 0..MAX_STARTS {
            connector.budget.started(now, Some("the daemon was not reachable".to_owned()));
        }

        let error = block_on(connector.connect()).err().expect("nothing serves this channel");
        let ConnectError::Failed(text) = error else { panic!("{error:?}") };
        assert!(
            text.starts_with(
                "no daemon is running on this channel; starting the daemon was tried 3 times; \
                 it is tried again in about "
            ),
            "{text}"
        );
        assert!(text.ends_with("(last start: the daemon was not reachable)"), "{text}");
        assert_eq!(connector.budget.counted(), MAX_STARTS, "the attempt started nothing");
    }
}
