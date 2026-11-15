//! Shared by the session test suites: a scripted pseudoterminal, a recording sink, scripted
//! and real verifiers, and small waiting helpers.
//!
//! Nothing here starts a process. The scripted pseudoterminal behaves like the pinned ConPTY
//! where the session depends on it: the output does not end when the child exits, only when
//! the terminal is closed (`terminate`) or the session's processes are ended (`kill`).

#![allow(dead_code)]

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use console_blocks::EngineConfig;
use console_blocks::engine::{
    CommandText, EngineEvent, EventKind, MarkerVerifier, Verification, VerifiedEvent,
    VerifiedMarker,
};
use console_domain::{
    DocumentId, ExecEnv, ExitStatus, LaunchSpec, SessionState, TerminalSessionId, Timestamp,
};
use console_mux::session::{
    EngineAccess, IntegratedLaunch, LoginEnvSource, PtyControl, PtyHost, RuntimeOptions,
    SessionConfig, SessionHandle, SessionInfo, SessionLimits, SessionRuntime, SessionSink,
    SessionVerification, SessionVerifier, SpawnedPty, VerificationLoss, VerifierFactory,
};
use console_platform::procenv::{EnvBlock, EnvError, NameCase};
use console_pty::{PtyError, PtySize, SpawnSpec};

/// The longest any single wait of a test may take. The machine is shared: a step that takes
/// milliseconds can take many seconds while another build runs.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// Waits until `done` returns a value, looking every few milliseconds; panics with `what`
/// after [`PATIENCE`].
pub fn wait_for<T>(what: &str, mut done: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(value) = done() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Waits until `done` is true.
pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    wait_for(what, || done().then_some(()));
}

// ---------------------------------------------------------------------------------------
// The call log
// ---------------------------------------------------------------------------------------

/// One thing that happened, in the order it happened, across the pseudoterminal and the sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// `PtyHost::spawn` was called.
    Spawn,
    /// `PtyControl::resize`.
    PtyResize(u16, u16),
    /// `PtyControl::terminate`.
    Terminate,
    /// `PtyControl::kill`.
    Kill,
    /// `SessionSink::on_engine`, with the engine's size at that moment and the event count.
    Engine { size: (u16, u16), events: usize },
    /// `SessionSink::on_state`.
    State { state: SessionState, size: (u16, u16) },
}

/// The shared, ordered log of [`Entry`]s with the time of each.
#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<(Instant, Entry)>>>);

impl Log {
    pub fn push(&self, entry: Entry) {
        self.0.lock().unwrap().push((Instant::now(), entry));
    }

    pub fn entries(&self) -> Vec<Entry> {
        self.0.lock().unwrap().iter().map(|(_, entry)| entry.clone()).collect()
    }

    pub fn timed(&self) -> Vec<(Instant, Entry)> {
        self.0.lock().unwrap().clone()
    }

    pub fn count(&self, wanted: &Entry) -> usize {
        self.entries().iter().filter(|entry| *entry == wanted).count()
    }
}

// ---------------------------------------------------------------------------------------
// The scripted pseudoterminal
// ---------------------------------------------------------------------------------------

/// How one scripted pseudoterminal behaves.
#[derive(Debug, Clone, Copy)]
pub struct FakeOptions {
    /// Every byte written to the terminal comes back as output, like a terminal that echoes.
    pub echo: bool,
    /// The program ignores the graceful end.
    pub ignore_terminate: bool,
    /// The output does not end after a forced end: a foreign process holds the terminal.
    pub hold_after_kill: bool,
    /// Most bytes one `write` call takes (partial writes).
    pub max_write: usize,
    /// Output chunks the terminal buffers before the program blocks on its next write.
    pub pipe_chunks: usize,
}

impl Default for FakeOptions {
    fn default() -> Self {
        FakeOptions {
            echo: false,
            ignore_terminate: false,
            hold_after_kill: false,
            max_write: usize::MAX,
            pipe_chunks: 1024,
        }
    }
}

