//! Shared helpers for the live tests: the pinned ConPTY, a hermetic home directory, spawning
//! a shell from an injection plan, capturing its output on a reader thread, a small OSC
//! scanner, and the process table.
//!
//! Nothing here touches a user file. Every session runs with `USERPROFILE`, `HOME`,
//! `APPDATA` and `LOCALAPPDATA` pointing into a fresh temporary directory, so profiles,
//! startup files and history files are the test's own.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use console_pty::conpty::{
    ConptyApi, ConptyBuild, ConptySession, InputWriter, OutputReader, SpawnConfig,
};
use console_pty::pin;
use console_shell::{
    AuthOutcome, AuthState, BootstrapToken, InjectionPlan, InjectionRequest, IntegrationLevel,
    SessionAuth, ShellKind, TOKEN_ENV, VerifiedMarker, is_reserved_env, plan_injection,
};
use sha2::{Digest, Sha256};

/// Process creation flag: a console program started with it gets no window.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// How long all the waits of one test may take together, across every session it starts.
/// A shell starts in 1 to 3 seconds and answers a command in well under one, but this
/// machine is shared: other builds and the person using it can stall every process for a
/// minute. So no single step has a limit of its own; each wait may use whatever is left of
/// this budget.
///
/// nextest ends a test after 120 seconds without a message. The budget leaves room for the
/// teardown after it has run out (a hung session takes up to 7 seconds to drop, deleting its
/// home up to [`TEARDOWN_FLOOR`], and each of the three waits of [`Shell::finish`] as much),
/// so a shell that really hangs fails here, with its output in the message.
pub const TEST_BUDGET: Duration = Duration::from_secs(95);

/// What a teardown step may still take once the budget is used up.
const TEARDOWN_FLOOR: Duration = Duration::from_secs(2);

/// The limit for a wait at start-up: the test budget.
pub const START_TIMEOUT: Duration = TEST_BUDGET;

/// The limit for a wait after typing: the test budget.
pub const STEP_TIMEOUT: Duration = TEST_BUDGET;

thread_local! {
    /// When this test first asked: every test runs on a thread of its own.
    static TEST_STARTED: Instant = Instant::now();
}

/// What is left of the [`TEST_BUDGET`] of the test running on this thread.
pub fn test_left() -> Duration {
    TEST_STARTED.with(|started| TEST_BUDGET.saturating_sub(started.elapsed()))
}

/// The limit for one step of a teardown: `limit` while the budget lasts, a short floor after.
fn teardown_left(limit: Duration) -> Duration {
    limit.min(test_left()).max(TEARDOWN_FLOOR)
}

/// The shells the live tests drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Pwsh,
    WindowsPowerShell,
    GitBash,
    Cmd,
}

impl Target {
    pub fn kind(self) -> ShellKind {
        match self {
            Target::Pwsh => ShellKind::Pwsh,
            Target::WindowsPowerShell => ShellKind::WindowsPowerShell,
            Target::GitBash => ShellKind::Bash,
            Target::Cmd => ShellKind::Cmd,
        }
    }

    /// The executable, or `None` (after printing why) when it is not installed.
    pub fn program(self) -> Option<PathBuf> {
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or("C:\\Windows".into()))
            .join("System32");
        let found = match self {
            Target::Pwsh => on_path("pwsh.exe"),
            Target::WindowsPowerShell => {
                Some(system.join("WindowsPowerShell").join("v1.0").join("powershell.exe"))
            }
            Target::GitBash => Some(git_bash()),
            Target::Cmd => Some(system.join("cmd.exe")),
        }
        .filter(|path| path.is_file());
        if found.is_none() {
            eprintln!("SKIP: {self:?} is not installed on this machine.");
        }
        found
    }
}

/// Git for Windows' bash launcher, the program a Git Bash profile starts.
pub fn git_bash() -> PathBuf {
    let root = std::env::var_os("ProgramFiles").unwrap_or("C:\\Program Files".into());
    PathBuf::from(root).join("Git").join("bin").join("bash.exe")
}

fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|candidate| candidate.is_file())
}

