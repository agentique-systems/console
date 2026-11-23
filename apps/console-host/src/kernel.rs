//! The kernel process in its pseudoterminal, contained (spec §6.3, §6.7): a Job Object with
//! ConPTY on Windows, its own session and process group on POSIX (`console_pty`), and, for a
//! Full-level kernel, its kernel channel (spec §4.3, K-0). A Prompt-level kernel (cmd.exe, Git
//! Bash) is started from its plan without a channel; the host types its runs into the terminal
//! through the writer (spec §4.2).
//!
//! A kernel in a WSL2 distribution (spec §6.10, ADR-116) runs in a real Linux pseudoterminal
//! that `console-wsl-agent` allocates inside the distribution; the agent relays the terminal and
//! the kernel channel over the standard streams of `wsl.exe` (`console_pty::wsl`). Everything
//! below is the same for it: the threads, the integration plan (the POSIX scripts, written by
//! the agent into its private directory), the engine. If the agent cannot be installed or
//! started, `wsl.exe` itself runs under ConPTY at Raw level, and the kernel says it is in
//! fallback mode ([`Kernel::wsl_fallback`]).
//!
//! Four threads serve one kernel, and none of them polls:
//!
//! * the **reader** reads the pseudoterminal, at most [`READ_CHUNK`] bytes at a time, and
//!   appends what it read to the queue the host's loop takes it from ([`crate::output`]): the
//!   loop takes every byte that waits at once, so consecutive reads reach the engine as one
//!   piece. When the engine takes no output (credit or budget, spec §6.5) the queue fills, the
//!   reader blocks, and the program's writes block in the OS (for a WSL2 kernel: in the
//!   distribution, once the agent's A-1 window is used up). The end of the output travels the
//!   same queue, after the last byte.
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
//! first channel of a native kernel carries `hello` and `ready` only (K-0 `rebind`): its reader
//! stops after them and closes the host's end.
//!
//! Writes are queued for the writer, and terminate and kill return at once: a native kernel's
//! (`console_pty::Pty`) are system calls that do not wait; a WSL2 kernel's
//! (`console_pty::wsl::WslPty`) are queued for the agent's own writer thread, which alone waits
//! on the agent's pipe, and a terminate or kill that does not reach the agent within
//! `console_pty::wsl::SIGNAL_DEADLINE` ends the agent's process. So none of them holds up the
//! loop either.
//!
//! A WSL2 kernel starts on a thread of its own ([`spawn`] returns [`Spawned::Starting`]): the
//! check, install, hello, working-directory translation, and spawn may take seconds or more (a
//! distribution's VM starting), and the loop goes on meanwhile. [`Starting::finished`] gives
//! the result; the loop reads none of the kernel's output, lines, or events before it, so they
//! never come ahead of the kernel. [`Starting::cancel`] ends the start (and the `wsl.exe` it
//! waits for); a kernel that a cancelled start still delivers is killed at once
//! ([`Starting::finished`]), and one that nobody takes any more is killed by the start's thread.

