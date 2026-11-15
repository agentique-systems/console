//! What all sessions of a daemon share: the fairness scheduler, the seams to the operating
//! system, the registry of sessions, and thread accounting (spec §6.4, §4.5).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use console_domain::{SessionState, TerminalSessionId};
use console_terminal::Modes;

use super::handle::SessionHandle;
use super::launch::LoginEnvSource;
use super::pty::PtyHost;
use super::sched::Scheduler;
use super::types::{SessionConfig, SessionError, SessionInfo, SessionSink, StartOptions};
use super::verify::{SessionVerification, VerifierFactory};
use super::worker::{self, Shared};

/// What a [`SessionRuntime`] is made of.
#[derive(Clone)]
pub struct RuntimeOptions {
    /// Starts pseudoterminals: [`NativePty`](super::NativePty) in the daemon.
    pub pty: Arc<dyn PtyHost>,
    /// The user's login environment (spec §6.6): one
    /// `console_platform::procenv::LoginEnv` in the daemon.
    pub login_env: Arc<dyn LoginEnvSource>,
    /// Makes the verifier of every integrated session (ADR-008).
    pub verifier: Arc<dyn VerifierFactory>,
    /// How many sessions may parse at the same time (spec §6.4); at least one. The default
    /// is the number of processors, at most four.
    pub parse_permits: usize,
    /// `TERM_PROGRAM_VERSION` of every session (spec §6.6). The default is this crate's
    /// version, which is the workspace's.
    pub console_version: String,
}

impl RuntimeOptions {
    /// Options with the default scheduling and version.
    pub fn new(
        pty: Arc<dyn PtyHost>,
        login_env: Arc<dyn LoginEnvSource>,
        verifier: Arc<dyn VerifierFactory>,
    ) -> RuntimeOptions {
        let processors = std::thread::available_parallelism().map_or(1, usize::from);
        RuntimeOptions {
            pty,
            login_env,
            verifier,
            parse_permits: processors.min(4),
            console_version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }
}

impl std::fmt::Debug for RuntimeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeOptions")
            .field("parse_permits", &self.parse_permits)
            .field("console_version", &self.console_version)
            .finish_non_exhaustive()
    }
}

/// Counters of a [`SessionRuntime`] (spec §6.4, M-07).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeStats {
    /// Sessions that have a worker thread: every session that was not removed.
    pub sessions: usize,
    /// Session threads alive right now (workers, readers, writers, waiters).
    pub threads: usize,
    /// Reader or writer threads that were left on a terminal which something else still
    /// holds (see [`SessionLimits::drain_grace`](super::SessionLimits::drain_grace)): after a
    /// forced end, or after a shell exited and left processes behind. They end when the
    /// terminal closes, are included in `threads` until then, and are never joined, also not
    /// by [`SessionRuntime::shutdown`]: the processes that hold the terminal are not the
    /// runtime's to end.
    pub abandoned_threads: usize,
    /// Sessions waiting for a parse turn right now.
    pub waiting_for_turn: usize,
    /// Parse turns granted so far.
    pub turns: u64,
}

/// The state behind a [`SessionRuntime`], shared with every session thread.
pub(crate) struct RuntimeInner {
    pub pty: Arc<dyn PtyHost>,
    pub login_env: Arc<dyn LoginEnvSource>,
    pub verifier: Arc<dyn VerifierFactory>,
    pub console_version: String,
    pub scheduler: Scheduler,
    registry: Mutex<Registry>,
    /// Signalled when a worker has left the registry.
    left: Condvar,
    threads: AtomicUsize,
    abandoned: AtomicUsize,
}

#[derive(Default)]
struct Registry {
    sessions: HashMap<TerminalSessionId, Entry>,
    /// Workers that have left and wait to be joined.
    finished: Vec<JoinHandle<()>>,
    closed: bool,
}

struct Entry {
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
}

