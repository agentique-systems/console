//! `console-host`: the session host, one process per kernel session (spec §6.1, §6.3, D-04).
//!
//! The host owns its kernel session's live machinery: the pseudoterminal, the kernel and its
//! containment, and one emulator instance (spec §2.2, §5.1). It owns no durable state. It
//! serves one private endpoint for its daemon (spec §6.3, §7.1), registered in the registry
//! directory of its release channel so that a restarted daemon finds it
//! (`console_platform::registry`), and it keeps running when its daemon dies: output waits
//! within the daemon's credit and the 8 MB budget, then the kernel blocks until a daemon
//! reconnects and resumes (spec §6.8, §10.3).
//!
//! **Output read ahead.** Besides those 8 MB of unacknowledged messages, the host holds at most
//! 2 MiB and 64 KiB of the terminal's raw output that the emulator has not taken: up to
//! [`output::OUTPUT_QUEUE_BYTES`] (1 MiB) in the reader's queue, up to as much again in the
//! piece the loop took from it, of which at most `FEED_BYTES` (64 KiB, one turn's part) are
//! scanned into the engine and wait for the emulator. Then the reader stops, and the program's
//! writes block in the OS (spec §6.5).
//!
//! **Start.** The daemon starts the host detached, outside any job object or process group it
//! could be killed with (`consoled::hosts::spawn_host`, spec §6.3, §6.8). The launch spec
//! arrives in `launch`, never on the command line. `--foreground` keeps the host attached to
//! the terminal it was started from, for a debugger (spec §13.5).
//!
//! **End.** The host exits when its kernel session has ended (the kernel exited, could not
//! start, or was never launched and the daemon ended the session) and the daemon has
//! acknowledged everything; or when it is asked to stop ([`serve`]'s `shutdown`), after its
//! kernel was killed. Frames already queued for the daemon are written whole before it exits
//! (at most [`LAST_FRAMES_WAIT`]). The output of an exited kernel ends when its pseudoterminal
//! reports the end, or [`EXIT_GRACE`] after the exit if something outside the kernel's process
//! group holds the terminal (see `ExitGrace`).
//!
//! **One daemon at a time.** The endpoint admits only processes of the host's user (spec §7.1).
//! The host greets every new connection with `hello`, and the connection becomes the host's
//! daemon connection only when its answer is a `hello_ack` the engine accepts
//! ([`console_session::Engine::hello_answered`]): a host protocol version the host speaks, from
//! a daemon of the host's own release channel. Until then the connected daemon keeps the
//! session, so a probe (`consoled::hosts::discover`), another process looking for hosts, or a
//! daemon of another channel never disconnects it; a refused connection is closed. An accepted
//! one replaces the current connection, which is closed. Of the daemons of a channel, only the
//! one that holds the channel's instance lock looks for its hosts (spec §6.8), so an accepted
//! connection is normally that daemon after a reconnect; another daemon process of the user's
//! channel can still take the host away, which the trust zone of spec §12.1 allows. Of new
//! connections still waiting for their answer only the newest is kept, so a connection that
//! never answers holds nothing for long and needs no timer.
//!
//! **Kernels.** A Full-level launch starts the user's shell with Console's integration and its
//! kernel channel (spec §4.3, §4.4: `console_kernel::plan`, files written into a Console-owned
//! integration directory versioned by the scripts' content); the engine runs the channel's
//! protocol (K-0). A Prompt-level launch, and a Full-level one of a shell that has only a
//! Prompt level here (cmd.exe, Git Bash), starts the shell with its prompt markers and no
//! channel; the engine types each run at the shell's prompt (spec §4.2). A launch without a
//! plan runs at Raw level; a kernel whose integration does not start in time continues at
//! Prompt level where its shell marks its prompt without it (PowerShell), else at Raw level.
//!
//! The loop is a [`console_session::Engine`] driven by one Tokio task on the thread that calls
//! [`run`], plus the kernel's reader, writer, waiter, and interrupter threads and, for a
//! Full-level kernel, its channel's writer and readers ([`kernel`]). The daemon connection's
//! reader and writer tasks, and the task of a new connection until it has answered `hello`, run
//! on one I/O thread of their own (the runtime's one worker): frames go on to the daemon, and
//! its credit comes in, while the loop feeds the emulator, which under a flood takes the loop's
//! whole time (spec §1.5 M-08). Nothing polls: with an idle kernel and no daemon traffic every
//! thread sleeps (spec §1.5 M-09). Timers run on a monotonic clock; the wall clock only stamps
//! events (spec §5.3).
//!
//! **CROP.** The kernel session's CROP endpoint ([`crop`], spec §9.1, ADR-115) runs on a thread
//! of its own, apart from the pseudoterminal path; the loop hands what it accepted to the engine
//! while the engine takes it, and closes the endpoint when the session ends.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use console_domain::ids::KernelSessionId;
use console_domain::time::Timestamp;
use console_platform::dirs::Dirs;
use console_platform::ipc::{Connection, FrameReader, HostEndpoint, IpcError, Listener};
use console_platform::registry::{self, Registration};
use console_protocol::Channel;
use console_protocol::common::codec;
use console_protocol::host::pb;
use console_session::engine::Action;
use console_session::{CropGate, Engine, Frame, KernelPhase};
use tokio::io::{AsyncWriteExt as _, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub mod crop;
pub mod kernel;
pub mod output;
mod profile;

use console_protocol::host::{LinkAnswer, PathAnswer, Resolution};
use kernel::{
    CHANNEL_LINES, ChannelEvent, Event, Kernel, SpawnContext, Spawned, StartResult, Starting,
    WslCropServing,
};
use output::{Output, OutputSender};
use profile::Counter;

/// The emulator library of this build (spec §5.7): libghostty-vt (ADR-103).
pub type Screen = console_terminal::DefaultScreen;

/// The version this host names in its `hello`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Messages from the daemon that may wait for the host's loop before the connection's reader
/// stops reading.
const INCOMING_MESSAGES: usize = 16;

/// Messages for the daemon that may wait for the connection's writer.
const OUTGOING_MESSAGES: usize = 16;

/// The most pseudoterminal output one turn of the loop hands the engine *(tunable)*: one of the
/// reader's largest reads. The rest of a larger piece taken from the queue waits for the next
/// turn, after any other branch that is ready, so a flood holds Ctrl-C, input, the daemon's
/// credit and acknowledgements, and a due screen update behind at most this much output.
const FEED_BYTES: usize = kernel::READ_CHUNK;

/// How long the output of an exited kernel may take to end, counted while the host takes
/// output (see [`ExitGrace`]; spec §6.7: each escalation step waits 5 s *(tunable)*).
pub const EXIT_GRACE: Duration = Duration::from_secs(5);

/// How long the host, when it exits, waits for its daemon to take the frames already queued
/// for it *(tunable)*. A daemon that reads nothing for that long gets a cut frame instead.
pub const LAST_FRAMES_WAIT: Duration = Duration::from_secs(5);

/// The pause after a failed `accept`. It doubles with each failure in a row up to
/// [`ACCEPT_RETRY_MAX`], so that a persistent failure (no descriptors left) neither spins the
/// loop nor floods the log.
const ACCEPT_RETRY_MIN: Duration = Duration::from_millis(10);

/// The longest pause between two attempts to accept after failures.
const ACCEPT_RETRY_MAX: Duration = Duration::from_secs(1);

/// What a session host is started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostOptions {
    /// The release channel of the daemon that started it; only a daemon of this channel is
    /// served.
    pub channel: Channel,
    /// The kernel session it serves.
    pub kernel_session: KernelSessionId,
    /// Where it registers (`console_platform::registry`).
    pub registry_dir: PathBuf,
    /// Below which the versioned directory of the kernels' integration files goes; `None`:
    /// the channel's data directory (`Dirs::integration_dir`).
    pub integration_dir: Option<PathBuf>,
    /// How long a Full-level kernel has to become ready, and a Prompt-level shell to show its
    /// first prompt, before the session falls back (spec §4.2; only for a launch with a fallback
    /// run; `console_session::engine` default when `None`).
    pub hello_timeout: Option<Duration>,
}

