//! One live session of the suite (spec §14.3 Spike A): a real shell started by the session
//! runtime the way the daemon starts it, in a hermetic home, with a tee on the pseudoterminal,
//! event-driven waits under one deadline, and the proof that nothing it started is left alive.
//!
//! # How a session is started and ended
//!
//! * [`Live::start`] builds a [`SessionRuntime`] over the chosen pseudoterminal backend
//!   ([`Build`]), the product's own verifier ([`ShellAuth`]), and a login environment made
//!   from this process's with the user directories moved into a temporary home
//!   ([`hermetic_env`]). The launch is the detected profile's, unchanged; the runtime injects
//!   the integration through `console_shell::plan_injection` (ADR-008 Amendment B).
//! * Integration is turned off for a session by giving the runtime an integration directory
//!   that is not absolute: `plan_injection` then plans no integration and the runtime starts
//!   the program exactly as the launch specification says (`LaunchPath::Plain(NotAvailable)`).
//!   The runtime has no other switch for it yet (reported by WP M1-21).
//! * [`Live::finish`] ends the session through the runtime (the forced end: the session's Job
//!   Object on Windows, its process group elsewhere), shuts the runtime down, and proves
//!   through the handle taken right after the spawn that the started program is gone, and
//!   through the runtime that its containment was empty at the end. Dropping a `Live` without
//!   `finish` shuts the runtime down too.
//!
//! Nothing here looks up a process by name or walks the process table. The only process
//! handle opened is the one of the program the runtime has just started, opened while the
//! pseudoterminal still holds its own handle, so the process id cannot have been reused.

use std::fmt::Write as _;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use console_blocks::EngineConfig;
use console_blocks::engine::{EngineEvent, EventKind};
use console_domain::{DocumentId, EnvPath, SessionState, TerminalSessionId, Timestamp};
use console_mux::session::{
    ClientId, EngineAccess, IntegrationLevel, LaunchPath, LoginEnvSource, NativePty, PtyHost,
    RuntimeOptions, SessionConfig, SessionHandle, SessionInfo, SessionLimits, SessionRuntime,
    SessionSink, SessionStats, ShellAuth, SpawnedPty, spawn_session,
};
use console_platform::procenv::{EnvBlock, EnvError};
use console_platform::process::ProcessHandle;
use console_pty::{PtyBackend, PtyError, SpawnSpec};

use console_shell::TOKEN_ENV;

use super::shells::Found;
use super::stream;
use super::view::{self, DocView};
use crate::os;

/// The one client of the suite: it types, has the focus, and resizes.
pub const CLIENT: ClientId = ClientId(1);

/// Most raw output bytes the tee keeps; no case comes near it.
const TEE_LIMIT: usize = 16 * 1024 * 1024;

/// The variables a session must not inherit from the process that runs the suite, because
/// they would make a shell behave differently from a fresh login, or override a machine
/// setting the rows are meant to prove behaviour under.
///
/// `PSExecutionPolicyPreference` is the process-scope PowerShell execution policy: the agent
/// harness of this machine sets it to `Bypass`, and a PowerShell started with it would pass
/// where the person's own terminal might not (COMMON.md, lead 2026-11-15). Without it every
/// PowerShell row runs under the machine's real policy.
pub const STRIPPED_ENV: &[&str] = &[
    "PSExecutionPolicyPreference",
    "PSModulePath",
    "PROMPT",
    "PROMPT_COMMAND",
    "PS1",
    "PS0",
    "PS2",
    "HISTCONTROL",
    "HISTIGNORE",
    "HISTFILE",
    "MSYSTEM",
    "SHLVL",
    "ENV",
    "BASH_ENV",
    "LESS",
    "LESSOPEN",
    "PAGER",
    "VIMINIT",
    "EXINIT",
    "MYVIMRC",
    "INPUTRC",
    "ZDOTDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_DATA_DIRS",
];

/// A pseudoterminal backend of the matrix (spec §14.2: "for Windows, per ConPTY build").
#[derive(Debug, Clone)]
pub struct Build {
    /// `pinned`, `inbox`, or `posix`.
    pub name: &'static str,
    /// The backend, or why it is not there (the text of a `SKIP` row).
    pub backend: Result<PtyBackend, String>,
}

