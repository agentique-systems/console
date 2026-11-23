//! Kernels, launch specs, profiles, and the kernel session lifecycle (spec §2.1, §2.5, §3.6,
//! §4.2, §6.6).
//!
//! A [`KernelSession`] is the daemon's record of one running kernel. It enforces the rules of
//! spec §3.6 and §6.6 that do not depend on any document:
//!
//! * execution is sequential: one run at a time, further submissions queue in order;
//! * execution numbers count the runs that started in this kernel session, from 1;
//! * a Raw-level kernel goes from `Starting` to a single permanent `Busy` run;
//! * `Ended`, `Failed`, and `Lost` are final. A restart creates a new kernel session, with a new
//!   [`KernelSessionId`], bound to the same surface ([`KernelSession::restart`]).
//!
//! ```text
//! Starting ──fail──▶ Failed(reason)
//!    └──Hello──▶ Idle ⇄ Busy(run) ── any number of runs, attach/detach
//!                  ├── kernel exited ─────────────────▶ Ended(status)
//!                  ├── end requested ─▶ Ending ───────▶ Ended(status)
//!                  └── host or PTY lost ──────────────▶ Lost(reason)
//! ```
//!
//! Attaching and detaching clients are deliberately not events: presentation never changes a
//! kernel session (spec P-03, §3.10 invariant).

use std::collections::{HashSet, VecDeque};

use crate::env::{EnvPath, ExecEnv, PathError};
use crate::ids::{KernelSessionId, ProfileId, RunId, SurfaceId};
use crate::limits::{
    MAX_LAUNCH_BYTES, MAX_TERMINAL_COLS, MAX_TERMINAL_ROWS, MAX_TITLE_CHARS, MIN_TERMINAL_COLS,
    MIN_TERMINAL_ROWS, has_control_chars,
};

/// How a kernel integrates with Console (spec §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KernelLevel {
    /// Cells are submitted over the kernel channel; boundaries and exit status are exact and
    /// authenticated.
    Full,
    /// Cells are typed into the terminal; prompt boundaries are unverified.
    Prompt,
    /// The whole kernel session is one live cell; nothing is submitted.
    Raw,
}

impl KernelLevel {
    /// True when runs at this level have verified boundaries and exit status: they come from
    /// markers carrying the run's single-use token (spec §4.9).
    #[must_use]
    pub fn verifies_runs(self) -> bool {
        self == KernelLevel::Full
    }

    fn rank(self) -> u8 {
        match self {
            KernelLevel::Raw => 0,
            KernelLevel::Prompt => 1,
            KernelLevel::Full => 2,
        }
    }
}

/// What a kernel session is started with (spec §2.1 "Launch spec", §2.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    /// Execution environment the kernel runs in.
    pub env: ExecEnv,
    /// Program to run, in the syntax of `env`. Empty only in a WSL2 distribution: the default
    /// shell of the distribution's user, read from `/etc/passwd` inside it (spec §6.10).
    pub program: String,
    /// Arguments, not including the program name.
    pub args: Vec<String>,
    /// Initial working directory, in `env`'s syntax; `None` uses the environment's default.
    pub cwd: Option<EnvPath>,
    /// Environment variables set for the kernel, in order.
    pub env_overrides: Vec<(String, String)>,
    /// Integration level requested for the kernel (spec §4.2).
    pub level: KernelLevel,
}

impl LaunchSpec {
    /// Checks the spec: a program is named (in a WSL2 distribution it may be left to the user's
    /// default shell, spec §6.10), no string carries NUL, variable names are non-empty and
    /// contain no `=`, the environment and `cwd` are valid ([`EnvPath::validate`]) and `cwd` is
    /// a path of the launch environment (spec §13.4: paths never cross environments silently),
    /// and everything together is at most [`MAX_LAUNCH_BYTES`].
    pub fn validate(&self) -> Result<(), KernelError> {
        let invalid = KernelError::InvalidLaunch;
        if self.program.is_empty() && !matches!(self.env, ExecEnv::Wsl { .. }) {
            return Err(invalid("program is empty"));
        }
        let cwd_len = self.cwd.as_ref().map_or(0, |cwd| match cwd {
            EnvPath::Host(path) => path.as_os_str().len(),
            EnvPath::Wsl { path, .. } => path.len(),
        });
        let total = self.program.len()
            + self.args.iter().map(String::len).sum::<usize>()
            + self.env_overrides.iter().map(|(n, v)| n.len() + v.len()).sum::<usize>()
            + cwd_len;
        if total > MAX_LAUNCH_BYTES {
            return Err(invalid("launch spec is too large"));
        }
        let strings = std::iter::once(&self.program).chain(&self.args);
        if strings
            .chain(self.env_overrides.iter().flat_map(|(n, v)| [n, v]))
            .any(|s| s.contains('\0'))
        {
            return Err(invalid("a string contains NUL"));
        }
        if self.env_overrides.iter().any(|(name, _)| name.is_empty() || name.contains('=')) {
            return Err(invalid("environment variable name is empty or contains '='"));
        }
        self.env.validate().map_err(KernelError::InvalidPath)?;
        if let Some(cwd) = &self.cwd {
            check_native(cwd, &self.env)?;
        }
        Ok(())
    }
}