fn sha256_file(path: &Path) -> String {
    let bytes =
        std::fs::read(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The pinned ConPTY (ADR-015), or `None` (after printing why) when it is not installed.
/// The files are checked against the pin, so no other build can pass for it.
pub fn pinned_api() -> Option<ConptyApi> {
    static API: OnceLock<Option<ConptyApi>> = OnceLock::new();
    API.get_or_init(|| {
        let files = pin::for_host().expect("this architecture has a pinned ConPTY build");
        let dir = pin::dev_dir().expect("LOCALAPPDATA is set on Windows");
        let (dll, host) = (dir.join(pin::DLL_NAME), dir.join(pin::HOST_NAME));
        if !dll.is_file() || !host.is_file() {
            eprintln!(
                "SKIP: pinned ConPTY {} is not installed in {}. Run `cargo xtask conpty` \
                 (needs network once), then re-run the tests.",
                pin::VERSION,
                dir.display()
            );
            return None;
        }
        assert_eq!(sha256_file(&dll), files.dll_sha256, "{} is not pinned", dll.display());
        assert_eq!(sha256_file(&host), files.host_sha256, "{} is not pinned", host.display());
        let build = ConptyBuild::Pinned { dir };
        Some(ConptyApi::load(&build).unwrap_or_else(|e| panic!("cannot load {build:?}: {e}")))
    })
    .clone()
}

/// Live tests in one process run one at a time: each starts a shell that needs a good part of
/// a CPU, and the process-table checks at the end look at this process's children.
pub fn serial() -> MutexGuard<'static, ()> {
    // The first thing every test does: its budget starts now.
    let _ = test_left();
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------------------
// Output capture
// ---------------------------------------------------------------------------------------

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    bytes: Vec<u8>,
    eof: bool,
}

/// Reads an [`OutputReader`] to the end on a background thread, so that the console host
/// never blocks on a full pipe, and lets tests wait with a timeout for output to show up.
#[derive(Clone)]
pub struct Capture {
    shared: Arc<Shared>,
}

/// The cursor-position request (DSR 6). The pinned console host sends it whenever a program
/// asks for the cursor position after output the host passed through without interpreting it,
/// which includes every OSC 7711, and then waits for the terminal's report.
const CURSOR_REQUEST: &[u8] = b"\x1b[6n";

impl Capture {
    /// Starts the reader thread. With `terminal`, the thread also plays the one part of a
    /// terminal the console host depends on: it answers every cursor-position request with a
    /// cursor-position report (row 1, column 1), as the daemon's terminal will.
    pub fn start(mut reader: OutputReader, terminal: Option<Arc<Mutex<InputWriter>>>) -> Capture {
        let shared =
            Arc::new(Shared { state: Mutex::new(State::default()), changed: Condvar::new() });
        let thread_shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = reader.read(&mut buf).unwrap_or(0);
                let mut state = thread_shared.state.lock().unwrap();
                let mut requests = 0;
                if n == 0 {
                    state.eof = true;
                } else {
                    // A request may be split across two reads.
                    let from = state.bytes.len().saturating_sub(CURSOR_REQUEST.len() - 1);
                    let before = find_all(&state.bytes[from..], CURSOR_REQUEST).len();
                    state.bytes.extend_from_slice(&buf[..n]);
                    requests = find_all(&state.bytes[from..], CURSOR_REQUEST).len() - before;
                }
                thread_shared.changed.notify_all();
                drop(state);
                if n == 0 {
                    return;
                }
                if let Some(input) = &terminal {
                    for _ in 0..requests {
                        let mut input = input.lock().unwrap();
                        // The session may be closing; a failed write then means nothing.
                        let _ = input.write_all(b"\x1b[1;1R").and_then(|()| input.flush());
                    }
                }
            }
        });
        Capture { shared }
    }

    /// Everything captured so far.
    pub fn snapshot(&self) -> Vec<u8> {
        self.shared.state.lock().unwrap().bytes.clone()
    }

    /// Waits until `check` returns `Some` for the output captured so far, or `None` when the
    /// timeout passes or the stream ends first.
    pub fn wait_until<T>(
        &self,
        timeout: Duration,
        mut check: impl FnMut(&[u8]) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if let Some(found) = check(&state.bytes) {
                return Some(found);
            }
            let now = Instant::now();
            if state.eof || now >= deadline {
                return None;
            }
            state = self.shared.changed.wait_timeout(state, deadline - now).unwrap().0;
        }
    }

    /// Waits until the console host has closed the output pipe.
    pub fn wait_eof(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.state.lock().unwrap();
        while !state.eof {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            state = self.shared.changed.wait_timeout(state, deadline - now).unwrap().0;
        }
        true
    }
}

/// Position of the first occurrence of `needle` in `haystack`.
pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// Positions of every occurrence of `needle` in `haystack`.
pub fn find_all(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = find(&haystack[from..], needle) {
        found.push(from + at);
        from += at + 1;
    }
    found
}

