//! `it-upgrade`: the helper programs of the upgrade scenarios (`tests/upgrade.rs`; spec §6.8,
//! Scenario R).
//!
//! * `it-upgrade tick <period ms>` — a kernel that prints `tick 0`, `tick 1`, … one line every
//!   period until it is ended, for at most [`LIFETIME`].
//! * `it-upgrade --channel <channel> --kernel-session <id> --registry-dir <dir>` (the command
//!   line a daemon starts its session host with, `consoled::hosts::HostCommandLine`) — the
//!   session host of the build before this one: it speaks host protocol 1.0 only, one minor
//!   below this build's hosts. Installed as `console-host` in a build directory, it is what
//!   that build's daemon starts, and like any session host it holds that build in use while it
//!   runs (`console_platform::builds`). It serves Full-level launches and plays the kernel itself:
//!   `kernel_hello`, and for every `submit_run` the run's start, one line `ran: <text>`, and its
//!   end with status 0; except the run `read`, which stays running and prints `got: <text>` for
//!   every text `input` above the last input sequence number applied, until the text is `end`.
//!   It keeps every reliable message until a daemon has acknowledged it and
//!   resends the rest to the next daemon (`docs/protocols/host.md` "Reliability"), sends output
//!   only within the daemon's credit, and exits once the end of its session is acknowledged. A
//!   message that host protocol 1.0 does not have (`complete`) ends it with an error: a daemon
//!   must never send one to a 1.0 host.
//!
//! Both end by themselves after [`LIFETIME`], so neither outlives a test that crashed.

use std::collections::VecDeque;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr as _;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_domain::kernel::{FailureReason, KernelExit, KernelLevel, TerminalSize};
use console_domain::output::{LogicalLine, StyledText};
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use console_platform::builds;
use console_platform::ipc::{
    Connection, FrameReader, FrameWriter, HostEndpoint, IpcError, Listener,
};
use console_platform::registry::{Registration, register, unregister};
use console_protocol::Channel;
use console_protocol::common::codec;
use console_protocol::common::handshake::{ClientKind, check_ack, hello};
use console_protocol::host::{self, HostCommand, HostEvent, HostStatus, OutputStream, pb};
use prost::Message as _;
use tokio::io::{ReadHalf, WriteHalf};

use pb::daemon_message::Body as DaemonBody;
use pb::host_message::Body as HostBody;

/// The longest either role runs.
const LIFETIME: Duration = Duration::from_secs(300);

/// How long a new connection may take to answer the old host's `hello`.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(5);

/// The host protocol version the old host speaks.
const OLD_VERSION: console_protocol::ProtocolVersion = host::V1_0;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("tick") => tick(&args[1..]),
        Some("--channel") => match OldHostOptions::parse(&args) {
            Ok(options) => old_host(&options),
            Err(error) => {
                eprintln!("it-upgrade: {error}");
                ExitCode::from(2)
            }
        },
        _ => {
            eprintln!("usage: it-upgrade tick <period ms> | it-upgrade --channel <c> ...");
            ExitCode::from(2)
        }
    }
}

/// The ticking kernel (see the module documentation).
fn tick(args: &[String]) -> ExitCode {
    let period = Duration::from_millis(args.first().and_then(|ms| ms.parse().ok()).unwrap_or(20));
    let deadline = Instant::now() + LIFETIME;
    let mut out = std::io::stdout().lock();
    let mut n: u64 = 0;
    while Instant::now() < deadline {
        if writeln!(out, "tick {n}").and_then(|()| out.flush()).is_err() {
            return ExitCode::from(1);
        }
        n += 1;
        std::thread::sleep(period);
    }
    ExitCode::SUCCESS
}

/// The command line of the old host.
struct OldHostOptions {
    channel: Channel,
    kernel_session: KernelSessionId,
    registry_dir: PathBuf,
}

