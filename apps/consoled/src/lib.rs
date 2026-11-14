//! `consoled`: the per-user daemon that owns sessions (spec §6.1, §6.7).
//!
//! This milestone's daemon owns no terminal sessions yet. It is the process skeleton around
//! them: one instance per user per release channel, an authenticated IPC endpoint with the
//! protocol handshake, daemon-owned toy resources that clients subscribe to and resume after
//! reconnecting, status, stop, and idle exit.
//!
//! # Command line
//!
//! ```text
//! consoled [--channel <name>] [--foreground] [--data-dir <path>]
//!          [--idle-exit-secs <n>] [--log-level <level>]
//! ```
//!
//! * `--channel` — the release channel to serve; default `stable` (spec §6.7).
//! * `--foreground` — log to standard error as well, and stop gracefully on Ctrl-C
//!   (spec §11.4 "Debugging": `consoled --foreground --channel dev`).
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
//! # Known limit: what `max_connections` does not bound on Windows
//!
//! When the daemon disconnects a client that does not keep up with its event stream, and that
//! client never reads and never closes its end, the daemon's pipe handle for it stays open:
//! the transport does not cancel a write that is pending, and the handle lives until that
//! write completes, which is when the client reads or closes. The connection itself is gone
//! from the daemon's books at once (its slot, queue, and subscriptions are freed), so
//! [`hub::Limits::max_connections`] bounds the connections that are *served*, not such
//! leftover handles. A client would have to hold every one of them open deliberately; all are
//! released when it closes or exits.
//!
//! This is fixed when `console_platform::ipc::Connection::abort_handle()` exists (requested
//! in the WP M0-06 report): the connection task will keep that handle and abort the
//! connection when the hub disconnects the client. The abort handle has to be a shared,
//! owned value that keeps the connection's identity alive; it must never be a raw handle
//! value, which the operating system could have reused for something else by the time it is
//! used.
//!
//! # Modules
//!
//! * [`hub`] — the daemon's state: clients, resources, idle and stop conditions. No I/O.
//! * [`toy`] — the toy resource's bounded event log. Pure.
//! * [`conn`] — one client connection: handshake, request loop, bounded outbound queue.
//! * [`server`] — the accept loop, the idle timer, and shutdown.
//! * [`control`] — console control events in `--foreground` mode.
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
pub mod server;
pub mod toy;

use control::{ControlEvents, CtrlC, NoControlEvents};
use hub::{Hub, Identity, Limits, StopReason};
use logging::LogHandle;

/// The daemon's process exit codes. They are part of its interface: launchers and tests rely
/// on them.
pub mod exit_code {
    /// The daemon served and then stopped as intended: idle exit, `DaemonStop`, or a console
    /// control event.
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
}

const AFTER_HELP: &str = "\
Exit codes:
  0  stopped as intended (idle exit, stop request, Ctrl-C in --foreground)
  1  failed to start or failed while running (see the log)
  2  invalid command line
  3  another daemon already serves this channel
  4  the channel's endpoint is held by another process";

/// The daemon's command line (spec §6.7, §11.4 "Debugging").
#[derive(Debug, Clone, Parser)]
#[command(name = "consoled", version, about = "The Console per-user daemon", after_help = AFTER_HELP)]
pub struct Cli {
    /// Release channel to serve. One daemon runs per user per channel.
    #[arg(long, value_name = "NAME", default_value = "stable")]
    pub channel: Channel,

    /// Log to standard error as well, and stop gracefully on Ctrl-C.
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

    // The one place to wire another source of stop requests (see `control`).
    let mut control: Box<dyn ControlEvents> =
        if cli.foreground { Box::new(CtrlC) } else { Box::new(NoControlEvents) };
    ExitCode::from(run_with(cli, &dirs, &log, control.as_mut()))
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

    let reason: Option<StopReason> = runtime.block_on(async {
        let listener = match Listener::bind(channel) {
            Ok(listener) => listener,
            Err(IpcError::AddrInUse) => return Ok(None),
            Err(error) => return Err(anyhow::Error::new(error).context("cannot bind the endpoint")),
        };
        let identity = Identity {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            channel: channel.clone(),
            pid,
        };
        let idle_exit = (cli.idle_exit_secs > 0).then(|| Duration::from_secs(cli.idle_exit_secs));
        let (hub, signals) = Hub::new(identity, Limits::default(), idle_exit);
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
        Ok(Some(server::serve(listener, Arc::new(Mutex::new(hub)), signals, control).await))
    })?;

    let Some(reason) = reason else {
        tracing::warn!(%channel, pid, "{}", log_message::ENDPOINT_IN_USE);
        return Ok(exit_code::ENDPOINT_IN_USE);
    };
    // Closes every connection and the endpoint before the lock is released, so a daemon that
    // starts next finds the channel either taken or completely free.
    drop(runtime);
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

    #[test]
    fn exit_codes_are_distinct_and_stable() {
        // Launchers and tests depend on the numbers.
        assert_eq!(
            [
                exit_code::OK,
                exit_code::FAILURE,
                exit_code::USAGE,
                exit_code::ALREADY_RUNNING,
                exit_code::ENDPOINT_IN_USE
            ],
            [0, 1, 2, 3, 4]
        );
    }
}
