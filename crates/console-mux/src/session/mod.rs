//! Terminal sessions (spec §6.1–§6.4, §6.6, §4.5). Implemented by work package M1-17.
//!
//! One live terminal session inside the daemon: a program started from a launch
//! specification with shell integration injected, its pseudoterminal, the session engine
//! that turns its output into a block document, input from any number of clients in one
//! order, resizing, termination, and the exit. A library with its own threads and a small
//! thread-safe handle; it does no IPC.
//!
//! ```text
//!  clients ── SessionHandle ──┬─ input ──▶ InputQueue ──▶ writer thread ──▶ PTY ──▶ program
//!  (any thread, never blocks) │               ▲ replies (first)                       │
//!                             └─ requests ─▶ worker thread ◀── output ── reader thread┘
//!                                            (engine, sink)  ◀── exit ─── waiter thread
//! ```
//!
//! * [`spawn_session`] creates a session in a [`SessionRuntime`] and returns its
//!   [`SessionHandle`]. Everything the session has to say goes to its [`SessionSink`], in
//!   order, from the worker thread.
//! * The runtime's seams are [`PtyHost`] (the pseudoterminal), [`LoginEnvSource`] (the login
//!   environment), and [`VerifierFactory`] (the verified channel of ADR-008). The daemon
//!   passes [`NativePty`], a `console_platform::procenv::LoginEnv`, and [`ShellAuth`], the
//!   adapter from `console_shell::SessionAuth` to the engine's marker verifier.
//!
//! # Threads
//!
//! The runtime has **no thread of its own**: its scheduler is a queue that workers wait in.
//! A session has four while its program runs, and one afterwards:
//!
//! | Thread | Why it exists | Blocked in, when idle | Ends |
//! |---|---|---|---|
//! | `session-worker` | The engine is not `Send` (ADR-011): one thread creates it, feeds it, and runs every `with_engine` call and every sink call. It also starts the program (`Creating`). | a condition variable, without a timeout unless the engine, the sink, a debounced resize, or a termination has a deadline | when the session is removed, or the runtime shuts down. It outlives the program so that history stays readable. |
//! | `session-reader` | Reading a PTY blocks (spec §5.3 "PTY reader"). | `read` on the PTY; while the output budget is used up, a condition variable | at the end of the output (`Ok(0)`), or when reading fails |
//! | `session-writer` | Writing to a PTY blocks when the program does not read; the worker must never wait for that, or a program that writes while it does not read would stop the session for good. | a condition variable | when the session ends, or the terminal refuses a write |
//! | `session-waiter` | On Windows the output does not end when the child exits (ADR-015), so the exit must be waited for where it is reported: the process. | the operating system's wait for the child | when the child has ended |
//!
//! The worker joins the other three before the session becomes `Exited` or `Lost`.
//! [`SessionRuntime::shutdown`] joins every worker. No thread polls (M-07):
//! [`SessionStats`] counts how often each came out of its wait, and an idle session's
//! counters stand still.
//!
//! One case leaves threads behind, and counts them
//! ([`RuntimeStats::abandoned_threads`]): after a *forced* end, a process outside the
//! session's containment (possible on POSIX: a process that left the process group) may
//! keep the terminal open. After [`SessionLimits::drain_grace`] of silence the session ends
//! without the end of its output; its reader keeps emptying the terminal until that process
//! lets go, so that the process never blocks on a terminal nobody reads.
//!
//! # Lifecycle (spec §6.2, §4.5)
//!
//! `console_domain::SessionState` is the state machine; this module only feeds it events.
//!
//! * `Creating` → `Running`: the program was started. → `Failed`: it was not, with a typed
//!   [`FailureReason`].
//! * `Running` → `Exited(status)`: the child has ended **and** its output has been read and
//!   parsed to the end. The status is the one the pseudoterminal reported at the exit.
//! * [`SessionHandle::terminate`] → `Terminating` → `Exited`: graceful end, then after
//!   [`SessionLimits::terminate_grace`] the forced one; or the forced one at once.
//! * `Running`/`Terminating` → `Lost`: reading the pseudoterminal failed while the program
//!   ran. What is left of the session's processes is ended: a session without a terminal
//!   cannot be served, and nothing is left running unseen.
//! * Dropping every handle changes nothing. History stays readable through
//!   [`SessionHandle::with_engine`] until [`SessionHandle::remove`].
//!
//! # Ordered input and size (spec §6.3)
//!
//! One bounded queue per session and one monotonic [`InputSeq`]; the bytes of one
//! [`SessionHandle::input`] call are written contiguously, in sequence order. Terminal
//! replies are written before any queued input and never inside a chunk. Only the size
//! authority resizes: the client that most recently typed while it had the focus; resizes
//! are debounced with the last value winning, clamped, and applied to the PTY before the
//! engine.
//!
//! # Starting, and the verified channel (spec §5.4, §6.6, ADR-008 Amendment B)
//!
//! The program is started with the launch line and variables of
//! `console_shell::plan_injection`, unchanged; this module never builds or alters a shell
//! command line. If the operating system refuses that launch ("access is denied", which is
//! how security software refuses), the program is started exactly once more as the launch
//! specification says, with nothing added, and [`SessionInfo::launch`] says so. A session
//! inherits no `CONSOLE_…` variable from anywhere.
//!
//! An integrated session has a verified channel, and [`SessionInfo::verification`] says
//! where it stands: `Pending` until the shell announces itself, then `Verified`.
//!
//! * **Verification lost** (`Lost(reason)`): a second announcement under the start-up token
//!   or one that cannot be accepted (the engine then withdraws the label from the whole
//!   document), or no announcement within [`SessionLimits::hello_timeout`] (`Revoked`:
//!   nothing was ever verified). Losing verification never ends a session.
//! * **Verification ended** (`Ended`): the shell was verified and has exited. The channel
//!   ends when the shell's output ends, or [`SessionLimits::exit_settle`] after its exit if
//!   something keeps the terminal open. What the shell reported stays as it was labelled.
//!   The engine is not told, because nothing more can be verified; if a payload does arrive
//!   afterwards, the verifier answers `Poisoned(Revoked)`, the engine ends the shell's
//!   contexts and keeps every label, and the session still says `Ended`.
//!
//! # Bounds (spec §6.4)
//!
//! | What | Bound |
//! |---|---|
//! | Input waiting for the PTY | [`SessionLimits::input_queue_bytes`]; more is refused with a typed error |
//! | Output read and not yet parsed | [`SessionLimits::output_budget_bytes`] + [`READ_CHUNK`]; the reader then stops, the program blocks on its write, and reading resumes at half the budget. No byte is dropped. |
//! | Replies waiting for the PTY | [`SessionLimits::reply_queue_bytes`] + what one parse turn produces; above the limit the session stops parsing until the program has read its input |
//! | `with_engine` calls waiting | [`SessionLimits::max_engine_calls`]; more is refused |
//! | Work of one parse turn | one engine `feed` of at most [`SessionLimits::parse_quantum_bytes`] work units (plus the overshoot `console_blocks::engine` documents), then one sink call |
//! | Delay of a session's parsing by other sessions | at most `⌈(n + 1) / parse_permits⌉` parse turns of other sessions, `n` being the sessions that asked for a turn before it; with one flooding session and one permit: one turn |
//! | Resize latency | [`SessionLimits::resize_debounce`] after the first request of a burst |
//!
//! The document itself (blocks and their histories) grows with the session; holding the
//! session's memory budget is done by whoever drives [`EngineAccess::memory`] and
//! [`EngineAccess::evict`] (spec §5.6).
//!
//! # Logging (spec §13)
//!
//! State changes and errors, with ids, process ids, sizes, and byte counts. Never a byte of
//! output or input, a command line, a title, a working directory, an environment value, or
//! a marker payload, at any level; `Debug` of [`SessionInfo`], [`SessionCwd`], and
//! [`SessionConfig`] leaves those out.

mod engine;
mod handle;
mod input;
mod launch;
mod pty;
mod runtime;
mod sched;
mod types;
mod verify;
mod worker;

pub use console_blocks::engine::VerificationLoss;
pub use console_shell::{IntegrationLevel, ShellKind};

pub use engine::EngineAccess;
pub use handle::SessionHandle;
pub use launch::LoginEnvSource;
pub use pty::{NativePty, PtyControl, PtyHost, SpawnedPty, refused_by_os};
pub use runtime::{RuntimeOptions, RuntimeStats, SessionRuntime, spawn_session};
pub use types::{
    ClientId, FailureReason, InputSeq, LaunchPath, PlainReason, SessionConfig, SessionCwd,
    SessionError, SessionInfo, SessionLimits, SessionSink, SessionStats,
};
pub use verify::{
    IntegratedLaunch, SessionVerification, SessionVerifier, ShellAuth, ShellVerifier,
    VerifierFactory,
};
pub use worker::{EngineCall, READ_CHUNK};
