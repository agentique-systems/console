//! The session host's WSL2 launch (spec §6.10, ADR-116) on machines without WSL2:
//! `console_host::kernel::spawn_wsl` with a stand-in for `wsl.exe` (`wsl-standin`, a fixture of
//! `console-wsl-agent`).
//!
//! * On every platform the stand-in plays the distribution and a scripted agent (`script`
//!   mode): install, checksum, start, the A-1 relay, fallback selection, and `Lost(WslStopped)`.
//! * On Linux it can also run the real commands (`exec` mode): the real check and install
//!   scripts and the real agent, with bash and zsh at Full level through the POSIX scripts.
//!
//! The stand-in and the agent are binaries of `console-wsl-agent`; build them with this suite
//! (`nextest run -p console-host -p console-wsl-agent`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::kernel::{
    FailureReason, KernelExit, KernelLevel, LaunchSpec, LostReason, TerminalSize,
};
use console_host::kernel::{
    CHANNEL_LINES, ChannelEvent, Event, Kernel, SpawnContext, StartResult, Starting, WslSetup,
    offer_wsl_crop, spawn_wsl, start_wsl,
};
use console_host::output::{Output, output_queue};
use console_kernel::{HostMessage, ShellMessage, Token};
use console_pty::wsl::launch::{Timeouts, WslLauncher};
use console_pty::wsl::protocol::{CROP_WINDOW, Direction, Spawn, Translation};
use console_pty::wsl::{
    Agent, AgentCommand, AgentEnd, Cancel, CropEvent, FallbackReason, KILL_DEADLINE,
};
use console_session::Integration;
use tokio::sync::mpsc;

const TIMEOUT: Duration = Duration::from_secs(60);

/// The directory Cargo puts the profile's executables in.
fn profile_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("the test binary's path");
    let dir = exe.parent().expect("a directory").to_path_buf();
    if dir.file_name().is_some_and(|name| name == "deps") {
        dir.parent().expect("a profile directory").to_path_buf()
    } else {
        dir
    }
}

fn fixture(name: &str) -> PathBuf {
    let path = profile_dir().join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.is_file(),
        "{} is missing: build it with this suite (nextest run -p console-host -p console-wsl-agent)",
        path.display()
    );
    path
}

/// A sandbox for one test: the stand-in's directories and log.
struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Result<Sandbox> {
        Ok(Sandbox { dir: tempfile::tempdir()? })
    }

    fn share(&self) -> PathBuf {
        self.dir.path().join("share")
    }

    fn log_path(&self) -> PathBuf {
        self.dir.path().join("standin.log")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    /// The commands the stand-in was given, one word each: `check`, `install`, `cleanup`,
    /// `start`, `spawn`, `fallback`.
    fn steps(&self) -> Vec<String> {
        self.log()
            .lines()
            .filter_map(|line| {
                if let Some(args) = line.strip_prefix("wsl ") {
                    if !args.contains("--exec") {
                        return Some("fallback".to_owned());
                    }
                    if args.contains("/bin/sh | -c") {
                        return Some(
                            if args.contains("wc -c") {
                                "check"
                            } else if args.contains("mv -f") {
                                "install"
                            } else {
                                "cleanup"
                            }
                            .to_owned(),
                        );
                    }
                    return None;
                }
                line.split_whitespace()
                    .next()
                    .filter(|word| ["start", "spawn"].contains(word))
                    .map(str::to_owned)
            })
            .collect()
    }

    /// A setup with the stand-in in `script` mode, the agent `agent`, and `vars`.
    fn script(&self, agent: &Path, vars: &[(&str, &str)]) -> WslSetup {
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        env.push(("WSL_STANDIN_MODE".into(), "script".into()));
        env.push(("WSL_STANDIN_DIR".into(), self.share().into_os_string()));
        env.push(("WSL_STANDIN_LOG".into(), self.log_path().into_os_string()));
        env.extend(vars.iter().map(|(name, value)| (OsString::from(name), OsString::from(value))));
        WslSetup {
            launcher: WslLauncher { program: fixture("wsl-standin"), env },
            agent: agent.to_path_buf(),
            cli: agent.with_file_name("no-console"),
            timeouts: Timeouts {
                check: Duration::from_secs(30),
                install: Duration::from_secs(30),
                hello: Duration::from_secs(30),
            },
        }
    }

    /// A stand-in agent binary: any bytes do, the scripted agent plays it.
    fn fake_agent(&self) -> Result<PathBuf> {
        let path = self.dir.path().join("console-wsl-agent");
        let bytes: Vec<u8> = (0..20_000u32).map(|n| (n * 7 % 251) as u8).collect();
        std::fs::write(&path, bytes)?;
        Ok(path)
    }
}

fn launch(program: &str, level: KernelLevel) -> LaunchSpec {
    LaunchSpec {
        env: ExecEnv::Wsl { distro: "Test-24.04".into() },
        program: program.into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level,
    }
}

/// What the terminal wrote, and whether its output ended; shared with the collecting thread.
type Seen = Arc<(Mutex<(Vec<u8>, bool)>, Condvar)>;

