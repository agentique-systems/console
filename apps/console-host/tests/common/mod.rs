//! What the `console-host` test binaries share: their `main` (the small part of the test
//! harness command line that `cargo test` and `cargo-nextest` use), the helper roles a
//! re-executed test binary plays (kernels that print, flood, or echo), a test daemon with a
//! store (spec §10.2: acknowledge what is stored), and guards that stop every process a test
//! started.
//!
//! **Processes.** A host started as a child of the test is killed through its `Child` handle if
//! the test does not end it otherwise; its kernel dies with it (the kernel's Job Object closes
//! with the host on Windows; the pseudoterminal hangs up on POSIX). A host started detached is
//! not a child: it is ended through its own endpoint, by killing its kernel and acknowledging
//! everything, after which it exits by itself ([`end_host`]). Nothing is ever killed by process
//! ID or by name (COMMON.md "The machine is in use by a person").

#![allow(dead_code, reason = "each test binary uses a part of the shared helpers")]

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use console_domain::clipboard::ClipboardWrite;
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::kernel::{FailureReason, KernelExit, KernelLevel, LaunchSpec, TerminalSize};
use console_domain::run::RunStatus;
use console_domain::screen::ScreenUpdate;
use console_platform::registry::{Registration, kernel_session_of};
use console_protocol::Channel;
use console_protocol::host::{CropReceipt, HostCommand, HostEvent, HostStatus, OutputStream};
use consoled::hosts::{ConnectionError, DaemonIdentity, FromHost, HostConnection};

/// Selects the role of a re-executed test binary.
pub const ROLE: &str = "CONSOLE_HOST_TEST_ROLE";
/// How many lines the `print` role prints.
pub const COUNT: &str = "CONSOLE_HOST_TEST_COUNT";
/// The exit code of the `print` role.
pub const EXIT: &str = "CONSOLE_HOST_TEST_EXIT";
/// A tag the `flood` role puts in every line.
pub const TAG: &str = "CONSOLE_HOST_TEST_TAG";

/// Set (to any value) where hosts must start detached: `remote run --direct-nextest` sets it
/// itself. A detachment or survival test that would print SKIP because breakaway was refused
/// fails instead ([`detachment_refused`]).
pub const REQUIRE_DETACHMENT: &str = "CONSOLE_REQUIRE_DETACHMENT";

/// How long one step of a test may take before it fails.
pub const STEP: Duration = Duration::from_secs(60);

/// A test: its name and its function.
pub type Test = (&'static str, fn());

/// The `main` of a test binary: plays a helper role when [`ROLE`] is set (kernel roles here,
/// others through `roles`), else runs the selected tests.
pub fn main(tests: &[Test], roles: fn(&str) -> Option<i32>) {
    if let Ok(role) = std::env::var(ROLE) {
        let code = kernel_role(&role).or_else(|| roles(&role)).unwrap_or_else(|| {
            eprintln!("unknown helper role {role:?}");
            2
        });
        std::process::exit(code);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    if has("--list") {
        if !has("--ignored") {
            for (name, _) in tests {
                println!("{name}: test");
            }
        }
        return;
    }
    let mut filters = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--format" | "--test-threads" | "--color" | "--skip" | "-Z" => drop(rest.next()),
            option if option.starts_with('-') => {}
            filter => filters.push(filter),
        }
    }
    let exact = has("--exact");
    let selected: Vec<&Test> = tests
        .iter()
        .filter(|(name, _)| {
            filters.is_empty()
                || filters.iter().any(|f| if exact { name == f } else { name.contains(f) })
        })
        .filter(|_| !has("--ignored"))
        .collect();
    println!("running {} tests", selected.len());
    let mut failed = Vec::new();
    for (name, test) in selected {
        match std::panic::catch_unwind(test) {
            Ok(()) => println!("test {name} ... ok"),
            Err(_) => {
                println!("test {name} ... FAILED");
                failed.push(*name);
            }
        }
    }
    if failed.is_empty() {
        println!("test result: ok");
    } else {
        println!("test result: FAILED: {}", failed.join(", "));
        std::process::exit(101);
    }
}

fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
}