/// Renders bytes for humans: `\e` for ESC, `\a` for BEL, `\r`, `\n`, `\xNN` for other
/// controls; UTF-8 text is shown as text.
pub fn printable(bytes: &[u8]) -> String {
    let mut out = String::new();
    for c in String::from_utf8_lossy(bytes).chars() {
        match c {
            '\u{1b}' => out.push_str("\\e"),
            '\u{07}' => out.push_str("\\a"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n\n"),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// OSC scanner
// ---------------------------------------------------------------------------------------

/// One operating-system command found in the output: `ESC ] payload (BEL | ESC \)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Osc {
    /// Offset of the `ESC`.
    pub start: usize,
    /// Offset just past the terminator.
    pub end: usize,
    /// The bytes between `ESC ]` and the terminator.
    pub payload: Vec<u8>,
}

impl Osc {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.payload).into_owned()
    }
}

/// Every complete OSC in `bytes`, in order. An OSC that is not terminated yet is left out.
pub fn scan_osc(bytes: &[u8]) -> Vec<Osc> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(offset) = find(&bytes[at..], b"\x1b]") {
        let start = at + offset;
        let body = start + 2;
        let mut end = None;
        let mut i = body;
        while i < bytes.len() {
            match bytes[i] {
                0x07 => {
                    end = Some((i, i + 1));
                    break;
                }
                0x1b if bytes.get(i + 1) == Some(&b'\\') => {
                    end = Some((i, i + 2));
                    break;
                }
                // Any other ESC, or CAN/SUB, aborts the string: this was no complete OSC.
                0x1b if i + 1 < bytes.len() => break,
                0x18 | 0x1a => break,
                _ => i += 1,
            }
        }
        match end {
            Some((payload_end, after)) => {
                found.push(Osc { start, end: after, payload: bytes[body..payload_end].to_vec() });
                at = after;
            }
            None if i >= bytes.len() => break,
            None => at = body,
        }
    }
    found
}

/// One verified marker in the output, with where it sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub start: usize,
    pub end: usize,
    pub marker: VerifiedMarker,
}

const VERIFIED_PREFIX: &[u8] = b"7711;";

/// What the controller side knows about a session it started: the bootstrap token it put
/// into the shell's environment and, where the process it started is the shell itself, that
/// process's id (ADR-008 Amendment B).
#[derive(Clone)]
pub struct Auth {
    pub token: BootstrapToken,
    /// Set only where the hello can be bound: Windows PowerShell. Git's `bin\bash.exe` and a
    /// pwsh installed as a .NET tool are launchers, and MSYS2 numbers its processes itself.
    pub pid: Option<u32>,
}

impl Auth {
    /// The controller-side state as it is before the first byte of output.
    pub fn fresh(&self) -> SessionAuth {
        let auth = SessionAuth::new(self.token.clone());
        match self.pid {
            Some(pid) => auth.expect_pid(pid),
            None => auth,
        }
    }
}

/// Every OSC 7711 in `bytes`, verified or not.
pub fn oscs_7711(bytes: &[u8]) -> Vec<Osc> {
    scan_osc(bytes).into_iter().filter(|osc| osc.payload.starts_with(VERIFIED_PREFIX)).collect()
}

/// What a controller makes of a session's whole output so far: every OSC 7711 with the
/// outcome [`SessionAuth::accept`] gave it, in order, and the state afterwards. `bytes` must
/// be the output from the start of the session: the state machine is run from the beginning.
pub fn replay(bytes: &[u8], auth: &Auth) -> (Vec<(Osc, AuthOutcome)>, AuthState) {
    let mut state = auth.fresh();
    let outcomes = oscs_7711(bytes)
        .into_iter()
        .map(|osc| {
            let outcome = state.accept(&osc.payload[VERIFIED_PREFIX.len()..]);
            (osc, outcome)
        })
        .collect();
    (outcomes, state.state())
}

/// The markers a controller verifies in a session's whole output so far, in order.
pub fn verified(bytes: &[u8], auth: &Auth) -> Vec<Seen> {
    replay(bytes, auth)
        .0
        .into_iter()
        .filter_map(|(osc, outcome)| match outcome {
            AuthOutcome::Verified(marker) => Some(Seen { start: osc.start, end: osc.end, marker }),
            AuthOutcome::Rejected(_) | AuthOutcome::Poisoned(_) => None,
        })
        .collect()
}

/// The nonces that hellos under `token` announce in `bytes`, in order, with the offset of
/// each. The harness reads them from the raw stream, as any recorder of the stream could;
/// `console_shell` itself never hands a nonce out.
pub fn announced_nonces(bytes: &[u8], token: &BootstrapToken) -> Vec<(usize, String)> {
    let head = format!("7711;{};H;", token.as_hex());
    oscs_7711(bytes)
        .iter()
        .filter(|osc| osc.payload.starts_with(head.as_bytes()))
        .filter_map(|osc| {
            let at = find(&osc.payload, b";n=")? + 3;
            let value: Vec<u8> =
                osc.payload[at..].iter().copied().take_while(|&byte| byte != b';').collect();
            Some((osc.start + 2 + at, String::from_utf8_lossy(&value).into_owned()))
        })
        .collect()
}

