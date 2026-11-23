//! Spike E part 2, half 2 (M3-13, ADR-116): WSL2 kernels end to end in a real distribution.
//!
//! These tests run on a `--wsl` Windows builder, where `CONSOLE_WSL_DISTRO` names the fresh
//! Ubuntu the run imported (default user `runner`, not root), and where the real agent was
//! built first (`cargo xtask wsl-agent --release --target x86_64-unknown-linux-musl`).
//! Anywhere else each test prints a visible `SKIP` line and passes. They never
//! run `wsl.exe` without `CONSOLE_WSL_DISTRO`.
//!
//! **Never on a person's machine.** They stop WSL (`wsl --shutdown`), install packages as root,
//! delete and change the agent's files in the distribution. So every test is `#[ignore]`d and,
//! even when asked for, runs only as the farm builders' standard user (`console-runner`) with
//! `CONSOLE_WSL_DISTRO` set. The farm command:
//!
//! ```text
//! cargo xtask remote run --os windows --wsl --direct-nextest \
//!   --prepare "xtask wsl-agent --release --target x86_64-unknown-linux-musl" \
//!   -- nextest run -p console-host --release --run-ignored only -j 1 \
//!   --success-output immediate -E "binary(wsl_live)"
//! ```
//!
//! Measurements are printed as `MEASURE <name> …` lines: indicative, from a nested-virtualization
//! builder. The tests share one distribution and the last one stops it (`wsl --shutdown`): one
//! at a time (`-j 1`); their names order them.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use console_domain::env::ExecEnv;
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::kernel::{
    FailureReason, KernelExit, KernelLevel, LaunchSpec, LostReason, TerminalSize,
};
use console_host::kernel::{
    CHANNEL_LINES, ChannelEvent, Event, Kernel, SpawnContext, WslSetup, offer_wsl_crop, spawn_wsl,
};
use console_host::output::{Output, output_queue};
use console_kernel::{HostMessage, Marker, ShellMessage, Token};
use console_pty::wsl::launch::{LaunchError, Timeouts, WslLauncher, start_agent};
use console_pty::wsl::protocol::{Direction, Spawn, Translation};
use console_pty::wsl::{
    Agent, AgentArch, AgentBinary, AgentCommand, Cancel, FallbackReason, WslError, WslTarget,
};
use console_session::Integration;
use tokio::sync::mpsc;

const TIMEOUT: Duration = Duration::from_secs(60);

// --- where and with what ----------------------------------------------------------------------

/// The only account these tests run under: the standard user of the farm's Windows builders.
const FARM_USER: &str = "console-runner";

/// The distribution of a `--wsl` farm builder, or `None` (with a visible SKIP) anywhere else:
/// on Windows, as [`FARM_USER`], with `CONSOLE_WSL_DISTRO` set by the run.
fn distro(test: &str) -> Option<String> {
    let distro = std::env::var("CONSOLE_WSL_DISTRO").ok().filter(|name| !name.is_empty());
    let user = std::env::var("USERNAME").unwrap_or_default();
    if std::env::consts::OS != "windows" || !user.eq_ignore_ascii_case(FARM_USER) {
        println!("SKIP {test}: only as {FARM_USER} on a --wsl farm builder (this is {user:?})");
        return None;
    }
    if distro.is_none() {
        println!("SKIP {test}: not on a WSL builder (CONSOLE_WSL_DISTRO is not set)");
    }
    distro
}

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

/// The agent `cargo xtask wsl-agent` built: the release build (as shipped) when there is one,
/// else the one next to the profile's executables.
fn agent_path() -> Result<PathBuf> {
    let arch = AgentArch::of_this_machine().context("an architecture the agent is built for")?;
    let profile = profile_dir();
    let release = profile.parent().map(|target| target.join("release"));
    for dir in release.iter().chain(std::iter::once(&profile)) {
        let path = dir.join("wsl-agent").join(arch.as_str()).join("console-wsl-agent");
        if path.is_file() {
            return Ok(path);
        }
    }
    bail!("no agent below {}: run `cargo xtask wsl-agent` first", profile.display())
}

/// The agent as the session host ships and installs it: with the Linux `console` beside it.
fn agent_binary() -> Result<AgentBinary> {
    let arch = AgentArch::of_this_machine().context("an architecture")?;
    let path = agent_path()?;
    let agent = AgentBinary::new(arch, env!("CARGO_PKG_VERSION"), std::fs::read(&path)?)?;
    Ok(match std::fs::read(path.with_file_name("console")) {
        Ok(cli) => agent.with_cli(cli),
        Err(_) => agent,
    })
}

fn launcher() -> Result<WslLauncher> {
    Ok(WslLauncher::system(std::env::vars_os().collect())?)
}

fn setup(agent: PathBuf) -> Result<WslSetup> {
    let cli = agent.with_file_name("console");
    Ok(WslSetup { launcher: launcher()?, agent, cli, timeouts: Timeouts::default() })
}

fn launch(distro: &str, program: &str, level: KernelLevel) -> LaunchSpec {
    LaunchSpec {
        env: ExecEnv::Wsl { distro: distro.into() },
        program: program.into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level,
    }
}

