//! Starting the daemon the way a launcher does (spec §6.8 "Start and discovery"), and killing
//! a client process, which changes nothing in the daemon (spec §3.10 invariant, §7.5).
//!
//! This test binary has its own `main` (`harness = false`), which also plays the client
//! process that one test kills, and implements the small part of the harness command line
//! that `cargo test` and `cargo-nextest` rely on: `--list --format terse` and
//! `--exact <name>`.
//!
//! **A daemon started here is really detached** (`console_client`'s autostart calls
//! `spawn_detached`) and survives the test process. Each test therefore stops its daemon by
//! request on every exit path (a guard does it when an assertion fails), then proves through
//! the instance lock that it is gone. As a second net the daemons get `--idle-exit-secs`, so
//! one that could not be reached would still leave by itself shortly after the test's
//! connections are gone.
//!
//! **Inside a job that forbids breakaway** (cargo runs every test in a kill-on-close job
//! without breakaway on Windows) the start is refused with `SpawnError::BreakawayRefused`
//! (spec §6.8: the daemon is "never inside a job the GUI or its launcher could close"). The
//! autostart tests then check that nothing was started and print a visible `SKIP:`.
//!
//! **No process is ever killed by PID or by name** (COMMON.md: "Never act on a process you did
//! not start"). A detached daemon is not a child of the test. It is never killed: it is asked
//! to stop over its own channel, which no other process uses. The test pins the *serving*
//! daemon with a `console_platform::process::ProcessHandle`, opened while a live connection
//! proves which process has that ID (the daemon logs its process ID next to the instance ID
//! the connection's handshake reported), and uses the handle only to watch it exit. The PIDs
//! that `Client::spawned` and the log report for the other daemon processes are only compared
//! with each other. The processes that *are* killed here (the client helper, and daemons
//! started as children by `TestDaemon`) are killed through the `std::process::Child` handle
//! the test got when it created them.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier, mpsc};
use std::time::Duration;

use console_client::{Autostart, Client, ClientError, ClientOptions, SpawnMethod};
use console_platform::dirs::Dirs;
use console_platform::instance::InstanceLock;
use console_platform::process::{EXIT_CODE_UNKNOWN, ProcessHandle};
use console_platform::spawn::SpawnError;
use console_protocol::Channel;

mod common;

use common::{
    DataDir, STEP, TestDaemon, hex, log_path, logged_instances, unique_channel, wait_until,
};

/// Selects the role a re-executed copy of this binary plays.
const ROLE_ENV: &str = "CONSOLED_TEST_ROLE";
const CHANNEL_ENV: &str = "CONSOLED_TEST_CHANNEL";
/// Marks a line a helper process writes for its parent.
const MARK: &str = "@@ ";

/// How long an autostarted daemon lingers when the test could not stop it.
const SAFETY_IDLE_EXIT_SECS: &str = "20";