/// A short name for a marker, for readable assertions: `H`, `P`, `I`, `X(echo hi)`, `X(?)`,
/// `E(0)`, `E(?)`, `W`.
pub fn brief(marker: &VerifiedMarker) -> String {
    match marker {
        VerifiedMarker::Hello { .. } => "H".into(),
        VerifiedMarker::PromptStart => "P".into(),
        VerifiedMarker::InputStart => "I".into(),
        VerifiedMarker::OutputStart { command: Some(command), truncated: false } => {
            format!("X({command})")
        }
        VerifiedMarker::OutputStart { command: Some(command), truncated: true } => {
            format!("X({command})+cut")
        }
        VerifiedMarker::OutputStart { command: None, .. } => "X(?)".into(),
        VerifiedMarker::CommandEnd { exit: Some(code) } => format!("E({code})"),
        VerifiedMarker::CommandEnd { exit: None } => "E(?)".into(),
        VerifiedMarker::Cwd(_) => "W".into(),
    }
}

/// The short names of a run of markers.
pub fn briefs(seen: &[Seen]) -> Vec<String> {
    seen.iter().map(|seen| brief(&seen.marker)).collect()
}

/// The same without `I`: PSReadLine redraws the prompt in some situations, and with it the
/// input-start marker at its end, so the number of `I` between two prompts is at least one.
pub fn briefs_without_input(seen: &[Seen]) -> Vec<String> {
    briefs(seen).into_iter().filter(|name| name != "I").collect()
}

// ---------------------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------------------

/// A file every test home carries, so that a later run can recognise homes that a killed
/// test left behind as its own before it deletes them.
const HOME_MARKER: &str = ".console-shell-live-home";

/// A hermetic home directory for one session. It is deleted when the value is dropped, on
/// every exit path of a test, with retries; [`Home::remove`] does the same and fails if it
/// cannot.
pub struct Home {
    path: PathBuf,
    integration: PathBuf,
    gone: bool,
}

impl Home {
    pub fn new() -> Home {
        sweep_stale_homes();
        let path = tempfile::Builder::new().prefix("cs-live-").tempdir().expect("temp dir").keep();
        for sub in [
            "Documents\\PowerShell",
            "Documents\\WindowsPowerShell",
            "AppData\\Roaming",
            "AppData\\Local",
            "integration",
            "work",
        ] {
            std::fs::create_dir_all(path.join(sub)).expect("create home layout");
        }
        std::fs::write(path.join(HOME_MARKER), b"").expect("mark the home");
        let integration = path.join("integration");
        Home { path, integration, gone: false }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Puts the integration directory under another name, for names that are hard to quote.
    pub fn with_integration_dir(mut self, name: &str) -> Home {
        self.integration = self.path.join(name);
        std::fs::create_dir_all(&self.integration).expect("create the integration directory");
        self
    }

    /// Deletes the directory and fails if that is impossible. Right after a session ends, a
    /// file in it can still be held for a moment (by a scanner, or by a console host on its
    /// way out), so this retries.
    pub fn remove(mut self) {
        if let Err(error) = self.delete(teardown_left(Duration::from_secs(10))) {
            panic!("cannot delete {}: {error}", self.path.display());
        }
    }

    fn delete(&mut self, patience: Duration) -> std::io::Result<()> {
        let deadline = Instant::now() + patience;
        loop {
            match std::fs::remove_dir_all(&self.path) {
                Err(error) if self.path.exists() => {
                    if Instant::now() >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                _ => {
                    self.gone = true;
                    return Ok(());
                }
            }
        }
    }

    /// Where the test writes the plan's files: the only place injection may create anything.
    pub fn integration_dir(&self) -> PathBuf {
        self.integration.clone()
    }

    /// A directory for the session to work in.
    pub fn work(&self) -> PathBuf {
        self.path().join("work")
    }

    /// Writes a file below the home directory (a profile, a `.bashrc`, …).
    pub fn write(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.path().join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        std::fs::write(&path, text).expect("write file");
        path
    }

    /// The environment of a session: this process's, with the user directories redirected
    /// here and everything that would make a shell behave differently from a fresh login
    /// removed.
    ///
    /// Like the session host, it passes on no variable that Console reserves (spec §6.6,
    /// [`is_reserved_env`]): whatever `CONSOLE_…` variables the test runner has (a gate sets
    /// `CONSOLE_REQUIRE_PINNED_CONPTY`) stay out of the session.
    pub fn env(&self) -> Vec<(OsString, OsString)> {
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(name, _)| !is_reserved_env(&name.to_string_lossy()))
            .collect();
        for name in [
            // Set by the tool that runs the tests; a user's session does not have it.
            "PSExecutionPolicyPreference",
            // Inherited from the PowerShell that runs cargo: each PowerShell computes its own.
            "PSModulePath",
            "PROMPT",
            "PROMPT_COMMAND",
            "PS1",
            "PS0",
            "HISTCONTROL",
            "HISTIGNORE",
            "MSYSTEM",
            "SHLVL",
        ] {
            remove_env(&mut env, name);
        }
        let home = self.path();
        set_env(&mut env, "USERPROFILE", home.as_os_str());
        set_env(&mut env, "HOME", home.as_os_str());
        set_env(&mut env, "APPDATA", home.join("AppData\\Roaming").as_os_str());
        set_env(&mut env, "LOCALAPPDATA", home.join("AppData\\Local").as_os_str());
        set_env(&mut env, "POWERSHELL_UPDATECHECK", "Off".as_ref());
        set_env(&mut env, "POWERSHELL_TELEMETRY_OPTOUT", "1".as_ref());
        set_env(&mut env, "TERM", "xterm-256color".as_ref());
        env
    }
}

impl Drop for Home {
    /// Runs on every exit path, also when a test fails. By then the session has been
    /// dropped (it is declared before the home in [`Shell`]), so nothing should hold a file.
    fn drop(&mut self) {
        if !self.gone && self.delete(teardown_left(Duration::from_secs(5))).is_err() {
            eprintln!("WARNING: could not delete the test home {}", self.path.display());
        }
    }
}

/// Deletes test homes that a killed test process left behind: directories in the temporary
/// directory that carry this harness's marker file and have not been touched for half an
/// hour. Nothing else is deleted, and nothing that a test running now could be using.
fn sweep_stale_homes() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let ours = entry.file_name().to_string_lossy().starts_with("cs-live-")
            && path.join(HOME_MARKER).is_file();
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(30 * 60));
        if ours && stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Removes a variable; Windows names ignore case.
