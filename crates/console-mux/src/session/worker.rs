//! The threads of one session: the worker that owns the engine, the PTY reader, and the
//! thread that waits for the child (spec §6.2, §6.4, ADR-022 "Duties of the session worker").
//! The thread model is described in the module documentation of [`super`].

use std::collections::VecDeque;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use console_blocks::EngineConfig;
use console_blocks::engine::{EngineEvent, EventKind};
use console_domain::{
    BlockId, ExitStatus, SessionEvent, SessionState, TerminalSessionId, Timestamp, Trust,
};
use console_pty::PtySize;

use super::engine::{Engine, EngineAccess};
use super::input::InputQueue;
use super::launch::{LaunchDeps, launch};
use super::pty::{PtyControl, SpawnedPty};
use super::runtime::{RuntimeInner, ThreadGuard};
use super::types::{
    FailureReason, SessionConfig, SessionCwd, SessionInfo, SessionLimits, SessionSink, StartOptions,
};
use super::verify::{SessionVerification, VerifierSlot};

/// Size of the buffer the PTY reader reads into. Unparsed output can exceed
/// [`SessionLimits::output_budget_bytes`] by at most this much.
pub const READ_CHUNK: usize = 32 * 1024;

/// How long one call into a [`SessionSink`] may take before a debug build reports it (a
/// warning without content, and [`SessionStats::slow_sink_calls`](super::SessionStats)): a
/// sink must not block, because the worker holds its parse turn while the sink runs.
pub const SINK_CALL_BUDGET: Duration = Duration::from_millis(100);

/// Most output the engine parses between two looks at the document's memory
/// ([`SessionLimits::memory_budget_bytes`]).
const MEMORY_CHECK_BYTES: u64 = 1024 * 1024;

/// A closure that the session's worker thread runs with the engine
/// ([`SessionHandle::with_engine`](super::SessionHandle::with_engine)).
pub type EngineCall = Box<dyn FnOnce(&mut dyn EngineAccess) + Send>;

/// How a session's output ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadEnd {
    /// `Ok(0)`: every byte has been read.
    Eof,
    /// The pseudoterminal failed; the output was cut short.
    Error,
    /// The terminal did not close after a forced end; the session ends without it.
    Abandoned,
    /// The shell has exited and what it started still holds the terminal; the session ends,
    /// those processes are left alone.
    Held,
}

/// A resize that waits for its debounce to pass (spec §6.3).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingResize {
    /// The latest size asked for: the last value wins.
    pub size: (u16, u16),
    /// When it is applied: one debounce after the first request of the burst.
    pub due: Instant,
}

/// What the worker is told and what the reader hands it, under one lock.
#[derive(Default)]
pub(crate) struct Inbox {
    // From handles.
    pub calls: VecDeque<EngineCall>,
    pub resize: Option<PendingResize>,
    /// A terminate request: `true` asks for the forced end.
    pub terminate: Option<bool>,
    /// A sink to put in the place of the session's sink.
    pub new_sink: Option<Box<dyn SessionSink>>,
    pub remove: bool,
    pub shutdown: bool,
    /// The worker is gone: every request is refused.
    pub removed: bool,
    // From the reader.
    pub output: VecDeque<u8>,
    /// Bytes read and not yet consumed by the engine: `output` plus what the worker holds.
    pub unparsed: usize,
    pub read_end: Option<ReadEnd>,
    pub reader_paused: bool,
    /// The reader throws away what it reads (shutdown, or a terminal that outlives its
    /// session).
    pub discard: bool,
    /// The pseudoterminal of a session that ended while something else held its terminal:
    /// the reader lets go of it when the terminal closes, and not before, because giving up
    /// a pseudoterminal ends what is left in its containment.
    pub held_pty: Option<Arc<dyn PtyControl>>,
    // From the waiter.
    pub exit: Option<ExitStatus>,
    // From the writer: replies were written, or the terminal takes no input any more.
    pub writer_event: bool,
    // Counters.
    pub bytes_read: u64,
    pub bytes_parsed: u64,
    pub unparsed_peak: usize,
    pub reader_pauses: u64,
    pub parse_turns: u64,
    pub work_units: u64,
    pub max_turn_work: u64,
    pub memory_bytes: usize,
    pub engine_call_panics: u64,
    pub slow_sink_calls: u64,
    pub worker_wakeups: u64,
    pub reader_wakeups: u64,
}

/// What a session's threads and handles share.
pub(crate) struct Shared {
    pub id: TerminalSessionId,
    pub limits: SessionLimits,
    pub inbox: Mutex<Inbox>,
    /// Wakes the worker.
    pub wake: Condvar,
    /// Wakes the paused reader.
    pub resume: Condvar,
    pub info: Mutex<SessionInfo>,
    pub input: InputQueue,
    /// The session's pseudoterminal while it holds one, for questions a handle may ask
    /// without the worker (how many processes there are).
    pub pty: Mutex<Option<Arc<dyn PtyControl>>>,
}

impl Shared {
    pub(crate) fn new(info: SessionInfo, limits: SessionLimits) -> Shared {
        Shared {
            id: info.id,
            limits,
            inbox: Mutex::new(Inbox::default()),
            wake: Condvar::new(),
            resume: Condvar::new(),
            info: Mutex::new(info),
            input: InputQueue::new(limits.input_queue_bytes, limits.reply_queue_bytes),
            pty: Mutex::new(None),
        }
    }

    // Every critical section of these locks leaves its data consistent (plain assignments
    // and queue operations), so a lock poisoned by a panic is still usable.
    pub(crate) fn inbox(&self) -> MutexGuard<'_, Inbox> {
        self.inbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn info(&self) -> MutexGuard<'_, SessionInfo> {
        self.info.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn pty(&self) -> MutexGuard<'_, Option<Arc<dyn PtyControl>>> {
        self.pty.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Unparsed output at which a paused reader reads again.
    fn low_water(&self) -> usize {
        self.limits.output_budget_bytes / 2
    }
}

/// Milliseconds since the Unix epoch, as the engine counts time.
fn now_ts() -> Timestamp {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp(u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX))
}

