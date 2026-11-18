//! Spike H load tests and measurements (spec §19.2 Spike H; §1.5 M-03, M-04, M-09; §6.8;
//! §10.3). They generate load and run on EC2 builders only (feature `load-tests`).
//!
//! * **Survival**: 20 hosts with busy kernels, started detached by a test daemon that is then
//!   killed the hard way (its kill-on-close job closed on Windows, its process group hung up
//!   and killed on POSIX). A new daemon finds every host through the registry, resumes each
//!   from the dead daemon's store, and receives every line once and in order; the kernels kept
//!   running and blocked within the budget; screens resume after `watch_screen`.
//! * **Hop cost** (M-04 share): a character typed into a Raw kernel and echoed by its terminal,
//!   with timestamps at each hop: input sent → bytes written to the pseudoterminal, and bytes
//!   read from it → screen update received. In-process host (so one clock sees every hop) and
//!   the real binary (end to end).
//! * **Memory and idle cost** per host (M-09), memory with the whole 8 MB budget held (spec
//!   §10.3), and **start-up time** (spawn → registered → connected → kernel running).
//!
//! Results are printed as `MEASURE <name> <value>` lines; `docs/progress/spikes/H.md` quotes
//! them.

mod common;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use console_domain::ids::KernelSessionId;
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::KernelExit;
use console_domain::screen::Cursor;
use console_host::HostOptions;
use console_integration_tests::os;
use console_platform::registry::registration_path;
use console_platform::spawn::SpawnError;
use console_protocol::host::{HOST_UNACKED_BUDGET, HostCommand, HostEvent};
use console_terminal::MAX_PENDING_BYTES;
use consoled::hosts::{FromHost, HostCommandLine, HostConnection};

const TESTS: &[Test] = &[
    (
        "twenty_busy_hosts_survive_their_daemon_and_resume_without_loss",
        twenty_busy_hosts_survive_their_daemon_and_resume_without_loss,
    ),
    ("hop_cost_of_a_typed_character", hop_cost_of_a_typed_character),
    ("memory_and_idle_cost_of_a_host", memory_and_idle_cost_of_a_host),
    ("memory_of_a_host_at_its_full_budget", memory_of_a_host_at_its_full_budget),
    ("start_up_time_of_a_host", start_up_time_of_a_host),
];

/// Environment of the `daemon` role.
const DAEMON_REGISTRY: &str = "CONSOLE_HOST_TEST_REGISTRY";
const DAEMON_STORE: &str = "CONSOLE_HOST_TEST_STORE";
const DAEMON_LOGS: &str = "CONSOLE_HOST_TEST_LOGS";
const DAEMON_CHANNEL: &str = "CONSOLE_HOST_TEST_CHANNEL";
const DAEMON_HOSTS: &str = "CONSOLE_HOST_TEST_HOSTS";
const DAEMON_FLOWING: &str = "CONSOLE_HOST_TEST_FLOWING";

/// Hosts of the survival test (spec §19.2: 20).
const SURVIVAL_HOSTS: usize = 20;
/// Lines every kernel must have delivered before the daemon is killed.
const FLOWING_LINES: usize = 2_000;
/// New lines every kernel must deliver after the reconnect.
const RESUMED_LINES: usize = 2_000;