pub fn remove_env(env: &mut Vec<(OsString, OsString)>, name: &str) {
    env.retain(|(key, _)| !key.to_string_lossy().eq_ignore_ascii_case(name));
}

/// Sets a variable, replacing an existing one whatever its case.
pub fn set_env(env: &mut Vec<(OsString, OsString)>, name: &str, value: &std::ffi::OsStr) {
    remove_env(env, name);
    env.push((name.into(), value.to_owned()));
}

/// Options for [`Shell::start`].
#[derive(Default)]
pub struct Options<'a> {
    /// The user's arguments for the shell (the launch spec's, before injection).
    pub args: &'a [&'a str],
    /// Extra session variables, applied before the plan is made (so the plan sees them).
    pub env: &'a [(&'a str, &'a str)],
    /// Start the program without injection.
    pub no_injection: bool,
    /// Do not answer the console host's cursor-position requests.
    pub mute_terminal: bool,
    /// Also put the bootstrap token into this session variable. It stands for a program that
    /// was started before the injected script, inherited the token and kept it (a launcher,
    /// something a system start-up file started): the test can then have a child process
    /// use the token without ever typing it.
    pub leak_token_as: Option<&'a str>,
    /// Start the planned program with this script file as its first argument, followed by
    /// the plan's arguments, in the planned environment. It stands for something that runs
    /// before the planned shell with the same environment (a system start-up file's child):
    /// the script is expected to end by becoming the planned shell (`exec "$BASH" "$@"`).
    pub run_through: Option<&'a str>,
}

/// A shell running in a pinned ConPTY session, started from an injection plan.
pub struct Shell {
    pub target: Target,
    pub session: ConptySession,
    pub input: Arc<Mutex<InputWriter>>,
    pub cap: Capture,
    pub auth: Auth,
    pub home: Home,
    pub plan: InjectionPlan,
    /// Number of verified markers already handed out by [`Shell::until`].
    cursor: usize,
    /// A limit for every single wait of this session, on top of the test's budget. For
    /// sessions in which a hang is a known possibility and should be reported quickly.
    pub step_limit: Option<Duration>,
}

