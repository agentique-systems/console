//! The daemon's command line and its whole run on a thread: every exit path tells the control
//! source that the shutdown has finished.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use clap::CommandFactory;
use console_client::{Client, ClientOptions};
use console_platform::control::ControlEvent;
use console_protocol::client::{CLIENT_SUPPORTED, pb};
use console_protocol::common::codec;
use console_protocol::common::handshake::{ClientKind, hello};

use super::*;
use crate::control::StopRequested;

#[test]
fn the_command_line_is_well_formed() {
    Cli::command().debug_assert();
}

/// ADR-118: at least two workers, so that one session's decoding never holds up a client, and
/// at most the cap.
#[test]
fn the_runtime_has_two_to_four_workers() {
    assert!((2..=RUNTIME_WORKERS_MAX).contains(&runtime_workers()), "{}", runtime_workers());
}

#[test]
fn defaults_match_the_spec() {
    let cli = Cli::try_parse_from(["consoled"]).unwrap();
    assert_eq!(cli.channel, Channel::stable());
    assert!(!cli.foreground);
    assert_eq!(cli.data_dir, None);
    // Spec §6.1: the daemon exits after 10 minutes with no kernel sessions and no clients.
    assert_eq!(cli.idle_exit_secs, 600);
    assert_eq!(cli.log_level, LevelFilter::INFO);
    // Spec §12.2: OSC 52 writes ask once per kernel session by default.
    assert_eq!(cli.clipboard, ClipboardPolicy::Ask);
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
        "--clipboard",
        "deny",
    ])
    .unwrap();
    assert_eq!(cli.channel, Channel::dev());
    assert!(cli.foreground);
    assert_eq!(cli.data_dir, Some(PathBuf::from("some/dir")));
    assert_eq!(cli.idle_exit_secs, 7);
    assert_eq!(cli.log_level, LevelFilter::DEBUG);
    assert_eq!(cli.clipboard, ClipboardPolicy::Deny);
}