fn check_native(path: &EnvPath, env: &ExecEnv) -> Result<(), KernelError> {
    path.validate().map_err(KernelError::InvalidPath)?;
    if path.is_native_to(env) { Ok(()) } else { Err(KernelError::ForeignPath) }
}

/// A named, reusable launch spec; surfaces are created from profiles (spec §2.1 "Profile").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// Stable identity.
    pub id: ProfileId,
    /// Display name. Never a key (spec §2.4).
    pub name: String,
    /// What a kernel session of this profile is started with.
    pub launch: LaunchSpec,
}

impl Profile {
    /// Checks the name (at most [`MAX_TITLE_CHARS`], no control characters) and the launch spec.
    pub fn validate(&self) -> Result<(), KernelError> {
        if !is_valid_name(&self.name) {
            return Err(KernelError::InvalidLaunch("profile name is too long or has controls"));
        }
        self.launch.validate()
    }
}

/// True for a display name Console accepts: at most [`MAX_TITLE_CHARS`] characters and no
/// control characters (spec §12.2).
#[must_use]
pub fn is_valid_name(name: &str) -> bool {
    name.chars().count() <= MAX_TITLE_CHARS && !has_control_chars(name)
}

/// A kernel session's terminal size: one size at a time (spec §3.5, §7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalSize {
    cols: u16,
    rows: u16,
}

impl TerminalSize {
    /// A size within the bounds of [`crate::limits`]: at least 20 × 4 (spec §3.9) and at most
    /// [`MAX_TERMINAL_COLS`] × [`MAX_TERMINAL_ROWS`].
    pub fn new(cols: u16, rows: u16) -> Result<Self, KernelError> {
        let cols_ok = (MIN_TERMINAL_COLS..=MAX_TERMINAL_COLS).contains(&cols);
        let rows_ok = (MIN_TERMINAL_ROWS..=MAX_TERMINAL_ROWS).contains(&rows);
        if cols_ok && rows_ok { Ok(Self { cols, rows }) } else { Err(KernelError::InvalidSize) }
    }

    /// A requested size clamped into the bounds (spec §7.6 "clamped to the minimum pane size").
    #[must_use]
    pub fn clamped(cols: u32, rows: u32) -> Self {
        let clamp = |v: u32, min: u16, max: u16| -> u16 {
            u16::try_from(v.clamp(u32::from(min), u32::from(max))).unwrap_or(max)
        };
        Self {
            cols: clamp(cols, MIN_TERMINAL_COLS, MAX_TERMINAL_COLS),
            rows: clamp(rows, MIN_TERMINAL_ROWS, MAX_TERMINAL_ROWS),
        }
    }

    /// Width in columns.
    #[must_use]
    pub fn cols(self) -> u16 {
        self.cols
    }

    /// Height in rows.
    #[must_use]
    pub fn rows(self) -> u16 {
        self.rows
    }
}

/// How a kernel process ended, as the operating system reported it (spec §6.6 `Ended(status)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KernelExit {
    /// The process exited with this code.
    Code(i32),
    /// The process was ended by this POSIX signal.
    Signal(i32),
    /// The process ended but its status could not be collected.
    Unknown,
}

/// Why a kernel session could not start (spec §6.6 `Failed(reason)`). Never carries text from
/// the launch spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureReason {
    /// The program does not exist in the execution environment.
    ProgramNotFound,
    /// The working directory does not exist in the execution environment.
    WorkingDirectoryNotFound,
    /// The system refused to start the program (spec §12.3: reported, never worked around).
    AccessDenied,
    /// The execution environment is not available, for example a WSL distribution that no
    /// longer exists (spec §10.4).
    EnvironmentUnavailable,
    /// The session host could not be started (spec §6.3).
    HostUnavailable,
    /// Any other start failure.
    Other,
}