impl Shell {
    /// Plans the injection for `target`, writes the plan's files, and spawns the shell.
    /// Returns `None` (after printing why) when the shell or the pinned ConPTY is missing.
    pub fn start(target: Target, home: Home, options: &Options<'_>) -> Option<Shell> {
        let api = pinned_api()?;
        let program = target.program()?;
        let program_text = program.to_str().expect("UTF-8 program path").to_owned();
        let token = BootstrapToken::generate().expect("random source");

        let mut env = home.env();
        for (name, value) in options.env {
            set_env(&mut env, name, (*value).as_ref());
        }
        if let Some(name) = options.leak_token_as {
            set_env(&mut env, name, token.as_hex().as_ref());
        }
        let session_env: Vec<(String, String)> = env
            .iter()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v.to_str()?.to_owned())))
            .collect();
        let args: Vec<String> = options.args.iter().map(|arg| (*arg).to_owned()).collect();
        let integration_dir = home.integration_dir();
        let shell = if options.no_injection { ShellKind::Unknown } else { target.kind() };
        let plan = plan_injection(&InjectionRequest {
            shell,
            program: &program_text,
            args: &args,
            env: &session_env,
            token: &token,
            integration_dir: &integration_dir,
        });
        if !options.no_injection {
            assert_ne!(plan.level, IntegrationLevel::None, "no plan for {target:?}: {plan:?}");
        }
        // A plan carries the token exactly when a script will be there to spend it.
        let carries_token = plan.env.iter().any(|(name, _)| name == TOKEN_ENV);
        assert_eq!(carries_token, !options.no_injection && target != Target::Cmd, "{plan:?}");
        for (path, bytes) in &plan.files {
            assert!(path.starts_with(&integration_dir), "{} is outside", path.display());
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
            std::fs::write(path, bytes).expect("write plan file");
        }
        for (name, value) in &plan.env {
            set_env(&mut env, name, value.as_ref());
        }

        let mut cfg = SpawnConfig::new(PathBuf::from(&plan.program));
        cfg.args = options
            .run_through
            .iter()
            .map(OsString::from)
            .chain(plan.args.iter().map(OsString::from))
            .collect();
        cfg.cwd = Some(home.work());
        cfg.env = Some(env);
        cfg.cols = 120;
        cfg.rows = 30;
        let io =
            ConptySession::spawn(&api, &cfg).unwrap_or_else(|e| panic!("spawn {target:?}: {e}"));
        Some(Shell::from_parts(target, io, token, home, plan, !options.mute_terminal))
    }

    /// Wraps a freshly spawned session (what [`ConptySession::spawn`] returns) and starts
    /// capturing its output. The hello is bound to the spawned process where that process is
    /// the shell itself (see [`Auth::pid`]).
    pub fn from_parts(
        target: Target,
        io: (ConptySession, OutputReader, InputWriter),
        token: BootstrapToken,
        home: Home,
        plan: InjectionPlan,
        answer_cursor_requests: bool,
    ) -> Shell {
        let (session, reader, input) = io;
        let input = Arc::new(Mutex::new(input));
        let terminal = answer_cursor_requests.then(|| Arc::clone(&input));
        let cap = Capture::start(reader, terminal);
        let pid = (target == Target::WindowsPowerShell).then(|| session.pid());
        let auth = Auth { token, pid };
        Shell { target, session, input, cap, auth, home, plan, cursor: 0, step_limit: None }
    }

    /// How long a wait may take: `limit`, but no longer than what is left of the test's
    /// budget, and no longer than the session's own step limit.
    pub fn left(&self, limit: Duration) -> Duration {
        limit.min(test_left()).min(self.step_limit.unwrap_or(Duration::MAX))
    }

    /// Writes raw bytes to the session's input.
    pub fn send(&mut self, bytes: &[u8]) {
        let mut input = self.input.lock().unwrap();
        input.write_all(bytes).expect("write input");
        input.flush().expect("flush input");
    }

    /// Types a line and presses Enter.
    pub fn type_line(&mut self, text: &str) {
        self.send(text.as_bytes());
        self.send(b"\r");
    }

    /// Everything captured so far, readable.
    pub fn dump(&self) -> String {
        printable(&self.cap.snapshot())
    }

    /// All verified markers so far.
    pub fn markers(&self) -> Vec<Seen> {
        verified(&self.cap.snapshot(), &self.auth)
    }

    /// Where the controller side stands after everything captured so far.
    pub fn auth_state(&self) -> AuthState {
        replay(&self.cap.snapshot(), &self.auth).1
    }

    /// The session nonce, read from the genuine hello in the raw stream (the harness is a
    /// recorder of the stream; nothing else knows the nonce). Fails unless exactly one hello
    /// under the token has been seen.
    pub fn session_nonce(&self) -> String {
        let nonces = announced_nonces(&self.cap.snapshot(), &self.auth.token);
        assert_eq!(nonces.len(), 1, "{:?}: expected one hello under the token", self.target);
        nonces[0].1.clone()
    }

    /// Waits until the controller side reaches `wanted`.
    pub fn wait_auth_state(&self, wanted: AuthState) {
        let auth = self.auth.clone();
        let timeout = self.left(STEP_TIMEOUT);
        let reached =
            self.cap.wait_until(timeout, |bytes| (replay(bytes, &auth).1 == wanted).then_some(()));
        assert!(
            reached.is_some(),
            "{:?}: the session did not become {wanted:?} within {timeout:?}.\nOutput:\n{}",
            self.target,
            self.dump()
        );
    }

    /// Waits for the next verified marker (after those already handed out) that satisfies
    /// `wanted`, and returns the run of markers up to and including it.
    pub fn until(
        &mut self,
        timeout: Duration,
        what: &str,
        wanted: impl Fn(&VerifiedMarker) -> bool,
    ) -> Vec<Seen> {
        let cursor = self.cursor;
        let auth = self.auth.clone();
        let timeout = self.left(timeout);
        let run = self.cap.wait_until(timeout, |bytes| {
            let seen = verified(bytes, &auth);
            let offset = seen.iter().skip(cursor).position(|seen| wanted(&seen.marker))?;
            Some(seen[cursor..=cursor + offset].to_vec())
        });
        match run {
            Some(run) => {
                self.cursor += run.len();
                run
            }
            None => panic!(
                "{:?}: {what} did not arrive within {timeout:?}.\nMarkers so far: {:?}\nOutput:\n{}",
                self.target,
                briefs(&self.markers()),
                self.dump()
            ),
        }
    }

    /// Waits like [`Shell::until`] for the next marker that satisfies `wanted`, but hands
    /// nothing out: a later `until` still returns it.
    pub fn peek(&mut self, what: &str, wanted: impl Fn(&VerifiedMarker) -> bool) -> Seen {
        let cursor = self.cursor;
        let run = self.until(STEP_TIMEOUT, what, wanted);
        self.cursor = cursor;
        run.last().expect("until() returns at least the marker it waited for").clone()
    }

    /// Waits for the next input-start marker: the shell is at a prompt and reads input.
    pub fn until_input(&mut self, timeout: Duration) -> Vec<Seen> {
        self.until(timeout, "the next prompt (I)", |m| matches!(m, VerifiedMarker::InputStart))
    }

    /// Waits until `needle` appears in the output at or after `from`; returns its offset.
    pub fn wait_text(&self, needle: &str, from: usize, timeout: Duration) -> usize {
        let timeout = self.left(timeout);
        let found = self.cap.wait_until(timeout, |bytes| {
            find(bytes.get(from..).unwrap_or_default(), needle.as_bytes()).map(|at| from + at)
        });
        found.unwrap_or_else(|| {
            panic!(
                "{:?}: {needle:?} did not arrive within {timeout:?}.\nOutput:\n{}",
                self.target,
                self.dump()
            )
        })
    }

    /// Ends the session and checks what every live test must guarantee: neither secret
    /// appeared anywhere outside OSC 7711, and no shell, `OpenConsole.exe` or `conhost.exe`
    /// is left.
    pub fn finish(self) {
        let Shell { target, session, input, cap, auth, home, .. } = self;
        let processes = descendants(session.pid());
        drop(input);
        drop(session);
        assert!(
            cap.wait_eof(teardown_left(Duration::from_secs(10))),
            "{target:?}: the output never ended"
        );
        let bytes = cap.snapshot();
        assert_secrets_confined(&bytes, &auth.token);

        let deadline = Instant::now() + teardown_left(Duration::from_secs(10));
        loop {
            let table = process_table();
            let alive: Vec<&Process> =
                processes.iter().filter(|old| table.iter().any(|now| old.is_same(now))).collect();
            let hosts = host_children(&table);
            if alive.is_empty() && hosts.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{target:?}: processes left behind: {alive:?}, console hosts: {hosts:?}"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        home.remove();
    }
}