use std::ffi::OsString;
use std::io::{BufReader, PipeReader, PipeWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use console_domain::ExitStatus;
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::KernelSessionId;
use console_domain::kernel::{
    FailureReason, KernelExit, KernelLevel, LaunchSpec, LostReason, TerminalSize,
    WslFallbackReason, WslIdentity, WslKernel,
};
use console_kernel::{BootstrapRequest, ChannelNames, LineReader, MessageError};
use console_platform::fs::{create_private_dir_all, write_atomic};
use console_platform::procenv::{
    self, EnvBlock, LoginEnv, LoginEnvOptions, NameCase, SessionIdentity,
};
use console_protocol::client::ResolvedLink;
use console_protocol::host::{LinkAnswer, LinkQuery, PathAnswer, PathQuery, Resolution};
use console_pty::wsl::launch::{LaunchError, Timeouts, WslLauncher, start_agent};
use console_pty::wsl::protocol::{
    CliLink, Direction, EnvVars, Hello, Spawn, SpawnFailure, SpawnFile, Translation,
};
use console_pty::wsl::{
    Agent, AgentArch, AgentBinary, AgentEnd, Cancel, CropEvent, CropRelay, FallbackReason,
    WslError, WslPty, WslTarget,
};
use console_pty::{InheritedPipe, Pty, PtyBackend, PtyError, PtySize, SpawnSpec};
use console_session::{Integration, KernelChannel, WriteCredit};
use tokio::sync::{mpsc, oneshot};

use crate::output::OutputSender;
use crate::profile;

/// Largest read of the terminal's output.
pub const READ_CHUNK: usize = 64 * 1024;

/// Kernel-channel lines a reader may hand over before the loop takes one; then the reader
/// blocks and the kernel's writes block in the OS.
pub const CHANNEL_LINES: usize = 16;

/// Most bytes of replies to the program's queries that may wait to be written *(tunable)*. A
/// program that floods queries and reads none of the answers loses further answers rather than
/// growing the host's memory (spec §10.3).
pub const MAX_QUEUED_REPLIES: u64 = 1024 * 1024;

/// How long the agent may take to start a WSL2 kernel after its hello.
pub const WSL_SPAWN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a path translation inside the distribution may take (host.md "Paths and links":
/// the daemon waits 2 s).
pub const WSL_TRANSLATE_TIMEOUT: Duration = Duration::from_secs(2);

/// Interrupts that may wait while the interrupter writes one. Further ones are merged into the
/// one that waits: a Ctrl-C that cannot be written yet stands for any number of them.
const WAITING_INTERRUPTS: usize = 1;

/// Lines the first channel of a Windows kernel carries (K-0 `rebind`): `hello` and `ready`.
const FIRST_CHANNEL_LINES: usize = 2;

/// Events of the writer and the waiter.
#[derive(Debug)]
pub enum Event {
    /// The bytes of an input event were written (or the terminal is gone).
    Written(WriteCredit),
    /// The kernel exited. For a WSL2 kernel whose agent went away without reporting an exit,
    /// this is `KernelExit::Unknown` and [`Kernel::lost`] says `WslStopped`.
    Exited(KernelExit),
}

/// What a start gives: the kernel and how it is integrated, or why it could not start.
pub type StartResult = Result<(Kernel, Option<Integration>), FailureReason>;

/// What [`spawn`] did.
#[derive(Debug)]
pub enum Spawned {
    /// The kernel runs.
    Ready(Box<Kernel>, Option<Integration>),
    /// The kernel starts on a thread of its own; [`Starting::finished`] gives it.
    Starting(Starting),
}

/// A kernel start in progress on a thread of its own. Dropping it cancels the start; a kernel
/// the start still makes is then killed by the start's thread, as nobody takes it.
#[derive(Debug)]
pub struct Starting {
    cancel: Cancel,
    result: oneshot::Receiver<StartResult>,
    /// The last size the terminal took while the kernel started (the engine resizes while
    /// `Spawning`); the kernel takes it as soon as it is handed over.
    resized: Option<TerminalSize>,
}

impl Starting {
    /// Ends the start and the process it waits for. [`finished`](Self::finished) still gives
    /// a result: an error, or, when the start had already finished, its kernel, killed.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Whether [`cancel`](Self::cancel) was called (or the session stopped).
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// The terminal took `size` while the kernel starts: the kernel, which started with the
    /// size of its launch, is resized to the last such size when it is handed over.
    pub fn resize(&mut self, size: TerminalSize) {
        self.resized = Some(size);
    }

    /// The result, once the start finished. The kernel of a start that was cancelled is killed
    /// at once and still handed over, so that its exit is reported like any kernel's; any other
    /// kernel first takes the last size of [`resize`](Self::resize).
    pub async fn finished(&mut self) -> StartResult {
        let result = (&mut self.result).await.unwrap_or(Err(FailureReason::Other));
        self.taken(result)
    }

    /// [`finished`](Self::finished) without waiting: `None` while the start runs.
    pub fn try_finished(&mut self) -> Option<StartResult> {
        let result = match self.result.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => Err(FailureReason::Other),
        };
        Some(self.taken(result))
    }

    fn taken(&self, result: StartResult) -> StartResult {
        if let Ok((kernel, _)) = &result {
            if self.cancel.is_cancelled() {
                tracing::info!("the start was cancelled after it made its kernel; killing it");
                kernel.kill();
            } else if let Some(size) = self.resized {
                kernel.resize(size);
            }
        }
        result
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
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

/// A channel's write end: a pipe (native) or the agent's channel stream (WSL2).
type ChannelOut = Box<dyn Write + Send>;

/// One job for the channel writer.
enum ChannelJob {
    /// Write this line.
    Line(Vec<u8>),
    /// Write further lines to this pipe; the old one is closed.
    Switch(ChannelOut),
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

/// The kernel's terminal and containment: native, or a WSL2 distribution's through its agent.
enum Term {
    Native(Arc<Pty>),
    Wsl(Arc<WslPty>),
}

impl Term {
    fn pid(&self) -> u32 {
        match self {
            Term::Native(pty) => pty.pid(),
            Term::Wsl(pty) => pty.pid(),
        }
    }

    fn resize(&self, size: TerminalSize) {
        let result = match self {
            Term::Native(pty) => {
                pty.resize(PtySize::new(size.cols(), size.rows())).map_err(|e| e.to_string())
            }
            Term::Wsl(pty) => pty.resize(size.cols(), size.rows()).map_err(|e| e.to_string()),
        };
        if let Err(error) = result {
            tracing::debug!(%error, "resize failed");
        }
    }

    fn interrupt(&self) -> Result<(), String> {
        match self {
            Term::Native(pty) => pty.interrupt().map_err(|e| e.to_string()),
            Term::Wsl(pty) => pty.interrupt().map_err(|e| e.to_string()),
        }
    }

    fn terminate(&self) -> Result<(), String> {
        match self {
            Term::Native(pty) => pty.terminate().map_err(|e| e.to_string()),
            Term::Wsl(pty) => pty.terminate().map_err(|e| e.to_string()),
        }
    }

    fn kill(&self) -> Result<(), String> {
        match self {
            Term::Native(pty) => pty.kill().map_err(|e| e.to_string()),
            Term::Wsl(pty) => pty.kill().map_err(|e| e.to_string()),
        }
    }
}

impl Clone for Term {
    fn clone(&self) -> Term {
        match self {
            Term::Native(pty) => Term::Native(Arc::clone(pty)),
            Term::Wsl(pty) => Term::Wsl(Arc::clone(pty)),
        }
    }
}

/// What a WSL2 kernel adds.
#[derive(Debug, Default)]
struct WslInfo {
    /// The distribution.
    distro: String,
    /// Who the kernel runs as and that user's default shell, as the agent found them in
    /// `/etc/passwd` (untrusted, spec §12.1); `None` in fallback mode.
    identity: Option<(String, String)>,
    /// Why the agent was not used, in fallback mode.
    fallback: Option<FallbackReason>,
    /// What the agent noted about its private directory (A-1 `directory_note`; untrusted).
    note: Option<String>,
    /// The agent's stream ended without an exit report.
    lost: Arc<AtomicBool>,
    /// The serving of the producer connections the agent relays to the session's CROP
    /// endpoint, until the session host takes it to keep with the endpoint.
    crop: Option<WslCropServing>,
}

/// A running kernel.
pub struct Kernel {
    term: Term,
    writer: std::sync::mpsc::Sender<WriteJob>,
    interrupts: std::sync::mpsc::SyncSender<()>,
    queued_replies: Arc<AtomicU64>,
    degraded: bool,
    channel: Option<Channel>,
    wsl: Option<WslInfo>,
}

impl std::fmt::Debug for Kernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kernel").field("pid", &self.term.pid()).finish_non_exhaustive()
    }
}

/// What [`spawn`] needs besides the launch.
pub struct SpawnContext<'a> {
    /// The kernel session (for its environment, spec §6.7).
    pub kernel_session: KernelSessionId,
    /// Where the bootstrap plan's files go (a Console-owned, versioned directory), if known.
    pub integration_dir: Option<&'a Path>,
    /// The pseudoterminal's output, to the host's loop.
    pub output: OutputSender,
    /// The writer's and the waiter's events, to the host's loop.
    pub events: mpsc::UnboundedSender<Event>,
    /// Kernel-channel lines, to the host's loop.
    pub lines: mpsc::Sender<ChannelEvent>,
    /// The session's CROP endpoint (spec §9.1, ADR-115), if it has one: its name and token go
    /// into a native kernel's environment; a WSL2 kernel's agent relays to it
    /// ([`offer_wsl_crop`]).
    pub crop: Option<&'a Arc<crate::crop::Endpoint>>,
    /// The release channel of the session's daemon, for `CONSOLE_CHANNEL` (spec §6.8).
    pub channel: &'a str,
}

/// How WSL2 kernels are started: `wsl.exe`, the agent this host ships, the bounds of each step.
#[derive(Debug, Clone)]
pub struct WslSetup {
    /// `wsl.exe` and the Windows environment it runs with.
    pub launcher: WslLauncher,
    /// The agent binary to install for this machine's architecture.
    pub agent: PathBuf,
    /// The Linux `console` command line that ships with the agent (spec §9.2); a build without
    /// it starts kernels without `console`.
    pub cli: PathBuf,
    /// How long each step may take.
    pub timeouts: Timeouts,
}

impl WslSetup {
    /// The installed layout: `wsl.exe` from the Windows system directory, and the agent shipped
    /// next to the host, `<host's directory>/wsl-agent/<arch>/console-wsl-agent`, with the
    /// Linux `console` beside it (`cargo xtask wsl-agent` puts the development builds there).
    /// `None` where WSL2 kernels cannot run (not Windows, no `wsl.exe`).
    #[must_use]
    pub fn installed(env: Vec<(OsString, OsString)>) -> Option<WslSetup> {
        let launcher = match WslLauncher::system(env) {
            Ok(launcher) => launcher,
            Err(error) => {
                tracing::info!(%error, "no WSL2 here");
                return None;
            }
        };
        let arch = AgentArch::of_this_machine().map_or("unknown", AgentArch::as_str);
        let dir = std::env::current_exe().ok()?.parent()?.join("wsl-agent").join(arch);
        let (agent, cli) = (dir.join("console-wsl-agent"), dir.join("console"));
        Some(WslSetup { launcher, agent, cli, timeouts: Timeouts::default() })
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

/// The user's login environment as of now (spec §6.7); the host's own if it cannot be read.
fn login_environment() -> EnvBlock {
    LoginEnv::new(LoginEnvOptions::default()).current().unwrap_or_else(|error| {
        tracing::warn!(%error, "the login environment is not available; using the host's");
        EnvBlock::from_process()
    })
}

/// `login` with Console's variables and the launch spec's overrides
/// (`procenv::session_environment`, which also removes inherited `CONSOLE_CROP_*` variables),
/// then the session's own CROP endpoint and token when it has them, over anything else (spec
/// §9.1, ADR-115).
fn with_console_variables(
    login: EnvBlock,
    launch: &LaunchSpec,
    kernel_session: KernelSessionId,
    channel: &str,
    crop: Option<&crate::crop::CropVariables>,
) -> Result<Vec<(OsString, OsString)>, FailureReason> {
    let kernel_session_id = kernel_session.to_string();
    let identity = SessionIdentity {
        kernel_session_id: &kernel_session_id,
        console_version: env!("CARGO_PKG_VERSION"),
        channel,
    };
    let mut block =
        procenv::session_environment(login, &identity, &launch.env_overrides).map_err(|error| {
            tracing::warn!(%error, "the launch spec's environment cannot be honoured");
            FailureReason::Other
        })?;
    if let Some(crop) = crop {
        block.set(console_crop::ENDPOINT_VARIABLE, &crop.endpoint);
        block.set(console_crop::TOKEN_VARIABLE, crop.token());
    }
    Ok(block.to_vec())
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
    channel: &str,
    crop: Option<&crate::crop::CropVariables>,
) -> Result<Vec<(OsString, OsString)>, FailureReason> {
    with_console_variables(login_environment(), launch, kernel_session, channel, crop)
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

/// An environment as the operating system has it.
type OsEnv = Vec<(OsString, OsString)>;

/// Splits an environment into text variables, which a plan reads, and the others, which pass
/// through unless the plan sets them itself.
fn split_env(env: OsEnv) -> (Vec<(String, String)>, OsEnv) {
    let (mut text, mut other) = (Vec::new(), Vec::new());
    for (name, value) in env {
        match (name.to_str(), value.to_str()) {
            (Some(name), Some(value)) => text.push((name.to_owned(), value.to_owned())),
            _ => other.push((name, value)),
        }
    }
    other.retain(|(name, _)| !plan_owns(&name.to_string_lossy()));
    (text, other)
}

/// A variable a bootstrap plan sets itself.
fn plan_owns(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.starts_with("CONSOLE_KERNEL_") || name == "ZDOTDIR" || name == "XDG_DATA_DIRS"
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
    let (text, other) = split_env(env);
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
/// kernel channel); [`Spawned::Ready`] says how (see `console_session::Engine::spawned`). A
/// launch in a WSL2 distribution starts on a thread of its own through the distribution's agent
/// ([`start_wsl`], with the installed [`WslSetup`]): [`Spawned::Starting`].
pub fn spawn(
    launch: &LaunchSpec,
    size: TerminalSize,
    context: SpawnContext<'_>,
) -> Result<Spawned, FailureReason> {
    if let ExecEnv::Wsl { .. } = launch.env {
        let env = login_environment().to_vec();
        let setup = WslSetup::installed(env).ok_or(FailureReason::EnvironmentUnavailable)?;
        return Ok(Spawned::Starting(start_wsl(launch, size, context, setup)));
    }
    spawn_native(launch, size, context)
        .map(|(kernel, integration)| Spawned::Ready(Box::new(kernel), integration))
}

/// [`spawn`] of a launch on this host.
fn spawn_native(
    launch: &LaunchSpec,
    size: TerminalSize,
    context: SpawnContext<'_>,
) -> Result<(Kernel, Option<Integration>), FailureReason> {
    let cwd = match &launch.cwd {
        None => None,
        Some(EnvPath::Host(path)) => Some(path.clone()),
        Some(EnvPath::Wsl { .. }) => return Err(FailureReason::EnvironmentUnavailable),
    };
    let program = program(launch)?;
    let crop = context.crop.map(|endpoint| endpoint.variables());
    let env = environment(launch, context.kernel_session, context.channel, crop)?;
    let prepared = if launch.level == KernelLevel::Raw {
        None
    } else {
        prepare(launch, env.clone(), cwd.clone(), size, context.integration_dir)
    };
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
    let kernel = start_native(spec, inherited, ends, context, None)?;
    tracing::info!(pid = kernel.pid(), degraded = kernel.degraded, ?integration, "kernel started");
    Ok((kernel, integration))
}

/// Starts `spec` under the native backend with the threads that serve it.
fn start_native(
    spec: SpawnSpec,
    inherited: Vec<InheritedPipe>,
    ends: Option<(PipeWriter, PipeReader)>,
    context: SpawnContext<'_>,
    wsl: Option<WslInfo>,
) -> Result<Kernel, FailureReason> {
    let backend = backend().map_err(|error| {
        tracing::warn!(%error, "no pseudoterminal backend");
        FailureReason::HostUnavailable
    })?;
    let degraded = backend.is_degraded();
    let (pty, reader, writer) =
        Pty::spawn_inheriting(&backend, &spec, inherited).map_err(|error| {
            tracing::warn!(%error, "the kernel could not be started");
            failure(&error)
        })?;
    let ends = ends.map(|(to_shell, from_shell)| {
        (Box::new(to_shell) as ChannelOut, Box::new(from_shell) as ChannelIn)
    });
    let threads = Threads { reader, writer, ends, rebind: windows(), degraded, wsl };
    start_threads(Term::Native(Arc::new(pty)), threads, context)
}

/// A channel's read end: a pipe (native) or the agent's channel stream (WSL2).
type ChannelIn = Box<dyn Read + Send>;

/// The terminal's output as the reader thread reads it.
trait TermOutput: Read + Send + 'static {
    /// The transport's own start-up sequences, known once the first read returned (spec §5.8
    /// item 3; `console_pty::PtyReader::take_startup_noise`).
    fn startup_noise(&mut self) -> Vec<u8>;
}

impl TermOutput for console_pty::PtyReader {
    fn startup_noise(&mut self) -> Vec<u8> {
        self.take_startup_noise()
    }
}

/// A Linux pseudoterminal writes no start-up sequences of its own.
impl TermOutput for console_pty::wsl::WslReader {
    fn startup_noise(&mut self) -> Vec<u8> {
        Vec::new()
    }
}

/// What the threads of a kernel are started with.
struct Threads<R, W> {
    reader: R,
    writer: W,
    /// The host's ends of the kernel channel.
    ends: Option<(ChannelOut, ChannelIn)>,
    /// The kernel moves to a second channel after its hello (K-0 `rebind`, native Windows).
    rebind: bool,
    degraded: bool,
    wsl: Option<WslInfo>,
}

/// Starts the threads that serve a started kernel (module documentation); on failure the
/// kernel is killed.
fn start_threads<R: TermOutput, W: Write + Send + 'static>(
    term: Term,
    threads: Threads<R, W>,
    context: SpawnContext<'_>,
) -> Result<Kernel, FailureReason> {
    let Threads { reader, writer, ends, rebind, degraded, wsl } = threads;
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
    let waited = term.clone();
    let lost = wsl.as_ref().map(|info| Arc::clone(&info.lost));
    let wait = std::thread::Builder::new()
        .name("pty-wait".into())
        .spawn(move || wait_loop(&waited, &events, lost.as_deref()));
    let (interrupts, requests) = std::sync::mpsc::sync_channel::<()>(WAITING_INTERRUPTS);
    let interrupted = term.clone();
    let interrupt = std::thread::Builder::new()
        .name("pty-interrupt".into())
        .spawn(move || interrupt_loop(&interrupted, &requests));
    let mut started = read.and(write).and(wait).and(interrupt).map(drop);
    let mut channel = None;
    if let Some((to_shell, from_shell)) = ends {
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
        if let Err(error) = term.kill() {
            tracing::warn!(%error, "the kernel could not be killed");
        }
        return Err(FailureReason::Other);
    }
    Ok(Kernel { term, writer: jobs, interrupts, queued_replies, degraded, channel, wsl })
}

// --- WSL2 ----------------------------------------------------------------------------------

/// Starts `launch` in its WSL2 distribution (spec §6.10, ADR-116): checks, installs if needed,
/// and starts the agent `setup` names (`console_pty::wsl::launch`), then the kernel through it,
/// with the POSIX integration of its shell (spec §4.4). If the agent cannot be used, `wsl.exe`
/// runs under ConPTY at Raw level instead, and [`Kernel::wsl_fallback`] says why.
///
/// The kernel runs as the distribution's default user. Its program is the launch spec's (a
/// path in the distribution, or a name looked up on the distribution's `PATH`), or the user's
/// default shell from `/etc/passwd` when the launch spec names none.
///
/// This blocks until the kernel runs (seconds, more when the distribution's VM starts); the
/// session host calls [`start_wsl`], which runs it on a thread of its own.
pub fn spawn_wsl(
    launch: &LaunchSpec,
    size: TerminalSize,
    context: SpawnContext<'_>,
    setup: &WslSetup,
) -> Result<(Kernel, Option<Integration>), FailureReason> {
    spawn_wsl_cancellable(launch, size, context, None, setup, &Cancel::new())
}

/// [`spawn_wsl`] on a thread of its own: the returned [`Starting`] gives the result
/// ([`Starting::finished`]) and cancels the start.
#[must_use]
pub fn start_wsl(
    launch: &LaunchSpec,
    size: TerminalSize,
    context: SpawnContext<'_>,
    setup: WslSetup,
) -> Starting {
    let cancel = Cancel::new();
    let (reply, result) = oneshot::channel();
    let starting = Starting { cancel: cancel.clone(), result, resized: None };
    let launch = launch.clone();
    let SpawnContext { kernel_session, output, events, lines, crop, channel, .. } = context;
    // The thread holds the endpoint only weakly: a session that ends, or a start that is
    // cancelled, frees the endpoint and its token at once; the kernel takes it only once its
    // agent runs ([`spawn_wsl_cancellable`]).
    let crop = crop.map(Arc::downgrade);
    let channel = channel.to_owned();
    let started = std::thread::Builder::new().name("wsl-start".into()).spawn(move || {
        let context = SpawnContext {
            kernel_session,
            integration_dir: None,
            output,
            events,
            lines,
            crop: None,
            channel: &channel,
        };
        let result = spawn_wsl_cancellable(&launch, size, context, crop, &setup, &cancel);
        // Nobody takes the kernel any more (the session host dropped the start): it is killed,
        // never left running.
        if let Err(Ok((kernel, _))) = reply.send(result) {
            tracing::info!("nobody takes the WSL2 kernel that started; killing it");
            kernel.kill();
        }
    });
    if let Err(error) = started {
        // The thread's closure, and the sender in it, are gone: the start ends with an error.
        tracing::error!(%error, "no thread to start the WSL2 kernel");
    }
    starting
}

/// [`spawn_wsl`], ended early by `cancel` (then without a fallback). `later` is the session's
/// endpoint as a start on a thread of its own holds it: taken only once the agent runs, and
/// not when the start was cancelled or the session ended meanwhile.
fn spawn_wsl_cancellable(
    launch: &LaunchSpec,
    size: TerminalSize,
    context: SpawnContext<'_>,
    later: Option<std::sync::Weak<crate::crop::Endpoint>>,
    setup: &WslSetup,
    cancel: &Cancel,
) -> Result<(Kernel, Option<Integration>), FailureReason> {
    let ExecEnv::Wsl { distro } = &launch.env else {
        return Err(FailureReason::EnvironmentUnavailable);
    };
    if let Err(error) = console_pty::wsl::validate_distro_name(distro) {
        tracing::warn!(%error, "not a distribution name");
        return Err(FailureReason::EnvironmentUnavailable);
    }
    let target = WslTarget { distro, user: None };
    let binary = agent_binary(&setup.agent, &setup.cli);
    let cli = binary.as_ref().ok().and_then(AgentBinary::cli).map(|cli| {
        Box::new(CliLink { name: cli.file_name().as_bytes().to_vec(), sha256: cli.sha256 })
    });
    let started = binary
        .map_err(LaunchError::Fallback)
        .and_then(|agent| start_agent(&setup.launcher, &target, &agent, setup.timeouts, cancel));
    match started {
        Ok(agent) => {
            // Until the kernel runs, a cancel ends the agent (and so its wait). A kernel that
            // runs is handed over even when a cancel came meanwhile: `Starting` kills it, and
            // its exit is reported like any kernel's.
            cancel.arm(&agent);
            let held = later.filter(|_| !cancel.is_cancelled()).and_then(|weak| weak.upgrade());
            let SpawnContext {
                kernel_session,
                integration_dir,
                output,
                events,
                lines,
                crop,
                channel,
            } = context;
            let context = SpawnContext {
                kernel_session,
                integration_dir,
                output,
                events,
                lines,
                crop: crop.or(held.as_ref()),
                channel,
            };
            let kernel = agent_kernel(agent, launch, size, context, distro, cli);
            cancel.disarm();
            kernel
        }
        Err(LaunchError::Cancelled) => Err(FailureReason::Other),
        // Cancelled before the fallback: none is started.
        Err(LaunchError::Fallback(_)) if cancel.is_cancelled() => Err(FailureReason::Other),
        Err(LaunchError::Fallback(reason)) => {
            fallback_kernel(reason, launch, size, context, setup, &target)
        }
    }
}

/// Why a WSL2 kernel runs in fallback mode, as the surface is told (spec §6.10).
fn fallback_reason(reason: FallbackReason) -> WslFallbackReason {
    match reason {
        FallbackReason::NotShipped => WslFallbackReason::NotShipped,
        FallbackReason::ArchUnsupported => WslFallbackReason::ArchUnsupported,
        FallbackReason::RootUser => WslFallbackReason::RootUser,
        FallbackReason::CheckFailed => WslFallbackReason::CheckFailed,
        FallbackReason::InstallFailed => WslFallbackReason::InstallFailed,
        FallbackReason::InstallDirNotPrivate => WslFallbackReason::InstallDirNotPrivate,
        FallbackReason::AgentFileNotPrivate => WslFallbackReason::AgentFileNotPrivate,
        FallbackReason::ChecksumMismatch => WslFallbackReason::ChecksumMismatch,
        FallbackReason::LaunchFailed => WslFallbackReason::LaunchFailed,
    }
}

/// Answers the daemon's path and link questions for a WSL2 kernel through its agent (host 1.3
/// `translate_path`, `resolve_link`; spec §13.4: translation runs inside the distribution, with
/// `wslpath` rules). Each answer may take up to [`WSL_TRANSLATE_TIMEOUT`]: call it off the
/// host's loop.
#[derive(Debug, Clone)]
pub struct Translator {
    pty: Arc<WslPty>,
    distro: String,
}

impl Translator {
    /// The path of `query` in the environment it asks for: a Windows path in the kernel's
    /// distribution, or a path of the distribution on Windows. UNAVAILABLE for another
    /// distribution or when the agent did not answer; NONE when `wslpath` found no form.
    #[must_use]
    pub fn translate(&self, query: &PathQuery) -> PathAnswer {
        let found = match (&query.path, &query.to) {
            (EnvPath::Host(path), ExecEnv::Wsl { distro }) if self.ours(distro) => {
                match path.to_str() {
                    Some(path) => match self.ask(Direction::ToLinux, path) {
                        Resolution::Found(found) => Resolution::Found(EnvPath::Wsl {
                            distro: self.distro.clone(),
                            path: found,
                        }),
                        Resolution::None => Resolution::None,
                        Resolution::Unavailable => Resolution::Unavailable,
                    },
                    None => Resolution::None,
                }
            }
            (EnvPath::Wsl { distro, path }, ExecEnv::Host) if self.ours(distro) => {
                match self.ask(Direction::ToWindows, path) {
                    Resolution::Found(found) => {
                        Resolution::Found(EnvPath::Host(PathBuf::from(wsl_localhost(&found))))
                    }
                    Resolution::None => Resolution::None,
                    Resolution::Unavailable => Resolution::Unavailable,
                }
            }
            _ => Resolution::Unavailable,
        };
        // What the distribution answered is untrusted: only an absolute, valid path goes out.
        let resolution = match found {
            Resolution::Found(path) if path.validate().is_ok() && path.check_absolute().is_ok() => {
                Resolution::Found(path)
            }
            Resolution::Found(_) | Resolution::None => Resolution::None,
            Resolution::Unavailable => Resolution::Unavailable,
        };
        PathAnswer { req: query.req, resolution }
    }

    /// The file a `file:` URI printed in the kernel names (spec §13.4: "OSC 7 and OSC 8
    /// `file://` URIs from WSL2 kernels are resolved inside that distribution"): its path in
    /// the distribution, read by the URI rules of a WSL2 session (`console_wsl::uri`), and its
    /// Windows form from `wslpath` (`\\wsl.localhost\<distro>\…`, or a drive path for a file
    /// under the automount root). NONE when the URI names no file there or the answer is not a
    /// local file of this machine.
    #[must_use]
    pub fn resolve(&self, query: &LinkQuery) -> LinkAnswer {
        let env = ExecEnv::Wsl { distro: self.distro.clone() };
        let resolution = match console_wsl::uri::resolve_file_uri(&query.uri, &env, None) {
            Ok(EnvPath::Wsl { distro, path: inside }) => {
                match self.ask(Direction::ToWindows, &inside) {
                    Resolution::Found(windows) => {
                        let link = ResolvedLink {
                            path: EnvPath::Wsl { distro, path: inside },
                            host_path: EnvPath::Host(PathBuf::from(wsl_localhost(&windows))),
                        };
                        if link.check_for(&env).is_ok() {
                            Resolution::Found(link)
                        } else {
                            Resolution::None
                        }
                    }
                    Resolution::None => Resolution::None,
                    Resolution::Unavailable => Resolution::Unavailable,
                }
            }
            Ok(EnvPath::Host(_)) | Err(_) => Resolution::None,
        };
        LinkAnswer { req: query.req, resolution }
    }

    fn ours(&self, distro: &str) -> bool {
        distro.eq_ignore_ascii_case(&self.distro)
    }

    /// `wslpath` inside the distribution, through the agent: the path as UTF-8 text.
    fn ask(&self, to: Direction, path: &str) -> Resolution<String> {
        match self.pty.translate(to, path.as_bytes(), WSL_TRANSLATE_TIMEOUT) {
            Ok(Translation::Path(found)) => match String::from_utf8(found) {
                Ok(found) if !found.is_empty() => Resolution::Found(found),
                _ => Resolution::None,
            },
            Ok(Translation::None) => Resolution::None,
            Ok(Translation::Failed) | Err(_) => Resolution::Unavailable,
        }
    }
}

/// A distribution's Windows path in the form spec §13.4 names: `\\wsl.localhost\<distro>\…`
/// where `wslpath` of an older WSL gives `\\wsl$\<distro>\…`; any other path unchanged.
fn wsl_localhost(path: &str) -> String {
    const OLD: &str = r"\\wsl$\";
    match path.get(..OLD.len()) {
        Some(prefix) if prefix.eq_ignore_ascii_case(OLD) => {
            format!(r"\\wsl.localhost\{}", &path[OLD.len()..])
        }
        _ => path.to_owned(),
    }
}

/// The agent binary at `path`, for this machine's architecture, with the Linux `console`
/// command line at `cli` when one ships (spec §9.2).
fn agent_binary(path: &Path, cli: &Path) -> Result<AgentBinary, FallbackReason> {
    let arch = AgentArch::of_this_machine().ok_or(FallbackReason::NotShipped)?;
    let bytes = std::fs::read(path).map_err(|error| {
        tracing::warn!(%error, path = %path.display(), "the WSL agent binary cannot be read");
        FallbackReason::NotShipped
    })?;
    let agent = AgentBinary::new(arch, env!("CARGO_PKG_VERSION"), bytes)
        .map_err(|_| FallbackReason::NotShipped)?;
    match std::fs::read(cli) {
        Ok(cli) => Ok(agent.with_cli(cli)),
        Err(error) => {
            tracing::info!(%error, path = %cli.display(), "no console command line for WSL2");
            Ok(agent)
        }
    }
}

/// `dir` in front of the `PATH` of `env` (the files directory's `bin`, where the agent links
/// the `console` command line, spec §9.2); without a `PATH`, the distribution's usual one after
/// it.
fn with_bin_on_path(env: &mut EnvVars, dir: &[u8]) {
    match env.iter_mut().find(|(name, _)| name == b"PATH") {
        Some((_, path)) => {
            let mut value = dir.to_vec();
            value.push(b':');
            value.extend_from_slice(path);
            *path = value;
        }
        None => {
            let mut value = dir.to_vec();
            value.extend_from_slice(
                b":/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            );
            env.push((b"PATH".to_vec(), value));
        }
    }
}

/// Text, if the bytes are UTF-8.
fn text(bytes: &[u8]) -> Option<String> {
    String::from_utf8(bytes.to_vec()).ok()
}

/// The environment of a WSL2 kernel (spec §6.7 "WSL2: the distribution's own login environment,
/// plus only Console's variables"): the agent's environment as the distribution gave it,
/// Console's variables (with `crop`, the agent's CROP socket inside the distribution and the
/// session's token, spec §9.1), then the launch spec's overrides. A variable that is not text
/// passes through unless Console sets its name.
fn wsl_environment(
    base: &[(Vec<u8>, Vec<u8>)],
    launch: &LaunchSpec,
    kernel_session: KernelSessionId,
    channel: &str,
    crop: Option<&crate::crop::CropVariables>,
) -> Result<EnvVars, FailureReason> {
    let mut block = EnvBlock::new(NameCase::Sensitive);
    let mut raw = Vec::new();
    for (name, value) in base {
        match (std::str::from_utf8(name), std::str::from_utf8(value)) {
            (Ok(name), Ok(value)) => block.set(name, value),
            _ => raw.push((name.clone(), value.clone())),
        }
    }
    let env = with_console_variables(block, launch, kernel_session, channel, crop)?;
    let mut env: Vec<(Vec<u8>, Vec<u8>)> = env
        .into_iter()
        .filter_map(|(name, value)| {
            Some((name.into_string().ok()?.into_bytes(), value.into_string().ok()?.into_bytes()))
        })
        .collect();
    raw.retain(|(name, _)| {
        !name.starts_with(b"CONSOLE_") && !env.iter().any(|(set, _)| set == name)
    });
    env.extend(raw);
    Ok(env)
}

/// The working directory of a WSL2 kernel, as a path in the distribution: a path of the same
/// distribution as it is; a Windows path translated inside the distribution (spec §13.4:
/// applying a workspace root to a kernel in another environment); `None` (the user's home)
/// when there is none or it has no form there.
fn wsl_cwd(agent: &Agent, launch: &LaunchSpec, distro: &str) -> Option<Vec<u8>> {
    let absolute = |path: Vec<u8>| path.starts_with(b"/").then_some(path);
    match &launch.cwd {
        None => None,
        Some(EnvPath::Wsl { distro: theirs, path }) if theirs.eq_ignore_ascii_case(distro) => {
            absolute(path.clone().into_bytes())
        }
        Some(EnvPath::Wsl { .. }) => {
            tracing::info!("a working directory of another distribution; starting at home");
            None
        }
        Some(EnvPath::Host(path)) => {
            let path = path.to_str()?;
            match agent.translate(Direction::ToLinux, path.as_bytes(), WSL_TRANSLATE_TIMEOUT) {
                Ok(Translation::Path(path)) => absolute(path),
                other => {
                    tracing::info!(?other, "the working directory has no form in the distribution");
                    None
                }
            }
        }
    }
}

/// A WSL2 kernel's integration: what the agent starts instead of the plain launch.
struct WslPlan {
    program: Vec<u8>,
    args: Vec<Vec<u8>>,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    files: Vec<SpawnFile>,
    channel: bool,
    integration: Integration,
}

/// The bootstrap plan of a WSL2 kernel (spec §4.4): the POSIX scripts of its shell, written by
/// the agent into its private directory, and the channel the agent made. `None` when the
/// launch has no plan or the agent has no directory or channel: the kernel then runs at Raw
/// level (spec §4.2).
fn wsl_plan(
    launch: &LaunchSpec,
    program: &str,
    env: &[(Vec<u8>, Vec<u8>)],
    hello: &Hello,
) -> Option<WslPlan> {
    let (mut text_env, mut other) = (Vec::new(), Vec::new());
    for (name, value) in env {
        match (std::str::from_utf8(name), std::str::from_utf8(value)) {
            (Ok(name), Ok(value)) => text_env.push((name.to_owned(), value.to_owned())),
            _ => other.push((name.clone(), value.clone())),
        }
    }
    other.retain(|(name, _)| !plan_owns(&String::from_utf8_lossy(name)));
    let names = hello.channel.map(|fds| ChannelNames {
        from_host: fds.from_host.to_string(),
        to_host: fds.to_host.to_string(),
    });
    let dir = hello.files_dir.as_deref().and_then(text);
    let spec = LaunchSpec { env: ExecEnv::Host, program: program.to_owned(), ..launch.clone() };
    let request = BootstrapRequest {
        spec: &spec,
        base_env: &text_env,
        channel: names.as_ref(),
        // Ends in `/`, so that the plan's joins give POSIX paths on every host.
        integration_dir: Path::new(dir.as_deref().unwrap_or("")),
        windows: false,
    };
    let plan = match console_kernel::plan(&request) {
        Ok(plan) => plan,
        Err(error) => {
            tracing::info!(%error, "no integration for this WSL2 launch");
            return None;
        }
    };
    if !plan.files.is_empty() && dir.is_none() {
        tracing::warn!("the agent has no private directory for the kernel's files");
        return None;
    }
    let integration = match (plan.level, plan.prompt) {
        (KernelLevel::Full, prompt) => Integration::Full(KernelChannel { rebind: false, prompt }),
        (_, Some(markers)) => Integration::Prompt(markers),
        (_, None) => return None,
    };
    let mut env: Vec<(Vec<u8>, Vec<u8>)> =
        plan.env.into_iter().map(|(name, value)| (name.into_bytes(), value.into_bytes())).collect();
    env.extend(other);
    Some(WslPlan {
        program: plan.program.into_bytes(),
        args: plan.args.into_iter().map(String::into_bytes).collect(),
        env,
        files: plan
            .files
            .into_iter()
            .map(|file| SpawnFile {
                path: file.relative_path.into_bytes(),
                contents: file.contents.into_bytes(),
            })
            .collect(),
        channel: matches!(integration, Integration::Full(_)),
        integration,
    })
}

fn wsl_failure(error: &WslError) -> FailureReason {
    match error {
        WslError::SpawnFailed(SpawnFailure::ProgramNotFound) => FailureReason::ProgramNotFound,
        WslError::SpawnFailed(SpawnFailure::CwdNotFound) => FailureReason::WorkingDirectoryNotFound,
        WslError::SpawnFailed(SpawnFailure::AccessDenied) => FailureReason::AccessDenied,
        WslError::SpawnFailed(_) => FailureReason::Other,
        _ => FailureReason::EnvironmentUnavailable,
    }
}

/// The kernel of `launch`, started through `agent`.
fn agent_kernel(
    agent: Agent,
    launch: &LaunchSpec,
    size: TerminalSize,
    context: SpawnContext<'_>,
    distro: &str,
    cli: Option<Box<CliLink>>,
) -> Result<(Kernel, Option<Integration>), FailureReason> {
    let hello = agent.hello().clone();
    let identity = text(&hello.user).zip(text(&hello.shell));
    // The `console` command line, copied by the agent, once checked, into `bin/` of its files
    // directory (spec §9.2): only where the agent has that directory.
    let cli = cli.zip(hello.files_dir.clone());
    let program = if launch.program.is_empty() {
        text(&hello.shell).ok_or(FailureReason::ProgramNotFound)?
    } else {
        launch.program.clone()
    };
    let cwd = wsl_cwd(&agent, launch, distro);
    // The session's CROP endpoint, which the agent relays from its socket inside the
    // distribution (spec §9.1, ADR-115 item 5): only when the agent has a socket.
    let socket = hello.crop_endpoint.as_deref().and_then(text);
    let endpoint = context.crop.filter(|_| socket.is_some());
    let relayed =
        endpoint.zip(socket).map(|(endpoint, socket)| endpoint.variables().relayed_at(socket));
    let mut env = wsl_environment(
        &hello.env,
        launch,
        context.kernel_session,
        context.channel,
        relayed.as_ref(),
    )?;
    if let Some((_, files_dir)) = &cli {
        with_bin_on_path(&mut env, &[files_dir.as_slice(), b"bin"].concat());
    }
    let mut spawn = Spawn {
        program: program.clone().into_bytes(),
        args: launch.args.iter().map(|arg| arg.clone().into_bytes()).collect(),
        env,
        cwd,
        cols: size.cols(),
        rows: size.rows(),
        files: Vec::new(),
        channel: false,
        user: None,
        crop_token: None,
        cli: cli.map(|(link, _)| link),
    };
    let mut integration = None;
    if launch.level != KernelLevel::Raw
        && let Some(plan) = wsl_plan(launch, &program, &spawn.env, &hello)
    {
        spawn.program = plan.program;
        spawn.args = plan.args;
        spawn.env = plan.env;
        spawn.files = plan.files;
        spawn.channel = plan.channel;
        integration = Some(plan.integration);
    }
    // The token the agent checks and the endpoint its connections are served by are one.
    let offer = endpoint.map(|endpoint| offer_wsl_crop(&mut spawn, endpoint));
    let session = agent.spawn(spawn, WSL_SPAWN_TIMEOUT).map_err(|error| {
        tracing::warn!(%error, "the agent could not start the kernel");
        wsl_failure(&error)
    })?;
    let console_pty::wsl::WslSession { pty, reader, writer, channel, crop } = session;
    // Without a token there is no relay, and a producer connection from the agent ends the
    // session (A-1). A relay that cannot be served is dropped: it refuses further connections.
    let crop = match (offer, crop) {
        (Some(offer), Some(relay)) => match offer.serve(relay) {
            Ok(serving) => Some(serving),
            Err(error) => {
                tracing::warn!(%error, "the agent's CROP connections cannot be served");
                None
            }
        },
        _ => None,
    };
    let ends = channel.map(|(to_shell, from_shell)| {
        (Box::new(to_shell) as ChannelOut, Box::new(from_shell) as ChannelIn)
    });
    let note =
        hello.directory_note.as_deref().map(|note| String::from_utf8_lossy(note).into_owned());
    let lost = Arc::new(AtomicBool::new(false));
    let wsl = WslInfo { distro: distro.to_owned(), identity, fallback: None, note, lost, crop };
    let threads = Threads { reader, writer, ends, rebind: false, degraded: false, wsl: Some(wsl) };
    let kernel = start_threads(Term::Wsl(Arc::new(pty)), threads, context)?;
    tracing::info!(pid = kernel.pid(), distro, ?integration, "WSL2 kernel started by its agent");
    Ok((kernel, integration))
}

/// Adds `names` to `WSLENV`, so that `wsl.exe` passes those variables into the distribution.
fn forward_to_wsl(env: &mut Vec<(OsString, OsString)>, names: &[&str]) {
    let at = env.iter().position(|(name, _)| name.eq_ignore_ascii_case("WSLENV"));
    let mut list: Vec<String> = at
        .and_then(|at| env[at].1.to_str())
        .map(|value| {
            value.split(':').filter(|entry| !entry.is_empty()).map(str::to_owned).collect()
        })
        .unwrap_or_default();
    for name in names {
        if !list.iter().any(|entry| entry.split('/').next() == Some(*name)) {
            list.push((*name).to_owned());
        }
    }
    let value = OsString::from(list.join(":"));
    match at {
        Some(at) => env[at].1 = value,
        None => env.push(("WSLENV".into(), value)),
    }
}

/// How long a relayed producer has to take what is left for it once the session's endpoint
/// has ended its connection; then the connection is closed whatever remains.
const RELAY_SEND_GRACE: Duration = Duration::from_secs(2);

/// The WSL2 side of a session's CROP endpoint (ADR-115 item 5, ADR-116 §7): the token the agent
/// checks, and the serving of the connections it relays, both from one endpoint
/// ([`offer_wsl_crop`]), so that the token a kernel's agent holds and the endpoint its
/// producers reach can never be two different ones.
pub struct WslCropOffer {
    context: crate::crop::Context,
}

impl std::fmt::Debug for WslCropOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WslCropOffer").finish_non_exhaustive()
    }
}

/// Offers `endpoint` to the WSL2 kernel that `spawn` starts: sets the spawn's `crop_token` to
/// the endpoint's token. The offer then serves the relay of the session that spawn made
/// ([`WslCropOffer::serve`]).
pub fn offer_wsl_crop(spawn: &mut Spawn, endpoint: &crate::crop::Endpoint) -> WslCropOffer {
    spawn.crop_token = Some(endpoint.variables().token().as_bytes().to_vec());
    WslCropOffer { context: endpoint.context() }
}

impl WslCropOffer {
    /// Serves the producer connections `relay` (the session of the offered spawn) carries as
    /// the endpoint's own: each goes to [`crate::crop::serve_submissions`] with the endpoint's
    /// context (the agent has checked and removed the token line; the limits, among them the
    /// 16 open connections, are shared with the native endpoint's) and the producer's PID as
    /// the agent reports it. A connection's data is passed on before its credit goes back to
    /// the agent, so a connection whose submissions wait slows only its own producer. Runs on
    /// threads of its own until the agent is gone or the returned [`WslCropServing`] is
    /// dropped.
    pub fn serve(self, relay: CropRelay) -> std::io::Result<WslCropServing> {
        let relay = Arc::new(relay);
        let (events_tx, events) = mpsc::channel::<CropEvent>(64);
        let (stop, stopped) = oneshot::channel::<()>();
        let stopping = Arc::new(AtomicBool::new(false));
        let open = Arc::new(AtomicU64::new(0));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let (dispatcher, counted) = (Arc::clone(&relay), Arc::clone(&open));
        let context = self.context;
        std::thread::Builder::new().name("wsl-crop".into()).spawn(move || {
            runtime.block_on(relay_connections(dispatcher, context, events, stopped, counted));
        })?;
        let watched = Arc::clone(&stopping);
        std::thread::Builder::new().name("wsl-crop-events".into()).spawn(move || {
            loop {
                if watched.load(Ordering::SeqCst) {
                    return;
                }
                match relay.next_event_held(Duration::from_secs(1)) {
                    Some(event) => {
                        if events_tx.blocking_send(event).is_err() {
                            return;
                        }
                    }
                    None if relay.ended() || events_tx.is_closed() => return,
                    None => {}
                }
            }
        })?;
        Ok(WslCropServing { stop: Some(stop), stopping, open })
    }
}

/// Serving a WSL2 agent's relayed CROP connections ([`WslCropOffer::serve`]). Dropping it
/// (together with the session's endpoint, when the kernel ends) closes every relayed connection
/// and ends the serving; it does not wait for that.
pub struct WslCropServing {
    stop: Option<oneshot::Sender<()>>,
    stopping: Arc<AtomicBool>,
    open: Arc<AtomicU64>,
}

impl std::fmt::Debug for WslCropServing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WslCropServing").field("open", &self.open_connections()).finish()
    }
}

