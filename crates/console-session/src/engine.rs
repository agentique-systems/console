//! The session engine, sans I/O (spec §5.2, §6.3, §6.5, §6.8, §10.3).
//!
//! One [`Engine`] is the live machinery of one kernel session inside its session host. It owns
//! the emulator and the host's half of host protocol 1.0, and nothing that does I/O: its driver
//! (`apps/console-host`) feeds it pseudoterminal bytes, daemon messages, and the outcome of
//! what it asked for, and carries out the [`Action`]s it returns and writes the frames it
//! yields ([`Engine::poll_message`]).
//!
//! **Two clocks.** Events carry wall-clock [`Timestamp`]s (the driver passes them with what it
//! feeds). Live-screen timing runs on the driver's monotonic clock ([`Engine::tick`],
//! [`Engine::next_deadline`]), so that a change of the wall clock neither holds a screen
//! update nor ends a synchronized update early (spec §5.3).
//!
//! ```text
//! PTY bytes ──pty_output──▶ emulator ──▶ output lines ──▶ reliable `output` (sequenced, held
//!                               │                          until acknowledged, within credit)
//!                               ├─▶ replies ──▶ Action::Write
//!                               └─▶ screen changes ──tick──▶ `screen` (only while watched)
//! daemon `input` ──▶ text / paste encoding ──▶ Action::Write (credit returns once written)
//! ```
//!
//! Invariants (tested in `engine_tests.rs`):
//!
//! * **Order, no loss, no duplicate.** Every line the emulator produces is put into exactly one
//!   reliable `output` message with consecutive line indexes, and every reliable message keeps
//!   its sequence number for the host's lifetime. After a reconnect the engine sends nothing
//!   reliable before the daemon's `ack`, then resends everything after it, in order
//!   (`docs/protocols/host.md` "Reliability").
//! * **Credit.** `output` and `screen` are sent only within the daemon's window; `input` is
//!   accepted only within the window the engine opened, and its credit returns when its bytes
//!   are written or when it is dropped. A new connection's input window opens only once no
//!   input of an earlier connection waits to be written.
//! * **Budget.** The engine takes pseudoterminal bytes only while nothing reliable waits to be
//!   sent and unacknowledged messages leave room for one emulator feed
//!   ([`console_terminal::MAX_PENDING_BYTES`]) within [`HOST_UNACKED_BUDGET`] (spec §10.3: 8
//!   MB). One feed adds at most that bound plus the output of one library piece
//!   (`console_terminal::VtScreen::feed`), so held output stays at 8 MB except for that piece.
//!   Otherwise the driver stops reading and the program blocks in the OS (spec §6.5). The
//!   budget counts encoded bytes, and unacknowledged messages are held as the encoded frames
//!   that are sent (and resent), so the memory they take is what the budget counts.
//! * **Screens only while watched.** After a (re)connection no `screen` is sent until
//!   `watch_screen`; the first one after it is a reset carrying the whole screen.
//!
//! Only Raw-level kernels are served (spec §4.2): the whole kernel session is one run, handed
//! over at `launch`; its end is the kernel's exit. Full and Prompt levels (kernel channel,
//! markers) join in M1.

use std::collections::VecDeque;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use console_domain::env::EnvPath;
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::kernel::{FailureReason, KernelExit, KernelLevel, LaunchSpec, TerminalSize};
use console_domain::time::Timestamp;
use console_protocol::Channel;
use console_protocol::common::error::RemoteError;
use console_protocol::common::handshake::{self, ClientKind, HandshakeError};
use console_protocol::common::{ConvertError, STREAM_TARGET_LEN, WireId, codec, pb as common_pb};
use console_protocol::frame::HEADER_LEN;
use console_protocol::host::{
    self, Consumption, CreditError, HOST_UNACKED_BUDGET, HandedRun, HostCommand, HostEvent,
    HostStatus, InputSequence, ScreenWatch, Submission, Window, pb,
};
use console_terminal::{self as vt, Emulator, MAX_PENDING_BYTES, OutputEvent, VtScreen};
use prost::Message;

use crate::convert;
use crate::input::InputEncoder;

use pb::daemon_message::Body as DaemonBody;
use pb::host_message::Body as HostBody;

/// Shortest time between two live-screen updates, in milliseconds *(tunable)*: under heavy
/// output the screen is sent at most this often (coalesced, spec §5.2, §6.5); a single change
/// after a quiet moment goes out at once.
pub const SCREEN_INTERVAL_MS: u64 = 4;

/// How long a synchronized update (DEC 2026) may hold the screen, in milliseconds (spec §5.3:
/// 150 ms *(tunable)*).
pub const SYNC_TIMEOUT_MS: u64 = 150;

/// One message for the daemon as a frame of the host protocol, ready to be written as it is: a
/// 4-byte length and the protobuf payload (`console_protocol::common::codec`).
pub type Frame = Bytes;

