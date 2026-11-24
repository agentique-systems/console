//! `consoled`: the per-user daemon (spec §6.1, §6.4, §6.8).
//!
//! One instance per user per release channel, behind an authenticated local endpoint (spec
//! §7.1), speaking the client protocol (spec §7, contract C-2.0): the handshake with the daemon
//! instance ID, request and answer with exactly one answer per request, and operation IDs for
//! mutating requests.
//!
//! It is the authority for structure and history (spec §2.2, §6.2): it keeps workspaces,
//! views, surfaces, documents, cells, and runs ([`notebook`]), starts and supervises one session
//! host per kernel session ([`hosts`]), turns host events into document changes, and persists
//! everything through the store ([`storage`]). It never owns a pseudoterminal or parses
//! terminal output (spec §14.2): the session host does. What the serving layer builds on is
//! described in [`seam`].
//!
//! # Threads (spec §6.4, ADR-118)
//!
//! The tasks: the accept loop, two per connection (reader, writer), one per session host
//! connection, and the [`executor`]. They run on [`RUNTIME_WORKERS`] threads, chosen per
//! platform (ADR-118): on Windows a multi-thread Tokio runtime of two workers (the accept loop
//! on the main thread), so that one session's host messages are decoded beside the clients'
//! requests instead of before them; elsewhere one thread (a current-thread runtime), where a
//! second worker cost the flood more than it gave the live cell. The [`hub`] is one owner behind
//! a mutex that is never held across an `.await` or across I/O, and only for synchronous
//! planning and queueing: a host task reads, decodes, and converts its host's messages outside
//! the lock. The order of each session's messages, of the store's commits, and of
//! acknowledgements does not depend on the threads (ADR-118). The store has a thread of its own
//! ([`storage`]): everything that writes or reads the store, and every `fsync`, runs there.
//!
//! The daemon's data lives in `<data>/store` (spec §10.1); session hosts register in the
//! channel's registry directory and log to `<logs>/hosts/<kernel session>.log`. The
//! `console-host` executable is expected next to the daemon's own.
//!
//! # Builds and upgrades (spec §6.8)
//!
//! Installed, the daemon runs from a versioned build directory (`console_platform::builds`)
//! and starts its session hosts from that same directory, so the hosts of an older build keep
//! their own binaries after a newer daemon has adopted them (it serves the hosts of the
//! previous host protocol version, `console_protocol::host::DAEMON_SUPPORTED`). For as long as
//! it runs it holds its build in use; once it serves, it removes the builds of its channel
//! installed before its own that no program uses any more ([`log_message::BUILDS_COLLECTED`]).
//! Run from a
//! directory that is no build (a cargo target directory) it does neither. Its `LISTENING`
//! line names its build (`build=`, `none` outside a build directory).
//!
//! # Command line
//!
//! ```text
//! consoled [--channel <name>] [--foreground] [--data-dir <path>]
//!          [--idle-exit-secs <n>] [--log-level <level>] [--clipboard <setting>]
//! ```
//!
//! * `--channel` — the release channel to serve; default `stable` (spec §6.8: one daemon per
//!   user per release channel; dev builds use their own channel, spec §10.1).
//! * `--foreground` — log to standard error as well (spec §13.5 "Debugging":
//!   `consoled --foreground --channel dev`). Stop requests from the operating system (Ctrl-C,
//!   Ctrl-Break, console close, `SIGTERM`, ...) are handled gracefully in both modes; see
//!   [`control`].
//! * `--data-dir` — keep config, data, logs, and the runtime directory under this root instead
//!   of the per-user locations (spec §10.1). Tests always pass it.
//! * `--idle-exit-secs` — exit after this long with no client and no kernel session; default
//!   600, 10 minutes *(tunable)* (spec §6.1); 0 never.
//! * `--log-level` — `error`, `warn`, `info` (default), `debug`, `trace`, or `off`. No terminal
//!   output, command text, or secret is logged at `info` or above (spec §12.2 "Logs"). The one
//!   piece of client text logged at `info` is the client's version string from its hello,
//!   escaped and bounded by [`logging::sanitized`] (at most [`logging::MAX_LOGGED_CHARS`]
//!   characters).
//! * `--clipboard` — what becomes of a program's OSC 52 clipboard write (spec §12.2), for every
//!   workspace whose settings are the defaults (client 2.3 `set_workspace_settings` changes a
//!   workspace's) and every surface no workspace shows: `ask` (the default, and what a
//!   daemon started on demand by a client always uses) asks the user once per kernel session
//!   in a GUI that shows the surface, and only the GUI that allowed it writes; `deny` drops
//!   every write, whatever any workspace's setting says (a floor). There is no `allow`. A
//!   setting other than `ask` is logged at `warn`. The
//!   daemon itself never touches the clipboard; clipboard reads are always denied
//!   ([`hub::clipboard`]).
//!
//! The daemon never detaches itself. Whoever starts it on demand detaches it
//! (`console_client` does, with `console_platform::spawn::spawn_detached`, spec §6.8); started
//! by hand it runs in the foreground of its terminal, with or without `--foreground`.
//!
//! # Exit codes
//!
//! See [`exit_code`]. A daemon that finds another one serving its channel exits with
//! [`exit_code::ALREADY_RUNNING`] and one `info` line in the log, so launchers that race to
//! start the daemon need no coordination of their own (spec §6.8: "a lock ... prevents
//! races").
//!
//! # A client that neither reads nor closes
//!
//! When the daemon disconnects a client that does not keep up, or cannot write what is
//! queued for a closing connection within the flush timeout, the connection task ends the
//! transport with its `console_platform::ipc::AbortHandle`: the write in flight is cancelled
//! and the endpoint's handle is released at once, whatever the peer does. So
//! [`hub::Limits::max_connections`] bounds every handle the daemon holds for clients.
//!
//! # Modules
//!
//! * [`hub`] — the daemon's state: clients, operation IDs, idle and stop conditions, and the
//!   notebook's core. No I/O.
//! * [`notebook`] — registries, documents, the kernel manager, the document service. Sans I/O.
//! * [`storage`] — the store thread.
//! * [`hosts`] — the host protocol and the task per session host.
//! * [`executor`] — effects after commits, host task starts.
//! * [`seam`] — what the serving layer (subscriptions, fetches, input) builds on.
//! * [`serving`] — the serving layer's state: the sync service, input order and pastes, size
//!   authority; its requests are served in [`hub`] (spec §7.3–§7.6).
//! * [`ops`] — the operation IDs of mutating requests (spec §7.5).
//! * [`outlet`] — one client's bounded outbound queue.
//! * [`conn`] — one client connection: handshake, request loop.
//! * [`server`] — the accept loop, the idle timer, and shutdown.
//! * [`control`] — stop requests from the operating system: console control events, signals.
//! * [`logging`] — the bounded log file.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use console_domain::clipboard::ClipboardPolicy;
use console_platform::builds;
use console_platform::dirs::Dirs;
use console_platform::instance::InstanceLock;
use console_platform::ipc::{self, IpcError, Listener};
use console_protocol::Channel;
use console_store::Store;
use tracing_subscriber::filter::LevelFilter;