impl WslCropServing {
    /// The relayed connections being served now.
    #[must_use]
    pub fn open_connections(&self) -> u64 {
        self.open.load(Ordering::SeqCst)
    }
}

impl Drop for WslCropServing {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

/// What one relayed connection's task takes from the agent: data, or the producer's close.
enum FromProducer {
    Data(Vec<u8>),
    Closed,
}

/// Dispatches the relay's events to one task per connection, and forgets a connection as soon
/// as its task has ended, whichever side ended it (the agent sends no close for a connection
/// the host closed). On `stop` it closes every connection still open.
async fn relay_connections(
    relay: Arc<CropRelay>,
    context: crate::crop::Context,
    mut events: mpsc::Receiver<CropEvent>,
    mut stop: oneshot::Receiver<()>,
    open: Arc<AtomicU64>,
) {
    let mut connections: std::collections::HashMap<u32, mpsc::UnboundedSender<FromProducer>> =
        std::collections::HashMap::new();
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                if let Ok(conn) = joined {
                    connections.remove(&conn);
                }
            }
            event = events.recv() => {
                let Some(event) = event else { break };
                match event {
                    CropEvent::Open { conn, pid } => {
                        // At most the connection's A-1 window waits in this channel (its
                        // credit goes back once the task has written the bytes on), and at
                        // most 64 KiB more in the task's in-memory stream.
                        let (to_task, from_agent) = mpsc::unbounded_channel();
                        connections.insert(conn, to_task);
                        let (relay, context) = (Arc::clone(&relay), context.clone());
                        tasks.spawn(async move {
                            relay_connection(conn, pid, relay, context, from_agent).await;
                            conn
                        });
                    }
                    CropEvent::Data { conn, data } => {
                        let len = data.len();
                        let delivered = connections
                            .get(&conn)
                            .is_some_and(|task| task.send(FromProducer::Data(data)).is_ok());
                        if !delivered {
                            // The connection's task has ended: the bytes go nowhere.
                            relay.consumed(conn, len);
                        }
                    }
                    CropEvent::Closed { conn } => {
                        if let Some(task) = connections.get(&conn) {
                            let _ = task.send(FromProducer::Closed);
                        }
                    }
                }
            }
        }
        open.store(connections.len() as u64, Ordering::SeqCst);
    }
    // Ended: the connections still open are closed (their tasks then end with the endpoint's
    // side), and nothing waits long for them.
    for conn in connections.keys() {
        if let Err(error) = relay.close(*conn) {
            tracing::debug!(%error, conn, "a relayed CROP connection could not be closed");
        }
    }
    connections.clear();
    open.store(0, Ordering::SeqCst);
    let _ = tokio::time::timeout(RELAY_SEND_GRACE, async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
}