fn main() {
    common::main(TESTS, |role| match role {
        "daemon" => Some(test_daemon()),
        _ => None,
    });
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn report(name: &str, samples: &mut [f64]) {
    let p50 = percentile(samples, 50.0);
    let p95 = percentile(samples, 95.0);
    let max = samples.iter().copied().fold(f64::NAN, f64::max);
    measure(name, format!("n={} p50={p50:.3} p95={p95:.3} max={max:.3}", samples.len()));
}

// --- the test daemon -------------------------------------------------------------------------

/// The store of the test daemon: `<kernel session>.lines` holds `index<TAB>text` lines, written
/// before the acknowledgement that covers them; `<kernel session>.ack` the last acknowledged
/// sequence number, replaced atomically (host.md "Reliability": the store persists the
/// acknowledged sequence number with the data it covers).
fn write_ack(dir: &Path, kernel_session: KernelSessionId, seq: u64) -> std::io::Result<()> {
    let temp = dir.join(format!("{kernel_session}.ack.tmp"));
    std::fs::write(&temp, format!("{seq}\n"))?;
    std::fs::rename(&temp, dir.join(format!("{kernel_session}.ack")))
}

/// What the test daemon's store holds for one host: the acknowledged sequence number and the
/// lines (also those stored and not acknowledged yet).
fn read_store(dir: &Path, kernel_session: KernelSessionId) -> (u64, Vec<String>) {
    let acked = std::fs::read_to_string(dir.join(format!("{kernel_session}.ack")))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0);
    let text =
        std::fs::read_to_string(dir.join(format!("{kernel_session}.lines"))).unwrap_or_default();
    let mut lines = Vec::new();
    for entry in text.split_inclusive('\n').filter(|entry| entry.ends_with('\n')) {
        let (index, line) = entry.trim_end_matches('\n').split_once('\t').expect("a stored line");
        assert_eq!(index.parse::<usize>().unwrap(), lines.len(), "the store is in order");
        lines.push(line.to_owned());
    }
    (acked, lines)
}

/// What a test daemon's task reports.
enum Report {
    Started(KernelSessionId),
    Flowing(KernelSessionId),
}

/// Stores everything one host sends, then acknowledges it.
async fn keep(
    mut conn: HostConnection,
    kernel_session: KernelSessionId,
    dir: PathBuf,
    flowing: usize,
    reports: tokio::sync::mpsc::UnboundedSender<Report>,
) -> anyhow::Result<()> {
    let mut lines_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{kernel_session}.lines")))?;
    let mut count = 0u64;
    let mut reported = false;
    while let Some(received) = conn.next().await? {
        let FromHost::Event { seq, event, credit } = received else { continue };
        match &event {
            HostEvent::Output { first_line, lines, .. } => {
                let mut text = String::new();
                for (offset, line) in lines.iter().enumerate() {
                    writeln!(text, "{}\t{}", first_line + offset as u64, line.text.text())?;
                }
                lines_file.write_all(text.as_bytes())?;
                count = first_line + lines.len() as u64;
            }
            HostEvent::RunStarted { .. } => {
                let _ = reports.send(Report::Started(kernel_session));
            }
            _ => {}
        }
        write_ack(&dir, kernel_session, seq)?;
        conn.ack(seq).await?;
        conn.consumed(credit).await?;
        if !reported && count >= flowing as u64 {
            reported = true;
            let _ = reports.send(Report::Flowing(kernel_session));
        }
    }
    Ok(())
}