impl Build {
    /// The builds of this platform, in the order of the matrix: on Windows the pinned ConPTY
    /// pair (`PtyBackend::native_default`) and the in-box ConPTY (`PtyBackend::os_builtin`,
    /// which is degraded); elsewhere the POSIX pseudoterminal.
    pub fn all() -> Vec<Build> {
        let native = PtyBackend::native_default();
        let builtin = PtyBackend::os_builtin();
        let degraded = builtin.as_ref().is_ok_and(PtyBackend::is_degraded);
        if degraded {
            vec![
                Build {
                    name: "pinned",
                    backend: native.map_err(|error| format!("not installed: {error}")),
                },
                Build {
                    name: "inbox",
                    backend: builtin.map_err(|error| format!("not available: {error}")),
                },
            ]
        } else {
            vec![Build {
                name: "posix",
                backend: native.map_err(|error| format!("not available: {error}")),
            }]
        }
    }

    /// The build named `name`.
    pub fn by_name(name: &str) -> Option<Build> {
        Build::all().into_iter().find(|build| build.name == name)
    }

    /// One line for the result document.
    pub fn describe(&self) -> String {
        match &self.backend {
            Ok(backend) => {
                format!("{}: {backend:?} (degraded: {})", self.name, backend.is_degraded())
            }
            Err(reason) => format!("{}: {reason}", self.name),
        }
    }
}

/// The login environment of the suite's sessions: this process's, without
/// [`STRIPPED_ENV`], with the user directories moved into `home`.
pub fn hermetic_env(home: &Path) -> EnvBlock {
    let mut env = EnvBlock::from_process();
    for name in STRIPPED_ENV {
        env.remove(name);
    }
    let app_data = home.join("AppData");
    env.set("USERPROFILE", home);
    env.set("HOME", home);
    env.set("APPDATA", app_data.join("Roaming"));
    env.set("LOCALAPPDATA", app_data.join("Local"));
    env.set("POWERSHELL_UPDATECHECK", "Off");
    env.set("POWERSHELL_TELEMETRY_OPTOUT", "1");
    env
}

struct FixedEnv(EnvBlock);

impl LoginEnvSource for FixedEnv {
    fn current(&self) -> Result<EnvBlock, EnvError> {
        Ok(self.0.clone())
    }
}

/// What the suite knows about the program the runtime started.
struct Started {
    pid: u32,
    /// Opened right after the spawn, while the pseudoterminal holds its own handle.
    handle: Option<ProcessHandle>,
    /// Whether the handle's process runs the program and was created after the spawn began.
    identity: Result<(), String>,
}

#[derive(Default)]
struct TapState {
    started: Vec<Started>,
    /// Spawns the operating system refused with "access denied" (program, nothing else).
    refused: Vec<String>,
    /// Environments of the spawns: variable names only, never a value.
    env_names: Vec<Vec<String>>,
    /// The start-up tokens the spawns carried (ADR-008), kept only to be taken out of the
    /// stream before anything reads it ([`Live::stream`]). Never printed or logged.
    tokens: Vec<Vec<u8>>,
}