/// One relayed connection: [`crate::crop::serve_submissions`] on one end of an in-memory
/// stream, the agent's connection on the other. Ends, and closes the agent's connection, when
/// the endpoint has ended it and what it wrote is passed on, or [`RELAY_SEND_GRACE`] after the
/// endpoint ended it when the producer takes nothing.
async fn relay_connection(
    conn: u32,
    pid: Option<u32>,
    relay: Arc<CropRelay>,
    context: crate::crop::Context,
    mut from_agent: mpsc::UnboundedReceiver<FromProducer>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (host_side, agent_side) = tokio::io::duplex(64 * 1024);
    let (mut from_host, mut to_host) = tokio::io::split(agent_side);
    let mut served = tokio::spawn(crate::crop::serve_submissions(host_side, pid, context));
    let mut served_done = false;
    let credit = Arc::clone(&relay);
    // Producer → endpoint; the credit goes back as the endpoint takes the bytes.
    let inbound = tokio::spawn(async move {
        while let Some(item) = from_agent.recv().await {
            match item {
                FromProducer::Data(data) => {
                    if to_host.write_all(&data).await.is_err() {
                        break;
                    }
                    credit.consumed(conn, data.len());
                }
                FromProducer::Closed => break,
            }
        }
        let _ = to_host.shutdown().await;
    });
    // Endpoint → producer, until the endpoint ends the connection.
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let read = tokio::select! {
            read = from_host.read(&mut buffer) => read,
            _ = &mut served, if !served_done => {
                served_done = true;
                continue;
            }
        };
        let Ok(read @ 1..) = read else { break };
        let data = buffer[..read].to_vec();
        let sender = Arc::clone(&relay);
        let send = tokio::task::spawn_blocking(move || sender.send(conn, &data));
        if !sent_or_abandoned(send, &mut served, &mut served_done, RELAY_SEND_GRACE).await {
            break;
        }
    }
    inbound.abort();
    // A send still waiting for the producer's credit fails once the connection is closed.
    if let Err(error) = relay.close(conn) {
        tracing::debug!(%error, conn, "a relayed CROP connection could not be closed");
    }
    if !served_done {
        let _ = served.await;
    }
}

