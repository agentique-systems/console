//! The kernel process in its pseudoterminal, contained (spec §6.3, §6.7): a Job Object with
//! ConPTY on Windows, its own session and process group on POSIX (`console_pty`), and, for a
//! Full-level kernel, its kernel channel (spec §4.3, K-0). A Prompt-level kernel (cmd.exe, Git
//! Bash) is started from its plan without a channel; the host types its runs into the terminal
//! through the writer (spec §4.2).
//!
//! Four threads serve one kernel, and none of them polls:
//!
//! * the **reader** reads the pseudoterminal into chunks of at most [`READ_CHUNK`] bytes and
//!   hands them to the host's loop through a channel of [`OUTPUT_CHUNKS`] places. When the
//!   engine takes no output (credit or budget, spec §6.5) the channel fills, the reader blocks,
//!   and the program's writes block in the OS. The end of the output travels the same channel,
//!   after the last byte.
//! * the **writer** writes input and replies in the order the engine produced them, and hands
//!   back the credit of each input event once its bytes are written (or dropped because the
//!   terminal is gone).
//! * the **waiter** waits for the kernel to exit.
//! * the **interrupter** writes Ctrl-C (spec §6.7). That write blocks while the terminal's
//!   input is full (a program that reads none), so it never runs on the host's loop, which
//!   must go on with kill, output, and acknowledgements meanwhile.
//!
//! A Full-level kernel adds a **channel writer** (lines in the engine's order; a write blocks
//! while the kernel reads none) and a **channel reader** per channel (lines through the K-0
//! bounded reader, handed over through a channel of [`CHANNEL_LINES`] places). On Windows the
//! first channel carries `hello` and `ready` only (K-0 `rebind`): its reader stops after them
//! and closes the host's end.
//!
//! Writes are queued for the writer, and terminate and kill return at once
//! (`console_pty::Pty`), so none of them holds up the loop either.