/// The pseudoterminal host of the suite: the platform's, with a tee on the output and a note
/// of every program it started.
#[derive(Clone)]
struct Tap {
    pty: NativePty,
    state: Arc<Mutex<TapState>>,
    tee: Arc<Mutex<Vec<u8>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PtyHost for Tap {
    fn spawn(&self, spec: &SpawnSpec) -> Result<SpawnedPty, PtyError> {
        let names: Vec<String> =
            spec.env.iter().map(|(name, _)| name.to_string_lossy().into_owned()).collect();
        let tokens: Vec<Vec<u8>> = spec
            .env
            .iter()
            .filter(|(name, _)| name.to_string_lossy().eq_ignore_ascii_case(TOKEN_ENV))
            .map(|(_, value)| value.to_string_lossy().into_owned().into_bytes())
            .filter(|token| !token.is_empty())
            .collect();
        {
            let mut state = lock(&self.state);
            state.env_names.push(names);
            state.tokens.extend(tokens);
        }
        let stamp = os::Stamp::now();
        let spawned = match self.pty.spawn(spec) {
            Ok(spawned) => spawned,
            Err(error) => {
                if matches!(error, PtyError::AccessDenied(_)) {
                    lock(&self.state).refused.push(spec.program.to_string_lossy().into_owned());
                }
                return Err(error);
            }
        };
        let pid = spawned.control.pid();
        // The pseudoterminal holds the child's handle, so `pid` still names that child.
        let (handle, identity) = match ProcessHandle::open(pid) {
            Ok(Some(handle)) => {
                let identity = if os::HAS_PROCESS_HANDLES {
                    os::prove_identity(&handle, Path::new(&spec.program), stamp)
                        .map_err(|error| format!("{error:#}"))
                } else {
                    Err("this platform cannot read a pinned process's image".to_owned())
                };
                (Some(handle), identity)
            }
            Ok(None) => (None, Err("the child had already exited".to_owned())),
            Err(error) => (None, Err(format!("cannot open the child: {error}"))),
        };
        lock(&self.state).started.push(Started { pid, handle, identity });
        let reader = Tee { inner: spawned.reader, tee: Arc::clone(&self.tee) };
        Ok(SpawnedPty {
            control: spawned.control,
            reader: Box::new(reader),
            writer: spawned.writer,
        })
    }
}

struct Tee {
    inner: Box<dyn Read + Send>,
    tee: Arc<Mutex<Vec<u8>>>,
}

impl Read for Tee {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        let mut tee = lock(&self.tee);
        let room = TEE_LIMIT.saturating_sub(tee.len());
        tee.extend_from_slice(&buf[..read.min(room)]);
        Ok(read)
    }
}

/// A change counter that waiters sleep on: bumped by every sink call.
#[derive(Default)]
struct Signal {
    generation: Mutex<u64>,
    changed: Condvar,
}

impl Signal {
    fn bump(&self) {
        *lock(&self.generation) += 1;
        self.changed.notify_all();
    }

    fn current(&self) -> u64 {
        *lock(&self.generation)
    }