/// What the kernel's threads hand over, collected for the test.
struct Collected {
    output: Seen,
    events: std::sync::mpsc::Receiver<Event>,
    lines: std::sync::mpsc::Receiver<ChannelEvent>,
}

impl Collected {
    fn wait_for(&self, text: &str) -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        let (lock, changed) = &*self.output;
        let mut output = lock.lock().unwrap();
        loop {
            if output.0.windows(text.len()).any(|window| window == text.as_bytes()) {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !output.1 && !left.is_zero(),
                "no {text:?} in {:?}",
                String::from_utf8_lossy(&output.0)
            );
            output = changed.wait_timeout(output, left).unwrap().0;
        }
    }

    /// The terminal output so far, as text.
    fn text(&self) -> String {
        let (lock, _) = &*self.output;
        String::from_utf8_lossy(&lock.lock().unwrap().0).into_owned()
    }

    fn wait_end(&self) -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        let (lock, changed) = &*self.output;
        let mut output = lock.lock().unwrap();
        while !output.1 {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "the output did not end");
            output = changed.wait_timeout(output, left).unwrap().0;
        }
        Ok(())
    }

    fn exit(&self) -> Result<KernelExit> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left).context("no exit")? {
                Event::Exited(exit) => return Ok(exit),
                Event::Written(_) => {}
            }
        }
    }

    fn message(&self) -> Result<ShellMessage> {
        match self.lines.recv_timeout(Duration::from_secs(90)).context("no channel line")? {
            ChannelEvent::Line(_, Ok(line)) => Ok(ShellMessage::decode_bytes(&line)?),
            ChannelEvent::Line(_, Err(error)) => bail!("a bad channel line: {error}"),
            ChannelEvent::Closed(_) => bail!("the channel closed"),
        }
    }
}

/// A started WSL2 kernel, its integration, and what its threads hand over.
type Started = (Kernel, Option<Integration>, Collected);

/// Starts `launch` through `setup`, with the kernel's threads handing over to a collector.
fn start(launch: &LaunchSpec, setup: &WslSetup) -> Result<Started, FailureReason> {
    let (context, collected) = collector();
    let size = TerminalSize::new(80, 24).expect("a valid size");
    let (kernel, integration) = spawn_wsl(launch, size, context, setup)?;
    Ok((kernel, integration, collected))
}

/// Starts `launch` through `setup` on a thread of its own, as the session host does.
fn start_async(launch: &LaunchSpec, setup: &WslSetup) -> (Starting, Collected) {
    let (context, collected) = collector();
    let size = TerminalSize::new(80, 24).expect("a valid size");
    (start_wsl(launch, size, context, setup.clone()), collected)
}

/// The result of a start on a thread of its own, within `timeout`.
fn started(starting: &mut Starting, timeout: Duration) -> Result<StartResult> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(result) = starting.try_finished() {
            return Ok(result);
        }
        ensure!(Instant::now() < deadline, "the start did not finish within {timeout:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until `sandbox`'s log has `text`.
fn wait_log(sandbox: &Sandbox, text: &str) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    while !sandbox.log().contains(text) {
        ensure!(Instant::now() < deadline, "no {text:?} in the log: {}", sandbox.log());
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Waits until the process holding the lock on `path` (the stand-in's `WSL_STANDIN_LOCK`) is
/// gone: its lock is released only when it ends.
fn wait_gone(path: &Path) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    let file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        ensure!(Instant::now() < deadline, "the stand-in's process is still running");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A spawn context whose senders hand over to a collector.
fn collector() -> (SpawnContext<'static>, Collected) {
    let (output_tx, output_rx) = output_queue();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<Event>();
    let (lines_tx, mut lines_rx) = mpsc::channel::<ChannelEvent>(CHANNEL_LINES);
    let context = SpawnContext {
        kernel_session: KernelSessionId::new(),
        integration_dir: None,
        output: output_tx,
        events: event_tx,
        lines: lines_tx,
        crop: None,
        channel: "test",
    };
    let output = Arc::new((Mutex::new((Vec::new(), false)), Condvar::new()));
    let collected = Arc::clone(&output);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(async {
            loop {
                output_rx.ready().await;
                let Some(chunk) = output_rx.try_take() else { continue };
                let (lock, changed) = &*collected;
                let mut output = lock.lock().unwrap();
                let end = matches!(chunk, Output::End);
                match chunk {
                    Output::Bytes(bytes) | Output::TransportStart(bytes) => output.0.extend(bytes),
                    Output::End => output.1 = true,
                }
                changed.notify_all();
                if end {
                    return;
                }
            }
        });
    });
    let (events_tx, events) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Some(event) = event_rx.blocking_recv() {
            if events_tx.send(event).is_err() {
                return;
            }
        }
    });
    let (lines_std, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Some(line) = lines_rx.blocking_recv() {
            if lines_std.send(line).is_err() {
                return;
            }
        }
    });
    (context, Collected { output, events, lines })
}