/// Waits for `send` (a write to the producer, which waits for its credit), but once the
/// endpoint has ended the connection (`served`) at most `grace` longer: `false` when it failed
/// or the producer took nothing in that time.
async fn sent_or_abandoned<T: Send + 'static>(
    send: tokio::task::JoinHandle<std::io::Result<T>>,
    served: &mut tokio::task::JoinHandle<()>,
    served_done: &mut bool,
    grace: Duration,
) -> bool {
    tokio::pin!(send);
    loop {
        let ended = *served_done;
        let deadline = async move {
            if ended {
                tokio::time::sleep(grace).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            sent = &mut send => return matches!(sent, Ok(Ok(_))),
            _ = &mut *served, if !*served_done => *served_done = true,
            () = deadline => return false,
        }
    }
}

/// The fallback (spec §6.10): `wsl.exe` itself under ConPTY, at Raw level, with Console's
/// variables passed into the distribution through `WSLENV`.
fn fallback_kernel(
    reason: FallbackReason,
    launch: &LaunchSpec,
    size: TerminalSize,
    context: SpawnContext<'_>,
    setup: &WslSetup,
    target: &WslTarget<'_>,
) -> Result<(Kernel, Option<Integration>), FailureReason> {
    tracing::warn!(
        reason = reason.as_str(),
        "the WSL agent cannot be used; wsl.exe runs under ConPTY at Raw level (fallback mode)"
    );
    let cwd = match &launch.cwd {
        Some(EnvPath::Wsl { path, .. }) => Some(path.as_str()),
        _ => None,
    };
    let program =
        (!launch.program.is_empty()).then_some((launch.program.as_str(), launch.args.as_slice()));
    let args = console_pty::wsl::fallback_args(target, cwd, program).map_err(|error| {
        tracing::warn!(%error, "the fallback cannot be started");
        FailureReason::EnvironmentUnavailable
    })?;
    let mut block = EnvBlock::new(NameCase::NATIVE);
    for (name, value) in &setup.launcher.env {
        block.set(name.clone(), value.clone());
    }
    // No CROP in the fallback: a Windows endpoint cannot be reached from inside the
    // distribution (`console show` there says so: it finds the kernel session's variable and
    // no endpoint).
    let mut env =
        with_console_variables(block, launch, context.kernel_session, context.channel, None)?;
    let mut forwarded = vec![
        "TERM",
        "COLORTERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        procenv::KERNEL_SESSION_VARIABLE,
        procenv::CHANNEL_VARIABLE,
    ];
    forwarded.extend(launch.env_overrides.iter().map(|(name, _)| name.as_str()));
    forward_to_wsl(&mut env, &forwarded);
    let spec = SpawnSpec {
        program: setup.launcher.program.clone().into_os_string(),
        args: args.into_iter().map(OsString::from).collect(),
        cwd: None,
        env,
        size: PtySize::new(size.cols(), size.rows()),
    };
    let wsl =
        WslInfo { distro: target.distro.to_owned(), fallback: Some(reason), ..WslInfo::default() };
    let kernel = start_native(spec, Vec::new(), None, context, Some(wsl))?;
    tracing::info!(pid = kernel.pid(), "WSL2 kernel started in fallback mode");
    Ok((kernel, None))
}

// --- the threads ---------------------------------------------------------------------------

fn read_loop<R: TermOutput>(mut reader: R, output: &OutputSender) {
    let mut first = true;
    let mut timer = profile::Timer::start();
    let mut buffer = vec![0u8; READ_CHUNK];
    loop {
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
            let noise = reader.startup_noise();
            if !noise.is_empty() && !output.transport_start(noise) {
                return;
            }
        }
        if !output.push(&buffer[..read]) {
            return;
        }
        timer.lap(profile::Counter::HandNs);
    }
    output.end();
}