/// Fails if a secret of the session shows up anywhere but in its place inside an OSC 7711
/// (ADR-008 decision 4: never printed outside the verified channel). The secrets are the
/// bootstrap token and every nonce that a hello under the token announced. Their places are
/// the first field of an OSC 7711 and the `n=` argument of a hello under the token.
pub fn assert_secrets_confined(bytes: &[u8], token: &BootstrapToken) {
    let announced = announced_nonces(bytes, token);
    let mut allowed: Vec<usize> =
        oscs_7711(bytes).iter().map(|osc| osc.start + 2 + VERIFIED_PREFIX.len()).collect();
    allowed.extend(announced.iter().map(|(at, _)| *at));
    let mut secrets = vec![("the bootstrap token", token.as_hex().to_owned())];
    secrets.extend(announced.into_iter().map(|(_, nonce)| ("a session nonce", nonce)));
    for (what, secret) in secrets {
        if secret.is_empty() {
            continue;
        }
        for at in find_all(bytes, secret.as_bytes()) {
            assert!(
                allowed.contains(&at),
                "{what} appears outside OSC 7711 at byte {at}: …{}…",
                printable(&bytes[at.saturating_sub(80)..(at + secret.len() + 40).min(bytes.len())])
                    .replace(&secret, "<SECRET>")
            );
        }
    }
}