type Test = (&'static str, fn());

const TESTS: &[Test] = &[
    ("autostart_starts_one_detached_daemon", autostart_starts_one_detached_daemon),
    (
        "an_autostarted_daemon_exits_after_its_idle_time_once_the_client_is_gone",
        an_autostarted_daemon_exits_after_its_idle_time_once_the_client_is_gone,
    ),
    (
        "eight_racing_clients_end_with_exactly_one_daemon",
        eight_racing_clients_end_with_exactly_one_daemon,
    ),
    (
        "killing_a_client_process_changes_nothing_in_the_daemon",
        killing_a_client_process_changes_nothing_in_the_daemon,
    ),
];

fn main() {
    if let Ok(role) = std::env::var(ROLE_ENV) {
        std::process::exit(match role.as_str() {
            "client" => client_process(),
            other => {
                eprintln!("unknown helper role {other:?}");
                2
            }
        });
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    if has("--list") {
        // None of the tests is an ignored one.
        if !has("--ignored") {
            for (name, _) in TESTS {
                println!("{name}: test");
            }
        }
        return;
    }
    // Every argument that is neither an option nor an option's value is a name filter.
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
    let selected: Vec<&Test> = TESTS
        .iter()
        .filter(|(name, _)| {
            filters.is_empty()
                || filters
                    .iter()
                    .any(|filter| if exact { name == filter } else { name.contains(filter) })
        })
        .filter(|_| !has("--ignored"))
        .collect();

    println!("running {} tests", selected.len());
    let mut failed = Vec::new();
    for (name, test) in selected {
        // A failed assertion unwinds, which runs the guards that stop the daemons.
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

// --- helpers ---------------------------------------------------------------------------------

/// Options that start the daemon under test when none serves the channel.
fn autostart_options(channel: &Channel, root: &Path) -> ClientOptions {
    let mut options = common::options(channel);
    options.autostart = Autostart::IfAbsent {
        daemon_program: common::daemon_program(),
        data_dir: Some(root.to_path_buf()),
        daemon_args: vec!["--idle-exit-secs".into(), SAFETY_IDLE_EXIT_SECS.into()],
    };
    // Starting a daemon can take seconds on a busy machine.
    options.connect_timeout = Duration::from_secs(60);
    options
}

/// Whether a daemon start was refused because a job of this process forbids breakaway
/// (Windows, spec §6.8).
fn is_breakaway_refused(error: &ClientError) -> bool {
    matches!(error, ClientError::Spawn(SpawnError::BreakawayRefused { .. }))
}

/// For a start refused with `SpawnError::BreakawayRefused`: nothing may have been started (no
/// daemon serves the channel, its instance lock is free, and no daemon logged that it
/// listens). The rest of `test` needs a test process outside such a job and is a visible
/// `SKIP:`.
fn skip_refused(test: &str, error: &ClientError, channel: &Channel, root: &Path) {
    let absent = Client::connect(&common::options(channel));
    assert!(matches!(absent, Err(ClientError::NotRunning)), "a refused start: {absent:?}");
    assert!(lock_is_free(channel, root), "a refused start left the instance lock held");
    let log = read_log(root, channel);
    assert_eq!(count_lines(&log, consoled::log_message::LISTENING), 0, "{log}");
    println!(
        "SKIP: {test}: {error}; a job of this test process forbids breakaway, so a detached \
         daemon can only be started from a test process outside such a job (spec §6.8)"
    );
}

/// Whether `method` is one of a detached start (spec §6.8).
fn is_detached(method: SpawnMethod) -> bool {
    matches!(
        method,
        SpawnMethod::Breakaway
            | SpawnMethod::NotInJob
            | SpawnMethod::Setsid
            | SpawnMethod::SystemdRun
    )
}

/// Whether no daemon holds the channel's instance lock (spec §6.8).
fn lock_is_free(channel: &Channel, root: &Path) -> bool {
    let dirs = Dirs::under_root(root, channel);
    matches!(InstanceLock::acquire(channel, &dirs), Ok(Some(_)))
}

/// Owns a detached daemon: stops it by request and waits until it is gone.
struct Detached {
    channel: Channel,
    root: PathBuf,
    stopped: bool,
}

impl Detached {
    fn new(channel: &Channel, root: &Path) -> Detached {
        Detached { channel: channel.clone(), root: root.to_path_buf(), stopped: false }
    }

    /// Asks the daemon to stop and returns whether the channel is free afterwards.
    fn stop(&mut self) -> bool {
        self.stopped = true;
        match Client::connect(&common::options(&self.channel)) {
            Ok(client) => {
                if let Err(error) = client.stop_daemon(true) {
                    eprintln!("stopping the daemon on {} failed: {error}", self.channel);
                }
            }
            Err(ClientError::NotRunning) => {}
            Err(error) => eprintln!("the daemon on {} is not reachable: {error}", self.channel),
        }
        wait_until(STEP, || lock_is_free(&self.channel, &self.root))
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        if !self.stopped && !self.stop() {
            eprintln!(
                "A DAEMON MAY BE LEFT RUNNING on channel {}; it exits by itself {} s after its \
                 last client is gone",
                self.channel, SAFETY_IDLE_EXIT_SECS
            );
        }
    }
}

fn count_lines(log: &str, message: &str) -> usize {
    log.lines().filter(|line| line.contains(message)).count()
}

/// The process ID of the daemon that serves `client`: the one that logged the instance ID of
/// `client`'s handshake.
fn serving_pid(client: &Client, root: &Path) -> u32 {
    let instance = hex(&client.daemon().instance.to_bytes());
    let log = read_log(root, &client.daemon().channel);
    let pids: Vec<u32> = logged_instances(&log)
        .into_iter()
        .filter(|(_, logged)| *logged == instance)
        .map(|(pid, _)| pid)
        .collect();
    assert_eq!(pids.len(), 1, "exactly one process logged instance {instance}:\n{log}");
    pids[0]
}

/// Pins the daemon that serves a live connection of the caller, to watch it, never to end it.
///
/// The PID is the one the daemon logged next to that connection's instance ID, and the
/// connection is still open, so the process that has the ID right now is the daemon: the
/// lookup cannot hit a reused ID. From here on the handle, not the number, names the process.
fn pin_serving_daemon(pid: u32) -> ProcessHandle {
    let process = ProcessHandle::open(pid)
        .expect("open the serving daemon")
        .expect("the daemon that serves this test is a running process");
    assert!(process.is_alive());
    process
}

/// After the daemon was asked to stop: the pinned process has ended, with exit code 0 where
/// the platform tells (on Linux and macOS the exit code of a process that is not a child is
/// not visible).
fn assert_exited_cleanly(process: &ProcessHandle) {
    let exit = process.wait(STEP).expect("wait for the daemon");
    assert!(
        matches!(exit, Some(0) | Some(EXIT_CODE_UNKNOWN)),
        "the daemon (pid {}) did not exit cleanly: {exit:?}",
        process.pid()
    );
    assert!(!process.is_alive());
}

/// The PIDs of the daemon processes that logged `message` (`... pid=1234 ...`).
fn pids_that_logged(log: &str, message: &str) -> BTreeSet<u32> {
    log.lines()
        .filter(|line| line.contains(message))
        .filter_map(|line| {
            line.split_whitespace().find_map(|field| field.strip_prefix("pid=")?.parse().ok())
        })
        .collect()
}

fn read_log(root: &Path, channel: &Channel) -> String {
    std::fs::read(log_path(root, channel))
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

// --- Autostart (spec §6.8) -------------------------------------------------------------------

fn autostart_starts_one_detached_daemon() {
    let channel = unique_channel("auto");
    let dir = DataDir::new();
    let options = autostart_options(&channel, dir.path());

    // Nothing serves the channel, and a client that may not start a daemon says so.
    let absent = Client::connect(&common::options(&channel));
    assert!(matches!(absent, Err(ClientError::NotRunning)), "{absent:?}");
    assert!(lock_is_free(&channel, dir.path()));

    let mut daemon = Detached::new(&channel, dir.path());
    let client = match Client::connect(&options) {
        Ok(client) => client,
        Err(error) if is_breakaway_refused(&error) => {
            skip_refused("autostart_starts_one_detached_daemon", &error, &channel, dir.path());
            return;
        }
        Err(error) => panic!("connect with autostart: {error:?}"),
    };
    let spawned = client.spawned().expect("this connect started the daemon");
    println!("autostart: daemon pid {} started with method {}", spawned.pid, spawned.method);
    assert!(
        is_detached(spawned.method),
        "the daemon must be detached from the launcher (spec §6.8): {}",
        spawned.method
    );
    // The whole truth about the process this client started, whatever the timing was: it
    // either is the daemon that serves, or it is a daemon that found the channel taken and
    // said so. (A client starts a second process when the first has not appeared after a few
    // seconds, and `spawned()` reports the last one; then one of the two gave up.)
    let serving = serving_pid(&client, dir.path());
    let gave_up = || {
        pids_that_logged(&read_log(dir.path(), &channel), consoled::log_message::ALREADY_RUNNING)
    };
    assert!(
        spawned.pid == serving || wait_until(STEP, || gave_up().contains(&spawned.pid)),
        "the process this client started (pid {}) neither serves (pid {serving}) nor reported \
         that it gave up:\n{}",
        spawned.pid,
        read_log(dir.path(), &channel)
    );
    assert!(!gave_up().contains(&serving), "the serving daemon reported giving up");
    let process = pin_serving_daemon(serving);
    assert_eq!(client.daemon().channel, channel);
    assert_eq!(client.daemon_status().unwrap().clients, 1);
    assert!(!lock_is_free(&channel, dir.path()), "the daemon holds the instance lock");

    // A second client finds it and starts nothing.
    let second = Client::connect(&options).expect("connect to the running daemon");
    assert_eq!(second.spawned(), None);
    assert!(second.same_daemon(&client));

    // It outlives its launcher's connections (spec §3.10, §6.1).
    drop(client);
    let instance = second.daemon().instance;
    drop(second);
    std::thread::sleep(Duration::from_millis(500));
    let later = Client::connect(&common::options(&channel)).expect("the daemon is still there");
    assert_eq!(later.daemon().instance, instance);
    drop(later);

    assert!(daemon.stop(), "the daemon did not stop and release its lock");
    assert_exited_cleanly(&process);
    // Exactly one process ever served the channel, and it stopped once.
    let log = read_log(dir.path(), &channel);
    assert_eq!(count_lines(&log, consoled::log_message::LISTENING), 1, "{log}");
    assert_eq!(
        pids_that_logged(&log, consoled::log_message::LISTENING),
        BTreeSet::from([serving]),
        "{log}"
    );
    assert_eq!(count_lines(&log, consoled::log_message::STOPPED), 1, "{log}");
}

/// The daemon a client started exits by itself once its idle time has passed with no client
/// (spec §6.1: "exits after 10 min *(tunable)* with no kernel sessions and no clients").
fn an_autostarted_daemon_exits_after_its_idle_time_once_the_client_is_gone() {
    let channel = unique_channel("autoidle");
    let dir = DataDir::new();
    let mut options = autostart_options(&channel, dir.path());
    options.autostart = Autostart::IfAbsent {
        daemon_program: common::daemon_program(),
        data_dir: Some(dir.path().to_path_buf()),
        daemon_args: vec!["--idle-exit-secs".into(), "2".into()],
    };
    let mut daemon = Detached::new(&channel, dir.path());
    let client = match Client::connect(&options) {
        Ok(client) => client,
        Err(error) if is_breakaway_refused(&error) => {
            let test = "an_autostarted_daemon_exits_after_its_idle_time_once_the_client_is_gone";
            skip_refused(test, &error, &channel, dir.path());
            return;
        }
        Err(error) => panic!("connect with autostart: {error:?}"),
    };
    let process = pin_serving_daemon(serving_pid(&client, dir.path()));
    // While the client is connected the daemon stays, well past its idle time.
    std::thread::sleep(Duration::from_secs(3));
    assert!(process.is_alive(), "the daemon left while a client was connected");
    assert_eq!(client.daemon_status().unwrap().clients, 1);

    let disconnected = std::time::Instant::now();
    drop(client);
    assert_exited_cleanly(&process);
    println!(
        "autostart idle exit: gone {:?} after the client disconnected",
        disconnected.elapsed()
    );
    daemon.stopped = true;
    assert!(lock_is_free(&channel, dir.path()));
    let log = read_log(dir.path(), &channel);
    for line in log.lines().filter(|line| {
        line.contains(consoled::log_message::LISTENING)
            || line.contains("client connected")
            || line.contains("client disconnected")
            || line.contains(consoled::log_message::IDLE_EXIT)
            || line.contains(consoled::log_message::STOPPED)
    }) {
        println!("LOG {line}");
    }
    assert_eq!(count_lines(&log, consoled::log_message::IDLE_EXIT), 1, "{log}");
    assert_eq!(count_lines(&log, consoled::log_message::STOPPED), 1, "{log}");
}

fn eight_racing_clients_end_with_exactly_one_daemon() {
    const CLIENTS: usize = 8;
    let channel = unique_channel("race");
    let dir = DataDir::new();
    let options = autostart_options(&channel, dir.path());
    let mut daemon = Detached::new(&channel, dir.path());

    let start = Arc::new(Barrier::new(CLIENTS));
    let threads: Vec<_> = (0..CLIENTS)
        .map(|_| {
            let (options, start) = (options.clone(), Arc::clone(&start));
            std::thread::spawn(move || {
                start.wait();
                Client::connect(&options)
            })
        })
        .collect();
    let results: Vec<Result<Client, ClientError>> = threads
        .into_iter()
        .map(|thread| thread.join().expect("a client thread panicked"))
        .collect();
    let refused = |result: &Result<Client, ClientError>| {
        result.as_ref().err().is_some_and(is_breakaway_refused)
    };
    if let Some(Err(error)) = results.iter().find(|result| refused(result)) {
        // Every client runs in this process, so every one of them is in the same jobs.
        assert!(results.iter().all(refused), "only some of the racing clients were refused");
        let test = "eight_racing_clients_end_with_exactly_one_daemon";
        skip_refused(test, error, &channel, dir.path());
        return;
    }
    let clients: Vec<Client> =
        results.into_iter().map(|result| result.expect("connect with autostart")).collect();

    // Eight working clients, all on the same daemon process.
    for client in &clients {
        assert!(client.same_daemon(&clients[0]), "two daemons are serving the channel");
        assert!(client.daemon_status().is_ok());
    }
    let pid = serving_pid(&clients[0], dir.path());
    assert_eq!(clients[0].daemon_status().unwrap().clients, CLIENTS as u32);
    let process = pin_serving_daemon(pid);

    // Every other daemon process that was started gave up at the instance lock. A client may
    // have started more than one process (it starts another when the first has not appeared
    // after a few seconds, and reports only the last), so the processes are identified by the
    // PIDs in the log, not counted.
    let started: Vec<_> = clients.iter().filter_map(Client::spawned).collect();
    assert!(!started.is_empty(), "somebody must have started the daemon");
    assert!(started.iter().all(|spawned| is_detached(spawned.method)), "{started:?}");
    let known_losers: BTreeSet<u32> =
        started.iter().map(|spawned| spawned.pid).filter(|started| *started != pid).collect();
    let gave_up = || {
        pids_that_logged(&read_log(dir.path(), &channel), consoled::log_message::ALREADY_RUNNING)
    };
    assert!(
        wait_until(STEP, || known_losers.is_subset(&gave_up())),
        "not every losing daemon reported its exit ({known_losers:?}):\n{}",
        read_log(dir.path(), &channel)
    );
    println!(
        "race: {} of {CLIENTS} clients started a daemon ({}); pid {pid} serves, {} gave up",
        started.len(),
        started.iter().map(|s| s.method.to_string()).collect::<Vec<_>>().join(", "),
        gave_up().len()
    );

    drop(clients);
    assert!(daemon.stop(), "the daemon did not stop and release its lock");
    assert_exited_cleanly(&process);
    // Exactly one process ever served the channel: the one every client was connected to.
    let log = read_log(dir.path(), &channel);
    assert_eq!(count_lines(&log, consoled::log_message::LISTENING), 1, "{log}");
    assert_eq!(
        pids_that_logged(&log, consoled::log_message::LISTENING),
        BTreeSet::from([pid]),
        "{log}"
    );
    assert!(!gave_up().contains(&pid), "the serving daemon also reported giving up:\n{log}");
}

// --- Client hard kill (spec §3.10 invariant, §7.5) -------------------------------------------

/// The helper process: a client that connects, says so, and never leaves by itself.
fn client_process() -> i32 {
    let channel: Channel =
        std::env::var(CHANNEL_ENV).expect("channel").parse().expect("channel name");
    let client = Client::connect(&common::options(&channel)).expect("connect");
    let events = client.events();
    let clients = client.daemon_status().expect("status").clients;
    println!("{MARK}connected clients={clients}");
    // Keep the connection until the parent kills this process.
    while events.recv().is_ok() {}
    1
}

fn killing_a_client_process_changes_nothing_in_the_daemon() {
    let daemon = TestDaemon::start("kill");
    let observer = daemon.client();

    let mut helper = Command::new(std::env::current_exe().expect("current_exe"))
        .env(ROLE_ENV, "client")
        .env(CHANNEL_ENV, daemon.channel.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the client process");
    let stdout = helper.stdout.take().expect("piped stdout");
    let (line_sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line_sender.send(line).is_err() {
                break;
            }
        }
    });
    let connected = lines.recv_timeout(STEP);
    if connected.is_err() {
        let _ = helper.kill();
        let _ = helper.wait();
    }
    let connected = connected.expect("the client process did not connect");
    assert!(connected.starts_with(MARK), "unexpected output {connected:?}");
    assert_eq!(observer.daemon_status().unwrap().clients, 2);

    // `Child::kill` is `TerminateProcess` on Windows and `SIGKILL` elsewhere: the client gets
    // no chance to say goodbye.
    helper.kill().expect("kill the client process");
    helper.wait().expect("reap the client process");

    // The daemon forgets the client and nothing else.
    assert!(
        wait_until(STEP, || observer.daemon_status().unwrap().clients == 1),
        "the killed client is still counted"
    );
    let status = observer.daemon_status().unwrap();
    assert_eq!(status.instance_id, observer.daemon().instance.to_bytes(), "the same daemon");
    // And a new client is served as before.
    let newcomer = daemon.client();
    assert!(newcomer.same_daemon(&observer));
    assert_eq!(newcomer.daemon_status().unwrap().clients, 2);
}