/// Why a live kernel session was lost (spec §6.6 `Lost(reason)`, §6.8, §10.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LostReason {
    /// The session host crashed or its pseudoterminal was lost (spec §6.8).
    HostLost,
    /// The WSL VM stopped ("Session ended — WSL stopped", spec §10.4).
    WslStopped,
    /// The machine restarted or the user logged out ("Session ended — system restart").
    SystemRestart,
    /// The daemon was lost without its hosts ("Session ended — engine stopped").
    EngineStopped,
}

/// Why a WSL2 kernel runs `wsl.exe` itself under ConPTY instead of through its agent: its
/// fallback mode (spec §6.10 "Fallback", ADR-116), which the surface shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WslFallbackReason {
    /// This build ships no agent for the machine's architecture.
    NotShipped,
    /// The distribution reported another architecture than the agent's.
    ArchUnsupported,
    /// The distribution's user is root, and the agent never runs as root.
    RootUser,
    /// The distribution could not run the agent's check.
    CheckFailed,
    /// The agent could not be installed in the distribution.
    InstallFailed,
    /// The agent's install directory in the distribution is not private.
    InstallDirNotPrivate,
    /// The installed agent can be written by another user, so it is never started.
    AgentFileNotPrivate,
    /// The installed agent does not match the agent this build ships.
    ChecksumMismatch,
    /// The verified agent did not start.
    LaunchFailed,
    /// A reason this build does not know (one a later build sends), or none given: the kernel
    /// still runs in fallback mode. Never sent by this build.
    Unknown,
}

/// Who a WSL2 kernel runs as: the distribution's user and that user's default shell from
/// `/etc/passwd`, as the agent found them (spec §6.10). Text from the distribution, untrusted
/// (spec §12.1): [`WslIdentity::is_valid`] says whether it is within bounds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WslIdentity {
    /// The user: 1 to [`crate::limits::MAX_WSL_USER_BYTES`] bytes without control characters.
    pub user: String,
    /// The shell: an absolute POSIX path ([`EnvPath::validate`] rules).
    pub shell: String,
}

impl WslIdentity {
    /// True when the user is 1 to [`crate::limits::MAX_WSL_USER_BYTES`] bytes without control
    /// characters and the shell is an absolute POSIX path without control characters, at most
    /// [`crate::limits::MAX_PATH_BYTES`].
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let user_ok = !self.user.is_empty()
            && self.user.len() <= crate::limits::MAX_WSL_USER_BYTES
            && !has_control_chars(&self.user);
        let shell = EnvPath::Wsl { distro: "d".into(), path: self.shell.clone() };
        user_ok && shell.validate().is_ok()
    }
}

/// How a WSL2 kernel runs, as its session host reported when the kernel became ready (spec
/// §6.10; host protocol 1.3 `kernel_hello`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WslKernel {
    /// Who the kernel runs as, through the agent; `None` in fallback mode, and when the report
    /// was out of bounds.
    pub identity: Option<WslIdentity>,
    /// Fallback mode (`wsl.exe` under ConPTY) and why; `None`: the kernel runs through the
    /// agent.
    pub fallback: Option<WslFallbackReason>,
}

/// Lifecycle state of a kernel session (spec §6.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KernelState {
    /// The session host is starting the kernel.
    Starting,
    /// The kernel waits for the next run.
    Idle,
    /// The kernel executes this run.
    Busy(RunId),
    /// An end was requested and is escalating (spec §6.7); the run that was executing, if any.
    Ending(Option<RunId>),
    /// The kernel process ended. Final.
    Ended(KernelExit),
    /// The kernel could not start. Final.
    Failed(FailureReason),
    /// The host or pseudoterminal was lost. Final.
    Lost(LostReason),
}

impl KernelState {
    /// True while a kernel process may be alive.
    #[must_use]
    pub fn is_live(self) -> bool {
        matches!(self, Self::Starting | Self::Idle | Self::Busy(_) | Self::Ending(_))
    }

    /// True for the final states, which never change again (spec §6.6).
    #[must_use]
    pub fn is_final(self) -> bool {
        !self.is_live()
    }

    /// The run the kernel is executing, if any.
    #[must_use]
    pub fn run(self) -> Option<RunId> {
        match self {
            Self::Busy(run) | Self::Ending(Some(run)) => Some(run),
            _ => None,
        }
    }
}

