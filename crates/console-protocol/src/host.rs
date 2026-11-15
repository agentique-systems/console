//! The daemon ↔ session host protocol (spec §6.3): versions, typed messages, the reliable
//! sequence that lets a restarted daemon resume (spec §6.8, §10.2, §10.4), and credit-based
//! flow control in both directions (spec §6.5).
//!
//! The schema is `proto/console/host/v1/host.proto` ([`pb`]); its header describes the
//! connection, reliability, and flow-control rules that the helpers here implement.

use console_domain::env::EnvPath;
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_domain::kernel::{FailureReason, KernelExit, KernelLevel, LaunchSpec, TerminalSize};
use console_domain::output::LogicalLine;
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;

use crate::common::MAX_FRAME_LEN;
use crate::common::convert::{
    ConvertError, WireId, failure_from_wire, failure_to_wire, id, kernel_level_from_wire,
    kernel_level_to_wire, optional_id, optional_id_bytes, optional_path, run_status_from_wire,
    run_status_to_wire,
};
use crate::common::error::{ErrorCode, RemoteError};
use crate::common::handshake::ClientKind;
use crate::version::ProtocolVersion;

/// Generated types of package `console.host.v1`.
pub use crate::wire::console::host::v1 as pb;

use pb::daemon_message::Body as DaemonBody;
use pb::host_message::Body as HostBody;

/// The host protocol version this build implements.
pub const CURRENT: ProtocolVersion = ProtocolVersion::new(1, 0);

/// Versions a daemon of this build serves. A daemon supports the current and the previous host
/// protocol major, so that it reconnects to the hosts of the release before (spec §6.8); 1 is
/// the first major, so there is no previous one yet.
pub const DAEMON_SUPPORTED: &[ProtocolVersion] = &[CURRENT];

/// Versions a session host of this build speaks.
pub const HOST_SUPPORTED: &[ProtocolVersion] = &[CURRENT];

/// The client kinds a session host's endpoint conversation accepts: the host itself.
pub const ACCEPTED_KINDS: &[ClientKind] = &[ClientKind::Host];

/// Most bytes of unacknowledged output a session host keeps; beyond it the host stops reading
/// the pseudoterminal: 8 MB *(tunable)* (spec §10.3).
pub const HOST_UNACKED_BUDGET: u64 = 8 * 1024 * 1024;

/// Most bytes of a kernel session's output the daemon holds before flushing them, and so the
/// most credit it grants a host at once: 1 MB *(tunable)* (spec §10.3).
pub const DAEMON_UNFLUSHED_BUDGET: u64 = 1024 * 1024;

/// The smallest credit grant: the frame limit, so the next data message always fits once a grant
/// arrives (spec §6.5: credit never deadlocks a connection).
pub const MIN_CREDIT_GRANT: u64 = MAX_FRAME_LEN as u64;

// The daemon's largest grant is a valid grant.
const _: () = assert!(DAEMON_UNFLUSHED_BUDGET >= MIN_CREDIT_GRANT);

/// True for the host messages that carry a reliable sequence number.
#[must_use]
pub fn is_reliable(body: &HostBody) -> bool {
    matches!(
        body,
        HostBody::KernelHello(_)
            | HostBody::RunStarted(_)
            | HostBody::RunFinished(_)
            | HostBody::Output(_)
            | HostBody::KernelExited(_)
            | HostBody::SpawnFailed(_)
    )
}

/// True when a host message counts against the credit the daemon granted: only data, `output`
/// and `screen`. Control never waits for credit (spec §6.5).
#[must_use]
pub fn host_message_uses_credit(body: &HostBody) -> bool {
    matches!(body, HostBody::Output(_) | HostBody::Screen(_))
}