pub mod conn;
pub mod control;
pub mod executor;
pub mod hosts;
pub mod hub;
pub mod logging;
pub mod notebook;
pub mod ops;
pub mod outlet;
pub mod seam;
pub mod server;
pub mod serving;
pub mod storage;

use console_platform::control::{CLOSE_GRACE, ControlHandler};
use control::{ControlEvents, StopSink};
use hosts::{DaemonIdentity, HostContext};
use hub::{Core, Hub, Identity, Limits, StopReason};
use logging::LogHandle;
use notebook::{Notebook, Tunables};

/// The daemon's process exit codes. They are part of its interface: launchers and tests rely
/// on them.
pub mod exit_code {
    /// The daemon served and then stopped as intended: idle exit, `stop_daemon`, or a stop
    /// request from the operating system (console control event, termination signal).
    pub const OK: u8 = 0;
    /// The daemon could not start or failed while running. The reason is in the log.
    pub const FAILURE: u8 = 1;
    /// The command line was not valid (reported by the argument parser).
    pub const USAGE: u8 = 2;
    /// Another daemon of this user already holds the channel's instance lock (spec §6.8
    /// "Exactly one daemon runs per user per release channel"). Not an error: the caller
    /// connects to that daemon.
    pub const ALREADY_RUNNING: u8 = 3;
    /// The instance lock was free but the channel's endpoint is held by a live listener. On
    /// Windows that is a process squatting the pipe name, which first-instance creation
    /// detects (spec §7.1); on Linux and macOS it is also a daemon that was started with a
    /// different `--data-dir`, whose lock file is elsewhere.
    pub const ENDPOINT_IN_USE: u8 = 4;
    /// A second interrupt (Ctrl-C, `SIGINT`) arrived while the daemon was already stopping,
    /// and the process exited at once without finishing its shutdown. See [`crate::control`].
    pub const FORCED: u8 = 5;
}