#[test]
fn the_agent_is_installed_verified_started_and_relays() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let setup = sandbox.script(&agent, &[]);
    let (kernel, integration, collected) = start(&launch("", KernelLevel::Full), &setup)
        .map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    // The user's default shell from the agent's hello; `/bin/sh` has no integration: Raw.
    ensure!(integration.is_none());
    ensure!(kernel.wsl_fallback().is_none());
    ensure!(kernel.wsl_identity() == Some(("standin", "/bin/sh")));
    collected.wait_for("standin kernel /bin/sh")?;
    // After an install, older copies are removed on a thread of the host's own.
    let deadline = Instant::now() + TIMEOUT;
    while !sandbox.steps().iter().any(|step| step == "cleanup") {
        ensure!(Instant::now() < deadline, "no cleanup: {:?}", sandbox.steps());
        std::thread::sleep(Duration::from_millis(50));
    }
    let steps: Vec<String> = sandbox.steps().into_iter().filter(|step| step != "cleanup").collect();
    ensure!(steps == ["check", "install", "check", "start", "spawn"], "{steps:?}");
    // Exactly the agent's bytes are installed, under the versioned name.
    let installed: Vec<_> = std::fs::read_dir(sandbox.share())?.collect::<Result<_, _>>()?;
    ensure!(installed.len() == 1);
    ensure!(std::fs::read(installed[0].path())? == std::fs::read(&agent)?);
    ensure!(installed[0].file_name().to_string_lossy().starts_with("console-wsl-agent-"));

    kernel.write(b"hello agent\r".to_vec(), None);
    collected.wait_for("echo: hello agent")?;
    kernel.resize(TerminalSize::new(100, 40).expect("a valid size"));
    collected.wait_for("resized 100x40")?;
    kernel.interrupt();
    collected.wait_for("^C")?;
    let translated = kernel.wsl_translate(Direction::ToWindows, b"/home/standin");
    ensure!(
        matches!(translated, Some(Ok(Translation::Path(ref path))) if path == b"/mnt/c/standin"),
        "{translated:?}"
    );
    kernel.write(b"exit 3\r".to_vec(), None);
    ensure!(collected.exit()? == KernelExit::Code(3));
    collected.wait_end()?;
    ensure!(kernel.lost().is_none());
    drop(kernel);

    // The next start verifies the copy again and installs nothing.
    std::fs::remove_file(sandbox.log_path())?;
    let (kernel, _, collected) = start(&launch("", KernelLevel::Raw), &setup)
        .map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    collected.wait_for("standin kernel /bin/sh")?;
    ensure!(sandbox.steps() == ["check", "start", "spawn"], "{:?}", sandbox.steps());
    kernel.kill();
    ensure!(collected.exit()? == KernelExit::Signal(9));
    Ok(())
}

/// A copy under the agent's name with other bytes (a larger one: refused from its size line,
/// so its reader stops early) is installed again before anything starts.
#[test]
fn a_stale_copy_under_the_agents_name_is_replaced_before_the_start() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let bytes = std::fs::read(&agent)?;
    let arch = console_pty::wsl::AgentArch::of_this_machine().context("an agent architecture")?;
    let name = console_pty::wsl::AgentBinary::new(arch, env!("CARGO_PKG_VERSION"), bytes.clone())?
        .file_name();
    std::fs::create_dir_all(sandbox.share())?;
    std::fs::write(sandbox.share().join(&name), vec![0x7f; 4 * 1024 * 1024])?;
    let setup = sandbox.script(&agent, &[]);
    let (kernel, _, collected) = start(&launch("", KernelLevel::Raw), &setup)
        .map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    collected.wait_for("standin kernel")?;
    let steps: Vec<String> = sandbox.steps().into_iter().filter(|step| step != "cleanup").collect();
    ensure!(steps == ["check", "install", "check", "start", "spawn"], "{steps:?}");
    ensure!(std::fs::read(sandbox.share().join(&name))? == bytes, "the stale copy was replaced");
    kernel.kill();
    Ok(())
}

#[test]
fn an_agent_that_vanishes_leaves_the_session_lost() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let setup = sandbox.script(&agent, &[]);
    let (kernel, _, collected) = start(&launch("/bin/zsh", KernelLevel::Raw), &setup)
        .map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    collected.wait_for("standin kernel /bin/zsh")?;
    // The agent's stream ends without an exit report, as when `wsl --shutdown` stops the VM.
    kernel.write(b"vanish\r".to_vec(), None);
    ensure!(collected.exit()? == KernelExit::Unknown);
    ensure!(kernel.lost() == Some(LostReason::WslStopped));
    collected.wait_end()?;
    Ok(())
}