/// The test daemon (daemon A of the survival test): waits for `go`, starts every host detached,
/// then launches a flooding kernel in each, stores and acknowledges their output, reports, and
/// runs until it is killed.
fn test_daemon() -> i32 {
    let mut go = String::new();
    if std::io::stdin().read_line(&mut go).is_err() {
        return 2;
    }
    let var = |name: &str| std::env::var_os(name).expect("the daemon's environment");
    let registry = PathBuf::from(var(DAEMON_REGISTRY));
    let store = PathBuf::from(var(DAEMON_STORE));
    let logs = PathBuf::from(var(DAEMON_LOGS));
    let channel: console_protocol::Channel =
        var(DAEMON_CHANNEL).to_string_lossy().parse().expect("a channel");
    let number = |name: &str| var(name).to_string_lossy().parse::<usize>().expect("a number");
    let (hosts, flowing) = (number(DAEMON_HOSTS), number(DAEMON_FLOWING));
    let identity = common::identity(&channel);
    let say = |line: String| {
        println!("@@ {line}");
        let _ = std::io::stdout().flush();
    };
    let result: anyhow::Result<()> = runtime().block_on(async {
        let (reports_tx, mut reports) = tokio::sync::mpsc::unbounded_channel();
        // First every host, then every kernel: a host is not started on a machine that the
        // kernels of the others already keep busy (start-up is measured on its own).
        let mut connected = Vec::new();
        for _ in 0..hosts {
            let kernel_session = KernelSessionId::new();
            let started = Instant::now();
            let command = HostCommandLine {
                program: host_program(),
                channel: channel.clone(),
                kernel_session,
                registry_dir: Some(registry.clone()),
                log_file: logs.join(format!("{kernel_session}.log")),
            };
            match consoled::hosts::spawn_host(&command) {
                Ok(_) => {}
                Err(SpawnError::BreakawayRefused { .. }) => {
                    say("refused".into());
                    return Ok(());
                }
                Err(error) => anyhow::bail!("starting a host: {error}"),
            }
            let mut conn =
                consoled::hosts::connect_when_listening(kernel_session, &identity, STEP).await?;
            let to_connected = started.elapsed();
            conn.resume(0).await?;
            connected.push((kernel_session, conn, to_connected));
        }
        let mut launched = std::collections::BTreeMap::new();
        for (index, (kernel_session, mut conn, to_connected)) in connected.into_iter().enumerate() {
            let launch = kernel_launch("flood", &[(TAG, format!("h{index}"))]);
            let run = console_domain::ids::RunId::new();
            conn.send(&HostCommand::Launch { launch, size: size(), raw_run: Some(run) }).await?;
            launched.insert(kernel_session, (Instant::now(), to_connected));
            let (dir, reports_to) = (store.clone(), reports_tx.clone());
            tokio::spawn(async move {
                if let Err(error) = keep(conn, kernel_session, dir, flowing, reports_to).await {
                    eprintln!("test daemon: host {kernel_session}: {error:#}");
                }
            });
        }
        let (mut running, mut seen) = (BTreeSet::new(), BTreeSet::new());
        while running.len() < hosts || seen.len() < hosts {
            match reports.recv().await {
                Some(Report::Started(kernel_session)) => {
                    if let Some((sent, to_connected)) = launched.get(&kernel_session) {
                        let to_running = millis(sent.elapsed());
                        say(format!(
                            "host {kernel_session} {:.3} {to_running:.3}",
                            millis(*to_connected)
                        ));
                    }
                    running.insert(kernel_session);
                }
                Some(Report::Flowing(kernel_session)) => {
                    seen.insert(kernel_session);
                }
                None => anyhow::bail!("the reports ended"),
            }
        }
        say(format!("flowing {hosts}"));
        // Until killed.
        std::future::pending::<()>().await;
        Ok(())
    });
    match result {
        Ok(()) => 0,
        Err(error) => {
            say(format!("error {error:#}"));
            1
        }
    }
}

// --- survival --------------------------------------------------------------------------------

/// Checks the lines of a flooding kernel: `h<index> <counter> ...`, counters from 0, one per
/// line, so a lost, repeated, or reordered line shows.
fn check_flood(lines: &[String]) -> Result<(), String> {
    let mut tag = None;
    for (index, line) in lines.iter().enumerate() {
        let mut words = line.split_whitespace();
        let (Some(this_tag), Some(counter)) = (words.next(), words.next()) else {
            return Err(format!("line {index} is not a flood line: {line:?}"));
        };
        if *tag.get_or_insert(this_tag) != this_tag {
            return Err(format!("line {index} belongs to another kernel: {line:?}"));
        }
        if counter.parse::<usize>().ok() != Some(index) {
            return Err(format!("line {index} carries counter {counter}: {line:?}"));
        }
    }
    Ok(())
}