/// True when a daemon message counts against the credit the host granted: only `input`.
/// `launch`, `submit_run`, `resize`, `interrupt`, `terminate`, `kill`, `watch_screen`, `credit`,
/// and `ack` never wait for credit, so an interrupt reaches a program that reads no input.
#[must_use]
pub fn daemon_message_uses_credit(body: &DaemonBody) -> bool {
    matches!(body, DaemonBody::Input(_))
}

/// Checks a host message: it has a body, and a reliable message carries a non-zero sequence
/// number while every other carries 0.
pub fn check_host_message(message: &pb::HostMessage) -> Result<(), RemoteError> {
    let Some(body) = &message.body else {
        return Err(RemoteError::new(ErrorCode::Unsupported, "host message without a body"));
    };
    if is_reliable(body) == (message.seq == 0) {
        return Err(RemoteError::new(
            ErrorCode::Unsupported,
            "sequence number does not match the message",
        ));
    }
    Ok(())
}

/// What a receiver does with a reliable message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The next message: apply it.
    New,
    /// Already received (resent after a reconnect): ignore it.
    Duplicate,
}

/// A reliable message arrived out of order: a protocol error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected reliable message {expected}, got {got}")]
pub struct SequenceGap {
    /// The next sequence number.
    pub expected: u64,
    /// The one received.
    pub got: u64,
}

/// The daemon's side of the reliable sequence of one session host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReliableReceiver {
    last: u64,
}

impl ReliableReceiver {
    /// A receiver that has everything up to `stored` (0: nothing), as the daemon's store says.
    /// The daemon sends `Ack { through_seq: stored }` so the host resends from `stored + 1`.
    #[must_use]
    pub const fn new(stored: u64) -> Self {
        Self { last: stored }
    }

    /// The last sequence number received.
    #[must_use]
    pub const fn last(&self) -> u64 {
        self.last
    }

    /// Classifies a reliable message by its sequence number.
    pub fn receive(&mut self, seq: u64) -> Result<Delivery, SequenceGap> {
        if seq == 0 || seq > self.last + 1 {
            return Err(SequenceGap { expected: self.last + 1, got: seq });
        }
        if seq <= self.last {
            return Ok(Delivery::Duplicate);
        }
        self.last = seq;
        Ok(Delivery::New)
    }
}

/// A credit grant smaller than [`MIN_CREDIT_GRANT`]: a protocol error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("credit grant of {0} bytes is below the frame limit")]
pub struct SmallGrant(pub u64);

/// Credit one side holds for sending data to the other, in bytes (spec §6.3, §6.5). Grants add
/// up; a data message is sent only while its length fits. Credit belongs to one connection:
/// every connection starts from [`Credit::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Credit {
    available: u64,
}

impl Credit {
    /// No credit.
    #[must_use]
    pub const fn new() -> Self {
        Self { available: 0 }
    }

    /// Bytes that may still be sent.
    #[must_use]
    pub const fn available(&self) -> u64 {
        self.available
    }

    /// Adds a grant from the receiver; a grant below [`MIN_CREDIT_GRANT`] is refused.
    pub fn grant(&mut self, bytes: u64) -> Result<(), SmallGrant> {
        if bytes < MIN_CREDIT_GRANT {
            return Err(SmallGrant(bytes));
        }
        self.available = self.available.saturating_add(bytes);
        Ok(())
    }

    /// Spends `len` bytes if they fit; returns whether the message may be sent.
    pub fn try_spend(&mut self, len: u64) -> bool {
        match self.available.checked_sub(len) {
            Some(left) => {
                self.available = left;
                true
            }
            None => false,
        }
    }
}

/// What a (re)connecting daemon learns from its session host (spec §6.8, §10.4): sent once,
/// right after the handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostStatus {
    /// The kernel session the host serves.
    pub kernel_session: KernelSessionId,
    /// The kernel was launched; a host that was not waits for `launch`.
    pub launched: bool,
    /// The sequence number the host's next new reliable message will carry (at least 1).
    pub next_seq: u64,
    /// The terminal size in effect.
    pub size: TerminalSize,
    /// The run handed to the kernel and not yet finished, started or not.
    pub run: Option<RunId>,
    /// The last input sequence number applied (0: none).
    pub last_input_seq: u64,
}