    /// Waits until the counter is not `seen` any more, or until `until`.
    fn wait_past(&self, seen: u64, until: Instant) {
        let mut generation = lock(&self.generation);
        while *generation == seen {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            generation = self
                .changed
                .wait_timeout(generation, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// What the sink saw, for the test's thread.
#[derive(Default)]
struct SinkLog {
    /// Every engine event but the row-change hints, in order.
    events: Vec<EventKind>,
    /// Every reported state, in order.
    infos: Vec<SessionInfo>,
}

struct Sink {
    log: Arc<Mutex<SinkLog>>,
    changed: Arc<Signal>,
}

impl SessionSink for Sink {
    fn on_engine(&mut self, _: &mut dyn EngineAccess, events: &[EngineEvent], _: Timestamp) {
        {
            let mut log = lock(&self.log);
            log.events.extend(
                events
                    .iter()
                    .filter(|event| {
                        !matches!(
                            event.kind,
                            EventKind::RowsChanged { .. } | EventKind::AltScreenRowsChanged { .. }
                        )
                    })
                    .map(|event| event.kind.clone()),
            );
        }
        self.changed.bump();
    }

    fn on_state(&mut self, info: &SessionInfo) {
        lock(&self.log).infos.push(info.clone());
        self.changed.bump();
    }
}

/// Why a session did not start.
#[derive(Debug)]
pub enum StartError {
    /// The operating system refused the launch with "access denied" (security software can
    /// cause this). The text names the program and what the session reported.
    Refused(String),
    /// Anything else.
    Failed(String),
}

/// How a session is set up.
#[derive(Debug, Clone)]
pub struct Options {
    /// With shell integration.
    pub integrated: bool,
    /// Initial size as `(cols, rows)`.
    pub size: (u16, u16),
    /// The row's time limit; every wait ends by it.
    pub limit: Duration,
}

/// One live session.
pub struct Live {
    runtime: Option<SessionRuntime>,
    /// The session.
    pub session: SessionHandle,
    tap: Tap,
    log: Arc<Mutex<SinkLog>>,
    changed: Arc<Signal>,
    home: Option<tempfile::TempDir>,
    deadline: Instant,
    started_at: Instant,
}

/// A failed wait: what was waited for, and that the row's time limit ran out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeout(pub String);

impl std::fmt::Display for Timeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "timed out (row limit) waiting for {}", self.0)
    }
}

impl std::error::Error for Timeout {}

impl Live {
    /// Starts `found` on `backend` in a fresh hermetic home. Returns once the session has left
    /// `Creating`.
    pub fn start(
        backend: &PtyBackend,
        found: &Found,
        options: &Options,
    ) -> Result<Live, StartError> {
        let started_at = Instant::now();
        let deadline = started_at + options.limit;
        let home = tempfile::Builder::new()
            .prefix("spa-")
            .tempdir()
            .map_err(|error| StartError::Failed(format!("temp home: {error}")))?;
        for dir in [
            "Documents/PowerShell",
            "Documents/WindowsPowerShell",
            "AppData/Roaming",
            "AppData/Local",
            "work",
        ] {
            std::fs::create_dir_all(home.path().join(dir))
                .map_err(|error| StartError::Failed(format!("home layout: {error}")))?;
        }
        let changed = Arc::new(Signal::default());
        let tap = Tap {
            pty: NativePty::new(backend.clone()),
            state: Arc::default(),
            tee: Arc::default(),
        };
        let mut runtime_options = RuntimeOptions::new(
            Arc::new(tap.clone()),
            Arc::new(FixedEnv(hermetic_env(home.path()))),
            Arc::new(ShellAuth),
        );
        runtime_options.parse_permits = 1;
        let runtime = SessionRuntime::new(runtime_options);
        let mut launch = found.launch.clone();
        launch.cwd = Some(EnvPath::Host(home.path().join("work")));
        let integration_dir = if options.integrated {
            home.path().join("integration")
        } else {
            // Not absolute: `plan_injection` plans no integration (see the module docs).
            PathBuf::from("integration-disabled")
        };
        let config = SessionConfig {
            id: TerminalSessionId::new(),
            document: DocumentId::new(),
            launch,
            size: options.size,
            integration_dir,
            limits: SessionLimits::default(),
            engine: EngineConfig::default(),
        };
        let log: Arc<Mutex<SinkLog>> = Arc::default();
        let sink = Sink { log: Arc::clone(&log), changed: Arc::clone(&changed) };
        let session = match spawn_session(config, Box::new(sink), &runtime) {
            Ok(session) => session,
            Err(error) => {
                runtime.shutdown();
                return Err(StartError::Failed(format!("spawn_session: {error}")));
            }
        };
        let mut live = Live {
            runtime: Some(runtime),
            session,
            tap,
            log,
            changed,
            home: Some(home),
            deadline,
            started_at,
        };
        let info = live
            .wait_info("the session to leave Creating", |info| info.state != SessionState::Creating)
            .map_err(|error| StartError::Failed(error.to_string()))?;
        let refused = lock(&live.tap.state).refused.clone();
        let denied = matches!(
            info.launch,
            Some(LaunchPath::Plain(console_mux::session::PlainReason::AccessDenied))
        ) || info.failure == Some(console_mux::session::FailureReason::AccessDenied);
        if denied || !refused.is_empty() {
            let text = format!(
                "the operating system refused to start {} (access denied; security software can \
                 cause this); session state {:?}, launch {:?}, refused programs {:?}",
                found.launch.program, info.state, info.launch, refused
            );
            live.shutdown();
            return Err(StartError::Refused(text));
        }
        if info.state != SessionState::Running {
            let text = format!("the session did not start: {info:?}");
            live.shutdown();
            return Err(StartError::Failed(text));
        }
        let expected = if options.integrated { "integrated" } else { "plain" };
        let actual_integrated = matches!(info.launch, Some(LaunchPath::Integrated(_)));
        if actual_integrated != options.integrated {
            let text =
                format!("the session was started {:?}; the row needs it {expected}", info.launch);
            live.shutdown();
            return Err(StartError::Failed(text));
        }
        Ok(live)
    }

    /// The level the session was started with.
    pub fn level(&self) -> IntegrationLevel {
        match self.session.info().launch {
            Some(LaunchPath::Integrated(level)) => level,
            _ => IntegrationLevel::None,
        }
    }