/// Fixed log messages that tests and operators search for.
pub mod log_message {
    /// Logged once, at `info`, when the daemon has bound its endpoint and serves. The line
    /// carries the process ID (`pid=`), the daemon instance ID (`instance=`, 32 hex digits),
    /// and the build it runs from (`build=`, `none` outside a build directory).
    pub const LISTENING: &str = "daemon listening";
    /// Logged at `info` once the daemon has removed the builds installed before its own that
    /// no program uses (`removed=`, and `in_use=` for those kept); each one that could not be
    /// removed is a `warn` line of its own.
    pub const BUILDS_COLLECTED: &str = "older builds collected";
    /// Logged at `info` by a daemon that exits with [`ALREADY_RUNNING`].
    ///
    /// [`ALREADY_RUNNING`]: super::exit_code::ALREADY_RUNNING
    pub const ALREADY_RUNNING: &str = "another daemon already serves this channel; exiting";
    /// Logged at `info` when the idle time has passed with no client and no kernel session.
    pub const IDLE_EXIT: &str = "no client and no kernel session: exiting idle";
    /// Logged at `info` when the daemon has stopped serving and is about to exit with 0.
    pub const STOPPED: &str = "daemon stopped";
    /// Logged at `info` at start when the store holds unfinished uploads of CROP assets of live
    /// kernel sessions (`resumed=`), which go on from where they were durable.
    pub const UPLOADS_RESUMED: &str = "unfinished asset uploads go on where they were durable";
    /// Logged at `warn` by a daemon that exits with [`ENDPOINT_IN_USE`].
    ///
    /// [`ENDPOINT_IN_USE`]: super::exit_code::ENDPOINT_IN_USE
    pub const ENDPOINT_IN_USE: &str = "the channel's endpoint is held by another process; exiting";
    /// Logged at `warn` when a connection is refused because the daemon serves
    /// `Limits::max_connections` connections already.
    pub const CONNECTION_REFUSED: &str = "connection refused: the limit is reached";
    /// An elevated peer was refused by a non-elevated daemon (spec §12.4).
    pub const ELEVATED_PEER_REFUSED: &str =
        "connection refused: the peer is elevated and this daemon is not";
    /// The `why` of the `warn` line logged when a client is disconnected because it does not
    /// keep up with its stream (spec §6.5).
    pub const SLOW_CLIENT: &str = crate::outlet::SLOW_CLIENT;
}

const AFTER_HELP: &str = "\
Exit codes:
  0  stopped as intended (idle exit, stop request, Ctrl-C, console close, SIGTERM)
  1  failed to start or failed while running (see the log)
  2  invalid command line
  3  another daemon already serves this channel
  4  the channel's endpoint is held by another process
  5  a second Ctrl-C during the shutdown forced an immediate exit";

/// The daemon's command line (spec §6.8, §13.5 "Debugging").
#[derive(Debug, Clone, Parser)]
#[command(name = "consoled", version, about = "The Console per-user daemon", after_help = AFTER_HELP)]
pub struct Cli {
    /// Release channel to serve. One daemon runs per user per channel.
    #[arg(long, value_name = "NAME", default_value = "stable")]
    pub channel: Channel,

    /// Log to standard error as well.
    #[arg(long)]
    pub foreground: bool,

    /// Keep config, data, logs, and the runtime directory under this root.
    #[arg(long, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,

    /// Exit after this many seconds with no client and no kernel session (0: never).
    #[arg(long, value_name = "SECONDS", default_value_t = 600)]
    pub idle_exit_secs: u64,

    /// Log verbosity: error, warn, info, debug, trace, or off.
    #[arg(long, value_name = "LEVEL", default_value = "info", value_parser = parse_level)]
    pub log_level: LevelFilter,

    /// A program's clipboard write (OSC 52): ask once per kernel session, or deny.
    #[arg(long, value_name = "SETTING", default_value = "ask", value_parser = parse_clipboard)]
    pub clipboard: ClipboardPolicy,
}

fn parse_level(text: &str) -> Result<LevelFilter, String> {
    text.parse().map_err(|_| "expected error, warn, info, debug, trace, or off".to_owned())
}