use std::ffi::OsString;
use std::io::{BufReader, PipeReader, PipeWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use console_domain::ExitStatus;
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::KernelSessionId;
use console_domain::kernel::{FailureReason, KernelExit, KernelLevel, LaunchSpec, TerminalSize};
use console_kernel::{BootstrapRequest, ChannelNames, LineReader, MessageError};
use console_platform::fs::{create_private_dir_all, write_atomic};
use console_platform::procenv::{self, EnvBlock, LoginEnv, LoginEnvOptions, SessionIdentity};
use console_pty::{InheritedPipe, Pty, PtyBackend, PtyError, PtySize, SpawnSpec};
use console_session::{Integration, KernelChannel, WriteCredit};
use tokio::sync::mpsc;

use crate::profile;

/// Largest chunk the reader hands over.
pub const READ_CHUNK: usize = 64 * 1024;

/// Chunks the reader may hand over before the loop takes one: the most output that waits
/// between the pseudoterminal and the engine is `OUTPUT_CHUNKS * READ_CHUNK`.
pub const OUTPUT_CHUNKS: usize = 2;

/// Kernel-channel lines a reader may hand over before the loop takes one; then the reader
/// blocks and the kernel's writes block in the OS.
pub const CHANNEL_LINES: usize = 16;

/// Most bytes of replies to the program's queries that may wait to be written *(tunable)*. A
/// program that floods queries and reads none of the answers loses further answers rather than
/// growing the host's memory (spec §10.3).
pub const MAX_QUEUED_REPLIES: u64 = 1024 * 1024;

/// Interrupts that may wait while the interrupter writes one. Further ones are merged into the
/// one that waits: a Ctrl-C that cannot be written yet stands for any number of them.
const WAITING_INTERRUPTS: usize = 1;

/// Lines the first channel of a Windows kernel carries (K-0 `rebind`): `hello` and `ready`.
const FIRST_CHANNEL_LINES: usize = 2;

/// What the reader hands over, in order.
#[derive(Debug)]
pub enum Output {
    /// The transport's own start-up sequences, before the program's first byte
    /// (`console_session::Engine::transport_start`).
    TransportStart(Vec<u8>),
    /// The next bytes.
    Bytes(Vec<u8>),
    /// The output ended.
    End,
}

/// Events of the writer and the waiter.
#[derive(Debug)]
pub enum Event {
    /// The bytes of an input event were written (or the terminal is gone).
    Written(WriteCredit),
    /// The kernel exited.
    Exited(KernelExit),
}

/// What a kernel-channel reader hands over, with the number of its channel (0 for the first,
/// 1 after a `rebind`).
#[derive(Debug)]
pub enum ChannelEvent {
    /// A line without its LF, or a line longer than the K-0 limit (skipped).
    Line(u64, Result<Vec<u8>, MessageError>),
    /// The channel ended: every holder of its write end has closed it.
    Closed(u64),
}

/// What a write is, for what happens once its bytes are written.
enum Written {
    /// An input event: its credit returns to the engine.
    Input(WriteCredit),
    /// Replies to the program's queries, counted in [`MAX_QUEUED_REPLIES`].
    Reply,
    /// A run's text typed into a Prompt-level shell.
    Typed,
}

/// One write for the writer thread.
struct WriteJob {
    bytes: Vec<u8>,
    kind: Written,
}

/// One job for the channel writer.
enum ChannelJob {
    /// Write this line.
    Line(Vec<u8>),
    /// Write further lines to this pipe; the old one is closed.
    Switch(PipeWriter),
    /// Close the channel.
    Close,
}

/// The host's side of a kernel channel.
struct Channel {
    writer: std::sync::mpsc::Sender<ChannelJob>,
    /// The second channel's write end, until the kernel uses it.
    next: Option<PipeWriter>,
    /// The number of the newest channel.
    generation: u64,
    lines: mpsc::Sender<ChannelEvent>,
    /// The host closed the channel: its readers end.
    closed: Arc<AtomicBool>,
}

/// A running kernel.
pub struct Kernel {
    pty: Arc<Pty>,
    writer: std::sync::mpsc::Sender<WriteJob>,
    interrupts: std::sync::mpsc::SyncSender<()>,
    queued_replies: Arc<AtomicU64>,
    degraded: bool,
    channel: Option<Channel>,
}

impl std::fmt::Debug for Kernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kernel").field("pid", &self.pty.pid()).finish_non_exhaustive()
    }
}

/// What [`spawn`] needs besides the launch.
pub struct SpawnContext<'a> {
    /// The kernel session (for its environment, spec §6.7).
    pub kernel_session: KernelSessionId,
    /// Where the bootstrap plan's files go (a Console-owned, versioned directory), if known.
    pub integration_dir: Option<&'a Path>,
    /// The pseudoterminal's output, to the host's loop.
    pub output: mpsc::Sender<Output>,
    /// The writer's and the waiter's events, to the host's loop.
    pub events: mpsc::UnboundedSender<Event>,
    /// Kernel-channel lines, to the host's loop.
    pub lines: mpsc::Sender<ChannelEvent>,
    /// The session's CROP endpoint and token for the kernel's environment (spec §9.1), if it
    /// has one.
    pub crop: Option<&'a crate::crop::CropVariables>,
}

/// The pseudoterminal backend: the pinned ConPTY on Windows when it is installed, else the
/// in-box one (spec §5.8, §13.3: "in-box ConPTY as a documented fallback"), said in the log;
/// POSIX elsewhere.
fn backend() -> Result<PtyBackend, PtyError> {
    match PtyBackend::native_default() {
        Ok(backend) => Ok(backend),
        Err(PtyError::BackendUnavailable(reason)) => {
            tracing::warn!(%reason, "the pinned pseudoconsole is not installed; using the in-box one");
            PtyBackend::os_builtin()
        }
        Err(error) => Err(error),
    }
}