/// The kernel roles. A kernel never runs longer than ten minutes, so one that a failed test
/// left behind ends by itself.
fn kernel_role(role: &str) -> Option<i32> {
    let stdout = std::io::stdout();
    match role {
        // `COUNT` numbered lines, then exit with `EXIT`.
        "print" => {
            let mut out = stdout.lock();
            for n in 0..env_number(COUNT, 10) {
                if writeln!(out, "line {n}").is_err() {
                    return Some(1);
                }
            }
            let _ = out.flush();
            Some(i32::try_from(env_number(EXIT, 0)).unwrap_or(1))
        }
        // Numbered lines as fast as the terminal takes them (spec §19.2 Spike H "busy
        // kernels").
        "flood" => {
            let tag = std::env::var(TAG).unwrap_or_default();
            let mut out = std::io::BufWriter::with_capacity(16 * 1024, stdout.lock());
            let started = Instant::now();
            let mut n: u64 = 0;
            while started.elapsed() < Duration::from_secs(600) {
                if writeln!(out, "{tag} {n:010} ................").is_err() {
                    return Some(1);
                }
                n += 1;
                if n.is_multiple_of(64) && out.flush().is_err() {
                    return Some(1);
                }
            }
            Some(0)
        }
        // Prints one line and reads no input, so the terminal's input fills up.
        "deaf" => {
            let mut out = stdout.lock();
            if writeln!(out, "deaf").and_then(|()| out.flush()).is_err() {
                return Some(1);
            }
            std::thread::sleep(Duration::from_secs(600));
            Some(0)
        }
        // Writes the clipboard (OSC 52, selection `c`) for every line it reads: `w <text>`
        // writes `<text>` and reports `wrote <text>`; `loop <n>` writes `n0` … `n<n-1>` at once
        // and reports `looped <n>`. Ends at any other line or the end of input.
        "clipboard" => {
            let mut out = stdout.lock();
            let started = Instant::now();
            for line in std::io::stdin().lines() {
                let Ok(line) = line else { break };
                let line = line.trim_end_matches('\r');
                let (texts, report): (Vec<String>, String) = if let Some(text) =
                    line.strip_prefix("w ")
                {
                    (vec![text.to_owned()], format!("wrote {text}"))
                } else if let Some(n) = line.strip_prefix("loop ").and_then(|n| n.parse().ok()) {
                    ((0..n).map(|i: u32| format!("n{i}")).collect(), format!("looped {n}"))
                } else {
                    break;
                };
                if started.elapsed() > Duration::from_secs(600) {
                    break;
                }
                for text in texts {
                    if write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes())).is_err() {
                        return Some(1);
                    }
                }
                if writeln!(out, "{report}").and_then(|()| out.flush()).is_err() {
                    return Some(1);
                }
            }
            Some(0)
        }
        // Echoes every line it reads as "got: <line>"; ends at "quit" or the end of input.
        "echo" => {
            let mut out = stdout.lock();
            let started = Instant::now();
            for line in std::io::stdin().lines() {
                let Ok(line) = line else { break };
                let line = line.trim_end_matches('\r');
                if line == "quit" || started.elapsed() > Duration::from_secs(600) {
                    break;
                }
                if writeln!(out, "got: {line}").and_then(|()| out.flush()).is_err() {
                    break;
                }
            }
            Some(0)
        }
        _ => None,
    }
}