/// Spec §19.2 Spike H: "kill the daemon under load with 20 busy kernels … and verify that
/// every kernel survives, no output is lost, and a new daemon reconnects"; §6.8 survival table.
fn twenty_busy_hosts_survive_their_daemon_and_resume_without_loss() {
    let hosts_wanted = std::env::var("CONSOLE_HOST_SURVIVAL_HOSTS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(SURVIVAL_HOSTS);
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let store = dir.path().join("store");
    let logs = dir.path().join("logs");
    for path in [&store, &logs] {
        std::fs::create_dir_all(path).unwrap();
    }
    let channel = unique_channel("survive");
    let identity = common::identity(&channel);
    let mut cleanup = DetachedHosts::new(identity.clone());

    let mut command = Command::new(this_binary());
    command
        .env(ROLE, "daemon")
        .env(DAEMON_REGISTRY, &registry)
        .env(DAEMON_STORE, &store)
        .env(DAEMON_LOGS, &logs)
        .env(DAEMON_CHANNEL, channel.as_str())
        .env(DAEMON_HOSTS, hosts_wanted.to_string())
        .env(DAEMON_FLOWING, FLOWING_LINES.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    os::quiet(&mut command);
    os::own_group(&mut command);
    let job = os::Job::kill_on_close_with_breakaway().ok();
    let mut daemon = ChildGuard(command.spawn().unwrap());
    if let Some(job) = &job {
        job.assign(&daemon.0).unwrap();
    }
    let mut daemon_in = daemon.0.stdin.take().unwrap();
    writeln!(daemon_in, "go").unwrap();
    // The daemon's reports, read on a thread so that waiting for them has a deadline: a test
    // that runs into the test runner's timeout is killed without ending its detached hosts.
    let daemon_out = BufReader::new(daemon.0.stdout.take().unwrap());
    let (reports_tx, reports) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in daemon_out.lines() {
            let Ok(line) = line else { break };
            let Some(report) = line.strip_prefix("@@ ") else { continue };
            if reports_tx.send(report.to_owned()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + STEP;

    let mut sessions = Vec::new();
    let (mut connected, mut running) = (Vec::new(), Vec::new());
    let flowing_since = loop {
        let report = match reports.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(report) => report,
            Err(error) => {
                for registration in registrations(&registry) {
                    cleanup.hosts.entry(registration.kernel_session).or_insert(0);
                }
                panic!("the test daemon ended, or not every host flowed within {STEP:?}: {error}");
            }
        };
        let words: Vec<&str> = report.split(' ').collect();
        match words.as_slice() {
            ["refused"] => {
                detachment_refused(
                    "twenty_busy_hosts_survive_their_daemon_and_resume_without_loss",
                );
                return;
            }
            ["host", session, to_connected, run] => {
                let session: KernelSessionId = session.parse().unwrap();
                sessions.push(session);
                cleanup.hosts.insert(session, 0);
                connected.push(to_connected.parse::<f64>().unwrap());
                running.push(run.parse::<f64>().unwrap());
            }
            ["flowing", _] => break Instant::now(),
            _ => panic!("the test daemon reported {report:?}"),
        }
    };
    assert_eq!(sessions.len(), hosts_wanted);
    report("survival.start_to_connected_ms", &mut connected);
    report("survival.launch_to_running_ms_while_others_start", &mut running);
    eprintln!("survival: {} hosts flowing", sessions.len());

    // Let every kernel flood for a while, then kill the daemon the hard way.
    std::thread::sleep(Duration::from_secs(2));
    match job {
        Some(job) => job.close(),
        None => os::hang_up_and_kill_group(&daemon.0).unwrap(),
    }
    let killed = Instant::now();
    assert!(daemon.wait(STEP).is_some(), "the test daemon is gone");
    measure(
        "survival.flooded_before_kill_s",
        format!("{:.1}", (killed - flowing_since).as_secs_f64()),
    );
    // The hosts fill their windows and their kernels block.
    std::thread::sleep(Duration::from_secs(3));

    eprintln!("survival: the daemon was killed; reconnecting");
    let registered: BTreeSet<KernelSessionId> =
        discover(&registry).into_iter().map(|registration| registration.kernel_session).collect();
    let started: BTreeSet<KernelSessionId> = sessions.iter().copied().collect();
    assert_eq!(registered, started, "every host is registered");

    let mut reconnect = Vec::new();
    let mut backlogs = Vec::new();
    let mut stored_counts = Vec::new();
    runtime().block_on(async {
        for (index, &session) in sessions.iter().enumerate() {
            let (acked, lines) = read_store(&store, session);
            cleanup.hosts.insert(session, acked);
            let stored_lines = lines.len();
            assert!(stored_lines >= FLOWING_LINES, "host {index} delivered {stored_lines} lines");
            let started = Instant::now();
            let mut daemon = Daemon::connect(session, &identity, acked, lines).await.unwrap();
            reconnect.push(millis(started.elapsed()));
            let status = daemon.status();
            assert!(status.launched);
            let run = status.run.expect("the kernel still runs");
            // Everything the host held while no daemon was connected.
            daemon.until(STEP, |daemon| daemon.stored + 1 >= status.next_seq).await.unwrap();
            let backlog = daemon.output_bytes;
            assert!(
                backlog <= HOST_UNACKED_BUDGET + 1024 * 1024,
                "host {index} held {backlog} bytes while no daemon was connected"
            );
            backlogs.push(backlog as f64 / 1024.0);
            stored_counts.push(stored_lines as f64);
            // The kernel kept running: new lines follow the stored ones.
            let target = daemon.lines.len() + RESUMED_LINES;
            daemon.until(STEP, |daemon| daemon.lines.len() >= target).await.unwrap();
            if let Err(error) = check_flood(&daemon.lines) {
                panic!("host {index}: {error}");
            }
            // Screens resume after watch_screen, with a reset.
            daemon.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.unwrap();
            daemon
                .until(STEP, |daemon| daemon.screens.iter().any(|update| update.reset))
                .await
                .unwrap();
            daemon.conn.send(&HostCommand::Kill).await.unwrap();
            daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
            daemon.until_closed(STEP).await.unwrap();
            cleanup.hosts.remove(&session);
            eprintln!("survival: host {index} resumed, checked, and ended");
            wait_until_gone(session, &identity, STEP).await.unwrap();
        }
    });
    measure("survival.hosts", sessions.len());
    report("survival.reconnect_to_status_ms", &mut reconnect);
    report("survival.backlog_kib", &mut backlogs);
    report("survival.lines_stored_by_the_killed_daemon", &mut stored_counts);
    drop(daemon_in);
}

// --- hop cost --------------------------------------------------------------------------------

/// A hop timestamp the host emitted (`console_host::hop` trace events).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hop {
    Written,
    Read,
}

/// Records the host's hop events with the instant they were emitted.
#[derive(Debug, Default)]
struct Hops {
    events: Mutex<Vec<(Instant, Hop)>>,
}

impl Hops {
    /// The first event of `kind` at or after `after`.
    fn first(&self, kind: Hop, after: Instant) -> Option<Instant> {
        let events = self.events.lock().unwrap();
        events.iter().filter(|(at, hop)| *hop == kind && *at >= after).map(|(at, _)| *at).min()
    }
}

struct Recorder(Arc<Hops>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Recorder {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() != "console_host::hop" {
            return;
        }
        let at = Instant::now();
        struct Visit(Option<Hop>);
        impl tracing::field::Visit for Visit {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "hop" {
                    self.0 = match value {
                        "pty_written" => Some(Hop::Written),
                        "pty_read" => Some(Hop::Read),
                        _ => None,
                    };
                }
            }
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }
        let mut visit = Visit(None);
        event.record(&mut visit);
        if let Some(hop) = visit.0 {
            self.0.events.lock().unwrap().push((at, hop));
        }
    }
}

/// Handles messages until none arrived for `quiet`.
async fn settle(daemon: &mut Daemon, quiet: Duration) {
    loop {
        match tokio::time::timeout(quiet, daemon.step()).await {
            Err(_) => return,
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => panic!("the host closed the connection"),
            Ok(Err(error)) => panic!("{error:#}"),
        }
    }
}

fn last_cursor(daemon: &Daemon) -> Option<Cursor> {
    daemon.screens.last().map(|update| update.cursor)
}

/// Types `keys` characters one by one into an echoing kernel and returns, per keystroke, when
/// it was sent and when the screen update showing its echo arrived.
async fn type_and_wait(daemon: &mut Daemon, keys: usize) -> Vec<(Instant, Instant)> {
    let run = daemon.run.unwrap();
    daemon.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
    daemon.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.unwrap();
    daemon.until(STEP, |daemon| !daemon.screens.is_empty()).await.unwrap();
    settle(daemon, Duration::from_millis(500)).await;
    let mut samples = Vec::new();
    for key in 0..keys {
        if key % 40 == 39 {
            // End the line: the kernel prints it back, and the next line starts empty.
            let enter = PastePart { text: "\r".into(), first: true, last: true };
            daemon.conn.input(run, InputEvent::Paste(enter)).await.unwrap();
            settle(daemon, Duration::from_millis(300)).await;
            continue;
        }
        let before = last_cursor(daemon);
        let seen = daemon.screens.len();
        let sent = Instant::now();
        daemon.conn.input(run, InputEvent::Text("a".into())).await.unwrap();
        daemon
            .until(STEP, |daemon| daemon.screens.len() > seen && last_cursor(daemon) != before)
            .await
            .unwrap();
        samples.push((sent, Instant::now()));
        settle(daemon, Duration::from_millis(20)).await;
    }
    samples
}

/// Spec §1.5 M-04 "Console's own share of M-03 (daemon and session host hops), timestamps at
/// each hop", §19.2 Spike H "measure M-03/M-04 overhead of the extra hop".
fn hop_cost_of_a_typed_character() {
    const KEYS: usize = 200;
    let hops = Arc::new(Hops::default());
    {
        use tracing_subscriber::layer::SubscriberExt as _;
        use tracing_subscriber::util::SubscriberInitExt as _;
        let _ = tracing_subscriber::registry().with(Recorder(Arc::clone(&hops))).try_init();
    }

    // In process: the host's loop on a thread of this process, so one clock sees every hop.
    let dir = private_dir();
    let channel = unique_channel("hop");
    let identity = common::identity(&channel);
    let kernel_session = KernelSessionId::new();
    let options = HostOptions {
        channel: channel.clone(),
        kernel_session,
        registry_dir: dir.path().join("hosts"),
    };
    let (stop, shutdown) = tokio::sync::mpsc::unbounded_channel();
    let host = std::thread::spawn(move || console_host::run(&options, shutdown));
    let samples = runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        daemon.launch(kernel_launch("echo", &[])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.started).await.unwrap();
        let samples = type_and_wait(&mut daemon, KEYS).await;
        daemon.conn.send(&HostCommand::Kill).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        daemon.until_closed(STEP).await.unwrap();
        samples
    });
    drop(stop);
    host.join().unwrap().unwrap();
    let (mut input, mut output, mut console, mut echo, mut total) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (sent, shown) in &samples {
        let Some(written) = hops.first(Hop::Written, *sent).filter(|at| at <= shown) else {
            continue;
        };
        let Some(read) = hops.first(Hop::Read, written).filter(|at| at <= shown) else {
            continue;
        };
        input.push(millis(written - *sent));
        output.push(millis(*shown - read));
        console.push(millis(written - *sent) + millis(*shown - read));
        echo.push(millis(read - written));
        total.push(millis(*shown - *sent));
    }
    assert!(input.len() * 10 >= samples.len() * 9, "hop events for most keystrokes");
    report("hop.in_process.input_sent_to_pty_written_ms", &mut input);
    report("hop.in_process.pty_read_to_screen_received_ms", &mut output);
    report("hop.in_process.console_share_ms", &mut console);
    report("hop.in_process.terminal_echo_ms", &mut echo);
    report("hop.in_process.end_to_end_ms", &mut total);

    // The real binary, end to end (includes the terminal's own echo).
    let dir = private_dir();
    let channel = unique_channel("hop2");
    let identity = common::identity(&channel);
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(
        &dir.path().join("hosts"),
        &channel,
        kernel_session,
        &dir.path().join("h.log"),
    );
    let samples = runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        daemon.launch(kernel_launch("echo", &[])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.started).await.unwrap();
        let samples = type_and_wait(&mut daemon, KEYS).await;
        daemon.conn.send(&HostCommand::Kill).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        daemon.until_closed(STEP).await.unwrap();
        samples
    });
    assert_eq!(host.wait(STEP), Some(0));
    let mut total: Vec<f64> = samples.iter().map(|(sent, shown)| millis(*shown - *sent)).collect();
    report("hop.host_process.end_to_end_ms", &mut total);
}