/// `message` as a [`Frame`], with its payload length: what credit and the budget count
/// (`docs/protocols/host.md` "Flow control": the encoded length, frame header excluded).
fn frame(message: &pb::HostMessage) -> (Frame, u64) {
    let mut buf = BytesMut::new();
    // Every message the engine builds fits one frame (1 MiB): an `output` message closes before
    // the line that would take it past `STREAM_TARGET_LEN` (64 KiB), so it holds at most that
    // or a single line; a line segment carries at most `MAX_TEXT_BYTES` (16 KiB) of text, no
    // links, and at most one style run (under 40 bytes) per byte of text, so under 700 KiB;
    // screen parts are cut at about `STREAM_TARGET_LEN` from rows of at most one segment each;
    // everything else is a few bytes. A growing buffer takes any length, so encoding cannot
    // fail.
    codec().encode(message, &mut buf).expect("a host message fits one frame");
    let len = (buf.len() - HEADER_LEN) as u64;
    (buf.freeze(), len)
}

/// Where the kernel is in its life, as the engine sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelPhase {
    /// No `launch` yet.
    NotLaunched,
    /// [`Action::Spawn`] was issued; waiting for [`Engine::spawned`] or
    /// [`Engine::spawn_failed`].
    Spawning,
    /// The kernel runs.
    Running,
    /// The kernel ended, could not start, or was never launched and the daemon ended the
    /// session. Final.
    Ended,
}

/// The credit of an input event that waits to be written: hand it back to
/// [`Engine::written`] once the bytes of its [`Action::Write`] are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteCredit {
    epoch: u64,
    bytes: u64,
}

/// What the driver has to do for the engine, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Start the kernel in a pseudoterminal of `size`, contained (spec §6.3), then report
    /// [`Engine::spawned`] or [`Engine::spawn_failed`].
    Spawn {
        /// What to start.
        launch: LaunchSpec,
        /// The terminal size.
        size: TerminalSize,
    },
    /// Write `bytes` to the pseudoterminal (input, or replies to the program's queries), then,
    /// if `credit` is set, report it to [`Engine::written`].
    Write {
        /// The bytes.
        bytes: Vec<u8>,
        /// The credit to return once written.
        credit: Option<WriteCredit>,
    },
    /// Resize the pseudoterminal.
    Resize(TerminalSize),
    /// Interrupt the foreground program (spec §6.7).
    Interrupt,
    /// End the kernel gracefully (spec §6.7).
    Terminate,
    /// End the kernel forcibly (spec §6.7).
    Kill,
}