/// `ask` or `deny`. Allowing every write without asking is no setting of this daemon: client.md
/// "Clipboard" gives every workspace Ask until a request for workspace settings exists.
fn parse_clipboard(text: &str) -> Result<ClipboardPolicy, String> {
    match text {
        "ask" => Ok(ClipboardPolicy::Ask),
        "deny" => Ok(ClipboardPolicy::Deny),
        _ => Err("expected ask or deny".to_owned()),
    }
}

/// The directories of this run (spec §10.1): the per-user locations of the channel, or
/// everything under `--data-dir`.
fn resolve_dirs(cli: &Cli) -> anyhow::Result<Dirs> {
    let dirs = match &cli.data_dir {
        Some(root) => {
            let root = std::path::absolute(root)
                .with_context(|| format!("--data-dir {} is not usable", root.display()))?;
            Dirs::under_root(&root, &cli.channel)
        }
        None => Dirs::for_channel(&cli.channel)?,
    };
    dirs.create_all()?;
    Ok(dirs)
}

/// Parses the command line and runs the daemon. This is the whole of `main`.
#[must_use]
pub fn main() -> ExitCode {
    run(&Cli::parse())
}

/// Runs the daemon to completion and returns its exit code (see [`exit_code`]).
#[must_use]
pub fn run(cli: &Cli) -> ExitCode {
    let dirs = match resolve_dirs(cli) {
        Ok(dirs) => dirs,
        Err(error) => {
            eprintln!("consoled: {error:#}");
            return ExitCode::from(exit_code::FAILURE);
        }
    };
    let log = match logging::init(&dirs.logs, cli.log_level, cli.foreground) {
        Ok(log) => log,
        Err(error) => {
            eprintln!("consoled: cannot open the log in {}: {error}", dirs.logs.display());
            return ExitCode::from(exit_code::FAILURE);
        }
    };
    // A panic must leave a trace in the log file, not only on standard error. Its message can
    // contain text from a peer, so it is escaped and bounded like any other, on both ways out:
    // this hook replaces the default one, which would print the message as it is.
    let foreground = cli.foreground;
    std::panic::set_hook(Box::new(move |info| {
        let location = info.location().map(ToString::to_string).unwrap_or_default();
        let message = info.payload_as_str().unwrap_or("<no message>");
        tracing::error!(
            location = %logging::sanitized(&location),
            message = %logging::sanitized(message),
            "panic"
        );
        if !foreground {
            // Detached, standard error is the launcher's log file for this daemon. In the
            // foreground the event above is already on standard error.
            eprintln!("{}", panic_line(&location, message));
        }
    }));

    ExitCode::from(run_with_handler(cli, &dirs, &log, install_os_handler))
}

/// Installs the process's one handler for stop requests from the operating system and feeds
/// them into `sink` ([`control::on_event`] is the policy).
///
/// It is installed in every mode: a detached daemon has no console, so on Windows the handler
/// then never fires, but a detached daemon is what `SIGTERM` and `SIGHUP` are sent to on
/// Linux and macOS. Nothing else in the daemon listens for these events, so the handler is
/// never one of two.
fn install_os_handler(sink: StopSink) -> std::io::Result<ControlHandler> {
    ControlHandler::install(move |event| {
        control::on_event(&sink, event, CLOSE_GRACE, &|| {
            // A second interrupt during the shutdown: the documented way out.
            std::process::exit(i32::from(exit_code::FORCED));
        });
    })
}

/// Runs the daemon with a handler for stop requests from outside the IPC protocol.
///
/// `install` gets the [`StopSink`] that such a handler feeds and returns the installed
/// handler, whatever its type. The handler is kept until the daemon has finished stopping
/// **and has said so** ([`ControlEvents::shutdown_finished`]), and is dropped only then: a
/// callback that blocks until the shutdown is complete (console close on Windows) must not
/// lose its handler while it waits, and an event that arrives during the shutdown must still
/// find one.
///
/// A handler that cannot be installed is not fatal. The daemon then stops gracefully only
/// through `stop_daemon` and the idle exit; the operating system's stop requests take their
/// default course. That is logged.
fn run_with_handler<H>(
    cli: &Cli,
    dirs: &Dirs,
    log: &LogHandle,
    install: impl FnOnce(StopSink) -> std::io::Result<H>,
) -> u8 {
    let (sink, mut events) = control::bridge();
    let handler = match install(sink) {
        Ok(handler) => Some(handler),
        Err(error) => {
            tracing::warn!(
                error = %logging::sanitized(&error),
                "no handler for stop requests from the operating system could be installed"
            );
            None
        }
    };
    let code = run_with(cli, dirs, log, &mut events);
    // `run_with` has called `shutdown_finished`: nothing waits for this daemon any more.
    drop(handler);
    code
}