impl From<&HostStatus> for pb::HostStatus {
    fn from(status: &HostStatus) -> Self {
        pb::HostStatus {
            kernel_session: status.kernel_session.to_wire(),
            launched: status.launched,
            next_seq: status.next_seq,
            size: Some(status.size.into()),
            run: optional_id_bytes(status.run),
            last_input_seq: status.last_input_seq,
        }
    }
}

impl TryFrom<pb::HostStatus> for HostStatus {
    type Error = ConvertError;

    fn try_from(status: pb::HostStatus) -> Result<Self, ConvertError> {
        let run = optional_id("run", &status.run)?;
        if status.next_seq == 0 {
            return Err(ConvertError::OutOfRange("next_seq"));
        }
        if run.is_some() && !status.launched {
            return Err(ConvertError::Invalid {
                field: "run",
                reason: "a run before launch".into(),
            });
        }
        Ok(HostStatus {
            kernel_session: id("kernel_session", &status.kernel_session)?,
            launched: status.launched,
            next_seq: status.next_seq,
            size: status.size.ok_or(ConvertError::Missing("size"))?.try_into()?,
            run,
            last_input_seq: status.last_input_seq,
        })
    }
}

/// What the session host does with a `submit_run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submission {
    /// Hand the run to the kernel.
    Execute,
    /// The run was handed over already (a daemon repeating it after a reconnect): ignore it,
    /// never execute it twice (spec §3.6 "No hidden replay").
    AlreadyHandedOver,
}

/// A `submit_run` for another run while one is in progress: a protocol error (spec §3.6: one
/// run at a time).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("run {submitted} submitted while run {current} is in progress")]
pub struct RunInProgress {
    /// The run in progress.
    pub current: RunId,
    /// The run submitted.
    pub submitted: RunId,
}

/// The session host's record of the run it handed to the kernel, which makes `submit_run`
/// idempotent across daemon reconnects. The host keeps it for its whole lifetime; a Raw-level
/// kernel's run counts as handed over at `launch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HandedRun {
    last: Option<RunId>,
    in_progress: bool,
}

impl HandedRun {
    /// Nothing handed over yet.
    #[must_use]
    pub const fn new() -> Self {
        Self { last: None, in_progress: false }
    }

    /// The run in progress, for [`HostStatus::run`].
    #[must_use]
    pub fn in_progress(&self) -> Option<RunId> {
        self.last.filter(|_| self.in_progress)
    }

    /// Decides on a `submit_run`: execute it, ignore a repetition of the run handed over last,
    /// or refuse another run while one is in progress.
    pub fn submit(&mut self, run: RunId) -> Result<Submission, RunInProgress> {
        if self.last == Some(run) {
            return Ok(Submission::AlreadyHandedOver);
        }
        if let Some(current) = self.in_progress() {
            return Err(RunInProgress { current, submitted: run });
        }
        self.last = Some(run);
        self.in_progress = true;
        Ok(Submission::Execute)
    }

    /// The run ended (its `run_finished` was sent).
    pub fn finished(&mut self, run: RunId) {
        if self.last == Some(run) {
            self.in_progress = false;
        }
    }
}

/// The input order of one kernel session (spec §4.6: one monotonic sequence number), which
/// continues across daemon connections from [`HostStatus::last_input_seq`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InputSequence {
    last: u64,
}

impl InputSequence {
    /// The order after `last_input_seq` (0: nothing applied yet).
    #[must_use]
    pub const fn continuing_after(last_input_seq: u64) -> Self {
        Self { last: last_input_seq }
    }

    /// The last sequence number assigned or applied.
    #[must_use]
    pub const fn last(&self) -> u64 {
        self.last
    }