/// Standard base64 (RFC 4648 §4) of `bytes`, padded: the data of an OSC 52 write.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let byte = |at: usize| u32::from(chunk.get(at).copied().unwrap_or(0));
        let word = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        for at in 0..4 {
            if at <= chunk.len() {
                out.push(char::from(ALPHABET[(word >> (18 - 6 * at) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A detached start of `test` was refused because a job of this test process forbids
/// breakaway (Windows, inside cargo's job): prints a visible SKIP, or fails the test where
/// [`REQUIRE_DETACHMENT`] is set.
pub fn detachment_refused(test: &str) {
    let reason = "a job of this test process forbids breakaway, so no host was started detached";
    assert!(
        std::env::var_os(REQUIRE_DETACHMENT).is_none(),
        "{test}: {reason}, and {REQUIRE_DETACHMENT} is set"
    );
    println!("SKIP: {test}: {reason} (run it with `remote run --direct-nextest`)");
}

/// The registrations in `dir`, read from the files without connecting to any host
/// (`consoled::hosts::discover` connects to each).
pub fn registrations(dir: &Path) -> Vec<Registration> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            kernel_session_of(&path)?;
            Registration::read(&path).ok()
        })
        .collect()
}

/// `consoled::hosts::discover` on a runtime of its own.
pub fn discover(dir: &Path) -> Vec<Registration> {
    runtime().block_on(consoled::hosts::discover(dir)).expect("the registry can be read").found
}

/// A channel name no other test uses.
pub fn unique_channel(tag: &str) -> Channel {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Channel::new(format!("h-{tag}-{}-{n}", std::process::id() % 100_000)).expect("a valid channel")
}

/// The daemon identity of a test.
pub fn identity(channel: &Channel) -> DaemonIdentity {
    DaemonIdentity::new("host-tests", channel.clone())
}

/// The `console-host` binary under test.
pub fn host_program() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_console-host"))
}

/// This test binary, as a kernel program.
pub fn this_binary() -> PathBuf {
    std::env::current_exe().expect("the test binary's path")
}

/// A Raw-level launch of this test binary in `role`, with more variables.
pub fn kernel_launch(role: &str, env: &[(&str, String)]) -> LaunchSpec {
    let mut overrides = vec![(ROLE.to_owned(), role.to_owned())];
    overrides.extend(env.iter().map(|(name, value)| ((*name).to_owned(), value.clone())));
    LaunchSpec {
        env: ExecEnv::Host,
        program: this_binary().to_string_lossy().into_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: overrides,
        level: KernelLevel::Raw,
    }
}

/// A Raw-level launch of an existing program.
pub fn program_launch(program: &Path, args: &[&str]) -> LaunchSpec {
    LaunchSpec {
        env: ExecEnv::Host,
        program: program.to_string_lossy().into_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Raw,
    }
}

/// The shell used as an idle Raw kernel: `cmd.exe` on Windows, `/bin/bash` elsewhere.
pub fn idle_shell() -> (PathBuf, Vec<&'static str>) {
    match std::env::var_os("SystemRoot") {
        Some(root) => (PathBuf::from(root).join("System32").join("cmd.exe"), vec!["/d"]),
        None => (PathBuf::from("/bin/bash"), vec!["--noprofile", "--norc"]),
    }
}

/// The terminal size of the tests.
pub fn size() -> TerminalSize {
    TerminalSize::new(80, 24).expect("a valid size")
}

/// A current-thread runtime for one test.
pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime")
}

/// A private temporary directory (`0700` on POSIX, as the platform checks require).
pub fn private_dir() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("console-host-test").tempdir().expect("a temporary directory")
}

/// A child process of the test, killed and reaped on drop unless it has exited.
#[derive(Debug)]
pub struct ChildGuard(pub Child);

