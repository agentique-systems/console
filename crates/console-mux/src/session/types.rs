//! The vocabulary of a session's public interface (spec §6.2, §6.3, §6.4).

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use console_blocks::EngineConfig;
use console_blocks::engine::EngineEvent;
use console_domain::{DocumentId, LaunchSpec, SessionState, TerminalSessionId, Timestamp, Trust};
use console_shell::IntegrationLevel;
use console_terminal::{MAX_COLS, MAX_ROWS, MIN_COLS, MIN_ROWS, Modes};

use super::engine::EngineAccess;
use super::verify::SessionVerification;

/// One attachment that may send input to a session (spec §6.3 "All authorized attachments MAY
/// send input"). The daemon chooses the numbers; a session only compares them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientId(pub u64);

/// The position of one accepted input in a session's single input order (spec §6.3 "the
/// daemon assigns one monotonic sequence number"). The first input of a session is 1; every
/// accepted input gets the next number, and bytes reach the PTY in exactly this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InputSeq(pub u64);

/// The bounds of one session (spec §6.3, §6.4, §4.5). All of them are *(tunable)*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLimits {
    /// Bytes of accepted input that may wait for the PTY, the chunk being written included
    /// (spec §6.4 "bounded input queue"). An input that does not fit is refused, never
    /// truncated. Default 1 MiB.
    pub input_queue_bytes: usize,
    /// The parse quantum (spec §6.4 "round-robin per parse quantum"): what a session parses
    /// in one turn before it lets other sessions parse. It is counted in the engine's **units
    /// of work**, not in bytes: one per plain byte, and more for a sequence that scrolls,
    /// erases, or hands the grid over (`console_blocks::engine` "Bounds"), so that a turn
    /// costs about the same whatever the output is made of. A turn takes at most this many
    /// bytes and spends at most this much work plus the one sequence the engine may overshoot
    /// by. Default 64 KiB.
    pub parse_quantum_bytes: usize,
    /// Unparsed output above which the PTY reader stops reading, so that the program blocks
    /// on its next write (spec §6.4). Reading resumes at half of it. Default 1 MiB.
    pub output_budget_bytes: usize,
    /// Terminal replies (answers to queries such as `CSI 6n`) that may wait for the PTY.
    /// Above it the session stops parsing until the program has read its input: a reply is
    /// never dropped. Default 64 KiB.
    pub reply_queue_bytes: usize,
    /// How long a resize waits for a later one that replaces it (spec §6.3: 50 ms).
    pub resize_debounce: Duration,
    /// Smallest size a resize can ask for, as `(cols, rows)` (spec §6.3 "clamped to the
    /// minimum pane size"). Smaller requests are raised to it. Default: the VT screen's
    /// minimum.
    pub min_size: (u16, u16),
    /// How long a graceful end may take before the forced one follows (spec §4.5: 5 s).
    pub terminate_grace: Duration,
    /// How long the output of a session whose processes were ended by force may stay silent
    /// without ending before the session is closed without it. Reachable only when a foreign
    /// process still holds the terminal. Default 5 s.
    pub drain_grace: Duration,
    /// Most `with_engine` calls that may wait for the worker. Default 1024.
    pub max_engine_calls: usize,
    /// How long a shell that was started with integration may take to announce itself.
    /// After that its start-up token is revoked and the session runs without verified
    /// integration (`console_shell` "What the caller must do", item 3). Default 60 s: shells
    /// take one to three seconds, and a busy machine can stall every process for a minute.
    pub hello_timeout: Duration,
    /// How long after the child's exit its output still counts as the shell's.
    ///
    /// The exit is seen on one thread while the shell's last bytes (its final markers among
    /// them) may still be on their way through the pseudoterminal to another; ending the
    /// verified channel at the instant of the exit would turn that race into a last command
    /// without a block. So the channel ends when the output ends, or this long after the
    /// exit when something keeps the terminal open, whichever comes first. Nothing can use
    /// the time: the channel's secret never left the shell, and the start-up token was
    /// spent by the shell's hello. Default 250 ms.
    pub exit_settle: Duration,
}

impl Default for SessionLimits {
    fn default() -> Self {
        SessionLimits {
            input_queue_bytes: 1024 * 1024,
            parse_quantum_bytes: 64 * 1024,
            output_budget_bytes: 1024 * 1024,
            reply_queue_bytes: 64 * 1024,
            resize_debounce: Duration::from_millis(50),
            min_size: (MIN_COLS, MIN_ROWS),
            terminate_grace: Duration::from_secs(5),
            drain_grace: Duration::from_secs(5),
            max_engine_calls: 1024,
            hello_timeout: Duration::from_secs(60),
            exit_settle: Duration::from_millis(250),
        }
    }
}