fn failure(error: &PtyError) -> FailureReason {
    match error {
        PtyError::ProgramNotAbsolute(_) | PtyError::ProgramNotFound(_) => {
            FailureReason::ProgramNotFound
        }
        PtyError::CwdNotFound(_) => FailureReason::WorkingDirectoryNotFound,
        PtyError::AccessDenied(_) => FailureReason::AccessDenied,
        PtyError::BackendUnavailable(_) => FailureReason::HostUnavailable,
        _ => FailureReason::Other,
    }
}

/// How the kernel ended, in the domain's terms.
#[must_use]
pub fn kernel_exit(status: ExitStatus) -> KernelExit {
    match status {
        ExitStatus::Code(code) => KernelExit::Code(code),
        ExitStatus::Signaled(signal) => KernelExit::Signal(signal),
        ExitStatus::Unknown => KernelExit::Unknown,
    }
}

/// The kernel's environment (spec §6.7): the user's login environment as of now, Console's
/// variables, then the launch spec's overrides, which win over both
/// (`procenv::session_environment`). Nothing of the host's own environment beyond what the
/// platform's login environment is made of.
///
/// Known gap (M4): on macOS the login environment is captured from a login shell here, at every
/// launch, where spec §6.7 says once when the daemon starts; the capture belongs to the daemon,
/// which will pass it on.
fn environment(
    launch: &LaunchSpec,
    kernel_session: KernelSessionId,
    crop: Option<&crate::crop::CropVariables>,
) -> Result<Vec<(OsString, OsString)>, FailureReason> {
    let login = LoginEnv::new(LoginEnvOptions::default()).current().unwrap_or_else(|error| {
        tracing::warn!(%error, "the login environment is not available; using the host's");
        EnvBlock::from_process()
    });
    let kernel_session_id = kernel_session.to_string();
    let identity = SessionIdentity {
        kernel_session_id: &kernel_session_id,
        console_version: env!("CARGO_PKG_VERSION"),
    };
    let mut block =
        procenv::session_environment(login, &identity, &launch.env_overrides).map_err(|error| {
            tracing::warn!(%error, "the launch spec's environment cannot be honoured");
            FailureReason::Other
        })?;
    // The session's own CROP endpoint and token (spec §9.1, ADR-115), over anything else.
    if let Some(crop) = crop {
        block.set(console_crop::ENDPOINT_VARIABLE, &crop.endpoint);
        block.set(console_crop::TOKEN_VARIABLE, crop.token());
    }
    Ok(block.to_vec())
}

/// The program as an absolute path. Resolving a program name is profile detection's job (spec
/// §10.6, `console_platform::profiles`); the host starts what it is given.
fn program(launch: &LaunchSpec) -> Result<PathBuf, FailureReason> {
    let program = Path::new(&launch.program);
    if program.is_absolute() {
        Ok(program.to_path_buf())
    } else {
        Err(FailureReason::ProgramNotFound)
    }
}

/// Whether the host runs on Windows (a run-time check: the host has no `cfg` of an OS, spec
/// §13.1 rule 3). It decides the K-0 `rebind` and which shells have a Full-level plan.
fn windows() -> bool {
    std::env::consts::OS == "windows"
}

/// A Full-level kernel's channel: the ends the shell inherits, and the host's ends.
struct ChannelEnds {
    inherited: Vec<InheritedPipe>,
    to_shell: PipeWriter,
    from_shell: PipeReader,
}

/// A kernel started with its integration: what [`spawn`] starts, how it is integrated, and the
/// channel of a Full-level one.
struct Prepared {
    spec: SpawnSpec,
    integration: Integration,
    channel: Option<ChannelEnds>,
}

/// A fresh kernel channel: two anonymous pipes, the shell's ends inheritable.
fn channel_ends() -> Option<ChannelEnds> {
    let (from_host_read, to_shell) = console_pty::anonymous_pipe().ok()?;
    let (from_shell, to_host_write) = console_pty::anonymous_pipe().ok()?;
    let inherited = vec![
        InheritedPipe::reader(from_host_read).ok()?,
        InheritedPipe::writer(to_host_write).ok()?,
    ];
    Some(ChannelEnds { inherited, to_shell, from_shell })
}