    /// Daemon side: assigns the number of the next input event.
    pub fn assign(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    /// Host side: whether to apply an event with this number. Only a number greater than the
    /// last applied is applied, so no event is typed twice.
    pub fn accept(&mut self, seq: u64) -> bool {
        if seq <= self.last {
            return false;
        }
        self.last = seq;
        true
    }
}

/// The output stream lines belong to (spec §4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputStream {
    /// The output of a run.
    Run(RunId),
    /// The kernel's startup output (spec §4.4 item 7).
    Startup,
    /// A burst of background output, numbered from 1 (spec §4.5 rule 2).
    Background(u64),
}

/// A reliable message from the session host: everything the daemon records about the kernel
/// session (spec §6.2 "run events, output lines"; §6.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// The kernel is ready at `level` (never Raw).
    KernelHello {
        /// The level achieved (spec §4.2).
        level: KernelLevel,
        /// The kernel's working directory.
        cwd: Option<EnvPath>,
    },
    /// A run's start marker arrived.
    RunStarted {
        /// The run.
        run: RunId,
        /// When.
        at: Timestamp,
        /// The working directory at the start.
        cwd: Option<EnvPath>,
    },
    /// A run ended.
    RunFinished {
        /// The run.
        run: RunId,
        /// When.
        at: Timestamp,
        /// A final status.
        status: RunStatus,
        /// The working directory at the end.
        cwd: Option<EnvPath>,
        /// The run used the alternate screen.
        interactive: bool,
    },
    /// Lines appended to a stream.
    Output {
        /// The stream.
        stream: OutputStream,
        /// Index of the first line.
        first_line: u64,
        /// The lines.
        lines: Vec<LogicalLine>,
        /// When they were produced.
        at: Timestamp,
    },
    /// The kernel process ended.
    KernelExited {
        /// How.
        exit: KernelExit,
        /// When.
        at: Timestamp,
    },
    /// The kernel could not start.
    SpawnFailed(FailureReason),
}

/// A command from the daemon to its session host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommand {
    /// Start the kernel; `raw_run` names the one run of a Raw-level kernel.
    Launch {
        /// What to start.
        launch: LaunchSpec,
        /// Its terminal size.
        size: TerminalSize,
        /// The run of a Raw-level kernel; `None` otherwise.
        raw_run: Option<RunId>,
    },
    /// Hand the next run to the kernel.
    SubmitRun {
        /// The run.
        run: RunId,
        /// Exactly the text to execute.
        text: String,
    },
    /// An input event for the running run, with its place in the input order.
    Input {
        /// The run the event is meant for.
        run: RunId,
        /// Its sequence number (spec §4.6).
        seq: u64,
        /// The event.
        event: InputEvent,
    },
    /// The terminal size in effect.
    Resize(TerminalSize),
    /// Interrupt the run's foreground program.
    Interrupt(RunId),
    /// End the kernel gracefully.
    Terminate,
    /// End the kernel forcibly.
    Kill,
    /// Start or stop sending the run's live screen.
    WatchScreen {
        /// The run.
        run: RunId,
        /// Start (`true`) or stop.
        watch: bool,
    },
}

fn path_to_wire(
    path: Option<&EnvPath>,
) -> Result<Option<crate::common::pb::EnvPath>, ConvertError> {
    path.map(TryInto::try_into).transpose()
}

impl TryFrom<&HostEvent> for HostBody {
    type Error = ConvertError;