/// The PTY reader thread: reads until the end of the output and hands every byte to the
/// worker, in order. It stops reading while the session's unparsed output is at its budget
/// (spec §6.4: the program then blocks on its next write) and never drops a byte, except
/// when the session has ended without the end of its output: then it keeps the terminal
/// empty, so that whatever still writes to it never blocks.
fn run_reader(shared: &Shared, mut reader: Box<dyn Read + Send>) {
    let budget = shared.limits.output_budget_bytes;
    let mut buf = vec![0u8; READ_CHUNK];
    let end = loop {
        {
            let mut inbox = shared.inbox();
            if inbox.unparsed >= budget && !inbox.discard {
                inbox.reader_paused = true;
                inbox.reader_pauses += 1;
                tracing::trace!(session = %shared.id, unparsed = inbox.unparsed, "reader paused");
                while inbox.unparsed > shared.low_water() && !inbox.discard {
                    inbox = shared.resume.wait(inbox).unwrap_or_else(PoisonError::into_inner);
                }
                inbox.reader_paused = false;
            }
        }
        match reader.read(&mut buf) {
            Ok(0) => break ReadEnd::Eof,
            Ok(n) => {
                let mut inbox = shared.inbox();
                inbox.reader_wakeups += 1;
                if inbox.discard {
                    continue;
                }
                inbox.output.extend(&buf[..n]);
                inbox.unparsed += n;
                inbox.unparsed_peak = inbox.unparsed_peak.max(inbox.unparsed);
                inbox.bytes_read += n as u64;
                drop(inbox);
                shared.wake.notify_one();
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                tracing::warn!(session = %shared.id, kind = ?error.kind(), "pty read failed");
                break ReadEnd::Error;
            }
        }
    };
    let held = {
        let mut inbox = shared.inbox();
        inbox.read_end = Some(end);
        inbox.held_pty.take()
    };
    shared.wake.notify_one();
    // The terminal has closed: nothing holds it any more, so the pseudoterminal of a session
    // that ended earlier can go now. (Outside the lock: giving it up is an OS call.)
    drop(held);
}

/// The thread that waits for the child: blocked in the operating system until the child
/// ends, then it tells the worker how.
fn run_waiter(shared: &Shared, pty: &dyn PtyControl) {
    let status = loop {
        match pty.wait(Duration::MAX) {
            Ok(Some(status)) => break status,
            // The longest wait the platform has passed (weeks): wait again.
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(session = %shared.id, error = %error, "waiting for the child failed");
                break ExitStatus::Unknown;
            }
        }
    };
    shared.inbox().exit = Some(status);
    shared.wake.notify_one();
}

/// A sink that hears nothing: what a session has after its sink panicked.
struct NoSink;

impl SessionSink for NoSink {
    fn on_engine(&mut self, _: &mut dyn EngineAccess, _: &[EngineEvent], _: Timestamp) {}

    fn on_state(&mut self, _: &SessionInfo) {}
}

/// The session's sink, with what protects the session from it: a panic in the sink is
/// caught and the sink is retired (spec §4.5: nothing but an explicit request ends a
/// session), and in debug builds a call that outlasts [`SINK_CALL_BUDGET`] is counted.
struct GuardedSink {
    sink: Box<dyn SessionSink>,
    /// The sink panicked and was replaced by [`NoSink`].
    failed: bool,
    slow_calls: u64,
}

impl GuardedSink {
    fn new(sink: Box<dyn SessionSink>) -> GuardedSink {
        GuardedSink { sink, failed: false, slow_calls: 0 }
    }

    /// Runs `call` with the sink. `None` if the sink panicked, now or earlier.
    fn call<R>(
        &mut self,
        name: &'static str,
        call: impl FnOnce(&mut dyn SessionSink) -> R,
    ) -> Option<R> {
        if self.failed {
            return None;
        }
        let started = cfg!(debug_assertions).then(Instant::now);
        // The sink is the caller's code. Whatever state it leaves behind after a panic is
        // never looked at again: it is dropped right here.
        let outcome = catch_unwind(AssertUnwindSafe(|| call(self.sink.as_mut())));
        if let Some(took) = started.map(|started| started.elapsed())
            && took > SINK_CALL_BUDGET
        {
            self.slow_calls += 1;
            tracing::warn!(call = name, ?took, budget = ?SINK_CALL_BUDGET, "a sink call blocked");
        }
        match outcome {
            Ok(value) => Some(value),
            Err(_) => {
                self.replace(Box::new(NoSink));
                self.failed = true;
                None
            }
        }
    }

    /// Puts `sink` in the place of the current one, whose destructor may panic as well.
    fn replace(&mut self, sink: Box<dyn SessionSink>) {
        let old = std::mem::replace(&mut self.sink, sink);
        if catch_unwind(AssertUnwindSafe(move || drop(old))).is_err() {
            tracing::error!("a sink panicked while it was dropped");
        }
        self.failed = false;
    }

    /// Drops the sink where its destructor cannot unwind the thread that owns the session.
    fn retire(&mut self) {
        self.replace(Box::new(NoSink));
        self.failed = true;
    }
}

/// What one pass of the worker has to do, decided under the inbox lock.
#[derive(Default)]
struct Work {
    shutdown: bool,
    remove: bool,
    terminate: Option<bool>,
    exit: Option<ExitStatus>,
    kill_due: bool,
    silence_due: bool,
    hello_due: bool,
    settle_due: bool,
    resize: Option<(u16, u16)>,
    new_sink: Option<Box<dyn SessionSink>>,
    calls: VecDeque<EngineCall>,
    tick_due: bool,
    sink_due: bool,
    parse: bool,
    stream_end: Option<ReadEnd>,
}

impl Work {
    fn any(&self) -> bool {
        self.shutdown
            || self.remove
            || self.terminate.is_some()
            || self.exit.is_some()
            || self.kill_due
            || self.silence_due
            || self.hello_due
            || self.settle_due
            || self.resize.is_some()
            || self.new_sink.is_some()
            || !self.calls.is_empty()
            || self.tick_due
            || self.sink_due
            || self.parse
            || self.stream_end.is_some()
    }
}