/// The bootstrap plan of a Full- or Prompt-level launch (spec §4.2, §4.4, `console_kernel::plan`)
/// with its files written and, at Full level, a fresh channel. A Full-level launch of a shell
/// that has only a Prompt level on this host (cmd.exe, Git Bash) gets its Prompt-level plan.
/// `None` when the launch has no plan (another program, arguments that would replace the loop)
/// or the files cannot be written: the kernel is then started as the launch says, without
/// integration, and the session runs at Raw level (spec §4.2).
fn prepare(
    launch: &LaunchSpec,
    env: Vec<(OsString, OsString)>,
    cwd: Option<PathBuf>,
    size: TerminalSize,
    integration_dir: Option<&Path>,
) -> Option<Prepared> {
    let ends = if launch.level == KernelLevel::Full { Some(channel_ends()?) } else { None };
    let names = ends.as_ref().map(|ends| ChannelNames {
        from_host: ends.inherited[0].child_name(),
        to_host: ends.inherited[1].child_name(),
    });
    // The plan works on text; a variable that is not text passes through as it is, unless it
    // is one the plan sets itself.
    let (mut text, mut other) = (Vec::new(), Vec::new());
    for (name, value) in env {
        match (name.to_str(), value.to_str()) {
            (Some(name), Some(value)) => text.push((name.to_owned(), value.to_owned())),
            _ => other.push((name, value)),
        }
    }
    other.retain(|(name, _)| {
        let name = name.to_string_lossy().to_ascii_uppercase();
        !name.starts_with("CONSOLE_KERNEL_") && name != "ZDOTDIR" && name != "XDG_DATA_DIRS"
    });
    let dir = integration_dir.unwrap_or(Path::new(""));
    let request = BootstrapRequest {
        spec: launch,
        base_env: &text,
        channel: names.as_ref(),
        integration_dir: dir,
        windows: windows(),
    };
    let plan = match console_kernel::plan(&request) {
        Ok(plan) => plan,
        Err(error) => {
            tracing::info!(%error, "no integration for this launch");
            return None;
        }
    };
    let (integration, channel) = match (plan.level, plan.prompt) {
        (KernelLevel::Full, prompt) => {
            let channel = KernelChannel { rebind: windows(), prompt };
            (Integration::Full(channel), ends)
        }
        // A Prompt-level plan has no channel: the pipes made for a Full-level launch go.
        (_, Some(markers)) => (Integration::Prompt(markers), None),
        (_, None) => {
            tracing::warn!("a Prompt-level plan without prompt markers");
            return None;
        }
    };
    if !plan.files.is_empty() && integration_dir.is_none() {
        tracing::warn!("no integration directory for the kernel's files");
        return None;
    }
    for file in &plan.files {
        let path = dir.join(&file.relative_path);
        let written = path
            .parent()
            .map_or(Ok(()), create_private_dir_all)
            .and_then(|()| write_atomic(&path, file.contents.as_bytes()));
        if let Err(error) = written {
            tracing::warn!(%error, "the kernel's integration files could not be written");
            return None;
        }
    }
    let mut env: Vec<(OsString, OsString)> =
        plan.env.into_iter().map(|(name, value)| (name.into(), value.into())).collect();
    env.extend(other);
    let spec = SpawnSpec {
        program: plan.program.into(),
        args: plan.args.into_iter().map(OsString::from).collect(),
        cwd,
        env,
        size: PtySize::new(size.cols(), size.rows()),
    };
    Some(Prepared { spec, integration, channel })
}