/// The daemon broke host protocol 1.0, or refused this host. The driver closes the connection;
/// the engine keeps its state for the next one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    /// The daemon answered with an error.
    #[error("the daemon sent an error: {0}")]
    Remote(RemoteError),
    /// The handshake failed.
    #[error(transparent)]
    Handshake(#[from] HandshakeError),
    /// The daemon serves another release channel than the host's (spec §6.8: each channel has
    /// its own daemon, and a host serves the daemon of the channel that started it).
    #[error("the daemon serves channel {got}, not {expected}")]
    WrongChannel {
        /// The host's channel.
        expected: Channel,
        /// The channel the daemon named in its `hello_ack`.
        got: Channel,
    },
    /// A message did not convert.
    #[error(transparent)]
    Convert(#[from] ConvertError),
    /// The credit window was violated.
    #[error(transparent)]
    Credit(#[from] CreditError),
    /// An acknowledgement of messages that were never sent, or of less than was acknowledged
    /// before (those messages are gone).
    #[error("acknowledgement through {through_seq}: acknowledged {acked}, sent before {sent}")]
    BadAck {
        /// The acknowledgement.
        through_seq: u64,
        /// What was acknowledged before.
        acked: u64,
        /// The first sequence number not sent yet.
        sent: u64,
    },
    /// A message that is not valid at this point.
    #[error("unexpected: {0}")]
    Unexpected(&'static str),
}

/// One reliable message, kept until the daemon acknowledges it.
#[derive(Debug, Clone)]
struct Reliable {
    seq: u64,
    /// The message as it is sent and resent, encoded (spec §10.3: the budget counts encoded
    /// bytes; a decoded message takes several times as much memory).
    frame: Frame,
    /// Its payload length.
    len: u64,
    /// It counts against the daemon's credit (`output`).
    data: bool,
}

/// The phase of the current daemon connection. A connection becomes current only once its
/// `hello_ack` has been accepted ([`Engine::hello_answered`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// `status` sent; waiting for the daemon's first `ack`.
    Ack,
    /// Resumed: everything flows.
    Ready,
}

/// The state that belongs to one daemon connection and dies with it.
#[derive(Debug)]
struct Conn {
    epoch: u64,
    phase: Phase,
    /// The daemon's window for `output` and `screen`.
    credit: host::Credit,
    /// The window opened for the daemon's `input`; `None` until opened.
    input: Option<Window>,
    watch: ScreenWatch,
    /// The next screen update must be a reset with the whole screen.
    needs_full: bool,
    /// Messages that need no credit and no order with reliable ones.
    control: VecDeque<Frame>,
    /// Input credit consumed and not yet returned.
    credit_to_return: u64,
    /// Parts of a screen update not yet sent, with their payload lengths.
    screen_parts: VecDeque<(Frame, u64)>,
}

fn host_message(body: HostBody) -> pb::HostMessage {
    pb::HostMessage { seq: 0, body: Some(body) }
}

/// A message without a sequence number, as a frame.
fn unsequenced(body: HostBody) -> Frame {
    frame(&host_message(body)).0
}

impl Conn {
    fn new(epoch: u64) -> Self {
        Self {
            epoch,
            phase: Phase::Ack,
            credit: host::Credit::new(),
            input: None,
            watch: ScreenWatch::new(),
            needs_full: false,
            control: VecDeque::new(),
            credit_to_return: 0,
            screen_parts: VecDeque::new(),
        }
    }

    /// Opens the input window (spec §6.3: "the host opens its window right after status").
    fn open_input_window(&mut self) {
        // `HOST_INPUT_WINDOW` is at least `MIN_WINDOW`, so opening cannot fail.
        if let Ok((window, grant)) = Window::open(host::HOST_INPUT_WINDOW) {
            self.input = Some(window);
            self.control.push_back(unsequenced(HostBody::Credit(pb::Credit { bytes: grant })));
        }
    }
}

/// The live machinery of one kernel session (see the module documentation).
pub struct Engine<S: VtScreen> {
    kernel_session: KernelSessionId,
    /// The release channel of the daemon that started the host; only a daemon of this
    /// channel is served.
    channel: Channel,
    host_version: String,
    /// The wall clock, as of the last call that passed it: for timestamps only.
    now: Timestamp,
    // --- the kernel ---------------------------------------------------------------------
    kernel: KernelPhase,
    launched: bool,
    raw_run: Option<RunId>,
    cwd: Option<EnvPath>,
    size: TerminalSize,
    emulator: Option<Emulator<S>>,
    exit: Option<KernelExit>,
    eof: bool,
    next_line: u64,
    handed: HandedRun,
    input_order: InputSequence,
    encoder: InputEncoder,
    // --- reliable messages ----------------------------------------------------------------
    next_seq: u64,
    unacked: VecDeque<Reliable>,
    unacked_bytes: u64,
    /// The sequence number of the next reliable message to send on this connection.
    send_next: u64,
    unsent_bytes: u64,
    // --- the daemon connection ------------------------------------------------------------
    epoch: u64,
    conn: Option<Conn>,
    /// Input credit of earlier connections whose bytes are not written yet.
    old_input_held: u64,
    // --- live screen (the driver's monotonic clock) -----------------------------------------
    screen_dirty: bool,
    last_screen: Option<Duration>,
    sync_since: Option<Duration>,
    actions: VecDeque<Action>,
}

impl<S: VtScreen> std::fmt::Debug for Engine<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("kernel_session", &self.kernel_session)
            .field("kernel", &self.kernel)
            .field("next_seq", &self.next_seq)
            .field("unacked_bytes", &self.unacked_bytes)
            .field("connected", &self.conn.is_some())
            .finish_non_exhaustive()
    }
}

impl<S: VtScreen> Engine<S> {
    /// The engine of a new session host for `kernel_session`, started by the daemon of
    /// `channel` (a daemon of another channel is refused at its `hello_ack`); `host_version` is
    /// what its `hello` names.
    #[must_use]
    pub fn new(
        kernel_session: KernelSessionId,
        channel: Channel,
        host_version: impl Into<String>,
    ) -> Self {
        Self {
            kernel_session,
            channel,
            host_version: host_version.into(),
            now: Timestamp(0),
            kernel: KernelPhase::NotLaunched,
            launched: false,
            raw_run: None,
            cwd: None,
            size: TerminalSize::clamped(80, 24),
            emulator: None,
            exit: None,
            eof: false,
            next_line: 0,
            handed: HandedRun::new(),
            input_order: InputSequence::default(),
            encoder: InputEncoder::new(),
            next_seq: 1,
            unacked: VecDeque::new(),
            unacked_bytes: 0,
            send_next: 1,
            unsent_bytes: 0,
            epoch: 0,
            conn: None,
            old_input_held: 0,
            screen_dirty: false,
            last_screen: None,
            sync_since: None,
            actions: VecDeque::new(),
        }
    }

    // --- queries ----------------------------------------------------------------------------

    /// What a (re)connecting daemon learns first (spec §6.8).
    #[must_use]
    pub fn status(&self) -> HostStatus {
        HostStatus {
            kernel_session: self.kernel_session,
            launched: self.launched,
            next_seq: self.next_seq,
            size: self.size,
            run: self.handed.in_progress(),
            last_input_seq: self.input_order.last(),
        }
    }