#[test]
fn a_windows_working_directory_is_translated_inside_the_distribution() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let setup = sandbox.script(&agent, &[]);
    let mut spec = launch("", KernelLevel::Raw);
    spec.cwd = Some(EnvPath::Host(PathBuf::from("C:\\src\\app")));
    let (kernel, _, collected) =
        start(&spec, &setup).map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    collected.wait_for("standin kernel")?;
    ensure!(sandbox.log().contains("spawn /bin/sh cwd=/mnt/c/standin"), "{}", sandbox.log());
    kernel.kill();
    // A path of the same distribution is used as it is.
    let mut spec = launch("", KernelLevel::Raw);
    spec.cwd = Some(EnvPath::Wsl { distro: "test-24.04".into(), path: "/srv/app".into() });
    let (kernel, _, collected) =
        start(&spec, &setup).map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    collected.wait_for("standin kernel")?;
    ensure!(sandbox.log().contains("spawn /bin/sh cwd=/srv/app"), "{}", sandbox.log());
    kernel.kill();
    Ok(())
}

/// Spec §6.10 "Fallback": every way the agent can fail to start ends in `wsl.exe` under
/// ConPTY at Raw level, labelled, and nothing unverified is ever started.
#[test]
fn every_failure_of_the_agent_falls_back_to_wsl_exe() -> Result<()> {
    /// A case: its name, the stand-in's variables, the fallback expected.
    type Case = (&'static str, &'static [(&'static str, &'static str)], FallbackReason);
    let cases: [Case; 8] = [
        ("root", &[("WSL_STANDIN_ROOT", "1")], FallbackReason::RootUser),
        ("refuses root", &[("WSL_STANDIN_AGENT", "refuse-root")], FallbackReason::RootUser),
        ("garbage", &[("WSL_STANDIN_AGENT", "garbage")], FallbackReason::LaunchFailed),
        // F8: a hello from another user than the start reported.
        ("other user", &[("WSL_STANDIN_AGENT", "other-uid")], FallbackReason::LaunchFailed),
        ("install fails", &[("WSL_STANDIN_INSTALL", "fail")], FallbackReason::InstallFailed),
        (
            "install directory not private",
            &[("WSL_STANDIN_INSTALL", "not-private")],
            FallbackReason::InstallDirNotPrivate,
        ),
        // Review F3: an installed copy another user could write is never read.
        (
            "installed copy not private",
            &[("WSL_STANDIN_FILE", "not-private")],
            FallbackReason::AgentFileNotPrivate,
        ),
        (
            "install corrupts",
            &[("WSL_STANDIN_INSTALL", "corrupt")],
            FallbackReason::ChecksumMismatch,
        ),
    ];
    for (name, vars, reason) in cases {
        let sandbox = Sandbox::new()?;
        let agent = sandbox.fake_agent()?;
        let setup = sandbox.script(&agent, vars);
        let (kernel, integration, collected) = start(&launch("", KernelLevel::Full), &setup)
            .map_err(|reason| anyhow::anyhow!("{name}: {reason:?}"))?;
        ensure!(kernel.wsl_fallback() == Some(reason), "{name}: {:?}", kernel.wsl_fallback());
        ensure!(integration.is_none(), "{name}: the fallback runs at Raw level");
        ensure!(kernel.wsl_identity().is_none());
        collected.wait_for("standin fallback shell").with_context(|| name.to_owned())?;
        let steps = sandbox.steps();
        ensure!(steps.last().map(String::as_str) == Some("fallback"), "{name}: {steps:?}");
        ensure!(
            !steps.iter().any(|step| step == "spawn"),
            "{name}: a kernel was spawned: {steps:?}"
        );
        if reason == FallbackReason::ChecksumMismatch {
            // Installed once, refused twice, never started.
            ensure!(steps == ["check", "install", "check", "fallback"], "{name}: {steps:?}");
        }
        if name == "root" {
            ensure!(!sandbox.share().exists(), "something was installed for root");
        }
        kernel.kill();
        collected.exit()?;
    }
    // No agent binary for this machine.
    let sandbox = Sandbox::new()?;
    let setup = sandbox.script(&sandbox.dir.path().join("missing"), &[]);
    let (kernel, _, collected) = start(&launch("", KernelLevel::Full), &setup)
        .map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    ensure!(kernel.wsl_fallback() == Some(FallbackReason::NotShipped));
    collected.wait_for("standin fallback shell")?;
    ensure!(sandbox.steps() == ["fallback"], "nothing but the fallback ran: {:?}", sandbox.steps());
    kernel.kill();
    Ok(())
}

/// Review F1: an agent that floods its window of output and then reads nothing never holds up
/// the session host. Terminate, kill, resize, and interrupt return at once while the agent's
/// pipe is full, and the session ends within a few seconds of the kill.
#[test]
fn an_agent_that_reads_nothing_never_blocks_the_host() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let setup = sandbox.script(&agent, &[("WSL_STANDIN_AGENT", "flood")]);
    let (kernel, _, collected) = start(&launch("", KernelLevel::Raw), &setup)
        .map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    collected.wait_for("standin kernel")?;
    // The agent's input window of keys (its pipe holds less), and many resizes after it.
    kernel.write(vec![b'k'; 70_000], None);
    for n in 0..400u16 {
        kernel.resize(TerminalSize::new(80 + n % 50, 24).expect("a valid size"));
    }
    std::thread::sleep(Duration::from_millis(500));
    let calls = Instant::now();
    kernel.interrupt();
    kernel.terminate();
    kernel.resize(TerminalSize::new(100, 40).expect("a valid size"));
    kernel.kill();
    ensure!(calls.elapsed() < Duration::from_millis(500), "{:?}", calls.elapsed());
    let ended = Instant::now();
    ensure!(collected.exit()? == KernelExit::Signal(9));
    ensure!(ended.elapsed() < Duration::from_secs(10), "ended after {:?}", ended.elapsed());
    ensure!(kernel.lost().is_none(), "the host ended it: not a lost VM");
    Ok(())
}