/// Starts `launch` in a pseudoterminal of `size` and the threads that serve it. A Full- or
/// Prompt-level launch gets its integration when it has a bootstrap plan (a Full-level one its
/// kernel channel); the second value says how (see `console_session::Engine::spawned`).
pub fn spawn(
    launch: &LaunchSpec,
    size: TerminalSize,
    context: SpawnContext<'_>,
) -> Result<(Kernel, Option<Integration>), FailureReason> {
    if launch.env != ExecEnv::Host {
        // WSL2 kernels run through the WSL agent (spec §6.10, M3).
        return Err(FailureReason::EnvironmentUnavailable);
    }
    let cwd = match &launch.cwd {
        None => None,
        Some(EnvPath::Host(path)) => Some(path.clone()),
        Some(EnvPath::Wsl { .. }) => return Err(FailureReason::EnvironmentUnavailable),
    };
    let program = program(launch)?;
    let env = environment(launch, context.kernel_session, context.crop)?;
    let prepared = if launch.level == KernelLevel::Raw {
        None
    } else {
        prepare(launch, env.clone(), cwd.clone(), size, context.integration_dir)
    };
    let backend = backend().map_err(|error| {
        tracing::warn!(%error, "no pseudoterminal backend");
        FailureReason::HostUnavailable
    })?;
    let degraded = backend.is_degraded();
    let (spec, inherited, ends, integration) = match prepared {
        Some(Prepared { spec, integration, channel: Some(channel) }) => {
            let ChannelEnds { inherited, to_shell, from_shell } = channel;
            (spec, inherited, Some((to_shell, from_shell)), Some(integration))
        }
        Some(Prepared { spec, integration, channel: None }) => {
            (spec, Vec::new(), None, Some(integration))
        }
        None => {
            let spec = SpawnSpec {
                program: program.into_os_string(),
                args: launch.args.iter().map(OsString::from).collect(),
                cwd,
                env,
                size: PtySize::new(size.cols(), size.rows()),
            };
            (spec, Vec::new(), None, None)
        }
    };
    let (pty, reader, writer) =
        Pty::spawn_inheriting(&backend, &spec, inherited).map_err(|error| {
            tracing::warn!(%error, "the kernel could not be started");
            failure(&error)
        })?;
    tracing::info!(pid = pty.pid(), degraded, ?integration, "kernel started");
    let pty = Arc::new(pty);
    let queued_replies = Arc::new(AtomicU64::new(0));

    let SpawnContext { output, events, lines, .. } = context;
    let read = std::thread::Builder::new()
        .name("pty-read".into())
        .spawn(move || read_loop(reader, &output));
    let (jobs, inbox) = std::sync::mpsc::channel::<WriteJob>();
    let replies = Arc::clone(&queued_replies);
    let writer_events = events.clone();
    let write = std::thread::Builder::new()
        .name("pty-write".into())
        .spawn(move || write_loop(writer, &inbox, &writer_events, &replies));
    let waited = Arc::clone(&pty);
    let wait = std::thread::Builder::new()
        .name("pty-wait".into())
        .spawn(move || wait_loop(&waited, &events));
    let (interrupts, requests) = std::sync::mpsc::sync_channel::<()>(WAITING_INTERRUPTS);
    let interrupted = Arc::clone(&pty);
    let interrupt = std::thread::Builder::new()
        .name("pty-interrupt".into())
        .spawn(move || interrupt_loop(&interrupted, &requests));
    let mut started = read.and(write).and(wait).and(interrupt).map(drop);
    let mut channel = None;
    if let Some((to_shell, from_shell)) = ends {
        let rebind = windows();
        let (jobs, inbox) = std::sync::mpsc::channel::<ChannelJob>();
        let write = std::thread::Builder::new()
            .name("channel-write".into())
            .spawn(move || channel_write_loop(Some(to_shell), &inbox));
        let limit = rebind.then_some(FIRST_CHANNEL_LINES);
        let closed = Arc::new(AtomicBool::new(false));
        let reader = Reader { generation: 0, limit, lines: lines.clone(), closed: closed.clone() };
        let read = start_channel_reader(from_shell, reader);
        started = started.and(write.map(drop)).and(read);
        channel = Some(Channel { writer: jobs, next: None, generation: 0, lines, closed });
    }
    if let Err(error) = started {
        tracing::error!(%error, "a thread of the kernel could not be started");
        if let Err(error) = pty.kill() {
            tracing::warn!(%error, "the kernel could not be killed");
        }
        return Err(FailureReason::Other);
    }
    Ok((Kernel { pty, writer: jobs, interrupts, queued_replies, degraded, channel }, integration))
}

