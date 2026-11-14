//! The session runtime with real shells in real pseudoterminals (brief M1-17, required tests
//! 1, 2, 3, 6, 7, 8, 10, 11, and 12): the pinned ConPTY with `cmd.exe`, Windows PowerShell, and
//! Git Bash on Windows; a POSIX pseudoterminal with `/bin/sh` and `bash` elsewhere. The suite
//! is the same on every platform: only the programs and the lines typed differ, and those are
//! chosen at run time.
//!
//! Rules these tests keep (the machine is in use by a person):
//!
//! * Every process is started in a pseudoterminal, so nothing ever shows a window, and it is
//!   ended through the session that started it. No process is found by name or acted on by
//!   a process id read from anywhere.
//! * Every generator of output is bounded: a fixed number of lines, then it stops.
//! * Shells run with a home directory of their own (a temporary directory), so no profile,
//!   history file, or setting of the person using the machine is read or written.
//! * An integrated launch is run exactly as `plan_injection` designed it. If the operating
//!   system refuses it, the session falls back by itself and the test **fails** with that
//!   fact; nothing is retried in another form (ADR-008 Amendment B).

mod session_util;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use console_domain::{BlockKind, EnvPath, ExitInfo, ExitStatus, SessionState, Trust};
use console_mux::session::{
    ClientId, IntegrationLevel, LaunchPath, NativePty, PlainReason, PtyHost, READ_CHUNK,
    RuntimeOptions, SessionConfig, SessionHandle, SessionRuntime, SessionVerification, ShellAuth,
    SpawnedPty, VerificationLoss, spawn_session,
};
use console_platform::procenv::EnvBlock;
use console_pty::{PtyError, SpawnSpec};
use console_shell::TOKEN_ENV;

use session_util::*;

const A: ClientId = ClientId(1);

/// Set to `1` where a skipped live test must be a failure (CI).
const REQUIRE: &str = "CONSOLE_REQUIRE_PINNED_CONPTY";

fn on_windows() -> bool {
    std::env::consts::OS == "windows"
}

fn test_name() -> String {
    std::thread::current().name().unwrap_or("<unnamed test>").to_owned()
}

/// Prints why the running test does nothing, or fails it where skipping is forbidden.
fn skip(reason: &str) {
    if std::env::var_os(REQUIRE).is_some_and(|value| value == "1") {
        panic!("{REQUIRE}=1 forbids skipping live tests: {reason}");
    }
    eprintln!("SKIP {}: {reason}", test_name());
}

fn system32() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
        .join("System32")
}

fn existing(path: PathBuf) -> Option<String> {
    path.is_file().then(|| path.to_string_lossy().into_owned())
}

/// `cmd.exe`, or `/bin/sh`: a shell that is always there.
fn plain_shell() -> Option<String> {
    existing(if on_windows() { system32().join("cmd.exe") } else { PathBuf::from("/bin/sh") })
}

/// Git Bash by its resolved path (never a bare `bash`, which could be the WSL launcher), or
/// the system's bash.
fn bash() -> Option<String> {
    if on_windows() {
        let programs =
            std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into());
        existing(PathBuf::from(programs).join("Git").join("bin").join("bash.exe"))
    } else {
        ["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash"]
            .into_iter()
            .find_map(|path| existing(PathBuf::from(path)))
    }
}

/// Windows PowerShell 5.1 (a real executable, not a launcher shim).
fn windows_powershell() -> Option<String> {
    on_windows()
        .then(|| system32().join("WindowsPowerShell").join("v1.0").join("powershell.exe"))
        .and_then(existing)
}

// ---------------------------------------------------------------------------------------
// The pseudoterminal host, with a look at the start-up tokens
// ---------------------------------------------------------------------------------------

/// The platform's pseudoterminal host. It also notes the start-up token each child was
/// given: the test that plays "another holder of the token" needs it, and the environment
/// of the spawn is the only place where the token exists.
#[derive(Clone)]
struct Tap {
    pty: NativePty,
    tokens: Arc<Mutex<Vec<(u32, String)>>>,
}

impl PtyHost for Tap {
    fn spawn(&self, spec: &SpawnSpec) -> Result<SpawnedPty, PtyError> {
        let spawned = self.pty.spawn(spec)?;
        let token = spec.env.iter().find(|(name, _)| name == TOKEN_ENV);
        if let Some((_, token)) = token {
            let token = token.to_string_lossy().into_owned();
            self.tokens.lock().unwrap().push((spawned.control.pid(), token));
        }
        Ok(spawned)
    }
}

// ---------------------------------------------------------------------------------------
// The fixture
// ---------------------------------------------------------------------------------------