/// The command lines of the processes with these ids, as the system reports them now (a
/// process that has exited, or whose command line is not readable, gives none).
pub fn command_lines(pids: &[u32]) -> Vec<String> {
    if pids.is_empty() {
        return Vec::new();
    }
    let filter: Vec<String> = pids.iter().map(|pid| format!("ProcessId={pid}")).collect();
    let list = format!(
        "Get-CimInstance Win32_Process -Filter '{}' | ForEach-Object {{ $_.CommandLine }}",
        filter.join(" OR ")
    );
    let powershell = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or("C:\\Windows".into()))
        .join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    let output = Command::new(powershell)
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &list])
        .env_remove("PSModulePath")
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .expect("list the command lines");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------------------
// Process table
// ---------------------------------------------------------------------------------------

/// One row of the process table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    /// The id the parent had when this process was created. Windows reuses process ids, so
    /// the process that has this id now may be an unrelated, younger one.
    pub parent: u32,
    /// Creation time in 100 ns ticks; 0 when the system does not tell.
    pub created: u64,
    pub name: String,
}

impl Process {
    /// Whether `self` can be a child of `parent`: the recorded parent id matches and `self`
    /// is not older than `parent`. Without the second condition a reused process id makes
    /// unrelated programs look like children (seen in this work package: a game launcher the
    /// machine's user started was taken for part of a Git Bash session).
    fn is_child_of(&self, parent: &Process) -> bool {
        self.parent == parent.pid && self.created != 0 && self.created >= parent.created
    }

    /// Whether `other`, from a later snapshot, is this very process and not a new one that
    /// got the same id.
    fn is_same(&self, other: &Process) -> bool {
        self.pid == other.pid && self.created == other.created
    }
}

/// A snapshot of every process on the machine, taken by a hidden Windows PowerShell (the
/// library and its tests use no Win32 bindings of their own).
pub fn process_table() -> Vec<Process> {
    const LIST: &str = "Get-CimInstance Win32_Process | ForEach-Object { \
        $t = 0; if ($_.CreationDate) { $t = $_.CreationDate.ToUniversalTime().Ticks }; \
        '{0},{1},{2},{3}' -f $_.ProcessId, $_.ParentProcessId, $t, $_.Name }";
    let powershell = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or("C:\\Windows".into()))
        .join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    let output = Command::new(powershell)
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", LIST])
        .env_remove("PSModulePath")
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .expect("list the processes");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let table: Vec<Process> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.trim().splitn(4, ',');
            let pid = fields.next()?.parse().ok()?;
            let parent = fields.next()?.parse().ok()?;
            let created = fields.next()?.parse().ok()?;
            Some(Process { pid, parent, created, name: fields.next()?.to_owned() })
        })
        .collect();
    assert!(table.iter().any(|p| p.pid == std::process::id()), "the listing is incomplete");
    table
}

/// `root` and everything started below it, as of now.
pub fn descendants(root: u32) -> Vec<Process> {
    let table = process_table();
    let mut found: Vec<Process> = table.iter().filter(|p| p.pid == root).cloned().collect();
    let mut index = 0;
    while index < found.len() {
        let parent = found[index].clone();
        for process in &table {
            if process.is_child_of(&parent) && !found.iter().any(|known| known.pid == process.pid) {
                found.push(process.clone());
            }
        }
        index += 1;
    }
    found
}

/// Console-host processes that are direct children of this test process. Every pseudoconsole
/// this process creates has exactly one.
pub fn host_children(table: &[Process]) -> Vec<Process> {
    let Some(me) = table.iter().find(|p| p.pid == std::process::id()) else {
        return Vec::new();
    };
    table
        .iter()
        .filter(|p| {
            p.is_child_of(me)
                && (p.name.eq_ignore_ascii_case("OpenConsole.exe")
                    || p.name.eq_ignore_ascii_case("conhost.exe"))
        })
        .cloned()
        .collect()
}
