//! The WSL2 pseudoterminal backend: a session host's side of protocol A-1 (spec §6.10, §7.1
//! "Session host ↔ WSL agent", D-12; ADR-116).
//!
//! The pseudoterminal is a real Linux one, allocated by `console-wsl-agent` inside the
//! distribution; this module talks to the agent over a child process's standard streams: on
//! Windows `wsl.exe --distribution <name> --exec <agent>` ([`launch`]), in tests on Linux the
//! agent itself. Nothing listens, and nothing here is specific to one operating system.
//!
//! * [`Agent::start`] starts the child, exchanges the preambles, and waits for the agent's
//!   `Hello` (refused: [`WslError::Refused`]; another build: [`WslError::OtherBuild`]).
//! * [`Agent::spawn`] starts the kernel and returns a [`WslSession`]: the same operations a
//!   native [`crate::Pty`] has ([`WslPty`]), a blocking reader and writer of the terminal, the
//!   kernel channel's two ends, and the CROP relay.
//!
//! One thread per session reads the agent's frames and sorts them into per-stream buffers. Each
//! buffer holds at most its A-1 window, because the agent sends no more without credit, and
//! credit goes back only as the session host takes bytes. So when the host stops reading the
//! terminal (no daemon credit, spec §6.5), the agent stops reading it too, and the program's
//! writes block inside the distribution: no memory grows on either side. The kernel channel and
//! every producer connection have windows of their own, so one never holds up another.
//!
//! **The end.** The agent reports the kernel's exit status (`Exited`). If its stream ends
//! without one, the agent is gone (the WSL VM stopped, `wsl --shutdown`, a crash): [`WslPty::wait`]
//! returns [`AgentEnd::Lost`], which the session host reports as `Lost(WslStopped)` (spec
//! §6.8 "WSL VM shutdown", §6.10). Dropping the [`WslPty`] ends the child process; the agent
//! sees the end of its input and kills the kernel's process group.

#[path = "wsl_launch.rs"]
pub mod launch;

/// Protocol A-1 and the install logic, for the session host and its tests.
pub use console_wsl::install::fallback_args;
pub use console_wsl::protocol;
pub use console_wsl::{AgentArch, AgentBinary, FallbackReason, WslTarget, validate_distro_name};

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use console_domain::ExitStatus;
use console_wsl::protocol::{
    A1Error, AGENT_PREAMBLE, CreditWindow, Direction, HOST_PREAMBLE, Hello, Inflow,
    MAX_CROP_CONNECTIONS, MAX_DATA, MAX_TRANSLATIONS, Refusal, Signal, Spawn, SpawnFailure, Stream,
    ToAgent, ToHost, Translation, VERSION, build_id, read_preamble,
};

/// The most of the agent's standard error kept for the log.
const MAX_STDERR: usize = 4096;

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
    /// The agent could not start the kernel.
    #[error("the agent could not start the kernel: {0:?}")]
    SpawnFailed(SpawnFailure),
    /// The agent's stream ended or broke the protocol.
    #[error("the agent is gone: {0}")]
    Gone(String),
    /// Too many questions are in flight ([`MAX_TRANSLATIONS`]).
    #[error("too many questions in flight")]
    Busy,
}

/// How the kernel of a WSL2 session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentEnd {
    /// The agent reported the kernel's exit status.
    Exited(ExitStatus),
    /// The agent's stream ended without an exit report: the WSL VM stopped, or the agent died
    /// (spec §6.8, §6.10: `Lost(WslStopped)`).
    Lost,
}

/// What a producer connection relayed by the agent did ([`CropRelay::next_event`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CropEvent {
    /// A producer connected and presented the session's token.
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
}

#[derive(Debug, Default)]
struct State {
    hello: Option<Hello>,
    refused: Option<Refusal>,
    spawned: Option<Result<u32, SpawnFailure>>,
    pty: Option<Incoming>,
    channel: Option<Incoming>,
    send_pty: Option<CreditWindow>,
    send_channel: Option<CreditWindow>,
    crop: HashMap<u32, CropConn>,
    crop_events: VecDeque<CropEvent>,
    exit: Option<ExitStatus>,
    /// The agent's stream ended, or broke the protocol (then with the reason).
    gone: Option<String>,
    translations: HashMap<u32, Option<Translation>>,
    next_req: u32,
    high_water: usize,
}

/// What every handle of one agent shares.
struct Inner {
    state: Mutex<State>,
    changed: Condvar,
    out: Mutex<Option<BufWriter<ChildStdin>>>,
    child: Mutex<Option<Child>>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner").finish_non_exhaustive()
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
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

    /// Writes one frame to the agent. A failed write means the agent is gone.
    fn send(&self, message: &ToAgent) -> Result<(), WslError> {
        let frame = message.encode().map_err(|error| WslError::Gone(error.to_string()))?;
        let mut out = self.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(writer) = out.as_mut() else {
            return Err(WslError::Gone("the agent's input is closed".into()));
        };
        if let Err(error) = writer.write_all(&frame).and_then(|()| writer.flush()) {
            *out = None;
            drop(out);
            self.ended(format!("writing to the agent failed: {error}"));
            return Err(WslError::Gone(error.to_string()));
        }
        Ok(())
    }

