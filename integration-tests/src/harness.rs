//! Real `consoled` processes for a test, each on a channel and in a data directory of its own
//! (spec §6.7, §14.1 "Multiplexer", §14.3 Spike C).
//!
//! # Who stops what
//!
//! * A daemon the harness starts **directly** is a child of the test. The harness keeps its
//!   `Child` handle and kills and reaps the process through it on every exit path (`Drop`).
//! * A daemon a client **autostarts** is detached (spec §6.7): cargo and nextest run tests in
//!   job objects, so on Windows it is started through the broker, is not a child of anything
//!   here, and survives the test process. The harness stops it by request, `DaemonStop
//!   { force }` over its own unique channel, on every exit path, and then requires the
//!   channel's instance lock to be free. It is never killed by process ID or by name.
//!   Second net: it runs with a short `--idle-exit-secs`. Third net, for the daemon that
//!   holds a live resource and therefore never becomes idle: a marker file per channel that
//!   the next run (and `it-client sweep`) uses to ask a leftover daemon to stop.
//! * A scenario that must **crash** a detached daemon first pins the process
//!   (`console_platform::process::ProcessHandle`) and proves through the pinned handle which
//!   process it is ([`DaemonHarness::adopt_daemon`], see [`os::prove_identity`]); then it ends
//!   it through that handle. Without the proof nothing is killed and the call fails.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_client::{Autostart, Client, ClientError, ClientOptions, DAEMON_STDIO_LOG};
use console_platform::dirs::Dirs;
use console_platform::instance::InstanceLock;
use console_platform::process::{EXIT_CODE_UNKNOWN, ProcessHandle};
use console_protocol::{Channel, pb};

use crate::os::{self, ProcStats, Stamp};
use crate::script::{ClientProcess, ClientScript};

/// Upper bound for any single step of a scenario. Generous: the machine may be busy building.
pub const STEP: Duration = Duration::from_secs(20);

/// `--idle-exit-secs` of a daemon that must not leave by itself during a scenario.
pub const NEVER_IDLE_SECS: u64 = 600;

/// `--idle-exit-secs` of an autostarted daemon unless the scenario chooses another: how long
/// a daemon without clients and resources lingers when the test could not stop it.
pub const SAFETY_IDLE_EXIT_SECS: u64 = 20;

/// The name of the helper client executable (`src/bin/it_client.rs`).
pub const HELPER_PROGRAM_NAME: &str = "it-client";

/// The directory Cargo puts the profile's executables in: the directory of the current
/// executable, or its parent when that is `deps` (test executables live there).
fn profile_dir() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("current_exe")?;
    let dir = exe.parent().context("the current executable has no parent directory")?;
    let dir = match dir.file_name() {
        Some(name) if name == "deps" => dir.parent().unwrap_or(dir),
        _ => dir,
    };
    Ok(dir.to_path_buf())
}

fn program(name: &str, how_to_build: &str) -> anyhow::Result<PathBuf> {
    let path = profile_dir()?.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    ensure!(
        path.is_file(),
        "{} is missing: {} does not exist.\n{how_to_build}",
        name,
        path.display()
    );
    Ok(path)
}

/// The `consoled` binary under test: next to the test executable's profile directory.
///
/// Binaries of other packages are not available through `CARGO_BIN_EXE_*`, and a library
/// dependency on `consoled` does not build its binary. A missing binary is an error that says
/// how to build it, never a skip.
pub fn consoled_program() -> anyhow::Result<PathBuf> {
    program(
        console_client::DAEMON_PROGRAM_NAME,
        "Build the daemon together with this suite:\n  \
         pwsh scripts/cargo-slot.ps1 nextest run -p console-integration-tests -p consoled\n\
         or build it alone first:\n  pwsh scripts/cargo-slot.ps1 build -p consoled",
    )
}

/// The helper client executable of this package.
pub fn helper_program() -> anyhow::Result<PathBuf> {
    program(
        HELPER_PROGRAM_NAME,
        "It is a binary of this package and is built with its tests:\n  \
         pwsh scripts/cargo-slot.ps1 nextest run -p console-integration-tests -p consoled",
    )
}