fn read_loop(mut reader: console_pty::PtyReader, output: &mpsc::Sender<Output>) {
    let mut first = true;
    let mut timer = profile::Timer::start();
    loop {
        let mut buffer = vec![0u8; READ_CHUNK];
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                tracing::warn!(%error, "reading the pseudoterminal failed; its output ends here");
                break;
            }
        };
        timer.lap(profile::Counter::ReadNs);
        profile::read_ended();
        profile::add(profile::Counter::Reads, 1);
        profile::add(profile::Counter::ReadBytes, read as u64);
        profile::add(profile::Counter::FullReads, u64::from(read == READ_CHUNK));
        // Spec §1.5 M-04 "timestamps at each hop": the moment bytes left the pseudoterminal.
        tracing::trace!(target: "console_host::hop", hop = "pty_read", bytes = read);
        if first {
            first = false;
            // Not output, but the emulator must see it first (spec §5.8 item 3, ADR-111).
            let noise = reader.take_startup_noise();
            if !noise.is_empty() && output.blocking_send(Output::TransportStart(noise)).is_err() {
                return;
            }
        }
        buffer.truncate(read);
        if output.blocking_send(Output::Bytes(buffer)).is_err() {
            return;
        }
        timer.lap(profile::Counter::HandNs);
    }
    let _ = output.blocking_send(Output::End);
}

fn write_loop(
    mut writer: console_pty::PtyWriter,
    inbox: &std::sync::mpsc::Receiver<WriteJob>,
    events: &mpsc::UnboundedSender<Event>,
    queued_replies: &AtomicU64,
) {
    let mut broken = false;
    while let Ok(job) = inbox.recv() {
        if !broken {
            match writer.write_all(&job.bytes).and_then(|()| writer.flush()) {
                Ok(()) => {
                    // Spec §1.5 M-04: the moment input reached the pseudoterminal.
                    let bytes = job.bytes.len();
                    tracing::trace!(target: "console_host::hop", hop = "pty_written", bytes);
                }
                Err(error) => {
                    tracing::debug!(%error, "the terminal is gone; further input is dropped");
                    broken = true;
                }
            }
        }
        match job.kind {
            // Written, or dropped because the terminal is gone: consumed either way.
            Written::Input(credit) => {
                let _ = events.send(Event::Written(credit));
            }
            Written::Reply => {
                queued_replies.fetch_sub(job.bytes.len() as u64, Ordering::Relaxed);
            }
            Written::Typed => {}
        }
    }
}

/// Writes one Ctrl-C per request until the [`Kernel`] is dropped. A write blocks while the
/// terminal's input is full and fails once the terminal is gone.
fn interrupt_loop(pty: &Pty, requests: &std::sync::mpsc::Receiver<()>) {
    while requests.recv().is_ok() {
        if let Err(error) = pty.interrupt() {
            tracing::debug!(%error, "interrupt failed");
        }
    }
}

fn wait_loop(pty: &Pty, events: &mpsc::UnboundedSender<Event>) {
    loop {
        // An hour per wait: the thread sleeps in the kernel and wakes for the exit (no timer
        // wakeups above 1 Hz, spec §1.5 M-09).
        match pty.wait(Duration::from_secs(3600)) {
            Ok(Some(status)) => {
                let _ = events.send(Event::Exited(kernel_exit(status)));
                return;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "waiting for the kernel failed");
                let _ = events.send(Event::Exited(KernelExit::Unknown));
                return;
            }
        }
    }
}

