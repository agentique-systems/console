//! The threads of one session: the worker that owns the engine, the PTY reader, and the
//! thread that waits for the child (spec §6.2, §6.4, ADR-022 "Duties of the session worker").
//! The thread model is described in the module documentation of [`super`].

use std::collections::VecDeque;
use std::io::Read;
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
    FailureReason, SessionConfig, SessionCwd, SessionInfo, SessionLimits, SessionSink,
};
use super::verify::{SessionVerification, VerifierSlot};

/// Size of the buffer the PTY reader reads into. Unparsed output can exceed
/// [`SessionLimits::output_budget_bytes`] by at most this much.
pub const READ_CHUNK: usize = 32 * 1024;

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
    /// The reader throws away what it reads (shutdown, or an abandoned terminal).
    pub discard: bool,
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
        }
    }

    // Every critical section of both locks leaves its data consistent (plain assignments and
    // queue operations), so a lock poisoned by a panicking sink is still usable.
    pub(crate) fn inbox(&self) -> MutexGuard<'_, Inbox> {
        self.inbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn info(&self) -> MutexGuard<'_, SessionInfo> {
        self.info.lock().unwrap_or_else(PoisonError::into_inner)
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
/// when the session has been told to end without its output.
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
    shared.inbox().read_end = Some(end);
    shared.wake.notify_one();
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

