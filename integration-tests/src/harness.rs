//! Real `consoled` processes for a test, each on a channel and in a private data directory of
//! its own (spec §6.8, §15.1 "Platform adapter contract tests").
//!
//! # Who stops what
//!
//! * A daemon the harness starts **directly** is a child of the test. The harness keeps its
//!   `Child` handle and kills and reaps the process through it on every exit path (`Drop`).
//! * A daemon a client **autostarts** is detached (spec §6.8): it is not a child of anything
//!   here and survives the test process. (On Windows a client inside a job that forbids
//!   breakaway, as cargo's is, is refused with `SpawnError::BreakawayRefused` and starts
//!   nothing; the scenarios say so with a visible `SKIP:`.) The harness stops it by request,
//!   `stop_daemon { force }` over its own unique channel, on every exit path, and then requires
//!   the channel's instance lock to be free. It is never killed by process ID or by name.
//!   Second net: it runs with a short `--idle-exit-secs`. Third net, for a daemon that keeps a
//!   client and therefore never becomes idle: a marker file per channel that the next run (and
//!   `it-client sweep`) uses to ask a leftover daemon to stop. A marker is
//!   locked by its owner before it becomes visible under its name, and a sweep contacts a
//!   channel only when the marker's name has the exact shape of a harness channel
//!   (`t-<tag>-<pid>-<n>`) and its lock is free.
//! * A detached daemon may be **watched**: [`DaemonHarness::adopt_daemon`] pins the process
//!   (`console_platform::process::ProcessHandle`) and proves through the pinned handle which
//!   process it is (see [`os::prove_identity`]), so the harness can see it exit and with which
//!   code. A pinned detached daemon is never ended through its handle: its process ID came
//!   from the daemon's log, and a process is ended only through a handle the test got when it
//!   created the process (COMMON.md). A scenario that must **crash** a daemon starts it as a
//!   child.
//!
//! # Data directories
//!
//! The daemon keeps its runtime directory under its `--data-dir` and refuses one whose parent
//! others may write to (ADR-019); a temporary directory with default permissions can be such a
//! parent on Linux. So the data directory of a harness is a private directory inside the
//! temporary one.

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
use console_platform::spawn::SpawnError;
use console_protocol::Channel;
use console_protocol::common::handshake::ClientKind;

use crate::os::{self, ProcStats, Stamp};
use crate::script::{ClientProcess, ClientScript};

/// Upper bound for any single step of a scenario. Generous: the machine may be busy building.
pub const STEP: Duration = Duration::from_secs(20);

/// `--idle-exit-secs` of a daemon that must not leave by itself during a scenario.
pub const NEVER_IDLE_SECS: u64 = 600;

/// `--idle-exit-secs` of an autostarted daemon unless the scenario chooses another: how long
/// a daemon without clients and resources lingers when the test could not stop it.
pub const SAFETY_IDLE_EXIT_SECS: u64 = 20;

/// How long a client of the harness waits for a daemon it had to start. Every bound a
/// scenario waits on is shorter than the 120 s after which nextest ends a test, so that a
/// stuck step fails with its own message.
pub const AUTOSTART_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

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

/// A channel no other test or process uses: `t-<tag>-<pid>-<n>`. `tag` must be 1 to 8
/// characters of `a-z0-9`. Only names of exactly this shape are ever swept
/// ([`harness_channel`]).
pub fn unique_channel(tag: &str) -> anyhow::Result<Channel> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    ensure!(valid_tag(tag), "a channel tag is 1 to 8 characters of a-z and 0-9, not {tag:?}");
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!("t-{tag}-{}-{n}", std::process::id());
    harness_channel(&name).with_context(|| format!("{name:?} is not a harness channel name"))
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

/// Whether `error` (from [`DaemonHarness::client`], or a `ClientError` turned into one) is a
/// daemon start refused because a job of this process forbids breakaway: on Windows the daemon
/// is "never inside a job the GUI or its launcher could close" (spec §6.8), so nothing was
/// started.
#[must_use]
pub fn breakaway_refused(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Spawn(SpawnError::BreakawayRefused { .. }))
    )
}