    /// The directory the shell started in.
    pub fn work_dir(&self) -> PathBuf {
        self.home.as_ref().map_or_else(PathBuf::new, |home| home.path().join("work"))
    }

    /// Time left before the row's limit.
    pub fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Moves the deadline to `by` from now, for reading the evidence after a failed wait.
    pub fn extend(&mut self, by: Duration) {
        self.deadline = Instant::now() + by;
    }

    /// How long the row has run.
    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// Sends `bytes` as one input of [`CLIENT`], after giving it the focus (so that it is the
    /// size authority, spec §6.3).
    pub fn send(&self, bytes: &[u8]) -> Result<(), Timeout> {
        self.session.focus(CLIENT);
        self.session
            .input(CLIENT, bytes.to_vec())
            .map(drop)
            .map_err(|error| Timeout(format!("the session to take input ({error})")))
    }

    /// Types `line` and Enter.
    pub fn type_line(&self, line: &str) -> Result<(), Timeout> {
        self.send(format!("{line}\r").as_bytes())
    }

    /// Asks for a new size.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        self.session.resize(CLIENT, cols, rows).map_err(|error| error.to_string())
    }

    /// A copy of the document, with or without rows.
    pub fn doc(&self, with_rows: bool) -> Result<DocView, Timeout> {
        let reply = self
            .session
            .call(move |engine| view::snapshot(engine, with_rows))
            .map_err(|error| Timeout(format!("an engine call to be queued ({error})")))?;
        reply
            .wait(self.left().max(Duration::from_millis(1)))
            .map_err(|error| Timeout(format!("an engine call to run ({error})")))
    }

    /// Waits until `wanted` returns a value for a copy of the document. The copy is taken
    /// again after every change the session reports, never on a clock.
    pub fn wait_doc<T>(
        &self,
        what: &str,
        with_rows: bool,
        mut wanted: impl FnMut(&DocView) -> Option<T>,
    ) -> Result<T, Timeout> {
        loop {
            let seen = self.changed.current();
            let doc = self.doc(with_rows)?;
            if let Some(value) = wanted(&doc) {
                return Ok(value);
            }
            if Instant::now() >= self.deadline {
                return Err(Timeout(what.to_owned()));
            }
            self.changed.wait_past(seen, self.deadline);
        }
    }

    /// Waits until `wanted` holds for the session's counters.
    pub fn wait_stats(
        &self,
        what: &str,
        mut wanted: impl FnMut(&SessionStats) -> bool,
    ) -> Result<SessionStats, Timeout> {
        loop {
            let seen = self.changed.current();
            let stats = self.session.stats();
            if wanted(&stats) {
                return Ok(stats);
            }
            if Instant::now() >= self.deadline {
                return Err(Timeout(what.to_owned()));
            }
            self.changed.wait_past(seen, self.deadline);
        }
    }

    /// Waits for a reported state that satisfies `wanted`.
    pub fn wait_info(
        &self,
        what: &str,
        mut wanted: impl FnMut(&SessionInfo) -> bool,
    ) -> Result<SessionInfo, Timeout> {
        loop {
            let seen = self.changed.current();
            if let Some(info) = lock(&self.log).infos.iter().find(|info| wanted(info)) {
                return Ok(info.clone());
            }
            if Instant::now() >= self.deadline {
                return Err(Timeout(what.to_owned()));
            }
            self.changed.wait_past(seen, self.deadline);
        }
    }

    /// The engine events so far, without row-change hints.
    pub fn events(&self) -> Vec<EventKind> {
        lock(&self.log).events.clone()
    }

    /// Every raw byte the session read so far (transport noise excluded), with the value of
    /// every start-up token the session's spawns carried replaced by `<secret>`, wherever it
    /// occurs: also where no hello in the stream would reveal it to [`stream::redact`].
    ///
    /// [`stream::redact`]: super::stream::redact
    pub fn stream(&self) -> Vec<u8> {
        let tokens = lock(&self.tap.state).tokens.clone();
        let mut bytes = lock(&self.tap.tee).clone();
        for token in &tokens {
            bytes = stream::replace_all(&bytes, token, b"<secret>");
        }
        bytes
    }

