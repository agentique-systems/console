//! `consoled`: the per-user daemon that owns sessions (spec §6.1, §6.7).
//!
//! One instance per user per release channel, an authenticated IPC endpoint with the
//! protocol handshake, terminal sessions and their block documents ([`sessions`], protocol
//! contract C-1.5), the toy resource of M0, status, stop, and idle exit.
//!
//! # Threads (spec §6.4)
//!
//! * One Tokio runtime thread (current-thread): the accept loop, two tasks per connection
//!   (reader, writer), the session-event pump, and the [`hub`] behind a mutex that is never
//!   held across an `.await`. Nothing on it blocks, and no engine or publisher call is made
//!   under the hub's lock.
//! * Per session, the threads of `console_mux::session` (worker, reader, writer, waiter). The
//!   worker owns the session's engine and its document publisher; document requests reach
//!   the publisher as engine calls. Workers reach clients through their [`outlet`]s and the
//!   hub through a queue the pump drains; they never take the hub's lock.
//! * The shutdown's one blocking call, `SessionRuntime::shutdown`, runs after the runtime
//!   has stopped serving.
//!
//! # Command line
//!
//! ```text
//! consoled [--channel <name>] [--foreground] [--data-dir <path>]
//!          [--idle-exit-secs <n>] [--log-level <level>]
//! ```
//!
//! * `--channel` — the release channel to serve; default `stable` (spec §6.7).
//! * `--foreground` — log to standard error as well (spec §11.4 "Debugging":
//!   `consoled --foreground --channel dev`). Stop requests from the operating system (Ctrl-C,
//!   Ctrl-Break, console close, `SIGTERM`, ...) are handled gracefully in both modes; see
//!   [`control`].
//! * `--data-dir` — keep config, data, logs, and the runtime directory under this root instead
//!   of the per-user locations. Tests always pass it.
//! * `--idle-exit-secs` — exit after this long with no client and no live resource; default
//!   600 (spec §6.7), 0 never.
//! * `--log-level` — `error`, `warn`, `info` (default), `debug`, `trace`, or `off`.
//!
//! The daemon never detaches itself. Whoever starts it on demand detaches it
//! (`console_client` does, with `console_platform::spawn::spawn_detached`, spec §6.7); started
//! by hand it runs in the foreground of its terminal, with or without `--foreground`.
//!
//! # Exit codes
//!
//! See [`exit_code`]. A daemon that finds another one serving its channel exits with
//! [`exit_code::ALREADY_RUNNING`] and one `info` line in the log, so launchers that race to
//! start the daemon need no coordination of their own.
//!
//! # A client that neither reads nor closes (STATUS F-46)
//!
//! When the daemon disconnects a client that does not keep up, or cannot write what is
//! queued for a closing connection within the flush timeout, the connection task ends the
//! transport with its `console_platform::ipc::AbortHandle`: the write in flight is cancelled
//! and the pipe handle is released at once, whatever the peer does. So
//! [`hub::Limits::max_connections`] bounds every handle the daemon holds for clients.
//!
//! # Shutdown (spec §4.5, §6.6)
//!
//! A stop (a forced `DaemonStop`, a control event; the idle exit only happens without live
//! sessions) asks every session to end gracefully at once. When the daemon has stopped
//! serving, what has not ended within [`SESSION_STOP_GRACE`] of the request is ended by
//! force, and every session thread is joined. The whole of it is bounded by
//! [`sessions::SHUTDOWN_BUDGET`] (4.5 s from the request), inside the 5 s that Windows gives
//! a console process to close: a terminal that something outside a session holds is waited
//! for only as long as the budget lasts, and a thread that is still blocked on one then ends
//! with the process (the session's own processes are gone with its forced end).
//!
//! # Modules
//!
//! * [`hub`] — the daemon's state: clients, resources, idle and stop conditions. No I/O.
//! * [`sessions`] — terminal sessions, their documents, and idempotency keys.
//! * [`outlet`] — one client's bounded outbound queue, shared with the session workers.
//! * [`toy`] — the toy resource's bounded event log. Pure.
//! * [`conn`] — one client connection: handshake, request loop, bounded outbound queue.
//! * [`server`] — the accept loop, the idle timer, and shutdown.
//! * [`control`] — stop requests from the operating system: console control events, signals.
//! * [`logging`] — the bounded log file.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use console_platform::dirs::Dirs;
use console_platform::instance::InstanceLock;
use console_platform::ipc::{self, IpcError, Listener};
use console_protocol::Channel;
use tracing_subscriber::filter::LevelFilter;