// --- memory, idle cost, start-up time --------------------------------------------------------

/// Handles messages for `duration`.
async fn run_for(daemon: &mut Daemon, duration: Duration) {
    let deadline = tokio::time::Instant::now() + duration;
    while let Ok(result) = tokio::time::timeout_at(deadline, daemon.step()).await {
        assert!(result.unwrap(), "the host closed the connection");
    }
}

/// Context switches of every thread of process `pid` so far (Linux `/proc`); `None` elsewhere.
fn context_switches(pid: u32) -> Option<u64> {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    let mut total = 0u64;
    for task in tasks.flatten() {
        let status = std::fs::read_to_string(task.path().join("status")).ok()?;
        for line in status.lines() {
            if let Some(rest) = line
                .strip_prefix("voluntary_ctxt_switches:")
                .or_else(|| line.strip_prefix("nonvoluntary_ctxt_switches:"))
            {
                total += rest.trim().parse::<u64>().ok()?;
            }
        }
    }
    Some(total)
}

/// Spec §10.3 (session host budget), §1.5 M-09 (idle CPU, no timer wakeups above 1 Hz),
/// §19.2 Spike H "memory per host": a host with an idle Raw shell (`cmd` on Windows, `bash`
/// elsewhere), connected to a daemon, measured through its process handle.
fn memory_and_idle_cost_of_a_host() {
    const IDLE: Duration = Duration::from_secs(10);
    let dir = private_dir();
    let channel = unique_channel("idle");
    let identity = common::identity(&channel);
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(
        &dir.path().join("hosts"),
        &channel,
        kernel_session,
        &dir.path().join("h.log"),
    );
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        run_for(&mut daemon, Duration::from_secs(1)).await;
        let bare = os::child_stats(&host.0);
        measure("memory.host_without_kernel", bare);
        let (shell, args) = idle_shell();
        daemon.launch(program_launch(&shell, &args)).await.unwrap();
        daemon.until(STEP, |daemon| daemon.started).await.unwrap();
        run_for(&mut daemon, Duration::from_secs(3)).await;
        let before = os::child_stats(&host.0);
        let switches_before = context_switches(host.0.id());
        measure("memory.host_with_idle_shell", before);
        run_for(&mut daemon, IDLE).await;
        let after = os::child_stats(&host.0);
        let switches_after = context_switches(host.0.id());
        if let (Some(a), Some(b)) = (before.cpu_time, after.cpu_time) {
            measure("idle.cpu_ms_per_10s", format!("{:.3}", millis(b.saturating_sub(a))));
        }
        if let (Some(a), Some(b)) = (before.cycles, after.cycles) {
            measure("idle.cycles_per_10s", b.saturating_sub(a));
        }
        if let (Some(a), Some(b)) = (switches_before, switches_after) {
            let rate = (b.saturating_sub(a)) as f64 / IDLE.as_secs_f64();
            measure("idle.context_switches_per_s", format!("{rate:.2}"));
        }
        daemon.conn.send(&HostCommand::Kill).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Spec §10.3: "unacknowledged output lines up to 8 MB". A flooding kernel and a daemon that
/// returns credit but acknowledges nothing: the host fills its budget and stops reading. Its
/// resident memory then, against the same host before the kernel started, shows what the held
/// output costs; it is held as the encoded frames the budget counts.
fn memory_of_a_host_at_its_full_budget() {
    let dir = private_dir();
    let channel = unique_channel("budget");
    let identity = common::identity(&channel);
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(
        &dir.path().join("hosts"),
        &channel,
        kernel_session,
        &dir.path().join("h.log"),
    );
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        run_for(&mut daemon, Duration::from_secs(1)).await;
        let bare = os::child_stats(&host.0);
        measure("memory.budget.host_without_kernel", bare);
        daemon.hold_acks = true;
        daemon.launch(kernel_launch("flood", &[(TAG, "budget".into())])).await.unwrap();
        // The host reads while unacknowledged output leaves room for one emulator feed.
        let full = HOST_UNACKED_BUDGET - MAX_PENDING_BYTES as u64;
        daemon.until(STEP, |daemon| daemon.output_bytes >= full).await.unwrap();
        run_for(&mut daemon, Duration::from_secs(2)).await;
        // Within the budget, but for the output of one library piece (as in the survival test).
        let held = daemon.output_bytes;
        assert!(held <= HOST_UNACKED_BUDGET + 1024 * 1024, "{held} bytes held");
        let at_budget = os::child_stats(&host.0);
        measure("memory.budget.unacknowledged_kib", held / 1024);
        measure("memory.budget.host_at_full_budget", at_budget);
        if let (Some(bare), Some(full)) = (bare.working_set, at_budget.working_set) {
            measure("memory.budget.growth_kib", full.saturating_sub(bare) / 1024);
        }
        daemon.conn.ack(daemon.stored).await.unwrap();
        daemon.hold_acks = false;
        daemon.conn.send(&HostCommand::Kill).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Starts one host (`start`), then measures spawn → registered → connected (the daemon has the
/// host's status) → kernel running, and ends it.
async fn start_one(
    registry: &Path,
    kernel_session: KernelSessionId,
    identity: &consoled::hosts::DaemonIdentity,
    started: Instant,
) -> (f64, f64, f64) {
    let registration = registration_path(registry, kernel_session);
    while !registration.exists() {
        assert!(started.elapsed() < STEP, "the host did not register");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let registered = millis(started.elapsed());
    let mut daemon = Daemon::connect(kernel_session, identity, 0, Vec::new()).await.unwrap();
    let connected = millis(started.elapsed());
    let (shell, args) = idle_shell();
    daemon.launch(program_launch(&shell, &args)).await.unwrap();
    daemon.until(STEP, |daemon| daemon.started).await.unwrap();
    let running = millis(started.elapsed());
    daemon.conn.send(&HostCommand::Kill).await.unwrap();
    daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
    daemon.until_closed(STEP).await.unwrap();
    assert!(matches!(daemon.exit, Some(KernelExit::Signal(9))));
    (registered, connected, running)
}

/// Spec §19.2 Spike H "start-up time": spawn → registered → connected → kernel running, for a
/// host started as a child of the test and for one started detached the way the daemon does.
fn start_up_time_of_a_host() {
    const HOSTS: usize = 10;
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("start");
    let identity = common::identity(&channel);
    let (mut registered, mut connected, mut running) = (Vec::new(), Vec::new(), Vec::new());
    for index in 0..HOSTS {
        let kernel_session = KernelSessionId::new();
        let started = Instant::now();
        let log = dir.path().join(format!("child-{index}.log"));
        let mut host = start_host_child(&registry, &channel, kernel_session, &log);
        let (reg, connect, run) =
            runtime().block_on(start_one(&registry, kernel_session, &identity, started));
        registered.push(reg);
        connected.push(connect);
        running.push(run);
        assert_eq!(host.wait(STEP), Some(0));
    }
    report("start.child.registered_ms", &mut registered);
    report("start.child.connected_ms", &mut connected);
    report("start.child.running_ms", &mut running);

    let (mut registered, mut connected, mut running) = (Vec::new(), Vec::new(), Vec::new());
    let mut cleanup = DetachedHosts::new(identity.clone());
    for index in 0..HOSTS {
        let kernel_session = KernelSessionId::new();
        let started = Instant::now();
        let command = HostCommandLine {
            program: host_program(),
            channel: channel.clone(),
            kernel_session,
            registry_dir: Some(registry.clone()),
            log_file: dir.path().join(format!("detached-{index}.log")),
        };
        match consoled::hosts::spawn_host(&command) {
            Ok(_) => {}
            Err(SpawnError::BreakawayRefused { .. }) => {
                detachment_refused("start_up_time_of_a_host (detached)");
                return;
            }
            Err(error) => panic!("starting a host: {error}"),
        }
        cleanup.hosts.insert(kernel_session, 0);
        let (reg, connect, run) =
            runtime().block_on(start_one(&registry, kernel_session, &identity, started));
        cleanup.hosts.remove(&kernel_session);
        registered.push(reg);
        connected.push(connect);
        running.push(run);
        runtime().block_on(wait_until_gone(kernel_session, &identity, STEP)).unwrap();
    }
    report("start.detached.registered_ms", &mut registered);
    report("start.detached.connected_ms", &mut connected);
    report("start.detached.running_ms", &mut running);
}