impl OldHostOptions {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut channel = None;
        let mut kernel_session = None;
        let mut registry_dir = None;
        let mut rest = args.iter();
        while let Some(flag) = rest.next() {
            let value = rest.next().ok_or_else(|| format!("{flag} needs a value"))?;
            match flag.as_str() {
                "--channel" => {
                    channel = Some(Channel::new(value.clone()).map_err(|e| e.to_string())?)
                }
                "--kernel-session" => {
                    kernel_session = Some(
                        KernelSessionId::from_str(value).map_err(|_| "not a kernel session ID")?,
                    );
                }
                "--registry-dir" => registry_dir = Some(PathBuf::from(value)),
                other => return Err(format!("unknown option {other}")),
            }
        }
        Ok(Self {
            channel: channel.ok_or("--channel is required")?,
            kernel_session: kernel_session.ok_or("--kernel-session is required")?,
            registry_dir: registry_dir.ok_or("--registry-dir is required")?,
        })
    }
}

/// Runs the old host to its end: 0 when its session ended and was acknowledged.
fn old_host(options: &OldHostOptions) -> ExitCode {
    // Like any session host, it holds its build in use while it runs (spec §6.8).
    let _build = match builds::hold_current() {
        Ok(build) => build,
        Err(error) => {
            eprintln!("it-upgrade: {error}");
            return ExitCode::from(1);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("it-upgrade: no runtime: {error}");
            return ExitCode::from(1);
        }
    };
    let endpoint = HostEndpoint::new(options.kernel_session);
    // A host binds before it registers and unregisters after it stopped listening, so a
    // registration whose endpoint is not served is always stale (`consoled::hosts::discover`).
    let result = runtime.block_on(async {
        let mut listener =
            Listener::bind_host(&endpoint).map_err(|error| format!("endpoint: {error}"))?;
        let registration = Registration::of_this_process(options.kernel_session);
        register(&options.registry_dir, &registration)
            .map_err(|error| format!("registration: {error}"))?;
        let mut host = OldHost::new(options.channel.clone(), options.kernel_session);
        let served = host.serve(&mut listener).await;
        drop(listener);
        let _ = unregister(&options.registry_dir, options.kernel_session);
        served
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("it-upgrade: the old host failed: {error}");
            ExitCode::from(1)
        }
    }
}