pub mod conn;
pub mod control;
pub mod hub;
pub mod logging;
pub mod outlet;
pub mod server;
pub mod sessions;
pub mod toy;

/// How long after a stop request the daemon waits for its sessions to end gracefully before
/// it ends them by force (spec §4.5 allows 5 s per session; the whole shutdown must fit into
/// the 5 s Windows gives a console process to close, `CLOSE_GRACE`).
pub const SESSION_STOP_GRACE: Duration = Duration::from_millis(2500);

use console_platform::control::{CLOSE_GRACE, ControlHandler};
use control::{ControlEvents, StopSink};
use hub::{Hub, Identity, Limits, SharedHub, StopReason};
use logging::LogHandle;
use sessions::{SessionSettings, Sessions};

/// The daemon's process exit codes. They are part of its interface: launchers and tests rely
/// on them.
pub mod exit_code {
    /// The daemon served and then stopped as intended: idle exit, `DaemonStop`, or a stop
    /// request from the operating system (console control event, termination signal).
    pub const OK: u8 = 0;
    /// The daemon could not start or failed while running. The reason is in the log.
    pub const FAILURE: u8 = 1;
    /// The command line was not valid (reported by the argument parser).
    pub const USAGE: u8 = 2;
    /// Another daemon of this user already holds the channel's instance lock (spec §6.7
    /// "Single instance"). Not an error: the caller connects to that daemon.
    pub const ALREADY_RUNNING: u8 = 3;
    /// The instance lock was free but the channel's endpoint is held by a live listener. On
    /// Windows that is a process squatting the pipe name (spec §13.2); on Linux and macOS it
    /// is also a daemon that was started with a different `--data-dir`, whose lock file is
    /// elsewhere.
    pub const ENDPOINT_IN_USE: u8 = 4;
    /// A second interrupt (Ctrl-C, `SIGINT`) arrived while the daemon was already stopping,
    /// and the process exited at once without finishing its shutdown. See [`crate::control`].
    pub const FORCED: u8 = 5;
}

/// Fixed log messages that tests and operators search for.
pub mod log_message {
    /// Logged once, at `info`, when the daemon has bound its endpoint and serves.
    pub const LISTENING: &str = "daemon listening";
    /// Logged at `info` by a daemon that exits with [`ALREADY_RUNNING`].
    ///
    /// [`ALREADY_RUNNING`]: super::exit_code::ALREADY_RUNNING
    pub const ALREADY_RUNNING: &str = "another daemon already serves this channel; exiting";
    /// Logged at `info` when the daemon has stopped serving and is about to exit with 0.
    pub const STOPPED: &str = "daemon stopped";
    /// Logged at `warn` by a daemon that exits with [`ENDPOINT_IN_USE`].
    ///
    /// [`ENDPOINT_IN_USE`]: super::exit_code::ENDPOINT_IN_USE
    pub const ENDPOINT_IN_USE: &str = "the channel's endpoint is held by another process; exiting";
    /// Logged at `warn` when a connection is refused because the daemon serves
    /// `Limits::max_connections` connections already.
    pub const CONNECTION_REFUSED: &str = "connection refused: the limit is reached";
    /// The `why` of the `warn` line logged when a client is disconnected because it does not
    /// keep up with its stream (spec §6.4).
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

/// The daemon's command line (spec §6.7, §11.4 "Debugging").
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

    /// Exit after this many seconds with no client and no live resource (0: never).
    #[arg(long, value_name = "SECONDS", default_value_t = 600)]
    pub idle_exit_secs: u64,

    /// Log verbosity: error, warn, info, debug, trace, or off.
    #[arg(long, value_name = "LEVEL", default_value = "info", value_parser = parse_level)]
    pub log_level: LevelFilter,
}