impl ChildGuard {
    /// Waits up to `timeout` for the child to exit; its exit code, or `None` on timeout.
    pub fn wait(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.0.try_wait() {
                return Some(status.code().unwrap_or(-1));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

/// Starts `console-host` as a child of the test (not detached), logging to `log`.
pub fn start_host_child(
    registry: &Path,
    channel: &Channel,
    kernel_session: KernelSessionId,
    log: &Path,
) -> ChildGuard {
    start_host_child_with(registry, channel, kernel_session, log, &[])
}

/// [`start_host_child`] with more arguments.
pub fn start_host_child_with(
    registry: &Path,
    channel: &Channel,
    kernel_session: KernelSessionId,
    log: &Path,
    more: &[OsString],
) -> ChildGuard {
    let mut args: Vec<OsString> = vec![
        "--channel".into(),
        channel.as_str().into(),
        "--kernel-session".into(),
        kernel_session.to_string().into(),
        "--registry-dir".into(),
        registry.as_os_str().to_owned(),
        "--log-level".into(),
        "debug".into(),
    ];
    args.extend(more.iter().cloned());
    let mut command = Command::new(host_program());
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(log).expect("the host's log file"));
    console_integration_tests::os::quiet(&mut command);
    ChildGuard(command.spawn().expect("console-host starts"))
}

/// What the test daemon stored about one run of a Full-level kernel.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunRecord {
    /// `run_started` arrived.
    pub started: bool,
    /// `run_finished`: status, directory, interactive.
    pub finished: Option<(RunStatus, Option<EnvPath>, bool)>,
}

/// A test daemon: one connection to one host, and a store of what it received (spec §10.2).
/// Everything it stores it acknowledges at once and returns the credit of.
#[derive(Debug)]
pub struct Daemon {
    /// The connection.
    pub conn: HostConnection,
    /// The run of the Raw kernel.
    pub run: Option<RunId>,
    /// Lines of the Raw kernel's run, by index.
    pub lines: Vec<String>,
    /// The level of `kernel_hello`, once it arrived.
    pub hello: Option<KernelLevel>,
    /// The fallback run of a Full- or Prompt-level launch.
    pub fallback: Option<RunId>,
    /// Lines of every other stream (start-up output, runs of a Full-level kernel, background
    /// bursts), by index.
    pub streams: HashMap<OutputStream, Vec<String>>,
    /// Runs of a Full-level kernel.
    pub runs: HashMap<RunId, RunRecord>,
    /// Every event stored, in order.
    pub events: Vec<HostEvent>,
    /// The sequence number of each event of [`Daemon::events`].
    pub event_seqs: Vec<u64>,
    /// Every CROP message (host 1.3) with its sequence number, in order.
    pub crops: Vec<(u64, CropReceipt)>,
    /// Bytes of `output` messages received on this connection.
    pub output_bytes: u64,
    /// The last reliable sequence number stored.
    pub stored: u64,
    /// The last sequence number acknowledged.
    pub acked: u64,
    /// The run started.
    pub started: bool,
    /// The kernel exited.
    pub exit: Option<KernelExit>,
    /// The kernel was lost (host 1.3 `kernel_lost`).
    pub lost: Option<console_domain::kernel::LostReason>,
    /// The kernel could not start.
    pub failed: Option<FailureReason>,
    /// Screen updates received.
    pub screens: Vec<ScreenUpdate>,
    /// Clipboard writes received (host 1.2), in order.
    pub clipboard: Vec<ClipboardWrite>,
    /// Do not acknowledge (a daemon whose store does not keep up).
    pub hold_acks: bool,
    /// Do not return credit (a daemon that does not flush).
    pub hold_credit: bool,
    /// Keep no lines (a daemon that only ends the session).
    pub ignore_output: bool,
}

impl Daemon {
    /// Connects to the host of `kernel_session` (waiting until it listens), and resumes from a
    /// store that holds everything through `stored` and `lines`.
    pub async fn connect(
        kernel_session: KernelSessionId,
        identity: &DaemonIdentity,
        stored: u64,
        lines: Vec<String>,
    ) -> anyhow::Result<Daemon> {
        let mut conn =
            consoled::hosts::connect_when_listening(kernel_session, identity, STEP).await?;
        conn.resume(stored).await?;
        Ok(Daemon {
            run: conn.status().run,
            conn,
            lines,
            hello: None,
            fallback: None,
            streams: HashMap::new(),
            runs: HashMap::new(),
            events: Vec::new(),
            event_seqs: Vec::new(),
            crops: Vec::new(),
            output_bytes: 0,
            stored,
            acked: stored,
            started: false,
            exit: None,
            lost: None,
            failed: None,
            screens: Vec::new(),
            clipboard: Vec::new(),
            hold_acks: false,
            hold_credit: false,
            ignore_output: false,
        })
    }

    /// The host's status at connection time.
    pub fn status(&self) -> HostStatus {
        *self.conn.status()
    }

    /// Launches `launch` as a Raw kernel.
    pub async fn launch(&mut self, launch: LaunchSpec) -> anyhow::Result<RunId> {
        let run = RunId::new();
        self.conn.send(&HostCommand::Launch { launch, size: size(), raw_run: Some(run) }).await?;
        self.run = Some(run);
        Ok(run)
    }

    /// Launches `launch` as a Full- or Prompt-level kernel, with a fallback run (host 1.1,
    /// host.md "Fallback to Raw level"), kept in [`Daemon::fallback`].
    pub async fn launch_level(&mut self, launch: LaunchSpec) -> anyhow::Result<()> {
        let fallback = RunId::new();
        let launch = HostCommand::Launch { launch, size: size(), raw_run: Some(fallback) };
        self.conn.send(&launch).await?;
        self.fallback = Some(fallback);
        Ok(())
    }

    /// Submits `text` as a new run (spec §3.6); returns its id.
    pub async fn submit(&mut self, run: RunId, text: &str) -> anyhow::Result<()> {
        self.conn.send(&HostCommand::SubmitRun { run, text: text.to_owned() }).await?;
        Ok(())
    }

    /// The lines of `stream` so far.
    pub fn stream(&self, stream: OutputStream) -> Vec<String> {
        self.streams.get(&stream).cloned().unwrap_or_default()
    }