/// What a command in the distribution printed, and how it ended.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Runs `args` in `distro` (`--exec`, no shell), as `user` or the default user, with `stdin`;
/// killed after [`TIMEOUT`].
fn in_distro(distro: &str, user: Option<&str>, args: &[&str], stdin: &[u8]) -> Result<Ran> {
    let mut command = Command::new(launcher()?.program);
    command.args(["--distribution", distro]);
    if let Some(user) = user {
        command.args(["--user", user]);
    }
    command.arg("--exec").args(args).env("WSL_UTF8", "1");
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let mut input = child.stdin.take().context("stdin")?;
    let bytes = stdin.to_vec();
    let writer = std::thread::spawn(move || drop(input.write_all(&bytes)));
    let mut stdout = child.stdout.take().context("stdout")?;
    let mut stderr = child.stderr.take().context("stderr")?;
    let out = std::thread::spawn(move || {
        let mut text = Vec::new();
        drop(stdout.read_to_end(&mut text));
        text
    });
    let err = std::thread::spawn(move || {
        let mut text = Vec::new();
        drop(stderr.read_to_end(&mut text));
        text
    });
    let deadline = Instant::now() + TIMEOUT;
    let code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code();
        }
        if Instant::now() > deadline {
            drop(child.kill());
            drop(child.wait());
            bail!("{args:?} in the distribution did not end");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(writer.join());
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
    Ok(Ran {
        code,
        stdout: text(out.join().unwrap_or_default()),
        stderr: text(err.join().unwrap_or_default()),
    })
}

/// `sh -c script` in the distribution.
fn sh(distro: &str, user: Option<&str>, script: &str) -> Result<Ran> {
    in_distro(distro, user, &["/bin/sh", "-c", script], b"")
}

// --- the kernel's output, collected -----------------------------------------------------------

/// Everything the terminal wrote, and whether it ended.
type Written = Arc<(Mutex<(Vec<u8>, bool)>, Condvar)>;

/// The terminal's output as the kernel's reader hands it over.
#[derive(Clone)]
struct Terminal(Written);

impl Terminal {
    fn len(&self) -> usize {
        self.0.0.lock().unwrap().0.len()
    }

    fn bytes_from(&self, from: usize) -> Vec<u8> {
        self.0.0.lock().unwrap().0[from..].to_vec()
    }

    /// Waits until `needle` appears at or after `from`, within `timeout`: the offset after it.
    /// Only new bytes are searched each time (a flood is not searched again and again).
    fn wait_for(&self, needle: &[u8], from: usize, timeout: Duration) -> Result<usize> {
        let deadline = Instant::now() + timeout;
        let (lock, changed) = &*self.0;
        let mut output = lock.lock().unwrap();
        let mut start = from;
        loop {
            if output.0.len() >= start + needle.len()
                && let Some(at) =
                    output.0[start..].windows(needle.len()).position(|window| window == needle)
            {
                return Ok(start + at + needle.len());
            }
            start = output.0.len().saturating_sub(needle.len()).max(from);
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !output.1 && !left.is_zero(),
                "no {:?} after {from}; the last output: {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&output.0[output.0.len().saturating_sub(400)..])
            );
            output = changed.wait_timeout(output, left).unwrap().0;
        }
    }

    /// Waits for the start marker of `run_id` at or after `from`: the offset after it.
    fn wait_start_marker(&self, run_id: RunId, from: usize, timeout: Duration) -> Result<usize> {
        let mut at = from;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let begin = self.wait_for(console_kernel::marker::INTRODUCER, at, left)?;
            let end = self.wait_for(console_kernel::marker::TERMINATOR, begin, left)?;
            let bytes = self.bytes_from(begin);
            let payload = &bytes[..end - begin - console_kernel::marker::TERMINATOR.len()];
            if let Ok(Marker::Start { run_id: id, .. }) = Marker::parse_payload(payload)
                && id == run_id
            {
                return Ok(end);
            }
            at = end;
        }
    }
}

/// A started kernel and what its threads hand over.
struct Running {
    kernel: Kernel,
    integration: Option<Integration>,
    terminal: Terminal,
    events: std::sync::mpsc::Receiver<Event>,
    lines: std::sync::mpsc::Receiver<ChannelEvent>,
}

impl Running {
    fn exit(&self, timeout: Duration) -> Result<KernelExit> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Event::Exited(exit) = self.events.recv_timeout(left).context("no exit")? {
                return Ok(exit);
            }
        }
    }

    fn message(&self) -> Result<ShellMessage> {
        match self.lines.recv_timeout(TIMEOUT).context("no channel line")? {
            ChannelEvent::Line(_, Ok(line)) => Ok(ShellMessage::decode_bytes(&line)?),
            ChannelEvent::Line(_, Err(error)) => bail!("a bad channel line: {error}"),
            ChannelEvent::Closed(_) => bail!("the channel closed"),
        }
    }

    /// Sends `init` and takes `hello` and `ready`: the shell's name.
    fn greet(&self) -> Result<String> {
        self.kernel
            .channel_send(HostMessage::Init { token: Token::generate()? }.encode()?.into_bytes());
        let shell = match self.message()? {
            ShellMessage::Hello { level, shell, .. } => {
                ensure!(level == KernelLevel::Full, "{shell}: {level:?}");
                shell
            }
            other => bail!("expected hello, got {other:?}"),
        };
        ensure!(matches!(self.message()?, ShellMessage::Ready { .. }), "no ready");
        Ok(shell)
    }

    /// Runs `text` at Full level: submit → start marker (M-05), and the exit status.
    fn run(&self, text: &str) -> Result<(Duration, Option<i32>)> {
        let run_id = RunId::new();
        let run = HostMessage::Run { run_id, token: Token::generate()?, text: text.into() };
        let from = self.terminal.len();
        let submitted = Instant::now();
        self.kernel.channel_send(run.encode()?.into_bytes());
        self.terminal.wait_start_marker(run_id, from, TIMEOUT)?;
        let running = submitted.elapsed();
        loop {
            match self.message()? {
                ShellMessage::Finished { run_id: id, exit, .. } if id == run_id => {
                    return Ok((running, exit));
                }
                ShellMessage::Ready { .. } => {}
                other => bail!("expected finished, got {other:?}"),
            }
        }
    }
}