/// Counts one session thread for as long as it lives.
pub(crate) struct ThreadGuard(Arc<RuntimeInner>);

impl ThreadGuard {
    /// Counts a thread that is about to be started; the guard moves into the thread.
    pub(crate) fn new(runtime: &Arc<RuntimeInner>) -> ThreadGuard {
        runtime.threads.fetch_add(1, Ordering::SeqCst);
        ThreadGuard(Arc::clone(runtime))
    }
}

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        self.0.threads.fetch_sub(1, Ordering::SeqCst);
    }
}

impl RuntimeInner {
    fn registry(&self) -> MutexGuard<'_, Registry> {
        // The registry is only ever changed by whole inserts and removes.
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A worker is about to return: its session leaves the registry and its thread handle
    /// waits to be joined.
    pub(crate) fn worker_done(&self, id: TerminalSessionId) {
        let mut registry = self.registry();
        if let Some(entry) = registry.sessions.remove(&id) {
            registry.finished.push(entry.thread);
        }
        drop(registry);
        self.left.notify_all();
    }

    /// A reader or writer was left blocked on a terminal that a foreign process holds.
    pub(crate) fn thread_abandoned(&self) {
        self.abandoned.fetch_add(1, Ordering::SeqCst);
    }

    /// Joins the workers that have left. Each is past its last use of the registry, so this
    /// returns as soon as the threads have unwound.
    fn reap(&self) {
        let finished = std::mem::take(&mut self.registry().finished);
        for thread in finished {
            let _ = thread.join();
        }
    }
}

/// Shared by all sessions of a daemon: the fairness scheduler (spec §6.4), the seams to the
/// operating system, and the account of every session and thread.
///
/// Sessions outlive their handles (spec §4.5): the runtime is what keeps them. Shutting the
/// runtime down, explicitly or by dropping it, is the one way sessions end without having
/// been asked one by one: each is ended by force, and every thread is joined.
pub struct SessionRuntime {
    inner: Arc<RuntimeInner>,
}

impl std::fmt::Debug for SessionRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRuntime").field("stats", &self.stats()).finish()
    }
}

impl SessionRuntime {
    /// A runtime without sessions. It starts no thread of its own: the scheduler is a queue
    /// that the sessions' workers wait in.
    pub fn new(options: RuntimeOptions) -> SessionRuntime {
        SessionRuntime {
            inner: Arc::new(RuntimeInner {
                pty: options.pty,
                login_env: options.login_env,
                verifier: options.verifier,
                console_version: options.console_version,
                scheduler: Scheduler::new(options.parse_permits),
                registry: Mutex::new(Registry::default()),
                left: Condvar::new(),
                threads: AtomicUsize::new(0),
                abandoned: AtomicUsize::new(0),
            }),
        }
    }

    /// The session with this id, unless it was removed.
    pub fn session(&self, id: TerminalSessionId) -> Option<SessionHandle> {
        let registry = self.inner.registry();
        registry.sessions.get(&id).map(|entry| SessionHandle::new(Arc::clone(&entry.shared)))
    }

    /// Every session that was not removed, in no particular order.
    pub fn sessions(&self) -> Vec<SessionHandle> {
        let registry = self.inner.registry();
        registry
            .sessions
            .values()
            .map(|entry| SessionHandle::new(Arc::clone(&entry.shared)))
            .collect()
    }

    /// Counters, for diagnostics and tests.
    pub fn stats(&self) -> RuntimeStats {
        RuntimeStats {
            sessions: self.inner.registry().sessions.len(),
            threads: self.inner.threads.load(Ordering::SeqCst),
            abandoned_threads: self.inner.abandoned.load(Ordering::SeqCst),
            waiting_for_turn: self.inner.scheduler.waiting(),
            turns: self.inner.scheduler.granted(),
        }
    }