/// What a panic leaves on standard error: one line, with the message escaped and bounded
/// ([`logging::sanitized`]), because a panic message can quote what a peer sent.
fn panic_line(location: &str, message: &str) -> String {
    format!("consoled: panic at {}: {}", logging::sanitized(location), logging::sanitized(message))
}

/// Runs the daemon with `control` as its source of stop requests, and tells `control` when
/// the shutdown has finished, on every path.
fn run_with(cli: &Cli, dirs: &Dirs, log: &LogHandle, control: &mut dyn ControlEvents) -> u8 {
    let code = match serve_channel(cli, dirs, log, control) {
        Ok(code) => code,
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "the daemon failed");
            if !cli.foreground {
                // Detached, standard error is the launcher's log file for this daemon.
                eprintln!("consoled: {error:#}");
            }
            exit_code::FAILURE
        }
    };
    // Nothing of the daemon is left: connections, endpoint, and instance lock are released.
    // An OS callback that was waiting for the end of the shutdown may return now.
    control.shutdown_finished();
    code
}

/// Lowercase hexadecimal digits of `bytes`.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// The threads of the daemon's runtime *(tunable, per platform; ADR-118)*. Windows: two
/// workers, so that one session's host messages are decoded beside the clients' requests instead
/// of before them (the live cell's flood p95 1.3-1.8 times idle, M-08 57.7 MB/s; more workers
/// measured slower, every hand-off between threads costs there).
#[cfg(windows)]
pub const RUNTIME_WORKERS: usize = 2;

/// The threads of the daemon's runtime *(tunable, per platform; ADR-118)*. Linux and the
/// others: one, everything on it (a current-thread runtime). Two workers cost Linux M-08 5-10 %
/// (median 49.8 against 54.9 MB/s) and left the live cell at 3.9-4.5 times idle.
#[cfg(not(windows))]
pub const RUNTIME_WORKERS: usize = 1;

/// The directory of the daemon's store under its data directory (spec §10.1).
#[must_use]
pub fn store_root(data: &Path) -> PathBuf {
    data.join("store")
}

/// The `console-host` executable: next to the daemon's own, in the daemon's build directory
/// when it runs from one (spec §6.8: binaries are installed together, at versioned paths; a
/// daemon never starts another build's host).
fn host_program() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("the daemon's own path")?;
    let dir = exe.parent().context("the daemon's directory")?;
    Ok(dir.join(format!("console-host{}", std::env::consts::EXE_SUFFIX)))
}

/// Removes the builds of `channel` installed before `current` that no program uses (spec
/// §6.8: "old versions are garbage-collected when unused"), and logs what it did.
fn collect_older_builds(current: &builds::Build, channel: &Channel) {
    match builds::collect_older(current, channel) {
        Ok(collected) => {
            for (name, why) in &collected.failed {
                tracing::warn!(build = %name, %why, "an older build could not be removed");
            }
            tracing::info!(
                removed = ?collected.removed,
                in_use = ?collected.in_use,
                "{}",
                log_message::BUILDS_COLLECTED
            );
        }
        Err(error) => tracing::warn!(%error, "the older builds could not be looked at"),
    }
}