    /// The lines of every background burst so far, in burst order.
    pub fn background(&self) -> Vec<String> {
        let mut bursts: Vec<(u64, &Vec<String>)> = self
            .streams
            .iter()
            .filter_map(|(stream, lines)| match stream {
                OutputStream::Background(n) => Some((*n, lines)),
                _ => None,
            })
            .collect();
        bursts.sort_by_key(|(n, _)| *n);
        bursts.into_iter().flat_map(|(_, lines)| lines.clone()).collect()
    }

    /// Handles the next message; `false` when the host closed the connection.
    pub async fn step(&mut self) -> anyhow::Result<bool> {
        let Some(received) = self.conn.next().await? else { return Ok(false) };
        match received {
            FromHost::Status(_) => bail!("a second status"),
            FromHost::Screen(update) => self.screens.push(update),
            FromHost::InputCredit(_) => {}
            FromHost::Completions(_) => bail!("completions this daemon did not ask for"),
            FromHost::PathAnswer(_) | FromHost::LinkAnswer(_) => {
                bail!("path answers this daemon did not ask for")
            }
            FromHost::Clipboard(write) => self.clipboard.push(write),
            FromHost::Crop { seq, receipt, credit } => {
                self.crops.push((seq, receipt));
                self.stored = seq;
                if !self.hold_acks {
                    self.conn.ack(seq).await?;
                    self.acked = seq;
                }
                if !self.hold_credit {
                    self.conn.consumed(credit).await?;
                }
            }
            FromHost::Event { seq, event, credit } => {
                self.store(event)?;
                self.event_seqs.push(seq);
                self.stored = seq;
                if credit > 0 {
                    self.output_bytes += credit;
                }
                if !self.hold_acks {
                    self.conn.ack(seq).await?;
                    self.acked = seq;
                }
                if !self.hold_credit {
                    self.conn.consumed(credit).await?;
                }
            }
        }
        Ok(true)
    }

    fn store(&mut self, event: HostEvent) -> anyhow::Result<()> {
        self.events.push(event.clone());
        match event {
            HostEvent::Output { .. } if self.ignore_output => {}
            HostEvent::Output { stream, first_line, lines, .. }
                if self.run.is_none_or(|run| stream != OutputStream::Run(run)) =>
            {
                let stored = self.streams.entry(stream).or_default();
                for (offset, line) in lines.into_iter().enumerate() {
                    let index = first_line as usize + offset;
                    let text = line.text.text().to_owned();
                    match index.cmp(&stored.len()) {
                        std::cmp::Ordering::Less => anyhow::ensure!(
                            stored[index] == text,
                            "line {index} of {stream:?} changed when it was sent again"
                        ),
                        std::cmp::Ordering::Equal => stored.push(text),
                        std::cmp::Ordering::Greater => {
                            bail!("line {index} of {stream:?} after a gap")
                        }
                    }
                }
            }
            HostEvent::Output { first_line, lines, .. } => {
                for (offset, line) in lines.into_iter().enumerate() {
                    let index = first_line as usize + offset;
                    let text = line.text.text().to_owned();
                    match index.cmp(&self.lines.len()) {
                        std::cmp::Ordering::Less => anyhow::ensure!(
                            self.lines[index] == text,
                            "line {index} changed when it was sent again"
                        ),
                        std::cmp::Ordering::Equal => self.lines.push(text),
                        std::cmp::Ordering::Greater => bail!("line {index} after a gap"),
                    }
                }
            }
            HostEvent::RunStarted { run, .. } => {
                if Some(run) == self.run {
                    self.started = true;
                } else {
                    let record = self.runs.entry(run).or_default();
                    anyhow::ensure!(!record.started, "run {run} started twice");
                    record.started = true;
                }
            }
            HostEvent::RunFinished { run, status, cwd, interactive, .. } => {
                let record = self.runs.entry(run).or_default();
                anyhow::ensure!(record.finished.is_none(), "run {run} finished twice");
                record.finished = Some((status, cwd, interactive));
            }
            HostEvent::KernelHello { level, .. } => {
                anyhow::ensure!(self.hello.is_none(), "a second kernel_hello");
                self.hello = Some(level);
            }
            HostEvent::KernelExited { exit, .. } => self.exit = Some(exit),
            HostEvent::KernelLost { reason, .. } => self.lost = Some(reason),
            HostEvent::SpawnFailed(reason) => self.failed = Some(reason),
        }
        Ok(())
    }