/// Review F2 through the session host: no CROP token was given, so a producer connection from
/// the agent breaks A-1 and ends the session (not reported as a lost VM).
#[test]
fn a_crop_connection_without_a_token_ends_the_session() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let setup = sandbox.script(&agent, &[("WSL_STANDIN_AGENT", "crop-open")]);
    let (kernel, _, collected) = start(&launch("", KernelLevel::Raw), &setup)
        .map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    ensure!(collected.exit()? == KernelExit::Unknown);
    ensure!(kernel.lost().is_none());
    Ok(())
}

/// The agent's own command in the stand-in's `agent` mode, behaving as `mode`.
fn direct_agent(mode: &str) -> AgentCommand {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    env.push(("WSL_STANDIN_MODE".into(), "agent".into()));
    env.push(("WSL_STANDIN_AGENT".into(), mode.into()));
    AgentCommand { program: fixture("wsl-standin"), args: Vec::new(), env }
}

/// A `Spawn` of the stand-in's kernel, with a CROP token.
fn spawn_with_token(agent: &Agent) -> Spawn {
    Spawn {
        program: b"/bin/sh".to_vec(),
        args: Vec::new(),
        env: agent.hello().env.clone(),
        cwd: None,
        cols: 80,
        rows: 24,
        files: Vec::new(),
        channel: false,
        user: None,
        crop_token: Some(vec![b'k'; 32]),
        cli: None,
    }
}

