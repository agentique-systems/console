//! The kernel process in its pseudoterminal, contained (spec §6.3, §6.7): a Job Object with
//! ConPTY on Windows, its own session and process group on POSIX (`console_pty`).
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
//! Writes are queued for the writer, and terminate and kill return at once
//! (`console_pty::Pty`), so none of them holds up the loop either.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use console_domain::ExitStatus;
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::KernelSessionId;
use console_domain::kernel::{FailureReason, KernelExit, LaunchSpec, TerminalSize};
use console_platform::procenv::{self, EnvBlock, LoginEnv, LoginEnvOptions, SessionIdentity};
use console_pty::{Pty, PtyBackend, PtyError, PtySize, SpawnSpec};
use console_session::WriteCredit;
use tokio::sync::mpsc;

/// Largest chunk the reader hands over.
pub const READ_CHUNK: usize = 64 * 1024;

/// Chunks the reader may hand over before the loop takes one: the most output that waits
/// between the pseudoterminal and the engine is `OUTPUT_CHUNKS * READ_CHUNK`.
pub const OUTPUT_CHUNKS: usize = 2;

/// Most bytes of replies to the program's queries that may wait to be written *(tunable)*. A
/// program that floods queries and reads none of the answers loses further answers rather than
/// growing the host's memory (spec §10.3).
pub const MAX_QUEUED_REPLIES: u64 = 1024 * 1024;

/// Interrupts that may wait while the interrupter writes one. Further ones are merged into the
/// one that waits: a Ctrl-C that cannot be written yet stands for any number of them.
const WAITING_INTERRUPTS: usize = 1;

/// What the reader hands over, in order.
#[derive(Debug)]
pub enum Output {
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

/// One write for the writer thread.
struct WriteJob {
    bytes: Vec<u8>,
    credit: Option<WriteCredit>,
}

/// A running kernel.
pub struct Kernel {
    pty: Arc<Pty>,
    writer: std::sync::mpsc::Sender<WriteJob>,
    interrupts: std::sync::mpsc::SyncSender<()>,
    queued_replies: Arc<AtomicU64>,
    degraded: bool,
}

impl std::fmt::Debug for Kernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kernel").field("pid", &self.pty.pid()).finish_non_exhaustive()
    }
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
    let block =
        procenv::session_environment(login, &identity, &launch.env_overrides).map_err(|error| {
            tracing::warn!(%error, "the launch spec's environment cannot be honoured");
            FailureReason::Other
        })?;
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

/// Starts `launch` in a pseudoterminal of `size` and the four threads that serve it.
pub fn spawn(
    launch: &LaunchSpec,
    size: TerminalSize,
    kernel_session: KernelSessionId,
    output: mpsc::Sender<Output>,
    events: mpsc::UnboundedSender<Event>,
) -> Result<Kernel, FailureReason> {
    if launch.env != ExecEnv::Host {
        // WSL2 kernels run through the WSL agent (spec §6.10, M3).
        return Err(FailureReason::EnvironmentUnavailable);
    }
    let cwd = match &launch.cwd {
        None => None,
        Some(EnvPath::Host(path)) => Some(path.clone()),
        Some(EnvPath::Wsl { .. }) => return Err(FailureReason::EnvironmentUnavailable),
    };
    let spec = SpawnSpec {
        program: program(launch)?.into_os_string(),
        args: launch.args.iter().map(OsString::from).collect(),
        cwd,
        env: environment(launch, kernel_session)?,
        size: PtySize::new(size.cols(), size.rows()),
    };
    let backend = backend().map_err(|error| {
        tracing::warn!(%error, "no pseudoterminal backend");
        FailureReason::HostUnavailable
    })?;
    let degraded = backend.is_degraded();
    let (pty, reader, writer) = Pty::spawn(&backend, &spec).map_err(|error| {
        tracing::warn!(%error, "the kernel could not be started");
        failure(&error)
    })?;
    tracing::info!(pid = pty.pid(), degraded, "kernel started");
    let pty = Arc::new(pty);
    let queued_replies = Arc::new(AtomicU64::new(0));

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
    if let Err(error) = read.and(write).and(wait).and(interrupt) {
        tracing::error!(%error, "a thread of the kernel could not be started");
        if let Err(error) = pty.kill() {
            tracing::warn!(%error, "the kernel could not be killed");
        }
        return Err(FailureReason::Other);
    }
    Ok(Kernel { pty, writer: jobs, interrupts, queued_replies, degraded })
}

fn read_loop(mut reader: console_pty::PtyReader, output: &mpsc::Sender<Output>) {
    let mut first = true;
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
        // Spec §1.5 M-04 "timestamps at each hop": the moment bytes left the pseudoterminal.
        tracing::trace!(target: "console_host::hop", hop = "pty_read", bytes = read);
        if first {
            first = false;
            let noise = reader.take_startup_noise();
            if !noise.is_empty() {
                tracing::debug!(
                    bytes = noise.len(),
                    "the pseudoconsole's start-up sequence was dropped"
                );
            }
        }
        buffer.truncate(read);
        if output.blocking_send(Output::Bytes(buffer)).is_err() {
            return;
        }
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
        match job.credit {
            // Written, or dropped because the terminal is gone: consumed either way.
            Some(credit) => {
                let _ = events.send(Event::Written(credit));
            }
            None => {
                queued_replies.fetch_sub(job.bytes.len() as u64, Ordering::Relaxed);
            }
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
        if credit.is_none() {
            let len = bytes.len() as u64;
            if self.queued_replies.load(Ordering::Relaxed) + len > MAX_QUEUED_REPLIES {
                tracing::debug!(bytes = len, "replies are not read by the program; dropped");
                return;
            }
            self.queued_replies.fetch_add(len, Ordering::Relaxed);
        }
        // The writer thread lives as long as this kernel.
        let _ = self.writer.send(WriteJob { bytes, credit });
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
}