/// The session worker: the one thread that touches the engine and the sink.
struct Worker {
    shared: Arc<Shared>,
    runtime: Arc<RuntimeInner>,
    engine: Engine,
    verifier: VerifierSlot,
    sink: GuardedSink,
    state: SessionState,
    size: (u16, u16),
    /// The pseudoterminal while the session holds one.
    pty: Option<Arc<dyn PtyControl>>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    waiter: Option<JoinHandle<()>>,
    /// Output taken from the inbox for the current `feed`; `pending[pending_at..]` is unconsumed.
    pending: Vec<u8>,
    pending_at: usize,
    events: Vec<EngineEvent>,
    replies: Vec<u8>,
    parsed: u64,
    /// How the child ended, once the waiter has said so.
    child_exit: Option<ExitStatus>,
    /// When a shell that was started with integration must have announced itself.
    hello_due: Option<Instant>,
    /// When the output of a child that has exited counts as settled
    /// ([`SessionLimits::exit_settle`]).
    settle_at: Option<Instant>,
    /// The verifier is told that the shell is gone when this many bytes have been parsed:
    /// what had been read when the output had settled after the child's exit.
    revoke_at: Option<u64>,
    /// The graceful end was requested from the pseudoterminal.
    hangup_sent: bool,
    /// The forced end was requested from the pseudoterminal.
    killed: bool,
    /// When the graceful end is followed by the forced one.
    kill_at: Option<Instant>,
    /// When the terminal of a child that has exited has been silent for too long to wait for
    /// its end any more ([`SessionLimits::drain_grace`]).
    silence_at: Option<Instant>,
    /// The output has ended (or was given up) and the engine has been told.
    stream_ended: bool,
    /// The reader is still on a terminal that something else holds: it is not joined.
    reader_left: bool,
    /// The session ended while what the shell started holds the terminal: the reader gets
    /// the pseudoterminal and lets go of it when the terminal closes.
    terminal_held: bool,
    shutting_down: bool,
    info_changed: bool,
    /// The document is over its memory ceiling: nothing is parsed until room is made.
    memory_blocked: bool,
    /// [`Self::parsed`] at the last look at the document's memory.
    memory_checked_at: u64,
    /// The deadlines of the engine and of the sink as they were after this thread last
    /// called into them: they change at no other time, so the wait can use them without
    /// calling out while it holds the inbox lock.
    engine_deadline: Option<Timestamp>,
    sink_deadline: Option<Timestamp>,
    /// Deadlines that did not move after their work was done: ignored until they change, so
    /// that a defect elsewhere cannot make this thread spin.
    stale_engine_deadline: Option<Timestamp>,
    stale_sink_deadline: Option<Timestamp>,
}

/// The body of a session's worker thread. Creates the engine, starts the program, and serves
/// the session until it is removed or its runtime shuts down.
pub(crate) fn run(
    shared: Arc<Shared>,
    runtime: Arc<RuntimeInner>,
    config: SessionConfig,
    options: StartOptions,
    sink: Box<dyn SessionSink>,
) {
    let size = shared.info().size;
    let verifier = VerifierSlot::new();
    let engine_config = EngineConfig {
        cols: size.0,
        rows: size.1,
        max_bytes_per_step: config.limits.parse_quantum_bytes,
        ..config.engine
    };
    let engine = Engine::new(
        config.id,
        config.document,
        engine_config,
        Box::new(verifier.clone()),
        BlockId::new,
    );
    let mut sink = GuardedSink::new(sink);
    let engine = match engine {
        Ok(engine) => engine,
        Err(error) => {
            // No engine, no document: there is nothing this thread could serve.
            tracing::error!(session = %config.id, error = %error, "engine creation failed");
            let info = {
                let mut info = shared.info();
                info.state = SessionState::Failed;
                info.failure = Some(FailureReason::EngineUnavailable);
                info.clone()
            };
            sink.call("on_state", |sink| sink.on_state(&info));
            shared.input.close();
            shared.inbox().removed = true;
            runtime.worker_done(shared.id);
            return;
        }
    };
    let mut worker = Worker {
        shared,
        runtime,
        engine,
        verifier,
        sink,
        state: SessionState::Creating,
        size,
        pty: None,
        reader: None,
        writer: None,
        waiter: None,
        pending: Vec::new(),
        pending_at: 0,
        events: Vec::new(),
        replies: Vec::new(),
        parsed: 0,
        child_exit: None,
        hello_due: None,
        settle_at: None,
        revoke_at: None,
        hangup_sent: false,
        killed: false,
        kill_at: None,
        silence_at: None,
        stream_ended: false,
        reader_left: false,
        terminal_held: false,
        shutting_down: false,
        info_changed: false,
        memory_blocked: false,
        memory_checked_at: 0,
        engine_deadline: None,
        sink_deadline: None,
        stale_engine_deadline: None,
        stale_sink_deadline: None,
    };
    worker.start(&config, options);
    drop(config);
    worker.serve();
}

impl Worker {
    fn id(&self) -> TerminalSessionId {
        self.shared.id
    }

    /// Applies a lifecycle event to the state machine of spec §6.2 and to the snapshot.
    fn transition(&mut self, event: SessionEvent) {
        match self.state.apply(event) {
            Ok(next) => {
                tracing::info!(session = %self.id(), from = ?self.state, to = ?next, "session state");
                self.state = next;
                self.shared.info().state = next;
                self.info_changed = true;
            }
            // Every caller checks the state first; this would be a defect here.
            Err(error) => tracing::error!(session = %self.id(), %error, "invalid transition"),
        }
    }