    /// Whether some spawn of this session had any of `names` in its environment (names only;
    /// values are never looked at).
    pub fn spawn_env_has(&self, names: &[&str]) -> bool {
        lock(&self.tap.state)
            .env_names
            .iter()
            .flatten()
            .any(|name| names.iter().any(|wanted| name.eq_ignore_ascii_case(wanted)))
    }

    fn shutdown(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown();
        }
    }

    /// Ends the session through the runtime and proves that nothing it started is alive.
    /// Returns one line of proof and whether it is clean.
    pub fn finish(mut self) -> (String, bool) {
        let mut proof = String::new();
        let mut clean = true;
        // The forced end: the Job Object (Windows) or the process group (elsewhere).
        let ended = match self.session.terminate(true) {
            Ok(()) => {
                // Bounded on its own, so that a row that ran out of time is still cleaned up.
                self.deadline = Instant::now() + Duration::from_secs(20);
                self.wait_info("the session to end", |info| info.state.is_terminal()).ok()
            }
            Err(_) => Some(self.session.info()),
        };
        match &ended {
            Some(info) => {
                let _ = write!(
                    proof,
                    "end {:?}, processes_at_end {:?}; ",
                    info.state, info.processes_at_end
                );
                let empty = if os::HAS_PROCESS_HANDLES {
                    info.processes_at_end == Some(0)
                } else {
                    matches!(info.processes_at_end, Some(0) | None)
                };
                clean &= empty;
            }
            None => {
                proof.push_str("the session did not end within 20 s; ");
                clean = false;
            }
        }
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown();
            let stats = runtime.stats();
            if (stats.sessions, stats.threads) != (0, 0) {
                clean = false;
                let _ = write!(proof, "runtime left {stats:?}; ");
            }
        }
        let state = lock(&self.tap.state);
        for started in &state.started {
            let gone = match &started.handle {
                Some(handle) => match handle.wait(Duration::from_secs(10)) {
                    Ok(Some(code)) => format!("exited ({code})"),
                    Ok(None) => {
                        clean = false;
                        "STILL RUNNING after 10 s".to_owned()
                    }
                    Err(error) => {
                        clean = false;
                        format!("cannot wait: {error}")
                    }
                },
                None => "no handle (it had exited before the handle could be opened)".to_owned(),
            };
            let identity = match &started.identity {
                Ok(()) => "image and creation time proven".to_owned(),
                Err(reason) if os::HAS_PROCESS_HANDLES => {
                    clean = false;
                    format!("identity NOT proven: {reason}")
                }
                Err(reason) => format!("identity not provable here: {reason}"),
            };
            let _ = write!(proof, "pid {}: {identity}, {gone}; ", started.pid);
        }
        drop(state);
        proof.push_str(if clean { "clean" } else { "NOT CLEAN" });
        (proof, clean)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(home) = self.home.take() {
            // A console host on its way out can hold a file for a moment.
            let path = home.path().to_path_buf();
            let until = Instant::now() + Duration::from_secs(5);
            while home_remove(&path).is_err() && path.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(100));
            }
            // If it is still there, `TempDir` tries once more; a leftover in the temporary
            // directory is not an error of the row.
            drop(home);
        }
    }
}

fn home_remove(path: &Path) -> io::Result<()> {
    std::fs::remove_dir_all(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lead's rule (COMMON.md, 2026-11-15): no session the suite starts inherits the
    /// process-scope execution policy of the agent harness, whatever this process has.
    #[test]
    fn the_hermetic_environment_has_no_execution_policy_override() {
        let home = tempfile::tempdir().expect("temp dir");
        let env = hermetic_env(home.path());
        for name in STRIPPED_ENV {
            assert!(env.get(name).is_none(), "{name} is in the session environment");
        }
        assert!(env.get("PSExecutionPolicyPreference").is_none());
        assert!(env.get("psexecutionpolicypreference").is_none() || !cfg!(windows));
        assert_eq!(env.get("HOME").map(PathBuf::from), Some(home.path().to_path_buf()));
    }

    #[test]
    fn every_platform_has_at_least_one_build() {
        let builds = Build::all();
        assert!(!builds.is_empty());
        for build in &builds {
            assert!(Build::by_name(build.name).is_some());
            assert!(!build.describe().is_empty());
        }
    }
}