struct FakeState {
    /// The program's side of the output pipe; `None` once the output has ended.
    output: Option<SyncSender<io::Result<Vec<u8>>>>,
    written: Vec<u8>,
    gate_open: bool,
    /// Writes that are blocked because the program does not read.
    blocked_writes: usize,
    exit: Option<ExitStatus>,
    closed: bool,
    /// A foreign process holds the terminal open: closing it does not end the output.
    held: bool,
}

struct FakeInner {
    options: FakeOptions,
    state: Mutex<FakeState>,
    changed: Condvar,
    log: Log,
    /// Bytes the session's reader has taken out of the terminal.
    taken: AtomicU64,
}

/// The test's side of one scripted pseudoterminal: it plays the program.
#[derive(Clone)]
pub struct FakePty(Arc<FakeInner>);

impl FakePty {
    /// The program writes `bytes`. Blocks while the terminal's buffer is full, like a
    /// program whose terminal is not read. Returns `false` if the output has ended.
    pub fn emit(&self, bytes: &[u8]) -> bool {
        let Some(output) = self.0.state.lock().unwrap().output.clone() else { return false };
        output.send(Ok(bytes.to_vec())).is_ok()
    }

    /// Reading the terminal fails from here on.
    pub fn fail_reads(&self) {
        if let Some(output) = self.0.state.lock().unwrap().output.take() {
            let _ = output.send(Err(io::Error::other("scripted read failure")));
        }
    }

    /// The program exits by itself. As with ConPTY, the output does not end by that.
    pub fn exit(&self, status: ExitStatus) {
        self.0.state.lock().unwrap().exit.get_or_insert(status);
        self.0.changed.notify_all();
    }

    /// Something else keeps the terminal open from now on: closing it does not end the
    /// output until [`release`](Self::release).
    pub fn hold(&self) {
        self.0.state.lock().unwrap().held = true;
    }

    /// Whatever kept the terminal open lets go.
    pub fn release(&self) {
        let mut state = self.0.state.lock().unwrap();
        state.held = false;
        state.output = None;
        state.closed = true;
        drop(state);
        self.0.changed.notify_all();
    }

    /// Everything written to the terminal so far.
    pub fn written(&self) -> Vec<u8> {
        self.0.state.lock().unwrap().written.clone()
    }

    /// Waits until `len` bytes have been written and returns all of them.
    pub fn wait_written(&self, len: usize) -> Vec<u8> {
        let deadline = Instant::now() + PATIENCE;
        let mut state = self.0.state.lock().unwrap();
        while state.written.len() < len {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "only {} of {len} bytes were written", state.written.len());
            state = self.0.changed.wait_timeout(state, left).unwrap().0;
        }
        state.written.clone()
    }

    /// The program stops reading its input: writes block.
    pub fn close_gate(&self) {
        self.0.state.lock().unwrap().gate_open = false;
    }

    /// Waits until a write is blocked because the program does not read.
    pub fn wait_blocked_write(&self) {
        wait_until("a blocked write", || self.0.state.lock().unwrap().blocked_writes > 0);
    }

    /// The program reads its input again.
    pub fn open_gate(&self) {
        self.0.state.lock().unwrap().gate_open = true;
        self.0.changed.notify_all();
    }

    /// Bytes the session has read from the terminal.
    pub fn taken(&self) -> u64 {
        self.0.taken.load(Ordering::SeqCst)
    }

    /// How the program ended, if it has.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        self.0.state.lock().unwrap().exit
    }
}

struct FakeControl(Arc<FakeInner>);

impl FakeControl {
    /// Ends the output and fails every write from here on.
    fn close(state: &mut FakeState) {
        state.output = None;
        state.closed = true;
    }
}

impl PtyControl for FakeControl {
    fn pid(&self) -> u32 {
        4242
    }

    fn resize(&self, size: PtySize) -> Result<(), PtyError> {
        if self.0.state.lock().unwrap().closed {
            return Err(PtyError::Closed);
        }
        self.0.log.push(Entry::PtyResize(size.cols, size.rows));
        Ok(())
    }