/// A lifecycle event of a kernel session (spec §6.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KernelEvent {
    /// The kernel is ready for its first run, at this level: the integration's `Hello` on the
    /// kernel channel (Full), or its first prompt boundary (Prompt). The level may be lower than
    /// requested when integration falls back (spec §4.2), down to Raw: integration did not come
    /// up, and the kernel is one live run from now on, its fallback run
    /// ([`KernelSession::with_fallback_run`]), which the session host started itself. A Raw
    /// launch has no `Hello`.
    Hello(KernelLevel),
    /// The user asked to end the kernel (spec §3.10 "End kernel").
    EndRequested,
    /// The kernel process ended.
    Exited(KernelExit),
    /// The kernel could not be started. Valid until the kernel got going: before `Hello`, or
    /// for a Raw-level kernel before its one run started.
    SpawnFailed(FailureReason),
    /// The host or pseudoterminal was lost.
    Lost(LostReason),
}

/// What a kernel session left behind when it reached a final state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Termination {
    /// The run that was executing. It ends as `Interrupted` unless its end was observed
    /// (spec §4.5 rule 3).
    pub run_in_progress: Option<RunId>,
    /// Queued runs that never started, in submission order. They end `Interrupted` without
    /// starting; nothing re-executes them (spec §3.6 "No hidden replay").
    pub never_started: Vec<RunId>,
}

/// What a lifecycle event ([`KernelSession::apply`]) leaves the daemon to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// Nothing beyond the new state.
    Continued,
    /// Integration fell back to Raw level (`Hello(Raw)`, spec §4.2): the session lives on,
    /// executing its fallback run. `withdrawn` are the queued runs, in submission order, which a
    /// Raw kernel cannot run: like [`Termination::never_started`] they end `Interrupted` without
    /// starting, and nothing re-executes them.
    FellBack {
        /// The queued runs that can no longer run.
        withdrawn: Vec<RunId>,
    },
    /// The session reached a final state.
    Ended(Termination),
}

/// A kernel session operation that is not valid now. The session is unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KernelError {
    /// The launch spec is not usable.
    #[error("invalid launch spec: {0}")]
    InvalidLaunch(&'static str),
    /// A terminal size outside the bounds.
    #[error("terminal size out of bounds")]
    InvalidSize,
    /// A path of another execution environment (spec §13.4).
    #[error("path belongs to another execution environment")]
    ForeignPath,
    /// An invalid path or environment.
    #[error(transparent)]
    InvalidPath(PathError),
    /// The operation is not valid in the kernel's current state.
    #[error("not valid while the kernel is {0:?}")]
    WrongState(KernelState),
    /// The kernel's level does not allow the operation (spec §4.2).
    #[error("not valid for a {0:?}-level kernel")]
    WrongLevel(KernelLevel),
    /// The run is already queued or executing.
    #[error("run {0} was already submitted")]
    AlreadySubmitted(RunId),
    /// The run is not in the queue.
    #[error("run {0} is not queued")]
    NotQueued(RunId),
    /// The run is not the one the kernel is executing.
    #[error("run {0} is not executing")]
    NotExecuting(RunId),
    /// The run already reported its start.
    #[error("run {0} has already started")]
    AlreadyStarted(RunId),
    /// A restart must use a new kernel session ID (spec §2.4).
    #[error("a restarted kernel needs a new kernel session id")]
    ReusedId,
    /// The stored parts of a kernel session disagree ([`KernelSession::restore`]).
    #[error("inconsistent kernel session record: {0}")]
    Inconsistent(&'static str),
}

/// The daemon's record of one kernel session (spec §2.1 "Kernel session", §6.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelSession {
    id: KernelSessionId,
    surface: SurfaceId,
    launch: LaunchSpec,
    level: KernelLevel,
    state: KernelState,
    size: TerminalSize,
    cwd: Option<EnvPath>,
    runs_started: u64,
    current_started: bool,
    // The kernel got going: `Hello` arrived (Full, Prompt), or the one run started (Raw).
    ready: bool,
    queue: VecDeque<RunId>,
    // The run a Full or Prompt kernel becomes if its integration does not come up.
    fallback_run: Option<RunId>,
    // How a WSL2 kernel runs, once its host said (spec §6.10).
    wsl: Option<WslKernel>,
}