#[test]
fn invalid_values_are_usage_errors() {
    for args in [
        &["consoled", "--channel", "Not Valid"][..],
        &["consoled", "--log-level", "loud"],
        &["consoled", "--idle-exit-secs", "soon"],
        &["consoled", "--clipboard", "sometimes"],
        // No setting allows every write without asking (client.md "Clipboard").
        &["consoled", "--clipboard", "allow"],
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

#[test]
fn instance_ids_are_logged_as_hex() {
    assert_eq!(hex(&[0x00, 0x0f, 0xa0, 0xff]), "000fa0ff");
    assert_eq!(hex(&[]), "");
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

// --- `shutdown_finished` on every exit path -------------------------------------------------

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

/// A control source that records the calls it gets. With a trigger it asks for a stop when
/// the trigger fires; without one it never does.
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
        // The runtime directory under the data directory needs a private parent (ADR-019).
        let root = dir.path().join("root");
        console_platform::fs::create_private_dir_all(&root).unwrap();
        let cli = Cli {
            channel,
            foreground: false,
            data_dir: Some(root),
            idle_exit_secs,
            log_level: LevelFilter::OFF,
            clipboard: ClipboardPolicy::Ask,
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

    /// A client of this setup's daemon, once it serves.
    fn connect(&self, daemon_ended: impl Fn() -> bool) -> Client {
        let options = ClientOptions::new(self.cli.channel.clone(), ClientKind::Cli);
        let deadline = std::time::Instant::now() + STEP;
        loop {
            match Client::connect(&options) {
                Ok(client) => return client,
                Err(error) => {
                    assert!(!daemon_ended(), "the daemon ended at start-up");
                    assert!(std::time::Instant::now() < deadline, "not serving: {error}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    /// Runs the daemon on another thread and waits until it serves.
    fn start(
        &self,
        trigger: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> (std::thread::JoinHandle<u8>, Client) {
        let (cli, dirs) = (self.cli.clone(), self.dirs.clone());
        let mut probe = self.probe(trigger);
        let daemon =
            std::thread::spawn(move || run_with(&cli, &dirs, &LogHandle::detached(), &mut probe));
        let client = self.connect(|| daemon.is_finished());
        (daemon, client)
    }

    /// `shutdown_finished` was called exactly once, and saw the lock and the endpoint in the
    /// given state.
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
    let stopping = client.stop_daemon(false).unwrap();
    assert!(stopping.ending_kernels.is_empty());
    assert_eq!(daemon.join().unwrap(), exit_code::OK);
    setup.assert_finished_once(true, true);
}

#[test]
fn shutdown_finished_is_called_after_a_stop_from_the_control_source_itself() {
    let setup = Setup::new("ctl", 0);
    let (trigger, fired) = tokio::sync::oneshot::channel();
    let (daemon, client) = setup.start(Some(fired));
    // A connected client does not hold this kind of stop back.
    assert_eq!(client.daemon_status().unwrap().clients, 1);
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

// --- stop requests from the operating system -------------------------------------------------
//
// No test produces a real console control event or signal: the console is shared with the
// test runner and with a person. The tests feed the bridge the way the platform's handler
// would, through `control::on_event`.

/// Stands in for the installed handler: remembers, when it is dropped, whether the daemon had
/// already said that its shutdown was finished.
struct FakeHandler {
    sink: StopSink,
    finished_when_dropped: Arc<Mutex<Option<bool>>>,
}

impl Drop for FakeHandler {
    fn drop(&mut self) {
        *self.finished_when_dropped.lock().unwrap() = Some(self.sink.is_finished());
    }
}

/// A daemon that runs on its own thread with a stand-in handler, and the sink that a real
/// handler's callback would hold.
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
        let client = self.connect(|| false);
        Handled { daemon, sink, finished_when_dropped, client }
    }

    /// Whether nothing of the daemon is left: the lock can be taken, nothing listens.
    fn daemon_is_gone(&self) -> bool {
        let lock_free = matches!(InstanceLock::acquire(&self.cli.channel, &self.dirs), Ok(Some(_)));
        lock_free && matches!(ipc::blocking::connect(&self.cli.channel), Err(IpcError::NotRunning))
    }
}

fn must_not_force() {
    panic!("a first stop request must not force the exit");
}

#[test]
fn an_interrupt_stops_the_daemon_and_the_handler_is_dropped_after_the_shutdown() {
    let setup = Setup::new("int", 0);
    let handled = setup.start_handled();
    // A connected client does not hold this stop back.
    assert_eq!(handled.client.daemon_status().unwrap().clients, 1);

    control::on_event(&handled.sink, ControlEvent::Interrupt, STEP, &must_not_force);
    assert_eq!(handled.daemon.join().unwrap(), exit_code::OK);
    assert!(setup.daemon_is_gone());
    assert_eq!(
        *handled.finished_when_dropped.lock().unwrap(),
        Some(true),
        "the handler must live until the daemon has said that its shutdown is finished"
    );
}

/// Console close, logoff, `SIGTERM`: the callback returns only when the daemon is completely
/// gone, because on Windows the process is ended the moment it returns.
#[test]
fn close_and_terminate_return_only_when_the_daemon_is_completely_gone() {
    for (tag, event) in [("close", ControlEvent::Close), ("term", ControlEvent::Terminate)] {
        let setup = Setup::new(tag, 0);
        let handled = setup.start_handled();
        assert_eq!(handled.client.daemon_status().unwrap().clients, 1);

        // On the calling thread, as the platform's delivery thread would run it.
        control::on_event(&handled.sink, event, STEP, &must_not_force);
        assert!(handled.sink.is_finished(), "{event:?} returned before the shutdown finished");
        assert!(setup.daemon_is_gone(), "{event:?} returned while the daemon still held on");
        assert_eq!(handled.daemon.join().unwrap(), exit_code::OK);
        assert_eq!(*handled.finished_when_dropped.lock().unwrap(), Some(true));
    }
}

/// The way out of a shutdown that hangs. Here the shutdown is slow for a real reason: a client
/// that never reads keeps the daemon waiting for its flush timeout.
#[test]
fn a_second_interrupt_during_a_slow_shutdown_forces_the_exit() {
    use std::io::Write;

    let setup = Setup::new("force", 0);
    let handled = setup.start_handled();

    // One connection that floods and never reads: the daemon's writer for it is stuck.
    let stream = ipc::blocking::connect(&setup.cli.channel).unwrap();
    let mut frames = ipc::blocking::FrameWriter::new(Vec::new(), codec());
    let request = |request_id, body| pb::ClientMessage {
        request_id,
        operation_id: Vec::new(),
        body: Some(body),
    };
    let hello = hello(ClientKind::Cli, "0.0.1-test", CLIENT_SUPPORTED, &[]);
    frames.write(&request(1, pb::client_message::Body::Hello(hello))).unwrap();
    for i in 0..60_000u64 {
        let status = pb::client_message::Body::DaemonStatus(pb::DaemonStatus {});
        frames.write(&request(2 + i, status)).unwrap();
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

    // The shutdown is under way and cannot be over yet: the stuck connection holds it for the
    // flush timeout. The user presses Ctrl-C again.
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

/// The production wiring with the platform's real handler: installed while the daemon runs (a
/// second install is refused), and gone when the daemon has returned.
#[test]
fn the_real_handler_is_installed_for_the_daemons_life_and_dropped_afterwards() {
    let _turn = REAL_HANDLER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let setup = Setup::new("real", 0);
    let (cli, dirs) = (setup.cli.clone(), setup.dirs.clone());
    let daemon = std::thread::spawn(move || {
        run_with_handler(&cli, &dirs, &LogHandle::detached(), install_os_handler)
    });
    let client = setup.connect(|| false);

    let second = ControlHandler::install(|_| {}).expect_err("the daemon's handler is live");
    assert_eq!(second.kind(), std::io::ErrorKind::AlreadyExists);

    client.stop_daemon(false).unwrap();
    assert_eq!(daemon.join().unwrap(), exit_code::OK);
    let after = ControlHandler::install(|_| {});
    assert!(after.is_ok(), "the daemon's handler outlived the daemon: {after:?}");
}