    fn try_from(event: &HostEvent) -> Result<Self, ConvertError> {
        Ok(match event {
            HostEvent::KernelHello { level, cwd } => HostBody::KernelHello(pb::KernelHello {
                level: kernel_level_to_wire(*level),
                cwd: path_to_wire(cwd.as_ref())?,
            }),
            HostEvent::RunStarted { run, at, cwd } => HostBody::RunStarted(pb::RunStarted {
                run: run.to_wire(),
                at_ms: at.0,
                cwd: path_to_wire(cwd.as_ref())?,
            }),
            HostEvent::RunFinished { run, at, status, cwd, interactive } => {
                let (status, exit_code) = run_status_to_wire(*status);
                HostBody::RunFinished(pb::RunFinished {
                    run: run.to_wire(),
                    at_ms: at.0,
                    status,
                    exit_code,
                    cwd: path_to_wire(cwd.as_ref())?,
                    interactive: *interactive,
                })
            }
            HostEvent::Output { stream, first_line, lines, at } => {
                use pb::output_stream::Stream;
                let stream = match stream {
                    OutputStream::Run(run) => Stream::Run(run.to_wire()),
                    OutputStream::Startup => Stream::Startup(true),
                    OutputStream::Background(burst) => Stream::BackgroundBurst(*burst),
                };
                HostBody::Output(pb::OutputLines {
                    stream: Some(pb::OutputStream { stream: Some(stream) }),
                    first_line: *first_line,
                    lines: lines.iter().map(Into::into).collect(),
                    at_ms: at.0,
                })
            }
            HostEvent::KernelExited { exit, at } => {
                HostBody::KernelExited(pb::KernelExited { exit: Some((*exit).into()), at_ms: at.0 })
            }
            HostEvent::SpawnFailed(reason) => {
                HostBody::SpawnFailed(pb::SpawnFailed { reason: failure_to_wire(*reason) })
            }
        })
    }
}

impl TryFrom<HostBody> for HostEvent {
    type Error = ConvertError;

    fn try_from(body: HostBody) -> Result<Self, ConvertError> {
        let event = match body {
            HostBody::KernelHello(hello) => {
                let level = kernel_level_from_wire(hello.level)?;
                if level == KernelLevel::Raw {
                    return Err(ConvertError::Invalid {
                        field: "level",
                        reason: "a Raw-level kernel has no Hello".into(),
                    });
                }
                HostEvent::KernelHello { level, cwd: optional_path(hello.cwd)? }
            }
            HostBody::RunStarted(s) => HostEvent::RunStarted {
                run: id("run", &s.run)?,
                at: Timestamp(s.at_ms),
                cwd: optional_path(s.cwd)?,
            },
            HostBody::RunFinished(f) => {
                let status = run_status_from_wire(f.status, f.exit_code)?;
                if !status.is_finished() {
                    return Err(ConvertError::Invalid {
                        field: "status",
                        reason: "not a final status".into(),
                    });
                }
                HostEvent::RunFinished {
                    run: id("run", &f.run)?,
                    at: Timestamp(f.at_ms),
                    status,
                    cwd: optional_path(f.cwd)?,
                    interactive: f.interactive,
                }
            }
            HostBody::Output(o) => {
                use pb::output_stream::Stream;
                let stream =
                    match o.stream.and_then(|s| s.stream).ok_or(ConvertError::Missing("stream"))? {
                        Stream::Run(run) => OutputStream::Run(id("stream.run", &run)?),
                        Stream::Startup(true) => OutputStream::Startup,
                        Stream::BackgroundBurst(burst) if burst > 0 => {
                            OutputStream::Background(burst)
                        }
                        Stream::Startup(false) | Stream::BackgroundBurst(_) => {
                            return Err(ConvertError::OutOfRange("stream"));
                        }
                    };
                HostEvent::Output {
                    stream,
                    first_line: o.first_line,
                    lines: o.lines.into_iter().map(TryInto::try_into).collect::<Result<_, _>>()?,
                    at: Timestamp(o.at_ms),
                }
            }
            HostBody::KernelExited(e) => HostEvent::KernelExited {
                exit: e.exit.ok_or(ConvertError::Missing("exit"))?.try_into()?,
                at: Timestamp(e.at_ms),
            },
            HostBody::SpawnFailed(f) => HostEvent::SpawnFailed(failure_from_wire(f.reason)?),
            HostBody::Hello(_)
            | HostBody::Status(_)
            | HostBody::Credit(_)
            | HostBody::Screen(_) => {
                return Err(ConvertError::Invalid {
                    field: "body",
                    reason: "not a reliable host event".into(),
                });
            }
        };
        Ok(event)
    }
}