/// What clients see of a kernel session (spec §7.3 "kernel session status").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelSessionInfo {
    /// Identity; never reused.
    pub id: KernelSessionId,
    /// The surface this kernel session is bound to. A kernel session never owns a document
    /// (spec §2.2).
    pub surface: SurfaceId,
    /// What it was started with.
    pub launch: LaunchSpec,
    /// The level in effect: the requested one, or the one integration fell back to (§4.2).
    pub level: KernelLevel,
    /// Lifecycle state.
    pub state: KernelState,
    /// The terminal size (spec §7.6).
    pub size: TerminalSize,
    /// The last working directory the kernel reported (spec §10.4).
    pub cwd: Option<EnvPath>,
    /// The run a Full or Prompt kernel becomes if its integration does not come up, or became
    /// when it did (spec §4.2; [`KernelSession::with_fallback_run`]). Part of the session's
    /// record, so a restarted daemon recognises the run.
    pub fallback_run: Option<RunId>,
    /// How a WSL2 kernel runs: through its agent as a user, or in fallback mode and why (spec
    /// §6.10). `None` for a kernel on the host, and for a WSL2 kernel until it is ready.
    pub wsl: Option<WslKernel>,
}

impl KernelSession {
    /// A new kernel session in `Starting`, bound to `surface`.
    pub fn new(
        id: KernelSessionId,
        surface: SurfaceId,
        launch: LaunchSpec,
        size: TerminalSize,
    ) -> Result<Self, KernelError> {
        launch.validate()?;
        Ok(Self {
            id,
            surface,
            level: launch.level,
            cwd: launch.cwd.clone(),
            launch,
            state: KernelState::Starting,
            size,
            runs_started: 0,
            current_started: false,
            ready: false,
            queue: VecDeque::new(),
            fallback_run: None,
            wsl: None,
        })
    }

    /// The same new session with its fallback run: the run a Full or Prompt kernel becomes when
    /// its integration does not come up (spec §4.2 fallback to Raw level). The daemon allocates
    /// it with the launch, names it to the session host (`launch.raw_run`, host protocol 1.1),
    /// and keeps it with the session's record ([`KernelSession::restore`]); the host starts it
    /// itself when it falls back, without a dispatch. A session without one never falls back to
    /// Raw (a host of protocol 1.0 never does); a Raw launch has its one run instead.
    pub fn with_fallback_run(mut self, run: RunId) -> Result<KernelSession, KernelError> {
        if self.launch.level == KernelLevel::Raw {
            return Err(KernelError::WrongLevel(KernelLevel::Raw));
        }
        if self.state != KernelState::Starting || self.queue.contains(&run) {
            return Err(KernelError::WrongState(self.state));
        }
        self.fallback_run = Some(run);
        Ok(self)
    }

    /// The run this kernel becomes if it falls back to Raw level, or became when it did.
    #[must_use]
    pub fn fallback_run(&self) -> Option<RunId> {
        self.fallback_run
    }