fn write_loop(
    mut writer: impl Write,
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
fn interrupt_loop(term: &Term, requests: &std::sync::mpsc::Receiver<()>) {
    while requests.recv().is_ok() {
        if let Err(error) = term.interrupt() {
            tracing::debug!(%error, "interrupt failed");
        }
    }
}

/// Waits for the kernel's exit and reports it. A WSL2 kernel whose agent went away without an
/// exit report is lost (spec §6.8 "WSL VM shutdown"): `lost` is set, and the exit reported is
/// unknown.
fn wait_loop(term: &Term, events: &mpsc::UnboundedSender<Event>, lost: Option<&AtomicBool>) {
    // An hour per wait: the thread sleeps and wakes for the exit (no timer wakeups above 1 Hz,
    // spec §1.5 M-09).
    const WAIT: Duration = Duration::from_secs(3600);
    let exit = loop {
        match term {
            Term::Native(pty) => match pty.wait(WAIT) {
                Ok(Some(status)) => break kernel_exit(status),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "waiting for the kernel failed");
                    break KernelExit::Unknown;
                }
            },
            Term::Wsl(pty) => match pty.wait(WAIT) {
                Some(AgentEnd::Exited(status)) => break kernel_exit(status),
                Some(AgentEnd::Lost) => {
                    tracing::warn!("the WSL agent went away without an exit report: WSL stopped");
                    if let Some(lost) = lost {
                        lost.store(true, Ordering::SeqCst);
                    }
                    break KernelExit::Unknown;
                }
                // The host ended the agent: it broke the protocol or could not be written to
                // (logged where it was found), not a stopped VM.
                Some(AgentEnd::Broken) => break KernelExit::Unknown,
                // The host ended the agent's process after a terminate or kill that did not
                // reach it: the kernel's process group went with it.
                Some(AgentEnd::Killed) => break KernelExit::Signal(9),
                None => {}
            },
        }
    };
    let _ = events.send(Event::Exited(exit));
}