// --- leftovers ---------------------------------------------------------------------------------

/// Where the markers of channels that may have a detached daemon live.
fn pending_dir() -> PathBuf {
    std::env::temp_dir().join("console-it-pending")
}

/// Prefix of a marker that is still being created. A sweep never treats such a file as a
/// marker: no daemon can exist for it yet.
const DRAFT_PREFIX: &str = ".draft-";

/// A draft this old belongs to a process that died while creating its marker.
const STALE_DRAFT_AGE: Duration = Duration::from_secs(600);

/// Channels that a daemon installed for a person may serve. The sweep never contacts them,
/// whatever a file in the marker directory is called. This list is checked on its own, before
/// and independently of the grammar in [`harness_channel`].
const NEVER_SWEPT: &[&str] = &["stable", "preview", "dev"];

/// Whether `tag` may appear in a harness channel name: 1 to 8 characters of `a-z` and `0-9`.
fn valid_tag(tag: &str) -> bool {
    (1..=8).contains(&tag.len())
        && tag.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

/// Whether `text` is a `u32` in decimal as `{}` prints it: digits only, no leading zero.
fn canonical_u32(text: &str) -> bool {
    text.parse::<u32>().is_ok_and(|number| number.to_string() == text)
}

/// The channel a marker file name stands for, if and only if the name has the exact shape of
/// a channel that [`unique_channel`] makes: `t-<tag>-<pid>-<n>`, with a tag of 1 to 8
/// characters of `a-z0-9` and two decimal numbers. Every other name is refused, so that a
/// stray file can never make the sweep send `stop_daemon` to a daemon that is not a test's.
#[must_use]
pub fn harness_channel(name: &str) -> Option<Channel> {
    if NEVER_SWEPT.contains(&name) || !name.starts_with("t-") {
        return None;
    }
    let mut parts = name.split('-');
    let (Some("t"), Some(tag), Some(pid), Some(n), None) =
        (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if !valid_tag(tag) || !canonical_u32(pid) || !canonical_u32(n) {
        return None;
    }
    Channel::new(name).ok()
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
        Self::create_in(&pending_dir(), channel, data_dir, || {})
    }

    /// Creates the marker of `channel` in `dir` so that its ownership is atomic: the file is
    /// created under a draft name that no sweep looks at, locked, filled, and only then
    /// renamed to the channel's name. The lock belongs to the open file and survives the
    /// rename, so a marker under its real name is never without its owner's lock while the
    /// owner lives. `before_publish` runs between the lock and the rename (for tests).
    fn create_in(
        dir: &Path,
        channel: &Channel,
        data_dir: &Path,
        before_publish: impl FnOnce(),
    ) -> anyhow::Result<Marker> {
        std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
        let path = dir.join(channel.as_str());
        let draft = dir.join(format!("{DRAFT_PREFIX}{channel}"));
        // The channel name contains this process's ID and a counter, so the draft is this
        // call's alone; one left by a dead process with the same ID is taken over.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&draft)
            .with_context(|| draft.display().to_string())?;
        file.try_lock().map_err(|error| anyhow!("the marker draft is in use: {error}"))?;
        file.set_len(0)?;
        file.write_all(data_dir.to_string_lossy().as_bytes())?;
        before_publish();
        std::fs::rename(&draft, &path)
            .with_context(|| format!("publish the marker {}", path.display()))?;
        Ok(Marker { path, file })
    }

    fn remove(self) {
        // Removed while the lock is still held: no sweep can take the marker in between.
        let _ = std::fs::remove_file(&self.path);
        drop(self.file);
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
    /// Files in the marker directory whose names are not harness channel names. Nothing was
    /// contacted for them.
    pub refused: u32,
}

/// What asking a leftover channel's daemon to stop led to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    /// No daemon serves the channel.
    NotRunning,
    /// A daemon served it and is gone after the request.
    Stopped,
    /// A daemon still serves it, or the channel could not be reached.
    StillRunning,
}

/// Sends `stop_daemon { force }` to the daemon on `channel`, if one serves it.
fn stop_by_request(channel: &Channel, data_dir: &str) -> Asked {
    let options = ClientOptions::new(channel.clone(), ClientKind::Cli);
    match Client::connect(&options) {
        Err(ClientError::NotRunning) => Asked::NotRunning,
        Ok(client) => {
            let instance = hex(&client.daemon().instance.to_bytes());
            let asked = client.stop_daemon(true).map(drop);
            drop(client);
            let gone = wait_until(STEP, || {
                matches!(Client::connect(&options), Err(ClientError::NotRunning))
            });
            eprintln!(
                "sweep: leftover daemon instance {instance} on channel {channel} (data dir \
                 {data_dir}): stop request {asked:?}, gone: {gone}"
            );
            if gone { Asked::Stopped } else { Asked::StillRunning }
        }
        Err(error) => {
            eprintln!("sweep: channel {channel} is not reachable: {error}");
            Asked::StillRunning
        }
    }
}

/// Asks every daemon that a dead test process left behind to stop.
///
/// A detached daemon survives its test. Normally the harness stops it; when the test process
/// itself was killed, nothing did. Such a daemon is reached the only way this crate ever
/// reaches a daemon it did not spawn: over its own channel, with `stop_daemon { force }`.
///
/// Only a channel whose marker has the exact name shape of a harness channel
/// ([`harness_channel`]) is ever contacted, and only when the marker's lock is free, which
/// means that the test process that owned it is gone.
pub fn sweep_leftovers() -> Sweep {
    sweep_dir(&pending_dir(), &mut stop_by_request)
}

/// [`sweep_leftovers`] for the markers in `dir`, with `ask` as the only way a channel is
/// contacted.
fn sweep_dir(dir: &Path, ask: &mut dyn FnMut(&Channel, &str) -> Asked) -> Sweep {
    let mut sweep = Sweep::default();
    let Ok(entries) = std::fs::read_dir(dir) else { return sweep };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(DRAFT_PREFIX) {
            remove_stale_draft(&path);
            continue;
        }
        // The name is judged before the file is even opened.
        let Some(channel) = harness_channel(&name) else {
            sweep.refused += 1;
            eprintln!(
                "sweep: REFUSED {}: {name:?} is not the name of a harness channel \
                 (t-<tag>-<pid>-<n>). No daemon is contacted for it; remove the file by hand.",
                path.display()
            );
            continue;
        };
        let Ok(mut file) = OpenOptions::new().read(true).write(true).open(&path) else { continue };
        // Held by a live test process: not a leftover.
        if file.try_lock().is_err() {
            continue;
        }
        sweep.stale += 1;
        let mut data_dir = String::new();
        let _ = file.read_to_string(&mut data_dir);
        match ask(&channel, &data_dir) {
            Asked::NotRunning => {}
            Asked::Stopped => sweep.stopped += 1,
            Asked::StillRunning => {
                sweep.still_running += 1;
                continue;
            }
        }
        // Removed while this sweep still holds the lock.
        let _ = std::fs::remove_file(&path);
    }
    sweep
}