    /// Where the kernel is.
    #[must_use]
    pub fn kernel(&self) -> KernelPhase {
        self.kernel
    }

    /// Encoded bytes of reliable messages not yet acknowledged (spec §10.3 budget).
    #[must_use]
    pub fn unacked_bytes(&self) -> u64 {
        self.unacked_bytes
    }

    /// The emulator, while the kernel lives.
    #[must_use]
    pub fn emulator(&self) -> Option<&Emulator<S>> {
        self.emulator.as_ref()
    }

    /// Whether the engine takes pseudoterminal bytes now (see "Budget" in the module
    /// documentation). While it does not, the driver stops reading the pseudoterminal.
    #[must_use]
    pub fn wants_pty_output(&self) -> bool {
        self.kernel == KernelPhase::Running
            && !self.eof
            && self.emulator.is_some()
            && self.unsent_bytes == 0
            && self.unacked_bytes + MAX_PENDING_BYTES as u64 <= HOST_UNACKED_BUDGET
    }

    /// The session is over: the kernel ended (or was never launched and the daemon ended the
    /// session) and the daemon has acknowledged everything. The host may exit.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.kernel == KernelPhase::Ended && self.unacked.is_empty()
    }

    /// When [`Engine::tick`] has something to do next, if anything, on the driver's monotonic
    /// clock (see [`Engine::tick`]): a live-screen update that the coalescing interval or a
    /// synchronized update holds back. A time that has passed (zero, when no screen was sent
    /// yet) means at once.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        let conn = self.conn.as_ref()?;
        let run = self.raw_run?;
        let pending = self.screen_dirty || conn.needs_full;
        if self.kernel != KernelPhase::Running
            || conn.phase != Phase::Ready
            || !conn.watch.may_send(run)
            || !conn.screen_parts.is_empty()
            || !pending
        {
            return None;
        }
        let interval = Duration::from_millis(SCREEN_INTERVAL_MS);
        let mut deadline = self.last_screen.map_or(Duration::ZERO, |last| last + interval);
        if let Some(since) = self.sync_since {
            deadline = deadline.max(since + Duration::from_millis(SYNC_TIMEOUT_MS));
        }
        Some(deadline)
    }

    // --- the daemon connection --------------------------------------------------------------

    /// The `hello` with which the host opens every new daemon connection (spec §6.3, §7.2;
    /// `docs/protocols/host.md` "Connection"), as a frame. The driver writes it to the new
    /// connection and hands the connection's first message to [`Engine::hello_answered`].
    #[must_use]
    pub fn hello(&self) -> Frame {
        let hello =
            handshake::hello(ClientKind::Host, &self.host_version, host::HOST_SUPPORTED, &[]);
        unsequenced(HostBody::Hello(hello))
    }

    /// A new daemon connection answered [`Engine::hello`] with `answer` (spec §6.3, §6.8).
    ///
    /// A `hello_ack` of a host protocol version this host speaks, from a daemon of the host's
    /// own release channel, makes the new connection the current one: an earlier connection is
    /// dropped as by [`Engine::disconnected`], and `status` and the input window are queued.
    /// Anything else is refused and changes nothing: the current connection, if there is one,
    /// keeps the session, so a probe, a daemon of another channel, or one that refuses this host
    /// never disconnects the daemon that is connected. The driver closes the refused connection.
    pub fn hello_answered(&mut self, answer: pb::DaemonMessage) -> Result<(), ProtocolError> {
        let ack = match answer.body {
            Some(DaemonBody::HelloAck(ack)) => ack,
            Some(DaemonBody::Error(error)) => return Err(ProtocolError::Remote(error.into())),
            _ => return Err(ProtocolError::Unexpected("a daemon message before its hello_ack")),
        };
        let accepted = handshake::check_ack(&ack, host::HOST_SUPPORTED)?;
        if accepted.channel != self.channel {
            return Err(ProtocolError::WrongChannel {
                expected: self.channel.clone(),
                got: accepted.channel,
            });
        }
        tracing::info!(negotiated = %accepted.negotiated, "connected to a daemon");
        self.disconnected();
        self.epoch += 1;
        let status = pb::HostStatus::from(&self.status());
        let mut conn = Conn::new(self.epoch);
        conn.control.push_back(unsequenced(HostBody::Status(status)));
        if self.old_input_held == 0 {
            conn.open_input_window();
        }
        self.conn = Some(conn);
        Ok(())
    }

    /// The daemon connection ended. Reliable messages stay for the next one; input of this
    /// connection that still waits to be written keeps the next input window closed.
    pub fn disconnected(&mut self) {
        if let Some(conn) = self.conn.take()
            && let Some(window) = conn.input
        {
            self.old_input_held += window.held();
        }
    }

    /// Handles one message from the daemon of the current connection (after its accepted
    /// `hello_ack`); `len` is its payload length on the wire. On error the driver closes the
    /// connection.
    pub fn receive(
        &mut self,
        message: pb::DaemonMessage,
        len: u64,
        now: Timestamp,
    ) -> Result<(), ProtocolError> {
        self.now = now;
        let phase = self
            .conn
            .as_ref()
            .map(|conn| conn.phase)
            .ok_or(ProtocolError::Unexpected("a message without a connection"))?;
        let body = message.body.ok_or(ProtocolError::Unexpected("a message without a body"))?;
        match (phase, body) {
            (_, DaemonBody::Error(error)) => Err(ProtocolError::Remote(error.into())),
            (Phase::Ack | Phase::Ready, DaemonBody::Credit(credit)) => {
                if let Some(conn) = self.conn.as_mut() {
                    conn.credit.receive(credit.bytes)?;
                }
                Ok(())
            }
            (Phase::Ack, DaemonBody::Ack(ack)) => self.first_ack(ack.through_seq),
            (Phase::Ready, DaemonBody::Ack(ack)) => self.later_ack(ack.through_seq),
            (Phase::Ready, DaemonBody::Input(input)) => self.input(input, len),
            (Phase::Ready, DaemonBody::Complete(complete)) => {
                // This engine runs Raw-level kernels only, which complete nothing (spec §4.2,
                // §4.8): every question is answered at once.
                let query = host::CompletionQuery::try_from(complete)?;
                let reply = host::CompletionReply::unavailable(query.req);
                if let Some(conn) = self.conn.as_mut() {
                    conn.control.push_back(unsequenced(HostBody::Completions((&reply).into())));
                }
                Ok(())
            }
            (
                Phase::Ready,
                body @ (DaemonBody::Launch(_)
                | DaemonBody::SubmitRun(_)
                | DaemonBody::Resize(_)
                | DaemonBody::Interrupt(_)
                | DaemonBody::Terminate(_)
                | DaemonBody::Kill(_)
                | DaemonBody::WatchScreen(_)),
            ) => self.command(HostCommand::try_from(body)?),
            _ => Err(ProtocolError::Unexpected("a daemon message out of turn")),
        }
    }

    fn acked_through(&self) -> u64 {
        self.unacked.front().map_or(self.next_seq, |entry| entry.seq) - 1
    }

    fn bad_ack(&self, through_seq: u64) -> ProtocolError {
        ProtocolError::BadAck { through_seq, acked: self.acked_through(), sent: self.send_next }
    }

    /// The daemon's first `ack` on a connection: what its store holds. Everything after it is
    /// sent again, in order.
    fn first_ack(&mut self, through_seq: u64) -> Result<(), ProtocolError> {
        if through_seq < self.acked_through() || through_seq >= self.send_next {
            return Err(self.bad_ack(through_seq));
        }
        self.drop_acked(through_seq);
        self.send_next = through_seq + 1;
        self.unsent_bytes = self.unacked.iter().map(|entry| entry.len).sum();
        if let Some(conn) = self.conn.as_mut() {
            conn.phase = Phase::Ready;
        }
        Ok(())
    }

    fn later_ack(&mut self, through_seq: u64) -> Result<(), ProtocolError> {
        if through_seq >= self.send_next {
            return Err(self.bad_ack(through_seq));
        }
        self.drop_acked(through_seq);
        Ok(())
    }

    fn drop_acked(&mut self, through_seq: u64) {
        while self.unacked.front().is_some_and(|entry| entry.seq <= through_seq) {
            if let Some(entry) = self.unacked.pop_front() {
                self.unacked_bytes -= entry.len;
            }
        }
    }

    fn input(&mut self, input: pb::Input, len: u64) -> Result<(), ProtocolError> {
        let Some(conn) = self.conn.as_mut() else { return Ok(()) };
        let window = conn
            .input
            .as_mut()
            .ok_or(ProtocolError::Unexpected("input before the host opened its window"))?;
        window.received(len)?;
        let HostCommand::Input { run, seq, event } =
            HostCommand::try_from(DaemonBody::Input(input))?
        else {
            return Err(ProtocolError::Unexpected("input"));
        };
        event.validate().map_err(|_| ProtocolError::Unexpected("an invalid input event"))?;
        match host::input_consumption(&mut self.input_order, &self.handed, run, seq) {
            Consumption::WhenWritten if self.kernel == KernelPhase::Running => {
                // The modes as of the last byte fed (spec §5.5, ADR-105).
                let modes = self.emulator.as_ref().map(Emulator::modes).unwrap_or_default();
                let bytes = self.encoder.encode(&event, &modes);
                if bytes.is_empty() {
                    conn.credit_to_return += window.consumed(len);
                } else {
                    let credit = Some(WriteCredit { epoch: conn.epoch, bytes: len });
                    self.actions.push_back(Action::Write { bytes, credit });
                }
            }
            _ => conn.credit_to_return += window.consumed(len),
        }
        Ok(())
    }

    fn command(&mut self, command: HostCommand) -> Result<(), ProtocolError> {
        match command {
            HostCommand::Launch { launch, size, raw_run } => self.launch(launch, size, raw_run),
            HostCommand::SubmitRun { run, .. } => {
                // A repetition of the run handed over last is ignored (spec §3.6 "No hidden
                // replay"); a Raw-level kernel takes no other run.
                let mut probe = self.handed;
                match probe.submit(run) {
                    Ok(Submission::AlreadyHandedOver) => Ok(()),
                    _ => Err(ProtocolError::Unexpected("submit_run for a Raw-level kernel")),
                }
            }
            HostCommand::Input { .. } => Err(ProtocolError::Unexpected("input")),
            HostCommand::Resize(size) => {
                self.resize(size);
                Ok(())
            }
            HostCommand::Interrupt(run) => {
                if self.kernel == KernelPhase::Running && self.handed.in_progress() == Some(run) {
                    self.actions.push_back(Action::Interrupt);
                }
                Ok(())
            }
            HostCommand::Terminate => {
                self.end(Action::Terminate);
                Ok(())
            }
            HostCommand::Kill => {
                self.end(Action::Kill);
                Ok(())
            }
            HostCommand::WatchScreen { run, watch } => {
                if let Some(conn) = self.conn.as_mut() {
                    conn.watch.watch(run, watch);
                    let watched = self.raw_run.is_some_and(|raw| conn.watch.may_send(raw));
                    if !watched || (watch && self.raw_run == Some(run)) {
                        // Parts of an earlier update are superseded: by nothing, or by the
                        // reset that a new watch starts with (spec §7.4 kind 3).
                        conn.screen_parts.clear();
                        conn.needs_full = watched;
                    }
                }
                Ok(())
            }
        }
    }

    fn launch(
        &mut self,
        launch: LaunchSpec,
        size: TerminalSize,
        raw_run: Option<RunId>,
    ) -> Result<(), ProtocolError> {
        if self.kernel != KernelPhase::NotLaunched {
            return Err(ProtocolError::Unexpected("a second launch"));
        }
        self.launched = true;
        self.size = size;
        let run = match (launch.level, raw_run) {
            (KernelLevel::Raw, Some(run)) => run,
            (level, _) => {
                tracing::warn!(?level, "only Raw-level kernels are served by this host");
                self.kernel = KernelPhase::Ended;
                self.push_event(&HostEvent::SpawnFailed(FailureReason::Other));
                return Ok(());
            }
        };
        // Nothing was handed over before the first launch, so this executes.
        let _ = self.handed.submit(run);
        self.raw_run = Some(run);
        match Emulator::new(size.cols(), size.rows(), vt::ScreenOptions::default()) {
            Ok(emulator) => self.emulator = Some(emulator),
            Err(error) => {
                tracing::warn!(%error, "the emulator could not be created");
                self.kernel = KernelPhase::Ended;
                self.handed.finished(run);
                self.push_event(&HostEvent::SpawnFailed(FailureReason::Other));
                return Ok(());
            }
        }
        self.cwd.clone_from(&launch.cwd);
        self.kernel = KernelPhase::Spawning;
        self.actions.push_back(Action::Spawn { launch, size });
        Ok(())
    }

    fn resize(&mut self, size: TerminalSize) {
        self.size = size;
        if let Some(emulator) = self.emulator.as_mut() {
            emulator.resize(size.cols(), size.rows());
            self.collect();
            self.screen_dirty = true;
        }
        if matches!(self.kernel, KernelPhase::Spawning | KernelPhase::Running) {
            self.actions.push_back(Action::Resize(size));
        }
    }

    fn end(&mut self, action: Action) {
        match self.kernel {
            KernelPhase::NotLaunched => {
                tracing::info!("the daemon ended the session before launching a kernel");
                self.kernel = KernelPhase::Ended;
            }
            KernelPhase::Spawning | KernelPhase::Running => self.actions.push_back(action),
            KernelPhase::Ended => {}
        }
    }

    /// The input bytes of an [`Action::Write`] were written: its credit returns to the daemon
    /// of its connection, or, for an earlier connection, no longer keeps the input window
    /// closed.
    pub fn written(&mut self, credit: WriteCredit) {
        let current = self.conn.as_ref().is_some_and(|conn| conn.epoch == credit.epoch);
        if current {
            if let Some(conn) = self.conn.as_mut()
                && let Some(window) = conn.input.as_mut()
            {
                conn.credit_to_return += window.consumed(credit.bytes);
            }
            return;
        }
        self.old_input_held = self.old_input_held.saturating_sub(credit.bytes);
        if self.old_input_held == 0
            && let Some(conn) = self.conn.as_mut()
            && conn.input.is_none()
        {
            conn.open_input_window();
        }
    }

    // --- outgoing ---------------------------------------------------------------------------

    /// Whether [`Engine::poll_message`] would return a message now.
    #[must_use]
    pub fn has_message(&self) -> bool {
        let Some(conn) = self.conn.as_ref() else { return false };
        if !conn.control.is_empty() || (conn.input.is_some() && conn.credit_to_return > 0) {
            return true;
        }
        if conn.phase != Phase::Ready {
            return false;
        }
        let fits = |len: u64| conn.credit.available() >= len;
        if conn.screen_parts.front().is_some_and(|(_, len)| fits(*len)) {
            return true;
        }
        self.unacked.get(self.unsent_index()).is_some_and(|entry| !entry.data || fits(entry.len))
    }

    fn unsent_index(&self) -> usize {
        let first = self.unacked.front().map_or(self.next_seq, |entry| entry.seq);
        // `send_next` never falls below the first unacknowledged sequence number.
        (self.send_next - first) as usize
    }

    /// The next frame for the daemon, if one may be sent now: control first, then returned
    /// input credit, then live-screen parts and reliable messages within the daemon's credit.
    /// The driver writes it as it is; a reliable message is the same frame every time it is
    /// sent.
    pub fn poll_message(&mut self) -> Option<Frame> {
        let index = self.unsent_index();
        let conn = self.conn.as_mut()?;
        if let Some(frame) = conn.control.pop_front() {
            return Some(frame);
        }
        if conn.input.is_some() && conn.credit_to_return > 0 {
            let bytes = std::mem::take(&mut conn.credit_to_return);
            return Some(unsequenced(HostBody::Credit(pb::Credit { bytes })));
        }
        if conn.phase != Phase::Ready {
            return None;
        }
        if let Some((_, len)) = conn.screen_parts.front()
            && conn.credit.try_spend(*len)
        {
            return conn.screen_parts.pop_front().map(|(frame, _)| frame);
        }
        let entry = self.unacked.get(index)?;
        if entry.data && !conn.credit.try_spend(entry.len) {
            return None;
        }
        self.send_next += 1;
        self.unsent_bytes -= entry.len;
        Some(entry.frame.clone())
    }

    /// The next action for the driver.
    pub fn poll_action(&mut self) -> Option<Action> {
        self.actions.pop_front()
    }

    fn push_event(&mut self, event: &HostEvent) {
        self.push_reliable(HostBody::from(event));
    }

    fn push_reliable(&mut self, body: HostBody) {
        let data = host::host_message_uses_credit(&body);
        let seq = self.next_seq;
        let (frame, len) = frame(&pb::HostMessage { seq, body: Some(body) });
        self.next_seq += 1;
        self.unacked_bytes += len;
        self.unsent_bytes += len;
        self.unacked.push_back(Reliable { seq, frame, len, data });
    }

    // --- the kernel -------------------------------------------------------------------------

    /// The kernel of [`Action::Spawn`] runs: its run started (spec §6.6).
    pub fn spawned(&mut self, now: Timestamp) {
        self.now = now;
        if self.kernel != KernelPhase::Spawning {
            return;
        }
        self.kernel = KernelPhase::Running;
        if let Some(run) = self.raw_run {
            let cwd = self.cwd.clone();
            // A Raw-level kernel's one run follows no other: nothing was typed ahead of it.
            self.push_event(&HostEvent::RunStarted { run, at: now, cwd, type_ahead_discarded: 0 });
        }
    }

    /// The kernel of [`Action::Spawn`] could not be started (spec §6.6 `Failed`).
    pub fn spawn_failed(&mut self, reason: FailureReason, now: Timestamp) {
        self.now = now;
        if self.kernel != KernelPhase::Spawning {
            return;
        }
        self.kernel = KernelPhase::Ended;
        self.emulator = None;
        if let Some(run) = self.raw_run {
            self.handed.finished(run);
        }
        self.push_event(&HostEvent::SpawnFailed(reason));
    }

    /// Feeds the next pseudoterminal bytes, in order, and returns how many were taken; the
    /// driver offers the rest again once [`Engine::wants_pty_output`] allows. Takes nothing
    /// while that is false.
    pub fn pty_output(&mut self, bytes: &[u8], now: Timestamp) -> usize {
        self.now = now;
        if bytes.is_empty() || !self.wants_pty_output() {
            return 0;
        }
        let Some(emulator) = self.emulator.as_mut() else { return 0 };
        let used = emulator.feed(bytes);
        self.collect();
        self.screen_dirty = true;
        used
    }

    /// The pseudoterminal's output ended: the lines still on the screen become output (spec
    /// §5.3 "When the run ends").
    pub fn pty_closed(&mut self, now: Timestamp) {
        self.now = now;
        if self.eof {
            return;
        }
        self.eof = true;
        if let Some(emulator) = self.emulator.as_mut() {
            let events = emulator.finish_run();
            drop(emulator.take_replies());
            self.push_lines(events);
        }
        self.maybe_end();
    }

    /// The kernel process ended with `exit` (spec §6.6 `Ended`). The session ends once its
    /// output has ended too.
    pub fn kernel_exited(&mut self, exit: KernelExit, now: Timestamp) {
        self.now = now;
        self.exit.get_or_insert(exit);
        self.maybe_end();
    }

    fn maybe_end(&mut self) {
        if self.kernel != KernelPhase::Running || !self.eof {
            return;
        }
        let Some(exit) = self.exit else { return };
        self.kernel = KernelPhase::Ended;
        if let Some(run) = self.raw_run {
            self.handed.finished(run);
        }
        self.emulator = None;
        let at = self.now;
        self.push_event(&HostEvent::KernelExited { exit, at });
    }

    /// Takes what the emulator produced: lines into reliable messages, replies into a write.
    fn collect(&mut self) {
        let Some(emulator) = self.emulator.as_mut() else { return };
        let events = emulator.take_output();
        let replies = emulator.take_replies();
        if !replies.is_empty() && self.kernel == KernelPhase::Running {
            self.actions.push_back(Action::Write { bytes: replies, credit: None });
        }
        self.push_lines(events);
    }

    /// Puts lines into `output` messages of about [`STREAM_TARGET_LEN`] bytes, with consecutive
    /// line indexes (spec §7.2, §7.4 kind 2).
    fn push_lines(&mut self, events: Vec<OutputEvent>) {
        let Some(run) = self.raw_run else { return };
        let mut batch: Vec<common_pb::Line> = Vec::new();
        let mut batch_len = 0usize;
        let mut first = self.next_line;
        for event in events {
            let OutputEvent::Line(line) = event else {
                // Host protocol 1.0 has no "cleared here" marker yet (spec §5.3).
                tracing::trace!("a clear of the screen is not carried by host protocol 1.0");
                continue;
            };
            for segment in convert::segments(&line) {
                let wire = common_pb::Line::from(&segment);
                // The line, its field tag, and its length prefix.
                let len = wire.encoded_len() + 4;
                if batch_len + len > STREAM_TARGET_LEN && !batch.is_empty() {
                    self.push_output(run, first, std::mem::take(&mut batch));
                    first = self.next_line;
                    batch_len = 0;
                }
                batch.push(wire);
                batch_len += len;
                self.next_line += 1;
            }
        }
        if !batch.is_empty() {
            self.push_output(run, first, batch);
        }
    }

    fn push_output(&mut self, run: RunId, first_line: u64, lines: Vec<common_pb::Line>) {
        use pb::output_stream::Stream;
        let stream = Some(pb::OutputStream { stream: Some(Stream::Run(run.to_wire())) });
        let at_ms = self.now.0;
        self.push_reliable(HostBody::Output(pb::OutputLines { stream, first_line, lines, at_ms }));
    }

    // --- the live screen --------------------------------------------------------------------

    /// Lets time pass: produces the next live-screen update when one is due (see
    /// [`Engine::next_deadline`]).
    ///
    /// `now` is the driver's monotonic clock: the time since an origin of its choice, which it
    /// keeps for the engine's life (the session host: its start). It is not the wall clock, so
    /// that a change of the wall clock neither holds nor hurries a screen update (spec §5.3).
    pub fn tick(&mut self, now: Duration) {
        let Some(run) = self.raw_run else { return };
        if self.kernel != KernelPhase::Running {
            return;
        }
        let Some(conn) = self.conn.as_mut() else { return };
        if conn.phase != Phase::Ready
            || !conn.watch.may_send(run)
            || !conn.screen_parts.is_empty()
            || !(self.screen_dirty || conn.needs_full)
        {
            return;
        }
        if self
            .last_screen
            .is_some_and(|last| now < last + Duration::from_millis(SCREEN_INTERVAL_MS))
        {
            return;
        }
        let Some(emulator) = self.emulator.as_mut() else { return };
        if emulator.modes().synchronized_update {
            let since = *self.sync_since.get_or_insert(now);
            if now.saturating_sub(since) < Duration::from_millis(SYNC_TIMEOUT_MS) {
                return;
            }
            emulator.end_synchronized_update();
        }
        self.sync_since = None;
        let update = if conn.needs_full {
            let (cols, rows) = emulator.size();
            let full = vt::ScreenUpdate {
                size: (cols, rows),
                full: true,
                rows: (0..rows).map(|row| (row, emulator.row(row))).collect(),
                cursor: emulator.cursor(),
                modes: emulator.modes(),
            };
            // The emulator's record of what was published follows this state, so the next
            // update is relative to it.
            drop(emulator.take_screen_update());
            full
        } else {
            match emulator.take_screen_update() {
                Some(update) => update,
                None => {
                    self.screen_dirty = false;
                    return;
                }
            }
        };
        let domain = convert::screen_update(run, self.size, &update);
        for part in convert::screen_parts(&domain) {
            conn.screen_parts.push_back(frame(&host_message(HostBody::Screen(part))));
        }
        conn.needs_full = false;
        self.screen_dirty = false;
        self.last_screen = Some(now);
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
