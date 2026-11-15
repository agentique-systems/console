//! The daemon ↔ session host protocol (spec §6.3): versions, typed messages, the reliable
//! sequence that lets a restarted daemon resume (spec §6.8, §10.2, §10.4), and credit-based
//! flow control in both directions (spec §6.5).
//!
//! The schema is `proto/console/host/v1/host.proto` ([`pb`]); its header describes the
//! connection, reliability, and flow-control rules that the helpers here implement.

use console_domain::env::EnvPath;
use console_domain::ids::RunId;
use console_domain::input::InputEvent;
use console_domain::kernel::{FailureReason, KernelExit, KernelLevel, LaunchSpec, TerminalSize};
use console_domain::output::LogicalLine;
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;

use crate::common::convert::{
    ConvertError, WireId, failure_from_wire, failure_to_wire, id, kernel_level_from_wire,
    kernel_level_to_wire, optional_id, optional_id_bytes, run_status_from_wire, run_status_to_wire,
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
/// most credit it grants a host: 1 MB *(tunable)* (spec §10.3).
pub const DAEMON_UNFLUSHED_BUDGET: u64 = 1024 * 1024;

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

/// True when a host message counts against the daemon's credit.
#[must_use]
pub fn host_message_uses_credit(body: &HostBody) -> bool {
    !matches!(body, HostBody::Hello(_) | HostBody::Status(_) | HostBody::Credit(_))
}

/// True when a daemon message counts against the host's credit.
#[must_use]
pub fn daemon_message_uses_credit(body: &DaemonBody) -> bool {
    !matches!(
        body,
        DaemonBody::Error(_) | DaemonBody::HelloAck(_) | DaemonBody::Credit(_) | DaemonBody::Ack(_)
    )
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

/// Credit one side holds for sending to the other, in bytes (spec §6.3, §6.5). Grants add up;
/// a message is sent only while its length fits.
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

    /// Adds a grant from the receiver.
    pub fn grant(&mut self, bytes: u64) {
        self.available = self.available.saturating_add(bytes);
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
                HostEvent::KernelHello { level, cwd: hello.cwd.map(Into::into) }
            }
            HostBody::RunStarted(s) => HostEvent::RunStarted {
                run: id("run", &s.run)?,
                at: Timestamp(s.at_ms),
                cwd: s.cwd.map(Into::into),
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
                    cwd: f.cwd.map(Into::into),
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