impl TryFrom<&HostCommand> for DaemonBody {
    type Error = ConvertError;

    fn try_from(command: &HostCommand) -> Result<Self, ConvertError> {
        Ok(match command {
            HostCommand::Launch { launch, size, raw_run } => DaemonBody::Launch(pb::Launch {
                launch: Some(launch.try_into()?),
                size: Some((*size).into()),
                raw_run: optional_id_bytes(*raw_run),
            }),
            HostCommand::SubmitRun { run, text } => {
                DaemonBody::SubmitRun(pb::SubmitRun { run: run.to_wire(), text: text.clone() })
            }
            HostCommand::Input { run, seq, event } => DaemonBody::Input(pb::Input {
                run: run.to_wire(),
                seq: *seq,
                event: Some(event.into()),
            }),
            HostCommand::Resize(size) => {
                DaemonBody::Resize(pb::Resize { size: Some((*size).into()) })
            }
            HostCommand::Interrupt(run) => {
                DaemonBody::Interrupt(pb::Interrupt { run: run.to_wire() })
            }
            HostCommand::Terminate => DaemonBody::Terminate(pb::Terminate {}),
            HostCommand::Kill => DaemonBody::Kill(pb::Kill {}),
            HostCommand::WatchScreen { run, watch } => {
                DaemonBody::WatchScreen(pb::WatchScreen { run: run.to_wire(), watch: *watch })
            }
        })
    }
}

impl TryFrom<DaemonBody> for HostCommand {
    type Error = ConvertError;

    fn try_from(body: DaemonBody) -> Result<Self, ConvertError> {
        let size =
            |size: Option<crate::common::pb::TerminalSize>| -> Result<TerminalSize, ConvertError> {
                size.ok_or(ConvertError::Missing("size"))?.try_into()
            };
        Ok(match body {
            DaemonBody::Launch(l) => {
                let launch: LaunchSpec =
                    l.launch.ok_or(ConvertError::Missing("launch"))?.try_into()?;
                let raw_run = optional_id("raw_run", &l.raw_run)?;
                if raw_run.is_some() != (launch.level == KernelLevel::Raw) {
                    return Err(ConvertError::Invalid {
                        field: "raw_run",
                        reason: "required exactly for a Raw-level kernel".into(),
                    });
                }
                HostCommand::Launch { launch, size: size(l.size)?, raw_run }
            }
            DaemonBody::SubmitRun(s) => {
                HostCommand::SubmitRun { run: id("run", &s.run)?, text: s.text }
            }
            DaemonBody::Input(i) => HostCommand::Input {
                run: id("run", &i.run)?,
                seq: i.seq,
                event: i.event.ok_or(ConvertError::Missing("event"))?.try_into()?,
            },
            DaemonBody::Resize(r) => HostCommand::Resize(size(r.size)?),
            DaemonBody::Interrupt(i) => HostCommand::Interrupt(id("run", &i.run)?),
            DaemonBody::Terminate(_) => HostCommand::Terminate,
            DaemonBody::Kill(_) => HostCommand::Kill,
            DaemonBody::WatchScreen(w) => {
                HostCommand::WatchScreen { run: id("run", &w.run)?, watch: w.watch }
            }
            DaemonBody::Error(_)
            | DaemonBody::HelloAck(_)
            | DaemonBody::Credit(_)
            | DaemonBody::Ack(_) => {
                return Err(ConvertError::Invalid {
                    field: "body",
                    reason: "not a host command".into(),
                });
            }
        })
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