    /// Rebuilds the daemon's record of a kernel session from what its store kept, after a daemon
    /// restart or a reboot (spec §10.4): `info` as stored (state, level in effect, size, last
    /// working directory), the runs that started (`runs_started`, the last execution number
    /// handed out), whether the run in progress (`info.state.run()`) reported its start (its
    /// run record is no longer queued), and the queued runs in submission order. The fallback
    /// run ([`KernelSession::with_fallback_run`]) is part of `info`, so that a restarted daemon
    /// recognises that run when the host reports it.
    ///
    /// None of the rules for a new session apply ([`KernelSession::new`] starts in `Starting` at
    /// the requested level, with no runs): state, level, counts, and queue are taken as stored,
    /// and the launch spec is not checked again, so a session started under earlier rules is
    /// restored as it ran ([`KernelSession::restart`] checks the launch spec of its successor).
    /// Restoring a live session never contacts or changes a kernel; the daemon then applies what
    /// its host reports, or `Lost` when the host is gone (spec §6.6), whose [`Termination`]
    /// lists the run in progress and the queued runs.
    ///
    /// Only the agreement of the parts is checked ([`KernelError::Inconsistent`] otherwise): the
    /// level is the requested one or a fallback below it (Raw whenever Raw was requested), and
    /// the requested one while `Starting`; a final session has no queue; a queued run appears
    /// once and is not the run in progress; a kernel at Raw level has at most its one run; a
    /// started run in progress has an execution number; the working directory belongs to the
    /// launch environment; only a Full or Prompt launch has a fallback run, which is never
    /// queued, and is the run of a kernel that fell back to Raw while it lives.
    ///
    /// The store does not record whether a Full- or Prompt-level kernel that was ending, or had
    /// ended, before its first run had sent `Hello`; such a session is restored as one that had
    /// not. That matters only while it is ending: it then accepts a spawn failure, which a host
    /// reports only before `Hello`.
    pub fn restore(
        info: KernelSessionInfo,
        runs_started: u64,
        current_started: bool,
        queued: impl IntoIterator<Item = RunId>,
    ) -> Result<KernelSession, KernelError> {
        use KernelError::Inconsistent;
        let KernelSessionInfo { id, surface, launch, level, state, size, cwd, fallback_run, wsl } =
            info;
        if wsl.is_some() && !matches!(launch.env, ExecEnv::Wsl { .. }) {
            return Err(Inconsistent("WSL2 facts for a kernel on the host"));
        }
        let queue: VecDeque<RunId> = queued.into_iter().collect();
        // The level in effect decides: a kernel that fell back to Raw is a Raw kernel.
        let raw = level == KernelLevel::Raw;
        let fell_back = raw && launch.level != KernelLevel::Raw;
        if (launch.level == KernelLevel::Raw && !raw) || level.rank() > launch.level.rank() {
            return Err(Inconsistent("level does not match the requested level"));
        }
        if state == KernelState::Starting && (level != launch.level || runs_started != 0) {
            return Err(Inconsistent("a starting kernel has its requested level and no runs"));
        }
        if state.is_final() && !queue.is_empty() {
            return Err(Inconsistent("a final kernel session has no queue"));
        }
        let unique: HashSet<RunId> = queue.iter().copied().collect();
        if unique.len() != queue.len() || state.run().is_some_and(|run| unique.contains(&run)) {
            return Err(Inconsistent("a run is queued twice, or queued and in progress"));
        }
        if current_started && (state.run().is_none() || runs_started == 0) {
            return Err(Inconsistent("a started run in progress needs an execution number"));
        }
        if let Some(cwd) = &cwd {
            check_native(cwd, &launch.env)
                .map_err(|_| Inconsistent("working directory of another environment"))?;
        }
        let fallback_ok = match fallback_run {
            None => !fell_back,
            Some(_) if launch.level == KernelLevel::Raw => false,
            Some(run) if fell_back => state.is_final() || state.run() == Some(run),
            Some(run) => !unique.contains(&run) && state.run() != Some(run),
        };
        if !fallback_ok {
            return Err(Inconsistent("the fallback run does not match the level and state"));
        }
        let ready = if raw {
            let raw_ok = match state {
                KernelState::Starting => queue.len() <= 1,
                KernelState::Idle => false,
                KernelState::Busy(_) | KernelState::Ending(Some(_)) => {
                    queue.is_empty() && runs_started == u64::from(current_started)
                }
                KernelState::Ending(None) => queue.len() <= 1 && runs_started == 0,
                KernelState::Ended(_) | KernelState::Failed(_) | KernelState::Lost(_) => {
                    runs_started <= 1
                }
            };
            if !raw_ok {
                return Err(Inconsistent("a Raw-level kernel has exactly one run"));
            }
            runs_started == 1
        } else {
            match state {
                KernelState::Starting => false,
                KernelState::Idle | KernelState::Busy(_) | KernelState::Ending(Some(_)) => true,
                KernelState::Ending(None)
                | KernelState::Ended(_)
                | KernelState::Failed(_)
                | KernelState::Lost(_) => runs_started > 0,
            }
        };
        Ok(KernelSession {
            id,
            surface,
            launch,
            level,
            state,
            size,
            cwd,
            runs_started,
            current_started,
            ready,
            queue,
            fallback_run,
            wsl,
        })
    }

    /// The kernel session that replaces this one on the same surface (spec §3.10 "Restart
    /// kernel", §6.6, §10.4): a new ID, the same launch spec in the last reported working
    /// directory and the same execution environment, execution numbers from 1 again. Valid
    /// only once this session is final. It has no fallback run yet: a run belongs to one kernel
    /// session, so the daemon gives it a new one ([`KernelSession::with_fallback_run`]).
    pub fn restart(&self, id: KernelSessionId) -> Result<KernelSession, KernelError> {
        if self.state.is_live() {
            return Err(KernelError::WrongState(self.state));
        }
        if id == self.id {
            return Err(KernelError::ReusedId);
        }
        let mut launch = self.launch.clone();
        if self.cwd.is_some() {
            launch.cwd.clone_from(&self.cwd);
        }
        KernelSession::new(id, self.surface, launch, self.size)
    }