/// Review F2: hostile producer frames from the agent are bounded or end the session.
#[test]
fn hostile_crop_frames_are_bounded_or_end_the_session() -> Result<()> {
    for mode in ["crop-close-twice", "crop-data-after-close"] {
        let agent = Agent::start(&direct_agent(mode), TIMEOUT, &Cancel::new())?;
        let spawn = spawn_with_token(&agent);
        let session = agent.spawn(spawn, TIMEOUT)?;
        ensure!(session.pty.wait(TIMEOUT) == Some(AgentEnd::Broken), "{mode}");
    }
    // A window of producer bytes in one-byte frames, taken only after the agent sent them all:
    // merged into few events while they wait, and all delivered.
    let sandbox = Sandbox::new()?;
    let mut command = direct_agent("crop-trickle");
    command.env.push(("WSL_STANDIN_LOG".into(), sandbox.log_path().into_os_string()));
    let agent = Agent::start(&command, TIMEOUT, &Cancel::new())?;
    let spawn = spawn_with_token(&agent);
    let session = agent.spawn(spawn, TIMEOUT)?;
    let deadline = Instant::now() + TIMEOUT;
    while !sandbox.log().contains("trickled") {
        ensure!(Instant::now() < deadline, "the stand-in did not send its frames");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The last frames written may still be in the pipe.
    std::thread::sleep(Duration::from_millis(500));
    let relay = session.crop.as_ref().context("a relay: the spawn gave a token")?;
    ensure!(relay.next_event(TIMEOUT) == Some(CropEvent::Open { conn: 1, pid: Some(7) }));
    let (mut events, mut bytes) = (0, 0);
    loop {
        match relay.next_event(TIMEOUT) {
            Some(CropEvent::Data { conn: 1, data }) => {
                events += 1;
                bytes += data.len();
            }
            Some(CropEvent::Closed { conn: 1 }) => break,
            other => bail!("unexpected {other:?}"),
        }
    }
    ensure!(bytes == CROP_WINDOW as usize, "{bytes} bytes");
    ensure!(events <= 8, "{events} data events for one-byte frames: not merged");
    relay.close(1)?;
    ensure!(session.pty.try_wait().is_none(), "a well-behaved trickle is no violation");
    Ok(())
}

/// Half 2: a producer connection the agent relays is served as the session's own, by the
/// session's CROP endpoint (`crop::serve_submissions`): the submission reaches the host's loop
/// with what the producer sent, and the endpoint's answers reach the producer.
#[test]
fn relayed_crop_connections_are_served_by_the_sessions_endpoint() -> Result<()> {
    use console_host::crop::Endpoint;
    use console_protocol::host::CropMessage;
    use console_session::CropTaken;
    let sandbox = Sandbox::new()?;
    let mut command = direct_agent("crop-submit");
    command.env.push(("WSL_STANDIN_LOG".into(), sandbox.log_path().into_os_string()));
    let agent = Agent::start(&command, TIMEOUT, &Cancel::new())?;
    let (submissions_tx, mut submissions) = mpsc::channel(1);
    let endpoint = Endpoint::start(submissions_tx)?;
    let mut spawn = spawn_with_token(&agent);
    let offer = offer_wsl_crop(&mut spawn, &endpoint);
    ensure!(spawn.crop_token.as_deref() == Some(endpoint.variables().token().as_bytes()));
    let session = agent.spawn(spawn, TIMEOUT)?;
    let relay = session.crop.context("a relay: the spawn gave a token")?;
    let serving = offer.serve(relay)?;
    let deadline = Instant::now() + TIMEOUT;
    let submission = loop {
        match submissions.try_recv() {
            Ok(submission) => break submission,
            Err(mpsc::error::TryRecvError::Empty) => {
                ensure!(Instant::now() < deadline, "no submission: {}", sandbox.log());
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(mpsc::error::TryRecvError::Disconnected) => bail!("the endpoint is gone"),
        }
    };
    let CropMessage::Item(item) = &submission.message else {
        bail!("not an item: {:?}", submission.message)
    };
    ensure!(item.kind == "console.text" && item.fallback_text == "from the agent", "{item:?}");
    let _ = submission.reply.send(CropTaken::Item(console_domain::item::ItemState::Ok));
    // The producer got `ready`, then the item's answer with its ID.
    wait_log(&sandbox, "\"item\"")?;
    ensure!(sandbox.log().contains("\"status\":\"ok\""), "{}", sandbox.log());
    // Review of half 2 (M2): the connection is still open (the producer sends nothing more);
    // ending the serving closes it at once, long before the endpoint's idle timeout.
    ensure!(serving.open_connections() == 1, "{}", serving.open_connections());
    let dropped = Instant::now();
    drop(serving);
    wait_log(&sandbox, "crop closed 1")?;
    ensure!(dropped.elapsed() < Duration::from_secs(5), "{:?}", dropped.elapsed());
    session.pty.kill()?;
    Ok(())
}

/// Review of half 2 (S1): a connection the endpoint ends is forgotten at once, although the
/// agent sends no close for it: 50 connections, each refused by the endpoint, leave nothing
/// behind.
#[test]
fn relayed_connections_the_endpoint_ends_are_forgotten() -> Result<()> {
    use console_host::crop::Endpoint;
    let sandbox = Sandbox::new()?;
    let mut command = direct_agent("crop-churn");
    command.env.push(("WSL_STANDIN_LOG".into(), sandbox.log_path().into_os_string()));
    let agent = Agent::start(&command, TIMEOUT, &Cancel::new())?;
    let (submissions_tx, _submissions) = mpsc::channel(1);
    let endpoint = Endpoint::start(submissions_tx)?;
    let mut spawn = spawn_with_token(&agent);
    let offer = offer_wsl_crop(&mut spawn, &endpoint);
    let session = agent.spawn(spawn, TIMEOUT)?;
    let serving = offer.serve(session.crop.context("a relay")?)?;
    wait_log(&sandbox, "churned")?;
    ensure!(sandbox.log().matches("crop closed").count() == 50, "{}", sandbox.log());
    let deadline = Instant::now() + TIMEOUT;
    while serving.open_connections() > 0 {
        ensure!(Instant::now() < deadline, "{} connections kept", serving.open_connections());
        std::thread::sleep(Duration::from_millis(20));
    }
    ensure!(session.pty.try_wait().is_none(), "the session ended");
    session.pty.kill()?;
    Ok(())
}

/// Review F4: a start that hangs at the hello does not hold up the session host, and a cancel
/// ends it (and the `wsl.exe` it waits for) at once.
#[test]
fn a_start_runs_off_the_host_loop_and_a_cancel_ends_it() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let setup = sandbox.script(&agent, &[("WSL_STANDIN_AGENT", "hang")]);
    let called = Instant::now();
    let (mut starting, _collected) = start_async(&launch("", KernelLevel::Raw), &setup);
    ensure!(called.elapsed() < Duration::from_millis(500), "{:?}", called.elapsed());
    // Wait until the stand-in hangs at its hello.
    wait_log(&sandbox, "hanging")?;
    let cancelled = Instant::now();
    starting.cancel();
    let result = started(&mut starting, Duration::from_secs(10))?;
    ensure!(result.is_err(), "a cancelled start gives no kernel");
    ensure!(cancelled.elapsed() < Duration::from_secs(5), "{:?}", cancelled.elapsed());
    ensure!(!sandbox.steps().iter().any(|step| step == "fallback"), "no fallback after a cancel");

    // The same start without the hang delivers the kernel.
    let setup = sandbox.script(&agent, &[]);
    let (mut starting, collected) = start_async(&launch("", KernelLevel::Raw), &setup);
    let (kernel, _) =
        started(&mut starting, TIMEOUT)?.map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    collected.wait_for("standin kernel")?;
    kernel.kill();
    ensure!(collected.exit()? == KernelExit::Signal(9));
    Ok(())
}

/// Security review (M3-14): a start on a thread of its own holds the session's CROP endpoint
/// only weakly until its agent runs, so a start that hangs, or one that is cancelled, keeps
/// neither the endpoint nor its token alive.
#[test]
fn a_hanging_or_cancelled_start_does_not_keep_the_crop_endpoint() -> Result<()> {
    use console_host::crop::Endpoint;
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let setup = sandbox.script(&agent, &[("WSL_STANDIN_AGENT", "hang")]);
    let (submissions_tx, _submissions) = mpsc::channel(1);
    let endpoint = Arc::new(Endpoint::start(submissions_tx)?);
    let (context, _collected) = collector();
    let context = SpawnContext { crop: Some(&endpoint), ..context };
    let size = TerminalSize::new(80, 24).expect("a valid size");
    let mut starting = start_wsl(&launch("", KernelLevel::Raw), size, context, setup.clone());
    wait_log(&sandbox, "hanging")?;
    ensure!(Arc::strong_count(&endpoint) == 1, "the hanging start holds the endpoint");
    starting.cancel();
    ensure!(started(&mut starting, Duration::from_secs(10))?.is_err(), "no kernel");
    ensure!(Arc::strong_count(&endpoint) == 1, "the cancelled start holds the endpoint");
    Ok(())
}

/// Review round 3: a resize while the kernel starts (the engine sends it while `Spawning`, and
/// the session host has no kernel yet) reaches the kernel once the start is taken.
#[test]
fn a_resize_during_the_start_reaches_the_kernel() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let setup = sandbox.script(&agent, &[]);
    let (mut starting, collected) = start_async(&launch("", KernelLevel::Raw), &setup);
    starting.resize(TerminalSize::new(100, 30).expect("a valid size"));
    // The kernel runs with the launch's size; nothing has taken it yet.
    collected.wait_for("standin kernel")?;
    starting.resize(TerminalSize::new(132, 43).expect("a valid size"));
    let (kernel, _) =
        started(&mut starting, TIMEOUT)?.map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    // The last size only, once.
    collected.wait_for("resized 132x43")?;
    kernel.write(b"done\r".to_vec(), None);
    collected.wait_for("echo: done")?;
    let output = collected.text();
    ensure!(!output.contains("resized 100x30"), "an older size was applied: {output}");
    ensure!(output.matches("resized").count() == 1, "{output}");
    kernel.kill();
    ensure!(collected.exit()? == KernelExit::Signal(9));
    Ok(())
}

