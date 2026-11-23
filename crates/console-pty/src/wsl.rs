//! The WSL2 pseudoterminal backend: a session host's side of protocol A-1 (spec §6.10, §7.1
//! "Session host ↔ WSL agent", D-12; ADR-116).
//!
//! The pseudoterminal is a real Linux one, allocated by `console-wsl-agent` inside the
//! distribution; this module talks to the agent over a child process's standard streams: on
//! Windows `wsl.exe --distribution <name> --exec /bin/sh -c <start> …` ([`launch`]), in tests on
//! Linux the agent itself. Nothing listens, and nothing here is specific to one operating
//! system.
//!
//! * [`Agent::start_verified`] runs the start of `console_wsl::install`: it reads the installed
//!   copy the start streams, hashes it, answers `go` only for a byte-exact copy, and then waits
//!   for the agent's `Hello` on the same pipes. [`Agent::start`] starts a process that speaks
//!   A-1 at once (tests).
//! * [`Agent::spawn`] starts the kernel and returns a [`WslSession`]: the same operations a
//!   native [`crate::Pty`] has ([`WslPty`]), a blocking reader and writer of the terminal, the
//!   kernel channel's two ends, and, when the session has a CROP token, the CROP relay.
//!
//! **Nothing waits for the agent but two threads of its own.** One thread reads the agent's
//! frames and sorts them into per-stream buffers; each holds at most its A-1 window, because the
//! agent sends no more without credit. One thread writes every frame to the agent from a queue:
//! credit is summed per stream rather than queued, data is bounded by the agent's windows and
//! merged per stream, and control frames are at most [`MAX_CONTROL_FRAMES`] (more means the
//! agent reads nothing: it is ended). So resize, interrupt, terminate, kill, and the terminal's
//! reader never block on the pipe, whatever the agent does. A terminate or kill that is not
//! written within [`SIGNAL_DEADLINE`], or a kill after which no exit arrives within
//! [`KILL_DEADLINE`] (whatever became of its write), ends the agent's process (`wsl.exe`), and
//! with it the session.
//!
//! **The end.** The agent reports the kernel's exit status (`Exited`). If its stream ends
//! without one, the agent is gone (the WSL VM stopped, `wsl --shutdown`, a crash):
//! [`AgentEnd::Lost`], which the session host reports as `Lost(WslStopped)` (spec §6.8 "WSL VM
//! shutdown", §6.10). A protocol violation, or a write to the agent that fails, is
//! [`AgentEnd::Broken`]; a process ended for an unanswered terminate or kill is
//! [`AgentEnd::Killed`]. Dropping the [`WslPty`] ends the child process first; the agent sees
//! the end of its input and kills the kernel's process group.

#[path = "wsl_launch.rs"]
pub mod launch;

/// Protocol A-1 and the install logic, for the session host and its tests.
pub use console_wsl::install::fallback_args;

/// What the session host's live WSL2 tests need of the install logic: the start's arguments
/// and its exit status for root.
pub mod install {
    pub use console_wsl::install::{EXIT_ROOT, start_args};
}
pub use console_wsl::protocol;
pub use console_wsl::{
    AgentArch, AgentBinary, CheckOutcome, FallbackReason, WslTarget, validate_distro_name,
};

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{self, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use console_domain::ExitStatus;
use console_wsl::CheckReader;
use console_wsl::install::{GO, NO_GO};
use console_wsl::protocol::{
    A1Error, AGENT_PREAMBLE, CreditWindow, Direction, HOST_PREAMBLE, Hello, Inflow,
    MAX_CROP_CONNECTIONS, MAX_DATA, MAX_TRANSLATIONS, Refusal, Signal, Spawn, SpawnFailure, Stream,
    ToAgent, ToHost, Translation, VERSION, build_id, read_preamble,
};

/// The most of the agent's standard error kept for the log; the rest is read and dropped.
const MAX_STDERR: usize = 4096;

/// Control frames (everything but data and credit) that may wait for the agent to read them.
/// More means the agent reads nothing at all: it is ended.
pub const MAX_CONTROL_FRAMES: usize = 256;

/// How long a terminate or kill may wait to reach the agent before the host ends the agent's
/// process itself.
pub const SIGNAL_DEADLINE: Duration = Duration::from_secs(3);

/// How long after a kill was queued the kernel's exit may take before the host ends the agent's
/// process itself, whether or not the kill was written.
pub const KILL_DEADLINE: Duration = Duration::from_secs(5);

/// Producer events that may wait for the session host's CROP endpoint. Data events of one
/// connection are merged, so a well-behaved agent never comes near it; beyond it the agent
/// broke the protocol.
pub const MAX_CROP_EVENTS: usize = 4 * MAX_CROP_CONNECTIONS;

/// How long the host waits for the start to exit once it said all it says, to read its status.
const EXIT_WAIT: Duration = Duration::from_secs(5);

/// A process that speaks A-1 on its standard streams: what [`Agent::start`] starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCommand {
    /// Absolute path of the program (`wsl.exe`, or the agent itself).
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// Its **complete** environment.
    pub env: Vec<(OsString, OsString)>,
}

impl AgentCommand {
    /// The `std::process::Command`: arguments one by one, the given environment only, all three
    /// standard streams pipes, and on Windows no console window (the session host has no
    /// console, and `wsl.exe` is a console program).
    #[must_use]
    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args).env_clear().envs(self.env.iter().map(|(n, v)| (n, v)));
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        no_window(&mut command);
        command
    }
}

/// Starts `command` without a console window of its own (Windows); nothing elsewhere.
pub(crate) fn no_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