/// A runtime over the platform's pseudoterminal, with a home directory of its own. The
/// runtime is declared first: it ends every session before the home directory goes away.
struct Live {
    runtime: SessionRuntime,
    tap: Tap,
    log: Log,
    home: tempfile::TempDir,
}

/// The login environment of the live sessions: this process's, with the user directories
/// moved into `home`, everything removed that would make a shell behave differently from a
/// fresh login, and one variable a session must never inherit.
fn hermetic_env(home: &Path) -> EnvBlock {
    let mut env = EnvBlock::from_process();
    for name in [
        "PSExecutionPolicyPreference",
        "PSModulePath",
        "PROMPT",
        "PROMPT_COMMAND",
        "PS1",
        "PS0",
        "HISTCONTROL",
        "HISTIGNORE",
        "HISTFILE",
        "MSYSTEM",
        "SHLVL",
        "ENV",
        "BASH_ENV",
    ] {
        env.remove(name);
    }
    let app_data = home.join("AppData");
    env.set("USERPROFILE", home);
    env.set("HOME", home);
    env.set("APPDATA", app_data.join("Roaming"));
    env.set("LOCALAPPDATA", app_data.join("Local"));
    env.set("POWERSHELL_UPDATECHECK", "Off");
    env.set("POWERSHELL_TELEMETRY_OPTOUT", "1");
    env.set("CONSOLE_FOO", "inherited from the daemon");
    env
}

/// The fixture, or `None` (after saying why) when this machine has no usable pseudoterminal.
fn live() -> Option<Live> {
    let pty = match NativePty::native_default() {
        Ok(pty) => pty,
        Err(error) => {
            skip(&format!("{error}. On Windows run `cargo xtask conpty` once"));
            return None;
        }
    };
    let home = tempfile::Builder::new().prefix("mux-live-").tempdir().expect("temp dir");
    let documents = home.path().join("Documents");
    let app_data = home.path().join("AppData");
    for dir in [
        documents.join("PowerShell"),
        documents.join("WindowsPowerShell"),
        app_data.join("Roaming"),
        app_data.join("Local"),
        home.path().join("work"),
    ] {
        std::fs::create_dir_all(dir).expect("home layout");
    }
    // The product's own verifier: `console_shell::SessionAuth` behind `ShellAuth`.
    let tap = Tap { pty, tokens: Arc::default() };
    let mut options = RuntimeOptions::new(
        Arc::new(tap.clone()),
        Arc::new(FixedEnv(hermetic_env(home.path()))),
        Arc::new(ShellAuth),
    );
    options.parse_permits = 1;
    Some(Live { runtime: SessionRuntime::new(options), tap, log: Log::default(), home })
}

impl Live {
    fn config(&self, program: &str, args: &[&str]) -> SessionConfig {
        let mut config = config(program, args, self.home.path().join("integration"));
        config.launch.cwd = Some(EnvPath::Host(self.home.path().join("work")));
        // Wide enough that no line these tests type or expect wraps.
        config.size = (200, 30);
        config
    }

    fn start_with(
        &self,
        config: SessionConfig,
        hook: Option<EngineHook>,
    ) -> (SessionHandle, Recorder) {
        let (sink, recorder) = TestSink::new(&self.log);
        let sink = match hook {
            Some(hook) => sink.with_hook(hook),
            None => sink,
        };
        let session = spawn_session(config, Box::new(sink), &self.runtime).expect("spawned");
        recorder.wait_state_where("the session to start", |state| state != SessionState::Creating);
        (session, recorder)
    }

    fn start(&self, program: &str, args: &[&str]) -> (SessionHandle, Recorder) {
        self.start_with(self.config(program, args), None)
    }

    /// The start-up token the child with process id `pid` was started with.
    fn token_of(&self, pid: u32) -> String {
        let tokens = self.tap.tokens.lock().unwrap();
        let token = tokens.iter().find(|(started, _)| *started == pid);
        token.map(|(_, token)| token.clone()).expect("the child was started with a token")
    }