/// Review F4 follow-up: a kill that arrives after the start has delivered its kernel (the
/// stand-in said hello and runs it) but before the session host has taken it ends that kernel
/// at once; it is not lost, and once the session lets go of it (as the host does when it ends)
/// no `wsl.exe` is left behind.
#[test]
fn a_kill_after_the_start_finished_but_before_it_was_taken_ends_the_kernel() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let lock = sandbox.dir.path().join("standin.lock");
    let lock_path = lock.to_str().context("a Unicode path")?;
    let setup = sandbox.script(&agent, &[("WSL_STANDIN_LOCK", lock_path)]);
    let (mut starting, collected) = start_async(&launch("", KernelLevel::Raw), &setup);
    wait_log(&sandbox, "locked")?;
    // The kernel runs and its output arrived: the start's thread has delivered it (it returns
    // right after), and nothing has taken it yet.
    collected.wait_for("standin kernel")?;
    std::thread::sleep(Duration::from_secs(1));
    starting.cancel();
    let (kernel, _) =
        started(&mut starting, TIMEOUT)?.map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    ensure!(collected.exit()? == KernelExit::Signal(9), "the kernel was not ended");
    ensure!(kernel.lost().is_none());
    drop(kernel);
    wait_gone(&lock)?;
    Ok(())
}

/// Review F1 follow-up: an agent that reads a kill but never reports the kernel's exit is ended
/// once [`KILL_DEADLINE`] has passed since the kill was queued, also when the kill comes while
/// a terminate is being watched.
#[test]
fn an_agent_that_ignores_a_kill_is_ended_after_the_kill_deadline() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let lock = sandbox.dir.path().join("standin.lock");
    let lock_path = lock.to_str().context("a Unicode path")?;
    let vars = [("WSL_STANDIN_AGENT", "ignore-signals"), ("WSL_STANDIN_LOCK", lock_path)];
    let setup = sandbox.script(&agent, &vars);
    let (kernel, _, collected) = start(&launch("", KernelLevel::Raw), &setup)
        .map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    collected.wait_for("standin kernel")?;
    let queued = Instant::now();
    kernel.terminate();
    kernel.kill();
    ensure!(collected.exit()? == KernelExit::Signal(9));
    let took = queued.elapsed();
    ensure!(took >= KILL_DEADLINE - Duration::from_millis(500), "ended early: {took:?}");
    ensure!(took < KILL_DEADLINE + Duration::from_secs(10), "ended late: {took:?}");
    ensure!(sandbox.log().contains("ignored a signal"), "the kill was written: {}", sandbox.log());
    ensure!(kernel.lost().is_none());
    wait_gone(&lock)?;
    Ok(())
}