impl HostOptions {
    /// The options of a host for `kernel_session` of `channel`, registered in `registry_dir`,
    /// with the defaults for everything else.
    #[must_use]
    pub fn new(channel: Channel, kernel_session: KernelSessionId, registry_dir: PathBuf) -> Self {
        Self { channel, kernel_session, registry_dir, integration_dir: None, hello_timeout: None }
    }

    /// The versioned directory the integration files go to (spec §4.1: Console's integration
    /// is added without editing any user file). `None` when the channel's directories cannot be
    /// resolved: a Full-level kernel that needs files then runs at Raw level.
    fn integration_dir(&self) -> Option<PathBuf> {
        let version = console_kernel::bootstrap::integration_version();
        match &self.integration_dir {
            Some(base) => Some(base.join(version)),
            None => match Dirs::for_channel(&self.channel) {
                Ok(dirs) => Some(dirs.integration_dir(&version)),
                Err(error) => {
                    tracing::warn!(%error, "no directory for the kernels' integration files");
                    None
                }
            },
        }
    }
}

/// Why the host stopped before its session ended.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// Its endpoint could not be created (another host serves this kernel session, or the
    /// runtime directory is not private).
    #[error("cannot create the endpoint: {0}")]
    Endpoint(#[source] IpcError),
    /// It could not register.
    #[error(transparent)]
    Registry(#[from] registry::RegistryError),
    /// The async runtime could not be built.
    #[error("cannot start the runtime: {0}")]
    Runtime(#[source] std::io::Error),
}

/// Wall-clock time for the engine's timestamps (never for timing: see `serve`'s monotonic
/// `origin`).
fn now() -> Timestamp {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

/// When the host stops waiting for the end of an exited kernel's output (spec §6.6, §6.7).
///
/// On POSIX the end comes when the last process holding the terminal is gone. A process outside
/// the kernel's process group can hold it after the kernel exited, such as a background job of
/// an interactive shell, which job control puts in a group of its own; the hang-up the host
/// sends to the kernel's group at the exit does not reach it, and without a bound the session
/// would never end. So the output of an exited kernel gets [`EXIT_GRACE`]; then the host kills
/// the kernel's containment and treats the pseudoterminal as closed, whatever still holds it.
///
/// The grace counts only time in which the host takes output. While the engine takes none (no
/// credit, or the budget is full because no daemon acknowledges), the program's output waits
/// in the pseudoterminal, and cutting it then would lose output the kernel wrote before it
/// exited (spec §6.8: a host holds output until a daemon reconnects). Output that was written
/// before the exit is ahead of anything written later and is read within that time.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ExitGrace {
    /// What is left of the grace: `None` until the kernel exits, and after the cut.
    left: Option<Duration>,
    /// Since when the host takes output, while it does.
    taking_since: Option<Instant>,
}

impl ExitGrace {
    /// The kernel exited.
    fn start(&mut self) {
        if self.left.is_none() {
            *self = Self { left: Some(EXIT_GRACE), taking_since: None };
        }
    }

    /// Called on every turn of the loop with whether the engine takes output now: when the
    /// grace ends, if it is running. Time in which the engine took no output is not counted.
    fn deadline(&mut self, now: Instant, taking: bool) -> Option<Instant> {
        let left = self.left?;
        if taking {
            Some(*self.taking_since.get_or_insert(now) + left)
        } else {
            if let Some(since) = self.taking_since.take() {
                self.left = Some(left.saturating_sub(now.saturating_duration_since(since)));
            }
            None
        }
    }

    /// The grace ended, or the output ended by itself.
    fn stop(&mut self) {
        self.left = None;
        self.taking_since = None;
    }
}

/// Pauses between attempts to accept a connection after failures.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct AcceptRetry {
    /// The pause after the last failure; `None` after a success.
    delay: Option<Duration>,
    /// No attempt before this.
    paused_until: Option<Instant>,
}

impl AcceptRetry {
    /// An attempt failed at `now`: returns the pause before the next one.
    fn failed(&mut self, now: Instant) -> Duration {
        let delay = self.delay.map_or(ACCEPT_RETRY_MIN, |delay| (delay * 2).min(ACCEPT_RETRY_MAX));
        self.delay = Some(delay);
        self.paused_until = Some(now + delay);
        delay
    }

    /// A connection was accepted.
    fn succeeded(&mut self) {
        self.delay = None;
    }

    /// The pause is over.
    fn resume(&mut self) {
        self.paused_until = None;
    }
}

/// Removes the registration when the host stops, on every path.
struct Registered {
    dir: PathBuf,
    kernel_session: KernelSessionId,
}

impl Drop for Registered {
    fn drop(&mut self) {
        if let Err(error) = registry::unregister(&self.dir, self.kernel_session) {
            tracing::warn!(%error, "the registration could not be removed");
        }
    }
}

/// What a connection's tasks report, with the connection's number.
enum Incoming {
    Message(pb::DaemonMessage, u64),
    Closed,
}

/// The tasks of one daemon connection, aborted on drop.
struct Tasks {
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Drop for Tasks {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

/// The sending half of one daemon connection, and its tasks. Dropping it ends the connection
/// at once (a connection that is replaced or broken); [`Outgoing::finish`] ends it when the
/// host exits.
struct Outgoing {
    sender: mpsc::Sender<Frame>,
    tasks: Tasks,
}

impl Outgoing {
    /// Ends the connection when the host exits: reading stops, and the writer writes the frames
    /// queued so far, each whole, then ends (at most [`LAST_FRAMES_WAIT`]), instead of being
    /// cut off inside a frame.
    async fn finish(self) {
        let Outgoing { sender, mut tasks } = self;
        tasks.reader.abort();
        drop(sender);
        if tokio::time::timeout(LAST_FRAMES_WAIT, &mut tasks.writer).await.is_err() {
            tracing::info!("the daemon did not take the last frames in time");
        }
    }
}

/// A new connection's answer to the host's `hello`, with the connection.
struct Answered {
    epoch: u64,
    answer: pb::DaemonMessage,
    /// What follows the answer is read from here: bytes already received stay in it.
    reader: FrameReader<ReadHalf<Connection>>,
    write: WriteHalf<Connection>,
}

/// A new connection that has not answered `hello` yet: the task that greets it and waits for
/// the answer ([`greet`]). Dropping it aborts the task, which closes the connection.
struct Candidate {
    epoch: u64,
    task: JoinHandle<()>,
}

impl Drop for Candidate {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Writes `hello` to the new connection numbered `epoch` and hands its first message to the
/// loop. A connection that closes or fails first ends here, unnoticed by the engine: a probe
/// that looks whether the host listens does just that.
async fn greet(connection: Connection, hello: Frame, epoch: u64, answered: mpsc::Sender<Answered>) {
    let (read, mut write) = tokio::io::split(connection);
    let mut reader = FrameReader::new(read, codec());
    let greeted = async {
        write.write_all(&hello).await?;
        write.flush().await
    };
    if let Err(error) = greeted.await {
        tracing::debug!(%error, "a new connection closed before the hello");
        return;
    }
    match reader.read::<pb::DaemonMessage>().await {
        Ok(Some(answer)) => {
            let _ = answered.send(Answered { epoch, answer, reader, write }).await;
        }
        Ok(None) => tracing::debug!("a new connection closed without answering the hello"),
        Err(error) => tracing::debug!(%error, "a new connection failed before answering"),
    }
}

/// Starts the reader and writer tasks of the daemon connection numbered `epoch`, whose
/// `hello_ack` was read from `reader` and accepted.
fn start_link(
    mut reader: FrameReader<ReadHalf<Connection>>,
    mut write: WriteHalf<Connection>,
    epoch: u64,
) -> (mpsc::Receiver<(u64, Incoming)>, Outgoing) {
    let (to_loop, incoming) = mpsc::channel(INCOMING_MESSAGES);
    let (sender, mut from_loop) = mpsc::channel::<Frame>(OUTGOING_MESSAGES);
    let closed = to_loop.clone();
    let reader = tokio::spawn(async move {
        loop {
            match reader.read_counted::<pb::DaemonMessage>().await {
                Ok(Some((message, len))) => {
                    if to_loop.send((epoch, Incoming::Message(message, len))).await.is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::info!(%error, "the daemon connection failed");
                    break;
                }
            }
        }
        let _ = to_loop.send((epoch, Incoming::Closed)).await;
    });
    // The engine's frames are complete (length and payload, `console_protocol::common::codec`)
    // and are written as they are.
    let writer = tokio::spawn(async move {
        while let Some(frame) = from_loop.recv().await {
            let mut timer = profile::Timer::start();
            let written = async {
                write.write_all(&frame).await?;
                write.flush().await
            };
            if let Err(error) = written.await {
                tracing::info!(%error, "writing to the daemon failed");
                let _ = closed.send((epoch, Incoming::Closed)).await;
                return;
            }
            timer.lap(Counter::WriteNs);
            profile::add(Counter::Frames, 1);
            profile::add(Counter::FrameBytes, frame.len() as u64);
        }
    });
    (incoming, Outgoing { sender, tasks: Tasks { reader, writer } })
}

async fn receive(
    incoming: &mut Option<mpsc::Receiver<(u64, Incoming)>>,
) -> Option<(u64, Incoming)> {
    match incoming {
        Some(incoming) => incoming.recv().await,
        None => std::future::pending().await,
    }
}

/// The result of the kernel start in progress; never without one.
async fn finished(starting: &mut Option<Starting>) -> StartResult {
    match starting {
        Some(starting) => starting.finished().await,
        None => std::future::pending().await,
    }
}

/// A place in the writer's queue. Owned, so that no borrow of the connection outlives the
/// `select!` that waits for it.
async fn reserve(sender: Option<mpsc::Sender<Frame>>) -> Option<mpsc::OwnedPermit<Frame>> {
    match sender {
        Some(sender) => sender.reserve_owned().await.ok(),
        None => std::future::pending().await,
    }
}

/// Waits until `deadline` on the monotonic clock; forever without one.
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

/// Runs the host until its session is over, or until `shutdown` receives a message (the
/// kernel is killed first). Logging is the caller's. The loop runs on the calling thread, the
/// connections' tasks on one I/O thread (see the crate documentation).
pub fn run(options: &HostOptions, shutdown: mpsc::UnboundedReceiver<()>) -> Result<(), HostError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("host-io")
        .enable_all()
        .build()
        .map_err(HostError::Runtime)?;
    runtime.block_on(serve(options, shutdown))
}

/// Where the kernel's threads hand over what they read.
struct Senders {
    output: OutputSender,
    events: mpsc::UnboundedSender<Event>,
    lines: mpsc::Sender<ChannelEvent>,
    /// The answers to path and link questions, from the threads that ask a WSL2 kernel's agent.
    answers: mpsc::UnboundedSender<PathReply>,
}

/// The answer to a path or link question (host 1.3) for the daemon connection `epoch`.
enum PathReply {
    Path(u64, PathAnswer),
    Link(u64, LinkAnswer),
}

/// What [`act`] starts kernels with besides the action.
struct Setting<'a> {
    kernel_session: KernelSessionId,
    integration_dir: Option<&'a Path>,
    senders: &'a Senders,
    /// The session's CROP endpoint, if it has one.
    crop: Option<&'a Arc<crop::Endpoint>>,
    /// The release channel of the session's daemon.
    channel: &'a str,
}

/// The engine takes a kernel that runs: how a WSL2 kernel runs goes into its hello (host 1.3),
/// and the serving of the CROP connections its agent relays is kept with the session's endpoint.
fn adopt(
    engine: &mut Engine<Screen>,
    started: &mut Kernel,
    crop_serving: &mut Option<WslCropServing>,
) {
    if let Some(wsl) = started.wsl_kernel() {
        engine.wsl_kernel(wsl);
    }
    if let Some(serving) = started.take_crop_serving() {
        *crop_serving = Some(serving);
    }
}

/// Carries out the engine's actions. A kernel that starts on a thread of its own (WSL2) is held
/// in `starting` until it has finished ([`Starting::finished`]); a terminate or kill meanwhile
/// cancels the start, and a kernel it still delivers is killed at once. A path or link question
/// for a WSL2 kernel is answered through its agent on a blocking thread, its answer handed back
/// through `senders.answers`.
fn act(
    engine: &mut Engine<Screen>,
    kernel: &mut Option<Kernel>,
    starting: &mut Option<Starting>,
    crop_serving: &mut Option<WslCropServing>,
    setting: &Setting<'_>,
) {
    let senders = setting.senders;
    while let Some(action) = engine.poll_action() {
        match action {
            Action::Spawn { launch, size } => {
                let context = SpawnContext {
                    kernel_session: setting.kernel_session,
                    integration_dir: setting.integration_dir,
                    output: senders.output.clone(),
                    events: senders.events.clone(),
                    lines: senders.lines.clone(),
                    crop: setting.crop,
                    channel: setting.channel,
                };
                match kernel::spawn(&launch, size, context) {
                    Ok(Spawned::Ready(mut started, integration)) => {
                        adopt(engine, &mut started, crop_serving);
                        *kernel = Some(*started);
                        engine.spawned(now(), integration);
                    }
                    Ok(Spawned::Starting(start)) => *starting = Some(start),
                    Err(reason) => engine.spawn_failed(reason, now()),
                }
            }
            Action::Terminate | Action::Kill if kernel.is_none() => {
                if let Some(start) = starting.as_ref() {
                    start.cancel();
                }
            }
            Action::Channel(line) => {
                if let Some(kernel) = kernel.as_ref() {
                    kernel.channel_send(line);
                }
            }
            Action::Rebind { pid } => match kernel.as_mut().map(|kernel| kernel.rebind(pid)) {
                Some(Ok((from_host, to_host))) => engine.rebind_ready(from_host, to_host),
                Some(Err(error)) => {
                    tracing::warn!(%error, pid, "the kernel channel could not be moved");
                    engine.rebind_failed();
                }
                None => engine.rebind_failed(),
            },
            Action::SwitchChannel => {
                if let Some(kernel) = kernel.as_mut() {
                    kernel.switch_channel();
                }
            }
            Action::CloseChannel => {
                if let Some(kernel) = kernel.as_mut() {
                    kernel.close_channel();
                }
            }
            Action::Write { bytes, credit } => match kernel.as_ref() {
                Some(kernel) => kernel.write(bytes, credit),
                None => {
                    if let Some(credit) = credit {
                        engine.written(credit);
                    }
                }
            },
            Action::Type(bytes) => {
                if let Some(kernel) = kernel.as_ref() {
                    kernel.type_text(bytes);
                }
            }
            Action::Resize(size) => {
                if let Some(kernel) = kernel.as_ref() {
                    kernel.resize(size);
                } else if let Some(start) = starting.as_mut() {
                    // A WSL2 kernel starting on its own thread takes the size when it is
                    // handed over. (A native kernel is taken in the same call as its spawn, so
                    // a resize after it in the queue finds it.)
                    start.resize(size);
                }
            }
            Action::Interrupt => {
                if let Some(kernel) = kernel.as_ref() {
                    kernel.interrupt();
                }
            }
            Action::Terminate => {
                if let Some(kernel) = kernel.as_ref() {
                    kernel.terminate();
                }
            }
            Action::Kill => {
                if let Some(kernel) = kernel.as_ref() {
                    kernel.kill();
                }
            }
            Action::Translate { epoch, query } => {
                match kernel.as_ref().and_then(Kernel::translator) {
                    Some(translator) => {
                        let answers = senders.answers.clone();
                        tokio::task::spawn_blocking(move || {
                            let answer = translator.translate(&query);
                            tracing::info!(
                                outcome = outcome(&answer.resolution),
                                "a path question answered through the agent"
                            );
                            let _ = answers.send(PathReply::Path(epoch, answer));
                        });
                    }
                    None => {
                        let req = query.req;
                        let answer = PathAnswer { req, resolution: Resolution::Unavailable };
                        engine.path_answered(epoch, answer);
                    }
                }
            }
            Action::Resolve { epoch, query } => {
                match kernel.as_ref().and_then(Kernel::translator) {
                    Some(translator) => {
                        let answers = senders.answers.clone();
                        tokio::task::spawn_blocking(move || {
                            let answer = translator.resolve(&query);
                            tracing::info!(
                                outcome = outcome(&answer.resolution),
                                "a link question answered through the agent"
                            );
                            let _ = answers.send(PathReply::Link(epoch, answer));
                        });
                    }
                    None => {
                        let answer =
                            LinkAnswer { req: query.req, resolution: Resolution::Unavailable };
                        engine.link_answered(epoch, answer);
                    }
                }
            }
        }
    }
}

/// How a path or link question was answered, for the log (never the path itself: it is terminal
/// output or the user's file names).
fn outcome<T>(resolution: &Resolution<T>) -> &'static str {
    match resolution {
        Resolution::Found(_) => "found",
        Resolution::None => "no form there",
        Resolution::Unavailable => "unavailable",
    }
}

/// The host's loop (see the crate documentation).
pub async fn serve(
    options: &HostOptions,
    mut shutdown: mpsc::UnboundedReceiver<()>,
) -> Result<(), HostError> {
    let kernel_session = options.kernel_session;
    let endpoint = HostEndpoint::new(kernel_session);
    let mut listener = Listener::bind_host(&endpoint).map_err(HostError::Endpoint)?;
    registry::register(&options.registry_dir, &Registration::of_this_process(kernel_session))?;
    let _registered = Registered { dir: options.registry_dir.clone(), kernel_session };
    tracing::info!(%kernel_session, channel = %options.channel, %endpoint, "session host listening");

    // The engine's timers run on this monotonic clock (spec §5.3).
    let origin = Instant::now();
    let mut engine: Engine<Screen> = Engine::new(kernel_session, options.channel.clone(), VERSION);
    if let Some(timeout) = options.hello_timeout {
        engine.set_hello_timeout(timeout);
    }
    let integration_dir = options.integration_dir();
    // The kernel session's CROP endpoint (spec §9.1, ADR-115) on a thread of its own; without
    // one the kernel gets no CROP variables.
    let (crop_tx, mut crop_rx) = mpsc::channel::<crop::Submission>(crop::QUEUED_SUBMISSIONS);
    let mut crop_endpoint = match crop::Endpoint::start(crop_tx) {
        Ok(endpoint) => Some(Arc::new(endpoint)),
        Err(error) => {
            tracing::warn!(%error, "the session has no CROP endpoint");
            None
        }
    };
    // A WSL2 kernel's relayed CROP connections, served while the endpoint is (ADR-116 §7).
    let mut crop_serving: Option<WslCropServing> = None;
    let (output_tx, output_rx) = output::output_queue();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<Event>();
    let (lines_tx, mut lines_rx) = mpsc::channel::<ChannelEvent>(CHANNEL_LINES);
    let (answers_tx, mut answers_rx) = mpsc::unbounded_channel::<PathReply>();
    let senders =
        Senders { output: output_tx, events: event_tx, lines: lines_tx, answers: answers_tx };
    let channel = options.channel.to_string();
    let mut kernel: Option<Kernel> = None;
    let mut starting: Option<Starting> = None;
    let mut pending: Option<(Vec<u8>, usize)> = None;
    let mut incoming: Option<mpsc::Receiver<(u64, Incoming)>> = None;
    let mut outgoing: Option<Outgoing> = None;
    // Every accepted connection gets the next number; `current` is the daemon connection's.
    let mut epoch = 0u64;
    let mut current = 0u64;
    let mut candidate: Option<Candidate> = None;
    let (answered_tx, mut answered_rx) = mpsc::channel::<Answered>(1);
    let mut stopping = false;
    let mut exited = false;
    let mut grace = ExitGrace::default();
    let mut accept_retry = AcceptRetry::default();
    // Where the loop's time goes (feature `profile` only, `profile`).
    let mut timer = profile::Timer::start();
    let woke = |timer: &mut profile::Timer, wake: Counter, waited: Counter| {
        timer.lap(waited);
        profile::add(wake, 1);
    };

    // A turn's work, from what woke the loop to its next wait (`profile`: the longest turn).
    let mut work = 0;
    loop {
        profile::add(Counter::Turns, 1);
        // Output taken now may produce replies and lines; actions run right after it. At most
        // `FEED_BYTES` per turn.
        let mut fed = false;
        if let Some((bytes, offset)) = pending.as_mut() {
            if *offset < bytes.len() && engine.wants_pty_output() {
                let end = bytes.len().min(*offset + FEED_BYTES);
                *offset += engine.pty_output(&bytes[*offset..end], now());
                fed = true;
            }
            if *offset == bytes.len() {
                pending = None;
            }
        }
        work += timer.lap(Counter::FeedNs);
        let setting = Setting {
            kernel_session,
            integration_dir: integration_dir.as_deref(),
            senders: &senders,
            crop: crop_endpoint.as_ref(),
            channel: &channel,
        };
        act(&mut engine, &mut kernel, &mut starting, &mut crop_serving, &setting);
        engine.tick(origin.elapsed());
        // Timers may have produced actions (a fallback closes the channel).
        act(&mut engine, &mut kernel, &mut starting, &mut crop_serving, &setting);
        work += timer.lap(Counter::ActNs);
        if let Some(outgoing) = &outgoing {
            while engine.has_message() {
                let Ok(permit) = outgoing.sender.try_reserve() else { break };
                if let Some(frame) = engine.poll_message() {
                    permit.send(frame);
                }
            }
        }
        work += timer.lap(Counter::QueueNs);
        profile::max(Counter::TurnMaxNs, work);
        if fed {
            profile::max(Counter::FeedTurnMaxNs, work);
        }
        if engine.is_done() || (stopping && (exited || (kernel.is_none() && starting.is_none()))) {
            break;
        }
        // The end of the session invalidates its token (spec §9.1): the endpoint closes, and
        // with it the serving of a WSL2 agent's relayed connections.
        if crop_endpoint.is_some() && engine.kernel() == KernelPhase::Ended {
            crop_serving = None;
            crop_endpoint = None;
        }
        let crop_takes = engine.crop_gate() != CropGate::Wait;
        let screen_due = engine.next_deadline().map(|after| origin + after);
        let take_output = pending.is_none() && engine.wants_pty_output();
        let feed_more = pending.is_some() && engine.wants_pty_output();
        let output_cut = grace.deadline(Instant::now(), engine.wants_pty_output());
        let can_send = outgoing.is_some() && engine.has_message();
        tokio::select! {
            accepted = listener.accept(), if accept_retry.paused_until.is_none() => {
                woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs);
                match accepted {
                    Ok(connection) => {
                        accept_retry.succeeded();
                        epoch += 1;
                        tracing::info!(peer_pid = ?connection.peer_pid(), "a new connection");
                        let hello = engine.hello();
                        let greeting = greet(connection, hello, epoch, answered_tx.clone());
                        // Replaces a connection that has not answered yet, never the daemon's.
                        candidate = Some(Candidate { epoch, task: tokio::spawn(greeting) });
                    }
                    Err(error) => {
                        let pause = accept_retry.failed(Instant::now());
                        tracing::warn!(%error, ?pause, "accepting a connection failed");
                    }
                }
            },
            () = sleep_until(accept_retry.paused_until) => {
                woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs);
                accept_retry.resume();
            },
            Some(answered) = answered_rx.recv() => {
                woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs);
                if candidate.as_ref().is_some_and(|waiting| waiting.epoch == answered.epoch) {
                    candidate = None;
                    let Answered { epoch: accepted, answer, reader, write } = answered;
                    match engine.hello_answered(answer) {
                        Ok(()) => {
                            tracing::info!("a daemon connected");
                            let (receiver, sender) = start_link(reader, write, accepted);
                            current = accepted;
                            // Closes the connection of the daemon that is replaced, if any.
                            (incoming, outgoing) = (Some(receiver), Some(sender));
                        }
                        Err(error) => tracing::warn!(
                            %error,
                            "refused a new connection; the connected daemon, if any, keeps the \
                             session"
                        ),
                    }
                }
            },
            received = receive(&mut incoming) => {
                woke(&mut timer, Counter::WakeDaemon, Counter::WaitDaemonNs);
                match received {
                    Some((from, Incoming::Message(message, len))) if from == current => {
                        if let Err(error) = engine.receive(message, len, now()) {
                            tracing::warn!(%error, "the daemon broke the protocol; disconnecting");
                            (incoming, outgoing) = (None, None);
                            engine.disconnected();
                        }
                    }
                    Some((from, Incoming::Closed)) if from == current => {
                        tracing::info!("the daemon disconnected");
                        (incoming, outgoing) = (None, None);
                        engine.disconnected();
                    }
                    Some(_) => {}
                    None => {
                        (incoming, outgoing) = (None, None);
                        engine.disconnected();
                    }
                }
            },
            permit = reserve(outgoing.as_ref().map(|link| link.sender.clone())), if can_send => {
                woke(&mut timer, Counter::WakeRoom, Counter::WaitRoomNs);
                if let (Some(permit), Some(frame)) = (permit, engine.poll_message()) {
                    permit.send(frame);
                }
            },
            // A kernel that is starting is not the loop's yet: its output, lines, and events
            // wait until its start has finished, so that none comes ahead of it.
            // Every byte that waits is taken at once: consecutive reads become one piece.
            () = output_rx.ready(), if take_output && starting.is_none() => {
                woke(&mut timer, Counter::WakeChunk, Counter::WaitChunkNs);
                match output_rx.try_take() {
                    Some(Output::TransportStart(bytes)) => engine.transport_start(&bytes),
                    Some(Output::Bytes(bytes)) => pending = Some((bytes, 0)),
                    Some(Output::End) => {
                        grace.stop();
                        engine.pty_closed(now());
                    }
                    None => {}
                }
            },
            Some(line) = lines_rx.recv(), if starting.is_none() => {
                woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs);
                match line {
                    ChannelEvent::Line(_, line) => engine.channel_line(line),
                    ChannelEvent::Closed(generation) => {
                        // Only the newest channel's end counts: the first one of a kernel that
                        // moved to a second one ends by design (K-0 `rebind`).
                        let newest = kernel.as_ref().and_then(Kernel::channel_generation);
                        if newest == Some(generation) {
                            engine.channel_closed();
                        }
                    }
                }
            },
            Some(event) = event_rx.recv(), if starting.is_none() => {
                woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs);
                match event {
                    Event::Written(credit) => engine.written(credit),
                    Event::Exited(exit) => {
                        exited = true;
                        // A WSL2 kernel whose agent went away without an exit report is lost
                        // (spec §6.8 "WSL VM shutdown"), not ended.
                        match kernel.as_ref().and_then(Kernel::lost) {
                            Some(reason) => {
                                tracing::info!(?reason, "the kernel was lost");
                                engine.kernel_lost(reason, now());
                            }
                            None => {
                                tracing::info!(?exit, "the kernel exited");
                                engine.kernel_exited(exit, now());
                            }
                        }
                        // Ends the output stream of an exited kernel (Windows: closes the
                        // pseudoconsole; POSIX: hangs up what is left of its process group).
                        if let Some(kernel) = kernel.as_ref() {
                            kernel.terminate();
                        }
                        grace.start();
                    }
                }
            },
            // A start that was cancelled (a terminate or kill, or the stop) delivers its kernel
            // killed: its exit then ends the session as any kernel's does.
            result = finished(&mut starting), if starting.is_some() => {
                woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs);
                starting = None;
                match result {
                    Ok((mut started, integration)) => {
                        adopt(&mut engine, &mut started, &mut crop_serving);
                        kernel = Some(started);
                        engine.spawned(now(), integration);
                    }
                    Err(reason) => engine.spawn_failed(reason, now()),
                }
            },
            Some(reply) = answers_rx.recv() => {
                woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs);
                match reply {
                    PathReply::Path(epoch, answer) => engine.path_answered(epoch, answer),
                    PathReply::Link(epoch, answer) => engine.link_answered(epoch, answer),
                }
            },
            Some(submission) = crop_rx.recv(), if crop_takes => {
                woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs);
                let taken = engine.crop(submission.message, now());
                let _ = submission.reply.send(taken);
            },
            // The rest of the piece taken, a part per turn: `yield_now` is not ready when it is
            // first polled, so a branch that is ready already goes first.
            () = tokio::task::yield_now(), if feed_more => {
                woke(&mut timer, Counter::WakeChunk, Counter::WaitChunkNs);
            },
            () = sleep_until(screen_due) => woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs),
            () = sleep_until(output_cut) => {
                woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs);
                tracing::warn!(
                    grace = ?EXIT_GRACE,
                    "the kernel exited and its terminal stays open (a process outside its \
                     process group holds it); ending its containment and its output"
                );
                grace.stop();
                if let Some(kernel) = kernel.as_ref() {
                    kernel.kill();
                }
                pending = None;
                engine.pty_closed(now());
            },
            Some(()) = shutdown.recv(), if !stopping => {
                woke(&mut timer, Counter::WakeOther, Counter::WaitOtherNs);
                tracing::info!("asked to stop; ending the kernel");
                stopping = true;
                if let Some(kernel) = kernel.as_ref() {
                    kernel.kill();
                }
                if let Some(start) = starting.as_ref() {
                    start.cancel();
                }
            },
        }
        work = timer.lap(Counter::BranchNs);
    }
    profile::log();
    tracing::info!(done = engine.is_done(), "session host exiting");
    drop((crop_serving, crop_endpoint, candidate, incoming, listener, kernel, starting));
    if let Some(outgoing) = outgoing {
        outgoing.finish().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt as _;

    use super::*;

    /// When the host exits, every frame already queued for its daemon reaches the transport,
    /// each whole (`Outgoing::finish`), although the daemon reads only after the host has
    /// stopped: here 16 frames of 64 KiB, more than the transport holds while nobody reads.
    #[tokio::test]
    async fn at_exit_the_frames_queued_for_the_daemon_are_written_whole() {
        const FRAMES: usize = OUTGOING_MESSAGES;
        const FRAME_LEN: usize = 64 * 1024;
        let endpoint = HostEndpoint::new(KernelSessionId::new());
        let mut listener = Listener::bind_host(&endpoint).unwrap();
        let mut daemon = console_platform::ipc::connect_host(&endpoint).await.unwrap();
        let (read, write) = tokio::io::split(listener.accept().await.unwrap());
        let (_incoming, outgoing) = start_link(FrameReader::new(read, codec()), write, 1);
        for n in 0..FRAMES {
            let byte = u8::try_from(n).unwrap();
            outgoing.sender.send(Frame::from(vec![byte; FRAME_LEN])).await.unwrap();
        }
        // The daemon reads only after the host has started to exit, until the connection ends
        // (a named pipe whose server end is closed reads as a broken pipe).
        let reader = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let (mut received, mut buf) = (Vec::new(), vec![0u8; FRAME_LEN]);
            loop {
                match daemon.read(&mut buf).await {
                    Ok(0) => return received,
                    Ok(n) => received.extend_from_slice(&buf[..n]),
                    Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                        return received;
                    }
                    Err(error) => panic!("reading: {error}"),
                }
            }
        });
        outgoing.finish().await;
        let received = reader.await.unwrap();
        assert_eq!(received.len(), FRAMES * FRAME_LEN, "every queued frame arrives");
        for (n, frame) in received.chunks(FRAME_LEN).enumerate() {
            assert!(frame.iter().all(|byte| usize::from(*byte) == n), "frame {n} whole, in order");
        }
    }

    /// Spec §6.7: an exited kernel's output gets five seconds of the host's attention; time in
    /// which the host takes no output (no daemon reads) does not count, so output waiting for a
    /// daemon is never cut off.
    #[test]
    fn the_exit_grace_counts_only_time_in_which_output_is_taken() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut grace = ExitGrace::default();
        assert_eq!(grace.deadline(at(0), true), None, "no grace before the kernel exits");
        grace.start();
        assert_eq!(grace.deadline(at(0), true), Some(at(0) + EXIT_GRACE));
        assert_eq!(grace.deadline(at(1_000), true), Some(at(0) + EXIT_GRACE), "unchanged");
        // Two seconds taken, then the daemon goes away for a minute.
        assert_eq!(grace.deadline(at(2_000), false), None);
        assert_eq!(grace.deadline(at(62_000), false), None, "not counted while nothing is taken");
        // Output is taken again: three seconds are left.
        assert_eq!(grace.deadline(at(62_000), true), Some(at(65_000)));
        // A second exit report changes nothing; the end of the output stops it.
        grace.start();
        assert_eq!(grace.deadline(at(63_000), true), Some(at(65_000)));
        grace.stop();
        assert_eq!(grace.deadline(at(70_000), true), None);
    }

    /// A persistent failure to accept does not spin the loop: the pauses double up to a
    /// second, and a success starts over.
    #[test]
    fn failed_accepts_back_off_and_a_success_starts_over() {
        let now = Instant::now();
        let mut retry = AcceptRetry::default();
        let pauses: Vec<Duration> = (0..10).map(|_| retry.failed(now)).collect();
        assert_eq!(pauses[0], ACCEPT_RETRY_MIN);
        assert!(pauses.windows(2).all(|pair| pair[1] == (pair[0] * 2).min(ACCEPT_RETRY_MAX)));
        assert_eq!(pauses[9], ACCEPT_RETRY_MAX);
        assert_eq!(retry.paused_until, Some(now + ACCEPT_RETRY_MAX));
        retry.resume();
        assert_eq!(retry.paused_until, None);
        retry.succeeded();
        assert_eq!(retry.failed(now), ACCEPT_RETRY_MIN);
    }
}
