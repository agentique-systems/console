//! The real [`Connector`]: the daemon reached through `console-client` (spec §6.8, §7.2).
//!
//! `console-client` is blocking: `Client::connect` returns when the handshake is done (after
//! starting the daemon, if it had to), and the end of a connection is read from a standard
//! channel. This module turns each of those into a future without blocking the thread that
//! polls it and without polling:
//!
//! * a **connect** runs on a short-lived helper thread ([`run_blocking`]); the future completes
//!   when the thread hands its result over.
//! * the **end** of a connection is read by one thread per connection ([`pump`]), blocking in
//!   the client's event receiver and forwarding the reason.
//!
//! When the worker drops a connection, its `Client` is dropped: the connection closes, the
//! client's receivers end, and the pump thread ends. Nothing here ever stops the daemon or ends
//! anything in it (spec §3.10).
//!
//! Starting the daemon is rationed ([`AutostartBudget`]) and never done for a window that is
//! gone; see [`ClientConnector`].

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use console_client::{
    Autostart, Client, ClientError, ClientEvent, ClientOptions, DisconnectReason,
    default_daemon_program,
};
use console_protocol::client::CLIENT_SUPPORTED;
use console_protocol::common::ErrorCode;
use console_protocol::common::handshake::{ClientKind, HandshakeError};
use console_protocol::{Channel, ProtocolVersion};

use super::autostart::{AutostartBudget, START_WAIT};
use super::link::{
    ConnectError, Connected, Connector, DaemonEvent, DaemonIdentity, Link, LinkFuture,
};

/// Whether a [`ClientConnector`] may start the daemon (spec §6.8 "Start and discovery").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonStart {
    /// Only connect to a daemon that is already running.
    Never,
    /// Start the daemon that is installed next to this executable when none serves the
    /// channel, detached (`console-client`'s `Autostart::IfAbsent`).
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
/// Dropping the future of [`Connector::connect`] (the window closed) abandons the attempt: the
/// helper thread checks a flag before the step that starts the daemon and does not start one
/// for a window that is gone. A start that is already under way is not undone, and a daemon
/// that was started stays (spec §3.10, §6.8).
#[derive(Debug)]
pub struct ClientConnector {
    channel: Channel,
    start: DaemonStart,
    budget: AutostartBudget,
}

impl ClientConnector {
    /// A connector for the daemon of `channel`.
    #[must_use]
    pub fn new(channel: Channel, start: DaemonStart) -> Self {
        Self { channel, start, budget: AutostartBudget::default() }
    }

    /// Whether this connector may start the daemon; see [`DaemonStart`].
    #[must_use]
    pub fn start(&self) -> &DaemonStart {
        &self.start
    }