#[test]
fn launches_for_other_environments_and_bad_names_are_refused() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let agent = sandbox.fake_agent()?;
    let setup = sandbox.script(&agent, &[]);
    let mut host = launch("", KernelLevel::Full);
    host.env = ExecEnv::Host;
    ensure!(matches!(start(&host, &setup), Err(FailureReason::EnvironmentUnavailable)));
    for distro in ["-d", "a b", "..", "x;y"] {
        let mut spec = launch("", KernelLevel::Full);
        spec.env = ExecEnv::Wsl { distro: distro.into() };
        ensure!(
            matches!(start(&spec, &setup), Err(FailureReason::EnvironmentUnavailable)),
            "{distro}"
        );
    }
    ensure!(sandbox.log().is_empty(), "nothing was run: {}", sandbox.log());
    Ok(())
}

/// The shell's path on this machine, if it is installed.
fn shell(name: &str) -> Option<String> {
    ["/usr/bin", "/bin"]
        .iter()
        .map(|dir| format!("{dir}/{name}"))
        .find(|path| Path::new(path).is_file())
}

/// Linux: the real check and install scripts, the real agent, and bash and zsh at Full level
/// through the POSIX scripts, all through the session host's kernel layer.
#[test]
fn on_linux_bash_and_zsh_run_at_full_level_through_the_real_agent() -> Result<()> {
    if std::env::consts::OS != "linux" {
        println!(
            "SKIP on_linux_bash_and_zsh_run_at_full_level_through_the_real_agent: the real agent runs on Linux; this is {}",
            std::env::consts::OS
        );
        return Ok(());
    }
    let agent = fixture("console-wsl-agent");
    let mut ran = 0;
    for name in ["bash", "zsh"] {
        let Some(program) = shell(name) else {
            println!("SKIP {name}: not installed on this machine");
            continue;
        };
        let sandbox = Sandbox::new()?;
        let home = sandbox.dir.path().join("home");
        std::fs::create_dir_all(&home)?;
        // A home as `useradd` makes it, whatever this machine's umask (the install refuses a
        // group-writable one); `chmod`, as this package names no OS in `cfg`.
        let chmod = std::process::Command::new("chmod").arg("750").arg(&home).status()?;
        ensure!(chmod.success(), "chmod 750 {}", home.display());
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        env.push(("WSL_STANDIN_MODE".into(), "exec".into()));
        env.push(("WSL_STANDIN_HOME".into(), home.clone().into_os_string()));
        env.push(("WSL_STANDIN_LOG".into(), sandbox.log_path().into_os_string()));
        let setup = WslSetup {
            launcher: WslLauncher { program: fixture("wsl-standin"), env },
            agent: agent.clone(),
            cli: agent.with_file_name("no-console"),
            timeouts: Timeouts::default(),
        };
        let (mut kernel, integration, collected) =
            start(&launch(&program, KernelLevel::Full), &setup)
                .map_err(|reason| anyhow::anyhow!("{name}: {reason:?}"))?;
        ensure!(
            kernel.wsl_fallback().is_none(),
            "{name}: {:?}\n{}",
            kernel.wsl_fallback(),
            sandbox.log()
        );
        ensure!(
            matches!(integration, Some(Integration::Full(channel)) if !channel.rebind),
            "{name}: {integration:?}"
        );
        // Installed under the versioned name in the user's directory.
        let installed = home.join(".local").join("share").join("console");
        ensure!(std::fs::read_dir(&installed)?.count() == 1, "{name}");
        kernel.channel_send(HostMessage::Init { token: Token::generate()? }.encode()?.into_bytes());
        match collected.message()? {
            ShellMessage::Hello { level, shell, .. } => {
                ensure!(level == KernelLevel::Full && shell == name, "{name}: {level:?} {shell}");
            }
            other => bail!("{name}: expected hello, got {other:?}"),
        }
        ensure!(matches!(collected.message()?, ShellMessage::Ready { .. }), "{name}: no ready");
        let run_id = RunId::new();
        let run = HostMessage::Run {
            run_id,
            token: Token::generate()?,
            text: "echo wsl-$((6*7))".into(),
        };
        kernel.channel_send(run.encode()?.into_bytes());
        loop {
            match collected.message()? {
                ShellMessage::Finished { run_id: id, exit, .. } if id == run_id => {
                    ensure!(exit == Some(0), "{name}: {exit:?}");
                    break;
                }
                ShellMessage::Ready { .. } => {}
                other => bail!("{name}: expected finished, got {other:?}"),
            }
        }
        collected.wait_for("wsl-42")?;
        // The fallback closes the channel; a WSL2 kernel never rebinds.
        ensure!(kernel.rebind(1).is_err());
        kernel.kill();
        ensure!(collected.exit()? == KernelExit::Signal(9), "{name}");
        ensure!(kernel.lost().is_none());
        println!("{name}: Full level through the session host's WSL2 launch and the real agent");
        ran += 1;
    }
    if ran == 0 {
        println!("SKIP: neither bash nor zsh is installed");
    }
    Ok(())
}