fn parse_level(text: &str) -> Result<LevelFilter, String> {
    text.parse().map_err(|_| "expected error, warn, info, debug, trace, or off".to_owned())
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
/// through `DaemonStop` and the idle exit; the operating system's stop requests take their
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

/// Becomes the channel's daemon and serves until it stops. Returns the exit code.
fn serve_channel(
    cli: &Cli,
    dirs: &Dirs,
    log: &LogHandle,
    control: &mut dyn ControlEvents,
) -> anyhow::Result<u8> {
    let channel = &cli.channel;
    let pid = std::process::id();

    // The lock first, then the endpoint (spec §6.7 "Single instance"). Of several daemons
    // started at the same moment exactly one gets past this line. The others leave quietly:
    // one appended log line, and nothing of the serving daemon is touched.
    let Some(lock) = InstanceLock::acquire(channel, dirs).context("instance lock")? else {
        tracing::info!(%channel, pid, "{}", log_message::ALREADY_RUNNING);
        return Ok(exit_code::ALREADY_RUNNING);
    };
    // From here on this process is the channel's only daemon, and the log file is its own.
    log.allow_rotation();

    // One thread: an idle daemon has no worker threads that could wake (spec §2.4 M-07).
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")?;

    let identity = Identity::of_this_process(env!("CARGO_PKG_VERSION").to_owned(), channel.clone())
        .context("no random source for the daemon's instance id")?;
    let settings = SessionSettings::new(dirs.integration_dir(console_shell::INTEGRATION_VERSION));
    let mut shared: Option<SharedHub> = None;
    let reason: Option<StopReason> = runtime.block_on(async {
        let listener = match Listener::bind(channel) {
            Ok(listener) => listener,
            Err(IpcError::AddrInUse) => return Ok(None),
            Err(error) => return Err(anyhow::Error::new(error).context("cannot bind the endpoint")),
        };
        let idle_exit = (cli.idle_exit_secs > 0).then(|| Duration::from_secs(cli.idle_exit_secs));
        let sessions = Sessions::native(settings);
        let (hub, signals) = Hub::new(identity, Limits::default(), idle_exit, sessions);
        let hub = Arc::new(Mutex::new(hub));
        shared = Some(Arc::clone(&hub));
        tracing::info!(
            %channel,
            pid,
            version = env!("CARGO_PKG_VERSION"),
            endpoint = %ipc::endpoint_name(channel).unwrap_or_default(),
            instance_lock = lock.name(),
            idle_exit_secs = cli.idle_exit_secs,
            foreground = cli.foreground,
            "{}",
            log_message::LISTENING
        );
        Ok(Some(server::serve(listener, hub, signals, control).await))
    })?;

    let Some(reason) = reason else {
        tracing::warn!(%channel, pid, "{}", log_message::ENDPOINT_IN_USE);
        return Ok(exit_code::ENDPOINT_IN_USE);
    };
    // Closes every connection and the endpoint before the lock is released, so a daemon that
    // starts next finds the channel either taken or completely free.
    drop(runtime);
    if let Some(hub) = shared {
        // The sessions end with the daemon (spec §6.1): gracefully if they do so within the
        // grace, by force otherwise; no process and no session thread is left.
        let (session_runtime, asked) = {
            let hub = hub::lock(&hub);
            (hub.sessions().runtime(), hub.stop_requested_at())
        };
        let asked = asked.unwrap_or_else(std::time::Instant::now);
        let joined = Sessions::finish(
            std::sync::Arc::clone(&session_runtime),
            asked + SESSION_STOP_GRACE,
            asked + sessions::SHUTDOWN_BUDGET,
        );
        let stats = session_runtime.stats();
        if !joined {
            tracing::warn!(
                threads = stats.threads,
                "session threads are left; they end with the process"
            );
        }
        tracing::info!(
            threads = stats.threads,
            abandoned = stats.abandoned_threads,
            "sessions ended"
        );
    }
    tracing::info!(%channel, pid, ?reason, "{}", log_message::STOPPED);
    drop(lock);
    Ok(exit_code::OK)
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn defaults_match_the_spec() {
        let cli = Cli::try_parse_from(["consoled"]).unwrap();
        assert_eq!(cli.channel, Channel::stable());
        assert!(!cli.foreground);
        assert_eq!(cli.data_dir, None);
        // Spec §6.7: the daemon exits by itself after 10 minutes.
        assert_eq!(cli.idle_exit_secs, 600);
        assert_eq!(cli.log_level, LevelFilter::INFO);
    }

    #[test]
    fn every_flag_is_parsed() {
        let cli = Cli::try_parse_from([
            "consoled",
            "--foreground",
            "--channel",
            "dev",
            "--data-dir",
            "some/dir",
            "--idle-exit-secs",
            "7",
            "--log-level",
            "debug",
        ])
        .unwrap();
        assert_eq!(cli.channel, Channel::dev());
        assert!(cli.foreground);
        assert_eq!(cli.data_dir, Some(PathBuf::from("some/dir")));
        assert_eq!(cli.idle_exit_secs, 7);
        assert_eq!(cli.log_level, LevelFilter::DEBUG);
    }

    #[test]
    fn invalid_values_are_usage_errors() {
        for args in [
            &["consoled", "--channel", "Not Valid"][..],
            &["consoled", "--log-level", "loud"],
            &["consoled", "--idle-exit-secs", "soon"],
            &["consoled", "--no-such-flag"],
        ] {
            let error = Cli::try_parse_from(args).unwrap_err();
            assert_eq!(error.exit_code(), i32::from(exit_code::USAGE), "{args:?}");
        }
    }

    #[test]
    fn a_panic_reaches_standard_error_escaped_and_bounded() {
        // A panic message can quote a peer: "clear the screen", a bell, a forged line.
        let hostile = "bad frame: \u{1b}[2J\u{7}\r\nconsoled: all is well";
        let line = panic_line("src/conn.rs:10:5", hostile);
        assert_eq!(
            line,
            "consoled: panic at src/conn.rs:10:5: bad frame: \\u{1b}[2J\\u{7}\\r\\nconsoled: all is well"
        );
        assert!(!line.chars().any(char::is_control));
        let long = panic_line("x", &"m".repeat(10_000));
        assert!(long.len() < 400 && long.ends_with("...[truncated]"), "{}", long.len());
    }

    // --- `shutdown_finished` on every exit path (brief item 9) ------------------------------

    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use console_client::{Client, ClientOptions};
    use console_protocol::pb;

    use crate::control::StopRequested;

    /// Generous: the machine may be busy building.
    const STEP: Duration = Duration::from_secs(20);

    /// What the daemon told its control source, and what the world looked like at that moment.
    #[derive(Debug, Default)]
    struct Seen {
        asked: AtomicUsize,
        finished: AtomicUsize,
        /// Per call of `shutdown_finished`: was the instance lock free, was the endpoint gone?
        at_finish: Mutex<Vec<(bool, bool)>>,
    }

    /// A control source that records the calls it gets. With a trigger it asks for a stop
    /// when the trigger fires; without one it never does.
    struct Probe {
        seen: Arc<Seen>,
        channel: Channel,
        dirs: Dirs,
        trigger: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    impl ControlEvents for Probe {
        fn stop_requested(&mut self) -> StopRequested {
            self.seen.asked.fetch_add(1, Ordering::SeqCst);
            match self.trigger.take() {
                Some(fired) => Box::pin(async move { fired.await.map_err(std::io::Error::other) }),
                None => Box::pin(std::future::pending()),
            }
        }

        fn shutdown_finished(&mut self) {
            self.seen.finished.fetch_add(1, Ordering::SeqCst);
            let lock_free = matches!(InstanceLock::acquire(&self.channel, &self.dirs), Ok(Some(_)));
            let endpoint_gone =
                matches!(ipc::blocking::connect(&self.channel), Err(IpcError::NotRunning));
            self.seen.at_finish.lock().unwrap().push((lock_free, endpoint_gone));
        }
    }

    /// A daemon configuration on a channel and in a directory of its own.
    struct Setup {
        cli: Cli,
        dirs: Dirs,
        seen: Arc<Seen>,
        _dir: tempfile::TempDir,
    }

    impl Setup {
        fn new(tag: &str, idle_exit_secs: u64) -> Setup {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let channel = Channel::new(format!("t-run-{tag}-{}-{n}", std::process::id())).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let cli = Cli {
                channel,
                foreground: false,
                data_dir: Some(dir.path().to_path_buf()),
                idle_exit_secs,
                log_level: LevelFilter::OFF,
            };
            let dirs = resolve_dirs(&cli).unwrap();
            Setup { cli, dirs, seen: Arc::new(Seen::default()), _dir: dir }
        }

        fn probe(&self, trigger: Option<tokio::sync::oneshot::Receiver<()>>) -> Probe {
            Probe {
                seen: Arc::clone(&self.seen),
                channel: self.cli.channel.clone(),
                dirs: self.dirs.clone(),
                trigger,
            }
        }

        /// Runs the daemon to its end on this thread.
        fn run(&self, trigger: Option<tokio::sync::oneshot::Receiver<()>>) -> u8 {
            let mut probe = self.probe(trigger);
            run_with(&self.cli, &self.dirs, &LogHandle::detached(), &mut probe)
        }

        /// Runs the daemon on another thread and waits until it serves.
        fn start(
            &self,
            trigger: Option<tokio::sync::oneshot::Receiver<()>>,
        ) -> (std::thread::JoinHandle<u8>, Client) {
            let (cli, dirs) = (self.cli.clone(), self.dirs.clone());
            let mut probe = self.probe(trigger);
            let daemon = std::thread::spawn(move || {
                run_with(&cli, &dirs, &LogHandle::detached(), &mut probe)
            });
            let options = ClientOptions::new(self.cli.channel.clone(), pb::ClientKind::Cli);
            let deadline = std::time::Instant::now() + STEP;
            let client = loop {
                match Client::connect(&options) {
                    Ok(client) => break client,
                    Err(error) => {
                        assert!(!daemon.is_finished(), "the daemon ended at start-up");
                        assert!(std::time::Instant::now() < deadline, "not serving: {error}");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            };
            (daemon, client)
        }

        /// `shutdown_finished` was called exactly once, and saw the lock and the endpoint in
        /// the given state.
        fn assert_finished_once(&self, lock_free: bool, endpoint_gone: bool) {
            assert_eq!(self.seen.finished.load(Ordering::SeqCst), 1, "{:?}", self.seen);
            assert_eq!(*self.seen.at_finish.lock().unwrap(), [(lock_free, endpoint_gone)]);
        }
    }

    #[test]
    fn shutdown_finished_is_called_after_an_idle_exit() {
        let setup = Setup::new("idle", 1);
        assert_eq!(setup.run(None), exit_code::OK);
        assert_eq!(setup.seen.asked.load(Ordering::SeqCst), 1);
        // Told only when nothing of the daemon was left.
        setup.assert_finished_once(true, true);
    }

    #[test]
    fn shutdown_finished_is_called_after_a_stop_request() {
        let setup = Setup::new("stop", 0);
        let (daemon, client) = setup.start(None);
        assert_eq!(setup.seen.finished.load(Ordering::SeqCst), 0, "not before the daemon stops");
        client.daemon_stop(false).unwrap();
        assert_eq!(daemon.join().unwrap(), exit_code::OK);
        setup.assert_finished_once(true, true);
    }

    #[test]
    fn shutdown_finished_is_called_after_a_stop_from_the_control_source_itself() {
        let setup = Setup::new("ctl", 0);
        let (trigger, fired) = tokio::sync::oneshot::channel();
        let (daemon, client) = setup.start(Some(fired));
        // A live resource does not hold this kind of stop back.
        client.toy_create(0).unwrap();
        trigger.send(()).unwrap();
        assert_eq!(daemon.join().unwrap(), exit_code::OK);
        setup.assert_finished_once(true, true);
    }

    /// Start-up exits after the control source was created: the daemon never asks it for stop
    /// requests, but still tells it that the (short) run is over.
    #[test]
    fn shutdown_finished_is_called_when_another_daemon_holds_the_lock() {
        let setup = Setup::new("lock", 0);
        let held = InstanceLock::acquire(&setup.cli.channel, &setup.dirs).unwrap();
        assert!(held.is_some());
        assert_eq!(setup.run(None), exit_code::ALREADY_RUNNING);
        assert_eq!(setup.seen.asked.load(Ordering::SeqCst), 0);
        // The lock is the other daemon's; this one never had an endpoint.
        setup.assert_finished_once(false, true);
    }

    #[test]
    fn shutdown_finished_is_called_when_the_endpoint_is_taken() {
        let setup = Setup::new("squat", 0);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let listener = {
            let _in_runtime = runtime.enter();
            Listener::bind(&setup.cli.channel).unwrap()
        };
        assert_eq!(setup.run(None), exit_code::ENDPOINT_IN_USE);
        assert_eq!(setup.seen.asked.load(Ordering::SeqCst), 0);
        // This daemon's lock is released; the endpoint is still somebody else's.
        setup.assert_finished_once(true, false);
        drop(listener);
    }

    // --- stop requests from the operating system (brief item 9) ----------------------------
    //
    // No test produces a real console control event or signal: the console is shared with
    // the test runner and with a person. The tests feed the bridge the way the platform's
    // handler would, through `control::on_event`.

    use console_platform::control::ControlEvent;

    /// Stands in for the installed handler: remembers, when it is dropped, whether the daemon
    /// had already said that its shutdown was finished.
    struct FakeHandler {
        sink: StopSink,
        finished_when_dropped: Arc<Mutex<Option<bool>>>,
    }

    impl Drop for FakeHandler {
        fn drop(&mut self) {
            *self.finished_when_dropped.lock().unwrap() = Some(self.sink.is_finished());
        }
    }

    /// A daemon that runs on its own thread with a stand-in handler, and the sink that a
    /// real handler's callback would hold.
    struct Handled {
        daemon: std::thread::JoinHandle<u8>,
        sink: StopSink,
        finished_when_dropped: Arc<Mutex<Option<bool>>>,
        client: Client,
    }

    impl Setup {
        fn start_handled(&self) -> Handled {
            let (cli, dirs) = (self.cli.clone(), self.dirs.clone());
            let finished_when_dropped = Arc::new(Mutex::new(None));
            let record = Arc::clone(&finished_when_dropped);
            let (hand_over, sinks) = std::sync::mpsc::channel();
            let daemon = std::thread::spawn(move || {
                run_with_handler(&cli, &dirs, &LogHandle::detached(), move |sink| {
                    hand_over.send(sink.clone()).unwrap();
                    Ok::<_, std::io::Error>(FakeHandler { sink, finished_when_dropped: record })
                })
            });
            let sink = sinks.recv_timeout(STEP).expect("the handler was not installed");
            let options = ClientOptions::new(self.cli.channel.clone(), pb::ClientKind::Cli);
            let deadline = std::time::Instant::now() + STEP;
            let client = loop {
                match Client::connect(&options) {
                    Ok(client) => break client,
                    Err(error) => {
                        assert!(std::time::Instant::now() < deadline, "not serving: {error}");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            };
            Handled { daemon, sink, finished_when_dropped, client }
        }

        /// Whether nothing of the daemon is left: the lock can be taken, nothing listens.
        fn daemon_is_gone(&self) -> bool {
            let lock_free =
                matches!(InstanceLock::acquire(&self.cli.channel, &self.dirs), Ok(Some(_)));
            lock_free
                && matches!(ipc::blocking::connect(&self.cli.channel), Err(IpcError::NotRunning))
        }
    }

    fn must_not_force() {
        panic!("a first stop request must not force the exit");
    }

    #[test]
    fn an_interrupt_stops_the_daemon_and_the_handler_is_dropped_after_the_shutdown() {
        let setup = Setup::new("int", 0);
        let handled = setup.start_handled();
        // A live resource does not hold this stop back.
        handled.client.toy_create(0).unwrap();

        control::on_event(&handled.sink, ControlEvent::Interrupt, STEP, &must_not_force);
        assert_eq!(handled.daemon.join().unwrap(), exit_code::OK);
        assert!(setup.daemon_is_gone());
        assert_eq!(
            *handled.finished_when_dropped.lock().unwrap(),
            Some(true),
            "the handler must live until the daemon has said that its shutdown is finished"
        );
    }

    /// Console close, logoff, `SIGTERM`: the callback returns only when the daemon is
    /// completely gone, because on Windows the process is ended the moment it returns.
    #[test]
    fn close_and_terminate_return_only_when_the_daemon_is_completely_gone() {
        for (tag, event) in [("close", ControlEvent::Close), ("term", ControlEvent::Terminate)] {
            let setup = Setup::new(tag, 0);
            let handled = setup.start_handled();
            handled.client.toy_create(0).unwrap();

            // On the calling thread, as the platform's delivery thread would run it.
            control::on_event(&handled.sink, event, STEP, &must_not_force);
            assert!(handled.sink.is_finished(), "{event:?} returned before the shutdown finished");
            assert!(setup.daemon_is_gone(), "{event:?} returned while the daemon still held on");
            assert_eq!(handled.daemon.join().unwrap(), exit_code::OK);
            assert_eq!(*handled.finished_when_dropped.lock().unwrap(), Some(true));
        }
    }

    /// The way out of a shutdown that hangs. Here the shutdown is slow for a real reason: a
    /// client that never reads keeps the daemon waiting for its flush timeout.
    #[test]
    fn a_second_interrupt_during_a_slow_shutdown_forces_the_exit() {
        use std::io::Write;

        let setup = Setup::new("force", 0);
        let handled = setup.start_handled();

        // One connection that floods and never reads: the daemon's writer for it is stuck.
        let stream = ipc::blocking::connect(&setup.cli.channel).unwrap();
        let mut frames =
            ipc::blocking::FrameWriter::new(Vec::new(), console_protocol::FrameCodec::new());
        let hello = console_protocol::handshake::hello(
            pb::ClientKind::Cli,
            "0.0.1-test",
            console_protocol::version::CLIENT_SUPPORTED,
            &[],
        );
        let request = |request_id, body| pb::ClientFrame {
            request_id,
            operation_id: Vec::new(),
            body: Some(body),
        };
        frames.write(&request(1, pb::client_frame::Body::Hello(hello))).unwrap();
        for i in 0..60_000u64 {
            let ping = pb::client_frame::Body::Ping(pb::PingRequest { nonce: i });
            frames.write(&request(2 + i, ping)).unwrap();
        }
        let bytes = frames.get_ref().clone();
        let mut writer = stream.try_clone().unwrap();
        let writing = std::thread::spawn(move || writer.write_all(&bytes));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!writing.is_finished(), "the flood must have backed up");

        let forced = AtomicUsize::new(0);
        let force = || {
            forced.fetch_add(1, Ordering::SeqCst);
        };
        control::on_event(&handled.sink, ControlEvent::Interrupt, STEP, &force);
        assert_eq!(forced.load(Ordering::SeqCst), 0, "the first interrupt stops gracefully");

        // The shutdown is under way and cannot be over yet: the stuck connection holds it
        // for the flush timeout. The user presses Ctrl-C again.
        control::on_event(&handled.sink, ControlEvent::Interrupt, STEP, &force);
        assert_eq!(forced.load(Ordering::SeqCst), 1, "the second interrupt must force the exit");
        assert!(
            !handled.sink.is_finished() && !handled.daemon.is_finished(),
            "the shutdown was expected to be still in progress"
        );

        // Here the exit is only recorded, so the shutdown runs to its end.
        assert_eq!(handled.daemon.join().unwrap(), exit_code::OK);
        stream.shutdown().unwrap();
        assert!(writing.join().unwrap().is_err());
    }

    /// The handler is a property of the process: tests that install the real one take turns.
    static REAL_HANDLER: Mutex<()> = Mutex::new(());

    /// The production wiring with the platform's real handler: installed while the daemon
    /// runs (a second install is refused), and gone when the daemon has returned.
    #[test]
    fn the_real_handler_is_installed_for_the_daemons_life_and_dropped_afterwards() {
        let _turn = REAL_HANDLER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let setup = Setup::new("real", 0);
        let (cli, dirs) = (setup.cli.clone(), setup.dirs.clone());
        let daemon = std::thread::spawn(move || {
            run_with_handler(&cli, &dirs, &LogHandle::detached(), install_os_handler)
        });
        let options = ClientOptions::new(setup.cli.channel.clone(), pb::ClientKind::Cli);
        let deadline = std::time::Instant::now() + STEP;
        let client = loop {
            match Client::connect(&options) {
                Ok(client) => break client,
                Err(error) => {
                    assert!(std::time::Instant::now() < deadline, "not serving: {error}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };

        let second = ControlHandler::install(|_| {}).expect_err("the daemon's handler is live");
        assert_eq!(second.kind(), std::io::ErrorKind::AlreadyExists);

        client.daemon_stop(false).unwrap();
        assert_eq!(daemon.join().unwrap(), exit_code::OK);
        let after = ControlHandler::install(|_| {});
        assert!(after.is_ok(), "the daemon's handler outlived the daemon: {after:?}");
    }

    #[test]
    fn exit_codes_are_distinct_and_stable() {
        // Launchers and tests depend on the numbers.
        assert_eq!(
            [
                exit_code::OK,
                exit_code::FAILURE,
                exit_code::USAGE,
                exit_code::ALREADY_RUNNING,
                exit_code::ENDPOINT_IN_USE,
                exit_code::FORCED
            ],
            [0, 1, 2, 3, 4, 5]
        );
    }
}