/// What one pass of the worker has to do, decided under the inbox lock.
#[derive(Default)]
struct Work {
    shutdown: bool,
    remove: bool,
    terminate: Option<bool>,
    exit: Option<ExitStatus>,
    kill_due: bool,
    abandon_due: bool,
    hello_due: bool,
    settle_due: bool,
    resize: Option<(u16, u16)>,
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
            || self.abandon_due
            || self.hello_due
            || self.settle_due
            || self.resize.is_some()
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
    sink: Box<dyn SessionSink>,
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
    /// When a terminal that stays silent after a forced end is given up.
    abandon_at: Option<Instant>,
    /// The output has ended and the engine has been told.
    stream_ended: bool,
    reader_abandoned: bool,
    shutting_down: bool,
    info_changed: bool,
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
    let engine = match engine {
        Ok(engine) => engine,
        Err(error) => {
            // No engine, no document: there is nothing this thread could serve.
            tracing::error!(session = %config.id, error = %error, "engine creation failed");
            let mut sink = sink;
            let info = {
                let mut info = shared.info();
                info.state = SessionState::Failed;
                info.failure = Some(FailureReason::EngineUnavailable);
                info.clone()
            };
            sink.on_state(&info);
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
        abandon_at: None,
        stream_ended: false,
        reader_abandoned: false,
        shutting_down: false,
        info_changed: false,
        stale_engine_deadline: None,
        stale_sink_deadline: None,
    };
    worker.start(&config);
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

    /// Tells the sink the session's current state.
    fn publish(&mut self) {
        self.info_changed = false;
        let info = self.shared.info().clone();
        self.sink.on_state(&info);
    }

    /// `Creating` → `Running` or `Failed` (spec §6.2): starts the program and the session's
    /// other threads.
    fn start(&mut self, config: &SessionConfig) {
        let runtime = Arc::clone(&self.runtime);
        let deps = LaunchDeps {
            pty: runtime.pty.as_ref(),
            login_env: runtime.login_env.as_ref(),
            verifier: runtime.verifier.as_ref(),
            console_version: &runtime.console_version,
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

    /// The engine's deadline, unless it is one that did not move after its tick.
    fn engine_deadline(&self) -> Option<Timestamp> {
        self.engine.next_deadline().filter(|at| Some(*at) != self.stale_engine_deadline)
    }

    /// The sink's deadline, unless it is one that did not move after it was served.
    fn sink_deadline(&self) -> Option<Timestamp> {
        self.sink.next_deadline().filter(|at| Some(*at) != self.stale_sink_deadline)
    }

    /// Blocks until there is something to do and says what. Nothing here polls: without a
    /// deadline the wait has no timeout, and with one it ends at the deadline (M-07).
    fn wait(&mut self) -> Work {
        let shared = Arc::clone(&self.shared);
        let mut inbox = shared.inbox();
        loop {
            let now = Instant::now();
            let now_wall = now_ts();
            let has_output = self.pending_at < self.pending.len() || !inbox.output.is_empty();
            inbox.writer_event = false;
            let work = Work {
                shutdown: inbox.shutdown && !self.shutting_down,
                remove: inbox.remove,
                terminate: inbox.terminate.take(),
                exit: inbox.exit.take(),
                kill_due: self.kill_at.is_some_and(|at| at <= now),
                abandon_due: !has_output && self.abandon_at.is_some_and(|at| at <= now),
                hello_due: self.hello_due.is_some_and(|at| at <= now),
                settle_due: self.settle_at.is_some_and(|at| at <= now),
                resize: match inbox.resize {
                    Some(pending) if pending.due <= now => {
                        inbox.resize = None;
                        Some(pending.size)
                    }
                    _ => None,
                },
                calls: std::mem::take(&mut inbox.calls),
                tick_due: self.engine_deadline().is_some_and(|at| at <= now_wall),
                sink_due: self.sink_deadline().is_some_and(|at| at <= now_wall),
                // A reply is never dropped: while more of them wait than the session allows,
                // parsing waits for the program to read its input.
                parse: has_output && !shared.input.replies_over_limit(),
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
                self.abandon_at.map(until),
                self.hello_due.map(until),
                self.settle_at.map(until),
                self.engine_deadline().map(until_wall),
                self.sink_deadline().map(until_wall),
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
            for call in work.calls {
                call(&mut self.engine);
            }
            if work.tick_due {
                self.tick();
            }
            if work.sink_due {
                self.sink_deadline_passed();
            }
            if work.parse {
                self.parse_turn();
            }
            if work.abandon_due {
                self.abandon_output();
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
        self.sink.on_engine(&mut self.engine, &self.events, now);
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
            self.arm_abandon();
        }
    }

    /// Engine work that is due by time (a synchronized update that timed out, the idle split).
    fn tick(&mut self) {
        let now = now_ts();
        let due = self.engine.next_deadline();
        self.engine.tick(now, &mut self.events);
        self.collect_replies(now);
        self.deliver(now);
        if due.is_some() && self.engine.next_deadline() == due {
            self.stale_engine_deadline = due;
        }
    }

    fn sink_deadline_passed(&mut self) {
        let due = self.sink.next_deadline();
        self.sink.on_deadline(&mut self.engine, now_ts());
        if due.is_some() && self.sink.next_deadline() == due {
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
    /// the reader has reached the end (spec §6.2, `console_pty::Pty::terminate`).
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
        self.arm_abandon();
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
        self.arm_abandon();
    }

    /// (Re)starts the wait for the end of the output after a forced end. Only a terminal that
    /// stays silent for the whole grace is given up, never one that is still being read.
    fn arm_abandon(&mut self) {
        if self.killed && self.child_exit.is_some() && !self.stream_ended {
            self.abandon_at = Some(Instant::now() + self.shared.limits.drain_grace);
        }
    }

    /// The session's processes were ended by force, the child is gone, and the terminal has
    /// still not closed: a process outside the session's containment holds it. The session
    /// ends without the end of its output; the reader keeps emptying the terminal so that the
    /// foreign process never blocks on it.
    fn abandon_output(&mut self) {
        self.abandon_at = None;
        if self.stream_ended {
            return;
        }
        tracing::warn!(
            session = %self.id(),
            "the terminal stayed open after a forced end; ending the session without it"
        );
        self.shared.inbox().discard = true;
        self.shared.resume.notify_all();
        self.reader_abandoned = true;
        self.stream_end(ReadEnd::Abandoned);
    }

    /// The output has ended and all of it has been parsed: the engine closes its blocks
    /// (`session_ended`), and the document is final.
    fn stream_end(&mut self, end: ReadEnd) {
        self.stream_ended = true;
        self.abandon_at = None;
        if end != ReadEnd::Eof {
            self.shared.info().output_incomplete = true;
            self.info_changed = true;
        }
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
    /// parsed to the end (spec §6.2).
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
        let pty = self.pty.take();
        if kill && let Some(pty) = &pty {
            let _ = pty.kill();
            let _ = pty.terminate();
        }
        // The waiter returns when the child has ended, which it has, or is about to.
        if let Some(waiter) = self.waiter.take() {
            let _ = waiter.join();
        }
        // The last reference: the pseudoterminal goes away after its reader has reached the
        // end (`console_pty::Pty` "keep the `Pty` until its reader has returned `Ok(0)`").
        drop(pty);
        // A thread that is blocked on a terminal which a foreign process holds ends when that
        // process lets go: it is counted, never joined. That is the reader of an abandoned
        // terminal, and its writer if it was inside a write (otherwise it has seen the close).
        let threads = [(self.reader.take(), true), (self.writer.take(), writing)];
        for (thread, may_be_blocked) in threads {
            let Some(thread) = thread else { continue };
            if !(self.reader_abandoned && may_be_blocked) {
                let _ = thread.join();
            } else if !thread.is_finished() {
                self.runtime.thread_abandoned();
            }
        }
        self.shared.info().pid = None;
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
    /// The end of the worker thread, also when the sink panicked: nothing of the session may
    /// stay behind, and every later request is refused.
    fn drop(&mut self) {
        if let Some(pty) = self.pty.take() {
            // Only reached by a panic: the regular paths give the pseudoterminal up first.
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
        }
        self.runtime.worker_done(self.shared.id);
    }
}