    /// Whether process `pid` exists and is the program `image`, asked from a short-lived
    /// session of its own (`tasklist` or `ps`: read-only, windowless, ended by itself).
    fn process_exists(&self, pid: u32, image: &str) -> bool {
        let (program, args): (PathBuf, Vec<String>) = if on_windows() {
            let filter = format!("PID eq {pid}");
            let args = ["/FI", filter.as_str(), "/FO", "CSV", "/NH"];
            (system32().join("tasklist.exe"), args.map(str::to_owned).to_vec())
        } else {
            let args = ["-p", &pid.to_string(), "-o", "pid=,comm="];
            (PathBuf::from("/bin/ps"), args.map(str::to_owned).to_vec())
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (session, seen) = self.start(&program.to_string_lossy(), &args);
        assert_eq!(seen.infos()[0].failure, None, "the process lister could not be started");
        seen.wait_state_where("the process lister to end", |state| state.is_terminal());
        let rows = all_rows(&session);
        session.remove().expect("exited");
        let image = image.to_ascii_lowercase();
        rows.iter().map(|row| row.to_ascii_lowercase()).any(|row| {
            let listed = if on_windows() {
                row.contains(&format!("\"{pid}\""))
            } else {
                row.split_whitespace().next() == Some(pid.to_string().as_str())
            };
            // A process id is reused; the same id for another program is not our process.
            listed && row.contains(&image)
        })
    }

    /// Waits until the process is gone (its handles close a moment after its exit).
    fn wait_gone(&self, pid: u32, image: &str) {
        wait_until(&format!("process {pid} ({image}) to be gone"), || {
            !self.process_exists(pid, image)
        });
    }

    /// Ends every session, checks the thread account, and removes the home directory.
    fn finish(self) {
        self.runtime.shutdown();
        let stats = self.runtime.stats();
        assert_eq!((stats.sessions, stats.threads), (0, 0), "{stats:?}");
        let Live { runtime, home, .. } = self;
        drop(runtime);
        // A console host on its way out can hold a file for a moment.
        let path = home.path().to_path_buf();
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::remove_dir_all(&path).is_err() && path.exists() {
            if Instant::now() > deadline {
                eprintln!("WARNING: could not delete the test home {}", path.display());
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn type_line(session: &SessionHandle, line: &str) {
    session.input(A, format!("{line}\r").into_bytes()).expect("the session takes input");
}

fn block_kinds(session: &SessionHandle) -> Vec<BlockKind> {
    query(session, |engine| engine.document().blocks().map(|block| block.envelope.kind).collect())
}

fn prompts(session: &SessionHandle) -> usize {
    block_kinds(session).iter().filter(|kind| **kind == BlockKind::Prompt).count()
}

/// Waits until the shell waits for input: with integration, the cursor is in a prompt block;
/// without, the shell has printed something.
fn wait_ready(session: &SessionHandle, integrated: bool) {
    wait_until("the shell to be ready", || {
        if integrated {
            query(session, |engine| {
                let cursor = engine.cursor().map(|(block, ..)| block);
                cursor
                    .and_then(|block| engine.document().get(block))
                    .map(|block| block.envelope.kind)
            }) == Some(BlockKind::Prompt)
        } else {
            all_rows(session).iter().any(|row| !row.trim().is_empty())
        }
    });
}

/// What a command block and its output say.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Command {
    text: Option<String>,
    exit: Option<ExitInfo>,
    trust: Trust,
    closed: bool,
    output: Vec<String>,
}

fn commands(session: &SessionHandle) -> Vec<Command> {
    query(session, |engine| {
        let cols = engine.size().0;
        let blocks: Vec<_> = engine.document().blocks().cloned().collect();
        let mut commands = Vec::new();
        for block in blocks.iter().filter(|block| block.envelope.kind == BlockKind::Command) {
            let record = block.command.as_ref();
            let mut output = Vec::new();
            for child in
                blocks.iter().filter(|child| child.envelope.parent == Some(block.envelope.id))
            {
                let rows = engine.rows(child.envelope.id, cols, 0, 10_000).unwrap_or_default();
                output.extend(rows.into_iter().map(|row| row.text));
            }
            commands.push(Command {
                text: record.and_then(|record| record.command.clone()).map(|text| text.value),
                exit: record.and_then(|record| record.exit).map(|exit| exit.value),
                trust: block.envelope.trust,
                closed: block.envelope.lifecycle != console_domain::BlockLifecycle::Active,
                output,
            });
        }
        commands
    })
}

/// Waits for the closed command block whose text is `text`.
fn wait_command(session: &SessionHandle, text: &str) -> Command {
    wait_for(&format!("the command {text:?} to end"), || {
        commands(session)
            .into_iter()
            .find(|command| command.text.as_deref() == Some(text) && command.closed)
    })
}

// ---------------------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------------------

/// A skipped live test passes without testing anything; this one fails instead, so that a
/// run without a usable pseudoterminal is never green (the convention of `console-pty`).
#[test]
fn the_native_pty_is_available_or_the_live_tests_were_skipped() {
    if let Err(error) = NativePty::native_default() {
        panic!("the live session tests were SKIPPED in this run: {error}");
    }
    assert!(plain_shell().is_some(), "no plain shell on this machine");
}

/// Required test 1, and the environment rule: spawn, `Running`, type, see the output, exit
/// with code 0, and the history stays readable.
#[test]
fn a_shell_runs_a_typed_command_and_exits_with_its_code() {
    let Some(fx) = live() else { return };
    let shell = plain_shell().expect("checked by the sentinel test");
    let (session, seen) = fx.start(&shell, &[]);
    let running = session.info();
    assert_eq!(running.state, SessionState::Running, "{running:?}");
    assert!(running.pid.is_some());
    // cmd gets its prompt markers and the UTF-8 code page; `sh` is unknown and starts as is.
    let integrated = on_windows();
    let expected = if integrated {
        LaunchPath::Integrated(IntegrationLevel::Partial)
    } else {
        LaunchPath::Plain(PlainReason::NotAvailable)
    };
    assert_eq!(running.launch, Some(expected));
    // Neither has a verified channel: cmd has no script that could take a token.
    assert_eq!(running.verification, SessionVerification::Unavailable);
    wait_ready(&session, integrated);

    type_line(&session, "echo hi");
    wait_for_row(&session, "the output of echo", |row| row == "hi");

    // The session has its own id, and nothing of the daemon's `CONSOLE_*` variables.
    let id = session.id().to_string();
    if on_windows() {
        type_line(&session, "echo [%CONSOLE_FOO%][%CONSOLE_SESSION_ID%][%TERM_PROGRAM%]");
        let expected = format!("[%CONSOLE_FOO%][{id}][Console]");
        wait_for_row(&session, "the environment", |row| row == expected);
    } else {
        type_line(&session, "echo \"[${CONSOLE_FOO-unset}][$CONSOLE_SESSION_ID][$TERM_PROGRAM]\"");
        let expected = format!("[unset][{id}][Console]");
        wait_for_row(&session, "the environment", |row| row == expected);
    }

    type_line(&session, "exit");
    let exited = seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    assert!(!exited.output_incomplete);
    assert_eq!(seen.states(), [SessionState::Running, SessionState::Exited(ExitStatus::Code(0))]);
    // History is readable after the exit, and every block is closed.
    let rows = all_rows(&session);
    assert!(rows.iter().any(|row| row == "hi"), "{rows:?}");
    assert_eq!(query(&session, |engine| engine.document().open_region_count()), 0);
    assert!(session.input(A, b"x".to_vec()).is_err(), "an exited session takes no input");
    if integrated {
        // cmd reports at the prompt level: the working directory, unverified.
        let cwd = session.info().cwd.expect("cmd's prompt reports the directory");
        assert_eq!(cwd.trust, Trust::Unverified);
        assert!(cwd.path.ends_with("work"));
    }
    fx.finish();
}

/// Required test 2 with Git Bash (or the system's bash): prompt, command, and exit-code
/// blocks from the verified channel.
#[test]
fn an_integrated_bash_reports_prompt_command_and_exit_code_blocks() {
    let Some(fx) = live() else { return };
    let Some(bash) = bash() else { return skip("bash is not installed") };
    let (session, seen) = fx.start(&bash, &[]);
    let info = session.info();
    assert_eq!(info.state, SessionState::Running, "{info:?}");
    assert_eq!(
        info.launch,
        Some(LaunchPath::Integrated(IntegrationLevel::Full)),
        "STOP: the integrated launch was not taken; if it was refused, report it and try nothing"
    );
    wait_ready(&session, true);
    // The shell announced itself under its start-up token; from then on it is verified.
    assert_eq!(session.info().verification, SessionVerification::Verified);

    let typed = Instant::now();
    let prompts_before = prompts(&session);
    type_line(&session, "echo hi");
    let command = wait_command(&session, "echo hi");
    wait_until("the next prompt", || prompts(&session) > prompts_before);
    eprintln!("bash prompt to prompt (indicative): {:?}", typed.elapsed());
    assert_eq!(command.exit, Some(ExitInfo::Code(0)));
    assert_eq!(command.trust, Trust::Verified);
    assert_eq!(command.output, ["hi"]);

    wait_ready(&session, true);
    type_line(&session, "(exit 3)");
    assert_eq!(wait_command(&session, "(exit 3)").exit, Some(ExitInfo::Code(3)));

    // The shell reported its directory on the verified channel.
    let cwd = session.info().cwd.expect("reported");
    assert_eq!(cwd.trust, Trust::Verified);
    assert!(cwd.path.ends_with("work"), "the session started where it was told to");
    // The secret is gone from the environment of what the shell starts.
    wait_ready(&session, true);
    type_line(&session, "echo \"[${CONSOLE_BOOTSTRAP_TOKEN-unset}][${CONSOLE_FOO-unset}]\"");
    wait_for_row(&session, "the environment", |row| row == "[unset][unset]");

    wait_ready(&session, true);
    type_line(&session, "exit");
    let exited = seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    // The end of the shell is the end of the channel, not a loss of trust.
    assert_eq!(exited.verification, SessionVerification::Ended);
    assert!(seen.losses().is_empty());
    assert_eq!(wait_command(&session, "exit").trust, Trust::Verified, "the last command too");
    fx.finish();
}

/// Required test 2 with Windows PowerShell: PSReadLine and the console host ask for the
/// cursor position at every prompt; the session answers within the turn, so a prompt does
/// not cost the half second an unanswered request does (ADR-015).
#[test]
fn an_integrated_powershell_gets_its_cursor_requests_answered() {
    let Some(fx) = live() else { return };
    let Some(powershell) = windows_powershell() else {
        return skip("Windows PowerShell exists on Windows only");
    };
    let (session, seen) = fx.start(&powershell, &["-NoLogo"]);
    let info = session.info();
    assert_eq!(info.state, SessionState::Running, "{info:?}");
    assert_eq!(
        info.launch,
        Some(LaunchPath::Integrated(IntegrationLevel::Full)),
        "STOP: the integrated launch was not taken; if it was refused, report it and try nothing"
    );
    wait_ready(&session, true);
    assert!(session.stats().reply_bytes_written > 0, "the cursor requests were answered");

    type_line(&session, "echo hi");
    let command = wait_command(&session, "echo hi");
    assert_eq!((command.exit, command.trust), (Some(ExitInfo::Code(0)), Trust::Verified));
    assert!(command.output.iter().any(|row| row == "hi"), "{command:?}");

    // Prompt to prompt, five times: an empty line each.
    let mut times = Vec::new();
    for _ in 0..5 {
        wait_ready(&session, true);
        let before = prompts(&session);
        let typed = Instant::now();
        type_line(&session, "");
        wait_until("the next prompt", || prompts(&session) > before);
        times.push(typed.elapsed());
    }
    eprintln!("powershell prompt to prompt (indicative; the machine is shared): {times:?}");
    assert_eq!(session.info().verification, SessionVerification::Verified);

    // Another holder of the start-up token announces itself (here: a line of program output
    // that the test makes the shell print). Nobody can tell which sender is the shell, so
    // the session loses verification, with the reason, and carries on.
    let token = fx.token_of(info.pid.expect("running"));
    wait_ready(&session, true);
    type_line(
        &session,
        &format!(
            "Write-Host -NoNewline \"$([char]27)]7711;{token};H;powershell;$PID;2;full;\
             n=00112233445566778899aabbccddeeff$([char]7)\""
        ),
    );
    let lost = SessionVerification::Lost(VerificationLoss::ConflictingHello);
    let after = seen.wait_info("the conflicting hello", |info| info.verification == lost);
    assert_eq!(after.state, SessionState::Running);
    assert_eq!(seen.losses(), [VerificationLoss::ConflictingHello]);
    // The label is withdrawn from what the session reported before, content untouched.
    let earlier = wait_command(&session, "echo hi");
    assert_eq!((earlier.trust, earlier.exit), (Trust::Unverified, Some(ExitInfo::Code(0))));
    // Still a working shell; what it reports now is no longer verified.
    type_line(&session, "echo after");
    wait_for_row(&session, "the output", |row| row == "after");
    let verified_after = commands(&session).into_iter().any(|command| {
        command.text.as_deref() == Some("echo after") && command.trust == Trust::Verified
    });
    assert!(!verified_after, "no verified block after the loss");
    // Neither secret is in anything the session reports.
    assert!(!format!("{:?}", seen.infos()).contains(&token));

    type_line(&session, "exit");
    seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    assert_eq!(session.info().verification, lost);
    fx.finish();
}

/// Required test 3, the real-shell smoke test: two clients type whole lines at the same
/// time; every line arrives whole, and in the order of the sequence numbers.
#[test]
fn two_clients_typing_at_once_never_interleave_inside_a_line() {
    const LINES: usize = 12;
    let Some(fx) = live() else { return };
    let shell = plain_shell().expect("checked by the sentinel test");
    let (session, seen) = fx.start(&shell, &[]);
    wait_ready(&session, on_windows());
    let accepted: Vec<(u64, String)> = std::thread::scope(|scope| {
        let clients: Vec<_> = (0..2u64)
            .map(|client| {
                let session = &session;
                scope.spawn(move || {
                    (0..LINES)
                        .map(|index| {
                            let word = format!("c{client}w{index:02}");
                            let line = format!("echo {word}\r").into_bytes();
                            let seq = session.input(ClientId(client), line).expect("accepted");
                            std::thread::yield_now();
                            (seq.0, word)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        clients.into_iter().flat_map(|client| client.join().expect("no panic")).collect()
    });
    let mut in_sequence = accepted.clone();
    in_sequence.sort();
    let expected: Vec<String> = in_sequence.into_iter().map(|(_, word)| word).collect();
    let is_word = |row: &str| row.len() == 5 && row.starts_with('c') && row.as_bytes()[2] == b'w';
    wait_until("every line to be executed", || {
        all_rows(&session).iter().filter(|row| is_word(row)).count() == 2 * LINES
    });
    // The shell executed whole lines, in the order of the sequence numbers.
    let printed: Vec<String> = all_rows(&session).into_iter().filter(|row| is_word(row)).collect();
    assert_eq!(printed, expected);
    type_line(&session, "exit");
    seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    fx.finish();
}

/// Required test 6: the graceful end of a shell that honours it.
#[test]
fn a_graceful_end_closes_the_shell_and_leaves_no_process() {
    let Some(fx) = live() else { return };
    let shell = plain_shell().expect("checked by the sentinel test");
    let (session, seen) = fx.start(&shell, &[]);
    wait_ready(&session, on_windows());
    let pid = session.info().pid.expect("running");
    let image = if on_windows() { "cmd.exe" } else { "sh" };
    assert!(fx.process_exists(pid, image), "the shell runs");

    let asked = Instant::now();
    session.terminate(false).expect("accepted");
    let exited = seen.wait_state_where("the end", |state| state.is_terminal());
    eprintln!("graceful end took {:?} (indicative)", asked.elapsed());
    // Ended by the hang-up, never by the forced end.
    assert_eq!(exited.state, SessionState::Exited(ExitStatus::Signaled(1)));
    assert_eq!(seen.states()[..2], [SessionState::Running, SessionState::Terminating]);
    assert!(asked.elapsed() < Duration::from_secs(5), "the grace was not needed");
    fx.wait_gone(pid, image);
    // Only the worker of the exited session is left (the listers' workers end by themselves).
    wait_until("the threads of the process listers to end", || fx.runtime.stats().threads == 1);
    assert_eq!(fx.runtime.stats().sessions, 1);
    fx.finish();
}

/// Required test 6: the forced end takes the shell and everything it started (the job on
/// Windows, the process group elsewhere). Git Bash is two processes by itself, a launcher
/// and the shell; the test adds a child that would otherwise run for twenty seconds.
#[test]
fn a_forced_end_takes_the_shell_and_what_it_started() {
    let Some(fx) = live() else { return };
    let Some(bash) = bash() else { return skip("bash is not installed") };
    let (session, seen) = fx.start(&bash, &[]);
    assert_eq!(session.info().launch, Some(LaunchPath::Integrated(IntegrationLevel::Full)));
    wait_ready(&session, true);
    // The shell says which processes these are; nothing is looked up by name.
    type_line(
        &session,
        if on_windows() {
            "sleep 20 & echo \"pids:$(cat /proc/$$/winpid):$(cat /proc/$!/winpid):\""
        } else {
            "sleep 20 & echo \"pids:$$:$!:\""
        },
    );
    let row = wait_for("the process ids", || {
        all_rows(&session)
            .into_iter()
            .find(|row| row.starts_with("pids:") && row.ends_with(':') && !row.contains('$'))
    });
    let pids: Vec<u32> = row.split(':').filter_map(|field| field.parse().ok()).collect();
    assert_eq!(pids.len(), 2, "{row}");
    let (shell_pid, child_pid) = (pids[0], pids[1]);
    let started = session.info().pid.expect("running");
    assert!(fx.process_exists(shell_pid, "bash"), "the shell runs");
    assert!(fx.process_exists(child_pid, "sleep"), "its child runs");

    let asked = Instant::now();
    session.terminate(true).expect("accepted");
    let exited = seen.wait_state_where("the end", |state| state.is_terminal());
    eprintln!("forced end took {:?} (indicative)", asked.elapsed());
    assert_eq!(exited.state, SessionState::Exited(ExitStatus::Signaled(9)));
    assert!(!exited.output_incomplete, "the output was read to its end");
    for (pid, image) in [(started, "bash"), (shell_pid, "bash"), (child_pid, "sleep")] {
        fx.wait_gone(pid, image);
    }
    fx.finish();
}

/// Required test 6: a shell that was told to ignore the hang-up does not outlast the grace.
/// Which step ended it cannot be seen from outside a real pseudoterminal (the scripted one
/// proves the forced step); what is asserted is the bound and that nothing is left.
#[test]
fn a_shell_that_ignores_the_hang_up_does_not_outlast_the_grace() {
    const GRACE: Duration = Duration::from_secs(1);
    let Some(fx) = live() else { return };
    let Some(bash) = bash() else { return skip("bash is not installed") };
    let mut config = fx.config(&bash, &[]);
    config.limits.terminate_grace = GRACE;
    let (session, seen) = fx.start_with(config, None);
    wait_ready(&session, true);
    type_line(&session, "trap '' HUP");
    wait_command(&session, "trap '' HUP");
    wait_ready(&session, true);
    let pid = session.info().pid.expect("running");

    let asked = Instant::now();
    session.terminate(false).expect("accepted");
    let exited = seen.wait_state_where("the end", |state| state.is_terminal());
    let took = asked.elapsed();
    eprintln!("ended {:?} after the request as {:?} (indicative)", took, exited.state);
    assert!(matches!(exited.state, SessionState::Exited(ExitStatus::Signaled(1 | 9))));
    // Windows itself ends a process stuck in its close handler after five seconds; the
    // session's own bound is the grace, and it is the one that held.
    assert!(took < GRACE + Duration::from_secs(3), "{took:?}");
    fx.wait_gone(pid, "bash");
    fx.finish();
}

/// The line the bounded generator prints for `index`.
fn generated(index: usize) -> String {
    format!("L{index}-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789")
}

/// The line that makes the shell print `lines` generated lines and stop.
fn generator(lines: usize) -> String {
    let payload = &generated(0)[2..];
    if on_windows() {
        format!("for /L %i in (1,1,{lines}) do @echo L%i{payload}")
    } else {
        format!("i=1; while [ $i -le {lines} ]; do echo \"L$i{payload}\"; i=$((i+1)); done")
    }
}

fn generated_rows(session: &SessionHandle) -> Vec<String> {
    let payload = &generated(0)[2..];
    all_rows(session)
        .into_iter()
        .filter(|row| row.starts_with('L') && row.ends_with(payload) && !row.contains(' '))
        .collect()
}

/// Required test 7: a shell that prints without pause against a consumer that has stopped.
/// The reader pauses, the unparsed output stays within its bound, and when the consumer
/// goes on, every line arrives, in order, and the shell finishes.
#[test]
fn a_flood_is_held_back_at_the_budget_and_arrives_complete() {
    const LINES: usize = 4000;
    const BUDGET: usize = 16 * 1024;
    let Some(fx) = live() else { return };
    let shell = plain_shell().expect("checked by the sentinel test");
    let stalled = Arc::new(AtomicBool::new(false));
    let hook: EngineHook = {
        let stalled = Arc::clone(&stalled);
        Box::new(move |_, _| {
            let deadline = Instant::now() + PATIENCE;
            while stalled.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    };
    let mut config = fx.config(&shell, &[]);
    config.limits.output_budget_bytes = BUDGET;
    config.limits.parse_quantum_bytes = 2 * 1024;
    let (session, seen) = fx.start_with(config, Some(hook));
    wait_ready(&session, on_windows());

    // The consumer stops; the generator starts: a fixed number of lines, about 260 KiB.
    stalled.store(true, Ordering::SeqCst);
    type_line(&session, &generator(LINES));
    wait_until("the reader to pause", || session.stats().reader_paused);
    let paused = session.stats();
    assert!(paused.unparsed_bytes >= BUDGET && paused.unparsed_bytes <= BUDGET + READ_CHUNK);
    // Nothing more is read while the consumer is stopped: the shell is blocked on its write.
    std::thread::sleep(Duration::from_millis(500));
    let still = session.stats();
    assert_eq!((still.bytes_read, still.reader_paused), (paused.bytes_read, true));
    // (The document cannot be asked now: the worker is the consumer that has stopped.)

    stalled.store(false, Ordering::SeqCst);
    let last = generated(LINES);
    wait_for_row(&session, "the last generated line", |row| row == last);
    type_line(&session, "exit");
    seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));

    let rows = generated_rows(&session);
    assert_eq!(rows.len(), LINES, "every line, once");
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(*row, generated(index + 1));
    }
    let stats = session.stats();
    assert_eq!(stats.bytes_read, stats.bytes_parsed, "nothing was dropped");
    // Most of the output came after the pause: the shell was held back, not finished.
    assert!(stats.bytes_read > 2 * paused.bytes_read, "{stats:?}");
    assert!(stats.unparsed_peak <= BUDGET + READ_CHUNK, "{stats:?}");
    assert!(stats.reader_pauses >= 1);
    eprintln!(
        "flood: {} bytes, {} pauses, peak {} unparsed",
        stats.bytes_read, stats.reader_pauses, stats.unparsed_peak
    );
    fx.finish();
}

/// Required test 8, the real-shell run (indicative): one shell floods while a keystroke is
/// echoed in another; with one parse permit both go through the same round robin.
#[test]
fn an_echo_is_not_starved_by_another_sessions_flood() {
    let Some(fx) = live() else { return };
    let shell = plain_shell().expect("checked by the sentinel test");
    let (noisy, noisy_seen) = fx.start(&shell, &[]);
    let (quiet, quiet_seen) = fx.start(&shell, &[]);
    wait_ready(&noisy, on_windows());
    wait_ready(&quiet, on_windows());

    type_line(&noisy, &generator(6000));
    wait_until("the flood to be under way", || generated_rows(&noisy).len() > 200);
    let mut latencies = Vec::new();
    for round in 0..5 {
        let word = format!("k{round}echo");
        let typed = Instant::now();
        type_line(&quiet, &format!("echo {word}"));
        wait_for_row(&quiet, "the echo", |row| row == word);
        latencies.push(typed.elapsed());
    }
    let flooding = generated_rows(&noisy).len() < 6000;
    eprintln!(
        "echo latency during a flood (indicative; flood still running at the end: {flooding}): \
         {latencies:?}; turns: {}",
        fx.runtime.stats().turns
    );
    // The bound that is stated is in turns (see the scripted test); in time, on a shared
    // machine, only gross starvation is asserted.
    assert!(latencies.iter().all(|latency| *latency < Duration::from_secs(10)), "{latencies:?}");

    let last = generated(6000);
    wait_for_row(&noisy, "the end of the flood", |row| row == last);
    for (session, seen) in [(&noisy, &noisy_seen), (&quiet, &quiet_seen)] {
        type_line(session, "exit");
        seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    }
    fx.finish();
}

/// Required test 10: a running, quiet session costs nothing. No session thread comes out of
/// its wait, and the whole process (this test's thread sleeps too) uses no processor time.
#[test]
fn an_idle_shell_uses_no_processor_time() {
    const WINDOW: Duration = Duration::from_secs(3);
    let Some(fx) = live() else { return };
    let shell = plain_shell().expect("checked by the sentinel test");
    let (session, seen) = fx.start(&shell, &[]);
    wait_ready(&session, on_windows());
    wait_until("the session to settle", || {
        let before = session.stats();
        std::thread::sleep(Duration::from_millis(300));
        before == session.stats()
    });

    let counters = (session.stats(), fx.runtime.stats());
    let cpu = cpu_time::ProcessTime::now();
    std::thread::sleep(WINDOW);
    let used = cpu.elapsed();
    assert_eq!((session.stats(), fx.runtime.stats()), counters, "a thread woke up");
    eprintln!("process CPU time over {WINDOW:?} with one idle session: {used:?}");
    // One percent of one processor would be 30 ms.
    assert!(used < Duration::from_millis(30), "{used:?} of processor time while idle");
    assert_eq!(seen.states(), [SessionState::Running]);
    fx.finish();
}

/// Required test 11: handles are not the session; the runtime's shutdown ends every session
/// and leaves no process.
#[test]
fn shutdown_ends_shells_whose_handles_were_dropped() {
    let Some(fx) = live() else { return };
    let shell = plain_shell().expect("checked by the sentinel test");
    let image = if on_windows() { "cmd.exe" } else { "sh" };
    let mut pids = Vec::new();
    for _ in 0..2 {
        let (session, _seen) = fx.start(&shell, &[]);
        wait_ready(&session, on_windows());
        pids.push((session.id(), session.info().pid.expect("running")));
    }
    // No handle is left. The sessions run on.
    std::thread::sleep(Duration::from_millis(300));
    for (id, pid) in &pids {
        let session = fx.runtime.session(*id).expect("still registered");
        assert_eq!(session.info().state, SessionState::Running);
        assert!(fx.process_exists(*pid, image));
    }
    // A second runtime outlives the first, to look at the process table afterwards.
    let observer = live().expect("the pseudoterminal was available a moment ago");
    fx.finish();
    for (_, pid) in pids {
        observer.wait_gone(pid, image);
    }
    observer.finish();
}

/// What the recording sink and the session report never contains what was typed or printed.
#[test]
fn debug_output_of_a_live_session_shows_no_terminal_text() {
    let Some(fx) = live() else { return };
    let shell = plain_shell().expect("checked by the sentinel test");
    let (session, seen) = fx.start(&shell, &[]);
    wait_ready(&session, on_windows());
    let title = if on_windows() {
        "title secret-title-text"
    } else {
        "printf '\\033]2;secret-title-text\\007'"
    };
    type_line(&session, title);
    let info = seen.wait_info("the title", |info| {
        info.title.as_deref().is_some_and(|title| title.contains("secret-title-text"))
    });
    let shown = format!("{info:?} {session:?} {:?} {:?}", session.stats(), fx.runtime);
    assert!(!shown.contains("secret-title-text"), "{shown}");
    // Nor a path: not the reported working directory, not the home directory.
    let home = fx.home.path().file_name().expect("named").to_string_lossy().into_owned();
    assert!(!shown.contains(&home), "{shown}");
    type_line(&session, "exit");
    seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    fx.finish();
}