/// Writes the kernel channel's lines in order. A line for a channel that is gone (the kernel
/// closed it, or the host did) is dropped; the kernel never sees half a line, because a write
/// that fails ends the channel.
fn channel_write_loop(mut pipe: Option<ChannelOut>, jobs: &std::sync::mpsc::Receiver<ChannelJob>) {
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
fn start_channel_reader(pipe: ChannelIn, reader: Reader) -> std::io::Result<()> {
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

    /// The kernel's process ID (for a WSL2 kernel through its agent: inside the distribution).
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.term.pid()
    }

    /// Why a WSL2 kernel runs `wsl.exe` under ConPTY instead of through its agent (spec §6.10
    /// "the surface shows that it is in fallback mode"); `None` for every other kernel.
    #[must_use]
    pub fn wsl_fallback(&self) -> Option<FallbackReason> {
        self.wsl.as_ref().and_then(|wsl| wsl.fallback)
    }

    /// What the agent of a WSL2 kernel noted about its private directory: why it passed over a
    /// place, or that it has none (then no Full level for shells that need files, and no CROP).
    /// Untrusted text from the distribution, for the surface to show (ADR-116).
    #[must_use]
    pub fn wsl_note(&self) -> Option<&str> {
        self.wsl.as_ref()?.note.as_deref()
    }

    /// Who a WSL2 kernel started through its agent runs as, and that user's default shell from
    /// `/etc/passwd` (host 1.3 `kernel_hello.wsl`; untrusted, spec §12.1).
    #[must_use]
    pub fn wsl_identity(&self) -> Option<(&str, &str)> {
        let (user, shell) = self.wsl.as_ref()?.identity.as_ref()?;
        Some((user, shell))
    }

    /// How a WSL2 kernel runs, as its `kernel_hello` reports it (host 1.3; spec §6.10): through
    /// its agent as a user, or in fallback mode and why. `None` for a kernel on the host.
    #[must_use]
    pub fn wsl_kernel(&self) -> Option<WslKernel> {
        let wsl = self.wsl.as_ref()?;
        let identity = wsl
            .identity
            .as_ref()
            .map(|(user, shell)| WslIdentity { user: user.clone(), shell: shell.clone() });
        Some(WslKernel { identity, fallback: wsl.fallback.map(fallback_reason) })
    }

    /// The serving of the CROP connections a WSL2 kernel's agent relays (ADR-116 §7), for the
    /// session host to keep with the session's endpoint and drop with it when the session ends.
    pub fn take_crop_serving(&mut self) -> Option<WslCropServing> {
        self.wsl.as_mut()?.crop.take()
    }

    /// What answers the daemon's path and link questions for a WSL2 kernel that runs through
    /// its agent (host 1.3, spec §13.4); `None` for every other kernel.
    #[must_use]
    pub fn translator(&self) -> Option<Translator> {
        let (Term::Wsl(pty), Some(wsl)) = (&self.term, self.wsl.as_ref()) else { return None };
        Some(Translator { pty: Arc::clone(pty), distro: wsl.distro.clone() })
    }

    /// `Some(WslStopped)` once a WSL2 kernel's agent went away without an exit report (spec
    /// §6.8 "WSL VM shutdown", §6.10): its exit was reported as unknown.
    #[must_use]
    pub fn lost(&self) -> Option<LostReason> {
        let wsl = self.wsl.as_ref()?;
        wsl.lost.load(Ordering::SeqCst).then_some(LostReason::WslStopped)
    }

    /// Translates `path` inside the distribution of a WSL2 kernel started through its agent
    /// (spec §13.4, `wslpath`), waiting at most [`WSL_TRANSLATE_TIMEOUT`]; `None` for every
    /// other kernel.
    #[must_use]
    pub fn wsl_translate(
        &self,
        to: Direction,
        path: &[u8],
    ) -> Option<Result<Translation, WslError>> {
        match &self.term {
            Term::Wsl(pty) => Some(pty.translate(to, path, WSL_TRANSLATE_TIMEOUT)),
            Term::Native(_) => None,
        }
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
        self.term.resize(size);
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
        if let Err(error) = self.term.terminate() {
            tracing::debug!(%error, "terminate failed");
        }
    }

    /// Ends the kernel and everything it started (spec §6.7).
    pub fn kill(&self) {
        if let Err(error) = self.term.kill() {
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
    /// that process: `(from host, to host)`. A WSL2 kernel never rebinds (POSIX kernels close
    /// their channel descriptors for every program they start).
    pub fn rebind(&mut self, pid: u32) -> Result<(String, String), std::io::Error> {
        let Term::Native(pty) = &self.term else {
            return Err(std::io::Error::other("a WSL2 kernel does not rebind"));
        };
        let channel = self.channel.as_mut().ok_or_else(|| std::io::Error::other("no channel"))?;
        let (from_host_read, to_shell) = console_pty::anonymous_pipe()?;
        let (from_shell, to_host_write) = console_pty::anonymous_pipe()?;
        let hand_over = |pipe: InheritedPipe| {
            pty.hand_over(pid, pipe).map_err(|error| std::io::Error::other(error.to_string()))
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
        start_channel_reader(Box::new(from_shell), reader)?;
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
            let _ = channel.writer.send(ChannelJob::Switch(Box::new(next)));
        }
    }

    /// Closes the kernel channel (spec §4.2 fallback): the host's write ends at once, so that a
    /// kernel that starts later finds its channel ended, and its read ends as soon as their
    /// reader threads wake (see [`start_channel_reader`]); nothing read is reported any more.
    /// For a WSL2 kernel the agent closes its end too.
    pub fn close_channel(&mut self) {
        if let Some(channel) = self.channel.as_mut() {
            channel.closed.store(true, Ordering::SeqCst);
            channel.next = None;
            let _ = channel.writer.send(ChannelJob::Close);
            if let Term::Wsl(pty) = &self.term
                && let Err(error) = pty.close_channel()
            {
                tracing::debug!(%error, "the agent's channel could not be closed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A write to a relayed producer that never completes (it takes no credit): given up
    /// `grace` after the endpoint ended its connection, never before (review of half 2, M1).
    #[tokio::test]
    async fn a_producer_that_reads_nothing_is_given_up_after_the_grace() {
        let never = || tokio::spawn(async { std::future::pending::<std::io::Result<()>>().await });
        let grace = Duration::from_millis(200);
        // The endpoint has ended: given up after the grace.
        let mut served = tokio::spawn(async {});
        let mut served_done = false;
        let started = std::time::Instant::now();
        assert!(!sent_or_abandoned(never(), &mut served, &mut served_done, grace).await);
        assert!(served_done);
        assert!(started.elapsed() >= grace);
        // The endpoint still serves: the write is waited for.
        let mut serving = tokio::spawn(std::future::pending::<()>());
        let mut serving_done = false;
        let waited = tokio::time::timeout(
            grace * 3,
            sent_or_abandoned(never(), &mut serving, &mut serving_done, grace),
        )
        .await;
        assert!(waited.is_err(), "given up while the endpoint still serves");
        assert!(!serving_done);
        serving.abort();
        // A write that completes is a write that was sent, whatever the endpoint does.
        let done = tokio::spawn(async { Ok::<(), std::io::Error>(()) });
        let mut ended = tokio::spawn(async {});
        let mut ended_done = false;
        assert!(sent_or_abandoned(done, &mut ended, &mut ended_done, grace).await);
    }
}