    /// The agent's stream ended (`reason`).
    fn ended(&self, reason: String) {
        let mut state = self.lock();
        if state.gone.is_none() {
            state.gone = Some(reason);
        }
        drop(state);
        self.changed.notify_all();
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
                    // Crossed a close.
                    (None, Stream::Crop(_)) => {}
                    (None, _) => return Err(A1Error::Violation("credit for a closed stream")),
                }
            }
            ToHost::CropOpen { conn, pid } => {
                if state.crop.contains_key(&conn) || state.crop.len() >= MAX_CROP_CONNECTIONS {
                    return Err(A1Error::Violation("a CROP connection beyond the limit"));
                }
                let window = Stream::Crop(conn);
                state.crop.insert(
                    conn,
                    CropConn {
                        inflow: Inflow::new(window.window(true)),
                        send: CreditWindow::new(window.window(false)),
                    },
                );
                state.crop_events.push_back(CropEvent::Open { conn, pid });
            }
            ToHost::CropData { conn, data } => {
                // Data of a connection the host closed crossed the close: dropped.
                if let Some(open) = state.crop.get_mut(&conn) {
                    open.inflow.received(data.len())?;
                    state.crop_events.push_back(CropEvent::Data { conn, data });
                }
            }
            ToHost::CropClose { conn } => {
                if state.crop.contains_key(&conn) {
                    state.crop_events.push_back(CropEvent::Closed { conn });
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
    /// at its end or when the agent is gone. Returns the credit to send.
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
                    let stream = if channel { Stream::Channel } else { Stream::Pty };
                    // A failure marks the agent gone; the bytes read are still the reader's.
                    let _ = self.send(&ToAgent::Credit { stream, bytes });
                }
                return Ok(len);
            }
            if incoming.ended || gone {
                return Ok(0);
            }
            state = self.wait(state);
        }
    }

    /// Sends up to `buf.len()` bytes of an outgoing stream, waiting for credit.
    fn write(&self, stream: Stream, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.lock();
        loop {
            if let Some(reason) = &state.gone {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, reason.clone()));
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
                self.send(&message).map_err(|error| {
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
        let sent = self.send(&ToAgent::Translate { req, to, path: path.to_vec() });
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
            if let Some(reason) = &state.gone {
                let reason = reason.clone();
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

    /// Ends the child process: the agent sees the end of its input and kills the kernel's
    /// process group. The process is reaped on a thread of its own.
    fn shut_down(&self) {
        *self.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let child = self.child.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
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
}

/// Reads the agent's frames until its stream ends.
fn demultiplex(inner: &Inner, stdout: impl Read) {
    let mut input = BufReader::with_capacity(MAX_DATA + 64, stdout);
    if let Err(error) = read_preamble(&mut input, &AGENT_PREAMBLE) {
        inner.ended(format!("the agent's stream: {error}"));
        return;
    }
    loop {
        match ToHost::read_from(&mut input) {
            Ok(Some(message)) => {
                if let Err(error) = inner.receive(message) {
                    tracing::warn!(%error, "the agent broke protocol A-1; ending the session");
                    inner.ended(error.to_string());
                    inner.shut_down();
                    return;
                }
            }
            Ok(None) => {
                inner.ended("the agent's stream ended".into());
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "the agent's stream failed");
                inner.ended(error.to_string());
                inner.shut_down();
                return;
            }
        }
    }
}

/// Keeps the beginning of the agent's standard error for the log (`wsl.exe` writes its own
/// messages there); untrusted text, logged at debug level only.
fn drain_stderr(stderr: impl Read) {
    let mut kept = Vec::new();
    let _ = stderr.take(MAX_STDERR as u64).read_to_end(&mut kept);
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

impl Agent {
    /// Starts `command`, exchanges the A-1 preambles, and waits up to `timeout` for the agent's
    /// hello. The agent must be of this build ([`build_id`], [`VERSION`]).
    pub fn start(command: &AgentCommand, timeout: Duration) -> Result<Agent, WslError> {
        let deadline = Instant::now() + timeout;
        let mut child = command.command().spawn().map_err(WslError::Start)?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(WslError::Start(io::Error::other("no standard streams")));
        };
        let inner = Arc::new(Inner {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            out: Mutex::new(Some(BufWriter::with_capacity(MAX_DATA + 64, stdin))),
            child: Mutex::new(Some(child)),
        });
        let failed = |inner: &Inner, error: WslError| {
            inner.shut_down();
            error
        };
        let reader = Arc::clone(&inner);
        let started = std::thread::Builder::new()
            .name("wsl-agent-read".into())
            .spawn(move || demultiplex(&reader, stdout))
            .and_then(move |_| {
                std::thread::Builder::new()
                    .name("wsl-agent-stderr".into())
                    .spawn(move || drain_stderr(stderr))
            });
        if let Err(error) = started {
            return Err(failed(&inner, WslError::Start(error)));
        }
        {
            let mut out = inner.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let written = match out.as_mut() {
                Some(writer) => writer.write_all(&HOST_PREAMBLE).and_then(|()| writer.flush()),
                None => Err(io::Error::other("closed")),
            };
            drop(out);
            if let Err(error) = written {
                return Err(failed(&inner, WslError::Gone(error.to_string())));
            }
        }
        let mut state = inner.lock();
        let hello = loop {
            if let Some(refusal) = state.refused {
                drop(state);
                return Err(failed(&inner, WslError::Refused(refusal)));
            }
            if let Some(hello) = state.hello.clone() {
                break hello;
            }
            if let Some(reason) = state.gone.clone() {
                drop(state);
                return Err(failed(&inner, WslError::Gone(reason)));
            }
            match inner.wait_until(state, deadline) {
                Some(next) => state = next,
                None => return Err(failed(&inner, WslError::Timeout)),
            }
        };
        drop(state);
        if hello.version != VERSION || hello.build != build_id() {
            let theirs = format!("{} (A-1.{})", hello.build, hello.version);
            return Err(failed(&inner, WslError::OtherBuild(theirs)));
        }
        Ok(Agent { inner, hello, handed_over: false })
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
    /// agent is ended.
    pub fn spawn(mut self, spawn: Spawn, timeout: Duration) -> Result<WslSession, WslError> {
        let deadline = Instant::now() + timeout;
        let channel = spawn.channel;
        {
            let mut state = self.inner.lock();
            state.pty = Some(Incoming::new(Stream::Pty.window(true)));
            state.send_pty = Some(CreditWindow::new(Stream::Pty.window(false)));
            if channel {
                state.channel = Some(Incoming::new(Stream::Channel.window(true)));
                state.send_channel = Some(CreditWindow::new(Stream::Channel.window(false)));
            }
        }
        self.inner.send(&ToAgent::Spawn(spawn))?;
        let mut state = self.inner.lock();
        let pid = loop {
            match state.spawned {
                Some(Ok(pid)) => break pid,
                Some(Err(failure)) => return Err(WslError::SpawnFailed(failure)),
                None => {}
            }
            if let Some(reason) = state.gone.clone() {
                return Err(WslError::Gone(reason));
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
            crop: CropRelay { inner: Arc::clone(&inner) },
            pty: WslPty { inner, pid },
        })
    }
}

impl Drop for Agent {
    /// An agent whose kernel did not start is ended.
    fn drop(&mut self) {
        if !self.handed_over {
            self.inner.shut_down();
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
    /// Producer connections relayed from the agent's CROP socket.
    pub crop: CropRelay,
}

/// The operations of a WSL2 kernel, as [`crate::Pty`] has them for native ones (spec §6.7,
/// WSL2 row): the agent carries them out inside the distribution. None of them waits for the
/// kernel. Dropping it ends the agent's process, and the agent kills the kernel's process
/// group.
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

    /// Changes the terminal size; the foreground program sees `SIGWINCH`.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), WslError> {
        self.inner.send(&ToAgent::Resize { cols, rows })
    }

    /// Ctrl-C through the terminal: the line discipline interrupts the foreground process
    /// group.
    pub fn interrupt(&self) -> Result<(), WslError> {
        self.inner.send(&ToAgent::Signal(Signal::Interrupt))
    }

    /// `SIGHUP` to the kernel's process group.
    pub fn terminate(&self) -> Result<(), WslError> {
        self.inner.send(&ToAgent::Signal(Signal::Terminate))
    }

    /// `SIGKILL` to the kernel's process group.
    pub fn kill(&self) -> Result<(), WslError> {
        self.inner.send(&ToAgent::Signal(Signal::Kill))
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
            (None, Some(_)) => Some(AgentEnd::Lost),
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
        self.inner.send(&ToAgent::CloseChannel)
    }
}

impl Drop for WslPty {
    fn drop(&mut self) {
        self.inner.shut_down();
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

/// Producer connections the agent relays from its CROP socket (spec §9.1, ADR-115). The
/// session host's CROP endpoint consumes them as it consumes native connections.
#[derive(Debug)]
pub struct CropRelay {
    inner: Arc<Inner>,
}

impl CropRelay {
    /// The next event, waiting up to `timeout`; `None` when none came or the agent is gone.
    /// Taking a `Data` event returns its credit to the agent.
    #[must_use]
    pub fn next_event(&self, timeout: Duration) -> Option<CropEvent> {
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.lock();
        loop {
            if let Some(event) = state.crop_events.pop_front() {
                let credit = match &event {
                    CropEvent::Data { conn, data } => state
                        .crop
                        .get_mut(conn)
                        .and_then(|open| open.inflow.consumed(data.len()))
                        .map(|bytes| (*conn, bytes)),
                    _ => None,
                };
                drop(state);
                if let Some((conn, bytes)) = credit {
                    let _ = self.inner.send(&ToAgent::Credit { stream: Stream::Crop(conn), bytes });
                }
                return Some(event);
            }
            if state.gone.is_some() {
                return None;
            }
            state = self.inner.wait_until(state, deadline)?;
        }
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
        if known { self.inner.send(&ToAgent::CropClose { conn }) } else { Ok(()) }
    }
}