/// A channel no other test or process uses. `tag` must be short (at most 8 characters of
/// `a-z0-9`): a channel name is at most 32 characters.
pub fn unique_channel(tag: &str) -> anyhow::Result<Channel> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!("t-{tag}-{}-{n}", std::process::id());
    Channel::new(name.clone()).with_context(|| format!("channel name {name:?}"))
}

/// Polls `condition` until it holds or `timeout` passes.
pub fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Like [`wait_until`] with [`STEP`], as an error that names what did not happen.
pub fn eventually(what: &str, condition: impl FnMut() -> bool) -> anyhow::Result<()> {
    ensure!(wait_until(STEP, condition), "timed out after {STEP:?} waiting until {what}");
    Ok(())
}

// --- leftovers ---------------------------------------------------------------------------------

/// Where the markers of channels that may have a detached daemon live.
fn pending_dir() -> PathBuf {
    std::env::temp_dir().join("console-it-pending")
}

/// Says "a detached daemon may be running on this channel". The harness that owns the channel
/// holds an exclusive lock on the file for as long as its process lives, so a marker whose
/// lock can be taken belongs to a test process that is gone.
#[derive(Debug)]
struct Marker {
    path: PathBuf,
    file: File,
}

impl Marker {
    fn create(channel: &Channel, data_dir: &Path) -> anyhow::Result<Marker> {
        let dir = pending_dir();
        std::fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
        let path = dir.join(channel.as_str());
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .with_context(|| path.display().to_string())?;
        file.write_all(data_dir.to_string_lossy().as_bytes())?;
        file.lock().context("lock the channel marker")?;
        Ok(Marker { path, file })
    }

    fn remove(self) {
        drop(self.file);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// What [`sweep_leftovers`] found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sweep {
    /// Markers of test processes that are gone.
    pub stale: u32,
    /// Daemons that were still serving such a channel and stopped on request.
    pub stopped: u32,
    /// Daemons that were asked to stop and still serve their channel.
    pub still_running: u32,
}

/// Asks every daemon that a dead test process left behind to stop.
///
/// A detached daemon survives its test. Normally the harness stops it; when the test process
/// itself was killed, nothing did. Such a daemon is reached the only way this crate ever
/// reaches a daemon it did not spawn: over its own channel, with `DaemonStop { force }`.
pub fn sweep_leftovers() -> Sweep {
    let mut sweep = Sweep::default();
    let Ok(entries) = std::fs::read_dir(pending_dir()) else { return sweep };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(mut file) = OpenOptions::new().read(true).write(true).open(&path) else { continue };
        // Held by a live test process: not a leftover.
        if file.try_lock().is_err() {
            continue;
        }
        let name = path.file_name().and_then(|name| name.to_str());
        let Some(channel) = name.and_then(|name| name.parse::<Channel>().ok()) else {
            continue;
        };
        sweep.stale += 1;
        let mut data_dir = String::new();
        let _ = file.read_to_string(&mut data_dir);
        let options = ClientOptions::new(channel.clone(), pb::ClientKind::Cli);
        let gone = match Client::connect(&options) {
            Err(ClientError::NotRunning) => true,
            Ok(client) => {
                let pid = client.daemon().pid;
                let asked = client.daemon_stop(true);
                drop(client);
                let gone = wait_until(STEP, || {
                    matches!(Client::connect(&options), Err(ClientError::NotRunning))
                });
                eprintln!(
                    "sweep: leftover daemon pid {pid} on channel {channel} (data dir \
                     {data_dir}): stop request {asked:?}, gone: {gone}"
                );
                if gone {
                    sweep.stopped += 1;
                }
                gone
            }
            Err(error) => {
                eprintln!("sweep: channel {channel} is not reachable: {error}");
                false
            }
        };
        drop(file);
        if gone {
            let _ = std::fs::remove_file(&path);
        } else {
            sweep.still_running += 1;
        }
    }
    sweep
}

// --- the harness -------------------------------------------------------------------------------

/// One channel with its data directory and the daemon that serves it, if any.
///
/// Dropping the harness stops every daemon on the channel; see the module documentation.
#[derive(Debug)]
pub struct DaemonHarness {
    channel: Channel,
    dir: tempfile::TempDir,
    daemon_program: PathBuf,
    idle_exit_secs: u64,
    /// Whether clients from [`DaemonHarness::client`] may start the daemon.
    autostart: bool,
    /// The daemon the harness started directly.
    child: Option<Child>,
    /// A detached daemon, pinned, whose identity was proven through the pin.
    adopted: Option<ProcessHandle>,
    /// Recorded before any daemon could have been autostarted on this channel, and again
    /// whenever the harness saw a daemon die.
    not_before: Stamp,
    /// Present once a detached daemon may exist on the channel.
    marker: Option<Marker>,
}