fn now() -> Timestamp {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

fn unsequenced(body: HostBody) -> pb::HostMessage {
    pb::HostMessage { seq: 0, body: Some(body) }
}

/// One daemon connection of the old host.
struct Daemon {
    reader: FrameReader<ReadHalf<Connection>>,
    writer: FrameWriter<WriteHalf<Connection>>,
    /// Output credit the daemon granted and this host has not used.
    credit: u64,
    /// Reliable messages through this sequence number were sent on this connection or are
    /// acknowledged.
    sent_through: u64,
    /// The daemon's first `ack` arrived: what follows it is sent.
    resumed: bool,
    /// Input credit to return.
    input_consumed: u64,
}

/// The old host's session (see the module documentation).
struct OldHost {
    channel: Channel,
    kernel_session: KernelSessionId,
    launched: bool,
    /// The run handed to the kernel last.
    last_run: Option<RunId>,
    /// The `read` run in progress, and the lines it printed.
    reading: Option<(RunId, u64)>,
    /// The sequence number of the session's last reliable message, once queued.
    exit_seq: Option<u64>,
    /// The session ended before it was launched: nothing to acknowledge.
    abandoned: bool,
    next_seq: u64,
    acked: u64,
    unacked: VecDeque<pb::HostMessage>,
    last_input_seq: u64,
}

impl OldHost {
    fn new(channel: Channel, kernel_session: KernelSessionId) -> Self {
        Self {
            channel,
            kernel_session,
            launched: false,
            last_run: None,
            reading: None,
            exit_seq: None,
            abandoned: false,
            next_seq: 1,
            acked: 0,
            unacked: VecDeque::new(),
            last_input_seq: 0,
        }
    }

    fn done(&self) -> bool {
        self.abandoned || self.exit_seq.is_some_and(|seq| self.acked >= seq)
    }

    fn status(&self) -> HostStatus {
        HostStatus {
            kernel_session: self.kernel_session,
            launched: self.launched,
            next_seq: self.next_seq,
            size: TerminalSize::clamped(80, 24),
            run: self.reading.map(|(run, _)| run),
            last_input_seq: self.last_input_seq,
        }
    }

    /// Queues a reliable message.
    fn push(&mut self, event: &HostEvent) {
        let message = pb::HostMessage { seq: self.next_seq, body: Some(HostBody::from(event)) };
        if matches!(event, HostEvent::KernelExited { .. } | HostEvent::SpawnFailed(_)) {
            self.exit_seq = Some(message.seq);
        }
        self.next_seq += 1;
        self.unacked.push_back(message);
    }

    async fn serve(&mut self, listener: &mut Listener) -> Result<(), String> {
        let mut daemon: Option<Daemon> = None;
        let lifetime = tokio::time::sleep(LIFETIME);
        tokio::pin!(lifetime);
        while !self.done() {
            tokio::select! {
                accepted = listener.accept() => {
                    // A connection becomes the daemon's only once it answered with a
                    // `hello_ack` this host accepts; a probe that closes changes nothing.
                    if let Ok(connection) = accepted
                        && let Some(new) = self.handshake(connection).await
                    {
                        daemon = Some(new);
                    }
                }
                received = next_message(&mut daemon) => match received {
                    Ok(Some((message, len))) => {
                        if let Some(current) = daemon.as_mut() {
                            self.handle(current, message, len)?;
                        }
                    }
                    Ok(None) | Err(_) => daemon = None,
                },
                () = &mut lifetime => return Err("its lifetime is over".into()),
            }
            if let Some(current) = daemon.as_mut()
                && self.pump(current).await.is_err()
            {
                daemon = None;
            }
        }
        Ok(())
    }

    /// Greets a new connection; the daemon connection when it answers as one of this channel
    /// that speaks host protocol 1.0. Then the host's status and its input window follow.
    async fn handshake(&self, connection: Connection) -> Option<Daemon> {
        let (read, write) = tokio::io::split(connection);
        let mut reader = FrameReader::new(read, codec());
        let mut writer = FrameWriter::new(write, codec());
        let greeting = hello(ClientKind::Host, "it-upgrade old host", &[OLD_VERSION], &[]);
        writer.write(&unsequenced(HostBody::Hello(greeting))).await.ok()?;
        let answer = tokio::time::timeout(HANDSHAKE_WAIT, reader.read::<pb::DaemonMessage>());
        let Some(DaemonBody::HelloAck(ack)) = answer.await.ok()?.ok()??.body else { return None };
        let accepted = check_ack(&ack, &[OLD_VERSION]).ok()?;
        if accepted.channel != self.channel || accepted.negotiated != OLD_VERSION {
            return None;
        }
        let status = pb::HostStatus::from(&self.status());
        writer.write(&unsequenced(HostBody::Status(status))).await.ok()?;
        let window = pb::Credit { bytes: host::HOST_INPUT_WINDOW };
        writer.write(&unsequenced(HostBody::Credit(window))).await.ok()?;
        Some(Daemon {
            reader,
            writer,
            credit: 0,
            sent_through: 0,
            resumed: false,
            input_consumed: 0,
        })
    }

    /// Handles one message of the daemon; an error is a violation of host protocol 1.0.
    fn handle(
        &mut self,
        daemon: &mut Daemon,
        message: pb::DaemonMessage,
        len: u64,
    ) -> Result<(), String> {
        let body = message.body.ok_or("a daemon message without a body")?;
        match body {
            DaemonBody::Ack(ack) => {
                if ack.through_seq >= self.next_seq {
                    return Err(format!("ack of {} never sent", ack.through_seq));
                }
                self.acked = self.acked.max(ack.through_seq);
                while self.unacked.front().is_some_and(|message| message.seq <= self.acked) {
                    self.unacked.pop_front();
                }
                daemon.resumed = true;
                daemon.sent_through = daemon.sent_through.max(self.acked);
            }
            DaemonBody::Credit(credit) => daemon.credit += credit.bytes,
            DaemonBody::Complete(_) => return Err("`complete` on a 1.0 connection".into()),
            DaemonBody::HelloAck(_) | DaemonBody::Error(_) => {
                return Err("a handshake message after the handshake".into());
            }
            command => match HostCommand::try_from(command).map_err(|error| error.to_string())? {
                HostCommand::Launch { launch, .. } => {
                    if self.launched {
                        return Err("a second launch".into());
                    }
                    self.launched = true;
                    if launch.level == KernelLevel::Full {
                        self.push(&HostEvent::KernelHello {
                            level: KernelLevel::Full,
                            cwd: None,
                            wsl: None,
                        });
                    } else {
                        self.push(&HostEvent::SpawnFailed(FailureReason::Other));
                    }
                }
                HostCommand::SubmitRun { run, text } => self.submit(run, &text)?,
                HostCommand::Input { run, seq, event } => {
                    daemon.input_consumed += len;
                    self.input(run, seq, &event)?;
                }
                HostCommand::Terminate | HostCommand::Kill => {
                    if !self.launched {
                        self.abandoned = true;
                    } else if self.exit_seq.is_none() {
                        self.reading = None;
                        self.push(&HostEvent::KernelExited {
                            exit: KernelExit::Code(0),
                            at: now(),
                        });
                    }
                }
                HostCommand::Resize(_)
                | HostCommand::Interrupt(_)
                | HostCommand::WatchScreen { .. } => {}
            },
        }
        Ok(())
    }

    /// Runs a command: its start, then one line and its end at once, or (`read`) nothing more
    /// until its input ends it.
    fn submit(&mut self, run: RunId, text: &str) -> Result<(), String> {
        if self.last_run == Some(run) {
            // Repeated by a daemon after a reconnect: never run twice.
            return Ok(());
        }
        if self.reading.is_some() {
            return Err("submit_run while a run is in progress".into());
        }
        if self.exit_seq.is_some() {
            return Ok(());
        }
        self.last_run = Some(run);
        self.push(&HostEvent::RunStarted { run, at: now(), cwd: None, type_ahead_discarded: 0 });
        if text == "read" {
            self.reading = Some((run, 0));
            return Ok(());
        }
        self.print(run, 0, format!("ran: {text}"))?;
        self.finish(run);
        Ok(())
    }

    /// An input event: applied when it is for the `read` run and above the last number
    /// applied (host.md "Resume after a daemon restart"), dropped otherwise.
    fn input(&mut self, run: RunId, seq: u64, event: &InputEvent) -> Result<(), String> {
        let Some((reading, lines)) = self.reading else { return Ok(()) };
        if reading != run || seq <= self.last_input_seq {
            return Ok(());
        }
        self.last_input_seq = seq;
        if let InputEvent::Text(text) = event {
            if text == "end" {
                self.reading = None;
                self.finish(run);
            } else {
                self.print(run, lines, format!("got: {text}"))?;
                self.reading = Some((run, lines + 1));
            }
        }
        Ok(())
    }

    /// One line of output of `run`, at `first_line`.
    fn print(&mut self, run: RunId, first_line: u64, text: String) -> Result<(), String> {
        let cells = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
        let line = StyledText::plain(text).map_err(|error| error.to_string())?;
        let lines = vec![LogicalLine::segment(line, cells, false)];
        let at = now();
        self.push(&HostEvent::Output { stream: OutputStream::Run(run), first_line, lines, at });
        Ok(())
    }

    /// The end of `run`, with status 0.
    fn finish(&mut self, run: RunId) {
        let status = RunStatus::Succeeded;
        self.push(&HostEvent::RunFinished {
            run,
            at: now(),
            status,
            cwd: None,
            interactive: false,
        });
    }

    /// Sends what the daemon may have now: returned input credit, then the reliable messages it
    /// does not hold yet, in order, output only within its credit.
    async fn pump(&mut self, daemon: &mut Daemon) -> Result<(), IpcError> {
        if daemon.input_consumed > 0 {
            let returned = pb::Credit { bytes: std::mem::take(&mut daemon.input_consumed) };
            daemon.writer.write(&unsequenced(HostBody::Credit(returned))).await?;
        }
        if !daemon.resumed {
            return Ok(());
        }
        for message in &self.unacked {
            if message.seq <= daemon.sent_through {
                continue;
            }
            let uses_credit = message.body.as_ref().is_some_and(host::host_message_uses_credit);
            let len = message.encoded_len() as u64;
            if uses_credit {
                if daemon.credit < len {
                    break;
                }
                daemon.credit -= len;
            }
            daemon.writer.write(message).await?;
            daemon.sent_through = message.seq;
        }
        Ok(())
    }
}

/// The next message of the daemon connection; never, while there is none.
async fn next_message(
    daemon: &mut Option<Daemon>,
) -> Result<Option<(pb::DaemonMessage, u64)>, IpcError> {
    match daemon.as_mut() {
        Some(daemon) => daemon.reader.read_counted::<pb::DaemonMessage>().await,
        None => std::future::pending().await,
    }
}