impl SessionLimits {
    /// `size` within what a resize may ask for: at least [`min_size`](Self::min_size) and the
    /// VT screen's minimum, at most the VT screen's maximum (which every PTY accepts).
    pub fn clamp_size(&self, (cols, rows): (u16, u16)) -> (u16, u16) {
        let min_cols = self.min_size.0.clamp(MIN_COLS, MAX_COLS);
        let min_rows = self.min_size.1.clamp(MIN_ROWS, MAX_ROWS);
        (cols.clamp(min_cols, MAX_COLS), rows.clamp(min_rows, MAX_ROWS))
    }
}

impl fmt::Debug for SessionConfig {
    /// Without the arguments, the working directory, and the environment overrides of the
    /// launch specification: they can hold secrets and paths (spec §13).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionConfig")
            .field("id", &self.id)
            .field("document", &self.document)
            .field("program", &self.launch.program)
            .field("args", &self.launch.args.len())
            .field("env_overrides", &self.launch.env_overrides.len())
            .field("size", &self.size)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// What a session is created from (spec §6.6 "Spawn uses an explicit Launch Spec").
#[derive(Clone)]
pub struct SessionConfig {
    /// The session's resource id. A restart is a new session with a new id (spec §6.2).
    pub id: TerminalSessionId,
    /// The id of the session's block document.
    pub document: DocumentId,
    /// What to start. The program must be an absolute path (on Windows a bare `bash` could
    /// resolve to the WSL launcher); only [`console_domain::ExecEnv::Host`] is started here.
    /// Without a working directory the session starts in the user's home directory.
    pub launch: LaunchSpec,
    /// Initial terminal size as `(cols, rows)`; clamped like a resize.
    pub size: (u16, u16),
    /// The per-user, versioned directory below which the injection plan's files are written
    /// (ADR-008 decision 5). Nothing is ever written outside it.
    pub integration_dir: PathBuf,
    /// The session's bounds.
    pub limits: SessionLimits,
    /// Engine settings. `cols`, `rows`, and `max_bytes_per_step` are replaced by
    /// [`size`](Self::size) and [`SessionLimits::parse_quantum_bytes`].
    pub engine: EngineConfig,
}

/// Why a session is `Failed` (spec §6.2). No variant carries text from the launch
/// specification or the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FailureReason {
    /// The launch specification names an execution environment this runtime does not start
    /// (WSL2 sessions have their own host, spec §6.8).
    UnsupportedEnvironment,
    /// The program is not an absolute path.
    ProgramNotAbsolute,
    /// The program does not exist or is not a file.
    ProgramNotFound,
    /// The working directory does not exist.
    CwdNotFound,
    /// The program is a batch script; those are started through `cmd.exe`.
    BatchScript,
    /// An argument cannot be passed to the operating system.
    InvalidArgument,
    /// An environment override of the launch specification cannot be represented.
    InvalidEnvironment,
    /// The platform's pseudoterminal is not available (on Windows: the pinned ConPTY pair is
    /// not installed).
    PtyUnavailable,
    /// The operating system refused to create the process ("access is denied"), which is how
    /// security software refuses a launch (ADR-008 Amendment B). When the refused launch was
    /// an integrated one, the single plain attempt was refused too; see
    /// [`SessionInfo::launch`].
    RefusedBySecuritySoftware,
    /// Creating the pseudoterminal or the process failed in another way.
    SpawnFailed,
    /// The session's engine could not be created.
    EngineUnavailable,
}

impl fmt::Display for FailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FailureReason::UnsupportedEnvironment => "the execution environment is not supported",
            FailureReason::ProgramNotAbsolute => "the program is not an absolute path",
            FailureReason::ProgramNotFound => "the program was not found",
            FailureReason::CwdNotFound => "the working directory was not found",
            FailureReason::BatchScript => "the program is a batch script",
            FailureReason::InvalidArgument => "an argument cannot be passed to the program",
            FailureReason::InvalidEnvironment => "an environment override is invalid",
            FailureReason::PtyUnavailable => "no pseudoterminal is available",
            FailureReason::RefusedBySecuritySoftware => {
                "the operating system refused to start the program (access is denied)"
            }
            FailureReason::SpawnFailed => "the program could not be started",
            FailureReason::EngineUnavailable => "the terminal engine could not be created",
        })
    }
}