impl DaemonHarness {
    fn new(tag: &str, idle_exit_secs: u64) -> anyhow::Result<DaemonHarness> {
        Ok(DaemonHarness {
            channel: unique_channel(tag)?,
            dir: tempfile::tempdir().context("temporary data directory")?,
            daemon_program: consoled_program()?,
            idle_exit_secs,
            autostart: false,
            child: None,
            adopted: None,
            not_before: Stamp::now(),
            marker: None,
        })
    }

    /// Starts a daemon directly, as a child of the test, and waits until it serves. It never
    /// exits idle within a scenario's lifetime.
    pub fn start() -> anyhow::Result<DaemonHarness> {
        Ok(Self::start_idle("h", NEVER_IDLE_SECS)?.0)
    }

    /// Like [`DaemonHarness::start`], with a tag that shows up in the channel name.
    pub fn start_tagged(tag: &str) -> anyhow::Result<DaemonHarness> {
        Ok(Self::start_idle(tag, NEVER_IDLE_SECS)?.0)
    }

    /// Starts a daemon directly with the given idle exit time, and also returns the
    /// connection that found it serving: while the caller holds it the daemon has a client,
    /// so a short idle time cannot end the daemon before the scenario begins.
    pub fn start_idle(tag: &str, idle_exit_secs: u64) -> anyhow::Result<(DaemonHarness, Client)> {
        let mut harness = Self::new(tag, idle_exit_secs)?;
        harness.child = Some(harness.daemon_command().spawn().context("start consoled")?);
        let client = harness.wait_ready()?;
        Ok((harness, client))
    }

    /// A channel and a data directory with no daemon and no autostart, for scenarios that
    /// start their daemons themselves with [`DaemonHarness::daemon_command`].
    pub fn without_daemon(tag: &str) -> anyhow::Result<DaemonHarness> {
        Self::new(tag, NEVER_IDLE_SECS)
    }

    /// Starts nothing: the first client from [`DaemonHarness::client`] or
    /// [`DaemonHarness::client_process`] autostarts the daemon, detached (spec §6.7).
    pub fn autostart_only() -> anyhow::Result<DaemonHarness> {
        Self::autostart_idle("a", SAFETY_IDLE_EXIT_SECS)
    }

    /// Like [`DaemonHarness::autostart_only`], with a tag and the idle exit time the
    /// autostarted daemons get.
    pub fn autostart_idle(tag: &str, idle_exit_secs: u64) -> anyhow::Result<DaemonHarness> {
        let mut harness = Self::new(tag, idle_exit_secs)?;
        harness.enable_autostart(idle_exit_secs)?;
        Ok(harness)
    }

    /// From now on, clients from this harness start the daemon when none serves the channel,
    /// with `--idle-exit-secs idle_exit_secs`.
    pub fn enable_autostart(&mut self, idle_exit_secs: u64) -> anyhow::Result<()> {
        if self.marker.is_none() {
            self.marker = Some(Marker::create(&self.channel, self.dir.path())?);
        }
        self.idle_exit_secs = idle_exit_secs;
        self.autostart = true;
        Ok(())
    }