    fn terminate(&self) -> Result<(), PtyError> {
        self.0.log.push(Entry::Terminate);
        let mut state = self.0.state.lock().unwrap();
        // A program that has exited cannot ignore anything: the terminal closes.
        if state.exit.is_some() || !self.0.options.ignore_terminate {
            state.exit.get_or_insert(ExitStatus::Signaled(1));
            if !state.held {
                FakeControl::close(&mut state);
            }
        }
        drop(state);
        self.0.changed.notify_all();
        Ok(())
    }

    fn kill(&self) -> Result<(), PtyError> {
        self.0.log.push(Entry::Kill);
        let mut state = self.0.state.lock().unwrap();
        state.exit.get_or_insert(ExitStatus::Signaled(9));
        if self.0.options.hold_after_kill {
            state.held = true;
        } else {
            FakeControl::close(&mut state);
        }
        drop(state);
        self.0.changed.notify_all();
        Ok(())
    }

    fn wait(&self, timeout: Duration) -> Result<Option<ExitStatus>, PtyError> {
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self.0.state.lock().unwrap();
        loop {
            if state.exit.is_some() {
                return Ok(state.exit);
            }
            state = match deadline {
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    self.0.changed.wait_timeout(state, left).unwrap().0
                }
                None => self.0.changed.wait(state).unwrap(),
            };
        }
    }

    /// The program while it runs, and whatever holds the terminal after it.
    fn process_count(&self) -> Result<Option<u32>, PtyError> {
        let state = self.0.state.lock().unwrap();
        Ok(Some(u32::from(state.exit.is_none()) + u32::from(state.held)))
    }
}

struct FakeReader {
    inner: Arc<FakeInner>,
    output: Receiver<io::Result<Vec<u8>>>,
    left: Vec<u8>,
    at: usize,
}

impl Read for FakeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at == self.left.len() {
            match self.output.recv() {
                Ok(Ok(bytes)) => {
                    self.left = bytes;
                    self.at = 0;
                }
                Ok(Err(error)) => return Err(error),
                // Every sender is gone: the end of the output, for good.
                Err(mpsc::RecvError) => return Ok(0),
            }
        }
        let n = buf.len().min(self.left.len() - self.at);
        buf[..n].copy_from_slice(&self.left[self.at..self.at + n]);
        self.at += n;
        self.inner.taken.fetch_add(n as u64, Ordering::SeqCst);
        Ok(n)
    }
}

struct FakeWriter(Arc<FakeInner>);