/// Removes a marker draft whose creator died long ago. A young draft, or one that is locked,
/// is somebody's marker in the making and is left alone.
fn remove_stale_draft(path: &Path) {
    let old = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age >= STALE_DRAFT_AGE));
    if old
        && let Ok(file) = OpenOptions::new().read(true).write(true).open(path)
        && file.try_lock().is_ok()
    {
        let _ = std::fs::remove_file(path);
    }
}

/// A new temporary directory and a directory inside it that only the current user can use
/// (`console_platform::fs::create_private_dir_all`), for `--data-dir`. Removing the
/// temporary directory removes both.
pub fn private_temp_dir() -> anyhow::Result<(tempfile::TempDir, PathBuf)> {
    let temp = tempfile::tempdir().context("temporary directory")?;
    let root = temp.path().join("root");
    console_platform::fs::create_private_dir_all(&root)
        .with_context(|| format!("a private directory at {}", root.display()))?;
    Ok((temp, root))
}

/// Lowercase hexadecimal digits of `bytes`, as the daemon logs its instance ID.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Every `(pid, instance)` the daemon processes of a log reported in their `LISTENING` line
/// (`... pid=1234 instance=<32 hex digits> ...`), in order.
#[must_use]
pub fn logged_instances(log: &str) -> Vec<(u32, String)> {
    log.lines()
        .filter(|line| line.contains(consoled::log_message::LISTENING))
        .filter_map(|line| {
            let field = |name: &str| {
                line.split_whitespace()
                    .find_map(|field| field.strip_prefix(name).map(str::to_owned))
            };
            Some((field("pid=")?.parse().ok()?, field("instance=")?))
        })
        .collect()
}

