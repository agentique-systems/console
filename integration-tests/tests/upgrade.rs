//! Upgrade survival with real daemons and session hosts started from versioned build
//! directories (spec §6.3, §6.8, §10.4, Scenario R; `console_platform::builds`).
//!
//! Each scenario installs builds of this checkout's daemon, each with a session host, into an
//! install root of its own (`builds::install`, the dev layout), seeds the store of a daemon on a
//! channel of its own, and runs daemons from those build directories: directly, as children of
//! the test that it kills to crash them, and autostarted by the next client (detached; the
//! harness stops it by request). A daemon starts its session hosts from its own build
//! directory, so the hosts of an older build keep running their own binaries after a newer
//! daemon adopted them.
//!
//! **Processes.** As in `kernels.rs`: session hosts are detached; a scenario ends its kernels
//! through the daemon, and `HostsGuard` ends what a failed scenario leaves. On Windows a test
//! inside cargo's job cannot start hosts detached; the scenarios then print a visible `SKIP`
//! (run them with `remote run --direct-nextest`).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_client::{Autostart, Client, ClientError};
use console_domain::completion::CompletionRequest;
use console_domain::document::{CellKind, Document, SystemNotice};
use console_domain::env::ExecEnv;
use console_domain::history::HistoryQuery;
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_domain::kernel::{
    KernelExit, KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, LostReason,
};
use console_domain::output::OutputSource;
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use console_integration_tests::harness::{
    DaemonHarness, NEVER_IDLE_SECS, STEP, consoled_program, eventually, hex,
};
use console_integration_tests::notebook::{
    Answer, HostsGuard, Request, Seeded, call, host_refused, kernel_sessions, registry_dir, seed,
    start_kernel, store_root, stored_document, stored_lines, wait_kernel,
};
use console_integration_tests::os;
use console_integration_tests::runner::{self, Scenario};
use console_platform::builds::{self, Build};
use console_platform::registry::{Registration, register, registration_path};
use console_protocol::Channel;
use console_protocol::client::pb;
use console_protocol::common::handshake::ClientKind;
use console_protocol::common::{ErrorCode, WireId};

fn main() {
    let scenarios: &[Scenario] = &[
        ("scenario_r_kernels_survive_a_daemon_crash_and_an_upgrade", scenario_r),
        ("scenario_r_a_hand_over_upgrades_without_a_kill", hand_over),
        ("a_newer_daemon_adopts_the_hosts_of_the_previous_host_protocol", previous_protocol),
        ("a_newer_daemon_leaves_the_running_host_of_a_session_its_store_ended", ended_host),
        ("a_registration_that_cannot_be_read_never_makes_its_session_lost", unknown_registrations),
    ];
    runner::main(scenarios)
}

/// The daemons' log level: `info` holds every line the scenarios look for, and keeps the log
/// of a scenario whose kernels print all the time far from its rotation.
const LOG_LEVEL: &str = "info";

/// How often the ticking kernels print a line, in milliseconds.
const TICK_MS: u64 = 20;

/// How long a scenario leaves its kernels without a daemon.
const OUTAGE: Duration = Duration::from_secs(2);

/// Tick lines a kernel printed during an outage that its run must show afterwards: half of
/// those it printed, which leaves room for the rows still on its screen (not output yet).
const OUTAGE_LINES: u64 = OUTAGE.as_millis() as u64 / TICK_MS / 2;

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// A program built with this suite, next to `consoled`.
fn program(name: &str) -> anyhow::Result<PathBuf> {
    let path = consoled_program()?.with_file_name(exe(name));
    ensure!(
        path.is_file(),
        "{} is missing: build it with this suite (nextest run -p console-integration-tests \
         -p consoled -p console-host)",
        path.display()
    );
    Ok(path)
}

/// Installs a build named `name` of this checkout's daemon for `channel`, with `host` as its
/// `console-host`.
fn install(
    root: &Path,
    channel: &Channel,
    name: &str,
    installed: u64,
    host: &Path,
) -> anyhow::Result<Build> {
    let files = [
        (consoled_program()?, PathBuf::from(exe("consoled"))),
        (host.to_path_buf(), PathBuf::from(exe("console-host"))),
    ];
    Ok(builds::install(root, name, channel, installed, &files)?)
}

/// A Raw-level kernel that prints `tick 0`, `tick 1`, … until it is ended.
fn tick_kernel() -> anyhow::Result<LaunchSpec> {
    Ok(LaunchSpec {
        env: ExecEnv::Host,
        program: program("it-upgrade")?.to_string_lossy().into_owned(),
        args: vec!["tick".to_owned(), TICK_MS.to_string()],
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Raw,
    })
}

/// A daemon started from a build directory as a child of the test. Killing it is a crash;
/// dropping it kills it.
struct ChildDaemon(Option<Child>);