impl Write for FakeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self.0.state.lock().unwrap();
        if !state.gate_open && !state.closed {
            state.blocked_writes += 1;
            while !state.gate_open && !state.closed {
                state = self.0.changed.wait(state).unwrap();
            }
            state.blocked_writes -= 1;
        }
        if state.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let n = buf.len().min(self.0.options.max_write);
        state.written.extend_from_slice(&buf[..n]);
        let echo = self.0.options.echo.then(|| state.output.clone()).flatten();
        drop(state);
        self.0.changed.notify_all();
        if let Some(output) = echo {
            let _ = output.send(Ok(buf[..n].to_vec()));
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What the next `spawn` of a [`FakeHost`] does.
#[derive(Debug, Clone, Copy)]
pub enum SpawnOutcome {
    /// Starts a scripted pseudoterminal.
    Start(FakeOptions),
    /// "Access denied": a file's permissions, or security software that refuses a launch.
    Denied,
    /// The program does not exist.
    NotFound,
}

struct HostState {
    script: VecDeque<SpawnOutcome>,
    specs: Vec<SpawnSpec>,
    ptys: Vec<FakePty>,
}

/// A [`PtyHost`] that follows a script and records every spawn request.
#[derive(Clone)]
pub struct FakeHost {
    state: Arc<Mutex<HostState>>,
    default: FakeOptions,
    pub log: Log,
}

impl FakeHost {
    /// A host whose spawns succeed with `default` unless the script says otherwise.
    pub fn new(default: FakeOptions) -> FakeHost {
        FakeHost {
            state: Arc::new(Mutex::new(HostState {
                script: VecDeque::new(),
                specs: Vec::new(),
                ptys: Vec::new(),
            })),
            default,
            log: Log::default(),
        }
    }

    /// Scripts the next spawns, in order.
    pub fn script(&self, outcomes: impl IntoIterator<Item = SpawnOutcome>) {
        self.state.lock().unwrap().script.extend(outcomes);
    }

    /// Every spawn request so far.
    pub fn specs(&self) -> Vec<SpawnSpec> {
        self.state.lock().unwrap().specs.clone()
    }

    /// The `index`-th pseudoterminal that was started; waits for it.
    pub fn pty(&self, index: usize) -> FakePty {
        wait_for("the pseudoterminal to be started", || {
            self.state.lock().unwrap().ptys.get(index).cloned()
        })
    }
}

impl PtyHost for FakeHost {
    fn spawn(&self, spec: &SpawnSpec) -> Result<SpawnedPty, PtyError> {
        self.log.push(Entry::Spawn);
        let mut state = self.state.lock().unwrap();
        state.specs.push(spec.clone());
        let options = match state.script.pop_front().unwrap_or(SpawnOutcome::Start(self.default)) {
            SpawnOutcome::Start(options) => options,
            SpawnOutcome::Denied => {
                return Err(PtyError::AccessDenied(PathBuf::from(&spec.program)));
            }
            SpawnOutcome::NotFound => {
                return Err(PtyError::ProgramNotFound(PathBuf::from(&spec.program)));
            }
        };
        let (sender, receiver) = mpsc::sync_channel(options.pipe_chunks);
        let inner = Arc::new(FakeInner {
            options,
            state: Mutex::new(FakeState {
                output: Some(sender),
                written: Vec::new(),
                gate_open: true,
                blocked_writes: 0,
                exit: None,
                closed: false,
                held: false,
            }),
            changed: Condvar::new(),
            log: self.log.clone(),
            taken: AtomicU64::new(0),
        });
        state.ptys.push(FakePty(Arc::clone(&inner)));
        Ok(SpawnedPty {
            control: Arc::new(FakeControl(Arc::clone(&inner))),
            reader: Box::new(FakeReader {
                inner: Arc::clone(&inner),
                output: receiver,
                left: Vec::new(),
                at: 0,
            }),
            writer: Box::new(FakeWriter(inner)),
        })
    }
}

// ---------------------------------------------------------------------------------------
// Environment and verifiers
// ---------------------------------------------------------------------------------------

/// A login environment that is the same at every spawn.
pub struct FixedEnv(pub EnvBlock);

impl LoginEnvSource for FixedEnv {
    fn current(&self) -> Result<EnvBlock, EnvError> {
        Ok(self.0.clone())
    }
}

/// A small login environment with the platform's comparison rule.
pub fn small_env(vars: &[(&str, &str)]) -> EnvBlock {
    let mut block = EnvBlock::new(NameCase::NATIVE);
    for (name, value) in vars {
        block.set(*name, *value);
    }
    block
}

/// What a [`ScriptedFactory`] saw and what its verifiers did.
pub struct VerifierRecord {
    /// Process ids of the integrated launches the factory was asked about.
    pub launches: Mutex<Vec<u32>>,
    /// Payloads the verifiers were asked to check (the tests' own, never a secret).
    pub payloads: Mutex<Vec<String>>,
    /// Where the scripted channel stands.
    pub state: Mutex<SessionVerification>,
    /// The session said that the shell is gone.
    pub shell_exited: AtomicBool,
    /// Payloads seen after that.
    pub after_exit: AtomicUsize,
}

impl Default for VerifierRecord {
    fn default() -> Self {
        VerifierRecord {
            launches: Mutex::default(),
            payloads: Mutex::default(),
            state: Mutex::new(SessionVerification::Pending),
            shell_exited: AtomicBool::new(false),
            after_exit: AtomicUsize::new(0),
        }
    }
}

/// A verifier that reads its verdict from the payload itself: `ok;P`, `ok;I`, `ok;X;<text>`,
/// `ok;E;<code>`, `ok;W;<path>` are verified markers (the first one stands in for the
/// shell's hello), `poison` is a second hello, and anything else is rejected. It follows the
/// rules of the real one for the exit of the shell and for the start-up deadline.
pub struct ScriptedVerifier(Arc<VerifierRecord>);

impl MarkerVerifier for ScriptedVerifier {
    fn verify(&mut self, payload: &str) -> Verification {
        self.0.payloads.lock().unwrap().push(payload.to_owned());
        let mut state = self.0.state.lock().unwrap();
        if let SessionVerification::Lost(reason) = *state {
            return Verification::Poisoned(reason);
        }
        if self.0.shell_exited.load(Ordering::SeqCst) {
            self.0.after_exit.fetch_add(1, Ordering::SeqCst);
            return Verification::Poisoned(VerificationLoss::Revoked);
        }
        if payload == "poison" {
            *state = SessionVerification::Lost(VerificationLoss::ConflictingHello);
            return Verification::Poisoned(VerificationLoss::ConflictingHello);
        }
        let mut fields = payload.split(';');
        if fields.next() != Some("ok") {
            return Verification::Rejected;
        }
        let event = match (fields.next(), fields.next()) {
            (Some("P"), _) => VerifiedEvent::PromptStart,
            (Some("I"), _) => VerifiedEvent::InputStart { prompt_level: false },
            (Some("X"), text) => VerifiedEvent::OutputStart {
                command: text.map(|text| CommandText { text: text.to_owned(), truncated: false }),
            },
            (Some("E"), code) => {
                VerifiedEvent::CommandEnd { exit: code.and_then(|code| code.parse().ok()) }
            }
            (Some("W"), Some(path)) => VerifiedEvent::Cwd(path.to_owned()),
            _ => return Verification::Rejected,
        };
        *state = SessionVerification::Verified;
        Verification::Verified(VerifiedMarker { aid: Some("1".to_owned()), event })
    }
}

impl SessionVerifier for ScriptedVerifier {
    fn state(&self) -> SessionVerification {
        *self.0.state.lock().unwrap()
    }

    fn shell_exited(&mut self) {
        self.0.shell_exited.store(true, Ordering::SeqCst);
        let mut state = self.0.state.lock().unwrap();
        *state = match *state {
            SessionVerification::Verified => SessionVerification::Ended,
            SessionVerification::Pending => SessionVerification::Lost(VerificationLoss::Revoked),
            ended_or_lost => ended_or_lost,
        };
    }

    fn startup_deadline_passed(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        if *state == SessionVerification::Pending {
            *state = SessionVerification::Lost(VerificationLoss::Revoked);
        }
    }
}

/// Makes [`ScriptedVerifier`]s and records what it was asked.
#[derive(Clone, Default)]
pub struct ScriptedFactory(pub Arc<VerifierRecord>);

impl VerifierFactory for ScriptedFactory {
    fn verifier(&self, launch: IntegratedLaunch) -> Box<dyn SessionVerifier> {
        self.0.launches.lock().unwrap().push(launch.pid);
        Box::new(ScriptedVerifier(Arc::clone(&self.0)))
    }
}

// ---------------------------------------------------------------------------------------
// The recording sink
// ---------------------------------------------------------------------------------------

/// Called from `on_engine`, on the session's worker thread.
pub type EngineHook = Box<dyn FnMut(&mut dyn EngineAccess, &[EngineEvent]) + Send>;

#[derive(Default)]
struct SinkState {
    infos: Vec<SessionInfo>,
    events: Vec<EventKind>,
    engine_calls: u64,
    /// What each `on_attach` call was given: the state, and the document's rows.
    attached: Vec<(SessionInfo, Vec<String>)>,
    pressure_calls: u64,
}

/// What a [`TestSink`] recorded, for the test's thread.
#[derive(Clone, Default)]
pub struct Recorder {
    state: Arc<(Mutex<SinkState>, Condvar)>,
}

impl Recorder {
    /// Every `on_state` snapshot so far.
    pub fn infos(&self) -> Vec<SessionInfo> {
        self.state.0.lock().unwrap().infos.clone()
    }

    /// The session states in the order they were reported, without repeats.
    pub fn states(&self) -> Vec<SessionState> {
        let mut states: Vec<SessionState> = self.infos().iter().map(|info| info.state).collect();
        states.dedup();
        states
    }

    /// Every engine event so far.
    pub fn events(&self) -> Vec<EventKind> {
        self.state.0.lock().unwrap().events.clone()
    }

    /// The reasons of the `VerificationLost` events so far, in order.
    pub fn losses(&self) -> Vec<VerificationLoss> {
        self.events()
            .into_iter()
            .filter_map(|kind| match kind {
                EventKind::VerificationLost { reason } => Some(reason),
                _ => None,
            })
            .collect()
    }

    /// What every `on_attach` call was given: the state, and the rows of the document.
    pub fn attached(&self) -> Vec<(SessionInfo, Vec<String>)> {
        self.state.0.lock().unwrap().attached.clone()
    }

    /// Number of `on_memory_pressure` calls so far.
    pub fn pressure_calls(&self) -> u64 {
        self.state.0.lock().unwrap().pressure_calls
    }

    /// Number of `on_engine` calls so far.
    pub fn engine_calls(&self) -> u64 {
        self.state.0.lock().unwrap().engine_calls
    }

    /// Waits for a reported snapshot that satisfies `wanted` and returns the first one.
    pub fn wait_info(&self, what: &str, wanted: impl Fn(&SessionInfo) -> bool) -> SessionInfo {
        let deadline = Instant::now() + PATIENCE;
        let mut state = self.state.0.lock().unwrap();
        loop {
            if let Some(info) = state.infos.iter().find(|info| wanted(info)) {
                return info.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "timed out waiting for {what}; reported: {:?}",
                state.infos.iter().map(|info| (info.state, info.failure)).collect::<Vec<_>>()
            );
            state = self.state.1.wait_timeout(state, left).unwrap().0;
        }
    }

    /// Waits for the session to report `state`.
    pub fn wait_state(&self, wanted: SessionState) -> SessionInfo {
        self.wait_info(&format!("{wanted:?}"), |info| info.state == wanted)
    }

    /// Waits for the session to report any state that satisfies `wanted`.
    pub fn wait_state_where(
        &self,
        what: &str,
        wanted: impl Fn(SessionState) -> bool,
    ) -> SessionInfo {
        self.wait_info(what, |info| wanted(info.state))
    }
}

/// Called from `on_memory_pressure` with the engine, what the document holds, and the ceiling.
pub type PressureHook = Box<dyn FnMut(&mut dyn EngineAccess, usize, usize) + Send>;

/// A sink that records everything, in the shared [`Log`] and in a [`Recorder`].
pub struct TestSink {
    recorder: Recorder,
    log: Log,
    hook: Option<EngineHook>,
    pressure: Option<PressureHook>,
}

impl TestSink {
    pub fn new(log: &Log) -> (TestSink, Recorder) {
        let recorder = Recorder::default();
        let sink =
            TestSink { recorder: recorder.clone(), log: log.clone(), hook: None, pressure: None };
        (sink, recorder)
    }

    /// Runs `hook` in every `on_engine` call, after the call was recorded.
    pub fn with_hook(mut self, hook: EngineHook) -> TestSink {
        self.hook = Some(hook);
        self
    }

    /// Runs `hook` when the session asks the sink to make room.
    pub fn with_pressure_hook(mut self, hook: PressureHook) -> TestSink {
        self.pressure = Some(hook);
        self
    }
}

/// The text of every row of every block of `engine`, in document order.
pub fn rows_of(engine: &mut dyn EngineAccess) -> Vec<String> {
    let cols = engine.size().0;
    let blocks: Vec<_> = engine.document().blocks().map(|block| block.envelope.id).collect();
    let mut rows = Vec::new();
    for block in blocks {
        let count = engine.row_count(block, cols).unwrap_or(0);
        let mut first = 0;
        while first < count {
            let page = engine.rows(block, cols, first, 4096).unwrap_or_default();
            if page.is_empty() {
                break;
            }
            first += page.len() as u64;
            rows.extend(page.into_iter().map(|row| row.text));
        }
    }
    rows
}

impl SessionSink for TestSink {
    fn on_engine(&mut self, engine: &mut dyn EngineAccess, events: &[EngineEvent], _: Timestamp) {
        self.log.push(Entry::Engine { size: engine.size(), events: events.len() });
        {
            let mut state = self.recorder.state.0.lock().unwrap();
            state.engine_calls += 1;
            state.events.extend(events.iter().map(|event| event.kind.clone()));
        }
        self.recorder.state.1.notify_all();
        if let Some(hook) = &mut self.hook {
            hook(engine, events);
        }
    }

    fn on_state(&mut self, info: &SessionInfo) {
        self.log.push(Entry::State { state: info.state, size: info.size });
        self.recorder.state.0.lock().unwrap().infos.push(info.clone());
        self.recorder.state.1.notify_all();
    }

    fn on_attach(&mut self, engine: &mut dyn EngineAccess, info: &SessionInfo, _: Timestamp) {
        let rows = rows_of(engine);
        self.recorder.state.0.lock().unwrap().attached.push((info.clone(), rows));
        self.on_state(info);
    }

    fn on_memory_pressure(&mut self, engine: &mut dyn EngineAccess, used: usize, budget: usize) {
        self.recorder.state.0.lock().unwrap().pressure_calls += 1;
        if let Some(hook) = &mut self.pressure {
            hook(engine, used, budget);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------------------

/// An absolute path for a program that only a scripted pseudoterminal will ever "start".
pub fn fake_program(name: &str) -> String {
    std::env::temp_dir().join("console-mux-fake").join(name).to_string_lossy().into_owned()
}

/// A configuration for `program` with `args`, an 80x24 terminal, and default limits.
pub fn config(program: &str, args: &[&str], integration_dir: PathBuf) -> SessionConfig {
    SessionConfig {
        id: TerminalSessionId::new(),
        document: DocumentId::new(),
        launch: LaunchSpec {
            env: ExecEnv::Host,
            program: program.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: None,
            env_overrides: Vec::new(),
        },
        size: (80, 24),
        integration_dir,
        limits: SessionLimits::default(),
        engine: EngineConfig::default(),
    }
}

/// A runtime over a scripted pseudoterminal host.
pub fn fake_runtime(
    host: &FakeHost,
    env: EnvBlock,
    verifier: Arc<dyn VerifierFactory>,
) -> SessionRuntime {
    let mut options =
        RuntimeOptions::new(Arc::new(host.clone()), Arc::new(FixedEnv(env)), verifier);
    options.parse_permits = 1;
    SessionRuntime::new(options)
}

/// Runs `call` on the session's worker with the engine and returns its result.
pub fn query<R: Send + 'static>(
    session: &SessionHandle,
    call: impl FnOnce(&mut dyn EngineAccess) -> R + Send + 'static,
) -> R {
    let (sender, receiver) = mpsc::channel();
    session
        .with_engine(Box::new(move |engine| {
            let _ = sender.send(call(engine));
        }))
        .expect("the session takes engine calls");
    receiver.recv_timeout(PATIENCE).expect("the worker ran the call")
}

/// The text of every row of every block, in document order, at the engine's width.
pub fn all_rows(session: &SessionHandle) -> Vec<String> {
    query(session, rows_of)
}

/// Waits until some row of the session's document satisfies `wanted`.
pub fn wait_for_row(session: &SessionHandle, what: &str, wanted: impl Fn(&str) -> bool) {
    wait_until(what, || all_rows(session).iter().any(|row| wanted(row)));
}