/// Writes the kernel channel's lines in order. A line for a channel that is gone (the kernel
/// closed it, or the host did) is dropped; the kernel never sees half a line, because a write
/// that fails ends the channel.
fn channel_write_loop(mut pipe: Option<PipeWriter>, jobs: &std::sync::mpsc::Receiver<ChannelJob>) {
    while let Ok(job) = jobs.recv() {
        match job {
            ChannelJob::Line(line) => {
                if let Some(writer) = pipe.as_mut()
                    && let Err(error) = writer.write_all(&line).and_then(|()| writer.flush())
                {
                    tracing::debug!(%error, "the kernel channel is gone; its lines are dropped");
                    pipe = None;
                }
            }
            ChannelJob::Switch(next) => pipe = Some(next),
            ChannelJob::Close => pipe = None,
        }
    }
}

/// Reads channel `generation` line by line (K-0's bounded reader) on a thread of its own, at
/// most `limit` lines; then, or at the end of the channel, it closes the host's end.
/// What a channel reader thread needs besides its pipe.
struct Reader {
    /// The channel's number.
    generation: u64,
    /// Read at most this many lines (the first channel of a kernel that moves to a second).
    limit: Option<usize>,
    lines: mpsc::Sender<ChannelEvent>,
    /// The host closed the channel ([`Kernel::close_channel`]).
    closed: Arc<AtomicBool>,
}