    /// Ends every session by force, joins every session thread, and refuses new sessions
    /// (spec §6.1: the daemon owns the processes, so they end with it). Blocks until that is
    /// done; calling it again does nothing. Output that was not parsed yet is given up.
    ///
    /// A sink that blocks keeps this from returning: sinks must not block.
    pub fn shutdown(&self) {
        let sessions: Vec<Arc<Shared>> = {
            let mut registry = self.inner.registry();
            registry.closed = true;
            registry.sessions.values().map(|entry| Arc::clone(&entry.shared)).collect()
        };
        for shared in sessions {
            shared.inbox().shutdown = true;
            shared.wake.notify_all();
        }
        let mut registry = self.inner.registry();
        while !registry.sessions.is_empty() {
            registry = self.inner.left.wait(registry).unwrap_or_else(PoisonError::into_inner);
        }
        drop(registry);
        self.inner.reap();
    }
}

impl Drop for SessionRuntime {
    /// The safety net: a runtime that goes away leaves no process and no thread behind.
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Creates a session and starts its worker thread; returns at once with the session in
/// `Creating` (spec §6.2). The program is started on the worker: the session then becomes
/// `Running`, or `Failed` with [`SessionInfo::failure`], and `sink` is told either way.
///
/// The error cases are those in which no session exists afterwards: the runtime is shut
/// down, the id is in use, a limit is zero, or the worker thread cannot be started.
pub fn spawn_session(
    config: SessionConfig,
    sink: Box<dyn SessionSink>,
    runtime: &SessionRuntime,
) -> Result<SessionHandle, SessionError> {
    spawn_session_with(config, StartOptions::default(), sink, runtime)
}

/// [`spawn_session`] with [`StartOptions`]: the way to create a session without shell
/// integration (spec §5.4 "Injection": on by default, off per session).
pub fn spawn_session_with(
    config: SessionConfig,
    options: StartOptions,
    sink: Box<dyn SessionSink>,
    runtime: &SessionRuntime,
) -> Result<SessionHandle, SessionError> {
    let limits = config.limits;
    for (limit, name) in [
        (limits.input_queue_bytes, "input_queue_bytes is zero"),
        (limits.parse_quantum_bytes, "parse_quantum_bytes is zero"),
        (limits.output_budget_bytes, "output_budget_bytes is zero"),
        (limits.max_engine_calls, "max_engine_calls is zero"),
        (limits.memory_budget_bytes, "memory_budget_bytes is zero"),
    ] {
        if limit == 0 {
            return Err(SessionError::InvalidConfig(name));
        }
    }
    let inner = &runtime.inner;
    inner.reap();
    let info = SessionInfo {
        id: config.id,
        document: config.document,
        state: SessionState::Creating,
        failure: None,
        launch: None,
        pid: None,
        size: limits.clamp_size(config.size),
        title: None,
        cwd: None,
        modes: Modes::default(),
        verification: SessionVerification::Unavailable,
        output_incomplete: false,
        terminal_held: false,
        processes_at_end: None,
        memory_limited: false,
        sink_failed: false,
    };
    let shared = Arc::new(Shared::new(info, limits));

    // The worker leaves through the registry, so it cannot be gone before it is entered.
    let mut registry = inner.registry();
    if registry.closed {
        return Err(SessionError::RuntimeClosed);
    }
    if registry.sessions.contains_key(&config.id) {
        return Err(SessionError::DuplicateSession);
    }
    let id = config.id;
    let guard = ThreadGuard::new(inner);
    let (worker_shared, worker_runtime) = (Arc::clone(&shared), Arc::clone(inner));
    let thread = std::thread::Builder::new()
        .name("session-worker".to_owned())
        .spawn(move || {
            let _guard = guard;
            worker::run(worker_shared, worker_runtime, config, options, sink);
        })
        .map_err(SessionError::Thread)?;
    registry.sessions.insert(id, Entry { shared: Arc::clone(&shared), thread });
    drop(registry);
    tracing::info!(session = %id, "session created");
    Ok(SessionHandle::new(shared))
}