    /// The channel the daemon serves.
    #[must_use]
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// The daemon's `--data-dir`.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        self.dir.path()
    }

    /// The daemon binary this harness runs.
    #[must_use]
    pub fn daemon_program(&self) -> &Path {
        &self.daemon_program
    }

    /// The `--idle-exit-secs` the harness's daemons get.
    #[must_use]
    pub fn idle_exit_secs(&self) -> u64 {
        self.idle_exit_secs
    }

    /// Whether clients of this harness start the daemon when it is absent.
    #[must_use]
    pub fn autostarts(&self) -> bool {
        self.autostart
    }

    /// The command that starts a daemon on this channel as a child of the test: no standard
    /// I/O, never a window, debug logging. For scenarios that start several.
    #[must_use]
    pub fn daemon_command(&self) -> Command {
        let mut command = Command::new(&self.daemon_program);
        command
            .arg("--channel")
            .arg(self.channel.as_str())
            .arg("--data-dir")
            .arg(self.dir.path())
            .arg("--idle-exit-secs")
            .arg(self.idle_exit_secs.to_string())
            .args(["--log-level", "debug"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        os::quiet(&mut command);
        command
    }

    /// Options for a client that never starts a daemon.
    #[must_use]
    pub fn options_no_autostart(&self, kind: pb::ClientKind) -> ClientOptions {
        ClientOptions::new(self.channel.clone(), kind)
    }

    /// Options for a client of this harness: with autostart exactly when the harness has it.
    #[must_use]
    pub fn options(&self, kind: pb::ClientKind) -> ClientOptions {
        let mut options = self.options_no_autostart(kind);
        if self.autostart {
            options.autostart = Autostart::IfAbsent {
                daemon_program: self.daemon_program.clone(),
                data_dir: Some(self.dir.path().to_path_buf()),
                daemon_args: vec![
                    "--idle-exit-secs".into(),
                    self.idle_exit_secs.to_string().into(),
                    "--log-level".into(),
                    "debug".into(),
                ],
            };
            // Starting through the Windows broker can take seconds on a busy machine.
            options.connect_timeout = Duration::from_secs(60);
        }
        options
    }

    /// A client connection in the test process. In an autostart harness the test executable
    /// must have called `broker_helper_main` first ([`crate::runner::main`] does).
    pub fn client(&self, kind: pb::ClientKind) -> anyhow::Result<Client> {
        Client::connect(&self.options(kind)).with_context(|| {
            format!("connect to the daemon on {}\n{}", self.channel, self.log_tail())
        })
    }

    /// A client connection that fails with `NotRunning` instead of starting a daemon.
    pub fn client_no_autostart(&self, kind: pb::ClientKind) -> Result<Client, ClientError> {
        Client::connect(&self.options_no_autostart(kind))
    }

    /// A client in a separate operating-system process that follows `script`.
    pub fn client_process(&self, script: &ClientScript) -> anyhow::Result<ClientProcess> {
        ClientProcess::spawn(self, script)
    }

    /// Waits until the directly started daemon serves, and returns the connection that
    /// proved it.
    fn wait_ready(&mut self) -> anyhow::Result<Client> {
        let options = self.options_no_autostart(pb::ClientKind::Cli);
        let deadline = Instant::now() + STEP;
        loop {
            match Client::connect(&options) {
                Ok(client) => return Ok(client),
                Err(ClientError::NotRunning) => {}
                Err(error) => {
                    bail!("the daemon is not reachable: {error}\n{}", self.log_tail())
                }
            }
            if let Some(child) = &mut self.child
                && let Some(status) = child.try_wait()?
            {
                bail!("the daemon exited at startup with {status}\n{}", self.log_tail());
            }
            ensure!(
                Instant::now() < deadline,
                "the daemon did not start serving within {STEP:?}\n{}",
                self.log_tail()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Starts a daemon directly again, on the same channel and directory, after the previous
    /// one has gone. Returns the connection that found it serving.
    pub fn restart(&mut self) -> anyhow::Result<Client> {
        ensure!(!self.daemon_running(), "the previous daemon process is still running");
        self.child = Some(self.daemon_command().spawn().context("start consoled")?);
        self.wait_ready()
    }

    /// The process ID of the daemon the harness holds a handle to: the one it started
    /// directly, or the detached one it adopted.
    #[must_use]
    pub fn daemon_pid(&self) -> Option<u32> {
        match (&self.child, &self.adopted) {
            (Some(child), _) => Some(child.id()),
            (None, Some(process)) => Some(process.pid()),
            (None, None) => None,
        }
    }

    /// The `Child` handle of the daemon the harness started directly, for putting that
    /// process into a job object the test owns.
    #[must_use]
    pub fn daemon_child(&self) -> Option<&Child> {
        self.child.as_ref()
    }

    /// Pins a detached daemon by the process ID a client reported (`Client::daemon().pid`;
    /// call this while that client is still connected, so the ID names the daemon), and
    /// proves through the pinned handle that the process runs this harness's `consoled`
    /// binary and was not created before the harness could have caused its start. Fails, and
    /// touches nothing, when that cannot be proven.
    ///
    /// From then on the harness watches the daemon through the handle
    /// ([`DaemonHarness::daemon_running`]), sees its exit code in [`DaemonHarness::stop`],
    /// and may end it with [`DaemonHarness::kill_daemon`].
    pub fn adopt_daemon(&mut self, pid: u32) -> anyhow::Result<()> {
        ensure!(self.child.is_none(), "the harness already holds its daemon as a child process");
        let process = ProcessHandle::open(pid)
            .with_context(|| format!("open daemon process {pid}"))?
            .with_context(|| format!("no process with ID {pid} is running"))?;
        os::prove_identity(&process, &self.daemon_program, self.not_before)
            .with_context(|| format!("the identity of daemon process {pid} is not proven"))?;
        self.adopted = Some(process);
        Ok(())
    }

    /// The pinned handle to the adopted detached daemon.
    #[must_use]
    pub fn adopted(&self) -> Option<&ProcessHandle> {
        self.adopted.as_ref()
    }

    /// Whether the daemon the harness holds a handle to is still running.
    pub fn daemon_running(&mut self) -> bool {
        if let Some(child) = &mut self.child {
            return matches!(child.try_wait(), Ok(None));
        }
        self.adopted.as_ref().is_some_and(ProcessHandle::is_alive)
    }

    /// Hard-kills the daemon: a crash, with no chance to clean up (`TerminateProcess` /
    /// `SIGKILL`). Always through a handle the harness holds: the `Child` of a daemon it
    /// started, or the pinned and proven handle from [`DaemonHarness::adopt_daemon`]. Without
    /// either it fails and kills nothing.
    pub fn kill_daemon(&mut self) -> anyhow::Result<()> {
        if let Some(mut child) = self.child.take() {
            child.kill().context("kill the daemon")?;
            child.wait().context("reap the daemon")?;
        } else if let Some(process) = self.adopted.take() {
            process.kill().context("end the adopted daemon")?;
            let exit = process.wait(Duration::from_secs(10)).context("wait for the daemon")?;
            ensure!(exit.is_some(), "daemon process {} did not end within 10 s", process.pid());
        } else {
            bail!(
                "the harness holds no handle to a daemon on {}: adopt_daemon must prove its \
                 identity before it may be killed",
                self.channel
            );
        }
        // A daemon that is autostarted from here on is younger than this moment.
        self.not_before = Stamp::now();
        Ok(())
    }

    /// Waits for the directly started daemon to exit by itself and returns its exit code.
    pub fn wait_exit(&mut self, timeout: Duration) -> anyhow::Result<i32> {
        let child = self.child.as_mut().context("the harness did not start this daemon")?;
        let mut status = None;
        wait_until(timeout, || {
            status = child.try_wait().ok().flatten();
            status.is_some()
        });
        let Some(status) = status else {
            bail!("the daemon did not exit within {timeout:?}\n{}", self.log_tail())
        };
        self.child = None;
        self.not_before = Stamp::now();
        status.code().ok_or_else(|| anyhow!("the daemon ended without an exit code: {status}"))
    }

    /// Whether no daemon holds the channel's instance lock (spec §6.7 "Single instance").
    ///
    /// The probe takes the lock for an instant. Do not call it while a daemon may be starting
    /// on the channel: that daemon would find the lock held and exit.
    #[must_use]
    pub fn lock_is_free(&self) -> bool {
        let dirs = Dirs::under_root(self.dir.path(), &self.channel);
        matches!(InstanceLock::acquire(&self.channel, &dirs), Ok(Some(_)))
    }

    /// Asks the daemon on the channel to stop, whatever it holds. `true` when it accepted or
    /// none is running.
    fn request_stop(&self) -> bool {
        match self.client_no_autostart(pb::ClientKind::Cli) {
            Ok(client) => match client.daemon_stop(true) {
                Ok(()) => true,
                Err(error) => {
                    eprintln!("stopping the daemon on {} failed: {error}", self.channel);
                    false
                }
            },
            Err(ClientError::NotRunning) => true,
            Err(error) => {
                eprintln!("the daemon on {} is not reachable: {error}", self.channel);
                false
            }
        }
    }

    /// Stops the daemon on the channel by request (`DaemonStop { force: true }`) and requires
    /// the instance lock to be free afterwards. This is how a detached daemon is stopped. An
    /// adopted daemon must also be seen, through its pinned handle, to exit with code 0.
    pub fn stop(&mut self) -> anyhow::Result<()> {
        self.request_stop();
        if let Some(process) = self.adopted.take() {
            let exit = process.wait(STEP).context("wait for the daemon")?;
            ensure!(
                matches!(exit, Some(0) | Some(EXIT_CODE_UNKNOWN)),
                "the daemon (pid {}) did not exit cleanly after the stop request: {exit:?}\n{}",
                process.pid(),
                self.log_tail()
            );
        }
        if let Some(child) = &mut self.child {
            let exited = wait_until(STEP, || matches!(child.try_wait(), Ok(Some(_))));
            if !exited {
                let _ = child.kill();
                let _ = child.wait();
            }
            self.child = None;
            ensure!(exited, "the daemon did not exit after the stop request\n{}", self.log_tail());
        }
        ensure!(
            wait_until(STEP, || self.lock_is_free()),
            "the daemon on {} did not stop and release its instance lock\n{}",
            self.channel,
            self.log_tail()
        );
        self.not_before = Stamp::now();
        Ok(())
    }

    /// Runs a scenario's body against this harness and attaches [`DaemonHarness::log_tail`]
    /// to its error, so every failure message carries the daemon's side of the story. The
    /// harness is dropped, and its daemons stopped, before this returns.
    pub fn run<T>(
        mut self,
        body: impl FnOnce(&mut DaemonHarness) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        body(&mut self).map_err(|error| anyhow!("{error:#}\n{}", self.log_tail()))
    }

    /// The resource use of the daemon the harness started directly, read through its `Child`
    /// handle. `None` when the harness has no such daemon.
    #[must_use]
    pub fn stats(&self) -> Option<ProcStats> {
        self.child.as_ref().map(os::child_stats)
    }

    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read(path).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The daemon's log so far (`consoled.log`); empty when there is none yet.
    #[must_use]
    pub fn log(&self) -> String {
        let logs = Dirs::under_root(self.dir.path(), &self.channel).logs;
        self.read(&logs.join(consoled::logging::LOG_FILE_NAME)).unwrap_or_default()
    }

    /// The last lines of the daemon's log and whatever it wrote to standard error, for
    /// failure messages.
    #[must_use]
    pub fn log_tail(&self) -> String {
        const LINES: usize = 40;
        let log = self.log();
        let lines: Vec<&str> = log.lines().collect();
        let tail = lines[lines.len().saturating_sub(LINES)..].join("\n");
        let mut text = format!(
            "--- last {} of {} lines of the daemon log ({}) ---\n{tail}",
            lines.len().min(LINES),
            lines.len(),
            self.channel
        );
        let logs = Dirs::under_root(self.dir.path(), &self.channel).logs;
        if let Some(stdio) = self.read(&logs.join(DAEMON_STDIO_LOG))
            && !stdio.trim().is_empty()
        {
            text.push_str("\n--- the daemon's standard output and error ---\n");
            text.push_str(stdio.trim_end());
        }
        text
    }
}

impl Drop for DaemonHarness {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // A detached daemon is not a child: ask it to stop over its own channel.
        if let Some(marker) = self.marker.take() {
            self.request_stop();
            let mut free = wait_until(STEP, || self.lock_is_free());
            if !free && let Some(process) = self.adopted.take() {
                // Its identity was proven through this pinned handle when it was adopted.
                eprintln!(
                    "the daemon on {} ignored the stop request; ending pid {} through the \
                     pinned and verified handle",
                    self.channel,
                    process.pid()
                );
                let _ = process.kill();
                free = wait_until(STEP, || self.lock_is_free());
            }
            if free {
                marker.remove();
            } else {
                // The marker stays, so the next run or `it-client sweep` asks again.
                eprintln!(
                    "A DAEMON MAY BE LEFT RUNNING on channel {} (data dir {}). Without clients \
                     and resources it exits by itself after {} s; `it-client sweep` asks it to \
                     stop.",
                    self.channel,
                    self.dir.path().display(),
                    self.idle_exit_secs
                );
            }
        }
        if std::thread::panicking() {
            eprintln!("{}", self.log_tail());
        }
    }
}