/// How a session's program was started (spec §5.4 "Injection", ADR-008 Amendment B).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaunchPath {
    /// With shell integration, exactly as `console_shell::plan_injection` planned it.
    Integrated(IntegrationLevel),
    /// Exactly as the launch specification says, with nothing added.
    Plain(PlainReason),
}

/// Why a session was started without shell integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlainReason {
    /// There is no integration for this program or these arguments.
    NotAvailable,
    /// The integration could not be prepared: no random source for the session's secret, or
    /// the integration files could not be written below the integration directory.
    NotPrepared,
    /// The integrated launch was refused by the operating system ("access is denied"), and
    /// the program was then started once more without integration (ADR-008 Amendment B). The
    /// surface must say so.
    RefusedBySecuritySoftware,
}

/// A working directory as a shell reported it, in that shell's own path syntax (`C:\src` for
/// PowerShell, `/c/src` for Git Bash), with the trust of the marker that carried it. Turning
/// it into an `EnvPath` is the job of whoever knows the shell's environment (spec §6.6).
#[derive(Clone, PartialEq, Eq)]
pub struct SessionCwd {
    /// The reported path.
    pub path: String,
    /// Whether the report was verified (spec §5.4 rule 2).
    pub trust: Trust,
}

impl fmt::Debug for SessionCwd {
    /// Never the path (spec §13: no working directory in logs).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionCwd")
            .field("path_len", &self.path.len())
            .field("trust", &self.trust)
            .finish()
    }
}

/// What a session is, right now (spec §6.2, §6.3). A snapshot: [`SessionSink::on_state`]
/// gets one after every change, in order.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// The session.
    pub id: TerminalSessionId,
    /// Its block document.
    pub document: DocumentId,
    /// Lifecycle state (spec §6.2).
    pub state: SessionState,
    /// Why the session is `Failed`.
    pub failure: Option<FailureReason>,
    /// How the program was started; `None` until it was tried. In a `Failed` session this is
    /// the last attempt.
    pub launch: Option<LaunchPath>,
    /// Process id of the started program while the session holds its pseudoterminal.
    pub pid: Option<u32>,
    /// Terminal size as `(cols, rows)`.
    pub size: (u16, u16),
    /// The title the program set (spec §8.1). Untrusted text.
    pub title: Option<String>,
    /// The working directory the shell reported last. It is kept when the session ends.
    pub cwd: Option<SessionCwd>,
    /// The terminal modes input encoding needs (spec §5.7).
    pub modes: Modes,
    /// Where the session's verified channel stands (ADR-008 Amendment B), so that a client
    /// that connects later can show it: "verification ended"
    /// ([`SessionVerification::Ended`]: the shell exited, every label stays) is not
    /// "verification lost" ([`SessionVerification::Lost`], with the reason; for the two
    /// hello reasons the label is withdrawn from the whole session).
    pub verification: SessionVerification,
    /// The session ended without the end of its output: the pseudoterminal failed, or a
    /// foreign process kept the terminal open after a forced end.
    pub output_incomplete: bool,
}

impl fmt::Debug for SessionInfo {
    /// Without the title and the working directory (spec §13: neither may reach a log).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionInfo")
            .field("id", &self.id)
            .field("document", &self.document)
            .field("state", &self.state)
            .field("failure", &self.failure)
            .field("launch", &self.launch)
            .field("pid", &self.pid)
            .field("size", &self.size)
            .field("title_len", &self.title.as_ref().map(String::len))
            .field("cwd", &self.cwd)
            .field("modes", &self.modes)
            .field("verification", &self.verification)
            .field("output_incomplete", &self.output_incomplete)
            .finish()
    }
}