    /// Handles messages until `done` holds; fails after `timeout` or when the host closes the
    /// connection first.
    pub async fn until(
        &mut self,
        timeout: Duration,
        done: impl Fn(&Daemon) -> bool,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        while !done(self) {
            match tokio::time::timeout_at(deadline, self.step()).await {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => bail!("the host closed the connection"),
                Ok(Err(error)) => return Err(error),
                Err(_) => bail!("timed out after {timeout:?}"),
            }
        }
        Ok(())
    }

    /// Handles messages until the host closes the connection (it does once its session ended
    /// and everything was acknowledged).
    pub async fn until_closed(&mut self, timeout: Duration) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, self.step()).await {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => return Ok(()),
                Ok(Err(error)) => return Err(error),
                Err(_) => bail!("the host did not close the connection in {timeout:?}"),
            }
        }
    }
}

/// Ends a host through its endpoint: connects, resumes from `stored`, ends the kernel (or the
/// unlaunched session), and acknowledges until the host closes the connection and exits.
pub async fn end_host(
    kernel_session: KernelSessionId,
    identity: &DaemonIdentity,
    stored: u64,
) -> anyhow::Result<()> {
    let mut daemon = Daemon::connect(kernel_session, identity, stored, Vec::new())
        .await
        .with_context(|| format!("connecting to the host of {kernel_session} to end it"))?;
    // Lines resent here are not kept: the store's lines are not at hand.
    daemon.ignore_output = true;
    let command = if daemon.status().launched { HostCommand::Kill } else { HostCommand::Terminate };
    daemon.conn.send(&command).await?;
    daemon.until_closed(STEP).await
}

/// Waits until the host of `kernel_session` no longer listens.
pub async fn wait_until_gone(
    kernel_session: KernelSessionId,
    identity: &DaemonIdentity,
    timeout: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match consoled::hosts::connect(kernel_session, identity).await {
            Err(ConnectionError::Ipc(console_platform::ipc::IpcError::NotRunning)) => {
                return Ok(());
            }
            _ if Instant::now() > deadline => bail!("the host still listens after {timeout:?}"),
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// Hosts a test started detached and has to end on every path: on drop, those not ended yet
/// are ended through their endpoints ([`end_host`]), on a thread of their own.
#[derive(Debug)]
pub struct DetachedHosts {
    /// The daemon identity used to end them.
    pub identity: DaemonIdentity,
    /// Each host's kernel session and the store's sequence number to resume from.
    pub hosts: BTreeMap<KernelSessionId, u64>,
}

impl DetachedHosts {
    /// No hosts yet.
    pub fn new(identity: DaemonIdentity) -> Self {
        Self { identity, hosts: BTreeMap::new() }
    }

    /// Ends every host still listed; returns the errors.
    pub fn end_all(&mut self) -> Vec<String> {
        let hosts = std::mem::take(&mut self.hosts);
        if hosts.is_empty() {
            return Vec::new();
        }
        let identity = self.identity.clone();
        // A runtime of its own on a thread of its own: this may run inside another runtime.
        std::thread::spawn(move || {
            runtime().block_on(async move {
                let mut errors = Vec::new();
                for (kernel_session, stored) in hosts {
                    if let Err(error) = end_host(kernel_session, &identity, stored).await {
                        errors.push(format!("{kernel_session}: {error:#}"));
                    }
                }
                errors
            })
        })
        .join()
        .unwrap_or_else(|_| vec!["ending the hosts panicked".into()])
    }
}

impl Drop for DetachedHosts {
    fn drop(&mut self) {
        for error in self.end_all() {
            eprintln!("cleanup: {error}");
        }
    }
}

/// Reads a line of the form `<key> <value>` that a helper wrote to its standard output.
pub fn read_marked(reader: &mut impl std::io::BufRead, key: &str) -> anyhow::Result<String> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            bail!("the helper ended before it reported {key}");
        }
        if let Some(value) = line.trim_end().strip_prefix(&format!("@@ {key} ")) {
            return Ok(value.to_owned());
        }
    }
}

/// Prints a measurement line that the spike's evidence quotes.
pub fn measure(name: &str, value: impl std::fmt::Display) {
    println!("MEASURE {name} {value}");
}

/// Percentile `p` (0..=100) of `samples`, which are sorted here.
pub fn percentile(samples: &mut [f64], p: f64) -> f64 {
    if samples.is_empty() {
        return f64::NAN;
    }
    samples.sort_by(f64::total_cmp);
    let rank = ((p / 100.0) * (samples.len() - 1) as f64).round() as usize;
    samples[rank.min(samples.len() - 1)]
}