// --- the harness -------------------------------------------------------------------------------

/// One channel with its data directory and the daemon that serves it, if any.
///
/// Dropping the harness stops every daemon on the channel; see the module documentation.
#[derive(Debug)]
pub struct DaemonHarness {
    channel: Channel,
    /// The daemon's `--data-dir`.
    dir: PathBuf,
    /// The temporary directory behind `dir` when the harness made it; removed with the
    /// harness. `None` when the caller owns the directory.
    _owned_dir: Option<tempfile::TempDir>,
    daemon_program: PathBuf,
    idle_exit_secs: u64,
    /// Whether clients from [`DaemonHarness::client`] may start the daemon.
    autostart: bool,
    /// The daemon the harness started directly.
    child: Option<Child>,
    /// A detached daemon, pinned to be watched, whose identity was proven through the pin.
    adopted: Option<ProcessHandle>,
    /// Recorded before any daemon could have been autostarted on this channel, and again
    /// whenever the harness saw a daemon die.
    not_before: Stamp,
    /// Present once a detached daemon may exist on the channel.
    marker: Option<Marker>,
}

impl DaemonHarness {
    fn new(tag: &str, idle_exit_secs: u64) -> anyhow::Result<DaemonHarness> {
        let (owned, root) = private_temp_dir()?;
        Self::new_in(tag, idle_exit_secs, root, Some(owned))
    }