/// Counters of one session, for diagnostics and tests (spec §6.4, M-07). Byte counts only,
/// never content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionStats {
    /// Output bytes read from the PTY.
    pub bytes_read: u64,
    /// Output bytes the engine has consumed.
    pub bytes_parsed: u64,
    /// Output bytes read and not yet consumed. At most
    /// [`SessionLimits::output_budget_bytes`] plus one read buffer
    /// ([`READ_CHUNK`](super::READ_CHUNK)).
    pub unparsed_bytes: usize,
    /// The largest value [`unparsed_bytes`](Self::unparsed_bytes) has had.
    pub unparsed_peak: usize,
    /// How often the reader stopped reading because the budget was used up.
    pub reader_pauses: u64,
    /// The reader is stopped right now.
    pub reader_paused: bool,
    /// Parse turns taken (one `feed` call each).
    pub parse_turns: u64,
    /// The engine's units of work over all turns (`SessionEngine::last_feed_work`).
    pub work_units: u64,
    /// The most units of work one turn has cost: at most
    /// [`SessionLimits::parse_quantum_bytes`] plus the engine's documented overshoot.
    pub max_turn_work: u64,
    /// Accepted inputs.
    pub inputs_accepted: u64,
    /// Inputs written to the PTY completely.
    pub inputs_written: u64,
    /// Input bytes accepted and not yet written.
    pub input_queued_bytes: usize,
    /// Reply bytes waiting for the PTY.
    pub reply_queued_bytes: usize,
    /// Reply bytes written to the PTY (answers to queries such as `CSI 6n`).
    pub reply_bytes_written: u64,
    /// How often the worker thread came out of its wait.
    pub worker_wakeups: u64,
    /// How often a read from the PTY returned.
    pub reader_wakeups: u64,
    /// How often the writer thread came out of its wait.
    pub writer_wakeups: u64,
}

/// A request to a session, or the creation of one, was refused.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    /// The runtime has been shut down.
    #[error("the session runtime is shut down")]
    RuntimeClosed,
    /// A session with this id exists already (ids are never reused, spec §6.2).
    #[error("a session with this id exists already")]
    DuplicateSession,
    /// A limit of the configuration is zero.
    #[error("invalid session configuration: {0}")]
    InvalidConfig(&'static str),
    /// A session thread could not be started.
    #[error("cannot start a session thread: {0}")]
    Thread(#[source] std::io::Error),
    /// The session is not in a state that allows the request (spec §6.2).
    #[error("the session is {state:?}")]
    NotRunning {
        /// The state it is in.
        state: SessionState,
    },
    /// The input queue has no room for this input (spec §6.4). Nothing was queued and
    /// nothing was dropped: send it again later.
    #[error("the input queue is full ({queued} of {capacity} bytes used)")]
    InputQueueFull {
        /// Bytes waiting now.
        queued: usize,
        /// [`SessionLimits::input_queue_bytes`].
        capacity: usize,
    },
    /// The input is larger than the whole input queue and can never be accepted in one piece.
    #[error("an input of {len} bytes exceeds the input queue of {capacity} bytes")]
    InputTooLarge {
        /// Length of the refused input.
        len: usize,
        /// [`SessionLimits::input_queue_bytes`].
        capacity: usize,
    },
    /// Another client has the size authority (spec §6.3): this client does not resize the PTY.
    #[error("another client has the size authority")]
    NotSizeAuthority,
    /// Too many `with_engine` calls are waiting ([`SessionLimits::max_engine_calls`]).
    #[error("too many engine calls are waiting")]
    Busy,
    /// The session still has a process: terminate it first (spec §4.5 "Remove surface").
    #[error("the session is still running")]
    StillRunning,
    /// The session was removed, or its runtime shut down.
    #[error("the session was removed")]
    Removed,
}

/// Everything a session tells the outside, in order, from its worker thread.
///
/// The document publisher (WP M1-18) is driven from here. No method may block: the worker
/// holds its parse turn while [`on_engine`](Self::on_engine) runs, and input replies wait
/// behind it.
pub trait SessionSink: Send + 'static {
    /// The engine produced `events` (one `feed`, `resize`, `tick`, or the end of the
    /// session), in order. `engine` is the engine in the state after them.
    fn on_engine(&mut self, engine: &mut dyn EngineAccess, events: &[EngineEvent], now: Timestamp);

    /// The session's state, size, title, working directory, modes, or exit changed.
    fn on_state(&mut self, info: &SessionInfo);

    /// When [`on_deadline`](Self::on_deadline) should run next, if ever (a publisher's
    /// debounce, for example). Read after every call into the sink and after every
    /// `with_engine` call; the worker sleeps until then (M-07: no polling).
    fn next_deadline(&self) -> Option<Timestamp> {
        None
    }

    /// The time [`next_deadline`](Self::next_deadline) named has come.
    fn on_deadline(&mut self, engine: &mut dyn EngineAccess, now: Timestamp) {
        let _ = (engine, now);
    }
}