impl ChildDaemon {
    /// Starts the daemon of `build` on the harness's channel and data directory, and returns
    /// the connection that found it serving.
    fn start(harness: &DaemonHarness, build: &Build) -> anyhow::Result<(ChildDaemon, Client)> {
        let mut command = Command::new(build.dir().join(exe("consoled")));
        command
            .arg("--channel")
            .arg(harness.channel().as_str())
            .arg("--data-dir")
            .arg(harness.data_dir())
            .arg("--idle-exit-secs")
            .arg(harness.idle_exit_secs().to_string())
            .args(["--log-level", LOG_LEVEL])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        os::quiet(&mut command);
        let mut daemon = ChildDaemon(Some(command.spawn().context("start consoled")?));
        let deadline = Instant::now() + STEP;
        loop {
            match harness.client_no_autostart(ClientKind::Cli) {
                Ok(client) => return Ok((daemon, client)),
                Err(ClientError::NotRunning) => {}
                Err(error) => bail!("the daemon is not reachable: {error}"),
            }
            if let Some(child) = daemon.0.as_mut()
                && let Some(status) = child.try_wait()?
            {
                bail!("the daemon exited at startup with {status}");
            }
            ensure!(Instant::now() < deadline, "the daemon did not serve within {STEP:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits until the daemon exits by itself, at most `limit`, and returns how it exited.
    fn exited(&mut self, limit: Duration) -> anyhow::Result<std::process::ExitStatus> {
        let child = self.0.as_mut().context("the daemon is gone already")?;
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = child.try_wait()? {
                self.0 = None;
                return Ok(status);
            }
            ensure!(Instant::now() < deadline, "the daemon did not exit within {limit:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Kills the daemon (`TerminateProcess` / `SIGKILL`): a crash.
    fn kill(&mut self) -> anyhow::Result<()> {
        if let Some(mut child) = self.0.take() {
            child.kill().context("kill the daemon")?;
            child.wait().context("reap the daemon")?;
        }
        Ok(())
    }
}

impl Drop for ChildDaemon {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

/// A client whose connect starts the daemon of `build` (detached) when none serves the
/// channel: the next client after a crash, or the first one of a newer build. Called only
/// once session hosts were started detached, so a start this test's job refuses is an error.
fn autostarting(harness: &DaemonHarness, build: &Build) -> anyhow::Result<Client> {
    let mut options = harness.options(ClientKind::Cli);
    let Autostart::IfAbsent { daemon_program, daemon_args, .. } = &mut options.autostart else {
        bail!("the harness does not start daemons");
    };
    *daemon_program = build.dir().join(exe("consoled"));
    *daemon_args = vec![
        "--idle-exit-secs".into(),
        harness.idle_exit_secs().to_string().into(),
        "--log-level".into(),
        LOG_LEVEL.into(),
    ];
    Client::connect(&options).context("connect, starting the daemon")
}

/// The value of `name=` in a log line.
fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    line.split_whitespace().find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
}

/// The index of the `LISTENING` line of the daemon that serves `client`, and the build it
/// names.
fn serving(harness: &DaemonHarness, client: &Client) -> anyhow::Result<(usize, String)> {
    let instance = hex(&client.daemon().instance.to_bytes());
    let log = harness.log();
    let (at, line) = log
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains(consoled::log_message::LISTENING))
        .find(|(_, line)| field(line, "instance") == Some(instance.as_str()))
        .context("no daemon logged the instance of this client")?;
    Ok((at, field(line, "build").context("the LISTENING line names no build")?.to_owned()))
}

/// The `BUILDS_COLLECTED` line the daemon whose `LISTENING` line is `listening` logged.
fn collected_after(harness: &DaemonHarness, listening: usize) -> Option<String> {
    let log = harness.log();
    let mut after = log.lines().skip(listening + 1);
    after
        .find(|line| {
            line.contains(consoled::log_message::BUILDS_COLLECTED)
                || line.contains(consoled::log_message::LISTENING)
        })
        .filter(|line| line.contains(consoled::log_message::BUILDS_COLLECTED))
        .map(str::to_owned)
}

/// How many times the daemon whose `LISTENING` line is `listening` (and any after it)
/// connected to the host of `kernel` at host protocol `version`.
fn connections_at(
    harness: &DaemonHarness,
    listening: usize,
    kernel: KernelSessionId,
    version: &str,
) -> usize {
    let kernel = kernel.to_string();
    harness
        .log()
        .lines()
        .skip(listening + 1)
        .filter(|line| line.contains(consoled::hosts::supervisor::CONNECTED))
        .filter(|line| field(line, "kernel_session") == Some(kernel.as_str()))
        .filter(|line| field(line, "protocol") == Some(version))
        .count()
}

/// The number of `tick` lines at the start of `lines`: `tick 0`, `tick 1`, … in order and each
/// once, blank rows aside. Any other line is an error: a line lost, repeated, or out of order.
fn ticks(lines: &[String]) -> anyhow::Result<u64> {
    let mut expected = 0_u64;
    for line in lines.iter().map(|line| line.trim()).filter(|line| !line.is_empty()) {
        ensure!(line == format!("tick {expected}"), "{line:?} where \"tick {expected}\" belongs");
        expected += 1;
    }
    Ok(expected)
}

/// The text of the lines of `source` as the daemon serves them (spec §7.4 kind 2), from the
/// first; none may have been removed.
fn served_lines(client: &Client, source: OutputSource) -> anyhow::Result<Vec<String>> {
    let mut lines = Vec::new();
    loop {
        let next = lines.len() as u64;
        let page = client.fetch_output(source, next, 0)?;
        ensure!(page.first_line == next, "lines {next}..{} were removed", page.first_line);
        if page.lines.is_empty() {
            return Ok(lines);
        }
        lines.extend(page.lines.iter().map(|line| line.text.text().to_owned()));
        if lines.len() as u64 >= page.size.lines {
            return Ok(lines);
        }
    }
}

/// Waits until the run of every kernel serves at least its `minimum` of tick lines, all of
/// them complete and in order; returns the counts.
fn wait_ticks(
    client: &Client,
    runs: &[RunId],
    minimum: &[u64],
    what: &str,
) -> anyhow::Result<Vec<u64>> {
    let deadline = Instant::now() + STEP;
    loop {
        let counts = runs
            .iter()
            .map(|run| ticks(&served_lines(client, OutputSource::Run(*run))?))
            .collect::<anyhow::Result<Vec<u64>>>()?;
        if counts.iter().zip(minimum).all(|(count, minimum)| count >= minimum) {
            return Ok(counts);
        }
        ensure!(
            Instant::now() < deadline,
            "{what}: the runs serve {counts:?} tick lines, at least {minimum:?} expected"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Every kernel is still the same live session, running the same run.
fn still_running(
    client: &Client,
    kernels: &[KernelSessionId],
    runs: &[RunId],
) -> anyhow::Result<()> {
    let all = kernel_sessions(client)?;
    for (kernel, run) in kernels.iter().zip(runs) {
        let state = all.iter().find(|info| info.id == *kernel).map(|info| info.state);
        ensure!(state == Some(KernelState::Busy(*run)), "kernel {kernel} is {state:?}");
    }
    Ok(())
}

/// No surface shows "Session ended": no kernel was lost.
fn none_lost(document: &Document) -> anyhow::Result<()> {
    let lost = document
        .cells()
        .iter()
        .any(|cell| matches!(cell.kind, CellKind::System(SystemNotice::SessionEnded { .. })));
    ensure!(!lost, "a kernel session was lost");
    Ok(())
}

/// Waits until everything the daemon changed before is in its store. What a client lists comes
/// from the daemon's memory, and a change is shown before it is stored (ADR-112); a history
/// query is a read that the store thread runs after every write queued before it. A scenario
/// that kills the daemon calls this first, so that the next daemon finds what the test saw.
fn stored(client: &Client) -> anyhow::Result<()> {
    client.query_history(&HistoryQuery::default(), None, 1).context("a read behind the writes")?;
    Ok(())
}

/// Ends a kernel by the user's explicit choice and waits until it has ended.
fn end_kernel(client: &Client, kernel: KernelSessionId) -> anyhow::Result<KernelSessionInfo> {
    let end = Request::EndKernel(pb::EndKernel { kernel_session: kernel.to_wire() });
    ensure!(matches!(call(client, end)?, Answer::Done(_)), "end_kernel was not done");
    wait_kernel(client, kernel, "ended", KernelState::is_final)
}

/// Waits until no program runs from `build`, then collects the builds older than `current`
/// until `build` is removed (a host process that just exited may still hold its files for a
/// moment on Windows; a collection then keeps the build and the next one removes it).
fn collected_once_unused(build: &Build, current: &Build) -> anyhow::Result<()> {
    eventually("no program runs from the older build", || {
        builds::in_use(build).is_ok_and(|used| !used)
    })?;
    let mut last = None;
    let removed = eventually("the older build is removed", || {
        last = Some(builds::collect_older(current, current.channel()));
        !build.dir().exists()
    });
    removed.with_context(|| format!("the last collection: {last:?}"))?;
    ensure!(current.dir().join(exe("consoled")).is_file(), "the current build is untouched");
    Ok(())
}

/// Runs `body` against a harness whose clients may start daemons; afterwards no session host
/// may be left registered (one that is, of a failed scenario, is ended).
fn with_harness(
    tag: &str,
    body: impl FnOnce(&mut DaemonHarness) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut harness = DaemonHarness::autostart_idle(tag, NEVER_IDLE_SECS)?;
    let hosts = HostsGuard::new(&harness);
    let result = body(&mut harness);
    let log = harness.log_tail();
    let left = hosts.end_all();
    result.map_err(|error| anyhow!("{error:#}\n{log}"))?;
    ensure!(left == 0, "{left} session host(s) were left running\n{log}");
    Ok(())
}

/// Spec Scenario R, §6.8, §10.4: five kernels with running cells survive a daemon crash and an
/// upgrade, and no kernel ends without an explicit choice.
///
/// The daemon of build "r-old" (a child of the test) starts five kernels, each a run that
/// prints a line every 20 ms. It is killed; the kernels go on, their hosts hold the output.
/// It is started again and every run serves its complete output, the lines printed while no
/// daemon ran included, every line once and in order. It is killed again, and the next
/// client, of the newer build "r-new", starts that build's daemon: it adopts the hosts of the
/// older build, which keep running their own binaries; again every run serves its complete
/// output. The newer daemon refuses to stop while the kernels live; they end only when the
/// user ends them. The older build stays in use while its hosts run and is removed once
/// nothing runs from it.
fn scenario_r() -> anyhow::Result<()> {
    const SCENARIO: &str = "scenario_r_kernels_survive_a_daemon_crash_and_an_upgrade";
    const KERNELS: usize = 5;
    let install_root = tempfile::tempdir()?;
    let root = install_root.path().join("builds");
    let host = program("console-host")?;
    let launch = tick_kernel()?;
    with_harness("r", |harness| {
        let channel = harness.channel().clone();
        let old = install(&root, &channel, "r-old", 1, &host)?;
        let new = install(&root, &channel, "r-new", 2, &host)?;
        let seeded: Vec<Seeded> =
            (0..KERNELS).map(|_| seed(harness, launch.clone())).collect::<Result<_, _>>()?;

        // The older build's daemon starts five kernels, each with a running cell.
        let (mut daemon, client) = ChildDaemon::start(harness, &old)?;
        ensure!(serving(harness, &client)?.1 == old.name(), "the older build serves");
        let mut kernels = Vec::new();
        let mut runs = Vec::new();
        for surface in &seeded {
            kernels.push(start_kernel(&client, surface.surface)?.id);
        }
        for kernel in &kernels {
            let running = wait_kernel(&client, *kernel, "running", |s| {
                matches!(s, KernelState::Busy(_)) || s.is_final()
            })?;
            if host_refused(harness, &running, SCENARIO)? {
                drop(client);
                daemon.kill()?;
                return Ok(());
            }
            let KernelState::Busy(run) = running.state else {
                bail!("kernel {kernel} is {:?}", running.state);
            };
            runs.push(run);
        }
        let before = wait_ticks(&client, &runs, &[10; KERNELS], "before the crash")?;
        stored(&client)?;
        drop(client);

        // The daemon crashes; the kernels go on without one.
        daemon.kill()?;
        std::thread::sleep(OUTAGE);
        let (mut daemon, client) = ChildDaemon::start(harness, &old)?;
        still_running(&client, &kernels, &runs)?;
        let minimum: Vec<u64> = before.iter().map(|count| count + OUTAGE_LINES).collect();
        let after_crash = wait_ticks(&client, &runs, &minimum, "after the crash")?;
        stored(&client)?;
        drop(client);

        // An upgrade: the older daemon is gone while its hosts live, and the next client, of
        // the newer build, starts the newer daemon.
        daemon.kill()?;
        std::thread::sleep(OUTAGE);
        let client = autostarting(harness, &new)?;
        let (listening, build) = serving(harness, &client)?;
        ensure!(build == new.name(), "the newer build serves, not {build}");
        still_running(&client, &kernels, &runs)?;
        let minimum: Vec<u64> = after_crash.iter().map(|count| count + OUTAGE_LINES).collect();
        let after_upgrade = wait_ticks(&client, &runs, &minimum, "after the upgrade")?;

        // The older build's hosts hold it: the newer daemon's collection kept it.
        let mut collected = None;
        eventually("the newer daemon looked at the older builds", || {
            collected = collected_after(harness, listening);
            collected.is_some()
        })?;
        let collected = collected.unwrap_or_default();
        let kept = format!("in_use=[\"{}\"]", old.name());
        ensure!(collected.contains("removed=[]") && collected.contains(&kept), "{collected}");
        ensure!(old.dir().join(exe("console-host")).is_file(), "the older build is kept");
        ensure!(builds::in_use(&old)?, "the older build's hosts hold it");

        // No kernel ends without an explicit choice.
        match client.stop_daemon(false) {
            Err(ClientError::Remote(error)) => ensure!(error.code == ErrorCode::Busy, "{error:?}"),
            other => bail!("a stop without force must be refused while kernels live: {other:?}"),
        }
        ensure!(client.daemon_status()?.kernel_sessions == KERNELS as u32);
        for kernel in &kernels {
            let ended = end_kernel(&client, *kernel)?;
            ensure!(matches!(ended.state, KernelState::Ended(_)), "{:?}", ended.state);
        }
        collected_once_unused(&old, &new)?;
        drop(client);
        harness.stop()?;

        // What the store holds: every run complete, in order, ended; no session lost.
        for ((surface, run), served) in seeded.iter().zip(&runs).zip(&after_upgrade) {
            let stored = ticks(&stored_lines(harness, OutputSource::Run(*run))?)?;
            ensure!(stored >= *served, "run {run}: {stored} tick lines stored, {served} served");
            let document = stored_document(harness, surface.document)?;
            let record = document.run(*run).context("the run is stored")?;
            ensure!(record.ended_at.is_some(), "{record:?}");
            none_lost(&document)?;
        }
        println!(
            "scenario R: tick lines before the crash {before:?}, after it {after_crash:?}, \
             after the upgrade {after_upgrade:?}"
        );
        Ok(())
    })
}

/// How many times the daemon whose `LISTENING` line is `listening` (and any after it)
/// connected to the host of `kernel`, at any host protocol.
fn connections(harness: &DaemonHarness, listening: usize, kernel: KernelSessionId) -> usize {
    let kernel = kernel.to_string();
    harness
        .log()
        .lines()
        .skip(listening + 1)
        .filter(|line| line.contains(consoled::hosts::supervisor::CONNECTED))
        .filter(|line| field(line, "kernel_session") == Some(kernel.as_str()))
        .count()
}

/// The process ID each kernel's session host registered.
fn host_pids(harness: &DaemonHarness, kernels: &[KernelSessionId]) -> anyhow::Result<Vec<u32>> {
    let registry = registry_dir(harness);
    kernels
        .iter()
        .map(|kernel| Ok(Registration::read(&registration_path(&registry, *kernel))?.pid))
        .collect()
}

/// Spec Scenario R, §6.8 *Keep it running* (client 2.3 `stop_daemon` with `hand_over`): an
/// upgrade without a kill.
///
/// The daemon of build "h-old" (a child of the test) names its build and starts two kernels,
/// each a run that prints a line every 20 ms. A client asks it to hand over: the reply names no
/// kernel, and the daemon exits by itself, successfully, ending none. Its session hosts keep
/// their kernels and wait, registered under the same process IDs. The next client is one of the
/// older build "h-old" that reconnects first (client.md "Hand-over"): it still starts the daemon
/// of the newest build installed for the channel, "h-new", which adopts every host: the same
/// kernel sessions, the same host processes, the same runs, every line printed while no daemon
/// ran served once and in order. The kernels end only when the user ends them; nothing was
/// lost.
fn hand_over() -> anyhow::Result<()> {
    const SCENARIO: &str = "scenario_r_a_hand_over_upgrades_without_a_kill";
    const KERNELS: usize = 2;
    let install_root = tempfile::tempdir()?;
    let root = install_root.path().join("builds");
    let host = program("console-host")?;
    let launch = tick_kernel()?;
    with_harness("h", |harness| {
        let channel = harness.channel().clone();
        let old = install(&root, &channel, "h-old", 1, &host)?;
        let new = install(&root, &channel, "h-new", 2, &host)?;
        let seeded: Vec<Seeded> =
            (0..KERNELS).map(|_| seed(harness, launch.clone())).collect::<Result<_, _>>()?;

        let (mut daemon, client) = ChildDaemon::start(harness, &old)?;
        let status = client.daemon_status()?;
        ensure!(status.build == old.name(), "the daemon names its build: {status:?}");
        ensure!(
            client.daemon().build.as_ref().is_some_and(|build| build.name == old.name()),
            "the handshake names the build"
        );
        let mut kernels = Vec::new();
        let mut runs = Vec::new();
        for surface in &seeded {
            kernels.push(start_kernel(&client, surface.surface)?.id);
        }
        for kernel in &kernels {
            let running = wait_kernel(&client, *kernel, "running", |s| {
                matches!(s, KernelState::Busy(_)) || s.is_final()
            })?;
            if host_refused(harness, &running, SCENARIO)? {
                drop(client);
                daemon.kill()?;
                return Ok(());
            }
            let KernelState::Busy(run) = running.state else {
                bail!("kernel {kernel} is {:?}", running.state);
            };
            runs.push(run);
        }
        let before = wait_ticks(&client, &runs, &[10; KERNELS], "before the hand-over")?;
        let pids = host_pids(harness, &kernels)?;

        // The hand-over: no kernel ends, and the daemon exits by itself.
        let stopping = client.hand_over_daemon().context("hand over")?;
        ensure!(stopping.ending_kernels.is_empty(), "{stopping:?}");
        drop(client);
        let exit = daemon.exited(STEP)?;
        ensure!(exit.success(), "the daemon exited with {exit}");
        std::thread::sleep(OUTAGE);
        ensure!(host_pids(harness, &kernels)? == pids, "the same hosts wait, registered");

        // The next client is of the older build, and still starts the newer daemon (never its
        // own build's); that daemon adopts every host.
        let client = autostarting(harness, &old)?;
        let (listening, build) = serving(harness, &client)?;
        ensure!(build == new.name(), "the newer build serves, not {build}");
        still_running(&client, &kernels, &runs)?;
        for kernel in &kernels {
            eventually("the newer daemon adopts the host", || {
                connections(harness, listening, *kernel) >= 1
            })?;
        }
        ensure!(host_pids(harness, &kernels)? == pids, "the same host processes");
        let minimum: Vec<u64> = before.iter().map(|count| count + OUTAGE_LINES).collect();
        let after = wait_ticks(&client, &runs, &minimum, "after the hand-over")?;

        for kernel in &kernels {
            let ended = end_kernel(&client, *kernel)?;
            ensure!(matches!(ended.state, KernelState::Ended(_)), "{:?}", ended.state);
        }
        drop(client);
        harness.stop()?;
        for (surface, run) in seeded.iter().zip(&runs) {
            let document = stored_document(harness, surface.document)?;
            let record = document.run(*run).context("the run is stored")?;
            ensure!(record.ended_at.is_some(), "{record:?}");
            none_lost(&document)?;
        }
        println!("hand-over: tick lines before {before:?}, after {after:?}; hosts {pids:?}");
        Ok(())
    })
}

/// Spec §6.8 "Daemon upgrade: the new daemon reconnects to existing hosts (it supports the
/// previous host protocol version)", host.md "Connection", "Resume after a daemon restart".
///
/// The previous build's session host speaks host protocol 1.0 only (`it-upgrade`, installed as
/// that build's `console-host`). That build's daemon starts a Full-level kernel on it, runs a
/// command, and starts a run that reads input, which gets one line of input. The daemon is
/// killed, and the next client, of the current build, starts the current daemon. It adopts the
/// 1.0 host: the kernel is the same session, the reading run is still running and gets the
/// next line of input with a higher input number (one the host applies), a command runs and is
/// numbered after the others, a completion request is answered without asking the kernel (a
/// 1.0 host has no `complete`; the old host would end with an error), and the kernel ends when
/// the user ends it.
fn previous_protocol() -> anyhow::Result<()> {
    const SCENARIO: &str = "a_newer_daemon_adopts_the_hosts_of_the_previous_host_protocol";
    let install_root = tempfile::tempdir()?;
    let root = install_root.path().join("builds");
    let launch = LaunchSpec { level: KernelLevel::Full, args: Vec::new(), ..tick_kernel()? };
    with_harness("prev", |harness| {
        let channel = harness.channel().clone();
        let previous = install(&root, &channel, "p-previous", 1, &program("it-upgrade")?)?;
        let current = install(&root, &channel, "p-current", 2, &program("console-host")?)?;
        let seeded = seed(harness, launch)?;
        let (mut daemon, client) = ChildDaemon::start(harness, &previous)?;
        let (listening, _) = serving(harness, &client)?;
        let info = start_kernel(&client, seeded.surface)?;
        let ready =
            wait_kernel(&client, info.id, "ready", |s| s == KernelState::Idle || s.is_final())?;
        if host_refused(harness, &ready, SCENARIO)? {
            drop(client);
            daemon.kill()?;
            return Ok(());
        }
        ensure!(ready.state == KernelState::Idle && ready.level == KernelLevel::Full, "{ready:?}");
        eventually("the previous build's daemon speaks 1.0 with its host", || {
            connections_at(harness, listening, info.id, "1.0") >= 1
        })?;
        let first = run_command(&client, &seeded, info.id, "first")?;
        let reading = client.submit_command(seeded.document, "read")?.id;
        wait_kernel(&client, info.id, "reading", |s| s == KernelState::Busy(reading))?;
        let before = typed(&client, reading, "before", 1)?;
        stored(&client)?;
        drop(client);

        daemon.kill()?;
        let client = autostarting(harness, &current)?;
        let (listening, build) = serving(harness, &client)?;
        ensure!(build == current.name(), "the current build serves, not {build}");
        eventually("the current daemon adopts the 1.0 host", || {
            connections_at(harness, listening, info.id, "1.0") >= 1
        })?;
        let adopted =
            wait_kernel(&client, info.id, "reading", |s| s == KernelState::Busy(reading))?;
        ensure!(adopted.level == KernelLevel::Full, "{adopted:?}");
        let after = typed(&client, reading, "after", 2)?;
        ensure!(after > before, "input numbers go on across the adoption: {before}, {after}");
        client.input(reading, &InputEvent::Text("end".into()))?;
        wait_kernel(&client, info.id, "idle", |s| s == KernelState::Idle)?;
        let second = run_command(&client, &seeded, info.id, "second")?;
        let asked = CompletionRequest { before: "ran".into(), after: String::new() };
        client.complete(seeded.surface, &asked, 0).context("completion")?;
        let third = run_command(&client, &seeded, info.id, "third")?;

        let ended = end_kernel(&client, info.id)?;
        ensure!(ended.state == KernelState::Ended(KernelExit::Code(0)), "{:?}", ended.state);
        collected_once_unused(&previous, &current)?;
        drop(client);
        harness.stop()?;

        let document = stored_document(harness, seeded.document)?;
        let expected = [
            (first, 1, vec!["ran: first".to_owned()]),
            (reading, 2, vec!["got: before".to_owned(), "got: after".to_owned()]),
            (second, 3, vec!["ran: second".to_owned()]),
            (third, 4, vec!["ran: third".to_owned()]),
        ];
        for (run, number, text) in expected {
            let record = document.run(run).context("the run is stored")?;
            ensure!(record.execution_number == Some(number), "{record:?}");
            ensure!(record.status == RunStatus::Succeeded, "{record:?}");
            let lines = stored_lines(harness, OutputSource::Run(run))?;
            ensure!(lines == text, "{lines:?}");
        }
        none_lost(&document)?;
        println!(
            "previous protocol: adopted at host protocol 1.0; input numbers {before} before \
             and {after} after the adoption; runs numbered 1 to 4"
        );
        Ok(())
    })
}

/// Types `text` into the reading run of the old host and waits until it printed it as line
/// `count` of the run; returns the input's sequence number.
fn typed(client: &Client, run: RunId, text: &str, count: usize) -> anyhow::Result<u64> {
    let seq = client.input(run, &InputEvent::Text(text.to_owned()))?;
    eventually("the program got the input", || {
        served_lines(client, OutputSource::Run(run)).is_ok_and(|lines| {
            lines.len() == count && lines.last() == Some(&format!("got: {text}"))
        })
    })?;
    Ok(seq)
}

/// Spec §6.8, §10.4, host.md "End of a session": the next daemon looks at the registered host
/// of a session its store records as ended, and never ends a kernel to let it go.
///
/// The previous build's daemon starts a Full-level kernel on the 1.0 test host and is killed.
/// The store is then given the session's end, as a daemon that recorded the session as ended
/// on its own judgement (lost) would have stored it, while its kernel still runs. The current
/// daemon, started by the next client, does not reconnect to the session (it is not live) and
/// does not end its kernel: it leaves the host alone and says so. The host keeps running and
/// stays registered, its build stays in use, and the session stays as the store recorded it.
/// The test then ends the host itself. (A host whose session had ended is let go:
/// `consoled::hosts::release` tests.)
fn ended_host() -> anyhow::Result<()> {
    const SCENARIO: &str = "a_newer_daemon_leaves_the_running_host_of_a_session_its_store_ended";
    let install_root = tempfile::tempdir()?;
    let root = install_root.path().join("builds");
    let launch = LaunchSpec { level: KernelLevel::Full, args: Vec::new(), ..tick_kernel()? };
    with_harness("ended", |harness| {
        let channel = harness.channel().clone();
        let previous = install(&root, &channel, "e-previous", 1, &program("it-upgrade")?)?;
        let current = install(&root, &channel, "e-current", 2, &program("console-host")?)?;
        let seeded = seed(harness, launch)?;
        let (mut daemon, client) = ChildDaemon::start(harness, &previous)?;
        let info = start_kernel(&client, seeded.surface)?;
        let ready =
            wait_kernel(&client, info.id, "ready", |s| s == KernelState::Idle || s.is_final())?;
        if host_refused(harness, &ready, SCENARIO)? {
            drop(client);
            daemon.kill()?;
            return Ok(());
        }
        ensure!(ready.state == KernelState::Idle, "{ready:?}");
        stored(&client)?;
        drop(client);
        daemon.kill()?;

        let lost = KernelState::Lost(LostReason::HostLost);
        {
            let mut store = console_store::Store::open(&store_root(harness))?;
            let mut record = store
                .kernel_sessions()?
                .into_iter()
                .find(|record| record.info.id == info.id)
                .context("the kernel session is stored")?;
            record.info.state = lost;
            record.ended_at = Some(Timestamp(record.started_at.0 + 1));
            let mut txn = store.begin()?;
            txn.update_kernel_session(&record)?;
            txn.commit()?;
        }

        let client = autostarting(harness, &current)?;
        let (listening, _) = serving(harness, &client)?;
        let kernel = info.id.to_string();
        let mut left = None;
        eventually("the current daemon looked at the host", || {
            left = harness
                .log()
                .lines()
                .skip(listening + 1)
                .filter(|line| line.contains(consoled::hosts::release::LEFT_ALONE))
                .find(|line| field(line, "kernel_session") == Some(kernel.as_str()))
                .map(str::to_owned);
            left.is_some()
        })?;
        let left = left.unwrap_or_default();
        ensure!(field(&left, "how") == Some("still-running"), "{left}");
        ensure!(connections_at(harness, listening, info.id, "1.0") == 0, "it was not adopted");
        // Well after the grace: the kernel still runs.
        std::thread::sleep(consoled::hosts::release::RELEASE_GRACE);
        let registration = registration_path(&registry_dir(harness), info.id);
        ensure!(registration.exists(), "the host is still registered");
        ensure!(builds::in_use(&previous)?, "the host still runs from its build");
        let ended = HostsGuard::new(harness).end_all();
        ensure!(ended == 1, "the host the test ended: {ended}");
        collected_once_unused(&previous, &current)?;
        drop(client);
        harness.stop()?;
        let store = console_store::Store::open(&store_root(harness))?;
        let kept = store.kernel_sessions()?.into_iter().find(|record| record.info.id == info.id);
        ensure!(kept.as_ref().map(|record| record.info.state) == Some(lost), "{kept:?}");
        println!("ended host: left alone while its kernel ran ({left})");
        Ok(())
    })
}

/// Spec §6.8, §10.4: a registration that cannot be read never makes a session lost, and holds
/// back no other session.
///
/// A daemon starts three Full-level kernels on the 1.0 test host and is killed. The
/// registration of the second host is made unreadable (a directory under its name), that of
/// the third malformed (a format this build does not read). The next daemon reconnects to the
/// first at once; the other two wait, live, not lost. The second is ended meanwhile: the end
/// is recorded at once. When the registrations are readable again, the daemon finds both
/// hosts on its next look: the end reaches the second, which ends, and the third reconnects.
fn unknown_registrations() -> anyhow::Result<()> {
    const SCENARIO: &str = "a_registration_that_cannot_be_read_never_makes_its_session_lost";
    let install_root = tempfile::tempdir()?;
    let root = install_root.path().join("builds");
    let launch = LaunchSpec { level: KernelLevel::Full, args: Vec::new(), ..tick_kernel()? };
    with_harness("unknown", |harness| {
        let channel = harness.channel().clone();
        let build = install(&root, &channel, "w-build", 1, &program("it-upgrade")?)?;
        let seeded: Vec<Seeded> =
            (0..3).map(|_| seed(harness, launch.clone())).collect::<Result<_, _>>()?;
        let (mut daemon, client) = ChildDaemon::start(harness, &build)?;
        let mut kernels = Vec::new();
        for surface in &seeded {
            kernels.push(start_kernel(&client, surface.surface)?.id);
        }
        for kernel in &kernels {
            let ready =
                wait_kernel(&client, *kernel, "ready", |s| s == KernelState::Idle || s.is_final())?;
            if host_refused(harness, &ready, SCENARIO)? {
                drop(client);
                daemon.kill()?;
                return Ok(());
            }
            ensure!(ready.state == KernelState::Idle, "{ready:?}");
        }
        stored(&client)?;
        drop(client);
        daemon.kill()?;

        let registry = registry_dir(harness);
        let [healthy, unreadable, malformed] = [kernels[0], kernels[1], kernels[2]];
        let unreadable_path = registration_path(&registry, unreadable);
        std::fs::remove_file(&unreadable_path)?;
        std::fs::create_dir(&unreadable_path)?;
        let malformed_path = registration_path(&registry, malformed);
        std::fs::write(&malformed_path, "console-host-registration 99\nfrom a newer build\n")?;

        let (_daemon, client) = ChildDaemon::start(harness, &build)?;
        let (listening, _) = serving(harness, &client)?;
        eventually("the healthy host is reconnected at once", || {
            connections_at(harness, listening, healthy, "1.0") >= 1
        })?;
        let waits = |kernel: KernelSessionId| {
            let kernel = kernel.to_string();
            harness.log().lines().skip(listening + 1).any(|line| {
                line.contains("cannot be read; the session")
                    && field(line, "kernel_session") == Some(kernel.as_str())
            })
        };
        eventually("the other two wait", || waits(unreadable) && waits(malformed))?;
        let all = kernel_sessions(&client)?;
        for kernel in [unreadable, malformed] {
            let state = all.iter().find(|info| info.id == kernel).map(|info| info.state);
            ensure!(state == Some(KernelState::Idle), "{kernel} waits, live: {state:?}");
            ensure!(connections_at(harness, listening, kernel, "1.0") == 0, "not reconnected");
        }

        // The user ends a waiting session: recorded at once, told to its host once found.
        let end = Request::EndKernel(pb::EndKernel { kernel_session: unreadable.to_wire() });
        ensure!(matches!(call(&client, end)?, Answer::Done(_)), "end_kernel was not done");
        wait_kernel(&client, unreadable, "ending", |s| matches!(s, KernelState::Ending(_)))?;

        std::fs::remove_dir(&unreadable_path)?;
        for kernel in [unreadable, malformed] {
            register(&registry, &Registration { kernel_session: kernel, pid: 0 })?;
        }
        let ended = wait_kernel(&client, unreadable, "ended", KernelState::is_final)?;
        ensure!(ended.state == KernelState::Ended(KernelExit::Code(0)), "{:?}", ended.state);
        eventually("the third host is reconnected", || {
            connections_at(harness, listening, malformed, "1.0") >= 1
        })?;
        for kernel in [healthy, malformed] {
            let ended = end_kernel(&client, kernel)?;
            ensure!(ended.state == KernelState::Ended(KernelExit::Code(0)), "{:?}", ended.state);
        }
        drop(client);
        harness.stop()?;
        for surface in &seeded {
            none_lost(&stored_document(harness, surface.document)?)?;
        }
        println!(
            "unknown registrations: the healthy host reconnected at once; the unreadable and the \
             malformed one waited, live, and were found later (one ended while it waited)"
        );
        Ok(())
    })
}

/// Submits `text` to the surface's kernel and waits until its run has served its output and
/// the kernel is idle again.
fn run_command(
    client: &Client,
    seeded: &Seeded,
    kernel: KernelSessionId,
    text: &str,
) -> anyhow::Result<RunId> {
    let run = client.submit_command(seeded.document, text)?.id;
    eventually("the command ran", || {
        served_lines(client, OutputSource::Run(run))
            .is_ok_and(|lines| lines == [format!("ran: {text}")])
    })?;
    wait_kernel(client, kernel, "idle", |s| s == KernelState::Idle)?;
    Ok(run)
}