/// Why the agent could not be used.
#[derive(Debug, thiserror::Error)]
pub enum WslError {
    /// The process could not be started.
    #[error("the agent could not be started: {0}")]
    Start(#[source] io::Error),
    /// The agent did not answer in time.
    #[error("the agent did not answer in time")]
    Timeout,
    /// The agent refused to serve (spec §6.10: never as root).
    #[error("the agent refused to serve: {0:?}")]
    Refused(Refusal),
    /// The agent is of another A-1 revision or build than this host.
    #[error("the agent is of another build: {0}")]
    OtherBuild(String),
    /// The agent says it runs as root, or as another user than the start reported.
    #[error("the agent runs as user {found}, not as {expected:?}")]
    WrongUser {
        /// The user ID the start reported, if it was verified.
        expected: Option<u32>,
        /// The user ID of the hello.
        found: u32,
    },
    /// The agent could not start the kernel.
    #[error("the agent could not start the kernel: {0:?}")]
    SpawnFailed(SpawnFailure),
    /// The agent's stream ended or broke the protocol.
    #[error("the agent is gone: {0}")]
    Gone(String),
    /// Too many questions are in flight ([`MAX_TRANSLATIONS`]).
    #[error("too many questions in flight")]
    Busy,
    /// The start was cancelled ([`Cancel`]).
    #[error("the start was cancelled")]
    Cancelled,
}

/// Why [`Agent::start_verified`] did not give an agent.
#[derive(Debug)]
pub enum StartError {
    /// The start did not verify the installed copy, and nothing ran: install it (for
    /// [`CheckOutcome::Install`]) or fall back.
    NotVerified(CheckOutcome),
    /// The verified agent did not complete its hello.
    Agent(WslError),
}

/// How the kernel of a WSL2 session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentEnd {
    /// The agent reported the kernel's exit status.
    Exited(ExitStatus),
    /// The agent's stream ended without an exit report: the WSL VM stopped, or the agent died
    /// (spec §6.8, §6.10: `Lost(WslStopped)`).
    Lost,
    /// The agent broke protocol A-1, or the host could not write to it; the host ended it.
    Broken,
    /// The host ended the agent's process: a terminate or kill did not reach it within
    /// [`SIGNAL_DEADLINE`], no exit came within [`KILL_DEADLINE`] of a kill, or the session was
    /// dropped.
    Killed,
}

/// What a producer connection relayed by the agent did ([`CropRelay::next_event`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CropEvent {
    /// A producer connected and presented the session's token (the agent checked it).
    Open {
        /// The connection.
        conn: u32,
        /// Its process ID in the distribution, when known.
        pid: Option<u32>,
    },
    /// Bytes from the producer.
    Data {
        /// The connection.
        conn: u32,
        /// The bytes.
        data: Vec<u8>,
    },
    /// The producer closed its connection; release it with [`CropRelay::close`].
    Closed {
        /// The connection.
        conn: u32,
    },
}

/// Cancels a start in progress: the process it waits for is ended, and the start returns
/// [`WslError::Cancelled`]. Cheap to clone; every clone cancels the same start.
#[derive(Clone, Default)]
pub struct Cancel {
    inner: Arc<Mutex<CancelState>>,
}

#[derive(Default)]
struct CancelState {
    cancelled: bool,
    hook: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for Cancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cancel").field("cancelled", &self.is_cancelled()).finish()
    }
}

impl Cancel {
    /// A start that is not cancelled.
    #[must_use]
    pub fn new() -> Cancel {
        Cancel::default()
    }

    fn lock(&self) -> MutexGuard<'_, CancelState> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Cancels: ends the process the start waits for, now or as soon as there is one.
    pub fn cancel(&self) {
        let hook = {
            let mut state = self.lock();
            state.cancelled = true;
            state.hook.take()
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Whether [`cancel`](Self::cancel) was called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    /// Ends `agent` when this is cancelled (at once, if it already is), until
    /// [`disarm`](Self::disarm).
    pub fn arm(&self, agent: &Agent) {
        self.arm_inner(&agent.inner);
    }

    fn arm_inner(&self, inner: &Arc<Inner>) {
        let weak: Weak<Inner> = Arc::downgrade(inner);
        let hook = Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.end(End::Killed);
            }
        });
        let run_now = {
            let mut state = self.lock();
            if state.cancelled {
                Some(hook)
            } else {
                state.hook = Some(hook);
                None
            }
        };
        if let Some(hook) = run_now {
            hook();
        }
    }

    /// Stops ending anything on [`cancel`](Self::cancel).
    pub fn disarm(&self) {
        self.lock().hook = None;
    }
}

/// How the agent's stream ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    /// It ended by itself.
    Stream,
    /// The agent broke the protocol or could not be written to (logged).
    Broken(String),
    /// The host ended its process.
    Killed,
}

/// One stream from the agent: what arrived and was not taken yet.
#[derive(Debug)]
struct Incoming {
    buffer: VecDeque<u8>,
    inflow: Inflow,
    ended: bool,
}

impl Incoming {
    fn new(window: u32) -> Incoming {
        Incoming { buffer: VecDeque::new(), inflow: Inflow::new(window), ended: false }
    }
}

/// A producer connection as the host sees it.
#[derive(Debug)]
struct CropConn {
    inflow: Inflow,
    send: CreditWindow,
    /// The agent said the producer closed it: nothing more may come.
    closed_by_agent: bool,
}

/// Where a verified start is ([`Agent::start_verified`]).
#[derive(Debug, Default)]
enum Gate {
    /// No gate: the process speaks A-1 at once.
    #[default]
    None,
    /// Reading the installed copy.
    Reading,
    /// The output decided (the start waits for its answer).
    Decided(Box<CheckReader>),
    /// The start ended by itself before it decided.
    Ended(Box<CheckReader>),
    /// The answer was given: `go` (`true`) or not.
    Answered(bool),
}

#[derive(Debug, Default)]
struct State {
    gate: Gate,
    hello: Option<Hello>,
    refused: Option<Refusal>,
    spawned: Option<Result<u32, SpawnFailure>>,
    pty: Option<Incoming>,
    channel: Option<Incoming>,
    send_pty: Option<CreditWindow>,
    send_channel: Option<CreditWindow>,
    /// The session has a CROP token and a consumer for its connections.
    crop_enabled: bool,
    crop: HashMap<u32, CropConn>,
    /// The highest connection number the agent opened (numbers are never reused).
    crop_highest: u32,
    crop_events: VecDeque<CropEvent>,
    exit: Option<ExitStatus>,
    gone: Option<End>,
    translations: HashMap<u32, Option<Translation>>,
    next_req: u32,
    high_water: usize,
}

/// A frame for the writer.
#[derive(Debug)]
enum Item {
    /// Bytes as they are (`go`, the host's preamble).
    Raw(Vec<u8>),
    /// A frame.
    Frame(ToAgent),
}

impl Item {
    fn is_control(&self) -> bool {
        !matches!(
            self,
            Item::Frame(ToAgent::PtyInput(_) | ToAgent::ChannelInput(_) | ToAgent::CropData { .. })
        )
    }
}

/// What waits for the writer thread.
#[derive(Debug, Default)]
struct Outbox {
    items: VecDeque<Item>,
    /// Credit to return, summed per stream.
    credit: HashMap<Stream, u32>,
    /// Control items queued.
    control: usize,
    /// Items queued and written so far, to see whether one was written.
    queued: u64,
    written: u64,
    closed: bool,
}