    /// Runs `call` with the sink and the engine, and keeps what follows from it current: the
    /// sink's deadline, its failure, and the count of calls that blocked.
    fn with_sink(
        &mut self,
        name: &'static str,
        call: impl FnOnce(&mut dyn SessionSink, &mut Engine),
    ) {
        let engine = &mut self.engine;
        self.sink.call(name, |sink| call(sink, engine));
        // Reading the deadline is a call into the sink like any other.
        self.sink_deadline = self.sink.call("next_deadline", |sink| sink.next_deadline()).flatten();
        if self.sink.failed {
            self.sink_failed();
        }
        if self.sink.slow_calls > 0 {
            self.shared.inbox().slow_sink_calls = self.sink.slow_calls;
        }
    }

    /// The sink panicked: the session runs on without one (spec §4.5), and says so.
    fn sink_failed(&mut self) {
        let mut info = self.shared.info();
        if info.sink_failed {
            return;
        }
        info.sink_failed = true;
        drop(info);
        tracing::error!(
            session = %self.id(),
            "the session's sink panicked; the session runs on without a sink until one is attached"
        );
    }

    /// Tells the sink the session's current state.
    fn publish(&mut self) {
        self.info_changed = false;
        let info = self.shared.info().clone();
        self.with_sink("on_state", |sink, _| sink.on_state(&info));
    }

    /// Puts a new sink in the place of the session's sink and gives it the whole picture.
    fn attach_sink(&mut self, sink: Box<dyn SessionSink>) {
        self.sink.replace(sink);
        self.stale_sink_deadline = None;
        self.shared.info().sink_failed = false;
        self.info_changed = false;
        tracing::info!(session = %self.id(), "a sink was attached");
        let info = self.shared.info().clone();
        let now = now_ts();
        self.with_sink("on_attach", |sink, engine| sink.on_attach(engine, &info, now));
    }

    /// `Creating` → `Running` or `Failed` (spec §6.2): starts the program and the session's
    /// other threads.
    fn start(&mut self, config: &SessionConfig, options: StartOptions) {
        let runtime = Arc::clone(&self.runtime);
        let deps = LaunchDeps {
            pty: runtime.pty.as_ref(),
            login_env: runtime.login_env.as_ref(),
            verifier: runtime.verifier.as_ref(),
            console_version: &runtime.console_version,
            shell_integration: options.shell_integration,
        };
        let failure = match launch(config, self.size, &deps) {
            Ok(launched) => {
                self.shared.info().launch = Some(launched.path);
                match self.start_threads(launched.pty) {
                    Ok(pid) => {
                        if let Some(verifier) = launched.verifier {
                            // The shell has until the deadline to announce itself; then its
                            // start-up token is revoked.
                            self.verifier.set(verifier);
                            self.hello_due =
                                Some(Instant::now() + self.shared.limits.hello_timeout);
                        }
                        let mut info = self.shared.info();
                        info.verification = self.verifier.state();
                        info.pid = Some(pid);
                        drop(info);
                        tracing::info!(
                            session = %self.id(), pid, launch = ?launched.path, "session started"
                        );
                        self.transition(SessionEvent::Spawned);
                        self.publish();
                        return;
                    }
                    Err(error) => {
                        tracing::error!(session = %self.id(), %error, "cannot start a thread");
                        FailureReason::SpawnFailed
                    }
                }
            }
            Err(failure) => {
                self.shared.info().launch = failure.path;
                failure.reason
            }
        };
        tracing::warn!(session = %self.id(), reason = %failure, "session failed to start");
        self.shared.info().failure = Some(failure);
        self.shared.input.close();
        self.transition(SessionEvent::SpawnFailed);
        self.publish();
    }

    /// Starts the reader, the writer, and the waiter of a spawned pseudoterminal. If one of
    /// them cannot be started, the program is ended and the others are joined.
    fn start_threads(&mut self, pty: SpawnedPty) -> std::io::Result<u32> {
        let SpawnedPty { control, reader, writer } = pty;
        let pid = control.pid();
        let spawn = |name: &str, body: Box<dyn FnOnce() + Send>| {
            let guard = ThreadGuard::new(&self.runtime);
            std::thread::Builder::new().name(name.to_owned()).spawn(move || {
                let _guard = guard;
                body();
            })
        };
        let started: std::io::Result<()> = (|| {
            let shared = Arc::clone(&self.shared);
            self.reader =
                Some(spawn("session-reader", Box::new(move || run_reader(&shared, reader)))?);
            let shared = Arc::clone(&self.shared);
            self.writer = Some(spawn(
                "session-writer",
                Box::new(move || {
                    let tell_worker = || {
                        shared.inbox().writer_event = true;
                        shared.wake.notify_one();
                    };
                    shared.input.run_writer(writer, &tell_worker);
                }),
            )?);
            let (shared, waited) = (Arc::clone(&self.shared), Arc::clone(&control));
            self.waiter = Some(spawn(
                "session-waiter",
                Box::new(move || run_waiter(&shared, waited.as_ref())),
            )?);
            Ok(())
        })();
        match started {
            Ok(()) => {
                *self.shared.pty() = Some(Arc::clone(&control));
                self.pty = Some(control);
                Ok(pid)
            }
            Err(error) => {
                // Nothing of a session that never ran may stay: end the program, let the
                // reader run to the end of the output, and collect the threads.
                self.shared.inbox().discard = true;
                self.shared.resume.notify_all();
                self.shared.input.close();
                let _ = control.kill();
                let _ = control.terminate();
                drop(control);
                let threads = [self.reader.take(), self.writer.take(), self.waiter.take()];
                for thread in threads.into_iter().flatten() {
                    let _ = thread.join();
                }
                Err(error)
            }
        }
    }