    /// The options for connecting to a daemon that is already running.
    fn options(&self) -> ClientOptions {
        let mut options = ClientOptions::new(self.channel.clone(), ClientKind::Gui);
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
                open(&existing, start.as_ref(), &abandoned)
            })
            .await
            .map_err(ConnectError::Failed)?;

            if opened.start_attempted {
                let error = opened.result.as_ref().err().map(ToString::to_string);
                self.budget.started(now, error);
            }
            match opened.result {
                Ok(connected) => {
                    self.budget.connected();
                    Ok(connected)
                }
                Err(OpenError::Client(ClientError::NotRunning)) if refused.is_some() => {
                    let why = refused.unwrap_or_default();
                    Err(ConnectError::Failed(format!("{}; {why}", ClientError::NotRunning)))
                }
                Err(OpenError::Client(error)) => Err(connect_error(&error)),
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

/// Why [`open`] produced no connection.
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

/// What one run of [`open`] did.
struct Opened {
    result: Result<Connected, OpenError>,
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

/// Connects (starting the daemon with the `start` options if none is running and `start` is
/// given), completes the handshake and starts the thread that watches for the end of the
/// connection. Blocking: runs on a helper thread.
fn open(existing: &ClientOptions, start: Option<&ClientOptions>, abandoned: &AtomicBool) -> Opened {
    let (connected, start_attempted) = connect_in_steps(
        abandoned,
        || Client::connect(existing),
        start.map(|start| move || Client::connect(start)),
    );
    let result = match connected {
        // Nobody waits for this connection: close it instead of starting its thread.
        Ok(_) if abandoned.load(Ordering::SeqCst) => {
            Err(OpenError::Other("the connection attempt was abandoned".to_owned()))
        }
        Ok(client) => ClientLink::attach(client),
        Err(error) => Err(OpenError::Client(error)),
    };
    Opened { result, start_attempted }
}

/// One connection made by [`ClientConnector`].
///
/// It reports the end of the connection. It forwards no request and no stream message: the
/// request queue it hands out is closed, so a request sent to it fails at once
/// (`async_channel::TrySendError::Closed`).
struct ClientLink {
    /// Held for as long as the connection is wanted; dropping it closes the connection.
    _client: Client,
    closed: async_channel::Receiver<String>,
}

impl ClientLink {
    /// Wraps a connected client and starts the thread that watches for its end.
    fn attach(client: Client) -> Result<Connected, OpenError> {
        let info = client.daemon();
        let daemon =
            DaemonIdentity { version: info.version.clone(), instance: info.instance.to_bytes() };
        // The receiver exists before anything could end the connection unseen.
        let source = client.events();
        let (sender, closed) = async_channel::bounded(1);
        std::thread::Builder::new()
            .name("console-ui-events".to_owned())
            .spawn(move || pump(&source, &sender))
            .map_err(|error| OpenError::Other(format!("cannot start the event thread: {error}")))?;
        let (requests, unserved) = async_channel::bounded(1);
        drop(unserved);
        Ok(Connected { daemon, link: Box::new(ClientLink { _client: client, closed }), requests })
    }
}

impl Link for ClientLink {
    fn next(&mut self) -> LinkFuture<'_, Result<DaemonEvent, String>> {
        Box::pin(async move {
            match self.closed.recv().await {
                Ok(reason) => Err(reason),
                // The pump sends the reason before it ends; this is the pump itself gone.
                Err(_) => Err("the event thread ended".to_owned()),
            }
        })
    }
}

/// Reads the events of one connection until it ends and forwards why. Blocks in the receiver:
/// no polling (spec §1.5 M-09). Ends when the connection ends or the worker has dropped its
/// link.
fn pump(source: &mpsc::Receiver<ClientEvent>, sink: &async_channel::Sender<String>) {
    let reason = loop {
        match source.recv() {
            // Stream messages this window does not subscribe to yet.
            Ok(ClientEvent::Stream(_)) => {}
            Ok(ClientEvent::Disconnected(reason)) => {
                break match reason {
                    DisconnectReason::Remote => "the daemon closed the connection".to_owned(),
                    DisconnectReason::Local => "the connection was closed".to_owned(),
                    DisconnectReason::Error(error) => error,
                };
            }
            // The client closed this receiver because it fell too far behind.
            Err(mpsc::RecvError) => {
                break "the event stream fell behind and was closed".to_owned();
            }
        }
    };
    // Fails only once the worker is gone.
    let _ = sink.send_blocking(reason);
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
fn connect_error(error: &ClientError) -> ConnectError {
    match error {
        // The daemon refused the handshake: it speaks none of the offered majors. Its refusal
        // says which it speaks (spec §6.8 "Version skew").
        ClientError::Remote(remote) if remote.code == ErrorCode::IncompatibleVersion => {
            let daemon_majors: Option<Vec<u32>> = error
                .daemon_versions()
                .map(|versions| versions.supported.iter().map(|version| version.major).collect())
                .filter(|majors: &Vec<u32>| !majors.is_empty());
            ConnectError::Incompatible {
                detail: incompatible_detail(
                    CLIENT_SUPPORTED,
                    daemon_majors.as_deref(),
                    &remote.message,
                ),
            }
        }
        // The daemon acknowledged a major this window does not speak.
        ClientError::Handshake(HandshakeError::UnofferedVersion(acknowledged))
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
        _ => ConnectError::Failed(error.to_string()),
    }
}

/// Explains an incompatible daemon to the user: which side is older, and the protocol majors
/// involved (spec §6.8 "Version skew"). `message` is what the daemon or the handshake said; it
/// is quoted only when the majors are not known.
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

    use console_protocol::common::RemoteError;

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

    // --- blocking work never blocks the caller ------------------------------------------------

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

    // --- the event pump ------------------------------------------------------------------------

    /// What the pump forwards for `events`; with `close`, the source ends after them.
    fn pumped(events: Vec<ClientEvent>, close: bool) -> Option<String> {
        let (source_tx, source) = mpsc::sync_channel(16);
        for event in events {
            source_tx.send(event).unwrap();
        }
        let _kept = (!close).then_some(source_tx);
        let (sink, ends) = async_channel::bounded(1);
        pump(&source, &sink);
        ends.try_recv().ok()
    }

    #[test]
    fn the_pump_says_why_the_connection_ended() {
        let stream = || {
            let body = console_client::Answer::Done(console_protocol::client::pb::Done {});
            ClientEvent::Stream(Box::new(body))
        };
        assert_eq!(
            pumped(vec![stream(), ClientEvent::Disconnected(DisconnectReason::Remote)], false),
            Some("the daemon closed the connection".to_owned()),
            "a stream message is no reason to stop"
        );
        assert_eq!(
            pumped(vec![ClientEvent::Disconnected(DisconnectReason::Local)], false),
            Some("the connection was closed".to_owned())
        );
        assert_eq!(
            pumped(
                vec![ClientEvent::Disconnected(DisconnectReason::Error("pipe broke".into()))],
                false
            ),
            Some("pipe broke".to_owned())
        );
        // A receiver the client closed because it fell behind: no `Disconnected`.
        assert_eq!(
            pumped(Vec::new(), true),
            Some("the event stream fell behind and was closed".to_owned())
        );
    }

    #[test]
    fn the_pump_ends_when_the_worker_is_gone() {
        let (source_tx, source) = mpsc::sync_channel(4);
        let (sink, ends) = async_channel::bounded(1);
        drop(ends);
        source_tx.send(ClientEvent::Disconnected(DisconnectReason::Remote)).unwrap();
        // Returns although nobody takes the reason any more.
        pump(&source, &sink);
    }

    // --- answers and errors --------------------------------------------------------------------

    #[test]
    fn ordinary_connect_failures_are_worth_another_attempt() {
        assert_eq!(
            connect_error(&ClientError::NotRunning),
            ConnectError::Failed("no daemon is running on this channel".to_owned())
        );
        let timeout = connect_error(&ClientError::ConnectTimeout(Duration::from_secs(10)));
        assert!(matches!(timeout, ConnectError::Failed(_)));
        // A typed error that is not about versions.
        let refused =
            ClientError::Remote(RemoteError::new(ErrorCode::PermissionDenied, "bad hello"));
        assert!(matches!(connect_error(&refused), ConnectError::Failed(_)));
        // The same major with a minor that was not offered is a broken daemon, not an old one.
        let current = CLIENT_SUPPORTED[0];
        let unoffered = ClientError::Handshake(HandshakeError::UnofferedVersion(
            ProtocolVersion::new(current.major, current.minor + 1),
        ));
        assert!(matches!(connect_error(&unoffered), ConnectError::Failed(_)));
    }

    /// The daemon's refusal as `consoled` sends it: `INCOMPATIBLE_VERSION` with the versions
    /// it speaks (spec §6.8 "Version skew").
    fn refusal(daemon: &[u32]) -> ClientError {
        let supported: Vec<ProtocolVersion> =
            daemon.iter().map(|major| ProtocolVersion::new(*major, 0)).collect();
        ClientError::Remote(RemoteError::incompatible_version(
            "no protocol major in common",
            &supported,
            "9.9.9",
        ))
    }

    #[test]
    fn an_incompatible_daemon_is_explained_with_the_older_side() {
        let ours = CLIENT_SUPPORTED[0].major;

        let ConnectError::Incompatible { detail } = connect_error(&refusal(&[ours - 1])) else {
            panic!("an older daemon is incompatible")
        };
        assert_eq!(
            detail,
            format!(
                "The running daemon is older than this window: it speaks protocol major {}, \
                 this window speaks {ours}.",
                ours - 1
            )
        );

        let ConnectError::Incompatible { detail } = connect_error(&refusal(&[ours + 1, ours + 2]))
        else {
            panic!("a newer daemon is incompatible")
        };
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
        let unoffered = ClientError::Handshake(HandshakeError::UnofferedVersion(
            ProtocolVersion::new(ours + 5, 0),
        ));
        let ConnectError::Incompatible { detail } = connect_error(&unoffered) else {
            panic!("an unoffered major is an incompatible daemon")
        };
        assert!(detail.starts_with("This window is older than the running daemon"), "{detail}");
    }

    #[test]
    fn a_refusal_without_versions_does_not_guess_the_older_side() {
        let remote = RemoteError::new(ErrorCode::IncompatibleVersion, "nein\u{1b}[2J");
        let ConnectError::Incompatible { detail } = connect_error(&ClientError::Remote(remote))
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
    fn interleaved_majors_name_neither_side_as_older() {
        let ours = [ProtocolVersion::new(2, 0), ProtocolVersion::new(4, 1)];
        assert_eq!(
            incompatible_detail(&ours, Some(&[5, 3, 3]), "unused"),
            "This window and the running daemon share no protocol major: this window speaks \
             2, 4, the daemon speaks 3, 5."
        );
    }

    // --- the real endpoint, without a daemon ---------------------------------------------------

    /// A channel nobody serves: unique per process and call.
    fn unused_channel() -> Channel {
        use std::sync::atomic::AtomicU32;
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
        assert_eq!(options.client_kind, ClientKind::Gui);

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

    // --- starting the daemon: only when needed, rationed, never for a closed window -----------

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