/// What every handle of one agent shares.
struct Inner {
    state: Mutex<State>,
    changed: Condvar,
    outbox: Mutex<Outbox>,
    outbox_changed: Condvar,
    child: Mutex<Option<Child>>,
    /// A terminate is being watched ([`SIGNAL_DEADLINE`]).
    watching_terminate: AtomicBool,
    /// A kill is being watched ([`SIGNAL_DEADLINE`], [`KILL_DEADLINE`]).
    watching_kill: AtomicBool,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Waits for the next change.
    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits for the next change until `deadline`; `None` when it has passed.
    fn wait_until<'a>(
        &self,
        state: MutexGuard<'a, State>,
        deadline: Instant,
    ) -> Option<MutexGuard<'a, State>> {
        let left = deadline.checked_duration_since(Instant::now())?;
        let (state, _) = self
            .changed
            .wait_timeout(state, left)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(state)
    }

    /// Queues `item` for the writer; never waits. Credit-bounded data is always taken; a
    /// control item beyond [`MAX_CONTROL_FRAMES`] means the agent reads nothing, and ends it.
    fn queue(&self, item: Item) -> Result<u64, WslError> {
        let mut outbox = lock(&self.outbox);
        if outbox.closed {
            return Err(WslError::Gone("the agent's input is closed".into()));
        }
        let control = item.is_control();
        if control && outbox.control >= MAX_CONTROL_FRAMES {
            drop(outbox);
            tracing::warn!("the WSL agent reads none of its input; ending it");
            self.end(End::Broken("the agent reads none of its input".into()));
            return Err(WslError::Gone("the agent reads none of its input".into()));
        }
        // Data of one stream right after more data of it is merged: small writes do not make
        // many frames.
        if let Item::Frame(frame) = &item
            && let Some(Item::Frame(last)) = outbox.items.back_mut()
            && merge(last, frame)
        {
            self.outbox_changed.notify_all();
            return Ok(outbox.queued);
        }
        // An interrupt while one waits is merged into it.
        if let Item::Frame(ToAgent::Signal(Signal::Interrupt)) = item
            && outbox
                .items
                .iter()
                .any(|waiting| matches!(waiting, Item::Frame(ToAgent::Signal(Signal::Interrupt))))
        {
            return Ok(outbox.queued);
        }
        // A resize replaces one still waiting.
        if let Item::Frame(ToAgent::Resize { .. }) = item
            && let Some(waiting) = outbox
                .items
                .iter_mut()
                .find(|waiting| matches!(waiting, Item::Frame(ToAgent::Resize { .. })))
        {
            *waiting = item;
            self.outbox_changed.notify_all();
            return Ok(outbox.queued);
        }
        if control {
            outbox.control += 1;
        }
        outbox.items.push_back(item);
        outbox.queued += 1;
        let sequence = outbox.queued;
        drop(outbox);
        self.outbox_changed.notify_all();
        Ok(sequence)
    }

    /// Queues a frame.
    fn send(&self, message: ToAgent) -> Result<u64, WslError> {
        self.queue(Item::Frame(message))
    }

    /// Adds credit for `stream`; the writer sends it. Never waits.
    fn credit(&self, stream: Stream, bytes: u32) {
        let mut outbox = lock(&self.outbox);
        if outbox.closed {
            return;
        }
        let total = outbox.credit.entry(stream).or_insert(0);
        *total = total.saturating_add(bytes);
        drop(outbox);
        self.outbox_changed.notify_all();
    }

    /// Queues `signal`. A thread watches a terminate or kill: one not written within
    /// [`SIGNAL_DEADLINE`], or a kill whose kernel exit has not arrived within [`KILL_DEADLINE`],
    /// ends the agent's process. Terminates and kills are watched separately, so a kill while a
    /// terminate is watched is watched too; a later one of a kind already watched is covered by
    /// the earlier one's deadlines.
    fn signal(self: &Arc<Self>, signal: Signal) -> Result<(), WslError> {
        let sequence = self.send(ToAgent::Signal(signal))?;
        let kill = match signal {
            Signal::Interrupt => return Ok(()),
            Signal::Terminate => false,
            Signal::Kill => true,
        };
        if self.watching(kill).swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let queued = Instant::now();
        let watched = Arc::downgrade(self);
        let started = std::thread::Builder::new().name("wsl-signal".into()).spawn(move || {
            let Some(inner) = watched.upgrade() else { return };
            let reached = inner.written_by(sequence, queued + SIGNAL_DEADLINE);
            let ended = reached && (!kill || inner.exited_by(queued + KILL_DEADLINE));
            if !ended && inner.lock().gone.is_none() {
                if reached {
                    tracing::warn!("no exit within the kill deadline; ending the WSL agent");
                } else {
                    tracing::warn!("a terminate or kill did not reach the WSL agent; ending it");
                }
                inner.end(End::Killed);
            }
            inner.watching(kill).store(false, Ordering::SeqCst);
        });
        if started.is_err() {
            // Without a watcher the agent is ended at once rather than never.
            self.watching(kill).store(false, Ordering::SeqCst);
            self.end(End::Killed);
        }
        Ok(())
    }

    fn watching(&self, kill: bool) -> &AtomicBool {
        if kill { &self.watching_kill } else { &self.watching_terminate }
    }

    /// Whether the writer wrote item `sequence` by `deadline` (`false` once the input closed
    /// without it).
    fn written_by(&self, sequence: u64, deadline: Instant) -> bool {
        let mut outbox = lock(&self.outbox);
        while outbox.written < sequence && !outbox.closed {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
            outbox = self
                .outbox_changed
                .wait_timeout(outbox, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        outbox.written >= sequence
    }

    /// Whether the kernel's exit arrived, or the agent's stream ended, by `deadline`.
    fn exited_by(&self, deadline: Instant) -> bool {
        let mut state = self.lock();
        loop {
            if state.exit.is_some() || state.gone.is_some() {
                return true;
            }
            match self.wait_until(state, deadline) {
                Some(next) => state = next,
                None => return false,
            }
        }
    }

    /// The agent's stream ended (`end`, unless an earlier end is known).
    fn ended(&self, end: End) {
        let mut state = self.lock();
        if state.gone.is_none() {
            if let End::Broken(reason) = &end {
                tracing::warn!(%reason, "the WSL agent session is broken");
            }
            state.gone = Some(end);
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Ends the agent. The end is recorded and the writer's queue closed first (neither waits
    /// on the agent), so that what the kill causes (the writer's failed write, the end of the
    /// agent's stream) is not taken for a broken or lost agent; then the child process is
    /// killed, before anything could wait on its pipes. The process is reaped on a thread of its
    /// own.
    fn end(&self, end: End) {
        self.ended(end);
        {
            let mut outbox = lock(&self.outbox);
            outbox.closed = true;
            outbox.items.clear();
            outbox.credit.clear();
        }
        self.outbox_changed.notify_all();
        let child = lock(&self.child).take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let reap = std::thread::Builder::new().name("wsl-reap".into()).spawn(move || {
                let _ = child.wait();
            });
            if let Err(error) = reap {
                tracing::debug!(%error, "no thread to reap the agent's process");
            }
        }
    }

    /// The exit code of the child, waiting up to `timeout` for it to end.
    fn exit_code(&self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let mut child = lock(&self.child);
                let child = child.as_mut()?;
                if let Ok(Some(status)) = child.try_wait() {
                    return status.code();
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Sorts one frame from the agent into the state. An error ends the session.
    fn receive(&self, message: ToHost) -> Result<(), A1Error> {
        let mut state = self.lock();
        match message {
            ToHost::Hello(hello) if state.hello.is_none() => state.hello = Some(hello),
            ToHost::Refused(refusal) => state.refused = Some(refusal),
            ToHost::Spawned { pid } if state.spawned.is_none() => {
                state.spawned = Some(Ok(pid));
            }
            ToHost::SpawnFailed(failure) if state.spawned.is_none() => {
                state.spawned = Some(Err(failure));
            }
            ToHost::PtyOutput(data) => {
                let pty = state.pty.as_mut().ok_or(A1Error::Violation("output before spawn"))?;
                pty.inflow.received(data.len())?;
                pty.buffer.extend(data);
                let buffered = pty.buffer.len();
                state.high_water = state.high_water.max(buffered);
            }
            ToHost::PtyEnd => {
                let pty = state.pty.as_mut().ok_or(A1Error::Violation("output before spawn"))?;
                pty.ended = true;
            }
            ToHost::ChannelOutput(data) => {
                let channel =
                    state.channel.as_mut().ok_or(A1Error::Violation("channel without channel"))?;
                channel.inflow.received(data.len())?;
                channel.buffer.extend(data);
            }
            ToHost::ChannelEnd => {
                let channel =
                    state.channel.as_mut().ok_or(A1Error::Violation("channel without channel"))?;
                channel.ended = true;
            }
            ToHost::Exited(status) if state.exit.is_none() => state.exit = Some(status),
            ToHost::Credit { stream, bytes } => {
                let window = match stream {
                    Stream::Pty => state.send_pty.as_mut(),
                    Stream::Channel => state.send_channel.as_mut(),
                    Stream::Crop(conn) => state.crop.get_mut(&conn).map(|conn| &mut conn.send),
                };
                match (window, stream) {
                    (Some(window), _) => window.grant(bytes)?,
                    // Crossed a close of the channel or of a connection by the host.
                    (None, Stream::Channel | Stream::Crop(_)) => {}
                    (None, Stream::Pty) => {
                        return Err(A1Error::Violation("credit before the spawn"));
                    }
                }
            }
            ToHost::CropOpen { conn, pid } => {
                if !state.crop_enabled {
                    return Err(A1Error::Violation("a CROP connection without CROP"));
                }
                if conn <= state.crop_highest || state.crop.len() >= MAX_CROP_CONNECTIONS {
                    return Err(A1Error::Violation("a CROP connection out of order or too many"));
                }
                state.crop_highest = conn;
                let stream = Stream::Crop(conn);
                state.crop.insert(
                    conn,
                    CropConn {
                        inflow: Inflow::new(stream.window(true)),
                        send: CreditWindow::new(stream.window(false)),
                        closed_by_agent: false,
                    },
                );
                push_crop(&mut state, CropEvent::Open { conn, pid })?;
            }
            ToHost::CropData { conn, data } => {
                // A number the agent opened that the host released already: the frame crossed
                // the host's close, and is dropped.
                let released = state.crop_enabled && conn <= state.crop_highest;
                match state.crop.get_mut(&conn) {
                    Some(open) if open.closed_by_agent => {
                        return Err(A1Error::Violation("CROP data after its close"));
                    }
                    Some(open) => {
                        open.inflow.received(data.len())?;
                        push_crop(&mut state, CropEvent::Data { conn, data })?;
                    }
                    None if released => {}
                    None => return Err(A1Error::Violation("CROP data of no connection")),
                }
            }
            ToHost::CropClose { conn } => {
                let released = state.crop_enabled && conn <= state.crop_highest;
                match state.crop.get_mut(&conn) {
                    Some(open) if open.closed_by_agent => {
                        return Err(A1Error::Violation("a second CROP close"));
                    }
                    Some(open) => {
                        open.closed_by_agent = true;
                        push_crop(&mut state, CropEvent::Closed { conn })?;
                    }
                    None if released => {}
                    None => return Err(A1Error::Violation("a CROP close of no connection")),
                }
            }
            ToHost::Translated { req, result } => {
                // An answer nobody waits for any more is dropped.
                if let Some(slot) = state.translations.get_mut(&req) {
                    *slot = Some(result);
                }
            }
            ToHost::Hello(_)
            | ToHost::Spawned { .. }
            | ToHost::SpawnFailed(_)
            | ToHost::Exited(_) => {
                return Err(A1Error::Violation("a message the agent sends once, again"));
            }
        }
        drop(state);
        self.changed.notify_all();
        Ok(())
    }

    /// Reads up to `buf.len()` bytes of an incoming stream, waiting while it is empty; `Ok(0)`
    /// at its end or when the agent is gone. The credit goes back through the writer.
    fn read(&self, channel: bool, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.lock();
        loop {
            let gone = state.gone.is_some();
            let incoming = if channel { state.channel.as_mut() } else { state.pty.as_mut() };
            let Some(incoming) = incoming else { return Ok(0) };
            if !incoming.buffer.is_empty() {
                let len = buf.len().min(incoming.buffer.len());
                for (slot, byte) in buf.iter_mut().zip(incoming.buffer.drain(..len)) {
                    *slot = byte;
                }
                let credit = incoming.inflow.consumed(len);
                drop(state);
                if let Some(bytes) = credit {
                    self.credit(if channel { Stream::Channel } else { Stream::Pty }, bytes);
                }
                return Ok(len);
            }
            if incoming.ended || gone {
                return Ok(0);
            }
            state = self.wait(state);
        }
    }

    /// Sends up to `buf.len()` bytes of an outgoing stream, waiting for the agent's credit
    /// (never for the pipe).
    fn write(&self, stream: Stream, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.lock();
        loop {
            if state.gone.is_some() {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the agent is gone"));
            }
            let window = match stream {
                Stream::Pty => state.send_pty.as_mut(),
                Stream::Channel => state.send_channel.as_mut(),
                Stream::Crop(conn) => state.crop.get_mut(&conn).map(|conn| &mut conn.send),
            };
            let Some(window) = window else {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the stream is closed"));
            };
            let taken = window.take(buf.len().min(MAX_DATA));
            if taken > 0 {
                drop(state);
                let data = buf[..taken].to_vec();
                let message = match stream {
                    Stream::Pty => ToAgent::PtyInput(data),
                    Stream::Channel => ToAgent::ChannelInput(data),
                    Stream::Crop(conn) => ToAgent::CropData { conn, data },
                };
                self.send(message).map_err(|error| {
                    io::Error::new(io::ErrorKind::BrokenPipe, error.to_string())
                })?;
                return Ok(taken);
            }
            state = self.wait(state);
        }
    }

    fn translate(
        &self,
        to: Direction,
        path: &[u8],
        timeout: Duration,
    ) -> Result<Translation, WslError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        if state.translations.len() >= MAX_TRANSLATIONS {
            return Err(WslError::Busy);
        }
        state.next_req = state.next_req.wrapping_add(1);
        let req = state.next_req;
        state.translations.insert(req, None);
        drop(state);
        let sent = self.send(ToAgent::Translate { req, to, path: path.to_vec() });
        let mut state = self.lock();
        if let Err(error) = sent {
            state.translations.remove(&req);
            return Err(error);
        }
        loop {
            if let Some(Some(_)) = state.translations.get(&req) {
                let answer = state.translations.remove(&req).flatten();
                return Ok(answer.unwrap_or(Translation::Failed));
            }
            if let Some(end) = &state.gone {
                let reason = format!("{end:?}");
                state.translations.remove(&req);
                return Err(WslError::Gone(reason));
            }
            match self.wait_until(state, deadline) {
                Some(next) => state = next,
                None => {
                    self.lock().translations.remove(&req);
                    return Err(WslError::Timeout);
                }
            }
        }
    }
}

/// Queues a producer event: data right after more data of the same connection is merged, so
/// the queue holds a few events per connection at most; beyond [`MAX_CROP_EVENTS`] the agent
/// broke the protocol.
fn push_crop(state: &mut State, event: CropEvent) -> Result<(), A1Error> {
    if let CropEvent::Data { conn, data } = &event
        && let Some(CropEvent::Data { data: queued, .. }) =
            state.crop_events.iter_mut().rev().find(|queued| crop_conn(queued) == *conn)
    {
        queued.extend_from_slice(data);
        return Ok(());
    }
    if state.crop_events.len() >= MAX_CROP_EVENTS {
        return Err(A1Error::Violation("too many CROP events waiting"));
    }
    state.crop_events.push_back(event);
    Ok(())
}

fn crop_conn(event: &CropEvent) -> u32 {
    match event {
        CropEvent::Open { conn, .. }
        | CropEvent::Data { conn, .. }
        | CropEvent::Closed { conn } => *conn,
    }
}

/// Merges `next` into `last` when both are data of the same stream and fit one frame.
fn merge(last: &mut ToAgent, next: &ToAgent) -> bool {
    let (into, from) = match (last, next) {
        (ToAgent::PtyInput(into), ToAgent::PtyInput(from))
        | (ToAgent::ChannelInput(into), ToAgent::ChannelInput(from)) => (into, from),
        (ToAgent::CropData { conn: a, data: into }, ToAgent::CropData { conn: b, data: from })
            if a == b =>
        {
            (into, from)
        }
        _ => return false,
    };
    if into.len() + from.len() > MAX_DATA {
        return false;
    }
    into.extend_from_slice(from);
    true
}

/// Writes what the outbox holds to the agent, credit first, until the outbox closes. Only this
/// thread ever waits on the agent's input pipe.
fn write_loop(inner: &Inner, stdin: ChildStdin) {
    let mut stdin = io::BufWriter::with_capacity(MAX_DATA + 64, stdin);
    loop {
        let (credit, items) = {
            let mut outbox = lock(&inner.outbox);
            while outbox.items.is_empty() && outbox.credit.is_empty() && !outbox.closed {
                outbox = inner
                    .outbox_changed
                    .wait(outbox)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if outbox.closed {
                return;
            }
            outbox.control = 0;
            (std::mem::take(&mut outbox.credit), std::mem::take(&mut outbox.items))
        };
        let count = items.len() as u64;
        let mut written = Ok(());
        for (stream, bytes) in credit {
            // Credit is summed per stream; a sum beyond one frame's bound goes in several.
            let mut left = bytes;
            while left > 0 && written.is_ok() {
                let part = left.min(stream.window(false).min(stream.window(true)));
                left -= part;
                written = ToAgent::Credit { stream, bytes: part }
                    .encode()
                    .map_err(|error| io::Error::other(error.to_string()))
                    .and_then(|frame| stdin.write_all(&frame));
            }
        }
        for item in items {
            if written.is_err() {
                break;
            }
            written = match item {
                Item::Raw(bytes) => stdin.write_all(&bytes),
                Item::Frame(message) => message
                    .encode()
                    .map_err(|error| io::Error::other(error.to_string()))
                    .and_then(|frame| stdin.write_all(&frame)),
            };
        }
        if let Err(error) = written.and_then(|()| stdin.flush()) {
            let closed = lock(&inner.outbox).closed;
            if !closed {
                inner.end(End::Broken(format!("writing to the agent failed: {error}")));
            }
            return;
        }
        let mut outbox = lock(&inner.outbox);
        outbox.written += count;
        drop(outbox);
        inner.outbox_changed.notify_all();
    }
}

/// Reads the start's verification output into its reader (a verified start), then the agent's
/// frames until its stream ends.
fn read_loop(inner: &Inner, stdout: impl Read, gate: Option<CheckReader>) {
    let mut input = BufReader::with_capacity(MAX_DATA + 64, stdout);
    if let Some(mut reader) = gate {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            if reader.decided() {
                inner.lock().gate = Gate::Decided(Box::new(reader));
                inner.changed.notify_all();
                break;
            }
            match input.read(&mut buffer) {
                Ok(0) | Err(_) => {
                    inner.lock().gate = Gate::Ended(Box::new(reader));
                    inner.changed.notify_all();
                    return;
                }
                Ok(read) => reader.feed(&buffer[..read]),
            }
        }
        // The start waits for the answer; nothing more comes until then.
        let mut state = inner.lock();
        loop {
            match state.gate {
                Gate::Answered(true) => break,
                Gate::Answered(false) => return,
                _ if state.gone.is_some() => return,
                _ => state = inner.wait(state),
            }
        }
    }
    if let Err(error) = read_preamble(&mut input, &AGENT_PREAMBLE) {
        inner.end(End::Broken(format!("the agent's stream: {error}")));
        return;
    }
    loop {
        match ToHost::read_from(&mut input) {
            Ok(Some(message)) => {
                if let Err(error) = inner.receive(message) {
                    inner.end(End::Broken(format!("the agent broke protocol A-1: {error}")));
                    return;
                }
            }
            Ok(None) => {
                inner.ended(End::Stream);
                return;
            }
            Err(error) => {
                inner.end(End::Broken(format!("the agent's stream failed: {error}")));
                return;
            }
        }
    }
}

/// Keeps the beginning of the agent's standard error for the log (`wsl.exe` writes its own
/// messages there) and reads and drops the rest, so that the agent never meets a closed pipe;
/// untrusted text, logged at debug level only.
fn drain_stderr(mut stderr: impl Read) {
    let mut kept = Vec::new();
    let mut buffer = [0u8; 4096];
    while let Ok(read @ 1..) = stderr.read(&mut buffer) {
        let room = MAX_STDERR.saturating_sub(kept.len());
        kept.extend_from_slice(&buffer[..read.min(room)]);
    }
    if !kept.is_empty() {
        tracing::debug!(stderr = %String::from_utf8_lossy(&kept), "the agent's standard error");
    }
}

/// A started agent that said hello and has not started its kernel yet.
#[derive(Debug)]
pub struct Agent {
    inner: Arc<Inner>,
    hello: Hello,
    /// The kernel started: its [`WslPty`] ends the agent.
    handed_over: bool,
}

/// Starts `command` and the agent's threads; the first item for the writer is `first`.
fn begin(command: &AgentCommand, gate: Option<CheckReader>) -> Result<Arc<Inner>, WslError> {
    let mut child = command.command().spawn().map_err(WslError::Start)?;
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(WslError::Start(io::Error::other("no standard streams")));
    };
    let gated = gate.is_some();
    let inner = Arc::new(Inner {
        state: Mutex::new(State {
            gate: if gated { Gate::Reading } else { Gate::None },
            ..State::default()
        }),
        changed: Condvar::new(),
        outbox: Mutex::new(Outbox::default()),
        outbox_changed: Condvar::new(),
        child: Mutex::new(Some(child)),
        watching_terminate: AtomicBool::new(false),
        watching_kill: AtomicBool::new(false),
    });
    if !gated {
        inner.queue(Item::Raw(HOST_PREAMBLE.to_vec()))?;
    }
    let (reader, writer) = (Arc::clone(&inner), Arc::clone(&inner));
    let started = std::thread::Builder::new()
        .name("wsl-agent-read".into())
        .spawn(move || read_loop(&reader, stdout, gate))
        .and_then(move |_| {
            std::thread::Builder::new()
                .name("wsl-agent-write".into())
                .spawn(move || write_loop(&writer, stdin))
        })
        .and_then(move |_| {
            std::thread::Builder::new()
                .name("wsl-agent-stderr".into())
                .spawn(move || drain_stderr(stderr))
        });
    if let Err(error) = started {
        inner.end(End::Killed);
        return Err(WslError::Start(error));
    }
    Ok(inner)
}

/// Waits for the agent's hello and checks it: this build, and a user who is not root (and is
/// `expected_uid` when the start reported one).
fn await_hello(
    inner: &Inner,
    deadline: Instant,
    expected_uid: Option<u32>,
    cancel: &Cancel,
) -> Result<Hello, WslError> {
    let mut state = inner.lock();
    let hello = loop {
        if let Some(refusal) = state.refused {
            return Err(WslError::Refused(refusal));
        }
        if let Some(hello) = state.hello.clone() {
            break hello;
        }
        if state.gone.is_some() {
            return Err(if cancel.is_cancelled() {
                WslError::Cancelled
            } else {
                WslError::Gone(format!("{:?}", state.gone))
            });
        }
        match inner.wait_until(state, deadline) {
            Some(next) => state = next,
            None => return Err(WslError::Timeout),
        }
    };
    drop(state);
    if hello.version != VERSION || hello.build != build_id() {
        return Err(WslError::OtherBuild(format!("{} (A-1.{})", hello.build, hello.version)));
    }
    if hello.uid == 0 || expected_uid.is_some_and(|uid| uid != hello.uid) {
        return Err(WslError::WrongUser { expected: expected_uid, found: hello.uid });
    }
    if let Some(note) = &hello.directory_note {
        tracing::warn!(note = %String::from_utf8_lossy(note), "the WSL agent's private directory");
    }
    Ok(hello)
}

impl Agent {
    /// Starts `command`, a process that speaks A-1 at once, and waits up to `timeout` for the
    /// agent's hello. The agent must be of this build ([`build_id`], [`VERSION`]) and not run as
    /// root. `cancel` ends the start.
    pub fn start(
        command: &AgentCommand,
        timeout: Duration,
        cancel: &Cancel,
    ) -> Result<Agent, WslError> {
        let deadline = Instant::now() + timeout;
        let inner = begin(command, None)?;
        cancel.arm_inner(&inner);
        let hello = await_hello(&inner, deadline, None, cancel);
        cancel.disarm();
        match hello {
            Ok(hello) => Ok(Agent { inner, hello, handed_over: false }),
            Err(error) => {
                inner.end(End::Killed);
                Err(error)
            }
        }
    }

    /// Runs the start of `console_wsl::install` (`command`, its arguments from
    /// `install::start_args`): reads the installed copy it streams into a [`CheckReader`] for
    /// `binary` (up to `check_timeout`), answers `go` only for a verified copy, then waits up to
    /// `hello_timeout` for the hello of the agent it became, which must run as the user the
    /// start reported. Anything else ends the process. `cancel` ends the start.
    pub fn start_verified(
        command: &AgentCommand,
        binary: &AgentBinary,
        check_timeout: Duration,
        hello_timeout: Duration,
        cancel: &Cancel,
    ) -> Result<Agent, StartError> {
        let deadline = Instant::now() + check_timeout;
        let inner = begin(command, Some(CheckReader::new(binary))).map_err(StartError::Agent)?;
        cancel.arm_inner(&inner);
        let result = verify_and_greet(&inner, deadline, hello_timeout, cancel);
        cancel.disarm();
        match result {
            Ok(hello) => Ok(Agent { inner, hello, handed_over: false }),
            Err(error) => {
                inner.end(End::Killed);
                Err(error)
            }
        }
    }

    /// The agent's hello: its user, the user's shell, its environment, the channel's ends, the
    /// files directory, and the CROP socket.
    #[must_use]
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// Translates `path` inside the distribution (`wslpath`; spec §13.4), waiting at most
    /// `timeout`.
    pub fn translate(
        &self,
        to: Direction,
        path: &[u8],
        timeout: Duration,
    ) -> Result<Translation, WslError> {
        self.inner.translate(to, path, timeout)
    }

    /// Starts the kernel and waits up to `timeout` for the agent's answer. On an error the
    /// agent is ended. A `Spawn` without a CROP token gives no [`CropRelay`], and the agent
    /// then may open no producer connection (A-1: a violation ends the session).
    pub fn spawn(mut self, spawn: Spawn, timeout: Duration) -> Result<WslSession, WslError> {
        let deadline = Instant::now() + timeout;
        let channel = spawn.channel;
        let crop = spawn.crop_token.is_some();
        {
            let mut state = self.inner.lock();
            state.pty = Some(Incoming::new(Stream::Pty.window(true)));
            state.send_pty = Some(CreditWindow::new(Stream::Pty.window(false)));
            if channel {
                state.channel = Some(Incoming::new(Stream::Channel.window(true)));
                state.send_channel = Some(CreditWindow::new(Stream::Channel.window(false)));
            }
            state.crop_enabled = crop;
        }
        self.inner.send(ToAgent::Spawn(spawn))?;
        let mut state = self.inner.lock();
        let pid = loop {
            match state.spawned {
                Some(Ok(pid)) => break pid,
                Some(Err(failure)) => return Err(WslError::SpawnFailed(failure)),
                None => {}
            }
            if let Some(end) = &state.gone {
                return Err(WslError::Gone(format!("{end:?}")));
            }
            match self.inner.wait_until(state, deadline) {
                Some(next) => state = next,
                None => return Err(WslError::Timeout),
            }
        };
        drop(state);
        // From here the `WslPty` ends the agent.
        self.handed_over = true;
        let inner = Arc::clone(&self.inner);
        let channel = channel.then(|| {
            let writer = WslChannelWriter { inner: Arc::clone(&inner) };
            (writer, WslChannelReader { inner: Arc::clone(&inner) })
        });
        Ok(WslSession {
            reader: WslReader { inner: Arc::clone(&inner) },
            writer: WslWriter { inner: Arc::clone(&inner) },
            channel,
            crop: crop.then(|| CropRelay { inner: Arc::clone(&inner) }),
            pty: WslPty { inner, pid },
        })
    }
}

/// The verification and the hello of [`Agent::start_verified`].
fn verify_and_greet(
    inner: &Arc<Inner>,
    deadline: Instant,
    hello_timeout: Duration,
    cancel: &Cancel,
) -> Result<Hello, StartError> {
    // The block ends the lock before the answer is queued (which takes it again).
    let decided = {
        let mut state = inner.lock();
        loop {
            match std::mem::take(&mut state.gate) {
                Gate::Decided(reader) => break Some(reader),
                Gate::Ended(reader) => {
                    drop(state);
                    let outcome = reader.finish(inner.exit_code(EXIT_WAIT));
                    return Err(StartError::NotVerified(outcome));
                }
                other => state.gate = other,
            }
            if cancel.is_cancelled() {
                return Err(StartError::Agent(WslError::Cancelled));
            }
            if let Some(end) = &state.gone {
                return Err(StartError::Agent(WslError::Gone(format!("{end:?}"))));
            }
            match inner.wait_until(state, deadline) {
                Some(next) => state = next,
                None => break None,
            }
        }
    };
    let Some(reader) = decided else { return Err(StartError::Agent(WslError::Timeout)) };
    let outcome = reader.verdict();
    let CheckOutcome::Verified { uid, .. } = outcome else {
        inner.lock().gate = Gate::Answered(false);
        let _ = inner.queue(Item::Raw(NO_GO.to_vec()));
        inner.changed.notify_all();
        return Err(StartError::NotVerified(outcome));
    };
    let mut go = GO.to_vec();
    go.extend_from_slice(&HOST_PREAMBLE);
    inner.queue(Item::Raw(go)).map_err(StartError::Agent)?;
    inner.lock().gate = Gate::Answered(true);
    inner.changed.notify_all();
    await_hello(inner, Instant::now() + hello_timeout, Some(uid), cancel).map_err(StartError::Agent)
}

impl Drop for Agent {
    /// An agent whose kernel did not start is ended.
    fn drop(&mut self) {
        if !self.handed_over {
            self.inner.end(End::Killed);
        }
    }
}

/// A kernel running in a WSL2 distribution, with its agent.
#[derive(Debug)]
pub struct WslSession {
    /// The kernel's operations.
    pub pty: WslPty,
    /// Terminal output.
    pub reader: WslReader,
    /// Terminal input.
    pub writer: WslWriter,
    /// The kernel channel (host → shell, shell → host), when the `Spawn` asked for it.
    pub channel: Option<(WslChannelWriter, WslChannelReader)>,
    /// Producer connections relayed from the agent's CROP socket, when the `Spawn` gave a
    /// token. Dropping it refuses further connections (a violation ends the session).
    pub crop: Option<CropRelay>,
}

/// The operations of a WSL2 kernel, as [`crate::Pty`] has them for native ones (spec §6.7,
/// WSL2 row): the agent carries them out inside the distribution. None of them waits, for the
/// kernel or for the agent. Dropping it ends the agent's process, and the agent kills the
/// kernel's process group.
#[derive(Debug)]
pub struct WslPty {
    inner: Arc<Inner>,
    pid: u32,
}

impl WslPty {
    /// The kernel's process ID inside the distribution.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Changes the terminal size; the foreground program sees `SIGWINCH`. A resize that has
    /// not reached the agent yet is replaced.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), WslError> {
        self.inner.send(ToAgent::Resize { cols, rows }).map(drop)
    }

    /// Ctrl-C through the terminal: the line discipline interrupts the foreground process
    /// group.
    pub fn interrupt(&self) -> Result<(), WslError> {
        self.inner.signal(Signal::Interrupt)
    }

    /// `SIGHUP` to the kernel's process group; if that does not reach the agent within
    /// [`SIGNAL_DEADLINE`], the agent's process is ended.
    pub fn terminate(&self) -> Result<(), WslError> {
        self.inner.signal(Signal::Terminate)
    }

    /// `SIGKILL` to the kernel's process group; if that does not reach the agent within
    /// [`SIGNAL_DEADLINE`], or the kernel's exit does not arrive within [`KILL_DEADLINE`], the
    /// agent's process is ended.
    pub fn kill(&self) -> Result<(), WslError> {
        self.inner.signal(Signal::Kill)
    }

    /// How the kernel ended, if it has, without blocking.
    #[must_use]
    pub fn try_wait(&self) -> Option<AgentEnd> {
        let state = self.inner.lock();
        Self::end(&state)
    }

    /// Waits up to `timeout` for the kernel to end.
    #[must_use]
    pub fn wait(&self, timeout: Duration) -> Option<AgentEnd> {
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.lock();
        loop {
            if let Some(end) = Self::end(&state) {
                return Some(end);
            }
            state = self.inner.wait_until(state, deadline)?;
        }
    }

    fn end(state: &State) -> Option<AgentEnd> {
        match (state.exit, &state.gone) {
            (Some(status), _) => Some(AgentEnd::Exited(status)),
            (None, Some(End::Stream)) => Some(AgentEnd::Lost),
            (None, Some(End::Broken(_))) => Some(AgentEnd::Broken),
            (None, Some(End::Killed)) => Some(AgentEnd::Killed),
            (None, None) => None,
        }
    }

    /// Translates `path` inside the distribution (spec §13.4).
    pub fn translate(
        &self,
        to: Direction,
        path: &[u8],
        timeout: Duration,
    ) -> Result<Translation, WslError> {
        self.inner.translate(to, path, timeout)
    }

    /// The most terminal output this host has held at once, which the A-1 window bounds
    /// ([`console_wsl::protocol::PTY_OUTPUT_WINDOW`]); for measurements and tests.
    #[must_use]
    pub fn output_high_water(&self) -> usize {
        self.inner.lock().high_water
    }

    /// Closes the host's side of the kernel channel (spec §4.2 fallback).
    pub fn close_channel(&self) -> Result<(), WslError> {
        {
            let mut state = self.inner.lock();
            state.send_channel = None;
            if let Some(channel) = state.channel.as_mut() {
                channel.ended = true;
            }
        }
        self.inner.changed.notify_all();
        self.inner.send(ToAgent::CloseChannel).map(drop)
    }
}

impl Drop for WslPty {
    fn drop(&mut self) {
        self.inner.end(End::Killed);
    }
}

/// The terminal's output. `Ok(0)` at its end, also when the agent is gone.
#[derive(Debug)]
pub struct WslReader {
    inner: Arc<Inner>,
}

impl Read for WslReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(false, buf)
    }
}