/// Becomes the channel's daemon and serves until it stops. Returns the exit code.
fn serve_channel(
    cli: &Cli,
    dirs: &Dirs,
    log: &LogHandle,
    control: &mut dyn ControlEvents,
) -> anyhow::Result<u8> {
    let channel = &cli.channel;
    let pid = std::process::id();

    // The lock first, then the endpoint (spec §6.8). Of several daemons started at the same
    // moment exactly one gets past this line. The others leave quietly: one appended log line,
    // and nothing of the serving daemon is touched.
    let Some(lock) = InstanceLock::acquire(channel, dirs).context("instance lock")? else {
        tracing::info!(%channel, pid, "{}", log_message::ALREADY_RUNNING);
        return Ok(exit_code::ALREADY_RUNNING);
    };
    // From here on this process is the channel's only daemon, and the log file is its own.
    log.allow_rotation();
    // Its build stays in use while it runs: no collection removes the hosts it starts.
    let build = builds::hold_current().context("the daemon's build")?;
    let build_name = build.as_ref().map_or("none", |held| held.build().name()).to_owned();

    // The store has one owner: this daemon, which holds the channel's lock (spec §2.2, §10.4).
    let store = Store::open(&store_root(&dirs.data)).context("cannot open the store")?;
    let (notebook, live) =
        Notebook::load(&store, Tunables::default()).context("cannot load the store")?;
    let resumed = store.resumed_uploads().len();
    if resumed > 0 {
        tracing::info!(resumed, "{}", log_message::UPLOADS_RESUMED);
    }
    let operations = store
        .operations(hub::durable::load_since(notebook::Now::current().wall))
        .context("cannot load the operations of the daemon before")?;
    let (store, reports, store_thread) =
        storage::start(store).context("cannot start the store thread")?;
    let identity = Identity::of_this_process(env!("CARGO_PKG_VERSION").to_owned(), channel.clone());
    let context = HostContext {
        // Hosts see the same daemon instance as clients (spec §7.2).
        identity: DaemonIdentity {
            instance: identity.instance,
            ..DaemonIdentity::new(env!("CARGO_PKG_VERSION"), channel.clone())
        },
        program: host_program()?,
        channel: channel.clone(),
        registry_dir: console_platform::registry::registry_dir(dirs, channel),
        log_dir: dirs.logs.join("hosts"),
    };

    // Idle threads park without a timeout: the idle exit stays the one timer (spec §1.5 M-09).
    let mut builder = if RUNTIME_WORKERS > 1 {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(RUNTIME_WORKERS).thread_name("consoled-worker");
        builder
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    let runtime = builder.enable_all().build().context("cannot start the async runtime")?;

    let reason = runtime.block_on(async {
        let listener = match Listener::bind(channel) {
            Ok(listener) => listener,
            Err(IpcError::AddrInUse) => return Ok(None),
            Err(error) => return Err(anyhow::Error::new(error).context("cannot bind the endpoint")),
        };
        let idle_exit = (cli.idle_exit_secs > 0).then(|| Duration::from_secs(cli.idle_exit_secs));
        let instance = hex(&identity.instance.to_bytes());
        let (orders, ordered) = tokio::sync::mpsc::unbounded_channel();
        let registry = context.registry_dir.clone();
        if cli.clipboard != ClipboardPolicy::Ask {
            tracing::warn!(clipboard = ?cli.clipboard, "programs' clipboard writes are not asked about");
        }
        let core = Core::new(notebook, store, context, orders).with_clipboard_policy(cli.clipboard);
        let (mut hub, signals) = Hub::with_core(identity, Limits::default(), idle_exit, core);
        hub.load_operations(operations);
        // Named in `HelloAck` and `daemon_status` (client 2.3, spec §6.8).
        hub.set_daemon_build(build.as_ref().and_then(|held| {
            let build = held.build();
            console_protocol::common::handshake::daemon_build(build.name(), build.installed())
        }));
        let hub = Arc::new(Mutex::new(hub));
        tokio::spawn(executor::run(Arc::clone(&hub), reports, ordered));
        tracing::info!(
            %channel,
            pid,
            instance = %instance,
            version = env!("CARGO_PKG_VERSION"),
            build = %build_name,
            endpoint = %ipc::endpoint_name(channel).unwrap_or_default(),
            instance_lock = lock.name(),
            idle_exit_secs = cli.idle_exit_secs,
            foreground = cli.foreground,
            clipboard = ?cli.clipboard,
            "{}",
            log_message::LISTENING
        );
        if let Some(held) = &build {
            let (current, channel) = (held.build().clone(), channel.clone());
            // Off the runtime's threads: removing a directory can take a while.
            tokio::task::spawn_blocking(move || collect_older_builds(&current, &channel));
        }
        seam::resume_at_start(&hub, &registry, live).await;
        Ok(Some(server::serve(listener, hub, signals, control).await))
    })?;

    let Some(reason) = reason else {
        tracing::warn!(%channel, pid, "{}", log_message::ENDPOINT_IN_USE);
        drop(runtime);
        let _ = store_thread.join();
        return Ok(exit_code::ENDPOINT_IN_USE);
    };
    // Closes every connection and the endpoint before the lock is released, so a daemon that
    // starts next finds the channel either taken or completely free. With the runtime goes the
    // last handle of the store thread's queue: it finishes what is queued and ends.
    drop(runtime);
    if store_thread.join().is_err() {
        tracing::error!("the store thread panicked");
    }
    tracing::info!(%channel, pid, ?reason, "{}", log_message::STOPPED);
    drop(lock);
    Ok(if reason == StopReason::StoreFailed { exit_code::FAILURE } else { exit_code::OK })
}

#[cfg(test)]
mod tests;