    /// Identity.
    #[must_use]
    pub fn id(&self) -> KernelSessionId {
        self.id
    }

    /// The surface this kernel session is bound to.
    #[must_use]
    pub fn surface(&self) -> SurfaceId {
        self.surface
    }

    /// What it was started with.
    #[must_use]
    pub fn launch(&self) -> &LaunchSpec {
        &self.launch
    }

    /// The level in effect.
    #[must_use]
    pub fn level(&self) -> KernelLevel {
        self.level
    }

    /// Lifecycle state.
    #[must_use]
    pub fn state(&self) -> KernelState {
        self.state
    }

    /// The terminal size.
    #[must_use]
    pub fn size(&self) -> TerminalSize {
        self.size
    }

    /// The last reported working directory.
    #[must_use]
    pub fn cwd(&self) -> Option<&EnvPath> {
        self.cwd.as_ref()
    }

    /// How many runs have started; the last execution number handed out.
    #[must_use]
    pub fn runs_started(&self) -> u64 {
        self.runs_started
    }

    /// Queued runs in the order they will execute.
    pub fn queued(&self) -> impl Iterator<Item = RunId> + '_ {
        self.queue.iter().copied()
    }

    /// What clients see of this kernel session.
    #[must_use]
    pub fn info(&self) -> KernelSessionInfo {
        KernelSessionInfo {
            id: self.id,
            surface: self.surface,
            launch: self.launch.clone(),
            level: self.level,
            state: self.state,
            size: self.size,
            cwd: self.cwd.clone(),
            fallback_run: self.fallback_run,
            wsl: self.wsl.clone(),
        }
    }

    /// How a WSL2 kernel runs (spec §6.10), once its host said.
    #[must_use]
    pub fn wsl(&self) -> Option<&WslKernel> {
        self.wsl.as_ref()
    }

    /// Records how a WSL2 kernel runs, as its host reported with the kernel's `Hello` (spec
    /// §6.10: "the surface shows that it is in fallback mode"). An identity out of bounds is
    /// dropped. Refused for a kernel on the host.
    pub fn set_wsl(&mut self, mut wsl: WslKernel) -> Result<(), KernelError> {
        if !matches!(self.launch.env, ExecEnv::Wsl { .. }) {
            return Err(KernelError::InvalidLaunch("WSL2 facts for a kernel on the host"));
        }
        if wsl.identity.as_ref().is_some_and(|identity| !identity.is_valid()) {
            wsl.identity = None;
        }
        self.wsl = Some(wsl);
        Ok(())
    }

    /// Queues a run (spec §3.6 "further submissions queue"). A Full- or Prompt-level kernel
    /// accepts runs until it ends; a Raw-level kernel accepts exactly one, before it starts.
    pub fn submit(&mut self, run: RunId) -> Result<(), KernelError> {
        if self.queue.contains(&run) || self.state.run() == Some(run) {
            return Err(KernelError::AlreadySubmitted(run));
        }
        let accepted = match self.level {
            KernelLevel::Raw => self.state == KernelState::Starting && self.queue.is_empty(),
            KernelLevel::Full | KernelLevel::Prompt => {
                matches!(
                    self.state,
                    KernelState::Starting | KernelState::Idle | KernelState::Busy(_)
                )
            }
        };
        if !accepted {
            return Err(KernelError::WrongState(self.state));
        }
        self.queue.push_back(run);
        Ok(())
    }

    /// Removes a run from the queue before it is handed to the kernel.
    pub fn cancel(&mut self, run: RunId) -> Result<(), KernelError> {
        let index = self.queue.iter().position(|&r| r == run).ok_or(KernelError::NotQueued(run))?;
        self.queue.remove(index);
        Ok(())
    }

    /// Hands the next queued run to the kernel when it can take one: an idle Full- or
    /// Prompt-level kernel, or a starting Raw-level kernel. The kernel is then `Busy` with it.
    pub fn dispatch(&mut self) -> Option<RunId> {
        let ready = match self.level {
            KernelLevel::Raw => self.state == KernelState::Starting,
            KernelLevel::Full | KernelLevel::Prompt => self.state == KernelState::Idle,
        };
        if !ready {
            return None;
        }
        let run = self.queue.pop_front()?;
        self.state = KernelState::Busy(run);
        self.current_started = false;
        Some(run)
    }

    /// The executing run reported its start; returns its execution number. Execution numbers
    /// count the runs that started in this kernel session, from 1 (spec §3.6).
    pub fn run_started(&mut self, run: RunId) -> Result<u64, KernelError> {
        if self.state.run() != Some(run) {
            return Err(KernelError::NotExecuting(run));
        }
        if self.current_started {
            return Err(KernelError::AlreadyStarted(run));
        }
        self.current_started = true;
        self.ready = true;
        self.runs_started += 1;
        Ok(self.runs_started)
    }

    /// The executing run ended; a Full- or Prompt-level kernel is idle again. A Raw-level run
    /// is permanent: it ends only with the kernel (spec §6.6).
    pub fn run_finished(&mut self, run: RunId) -> Result<(), KernelError> {
        if self.level == KernelLevel::Raw {
            return Err(KernelError::WrongLevel(KernelLevel::Raw));
        }
        self.state = match self.state {
            KernelState::Busy(r) if r == run => KernelState::Idle,
            KernelState::Ending(Some(r)) if r == run => KernelState::Ending(None),
            _ => return Err(KernelError::NotExecuting(run)),
        };
        self.current_started = false;
        Ok(())
    }

    /// Records the working directory the kernel reported (spec §10.4). It must be a path of
    /// the kernel's execution environment (spec §13.4).
    pub fn set_cwd(&mut self, cwd: EnvPath) -> Result<(), KernelError> {
        check_native(&cwd, &self.launch.env)?;
        self.cwd = Some(cwd);
        Ok(())
    }

    /// Records the terminal size now in effect (spec §7.6).
    pub fn resize(&mut self, size: TerminalSize) {
        self.size = size;
    }

    /// Applies a lifecycle event and says what is left to do ([`Applied`]): on a final state the
    /// run in progress and the queued runs ([`Applied::Ended`]); on a fallback to Raw level
    /// (`Hello(Raw)`, valid only with a [fallback run](KernelSession::with_fallback_run)) the
    /// queued runs, withdrawn while the session goes on `Busy` with its fallback run
    /// ([`Applied::FellBack`]). On error the session is unchanged.
    pub fn apply(&mut self, event: KernelEvent) -> Result<Applied, KernelError> {
        use KernelState as S;
        let next = match (self.state, event) {
            (S::Starting, KernelEvent::Hello(level)) => {
                let allowed = self.level != KernelLevel::Raw
                    && level.rank() <= self.level.rank()
                    && (level != KernelLevel::Raw || self.fallback_run.is_some());
                if !allowed {
                    return Err(KernelError::WrongLevel(level));
                }
                self.level = level;
                if let (KernelLevel::Raw, Some(run)) = (level, self.fallback_run) {
                    // Integration did not come up (spec §4.2): the kernel is its fallback run,
                    // which the session host started itself (no dispatch); like a Raw launch it is
                    // ready once that run reports its start. Queued commands cannot run in it.
                    let withdrawn = self.queue.drain(..).collect();
                    self.state = S::Busy(run);
                    self.current_started = false;
                    return Ok(Applied::FellBack { withdrawn });
                }
                self.state = S::Idle;
                self.ready = true;
                return Ok(Applied::Continued);
            }
            (S::Starting | S::Idle, KernelEvent::EndRequested) => {
                self.state = S::Ending(None);
                return Ok(Applied::Continued);
            }
            (S::Busy(run), KernelEvent::EndRequested) => {
                self.state = S::Ending(Some(run));
                return Ok(Applied::Continued);
            }
            // The kernel never got going: a Full or Prompt kernel before `Hello`, a Raw kernel
            // before its one run started, also when an end was requested meanwhile.
            (state, KernelEvent::SpawnFailed(reason)) if state.is_live() && !self.ready => {
                S::Failed(reason)
            }
            (state, KernelEvent::Exited(exit)) if state.is_live() => S::Ended(exit),
            (state, KernelEvent::Lost(reason)) if state.is_live() => S::Lost(reason),
            (state, _) => return Err(KernelError::WrongState(state)),
        };
        let termination = Termination {
            run_in_progress: self.state.run(),
            never_started: self.queue.drain(..).collect(),
        };
        self.state = next;
        self.current_started = false;
        Ok(Applied::Ended(termination))
    }
}

#[cfg(test)]
#[path = "kernel_tests.rs"]
mod tests;