/// The terminal's input. A write waits while the agent's window is used up (the program reads
/// no input); it fails once the agent is gone.
#[derive(Debug)]
pub struct WslWriter {
    inner: Arc<Inner>,
}

impl Write for WslWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(Stream::Pty, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The kernel channel from the shell.
#[derive(Debug)]
pub struct WslChannelReader {
    inner: Arc<Inner>,
}

impl Read for WslChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(true, buf)
    }
}

/// The kernel channel to the shell.
#[derive(Debug)]
pub struct WslChannelWriter {
    inner: Arc<Inner>,
}

impl Write for WslChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(Stream::Channel, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Producer connections the agent relays from its CROP socket (spec §9.1, ADR-115 point 5): the
/// agent checked each producer's token. The session host's CROP endpoint consumes them as
/// authenticated connections.
#[derive(Debug)]
pub struct CropRelay {
    inner: Arc<Inner>,
}

impl CropRelay {
    /// The next event, waiting up to `timeout`; `None` when none came or the agent is gone.
    /// Taking a `Data` event returns its credit to the agent.
    #[must_use]
    pub fn next_event(&self, timeout: Duration) -> Option<CropEvent> {
        let event = self.next_event_held(timeout)?;
        if let CropEvent::Data { conn, data } = &event {
            self.consumed(*conn, data.len());
        }
        Some(event)
    }

    /// As [`next_event`](Self::next_event), but a `Data` event's credit stays with the caller,
    /// who returns it with [`consumed`](Self::consumed) once the bytes are passed on: so a
    /// consumer that takes events for several connections holds at most one window per
    /// connection, and a slow connection slows only its own producer.
    #[must_use]
    pub fn next_event_held(&self, timeout: Duration) -> Option<CropEvent> {
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.lock();
        loop {
            if let Some(event) = state.crop_events.pop_front() {
                return Some(event);
            }
            if state.gone.is_some() {
                return None;
            }
            state = self.inner.wait_until(state, deadline)?;
        }
    }

    /// `bytes` of connection `conn`'s data were passed on: their credit goes back to the
    /// agent. Bytes of a connection that is gone are ignored.
    pub fn consumed(&self, conn: u32, bytes: usize) {
        let credit =
            self.inner.lock().crop.get_mut(&conn).and_then(|open| open.inflow.consumed(bytes));
        if let Some(credit) = credit {
            self.inner.credit(Stream::Crop(conn), credit);
        }
    }

    /// Whether the agent is gone: no event will come any more.
    #[must_use]
    pub fn ended(&self) -> bool {
        self.inner.lock().gone.is_some()
    }

    /// Sends `data` to producer `conn`, waiting for credit; all of it, in frames.
    pub fn send(&self, conn: u32, data: &[u8]) -> io::Result<()> {
        let mut rest = data;
        while !rest.is_empty() {
            let sent = self.inner.write(Stream::Crop(conn), rest)?;
            rest = &rest[sent..];
        }
        Ok(())
    }

    /// Closes connection `conn` (or releases it after [`CropEvent::Closed`]).
    pub fn close(&self, conn: u32) -> Result<(), WslError> {
        let known = self.inner.lock().crop.remove(&conn).is_some();
        self.inner.changed.notify_all();
        if known { self.inner.send(ToAgent::CropClose { conn }).map(drop) } else { Ok(()) }
    }
}

impl Drop for CropRelay {
    /// No consumer any more: queued events go, and further producer connections are refused.
    fn drop(&mut self) {
        let mut state = self.inner.lock();
        state.crop_enabled = false;
        state.crop_events.clear();
    }
}