    /// Blocks until there is something to do and says what. Nothing here polls: without a
    /// deadline the wait has no timeout, and with one it ends at the deadline (M-07). Nothing
    /// here calls out of this module while the inbox is locked.
    fn wait(&mut self) -> Work {
        let engine_deadline =
            self.engine_deadline.filter(|at| Some(*at) != self.stale_engine_deadline);
        let sink_deadline = self.sink_deadline.filter(|at| Some(*at) != self.stale_sink_deadline);
        let shared = Arc::clone(&self.shared);
        let mut inbox = shared.inbox();
        loop {
            let now = Instant::now();
            let now_wall = now_ts();
            let has_output = self.pending_at < self.pending.len() || !inbox.output.is_empty();
            // What cannot be parsed counts as silence: the session must still be able to end.
            let quiet = !has_output || self.memory_blocked;
            inbox.writer_event = false;
            let work = Work {
                shutdown: inbox.shutdown && !self.shutting_down,
                remove: inbox.remove,
                terminate: inbox.terminate.take(),
                exit: inbox.exit.take(),
                kill_due: self.kill_at.is_some_and(|at| at <= now),
                silence_due: quiet && self.silence_at.is_some_and(|at| at <= now),
                hello_due: self.hello_due.is_some_and(|at| at <= now),
                settle_due: self.settle_at.is_some_and(|at| at <= now),
                resize: match inbox.resize {
                    Some(pending) if pending.due <= now => {
                        inbox.resize = None;
                        Some(pending.size)
                    }
                    _ => None,
                },
                new_sink: inbox.new_sink.take(),
                calls: std::mem::take(&mut inbox.calls),
                tick_due: engine_deadline.is_some_and(|at| at <= now_wall),
                sink_due: sink_deadline.is_some_and(|at| at <= now_wall),
                // A reply is never dropped: while more of them wait than the session allows,
                // parsing waits for the program to read its input. And nothing is parsed
                // into a document that is at its memory ceiling.
                parse: has_output && !self.memory_blocked && !shared.input.replies_over_limit(),
                stream_end: match inbox.read_end {
                    Some(end) if !has_output && !self.stream_ended => Some(end),
                    _ => None,
                },
            };
            if work.any() {
                return work;
            }
            let until_wall = |at: Timestamp| Duration::from_millis(at.0.saturating_sub(now_wall.0));
            let until = |at: Instant| at.saturating_duration_since(now);
            let timeout = [
                inbox.resize.map(|pending| until(pending.due)),
                self.kill_at.map(until),
                self.silence_at.filter(|_| quiet).map(until),
                self.hello_due.map(until),
                self.settle_at.map(until),
                engine_deadline.map(until_wall),
                sink_deadline.map(until_wall),
            ]
            .into_iter()
            .flatten()
            .min();
            inbox = match timeout {
                Some(timeout) => {
                    shared
                        .wake
                        .wait_timeout(inbox, timeout)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => shared.wake.wait(inbox).unwrap_or_else(PoisonError::into_inner),
            };
            inbox.worker_wakeups += 1;
        }
    }

    /// Serves the session until it is removed or its runtime shuts down.
    fn serve(&mut self) {
        loop {
            let work = self.wait();
            if work.remove {
                // Only a session without a process can be removed (checked by the handle).
                return;
            }
            if work.shutdown {
                if self.state.is_terminal() {
                    return;
                }
                self.begin_shutdown();
            }
            if let Some(sink) = work.new_sink {
                self.attach_sink(sink);
            }
            if let Some(status) = work.exit {
                self.child_exited(status);
            }
            if let Some(force) = work.terminate {
                self.terminate(force);
            }
            if work.kill_due {
                self.kill_at = None;
                if !self.stream_ended {
                    tracing::info!(session = %self.id(), "graceful end timed out; forcing");
                    self.force_end();
                }
            }
            if work.hello_due {
                self.hello_deadline_passed();
            }
            if work.settle_due {
                // Whatever has been read by now is still taken as the shell's; nothing after.
                self.settle_at = None;
                self.revoke_at = Some(self.shared.inbox().bytes_read);
                self.revoke_if_reached();
            }
            if let Some(size) = work.resize {
                self.resize(size);
            }
            let called = !work.calls.is_empty();
            for call in work.calls {
                self.engine_call(call);
            }
            if work.tick_due {
                self.tick();
            }
            if work.sink_due {
                self.sink_deadline_passed();
            }
            if self.memory_blocked && (called || work.sink_due) {
                // Room may have been made (an eviction).
                self.check_memory();
            }
            if work.parse {
                self.parse_turn();
            }
            if work.silence_due {
                self.end_without_the_end_of_the_output();
            } else if let Some(end) = work.stream_end {
                self.stream_end(end);
            }
            self.finish_if_over();
            if self.info_changed {
                self.publish();
            }
            if self.shutting_down && self.state.is_terminal() {
                return;
            }
        }
    }

    /// Runs one `with_engine` call. A panic in it is the caller's defect, not a reason to end
    /// anything (spec §4.5): it is caught, counted, and logged without content, and the
    /// session carries on.
    fn engine_call(&mut self, call: EngineCall) {
        let engine = &mut self.engine;
        if catch_unwind(AssertUnwindSafe(move || call(engine))).is_err() {
            self.shared.inbox().engine_call_panics += 1;
            tracing::error!(session = %self.id(), "an engine call panicked; the session carries on");
        }
        self.engine_deadline = self.engine.next_deadline();
        // The call may have changed what the sink waits for (a publisher shared with it).
        self.sink_deadline = self.sink.call("next_deadline", |sink| sink.next_deadline()).flatten();
        if self.sink.failed {
            self.sink_failed();
        }
    }

    /// Hands the engine's replies to the writer, ahead of all queued input.
    fn send_replies(&mut self) {
        if !self.replies.is_empty() {
            tracing::trace!(session = %self.id(), len = self.replies.len(), "terminal reply");
            self.shared.input.push_replies(&self.replies);
            self.replies.clear();
        }
    }

    /// Collects the replies that `resize`, `tick`, and `session_ended` left in the engine
    /// (ADR-022 "Duties of the session worker").
    fn collect_replies(&mut self, now: Timestamp) {
        self.engine.feed(&[], now, &mut self.events, &mut self.replies);
        self.send_replies();
    }

    /// Passes the engine events of this step to the sink and keeps the snapshot current.
    fn deliver(&mut self, now: Timestamp) {
        self.engine_deadline = self.engine.next_deadline();
        if self.events.is_empty() {
            return;
        }
        let (mut title, mut cwd, mut modes, mut withdrawn) = (false, false, false, false);
        for event in &self.events {
            match &event.kind {
                EventKind::TitleChanged => title = true,
                EventKind::CwdChanged => cwd = true,
                EventKind::ModesChanged | EventKind::AltScreen { .. } => modes = true,
                // The engine has relabelled its document; what this session reports with a
                // label of its own follows.
                EventKind::VerificationLost { reason } => withdrawn |= reason.withdraws_labels(),
                // Diagnostics carry no terminal text (their type has nowhere to put it).
                EventKind::Diagnostic(diagnostic) => {
                    tracing::debug!(session = %self.id(), ?diagnostic, "engine diagnostic");
                }
                _ => {}
            }
        }
        // The verifier's state changes only inside a `feed`, and then with an event (the
        // shell's hello, or the loss of verification).
        self.sync_verification();
        if title || cwd || modes || withdrawn {
            let mut info = self.shared.info();
            let before = info.clone();
            if title {
                info.title = self.engine.title().map(str::to_owned);
            }
            if cwd {
                let reported = self.engine.cwd().map(|reported| SessionCwd {
                    path: reported.value.to_owned(),
                    trust: reported.trust,
                });
                // When a shell context ends (with the session, or with its verification) the
                // engine has no answer any more; the session keeps the last directory it was
                // told (a restart starts there).
                if reported.is_some() {
                    info.cwd = reported;
                }
            }
            if withdrawn && let Some(cwd) = &mut info.cwd {
                cwd.trust = Trust::Unverified;
            }
            if modes {
                info.modes = self.engine.modes();
            }
            self.info_changed |= *info != before;
        }
        let events = std::mem::take(&mut self.events);
        self.with_sink("on_engine", |sink, engine| sink.on_engine(engine, &events, now));
        // The buffer is kept for the next step.
        self.events = events;
        self.events.clear();
    }

    /// Copies the verifier's state into the session's snapshot when it has changed.
    fn sync_verification(&mut self) {
        let state = self.verifier.state();
        let mut info = self.shared.info();
        if info.verification == state {
            return;
        }
        info.verification = state;
        drop(info);
        self.info_changed = true;
        match state {
            SessionVerification::Lost(reason) if reason.withdraws_labels() => {
                tracing::warn!(session = %self.id(), ?reason, "verification lost");
            }
            state => tracing::info!(session = %self.id(), ?state, "verified channel"),
        }
        if state != SessionVerification::Pending {
            self.hello_due = None;
        }
    }

    /// The shell did not announce itself in time: its start-up token is revoked, so that it
    /// cannot be used for as long as the session lives (`console_shell` "What the caller
    /// must do", item 3). The session carries on without verified integration.
    fn hello_deadline_passed(&mut self) {
        self.hello_due = None;
        if self.verifier.state() == SessionVerification::Pending {
            self.verifier.startup_deadline_passed();
            self.sync_verification();
        }
    }

    /// One parse turn (spec §6.4): waits for this session's turn in the runtime's round
    /// robin, feeds the engine at most one quantum, writes its replies, and tells the sink.
    fn parse_turn(&mut self) {
        let runtime = Arc::clone(&self.runtime);
        let _turn = runtime.scheduler.acquire();
        if self.pending_at >= self.pending.len() {
            self.pending.clear();
            self.pending_at = 0;
            let mut inbox = self.shared.inbox();
            let take = inbox.output.len().min(self.shared.limits.parse_quantum_bytes);
            let (front, back) = inbox.output.as_slices();
            let from_front = front.len().min(take);
            self.pending.extend_from_slice(&front[..from_front]);
            self.pending.extend_from_slice(&back[..take - from_front]);
            inbox.output.drain(..take);
        }
        let now = now_ts();
        let used = self.engine.feed(
            &self.pending[self.pending_at..],
            now,
            &mut self.events,
            &mut self.replies,
        );
        self.pending_at += used;
        self.parsed += used as u64;
        // What the turn cost, in the engine's units of work: the measure of the quantum.
        let work = self.engine.last_feed_work() as u64;
        {
            let mut inbox = self.shared.inbox();
            inbox.unparsed = inbox.unparsed.saturating_sub(used);
            inbox.bytes_parsed = self.parsed;
            inbox.parse_turns += 1;
            inbox.work_units += work;
            inbox.max_turn_work = inbox.max_turn_work.max(work);
            if inbox.reader_paused && inbox.unparsed <= self.shared.low_water() {
                self.shared.resume.notify_all();
            }
        }
        // Replies first: the program (or the console host) waits for them (ADR-015).
        self.send_replies();
        self.deliver(now);
        self.revoke_if_reached();
        if used > 0 {
            self.arm_silence();
        }
        let interval = MEMORY_CHECK_BYTES.min(self.shared.limits.memory_budget_bytes as u64 / 16);
        if self.parsed - self.memory_checked_at >= interval.max(1) {
            self.check_memory();
        }
    }

    /// Holds the session's memory ceiling ([`SessionLimits::memory_budget_bytes`], spec §5.6,
    /// M-08, ADR-022): measures what the document holds, gives the retention policy (the
    /// sink) its turn when that is too much, and stops parsing if it still is. A document
    /// can only shrink by evicting closed blocks; what an open block holds cannot be trimmed
    /// (the engine has no operation for it), so a single command that prints more than the
    /// ceiling stops here until the session is ended or the ceiling is raised.
    fn check_memory(&mut self) {
        self.memory_checked_at = self.parsed;
        let budget = self.shared.limits.memory_budget_bytes;
        let measure = |engine: &Engine| {
            let memory = engine.memory();
            memory.document_bytes + memory.store_bytes + memory.transient_bytes
        };
        let mut used = measure(&self.engine);
        if used > budget {
            self.with_sink("on_memory_pressure", |sink, engine| {
                sink.on_memory_pressure(engine, used, budget);
            });
            used = measure(&self.engine);
        }
        self.shared.inbox().memory_bytes = used;
        let blocked = used > budget;
        if blocked != self.memory_blocked {
            self.memory_blocked = blocked;
            self.shared.info().memory_limited = blocked;
            self.info_changed = true;
            if blocked {
                tracing::warn!(
                    session = %self.id(), used, budget,
                    "the session's document is at its memory ceiling; output is held back"
                );
            } else {
                tracing::info!(session = %self.id(), used, budget, "below the memory ceiling again");
            }
        }
    }

    /// Engine work that is due by time (a synchronized update that timed out, the idle split).
    fn tick(&mut self) {
        let now = now_ts();
        let due = self.engine.next_deadline();
        self.engine.tick(now, &mut self.events);
        self.collect_replies(now);
        self.deliver(now);
        self.engine_deadline = self.engine.next_deadline();
        if due.is_some() && self.engine_deadline == due {
            self.stale_engine_deadline = due;
        }
    }

    fn sink_deadline_passed(&mut self) {
        let due = self.sink_deadline;
        let now = now_ts();
        self.with_sink("on_deadline", |sink, engine| sink.on_deadline(engine, now));
        if due.is_some() && self.sink_deadline == due {
            self.stale_sink_deadline = due;
        }
    }

    /// Applies a debounced resize: the PTY first, then the engine (ADR-022), then one state
    /// notification (spec §6.3).
    fn resize(&mut self, size: (u16, u16)) {
        let Some(pty) = &self.pty else { return };
        if size == self.size {
            return;
        }
        if let Err(error) = pty.resize(PtySize::new(size.0, size.1)) {
            // Expected once the pseudoterminal is closing; the size then stays as it is.
            tracing::debug!(session = %self.id(), %error, "pty resize refused");
            return;
        }
        let now = now_ts();
        self.engine.resize(size.0, size.1, now, &mut self.events);
        // The console host asks for the cursor position after a resize and holds the resize
        // back until it is answered (ADR-015): the answer leaves in this same step.
        self.collect_replies(now);
        self.size = self.engine.size();
        self.shared.info().size = self.size;
        self.info_changed = true;
        tracing::debug!(session = %self.id(), cols = self.size.0, rows = self.size.1, "resized");
        self.deliver(now);
    }

    /// The child has ended. Its output has not: on Windows the stream ends only when the
    /// pseudoconsole is closed, so that is asked for now; the session becomes `Exited` when
    /// the reader has reached the end (spec §6.2, `console_pty::Pty::terminate`), or when the
    /// terminal has stayed silent for [`SessionLimits::drain_grace`] because something else
    /// holds it.
    fn child_exited(&mut self, status: ExitStatus) {
        tracing::info!(session = %self.id(), ?status, "child exited");
        self.child_exit = Some(status);
        if let Some(pty) = &self.pty
            && let Err(error) = pty.terminate()
        {
            tracing::warn!(session = %self.id(), %error, "closing the terminal failed");
        }
        // The shell's last bytes may still be on their way: the verified channel ends when
        // the output ends, or after the settle time if something keeps the terminal open.
        self.settle_at = Some(Instant::now() + self.shared.limits.exit_settle);
        self.arm_silence();
    }

    /// Tells the verifier that the shell is gone, once everything that was read while its
    /// output settled has been parsed.
    fn revoke_if_reached(&mut self) {
        if self.revoke_at.is_some_and(|at| self.parsed >= at) {
            self.revoke_at = None;
            self.verifier.shell_exited();
            self.sync_verification();
        }
    }

    /// An explicit terminate request (spec §4.5 "Terminate session", §6.6): the graceful end
    /// with a bounded wait, or the forced end at once.
    fn terminate(&mut self, force: bool) {
        match self.state {
            SessionState::Running => self.transition(SessionEvent::TerminateRequested),
            SessionState::Terminating => {}
            // The session ended before the request was served.
            _ => return,
        }
        if force {
            self.force_end();
        } else if !self.hangup_sent && !self.killed {
            self.hangup_sent = true;
            self.kill_at = Some(Instant::now() + self.shared.limits.terminate_grace);
            if let Some(pty) = &self.pty
                && let Err(error) = pty.terminate()
            {
                tracing::warn!(session = %self.id(), %error, "graceful end failed");
            }
        }
    }

    /// The forced end: every process of the session, then the terminal itself so that the
    /// output ends (`console_pty::Pty::kill`).
    fn force_end(&mut self) {
        self.kill_at = None;
        self.killed = true;
        if let Some(pty) = &self.pty {
            if let Err(error) = pty.kill() {
                tracing::warn!(session = %self.id(), %error, "forced end failed");
            }
            if let Err(error) = pty.terminate() {
                tracing::warn!(session = %self.id(), %error, "closing the terminal failed");
            }
        }
        self.arm_silence();
    }

    /// (Re)starts the wait for the end of the output of a child that has exited. Only a
    /// terminal that stays silent for the whole grace is given up, never one that is still
    /// being read.
    fn arm_silence(&mut self) {
        if self.child_exit.is_some() && !self.stream_ended {
            self.silence_at = Some(Instant::now() + self.shared.limits.drain_grace);
        }
    }

    /// The child is gone and the terminal has stayed open and silent for the grace: something
    /// else holds it. The session ends without the end of its output; the reader keeps
    /// emptying the terminal so that whatever holds it never blocks.
    ///
    /// * After a **forced end** the holder is a process outside the session's containment.
    ///   The session's own processes are gone, and so is its pseudoterminal.
    /// * After the **shell's own exit** (or a graceful end that the shell obeyed) the holders
    ///   are what the shell started and left behind. They were told that the terminal is
    ///   going (the hang-up of `Pty::terminate`) and are otherwise left alone: the session is
    ///   `Exited` with the shell's status, and its pseudoterminal is kept, by the reader,
    ///   until the terminal closes, because giving it up would end them (spec §4.5).
    fn end_without_the_end_of_the_output(&mut self) {
        self.silence_at = None;
        if self.stream_ended {
            return;
        }
        let dropped = {
            let mut inbox = self.shared.inbox();
            inbox.discard = true;
            let dropped = inbox.unparsed > 0;
            inbox.output.clear();
            inbox.unparsed = 0;
            dropped
        };
        self.shared.resume.notify_all();
        self.pending.clear();
        self.pending_at = 0;
        self.reader_left = true;
        if dropped {
            // Output that could not be parsed (the memory ceiling) is given up with it.
            self.shared.info().output_incomplete = true;
        }
        if self.killed {
            tracing::warn!(
                session = %self.id(),
                "the terminal stayed open after a forced end; ending the session without it"
            );
            self.stream_end(ReadEnd::Abandoned);
        } else {
            tracing::info!(
                session = %self.id(),
                "the shell has exited and what it started holds the terminal; the session ends"
            );
            self.terminal_held = true;
            self.stream_end(ReadEnd::Held);
        }
    }

    /// The output has ended and all of it has been parsed: the engine closes its blocks
    /// (`session_ended`), and the document is final.
    fn stream_end(&mut self, end: ReadEnd) {
        self.stream_ended = true;
        self.silence_at = None;
        {
            let mut info = self.shared.info();
            match end {
                ReadEnd::Eof => {}
                ReadEnd::Error | ReadEnd::Abandoned => info.output_incomplete = true,
                ReadEnd::Held => info.terminal_held = true,
            }
        }
        self.info_changed = true;
        // Nothing more will arrive: the verified channel ends here at the latest.
        self.settle_at = None;
        self.revoke_at = None;
        self.verifier.shell_exited();
        self.sync_verification();
        let now = now_ts();
        self.engine.session_ended(now, &mut self.events);
        // Replies now have nobody to go to.
        self.engine.feed(&[], now, &mut self.events, &mut self.replies);
        self.replies.clear();
        self.deliver(now);
        if end == ReadEnd::Error && self.child_exit.is_none() && self.state.is_live() {
            // The daemon lost the PTY while the program runs (spec §6.2 `Lost`). A session
            // without a terminal cannot be served; its processes are not left behind.
            self.close_pty(true);
            self.transition(SessionEvent::PtyLost);
        }
    }

    /// `Exited` when both are true: the child has ended and its output has been read and
    /// parsed to the end, or given up (spec §6.2).
    fn finish_if_over(&mut self) {
        if let (true, Some(status), true) =
            (self.stream_ended, self.child_exit, self.state.is_live())
        {
            self.close_pty(false);
            self.transition(SessionEvent::ChildExited(status));
        }
    }

    /// Gives up the pseudoterminal and collects the session's other threads. With `kill`,
    /// what is left of the session's processes is ended first.
    fn close_pty(&mut self, kill: bool) {
        let writing = self.shared.input.close();
        *self.shared.pty() = None;
        let pty = self.pty.take();
        if kill && let Some(pty) = &pty {
            let _ = pty.kill();
            let _ = pty.terminate();
        }
        // The waiter returns when the child has ended, which it has, or is about to.
        if let Some(waiter) = self.waiter.take() {
            let _ = waiter.join();
        }
        // What the session's containment still holds, for the record: zero after an end
        // that took everything.
        let left = pty.as_ref().and_then(|pty| pty.process_count().ok().flatten());
        if self.terminal_held {
            // The reader lets go of the pseudoterminal when the terminal closes; if it has
            // closed meanwhile, there is nobody left to keep it for.
            let mut inbox = self.shared.inbox();
            if inbox.read_end.is_none() {
                inbox.held_pty = pty;
            }
        } else {
            // The last reference: the pseudoterminal goes away after its reader has reached
            // the end (`console_pty::Pty` "keep the `Pty` until its reader has returned
            // `Ok(0)`"), or after everything in it was ended by force.
            drop(pty);
        }
        // A thread that is on a terminal which something else holds ends when that lets go:
        // it is counted, never joined. That is the reader, and the writer if it was inside a
        // write (otherwise it has seen the close).
        let threads = [(self.reader.take(), true), (self.writer.take(), writing)];
        for (thread, may_be_blocked) in threads {
            let Some(thread) = thread else { continue };
            if !(self.reader_left && may_be_blocked) {
                let _ = thread.join();
            } else if !thread.is_finished() {
                self.runtime.thread_abandoned();
            }
        }
        let mut info = self.shared.info();
        info.pid = None;
        info.processes_at_end = left;
        drop(info);
        self.info_changed = true;
    }

    /// The runtime shuts down: the session is ended by force and its unparsed output is
    /// given up; the worker leaves once the session is over.
    fn begin_shutdown(&mut self) {
        self.shutting_down = true;
        if !self.state.is_live() {
            return;
        }
        tracing::info!(session = %self.id(), "runtime shutdown: ending the session");
        if self.state == SessionState::Running {
            self.transition(SessionEvent::TerminateRequested);
        }
        {
            let mut inbox = self.shared.inbox();
            inbox.discard = true;
            inbox.output.clear();
            inbox.unparsed = 0;
        }
        self.shared.resume.notify_all();
        self.pending.clear();
        self.pending_at = 0;
        self.shared.info().output_incomplete = true;
        self.force_end();
    }
}

impl Drop for Worker {
    /// The end of the worker thread. On the regular paths (removal, shutdown) the session
    /// has no pseudoterminal any more. Panics in a sink or in an engine call never get here:
    /// they are caught where they happen and the session carries on. What is left is a
    /// defect in this module or in the engine that unwinds the thread itself; then the
    /// session cannot be served any more, and its processes are not left running unseen
    /// (`console_pty::Pty`: dropping is the forced end for error paths).
    fn drop(&mut self) {
        // The sink's destructor is foreign code and must not unwind out of this one.
        self.sink.retire();
        if let Some(pty) = self.pty.take() {
            tracing::error!(session = %self.shared.id, "the session worker failed; ending the session");
            *self.shared.pty() = None;
            self.shared.inbox().discard = true;
            self.shared.resume.notify_all();
            let _ = pty.kill();
            let _ = pty.terminate();
            let mut info = self.shared.info();
            info.state = SessionState::Lost;
            info.pid = None;
            info.output_incomplete = true;
        }
        self.shared.input.close();
        {
            let mut inbox = self.shared.inbox();
            inbox.removed = true;
            inbox.calls.clear();
            inbox.new_sink = None;
        }
        self.runtime.worker_done(self.shared.id);
    }
}