    fn new_in(
        tag: &str,
        idle_exit_secs: u64,
        dir: PathBuf,
        owned_dir: Option<tempfile::TempDir>,
    ) -> anyhow::Result<DaemonHarness> {
        Ok(DaemonHarness {
            channel: unique_channel(tag)?,
            dir,
            _owned_dir: owned_dir,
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

    /// Like [`DaemonHarness::autostart_idle`], with a data directory that the caller owns:
    /// the harness neither creates nor removes it. `data_dir` must exist, be absolute, and be
    /// private to the user ([`private_temp_dir`]).
    pub fn autostart_in(
        tag: &str,
        idle_exit_secs: u64,
        data_dir: &Path,
    ) -> anyhow::Result<DaemonHarness> {
        ensure!(
            data_dir.is_absolute() && data_dir.is_dir(),
            "{} is not an existing absolute directory",
            data_dir.display()
        );
        let mut harness = Self::new_in(tag, idle_exit_secs, data_dir.to_path_buf(), None)?;
        harness.enable_autostart(idle_exit_secs)?;
        Ok(harness)
    }

    /// From now on, clients from this harness start the daemon when none serves the channel,
    /// with `--idle-exit-secs idle_exit_secs`.
    pub fn enable_autostart(&mut self, idle_exit_secs: u64) -> anyhow::Result<()> {
        if self.marker.is_none() {
            self.marker = Some(Marker::create(&self.channel, &self.dir)?);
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
        &self.dir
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
            .arg(&self.dir)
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
    pub fn options_no_autostart(&self, kind: ClientKind) -> ClientOptions {
        ClientOptions::new(self.channel.clone(), kind)
    }

    /// Options for a client of this harness: with autostart exactly when the harness has it.
    #[must_use]
    pub fn options(&self, kind: ClientKind) -> ClientOptions {
        let mut options = self.options_no_autostart(kind);
        if self.autostart {
            options.autostart = Autostart::IfAbsent {
                daemon_program: self.daemon_program.clone(),
                data_dir: Some(self.dir.clone()),
                daemon_args: vec![
                    "--idle-exit-secs".into(),
                    self.idle_exit_secs.to_string().into(),
                    "--log-level".into(),
                    "debug".into(),
                ],
            };
            // Starting a daemon can take seconds on a busy machine.
            options.connect_timeout = AUTOSTART_CONNECT_TIMEOUT;
        }
        options
    }

    /// A client connection in the test process. In an autostart harness it may start the
    /// daemon; [`breakaway_refused`] tells when that start was refused.
    pub fn client(&self, kind: ClientKind) -> anyhow::Result<Client> {
        Client::connect(&self.options(kind)).with_context(|| {
            format!("connect to the daemon on {}\n{}", self.channel, self.log_tail())
        })
    }

    /// A client connection that fails with `NotRunning` instead of starting a daemon.
    pub fn client_no_autostart(&self, kind: ClientKind) -> Result<Client, ClientError> {
        Client::connect(&self.options_no_autostart(kind))
    }

    /// A client in a separate operating-system process that follows `script`.
    pub fn client_process(&self, script: &ClientScript) -> anyhow::Result<ClientProcess> {
        ClientProcess::spawn(self, script)
    }

    /// Waits until the directly started daemon serves, and returns the connection that
    /// proved it.
    fn wait_ready(&mut self) -> anyhow::Result<Client> {
        let options = self.options_no_autostart(ClientKind::Cli);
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

    /// The process ID of the daemon that serves `client`: the one that logged the instance ID
    /// of `client`'s handshake with its `LISTENING` line. Call it while `client` is connected,
    /// so the ID names the daemon.
    pub fn serving_pid(&self, client: &Client) -> anyhow::Result<u32> {
        let instance = hex(&client.daemon().instance.to_bytes());
        let pids: Vec<u32> = logged_instances(&self.log())
            .into_iter()
            .filter(|(_, logged)| *logged == instance)
            .map(|(pid, _)| pid)
            .collect();
        match pids.as_slice() {
            [pid] => Ok(*pid),
            _ => bail!("{} processes logged instance {instance}\n{}", pids.len(), self.log_tail()),
        }
    }

    /// Pins a detached daemon by its process ID ([`DaemonHarness::serving_pid`], while a
    /// client is still connected to it), and proves through the pinned handle that the process
    /// runs this harness's `consoled` binary and was not created before the harness could have
    /// caused its start. Fails, and touches nothing, when that cannot be proven.
    ///
    /// From then on the harness watches the daemon through the handle
    /// ([`DaemonHarness::daemon_running`]) and sees its exit code in [`DaemonHarness::stop`].
    /// It never ends the process through it (see the module documentation).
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
    /// `SIGKILL`). Only through the `Child` handle of a daemon the harness started; without
    /// one it fails and kills nothing.
    pub fn kill_daemon(&mut self) -> anyhow::Result<()> {
        let Some(mut child) = self.child.take() else {
            bail!(
                "the harness did not start the daemon on {} as its child, so it does not kill it",
                self.channel
            );
        };
        child.kill().context("kill the daemon")?;
        child.wait().context("reap the daemon")?;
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

    /// Whether no daemon holds the channel's instance lock (spec §6.8).
    ///
    /// The probe takes the lock for an instant. Do not call it while a daemon may be starting
    /// on the channel: that daemon would find the lock held and exit.
    #[must_use]
    pub fn lock_is_free(&self) -> bool {
        let dirs = Dirs::under_root(&self.dir, &self.channel);
        matches!(InstanceLock::acquire(&self.channel, &dirs), Ok(Some(_)))
    }

    /// Asks the daemon on the channel to stop, whatever it holds. `true` when it accepted or
    /// none is running.
    fn request_stop(&self) -> bool {
        match self.client_no_autostart(ClientKind::Cli) {
            Ok(client) => match client.stop_daemon(true) {
                Ok(_) => true,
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

    /// Stops the daemon on the channel by request (`stop_daemon { force: true }`) and requires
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
        let logs = Dirs::under_root(&self.dir, &self.channel).logs;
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
        let logs = Dirs::under_root(&self.dir, &self.channel).logs;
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
            if wait_until(STEP, || self.lock_is_free()) {
                marker.remove();
            } else {
                // The marker stays, so the next run or `it-client sweep` asks again.
                eprintln!(
                    "A DAEMON MAY BE LEFT RUNNING on channel {} (data dir {}). Without clients \
                     it exits by itself after {} s; `it-client sweep` asks it to stop.",
                    self.channel,
                    self.dir.display(),
                    self.idle_exit_secs
                );
            }
        }
        if std::thread::panicking() {
            eprintln!("{}", self.log_tail());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// A stand-in for contacting a channel: records the name and says nobody serves it.
    fn recorder(asked: &RefCell<Vec<String>>) -> impl FnMut(&Channel, &str) -> Asked + '_ {
        |channel, _data_dir| {
            asked.borrow_mut().push(channel.to_string());
            Asked::NotRunning
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn only_names_of_the_exact_harness_shape_are_channels_to_sweep() {
        for name in ["t-a-1-0", "t-race4-12345-17", "t-hostile-4294967295-0", "t-0-7-4294967295"] {
            assert_eq!(harness_channel(name).map(|c| c.to_string()).as_deref(), Some(name));
        }
        for name in [
            "stable",
            "preview",
            "dev",
            "",
            "t",
            "t-",
            "t-a",
            "t-a-1",
            "t-a-1-",
            "t-a-1-0-0",
            "t-a-1-0-",
            "t--1-0",
            "t-a--0",
            "x-a-1-0",
            "T-a-1-0",
            "t-A-1-0",
            "t-toolongtg-1-0",
            "t-a_b-1-0",
            "t-a.b-1-0",
            "t-a-01-0",
            "t-a-1-00",
            "t-a-+1-0",
            "t-a-b-0",
            "t-a-1-b",
            "t-a-4294967296-0",
            "t-a-1-4294967296",
            "t-a-1-0.tmp",
            "t-a-1-0 ",
            " t-a-1-0",
            ".draft-t-a-1-0",
            "stable-t-a-1-0",
            "t-stable",
            "t-dev-1",
        ] {
            assert_eq!(harness_channel(name), None, "{name:?}");
        }
        // The denylist holds on its own, whatever the grammar says.
        for name in NEVER_SWEPT {
            assert!(!name.starts_with("t-"));
            assert_eq!(harness_channel(name), None);
        }
    }

    #[test]
    fn every_channel_the_harness_makes_has_that_shape_and_bad_tags_are_refused() {
        for tag in ["a", "race4", "hostile", "12345678"] {
            let channel = unique_channel(tag).unwrap();
            assert_eq!(harness_channel(channel.as_str()), Some(channel));
        }
        for tag in ["", "ninechars", "A", "a-b", "a b", "stable-x"] {
            assert!(unique_channel(tag).is_err(), "{tag:?}");
        }
    }

    /// Whatever a stray file in the marker directory is called, the sweep contacts no channel
    /// for it: not an installed daemon's (`stable`, `preview`, `dev`), not any other.
    #[test]
    fn a_stray_marker_never_makes_the_sweep_contact_a_channel() {
        let dir = tempfile::tempdir().unwrap();
        let strays = ["stable", "preview", "dev", "my-channel", "t-x", "t-a-1-0-extra", "t-a-1"];
        for name in strays {
            std::fs::write(dir.path().join(name), "C:\\somewhere").unwrap();
        }
        // One real leftover next to them: unlocked, with a harness channel's name.
        std::fs::write(dir.path().join("t-a-1-0"), "C:\\somewhere").unwrap();

        let asked = RefCell::new(Vec::new());
        let sweep = sweep_dir(dir.path(), &mut recorder(&asked));
        assert_eq!(*asked.borrow(), ["t-a-1-0"], "only the harness channel may be contacted");
        assert_eq!(
            sweep,
            Sweep { stale: 1, stopped: 0, still_running: 0, refused: strays.len() as u32 }
        );
        // The strays are refused, not tidied away; the real leftover's marker is gone.
        let mut left: Vec<String> = strays.iter().map(ToString::to_string).collect();
        left.sort();
        assert_eq!(names(dir.path()), left);

        // A leftover whose daemon does not stop keeps its marker for the next sweep.
        std::fs::write(dir.path().join("t-b-2-0"), "").unwrap();
        let sweep = sweep_dir(dir.path(), &mut |_: &Channel, _: &str| Asked::StillRunning);
        assert_eq!((sweep.stale, sweep.still_running), (1, 1));
        assert!(dir.path().join("t-b-2-0").exists());
    }

    /// The marker race: a sweep that runs while an owner is creating its marker, or while two
    /// owners are alive, takes nobody's marker and contacts nobody. Only the marker of an
    /// owner that is gone is swept. Two "owners" in this process stand for two test
    /// processes: the lock belongs to the open file, not to the process.
    #[test]
    fn a_marker_is_owned_before_a_sweep_can_see_it() {
        let dir = tempfile::tempdir().unwrap();
        let asked = RefCell::new(Vec::new());
        let first = Channel::new("t-first-1-0").unwrap();
        let second = Channel::new("t-second-2-0").unwrap();

        // A sweep in the middle of the first owner's creation: after the file exists and is
        // locked, before it carries the channel's name.
        let owner_one = Marker::create_in(dir.path(), &first, Path::new("one"), || {
            assert_eq!(names(dir.path()), [format!("{DRAFT_PREFIX}{first}")]);
            let sweep = sweep_dir(dir.path(), &mut recorder(&asked));
            assert_eq!(sweep, Sweep::default());
            assert_eq!(
                names(dir.path()),
                [format!("{DRAFT_PREFIX}{first}")],
                "the draft was taken"
            );
        })
        .unwrap();
        assert_eq!(names(dir.path()), [first.to_string()]);

        // Both owners alive: nothing is stale, nothing is contacted, nothing is removed.
        let owner_two = Marker::create_in(dir.path(), &second, Path::new("two"), || {}).unwrap();
        for _ in 0..3 {
            assert_eq!(sweep_dir(dir.path(), &mut recorder(&asked)), Sweep::default());
        }
        assert_eq!(names(dir.path()), [first.to_string(), second.to_string()]);
        assert!(asked.borrow().is_empty(), "a live owner's channel was contacted: {asked:?}");

        // The first owner dies without removing its marker: its lock is gone with its file.
        let Marker { path: _, file } = owner_one;
        drop(file);
        let sweep = sweep_dir(dir.path(), &mut recorder(&asked));
        assert_eq!(sweep, Sweep { stale: 1, ..Sweep::default() });
        assert_eq!(*asked.borrow(), [first.to_string()]);
        assert_eq!(names(dir.path()), [second.to_string()], "the live owner's marker was touched");

        // The second owner leaves in good order.
        owner_two.remove();
        assert!(names(dir.path()).is_empty());
        assert_eq!(sweep_dir(dir.path(), &mut recorder(&asked)), Sweep::default());
        assert_eq!(asked.borrow().len(), 1);
    }

    #[test]
    fn a_young_draft_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join(format!("{DRAFT_PREFIX}t-a-1-0"));
        std::fs::write(&draft, "").unwrap();
        let asked = RefCell::new(Vec::new());
        assert_eq!(sweep_dir(dir.path(), &mut recorder(&asked)), Sweep::default());
        assert!(draft.exists());
        assert!(asked.borrow().is_empty());
    }
}