/// Starts `launch` through `setup` like the session host, collecting what the kernel's threads
/// hand over.
fn start(launch: &LaunchSpec, setup: &WslSetup) -> Result<(Running, Duration)> {
    start_with(launch, setup, None)
}

/// [`start`] with the session's CROP endpoint, as the session host offers it.
fn start_with(
    launch: &LaunchSpec,
    setup: &WslSetup,
    crop: Option<&Arc<console_host::crop::Endpoint>>,
) -> Result<(Running, Duration)> {
    let (output_tx, output_rx) = output_queue();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<Event>();
    let (lines_tx, mut lines_rx) = mpsc::channel::<ChannelEvent>(CHANNEL_LINES);
    let context = SpawnContext {
        kernel_session: KernelSessionId::new(),
        integration_dir: None,
        output: output_tx,
        events: event_tx,
        lines: lines_tx,
        crop,
        channel: "test",
    };
    let size = TerminalSize::new(120, 40).expect("a valid size");
    let started = Instant::now();
    let (kernel, integration) = spawn_wsl(launch, size, context, setup)
        .map_err(|reason: FailureReason| anyhow::anyhow!("the start failed: {reason:?}"))?;
    let took = started.elapsed();
    let terminal = Terminal(Arc::new((Mutex::new((Vec::new(), false)), Condvar::new())));
    let shared = terminal.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(async {
            loop {
                output_rx.ready().await;
                let Some(chunk) = output_rx.try_take() else { continue };
                let (lock, changed) = &*shared.0;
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
    Ok((Running { kernel, integration, terminal, events, lines }, took))
}

/// p50 and p95 of `samples`, in milliseconds.
fn percentiles(samples: &mut [Duration]) -> (f64, f64) {
    samples.sort();
    let at = |q: f64| {
        let index = ((samples.len() as f64 - 1.0) * q).round() as usize;
        samples[index].as_secs_f64() * 1000.0
    };
    (at(0.5), at(0.95))
}

/// The installed agent's path in the distribution, for the default user.
fn installed_path(distro: &str, agent: &AgentBinary) -> Result<String> {
    let home = sh(distro, None, "printf %s \"$HOME\"")?.stdout;
    ensure!(home.starts_with('/'), "a home: {home:?}");
    Ok(format!("{home}/.local/share/console/{}", agent.file_name()))
}

// --- end to end -------------------------------------------------------------------------------

/// Spec §10.5: the distribution is detected as a profile, "<distribution> (WSL)", Full level, the
/// user's default shell, through `wsl.exe --list --verbose` (not the `Lxss` fallback).
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_0_the_distribution_is_detected() -> Result<()> {
    let Some(distro) = distro("live_0_the_distribution_is_detected") else { return Ok(()) };
    let started = Instant::now();
    let detection = console_platform::profiles::detect();
    println!("MEASURE profiles.detect_ms {:.0}", started.elapsed().as_secs_f64() * 1000.0);
    println!("warnings: {:?}", detection.warnings);
    let id = format!("wsl:{distro}");
    let profile = detection.profiles.iter().find(|p| p.id == id).context("no WSL profile")?;
    println!("detected: {} {:?}", profile.name, profile.launch);
    ensure!(profile.name == format!("{distro} (WSL)"), "{}", profile.name);
    ensure!(profile.launch.env == ExecEnv::Wsl { distro: distro.clone() });
    ensure!(profile.launch.program.is_empty() && profile.launch.level == KernelLevel::Full);
    ensure!(detection.warnings.iter().all(|w| !w.contains("Lxss")), "{:?}", detection.warnings);
    Ok(())
}

/// Install and checksum on a fresh distribution, then Full-level bash through the agent: hello,
/// runs and their status, M-05, interrupt, terminate, kill; the start-up cost, cold and warm.
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_1_install_and_full_bash_through_the_agent() -> Result<()> {
    let Some(distro) = distro("live_1_install_and_full_bash_through_the_agent") else {
        return Ok(());
    };
    let setup = setup(agent_path()?)?;
    let binary = agent_binary()?;
    let path = installed_path(&distro, &binary)?;
    // Nothing installed yet: this start installs, checks, and starts.
    drop(sh(&distro, None, "rm -rf \"$HOME/.local/share/console\"")?);
    let (bash, cold) = start(&launch(&distro, "/bin/bash", KernelLevel::Full), &setup)?;
    ensure!(bash.kernel.wsl_fallback().is_none(), "{:?}", bash.kernel.wsl_fallback());
    ensure!(matches!(bash.integration, Some(Integration::Full(_))), "{:?}", bash.integration);
    println!("MEASURE start.agent.first_with_install_ms {:.0}", cold.as_secs_f64() * 1000.0);
    let stat = sh(&distro, None, &format!("stat -c %a:%U {path} $(dirname {path})"))?.stdout;
    println!("installed: {path} {stat:?}");
    ensure!(stat.split_whitespace().all(|line| line.starts_with("700:")), "{stat}");
    if let Some(note) = bash.kernel.wsl_note() {
        println!("directory note: {note}");
    }
    ensure!(bash.greet()? == "bash");
    let (_, exit) = bash.run("echo wsl-$((6*7))")?;
    ensure!(exit == Some(0));
    bash.terminal.wait_for(b"wsl-42", 0, TIMEOUT)?;
    ensure!(bash.run("false")?.1 == Some(1));
    // M-05: submit → running, 30 runs.
    let mut samples = Vec::new();
    for n in 0..30 {
        samples.push(bash.run(&format!(": {n}"))?.0);
    }
    let (p50, p95) = percentiles(&mut samples);
    println!("MEASURE M-05.agent.bash_ms p50 {p50:.2} p95 {p95:.2} (30 runs)");
    // Interrupt: Ctrl-C reaches the foreground program through the agent's terminal.
    let run_id = RunId::new();
    let from = bash.terminal.len();
    let run = HostMessage::Run { run_id, token: Token::generate()?, text: "sleep 30".into() };
    bash.kernel.channel_send(run.encode()?.into_bytes());
    bash.terminal.wait_start_marker(run_id, from, TIMEOUT)?;
    std::thread::sleep(Duration::from_millis(300));
    let interrupted = Instant::now();
    bash.kernel.interrupt();
    loop {
        match bash.message()? {
            ShellMessage::Finished { run_id: id, exit, .. } if id == run_id => {
                ensure!(exit == Some(130), "{exit:?}");
                break;
            }
            ShellMessage::Ready { .. } => {}
            other => bail!("expected finished, got {other:?}"),
        }
    }
    println!("interrupt: `sleep 30` ended with 130 after {:?}", interrupted.elapsed());
    // Terminate: SIGHUP to the kernel's process group.
    bash.kernel.terminate();
    let exit = bash.exit(TIMEOUT)?;
    println!("terminate: {exit:?}");
    ensure!(matches!(exit, KernelExit::Signal(_) | KernelExit::Code(_)), "{exit:?}");
    ensure!(bash.kernel.lost().is_none());
    drop(bash);

    // Warm starts: installed and verified each time.
    let mut warm = Vec::new();
    for _ in 0..10 {
        let (shell, took) = start(&launch(&distro, "/bin/bash", KernelLevel::Full), &setup)?;
        ensure!(shell.kernel.wsl_fallback().is_none());
        let greeted = Instant::now();
        shell.greet()?;
        warm.push(took + greeted.elapsed());
        shell.kernel.kill();
        ensure!(shell.exit(TIMEOUT)? == KernelExit::Signal(9));
    }
    let (p50, p95) = percentiles(&mut warm);
    println!("MEASURE start.agent.warm_to_ready_ms p50 {p50:.0} p95 {p95:.0} (10 starts)");
    Ok(())
}

/// zsh at Full level through the agent (installed into the fresh distribution as root first,
/// when the builder can reach the archive).
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_1b_full_zsh_through_the_agent() -> Result<()> {
    let Some(distro) = distro("live_1b_full_zsh_through_the_agent") else { return Ok(()) };
    let installed = sh(
        &distro,
        Some("root"),
        "command -v zsh >/dev/null || { apt-get update -qq && \
         DEBIAN_FRONTEND=noninteractive apt-get install -y -qq zsh >/dev/null; }; command -v zsh",
    )?;
    if installed.code != Some(0) {
        println!(
            "SKIP live_1b_full_zsh_through_the_agent: zsh could not be installed: {}",
            installed.stderr
        );
        return Ok(());
    }
    let setup = setup(agent_path()?)?;
    let (zsh, _) = start(&launch(&distro, "/usr/bin/zsh", KernelLevel::Full), &setup)?;
    ensure!(zsh.kernel.wsl_fallback().is_none());
    ensure!(zsh.greet()? == "zsh");
    ensure!(zsh.run("echo zsh-$((6*7))")?.1 == Some(0));
    zsh.terminal.wait_for(b"zsh-42", 0, TIMEOUT)?;
    let mut samples = Vec::new();
    for n in 0..30 {
        samples.push(zsh.run(&format!(": {n}"))?.0);
    }
    let (p50, p95) = percentiles(&mut samples);
    println!("MEASURE M-05.agent.zsh_ms p50 {p50:.2} p95 {p95:.2} (30 runs)");
    zsh.kernel.kill();
    ensure!(zsh.exit(TIMEOUT)? == KernelExit::Signal(9));
    Ok(())
}

/// The security checks inside a real distribution: nothing as root, the copy and the session
/// directory private, a copy that another user could write never read.
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_2_security_inside_the_distribution() -> Result<()> {
    let Some(distro) = distro("live_2_security_inside_the_distribution") else { return Ok(()) };
    let launcher = launcher()?;
    let binary = agent_binary()?;
    let target = WslTarget { distro: &distro, user: None };
    let started = |what: &str| -> Result<Agent> {
        start_agent(&launcher, &target, &binary, Timeouts::default(), &Cancel::new())
            .map_err(|error| anyhow::anyhow!("{what}: {error:?}"))
    };
    let agent = started("a normal start")?;
    let hello = agent.hello().clone();
    ensure!(hello.uid != 0);
    let files = String::from_utf8(hello.files_dir.clone().context("a files directory")?)?;
    let session = files.trim_end_matches('/').trim_end_matches("files").trim_end_matches('/');
    let stat = sh(&distro, None, &format!("stat -c %a:%u {session}"))?.stdout;
    ensure!(stat.trim() == format!("700:{}", hello.uid), "{session}: {stat}");
    println!("session directory {session}: {}", stat.trim());
    drop(agent);
    let path = installed_path(&distro, &binary)?;

    // Root: the scripts stop before anything, and the agent refuses to serve.
    let mut args = console_pty::wsl::install::start_args(&target, &binary.file_name())?;
    args.splice(2..2, ["--user".to_owned(), "root".to_owned()]);
    let mut as_root = Command::new(&launcher.program);
    as_root.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let code = as_root.status()?.code();
    ensure!(code == Some(console_pty::wsl::install::EXIT_ROOT), "the start as root: {code:?}");
    let root_agent = AgentCommand {
        program: launcher.program.clone(),
        args: ["--distribution", &distro, "--user", "root", "--exec", &path]
            .iter()
            .map(OsString::from)
            .collect(),
        env: std::env::vars_os().collect(),
    };
    match Agent::start(&root_agent, TIMEOUT, &Cancel::new()) {
        Err(WslError::Refused(_)) => println!("the agent refused to serve as root"),
        other => bail!("the agent as root: {other:?}"),
    }

    // A copy writable by its group: refused before it is read, the session falls back.
    ensure!(sh(&distro, None, &format!("chmod 720 {path}"))?.code == Some(0));
    match start_agent(&launcher, &target, &binary, Timeouts::default(), &Cancel::new()) {
        Err(LaunchError::Fallback(FallbackReason::AgentFileNotPrivate)) => {}
        other => bail!("a group-writable copy: {:?}", other.map(|_| ())),
    }
    ensure!(sh(&distro, None, &format!("chmod 700 {path}"))?.code == Some(0));
    // A genuine copy owned by another user (readable by all): refused the same way.
    let swap = format!(
        "cp {path} {path}.n && chown nobody {path}.n && chmod 755 {path}.n && mv -f {path}.n {path}"
    );
    ensure!(sh(&distro, Some("root"), &swap)?.code == Some(0));
    match start_agent(&launcher, &target, &binary, Timeouts::default(), &Cancel::new()) {
        Err(LaunchError::Fallback(FallbackReason::AgentFileNotPrivate)) => {}
        other => bail!("another user's copy: {:?}", other.map(|_| ())),
    }
    let restore = format!("chown {} {path} && chmod 700 {path}", hello.uid);
    ensure!(sh(&distro, Some("root"), &restore)?.code == Some(0));
    drop(started("after the copy is the user's again")?);
    println!("root, a group-writable copy, and another user's copy are refused");
    Ok(())
}

/// A Python producer inside the distribution, connecting to the agent's CROP socket: the token
/// line, one item, then the answers, printed.
const PRODUCER: &str = r#"
import socket, struct, sys
path, token = sys.argv[1], sys.argv[2]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(10)
s.connect(path)
item = b'{"crop":1,"kind":"console.text","schema_version":1,"fallback_text":"from wsl","payload":{"text":"from wsl"}}'
s.sendall(token.encode() + b"\n" + b"J" + struct.pack("<I", len(item)) + item)
got = b""
try:
    while got.count(b"J") < 2 or b'"item"' not in got:
        part = s.recv(4096)
        if not part:
            break
        got += part
except OSError:
    pass
print(got.decode("utf-8", "replace"))
"#;

/// CROP through the agent's socket against the session's real endpoint: a producer of the
/// user with the token is served (`crop::serve_submissions`); a wrong token, and root's
/// connection with the right token (peer UID), are not.
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_3_crop_through_the_agents_socket() -> Result<()> {
    use console_host::crop::Endpoint;
    use console_protocol::host::CropMessage;
    use console_session::CropTaken;
    let Some(distro) = distro("live_3_crop_through_the_agents_socket") else { return Ok(()) };
    if sh(&distro, None, "command -v python3")?.code != Some(0) {
        println!("SKIP live_3_crop_through_the_agents_socket: no python3 in the distribution");
        return Ok(());
    }
    let launcher = launcher()?;
    let binary = agent_binary()?;
    let target = WslTarget { distro: &distro, user: None };
    let agent = start_agent(&launcher, &target, &binary, Timeouts::default(), &Cancel::new())
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let (submissions_tx, mut submissions) = mpsc::channel(1);
    let endpoint = Endpoint::start(submissions_tx)?;
    let token = endpoint.variables().token().to_owned();
    let socket = String::from_utf8(agent.hello().crop_endpoint.clone().context("a CROP socket")?)?;
    let hello = agent.hello().clone();
    let mut spawn = Spawn {
        program: b"/bin/sh".to_vec(),
        args: vec![b"-c".to_vec(), b"sleep 120".to_vec()],
        env: hello.env.clone(),
        cwd: None,
        cols: 80,
        rows: 24,
        files: Vec::new(),
        channel: false,
        user: None,
        crop_token: None,
        cli: None,
    };
    let offer = offer_wsl_crop(&mut spawn, &endpoint);
    let session = agent.spawn(spawn, TIMEOUT)?;
    let _serving = offer.serve(session.crop.context("a relay")?)?;
    let produce = |user: Option<&str>, token: &str| -> Result<Ran> {
        in_distro(&distro, user, &["python3", "-c", PRODUCER, &socket, token], b"")
    };
    let mut next_submission = |within: Duration| {
        let deadline = Instant::now() + within;
        loop {
            match submissions.try_recv() {
                Ok(submission) => return Some(submission),
                Err(_) if Instant::now() > deadline => return None,
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    };
    // The user's producer with the token: served by the session's endpoint.
    let sent = Instant::now();
    let answering = std::thread::spawn({
        let distro = distro.clone();
        let socket = socket.clone();
        let token = token.clone();
        move || in_distro(&distro, None, &["python3", "-c", PRODUCER, &socket, &token], b"")
    });
    let submission = next_submission(TIMEOUT).context("no submission from the user's producer")?;
    let to_submission = sent.elapsed();
    let CropMessage::Item(item) = &submission.message else { bail!("not an item") };
    ensure!(item.fallback_text == "from wsl", "{item:?}");
    let _ = submission.reply.send(CropTaken::Item(console_domain::item::ItemState::Ok));
    let answered = answering.join().map_err(|_| anyhow::anyhow!("the producer thread"))??;
    ensure!(answered.stdout.contains("\"item\""), "{} {}", answered.stdout, answered.stderr);
    println!(
        "CROP: an item through the agent's socket reached the endpoint {to_submission:?} after \
         the producer started (one `wsl.exe` start included); its answer: {}",
        answered.stdout.trim()
    );
    // A wrong token: closed, nothing submitted.
    let wrong = produce(None, &"0".repeat(64))?;
    ensure!(next_submission(Duration::from_secs(2)).is_none(), "a wrong token was served");
    ensure!(!wrong.stdout.contains("\"status\""), "{}", wrong.stdout);
    // Root with the right token: another user, refused by the peer check.
    let root = produce(Some("root"), &token)?;
    ensure!(next_submission(Duration::from_secs(2)).is_none(), "root's connection was served");
    ensure!(!root.stdout.contains("\"status\""), "{}", root.stdout);
    println!("CROP: a wrong token and root's connection were refused");
    session.pty.kill()?;
    Ok(())
}

/// Spec §9.2, §9.1, §6.8: the Linux `console` the session host installs beside the agent, on a
/// Full-level kernel's `PATH` once the agent checked it: `console show` attaches a table through
/// the agent's socket to the session's endpoint; with no Console around it prints the text; in a
/// kernel session without CROP (the fallback's) it says CROP is not available. The kernel's
/// environment names its daemon's channel.
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_3b_console_show_inside_the_distribution() -> Result<()> {
    use console_host::crop::Endpoint;
    use console_protocol::host::CropMessage;
    use console_session::CropTaken;
    let Some(distro) = distro("live_3b_console_show_inside_the_distribution") else {
        return Ok(());
    };
    let setup = setup(agent_path()?)?;
    ensure!(setup.cli.is_file(), "no Linux console at {}", setup.cli.display());
    let (submissions_tx, mut submissions) = mpsc::channel(1);
    let endpoint = Arc::new(Endpoint::start(submissions_tx)?);
    // The session host's loop: every submission is taken, and the items are kept.
    let (items_tx, items) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Some(submission) = submissions.blocking_recv() {
            let taken = match &submission.message {
                CropMessage::Item(item) => {
                    let _ = items_tx.send((item.kind.clone(), item.fallback_text.clone()));
                    CropTaken::Item(console_domain::item::ItemState::Ok)
                }
                CropMessage::AssetPart(_) => CropTaken::Part,
            };
            let _ = submission.reply.send(taken);
        }
    });
    let launch = launch(&distro, "/bin/bash", KernelLevel::Full);
    let (bash, took) = start_with(&launch, &setup, Some(&endpoint))?;
    println!("MEASURE start.agent.with_cli_ms {:.0}", took.as_secs_f64() * 1000.0);
    ensure!(bash.kernel.wsl_fallback().is_none(), "{:?}", bash.kernel.wsl_fallback());
    ensure!(bash.greet()? == "bash");
    let from = bash.terminal.len();
    let (_, exit) = bash.run("echo channel-$CONSOLE_CHANNEL at-$(command -v console)")?;
    ensure!(exit == Some(0));
    let at = bash.terminal.wait_for(b"channel-test at-/", from, TIMEOUT)?;
    let line =
        String::from_utf8_lossy(&bash.terminal.bytes_from(at)).lines().next().map(str::to_owned);
    println!("console on the kernel's PATH: /{}", line.unwrap_or_default().trim());
    let csv = "printf 'name,duration_ms\\nparse,12.4\\nrender,8.1\\n' > /tmp/results.csv";
    ensure!(bash.run(csv)?.1 == Some(0));
    let shown = Instant::now();
    let (_, exit) = bash.run("console show /tmp/results.csv")?;
    ensure!(exit == Some(0), "console show: {exit:?}");
    let (kind, text) = items.recv_timeout(TIMEOUT).context("no item from console show")?;
    println!("console show: {kind} after {:?}: {text:?}", shown.elapsed());
    ensure!(kind == "console.table" && text.contains("parse"), "{kind}: {text}");
    // Outside Console: the text.
    let from = bash.terminal.len();
    let outside = "env -u CONSOLE_CROP_ENDPOINT -u CONSOLE_CROP_TOKEN -u CONSOLE_KERNEL_SESSION_ID \
                   console show /tmp/results.csv";
    ensure!(bash.run(outside)?.1 == Some(0));
    bash.terminal.wait_for(b"render", from, TIMEOUT)?;
    // In a kernel session without CROP: it says so, and shows the text.
    let from = bash.terminal.len();
    let without =
        "env -u CONSOLE_CROP_ENDPOINT -u CONSOLE_CROP_TOKEN console show /tmp/results.csv";
    ensure!(bash.run(without)?.1 == Some(0));
    bash.terminal.wait_for(b"CROP is not available", from, TIMEOUT)?;
    ensure!(items.try_recv().is_err(), "no item without the endpoint");
    bash.kernel.kill();
    ensure!(bash.exit(TIMEOUT)? == KernelExit::Signal(9));
    Ok(())
}

/// Paths through the distribution's own `wslpath`, both ways.
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_4_paths_through_wslpath() -> Result<()> {
    let Some(distro) = distro("live_4_paths_through_wslpath") else { return Ok(()) };
    let launcher = launcher()?;
    let binary = agent_binary()?;
    let target = WslTarget { distro: &distro, user: None };
    let agent = start_agent(&launcher, &target, &binary, Timeouts::default(), &Cancel::new())
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let cases: [(Direction, &[u8], &str); 4] = [
        (Direction::ToLinux, br"C:\Windows\System32", "/mnt/c/Windows/System32"),
        (Direction::ToLinux, br"C:\Program Files", "/mnt/c/Program Files"),
        (Direction::ToLinux, b"C:/Users", "/mnt/c/Users"),
        (Direction::ToWindows, b"/etc", ""),
    ];
    for (to, path, expected) in cases {
        let translated = agent.translate(to, path, TIMEOUT)?;
        let Translation::Path(result) = &translated else {
            bail!("{}: {translated:?}", String::from_utf8_lossy(path))
        };
        let result = String::from_utf8_lossy(result).into_owned();
        println!("wslpath: {} -> {result}", String::from_utf8_lossy(path));
        if expected.is_empty() {
            ensure!(result.contains(&distro) && result.ends_with("\\etc"), "{result}");
        } else {
            ensure!(result == expected, "{result}");
        }
    }
    Ok(())
}

// --- measurements and fidelity, agent and fallback ---------------------------------------------

/// What the fidelity cases print, and what each must look like on arrival.
const FIDELITY: [(&str, &[u8]); 5] = [
    ("marker (OSC 7711)", b"\x1b]7711;console-fidelity\x1b\\"),
    ("OSC 133", b"\x1b]133;A\x07"),
    ("OSC 8 hyperlink", b"\x1b]8;;https://example.com/\x1b\\link\x1b]8;;\x1b\\"),
    ("DEC 2026 begin", b"\x1b[?2026h"),
    ("DEC 2026 end", b"\x1b[?2026l"),
];

/// M-03 (indicative: a keystroke to its echo at the shell's prompt), M-08 (a flood of
/// `bytes` through the terminal), and the fidelity cases, for `mode`.
fn measure(mode: &str, running: &Running, distro: &str, flood_bytes: usize) -> Result<()> {
    let terminal = &running.terminal;
    terminal.wait_for(b"$", 0, TIMEOUT)?;
    std::thread::sleep(Duration::from_millis(500));
    // M-03, indicative: 30 keystrokes, each erased again.
    let mut samples = Vec::new();
    for _ in 0..30 {
        let from = terminal.len();
        let typed = Instant::now();
        running.kernel.write(b"x".to_vec(), None);
        terminal.wait_for(b"x", from, TIMEOUT)?;
        samples.push(typed.elapsed());
        running.kernel.write(b"\x15".to_vec(), None);
        std::thread::sleep(Duration::from_millis(30));
    }
    let (p50, p95) = percentiles(&mut samples);
    println!("MEASURE M-03.{mode}.key_to_echo_ms p50 {p50:.2} p95 {p95:.2} (30 keys)");
    // Fidelity: the sequences, printed by the shell from a file.
    let mut file = Vec::new();
    for (_, bytes) in FIDELITY {
        file.extend_from_slice(bytes);
    }
    file.extend_from_slice(b"\n");
    let written =
        in_distro(distro, None, &["/bin/sh", "-c", "cat > /tmp/console-fidelity"], &file)?;
    ensure!(written.code == Some(0), "{}", written.stderr);
    let from = terminal.len();
    running.kernel.write(b"cat /tmp/console-fidelity; echo fidelity-$((40+2))\r".to_vec(), None);
    let end = terminal.wait_for(b"fidelity-42", from, TIMEOUT)?;
    let arrived = &terminal.bytes_from(from)[..end - from];
    for (name, bytes) in FIDELITY {
        let intact = arrived.windows(bytes.len()).any(|window| window == bytes);
        println!("FIDELITY {mode} {name}: {}", if intact { "intact" } else { "NOT intact" });
    }
    // M-08: a flood of plain text, then a line after it.
    let from = terminal.len();
    let command = format!(
        "yes 0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abc | \
         head -c {flood_bytes}; echo flood-$((6*7))-done\r"
    );
    let flooded = Instant::now();
    running.kernel.write(command.into_bytes(), None);
    terminal.wait_for(b"flood-42-done", from, Duration::from_secs(170))?;
    let took = flooded.elapsed();
    let mb = flood_bytes as f64 / 1_048_576.0;
    println!(
        "MEASURE M-08.{mode}.flood {mb:.0} MiB in {:.2} s: {:.1} MiB/s ({} terminal bytes arrived)",
        took.as_secs_f64(),
        mb / took.as_secs_f64(),
        terminal.len() - from
    );
    Ok(())
}

/// M-03, M-08, and fidelity through the agent (Raw level: the shell's own prompt).
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_5_measurements_through_the_agent() -> Result<()> {
    let Some(distro) = distro("live_5_measurements_through_the_agent") else { return Ok(()) };
    let setup = setup(agent_path()?)?;
    let (bash, _) = start(&launch(&distro, "/bin/bash", KernelLevel::Raw), &setup)?;
    ensure!(bash.kernel.wsl_fallback().is_none());
    measure("agent", &bash, &distro, 64 * 1024 * 1024)?;
    bash.kernel.kill();
    ensure!(bash.exit(TIMEOUT)? == KernelExit::Signal(9));
    Ok(())
}

/// The transport's own limits, for M-08: 64 MiB through `wsl.exe`'s standard output with no
/// pseudoterminal and no agent, and the same flood into a pseudoterminal inside the
/// distribution (`script`), read there.
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_5b_transport_baselines() -> Result<()> {
    let Some(distro) = distro("live_5b_transport_baselines") else { return Ok(()) };
    const BYTES: usize = 64 * 1024 * 1024;
    let mut child = Command::new(launcher()?.program)
        .args(["--distribution", &distro, "--exec", "head", "-c", &BYTES.to_string()])
        .arg("/dev/zero")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child.stdout.take().context("stdout")?;
    let started = Instant::now();
    let mut buffer = vec![0u8; 256 * 1024];
    let mut total = 0;
    loop {
        match stdout.read(&mut buffer)? {
            0 => break,
            read => total += read,
        }
    }
    let took = started.elapsed();
    drop(child.wait());
    ensure!(total == BYTES, "{total} bytes");
    println!(
        "MEASURE M-08.baseline.wsl_exe_pipe 64 MiB in {:.2} s: {:.1} MiB/s",
        took.as_secs_f64(),
        64.0 / took.as_secs_f64()
    );
    let flood = "yes 0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abc \
                 | head -c 67108864";
    let script = format!(
        "command -v script >/dev/null || exit 3; s=$(date +%s%N); \
         script -qfec '{flood}' /dev/null > /dev/null; e=$(date +%s%N); echo $(( (e - s) / 1000000 ))"
    );
    let inside = sh(&distro, None, &script)?;
    match (inside.code, inside.stdout.trim().parse::<f64>()) {
        (Some(0), Ok(ms)) if ms > 0.0 => println!(
            "MEASURE M-08.baseline.pty_inside_the_distribution 64 MiB in {:.2} s: {:.1} MiB/s",
            ms / 1000.0,
            64.0 / (ms / 1000.0)
        ),
        _ => println!("SKIP (one case): no `script` in the distribution: {}", inside.stderr),
    }
    Ok(())
}

/// The fallback (spec §6.10): no agent ships, so `wsl.exe` runs under ConPTY at Raw level; its
/// start-up, M-03, M-08, and fidelity, for comparison.
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_6_fallback_measurements() -> Result<()> {
    let Some(distro) = distro("live_6_fallback_measurements") else { return Ok(()) };
    let missing = profile_dir().join("no-wsl-agent-here");
    let setup = setup(missing)?;
    let (bash, took) = start(&launch(&distro, "", KernelLevel::Raw), &setup)?;
    ensure!(bash.kernel.wsl_fallback() == Some(FallbackReason::NotShipped));
    ensure!(bash.integration.is_none());
    let prompt = Instant::now();
    bash.terminal.wait_for(b"$", 0, TIMEOUT)?;
    println!(
        "MEASURE start.fallback_to_prompt_ms {:.0}",
        (took + prompt.elapsed()).as_secs_f64() * 1000.0
    );
    measure("fallback", &bash, &distro, 64 * 1024 * 1024)?;
    bash.kernel.kill();
    let exit = bash.exit(TIMEOUT)?;
    println!("fallback kill: {exit:?}");
    Ok(())
}

// --- lifecycle ---------------------------------------------------------------------------------

/// The agents of the default user running in the distribution.
fn agents_running(distro: &str) -> Result<usize> {
    // An agent runs as `/proc/self/fd/3` (the descriptor it was verified through); its
    // executable is the installed file. Other users' processes cannot be read, and are not
    // counted.
    let listed = sh(
        distro,
        None,
        "for p in /proc/[0-9]*; do readlink $p/exe; done 2>/dev/null |          grep -c 'console-wsl-agen[t]-' || true",
    )?;
    Ok(listed.stdout.trim().parse().unwrap_or(0))
}

/// A session that ends takes its agent and kernel with it: killing the kernel and letting go of
/// it ends `wsl.exe`, and with it the agent inside the distribution.
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_7_an_ended_session_leaves_no_agent() -> Result<()> {
    let Some(distro) = distro("live_7_an_ended_session_leaves_no_agent") else { return Ok(()) };
    let setup = setup(agent_path()?)?;
    let before = agents_running(&distro)?;
    let (bash, _) = start(&launch(&distro, "/bin/bash", KernelLevel::Raw), &setup)?;
    ensure!(agents_running(&distro)? == before + 1, "the agent runs");
    bash.kernel.kill();
    ensure!(bash.exit(TIMEOUT)? == KernelExit::Signal(9));
    drop(bash);
    let deadline = Instant::now() + Duration::from_secs(20);
    let ended = Instant::now();
    while agents_running(&distro)? > before {
        ensure!(Instant::now() < deadline, "the agent outlived its session");
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("the agent ended {:?} after the session let go of its kernel", ended.elapsed());
    Ok(())
}

/// `wsl --shutdown` while a kernel runs: the session is lost (`Lost(WslStopped)`), and the next
/// start, the distribution's VM starting again, works.
#[test]
#[ignore] // STATUS: stops WSL and changes the distribution: only on a --wsl farm builder (see the top of this file)
fn live_8_wsl_shutdown_loses_the_session() -> Result<()> {
    let Some(distro) = distro("live_8_wsl_shutdown_loses_the_session") else { return Ok(()) };
    let setup = setup(agent_path()?)?;
    let (bash, _) = start(&launch(&distro, "/bin/bash", KernelLevel::Raw), &setup)?;
    bash.terminal.wait_for(b"$", 0, TIMEOUT)?;
    let stopped = Instant::now();
    let shutdown = Command::new(launcher()?.program).arg("--shutdown").status()?;
    ensure!(shutdown.success(), "wsl --shutdown: {shutdown:?}");
    let exit = bash.exit(TIMEOUT)?;
    println!(
        "wsl --shutdown: {exit:?}, lost {:?}, after {:?}",
        bash.kernel.lost(),
        stopped.elapsed()
    );
    ensure!(exit == KernelExit::Unknown, "{exit:?}");
    ensure!(bash.kernel.lost() == Some(LostReason::WslStopped), "{:?}", bash.kernel.lost());
    drop(bash);
    let (again, took) = start(&launch(&distro, "/bin/bash", KernelLevel::Raw), &setup)?;
    ensure!(again.kernel.wsl_fallback().is_none());
    println!("MEASURE start.agent.vm_stopped_ms {:.0}", took.as_secs_f64() * 1000.0);
    again.kernel.kill();
    drop(again.exit(TIMEOUT));
    Ok(())
}