/// Reads one kernel channel's lines on a thread of its own until the kernel closes it, the
/// limit is reached, or the host has closed the channel: then the thread ends and the read end
/// closes. A read blocks until the kernel writes or closes, so a channel the host closed is
/// left at the kernel's next line (which goes nowhere) or end; a kernel that writes after that
/// finds the channel broken, which ends it as its end would (K-0).
fn start_channel_reader(pipe: PipeReader, reader: Reader) -> std::io::Result<()> {
    let Reader { generation, limit, lines, closed } = reader;
    let read = move || {
        let mut reader = LineReader::new(BufReader::new(pipe));
        let mut count = 0;
        loop {
            let line = reader.next_line();
            if closed.load(Ordering::SeqCst) {
                tracing::debug!("the kernel channel was closed; its reader ends");
                return;
            }
            match line {
                Ok(Some(line)) => {
                    if lines.blocking_send(ChannelEvent::Line(generation, line)).is_err() {
                        return;
                    }
                    count += 1;
                    if limit == Some(count) {
                        return;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::debug!(%error, "reading the kernel channel failed");
                    break;
                }
            }
        }
        let _ = lines.blocking_send(ChannelEvent::Closed(generation));
    };
    std::thread::Builder::new().name("channel-read".into()).spawn(read).map(drop)
}

impl Kernel {
    /// Whether the pseudoterminal is the in-box ConPTY (spec §5.8 fallback).
    #[must_use]
    pub fn degraded(&self) -> bool {
        self.degraded
    }

    /// The kernel's process ID.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pty.pid()
    }

    /// Queues `bytes` for the pseudoterminal. Replies (no credit) beyond
    /// [`MAX_QUEUED_REPLIES`] are dropped.
    pub fn write(&self, bytes: Vec<u8>, credit: Option<WriteCredit>) {
        let kind = match credit {
            Some(credit) => Written::Input(credit),
            None => {
                let len = bytes.len() as u64;
                if self.queued_replies.load(Ordering::Relaxed) + len > MAX_QUEUED_REPLIES {
                    tracing::debug!(bytes = len, "replies are not read by the program; dropped");
                    return;
                }
                self.queued_replies.fetch_add(len, Ordering::Relaxed);
                Written::Reply
            }
        };
        // The writer thread lives as long as this kernel.
        let _ = self.writer.send(WriteJob { bytes, kind });
    }

    /// Queues a run's text, typed into a Prompt-level shell, for the pseudoterminal, in order
    /// with every other write; never dropped (it is bounded by the size of a run's text).
    pub fn type_text(&self, bytes: Vec<u8>) {
        // The writer thread lives as long as this kernel.
        let _ = self.writer.send(WriteJob { bytes, kind: Written::Typed });
    }

    /// Resizes the pseudoterminal.
    pub fn resize(&self, size: TerminalSize) {
        if let Err(error) = self.pty.resize(PtySize::new(size.cols(), size.rows())) {
            tracing::debug!(%error, "resize failed");
        }
    }

    /// Interrupts the foreground program (spec §6.7): Ctrl-C is written by the interrupter
    /// thread, so this returns at once also while the terminal takes no input. An interrupt
    /// while one already waits to be written is merged into it.
    pub fn interrupt(&self) {
        match self.interrupts.try_send(()) {
            Ok(()) => {}
            Err(std::sync::mpsc::TrySendError::Full(())) => {
                tracing::debug!("an interrupt already waits to be written; merged into it");
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(())) => {
                tracing::debug!("the interrupter has ended");
            }
        }
    }

    /// Ends the kernel gracefully; also how the output of an exited kernel is ended on Windows
    /// (`console_pty::Pty::terminate`).
    pub fn terminate(&self) {
        if let Err(error) = self.pty.terminate() {
            tracing::debug!(%error, "terminate failed");
        }
    }

    /// Ends the kernel and everything it started (spec §6.7).
    pub fn kill(&self) {
        if let Err(error) = self.pty.kill() {
            tracing::warn!(%error, "kill failed");
        }
    }

    /// Queues one line (LF included) for the kernel channel; dropped without a channel.
    pub fn channel_send(&self, line: Vec<u8>) {
        if let Some(channel) = &self.channel {
            // The channel writer lives as long as this kernel.
            let _ = channel.writer.send(ChannelJob::Line(line));
        }
    }

    /// The number of the newest kernel channel: only its end is the channel's end.
    #[must_use]
    pub fn channel_generation(&self) -> Option<u64> {
        self.channel.as_ref().map(|channel| channel.generation)
    }

    /// K-0 `rebind` (Windows): a second pair of pipes whose shell ends go to process `pid` of
    /// the session's containment, not inheritable (`Pty::hand_over`, which refuses a process
    /// outside the session's Job Object); its reader starts. Returns the names of the ends in
    /// that process: `(from host, to host)`.
    pub fn rebind(&mut self, pid: u32) -> Result<(String, String), std::io::Error> {
        let channel = self.channel.as_mut().ok_or_else(|| std::io::Error::other("no channel"))?;
        let (from_host_read, to_shell) = console_pty::anonymous_pipe()?;
        let (from_shell, to_host_write) = console_pty::anonymous_pipe()?;
        let hand_over = |pipe: InheritedPipe| {
            self.pty.hand_over(pid, pipe).map_err(|error| std::io::Error::other(error.to_string()))
        };
        let from_host = hand_over(InheritedPipe::reader(from_host_read)?)?;
        let to_host = hand_over(InheritedPipe::writer(to_host_write)?)?;
        let generation = channel.generation + 1;
        let reader = Reader {
            generation,
            limit: None,
            lines: channel.lines.clone(),
            closed: channel.closed.clone(),
        };
        start_channel_reader(from_shell, reader)?;
        channel.generation = generation;
        channel.next = Some(to_shell);
        Ok((from_host, to_host))
    }

    /// The kernel uses the channel of the last [`Kernel::rebind`]: further lines go there, and
    /// the host's end of the first one closes.
    pub fn switch_channel(&mut self) {
        if let Some(channel) = self.channel.as_mut()
            && let Some(next) = channel.next.take()
        {
            let _ = channel.writer.send(ChannelJob::Switch(next));
        }
    }

    /// Closes the kernel channel (spec §4.2 fallback): the host's write ends at once, so that a
    /// kernel that starts later finds its channel ended, and its read ends as soon as their
    /// reader threads wake (see [`start_channel_reader`]); nothing read is reported any more.
    pub fn close_channel(&mut self) {
        if let Some(channel) = self.channel.as_mut() {
            channel.closed.store(true, Ordering::SeqCst);
            channel.next = None;
            let _ = channel.writer.send(ChannelJob::Close);
        }
    }
}
